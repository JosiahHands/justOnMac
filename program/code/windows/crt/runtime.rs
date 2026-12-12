//! Memory, starting and exiting, the environment, threads, signals, time
//! and locales.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use super::{
    EINVAL, ENOMEM, ERANGE, ERRNO, INVALID_PARAMETER, Lock, Shared, c_bytes, code,
    invalid_parameter, mac, malloc_copy, named, set_errno, text, w_text, w_units, wide, windows,
};

// Memory. The Mac's malloc hands out 16-byte-aligned blocks, like Windows'.
//
// A block can be bigger than asked for, and the Mac's malloc_size tells
// only that bigger size. So the extra bytes are always zero: `_recalloc`
// then needn't know the size asked for, which Windows' remembers, to give
// zeros after it.

/// Zeroes the bytes of `block` after the first `size`.
unsafe fn clear_extra(block: *mut c_void, size: usize) {
    if !block.is_null() {
        let usable = mac::malloc_size(block);
        if usable > size {
            std::ptr::write_bytes(block.cast::<u8>().add(size), 0, usable - size);
        }
    }
}

unsafe extern "win64" fn malloc(size: usize) -> *mut c_void {
    let block = mac::malloc(size);
    if block.is_null() {
        set_errno(ENOMEM);
    }
    clear_extra(block, size);
    block
}

unsafe extern "win64" fn calloc(count: usize, size: usize) -> *mut c_void {
    let block = mac::calloc(count, size);
    if block.is_null() {
        set_errno(ENOMEM);
    }
    clear_extra(block, count.saturating_mul(size));
    block
}

unsafe extern "win64" fn realloc(block: *mut c_void, size: usize) -> *mut c_void {
    if size == 0 && !block.is_null() {
        mac::free(block);
        return std::ptr::null_mut();
    }
    let block = mac::realloc(block, size);
    if block.is_null() {
        set_errno(ENOMEM);
    }
    clear_extra(block, size);
    block
}

unsafe extern "win64" fn recalloc(block: *mut c_void, count: usize, size: usize) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        set_errno(ENOMEM);
        return std::ptr::null_mut();
    };
    let old = if block.is_null() {
        0
    } else {
        mac::malloc_size(block)
    };
    let new = realloc(block, total);
    if !new.is_null() && total > old {
        std::ptr::write_bytes(new.cast::<u8>().add(old), 0, total - old);
    }
    new
}

unsafe extern "win64" fn free(block: *mut c_void) {
    mac::free(block);
}

unsafe extern "win64" fn aligned_malloc(size: usize, alignment: usize) -> *mut c_void {
    if !alignment.is_power_of_two() {
        set_errno(EINVAL);
        invalid_parameter();
        return std::ptr::null_mut();
    }
    let mut block = std::ptr::null_mut();
    match mac::posix_memalign(&mut block, alignment.max(size_of::<usize>()), size.max(1)) {
        0 => block,
        _ => {
            set_errno(ENOMEM);
            std::ptr::null_mut()
        }
    }
}

static NEW_HANDLER: AtomicUsize = AtomicUsize::new(0);
static NEW_MODE: AtomicI32 = AtomicI32::new(0);

/// `_callnewh`: calls the game's new handler. 1 if it ran and asks to try
/// again.
unsafe extern "win64" fn callnewh(size: usize) -> i32 {
    match NEW_HANDLER.load(Ordering::Relaxed) {
        0 => 0,
        handler => (code::<unsafe extern "win64" fn(usize) -> i32>(handler)(size) != 0) as i32,
    }
}

/// operator new's memory: tries until the new handler gives up. Null means
/// operator new should throw std::bad_alloc.
pub(super) unsafe extern "win64" fn allocate(size: usize) -> *mut c_void {
    loop {
        let block = mac::malloc(size.max(1));
        if !block.is_null() || callnewh(size) == 0 {
            return block;
        }
    }
}

unsafe extern "win64" fn set_new_handler(handler: usize) -> usize {
    NEW_HANDLER.swap(handler, Ordering::Relaxed)
}

unsafe extern "win64" fn set_new_mode(mode: i32) -> i32 {
    NEW_MODE.swap(mode, Ordering::Relaxed)
}

// Starting.

/// The command line and environment, as `main` gets them.
struct Startup {
    argc: i32,
    argv: usize,
    wargv: usize,
    envp: usize,
    wenvp: usize,
}

static ACMDLN: Shared<*const u8> = Shared::new(c"".as_ptr().cast());
static EMPTY_WIDE: [u16; 1] = [0];
static WCMDLN: Shared<*const u16> = Shared::new(EMPTY_WIDE.as_ptr());

