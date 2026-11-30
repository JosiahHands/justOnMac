use std::process::{Command, Stdio};

use just_on_mac::Error;

// These check the boilerplate. Replace them as each step is built, so that
// tests never run the real setup on this Mac.

#[test]
fn stops_at_the_first_unbuilt_step() {
    let mut out = Vec::new();
    let result = just_on_mac::run(&mut out);
    let out = String::from_utf8(out).unwrap();

    assert!(matches!(result, Err(Error::NotImplemented(_))));
    assert!(out.contains("[1/3]"));
    assert!(!out.contains("[2/3]"));
}

#[test]
fn binary_reports_the_error_and_fails() {
    let output = Command::new(env!("CARGO_BIN_EXE_just-on-mac"))
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Finding the game is not built yet"));
}
