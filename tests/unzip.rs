//! Tests for unzip.rs. Most compare its results with `ditto -x -k`, on zips
//! made by ditto and by Info-ZIP's `zip`. Others build small zips by hand,
//! including ones that are damaged or try to write outside their folder.

use std::collections::BTreeMap;
use std::ffi::{CString, c_char, c_int, c_void};
use std::hash::{DefaultHasher, Hasher};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs};

use just_on_mac::unzip::unzip;

#[path = "real_downloads.rs"]
mod real_downloads;
use real_downloads::real_download;

/// A temporary folder. Deleted when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("just-on-mac-unzip-test-{}-{id}", process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        // The real path, because ditto and our results are compared by path.
        Temp(path.canonicalize().unwrap())
    }

    fn join(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        allow_changes(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Lets read-only folders be deleted.
fn allow_changes(path: &Path) {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            allow_changes(&entry.path());
        }
    }
}

fn run(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(path: &Path, data: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn touch(path: &Path, time: &str) {
    run(Command::new("/usr/bin/touch").args(["-t", time]).arg(path));
}

fn set_attribute(path: &Path, name: &str, value: &[u8]) {
    let hex: String = value.iter().map(|byte| format!("{byte:02x}")).collect();
    run(Command::new("/usr/bin/xattr")
        .args(["-wx", name, &hex])
        .arg(path));
}

/// Bytes that don't compress.
fn noise(length: usize, mut seed: u64) -> Vec<u8> {
    (0..length)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Comparing folders

unsafe extern "C" {
    fn listxattr(path: *const c_char, names: *mut c_char, size: usize, options: c_int) -> isize;
    fn getxattr(
        path: *const c_char,
        name: *const c_char,
        value: *mut c_void,
        size: usize,
        position: u32,
        options: c_int,
    ) -> isize;
}

const NO_FOLLOW: c_int = 1;

/// Extended attributes, except the one macOS adds to every new file.
fn attributes(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: The buffers are valid for the sizes given.
    unsafe {
        let size = listxattr(path.as_ptr(), std::ptr::null_mut(), 0, NO_FOLLOW);
        assert!(size >= 0);
        let mut names = vec![0u8; size as usize];
        let size = listxattr(
            path.as_ptr(),
            names.as_mut_ptr().cast(),
            names.len(),
            NO_FOLLOW,
        );
        assert!(size >= 0);
        names.truncate(size as usize);
        let mut attributes = BTreeMap::new();
        for name in names
            .split(|&byte| byte == 0)
            .filter(|name| !name.is_empty())
        {
            if name == b"com.apple.provenance" {
                continue;
            }
            let name = CString::new(name).unwrap();
            let size = getxattr(
                path.as_ptr(),
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                NO_FOLLOW,
            );
            assert!(size >= 0);
            let mut value = vec![0u8; size as usize];
            let size = getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                NO_FOLLOW,
            );
            assert!(size >= 0);
            value.truncate(size as usize);
            attributes.insert(name.into_string().unwrap(), value);
        }
        attributes
    }
}

#[derive(Debug, PartialEq)]
enum Kind {
    Folder,
    /// Its size and a hash of its contents.
    File(u64, u64),
    Symlink(PathBuf),
}

#[derive(Debug, PartialEq)]
enum Time {
    Exact(i64, i64),
    /// Set by the extraction, not from the zip.
    Now,
    /// Symlinks' times aren't set.
    Unset,
}

#[derive(Debug, PartialEq)]
struct Details {
    kind: Kind,
    mode: u32,
    modified: Time,
    attributes: BTreeMap<String, Vec<u8>>,
}

/// Everything in a folder, by path. Times after `start` count as now.
fn snapshot(folder: &Path, start: SystemTime) -> BTreeMap<PathBuf, Details> {
    let mut found = BTreeMap::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(next) = folders.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let kind = if metadata.is_symlink() {
                Kind::Symlink(fs::read_link(&path).unwrap())
            } else if metadata.is_dir() {
                folders.push(path.clone());
                Kind::Folder
            } else {
                let mut hasher = DefaultHasher::new();
                hasher.write(&fs::read(&path).unwrap());
                Kind::File(metadata.len(), hasher.finish())
            };
            let modified = if metadata.is_symlink() {
                Time::Unset
            } else if metadata.modified().unwrap() >= start {
                Time::Now
            } else {
                Time::Exact(metadata.mtime(), metadata.mtime_nsec())
            };
            let details = Details {
                kind,
                mode: metadata.mode(),
                modified,
                attributes: attributes(&path),
            };
            found.insert(path.strip_prefix(folder).unwrap().to_path_buf(), details);
        }
    }
    found
}

fn assert_same(ours: &Path, ditto: &Path, start: SystemTime) {
    let ours = snapshot(ours, start);
    let ditto = snapshot(ditto, start);
    let mut differences = Vec::new();
    for (path, details) in &ditto {
        if ours.get(path) != Some(details) {
            differences.push(format!(
                "{}: ours {:?}, ditto's {details:?}",
                path.display(),
                ours.get(path)
            ));
        }
    }
    assert!(
        differences.is_empty(),
        "Differs from ditto's:\n{}",
        differences.join("\n")
    );
    for path in ours.keys() {
        assert!(
            ditto.contains_key(path),
            "ditto didn't create {}",
            path.display()
        );
    }
}

/// Unzips with ditto and with ours, and checks the results are the same.
/// Returns how long each took.
fn unzip_like_ditto(zip: &Path) -> (Duration, Duration) {
    let temp = Temp::new();
    // Times at least this recent are set by the extraction.
    let start = SystemTime::now() - Duration::from_secs(2);
    let ditto = temp.join("ditto");
    let timer = Instant::now();
    run(Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(zip)
        .arg(&ditto));
    let ditto_time = timer.elapsed();
    let ours = temp.join("ours");
    let timer = Instant::now();
    unzip(zip, &ours).unwrap();
    let our_time = timer.elapsed();
    assert_same(&ours, &ditto, start);
    (our_time, ditto_time)
}

// ---------------------------------------------------------------------------
// Zips made by ditto and Info-ZIP

