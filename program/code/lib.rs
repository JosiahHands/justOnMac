//! Sets up the Steam version of Just Cause 3 to run on this Mac.
//!
//! justOnMac runs the game itself, with its own Windows code (see windows/).
//! Setup sets Steam to act like it's on Windows, so Steam downloads and
//! updates the Windows version, and sets the game's launch option so that
//! Steam's Play button starts it with justOnMac.

pub mod frames;
pub mod launcher;
pub mod mac;
pub mod objc;
pub mod windows;

use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::iter::Peekable;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{self, Command};
use std::str::Chars;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use std::{env, fs, thread};

/// Errors are messages to show the user.
pub type Result<T> = std::result::Result<T, String>;

/// Everything setup uses outside its own code, so tests can replace it.
pub struct Paths {
    /// Whether this Mac has Apple Silicon, instead of an Intel processor.
    pub apple_silicon: bool,
    /// This Mac's macOS version, such as "26.6.2".
    pub macos: String,
    /// Steam's data folder.
    pub steam_dir: PathBuf,
    pub steam_app: PathBuf,
    pub shortcut: PathBuf,
    /// Our program folder. Everything we save goes in here.
    pub program_dir: PathBuf,
    /// How setup opens and finds other apps.
    pub system: System,
    /// Exists if Apple's Rosetta is installed.
    pub rosetta: PathBuf,
    /// Shows messages in the app's window, instead of printing them.
    pub window: Option<fn(Message)>,
}

/// How setup opens and finds other apps. Tests replace these, so they can't
/// open or close real apps.
pub struct System {
    /// Opens a link, like `open [-g] [-a app] link`. With `in_background`,
    /// the app isn't brought to the front.
    pub open_url: Box<OpenUrl>,
    /// Whether this user has a program with this name open.
    pub is_running: Box<IsRunning>,
}

pub type OpenUrl = dyn Fn(&str, Option<&Path>, bool) -> Result<()>;
pub type IsRunning = dyn Fn(u32, &str) -> Result<bool>;

impl System {
    /// The real ones, which use macOS.
    pub fn for_this_mac() -> Self {
        Self {
            open_url: Box::new(mac::open_url),
            is_running: Box::new(|user, name| {
                Ok(mac::processes()
                    .iter()
                    .any(|process| process.uid == user && process.name == name))
            }),
        }
    }
}

/// What setup tells the user as it runs.
pub enum Message<'a> {
    /// What it's doing now.
    Status(&'a str),
}

impl Paths {
    pub fn for_this_mac() -> Result<Self> {
        let home = env::home_dir().ok_or("Your home folder could not be found.")?;
        let support = home.join("Library/Application Support");
        let program_dir = env::current_exe()
            .and_then(fs::canonicalize)
            .ok()
            .and_then(|exe| program_dir_for(&exe, &home))
            .ok_or("The folder that justOnMac is in could not be found.")?;
        // This program can't just check which version of itself is running,
        // because Apple Silicon Macs can run the Intel version. Intel Macs
        // don't have this setting, so checking it fails.
        let apple_silicon = mac::apple_silicon();
        let macos = mac::macos_version().ok_or("This Mac's macOS version could not be found.")?;
        Ok(Self {
            apple_silicon,
            macos,
            steam_dir: support.join("Steam"),
            steam_app: "/Applications/Steam.app".into(),
            shortcut: home.join("Applications/Just Cause 3.app"),
            program_dir,
            system: System::for_this_mac(),
            rosetta: "/Library/Apple/usr/libexec/oah/libRosettaRuntime".into(),
            window: None,
        })
    }

    /// Where files are saved before we change them.
    pub fn backups(&self) -> PathBuf {
        self.program_dir.join("backups")
    }

    /// The copy of this program that Steam starts the game with.
    pub fn launcher(&self) -> PathBuf {
        self.steam_dir
            .join("compatibilitytools.d")
            .join(LAUNCHER_TOOL)
            .join("run")
    }

    /// Messages can use more than one line. Spaces at the start of a line are
    /// only for Terminal.
    fn show(&self, message: &str) {
        match self.window {
            Some(show) => {
                let words: Vec<_> = message.split_whitespace().collect();
                show(Message::Status(&words.join(" ")));
            }
            None => println!("{message}"),
        }
    }
}

/// Chooses where this program saves files. In the project, that's the program
/// folder next to run/. Otherwise, it's a program folder next to this program
/// if it has already used one, so it can be moved. If not, it's in the user's
/// home folder. It can't always be next to this program, because macOS can run
/// a downloaded app from a temporary folder that can't be changed.
pub fn program_dir_for(exe: &Path, home: &Path) -> Option<PathBuf> {
    // If this is the app, use the folder that the whole app is in.
    let app = exe
        .ancestors()
        .find(|path| path.extension().is_some_and(|end| end == "app"));
    let folder = app.unwrap_or(exe).parent()?;
    if folder.ends_with("run") {
        let project = folder.with_file_name("program");
        if project.is_dir() {
            return Some(project);
        }
    }
    let next_to_this = folder.join("program");
    if next_to_this.join(".lock").exists() {
        return Some(next_to_this);
    }
    Some(home.join("justOnMac/program"))
}

