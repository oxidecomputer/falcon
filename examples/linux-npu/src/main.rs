// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A SoftNPU switch node with two hosts on its ports.
//!
//! Expects a `cargo-bay` directory in the working directory holding `scadm`
//! and the P4 program for the switch node to load.

use libfalcon::{cli::run, error::Error, unit::gb, Runner};

#[tokio::main]
async fn main() -> Result<(), Error> {
    let mut d = Runner::new("npu");

    let sw = d.node("sw", "helios-3.0", 2, gb(2));
    let h1 = d.node("h1", "helios-3.0", 2, gb(2));
    let h2 = d.node("h2", "helios-3.0", 2, gb(2));

    d.softnpu_link(sw, h1, None, None);
    d.softnpu_link(sw, h2, None, None);
    d.mount("./cargo-bay", "/opt/cargo-bay", sw)?;

    run(&mut d).await?;
    Ok(())
}