/// Makes a folder with every kind of thing a zip can hold.
fn make_everything(folder: &Path) {
    let file = |path: &str, data: &[u8]| write(&folder.join(path), data);
    file("text.txt", b"Hello\n");
    file("empty", b"");
    let lines: String = (0..30_000)
        .map(|number| format!("Line {number} of a long file\n"))
        .collect();
    file("long text", lines.as_bytes());
    file("noise.bin", &noise(300_000, 1));
    let runs: Vec<u8> = (0..3000)
        .flat_map(|number| vec![number as u8; number % 300])
        .collect();
    file("runs.bin", &runs);
    file("caf\u{e9} \u{fc}n\u{ef}code.txt", b"accents");
    file("folder/inner/deep/file", b"deep");
    file(
        "folder/._not metadata/file",
        b"a folder whose name starts with ._",
    );
    file("read-only folder/file", b"inside");
    file("private folder/file", b"private");
    fs::create_dir_all(folder.join("empty folder")).unwrap();
    for (name, mode) in [
        ("script.sh", 0o755),
        ("secret", 0o600),
        ("read-only file", 0o444),
        ("everyone", 0o777),
        ("setuid", 0o4755),
        ("only the owner can read", 0o400),
    ] {
        file(name, name.as_bytes());
        if name == "read-only file" {
            set_attribute(&folder.join(name), "user.read-only", b"still set");
        }
        set_mode(&folder.join(name), mode);
    }
    symlink("text.txt", folder.join("link to text")).unwrap();
    symlink("missing/file", folder.join("dangling")).unwrap();
    symlink("..", folder.join("folder/inner/link to parent")).unwrap();
    symlink("/usr/bin", folder.join("absolute link")).unwrap();

    set_attribute(&folder.join("text.txt"), "user.note", b"a note");
    set_attribute(&folder.join("long text"), "user.big", &[b'x'; 20_000]);
    set_attribute(&folder.join("folder"), "user.folder", b"yes");
    set_attribute(
        &folder.join("link to text"),
        "user.on-link",
        b"ditto ignores this",
    );
    let mut finder = [0u8; 32];
    finder[..8].copy_from_slice(b"TEXTttxt");
    set_attribute(&folder.join("script.sh"), "com.apple.FinderInfo", &finder);
    set_attribute(
        &folder.join("noise.bin"),
        "com.apple.ResourceFork",
        &noise(3000, 2),
    );

    touch(&folder.join("text.txt"), "201505060708.09");
    touch(&folder.join("noise.bin"), "199901020304.05");
    set_mode(&folder.join("read-only folder"), 0o555);
    set_mode(&folder.join("private folder"), 0o700);
    for path in [
        "folder/inner/deep",
        "folder/inner",
        "folder",
        "empty folder",
        "read-only folder",
    ] {
        touch(&folder.join(path), "200203040506.07");
    }
}

fn zip_everything(how: &[&str]) {
    let temp = Temp::new();
    make_everything(&temp.join("source"));
    if how.contains(&"--sequesterRsrc") {
        // With a __MACOSX folder, ditto leaves the time of the folder this is
        // in as the time it unzipped it. That's a quirk not worth copying.
        fs::remove_dir_all(temp.join("source/folder/._not metadata")).unwrap();
    }
    let zip = temp.join("test.zip");
    if how[0] == "ditto" {
        run(Command::new("/usr/bin/ditto")
            .args(how[1..].iter())
            .arg("source")
            .arg(&zip)
            .current_dir(&temp.0));
    } else {
        run(Command::new("/usr/bin/zip")
            .args(how[1..].iter())
            .arg(&zip)
            .arg(".")
            .current_dir(temp.join("source")));
    }
    unzip_like_ditto(&zip);
}

#[test]
fn unzips_dittos_zips_like_ditto() {
    zip_everything(&["ditto", "-c", "-k"]);
}

#[test]
fn unzips_dittos_zips_with_a_macosx_folder_like_ditto() {
    zip_everything(&["ditto", "-c", "-k", "--sequesterRsrc", "--keepParent"]);
}

#[test]
fn unzips_compressed_info_zip_zips_like_ditto() {
    zip_everything(&["zip", "-q", "-r", "-y", "-9"]);
    zip_everything(&["zip", "-q", "-r", "-y", "-1"]);
}

#[test]
fn unzips_uncompressed_info_zip_zips_like_ditto() {
    zip_everything(&["zip", "-q", "-r", "-y", "-0"]);
}

#[test]
fn unzips_zip64_zips_like_ditto() {
    zip_everything(&["zip", "-q", "-r", "-y", "-fz"]);

    // Zipping what's piped in also uses zip64, and puts the sizes after the data.
    let temp = Temp::new();
    let zip = temp.join("piped.zip");
    let input = fs::File::open(file!()).unwrap();
    run(Command::new("/usr/bin/zip")
        .arg("-q")
        .arg(&zip)
        .arg("-")
        .stdin(input));
    unzip_like_ditto(&zip);
}

// ---------------------------------------------------------------------------
// Zips made by hand

const STORED: u16 = 0;
const DEFLATED: u16 = 8;
const FILE: u32 = 0o100_644;
const FOLDER: u32 = 0o040_755;
const SYMLINK: u32 = 0o120_755;

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                (crc >> 1) ^ 0xedb8_8320
            };
        }
    }
    !crc
}

struct Entry {
    name: Vec<u8>,
    method: u16,
    flags: u16,
    /// Made by: 3 is Unix, 0 is DOS.
    system: u8,
    mode: u32,
    /// DOS date and time.
    date: u16,
    time: u16,
    data: Vec<u8>,
    crc: u32,
    size: u64,
    zip64: bool,
}

/// An entry stored without compression.
fn entry(name: &str, mode: u32, data: &[u8]) -> Entry {
    Entry {
        name: name.as_bytes().to_vec(),
        method: STORED,
        flags: 0,
        system: 3,
        mode,
        date: (40 << 9) | (6 << 5) | 15,
        time: (13 << 11) | (14 << 5) | 15,
        data: data.to_vec(),
        crc: crc32(data),
        size: data.len() as u64,
        zip64: false,
    }
}

/// An entry with the given DEFLATE data, which decompresses to `original`.
fn deflated(name: &str, compressed: Vec<u8>, original: &[u8]) -> Entry {
    Entry {
        method: DEFLATED,
        data: compressed,
        ..entry(name, FILE, original)
    }
}

