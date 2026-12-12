//! Shared by the Windows test programs. They don't use Rust's standard
//! library or a C runtime. Most checks use only the Windows functions that
//! the loader itself provides, so they test the loader on its own; the rest
//! say which of our other DLLs they use.

#![allow(
    dead_code,
    non_snake_case,
    non_upper_case_globals,
    clippy::missing_safety_doc
)]

use core::arch::asm;
use core::ffi::c_void;

pub type Handler = unsafe extern "system" fn(*mut ExceptionPointers) -> i32;

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    pub fn ExitProcess(code: u32) -> !;
    pub fn ExitThread(code: u32) -> !;
    pub fn GetLastError() -> u32;
    pub fn SetLastError(code: u32);
    pub fn TlsAlloc() -> u32;
    pub fn TlsFree(index: u32) -> i32;
    pub fn TlsGetValue(index: u32) -> usize;
    pub fn TlsSetValue(index: u32, value: usize) -> i32;
    pub fn FlsAlloc(callback: Option<unsafe extern "system" fn(usize)>) -> u32;
    pub fn FlsFree(index: u32) -> i32;
    pub fn FlsGetValue(index: u32) -> usize;
    pub fn FlsSetValue(index: u32, value: usize) -> i32;
    pub fn RaiseException(code: u32, flags: u32, count: u32, arguments: *const usize);
    pub fn AddVectoredExceptionHandler(first: u32, handler: Handler) -> usize;
    pub fn RemoveVectoredExceptionHandler(handle: usize) -> u32;
    pub fn SetUnhandledExceptionFilter(filter: Option<Handler>) -> usize;
    pub fn RtlCaptureContext(context: *mut Context);
    pub fn RtlLookupFunctionEntry(pc: usize, base: *mut usize, history: usize) -> usize;
    pub fn RtlVirtualUnwind(
        kind: u32,
        base: usize,
        pc: usize,
        function: usize,
        context: *mut Context,
        data: *mut usize,
        frame: *mut usize,
        pointers: usize,
    ) -> usize;
    pub fn RtlUnwindEx(
        frame: usize,
        target: usize,
        record: *mut ExceptionRecord,
        value: usize,
        context: *mut Context,
        history: usize,
    );
    pub fn RtlPcToFileHeader(pc: usize, base: *mut usize) -> usize;
    pub fn RtlCaptureStackBackTrace(
        skip: u32,
        count: u32,
        trace: *mut usize,
        hash: *mut u32,
    ) -> u16;
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Context {
    pub home: [u64; 6],
    pub flags: u32,
    pub mx_csr: u32,
    pub segments: [u16; 6],
    pub eflags: u32,
    pub debug: [u64; 6],
    pub regs: [u64; 16],
    pub rip: u64,
    pub float: [u8; 512],
    pub vector: [u8; 416],
    pub vector_control: u64,
    pub debug_control: [u64; 5],
}

pub const RAX: usize = 0;
pub const RSP: usize = 4;

#[repr(C)]
pub struct ExceptionRecord {
    pub code: u32,
    pub flags: u32,
    pub next: usize,
    pub address: usize,
    pub count: u32,
    pub info: [usize; 15],
}

#[repr(C)]
pub struct DispatcherContext {
    pub control_pc: usize,
    pub image_base: usize,
    pub function_entry: usize,
    pub establisher_frame: usize,
    pub target_ip: usize,
    pub context_record: *mut Context,
    pub language_handler: usize,
    pub handler_data: usize,
    pub history_table: usize,
    pub scope_index: u32,
    pub fill: u32,
}

#[repr(C)]
pub struct ExceptionPointers {
    pub record: *mut ExceptionRecord,
    pub context: *mut Context,
}

pub const EXCEPTION_UNWINDING: u32 = 2;
pub const EXCEPTION_TARGET_UNWIND: u32 = 0x20;
pub const STATUS_ACCESS_VIOLATION: u32 = 0xc000_0005;

