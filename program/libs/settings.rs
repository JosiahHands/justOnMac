//! Applies the settings Just Cause 3 needs on a Mac.

use crate::game::Game;
use crate::{Error, Result};

/// Reported to fix a black screen at startup. Not yet tested with Bridgeplay.
pub const LAUNCH_OPTIONS: &str = "/borderless /windowed";

/// Applies the game's launch options and graphics settings.
///
/// TODO: confirm the settings by hand first, and back up any file we change.
pub fn apply(_game: &Game) -> Result<()> {
    Err(Error::NotImplemented("Applying game settings"))
}
