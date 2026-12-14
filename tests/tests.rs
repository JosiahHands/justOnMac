//! These tests use temporary folders, never the real Steam or program folder.
//! They replace the ways setup opens and finds other apps with scripts, so
//! they can't open or close any real apps. They never run the real program.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::{env, fs, thread};

use just_on_mac::launcher::tool_folder;
use just_on_mac::*;

const FORCE_WINDOWS: &str = "@sSteamCmdForcePlatformType windows\n";

/// Records what it's asked to open, with arguments like the `open` command's,
/// and closes the fake Steam.
const FAKE_OPEN: &str = r#"
cd "$(dirname "$0")"
echo "$*" >> opened
case "$*" in
*steam://exit) rm -f steam-is-open ;;
esac
"#;

/// An account's settings, shaped like Steam's, with another game's options.
const LOCAL_CONFIG: &str = "\"UserLocalConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\
\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"apps\"\n\t\t\t\t{\n\t\t\t\t\t\"10\"\n\t\t\t\t\t{\n\
\t\t\t\t\t\t\"LaunchOptions\"\t\t\"-novid\"\n\t\t\t\t\t}\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n\
\t\"friends\"\n\t{\n\t\t\"PersonaName\"\t\t\"private\"\n\t}\n}\n";

/// Runs the scripts in `home` instead of using macOS, with the arguments that
/// the `open` and `pgrep` commands would take.
fn fake_system(home: &Path) -> System {
    let (open, pgrep) = (home.join("open"), home.join("pgrep"));
    System {
        open_url: Box::new(move |url, app, in_background| {
            let mut command = Command::new(&open);
            if in_background {
                command.arg("-g");
            }
            if let Some(app) = app {
                command.arg("-a").arg(app);
            }
            let output = command.arg(url).output().unwrap();
            match output.status.success() {
                true => Ok(()),
                false => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
            }
        }),
        is_running: Box::new(move |user, name| {
            let status = Command::new(&pgrep)
                .args(["-x", "-U", &user.to_string(), name])
                .status()
                .unwrap();
            match status.code() {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err("pgrep failed".into()),
            }
        }),
    }
}

