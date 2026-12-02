// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Two Helios nodes joined by one link, with nothing that depends on the host
//! beyond what a Linux machine provides.

use libfalcon::{cli::run, error::Error, unit::gb, Runner};

#[tokio::main]
async fn main() -> Result<(), Error> {
    let mut d = Runner::new("duo");

    let violin = d.node("violin", "helios-3.0", 2, gb(2));
    let piano = d.node("piano", "helios-3.0", 2, gb(2));
    d.link(violin, piano);

    run(&mut d).await?;
    Ok(())
}