/// Checks that justOnMac can run the game on this Mac. If it can't, explains
/// why and lists other options. Only this check depends on the Mac, because
/// setup itself also works on Intel Macs and older versions of macOS.
pub fn check_mac(paths: &Paths) -> Result<()> {
    if !paths.apple_silicon {
        return Err("\
This Mac has an Intel processor. justOnMac only runs the game on Apple Silicon
so far, so updating macOS won't help. Nothing was changed.

Other options, which justOnMac can't set up:
- Boot Camp: installs Windows 10 on many Intel Macs, so the game can run
  directly in Windows. https://support.apple.com/102622
- GeForce NOW: plays your Steam copy on NVIDIA's servers.
  https://www.nvidia.com/geforce-now/
- CrossOver: a paid app with a free trial. We found no reports of this game
  working with it on Intel. https://www.codeweavers.com/crossover

More about these: https://github.com/JosiahHands/justOnMac#other-options"
            .into());
    }
    let version = paths.macos.split('.').next();
    let version: u32 = version
        .and_then(|version| version.parse().ok())
        .ok_or_else(|| format!("Could not understand the macOS version {:?}.", paths.macos))?;
    if version < 26 {
        return Err(format!(
            "\
This Mac has macOS {}. justOnMac, which runs the game, needs macOS 26 or
later. Nothing was changed.

Apple's list of Macs that can use macOS 26 goes back to the first Apple Silicon
Macs. Update macOS for free in Software Update, then run this again.
https://support.apple.com/122867

If you can't update, here are other options, which justOnMac can't set up:
- CrossOver: a paid app with a free trial. Players say this game works with it
  on macOS 26. We found no reports for older versions.
  https://www.codeweavers.com/crossover
- GeForce NOW: plays your Steam copy on NVIDIA's servers.
  https://www.nvidia.com/geforce-now/

More about these: https://github.com/JosiahHands/justOnMac#other-options",
            paths.macos
        ));
    }
    Ok(())
}

/// Sets up anything that's missing. Before changing anything, gives `approve`
/// a list of the changes.
pub fn install(paths: &Paths, approve: impl FnOnce(&str) -> Result<()>) -> Result<()> {
    // Do this first, so nothing is created on a Mac that isn't supported.
    check_mac(paths)?;

    // Keep this until setup finishes, so another copy of this program can't
    // act on old checks or open Steam while it's being changed.
    let _lock = lock(paths)?;

    if !paths.steam_dir.is_dir() || !paths.steam_app.is_dir() {
        return Err(
            "Steam was not found. Install it in the Applications folder, open it, \
             sign in, quit it, then run this again."
                .into(),
        );
    }
    if local_configs(paths).is_empty() {
        return Err(
            "Steam hasn't saved your account's settings yet. Open Steam, sign in, \
             quit it, then run this again."
                .into(),
        );
    }

    paths.show("[1/3] Finding Just Cause 3...");
    match find_game(&paths.steam_dir) {
        Ok(game) => {
            paths.show(&format!("      Found build {}", game.build_id));
            paths.show(&format!("      {}", game.install_dir.display()));
        }
        // Steam can only download it once it acts like it's on Windows.
        Err(_) => paths.show("      Not ready yet. Steam can install or finish it after setup."),
    }

    let needs_windows_setting = !has_windows_setting(paths)?;
    let needs_rosetta = paths.apple_silicon && !paths.rosetta.exists();
    let needs_launcher = !launcher_is_set_up(paths);
    if needs_windows_setting || needs_rosetta || needs_launcher {
        approve(&changes(
            paths,
            needs_windows_setting,
            needs_rosetta,
            needs_launcher,
        ))?;
        set_up(paths, needs_windows_setting, needs_rosetta, needs_launcher)?;
    } else {
        paths.show("      Everything is already set up");
    }
    Ok(())
}

fn set_up(
    paths: &Paths,
    needs_windows_setting: bool,
    needs_rosetta: bool,
    needs_launcher: bool,
) -> Result<()> {
    paths.show("[2/3] Getting everything ready...");
    if needs_rosetta {
        install_rosetta(paths)?;
    }

    paths.show("[3/3] Setting up Steam...");
    quit_steam(paths)?;
    // Only what's in the list the user approved. The Windows setting changes
    // all of Steam, so it's last: if anything before it fails, Steam is left
    // acting like it's on a Mac.
    if needs_launcher {
        set_up_launcher(paths)?;
        paths.show("      Set Just Cause 3 to start with justOnMac");
    }
    if needs_windows_setting {
        force_windows(paths)?;
        paths.show("      Set Steam to act like it's on Windows");
    }
    if shortcut_opens_game(&paths.shortcut) {
        paths.show("      The shortcut in Applications starts the game too");
    }
    Ok(())
}