/// A temporary home folder that also holds a fake project, with Steam
/// installed and signed in. Deleted when dropped.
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
            apple_silicon: true,
            macos: "26.0".into(),
            steam_dir: home.join("Library/Application Support/Steam"),
            steam_app: home.join("Steam.app"),
            shortcut: home.join("Applications/Just Cause 3.app"),
            program_dir: home.join("program"),
            system: fake_system(&home),
            rosetta: home.join("rosetta"),
            window: None,
        };
        fs::create_dir_all(&paths.steam_app).unwrap();
        fs::create_dir_all(&paths.program_dir).unwrap();
        write(&paths.rosetta, "");
        write_script(&home.join("open"), FAKE_OPEN);
        write_script(
            &home.join("pgrep"),
            r#"[ -e "$(dirname "$0")/steam-is-open" ]"#,
        );
        let mac = Self { home, paths };
        write(&mac.local_config("1234"), LOCAL_CONFIG);
        mac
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

    fn local_config(&self, account: &str) -> PathBuf {
        let config = format!("userdata/{account}/config/localconfig.vdf");
        self.steam().join(config)
    }

    /// This game's launch options in an account's settings.
    fn launch_options(&self, account: &str) -> Option<String> {
        let text = fs::read_to_string(self.local_config(account)).unwrap();
        let mut value = Some(parse_vdf(&text).unwrap());
        let keys = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"];
        for key in keys {
            value = value.and_then(|block| match block {
                Vdf::Block(entries) => entries
                    .into_iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(key))
                    .map(|(_, value)| value),
                Vdf::Text(_) => None,
            });
        }
        value?
            .get("225540")?
            .text("LaunchOptions")
            .map(str::to_owned)
    }

    /// The launch option that starts the game with the launcher.
    fn our_option(&self) -> String {
        format!("\"{}\" %command%", self.paths.launcher().display())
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

    /// Everything saved in the program folder, except the lock file.
    fn saved(&self) -> Vec<String> {
        let files = fs::read_dir(&self.paths.program_dir).unwrap();
        files
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".lock")
            .collect()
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

fn approval_is_not_needed(_: &str) -> Result<()> {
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

/// Sets everything up, as setup would.
fn set_up(mac: &FakeMac) {
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    set_up_launcher(&mac.paths).unwrap();
}

#[track_caller]
fn assert_error<T: std::fmt::Debug>(result: Result<T>, expected: &str) {
    let error = result.unwrap_err();
    assert!(error.contains(expected), "{error}");
}

// ---- Checking the Mac ----

#[test]
fn supports_only_apple_silicon_with_macos_26_or_later() {
    let mut mac = FakeMac::new();
    for (apple_silicon, macos, expected) in [
        (true, "26", None),
        (true, "26.6.2", None),
        (true, "27.1", None),
        (true, "100.0", None),
        (true, "25.9", Some("This Mac has macOS 25.9.")),
        (true, "15.7.1", Some("This Mac has macOS 15.7.1.")),
        (true, "12.0", Some("This Mac has macOS 12.0.")),
        (false, "15.7.1", Some("This Mac has an Intel processor.")),
        (false, "26.6.2", Some("This Mac has an Intel processor.")),
        (true, "", Some("Could not understand the macOS version")),
        (true, "new", Some("Could not understand the macOS version")),
    ] {
        mac.paths.apple_silicon = apple_silicon;
        mac.paths.macos = macos.into();
        match expected {
            None => check_mac(&mac.paths).unwrap(),
            Some(expected) => assert_error(check_mac(&mac.paths), expected),
        }
    }
    // The release workflow looks for this on one line.
    mac.paths.macos = "15.7.1".into();
    let error = check_mac(&mac.paths).unwrap_err();
    assert!(error.lines().any(|line| line.contains("needs macOS 26 or")));
}

#[test]
fn changes_nothing_on_an_unsupported_mac() {
    for (apple_silicon, macos) in [(false, "26.6.2"), (true, "15.7.1")] {
        let mut mac = FakeMac::new();
        install_game(mac.steam());
        mac.turn_on("steam-is-open");
        fs::remove_dir(&mac.paths.program_dir).unwrap();
        mac.paths.apple_silicon = apple_silicon;
        mac.paths.macos = macos.into();

        let result = install(&mac.paths, approval_is_not_needed);
        assert_error(result, "Nothing was changed.");
        assert_eq!(mac.opened(), "");
        assert!(!mac.dev_cfg().exists());
        assert_eq!(mac.launch_options("1234"), None);
        // It doesn't even create its own folder.
        assert!(!mac.paths.program_dir.exists());
    }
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

// ---- Steam's Windows setting ----

#[test]
fn adds_the_windows_setting_and_keeps_the_rest() {
    let mac = FakeMac::new();
    let backup = windows_backup(&mac.paths);

    // Without a file, the backup is empty, so it still shows that setup
    // added the setting.
    force_windows(&mac.paths).unwrap();
    assert_eq!(fs::read_to_string(mac.dev_cfg()).unwrap(), FORCE_WINDOWS);
    assert_eq!(fs::read_to_string(&backup).unwrap(), "");
    // Adding it again changes nothing.
    force_windows(&mac.paths).unwrap();
    assert_eq!(fs::read_to_string(mac.dev_cfg()).unwrap(), FORCE_WINDOWS);
    assert_eq!(fs::read_to_string(&backup).unwrap(), "");

    let original = "@first 1\n@last 2";
    write(&mac.dev_cfg(), original);
    force_windows(&mac.paths).unwrap();
    let changed = fs::read_to_string(mac.dev_cfg()).unwrap();
    assert_eq!(changed, format!("{original}\n{FORCE_WINDOWS}"));
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);

    // If the setting is removed and added again, the backup is the file from
    // just before. No temporary files are left behind.
    write(&mac.dev_cfg(), "@other 3\n");
    force_windows(&mac.paths).unwrap();
    assert_eq!(fs::read_to_string(&backup).unwrap(), "@other 3\n");
    let saved = fs::read_dir(mac.paths.backups()).unwrap().count();
    let steam = fs::read_dir(mac.dev_cfg().parent().unwrap());
    assert_eq!((saved, steam.unwrap().count()), (1, 1));
}

#[test]
fn backs_up_the_windows_setting_only_when_it_adds_it() {
    // Versions before v0.5.0 removed the setting, and backed up the file
    // with it. That backup isn't the file from before this setup.
    let mac = FakeMac::new();
    let older = mac.paths.backups().join("steam_dev.cfg");
    write(&older, &format!("@first 1\n{FORCE_WINDOWS}"));
    write(&mac.dev_cfg(), "@first 1\n");
    force_windows(&mac.paths).unwrap();
    assert_eq!(
        fs::read_to_string(windows_backup(&mac.paths)).unwrap(),
        "@first 1\n"
    );
    assert_eq!(
        fs::read_to_string(&older).unwrap(),
        format!("@first 1\n{FORCE_WINDOWS}")
    );

    // If the user already had the setting, there's no backup, so the README
    // doesn't say to remove it.
    let mac = FakeMac::new();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    install_game(mac.steam());
    install(&mac.paths, |_| Ok(())).unwrap();
    assert!(!windows_backup(&mac.paths).exists());
}

#[test]
fn leaves_steam_alone_if_it_is_open_or_the_setting_cannot_be_backed_up() {
    let mac = FakeMac::new();
    write(&mac.dev_cfg(), "@first 1\n");
    write(&mac.paths.backups(), "a file where the folder should go");
    assert_error(force_windows(&mac.paths), "Could not save");
    assert_eq!(fs::read_to_string(mac.dev_cfg()).unwrap(), "@first 1\n");

    fs::remove_file(mac.paths.backups()).unwrap();
    mac.turn_on("steam-is-open");
    assert_error(force_windows(&mac.paths), "Steam was opened");
    assert_eq!(fs::read_to_string(mac.dev_cfg()).unwrap(), "@first 1\n");
}

// ---- The launcher ----

#[test]
fn starts_the_game_with_the_launcher_and_keeps_the_users_options() {
    let run = Path::new("/Users/me/Library/Application Support/Steam/run");
    let ours = "\"/Users/me/Library/Application Support/Steam/run\"";
    for (old, new) in [
        ("", format!("{ours} %command%")),
        ("   ", format!("{ours} %command%")),
        ("-windowed", format!("{ours} %command% -windowed")),
        ("A=1 %command% -x", format!("A=1 {ours} %command% -x")),
        (
            "/usr/bin/env ROSETTA_ADVERTISE_AVX=0 %command%",
            format!("/usr/bin/env ROSETTA_ADVERTISE_AVX=0 {ours} %command%"),
        ),
        // The option that chose our Windows code while Bridgeplay was the
        // default isn't needed any more.
        (
            "JUSTONMAC_WITHOUT_WINE=1 %command%",
            format!("{ours} %command%"),
        ),
        (
            "A=1 JUSTONMAC_WITHOUT_WINE=1  %command%",
            format!("A=1 {ours} %command%"),
        ),
        (
            "XJUSTONMAC_WITHOUT_WINE=1 %command%",
            format!("XJUSTONMAC_WITHOUT_WINE=1 {ours} %command%"),
        ),
    ] {
        assert_eq!(launch_option(old, run), new, "{old:?}");
        // Already set, so it's the same.
        assert_eq!(launch_option(&new, run), new);
        // The README's undo removes only our path, which leaves the user's
        // options and the game.
        let undone = new.replacen(&format!("{ours} "), "", 1);
        assert!(undone.contains("%command%"), "{undone:?}");
        assert!(!undone.contains("run"), "{undone:?}");
        assert_eq!(launch_option(&undone, run), new);
    }
    // Without `%command%` just after it, Steam wouldn't start the game with
    // it, so it's moved there.
    for (broken, fixed) in [
        (ours.to_owned(), format!("{ours} %command%")),
        (format!("{ours} -x"), format!("{ours} %command% -x")),
        (format!("A=1 {ours}"), format!("{ours} %command% A=1")),
        (
            format!("%command% {ours} -x"),
            format!("{ours} %command% -x"),
        ),
        (
            format!("A=1 {ours} B=2 %command%"),
            format!("A=1 B=2 {ours} %command%"),
        ),
    ] {
        assert_eq!(launch_option(&broken, run), fixed, "{broken:?}");
    }
    // The shell sees only the path.
    let odd = Path::new("/a \"b\" $c `d` \\e/run");
    assert_eq!(
        launch_option("", odd),
        r#""/a \"b\" \$c \`d\` \\e/run" %command%"#
    );
}

#[test]
fn changes_only_the_games_launch_options() {
    let run = Path::new("/steam/run");
    let ours = "\"/steam/run\" %command%";
    let check = |before: &str| {
        let after = with_launch_option(before, run).unwrap().unwrap();
        let value = |text: &str| {
            let vdf = parse_vdf(text).unwrap();
            let mut found = Some(&vdf);
            for key in [
                "UserLocalConfigStore",
                "Software",
                "Valve",
                "Steam",
                "apps",
                "225540",
            ] {
                found = found.and_then(|block| block.get(key));
            }
            found
                .and_then(|game| game.text("LaunchOptions"))
                .map(str::to_owned)
        };
        assert_eq!(value(&after).as_deref(), Some(ours), "{after}");
        assert_eq!(with_launch_option(&after, run), Ok(None));
        after
    };

    // No entry for the game yet: one is added, and every other byte is the
    // same.
    let after = check(LOCAL_CONFIG);
    let entry = "\n\t\t\t\t\t\"225540\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"LaunchOptions\"\t\t\
                 \"\\\"/steam/run\\\" %command%\"\n\t\t\t\t\t}";
    let at = LOCAL_CONFIG.find("\"apps\"\n\t\t\t\t{").unwrap() + "\"apps\"\n\t\t\t\t{".len();
    assert_eq!(
        after,
        format!("{}{entry}{}", &LOCAL_CONFIG[..at], &LOCAL_CONFIG[at..])
    );

    // An entry without launch options, then with the user's own. Steam's
    // keys don't always have the same case.
    let game = LOCAL_CONFIG.replace("\"10\"", "\"225540\"");
    let empty = game.replace(
        "\t\t\t\t\t\t\"LaunchOptions\"\t\t\"-novid\"\n",
        "\"Playtime\" \"5\"\n",
    );
    assert!(check(&empty).contains("\"Playtime\" \"5\""));
    let after = check(
        &game
            .replace("-novid", "%command%")
            .replace("\"apps\"", "\"Apps\""),
    );
    assert!(after.contains("\"Apps\""));
    assert_eq!(
        after,
        game.replace("-novid", "\\\"/steam/run\\\" %command%")
            .replace("\"apps\"", "\"Apps\"")
    );

    // Missing blocks are added where they belong.
    let no_apps =
        "\"UserLocalConfigStore\" { \"Software\" { \"Valve\" { \"Steam\" { \"x\" \"1\" } } } }";
    check(no_apps);

    for (config, problem) in [
        ("\"UserLocalConfigStore\" {", "the file ends too early"),
        ("\"Other\" { }", "\"UserLocalConfigStore\" is missing"),
        (
            "\"UserLocalConfigStore\" { \"Software\" \"text\" }",
            "\"Software\" is not where Steam keeps it",
        ),
    ] {
        assert_error(with_launch_option(config, run), problem);
    }
}

#[test]
fn sets_up_the_launcher_for_every_account_and_replaces_old_versions() {
    let mac = FakeMac::new();
    write(&mac.local_config("5678"), LOCAL_CONFIG);
    // Not an account.
    write(&mac.local_config("anonymous"), "not a config");
    let config = mac.local_config("1234");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!launcher_is_set_up(&mac.paths));

    mac.turn_on("steam-is-open");
    assert_error(set_up_launcher(&mac.paths), "Steam was opened");
    assert_eq!(mac.launch_options("1234"), None);
    fs::remove_file(mac.home.join("steam-is-open")).unwrap();

    // Files from when the launcher started the game with Bridgeplay.
    let folder = mac.paths.launcher().parent().unwrap().to_path_buf();
    write(&folder.join("launch"), "private");
    write(&folder.join("recorder/bridgeplay-proton-x/run"), "");
    set_up_launcher(&mac.paths).unwrap();
    assert!(launcher_is_set_up(&mac.paths));
    for account in ["1234", "5678"] {
        assert_eq!(mac.launch_options(account), Some(mac.our_option()));
    }
    assert!(!folder.join("launch").exists() && !folder.join("recorder").exists());
    assert!(mac.paths.launcher().is_file());
    // The settings must stay private, and there must be no copies.
    let mode = fs::metadata(&config).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let next_to_it = fs::read_dir(config.parent().unwrap()).unwrap().count();
    assert_eq!(next_to_it, 1);

    // After an update, it's replaced. The launch options aren't changed again.
    write(&folder.join("version"), "0.0.1");
    assert!(!launcher_is_set_up(&mac.paths));
    let before = fs::read_to_string(&config).unwrap();
    set_up_launcher(&mac.paths).unwrap();
    assert!(launcher_is_set_up(&mac.paths));
    assert_eq!(fs::read_to_string(&config).unwrap(), before);

    // If the user removes the launch option, it's needed again.
    write(&config, LOCAL_CONFIG);
    assert!(!launcher_is_set_up(&mac.paths));

    // Also if `%command%` is removed from it, so the game wouldn't start.
    set_up_launcher(&mac.paths).unwrap();
    let ours = format!("\\\"{}\\\"", mac.paths.launcher().display());
    let broken = fs::read_to_string(&config)
        .unwrap()
        .replace(&format!("{ours} %command%"), &ours);
    write(&config, &broken);
    assert!(!launcher_is_set_up(&mac.paths));
    set_up_launcher(&mac.paths).unwrap();
    assert_eq!(mac.launch_options("1234"), Some(mac.our_option()));
    assert!(launcher_is_set_up(&mac.paths));
}

/// Steam's settings, shaped like Steam's, with the tools that older versions
/// set up and one the user chose for another game.
const STEAM_CONFIG: &str = "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\
\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"Accounts\"\n\t\t\t\t{\n\t\t\t\t}\n\
\t\t\t\t\"CompatToolMapping\"\n\t\t\t\t{\n\
\t\t\t\t\t\"225540\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"name\"\t\t\"justonmac-proton\"\n\
\t\t\t\t\t\t\"config\"\t\t\"\"\n\t\t\t\t\t\t\"priority\"\t\t\"250\"\n\t\t\t\t\t}\n\
\t\t\t\t\t\"10\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"name\"\t\t\"proton_9\"\n\t\t\t\t\t}\n\
\t\t\t\t\t\"0\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"name\"\t\t\"bridgeplay-proton-1.2.3\"\n\t\t\t\t\t}\n\
\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n";

#[test]
fn stops_steam_using_the_tools_that_older_versions_set_up() {
    let mac = FakeMac::new();
    let config = mac.steam().join("config/config.vdf");
    write(&config, STEAM_CONFIG);
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let list = install(&mac.paths, |changes| Err(changes.into())).unwrap_err();
    assert!(list.contains("Bridgeplay"), "{list}");

    set_up_launcher(&mac.paths).unwrap();
    // Only those entries are removed. The user's own tool is kept.
    let ours = "\n\t\t\t\t\t\"225540\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"name\"\t\t\"justonmac-proton\"\n\
\t\t\t\t\t\t\"config\"\t\t\"\"\n\t\t\t\t\t\t\"priority\"\t\t\"250\"\n\t\t\t\t\t}";
    let bridgeplay = "\n\t\t\t\t\t\"0\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"name\"\t\t\"bridgeplay-proton-1.2.3\"\n\t\t\t\t\t}";
    let expected = STEAM_CONFIG.replace(ours, "").replace(bridgeplay, "");
    assert_eq!(fs::read_to_string(&config).unwrap(), expected);
    assert!(expected.contains("proton_9"));
    let mode = fs::metadata(&config).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(fs::read_dir(config.parent().unwrap()).unwrap().count(), 1);
    assert!(launcher_is_set_up(&mac.paths));
    assert_eq!(without_old_tools(&expected), Ok(None));

    // Another game's Bridgeplay tool goes too, because the README says to
    // delete Bridgeplay's tools.
    let other = STEAM_CONFIG.replace("proton_9", "bridgeplay-proton-1.0");
    let changed = without_old_tools(&other).unwrap().unwrap();
    assert!(!changed.contains("bridgeplay") && !changed.contains("justonmac"));

    // A file without those tools isn't read, so a file we can't read
    // doesn't stop setup.
    assert_eq!(without_old_tools("\"something\" {"), Ok(None));
    assert_error(
        without_old_tools("\"InstallConfigStore\" { \"bridgeplay-proton-1\" {"),
        "ends too early",
    );
}

#[test]
fn checks_every_settings_file_before_changing_steam() {
    // A damaged account's settings stop setup before anything is changed, and
    // Steam isn't set to act like it's on Windows.
    let mac = FakeMac::new();
    install_game(mac.steam());
    write(&mac.local_config("5678"), "\"UserLocalConfigStore\" {");
    assert_error(install(&mac.paths, |_| Ok(())), "5678");
    assert!(!mac.dev_cfg().exists());
    assert_eq!(mac.launch_options("1234"), None);
    assert!(!mac.paths.launcher().exists());

    // If a file can't be changed, Steam still isn't set to act like it's on
    // Windows.
    write(&mac.local_config("5678"), LOCAL_CONFIG);
    let folder = mac.local_config("5678").parent().unwrap().to_path_buf();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
    let result = install(&mac.paths, |_| Ok(()));
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    assert_error(result, "Could not change");
    assert!(!mac.dev_cfg().exists());

    // Then setup can finish.
    install(&mac.paths, |_| Ok(())).unwrap();
    assert!(mac.dev_cfg().exists());
    assert_eq!(mac.launch_options("5678"), Some(mac.our_option()));
}

#[test]
fn steam_runs_the_launcher_from_its_folder() {
    // Older versions set it up as a compatibility tool, whose name had to
    // contain "proton" for Steam Cloud to find the game's saves.
    assert!(LAUNCHER_TOOL.contains("proton"));
    let folder = Path::new("/tools").join(LAUNCHER_TOOL);
    assert_eq!(tool_folder(&folder.join("run")), Some(folder.clone()));
    assert_eq!(tool_folder(&folder.join("justOnMac")), None);
    assert_eq!(tool_folder(Path::new("/project/run/justOnMac")), None);

    let mac = FakeMac::new();
    let launcher = mac.paths.launcher();
    assert_eq!(tool_folder(&launcher).as_deref(), launcher.parent());
}

#[test]
fn closes_steam_only_if_it_is_open() {
    let mac = FakeMac::new();
    quit_steam(&mac.paths).unwrap();
    assert_eq!(mac.opened(), "");

    mac.turn_on("steam-is-open");
    quit_steam(&mac.paths).unwrap();
    assert_eq!(mac.opened(), "-g steam://exit\n");

    // It must only look for this account's Steam.
    write_script(
        &mac.home.join("pgrep"),
        r#"[ "$1 $2 $4" = "-x -U steam_osx" ] && exit 1; exit 2"#,
    );
    quit_steam(&mac.paths).unwrap();
    write_script(&mac.home.join("pgrep"), "exit 2");
    assert_error(quit_steam(&mac.paths), "Could not check");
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
fn starts_the_game_with_steams_play_link() {
    let mac = FakeMac::new();
    start_game(&mac.paths).unwrap();
    let steam = mac.paths.steam_app.display();
    assert_eq!(mac.opened(), format!("-a {steam} steam://run/225540\n"));

    write_script(&mac.home.join("open"), "echo 'No Steam' >&2; exit 1");
    assert_error(start_game(&mac.paths), "No Steam");

    // Steam must stay closed while another copy changes it.
    let _other = lock(&mac.paths).unwrap();
    assert_error(start_game(&mac.paths), "already running");
}

#[test]
fn warns_about_low_power_mode_only_when_it_is_on() {
    for low_power_mode in [true, false] {
        let message = ready_message(low_power_mode);
        assert!(message.starts_with("To play, open Steam"));
        assert_eq!(message.contains("Low Power Mode"), low_power_mode);
    }
}

#[test]
fn sets_up_everything_and_leaves_starting_steam_to_the_user() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.turn_on("steam-is-open");

    install(&mac.paths, |_| Ok(())).unwrap();
    assert_eq!(mac.opened(), "-g steam://exit\n");
    assert_eq!(fs::read_to_string(mac.dev_cfg()).unwrap(), FORCE_WINDOWS);
    assert_eq!(mac.launch_options("1234"), Some(mac.our_option()));
    assert!(launcher_is_set_up(&mac.paths));

    // Then there's nothing to do.
    install(&mac.paths, approval_is_not_needed).unwrap();
}

#[test]
fn sets_up_before_the_game_is_installed() {
    // Steam can only download the game once it acts like it's on Windows.
    for flags in [None, Some(1042)] {
        let mac = FakeMac::new();
        if let Some(flags) = flags {
            write_manifest(mac.steam(), flags, "0");
        }
        install(&mac.paths, |_| Ok(())).unwrap();
        assert!(mac.dev_cfg().exists());
        assert_eq!(mac.launch_options("1234"), Some(mac.our_option()));
    }
}

#[test]
fn opens_and_changes_nothing_when_everything_is_set_up() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    set_up(&mac);
    mac.turn_on("steam-is-open");

    install(&mac.paths, approval_is_not_needed).unwrap();
    assert_eq!(mac.opened(), "");
    assert!(mac.saved().is_empty());
}

