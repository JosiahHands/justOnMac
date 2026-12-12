//! Microsoft's C and C++ runtime libraries, which the game and its DLLs use:
//! msvcr100.dll and msvcp100.dll from Visual C++ 2010, and the older
//! msvcrt.dll that d3dx11_43.dll uses. See mod.rs for the shared contract.
//!
//! The parts are in crt/:
//!
//! - eh.rs: C++ exceptions (`throw` and `catch`), C's `__try`, `setjmp` and
//!   `longjmp`, and the std::exception classes. They use the loader's Windows
//!   unwinding, as Microsoft's do.
//! - format.rs: printf and scanf.
//! - stdio.rs: `FILE` streams and the file system.
//! - strings.rs: strings, characters and number conversion.
//! - math.rs: math and the floating-point control word.
//! - runtime.rs: memory, starting and exiting, the environment, threads,
//!   signals, time and locales.
//! - msvcp.rs: msvcp100's iostreams and locales.
//!
//! The game's code was compiled with Microsoft's headers, which reach inside
//! some of these objects, so they keep Microsoft's layouts: `FILE`, the
//! iostream classes, locales and the C++ exception tables.
//!
//! Narrow strings use UTF-8, like a Windows set to the UTF-8 code page, and
//! the C locale. Windows' `long` is 32 bits, so those arguments are `i32`.
//!
//! These use other parts' Windows functions by name from [`super::exports`],
//! as Microsoft's use kernel32's: RaiseException, RtlUnwindEx,
//! RtlPcToFileHeader, RtlAddFunctionTable, ExitProcess and ExitThread from
//! the loader, and CreateThread, GetCommandLineW, GetEnvironmentStringsW,
//! GetEnvironmentVariableW, GetCurrentDirectoryW, EncodePointer,
//! DecodePointer and UnhandledExceptionFilter from kernel32.

#![allow(unsafe_op_in_unsafe_fn, clippy::missing_safety_doc)]

mod eh;
mod format;
mod math;
mod msvcp;
mod runtime;
mod stdio;
mod strings;

use std::cell::{Cell, UnsafeCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, OnceLock};

use super::Export;

/// Lists functions and data as (name, address) pairs.
macro_rules! named {
    ($($name:literal => $item:expr),* $(,)?) => {
        vec![$(($name, $item as *const () as usize)),*]
    };
}
use named;

pub fn exports() -> Vec<Export> {
    runtime::start_clock();
    let c = [
        eh::functions(),
        format::functions(),
        math::functions(),
        runtime::functions(),
        stdio::functions(),
        strings::functions(),
    ]
    .concat();
    let mut list = Vec::new();
    // msvcrt.dll has these too, so the old DLL's code finds them all.
    for (name, address) in c {
        list.push(Export {
            dll: "msvcr100.dll",
            name,
            address,
        });
        list.push(Export {
            dll: "msvcrt.dll",
            name,
            address,
        });
    }
    for (name, address) in eh::msvcrt_functions() {
        list.push(Export {
            dll: "msvcrt.dll",
            name,
            address,
        });
    }
    for (name, address) in msvcp::functions() {
        list.push(Export {
            dll: "msvcp100.dll",
            name,
            address,
        });
    }
    list
}

/// What this file uses from the rest of our Windows code. Tests replace it
/// with [`use_fakes`], because the other parts need the game.
pub struct Fakes {
    /// Finds another DLL's function, such as ("kernel32.dll", "CreateThread").
    pub function: fn(dll: &str, name: &str) -> Option<usize>,
    /// The Mac path for a Windows path.
    pub mac_path: fn(windows: &str) -> PathBuf,
}

static FAKES: OnceLock<Fakes> = OnceLock::new();

/// For tests: uses `fakes` instead of the other parts. Only the first call
/// counts, and it returns whether it was the first.
pub fn use_fakes(fakes: Fakes) -> bool {
    FAKES.set(fakes).is_ok()
}

/// The address of a function that another DLL exports.
fn function(dll: &str, name: &str) -> Option<usize> {
    if let Some(fakes) = FAKES.get() {
        return (fakes.function)(dll, name);
    }
    type Table = HashMap<&'static str, HashMap<&'static str, usize>>;
    static TABLE: OnceLock<Table> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = Table::new();
        for export in super::exports() {
            table
                .entry(export.dll)
                .or_default()
                .insert(export.name, export.address);
        }
        table
    });
    table.get(dll)?.get(name).copied()
}

/// A kernel32 or ntdll function, as the function pointer type `F`.
unsafe fn windows<F: Copy>(name: &str) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    let address = function("kernel32.dll", name).or_else(|| function("ntdll.dll", name))?;
    Some(std::mem::transmute_copy(&address))
}

/// Code at `address`, as the function pointer type `F`.
unsafe fn code<F: Copy>(address: usize) -> F {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    std::mem::transmute_copy(&address)
}

/// The Mac path for a Windows path.
fn mac_path(windows: &str) -> PathBuf {
    match FAKES.get() {
        Some(fakes) => (fakes.mac_path)(windows),
        None => super::mac_path(windows),
    }
}

/// The C library on this Mac.
mod mac {
    use std::ffi::c_void;

    unsafe extern "C" {
        pub fn malloc(size: usize) -> *mut c_void;
        pub fn calloc(count: usize, size: usize) -> *mut c_void;
        pub fn realloc(old: *mut c_void, size: usize) -> *mut c_void;
        pub fn free(block: *mut c_void);
        pub fn malloc_size(block: *const c_void) -> usize;
        pub fn posix_memalign(block: *mut *mut c_void, alignment: usize, size: usize) -> i32;
    }
}