/// Lists what setup changes. In each item, every line after the first starts
/// with two spaces.
fn changes(
    paths: &Paths,
    needs_windows_setting: bool,
    needs_rosetta: bool,
    needs_launcher: bool,
) -> String {
    let mut changes = "- Close Steam. Finish any other Steam downloads and games first.".to_owned();
    if needs_windows_setting {
        changes += &format!(
            "
- Set Steam to act like it's on Windows, so it can download and update
  Just Cause 3, which only has a Windows version. Steam then treats all your
  games as Windows games, so Mac games may not update, and Steam may not
  update itself, until you remove the setting. The setting file is backed up
  here first:
  {}",
            windows_backup(paths).display()
        );
    }
    if needs_rosetta {
        changes += "
- Install Apple's Rosetta, which runs the game's Intel code. Only continue if
  you've read and accept its license, which is listed here:
  https://www.apple.com/legal/sla/";
    }
    if needs_launcher {
        changes += "
- Add a copy of justOnMac to Steam, or update it, and set Just Cause 3's
  launch options to start the game with it, for every Steam account on this
  Mac. Any launch options you've added are kept.";
        if has_old_tools(paths) {
            changes += "
- Stop Steam from starting games with Bridgeplay or with justOnMac as a
  compatibility tool, as older versions of justOnMac set it up to.";
        }
    }
    changes
}

/// Lists the changes in Terminal, and continues only if the user types "y".
pub fn ask_for_approval(changes: &str, is_terminal: bool, input: &mut impl BufRead) -> Result<()> {
    if !is_terminal {
        return Err("Setup needs your approval. Run justOnMac in Terminal.".into());
    }
    print!(
        "
Before you continue, setup will:

{changes}

The README explains how to undo this.

Type y and press Return to continue: "
    );
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let _ = input.read_line(&mut answer);
    match answer.trim() {
        "y" | "Y" => Ok(()),
        _ => Err("You didn't approve the setup, so nothing was changed.".into()),
    }
}

/// What to tell the user when everything is ready.
pub fn ready_message(low_power_mode: bool) -> String {
    let mut message = "To play, open Steam, install Just Cause 3 if it isn't installed yet, \
                       and press Play."
        .to_owned();
    if low_power_mode {
        message += "\n\nLow Power Mode is on, which can slow the game down. For the best \
                    speed, plug in your Mac and turn it off in System Settings > Battery.";
    }
    message
}

/// Starts the game the same way as Steam's Play button.
pub fn start_game(paths: &Paths) -> Result<()> {
    // Don't open Steam while another copy of this program is changing it.
    let _lock = lock(paths)?;
    let link = format!("steam://run/{GAME_ID}");
    (paths.system.open_url)(&link, Some(&paths.steam_app), false)
        .map_err(|error| format!("Steam could not be opened. {error}"))
}

/// Keeps other copies of this program from making changes until it's dropped.
pub struct Lock(Vec<File>);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the file isn't always enough. Another program that's just
        // starting can briefly share it, which would keep it locked.
        for file in &self.0 {
            let _ = file.unlock();
        }
    }
}

/// Stops two copies of this program from making changes at the same time.
/// Copies in different folders, such as a download and one built in the
/// project, have different program folders but change the same Steam, so
/// Steam's folder is locked too. Locking the folder itself adds nothing to
/// it.
pub fn lock(paths: &Paths) -> Result<Lock> {
    let path = paths.program_dir.join(".lock");
    // A downloaded copy doesn't have a program folder until its first run.
    let file = fs::create_dir_all(&paths.program_dir)
        .and_then(|()| File::create(&path))
        .map_err(|error| failed("create", &path, error))?;
    let mut files = vec![file];
    if paths.steam_dir.is_dir() {
        let steam = File::open(&paths.steam_dir)
            .map_err(|error| failed("open", &paths.steam_dir, error))?;
        files.push(steam);
    }
    for file in &files {
        file.try_lock()
            .map_err(|_| "justOnMac is already running. Let it finish first.")?;
    }
    Ok(Lock(files))
}

/// The user accepts Rosetta's license when they approve the setup.
fn install_rosetta(paths: &Paths) -> Result<()> {
    paths.show("      Installing Apple's Rosetta...");
    run(Command::new("/usr/sbin/softwareupdate").args(["--install-rosetta", "--agree-to-license"]))
        .map(|_| ())
        .map_err(|error| {
            format!("Rosetta could not be installed. Run this again to retry. {error}")
        })
}

// ---- Finding the game ----

/// Just Cause 3's app ID on Steam.
pub const GAME_ID: &str = "225540";

// Flags in the manifest's "StateFlags". Valve doesn't document these.
const FULLY_INSTALLED: u32 = 4;
const UPDATE_OPTIONAL: u32 = 16;
const APP_RUNNING: u32 = 64;

