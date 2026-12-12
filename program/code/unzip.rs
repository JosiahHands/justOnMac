//! Unzips downloads, with the same result as `ditto -x -k`: files, folders,
//! symlinks, permissions, modification times, and the extended attributes
//! that Macs save in `._` files. It checks every file's checksum, and refuses
//! a zip that is damaged or would write outside its folder.
//!
//! The zip format is described in PKWARE's APPNOTE.TXT, and DEFLATE, the
//! compression that zips use, in RFC 1951.

use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, c_char, c_int, c_long, c_void};
use std::fs::{self, File, FileTimes, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Unzips `zip` into `folder`, creating it if needed. If this fails, `folder`
/// may hold some of the files, so the caller should delete it.
pub fn unzip(zip: &Path, folder: &Path) -> Result<(), String> {
    let data =
        fs::read(zip).map_err(|error| format!("Could not read {}: {error}", zip.display()))?;
    let bad = |reason: String| format!("Could not unzip {}: {reason}", zip.display());
    let entries = read_entries(&data).map_err(bad)?;
    let plan = Plan::new(&entries).map_err(bad)?;
    fs::create_dir_all(folder)
        .map_err(|error| format!("Could not create {}: {error}", folder.display()))?;
    let archive = Archive {
        zip,
        data: &data,
        entries,
        folder,
    };
    archive.extract(&plan)
}

// ---------------------------------------------------------------------------
// The list of files

const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
const END_64: u32 = 0x0606_4b50;
const END_64_LOCATOR: u32 = 0x0706_4b50;

const STORED: u16 = 0;
const DEFLATED: u16 = 8;

const TYPE: u32 = 0o170_000;
const DIRECTORY: u32 = 0o040_000;
const REGULAR: u32 = 0o100_000;
const SYMLINK: u32 = 0o120_000;

/// One entry in the zip's list of files.
struct Entry<'a> {
    name: &'a [u8],
    method: u16,
    crc: u32,
    compressed: usize,
    size: u64,
    /// The Unix type and permissions, or 0 if the zip doesn't say.
    mode: u32,
    /// Seconds since 1970.
    modified: i64,
    /// Where its compressed data starts in the zip.
    start: usize,
}

impl Entry<'_> {
    fn shown(&self) -> String {
        format!("\"{}\"", String::from_utf8_lossy(self.name))
    }

    fn damaged(&self) -> String {
        format!("{} in it is damaged", self.shown())
    }

    fn permissions(&self) -> Option<u32> {
        Some(self.mode & 0o777).filter(|&mode| mode != 0)
    }

    fn modified(&self) -> SystemTime {
        match u64::try_from(self.modified) {
            Ok(seconds) => UNIX_EPOCH + Duration::from_secs(seconds),
            Err(_) => UNIX_EPOCH - Duration::from_secs(self.modified.unsigned_abs()),
        }
    }
}

/// Reads little-endian numbers, stopping at the end of the data.
struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], at: usize) -> Self {
        Self { data, at }
    }

    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let bytes = self.data.get(self.at..self.at.checked_add(count)?)?;
        self.at += count;
        Some(bytes)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
}

fn read_entries(data: &[u8]) -> Result<Vec<Entry<'_>>, String> {
    let end = find_end(data).ok_or("it isn't a zip file, or it's incomplete")?;
    let list = read_end(data, end).ok_or("its list of files is damaged")??;
    let damaged = || "its list of files is damaged".to_string();
    if list
        .offset
        .checked_add(list.size)
        .is_none_or(|stop| stop > end)
        || list
            .count
            .checked_mul(46)
            .is_none_or(|size| size > list.size)
    {
        return Err(damaged());
    }

    let utc_offset = utc_offset();
    let mut reader = Reader::new(&data[..list.offset + list.size], list.offset);
    let mut entries = Vec::with_capacity(list.count);
    for _ in 0..list.count {
        let entry = read_entry(&mut reader, utc_offset).ok_or_else(damaged)?;
        entries.push(entry);
    }

    // Find each entry's data, and check it's all before the list of files and
    // that no two entries share any of it.
    let mut ranges = Vec::with_capacity(entries.len());
    for (header, entry) in &mut entries {
        let start = find_data(data, *header, entry).ok_or_else(|| entry.damaged())?;
        let stop = start.checked_add(entry.compressed);
        if stop.is_none_or(|stop| stop > list.offset) {
            return Err(entry.damaged());
        }
        entry.start = start;
        ranges.push((*header, stop.unwrap_or_default()));
    }
    ranges.sort_unstable();
    if ranges.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err(damaged());
    }

    let entries: Vec<_> = entries.into_iter().map(|(_, entry)| entry).collect();
    for entry in &entries {
        check_method(entry)?;
    }
    Ok(entries)
}

/// The end record is the last 22 bytes of a zip, followed by a comment.
fn find_end(data: &[u8]) -> Option<usize> {
    let last = data.len().checked_sub(22)?;
    (last.saturating_sub(0xffff)..=last).rev().find(|&at| {
        let mut reader = Reader::new(data, at);
        reader.u32() == Some(END)
            && Reader::new(data, at + 20)
                .u16()
                .map(|length| at + 22 + usize::from(length))
                == Some(data.len())
    })
}

struct List {
    count: usize,
    size: usize,
    offset: usize,
}

fn read_end(data: &[u8], end: usize) -> Option<Result<List, String>> {
    let mut reader = Reader::new(data, end + 4);
    let disk = reader.u16()?;
    let list_disk = reader.u16()?;
    let on_disk = u64::from(reader.u16()?);
    let mut count = u64::from(reader.u16()?);
    let mut size = u64::from(reader.u32()?);
    let mut offset = u64::from(reader.u32()?);
    let mut split = disk != 0 || list_disk != 0 || on_disk != count;

    // Zip64 archives, for big or many files, store the real numbers elsewhere.
    if end >= 20 && Reader::new(data, end - 20).u32() == Some(END_64_LOCATOR) {
        let mut reader = Reader::new(data, end - 16);
        let disk = reader.u32()?;
        let at = usize::try_from(reader.u64()?).ok()?;
        let disks = reader.u32()?;
        let mut reader = Reader::new(data, at);
        if reader.u32()? != END_64 || at > end - 20 {
            return None;
        }
        reader.bytes(12)?;
        let record_disk = reader.u32()?;
        let list_disk = reader.u32()?;
        let on_disk = reader.u64()?;
        count = reader.u64()?;
        size = reader.u64()?;
        offset = reader.u64()?;
        split = disk != 0 || disks > 1 || record_disk != 0 || list_disk != 0 || on_disk != count;
    }
    if split {
        return Some(Err(
            "it's split into several parts, which isn't supported".into()
        ));
    }
    Some(Ok(List {
        count: usize::try_from(count).ok()?,
        size: usize::try_from(size).ok()?,
        offset: usize::try_from(offset).ok()?,
    }))
}