#[test]
fn needs_steam_and_a_signed_in_account() {
    let mac = FakeMac::new();
    fs::remove_dir_all(mac.steam().join("userdata")).unwrap();
    assert_error(install(&mac.paths, approval_is_not_needed), "sign in");
    fs::remove_dir_all(&mac.paths.steam_app).unwrap();
    assert_error(
        install(&mac.paths, approval_is_not_needed),
        "Steam was not found",
    );
    assert_eq!(mac.opened(), "");
}

#[test]
fn changes_nothing_without_approval() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.turn_on("steam-is-open");

    assert_error(install(&mac.paths, |_| Err("No".into())), "No");
    assert_eq!(mac.opened(), "");
    assert!(!mac.dev_cfg().exists());
    assert_eq!(mac.launch_options("1234"), None);
    assert!(mac.saved().is_empty());
}

#[test]
fn changes_nothing_if_steam_opens_again() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    // Steam is closed when first checked, then open when checked again.
    write_script(
        &mac.home.join("pgrep"),
        r#"cd "$(dirname "$0")"; [ -e checked ] || { touch checked; exit 1; }"#,
    );

    assert_error(install(&mac.paths, |_| Ok(())), "opened during setup");
    assert!(!mac.dev_cfg().exists());
    assert_eq!(mac.launch_options("1234"), None);
    assert_eq!(mac.opened(), "");
}

