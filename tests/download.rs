//! Tests for download.rs. Most download real files, so they're ignored unless
//! run with --ignored.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use just_on_mac::download::{Failure, download};

// The same as in lib.rs.
const BRIDGEPLAY_URL: &str =
    "https://github.com/raymondchins/Bridgeplay/releases/download/v0.7.74/Bridgeplay.zip";
const BRIDGEPLAY_SHA256: &str = "066a1966b709e1b9c91742a073e7ffbd752d2be72e1ae24fee88a4e5fc189988";
const GRAPHICS_URL: &str = "https://github.com/raymondchins/Bridgeplay/releases/download/installer/Bridgeplay-Installer.zip";

/// An empty folder for one test.
fn folder(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("download-{name}"));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn sha256(file: &Path) -> String {
    let output = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(file)
        .output()
        .unwrap();
    assert!(output.status.success());
    let output = String::from_utf8(output.stdout).unwrap();
    output.split_whitespace().next().unwrap().to_string()
}

/// How much was downloaded, and the whole size, each time progress was shown.
type Reports = Vec<(u64, Option<u64>)>;

/// Downloads, recording each progress report.
fn download_recording(url: &str, file: &Path) -> (Result<(), Failure>, Reports) {
    let mut reports = Vec::new();
    let result = download(url, file, &mut |done, size| reports.push((done, size)));
    (result, reports)
}

/// Checks the reports only go up, and end at the file's size.
fn check_reports(reports: &[(u64, Option<u64>)], file: &Path) {
    let size = fs::metadata(file).unwrap().len();
    assert!(reports.windows(2).all(|pair| pair[0].0 <= pair[1].0));
    assert!(reports.iter().all(|report| report.1 == Some(size)));
    assert_eq!(reports.last(), Some(&(size, Some(size))));
}

/// How many threads this process has.
fn threads() -> usize {
    let output = Command::new("/bin/ps")
        .args(["-M", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    // The first line is the headings.
    String::from_utf8(output.stdout).unwrap().lines().count() - 1
}

#[test]
fn refuses_http() {
    let folder = folder("http");
    let file = folder.join("Bridgeplay.zip");
    let url = BRIDGEPLAY_URL.replace("https://", "http://");
    let (result, reports) = download_recording(&url, &file);
    assert!(matches!(result, Err(Failure::GiveUp(_))), "{result:?}");
    assert!(reports.is_empty());
    assert!(!file.exists());
}

#[test]
fn gives_up_without_a_folder() {
    let folder = folder("no-folder");
    let file = folder.join("missing/Bridgeplay.zip");
    let result = download(BRIDGEPLAY_URL, &file, &mut |_, _| {});
    assert!(matches!(result, Err(Failure::GiveUp(_))), "{result:?}");
}

#[test]
#[ignore = "downloads Bridgeplay"]
fn downloads_bridgeplay() {
    let folder = folder("bridgeplay");
    let file = folder.join("Bridgeplay.zip");
    let (result, reports) = download_recording(BRIDGEPLAY_URL, &file);
    assert_eq!(result, Ok(()));
    assert_eq!(sha256(&file), BRIDGEPLAY_SHA256);
    check_reports(&reports, &file);
    // Each piece of the file was reported, not only the end.
    assert!(reports.len() > 10);
}

#[test]
#[ignore = "downloads Apple's graphics"]
fn downloads_graphics() {
    let folder = folder("graphics");
    for url in [format!("{GRAPHICS_URL}.sig"), GRAPHICS_URL.to_string()] {
        let file = folder.join("file");
        let (result, reports) = download_recording(&url, &file);
        assert_eq!(result, Ok(()), "{url}");
        check_reports(&reports, &file);
        fs::remove_file(&file).unwrap();
    }
}

#[test]
#[ignore = "downloads Bridgeplay twice"]
fn continues_a_partial_download() {
    let folder = folder("continue");
    let file = folder.join("Bridgeplay.zip");
    download(BRIDGEPLAY_URL, &file, &mut |_, _| {}).unwrap();
    let size = fs::metadata(&file).unwrap().len();
    let part = size / 3;
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(part)
        .unwrap();

    let (result, reports) = download_recording(BRIDGEPLAY_URL, &file);
    assert_eq!(result, Ok(()));
    assert_eq!(sha256(&file), BRIDGEPLAY_SHA256);
    // It started from what was already there.
    assert_eq!(reports.first(), Some(&(part, Some(size))));
    check_reports(&reports, &file);
}

#[test]
#[ignore = "downloads a small file"]
fn keeps_a_finished_download() {
    let folder = folder("finished");
    let file = folder.join("graphics.zip.sig");
    let url = format!("{GRAPHICS_URL}.sig");
    download(&url, &file, &mut |_, _| {}).unwrap();
    let before = fs::read(&file).unwrap();

    let (result, reports) = download_recording(&url, &file);
    assert_eq!(result, Ok(()));
    assert_eq!(fs::read(&file).unwrap(), before);
    // Nothing was downloaded again.
    let size = before.len() as u64;
    assert_eq!(reports, [(size, Some(size))]);
}

#[test]
#[ignore = "downloads a small file"]
fn starts_over_when_the_file_is_too_long() {
    let folder = folder("too-long");
    let file = folder.join("graphics.zip.sig");
    let url = format!("{GRAPHICS_URL}.sig");
    download(&url, &file, &mut |_, _| {}).unwrap();
    let mut longer = fs::read(&file).unwrap();
    longer.extend_from_slice(b"extra");
    fs::write(&file, &longer).unwrap();

    let result = download(&url, &file, &mut |_, _| {});
    assert!(matches!(result, Err(Failure::StartOver(_))), "{result:?}");
}

#[test]
#[ignore = "uses the internet"]
fn gives_up_on_a_missing_file() {
    let folder = folder("missing");
    let file = folder.join("Missing.zip");
    let url = BRIDGEPLAY_URL.replace("Bridgeplay.zip", "Missing.zip");
    let (result, reports) = download_recording(&url, &file);
    match result {
        Err(Failure::GiveUp(message)) => assert!(message.contains("404"), "{message}"),
        result => panic!("{result:?}"),
    }
    assert!(reports.is_empty());
}

/// Each download runs on a new thread without a run loop, and leaves no
/// threads behind.
#[test]
#[ignore = "uses the internet"]
fn leaves_nothing_running() {
    let folder = folder("nothing-running");
    let url = format!("{GRAPHICS_URL}.sig");
    let download_once = |number: usize| {
        let file = folder.join(format!("{number}.sig"));
        let url = url.clone();
        thread::spawn(move || download(&url, &file, &mut |_, _| {}))
            .join()
            .unwrap()
    };
    download_once(0).unwrap();
    let before = threads();
    for number in 1..=10 {
        download_once(number).unwrap();
    }
    let after = threads();
    // macOS keeps a few threads of its own, but they don't add up.
    assert!(after <= before + 4, "{before} threads became {after}");
}