/// Reads one entry from the list of files. Also returns where its header is.
fn read_entry<'a>(reader: &mut Reader<'a>, utc_offset: i64) -> Option<(usize, Entry<'a>)> {
    if reader.u32()? != CENTRAL_HEADER {
        return None;
    }
    let made_by = reader.u16()?;
    let _needed = reader.u16()?;
    let flags = reader.u16()?;
    let method = reader.u16()?;
    let time = reader.u16()?;
    let date = reader.u16()?;
    let crc = reader.u32()?;
    let mut compressed = u64::from(reader.u32()?);
    let mut size = u64::from(reader.u32()?);
    let name_length = reader.u16()?;
    let extra_length = reader.u16()?;
    let comment_length = reader.u16()?;
    let disk = reader.u16()?;
    let _internal = reader.u16()?;
    let external = reader.u32()?;
    let mut header = u64::from(reader.u32()?);
    let name = reader.bytes(name_length.into())?;
    let extra = reader.bytes(extra_length.into())?;
    reader.bytes(comment_length.into())?;

    // Zip64 stores the sizes and header position that don't fit in 32 bits.
    if size == 0xffff_ffff || compressed == 0xffff_ffff || header == 0xffff_ffff || disk == 0xffff {
        let mut zip64 = Reader::new(extra_field(extra, 0x0001)?, 0);
        for value in [&mut size, &mut compressed, &mut header] {
            if *value == 0xffff_ffff {
                *value = zip64.u64()?;
            }
        }
    } else if disk != 0 {
        return None;
    }

    // Only Unix and macOS store Unix permissions.
    let mode = if matches!(made_by >> 8, 3 | 19) {
        external >> 16
    } else {
        0
    };
    // Like ditto, uses the exact time that ditto stores, otherwise the time
    // in the local format that all zips have.
    let modified = match extra_field(extra, 0x5855).and_then(|field| field.get(4..8)) {
        Some(time) => i64::from(u32::from_le_bytes(time.try_into().ok()?)),
        None => dos_time(date, time) - utc_offset,
    };
    let entry = Entry {
        name,
        method: if flags & 0x41 != 0 { u16::MAX } else { method },
        crc,
        compressed: usize::try_from(compressed).ok()?,
        size,
        mode,
        modified,
        start: 0,
    };
    Some((usize::try_from(header).ok()?, entry))
}

fn check_method(entry: &Entry) -> Result<(), String> {
    match entry.method {
        STORED if entry.size != entry.compressed as u64 => Err(entry.damaged()),
        STORED | DEFLATED => Ok(()),
        u16::MAX | 99 => Err(format!("{} in it is password-protected", entry.shown())),
        _ => Err(format!(
            "{} in it is compressed in a way this program can't read",
            entry.shown()
        )),
    }
}

/// Finds an extra field by its ID. The extra fields hold details that the
/// original zip format didn't have room for.
fn extra_field(mut extra: &[u8], id: u16) -> Option<&[u8]> {
    while extra.len() >= 4 {
        let this = u16::from_le_bytes([extra[0], extra[1]]);
        let length = usize::from(u16::from_le_bytes([extra[2], extra[3]]));
        let field = extra.get(4..4 + length)?;
        if this == id {
            return Some(field);
        }
        extra = &extra[4 + length..];
    }
    None
}

/// Each entry's data follows a header that repeats its name.
fn find_data(data: &[u8], header: usize, entry: &Entry) -> Option<usize> {
    let mut reader = Reader::new(data, header);
    if reader.u32()? != LOCAL_HEADER {
        return None;
    }
    reader.bytes(22)?;
    let name_length = reader.u16()?;
    let extra_length = reader.u16()?;
    if reader.bytes(name_length.into())? != entry.name {
        return None;
    }
    reader.bytes(extra_length.into())?;
    Some(reader.at)
}

/// Converts a time in the format that DOS used, which has no time zone, to
/// seconds since 1970 in UTC.
fn dos_time(date: u16, time: u16) -> i64 {
    let year = 1980 + i64::from(date >> 9);
    let month = i64::from((date >> 5) & 15).max(1);
    let day = i64::from(date & 31).max(1);
    let seconds =
        i64::from(time >> 11) * 3600 + i64::from((time >> 5) & 63) * 60 + i64::from(time & 31) * 2;
    // Days since 1970, from https://howardhinnant.github.io/date_algorithms.html
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (era * 146_097 + day_of_era - 719_468) * 86400 + seconds
}

#[repr(C)]
struct Tm {
    second: c_int,
    minute: c_int,
    hour: c_int,
    day: c_int,
    month: c_int,
    year: c_int,
    weekday: c_int,
    day_of_year: c_int,
    daylight_saving: c_int,
    utc_offset: c_long,
    zone: *const c_char,
}

unsafe extern "C" {
    fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
    fn fchmodat(fd: c_int, path: *const c_char, mode: u16, flags: c_int) -> c_int;
    fn fsetxattr(
        fd: c_int,
        name: *const c_char,
        value: *const c_void,
        size: usize,
        position: u32,
        options: c_int,
    ) -> c_int;
}

/// How far ahead of UTC this Mac's clock is now, in seconds. Like ditto,
/// uses this for every DOS time, even ones from the other side of a
/// daylight saving change.
fn utc_offset() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64);
    let mut tm = Tm {
        second: 0,
        minute: 0,
        hour: 0,
        day: 0,
        month: 0,
        year: 0,
        weekday: 0,
        day_of_year: 0,
        daylight_saving: 0,
        utc_offset: 0,
        zone: std::ptr::null(),
    };
    // SAFETY: Both pointers are valid for the call.
    let result = unsafe { localtime_r(&now, &mut tm) };
    if result.is_null() { 0 } else { tm.utc_offset }
}

// ---------------------------------------------------------------------------
// Deciding what to create

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Folder,
    File,
    Symlink,
}

/// A file or symlink to create.
struct Item {
    entry: usize,
    /// The path inside the folder, without `.` or empty parts.
    path: Vec<u8>,
    kind: Kind,
    /// The `._` entry that holds its extended attributes.
    attributes: Option<usize>,
}