#[test]
fn only_one_copy_can_run_at_a_time() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    set_up(&mac);

    // This applies even when there's nothing to set up.
    let other = lock(&mac.paths).unwrap();
    assert_error(
        install(&mac.paths, approval_is_not_needed),
        "already running",
    );
    assert_eq!(mac.opened(), "");
    drop(other);

    // The first copy keeps its lock while it waits for approval.
    fs::remove_file(mac.dev_cfg()).unwrap();
    let result = install(&mac.paths, |_| lock(&mac.paths).map(|_| ()));
    assert_error(result, "already running");
    assert!(!mac.dev_cfg().exists());
}

#[test]
fn copies_in_other_folders_share_steams_lock() {
    // Such as a download and a copy built in the project, which change the
    // same Steam.
    let mac = FakeMac::new();
    let mut other = FakeMac::new();
    other.paths.steam_dir = mac.paths.steam_dir.clone();
    assert_ne!(other.paths.program_dir, mac.paths.program_dir);
    let held = lock(&mac.paths).unwrap();
    assert_error(lock(&other.paths).map(drop), "already running");
    assert_error(start_game(&other.paths), "already running");
    drop(held);
    drop(lock(&other.paths).unwrap());
    // Locking Steam's folder adds nothing to it.
    let names: Vec<_> = fs::read_dir(mac.steam())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["userdata"]);
}

