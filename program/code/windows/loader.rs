//! Loads the game's .exe and .dll files into this process and starts the
//! game, like Windows does when a program starts. It gives each Windows
//! thread its environment, and turns crashes into Windows exceptions that the
//! game's own handlers can catch. See mod.rs for the shared contract.
//!
//! # Windows threads
//!
//! Windows code finds its thread's environment block (the TEB) through the
//! `gs` register: `gs:[0x30]` points to the TEB, and `gs:[0x58]` to the
//! thread's TLS blocks, the variables each thread has its own copy of. On
//! macOS, `gs` points to each thread's table of pthread values instead.
//! macOS keeps slot 6 (`gs:[0x30]`) free for Windows code, and slot 11
//! (`gs:[0x58]`) belongs to `ttyname`, which nothing here uses, so the TEB
//! and TLS pointers go there. Rosetta supports both. The only other part the
//! game reads is `gs:[0x10]`, Windows' stack limit, in `__chkstk`. macOS keeps
//! a small number there, so the game skips its stack probes, which macOS
//! stacks don't need.
//!
//! # Exceptions
//!
//! Crashes, such as reading a bad address, arrive as signals. The signal
//! handler copies the registers into a Windows CONTEXT on the thread's stack
//! and returns to the dispatcher, which calls the game's handlers in the same
//! order as Windows: vectored handlers, then each stack frame's handler, found
//! with the module's unwind tables, then the unhandled exception filter.
//!
//! Our Rust code has no Windows unwind tables, so the game's code can't
//! unwind through it. Handlers are called through `jom_call_with_frame`, a
//! small assembly function that has unwind information. It leads straight
//! back to the code that raised the exception, so the game sees the same
//! stack as it would on Windows.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::arch::{asm, global_asm, naked_asm};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::Duration;
use std::{env, fs, mem, ptr, thread};

use super::{Drives, Export};

/// The exit code when the game calls a Windows function that we don't have.
pub const MISSING_EXIT_CODE: i32 = 3;

// ---------------------------------------------------------------------------
// The interface for the other files
// ---------------------------------------------------------------------------

/// The Windows functions the loader provides.
pub fn exports() -> Vec<Export> {
    let mut list = Vec::new();
    let mut add = |dlls: &[&'static str], name: &'static str, address: usize| {
        for &dll in dlls {
            list.push(Export { dll, name, address });
        }
    };
    const K: &[&str] = &["kernel32.dll"];
    const N: &[&str] = &["ntdll.dll"];
    const KN: &[&str] = &["kernel32.dll", "ntdll.dll"];

    add(K, "GetLastError", get_last_error as *const () as usize);
    add(K, "SetLastError", set_last_error_win as *const () as usize);
    add(
        N,
        "RtlGetLastWin32Error",
        get_last_error as *const () as usize,
    );
    add(
        N,
        "RtlSetLastWin32Error",
        set_last_error_win as *const () as usize,
    );

    add(K, "TlsAlloc", tls_alloc as *const () as usize);
    add(K, "TlsFree", tls_free as *const () as usize);
    add(K, "TlsGetValue", tls_get_value as *const () as usize);
    add(K, "TlsSetValue", tls_set_value as *const () as usize);
    add(K, "FlsAlloc", fls_alloc as *const () as usize);
    add(K, "FlsFree", fls_free as *const () as usize);
    add(K, "FlsGetValue", fls_get_value as *const () as usize);
    add(K, "FlsSetValue", fls_set_value as *const () as usize);

    add(K, "RaiseException", raise_exception as *const () as usize);
    add(
        N,
        "RtlRaiseException",
        rtl_raise_exception as *const () as usize,
    );
    add(KN, "RtlUnwind", rtl_unwind as *const () as usize);
    add(KN, "RtlUnwindEx", rtl_unwind_ex as *const () as usize);
    add(
        KN,
        "RtlCaptureContext",
        rtl_capture_context as *const () as usize,
    );
    add(
        KN,
        "RtlRestoreContext",
        rtl_restore_context as *const () as usize,
    );
    add(
        KN,
        "RtlLookupFunctionEntry",
        rtl_lookup_function_entry as *const () as usize,
    );
    add(
        KN,
        "RtlVirtualUnwind",
        rtl_virtual_unwind as *const () as usize,
    );
    add(
        KN,
        "RtlPcToFileHeader",
        rtl_pc_to_file_header as *const () as usize,
    );
    add(
        KN,
        "RtlCaptureStackBackTrace",
        rtl_capture_stack_back_trace as *const () as usize,
    );
    add(
        KN,
        "RtlAddFunctionTable",
        rtl_add_function_table as *const () as usize,
    );
    add(
        KN,
        "RtlDeleteFunctionTable",
        rtl_delete_function_table as *const () as usize,
    );
    add(
        KN,
        "RtlInstallFunctionTableCallback",
        rtl_install_function_table_callback as *const () as usize,
    );

    add(
        K,
        "SetUnhandledExceptionFilter",
        set_unhandled_exception_filter as *const () as usize,
    );
    add(
        K,
        "UnhandledExceptionFilter",
        unhandled_exception_filter as *const () as usize,
    );
    add(
        K,
        "AddVectoredExceptionHandler",
        add_vectored_handler as *const () as usize,
    );
    add(
        N,
        "RtlAddVectoredExceptionHandler",
        add_vectored_handler as *const () as usize,
    );
    add(
        K,
        "RemoveVectoredExceptionHandler",
        remove_vectored_handler as *const () as usize,
    );
    add(
        N,
        "RtlRemoveVectoredExceptionHandler",
        remove_vectored_handler as *const () as usize,
    );
    add(
        K,
        "AddVectoredContinueHandler",
        add_continue_handler as *const () as usize,
    );
    add(
        N,
        "RtlAddVectoredContinueHandler",
        add_continue_handler as *const () as usize,
    );
    add(
        K,
        "RemoveVectoredContinueHandler",
        remove_continue_handler as *const () as usize,
    );
    add(
        N,
        "RtlRemoveVectoredContinueHandler",
        remove_continue_handler as *const () as usize,
    );

    add(K, "ExitProcess", exit_process_win as *const () as usize);
    add(
        N,
        "RtlExitUserProcess",
        exit_process_win as *const () as usize,
    );
    add(K, "ExitThread", exit_thread as *const () as usize);
    add(N, "RtlExitUserThread", exit_thread as *const () as usize);
    add(
        K,
        "DisableThreadLibraryCalls",
        disable_thread_library_calls as *const () as usize,
    );
    add(
        N,
        "LdrDisableThreadCalloutsForDll",
        ldr_disable_thread_callouts as *const () as usize,
    );
    list
}

/// The folder for C: when nobody chooses one: JUSTONMAC_DRIVE_C if it isn't
/// empty, or
/// justOnMac's folder in Application Support.
pub fn default_drive_c() -> PathBuf {
    let chosen = env::var_os("JUSTONMAC_DRIVE_C").filter(|drive| !drive.is_empty());
    chosen.map_or_else(
        || {
            let home = env::home_dir().unwrap_or_else(env::temp_dir);
            home.join("Library/Application Support/justOnMac/drive_c")
        },
        PathBuf::from,
    )
}

/// Where Windows paths point on this Mac. `start` sets this once. Asking
/// before `start` fixes the drives for good, so code that runs before it
/// uses [`default_drive_c`] instead.
pub fn drives() -> &'static Drives {
    DRIVES.get_or_init(|| Drives {
        c: default_drive_c(),
        s: PathBuf::from("/"),
    })
}

/// Whether the game's log is on (JUSTONMAC_LOG=1).
pub fn logging() -> bool {
    match LOGGING.load(Relaxed) {
        0 => {
            let on = env::var_os("JUSTONMAC_LOG").is_some_and(|value| value == "1");
            LOGGING.store(if on { 2 } else { 1 }, Relaxed);
            on
        }
        state => state == 2,
    }
}

/// Writes a line to the game's log, which is what this process prints.
pub fn write_log(line: &str) {
    let teb = current_teb();
    let id = if teb == 0 {
        0
    } else {
        // SAFETY: a TEB is mapped for as long as its thread runs.
        unsafe { read::<u32>(teb + TEB_THREAD_ID) }
    };
    let _ = writeln!(io::stderr().lock(), "[{id:04x}] {line}");
}

/// Windows' last error for this thread, like `GetLastError`.
pub fn last_error() -> u32 {
    let teb = current_teb();
    if teb == 0 {
        return LAST_ERROR.with(Cell::get);
    }
    // SAFETY: a TEB is mapped for as long as its thread runs.
    unsafe { read::<u32>(teb + TEB_LAST_ERROR) }
}

/// Sets Windows' last error for this thread, like `SetLastError`.
pub fn set_last_error(code: u32) {
    let teb = current_teb();
    if teb == 0 {
        LAST_ERROR.with(|error| error.set(code));
        return;
    }
    // SAFETY: a TEB is mapped for as long as its thread runs.
    unsafe { write::<u32>(teb + TEB_LAST_ERROR, code) }
}

/// Starts a Windows thread at `start(parameter)` with its own Windows thread
/// environment, like `CreateThread`. Returns its thread ID and the macOS
/// thread. `stack_size` 0 means the default.
pub fn new_thread(
    start: usize,
    parameter: usize,
    stack_size: usize,
) -> std::io::Result<(u32, std::thread::JoinHandle<u32>)> {
    let id = next_thread_id();
    // Our own code also runs on this stack, so it gets some extra room.
    let reserve = STACK_RESERVE.load(Relaxed).max(1 << 20);
    let size = (stack_size.max(reserve) + (256 << 10)).next_multiple_of(64 << 10);
    STARTING.fetch_add(1, SeqCst);
    let thread = thread::Builder::new()
        .name(format!("Windows thread {id:#x}"))
        .stack_size(size)
        // SAFETY: the caller gives a Windows thread function.
        .spawn(move || unsafe { run_windows_thread(id, start, parameter) })
        .inspect_err(|_| {
            STARTING.fetch_sub(1, SeqCst);
        })?;
    Ok((id, thread))
}

/// How many threads have a Windows environment, counting those from
/// `new_thread` that are still setting theirs up. It's one moment's count:
/// a starting thread moves from STARTING to THREADS under THREADS' lock, and
/// a thread is still listed when it starts another.
pub fn windows_threads() -> usize {
    let threads = lock(&THREADS);
    threads.len() + STARTING.load(SeqCst)
}

/// The ID of the Windows thread this runs on.
pub fn thread_id() -> u32 {
    ensure_windows_thread();
    // SAFETY: this thread has a TEB now.
    unsafe { read::<u32>(current_teb() + TEB_THREAD_ID) }
}

/// The ID of the Windows thread this runs on, if it is one. Unlike
/// [`thread_id`], this doesn't give a Mac thread a Windows environment.
pub fn current_thread_id() -> Option<u32> {
    let teb = current_teb();
    // SAFETY: a TEB is mapped while its thread runs.
    (teb != 0).then(|| unsafe { read::<u32>(teb + TEB_THREAD_ID) })
}

/// Gives the thread this runs on a Windows thread environment, if it doesn't
/// have one, so it can run the game's code. A macOS thread, such as one that
/// calls back for audio, needs this before it calls the game. Its DLLs get
/// `DLL_THREAD_ATTACH`, but not `DLL_THREAD_DETACH` when it ends.
pub fn ensure_windows_thread() {
    if current_teb() != 0 {
        return;
    }
    let id = next_thread_id();
    let _lock = loader_lock();
    // SAFETY: this thread has no TEB, and the loader lock is held.
    unsafe {
        let info = setup_thread(id, true);
        ADOPTED.with(|adopted| adopted.0.set(info as usize));
        thread_attach_all();
    }
}

/// Loads a DLL, such as "fmod_studio_F.dll", from the game's folder or ours.
/// Returns its base address, which is also its module handle. Our own Rust
/// DLLs come first, so they replace Windows' own. A path, such as
/// `S:\...\x.dll`, loads that file.
pub fn load_library(name: &str) -> Option<usize> {
    ensure_windows_thread();
    let _lock = loader_lock();
    let module = match load_dependency(name, false) {
        Ok(module) => module,
        Err(error) => {
            crate::log!("LoadLibrary {name}: {error}");
            return None;
        }
    };
    if let Err(error) = finish_loads(0) {
        crate::log!("LoadLibrary {name}: {error}");
        free_module(&module);
        return None;
    }
    Some(module.base)
}

/// A loaded module's handle. `None` means the game's .exe.
pub fn module_handle(name: Option<&str>) -> Option<usize> {
    let modules = MODULES.read().unwrap_or_else(|error| error.into_inner());
    match name {
        None => modules.iter().find(|module| module.is_exe),
        Some(name) => {
            let wanted = dll_key(name);
            modules.iter().find(|module| module.name == wanted)
        }
    }
    .map(|module| module.base)
}

/// A function or data that a loaded module exports, by name or "#ordinal".
pub fn proc_address(module: usize, name: &str) -> Option<usize> {
    let module = module_by_base(module)?;
    if module.builtin {
        let found = resolve(&module, name);
        if found.is_none() {
            crate::log!("GetProcAddress: {}!{name} is missing", module.name);
        }
        return found;
    }
    // A forwarded export can load another DLL, which must be started before
    // anyone calls into it.
    ensure_windows_thread();
    let _lock = loader_lock();
    let found = resolve(&module, name);
    if let Err(error) = finish_loads(0) {
        crate::log!("GetProcAddress: {}!{name}: {error}", module.name);
        return None;
    }
    if found.is_none() {
        crate::log!("GetProcAddress: {}!{name} is missing", module.name);
    }
    found
}

/// The Mac path of a loaded module's file. Our own DLLs are in C:'s
/// `windows/system32` folder, even though they aren't files.
pub fn module_path(module: usize) -> Option<std::path::PathBuf> {
    module_by_base(module).map(|module| module.path.clone())
}

/// The module that has `address` in its image, by its handle.
pub fn module_containing(address: usize) -> Option<usize> {
    module_at(address).map(|module| module.base)
}

/// The start and size of the module image that has `address`.
pub fn module_range(address: usize) -> Option<(usize, usize)> {
    module_at(address).map(|module| (module.base, module.size))
}

/// Finds a module with `find`, which gives its handle, and counts another
/// use of it, like `GetModuleHandleEx` does, so it needs one more
/// `free_library`. `pin` keeps it loaded for good instead, and `count` false
/// only finds it. The loader lock is held throughout, so `free_library` can't
/// unload it in between.
pub fn reference_module(
    find: impl FnOnce() -> Option<usize>,
    count: bool,
    pin: bool,
) -> Option<usize> {
    let _lock = loader_lock();
    let module = module_by_base(find()?)?;
    if pin {
        module.pinned.store(true, Relaxed);
    } else if count {
        module.refs.fetch_add(1, Relaxed);
    }
    Some(module.base)
}

/// Frees a module loaded with `load_library`.
pub fn free_library(module: usize) -> bool {
    let _lock = loader_lock();
    let Some(module) = module_by_base(module) else {
        return false;
    };
    free_module(&module);
    true
}

/// Sets up the Windows process: the PEB, the exception handlers and this
/// thread's environment. Only the first call does anything, so its drives
/// are the ones used.
pub fn start(drives: Drives) {
    if let Err(drives) = DRIVES.set(drives)
        && DRIVES
            .get()
            .is_some_and(|set| set.c != drives.c || set.s != drives.s)
    {
        eprintln!("justOnMac: the Windows drives were already chosen, so {drives:?} isn't used");
    }
    START.call_once(|| {
        // SAFETY: this runs once, before any Windows code.
        unsafe {
            let peb = map_zeroed(0x1000);
            let ldr = map_zeroed(0x1000);
            write::<u32>(ldr, 0x58);
            write::<u8>(ldr + 4, 1);
            for head in [LDR_LOAD_ORDER, LDR_MEMORY_ORDER, LDR_INIT_ORDER] {
                list_init(ldr + head);
            }
            write(peb + PEB_LDR, ldr);
            let processors = thread::available_parallelism().map_or(4, |count| count.get());
            write::<u32>(peb + 0xb8, processors as u32);
            write::<u32>(peb + 0x118, 10);
            write::<u32>(peb + 0x11c, 0);
            write::<u16>(peb + 0x120, 19045);
            write::<u32>(peb + 0x124, 2);
            write::<u32>(peb + 0x2c0, 1);
            write(peb + PEB_PARAMETERS, process_parameters(None, &[]));
            PEB.store(peb, Release);

            add_code_range(
                &raw const jom_unwind_base as usize,
                &raw const jom_unwind_end as usize,
                &raw const jom_function_table as usize,
                1,
                RANGE_OURS,
            );
            for dll in ["ntdll.dll", "kernel32.dll", "kernelbase.dll"] {
                let _lock = loader_lock();
                let _ = builtin_module(dll);
            }
            install_signal_handlers();
        }
        ensure_windows_thread();
        super::connect();
    });
}

