//! Starts the game for Steam with justOnMac's own Windows code (see
//! windows/mod.rs).
//!
//! Setup sets Steam to act like it's on Windows, so Steam starts the game's
//! .exe itself. The game's launch option, `"<this program>" %command%`, makes
//! Steam run this program with the game's command instead. Steams that older
//! versions of justOnMac set up ran this as a compatibility tool, as
//! `run <verb> <program> ...`. Setup removes that, but it works too.
//!
//! Before the game starts, this copies the player's saves from the C: drive
//! that Bridgeplay used before v0.5.0, if ours doesn't have them.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_int};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, thread};

use crate::{LAUNCHER_TOOL, Result, failed, mac};

/// The last signal asking the launcher to stop, or 0.
static STOP: AtomicI32 = AtomicI32::new(0);

extern "C" fn stop_requested(number: c_int) {
    STOP.store(number, Ordering::Relaxed);
}

unsafe extern "C" {
    fn signal(signal: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn getppid() -> c_int;
    fn _exit(status: c_int) -> !;
    fn write(fd: c_int, bytes: *const std::ffi::c_void, count: usize) -> isize;
    fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
}

/// macOS's `struct tm`.
#[repr(C)]
struct Tm {
    fields: [c_int; 9],
    gmtoff: std::ffi::c_long,
    zone: *mut std::ffi::c_char,
}

/// `time` moved by this Mac's time zone, so `date_and_time` shows local time.
fn local(time: SystemTime) -> SystemTime {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let mut tm = Tm {
        fields: [0; 9],
        gmtoff: 0,
        zone: std::ptr::null_mut(),
    };
    if unsafe { localtime_r(&seconds, &mut tm) }.is_null() {
        return time;
    }
    let offset = Duration::from_secs(tm.gmtoff.unsigned_abs());
    match tm.gmtoff >= 0 {
        true => time + offset,
        false => time.checked_sub(offset).unwrap_or(time),
    }
}

const SIGHUP: c_int = 1;
const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;
const SIGKILL: c_int = 9;

/// Returns this tool's folder if Steam is running this program as the tool.
pub fn tool_folder(exe: &Path) -> Option<PathBuf> {
    let folder = exe.parent()?;
    (exe.ends_with("run") && folder.ends_with(LAUNCHER_TOOL)).then(|| folder.to_path_buf())
}

/// Does what Steam asked, and returns the exit code to give it.
pub fn main(tool: &Path) -> Result<i32> {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let env: BTreeMap<OsString, OsString> = env::vars_os().collect();
    request(tool, &args, &env).run()
}

/// What Steam asked for.
#[derive(Debug, PartialEq)]
pub enum Request {
    /// Something with nothing to do, such as Steam's check for things to
    /// install, like DirectX. Our own Windows code doesn't need them.
    Nothing,
    /// A Windows path for a Mac one, or the other way around. The game's
    /// drives are the Mac's folders, so they're the same.
    Path(Vec<OsString>),
    /// Runs a Windows program, which is the game, with our own Windows code.
    Start {
        program: PathBuf,
        args: Vec<OsString>,
        /// The folder for the game's C: drive.
        drive_c: PathBuf,
        /// The C: drive that Bridgeplay used, before v0.5.0, which can have
        /// the player's saves.
        old_drive_c: PathBuf,
        /// The file that gets what the game prints, which is its log.
        log: PathBuf,
    },
    /// Runs a Mac program, such as one that a launch option put before
    /// `%command%`.
    Run {
        program: PathBuf,
        args: Vec<OsString>,
    },
    /// Steam asked for nothing.
    Usage,
}

/// Works out what Steam asked for, from this program's arguments.
pub fn request(tool: &Path, args: &[OsString], env: &BTreeMap<OsString, OsString>) -> Request {
    // Skips any copies of this launcher, in case Steam runs it both as a
    // compatibility tool and from the launch option.
    let mut rest = args
        .iter()
        .skip_while(|arg| tool_folder(Path::new(arg)).is_some());
    let Some(first) = rest.next() else {
        return Request::Usage;
    };
    let program = match first.as_bytes() {
        b"run" | b"waitforexitandrun" | b"waitforexit" | b"runinprefix" => {
            rest.find(|arg| tool_folder(Path::new(arg)).is_none())
        }
        b"getcompatpath" | b"getnativepath" => return Request::Path(rest.cloned().collect()),
        b"destroyprefix" | b"installscript" => return Request::Nothing,
        _ => Some(first),
    };
    let Some(program) = program else {
        return Request::Usage;
    };
    let program = Path::new(program);
    let args: Vec<OsString> = rest.cloned().collect();
    if program.ends_with("iscriptevaluator.exe") {
        return Request::Nothing;
    }
    let is_windows = program
        .extension()
        .is_some_and(|end| end.eq_ignore_ascii_case("exe"));
    if !is_windows {
        return Request::Run {
            program: program.to_path_buf(),
            args,
        };
    }
    let program = std::path::absolute(program).unwrap_or_else(|_| program.to_path_buf());
    let data = game_data(&program, env).unwrap_or_else(|| tool.to_path_buf());
    Request::Start {
        program,
        args,
        drive_c: data.join("justonmac/drive_c"),
        old_drive_c: data.join("pfx/drive_c"),
        log: data.join("justonmac-windows.log"),
    }
}

/// A variable's value, if it's set and not empty.
fn var<'a>(env: &'a BTreeMap<OsString, OsString>, name: &str) -> Option<&'a OsString> {
    env.get(OsStr::new(name)).filter(|value| !value.is_empty())
}