#[test]
fn never_shares_a_temporary_file_with_another_program() {
    // Older versions used one name for the new file, so two copies could
    // replace the settings with one that's empty or half-written.
    let mac = FakeMac::new();
    let config = mac.local_config("1234");
    let older = config.with_extension("partial");
    write(&older, "");
    set_up_launcher(&mac.paths).unwrap();
    assert_eq!(mac.launch_options("1234"), Some(mac.our_option()));
    assert_eq!(fs::read_to_string(&older).unwrap(), "");
    assert_eq!(fs::read_dir(config.parent().unwrap()).unwrap().count(), 2);
}

#[test]
fn only_y_counts_as_approval() {
    for answer in ["y\n", "Y\n", " y \n"] {
        ask_for_approval("", true, &mut answer.as_bytes()).unwrap();
    }
    for answer in ["", "\n", "n\n", "yes please\n", "no\ny\n"] {
        let result = ask_for_approval("", true, &mut answer.as_bytes());
        assert_error(result, "nothing was changed");
    }
    // Nothing can approve it automatically.
    let result = ask_for_approval("", false, &mut "y\n".as_bytes());
    assert_error(result, "needs your approval");
}

#[test]
fn releases_the_lock_even_while_other_programs_are_starting() {
    // A program that's starting can briefly share the open lock file.
    let mac = FakeMac::new();
    let stop = AtomicBool::new(false);
    let still_locked = thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = Command::new("/usr/bin/true").output();
                }
            });
        }
        let failures = (0..5000).filter(|_| lock(&mac.paths).is_err()).count();
        stop.store(true, Ordering::Relaxed);
        failures
    });
    assert_eq!(still_locked, 0);
}