/// A folder to create. Some aren't in the zip, but hold files that are.
#[derive(Default)]
struct Folder {
    entry: Option<usize>,
    attributes: Option<usize>,
    /// Creating a symlink inside changes the folder's modification time, and
    /// ditto leaves it that way.
    has_symlink: bool,
}

struct Plan {
    /// Files and symlinks, in the zip's order.
    items: Vec<Item>,
    /// Folders, parents before what's inside them.
    folders: Vec<(Vec<u8>, Folder)>,
    /// Entries that aren't extracted, but whose checksums are still checked.
    unused: Vec<usize>,
}

impl Plan {
    fn new(entries: &[Entry]) -> Result<Self, String> {
        let mut items = Vec::new();
        let mut folders: HashMap<Vec<u8>, Folder> = HashMap::new();
        // `._` entries, by the path they're for.
        let mut attributes: Vec<(Vec<u8>, usize)> = Vec::new();
        let mut unused = Vec::new();

        for (index, entry) in entries.iter().enumerate() {
            let (path, ends_in_slash) = clean_path(entry)?;
            if path.is_empty() {
                unused.push(index);
                continue;
            }
            let kind = match entry.mode & TYPE {
                _ if ends_in_slash => Kind::Folder,
                DIRECTORY => Kind::Folder,
                SYMLINK => Kind::Symlink,
                REGULAR | 0 => Kind::File,
                _ => {
                    return Err(format!(
                        "{} in it is a special kind of file, which isn't allowed",
                        entry.shown()
                    ));
                }
            };
            // Extended attributes are in a `._` file next to the file they're
            // for, or in the same place inside a __MACOSX folder.
            let (folder, name) = match path.iter().rposition(|&byte| byte == b'/') {
                Some(slash) => (&path[..slash + 1], &path[slash + 1..]),
                None => (&path[..0], &path[..]),
            };
            let hidden = path.starts_with(b"__MACOSX/") || path == b"__MACOSX";
            if kind == Kind::File && name.len() > 2 && name.starts_with(b"._") {
                let folder = if hidden {
                    &folder[b"__MACOSX/".len()..]
                } else {
                    folder
                };
                attributes.push(([folder, &name[2..]].concat(), index));
                continue;
            }
            if hidden {
                unused.push(index);
                continue;
            }
            if kind == Kind::Folder {
                let folder = folders.entry(path.clone()).or_default();
                if folder.entry.replace(index).is_some() {
                    return Err(format!("it has more than one {}", entry.shown()));
                }
            } else {
                items.push(Item {
                    entry: index,
                    path,
                    kind,
                    attributes: None,
                });
            }
        }

        // Check that no two items have the same path, and none is inside a
        // file or symlink.
        let mut kinds: HashMap<&[u8], Kind> = HashMap::new();
        for folder in folders.keys() {
            kinds.insert(folder, Kind::Folder);
        }
        for item in &items {
            if kinds.insert(&item.path, item.kind).is_some() {
                return Err(format!(
                    "it has more than one {}",
                    entries[item.entry].shown()
                ));
            }
        }
        let paths = items.iter().map(|item| (&item.path, item.entry)).chain(
            folders
                .iter()
                .filter_map(|(path, folder)| Some((path, folder.entry?))),
        );
        let mut parents = HashSet::new();
        for (path, entry) in paths {
            // From the deepest. Once one is known, so are those it's inside.
            for (slash, _) in path
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, byte)| **byte == b'/')
            {
                let parent = &path[..slash];
                if parents.contains(parent) {
                    break;
                }
                match kinds.get(parent) {
                    Some(Kind::File) => {
                        return Err(format!(
                            "{} in it would be inside \"{}\", which is a file",
                            entries[entry].shown(),
                            String::from_utf8_lossy(parent)
                        ));
                    }
                    Some(Kind::Symlink) => {
                        return Err(format!(
                            "{} in it would be saved through the symlink \"{}\"",
                            entries[entry].shown(),
                            String::from_utf8_lossy(parent)
                        ));
                    }
                    _ => {
                        parents.insert(parent.to_vec());
                    }
                }
            }
        }
        for parent in parents {
            folders.entry(parent).or_default();
        }
        for item in items.iter().filter(|item| item.kind == Kind::Symlink) {
            if let Some(slash) = item.path.iter().rposition(|&byte| byte == b'/')
                && let Some(folder) = folders.get_mut(&item.path[..slash])
            {
                folder.has_symlink = true;
            }
        }

        // Match each `._` entry with what it's for. Like ditto, ignores ones
        // for symlinks or for something that isn't in the zip.
        let mut item_at: HashMap<&[u8], usize> = HashMap::new();
        for (position, item) in items.iter().enumerate() {
            item_at.insert(&item.path, position);
        }
        let mut matched = HashSet::new();
        let mut file_attributes = Vec::new();
        for (target, index) in attributes {
            if !matched.insert(target.clone()) {
                return Err(format!("it has more than one {}", entries[index].shown()));
            }
            if let Some(folder) = folders.get_mut(&target) {
                folder.attributes = Some(index);
            } else if let Some(&position) = item_at.get(&target[..])
                && items[position].kind == Kind::File
            {
                file_attributes.push((position, index));
            } else {
                unused.push(index);
            }
        }
        for (position, index) in file_attributes {
            items[position].attributes = Some(index);
        }

        let mut folders: Vec<_> = folders.into_iter().collect();
        folders.sort_by(|(a, _), (b, _)| depth(a).cmp(&depth(b)).then_with(|| a.cmp(b)));
        Ok(Plan {
            items,
            folders,
            unused,
        })
    }
}

fn depth(path: &[u8]) -> usize {
    path.iter().filter(|&&byte| byte == b'/').count()
}

/// Returns the entry's path without `.` or empty parts, and whether it ended
/// in a slash. Refuses paths that would leave the folder.
fn clean_path(entry: &Entry) -> Result<(Vec<u8>, bool), String> {
    let name = entry.name;
    if name.starts_with(b"/") || name.split(|&byte| byte == b'/').any(|part| part == b"..") {
        return Err(format!(
            "{} in it would be saved outside the folder",
            entry.shown()
        ));
    }
    let mut path = Vec::with_capacity(name.len());
    for part in name.split(|&byte| byte == b'/') {
        if !part.is_empty() && part != b"." {
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(part);
        }
    }
    let is_folder = name.ends_with(b"/");
    // A folder such as "./" is the folder being unzipped into.
    if (path.is_empty() && !is_folder) || name.contains(&0) {
        return Err(format!(
            "{} in it has a name that can't be used",
            entry.shown()
        ));
    }
    // The longest that macOS allows.
    if path.len() > 1024
        || path
            .split(|&byte| byte == b'/')
            .any(|part| part.len() > 255)
    {
        return Err(format!(
            "{} in it has a name that's too long",
            entry.shown()
        ));
    }
    // macOS needs names in UTF-8. ditto guesses other encodings, but setup's
    // downloads only use UTF-8.
    if std::str::from_utf8(name).is_err() {
        return Err(format!(
            "{} in it has a name that isn't UTF-8 text",
            entry.shown()
        ));
    }
    Ok((path, is_folder))
}

