//! Asks macOS itself for what its command-line tools would tell us, such as
//! `sysctl`, `pgrep`, `open`, `plutil`, `codesign` and `spctl`. Starting those
//! tools is slower, and their output is harder to rely on.

use std::ffi::{CString, OsStr, OsString, c_char, c_int, c_void};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;
use std::{env, io, ptr, thread};

use crate::objc::{
    CFRelease, Id, autoreleasepool, class, error_text, file_url, is_kind, path_string, string,
    to_string, wait_for_completion,
};
use crate::send;

unsafe extern "C" {
    // Declared the same way as in launcher.rs, which Rust requires.
    fn sysctl(
        name: *const c_int,
        length: u32,
        old: *mut u8,
        old_length: *mut usize,
        new: *const u8,
        new_length: usize,
    ) -> c_int;
    fn sysctlbyname(
        name: *const c_char,
        old: *mut c_void,
        old_length: *mut usize,
        new: *const c_void,
        new_length: usize,
    ) -> c_int;
    fn proc_listallpids(buffer: *mut c_void, size: c_int) -> c_int;
    fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, size: c_int)
    -> c_int;
    fn kqueue() -> c_int;
    fn kevent(
        queue: c_int,
        changes: *const Event,
        change_count: c_int,
        events: *mut Event,
        event_count: c_int,
        timeout: *const c_void,
    ) -> c_int;
    fn posix_spawn(
        pid: *mut c_int,
        path: *const c_char,
        actions: *const *mut c_void,
        attributes: *const *mut c_void,
        arguments: *const *const c_char,
        environment: *const *const c_char,
    ) -> c_int;
    fn posix_spawnattr_init(attributes: *mut *mut c_void) -> c_int;
    fn posix_spawnattr_destroy(attributes: *mut *mut c_void) -> c_int;
    fn posix_spawnattr_setflags(attributes: *mut *mut c_void, flags: i16) -> c_int;
    fn posix_spawnattr_setpgroup(attributes: *mut *mut c_void, group: c_int) -> c_int;
    fn posix_spawnattr_setsigmask(attributes: *mut *mut c_void, signals: *const u32) -> c_int;
    fn posix_spawnattr_setsigdefault(attributes: *mut *mut c_void, signals: *const u32) -> c_int;
    fn posix_spawn_file_actions_init(actions: *mut *mut c_void) -> c_int;
    fn posix_spawn_file_actions_destroy(actions: *mut *mut c_void) -> c_int;
    fn posix_spawn_file_actions_adddup2(actions: *mut *mut c_void, from: c_int, to: c_int)
    -> c_int;
    /// Private, but used by Chromium and LLDB. The new program is then
    /// responsible for itself when macOS asks the user for permission.
    fn responsibility_spawnattrs_setdisclaim(
        attributes: *mut *mut c_void,
        disclaim: c_int,
    ) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn kill(pid: c_int, signal: c_int) -> c_int;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFGetTypeID(object: Id) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFNumberIsFloatType(number: Id) -> bool;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(kind: Id, level: u32, name: Id, id: *mut u32) -> c_int;
    fn IOPMAssertionRelease(id: u32) -> c_int;
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecStaticCodeCreateWithPath(path: Id, flags: u32, code: *mut Id) -> i32;
    fn SecRequirementCreateWithStringAndErrors(
        text: Id,
        flags: u32,
        errors: *mut Id,
        requirement: *mut Id,
    ) -> i32;
    fn SecStaticCodeCheckValidityWithErrors(
        code: Id,
        flags: u32,
        requirement: Id,
        errors: *mut Id,
    ) -> i32;
    fn SecCopyErrorMessageString(status: i32, reserved: *mut c_void) -> Id;
    fn SecAssessmentCreate(path: Id, flags: u64, context: Id, errors: *mut Id) -> Id;
    fn SecAssessmentCopyResult(assessment: Id, flags: u64, errors: *mut Id) -> Id;
    static kSecAssessmentContextKeyOperation: Id;
    static kSecAssessmentOperationTypeExecute: Id;
    static kSecAssessmentAssessmentVerdict: Id;
    static kSecAssessmentAssessmentAuthority: Id;
    static kSecAssessmentAssessmentSource: Id;
}

// ---- This Mac ----