#[derive(Debug, PartialEq)]
pub struct Game {
    pub install_dir: PathBuf,
    /// Steam's build number, which identifies the installed version.
    pub build_id: String,
    /// Steam's record of this install.
    pub manifest: PathBuf,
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

    // These become part of file paths, so make sure they can't lead elsewhere.
    if !build_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad_file(&path, "\"buildid\" is not a valid number"));
    }
    let folder = Path::new(field("installdir")?);
    let parts: Vec<_> = folder.components().collect();
    if !matches!(parts[..], [Component::Normal(_)]) {
        return Err(bad_file(&path, "\"installdir\" is not a folder name"));
    }

    let install_dir = steamapps.join("common").join(folder);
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
        manifest: path.clone(),
    }))
}

// ---- The launcher ----

/// The launcher's folder in Steam. Steams that older versions of justOnMac
/// set up start the game through it as a compatibility tool, so it keeps
/// that name and those files. Steam only finds a game's Windows saves, which
/// Steam Cloud needs, if the tool's name contains "proton".
pub const LAUNCHER_TOOL: &str = "justonmac-proton";

const LAUNCHER_MANIFEST: &str = r#""manifest"
{
  "version" "2"
  "commandline" "/run %verb%"
}
"#;

/// Files that older versions of the launcher saved, when it started the game
/// with Bridgeplay. Some had details of the last launch.
const OLD_LAUNCHER_FILES: [&str; 6] = [
    "launch",
    "launch.partial",
    "install-check",
    "closing.lock",
    "game-vsync-off",
    "recorder",
];

/// Where the launch options are, in each account's localconfig.vdf.
const LAUNCH_OPTIONS: [&str; 7] = [
    "UserLocalConfigStore",
    "Software",
    "Valve",
    "Steam",
    "apps",
    GAME_ID,
    "LaunchOptions",
];

/// Each Steam account's own settings on this Mac, which include its launch
/// options.
pub fn local_configs(paths: &Paths) -> Vec<PathBuf> {
    let Ok(folders) = fs::read_dir(paths.steam_dir.join("userdata")) else {
        return Vec::new();
    };
    let mut found: Vec<_> = folders
        .flatten()
        .filter(|folder| {
            let name = folder.file_name();
            let name = name.as_encoded_bytes();
            !name.is_empty() && name.iter().all(u8::is_ascii_digit)
        })
        .map(|folder| folder.path().join("config/localconfig.vdf"))
        .filter(|path| path.is_file())
        .collect();
    found.sort();
    found
}

/// Steam's own settings, which include the compatibility tool each game
/// uses.
fn steam_config(paths: &Paths) -> PathBuf {
    paths.steam_dir.join("config/config.vdf")
}

/// The start of the names of Bridgeplay's compatibility tools.
const BRIDGEPLAY_TOOLS: &str = "bridgeplay-proton-";

/// The launcher is a copy of this program, so it needs replacing after an
/// update. This compares their versions because the app and the Terminal
/// version are signed differently. Every account's launch options must
/// start the game with it, and Steam mustn't start it with an old tool.
pub fn launcher_is_set_up(paths: &Paths) -> bool {
    let run = paths.launcher();
    let Some(folder) = run.parent() else {
        return false;
    };
    let same = |name: &str, text: &str| {
        fs::read_to_string(folder.join(name)).is_ok_and(|saved| saved == text)
    };
    same("toolmanifest.vdf", LAUNCHER_MANIFEST)
        && same("compatibilitytool.vdf", &launcher_description())
        && same("version", env!("CARGO_PKG_VERSION"))
        && run.is_file()
        && !local_configs(paths).is_empty()
        && settings_changes(paths, &run).is_ok_and(|changes| changes.is_empty())
}

/// Whether Steam is set to start games with a tool that older versions set
/// up.
fn has_old_tools(paths: &Paths) -> bool {
    read_file(&steam_config(paths))
        .ok()
        .flatten()
        .is_some_and(|config| without_old_tools(&config).is_ok_and(|changed| changed.is_some()))
}

/// A change to one of Steam's settings files, checked but not saved yet.
struct SettingsChange {
    path: PathBuf,
    before: String,
    after: String,
}

/// Every change the launcher needs in Steam's settings. Checks all of them
/// before any is saved, so a file that can't be read or understood stops
/// setup before it changes anything.
fn settings_changes(paths: &Paths, run: &Path) -> Result<Vec<SettingsChange>> {
    let mut changes = Vec::new();
    for path in local_configs(paths) {
        let before = read_file(&path)?.ok_or_else(|| bad_file(&path, "it is missing"))?;
        if let Some(after) = with_launch_option(&before, run).map_err(|why| bad_file(&path, why))? {
            changes.push(SettingsChange {
                path,
                before,
                after,
            });
        }
    }
    let path = steam_config(paths);
    if let Some(before) = read_file(&path)?
        && let Some(after) = without_old_tools(&before).map_err(|why| bad_file(&path, why))?
    {
        changes.push(SettingsChange {
            path,
            before,
            after,
        });
    }
    Ok(changes)
}