/// The game's folder in Steam's compatdata, which has its C: drive, the one
/// Bridgeplay used, and its log: STEAM_COMPAT_DATA_PATH if Steam gave it, or
/// else the folder for the app that `program` belongs to. `None` if it isn't
/// in a Steam library.
pub fn game_data(program: &Path, env: &BTreeMap<OsString, OsString>) -> Option<PathBuf> {
    if let Some(data) = var(env, "STEAM_COMPAT_DATA_PATH") {
        return Some(data.into());
    }
    let (steamapps, app) = steam_app(program, env)?;
    Some(steamapps.join("compatdata").join(app))
}

/// The app ID of the game that `program` belongs to, if it's in a Steam
/// library.
pub fn app_id(program: &Path, env: &BTreeMap<OsString, OsString>) -> Option<OsString> {
    steam_app(program, env).map(|(_, app)| app)
}

/// The steamapps folder that has `program`, and the app ID of the game
/// whose install folder has it. Tries the path as given, then with its links
/// resolved. Uses Steam's app ID variables only if no app's manifest says so.
fn steam_app(program: &Path, env: &BTreeMap<OsString, OsString>) -> Option<(PathBuf, OsString)> {
    let absolute = std::path::absolute(program).unwrap_or_else(|_| program.to_path_buf());
    let absolute = without_dot_dots(&absolute);
    let in_library = |program: &Path| {
        let steamapps = program
            .ancestors()
            .find(|folder| folder.ends_with("steamapps"))?;
        Some((steamapps.to_path_buf(), installed_app(steamapps, program)))
    };
    let found = in_library(&absolute);
    let found = match found {
        Some((_, Some(_))) => found,
        _ => fs::canonicalize(&absolute)
            .ok()
            .and_then(|real| in_library(&real))
            .filter(|(_, app)| app.is_some())
            .or(found),
    };
    let (steamapps, app) = found?;
    let from_steam = || {
        ["SteamAppId", "STEAM_COMPAT_APP_ID"]
            .into_iter()
            .filter_map(|name| var(env, name))
            .find(|id| id.as_bytes().iter().all(u8::is_ascii_digit))
            .cloned()
    };
    Some((steamapps, app.or_else(from_steam)?))
}