/// A sysctl setting's raw value, or `None` if this Mac doesn't have it.
fn sysctl_value(name: &str) -> Option<Vec<u8>> {
    let name = CString::new(name).ok()?;
    let mut length = 0;
    // SAFETY: this only asks for the length. Nothing is changed.
    let found =
        unsafe { sysctlbyname(name.as_ptr(), ptr::null_mut(), &mut length, ptr::null(), 0) };
    if found != 0 {
        return None;
    }
    let mut value = vec![0u8; length];
    // SAFETY: the buffer and its length match, and nothing new is set.
    let read = unsafe {
        sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &mut length,
            ptr::null(),
            0,
        )
    };
    (read == 0).then(|| {
        value.truncate(length);
        value
    })
}

/// Whether this Mac has Apple Silicon, instead of an Intel processor. This is
/// true even for an Intel program running with Rosetta. Like `sysctl -n
/// hw.optional.arm64`.
pub fn apple_silicon() -> bool {
    sysctl_value("hw.optional.arm64")
        .and_then(|value| value.try_into().ok())
        .is_some_and(|value: [u8; 4]| i32::from_ne_bytes(value) == 1)
}

/// This Mac's macOS version, such as "26.6.2", like `sw_vers -productVersion`.
pub fn macos_version() -> Option<String> {
    let value = sysctl_value("kern.osproductversion")?;
    let text = value.split(|&byte| byte == 0).next()?;
    let text = String::from_utf8(text.to_vec()).ok()?;
    (!text.is_empty()).then_some(text)
}

/// Whether Low Power Mode is on, as `pmset -g` shows with "lowpowermode 1",
/// or "powermode 1" on Macs that have more than one setting.
pub fn low_power_mode() -> bool {
    autoreleasepool(|| unsafe {
        let info = send!(class("NSProcessInfo"), "processInfo");
        let method = crate::objc::selector("isLowPowerModeEnabled");
        send!(info, "respondsToSelector:", method => Id; bool)
            && send!(info, "isLowPowerModeEnabled"; bool)
    })
}

// ---- Processes ----

/// A program that's running, like a line of `ps`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: i32,
    /// The real user ID, which `pgrep -U` checks.
    pub uid: u32,
    /// The executable's file name. macOS keeps only its first 16 bytes. This
    /// is what `pgrep -x` checks.
    pub name: String,
    /// Starts with the name it was started as. Empty if macOS doesn't show
    /// them, which it does for other users' programs.
    pub arguments: Vec<OsString>,
    /// Each is "NAME=value". Empty if macOS doesn't show them, which it does
    /// for other users' programs and for macOS's own.
    pub environment: Vec<OsString>,
}

impl Process {
    /// The arguments separated by spaces, which `pgrep -f` checks.
    pub fn command_line(&self) -> OsString {
        let mut line = OsString::new();
        for (index, argument) in self.arguments.iter().enumerate() {
            if index > 0 {
                line.push(" ");
            }
            line.push(argument);
        }
        line
    }
}

#[repr(C)]
#[derive(Default)]
struct ShortInfo {
    pid: u32,
    parent: u32,
    group: u32,
    status: u32,
    name: [u8; 16],
    flags: u32,
    uid: u32,
    gid: u32,
    real_uid: u32,
    real_gid: u32,
    saved_uid: u32,
    saved_gid: u32,
    reserved: u32,
}

const PROC_PIDT_SHORTBSDINFO: c_int = 13;

/// Every program running on this Mac, including other users' programs.
pub fn processes() -> Vec<Process> {
    let mut buffer = arguments_buffer();
    all_pids()
        .into_iter()
        .filter_map(|pid| read_process(pid, &mut buffer))
        .collect()
}

/// One program, if it's running.
pub fn process(pid: i32) -> Option<Process> {
    read_process(pid, &mut arguments_buffer())
}

fn all_pids() -> Vec<c_int> {
    loop {
        // SAFETY: with no buffer, this only counts the programs.
        let count = unsafe { proc_listallpids(ptr::null_mut(), 0) };
        if count <= 0 {
            return Vec::new();
        }
        // Leave room for programs that start in the meantime.
        let mut pids = vec![0 as c_int; count as usize + 64];
        let size = (pids.len() * size_of::<c_int>()) as c_int;
        // SAFETY: the size is the buffer's size in bytes.
        let found = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), size) };
        if found < 0 {
            return Vec::new();
        }
        if (found as usize) < pids.len() {
            pids.truncate(found as usize);
            return pids;
        }
    }
}