fn file(name: &str, data: &str) -> Entry {
    entry(name, FILE, data.as_bytes())
}

fn folder(name: &str) -> Entry {
    entry(name, FOLDER, b"")
}

fn link(name: &str, target: &str) -> Entry {
    entry(name, SYMLINK, target.as_bytes())
}

/// Builds a zip. Entries marked zip64 use zip64 records.
fn make_zip(entries: &[Entry]) -> Vec<u8> {
    let mut zip = Vec::new();
    let mut list = Vec::new();
    let u16s =
        |out: &mut Vec<u8>, values: &[u16]| values.iter().for_each(|v| out.extend(v.to_le_bytes()));
    let u32s =
        |out: &mut Vec<u8>, values: &[u32]| values.iter().for_each(|v| out.extend(v.to_le_bytes()));
    let mut any_zip64 = false;
    for entry in entries {
        let offset = zip.len() as u64;
        let (size, compressed, header) = if entry.zip64 {
            any_zip64 = true;
            (u32::MAX, u32::MAX, u32::MAX)
        } else {
            (entry.size as u32, entry.data.len() as u32, offset as u32)
        };
        let mut extra = Vec::new();
        if entry.zip64 {
            u16s(&mut extra, &[1, 24]);
            for value in [entry.size, entry.data.len() as u64, offset] {
                extra.extend(value.to_le_bytes());
            }
        }

        u32s(&mut zip, &[0x0403_4b50]);
        u16s(
            &mut zip,
            &[20, entry.flags, entry.method, entry.time, entry.date],
        );
        u32s(&mut zip, &[entry.crc, compressed, size]);
        u16s(&mut zip, &[entry.name.len() as u16, extra.len() as u16]);
        zip.extend(&entry.name);
        zip.extend(&extra);
        zip.extend(&entry.data);

        u32s(&mut list, &[0x0201_4b50]);
        u16s(
            &mut list,
            &[
                u16::from(entry.system) << 8 | 20,
                20,
                entry.flags,
                entry.method,
                entry.time,
                entry.date,
            ],
        );
        u32s(&mut list, &[entry.crc, compressed, size]);
        u16s(
            &mut list,
            &[entry.name.len() as u16, extra.len() as u16, 0, 0, 0],
        );
        u32s(&mut list, &[entry.mode << 16, header]);
        list.extend(&entry.name);
        list.extend(&extra);
    }
    let list_offset = zip.len() as u64;
    zip.extend(&list);
    let count = entries.len() as u16;
    if any_zip64 {
        let end64 = zip.len() as u64;
        u32s(&mut zip, &[0x0606_4b50]);
        zip.extend(44u64.to_le_bytes());
        u16s(&mut zip, &[45, 45]);
        u32s(&mut zip, &[0, 0]);
        for value in [
            entries.len() as u64,
            entries.len() as u64,
            list.len() as u64,
            list_offset,
        ] {
            zip.extend(value.to_le_bytes());
        }
        u32s(&mut zip, &[0x0706_4b50, 0]);
        zip.extend(end64.to_le_bytes());
        u32s(&mut zip, &[1]);
        u32s(&mut zip, &[0x0605_4b50]);
        u16s(&mut zip, &[0, 0, 0xffff, 0xffff]);
        u32s(&mut zip, &[u32::MAX, u32::MAX]);
    } else {
        u32s(&mut zip, &[0x0605_4b50]);
        u16s(&mut zip, &[0, 0, count, count]);
        u32s(&mut zip, &[list.len() as u32, list_offset as u32]);
    }
    u16s(&mut zip, &[0]);
    zip
}

/// Unzips a zip made by hand into a new folder, and returns the result. If
/// it fails, checks that what it left can be deleted, then deletes it.
fn try_unzip(temp: &Temp, zip: &[u8]) -> Result<PathBuf, String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = temp.join(&format!("{id}.zip"));
    fs::write(&path, zip).unwrap();
    let folder = temp.join(&format!("{id}"));
    let result = unzip(&path, &folder);
    if let Err(error) = &result
        && folder.exists()
    {
        assert!(
            fs::remove_dir_all(&folder).is_ok(),
            "After \"{error}\", {} can't be deleted",
            folder.display()
        );
    }
    result.map(|()| folder)
}

fn assert_refused(entries: &[Entry], expected: &str) {
    let temp = Temp::new();
    let error = try_unzip(&temp, &make_zip(entries)).unwrap_err();
    assert!(
        error.contains(expected),
        "Expected \"{expected}\" in: {error}"
    );
    assert!(error.starts_with("Could not unzip "), "{error}");
    // Nothing was written outside the folder.
    for entry in fs::read_dir(&temp.0).unwrap() {
        let name = entry.unwrap().file_name();
        let name = name.to_string_lossy();
        assert!(
            name.ends_with(".zip") || name.parse::<u32>().is_ok(),
            "Unexpected {name}"
        );
    }
}

/// Checks that a hand-made zip unzips the same as with ditto.
fn assert_like_ditto(entries: &[Entry]) {
    let temp = Temp::new();
    let zip = temp.join("test.zip");
    fs::write(&zip, make_zip(entries)).unwrap();
    unzip_like_ditto(&zip);
}

#[test]
fn unzips_hand_made_zips_like_ditto() {
    assert_like_ditto(&[
        folder("folder/"),
        file("folder/file", "in a folder"),
        file("implied/folder/file", "the zip doesn't list these folders"),
        file("._orphan", "ditto ignores this, because there's no orphan"),
        Entry {
            system: 0,
            mode: 0,
            ..file("from DOS", "no permissions")
        },
        Entry {
            mode: 0,
            ..file("no mode", "the zip says 0")
        },
        Entry {
            system: 0,
            mode: 0,
            ..folder("DOS folder/")
        },
        Entry {
            mode: 0o100_000,
            ..file("only a type", "but no permissions")
        },
        // Daylight saving time, with a DOS time.
        Entry {
            date: (30 << 9) | (7 << 5) | 4,
            time: (23 << 11) | (59 << 5) | 29,
            ..file("summer", "")
        },
        Entry {
            mode: 0o107_777,
            ..file("every bit", "set")
        },
        file("./dot/./slash//file", "these parts are ignored"),
        link("folder/link", "file"),
        Entry {
            zip64: true,
            ..file("zip64", "big sizes")
        },
    ]);
}

