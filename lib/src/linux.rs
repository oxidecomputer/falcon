// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Copyright 2026 Oxide Computer Company

//! Host-side plumbing for running a topology on Linux.
//!
//! On illumos, falcon builds links from simnets and vnics. A Linux host has
//! neither, so the same topology is built from tap devices. Node disks are
//! ZFS clones on both hosts.
//!
//! - A viona endpoint is a multi-queue tap, which propolis attaches to through
//!   vhost-net.
//! - Two viona endpoints are joined by redirecting each tap's ingress to the
//!   other's egress to act as a wire.
//! - A SoftNPU endpoint facing a viona endpoint uses that endpoint's tap
//!   directly. Two SoftNPU endpoints are joined by a veth pair.
//! - An external link is a macvtap on the host interface.
//! - A zvol has one device node, `/dev/zvol/<name>`, which udev creates after
//!   the volume exists.
//!
//! Linux limits interface names to 15 bytes, so links get short hashed names
//! and have the descriptive name as their alias (`ip link show`).

use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

use crate::error::Error;

const IP_BIN: &str = "ip";
const TC_BIN: &str = "tc";
const SYSCTL_BIN: &str = "sysctl";
const UDEVADM_BIN: &str = "udevadm";

/// MTU of the links between nodes. simnet takes jumbo frames, guests
/// size NICs by the host link they are attached to.
const NODE_LINK_MTU: &str = "9000";