/// Big enough for any program's arguments and environment. macOS refuses a
/// bigger one.
fn arguments_buffer() -> Vec<u8> {
    let most = sysctl_value("kern.argmax")
        .and_then(|value| value.try_into().ok())
        .map_or(0, |value: [u8; 4]| i32::from_ne_bytes(value));
    vec![0; if most > 0 { most as usize } else { 256 * 1024 }]
}

fn read_process(pid: c_int, buffer: &mut [u8]) -> Option<Process> {
    let mut info = ShortInfo::default();
    let size = size_of::<ShortInfo>() as c_int;
    // SAFETY: the buffer is a ShortInfo, the type this flavor fills in.
    let filled =
        unsafe { proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, (&raw mut info).cast(), size) };
    if filled != size {
        return None;
    }
    let name = info
        .name
        .split(|&byte| byte == 0)
        .next()
        .unwrap_or_default();
    let (arguments, environment) = arguments_and_environment(pid, buffer);
    Some(Process {
        pid,
        uid: info.real_uid,
        name: String::from_utf8_lossy(name).into_owned(),
        arguments,
        environment,
    })
}

fn arguments_and_environment(pid: c_int, buffer: &mut [u8]) -> (Vec<OsString>, Vec<OsString>) {
    const CTL_KERN: c_int = 1;
    const KERN_PROCARGS2: c_int = 49;
    let name = [CTL_KERN, KERN_PROCARGS2, pid];
    let mut length = buffer.len();
    // SAFETY: the buffer and its length match, and nothing new is set.
    let result = unsafe {
        sysctl(
            name.as_ptr(),
            3,
            buffer.as_mut_ptr(),
            &mut length,
            ptr::null(),
            0,
        )
    };
    if result != 0 {
        return (Vec::new(), Vec::new());
    }
    read_arguments_and_environment(&buffer[..length])
}

/// Reads what KERN_PROCARGS2 gives: the number of arguments, the program's
/// path, then the arguments and the environment, each ending with a NUL. The
/// path can have extra NULs after it.
///
/// Wine changes its process's arguments to the Windows program's by moving
/// them along and filling the rest with NULs, so the arguments can also have
/// extra NULs after them.
pub fn read_arguments_and_environment(data: &[u8]) -> (Vec<OsString>, Vec<OsString>) {
    let Some(count) = data.first_chunk::<4>() else {
        return (Vec::new(), Vec::new());
    };
    let count = i32::from_ne_bytes(*count);
    let mut items = data[4..].split(|&byte| byte == 0);
    let _path = items.next();
    let mut items = items.skip_while(|item| item.is_empty());
    let text = |item: &[u8]| OsString::from_vec(item.to_vec());
    let arguments = (&mut items).take(count.max(0) as usize).map(text).collect();
    // The environment ends at the first empty item after it starts. macOS's
    // own details come after that, and aren't part of it.
    let environment = items
        .skip_while(|item| item.is_empty())
        .take_while(|item| !item.is_empty())
        .map(text)
        .collect();
    (arguments, environment)
}

// ---- Keeping the Mac awake ----

#[repr(C)]
struct Event {
    ident: usize,
    filter: i16,
    flags: u16,
    fflags: u32,
    data: isize,
    udata: *mut c_void,
}

const EVFILT_PROC: i16 = -5;
const EV_ADD: u16 = 0x1;
const EV_ONESHOT: u16 = 0x10;
const NOTE_EXIT: u32 = 0x8000_0000;

/// What `pmset -g assertions` shows as the reason.
const AWAKE_REASON: &str = "justOnMac is keeping the Mac awake while the game is open";

