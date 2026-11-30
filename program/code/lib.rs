//! Sets up the Steam version of Just Cause 3 to run on this Mac.
//!
//! Bridgeplay does the actual work of running the game. It adds Wine to Mac
//! Steam, so the game starts from Steam's Play button.

use std::fmt::Display;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::Chars;
use std::time::Duration;
use std::{env, fs, io, thread};

/// Errors are messages to show the user.
pub type Result<T> = std::result::Result<T, String>;

// Bridgeplay updates itself after it's installed. To change the version
// installed here, update both the URL and the checksum.
const BRIDGEPLAY_URL: &str =
    "https://github.com/raymondchins/Bridgeplay/releases/download/v0.7.71/Bridgeplay.zip";
const BRIDGEPLAY_SHA256: &str = "ca2ff64fefdb74f72cdda650c0f55fce03b74f1d44214e6aeb7a1ac81e6702ef";

/// Matches only apps signed with the Bridgeplay developer's Apple certificate.
const BRIDGEPLAY_SIGNATURE: &str = "=identifier \"com.bridgeplay.Bridgeplay\" \
    and anchor apple generic \
    and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
    and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
    and certificate leaf[subject.OU] = \"AF38EA29BA\"";

/// Everything setup reads or changes, so tests can use temporary folders.
pub struct Paths {
    /// Steam's data folder.
    pub steam_dir: PathBuf,
    pub steam_app: PathBuf,
    pub shortcut: PathBuf,
    /// Our program folder. Everything we download or save goes in here.
    pub program_dir: PathBuf,
}

impl Paths {
    pub fn for_this_mac() -> Result<Self> {
        let home = env::home_dir().ok_or("Your home folder could not be found.")?;
        // This program is in run/, next to program/. Looking for it from here
        // means the whole project can be moved.
        let program_dir = env::current_exe()
            .and_then(fs::canonicalize)
            .ok()
            .and_then(|exe| Some(exe.parent()?.parent()?.join("program")))
            .filter(|program| program.is_dir())
            .ok_or(
                "The program folder was not found. Keep justOnMac in the run folder, \
                 next to the program folder.",
            )?;
        Ok(Self {
            steam_dir: home.join("Library/Application Support/Steam"),
            steam_app: "/Applications/Steam.app".into(),
            shortcut: home.join("Applications/Just Cause 3.app"),
            program_dir,
        })
    }

    pub fn bridgeplay_app(&self) -> PathBuf {
        self.program_dir.join("libs/Bridgeplay.app")
    }

    /// Where files are saved before we change them.
    pub fn backups(&self) -> PathBuf {
        self.program_dir.join("backups")
    }
}

/// Runs the whole setup. It's safe to run again: finished steps are skipped.
pub fn set_up(paths: &Paths) -> Result<()> {
    println!("[1/3] Finding Just Cause 3...");
    let game = find_game(&paths.steam_dir)?;
    println!("      Found build {}", game.build_id);
    println!("      {}", game.install_dir.display());

    println!("[2/3] Setting up Bridgeplay...");
    if !paths.steam_app.is_dir() {
        return Err("Steam is not in the Applications folder. Move it there, \
                    then run this again."
            .into());
    }
    if bridgeplay_is_set_up(paths) {
        println!("      Already set up");
    } else {
        let app = paths.bridgeplay_app();
        if !app.exists() {
            install_bridgeplay(&app)?;
        }
        check_signature(&app)?;
        run_setup_assistant(paths)?;
    }

    // Keep this after Bridgeplay. Until Bridgeplay is in Steam, Steam needs
    // this setting to keep the Windows version of the game.
    println!("[3/3] Checking Steam's settings and the app shortcut...");
    if stop_forcing_windows(paths)? {
        println!("      Removed the setting that makes Steam act like it's on Windows");
        println!("      Original saved in {}", paths.backups().display());
    }
    if shortcut_opens_game(&paths.shortcut) {
        println!("      The shortcut in Applications already starts the game through Steam");
    } else {
        println!("      No working shortcut found. You can still press Play in Steam.");
    }
    Ok(())
}

// ---- Finding the game ----

/// Just Cause 3's app ID on Steam.
const GAME_ID: &str = "225540";

// Flags in the manifest's "StateFlags". Valve doesn't document these.
const FULLY_INSTALLED: u32 = 4;
const UPDATE_OPTIONAL: u32 = 16;
const APP_RUNNING: u32 = 64;

