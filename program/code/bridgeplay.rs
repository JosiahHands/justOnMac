//! Sets up Bridgeplay, which lets Mac Steam run Windows games.

use crate::{Error, Result};

/// Downloads, verifies and opens Bridgeplay if it is not already set up.
///
/// TODO: use a fixed version, and verify the download before opening it.
/// Bridgeplay modifies Steam.app, so never start this during a Steam download.
pub fn set_up() -> Result<()> {
    Err(Error::NotImplemented("Bridgeplay setup"))
}
