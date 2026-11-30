//! These tests use temporary folders, never the real Steam or program folder.
//!
//! Don't call `set_up` or run the program with a ready game unless the test
//! has also set up a fake Bridgeplay. Otherwise it would download and open the
//! real one.

use std::path::{Path, PathBuf};
use std::process::{self, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs};

use just_on_mac::*;

const TOOL: &str = "bridgeplay-proton-winecx-11.17";
const FORCE_WINDOWS: &str = "@sSteamCmdForcePlatformType windows\n";

/// A temporary home folder that also holds a fake project. Deleted when dropped.
struct FakeMac {
    home: PathBuf,
    paths: Paths,
}

impl FakeMac {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let home = env::temp_dir().join(format!("just-on-mac-test-{}-{id}", process::id()));
        let paths = Paths {
            steam_dir: home.join("Library/Application Support/Steam"),
            steam_app: home.join("Steam.app"),
            shortcut: home.join("Applications/Just Cause 3.app"),
            program_dir: home.join("program"),
        };
        fs::create_dir_all(&paths.steam_dir).unwrap();
        fs::create_dir_all(&paths.program_dir).unwrap();
        Self { home, paths }
    }

    fn steam(&self) -> &Path {
        &self.paths.steam_dir
    }

    fn dev_cfg(&self) -> PathBuf {
        let client = "Steam.AppBundle/Steam/Contents/MacOS";
        self.steam().join(client).join("steam_dev.cfg")
    }

    fn list_libraries(&self, libraries: &[&Path]) {
        let folders: String = libraries
            .iter()
            .map(|path| format!("\"0\" {{ \"path\" \"{}\" }}\n", path.display()))
            .collect();
        write(
            &self.steam().join("steamapps/libraryfolders.vdf"),
            &format!("\"libraryfolders\" {{ {folders} }}"),
        );
    }

    fn set_up_bridgeplay(&self) {
        let contents = self.paths.steam_app.join("Contents");
        write(&contents.join("MacOS/notproton.dylib"), "");
        write(
            &contents.join("Info.plist"),
            "<string>/Applications/Steam.app/Contents/MacOS/notproton.dylib</string>",
        );
        fs::create_dir_all(self.steam().join("compatibilitytools.d").join(TOOL)).unwrap();
        self.set_default_tool(TOOL);
    }

    fn set_default_tool(&self, tool: &str) {
        write(
            &self.steam().join("config/config.vdf"),
            &format!(
                r#""InstallConfigStore" {{ "Software" {{ "Valve" {{ "Steam" {{
                "CompatToolMapping" {{ "0" {{ "name" "{tool}" "priority" "75" }} }} }} }} }} }}"#
            ),
        );
    }

    /// Runs a copy of the program from this fake project's run folder.
    fn run_program(&self) -> Output {
        let program = self.home.join("run/justOnMac");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_just-on-mac"), &program).unwrap();
        Command::new(program)
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for FakeMac {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn manifest(library: &Path) -> PathBuf {
    library.join("steamapps/appmanifest_225540.acf")
}

fn game_dir(library: &Path) -> PathBuf {
    library.join("steamapps/common/Just Cause 3")
}

fn write_manifest(library: &Path, flags: u32, build_id: &str) {
    write(
        &manifest(library),
        &format!(
            r#""AppState" {{ "appid" "225540" "StateFlags" "{flags}"
            "installdir" "Just Cause 3" "buildid" "{build_id}" }}"#
        ),
    );
}

fn install_game(library: &Path) {
    write_manifest(library, 4, "20206564");
    write(&game_dir(library).join("JustCause3.exe"), "");
}

#[track_caller]
fn assert_error<T: std::fmt::Debug>(result: Result<T>, expected: &str) {
    let error = result.unwrap_err();
    assert!(error.contains(expected), "{error}");
}

// ---- Finding the game ----

#[test]
fn finds_the_game_and_its_version() {
    let mac = FakeMac::new();
    install_game(mac.steam());

    let game = find_game(mac.steam()).unwrap();
    assert_eq!(game.install_dir, game_dir(mac.steam()));
    assert_eq!(game.build_id, "20206564");
}

