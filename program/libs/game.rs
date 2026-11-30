//! Finds the Steam install of Just Cause 3.

use std::path::PathBuf;

use crate::{Error, Result};

/// Just Cause 3's app ID on Steam.
pub const STEAM_APP_ID: u32 = 225540;

/// A fully downloaded copy of the game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    pub install_dir: PathBuf,
    pub build_id: String,
}

/// Finds the installed game and its version.
///
/// TODO: read Steam's app manifest. Use its status to check that the download
/// is finished, because Steam reserves the full disk space up front.
pub fn find() -> Result<Game> {
    Err(Error::NotImplemented("Finding the game"))
}