#[test]
fn lists_every_change_and_mentions_rosetta_only_if_needed() {
    let mut mac = FakeMac::new();
    install_game(mac.steam());
    let list = |mac: &FakeMac| install(&mac.paths, |changes| Err(changes.into())).unwrap_err();

    let all = list(&mac);
    assert!(all.contains("act like it's on Windows"), "{all}");
    assert!(all.contains("launch options"), "{all}");
    assert!(!all.contains("Rosetta"), "{all}");
    fs::remove_file(&mac.paths.rosetta).unwrap();
    assert!(list(&mac).contains("- Install Apple's Rosetta"));
    // Intel Macs run the game's Intel code without it.
    mac.paths.apple_silicon = false;
    assert!(check_mac(&mac.paths).is_err());
    mac.paths.apple_silicon = true;

    // An update only lists what it changes.
    write(&mac.paths.rosetta, "");
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    let update = list(&mac);
    assert!(update.contains("launch options"), "{update}");
    assert!(!update.contains("Windows,"), "{update}");

    // Nothing about Bridgeplay, Wine or Apple's graphics is left.
    fs::remove_file(mac.dev_cfg()).unwrap();
    fs::remove_file(&mac.paths.rosetta).unwrap();
    let all = list(&mac);
    for gone in [
        "Bridgeplay",
        "Wine",
        "D3DMetal",
        "Porting Toolkit",
        "Download",
    ] {
        assert!(!all.contains(gone), "{all}");
    }

    // The window relies on this to put each item on one line.
    for line in all.lines() {
        assert!(line.starts_with("- ") || line.starts_with("  "), "{line}");
    }
}

#[test]
fn shows_messages_in_the_window() {
    thread_local! {
        static SHOWN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }
    let mut mac = FakeMac::new();
    mac.paths.window = Some(|message| {
        let Message::Status(text) = message;
        SHOWN.with_borrow_mut(|shown| shown.push(text.to_owned()));
    });

    install(&mac.paths, |_| Ok(())).unwrap();
    let shown = SHOWN.take();
    assert_eq!(shown[0], "[1/3] Finding Just Cause 3...");
    // Without Terminal's spaces at the start.
    assert_eq!(
        shown[1],
        "Not ready yet. Steam can install or finish it after setup."
    );
}

#[test]
fn chooses_where_to_save_files() {
    let mac = FakeMac::new();
    let folder_for = |exe: &str| program_dir_for(&mac.home.join(exe), &mac.home).unwrap();
    let app = "justOnMac.app/Contents/MacOS/justOnMac";

    // The project uses its own program folder.
    assert_eq!(folder_for("run/justOnMac"), mac.paths.program_dir);
    assert_eq!(folder_for(&format!("run/{app}")), mac.paths.program_dir);

    // Everything else uses one folder, wherever it runs from. A folder called
    // "run" isn't always part of the project, and a program folder next door
    // doesn't always belong to this program.
    let usual = mac.home.join("justOnMac/program");
    fs::create_dir_all(mac.home.join("Downloads/program")).unwrap();
    for folder in [
        "justOnMac",
        "Downloads",
        "other/run",
        "AppTranslocation/1/d",
    ] {
        assert_eq!(folder_for(&format!("{folder}/justOnMac")), usual);
        assert_eq!(folder_for(&format!("{folder}/{app}")), usual);
    }

    // A folder that has been used before can be moved, such as to the game's
    // drive.
    let moved = mac.home.join("Drive/justOnMac/program");
    write(&moved.join(".lock"), "");
    assert_eq!(folder_for("Drive/justOnMac/justOnMac"), moved);
    assert_eq!(folder_for(&format!("Drive/justOnMac/{app}")), moved);
}

