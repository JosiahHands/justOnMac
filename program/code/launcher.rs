//! Starts the game for Steam, faster than Bridgeplay's own script does.
//!
//! Before every start, Steam checks whether the game needs anything installed.
//! Bridgeplay then sets up Wine twice, once for that check and once for the
//! game, even if nothing has changed. After Bridgeplay has started the game
//! successfully, this skips a check that already passed, and runs the same
//! final command that Bridgeplay used. If anything that could change that
//! command is different, Bridgeplay does all of its usual steps instead.
//!
//! Steam runs this as a compatibility tool: `run <verb> <program> ...`
//!
//! With the launch option `JUSTONMAC_WITHOUT_WINE=1 %command%`, the game
//! runs with justOnMac's own Windows code instead (see windows/mod.rs), and
//! Bridgeplay isn't used. Bridgeplay stays the default.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_int};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, io, thread};

use crate::{GAME_ID, LAUNCHER_TOOL, Paths, Result, bridgeplay_tool, failed, mac, write_file};

/// The part of Bridgeplay's script that starts the game. A copy of the script
/// also saves this command. If this ever changes, nothing is saved, so every
/// launch uses Bridgeplay's usual steps.
const START: &str = "  env -i HOME=\"$HOME\" USER=\"$USER\" LOGNAME=\"$LOGNAME\" SHELL=\"$SHELL\" \
     TMPDIR=\"$TMPDIR\" \\\n    __CF_USER_TEXT_ENCODING=\"$__CF_USER_TEXT_ENCODING\" \"$@\" \
     >> \"$log\" 2>&1 5>&- &";

/// Leaves out variables such as SteamUser and SteamAppId. They can be private
/// or change each time, so they always come from Steam.
const SAVE: &str = r#"  (umask 077; for item in HOME="$HOME" USER="$USER" LOGNAME="$LOGNAME" \
    SHELL="$SHELL" TMPDIR="$TMPDIR" __CF_USER_TEXT_ENCODING="$__CF_USER_TEXT_ENCODING" "$@"; do
    case "$item" in Steam*=*) ;; *) printf '%s\0' "$item" ;; esac
  done > "$JUSTONMAC_RECORD") || true
"#;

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
const SIGKILL: c_int = 9;
const SIGTERM: c_int = 15;

/// Steam's launch option that runs the game with our own Windows code
/// instead of Bridgeplay: `JUSTONMAC_WITHOUT_WINE=1 %command%`.
pub const WITHOUT_WINE: &str = "JUSTONMAC_WITHOUT_WINE";

/// Returns this tool's folder if Steam is running this program as the tool.
pub fn tool_folder(exe: &Path) -> Option<PathBuf> {
    let folder = exe.parent()?;
    (exe.ends_with("run") && folder.ends_with(LAUNCHER_TOOL)).then(|| folder.to_path_buf())
}

/// Does what Steam asked, and returns the exit code to give it.
pub fn main(tool: &Path) -> Result<i32> {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let env: BTreeMap<OsString, OsString> = env::vars_os().collect();
    if let Some(start) = without_wine(tool, &args, &env) {
        return start.run();
    }
    let paths = Paths::for_this_mac()?;
    let bridgeplay = bridgeplay_tool(&paths).ok_or("Bridgeplay's tool was not found.")?;
    let launch = Launch {
        tool: tool.to_path_buf(),
        bridgeplay: paths
            .steam_dir
            .join("compatibilitytools.d")
            .join(bridgeplay),
        bridgeplay_data: paths.bridgeplay_data,
        args,
        env,
    };
    launch.with_vsync_off().run()
}

/// What to do for Steam with the `JUSTONMAC_WITHOUT_WINE` launch option.
#[derive(Debug, PartialEq)]
pub enum WithoutWine {
    /// Steam's check for things to install, such as DirectX. Our own Windows
    /// code doesn't need them.
    SkipInstalls,
    /// Runs the game with our own Windows code.
    Start {
        program: PathBuf,
        args: Vec<OsString>,
        /// The folder for the game's C: drive.
        drive_c: PathBuf,
        /// The file that gets what the game prints, which is its log.
        log: PathBuf,
    },
}

