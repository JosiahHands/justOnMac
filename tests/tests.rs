//! These tests use temporary folders, never the real Steam or program folder.
//! They replace `open` and `pgrep` with scripts, so they can't open, close or
//! change any real apps.
//!
//! Tests that run the real program use the real tools, but it stops before
//! using them: the game isn't ready, or there's no one to approve the setup.

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs};

use just_on_mac::*;

const TOOL: &str = "bridgeplay-proton-winecx-11.17";
const FORCE_WINDOWS: &str = "@sSteamCmdForcePlatformType windows\n";

/// Records what it's asked to open. Closes the fake Steam, and acts like
/// Bridgeplay's setup commands. Their arguments are:
/// -W -n -g --stdout <5> --stderr <7> <app> --args <10>
const FAKE_OPEN: &str = r#"
cd "$(dirname "$0")"
echo "$*" >> opened
case "$*" in
*steam://exit) rm -f steam-is-open ;;
*--install-into-steam)
    if [ -e needs-permission ]; then
        rm needs-permission
        echo "Allow your terminal app in Settings > App Management." >> "$7"
    elif [ -e install-fails ]; then
        echo "The disk is full." >> "$7"
    else
        echo "Bridgeplay 0.7.71 (88) installed into Steam." >> "$5"
    fi ;;
*--setup-winecx)
    [ -e no-graphics ] || echo "Game Porting Toolkit linked from here." >> "$5"
    touch Steam.app/Contents/MacOS/notproton.dylib
    echo "WineCX is set up." >> "$5" ;;