/// Runs a Windows program in this process, like Windows starting it. This
/// never returns: the process ends when the program does.
pub fn run(exe: &Path, args: &[String], drives: Drives) -> ! {
    start(drives);
    let entry = match start_program(exe, args) {
        Ok(entry) => entry,
        Err(error) => {
            eprintln!("justOnMac: {error}");
            exit_now(1);
        }
    };
    crate::log!("starting the program at {}", describe_address(entry));
    let info = current_info();
    // SAFETY: the entry point is the program's, and this is its main thread.
    let code = unsafe { jom_call_entry(entry, PEB.load(Relaxed), &raw mut (*info).exit_rsp) };
    // SAFETY: this thread's info stays until it ends.
    if unsafe { (*info).exited } {
        // The main thread called ExitThread, so the program runs until its
        // other threads end. Threads waiting for this one wake now.
        super::kernel32::thread_ended(thread_id(), code);
        while windows_threads() > 1 {
            thread::sleep(Duration::from_millis(20));
        }
    }
    exit_process(code as i32)
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

mod sys {
    use std::ffi::{c_int, c_void};

    pub const PROT_READ: c_int = 1;
    pub const PROT_WRITE: c_int = 2;
    pub const PROT_EXEC: c_int = 4;
    pub const MAP_PRIVATE: c_int = 0x2;
    pub const MAP_ANON: c_int = 0x1000;
    pub const SA_ONSTACK: c_int = 0x1;
    pub const SA_SIGINFO: c_int = 0x40;
    pub const SIGILL: c_int = 4;
    pub const SIGTRAP: c_int = 5;
    pub const SIGFPE: c_int = 8;
    pub const SIGBUS: c_int = 10;
    pub const SIGSEGV: c_int = 11;

    #[repr(C)]
    pub struct SigAction {
        pub handler: usize,
        pub mask: u32,
        pub flags: c_int,
    }

    #[repr(C)]
    pub struct SigInfo {
        pub signo: c_int,
        pub errno: c_int,
        pub code: c_int,
        pub pid: c_int,
        pub uid: u32,
        pub status: c_int,
        pub address: usize,
    }

    unsafe extern "C" {
        pub fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
        pub fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        pub fn sigaction(signal: c_int, new: *const SigAction, old: *mut SigAction) -> c_int;
        pub fn pthread_self() -> usize;
        pub fn pthread_get_stackaddr_np(thread: usize) -> *mut c_void;
        pub fn pthread_get_stacksize_np(thread: usize) -> usize;
        pub fn pthread_exit(value: *mut c_void) -> !;
        pub fn getpid() -> c_int;
        pub fn write(fd: c_int, data: *const c_void, len: usize) -> isize;
        pub fn _exit(code: c_int) -> !;
    }
}

/// Reads a value at an address, which doesn't need to be aligned.
///
/// # Safety
/// The address must be readable.
unsafe fn read<T: Copy>(address: usize) -> T {
    // SAFETY: the caller checks the address.
    unsafe { ptr::read_unaligned(address as *const T) }
}

/// # Safety
/// The address must be writable.
unsafe fn write<T>(address: usize, value: T) {
    // SAFETY: the caller checks the address.
    unsafe { ptr::write_unaligned(address as *mut T, value) }
}

/// A NUL-terminated string in memory.
///
/// # Safety
/// The address must point to a NUL-terminated string.
unsafe fn c_string(address: usize) -> String {
    // SAFETY: the caller checks the address.
    let text = unsafe { std::ffi::CStr::from_ptr(address as *const std::ffi::c_char) };
    text.to_string_lossy().into_owned()
}

/// New memory, filled with zeros. Never fails: running out stops the game.
fn map_zeroed(size: usize) -> usize {
    // SAFETY: this asks for new memory, which can't affect anything else.
    let memory = unsafe {
        sys::mmap(
            ptr::null_mut(),
            size.next_multiple_of(PAGE),
            sys::PROT_READ | sys::PROT_WRITE,
            sys::MAP_PRIVATE | sys::MAP_ANON,
            -1,
            0,
        )
    };
    if memory as isize == -1 {
        eprintln!("justOnMac: out of memory");
        exit_now(1);
    }
    memory as usize
}

const PAGE: usize = 0x1000;

fn exit_now(code: i32) -> ! {
    let _ = io::stderr().flush();
    // SAFETY: this ends the process straight away, like TerminateProcess.
    unsafe { sys::_exit(code) }
}

/// Writes a message from a signal handler, which can't use the Rust printing
/// functions safely.
fn signal_safe_print(parts: &[&[u8]], number: Option<usize>) {
    let mut buffer = [0u8; 256];
    let mut length = 0;
    let mut push = |byte: u8| {
        if length < buffer.len() {
            buffer[length] = byte;
            length += 1;
        }
    };
    for part in parts {
        for &byte in *part {
            push(byte);
        }
    }
    if let Some(number) = number {
        push(b'0');
        push(b'x');
        for shift in (0..16).rev() {
            push(b"0123456789abcdef"[(number >> (shift * 4)) & 0xf]);
        }
    }
    push(b'\n');
    // SAFETY: write is allowed in a signal handler.
    unsafe { sys::write(2, buffer.as_ptr().cast(), length) };
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Windows' own lowercase name for a DLL, such as "kernel32.dll".
fn dll_key(name: &str) -> String {
    let file = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let mut key = file.trim_end_matches('.').to_ascii_lowercase();
    if !file.contains('.') {
        key.push_str(".dll");
    }
    key
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Writes a UNICODE_STRING that points to a new copy of `text`.
///
/// # Safety
/// `at` must point to 16 writable bytes.
unsafe fn write_unicode_string(at: usize, text: &str) {
    let wide = utf16(text).leak();
    let bytes = (wide.len() - 1) * 2;
    // SAFETY: the caller checks `at`.
    unsafe {
        write::<u16>(at, bytes as u16);
        write::<u16>(at + 2, (bytes + 2) as u16);
        write::<usize>(at + 8, wide.as_ptr() as usize);
    }
}

/// The Windows path of a Mac path, using the drives from `start`.
fn windows_name(path: &Path) -> String {
    let drives = drives();
    let mut roots = [('S', &drives.s), ('C', &drives.c)];
    // The deeper folder wins, if one is inside the other.
    roots.sort_by_key(|(_, root)| std::cmp::Reverse(root.components().count()));
    for (letter, root) in roots {
        if let Ok(rest) = path.strip_prefix(root) {
            let rest = rest.to_string_lossy().replace('/', "\\");
            return format!("{letter}:\\{rest}");
        }
    }
    format!("Z:{}", path.to_string_lossy().replace('/', "\\"))
}

/// The Mac path of a Windows path on one of the drives from `start`.
fn mac_name(windows: &str) -> Option<PathBuf> {
    let windows = windows.strip_prefix("\\\\?\\").unwrap_or(windows);
    if windows.starts_with('/') {
        return Some(PathBuf::from(windows));
    }
    let bytes = windows.as_bytes();
    if bytes.len() < 3 || bytes[1] != b':' || !matches!(bytes[2], b'\\' | b'/') {
        return None;
    }
    let root = match bytes[0].to_ascii_uppercase() {
        b'C' => drives().c.clone(),
        b'S' => drives().s.clone(),
        b'Z' => PathBuf::from("/"),
        _ => return None,
    };
    let mut path = root;
    for part in windows[3..]
        .split(['\\', '/'])
        .filter(|part| !part.is_empty())
    {
        path.push(part);
    }
    Some(path)
}

/// Finds a file by name in a folder, ignoring case like Windows.
fn find_file(folder: &Path, name: &str) -> Option<PathBuf> {
    let exact = folder.join(name);
    if exact.is_file() {
        return Some(exact);
    }
    fs::read_dir(folder)
        .ok()?
        .filter_map(|entry| entry.ok())
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(name)
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
}

// ---------------------------------------------------------------------------
// Process state
// ---------------------------------------------------------------------------

static DRIVES: OnceLock<Drives> = OnceLock::new();
static START: std::sync::Once = std::sync::Once::new();
static LOGGING: AtomicU8 = AtomicU8::new(0);
static PEB: AtomicUsize = AtomicUsize::new(0);
static STACK_RESERVE: AtomicUsize = AtomicUsize::new(0);
static NEXT_THREAD_ID: AtomicU32 = AtomicU32::new(0x100);
/// Threads from `new_thread` that haven't set up their environment yet, so
/// they aren't in THREADS.
static STARTING: AtomicUsize = AtomicUsize::new(0);
static EXITING: AtomicBool = AtomicBool::new(false);
static EXIT_CODE: AtomicI32 = AtomicI32::new(0);
/// Folders that LoadLibrary searches, after ours. The game's folder first.
static SEARCH_FOLDERS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

thread_local! {
    static LAST_ERROR: Cell<u32> = const { Cell::new(0) };
    static ADOPTED: Adopted = const { Adopted(Cell::new(0)) };
}

fn next_thread_id() -> u32 {
    NEXT_THREAD_ID.fetch_add(4, Relaxed)
}

const PEB_IMAGE_BASE: usize = 0x10;
const PEB_LDR: usize = 0x18;
const PEB_PARAMETERS: usize = 0x20;
const LDR_LOAD_ORDER: usize = 0x10;
const LDR_MEMORY_ORDER: usize = 0x20;
const LDR_INIT_ORDER: usize = 0x30;

/// # Safety
/// `head` must point to a writable LIST_ENTRY.
unsafe fn list_init(head: usize) {
    // SAFETY: the caller checks `head`.
    unsafe {
        write(head, head);
        write(head + 8, head);
    }
}

/// Puts `entry` just before `head` in its list. With the list's head, that
/// makes it the last entry; with the first entry, it makes it the first.
///
/// # Safety
/// Both must point to LIST_ENTRYs, and `head` must be in a valid list.
unsafe fn list_push(head: usize, entry: usize) {
    // SAFETY: the caller checks both.
    unsafe {
        let last: usize = read(head + 8);
        write(entry, head);
        write(entry + 8, last);
        write(last, entry);
        write(head + 8, entry);
    }
}

/// # Safety
/// `entry` must be in a valid list, or be all zeros.
unsafe fn list_remove(entry: usize) {
    // SAFETY: the caller checks `entry`.
    unsafe {
        let next: usize = read(entry);
        let previous: usize = read(entry + 8);
        if next != 0 && previous != 0 {
            write(previous, next);
            write(next + 8, previous);
        }
        write(entry, 0usize);
        write(entry + 8, 0usize);
    }
}

/// RTL_USER_PROCESS_PARAMETERS, with the command line and image path.
fn process_parameters(exe: Option<&Path>, args: &[String]) -> usize {
    let parameters = map_zeroed(0x1000);
    let image = exe.map(windows_name).unwrap_or_default();
    let mut command_line = quote_argument(&image);
    for arg in args {
        command_line.push(' ');
        command_line.push_str(&quote_argument(arg));
    }
    let folder = exe
        .and_then(Path::parent)
        .map(|folder| format!("{}\\", windows_name(folder).trim_end_matches('\\')))
        .unwrap_or_else(|| "C:\\".into());
    let mut environment: Vec<u16> = Vec::new();
    for (name, value) in env::vars_os() {
        let item = format!("{}={}", name.to_string_lossy(), value.to_string_lossy());
        environment.extend(utf16(&item));
    }
    environment.push(0);
    let environment_size = environment.len() * 2;
    // SAFETY: the page is new and big enough for every field.
    unsafe {
        write::<u32>(parameters, 0x400);
        write::<u32>(parameters + 4, 0x400);
        write::<u32>(parameters + 8, 1);
        write_unicode_string(parameters + 0x38, &folder);
        write_unicode_string(parameters + 0x50, "");
        write_unicode_string(parameters + 0x60, &image);
        write_unicode_string(parameters + 0x70, &command_line);
        write(parameters + 0x80, environment.leak().as_ptr() as usize);
        write_unicode_string(parameters + 0xb0, &image);
        write_unicode_string(parameters + 0xc0, "WinSta0\\Default");
        write_unicode_string(parameters + 0xd0, "");
        write_unicode_string(parameters + 0xe0, "");
        write::<u32>(parameters + 0xa8, 1);
        write::<usize>(parameters + 0x3f0, environment_size);
    }
    parameters
}

/// The program's command line, such as `"S:\...\JustCause3.exe" -arg`, once
/// `run` has started it.
pub fn command_line() -> Option<String> {
    let peb = PEB.load(Acquire);
    if peb == 0 {
        return None;
    }
    // SAFETY: the PEB's parameters and their strings stay for good.
    unsafe {
        let line = read::<usize>(peb + PEB_PARAMETERS) + 0x70;
        let length = read::<u16>(line) as usize / 2;
        let buffer = read::<usize>(line + 8) as *const u16;
        if length == 0 || buffer.is_null() {
            return None;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(
            buffer, length,
        )))
    }
}

/// Quotes an argument the way Windows programs split their command line.
fn quote_argument(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for character in arg.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
                continue;
            }
            _ => {}
        }
        if character != '\\' {
            quoted.extend(std::iter::repeat_n('\\', backslashes));
            backslashes = 0;
            quoted.push(character);
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

// ---------------------------------------------------------------------------
// The loader lock, which Windows holds while it loads DLLs and runs DllMain.
// The same thread can take it again, because DllMain can load DLLs.
// ---------------------------------------------------------------------------

static LOADER: Mutex<(usize, usize)> = Mutex::new((0, 0));
static LOADER_FREE: Condvar = Condvar::new();

struct LoaderLock;

fn loader_lock() -> LoaderLock {
    // SAFETY: pthread_self has no requirements.
    let me = unsafe { sys::pthread_self() };
    let mut state = lock(&LOADER);
    while state.1 > 0 && state.0 != me {
        state = LOADER_FREE
            .wait(state)
            .unwrap_or_else(|error| error.into_inner());
    }
    state.0 = me;
    state.1 += 1;
    LoaderLock
}

impl Drop for LoaderLock {
    fn drop(&mut self) {
        let mut state = lock(&LOADER);
        state.1 -= 1;
        if state.1 == 0 {
            state.0 = 0;
            LOADER_FREE.notify_one();
        }
    }
}

// ---------------------------------------------------------------------------
// Modules
// ---------------------------------------------------------------------------

struct Module {
    /// Lowercase file name, such as "kernel32.dll".
    name: String,
    path: PathBuf,
    base: usize,
    size: usize,
    /// One of ours, made in Rust, rather than a file.
    builtin: bool,
    is_exe: bool,
    entry: usize,
    tls: Option<TlsTemplate>,
    refs: AtomicUsize,
    /// GetModuleHandleEx's PIN flag: it stays until the process ends.
    pinned: AtomicBool,
    /// The PE modules this one's imports loaded.
    deps: Mutex<Vec<Arc<Module>>>,
    /// Its LDR_DATA_TABLE_ENTRY, in the PEB's lists.
    ldr: usize,
    no_thread_calls: AtomicBool,
    initialized: AtomicBool,
}

#[derive(Clone, Copy)]
struct TlsTemplate {
    start: usize,
    end: usize,
    zero_fill: usize,
    index_address: usize,
    callbacks: usize,
}

impl TlsTemplate {
    fn layout(&self) -> Layout {
        let size = (self.end - self.start + self.zero_fill).max(1);
        Layout::from_size_align(size, 64).unwrap_or(Layout::new::<u8>())
    }
}

static MODULES: RwLock<Vec<Arc<Module>>> = RwLock::new(Vec::new());
/// Modules that are loaded and linked, but whose DllMain hasn't run yet.
static PENDING: Mutex<Vec<Arc<Module>>> = Mutex::new(Vec::new());
/// Modules in the order their DllMain ran.
static INIT_ORDER: Mutex<Vec<Arc<Module>>> = Mutex::new(Vec::new());

fn module_by_base(base: usize) -> Option<Arc<Module>> {
    let modules = MODULES.read().unwrap_or_else(|error| error.into_inner());
    modules.iter().find(|module| module.base == base).cloned()
}

fn module_by_name(name: &str) -> Option<Arc<Module>> {
    let modules = MODULES.read().unwrap_or_else(|error| error.into_inner());
    modules.iter().find(|module| module.name == name).cloned()
}

/// The loaded module from this file, however its path is spelled.
fn module_by_file(path: &Path) -> Option<Arc<Module>> {
    use std::os::unix::fs::MetadataExt;
    let wanted = fs::metadata(path).ok()?;
    let modules = MODULES.read().unwrap_or_else(|error| error.into_inner());
    modules
        .iter()
        .filter(|module| !module.builtin)
        .find(|module| {
            fs::metadata(&module.path)
                .is_ok_and(|found| (found.dev(), found.ino()) == (wanted.dev(), wanted.ino()))
        })
        .cloned()
}

fn module_at(address: usize) -> Option<Arc<Module>> {
    let modules = MODULES.read().unwrap_or_else(|error| error.into_inner());
    modules
        .iter()
        .find(|module| address >= module.base && address < module.base + module.size)
        .cloned()
}

/// Such as "JustCause3.exe+0x1234", for messages.
fn describe_address(address: usize) -> String {
    match module_at(address) {
        Some(module) => {
            let name = module.path.file_name().map_or_else(
                || module.name.clone(),
                |name| name.to_string_lossy().into_owned(),
            );
            format!("{name}+{:#x}", address - module.base)
        }
        None => format!("{address:#x}"),
    }
}

/// Adds a module to the loader's list and the PEB's.
fn register(module: Module) -> Arc<Module> {
    let module = Arc::new(module);
    let ldr = module.ldr;
    // SAFETY: the entry is new, and the PEB's lists are only changed with
    // the loader lock held.
    unsafe {
        let peb_ldr: usize = read(PEB.load(Relaxed) + PEB_LDR);
        write(ldr + 0x30, module.base);
        write(ldr + 0x38, module.entry);
        write::<u32>(ldr + 0x40, module.size as u32);
        write_unicode_string(ldr + 0x48, &windows_name(&module.path));
        let file = module.path.file_name().unwrap_or_default();
        write_unicode_string(ldr + 0x58, &file.to_string_lossy());
        write::<u32>(ldr + 0x68, if module.is_exe { 0 } else { 0x4 });
        write::<u16>(ldr + 0x6c, 0xffff);
        list_init(ldr + 0x70);
        // Windows lists the program first.
        let (load, memory) = (peb_ldr + LDR_LOAD_ORDER, peb_ldr + LDR_MEMORY_ORDER);
        if module.is_exe {
            list_push(read::<usize>(load), ldr);
            list_push(read::<usize>(memory), ldr + 0x10);
        } else {
            list_push(load, ldr);
            list_push(memory, ldr + 0x10);
        }
    }
    MODULES
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .push(module.clone());
    module
}

/// Finds or loads a DLL. Its DllMain runs later, in `finish_loads`.
/// `for_import` makes an empty module for a DLL that doesn't exist, so
/// everything imported from it is missing.
fn load_dependency(name: &str, for_import: bool) -> Result<Arc<Module>, String> {
    let key = dll_key(name);
    let has_path = name.contains(['\\', '/']);
    // A name alone means the loaded module with that name. So does a path,
    // if it's one of ours, which replace Windows' own.
    if let Some(module) = module_by_name(&key)
        && (!has_path || module.builtin)
    {
        module.refs.fetch_add(1, Relaxed);
        return Ok(module);
    }
    if !has_path && let Some(module) = builtin_module(&key) {
        return Ok(module);
    }
    let file = if has_path {
        let file = mac_name(name).filter(|path| path.is_file());
        // A Windows path to one of our own DLLs, such as Steam's
        // steamclient64.dll, has no file behind it.
        if file.is_none()
            && let Some(module) = builtin_module(&key)
        {
            return Ok(module);
        }
        // A path loads that file, even if another file with its name is
        // loaded, but only once.
        if let Some(module) = file.as_deref().and_then(module_by_file) {
            module.refs.fetch_add(1, Relaxed);
            return Ok(module);
        }
        file
    } else {
        let folders = lock(&SEARCH_FOLDERS).clone();
        folders.iter().find_map(|folder| find_file(folder, &key))
    };
    match file {
        Some(path) => map_pe(&path, false),
        None if for_import => {
            crate::log!("{key} was not found, so everything it has is missing");
            Ok(empty_builtin(&key))
        }
        None => Err(format!("{key} was not found")),
    }
}

/// The DLL names our Rust code provides, and their functions.
fn builtin_exports() -> &'static HashMap<String, HashMap<String, usize>> {
    static TABLE: OnceLock<HashMap<String, HashMap<String, usize>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table: HashMap<String, HashMap<String, usize>> = HashMap::new();
        // The loader's own come first, so nobody else replaces them.
        for export in exports().into_iter().chain(super::exports()) {
            let names = table.entry(export.dll.to_ascii_lowercase()).or_default();
            match names.get(export.name) {
                Some(&old) if old != export.address => {
                    crate::log!("{}!{} is exported twice", export.dll, export.name)
                }
                Some(_) => {}
                None => {
                    names.insert(export.name.to_string(), export.address);
                }
            }
        }
        table
    })
}

/// The DLLs to look in for a function. Windows' kernel32 forwards much of
/// itself to kernelbase and ntdll, and API sets such as
/// api-ms-win-core-synch-l1-2-0.dll are other names for them.
fn builtin_search(dll: &str) -> Vec<String> {
    let mut search = vec![dll.to_string()];
    if dll == "kernel32.dll" || dll == "kernelbase.dll" || dll.starts_with("api-ms-win-core-") {
        search.extend(["kernelbase.dll", "kernel32.dll", "ntdll.dll"].map(String::from));
    } else if dll.starts_with("api-ms-win-crt-") {
        search.push("ucrtbase.dll".into());
    }
    search
}

fn builtin_proc(dll: &str, name: &str) -> Option<usize> {
    let table = builtin_exports();
    builtin_search(dll)
        .iter()
        .find_map(|dll| table.get(dll)?.get(name).copied())
}

/// One of our own DLLs, if we have any of its functions.
fn builtin_module(key: &str) -> Option<Arc<Module>> {
    let known = builtin_search(key)
        .iter()
        .any(|dll| builtin_exports().contains_key(dll));
    let always = ["ntdll.dll", "kernel32.dll", "kernelbase.dll"].contains(&key);
    (known || always).then(|| empty_builtin(key))
}

/// A module for one of our DLLs. Its memory only holds the headers that
/// Windows programs expect at a module handle.
fn empty_builtin(key: &str) -> Arc<Module> {
    if let Some(module) = module_by_name(key) {
        return module;
    }
    let base = map_zeroed(PAGE);
    // SAFETY: the page is new.
    unsafe {
        write::<u16>(base, 0x5a4d);
        write::<u32>(base + 0x3c, 0x40);
        write::<u32>(base + 0x40, 0x4550);
        write::<u16>(base + 0x44, 0x8664);
        write::<u16>(base + 0x54, 0xf0);
        write::<u16>(base + 0x56, 0x2022);
        let optional = base + 0x58;
        write::<u16>(optional, 0x20b);
        write::<u64>(optional + 24, base as u64);
        write::<u32>(optional + 32, PAGE as u32);
        write::<u32>(optional + 36, 0x200);
        write::<u16>(optional + 40, 10);
        write::<u16>(optional + 48, 10);
        write::<u32>(optional + 56, PAGE as u32);
        write::<u32>(optional + 60, 0x400);
        write::<u16>(optional + 68, 3);
        write::<u32>(optional + 108, 16);
        sys::mprotect(base as *mut c_void, PAGE, sys::PROT_READ);
    }
    let module = register(Module {
        name: key.to_string(),
        path: drives().c.join("windows/system32").join(key),
        base,
        size: PAGE,
        builtin: true,
        is_exe: false,
        entry: 0,
        tls: None,
        refs: AtomicUsize::new(1),
        pinned: AtomicBool::new(false),
        deps: Mutex::new(Vec::new()),
        ldr: map_zeroed(0x120),
        no_thread_calls: AtomicBool::new(true),
        initialized: AtomicBool::new(true),
    });
    // SAFETY: the entry was just added to the load order list.
    unsafe {
        let peb_ldr: usize = read(PEB.load(Relaxed) + PEB_LDR);
        list_push(peb_ldr + LDR_INIT_ORDER, module.ldr + 0x20);
    }
    module
}