#[derive(Debug, PartialEq)]
pub struct Game {
    pub install_dir: PathBuf,
    /// Steam's build number, which identifies the installed version.
    pub build_id: String,
}

/// Looks for a ready-to-play copy of the game in every Steam library.
/// If no copy is ready, reports the first problem found. Only reads files.
pub fn find_game(steam_dir: &Path) -> Result<Game> {
    if !steam_dir.is_dir() {
        return Err(
            "Steam's folder was not found. Install Steam and open it once, \
                    then run this again."
                .into(),
        );
    }

    let mut libraries = vec![steam_dir.to_path_buf()];
    let path = steam_dir.join("steamapps/libraryfolders.vdf");
    if let Some(file) = read_vdf(&path)? {
        let Some(Vdf::Block(folders)) = file.get("libraryfolders") else {
            return Err(bad_file(&path, "\"libraryfolders\" is missing"));
        };
        let folders = folders.iter().filter_map(|(_, folder)| folder.text("path"));
        libraries.extend(folders.map(PathBuf::from));
    }

    let mut problem = None;
    for library in libraries {
        match find_game_in(&library) {
            Ok(Some(game)) => return Ok(game),
            Ok(None) => {}
            Err(error) => {
                problem.get_or_insert(error);
            }
        }
    }
    Err(problem.unwrap_or_else(|| {
        "Just Cause 3 was not found in Steam. Install it in Steam, then run this again. \
         If it is on an external drive, connect the drive first."
            .into()
    }))
}

/// Returns `None` if Steam doesn't list the game in this library.
fn find_game_in(library: &Path) -> Result<Option<Game>> {
    let steamapps = library.join("steamapps");
    let path = steamapps.join(format!("appmanifest_{GAME_ID}.acf"));
    let Some(file) = read_vdf(&path)? else {
        return Ok(None);
    };
    let field = |key: &str| {
        file.get("AppState")
            .and_then(|manifest| manifest.text(key))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| bad_file(&path, format!("{key:?} is missing")))
    };

    // Check Steam's status, not folder size or download progress. Steam
    // reserves the full disk space up front, and its saved progress can be out
    // of date. Any flag we don't know to be harmless means it isn't ready.
    let flags: u32 = field("StateFlags")?
        .parse()
        .map_err(|_| bad_file(&path, "\"StateFlags\" is not a valid number"))?;
    let harmless = FULLY_INSTALLED | UPDATE_OPTIONAL | APP_RUNNING;
    let build_id = field("buildid")?;
    if flags & FULLY_INSTALLED == 0 || flags & !harmless != 0 || build_id == "0" {
        return Err(
            "Just Cause 3 is not ready. Check Steam, let any download or update \
                    finish, then run this again."
                .into(),
        );
    }

    let install_dir = steamapps.join("common").join(field("installdir")?);
    if !install_dir.join("JustCause3.exe").is_file() {
        return Err(format!(
            "Steam says Just Cause 3 is installed, but JustCause3.exe is missing from {}. \
             In Steam, use \"Verify integrity of game files\", then run this again.",
            install_dir.display()
        ));
    }
    Ok(Some(Game {
        install_dir,
        build_id: build_id.to_owned(),
    }))
}

// ---- Bridgeplay ----

/// Checks that Bridgeplay is in Steam and is the default way to run Windows
/// games. Choosing that default is the last step of its Setup Assistant.
pub fn bridgeplay_is_set_up(paths: &Paths) -> bool {
    let steam = paths.steam_app.join("Contents");
    let loads_bridgeplay = fs::read(steam.join("Info.plist"))
        .is_ok_and(|plist| String::from_utf8_lossy(&plist).contains("notproton.dylib"));

    // Steam or Bridgeplay may be writing this file, so errors mean "not yet".
    let config = read_vdf(&paths.steam_dir.join("config/config.vdf"));
    let config = config.ok().flatten();
    let default_tool = config.as_ref().and_then(|config| {
        [
            "InstallConfigStore",
            "Software",
            "Valve",
            "Steam",
            "CompatToolMapping",
            "0",
        ]
        .iter()
        .try_fold(config, |block, key| block.get(key))?
        .text("name")
    });

    loads_bridgeplay
        && steam.join("MacOS/notproton.dylib").is_file()
        && default_tool.is_some_and(|tool| {
            let tools = paths.steam_dir.join("compatibilitytools.d");
            tool.starts_with("bridgeplay-proton") && tools.join(tool).is_dir()
        })
}

