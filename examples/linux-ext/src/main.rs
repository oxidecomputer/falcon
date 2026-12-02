// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! One Helios node with an external link on the host interface which has
//! the default route.

use libfalcon::{cli::run, error::Error, unit::gb, Runner};

#[tokio::main]
async fn main() -> Result<(), Error> {
    let mut d = Runner::new("ext");

    let solo = d.node("solo", "helios-3.0", 2, gb(2));
    d.default_ext_link(solo)?;

    run(&mut d).await?;
    Ok(())
}
