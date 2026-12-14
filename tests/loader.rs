//! Tests for running Windows programs with our own Windows code: how the
//! launcher reads Steam's requests, and the loader in
//! program/code/windows/loader.rs.
//!
//! The loader tests run Windows programs from tests/windows/, which are
//! built here with Rust's Windows target and its own linker, so they don't
//! need Windows or its SDK. They mostly use the functions the loader itself
//! provides, and a few checks use kernel32's and the C runtime's, as the
//! game does. The loader is Intel code, so those tests only run with
//! `--target x86_64-apple-darwin`, which Rosetta runs on Apple Silicon.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, process};

use just_on_mac::launcher::{
    LOCK_HOLDER, Request, app_id, bring_old_saves, check_program, date_and_time, first_settings,
    game_data, lock_file, lock_game, parent_holds_lock, request, steam_library, windows_drive_c,
};

fn env(items: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
    items
        .iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
}

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

const GAME: &str = "/lib/steamapps/common/Just Cause 3/JustCause3.exe";
const TOOL: &str = "/steam/compatibilitytools.d/justonmac-proton";
const RUN: &str = "/steam/compatibilitytools.d/justonmac-proton/run";

fn start(data: &str, extra: &[&str]) -> Request {
    Request::Start {
        program: GAME.into(),
        args: args(extra),
        drive_c: format!("{data}/justonmac/drive_c").into(),
        old_drive_c: format!("{data}/pfx/drive_c").into(),
        log: format!("{data}/justonmac-windows.log").into(),
    }
}

#[test]
fn the_launch_option_starts_the_game_with_our_windows_code() {
    // Steam acts like it's on Windows, and runs `"<run>" %command%`.
    let steam = env(&[("SteamAppId", "225540")]);
    let data = "/lib/steamapps/compatdata/225540";
    assert_eq!(
        request(Path::new(TOOL), &args(&[GAME, "-windowed"]), &steam),
        start(data, &["-windowed"])
    );
}

#[test]
fn works_as_the_compatibility_tool_that_older_versions_set_up() {
    let tool = Path::new(TOOL);
    let steam = env(&[
        ("STEAM_COMPAT_APP_ID", "225540"),
        ("STEAM_COMPAT_DATA_PATH", "/steam/compatdata/225540"),
    ]);
    let data = "/steam/compatdata/225540";
    let start_game = args(&["waitforexitandrun", GAME, "-windowed"]);
    assert_eq!(
        request(tool, &start_game, &steam),
        start(data, &["-windowed"])
    );
    // Both at once: the launch option runs this as the tool.
    let both = args(&[RUN, "waitforexitandrun", GAME]);
    assert_eq!(request(tool, &both, &steam), start(data, &[]));
    let inside = args(&["waitforexitandrun", RUN, GAME]);
    assert_eq!(request(tool, &inside, &steam), start(data, &[]));

    // Steam's install check has nothing to do.
    let check = args(&[
        "run",
        "/steam/legacycompat/iscriptevaluator.exe",
        "--get-current-step",
    ]);
    assert_eq!(request(tool, &check, &steam), Request::Nothing);
    // The game's drives are the Mac's own folders.
    let path = args(&["getcompatpath", GAME]);
    assert_eq!(request(tool, &path, &steam), Request::Path(args(&[GAME])));
    assert_eq!(request(tool, &[], &steam), Request::Usage);
}

#[test]
fn runs_mac_programs_that_a_launch_option_puts_first() {
    // Such as `/usr/bin/env NAME=value %command%` inside the tool's command.
    let command = args(&["waitforexitandrun", "/usr/bin/env", "A=1", RUN, GAME]);
    assert_eq!(
        request(Path::new(TOOL), &command, &env(&[])),
        Request::Run {
            program: "/usr/bin/env".into(),
            args: args(&["A=1", RUN, GAME]),
        }
    );
}

/// A Steam library with two games' manifests, and the folder of each.
fn library() -> (Folder, PathBuf, PathBuf) {
    let folder = Folder::new();
    let steamapps = folder.0.join("steamapps");
    let manifest = |id: &str, dir: &str| {
        let text = format!(
            "\"AppState\"\n{{\n\t\"appid\"\t\t\"{id}\"\n\t\"installdir\"\t\t\"{dir}\"\n}}\n"
        );
        put(&steamapps.join(format!("appmanifest_{id}.acf")), &text);
    };
    manifest("225540", "Just Cause 3");
    manifest("480", "Spacewar");
    let game = steamapps.join("common/Just Cause 3/JustCause3.exe");
    let other = steamapps.join("common/Spacewar/Bin/Spacewar.exe");
    put(&game, "");
    put(&other, "");
    (folder, game, other)
}

#[test]
fn finds_the_game_from_its_steam_manifest() {
    let (folder, game, other) = library();
    let compatdata = folder.0.join("steamapps/compatdata");
    assert_eq!(app_id(&game, &env(&[])), Some("225540".into()));
    assert_eq!(app_id(&other, &env(&[])), Some("480".into()));
    // The manifest wins over a variable left over from something else.
    let stale = env(&[("SteamAppId", "999")]);
    assert_eq!(app_id(&other, &stale), Some("480".into()));
    // Steam's own folder wins.
    let steam = env(&[("STEAM_COMPAT_DATA_PATH", "/steam/compatdata/1")]);
    assert_eq!(game_data(&game, &steam), Some("/steam/compatdata/1".into()));
    // Without Steam's details, the Play button finds the same folder.
    assert_eq!(
        request(Path::new(TOOL), &[game.clone().into()], &env(&[])),
        Request::Start {
            program: game.clone(),
            args: Vec::new(),
            drive_c: compatdata.join("225540/justonmac/drive_c"),
            old_drive_c: compatdata.join("225540/pfx/drive_c"),
            log: compatdata.join("225540/justonmac-windows.log"),
        }
    );
    // A program in no game's folder has no app, unless Steam says.
    let loose = folder.0.join("steamapps/common/Unknown/x.exe");
    assert_eq!(app_id(&loose, &env(&[])), None);
    assert_eq!(game_data(&loose, &env(&[])), None);
    assert_eq!(app_id(&loose, &stale), Some("999".into()));
}