fn run(bin: &str, args: &[&str]) -> Result<(), Error> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| Error::Exec(format!("failed to run {bin}: {e}")))?;
    if !out.status.success() {
        return Err(Error::Exec(format!(
            "{bin} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// The CPUID for a node which may run guests of its own under bhyve, as an
/// Oxide sled does. It is the CPUID which KVM offers, with two changes.
///
/// Returns `None`, for propolis-server's default, if the host cannot give a
/// node SVM.
#[cfg(target_os = "linux")]
pub(crate) fn node_cpuid(
    log: &slog::Logger,
) -> Result<Option<propolis_client::instance_spec::Cpuid>, Error> {
    use anyhow::Context;
    use cpuid_utils::host::CpuidSource;
    use cpuid_utils::CpuidIdent;

    const LEAF_EXT_FEATURES: u32 = 0x8000_0001;
    const LEAF_SVM: u32 = 0x8000_000a;
    const ECX_SVM: u32 = 1 << 2;
    const ECX_PERFCTR_CORE: u32 = 1 << 23;
    const EDX_DECODE_ASSISTS: u32 = 1 << 7;

    let mut cpuid = cpuid_utils::host::query_complete(CpuidSource::KvmDefault)
        .context("query KVM for the CPUID it offers a guest")?;

    // KVM withholds DecodeAssists from guests but passes the host CPU's
    // decode data through. bhyve needs it for string IO.
    let host_svm = cpuid_utils::host::query(CpuidIdent::leaf(LEAF_SVM));
    let offers_svm = cpuid
        .get(CpuidIdent::leaf(LEAF_EXT_FEATURES))
        .is_some_and(|ext| ext.ecx & ECX_SVM != 0);
    let svm = cpuid
        .get_mut(CpuidIdent::leaf(LEAF_SVM))
        .filter(|_| offers_svm && host_svm.edx & EDX_DECODE_ASSISTS != 0);
    let Some(svm) = svm else {
        slog::warn!(
            log,
            "this host cannot give a node SVM with DecodeAssists, so a node \
             cannot run guests of its own"
        );
        return Ok(None);
    };
    svm.edx |= EDX_DECODE_ASSISTS;

    // A nested hypervisor swaps the extended counters on every guest entry,
    // at one exit per access.
    if let Some(ext) = cpuid.get_mut(CpuidIdent::leaf(LEAF_EXT_FEATURES)) {
        ext.ecx &= !ECX_PERFCTR_CORE;
    }

    Ok(Some(cpuid.into_instance_spec_cpuid()))
}

/// Derive an interface name which fits Linux's limit from a descriptive one.
pub(crate) fn link_name(descriptive: &str) -> String {
    let hash = Sha256::digest(descriptive.as_bytes());
    format!("f{}", base16ct::lower::encode_string(&hash[..6]))
}

/// Remove a link. A link which does not exist is not an error: one end of a
/// veth pair goes with the other, and a SoftNPU port facing a tap has no link
/// of its own.
pub(crate) fn delete_link(name: &str) -> Result<(), Error> {
    if !Path::new("/sys/class/net").join(name).exists() {
        return Ok(());
    }
    run(IP_BIN, &["link", "del", name])
}

/// Settle a freshly created link: record its descriptive name, keep the host's
/// own IPv6 traffic off of it, and bring it up.
fn finish_link(name: &str, alias: &str) -> Result<(), Error> {
    run(IP_BIN, &["link", "set", "dev", name, "alias", alias])?;
    run(
        SYSCTL_BIN,
        &["-q", "-w", &format!("net.ipv6.conf.{name}.disable_ipv6=1")],
    )?;
    run(IP_BIN, &["link", "set", "dev", name, "up"])
}

/// Create a tap for a viona endpoint.
///
/// The guest's MAC address is the tap's with the low bit of the last octet
/// flipped, so to give the guest `guest_mac` the tap gets its complement.
pub(crate) fn create_tap(
    name: &str,
    alias: &str,
    guest_mac: Option<&[u8]>,
) -> Result<(), Error> {
    delete_link(name)?;
    run(
        IP_BIN,
        &["tuntap", "add", "dev", name, "mode", "tap", "multi_queue"],
    )?;
    if let Some(mac) = guest_mac {
        if mac.len() != 6 {
            return Err(Error::Exec(format!("bad mac for {alias}: {mac:x?}")));
        }
        let mut tap_mac = [0u8; 6];
        tap_mac.copy_from_slice(mac);
        tap_mac[5] ^= 1;
        let addr = tap_mac
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":");
        // udev handles each new link after it appears, and systemd's default
        // policy has udev assign the link a MAC address then. Wait for udev
        // to finish with the tap before setting the address, or udev can
        // replace it.
        run(UDEVADM_BIN, &["settle"])?;
        run(IP_BIN, &["link", "set", "dev", name, "address", &addr])?;
    }
    run(IP_BIN, &["link", "set", "dev", name, "mtu", NODE_LINK_MTU])?;
    finish_link(name, alias)
}

/// Create a veth pair joining two SoftNPU endpoints.
pub(crate) fn create_veth(
    a: (&str, &str),
    b: (&str, &str),
) -> Result<(), Error> {
    delete_link(a.0)?;
    delete_link(b.0)?;
    run(
        IP_BIN,
        &["link", "add", a.0, "type", "veth", "peer", "name", b.0],
    )?;
    for name in [a.0, b.0] {
        run(IP_BIN, &["link", "set", "dev", name, "mtu", NODE_LINK_MTU])?;
    }
    finish_link(a.0, a.1)?;
    finish_link(b.0, b.1)
}

/// Join two taps point to point.
pub(crate) fn wire(a: &str, b: &str) -> Result<(), Error> {
    for (from, to) in [(a, b), (b, a)] {
        run(TC_BIN, &["qdisc", "add", "dev", from, "clsact"])?;
        run(
            TC_BIN,
            &[
                "filter", "add", "dev", from, "ingress", "matchall", "action",
                "mirred", "egress", "redirect", "dev", to,
            ],
        )?;
    }
    Ok(())
}

/// Create a macvtap on `host_ifx` for an external link.
pub(crate) fn create_macvtap(
    name: &str,
    alias: &str,
    host_ifx: &str,
) -> Result<(), Error> {
    delete_link(name)?;
    run(
        IP_BIN,
        &[
            "link", "add", "link", host_ifx, "name", name, "type", "macvtap",
            "mode", "bridge",
        ],
    )?;
    finish_link(name, alias)
}

/// The interface which has the IPv4 default route, if there is one.
pub(crate) fn default_route_ifx() -> Option<String> {
    let out = Command::new(IP_BIN)
        .args(["-4", "-o", "route", "show", "default"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut words = text.split_whitespace();
    words.find(|w| *w == "dev")?;
    words.next().map(str::to_string)
}

/// Device node of the zvol or snapshot `name`. illumos has a raw (`rdsk`) and
/// a block (`dsk`) node per volume whereas Linux has one.
pub(crate) fn zvol_dev(kind: &str, name: &str) -> Result<String, Error> {
    if !cfg!(target_os = "linux") {
        return Ok(format!("/dev/zvol/{kind}/{name}"));
    }
    // udev creates the node some time after the zfs command returns
    let dev = format!("/dev/zvol/{name}");
    let _ = Command::new(UDEVADM_BIN).arg("settle").output();
    for _ in 0..100 {
        if Path::new(&dev).exists() {
            return Ok(dev);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(Error::Exec(format!("{dev} did not appear")))
}