// ---------------------------------------------------------------------------
// Creating the files

const NO_FOLLOW: c_int = 0x0100;
const ONLY_FOLDER: c_int = 0x0010_0000;
const AT_FDCWD: c_int = -2;
const SYMLINK_NO_FOLLOW: c_int = 0x0020;

struct Archive<'a> {
    zip: &'a Path,
    data: &'a [u8],
    entries: Vec<Entry<'a>>,
    folder: &'a Path,
}

/// What to do next on a background thread.
enum Job<'a> {
    Create(&'a Item),
    Check(usize),
}

impl Archive<'_> {
    fn bad(&self, reason: impl std::fmt::Display) -> String {
        format!("Could not unzip {}: {reason}", self.zip.display())
    }

    fn path(&self, path: &[u8]) -> PathBuf {
        self.folder.join(OsStr::from_bytes(path))
    }

    /// Creates folders first, so that files can be written at the same time,
    /// on all of the Mac's cores. Then creates symlinks, so that nothing is
    /// ever written through one. Then sets the folders' details, from the
    /// deepest up. Their permissions come last, once nothing else can fail,
    /// because a folder may not allow changes inside it, and then the caller
    /// couldn't delete what's inside.
    fn extract(&self, plan: &Plan) -> Result<(), String> {
        for (path, _) in &plan.folders {
            self.create_folder(path)?;
        }

        let mut jobs: Vec<_> = plan
            .items
            .iter()
            .filter(|item| item.kind == Kind::File)
            .map(Job::Create)
            .collect();
        jobs.extend(plan.unused.iter().map(|&index| Job::Check(index)));
        jobs.extend(
            plan.folders
                .iter()
                .filter_map(|(_, folder)| folder.entry.map(Job::Check)),
        );
        let size = |job: &Job| match job {
            Job::Create(item) => self.entries[item.entry].compressed,
            Job::Check(index) => self.entries[*index].compressed,
        };
        // Starting the biggest files first keeps every core busy to the end.
        jobs.sort_by_key(|job| std::cmp::Reverse(size(job)));
        self.run_jobs(&jobs)?;

        let mut inflater = Inflater::new();
        for item in plan.items.iter().filter(|item| item.kind == Kind::Symlink) {
            self.create_symlink(item, &mut inflater)?;
        }
        for (path, folder) in plan.folders.iter().rev() {
            self.finish_folder(path, folder, &mut inflater)?;
        }
        let modes = plan.folders.iter().rev().filter_map(|(path, folder)| {
            let mode = self.entries[folder.entry?].permissions()?;
            Some((self.path(path), mode))
        });
        let mut changed: Vec<(PathBuf, u32)> = Vec::new();
        for (path, mode) in modes {
            if let Err(error) = set_folder_mode(&path, mode) {
                // Leave every folder so that the caller can delete it, from
                // the top down, so that each can be reached.
                for (done, mode) in changed.iter().rev() {
                    let _ = set_folder_mode(done, mode | 0o700);
                }
                return Err(format!("Could not change {}: {error}", path.display()));
            }
            changed.push((path, mode));
        }
        Ok(())
    }

    fn run_jobs(&self, jobs: &[Job]) -> Result<(), String> {
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let error = Mutex::new(None);
        let threads = thread::available_parallelism().map_or(1, |count| count.get());
        thread::scope(|scope| {
            for _ in 0..threads.min(jobs.len()) {
                scope.spawn(|| {
                    let mut inflater = Inflater::new();
                    while !stop.load(Ordering::Relaxed) {
                        let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        let result = match job {
                            Job::Create(item) => self.create_file(item, &mut inflater),
                            Job::Check(index) => self.read(*index, &mut inflater, &mut |_| Ok(())),
                        };
                        if let Err(message) = result {
                            stop.store(true, Ordering::Relaxed);
                            error
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert(message);
                        }
                    }
                });
            }
        });
        match error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(message) => Err(message),
            None => Ok(()),
        }
    }

    /// Creates a folder, or checks that one already there is a real folder.
    fn create_folder(&self, path: &[u8]) -> Result<(), String> {
        let full = self.path(path);
        match fs::create_dir(&full) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() != ErrorKind::AlreadyExists => {
                return Err(format!("Could not create {}: {error}", full.display()));
            }
            Err(_) => {}
        }
        match fs::symlink_metadata(&full) {
            Ok(metadata) if metadata.is_dir() => Ok(()),
            Ok(metadata) if metadata.is_symlink() => Err(self.bad(format_args!(
                "\"{}\" would be saved through a symlink",
                String::from_utf8_lossy(path)
            ))),
            Ok(_) => Err(self.bad(format_args!(
                "it has a folder and a file both named \"{}\" (names that differ only in \
                 upper and lower case are the same on this Mac)",
                String::from_utf8_lossy(path)
            ))),
            Err(error) => Err(format!("Could not create {}: {error}", full.display())),
        }
    }

    fn create_failed(&self, entry: &Entry, path: &Path, error: std::io::Error) -> String {
        if error.kind() == ErrorKind::AlreadyExists {
            self.bad(format_args!(
                "it has more than one {} (names that differ only in upper and lower case \
                 are the same on this Mac)",
                entry.shown()
            ))
        } else {
            format!("Could not create {}: {error}", path.display())
        }
    }

    fn create_file(&self, item: &Item, inflater: &mut Inflater) -> Result<(), String> {
        let entry = &self.entries[item.entry];
        let path = self.path(&item.path);
        let attributes = self.attributes(item.attributes, inflater)?;
        // Only the owner can read it until it's complete.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if entry.permissions().is_some() {
                0o600
            } else {
                0o666
            })
            .open(&path)
            .map_err(|error| self.create_failed(entry, &path, error))?;
        let failed = |error| format!("Could not save {}: {error}", path.display());
        self.read(item.entry, inflater, &mut |data| {
            file.write_all(data).map_err(failed)
        })?;
        set_attributes(&file, &attributes).map_err(failed)?;
        file.set_times(FileTimes::new().set_modified(entry.modified()))
            .map_err(failed)?;
        if let Some(mode) = entry.permissions() {
            file.set_permissions(Permissions::from_mode(mode))
                .map_err(failed)?;
        }
        Ok(())
    }

    fn create_symlink(&self, item: &Item, inflater: &mut Inflater) -> Result<(), String> {
        let entry = &self.entries[item.entry];
        let target = self.read_small(item.entry, 4096, inflater)?;
        if target.is_empty() || target.contains(&0) {
            return Err(self.bad(entry.damaged()));
        }
        let path = self.path(&item.path);
        symlink(OsStr::from_bytes(&target), &path)
            .map_err(|error| self.create_failed(entry, &path, error))
    }

    fn finish_folder(
        &self,
        path: &[u8],
        folder: &Folder,
        inflater: &mut Inflater,
    ) -> Result<(), String> {
        if folder.entry.is_none() && folder.attributes.is_none() {
            return Ok(());
        }
        let attributes = self.attributes(folder.attributes, inflater)?;
        let full = self.path(path);
        let failed = |error| format!("Could not change {}: {error}", full.display());
        let handle = OpenOptions::new()
            .read(true)
            .custom_flags(NO_FOLLOW | ONLY_FOLDER)
            .open(&full)
            .map_err(failed)?;
        set_attributes(&handle, &attributes).map_err(failed)?;
        if let Some(entry) = folder.entry.map(|index| &self.entries[index])
            && !folder.has_symlink
        {
            handle
                .set_times(FileTimes::new().set_modified(entry.modified()))
                .map_err(failed)?;
        }
        Ok(())
    }

    /// Reads the extended attributes in a `._` entry.
    fn attributes(
        &self,
        index: Option<usize>,
        inflater: &mut Inflater,
    ) -> Result<Vec<(CString, Vec<u8>)>, String> {
        let Some(index) = index else {
            return Ok(Vec::new());
        };
        let data = self.read_small(index, ATTRIBUTES_LIMIT as u64, inflater)?;
        apple_double(&data).ok_or_else(|| self.bad(self.entries[index].damaged()))
    }

    fn read_small(
        &self,
        index: usize,
        limit: u64,
        inflater: &mut Inflater,
    ) -> Result<Vec<u8>, String> {
        let entry = &self.entries[index];
        if entry.size > limit {
            return Err(self.bad(format_args!("{} in it is too big", entry.shown())));
        }
        let mut data = Vec::with_capacity(entry.size as usize);
        self.read(index, inflater, &mut |chunk| {
            data.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(data)
    }

    /// Decompresses an entry, giving its data to `save` in parts, then checks
    /// its size and checksum.
    fn read(
        &self,
        index: usize,
        inflater: &mut Inflater,
        save: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let entry = &self.entries[index];
        let input = &self.data[entry.start..entry.start + entry.compressed];
        let mut crc = !0;
        let mut size = 0;
        let mut output = |data: &[u8]| {
            size += data.len() as u64;
            if size > entry.size {
                return Err(self.bad(entry.damaged()));
            }
            crc = crc32(crc, data);
            save(data)
        };
        if entry.method == DEFLATED {
            inflater
                .inflate(input, &mut output)
                .map_err(|stop| match stop {
                    Stop::Damaged => self.bad(entry.damaged()),
                    Stop::Failed(message) => message,
                })?;
        } else {
            for chunk in input.chunks(CHUNK) {
                output(chunk)?;
            }
        }
        if size != entry.size {
            return Err(self.bad(entry.damaged()));
        }
        if !crc != entry.crc {
            return Err(self.bad(format_args!(
                "{} in it is damaged (its checksum doesn't match)",
                entry.shown()
            )));
        }
        Ok(())
    }
}

/// Sets a folder's permissions, without following a symlink.
fn set_folder_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: The path is a C string.
    let result = unsafe { fchmodat(AT_FDCWD, path.as_ptr(), mode as u16, SYMLINK_NO_FOLLOW) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_attributes(file: &File, attributes: &[(CString, Vec<u8>)]) -> std::io::Result<()> {
    for (name, value) in attributes {
        // SAFETY: The name is a C string, and the value is valid for its length.
        let result = unsafe {
            fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Extended attributes

/// The most that one `._` file can hold.
const ATTRIBUTES_LIMIT: usize = 64 << 20;

/// Reads the extended attributes from an AppleDouble file, the format of
/// `._` files. Returns None if it's damaged.
///
/// Its parts and its attributes are copied, so none may be listed twice or
/// share bytes with another. Otherwise a small file could fill the memory.
fn apple_double(data: &[u8]) -> Option<Vec<(CString, Vec<u8>)>> {
    let big_u16 = |at: usize| Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?));
    let big_u32 = |at: usize| {
        Some(u32::from_be_bytes(
            data.get(at..at.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    if big_u32(0)? != 0x0005_1607 || !matches!(big_u32(4)?, 0x0001_0000 | 0x0002_0000) {
        return None;
    }

    let mut parts = Vec::new();
    let mut ids = HashSet::new();
    for number in 0..usize::from(big_u16(24)?) {
        let at = 26 + number * 12;
        let (id, offset, length) = (big_u32(at)?, big_u32(at + 4)?, big_u32(at + 8)?);
        let range = offset as usize..(offset as usize).checked_add(length as usize)?;
        data.get(range.clone())?;
        if !ids.insert(id) {
            return None;
        }
        parts.push((id, range));
    }
    let mut ranges: Vec<_> = parts.iter().map(|(_, range)| range.clone()).collect();
    check_separate(&mut ranges)?;

    // What to copy. It's all checked before any is copied.
    let mut copies: Vec<(CString, Range<usize>)> = Vec::new();
    for (id, range) in parts {
        match id {
            // The resource fork, which old Mac apps used.
            2 if !range.is_empty() => copies.push((c"com.apple.ResourceFork".into(), range)),
            // Finder's details, then macOS adds the other extended attributes.
            9 => {
                let finder = range.start..range.start + 32;
                if finder.end > range.end {
                    return None;
                }
                if data[finder.clone()].iter().any(|&byte| byte != 0) {
                    copies.push((c"com.apple.FinderInfo".into(), finder));
                }
                let header = range.start + 34;
                if range.len() > 34 && data.get(header..header + 4) == Some(b"ATTR") {
                    read_attributes(data, range, &mut copies)?;
                }
            }
            _ => {}
        }
    }
    let total: usize = copies.iter().map(|(_, range)| range.len()).sum();
    if total > ATTRIBUTES_LIMIT {
        return None;
    }
    Some(
        copies
            .into_iter()
            .map(|(name, range)| (name, data[range].to_vec()))
            .collect(),
    )
}

/// Checks that no two of the ranges share any bytes.
fn check_separate(ranges: &mut [Range<usize>]) -> Option<()> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut end = 0;
    for range in ranges.iter().filter(|range| !range.is_empty()) {
        if range.start < end {
            return None;
        }
        end = range.end;
    }
    Some(())
}

/// Reads the extended attributes that macOS adds after Finder's details, in
/// `finder`, the part of the file that holds them. Each must have its own
/// name, and its value must be inside that part.
fn read_attributes(
    data: &[u8],
    finder: Range<usize>,
    copies: &mut Vec<(CString, Range<usize>)>,
) -> Option<()> {
    let big_u16 = |at: usize| {
        Some(u16::from_be_bytes(
            data.get(at..at.checked_add(2)?)?.try_into().ok()?,
        ))
    };
    let big_u32 = |at: usize| {
        Some(u32::from_be_bytes(
            data.get(at..at.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let header = finder.start + 34;
    let mut names = HashSet::new();
    let mut values = Vec::new();
    let mut at = header + 36;
    for _ in 0..big_u16(header + 34)? {
        let (offset, length) = (big_u32(at)? as usize, big_u32(at + 4)? as usize);
        let name_length = usize::from(*data.get(at + 10)?);
        let name = data.get(at + 11..at + 11 + name_length)?;
        let name = name.strip_suffix(&[0]).unwrap_or(name);
        let value = offset..offset.checked_add(length)?;
        if value.start < finder.start || value.end > finder.end || !names.insert(name) {
            return None;
        }
        values.push(value.clone());
        // macOS sets this one itself, for every file an app creates.
        if name != b"com.apple.provenance" {
            copies.push((
                CString::new(name).ok().filter(|name| !name.is_empty())?,
                value,
            ));
        }
        at = (at + 11 + name_length + 3) & !3;
    }
    check_separate(&mut values)
}

// ---------------------------------------------------------------------------
// CRC-32, the checksum that zips use

fn crc32(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: This Mac's processor has the CRC instructions.
        return unsafe { crc32_arm(crc, data) };
    }
    crc32_table(crc, data)
}

/// Apple Silicon has instructions for this checksum.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
fn crc32_arm(mut crc: u32, data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32b, __crc32d};
    let (chunks, rest) = data.as_chunks::<8>();
    for chunk in chunks {
        crc = __crc32d(crc, u64::from_le_bytes(*chunk));
    }
    for &byte in rest {
        crc = __crc32b(crc, byte);
    }
    crc
}

/// Intel Macs look up 8 bytes at a time in tables.
fn crc32_table(mut crc: u32, data: &[u8]) -> u32 {
    const TABLES: [[u32; 256]; 8] = {
        let mut tables = [[0; 256]; 8];
        let mut byte = 0;
        while byte < 256 {
            let mut value = byte as u32;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 1 == 0 {
                    value >> 1
                } else {
                    0xedb8_8320 ^ (value >> 1)
                };
                bit += 1;
            }
            tables[0][byte] = value;
            byte += 1;
        }
        let mut byte = 0;
        while byte < 256 {
            let mut table = 1;
            while table < 8 {
                let previous = tables[table - 1][byte];
                tables[table][byte] = (previous >> 8) ^ tables[0][(previous & 0xff) as usize];
                table += 1;
            }
            byte += 1;
        }
        tables
    };
    let t = &TABLES;
    let (chunks, rest) = data.as_chunks::<8>();
    for chunk in chunks {
        let a = crc ^ u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let b = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        crc = t[7][(a & 0xff) as usize]
            ^ t[6][((a >> 8) & 0xff) as usize]
            ^ t[5][((a >> 16) & 0xff) as usize]
            ^ t[4][(a >> 24) as usize]
            ^ t[3][(b & 0xff) as usize]
            ^ t[2][((b >> 8) & 0xff) as usize]
            ^ t[1][((b >> 16) & 0xff) as usize]
            ^ t[0][(b >> 24) as usize];
    }
    for &byte in rest {
        crc = t[0][((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

// ---------------------------------------------------------------------------
// DEFLATE

/// How far back DEFLATE can copy from.
const WINDOW: usize = 32 << 10;
/// How much to decompress before saving it.
const CHUNK: usize = 1 << 20;
/// Room for one more copy, of at most 258 bytes, plus 8 bytes that a fast
/// copy may write past its end.
const BUFFER: usize = WINDOW + CHUNK + 258 + 8;

/// Why decompressing stopped early.
enum Stop {
    Damaged,
    Failed(String),
}

impl From<String> for Stop {
    fn from(message: String) -> Self {
        Stop::Failed(message)
    }
}

// Each entry in a decoding table says what a code means. Bits 0-4: the
// length of the code. Bits 5-7: its kind. Bits 8-11: how many extra bits
// follow it. Bits 16-31: its value.
const LITERAL: u32 = 0 << 5;
const BASE: u32 = 1 << 5;
const END_OF_BLOCK: u32 = 2 << 5;
/// Longer codes continue in a second table. Bits 8-11 are how many more
/// bits to look up, and bits 16-31 where that table starts.
const SUBTABLE: u32 = 3 << 5;
const INVALID: u32 = 4 << 5;
const KIND: u32 = 7 << 5;

const LITERAL_BITS: u32 = 10;
const DISTANCE_BITS: u32 = 8;

const LENGTH_BASES: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DISTANCE_BASES: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// The order of the code lengths for the code lengths.
const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

fn literal_entry(symbol: usize) -> u32 {
    match symbol {
        0..=255 => LITERAL | (symbol as u32) << 16,
        256 => END_OF_BLOCK,
        257..=285 => {
            let index = symbol - 257;
            BASE | u32::from(LENGTH_EXTRA[index]) << 8 | u32::from(LENGTH_BASES[index]) << 16
        }
        _ => INVALID,
    }
}

fn distance_entry(symbol: usize) -> u32 {
    match symbol {
        0..30 => {
            BASE | u32::from(DISTANCE_EXTRA[symbol]) << 8 | u32::from(DISTANCE_BASES[symbol]) << 16
        }
        _ => INVALID,
    }
}

fn code_length_entry(symbol: usize) -> u32 {
    LITERAL | (symbol as u32) << 16
}

/// Builds a table for decoding Huffman codes of the given lengths, so one
/// lookup of the next `bits` bits finds a code.
///
/// Every possible code must mean something. Like zlib, the only exception
/// is for the codes of lengths and distances: there can be just one code, of
/// one bit, or none. The unused codes are invalid.
fn build_table(
    table: &mut Vec<u32>,
    lengths: &[u8],
    bits: u32,
    entry: fn(usize) -> u32,
    may_be_incomplete: bool,
) -> Result<(), Stop> {
    let mut count = [0u32; 16];
    for &length in lengths {
        count[usize::from(length)] += 1;
    }
    count[0] = 0;
    // Too many short codes can't all be told apart.
    let mut left = 1i64;
    for &number in &count[1..] {
        left = (left << 1) - i64::from(number);
        if left < 0 {
            return Err(Stop::Damaged);
        }
    }
    let longest = (1..16).rev().find(|&length| count[length] > 0).unwrap_or(0) as u32;
    if left > 0 && !(may_be_incomplete && longest <= 1) {
        return Err(Stop::Damaged);
    }
    let mut next = [0u32; 16];
    let mut code = 0;
    for length in 1..16 {
        code = (code + count[length - 1]) << 1;
        next[length] = code;
    }

    table.clear();
    table.resize(1 << bits, INVALID);
    let sub_bits = longest.saturating_sub(bits);
    for (symbol, &length) in lengths.iter().enumerate() {
        let length = u32::from(length);
        if length == 0 {
            continue;
        }
        let code = next[length as usize];
        next[length as usize] += 1;
        // DEFLATE reads codes from their first bit, which is the lowest bit
        // of the bits it reads.
        let reversed = (code.reverse_bits() >> (32 - length)) as usize;
        let value = entry(symbol);
        if length <= bits {
            for slot in (reversed..1 << bits).step_by(1 << length) {
                table[slot] = value | length;
            }
        } else {
            let first = reversed & ((1 << bits) - 1);
            if table[first] & KIND != SUBTABLE {
                let start = table.len();
                table.resize(start + (1 << sub_bits), INVALID);
                table[first] = SUBTABLE | bits | sub_bits << 8 | (start as u32) << 16;
            }
            let start = (table[first] >> 16) as usize;
            let rest = length - bits;
            for slot in ((reversed >> bits)..1 << sub_bits).step_by(1 << rest) {
                table[start + slot] = value | rest;
            }
        }
    }
    Ok(())
}

/// Reads the compressed data a few bits at a time, from the lowest bit of
/// each byte. Past the end, it reads zeros, and remembers that it did.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    bits: u64,
    count: u32,
    past_end: usize,
}

impl<'a> Bits<'a> {
    /// Makes sure at least 56 bits are ready.
    #[inline(always)]
    fn refill(&mut self) {
        if let Some(next) = self.data.get(self.at..self.at + 8) {
            let word = u64::from_le_bytes(next.try_into().unwrap_or_default());
            self.bits |= word << self.count;
            self.at += ((63 - self.count) >> 3) as usize;
            self.count |= 56;
        } else {
            self.refill_at_end();
        }
    }

    #[cold]
    fn refill_at_end(&mut self) {
        while self.count <= 56 {
            let byte = match self.data.get(self.at) {
                Some(&byte) => {
                    self.at += 1;
                    byte
                }
                None => {
                    self.past_end += 1;
                    0
                }
            };
            self.bits |= u64::from(byte) << self.count;
            self.count += 8;
        }
    }

    #[inline(always)]
    fn skip(&mut self, count: u32) {
        self.bits >>= count;
        self.count -= count;
    }

    #[inline(always)]
    fn take(&mut self, count: u32) -> u32 {
        let value = (self.bits & ((1 << count) - 1)) as u32;
        self.skip(count);
        value
    }

    /// Whether it has used any of the zeros past the end.
    fn used_past_end(&self) -> bool {
        self.past_end * 8 > self.count as usize
    }

    /// Skips to the next whole byte, then reads bytes directly.
    fn bytes(&mut self, length: usize) -> Option<&'a [u8]> {
        self.skip(self.count & 7);
        let unused = (self.count / 8) as usize;
        let from_data = unused.saturating_sub(self.past_end);
        self.past_end = self.past_end.saturating_sub(unused);
        self.at -= from_data;
        self.bits = 0;
        self.count = 0;
        if self.past_end > 0 {
            return None;
        }
        let bytes = self.data.get(self.at..self.at.checked_add(length)?)?;
        self.at += length;
        Some(bytes)
    }
}

/// Decompressed data, which is saved a chunk at a time. The last 32 KB stay
/// in the buffer, because later data can copy from them.
struct Output<'a> {
    buffer: &'a mut [u8],
    at: usize,
    unsaved: usize,
    save: &'a mut dyn FnMut(&[u8]) -> Result<(), String>,
}

impl Output<'_> {
    #[cold]
    fn save(&mut self) -> Result<(), Stop> {
        (self.save)(&self.buffer[self.unsaved..self.at])?;
        let keep = self.at.min(WINDOW);
        self.buffer.copy_within(self.at - keep..self.at, 0);
        self.at = keep;
        self.unsaved = keep;
        Ok(())
    }
}

/// Decompresses DEFLATE data. Keeps its buffers between files.
struct Inflater {
    buffer: Vec<u8>,
    literals: Vec<u32>,
    distances: Vec<u32>,
    code_lengths: Vec<u32>,
}

impl Inflater {
    fn new() -> Self {
        Self {
            buffer: vec![0; BUFFER],
            literals: Vec::new(),
            distances: Vec::new(),
            code_lengths: Vec::new(),
        }
    }

    fn inflate(
        &mut self,
        input: &[u8],
        save: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), Stop> {
        let mut bits = Bits {
            data: input,
            at: 0,
            bits: 0,
            count: 0,
            past_end: 0,
        };
        let mut output = Output {
            buffer: &mut self.buffer,
            at: 0,
            unsaved: 0,
            save,
        };
        loop {
            if bits.used_past_end() {
                return Err(Stop::Damaged);
            }
            bits.refill();
            let last = bits.take(1) == 1;
            match bits.take(2) {
                0 => copy_stored(&mut bits, &mut output)?,
                1 => {
                    let mut lengths = [0u8; 288];
                    lengths[..144].fill(8);
                    lengths[144..256].fill(9);
                    lengths[256..280].fill(7);
                    lengths[280..].fill(8);
                    build_table(
                        &mut self.literals,
                        &lengths,
                        LITERAL_BITS,
                        literal_entry,
                        false,
                    )?;
                    build_table(
                        &mut self.distances,
                        &[5; 32],
                        DISTANCE_BITS,
                        distance_entry,
                        false,
                    )?;
                    decode(&mut bits, &mut output, &self.literals, &self.distances)?;
                }
                2 => {
                    read_tables(
                        &mut bits,
                        &mut self.code_lengths,
                        &mut self.literals,
                        &mut self.distances,
                    )?;
                    decode(&mut bits, &mut output, &self.literals, &self.distances)?;
                }
                _ => return Err(Stop::Damaged),
            }
            if last {
                break;
            }
        }
        if bits.used_past_end() {
            return Err(Stop::Damaged);
        }
        (output.save)(&output.buffer[output.unsaved..output.at])?;
        Ok(())
    }
}

/// A block that isn't compressed.
fn copy_stored(bits: &mut Bits, output: &mut Output) -> Result<(), Stop> {
    let header = bits.bytes(4).ok_or(Stop::Damaged)?;
    let length = u16::from_le_bytes([header[0], header[1]]);
    if u16::from_le_bytes([header[2], header[3]]) != !length {
        return Err(Stop::Damaged);
    }
    let mut data = bits.bytes(length.into()).ok_or(Stop::Damaged)?;
    while !data.is_empty() {
        if output.at >= WINDOW + CHUNK {
            output.save()?;
        }
        let count = data.len().min(WINDOW + CHUNK - output.at);
        output.buffer[output.at..output.at + count].copy_from_slice(&data[..count]);
        output.at += count;
        data = &data[count..];
    }
    Ok(())
}

/// Reads the Huffman codes that a block brings with it.
fn read_tables(
    bits: &mut Bits,
    code_lengths: &mut Vec<u32>,
    literals: &mut Vec<u32>,
    distances: &mut Vec<u32>,
) -> Result<(), Stop> {
    let literal_count = bits.take(5) as usize + 257;
    let distance_count = bits.take(5) as usize + 1;
    let code_length_count = bits.take(4) as usize + 4;
    if literal_count > 286 || distance_count > 30 {
        return Err(Stop::Damaged);
    }
    let mut lengths = [0u8; 19];
    for &symbol in &CODE_LENGTH_ORDER[..code_length_count] {
        bits.refill();
        lengths[symbol] = bits.take(3) as u8;
    }
    build_table(code_lengths, &lengths, 7, code_length_entry, false)?;

    let total = literal_count + distance_count;
    let mut lengths = [0u8; 286 + 30];
    let mut at = 0;
    while at < total {
        bits.refill();
        let entry = code_lengths[(bits.bits & 127) as usize];
        if entry & KIND != LITERAL {
            return Err(Stop::Damaged);
        }
        bits.skip(entry & 31);
        let (length, repeat) = match entry >> 16 {
            length @ 0..=15 => (length as u8, 1),
            16 if at > 0 => (lengths[at - 1], 3 + bits.take(2) as usize),
            17 => (0, 3 + bits.take(3) as usize),
            18 => (0, 11 + bits.take(7) as usize),
            _ => return Err(Stop::Damaged),
        };
        if at + repeat > total {
            return Err(Stop::Damaged);
        }
        lengths[at..at + repeat].fill(length);
        at += repeat;
    }
    if lengths[256] == 0 {
        return Err(Stop::Damaged);
    }
    build_table(
        literals,
        &lengths[..literal_count],
        LITERAL_BITS,
        literal_entry,
        true,
    )?;
    build_table(
        distances,
        &lengths[literal_count..total],
        DISTANCE_BITS,
        distance_entry,
        true,
    )
}

#[inline(always)]
fn look_up(table: &[u32], bits: &mut Bits, first_bits: u32) -> u32 {
    let mut entry = table[(bits.bits & ((1 << first_bits) - 1)) as usize];
    if entry & KIND == SUBTABLE {
        bits.skip(first_bits);
        let more = (entry >> 8) & 15;
        entry = table[(entry >> 16) as usize + (bits.bits & ((1 << more) - 1)) as usize];
    }
    bits.skip(entry & 31);
    entry
}

/// Decodes a compressed block: bytes, and copies of earlier data.
fn decode(
    bits: &mut Bits,
    output: &mut Output,
    literals: &[u32],
    distances: &[u32],
) -> Result<(), Stop> {
    loop {
        if output.at >= WINDOW + CHUNK {
            // Past the end, the data reads as zeros, which can keep copying.
            // So stop before saving anything made from them.
            if bits.used_past_end() {
                return Err(Stop::Damaged);
            }
            output.save()?;
        }
        // The longest code, with its distance, is 48 bits.
        bits.refill();
        let entry = look_up(literals, bits, LITERAL_BITS);
        match entry & KIND {
            LITERAL => {
                output.buffer[output.at] = (entry >> 16) as u8;
                output.at += 1;
            }
            BASE => {
                let length = (entry >> 16) as usize + bits.take((entry >> 8) & 15) as usize;
                let entry = look_up(distances, bits, DISTANCE_BITS);
                if entry & KIND != BASE {
                    return Err(Stop::Damaged);
                }
                let distance = (entry >> 16) as usize + bits.take((entry >> 8) & 15) as usize;
                if distance > output.at {
                    return Err(Stop::Damaged);
                }
                copy_match(output.buffer, output.at, distance, length);
                output.at += length;
            }
            END_OF_BLOCK => return Ok(()),
            _ => return Err(Stop::Damaged),
        }
    }
}

/// Copies `length` bytes from `distance` back. The copy can overlap itself,
/// which repeats the data.
#[inline(always)]
fn copy_match(buffer: &mut [u8], at: usize, distance: usize, length: usize) {
    let from = at - distance;
    if distance >= 8 {
        // 8 bytes at a time. Each read is of bytes already written.
        let mut done = 0;
        while done < length {
            let chunk: [u8; 8] = buffer[from + done..from + done + 8]
                .try_into()
                .unwrap_or_default();
            buffer[at + done..at + done + 8].copy_from_slice(&chunk);
            done += 8;
        }
    } else if distance == 1 {
        let byte = buffer[from];
        buffer[at..at + length].fill(byte);
    } else {
        for offset in 0..length {
            buffer[at + offset] = buffer[from + offset];
        }
    }
}
