//! Finds the Steam install of Just Cause 3. Only reads files.

use std::path::{Path, PathBuf};
use std::{env, fs, io};

use crate::vdf::{self, Block};
use crate::{Error, Result};

/// Just Cause 3's app ID on Steam.
pub const STEAM_APP_ID: u32 = 225540;

const GAME_EXE: &str = "JustCause3.exe";

// Flags in the manifest's "StateFlags". Valve doesn't document these.
const FULLY_INSTALLED: u32 = 4;
const UPDATE_OPTIONAL: u32 = 16;
const APP_RUNNING: u32 = 64;

/// A fully downloaded copy of the game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    pub install_dir: PathBuf,
    /// Steam's build number, which identifies the installed version.
    pub build_id: String,
}

/// Where Steam keeps its files on a Mac.
pub fn default_steam_dir() -> Result<PathBuf> {
    let home = env::home_dir().ok_or(Error::HomeNotFound)?;
    Ok(home.join("Library/Application Support/Steam"))
}

/// Looks for a ready-to-play copy of the game in every Steam library.
///
/// If no copy is ready, reports the first problem found.
pub fn find(steam_dir: &Path) -> Result<Game> {
    if !steam_dir.is_dir() {
        return Err(Error::SteamNotFound(steam_dir.to_path_buf()));
    }

    let mut problem = None;
    for library in libraries(steam_dir)? {
        match find_in_library(&library) {
            Ok(Some(game)) => return Ok(game),
            Ok(None) => {}
            Err(error) => {
                problem.get_or_insert(error);
            }
        }
    }
    Err(problem.unwrap_or(Error::GameNotFound))
}

/// Steam's own folder, plus any libraries on other drives or in other folders.
fn libraries(steam_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut libraries = vec![steam_dir.to_path_buf()];

    let path = steam_dir.join("steamapps/libraryfolders.vdf");
    let Some(file) = read_vdf(&path)? else {
        return Ok(libraries);
    };
    let folders = file
        .block("libraryfolders")
        .ok_or_else(|| bad_file(&path, "\"libraryfolders\" is missing"))?;

    for folder in folders.blocks().filter_map(|folder| folder.text("path")) {
        let folder = PathBuf::from(folder);
        if !libraries.contains(&folder) {
            libraries.push(folder);
        }
    }
    Ok(libraries)
}

/// Returns `None` if Steam doesn't list the game in this library.
fn find_in_library(library: &Path) -> Result<Option<Game>> {
    let steamapps = library.join("steamapps");
    let path = steamapps.join(format!("appmanifest_{STEAM_APP_ID}.acf"));
    let Some(file) = read_vdf(&path)? else {
        return Ok(None);
    };
    let manifest = file
        .block("AppState")
        .ok_or_else(|| bad_file(&path, "\"AppState\" is missing"))?;
    let field = |key: &str| {
        manifest
            .text(key)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| bad_file(&path, &format!("{key:?} is missing")))
    };

    let flags = field("StateFlags")?
        .parse()
        .map_err(|_| bad_file(&path, "\"StateFlags\" is not a valid number"))?;
    let build_id = field("buildid")?;
    if !is_ready(flags) || build_id == "0" {
        return Err(Error::GameNotReady);
    }

    let install_dir = steamapps.join("common").join(field("installdir")?);
    let exe = install_dir.join(GAME_EXE);
    if !exe.is_file() {
        return Err(Error::GameFileMissing(exe));
    }

    Ok(Some(Game {
        install_dir,
        build_id: build_id.to_owned(),
    }))
}

/// Checks Steam's status, not folder size or download progress. Steam reserves
/// the full disk space up front, and its saved progress can be out of date.
///
/// Any flag we don't know to be harmless means the game isn't ready.
fn is_ready(flags: u32) -> bool {
    let harmless = FULLY_INSTALLED | UPDATE_OPTIONAL | APP_RUNNING;
    flags & FULLY_INSTALLED != 0 && flags & !harmless == 0
}

/// Returns `None` if the file doesn't exist.
fn read_vdf(path: &Path) -> Result<Option<Block>> {
    match fs::read_to_string(path) {
        Ok(text) => vdf::parse(&text)
            .map(Some)
            .map_err(|reason| bad_file(path, &reason)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::ReadFile {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn bad_file(path: &Path, reason: &str) -> Error {
    Error::BadSteamFile {
        path: path.to_path_buf(),
        reason: reason.to_owned(),
    }
}