#[test]
fn unzips_zip64_records() {
    let temp = Temp::new();
    let folder = try_unzip(
        &temp,
        &make_zip(&[
            Entry {
                zip64: true,
                ..file("a", "zip64")
            },
            file("b", "normal"),
        ]),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(folder.join("a")).unwrap(), "zip64");
    assert_eq!(fs::read_to_string(folder.join("b")).unwrap(), "normal");
}

#[test]
fn refuses_paths_outside_the_folder() {
    for name in [
        "/absolute",
        "../up",
        "a/../../up",
        "a/..",
        "folder/../inside",
    ] {
        assert_refused(&[file(name, "x")], "would be saved outside the folder");
    }
    assert_refused(&[folder("../up/")], "outside the folder");
    assert_refused(
        &[file("__MACOSX/../._x", "x"), file("x", "x")],
        "outside the folder",
    );
}

#[test]
fn refuses_unusable_names() {
    for name in ["", ".", ".//.", "a\0b"] {
        assert_refused(&[file(name, "x")], "name that can't be used");
    }
}

#[test]
fn unzips_the_folder_itself_like_ditto() {
    // "./" is the folder being unzipped into.
    assert_like_ditto(&[folder("./"), file("./a", "in it"), folder("././b/")]);
}

#[test]
fn refuses_names_that_arent_utf8() {
    let latin = Entry {
        name: b"caf\xe9".to_vec(),
        ..file("", "x")
    };
    assert_refused(
        &[latin],
        "\"caf\u{fffd}\" in it has a name that isn't UTF-8 text",
    );
    let hidden = Entry {
        name: b"__MACOSX/\x82".to_vec(),
        ..file("", "x")
    };
    assert_refused(&[hidden], "isn't UTF-8 text");
}

#[test]
fn refuses_names_that_are_too_long() {
    // Each part of a path can be up to 255 bytes, and all of it 1024.
    let deep = "a/".repeat(8000);
    assert_refused(
        &[folder(&deep), file(&format!("{deep}x"), "x")],
        "has a name that's too long",
    );
    assert_refused(&[file(&"n".repeat(256), "x")], "too long");
    assert_refused(
        &[file(&format!("{}x", "abcd/".repeat(205)), "x")],
        "too long",
    );
    let temp = Temp::new();
    let name = "\u{e9}".repeat(127);
    let folder = try_unzip(&temp, &make_zip(&[file(&name, "x")])).unwrap();
    assert_eq!(fs::read_to_string(folder.join(name)).unwrap(), "x");
}

#[test]
fn refuses_to_write_through_a_symlink() {
    let temp = Temp::new();
    let outside = temp.join("outside");
    let target = outside.to_str().unwrap();
    assert_refused(
        &[link("link", target), file("link/file", "x")],
        "through the symlink \"link\"",
    );
    assert_refused(
        &[file("link/file", "x"), link("link", target)],
        "through the symlink",
    );
    assert_refused(
        &[link("a/b", ".."), folder("a/b/c/")],
        "through the symlink \"a/b\"",
    );
    assert_refused(
        &[link("a", "."), entry("a/._x", FILE, b""), file("a/x", "")],
        "through the symlink",
    );
    // A Mac's disk usually ignores upper and lower case.
    assert_refused(
        &[link("Link", target), file("link/file", "x")],
        "more than one",
    );
    assert_refused(
        &[file("link/file", "x"), link("LINK", target)],
        "more than one",
    );
    assert!(!outside.exists());

    // A symlink already in the folder.
    let folder = temp.join("folder");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&folder).unwrap();
    symlink(&outside, folder.join("link")).unwrap();
    let zip = temp.join("test.zip");
    fs::write(&zip, make_zip(&[file("link/file", "x")])).unwrap();
    let error = unzip(&zip, &folder).unwrap_err();
    assert!(error.contains("through a symlink"), "{error}");
    fs::write(&zip, make_zip(&[file("link", "x")])).unwrap();
    let error = unzip(&zip, &folder).unwrap_err();
    assert!(error.contains("more than one"), "{error}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn refuses_duplicate_names() {
    assert_refused(&[file("a", "1"), file("a", "2")], "more than one \"a\"");
    assert_refused(&[file("a", "1"), folder("a/")], "more than one");
    assert_refused(&[folder("a/"), folder("a/")], "more than one");
    assert_refused(&[file("x/a", "1"), file("x//a", "2")], "more than one");
    assert_refused(&[file("Name", "1"), file("name", "2")], "more than one");
    assert_refused(&[file("Name", "1"), folder("NAME/")], "more than one");
    assert_refused(
        &[file("x", ""), file("._x", ""), file("__MACOSX/._x", "")],
        "more than one",
    );
}

#[test]
fn refuses_files_inside_files() {
    assert_refused(
        &[file("a", "1"), file("a/b", "2")],
        "inside \"a\", which is a file",
    );
    assert_refused(&[file("a/b/c", "1"), file("a/b", "2")], "which is a file");
}

#[test]
fn refuses_special_files() {
    assert_refused(&[entry("pipe", 0o010_644, b"")], "special kind of file");
}

#[test]
fn checks_every_checksum() {
    let wrong = |entry: Entry| Entry {
        crc: entry.crc ^ 1,
        ..entry
    };
    assert_refused(
        &[wrong(file("a", "data"))],
        "\"a\" in it is damaged (its checksum doesn't match)",
    );
    assert_refused(&[wrong(file("", "data"))], "can't be used");
    assert_refused(&[wrong(link("link", "target"))], "checksum");
    assert_refused(
        &[file("x", ""), wrong(entry("._x", FILE, b"\0\x05\x16\x07"))],
        "checksum",
    );
    // Even ones that aren't extracted.
    assert_refused(&[wrong(file("._orphan", "data"))], "checksum");
    assert_refused(&[wrong(file("__MACOSX/anything", "data"))], "checksum");
    assert_refused(&[wrong(entry("folder/", FOLDER, b""))], "checksum");
    assert_refused(&[deflated("a", vec![3, 0], b"a")], "damaged");
}