/// A Windows TLS directory, which the linker finds by this name.
#[repr(C)]
pub struct TlsDirectory {
    pub start: *const u8,
    pub end: *const u8,
    pub index: *const u32,
    pub callbacks: *const TlsCallback,
    pub zero_fill: u32,
    pub characteristics: u32,
}

unsafe impl Sync for TlsDirectory {}

pub type TlsCallback = unsafe extern "system" fn(usize, u32, usize);

/// This thread's TLS block for the module whose index is at `index`.
pub unsafe fn tls_block(index: *const u32) -> usize {
    let array: usize;
    unsafe {
        asm!("mov {}, gs:[0x58]", out(reg) array);
        let index = core::ptr::read_volatile(index) as usize;
        *(array as *const usize).add(index)
    }
}

pub fn teb() -> usize {
    let teb: usize;
    unsafe { asm!("mov {}, gs:[0x30]", out(reg) teb) };
    teb
}

pub unsafe fn read<T: Copy>(address: usize) -> T {
    unsafe { core::ptr::read_unaligned(address as *const T) }
}

pub fn peb() -> usize {
    unsafe { read(teb() + 0x60) }
}

/// Whether a UNICODE_STRING holds this ASCII text, ignoring case.
pub unsafe fn unicode_is(string: usize, text: &str) -> bool {
    unsafe {
        let length = read::<u16>(string) as usize / 2;
        let buffer = read::<usize>(string + 8);
        length == text.len()
            && text.bytes().enumerate().all(|(index, byte)| {
                let wide = read::<u16>(buffer + index * 2);
                wide < 128 && (wide as u8).eq_ignore_ascii_case(&byte)
            })
    }
}

/// Whether the command line's last word is `word`.
pub fn last_argument_is(word: &str) -> bool {
    unsafe {
        let line = read::<usize>(peb() + 0x20) + 0x70;
        let length = read::<u16>(line) as usize / 2;
        let buffer = read::<usize>(line + 8);
        let mut start = length;
        while start > 0 && read::<u16>(buffer + (start - 1) * 2) != b' ' as u16 {
            start -= 1;
        }
        length - start == word.len()
            && word
                .bytes()
                .enumerate()
                .all(|(index, byte)| read::<u16>(buffer + (start + index) * 2) == byte as u16)
    }
}

/// Ends the program with `code` if `ok` is false, so the test shows which
/// check failed.
pub fn check(ok: bool, code: u32) {
    if !ok {
        unsafe { ExitProcess(code) }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    unsafe { ExitProcess(101) }
}

// Without a C runtime, these are ours. Volatile writes stop the compiler
// from turning the loops back into calls to themselves.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(to: *mut c_void, from: *const c_void, count: usize) -> *mut c_void {
    let (to, from) = (to as *mut u8, from as *const u8);
    for index in 0..count {
        unsafe { core::ptr::write_volatile(to.add(index), *from.add(index)) };
    }
    to.cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(
    to: *mut c_void,
    from: *const c_void,
    count: usize,
) -> *mut c_void {
    let (to, from) = (to as *mut u8, from as *const u8);
    if (to as usize) < (from as usize) {
        for index in 0..count {
            unsafe { core::ptr::write_volatile(to.add(index), *from.add(index)) };
        }
    } else {
        for index in (0..count).rev() {
            unsafe { core::ptr::write_volatile(to.add(index), *from.add(index)) };
        }
    }
    to.cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(to: *mut c_void, value: i32, count: usize) -> *mut c_void {
    let bytes = to as *mut u8;
    for index in 0..count {
        unsafe { core::ptr::write_volatile(bytes.add(index), value as u8) };
    }
    to
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, count: usize) -> i32 {
    let (a, b) = (a as *const u8, b as *const u8);
    for index in 0..count {
        let (x, y) = unsafe { (*a.add(index), *b.add(index)) };
        if x != y {
            return x as i32 - y as i32;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub static _fltused: i32 = 0;

pub fn as_ptr<T>(value: &T) -> *const c_void {
    value as *const T as *const c_void
}