/// Whether Steam's request is for the game with the `JUSTONMAC_WITHOUT_WINE`
/// launch option, and what to do. Anything else goes to Bridgeplay.
pub fn without_wine(
    tool: &Path,
    args: &[OsString],
    env: &BTreeMap<OsString, OsString>,
) -> Option<WithoutWine> {
    let var = |name: &str| env.get(OsStr::new(name)).filter(|value| !value.is_empty());
    let chosen = var(WITHOUT_WINE).is_some_and(|value| value != "0");
    if !chosen || var("STEAM_COMPAT_APP_ID").map(OsString::as_os_str) != Some(OsStr::new(GAME_ID)) {
        return None;
    }
    let program = Path::new(args.get(1)?);
    match args.first()?.as_bytes() {
        b"run" if program.ends_with("iscriptevaluator.exe") => Some(WithoutWine::SkipInstalls),
        b"run" | b"waitforexitandrun" if program.ends_with("JustCause3.exe") => {
            let data =
                var("STEAM_COMPAT_DATA_PATH").map_or_else(|| tool.to_path_buf(), PathBuf::from);
            Some(WithoutWine::Start {
                program: program.to_path_buf(),
                args: args[2..].to_vec(),
                drive_c: data.join("justonmac/drive_c"),
                log: data.join("justonmac-windows.log"),
            })
        }
        _ => None,
    }
}