#[test]
fn refuses_wrong_sizes() {
    let size = |entry: Entry, size| Entry { size, ..entry };
    assert_refused(&[size(file("a", "data"), 3)], "\"a\" in it is damaged");
    // Compressed data that's bigger or smaller than the zip says.
    let data = b"Hello, Hello, Hello";
    for wrong in [data.len() as u64 - 1, data.len() as u64 + 1] {
        assert_refused(
            &[size(deflated("a", fixed_block(data), data), wrong)],
            "damaged",
        );
    }
}

#[test]
fn refuses_damaged_apple_double_files() {
    assert_refused(
        &[file("x", "x"), file("._x", "not AppleDouble")],
        "\"._x\" in it is damaged",
    );
    let mut apple_double = apple_double(&[("user.test", b"value")]);
    apple_double.truncate(apple_double.len() - 3);
    assert_refused(
        &[file("x", "x"), entry("._x", FILE, &apple_double)],
        "damaged",
    );
}

#[test]
fn leaves_no_read_only_folders_when_it_fails() {
    // "z" is finished first, and "a"'s attributes are damaged. try_unzip
    // checks that the folder can still be deleted.
    assert_refused(
        &[
            entry("z/", 0o040_555, b""),
            file("z/file", "x"),
            entry("y/", 0o040_000, b""),
            folder("a/"),
            file("__MACOSX/._a", "not AppleDouble"),
        ],
        "\"__MACOSX/._a\" in it is damaged",
    );
}

#[test]
fn refuses_apple_double_files_that_reuse_their_data() {
    let good = apple_double(&[("user.a", b"value"), ("user.b", b"other")]);
    let refused = |data: Vec<u8>| {
        assert_refused(
            &[file("x", "x"), entry("._x", FILE, &data)],
            "\"._x\" in it is damaged",
        );
    };
    let change = |at: usize, value: u32| {
        let mut data = good.clone();
        data[at..at + 4].copy_from_slice(&value.to_be_bytes());
        data
    };
    // Where the details of the attributes are.
    let first = 0x78;
    let second = (first + 11 + "user.a".len() + 1 + 3) & !3;
    let offset = |at: usize| u32::from_be_bytes(good[at..at + 4].try_into().unwrap());

    // Two attributes with the same value, or ones that overlap.
    refused(change(second, offset(first)));
    refused(change(second, offset(first) + 1));
    // The same attribute twice.
    let mut twice = good.clone();
    twice[second + 11..second + 17].copy_from_slice(b"user.a");
    refused(twice);
    // An attribute outside the part that holds them.
    refused(change(26 + 8, 0x40));
    // Two parts with the same ID, or that overlap.
    refused(change(38, 9));
    let mut overlap = change(42, 0x40);
    overlap[46..50].copy_from_slice(&16u32.to_be_bytes());
    refused(overlap);

    // Many attributes with one value, which would use 100 MB.
    let names: Vec<String> = (0..1000)
        .map(|number| format!("user.{number:03}"))
        .collect();
    let big = vec![7; 100_000];
    let mut attributes: Vec<(&str, &[u8])> =
        names.iter().map(|name| (&name[..], &b""[..])).collect();
    attributes[0].1 = &big;
    let mut data = apple_double(&attributes);
    let size = (11 + "user.000".len() + 1 + 3) & !3;
    for number in 1..names.len() {
        data.copy_within(first..first + 8, first + number * size);
    }
    refused(data);
}

#[test]
fn restores_extended_attributes_from_apple_double_files() {
    let temp = Temp::new();
    let attributes = apple_double(&[("user.one", b"1"), ("user.two", b"second value")]);
    let folder = try_unzip(
        &temp,
        &make_zip(&[
            file("x", "x"),
            entry("._x", FILE, &attributes),
            folder("d/"),
            entry("__MACOSX/._d", FILE, &attributes),
        ]),
    )
    .unwrap();
    for path in [folder.join("x"), folder.join("d")] {
        let found = crate::attributes(&path);
        assert_eq!(found.get("user.one").map(Vec::as_slice), Some(&b"1"[..]));
        assert_eq!(
            found.get("user.two").map(Vec::as_slice),
            Some(&b"second value"[..])
        );
    }
    let names: Vec<_> = fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
}

/// An AppleDouble file, in the format that macOS writes.
fn apple_double(attributes: &[(&str, &[u8])]) -> Vec<u8> {
    let mut entries = Vec::new();
    let mut at = 0x78;
    for (name, _) in attributes {
        at = (at + 11 + name.len() + 1 + 3) & !3;
    }
    let mut values: Vec<u8> = Vec::new();
    for (name, value) in attributes {
        entries.extend(((at + values.len()) as u32).to_be_bytes());
        entries.extend((value.len() as u32).to_be_bytes());
        entries.extend([0, 0, name.len() as u8 + 1]);
        entries.extend(name.as_bytes());
        entries.push(0);
        while (0x78 + entries.len()) % 4 != 0 {
            entries.push(0);
        }
        values.extend(*value);
    }
    let total = (at + values.len()) as u32;
    let mut data = Vec::new();
    data.extend([0, 5, 0x16, 7, 0, 2, 0, 0]);
    data.extend(b"Mac OS X        ");
    data.extend(2u16.to_be_bytes());
    for (id, offset, length) in [(9u32, 0x32, total - 0x32), (2, total, 0)] {
        for value in [id, offset, length] {
            data.extend(value.to_be_bytes());
        }
    }
    data.extend([0; 34]);
    data.extend(b"ATTR");
    for value in [0, total, at as u32, values.len() as u32, 0, 0, 0] {
        data.extend(value.to_be_bytes());
    }
    data.extend(0u16.to_be_bytes());
    data.extend((attributes.len() as u16).to_be_bytes());
    data.extend(entries);
    data.extend(values);
    data
}

#[test]
fn refuses_password_protected_and_unknown_compression() {
    assert_refused(
        &[Entry {
            flags: 1,
            ..file("secret", "x")
        }],
        "password-protected",
    );
    assert_refused(
        &[Entry {
            method: 99,
            ..file("aes", "x")
        }],
        "password-protected",
    );
    assert_refused(
        &[Entry {
            method: 12,
            ..file("bzip2", "x")
        }],
        "compressed in a way this program can't read",
    );
    // Stored data must be the size of the file.
    assert_refused(
        &[Entry {
            size: 5,
            ..file("stored", "x")
        }],
        "damaged",
    );
}