/// Keeps the display and the Mac from going to sleep until the program `pid`
/// closes, like `caffeinate -d -i -w pid`. Unlike `caffeinate`, it also stops
/// when this program closes.
pub fn keep_awake(pid: i32) -> Result<(), String> {
    let cant = |error: io::Error| format!("Could not keep the Mac awake: {error}");
    // SAFETY: kqueue takes no arguments. The result is checked before use.
    let queue = unsafe { kqueue() };
    if queue < 0 {
        return Err(cant(io::Error::last_os_error()));
    }
    // SAFETY: the number is a new file descriptor that nothing else owns.
    let queue = unsafe { OwnedFd::from_raw_fd(queue) };
    let watch = Event {
        ident: pid as usize,
        filter: EVFILT_PROC,
        flags: EV_ADD | EV_ONESHOT,
        fflags: NOTE_EXIT,
        data: 0,
        udata: ptr::null_mut(),
    };
    // SAFETY: one change, and no events to return.
    let watched = unsafe {
        kevent(
            queue.as_raw_fd(),
            &watch,
            1,
            ptr::null_mut(),
            0,
            ptr::null(),
        )
    };
    if watched != 0 {
        return Err(cant(io::Error::last_os_error()));
    }
    let mut assertions = Vec::new();
    for kind in ["PreventUserIdleDisplaySleep", "PreventUserIdleSystemSleep"] {
        let mut id = 0;
        // SAFETY: both strings are NSStrings, which are also CFStrings.
        let made = autoreleasepool(|| unsafe {
            IOPMAssertionCreateWithName(string(kind), 255, string(AWAKE_REASON), &mut id)
        });
        if made != 0 {
            release_assertions(&assertions);
            return Err(format!("Could not keep the Mac awake. Error {made:#x}."));
        }
        assertions.push(id);
    }
    thread::spawn(move || {
        let mut event = Event {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        };
        loop {
            // SAFETY: room for one event, and no changes.
            let found = unsafe {
                kevent(
                    queue.as_raw_fd(),
                    ptr::null(),
                    0,
                    &mut event,
                    1,
                    ptr::null(),
                )
            };
            if found >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        release_assertions(&assertions);
    });
    Ok(())
}

fn release_assertions(assertions: &[u32]) {
    for &id in assertions {
        // SAFETY: each one was made by IOPMAssertionCreateWithName.
        unsafe { IOPMAssertionRelease(id) };
    }
}

// ---- Opening ----

/// How long to wait for macOS to say whether something opened.
const OPEN_TIMEOUT: Duration = Duration::from_secs(120);

/// Opens a link, like `open [-g] [-a app] url`. `app` is the path of the app
/// to open it with, or `None` for the app macOS chooses. In the background,
/// the app doesn't come to the front.
pub fn open_url(url: &str, app: Option<&Path>, in_background: bool) -> Result<(), String> {
    autoreleasepool(|| unsafe {
        let link = send!(class("NSURL"), "URLWithString:", string(url) => Id);
        if link.is_null() || send!(link, "scheme").is_null() {
            return Err(format!("{url} is not a valid link."));
        }
        let workspace = send!(class("NSWorkspace"), "sharedWorkspace");
        let settings = send!(class("NSWorkspaceOpenConfiguration"), "configuration");
        send!(settings, "setActivates:", !in_background => bool; ());
        // If nothing can open it, say so in the result instead of asking the
        // user in a macOS dialog.
        send!(settings, "setPromptsUserIfNeeded:", false => bool; ());
        let outcome = wait_for_completion(OPEN_TIMEOUT, |handler| match app {
            Some(app) => {
                let links = send!(class("NSArray"), "arrayWithObject:", link => Id);
                send!(workspace, "openURLs:withApplicationAtURL:configuration:completionHandler:",
                    links => Id, file_url(app) => Id, settings => Id, handler => Id; ());
            }
            None => send!(workspace, "openURL:configuration:completionHandler:",
                link => Id, settings => Id, handler => Id; ()),
        });
        outcome.unwrap_or_else(|| Err(format!("macOS did not open {url} in time.")))
    })
}

// ---- Property lists ----

/// One value from a property list file, binary or XML, like `plutil -extract
/// key raw path` without its last newline. Keys inside dictionaries and arrays
/// are separated by dots, such as "LSEnvironment.DYLD_INSERT_LIBRARIES" or
/// "list.0". A dot in a key is written "\.". Like plutil, a dictionary gives
/// its keys sorted on separate lines, and an array gives its length.
pub fn plist_string(path: &Path, key: &str) -> Option<String> {
    autoreleasepool(|| unsafe {
        let data = send!(class("NSData"), "dataWithContentsOfFile:", path_string(path) => Id);
        if data.is_null() {
            return None;
        }
        let mut value = send!(class("NSPropertyListSerialization"),
            "propertyListWithData:options:format:error:",
            data => Id, 0 => usize, ptr::null_mut() => *mut usize, ptr::null_mut() => *mut Id);
        for part in key_path(key) {
            value = if is_kind(value, "NSDictionary") {
                send!(value, "objectForKey:", string(&part) => Id)
            } else if is_kind(value, "NSArray") {
                let index: usize = part.parse().ok()?;
                if index >= send!(value, "count"; usize) {
                    return None;
                }
                send!(value, "objectAtIndex:", index => usize)
            } else {
                return None;
            };
        }
        describe(value)
    })
}

fn key_path(key: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut characters = key.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => parts.last_mut().unwrap().extend(characters.next()),
            '.' => parts.push(String::new()),
            _ => parts.last_mut().unwrap().push(character),
        }
    }
    parts
}