/// Memory for the game from the Mac's malloc, which hands out 16-byte-aligned
/// blocks, like Windows'. Every block the runtime gives the game comes from
/// here or runtime.rs's `calloc` or `realloc`, so its extra bytes are zero;
/// see `clear_extra`.
unsafe fn malloc(size: usize) -> *mut c_void {
    let block = mac::malloc(size);
    clear_extra(block, size);
    block
}

/// Zeroes the bytes of `block` after the first `size`.
///
/// A block can be bigger than asked for, and the Mac's malloc_size tells
/// only that bigger size. So the extra bytes are always zero: `_recalloc`
/// then needn't know the size asked for, which Windows' remembers, to give
/// zeros after it.
unsafe fn clear_extra(block: *mut c_void, size: usize) {
    if !block.is_null() {
        let usable = mac::malloc_size(block);
        if usable > size {
            std::ptr::write_bytes(block.cast::<u8>().add(size), 0, usable - size);
        }
    }
}

unsafe fn free(block: *mut c_void) {
    mac::free(block)
}

/// Copies `units` into new memory from `malloc`, followed by a 0.
unsafe fn malloc_copy<T: Copy + Default>(units: &[T]) -> *mut T {
    let copy = malloc((units.len() + 1) * size_of::<T>()).cast::<T>();
    if !copy.is_null() {
        copy.copy_from_nonoverlapping(units.as_ptr(), units.len());
        copy.add(units.len()).write(T::default());
    }
    copy
}

// The C runtime's error numbers, which are mostly the same as the Mac's.
const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const ENOMEM: i32 = 12;
const EACCES: i32 = 13;
const EEXIST: i32 = 17;
const EINVAL: i32 = 22;
const ERANGE: i32 = 34;
const STRUNCATE: i32 = 80;

thread_local! {
    static ERRNO: Cell<i32> = const { Cell::new(0) };
}

fn set_errno(code: i32) {
    ERRNO.set(code);
}

/// The errno for a Mac error.
fn errno_for(error: &std::io::Error) -> i32 {
    match error.raw_os_error() {
        // Both use the same numbers up to ERANGE.
        Some(code @ 1..=34) => code,
        Some(63) => 38, // ENAMETOOLONG
        Some(66) => 41, // ENOTEMPTY
        _ => match error.kind() {
            std::io::ErrorKind::NotFound => ENOENT,
            std::io::ErrorKind::PermissionDenied => EACCES,
            std::io::ErrorKind::AlreadyExists => EEXIST,
            _ => EINVAL,
        },
    }
}

/// The game's handler for bad arguments, from `_set_invalid_parameter_handler`.
static INVALID_PARAMETER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Tells the game that a function got a bad argument. Microsoft's runtime
/// stops the game unless it has a handler. This one carries on.
unsafe fn invalid_parameter() {
    let handler = INVALID_PARAMETER.load(std::sync::atomic::Ordering::Relaxed);
    if handler == 0 {
        crate::log!("crt: a function got an invalid argument");
    } else {
        type Handler = unsafe extern "win64" fn(*const u16, *const u16, *const u16, u32, usize);
        code::<Handler>(handler)(std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, 0);
    }
}

/// A lock that the thread holding it can take again, like a Windows critical
/// section. It's taken and released by separate calls, so the game can do so.
struct Lock {
    state: Mutex<(usize, u32)>,
    released: Condvar,
}

impl Lock {
    const fn new() -> Self {
        Self {
            state: Mutex::new((0, 0)),
            released: Condvar::new(),
        }
    }

    fn lock(&self) {
        let me = thread_token();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.1 == 0 {
                *state = (me, 1);
                return;
            }
            if state.0 == me {
                state.1 += 1;
                return;
            }
            state = self.released.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn unlock(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.1 > 0 && state.0 == thread_token() {
            state.1 -= 1;
            if state.1 == 0 {
                state.0 = 0;
                drop(state);
                self.released.notify_one();
            }
        }
    }
}

/// A number that's different for each running thread.
fn thread_token() -> usize {
    thread_local! {
        static TOKEN: u8 = const { 0 };
    }
    TOKEN.with(|token| token as *const u8 as usize)
}

/// Data that the game reads and writes directly, so Rust can't check it.
#[repr(transparent)]
struct Shared<T>(UnsafeCell<T>);

unsafe impl<T> Sync for Shared<T> {}

impl<T> Shared<T> {
    const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    fn get(&self) -> *mut T {
        self.0.get()
    }
}

/// The bytes of a C string, without its 0. Null is empty.
unsafe fn c_bytes<'a>(string: *const u8) -> &'a [u8] {
    if string.is_null() {
        return &[];
    }
    std::ffi::CStr::from_ptr(string.cast()).to_bytes()
}

/// The units of a wide string, without its 0. Null is empty.
unsafe fn w_units<'a>(string: *const u16) -> &'a [u16] {
    if string.is_null() {
        return &[];
    }
    let mut length = 0;
    while *string.add(length) != 0 {
        length += 1;
    }
    std::slice::from_raw_parts(string, length)
}

/// A narrow string as text: UTF-8, or Latin-1 if it isn't valid UTF-8.
fn text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// A wide string as text.
fn w_text(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}