#[test]
fn dot_dots_in_the_path_dont_hide_the_game() {
    let (folder, game, _) = library();
    // Through a folder that isn't there, so only the path can say.
    let roundabout = folder
        .0
        .join("steamapps/common/Spacewar/Missing/../../Just Cause 3/JustCause3.exe");
    assert_eq!(app_id(&roundabout, &env(&[])), Some("225540".into()));
    let stale = env(&[("SteamAppId", "480")]);
    assert_eq!(app_id(&game, &stale), Some("225540".into()));
}

#[test]
fn just_cause_3_needs_no_manifest() {
    let folder = Folder::new();
    let common = folder.0.join("steamapps/common");
    let game = common.join("Just Cause 3/JustCause3.exe");
    put(&game, "");
    assert_eq!(app_id(&game, &env(&[])), Some("225540".into()));
    // Only the game itself.
    let other = common.join("Just Cause 3/Tools/JustCause3.exe");
    assert_eq!(app_id(&other, &env(&[])), None);
    assert_eq!(
        app_id(&common.join("Other/JustCause3.exe"), &env(&[])),
        None
    );
    assert_eq!(app_id(&common.join("Just Cause 3/x.exe"), &env(&[])), None);
}

#[test]
fn starting_the_game_directly_uses_the_play_buttons_c_drive() {
    // So it finds the same saves as when Steam starts it.
    let (folder, game, _) = library();
    let drive = folder
        .0
        .join("steamapps/compatdata/225540/justonmac/drive_c");
    assert_eq!(windows_drive_c(&game, &env(&[])), Some(drive.clone()));
    // Through a link to the library, too.
    let link = folder.0.join("link");
    std::os::unix::fs::symlink(folder.0.join("steamapps/common/Just Cause 3"), &link).unwrap();
    let real = fs::canonicalize(&folder.0).unwrap();
    assert_eq!(
        windows_drive_c(&link.join("JustCause3.exe"), &env(&[])),
        Some(real.join("steamapps/compatdata/225540/justonmac/drive_c"))
    );
    // JUSTONMAC_DRIVE_C chooses another, unless it's empty.
    let chosen = env(&[("JUSTONMAC_DRIVE_C", "/tmp/c")]);
    assert_eq!(windows_drive_c(&game, &chosen), Some("/tmp/c".into()));
    let empty = env(&[("JUSTONMAC_DRIVE_C", "")]);
    assert_eq!(windows_drive_c(&game, &empty), Some(drive));
    // A program outside Steam gets the loader's default.
    assert_eq!(windows_drive_c(Path::new("/games/x.exe"), &env(&[])), None);
}

#[test]
fn only_one_copy_of_the_game_uses_a_c_drive() {
    let folder = Folder::new();
    let drive = folder.0.join("justonmac/drive_c");
    fs::create_dir_all(&drive).unwrap();
    let first = lock_game(&drive).unwrap();
    let second = lock_game(&drive).err().unwrap();
    assert!(second.contains("already running"), "{second}");
    drop(first);
    assert!(lock_game(&drive).is_ok());
}

#[test]
fn every_c_drive_has_its_own_lock() {
    let folder = Folder::new();
    let (one, two) = (folder.0.join("one"), folder.0.join("two"));
    fs::create_dir_all(&one).unwrap();
    fs::create_dir_all(&two).unwrap();
    assert_ne!(lock_file(&one), lock_file(&two));
    assert_eq!(
        lock_file(&folder.0.join("justonmac/drive_c")),
        folder.0.join("justonmac/running.lock")
    );
    let _one = lock_game(&one).unwrap();
    let _two = lock_game(&two).unwrap();
    assert!(lock_game(&one).is_err());
}

#[test]
fn a_start_skips_the_lock_only_when_its_parent_holds_it() {
    let holder = env(&[(LOCK_HOLDER, "4242")]);
    assert!(parent_holds_lock(&holder, 4242));
    // Left over from a start further up, or from nothing.
    assert!(!parent_holds_lock(&holder, 4243));
    assert!(!parent_holds_lock(&env(&[]), 4242));
    assert!(!parent_holds_lock(&env(&[(LOCK_HOLDER, "x")]), 4242));
}

#[test]
fn checks_that_the_program_is_a_64_bit_windows_program() {
    let folder = Folder::new();
    let missing = folder.0.join("missing.exe");
    assert!(check_program(&missing).is_err());
    let text = folder.0.join("text.exe");
    put(&text, "not a program");
    assert!(check_program(&text).is_err());
    // The smallest headers that say so: MZ, then PE for x86-64 and PE32+.
    let mut headers = vec![0u8; 0x200];
    headers[..2].copy_from_slice(b"MZ");
    headers[0x3c] = 0x80;
    headers[0x80..0x86].copy_from_slice(b"PE\0\0\x64\x86");
    headers[0x98..0x9a].copy_from_slice(&[0x0b, 0x02]);
    let program = folder.0.join("game.exe");
    fs::write(&program, &headers).unwrap();
    assert!(check_program(&program).is_ok());
    // A 32-bit one isn't.
    headers[0x84..0x86].copy_from_slice(&[0x4c, 0x01]);
    fs::write(&program, &headers).unwrap();
    assert!(check_program(&program).is_err());
    // The PE header can be anywhere the DOS header says, such as after a
    // long DOS stub.
    let mut far = vec![0u8; 0x3000];
    far[..2].copy_from_slice(b"MZ");
    far[0x3c..0x40].copy_from_slice(&0x2000u32.to_le_bytes());
    far[0x2000..0x2006].copy_from_slice(b"PE\0\0\x64\x86");
    far[0x2018..0x201a].copy_from_slice(&[0x0b, 0x02]);
    fs::write(&program, &far).unwrap();
    assert!(check_program(&program).is_ok());
    // One that says past the end isn't a program.
    far[0x3c..0x40].copy_from_slice(&0x4000u32.to_le_bytes());
    fs::write(&program, &far).unwrap();
    assert!(check_program(&program).is_err());
}