#[test]
fn creates_its_program_folder() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    set_up(&mac);
    fs::remove_dir(&mac.paths.program_dir).unwrap();

    install(&mac.paths, approval_is_not_needed).unwrap();
    assert!(mac.paths.program_dir.is_dir());
}

#[test]
fn logs_frames_and_their_rates() {
    use just_on_mac::frames::{self, FrameLog};
    use std::time::{Duration, Instant};

    let folder = env::temp_dir().join(format!("justonmac-frames-{}", process::id()));
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join("frames.csv");
    let start = Instant::now();
    {
        let mut log = FrameLog::create(&file).unwrap();
        // 99 frames of 5 ms and one of 50 ms, after the first, which only
        // starts the clock.
        let mut now = start;
        log.present(now, frames::Frame::default());
        for i in 0..100 {
            now += Duration::from_millis(if i == 50 { 50 } else { 5 });
            let counts = frames::Frame {
                present_ms: 1.0,
                draws: 10,
                wait_ms: if i == 50 { 40.0 } else { 0.0 },
                encoders: 3,
                gpu_ms: 4.0,
                idle_ms: if i == 50 { 0.0 } else { 2.0 },
                behind_ms: 1.0,
                ..Default::default()
            };
            log.present(now, counts);
        }
    }
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.starts_with(frames::HEADER));
    let frames = frames::read(&text);
    assert_eq!(frames.len(), 100);
    assert_eq!(frames[0].frame_ms, 5.0);
    assert_eq!(frames[50].frame_ms, 50.0);

    let stats = frames::stats(&frames, 0.0, None).unwrap();
    assert_eq!(stats.frames, 100);
    assert!((stats.seconds - 0.545).abs() < 1e-9);
    assert!((stats.average_fps - 100.0 / 0.545).abs() < 1e-6);
    // The slowest 1% is the one 50 ms frame.
    assert!((stats.low_1_fps - 20.0).abs() < 1e-9);
    assert_eq!(stats.worst_ms, 50.0);
    assert_eq!(stats.over_10ms, 1);
    assert_eq!(stats.average_draws, 10.0);
    assert_eq!(stats.average_encoders, 3.0);
    assert_eq!(stats.wait_ms, 40.0);
    assert_eq!(stats.average_gpu_ms, 4.0);
    assert!((stats.average_idle_ms - 1.98).abs() < 1e-9);
    assert_eq!(stats.average_behind_ms, 1.0);
    // The slowest 1% is the 50 ms frame, when the encoder had no rest.
    assert_eq!(stats.slow_idle_ms, 0.0);
    assert_eq!(stats.slow_draws, 10.0);

    // Skipping the start leaves out the slow frame.
    let later = frames::stats(&frames, 0.31, None).unwrap();
    assert!((later.low_1_fps - 200.0).abs() < 1e-6);
    assert!(frames::stats(&frames, 10.0, None).is_none());
    fs::remove_dir_all(&folder).unwrap();
}

// ---- The game and its launcher ----

/// What this test program is when it runs itself: a launcher, or the game,
/// which is `game` or one of the kinds below.
const ROLE: &str = "JUSTONMAC_TEST_ROLE";

/// The kind of game the launcher starts. A `stubborn` one ignores SIGTERM
/// and doesn't watch its launcher. A `crowded` one has used up its files
/// when it starts to watch, so kqueue can't.
const GAME: &str = "JUSTONMAC_TEST_GAME";

/// A C: drive whose lock the launcher takes, for the game.
const DRIVE: &str = "JUSTONMAC_TEST_DRIVE";

/// The file the game makes once it watches its launcher.
const READY: &str = "JUSTONMAC_TEST_READY";

unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
    fn getppid() -> i32;
    fn signal(signal: i32, handler: usize) -> usize;
    fn dup(fd: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn getrlimit(resource: i32, limit: *mut [u64; 2]) -> i32;
    fn setrlimit(resource: i32, limit: *const [u64; 2]) -> i32;
}

/// Runs this test program as `role`, for the test `test`.
fn as_role(test: &str, role: &str) -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(ROLE, role);
    command
}

/// Uses up this program's files, runs `work`, then gives them back.
fn with_no_files_left<R>(work: impl FnOnce() -> R) -> R {
    const RLIMIT_NOFILE: i32 = 8;
    let mut limit = [0u64; 2];
    assert_eq!(unsafe { getrlimit(RLIMIT_NOFILE, &mut limit) }, 0);
    let few = [64, limit[1]];
    assert_eq!(unsafe { setrlimit(RLIMIT_NOFILE, &few) }, 0);
    let mut taken = Vec::new();
    loop {
        let fd = unsafe { dup(0) };
        if fd < 0 {
            break;
        }
        taken.push(fd);
    }
    let result = work();
    for fd in taken {
        unsafe { close(fd) };
    }
    assert_eq!(unsafe { setrlimit(RLIMIT_NOFILE, &limit) }, 0);
    result
}