fn startup() -> &'static Startup {
    static STARTUP: OnceLock<Startup> = OnceLock::new();
    STARTUP.get_or_init(|| unsafe {
        let line = command_line();
        *ACMDLN.get() = malloc_copy(line.as_bytes());
        *WCMDLN.get() = malloc_copy(&wide(&line));
        let args = split_command_line(&line);
        let environment = environment();
        Startup {
            argc: args.len() as i32,
            argv: narrow_list(&args),
            wargv: wide_list(&args),
            envp: narrow_list(&environment),
            wenvp: wide_list(&environment),
        }
    })
}

/// The command line, from kernel32.
unsafe fn command_line() -> String {
    if let Some(get) = windows::<unsafe extern "win64" fn() -> *const u16>("GetCommandLineW") {
        return w_text(w_units(get()));
    }
    let args: Vec<String> = std::env::args().map(|a| format!("\"{a}\"")).collect();
    args.join(" ")
}

/// "NAME=value" for each environment variable, from kernel32.
unsafe fn environment() -> Vec<String> {
    let strings = windows::<unsafe extern "win64" fn() -> *const u16>("GetEnvironmentStringsW")
        .map(|get| get())
        .filter(|block| !block.is_null());
    let Some(mut p) = strings else {
        return std::env::vars()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
    };
    let mut list = Vec::new();
    while *p != 0 {
        let entry = w_units(p);
        if entry.first() != Some(&(b'=' as u16)) {
            list.push(w_text(entry));
        }
        p = p.add(entry.len() + 1);
    }
    list
}

/// Splits a command line into arguments, as Visual C++ 2010's runtime does.
pub(super) fn split_command_line(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let blank = |c: char| c == ' ' || c == '\t';
    let mut i = 0;
    // The program's name ends at a space, or is in quotes, and has no escapes.
    let mut name = String::new();
    if chars.first() == Some(&'"') {
        i = 1;
        while i < chars.len() && chars[i] != '"' {
            name.push(chars[i]);
            i += 1;
        }
        i += 1;
    } else {
        while i < chars.len() && !blank(chars[i]) {
            name.push(chars[i]);
            i += 1;
        }
    }
    let mut args = vec![name];
    loop {
        while i < chars.len() && blank(chars[i]) {
            i += 1;
        }
        if i >= chars.len() {
            return args;
        }
        let mut arg = String::new();
        let mut quoted = false;
        while i < chars.len() {
            let c = chars[i];
            if !quoted && blank(c) {
                break;
            }
            if c == '\\' {
                let start = i;
                while i < chars.len() && chars[i] == '\\' {
                    i += 1;
                }
                let slashes = i - start;
                if chars.get(i) == Some(&'"') {
                    arg.extend(std::iter::repeat_n('\\', slashes / 2));
                    if slashes % 2 == 1 {
                        arg.push('"');
                        i += 1;
                    }
                } else {
                    arg.extend(std::iter::repeat_n('\\', slashes));
                }
                continue;
            }
            if c == '"' {
                if quoted && chars.get(i + 1) == Some(&'"') {
                    arg.push('"');
                    i += 2;
                } else {
                    quoted = !quoted;
                    i += 1;
                }
                continue;
            }
            arg.push(c);
            i += 1;
        }
        args.push(arg);
    }
}

/// A null-terminated array of new narrow strings.
unsafe fn narrow_list(strings: &[String]) -> usize {
    let mut list: Vec<*mut u8> = strings.iter().map(|s| malloc_copy(s.as_bytes())).collect();
    list.push(std::ptr::null_mut());
    malloc_copy(&list.iter().map(|&p| p as usize).collect::<Vec<_>>()) as usize
}

unsafe fn wide_list(strings: &[String]) -> usize {
    let mut list: Vec<usize> = strings
        .iter()
        .map(|s| malloc_copy(&wide(s)) as usize)
        .collect();
    list.push(0);
    malloc_copy(&list) as usize
}

unsafe extern "win64" fn getmainargs(
    argc: *mut i32,
    argv: *mut usize,
    envp: *mut usize,
    _wildcards: i32,
    startup_info: *const i32,
) -> i32 {
    let startup = startup();
    *argc = startup.argc;
    *argv = startup.argv;
    *envp = startup.envp;
    if !startup_info.is_null() {
        set_new_mode(*startup_info);
    }
    0
}

unsafe extern "win64" fn wgetmainargs(
    argc: *mut i32,
    argv: *mut usize,
    envp: *mut usize,
    _wildcards: i32,
    startup_info: *const i32,
) -> i32 {
    let startup = startup();
    *argc = startup.argc;
    *argv = startup.wargv;
    *envp = startup.wenvp;
    if !startup_info.is_null() {
        set_new_mode(*startup_info);
    }
    0
}

static APP_TYPE: AtomicI32 = AtomicI32::new(0);
static ERROR_MODE: AtomicI32 = AtomicI32::new(0);

unsafe extern "win64" fn set_app_type(kind: i32) {
    APP_TYPE.store(kind, Ordering::Relaxed);
    startup();
}