impl WithoutWine {
    /// Starts the game's Intel copy and waits for it, like Steam expects.
    pub fn run(&self) -> Result<i32> {
        let Self::Start {
            program,
            args,
            drive_c,
            log,
        } = self
        else {
            return Ok(0);
        };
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

pub struct Launch {
    pub tool: PathBuf,
    /// The Bridgeplay tool that this one stands in for.
    pub bridgeplay: PathBuf,
    pub bridgeplay_data: PathBuf,
    /// The verb, then the program to run.
    pub args: Vec<OsString>,
    pub env: BTreeMap<OsString, OsString>,
}

/// The final command Bridgeplay used to start the game.
#[derive(Debug, PartialEq)]
pub struct Recorded {
    pub env: Vec<(OsString, OsString)>,
    pub command: Vec<OsString>,
}

impl Launch {
    /// With VSync on, any frame that misses the display's refresh waits for
    /// the next one, so busy scenes drop towards half the refresh rate. In
    /// tests, turning it off in both Bridgeplay and the game raised the 1% low
    /// FPS in the game's opening battle from about 65 to 102. This keeps any
    /// VSync setting the user chose for Bridgeplay.
    pub fn with_vsync_off(mut self) -> Self {
        let names = ["VSYNC", "BRIDGEPLAY_VSYNC", "NOTPROTON_VSYNC"];
        let chosen = names[1..]
            .iter()
            .any(|name| self.env.contains_key(OsStr::new(name)));
        let in_fixes = ["gamefixes-default", "gamefixes"].iter().any(|folder| {
            ["default.conf".into(), format!("{GAME_ID}.conf")]
                .iter()
                .any(|file| {
                    let path = self.bridgeplay_data.join(folder).join(file);
                    fs::read_to_string(path).is_ok_and(|text| {
                        text.lines().any(|line| {
                            line.split_once('=')
                                .is_some_and(|(name, _)| names.contains(&name.trim()))
                        })
                    })
                })
        });
        let is_game = self.var("STEAM_COMPAT_APP_ID") == Some(OsStr::new(GAME_ID));
        if is_game && !chosen && !in_fixes {
            self.env.insert("BRIDGEPLAY_VSYNC".into(), "0".into());
        }
        self
    }

    /// Turns off the game's own VSync once, the first time the game has saved
    /// its settings. If the user turns it back on in the game's options, it
    /// stays on.
    pub fn turn_off_game_vsync(&self) {
        let done = self.tool.join("game-vsync-off");
        let settings = self.data().join(
            "pfx/drive_c/users/steamuser/Documents/Square Enix/Just Cause 3/Saves/0/settings.json",
        );
        if done.exists() {
            return;
        }
        // The game hasn't saved its settings yet, so try again next time.
        let Ok(mut text) = fs::read_to_string(&settings) else {
            return;
        };
        let Some(at) = vsync_value(&text) else {
            return;
        };
        if text.as_bytes()[at] == b'1' {
            text.replace_range(at..at + 1, "0");
            let Ok(file) = fs::metadata(&settings) else {
                return;
            };
            let partial =
                settings.with_file_name(format!(".settings.json.justonmac-{}", std::process::id()));
            let saved = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&partial)
                .and_then(|mut new| new.write_all(text.as_bytes()))
                .and_then(|()| fs::set_permissions(&partial, file.permissions()))
                .and_then(|()| fs::rename(&partial, &settings));
            if saved.is_err() {
                let _ = fs::remove_file(&partial);
                return;
            }
        }
        let _ = write_file(&done, "");
    }

    pub fn run(&self) -> Result<i32> {
        let verb = self.args.first().map(|verb| verb.as_bytes());
        self.wait_for_wine_to_close();
        let is_game = self.var("STEAM_COMPAT_APP_ID") == Some(OsStr::new(GAME_ID))
            && self.var("STEAM_COMPAT_DATA_PATH").is_some();
        match verb {
            Some(b"run") if is_game && self.is_install_check() => self.check_installs(),
            Some(b"waitforexitandrun") if is_game => self.start(),
            _ => {
                // This replaces this program, so it only returns if it fails.
                let error = self.bridgeplay_command(&self.bridgeplay).exec();
                Err(failed("run", &self.bridgeplay, error))
            }
        }
    }

    fn var(&self, name: &str) -> Option<&OsStr> {
        self.env
            .get(OsStr::new(name))
            .map(OsString::as_os_str)
            .filter(|value| !value.is_empty())
    }

    fn data(&self) -> PathBuf {
        self.var("STEAM_COMPAT_DATA_PATH")
            .unwrap_or_default()
            .into()
    }

    fn is_install_check(&self) -> bool {
        self.args
            .get(1)
            .is_some_and(|program| Path::new(program).ends_with("iscriptevaluator.exe"))
    }

    fn bridgeplay_command(&self, folder: &Path) -> Command {
        let mut command = Command::new(folder.join("run"));
        command.args(&self.args).env_clear().envs(&self.env);
        command
    }

    /// Skips the install check if it has already passed and nothing it
    /// depends on has changed since.
    fn check_installs(&self) -> Result<i32> {
        let saved = self.tool.join("install-check");
        let key = self.install_key();
        if key.is_some() && fs::read_to_string(&saved).ok() == key {
            self.log("skipped install check");
            self.start_wine_early();
            return Ok(0);
        }
        let _ = fs::remove_file(&saved);
        let status = self
            .bridgeplay_command(&self.bridgeplay)
            .status()
            .map_err(|error| failed("run", &self.bridgeplay, error))?;
        if let Some(key) = key
            && status.success()
        {
            let _ = write_file(&saved, &key);
        }
        Ok(exit_code(status))
    }

    /// Steam waits about a second before it starts the game. This starts Wine
    /// during that time. If Steam doesn't start the game, Wine closes by
    /// itself. If the launch has changed, Bridgeplay closes it first.
    fn start_wine_early(&self) {
        if self.bridgeplay_has_work() {
            return;
        }
        let saved = fs::read(self.tool.join("launch")).unwrap_or_default();
        let Some(recorded) = after_key(&saved).and_then(parse) else {
            return;
        };
        let value = |name: &str| {
            let found = recorded.env.iter().find(|(key, _)| key == name);
            found.map(|(_, value)| PathBuf::from(value))
        };
        let (Some(wine), Some(server)) = (value("CX_ROOT"), value("WINESERVER")) else {
            return;
        };
        if value("WINEPREFIX") != Some(self.data().join("pfx")) {
            return;
        }
        let wine = wine.join("lib/wine/x86_64-unix/wine");
        let command = |program: &Path| {
            let mut command = Command::new(program);
            command
                .env_clear()
                .envs(recorded.env.iter().map(|(name, value)| (name, value)))
                .env("WINELOADER", &wine)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                // Steam mustn't treat this as part of the check.
                .process_group(0);
            command
        };
        // Wine stays ready for 30 seconds after its last program closes. Its
        // own services only stay open while another program is, so wait for
        // about 10 seconds.
        if command(&server).arg("-p30").status().is_ok() {
            let wait = ["cmd.exe", "/c", "ping -n 11 127.0.0.1 >nul"];
            let _ = command(&wine).args(wait).spawn();
        }
    }

    /// Steam's list of what to install, and the Wine files it's installed in.
    /// `None` if the list can't be read, so the check always runs.
    fn install_key(&self) -> Option<String> {
        if self.wants_full_launch() || self.bridgeplay_has_work() {
            return None;
        }
        let client = self.var("STEAM_COMPAT_CLIENT_INSTALL_PATH")?;
        // The list's path uses Windows separators.
        let list = self.args.get(2)?.to_str()?.replace('\\', "/");
        let list = fs::read_to_string(Path::new(client).join(list)).ok()?;
        let pfx = self.data().join("pfx");
        // Wine's saved settings change as it runs, so only check that they're
        // in the same place.
        Some(format!(
            "{}\n{}\n{}{}{}{list}",
            env!("CARGO_PKG_VERSION"),
            folder_id(&pfx)?,
            file_id(&self.bridgeplay.join("run")),
            file_id(&self.bridgeplay.join("build")),
            file_id(Path::new(self.args.get(1)?)),
        ))
    }

    fn start(&self) -> Result<i32> {
        listen_for_stop();
        self.turn_off_game_vsync();
        let saved = self.tool.join("launch");
        if let Some(recorded) = fs::read(&saved).ok().and_then(|data| self.matching(&data)) {
            let began = SystemTime::now();
            let status = self.start_directly(&recorded)?;
            // It's only reliable if the game draws something, so let
            // Bridgeplay do all of its steps next time.
            if status.is_none() || !self.drew_since(began) {
                let _ = fs::remove_file(&saved);
                let _ = fs::remove_file(self.tool.join("install-check"));
            }
            // If the saved command couldn't start at all, Bridgeplay can.
            if let Some(status) = status {
                return Ok(status);
            }
        }
        let _ = fs::remove_file(&saved);
        self.start_with_bridgeplay(&saved)
    }

    /// Returns the saved command if nothing it depends on has changed. The
    /// file is the key, two NULs, then the command.
    pub fn matching(&self, data: &[u8]) -> Option<Recorded> {
        let command = after_key(data)?;
        let key = &data[..data.len() - command.len() - 2];
        let same = key == self.launch_key()?.as_bytes();
        let recorded = same.then(|| parse(command)).flatten()?;
        let prefix = self.data().join("pfx");
        let ours = recorded
            .env
            .iter()
            .any(|(name, value)| name == "WINEPREFIX" && Path::new(value) == prefix);
        ours.then_some(recorded)
    }

    /// Everything that Bridgeplay's final command depends on. Returns `None`
    /// if Bridgeplay has work waiting, such as repairing the Wine files.
    pub fn launch_key(&self) -> Option<String> {
        if self.wants_full_launch() || self.bridgeplay_has_work() {
            return None;
        }
        let data = self.data();
        let support = &self.bridgeplay_data;
        let build = fs::read_to_string(self.bridgeplay.join("build")).ok()?;
        let wine = support
            .join(format!("runners/crossover-{}/CrossOver", build.trim()))
            .join("lib");
        let app = support.join(format!("launchers/{GAME_ID}/Just Cause 3.app/Contents"));
        let system = data.join("pfx/drive_c/windows/system32");
        let mut files = vec![
            PathBuf::from("/System/Library/CoreServices/SystemVersion.plist"),
            self.bridgeplay.join("run"),
            self.bridgeplay.join("build"),
            self.bridgeplay.join("flavor"),
            support.join("overlay-shim.dylib"),
            support.join("gamecontrollerdb.txt"),
            app.join("Info.plist"),
            app.join("MacOS/launcher"),
            app.join("MacOS/wine"),
            wine.join("../bin/wineserver"),
            wine.join("wine/x86_64-unix/wine"),
            wine.join("wine/x86_64-unix/ntdll.so"),
            wine.join("wine/x86_64-windows/d3d11.dll"),
            wine.join("notproton-backends/d3dmetal.enabled"),
            wine.join("external/libd3dshared.dylib"),
            wine.join("external/D3DMetal.framework/D3DMetal"),
            system.join("d3d11.dll"),
            system.join("dxgi.dll"),
            system.join("nvapi64.dll"),
            data.join("notproton-backend"),
            data.join("notproton-build"),
            data.join("notproton-msync"),
            data.join("notproton-game-drive"),
            data.join("notproton-hidden-controllers"),
        ];
        for folder in ["gamefixes-default", "gamefixes"] {
            for file in ["default.conf".into(), format!("{GAME_ID}.conf")] {
                files.push(support.join(folder).join(file));
            }
        }
        for folder in [
            support.join("bridge"),
            data.join("pfx/drive_c/Program Files (x86)/Steam"),
        ] {
            let mut inside: Vec<_> = fs::read_dir(&folder)
                .ok()?
                .filter_map(|file| Some(file.ok()?.path()))
                .filter(|path| path.is_file())
                .collect();
            inside.sort();
            files.extend(inside);
        }

        let mut key = format!("{}\n{}\n", env!("CARGO_PKG_VERSION"), env::consts::ARCH);
        key += &folder_id(&data.join("pfx"))?;
        // Adding or removing a file here, such as a mod, changes its folder.
        let game = Path::new(self.args.get(1)?).parent()?;
        key += &file_id(game);
        key += &file_id(Path::new(self.args.get(1)?));
        for file in files {
            key += &file_id(&file);
        }
        key += &format!("{:?}\n{:?}\n", self.args, env::current_dir().ok()?);
        for (name, value) in &self.env {
            if affects_launch(name) {
                key += &format!("{name:?}={value:?}\n");
            }
        }
        Some(key)
    }

    /// Whether Bridgeplay has work waiting, such as repairing the Wine files.
    fn bridgeplay_has_work(&self) -> bool {
        let data = self.data();
        ["notproton-switch", "notproton-rebuild"]
            .iter()
            .any(|waiting| data.join(waiting).exists())
    }

    /// Bridgeplay's setting that runs all of its steps on every launch.
    fn wants_full_launch(&self) -> bool {
        let set = |name: &str| self.var(name) == Some(OsStr::new("1"));
        set("BRIDGEPLAY_FULL_LAUNCH") || set("NOTPROTON_FULL_LAUNCH")
    }

    /// Runs the command Bridgeplay last used, with Steam's current details.
    /// Returns `None` if it couldn't start.
    fn start_directly(&self, recorded: &Recorded) -> Result<Option<i32>> {
        let (program, args) = recorded
            .command
            .split_first()
            .ok_or("The saved launch command is empty.")?;
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .envs(recorded.env.iter().map(|(name, value)| (name, value)))
            .envs(self.env.iter().filter(|(name, _)| from_steam(name)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Only watch a game process this launch starts, not one left over.
        let old_games = self.game_processes();
        // The game could draw before this program gets to run again.
        let began = SystemTime::now();
        let Ok(mut game) = command.spawn() else {
            self.log("couldn't start");
            return Ok(None);
        };
        self.log_at("start", began);
        // Like Bridgeplay, keep the Mac awake while the game is open.
        let _ = mac::keep_awake(game.id() as c_int);

        let mut stopped = None;
        // After the game quits, Wine keeps its services and Bridgeplay's Steam
        // helper open for 30 seconds, and Steam waits for them. So once the
        // game has quit, close them.
        let mut game_pid = None;
        let mut game_quit = false;
        let mut last_look = Instant::now();
        let status = loop {
            if !game_quit && game_pid.is_none() && last_look.elapsed() > Duration::from_millis(500)
            {
                game_pid = self
                    .game_processes()
                    .into_iter()
                    .find(|pid| !old_games.contains(pid));
                last_look = Instant::now();
            }
            // SAFETY: signal 0 only checks whether the process is still there.
            if let Some(pid) = game_pid
                && unsafe { kill(pid, 0) } != 0
            {
                self.log("game quit");
                self.close_wine(recorded);
                game_pid = None;
                game_quit = true;
            }
            if STOP.swap(false, Ordering::Relaxed) {
                self.log("stopping");
                self.stop_game();
                self.close_wine(recorded);
                stopped = Some(Instant::now());
            }
            // If Wine couldn't close it, close the program this started.
            if stopped.is_some_and(|time| time.elapsed() > Duration::from_secs(5)) {
                let _ = game.kill();
                stopped = None;
            }
            if let Some(status) = check(&mut game)? {
                break status;
            }
            thread::sleep(Duration::from_millis(2));
        };
        // Close anything the game left running, as Bridgeplay does.
        self.close_wine(recorded);
        self.log("ended");
        Ok(Some(exit_code(status)))
    }

    fn closing_lock(&self) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.tool.join("closing.lock"))
    }

    /// Closes the game itself straight away. Wine closes it too, but more
    /// slowly, and Steam only says the game has closed about two seconds after
    /// its last process ends. Only a game using this Wine prefix is closed.
    fn stop_game(&self) {
        for pid in self.game_processes() {
            // SAFETY: this only sends a signal to the game's own process.
            unsafe { kill(pid, SIGKILL) };
        }
    }

    /// The game's own Windows process, but only if it uses this Wine prefix.
    fn game_processes(&self) -> Vec<c_int> {
        let prefix = self.data().join("pfx");
        let wanted = [b"WINEPREFIX=".as_slice(), prefix.as_os_str().as_bytes()].concat();
        mac::processes()
            .into_iter()
            .filter(|process| is_game(process.command_line().as_bytes()))
            .filter(|process| {
                (process.environment.iter()).any(|item| item.as_bytes() == wanted.as_slice())
            })
            .map(|process| process.pid)
            .collect()
    }

    /// Closes this game's Wine, which closes the game and everything else it
    /// started at once. Only this game's Wine prefix is affected. This runs in
    /// the background, because Wine can take most of a second to save its
    /// settings, and Steam doesn't need to wait for that. Wine's command keeps
    /// the lock until it finishes, even after this exits.
    fn close_wine(&self, recorded: &Recorded) {
        let server = recorded.env.iter().find(|(name, _)| name == "WINESERVER");
        let (Some((_, server)), Ok(lock)) = (server, self.closing_lock()) else {
            return;
        };
        // If it's already closing, don't start again.
        if lock.try_lock().is_ok() {
            let _ = Command::new(server)
                .arg("-k")
                .env_clear()
                .envs(recorded.env.iter().map(|(name, value)| (name, value)))
                .stdin(Stdio::from(lock))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn();
        }
    }

    /// Starting Wine while the last session is still closing could fail or
    /// lose its settings. This gives up after ten seconds, in case it's stuck.
    fn wait_for_wine_to_close(&self) {
        let Ok(lock) = self.closing_lock() else {
            return;
        };
        let began = Instant::now();
        while lock.try_lock().is_err() && began.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Lets Bridgeplay do all of its usual steps. If the game draws something,
    /// saves the final command for next time.
    fn start_with_bridgeplay(&self, saved: &Path) -> Result<i32> {
        let record = self.tool.join("launch.partial");
        let _ = fs::remove_file(&record);
        let folder = self
            .copy_bridgeplay()
            .unwrap_or_else(|| self.bridgeplay.clone());
        let began = SystemTime::now();
        let mut game = self
            .bridgeplay_command(&folder)
            .env("JUSTONMAC_RECORD", &record)
            .spawn()
            .map_err(|error| failed("run", &folder, error))?;
        // Bridgeplay can change files that the key covers, so this has to be
        // the key from after its steps, when it saves the command. If anything
        // changes while the game is open, the command might not match.
        let mut key_at_start = None;
        let status = loop {
            if STOP.swap(false, Ordering::Relaxed) {
                // SAFETY: this process hasn't been waited for, so its number
                // can't belong to another one.
                unsafe { kill(game.id() as c_int, SIGTERM) };
            }
            if let Some(status) = check(&mut game)? {
                break status;
            }
            if key_at_start.is_none() && record.exists() {
                key_at_start = Some(self.launch_key());
            }
            thread::sleep(Duration::from_millis(10));
        };
        if let Ok(command) = fs::read(&record)
            && parse(&command).is_some()
            && self.drew_since(began)
            && let Some(key) = self.launch_key()
            && key_at_start == Some(Some(key.clone()))
        {
            let data = [key.as_bytes(), b"\0\0", &command].concat();
            let _ = write_private(&record, &data).and_then(|()| fs::rename(&record, saved));
        }
        let _ = fs::remove_file(&record);
        Ok(exit_code(status))
    }

    /// Copies Bridgeplay's tool, and changes the copy to save its command.
    /// Bridgeplay's own files are never changed. Its folder name stays the
    /// same, because the script uses it.
    pub fn copy_bridgeplay(&self) -> Option<PathBuf> {
        let script = fs::read_to_string(self.bridgeplay.join("run")).ok()?;
        if script.matches(START).count() != 1 {
            return None;
        }
        let copies = self.tool.join("recorder");
        let copy = copies.join(self.bridgeplay.file_name()?);
        let _ = fs::remove_dir_all(&copies);
        fs::create_dir_all(&copy).ok()?;
        for file in fs::read_dir(&self.bridgeplay).ok()? {
            let path = file.ok()?.path();
            if path.is_file() && !path.ends_with("run") {
                fs::copy(&path, copy.join(path.file_name()?)).ok()?;
            }
        }
        let run = copy.join("run");
        fs::write(&run, script.replace(START, &format!("{SAVE}{START}"))).ok()?;
        fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).ok()?;
        Some(copy)
    }

    /// Whether the game has drawn anything since `began`, based on the log
    /// that each launch replaces.
    fn drew_since(&self, began: SystemTime) -> bool {
        let log = self
            .bridgeplay_data
            .join(format!("launchers/{GAME_ID}/bridgeplay-wine.log"));
        let began = began.duration_since(UNIX_EPOCH).unwrap_or_default();
        let text = fs::read(log).unwrap_or_default();
        drew_after(&String::from_utf8_lossy(&text), began.as_millis())
    }

    /// Saves when each step happened, for tools/load-times.py.
    fn log(&self, step: &str) {
        self.log_at(step, SystemTime::now());
    }

    fn log_at(&self, step: &str, time: SystemTime) {
        let path = self.data().join("justonmac-launch.log");
        let is_big = fs::metadata(&path).is_ok_and(|file| file.len() > 64 * 1024);
        let now = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        let _ = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!is_big)
            .truncate(is_big)
            .open(path)
            .and_then(|mut file| writeln!(file, "{} {step}", now.as_millis()));
    }
}

