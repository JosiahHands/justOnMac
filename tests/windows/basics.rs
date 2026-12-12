//! A Windows program that checks what the loader sets up before and while
//! it runs: the TEB and PEB, its DLL, TLS, FLS and the last error. It exits
//! with 0 if everything is right, or the number of the first wrong check.
//! Its last argument chooses what it does.

#![no_std]
#![no_main]

mod common;

use common::*;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};

#[link(name = "helper", kind = "raw-dylib")]
unsafe extern "system" {
    fn helper_add(a: u64, b: u64) -> u64;
    fn helper_event(index: u32) -> u32;
    fn helper_event_count() -> u32;
    fn helper_tls_get() -> u64;
    fn helper_forwarded() -> u32;
    fn helper_crash_and_continue(_: usize) -> u32;
}

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    /// Nobody has this, so calling it stops the program.
    fn JustOnMacMissingFunction() -> u32;
}

#[link(name = "justonmac_no_such_dll", kind = "raw-dylib")]
unsafe extern "system" {
    fn FromADllThatIsntThere() -> u32;
}

unsafe extern "C" {
    static __ImageBase: u8;
}

// TLS variables and a TLS callback, like the Microsoft C runtime's.
#[unsafe(link_section = ".tls$AAA")]
#[used]
static mut TLS_START: u64 = 0;
#[unsafe(link_section = ".tls$B")]
#[used]
static mut TLS_VALUE: u64 = 0x0102_0304_0506_0708;
#[unsafe(link_section = ".tls$ZZZ")]
#[used]
static mut TLS_END: u64 = 0;
#[unsafe(no_mangle)]
static mut _tls_index: u32 = 0;

/// The reasons the TLS callback was called with, as digits.
static CALLBACKS: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn tls_callback(_module: usize, reason: u32, _reserved: usize) {
    CALLBACKS.store(CALLBACKS.load(SeqCst) * 10 + reason + 1, SeqCst);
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

static FLS_FREED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn fls_callback(value: usize) {
    FLS_FREED.fetch_add(value, SeqCst);
}

/// The PEB's module list entry for a DLL, by name.
unsafe fn find_module(name: &str) -> usize {
    unsafe {
        let head = read::<usize>(peb() + 0x18) + 0x10;
        let mut entry = read::<usize>(head);
        while entry != head {
            if unicode_is(entry + 0x58, name) {
                return entry;
            }
            entry = read::<usize>(entry);
        }
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn start(peb_argument: usize) -> u32 {
    unsafe {
        if last_argument_is("missing") {
            return JustOnMacMissingFunction();
        }
        if last_argument_is("missing-dll") {
            return FromADllThatIsntThere();
        }
        if last_argument_is("exit-thread") {
            ExitThread(43);
        }
        if last_argument_is("return") {
            return 42;
        }

        // The TEB and PEB.
        let teb = teb();
        check(teb != 0 && read::<usize>(teb + 0x30) == teb, 10);
        let tls_pointer: usize;
        core::arch::asm!("mov {}, gs:[0x58]", out(reg) tls_pointer);
        check(
            tls_pointer == read::<usize>(teb + 0x58) && tls_pointer != 0,
            11,
        );
        check(peb_argument == peb(), 12);
        let image_base = &raw const __ImageBase as usize;
        check(read::<usize>(peb() + 0x10) == image_base, 13);
        check(last_argument_is("basics"), 14);
        check(read::<u32>(peb() + 0x118) == 10, 15);
        let here = &raw const teb as usize;
        check(
            here < read::<usize>(teb + 0x8) && here > read::<usize>(teb + 0x10),
            16,
        );

        // The module lists: the program first, then its DLLs.
        let ldr = read::<usize>(peb() + 0x18);
        let first = read::<usize>(ldr + 0x10);
        check(read::<usize>(first + 0x30) == image_base, 20);
        check(unicode_is(first + 0x58, "basics.exe"), 21);
        let helper = find_module("helper.dll");
        check(helper != 0, 22);
        let helper_base = read::<usize>(helper + 0x30);
        // It asked for the same address as this program, so it moved.
        check(helper_base != 0x1_4000_0000 && helper_base != 0, 23);
        check(find_module("kernel32.dll") != 0, 24);
        check(find_module("ntdll.dll") != 0, 25);
        check(find_module("justonmac_no_such_dll.dll") != 0, 26);
        let mut base = 0;
        check(
            RtlPcToFileHeader(helper_add as *const () as usize, &mut base) == helper_base,
            27,
        );

        // The DLL: relocated, started, and its TLS callback first.
        check(helper_add(2, 3) == 108, 30);
        check(helper_event_count() == 2, 31);
        check(helper_event(0) == 101 && helper_event(1) == 1, 32);
        check(helper_tls_get() == 0x1122_3344_5566_7788, 33);

        // This program's TLS callback ran once, for the process, before this.
        check(CALLBACKS.load(SeqCst) == 2, 40);
        let offset = &raw const TLS_VALUE as usize - &raw const TLS_START as usize;
        let value = (tls_block(&raw const _tls_index) + offset) as *mut u64;
        check(*value == 0x0102_0304_0506_0708, 41);
        check(value as usize != &raw const TLS_VALUE as usize, 42);

        // The last error, also through a forwarded export.
        SetLastError(1234);
        check(GetLastError() == 1234, 50);
        check(read::<u32>(teb + 0x68) == 1234, 51);
        check(helper_forwarded() == 1234, 52);

        // TLS slots, including more than fit in the TEB.
        let mut slots = [0u32; 80];
        for (index, slot) in slots.iter_mut().enumerate() {
            *slot = TlsAlloc();
            check(*slot != u32::MAX, 60);
            check(TlsSetValue(*slot, index + 1000) != 0, 61);
        }
        for (index, &slot) in slots.iter().enumerate() {
            SetLastError(5);
            check(TlsGetValue(slot) == index + 1000, 62);
            check(GetLastError() == 0, 63);
        }
        check(
            read::<usize>(teb + 0x1480 + slots[0] as usize * 8) == 1000,
            64,
        );
        for &slot in &slots {
            check(TlsFree(slot) != 0, 65);
        }
        check(TlsFree(slots[0]) == 0, 66);
        let again = TlsAlloc();
        check(TlsGetValue(again) == 0, 67);

        // FLS: freeing a slot calls its callback with the value.
        let fls = FlsAlloc(Some(fls_callback));
        check(fls != u32::MAX && fls != 0, 70);
        check(FlsSetValue(fls, 55) != 0, 71);
        check(FlsGetValue(fls) == 55, 72);
        check(FlsFree(fls) != 0, 73);
        check(FLS_FREED.load(SeqCst) == 55, 74);

        // A crash that a vectored handler fixes.
        check(helper_crash_and_continue(0) == 77, 80);

        ExitProcess(0)
    }
}