unsafe extern "win64" fn set_error_mode(mode: i32) -> i32 {
    match mode {
        3 => ERROR_MODE.load(Ordering::Relaxed),
        0..=2 => ERROR_MODE.swap(mode, Ordering::Relaxed),
        _ => {
            set_errno(EINVAL);
            -1
        }
    }
}

/// Calls each function in a table of them, skipping nulls.
unsafe extern "win64" fn initterm(mut begin: *const usize, end: *const usize) {
    while begin < end {
        if *begin != 0 {
            code::<unsafe extern "win64" fn()>(*begin)();
        }
        begin = begin.add(1);
    }
}

/// Like `_initterm`, but stops at a function that returns an error.
unsafe extern "win64" fn initterm_e(mut begin: *const usize, end: *const usize) -> i32 {
    while begin < end {
        if *begin != 0 {
            let result = code::<unsafe extern "win64" fn() -> i32>(*begin)();
            if result != 0 {
                return result;
            }
        }
        begin = begin.add(1);
    }
    0
}

// Exiting.

static AT_EXIT: Mutex<Vec<usize>> = Mutex::new(Vec::new());

unsafe extern "win64" fn onexit(function: usize) -> usize {
    AT_EXIT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(function);
    function
}

unsafe fn encode(pointer: usize) -> usize {
    match windows::<unsafe extern "win64" fn(usize) -> usize>("EncodePointer") {
        Some(encode) => encode(pointer),
        None => pointer,
    }
}

unsafe fn decode(pointer: usize) -> usize {
    match windows::<unsafe extern "win64" fn(usize) -> usize>("DecodePointer") {
        Some(decode) => decode(pointer),
        None => pointer,
    }
}

/// `__dllonexit`: adds to a DLL's own table of exit functions. The DLL keeps
/// the table's start and end encoded with EncodePointer.
unsafe extern "win64" fn dllonexit(function: usize, begin: *mut usize, end: *mut usize) -> usize {
    static LOCK: Lock = Lock::new();
    LOCK.lock();
    let mut start = decode(*begin) as *mut usize;
    let mut finish = decode(*end) as *mut usize;
    let used = if start.is_null() {
        0
    } else {
        finish as usize - start as usize
    };
    let room = if start.is_null() {
        0
    } else {
        mac::malloc_size(start.cast())
    };
    if room <= used {
        let grown = mac::realloc(start.cast(), (used * 2).max(used + 32 * size_of::<usize>()));
        if grown.is_null() {
            LOCK.unlock();
            return 0;
        }
        start = grown.cast();
        finish = start.byte_add(used);
    }
    *finish = encode(function);
    *begin = encode(start as usize);
    *end = encode(finish.add(1) as usize);
    LOCK.unlock();
    function
}

/// Runs the functions from `_onexit`, last first.
unsafe fn run_at_exit() {
    loop {
        let next = AT_EXIT.lock().unwrap_or_else(|e| e.into_inner()).pop();
        match next {
            Some(function) => {
                code::<unsafe extern "win64" fn() -> i32>(function)();
            }
            None => return,
        }
    }
}

unsafe fn exit_process(code: i32) -> ! {
    if let Some(exit) = windows::<unsafe extern "win64" fn(u32) -> !>("ExitProcess") {
        exit(code as u32);
    }
    std::process::exit(code)
}

unsafe extern "win64" fn exit(code: i32) -> ! {
    run_at_exit();
    super::stdio::flush_all();
    exit_process(code)
}

unsafe extern "win64" fn cexit() {
    run_at_exit();
    super::stdio::flush_all();
}

unsafe extern "win64" fn quick_exit(code: i32) -> ! {
    exit_process(code)
}

/// `abort`: runs the game's SIGABRT handler, then exits with 3.
pub(super) unsafe extern "win64" fn abort() -> ! {
    crate::log!("crt: abort");
    raise(SIGABRT);
    exit_process(3)
}

unsafe extern "win64" fn amsg_exit(error: i32) -> ! {
    crate::log!("crt: runtime error R60{error:02}");
    exit_process(255)
}

static PURECALL: AtomicUsize = AtomicUsize::new(0);

unsafe extern "win64" fn purecall() {
    let handler = PURECALL.load(Ordering::Relaxed);
    if handler != 0 {
        code::<unsafe extern "win64" fn()>(handler)();
    }
    amsg_exit(25);
}

unsafe extern "win64" fn set_purecall_handler(handler: usize) -> usize {
    PURECALL.swap(handler, Ordering::Relaxed)
}

static ABORT_BEHAVIOR: AtomicU32 = AtomicU32::new(3);

unsafe extern "win64" fn set_abort_behavior(flags: u32, mask: u32) -> u32 {
    let old = ABORT_BEHAVIOR.load(Ordering::Relaxed);
    ABORT_BEHAVIOR.store((old & !mask) | (flags & mask), Ordering::Relaxed);
    old
}