/// # Safety
/// `value` must be nil or a property list value.
unsafe fn describe(value: Id) -> Option<String> {
    unsafe {
        if is_kind(value, "NSString") {
            to_string(value)
        } else if is_kind(value, "NSNumber") {
            if CFGetTypeID(value) == CFBooleanGetTypeID() {
                Some(send!(value, "boolValue"; bool).to_string())
            } else if CFNumberIsFloatType(value) {
                Some(format!("{:.6}", send!(value, "doubleValue"; f64)))
            } else {
                to_string(send!(value, "stringValue"))
            }
        } else if is_kind(value, "NSDate") {
            let format = send!(send!(class("NSISO8601DateFormatter"), "new"), "autorelease");
            to_string(send!(format, "stringFromDate:", value => Id))
        } else if is_kind(value, "NSData") {
            to_string(send!(value, "base64EncodedStringWithOptions:", 0 => usize))
        } else if is_kind(value, "NSArray") {
            Some(send!(value, "count"; usize).to_string())
        } else if is_kind(value, "NSDictionary") {
            let keys = send!(send!(value, "allKeys"), "sortedArrayUsingSelector:",
                crate::objc::selector("compare:") => Id);
            let keys: Vec<String> = (0..send!(keys, "count"; usize))
                .map(|index| describe(send!(keys, "objectAtIndex:", index => usize)))
                .collect::<Option<_>>()?;
            Some(keys.join("\n"))
        } else {
            None
        }
    }
}

// ---- Security checks ----

const CHECK_ALL_ARCHITECTURES: u32 = 1 << 0;
const CHECK_NESTED_CODE: u32 = 1 << 3;
const STRICT_VALIDATE: u32 = 1 << 4;
const RESTRICT_SYMLINKS: u32 = 1 << 7;
const RESTRICT_SIDEBAND_DATA: u32 = 1 << 9;

/// What a Security framework error number means.
fn security_error(status: i32) -> String {
    autoreleasepool(|| unsafe {
        let text = SecCopyErrorMessageString(status, ptr::null_mut());
        let message = to_string(text);
        if !text.is_null() {
            CFRelease(text);
        }
        message.unwrap_or_else(|| format!("Error {status}."))
    })
}

/// Checks that `path` is signed and unmodified, like `codesign --verify
/// [--deep --strict] [-R=requirement] path`. The requirement uses Apple's
/// requirement language, such as `anchor apple`, with or without the "=" that
/// codesign needs. `deep_strict` also checks the code inside an app, and checks
/// more strictly.
pub fn check_signature(
    path: &Path,
    requirement: Option<&str>,
    deep_strict: bool,
) -> Result<(), String> {
    // codesign always checks every processor's part of a program, strictly.
    // Its --strict also checks where links point, and for extra file data.
    let mut flags = CHECK_ALL_ARCHITECTURES | STRICT_VALIDATE;
    if deep_strict {
        flags |= CHECK_NESTED_CODE | RESTRICT_SYMLINKS | RESTRICT_SIDEBAND_DATA;
    }
    let failed = |status| Err(format!("{}: {}", path.display(), security_error(status)));
    autoreleasepool(|| unsafe {
        let mut code = ptr::null_mut();
        let status = SecStaticCodeCreateWithPath(file_url(path), 0, &mut code);
        if status != 0 {
            return failed(status);
        }
        let mut rule = ptr::null_mut();
        if let Some(text) = requirement {
            let text = text.strip_prefix('=').unwrap_or(text);
            let status = SecRequirementCreateWithStringAndErrors(
                string(text),
                0,
                ptr::null_mut(),
                &mut rule,
            );
            if status != 0 {
                CFRelease(code);
                return Err(format!(
                    "The signature requirement is invalid: {}",
                    security_error(status)
                ));
            }
        }
        let status = SecStaticCodeCheckValidityWithErrors(code, flags, rule, ptr::null_mut());
        CFRelease(code);
        if !rule.is_null() {
            CFRelease(rule);
        }
        match status {
            0 => Ok(()),
            _ => failed(status),
        }
    })
}