esac
"#;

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
            bridgeplay_data: home.join("Library/Application Support/bridgeplay"),
            program_dir: home.join("program"),
            open: home.join("open"),
            pgrep: home.join("pgrep"),
        };
        fs::create_dir_all(&paths.steam_dir).unwrap();
        fs::create_dir_all(&paths.program_dir).unwrap();
        write_script(&paths.open, FAKE_OPEN);
        write_script(&paths.pgrep, r#"[ -e "$(dirname "$0")/steam-is-open" ]"#);
        Self { home, paths }
    }

    /// Everything the program has opened, one per line.
    fn opened(&self) -> String {
        fs::read_to_string(self.home.join("opened")).unwrap_or_default()
    }

    /// Turns on one of the situations that `FAKE_OPEN` and `pgrep` look for.
    fn turn_on(&self, name: &str) {
        write(&self.home.join(name), "");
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
        fs::create_dir_all(self.graphics()).unwrap();
        self.set_default_tool(TOOL);
    }

    fn graphics(&self) -> PathBuf {
        let data = &self.paths.bridgeplay_data;
        data.join("gptk/external/D3DMetal.framework")
    }

    fn dylib(&self) -> PathBuf {
        self.paths.steam_app.join("Contents/MacOS/notproton.dylib")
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

fn write_script(path: &Path, script: &str) {
    write(path, &format!("#!/bin/sh\n{script}\n"));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn confirm_is_not_needed() -> Result<()> {
    panic!("asked for approval")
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

#[test]
fn rejects_unsafe_names_from_steam() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    for (folder, build) in [
        ("../Other", "1"),
        ("/Other", "1"),
        ("a/b", "1"),
        ("..", "1"),
        ("Just Cause 3", "1/../2"),
    ] {
        let text = format!(
            r#""AppState" {{ "StateFlags" "4" "installdir" "{folder}" "buildid" "{build}" }}"#
        );
        write(&manifest(mac.steam()), &text);
        assert_error(find_game(mac.steam()), "appmanifest_225540.acf");
    }
}

#[test]
fn backs_up_the_game_once_and_replaces_partial_backups() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    let game = find_game(mac.steam()).unwrap();
    write(&mac.paths.backups().join("game-partial/old"), "");
    back_up_game(&game, &mac.paths).unwrap();

    let backup = mac.paths.backups().join("game-20206564");
    let exe = backup.join("Just Cause 3/JustCause3.exe");
    assert!(exe.is_file());
    assert!(backup.join("appmanifest_225540.acf").is_file());
    assert!(!backup.join("old").exists());
    assert!(!mac.paths.backups().join("game-partial").exists());

    // Later changes to the game don't affect the backup.
    write(&game.install_dir.join("JustCause3.exe"), "changed");
    back_up_game(&game, &mac.paths).unwrap();
    assert_eq!(fs::read_to_string(exe).unwrap(), "");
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

    mac.set_up_bridgeplay();
    fs::remove_dir(mac.graphics()).unwrap();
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

#[test]
fn rejects_graphics_without_a_valid_signature() {
    let signature =
        "c1KzWSGuEeCXxar08KbnjbxfFkDx9WlQQujQdOllMxXSDi23VqWdaFnmfA/O8AcQcAuU/KznKxK9pG0H94Z7DQ==";
    for text in [
        "".into(),
        "x".into(),
        signature.to_owned(),
        "not-base64! 4".into(),
        "AAAA 4".into(),
        format!("{signature} 5"),
        format!("{signature} 4"),
    ] {
        assert_error(check_download(b"fake", &text), "damaged");
    }
}

#[test]
fn keeps_bridgeplays_own_graphics_but_not_incomplete_ones() {
    let mac = FakeMac::new();
    fs::create_dir_all(mac.graphics()).unwrap();
    install_graphics(&mac.paths).unwrap();
    assert!(!mac.paths.program_dir.join("libs").exists());

    fs::remove_dir(mac.graphics()).unwrap();
    assert_error(install_graphics(&mac.paths), "incomplete");
}

#[test]
fn refuses_unsigned_graphics() {
    let mac = FakeMac::new();
    let graphics = mac.paths.program_dir.join("libs/gptk");
    write(&graphics.join("License.rtf"), "");
    write(&graphics.join("external/D3DMetal.framework/D3DMetal"), "");
    assert_error(install_graphics(&mac.paths), "security check");
    assert!(!mac.paths.bridgeplay_data.exists());
}

/// Downloads the real graphics to a temporary folder. Never uses them.
#[test]
#[ignore = "downloads 47 MB; run with: tools/check.sh --ignored"]
fn downloads_checks_and_links_the_real_graphics() {
    let mac = FakeMac::new();
    let graphics = mac.paths.program_dir.join("libs/gptk");
    let link = mac.paths.bridgeplay_data.join("gptk");
    install_graphics(&mac.paths).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), graphics);
    assert!(mac.graphics().is_dir());

    // A link to the project's old location is fixed without downloading again.
    fs::remove_file(&link).unwrap();
    symlink(mac.home.join("old location"), &link).unwrap();
    install_graphics(&mac.paths).unwrap();
    assert!(mac.graphics().is_dir());

    // Any change to Apple's files must fail the check.
    write(&mac.graphics().join("Versions/A/Resources/LICENSE"), "");
    assert_error(install_graphics(&mac.paths), "security check");
}

#[test]
fn sets_up_bridgeplay_after_waiting_for_permission() {
    let mac = FakeMac::new();
    mac.set_up_bridgeplay();
    fs::remove_file(mac.dylib()).unwrap();
    mac.turn_on("needs-permission");

    set_up_bridgeplay(&mac.paths).unwrap();

    let opened = mac.opened();
    let opened: Vec<_> = opened.lines().collect();
    assert_eq!(opened.len(), 4, "{opened:?}");
    assert!(opened[0].ends_with("Bridgeplay.app --args --install-into-steam"));
    assert!(opened[1].ends_with("?Privacy_AppBundles"));
    assert!(opened[2].ends_with("--install-into-steam"));
    assert!(opened[3].ends_with("--setup-winecx"));
}

#[test]
fn reports_bridgeplay_errors_and_stops() {
    let mac = FakeMac::new();
    mac.turn_on("install-fails");
    assert_error(set_up_bridgeplay(&mac.paths), "The disk is full.");
    assert!(!mac.opened().contains("--setup-winecx"));
}