unsafe extern "win64" fn encoded_null() -> usize {
    encode(0)
}

unsafe extern "win64" fn ignore(_: usize) {}

unsafe extern "win64" fn set_invalid_parameter_handler(handler: usize) -> usize {
    INVALID_PARAMETER.swap(handler, Ordering::Relaxed)
}

thread_local! {
    static THREAD_LOCALE: Cell<i32> = const { Cell::new(2) };
    static EXCEPTION_POINTERS: Cell<*mut c_void> = const { Cell::new(std::ptr::null_mut()) };
}

unsafe extern "win64" fn configthreadlocale(kind: i32) -> i32 {
    let old = THREAD_LOCALE.get();
    match kind {
        0 => {}
        1 | 2 => THREAD_LOCALE.set(kind),
        -1 => THREAD_LOCALE.set(2),
        _ => {
            set_errno(EINVAL);
            invalid_parameter();
            return -1;
        }
    }
    old
}

unsafe extern "win64" fn errno() -> *mut i32 {
    ERRNO.with(Cell::as_ptr)
}

unsafe extern "win64" fn set_errno_function(value: i32) -> i32 {
    set_errno(value);
    0
}

/// `__pxcptinfoptrs`: where the exception being handled is, for signals.
unsafe extern "win64" fn pxcptinfoptrs() -> *mut *mut c_void {
    EXCEPTION_POINTERS.with(Cell::as_ptr)
}

pub(super) fn swap_exception_pointers(pointers: *mut c_void) -> *mut c_void {
    EXCEPTION_POINTERS.replace(pointers)
}

static COMMODE: Shared<i32> = Shared::new(0);

// The environment.

/// An environment variable, from kernel32.
unsafe fn variable(name: &str) -> Option<String> {
    type Get = unsafe extern "win64" fn(*const u16, *mut u16, u32) -> u32;
    let Some(get) = windows::<Get>("GetEnvironmentVariableW") else {
        return std::env::var(name).ok();
    };
    let mut name = wide(name);
    name.push(0);
    let mut buffer = vec![0u16; 256];
    loop {
        let length = get(name.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) as usize;
        if length == 0 {
            return None;
        }
        if length < buffer.len() {
            return Some(w_text(&buffer[..length]));
        }
        buffer.resize(length + 1, 0);
    }
}

/// getenv's strings, which stay where they are while the game uses them.
static VALUES: Mutex<Option<HashMap<String, Box<[u8]>>>> = Mutex::new(None);

unsafe extern "win64" fn getenv(name: *const u8) -> *mut u8 {
    let name = text(c_bytes(name));
    let Some(value) = variable(&name) else {
        return std::ptr::null_mut();
    };
    let mut values = VALUES.lock().unwrap_or_else(|e| e.into_inner());
    let values = values.get_or_insert_default();
    let key = name.to_uppercase();
    let mut bytes = value.into_bytes();
    bytes.push(0);
    if values.get(&key).is_some_and(|old| old[..] == bytes[..]) {
        return values[&key].as_ptr() as *mut u8;
    }
    // Keep an old value: the game may still have it.
    if let Some(old) = values.insert(key, bytes.into_boxed_slice()) {
        Box::leak(old);
    }
    let name = name.to_uppercase();
    values[&name].as_ptr() as *mut u8
}