/// `path` with each `..` taking off the folder before it, as Steam and the
/// game see it. A link isn't followed first, which canonicalize does later.
fn without_dot_dots(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut tidy = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir if tidy.parent().is_some() => {
                tidy.pop();
            }
            Component::ParentDir | Component::CurDir => {}
            _ => tidy.push(part),
        }
    }
    tidy
}

/// The app whose appmanifest's "installdir" is the folder in
/// steamapps/common that has `program`. Without one, JustCause3.exe in
/// "Just Cause 3" is the game.
fn installed_app(steamapps: &Path, program: &Path) -> Option<OsString> {
    let inside = program.strip_prefix(steamapps.join("common")).ok()?;
    let folder = inside.components().next()?;
    let folder = folder.as_os_str().to_str()?;
    let game = || {
        let mut parts = inside.iter().map(|part| part.to_str().unwrap_or_default());
        let is_game = parts.next() == Some("Just Cause 3")
            && parts
                .next()
                .is_some_and(|exe| exe.eq_ignore_ascii_case("JustCause3.exe"))
            && parts.next().is_none();
        is_game.then(|| crate::GAME_ID.into())
    };
    for entry in fs::read_dir(steamapps).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("appmanifest_") && name.ends_with(".acf")) {
            continue;
        }
        let Some(manifest) = fs::read_to_string(entry.path())
            .ok()
            .and_then(|text| crate::parse_vdf(&text).ok())
        else {
            continue;
        };
        let Some(state) = manifest.get("AppState") else {
            continue;
        };
        let app = state.text("appid").unwrap_or_default();
        if state
            .text("installdir")
            .is_some_and(|dir| dir.eq_ignore_ascii_case(folder))
            && !app.is_empty()
            && app.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Some(app.into());
        }
    }
    game()
}

/// The C: drive for `justOnMac --windows <program>`: JUSTONMAC_DRIVE_C if
/// it's set, or else the one Steam's Play button uses for a game in a Steam
/// library, so the game finds the same saves however it's started. `None`
/// means the loader's default.
pub fn windows_drive_c(program: &Path, env: &BTreeMap<OsString, OsString>) -> Option<PathBuf> {
    if let Some(drive) = var(env, "JUSTONMAC_DRIVE_C") {
        return Some(drive.into());
    }
    Some(game_data(program, env)?.join("justonmac/drive_c"))
}

/// Keeps a second copy of the game from using this C: drive, and its saves,
/// until it's dropped. Steam's Play button and a direct start both take it.
pub struct GameLock(fs::File);

/// The variable that tells the game which of its files holds the lock its
/// launcher took, so it keeps the lock if the launcher closes first.
const LOCK_FD: &str = "JUSTONMAC_LOCK_FD";

const F_SETFD: c_int = 2;
const FD_CLOEXEC: c_int = 1;

/// The lock that the launcher that started this process passed on, if it
/// holds one, as `held` says. This process keeps it for as long as it
/// runs, and the programs it starts don't get it.
fn passed_lock(env: &BTreeMap<OsString, OsString>, held: bool) -> Option<GameLock> {
    let fd: c_int = var(env, LOCK_FD)?.to_str()?.parse().ok()?;
    // SAFETY: fcntl only changes the file's flags, and fails for a number
    // that isn't open.
    if !held || fd < 3 || unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } == -1 {
        return None;
    }
    // SAFETY: the launcher passed this file on for this process to own.
    Some(GameLock(unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) }))
}

/// The variable that tells a start of `justOnMac --windows` that the
/// process that started it holds its C: drive's lock: that process's number.
pub const LOCK_HOLDER: &str = "JUSTONMAC_LOCK_HOLDER";

/// Whether the process that started this one says it holds the lock for
/// this start's C: drive, as Steam's Play button and a start on Apple
/// Silicon do before they start the Intel copy. A number left over from
/// some other process's start isn't this one's parent.
pub fn parent_holds_lock(env: &BTreeMap<OsString, OsString>, parent: u32) -> bool {
    var(env, LOCK_HOLDER).and_then(|holder| holder.to_str()?.parse().ok()) == Some(parent)
}

