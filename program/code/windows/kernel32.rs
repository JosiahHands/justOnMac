//! kernel32, ntdll and advapi32: files, memory, threads, synchronisation,
//! time, the environment and the registry, done with macOS. See mod.rs for
//! the shared contract. The loader provides the parts that loader.rs lists,
//! and the module and thread functions here wrap it.
//!
//! # Drives
//!
//! Windows paths become Mac paths like this:
//!
//! - `C:\` is [`Drives::c`], which holds `C:\windows` and the player's folder,
//!   [`USER_FOLDER`].
//! - `S:\` is [`Drives::s`], the Steam library with the game.
//! - `Z:\` is the Mac's whole disk, so every Mac path has a Windows path, as
//!   in Wine.
//!
//! Other drives don't exist. Paths ignore case, like on Windows, even on a Mac
//! disk that doesn't.
//!
//! # The registry
//!
//! The registry is kept in memory and saved to `C:\windows\registry.reg` each
//! time the game changes it. That file is like a Windows .reg file, so it can
//! be read and changed by hand while the game is closed.
//!
//! # Not done
//!
//! Some functions do less than on Windows, because Just Cause 3 doesn't need
//! more, and log what they skip:
//!
//! - `CreateProcessW` fails, because Windows programs can't be started.
//! - Named kernel objects are shared inside this process only, except named
//!   file mappings, which other processes can open too.
//! - `ReadDirectoryChangesW` never reports changes.
//! - Waitable timers don't call their completion routines.

#![allow(non_snake_case, clippy::too_many_arguments)]

use std::any::Any;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{CString, c_char, c_int, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Once, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{Drives, Export, loader, set_last_error};
use handles::{Object, Signal, Waitable};

// ---- The functions this file provides ----

/// Makes the export table from function names, which are the Windows names.
macro_rules! table {
    ($($dll:literal => [$($name:ident),* $(,)?]),* $(,)?) => {
        vec![$($(Export { dll: $dll, name: stringify!($name), address: $name as *const () as usize },)*)*]
    };
}

pub fn exports() -> Vec<Export> {
    started();
    let mut exports = table! {
        "kernel32.dll" => [
            // Handles and waiting
            CloseHandle, DuplicateHandle, SetHandleInformation, GetHandleInformation,
            SetHandleCount, WaitForSingleObject, WaitForSingleObjectEx, WaitForMultipleObjects,
            WaitForMultipleObjectsEx, SignalObjectAndWait,
            // Kernel objects
            CreateEventA, CreateEventW, CreateEventExA, CreateEventExW, OpenEventA, OpenEventW,
            SetEvent, ResetEvent, PulseEvent, CreateMutexA, CreateMutexW, CreateMutexExW,
            OpenMutexW, ReleaseMutex, CreateSemaphoreA, CreateSemaphoreW, CreateSemaphoreExA,
            CreateSemaphoreExW, OpenSemaphoreW, ReleaseSemaphore, CreateWaitableTimerA,
            CreateWaitableTimerW, CreateWaitableTimerExW, SetWaitableTimer, CancelWaitableTimer,
            // Locks in the game's memory
            InitializeCriticalSection, InitializeCriticalSectionAndSpinCount,
            InitializeCriticalSectionEx, DeleteCriticalSection, EnterCriticalSection,
            LeaveCriticalSection, TryEnterCriticalSection, SetCriticalSectionSpinCount,
            InitializeConditionVariable, SleepConditionVariableCS, SleepConditionVariableSRW,
            WakeConditionVariable, WakeAllConditionVariable, InitializeSRWLock,
            AcquireSRWLockExclusive, AcquireSRWLockShared, ReleaseSRWLockExclusive,
            ReleaseSRWLockShared, TryAcquireSRWLockExclusive, TryAcquireSRWLockShared,
            InitOnceExecuteOnce, InitializeSListHead, InterlockedPushEntrySList,
            InterlockedPopEntrySList, InterlockedFlushSList, QueryDepthSList,
            EncodePointer, DecodePointer,
            // Threads
            CreateThread, GetCurrentThread, GetCurrentThreadId, GetThreadId, OpenThread,
            GetExitCodeThread, SuspendThread, ResumeThread, GetThreadContext, SetThreadContext,
            GetThreadPriority, SetThreadPriority, SetThreadAffinityMask, SetThreadIdealProcessor,
            SetThreadStackGuarantee, GetCurrentProcessorNumber, Sleep, SleepEx, SwitchToThread,
            // Processes
            GetCurrentProcess, GetCurrentProcessId, OpenProcess, GetExitCodeProcess,
            TerminateProcess, CreateProcessA, CreateProcessW, GetProcessTimes,
            GetProcessAffinityMask, SetProcessAffinityMask, ReadProcessMemory,
            FlushInstructionCache, SetThreadExecutionState, CreateToolhelp32Snapshot,
            Process32First, Process32Next, Process32FirstW, Process32NextW, Thread32First,
            Thread32Next, GetStartupInfoA, GetStartupInfoW, GetCommandLineA, GetCommandLineW,
            IsDebuggerPresent, DebugBreak, OutputDebugStringA,
            OutputDebugStringW, SetErrorMode, GetErrorMode,
            // Files
            CreateFileA, CreateFileW, ReadFile, WriteFile, GetOverlappedResult, SetFilePointer,
            SetFilePointerEx, GetFileSize, GetFileSizeEx, SetEndOfFile, FlushFileBuffers,
            GetFileType, GetFileInformationByHandle, GetFileTime, SetFileTime,
            GetFileAttributesA, GetFileAttributesW, GetFileAttributesExA, GetFileAttributesExW,
            SetFileAttributesA, SetFileAttributesW, DeleteFileA, DeleteFileW, CopyFileA,
            CopyFileW, MoveFileA, MoveFileW, MoveFileExA, MoveFileExW, CreateDirectoryA,
            CreateDirectoryW, RemoveDirectoryA, RemoveDirectoryW, FindFirstFileA,
            FindFirstFileW, FindFirstFileExA, FindFirstFileExW, FindNextFileA, FindNextFileW,
            FindClose, GetFullPathNameA, GetFullPathNameW, GetCurrentDirectoryA,
            GetCurrentDirectoryW, SetCurrentDirectoryA, SetCurrentDirectoryW, GetTempPathA,
            GetTempPathW, GetTempFileNameA, GetTempFileNameW, GetSystemDirectoryA,
            GetSystemDirectoryW, GetWindowsDirectoryA, GetWindowsDirectoryW, GetDriveTypeA,
            GetDriveTypeW, GetLogicalDrives, GetDiskFreeSpaceExA, GetDiskFreeSpaceExW,
            AreFileApisANSI, ReadDirectoryChangesW, GetPrivateProfileStringA,
            GetPrivateProfileStringW, WritePrivateProfileStringA, WritePrivateProfileStringW,
            CreateFileMappingA, CreateFileMappingW, OpenFileMappingA, OpenFileMappingW,
            MapViewOfFile, MapViewOfFileEx, UnmapViewOfFile, FlushViewOfFile,
            // Consoles
            GetStdHandle, SetStdHandle, GetConsoleCP, GetConsoleOutputCP, GetConsoleMode,
            SetConsoleMode, WriteConsoleA, WriteConsoleW, ReadConsoleW, AttachConsole,
            AllocConsole, FreeConsole, SetConsoleCtrlHandler,
            // Memory
            VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery, HeapCreate, HeapDestroy,
            HeapAlloc, HeapFree, HeapReAlloc, HeapSize, HeapValidate, HeapCompact,
            HeapSetInformation, GetProcessHeap, GlobalAlloc, GlobalFree, GlobalLock,
            GlobalUnlock, GlobalSize, GlobalReAlloc, GlobalHandle, LocalAlloc, LocalFree,
            LocalReAlloc, LocalSize, LocalLock, LocalUnlock, GlobalMemoryStatus,
            GlobalMemoryStatusEx, IsBadReadPtr, IsBadWritePtr,
            // Time
            GetSystemTime, GetLocalTime, GetSystemTimeAsFileTime, GetSystemTimePreciseAsFileTime,
            FileTimeToSystemTime, SystemTimeToFileTime, FileTimeToLocalFileTime,
            LocalFileTimeToFileTime, SystemTimeToTzSpecificLocalTime, GetTimeZoneInformation,
            GetTickCount, GetTickCount64, QueryPerformanceCounter, QueryPerformanceFrequency,
            // The system
            GetSystemInfo, GetNativeSystemInfo, GetLogicalProcessorInformation,
            IsProcessorFeaturePresent, GetVersion, GetVersionExA, GetVersionExW,
            VerSetConditionMask, VerifyVersionInfoA, VerifyVersionInfoW, GetComputerNameA,
            GetComputerNameW, IsWow64Process,
            // Text and languages
            GetACP, GetOEMCP, GetCPInfo, IsValidCodePage, MultiByteToWideChar,
            WideCharToMultiByte, GetStringTypeA, GetStringTypeW, GetStringTypeExW, LCMapStringA,
            LCMapStringW, LCMapStringEx, CompareStringA, CompareStringW, CompareStringEx,
            CompareStringOrdinal, lstrcmpA, lstrcmpW, lstrcmpiA, lstrcmpiW, lstrlenA, lstrlenW,
            lstrcpyA, lstrcpyW, lstrcpynA, lstrcpynW, lstrcatA, lstrcatW, GetLocaleInfoA,
            GetLocaleInfoW, GetLocaleInfoEx, GetUserDefaultLCID, GetSystemDefaultLCID,
            GetThreadLocale, GetUserDefaultLangID, GetSystemDefaultLangID,
            GetUserDefaultUILanguage, GetSystemDefaultUILanguage, GetUserDefaultLocaleName,
            IsValidLocale, IsValidLocaleName, GetUserGeoID, GetGeoInfoA, GetGeoInfoW,
            FormatMessageA, FormatMessageW, MulDiv,
            // The environment
            GetEnvironmentStrings, GetEnvironmentStringsA, GetEnvironmentStringsW,
            FreeEnvironmentStringsA, FreeEnvironmentStringsW, GetEnvironmentVariableA,
            GetEnvironmentVariableW, SetEnvironmentVariableA, SetEnvironmentVariableW,
            ExpandEnvironmentStringsA, ExpandEnvironmentStringsW,
            // Modules
            LoadLibraryA, LoadLibraryW, LoadLibraryExA, LoadLibraryExW, FreeLibrary,
            GetModuleHandleA, GetModuleHandleW, GetModuleHandleExA, GetModuleHandleExW,
            GetModuleFileNameA, GetModuleFileNameW, GetProcAddress,
            SetDllDirectoryW, SetDefaultDllDirectories, FindResourceA, FindResourceW,
            FindResourceExW, LoadResource, LockResource, SizeofResource, FreeResource,
        ],
        "advapi32.dll" => [
            RegOpenKeyExA, RegOpenKeyExW, RegOpenKeyA, RegOpenKeyW, RegCreateKeyExA,
            RegCreateKeyExW, RegCreateKeyA, RegCreateKeyW, RegCloseKey, RegQueryValueExA,
            RegQueryValueExW, RegSetValueExA, RegSetValueExW, RegGetValueA, RegGetValueW,
            RegDeleteKeyA, RegDeleteKeyW, RegDeleteValueA, RegDeleteValueW, RegEnumKeyExA,
            RegEnumKeyExW, RegEnumKeyA, RegEnumKeyW, RegEnumValueA, RegEnumValueW,
            RegQueryInfoKeyA, RegQueryInfoKeyW, RegFlushKey, GetUserNameA, GetUserNameW,
            CryptAcquireContextA, CryptAcquireContextW, CryptGenRandom, CryptReleaseContext,
            OpenProcessToken, OpenThreadToken, GetTokenInformation, LookupPrivilegeValueA,
            LookupPrivilegeValueW, AdjustTokenPrivileges, SystemFunction036,
        ],
        "ntdll.dll" => [RtlGetVersion, NtQuerySystemTime, NtClose],
    };
    // ntdll has the ones that kernel32 forwards to it, under other names.
    let same = [
        (
            "ntdll.dll",
            "RtlInitializeCriticalSection",
            InitializeCriticalSection as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlDeleteCriticalSection",
            DeleteCriticalSection as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlEnterCriticalSection",
            EnterCriticalSection as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlLeaveCriticalSection",
            LeaveCriticalSection as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlTryEnterCriticalSection",
            TryEnterCriticalSection as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlInitializeSListHead",
            InitializeSListHead as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlInterlockedPushEntrySList",
            InterlockedPushEntrySList as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlInterlockedPopEntrySList",
            InterlockedPopEntrySList as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlInterlockedFlushSList",
            InterlockedFlushSList as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlQueryDepthSList",
            QueryDepthSList as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlAllocateHeap",
            HeapAlloc as *const () as usize,
        ),
        ("ntdll.dll", "RtlFreeHeap", HeapFree as *const () as usize),
        (
            "ntdll.dll",
            "RtlReAllocateHeap",
            HeapReAlloc as *const () as usize,
        ),
        ("ntdll.dll", "RtlSizeHeap", HeapSize as *const () as usize),
        (
            "ntdll.dll",
            "RtlEncodePointer",
            EncodePointer as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlDecodePointer",
            DecodePointer as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlInitializeConditionVariable",
            InitializeConditionVariable as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlWakeConditionVariable",
            WakeConditionVariable as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlWakeAllConditionVariable",
            WakeAllConditionVariable as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlInitializeSRWLock",
            InitializeSRWLock as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlAcquireSRWLockExclusive",
            AcquireSRWLockExclusive as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlAcquireSRWLockShared",
            AcquireSRWLockShared as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlReleaseSRWLockExclusive",
            ReleaseSRWLockExclusive as *const () as usize,
        ),
        (
            "ntdll.dll",
            "RtlReleaseSRWLockShared",
            ReleaseSRWLockShared as *const () as usize,
        ),
    ];
    exports.extend(same.map(|(dll, name, address)| Export { dll, name, address }));
    exports
}

// ---- Shared pieces ----

type Bool = i32;
const TRUE: Bool = 1;
const FALSE: Bool = 0;
const INVALID_HANDLE_VALUE: usize = usize::MAX;
const INFINITE: u32 = u32::MAX;
const MAX_PATH: usize = 260;

const ERROR_SUCCESS: u32 = 0;
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_TOO_MANY_OPEN_FILES: u32 = 4;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_WRITE_PROTECT: u32 = 19;
const ERROR_NOT_SAME_DEVICE: u32 = 17;
const ERROR_BAD_LENGTH: u32 = 24;
const ERROR_GEN_FAILURE: u32 = 31;
const ERROR_HANDLE_EOF: u32 = 38;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_FILE_EXISTS: u32 = 80;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_BUFFER_OVERFLOW: u32 = 111;
const ERROR_DISK_FULL: u32 = 112;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_INVALID_NAME: u32 = 123;
const ERROR_MOD_NOT_FOUND: u32 = 126;
const ERROR_PROC_NOT_FOUND: u32 = 127;
const ERROR_NEGATIVE_SEEK: u32 = 131;
const ERROR_DIR_NOT_EMPTY: u32 = 145;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_ENVVAR_NOT_FOUND: u32 = 203;
const ERROR_FILENAME_EXCED_RANGE: u32 = 206;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_NO_MORE_ITEMS: u32 = 259;
const ERROR_DIRECTORY: u32 = 267;
const ERROR_NOT_OWNER: u32 = 288;
const ERROR_TOO_MANY_POSTS: u32 = 298;
const ERROR_PARTIAL_COPY: u32 = 299;
const ERROR_MR_MID_NOT_FOUND: u32 = 317;
const ERROR_INVALID_ADDRESS: u32 = 487;
const ERROR_NOACCESS: u32 = 998;
const ERROR_FILE_INVALID: u32 = 1006;
const ERROR_KEY_DELETED: u32 = 1018;
const ERROR_NO_UNICODE_TRANSLATION: u32 = 1113;
const ERROR_MAPPED_ALIGNMENT: u32 = 1132;
const ERROR_TIMEOUT: u32 = 1460;
const ERROR_RESOURCE_DATA_NOT_FOUND: u32 = 1812;
const ERROR_RESOURCE_TYPE_NOT_FOUND: u32 = 1813;
const ERROR_RESOURCE_NAME_NOT_FOUND: u32 = 1814;
const ERROR_OLD_WIN_VERSION: u32 = 1150;

/// Sets the last error and returns `value`, for failing in one line.
fn fail<T>(code: u32, value: T) -> T {
    set_last_error(code);
    value
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A number for the thread this runs on, which is never 0. Unlike the Windows
/// thread ID, every macOS thread has one, so locks work on any thread.
fn thread_key() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    thread_local!(static KEY: u32 = NEXT.fetch_add(1, Ordering::Relaxed));
    KEY.with(|key| *key)
}

/// Writes `value` to `pointer` if it isn't null.
unsafe fn set<T>(pointer: *mut T, value: T) {
    if !pointer.is_null() {
        unsafe { pointer.write_unaligned(value) }
    }
}

/// Reads a `T` at `offset` bytes into `base`.
unsafe fn read_at<T: Copy>(base: usize, offset: usize) -> T {
    unsafe { ((base + offset) as *const T).read_unaligned() }
}

/// Writes a `T` at `offset` bytes into `base`.
unsafe fn write_at<T>(base: usize, offset: usize, value: T) {
    unsafe { ((base + offset) as *mut T).write_unaligned(value) }
}

/// The parts of macOS's C library that std doesn't wrap.
mod mac {
    use std::ffi::{c_char, c_int, c_void};

    pub const PROT_NONE: c_int = 0;
    pub const PROT_READ: c_int = 1;
    pub const PROT_WRITE: c_int = 2;
    pub const PROT_EXEC: c_int = 4;
    pub const MAP_SHARED: c_int = 1;
    pub const MAP_PRIVATE: c_int = 2;
    pub const MAP_FIXED: c_int = 0x10;
    pub const MAP_ANON: c_int = 0x1000;
    pub const MAP_FAILED: *mut c_void = !0 as *mut c_void;
    pub const MADV_FREE: c_int = 5;
    pub const MS_SYNC: c_int = 0x10;
    pub const O_RDWR: c_int = 2;
    pub const O_CREAT: c_int = 0x200;
    pub const O_EXCL: c_int = 0x800;
    pub const EEXIST: i32 = 17;
    pub const EPERM: i32 = 1;
    pub const SIGKILL: c_int = 9;
    pub const PC_CASE_SENSITIVE: c_int = 11;
    pub const CLOCK_MONOTONIC_RAW: c_int = 4;
    pub const THREAD_STATE: c_int = 4;
    pub const THREAD_STATE_COUNT: u32 = 42;
    pub const FLOAT_STATE: c_int = 5;
    pub const FLOAT_STATE_COUNT: u32 = 131;
    pub const REGION_BASIC_INFO: c_int = 9;
    pub const REGION_BASIC_INFO_COUNT: u32 = 9;
    pub const HOST_VM_INFO64: c_int = 4;
    pub const HOST_VM_INFO64_COUNT: u32 = 38;

    #[repr(C)]
    #[derive(Default)]
    pub struct Tm {
        pub sec: c_int,
        pub min: c_int,
        pub hour: c_int,
        pub mday: c_int,
        pub mon: c_int,
        pub year: c_int,
        pub wday: c_int,
        pub yday: c_int,
        pub isdst: c_int,
        pub gmtoff: i64,
        pub zone: usize,
    }

    #[repr(C)]
    pub struct StatFs {
        pub bsize: u32,
        pub iosize: i32,
        pub blocks: u64,
        pub bfree: u64,
        pub bavail: u64,
        pub files: u64,
        pub ffree: u64,
        pub rest: [u8; 2168 - 48],
    }

    unsafe extern "C" {
        pub fn mmap(
            address: *mut c_void,
            length: usize,
            protection: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        pub fn munmap(address: *mut c_void, length: usize) -> c_int;
        pub fn mprotect(address: *mut c_void, length: usize, protection: c_int) -> c_int;
        pub fn madvise(address: *mut c_void, length: usize, advice: c_int) -> c_int;
        pub fn msync(address: *mut c_void, length: usize, flags: c_int) -> c_int;
        pub fn shm_open(name: *const c_char, flags: c_int, ...) -> c_int;
        pub fn shm_unlink(name: *const c_char) -> c_int;
        pub fn malloc(size: usize) -> *mut c_void;
        pub fn calloc(count: usize, size: usize) -> *mut c_void;
        pub fn realloc(pointer: *mut c_void, size: usize) -> *mut c_void;
        pub fn free(pointer: *mut c_void);
        pub fn malloc_size(pointer: *const c_void) -> usize;
        pub fn getpid() -> c_int;
        pub fn kill(pid: c_int, signal: c_int) -> c_int;
        pub fn fsync(fd: c_int) -> c_int;
        pub fn read(fd: c_int, buffer: *mut c_void, count: usize) -> isize;
        pub fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
        pub fn pread(fd: c_int, buffer: *mut c_void, count: usize, offset: i64) -> isize;
        pub fn pwrite(fd: c_int, buffer: *const c_void, count: usize, offset: i64) -> isize;
        pub fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
        pub fn dup(fd: c_int) -> c_int;
        pub fn isatty(fd: c_int) -> c_int;
        pub fn pathconf(path: *const c_char, name: c_int) -> i64;
        #[link_name = "statfs$INODE64"]
        pub fn statfs(path: *const c_char, result: *mut StatFs) -> c_int;
        // unzip.rs declares it with its own `Tm`, which is the same struct.
        #[allow(clashing_extern_declarations)]
        pub fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
        pub fn clock_gettime_nsec_np(clock: c_int) -> u64;
        pub fn arc4random_buf(buffer: *mut c_void, length: usize);
        pub fn sched_yield() -> c_int;
        pub fn getrusage(who: c_int, usage: *mut [i64; 18]) -> c_int;
        pub fn sysctlbyname(
            name: *const c_char,
            old: *mut c_void,
            old_length: *mut usize,
            new: *const c_void,
            new_length: usize,
        ) -> c_int;
        pub fn pthread_self() -> usize;
        pub fn pthread_mach_thread_np(thread: usize) -> u32;
        pub static mach_task_self_: u32;
        pub fn mach_host_self() -> u32;
        pub fn host_statistics64(
            host: u32,
            flavor: c_int,
            info: *mut i32,
            count: *mut u32,
        ) -> c_int;
        pub fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: c_int,
            info: *mut i32,
            count: *mut u32,
            object: *mut u32,
        ) -> c_int;
        pub fn mach_vm_read_overwrite(
            task: u32,
            address: u64,
            size: u64,
            data: u64,
            read: *mut u64,
        ) -> c_int;
        pub fn thread_suspend(thread: u32) -> c_int;
        pub fn thread_resume(thread: u32) -> c_int;
        pub fn thread_get_state(
            thread: u32,
            flavor: c_int,
            state: *mut u32,
            count: *mut u32,
        ) -> c_int;
        pub fn thread_set_state(thread: u32, flavor: c_int, state: *const u32, count: u32)
        -> c_int;
    }

    /// A number from `sysctlbyname`.
    pub fn sysctl_number(name: &str) -> Option<u64> {
        let name = std::ffi::CString::new(name).ok()?;
        let mut value = 0u64;
        let mut length = 8;
        // SAFETY: `value` has room for `length` bytes.
        let failed = unsafe {
            sysctlbyname(
                name.as_ptr(),
                (&raw mut value).cast(),
                &mut length,
                std::ptr::null(),
                0,
            )
        };
        (failed == 0).then_some(match length {
            4 => value & 0xffff_ffff,
            _ => value,
        })
    }

    /// Text from `sysctlbyname`.
    pub fn sysctl_text(name: &str) -> Option<String> {
        let name = std::ffi::CString::new(name).ok()?;
        let mut buffer = [0u8; 256];
        let mut length = buffer.len();
        // SAFETY: `buffer` has room for `length` bytes.
        let failed = unsafe {
            sysctlbyname(
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut length,
                std::ptr::null(),
                0,
            )
        };
        let text = buffer.get(..length)?.split(|&byte| byte == 0).next()?;
        (failed == 0).then(|| String::from_utf8_lossy(text).into_owned())
    }
}

/// The time this process started, as a Windows FILETIME.
static STARTED: OnceLock<u64> = OnceLock::new();

fn started() -> u64 {
    *STARTED.get_or_init(file_time_now)
}

// ---- Text ----

/// The UTF-16 text at `text`, up to its null, or the first `length` units.
unsafe fn wide_slice<'a>(text: *const u16, length: i32) -> &'a [u16] {
    if text.is_null() {
        return &[];
    }
    unsafe {
        let length = match usize::try_from(length) {
            Ok(length) => length,
            Err(_) => (0..).take_while(|&i| *text.add(i) != 0).count(),
        };
        slice::from_raw_parts(text, length)
    }
}

/// The 8-bit text at `text`, up to its null, or the first `length` bytes.
unsafe fn ansi_slice<'a>(text: *const u8, length: i32) -> &'a [u8] {
    if text.is_null() {
        return &[];
    }
    unsafe {
        let length = match usize::try_from(length) {
            Ok(length) => length,
            Err(_) => (0..).take_while(|&i| *text.add(i) != 0).count(),
        };
        slice::from_raw_parts(text, length)
    }
}

/// A null-terminated UTF-16 string, or `None` for a null pointer.
unsafe fn wide(text: *const u16) -> Option<String> {
    (!text.is_null()).then(|| String::from_utf16_lossy(unsafe { wide_slice(text, -1) }))
}

/// A null-terminated string in the Windows code page, or `None` for null.
unsafe fn ansi(text: *const u8) -> Option<String> {
    (!text.is_null()).then(|| from_ansi(unsafe { ansi_slice(text, -1) }))
}

fn from_ansi(bytes: &[u8]) -> String {
    String::from_utf16_lossy(&CodePage::ANSI.decode(bytes).0)
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn to_ansi(text: &str) -> Vec<u8> {
    CodePage::ANSI.encode(&to_wide(text), b'?').0
}

/// Copies `text` and a null to `buffer`, which has room for `size` units.
/// Returns the length without the null, or the size it needs with the null
/// if it doesn't fit, as `GetCurrentDirectory` and many others do.
unsafe fn put<T: Copy + Default>(text: &[T], buffer: *mut T, size: u32) -> u32 {
    if buffer.is_null() || text.len() >= size as usize {
        return text.len() as u32 + 1;
    }
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr(), buffer, text.len());
        *buffer.add(text.len()) = T::default();
    }
    text.len() as u32
}

/// Copies as much of `text` as fits in `size` units with a null. Returns how
/// many it copied, without the null.
unsafe fn put_cut<T: Copy + Default>(text: &[T], buffer: *mut T, size: usize) -> usize {
    if buffer.is_null() || size == 0 {
        return 0;
    }
    let length = text.len().min(size - 1);
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr(), buffer, length);
        *buffer.add(length) = T::default();
    }
    length
}

/// An 8-bit Windows code page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CodePage {
    Utf8,
    Ascii,
    Latin1,
    /// The characters for bytes 0x80 to 0xFF.
    Table(&'static [u16; 128]),
}

/// Windows-1252, the code page of English Windows.
const CP1252: [u16; 128] = {
    let low: [u16; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013,
        0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    let mut table = [0; 128];
    let mut i = 0;
    while i < 128 {
        table[i] = if i < 32 { low[i] } else { 0x80 + i as u16 };
        i += 1;
    }
    table
};

/// Code page 437, which English Windows uses for consoles.
const CP437: [u16; 128] = [
    0xC7, 0xFC, 0xE9, 0xE2, 0xE4, 0xE0, 0xE5, 0xE7, 0xEA, 0xEB, 0xE8, 0xEF, 0xEE, 0xEC, 0xC4, 0xC5,
    0xC9, 0xE6, 0xC6, 0xF4, 0xF6, 0xF2, 0xFB, 0xF9, 0xFF, 0xD6, 0xDC, 0xA2, 0xA3, 0xA5, 0x20A7,
    0x0192, 0xE1, 0xED, 0xF3, 0xFA, 0xF1, 0xD1, 0xAA, 0xBA, 0xBF, 0x2310, 0xAC, 0xBD, 0xBC, 0xA1,
    0xAB, 0xBB, 0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x2561, 0x2562, 0x2556, 0x2555, 0x2563,
    0x2551, 0x2557, 0x255D, 0x255C, 0x255B, 0x2510, 0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C,
    0x255E, 0x255F, 0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x2567, 0x2568, 0x2564,
    0x2565, 0x2559, 0x2558, 0x2552, 0x2553, 0x256B, 0x256A, 0x2518, 0x250C, 0x2588, 0x2584, 0x258C,
    0x2590, 0x2580, 0x03B1, 0xDF, 0x0393, 0x03C0, 0x03A3, 0x03C3, 0xB5, 0x03C4, 0x03A6, 0x0398,
    0x03A9, 0x03B4, 0x221E, 0x03C6, 0x03B5, 0x2229, 0x2261, 0xB1, 0x2265, 0x2264, 0x2320, 0x2321,
    0xF7, 0x2248, 0xB0, 0x2219, 0xB7, 0x221A, 0x207F, 0xB2, 0x25A0, 0xA0,
];

const CP_UTF8: u32 = 65001;

impl CodePage {
    const ANSI: CodePage = CodePage::Table(&CP1252);

    fn get(number: u32) -> Option<CodePage> {
        Some(match number {
            // CP_ACP, CP_MACCP and CP_THREAD_ACP
            0 | 2 | 3 | 1252 => CodePage::ANSI,
            1 | 437 => CodePage::Table(&CP437),
            CP_UTF8 => CodePage::Utf8,
            20127 => CodePage::Ascii,
            28591 => CodePage::Latin1,
            _ => return None,
        })
    }

    fn max_char_size(self) -> u32 {
        if self == CodePage::Utf8 { 4 } else { 1 }
    }

    /// The UTF-16 text for `bytes`, and whether any were invalid.
    fn decode(self, bytes: &[u8]) -> (Vec<u16>, bool) {
        match self {
            CodePage::Utf8 => match std::str::from_utf8(bytes) {
                Ok(text) => (to_wide(text), false),
                Err(_) => (to_wide(&String::from_utf8_lossy(bytes)), true),
            },
            CodePage::Ascii => {
                let invalid = bytes.iter().any(|&byte| byte >= 0x80);
                (
                    bytes.iter().map(|&byte| (byte & 0x7f) as u16).collect(),
                    invalid,
                )
            }
            CodePage::Latin1 => (bytes.iter().map(|&byte| byte as u16).collect(), false),
            CodePage::Table(table) => {
                let decode = |&byte: &u8| match byte {
                    0..0x80 => byte as u16,
                    _ => table[byte as usize - 0x80],
                };
                (bytes.iter().map(decode).collect(), false)
            }
        }
    }

    /// The bytes for `text`, and whether any character used `default`.
    fn encode(self, text: &[u16], default: u8) -> (Vec<u8>, bool) {
        let mut used_default = false;
        let mut bytes = Vec::with_capacity(text.len());
        for c in char::decode_utf16(text.iter().copied()) {
            let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
            let byte = match self {
                CodePage::Utf8 => {
                    let mut buffer = [0; 4];
                    bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
                    continue;
                }
                CodePage::Ascii => (c.is_ascii()).then_some(c as u8),
                CodePage::Latin1 => u8::try_from(c as u32).ok(),
                CodePage::Table(table) => match c as u32 {
                    0..0x80 => Some(c as u8),
                    code => table
                        .iter()
                        .position(|&entry| entry as u32 == code)
                        .map(|i| 0x80 + i as u8),
                },
            };
            bytes.push(byte.unwrap_or_else(|| {
                used_default = true;
                default
            }));
        }
        (bytes, used_default)
    }
}

// ---- Paths ----

/// The player's folder on C:, which has their documents and settings. It's
/// the same on every Mac, so nothing personal reaches the game.
pub const USER_FOLDER: &str = r"C:\users\steamuser";

/// The player's Windows name, which is the last part of [`USER_FOLDER`].
pub const USER_NAME: &str = "steamuser";

/// The computer's Windows name, which is the same on every Mac.
const COMPUTER_NAME: &str = "JUSTONMAC";

static DRIVES: OnceLock<Drives> = OnceLock::new();

/// Uses `drives` instead of the loader's. It's for tests and tools that don't
/// start the loader, and only works before anything has used the drives.
pub fn use_drives(drives: Drives) -> bool {
    DRIVES.set(drives).is_ok()
}

fn drives() -> &'static Drives {
    static FOLDERS: Once = Once::new();
    let drives = DRIVES.get().unwrap_or_else(|| super::drives());
    FOLDERS.call_once(|| make_folders(drives));
    drives
}

/// Makes the folders that Windows always has on C:.
fn make_folders(drives: &Drives) {
    let user = USER_FOLDER[3..].replace('\\', "/");
    for folder in [
        "windows/system32",
        "windows/temp",
        "ProgramData",
        "Program Files",
        "Program Files (x86)",
        "users/Public/Documents",
    ] {
        let _ = fs::create_dir_all(drives.c.join(folder));
    }
    for folder in [
        "Desktop",
        "Documents",
        "Saved Games",
        "AppData/Roaming",
        "AppData/Local/Temp",
        "AppData/LocalLow",
    ] {
        let _ = fs::create_dir_all(drives.c.join(&user).join(folder));
    }
}

/// The Windows current directory. It starts as the Mac one.
static CURRENT_DIRECTORY: Mutex<Option<String>> = Mutex::new(None);

/// The current directory, as a Windows path without a backslash at the end,
/// except for a drive's root.
pub fn current_directory() -> String {
    let mut current = lock(&CURRENT_DIRECTORY);
    current
        .get_or_insert_with(|| {
            let mac = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            windows_path(&mac)
        })
        .clone()
}

/// Changes the current directory. Fails if it isn't a folder.
pub fn set_current_directory(path: &str) -> Result<(), u32> {
    let mut full = full_path(path);
    if !mac_path(&full).is_dir() {
        return Err(match mac_path(&full).exists() {
            true => ERROR_DIRECTORY,
            false => ERROR_PATH_NOT_FOUND,
        });
    }
    if full.len() > 3 && full.ends_with('\\') {
        full.pop();
    }
    *lock(&CURRENT_DIRECTORY) = Some(full);
    Ok(())
}

/// Splits a full path into its drive letter and the rest after `X:\`.
fn split_drive(full: &str) -> Option<(char, &str)> {
    let mut chars = full.chars();
    let letter = chars.next()?.to_ascii_uppercase();
    (letter.is_ascii_alphabetic() && full.get(1..3) == Some(":\\")).then(|| (letter, &full[3..]))
}

/// The full Windows path for `path`, the way `GetFullPathName` makes it: with
/// a drive, backslashes, and no `.` or `..` parts.
pub fn full_path(path: &str) -> String {
    let path = path.replace('/', "\\");
    let path = path
        .strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix(r"\??\"))
        .unwrap_or(&path);
    if path.starts_with(r"\\") {
        // A network or device path, which is left alone.
        return path.to_string();
    }
    let current = current_directory();
    let joined = match path.as_bytes() {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => {
            let letter = letter.to_ascii_uppercase() as char;
            let rest = &path[2..];
            if rest.starts_with('\\') {
                format!("{letter}:{rest}")
            } else if current.starts_with(letter) {
                format!("{current}\\{rest}")
            } else {
                format!("{letter}:\\{rest}")
            }
        }
        [b'\\', ..] => format!("{}{path}", &current[..2]),
        _ => format!("{current}\\{path}"),
    };
    let Some((letter, rest)) = split_drive(&joined) else {
        return joined;
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            // Windows drops dots and spaces at the ends of names.
            _ if part.trim_end_matches(['.', ' ']).is_empty() => {}
            _ => parts.push(part.trim_end_matches(['.', ' '])),
        }
    }
    let mut full = format!("{letter}:\\{}", parts.join("\\"));
    if path.ends_with('\\') && !parts.is_empty() {
        full.push('\\');
    }
    full
}

/// The Mac path for a Windows path, such as `C:\users\...`. Relative paths
/// start at the current directory.
pub fn mac_path(windows: &str) -> PathBuf {
    let device = windows.trim_start_matches(r"\\.\").to_ascii_uppercase();
    if matches!(device.as_str(), "NUL" | "NUL:") {
        return PathBuf::from("/dev/null");
    }
    let full = full_path(windows);
    let drives = drives();
    let Some((letter, rest)) = split_drive(&full) else {
        return PathBuf::from("/var/empty/.justonmac/network").join(full.replace('\\', "/"));
    };
    let root = match letter {
        'C' => drives.c.clone(),
        'S' => drives.s.clone(),
        'Z' => PathBuf::from("/"),
        _ => PathBuf::from(format!("/var/empty/.justonmac/{letter}")),
    };
    let parts: Vec<&str> = rest.split('\\').filter(|part| !part.is_empty()).collect();
    let path = parts
        .iter()
        .fold(root.clone(), |path, part| path.join(part));
    if parts.is_empty() || fs::symlink_metadata(&path).is_ok() || !case_sensitive(&root) {
        return path;
    }
    // Find each part with a different case, as far as it can.
    let mut found = root;
    for (i, part) in parts.iter().enumerate() {
        let exact = found.join(part);
        if fs::symlink_metadata(&exact).is_ok() {
            found = exact;
            continue;
        }
        let lower = part.to_lowercase();
        let other = fs::read_dir(&found).ok().and_then(|entries| {
            entries
                .flatten()
                .find(|entry| entry.file_name().to_string_lossy().to_lowercase() == lower)
        });
        match other {
            Some(entry) => found.push(entry.file_name()),
            None => return parts[i..].iter().fold(found, |path, part| path.join(part)),
        }
    }
    found
}

/// Whether names on the disk that has `folder` match only in the same case.
fn case_sensitive(folder: &Path) -> bool {
    static KNOWN: Mutex<BTreeMap<PathBuf, bool>> = Mutex::new(BTreeMap::new());
    let mut known = lock(&KNOWN);
    *known.entry(folder.to_path_buf()).or_insert_with(|| {
        let Ok(name) = CString::new(folder.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `name` is a C string.
        unsafe { mac::pathconf(name.as_ptr(), mac::PC_CASE_SENSITIVE) == 1 }
    })
}

/// The Windows path for a Mac path.
pub fn windows_path(mac: &Path) -> String {
    let absolute = match mac.is_absolute() {
        true => mac.to_path_buf(),
        false => std::env::current_dir().unwrap_or_default().join(mac),
    };
    let drives = drives();
    let mut roots = [('S', drives.s.clone()), ('C', drives.c.clone())];
    // The longer one first, in case one is inside the other.
    roots.sort_by_key(|(_, root)| std::cmp::Reverse(root.as_os_str().len()));
    let join = |letter: char, rest: &Path| {
        let parts: Vec<_> = rest
            .components()
            .filter_map(|part| match part {
                Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        format!("{letter}:\\{}", parts.join("\\"))
    };
    for (letter, root) in &roots {
        if let Ok(rest) = absolute.strip_prefix(root) {
            return join(*letter, rest);
        }
    }
    if let Ok(real) = absolute.canonicalize() {
        for (letter, root) in &roots {
            if let Some(rest) = root
                .canonicalize()
                .ok()
                .and_then(|root| real.strip_prefix(root).ok().map(Path::to_path_buf))
            {
                return join(*letter, &rest);
            }
        }
    }
    join('Z', &absolute)
}

/// The Windows error for a failed Mac file operation on `path`.
fn file_error(error: &io::Error, path: Option<&Path>) -> u32 {
    match error.raw_os_error().unwrap_or(0) {
        // ENOENT: if the folder is missing too, it's the path that's wrong.
        2 => match path
            .and_then(Path::parent)
            .is_some_and(|parent| !parent.is_dir())
        {
            true => ERROR_PATH_NOT_FOUND,
            false => ERROR_FILE_NOT_FOUND,
        },
        1 | 13 | 21 => ERROR_ACCESS_DENIED,
        9 => ERROR_INVALID_HANDLE,
        17 => ERROR_ALREADY_EXISTS,
        18 => ERROR_NOT_SAME_DEVICE,
        20 => ERROR_PATH_NOT_FOUND,
        22 => ERROR_INVALID_PARAMETER,
        24 | 23 => ERROR_TOO_MANY_OPEN_FILES,
        28 | 69 => ERROR_DISK_FULL,
        30 => ERROR_WRITE_PROTECT,
        63 => ERROR_FILENAME_EXCED_RANGE,
        66 => ERROR_DIR_NOT_EMPTY,
        12 => ERROR_NOT_ENOUGH_MEMORY,
        _ => ERROR_GEN_FAILURE,
    }
}

// ---- Handles ----

/// Kernel object handles shared by every DLL.
///
/// A handle is a number for an [`Object`]. Objects that the game can wait on,
/// such as events, have a [`Waitable`], and [`wait`] works on all of them.
pub mod handles {
    use std::any::Any;
    use std::cell::{RefCell, UnsafeCell};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, RwLock, RwLockWriteGuard};
    use std::time::{Duration, Instant};

    use super::{lock, thread_key};

    fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
        lock.write().unwrap_or_else(|e| e.into_inner())
    }

    /// `GetCurrentProcess()`, which is also `INVALID_HANDLE_VALUE`.
    pub const CURRENT_PROCESS: usize = usize::MAX;
    /// `GetCurrentThread()`.
    pub const CURRENT_THREAD: usize = usize::MAX - 1;

    pub const WAIT_OBJECT_0: u32 = 0;
    pub const WAIT_ABANDONED_0: u32 = 0x80;
    pub const WAIT_TIMEOUT: u32 = 0x102;
    pub const WAIT_FAILED: u32 = u32::MAX;
    pub const INFINITE: u32 = u32::MAX;

    /// Something a handle can stand for.
    pub trait Object: Any + Send + Sync {
        /// What waiting on it waits for, if it can be waited on.
        fn waitable(&self) -> Option<&Waitable> {
            None
        }
    }

    static OBJECTS: LazyLock<RwLock<HashMap<usize, Arc<dyn Object>>>> =
        LazyLock::new(Default::default);
    /// Windows handles are multiples of 4 and never 0.
    static NEXT: AtomicUsize = AtomicUsize::new(0x100);

    /// Makes a handle for `object`.
    pub fn insert(object: Arc<dyn Object>) -> usize {
        let handle = NEXT.fetch_add(4, Ordering::Relaxed);
        write(&OBJECTS).insert(handle, object);
        handle
    }

    /// The object for a handle, including `GetCurrentProcess()` and
    /// `GetCurrentThread()`.
    pub fn get(handle: usize) -> Option<Arc<dyn Object>> {
        match handle {
            CURRENT_PROCESS => Some(super::current_process()),
            CURRENT_THREAD => Some(super::current_thread()),
            _ => OBJECTS
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&handle)
                .cloned(),
        }
    }

    /// The object for a handle, if it's a `T`.
    pub fn get_as<T: Object>(handle: usize) -> Option<Arc<T>> {
        let object: Arc<dyn Any + Send + Sync> = get(handle)?;
        object.downcast().ok()
    }

    /// Closes a handle. The object goes when its last handle does.
    pub fn close(handle: usize) -> bool {
        match handle {
            CURRENT_PROCESS | CURRENT_THREAD => true,
            _ => write(&OBJECTS).remove(&handle).is_some(),
        }
    }

    /// Makes another handle for the same object.
    pub fn duplicate(handle: usize) -> Option<usize> {
        get(handle).map(insert)
    }

    /// Makes an event, which is set or not. Waiting for a set auto-reset
    /// event resets it, so only one waiter wakes.
    pub fn new_event(manual_reset: bool, set: bool) -> usize {
        insert(Arc::new(Event(Waitable::new(Signal::Event {
            manual: manual_reset,
            set,
        }))))
    }

    /// Sets an event made by any DLL, like `SetEvent`.
    pub fn set_event(handle: usize) -> bool {
        set_signal(handle, true)
    }

    /// Resets an event, like `ResetEvent`.
    pub fn reset_event(handle: usize) -> bool {
        set_signal(handle, false)
    }

    fn set_signal(handle: usize, value: bool) -> bool {
        let Some(object) = get(handle) else {
            return false;
        };
        let Some(waitable) = object.waitable() else {
            return false;
        };
        waitable.change(|signal| match signal {
            Signal::Event { set, .. } => {
                *set = value;
                true
            }
            _ => false,
        })
    }

    /// Waits for one or all of `handles`, like `WaitForMultipleObjects`.
    /// Returns `WAIT_OBJECT_0` plus the one that was ready, `WAIT_TIMEOUT`,
    /// or `WAIT_FAILED` for a handle that isn't valid. Objects that can't be
    /// waited for, such as files, are always ready.
    pub fn wait(handles: &[usize], all: bool, timeout_ms: u32) -> u32 {
        // One handle, the usual case, needs no list.
        if let [handle] = handles {
            return match get(*handle) {
                Some(object) => wait_objects(std::slice::from_ref(&object), all, timeout_ms),
                None => WAIT_FAILED,
            };
        }
        let objects: Option<Vec<_>> = handles.iter().map(|&handle| get(handle)).collect();
        match objects {
            Some(objects) => wait_objects(&objects, all, timeout_ms),
            None => WAIT_FAILED,
        }
    }

    /// An event made by [`new_event`] or `CreateEvent`.
    pub struct Event(pub Waitable);

    impl Object for Event {
        fn waitable(&self) -> Option<&Waitable> {
            Some(&self.0)
        }
    }

    /// What a kernel object's waiters wait for.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Signal {
        Event {
            manual: bool,
            set: bool,
        },
        /// Owned by the thread with this [`thread_key`], or 0.
        Mutex {
            owner: u32,
            count: u32,
            /// Its owner ended without releasing it, which the next thread
            /// to get it hears with `WAIT_ABANDONED`.
            abandoned: bool,
        },
        Semaphore {
            count: i32,
            maximum: i32,
        },
        /// Threads and processes, which are ready once they've ended.
        Ended(bool),
        Timer {
            manual: bool,
            set: bool,
            due: Option<Instant>,
            period: Duration,
        },
    }

    impl Signal {
        fn ready(&self, me: u32) -> bool {
            match self {
                Signal::Event { set, .. } | Signal::Timer { set, .. } => *set,
                Signal::Mutex { owner, .. } => *owner == 0 || *owner == me,
                Signal::Semaphore { count, .. } => *count > 0,
                Signal::Ended(ended) => *ended,
            }
        }

        /// Whether waits find it as ready as `other`. When a timer is due
        /// next doesn't change that, so cancelling one doesn't.
        fn ready_as(&self, other: &Signal) -> bool {
            match (self, other) {
                (
                    Signal::Timer { set, manual, .. },
                    Signal::Timer {
                        set: was,
                        manual: m,
                        ..
                    },
                ) => set == was && manual == m,
                _ => self == other,
            }
        }

        /// Sets a timer that's due by `now`, and returns when it went off
        /// if it wasn't set already.
        fn go_off(&mut self, now: Instant) -> Option<Instant> {
            let Signal::Timer {
                set, due, period, ..
            } = self
            else {
                return None;
            };
            let time = (*due).filter(|&time| now >= time)?;
            let was_set = std::mem::replace(set, true);
            *due = (!period.is_zero()).then(|| time + *period);
            (!was_set).then_some(time)
        }

        /// Takes the signal for thread `me`, which it's ready for. Returns
        /// whether `me` now owns a mutex it didn't before, and whether that
        /// mutex was abandoned.
        fn take(&mut self, me: u32) -> (bool, bool) {
            match self {
                Signal::Event { manual, set } => *set = *manual,
                Signal::Timer {
                    manual: false, set, ..
                } => *set = false,
                Signal::Mutex {
                    owner,
                    count,
                    abandoned,
                } => {
                    *owner = me;
                    *count += 1;
                    if *count == 1 {
                        return (true, std::mem::take(abandoned));
                    }
                }
                Signal::Semaphore { count, .. } => *count -= 1,
                _ => {}
            }
            (false, false)
        }

        fn due(&self) -> Option<Instant> {
            match self {
                Signal::Timer {
                    set: false, due, ..
                } => *due,
                _ => None,
            }
        }
    }

    /// One lock for every kernel object's signal, so waiting for all of
    /// several objects can take them all at once.
    static SIGNALS: Mutex<()> = Mutex::new(());

    /// Every kernel object's signal, held by [`hold`] until it drops.
    pub struct Held(MutexGuard<'static, ()>);

    /// Holds every kernel object's signal, so no wait can look at them.
    /// Tests use it to make a thread wake late.
    pub fn hold() -> Held {
        Held(lock(&SIGNALS))
    }

    /// Sets a timer to go off `at`, then every `period` if that isn't zero.
    /// Returns whether it's a timer.
    pub fn set_timer(signal: &mut Signal, at: Instant, every: Duration) -> bool {
        match signal {
            Signal::Timer {
                set, due, period, ..
            } => {
                *set = false;
                *due = Some(at);
                *period = every;
                true
            }
            _ => false,
        }
    }

    /// Stops a timer going off again. One that went off stays set.
    pub fn cancel_timer(signal: &mut Signal) {
        if let Signal::Timer { due, .. } = signal {
            *due = None;
        }
    }

    struct Waiter {
        wake: Condvar,
        /// Its thread's [`thread_key`].
        key: u32,
        /// What its thread is waiting for, so `PulseEvent` can end the wait.
        /// Only used while `SIGNALS` is locked.
        wait: UnsafeCell<Option<Wait>>,
    }

    // SAFETY: `wait` is only used while `SIGNALS` is locked.
    unsafe impl Sync for Waiter {}
    unsafe impl Send for Waiter {}

    impl Waiter {
        fn wait<R>(
            &self,
            _locked: &MutexGuard<()>,
            work: impl FnOnce(&mut Option<Wait>) -> R,
        ) -> R {
            // SAFETY: `SIGNALS` is locked, and `work` can't lock it again.
            work(unsafe { &mut *self.wait.get() })
        }
    }

    /// A wait in progress.
    struct Wait {
        objects: Vec<Arc<dyn Object>>,
        all: bool,
        /// When it times out. Past then, its thread is about to give up,
        /// so nothing ends the wait for it.
        deadline: Option<Instant>,
        /// How it ended, if another thread ended it.
        done: Option<Done>,
    }

    impl Wait {
        /// Ends the wait if it can end now, and says whether it did.
        fn end(&mut self, locked: &MutexGuard<()>, me: u32, now: Instant) -> bool {
            if self.done.is_some() || self.deadline.is_some_and(|deadline| now >= deadline) {
                return false;
            }
            self.done = complete(locked, &self.objects, self.all, me, now, None);
            self.done.is_some()
        }
    }

    /// What a wait returns, and which of its objects are mutexes that its
    /// thread now owns.
    type Done = (u32, Vec<usize>);

    thread_local!(static WAITER: Arc<Waiter> = Arc::new(Waiter {
        wake: Condvar::new(),
        key: thread_key(),
        wait: UnsafeCell::new(None),
    }));

    /// The mutexes a thread owns. When it ends, they're abandoned.
    struct OwnedMutexes {
        key: u32,
        mutexes: RefCell<Vec<Arc<dyn Object>>>,
    }

    impl OwnedMutexes {
        fn abandon(&self) {
            let mutexes = std::mem::take(&mut *self.mutexes.borrow_mut());
            for object in mutexes {
                if let Some(waitable) = object.waitable() {
                    waitable.change(|signal| {
                        if let Signal::Mutex {
                            owner,
                            count,
                            abandoned,
                        } = signal
                            && *owner == self.key
                        {
                            *owner = 0;
                            *count = 0;
                            *abandoned = true;
                        }
                    });
                }
            }
        }
    }

    impl Drop for OwnedMutexes {
        fn drop(&mut self) {
            self.abandon();
        }
    }

    thread_local!(static OWNED: OwnedMutexes = OwnedMutexes {
        key: thread_key(),
        mutexes: RefCell::new(Vec::new()),
    });

    /// Remembers that this thread owns a mutex, so it's abandoned if the
    /// thread ends first.
    pub fn note_owned(object: Arc<dyn Object>) {
        let _ = OWNED.try_with(|owned| {
            let mut mutexes = owned.mutexes.borrow_mut();
            if !mutexes.iter().any(|other| same(other, &*object)) {
                mutexes.push(object);
            }
        });
    }

    /// This thread is ending, so the mutexes it still owns are abandoned and
    /// the threads waiting for them wake. A thread that called `ExitThread`
    /// may not end on macOS until later, such as the game's first thread.
    pub fn abandon_owned() {
        let _ = OWNED.try_with(OwnedMutexes::abandon);
    }

    /// This thread released a mutex completely.
    pub fn note_released(object: &dyn Object) {
        let _ = OWNED.try_with(|owned| {
            owned
                .mutexes
                .borrow_mut()
                .retain(|other| !same(other, object))
        });
    }

    fn same(a: &Arc<dyn Object>, b: &dyn Object) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(a), b as *const dyn Object)
    }

    /// Like `PulseEvent`: ends the waits that the event being set would
    /// end right now, or one of them for an auto-reset event, and leaves it
    /// reset. A thread waiting for all of several objects only wakes if the
    /// others are ready too.
    pub fn pulse_event(handle: usize) -> bool {
        let Some(object) = get(handle) else {
            return false;
        };
        let Some(waitable) = object.waitable() else {
            return false;
        };
        let locked = lock(&SIGNALS);
        let is_event = waitable.with(&locked, |signal| match signal {
            Signal::Event { set, .. } => {
                *set = true;
                true
            }
            _ => false,
        });
        if !is_event {
            return false;
        }
        let now = Instant::now();
        let mut waiters = waitable.waiters(&locked, |waiters| waiters.clone());
        // Taking an auto-reset event resets it, so nobody after gets it.
        waiters.retain(|waiter| {
            waiter.wait(&locked, |wait| {
                wait.as_mut()
                    .is_some_and(|wait| wait.end(&locked, waiter.key, now))
            })
        });
        waitable.with(&locked, |signal| {
            if let Signal::Event { set, .. } = signal {
                *set = false;
            }
        });
        waitable.touch(&locked, now);
        drop(locked);
        for waiter in waiters {
            waiter.wake.notify_one();
        }
        true
    }

    /// Ends a wait for `objects` if it can end now: takes their signals for
    /// thread `me`, and returns what the wait returns and which of them are
    /// mutexes that `me` now owns. With `until`, it's too late for objects
    /// that changed after then: the wait only gets what was ready by then.
    fn complete(
        locked: &MutexGuard<()>,
        objects: &[Arc<dyn Object>],
        all: bool,
        me: u32,
        now: Instant,
        until: Option<Instant>,
    ) -> Option<Done> {
        let ready = |i: &usize| {
            objects[*i].waitable().is_none_or(|w| {
                // A timer changes when it's due, whoever notices.
                if let Some(time) = w.with(locked, |signal| signal.go_off(now)) {
                    w.touch(locked, time);
                }
                until.is_none_or(|until| w.changed(locked) <= until)
                    && w.with(locked, |signal| signal.ready(me))
            })
        };
        // A range rather than a list, as this runs with `SIGNALS` locked.
        let chosen = match all {
            true if (0..objects.len()).all(|i| ready(&i)) => 0..objects.len(),
            true => return None,
            false => (0..objects.len()).find(ready).map(|i| i..i + 1)?,
        };
        let first = chosen.start;
        let mut owned = Vec::new();
        let mut abandoned = None;
        let taken = Instant::now();
        for i in chosen {
            let Some(waitable) = objects[i].waitable() else {
                continue;
            };
            let (now_owned, was_abandoned, changed) = waitable.with(locked, |signal| {
                let before = signal.clone();
                let (owned, abandoned) = signal.take(me);
                (owned, abandoned, !signal.ready_as(&before))
            });
            // Taking a manual-reset event or timer leaves it as it was.
            if changed {
                waitable.touch(locked, taken);
            }
            if now_owned {
                owned.push(i);
            }
            if was_abandoned && abandoned.is_none() {
                abandoned = Some(i);
            }
        }
        let result = match abandoned {
            Some(i) => WAIT_ABANDONED_0 + i as u32,
            None if all => WAIT_OBJECT_0,
            None => WAIT_OBJECT_0 + first as u32,
        };
        Some((result, owned))
    }

    /// A kernel object's signal and the threads waiting for it.
    pub struct Waitable {
        // These only change while `SIGNALS` is locked.
        signal: UnsafeCell<Signal>,
        waiters: UnsafeCell<Vec<Arc<Waiter>>>,
        /// When the signal last changed. A timer changes when it's due.
        changed: UnsafeCell<Instant>,
    }

    // SAFETY: the cells are only used while `SIGNALS` is locked.
    unsafe impl Sync for Waitable {}
    unsafe impl Send for Waitable {}

    impl Waitable {
        pub fn new(signal: Signal) -> Self {
            Waitable {
                signal: UnsafeCell::new(signal),
                waiters: UnsafeCell::new(Vec::new()),
                changed: UnsafeCell::new(Instant::now()),
            }
        }

        fn changed(&self, _locked: &MutexGuard<()>) -> Instant {
            // SAFETY: `SIGNALS` is locked.
            unsafe { *self.changed.get() }
        }

        fn touch(&self, _locked: &MutexGuard<()>, now: Instant) {
            // SAFETY: `SIGNALS` is locked. A timer set to go off in the past
            // doesn't move it back.
            unsafe {
                let changed = &mut *self.changed.get();
                *changed = (*changed).max(now);
            }
        }

        fn with<R>(&self, _locked: &MutexGuard<()>, work: impl FnOnce(&mut Signal) -> R) -> R {
            // SAFETY: `SIGNALS` is locked, and `work` can't lock it again.
            work(unsafe { &mut *self.signal.get() })
        }

        fn waiters<R>(
            &self,
            _locked: &MutexGuard<()>,
            work: impl FnOnce(&mut Vec<Arc<Waiter>>) -> R,
        ) -> R {
            // SAFETY: `SIGNALS` is locked, and `work` can't lock it again.
            work(unsafe { &mut *self.waiters.get() })
        }

        /// Changes the signal, then ends the waits it lets end, in the order
        /// they started, and wakes only those threads. Waking every waiter
        /// to look again would wake all of a job system's threads for each
        /// job, and they'd queue for `SIGNALS`. They wake once it's
        /// unlocked, so they don't wake only to wait for it.
        pub fn change<R>(&self, work: impl FnOnce(&mut Signal) -> R) -> R {
            let locked = lock(&SIGNALS);
            let (result, wake) = self.change_locked(&locked, work);
            drop(locked);
            for waiter in wake {
                waiter.wake.notify_one();
            }
            result
        }

        /// Changes the signal like [`Waitable::change`], with every signal
        /// held by [`hold`], which still holds them after. The threads it
        /// wakes look once the hold ends.
        pub fn change_held<R>(&self, held: &Held, work: impl FnOnce(&mut Signal) -> R) -> R {
            let (result, wake) = self.change_locked(&held.0, work);
            for waiter in wake {
                waiter.wake.notify_one();
            }
            result
        }

        /// Changes the signal, and ends the waits it lets end. Returns the
        /// threads to wake.
        fn change_locked<R>(
            &self,
            locked: &MutexGuard<'static, ()>,
            work: impl FnOnce(&mut Signal) -> R,
        ) -> (R, Vec<Arc<Waiter>>) {
            // A timer that's due went off then, whatever this does to it.
            if let Some(time) = self.with(locked, |signal| signal.go_off(Instant::now())) {
                self.touch(locked, time);
            }
            let (result, changed) = self.with(locked, |signal| {
                let before = signal.clone();
                let result = work(signal);
                (result, !signal.ready_as(&before))
            });
            let now = Instant::now();
            if changed {
                self.touch(locked, now);
            }
            // A timer that will go off later wakes its waiters, so they
            // sleep until then.
            let timed = self.with(locked, |signal| signal.due().is_some());
            let mut wake = Vec::new();
            self.waiters(locked, |waiters| {
                for waiter in waiters.iter() {
                    let ended = waiter.wait(locked, |wait| {
                        wait.as_mut()
                            .is_some_and(|wait| wait.end(locked, waiter.key, now))
                    });
                    if ended || timed {
                        wake.push(waiter.clone());
                    }
                }
            });
            (result, wake)
        }

        /// How many threads wait for it.
        pub fn waiting(&self) -> usize {
            let locked = lock(&SIGNALS);
            self.waiters(&locked, |waiters| waiters.len())
        }

        /// Looks at the signal without waking anyone.
        pub fn read<R>(&self, work: impl FnOnce(&mut Signal) -> R) -> R {
            let locked = lock(&SIGNALS);
            self.with(&locked, work)
        }
    }

    /// Waits for objects, like [`wait`].
    pub fn wait_objects(objects: &[Arc<dyn Object>], all: bool, timeout_ms: u32) -> u32 {
        let waitables = || objects.iter().filter_map(|object| object.waitable());
        let me = thread_key();
        let start = Instant::now();
        let deadline =
            (timeout_ms != INFINITE).then(|| start + Duration::from_millis(timeout_ms as u64));
        let waiter = WAITER.with(Arc::clone);
        let mut locked = lock(&SIGNALS);
        let mut registered = false;
        let (result, owned) = loop {
            // A pulse may have ended the wait while this thread slept.
            if let Some(done) = waiter.wait(&locked, |wait| wait.as_mut()?.done.take()) {
                break done;
            }
            let now = Instant::now();
            let expired = deadline.is_some_and(|deadline| now >= deadline);
            // Once registered, a signal before the deadline ends the wait
            // for it, and one after leaves it alone, so a thread that wakes
            // late doesn't take what came after it gave up. Timers go off by
            // themselves, so one due by the deadline still counts, with what
            // else was ready by then and hasn't changed since.
            if expired && registered {
                let deadline = deadline.expect("expired");
                let done = complete(&locked, objects, all, me, deadline, Some(deadline));
                break done.unwrap_or((WAIT_TIMEOUT, Vec::new()));
            }
            if let Some(done) = complete(&locked, objects, all, me, now, None) {
                break done;
            }
            if expired {
                break (WAIT_TIMEOUT, Vec::new());
            }
            if !registered {
                waiter.wait(&locked, |wait| {
                    *wait = Some(Wait {
                        objects: objects.to_vec(),
                        all,
                        deadline,
                        done: None,
                    })
                });
                for waitable in waitables() {
                    waitable.waiters(&locked, |waiters| waiters.push(waiter.clone()));
                }
                registered = true;
            }
            let timer = waitables()
                .filter_map(|waitable| waitable.with(&locked, |signal| signal.due()))
                .min();
            let wake = [deadline, timer].into_iter().flatten().min();
            locked = match wake {
                Some(wake) => {
                    let duration = wake.saturating_duration_since(now);
                    waiter
                        .wake
                        .wait_timeout(locked, duration)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => waiter.wake.wait(locked).unwrap_or_else(|e| e.into_inner()),
            };
        };
        if registered {
            waiter.wait(&locked, |wait| *wait = None);
            for waitable in waitables() {
                waitable.waiters(&locked, |waiters| {
                    // In order, so the waits that started first stay first.
                    if let Some(i) = waiters.iter().position(|w| Arc::ptr_eq(w, &waiter)) {
                        waiters.remove(i);
                    }
                });
            }
        }
        drop(locked);
        for i in owned {
            note_owned(objects[i].clone());
        }
        result
    }
}

/// The game's handle for a kernel object with a signal: an event, mutex,
/// semaphore or waitable timer.
struct SyncObject(Waitable);

impl Object for SyncObject {
    fn waitable(&self) -> Option<&Waitable> {
        Some(&self.0)
    }
}

/// Named kernel objects, by name without `Local\` or `Global\`.
static NAMED: LazyLock<Mutex<HashMap<String, Weak<dyn Object>>>> = LazyLock::new(Default::default);

fn object_name(name: &str) -> String {
    let short = name
        .strip_prefix("Global\\")
        .or_else(|| name.strip_prefix("Local\\"));
    short.unwrap_or(name).to_string()
}

/// Makes an object, or opens the one with the same name. Returns the handle,
/// or 0 if the name is taken by another kind of object. Sets the last error
/// to `ERROR_ALREADY_EXISTS` if it opened one, or 0.
fn create_named<T: Object>(name: Option<String>, make: impl FnOnce() -> T) -> usize {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        set_last_error(ERROR_SUCCESS);
        return handles::insert(Arc::new(make()));
    };
    let key = object_name(&name);
    let made = make();
    let mut named = lock(&NAMED);
    if let Some(object) = named.get(&key).and_then(Weak::upgrade) {
        let any: Arc<dyn Any + Send + Sync> = object.clone();
        // Events, mutexes, semaphores and timers are all SyncObjects, so
        // their signals must be the same kind too.
        let same = match (
            any.downcast_ref::<SyncObject>(),
            (&made as &dyn Any).downcast_ref::<SyncObject>(),
        ) {
            (Some(old), Some(new)) => {
                old.0.read(|signal| std::mem::discriminant(signal))
                    == new.0.read(|signal| std::mem::discriminant(signal))
            }
            _ => any.is::<T>(),
        };
        if !same {
            return fail(ERROR_INVALID_HANDLE, 0);
        }
        set_last_error(ERROR_ALREADY_EXISTS);
        return handles::insert(object);
    }
    let object: Arc<dyn Object> = Arc::new(made);
    named.retain(|_, object| object.strong_count() > 0);
    named.insert(key, Arc::downgrade(&object));
    set_last_error(ERROR_SUCCESS);
    handles::insert(object)
}

/// Opens a named object. Returns 0 if there's none.
fn open_named<T: Object>(name: Option<String>, matches: impl Fn(&T) -> bool) -> usize {
    let Some(name) = name else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    let key = object_name(&name);
    let object = lock(&NAMED).get(&key).and_then(Weak::upgrade);
    let Some(object) = object else {
        return fail(ERROR_FILE_NOT_FOUND, 0);
    };
    let any: Arc<dyn Any + Send + Sync> = object.clone();
    match any.downcast_ref::<T>() {
        Some(typed) if matches(typed) => handles::insert(object),
        _ => fail(ERROR_INVALID_HANDLE, 0),
    }
}

unsafe extern "win64" fn CloseHandle(handle: usize) -> Bool {
    match handles::close(handle) {
        true => TRUE,
        false => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

unsafe extern "win64" fn NtClose(handle: usize) -> u32 {
    match handles::close(handle) {
        true => 0,
        false => 0xC000_0008, // STATUS_INVALID_HANDLE
    }
}

unsafe extern "win64" fn DuplicateHandle(
    _from_process: usize,
    handle: usize,
    _to_process: usize,
    copy: *mut usize,
    _access: u32,
    _inherit: Bool,
    options: u32,
) -> Bool {
    const DUPLICATE_CLOSE_SOURCE: u32 = 1;
    let Some(object) = handles::get(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    unsafe { set(copy, handles::insert(object)) };
    if options & DUPLICATE_CLOSE_SOURCE != 0 {
        handles::close(handle);
    }
    TRUE
}

unsafe extern "win64" fn SetHandleInformation(handle: usize, _mask: u32, _flags: u32) -> Bool {
    match handles::get(handle) {
        Some(_) => TRUE,
        None => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

unsafe extern "win64" fn GetHandleInformation(handle: usize, flags: *mut u32) -> Bool {
    match handles::get(handle) {
        Some(_) => {
            unsafe { set(flags, 0) };
            TRUE
        }
        None => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

unsafe extern "win64" fn SetHandleCount(count: u32) -> u32 {
    count
}

fn wait_handles(handles: &[usize], all: bool, timeout: u32) -> u32 {
    let result = handles::wait(handles, all, timeout);
    if result == handles::WAIT_FAILED {
        set_last_error(ERROR_INVALID_HANDLE);
    }
    result
}

unsafe extern "win64" fn WaitForSingleObject(handle: usize, timeout: u32) -> u32 {
    wait_handles(&[handle], false, timeout)
}

unsafe extern "win64" fn WaitForSingleObjectEx(handle: usize, timeout: u32, _alert: Bool) -> u32 {
    wait_handles(&[handle], false, timeout)
}

unsafe extern "win64" fn WaitForMultipleObjects(
    count: u32,
    list: *const usize,
    all: Bool,
    timeout: u32,
) -> u32 {
    if list.is_null() || count == 0 || count > 64 {
        return fail(ERROR_INVALID_PARAMETER, handles::WAIT_FAILED);
    }
    let list = unsafe { slice::from_raw_parts(list, count as usize) };
    wait_handles(list, all != 0, timeout)
}

unsafe extern "win64" fn WaitForMultipleObjectsEx(
    count: u32,
    list: *const usize,
    all: Bool,
    timeout: u32,
    _alert: Bool,
) -> u32 {
    unsafe { WaitForMultipleObjects(count, list, all, timeout) }
}

unsafe extern "win64" fn SignalObjectAndWait(
    signal: usize,
    wait: usize,
    timeout: u32,
    _alert: Bool,
) -> u32 {
    let signalled = unsafe {
        SetEvent(signal) != 0
            || ReleaseMutex(signal) != 0
            || ReleaseSemaphore(signal, 1, ptr::null_mut()) != 0
    };
    if !signalled {
        return handles::WAIT_FAILED;
    }
    wait_handles(&[wait], false, timeout)
}

// ---- Events, mutexes, semaphores and timers ----

fn new_sync(signal: Signal) -> impl FnOnce() -> SyncObject {
    || SyncObject(Waitable::new(signal))
}

unsafe extern "win64" fn CreateEventA(_: usize, manual: Bool, set: Bool, name: *const u8) -> usize {
    let name = unsafe { ansi(name) };
    create_named(
        name,
        new_sync(Signal::Event {
            manual: manual != 0,
            set: set != 0,
        }),
    )
}

unsafe extern "win64" fn CreateEventW(
    _: usize,
    manual: Bool,
    set: Bool,
    name: *const u16,
) -> usize {
    let name = unsafe { wide(name) };
    create_named(
        name,
        new_sync(Signal::Event {
            manual: manual != 0,
            set: set != 0,
        }),
    )
}

const CREATE_EVENT_MANUAL_RESET: u32 = 1;
const CREATE_EVENT_INITIAL_SET: u32 = 2;

unsafe extern "win64" fn CreateEventExA(_: usize, name: *const u8, flags: u32, _: u32) -> usize {
    let manual = flags & CREATE_EVENT_MANUAL_RESET != 0;
    let set = flags & CREATE_EVENT_INITIAL_SET != 0;
    create_named(
        unsafe { ansi(name) },
        new_sync(Signal::Event { manual, set }),
    )
}

unsafe extern "win64" fn CreateEventExW(_: usize, name: *const u16, flags: u32, _: u32) -> usize {
    let manual = flags & CREATE_EVENT_MANUAL_RESET != 0;
    let set = flags & CREATE_EVENT_INITIAL_SET != 0;
    create_named(
        unsafe { wide(name) },
        new_sync(Signal::Event { manual, set }),
    )
}

fn is_kind(object: &SyncObject, kind: fn(&Signal) -> bool) -> bool {
    object.0.read(|signal| kind(signal))
}

unsafe extern "win64" fn OpenEventA(_access: u32, _inherit: Bool, name: *const u8) -> usize {
    open_named(unsafe { ansi(name) }, |o| {
        is_kind(o, |s| matches!(s, Signal::Event { .. }))
    })
}

unsafe extern "win64" fn OpenEventW(_access: u32, _inherit: Bool, name: *const u16) -> usize {
    open_named(unsafe { wide(name) }, |o| {
        is_kind(o, |s| matches!(s, Signal::Event { .. }))
    })
}

unsafe extern "win64" fn SetEvent(event: usize) -> Bool {
    match handles::set_event(event) {
        true => TRUE,
        false => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

unsafe extern "win64" fn ResetEvent(event: usize) -> Bool {
    match handles::reset_event(event) {
        true => TRUE,
        false => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

/// Wakes the threads waiting for an event, or one of them for an
/// auto-reset event, and leaves it reset.
unsafe extern "win64" fn PulseEvent(event: usize) -> Bool {
    match handles::pulse_event(event) {
        true => TRUE,
        false => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

fn new_mutex(owned: bool) -> Signal {
    Signal::Mutex {
        owner: if owned { thread_key() } else { 0 },
        count: owned as u32,
        abandoned: false,
    }
}

/// Makes or opens a mutex. One this thread made owned is noted, so it's
/// abandoned if the thread ends with it.
fn create_mutex(name: Option<String>, owned: bool) -> usize {
    let handle = create_named(name, new_sync(new_mutex(owned)));
    if owned
        && let Some(object) = handles::get(handle)
        && let Some(waitable) = object.waitable()
        && waitable
            .read(|signal| matches!(signal, Signal::Mutex { owner, .. } if *owner == thread_key()))
    {
        handles::note_owned(object);
    }
    handle
}

unsafe extern "win64" fn CreateMutexA(_: usize, owned: Bool, name: *const u8) -> usize {
    create_mutex(unsafe { ansi(name) }, owned != 0)
}

unsafe extern "win64" fn CreateMutexW(_: usize, owned: Bool, name: *const u16) -> usize {
    create_mutex(unsafe { wide(name) }, owned != 0)
}

unsafe extern "win64" fn CreateMutexExW(_: usize, name: *const u16, flags: u32, _: u32) -> usize {
    create_mutex(unsafe { wide(name) }, flags & 1 != 0)
}

unsafe extern "win64" fn OpenMutexW(_access: u32, _inherit: Bool, name: *const u16) -> usize {
    open_named(unsafe { wide(name) }, |o| {
        is_kind(o, |s| matches!(s, Signal::Mutex { .. }))
    })
}

unsafe extern "win64" fn ReleaseMutex(mutex: usize) -> Bool {
    let Some(object) = handles::get_as::<SyncObject>(mutex) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    let me = thread_key();
    let released = object.0.change(|signal| match signal {
        Signal::Mutex { owner, count, .. } if *owner == me && *count > 0 => {
            *count -= 1;
            if *count == 0 {
                *owner = 0;
            }
            Ok(*count == 0)
        }
        Signal::Mutex { .. } => Err(ERROR_NOT_OWNER),
        _ => Err(ERROR_INVALID_HANDLE),
    });
    match released {
        Ok(free) => {
            if free {
                handles::note_released(&*object);
            }
            TRUE
        }
        Err(code) => fail(code, FALSE),
    }
}

fn new_semaphore(initial: i32, maximum: i32) -> Option<Signal> {
    (maximum > 0 && (0..=maximum).contains(&initial)).then_some(Signal::Semaphore {
        count: initial,
        maximum,
    })
}

unsafe extern "win64" fn CreateSemaphoreA(
    _: usize,
    initial: i32,
    maximum: i32,
    name: *const u8,
) -> usize {
    match new_semaphore(initial, maximum) {
        Some(signal) => create_named(unsafe { ansi(name) }, new_sync(signal)),
        None => fail(ERROR_INVALID_PARAMETER, 0),
    }
}

unsafe extern "win64" fn CreateSemaphoreW(
    _: usize,
    initial: i32,
    maximum: i32,
    name: *const u16,
) -> usize {
    match new_semaphore(initial, maximum) {
        Some(signal) => create_named(unsafe { wide(name) }, new_sync(signal)),
        None => fail(ERROR_INVALID_PARAMETER, 0),
    }
}

unsafe extern "win64" fn CreateSemaphoreExA(
    attributes: usize,
    initial: i32,
    maximum: i32,
    name: *const u8,
    _flags: u32,
    _access: u32,
) -> usize {
    unsafe { CreateSemaphoreA(attributes, initial, maximum, name) }
}

unsafe extern "win64" fn CreateSemaphoreExW(
    attributes: usize,
    initial: i32,
    maximum: i32,
    name: *const u16,
    _flags: u32,
    _access: u32,
) -> usize {
    unsafe { CreateSemaphoreW(attributes, initial, maximum, name) }
}

unsafe extern "win64" fn OpenSemaphoreW(_access: u32, _inherit: Bool, name: *const u16) -> usize {
    open_named(unsafe { wide(name) }, |o| {
        is_kind(o, |s| matches!(s, Signal::Semaphore { .. }))
    })
}

unsafe extern "win64" fn ReleaseSemaphore(semaphore: usize, add: i32, previous: *mut i32) -> Bool {
    let Some(object) = handles::get_as::<SyncObject>(semaphore) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    let released = object.0.change(|signal| match signal {
        Signal::Semaphore { count, maximum } => match count.checked_add(add) {
            Some(new) if add > 0 && new <= *maximum => {
                let old = *count;
                *count = new;
                Ok(old)
            }
            _ if add <= 0 => Err(ERROR_INVALID_PARAMETER),
            _ => Err(ERROR_TOO_MANY_POSTS),
        },
        _ => Err(ERROR_INVALID_HANDLE),
    });
    match released {
        Ok(old) => {
            unsafe { set(previous, old) };
            TRUE
        }
        Err(code) => fail(code, FALSE),
    }
}

fn new_timer(manual: bool) -> Signal {
    Signal::Timer {
        manual,
        set: false,
        due: None,
        period: Duration::ZERO,
    }
}

unsafe extern "win64" fn CreateWaitableTimerA(_: usize, manual: Bool, name: *const u8) -> usize {
    create_named(unsafe { ansi(name) }, new_sync(new_timer(manual != 0)))
}

unsafe extern "win64" fn CreateWaitableTimerW(_: usize, manual: Bool, name: *const u16) -> usize {
    create_named(unsafe { wide(name) }, new_sync(new_timer(manual != 0)))
}

unsafe extern "win64" fn CreateWaitableTimerExW(
    _: usize,
    name: *const u16,
    flags: u32,
    _: u32,
) -> usize {
    create_named(unsafe { wide(name) }, new_sync(new_timer(flags & 1 != 0)))
}

unsafe extern "win64" fn SetWaitableTimer(
    timer: usize,
    due: *const i64,
    period_ms: i32,
    routine: usize,
    _argument: usize,
    _resume: Bool,
) -> Bool {
    let Some(object) = handles::get_as::<SyncObject>(timer) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    if due.is_null() || period_ms < 0 {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    if routine != 0 {
        crate::log!("SetWaitableTimer: completion routines aren't called");
    }
    // Negative times are from now, and positive ones are FILETIMEs.
    let due = unsafe { due.read_unaligned() };
    let wait = match due {
        ..0 => due.unsigned_abs() * 100,
        _ => (due as u64).saturating_sub(file_time_now()) * 100,
    };
    let at = Instant::now() + Duration::from_nanos(wait);
    let every = Duration::from_millis(period_ms as u64);
    let changed = object
        .0
        .change(|signal| handles::set_timer(signal, at, every));
    match changed {
        true => TRUE,
        false => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

unsafe extern "win64" fn CancelWaitableTimer(timer: usize) -> Bool {
    let Some(object) = handles::get_as::<SyncObject>(timer) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    object.0.change(handles::cancel_timer);
    TRUE
}

// ---- Locks in the game's memory ----

/// Threads waiting for something at an address, like a futex. Addresses
/// share buckets, so waking one wakes others in the same bucket too, which
/// is fine because waiters always look again.
struct Bucket {
    lock: Mutex<()>,
    wake: Condvar,
}

static BUCKETS: [Bucket; 256] = [const {
    Bucket {
        lock: Mutex::new(()),
        wake: Condvar::new(),
    }
}; 256];

fn bucket(address: usize) -> &'static Bucket {
    let hash = (address >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    &BUCKETS[hash >> 56]
}

/// Sleeps while `still` is true, until woken by [`unpark`] for the same
/// address or until `deadline`. Returns false if it timed out.
fn park(address: usize, still: impl Fn() -> bool, deadline: Option<Instant>) -> bool {
    let bucket = bucket(address);
    let mut locked = lock(&bucket.lock);
    // Other addresses share the bucket, so a wake may be someone else's.
    while still() {
        locked = match deadline {
            None => bucket
                .wake
                .wait(locked)
                .unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                bucket
                    .wake
                    .wait_timeout(locked, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
    }
    true
}

fn unpark(address: usize) {
    let bucket = bucket(address);
    let _locked = lock(&bucket.lock);
    bucket.wake.notify_all();
}

fn deadline(timeout_ms: u32) -> Option<Instant> {
    (timeout_ms != INFINITE).then(|| Instant::now() + Duration::from_millis(timeout_ms as u64))
}

/// A Windows CRITICAL_SECTION. It's in the game's memory, so this keeps its
/// own state in the fields: the owner's [`thread_key`] in `OwningThread`, and
/// how many threads wait in `LockSemaphore`, which nothing else reads.
#[repr(C)]
struct CriticalSection {
    debug_info: AtomicUsize,
    lock_count: AtomicI32,
    recursion: AtomicI32,
    owner: AtomicUsize,
    waiters: AtomicUsize,
    spin_count: AtomicUsize,
}

unsafe fn critical_section<'a>(address: *mut c_void) -> &'a CriticalSection {
    unsafe { &*(address as *const CriticalSection) }
}

unsafe extern "win64" fn InitializeCriticalSection(section: *mut c_void) {
    unsafe { InitializeCriticalSectionAndSpinCount(section, 0) };
}

unsafe extern "win64" fn InitializeCriticalSectionAndSpinCount(
    section: *mut c_void,
    spin: u32,
) -> Bool {
    unsafe {
        (section as *mut CriticalSection).write(CriticalSection {
            debug_info: AtomicUsize::new(usize::MAX),
            lock_count: AtomicI32::new(-1),
            recursion: AtomicI32::new(0),
            owner: AtomicUsize::new(0),
            waiters: AtomicUsize::new(0),
            spin_count: AtomicUsize::new((spin & 0x00ff_ffff) as usize),
        })
    };
    TRUE
}

unsafe extern "win64" fn InitializeCriticalSectionEx(
    section: *mut c_void,
    spin: u32,
    _flags: u32,
) -> Bool {
    unsafe { InitializeCriticalSectionAndSpinCount(section, spin) }
}

unsafe extern "win64" fn SetCriticalSectionSpinCount(section: *mut c_void, spin: u32) -> u32 {
    let section = unsafe { critical_section(section) };
    section.spin_count.swap(spin as usize, Ordering::Relaxed) as u32
}

unsafe extern "win64" fn DeleteCriticalSection(_section: *mut c_void) {}

impl CriticalSection {
    fn try_take(&self, me: usize) -> bool {
        if self.owner.load(Ordering::Relaxed) == me {
            self.recursion.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        let taken = self
            .owner
            .compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed);
        if taken.is_ok() {
            self.recursion.store(1, Ordering::Relaxed);
            self.lock_count.store(0, Ordering::Relaxed);
        }
        taken.is_ok()
    }
}

/// What a critical section's OwningThread holds for this thread: its
/// Windows thread ID, like Windows, or for a Mac thread without a Windows
/// environment, a number no Windows thread has. It never changes for a
/// thread, so a section entered before the thread got an ID can still be
/// left.
fn section_owner() -> usize {
    thread_local!(static OWNER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });
    OWNER.with(|owner| {
        if owner.get() == 0 {
            let id = loader::current_thread_id()
                .map_or(0x8000_0000 | thread_key() as usize, |id| id as usize);
            owner.set(id);
        }
        owner.get()
    })
}

unsafe extern "win64" fn EnterCriticalSection(address: *mut c_void) {
    let section = unsafe { critical_section(address) };
    let me = section_owner();
    let spins = section.spin_count.load(Ordering::Relaxed).min(4000);
    for _ in 0..=spins {
        if section.try_take(me) {
            return;
        }
        std::hint::spin_loop();
    }
    section.waiters.fetch_add(1, Ordering::SeqCst);
    while !section.try_take(me) {
        park(
            address as usize,
            || section.owner.load(Ordering::SeqCst) != 0,
            None,
        );
    }
    section.waiters.fetch_sub(1, Ordering::SeqCst);
}

unsafe extern "win64" fn TryEnterCriticalSection(address: *mut c_void) -> Bool {
    let section = unsafe { critical_section(address) };
    section.try_take(section_owner()) as Bool
}

unsafe extern "win64" fn LeaveCriticalSection(address: *mut c_void) {
    let section = unsafe { critical_section(address) };
    if section.owner.load(Ordering::Relaxed) != section_owner()
        || section.recursion.fetch_sub(1, Ordering::Relaxed) > 1
    {
        return;
    }
    section.lock_count.store(-1, Ordering::Relaxed);
    section.owner.store(0, Ordering::SeqCst);
    if section.waiters.load(Ordering::SeqCst) != 0 {
        unpark(address as usize);
    }
}

/// Leaves a critical section completely, and returns how many times this
/// thread had entered it.
unsafe fn leave_all(address: *mut c_void) -> i32 {
    let section = unsafe { critical_section(address) };
    let times = section.recursion.swap(1, Ordering::Relaxed);
    unsafe { LeaveCriticalSection(address) };
    times
}

unsafe fn enter_again(address: *mut c_void, times: i32) {
    unsafe { EnterCriticalSection(address) };
    let section = unsafe { critical_section(address) };
    section.recursion.store(times.max(1), Ordering::Relaxed);
}

/// A CONDITION_VARIABLE is one pointer, which this uses as a count of wakes.
unsafe fn condition<'a>(variable: *mut c_void) -> &'a AtomicUsize {
    unsafe { &*(variable as *const AtomicUsize) }
}

unsafe extern "win64" fn InitializeConditionVariable(variable: *mut c_void) {
    unsafe { condition(variable).store(0, Ordering::SeqCst) };
}

/// Sleeps until the condition variable is woken, after `unlock`. Returns
/// false if it timed out.
unsafe fn sleep_condition(variable: *mut c_void, timeout: u32, unlock: impl FnOnce()) -> bool {
    let counter = unsafe { condition(variable) };
    let seen = counter.load(Ordering::SeqCst);
    unlock();
    let deadline = deadline(timeout);
    park(
        variable as usize,
        || counter.load(Ordering::SeqCst) == seen,
        deadline,
    )
}

unsafe extern "win64" fn SleepConditionVariableCS(
    variable: *mut c_void,
    section: *mut c_void,
    timeout: u32,
) -> Bool {
    let mut times = 0;
    let woken = unsafe { sleep_condition(variable, timeout, || times = leave_all(section)) };
    unsafe { enter_again(section, times) };
    match woken {
        true => TRUE,
        false => fail(ERROR_TIMEOUT, FALSE),
    }
}

const CONDITION_VARIABLE_LOCKMODE_SHARED: u32 = 1;

unsafe extern "win64" fn SleepConditionVariableSRW(
    variable: *mut c_void,
    srw: *mut c_void,
    timeout: u32,
    flags: u32,
) -> Bool {
    let shared = flags & CONDITION_VARIABLE_LOCKMODE_SHARED != 0;
    let woken = unsafe {
        sleep_condition(variable, timeout, || match shared {
            true => ReleaseSRWLockShared(srw),
            false => ReleaseSRWLockExclusive(srw),
        })
    };
    unsafe {
        match shared {
            true => AcquireSRWLockShared(srw),
            false => AcquireSRWLockExclusive(srw),
        }
    }
    match woken {
        true => TRUE,
        false => fail(ERROR_TIMEOUT, FALSE),
    }
}

unsafe extern "win64" fn WakeConditionVariable(variable: *mut c_void) {
    unsafe { WakeAllConditionVariable(variable) }
}

unsafe extern "win64" fn WakeAllConditionVariable(variable: *mut c_void) {
    unsafe { condition(variable).fetch_add(1, Ordering::SeqCst) };
    unpark(variable as usize);
}

// An SRWLOCK is one pointer: bit 0 means a writer has it, bit 1 means
// threads are waiting, and the rest counts readers.
const SRW_WRITER: usize = 1;
const SRW_WAITING: usize = 2;
const SRW_READER: usize = 4;

unsafe fn srw<'a>(lock: *mut c_void) -> &'a AtomicUsize {
    unsafe { &*(lock as *const AtomicUsize) }
}

unsafe extern "win64" fn InitializeSRWLock(lock: *mut c_void) {
    unsafe { srw(lock).store(0, Ordering::SeqCst) };
}

/// Waits until `try_take` succeeds.
fn srw_wait(
    lock: *mut c_void,
    state: &AtomicUsize,
    try_take: impl Fn() -> bool,
    blocked: impl Fn(usize) -> bool,
) {
    while !try_take() {
        state.fetch_or(SRW_WAITING, Ordering::SeqCst);
        // Only sleep while the waiting bit is still set. A release that
        // cleared it may have woken everyone before this thread slept, and
        // the next release wouldn't wake it.
        park(
            lock as usize,
            || {
                let current = state.load(Ordering::SeqCst);
                current & SRW_WAITING != 0 && blocked(current)
            },
            None,
        );
    }
}

unsafe extern "win64" fn TryAcquireSRWLockExclusive(lock: *mut c_void) -> u8 {
    let state = unsafe { srw(lock) };
    let current = state.load(Ordering::Relaxed);
    let free = current & !SRW_WAITING == 0;
    (free
        && state
            .compare_exchange(
                current,
                current | SRW_WRITER,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()) as u8
}

unsafe extern "win64" fn TryAcquireSRWLockShared(lock: *mut c_void) -> u8 {
    let state = unsafe { srw(lock) };
    let current = state.load(Ordering::Relaxed);
    (current & SRW_WRITER == 0
        && state
            .compare_exchange(
                current,
                current + SRW_READER,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()) as u8
}

unsafe extern "win64" fn AcquireSRWLockExclusive(lock: *mut c_void) {
    let state = unsafe { srw(lock) };
    srw_wait(
        lock,
        state,
        || unsafe { TryAcquireSRWLockExclusive(lock) } != 0,
        |current| current & !SRW_WAITING != 0,
    );
}

unsafe extern "win64" fn AcquireSRWLockShared(lock: *mut c_void) {
    let state = unsafe { srw(lock) };
    srw_wait(
        lock,
        state,
        || unsafe { TryAcquireSRWLockShared(lock) } != 0,
        |current| current & SRW_WRITER != 0,
    );
}

unsafe extern "win64" fn ReleaseSRWLockExclusive(lock: *mut c_void) {
    let state = unsafe { srw(lock) };
    let old = state.fetch_and(!(SRW_WRITER | SRW_WAITING), Ordering::SeqCst);
    if old & SRW_WAITING != 0 {
        unpark(lock as usize);
    }
}

unsafe extern "win64" fn ReleaseSRWLockShared(lock: *mut c_void) {
    let state = unsafe { srw(lock) };
    let old = state.fetch_sub(SRW_READER, Ordering::SeqCst);
    if old & !SRW_WAITING == SRW_READER && old & SRW_WAITING != 0 {
        state.fetch_and(!SRW_WAITING, Ordering::SeqCst);
        unpark(lock as usize);
    }
}

/// An INIT_ONCE is one pointer. Its low two bits are 0 at first, 1 while
/// running and 2 when done. Once done, the rest is the context the function
/// gave, which every later call gets back.
const INIT_ONCE_RUNNING: usize = 1;
const INIT_ONCE_DONE: usize = 2;
const INIT_ONCE_STATE: usize = 3;

unsafe extern "win64" fn InitOnceExecuteOnce(
    once: *mut c_void,
    function: usize,
    parameter: usize,
    context: *mut usize,
) -> Bool {
    let state = unsafe { &*(once as *const AtomicUsize) };
    loop {
        match state.compare_exchange(0, INIT_ONCE_RUNNING, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => break,
            Err(value) if value & INIT_ONCE_STATE == INIT_ONCE_DONE => {
                unsafe { set(context, value & !INIT_ONCE_STATE) };
                return TRUE;
            }
            Err(_) => {
                park(
                    once as usize,
                    || state.load(Ordering::Acquire) == INIT_ONCE_RUNNING,
                    None,
                );
            }
        }
    }
    type InitFunction = unsafe extern "win64" fn(*mut c_void, usize, *mut usize) -> Bool;
    // SAFETY: the game gives a PINIT_ONCE_FN.
    let function: InitFunction = unsafe { std::mem::transmute(function) };
    let done = unsafe { function(once, parameter, context) } != 0;
    let made = match context.is_null() {
        true => 0,
        false => (unsafe { context.read_unaligned() }) & !INIT_ONCE_STATE,
    };
    state.store(
        if done { made | INIT_ONCE_DONE } else { 0 },
        Ordering::Release,
    );
    unpark(once as usize);
    match done {
        true => TRUE,
        false => FALSE,
    }
}

/// SLIST_HEADERs have the depth and a count in their first half, and the
/// first entry in the second. One lock is simpler than 16-byte atomics, and
/// fast enough for how little the game uses them.
static SLISTS: Mutex<()> = Mutex::new(());

unsafe extern "win64" fn InitializeSListHead(head: *mut u64) {
    unsafe {
        head.write(0);
        head.add(1).write(1);
    }
}

unsafe extern "win64" fn InterlockedPushEntrySList(head: *mut u64, entry: *mut usize) -> usize {
    let _locked = lock(&SLISTS);
    unsafe {
        let first = (*head.add(1) & !0xf) as usize;
        *entry = first;
        let depth = (*head & 0xffff) + 1;
        let sequence = ((*head >> 16) + 1) << 16;
        *head = sequence | (depth & 0xffff);
        *head.add(1) = entry as u64 | 1;
        first
    }
}

unsafe extern "win64" fn InterlockedPopEntrySList(head: *mut u64) -> usize {
    let _locked = lock(&SLISTS);
    unsafe {
        let first = (*head.add(1) & !0xf) as usize;
        if first == 0 {
            return 0;
        }
        let next = *(first as *const usize);
        let depth = (*head & 0xffff).saturating_sub(1);
        let sequence = ((*head >> 16) + 1) << 16;
        *head = sequence | depth;
        *head.add(1) = next as u64 | 1;
        first
    }
}

unsafe extern "win64" fn InterlockedFlushSList(head: *mut u64) -> usize {
    let _locked = lock(&SLISTS);
    unsafe {
        let first = (*head.add(1) & !0xf) as usize;
        *head &= !0xffff;
        *head.add(1) = 1;
        first
    }
}

unsafe extern "win64" fn QueryDepthSList(head: *const u64) -> u16 {
    let _locked = lock(&SLISTS);
    unsafe { (*head & 0xffff) as u16 }
}

/// Windows mixes pointers with a secret here. Nothing in the game depends on
/// the result looking different, and leaving them alone is safest.
unsafe extern "win64" fn EncodePointer(pointer: usize) -> usize {
    pointer
}

unsafe extern "win64" fn DecodePointer(pointer: usize) -> usize {
    pointer
}

// ---- Threads ----

/// A Windows thread. Waiting for it waits until it ends.
pub struct Thread {
    id: AtomicU32,
    ended: Waitable,
    exit_code: AtomicU32,
    /// Its Mach thread, for suspending it and reading its registers.
    mach: AtomicU32,
    control: Mutex<ThreadControl>,
    changed: Condvar,
    priority: AtomicI32,
}

struct ThreadControl {
    suspended: u32,
    /// Whether macOS has it suspended for us, which only changes with the
    /// lock held so suspending and resuming can't race.
    mach_suspended: bool,
    /// Whether it has started running the game's code.
    started: bool,
    /// Whether `CreateThread` has finished setting it up.
    ready: bool,
}

impl Object for Thread {
    fn waitable(&self) -> Option<&Waitable> {
        Some(&self.ended)
    }
}

const STILL_ACTIVE: u32 = 259;

impl Thread {
    fn new(id: u32, suspended: bool, started: bool) -> Thread {
        Thread {
            id: AtomicU32::new(id),
            ended: Waitable::new(Signal::Ended(false)),
            exit_code: AtomicU32::new(STILL_ACTIVE),
            mach: AtomicU32::new(0),
            control: Mutex::new(ThreadControl {
                suspended: suspended as u32,
                mach_suspended: false,
                started,
                ready: started,
            }),
            changed: Condvar::new(),
            priority: AtomicI32::new(0),
        }
    }

    /// The Windows thread ID.
    pub fn id(&self) -> u32 {
        self.id.load(Ordering::Relaxed)
    }

    fn end(&self, code: u32) {
        self.exit_code.store(code, Ordering::SeqCst);
        self.ended.change(|signal| *signal = Signal::Ended(true));
    }
}

/// The threads that are running, by Windows ID.
static THREADS: LazyLock<Mutex<BTreeMap<u32, Arc<Thread>>>> = LazyLock::new(Default::default);

fn mach_thread_self() -> u32 {
    // SAFETY: these take no pointers.
    unsafe { mac::pthread_mach_thread_np(mac::pthread_self()) }
}

/// The object for the thread this runs on, which `GetCurrentThread()` stands
/// for. Threads that `CreateThread` didn't start, such as the game's first
/// one, get one the first time they ask.
fn current_thread() -> Arc<dyn Object> {
    let id = loader::thread_id();
    let mut threads = lock(&THREADS);
    let thread = threads.entry(id).or_insert_with(|| {
        let thread = Thread::new(id, false, true);
        thread.mach.store(mach_thread_self(), Ordering::Relaxed);
        Arc::new(thread)
    });
    thread.clone()
}

/// Tells the thread's handles that it ended with `code`, so the threads
/// waiting for it wake. The loader calls this for every Windows thread,
/// including the game's first one, which `CreateThread` didn't start.
pub fn thread_ended(id: u32, code: u32) {
    // It runs on the thread that ended, which may stay alive on macOS, so its
    // mutexes are abandoned before anyone waiting for it wakes.
    handles::abandon_owned();
    let ended = lock(&THREADS).remove(&id);
    if let Some(thread) = ended {
        thread.end(code);
    }
}

fn thread(handle: usize) -> Option<Arc<Thread>> {
    handles::get_as::<Thread>(handle)
}

/// What `CreateThread` passes to [`thread_start`].
struct Start {
    start: usize,
    parameter: usize,
    thread: Arc<Thread>,
}

/// Where every thread from `CreateThread` starts. It waits until it's set up
/// and not suspended, then runs the game's function.
unsafe extern "win64" fn thread_start(start: usize) -> u32 {
    // SAFETY: `CreateThread` passes a boxed `Start`.
    let Start {
        start,
        parameter,
        thread,
    } = *unsafe { Box::from_raw(start as *mut Start) };
    thread.mach.store(mach_thread_self(), Ordering::Relaxed);
    let mut control = lock(&thread.control);
    while control.suspended > 0 || !control.ready {
        control = thread
            .changed
            .wait(control)
            .unwrap_or_else(PoisonError::into_inner);
    }
    control.started = true;
    drop(control);
    drop(thread);
    // SAFETY: the game gave a LPTHREAD_START_ROUTINE.
    unsafe { super::loader::call_thread_start(start, parameter) }
}

const CREATE_SUSPENDED: u32 = 4;

unsafe extern "win64" fn CreateThread(
    _attributes: usize,
    stack_size: usize,
    start: usize,
    parameter: usize,
    flags: u32,
    id: *mut u32,
) -> usize {
    if start == 0 {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    let thread = Arc::new(Thread::new(0, flags & CREATE_SUSPENDED != 0, false));
    let boxed = Box::into_raw(Box::new(Start {
        start,
        parameter,
        thread: thread.clone(),
    }));
    let (thread_id, join) = match loader::new_thread(
        thread_start as *const () as usize,
        boxed as usize,
        stack_size,
    ) {
        Ok(started) => started,
        Err(error) => {
            // SAFETY: the thread didn't start, so nothing else has it.
            drop(unsafe { Box::from_raw(boxed) });
            crate::log!("CreateThread: {error}");
            return fail(ERROR_NOT_ENOUGH_MEMORY, 0);
        }
    };
    thread.id.store(thread_id, Ordering::Relaxed);
    lock(&THREADS).insert(thread_id, thread.clone());
    let ended = thread.clone();
    // Something has to notice when it ends, even if it calls ExitThread.
    let watcher = std::thread::Builder::new()
        .name(format!("watch {thread_id}"))
        .stack_size(64 << 10);
    let watched = watcher.spawn(move || {
        let code = join.join().unwrap_or(ERROR_GEN_FAILURE);
        ended.end(code);
        lock(&THREADS).remove(&ended.id());
    });
    if let Err(error) = watched {
        crate::log!("CreateThread: can't watch thread {thread_id}: {error}");
    }
    lock(&thread.control).ready = true;
    thread.changed.notify_all();
    unsafe { set(id, thread_id) };
    handles::insert(thread)
}

unsafe extern "win64" fn GetCurrentThread() -> usize {
    handles::CURRENT_THREAD
}

unsafe extern "win64" fn GetCurrentThreadId() -> u32 {
    loader::thread_id()
}

unsafe extern "win64" fn GetThreadId(handle: usize) -> u32 {
    match thread(handle) {
        Some(thread) => thread.id(),
        None => fail(ERROR_INVALID_HANDLE, 0),
    }
}

unsafe extern "win64" fn OpenThread(_access: u32, _inherit: Bool, id: u32) -> usize {
    let found = lock(&THREADS).get(&id).cloned();
    match found {
        Some(thread) => handles::insert(thread),
        None if id == loader::thread_id() => handles::insert(current_thread()),
        None => fail(ERROR_INVALID_PARAMETER, 0),
    }
}

unsafe extern "win64" fn GetExitCodeThread(handle: usize, code: *mut u32) -> Bool {
    match thread(handle) {
        Some(thread) => {
            unsafe { set(code, thread.exit_code.load(Ordering::SeqCst)) };
            TRUE
        }
        None => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

/// The most times a thread can be suspended.
const MAXIMUM_SUSPEND_COUNT: u32 = 127;

unsafe extern "win64" fn SuspendThread(handle: usize) -> u32 {
    let Some(thread) = thread(handle) else {
        return fail(ERROR_INVALID_HANDLE, u32::MAX);
    };
    let mut control = lock(&thread.control);
    let previous = control.suspended;
    if previous >= MAXIMUM_SUSPEND_COUNT {
        return fail(ERROR_INVALID_PARAMETER, u32::MAX);
    }
    control.suspended += 1;
    if previous != 0 || !control.started {
        return previous;
    }
    let port = thread.mach.load(Ordering::Relaxed);
    if port == mach_thread_self() {
        // A thread suspending itself sleeps until it's resumed. macOS can't
        // suspend it with the lock held, because then nobody could resume it.
        while control.suspended > 0 {
            control = thread
                .changed
                .wait(control)
                .unwrap_or_else(PoisonError::into_inner);
        }
        return previous;
    }
    // With the lock held, so ResumeThread can't run before this.
    // SAFETY: the port is a thread of this process.
    if unsafe { mac::thread_suspend(port) } == 0 {
        control.mach_suspended = true;
    }
    previous
}

unsafe extern "win64" fn ResumeThread(handle: usize) -> u32 {
    let Some(thread) = thread(handle) else {
        return fail(ERROR_INVALID_HANDLE, u32::MAX);
    };
    let mut control = lock(&thread.control);
    let previous = control.suspended;
    if previous > 0 {
        control.suspended -= 1;
        if control.suspended == 0 {
            if control.mach_suspended {
                control.mach_suspended = false;
                // SAFETY: the port is a thread of this process.
                unsafe { mac::thread_resume(thread.mach.load(Ordering::Relaxed)) };
            }
            // A thread that hasn't started, or that suspended itself.
            thread.changed.notify_all();
        }
    }
    previous
}

// What CONTEXT_FULL and the others ask for, without the CONTEXT_AMD64 bit.
const CONTEXT_CONTROL: u32 = 1;
const CONTEXT_INTEGER: u32 = 2;
const CONTEXT_SEGMENTS: u32 = 4;
const CONTEXT_FLOATING_POINT: u32 = 8;

/// Where each of macOS's x86_thread_state64 registers goes in a Windows
/// CONTEXT: rax, rbx, rcx, rdx, rdi, rsi, rbp, rsp, r8 to r15, and rip.
const CONTEXT_REGISTERS: [(usize, usize); 17] = [
    (0, 120),
    (1, 144),
    (2, 128),
    (3, 136),
    (4, 176),
    (5, 168),
    (6, 160),
    (7, 152),
    (8, 184),
    (9, 192),
    (10, 200),
    (11, 208),
    (12, 216),
    (13, 224),
    (14, 232),
    (15, 240),
    (16, 248),
];

/// Copies registers between a Mach thread and a Windows CONTEXT. `to_context`
/// says which way.
unsafe fn thread_context(handle: usize, context: usize, to_context: bool) -> Bool {
    let Some(thread) = thread(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    let port = thread.mach.load(Ordering::Relaxed);
    if port == 0 || context == 0 || port == mach_thread_self() {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    let flags = unsafe { read_at::<u32>(context, 48) };
    let mut state = [0u64; 21];
    let mut count = mac::THREAD_STATE_COUNT;
    // SAFETY: `state` is an x86_thread_state64_t.
    let got = unsafe {
        mac::thread_get_state(
            port,
            mac::THREAD_STATE,
            state.as_mut_ptr().cast(),
            &mut count,
        )
    };
    if got != 0 {
        return fail(ERROR_ACCESS_DENIED, FALSE);
    }
    let mut float = [0u32; mac::FLOAT_STATE_COUNT as usize];
    let mut float_count = mac::FLOAT_STATE_COUNT;
    let has_float = flags & CONTEXT_FLOATING_POINT != 0
        // SAFETY: `float` is an x86_float_state64_t.
        && unsafe { mac::thread_get_state(port, mac::FLOAT_STATE, float.as_mut_ptr(), &mut float_count) } == 0;
    // The FXSAVE area starts 8 bytes into x86_float_state64_t.
    let fxsave = float.as_mut_ptr() as usize + 8;
    unsafe {
        for &(mac_index, offset) in &CONTEXT_REGISTERS {
            let wanted = match mac_index {
                7 | 16 => flags & CONTEXT_CONTROL != 0,
                _ => flags & CONTEXT_INTEGER != 0,
            };
            match (wanted, to_context) {
                (true, true) => write_at(context, offset, state[mac_index]),
                (true, false) => state[mac_index] = read_at(context, offset),
                _ => {}
            }
        }
        if flags & CONTEXT_CONTROL != 0 {
            match to_context {
                true => {
                    write_at(context, 68, state[17] as u32);
                    write_at(context, 56, 0x33u16);
                    write_at(context, 66, 0x2bu16);
                }
                false => state[17] = read_at::<u32>(context, 68) as u64,
            }
        }
        if flags & CONTEXT_SEGMENTS != 0 && to_context {
            for offset in [58, 60, 62, 64] {
                write_at(context, offset, 0x2bu16);
            }
        }
        if has_float {
            match to_context {
                true => {
                    ptr::copy_nonoverlapping(fxsave as *const u8, (context + 256) as *mut u8, 512);
                    write_at(context, 52, read_at::<u32>(fxsave, 24));
                }
                false => {
                    ptr::copy_nonoverlapping((context + 256) as *const u8, fxsave as *mut u8, 512)
                }
            }
        }
        if !to_context {
            // SAFETY: both are the right sizes.
            let failed =
                mac::thread_set_state(port, mac::THREAD_STATE, state.as_ptr().cast(), count) != 0
                    || (has_float
                        && mac::thread_set_state(
                            port,
                            mac::FLOAT_STATE,
                            float.as_ptr(),
                            float_count,
                        ) != 0);
            if failed {
                return fail(ERROR_ACCESS_DENIED, FALSE);
            }
        }
    }
    TRUE
}

unsafe extern "win64" fn GetThreadContext(handle: usize, context: usize) -> Bool {
    unsafe { thread_context(handle, context, true) }
}

unsafe extern "win64" fn SetThreadContext(handle: usize, context: usize) -> Bool {
    unsafe { thread_context(handle, context, false) }
}

const THREAD_PRIORITY_ERROR_RETURN: i32 = 0x7fff_ffff;

unsafe extern "win64" fn GetThreadPriority(handle: usize) -> i32 {
    match thread(handle) {
        Some(thread) => thread.priority.load(Ordering::Relaxed),
        None => fail(ERROR_INVALID_HANDLE, THREAD_PRIORITY_ERROR_RETURN),
    }
}

/// macOS decides how important threads are, so this only remembers it.
unsafe extern "win64" fn SetThreadPriority(handle: usize, priority: i32) -> Bool {
    match thread(handle) {
        Some(thread) => {
            thread.priority.store(priority, Ordering::Relaxed);
            TRUE
        }
        None => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

/// The processors as a Windows mask. macOS doesn't let programs choose them.
fn processor_mask() -> usize {
    match processors() {
        64.. => usize::MAX,
        count => (1 << count) - 1,
    }
}

fn processors() -> u32 {
    std::thread::available_parallelism().map_or(1, |count| count.get().min(64) as u32)
}

unsafe extern "win64" fn SetThreadAffinityMask(handle: usize, mask: usize) -> usize {
    if thread(handle).is_none() {
        return fail(ERROR_INVALID_HANDLE, 0);
    }
    match mask & processor_mask() {
        0 => fail(ERROR_INVALID_PARAMETER, 0),
        _ => processor_mask(),
    }
}

unsafe extern "win64" fn SetThreadIdealProcessor(handle: usize, processor: u32) -> u32 {
    if thread(handle).is_none() {
        return fail(ERROR_INVALID_HANDLE, u32::MAX);
    }
    match processor {
        // MAXIMUM_PROCESSORS asks for the current one.
        0..64 => 0,
        _ => fail(ERROR_INVALID_PARAMETER, u32::MAX),
    }
}

unsafe extern "win64" fn SetThreadStackGuarantee(size: *mut u32) -> Bool {
    unsafe { set(size, 0) };
    TRUE
}

/// Any number below the processor count is right for code that uses it to
/// spread work out.
unsafe extern "win64" fn GetCurrentProcessorNumber() -> u32 {
    thread_key() % processors()
}

unsafe extern "win64" fn Sleep(ms: u32) {
    match ms {
        0 => unsafe {
            mac::sched_yield();
        },
        INFINITE => loop {
            std::thread::park();
        },
        _ => std::thread::sleep(Duration::from_millis(ms as u64)),
    }
}

unsafe extern "win64" fn SleepEx(ms: u32, _alertable: Bool) -> u32 {
    unsafe { Sleep(ms) };
    0
}

unsafe extern "win64" fn SwitchToThread() -> Bool {
    unsafe { mac::sched_yield() };
    TRUE
}

// ---- Processes ----

/// A process. Waiting for it waits until it ends.
struct Process {
    pid: i32,
    ended: Waitable,
}

impl Object for Process {
    fn waitable(&self) -> Option<&Waitable> {
        Some(&self.ended)
    }
}

impl Process {
    fn running(&self) -> bool {
        self.ended
            .read(|signal| matches!(signal, Signal::Ended(false)))
    }
}

fn pid() -> i32 {
    // SAFETY: getpid takes nothing.
    unsafe { mac::getpid() }
}

static THIS_PROCESS: LazyLock<Arc<Process>> = LazyLock::new(|| {
    Arc::new(Process {
        pid: pid(),
        ended: Waitable::new(Signal::Ended(false)),
    })
});

/// The object that `GetCurrentProcess()` stands for.
fn current_process() -> Arc<dyn Object> {
    THIS_PROCESS.clone()
}

fn process(handle: usize) -> Option<Arc<Process>> {
    handles::get_as::<Process>(handle)
}

unsafe extern "win64" fn GetCurrentProcess() -> usize {
    handles::CURRENT_PROCESS
}

unsafe extern "win64" fn GetCurrentProcessId() -> u32 {
    pid() as u32
}

/// Whether a Mac process is running.
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe {
        mac::kill(pid, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(mac::EPERM)
    }
}

unsafe extern "win64" fn OpenProcess(_access: u32, _inherit: Bool, id: u32) -> usize {
    let id = id as i32;
    if id == pid() {
        return handles::insert(THIS_PROCESS.clone());
    }
    if id <= 0 || !alive(id) {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    let process = Arc::new(Process {
        pid: id,
        ended: Waitable::new(Signal::Ended(false)),
    });
    // Look now and then for it ending, until nothing has it open.
    let watched = Arc::downgrade(&process);
    let _ = std::thread::Builder::new()
        .stack_size(64 << 10)
        .spawn(move || {
            while let Some(process) = watched.upgrade() {
                if !alive(process.pid) {
                    process.ended.change(|signal| *signal = Signal::Ended(true));
                    return;
                }
                drop(process);
                std::thread::sleep(Duration::from_millis(250));
            }
        });
    handles::insert(process)
}

unsafe extern "win64" fn GetExitCodeProcess(handle: usize, code: *mut u32) -> Bool {
    let Some(process) = process(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    let running = process.running() && alive(process.pid);
    unsafe { set(code, if running { STILL_ACTIVE } else { 0 }) };
    TRUE
}

unsafe extern "win64" fn TerminateProcess(handle: usize, code: u32) -> Bool {
    let Some(process) = process(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    if process.pid == pid() {
        crate::log!("TerminateProcess: the game stopped itself with code {code:#x}");
        std::process::exit(code as i32);
    }
    // SAFETY: kill takes no pointers.
    match unsafe { mac::kill(process.pid, mac::SIGKILL) } {
        0 => TRUE,
        _ => fail(ERROR_ACCESS_DENIED, FALSE),
    }
}

unsafe extern "win64" fn CreateProcessA(
    application: *const u8,
    command_line: *const u8,
    _: usize,
    _: usize,
    _: Bool,
    _: u32,
    _: usize,
    _: *const u8,
    _: usize,
    _: usize,
) -> Bool {
    let (application, command_line) = unsafe { (ansi(application), ansi(command_line)) };
    crate::log!("CreateProcessA: can't start {application:?} {command_line:?}");
    fail(ERROR_NOT_SUPPORTED, FALSE)
}

unsafe extern "win64" fn CreateProcessW(
    application: *const u16,
    command_line: *const u16,
    _: usize,
    _: usize,
    _: Bool,
    _: u32,
    _: usize,
    _: *const u16,
    _: usize,
    _: usize,
) -> Bool {
    let (application, command_line) = unsafe { (wide(application), wide(command_line)) };
    crate::log!("CreateProcessW: can't start {application:?} {command_line:?}");
    fail(ERROR_NOT_SUPPORTED, FALSE)
}

unsafe extern "win64" fn GetProcessTimes(
    handle: usize,
    creation: *mut u64,
    exit: *mut u64,
    kernel: *mut u64,
    user: *mut u64,
) -> Bool {
    if process(handle).is_none_or(|process| process.pid != pid()) {
        return fail(ERROR_ACCESS_DENIED, FALSE);
    }
    let mut usage = [0i64; 18];
    // SAFETY: `usage` is the size of a struct rusage. RUSAGE_SELF is 0.
    unsafe { mac::getrusage(0, &mut usage) };
    // Each timeval is seconds then microseconds, which only uses 4 bytes.
    let ticks =
        |seconds: i64, micros: i64| (seconds * 10_000_000 + (micros & 0xffff_ffff) * 10) as u64;
    unsafe {
        set(creation, started());
        set(exit, 0);
        set(user, ticks(usage[0], usage[1]));
        set(kernel, ticks(usage[2], usage[3]));
    }
    TRUE
}

unsafe extern "win64" fn GetProcessAffinityMask(
    handle: usize,
    process_mask: *mut usize,
    system_mask: *mut usize,
) -> Bool {
    if process(handle).is_none() {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    }
    unsafe {
        set(process_mask, processor_mask());
        set(system_mask, processor_mask());
    }
    TRUE
}

unsafe extern "win64" fn SetProcessAffinityMask(handle: usize, mask: usize) -> Bool {
    match process(handle).is_some() && mask & processor_mask() != 0 {
        true => TRUE,
        false => fail(ERROR_INVALID_PARAMETER, FALSE),
    }
}

/// Copies memory without crashing if some of it isn't there. Returns how
/// much it copied.
fn copy_memory(from: usize, to: usize, size: usize) -> usize {
    let mut copied = 0u64;
    // SAFETY: Mach checks the addresses, and `to` is the caller's buffer.
    let failed = unsafe {
        mac::mach_vm_read_overwrite(
            mac::mach_task_self_,
            from as u64,
            size as u64,
            to as u64,
            &mut copied,
        )
    };
    if failed == 0 { copied as usize } else { 0 }
}

unsafe extern "win64" fn ReadProcessMemory(
    handle: usize,
    address: usize,
    buffer: usize,
    size: usize,
    read: *mut usize,
) -> Bool {
    if process(handle).is_none_or(|process| process.pid != pid()) {
        return fail(ERROR_ACCESS_DENIED, FALSE);
    }
    let copied = if size == 0 {
        0
    } else {
        copy_memory(address, buffer, size)
    };
    unsafe { set(read, copied) };
    match copied == size {
        true => TRUE,
        false => fail(ERROR_PARTIAL_COPY, FALSE),
    }
}

unsafe extern "win64" fn FlushInstructionCache(
    _process: usize,
    _address: usize,
    _size: usize,
) -> Bool {
    TRUE
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        kind: *mut c_void,
        level: u32,
        name: *mut c_void,
        id: *mut u32,
    ) -> c_int;
    fn IOPMAssertionRelease(id: u32) -> c_int;
}

const ES_SYSTEM_REQUIRED: u32 = 1;
const ES_DISPLAY_REQUIRED: u32 = 2;
const ES_CONTINUOUS: u32 = 0x8000_0000;

/// The game's last continuous setting, and the macOS assertions for it.
static AWAKE: Mutex<(u32, Vec<u32>)> = Mutex::new((ES_CONTINUOUS, Vec::new()));

/// Keeps the Mac and its display awake while the game asks, which it does
/// while it's played with a controller and nothing else stops sleep.
unsafe extern "win64" fn SetThreadExecutionState(flags: u32) -> u32 {
    let mut awake = lock(&AWAKE);
    let previous = awake.0;
    if flags & ES_CONTINUOUS == 0 {
        return previous;
    }
    for id in awake.1.drain(..) {
        // SAFETY: each one was made below.
        unsafe { IOPMAssertionRelease(id) };
    }
    awake.0 = flags;
    let kinds = [
        (ES_DISPLAY_REQUIRED, "PreventUserIdleDisplaySleep"),
        (ES_SYSTEM_REQUIRED, "PreventUserIdleSystemSleep"),
    ];
    for (flag, kind) in kinds {
        if flags & flag == 0 {
            continue;
        }
        let mut id = 0;
        // SAFETY: NSStrings are also CFStrings.
        let made = crate::objc::autoreleasepool(|| unsafe {
            let reason = crate::objc::string("Just Cause 3 is being played");
            IOPMAssertionCreateWithName(crate::objc::string(kind), 255, reason, &mut id)
        });
        if made == 0 {
            awake.1.push(id);
        }
    }
    previous
}

/// A snapshot from `CreateToolhelp32Snapshot`.
struct Snapshot {
    processes: Vec<(u32, u32, String)>,
    threads: Vec<(u32, i32)>,
    next_process: AtomicUsize,
    next_thread: AtomicUsize,
}

impl Object for Snapshot {}

/// The game's .exe file name.
fn exe_name() -> String {
    let exe = loader::module_handle(None).and_then(loader::module_path);
    exe.and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "JustCause3.exe".into())
}

unsafe extern "win64" fn CreateToolhelp32Snapshot(flags: u32, _process: u32) -> usize {
    const TH32CS_SNAPPROCESS: u32 = 2;
    const TH32CS_SNAPTHREAD: u32 = 4;
    let threads: Vec<(u32, i32)> = match flags & TH32CS_SNAPTHREAD {
        0 => Vec::new(),
        _ => lock(&THREADS)
            .values()
            .map(|thread| (thread.id(), thread.priority.load(Ordering::Relaxed)))
            .collect(),
    };
    // Only this process, because Windows programs can't see Mac ones.
    let processes = match flags & TH32CS_SNAPPROCESS {
        0 => Vec::new(),
        _ => vec![(pid() as u32, lock(&THREADS).len().max(1) as u32, exe_name())],
    };
    handles::insert(Arc::new(Snapshot {
        processes,
        threads,
        next_process: AtomicUsize::new(0),
        next_thread: AtomicUsize::new(0),
    }))
}

/// Fills in a PROCESSENTRY32 or PROCESSENTRY32W from a snapshot.
unsafe fn next_process(handle: usize, entry: usize, first: bool, wide_names: bool) -> Bool {
    let Some(snapshot) = handles::get_as::<Snapshot>(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    if first {
        snapshot.next_process.store(0, Ordering::Relaxed);
    }
    let size = if wide_names { 568 } else { 304 };
    if entry == 0 || unsafe { read_at::<u32>(entry, 0) } < size {
        return fail(ERROR_BAD_LENGTH, FALSE);
    }
    let index = snapshot.next_process.fetch_add(1, Ordering::Relaxed);
    let Some((id, threads, name)) = snapshot.processes.get(index) else {
        return fail(ERROR_NO_MORE_FILES, FALSE);
    };
    unsafe {
        ptr::write_bytes((entry + 4) as *mut u8, 0, size as usize - 4);
        write_at(entry, 8, *id);
        write_at(entry, 28, *threads);
        write_at(entry, 36, 8i32);
        match wide_names {
            true => put_cut(&to_wide(name), (entry + 44) as *mut u16, MAX_PATH),
            false => put_cut(&to_ansi(name), (entry + 44) as *mut u8, MAX_PATH),
        };
    }
    TRUE
}

unsafe extern "win64" fn Process32First(snapshot: usize, entry: usize) -> Bool {
    unsafe { next_process(snapshot, entry, true, false) }
}

unsafe extern "win64" fn Process32Next(snapshot: usize, entry: usize) -> Bool {
    unsafe { next_process(snapshot, entry, false, false) }
}

unsafe extern "win64" fn Process32FirstW(snapshot: usize, entry: usize) -> Bool {
    unsafe { next_process(snapshot, entry, true, true) }
}

unsafe extern "win64" fn Process32NextW(snapshot: usize, entry: usize) -> Bool {
    unsafe { next_process(snapshot, entry, false, true) }
}

/// Fills in a THREADENTRY32 from a snapshot.
unsafe fn next_thread(handle: usize, entry: usize, first: bool) -> Bool {
    let Some(snapshot) = handles::get_as::<Snapshot>(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    if first {
        snapshot.next_thread.store(0, Ordering::Relaxed);
    }
    if entry == 0 || unsafe { read_at::<u32>(entry, 0) } < 28 {
        return fail(ERROR_BAD_LENGTH, FALSE);
    }
    let index = snapshot.next_thread.fetch_add(1, Ordering::Relaxed);
    let Some(&(id, priority)) = snapshot.threads.get(index) else {
        return fail(ERROR_NO_MORE_FILES, FALSE);
    };
    unsafe {
        write_at(entry, 4, 0u32);
        write_at(entry, 8, id);
        write_at(entry, 12, pid() as u32);
        write_at(entry, 16, 8 + priority);
        write_at(entry, 20, 0i32);
        write_at(entry, 24, 0u32);
    }
    TRUE
}

unsafe extern "win64" fn Thread32First(snapshot: usize, entry: usize) -> Bool {
    unsafe { next_thread(snapshot, entry, true) }
}

unsafe extern "win64" fn Thread32Next(snapshot: usize, entry: usize) -> Bool {
    unsafe { next_thread(snapshot, entry, false) }
}

/// Fills in a STARTUPINFOA or STARTUPINFOW, which are the same size.
unsafe extern "win64" fn GetStartupInfoW(info: *mut u8) {
    unsafe {
        ptr::write_bytes(info, 0, 104);
        write_at(info as usize, 0, 104u32);
    }
}

unsafe extern "win64" fn GetStartupInfoA(info: *mut u8) {
    unsafe { GetStartupInfoW(info) }
}

static COMMAND_LINE: OnceLock<String> = OnceLock::new();

/// Sets the game's command line, such as `"S:\...\JustCause3.exe" /arg`.
/// It only works before the game first asks for it. Without it, the command
/// line is just the .exe's path.
pub fn set_command_line(line: &str) -> bool {
    COMMAND_LINE.set(line.to_string()).is_ok()
}

/// The game's command line: the one the loader started it with, or else
/// just the .exe's path.
pub fn command_line() -> &'static str {
    COMMAND_LINE.get_or_init(|| {
        if let Some(line) = loader::command_line() {
            return line;
        }
        let exe = loader::module_handle(None).and_then(loader::module_path);
        let exe = exe.map_or_else(
            || r"S:\JustCause3.exe".to_string(),
            |path| windows_path(&path),
        );
        format!("\"{exe}\"")
    })
}

unsafe extern "win64" fn GetCommandLineW() -> *const u16 {
    static LINE: OnceLock<Vec<u16>> = OnceLock::new();
    LINE.get_or_init(|| to_wide(&format!("{}\0", command_line())))
        .as_ptr()
}

unsafe extern "win64" fn GetCommandLineA() -> *const u8 {
    static LINE: OnceLock<Vec<u8>> = OnceLock::new();
    LINE.get_or_init(|| to_ansi(&format!("{}\0", command_line())))
        .as_ptr()
}

unsafe extern "win64" fn IsDebuggerPresent() -> Bool {
    FALSE
}

/// Asks a debugger to stop here. There's none, so this just notes it.
unsafe extern "win64" fn DebugBreak() {
    crate::log!("DebugBreak");
}

unsafe extern "win64" fn OutputDebugStringA(text: *const u8) {
    if let Some(text) = unsafe { ansi(text) } {
        crate::log!("debug: {}", text.trim_end());
    }
}

unsafe extern "win64" fn OutputDebugStringW(text: *const u16) {
    if let Some(text) = unsafe { wide(text) } {
        crate::log!("debug: {}", text.trim_end());
    }
}

static ERROR_MODE: AtomicU32 = AtomicU32::new(0);

unsafe extern "win64" fn SetErrorMode(mode: u32) -> u32 {
    ERROR_MODE.swap(mode, Ordering::Relaxed)
}

unsafe extern "win64" fn GetErrorMode() -> u32 {
    ERROR_MODE.load(Ordering::Relaxed)
}

// ---- Files ----

/// What a file handle is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Disk,
    Directory,
    Console,
    Pipe,
}

/// An open file, folder, console or pipe.
pub struct FileObject {
    file: File,
    kind: FileKind,
    path: Option<PathBuf>,
    delete_on_close: bool,
    /// Opened with FILE_FLAG_OVERLAPPED, so reads and writes say where.
    overlapped: bool,
}

impl Object for FileObject {}

impl FileObject {
    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn kind(&self) -> FileKind {
        self.kind
    }

    /// The Mac path, for files and folders opened by name.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// A handle for a Mac file that's already open, such as a pipe.
    pub fn insert(file: File) -> usize {
        let kind = kind_of(&file);
        handles::insert(Arc::new(FileObject {
            file,
            kind,
            path: None,
            delete_on_close: false,
            overlapped: false,
        }))
    }
}

impl Drop for FileObject {
    fn drop(&mut self) {
        if let (true, Some(path)) = (self.delete_on_close, &self.path) {
            let _ = match self.kind {
                FileKind::Directory => fs::remove_dir(path),
                _ => fs::remove_file(path),
            };
        }
    }
}

fn kind_of(file: &File) -> FileKind {
    // SAFETY: isatty takes no pointers.
    if unsafe { mac::isatty(file.as_raw_fd()) } == 1 {
        return FileKind::Console;
    }
    match file.metadata() {
        Ok(metadata) if metadata.is_dir() => FileKind::Directory,
        Ok(metadata) if metadata.is_file() || metadata.file_type().is_char_device() => {
            FileKind::Disk
        }
        _ => FileKind::Pipe,
    }
}

fn file_object(handle: usize) -> Option<Arc<FileObject>> {
    handles::get_as::<FileObject>(handle)
}

/// The handles for standard input, output and error.
static STANDARD: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

fn standard_handle(which: usize) -> usize {
    let handle = STANDARD[which].load(Ordering::SeqCst);
    if handle != 0 {
        return handle;
    }
    // SAFETY: dup makes a new file descriptor that the File then owns.
    let fd = unsafe { mac::dup(which as c_int) };
    if fd < 0 {
        return INVALID_HANDLE_VALUE;
    }
    let made = FileObject::insert(unsafe { File::from_raw_fd(fd) });
    match STANDARD[which].compare_exchange(0, made, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => made,
        Err(other) => {
            handles::close(made);
            other
        }
    }
}

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const FILE_READ_DATA: u32 = 1;
const FILE_WRITE_DATA: u32 = 2;
const FILE_APPEND_DATA: u32 = 4;

const CREATE_NEW: u32 = 1;
const CREATE_ALWAYS: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const OPEN_ALWAYS: u32 = 4;
const TRUNCATE_EXISTING: u32 = 5;

const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

const FILE_ATTRIBUTE_READONLY: u32 = 1;
const FILE_ATTRIBUTE_HIDDEN: u32 = 2;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;

/// Opens or makes a file, like `CreateFileW`. Returns the handle or the
/// Windows error.
pub fn create_file(name: &str, access: u32, disposition: u32, flags: u32) -> Result<usize, u32> {
    match name.to_ascii_uppercase().trim_start_matches(r"\\.\") {
        "CONOUT$" => return handles::duplicate(standard_handle(1)).ok_or(ERROR_FILE_NOT_FOUND),
        "CONIN$" => return handles::duplicate(standard_handle(0)).ok_or(ERROR_FILE_NOT_FOUND),
        _ if name.starts_with(r"\\.\") && !name.eq_ignore_ascii_case(r"\\.\NUL") => {
            return Err(ERROR_FILE_NOT_FOUND);
        }
        _ => {}
    }
    if name.is_empty() {
        return Err(ERROR_PATH_NOT_FOUND);
    }
    let path = mac_path(name);
    let metadata = fs::metadata(&path);
    let exists = metadata.is_ok();
    let mut write = access & (GENERIC_WRITE | GENERIC_ALL | FILE_WRITE_DATA | MAXIMUM_ALLOWED) != 0;
    let append = !write && access & FILE_APPEND_DATA != 0;
    let delete_on_close = flags & FILE_FLAG_DELETE_ON_CLOSE != 0;
    let overlapped = flags & FILE_FLAG_OVERLAPPED != 0;
    if metadata.as_ref().is_ok_and(|metadata| metadata.is_dir()) {
        if flags & FILE_FLAG_BACKUP_SEMANTICS == 0 || disposition == CREATE_NEW {
            return Err(match disposition {
                CREATE_NEW => ERROR_FILE_EXISTS,
                _ => ERROR_ACCESS_DENIED,
            });
        }
        let file = File::open(&path).map_err(|error| file_error(&error, Some(&path)))?;
        set_last_error(ERROR_SUCCESS);
        let object = FileObject {
            file,
            kind: FileKind::Directory,
            path: Some(path),
            delete_on_close,
            overlapped,
        };
        return Ok(handles::insert(Arc::new(object)));
    }
    let mut options = OpenOptions::new();
    match disposition {
        CREATE_NEW if exists => return Err(ERROR_FILE_EXISTS),
        CREATE_NEW => {
            options.create_new(true);
        }
        CREATE_ALWAYS => {
            options.create(true).truncate(true);
        }
        OPEN_ALWAYS => {
            options.create(true);
        }
        TRUNCATE_EXISTING if !write => return Err(ERROR_INVALID_PARAMETER),
        TRUNCATE_EXISTING | OPEN_EXISTING if !exists => {
            return Err(file_error(&io::Error::from_raw_os_error(2), Some(&path)));
        }
        TRUNCATE_EXISTING => {
            options.truncate(true);
        }
        OPEN_EXISTING => {}
        _ => return Err(ERROR_INVALID_PARAMETER),
    }
    // Making a file needs write access on macOS, even if the game only reads.
    if matches!(disposition, CREATE_NEW | CREATE_ALWAYS | OPEN_ALWAYS) && !append {
        write = true;
    }
    let read = access & (GENERIC_READ | GENERIC_ALL | FILE_READ_DATA | MAXIMUM_ALLOWED) != 0;
    options
        .read(read || !(write || append))
        .write(write)
        .append(append)
        .mode(0o644);
    let file = match options.open(&path) {
        Ok(file) => file,
        // MAXIMUM_ALLOWED gets as much as it can.
        Err(_) if access & MAXIMUM_ALLOWED != 0 && disposition == OPEN_EXISTING => {
            File::open(&path).map_err(|error| file_error(&error, Some(&path)))?
        }
        Err(error) => return Err(file_error(&error, Some(&path))),
    };
    let reopened = exists && matches!(disposition, CREATE_ALWAYS | OPEN_ALWAYS);
    set_last_error(if reopened {
        ERROR_ALREADY_EXISTS
    } else {
        ERROR_SUCCESS
    });
    let kind = match path == Path::new("/dev/null") {
        true => FileKind::Console,
        false => FileKind::Disk,
    };
    let object = FileObject {
        file,
        kind,
        path: Some(path),
        delete_on_close,
        overlapped,
    };
    Ok(handles::insert(Arc::new(object)))
}

fn open_file(name: Option<String>, access: u32, disposition: u32, flags: u32) -> usize {
    let Some(name) = name else {
        return fail(ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE);
    };
    match create_file(&name, access, disposition, flags) {
        Ok(handle) => handle,
        Err(code) => fail(code, INVALID_HANDLE_VALUE),
    }
}

unsafe extern "win64" fn CreateFileA(
    name: *const u8,
    access: u32,
    _share: u32,
    _security: usize,
    disposition: u32,
    flags: u32,
    _template: usize,
) -> usize {
    open_file(unsafe { ansi(name) }, access, disposition, flags)
}

unsafe extern "win64" fn CreateFileW(
    name: *const u16,
    access: u32,
    _share: u32,
    _security: usize,
    disposition: u32,
    flags: u32,
    _template: usize,
) -> usize {
    open_file(unsafe { wide(name) }, access, disposition, flags)
}

// An OVERLAPPED is Internal, InternalHigh, Offset, OffsetHigh and hEvent.
const STATUS_PENDING: usize = 0x103;
const STATUS_END_OF_FILE: usize = 0xC000_0011;

/// Reads or writes until it's all done or the file ends, or once for
/// consoles and pipes, which give what they have. `at` is where in the file,
/// or `u64::MAX` for its end.
///
/// The buffer is the game's memory, which may not have been written yet,
/// or be read-only for writes, so it's only ever used through the pointer,
/// never as a Rust slice.
///
/// # Safety
/// `buffer` must be `size` bytes the game can read, or write if reading.
unsafe fn transfer(
    file: &FileObject,
    buffer: *mut u8,
    size: usize,
    at: Option<u64>,
    writing: bool,
) -> io::Result<usize> {
    let fd = file.file.as_raw_fd();
    let mut done = 0;
    if writing && at == Some(u64::MAX) {
        // SAFETY: the file is open.
        if unsafe { mac::lseek(fd, 0, 2) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    while done < size {
        // SAFETY: the caller checks the buffer; `done` is inside it.
        let count = unsafe {
            let part = buffer.add(done).cast::<c_void>();
            let left = size - done;
            match (writing, at) {
                (false, None) => mac::read(fd, part, left),
                (false, Some(at)) => mac::pread(fd, part, left, (at + done as u64) as i64),
                (true, None | Some(u64::MAX)) => mac::write(fd, part, left),
                (true, Some(at)) => mac::pwrite(fd, part, left, (at + done as u64) as i64),
            }
        };
        match count {
            0 => break,
            count if count > 0 => done += count as usize,
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if done == 0 {
                    return Err(error);
                }
                break;
            }
        }
        if file.kind != FileKind::Disk && !writing {
            break;
        }
    }
    Ok(done)
}

unsafe fn read_or_write(
    handle: usize,
    buffer: *mut u8,
    size: u32,
    done: *mut u32,
    overlapped: usize,
    writing: bool,
) -> Bool {
    unsafe { set(done, 0) };
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    if file.kind == FileKind::Directory {
        return fail(ERROR_INVALID_FUNCTION, FALSE);
    }
    if size != 0 && buffer.is_null() {
        return fail(ERROR_NOACCESS, FALSE);
    }
    let at = (overlapped != 0).then(|| unsafe {
        read_at::<u32>(overlapped, 16) as u64 | (read_at::<u32>(overlapped, 20) as u64) << 32
    });
    let at = match (at, file.kind) {
        (Some(at), FileKind::Disk) => Some(at),
        _ => None,
    };
    // SAFETY: the game gives a buffer of `size` bytes.
    let result = unsafe { transfer(&file, buffer, size as usize, at, writing) };
    if let (Ok(count), Some(at), false) = (&result, at, file.overlapped) {
        // Without FILE_FLAG_OVERLAPPED, the file's position moves too.
        let end = if at == u64::MAX {
            None
        } else {
            Some(at + *count as u64)
        };
        if let Some(end) = end {
            let _ = (&file.file).seek(SeekFrom::Start(end));
        }
    }
    let count = *result.as_ref().unwrap_or(&0);
    let ended = !writing && count == 0 && size > 0 && at.is_some();
    if overlapped != 0 {
        unsafe {
            let status = match (&result, ended) {
                (Err(_), _) => ERROR_GEN_FAILURE as usize,
                (Ok(_), true) => STATUS_END_OF_FILE,
                (Ok(_), false) => 0,
            };
            write_at(overlapped, 0, status);
            write_at(overlapped, 8, count);
            let event = read_at::<usize>(overlapped, 24) & !1;
            if event != 0 {
                handles::set_event(event);
            }
        }
    }
    unsafe { set(done, count as u32) };
    match result {
        Err(error) => fail(file_error(&error, None), FALSE),
        Ok(_) if ended => fail(ERROR_HANDLE_EOF, FALSE),
        Ok(_) => TRUE,
    }
}

unsafe extern "win64" fn ReadFile(
    handle: usize,
    buffer: *mut u8,
    size: u32,
    read: *mut u32,
    overlapped: usize,
) -> Bool {
    unsafe { read_or_write(handle, buffer, size, read, overlapped, false) }
}

unsafe extern "win64" fn WriteFile(
    handle: usize,
    buffer: *const u8,
    size: u32,
    written: *mut u32,
    overlapped: usize,
) -> Bool {
    unsafe { read_or_write(handle, buffer as *mut u8, size, written, overlapped, true) }
}

unsafe extern "win64" fn GetOverlappedResult(
    handle: usize,
    overlapped: usize,
    done: *mut u32,
    wait: Bool,
) -> Bool {
    if overlapped == 0 {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    let mut status = unsafe { read_at::<usize>(overlapped, 0) };
    if status == STATUS_PENDING && wait != 0 {
        let event = unsafe { read_at::<usize>(overlapped, 24) } & !1;
        wait_handles(&[if event != 0 { event } else { handle }], false, INFINITE);
        status = unsafe { read_at::<usize>(overlapped, 0) };
    }
    unsafe { set(done, read_at::<usize>(overlapped, 8) as u32) };
    match status {
        0 => TRUE,
        STATUS_PENDING => fail(996, FALSE), // ERROR_IO_INCOMPLETE
        STATUS_END_OF_FILE => fail(ERROR_HANDLE_EOF, FALSE),
        code => fail(code as u32, FALSE),
    }
}

fn seek(handle: usize, distance: i64, method: u32) -> Result<u64, u32> {
    let file = file_object(handle).ok_or(ERROR_INVALID_HANDLE)?;
    let mut position = &file.file;
    let current = position
        .stream_position()
        .map_err(|error| file_error(&error, None))?;
    let base = match method {
        0 => 0,
        1 => current as i64,
        2 => file
            .file
            .metadata()
            .map_err(|error| file_error(&error, None))?
            .len() as i64,
        _ => return Err(ERROR_INVALID_PARAMETER),
    };
    let target = base.checked_add(distance).ok_or(ERROR_INVALID_PARAMETER)?;
    if target < 0 {
        return Err(ERROR_NEGATIVE_SEEK);
    }
    position
        .seek(SeekFrom::Start(target as u64))
        .map_err(|error| file_error(&error, None))
}

unsafe extern "win64" fn SetFilePointer(
    handle: usize,
    low: i32,
    high: *mut i32,
    method: u32,
) -> u32 {
    let distance = match high.is_null() {
        true => low as i64,
        false => ((unsafe { *high } as i64) << 32) | low as u32 as i64,
    };
    match seek(handle, distance, method) {
        Ok(position) => {
            unsafe { set(high, (position >> 32) as i32) };
            set_last_error(ERROR_SUCCESS);
            position as u32
        }
        Err(code) => fail(code, u32::MAX),
    }
}

unsafe extern "win64" fn SetFilePointerEx(
    handle: usize,
    distance: i64,
    position: *mut u64,
    method: u32,
) -> Bool {
    match seek(handle, distance, method) {
        Ok(new) => {
            unsafe { set(position, new) };
            TRUE
        }
        Err(code) => fail(code, FALSE),
    }
}

fn file_size(handle: usize) -> Result<u64, u32> {
    let file = file_object(handle).ok_or(ERROR_INVALID_HANDLE)?;
    file.file
        .metadata()
        .map(|metadata| metadata.len())
        .map_err(|error| file_error(&error, None))
}

unsafe extern "win64" fn GetFileSize(handle: usize, high: *mut u32) -> u32 {
    match file_size(handle) {
        Ok(size) => {
            unsafe { set(high, (size >> 32) as u32) };
            set_last_error(ERROR_SUCCESS);
            size as u32
        }
        Err(code) => fail(code, u32::MAX),
    }
}

unsafe extern "win64" fn GetFileSizeEx(handle: usize, size: *mut u64) -> Bool {
    match file_size(handle) {
        Ok(found) => {
            unsafe { set(size, found) };
            TRUE
        }
        Err(code) => fail(code, FALSE),
    }
}

unsafe extern "win64" fn SetEndOfFile(handle: usize) -> Bool {
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    let mut position = &file.file;
    let result = position
        .stream_position()
        .and_then(|end| file.file.set_len(end));
    match result {
        Ok(()) => TRUE,
        Err(error) => fail(file_error(&error, None), FALSE),
    }
}

unsafe extern "win64" fn FlushFileBuffers(handle: usize) -> Bool {
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    // fsync, because F_FULLFSYNC, which std uses, takes far longer.
    unsafe { mac::fsync(file.file.as_raw_fd()) };
    TRUE
}

unsafe extern "win64" fn GetFileType(handle: usize) -> u32 {
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, 0);
    };
    match file.kind {
        FileKind::Disk | FileKind::Directory => 1,
        FileKind::Console => 2,
        FileKind::Pipe => 3,
    }
}

/// 100-nanosecond intervals between 1601, when FILETIMEs start, and 1970.
const FILE_TIME_1970: u64 = 116_444_736_000_000_000;

fn file_time(time: SystemTime) -> u64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => FILE_TIME_1970 + (since.as_nanos() / 100) as u64,
        Err(before) => FILE_TIME_1970.saturating_sub((before.duration().as_nanos() / 100) as u64),
    }
}

fn system_time(file_time: u64) -> SystemTime {
    match file_time.checked_sub(FILE_TIME_1970) {
        Some(after) => UNIX_EPOCH + Duration::from_nanos(after.saturating_mul(100)),
        None => UNIX_EPOCH - Duration::from_nanos((FILE_TIME_1970 - file_time) * 100),
    }
}

fn file_time_now() -> u64 {
    file_time(SystemTime::now())
}

/// A file's creation, last access and last write times.
fn file_times(metadata: &fs::Metadata) -> [u64; 3] {
    let modified = metadata.modified().map_or(0, file_time);
    [
        metadata.created().map_or(modified, file_time),
        metadata.accessed().map_or(modified, file_time),
        modified,
    ]
}

fn attributes(metadata: &fs::Metadata, name: &str) -> u32 {
    let mut attributes = match metadata.is_dir() {
        true => FILE_ATTRIBUTE_DIRECTORY,
        false => FILE_ATTRIBUTE_ARCHIVE,
    };
    if metadata.permissions().mode() & 0o200 == 0 {
        attributes |= FILE_ATTRIBUTE_READONLY;
    }
    if name.starts_with('.') && name != "." && name != ".." {
        attributes |= FILE_ATTRIBUTE_HIDDEN;
    }
    attributes
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

unsafe extern "win64" fn GetFileInformationByHandle(handle: usize, info: usize) -> Bool {
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    let metadata = match file.file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => return fail(file_error(&error, None), FALSE),
    };
    let name = file.path.as_deref().map(file_name).unwrap_or_default();
    let times = file_times(&metadata);
    unsafe {
        write_at(info, 0, attributes(&metadata, &name));
        for (i, time) in times.iter().enumerate() {
            write_at(info, 4 + 8 * i, *time);
        }
        write_at(info, 28, metadata.dev() as u32);
        write_at(info, 32, (metadata.len() >> 32) as u32);
        write_at(info, 36, metadata.len() as u32);
        write_at(info, 40, metadata.nlink() as u32);
        write_at(info, 44, (metadata.ino() >> 32) as u32);
        write_at(info, 48, metadata.ino() as u32);
    }
    TRUE
}

unsafe extern "win64" fn GetFileTime(
    handle: usize,
    creation: *mut u64,
    access: *mut u64,
    write: *mut u64,
) -> Bool {
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    match file.file.metadata() {
        Ok(metadata) => {
            let [created, accessed, written] = file_times(&metadata);
            unsafe {
                set(creation, created);
                set(access, accessed);
                set(write, written);
            }
            TRUE
        }
        Err(error) => fail(file_error(&error, None), FALSE),
    }
}

unsafe extern "win64" fn SetFileTime(
    handle: usize,
    _creation: *const u64,
    access: *const u64,
    write: *const u64,
) -> Bool {
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    let mut times = fs::FileTimes::new();
    // 0 and all ones mean leave it alone.
    let wanted = |time: *const u64| match time.is_null() {
        true => None,
        false => {
            Some(unsafe { time.read_unaligned() }).filter(|&time| time != 0 && time != u64::MAX)
        }
    };
    if let Some(time) = wanted(access) {
        times = times.set_accessed(system_time(time));
    }
    if let Some(time) = wanted(write) {
        times = times.set_modified(system_time(time));
    }
    match file.file.set_times(times) {
        Ok(()) => TRUE,
        Err(error) => fail(file_error(&error, None), FALSE),
    }
}

fn file_attributes(name: Option<String>) -> Result<(u32, fs::Metadata), u32> {
    let name = name.ok_or(ERROR_INVALID_PARAMETER)?;
    let path = mac_path(&name);
    let metadata = fs::metadata(&path).map_err(|error| file_error(&error, Some(&path)))?;
    Ok((attributes(&metadata, &file_name(&path)), metadata))
}

unsafe extern "win64" fn GetFileAttributesA(name: *const u8) -> u32 {
    match file_attributes(unsafe { ansi(name) }) {
        Ok((attributes, _)) => attributes,
        Err(code) => fail(code, INVALID_FILE_ATTRIBUTES),
    }
}

unsafe extern "win64" fn GetFileAttributesW(name: *const u16) -> u32 {
    match file_attributes(unsafe { wide(name) }) {
        Ok((attributes, _)) => attributes,
        Err(code) => fail(code, INVALID_FILE_ATTRIBUTES),
    }
}

/// Fills in a WIN32_FILE_ATTRIBUTE_DATA.
unsafe fn attribute_data(name: Option<String>, data: usize) -> Bool {
    match file_attributes(name) {
        Ok((attributes, metadata)) => {
            unsafe {
                write_at(data, 0, attributes);
                for (i, time) in file_times(&metadata).iter().enumerate() {
                    write_at(data, 4 + 8 * i, *time);
                }
                write_at(data, 28, (metadata.len() >> 32) as u32);
                write_at(data, 32, metadata.len() as u32);
            }
            TRUE
        }
        Err(code) => fail(code, FALSE),
    }
}

unsafe extern "win64" fn GetFileAttributesExA(name: *const u8, _level: u32, data: usize) -> Bool {
    unsafe { attribute_data(ansi(name), data) }
}

unsafe extern "win64" fn GetFileAttributesExW(name: *const u16, _level: u32, data: usize) -> Bool {
    unsafe { attribute_data(wide(name), data) }
}

fn set_attributes(name: Option<String>, attributes: u32) -> Bool {
    let Some(name) = name else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    let path = mac_path(&name);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) => return fail(file_error(&error, Some(&path)), FALSE),
    };
    let mut permissions = metadata.permissions();
    let mode = permissions.mode();
    permissions.set_mode(match attributes & FILE_ATTRIBUTE_READONLY {
        0 => mode | 0o200,
        _ => mode & !0o222,
    });
    match fs::set_permissions(&path, permissions) {
        Ok(()) => TRUE,
        Err(error) => fail(file_error(&error, Some(&path)), FALSE),
    }
}

unsafe extern "win64" fn SetFileAttributesA(name: *const u8, attributes: u32) -> Bool {
    set_attributes(unsafe { ansi(name) }, attributes)
}

unsafe extern "win64" fn SetFileAttributesW(name: *const u16, attributes: u32) -> Bool {
    set_attributes(unsafe { wide(name) }, attributes)
}

/// Turns a Mac result into a Windows one.
fn done(result: io::Result<()>, path: &Path) -> Bool {
    match result {
        Ok(()) => TRUE,
        Err(error) => fail(file_error(&error, Some(path)), FALSE),
    }
}

fn delete_file(name: Option<String>) -> Bool {
    let Some(name) = name else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    let path = mac_path(&name);
    if path.is_dir() {
        return fail(ERROR_ACCESS_DENIED, FALSE);
    }
    done(fs::remove_file(&path), &path)
}

unsafe extern "win64" fn DeleteFileA(name: *const u8) -> Bool {
    delete_file(unsafe { ansi(name) })
}

unsafe extern "win64" fn DeleteFileW(name: *const u16) -> Bool {
    delete_file(unsafe { wide(name) })
}

fn copy_file(from: Option<String>, to: Option<String>, fail_if_exists: bool) -> Bool {
    let (Some(from), Some(to)) = (from, to) else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    let (from, to) = (mac_path(&from), mac_path(&to));
    if fail_if_exists && to.exists() {
        return fail(ERROR_FILE_EXISTS, FALSE);
    }
    if from.is_dir() {
        return fail(ERROR_ACCESS_DENIED, FALSE);
    }
    done(fs::copy(&from, &to).map(drop), &from)
}

unsafe extern "win64" fn CopyFileA(from: *const u8, to: *const u8, fail_if_exists: Bool) -> Bool {
    copy_file(
        unsafe { ansi(from) },
        unsafe { ansi(to) },
        fail_if_exists != 0,
    )
}

unsafe extern "win64" fn CopyFileW(from: *const u16, to: *const u16, fail_if_exists: Bool) -> Bool {
    copy_file(
        unsafe { wide(from) },
        unsafe { wide(to) },
        fail_if_exists != 0,
    )
}

const MOVEFILE_REPLACE_EXISTING: u32 = 1;
const MOVEFILE_COPY_ALLOWED: u32 = 2;

fn move_file(from: Option<String>, to: Option<String>, flags: u32) -> Bool {
    let Some(from) = from else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    let Some(to) = to else {
        // Deleting when Windows next starts, which never happens here.
        return TRUE;
    };
    let (from, to) = (mac_path(&from), mac_path(&to));
    if !from.exists() {
        return fail(
            file_error(&io::Error::from_raw_os_error(2), Some(&from)),
            FALSE,
        );
    }
    if to.exists() && (flags & MOVEFILE_REPLACE_EXISTING == 0 || to.is_dir()) {
        return fail(ERROR_ALREADY_EXISTS, FALSE);
    }
    match fs::rename(&from, &to) {
        Err(error) if error.raw_os_error() == Some(18) && flags & MOVEFILE_COPY_ALLOWED != 0 => {
            done(
                fs::copy(&from, &to).and_then(|_| fs::remove_file(&from)),
                &from,
            )
        }
        result => done(result, &from),
    }
}

unsafe extern "win64" fn MoveFileA(from: *const u8, to: *const u8) -> Bool {
    move_file(
        unsafe { ansi(from) },
        unsafe { ansi(to) },
        MOVEFILE_COPY_ALLOWED,
    )
}

unsafe extern "win64" fn MoveFileW(from: *const u16, to: *const u16) -> Bool {
    move_file(
        unsafe { wide(from) },
        unsafe { wide(to) },
        MOVEFILE_COPY_ALLOWED,
    )
}

unsafe extern "win64" fn MoveFileExA(from: *const u8, to: *const u8, flags: u32) -> Bool {
    move_file(unsafe { ansi(from) }, unsafe { ansi(to) }, flags)
}

unsafe extern "win64" fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> Bool {
    move_file(unsafe { wide(from) }, unsafe { wide(to) }, flags)
}

fn create_directory(name: Option<String>) -> Bool {
    let Some(name) = name else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    let path = mac_path(&name);
    if fs::symlink_metadata(&path).is_ok() {
        return fail(ERROR_ALREADY_EXISTS, FALSE);
    }
    match fs::create_dir(&path) {
        Ok(()) => TRUE,
        Err(error) if error.raw_os_error() == Some(2) => fail(ERROR_PATH_NOT_FOUND, FALSE),
        Err(error) => fail(file_error(&error, Some(&path)), FALSE),
    }
}

unsafe extern "win64" fn CreateDirectoryA(name: *const u8, _security: usize) -> Bool {
    create_directory(unsafe { ansi(name) })
}

unsafe extern "win64" fn CreateDirectoryW(name: *const u16, _security: usize) -> Bool {
    create_directory(unsafe { wide(name) })
}

fn remove_directory(name: Option<String>) -> Bool {
    let Some(name) = name else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    let path = mac_path(&name);
    if path.exists() && !path.is_dir() {
        return fail(ERROR_DIRECTORY, FALSE);
    }
    done(fs::remove_dir(&path), &path)
}

unsafe extern "win64" fn RemoveDirectoryA(name: *const u8) -> Bool {
    remove_directory(unsafe { ansi(name) })
}

unsafe extern "win64" fn RemoveDirectoryW(name: *const u16) -> Bool {
    remove_directory(unsafe { wide(name) })
}

/// One file that `FindFirstFile` found.
struct FoundFile {
    name: String,
    attributes: u32,
    size: u64,
    times: [u64; 3],
}

struct Search(Mutex<VecDeque<FoundFile>>);

impl Object for Search {}

/// Whether `name` matches a Windows pattern with `*` and `?`, ignoring case.
pub fn wildcard_match(pattern: &str, name: &str) -> bool {
    fn matches(pattern: &[char], name: &[char]) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some(('*', rest)) => (0..=name.len()).any(|skip| matches(rest, &name[skip..])),
            Some(('?', rest)) => !name.is_empty() && matches(rest, &name[1..]),
            Some((c, rest)) => name.first() == Some(c) && matches(rest, &name[1..]),
        }
    }
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    // "*.*" is everything, and "name.*" includes "name".
    pattern == ['*', '.', '*']
        || matches(&pattern, &name)
        || pattern.ends_with(&['.', '*']) && matches(&pattern[..pattern.len() - 2], &name)
}

/// The files that match a pattern such as `C:\folder\*.txt`, sorted the way
/// Windows lists them.
fn find_files(pattern: &str) -> Result<VecDeque<FoundFile>, u32> {
    let full = full_path(pattern);
    let (folder, name) = full.rsplit_once('\\').ok_or(ERROR_PATH_NOT_FOUND)?;
    if name.is_empty() {
        return Err(ERROR_FILE_NOT_FOUND);
    }
    let is_root = folder.len() == 2;
    let folder = mac_path(&format!("{folder}\\"));
    let entries = fs::read_dir(&folder).map_err(|_| ERROR_PATH_NOT_FOUND)?;
    let found = |name: String, metadata: &fs::Metadata| FoundFile {
        attributes: attributes(metadata, &name),
        size: if metadata.is_dir() { 0 } else { metadata.len() },
        times: file_times(metadata),
        name,
    };
    let mut files: Vec<FoundFile> = Vec::new();
    if !is_root && let Ok(metadata) = fs::metadata(&folder) {
        for dots in [".", ".."] {
            if wildcard_match(name, dots) {
                files.push(found(dots.to_string(), &metadata));
            }
        }
    }
    let mut listed: Vec<FoundFile> = entries
        .flatten()
        .filter_map(|entry| {
            let entry_name = entry.file_name().to_string_lossy().into_owned();
            if !wildcard_match(name, &entry_name) {
                return None;
            }
            let metadata = fs::metadata(entry.path()).ok()?;
            Some(found(entry_name, &metadata))
        })
        .collect();
    listed.sort_by_key(|file| file.name.to_uppercase());
    files.extend(listed);
    match files.is_empty() {
        true => Err(ERROR_FILE_NOT_FOUND),
        false => Ok(files.into()),
    }
}

/// Fills in a WIN32_FIND_DATAW, or WIN32_FIND_DATAA if `!wide_names`.
unsafe fn put_found(file: &FoundFile, data: usize, wide_names: bool) {
    unsafe {
        ptr::write_bytes(data as *mut u8, 0, if wide_names { 592 } else { 320 });
        write_at(data, 0, file.attributes);
        for (i, time) in file.times.iter().enumerate() {
            write_at(data, 4 + 8 * i, *time);
        }
        write_at(data, 28, (file.size >> 32) as u32);
        write_at(data, 32, file.size as u32);
        match wide_names {
            true => put_cut(&to_wide(&file.name), (data + 44) as *mut u16, MAX_PATH),
            false => put_cut(&to_ansi(&file.name), (data + 44) as *mut u8, MAX_PATH),
        };
    }
}

unsafe fn find_first(pattern: Option<String>, data: usize, wide_names: bool) -> usize {
    let Some(pattern) = pattern else {
        return fail(ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE);
    };
    match find_files(&pattern) {
        Ok(mut files) => {
            let first = files.pop_front().expect("find_files returns some");
            unsafe { put_found(&first, data, wide_names) };
            handles::insert(Arc::new(Search(Mutex::new(files))))
        }
        Err(code) => fail(code, INVALID_HANDLE_VALUE),
    }
}

unsafe fn find_next(handle: usize, data: usize, wide_names: bool) -> Bool {
    let Some(search) = handles::get_as::<Search>(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    match lock(&search.0).pop_front() {
        Some(file) => {
            unsafe { put_found(&file, data, wide_names) };
            TRUE
        }
        None => fail(ERROR_NO_MORE_FILES, FALSE),
    }
}

unsafe extern "win64" fn FindFirstFileA(pattern: *const u8, data: usize) -> usize {
    unsafe { find_first(ansi(pattern), data, false) }
}

unsafe extern "win64" fn FindFirstFileW(pattern: *const u16, data: usize) -> usize {
    unsafe { find_first(wide(pattern), data, true) }
}

unsafe extern "win64" fn FindFirstFileExA(
    pattern: *const u8,
    _level: u32,
    data: usize,
    _: u32,
    _: usize,
    _: u32,
) -> usize {
    unsafe { find_first(ansi(pattern), data, false) }
}

unsafe extern "win64" fn FindFirstFileExW(
    pattern: *const u16,
    _level: u32,
    data: usize,
    _: u32,
    _: usize,
    _: u32,
) -> usize {
    unsafe { find_first(wide(pattern), data, true) }
}

unsafe extern "win64" fn FindNextFileA(search: usize, data: usize) -> Bool {
    unsafe { find_next(search, data, false) }
}

unsafe extern "win64" fn FindNextFileW(search: usize, data: usize) -> Bool {
    unsafe { find_next(search, data, true) }
}

unsafe extern "win64" fn FindClose(search: usize) -> Bool {
    match handles::get_as::<Search>(search).is_some() && handles::close(search) {
        true => TRUE,
        false => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

unsafe extern "win64" fn GetFullPathNameA(
    name: *const u8,
    size: u32,
    buffer: *mut u8,
    part: *mut *mut u8,
) -> u32 {
    let Some(name) = (unsafe { ansi(name) }) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    let full = to_ansi(&full_path(&name));
    let length = unsafe { put(&full, buffer, size) };
    if length < size && !part.is_null() {
        let last = full.iter().rposition(|&c| c == b'\\').map_or(0, |i| i + 1);
        let at = if last == full.len() {
            ptr::null_mut()
        } else {
            unsafe { buffer.add(last) }
        };
        unsafe { *part = at };
    }
    length
}

unsafe extern "win64" fn GetFullPathNameW(
    name: *const u16,
    size: u32,
    buffer: *mut u16,
    part: *mut *mut u16,
) -> u32 {
    let Some(name) = (unsafe { wide(name) }) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    let full = to_wide(&full_path(&name));
    let length = unsafe { put(&full, buffer, size) };
    if length < size && !part.is_null() {
        let last = full
            .iter()
            .rposition(|&c| c == b'\\' as u16)
            .map_or(0, |i| i + 1);
        let at = if last == full.len() {
            ptr::null_mut()
        } else {
            unsafe { buffer.add(last) }
        };
        unsafe { *part = at };
    }
    length
}

unsafe extern "win64" fn GetCurrentDirectoryA(size: u32, buffer: *mut u8) -> u32 {
    unsafe { put(&to_ansi(&current_directory()), buffer, size) }
}

unsafe extern "win64" fn GetCurrentDirectoryW(size: u32, buffer: *mut u16) -> u32 {
    unsafe { put(&to_wide(&current_directory()), buffer, size) }
}

fn change_directory(path: Option<String>) -> Bool {
    match path.map(|path| set_current_directory(&path)) {
        Some(Ok(())) => TRUE,
        Some(Err(code)) => fail(code, FALSE),
        None => fail(ERROR_INVALID_PARAMETER, FALSE),
    }
}

unsafe extern "win64" fn SetCurrentDirectoryA(path: *const u8) -> Bool {
    change_directory(unsafe { ansi(path) })
}

unsafe extern "win64" fn SetCurrentDirectoryW(path: *const u16) -> Bool {
    change_directory(unsafe { wide(path) })
}

fn temp_folder() -> String {
    let folder = format!(r"{USER_FOLDER}\AppData\Local\Temp\");
    let _ = fs::create_dir_all(mac_path(&folder));
    folder
}

unsafe extern "win64" fn GetTempPathA(size: u32, buffer: *mut u8) -> u32 {
    unsafe { put(&to_ansi(&temp_folder()), buffer, size) }
}

unsafe extern "win64" fn GetTempPathW(size: u32, buffer: *mut u16) -> u32 {
    unsafe { put(&to_wide(&temp_folder()), buffer, size) }
}

/// Makes a name like `folder\preXXXX.tmp`. With `unique` 0, it finds a name
/// nothing has and makes the file. Returns the number it used.
fn temp_file_name(folder: &str, prefix: &str, unique: u32) -> Result<(String, u32), u32> {
    let folder = folder.trim_end_matches(['\\', '/']);
    let prefix: String = prefix.chars().take(3).collect();
    let name = |number: u32| format!("{folder}\\{prefix}{number:04x}.tmp");
    if unique != 0 {
        return Ok((name(unique & 0xffff), unique & 0xffff));
    }
    if !mac_path(folder).is_dir() {
        return Err(ERROR_DIRECTORY);
    }
    let start = (file_time_now() / 10_000) as u32 & 0xffff;
    for step in 0..0xffff {
        let number = (start + step) % 0xffff + 1;
        let candidate = name(number);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(mac_path(&candidate))
        {
            Ok(_) => return Ok((candidate, number)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(file_error(&error, None)),
        }
    }
    Err(ERROR_FILE_EXISTS)
}

unsafe extern "win64" fn GetTempFileNameA(
    folder: *const u8,
    prefix: *const u8,
    unique: u32,
    buffer: *mut u8,
) -> u32 {
    let (Some(folder), prefix) = (unsafe { ansi(folder) }, unsafe { ansi(prefix) }) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    match temp_file_name(&folder, &prefix.unwrap_or_default(), unique) {
        Ok((name, number)) => {
            unsafe { put_cut(&to_ansi(&name), buffer, MAX_PATH) };
            number
        }
        Err(code) => fail(code, 0),
    }
}

unsafe extern "win64" fn GetTempFileNameW(
    folder: *const u16,
    prefix: *const u16,
    unique: u32,
    buffer: *mut u16,
) -> u32 {
    let (Some(folder), prefix) = (unsafe { wide(folder) }, unsafe { wide(prefix) }) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    match temp_file_name(&folder, &prefix.unwrap_or_default(), unique) {
        Ok((name, number)) => {
            unsafe { put_cut(&to_wide(&name), buffer, MAX_PATH) };
            number
        }
        Err(code) => fail(code, 0),
    }
}

const SYSTEM_FOLDER: &str = r"C:\windows\system32";
const WINDOWS_FOLDER: &str = r"C:\windows";

unsafe extern "win64" fn GetSystemDirectoryA(buffer: *mut u8, size: u32) -> u32 {
    unsafe { put(&to_ansi(SYSTEM_FOLDER), buffer, size) }
}

unsafe extern "win64" fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32 {
    unsafe { put(&to_wide(SYSTEM_FOLDER), buffer, size) }
}

unsafe extern "win64" fn GetWindowsDirectoryA(buffer: *mut u8, size: u32) -> u32 {
    unsafe { put(&to_ansi(WINDOWS_FOLDER), buffer, size) }
}

unsafe extern "win64" fn GetWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32 {
    unsafe { put(&to_wide(WINDOWS_FOLDER), buffer, size) }
}

/// DRIVE_FIXED for the drives there are, and DRIVE_NO_ROOT_DIR otherwise.
fn drive_type(root: Option<String>) -> u32 {
    let root = root.unwrap_or_else(current_directory);
    match root
        .chars()
        .next()
        .map(|letter| letter.to_ascii_uppercase())
    {
        Some('C' | 'S' | 'Z') => 3,
        _ => 1,
    }
}

unsafe extern "win64" fn GetDriveTypeA(root: *const u8) -> u32 {
    drive_type(unsafe { ansi(root) })
}

unsafe extern "win64" fn GetDriveTypeW(root: *const u16) -> u32 {
    drive_type(unsafe { wide(root) })
}

unsafe extern "win64" fn GetLogicalDrives() -> u32 {
    1 << 2 | 1 << 18 | 1 << 25
}

fn disk_space(
    folder: Option<String>,
    available: *mut u64,
    total: *mut u64,
    free: *mut u64,
) -> Bool {
    let path = mac_path(&folder.unwrap_or_else(current_directory));
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return fail(ERROR_INVALID_NAME, FALSE);
    };
    let mut stats = std::mem::MaybeUninit::<mac::StatFs>::zeroed();
    // SAFETY: `stats` is a struct statfs.
    if unsafe { mac::statfs(name.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return fail(ERROR_PATH_NOT_FOUND, FALSE);
    }
    let stats = unsafe { stats.assume_init() };
    let block = stats.bsize as u64;
    unsafe {
        set(available, stats.bavail * block);
        set(total, stats.blocks * block);
        set(free, stats.bfree * block);
    }
    TRUE
}

unsafe extern "win64" fn GetDiskFreeSpaceExA(
    folder: *const u8,
    available: *mut u64,
    total: *mut u64,
    free: *mut u64,
) -> Bool {
    disk_space(unsafe { ansi(folder) }, available, total, free)
}

unsafe extern "win64" fn GetDiskFreeSpaceExW(
    folder: *const u16,
    available: *mut u64,
    total: *mut u64,
    free: *mut u64,
) -> Bool {
    disk_space(unsafe { wide(folder) }, available, total, free)
}

unsafe extern "win64" fn AreFileApisANSI() -> Bool {
    TRUE
}

/// Watches a folder for changes. Files don't change while the game runs, so
/// this never reports any: it waits until the folder's handle is closed.
unsafe extern "win64" fn ReadDirectoryChangesW(
    folder: usize,
    _buffer: usize,
    _size: u32,
    _subtree: Bool,
    _filter: u32,
    returned: *mut u32,
    overlapped: usize,
    _routine: usize,
) -> Bool {
    if file_object(folder).is_none_or(|file| file.kind != FileKind::Directory) {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    }
    unsafe { set(returned, 0) };
    if overlapped != 0 {
        unsafe { write_at(overlapped, 0, STATUS_PENDING) };
        return TRUE;
    }
    while handles::get(folder).is_some() {
        std::thread::sleep(Duration::from_secs(1));
    }
    fail(995, FALSE) // ERROR_OPERATION_ABORTED
}

// ---- Settings files ----

/// An .ini file's sections, each with its keys and values.
struct Ini {
    sections: Vec<(String, Vec<(String, String)>)>,
    utf16: bool,
}

/// Where an .ini file is: names without a folder are in C:\windows.
fn ini_path(file: &str) -> PathBuf {
    match file.contains(['\\', '/']) {
        true => mac_path(file),
        false => mac_path(&format!(r"{WINDOWS_FOLDER}\{file}")),
    }
}

fn read_ini(path: &Path) -> Ini {
    let bytes = fs::read(path).unwrap_or_default();
    let (text, utf16) = match bytes.as_slice() {
        [0xff, 0xfe, rest @ ..] => {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .collect();
            (String::from_utf16_lossy(&units), true)
        }
        [0xef, 0xbb, 0xbf, rest @ ..] => (String::from_utf8_lossy(rest).into_owned(), false),
        _ => match std::str::from_utf8(&bytes) {
            Ok(text) => (text.to_string(), false),
            Err(_) => (from_ansi(&bytes), false),
        },
    };
    let mut sections: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|line| line.split(']').next())
        {
            sections.push((name.trim().to_string(), Vec::new()));
        } else if let (Some((key, value)), Some(section)) =
            (line.split_once('='), sections.last_mut())
            && !line.starts_with(';')
        {
            section
                .1
                .push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    Ini { sections, utf16 }
}

fn write_ini(path: &Path, ini: &Ini) -> io::Result<()> {
    let mut text = String::new();
    for (name, entries) in &ini.sections {
        text.push_str(&format!("[{name}]\r\n"));
        for (key, value) in entries {
            text.push_str(&format!("{key}={value}\r\n"));
        }
        text.push_str("\r\n");
    }
    let bytes = match ini.utf16 {
        true => [0xff, 0xfe]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect(),
        false => text.into_bytes(),
    };
    fs::write(path, bytes)
}

/// What `GetPrivateProfileString` gives: a value, or the list of sections or
/// keys if `section` or `key` is missing, each ended by a null.
fn ini_value(
    section: Option<&str>,
    key: Option<&str>,
    default: &str,
    file: &str,
) -> (String, bool) {
    let ini = read_ini(&ini_path(file));
    let Some(section) = section else {
        let names: String = ini
            .sections
            .iter()
            .map(|(name, _)| format!("{name}\0"))
            .collect();
        return (names, true);
    };
    let entries = ini
        .sections
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(section));
    let Some(key) = key else {
        let keys =
            entries.map(|(_, entries)| entries.iter().map(|(key, _)| format!("{key}\0")).collect());
        return (keys.unwrap_or_default(), true);
    };
    let value = entries.and_then(|(_, entries)| {
        entries
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
    });
    let value = match value {
        Some((_, value)) => value.as_str(),
        None => default.trim_end(),
    };
    // Quotes around a value aren't part of it.
    let value = match value.len() >= 2
        && (value.starts_with('"') && value.ends_with('"')
            || value.starts_with('\'') && value.ends_with('\''))
    {
        true => &value[1..value.len() - 1],
        false => value,
    };
    (value.to_string(), false)
}

/// Copies a value or list from [`ini_value`] the way
/// `GetPrivateProfileString` does, and returns its result.
unsafe fn put_ini<T: Copy + Default>(text: &[T], list: bool, buffer: *mut T, size: u32) -> u32 {
    let size = size as usize;
    if buffer.is_null() || size == 0 {
        return 0;
    }
    if !list {
        let copied = unsafe { put_cut(text, buffer, size) };
        return copied as u32;
    }
    // A list ends with two nulls. One that's cut short keeps both.
    unsafe {
        if text.len() < size {
            ptr::copy_nonoverlapping(text.as_ptr(), buffer, text.len());
            *buffer.add(text.len()) = T::default();
            return text.len().saturating_sub(0) as u32;
        }
        if size < 2 {
            *buffer = T::default();
            return 0;
        }
        ptr::copy_nonoverlapping(text.as_ptr(), buffer, size - 2);
        *buffer.add(size - 2) = T::default();
        *buffer.add(size - 1) = T::default();
        (size - 2) as u32
    }
}

unsafe extern "win64" fn GetPrivateProfileStringA(
    section: *const u8,
    key: *const u8,
    default: *const u8,
    buffer: *mut u8,
    size: u32,
    file: *const u8,
) -> u32 {
    let (section, key, default) = unsafe { (ansi(section), ansi(key), ansi(default)) };
    let file = unsafe { ansi(file) }.unwrap_or_else(|| "win.ini".into());
    let (text, list) = ini_value(
        section.as_deref(),
        key.as_deref(),
        &default.unwrap_or_default(),
        &file,
    );
    unsafe { put_ini(&to_ansi(&text), list, buffer, size) }
}

unsafe extern "win64" fn GetPrivateProfileStringW(
    section: *const u16,
    key: *const u16,
    default: *const u16,
    buffer: *mut u16,
    size: u32,
    file: *const u16,
) -> u32 {
    let (section, key, default) = unsafe { (wide(section), wide(key), wide(default)) };
    let file = unsafe { wide(file) }.unwrap_or_else(|| "win.ini".into());
    let (text, list) = ini_value(
        section.as_deref(),
        key.as_deref(),
        &default.unwrap_or_default(),
        &file,
    );
    unsafe { put_ini(&to_wide(&text), list, buffer, size) }
}

/// Sets a value in an .ini file. A missing key removes the section, and a
/// missing value removes the key.
fn set_ini(
    section: Option<String>,
    key: Option<String>,
    value: Option<String>,
    file: Option<String>,
) -> Bool {
    let (Some(section), Some(file)) = (section, file) else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    let path = ini_path(&file);
    let mut ini = read_ini(&path);
    let index = ini
        .sections
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case(&section));
    match (key, index) {
        (None, Some(index)) => {
            ini.sections.remove(index);
        }
        (None, None) => return TRUE,
        (Some(key), index) => {
            let index = index.unwrap_or_else(|| {
                ini.sections.push((section, Vec::new()));
                ini.sections.len() - 1
            });
            let entries = &mut ini.sections[index].1;
            let found = entries
                .iter()
                .position(|(name, _)| name.eq_ignore_ascii_case(&key));
            match (value, found) {
                (Some(value), Some(found)) => entries[found].1 = value,
                (Some(value), None) => entries.push((key, value)),
                (None, Some(found)) => {
                    entries.remove(found);
                }
                (None, None) => {}
            }
        }
    }
    done(write_ini(&path, &ini), &path)
}

unsafe extern "win64" fn WritePrivateProfileStringA(
    section: *const u8,
    key: *const u8,
    value: *const u8,
    file: *const u8,
) -> Bool {
    unsafe { set_ini(ansi(section), ansi(key), ansi(value), ansi(file)) }
}

unsafe extern "win64" fn WritePrivateProfileStringW(
    section: *const u16,
    key: *const u16,
    value: *const u16,
    file: *const u16,
) -> Bool {
    unsafe { set_ini(wide(section), wide(key), wide(value), wide(file)) }
}

// ---- File mappings ----

/// A file, or shared memory, that views can map.
struct Mapping {
    file: File,
    size: u64,
    writable: bool,
    executable: bool,
    /// The shared memory's name, which goes when this does.
    shared_name: Option<CString>,
}

impl Object for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        if let Some(name) = &self.shared_name {
            // SAFETY: `name` is a C string.
            unsafe { mac::shm_unlink(name.as_ptr()) };
        }
    }
}

/// The macOS shared memory name for a Windows one, which must be short.
fn shared_memory_name(name: &str) -> CString {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in object_name(name).bytes() {
        hash = (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3);
    }
    CString::new(format!("/justonmac.{hash:016x}")).expect("no nulls")
}

/// Opens or makes shared memory. Returns it and whether it was already there.
fn shared_memory(name: &CString, size: u64, create: bool) -> io::Result<(File, bool)> {
    let open = |flags: c_int| {
        // SAFETY: `name` is a C string, and the mode is passed as an int.
        let fd = unsafe { mac::shm_open(name.as_ptr(), flags, 0o600 as c_int) };
        match fd {
            0.. => Ok(unsafe { File::from_raw_fd(fd) }),
            _ => Err(io::Error::last_os_error()),
        }
    };
    if !create {
        return open(mac::O_RDWR).map(|file| (file, true));
    }
    match open(mac::O_RDWR | mac::O_CREAT | mac::O_EXCL) {
        Ok(file) => {
            file.set_len(size)?;
            Ok((file, false))
        }
        Err(error) if error.raw_os_error() == Some(mac::EEXIST) => {
            open(mac::O_RDWR).map(|file| (file, true))
        }
        Err(error) => Err(error),
    }
}

const PAGE_NOACCESS: u32 = 1;
const PAGE_READONLY: u32 = 2;
const PAGE_READWRITE: u32 = 4;
const PAGE_WRITECOPY: u32 = 8;
const PAGE_EXECUTE: u32 = 0x10;
const PAGE_EXECUTE_READ: u32 = 0x20;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;

fn create_mapping(file: usize, protect: u32, high: u32, low: u32, name: Option<String>) -> usize {
    let size = (high as u64) << 32 | low as u64;
    let protect = protect & 0xff;
    let writable = matches!(
        protect,
        PAGE_READWRITE | PAGE_EXECUTE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_WRITECOPY
    );
    let executable = protect >= PAGE_EXECUTE;
    let name = name.filter(|name| !name.is_empty());
    if file == INVALID_HANDLE_VALUE {
        // Memory that other processes can open by name.
        if size == 0 {
            return fail(ERROR_INVALID_PARAMETER, 0);
        }
        if let Some(name) = &name
            && let Some(object) = lock(&NAMED).get(&object_name(name)).and_then(Weak::upgrade)
        {
            let any: Arc<dyn Any + Send + Sync> = object.clone();
            if !any.is::<Mapping>() {
                return fail(ERROR_INVALID_HANDLE, 0);
            }
            set_last_error(ERROR_ALREADY_EXISTS);
            return handles::insert(object);
        }
        let shared = match &name {
            Some(name) => shared_memory_name(name),
            None => {
                static UNNAMED: AtomicUsize = AtomicUsize::new(0);
                shared_memory_name(&format!(
                    "{}.{}",
                    pid(),
                    UNNAMED.fetch_add(1, Ordering::Relaxed)
                ))
            }
        };
        let (file, existed) = match shared_memory(&shared, size, true) {
            Ok(opened) => opened,
            Err(error) => return fail(file_error(&error, None), 0),
        };
        let size = match existed {
            true => file.metadata().map_or(size, |metadata| metadata.len()),
            false => size,
        };
        let shared_name = match name.is_some() && !existed {
            true => Some(shared),
            false => {
                // SAFETY: `shared` is a C string. Unnamed memory needs no name.
                if name.is_none() {
                    unsafe { mac::shm_unlink(shared.as_ptr()) };
                }
                None
            }
        };
        let mapping = Mapping {
            file,
            size,
            writable,
            executable,
            shared_name,
        };
        let handle = create_named(name, || mapping);
        if existed {
            set_last_error(ERROR_ALREADY_EXISTS);
        }
        return handle;
    }
    let Some(source) = file_object(file) else {
        return fail(ERROR_INVALID_HANDLE, 0);
    };
    let Ok(copy) = source.file.try_clone() else {
        return fail(ERROR_TOO_MANY_OPEN_FILES, 0);
    };
    let length = copy.metadata().map_or(0, |metadata| metadata.len());
    let size = match size {
        0 if length == 0 => return fail(ERROR_FILE_INVALID, 0),
        0 => length,
        // Windows makes the file bigger to fit.
        _ if size > length && writable => match copy.set_len(size) {
            Ok(()) => size,
            Err(error) => return fail(file_error(&error, None), 0),
        },
        _ => size,
    };
    create_named(name, || Mapping {
        file: copy,
        size,
        writable,
        executable,
        shared_name: None,
    })
}

unsafe extern "win64" fn CreateFileMappingA(
    file: usize,
    _: usize,
    protect: u32,
    high: u32,
    low: u32,
    name: *const u8,
) -> usize {
    create_mapping(file, protect, high, low, unsafe { ansi(name) })
}

unsafe extern "win64" fn CreateFileMappingW(
    file: usize,
    _: usize,
    protect: u32,
    high: u32,
    low: u32,
    name: *const u16,
) -> usize {
    create_mapping(file, protect, high, low, unsafe { wide(name) })
}

fn open_mapping(name: Option<String>) -> usize {
    let Some(name) = name else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    if let Some(object) = lock(&NAMED)
        .get(&object_name(&name))
        .and_then(Weak::upgrade)
    {
        let any: Arc<dyn Any + Send + Sync> = object.clone();
        return match any.is::<Mapping>() {
            true => handles::insert(object),
            false => fail(ERROR_INVALID_HANDLE, 0),
        };
    }
    // Another process may have made it.
    match shared_memory(&shared_memory_name(&name), 0, false) {
        Ok((file, _)) => {
            let size = file.metadata().map_or(0, |metadata| metadata.len());
            let mapping = Mapping {
                file,
                size,
                writable: true,
                executable: false,
                shared_name: None,
            };
            create_named(Some(name), || mapping)
        }
        Err(_) => fail(ERROR_FILE_NOT_FOUND, 0),
    }
}

unsafe extern "win64" fn OpenFileMappingA(_access: u32, _inherit: Bool, name: *const u8) -> usize {
    open_mapping(unsafe { ansi(name) })
}

unsafe extern "win64" fn OpenFileMappingW(_access: u32, _inherit: Bool, name: *const u16) -> usize {
    open_mapping(unsafe { wide(name) })
}

/// The views that `MapViewOfFile` made, by address, with their sizes.
static VIEWS: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

const FILE_MAP_COPY: u32 = 1;
const FILE_MAP_WRITE: u32 = 2;
const FILE_MAP_EXECUTE: u32 = 0x20;
/// Windows maps files in steps of this many bytes.
const ALLOCATION_GRANULARITY: usize = 0x10000;
const PAGE_SIZE: usize = 0x1000;

unsafe extern "win64" fn MapViewOfFileEx(
    mapping: usize,
    access: u32,
    high: u32,
    low: u32,
    size: usize,
    address: usize,
) -> usize {
    let Some(mapping) = handles::get_as::<Mapping>(mapping) else {
        return fail(ERROR_INVALID_HANDLE, 0);
    };
    let offset = (high as u64) << 32 | low as u64;
    if !offset.is_multiple_of(ALLOCATION_GRANULARITY as u64) {
        return fail(ERROR_MAPPED_ALIGNMENT, 0);
    }
    let size = match size {
        0 => mapping.size.saturating_sub(offset) as usize,
        _ => size,
    };
    if size == 0 || offset + size as u64 > mapping.size {
        return fail(ERROR_ACCESS_DENIED, 0);
    }
    // FILE_MAP_ALL_ACCESS has the FILE_MAP_COPY bit too, so only that alone
    // asks for copy-on-write.
    let copy = access & !FILE_MAP_EXECUTE == FILE_MAP_COPY;
    let write = access & FILE_MAP_WRITE != 0 || copy;
    if write && !mapping.writable && !copy {
        return fail(ERROR_ACCESS_DENIED, 0);
    }
    let mut protection = mac::PROT_READ;
    if write {
        protection |= mac::PROT_WRITE;
    }
    if access & FILE_MAP_EXECUTE != 0 && mapping.executable {
        protection |= mac::PROT_EXEC;
    }
    // A view can only go where nothing is, on a 64 KB boundary. Without
    // MAP_FIXED, macOS treats the address as a hint and never replaces
    // memory that's in use.
    if !address.is_multiple_of(ALLOCATION_GRANULARITY) {
        return fail(ERROR_MAPPED_ALIGNMENT, 0);
    }
    let flags = match copy {
        true => mac::MAP_PRIVATE,
        false => mac::MAP_SHARED,
    };
    // SAFETY: a new mapping of a file this owns.
    let view = unsafe {
        mac::mmap(
            address as *mut c_void,
            size,
            protection,
            flags,
            mapping.file.as_raw_fd(),
            offset as i64,
        )
    };
    if view == mac::MAP_FAILED {
        return fail(ERROR_NOT_ENOUGH_MEMORY, 0);
    }
    if address != 0 && view as usize != address {
        // SAFETY: this was just mapped, and nothing has it.
        unsafe { mac::munmap(view, size) };
        return fail(ERROR_INVALID_ADDRESS, 0);
    }
    lock(&VIEWS).insert(view as usize, size);
    view as usize
}

unsafe extern "win64" fn MapViewOfFile(
    mapping: usize,
    access: u32,
    high: u32,
    low: u32,
    size: usize,
) -> usize {
    unsafe { MapViewOfFileEx(mapping, access, high, low, size, 0) }
}

/// The view that has `address`, if there is one.
fn view_at(address: usize) -> Option<(usize, usize)> {
    let views = lock(&VIEWS);
    let (&start, &size) = views.range(..=address).next_back()?;
    (address < start + size).then_some((start, size))
}

unsafe extern "win64" fn UnmapViewOfFile(address: usize) -> Bool {
    let Some((start, size)) = view_at(address) else {
        return fail(ERROR_INVALID_ADDRESS, FALSE);
    };
    lock(&VIEWS).remove(&start);
    // SAFETY: this was mapped by MapViewOfFile.
    unsafe { mac::munmap(start as *mut c_void, size) };
    TRUE
}

unsafe extern "win64" fn FlushViewOfFile(address: usize, size: usize) -> Bool {
    let Some((start, length)) = view_at(address) else {
        return fail(ERROR_INVALID_ADDRESS, FALSE);
    };
    let page = address & !(PAGE_SIZE - 1);
    let end = match size {
        0 => start + length,
        _ => (address + size).min(start + length),
    };
    // SAFETY: the range is inside a view.
    unsafe { mac::msync(page as *mut c_void, end - page, mac::MS_SYNC) };
    TRUE
}

// ---- Consoles ----

const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;

fn standard_index(which: u32) -> Option<usize> {
    match which {
        STD_INPUT_HANDLE => Some(0),
        STD_OUTPUT_HANDLE => Some(1),
        STD_ERROR_HANDLE => Some(2),
        _ => None,
    }
}

unsafe extern "win64" fn GetStdHandle(which: u32) -> usize {
    match standard_index(which) {
        Some(index) => standard_handle(index),
        None => fail(ERROR_INVALID_HANDLE, INVALID_HANDLE_VALUE),
    }
}

unsafe extern "win64" fn SetStdHandle(which: u32, handle: usize) -> Bool {
    match standard_index(which) {
        Some(index) => {
            STANDARD[index].store(handle, Ordering::SeqCst);
            TRUE
        }
        None => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

/// Consoles take UTF-8, like the Mac's Terminal.
unsafe extern "win64" fn GetConsoleCP() -> u32 {
    CP_UTF8
}

unsafe extern "win64" fn GetConsoleOutputCP() -> u32 {
    CP_UTF8
}

fn console(handle: usize) -> Option<Arc<FileObject>> {
    file_object(handle).filter(|file| file.kind == FileKind::Console)
}

unsafe extern "win64" fn GetConsoleMode(handle: usize, mode: *mut u32) -> Bool {
    match console(handle) {
        Some(_) => {
            // Processed, line and echo input, or processed output that wraps.
            unsafe { set(mode, 3) };
            TRUE
        }
        None => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

unsafe extern "win64" fn SetConsoleMode(handle: usize, _mode: u32) -> Bool {
    match console(handle) {
        Some(_) => TRUE,
        None => fail(ERROR_INVALID_HANDLE, FALSE),
    }
}

fn write_console(handle: usize, text: &[u8]) -> Bool {
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    match (&file.file).write_all(text) {
        Ok(()) => TRUE,
        Err(error) => fail(file_error(&error, None), FALSE),
    }
}

unsafe extern "win64" fn WriteConsoleA(
    handle: usize,
    text: *const u8,
    length: u32,
    written: *mut u32,
    _: usize,
) -> Bool {
    let text = unsafe { ansi_slice(text, length as i32) };
    unsafe { set(written, length) };
    write_console(handle, text)
}

unsafe extern "win64" fn WriteConsoleW(
    handle: usize,
    text: *const u16,
    length: u32,
    written: *mut u32,
    _: usize,
) -> Bool {
    let text = String::from_utf16_lossy(unsafe { wide_slice(text, length as i32) });
    unsafe { set(written, length) };
    write_console(handle, text.as_bytes())
}

unsafe extern "win64" fn ReadConsoleW(
    handle: usize,
    buffer: *mut u16,
    length: u32,
    read: *mut u32,
    _: usize,
) -> Bool {
    let Some(file) = file_object(handle) else {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    };
    // UTF-8 takes at most 3 bytes for each UTF-16 unit.
    let mut bytes = vec![0; length as usize];
    let count = match (&file.file).read(&mut bytes) {
        Ok(count) => count,
        Err(error) => return fail(file_error(&error, None), FALSE),
    };
    let text = to_wide(&String::from_utf8_lossy(&bytes[..count]));
    let count = text.len().min(length as usize);
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr(), buffer, count);
        set(read, count as u32);
    }
    TRUE
}

unsafe extern "win64" fn AttachConsole(_process: u32) -> Bool {
    fail(ERROR_INVALID_HANDLE, FALSE)
}

unsafe extern "win64" fn AllocConsole() -> Bool {
    TRUE
}

unsafe extern "win64" fn FreeConsole() -> Bool {
    TRUE
}

unsafe extern "win64" fn SetConsoleCtrlHandler(_handler: usize, _add: Bool) -> Bool {
    TRUE
}

// ---- Virtual memory ----

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const MEM_FREE: u32 = 0x10000;
const MEM_PRIVATE: u32 = 0x20000;
const MEM_MAPPED: u32 = 0x40000;
const MEM_IMAGE: u32 = 0x100_0000;
const MEM_RESET: u32 = 0x80000;
const MEM_RESET_UNDO: u32 = 0x100_0000;

/// Memory that `VirtualAlloc` reserved, with each page's Windows protection,
/// or 0 for pages that aren't committed.
struct Region {
    size: usize,
    protect: u32,
    pages: Vec<u32>,
}

static REGIONS: Mutex<BTreeMap<usize, Region>> = Mutex::new(BTreeMap::new());

/// The macOS protection for a Windows one, or `None` if it isn't valid.
fn protection(protect: u32) -> Option<c_int> {
    use mac::{PROT_EXEC as X, PROT_NONE, PROT_READ as R, PROT_WRITE as W};
    // Guard pages work like normal ones, since nothing here grows stacks.
    Some(match protect & 0xff {
        PAGE_NOACCESS => PROT_NONE,
        PAGE_READONLY => R,
        PAGE_READWRITE | PAGE_WRITECOPY => R | W,
        PAGE_EXECUTE | PAGE_EXECUTE_READ => R | X,
        PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY => R | W | X,
        _ => return None,
    })
}

/// The Windows protection for a macOS one.
fn windows_protection(protection: i32) -> u32 {
    match protection & 7 {
        0 => PAGE_NOACCESS,
        1 => PAGE_READONLY,
        2 | 3 => PAGE_READWRITE,
        4 => PAGE_EXECUTE,
        5 => PAGE_EXECUTE_READ,
        _ => PAGE_EXECUTE_READWRITE,
    }
}

fn round_up(value: usize, step: usize) -> usize {
    value.div_ceil(step) * step
}

/// The macOS memory region at or after `address`: its start, size and
/// protection.
fn mach_region(address: usize) -> Option<(usize, usize, i32)> {
    let mut start = address as u64;
    let mut size = 0u64;
    let mut info = [0i32; mac::REGION_BASIC_INFO_COUNT as usize];
    let mut count = mac::REGION_BASIC_INFO_COUNT;
    let mut object = 0;
    // SAFETY: `info` is a vm_region_basic_info_64.
    let failed = unsafe {
        mac::mach_vm_region(
            mac::mach_task_self_,
            &mut start,
            &mut size,
            mac::REGION_BASIC_INFO,
            info.as_mut_ptr(),
            &mut count,
            &mut object,
        )
    };
    (failed == 0).then_some((start as usize, size as usize, info[0]))
}

/// Reserves address space, 64 KB aligned like Windows.
fn reserve(address: usize, size: usize, protect: u32) -> Result<usize, u32> {
    let anonymous = mac::MAP_PRIVATE | mac::MAP_ANON;
    let (base, size) = if address != 0 {
        let base = address & !(ALLOCATION_GRANULARITY - 1);
        let size = round_up(address + size - base, PAGE_SIZE);
        if lock(&REGIONS)
            .range(..base + size)
            .next_back()
            .is_some_and(|(&start, region)| start + region.size > base)
        {
            return Err(ERROR_INVALID_ADDRESS);
        }
        // SAFETY: a new mapping, which macOS puts elsewhere if that's taken.
        let mapped =
            unsafe { mac::mmap(base as *mut c_void, size, mac::PROT_NONE, anonymous, -1, 0) };
        if mapped == mac::MAP_FAILED {
            return Err(ERROR_NOT_ENOUGH_MEMORY);
        }
        if mapped as usize != base {
            unsafe { mac::munmap(mapped, size) };
            return Err(ERROR_INVALID_ADDRESS);
        }
        (base, size)
    } else {
        let size = round_up(size, PAGE_SIZE);
        let total = size + ALLOCATION_GRANULARITY;
        // SAFETY: a new mapping, trimmed to the aligned part below.
        let mapped = unsafe { mac::mmap(ptr::null_mut(), total, mac::PROT_NONE, anonymous, -1, 0) };
        if mapped == mac::MAP_FAILED {
            return Err(ERROR_NOT_ENOUGH_MEMORY);
        }
        let start = mapped as usize;
        let base = round_up(start, ALLOCATION_GRANULARITY);
        unsafe {
            if base > start {
                mac::munmap(start as *mut c_void, base - start);
            }
            let end = base + size;
            if start + total > end {
                mac::munmap(end as *mut c_void, start + total - end);
            }
        }
        (base, size)
    };
    let region = Region {
        size,
        protect,
        pages: vec![0; size / PAGE_SIZE],
    };
    lock(&REGIONS).insert(base, region);
    Ok(base)
}

/// The region that has `address`, as its base.
fn region_at(regions: &BTreeMap<usize, Region>, address: usize) -> Option<usize> {
    let (&base, region) = regions.range(..=address).next_back()?;
    (address < base + region.size).then_some(base)
}

/// Commits pages that are reserved. Returns the first page's address.
fn commit(address: usize, size: usize, protect: u32) -> Result<usize, u32> {
    let prot = protection(protect).ok_or(ERROR_INVALID_PARAMETER)?;
    let start = address & !(PAGE_SIZE - 1);
    let end = round_up(address + size, PAGE_SIZE);
    let mut regions = lock(&REGIONS);
    let base = region_at(&regions, start).ok_or(ERROR_INVALID_ADDRESS)?;
    let region = regions.get_mut(&base).expect("found above");
    if end > base + region.size {
        return Err(ERROR_INVALID_ADDRESS);
    }
    // SAFETY: the pages are part of a reservation.
    if unsafe { mac::mprotect(start as *mut c_void, end - start, prot) } != 0 {
        return Err(ERROR_INVALID_ADDRESS);
    }
    for page in &mut region.pages[(start - base) / PAGE_SIZE..(end - base) / PAGE_SIZE] {
        *page = protect;
    }
    Ok(start)
}

unsafe extern "win64" fn VirtualAlloc(
    address: usize,
    size: usize,
    kind: u32,
    protect: u32,
) -> usize {
    if size == 0 || protection(protect).is_none() && kind & (MEM_RESET | MEM_RESET_UNDO) == 0 {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    if kind & MEM_RESET != 0 {
        let start = round_up(address, PAGE_SIZE);
        let end = (address + size) & !(PAGE_SIZE - 1);
        if end > start {
            // SAFETY: the game says it no longer needs what's there.
            unsafe { mac::madvise(start as *mut c_void, end - start, mac::MADV_FREE) };
        }
        return address;
    }
    if kind & MEM_RESET_UNDO != 0 {
        return address;
    }
    let result = if kind & MEM_RESERVE != 0 || address == 0 {
        reserve(address, size, protect).and_then(|base| match kind & MEM_COMMIT {
            0 => Ok(base),
            _ => commit(address.max(base), size, protect).map(|_| base),
        })
    } else if kind & MEM_COMMIT != 0 {
        commit(address, size, protect)
    } else {
        Err(ERROR_INVALID_PARAMETER)
    };
    match result {
        Ok(address) => address,
        Err(code) => fail(code, 0),
    }
}

unsafe extern "win64" fn VirtualFree(address: usize, size: usize, kind: u32) -> Bool {
    let mut regions = lock(&REGIONS);
    let Some(base) = region_at(&regions, address) else {
        return fail(ERROR_INVALID_ADDRESS, FALSE);
    };
    if kind & MEM_RELEASE != 0 {
        if size != 0 || address != base {
            return fail(ERROR_INVALID_PARAMETER, FALSE);
        }
        let region = regions.remove(&base).expect("found above");
        // SAFETY: the game is done with all of it.
        unsafe { mac::munmap(base as *mut c_void, region.size) };
        return TRUE;
    }
    if kind & MEM_DECOMMIT == 0 {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    let region = regions.get_mut(&base).expect("found above");
    let start = address & !(PAGE_SIZE - 1);
    let end = match size {
        0 => base + region.size,
        _ => round_up(address + size, PAGE_SIZE).min(base + region.size),
    };
    // A fresh mapping in the same place drops the contents, which come back
    // as zeros if they're committed again.
    let flags = mac::MAP_PRIVATE | mac::MAP_ANON | mac::MAP_FIXED;
    // SAFETY: the pages are part of a reservation.
    unsafe {
        mac::mmap(
            start as *mut c_void,
            end - start,
            mac::PROT_NONE,
            flags,
            -1,
            0,
        )
    };
    for page in &mut region.pages[(start - base) / PAGE_SIZE..(end - base) / PAGE_SIZE] {
        *page = 0;
    }
    TRUE
}

unsafe extern "win64" fn VirtualProtect(
    address: usize,
    size: usize,
    protect: u32,
    old: *mut u32,
) -> Bool {
    let Some(prot) = protection(protect) else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    if old.is_null() {
        return fail(ERROR_NOACCESS, FALSE);
    }
    let start = address & !(PAGE_SIZE - 1);
    let end = round_up(address + size.max(1), PAGE_SIZE);
    // The lock stays held until both the memory and the record of it have
    // changed, so VirtualQuery and other threads never see them disagree.
    let mut regions = lock(&REGIONS);
    // SAFETY: the game is changing its own memory.
    let change = || unsafe { mac::mprotect(start as *mut c_void, end - start, prot) } == 0;
    let previous = match region_at(&regions, start) {
        Some(base) => {
            let region = regions.get_mut(&base).expect("found above");
            if end > base + region.size {
                return fail(ERROR_INVALID_ADDRESS, FALSE);
            }
            let pages = &mut region.pages[(start - base) / PAGE_SIZE..(end - base) / PAGE_SIZE];
            if pages.contains(&0) || !change() {
                return fail(ERROR_INVALID_ADDRESS, FALSE);
            }
            let previous = pages[0];
            pages.fill(protect);
            previous
        }
        // Memory that something else mapped, such as the game's code.
        None => match mach_region(start) {
            Some((region, _, previous)) if region <= start && change() => {
                windows_protection(previous)
            }
            _ => return fail(ERROR_INVALID_ADDRESS, FALSE),
        },
    };
    drop(regions);
    unsafe { *old = previous };
    TRUE
}

/// Fills in a MEMORY_BASIC_INFORMATION.
unsafe extern "win64" fn VirtualQuery(address: usize, info: usize, length: usize) -> usize {
    const SIZE: usize = 48;
    if length < SIZE {
        return fail(ERROR_BAD_LENGTH, 0);
    }
    let page = address & !(PAGE_SIZE - 1);
    let regions = lock(&REGIONS);
    let (base, allocation, allocation_protect, size, state, protect, kind) =
        if let Some(region_base) = region_at(&regions, page) {
            let region = &regions[&region_base];
            let first = (page - region_base) / PAGE_SIZE;
            let protect = region.pages[first];
            let same = region.pages[first..]
                .iter()
                .take_while(|&&other| other == protect)
                .count();
            let state = if protect == 0 {
                MEM_RESERVE
            } else {
                MEM_COMMIT
            };
            (
                page,
                region_base,
                region.protect,
                same * PAGE_SIZE,
                state,
                protect,
                MEM_PRIVATE,
            )
        } else if let Some((module, module_size)) = loader::module_range(page) {
            // A module's image: its sections can differ in protection.
            let (start, size, prot) = mach_region(page)
                .filter(|&(start, _, _)| start <= page)
                .unwrap_or((page, PAGE_SIZE, mac::PROT_READ));
            let protect = windows_protection(prot);
            let end = (start + size).min(module + module_size);
            (
                page,
                module,
                PAGE_EXECUTE_WRITECOPY,
                end.saturating_sub(page).max(PAGE_SIZE),
                MEM_COMMIT,
                protect,
                MEM_IMAGE,
            )
        } else if let Some((start, size)) = view_at(page) {
            (
                page,
                start,
                PAGE_READWRITE,
                start + size - page,
                MEM_COMMIT,
                PAGE_READWRITE,
                MEM_MAPPED,
            )
        } else {
            match mach_region(page) {
                Some((start, size, prot)) if start <= page => {
                    let protect = windows_protection(prot);
                    (
                        page,
                        start,
                        protect,
                        start + size - page,
                        MEM_COMMIT,
                        protect,
                        MEM_PRIVATE,
                    )
                }
                // Nothing's there, up to the next region.
                Some((start, _, _)) => (page, 0, 0, start - page, MEM_FREE, PAGE_NOACCESS, 0),
                None if page < 0x7fff_ffff_0000 => (
                    page,
                    0,
                    0,
                    0x7fff_ffff_0000 - page,
                    MEM_FREE,
                    PAGE_NOACCESS,
                    0,
                ),
                None => return fail(ERROR_INVALID_PARAMETER, 0),
            }
        };
    unsafe {
        write_at(info, 0, base);
        write_at(info, 8, allocation);
        write_at(info, 16, allocation_protect);
        write_at(info, 20, 0u32);
        write_at(info, 24, size);
        write_at(info, 32, state);
        write_at(info, 36, protect);
        write_at(info, 40, kind);
        write_at(info, 44, 0u32);
    }
    SIZE
}

// ---- Heaps ----

const HEAP_ZERO_MEMORY: u32 = 8;
const HEAP_REALLOC_IN_PLACE_ONLY: u32 = 0x10;

/// Each block starts with its size and this, so `HeapSize` is exact and
/// `HeapFree` knows which blocks are its own.
const HEAP_MAGIC: usize = 0x6a75_7374_4865_6170;
const HEAP_HEADER: usize = 16;

/// Allocates like `HeapAlloc`, which other DLLs can use too. The memory is
/// 16-byte aligned.
pub fn heap_alloc(size: usize, zero: bool) -> *mut u8 {
    let Some(total) = size.checked_add(HEAP_HEADER) else {
        return ptr::null_mut();
    };
    // SAFETY: malloc and calloc take sizes.
    let block = unsafe {
        match zero {
            true => mac::calloc(1, total),
            false => mac::malloc(total),
        }
    } as *mut usize;
    if block.is_null() {
        return ptr::null_mut();
    }
    unsafe {
        block.write(size);
        block.add(1).write(HEAP_MAGIC);
        (block as *mut u8).add(HEAP_HEADER)
    }
}

/// The start of a block from [`heap_alloc`], or `None` if it isn't one.
unsafe fn heap_block(pointer: *const u8) -> Option<*mut usize> {
    if pointer.is_null() || !(pointer as usize).is_multiple_of(16) {
        return None;
    }
    let block = unsafe { pointer.sub(HEAP_HEADER) } as *mut usize;
    (unsafe { block.add(1).read() } == HEAP_MAGIC).then_some(block)
}

/// Frees memory from [`heap_alloc`]. Returns false if it isn't from there.
///
/// # Safety
/// `pointer` must be null or point to memory with 16 readable bytes before
/// it.
pub unsafe fn heap_free(pointer: *mut u8) -> bool {
    match unsafe { heap_block(pointer) } {
        Some(block) => {
            unsafe {
                block.add(1).write(0);
                mac::free(block.cast());
            }
            true
        }
        None => false,
    }
}

/// The size asked for when a block from [`heap_alloc`] was made.
///
/// # Safety
/// As for [`heap_free`].
pub unsafe fn heap_size(pointer: *const u8) -> Option<usize> {
    unsafe { heap_block(pointer).map(|block| block.read()) }
}

unsafe fn heap_realloc(pointer: *mut u8, size: usize, flags: u32) -> *mut u8 {
    let Some(block) = (unsafe { heap_block(pointer) }) else {
        return ptr::null_mut();
    };
    let Some(total) = size.checked_add(HEAP_HEADER) else {
        return ptr::null_mut();
    };
    let old = unsafe { block.read() };
    let block = if flags & HEAP_REALLOC_IN_PLACE_ONLY != 0 {
        // SAFETY: `block` is from malloc.
        if unsafe { mac::malloc_size(block.cast()) } < total {
            return ptr::null_mut();
        }
        block
    } else {
        // SAFETY: `block` is from malloc.
        let moved = unsafe { mac::realloc(block.cast(), total) } as *mut usize;
        if moved.is_null() {
            return ptr::null_mut();
        }
        moved
    };
    unsafe {
        block.write(size);
        let data = (block as *mut u8).add(HEAP_HEADER);
        if flags & HEAP_ZERO_MEMORY != 0 && size > old {
            ptr::write_bytes(data.add(old), 0, size - old);
        }
        data
    }
}

/// What `GetProcessHeap` returns. Every heap uses the same allocator.
static PROCESS_HEAP: u64 = 0;

unsafe extern "win64" fn GetProcessHeap() -> usize {
    &raw const PROCESS_HEAP as usize
}

unsafe extern "win64" fn HeapCreate(_options: u32, _initial: usize, _maximum: usize) -> usize {
    Box::into_raw(Box::new(0u64)) as usize
}

/// Blocks from a destroyed heap stay allocated, which costs little since
/// heaps are rarely destroyed.
unsafe extern "win64" fn HeapDestroy(heap: usize) -> Bool {
    if heap == 0 || heap == &raw const PROCESS_HEAP as usize {
        return fail(ERROR_INVALID_HANDLE, FALSE);
    }
    // SAFETY: HeapCreate made it.
    drop(unsafe { Box::from_raw(heap as *mut u64) });
    TRUE
}

unsafe extern "win64" fn HeapAlloc(_heap: usize, flags: u32, size: usize) -> *mut u8 {
    let pointer = heap_alloc(size, flags & HEAP_ZERO_MEMORY != 0);
    if pointer.is_null() {
        set_last_error(ERROR_NOT_ENOUGH_MEMORY);
    }
    pointer
}

unsafe extern "win64" fn HeapFree(_heap: usize, _flags: u32, pointer: *mut u8) -> Bool {
    if pointer.is_null() || unsafe { heap_free(pointer) } {
        return TRUE;
    }
    fail(ERROR_INVALID_PARAMETER, FALSE)
}

unsafe extern "win64" fn HeapReAlloc(
    _heap: usize,
    flags: u32,
    pointer: *mut u8,
    size: usize,
) -> *mut u8 {
    let moved = unsafe { heap_realloc(pointer, size, flags) };
    if moved.is_null() {
        set_last_error(ERROR_NOT_ENOUGH_MEMORY);
    }
    moved
}

unsafe extern "win64" fn HeapSize(_heap: usize, _flags: u32, pointer: *const u8) -> usize {
    unsafe { heap_size(pointer) }.unwrap_or_else(|| fail(ERROR_INVALID_PARAMETER, usize::MAX))
}

unsafe extern "win64" fn HeapValidate(_heap: usize, _flags: u32, pointer: *const u8) -> Bool {
    (pointer.is_null() || unsafe { heap_block(pointer) }.is_some()) as Bool
}

unsafe extern "win64" fn HeapCompact(_heap: usize, _flags: u32) -> usize {
    0
}

unsafe extern "win64" fn HeapSetInformation(
    _heap: usize,
    _class: u32,
    _info: usize,
    _length: usize,
) -> Bool {
    TRUE
}

/// GMEM_ZEROINIT and LMEM_ZEROINIT.
const ZERO_INIT: u32 = 0x40;
/// GMEM_MOVEABLE and LMEM_MOVEABLE.
const MOVEABLE: u32 = 2;

/// Each moveable block's handle and where its memory is now. A handle keeps
/// its value when its memory moves, as Windows' does, so a stream from
/// CreateStreamOnHGlobal can grow the game's memory. Fixed memory's handles
/// are its pointers.
static MOVEABLE_BLOCKS: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

fn moveable_blocks() -> MutexGuard<'static, BTreeMap<usize, usize>> {
    MOVEABLE_BLOCKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The memory for `handle`: where a moveable block is now, or a fixed block
/// itself.
fn global_memory(handle: *const u8) -> *mut u8 {
    match moveable_blocks().get(&(handle as usize)) {
        Some(&memory) => memory as *mut u8,
        None => handle as *mut u8,
    }
}

fn heap_flags(flags: u32) -> u32 {
    if flags & ZERO_INIT != 0 {
        HEAP_ZERO_MEMORY
    } else {
        0
    }
}

unsafe extern "win64" fn GlobalAlloc(flags: u32, size: usize) -> *mut u8 {
    let memory = unsafe { HeapAlloc(0, heap_flags(flags), size) };
    if memory.is_null() || flags & MOVEABLE == 0 {
        return memory;
    }
    // Never 16-byte aligned, so never the same as a fixed block's pointer.
    static NEXT: AtomicUsize = AtomicUsize::new(0x1000);
    let handle = NEXT.fetch_add(16, Ordering::Relaxed) | 4;
    moveable_blocks().insert(handle, memory as usize);
    handle as *mut u8
}

unsafe extern "win64" fn GlobalFree(memory: *mut u8) -> *mut u8 {
    let moveable = moveable_blocks().remove(&(memory as usize));
    let block = moveable.map_or(memory, |block| block as *mut u8);
    match block.is_null() || unsafe { heap_free(block) } {
        true => ptr::null_mut(),
        false => fail(ERROR_INVALID_HANDLE, memory),
    }
}

unsafe extern "win64" fn GlobalLock(memory: *mut u8) -> *mut u8 {
    global_memory(memory)
}

unsafe extern "win64" fn GlobalUnlock(_memory: *mut u8) -> Bool {
    fail(ERROR_SUCCESS, FALSE)
}

unsafe extern "win64" fn GlobalSize(memory: *const u8) -> usize {
    unsafe { heap_size(global_memory(memory)) }.unwrap_or_else(|| fail(ERROR_INVALID_HANDLE, 0))
}

unsafe extern "win64" fn GlobalReAlloc(memory: *mut u8, size: usize, flags: u32) -> *mut u8 {
    let mut blocks = moveable_blocks();
    let Some(&block) = blocks.get(&(memory as usize)) else {
        drop(blocks);
        return unsafe { HeapReAlloc(0, heap_flags(flags), memory, size) };
    };
    // A moveable block keeps its handle wherever its memory goes.
    let moved = unsafe { HeapReAlloc(0, heap_flags(flags), block as *mut u8, size) };
    if moved.is_null() {
        return ptr::null_mut();
    }
    blocks.insert(memory as usize, moved as usize);
    memory
}

/// The handle for memory that GlobalLock gave.
unsafe extern "win64" fn GlobalHandle(memory: *mut u8) -> *mut u8 {
    let blocks = moveable_blocks();
    match blocks.iter().find(|&(_, &block)| block == memory as usize) {
        Some((&handle, _)) => handle as *mut u8,
        None => memory,
    }
}

unsafe extern "win64" fn LocalAlloc(flags: u32, size: usize) -> *mut u8 {
    unsafe { GlobalAlloc(flags, size) }
}

unsafe extern "win64" fn LocalFree(memory: *mut u8) -> *mut u8 {
    unsafe { GlobalFree(memory) }
}

unsafe extern "win64" fn LocalReAlloc(memory: *mut u8, size: usize, flags: u32) -> *mut u8 {
    unsafe { GlobalReAlloc(memory, size, flags) }
}

unsafe extern "win64" fn LocalSize(memory: *const u8) -> usize {
    unsafe { GlobalSize(memory) }
}

unsafe extern "win64" fn LocalLock(memory: *mut u8) -> *mut u8 {
    unsafe { GlobalLock(memory) }
}

unsafe extern "win64" fn LocalUnlock(_memory: *mut u8) -> Bool {
    fail(ERROR_SUCCESS, FALSE)
}

/// The Mac's memory: how much there is, and how much is free.
fn memory_status() -> (u64, u64) {
    let total = mac::sysctl_number("hw.memsize").unwrap_or(16 << 30);
    let mut stats = [0i32; mac::HOST_VM_INFO64_COUNT as usize];
    let mut count = mac::HOST_VM_INFO64_COUNT;
    let mut page: usize = 0;
    // SAFETY: `stats` is a vm_statistics64.
    let failed = unsafe {
        let host = mac::mach_host_self();
        host_page_size(host, &mut page) != 0
            || mac::host_statistics64(host, mac::HOST_VM_INFO64, stats.as_mut_ptr(), &mut count)
                != 0
    };
    if failed {
        return (total, total / 2);
    }
    (total, available_memory(total, page as u64, &stats))
}

/// How much of the Mac's memory is available, from its vm_statistics64.
fn available_memory(total: u64, page: u64, stats: &[i32]) -> u64 {
    let count = |i: usize| stats[i] as u32 as u64;
    // The free count includes the speculative pages already.
    let (free, inactive, wired, purgeable) = (count(0), count(2), count(3), count(22));
    let (compressor, anonymous) = (count(32), count(35));
    // Like Activity Monitor: all but wired, compressed and programs' own
    // memory, so files macOS caches count, as Windows counts its standby
    // list. Just Cause 3 warns that memory is low below 6 GB.
    let used = (wired + compressor + anonymous.saturating_sub(purgeable)) * page;
    let reclaimable = (free + inactive + purgeable) * page;
    total.saturating_sub(used).max(reclaimable).min(total)
}

/// For tests.
pub mod testing {
    /// How much memory is available, from a vm_statistics64 as
    /// host_statistics64 fills it.
    pub fn available_memory(total: u64, page: u64, stats: &[i32]) -> u64 {
        super::available_memory(total, page, stats)
    }
}

unsafe extern "C" {
    fn host_page_size(host: u32, size: *mut usize) -> c_int;
}

/// Windows lets 64-bit programs use 128 TB of addresses.
const TOTAL_VIRTUAL: u64 = 0x7fff_fffe_0000;

unsafe extern "win64" fn GlobalMemoryStatusEx(status: usize) -> Bool {
    if unsafe { read_at::<u32>(status, 0) } != 64 {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    let (total, available) = memory_status();
    unsafe {
        write_at(status, 4, (100 - available * 100 / total.max(1)) as u32);
        write_at(status, 8, total);
        write_at(status, 16, available);
        write_at(status, 24, total * 2);
        write_at(status, 32, available + total);
        write_at(status, 40, TOTAL_VIRTUAL);
        write_at(status, 48, TOTAL_VIRTUAL - (8 << 30));
        write_at(status, 56, 0u64);
    }
    TRUE
}

unsafe extern "win64" fn GlobalMemoryStatus(status: usize) {
    let (total, available) = memory_status();
    unsafe {
        write_at(status, 0, 56u32);
        write_at(status, 4, (100 - available * 100 / total.max(1)) as u32);
        write_at(status, 8, total);
        write_at(status, 16, available);
        write_at(status, 24, total * 2);
        write_at(status, 32, available + total);
        write_at(status, 40, TOTAL_VIRTUAL);
        write_at(status, 48, TOTAL_VIRTUAL - (8 << 30));
    }
}

/// Whether memory can be read, checked by copying it somewhere safe.
fn readable(address: usize, size: usize) -> bool {
    let mut buffer = [0u8; 4096];
    (0..size).step_by(buffer.len()).all(|offset| {
        let part = (size - offset).min(buffer.len());
        copy_memory(address + offset, buffer.as_mut_ptr() as usize, part) == part
    })
}

unsafe extern "win64" fn IsBadReadPtr(address: usize, size: usize) -> Bool {
    (size != 0 && !readable(address, size)) as Bool
}

unsafe extern "win64" fn IsBadWritePtr(address: usize, size: usize) -> Bool {
    if size == 0 {
        return FALSE;
    }
    let writable = |protection: i32| protection & 2 != 0;
    let mut at = address;
    while at < address + size {
        match mach_region(at) {
            Some((start, length, protection)) if start <= at && writable(protection) => {
                at = start + length
            }
            _ => return TRUE,
        }
    }
    FALSE
}

// ---- Time ----

/// A SYSTEMTIME: year, month, day of the week, day, hour, minute, second
/// and millisecond.
type Fields = [u16; 8];

/// The year, month and day for days since 1970.
fn civil(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    let year = year_of_era + era * 400 + (month <= 2) as i64;
    (year, month, day)
}

/// Days since 1970 for a year, month and day.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - (month <= 2) as i64;
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month = month as i64;
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn fields(file_time: u64) -> Fields {
    let since = file_time as i64 - FILE_TIME_1970 as i64;
    let days = since.div_euclid(864_000_000_000);
    let rest = since.rem_euclid(864_000_000_000) as u64;
    let (year, month, day) = civil(days);
    [
        year as u16,
        month as u16,
        (days + 4).rem_euclid(7) as u16,
        day as u16,
        (rest / 36_000_000_000) as u16,
        (rest / 600_000_000 % 60) as u16,
        (rest / 10_000_000 % 60) as u16,
        (rest / 10_000 % 1000) as u16,
    ]
}

fn from_fields(fields: &Fields) -> Option<u64> {
    let [year, month, _, day, hour, minute, second, millisecond] = *fields;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return None,
    };
    if !(1601..=30827).contains(&year)
        || day == 0
        || day > days_in_month
        || hour > 23
        || minute > 59
        || second > 59
        || millisecond > 999
    {
        return None;
    }
    let days = days_from_civil(year as i64, month as u32, day as u32);
    let milliseconds =
        ((hour as i64 * 60 + minute as i64) * 60 + second as i64) * 1000 + millisecond as i64;
    Some((FILE_TIME_1970 as i64 + days * 864_000_000_000 + milliseconds * 10_000) as u64)
}

/// The Mac's offset from UTC at a time, in seconds, and its zone's name.
fn local_offset(file_time: u64) -> (i64, String) {
    let seconds = (file_time as i64 - FILE_TIME_1970 as i64).div_euclid(10_000_000);
    let mut tm = mac::Tm::default();
    // SAFETY: `tm` is a struct tm.
    if unsafe { mac::localtime_r(&seconds, &mut tm) }.is_null() {
        return (0, "UTC".into());
    }
    let zone = match tm.zone {
        0 => String::new(),
        // SAFETY: localtime_r points it at a C string.
        zone => unsafe { std::ffi::CStr::from_ptr(zone as *const c_char) }
            .to_string_lossy()
            .into_owned(),
    };
    (tm.gmtoff, zone)
}

fn local_file_time(utc: u64) -> u64 {
    (utc as i64 + local_offset(utc).0 * 10_000_000) as u64
}

unsafe fn put_fields(pointer: *mut u16, fields: Fields) {
    unsafe { ptr::copy_nonoverlapping(fields.as_ptr(), pointer, 8) };
}

unsafe fn read_fields(pointer: *const u16) -> Fields {
    let mut fields = [0; 8];
    unsafe { ptr::copy_nonoverlapping(pointer, fields.as_mut_ptr(), 8) };
    fields
}

unsafe extern "win64" fn GetSystemTime(time: *mut u16) {
    unsafe { put_fields(time, fields(file_time_now())) }
}

unsafe extern "win64" fn GetLocalTime(time: *mut u16) {
    unsafe { put_fields(time, fields(local_file_time(file_time_now()))) }
}

unsafe extern "win64" fn GetSystemTimeAsFileTime(time: *mut u64) {
    unsafe { set(time, file_time_now()) }
}

unsafe extern "win64" fn GetSystemTimePreciseAsFileTime(time: *mut u64) {
    unsafe { set(time, file_time_now()) }
}

unsafe extern "win64" fn NtQuerySystemTime(time: *mut u64) -> u32 {
    unsafe { set(time, file_time_now()) };
    0
}

unsafe extern "win64" fn FileTimeToSystemTime(file_time: *const u64, time: *mut u16) -> Bool {
    let file_time = unsafe { file_time.read_unaligned() };
    if file_time >= 1 << 63 {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    unsafe { put_fields(time, fields(file_time)) };
    TRUE
}

unsafe extern "win64" fn SystemTimeToFileTime(time: *const u16, file_time: *mut u64) -> Bool {
    match from_fields(&unsafe { read_fields(time) }) {
        Some(found) => {
            unsafe { set(file_time, found) };
            TRUE
        }
        None => fail(ERROR_INVALID_PARAMETER, FALSE),
    }
}

unsafe extern "win64" fn FileTimeToLocalFileTime(utc: *const u64, local: *mut u64) -> Bool {
    unsafe { set(local, local_file_time(utc.read_unaligned())) };
    TRUE
}

unsafe extern "win64" fn LocalFileTimeToFileTime(local: *const u64, utc: *mut u64) -> Bool {
    let local = unsafe { local.read_unaligned() };
    let offset = local_offset(local).0;
    unsafe { set(utc, (local as i64 - offset * 10_000_000) as u64) };
    TRUE
}

/// With no time zone, this uses the Mac's, including daylight saving time.
/// With one, it uses its bias and ignores daylight saving time.
unsafe extern "win64" fn SystemTimeToTzSpecificLocalTime(
    zone: *const u8,
    utc: *const u16,
    local: *mut u16,
) -> Bool {
    let Some(utc) = from_fields(&unsafe { read_fields(utc) }) else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    let converted = match zone.is_null() {
        true => local_file_time(utc),
        false => {
            let bias = unsafe { read_at::<i32>(zone as usize, 0) } as i64;
            (utc as i64 - bias * 600_000_000) as u64
        }
    };
    unsafe { put_fields(local, fields(converted)) };
    TRUE
}

/// Gives the Mac's current offset as the bias, with no daylight saving
/// dates, which works out the same for the current time.
unsafe extern "win64" fn GetTimeZoneInformation(zone: usize) -> u32 {
    let (offset, name) = local_offset(file_time_now());
    unsafe {
        ptr::write_bytes(zone as *mut u8, 0, 172);
        write_at(zone, 0, (-offset / 60) as i32);
        put_cut(&to_wide(&name), (zone + 4) as *mut u16, 32);
        put_cut(&to_wide(&name), (zone + 88) as *mut u16, 32);
    }
    0 // TIME_ZONE_ID_UNKNOWN
}

/// Nanoseconds from some point before this process started.
fn monotonic_nanoseconds() -> u64 {
    // SAFETY: takes a clock number.
    unsafe { mac::clock_gettime_nsec_np(mac::CLOCK_MONOTONIC_RAW) }
}

unsafe extern "win64" fn GetTickCount() -> u32 {
    (monotonic_nanoseconds() / 1_000_000) as u32
}

unsafe extern "win64" fn GetTickCount64() -> u64 {
    monotonic_nanoseconds() / 1_000_000
}

/// Ticks of 100 nanoseconds, like Windows 10.
const PERFORMANCE_FREQUENCY: u64 = 10_000_000;

unsafe extern "win64" fn QueryPerformanceCounter(counter: *mut u64) -> Bool {
    unsafe { set(counter, monotonic_nanoseconds() / 100) };
    TRUE
}

unsafe extern "win64" fn QueryPerformanceFrequency(frequency: *mut u64) -> Bool {
    unsafe { set(frequency, PERFORMANCE_FREQUENCY) };
    TRUE
}

// ---- The system ----

/// Fills in a SYSTEM_INFO.
unsafe extern "win64" fn GetSystemInfo(info: usize) {
    unsafe {
        write_at(info, 0, 9u16); // PROCESSOR_ARCHITECTURE_AMD64
        write_at(info, 2, 0u16);
        write_at(info, 4, PAGE_SIZE as u32);
        write_at(info, 8, 0x10000usize);
        write_at(info, 16, 0x7fff_fffe_ffffusize);
        write_at(info, 24, processor_mask());
        write_at(info, 32, processors());
        write_at(info, 36, 8664u32); // PROCESSOR_AMD_X8664
        write_at(info, 40, ALLOCATION_GRANULARITY as u32);
        write_at(info, 44, 6u16);
        write_at(info, 46, 0x9e0au16);
    }
}

unsafe extern "win64" fn GetNativeSystemInfo(info: usize) {
    unsafe { GetSystemInfo(info) }
}

/// Describes each processor as its own core, sharing a package, a memory
/// node and a level 3 cache, which is how games read Apple's chips.
unsafe extern "win64" fn GetLogicalProcessorInformation(buffer: usize, length: *mut u32) -> Bool {
    const ENTRY: usize = 32;
    let count = processors() as usize;
    let all = processor_mask();
    // Mask, relationship, then cache level, associativity, line size, size
    // and type for caches.
    let mut entries: Vec<(usize, u32, [u32; 5])> = Vec::new();
    for i in 0..count {
        entries.push((1 << i, 0, [0; 5]));
        entries.push((1 << i, 2, [1, 8, 64, 64 << 10, 2]));
        entries.push((1 << i, 2, [1, 8, 64, 128 << 10, 1]));
        entries.push((1 << i, 2, [2, 16, 64, 4 << 20, 0]));
    }
    entries.push((all, 2, [3, 16, 64, 16 << 20, 0]));
    entries.push((all, 3, [0; 5]));
    entries.push((all, 1, [0; 5]));
    let needed = (entries.len() * ENTRY) as u32;
    if length.is_null() {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    let room = unsafe { *length };
    unsafe { *length = needed };
    if buffer == 0 || room < needed {
        return fail(ERROR_INSUFFICIENT_BUFFER, FALSE);
    }
    for (i, (mask, relationship, cache)) in entries.iter().enumerate() {
        let entry = buffer + i * ENTRY;
        unsafe {
            ptr::write_bytes(entry as *mut u8, 0, ENTRY);
            write_at(entry, 0, *mask);
            write_at(entry, 8, *relationship);
            if *relationship == 2 {
                write_at(entry, 16, cache[0] as u8);
                write_at(entry, 17, cache[1] as u8);
                write_at(entry, 18, cache[2] as u16);
                write_at(entry, 20, cache[3]);
                write_at(entry, 24, cache[4]);
            }
        }
    }
    TRUE
}

/// What Rosetta gives Intel programs: SSE up to 4.2, but no AVX.
unsafe extern "win64" fn IsProcessorFeaturePresent(feature: u32) -> Bool {
    let present = matches!(
        feature,
        2 | 3 | 6 | 8 | 9 | 10 | 12 | 13 | 14 | 23 | 36 | 37 | 38
    );
    present as Bool
}

/// Windows 10 22H2.
const WINDOWS_VERSION: (u32, u32, u32) = (10, 0, 19045);

unsafe extern "win64" fn GetVersion() -> u32 {
    let (major, minor, build) = WINDOWS_VERSION;
    build << 16 | minor << 8 | major
}

/// Fills in an OSVERSIONINFO or OSVERSIONINFOEX, with `wide_text` for the
/// W ones.
unsafe fn version_info(info: usize, wide_text: bool) -> Bool {
    let size = unsafe { read_at::<u32>(info, 0) };
    let (basic, extended) = if wide_text { (276, 284) } else { (148, 156) };
    if size != basic && size != extended {
        return fail(ERROR_INSUFFICIENT_BUFFER, FALSE);
    }
    let (major, minor, build) = WINDOWS_VERSION;
    unsafe {
        ptr::write_bytes((info + 4) as *mut u8, 0, size as usize - 4);
        write_at(info, 4, major);
        write_at(info, 8, minor);
        write_at(info, 12, build);
        write_at(info, 16, 2u32); // VER_PLATFORM_WIN32_NT
        if size == extended {
            write_at(info, basic as usize + 4, 0x100u16); // VER_SUITE_SINGLEUSERTS
            write_at(info, basic as usize + 6, 1u8); // VER_NT_WORKSTATION
        }
    }
    TRUE
}

unsafe extern "win64" fn GetVersionExA(info: usize) -> Bool {
    unsafe { version_info(info, false) }
}

unsafe extern "win64" fn GetVersionExW(info: usize) -> Bool {
    unsafe { version_info(info, true) }
}

unsafe extern "win64" fn RtlGetVersion(info: usize) -> u32 {
    match unsafe { version_info(info, true) } {
        TRUE => 0,
        _ => 0xC000_000D, // STATUS_INVALID_PARAMETER
    }
}

unsafe extern "win64" fn VerSetConditionMask(mask: u64, kinds: u32, condition: u8) -> u64 {
    (0..8)
        .filter(|bit| kinds & (1 << bit) != 0)
        .fold(mask, |mask, bit| {
            mask & !(7 << (bit * 3)) | ((condition & 7) as u64) << (bit * 3)
        })
}

/// Whether `ours` compares to `theirs` as `condition` asks.
fn compare_version<T: PartialOrd>(ours: T, theirs: T, condition: u64) -> bool {
    match condition {
        1 => ours == theirs,
        2 => ours > theirs,
        3 => ours >= theirs,
        4 => ours < theirs,
        5 => ours <= theirs,
        _ => false,
    }
}

/// Checks an OSVERSIONINFOEX against the version this reports.
unsafe fn verify_version(info: usize, kinds: u32, mask: u64, wide_text: bool) -> Bool {
    const MINOR: u32 = 1;
    const MAJOR: u32 = 2;
    const BUILD: u32 = 4;
    const PLATFORM: u32 = 8;
    const SERVICE_PACK_MINOR: u32 = 0x10;
    const SERVICE_PACK_MAJOR: u32 = 0x20;
    const SUITE: u32 = 0x40;
    const PRODUCT: u32 = 0x80;
    if kinds == 0 || mask == 0 {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    let condition = |kind: u32| (mask >> (kind.trailing_zeros() * 3)) & 7;
    let extra = if wide_text { 276 } else { 148 };
    let (major, minor, build) = WINDOWS_VERSION;
    let theirs = unsafe {
        [
            read_at::<u32>(info, 4),
            read_at::<u32>(info, 8),
            read_at::<u16>(info, extra) as u32,
            read_at::<u16>(info, extra + 2) as u32,
        ]
    };
    let ours = [major, minor, 0, 0];
    let mut ok = true;
    // The version and service pack compare as one number, using the
    // condition of the most important part asked about.
    let parts = [MAJOR, MINOR, SERVICE_PACK_MAJOR, SERVICE_PACK_MINOR];
    let asked: Vec<usize> = (0..4).filter(|&i| kinds & parts[i] != 0).collect();
    if let Some(&first) = asked.first() {
        let pick = |values: &[u32; 4]| asked.iter().map(|&i| values[i]).collect::<Vec<_>>();
        ok &= compare_version(pick(&ours), pick(&theirs), condition(parts[first]));
    }
    unsafe {
        if kinds & BUILD != 0 {
            ok &= compare_version(build, read_at::<u32>(info, 12), condition(BUILD));
        }
        if kinds & PLATFORM != 0 {
            ok &= compare_version(2, read_at::<u32>(info, 16), condition(PLATFORM));
        }
        if kinds & SUITE != 0 {
            let suite = read_at::<u16>(info, extra + 4);
            ok &= match condition(SUITE) {
                6 => suite & 0x100 == suite,
                _ => suite == 0 || suite & 0x100 != 0,
            };
        }
        if kinds & PRODUCT != 0 {
            ok &= compare_version(1, read_at::<u8>(info, extra + 6), condition(PRODUCT));
        }
    }
    match ok {
        true => TRUE,
        false => fail(ERROR_OLD_WIN_VERSION, FALSE),
    }
}

unsafe extern "win64" fn VerifyVersionInfoA(info: usize, kinds: u32, mask: u64) -> Bool {
    unsafe { verify_version(info, kinds, mask, false) }
}

unsafe extern "win64" fn VerifyVersionInfoW(info: usize, kinds: u32, mask: u64) -> Bool {
    unsafe { verify_version(info, kinds, mask, true) }
}

/// Copies a name the way `GetComputerName` and `GetUserName` do: `size`
/// counts characters, and is set to the length or the room needed.
unsafe fn put_name<T: Copy + Default>(
    name: &[T],
    buffer: *mut T,
    size: *mut u32,
    with_null: bool,
    too_small: u32,
) -> Bool {
    if size.is_null() {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    let room = unsafe { *size };
    if buffer.is_null() || (room as usize) <= name.len() {
        unsafe { *size = name.len() as u32 + 1 };
        return fail(too_small, FALSE);
    }
    unsafe {
        put(name, buffer, room);
        *size = name.len() as u32 + with_null as u32;
    }
    TRUE
}

unsafe extern "win64" fn GetComputerNameA(buffer: *mut u8, size: *mut u32) -> Bool {
    unsafe {
        put_name(
            &to_ansi(COMPUTER_NAME),
            buffer,
            size,
            false,
            ERROR_BUFFER_OVERFLOW,
        )
    }
}

unsafe extern "win64" fn GetComputerNameW(buffer: *mut u16, size: *mut u32) -> Bool {
    unsafe {
        put_name(
            &to_wide(COMPUTER_NAME),
            buffer,
            size,
            false,
            ERROR_BUFFER_OVERFLOW,
        )
    }
}

unsafe extern "win64" fn IsWow64Process(_process: usize, wow64: *mut Bool) -> Bool {
    unsafe { set(wow64, FALSE) };
    TRUE
}

// ---- Text and languages ----

unsafe extern "win64" fn GetACP() -> u32 {
    1252
}

unsafe extern "win64" fn GetOEMCP() -> u32 {
    437
}

unsafe extern "win64" fn IsValidCodePage(page: u32) -> Bool {
    (page != 0 && page != 1 && page != 3 && CodePage::get(page).is_some()) as Bool
}

/// Fills in a CPINFO.
unsafe extern "win64" fn GetCPInfo(page: u32, info: usize) -> Bool {
    let Some(page) = CodePage::get(page) else {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    };
    unsafe {
        ptr::write_bytes(info as *mut u8, 0, 20);
        write_at(info, 0, page.max_char_size());
        write_at(info, 4, b'?');
    }
    TRUE
}

const MB_ERR_INVALID_CHARS: u32 = 8;
const WC_ERR_INVALID_CHARS: u32 = 0x80;

/// Copies converted text the way `MultiByteToWideChar` does: with no room it
/// returns the length, and with too little it fails.
unsafe fn put_converted<T: Copy>(text: &[T], buffer: *mut T, size: i32) -> i32 {
    if size == 0 {
        return text.len() as i32;
    }
    if buffer.is_null() || size < 0 || (size as usize) < text.len() {
        return fail(ERROR_INSUFFICIENT_BUFFER, 0);
    }
    unsafe { ptr::copy_nonoverlapping(text.as_ptr(), buffer, text.len()) };
    text.len() as i32
}

unsafe extern "win64" fn MultiByteToWideChar(
    page: u32,
    flags: u32,
    text: *const u8,
    length: i32,
    buffer: *mut u16,
    size: i32,
) -> i32 {
    let Some(page) = CodePage::get(page) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    if text.is_null() || length == 0 {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    let bytes = unsafe { ansi_slice(text, length) };
    let mut bytes = bytes.to_vec();
    if length < 0 {
        bytes.push(0);
    }
    let (converted, invalid) = page.decode(&bytes);
    if invalid && flags & MB_ERR_INVALID_CHARS != 0 {
        return fail(ERROR_NO_UNICODE_TRANSLATION, 0);
    }
    unsafe { put_converted(&converted, buffer, size) }
}

unsafe extern "win64" fn WideCharToMultiByte(
    page: u32,
    flags: u32,
    text: *const u16,
    length: i32,
    buffer: *mut u8,
    size: i32,
    default: *const u8,
    used_default: *mut Bool,
) -> i32 {
    let Some(code_page) = CodePage::get(page) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    if text.is_null() || length == 0 {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    let mut units = unsafe { wide_slice(text, length) }.to_vec();
    if length < 0 {
        units.push(0);
    }
    let default = if default.is_null() {
        b'?'
    } else {
        unsafe { *default }
    };
    if code_page == CodePage::Utf8
        && flags & WC_ERR_INVALID_CHARS != 0
        && char::decode_utf16(units.iter().copied()).any(|c| c.is_err())
    {
        return fail(ERROR_NO_UNICODE_TRANSLATION, 0);
    }
    let (converted, used) = code_page.encode(&units, default);
    unsafe { set(used_default, used as Bool) };
    unsafe { put_converted(&converted, buffer, size) }
}

/// CT_CTYPE1 flags for a character.
fn character_type(unit: u16) -> u16 {
    const UPPER: u16 = 1;
    const LOWER: u16 = 2;
    const DIGIT: u16 = 4;
    const SPACE: u16 = 8;
    const PUNCTUATION: u16 = 0x10;
    const CONTROL: u16 = 0x20;
    const BLANK: u16 = 0x40;
    const HEX: u16 = 0x80;
    const ALPHA: u16 = 0x100;
    const DEFINED: u16 = 0x200;
    let Some(c) = char::from_u32(unit as u32) else {
        return DEFINED;
    };
    let mut flags = DEFINED;
    if c.is_uppercase() {
        flags |= UPPER;
    }
    if c.is_lowercase() {
        flags |= LOWER;
    }
    if c.is_ascii_digit() {
        flags |= DIGIT;
    }
    if c.is_whitespace() || c == '\u{0b}' {
        flags |= SPACE;
    }
    if matches!(c, ' ' | '\t' | '\u{a0}') {
        flags |= BLANK;
    }
    if c.is_control() {
        flags |= CONTROL;
    } else if !c.is_alphanumeric() && !c.is_whitespace() {
        flags |= PUNCTUATION;
    }
    if c.is_ascii_hexdigit() {
        flags |= HEX;
    }
    if c.is_alphabetic() {
        flags |= ALPHA;
    }
    flags
}

/// The CT_CTYPE1, CT_CTYPE2 or CT_CTYPE3 flags for each character.
unsafe fn string_types(kind: u32, text: &[u16], types: *mut u16) -> Bool {
    if types.is_null() {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    for (i, &unit) in text.iter().enumerate() {
        let flags = character_type(unit);
        let value = match kind {
            1 => flags,
            // Left to right, European numbers, white space and other neutrals.
            2 if flags & 0x100 != 0 => 1,
            2 if flags & 4 != 0 => 3,
            2 if flags & 8 != 0 => 10,
            2 if flags & 0x10 != 0 => 11,
            2 => 0,
            4 if flags & 0x100 != 0 => 0x8000,
            4 if flags & 0x10 != 0 => 8,
            4 => 0,
            _ => return fail(ERROR_INVALID_PARAMETER, FALSE),
        };
        unsafe { *types.add(i) = value };
    }
    TRUE
}

/// Text for functions that take -1 for null-terminated, which includes the
/// null in what they do.
unsafe fn wide_with_null(text: *const u16, length: i32) -> Vec<u16> {
    let mut units = unsafe { wide_slice(text, length) }.to_vec();
    if length < 0 {
        units.push(0);
    }
    units
}

unsafe fn ansi_with_null(text: *const u8, length: i32) -> Vec<u16> {
    let mut bytes = unsafe { ansi_slice(text, length) }.to_vec();
    if length < 0 {
        bytes.push(0);
    }
    CodePage::ANSI.decode(&bytes).0
}

unsafe extern "win64" fn GetStringTypeW(
    kind: u32,
    text: *const u16,
    length: i32,
    types: *mut u16,
) -> Bool {
    unsafe { string_types(kind, &wide_with_null(text, length), types) }
}

unsafe extern "win64" fn GetStringTypeExW(
    _locale: u32,
    kind: u32,
    text: *const u16,
    length: i32,
    types: *mut u16,
) -> Bool {
    unsafe { GetStringTypeW(kind, text, length, types) }
}

unsafe extern "win64" fn GetStringTypeA(
    _locale: u32,
    kind: u32,
    text: *const u8,
    length: i32,
    types: *mut u16,
) -> Bool {
    unsafe { string_types(kind, &ansi_with_null(text, length), types) }
}

const NORM_IGNORECASE: u32 = 1;
const NORM_IGNORESYMBOLS: u32 = 4;
const LINGUISTIC_IGNORECASE: u32 = 0x10;
const LCMAP_LOWERCASE: u32 = 0x100;
const LCMAP_UPPERCASE: u32 = 0x200;
const LCMAP_SORTKEY: u32 = 0x400;

/// One UTF-16 unit in lower or upper case, if that's one unit too.
fn change_case(unit: u16, upper: bool) -> u16 {
    let Some(c) = char::from_u32(unit as u32) else {
        return unit;
    };
    let mut changed = match upper {
        true => c.to_uppercase().collect::<Vec<_>>(),
        false => c.to_lowercase().collect::<Vec<_>>(),
    };
    match (changed.pop(), changed.is_empty()) {
        (Some(one), true) if (one as u32) < 0x10000 => one as u16,
        _ => unit,
    }
}

/// What `LCMapString` makes. Sort keys are bytes, so they're returned in
/// pairs as UTF-16 units, with the length in bytes.
fn map_string(flags: u32, text: &[u16]) -> Result<(Vec<u16>, Option<Vec<u8>>), u32> {
    if flags & LCMAP_SORTKEY != 0 {
        let mut key = Vec::new();
        for &unit in text.iter().take_while(|&&unit| unit != 0) {
            let unit = match flags & (NORM_IGNORECASE | LINGUISTIC_IGNORECASE) {
                0 => unit,
                _ => change_case(unit, false),
            };
            key.extend_from_slice(&unit.to_be_bytes());
        }
        key.push(0);
        return Ok((Vec::new(), Some(key)));
    }
    let mapped = match flags & (LCMAP_LOWERCASE | LCMAP_UPPERCASE) {
        LCMAP_LOWERCASE => text.iter().map(|&unit| change_case(unit, false)).collect(),
        LCMAP_UPPERCASE => text.iter().map(|&unit| change_case(unit, true)).collect(),
        0 => text.to_vec(),
        _ => return Err(ERROR_INVALID_PARAMETER),
    };
    Ok((mapped, None))
}

unsafe extern "win64" fn LCMapStringW(
    _locale: u32,
    flags: u32,
    text: *const u16,
    length: i32,
    buffer: *mut u16,
    size: i32,
) -> i32 {
    if text.is_null() || length == 0 {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    match map_string(flags, &unsafe { wide_with_null(text, length) }) {
        Ok((_, Some(key))) => unsafe { put_converted(&key, buffer as *mut u8, size) },
        Ok((mapped, None)) => unsafe { put_converted(&mapped, buffer, size) },
        Err(code) => fail(code, 0),
    }
}

unsafe extern "win64" fn LCMapStringEx(
    _locale: *const u16,
    flags: u32,
    text: *const u16,
    length: i32,
    buffer: *mut u16,
    size: i32,
    _: usize,
    _: usize,
    _: usize,
) -> i32 {
    unsafe { LCMapStringW(0x409, flags, text, length, buffer, size) }
}

unsafe extern "win64" fn LCMapStringA(
    _locale: u32,
    flags: u32,
    text: *const u8,
    length: i32,
    buffer: *mut u8,
    size: i32,
) -> i32 {
    if text.is_null() || length == 0 {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    match map_string(flags, &unsafe { ansi_with_null(text, length) }) {
        Ok((_, Some(key))) => unsafe { put_converted(&key, buffer, size) },
        Ok((mapped, None)) => unsafe {
            put_converted(&CodePage::ANSI.encode(&mapped, b'?').0, buffer, size)
        },
        Err(code) => fail(code, 0),
    }
}

/// Compares like `CompareString`: case only matters when everything else is
/// the same, and then lower case comes first. Returns 1, 2 or 3 for less,
/// equal or greater.
fn compare_strings(flags: u32, first: &[u16], second: &[u16]) -> i32 {
    let prepare = |text: &[u16]| -> Vec<u16> {
        let text = text.iter().copied().take_while(|&unit| unit != 0);
        match flags & NORM_IGNORESYMBOLS {
            0 => text.collect(),
            _ => text
                .filter(|&unit| character_type(unit) & 0x104 != 0)
                .collect(),
        }
    };
    let (first, second) = (prepare(first), prepare(second));
    let lower = |text: &[u16]| {
        text.iter()
            .map(|&unit| change_case(unit, false))
            .collect::<Vec<_>>()
    };
    let mut order = lower(&first).cmp(&lower(&second));
    if order.is_eq() && flags & (NORM_IGNORECASE | LINGUISTIC_IGNORECASE) == 0 {
        // Lower case before upper, so flip the comparison of the originals.
        order = second.cmp(&first);
    }
    order as i32 + 2
}

unsafe extern "win64" fn CompareStringW(
    _locale: u32,
    flags: u32,
    first: *const u16,
    first_length: i32,
    second: *const u16,
    second_length: i32,
) -> i32 {
    if first.is_null() || second.is_null() {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    let (first, second) = unsafe {
        (
            wide_slice(first, first_length),
            wide_slice(second, second_length),
        )
    };
    compare_strings(flags, first, second)
}

unsafe extern "win64" fn CompareStringEx(
    _locale: *const u16,
    flags: u32,
    first: *const u16,
    first_length: i32,
    second: *const u16,
    second_length: i32,
    _: usize,
    _: usize,
    _: usize,
) -> i32 {
    unsafe { CompareStringW(0x409, flags, first, first_length, second, second_length) }
}

unsafe extern "win64" fn CompareStringA(
    _locale: u32,
    flags: u32,
    first: *const u8,
    first_length: i32,
    second: *const u8,
    second_length: i32,
) -> i32 {
    if first.is_null() || second.is_null() {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    let decode = |text, length| CodePage::ANSI.decode(unsafe { ansi_slice(text, length) }).0;
    compare_strings(
        flags,
        &decode(first, first_length),
        &decode(second, second_length),
    )
}

unsafe extern "win64" fn CompareStringOrdinal(
    first: *const u16,
    first_length: i32,
    second: *const u16,
    second_length: i32,
    ignore_case: Bool,
) -> i32 {
    if first.is_null() || second.is_null() {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    let (first, second) = unsafe {
        (
            wide_slice(first, first_length),
            wide_slice(second, second_length),
        )
    };
    let upper = |text: &[u16]| -> Vec<u16> {
        match ignore_case {
            0 => text.to_vec(),
            _ => text.iter().map(|&unit| change_case(unit, true)).collect(),
        }
    };
    upper(first).cmp(&upper(second)) as i32 + 2
}

fn lstrcmp_result(compared: i32) -> i32 {
    compared - 2
}

unsafe fn compare_nullable<T>(
    first: *const T,
    second: *const T,
    compare: impl FnOnce() -> i32,
) -> i32 {
    match (first.is_null(), second.is_null()) {
        (true, true) => 0,
        (true, false) => -1,
        (false, true) => 1,
        (false, false) => lstrcmp_result(compare()),
    }
}

unsafe extern "win64" fn lstrcmpW(first: *const u16, second: *const u16) -> i32 {
    unsafe {
        compare_nullable(first, second, || {
            compare_strings(0, wide_slice(first, -1), wide_slice(second, -1))
        })
    }
}

unsafe extern "win64" fn lstrcmpiW(first: *const u16, second: *const u16) -> i32 {
    unsafe {
        compare_nullable(first, second, || {
            compare_strings(
                NORM_IGNORECASE,
                wide_slice(first, -1),
                wide_slice(second, -1),
            )
        })
    }
}

unsafe extern "win64" fn lstrcmpA(first: *const u8, second: *const u8) -> i32 {
    unsafe {
        compare_nullable(first, second, || {
            CompareStringA(0x409, 0, first, -1, second, -1)
        })
    }
}

unsafe extern "win64" fn lstrcmpiA(first: *const u8, second: *const u8) -> i32 {
    unsafe {
        compare_nullable(first, second, || {
            CompareStringA(0x409, NORM_IGNORECASE, first, -1, second, -1)
        })
    }
}

unsafe extern "win64" fn lstrlenA(text: *const u8) -> i32 {
    unsafe { ansi_slice(text, -1).len() as i32 }
}

unsafe extern "win64" fn lstrlenW(text: *const u16) -> i32 {
    unsafe { wide_slice(text, -1).len() as i32 }
}

unsafe extern "win64" fn lstrcpyA(buffer: *mut u8, text: *const u8) -> *mut u8 {
    let text = unsafe { ansi_slice(text, -1) };
    unsafe {
        ptr::copy(text.as_ptr(), buffer, text.len());
        *buffer.add(text.len()) = 0;
    }
    buffer
}

unsafe extern "win64" fn lstrcpyW(buffer: *mut u16, text: *const u16) -> *mut u16 {
    let text = unsafe { wide_slice(text, -1) };
    unsafe {
        ptr::copy(text.as_ptr(), buffer, text.len());
        *buffer.add(text.len()) = 0;
    }
    buffer
}

unsafe extern "win64" fn lstrcpynA(buffer: *mut u8, text: *const u8, size: i32) -> *mut u8 {
    unsafe { put_cut(ansi_slice(text, -1), buffer, size.max(0) as usize) };
    buffer
}

unsafe extern "win64" fn lstrcpynW(buffer: *mut u16, text: *const u16, size: i32) -> *mut u16 {
    unsafe { put_cut(wide_slice(text, -1), buffer, size.max(0) as usize) };
    buffer
}

unsafe extern "win64" fn lstrcatA(buffer: *mut u8, text: *const u8) -> *mut u8 {
    unsafe { lstrcpyA(buffer.add(lstrlenA(buffer) as usize), text) };
    buffer
}

unsafe extern "win64" fn lstrcatW(buffer: *mut u16, text: *const u16) -> *mut u16 {
    unsafe { lstrcpyW(buffer.add(lstrlenW(buffer) as usize), text) };
    buffer
}

/// English (United States), the only language the game is told about. Steam
/// tells the game which language to show.
const LOCALE: u32 = 0x409;
const LOCALE_NAME: &str = "en-US";

const DAY_NAMES: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];
const MONTH_NAMES: [&str; 12] = [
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

/// A LOCALE_* value for English (United States).
fn locale_info(kind: u32) -> Option<String> {
    let text = match kind {
        0x01 | 0x09 => "0409",
        0x02 => "English (United States)",
        0x03 => "ENU",
        0x04 | 0x1001 => "English",
        0x05 | 0x0a => "1",
        0x06 | 0x08 | 0x1002 => "United States",
        0x07 => "USA",
        0x0b => "437",
        0x0c | 0x0f | 0x17 => ",",
        0x0d | 0x12 | 0x24 => "1",
        0x0e | 0x16 => ".",
        0x10 | 0x18 => "3;0",
        0x11 | 0x19 | 0x1a => "2",
        0x13 => "0123456789",
        0x14 => "$",
        0x15 => "USD",
        0x1b | 0x1c | 0x21 | 0x22 | 0x23 | 0x25 | 0x26 | 0x27 => "0",
        0x1d => "/",
        0x1e => ":",
        0x1f => "M/d/yyyy",
        0x20 => "dddd, MMMM d, yyyy",
        0x28 => "AM",
        0x29 => "PM",
        0x2a..=0x30 => DAY_NAMES[(kind - 0x2a) as usize],
        0x31..=0x37 => &DAY_NAMES[(kind - 0x31) as usize][..3],
        0x38..=0x43 => MONTH_NAMES[(kind - 0x38) as usize],
        0x44..=0x4f => &MONTH_NAMES[(kind - 0x44) as usize][..3],
        0x50 => "",
        0x51 => "-",
        0x52 => "3",
        0x53 | 0x55 | 0x57 => "0",
        0x54 | 0x56 => "1",
        0x59 => "en",
        0x5a => "US",
        0x5c => LOCALE_NAME,
        0x1003 => "h:mm:ss tt",
        0x1004 => "1252",
        0x1009 => "1",
        0x100c => "6",
        0x100d => "0",
        0x1011 => "10000",
        0x1012 => "037",
        _ => return None,
    };
    Some(text.to_string())
}

const LOCALE_RETURN_NUMBER: u32 = 0x2000_0000;

/// What `GetLocaleInfo` gives: text, or a number if it asks for one.
fn locale_value(kind: u32) -> Result<Result<String, u32>, u32> {
    let text = locale_info(kind & 0x0fff_ffff & !LOCALE_RETURN_NUMBER).ok_or(1004u32)?; // ERROR_INVALID_FLAGS
    Ok(match kind & LOCALE_RETURN_NUMBER {
        0 => Ok(text),
        _ => Err(u32::from_str_radix(&text, if kind & 0xfff == 1 { 16 } else { 10 }).unwrap_or(0)),
    })
}

/// Copies a value the way `GetLocaleInfo` does: the length includes the
/// null, and a size of 0 asks for it.
unsafe fn put_info<T: Copy + Default>(text: &[T], buffer: *mut T, size: i32) -> i32 {
    let needed = text.len() as i32 + 1;
    if size == 0 {
        return needed;
    }
    if buffer.is_null() || size < needed {
        return fail(ERROR_INSUFFICIENT_BUFFER, 0);
    }
    unsafe { put(text, buffer, size as u32) };
    needed
}

unsafe extern "win64" fn GetLocaleInfoW(
    _locale: u32,
    kind: u32,
    buffer: *mut u16,
    size: i32,
) -> i32 {
    match locale_value(kind) {
        Ok(Ok(text)) => unsafe { put_info(&to_wide(&text), buffer, size) },
        Ok(Err(number)) => {
            if size != 0 && size < 2 {
                return fail(ERROR_INSUFFICIENT_BUFFER, 0);
            }
            if size != 0 {
                unsafe { (buffer as *mut u32).write_unaligned(number) };
            }
            2
        }
        Err(code) => fail(code, 0),
    }
}

unsafe extern "win64" fn GetLocaleInfoA(
    _locale: u32,
    kind: u32,
    buffer: *mut u8,
    size: i32,
) -> i32 {
    match locale_value(kind) {
        Ok(Ok(text)) => unsafe { put_info(&to_ansi(&text), buffer, size) },
        Ok(Err(number)) => {
            if size != 0 && size < 4 {
                return fail(ERROR_INSUFFICIENT_BUFFER, 0);
            }
            if size != 0 {
                unsafe { (buffer as *mut u32).write_unaligned(number) };
            }
            4
        }
        Err(code) => fail(code, 0),
    }
}

unsafe extern "win64" fn GetLocaleInfoEx(
    _locale: *const u16,
    kind: u32,
    buffer: *mut u16,
    size: i32,
) -> i32 {
    unsafe { GetLocaleInfoW(LOCALE, kind, buffer, size) }
}

unsafe extern "win64" fn GetUserDefaultLCID() -> u32 {
    LOCALE
}

unsafe extern "win64" fn GetSystemDefaultLCID() -> u32 {
    LOCALE
}

unsafe extern "win64" fn GetThreadLocale() -> u32 {
    LOCALE
}

unsafe extern "win64" fn GetUserDefaultLangID() -> u16 {
    LOCALE as u16
}

unsafe extern "win64" fn GetSystemDefaultLangID() -> u16 {
    LOCALE as u16
}

unsafe extern "win64" fn GetUserDefaultUILanguage() -> u16 {
    LOCALE as u16
}

unsafe extern "win64" fn GetSystemDefaultUILanguage() -> u16 {
    LOCALE as u16
}

unsafe extern "win64" fn GetUserDefaultLocaleName(buffer: *mut u16, size: i32) -> i32 {
    unsafe { put_info(&to_wide(LOCALE_NAME), buffer, size) }
}

unsafe extern "win64" fn IsValidLocale(locale: u32, _flags: u32) -> Bool {
    matches!(locale, LOCALE | 0 | 0x400 | 0x800 | 0x7f) as Bool
}

unsafe extern "win64" fn IsValidLocaleName(name: *const u16) -> Bool {
    let name = unsafe { wide(name) }.unwrap_or_default();
    (name.is_empty() || name.eq_ignore_ascii_case(LOCALE_NAME)) as Bool
}

/// The United States, as a Windows GEOID.
const GEO_ID: u32 = 244;

unsafe extern "win64" fn GetUserGeoID(_class: u32) -> u32 {
    GEO_ID
}

fn geo_info(kind: u32) -> Option<&'static str> {
    Some(match kind {
        1 => "244",
        2 => "39.45",
        3 => "-98.908",
        4 => "US",
        5 => "USA",
        6 => "en-us",
        7 => "1033",
        8 => "United States",
        9 => "United States of America",
        11 => "en",
        12 => "840",
        13 => "39070",
        _ => return None,
    })
}

unsafe extern "win64" fn GetGeoInfoW(
    id: u32,
    kind: u32,
    buffer: *mut u16,
    size: i32,
    _language: u16,
) -> i32 {
    match (id, geo_info(kind)) {
        (GEO_ID, Some(text)) => unsafe { put_info(&to_wide(text), buffer, size) },
        _ => fail(ERROR_INVALID_PARAMETER, 0),
    }
}

unsafe extern "win64" fn GetGeoInfoA(
    id: u32,
    kind: u32,
    buffer: *mut u8,
    size: i32,
    _language: u16,
) -> i32 {
    match (id, geo_info(kind)) {
        (GEO_ID, Some(text)) => unsafe { put_info(&to_ansi(text), buffer, size) },
        _ => fail(ERROR_INVALID_PARAMETER, 0),
    }
}

/// The English text Windows has for an error code.
fn system_message(code: u32) -> Option<&'static str> {
    Some(match code {
        ERROR_SUCCESS => "The operation completed successfully.",
        ERROR_INVALID_FUNCTION => "Incorrect function.",
        ERROR_FILE_NOT_FOUND => "The system cannot find the file specified.",
        ERROR_PATH_NOT_FOUND => "The system cannot find the path specified.",
        ERROR_TOO_MANY_OPEN_FILES => "The system cannot open the file.",
        ERROR_ACCESS_DENIED => "Access is denied.",
        ERROR_INVALID_HANDLE => "The handle is invalid.",
        ERROR_NOT_ENOUGH_MEMORY => {
            "Not enough memory resources are available to process this command."
        }
        ERROR_NO_MORE_FILES => "There are no more files.",
        ERROR_WRITE_PROTECT => "The media is write protected.",
        ERROR_GEN_FAILURE => "A device attached to the system is not functioning.",
        ERROR_HANDLE_EOF => "Reached the end of the file.",
        ERROR_NOT_SUPPORTED => "The request is not supported.",
        ERROR_FILE_EXISTS => "The file exists.",
        ERROR_INVALID_PARAMETER => "The parameter is incorrect.",
        ERROR_DISK_FULL => "There is not enough space on the disk.",
        ERROR_INSUFFICIENT_BUFFER => "The data area passed to a system call is too small.",
        ERROR_INVALID_NAME => "The filename, directory name, or volume label syntax is incorrect.",
        ERROR_MOD_NOT_FOUND => "The specified module could not be found.",
        ERROR_PROC_NOT_FOUND => "The specified procedure could not be found.",
        ERROR_DIR_NOT_EMPTY => "The directory is not empty.",
        ERROR_ALREADY_EXISTS => "Cannot create a file when that file already exists.",
        ERROR_ENVVAR_NOT_FOUND => {
            "The system could not find the environment option that was entered."
        }
        ERROR_MORE_DATA => "More data is available.",
        ERROR_NO_MORE_ITEMS => "No more data is available.",
        ERROR_DIRECTORY => "The directory name is invalid.",
        ERROR_INVALID_ADDRESS => "Attempt to access invalid address.",
        ERROR_NOACCESS => "Invalid access to memory location.",
        ERROR_TIMEOUT => "This operation returned because the timeout period expired.",
        _ => return None,
    })
}

const FORMAT_MESSAGE_ALLOCATE_BUFFER: u32 = 0x100;
const FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x200;
const FORMAT_MESSAGE_FROM_STRING: u32 = 0x400;
const FORMAT_MESSAGE_FROM_SYSTEM: u32 = 0x1000;
const FORMAT_MESSAGE_ARGUMENT_ARRAY: u32 = 0x2000;

/// Fills in a message's inserts, such as `%1` or `%2!d!`. `argument` gives
/// each one's 8-byte value, and `text` reads strings in the right width.
fn format_message(
    message: &str,
    ignore_inserts: bool,
    argument: impl Fn(usize) -> usize,
    text: impl Fn(usize, bool) -> String,
) -> String {
    let mut result = String::new();
    let mut chars = message.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            result.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some(digit @ '1'..='9') if !ignore_inserts => {
                chars.next();
                let mut number = digit.to_digit(10).expect("a digit") as usize;
                if let Some(second) = chars.peek().and_then(|c| c.to_digit(10)) {
                    chars.next();
                    number = number * 10 + second as usize;
                }
                let mut spec = String::from("s");
                if chars.peek() == Some(&'!') {
                    chars.next();
                    spec = chars.by_ref().take_while(|&c| c != '!').collect();
                }
                let value = argument(number - 1);
                let kind = spec.trim_start_matches(|c: char| {
                    c.is_ascii_digit() || c == '.' || c == '-' || c == '#'
                });
                result.push_str(&match kind.trim_start_matches(['l', 'h', 'I', '6', '4']) {
                    "d" | "i" => (value as i32).to_string(),
                    "u" => (value as u32).to_string(),
                    "x" => format!("{:x}", value as u32),
                    "X" => format!("{:X}", value as u32),
                    "p" => format!("{value:016X}"),
                    "c" => char::from_u32(value as u32).unwrap_or('?').to_string(),
                    "S" => text(value, !kind.starts_with('l')),
                    _ => text(value, !kind.starts_with('h')),
                });
            }
            Some(other) if ignore_inserts => {
                result.push('%');
                if other != '%' {
                    continue;
                }
                chars.next();
                result.push('%');
            }
            Some('0') => break,
            Some('n') => {
                chars.next();
                result.push_str("\r\n");
            }
            Some('r') => {
                chars.next();
                result.push('\r');
            }
            Some('t') => {
                chars.next();
                result.push('\t');
            }
            Some(other) => {
                chars.next();
                result.push(other);
            }
            None => result.push('%'),
        }
    }
    result
}

/// The message `FormatMessage` makes, before it's copied.
unsafe fn message_text(
    flags: u32,
    source: usize,
    id: u32,
    arguments: usize,
    wide_text: bool,
) -> Result<String, u32> {
    let template = if flags & FORMAT_MESSAGE_FROM_STRING != 0 {
        match wide_text {
            true => unsafe { wide(source as *const u16) },
            false => unsafe { ansi(source as *const u8) },
        }
        .ok_or(ERROR_INVALID_PARAMETER)?
    } else if flags & FORMAT_MESSAGE_FROM_SYSTEM != 0 {
        format!("{}\r\n", system_message(id).ok_or(ERROR_MR_MID_NOT_FOUND)?)
    } else {
        return Err(ERROR_MR_MID_NOT_FOUND);
    };
    // Without ARGUMENT_ARRAY, arguments points to a va_list, which points to
    // the 8-byte values.
    let values = match flags & FORMAT_MESSAGE_ARGUMENT_ARRAY {
        _ if arguments == 0 => 0,
        0 => unsafe { *(arguments as *const usize) },
        _ => arguments,
    };
    let ignore = flags & FORMAT_MESSAGE_IGNORE_INSERTS != 0 || values == 0;
    let argument = |index: usize| unsafe { *(values as *const usize).add(index) };
    let text = |pointer: usize, wide_string: bool| unsafe {
        match wide_string {
            true => wide(pointer as *const u16),
            false => ansi(pointer as *const u8),
        }
        .unwrap_or_else(|| "(null)".into())
    };
    Ok(format_message(&template, ignore, argument, text))
}

/// Copies a message to the game's buffer, or a new one it frees with
/// `LocalFree`.
unsafe fn put_message<T: Copy + Default>(text: &[T], flags: u32, buffer: *mut T, size: u32) -> u32 {
    if flags & FORMAT_MESSAGE_ALLOCATE_BUFFER != 0 {
        let units = text.len().max(size as usize) + 1;
        let memory = heap_alloc(units * size_of::<T>(), true) as *mut T;
        if memory.is_null() || buffer.is_null() {
            return fail(ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        unsafe {
            ptr::copy_nonoverlapping(text.as_ptr(), memory, text.len());
            *(buffer as *mut *mut T) = memory;
        }
        return text.len() as u32;
    }
    if buffer.is_null() || text.len() >= size as usize {
        return fail(ERROR_INSUFFICIENT_BUFFER, 0);
    }
    unsafe { put(text, buffer, size) }
}

unsafe extern "win64" fn FormatMessageW(
    flags: u32,
    source: usize,
    id: u32,
    _language: u32,
    buffer: *mut u16,
    size: u32,
    arguments: usize,
) -> u32 {
    match unsafe { message_text(flags, source, id, arguments, true) } {
        Ok(text) => unsafe { put_message(&to_wide(&text), flags, buffer, size) },
        Err(code) => fail(code, 0),
    }
}

unsafe extern "win64" fn FormatMessageA(
    flags: u32,
    source: usize,
    id: u32,
    _language: u32,
    buffer: *mut u8,
    size: u32,
    arguments: usize,
) -> u32 {
    match unsafe { message_text(flags, source, id, arguments, false) } {
        Ok(text) => unsafe { put_message(&to_ansi(&text), flags, buffer, size) },
        Err(code) => fail(code, 0),
    }
}

unsafe extern "win64" fn MulDiv(number: i32, numerator: i32, denominator: i32) -> i32 {
    if denominator == 0 {
        return -1;
    }
    let product = number as i64 * numerator as i64;
    // Rounds half away from zero, like Windows.
    let half = (denominator as i64).abs() / 2;
    let rounded = match (product < 0) == (denominator < 0) {
        true => (product.abs() + half) / (denominator as i64).abs(),
        false => -((product.abs() + half) / (denominator as i64).abs()),
    };
    i32::try_from(rounded).unwrap_or(-1)
}

// ---- The environment ----

/// The Windows environment variables. Windows names ignore case.
static ENVIRONMENT: LazyLock<Mutex<Vec<(String, String)>>> =
    LazyLock::new(|| Mutex::new(default_environment()));

fn default_environment() -> Vec<(String, String)> {
    let user = USER_FOLDER;
    let processors = processors().to_string();
    let mut variables: Vec<(String, String)> = [
        ("ALLUSERSPROFILE", r"C:\ProgramData"),
        ("APPDATA", &format!(r"{user}\AppData\Roaming")),
        ("CommonProgramFiles", r"C:\Program Files\Common Files"),
        ("COMPUTERNAME", COMPUTER_NAME),
        ("ComSpec", r"C:\windows\system32\cmd.exe"),
        ("HOMEDRIVE", "C:"),
        ("HOMEPATH", &user[2..]),
        ("LOCALAPPDATA", &format!(r"{user}\AppData\Local")),
        ("NUMBER_OF_PROCESSORS", &processors),
        ("OS", "Windows_NT"),
        (
            "Path",
            r"C:\windows\system32;C:\windows;C:\windows\system32\wbem",
        ),
        ("PATHEXT", ".COM;.EXE;.BAT;.CMD"),
        ("PROCESSOR_ARCHITECTURE", "AMD64"),
        (
            "PROCESSOR_IDENTIFIER",
            "Intel64 Family 6 Model 158 Stepping 10, GenuineIntel",
        ),
        ("PROCESSOR_LEVEL", "6"),
        ("PROCESSOR_REVISION", "9e0a"),
        ("ProgramData", r"C:\ProgramData"),
        ("ProgramFiles", r"C:\Program Files"),
        ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
        ("ProgramW6432", r"C:\Program Files"),
        ("PUBLIC", r"C:\users\Public"),
        ("SystemDrive", "C:"),
        ("SystemRoot", WINDOWS_FOLDER),
        ("TEMP", &format!(r"{user}\AppData\Local\Temp")),
        ("TMP", &format!(r"{user}\AppData\Local\Temp")),
        ("USERDOMAIN", COMPUTER_NAME),
        ("USERNAME", USER_NAME),
        ("USERPROFILE", user),
        ("windir", WINDOWS_FOLDER),
    ]
    .iter()
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .collect();
    // Steam's own variables, such as SteamAppId, are for the game too.
    for (name, value) in std::env::vars() {
        if name.starts_with("Steam") || name.starts_with("STEAM") {
            variables.push((name, value));
        }
    }
    variables
}

/// A Windows environment variable.
pub fn get_env(name: &str) -> Option<String> {
    let variables = lock(&ENVIRONMENT);
    variables
        .iter()
        .find(|(other, _)| other.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// Sets or, with `None`, removes a Windows environment variable.
pub fn set_env(name: &str, value: Option<&str>) {
    // Mac Steam reads these with getenv, such as SteamAppId, so they have to
    // be in the Mac environment too. Only these, because changing the Mac
    // environment isn't safe while other threads read it.
    if name.starts_with("Steam") {
        // SAFETY: Steam's variables are set by the game's start-up code,
        // before Steam's library reads them.
        unsafe {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
    let mut variables = lock(&ENVIRONMENT);
    let found = variables
        .iter()
        .position(|(other, _)| other.eq_ignore_ascii_case(name));
    match (value, found) {
        (Some(value), Some(i)) => variables[i].1 = value.to_string(),
        (Some(value), None) => variables.push((name.to_string(), value.to_string())),
        (None, Some(i)) => {
            variables.remove(i);
        }
        (None, None) => {}
    }
}

/// The environment block: `NAME=value` strings, each ending with a null,
/// then another null.
fn environment_block() -> String {
    let mut variables = lock(&ENVIRONMENT).clone();
    variables.sort_by_key(|(name, _)| name.to_uppercase());
    let mut block: String = variables
        .iter()
        .map(|(name, value)| format!("{name}={value}\0"))
        .collect();
    block.push('\0');
    block
}

fn heap_copy<T: Copy>(data: &[T]) -> *mut T {
    let memory = heap_alloc(size_of_val(data), false) as *mut T;
    if !memory.is_null() {
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), memory, data.len()) };
    }
    memory
}

unsafe extern "win64" fn GetEnvironmentStringsW() -> *mut u16 {
    heap_copy(&to_wide(&environment_block()))
}

unsafe extern "win64" fn GetEnvironmentStringsA() -> *mut u8 {
    heap_copy(&to_ansi(&environment_block()))
}

unsafe extern "win64" fn GetEnvironmentStrings() -> *mut u8 {
    heap_copy(&to_ansi(&environment_block()))
}

unsafe extern "win64" fn FreeEnvironmentStringsW(block: *mut u8) -> Bool {
    unsafe { heap_free(block) as Bool }
}

unsafe extern "win64" fn FreeEnvironmentStringsA(block: *mut u8) -> Bool {
    unsafe { heap_free(block) as Bool }
}

unsafe extern "win64" fn GetEnvironmentVariableW(
    name: *const u16,
    buffer: *mut u16,
    size: u32,
) -> u32 {
    match unsafe { wide(name) }.and_then(|name| get_env(&name)) {
        Some(value) => unsafe { put(&to_wide(&value), buffer, size) },
        None => fail(ERROR_ENVVAR_NOT_FOUND, 0),
    }
}

unsafe extern "win64" fn GetEnvironmentVariableA(
    name: *const u8,
    buffer: *mut u8,
    size: u32,
) -> u32 {
    match unsafe { ansi(name) }.and_then(|name| get_env(&name)) {
        Some(value) => unsafe { put(&to_ansi(&value), buffer, size) },
        None => fail(ERROR_ENVVAR_NOT_FOUND, 0),
    }
}

fn change_env(name: Option<String>, value: Option<String>) -> Bool {
    match name.filter(|name| !name.is_empty() && !name.contains('=')) {
        Some(name) => {
            set_env(&name, value.as_deref());
            TRUE
        }
        None => fail(ERROR_INVALID_PARAMETER, FALSE),
    }
}

unsafe extern "win64" fn SetEnvironmentVariableW(name: *const u16, value: *const u16) -> Bool {
    change_env(unsafe { wide(name) }, unsafe { wide(value) })
}

unsafe extern "win64" fn SetEnvironmentVariableA(name: *const u8, value: *const u8) -> Bool {
    change_env(unsafe { ansi(name) }, unsafe { ansi(value) })
}

/// Replaces each `%NAME%` with its value, leaving unknown ones alone.
pub fn expand_env(text: &str) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        result.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%').map(|end| (end, get_env(&after[..end]))) {
            Some((end, Some(value))) => {
                result.push_str(&value);
                rest = &after[end + 1..];
            }
            _ => {
                result.push('%');
                rest = after;
            }
        }
    }
    result + rest
}

unsafe extern "win64" fn ExpandEnvironmentStringsW(
    text: *const u16,
    buffer: *mut u16,
    size: u32,
) -> u32 {
    let Some(text) = (unsafe { wide(text) }) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    let expanded = to_wide(&expand_env(&text));
    unsafe { put(&expanded, buffer, size) };
    expanded.len() as u32 + 1
}

unsafe extern "win64" fn ExpandEnvironmentStringsA(
    text: *const u8,
    buffer: *mut u8,
    size: u32,
) -> u32 {
    let Some(text) = (unsafe { ansi(text) }) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    let expanded = to_ansi(&expand_env(&text));
    unsafe { put(&expanded, buffer, size) };
    expanded.len() as u32 + 1
}

// ---- Modules ----

/// The name the loader knows a DLL by: without folders, with `.dll` if it
/// has no extension, and without a dot at the end.
fn module_name(name: &str) -> String {
    let base = name.rsplit(['\\', '/']).next().unwrap_or(name);
    match base.strip_suffix('.') {
        Some(base) => base.to_string(),
        None if !base.contains('.') => format!("{base}.dll"),
        None => base.to_string(),
    }
}

fn load_library(name: Option<String>) -> usize {
    let Some(name) = name else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    // A name with a folder, such as `bin\x.dll`, is that file, from the
    // current folder if it isn't a full path.
    let wanted = match name.contains(['\\', '/']) {
        true => {
            let mut path = mac_path(&name).to_string_lossy().into_owned();
            if Path::new(&path).extension().is_none() && !path.ends_with('.') {
                path.push_str(".dll");
            }
            path.trim_end_matches('.').to_string()
        }
        false => module_name(&name),
    };
    match loader::load_library(&wanted) {
        Some(module) => module,
        None => {
            crate::log!("LoadLibrary: no {name}");
            fail(ERROR_MOD_NOT_FOUND, 0)
        }
    }
}

unsafe extern "win64" fn LoadLibraryA(name: *const u8) -> usize {
    load_library(unsafe { ansi(name) })
}

unsafe extern "win64" fn LoadLibraryW(name: *const u16) -> usize {
    load_library(unsafe { wide(name) })
}

unsafe extern "win64" fn LoadLibraryExA(name: *const u8, _file: usize, _flags: u32) -> usize {
    load_library(unsafe { ansi(name) })
}

unsafe extern "win64" fn LoadLibraryExW(name: *const u16, _file: usize, _flags: u32) -> usize {
    load_library(unsafe { wide(name) })
}

unsafe extern "win64" fn FreeLibrary(module: usize) -> Bool {
    match loader::free_library(module) {
        true => TRUE,
        false => fail(ERROR_MOD_NOT_FOUND, FALSE),
    }
}

fn module_handle(name: Option<String>) -> usize {
    let found = match name {
        None => loader::module_handle(None),
        Some(name) => loader::module_handle(Some(&module_name(&name))),
    };
    found.unwrap_or_else(|| fail(ERROR_MOD_NOT_FOUND, 0))
}

unsafe extern "win64" fn GetModuleHandleA(name: *const u8) -> usize {
    module_handle(unsafe { ansi(name) })
}

unsafe extern "win64" fn GetModuleHandleW(name: *const u16) -> usize {
    module_handle(unsafe { wide(name) })
}

/// The size of the PE image at `base`.
unsafe fn image_size(base: usize) -> Option<usize> {
    unsafe {
        if read_at::<u16>(base, 0) != 0x5a4d {
            return None;
        }
        let headers = base + read_at::<u32>(base, 0x3c) as usize;
        (read_at::<u32>(headers, 0) == 0x4550).then(|| read_at::<u32>(headers, 24 + 56) as usize)
    }
}

const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 1;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 2;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 4;

unsafe fn module_handle_ex(flags: u32, name: usize, module: *mut usize, wide_name: bool) -> Bool {
    if module.is_null() {
        return fail(ERROR_INVALID_PARAMETER, FALSE);
    }
    let find = || {
        if flags & GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS != 0 {
            return loader::module_containing(name);
        }
        let name = match wide_name {
            true => unsafe { wide(name as *const u16) },
            false => unsafe { ansi(name as *const u8) },
        };
        loader::module_handle(name.map(|name| module_name(&name)).as_deref())
    };
    // Unlike GetModuleHandle, this counts a use, which FreeLibrary ends. The
    // loader finds and counts it at once, so FreeLibrary can't unload it in
    // between.
    let count = flags & GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT == 0;
    let pin = flags & GET_MODULE_HANDLE_EX_FLAG_PIN != 0;
    let found =
        loader::reference_module(find, count, pin).unwrap_or_else(|| fail(ERROR_MOD_NOT_FOUND, 0));
    unsafe { *module = found };
    (found != 0) as Bool
}

unsafe extern "win64" fn GetModuleHandleExA(flags: u32, name: usize, module: *mut usize) -> Bool {
    unsafe { module_handle_ex(flags, name, module, false) }
}

unsafe extern "win64" fn GetModuleHandleExW(flags: u32, name: usize, module: *mut usize) -> Bool {
    unsafe { module_handle_ex(flags, name, module, true) }
}

/// The Windows path of a module, or of the .exe for 0.
fn module_file(module: usize) -> Option<String> {
    let module = match module {
        0 => loader::module_handle(None)?,
        _ => module,
    };
    loader::module_path(module).map(|path| windows_path(&path))
}

/// Copies a path the way `GetModuleFileName` does: one that doesn't fit is
/// cut short, and the result is then the buffer's size.
unsafe fn put_module_file<T: Copy + Default>(path: &[T], buffer: *mut T, size: u32) -> u32 {
    let copied = unsafe { put_cut(path, buffer, size as usize) };
    match copied < path.len() {
        true => fail(ERROR_INSUFFICIENT_BUFFER, size),
        false => {
            set_last_error(ERROR_SUCCESS);
            copied as u32
        }
    }
}

unsafe extern "win64" fn GetModuleFileNameA(module: usize, buffer: *mut u8, size: u32) -> u32 {
    match module_file(module) {
        Some(path) => unsafe { put_module_file(&to_ansi(&path), buffer, size) },
        None => fail(ERROR_MOD_NOT_FOUND, 0),
    }
}

unsafe extern "win64" fn GetModuleFileNameW(module: usize, buffer: *mut u16, size: u32) -> u32 {
    match module_file(module) {
        Some(path) => unsafe { put_module_file(&to_wide(&path), buffer, size) },
        None => fail(ERROR_MOD_NOT_FOUND, 0),
    }
}

unsafe extern "win64" fn GetProcAddress(module: usize, name: *const u8) -> usize {
    let module = match module {
        0 => loader::module_handle(None).unwrap_or(0),
        _ => module,
    };
    let name = match name as usize {
        number @ 0..0x10000 => format!("#{number}"),
        _ => unsafe { ansi(name) }.unwrap_or_default(),
    };
    loader::proc_address(module, &name).unwrap_or_else(|| fail(ERROR_PROC_NOT_FOUND, 0))
}

unsafe extern "win64" fn SetDllDirectoryW(_folder: *const u16) -> Bool {
    TRUE
}

unsafe extern "win64" fn SetDefaultDllDirectories(_flags: u32) -> Bool {
    TRUE
}

/// A resource type, name or language: a number, or a name in upper case.
#[derive(PartialEq, Eq, Debug)]
enum ResourceId {
    Number(u16),
    Name(String),
}

fn resource_id(pointer: usize, wide_text: bool) -> Option<ResourceId> {
    if pointer >> 16 == 0 {
        return Some(ResourceId::Number(pointer as u16));
    }
    let name = match wide_text {
        true => unsafe { wide(pointer as *const u16) }?,
        false => unsafe { ansi(pointer as *const u8) }?,
    };
    Some(
        match name
            .strip_prefix('#')
            .and_then(|number| number.parse().ok())
        {
            Some(number) => ResourceId::Number(number),
            None => ResourceId::Name(name.to_uppercase()),
        },
    )
}

/// Where a module's resources start.
unsafe fn resource_root(module: usize) -> Option<usize> {
    unsafe {
        image_size(module)?;
        let headers = module + read_at::<u32>(module, 0x3c) as usize;
        if read_at::<u16>(headers, 24) != 0x20b {
            return None;
        }
        let rva = read_at::<u32>(headers, 24 + 112 + 2 * 8) as usize;
        (rva != 0).then_some(module + rva)
    }
}

/// The entry in a resource folder for `id`, or the first one for `None`.
/// Returns its offset from the root, with the high bit set for folders.
unsafe fn resource_entry(root: usize, folder: usize, id: Option<&ResourceId>) -> Option<u32> {
    unsafe {
        let count = read_at::<u16>(folder, 12) as usize + read_at::<u16>(folder, 14) as usize;
        for i in 0..count {
            let entry = folder + 16 + i * 8;
            let (name, data) = (read_at::<u32>(entry, 0), read_at::<u32>(entry, 4));
            let matched = match id {
                None => true,
                Some(ResourceId::Number(number)) => {
                    name & 0x8000_0000 == 0 && name as u16 == *number
                }
                Some(ResourceId::Name(wanted)) if name & 0x8000_0000 != 0 => {
                    let text = root + (name & 0x7fff_ffff) as usize;
                    let length = read_at::<u16>(text, 0) as usize;
                    let units = slice::from_raw_parts((text + 2) as *const u16, length);
                    String::from_utf16_lossy(units).to_uppercase() == *wanted
                }
                Some(ResourceId::Name(_)) => false,
            };
            if matched {
                return Some(data);
            }
        }
        None
    }
}

/// Finds a resource's data entry, which is what an HRSRC points to.
unsafe fn find_resource(
    module: usize,
    kind: Option<ResourceId>,
    name: Option<ResourceId>,
    language: Option<u16>,
) -> usize {
    let module = match module {
        0 => loader::module_handle(None).unwrap_or(0),
        _ => module,
    };
    let (Some(kind), Some(name)) = (kind, name) else {
        return fail(ERROR_INVALID_PARAMETER, 0);
    };
    let Some(root) = (unsafe { resource_root(module) }) else {
        return fail(ERROR_RESOURCE_DATA_NOT_FOUND, 0);
    };
    let folder =
        |entry: u32| (entry & 0x8000_0000 != 0).then(|| root + (entry & 0x7fff_ffff) as usize);
    unsafe {
        let Some(kinds) = resource_entry(root, root, Some(&kind)).and_then(folder) else {
            return fail(ERROR_RESOURCE_TYPE_NOT_FOUND, 0);
        };
        let Some(languages) = resource_entry(root, kinds, Some(&name)).and_then(folder) else {
            return fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0);
        };
        // The language asked for, or neutral, or English, or any.
        let wanted = [language, Some(0), Some(LOCALE as u16)];
        let entry = wanted
            .iter()
            .flatten()
            .find_map(|&language| {
                resource_entry(root, languages, Some(&ResourceId::Number(language)))
            })
            .or_else(|| resource_entry(root, languages, None));
        match entry {
            Some(entry) if entry & 0x8000_0000 == 0 => root + entry as usize,
            _ => fail(ERROR_RESOURCE_NAME_NOT_FOUND, 0),
        }
    }
}

unsafe extern "win64" fn FindResourceA(module: usize, name: usize, kind: usize) -> usize {
    unsafe {
        find_resource(
            module,
            resource_id(kind, false),
            resource_id(name, false),
            None,
        )
    }
}

unsafe extern "win64" fn FindResourceW(module: usize, name: usize, kind: usize) -> usize {
    unsafe {
        find_resource(
            module,
            resource_id(kind, true),
            resource_id(name, true),
            None,
        )
    }
}

unsafe extern "win64" fn FindResourceExW(
    module: usize,
    kind: usize,
    name: usize,
    language: u16,
) -> usize {
    unsafe {
        find_resource(
            module,
            resource_id(kind, true),
            resource_id(name, true),
            Some(language),
        )
    }
}

unsafe extern "win64" fn LoadResource(module: usize, resource: usize) -> usize {
    if resource == 0 {
        return fail(ERROR_INVALID_PARAMETER, 0);
    }
    let module = match module {
        0 => loader::module_handle(None).unwrap_or(0),
        _ => module,
    };
    module + unsafe { read_at::<u32>(resource, 0) } as usize
}

unsafe extern "win64" fn LockResource(data: usize) -> usize {
    data
}

unsafe extern "win64" fn SizeofResource(_module: usize, resource: usize) -> u32 {
    match resource {
        0 => fail(ERROR_INVALID_PARAMETER, 0),
        _ => unsafe { read_at::<u32>(resource, 4) },
    }
}

unsafe extern "win64" fn FreeResource(_data: usize) -> Bool {
    FALSE
}

// ---- The registry ----

const REG_NONE: u32 = 0;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const REG_BINARY: u32 = 3;
const REG_DWORD: u32 = 4;
const REG_MULTI_SZ: u32 = 7;
const REG_QWORD: u32 = 11;

/// A registry key, with its subkeys by lower-case name.
#[derive(Default, Debug)]
struct Key {
    name: String,
    subkeys: BTreeMap<String, Key>,
    values: Vec<Value>,
}

/// A registry value: its name, type and bytes. Text is UTF-16 with a null.
#[derive(Clone, Debug)]
struct Value {
    name: String,
    kind: u32,
    data: Vec<u8>,
}

impl Key {
    fn get(&self, path: &[String]) -> Option<&Key> {
        path.iter()
            .try_fold(self, |key, part| key.subkeys.get(&part.to_lowercase()))
    }

    fn get_mut(&mut self, path: &[String]) -> Option<&mut Key> {
        path.iter()
            .try_fold(self, |key, part| key.subkeys.get_mut(&part.to_lowercase()))
    }

    /// Opens or makes a key. Returns whether it made it.
    fn create(&mut self, path: &[String]) -> (&mut Key, bool) {
        let mut key = self;
        let mut made = false;
        for part in path {
            key = key.subkeys.entry(part.to_lowercase()).or_insert_with(|| {
                made = true;
                Key {
                    name: part.clone(),
                    ..Key::default()
                }
            });
        }
        (key, made)
    }

    fn value(&self, name: &str) -> Option<&Value> {
        self.values
            .iter()
            .find(|value| value.name.eq_ignore_ascii_case(name))
    }

    fn set(&mut self, name: &str, kind: u32, data: Vec<u8>) {
        match self
            .values
            .iter_mut()
            .find(|value| value.name.eq_ignore_ascii_case(name))
        {
            Some(value) => {
                value.kind = kind;
                value.data = data;
            }
            None => self.values.push(Value {
                name: name.to_string(),
                kind,
                data,
            }),
        }
    }
}

/// The registry, which the game sees, and the file it's saved in.
struct Registry {
    root: Key,
    file: Option<PathBuf>,
}

const ROOT_KEYS: [&str; 4] = [
    "HKEY_LOCAL_MACHINE",
    "HKEY_CURRENT_USER",
    "HKEY_USERS",
    "HKEY_CURRENT_CONFIG",
];

/// The full name for a root key, which .reg files may shorten.
fn root_key(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_uppercase().as_str() {
        "HKEY_LOCAL_MACHINE" | "HKLM" => ROOT_KEYS[0],
        "HKEY_CURRENT_USER" | "HKCU" => ROOT_KEYS[1],
        "HKEY_USERS" | "HKU" => ROOT_KEYS[2],
        "HKEY_CURRENT_CONFIG" | "HKCC" => ROOT_KEYS[3],
        _ => return None,
    })
}

/// A key's path from a name like `HKEY_CURRENT_USER\Software\Valve`.
fn registry_path(name: &str) -> Option<Vec<String>> {
    let mut parts = name.split('\\').filter(|part| !part.is_empty());
    let first = parts.next()?;
    let mut path = match first.to_ascii_uppercase().as_str() {
        "HKEY_CLASSES_ROOT" | "HKCR" => vec![
            ROOT_KEYS[0].to_string(),
            "Software".into(),
            "Classes".into(),
        ],
        _ => vec![root_key(first)?.to_string()],
    };
    path.extend(parts.map(str::to_string));
    Some(path)
}

fn wide_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn units(data: &[u8]) -> Vec<u16> {
    data.as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect()
}

/// Text in a .reg file's quotes.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Reads a quoted string at the start of `text`. Returns it and the rest.
fn read_quoted(text: &str) -> Option<(String, &str)> {
    let mut chars = text.strip_prefix('"')?.char_indices();
    let mut result = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => result.push(chars.next()?.1),
            '"' => return Some((result, &text[i + 2..])),
            _ => result.push(c),
        }
    }
    None
}

fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    text.split(',')
        .map(str::trim)
        .filter(|byte| !byte.is_empty())
        .map(|byte| u8::from_str_radix(byte, 16).ok())
        .collect()
}

impl Registry {
    fn empty(file: Option<PathBuf>) -> Registry {
        let mut root = Key::default();
        for name in ROOT_KEYS {
            root.create(&[name.to_string()]);
        }
        Registry { root, file }
    }

    /// Reads the registry from a file, if there is one, and adds what
    /// Windows always has.
    fn load(file: PathBuf) -> Registry {
        let mut registry = Registry::empty(Some(file.clone()));
        if let Ok(text) = fs::read_to_string(&file) {
            registry.read(&text);
        }
        registry.add_defaults();
        registry
    }

    /// Adds the keys and values in a .reg file's text.
    fn read(&mut self, text: &str) {
        let mut current: Option<Vec<String>> = None;
        for line in text.lines().map(str::trim) {
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                current = registry_path(name);
                if let Some(path) = &current {
                    self.root.create(path);
                }
                continue;
            }
            let Some(path) = &current else {
                continue;
            };
            let (name, rest) = match line.strip_prefix('@') {
                Some(rest) => (String::new(), rest),
                None => match read_quoted(line) {
                    Some(found) => found,
                    None => continue,
                },
            };
            let Some(value) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            let value = value.trim();
            let parsed = if value.starts_with('"') {
                read_quoted(value).map(|(text, _)| (REG_SZ, wide_bytes(&text)))
            } else if let Some(number) = value.strip_prefix("dword:") {
                u32::from_str_radix(number.trim(), 16)
                    .ok()
                    .map(|number| (REG_DWORD, number.to_le_bytes().to_vec()))
            } else if let Some(bytes) = value.strip_prefix("hex:") {
                hex_bytes(bytes).map(|bytes| (REG_BINARY, bytes))
            } else if let Some(rest) = value.strip_prefix("hex(") {
                rest.split_once("):").and_then(|(kind, bytes)| {
                    Some((u32::from_str_radix(kind, 16).ok()?, hex_bytes(bytes)?))
                })
            } else {
                None
            };
            if let Some((kind, data)) = parsed {
                self.root.create(path).0.set(&name, kind, data);
            }
        }
    }

    /// The registry as .reg file text.
    fn text(&self) -> String {
        fn write_key(key: &Key, path: &str, text: &mut String) {
            text.push_str(&format!("[{path}]\n"));
            for value in &key.values {
                let name = match value.name.is_empty() {
                    true => "@".to_string(),
                    false => quoted(&value.name),
                };
                let units = units(&value.data);
                let plain_text = value.kind == REG_SZ
                    && value.data.len() % 2 == 0
                    && units.last() == Some(&0)
                    && !units[..units.len() - 1]
                        .iter()
                        .any(|&unit| unit == 0 || unit == 10 || unit == 13);
                let data = match String::from_utf16(
                    units.get(..units.len().saturating_sub(1)).unwrap_or(&[]),
                ) {
                    Ok(string) if plain_text => quoted(&string),
                    _ if value.kind == REG_DWORD && value.data.len() == 4 => {
                        let number =
                            u32::from_le_bytes(value.data[..4].try_into().expect("4 bytes"));
                        format!("dword:{number:08x}")
                    }
                    _ => {
                        let bytes: Vec<String> = value
                            .data
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect();
                        match value.kind {
                            REG_BINARY => format!("hex:{}", bytes.join(",")),
                            kind => format!("hex({kind:x}):{}", bytes.join(",")),
                        }
                    }
                };
                text.push_str(&format!("{name}={data}\n"));
            }
            text.push('\n');
            for subkey in key.subkeys.values() {
                write_key(subkey, &format!("{path}\\{}", subkey.name), text);
            }
        }
        let mut text = String::from(
            "; Just Cause 3's Windows registry. Change it only while the game is closed.\n\n",
        );
        for key in self.root.subkeys.values() {
            write_key(key, &key.name, &mut text);
        }
        text
    }

    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let new = file.with_extension("reg.new");
        let saved = fs::create_dir_all(file.parent().unwrap_or(Path::new("/")))
            .and_then(|()| fs::write(&new, self.text()))
            .and_then(|()| fs::rename(&new, file));
        if let Err(error) = saved {
            crate::log!("can't save the registry to {}: {error}", file.display());
        }
    }

    /// Sets a value unless it's there already.
    fn default_value(&mut self, path: &str, name: &str, kind: u32, data: Vec<u8>) {
        let path = registry_path(path).expect("a root key");
        let key = self.root.create(&path).0;
        if key.value(name).is_none() {
            key.set(name, kind, data);
        }
    }

    fn add_defaults(&mut self) {
        let version = r"HKEY_LOCAL_MACHINE\Software\Microsoft\Windows NT\CurrentVersion";
        let (major, minor, build) = WINDOWS_VERSION;
        for (name, value) in [
            ("ProductName", "Windows 10 Pro"),
            ("CurrentVersion", "6.3"),
            ("CurrentBuild", &build.to_string()),
            ("CurrentBuildNumber", &build.to_string()),
            ("EditionID", "Professional"),
            ("InstallationType", "Client"),
            ("ReleaseId", "2009"),
            ("DisplayVersion", "22H2"),
            ("RegisteredOwner", USER_NAME),
            ("SystemRoot", WINDOWS_FOLDER),
        ] {
            self.default_value(version, name, REG_SZ, wide_bytes(value));
        }
        self.default_value(
            version,
            "CurrentMajorVersionNumber",
            REG_DWORD,
            major.to_le_bytes().to_vec(),
        );
        self.default_value(
            version,
            "CurrentMinorVersionNumber",
            REG_DWORD,
            minor.to_le_bytes().to_vec(),
        );
        let windows = r"HKEY_LOCAL_MACHINE\Software\Microsoft\Windows\CurrentVersion";
        for (name, value) in [
            ("ProgramFilesDir", r"C:\Program Files"),
            ("ProgramFilesDir (x86)", r"C:\Program Files (x86)"),
            ("CommonFilesDir", r"C:\Program Files\Common Files"),
        ] {
            self.default_value(windows, name, REG_SZ, wide_bytes(value));
        }
        self.default_value(
            r"HKEY_LOCAL_MACHINE\Software\Microsoft\DirectX",
            "Version",
            REG_SZ,
            wide_bytes("4.09.00.0904"),
        );
        let cpu_name = mac::sysctl_text("machdep.cpu.brand_string")
            .unwrap_or_else(|| "Intel(R) Core(TM) CPU".into());
        let megahertz =
            mac::sysctl_number("hw.cpufrequency").map_or(3000, |hertz| (hertz / 1_000_000) as u32);
        for i in 0..processors() {
            let cpu =
                format!(r"HKEY_LOCAL_MACHINE\HARDWARE\DESCRIPTION\System\CentralProcessor\{i}");
            self.default_value(&cpu, "ProcessorNameString", REG_SZ, wide_bytes(&cpu_name));
            self.default_value(
                &cpu,
                "Identifier",
                REG_SZ,
                wide_bytes("Intel64 Family 6 Model 158 Stepping 10"),
            );
            self.default_value(&cpu, "VendorIdentifier", REG_SZ, wide_bytes("GenuineIntel"));
            self.default_value(&cpu, "~MHz", REG_DWORD, megahertz.to_le_bytes().to_vec());
        }
        self.root
            .create(&registry_path(r"HKEY_CURRENT_USER\Software").expect("a root key"));
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> =
    LazyLock::new(|| Mutex::new(Registry::load(drives().c.join("windows/registry.reg"))));

/// The file the registry is saved in.
pub fn registry_file() -> PathBuf {
    drives().c.join("windows/registry.reg")
}

/// A registry value's type and bytes, for other DLLs. `key` is a full name,
/// such as `HKEY_CURRENT_USER\Software\Valve\Steam`.
pub fn registry_value(key: &str, name: &str) -> Option<(u32, Vec<u8>)> {
    let path = registry_path(key)?;
    let registry = lock(&REGISTRY);
    let value = registry.root.get(&path)?.value(name)?;
    Some((value.kind, value.data.clone()))
}

/// Sets a registry value for other DLLs, making the key if it's missing.
pub fn set_registry_value(key: &str, name: &str, kind: u32, data: &[u8]) -> bool {
    let Some(path) = registry_path(key) else {
        return false;
    };
    let mut registry = lock(&REGISTRY);
    registry.root.create(&path).0.set(name, kind, data.to_vec());
    registry.save();
    true
}

/// A key handle from `RegOpenKeyEx` or `RegCreateKeyEx`.
struct RegistryKey(Vec<String>);

impl Object for RegistryKey {}

const ERROR_UNSUPPORTED_TYPE: u32 = 1630;

/// The path for a key handle, including the predefined ones such as
/// HKEY_LOCAL_MACHINE, which are `0x80000002` and the like.
fn key_handle_path(key: usize) -> Result<Vec<String>, u32> {
    let low = key as u32;
    let high = (key >> 32) as u32;
    if (high == 0 || high == u32::MAX) && (0x8000_0000..=0x8000_0006).contains(&low) {
        let name = match low {
            0x8000_0000 => "HKEY_CLASSES_ROOT",
            0x8000_0001 => ROOT_KEYS[1],
            0x8000_0002 => ROOT_KEYS[0],
            0x8000_0003 => ROOT_KEYS[2],
            0x8000_0005 => ROOT_KEYS[3],
            _ => return Err(ERROR_INVALID_HANDLE),
        };
        return registry_path(name).ok_or(ERROR_INVALID_HANDLE);
    }
    handles::get_as::<RegistryKey>(key)
        .map(|key| key.0.clone())
        .ok_or(ERROR_INVALID_HANDLE)
}

fn subkey_path(key: usize, subkey: Option<&str>) -> Result<Vec<String>, u32> {
    let mut path = key_handle_path(key)?;
    path.extend(
        subkey
            .unwrap_or_default()
            .split('\\')
            .filter(|part| !part.is_empty())
            .map(str::to_string),
    );
    Ok(path)
}

fn open_key(key: usize, subkey: Option<String>, result: *mut usize) -> u32 {
    if result.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    let path = match subkey_path(key, subkey.as_deref()) {
        Ok(path) => path,
        Err(code) => return code,
    };
    if lock(&REGISTRY).root.get(&path).is_none() {
        unsafe { *result = 0 };
        return ERROR_FILE_NOT_FOUND;
    }
    unsafe { *result = handles::insert(Arc::new(RegistryKey(path))) };
    ERROR_SUCCESS
}

fn create_key(
    key: usize,
    subkey: Option<String>,
    result: *mut usize,
    disposition: *mut u32,
) -> u32 {
    if result.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    let path = match subkey_path(key, subkey.as_deref()) {
        Ok(path) => path,
        Err(code) => return code,
    };
    let mut registry = lock(&REGISTRY);
    let made = registry.root.create(&path).1;
    if made {
        registry.save();
    }
    drop(registry);
    unsafe {
        set(disposition, if made { 1 } else { 2 });
        *result = handles::insert(Arc::new(RegistryKey(path)));
    }
    ERROR_SUCCESS
}

unsafe extern "win64" fn RegOpenKeyExW(
    key: usize,
    subkey: *const u16,
    _options: u32,
    _access: u32,
    result: *mut usize,
) -> u32 {
    open_key(key, unsafe { wide(subkey) }, result)
}

unsafe extern "win64" fn RegOpenKeyExA(
    key: usize,
    subkey: *const u8,
    _options: u32,
    _access: u32,
    result: *mut usize,
) -> u32 {
    open_key(key, unsafe { ansi(subkey) }, result)
}

unsafe extern "win64" fn RegOpenKeyW(key: usize, subkey: *const u16, result: *mut usize) -> u32 {
    open_key(key, unsafe { wide(subkey) }, result)
}

unsafe extern "win64" fn RegOpenKeyA(key: usize, subkey: *const u8, result: *mut usize) -> u32 {
    open_key(key, unsafe { ansi(subkey) }, result)
}

unsafe extern "win64" fn RegCreateKeyExW(
    key: usize,
    subkey: *const u16,
    _reserved: u32,
    _class: *const u16,
    _options: u32,
    _access: u32,
    _security: usize,
    result: *mut usize,
    disposition: *mut u32,
) -> u32 {
    create_key(key, unsafe { wide(subkey) }, result, disposition)
}

unsafe extern "win64" fn RegCreateKeyExA(
    key: usize,
    subkey: *const u8,
    _reserved: u32,
    _class: *const u8,
    _options: u32,
    _access: u32,
    _security: usize,
    result: *mut usize,
    disposition: *mut u32,
) -> u32 {
    create_key(key, unsafe { ansi(subkey) }, result, disposition)
}

unsafe extern "win64" fn RegCreateKeyW(key: usize, subkey: *const u16, result: *mut usize) -> u32 {
    create_key(key, unsafe { wide(subkey) }, result, ptr::null_mut())
}

unsafe extern "win64" fn RegCreateKeyA(key: usize, subkey: *const u8, result: *mut usize) -> u32 {
    create_key(key, unsafe { ansi(subkey) }, result, ptr::null_mut())
}

unsafe extern "win64" fn RegCloseKey(key: usize) -> u32 {
    match key_handle_path(key) {
        Ok(_) if handles::get_as::<RegistryKey>(key).is_none() => ERROR_SUCCESS,
        Ok(_) => {
            handles::close(key);
            ERROR_SUCCESS
        }
        Err(code) => code,
    }
}

unsafe extern "win64" fn RegFlushKey(_key: usize) -> u32 {
    ERROR_SUCCESS
}

fn is_text(kind: u32) -> bool {
    matches!(kind, REG_SZ | REG_EXPAND_SZ | REG_MULTI_SZ)
}

/// A value's data for an A function, with text in the Windows code page.
fn ansi_data(kind: u32, data: &[u8]) -> Vec<u8> {
    match is_text(kind) {
        true => CodePage::ANSI.encode(&units(data), b'?').0,
        false => data.to_vec(),
    }
}

/// Data from an A function, with text turned into UTF-16.
fn data_from_ansi(kind: u32, data: &[u8]) -> Vec<u8> {
    match is_text(kind) {
        true => CodePage::ANSI
            .decode(data)
            .0
            .iter()
            .flat_map(|unit| unit.to_le_bytes())
            .collect(),
        false => data.to_vec(),
    }
}

/// Copies a value's data the way `RegQueryValueEx` does.
unsafe fn put_data(
    data: &[u8],
    kind: u32,
    kind_out: *mut u32,
    buffer: *mut u8,
    size: *mut u32,
) -> u32 {
    unsafe {
        set(kind_out, kind);
        if size.is_null() {
            return if buffer.is_null() {
                ERROR_SUCCESS
            } else {
                ERROR_INVALID_PARAMETER
            };
        }
        let room = *size;
        *size = data.len() as u32;
        if buffer.is_null() {
            return ERROR_SUCCESS;
        }
        if (room as usize) < data.len() {
            return ERROR_MORE_DATA;
        }
        ptr::copy_nonoverlapping(data.as_ptr(), buffer, data.len());
    }
    ERROR_SUCCESS
}

/// Finds a value. Returns its type and data.
fn query_value(
    key: usize,
    subkey: Option<&str>,
    name: Option<&str>,
) -> Result<(u32, Vec<u8>), u32> {
    let path = subkey_path(key, subkey)?;
    let registry = lock(&REGISTRY);
    let key = registry.root.get(&path).ok_or(match subkey {
        Some(_) => ERROR_FILE_NOT_FOUND,
        None => ERROR_KEY_DELETED,
    })?;
    let value = key
        .value(name.unwrap_or_default())
        .ok_or(ERROR_FILE_NOT_FOUND)?;
    Ok((value.kind, value.data.clone()))
}

unsafe extern "win64" fn RegQueryValueExW(
    key: usize,
    name: *const u16,
    _: usize,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    match query_value(key, None, unsafe { wide(name) }.as_deref()) {
        Ok((found, value)) => unsafe { put_data(&value, found, kind, data, size) },
        Err(code) => code,
    }
}

unsafe extern "win64" fn RegQueryValueExA(
    key: usize,
    name: *const u8,
    _: usize,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    match query_value(key, None, unsafe { ansi(name) }.as_deref()) {
        Ok((found, value)) => unsafe {
            put_data(&ansi_data(found, &value), found, kind, data, size)
        },
        Err(code) => code,
    }
}

/// The RRF_RT_* flag for a value type.
fn type_flag(kind: u32) -> u32 {
    match kind {
        REG_NONE => 1,
        REG_SZ => 2,
        REG_EXPAND_SZ => 4,
        REG_BINARY => 8,
        REG_DWORD => 0x10,
        REG_MULTI_SZ => 0x20,
        REG_QWORD => 0x40,
        _ => 0xffff,
    }
}

unsafe fn get_value(
    key: usize,
    subkey: Option<String>,
    name: Option<String>,
    flags: u32,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
    wide_text: bool,
) -> u32 {
    match query_value(key, subkey.as_deref(), name.as_deref()) {
        Ok((found, _)) if flags & 0xffff & type_flag(found) == 0 => ERROR_UNSUPPORTED_TYPE,
        Ok((found, value)) => {
            let value = if wide_text {
                value
            } else {
                ansi_data(found, &value)
            };
            unsafe { put_data(&value, found, kind, data, size) }
        }
        Err(code) => code,
    }
}

unsafe extern "win64" fn RegGetValueW(
    key: usize,
    subkey: *const u16,
    name: *const u16,
    flags: u32,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    unsafe { get_value(key, wide(subkey), wide(name), flags, kind, data, size, true) }
}

unsafe extern "win64" fn RegGetValueA(
    key: usize,
    subkey: *const u8,
    name: *const u8,
    flags: u32,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    unsafe {
        get_value(
            key,
            ansi(subkey),
            ansi(name),
            flags,
            kind,
            data,
            size,
            false,
        )
    }
}

fn set_value(key: usize, name: Option<String>, kind: u32, data: Vec<u8>) -> u32 {
    let path = match key_handle_path(key) {
        Ok(path) => path,
        Err(code) => return code,
    };
    let mut registry = lock(&REGISTRY);
    let Some(key) = registry.root.get_mut(&path) else {
        return ERROR_KEY_DELETED;
    };
    key.set(&name.unwrap_or_default(), kind, data);
    registry.save();
    ERROR_SUCCESS
}

unsafe extern "win64" fn RegSetValueExW(
    key: usize,
    name: *const u16,
    _: u32,
    kind: u32,
    data: *const u8,
    size: u32,
) -> u32 {
    let data = unsafe { ansi_slice(data, size as i32) }.to_vec();
    set_value(key, unsafe { wide(name) }, kind, data)
}

unsafe extern "win64" fn RegSetValueExA(
    key: usize,
    name: *const u8,
    _: u32,
    kind: u32,
    data: *const u8,
    size: u32,
) -> u32 {
    let data = data_from_ansi(kind, unsafe { ansi_slice(data, size as i32) });
    set_value(key, unsafe { ansi(name) }, kind, data)
}

fn delete_key(key: usize, subkey: Option<String>) -> u32 {
    let path = match subkey_path(key, subkey.as_deref()) {
        Ok(path) => path,
        Err(code) => return code,
    };
    let Some((last, parent)) = path.split_last() else {
        return ERROR_ACCESS_DENIED;
    };
    if parent.is_empty() {
        return ERROR_ACCESS_DENIED;
    }
    let mut registry = lock(&REGISTRY);
    let Some(parent) = registry.root.get_mut(parent) else {
        return ERROR_FILE_NOT_FOUND;
    };
    match parent.subkeys.get(&last.to_lowercase()) {
        None => return ERROR_FILE_NOT_FOUND,
        Some(key) if !key.subkeys.is_empty() => return ERROR_ACCESS_DENIED,
        Some(_) => {
            parent.subkeys.remove(&last.to_lowercase());
        }
    }
    registry.save();
    ERROR_SUCCESS
}

unsafe extern "win64" fn RegDeleteKeyW(key: usize, subkey: *const u16) -> u32 {
    delete_key(key, unsafe { wide(subkey) })
}

unsafe extern "win64" fn RegDeleteKeyA(key: usize, subkey: *const u8) -> u32 {
    delete_key(key, unsafe { ansi(subkey) })
}

fn delete_value(key: usize, name: Option<String>) -> u32 {
    let path = match key_handle_path(key) {
        Ok(path) => path,
        Err(code) => return code,
    };
    let name = name.unwrap_or_default();
    let mut registry = lock(&REGISTRY);
    let Some(key) = registry.root.get_mut(&path) else {
        return ERROR_KEY_DELETED;
    };
    let before = key.values.len();
    key.values
        .retain(|value| !value.name.eq_ignore_ascii_case(&name));
    if key.values.len() == before {
        return ERROR_FILE_NOT_FOUND;
    }
    registry.save();
    ERROR_SUCCESS
}

unsafe extern "win64" fn RegDeleteValueW(key: usize, name: *const u16) -> u32 {
    delete_value(key, unsafe { wide(name) })
}

unsafe extern "win64" fn RegDeleteValueA(key: usize, name: *const u8) -> u32 {
    delete_value(key, unsafe { ansi(name) })
}

/// Copies a name for the RegEnum functions: `length` is the room in
/// characters, and becomes the length without the null.
unsafe fn put_enum_name<T: Copy + Default>(name: &[T], buffer: *mut T, length: *mut u32) -> u32 {
    if buffer.is_null() || length.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    unsafe {
        if (*length as usize) <= name.len() {
            return ERROR_MORE_DATA;
        }
        put(name, buffer, *length);
        *length = name.len() as u32;
    }
    ERROR_SUCCESS
}

/// The name of a key's subkey, by number.
fn subkey_name(key: usize, index: u32) -> Result<String, u32> {
    let path = key_handle_path(key)?;
    let registry = lock(&REGISTRY);
    let key = registry.root.get(&path).ok_or(ERROR_KEY_DELETED)?;
    key.subkeys
        .values()
        .nth(index as usize)
        .map(|subkey| subkey.name.clone())
        .ok_or(ERROR_NO_MORE_ITEMS)
}

unsafe extern "win64" fn RegEnumKeyExW(
    key: usize,
    index: u32,
    name: *mut u16,
    length: *mut u32,
    _: usize,
    class: *mut u16,
    class_length: *mut u32,
    time: *mut u64,
) -> u32 {
    match subkey_name(key, index) {
        Ok(found) => unsafe {
            if !class.is_null() && !class_length.is_null() && *class_length > 0 {
                *class = 0;
            }
            set(class_length, 0);
            set(time, started());
            put_enum_name(&to_wide(&found), name, length)
        },
        Err(code) => code,
    }
}

unsafe extern "win64" fn RegEnumKeyExA(
    key: usize,
    index: u32,
    name: *mut u8,
    length: *mut u32,
    _: usize,
    class: *mut u8,
    class_length: *mut u32,
    time: *mut u64,
) -> u32 {
    match subkey_name(key, index) {
        Ok(found) => unsafe {
            if !class.is_null() && !class_length.is_null() && *class_length > 0 {
                *class = 0;
            }
            set(class_length, 0);
            set(time, started());
            put_enum_name(&to_ansi(&found), name, length)
        },
        Err(code) => code,
    }
}

unsafe extern "win64" fn RegEnumKeyW(key: usize, index: u32, name: *mut u16, size: u32) -> u32 {
    let mut length = size;
    unsafe {
        RegEnumKeyExW(
            key,
            index,
            name,
            &mut length,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    }
}

unsafe extern "win64" fn RegEnumKeyA(key: usize, index: u32, name: *mut u8, size: u32) -> u32 {
    let mut length = size;
    unsafe {
        RegEnumKeyExA(
            key,
            index,
            name,
            &mut length,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    }
}

fn value_at(key: usize, index: u32) -> Result<Value, u32> {
    let path = key_handle_path(key)?;
    let registry = lock(&REGISTRY);
    let key = registry.root.get(&path).ok_or(ERROR_KEY_DELETED)?;
    key.values
        .get(index as usize)
        .cloned()
        .ok_or(ERROR_NO_MORE_ITEMS)
}

unsafe extern "win64" fn RegEnumValueW(
    key: usize,
    index: u32,
    name: *mut u16,
    length: *mut u32,
    _: usize,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    match value_at(key, index) {
        Ok(value) => match unsafe { put_enum_name(&to_wide(&value.name), name, length) } {
            ERROR_SUCCESS => unsafe { put_data(&value.data, value.kind, kind, data, size) },
            code => code,
        },
        Err(code) => code,
    }
}

unsafe extern "win64" fn RegEnumValueA(
    key: usize,
    index: u32,
    name: *mut u8,
    length: *mut u32,
    _: usize,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> u32 {
    match value_at(key, index) {
        Ok(value) => match unsafe { put_enum_name(&to_ansi(&value.name), name, length) } {
            ERROR_SUCCESS => unsafe {
                put_data(
                    &ansi_data(value.kind, &value.data),
                    value.kind,
                    kind,
                    data,
                    size,
                )
            },
            code => code,
        },
        Err(code) => code,
    }
}

unsafe fn query_info(
    key: usize,
    class: usize,
    class_length: *mut u32,
    subkeys: *mut u32,
    longest_subkey: *mut u32,
    longest_class: *mut u32,
    values: *mut u32,
    longest_name: *mut u32,
    longest_data: *mut u32,
    security: *mut u32,
    time: *mut u64,
) -> u32 {
    let path = match key_handle_path(key) {
        Ok(path) => path,
        Err(code) => return code,
    };
    let registry = lock(&REGISTRY);
    let Some(key) = registry.root.get(&path) else {
        return ERROR_KEY_DELETED;
    };
    let longest = |lengths: &mut dyn Iterator<Item = usize>| lengths.max().unwrap_or(0) as u32;
    unsafe {
        if class != 0 && !class_length.is_null() && *class_length > 0 {
            *(class as *mut u8) = 0;
            *((class as *mut u8).add(1)) = 0;
        }
        set(class_length, 0);
        set(subkeys, key.subkeys.len() as u32);
        set(
            longest_subkey,
            longest(
                &mut key
                    .subkeys
                    .values()
                    .map(|key| key.name.encode_utf16().count()),
            ),
        );
        set(longest_class, 0);
        set(values, key.values.len() as u32);
        set(
            longest_name,
            longest(
                &mut key
                    .values
                    .iter()
                    .map(|value| value.name.encode_utf16().count()),
            ),
        );
        set(
            longest_data,
            longest(&mut key.values.iter().map(|value| value.data.len())),
        );
        set(security, 0);
        set(time, started());
    }
    ERROR_SUCCESS
}

unsafe extern "win64" fn RegQueryInfoKeyW(
    key: usize,
    class: *mut u16,
    class_length: *mut u32,
    _: usize,
    subkeys: *mut u32,
    longest_subkey: *mut u32,
    longest_class: *mut u32,
    values: *mut u32,
    longest_name: *mut u32,
    longest_data: *mut u32,
    security: *mut u32,
    time: *mut u64,
) -> u32 {
    unsafe {
        query_info(
            key,
            class as usize,
            class_length,
            subkeys,
            longest_subkey,
            longest_class,
            values,
            longest_name,
            longest_data,
            security,
            time,
        )
    }
}

unsafe extern "win64" fn RegQueryInfoKeyA(
    key: usize,
    class: *mut u8,
    class_length: *mut u32,
    _: usize,
    subkeys: *mut u32,
    longest_subkey: *mut u32,
    longest_class: *mut u32,
    values: *mut u32,
    longest_name: *mut u32,
    longest_data: *mut u32,
    security: *mut u32,
    time: *mut u64,
) -> u32 {
    unsafe {
        query_info(
            key,
            class as usize,
            class_length,
            subkeys,
            longest_subkey,
            longest_class,
            values,
            longest_name,
            longest_data,
            security,
            time,
        )
    }
}

// ---- The rest of advapi32 ----

unsafe extern "win64" fn GetUserNameA(buffer: *mut u8, size: *mut u32) -> Bool {
    unsafe {
        put_name(
            &to_ansi(USER_NAME),
            buffer,
            size,
            true,
            ERROR_INSUFFICIENT_BUFFER,
        )
    }
}

unsafe extern "win64" fn GetUserNameW(buffer: *mut u16, size: *mut u32) -> Bool {
    unsafe {
        put_name(
            &to_wide(USER_NAME),
            buffer,
            size,
            true,
            ERROR_INSUFFICIENT_BUFFER,
        )
    }
}

/// Cryptography providers are only used for random numbers, so any handle
/// that isn't 0 will do.
unsafe extern "win64" fn CryptAcquireContextA(
    provider: *mut usize,
    _: *const u8,
    _: *const u8,
    _: u32,
    _: u32,
) -> Bool {
    unsafe { set(provider, 1) };
    TRUE
}

unsafe extern "win64" fn CryptAcquireContextW(
    provider: *mut usize,
    _: *const u16,
    _: *const u16,
    _: u32,
    _: u32,
) -> Bool {
    unsafe { set(provider, 1) };
    TRUE
}

unsafe extern "win64" fn CryptGenRandom(_provider: usize, length: u32, buffer: *mut u8) -> Bool {
    // SAFETY: the game gives a buffer of `length` bytes.
    unsafe { mac::arc4random_buf(buffer.cast(), length as usize) };
    TRUE
}

unsafe extern "win64" fn CryptReleaseContext(_provider: usize, _flags: u32) -> Bool {
    TRUE
}

/// RtlGenRandom, which the C library's `rand_s` uses.
unsafe extern "win64" fn SystemFunction036(buffer: *mut u8, length: u32) -> u8 {
    unsafe { mac::arc4random_buf(buffer.cast(), length as usize) };
    1
}

/// An access token. The player can do everything a game needs.
struct Token;

impl Object for Token {}

unsafe extern "win64" fn OpenProcessToken(
    _process: usize,
    _access: u32,
    token: *mut usize,
) -> Bool {
    unsafe { set(token, handles::insert(Arc::new(Token))) };
    TRUE
}

unsafe extern "win64" fn OpenThreadToken(
    _thread: usize,
    _access: u32,
    _as_self: Bool,
    token: *mut usize,
) -> Bool {
    unsafe { set(token, 0) };
    fail(1008, FALSE) // ERROR_NO_TOKEN
}

unsafe extern "win64" fn GetTokenInformation(
    _token: usize,
    class: u32,
    info: *mut u8,
    length: u32,
    needed: *mut u32,
) -> Bool {
    // TokenElevationType says "default", and TokenElevation says not raised.
    let value: u32 = match class {
        18 => 1,
        20 => 0,
        _ => return fail(ERROR_INVALID_PARAMETER, FALSE),
    };
    unsafe { set(needed, 4) };
    if info.is_null() || length < 4 {
        return fail(ERROR_INSUFFICIENT_BUFFER, FALSE);
    }
    unsafe { (info as *mut u32).write_unaligned(value) };
    TRUE
}

/// The number Windows gives a privilege, such as SeDebugPrivilege.
fn privilege(name: &str) -> u32 {
    const NAMES: [&str; 35] = [
        "",
        "",
        "SeCreateTokenPrivilege",
        "SeAssignPrimaryTokenPrivilege",
        "SeLockMemoryPrivilege",
        "SeIncreaseQuotaPrivilege",
        "SeMachineAccountPrivilege",
        "SeTcbPrivilege",
        "SeSecurityPrivilege",
        "SeTakeOwnershipPrivilege",
        "SeLoadDriverPrivilege",
        "SeSystemProfilePrivilege",
        "SeSystemtimePrivilege",
        "SeProfileSingleProcessPrivilege",
        "SeIncreaseBasePriorityPrivilege",
        "SeCreatePagefilePrivilege",
        "SeCreatePermanentPrivilege",
        "SeBackupPrivilege",
        "SeRestorePrivilege",
        "SeShutdownPrivilege",
        "SeDebugPrivilege",
        "SeAuditPrivilege",
        "SeSystemEnvironmentPrivilege",
        "SeChangeNotifyPrivilege",
        "SeRemoteShutdownPrivilege",
        "SeUndockPrivilege",
        "SeSyncAgentPrivilege",
        "SeEnableDelegationPrivilege",
        "SeManageVolumePrivilege",
        "SeImpersonatePrivilege",
        "SeCreateGlobalPrivilege",
        "SeTrustedCredManAccessPrivilege",
        "SeRelabelPrivilege",
        "SeIncreaseWorkingSetPrivilege",
        "SeTimeZonePrivilege",
    ];
    NAMES
        .iter()
        .position(|other| !other.is_empty() && other.eq_ignore_ascii_case(name))
        .unwrap_or(0) as u32
}

fn lookup_privilege(name: Option<String>, luid: *mut u32) -> Bool {
    match name.map(|name| privilege(&name)) {
        Some(number) if number != 0 => {
            unsafe {
                set(luid, number);
                set(luid.wrapping_add(1), 0);
            }
            TRUE
        }
        _ => fail(1313, FALSE), // ERROR_NO_SUCH_PRIVILEGE
    }
}

unsafe extern "win64" fn LookupPrivilegeValueW(
    _system: *const u16,
    name: *const u16,
    luid: *mut u32,
) -> Bool {
    lookup_privilege(unsafe { wide(name) }, luid)
}

unsafe extern "win64" fn LookupPrivilegeValueA(
    _system: *const u8,
    name: *const u8,
    luid: *mut u32,
) -> Bool {
    lookup_privilege(unsafe { ansi(name) }, luid)
}

unsafe extern "win64" fn AdjustTokenPrivileges(
    _token: usize,
    _disable: Bool,
    _new: usize,
    _length: u32,
    _old: usize,
    needed: *mut u32,
) -> Bool {
    unsafe { set(needed, 0) };
    fail(ERROR_SUCCESS, TRUE)
}