unsafe extern "win64" fn getenv_s(
    length: *mut usize,
    buffer: *mut u8,
    size: usize,
    name: *const u8,
) -> i32 {
    if length.is_null() || name.is_null() || (buffer.is_null() && size > 0) {
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    if !buffer.is_null() && size > 0 {
        *buffer = 0;
    }
    let Some(value) = variable(&text(c_bytes(name))) else {
        *length = 0;
        return 0;
    };
    *length = value.len() + 1;
    if buffer.is_null() {
        return 0;
    }
    if value.len() + 1 > size {
        set_errno(ERANGE);
        return ERANGE;
    }
    buffer.copy_from_nonoverlapping(value.as_ptr(), value.len());
    *buffer.add(value.len()) = 0;
    0
}

unsafe extern "win64" fn wdupenv_s(
    buffer: *mut *mut u16,
    length: *mut usize,
    name: *const u16,
) -> i32 {
    if buffer.is_null() || name.is_null() {
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    *buffer = std::ptr::null_mut();
    if !length.is_null() {
        *length = 0;
    }
    let Some(value) = variable(&w_text(w_units(name))) else {
        return 0;
    };
    let value = wide(&value);
    *buffer = malloc_copy(&value);
    if (*buffer).is_null() {
        set_errno(ENOMEM);
        return ENOMEM;
    }
    if !length.is_null() {
        *length = value.len() + 1;
    }
    0
}

// Threads.

unsafe extern "win64" fn beginthreadex(
    security: *mut c_void,
    stack_size: u32,
    start: usize,
    parameter: usize,
    flags: u32,
    id: *mut u32,
) -> usize {
    type CreateThread =
        unsafe extern "win64" fn(*mut c_void, usize, usize, usize, u32, *mut u32) -> usize;
    if start == 0 {
        set_errno(EINVAL);
        invalid_parameter();
        return 0;
    }
    let Some(create) = windows::<CreateThread>("CreateThread") else {
        crate::log!("crt: CreateThread is missing");
        set_errno(11); // EAGAIN
        return 0;
    };
    match create(security, stack_size as usize, start, parameter, flags, id) {
        0 => {
            set_errno(11);
            0
        }
        handle => handle,
    }
}

unsafe extern "win64" fn endthreadex(code: u32) {
    match windows::<unsafe extern "win64" fn(u32) -> !>("ExitThread") {
        Some(exit) => exit(code),
        None => crate::log!("crt: ExitThread is missing"),
    }
}

// Signals, with Windows' numbers. They only come from `raise` and
// `_XcptFilter`.

pub(super) const SIGILL: i32 = 4;
pub(super) const SIGFPE: i32 = 8;
pub(super) const SIGSEGV: i32 = 11;
const SIGABRT: i32 = 22;
pub(super) const SIG_DFL: usize = 0;
pub(super) const SIG_IGN: usize = 1;
const SIG_ERR: usize = usize::MAX;

static SIGNALS: [AtomicUsize; 23] = [const { AtomicUsize::new(SIG_DFL) }; 23];

fn valid_signal(signal: i32) -> Option<usize> {
    match signal {
        2 | 4 | 8 | 11 | 15 | 21 | 22 => Some(signal as usize),
        6 => Some(SIGABRT as usize),
        _ => None,
    }
}

pub(super) fn signal_handler(signal: i32) -> usize {
    valid_signal(signal).map_or(SIG_DFL, |i| SIGNALS[i].load(Ordering::Relaxed))
}

pub(super) fn set_signal_handler(signal: i32, handler: usize) {
    if let Some(i) = valid_signal(signal) {
        SIGNALS[i].store(handler, Ordering::Relaxed);
    }
}

unsafe extern "win64" fn signal(signal: i32, handler: usize) -> usize {
    match valid_signal(signal) {
        Some(i) if !(2..=4).contains(&handler) => SIGNALS[i].swap(handler, Ordering::Relaxed),
        _ => {
            set_errno(EINVAL);
            SIG_ERR
        }
    }
}

unsafe extern "win64" fn raise(signal: i32) -> i32 {
    let Some(i) = valid_signal(signal) else {
        set_errno(EINVAL);
        return -1;
    };
    match SIGNALS[i].load(Ordering::Relaxed) {
        SIG_IGN => 0,
        SIG_DFL => exit_process(3),
        handler => {
            SIGNALS[i].store(SIG_DFL, Ordering::Relaxed);
            if signal == SIGFPE {
                code::<unsafe extern "win64" fn(i32, i32)>(handler)(signal, 0x8c);
            } else {
                code::<unsafe extern "win64" fn(i32)>(handler)(signal);
            }
            0
        }
    }
}

// Time.

/// C's struct tm.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Tm {
    sec: i32,
    min: i32,
    hour: i32,
    mday: i32,
    mon: i32,
    year: i32,
    wday: i32,
    yday: i32,
    isdst: i32,
}

/// The Mac's struct tm.
#[repr(C)]
struct MacTm {
    tm: Tm,
    gmtoff: i64,
    zone: *const u8,
}

// unzip.rs declares localtime_r with its own struct tm.
#[allow(clashing_extern_declarations)]
unsafe extern "C" {
    #[link_name = "localtime_r"]
    fn mac_localtime_r(time: *const i64, result: *mut MacTm) -> *mut MacTm;
    #[link_name = "mktime"]
    fn mac_mktime(tm: *mut MacTm) -> i64;
}

/// The last time Visual C++ 2010 handles: the end of the year 3000.
const LAST_TIME: i64 = 32_535_215_999;

fn now() -> (i64, u32) {
    match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => (since.as_secs() as i64, since.subsec_millis()),
        Err(_) => (0, 0),
    }
}

unsafe extern "win64" fn time64(result: *mut i64) -> i64 {
    let (seconds, _) = now();
    if !result.is_null() {
        *result = seconds;
    }
    seconds
}

unsafe extern "win64" fn difftime64(end: i64, start: i64) -> f64 {
    (end - start) as f64
}