#[test]
fn the_steam_library_is_the_games_s_drive() {
    assert_eq!(steam_library(Path::new(GAME)), PathBuf::from("/lib"));
    assert_eq!(
        steam_library(Path::new("/games/x.exe")),
        PathBuf::from("/games")
    );
}

/// A temporary folder, deleted when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(env::temp_dir().join(format!("just-on-mac-saves-{}-{id}", process::id())))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const SAVES: &str = "users/steamuser/Documents/Square Enix/Just Cause 3/Saves";

fn put(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// Every file in a folder, as `path=text`, sorted.
fn files(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(next) = folders.pop() {
        for entry in fs::read_dir(&next).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let name = path.strip_prefix(folder).unwrap().display().to_string();
                found.push(format!("{name}={}", read(&path)));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn stops_if_bridgeplays_saves_cant_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let home = Folder::new();
    let (old, new) = (home.0.join("pfx/drive_c"), home.0.join("justonmac/drive_c"));
    let old_saves = old.join(SAVES);
    put(&old_saves.join("765/player_save_data"), "progress");
    // Nothing to copy only when there's no folder.
    assert!(
        bring_old_saves(&home.0.join("none"), &new, SystemTime::now())
            .unwrap()
            .is_empty()
    );
    fs::set_permissions(&old_saves, fs::Permissions::from_mode(0o000)).unwrap();
    let result = bring_old_saves(&old, &new, SystemTime::now());
    fs::set_permissions(&old_saves, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        result.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert!(!new.join(SAVES).exists());
}

#[test]
fn files_in_the_saves_folders_dont_stop_the_start() {
    let home = Folder::new();
    let (old, new) = (home.0.join("pfx/drive_c"), home.0.join("justonmac/drive_c"));
    let (old_saves, new_saves) = (old.join(SAVES), new.join(SAVES));
    put(&old_saves.join("765/player_save_data"), "progress");
    put(&old_saves.join(".DS_Store"), "finder");
    put(&old_saves.join("notes.txt"), "a file");
    put(&new_saves.join(".DS_Store"), "finder");
    put(&new_saves.join("765"), "a file where a profile goes");
    assert_eq!(
        bring_old_saves(&old, &new, SystemTime::now()).unwrap(),
        ["765"]
    );
    assert_eq!(read(&new_saves.join("765/player_save_data")), "progress");
}

#[test]
fn brings_the_players_progress_from_bridgeplay() {
    let home = Folder::new();
    let (old, new) = (home.0.join("pfx/drive_c"), home.0.join("justonmac/drive_c"));
    let (old_saves, new_saves) = (old.join(SAVES), new.join(SAVES));
    // Bridgeplay's drive has the real progress, and runs with our own code
    // have already saved settings and a few files, without progress.
    put(&old_saves.join("0/settings.json"), "old settings");
    put(&old_saves.join("765/player_save_data"), "progress");
    put(&old_saves.join("765/tasks"), "old tasks");
    put(&old_saves.join("765/slot/1"), "old slot");
    put(&new_saves.join("0/settings.json"), "new settings");
    put(&new_saves.join("765/tasks"), "new tasks");
    put(&new_saves.join("765/items"), "new items");
    let old_files = files(&old);
    let time = UNIX_EPOCH + Duration::from_secs(1_781_276_645);

    let brought = bring_old_saves(&old, &new, time).unwrap();
    assert_eq!(brought, ["0", "765"]);
    assert_eq!(
        files(&new_saves),
        [
            "0/settings.json=old settings",
            "765/player_save_data=progress",
            "765/slot/1=old slot",
            "765/tasks=old tasks"
        ]
    );
    // What it replaced is kept, and Bridgeplay's drive isn't changed.
    // Named by the local date and time, which `dates_backups` checks.
    let backups: Vec<_> = fs::read_dir(new_saves.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("Saves backup 2026-06-1"))
        })
        .collect();
    assert_eq!(backups.len(), 1);
    let backup = &backups[0];
    assert_eq!(
        files(backup),
        [
            "0/settings.json=new settings",
            "765/items=new items",
            "765/tasks=new tasks"
        ]
    );
    assert_eq!(files(&old), old_files);

    // Once our drive has progress, it's never replaced.
    put(&new_saves.join("765/player_save_data"), "newer progress");
    put(&old_saves.join("0/settings.json"), "changed");
    let later = time + Duration::from_secs(60);
    assert!(bring_old_saves(&old, &new, later).unwrap().is_empty());
    assert_eq!(
        read(&new_saves.join("765/player_save_data")),
        "newer progress"
    );
    assert_eq!(read(&new_saves.join("0/settings.json")), "old settings");

    // Another account's progress comes later, and nothing else is replaced.
    put(&old_saves.join("999/player_save_data"), "other progress");
    assert_eq!(bring_old_saves(&old, &new, later).unwrap(), ["999"]);
    assert_eq!(
        read(&new_saves.join("999/player_save_data")),
        "other progress"
    );
    assert_eq!(
        read(&new_saves.join("765/player_save_data")),
        "newer progress"
    );
    let dirs = fs::read_dir(new_saves.parent().unwrap()).unwrap().count();
    assert_eq!(dirs, 2, "only Saves and one backup");
}

#[test]
fn copies_old_settings_only_if_ours_has_none() {
    let home = Folder::new();
    let (old, new) = (home.0.join("old"), home.0.join("new"));
    // Without Bridgeplay's drive, there's nothing to do.
    assert!(
        bring_old_saves(&old, &new, SystemTime::now())
            .unwrap()
            .is_empty()
    );
    assert!(!new.exists());

    put(&old.join(SAVES).join("0/settings.json"), "old settings");
    assert_eq!(
        bring_old_saves(&old, &new, SystemTime::now()).unwrap(),
        ["0"]
    );
    assert_eq!(
        read(&new.join(SAVES).join("0/settings.json")),
        "old settings"
    );
    put(&new.join(SAVES).join("0/settings.json"), "new settings");
    assert!(
        bring_old_saves(&old, &new, SystemTime::now())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        read(&new.join(SAVES).join("0/settings.json")),
        "new settings"
    );

    // Links aren't followed, so nothing outside the drive is copied.
    let outside = home.0.join("outside");
    put(&outside.join("player_save_data"), "not a save");
    std::os::unix::fs::symlink(&outside, old.join(SAVES).join("777")).unwrap();
    assert!(
        bring_old_saves(&old, &new, SystemTime::now())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_new_game_starts_at_the_size_it_is_given() {
    let home = Folder::new();
    let drive_c = home.0.join("justonmac/drive_c");
    let settings = drive_c.join(SAVES).join("0/settings.json");
    assert!(first_settings(&drive_c, (1512, 982)).unwrap());
    let text = read(&settings);
    assert!(text.contains("\"DisplayFullscreenWidth\": 1512"), "{text}");
    assert!(text.contains("\"DisplayFullscreenHeight\": 982"), "{text}");
    // Settings the game has, or Bridgeplay's, stay as they are.
    put(&settings, "the player's settings");
    assert!(!first_settings(&drive_c, (1512, 982)).unwrap());
    assert_eq!(read(&settings), "the player's settings");
}

#[test]
fn dates_backups() {
    assert_eq!(date_and_time(UNIX_EPOCH), "1970-01-01 00.00.00");
    let leap_day = UNIX_EPOCH + Duration::from_secs(951_782_400 + 3_661);
    assert_eq!(date_and_time(leap_day), "2000-02-29 01.01.01");
}

#[cfg(target_arch = "x86_64")]
mod loader {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::{env, fs, mem};

    use just_on_mac::windows::{Drives, loader};

    const TARGET: &str = "x86_64-pc-windows-msvc";

    /// Builds the Windows test programs once, and returns their folder.
    fn programs() -> &'static Path {
        static FOLDER: OnceLock<PathBuf> = OnceLock::new();
        FOLDER.get_or_init(|| {
            let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("windows-programs");
            fs::create_dir_all(folder.join("c")).unwrap();
            let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/windows");
            // Cargo says where it is, and rustc is next to it.
            let rustc = env::var_os("CARGO")
                .map(PathBuf::from)
                .and_then(|cargo| Some(cargo.parent()?.join("rustc")))
                .filter(|rustc| rustc.exists())
                .unwrap_or_else(|| "rustc".into());
            let installed = Command::new(&rustc)
                .args(["--print", "target-libdir", "--target", TARGET])
                .output()
                .ok()
                .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
                .is_some_and(|libraries| {
                    libraries.join("libcore.rlib").exists() || has_core(&libraries)
                });
            assert!(
                installed,
                "Rust's {TARGET} target is missing. Run tools/setup.sh."
            );
            let build = |source: &str, output: &str, extra: &[&str]| {
                let result = Command::new(&rustc)
                    .args(["--edition", "2024", "--target", TARGET])
                    .args([
                        "-C",
                        "panic=abort",
                        "-C",
                        "opt-level=1",
                        "-C",
                        "debuginfo=0",
                    ])
                    .args(["-C", "linker=rust-lld", "-C", "link-arg=/nodefaultlib"])
                    .args(["-C", "link-arg=/debug:none"])
                    .args(extra)
                    .arg("-o")
                    .arg(folder.join(output))
                    .arg(sources.join(source))
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "building {source} failed:\n{}",
                    String::from_utf8_lossy(&result.stderr)
                );
            };
            // The DLL asks for the programs' address, so the loader moves it.
            build(
                "helper.rs",
                "helper.dll",
                &[
                    "--crate-type=cdylib",
                    "-Clink-arg=/entry:DllMain",
                    "-Clink-arg=/base:0x140000000",
                    "-Clink-arg=/export:helper_forwarded=kernel32.GetLastError",
                ],
            );
            // It forwards to a copy of the helper that nothing has loaded.
            build(
                "helper.rs",
                "forwarder.dll",
                &[
                    "--crate-type=cdylib",
                    "-Clink-arg=/entry:DllMain",
                    "-Clink-arg=/base:0x140000000",
                    "-Clink-arg=/export:helper_forwarded=kernel32.GetLastError",
                    "-Clink-arg=/export:fwd_event_count=helper3.helper_event_count",
                ],
            );
            fs::copy(folder.join("helper.dll"), folder.join("helper3.dll")).unwrap();
            for program in ["basics", "exceptions"] {
                build(
                    &format!("{program}.rs"),
                    &format!("{program}.exe"),
                    &[
                        "--crate-type=bin",
                        "-Clink-arg=/entry:start",
                        "-Clink-arg=/subsystem:console",
                    ],
                );
            }
            folder
        })
    }

    fn has_core(libraries: &Path) -> bool {
        fs::read_dir(libraries).is_ok_and(|files| {
            files
                .filter_map(|file| file.ok())
                .any(|file| file.file_name().to_string_lossy().starts_with("libcore-"))
        })
    }

    /// Runs a test program with the loader, with `mode` as its argument.
    fn run(program: &str, mode: &str) -> Output {
        // Each run has its own C: drive, as a drive is locked while in use.
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let folder = programs();
        let drive = folder.join(format!("c{}", RUNS.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&drive).unwrap();
        Command::new(env!("CARGO_BIN_EXE_just-on-mac"))
            .arg("--windows")
            .arg(folder.join(program))
            .arg(mode)
            .env("JUSTONMAC_DRIVE_C", drive)
            .env_remove("JUSTONMAC_LOG")
            .output()
            .unwrap()
    }

    fn assert_exits(output: &Output, code: i32) {
        assert_eq!(
            output.status.code(),
            Some(code),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn stderr(output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    #[test]
    fn programs_get_their_windows_environment_and_dlls() {
        // The program checks its TEB, PEB, module lists, TLS, FLS, its moved
        // DLL and a forwarded export, and exits with the first that's wrong.
        assert_exits(&run("basics.exe", "basics"), 0);
    }

    #[test]
    fn a_program_ends_with_its_exit_code() {
        assert_exits(&run("basics.exe", "return"), 42);
        assert_exits(&run("basics.exe", "exit-thread"), 43);
    }

    #[test]
    fn a_missing_function_stops_the_program_and_says_what_it_was() {
        let output = run("basics.exe", "missing");
        assert_exits(&output, loader::MISSING_EXIT_CODE);
        assert!(stderr(&output).contains("missing kernel32.dll!JustOnMacMissingFunction"));
        let output = run("basics.exe", "missing-dll");
        assert_exits(&output, loader::MISSING_EXIT_CODE);
        assert!(
            stderr(&output).contains("missing justonmac_no_such_dll.dll!FromADllThatIsntThere")
        );
    }

    #[test]
    fn programs_get_their_command_line_and_s_drive() {
        assert_exits(&run("basics.exe", "command-line"), 0);
    }

    #[test]
    fn waiting_for_the_first_thread_ends_when_it_calls_exit_thread() {
        assert_exits(&run("basics.exe", "exit-main-thread"), 0);
    }

    #[test]
    fn a_first_thread_that_calls_exit_thread_abandons_its_mutexes() {
        // Its macOS thread lives on until the program ends, but the thread
        // waiting for its mutex must hear that it was abandoned.
        assert_exits(&run("basics.exe", "exit-main-thread-owning-a-mutex"), 0);
    }

    #[test]
    fn a_forwarded_export_starts_its_dll_first() {
        assert_exits(&run("basics.exe", "forwarder"), 0);
    }

    #[test]
    fn the_c_runtime_handler_can_catch_exceptions() {
        // __C_specific_handler is Rust, which Windows code can't unwind
        // through, so RtlUnwindEx must start from the handler's frame.
        assert_exits(&run("exceptions.exe", "c-handler"), 0);
    }

    #[test]
    fn exceptions_reach_the_programs_handlers() {
        // RaiseException, crashes, frame and vectored handlers, unwinding
        // and stack walks. The program exits with the first check that fails.
        assert_exits(&run("exceptions.exe", "seh"), 0);
    }

    #[test]
    fn the_unhandled_exception_filter_gets_the_last_chance() {
        // The filter ends the program with 77 when it sees the exception.
        assert_exits(&run("exceptions.exe", "unhandled"), 77);
        // Or it continues after RaiseException, and the program exits with 78.
        assert_exits(&run("exceptions.exe", "unhandled-continue"), 78);
        // A thread that jumps to null crashes in the game, not in us.
        assert_exits(&run("exceptions.exe", "thread-null"), 79);
    }

    #[test]
    fn an_unhandled_crash_says_where_it_was() {
        let output = run("exceptions.exe", "crash");
        // Windows' exit code is the exception's, 0xc0000005, which macOS
        // shortens to its last byte.
        assert_exits(&output, 5);
        let text = stderr(&output);
        assert!(text.contains("access violation reading 0x8"), "{text}");
        assert!(text.contains("at exceptions.exe+0x"), "{text}");
    }

    type ThreadFunction = unsafe extern "win64" fn(usize) -> u32;

    #[test]
    fn dlls_and_threads_work_in_this_process() {
        let folder = programs();
        loader::start(Drives {
            c: folder.join("c"),
            s: folder.to_path_buf(),
        });
        // This thread now has a Windows environment too.
        let id = loader::thread_id();
        assert_ne!(id, 0);
        assert_eq!(loader::thread_id(), id);
        loader::set_last_error(17);
        assert_eq!(loader::last_error(), 17);

        let helper = loader::load_library("S:\\helper.dll").expect("helper.dll loads");
        assert_eq!(loader::module_handle(Some("HELPER.DLL")), Some(helper));
        assert_eq!(loader::load_library("helper"), Some(helper));
        assert_eq!(
            loader::module_path(helper).map(|path| fs::canonicalize(path).unwrap()),
            Some(fs::canonicalize(folder.join("helper.dll")).unwrap())
        );
        let get =
            |name: &str| loader::proc_address(helper, name).unwrap_or_else(|| panic!("{name}"));
        // SAFETY: these are the helper's functions, with these types.
        unsafe {
            let add: unsafe extern "win64" fn(u64, u64) -> u64 = mem::transmute(get("helper_add"));
            assert_eq!(add(2, 3), 108);
        }
        assert_eq!(loader::proc_address(helper, "#1"), Some(get("DllMain")));
        assert_eq!(loader::proc_address(helper, "no_such_function"), None);
        let kernel32 = loader::module_handle(Some("kernel32.dll")).expect("kernel32 is loaded");
        assert!(loader::proc_address(kernel32, "TlsAlloc").is_some());
        // A forwarded export leads to the function it names.
        assert_eq!(
            loader::proc_address(helper, "helper_forwarded"),
            loader::proc_address(kernel32, "GetLastError")
        );

        // SAFETY: these are the helper's thread functions, with these types.
        let call = |name: &str| unsafe { mem::transmute::<usize, ThreadFunction>(get(name)) };
        // SAFETY: helper_prepare takes no arguments.
        unsafe { call("helper_prepare")(0) };
        let thread = |name: &str, parameter: usize| {
            loader::new_thread(get(name), parameter, 0).expect("the thread starts")
        };
        // Two threads at once, which each check their own TEB, TLS and FLS.
        let (first_id, first) = thread("helper_thread", 11);
        let (second_id, second) = thread("helper_thread", 22);
        assert_ne!(first_id, second_id);
        assert_eq!(first.join().unwrap(), 0);
        assert_eq!(second.join().unwrap(), 0);
        // FLS callbacks run when a thread ends.
        // SAFETY: it takes no arguments.
        assert_eq!(unsafe { call("helper_fls_freed")(0) }, 33);
        let (id, handle) = thread("helper_thread_id", 0);
        assert_eq!(handle.join().unwrap(), id);
        assert_eq!(thread("helper_exit_thread", 5).1.join().unwrap(), 6);
        assert_eq!(thread("helper_crash_and_continue", 0).1.join().unwrap(), 77);

        // The DLL heard about each thread starting and ending.
        let event = |index: usize| -> u32 {
            // SAFETY: helper_event takes an index.
            unsafe { call("helper_event")(index) }
        };
        // SAFETY: it takes no arguments.
        let count = unsafe { call("helper_event_count")(0) } as usize;
        let events: Vec<u32> = (0..count).map(event).collect();
        assert_eq!(&events[..2], &[101, 1]);
        assert_eq!(events.iter().filter(|&&event| event == 2).count(), 5);
        assert_eq!(events.iter().filter(|&&event| event == 3).count(), 5);

        // SAFETY: these are kernel32's functions, with these types.
        let kernel = |name: &str| loader::proc_address(kernel32, name).expect(name);
        // Moved modules are on 64 KB boundaries, like Windows', and an
        // address inside one finds it.
        assert_eq!(helper % 0x10000, 0);
        let add = get("helper_add");
        let mut found = 0;
        let module_handle_ex: unsafe extern "win64" fn(u32, usize, *mut usize) -> i32 =
            unsafe { mem::transmute(kernel("GetModuleHandleExW")) };
        // SAFETY: GetModuleHandleExW with FROM_ADDRESS and UNCHANGED_REFCOUNT.
        assert_eq!(unsafe { module_handle_ex(6, add, &mut found) }, 1);
        assert_eq!(found, helper);
        // Without UNCHANGED_REFCOUNT, it counts as another use.
        let name: Vec<u16> = "helper.dll\0".encode_utf16().collect();
        // SAFETY: GetModuleHandleExW with a name.
        assert_eq!(
            unsafe { module_handle_ex(0, name.as_ptr() as usize, &mut found) },
            1
        );
        assert_eq!(found, helper);
        assert!(loader::free_library(helper));
        // Its code is part of its image.
        let virtual_query: unsafe extern "win64" fn(usize, *mut u8, usize) -> usize =
            unsafe { mem::transmute(kernel("VirtualQuery")) };
        let mut info = [0u8; 48];
        // SAFETY: room for a MEMORY_BASIC_INFORMATION.
        assert_eq!(unsafe { virtual_query(add, info.as_mut_ptr(), 48) }, 48);
        let allocation = usize::from_le_bytes(info[8..16].try_into().unwrap());
        let kind = u32::from_le_bytes(info[40..44].try_into().unwrap());
        assert_eq!((allocation, kind), (helper, 0x100_0000)); // MEM_IMAGE

        // Loaded twice, so it needs freeing twice.
        assert!(loader::free_library(helper));
        assert_eq!(loader::module_handle(Some("helper.dll")), Some(helper));
        assert!(loader::free_library(helper));
        assert_eq!(loader::module_handle(Some("helper.dll")), None);
        assert!(!loader::free_library(helper));

        the_thread_count_includes_threads_still_starting();
        critical_sections_say_which_thread_has_them(kernel32);
        suspending_and_resuming_never_loses_a_thread(kernel32);
        broken_dlls_are_refused(folder);
        load_library_keeps_the_folder(folder, kernel32);
        a_path_loads_that_file(folder);
        module_handle_ex_never_finds_an_unloaded_module(kernel32);
    }

    fn kernel32_function<F: Copy>(kernel32: usize, name: &str) -> F {
        let address = loader::proc_address(kernel32, name).expect(name);
        assert_eq!(mem::size_of::<F>(), mem::size_of::<usize>());
        // SAFETY: the caller asks for the function's real type.
        unsafe { mem::transmute_copy(&address) }
    }

    fn critical_sections_say_which_thread_has_them(kernel32: usize) {
        type Section = unsafe extern "win64" fn(*mut u8);
        let initialize: Section = kernel32_function(kernel32, "InitializeCriticalSection");
        let enter: Section = kernel32_function(kernel32, "EnterCriticalSection");
        let leave: Section = kernel32_function(kernel32, "LeaveCriticalSection");
        let mut section = [0u64; 5];
        let section = section.as_mut_ptr().cast::<u8>();
        // SAFETY: room for a CRITICAL_SECTION.
        unsafe {
            initialize(section);
            enter(section);
            // OwningThread, like Windows, is the thread's ID.
            assert_eq!(
                *(section.add(0x10) as *const usize),
                loader::thread_id() as usize
            );
            leave(section);
            assert_eq!(*(section.add(0x10) as *const usize), 0);
        }
    }

    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static GO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    unsafe extern "win64" fn start_then_wait(_: usize) -> u32 {
        use std::sync::atomic::Ordering::SeqCst;
        STARTED.store(true, SeqCst);
        while !GO.load(SeqCst) {
            std::hint::spin_loop();
        }
        0
    }

    /// When the program's first thread calls ExitThread, the program runs
    /// while `windows_threads` counts another thread. A new thread must be
    /// counted all the way from `new_thread` until it ends, including the
    /// moment it moves from starting to running. Busy threads interrupt the
    /// counting at any point, like a loaded machine does.
    fn the_thread_count_includes_threads_still_starting() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let stop = Arc::new(AtomicBool::new(false));
        let cores = std::thread::available_parallelism().map_or(4, |count| count.get());
        let busy: Vec<_> = (0..cores * 2)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(SeqCst) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        let before = loader::windows_threads();
        for _ in 0..2000 {
            STARTED.store(false, SeqCst);
            GO.store(false, SeqCst);
            let (_, thread) = loader::new_thread(start_then_wait as *const () as usize, 0, 0)
                .expect("the thread starts");
            loop {
                let started = STARTED.load(SeqCst);
                assert!(
                    loader::windows_threads() > before,
                    "a thread that hasn't ended wasn't counted"
                );
                if started {
                    break;
                }
            }
            GO.store(true, SeqCst);
            assert_eq!(thread.join().unwrap(), 0);
        }
        stop.store(true, SeqCst);
        for thread in busy {
            thread.join().unwrap();
        }
    }

    static SPINS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    unsafe extern "win64" fn spin(_: usize) -> u32 {
        use std::sync::atomic::Ordering::SeqCst;
        while !STOP.load(SeqCst) {
            SPINS.fetch_add(1, SeqCst);
            std::hint::spin_loop();
        }
        0
    }

    /// One thread suspends while another resumes whenever it's suspended.
    /// Afterwards, with nothing suspending it, the thread must still run.
    fn suspending_and_resuming_never_loses_a_thread(kernel32: usize) {
        use std::sync::atomic::Ordering::SeqCst;
        type CreateThread =
            unsafe extern "win64" fn(usize, usize, usize, usize, u32, *mut u32) -> usize;
        type Count = unsafe extern "win64" fn(usize) -> u32;
        let create: CreateThread = kernel32_function(kernel32, "CreateThread");
        let suspend: Count = kernel32_function(kernel32, "SuspendThread");
        let resume: Count = kernel32_function(kernel32, "ResumeThread");
        // SAFETY: spin is a thread function.
        let thread =
            unsafe { create(0, 0, spin as *const () as usize, 0, 0, std::ptr::null_mut()) };
        assert_ne!(thread, 0);
        while SPINS.load(SeqCst) == 0 {
            std::thread::yield_now();
        }
        let resumer = std::thread::spawn(move || {
            for _ in 0..20_000 {
                // SAFETY: the thread's handle.
                unsafe { resume(thread) };
            }
        });
        for _ in 0..20_000 {
            // SAFETY: the thread's handle.
            unsafe { suspend(thread) };
        }
        resumer.join().unwrap();
        // SAFETY: the thread's handle.
        while unsafe { resume(thread) } > 1 {}
        let before = SPINS.load(SeqCst);
        let start = std::time::Instant::now();
        while SPINS.load(SeqCst) == before {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "the thread stayed suspended"
            );
            std::thread::yield_now();
        }
        STOP.store(true, SeqCst);
    }

    /// A copy of the helper with one thing in its headers changed.
    fn broken_helper(folder: &Path, name: &str, change: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut file = fs::read(folder.join("helper.dll")).unwrap();
        change(&mut file);
        fs::write(folder.join(name), file).unwrap();
        format!("S:\\{name}")
    }

    fn u32_at(file: &[u8], at: usize) -> usize {
        u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize
    }

    /// Where an RVA is in a PE file.
    fn file_offset(file: &[u8], rva: usize) -> usize {
        let pe = u32_at(file, 0x3c);
        let optional_size = u16::from_le_bytes([file[pe + 20], file[pe + 21]]) as usize;
        let count = u16::from_le_bytes([file[pe + 6], file[pe + 7]]) as usize;
        let sections = pe + 24 + optional_size;
        (0..count)
            .map(|index| sections + index * 40)
            .find_map(|at| {
                let (address, size) = (u32_at(file, at + 12), u32_at(file, at + 16));
                (address..address + size)
                    .contains(&rva)
                    .then(|| u32_at(file, at + 20) + rva - address)
            })
            .unwrap()
    }

    /// The file offset of the helper's first import descriptor.
    fn first_import(file: &[u8]) -> usize {
        let optional = u32_at(file, 0x3c) + 24;
        let imports = u32_at(file, optional + 112 + 8);
        assert_ne!(imports, 0, "the helper imports from kernel32");
        file_offset(file, imports)
    }

    fn broken_dlls_are_refused(folder: &Path) {
        let headers = |file: &[u8]| {
            let pe = u32_at(file, 0x3c);
            let optional = pe + 24;
            let optional_size = u16::from_le_bytes([file[pe + 20], file[pe + 21]]) as usize;
            let count = u16::from_le_bytes([file[pe + 6], file[pe + 7]]) as usize;
            (optional, optional + optional_size, count)
        };
        // A section that goes past the end of the image.
        let path = broken_helper(folder, "bad_section.dll", |file| {
            let (optional, sections, _) = headers(file);
            let image_size = u32_at(file, optional + 56) as u32;
            file[sections + 12..sections + 16].copy_from_slice(&image_size.to_le_bytes());
        });
        assert_eq!(loader::load_library(&path), None);
        // A relocation that points outside the image. The DLL asks for an
        // address that's taken, so the loader has to move it.
        let taken = loader::module_handle(Some("kernel32.dll")).unwrap();
        let path = broken_helper(folder, "bad_relocation.dll", |file| {
            let (optional, _, _) = headers(file);
            file[optional + 24..optional + 32].copy_from_slice(&(taken as u64).to_le_bytes());
            let relocations = u32_at(file, optional + 112 + 5 * 8);
            assert_ne!(relocations, 0);
            let offset = file_offset(file, relocations);
            file[offset..offset + 4].copy_from_slice(&0x7000_0000u32.to_le_bytes());
        });
        assert_eq!(loader::load_library(&path), None);
        // Imports whose DLL name, or whose table of addresses, is far
        // outside the image. The loader mustn't read or write there.
        let outside = 0xffff_0000u32.to_le_bytes();
        let path = broken_helper(folder, "bad_import_name.dll", |file| {
            let descriptor = first_import(file);
            file[descriptor + 12..descriptor + 16].copy_from_slice(&outside);
        });
        assert_eq!(loader::load_library(&path), None);
        let path = broken_helper(folder, "bad_import_slots.dll", |file| {
            let descriptor = first_import(file);
            assert_ne!(u32_at(file, descriptor), 0, "it has a lookup table");
            file[descriptor + 16..descriptor + 20].copy_from_slice(&outside);
        });
        assert_eq!(loader::load_library(&path), None);
        // A lookup table with no end, which runs off the image.
        let path = broken_helper(folder, "endless_imports.dll", |file| {
            let descriptor = first_import(file);
            let names = file_offset(file, u32_at(file, descriptor));
            let end = names + 8 * (0..).find(|&i| u32_at(file, names + i * 8) == 0).unwrap();
            let first = file[names..names + 8].to_vec();
            file[end..end + 8].copy_from_slice(&first);
            // Every entry after it, up to the end of the file, names the
            // first function again.
            let mut at = end;
            while at + 8 <= file.len() {
                file[at..at + 8].copy_from_slice(&first);
                at += 8;
            }
        });
        assert_eq!(loader::load_library(&path), None);
        // None of them stayed loaded.
        for name in [
            "bad_import_name.dll",
            "bad_import_slots.dll",
            "endless_imports.dll",
        ] {
            assert_eq!(loader::module_handle(Some(name)), None, "{name}");
        }
    }

    /// A path loads that file, even when a file with the same name from
    /// another folder is loaded.
    fn a_path_loads_that_file(folder: &Path) {
        fs::create_dir_all(folder.join("other")).unwrap();
        fs::copy(folder.join("helper.dll"), folder.join("other/helper2.dll")).unwrap();
        let path =
            |module: usize| loader::module_path(module).map(|p| fs::canonicalize(p).unwrap());
        let first = loader::load_library("S:\\sub\\helper2.dll").expect("sub\\helper2.dll loads");
        let second =
            loader::load_library("S:\\other\\helper2.dll").expect("other\\helper2.dll loads");
        assert_ne!(first, second);
        assert_eq!(
            path(second),
            Some(fs::canonicalize(folder.join("other/helper2.dll")).unwrap())
        );
        // The same file again, however it's spelled, is the same module.
        assert_eq!(
            loader::load_library("S:\\other\\..\\sub\\HELPER2.DLL"),
            Some(first)
        );
        // A name alone is the one loaded first.
        assert_eq!(loader::load_library("helper2"), Some(first));
        for module in [first, first, first, second] {
            assert!(loader::free_library(module));
        }
        assert_eq!(loader::module_handle(Some("helper2.dll")), None);
    }

    /// One thread loads and frees the helper over and over while another
    /// asks GetModuleHandleEx for it. Whenever that finds it, it has to stay
    /// loaded until that use is freed.
    fn module_handle_ex_never_finds_an_unloaded_module(kernel32: usize) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        type HandleEx = unsafe extern "win64" fn(u32, usize, *mut usize) -> i32;
        let module_handle_ex: HandleEx = kernel32_function(kernel32, "GetModuleHandleExW");
        let done = Arc::new(AtomicBool::new(false));
        let loads = {
            let done = done.clone();
            std::thread::spawn(move || {
                for round in 0..500 {
                    let helper = loader::load_library("S:\\helper.dll").expect("helper loads");
                    // Long enough, some of the time, for the other thread
                    // to find it, and to be in the middle when it's freed.
                    std::thread::sleep(std::time::Duration::from_micros(round % 40));
                    assert!(
                        loader::free_library(helper),
                        "the helper was freed too often"
                    );
                }
                done.store(true, SeqCst);
            })
        };
        let name: Vec<u16> = "helper.dll\0".encode_utf16().collect();
        let mut found_it = 0;
        while !done.load(SeqCst) {
            let mut found = 0;
            // SAFETY: GetModuleHandleExW with a name, counting a use.
            if unsafe { module_handle_ex(0, name.as_ptr() as usize, &mut found) } != 0 {
                found_it += 1;
                assert!(loader::module_path(found).is_some(), "it was unloaded");
                assert!(
                    loader::free_library(found),
                    "the helper was freed too often"
                );
            }
        }
        loads.join().unwrap();
        assert!(found_it > 0, "GetModuleHandleEx never found the helper");
        assert_eq!(loader::module_handle(Some("helper.dll")), None);
    }

    fn load_library_keeps_the_folder(folder: &Path, kernel32: usize) {
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::copy(folder.join("helper.dll"), folder.join("sub/helper2.dll")).unwrap();
        type Text = unsafe extern "win64" fn(*const u16) -> usize;
        let set_folder: Text = kernel32_function(kernel32, "SetCurrentDirectoryW");
        let load: Text = kernel32_function(kernel32, "LoadLibraryW");
        let free: unsafe extern "win64" fn(usize) -> i32 =
            kernel32_function(kernel32, "FreeLibrary");
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
        // SAFETY: null-terminated text.
        unsafe {
            assert_ne!(set_folder(wide("S:\\").as_ptr()), 0);
            let module = load(wide("sub\\helper2.dll").as_ptr());
            assert_ne!(module, 0);
            assert_eq!(
                loader::module_path(module).map(|path| fs::canonicalize(path).unwrap()),
                Some(fs::canonicalize(folder.join("sub/helper2.dll")).unwrap())
            );
            assert_ne!(free(module), 0);
        }
    }
}