/// A function or data in a module, by name or "#ordinal".
fn resolve(module: &Module, name: &str) -> Option<usize> {
    if module.builtin {
        builtin_proc(&module.name, name)
    } else {
        // SAFETY: the module is mapped.
        unsafe { pe_export(module, name) }
    }
}

/// The parts of a PE file's headers that the loader uses.
struct Image {
    image_base: usize,
    size: usize,
    headers_size: usize,
    entry: usize,
    characteristics: u16,
    section_alignment: usize,
    stack_reserve: usize,
    sections: Vec<Section>,
    dirs: [(u32, u32); 16],
}

#[derive(Clone, Copy)]
struct Section {
    address: usize,
    virtual_size: usize,
    raw_size: usize,
    raw_offset: usize,
    flags: u32,
}

fn parse_headers(file: &[u8]) -> Result<Image, String> {
    let bad = || "it isn't a 64-bit Windows program".to_string();
    let bytes = |at: usize, count: usize| file.get(at..at + count).ok_or_else(bad);
    let u16_at = |at| bytes(at, 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |at| bytes(at, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let u64_at = |at| bytes(at, 8).map(|b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
    if bytes(0, 2)? != b"MZ" {
        return Err(bad());
    }
    let pe = u32_at(0x3c)? as usize;
    if bytes(pe, 4)? != b"PE\0\0" || u16_at(pe + 4)? != 0x8664 {
        return Err(bad());
    }
    let count = u16_at(pe + 6)? as usize;
    let optional_size = u16_at(pe + 20)? as usize;
    let characteristics = u16_at(pe + 22)?;
    let optional = pe + 24;
    if u16_at(optional)? != 0x20b {
        return Err(bad());
    }
    let mut dirs = [(0, 0); 16];
    let dir_count = (u32_at(optional + 108)? as usize).min(16);
    for (index, dir) in dirs.iter_mut().enumerate().take(dir_count) {
        *dir = (
            u32_at(optional + 112 + index * 8)?,
            u32_at(optional + 116 + index * 8)?,
        );
    }
    let mut sections = Vec::new();
    for index in 0..count {
        let at = optional + optional_size + index * 40;
        sections.push(Section {
            virtual_size: u32_at(at + 8)? as usize,
            address: u32_at(at + 12)? as usize,
            raw_size: u32_at(at + 16)? as usize,
            raw_offset: u32_at(at + 20)? as usize,
            flags: u32_at(at + 36)?,
        });
    }
    let image = Image {
        entry: u32_at(optional + 16)? as usize,
        image_base: u64_at(optional + 24)? as usize,
        section_alignment: u32_at(optional + 32)? as usize,
        size: u32_at(optional + 56)? as usize,
        headers_size: u32_at(optional + 60)? as usize,
        stack_reserve: u64_at(optional + 72)? as usize,
        characteristics,
        sections,
        dirs,
    };
    check_layout(&image)?;
    Ok(image)
}

/// Windows refuses an image whose sections or tables are outside it, and so
/// does this: the loader writes to them.
fn check_layout(image: &Image) -> Result<(), String> {
    let size = image.size.next_multiple_of(PAGE);
    if image.size == 0 || image.size > 1 << 31 || image.headers_size > size {
        return Err("its size is wrong".into());
    }
    for section in &image.sections {
        let room = match section.virtual_size {
            0 => section.raw_size,
            virtual_size => virtual_size,
        };
        if section.address + room > size {
            return Err(format!(
                "a section at {:#x} is outside the image",
                section.address
            ));
        }
    }
    // The tables that the loader reads or changes: exports, imports,
    // exceptions, relocations, TLS and delay-loaded imports.
    for index in [0, 1, 3, 5, 9, 13] {
        let (rva, length) = image.dirs[index];
        if rva != 0 && rva as usize + length as usize > size {
            return Err(format!("its table {index} is outside the image"));
        }
    }
    Ok(())
}

/// A data directory of a mapped module: its address and size.
///
/// # Safety
/// `base` must be a mapped PE image.
unsafe fn data_dir(base: usize, index: usize) -> (usize, usize) {
    // SAFETY: the caller checks `base`.
    unsafe {
        let optional = base + read::<u32>(base + 0x3c) as usize + 24;
        if index >= read::<u32>(optional + 108) as usize {
            return (0, 0);
        }
        let rva = read::<u32>(optional + 112 + index * 8) as usize;
        let size = read::<u32>(optional + 116 + index * 8) as usize;
        if rva == 0 { (0, 0) } else { (base + rva, size) }
    }
}

/// Loads a PE file, links its imports and registers it. Its DllMain runs
/// later, in `finish_loads`.
fn map_pe(path: &Path, is_exe: bool) -> Result<Arc<Module>, String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let file = fs::read(path).map_err(|error| format!("couldn't read {name}: {error}"))?;
    let image = parse_headers(&file).map_err(|error| format!("{name}: {error}"))?;
    let size = image.size.next_multiple_of(PAGE);
    let base = map_image(image.image_base, size);
    if base == usize::MAX {
        return Err(format!("not enough memory for {name}"));
    }
    let relocatable = image.characteristics & 1 == 0 && image.dirs[5].0 != 0;
    if base != image.image_base && !relocatable {
        // SAFETY: this memory was just mapped.
        unsafe { sys::munmap(base as *mut c_void, size) };
        return Err(format!("{name} can only load at {:#x}", image.image_base));
    }
    // SAFETY: the memory is new and `size` bytes long; every copy is checked
    // against both the file and the image.
    unsafe {
        let copy = |to: usize, from: usize, count: usize| {
            let count = count
                .min(file.len().saturating_sub(from))
                .min(size.saturating_sub(to));
            if count > 0 {
                ptr::copy_nonoverlapping(file.as_ptr().add(from), (base + to) as *mut u8, count);
            }
        };
        copy(0, 0, image.headers_size.max(PAGE));
        for section in &image.sections {
            let room = if section.virtual_size == 0 {
                section.raw_size
            } else {
                section.virtual_size
            };
            copy(
                section.address,
                section.raw_offset,
                section.raw_size.min(room),
            );
        }
        if base != image.image_base {
            if let Err(error) = relocate(base, size, base.wrapping_sub(image.image_base)) {
                sys::munmap(base as *mut c_void, size);
                return Err(format!("{name}: {error}"));
            }
            crate::log!("{name} moved to {base:#x}");
        }
        // Keeps the headers consistent with where it is now.
        let optional = base + read::<u32>(base + 0x3c) as usize + 24;
        write::<u64>(optional + 24, base as u64);
    }
    let tls = (image.dirs[9].0 != 0).then(|| {
        let at = base + image.dirs[9].0 as usize;
        // SAFETY: the TLS directory is inside the image.
        unsafe {
            TlsTemplate {
                start: read::<u64>(at) as usize,
                end: read::<u64>(at + 8) as usize,
                index_address: read::<u64>(at + 16) as usize,
                callbacks: read::<u64>(at + 24) as usize,
                zero_fill: read::<u32>(at + 32) as usize,
            }
        }
    });
    let key = dll_key(&name);
    if is_exe {
        // SAFETY: the PEB exists after `start`.
        unsafe { write(PEB.load(Relaxed) + PEB_IMAGE_BASE, base) };
        STACK_RESERVE.store(image.stack_reserve, Relaxed);
    }
    let module = register(Module {
        name: key,
        path: path.to_path_buf(),
        base,
        size,
        builtin: false,
        is_exe,
        entry: if image.entry == 0 {
            0
        } else {
            base + image.entry
        },
        tls,
        refs: AtomicUsize::new(1),
        pinned: AtomicBool::new(false),
        deps: Mutex::new(Vec::new()),
        ldr: map_zeroed(0x120),
        no_thread_calls: AtomicBool::new(false),
        initialized: AtomicBool::new(false),
    });
    crate::log!("loaded {} at {base:#x}", path.display());
    if image.dirs[3].0 != 0 {
        add_code_range(
            base,
            base + size,
            base + image.dirs[3].0 as usize,
            image.dirs[3].1 as usize / 12,
            RANGE_WINDOWS,
        );
    } else {
        add_code_range(base, base + size, 0, 0, RANGE_WINDOWS);
    }
    // SAFETY: the module is mapped and its headers were checked.
    let linked = unsafe { link_imports(&module).and_then(|()| link_delay_imports(&module)) };
    if let Err(error) = linked {
        free_module(&module);
        return Err(format!("{name}: {error}"));
    }
    // SAFETY: the module is mapped, and its sections were checked.
    unsafe { protect(base, &image) };
    lock(&PENDING).push(module.clone());
    Ok(module)
}

/// Windows puts modules on 64 KB boundaries, and programs rely on it.
const ALLOCATION_GRANULARITY: usize = 0x10000;

/// Maps `size` bytes of new memory for an image: at `preferred` if it's
/// free, or else at another 64 KB boundary. Returns `usize::MAX` if there's
/// no room.
fn map_image(preferred: usize, size: usize) -> usize {
    let map = |at: usize, size: usize| {
        // SAFETY: new memory, which macOS puts elsewhere if `at` is taken.
        unsafe {
            sys::mmap(
                at as *mut c_void,
                size,
                sys::PROT_READ | sys::PROT_WRITE,
                sys::MAP_PRIVATE | sys::MAP_ANON,
                -1,
                0,
            ) as usize
        }
    };
    let base = map(preferred, size);
    if base == usize::MAX || base == preferred || base % ALLOCATION_GRANULARITY == 0 {
        return base;
    }
    // SAFETY: this memory was just mapped, and nothing uses it.
    unsafe { sys::munmap(base as *mut c_void, size) };
    let total = size + ALLOCATION_GRANULARITY;
    let start = map(0, total);
    if start == usize::MAX {
        return start;
    }
    let base = start.next_multiple_of(ALLOCATION_GRANULARITY);
    // SAFETY: the parts before and after the aligned image are ours, and
    // unused.
    unsafe {
        if base > start {
            sys::munmap(start as *mut c_void, base - start);
        }
        if start + total > base + size {
            sys::munmap((base + size) as *mut c_void, start + total - base - size);
        }
    }
    base
}

/// Applies the base relocations for an image that moved by `delta`. Each
/// block and each address it changes must be inside the image.
///
/// # Safety
/// `base` must be a mapped, writable PE image of `size` bytes.
unsafe fn relocate(base: usize, size: usize, delta: usize) -> Result<(), String> {
    // SAFETY: the caller checks `base`; every read and write is checked to
    // be inside the image.
    unsafe {
        let (start, length) = data_dir(base, 5);
        let end = start + length;
        if start < base || end > base + size {
            return Err("its relocations are outside the image".into());
        }
        let mut block = start;
        while block + 8 <= end {
            let page = read::<u32>(block) as usize;
            let length = read::<u32>(block + 4) as usize;
            if length == 0 {
                break;
            }
            if length < 8 || block + length > end {
                return Err(format!("a relocation block has the wrong size, {length}"));
            }
            for entry in (block + 8..block + length - 1).step_by(2) {
                let entry = read::<u16>(entry);
                let offset = page + (entry & 0xfff) as usize;
                let width = match entry >> 12 {
                    0 => continue,
                    3 => 4,
                    10 => 8,
                    kind => return Err(format!("it has relocations of type {kind}")),
                };
                if offset + width > size {
                    return Err(format!("a relocation at {offset:#x} is outside the image"));
                }
                let at = base + offset;
                match width {
                    4 => write::<u32>(at, read::<u32>(at).wrapping_add(delta as u32)),
                    _ => write::<u64>(at, read::<u64>(at).wrapping_add(delta as u64)),
                }
            }
            block += length;
        }
        Ok(())
    }
}

/// Finds the DLL that an import names, and records it as a dependency.
fn import_dependency(module: &Module, dll: &str) -> Arc<Module> {
    let dependency = load_dependency(dll, true).unwrap_or_else(|_| empty_builtin(&dll_key(dll)));
    if !dependency.builtin {
        lock(&module.deps).push(dependency.clone());
    }
    dependency
}

/// A mapped module's image, which everything its import tables point to
/// must be inside: a broken file can't make the loader touch other memory.
#[derive(Clone, Copy)]
struct ImageBounds {
    base: usize,
    size: usize,
}

impl ImageBounds {
    fn of(module: &Module) -> Self {
        ImageBounds {
            base: module.base,
            size: module.size,
        }
    }

    /// `address`, if the `count` bytes there are inside the image.
    fn check(self, address: usize, count: usize) -> Result<usize, String> {
        match address
            .checked_sub(self.base)
            .and_then(|offset| offset.checked_add(count))
        {
            Some(end) if end <= self.size => Ok(address),
            _ => Err(format!(
                "an import table at {address:#x} is outside the image"
            )),
        }
    }

    /// The address of an RVA, if the `count` bytes there are inside.
    fn rva(self, rva: usize, count: usize) -> Result<usize, String> {
        self.check(self.base.saturating_add(rva), count)
    }

    /// The NUL-terminated text at `address`, which must end in the image.
    ///
    /// # Safety
    /// The image must be mapped.
    unsafe fn text(self, address: usize) -> Result<String, String> {
        let start = self.check(address, 1)?;
        let room = self.base + self.size - start;
        // SAFETY: the bytes are inside the mapped image.
        let bytes = unsafe { std::slice::from_raw_parts(start as *const u8, room) };
        let end = bytes
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| format!("a name at {address:#x} goes past the image"))?;
        Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }
}

/// Fills in one table of imported addresses.
///
/// # Safety
/// The module must be mapped and writable.
unsafe fn link_table(
    module: &Module,
    dll: &str,
    dependency: &Module,
    names: usize,
    slots: usize,
) -> Result<(), String> {
    let bounds = ImageBounds::of(module);
    // SAFETY: every address is checked against the mapped image.
    unsafe {
        for index in 0.. {
            let thunk = read::<u64>(bounds.check(names.saturating_add(index * 8), 8)?);
            if thunk == 0 {
                break;
            }
            let name = if thunk & (1 << 63) != 0 {
                format!("#{}", thunk & 0xffff)
            } else {
                bounds.text(bounds.rva(thunk as u32 as usize + 2, 1)?)?
            };
            let slot = bounds.check(slots.saturating_add(index * 8), 8)?;
            let address = resolve(dependency, &name).unwrap_or_else(|| {
                crate::log!("{}: {dll}!{name} is missing", module.name);
                missing_stub(dll, &name)
            });
            write::<u64>(slot, address as u64);
        }
    }
    Ok(())
}

/// # Safety
/// The module must be mapped and writable.
unsafe fn link_imports(module: &Module) -> Result<(), String> {
    let bounds = ImageBounds::of(module);
    // SAFETY: every address is checked against the mapped image.
    unsafe {
        let (mut descriptor, _) = data_dir(module.base, 1);
        if descriptor == 0 {
            return Ok(());
        }
        loop {
            bounds.check(descriptor, 20)?;
            let lookup = read::<u32>(descriptor) as usize;
            let name = read::<u32>(descriptor + 12) as usize;
            let slots = read::<u32>(descriptor + 16) as usize;
            if name == 0 || slots == 0 {
                break;
            }
            let dll = bounds.text(bounds.rva(name, 1)?)?;
            let dependency = import_dependency(module, &dll);
            let names = if lookup == 0 { slots } else { lookup };
            link_table(
                module,
                &dll,
                &dependency,
                module.base + names,
                module.base + slots,
            )?;
            descriptor += 20;
        }
    }
    Ok(())
}

/// Delay-loaded imports are linked straight away, so the module's own
/// helper never needs LoadLibrary.
///
/// # Safety
/// The module must be mapped and writable.
unsafe fn link_delay_imports(module: &Module) -> Result<(), String> {
    let bounds = ImageBounds::of(module);
    // SAFETY: every address is checked against the mapped image.
    unsafe {
        let (mut descriptor, _) = data_dir(module.base, 13);
        if descriptor == 0 {
            return Ok(());
        }
        loop {
            bounds.check(descriptor, 32)?;
            let attributes = read::<u32>(descriptor);
            // Old ones have addresses rather than RVAs.
            let address = |field: usize| {
                let value = read::<u32>(descriptor + field) as usize;
                if value == 0 || attributes & 1 == 0 {
                    value
                } else {
                    module.base + value
                }
            };
            let (name, handle, slots, names) = (address(4), address(8), address(12), address(16));
            if name == 0 {
                break;
            }
            let dll = bounds.text(name)?;
            let dependency = import_dependency(module, &dll);
            if handle != 0 {
                write(bounds.check(handle, 8)?, dependency.base);
            }
            if slots != 0 && names != 0 {
                link_table(module, &dll, &dependency, names, slots)?;
            }
            descriptor += 32;
        }
    }
    Ok(())
}

/// Gives each section the access that its flags ask for.
///
/// # Safety
/// `base` must be the mapped image.
unsafe fn protect(base: usize, image: &Image) {
    if image.section_alignment < PAGE {
        return;
    }
    // SAFETY: every range is inside the mapped image.
    unsafe {
        sys::mprotect(
            base as *mut c_void,
            image.headers_size.max(1).next_multiple_of(PAGE),
            sys::PROT_READ,
        );
        for section in &image.sections {
            let size = section
                .virtual_size
                .max(section.raw_size)
                .next_multiple_of(PAGE);
            if size == 0 || section.address + size > image.size.next_multiple_of(PAGE) {
                continue;
            }
            let mut access = sys::PROT_READ;
            if section.flags & 0x8000_0000 != 0 {
                access |= sys::PROT_WRITE;
            }
            if section.flags & 0x2000_0000 != 0 {
                access |= sys::PROT_EXEC;
            }
            sys::mprotect((base + section.address) as *mut c_void, size, access);
        }
    }
}

/// An exported function or data of a PE module, by name or "#ordinal".
///
/// # Safety
/// The module must be mapped.
unsafe fn pe_export(module: &Module, wanted: &str) -> Option<usize> {
    // SAFETY: the export directory is part of the mapped module.
    unsafe {
        let base = module.base;
        let (directory, size) = data_dir(base, 0);
        if directory == 0 {
            return None;
        }
        let ordinal_base = read::<u32>(directory + 16) as usize;
        let functions = read::<u32>(directory + 20) as usize;
        let names = read::<u32>(directory + 24) as usize;
        let function_table = base + read::<u32>(directory + 28) as usize;
        let name_table = base + read::<u32>(directory + 32) as usize;
        let ordinal_table = base + read::<u32>(directory + 36) as usize;
        let index = if let Some(number) = wanted.strip_prefix('#') {
            number.parse::<usize>().ok()?.checked_sub(ordinal_base)?
        } else {
            let found = (0..names).find(|&at| {
                let name = base + read::<u32>(name_table + at * 4) as usize;
                std::ffi::CStr::from_ptr(name as *const std::ffi::c_char).to_bytes()
                    == wanted.as_bytes()
            })?;
            read::<u16>(ordinal_table + found * 2) as usize
        };
        if index >= functions {
            return None;
        }
        let rva = read::<u32>(function_table + index * 4) as usize;
        if rva == 0 {
            return None;
        }
        let address = base + rva;
        if address >= directory && address < directory + size {
            // A forwarder, such as "NTDLL.RtlAllocateHeap".
            let target = c_string(address);
            let (dll, name) = target.rsplit_once('.')?;
            let dependency = load_dependency(dll, true).ok()?;
            return resolve(&dependency, name);
        }
        Some(address)
    }
}

/// Runs TLS callbacks and DllMain, which return false if it failed.
///
/// # Safety
/// The module must be loaded, and the loader lock held.
unsafe fn call_init(module: &Module, reason: u32, reserved: usize) -> bool {
    type Callback = unsafe extern "win64" fn(usize, u32, usize);
    type DllMain = unsafe extern "win64" fn(usize, u32, usize) -> i32;
    // SAFETY: the callbacks are the module's own.
    unsafe {
        if let Some(tls) = module.tls
            && tls.callbacks != 0
        {
            let mut at = tls.callbacks;
            loop {
                let callback = read::<usize>(at);
                if callback == 0 {
                    break;
                }
                crate::log!("{}: TLS callback {reason}", module.name);
                mem::transmute::<usize, Callback>(callback)(module.base, reason, reserved);
                at += 8;
            }
        }
        if module.is_exe || module.entry == 0 {
            return true;
        }
        crate::log!("{}: DllMain {reason}", module.name);
        let entry = mem::transmute::<usize, DllMain>(module.entry);
        entry(module.base, reason, reserved) != 0
    }
}

const DLL_PROCESS_DETACH: u32 = 0;
const DLL_PROCESS_ATTACH: u32 = 1;
const DLL_THREAD_ATTACH: u32 = 2;
const DLL_THREAD_DETACH: u32 = 3;

/// Sets up TLS for the modules that were just loaded, then runs their
/// DllMain, dependencies first. `reserved` is DllMain's third argument:
/// non-zero when the program is starting.
fn finish_loads(reserved: usize) -> Result<(), String> {
    let pending = mem::take(&mut *lock(&PENDING));
    for module in &pending {
        if let Some(tls) = module.tls {
            add_module_tls(&tls);
        }
    }
    for module in &pending {
        // SAFETY: the module is loaded and linked, and the loader lock is
        // held by our caller.
        if !unsafe { call_init(module, DLL_PROCESS_ATTACH, reserved) } {
            return Err(format!("{} failed to start", module.name));
        }
        module.initialized.store(true, Relaxed);
        // SAFETY: the entry is in the load order list.
        unsafe {
            let peb_ldr: usize = read(PEB.load(Relaxed) + PEB_LDR);
            list_push(peb_ldr + LDR_INIT_ORDER, module.ldr + 0x20);
            write::<u32>(module.ldr + 0x68, read::<u32>(module.ldr + 0x68) | 0x80000);
        }
        lock(&INIT_ORDER).push(module.clone());
    }
    Ok(())
}

/// Lowers a module's count, and unloads it when nothing uses it.
fn free_module(module: &Arc<Module>) {
    if module.builtin || module.is_exe || module.pinned.load(Relaxed) {
        return;
    }
    if module.refs.fetch_sub(1, Relaxed) > 1 {
        return;
    }
    crate::log!("unloading {}", module.name);
    if module.initialized.swap(false, Relaxed) {
        // SAFETY: the module is still loaded, and the loader lock is held.
        unsafe { call_init(module, DLL_PROCESS_DETACH, 0) };
    }
    lock(&INIT_ORDER).retain(|other| !Arc::ptr_eq(other, module));
    lock(&PENDING).retain(|other| !Arc::ptr_eq(other, module));
    remove_code_range(module.base);
    if let Some(tls) = module.tls {
        // SAFETY: the TLS index was written when the module loaded.
        remove_module_tls(unsafe { read::<u32>(tls.index_address) } as usize);
    }
    MODULES
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|other| !Arc::ptr_eq(other, module));
    // SAFETY: the module is out of every list, so nothing uses its memory.
    unsafe {
        list_remove(module.ldr);
        list_remove(module.ldr + 0x10);
        list_remove(module.ldr + 0x20);
        sys::munmap(module.base as *mut c_void, module.size);
    }
    for dependency in mem::take(&mut *lock(&module.deps)) {
        free_module(&dependency);
    }
}

