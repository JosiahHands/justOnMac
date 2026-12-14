//! Asks macOS itself for what its command-line tools would tell us, such as
//! `sysctl`, `pgrep` and `open`. Starting those tools is slower, and their
//! output is harder to rely on.

use std::ffi::{CString, OsString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::time::Duration;
use std::{io, ptr, thread};

use crate::objc::{Id, autoreleasepool, class, file_url, string, wait_for_completion};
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
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(kind: Id, level: u32, name: Id, id: *mut u32) -> c_int;
    fn IOPMAssertionRelease(id: u32) -> c_int;
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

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
    let held = assertions.clone();
    when_closed(pid, move || release_assertions(&held)).map_err(|error| {
        release_assertions(&assertions);
        format!("Could not keep the Mac awake: {error}")
    })
}

/// Runs `then` on a thread of its own once the program `pid` closes. It
/// fails for a program that has closed already.
pub fn when_closed(pid: i32, then: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let watch = ExitWatch::new(pid)?;
    thread::spawn(move || {
        while let Ok(false) = watch.wait(None) {}
        then();
    });
    Ok(())
}

/// Hears, through kqueue, when a program closes.
pub struct ExitWatch {
    queue: OwnedFd,
    pid: i32,
}

/// macOS's `struct timespec`.
#[repr(C)]
struct Timespec {
    seconds: i64,
    nanoseconds: i64,
}

const EV_ERROR: u16 = 0x4000;

impl ExitWatch {
    /// Starts watching the program `pid`. It fails for one that has closed
    /// already, or if kqueue can't, as when this program has run out of
    /// files.
    pub fn new(pid: i32) -> io::Result<ExitWatch> {
        // SAFETY: kqueue takes no arguments. The result is checked before use.
        let queue = unsafe { kqueue() };
        if queue < 0 {
            return Err(io::Error::last_os_error());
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
            return Err(io::Error::last_os_error());
        }
        Ok(ExitWatch { queue, pid })
    }

    /// Waits up to `timeout`, or for as long as it takes, for the program to
    /// close. Returns whether it has.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<bool> {
        let mut event = Event {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        };
        let time = timeout.map(|timeout| Timespec {
            seconds: timeout.as_secs() as i64,
            nanoseconds: timeout.subsec_nanos() as i64,
        });
        let time = time
            .as_ref()
            .map_or(ptr::null(), |time| ptr::from_ref(time).cast());
        // SAFETY: room for one event, and no changes.
        let found = unsafe { kevent(self.queue.as_raw_fd(), ptr::null(), 0, &mut event, 1, time) };
        if found < 0 {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::Interrupted => Ok(false),
                _ => Err(error),
            };
        }
        Ok(found == 1
            && event.ident == self.pid as usize
            && event.filter == EVFILT_PROC
            && event.flags & EV_ERROR == 0
            && event.fflags & NOTE_EXIT != 0)
    }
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