fn launcher_description() -> String {
    format!(
        r#""compatibilitytools"
{{
  "compat_tools"
  {{
    "{LAUNCHER_TOOL}"
    {{
      "install_path" "."
      "display_name" "justOnMac"
      "from_oslist" "windows"
      "to_oslist" "macos"
    }}
  }}
}}
"#
    )
}

/// Adds the launcher to Steam, then sets every account's launch options to
/// start the game with it, and stops Steam from starting it with the
/// compatibility tools that older versions set up. Steam must be closed,
/// because it replaces its settings when it closes.
pub fn set_up_launcher(paths: &Paths) -> Result<()> {
    if steam_is_running(paths)? {
        return Err("Steam was opened during setup. Quit it, then run this again.".into());
    }
    let run = paths.launcher();
    let changes = settings_changes(paths, &run)?;
    let folder = run.parent().unwrap_or(&paths.steam_dir).to_path_buf();
    // Write a new file instead of copying this one, so it doesn't keep the
    // download's details. Use another name first, in case this is interrupted.
    let install = || {
        let program = fs::read(env::current_exe()?)?;
        fs::create_dir_all(&folder)?;
        let partial = partial_path(&run);
        let saved = fs::write(&partial, program)
            .and_then(|()| fs::set_permissions(&partial, fs::Permissions::from_mode(0o755)))
            .and_then(|()| fs::rename(&partial, &run));
        if saved.is_err() {
            let _ = fs::remove_file(&partial);
        }
        saved?;
        write_file(&folder.join("version"), env!("CARGO_PKG_VERSION"))?;
        write_file(&folder.join("toolmanifest.vdf"), LAUNCHER_MANIFEST)?;
        write_file(
            &folder.join("compatibilitytool.vdf"),
            &launcher_description(),
        )
    };
    install().map_err(|error: io::Error| failed("add the launcher to", &folder, error))?;
    for old in OLD_LAUNCHER_FILES {
        remove_folder(&folder.join(old));
        let _ = fs::remove_file(folder.join(old));
    }

    for change in &changes {
        save_settings(paths, change)?;
    }
    Ok(())
}

/// Saves one of Steam's settings files. These have the accounts' settings,
/// and config.vdf can include sign-in details, so they're never copied
/// anywhere else.
fn save_settings(paths: &Paths, change: &SettingsChange) -> Result<()> {
    let SettingsChange {
        path,
        before,
        after,
    } = change;
    let mode = fs::metadata(path).map(|file| file.permissions());
    // A name of its own, so another program can't change it.
    let partial = partial_path(path);
    let save = || {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&partial)?;
        fs::set_permissions(&partial, mode?)?;
        file.write_all(after.as_bytes())?;
        file.sync_all()?;
        drop(file);
        if fs::read_to_string(&partial)? != *after {
            return Err(io::Error::other("it changed while it was being saved"));
        }
        // Check again just before replacing it. If Steam changed its
        // settings, keep them.
        if steam_is_running(paths).unwrap_or(true)
            || read_file(path).ok().flatten() != Some(before.clone())
        {
            return Err(io::Error::other(
                "Steam was opened during setup. Quit it, then run this again.",
            ));
        }
        fs::rename(&partial, path)
    };
    save().map_err(|error| {
        let _ = fs::remove_file(&partial);
        failed("change", path, error)
    })
}

/// The launch option that starts the game with `run`, keeping the user's
/// own options. `%command%` is the game, which Steam replaces.
pub fn launch_option(old: &str, run: &Path) -> String {
    let ours = shell_quote(&run.to_string_lossy());
    let mut kept = without_old_option(old);
    // Ours must come just before the game, or Steam doesn't start the game
    // with it. If it's anywhere else, such as after `%command%` was removed,
    // it's moved there.
    if kept.contains(&format!("{ours} %command%")) {
        return kept;
    }
    while let Some(at) = kept.find(&ours) {
        let end = at + ours.len();
        let end = kept[end..]
            .find(|c: char| !c.is_whitespace())
            .map_or(kept.len(), |next| end + next);
        kept.replace_range(at..end, "");
    }
    let kept = kept.trim();
    match kept.find("%command%") {
        Some(at) => format!("{}{ours} {}", &kept[..at], &kept[at..]),
        None if kept.is_empty() => format!("{ours} %command%"),
        None => format!("{ours} %command% {kept}"),
    }
}

/// Removes `JUSTONMAC_WITHOUT_WINE=1`, the launch option that chose our own
/// Windows code while Bridgeplay was the default.
fn without_old_option(old: &str) -> String {
    let name = "JUSTONMAC_WITHOUT_WINE=";
    let mut text = old.to_owned();
    let mut from = 0;
    while let Some(found) = text[from..].find(name) {
        let start = from + found;
        let after_space = text[..start]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        if !after_space {
            from = start + name.len();
            continue;
        }
        let word_end = text[start..]
            .find(char::is_whitespace)
            .map_or(text.len(), |end| start + end);
        let end = text[word_end..]
            .find(|c: char| !c.is_whitespace())
            .map_or(text.len(), |next| word_end + next);
        text.replace_range(start..end, "");
        from = start;
    }
    text
}

