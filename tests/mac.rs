//! Tests for mac.rs. Each compares the answer with what macOS's own
//! command-line tool says on this Mac. They only change their own folders.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use just_on_mac::mac;

/// A new folder that's deleted at the end of the test.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("justonmac-mac-{}-{count}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs a tool and returns whether it worked, and what it printed.
fn tool(program: &str, args: &[&str]) -> (bool, String) {
    let output = Command::new(program).args(args).output().unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn wait_until(seconds: u64, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(seconds) {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    done()
}

const INFO_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>run</string>
<key>CFBundleIdentifier</key><string>com.example.justonmac-test</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
"#;

/// An app whose program is a shell script.
fn script_app(folder: &Path, name: &str, script: &str) -> PathBuf {
    let app = folder.join(name);
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    fs::write(app.join("Contents/Info.plist"), INFO_PLIST).unwrap();
    let run = app.join("Contents/MacOS/run");
    fs::write(&run, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    app
}

/// A copy of a macOS program, signed by nobody in particular. macOS hides its
/// own programs' environments, but not this one's.
fn signed_copy(from: &str, to: &Path) {
    fs::copy(from, to).unwrap();
    let (signed, _) = tool("/usr/bin/codesign", &["--force", "--sign", "-", text(to)]);
    assert!(signed);
}

// ---- This Mac ----

#[test]
fn knows_the_processor_and_macos_version() {
    // Intel Macs don't have this setting, so sysctl fails.
    let (_, arm64) = tool("/usr/sbin/sysctl", &["-n", "hw.optional.arm64"]);
    assert_eq!(mac::apple_silicon(), arm64.trim() == "1");
    let (_, version) = tool("/usr/bin/sw_vers", &["-productVersion"]);
    assert_eq!(mac::macos_version().as_deref(), Some(version.trim()));
}

#[test]
fn knows_whether_low_power_mode_is_on() {
    let (_, settings) = tool("/usr/bin/pmset", &["-g"]);
    let low_power = settings.lines().any(|line| {
        let words: Vec<_> = line.split_whitespace().collect();
        matches!(words[..], ["lowpowermode" | "powermode", "1", ..])
    });
    assert_eq!(mac::low_power_mode(), low_power);
}

// ---- Processes ----

/// What `pgrep -l` finds, by process number. Without -a, it would leave out
/// the programs that started it.
fn pgrep(args: &[&str]) -> BTreeMap<i32, String> {
    let (_, found) = tool("/usr/bin/pgrep", &[&["-a", "-l"], args].concat());
    found
        .lines()
        .filter_map(|line| {
            let (pid, name) = line.split_once(' ')?;
            Some((pid.parse().ok()?, name.to_owned()))
        })
        .collect()
}

#[test]
fn lists_the_same_processes_as_pgrep() {
    let uid = my_uid();
    let user = uid.to_string();
    let before = pgrep(&["-U", &user, "."]);
    let listed = mac::processes();
    let after = pgrep(&["-U", &user, "."]);
    let listed: BTreeMap<_, _> = listed
        .iter()
        .map(|process| (process.pid, process))
        .collect();
    // A program that was running before and after was running in between.
    let mut checked = 0;
    for (pid, name) in &before {
        if after.get(pid) == Some(name) {
            let process = listed
                .get(pid)
                .unwrap_or_else(|| panic!("{pid} {name} is missing"));
            assert_eq!(&process.name, name);
            assert_eq!(process.uid, uid);
            checked += 1;
        }
    }
    assert!(checked > 0);
    // Nothing else is listed as this user's.
    for process in listed.values().filter(|process| process.uid == uid) {
        assert!(
            before.contains_key(&process.pid)
                || after.contains_key(&process.pid)
                || mac::process(process.pid).is_none(),
            "{process:?} isn't in pgrep's list"
        );
    }
    // Other users' programs are listed too, but without their details.
    let launchd = mac::process(1).unwrap();
    assert_eq!((launchd.uid, launchd.name.as_str()), (0, "launchd"));
    assert!(launchd.environment.is_empty());
    assert_eq!(mac::process(-1), None);
}

fn my_uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: getuid always succeeds.
    unsafe { getuid() }
}

#[test]
fn reads_a_programs_arguments_and_environment() {
    let folder = Folder::new();
    let program = folder.0.join("jom-test-shell");
    signed_copy("/bin/bash", &program);
    let marker = format!("marker-{}", std::process::id());
    let mut child = Command::new(&program)
        .args(["-c", "sleep 30; true", &marker, "two words", ""])
        .env("JUSTONMAC_TEST", "a value")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let mut found = None;
    let named = |process: &mac::Process| process.name == "jom-test-shell";
    wait_until(5, || {
        found = mac::process(pid).filter(named);
        found.is_some()
    });
    let mut found = found.unwrap_or_else(|| panic!("not found: {:?}", mac::process(pid)));
    // Just after it starts, macOS can show its name before its arguments.
    wait_until(2, || {
        if let Some(process) = mac::process(pid).filter(named) {
            found = process;
        }
        !found.arguments.is_empty()
    });
    // Some Macs, such as GitHub's macOS 15 ones, don't show other programs'
    // arguments or environments.
    if found.arguments.is_empty() {
        child.kill().unwrap();
        child.wait().unwrap();
        eprintln!("This Mac doesn't show other programs' arguments, so this wasn't checked.");
        return;
    }
    let expected: Vec<OsString> = [
        text(&program),
        "-c",
        "sleep 30; true",
        &marker,
        "two words",
        "",
    ]
    .map(OsString::from)
    .to_vec();
    assert_eq!(found.arguments, expected);
    assert_eq!(found.uid, my_uid());
    assert_eq!(found.command_line(), expected.join(&OsString::from(" ")));
    // pgrep finds it by the same name and arguments.
    assert_eq!(
        pgrep(&["-x", "jom-test-shell"])
            .into_keys()
            .collect::<Vec<_>>(),
        [pid]
    );
    assert_eq!(
        pgrep(&["-f", &marker]).into_keys().collect::<Vec<_>>(),
        [pid]
    );
    let listed = mac::processes()
        .into_iter()
        .find(|process| process.pid == pid);
    assert_eq!(listed.as_ref(), Some(&found));

    child.kill().unwrap();
    child.wait().unwrap();
    // Some Macs, such as GitHub's macOS 15 ones, don't show other programs'
    // environments.
    if found.environment.is_empty() {
        eprintln!("This Mac doesn't show other programs' environments, so this wasn't checked.");
        return;
    }
    assert!(found.environment.contains(&"JUSTONMAC_TEST=a value".into()));
    for argument in &expected[1..] {
        assert!(!found.environment.contains(argument));
    }
    let path = std::env::var_os("PATH").unwrap();
    let mut path_setting = OsString::from("PATH=");
    path_setting.push(path);
    assert!(found.environment.contains(&path_setting));
}

// ---- Keeping the Mac awake ----

/// Our lines in `pmset -g assertions`.
fn our_assertions() -> Vec<String> {
    let (_, assertions) = tool("/usr/bin/pmset", &["-g", "assertions"]);
    let us = format!("pid {}(", std::process::id());
    assertions
        .lines()
        .filter(|line| line.contains(&us) && line.contains("justOnMac"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn keeps_the_mac_awake_until_a_program_closes() {
    let mut game = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    mac::keep_awake(game.id() as i32).unwrap();
    let ours = our_assertions();
    for kind in ["PreventUserIdleDisplaySleep", "PreventUserIdleSystemSleep"] {
        assert!(
            ours.iter().any(|line| line.contains(kind)),
            "{kind} not in {ours:?}"
        );
    }
    game.kill().unwrap();
    game.wait().unwrap();
    assert!(wait_until(10, || our_assertions().is_empty()));

    // A program that has closed can't be waited for.
    let mut closed = Command::new("/usr/bin/true").spawn().unwrap();
    closed.wait().unwrap();
    assert!(mac::keep_awake(closed.id() as i32).is_err());
    assert!(our_assertions().is_empty());
}

// ---- Opening ----

#[test]
fn opens_a_link_with_an_app_like_open() {
    let folder = Folder::new();
    let log = folder.0.join("log");
    let app = script_app(
        &folder.0,
        "Opener.app",
        &format!("echo opened >> '{}'\n", text(&log)),
    );
    let note = folder.0.join("note.txt");
    fs::write(&note, "hi").unwrap();
    let link = format!("file://{}", text(&note));

    mac::open_url(&link, Some(&app), true).unwrap();
    assert!(wait_until(10, || fs::read_to_string(&log)
        .is_ok_and(|log| log == "opened\n")));
    // The same as open does.
    let (opened, _) = tool("/usr/bin/open", &["-g", "-a", text(&app), &link]);
    assert!(opened);
    assert!(wait_until(10, || fs::read_to_string(&log)
        .is_ok_and(|log| log == "opened\nopened\n")));
}

/// These would make `open` show a macOS dialog, so only our version is
/// checked. It doesn't show one.
#[test]
fn fails_to_open_what_open_fails_to_open() {
    let folder = Folder::new();
    let missing = folder.0.join("Missing.app");
    let note = folder.0.join("note.txt");
    fs::write(&note, "hi").unwrap();
    let link = format!("file://{}", text(&note));
    let unknown = "justonmac-no-such-scheme://test";

    let error = mac::open_url(unknown, None, true).unwrap_err();
    assert!(!error.is_empty());
    assert!(mac::open_url(&link, Some(&missing), true).is_err());

    assert!(mac::open_url("not a link", None, true).is_err());
}

// ---- Programs that change their own arguments ----

#[test]
fn reads_the_environment_after_wine_changes_its_arguments() {
    let text = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
    let environment = ["WINEPREFIX=/games/pfx", "HOME=/Users/me"];
    // After the environment, macOS adds its own details.
    let end = b"\0ptr_munge=1\0executable_file=0x1\0";

    // Wine moves the Windows program's arguments to the start, and fills the
    // space its own path used with NULs. macOS still counts 3 arguments.
    let windows = ["C:\\Games\\JustCause3.exe", "/vsync=0"];
    let mut changed = 3i32.to_ne_bytes().to_vec();
    changed.extend_from_slice(b"/wine/bin/wine64-preloader\0\0\0");
    for argument in windows {
        changed.extend_from_slice(argument.as_bytes());
        changed.push(0);
    }
    changed.extend(std::iter::repeat_n(0, b"wine64-preloader\0".len()));
    for item in environment {
        changed.extend_from_slice(item.as_bytes());
        changed.push(0);
    }
    changed.extend_from_slice(end);
    let (arguments, found) = mac::read_arguments_and_environment(&changed);
    assert_eq!(arguments[..2], text(&windows)[..]);
    assert_eq!(found, text(&environment));

    // Without changes, including an empty argument and extra NULs after the
    // program's path.
    for padding in [0, 7] {
        let arguments = ["bash", "", "-c", "sleep 5"];
        let mut data = (arguments.len() as i32).to_ne_bytes().to_vec();
        data.extend_from_slice(b"/bin/bash\0");
        data.extend(std::iter::repeat_n(0, padding));
        for item in arguments.iter().chain(&environment) {
            data.extend_from_slice(item.as_bytes());
            data.push(0);
        }
        data.extend_from_slice(end);
        let (found_arguments, found) = mac::read_arguments_and_environment(&data);
        assert_eq!(found_arguments, text(&arguments));
        assert_eq!(found, text(&environment));
    }

    // Damaged or missing details.
    for data in [&b""[..], b"\x02\0", b"\x02\0\0\0/bin/bash"] {
        let (arguments, environment) = mac::read_arguments_and_environment(data);
        assert!(arguments.is_empty() && environment.is_empty());
    }
}

/// Changes its arguments like Wine's `set_process_name` does on Macs, then
/// waits. With KEEP_ARGUMENTS set, it only waits.
const LIKE_WINE: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char *argv[]) {
    if (!getenv("KEEP_ARGUMENTS")) {
        long offset = argv[1] - argv[0];
        char *end = argv[argc - 1] + strlen(argv[argc - 1]) + 1;
        memmove(argv[0], argv[1], end - argv[1]);
        memset(end - offset, 0, offset);
    }
    printf("ready\n");
    fflush(stdout);
    sleep(30);
}
"#;

#[test]
fn finds_a_running_program_that_changed_its_arguments_like_wine() {
    let folder = Folder::new();
    let source = folder.0.join("like-wine.c");
    let program = folder.0.join("wine64-preloader");
    fs::write(&source, LIKE_WINE).unwrap();
    let built = Command::new("/usr/bin/cc")
        .arg(&source)
        .arg("-o")
        .arg(&program)
        .status();
    if !built.is_ok_and(|status| status.success()) {
        eprintln!("This Mac can't build C programs, so this wasn't checked.");
        return;
    }
    // Returns the process's details while it's running.
    let run = |keep_arguments: bool| {
        let mut command = Command::new(&program);
        command
            .arg(r"C:\Games\JustCause3.exe")
            .arg("/vsync=0")
            .env("WINEPREFIX", "/games/one/pfx")
            .stdout(Stdio::piped());
        if keep_arguments {
            command.env("KEEP_ARGUMENTS", "1");
        }
        let mut child = command.spawn().unwrap();
        let mut ready = [0u8; 6];
        std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut ready).unwrap();
        let process = mac::process(child.id() as i32);
        child.kill().unwrap();
        child.wait().unwrap();
        process.unwrap()
    };

    // Some Macs, such as GitHub's macOS 15 ones, don't show other programs'
    // arguments or environments. The same program, without changing its
    // arguments, shows whether this one does.
    let unchanged = run(true);
    if unchanged.arguments.is_empty() || unchanged.environment.is_empty() {
        eprintln!("This Mac doesn't show other programs' details, so this wasn't checked.");
        return;
    }
    let process = run(false);
    assert_eq!(process.arguments[0], r"C:\Games\JustCause3.exe");
    let wanted = OsString::from("WINEPREFIX=/games/one/pfx");
    assert!(
        process.environment.contains(&wanted),
        "{:?}",
        process.environment
    );
}
