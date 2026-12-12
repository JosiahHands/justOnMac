//! A Windows DLL for the loader's tests. It's linked to load at the same
//! address as the test programs, so the loader has to move it. It has TLS
//! variables, a TLS callback, a DllMain and a forwarded export, and runs as
//! a Windows thread.

#![no_std]
#![no_main]

mod common;

use common::*;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};

/// What happened to the DLL: 100 plus the reason for TLS callbacks, and the
/// reason for DllMain.
static EVENTS: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
static EVENT_COUNT: AtomicUsize = AtomicUsize::new(0);

fn record(event: u32) {
    let at = EVENT_COUNT.fetch_add(1, SeqCst);
    if at < EVENTS.len() {
        EVENTS[at].store(event, SeqCst);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn helper_event(index: u32) -> u32 {
    EVENTS
        .get(index as usize)
        .map_or(0, |event| event.load(SeqCst))
}

#[unsafe(no_mangle)]
pub extern "system" fn helper_event_count() -> u32 {
    EVENT_COUNT.load(SeqCst) as u32
}

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(_module: usize, reason: u32, _reserved: usize) -> i32 {
    record(reason);
    1
}

// Absolute addresses in data, which only work after relocation.
fn add_one(value: u64) -> u64 {
    value + 1
}
fn add_two(value: u64) -> u64 {
    value + 2
}
static ADDERS: [fn(u64) -> u64; 2] = [add_one, add_two];

#[unsafe(no_mangle)]
pub extern "system" fn helper_add(a: u64, b: u64) -> u64 {
    let adders = core::hint::black_box(&ADDERS);
    adders[1](adders[0](a + b)) + 100
}

// TLS variables, set up like the Microsoft C runtime does.
#[unsafe(link_section = ".tls$AAA")]
#[used]
static mut TLS_START: u64 = 0;
#[unsafe(link_section = ".tls$B")]
#[used]
static mut TLS_VALUE: u64 = 0x1122_3344_5566_7788;
#[unsafe(link_section = ".tls$ZZZ")]
#[used]
static mut TLS_END: u64 = 0;
#[unsafe(no_mangle)]
static mut _tls_index: u32 = 0;

unsafe extern "system" fn tls_callback(_module: usize, reason: u32, _reserved: usize) {
    record(100 + reason);
}

#[unsafe(link_section = ".CRT$XLB")]
#[used]
static TLS_CALLBACKS: TlsCallback = tls_callback;
#[unsafe(link_section = ".CRT$XLZ")]
#[used]
static TLS_CALLBACKS_END: usize = 0;

#[unsafe(no_mangle)]
#[used]
static _tls_used: TlsDirectory = TlsDirectory {
    start: &raw const TLS_START as *const u8,
    end: &raw const TLS_END as *const u8,
    index: &raw const _tls_index,
    callbacks: &raw const TLS_CALLBACKS,
    zero_fill: 0,
    characteristics: 0,
};

fn tls_value() -> *mut u64 {
    unsafe {
        let offset = &raw const TLS_VALUE as usize - &raw const TLS_START as usize;
        (tls_block(&raw const _tls_index) + offset) as *mut u64
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn helper_tls_get() -> u64 {
    unsafe { *tls_value() }
}

#[unsafe(no_mangle)]
pub extern "system" fn helper_tls_set(value: u64) {
    unsafe { *tls_value() = value }
}

static FLS_FREED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn fls_callback(value: usize) {
    FLS_FREED.fetch_add(value, SeqCst);
}

static SHARED_TLS: AtomicU32 = AtomicU32::new(u32::MAX);
static SHARED_FLS: AtomicU32 = AtomicU32::new(u32::MAX);

/// A Windows thread for the in-process test. Returns 0 if everything it
/// checks is right, or the number of the first check that failed.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn helper_thread(parameter: usize) -> u32 {
    unsafe {
        let teb = teb();
        if teb == 0 || read::<usize>(teb + 0x30) != teb {
            return 1;
        }
        let tls_pointer: usize;
        core::arch::asm!("mov {}, gs:[0x58]", out(reg) tls_pointer);
        if tls_pointer != read::<usize>(teb + 0x58) {
            return 2;
        }
        // Each thread starts with the template's value.
        if helper_tls_get() != 0x1122_3344_5566_7788 {
            return 3;
        }
        helper_tls_set(parameter as u64);
        // The loader tells each DLL about the new thread.
        let attached = (0..helper_event_count()).any(|index| helper_event(index) == 2);
        if !attached {
            return 4;
        }
        SetLastError(parameter as u32);
        let slot = SHARED_TLS.load(SeqCst);
        if TlsGetValue(slot) != 0 || TlsSetValue(slot, parameter) == 0 {
            return 5;
        }
        let fls = SHARED_FLS.load(SeqCst);
        if FlsSetValue(fls, parameter) == 0 {
            return 6;
        }
        // Another thread mustn't change this one's values.
        for _ in 0..200_000 {
            core::hint::spin_loop();
        }
        if TlsGetValue(slot) != parameter
            || GetLastError() != 0
            || helper_tls_get() != parameter as u64
            || FlsGetValue(fls) != parameter
        {
            return 7;
        }
        // The stack the TEB describes is the one this runs on.
        let here = &raw const slot as usize;
        if here > read::<usize>(teb + 0x8) || here < read::<usize>(teb + 0x10) {
            return 8;
        }
        0
    }
}

/// Sets up the TLS and FLS slots that `helper_thread` uses.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn helper_prepare() -> u32 {
    unsafe {
        SHARED_TLS.store(TlsAlloc(), SeqCst);
        SHARED_FLS.store(FlsAlloc(Some(fls_callback)), SeqCst);
        SHARED_TLS.load(SeqCst)
    }
}

/// How much FLS data the callback has freed.
#[unsafe(no_mangle)]
pub extern "system" fn helper_fls_freed() -> usize {
    FLS_FREED.load(SeqCst)
}

/// The thread's ID, from its TEB.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn helper_thread_id(_: usize) -> u32 {
    unsafe { read::<u32>(teb() + 0x48) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn helper_exit_thread(parameter: usize) -> u32 {
    unsafe { ExitThread(parameter as u32 + 1) }
}

/// Reads address 8, which crashes. A vectored handler skips the read and
/// makes its result 77.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn helper_crash_and_continue(_: usize) -> u32 {
    unsafe {
        let handler = AddVectoredExceptionHandler(1, skip_crash);
        let value: u32;
        // mov eax, [rcx]: 2 bytes.
        core::arch::asm!("mov eax, dword ptr [rcx]", in("rcx") 8usize, out("eax") value);
        RemoveVectoredExceptionHandler(handler);
        value
    }
}

unsafe extern "system" fn skip_crash(pointers: *mut ExceptionPointers) -> i32 {
    unsafe {
        let record = &*(*pointers).record;
        let context = &mut *(*pointers).context;
        if record.code != STATUS_ACCESS_VIOLATION || record.info[1] != 8 {
            return 0;
        }
        context.rip += 2;
        context.regs[RAX] = 77;
        -1
    }
}