/// Quotes a path for the shell that Steam runs launch options with.
fn shell_quote(text: &str) -> String {
    let mut quoted = "\"".to_owned();
    for c in text.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

/// Sets only this game's launch options in an account's settings, and
/// leaves the rest exactly the same. Checks the result before returning it.
/// Returns `None` if they already start the game with `run`.
pub fn with_launch_option(config: &str, run: &Path) -> Result<Option<String>> {
    let before = parse_vdf(config)?;
    let mut found = Some(&before);
    for key in LAUNCH_OPTIONS {
        found = found.and_then(|block| block.get(key));
    }
    let old = match found {
        Some(Vdf::Text(text)) => Some(text.as_str()),
        Some(Vdf::Block(_)) => return Err("\"LaunchOptions\" is not a value".into()),
        None => None,
    };
    let wanted = launch_option(old.unwrap_or_default(), run);
    if old == Some(wanted.as_str()) {
        return Ok(None);
    }

    // Finds each key in turn. The first one that's missing, and the ones
    // after it, are added at the start of the last block that was found.
    let tokens = vdf_tokens(config)?;
    let mut at = 0;
    let mut open = None;
    let mut changed = None;
    for (depth, key) in LAUNCH_OPTIONS.iter().enumerate() {
        let last = depth == LAUNCH_OPTIONS.len() - 1;
        match find_entry(&tokens, at, key).map(|value| (value, &tokens[value])) {
            Some((value, Token::Open(position))) if !last => {
                open = Some(*position + 1);
                at = value + 1;
            }
            Some((_, Token::Text { start, end, .. })) if last => {
                let value = format!("\"{}\"", vdf_escape(&wanted));
                changed = Some(format!("{}{value}{}", &config[..*start], &config[*end..]));
                break;
            }
            Some(_) => return Err(format!("{key:?} is not where Steam keeps it")),
            None => {
                let at = open.ok_or_else(|| format!("{key:?} is missing"))?;
                let entries = nested_entries(&LAUNCH_OPTIONS[depth..], &wanted, depth);
                changed = Some(format!("{}{entries}{}", &config[..at], &config[at..]));
                break;
            }
        }
    }
    let changed = changed.ok_or("the launch options couldn't be found")?;
    let expected = with_value(before, &LAUNCH_OPTIONS, &wanted);
    if parse_vdf(&changed).ok() != Some(expected) {
        return Err("the launch options couldn't be changed safely".into());
    }
    Ok(Some(changed))
}

/// The keys inside each other, ending with the value, indented with tabs
/// like Steam's own files.
fn nested_entries(keys: &[&str], value: &str, depth: usize) -> String {
    let tabs = "\t".repeat(depth);
    match keys {
        [key] => format!("\n{tabs}\"{key}\"\t\t\"{}\"", vdf_escape(value)),
        [key, rest @ ..] => format!(
            "\n{tabs}\"{key}\"\n{tabs}{{{}\n{tabs}}}",
            nested_entries(rest, value, depth + 1)
        ),
        [] => String::new(),
    }
}

/// `vdf` with the value at `keys` set, as `with_launch_option` changes the
/// text: an existing value is replaced, and missing keys are added first.
fn with_value(vdf: Vdf, keys: &[&str], value: &str) -> Vdf {
    let Some((key, rest)) = keys.split_first() else {
        return Vdf::Text(value.to_owned());
    };
    let Vdf::Block(mut entries) = vdf else {
        return vdf;
    };
    match entries
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case(key))
    {
        Some(at) => {
            let (name, inner) = entries.remove(at);
            entries.insert(at, (name, with_value(inner, rest, value)));
        }
        None => {
            let inner = with_value(Vdf::Block(Vec::new()), rest, value);
            entries.insert(0, ((*key).to_owned(), inner));
        }
    }
    Vdf::Block(entries)
}

// ---- Compatibility tools that older versions set up ----

/// Where Steam keeps the compatibility tool for each game, in config.vdf.
const TOOL_MAPPING: [&str; 5] = [
    "InstallConfigStore",
    "Software",
    "Valve",
    "Steam",
    "CompatToolMapping",
];

/// Whether Steam must stop starting `game` with `tool`. Older versions of
/// justOnMac set up Bridgeplay's tools, which Bridgeplay used as the default
/// for every Windows game ("0"), and the launcher as this game's tool. The
/// launch option starts the game now, and the README says to delete those
/// tools, so Steam mustn't look for them.
fn is_old_tool(game: &str, tool: &str) -> bool {
    tool.starts_with(BRIDGEPLAY_TOOLS) || (game == GAME_ID && tool == LAUNCHER_TOOL)
}