/// The file whose lock keeps a C: drive to one game: `running.lock` next to
/// a drive named `drive_c`, as Steam's Play button's is, and otherwise one
/// named after the drive, so drives in one folder don't share it.
pub fn lock_file(drive_c: &Path) -> PathBuf {
    match drive_c.file_name() {
        Some(name) if name != "drive_c" => {
            let mut file = name.to_os_string();
            file.push(".running.lock");
            drive_c.with_file_name(file)
        }
        _ => drive_c.with_file_name("running.lock"),
    }
}

/// Takes the lock for the C: drive `drive_c`, which must exist. Fails if the
/// game is already running with it.
pub fn lock_game(drive_c: &Path) -> Result<GameLock> {
    let path = lock_file(drive_c);
    let file = fs::File::create(&path).map_err(|error| failed("create", &path, error))?;
    match file.try_lock() {
        Ok(()) => Ok(GameLock(file)),
        Err(fs::TryLockError::WouldBlock) => {
            Err("The game is already running. Quit it first, or wait for it to close.".into())
        }
        Err(fs::TryLockError::Error(error)) => Err(failed("lock", &path, error)),
    }
}

/// Checks that `program` is there and is a 64-bit Windows program, from its
/// headers. The loader reads the rest when it starts it.
pub fn check_program(program: &Path) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(program).map_err(|error| failed("open", program, error))?;
    // The DOS header, then the PE header wherever it says, which can be far
    // past the start.
    let mut read = |offset: u64, count: usize| {
        let mut bytes = vec![0; count];
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(&mut bytes))
            .ok()
            .map(|()| bytes)
    };
    let dos = read(0, 0x40).unwrap_or_default();
    let pe = match dos.get(0x3c..0x40) {
        Some(b) if dos.starts_with(b"MZ") => {
            read(u32::from_le_bytes([b[0], b[1], b[2], b[3]]).into(), 26)
        }
        _ => None,
    };
    let windows = pe.is_some_and(|pe| {
        pe.starts_with(b"PE\0\0\x64\x86")
            // A PE32+ optional header.
            && pe[24..26] == [0x0b, 0x02]
    });
    match windows {
        true => Ok(()),
        false => Err(format!(
            "{} can't be started, because it isn't a 64-bit Windows program.",
            program.display()
        )),
    }
}

/// Gets the game's C: drive ready: checks the program, makes the drive,
/// takes its lock, then copies the saves from Bridgeplay's drive. Returns
/// the lock and the profiles it copied. `before_saves` runs once the lock is
/// held, before the saves change.
fn prepare_drive(
    program: &Path,
    drive_c: &Path,
    old_drive_c: &Path,
    before_saves: impl FnOnce() -> Result<()>,
) -> Result<(GameLock, Vec<OsString>)> {
    check_program(program)?;
    fs::create_dir_all(drive_c).map_err(|error| failed("create", drive_c, error))?;
    let lock = lock_game(drive_c)?;
    before_saves()?;
    // Before the game starts, or it would save new progress instead.
    let brought = bring_old_saves(old_drive_c, drive_c, SystemTime::now()).map_err(|error| {
        format!(
            "Your saves from Bridgeplay couldn't be copied, so the game wasn't started. \
             Nothing was deleted. {error}"
        )
    })?;
    Ok((lock, brought))
}

impl Request {
    /// Does it, and returns the exit code to give Steam.
    pub fn run(&self) -> Result<i32> {
        match self {
            Self::Nothing => Ok(0),
            Self::Usage => Err("Steam didn't say which program to start.".into()),
            Self::Path(paths) => {
                for path in paths {
                    println!("{}", path.to_string_lossy());
                }
                Ok(0)
            }
            Self::Run { program, args } => {
                // This replaces this program, so it only returns if it fails.
                let error = Command::new(program).args(args).exec();
                Err(failed("run", program, error))
            }
            Self::Start {
                program,
                args,
                drive_c,
                old_drive_c,
                log,
            } => start(program, args, drive_c, old_drive_c, log),
        }
    }
}