/// The date and time in UTC.
fn utc(time: i64) -> Tm {
    let days = time.div_euclid(86_400);
    let seconds = time.rem_euclid(86_400) as i32;
    // From Howard Hinnant's days_from_civil, backwards.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let mday = (day_of_year - (153 * month_index + 2) / 5 + 1) as i32;
    let mon = if month_index < 10 {
        month_index + 2
    } else {
        month_index - 10
    } as i32;
    let year = (year_of_era + era * 400 + (mon <= 1) as i64) as i32;
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    const BEFORE: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let yday = BEFORE[mon as usize] + mday - 1 + (leap && mon > 1) as i32;
    Tm {
        sec: seconds % 60,
        min: seconds / 60 % 60,
        hour: seconds / 3600,
        mday,
        mon,
        year: year - 1900,
        wday: (days + 4).rem_euclid(7) as i32,
        yday,
        isdst: 0,
    }
}

/// The date and time here, with the time zone's offset and name.
unsafe fn local(time: i64) -> Option<(Tm, i64, String)> {
    let mut result = std::mem::zeroed::<MacTm>();
    if mac_localtime_r(&time, &mut result).is_null() {
        return None;
    }
    Some((result.tm, result.gmtoff, text(c_bytes(result.zone))))
}

thread_local! {
    static TM: Cell<Tm> = const { Cell::new(Tm { sec: 0, min: 0, hour: 0, mday: 0, mon: 0, year: 0, wday: 0, yday: 0, isdst: 0 }) };
}

unsafe fn checked_time(time: *const i64) -> Option<i64> {
    match time.as_ref() {
        Some(&time) if (0..=LAST_TIME).contains(&time) => Some(time),
        _ => {
            set_errno(EINVAL);
            None
        }
    }
}

unsafe extern "win64" fn gmtime64(time: *const i64) -> *mut Tm {
    let Some(time) = checked_time(time) else {
        return std::ptr::null_mut();
    };
    TM.set(utc(time));
    TM.with(Cell::as_ptr)
}

unsafe extern "win64" fn gmtime64_s(result: *mut Tm, time: *const i64) -> i32 {
    if result.is_null() {
        set_errno(EINVAL);
        return EINVAL;
    }
    match checked_time(time) {
        Some(time) => {
            *result = utc(time);
            0
        }
        None => {
            *result = Tm {
                sec: -1,
                min: -1,
                hour: -1,
                mday: -1,
                mon: -1,
                year: -1,
                wday: -1,
                yday: -1,
                isdst: -1,
            };
            EINVAL
        }
    }
}

unsafe extern "win64" fn localtime64(time: *const i64) -> *mut Tm {
    let Some((tm, ..)) = checked_time(time).and_then(|t| local(t)) else {
        return std::ptr::null_mut();
    };
    TM.set(tm);
    TM.with(Cell::as_ptr)
}

unsafe extern "win64" fn localtime64_s(result: *mut Tm, time: *const i64) -> i32 {
    if result.is_null() {
        set_errno(EINVAL);
        return EINVAL;
    }
    match checked_time(time).and_then(|t| local(t)) {
        Some((tm, ..)) => {
            *result = tm;
            0
        }
        None => {
            *result = Tm {
                sec: -1,
                min: -1,
                hour: -1,
                mday: -1,
                mon: -1,
                year: -1,
                wday: -1,
                yday: -1,
                isdst: -1,
            };
            EINVAL
        }
    }
}

unsafe extern "win64" fn mktime64(tm: *mut Tm) -> i64 {
    let mut mac_tm = MacTm {
        tm: *tm,
        gmtoff: 0,
        zone: std::ptr::null(),
    };
    let time = mac_mktime(&mut mac_tm);
    if !(0..=LAST_TIME).contains(&time) {
        set_errno(EINVAL);
        return -1;
    }
    *tm = mac_tm.tm;
    time
}

#[repr(C)]
struct Timeb {
    time: i64,
    millitm: u16,
    timezone: i16,
    dstflag: i16,
}

unsafe extern "win64" fn ftime64(result: *mut Timeb) {
    let (seconds, millis) = now();
    let (dst, offset) = match local(seconds) {
        Some((tm, offset, _)) => (tm.isdst > 0, offset),
        None => (false, 0),
    };
    // The time zone is in minutes west of UTC, without daylight saving.
    let standard = offset - if dst { 3600 } else { 0 };
    result.write(Timeb {
        time: seconds,
        millitm: millis as u16,
        timezone: (-standard / 60) as i16,
        dstflag: dst as i16,
    });
}

unsafe extern "win64" fn ftime64_s(result: *mut Timeb) -> i32 {
    if result.is_null() {
        set_errno(EINVAL);
        return EINVAL;
    }
    ftime64(result);
    0
}

static START: OnceLock<Instant> = OnceLock::new();

pub(super) fn start_clock() {
    START.get_or_init(Instant::now);
}

