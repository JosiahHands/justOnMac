//! Checks that the Windows parts fit together.
#![cfg(target_arch = "x86_64")]

use std::collections::HashMap;

use just_on_mac::windows;

#[test]
fn each_windows_function_comes_from_one_place() {
    let mut seen = HashMap::new();
    let mut twice = Vec::new();
    for export in windows::exports() {
        let key = (export.dll.to_ascii_lowercase(), export.name.to_owned());
        if seen.insert(key.clone(), export.address).is_some() {
            twice.push(format!("{}!{}", key.0, key.1));
        }
    }
    twice.sort();
    assert!(twice.is_empty(), "provided twice: {twice:?}");
}

#[test]
fn dll_names_are_lowercase() {
    for export in windows::exports() {
        assert_eq!(
            export.dll,
            export.dll.to_ascii_lowercase(),
            "{}",
            export.name
        );
    }
}