/// Where the 0 or 1 of the game's VSync setting is, if it's there exactly once.
pub fn vsync_value(settings: &str) -> Option<usize> {
    let key = "\"DisplayVSync\"";
    if settings.matches(key).count() != 1 {
        return None;
    }
    let after = settings.find(key)? + key.len();
    let rest = &settings[after..];
    let colon = rest.trim_start();
    let value = colon.strip_prefix(':')?.trim_start();
    let at = settings.len() - value.len();
    let digit = value.as_bytes().first()?;
    // The whole value, not the start of a number such as 1.5 or 1e1.
    let ends = value
        .as_bytes()
        .get(1)
        .is_none_or(|next| matches!(next, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n'));
    (matches!(digit, b'0' | b'1') && ends).then_some(at)
}

pub fn drew_after(log: &str, milliseconds: u128) -> bool {
    log.lines()
        .filter(|line| line.contains("hook_next_drawable") && line.contains("drawable=yes"))
        .filter_map(|line| line.rsplit_once("t=")?.1.trim().parse::<u128>().ok())
        .any(|time| time >= milliseconds)
}

/// Variables such as SteamAppId and SteamUser, but not STEAM_COMPAT_APP_ID.
fn from_steam(name: &OsStr) -> bool {
    name.as_bytes().starts_with(b"Steam")
}

/// Whether Bridgeplay uses this variable to build its final command.
fn affects_launch(name: &OsStr) -> bool {
    let families = [
        "STEAM_",
        "BRIDGEPLAY_",
        "NOTPROTON_",
        "SDL_",
        "WINE",
        "CX_",
        "ROSETTA_",
        "FEX_",
        "DYLD_",
        "D3DM_",
        "DXMT_",
        "DXVK_",
        "VKD3D_",
        "MVK_",
        "MTL_",
        "STAGING_",
        "LC_",
    ];
    let single = [
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "PATH",
        "LANG",
        "TZ",
        "__CF_USER_TEXT_ENCODING",
    ];
    let name = name.to_string_lossy();
    single.contains(&name.as_ref()) || families.iter().any(|family| name.starts_with(family))
}

fn after_key(data: &[u8]) -> Option<&[u8]> {
    let end = data.windows(2).position(|pair| pair == b"\0\0")?;
    Some(&data[end + 2..])
}

/// Reads NUL-separated variables, then the command.
pub fn parse(data: &[u8]) -> Option<Recorded> {
    let items: Vec<_> = data.strip_suffix(b"\0")?.split(|&byte| byte == 0).collect();
    let is_name = |name: &[u8]| {
        !name.is_empty()
            && !name[0].is_ascii_digit()
            && name.iter().all(|&b| b == b'_' || b.is_ascii_alphanumeric())
    };
    let mut env = Vec::new();
    let mut command = Vec::new();
    for item in items {
        let equals = item.iter().position(|&byte| byte == b'=');
        match equals {
            Some(at) if command.is_empty() && is_name(&item[..at]) => env.push((
                OsString::from_vec(item[..at].to_vec()),
                OsString::from_vec(item[at + 1..].to_vec()),
            )),
            _ => command.push(OsString::from_vec(item.to_vec())),
        }
    }
    // Each name once, so every check sees the value the game gets.
    let mut names: Vec<_> = env.iter().map(|(name, _)| name).collect();
    names.sort();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return None;
    }
    let has = |wanted: &str| env.iter().any(|(name, _)| name == wanted);
    let complete = has("WINEPREFIX") && has("WINESERVER");
    let runs_game = command.len() > 1
        && Path::new(&command[0]).is_absolute()
        && command
            .iter()
            .any(|arg| arg.as_bytes().ends_with(b"JustCause3.exe"));
    (complete && runs_game).then_some(Recorded { env, command })
}

/// Changes if the file is edited. Missing files count too. Bridgeplay
/// rewrites some files whenever Steam opens, so small files are compared by
/// what's in them. Large ones, such as Wine's libraries, are compared by
/// their size, time and place on disk, so reading them doesn't slow the start.
fn file_id(path: &Path) -> String {
    const SMALL: u64 = 1024 * 1024;
    match fs::metadata(path) {
        Ok(file) if file.is_file() && file.size() <= SMALL => match fs::read(path) {
            Ok(data) => {
                let mut hasher = DefaultHasher::new();
                data.hash(&mut hasher);
                let mode = file.mode() & 0o7777;
                format!("{path:?} {} {mode:o} {:x}\n", data.len(), hasher.finish())
            }
            Err(_) => format!("{path:?} unreadable\n"),
        },
        Ok(file) => format!(
            "{path:?} {} {} {} {}.{}\n",
            file.dev(),
            file.ino(),
            file.size(),
            file.mtime(),
            file.mtime_nsec()
        ),
        Err(_) => format!("{path:?} missing\n"),
    }
}

/// Changes only if the folder is replaced, not when its contents change.
fn folder_id(path: &Path) -> Option<String> {
    let folder = fs::metadata(path).ok()?;
    Some(format!("{path:?} {} {}\n", folder.dev(), folder.ino()))
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let _ = fs::remove_file(path);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(data)
}

fn listen_for_stop() {
    for number in [SIGHUP, SIGINT, SIGTERM] {
        // SAFETY: the handler only sets an atomic value, which is allowed.
        unsafe { signal(number, stop_requested) };
    }
}

/// Whether a command line is the game's own Windows program, such as
/// `C:\Program Files\...\JustCause3.exe`.
pub fn is_game(command: &[u8]) -> bool {
    let program = b"\\JustCause3.exe";
    matches!(command, [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
        && command[3..]
            .windows(program.len())
            .any(|part| part == program)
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
