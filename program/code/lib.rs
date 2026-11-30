//! Setup steps for running the Steam version of Just Cause 3 on this Mac.

pub mod bridgeplay;
pub mod error;
pub mod game;
pub mod settings;
pub mod vdf;

use std::io::Write;
use std::path::Path;

pub use error::{Error, Result};

/// Runs each setup step in order, stopping at the first one that fails.
pub fn run(out: &mut impl Write, steam_dir: &Path) -> Result<()> {
    writeln!(out, "justOnMac: Just Cause 3 setup\n")?;

    writeln!(out, "[1/3] Finding Just Cause 3...")?;
    let game = game::find(steam_dir)?;
    writeln!(out, "      Found build {}", game.build_id)?;
    writeln!(out, "      {}", game.install_dir.display())?;

    writeln!(out, "[2/3] Setting up Bridgeplay...")?;
    bridgeplay::set_up()?;

    writeln!(out, "[3/3] Applying game settings...")?;
    settings::apply(&game)?;

    Ok(())
}