#[test]
fn refuses_what_isnt_a_zip() {
    let temp = Temp::new();
    for data in [
        &b""[..],
        b"PK",
        b"not a zip file at all, just some text that goes on",
    ] {
        let error = try_unzip(&temp, data).unwrap_err();
        assert!(
            error.contains("isn't a zip file, or it's incomplete"),
            "{error}"
        );
    }
    let error = unzip(&temp.join("missing.zip"), &temp.join("out")).unwrap_err();
    assert!(error.starts_with("Could not read"), "{error}");
}

#[test]
fn refuses_split_zips() {
    let mut zip = make_zip(&[file("a", "x")]);
    let end = zip.len() - 22;
    zip[end + 4] = 1;
    let temp = Temp::new();
    assert!(
        try_unzip(&temp, &zip)
            .unwrap_err()
            .contains("split into several parts")
    );
}

#[test]
fn refuses_entries_that_share_data() {
    let mut zip = make_zip(&[file("a", "same"), file("a", "same")]);
    // Point the second entry in the list at the first one's data.
    let list = zip
        .windows(4)
        .position(|bytes| bytes == [0x50, 0x4b, 1, 2])
        .unwrap();
    let second = list
        + zip[list..]
            .windows(4)
            .skip(1)
            .position(|bytes| bytes == [0x50, 0x4b, 1, 2])
            .unwrap()
        + 1;
    zip[second + 42..second + 46].copy_from_slice(&0u32.to_le_bytes());
    let temp = Temp::new();
    let error = try_unzip(&temp, &zip).unwrap_err();
    assert!(error.contains("its list of files is damaged"), "{error}");
}

/// A zip made by Info-ZIP, with a few compressed files.
fn info_zip() -> Vec<u8> {
    let temp = Temp::new();
    write(
        &temp.join("source/a.txt"),
        "Some text, some text, some more text.\n".repeat(50),
    );
    write(&temp.join("source/b/c.bin"), noise(500, 3));
    write(&temp.join("source/b/d"), "d");
    let zip = temp.join("test.zip");
    run(Command::new("/usr/bin/zip")
        .args(["-q", "-r", "-X", "-9"])
        .arg(&zip)
        .arg(".")
        .current_dir(temp.join("source")));
    fs::read(zip).unwrap()
}

#[test]
fn refuses_every_truncated_zip() {
    let zip = info_zip();
    let temp = Temp::new();
    try_unzip(&temp, &zip).unwrap();
    for length in 0..zip.len() {
        assert!(
            try_unzip(&temp, &zip[..length]).is_err(),
            "Cut to {length} bytes"
        );
    }
}

#[test]
fn survives_damage_anywhere() {
    let zip = info_zip();
    // Where the compressed data is, from each local header.
    let mut data = Vec::new();
    let mut at = 0;
    while zip[at..at + 4] == [0x50, 0x4b, 3, 4] {
        let number = |at: usize| u32::from_le_bytes(zip[at..at + 4].try_into().unwrap()) as usize;
        let short = |at: usize| u16::from_le_bytes(zip[at..at + 2].try_into().unwrap()) as usize;
        let start = at + 30 + short(at + 26) + short(at + 28);
        data.push(start..start + number(at + 18));
        at = start + number(at + 18);
    }
    assert_eq!(data.len(), 4);

    let temp = Temp::new();
    let contents = |folder: &Path| -> Vec<_> {
        let snapshot = snapshot(folder, SystemTime::now());
        snapshot
            .into_iter()
            .map(|(path, details)| (path, details.kind))
            .collect()
    };
    let original = contents(&try_unzip(&temp, &zip).unwrap());
    for position in 0..zip.len() {
        for change in [0x01, 0x80, 0xff] {
            let mut damaged = zip.clone();
            damaged[position] ^= change;
            let result = try_unzip(&temp, &damaged);
            // A change to the data is noticed, unless it's in unused bits.
            if data.iter().any(|range| range.contains(&position))
                && let Ok(folder) = &result
            {
                assert!(
                    contents(folder) == original,
                    "Changing byte {position} wasn't noticed"
                );
            }
            if let Ok(folder) = result {
                allow_changes(&folder);
                fs::remove_dir_all(folder).unwrap();
            }
        }
    }
    // Nothing was written outside the folders.
    for entry in fs::read_dir(&temp.0).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(
            name.ends_with(".zip") || name.parse::<u32>().is_ok(),
            "{name}"
        );
    }
}

// ---------------------------------------------------------------------------
// DEFLATE data made by hand

/// Writes bits starting from the lowest bit of each byte, like DEFLATE.
#[derive(Default)]
struct BitWriter {
    data: Vec<u8>,
    bits: u64,
    count: u32,
}

impl BitWriter {
    fn bits(&mut self, value: u32, count: u32) {
        self.bits |= u64::from(value) << self.count;
        self.count += count;
        while self.count >= 8 {
            self.data.push(self.bits as u8);
            self.bits >>= 8;
            self.count -= 8;
        }
    }

    /// Huffman codes are written from their highest bit.
    fn code(&mut self, code: u32, length: u32) {
        self.bits(code.reverse_bits() >> (32 - length), length);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.data.push(self.bits as u8);
        }
        self.data
    }
}

/// The fixed Huffman code for a literal, length, or end of block.
fn fixed_code(writer: &mut BitWriter, symbol: u32) {
    match symbol {
        0..=143 => writer.code(0x30 + symbol, 8),
        144..=255 => writer.code(0x190 + symbol - 144, 9),
        256..=279 => writer.code(symbol - 256, 7),
        _ => writer.code(0xc0 + symbol - 280, 8),
    }
}