/// clock: milliseconds since the game started.
unsafe extern "win64" fn clock() -> i32 {
    START.get_or_init(Instant::now).elapsed().as_millis() as i32
}

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Formats a time like strftime, in the C locale.
pub(super) fn format_time(format: &[u8], tm: &Tm) -> String {
    let mut out = String::new();
    let mut i = 0;
    let day = DAYS.get(tm.wday as usize).copied().unwrap_or("?");
    let month = MONTHS.get(tm.mon as usize).copied().unwrap_or("?");
    let hour12 = if tm.hour % 12 == 0 { 12 } else { tm.hour % 12 };
    while i < format.len() {
        if format[i] != b'%' {
            out.push(format[i] as char);
            i += 1;
            continue;
        }
        i += 1;
        // %#d drops leading zeros, and %#c and %#x are long dates.
        let alternate = format.get(i) == Some(&b'#');
        if alternate {
            i += 1;
        }
        let number = |value: i32, width: usize| match alternate {
            true => value.to_string(),
            false => format!("{value:0width$}"),
        };
        let Some(&c) = format.get(i) else {
            break;
        };
        i += 1;
        let week = |first: i32| (tm.yday + 7 - (tm.wday - first).rem_euclid(7)) / 7;
        let piece = match c {
            b'a' => day[..3].to_owned(),
            b'A' => day.to_owned(),
            b'b' => month[..3].to_owned(),
            b'B' => month.to_owned(),
            b'c' if alternate => format!(
                "{day}, {month} {}, {} {}",
                tm.mday,
                tm.year + 1900,
                format_time(b"%H:%M:%S", tm)
            ),
            b'c' => format_time(b"%m/%d/%y %H:%M:%S", tm),
            b'd' => number(tm.mday, 2),
            b'H' => number(tm.hour, 2),
            b'I' => number(hour12, 2),
            b'j' => number(tm.yday + 1, 3),
            b'm' => number(tm.mon + 1, 2),
            b'M' => number(tm.min, 2),
            b'p' => if tm.hour < 12 { "AM" } else { "PM" }.to_owned(),
            b'S' => number(tm.sec, 2),
            b'U' => number(week(0), 2),
            b'w' => tm.wday.to_string(),
            b'W' => number(week(1), 2),
            b'x' if alternate => format!("{day}, {month} {}, {}", tm.mday, tm.year + 1900),
            b'x' => format_time(b"%m/%d/%y", tm),
            b'X' => format_time(b"%H:%M:%S", tm),
            b'y' => number((tm.year + 1900).rem_euclid(100), 2),
            b'Y' => number(tm.year + 1900, 4),
            b'z' | b'Z' => unsafe { local(now().0).map(|(.., zone)| zone).unwrap_or_default() },
            b'%' => "%".to_owned(),
            _ => String::new(),
        };
        out.push_str(&piece);
    }
    out
}

unsafe extern "win64" fn strftime(
    buffer: *mut u8,
    size: usize,
    format: *const u8,
    tm: *const Tm,
) -> usize {
    if buffer.is_null() || format.is_null() || tm.is_null() {
        set_errno(EINVAL);
        invalid_parameter();
        return 0;
    }
    let text = format_time(c_bytes(format), &*tm);
    if text.len() + 1 > size {
        if size > 0 {
            *buffer = 0;
        }
        set_errno(ERANGE);
        return 0;
    }
    buffer.copy_from_nonoverlapping(text.as_ptr(), text.len());
    *buffer.add(text.len()) = 0;
    text.len()
}

// Locales. Only the C locale.

#[repr(C)]
struct Lconv {
    strings: [*const u8; 10],
    numbers: [u8; 8],
}

unsafe impl Sync for Lconv {}

static LCONV: Lconv = Lconv {
    strings: [
        c".".as_ptr().cast(),
        c"".as_ptr().cast(),
        c"".as_ptr().cast(),
        c"".as_ptr().cast(),
        c"".as_ptr().cast(),
        c"".as_ptr().cast(),
        c"".as_ptr().cast(),
        c"".as_ptr().cast(),
        c"".as_ptr().cast(),
        c"".as_ptr().cast(),
    ],
    numbers: [127; 8],
};

unsafe extern "win64" fn localeconv() -> *const Lconv {
    &LCONV
}

/// What `_create_locale` returns: a `_locale_t`, which our functions ignore.
static C_LOCALE: [usize; 2] = [0, 0];

unsafe extern "win64" fn create_locale(_category: i32, name: *const u8) -> *const [usize; 2] {
    let name = c_bytes(name);
    if !name.is_empty() && name != b"C" {
        crate::log!("crt: locale {} is the C locale", text(name));
    }
    &C_LOCALE
}

static LOCKS: [Lock; 64] = [const { Lock::new() }; 64];

unsafe extern "win64" fn lock(number: i32) {
    if let Some(lock) = LOCKS.get(number as usize) {
        lock.lock();
    }
}