/// Loads the program and its DLLs, and runs their DllMain. Returns the
/// program's entry point.
fn start_program(exe: &Path, args: &[String]) -> Result<usize, String> {
    let exe = fs::canonicalize(exe).map_err(|error| format!("{}: {error}", exe.display()))?;
    if let Some(folder) = exe.parent() {
        lock(&SEARCH_FOLDERS).insert(0, folder.to_path_buf());
        let _ = env::set_current_dir(folder);
    }
    // SAFETY: the PEB exists after `start`.
    unsafe {
        write(
            PEB.load(Relaxed) + PEB_PARAMETERS,
            process_parameters(Some(&exe), args),
        )
    };
    let _lock = loader_lock();
    let module = map_pe(&exe, true)?;
    finish_loads(1)?;
    if module.entry == 0 {
        return Err("the program has no entry point".into());
    }
    Ok(module.entry)
}

// ---------------------------------------------------------------------------
// Code ranges and unwind tables. The signal handler reads these, so they
// don't use locks. They only change with the loader lock held.
// ---------------------------------------------------------------------------

const RANGE_WINDOWS: usize = 1;
const RANGE_OURS: usize = 2;

struct CodeRange {
    start: AtomicUsize,
    end: AtomicUsize,
    table: AtomicUsize,
    count: AtomicUsize,
    kind: AtomicUsize,
}

static RANGES: [CodeRange; 256] = [const {
    CodeRange {
        start: AtomicUsize::new(0),
        end: AtomicUsize::new(0),
        table: AtomicUsize::new(0),
        count: AtomicUsize::new(0),
        kind: AtomicUsize::new(0),
    }
}; 256];

fn add_code_range(start: usize, end: usize, table: usize, count: usize, kind: usize) {
    let Some(range) = RANGES.iter().find(|range| range.start.load(Acquire) == 0) else {
        crate::log!("too many modules for exceptions to work in all of them");
        return;
    };
    range.end.store(end, Relaxed);
    range.table.store(table, Relaxed);
    range.count.store(count, Relaxed);
    range.kind.store(kind, Relaxed);
    range.start.store(start, Release);
}

fn remove_code_range(start: usize) {
    for range in &RANGES {
        if range.start.load(Acquire) == start {
            range.start.store(0, Release);
        }
    }
}

/// The range that an address is in: (start, table, count, kind).
fn code_range(address: usize) -> Option<(usize, usize, usize, usize)> {
    RANGES.iter().find_map(|range| {
        let start = range.start.load(Acquire);
        (start != 0 && address >= start && address < range.end.load(Relaxed)).then(|| {
            (
                start,
                range.table.load(Relaxed),
                range.count.load(Relaxed),
                range.kind.load(Relaxed),
            )
        })
    })
}

fn in_windows_code(address: usize) -> bool {
    code_range(address).is_some_and(|range| range.3 == RANGE_WINDOWS)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RuntimeFunction {
    begin: u32,
    end: u32,
    unwind: u32,
}

/// Unwind tables that the game adds itself, for code it makes at run time.
struct DynamicTable {
    id: usize,
    table: usize,
    count: usize,
    base: usize,
    start: usize,
    end: usize,
    callback: usize,
    context: usize,
}

static DYNAMIC_TABLES: RwLock<Vec<DynamicTable>> = RwLock::new(Vec::new());

/// Finds the unwind table entry for the function an address is in.
///
/// # Safety
/// The tables must be valid, which the loader and RtlAddFunctionTable check.
unsafe fn lookup_function(pc: usize, base: &mut usize) -> *const RuntimeFunction {
    let search = |image: usize, table: usize, count: usize| -> *const RuntimeFunction {
        let rva = pc.wrapping_sub(image);
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = (low + high) / 2;
            let entry = (table + middle * 12) as *const RuntimeFunction;
            // SAFETY: the entry is inside the table.
            let function = unsafe { ptr::read_unaligned(entry) };
            if rva < function.begin as usize {
                high = middle;
            } else if rva >= function.end as usize {
                low = middle + 1;
            } else {
                return entry;
            }
        }
        ptr::null()
    };
    if let Some((start, table, count, _)) = code_range(pc) {
        *base = start;
        let found = search(start, table, count);
        // An entry can point to another one, with its lowest bit set.
        // SAFETY: the entry is inside the table.
        if !found.is_null() && unsafe { (*found).unwind } & 1 != 0 {
            return (start + (unsafe { (*found).unwind } & !1) as usize) as *const RuntimeFunction;
        }
        return found;
    }
    let tables = DYNAMIC_TABLES
        .read()
        .unwrap_or_else(|error| error.into_inner());
    for table in tables.iter() {
        if pc < table.start || pc >= table.end {
            continue;
        }
        *base = table.base;
        if table.callback != 0 {
            type Callback = unsafe extern "win64" fn(usize, usize) -> *const RuntimeFunction;
            // SAFETY: the game gave this callback for its own code.
            return unsafe { mem::transmute::<usize, Callback>(table.callback)(pc, table.context) };
        }
        let rva = pc - table.base;
        for index in 0..table.count {
            let entry = (table.table + index * 12) as *const RuntimeFunction;
            // SAFETY: the entry is inside the game's table.
            let function = unsafe { ptr::read_unaligned(entry) };
            if rva >= function.begin as usize && rva < function.end as usize {
                return entry;
            }
        }
    }
    ptr::null()
}

// ---------------------------------------------------------------------------
// Windows structures for exceptions
// ---------------------------------------------------------------------------

/// Windows' CONTEXT for x64: all of a thread's registers.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Context {
    home: [u64; 6],
    flags: u32,
    mx_csr: u32,
    segments: [u16; 6],
    eflags: u32,
    debug: [u64; 6],
    /// rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, then r8 to r15.
    regs: [u64; 16],
    rip: u64,
    /// The FXSAVE format. The XMM registers start at 160.
    float: [u8; 512],
    vector: [u8; 416],
    vector_control: u64,
    debug_control: [u64; 5],
}

const _: () = assert!(mem::size_of::<Context>() == 0x4d0);
const _: () = assert!(mem::offset_of!(Context, regs) == 0x78);
const _: () = assert!(mem::offset_of!(Context, rip) == 0xf8);
const _: () = assert!(mem::offset_of!(Context, float) == 0x100);

const RAX: usize = 0;
const RSP: usize = 4;
const RBP: usize = 5;

const CONTEXT_ALL: u32 = 0x10000f;
const CONTEXT_FLOATING_POINT: u32 = 0x8;

impl Context {
    fn rsp(&self) -> usize {
        self.regs[RSP] as usize
    }

    fn xmm_at(&mut self, register: usize) -> *mut [u8; 16] {
        self.float[160 + register * 16..].as_mut_ptr().cast()
    }