/// The part of a test that the program plays when it runs itself. The
/// launcher starts the game and says its number. The game ends with the
/// launcher that started it, or straight away if it has gone, and otherwise
/// waits a minute. It holds the lock on stderr, which its end mustn't need.
fn play_role(test: &str) -> bool {
    match env::var(ROLE).as_deref() {
        Ok("launcher") => {
            let lock =
                env::var_os(DRIVE).map(|drive| launcher::lock_game(Path::new(&drive)).unwrap());
            let mut game = as_role(test, "game");
            game.stdout(process::Stdio::null());
            let code = launcher::run_game(&mut game, lock.as_ref(), |game| {
                println!("game {}", game.id());
            })
            .unwrap();
            process::exit(code);
        }
        Ok("game") => {
            let ready = || fs::write(env::var_os(READY).unwrap(), "").unwrap();
            let kind = env::var(GAME).unwrap_or_default();
            if kind == "stubborn" {
                const SIG_IGN: usize = 1;
                unsafe { signal(15, SIG_IGN) };
                ready();
                thread::sleep(std::time::Duration::from_secs(60));
                process::exit(0);
            }
            thread::spawn(|| {
                let _held = std::io::stderr().lock();
                thread::sleep(std::time::Duration::from_secs(60));
            });
            assert!(env::var_os("JUSTONMAC_LAUNCHER").is_some());
            let env = env::vars_os().collect();
            let parent = unsafe { getppid() };
            let watched = match kind.as_str() {
                "crowded" => with_no_files_left(|| {
                    assert!(mac::ExitWatch::new(parent).is_err(), "kqueue still works");
                    launcher::end_with_its_launcher(&env, parent)
                }),
                _ => launcher::end_with_its_launcher(&env, parent),
            };
            if watched.is_err() {
                process::exit(3);
            }
            ready();
            thread::sleep(std::time::Duration::from_secs(60));
            process::exit(0);
        }
        _ => false,
    }
}

/// Starts a launcher, with `settings` in its environment, and returns it
/// and its game's number once the game watches it. The caller waits for
/// the launcher.
#[allow(clippy::zombie_processes)]
fn start_launcher(test: &str, settings: &[(&str, &OsStr)]) -> (process::Child, i32) {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let ready = env::temp_dir().join(format!("justonmac-ready-{}-{count}", process::id()));
    let _ = fs::remove_file(&ready);
    let mut launcher = as_role(test, "launcher")
        .env(READY, &ready)
        .envs(settings.iter().copied())
        .stdout(process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while !ready.exists() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "the game didn't start"
        );
        thread::sleep(std::time::Duration::from_millis(5));
    }
    let _ = fs::remove_file(&ready);
    let mut out = std::io::BufReader::new(launcher.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(
            std::io::BufRead::read_line(&mut out, &mut line).unwrap(),
            0,
            "no game"
        );
        // After the test harness's "test ... ", which has no line end.
        if let Some((_, pid)) = line.trim().rsplit_once("game ") {
            break (launcher, pid.parse().unwrap());
        }
    }
}

/// Whether the process `pid` ends within 5 seconds.
fn ends(pid: i32) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(5) {
        if unsafe { kill(pid, 0) } != 0 {
            return true;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

/// A signal asking the launcher to stop goes on to the game, as Steam's
/// Stop button and scripts count on, and SIGKILL follows for a game that
/// ignores it.
#[test]
fn the_launcher_passes_stops_on_to_the_game() {
    const TEST: &str = "the_launcher_passes_stops_on_to_the_game";
    if play_role(TEST) {
        return;
    }
    for signal in [1, 2, 15] {
        let (mut launcher, game) = start_launcher(TEST, &[]);
        assert_eq!(unsafe { kill(launcher.id() as i32, signal) }, 0);
        let status = launcher.wait().unwrap();
        assert_eq!(status.code(), Some(128 + signal), "signal {signal}");
        assert!(ends(game), "the game outlived signal {signal}");
    }
    let (mut launcher, game) = start_launcher(TEST, &[(GAME, OsStr::new("stubborn"))]);
    assert_eq!(unsafe { kill(launcher.id() as i32, 15) }, 0);
    let status = launcher.wait().unwrap();
    assert_eq!(status.code(), Some(128 + 9), "killed");
    assert!(ends(game), "the stubborn game outlived its launcher");
}

/// The game ends when its launcher does, even when nothing could tell it,
/// as with SIGKILL, and when kqueue can't watch for it.
#[test]
fn the_game_ends_with_its_launcher() {
    const TEST: &str = "the_game_ends_with_its_launcher";
    if play_role(TEST) {
        return;
    }
    for kind in ["game", "crowded"] {
        let (mut launcher, game) = start_launcher(TEST, &[(GAME, OsStr::new(kind))]);
        launcher.kill().unwrap();
        launcher.wait().unwrap();
        assert!(ends(game), "the {kind} outlived its launcher");
    }
}

/// The game keeps the C: drive's lock that its launcher took, even when
/// the launcher closes first.
#[test]
fn the_game_keeps_its_launchers_lock() {
    const TEST: &str = "the_game_keeps_its_launchers_lock";
    if play_role(TEST) {
        return;
    }
    let drive = env::temp_dir().join(format!("justonmac-lock-test-{}/drive_c", process::id()));
    fs::create_dir_all(&drive).unwrap();
    let settings = [(GAME, OsStr::new("stubborn")), (DRIVE, drive.as_os_str())];
    let (mut launcher, game) = start_launcher(TEST, &settings);
    assert!(
        launcher::lock_game(&drive).is_err(),
        "the launcher holds it"
    );
    launcher.kill().unwrap();
    launcher.wait().unwrap();
    assert!(launcher::lock_game(&drive).is_err(), "the game holds it");
    assert_eq!(unsafe { kill(game, 9) }, 0);
    assert!(ends(game));
    assert!(
        launcher::lock_game(&drive).is_ok(),
        "free once the game ends"
    );
    let _ = fs::remove_dir_all(drive.parent().unwrap());
}