#[test]
fn finds_a_ready_copy_despite_problems_in_other_libraries() {
    let mac = FakeMac::new();
    let other = mac.home.join("Other Drive");
    let unplugged = mac.home.join("Unplugged Drive");
    mac.list_libraries(&[mac.steam(), &unplugged, &other]);
    write_manifest(mac.steam(), 1042, "0");
    install_game(&other);

    let game = find_game(mac.steam()).unwrap();
    assert_eq!(game.install_dir, game_dir(&other));
}

#[test]
fn accepts_only_finished_installs() {
    let mac = FakeMac::new();
    install_game(mac.steam());

    // Installed, alone or with an optional update or the game running.
    for flags in [4, 4 | 16, 4 | 64] {
        write_manifest(mac.steam(), flags, "20206564");
        assert!(find_game(mac.steam()).is_ok(), "flags {flags}");
    }

    // 1042 is what Steam saved during a real first download. The rest are not
    // installed, need an update, have a problem, or include an unknown flag.
    for flags in [
        0,
        2,
        16,
        1042,
        4 | 2,
        4 | 32,
        4 | 128,
        4 | 1024,
        4 | 1 << 30,
    ] {
        write_manifest(mac.steam(), flags, "20206564");
        assert_error(find_game(mac.steam()), "is not ready");
    }

    write_manifest(mac.steam(), 4, "0");
    assert_error(find_game(mac.steam()), "is not ready");
}

#[test]
fn explains_what_is_missing() {
    let mac = FakeMac::new();
    assert_error(find_game(&mac.home.join("None")), "Steam's folder");
    assert_error(find_game(mac.steam()), "was not found in Steam");

    write_manifest(mac.steam(), 4, "20206564");
    assert_error(find_game(mac.steam()), "JustCause3.exe is missing");
}

#[test]
fn says_which_steam_file_is_damaged() {
    let mac = FakeMac::new();
    for text in [
        "",
        r#""AppState" {"#,
        r#""AppState" { }"#,
        r#""AppState" { "StateFlags" "abc" "buildid" "1" }"#,
    ] {
        write(&manifest(mac.steam()), text);
        assert_error(find_game(mac.steam()), "appmanifest_225540.acf");
    }
}