/// Downloads Bridgeplay, checks it, then moves it to `app`. The download is
/// kept in the same folder as `app` and deleted afterwards.
pub fn install_bridgeplay(app: &Path) -> Result<()> {
    let work = app.with_file_name("download");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).map_err(|error| failed("create", &work, error))?;

    let result = download_bridgeplay(&work).and_then(|downloaded| {
        // A move is all or nothing, so it can't leave a half-copied app behind.
        fs::rename(downloaded, app).map_err(|error| failed("install", app, error))
    });
    let _ = fs::remove_dir_all(&work);
    result
}

fn download_bridgeplay(work: &Path) -> Result<PathBuf> {
    let zip = work.join("Bridgeplay.zip");
    println!("      Downloading Bridgeplay (31 MB)...");
    download(BRIDGEPLAY_URL, &zip)?;

    let checksum = run(Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(&zip))?;
    if checksum.split_whitespace().next() != Some(BRIDGEPLAY_SHA256) {
        return Err(
            "The Bridgeplay download is damaged or has been changed, so it was \
                    not installed. Run this again to retry."
                .into(),
        );
    }

    run(Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&zip)
        .arg(work))?;
    let app = work.join("Bridgeplay.app");
    check_signature(&app)?;
    Ok(app)
}

fn download(url: &str, file: &Path) -> Result<()> {
    for attempt in 1..=5 {
        if attempt > 1 {
            println!("      The download was interrupted. Trying again...");
            thread::sleep(Duration::from_secs(2));
        }
        // "--continue-at -" resumes from what the last attempt downloaded.
        let status = Command::new("/usr/bin/curl")
            .args(["--disable", "--fail", "--location", "--progress-bar"])
            .args(["--proto", "=https", "--proto-redir", "=https", "--http1.1"])
            .args(["--connect-timeout", "20"])
            .args(["--speed-limit", "1024", "--speed-time", "60"])
            .args(["--continue-at", "-", "--output"])
            .arg(file)
            .arg(url)
            .status()
            .map_err(|error| format!("Could not start the download: {error}"))?;
        if status.success() {
            return Ok(());
        }
    }
    Err(
        "Bridgeplay could not be downloaded. Check your internet connection, \
         then run this again."
            .into(),
    )
}

/// Checks that the app is unmodified, comes from Bridgeplay's developer and is
/// allowed by macOS. macOS won't do this itself, because files downloaded with
/// curl aren't marked as coming from the internet.
pub fn check_signature(app: &Path) -> Result<()> {
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R", BRIDGEPLAY_SIGNATURE])
        .arg(app))
    .and_then(|_| {
        run(Command::new("/usr/sbin/spctl")
            .args(["--assess", "--type", "execute"])
            .arg(app))
    })
    .map(|_| ())
    .map_err(|error| {
        format!(
            "{} did not pass its security check, so it was not opened. {error}",
            app.display()
        )
    })
}

/// Opens Bridgeplay and waits for the user to finish its Setup Assistant.
fn run_setup_assistant(paths: &Paths) -> Result<()> {
    println!("      Opening Bridgeplay. It will change and re-sign your Steam app.");
    println!("      Follow its Setup Assistant, which may close Steam:");
    println!("      - On the Graphics step, download Apple's graphics if asked.");
    println!("      - If macOS asks, allow Bridgeplay under App Management.");
    println!("      - If the assistant doesn't appear, choose Setup > Setup Assistant");
    println!("        in the menu bar.");
    println!("      Waiting for you to finish...");

    // "open -W" keeps running until Bridgeplay quits.
    let mut bridgeplay = Command::new("/usr/bin/open")
        .arg("-W")
        .arg(paths.bridgeplay_app())
        .spawn()
        .map_err(|error| format!("Could not open Bridgeplay: {error}"))?;
    loop {
        // Check this first, so quitting Bridgeplay right after it finishes
        // still counts as finished.
        let closed = !matches!(bridgeplay.try_wait(), Ok(None));
        if bridgeplay_is_set_up(paths) {
            // This stops "open", not Bridgeplay.
            let _ = bridgeplay.kill();
            let _ = bridgeplay.wait();
            println!("      Bridgeplay is set up");
            return Ok(());
        }
        if closed {
            return Err("Bridgeplay closed before its setup was finished. \
                        Run this again to continue."
                .into());
        }
        thread::sleep(Duration::from_secs(2));
    }
}

// ---- Steam's settings and the shortcut ----

