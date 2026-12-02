//! Host-side plumbing for running a topology on Linux.
//!
//! On illumos, falcon builds links from simnets and vnics, and node disks from
//! ZFS clones. A Linux host can't, so the same topology is built from
//! tap devices and sparse file copies:
//!
//! - A viona endpoint is a multi-queue tap, which propolis attaches to through
//!   vhost-net.
//! - Two viona endpoints are joined by redirecting each tap's ingress to the
//!   other's egress to act as a wire.
//! - A SoftNPU endpoint facing a viona endpoint uses that endpoint's tap
//!   directly. Two SoftNPU endpoints are joined by a veth pair.
//! - An external link is a macvtap on the host interface.
//! - Images are raw files under the dataset directory, and a node's disk is a
//!   sparse copy of its image.
//!
//! Linux limits interface names to 15 bytes, so links get short hashed names
//! and carry the descriptive name as their alias (`ip link show`).

use std::process::Command;

use sha2::{Digest, Sha256};

use crate::error::Error;

const IP_BIN: &str = "ip";
const TC_BIN: &str = "tc";
const SYSCTL_BIN: &str = "sysctl";
const CP_BIN: &str = "cp";

/// Directory holding images and node disks when `FALCON_DATASET` is unset.
pub(crate) const DEFAULT_DATASET: &str = "/var/falcon";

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

/// Derive an interface name which fits Linux's limit from a descriptive one.
pub(crate) fn link_name(descriptive: &str) -> String {
    let hash = Sha256::digest(descriptive.as_bytes());
    format!("f{}", base16ct::lower::encode_string(&hash[..6]))
}

/// Remove a link if it exists.
pub(crate) fn delete_link(name: &str) {
    let _ = Command::new(IP_BIN).args(["link", "del", name]).output();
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
    delete_link(name);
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
        run(IP_BIN, &["link", "set", "dev", name, "address", &addr])?;
    }
    finish_link(name, alias)
}

/// Create a veth pair joining two SoftNPU endpoints.
pub(crate) fn create_veth(
    a: (&str, &str),
    b: (&str, &str),
) -> Result<(), Error> {
    delete_link(a.0);
    delete_link(b.0);
    run(
        IP_BIN,
        &["link", "add", a.0, "type", "veth", "peer", "name", b.0],
    )?;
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
    delete_link(name);
    run(
        IP_BIN,
        &[
            "link", "add", "link", host_ifx, "name", name, "type", "macvtap",
            "mode", "bridge",
        ],
    )?;
    finish_link(name, alias)
}

/// The interface carrying the IPv4 default route, if there is one.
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

/// Path of the raw file holding the base image `image`.
pub(crate) fn image_path(dataset: &str, image: &str) -> String {
    format!("{dataset}/img/{image}.raw")
}

/// Directory holding the node disks of a deployment.
pub(crate) fn topo_dir(dataset: &str, deployment: &str) -> String {
    format!("{dataset}/topo/{deployment}")
}

/// Give a node its disk: a sparse copy of the base image, grown to at least
/// `reserved_gb`. Returns the path of the disk.
pub(crate) fn create_backing(
    dataset: &str,
    image: &str,
    deployment: &str,
    node: &str,
    reserved_gb: usize,
) -> Result<String, Error> {
    let dir = topo_dir(dataset, deployment);
    std::fs::create_dir_all(&dir)?;
    let source = image_path(dataset, image);
    let backing = format!("{dir}/{node}.raw");
    run(
        CP_BIN,
        &["--reflink=auto", "--sparse=always", &source, &backing],
    )?;

    let file = std::fs::OpenOptions::new().write(true).open(&backing)?;
    let want = (reserved_gb as u64) << 30;
    if file.metadata()?.len() < want {
        file.set_len(want)?;
    }
    Ok(backing)
}