fn is_old_entry((game, tool): &(String, Vdf)) -> bool {
    tool.text("name")
        .is_some_and(|name| is_old_tool(game, name))
}

/// Removes only the entries in Steam's settings that start games with the
/// tools that older versions set up, and leaves the rest exactly the same.
/// Checks the result before returning it. Returns `None` if there are none.
pub fn without_old_tools(config: &str) -> Result<Option<String>> {
    // Most Steams have never had them, so their settings needn't be read.
    if !config.contains(BRIDGEPLAY_TOOLS) && !config.contains(LAUNCHER_TOOL) {
        return Ok(None);
    }
    let before = parse_vdf(config)?;
    let mut found = Some(&before);
    for key in TOOL_MAPPING {
        found = found.and_then(|block| block.get(key));
    }
    match found {
        Some(Vdf::Block(entries)) if entries.iter().any(is_old_entry) => {}
        Some(Vdf::Text(_)) => return Err("\"CompatToolMapping\" is not a block".into()),
        _ => return Ok(None),
    }

    let tokens = vdf_tokens(config)?;
    let mut at = 0;
    for key in TOOL_MAPPING {
        match find_entry(&tokens, at, key) {
            Some(value) if matches!(tokens[value], Token::Open(_)) => at = value + 1,
            _ => return Err(format!("{key:?} is not where Steam keeps it")),
        }
    }
    // Each entry runs from the space before its key to its closing brace.
    let mut remove = Vec::new();
    while let Some(Token::Text { start, text, .. }) = tokens.get(at) {
        let value = at + 1;
        let next = skip_value(&tokens, value).ok_or("\"CompatToolMapping\" is not closed")?;
        if let (Token::Open(_), Token::Close(end)) = (&tokens[value], &tokens[next - 1]) {
            let name = find_entry(&tokens, value + 1, "name").map(|name| &tokens[name]);
            if let Some(Token::Text { text: tool, .. }) = name
                && is_old_tool(text, tool)
            {
                remove.push(config[..*start].trim_end().len()..end + 1);
            }
        }
        at = next;
    }
    let mut changed = config.to_owned();
    for range in remove.into_iter().rev() {
        changed.replace_range(range, "");
    }
    let expected = without_entries(before, &TOOL_MAPPING);
    if parse_vdf(&changed).ok() != Some(expected) {
        return Err("the old compatibility tools couldn't be removed safely".into());
    }
    Ok(Some(changed))
}

/// `vdf` without the old tools' entries in the block at `keys`, as
/// `without_old_tools` changes the text.
fn without_entries(vdf: Vdf, keys: &[&str]) -> Vdf {
    let Vdf::Block(mut entries) = vdf else {
        return vdf;
    };
    let Some((key, rest)) = keys.split_first() else {
        entries.retain(|entry| !is_old_entry(entry));
        return Vdf::Block(entries);
    };
    if let Some(at) = entries
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case(key))
    {
        let (name, inner) = entries.remove(at);
        entries.insert(at, (name, without_entries(inner, rest)));
    }
    Vdf::Block(entries)
}

// ---- Steam's Windows setting ----

/// The line in steam_dev.cfg that makes Steam act like it's on Windows.
const FORCE_WINDOWS: [&str; 2] = ["@sSteamCmdForcePlatformType", "windows"];

/// Whether Steam is set to act like it's on Windows.
fn has_windows_setting(paths: &Paths) -> Result<bool> {
    let text = read_file(&steam_dev_cfg(paths))?.unwrap_or_default();
    Ok(text
        .lines()
        .any(|line| line.split_whitespace().eq(FORCE_WINDOWS)))
}

/// The file from just before setup last added the Windows setting. It's
/// empty if there was no file. It only exists if setup added the setting.
/// Versions before v0.5.0 removed the setting instead, and their backup,
/// backups/steam_dev.cfg, is the file from before they removed it.
pub fn windows_backup(paths: &Paths) -> PathBuf {
    paths.backups().join("steam_dev-before-windows.cfg")
}

/// Makes Steam act like it's on Windows, so it downloads and updates the
/// Windows version of the game, and starts it from the Play button. Steam
/// only reads this when it opens. Saves the original file first, replacing
/// any older backup, because the setting was removed since then.
pub fn force_windows(paths: &Paths) -> Result<()> {
    if has_windows_setting(paths)? {
        return Ok(());
    }
    if steam_is_running(paths)? {
        return Err("Steam was opened during setup. Quit it, then run this again.".into());
    }
    let path = steam_dev_cfg(paths);
    let original = read_file(&path)?;
    let backup = windows_backup(paths);
    fs::create_dir_all(paths.backups())
        .and_then(|()| write_file(&backup, original.as_deref().unwrap_or_default()))
        .map_err(|error| failed("save", &backup, error))?;
    let mut text = original.unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text += &format!("{}\n", FORCE_WINDOWS.join(" "));
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| write_file(&path, &text))
        .map_err(|error| failed("change", &path, error))
}