#[test]
fn reads_steam_files() {
    let file = parse_vdf(r#""Root" { "Path" "/My \"Games\" {1}\\é" "Empty" { } }"#).unwrap();
    let root = file.get("root").unwrap();
    assert_eq!(root.text("path"), Some(r#"/My "Games" {1}\é"#));
    assert_eq!(root.text("empty"), None);
    assert_eq!(root.text("missing"), None);

    for text in [
        r#""a" {"#,
        r#""a" { "b" }"#,
        r#""a""#,
        r#""a" "b"#,
        r#""a" "b\"#,
        "}",
        "abc",
    ] {
        assert!(parse_vdf(text).is_err(), "{text:?}");
    }
}

// ---- Bridgeplay ----

#[test]
fn bridgeplay_needs_every_part_to_be_set_up() {
    let mac = FakeMac::new();
    assert!(!bridgeplay_is_set_up(&mac.paths));
    mac.set_up_bridgeplay();
    assert!(bridgeplay_is_set_up(&mac.paths));

    // A Steam update can put back Valve's Info.plist.
    let contents = mac.paths.steam_app.join("Contents");
    write(&contents.join("Info.plist"), "<dict></dict>");
    assert!(!bridgeplay_is_set_up(&mac.paths));

    mac.set_up_bridgeplay();
    fs::remove_file(contents.join("MacOS/notproton.dylib")).unwrap();
    assert!(!bridgeplay_is_set_up(&mac.paths));

    mac.set_up_bridgeplay();
    fs::remove_dir(mac.steam().join("compatibilitytools.d").join(TOOL)).unwrap();
    assert!(!bridgeplay_is_set_up(&mac.paths));

    // Another default tool, or a file that is still being written.
    mac.set_up_bridgeplay();
    mac.set_default_tool("another-tool");
    assert!(!bridgeplay_is_set_up(&mac.paths));
    write(
        &mac.steam().join("config/config.vdf"),
        "\"InstallConfigStore\" {",
    );
    assert!(!bridgeplay_is_set_up(&mac.paths));
}

#[test]
fn refuses_apps_not_signed_by_bridgeplay() {
    let mac = FakeMac::new();
    let fake = mac.paths.bridgeplay_app();
    write(&fake.join("Contents/MacOS/Bridgeplay"), "");
    assert_error(check_signature(&fake), "security check");

    // Validly signed, but by Apple.
    let calculator = Path::new("/System/Applications/Calculator.app");
    assert!(calculator.exists());
    assert_error(check_signature(calculator), "security check");
}

/// Downloads the real Bridgeplay to a temporary folder. Never opens it.
#[test]
#[ignore = "downloads 31 MB; run with: tools/check.sh --ignored"]
fn downloads_and_checks_the_real_bridgeplay() {
    let mac = FakeMac::new();
    let app = mac.paths.bridgeplay_app();
    install_bridgeplay(&app).unwrap();
    check_signature(&app).unwrap();

    // Only the app is left behind, and everything stayed in program/libs.
    let libs = fs::read_dir(mac.paths.program_dir.join("libs")).unwrap();
    let names: Vec<_> = libs.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, ["Bridgeplay.app"]);

    // Any change to the app must fail the check.
    write(&app.join("Contents/Resources/extra"), "");
    assert_error(check_signature(&app), "security check");
}

// ---- Steam's settings and the shortcut ----

#[test]
fn removes_only_the_windows_setting_and_keeps_the_first_backup() {
    let mac = FakeMac::new();
    let backup = mac.paths.program_dir.join("backups/steam_dev.cfg");
    assert_eq!(stop_forcing_windows(&mac.paths), Ok(false));

    let original = format!("@first 1\n{FORCE_WINDOWS}@last 2");
    write(&mac.dev_cfg(), &original);
    assert_eq!(stop_forcing_windows(&mac.paths), Ok(true));
    let changed = fs::read_to_string(mac.dev_cfg()).unwrap();
    assert_eq!(changed, "@first 1\n@last 2");
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    assert_eq!(stop_forcing_windows(&mac.paths), Ok(false));

    // With nothing else in it, the file is removed.
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    assert_eq!(stop_forcing_windows(&mac.paths), Ok(true));
    assert!(!mac.dev_cfg().exists());
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);
}

#[test]
fn leaves_the_windows_setting_alone_if_it_cannot_be_backed_up() {
    let mac = FakeMac::new();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    write(&mac.paths.backups(), "a file where the folder should go");

    assert_error(stop_forcing_windows(&mac.paths), "Could not save");
    assert_eq!(fs::read_to_string(mac.dev_cfg()).unwrap(), FORCE_WINDOWS);
}

#[test]
fn recognises_the_steam_shortcut() {
    let mac = FakeMac::new();
    let shortcut = &mac.paths.shortcut;
    let script = shortcut.join("Contents/MacOS/run.sh");
    assert!(!shortcut_opens_game(shortcut));

    write(&script, "#!/bin/bash\n\nopen steam://run/225540\n");
    assert!(shortcut_opens_game(shortcut));

    write(&script, "#!/bin/bash\n\nopen steam://run/2255401\n");
    assert!(!shortcut_opens_game(shortcut));
}

// ---- Whole setup ----

#[test]
fn finishes_when_bridgeplay_is_set_up_and_can_run_again() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    write(&mac.dev_cfg(), FORCE_WINDOWS);

    assert_eq!(set_up(&mac.paths), Ok(()));
    assert!(!mac.dev_cfg().exists());
    assert_eq!(set_up(&mac.paths), Ok(()));
}

#[test]
fn refuses_to_open_a_fake_bridgeplay_or_change_steam_settings() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    fs::create_dir_all(&mac.paths.steam_app).unwrap();
    let fake = mac.paths.bridgeplay_app();
    write(&fake.join("Contents/MacOS/Bridgeplay"), "");
    write(&mac.dev_cfg(), FORCE_WINDOWS);

    assert_error(set_up(&mac.paths), "security check");
    assert!(mac.dev_cfg().exists());
}

#[test]
fn program_changes_nothing_if_the_game_is_not_ready() {
    let mac = FakeMac::new();
    write_manifest(mac.steam(), 1042, "0");
    write(&mac.dev_cfg(), FORCE_WINDOWS);

    let output = mac.run_program();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("is not ready"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("[2/3]"));
    assert!(mac.dev_cfg().exists());
    let saved = fs::read_dir(&mac.paths.program_dir).unwrap().count();
    assert_eq!(saved, 0);
}

#[test]
fn program_must_be_next_to_the_program_folder() {
    let mac = FakeMac::new();
    fs::remove_dir(&mac.paths.program_dir).unwrap();

    let output = mac.run_program();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("program folder was not found"), "{stderr}");
}