unsafe extern "win64" fn unlock(number: i32) {
    if let Some(lock) = LOCKS.get(number as usize) {
        lock.unlock();
    }
}

// The rest.

thread_local! {
    static SEED: Cell<u32> = const { Cell::new(1) };
}

/// Visual C++'s rand, so the game gets the same numbers.
unsafe extern "win64" fn rand() -> i32 {
    let seed = SEED.get().wrapping_mul(214_013).wrapping_add(2_531_011);
    SEED.set(seed);
    ((seed >> 16) & 0x7fff) as i32
}

unsafe extern "win64" fn srand(seed: u32) {
    SEED.set(seed);
}

/// qsort, as a heap sort, which never needs much stack.
unsafe extern "win64" fn qsort(
    base: *mut u8,
    count: usize,
    width: usize,
    compare: unsafe extern "win64" fn(*const u8, *const u8) -> i32,
) {
    if count < 2 || width == 0 {
        return;
    }
    let item = |i: usize| base.add(i * width);
    let swap = |a: usize, b: usize| std::ptr::swap_nonoverlapping(item(a), item(b), width);
    let sift = |mut root: usize, end: usize| loop {
        let mut child = 2 * root + 1;
        if child >= end {
            return;
        }
        if child + 1 < end && compare(item(child), item(child + 1)) < 0 {
            child += 1;
        }
        if compare(item(root), item(child)) >= 0 {
            return;
        }
        swap(root, child);
        root = child;
    };
    for start in (0..count / 2).rev() {
        sift(start, count);
    }
    for end in (1..count).rev() {
        swap(0, end);
        sift(0, end);
    }
}

/// ldiv: the quotient and remainder, in the 8 bytes of an ldiv_t.
unsafe extern "win64" fn ldiv(numerator: i32, denominator: i32) -> u64 {
    if denominator == 0 {
        return 0;
    }
    let quotient = numerator.wrapping_div(denominator);
    let remainder = numerator.wrapping_rem(denominator);
    (quotient as u32 as u64) | ((remainder as u32 as u64) << 32)
}

pub(super) fn functions() -> Vec<(&'static str, usize)> {
    named! {
        "malloc" => malloc,
        "calloc" => calloc,
        "realloc" => realloc,
        "_recalloc" => recalloc,
        "free" => free,
        "_malloc_crt" => malloc,
        "_aligned_malloc" => aligned_malloc,
        "_aligned_free" => free,
        "??3@YAXPEAX@Z" => free,
        "??_V@YAXPEAX@Z" => free,
        "_callnewh" => callnewh,
        "?_set_new_handler@@YAP6AH_K@ZP6AH0@Z@Z" => set_new_handler,
        "?_set_new_mode@@YAHH@Z" => set_new_mode,
        "__getmainargs" => getmainargs,
        "__wgetmainargs" => wgetmainargs,
        "_acmdln" => ACMDLN.get(),
        "_wcmdln" => WCMDLN.get(),
        "_commode" => COMMODE.get(),
        "__set_app_type" => set_app_type,
        "_set_error_mode" => set_error_mode,
        "_initterm" => initterm,
        "_initterm_e" => initterm_e,
        "_onexit" => onexit,
        "__dllonexit" => dllonexit,
        "exit" => exit,
        "_cexit" => cexit,
        "_exit" => quick_exit,
        "abort" => abort,
        "_amsg_exit" => amsg_exit,
        "_purecall" => purecall,
        "_set_purecall_handler" => set_purecall_handler,
        "_set_abort_behavior" => set_abort_behavior,
        "_encoded_null" => encoded_null,
        "__crt_debugger_hook" => ignore,
        "__setusermatherr" => ignore,
        "_set_invalid_parameter_handler" => set_invalid_parameter_handler,
        "_configthreadlocale" => configthreadlocale,
        "_errno" => errno,
        "_set_errno" => set_errno_function,
        "__pxcptinfoptrs" => pxcptinfoptrs,
        "getenv" => getenv,
        "getenv_s" => getenv_s,
        "_wdupenv_s" => wdupenv_s,
        "_beginthreadex" => beginthreadex,
        "_endthreadex" => endthreadex,
        "signal" => signal,
        "raise" => raise,
        "_time64" => time64,
        "_difftime64" => difftime64,
        "_gmtime64" => gmtime64,
        "_gmtime64_s" => gmtime64_s,
        "_localtime64" => localtime64,
        "_localtime64_s" => localtime64_s,
        "_mktime64" => mktime64,
        "_ftime64" => ftime64,
        "_ftime64_s" => ftime64_s,
        "clock" => clock,
        "strftime" => strftime,
        "localeconv" => localeconv,
        "_create_locale" => create_locale,
        "_lock" => lock,
        "_unlock" => unlock,
        "rand" => rand,
        "srand" => srand,
        "qsort" => qsort,
        "ldiv" => ldiv,
    }
}