/// Checks that macOS's Gatekeeper allows the app to open, like `spctl --assess
/// --type execute app`.
pub fn gatekeeper_allows(app: &Path) -> Result<(), String> {
    let rejected = |reason: String| Err(format!("{}: rejected ({reason})", app.display()));
    autoreleasepool(|| unsafe {
        let context = send!(class("NSDictionary"), "dictionaryWithObject:forKey:",
            kSecAssessmentOperationTypeExecute => Id, kSecAssessmentContextKeyOperation => Id);
        let mut error = ptr::null_mut();
        let assessment = SecAssessmentCreate(file_url(app), 0, context, &mut error);
        if assessment.is_null() {
            let reason = error_text(error);
            if !error.is_null() {
                CFRelease(error);
            }
            return rejected(reason);
        }
        let result = SecAssessmentCopyResult(assessment, 0, &mut error);
        CFRelease(assessment);
        if result.is_null() {
            let reason = error_text(error);
            if !error.is_null() {
                CFRelease(error);
            }
            return rejected(reason);
        }
        let verdict = send!(result, "objectForKey:", kSecAssessmentAssessmentVerdict => Id);
        let allowed = is_kind(verdict, "NSNumber") && send!(verdict, "boolValue"; bool);
        let authority = send!(result, "objectForKey:", kSecAssessmentAssessmentAuthority => Id);
        let source = match is_kind(authority, "NSDictionary") {
            true => {
                to_string(send!(authority, "objectForKey:", kSecAssessmentAssessmentSource => Id))
            }
            false => None,
        };
        CFRelease(result);
        match allowed {
            true => Ok(()),
            false => rejected(source.unwrap_or_else(|| "no reason given".into())),
        }
    })
}

// ---- Starting apps ----

/// An app that `spawn_app` started.
#[derive(Debug)]
pub struct AppProcess {
    pid: c_int,
    status: Option<ExitStatus>,
}

const WNOHANG: c_int = 1;
const SIGKILL: c_int = 9;

impl AppProcess {
    pub fn id(&self) -> u32 {
        self.pid as u32
    }

    /// The app's exit status, or `None` if it's still running.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_with(WNOHANG)
    }

    /// Waits for the app to close.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.wait_with(0)? {
                return Ok(status);
            }
        }
    }

    /// Closes the app straight away.
    pub fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // SAFETY: the process is our own child, which hasn't been waited for,
        // so its number can't have been reused.
        match unsafe { kill(self.pid, SIGKILL) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn wait_with(&mut self, options: c_int) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let mut status = 0;
        // SAFETY: this only waits for our own child.
        match unsafe { waitpid(self.pid, &mut status, options) } {
            0 => Ok(None),
            pid if pid == self.pid => {
                self.status = Some(ExitStatus::from_raw(status));
                Ok(self.status)
            }
            _ => match io::Error::last_os_error() {
                error if error.kind() == io::ErrorKind::Interrupted => Ok(None),
                error => Err(error),
            },
        }
    }
}

/// The program inside an app.
fn app_executable(app: &Path) -> Option<PathBuf> {
    autoreleasepool(|| unsafe {
        let bundle = send!(class("NSBundle"), "bundleWithPath:", path_string(app) => Id);
        if bundle.is_null() {
            return None;
        }
        let path = send!(bundle, "executablePath");
        if path.is_null() {
            return None;
        }
        let bytes = send!(path, "fileSystemRepresentation"; *const c_char);
        (!bytes.is_null()).then(|| {
            PathBuf::from(OsStr::from_bytes(
                std::ffi::CStr::from_ptr(bytes).to_bytes(),
            ))
        })
    })
}

fn c_text(text: &OsStr) -> Result<CString, String> {
    CString::new(text.as_bytes()).map_err(|_| format!("{text:?} contains a NUL."))
}