/// Removes the line in steam_dev.cfg that makes Steam act like it's on
/// Windows. Bridgeplay expects Steam to know it's on a Mac. Saves the original
/// first. Returns whether anything changed.
pub fn stop_forcing_windows(paths: &Paths) -> Result<bool> {
    let path = paths
        .steam_dir
        .join("Steam.AppBundle/Steam/Contents/MacOS/steam_dev.cfg");
    let Some(original) = read_file(&path)? else {
        return Ok(false);
    };
    let kept: String = original
        .split_inclusive('\n')
        .filter(|line| {
            let words: Vec<_> = line.split_whitespace().collect();
            words != ["@sSteamCmdForcePlatformType", "windows"]
        })
        .collect();
    if kept == original {
        return Ok(false);
    }

    let backup = paths.backups().join("steam_dev.cfg");
    if !backup.exists() {
        fs::create_dir_all(paths.backups())
            .and_then(|()| fs::write(&backup, &original))
            .map_err(|error| failed("save", &backup, error))?;
    }
    if kept.trim().is_empty() {
        fs::remove_file(&path)
    } else {
        fs::write(&path, kept)
    }
    .map_err(|error| failed("change", &path, error))?;
    Ok(true)
}

/// Steam's shortcut asks Steam to start the game, just like the Play button,
/// so it doesn't need replacing.
pub fn shortcut_opens_game(shortcut: &Path) -> bool {
    let link = format!("steam://run/{GAME_ID}");
    fs::read_to_string(shortcut.join("Contents/MacOS/run.sh"))
        .is_ok_and(|script| script.split_whitespace().any(|word| word == link))
}

// ---- Steam's file format ----

/// VDF, the text format Steam uses for its files. This supports only what
/// Steam writes: quoted keys, each with a quoted value or a `{ ... }` block.
#[derive(Debug, PartialEq)]
pub enum Vdf {
    Text(String),
    Block(Vec<(String, Vdf)>),
}

impl Vdf {
    /// Ignores case, because Steam is not consistent about it.
    pub fn get(&self, key: &str) -> Option<&Vdf> {
        let Vdf::Block(entries) = self else {
            return None;
        };
        let entry = entries
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key));
        entry.map(|(_, value)| value)
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Vdf::Text(text) => Some(text),
            Vdf::Block(_) => None,
        }
    }
}

pub fn parse_vdf(input: &str) -> Result<Vdf> {
    parse_block(&mut input.chars().peekable(), false)
}

fn parse_block(chars: &mut Peekable<Chars>, nested: bool) -> Result<Vdf> {
    let mut entries = Vec::new();
    loop {
        let key = match next_char(chars) {
            Some('"') => parse_text(chars)?,
            Some('}') if nested => return Ok(Vdf::Block(entries)),
            None if !nested => return Ok(Vdf::Block(entries)),
            None => return Err("the file ends too early".into()),
            Some(other) => return Err(format!("unexpected character {other:?}")),
        };
        let value = match next_char(chars) {
            Some('"') => Vdf::Text(parse_text(chars)?),
            Some('{') => parse_block(chars, true)?,
            _ => return Err(format!("{key:?} has no value")),
        };
        entries.push((key, value));
    }
}

/// Reads the rest of a quoted string, after its opening quote.
fn parse_text(chars: &mut Peekable<Chars>) -> Result<String> {
    let mut text = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(text),
            '\\' => match chars.next() {
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some(escaped @ ('"' | '\\')) => text.push(escaped),
                Some(other) => text.extend(['\\', other]),
                None => break,
            },
            _ => text.push(c),
        }
    }
    Err("a quoted value is not closed".into())
}

fn next_char(chars: &mut Peekable<Chars>) -> Option<char> {
    while chars.next_if(|c| c.is_whitespace()).is_some() {}
    chars.next()
}

// ---- Helpers ----

/// Returns `None` if the file doesn't exist.
fn read_vdf(path: &Path) -> Result<Option<Vdf>> {
    read_file(path)?
        .map(|text| parse_vdf(&text).map_err(|reason| bad_file(path, reason)))
        .transpose()
}

/// Returns `None` if the file doesn't exist.
fn read_file(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed("read", path, error)),
    }
}

/// Runs a command and returns what it prints, or its error message.
fn run(command: &mut Command) -> Result<String> {
    let output = command
        .output()
        .map_err(|error| format!("Could not run {:?}: {error}", command.get_program()))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn failed(action: &str, path: &Path, error: impl Display) -> String {
    format!("Could not {action} {}: {error}", path.display())
}

fn bad_file(path: &Path, reason: impl Display) -> String {
    format!("Could not understand {}: {reason}", path.display())
}