#[test]
fn checks_that_bridgeplay_really_finished() {
    // It says it worked, but the rest of its setup is missing.
    let mac = FakeMac::new();
    fs::create_dir_all(mac.dylib().parent().unwrap()).unwrap();
    assert_error(set_up_bridgeplay(&mac.paths), "still missing");

    // Everything is there, but it isn't using Apple's graphics.
    let mac = FakeMac::new();
    mac.set_up_bridgeplay();
    mac.turn_on("no-graphics");
    assert_error(set_up_bridgeplay(&mac.paths), "still missing");
}

// ---- Steam's settings and the shortcut ----

#[test]
fn closes_steam_only_if_it_is_open() {
    let mac = FakeMac::new();
    quit_steam(&mac.paths).unwrap();
    assert_eq!(mac.opened(), "");

    mac.turn_on("steam-is-open");
    quit_steam(&mac.paths).unwrap();
    assert_eq!(mac.opened(), "-g steam://exit\n");

    write_script(&mac.paths.pgrep, "exit 2");
    assert_error(quit_steam(&mac.paths), "Could not check");
}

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
fn starts_the_game_in_the_steam_bridgeplay_changed() {
    let mac = FakeMac::new();
    start_game(&mac.paths).unwrap();
    let steam = mac.paths.steam_app.display();
    assert_eq!(mac.opened(), format!("-a {steam} steam://run/225540\n"));

    write_script(&mac.paths.open, "echo 'No Steam' >&2; exit 1");
    assert_error(start_game(&mac.paths), "No Steam");
}

#[test]
fn does_nothing_when_everything_is_set_up() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    mac.turn_on("steam-is-open");

    set_up(&mac.paths, confirm_is_not_needed).unwrap();
    assert_eq!(mac.opened(), "");
    let saved = fs::read_dir(&mac.paths.program_dir).unwrap().count();
    assert_eq!(saved, 0);
}

#[test]
fn changes_nothing_without_approval() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    fs::create_dir_all(&mac.paths.steam_app).unwrap();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    mac.turn_on("steam-is-open");

    assert_error(set_up(&mac.paths, || Err("No".into())), "No");
    assert_eq!(mac.opened(), "");
    assert!(mac.dev_cfg().exists());
    let saved = fs::read_dir(&mac.paths.program_dir).unwrap().count();
    assert_eq!(saved, 0);
}

#[test]
fn closes_steam_and_backs_up_the_game_before_changing_the_setting() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    mac.turn_on("steam-is-open");

    set_up(&mac.paths, || Ok(())).unwrap();
    assert_eq!(mac.opened(), "-g steam://exit\n");
    assert!(mac.paths.backups().join("game-20206564").is_dir());
    assert!(!mac.dev_cfg().exists());

    set_up(&mac.paths, confirm_is_not_needed).unwrap();
}

#[test]
fn only_one_setup_can_run_at_a_time() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    write(&mac.dev_cfg(), FORCE_WINDOWS);

    let other = lock(&mac.paths).unwrap();
    assert_error(set_up(&mac.paths, || Ok(())), "already running");
    assert!(mac.dev_cfg().exists());
    drop(other);
    set_up(&mac.paths, || Ok(())).unwrap();
}

#[test]
fn refuses_to_open_a_fake_bridgeplay_or_change_steam() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    fs::create_dir_all(&mac.paths.steam_app).unwrap();
    let fake = mac.paths.bridgeplay_app();
    write(&fake.join("Contents/MacOS/Bridgeplay"), "");
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    mac.turn_on("steam-is-open");

    assert_error(set_up(&mac.paths, || Ok(())), "security check");
    assert_eq!(mac.opened(), "");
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
    assert!(mac.dev_cfg().exists());
    let saved = fs::read_dir(&mac.paths.program_dir).unwrap().count();
    assert_eq!(saved, 0);
}

#[test]
fn program_changes_nothing_if_no_one_can_approve_it() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    write(&mac.dev_cfg(), FORCE_WINDOWS);

    let output = mac.run_program();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("needs your approval"), "{stderr}");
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
