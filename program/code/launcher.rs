//! Starts the game for Steam with justOnMac's own Windows code (see
//! windows/mod.rs).
//!
//! Setup sets Steam to act like it's on Windows, so Steam starts the game's
//! .exe itself. The game's launch option, `"<this program>" %command%`, makes
//! Steam run this program with the game's command instead. Steams that older
//! versions of justOnMac set up run this as a compatibility tool, as
//! `run <verb> <program> ...`, so that works too.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_int};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use crate::{GAME_ID, LAUNCHER_TOOL, Result, failed, mac};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop_requested(_: c_int) {
    STOP.store(true, Ordering::Relaxed);
}

unsafe extern "C" {
    fn signal(signal: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn kill(pid: c_int, signal: c_int) -> c_int;
}

const SIGHUP: c_int = 1;
const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;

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
    let var = |name: &str| env.get(OsStr::new(name)).filter(|value| !value.is_empty());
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
    let app = [var("SteamAppId"), var("STEAM_COMPAT_APP_ID")]
        .into_iter()
        .flatten()
        .find(|id| id.as_bytes().iter().all(u8::is_ascii_digit))
        .map_or_else(|| GAME_ID.into(), OsString::clone);
    let data = var("STEAM_COMPAT_DATA_PATH")
        .map(PathBuf::from)
        .or_else(|| {
            let steamapps = program
                .ancestors()
                .find(|folder| folder.ends_with("steamapps"))?;
            Some(steamapps.join("compatdata").join(app))
        })
        .unwrap_or_else(|| tool.to_path_buf());
    Request::Start {
        program,
        args,
        drive_c: data.join("justonmac/drive_c"),
        log: data.join("justonmac-windows.log"),
    }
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
                log,
            } => start(program, args, drive_c, log),
        }
    }
}

/// Starts the game's Intel copy and waits for it, like Steam expects.
fn start(program: &Path, args: &[OsString], drive_c: &Path, log: &Path) -> Result<i32> {
    fs::create_dir_all(drive_c).map_err(|error| failed("create", drive_c, error))?;
    let output = fs::File::create(log).map_err(|error| failed("create", log, error))?;
    let errors = output
        .try_clone()
        .map_err(|error| failed("open", log, error))?;
    let mut command = windows_command(program, args)?;
    command
        .env("JUSTONMAC_DRIVE_C", drive_c)
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors);
    listen_for_stop();
    let mut game = command
        .spawn()
        .map_err(|error| failed("run", program, error))?;
    let _ = mac::keep_awake(game.id() as c_int);
    let mut stopping: Option<Instant> = None;
    loop {
        if STOP.swap(false, Ordering::Relaxed) {
            // SAFETY: this process hasn't been waited for, so its number
            // can't belong to another one.
            unsafe { kill(game.id() as c_int, SIGTERM) };
            stopping = Some(Instant::now());
        }
        if stopping.is_some_and(|time| time.elapsed() > Duration::from_secs(5)) {
            let _ = game.kill();
            stopping = None;
        }
        if let Some(status) = check(&mut game)? {
            return Ok(exit_code(status));
        }
        thread::sleep(Duration::from_millis(10));
    }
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
/// drive. On Apple Silicon, this starts the Intel copy, which runs it.
pub fn run_windows_program(args: &[OsString]) -> Result<i32> {
    let (program, rest) = args
        .split_first()
        .ok_or("Usage: justOnMac --windows <program.exe> [arguments]")?;
    let program = Path::new(program);
    #[cfg(target_arch = "x86_64")]
    {
        // Not `windows::drives()`, which would fix S: before the loader
        // sets it to the game's Steam library.
        let drive_c = crate::windows::loader::default_drive_c();
        let _ = fs::create_dir_all(&drive_c);
        let drives = crate::windows::Drives {
            c: drive_c,
            s: steam_library(&fs::canonicalize(program).unwrap_or(program.to_path_buf())),
        };
        let args: Vec<String> = rest
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        crate::windows::loader::run(program, &args, drives)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let status = windows_command(program, rest)?
            .status()
            .map_err(|error| failed("run", program, error))?;
        Ok(exit_code(status))
    }
}

fn listen_for_stop() {
    for number in [SIGHUP, SIGINT, SIGTERM] {
        // SAFETY: the handler only sets an atomic value, which is allowed.
        unsafe { signal(number, stop_requested) };
    }
}

fn check(child: &mut Child) -> Result<Option<ExitStatus>> {
    child
        .try_wait()
        .map_err(|error| format!("Could not wait for the game: {error}"))
}

/// Shells use 128 plus the signal's number.
fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}