enum Part {
    Bytes(&'static [u8]),
    /// A copy of length 3-10 or 258, from distance 1-4.
    Copy(u32, u32),
}

/// One final block, with the fixed Huffman codes.
fn fixed_parts(parts: &[Part]) -> Vec<u8> {
    let mut writer = BitWriter::default();
    writer.bits(1, 1);
    writer.bits(1, 2);
    for part in parts {
        match part {
            Part::Bytes(bytes) => bytes
                .iter()
                .for_each(|&byte| fixed_code(&mut writer, byte.into())),
            Part::Copy(length, distance) => {
                fixed_code(&mut writer, if *length == 258 { 285 } else { 254 + length });
                writer.code(distance - 1, 5);
            }
        }
    }
    fixed_code(&mut writer, 256);
    writer.finish()
}

fn fixed_block(data: &'static [u8]) -> Vec<u8> {
    fixed_parts(&[Part::Bytes(data)])
}

/// Blocks that aren't compressed.
fn stored_blocks(blocks: &[&[u8]]) -> Vec<u8> {
    let mut data = Vec::new();
    for (number, block) in blocks.iter().enumerate() {
        data.push(u8::from(number == blocks.len() - 1));
        data.extend((block.len() as u16).to_le_bytes());
        data.extend((!(block.len() as u16)).to_le_bytes());
        data.extend(*block);
    }
    data
}

#[derive(Clone, Copy)]
enum Code {
    /// A literal, the end of the block, or a length.
    Literal(u32),
    Distance(u32),
}

/// Lengths for the codes of the code lengths 0-15.
const CODE_LENGTHS: [u8; 19] = [4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 0, 0, 0];

/// The Huffman codes that DEFLATE gives to symbols with these lengths.
fn huffman_codes(lengths: &[u8]) -> Vec<u32> {
    let mut count = [0u32; 16];
    for &length in lengths {
        count[usize::from(length)] += 1;
    }
    count[0] = 0;
    let mut next = [0u32; 16];
    let mut code = 0;
    for length in 1..16 {
        code = (code + count[length - 1]) << 1;
        next[length] = code;
    }
    lengths
        .iter()
        .map(|&length| {
            let code = next[usize::from(length)];
            next[usize::from(length)] += 1;
            code
        })
        .collect()
}

/// One final block with its own Huffman codes, of the given lengths. Each
/// length is written with its code from `code_lengths`, without repeats.
fn dynamic_block(
    code_lengths: [u8; 19],
    literals: &[u8],
    distances: &[u8],
    codes: &[Code],
) -> Vec<u8> {
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut writer = BitWriter::default();
    writer.bits(1, 1);
    writer.bits(2, 2);
    writer.bits(literals.len() as u32 - 257, 5);
    writer.bits(distances.len() as u32 - 1, 5);
    let used = ORDER
        .iter()
        .rposition(|&symbol| code_lengths[symbol] > 0)
        .map_or(4, |last| (last + 1).max(4));
    writer.bits(used as u32 - 4, 4);
    for &symbol in &ORDER[..used] {
        writer.bits(code_lengths[symbol].into(), 3);
    }
    let length_codes = huffman_codes(&code_lengths);
    for &length in literals.iter().chain(distances) {
        let length = usize::from(length);
        assert!(code_lengths[length] > 0, "No code for length {length}");
        writer.code(length_codes[length], code_lengths[length].into());
    }
    let literal_codes = huffman_codes(literals);
    let distance_codes = huffman_codes(distances);
    for &code in codes {
        let (codes, lengths, symbol) = match code {
            Code::Literal(symbol) => (&literal_codes, literals, symbol as usize),
            Code::Distance(symbol) => (&distance_codes, distances, symbol as usize),
        };
        writer.code(codes[symbol], lengths[symbol].into());
    }
    writer.finish()
}

fn assert_inflates(compressed: Vec<u8>, original: &[u8]) {
    let temp = Temp::new();
    let folder = try_unzip(&temp, &make_zip(&[deflated("file", compressed, original)])).unwrap();
    assert!(fs::read(folder.join("file")).unwrap() == original);
}

fn assert_damaged(compressed: Vec<u8>, original: &[u8]) {
    assert_refused(
        &[deflated("file", compressed, original)],
        "\"file\" in it is damaged",
    );
}

#[test]
fn inflates_blocks_that_arent_compressed() {
    let big = noise(65_535, 4);
    let big: &'static [u8] = big.leak();
    assert_inflates(stored_blocks(&[b"one ", b"", b"two"]), b"one two");
    // More than the 1 MB that's decompressed before saving.
    assert_inflates(stored_blocks(&[big; 20]), &[big; 20].concat());
    assert_inflates(stored_blocks(&[b""]), b"");
    // A compressed block, then one that isn't, which starts at the next byte.
    let mut writer = BitWriter::default();
    writer.bits(0, 1);
    writer.bits(1, 2);
    b"abc"
        .iter()
        .for_each(|&byte| fixed_code(&mut writer, byte.into()));
    fixed_code(&mut writer, 256);
    writer.bits(1, 1);
    writer.bits(0, 2);
    let mut data = writer.finish();
    data.extend([3, 0, 0xfc, 0xff]);
    data.extend(b"def");
    assert_inflates(data, b"abcdef");
}

#[test]
fn inflates_copies_of_earlier_data() {
    assert_inflates(
        fixed_parts(&[Part::Bytes(b"a"), Part::Copy(10, 1)]),
        b"aaaaaaaaaaa",
    );
    assert_inflates(
        fixed_parts(&[Part::Bytes(b"abc"), Part::Copy(7, 3)]),
        b"abcabcabca",
    );
    assert_inflates(
        fixed_parts(&[Part::Bytes(b"ab"), Part::Copy(258, 2)]),
        &b"ab".repeat(130),
    );
    assert_inflates(
        fixed_parts(&[Part::Bytes(b"wxyz"), Part::Copy(4, 4), Part::Copy(3, 1)]),
        b"wxyzwxyzzzz",
    );
    assert_inflates(fixed_parts(&[]), b"");
    let mut parts = vec![Part::Bytes(b"z")];
    parts.extend((0..5000).map(|_| Part::Copy(258, 1)));
    assert_inflates(fixed_parts(&parts), &[b'z'; 1 + 5000 * 258]);
}

#[test]
fn refuses_damaged_deflate_data() {
    // Copies from before the start.
    assert_damaged(
        fixed_parts(&[Part::Bytes(b"ab"), Part::Copy(3, 3)]),
        b"ababa",
    );
    assert_damaged(fixed_parts(&[Part::Copy(3, 1)]), b"aaa");
    // Block type 3 doesn't exist.
    assert_damaged(vec![0b111], b"");
    // A stored block's length must match its check.
    assert_damaged(vec![1, 3, 0, 0xfc, 0xfe, b'a', b'b', b'c'], b"abc");
    // Data that stops early.
    assert_damaged(stored_blocks(&[b"abc"])[..6].to_vec(), b"abc");
    assert_damaged(fixed_block(b"abcdef")[..4].to_vec(), b"abcdef");
    assert_damaged(vec![], b"");
    // A block that isn't the last, and then nothing.
    let mut data = stored_blocks(&[b"abc"]);
    data[0] = 0;
    assert_damaged(data, b"abc");
    // Lengths 286 and 287 don't exist.
    let mut writer = BitWriter::default();
    writer.bits(1, 1);
    writer.bits(1, 2);
    fixed_code(&mut writer, b'a'.into());
    fixed_code(&mut writer, 286);
    writer.code(0, 5);
    fixed_code(&mut writer, 256);
    assert_damaged(writer.finish(), b"aaaa");
    // Distance codes 30 and 31 don't exist.
    let mut writer = BitWriter::default();
    writer.bits(1, 1);
    writer.bits(1, 2);
    fixed_code(&mut writer, b'a'.into());
    fixed_code(&mut writer, 257);
    writer.code(30, 5);
    fixed_code(&mut writer, 256);
    assert_damaged(writer.finish(), b"aaaa");
    // A dynamic block whose code lengths' codes are all unused.
    let mut writer = BitWriter::default();
    writer.bits(1, 1);
    writer.bits(2, 2);
    writer.bits(0, 14);
    writer.bits(0, 12);
    assert_damaged(writer.finish(), b"");
}

#[test]
fn stops_at_the_end_of_damaged_deflate_data() {
    // The data ends after one byte. The zeros read after it copy 258 bytes
    // at a time, forever, so would write as much as the zip says.
    let mut literals = vec![0; 286];
    literals[0] = 2;
    literals[256] = 2;
    literals[285] = 1;
    let data = dynamic_block(CODE_LENGTHS, &literals, &[1], &[Code::Literal(0)]);
    let size = 300 << 20;
    let temp = Temp::new();
    let zip = make_zip(&[Entry {
        size,
        ..deflated("file", data, b"")
    }]);
    let path = temp.join("test.zip");
    fs::write(&path, zip).unwrap();
    let error = unzip(&path, &temp.join("out")).unwrap_err();
    assert!(error.contains("\"file\" in it is damaged"), "{error}");
    let written = fs::metadata(temp.join("out/file")).unwrap().len();
    assert!(written <= 1 << 20, "Wrote {written} bytes");
}

#[test]
fn refuses_incomplete_huffman_codes() {
    let lengths = |codes: &[(usize, u8)], count: usize| {
        let mut lengths = vec![0; count];
        for &(symbol, length) in codes {
            lengths[symbol] = length;
        }
        lengths
    };
    let a = Code::Literal(b'a'.into());
    let end = Code::Literal(256);
    // Codes for "a" and the end, with room for another.
    let literals = lengths(&[(97, 2), (256, 2)], 257);
    assert_damaged(
        dynamic_block(CODE_LENGTHS, &literals, &[0], &[a, end]),
        b"a",
    );
    // Distance codes with room for another.
    let literals = lengths(&[(97, 1), (256, 1)], 257);
    for distances in [&[2, 2][..], &[2]] {
        assert_damaged(
            dynamic_block(CODE_LENGTHS, &literals, distances, &[a, end]),
            b"a",
        );
    }
    // Codes for the code lengths with room for another.
    let mut code_lengths = [0; 19];
    code_lengths[0] = 1;
    code_lengths[1] = 2;
    assert_damaged(
        dynamic_block(code_lengths, &literals, &[0], &[a, end]),
        b"a",
    );

    // But one distance code, of one bit, or none, is allowed.
    assert_inflates(
        dynamic_block(CODE_LENGTHS, &literals, &[0], &[a, end]),
        b"a",
    );
    let literals = lengths(&[(97, 2), (256, 2), (257, 1)], 258);
    assert_inflates(
        dynamic_block(
            CODE_LENGTHS,
            &literals,
            &[1],
            &[a, Code::Literal(257), Code::Distance(0), end],
        ),
        b"aaaa",
    );
    // So is a block with only the end, like zlib.
    let literals = lengths(&[(256, 1)], 257);
    assert_inflates(dynamic_block(CODE_LENGTHS, &literals, &[0], &[end]), b"");
}

// ---------------------------------------------------------------------------
// The real downloads

fn assert_signed(path: &Path, requirement: &[&str]) {
    let output = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .args(requirement)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Run in a release build to check the time: cargo test --release -- --ignored
#[test]
#[ignore = "downloads Bridgeplay"]
fn unzips_the_real_bridgeplay_like_ditto() {
    let zip = real_download("Bridgeplay.zip");
    let (ours, ditto) = unzip_like_ditto(&zip);
    println!("Bridgeplay.zip: {ours:?}, ditto took {ditto:?}");
    if cfg!(not(debug_assertions)) {
        assert!(
            ours < ditto * 2 + Duration::from_millis(200),
            "Took {ours:?}, ditto took {ditto:?}"
        );
    }

    let temp = Temp::new();
    unzip(&zip, &temp.0).unwrap();
    assert_signed(&temp.join("Bridgeplay.app"), &[]);
}

#[test]
#[ignore = "downloads Apple's graphics"]
fn unzips_the_real_graphics_like_ditto() {
    let zip = real_download("graphics.zip");
    let (ours, ditto) = unzip_like_ditto(&zip);
    println!("graphics.zip: {ours:?}, ditto took {ditto:?}");

    let temp = Temp::new();
    unzip(&zip, &temp.0).unwrap();
    let graphics = temp.join("Bridgeplay/gptk");
    for file in ["external/D3DMetal.framework", "external/libd3dshared.dylib"] {
        assert_signed(&graphics.join(file), &["-R=anchor apple"]);
    }
}