// ---- Steam's settings and the shortcut ----

/// Closes Steam and waits for it to finish. Steam saves its settings as it
/// closes, which would undo changes made while it's open.
pub fn quit_steam(paths: &Paths) -> Result<()> {
    if !steam_is_running(paths)? {
        return Ok(());
    }
    paths.show("      Closing Steam...");
    (paths.system.open_url)("steam://exit", None, true)?;
    for _ in 0..60 {
        thread::sleep(Duration::from_secs(1));
        if !steam_is_running(paths)? {
            return Ok(());
        }
    }
    Err("Steam did not close. Choose Steam > Quit Steam, then run this again.".into())
}

/// Checks only this account's Steam. We can't close anyone else's.
fn steam_is_running(paths: &Paths) -> Result<bool> {
    let user = fs::metadata(&paths.steam_dir)
        .map_err(|error| failed("check", &paths.steam_dir, error))?
        .uid();
    (paths.system.is_running)(user, "steam_osx")
        .map_err(|error| format!("Could not check whether Steam is open. {error}"))
}

fn steam_dev_cfg(paths: &Paths) -> PathBuf {
    let client = "Steam.AppBundle/Steam/Contents/MacOS";
    paths.steam_dir.join(client).join("steam_dev.cfg")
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

/// A quoted string or a brace in a VDF file, and where it is.
enum Token {
    /// From its opening quote to just after its closing one.
    Text {
        start: usize,
        end: usize,
        text: String,
    },
    Open(usize),
    Close(usize),
}

/// Splits a file that `parse_vdf` reads into its tokens.
fn vdf_tokens(input: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            c if c.is_whitespace() => {}
            '{' => tokens.push(Token::Open(at)),
            '}' => tokens.push(Token::Close(at)),
            '"' => {
                let mut text = String::new();
                let end = loop {
                    match chars.next() {
                        Some((end, '"')) => break end + 1,
                        Some((_, '\\')) => match chars.next() {
                            Some((_, 'n')) => text.push('\n'),
                            Some((_, 't')) => text.push('\t'),
                            Some((_, escaped @ ('"' | '\\'))) => text.push(escaped),
                            Some((_, other)) => text.extend(['\\', other]),
                            None => return Err("a quoted value is not closed".into()),
                        },
                        Some((_, c)) => text.push(c),
                        None => return Err("a quoted value is not closed".into()),
                    }
                };
                tokens.push(Token::Text {
                    start: at,
                    end,
                    text,
                });
            }
            other => return Err(format!("unexpected character {other:?}")),
        }
    }
    Ok(tokens)
}

/// The index of the first value named `key` in the block whose entries start
/// at token `at`. Ignores case, like `Vdf::get`.
fn find_entry(tokens: &[Token], mut at: usize, key: &str) -> Option<usize> {
    loop {
        let Token::Text { text, .. } = tokens.get(at)? else {
            return None;
        };
        let value = at + 1;
        if text.eq_ignore_ascii_case(key) {
            return Some(value);
        }
        at = skip_value(tokens, value)?;
    }
}

/// The index of the token just after the value at token `value`.
fn skip_value(tokens: &[Token], value: usize) -> Option<usize> {
    match tokens.get(value)? {
        Token::Text { .. } => Some(value + 1),
        Token::Open(_) => {
            let mut depth = 0;
            let mut next = value;
            loop {
                match tokens.get(next)? {
                    Token::Open(_) => depth += 1,
                    Token::Close(_) => depth -= 1,
                    Token::Text { .. } => {}
                }
                next += 1;
                if depth == 0 {
                    return Some(next);
                }
            }
        }
        Token::Close(_) => None,
    }
}

/// Writes text so `parse_vdf` and Steam read it back the same.
fn vdf_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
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

/// Writes a new file, then swaps it into place, so being interrupted can't
/// leave `path` half-written.
fn write_file(path: &Path, text: &str) -> io::Result<()> {
    let partial = partial_path(path);
    let saved = fs::write(&partial, text).and_then(|()| fs::rename(&partial, path));
    if saved.is_err() {
        let _ = fs::remove_file(&partial);
    }
    saved
}

/// A hidden name next to `path`, for a new file before it replaces `path`.
/// It's this program's own, so another copy can't write to it at the same
/// time.
fn partial_path(path: &Path) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.justonmac-{}-{id}", process::id()))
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

/// Deletes a folder and everything in it, if it's there. A folder can be
/// read-only, and then can't be emptied until it can be changed.
fn remove_folder(path: &Path) {
    if fs::remove_dir_all(path).is_err() && fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        make_changeable(path);
        let _ = fs::remove_dir_all(path);
    }
}

/// Lets the owner change a folder and every folder inside it. Doesn't follow
/// symlinks.
fn make_changeable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let mode = metadata.permissions().mode() | 0o700;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            make_changeable(&entry.path());
        }
    }
}