/// Starts the game's Intel copy and waits for it, like Steam expects.
fn start(
    program: &Path,
    args: &[OsString],
    drive_c: &Path,
    old_drive_c: &Path,
    log: &Path,
) -> Result<i32> {
    // The log is opened once the lock is held, so a second start can't
    // empty the running game's log.
    let mut log_file = None;
    let (_lock, brought) = prepare_drive(program, drive_c, old_drive_c, || {
        log_file = Some(fs::File::create(log).map_err(|error| failed("create", log, error))?);
        Ok(())
    })?;
    let Some(mut output) = log_file else {
        return Err(failed("create", log, "it wasn't opened"));
    };
    if !brought.is_empty() {
        let _ = writeln!(
            output,
            "justOnMac: copied {} save folders from Bridgeplay",
            brought.len()
        );
    }
    let errors = output
        .try_clone()
        .map_err(|error| failed("open", log, error))?;
    let mut command = windows_command(program, args)?;
    command
        .env("JUSTONMAC_DRIVE_C", drive_c)
        .env(LOCK_HOLDER, std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors);
    run_game(&mut command, Some(&_lock), |game| {
        let _ = mac::keep_awake(game.id() as c_int);
    })
    .map_err(|error| failed("run", program, error))
}

/// Starts the game and waits for it. A signal asking this program to stop
/// goes on to the game, and SIGKILL follows if it hasn't ended 5 seconds
/// later. The game ends with this program too, as it watches it. The game
/// gets `lock` too, which it holds even if this program closes first.
pub fn run_game(
    command: &mut Command,
    lock: Option<&GameLock>,
    started: impl FnOnce(&Child),
) -> io::Result<i32> {
    listen_for_stop();
    command.env(LAUNCHER, std::process::id().to_string());
    if let Some(lock) = lock {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&lock.0);
        command.env(LOCK_FD, fd.to_string());
        // SAFETY: fcntl is safe to call between fork and exec. It keeps the
        // file open in the game.
        unsafe {
            command.pre_exec(move || match fcntl(fd, F_SETFD, 0) {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
    }
    let mut game = command.spawn()?;
    started(&game);
    let mut stopping: Option<Instant> = None;
    loop {
        let number = STOP.swap(0, Ordering::Relaxed);
        if number != 0 {
            // SAFETY: this process hasn't been waited for, so its number
            // can't belong to another one.
            unsafe { kill(game.id() as c_int, number) };
            stopping.get_or_insert_with(Instant::now);
        }
        if stopping.is_some_and(|time| time.elapsed() > Duration::from_secs(5)) {
            unsafe { kill(game.id() as c_int, SIGKILL) };
            stopping = None;
        }
        if let Some(status) = game.try_wait()? {
            return Ok(exit_code(status));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// The variable that tells the game which process started it and waits
/// for it: that process's number.
const LAUNCHER: &str = "JUSTONMAC_LAUNCHER";

/// Ends this program once the launcher that started it, `parent`, has
/// closed, however it closed, so the game never outlives it. It hears
/// through kqueue, and also looks every second for this program having a
/// new parent, which is all it does if kqueue can't watch.
pub fn end_with_launcher(parent: i32) {
    // Before the thread starts, so it can't miss the launcher closing.
    let watch = mac::ExitWatch::new(parent).ok();
    thread::spawn(move || {
        // SAFETY: getppid has no requirements.
        while unsafe { getppid() } == parent {
            let closed = match &watch {
                Some(watch) => watch.wait(Some(Duration::from_secs(1))),
                None => Err(io::ErrorKind::Unsupported.into()),
            };
            match closed {
                Ok(true) => break,
                Ok(false) => {}
                Err(_) => thread::sleep(Duration::from_millis(250)),
            }
        }
        const SAYS: &[u8] = b"justOnMac: the launcher closed, so the game does too\n";
        // SAFETY: write and _exit take no locks. The game's threads may hold
        // ones that eprintln or an orderly exit would wait for.
        unsafe {
            write(2, SAYS.as_ptr().cast(), SAYS.len());
            _exit(128 + SIGHUP)
        }
    });
}

/// Ends this program with the launcher that started it, if one did, as the
/// environment says. If the parent isn't that launcher any more, it closed.
pub fn end_with_its_launcher(env: &BTreeMap<OsString, OsString>, parent: i32) -> Result<()> {
    let Some(launcher) = var(env, LAUNCHER) else {
        return Ok(());
    };
    match launcher.to_str().and_then(|pid| pid.parse::<i32>().ok()) {
        Some(pid) if pid == parent => {
            end_with_launcher(parent);
            Ok(())
        }
        Some(_) => Err("The launcher has closed".into()),
        None => Ok(()),
    }
}

/// The game's saves and settings on its C: drive, in a folder for each
/// profile. The user folder is windows::kernel32::USER_FOLDER.
const GAME_SAVES: &str = "users/steamuser/Documents/Square Enix/Just Cause 3/Saves";

/// The file in a profile's folder that has the player's progress.
const PROGRESS: &str = "player_save_data";

/// The game's settings, in the profile that has no progress.
const SETTINGS: &str = "0/settings.json";

/// Gives the game its first settings, if it has none: full screen at
/// `size`. Otherwise it starts at the largest display mode, the display's
/// whole resolution, which its GPU work at the highest settings can't draw
/// at 100 frames a second. The game fills in the rest of its settings.
/// Returns whether it wrote them.
pub fn first_settings(drive_c: &Path, (width, height): (u32, u32)) -> io::Result<bool> {
    let path = drive_c.join(GAME_SAVES).join(SETTINGS);
    if fs::symlink_metadata(&path).is_ok() {
        return Ok(false);
    }
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let text = format!(
        "{{\n    \"DisplayFullscreen\": 1,\n    \"DisplayFullscreenWidth\": {width},\n    \"DisplayFullscreenHeight\": {height}\n}}\n"
    );
    fs::write(&path, text)?;
    Ok(true)
}

/// Copies the game's saves from Bridgeplay's C: drive, which versions before
/// v0.5.0 used, so players keep their progress. A profile is copied if it
/// has progress there but not on our drive. A profile without progress, such
/// as "0", which has the game's settings, is copied if our drive doesn't
/// have it, or with the progress if our drive has never had any. Folders
/// that a copy replaces are moved into a dated backup folder next to Saves,
/// not into Saves, where the game looks for profiles. Nothing is deleted,
/// and Bridgeplay's drive isn't changed. Returns the profiles it copied.
pub fn bring_old_saves(
    old_drive_c: &Path,
    drive_c: &Path,
    now: SystemTime,
) -> io::Result<Vec<OsString>> {
    let old = old_drive_c.join(GAME_SAVES);
    let new = drive_c.join(GAME_SAVES);
    // Only a missing folder means there's nothing to copy. Any other error,
    // such as one we can't read, stops the start.
    let Some(folders) = existing(fs::read_dir(&old))? else {
        return Ok(Vec::new());
    };
    let mut profiles = Vec::new();
    for folder in folders {
        let folder = folder?;
        let name = folder.file_name();
        // Not links, which could lead anywhere.
        if folder.file_type()?.is_dir() && !name.as_bytes().starts_with(b".") {
            profiles.push(name);
        }
    }
    profiles.sort();
    // A path through a file, such as Finder's .DS_Store, isn't there either.
    let exists = |path: PathBuf| match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => Ok(false),
        Err(error) => existing(Err(error)).map(|found: Option<()>| found.is_some()),
    };
    let has_progress = |saves: &Path, profile: &OsStr| exists(saves.join(profile).join(PROGRESS));
    let mut needed = false;
    for profile in &profiles {
        needed |= has_progress(&old, profile)? && !has_progress(&new, profile)?;
    }
    // Whether our drive has only what runs before the copy saved, such as
    // settings, and no progress.
    let mut fresh = true;
    if let Some(folders) = existing(fs::read_dir(&new))? {
        for folder in folders {
            let folder = folder?;
            if folder.file_type()?.is_dir() {
                fresh &= !has_progress(&new, &folder.file_name())?;
            }
        }
    }
    let mut copying = Vec::new();
    for profile in profiles {
        let missing = !exists(new.join(&profile))?;
        let copy = match has_progress(&old, &profile)? {
            true => !has_progress(&new, &profile)?,
            false => missing || (needed && fresh),
        };
        if copy {
            copying.push(profile);
        }
    }
    let profiles = copying;
    let backup = new.with_file_name(format!("Saves backup {}", date_and_time(local(now))));
    for profile in &profiles {
        let mut name = OsString::from(".");
        name.push(profile);
        name.push(".justonmac-copy");
        // A copy that was interrupted. The original is still there.
        let partial = new.join(name);
        if fs::symlink_metadata(&partial).is_ok() {
            fs::remove_dir_all(&partial)?;
        }
        copy_folder(&old.join(profile), &partial)?;
        let replaced = new.join(profile);
        if fs::symlink_metadata(&replaced).is_ok() {
            fs::create_dir_all(&backup)?;
            fs::rename(&replaced, backup.join(profile))?;
        }
        fs::rename(&partial, &replaced)?;
    }
    Ok(profiles)
}

/// `Some` if it worked, `None` if the file or folder isn't there.
fn existing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Copies a folder's files and folders, but not its links.
fn copy_folder(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_folder(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Like "2026-12-12 15.04.05", in UTC; pass `local(time)` for local time. Uses dots, because macOS shows colons
/// in file names as slashes.
pub fn date_and_time(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Howard Hinnant's days_to_civil, for days since 1970-01-01.
    let days = days as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}.{:02}.{:02}",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// The command that runs a Windows program with our own Windows code. The
/// game is Intel code, so this is the Intel copy of this program, which
/// Rosetta runs on Apple Silicon.
fn windows_command(program: &Path, args: &[OsString]) -> Result<Command> {
    let exe = env::current_exe().map_err(|error| format!("Could not find justOnMac: {error}"))?;
    let mut command = Command::new("/usr/bin/arch");
    command
        .arg("-x86_64")
        .arg(exe)
        .arg("--windows")
        .arg(program)
        .args(args);
    Ok(command)
}

/// The Steam library that a game's program is in: the folder that has
/// `steamapps`. It's the game's S: drive.
pub fn steam_library(program: &Path) -> PathBuf {
    program
        .ancestors()
        .find(|folder| folder.ends_with("steamapps"))
        .and_then(Path::parent)
        .or_else(|| program.parent())
        .unwrap_or(Path::new("/"))
        .to_path_buf()
}

/// `justOnMac --windows <program.exe> [arguments]` runs a Windows program
/// with our own Windows code. JUSTONMAC_DRIVE_C sets the folder for its C:
/// drive, which is otherwise [`windows_drive_c`]'s. Every start takes its
/// C: drive's lock, unless the process that started it holds it. For a game
/// in a Steam library, this also does what Steam's Play button does: it
/// copies the saves from Bridgeplay's drive and gives the game its
/// SteamAppId. On Apple Silicon, this starts the Intel copy, which runs it.
///
/// # Safety
///
/// Call it before this program starts any threads, because it can set
/// environment variables.
pub unsafe fn run_windows_program(args: &[OsString]) -> Result<i32> {
    let (program, rest) = args
        .split_first()
        .ok_or("Usage: justOnMac --windows <program.exe> [arguments]")?;
    let program = Path::new(program);
    let env: BTreeMap<OsString, OsString> = env::vars_os().collect();
    let mut drive_c = var(&env, "JUSTONMAC_DRIVE_C").map(PathBuf::from);
    // SAFETY: getppid has no requirements.
    let parent = unsafe { getppid() };
    let held = parent_holds_lock(&env, parent as u32);
    // SAFETY: the caller promises there are no other threads yet. Programs
    // the game starts don't share its lock or its launcher.
    unsafe {
        env::remove_var(LOCK_HOLDER);
        env::remove_var(LAUNCHER);
        env::remove_var(LOCK_FD);
    }
    // Held until the game ends, as this process waits for it or is it.
    let mut _lock = passed_lock(&env, held);
    if let Some(drive) = drive_c.as_ref().filter(|_| !held) {
        fs::create_dir_all(drive).map_err(|error| failed("create", drive, error))?;
        _lock = Some(lock_game(drive)?);
    }
    if drive_c.is_none()
        && let Some(data) = game_data(program, &env)
    {
        let drive = data.join("justonmac/drive_c");
        let (lock, brought) = prepare_drive(program, &drive, &data.join("pfx/drive_c"), || Ok(()))?;
        if !brought.is_empty() {
            let names: Vec<_> = brought.iter().map(|name| name.to_string_lossy()).collect();
            eprintln!(
                "justOnMac: copied {} save folders from Bridgeplay: {}",
                brought.len(),
                names.join(", ")
            );
        }
        _lock = Some(lock);
        drive_c = Some(drive);
    }
    // Steam gives it when it starts the game, and Mac Steam needs it. The
    // manifest's wins over one left over from whatever started this.
    let app = app_id(program, &env);
    #[cfg(target_arch = "x86_64")]
    {
        if let Some(app) = &app {
            // SAFETY: the caller promises there are no other threads yet.
            unsafe {
                env::set_var("SteamAppId", app);
                env::set_var("SteamGameId", app);
            }
        }
        // Not `windows::drives()`, which would fix S: before the loader
        // sets it to the game's Steam library.
        let drive_c = drive_c.unwrap_or_else(crate::windows::loader::default_drive_c);
        let _ = fs::create_dir_all(&drive_c);
        if _lock.is_none() && !held {
            _lock = Some(lock_game(&drive_c)?);
        }
        // Before the game reads its settings. They're Just Cause 3's.
        let game = env::var_os("SteamAppId").is_some_and(|app| app == crate::GAME_ID);
        if let Some(size) = crate::windows::user32::first_full_screen_size().filter(|_| game) {
            match first_settings(&drive_c, size) {
                Ok(true) => crate::log!(
                    "justOnMac: the game starts in full screen at {} by {}",
                    size.0,
                    size.1
                ),
                Ok(false) => {}
                Err(error) => crate::log!("justOnMac: couldn't write the game's settings: {error}"),
            }
        }
        let drives = crate::windows::Drives {
            c: drive_c,
            s: steam_library(&fs::canonicalize(program).unwrap_or(program.to_path_buf())),
        };
        let args: Vec<String> = rest
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        end_with_its_launcher(&env, parent)?;
        crate::windows::loader::run(program, &args, drives)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut command = windows_command(program, rest)?;
        if let Some(drive_c) = &drive_c {
            command.env("JUSTONMAC_DRIVE_C", drive_c);
        }
        if _lock.is_some() || held {
            command.env(LOCK_HOLDER, std::process::id().to_string());
        }
        if let Some(app) = &app {
            command.env("SteamAppId", app).env("SteamGameId", app);
        }
        end_with_its_launcher(&env, parent)?;
        run_game(&mut command, _lock.as_ref(), |_| {})
            .map_err(|error| failed("run", program, error))
    }
}

fn listen_for_stop() {
    for number in [SIGHUP, SIGINT, SIGTERM] {
        // SAFETY: the handler only sets an atomic value, which is allowed.
        unsafe { signal(number, stop_requested) };
    }
}

/// Shells use 128 plus the signal's number.
fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}