/// Starts an app's program with `args`, writing what it prints to the two
/// files, like `open -W -n -g --stdout stdout_file --stderr stderr_file app
/// --args args...`. macOS then asks the user for permissions for the app, not
/// for this program or Terminal. Unlike `open`, it reports the app's own exit
/// status, and the app gets this program's environment and folder. The files
/// are added to, not replaced.
pub fn spawn_app<A: AsRef<OsStr>>(
    app: &Path,
    args: &[A],
    stdout_file: &Path,
    stderr_file: &Path,
) -> Result<AppProcess, String> {
    let executable = app_executable(app)
        .ok_or_else(|| format!("{} is not an app that can be opened.", app.display()))?;
    let append = |path: &Path| {
        File::options()
            .append(true)
            .create(true)
            .open(path)
            .map_err(|error| format!("Could not open {}: {error}", path.display()))
    };
    let input =
        File::open("/dev/null").map_err(|error| format!("Could not open /dev/null: {error}"))?;
    let (output, errors) = (append(stdout_file)?, append(stderr_file)?);

    let program = c_text(executable.as_os_str())?;
    let mut arguments = vec![program.clone()];
    for arg in args {
        arguments.push(c_text(arg.as_ref())?);
    }
    let mut environment = Vec::new();
    for (name, value) in env::vars_os() {
        let mut item = name;
        item.push("=");
        item.push(value);
        environment.push(c_text(&item)?);
    }
    let pointers = |texts: &[CString]| {
        let mut pointers: Vec<*const c_char> = texts.iter().map(|text| text.as_ptr()).collect();
        pointers.push(ptr::null());
        pointers
    };
    let (arguments, environment) = (pointers(&arguments), pointers(&environment));

    const POSIX_SPAWN_SETPGROUP: i16 = 0x2;
    const POSIX_SPAWN_SETSIGDEF: i16 = 0x4;
    const POSIX_SPAWN_SETSIGMASK: i16 = 0x8;
    const POSIX_SPAWN_CLOEXEC_DEFAULT: i16 = 0x4000;
    const SIGPIPE: u32 = 13;
    let mut pid = 0;
    // SAFETY: the attributes and actions are made and destroyed here, and
    // every pointer lives until posix_spawn returns.
    let result = unsafe {
        let mut attributes = ptr::null_mut();
        let mut actions = ptr::null_mut();
        posix_spawnattr_init(&mut attributes);
        posix_spawn_file_actions_init(&mut actions);
        // Its own process group, so pressing Control-C in Terminal doesn't
        // close it, and only the files below are passed on.
        let flags = POSIX_SPAWN_SETPGROUP
            | POSIX_SPAWN_SETSIGDEF
            | POSIX_SPAWN_SETSIGMASK
            | POSIX_SPAWN_CLOEXEC_DEFAULT;
        // Rust ignores SIGPIPE, which programs would otherwise inherit.
        let (no_signals, sigpipe) = (0u32, 1u32 << (SIGPIPE - 1));
        let set = [
            posix_spawnattr_setflags(&mut attributes, flags),
            posix_spawnattr_setpgroup(&mut attributes, 0),
            posix_spawnattr_setsigmask(&mut attributes, &no_signals),
            posix_spawnattr_setsigdefault(&mut attributes, &sigpipe),
            responsibility_spawnattrs_setdisclaim(&mut attributes, 1),
            posix_spawn_file_actions_adddup2(&mut actions, input.as_raw_fd(), 0),
            posix_spawn_file_actions_adddup2(&mut actions, output.as_raw_fd(), 1),
            posix_spawn_file_actions_adddup2(&mut actions, errors.as_raw_fd(), 2),
        ];
        let result = match set.into_iter().find(|&result| result != 0) {
            Some(error) => error,
            None => posix_spawn(
                &mut pid,
                program.as_ptr(),
                &actions,
                &attributes,
                arguments.as_ptr(),
                environment.as_ptr(),
            ),
        };
        posix_spawn_file_actions_destroy(&mut actions);
        posix_spawnattr_destroy(&mut attributes);
        result
    };
    match result {
        0 => Ok(AppProcess { pid, status: None }),
        error => Err(format!(
            "Could not open {}: {}",
            app.display(),
            io::Error::from_raw_os_error(error)
        )),
    }
}
