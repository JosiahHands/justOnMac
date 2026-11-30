//! Setup steps for running the Steam version of Just Cause 3 on this Mac.

pub mod bridgeplay;
pub mod error;
pub mod game;
pub mod settings;

use std::io::Write;

pub use error::{Error, Result};

/// Runs each setup step in order, stopping at the first one that fails.
pub fn run(out: &mut impl Write) -> Result<()> {
    writeln!(out, "justOnMac: Just Cause 3 setup\n")?;

    writeln!(out, "[1/3] Finding Just Cause 3...")?;
    let game = game::find()?;

    writeln!(out, "[2/3] Setting up Bridgeplay...")?;
    bridgeplay::set_up()?;

    writeln!(out, "[3/3] Applying game settings...")?;
    settings::apply(&game)?;

    Ok(())
}