    fn set_windows_segments(&mut self) {
        self.segments = [0x33, 0x2b, 0x2b, 0x53, 0x2b, 0x2b];
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ExceptionRecord {
    code: u32,
    flags: u32,
    next: usize,
    address: usize,
    count: u32,
    info: [usize; 15],
}

const _: () = assert!(mem::size_of::<ExceptionRecord>() == 0x98);

impl ExceptionRecord {
    fn new(code: u32, flags: u32, address: usize) -> Self {
        Self {
            code,
            flags,
            next: 0,
            address,
            count: 0,
            info: [0; 15],
        }
    }
}

#[repr(C)]
struct DispatcherContext {
    control_pc: usize,
    image_base: usize,
    function_entry: *const RuntimeFunction,
    establisher_frame: usize,
    target_ip: usize,
    context_record: *mut Context,
    language_handler: usize,
    handler_data: usize,
    history_table: usize,
    scope_index: u32,
    fill: u32,
}

impl DispatcherContext {
    fn new() -> Self {
        Self {
            control_pc: 0,
            image_base: 0,
            function_entry: ptr::null(),
            establisher_frame: 0,
            target_ip: 0,
            context_record: ptr::null_mut(),
            language_handler: 0,
            handler_data: 0,
            history_table: 0,
            scope_index: 0,
            fill: 0,
        }
    }
}

#[repr(C)]
struct ExceptionPointers {
    record: *mut ExceptionRecord,
    context: *mut Context,
}

const EXCEPTION_NONCONTINUABLE: u32 = 0x1;
const EXCEPTION_UNWINDING: u32 = 0x2;
const EXCEPTION_EXIT_UNWIND: u32 = 0x4;
const EXCEPTION_STACK_INVALID: u32 = 0x8;
const EXCEPTION_NESTED_CALL: u32 = 0x10;
const EXCEPTION_TARGET_UNWIND: u32 = 0x20;
const EXCEPTION_COLLIDED_UNWIND: u32 = 0x40;

const STATUS_ACCESS_VIOLATION: u32 = 0xc000_0005;
const STATUS_INTEGER_DIVIDE_BY_ZERO: u32 = 0xc000_0094;
const STATUS_INTEGER_OVERFLOW: u32 = 0xc000_0095;
const STATUS_ILLEGAL_INSTRUCTION: u32 = 0xc000_001d;
const STATUS_PRIVILEGED_INSTRUCTION: u32 = 0xc000_0096;
const STATUS_BREAKPOINT: u32 = 0x8000_0003;
const STATUS_SINGLE_STEP: u32 = 0x8000_0004;
const STATUS_FLOAT_DIVIDE_BY_ZERO: u32 = 0xc000_008e;
const STATUS_FLOAT_INEXACT_RESULT: u32 = 0xc000_008f;
const STATUS_FLOAT_INVALID_OPERATION: u32 = 0xc000_0090;
const STATUS_FLOAT_OVERFLOW: u32 = 0xc000_0091;
const STATUS_FLOAT_UNDERFLOW: u32 = 0xc000_0093;
const STATUS_STACK_OVERFLOW: u32 = 0xc000_00fd;
const STATUS_UNWIND: u32 = 0xc000_0027;
const STATUS_UNWIND_CONSOLIDATE: u32 = 0x8000_0029;
const STATUS_LONGJUMP: u32 = 0x8000_0026;
const STATUS_NONCONTINUABLE_EXCEPTION: u32 = 0xc000_0025;
const STATUS_INVALID_DISPOSITION: u32 = 0xc000_0026;

const UNW_FLAG_EHANDLER: u32 = 1;
const UNW_FLAG_UHANDLER: u32 = 2;
const UNW_FLAG_CHAININFO: u8 = 4;

const DISPOSITION_CONTINUE_EXECUTION: usize = 0;
const DISPOSITION_CONTINUE_SEARCH: usize = 1;
const DISPOSITION_NESTED: usize = 2;
const DISPOSITION_COLLIDED: usize = 3;

const FILTER_EXECUTE_HANDLER: i32 = 1;
const FILTER_CONTINUE_EXECUTION: i32 = -1;

// ---------------------------------------------------------------------------
// Assembly
// ---------------------------------------------------------------------------

unsafe extern "win64" {
    /// Calls `function(a, b, c, d)` so that unwinding from it goes straight to
    /// the code that `frame` describes, with `frame`'s registers. Returns the
    /// function's result.
    fn jom_call_with_frame(
        function: usize,
        a: usize,
        b: usize,
        c: usize,
        d: usize,
        frame: *const Context,
    ) -> usize;
    /// Calls a thread's entry point. ExitThread jumps back to its end.
    fn jom_call_entry(function: usize, parameter: usize, exit_rsp: *mut usize) -> u32;
    fn jom_exit_to_entry(rsp: usize, code: u32) -> !;
    /// Loads every register from a CONTEXT and jumps to its address.
    fn jom_restore_context(context: *const Context) -> !;
    /// Saves the caller's registers in a CONTEXT, then calls `rax(rcx, rdx,
    /// r8, r9, context)`.
    fn jom_capture_and_call();
}

unsafe extern "C" {
    static jom_unwind_base: u8;
    static jom_unwind_end: u8;
    static jom_function_table: u8;
}

global_asm!(
    ".text",
    ".p2align 4",
    ".globl _jom_unwind_base",
    ".private_extern _jom_unwind_base",
    "_jom_unwind_base:",
    ".globl _jom_call_with_frame",
    ".private_extern _jom_call_with_frame",
    "_jom_call_with_frame:",
    "push rbp",
    "push rbx",
    "push rdi",
    "push rsi",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "sub rsp, 0xa8",
    "movdqu xmmword ptr [rsp + 0x00], xmm6",
    "movdqu xmmword ptr [rsp + 0x10], xmm7",
    "movdqu xmmword ptr [rsp + 0x20], xmm8",
    "movdqu xmmword ptr [rsp + 0x30], xmm9",
    "movdqu xmmword ptr [rsp + 0x40], xmm10",
    "movdqu xmmword ptr [rsp + 0x50], xmm11",
    "movdqu xmmword ptr [rsp + 0x60], xmm12",
    "movdqu xmmword ptr [rsp + 0x70], xmm13",
    "movdqu xmmword ptr [rsp + 0x80], xmm14",
    "movdqu xmmword ptr [rsp + 0x90], xmm15",
    // The fifth and sixth arguments, past the 0xe8 bytes saved here.
    "mov r10, qword ptr [rsp + 0x110]",
    "mov rax, qword ptr [rsp + 0x118]",
    "mov r11, rcx",
    // A machine frame: rip, cs, rflags, rsp, ss.
    "sub rsp, 0x30",
    "mov rcx, qword ptr [rax + 0xf8]",
    "mov qword ptr [rsp + 0x00], rcx",
    "mov qword ptr [rsp + 0x08], 0x33",
    "mov ecx, dword ptr [rax + 0x44]",
    "mov qword ptr [rsp + 0x10], rcx",
    "mov rcx, qword ptr [rax + 0x98]",
    "mov qword ptr [rsp + 0x18], rcx",
    "mov qword ptr [rsp + 0x20], 0x2b",
    "sub rsp, 0x20",
    "mov rbx, qword ptr [rax + 0x90]",
    "mov rbp, qword ptr [rax + 0xa0]",
    "mov rsi, qword ptr [rax + 0xa8]",
    "mov rdi, qword ptr [rax + 0xb0]",
    "mov r12, qword ptr [rax + 0xd8]",
    "mov r13, qword ptr [rax + 0xe0]",
    "mov r14, qword ptr [rax + 0xe8]",
    "mov r15, qword ptr [rax + 0xf0]",
    "movdqu xmm6, xmmword ptr [rax + 0x200]",
    "movdqu xmm7, xmmword ptr [rax + 0x210]",
    "movdqu xmm8, xmmword ptr [rax + 0x220]",
    "movdqu xmm9, xmmword ptr [rax + 0x230]",
    "movdqu xmm10, xmmword ptr [rax + 0x240]",
    "movdqu xmm11, xmmword ptr [rax + 0x250]",
    "movdqu xmm12, xmmword ptr [rax + 0x260]",
    "movdqu xmm13, xmmword ptr [rax + 0x270]",
    "movdqu xmm14, xmmword ptr [rax + 0x280]",
    "movdqu xmm15, xmmword ptr [rax + 0x290]",
    "mov rcx, rdx",
    "mov rdx, r8",
    "mov r8, r9",
    "mov r9, r10",
    "call r11",
    // Unwinding from here: skip the 0x20 bytes, then use the machine frame.
    "add rsp, 0x50",
    "movdqu xmm6, xmmword ptr [rsp + 0x00]",
    "movdqu xmm7, xmmword ptr [rsp + 0x10]",
    "movdqu xmm8, xmmword ptr [rsp + 0x20]",
    "movdqu xmm9, xmmword ptr [rsp + 0x30]",
    "movdqu xmm10, xmmword ptr [rsp + 0x40]",
    "movdqu xmm11, xmmword ptr [rsp + 0x50]",
    "movdqu xmm12, xmmword ptr [rsp + 0x60]",
    "movdqu xmm13, xmmword ptr [rsp + 0x70]",
    "movdqu xmm14, xmmword ptr [rsp + 0x80]",
    "movdqu xmm15, xmmword ptr [rsp + 0x90]",
    "add rsp, 0xa8",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rsi",
    "pop rdi",
    "pop rbx",
    "pop rbp",
    "ret",
    "_jom_call_with_frame_end:",
    // UNWIND_INFO: version 1, no prolog, two codes: UWOP_ALLOC_SMALL of
    // 0x20, then UWOP_PUSH_MACHFRAME.
    ".p2align 2",
    "_jom_call_with_frame_unwind:",
    ".byte 1, 0, 2, 0",
    ".byte 0, 0x32",
    ".byte 0, 0x0a",
    ".p2align 2",
    ".globl _jom_function_table",
    ".private_extern _jom_function_table",
    "_jom_function_table:",
    ".long _jom_call_with_frame - _jom_unwind_base",
    ".long _jom_call_with_frame_end - _jom_unwind_base",
    ".long _jom_call_with_frame_unwind - _jom_unwind_base",
    ".globl _jom_unwind_end",
    ".private_extern _jom_unwind_end",
    "_jom_unwind_end:",
    "",
    ".p2align 4",
    ".globl _jom_call_entry",
    ".private_extern _jom_call_entry",
    "_jom_call_entry:",
    "push rbp",
    "push rbx",
    "push rdi",
    "push rsi",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "sub rsp, 0xa8",
    "movdqu xmmword ptr [rsp + 0x00], xmm6",
    "movdqu xmmword ptr [rsp + 0x10], xmm7",
    "movdqu xmmword ptr [rsp + 0x20], xmm8",
    "movdqu xmmword ptr [rsp + 0x30], xmm9",
    "movdqu xmmword ptr [rsp + 0x40], xmm10",
    "movdqu xmmword ptr [rsp + 0x50], xmm11",
    "movdqu xmmword ptr [rsp + 0x60], xmm12",
    "movdqu xmmword ptr [rsp + 0x70], xmm13",
    "movdqu xmmword ptr [rsp + 0x80], xmm14",
    "movdqu xmmword ptr [rsp + 0x90], xmm15",
    "stmxcsr dword ptr [rsp + 0xa0]",
    "mov qword ptr [r8], rsp",
    "mov rax, rcx",
    "mov rcx, rdx",
    "sub rsp, 0x20",
    "call rax",
    // Part of the function, not one of its own that the linker could
    // move away.
    ".alt_entry _jom_call_entry_return",
    ".globl _jom_call_entry_return",
    ".private_extern _jom_call_entry_return",
    "_jom_call_entry_return:",
    "add rsp, 0x20",
    "_jom_entry_done:",
    "ldmxcsr dword ptr [rsp + 0xa0]",
    "movdqu xmm6, xmmword ptr [rsp + 0x00]",
    "movdqu xmm7, xmmword ptr [rsp + 0x10]",
    "movdqu xmm8, xmmword ptr [rsp + 0x20]",
    "movdqu xmm9, xmmword ptr [rsp + 0x30]",
    "movdqu xmm10, xmmword ptr [rsp + 0x40]",
    "movdqu xmm11, xmmword ptr [rsp + 0x50]",
    "movdqu xmm12, xmmword ptr [rsp + 0x60]",
    "movdqu xmm13, xmmword ptr [rsp + 0x70]",
    "movdqu xmm14, xmmword ptr [rsp + 0x80]",
    "movdqu xmm15, xmmword ptr [rsp + 0x90]",
    "add rsp, 0xa8",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rsi",
    "pop rdi",
    "pop rbx",
    "pop rbp",
    "cld",
    "ret",
    ".globl _jom_exit_to_entry",
    ".private_extern _jom_exit_to_entry",
    "_jom_exit_to_entry:",
    "mov rsp, rcx",
    "mov eax, edx",
    "jmp _jom_entry_done",
    "",
    ".p2align 4",
    ".globl _jom_restore_context",
    ".private_extern _jom_restore_context",
    "_jom_restore_context:",
    "movdqu xmm0, xmmword ptr [rcx + 0x1a0]",
    "movdqu xmm1, xmmword ptr [rcx + 0x1b0]",
    "movdqu xmm2, xmmword ptr [rcx + 0x1c0]",
    "movdqu xmm3, xmmword ptr [rcx + 0x1d0]",
    "movdqu xmm4, xmmword ptr [rcx + 0x1e0]",
    "movdqu xmm5, xmmword ptr [rcx + 0x1f0]",
    "movdqu xmm6, xmmword ptr [rcx + 0x200]",
    "movdqu xmm7, xmmword ptr [rcx + 0x210]",
    "movdqu xmm8, xmmword ptr [rcx + 0x220]",
    "movdqu xmm9, xmmword ptr [rcx + 0x230]",
    "movdqu xmm10, xmmword ptr [rcx + 0x240]",
    "movdqu xmm11, xmmword ptr [rcx + 0x250]",
    "movdqu xmm12, xmmword ptr [rcx + 0x260]",
    "movdqu xmm13, xmmword ptr [rcx + 0x270]",
    "movdqu xmm14, xmmword ptr [rcx + 0x280]",
    "movdqu xmm15, xmmword ptr [rcx + 0x290]",
    "ldmxcsr dword ptr [rcx + 0x34]",
    "fldcw word ptr [rcx + 0x100]",
    // rip, rax, rflags and rcx go just below the new stack, then pop.
    "mov rax, qword ptr [rcx + 0x98]",
    "mov rdx, qword ptr [rcx + 0xf8]",
    "mov qword ptr [rax - 8], rdx",
    "mov rdx, qword ptr [rcx + 0x78]",
    "mov qword ptr [rax - 16], rdx",
    "mov edx, dword ptr [rcx + 0x44]",
    "mov qword ptr [rax - 24], rdx",
    "mov rdx, qword ptr [rcx + 0x80]",
    "mov qword ptr [rax - 32], rdx",
    "mov rdx, qword ptr [rcx + 0x88]",
    "mov rbx, qword ptr [rcx + 0x90]",
    "mov rbp, qword ptr [rcx + 0xa0]",
    "mov rsi, qword ptr [rcx + 0xa8]",
    "mov rdi, qword ptr [rcx + 0xb0]",
    "mov r8, qword ptr [rcx + 0xb8]",
    "mov r9, qword ptr [rcx + 0xc0]",
    "mov r10, qword ptr [rcx + 0xc8]",
    "mov r11, qword ptr [rcx + 0xd0]",
    "mov r12, qword ptr [rcx + 0xd8]",
    "mov r13, qword ptr [rcx + 0xe0]",
    "mov r14, qword ptr [rcx + 0xe8]",
    "mov r15, qword ptr [rcx + 0xf0]",
    "lea rsp, [rax - 32]",
    "pop rcx",
    "popfq",
    "pop rax",
    "ret",
    "",
    // Entered with a jump: rax is the function to call, and the stack is as
    // the caller left it. The CONTEXT is at rsp + 0x30, far enough from the
    // caller's stack that restoring it can't overwrite it.
    ".p2align 4",
    ".globl _jom_capture_and_call",
    ".private_extern _jom_capture_and_call",
    "_jom_capture_and_call:",
    "sub rsp, 0x538",
    "mov qword ptr [rsp + 0x30 + 0x78], 0",
    "mov qword ptr [rsp + 0x30 + 0x80], rcx",
    "mov qword ptr [rsp + 0x30 + 0x88], rdx",
    "mov qword ptr [rsp + 0x30 + 0x90], rbx",
    "mov qword ptr [rsp + 0x30 + 0xa0], rbp",
    "mov qword ptr [rsp + 0x30 + 0xa8], rsi",
    "mov qword ptr [rsp + 0x30 + 0xb0], rdi",
    "mov qword ptr [rsp + 0x30 + 0xb8], r8",
    "mov qword ptr [rsp + 0x30 + 0xc0], r9",
    "mov qword ptr [rsp + 0x30 + 0xc8], r10",
    "mov qword ptr [rsp + 0x30 + 0xd0], r11",
    "mov qword ptr [rsp + 0x30 + 0xd8], r12",
    "mov qword ptr [rsp + 0x30 + 0xe0], r13",
    "mov qword ptr [rsp + 0x30 + 0xe8], r14",
    "mov qword ptr [rsp + 0x30 + 0xf0], r15",
    "mov r10, qword ptr [rsp + 0x538]",
    "mov qword ptr [rsp + 0x30 + 0xf8], r10",
    "lea r10, [rsp + 0x540]",
    "mov qword ptr [rsp + 0x30 + 0x98], r10",
    "pushfq",
    "pop r10",
    "mov dword ptr [rsp + 0x30 + 0x44], r10d",
    "stmxcsr dword ptr [rsp + 0x30 + 0x34]",
    "stmxcsr dword ptr [rsp + 0x30 + 0x118]",
    "fnstcw word ptr [rsp + 0x30 + 0x100]",
    "movdqu xmmword ptr [rsp + 0x30 + 0x1a0], xmm0",
    "movdqu xmmword ptr [rsp + 0x30 + 0x1b0], xmm1",
    "movdqu xmmword ptr [rsp + 0x30 + 0x1c0], xmm2",
    "movdqu xmmword ptr [rsp + 0x30 + 0x1d0], xmm3",
    "movdqu xmmword ptr [rsp + 0x30 + 0x1e0], xmm4",
    "movdqu xmmword ptr [rsp + 0x30 + 0x1f0], xmm5",
    "movdqu xmmword ptr [rsp + 0x30 + 0x200], xmm6",
    "movdqu xmmword ptr [rsp + 0x30 + 0x210], xmm7",
    "movdqu xmmword ptr [rsp + 0x30 + 0x220], xmm8",
    "movdqu xmmword ptr [rsp + 0x30 + 0x230], xmm9",
    "movdqu xmmword ptr [rsp + 0x30 + 0x240], xmm10",
    "movdqu xmmword ptr [rsp + 0x30 + 0x250], xmm11",
    "movdqu xmmword ptr [rsp + 0x30 + 0x260], xmm12",
    "movdqu xmmword ptr [rsp + 0x30 + 0x270], xmm13",
    "movdqu xmmword ptr [rsp + 0x30 + 0x280], xmm14",
    "movdqu xmmword ptr [rsp + 0x30 + 0x290], xmm15",
    "mov dword ptr [rsp + 0x30 + 0x30], 0x10000f",
    "mov word ptr [rsp + 0x30 + 0x38], 0x33",
    "mov word ptr [rsp + 0x30 + 0x3a], 0x2b",
    "mov word ptr [rsp + 0x30 + 0x3c], 0x2b",
    "mov word ptr [rsp + 0x30 + 0x3e], 0x53",
    "mov word ptr [rsp + 0x30 + 0x40], 0x2b",
    "mov word ptr [rsp + 0x30 + 0x42], 0x2b",
    "lea r10, [rsp + 0x30]",
    "mov qword ptr [rsp + 0x20], r10",
    "call rax",
    "add rsp, 0x538",
    "ret",
);

thread_local! {
    /// The handlers running on this thread through [`call_with_frame`],
    /// innermost last: where on the stack each was called from, and the
    /// context that unwinding out of it continues with.
    static HANDLER_FRAMES: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Calls a Windows handler through `jom_call_with_frame`, and remembers its
/// frame while it runs. Our Rust handlers, such as `__CxxFrameHandler3`,
/// have no unwind information, so when one calls RtlUnwindEx the unwind
/// starts from this frame instead of from the Rust code.
///
/// # Safety
/// As `jom_call_with_frame`.
unsafe fn call_with_frame(
    function: usize,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    frame: *const Context,
) -> usize {
    let marker = 0u8;
    let here = &raw const marker as usize;
    let _ = HANDLER_FRAMES.try_with(|frames| {
        if let Ok(mut frames) = frames.try_borrow_mut() {
            frames.push((here, frame as usize));
        }
    });
    // SAFETY: the caller checks the function and frame.
    let result = unsafe { jom_call_with_frame(function, a, b, c, d, frame) };
    // This one, and any that an unwind jumped out of without returning.
    forget_handler_frames(here);
    result
}

/// The frame of the innermost handler that's still running on this
/// thread's stack, which is above `rsp`.
fn innermost_handler_frame(rsp: usize) -> Option<*const Context> {
    HANDLER_FRAMES
        .try_with(|frames| {
            frames
                .try_borrow()
                .ok()?
                .iter()
                .filter(|&&(at, _)| at > rsp)
                .min_by_key(|&&(at, _)| at)
                .map(|&(_, frame)| frame as *const Context)
        })
        .ok()
        .flatten()
}

/// Forgets handlers whose frames are below `rsp`, which a thread continuing
/// at `rsp` has left for good.
fn forget_handler_frames(rsp: usize) {
    let _ = HANDLER_FRAMES.try_with(|frames| {
        if let Ok(mut frames) = frames.try_borrow_mut() {
            frames.retain(|&(at, _)| at > rsp);
        }
    });
}

/// Makes a Windows function that gets its caller's registers as a fifth
/// argument, which functions such as RaiseException need.
macro_rules! with_caller_context {
    ($name:ident => $body:path) => {
        #[unsafe(naked)]
        unsafe extern "win64" fn $name() {
            naked_asm!(
                "lea rax, [rip + {body}]",
                "jmp {common}",
                body = sym $body,
                common = sym jom_capture_and_call,
            )
        }
    };
}

with_caller_context!(raise_exception => raise_exception_body);
with_caller_context!(rtl_raise_exception => rtl_raise_exception_body);
with_caller_context!(rtl_unwind => rtl_unwind_body);
with_caller_context!(rtl_unwind_ex => rtl_unwind_ex_body);
with_caller_context!(rtl_capture_stack_back_trace => capture_stack_back_trace_body);

/// RtlCaptureContext: the caller's registers, as if this had returned.
#[unsafe(naked)]
unsafe extern "win64" fn rtl_capture_context(_context: *mut Context) {
    naked_asm!(
        "mov qword ptr [rcx + 0x78], rax",
        "pushfq",
        "pop rax",
        "mov dword ptr [rcx + 0x44], eax",
        "mov rax, qword ptr [rcx + 0x78]",
        "mov qword ptr [rcx + 0x80], rcx",
        "mov qword ptr [rcx + 0x88], rdx",
        "mov qword ptr [rcx + 0x90], rbx",
        "mov qword ptr [rcx + 0xa0], rbp",
        "mov qword ptr [rcx + 0xa8], rsi",
        "mov qword ptr [rcx + 0xb0], rdi",
        "mov qword ptr [rcx + 0xb8], r8",
        "mov qword ptr [rcx + 0xc0], r9",
        "mov qword ptr [rcx + 0xc8], r10",
        "mov qword ptr [rcx + 0xd0], r11",
        "mov qword ptr [rcx + 0xd8], r12",
        "mov qword ptr [rcx + 0xe0], r13",
        "mov qword ptr [rcx + 0xe8], r14",
        "mov qword ptr [rcx + 0xf0], r15",
        "lea rax, [rsp + 8]",
        "mov qword ptr [rcx + 0x98], rax",
        "mov rax, qword ptr [rsp]",
        "mov qword ptr [rcx + 0xf8], rax",
        "mov rax, qword ptr [rcx + 0x78]",
        "stmxcsr dword ptr [rcx + 0x34]",
        "stmxcsr dword ptr [rcx + 0x118]",
        "fnstcw word ptr [rcx + 0x100]",
        "movdqu xmmword ptr [rcx + 0x1a0], xmm0",
        "movdqu xmmword ptr [rcx + 0x1b0], xmm1",
        "movdqu xmmword ptr [rcx + 0x1c0], xmm2",
        "movdqu xmmword ptr [rcx + 0x1d0], xmm3",
        "movdqu xmmword ptr [rcx + 0x1e0], xmm4",
        "movdqu xmmword ptr [rcx + 0x1f0], xmm5",
        "movdqu xmmword ptr [rcx + 0x200], xmm6",
        "movdqu xmmword ptr [rcx + 0x210], xmm7",
        "movdqu xmmword ptr [rcx + 0x220], xmm8",
        "movdqu xmmword ptr [rcx + 0x230], xmm9",
        "movdqu xmmword ptr [rcx + 0x240], xmm10",
        "movdqu xmmword ptr [rcx + 0x250], xmm11",
        "movdqu xmmword ptr [rcx + 0x260], xmm12",
        "movdqu xmmword ptr [rcx + 0x270], xmm13",
        "movdqu xmmword ptr [rcx + 0x280], xmm14",
        "movdqu xmmword ptr [rcx + 0x290], xmm15",
        "mov dword ptr [rcx + 0x30], 0x10000f",
        "mov word ptr [rcx + 0x38], 0x33",
        "mov word ptr [rcx + 0x3a], 0x2b",
        "mov word ptr [rcx + 0x3c], 0x2b",
        "mov word ptr [rcx + 0x3e], 0x53",
        "mov word ptr [rcx + 0x40], 0x2b",
        "mov word ptr [rcx + 0x42], 0x2b",
        "ret",
    )
}

/// The current thread's TEB, or 0 if it isn't a Windows thread.
fn current_teb() -> usize {
    let teb: usize;
    // SAFETY: on macOS, gs points to this thread's pthread values, and slot
    // 6 is always there.
    unsafe { asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, readonly, preserves_flags)) };
    teb
}

/// # Safety
/// The values must stay valid while this thread runs Windows code.
unsafe fn set_gs(teb: usize, tls: usize) {
    // SAFETY: slots 6 and 11 are ours to use, as the module comment says.
    unsafe {
        asm!(
            "mov gs:[0x30], {teb}",
            "mov gs:[0x58], {tls}",
            teb = in(reg) teb,
            tls = in(reg) tls,
            options(nostack, preserves_flags),
        )
    };
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

const TEB_SIZE: usize = 0x2000;
const TEB_STACK_BASE: usize = 0x8;
const TEB_STACK_LIMIT: usize = 0x10;
const TEB_SELF: usize = 0x30;
const TEB_PROCESS_ID: usize = 0x40;
const TEB_THREAD_ID: usize = 0x48;
const TEB_TLS_POINTER: usize = 0x58;
const TEB_PEB: usize = 0x60;
const TEB_LAST_ERROR: usize = 0x68;
const TEB_LOCALE: usize = 0x108;
const TEB_DEALLOCATION_STACK: usize = 0x1478;
const TEB_TLS_SLOTS: usize = 0x1480;
const TEB_TLS_EXPANSION: usize = 0x1780;
const TEB_FLS_DATA: usize = 0x17c8;
/// Past the end of Windows' TEB: our ThreadInfo.
const TEB_INFO: usize = 0x1ff8;

/// How many modules can have TLS variables.
const TLS_MODULES: usize = 128;
const TLS_SLOTS: usize = 64;
const TLS_EXPANSION_SLOTS: usize = 1024;
const FLS_SLOTS: usize = 1024;

struct ThreadInfo {
    teb: usize,
    /// The TLS array: one block for each module with TLS variables.
    tls: usize,
    /// Where ExitThread returns to, or 0.
    exit_rsp: usize,
    /// Whether it ended with ExitThread.
    exited: bool,
}

/// Every Windows thread's ThreadInfo.
static THREADS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// The TLS template for each module TLS index.
static TLS_TEMPLATES: Mutex<Vec<Option<TlsTemplate>>> = Mutex::new(Vec::new());

struct Adopted(Cell<usize>);

impl Drop for Adopted {
    fn drop(&mut self) {
        let info = self.0.get();
        if info != 0 {
            // SAFETY: the thread is ending, and this is its own info.
            unsafe { free_thread(info as *mut ThreadInfo) };
        }
    }
}

fn current_info() -> *mut ThreadInfo {
    ensure_windows_thread();
    // SAFETY: this thread has a TEB.
    unsafe { read::<usize>(current_teb() + TEB_INFO) as *mut ThreadInfo }
}

fn alloc_tls_block(template: &TlsTemplate) -> usize {
    // SAFETY: the layout has a non-zero size, and the template is inside
    // its module.
    unsafe {
        let block = alloc_zeroed(template.layout());
        if block.is_null() {
            exit_now(1);
        }
        let size = template.end.saturating_sub(template.start);
        ptr::copy_nonoverlapping(template.start as *const u8, block, size);
        block as usize
    }
}

/// Gives a module a TLS index and gives every thread its TLS block.
fn add_module_tls(template: &TlsTemplate) {
    let mut templates = lock(&TLS_TEMPLATES);
    let index = templates
        .iter()
        .position(Option::is_none)
        .unwrap_or(templates.len());
    if index >= TLS_MODULES {
        crate::log!("too many modules with TLS variables");
        return;
    }
    if index == templates.len() {
        templates.push(None);
    }
    templates[index] = Some(*template);
    // SAFETY: the index variable is inside its module.
    unsafe { write::<u32>(template.index_address, index as u32) };
    for &info in lock(&THREADS).iter() {
        // SAFETY: every listed thread has a TLS array with room.
        unsafe {
            let array = (*(info as *mut ThreadInfo)).tls as *mut usize;
            *array.add(index) = alloc_tls_block(template);
        }
    }
}

fn remove_module_tls(index: usize) {
    let mut templates = lock(&TLS_TEMPLATES);
    let Some(Some(template)) = templates.get(index).copied() else {
        return;
    };
    templates[index] = None;
    for &info in lock(&THREADS).iter() {
        // SAFETY: every listed thread has a TLS array with room, and each
        // block was made with this layout.
        unsafe {
            let array = (*(info as *mut ThreadInfo)).tls as *mut usize;
            let block = mem::replace(&mut *array.add(index), 0);
            if block != 0 {
                dealloc(block as *mut u8, template.layout());
            }
        }
    }
}

/// Gives this thread its TEB and TLS blocks.
///
/// # Safety
/// The thread mustn't have a TEB, and the loader lock must be held.
unsafe fn setup_thread(id: u32, adopted: bool) -> *mut ThreadInfo {
    let teb = map_zeroed(TEB_SIZE);
    // SAFETY: the TEB is new, and the TLS array has room for every index.
    unsafe {
        let me = sys::pthread_self();
        let top = sys::pthread_get_stackaddr_np(me) as usize;
        let bottom = top - sys::pthread_get_stacksize_np(me);
        write(teb + TEB_STACK_BASE, top);
        write(teb + TEB_STACK_LIMIT, bottom);
        write(teb + TEB_DEALLOCATION_STACK, bottom);
        write(teb + TEB_SELF, teb);
        write(teb + TEB_PROCESS_ID, sys::getpid() as usize);
        write(teb + TEB_THREAD_ID, id as usize);
        write(teb + TEB_PEB, PEB.load(Relaxed));
        write::<u32>(teb + TEB_LOCALE, 0x409);
        let tls = Box::into_raw(Box::new([0usize; TLS_MODULES])) as usize;
        write(teb + TEB_TLS_POINTER, tls);
        let info = Box::into_raw(Box::new(ThreadInfo {
            teb,
            tls,
            exit_rsp: 0,
            exited: false,
        }));
        write(teb + TEB_INFO, info as usize);
        let templates = lock(&TLS_TEMPLATES);
        for (index, template) in templates.iter().enumerate() {
            if let Some(template) = template {
                *(tls as *mut usize).add(index) = alloc_tls_block(template);
            }
        }
        {
            let mut threads = lock(&THREADS);
            threads.push(info as usize);
            if !adopted {
                // In the same moment, so `windows_threads` counts it once.
                STARTING.fetch_sub(1, SeqCst);
            }
        }
        drop(templates);
        set_gs(teb, tls);
        crate::log!(
            "thread {id:#x} started{}",
            if adopted { " (adopted)" } else { "" }
        );
        info
    }
}

/// Tells each DLL that a thread started.
///
/// # Safety
/// The loader lock must be held, on the new thread.
unsafe fn thread_attach_all() {
    let modules = lock(&INIT_ORDER).clone();
    for module in modules {
        if !module.no_thread_calls.load(Relaxed) {
            // SAFETY: the module is initialized.
            unsafe { call_init(&module, DLL_THREAD_ATTACH, 0) };
        }
    }
}

/// Runs a thread from `new_thread`.
///
/// # Safety
/// `start` must be a Windows thread function.
unsafe fn run_windows_thread(id: u32, start: usize, parameter: usize) -> u32 {
    // SAFETY: this is a new thread, and `start` is the caller's.
    unsafe {
        let info = {
            let _lock = loader_lock();
            let info = setup_thread(id, false);
            thread_attach_all();
            info
        };
        let code = jom_call_entry(start, parameter, &raw mut (*info).exit_rsp);
        end_thread(info, code);
        code
    }
}

/// Tells the DLLs the thread is ending, runs its FLS callbacks and frees it.
/// Its handles are signalled with `code`.
///
/// # Safety
/// It must be the current thread's info, from `setup_thread`.
unsafe fn end_thread(info: *mut ThreadInfo, code: u32) {
    // SAFETY: the thread's TEB is still there for its last Windows calls.
    unsafe {
        if !EXITING.load(Relaxed) {
            let _lock = loader_lock();
            let modules = lock(&INIT_ORDER).clone();
            for module in modules.iter().rev() {
                if !module.no_thread_calls.load(Relaxed) {
                    call_init(module, DLL_THREAD_DETACH, 0);
                }
            }
        }
        run_fls_callbacks((*info).teb);
        super::kernel32::thread_ended(read::<u32>((*info).teb + TEB_THREAD_ID), code);
        free_thread(info);
    }
}

/// # Safety
/// It must be the current thread's info, and no Windows code may run on
/// this thread afterwards.
unsafe fn free_thread(info: *mut ThreadInfo) {
    // SAFETY: the thread's memory is only used by this thread.
    unsafe {
        lock(&THREADS).retain(|&other| other != info as usize);
        let teb = (*info).teb;
        let templates = lock(&TLS_TEMPLATES);
        let array = (*info).tls as *mut usize;
        for (index, template) in templates.iter().enumerate() {
            let block = *array.add(index);
            if let Some(template) = template
                && block != 0
            {
                dealloc(block as *mut u8, template.layout());
            }
        }
        drop(templates);
        drop(Box::from_raw(array as *mut [usize; TLS_MODULES]));
        let expansion = read::<usize>(teb + TEB_TLS_EXPANSION);
        if expansion != 0 {
            drop(Box::from_raw(
                expansion as *mut [usize; TLS_EXPANSION_SLOTS],
            ));
        }
        let fls = read::<usize>(teb + TEB_FLS_DATA);
        if fls != 0 {
            drop(Box::from_raw(fls as *mut [usize; FLS_SLOTS]));
        }
        set_gs(0, 0);
        sys::munmap(teb as *mut c_void, TEB_SIZE);
        drop(Box::from_raw(info));
    }
}

// ---------------------------------------------------------------------------
// Windows functions: last error, TLS and FLS
// ---------------------------------------------------------------------------

const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NO_MORE_ITEMS: u32 = 259;

unsafe extern "win64" fn get_last_error() -> u32 {
    last_error()
}

unsafe extern "win64" fn set_last_error_win(code: u32) {
    set_last_error(code);
}

static TLS_USED: Mutex<Vec<bool>> = Mutex::new(Vec::new());

/// Where a TLS slot is for a thread, making room for it if `create`.
///
/// # Safety
/// `teb` must be a live thread's TEB.
unsafe fn tls_slot(teb: usize, index: usize, create: bool) -> Option<*mut usize> {
    // SAFETY: the slots are inside the TEB, or in its expansion array.
    unsafe {
        if index < TLS_SLOTS {
            return Some((teb + TEB_TLS_SLOTS + index * 8) as *mut usize);
        }
        let index = index - TLS_SLOTS;
        if index >= TLS_EXPANSION_SLOTS {
            return None;
        }
        let mut expansion = read::<usize>(teb + TEB_TLS_EXPANSION);
        if expansion == 0 {
            if !create {
                return None;
            }
            expansion = Box::into_raw(Box::new([0usize; TLS_EXPANSION_SLOTS])) as usize;
            write(teb + TEB_TLS_EXPANSION, expansion);
        }
        Some((expansion + index * 8) as *mut usize)
    }
}

/// Clears a slot in every thread.
fn clear_tls_everywhere(index: usize) {
    for &info in lock(&THREADS).iter() {
        // SAFETY: listed threads are alive.
        unsafe {
            if let Some(slot) = tls_slot((*(info as *mut ThreadInfo)).teb, index, false) {
                *slot = 0;
            }
        }
    }
}

unsafe extern "win64" fn tls_alloc() -> u32 {
    let mut used = lock(&TLS_USED);
    used.resize(TLS_SLOTS + TLS_EXPANSION_SLOTS, false);
    let Some(index) = used.iter().position(|&taken| !taken) else {
        set_last_error(ERROR_NO_MORE_ITEMS);
        return u32::MAX;
    };
    used[index] = true;
    drop(used);
    clear_tls_everywhere(index);
    index as u32
}

unsafe extern "win64" fn tls_free(index: u32) -> i32 {
    let mut used = lock(&TLS_USED);
    let index = index as usize;
    if !used.get(index).copied().unwrap_or(false) {
        set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    used[index] = false;
    drop(used);
    clear_tls_everywhere(index);
    1
}

unsafe extern "win64" fn tls_get_value(index: u32) -> usize {
    ensure_windows_thread();
    if index as usize >= TLS_SLOTS + TLS_EXPANSION_SLOTS {
        set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    set_last_error(0);
    // SAFETY: this thread has a TEB.
    unsafe { tls_slot(current_teb(), index as usize, false).map_or(0, |slot| *slot) }
}

unsafe extern "win64" fn tls_set_value(index: u32, value: usize) -> i32 {
    ensure_windows_thread();
    // SAFETY: this thread has a TEB.
    match unsafe { tls_slot(current_teb(), index as usize, true) } {
        Some(slot) => {
            // SAFETY: the slot belongs to this thread.
            unsafe { *slot = value };
            1
        }
        None => {
            set_last_error(ERROR_INVALID_PARAMETER);
            0
        }
    }
}

/// Which FLS slots are taken, and their callbacks.
static FLS_CALLBACKS: Mutex<Vec<Option<usize>>> = Mutex::new(Vec::new());

/// # Safety
/// `teb` must be a live thread's TEB.
unsafe fn fls_array(teb: usize, create: bool) -> *mut usize {
    // SAFETY: the FLS pointer is inside the TEB.
    unsafe {
        let mut array = read::<usize>(teb + TEB_FLS_DATA);
        if array == 0 && create {
            array = Box::into_raw(Box::new([0usize; FLS_SLOTS])) as usize;
            write(teb + TEB_FLS_DATA, array);
        }
        array as *mut usize
    }
}

unsafe extern "win64" fn fls_alloc(callback: usize) -> u32 {
    let mut slots = lock(&FLS_CALLBACKS);
    if slots.is_empty() {
        // Windows never hands out slot 0.
        slots.push(Some(0));
    }
    let index = match slots.iter().position(Option::is_none) {
        Some(index) => index,
        None if slots.len() < FLS_SLOTS => {
            slots.push(None);
            slots.len() - 1
        }
        None => {
            set_last_error(ERROR_NO_MORE_ITEMS);
            return u32::MAX;
        }
    };
    slots[index] = Some(callback);
    index as u32
}

unsafe extern "win64" fn fls_free(index: u32) -> i32 {
    let index = index as usize;
    // The slot stays taken until every thread's value is out of it, so
    // FlsAlloc can't hand it out again and have the new value cleared.
    let (callback, values) = {
        let mut slots = lock(&FLS_CALLBACKS);
        let callback = match slots.get(index) {
            Some(&Some(callback)) if index != 0 => callback,
            _ => {
                set_last_error(ERROR_INVALID_PARAMETER);
                return 0;
            }
        };
        let mut values = Vec::new();
        for &info in lock(&THREADS).iter() {
            // SAFETY: listed threads are alive.
            unsafe {
                let array = fls_array((*(info as *mut ThreadInfo)).teb, false);
                if !array.is_null() {
                    values.push(mem::replace(&mut *array.add(index), 0));
                }
            }
        }
        slots[index] = None;
        (callback, values)
    };
    if callback != 0 {
        for value in values.into_iter().filter(|&value| value != 0) {
            // SAFETY: the game gave this callback for these values.
            unsafe { mem::transmute::<usize, unsafe extern "win64" fn(usize)>(callback)(value) };
        }
    }
    1
}

unsafe extern "win64" fn fls_get_value(index: u32) -> usize {
    ensure_windows_thread();
    let index = index as usize;
    if index == 0 || index >= FLS_SLOTS {
        set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    // SAFETY: this thread has a TEB.
    let array = unsafe { fls_array(current_teb(), false) };
    set_last_error(0);
    // SAFETY: the array has room for every index.
    if array.is_null() {
        0
    } else {
        unsafe { *array.add(index) }
    }
}

unsafe extern "win64" fn fls_set_value(index: u32, value: usize) -> i32 {
    ensure_windows_thread();
    let index = index as usize;
    if index == 0 || index >= FLS_SLOTS {
        set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    // SAFETY: this thread has a TEB, and the array has room for every index.
    unsafe { *fls_array(current_teb(), true).add(index) = value };
    1
}

/// Calls the FLS callbacks for a thread that is ending.
///
/// # Safety
/// `teb` must be the current thread's.
unsafe fn run_fls_callbacks(teb: usize) {
    // SAFETY: the array belongs to this thread.
    unsafe {
        let array = fls_array(teb, false);
        if array.is_null() {
            return;
        }
        // The values come out with the slots locked, so FlsFree on another
        // thread can't take the same value too.
        let taken: Vec<(usize, usize)> = {
            let callbacks = lock(&FLS_CALLBACKS);
            callbacks
                .iter()
                .enumerate()
                .skip(1)
                .filter_map(|(index, callback)| {
                    let value = mem::replace(&mut *array.add(index), 0);
                    let callback = (*callback)?;
                    (callback != 0 && value != 0).then_some((callback, value))
                })
                .collect()
        };
        for (callback, value) in taken {
            mem::transmute::<usize, unsafe extern "win64" fn(usize)>(callback)(value);
        }
    }
}

// ---------------------------------------------------------------------------
// Windows functions: threads and the process
// ---------------------------------------------------------------------------

unsafe extern "win64" fn exit_process_win(code: u32) -> ! {
    exit_process(code as i32)
}

/// Ends the process like ExitProcess: tells each DLL, then exits.
fn exit_process(code: i32) -> ! {
    if EXITING.swap(true, SeqCst) {
        exit_now(EXIT_CODE.load(Relaxed));
    }
    EXIT_CODE.store(code, Relaxed);
    crate::log!("exiting with code {code:#x}");
    // Windows stops the other threads first, which this can't do safely, so
    // a DLL that waits for one could wait forever.
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(5));
        exit_now(code);
    });
    // Before the watchdog above ends it.
    crate::windows::d3d11::finish_burst(Duration::from_secs(4));
    let _lock = loader_lock();
    let modules = lock(&INIT_ORDER).clone();
    for module in modules.iter().rev() {
        // SAFETY: the modules are initialized, and the loader lock is held.
        unsafe { call_init(module, DLL_PROCESS_DETACH, 1) };
    }
    exit_now(code)
}

unsafe extern "win64" fn exit_thread(code: u32) -> ! {
    let info = current_info();
    // SAFETY: the info is this thread's own.
    unsafe {
        if (*info).exit_rsp != 0 {
            (*info).exited = true;
            jom_exit_to_entry((*info).exit_rsp, code);
        }
        // A macOS thread that we adopted: there's nowhere to return to.
        crate::log!("ExitThread on an adopted thread");
        ADOPTED.with(|adopted| adopted.0.set(0));
        end_thread(info, code);
        sys::pthread_exit(ptr::null_mut())
    }
}

unsafe extern "win64" fn disable_thread_library_calls(module: usize) -> i32 {
    match module_by_base(module) {
        Some(module) => {
            module.no_thread_calls.store(true, Relaxed);
            1
        }
        None => {
            set_last_error(ERROR_INVALID_PARAMETER);
            0
        }
    }
}

unsafe extern "win64" fn ldr_disable_thread_callouts(module: usize) -> u32 {
    // SAFETY: it only looks the module up.
    if unsafe { disable_thread_library_calls(module) } != 0 {
        0
    } else {
        0xc000_0135
    }
}

// ---------------------------------------------------------------------------
// Missing functions
// ---------------------------------------------------------------------------

struct Missing {
    dll: String,
    name: String,
}

static STUBS: Mutex<(usize, usize)> = Mutex::new((0, 0));

/// A small function that reports `dll!name` as missing and stops the game.
fn missing_stub(dll: &str, name: &str) -> usize {
    const SIZE: usize = 32;
    let info = Box::into_raw(Box::new(Missing {
        dll: dll.to_ascii_lowercase(),
        name: name.to_string(),
    })) as u64;
    let mut stubs = lock(&STUBS);
    if stubs.0 + SIZE > stubs.1 {
        let chunk = 0x10000;
        // SAFETY: this asks for new memory.
        let memory = unsafe {
            sys::mmap(
                ptr::null_mut(),
                chunk,
                sys::PROT_READ | sys::PROT_WRITE | sys::PROT_EXEC,
                sys::MAP_PRIVATE | sys::MAP_ANON,
                -1,
                0,
            )
        } as usize;
        if memory == usize::MAX {
            exit_now(1);
        }
        *stubs = (memory, memory + chunk);
    }
    let stub = stubs.0;
    stubs.0 += SIZE;
    let handler = missing_called as *const () as u64;
    let mut code = Vec::with_capacity(SIZE);
    // movabs rcx, info; mov rdx, [rsp]; movabs rax, handler; jmp rax
    code.extend([0x48, 0xb9]);
    code.extend(info.to_le_bytes());
    code.extend([0x48, 0x8b, 0x14, 0x24]);
    code.extend([0x48, 0xb8]);
    code.extend(handler.to_le_bytes());
    code.extend([0xff, 0xe0]);
    code.resize(SIZE, 0xcc);
    // SAFETY: the stub is inside the chunk, and nothing has run it yet.
    unsafe { ptr::copy_nonoverlapping(code.as_ptr(), stub as *mut u8, SIZE) };
    stub
}

unsafe extern "win64" fn missing_called(info: *const Missing, caller: usize) -> ! {
    if EXITING.load(Relaxed) {
        exit_now(EXIT_CODE.load(Relaxed));
    }
    // SAFETY: the stub passes its own Missing, which is never freed.
    let info = unsafe { &*info };
    eprintln!(
        "justOnMac: missing {}!{} (called from {})",
        info.dll,
        info.name,
        describe_address(caller)
    );
    exit_now(MISSING_EXIT_CODE)
}

// ---------------------------------------------------------------------------
// Unwinding
// ---------------------------------------------------------------------------

/// Sets an integer register from memory, and records where it came from.
///
/// # Safety
/// `from` must be readable, and `pointers` null or a
/// KNONVOLATILE_CONTEXT_POINTERS.
unsafe fn set_register(context: &mut Context, pointers: usize, register: usize, from: usize) {
    // SAFETY: the caller checks both.
    unsafe {
        context.regs[register] = read::<u64>(from);
        if pointers != 0 {
            write(pointers + 128 + register * 8, from);
        }
    }
}

/// # Safety
/// As for `set_register`.
unsafe fn set_xmm(context: &mut Context, pointers: usize, register: usize, from: usize) {
    // SAFETY: the caller checks both.
    unsafe {
        *context.xmm_at(register) = read::<[u8; 16]>(from);
        if pointers != 0 {
            write(pointers + register * 8, from);
        }
    }
}

/// Whether the code at `pc` is a function's epilog: an optional `add` or
/// `lea` to rsp, `pop`s, then `ret` or a jump. Unwinding there follows the
/// code instead of the unwind codes.
///
/// # Safety
/// The code at `pc` must be readable.
unsafe fn is_in_epilog(pc: usize, base: usize, function: &RuntimeFunction) -> bool {
    // SAFETY: the caller checks `pc`, and epilogs are inside the function.
    unsafe {
        let byte = |at: usize| read::<u8>(at);
        let mut at = pc;
        if byte(at) & 0xf8 == 0x48 {
            match byte(at + 1) {
                0x81 if byte(at) == 0x48 && byte(at + 2) == 0xc4 => at += 7,
                0x83 if byte(at) == 0x48 && byte(at + 2) == 0xc4 => at += 4,
                0x8d => {
                    let modrm = byte(at + 2);
                    if byte(at) & 0x06 != 0 || (modrm >> 3) & 7 != 4 || modrm & 7 == 4 {
                        return false;
                    }
                    match modrm >> 6 {
                        1 => at += 4,
                        2 => at += 7,
                        _ => return false,
                    }
                }
                _ => {}
            }
        }
        let inside = |address: usize| {
            let rva = address.wrapping_sub(base);
            rva >= function.begin as usize && rva < function.end as usize
        };
        for _ in 0..32 {
            if byte(at) & 0xf0 == 0x40 {
                at += 1;
            }
            match byte(at) {
                0x58..=0x5f => at += 1,
                0xc2 | 0xc3 => return true,
                0xe9 => {
                    at = (at as isize + 5 + read::<i32>(at + 1) as isize) as usize;
                    if !inside(at) {
                        return false;
                    }
                }
                0xeb => {
                    at = (at as isize + 2 + read::<i8>(at + 1) as isize) as usize;
                    if !inside(at) {
                        return false;
                    }
                }
                0xf3 => return byte(at + 1) == 0xc3,
                _ => return false,
            }
        }
        false
    }
}

/// Runs an epilog's effect on the registers.
///
/// # Safety
/// As for `is_in_epilog`, and the stack must be readable.
unsafe fn follow_epilog(pc: usize, context: &mut Context, pointers: usize) {
    // SAFETY: the caller checks the code and the stack.
    unsafe {
        let mut at = pc;
        for _ in 0..64 {
            let mut rex = 0;
            if read::<u8>(at) & 0xf0 == 0x40 {
                rex = read::<u8>(at) & 0x0f;
                at += 1;
            }
            match read::<u8>(at) {
                opcode @ 0x58..=0x5f => {
                    let register = (opcode - 0x58) as usize + (rex as usize & 1) * 8;
                    set_register(context, pointers, register, context.rsp());
                    context.regs[RSP] += 8;
                    at += 1;
                }
                0x81 => {
                    context.regs[RSP] =
                        (context.regs[RSP] as i64 + read::<i32>(at + 2) as i64) as u64;
                    at += 6;
                }
                0x83 => {
                    context.regs[RSP] =
                        (context.regs[RSP] as i64 + read::<i8>(at + 2) as i64) as u64;
                    at += 3;
                }
                0x8d => {
                    let modrm = read::<u8>(at + 1);
                    let register = (modrm & 7) as usize + (rex as usize & 1) * 8;
                    let value = context.regs[register] as i64;
                    if modrm >> 6 == 1 {
                        context.regs[RSP] = (value + read::<i8>(at + 2) as i64) as u64;
                        at += 3;
                    } else {
                        context.regs[RSP] = (value + read::<i32>(at + 2) as i64) as u64;
                        at += 6;
                    }
                }
                0xc2 => {
                    context.rip = read::<u64>(context.rsp());
                    context.regs[RSP] += 8 + read::<u16>(at + 1) as u64;
                    return;
                }
                0xc3 | 0xf3 => {
                    context.rip = read::<u64>(context.rsp());
                    context.regs[RSP] += 8;
                    return;
                }
                0xe9 => at = (at as isize + 5 + read::<i32>(at + 1) as isize) as usize,
                0xeb => at = (at as isize + 2 + read::<i8>(at + 1) as isize) as usize,
                _ => return,
            }
        }
    }
}

/// How many 2-byte slots an unwind code uses.
fn unwind_code_size(op: u8, info: u8) -> usize {
    match op {
        1 => 2 + usize::from(info != 0),
        4 | 6 | 8 => 2,
        5 | 9 => 3,
        _ => 1,
    }
}

/// RtlVirtualUnwind: changes `context` from the function at `pc` to its
/// caller. Returns the function's handler of the kind asked for, if any.
///
/// # Safety
/// The function entry and its unwind data must be valid, and the stack
/// readable.
#[allow(clippy::too_many_arguments)]
unsafe fn virtual_unwind(
    kind: u32,
    base: usize,
    pc: usize,
    function: *const RuntimeFunction,
    context: &mut Context,
    handler_data: &mut usize,
    frame: &mut usize,
    pointers: usize,
) -> usize {
    // SAFETY: the caller checks the unwind data and the stack.
    unsafe {
        let mut function = ptr::read_unaligned(function);
        let mut machine_frame = false;
        let mut first = true;
        let mut in_prolog = false;
        let mut info;
        loop {
            info = base + function.unwind as usize;
            let version = read::<u8>(info) & 7;
            let flags = read::<u8>(info) >> 3;
            let prolog = read::<u8>(info + 1) as usize;
            let count = read::<u8>(info + 2) as usize;
            let frame_register = (read::<u8>(info + 3) & 0xf) as usize;
            let frame_offset = (read::<u8>(info + 3) >> 4) as usize * 16;
            let codes = info + 4;
            if version != 1 && version != 2 {
                crate::log!(
                    "unknown unwind version {version} at {}",
                    describe_address(pc)
                );
                break;
            }
            let offset = pc.wrapping_sub(base + function.begin as usize);
            let prolog_offset = if offset < prolog { offset } else { usize::MAX };
            if first {
                in_prolog = prolog_offset != usize::MAX;
                if !in_prolog && count != 0 && is_in_epilog(pc, base, &function) {
                    *frame = context.rsp();
                    follow_epilog(pc, context, pointers);
                    return 0;
                }
            }
            // The frame register only counts once the prolog has set it.
            let mut frame_set = frame_register != 0;
            if frame_set && prolog_offset != usize::MAX {
                let mut index = 0;
                while index < count {
                    let code_offset = read::<u8>(codes + index * 2) as usize;
                    let op = read::<u8>(codes + index * 2 + 1) & 0xf;
                    let op_info = read::<u8>(codes + index * 2 + 1) >> 4;
                    if op == 3 && code_offset > prolog_offset {
                        frame_set = false;
                    }
                    index += unwind_code_size(op, op_info);
                }
            }
            if first {
                *frame = if frame_set {
                    context.regs[frame_register] as usize - frame_offset
                } else {
                    context.rsp()
                };
            }
            let establisher = *frame;
            let mut index = 0;
            while index < count {
                let code_offset = read::<u8>(codes + index * 2) as usize;
                let op = read::<u8>(codes + index * 2 + 1) & 0xf;
                let op_info = read::<u8>(codes + index * 2 + 1) >> 4;
                let size = unwind_code_size(op, op_info);
                let slot16 = || read::<u16>(codes + (index + 1) * 2) as usize;
                let slot32 = || read::<u32>(codes + (index + 1) * 2) as usize;
                if prolog_offset != usize::MAX && code_offset > prolog_offset {
                    index += size;
                    continue;
                }
                let register = op_info as usize;
                match op {
                    0 => {
                        set_register(context, pointers, register, context.rsp());
                        context.regs[RSP] += 8;
                    }
                    1 => {
                        context.regs[RSP] += if op_info == 0 {
                            slot16() as u64 * 8
                        } else {
                            slot32() as u64
                        };
                    }
                    2 => context.regs[RSP] += op_info as u64 * 8 + 8,
                    3 => {
                        context.regs[RSP] =
                            (context.regs[frame_register] as usize - frame_offset) as u64
                    }
                    4 => set_register(context, pointers, register, establisher + slot16() * 8),
                    5 => set_register(context, pointers, register, establisher + slot32()),
                    8 => set_xmm(context, pointers, register, establisher + slot16() * 16),
                    9 => set_xmm(context, pointers, register, establisher + slot32()),
                    10 => {
                        if op_info != 0 {
                            context.regs[RSP] += 8;
                        }
                        context.rip = read::<u64>(context.rsp());
                        context.regs[RSP] = read::<u64>(context.rsp() + 24);
                        machine_frame = true;
                    }
                    6 => {}
                    _ => crate::log!("unknown unwind code {op} at {}", describe_address(pc)),
                }
                index += size;
            }
            if flags & UNW_FLAG_CHAININFO == 0 {
                break;
            }
            function = read::<RuntimeFunction>(codes + count.next_multiple_of(2) * 2);
            first = false;
        }
        if !machine_frame {
            context.rip = read::<u64>(context.rsp());
            context.regs[RSP] += 8;
        }
        let flags = (read::<u8>(info) >> 3) as u32;
        if flags & kind == 0 || in_prolog {
            return 0;
        }
        let count = read::<u8>(info + 2) as usize;
        let data = info + 4 + count.next_multiple_of(2) * 2;
        *handler_data = data + 4;
        base + read::<u32>(data) as usize
    }
}

/// Unwinds one frame: from the function `context` is in, to its caller.
/// Fills in the dispatcher context. Returns false at the end of Windows
/// code, such as our own Rust code that called it.
///
/// # Safety
/// `context` must describe a real frame on this thread's stack.
unsafe fn unwind_frame(kind: u32, context: &mut Context, dispatch: &mut DispatcherContext) -> bool {
    let pc = context.rip as usize;
    let mut base = 0;
    // SAFETY: the tables are valid, and the caller checks the frame.
    unsafe {
        let function = lookup_function(pc, &mut base);
        dispatch.control_pc = pc;
        dispatch.image_base = base;
        dispatch.function_entry = function;
        dispatch.language_handler = 0;
        dispatch.handler_data = 0;
        if function.is_null() {
            // A call through a null pointer looks like a leaf, too.
            if !in_windows_code(pc) && pc >= NULL_PAGES {
                return false;
            }
            // A leaf function, which doesn't change rsp.
            dispatch.establisher_frame = context.rsp();
            context.rip = read::<u64>(context.rsp());
            context.regs[RSP] += 8;
        } else {
            dispatch.language_handler = virtual_unwind(
                kind,
                base,
                pc,
                function,
                context,
                &mut dispatch.handler_data,
                &mut dispatch.establisher_frame,
                0,
            );
        }
        true
    }
}

/// This thread's stack: (lowest, highest).
fn stack_bounds() -> (usize, usize) {
    let teb = current_teb();
    if teb == 0 {
        return (0, usize::MAX);
    }
    // SAFETY: a TEB is mapped while its thread runs.
    unsafe { (read(teb + TEB_STACK_LIMIT), read(teb + TEB_STACK_BASE)) }
}

// ---------------------------------------------------------------------------
// Dispatching exceptions
// ---------------------------------------------------------------------------

static VECTORED: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
static CONTINUE_HANDLERS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
static FILTER: AtomicUsize = AtomicUsize::new(0);
static NEXT_HANDLER_ID: AtomicUsize = AtomicUsize::new(0x1000);

/// Calls vectored handlers until one returns EXCEPTION_CONTINUE_EXECUTION.
///
/// # Safety
/// The record and context must be the exception's.
unsafe fn call_vectored(
    list: &Mutex<Vec<(usize, usize)>>,
    record: *mut ExceptionRecord,
    context: *mut Context,
) -> bool {
    let handlers = lock(list).clone();
    let mut pointers = ExceptionPointers { record, context };
    for (_, handler) in handlers {
        // SAFETY: the game gave the handler, and the context is real.
        let result =
            unsafe { call_with_frame(handler, &raw mut pointers as usize, 0, 0, 0, context) };
        if result as i32 == FILTER_CONTINUE_EXECUTION {
            return true;
        }
    }
    false
}

/// Calls the handlers for an exception, like Windows' RtlDispatchException.
/// Returns true if one handled it, so the thread continues from `context`.
///
/// # Safety
/// The record and context must be the exception's, on this thread.
unsafe fn dispatch_exception(record: *mut ExceptionRecord, context: *mut Context) -> bool {
    // SAFETY: the caller checks both; handlers are the game's own.
    unsafe {
        if call_vectored(&VECTORED, record, context) {
            return true;
        }
        let (low, high) = stack_bounds();
        let mut frame_context = *context;
        loop {
            let mut caller = frame_context;
            let mut dispatch = DispatcherContext::new();
            if !unwind_frame(UNW_FLAG_EHANDLER, &mut caller, &mut dispatch) {
                return false;
            }
            let frame = dispatch.establisher_frame;
            if frame < low || frame > high || frame & 7 != 0 {
                (*record).flags |= EXCEPTION_STACK_INVALID;
                return false;
            }
            if dispatch.language_handler != 0 {
                dispatch.context_record = &raw mut frame_context;
                let result = call_with_frame(
                    dispatch.language_handler,
                    record as usize,
                    frame,
                    context as usize,
                    &raw mut dispatch as usize,
                    context,
                );
                (*record).flags &= !EXCEPTION_NESTED_CALL;
                match result {
                    DISPOSITION_CONTINUE_EXECUTION => {
                        if (*record).flags & EXCEPTION_NONCONTINUABLE != 0 {
                            let mut nested = ExceptionRecord::new(
                                STATUS_NONCONTINUABLE_EXCEPTION,
                                EXCEPTION_NONCONTINUABLE,
                                (*record).address,
                            );
                            nested.next = record as usize;
                            raise(&mut nested, context);
                        }
                        return true;
                    }
                    DISPOSITION_CONTINUE_SEARCH => {}
                    DISPOSITION_NESTED => (*record).flags |= EXCEPTION_NESTED_CALL,
                    _ => {
                        let mut nested = ExceptionRecord::new(
                            STATUS_INVALID_DISPOSITION,
                            EXCEPTION_NONCONTINUABLE,
                            (*record).address,
                        );
                        nested.next = record as usize;
                        raise(&mut nested, context);
                    }
                }
            }
            if stack_ends(&caller, low, high) {
                return false;
            }
            frame_context = caller;
        }
    }
}

/// Whether unwinding reached the end of the stack: past its top, or a return
/// to address 0. A call through a null pointer is at 0 too, but returns into
/// the game.
fn stack_ends(frame: &Context, low: usize, high: usize) -> bool {
    let rsp = frame.rsp();
    if rsp >= high {
        return true;
    }
    // SAFETY: rsp is checked to be in this thread's stack before it's read.
    frame.rip == 0
        && !((low..high - 8).contains(&rsp) && in_windows_code(unsafe { read::<usize>(rsp) }))
}

/// Handles an exception: the game's handlers, then the unhandled filter.
///
/// # Safety
/// The record and context must be the exception's, on this thread.
unsafe fn raise(record: *mut ExceptionRecord, context: *mut Context) -> ! {
    // SAFETY: the caller checks both.
    unsafe {
        if logging() {
            let address = (*record).address;
            let (low, high) = stack_bounds();
            let rsp = (*context).rsp();
            // Only from this thread's stack, so a bad rsp can't fault here.
            let caller = if address < NULL_PAGES && (low..high.saturating_sub(8)).contains(&rsp) {
                format!(", called from {}", describe_address(read::<usize>(rsp)))
            } else {
                String::new()
            };
            write_log(&format!(
                "exception {:#x} at {}{caller}",
                (*record).code,
                describe_address(address)
            ));
        }
        if dispatch_exception(record, context) {
            call_vectored(&CONTINUE_HANDLERS, record, context);
            restore(context);
        }
        unhandled(record, context)
    }
}

/// No handler took the exception: the filter from SetUnhandledExceptionFilter
/// gets a last chance, then the game stops, like on Windows.
///
/// # Safety
/// The record and context must be the exception's, on this thread.
unsafe fn unhandled(record: *mut ExceptionRecord, context: *mut Context) -> ! {
    // SAFETY: the caller checks both.
    unsafe {
        let filter = FILTER.load(Relaxed);
        if filter != 0 {
            let mut pointers = ExceptionPointers { record, context };
            let result = call_with_frame(filter, &raw mut pointers as usize, 0, 0, 0, context);
            match result as i32 {
                FILTER_CONTINUE_EXECUTION => restore(context),
                FILTER_EXECUTE_HANDLER => exit_now((*record).code as i32),
                _ => {}
            }
        }
        report_crash(&*record, &*context);
        exit_now((*record).code as i32)
    }
}

/// Explains a crash on stderr, so the game's log shows where it was.
fn report_crash(record: &ExceptionRecord, context: &Context) {
    let mut text = format!(
        "justOnMac: the game stopped with an unhandled exception {:#010x} ({}) at {}",
        record.code,
        exception_name(record),
        describe_address(record.address)
    );
    let names = [
        "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15",
    ];
    for (index, name) in names.iter().enumerate() {
        if index % 4 == 0 {
            text.push_str("\n ");
        }
        text.push_str(&format!(" {name:>3}={:016x}", context.regs[index]));
    }
    text.push_str("\n  stack:");
    let mut frame = *context;
    let (_, high) = stack_bounds();
    for _ in 0..24 {
        text.push_str(&format!("\n    {}", describe_address(frame.rip as usize)));
        let mut dispatch = DispatcherContext::new();
        // SAFETY: the context is a real frame on this thread.
        if !unsafe { unwind_frame(0, &mut frame, &mut dispatch) }
            || frame.rip == 0
            || frame.rsp() >= high
        {
            break;
        }
    }
    eprintln!("{text}");
}

fn exception_name(record: &ExceptionRecord) -> String {
    match record.code {
        STATUS_ACCESS_VIOLATION => {
            let action = match record.info[0] {
                0 => "reading",
                1 => "writing",
                _ => "running",
            };
            format!("access violation {action} {:#x}", record.info[1])
        }
        STATUS_INTEGER_DIVIDE_BY_ZERO => "divide by zero".into(),
        STATUS_ILLEGAL_INSTRUCTION => "illegal instruction".into(),
        STATUS_BREAKPOINT => "breakpoint".into(),
        STATUS_STACK_OVERFLOW => "stack overflow".into(),
        0xe06d_7363 => "C++ exception".into(),
        _ => "exception".into(),
    }
}

/// Continues a thread from a CONTEXT.
///
/// # Safety
/// The context must be a real place on this thread to continue from.
unsafe fn restore(context: *const Context) -> ! {
    // SAFETY: the caller checks the context.
    unsafe {
        let mut copy = *context;
        forget_handler_frames(copy.rsp());
        if copy.flags & CONTEXT_FLOATING_POINT == 0 {
            asm!(
                "stmxcsr [{0}]",
                "fnstcw [{1}]",
                in(reg) &raw mut copy.mx_csr,
                in(reg) copy.float.as_mut_ptr(),
            );
        }
        jom_restore_context(&copy)
    }
}

/// The registers and record for a crash, on the crashing thread's stack.
#[repr(C, align(64))]
struct HardwareFrame {
    context: Context,
    record: ExceptionRecord,
}

/// Where the signal handler sends a crashed thread.
unsafe extern "win64" fn hardware_exception(frame: *mut HardwareFrame) -> ! {
    // SAFETY: the signal handler made the frame on this thread's stack.
    unsafe { raise(&raw mut (*frame).record, &raw mut (*frame).context) }
}

// ---------------------------------------------------------------------------
// Signals
// ---------------------------------------------------------------------------

const SIGNALS: [c_int; 5] = [
    sys::SIGSEGV,
    sys::SIGBUS,
    sys::SIGILL,
    sys::SIGFPE,
    sys::SIGTRAP,
];
/// The handlers that were there before ours: (handler, flags).
static OLD_HANDLERS: [(AtomicUsize, AtomicUsize); 5] =
    [const { (AtomicUsize::new(0), AtomicUsize::new(0)) }; 5];

fn install_signal_handlers() {
    for (index, &signal) in SIGNALS.iter().enumerate() {
        let new = sys::SigAction {
            handler: on_signal as *const () as usize,
            mask: 0,
            flags: sys::SA_SIGINFO | sys::SA_ONSTACK,
        };
        let mut old = sys::SigAction {
            handler: 0,
            mask: 0,
            flags: 0,
        };
        // SAFETY: both structures are valid.
        if unsafe { sys::sigaction(signal, &new, &mut old) } == 0 {
            OLD_HANDLERS[index].0.store(old.handler, Relaxed);
            OLD_HANDLERS[index].1.store(old.flags as usize, Relaxed);
        }
    }
}

/// Offsets in macOS's x86-64 mcontext.
const MC_FAULT_ADDRESS: usize = 8;
const MC_REGISTERS: usize = 16;
const MC_FXSAVE: usize = 16 + 21 * 8 + 8;
/// macOS's register order: rax rbx rcx rdx rdi rsi rbp rsp r8-r15 rip rflags.
const MAC_TO_WINDOWS: [usize; 16] = [0, 3, 1, 2, 7, 6, 5, 4, 8, 9, 10, 11, 12, 13, 14, 15];

extern "C" fn on_signal(signal: c_int, info: *mut sys::SigInfo, ucontext: *mut c_void) {
    // SAFETY: macOS gives a valid ucontext, whose mcontext is at offset 48.
    unsafe {
        let mc = read::<usize>(ucontext as usize + 48);
        let registers = mc + MC_REGISTERS;
        let mac = |index: usize| read::<u64>(registers + index * 8);
        let rip = mac(16) as usize;
        let teb = current_teb();
        let rsp = mac(7) as usize;
        if teb == 0 || !(in_windows_code(rip) || called_null(signal, teb, rip, rsp)) {
            return pass_on(signal, info, ucontext, rip);
        }
        let stack_low = read::<usize>(teb + TEB_STACK_LIMIT);
        let frame_at = (rsp.wrapping_sub(128 + mem::size_of::<HardwareFrame>())) & !63;
        if frame_at < stack_low + (64 << 10) || frame_at > rsp {
            signal_safe_print(
                &[b"justOnMac: the game ran out of stack space at "],
                Some(rip),
            );
            sys::_exit(STATUS_STACK_OVERFLOW as i32);
        }
        let frame = frame_at as *mut HardwareFrame;
        ptr::write_bytes(frame, 0, 1);
        let context = &mut (*frame).context;
        for (from, &to) in MAC_TO_WINDOWS.iter().enumerate() {
            context.regs[to] = mac(from);
        }
        context.rip = rip as u64;
        context.eflags = mac(17) as u32;
        context.flags = CONTEXT_ALL;
        context.set_windows_segments();
        ptr::copy_nonoverlapping(
            (mc + MC_FXSAVE) as *const u8,
            context.float.as_mut_ptr(),
            512,
        );
        context.mx_csr = read::<u32>(mc + MC_FXSAVE + 24);

        let record = &mut (*frame).record;
        *record = ExceptionRecord::new(0, 0, rip);
        match signal {
            sys::SIGSEGV | sys::SIGBUS => {
                let trap = read::<u16>(mc);
                let error = read::<u32>(mc + 4);
                record.code = STATUS_ACCESS_VIOLATION;
                record.count = 2;
                record.info[0] = if error & 0x10 != 0 {
                    8
                } else {
                    usize::from(error & 2 != 0)
                };
                record.info[1] = if trap == 13 {
                    usize::MAX
                } else {
                    read::<usize>(mc + MC_FAULT_ADDRESS)
                };
                if rip < NULL_PAGES {
                    // Windows says the game tried to run code at rip.
                    record.info[0] = 8;
                    record.info[1] = rip;
                }
            }
            sys::SIGILL => {
                record.code = if (*info).code == 3 || (*info).code == 6 {
                    STATUS_PRIVILEGED_INSTRUCTION
                } else {
                    STATUS_ILLEGAL_INSTRUCTION
                };
            }
            sys::SIGFPE => {
                record.code = match (*info).code {
                    1 => STATUS_FLOAT_DIVIDE_BY_ZERO,
                    2 => STATUS_FLOAT_OVERFLOW,
                    3 => STATUS_FLOAT_UNDERFLOW,
                    4 => STATUS_FLOAT_INEXACT_RESULT,
                    5 | 6 => STATUS_FLOAT_INVALID_OPERATION,
                    8 => STATUS_INTEGER_OVERFLOW,
                    _ => STATUS_INTEGER_DIVIDE_BY_ZERO,
                };
            }
            _ => {
                // After int3, rip is past it. Windows points at it.
                if read::<u8>(rip - 1) == 0xcc {
                    record.code = STATUS_BREAKPOINT;
                    record.count = 1;
                    record.address = rip - 1;
                    context.rip = (rip - 1) as u64;
                } else {
                    record.code = STATUS_SINGLE_STEP;
                }
            }
        }

        // Return from the signal into the dispatcher, on the thread's own
        // stack, with a fresh floating-point state.
        write::<u64>(frame_at - 8, 0);
        write::<u64>(registers + 7 * 8, (frame_at - 8) as u64);
        write::<u64>(registers + 16 * 8, hardware_exception as *const () as u64);
        write::<u64>(registers + 2 * 8, frame_at as u64);
        write::<u64>(registers + 4 * 8, frame_at as u64);
        write::<u64>(registers + 17 * 8, mac(17) & !0x500);
        write::<u16>(mc + MC_FXSAVE, 0x27f);
        write::<u32>(mc + MC_FXSAVE + 24, 0x1f80);
    }
}

/// Addresses below this are never code: a jump there is a call through a
/// null pointer.
const NULL_PAGES: usize = 0x10000;

/// Whether the game called a null function pointer: rip is in the null pages
/// and the return address on top of the stack is in the game's code.
///
/// # Safety
/// `teb` must be this thread's TEB.
unsafe fn called_null(signal: c_int, teb: usize, rip: usize, rsp: usize) -> bool {
    if signal != sys::SIGSEGV && signal != sys::SIGBUS || rip >= NULL_PAGES {
        return false;
    }
    // SAFETY: the TEB holds the stack's bounds, and rsp is checked against
    // them before it's read.
    unsafe {
        let low = read::<usize>(teb + TEB_STACK_LIMIT);
        let high = read::<usize>(teb + TEB_STACK_BASE);
        if !(low..high.saturating_sub(8)).contains(&rsp) {
            return false;
        }
        // A thread's start function that jumps to null returns to ours.
        let caller = read::<usize>(rsp);
        in_windows_code(caller) || start_returns_to(caller)
    }
}

/// A crash outside the game's code is ours: let the handler that was there
/// before deal with it, or crash.
///
/// # Safety
/// The arguments must be the signal handler's.
unsafe fn pass_on(signal: c_int, info: *mut sys::SigInfo, ucontext: *mut c_void, rip: usize) {
    let index = SIGNALS
        .iter()
        .position(|&known| known == signal)
        .unwrap_or(0);
    let handler = OLD_HANDLERS[index].0.load(Relaxed);
    let flags = OLD_HANDLERS[index].1.load(Relaxed) as c_int;
    let crashed = || {
        signal_safe_print(
            &[b"justOnMac: crashed outside the game's code at "],
            Some(rip),
        )
    };
    // SAFETY: the old handler expects these arguments.
    unsafe {
        if handler > 1 {
            if flags & sys::SA_SIGINFO != 0 {
                let handler: extern "C" fn(c_int, *mut sys::SigInfo, *mut c_void) =
                    mem::transmute(handler);
                handler(signal, info, ucontext);
            } else {
                let handler: extern "C" fn(c_int) = mem::transmute(handler);
                handler(signal);
            }
            // It may have dealt with it. If it put back the default, the
            // fault happens again and ends the process, usually without a
            // word.
            let mut now = sys::SigAction {
                handler: 0,
                mask: 0,
                flags: 0,
            };
            if sys::sigaction(signal, ptr::null(), &mut now) == 0 && now.handler == 0 {
                crashed();
            }
            return;
        }
        crashed();
        let default = sys::SigAction {
            handler: 0,
            mask: 0,
            flags: 0,
        };
        sys::sigaction(signal, &default, ptr::null_mut());
    }
}

unsafe extern "win64" {
    /// Calls a Windows thread's start function with its argument.
    fn jom_call_start(function: usize, argument: usize) -> u32;
}

unsafe extern "C" {
    /// Where `jom_call_start`'s call returns.
    static jom_call_start_return: u8;
    /// Where `jom_call_entry`'s call returns.
    static jom_call_entry_return: u8;
}

global_asm!(
    ".text",
    ".p2align 4",
    ".globl _jom_call_start",
    ".private_extern _jom_call_start",
    "_jom_call_start:",
    // Room for the four register arguments, and rsp a multiple of 16.
    "sub rsp, 0x28",
    "mov rax, rcx",
    "mov rcx, rdx",
    "call rax",
    // Part of the function, not one of its own that the linker could
    // move away.
    ".alt_entry _jom_call_start_return",
    ".globl _jom_call_start_return",
    ".private_extern _jom_call_start_return",
    "_jom_call_start_return:",
    "add rsp, 0x28",
    "ret",
);

/// Runs a Windows thread's start function. A crash where it jumps to null
/// is then the game's, as its return address is known.
///
/// # Safety
/// `function` must be a Windows thread start function.
pub unsafe fn call_thread_start(function: usize, argument: usize) -> u32 {
    // SAFETY: as the caller says.
    unsafe { jom_call_start(function, argument) }
}

/// Whether `address` is where our calls of a thread's or the program's
/// start function return to.
fn start_returns_to(address: usize) -> bool {
    address == &raw const jom_call_start_return as usize
        || address == &raw const jom_call_entry_return as usize
}

// ---------------------------------------------------------------------------
// Windows functions: exceptions
// ---------------------------------------------------------------------------

unsafe extern "win64" fn raise_exception_body(
    code: u32,
    flags: u32,
    count: u32,
    arguments: *const usize,
    context: *mut Context,
) -> ! {
    // SAFETY: the caller's context comes from the assembly, and the
    // arguments are the game's.
    unsafe {
        let mut record = ExceptionRecord::new(
            code,
            flags & EXCEPTION_NONCONTINUABLE,
            (*context).rip as usize,
        );
        if !arguments.is_null() {
            record.count = count.min(15);
            for index in 0..record.count as usize {
                record.info[index] = *arguments.add(index);
            }
        }
        raise(&mut record, context)
    }
}

unsafe extern "win64" fn rtl_raise_exception_body(
    record: *mut ExceptionRecord,
    _: usize,
    _: usize,
    _: usize,
    context: *mut Context,
) -> ! {
    // SAFETY: the record is the game's.
    unsafe {
        (*record).address = (*context).rip as usize;
        raise(record, context)
    }
}

unsafe extern "win64" fn rtl_unwind_body(
    frame: usize,
    target: usize,
    record: *mut ExceptionRecord,
    value: usize,
    context: *mut Context,
) -> ! {
    // SAFETY: the context is the caller's, from the assembly.
    unsafe { unwind(frame, target, record, value, &*context, 0) }
}

unsafe extern "win64" fn rtl_unwind_ex_body(
    frame: usize,
    target: usize,
    record: *mut ExceptionRecord,
    value: usize,
    context: *mut Context,
) -> ! {
    // SAFETY: the fifth and sixth arguments are on the caller's stack, and
    // the context is the caller's, from the assembly.
    unsafe {
        let history = read::<usize>((*context).rsp() + 0x28);
        unwind(frame, target, record, value, &*context, history)
    }
}

/// RtlUnwindEx: runs every handler between here and `target_frame` with
/// EXCEPTION_UNWINDING, then continues at `target_ip` in that frame, with
/// rax set to `value`.
///
/// # Safety
/// The frame must be a frame on this thread's stack, above this one.
unsafe fn unwind(
    target_frame: usize,
    target_ip: usize,
    record_in: *mut ExceptionRecord,
    value: usize,
    start: &Context,
    history: usize,
) -> ! {
    // SAFETY: the caller checks the target; handlers are the game's own.
    unsafe {
        let mut own_record = ExceptionRecord::new(STATUS_UNWIND, 0, start.rip as usize);
        let record = if record_in.is_null() {
            &raw mut own_record
        } else {
            record_in
        };
        (*record).flags |= EXCEPTION_UNWINDING;
        if target_frame == 0 {
            (*record).flags |= EXCEPTION_EXIT_UNWIND;
        }
        let (low, high) = stack_bounds();
        let mut context = *start;
        let mut base = 0;
        if lookup_function(start.rip as usize, &mut base).is_null()
            && !in_windows_code(start.rip as usize)
            && let Some(frame) = innermost_handler_frame(start.rsp())
        {
            // Our Rust code called this, from a handler: Windows code can't
            // unwind through Rust, so start from the handler's frame.
            context = *frame;
        }
        loop {
            let mut caller = context;
            let mut dispatch = DispatcherContext::new();
            if !unwind_frame(UNW_FLAG_UHANDLER, &mut caller, &mut dispatch) {
                if target_frame == 0 {
                    break;
                }
                unwind_failed(&*record, &context, "it reached code that isn't the game's");
            }
            let frame = dispatch.establisher_frame;
            if frame < low || frame > high || frame & 7 != 0 {
                unwind_failed(&*record, &context, "a frame is outside the stack");
            }
            loop {
                if dispatch.language_handler == 0 {
                    break;
                }
                let frame = dispatch.establisher_frame;
                if target_frame != 0 && frame > target_frame {
                    unwind_failed(&*record, &context, "it went past its target");
                }
                if frame == target_frame {
                    (*record).flags |= EXCEPTION_TARGET_UNWIND;
                }
                dispatch.target_ip = target_ip;
                dispatch.history_table = history;
                dispatch.context_record = &raw mut context;
                let result = call_with_frame(
                    dispatch.language_handler,
                    record as usize,
                    frame,
                    &raw mut context as usize,
                    &raw mut dispatch as usize,
                    &caller,
                );
                if result == DISPOSITION_COLLIDED {
                    // The handler gave the dispatcher context of an unwind
                    // that this one ran into: carry on from where it was.
                    context = *dispatch.context_record;
                    caller = context;
                    let mut data = 0;
                    let mut collided_frame = 0;
                    virtual_unwind(
                        0,
                        dispatch.image_base,
                        dispatch.control_pc,
                        dispatch.function_entry,
                        &mut caller,
                        &mut data,
                        &mut collided_frame,
                        0,
                    );
                    (*record).flags |= EXCEPTION_COLLIDED_UNWIND;
                    continue;
                }
                (*record).flags &= !(EXCEPTION_COLLIDED_UNWIND | EXCEPTION_TARGET_UNWIND);
                break;
            }
            if dispatch.establisher_frame == target_frame {
                break;
            }
            if stack_ends(&caller, low, high) {
                if target_frame == 0 {
                    break;
                }
                unwind_failed(&*record, &context, "it reached the end of the stack");
            }
            context = caller;
        }
        if target_frame == 0 {
            // An exit unwind: the thread ends.
            exit_thread(value as u32);
        }
        context.regs[RAX] = value as u64;
        context.rip = target_ip as u64;
        rtl_restore_context(&mut context, record)
    }
}

fn unwind_failed(record: &ExceptionRecord, context: &Context, reason: &str) -> ! {
    eprintln!(
        "justOnMac: the game couldn't unwind its stack for exception {:#x}, because {reason}",
        record.code
    );
    report_crash(record, context);
    exit_now(1)
}

/// RtlRestoreContext. Unwinding for a C++ `catch` passes a record that
/// says to call a function first, which runs the catch block.
unsafe extern "win64" fn rtl_restore_context(
    context: *mut Context,
    record: *mut ExceptionRecord,
) -> ! {
    // SAFETY: the game gives a real context and record.
    unsafe {
        let mut copy = *context;
        if !record.is_null() && (*record).count >= 1 {
            match (*record).code {
                STATUS_LONGJUMP => {
                    let buffer = (*record).info[0];
                    let at = |offset: usize| read::<u64>(buffer + offset);
                    copy.regs[3] = at(0x08);
                    copy.regs[RSP] = at(0x10);
                    copy.regs[RBP] = at(0x18);
                    copy.regs[6] = at(0x20);
                    copy.regs[7] = at(0x28);
                    for (index, register) in (12..16).enumerate() {
                        copy.regs[register] = at(0x30 + index * 8);
                    }
                    copy.rip = at(0x50);
                    copy.mx_csr = read::<u32>(buffer + 0x58);
                    write::<u16>(copy.float.as_mut_ptr() as usize, read::<u16>(buffer + 0x5c));
                    for register in 6..16 {
                        *copy.xmm_at(register) =
                            read::<[u8; 16]>(buffer + 0x60 + (register - 6) * 16);
                    }
                }
                STATUS_UNWIND_CONSOLIDATE => {
                    let callback = (*record).info[0];
                    let target = call_with_frame(callback, record as usize, 0, 0, 0, &copy);
                    copy.rip = target as u64;
                }
                _ => {}
            }
        }
        restore(&copy)
    }
}

unsafe extern "win64" fn rtl_lookup_function_entry(
    pc: usize,
    base: *mut usize,
    _history: usize,
) -> *const RuntimeFunction {
    let mut found_base = 0;
    // SAFETY: the tables are valid.
    let function = unsafe { lookup_function(pc, &mut found_base) };
    if !base.is_null() {
        // SAFETY: the game gives a place for the base.
        unsafe { *base = if function.is_null() { 0 } else { found_base } };
    }
    function
}

#[allow(clippy::too_many_arguments)]
unsafe extern "win64" fn rtl_virtual_unwind(
    kind: u32,
    base: usize,
    pc: usize,
    function: *const RuntimeFunction,
    context: *mut Context,
    handler_data: *mut usize,
    frame: *mut usize,
    pointers: usize,
) -> usize {
    let mut data = 0;
    let mut establisher = 0;
    // SAFETY: the game gives a function entry and context for this thread.
    unsafe {
        let handler = virtual_unwind(
            kind,
            base,
            pc,
            function,
            &mut *context,
            &mut data,
            &mut establisher,
            pointers,
        );
        if !handler_data.is_null() {
            *handler_data = data;
        }
        if !frame.is_null() {
            *frame = establisher;
        }
        handler
    }
}

unsafe extern "win64" fn rtl_pc_to_file_header(pc: usize, base: *mut usize) -> usize {
    let found = module_at(pc).map_or(0, |module| module.base);
    // SAFETY: the game gives a place for the base.
    unsafe { *base = found };
    found
}

unsafe extern "win64" fn capture_stack_back_trace_body(
    skip: u32,
    count: u32,
    trace: *mut usize,
    hash: *mut u32,
    context: *mut Context,
) -> u16 {
    // SAFETY: the context is the caller's, and the game gives room for
    // `count` addresses.
    unsafe {
        let mut frame = *context;
        let (_, high) = stack_bounds();
        let mut found = 0usize;
        let mut sum = 0u32;
        for index in 0..(skip as usize + count as usize).min(1024) {
            if index >= skip as usize {
                *trace.add(found) = frame.rip as usize;
                sum = sum.wrapping_add(frame.rip as u32);
                found += 1;
            }
            let mut dispatch = DispatcherContext::new();
            if !unwind_frame(0, &mut frame, &mut dispatch) || frame.rip == 0 || frame.rsp() >= high
            {
                break;
            }
        }
        if !hash.is_null() {
            *hash = sum;
        }
        found as u16
    }
}

unsafe extern "win64" fn rtl_add_function_table(
    table: *const RuntimeFunction,
    count: u32,
    base: usize,
) -> u8 {
    if table.is_null() {
        return 0;
    }
    let (mut start, mut end) = (usize::MAX, 0);
    for index in 0..count as usize {
        // SAFETY: the game gives `count` entries.
        let function = unsafe { ptr::read_unaligned(table.add(index)) };
        start = start.min(base + function.begin as usize);
        end = end.max(base + function.end as usize);
    }
    DYNAMIC_TABLES
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .push(DynamicTable {
            id: table as usize,
            table: table as usize,
            count: count as usize,
            base,
            start,
            end,
            callback: 0,
            context: 0,
        });
    1
}

unsafe extern "win64" fn rtl_install_function_table_callback(
    id: usize,
    base: usize,
    length: u32,
    callback: usize,
    context: usize,
    _dll: usize,
) -> u8 {
    if id & 3 != 3 || callback == 0 {
        return 0;
    }
    DYNAMIC_TABLES
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .push(DynamicTable {
            id,
            table: 0,
            count: 0,
            base,
            start: base,
            end: base + length as usize,
            callback,
            context,
        });
    1
}

unsafe extern "win64" fn rtl_delete_function_table(id: usize) -> u8 {
    let mut tables = DYNAMIC_TABLES
        .write()
        .unwrap_or_else(|error| error.into_inner());
    let before = tables.len();
    tables.retain(|table| table.id != id);
    u8::from(tables.len() != before)
}

unsafe extern "win64" fn set_unhandled_exception_filter(filter: usize) -> usize {
    FILTER.swap(filter, SeqCst)
}

/// UnhandledExceptionFilter: what Windows does with an exception nobody
/// handled, which the game can also call itself.
unsafe extern "win64" fn unhandled_exception_filter(pointers: *mut ExceptionPointers) -> i32 {
    // SAFETY: the game gives the exception's pointers.
    unsafe {
        let filter = FILTER.load(Relaxed);
        if filter != 0 {
            let context = (*pointers).context;
            let result = call_with_frame(filter, pointers as usize, 0, 0, 0, context) as i32;
            if result != 0 {
                return result;
            }
        }
        report_crash(&*(*pointers).record, &*(*pointers).context);
        FILTER_EXECUTE_HANDLER
    }
}

fn add_handler(list: &Mutex<Vec<(usize, usize)>>, first: u32, handler: usize) -> usize {
    let id = NEXT_HANDLER_ID.fetch_add(16, Relaxed);
    let mut handlers = lock(list);
    if first != 0 {
        handlers.insert(0, (id, handler));
    } else {
        handlers.push((id, handler));
    }
    id
}

fn remove_handler(list: &Mutex<Vec<(usize, usize)>>, id: usize) -> u32 {
    let mut handlers = lock(list);
    let before = handlers.len();
    handlers.retain(|&(other, _)| other != id);
    u32::from(handlers.len() != before)
}

unsafe extern "win64" fn add_vectored_handler(first: u32, handler: usize) -> usize {
    add_handler(&VECTORED, first, handler)
}

unsafe extern "win64" fn remove_vectored_handler(id: usize) -> u32 {
    remove_handler(&VECTORED, id)
}

unsafe extern "win64" fn add_continue_handler(first: u32, handler: usize) -> usize {
    add_handler(&CONTINUE_HANDLERS, first, handler)
}

unsafe extern "win64" fn remove_continue_handler(id: usize) -> u32 {
    remove_handler(&CONTINUE_HANDLERS, id)
}
