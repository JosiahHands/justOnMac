//! The real files that setup downloads, for the tests that only run with
//! --ignored. Each is downloaded once into Cargo's folder for test files.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use just_on_mac::download::download;

/// Downloads `name` the first time, and returns where it is.
pub fn real_download(name: &str) -> PathBuf {
    let address = match name {
        "Bridgeplay.zip" => {
            "https://github.com/raymondchins/Bridgeplay/releases/download/v0.7.74/Bridgeplay.zip"
        }
        "graphics.zip" | "graphics.zip.sig" => &format!(
            "https://github.com/raymondchins/Bridgeplay/releases/download/installer/{}",
            name.replace("graphics", "Bridgeplay-Installer")
        ),
        _ => panic!("{name} isn't one of setup's downloads"),
    };
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("downloads");
    let file = folder.join(name);
    if file.exists() {
        return file;
    }
    // Tests run at the same time, so each downloads to its own file first.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let partial = folder.join(format!("{name}.{}-{id}.partial", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let mut result = Ok(());
    for _ in 0..3 {
        result = download(address, &partial, &mut |_, _| {});
        if result.is_ok() {
            break;
        }
    }
    result.unwrap();
    fs::rename(&partial, &file).unwrap();
    file
}
