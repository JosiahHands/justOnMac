use std::path::PathBuf;
use std::{fmt, io};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// A setup step that has not been built yet.
    NotImplemented(&'static str),
    HomeNotFound,
    SteamNotFound(PathBuf),
    GameNotFound,
    /// Steam lists the game but has not finished installing or updating it.
    GameNotReady,
    /// Steam says the game is installed, but this file is missing.
    GameFileMissing(PathBuf),
    /// One of Steam's files does not contain what we expect.
    BadSteamFile {
        path: PathBuf,
        reason: String,
    },
    ReadFile {
        path: PathBuf,
        source: io::Error,
    },
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotImplemented(step) => write!(f, "{step} is not built yet"),
            Self::HomeNotFound => write!(f, "Your home folder could not be found."),
            Self::SteamNotFound(path) => write!(
                f,
                "Steam's folder was not found at {}. Install Steam and open it once, \
                 then run this again.",
                path.display()
            ),
            Self::GameNotFound => write!(
                f,
                "Just Cause 3 was not found in Steam. Install it in Steam, then run this \
                 again. If it is on an external drive, connect the drive first."
            ),
            Self::GameNotReady => write!(
                f,
                "Just Cause 3 is not ready. Check Steam, let any download or update \
                 finish, then run this again."
            ),
            Self::GameFileMissing(path) => write!(
                f,
                "Steam says Just Cause 3 is installed, but {} is missing. In Steam, use \
                 \"Verify integrity of game files\", then run this again.",
                path.display()
            ),
            Self::BadSteamFile { path, reason } => {
                write!(f, "Could not understand {}: {reason}", path.display())
            }
            Self::ReadFile { path, source } => {
                write!(f, "Could not read {}: {source}", path.display())
            }
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadFile { source, .. } => Some(source),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
