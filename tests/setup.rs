use std::process::{Command, Output, Stdio};

use just_on_mac::Error;

use crate::support::{FakeHome, game_dir, install_game, write_manifest};

// Bridgeplay setup isn't built yet. When it is, make sure these tests can't
// run the real setup on this Mac.

#[test]
fn shows_the_game_then_stops_at_the_first_unbuilt_step() {
    let home = FakeHome::new();
    install_game(&home.steam());

    let mut out = Vec::new();
    let result = just_on_mac::run(&mut out, &home.steam());
    let out = String::from_utf8(out).unwrap();

    assert!(matches!(result, Err(Error::NotImplemented(_))));
    assert!(out.contains("Found build 20206564"));
    assert!(out.contains(game_dir(&home.steam()).to_str().unwrap()));
    assert!(out.contains("[2/3]"));
    assert!(!out.contains("[3/3]"));
}

#[test]
fn binary_looks_for_steam_in_the_home_folder() {
    let home = FakeHome::new();
    install_game(&home.steam());

    let output = run_binary(&home);

    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stdout.contains(game_dir(&home.steam()).to_str().unwrap()));
    assert!(stderr.contains("Bridgeplay setup is not built yet"));
}

#[test]
fn binary_stops_before_bridgeplay_if_the_game_is_not_ready() {
    let home = FakeHome::new();
    write_manifest(&home.steam(), 1042, "0");

    let output = run_binary(&home);

    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Just Cause 3 is not ready"));
    assert!(!stdout.contains("[2/3]"));
}

fn run_binary(home: &FakeHome) -> Output {
    Command::new(env!("CARGO_BIN_EXE_just-on-mac"))
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap()
}
