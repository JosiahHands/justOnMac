//! Tests for kernel32, ntdll and advapi32. They call the Windows functions
//! through the export table, the way the game does, with C: and S: in a
//! temporary folder. The loader isn't running, so nothing here asks for
//! thread IDs or modules.

#![cfg(target_arch = "x86_64")]
#![allow(non_snake_case, clippy::too_many_arguments)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, ptr, thread};

use just_on_mac::windows::kernel32::{self, handles};
use just_on_mac::windows::{Drives, mac_path, windows_path};

/// The temporary folder that holds C: and S:, set up once for all tests.
fn root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("justonmac-kernel32-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("c/windows")).unwrap();
        let root = root.canonicalize().unwrap();
        fs::create_dir_all(root.join("s/Just Cause 3")).unwrap();
        // A registry saved before, which should be read back.
        let saved = "[HKEY_CURRENT_USER\\Software\\Saved]\n\"Name\"=\"Rico \\\"Scorpio\\\"\"\n\"Count\"=dword:00000007\n@=hex:01,02\n";
        fs::write(root.join("c/windows/registry.reg"), saved).unwrap();
        assert!(kernel32::use_drives(Drives { c: root.join("c"), s: root.join("s") }));
        kernel32::set_current_directory(r"S:\Just Cause 3").unwrap();
        root
    })
}

fn export(name: &str) -> usize {
    static EXPORTS: OnceLock<HashMap<&'static str, usize>> = OnceLock::new();
    let exports = EXPORTS.get_or_init(|| {
        root();
        kernel32::exports()
            .iter()
            .map(|export| (export.name, export.address))
            .collect()
    });
    *exports
        .get(name)
        .unwrap_or_else(|| panic!("{name} isn't exported"))
}

/// Makes a Rust function for each Windows one, which calls it through its
/// address in the export table.
macro_rules! functions {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty;)*) => {
        $(
            fn $name($($arg: $t),*) -> $r {
                let address = export(stringify!($name));
                // SAFETY: the export is an extern "win64" function like this.
                let function: unsafe extern "win64" fn($($t),*) -> $r =
                    unsafe { std::mem::transmute(address) };
                unsafe { function($($arg),*) }
            }
        )*
    };
}

type Handle = usize;

functions! {
    CloseHandle(handle: Handle) -> i32;
    DuplicateHandle(from: Handle, handle: Handle, to: Handle, copy: *mut Handle, access: u32, inherit: i32, options: u32) -> i32;
    WaitForSingleObject(handle: Handle, timeout: u32) -> u32;
    WaitForMultipleObjects(count: u32, handles: *const Handle, all: i32, timeout: u32) -> u32;
    CreateEventW(security: usize, manual: i32, set: i32, name: *const u16) -> Handle;
    OpenEventA(access: u32, inherit: i32, name: *const u8) -> Handle;
    SetEvent(event: Handle) -> i32;
    PulseEvent(event: Handle) -> i32;
    ResetEvent(event: Handle) -> i32;
    CreateMutexW(security: usize, owned: i32, name: *const u16) -> Handle;
    ReleaseMutex(mutex: Handle) -> i32;
    CreateSemaphoreA(security: usize, initial: i32, maximum: i32, name: *const u8) -> Handle;
    ReleaseSemaphore(semaphore: Handle, add: i32, previous: *mut i32) -> i32;
    CreateWaitableTimerA(security: usize, manual: i32, name: *const u8) -> Handle;
    SetWaitableTimer(timer: Handle, due: *const i64, period: i32, routine: usize, argument: usize, resume: i32) -> i32;
    CancelWaitableTimer(timer: Handle) -> i32;
    InitializeCriticalSection(section: *mut c_void) -> ();
    EnterCriticalSection(section: *mut c_void) -> ();
    LeaveCriticalSection(section: *mut c_void) -> ();
    TryEnterCriticalSection(section: *mut c_void) -> i32;
    RtlEnterCriticalSection(section: *mut c_void) -> ();
    InitializeConditionVariable(variable: *mut c_void) -> ();
    SleepConditionVariableCS(variable: *mut c_void, section: *mut c_void, timeout: u32) -> i32;
    WakeAllConditionVariable(variable: *mut c_void) -> ();
    AcquireSRWLockExclusive(lock: *mut c_void) -> ();
    ReleaseSRWLockExclusive(lock: *mut c_void) -> ();
    AcquireSRWLockShared(lock: *mut c_void) -> ();
    ReleaseSRWLockShared(lock: *mut c_void) -> ();
    TryAcquireSRWLockExclusive(lock: *mut c_void) -> u8;
    InitOnceExecuteOnce(once: *mut c_void, function: usize, parameter: usize, context: *mut usize) -> i32;
    InitializeSListHead(head: *mut u64) -> ();
    InterlockedPushEntrySList(head: *mut u64, entry: *mut usize) -> usize;
    InterlockedPopEntrySList(head: *mut u64) -> usize;
    QueryDepthSList(head: *const u64) -> u16;
    CreateFileW(name: *const u16, access: u32, share: u32, security: usize, disposition: u32, flags: u32, template: usize) -> Handle;
    CreateFileA(name: *const u8, access: u32, share: u32, security: usize, disposition: u32, flags: u32, template: usize) -> Handle;
    ReadFile(file: Handle, buffer: *mut u8, size: u32, read: *mut u32, overlapped: *mut u8) -> i32;
    WriteFile(file: Handle, buffer: *const u8, size: u32, written: *mut u32, overlapped: *mut u8) -> i32;
    SetFilePointer(file: Handle, low: i32, high: *mut i32, method: u32) -> u32;
    SetFilePointerEx(file: Handle, distance: i64, position: *mut u64, method: u32) -> i32;
    GetFileSizeEx(file: Handle, size: *mut u64) -> i32;
    SetEndOfFile(file: Handle) -> i32;
    GetFileType(file: Handle) -> u32;
    GetFileAttributesW(name: *const u16) -> u32;
    GetFileAttributesExW(name: *const u16, level: u32, data: *mut u8) -> i32;
    DeleteFileW(name: *const u16) -> i32;
    CopyFileW(from: *const u16, to: *const u16, fail_if_exists: i32) -> i32;
    MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    CreateDirectoryW(name: *const u16, security: usize) -> i32;
    RemoveDirectoryW(name: *const u16) -> i32;
    FindFirstFileW(pattern: *const u16, data: *mut u8) -> Handle;
    FindNextFileW(search: Handle, data: *mut u8) -> i32;
    FindFirstFileA(pattern: *const u8, data: *mut u8) -> Handle;
    FindClose(search: Handle) -> i32;
    GetFullPathNameW(name: *const u16, size: u32, buffer: *mut u16, part: *mut *mut u16) -> u32;
    GetCurrentDirectoryW(size: u32, buffer: *mut u16) -> u32;
    GetTempPathW(size: u32, buffer: *mut u16) -> u32;
    GetTempFileNameW(folder: *const u16, prefix: *const u16, unique: u32, buffer: *mut u16) -> u32;
    GetPrivateProfileStringW(section: *const u16, key: *const u16, default: *const u16, buffer: *mut u16, size: u32, file: *const u16) -> u32;
    WritePrivateProfileStringW(section: *const u16, key: *const u16, value: *const u16, file: *const u16) -> i32;
    CreateFileMappingW(file: Handle, security: usize, protect: u32, high: u32, low: u32, name: *const u16) -> Handle;
    OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> Handle;
    MapViewOfFile(mapping: Handle, access: u32, high: u32, low: u32, size: usize) -> usize;
    MapViewOfFileEx(mapping: Handle, access: u32, high: u32, low: u32, size: usize, address: usize) -> usize;
    UnmapViewOfFile(address: usize) -> i32;
    VirtualAlloc(address: usize, size: usize, kind: u32, protect: u32) -> usize;
    VirtualFree(address: usize, size: usize, kind: u32) -> i32;
    VirtualProtect(address: usize, size: usize, protect: u32, old: *mut u32) -> i32;
    VirtualQuery(address: usize, info: *mut u8, length: usize) -> usize;
    GetProcessHeap() -> Handle;
    HeapAlloc(heap: Handle, flags: u32, size: usize) -> *mut u8;
    HeapReAlloc(heap: Handle, flags: u32, pointer: *mut u8, size: usize) -> *mut u8;
    HeapSize(heap: Handle, flags: u32, pointer: *const u8) -> usize;
    HeapFree(heap: Handle, flags: u32, pointer: *mut u8) -> i32;
    GlobalAlloc(flags: u32, size: usize) -> *mut u8;
    GlobalLock(memory: *mut u8) -> *mut u8;
    GlobalFree(memory: *mut u8) -> *mut u8;
    GlobalSize(memory: *const u8) -> usize;
    GlobalReAlloc(memory: *mut u8, size: usize, flags: u32) -> *mut u8;
    GlobalHandle(memory: *mut u8) -> *mut u8;
    GlobalMemoryStatusEx(status: *mut u8) -> i32;
    GetSystemTimeAsFileTime(time: *mut u64) -> ();
    FileTimeToSystemTime(file_time: *const u64, time: *mut u16) -> i32;
    SystemTimeToFileTime(time: *const u16, file_time: *mut u64) -> i32;
    QueryPerformanceCounter(counter: *mut u64) -> i32;
    QueryPerformanceFrequency(frequency: *mut u64) -> i32;
    GetTickCount64() -> u64;
    Sleep(ms: u32) -> ();
    GetSystemInfo(info: *mut u8) -> ();
    GetLogicalProcessorInformation(buffer: *mut u8, length: *mut u32) -> i32;
    GetVersionExW(info: *mut u8) -> i32;
    VerSetConditionMask(mask: u64, kinds: u32, condition: u8) -> u64;
    VerifyVersionInfoW(info: *mut u8, kinds: u32, mask: u64) -> i32;
    GetComputerNameW(buffer: *mut u16, size: *mut u32) -> i32;
    GetUserNameA(buffer: *mut u8, size: *mut u32) -> i32;
    MultiByteToWideChar(page: u32, flags: u32, text: *const u8, length: i32, buffer: *mut u16, size: i32) -> i32;
    WideCharToMultiByte(page: u32, flags: u32, text: *const u16, length: i32, buffer: *mut u8, size: i32, default: *const u8, used: *mut i32) -> i32;
    CompareStringW(locale: u32, flags: u32, first: *const u16, first_length: i32, second: *const u16, second_length: i32) -> i32;
    LCMapStringW(locale: u32, flags: u32, text: *const u16, length: i32, buffer: *mut u16, size: i32) -> i32;
    GetStringTypeW(kind: u32, text: *const u16, length: i32, types: *mut u16) -> i32;
    lstrcmpiA(first: *const u8, second: *const u8) -> i32;
    lstrcmpW(first: *const u16, second: *const u16) -> i32;
    GetLocaleInfoA(locale: u32, kind: u32, buffer: *mut u8, size: i32) -> i32;
    FormatMessageW(flags: u32, source: *const u16, id: u32, language: u32, buffer: *mut u16, size: u32, arguments: *const usize) -> u32;
    MulDiv(number: i32, numerator: i32, denominator: i32) -> i32;
    GetEnvironmentVariableW(name: *const u16, buffer: *mut u16, size: u32) -> u32;
    SetEnvironmentVariableW(name: *const u16, value: *const u16) -> i32;
    ExpandEnvironmentStringsW(text: *const u16, buffer: *mut u16, size: u32) -> u32;
    GetEnvironmentStringsW() -> *mut u16;
    FreeEnvironmentStringsW(block: *mut u16) -> i32;
    FindResourceW(module: usize, name: usize, kind: usize) -> usize;
    LoadResource(module: usize, resource: usize) -> usize;
    SizeofResource(module: usize, resource: usize) -> u32;
    RegOpenKeyExW(key: usize, subkey: *const u16, options: u32, access: u32, result: *mut usize) -> u32;
    RegCreateKeyExW(key: usize, subkey: *const u16, reserved: u32, class: *const u16, options: u32, access: u32, security: usize, result: *mut usize, disposition: *mut u32) -> u32;
    RegCloseKey(key: usize) -> u32;
    RegQueryValueExW(key: usize, name: *const u16, reserved: usize, kind: *mut u32, data: *mut u8, size: *mut u32) -> u32;
    RegQueryValueExA(key: usize, name: *const u8, reserved: usize, kind: *mut u32, data: *mut u8, size: *mut u32) -> u32;
    RegSetValueExW(key: usize, name: *const u16, reserved: u32, kind: u32, data: *const u8, size: u32) -> u32;
    RegSetValueExA(key: usize, name: *const u8, reserved: u32, kind: u32, data: *const u8, size: u32) -> u32;
    RegGetValueW(key: usize, subkey: *const u16, name: *const u16, flags: u32, kind: *mut u32, data: *mut u8, size: *mut u32) -> u32;
    RegDeleteValueW(key: usize, name: *const u16) -> u32;
    RegDeleteKeyW(key: usize, subkey: *const u16) -> u32;
    RegEnumKeyExW(key: usize, index: u32, name: *mut u16, length: *mut u32, reserved: usize, class: *mut u16, class_length: *mut u32, time: *mut u64) -> u32;
    RegEnumValueW(key: usize, index: u32, name: *mut u16, length: *mut u32, reserved: usize, kind: *mut u32, data: *mut u8, size: *mut u32) -> u32;
    RegQueryInfoKeyW(key: usize, class: *mut u16, class_length: *mut u32, reserved: usize, subkeys: *mut u32, longest_subkey: *mut u32, longest_class: *mut u32, values: *mut u32, longest_name: *mut u32, longest_data: *mut u32, security: *mut u32, time: *mut u64) -> u32;
    CryptGenRandom(provider: usize, length: u32, buffer: *mut u8) -> i32;
}

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const CREATE_NEW: u32 = 1;
const CREATE_ALWAYS: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const OPEN_ALWAYS: u32 = 4;
const INVALID: Handle = usize::MAX;
const WAIT_TIMEOUT: u32 = 0x102;
const HKEY_CURRENT_USER: usize = 0xFFFF_FFFF_8000_0001;
const HKEY_LOCAL_MACHINE: usize = 0x8000_0002;

/// A null-terminated UTF-16 string.
fn w(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// A null-terminated 8-bit string.
fn a(text: &str) -> Vec<u8> {
    text.bytes().chain([0]).collect()
}

/// The text before the first null.
fn text(units: &[u16]) -> String {
    String::from_utf16_lossy(
        &units[..units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len())],
    )
}

/// A folder inside S: for one test, which starts empty.
fn folder(name: &str) -> String {
    let path = root().join("s/tests").join(name);
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    format!(r"S:\tests\{name}")
}

#[test]
fn paths_map_to_the_drives() {
    let root = root();
    assert_eq!(
        mac_path(r"C:\users\steamuser"),
        root.join("c/users/steamuser")
    );
    assert_eq!(
        mac_path("s:/Just Cause 3/JustCause3.exe"),
        root.join("s/Just Cause 3/JustCause3.exe")
    );
    assert_eq!(mac_path(r"\\?\S:\a\.\b\..\c"), root.join("s/a/c"));
    assert_eq!(mac_path(r"Z:\Users"), PathBuf::from("/Users"));
    assert_eq!(mac_path("NUL"), PathBuf::from("/dev/null"));
    assert!(!mac_path(r"D:\file").starts_with(root));
    // Relative paths start at the current directory.
    assert_eq!(
        mac_path(r"archives_win64\x.tab"),
        root.join("s/Just Cause 3/archives_win64/x.tab")
    );
    assert_eq!(mac_path(r"..\other"), root.join("s/other"));
    assert_eq!(mac_path(r"\top"), root.join("s/top"));

    assert_eq!(
        windows_path(&root.join("s/Just Cause 3")),
        r"S:\Just Cause 3"
    );
    assert_eq!(windows_path(&root.join("c")), r"C:\");
    assert_eq!(windows_path(Path::new("/usr/lib")), r"Z:\usr\lib");

    assert_eq!(kernel32::full_path(r"c:\a\\b\.\c."), r"C:\a\b\c");
    assert_eq!(kernel32::full_path(r"C:\a\b\"), r"C:\a\b\");
    assert_eq!(kernel32::full_path(r"C:\.."), r"C:\");
    assert_eq!(kernel32::full_path("S:data"), r"S:\Just Cause 3\data");
}

#[test]
fn full_path_names() {
    let mut buffer = [0u16; 260];
    let mut part = ptr::null_mut();
    let length = GetFullPathNameW(
        w(r"dlc\patch.arc").as_ptr(),
        260,
        buffer.as_mut_ptr(),
        &mut part,
    );
    assert_eq!(text(&buffer), r"S:\Just Cause 3\dlc\patch.arc");
    assert_eq!(length as usize, text(&buffer).len());
    assert_eq!(
        part as usize - buffer.as_ptr() as usize,
        2 * r"S:\Just Cause 3\dlc\".len()
    );
    // Too small says how much room it needs, with the null.
    assert_eq!(
        GetFullPathNameW(w("x").as_ptr(), 4, buffer.as_mut_ptr(), ptr::null_mut()),
        18
    );

    assert_eq!(GetCurrentDirectoryW(260, buffer.as_mut_ptr()), 15);
    assert_eq!(text(&buffer), r"S:\Just Cause 3");
    let temp_length = GetTempPathW(260, buffer.as_mut_ptr());
    assert_eq!(text(&buffer), r"C:\users\steamuser\AppData\Local\Temp\");
    assert_eq!(temp_length as usize, text(&buffer).len());
    assert!(mac_path(&text(&buffer)).is_dir());
}

#[test]
fn files_are_made_written_and_read() {
    let folder = folder("files");
    let name = w(&format!(r"{folder}\Save.dat"));
    let file = CreateFileW(
        name.as_ptr(),
        GENERIC_READ | GENERIC_WRITE,
        0,
        0,
        CREATE_NEW,
        0x80,
        0,
    );
    assert_ne!(file, INVALID);
    assert_eq!(GetFileType(file), 1);
    let mut done = 0;
    assert_eq!(
        WriteFile(
            file,
            b"Hello, Medici".as_ptr(),
            13,
            &mut done,
            ptr::null_mut()
        ),
        1
    );
    assert_eq!(done, 13);
    let mut size = 0;
    assert_eq!(GetFileSizeEx(file, &mut size), 1);
    assert_eq!(size, 13);
    assert_eq!(SetFilePointer(file, 7, ptr::null_mut(), 0), 7);
    let mut buffer = [0u8; 16];
    assert_eq!(
        ReadFile(file, buffer.as_mut_ptr(), 16, &mut done, ptr::null_mut()),
        1
    );
    assert_eq!(&buffer[..done as usize], b"Medici");
    // At the end, reads succeed with nothing.
    assert_eq!(
        ReadFile(file, buffer.as_mut_ptr(), 16, &mut done, ptr::null_mut()),
        1
    );
    assert_eq!(done, 0);
    // Reads with an OVERLAPPED say where, and set its event.
    let event = CreateEventW(0, 1, 0, ptr::null());
    let mut overlapped = [0u8; 32];
    overlapped[16] = 2;
    overlapped[24..32].copy_from_slice(&event.to_le_bytes());
    assert_eq!(
        ReadFile(
            file,
            buffer.as_mut_ptr(),
            3,
            &mut done,
            overlapped.as_mut_ptr()
        ),
        1
    );
    assert_eq!(&buffer[..3], b"llo");
    assert_eq!(u64::from_le_bytes(overlapped[8..16].try_into().unwrap()), 3);
    assert_eq!(WaitForSingleObject(event, 0), 0);
    overlapped[16] = 100;
    assert_eq!(
        ReadFile(
            file,
            buffer.as_mut_ptr(),
            3,
            &mut done,
            overlapped.as_mut_ptr()
        ),
        0
    );
    let mut position = 0;
    assert_eq!(SetFilePointerEx(file, -8, &mut position, 2), 1);
    assert_eq!(position, 5);
    assert_eq!(SetEndOfFile(file), 1);
    assert_eq!(CloseHandle(file), 1);
    assert_eq!(
        fs::read(mac_path(&format!(r"{folder}\save.dat"))).unwrap(),
        b"Hello"
    );

    // Making a file that's there fails unless it may be replaced.
    assert_eq!(
        CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, 0, CREATE_NEW, 0, 0),
        INVALID
    );
    let file = CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, 0, CREATE_ALWAYS, 0, 0);
    assert_ne!(file, INVALID);
    CloseHandle(file);
    assert_eq!(
        fs::metadata(mac_path(&format!(r"{folder}\Save.dat")))
            .unwrap()
            .len(),
        0
    );
    let missing = w(&format!(r"{folder}\missing\file"));
    assert_eq!(
        CreateFileW(missing.as_ptr(), GENERIC_READ, 0, 0, OPEN_EXISTING, 0, 0),
        INVALID
    );
    let made = a(&format!(r"{folder}\ansi.txt"));
    let file = CreateFileA(made.as_ptr(), GENERIC_READ, 0, 0, OPEN_ALWAYS, 0, 0);
    assert_ne!(file, INVALID);
    CloseHandle(file);
    assert!(mac_path(&format!(r"{folder}\ansi.txt")).is_file());

    // Folders open only with FILE_FLAG_BACKUP_SEMANTICS.
    let folder_name = w(&folder);
    assert_eq!(
        CreateFileW(
            folder_name.as_ptr(),
            GENERIC_READ,
            0,
            0,
            OPEN_EXISTING,
            0,
            0
        ),
        INVALID
    );
    let opened = CreateFileW(
        folder_name.as_ptr(),
        GENERIC_READ,
        0,
        0,
        OPEN_EXISTING,
        0x0200_0000,
        0,
    );
    assert_ne!(opened, INVALID);
    CloseHandle(opened);
}

#[test]
fn files_are_copied_moved_and_deleted() {
    let folder = folder("moves");
    fs::write(mac_path(&format!(r"{folder}\a.txt")), "a").unwrap();
    let path = |name: &str| w(&format!(r"{folder}\{name}"));
    assert_eq!(
        CopyFileW(path("a.txt").as_ptr(), path("b.txt").as_ptr(), 1),
        1
    );
    assert_eq!(
        CopyFileW(path("a.txt").as_ptr(), path("b.txt").as_ptr(), 1),
        0
    );
    assert_eq!(
        MoveFileExW(path("b.txt").as_ptr(), path("a.txt").as_ptr(), 0),
        0
    );
    assert_eq!(
        MoveFileExW(path("b.txt").as_ptr(), path("a.txt").as_ptr(), 1),
        1
    );
    assert_eq!(GetFileAttributesW(path("b.txt").as_ptr()), u32::MAX);
    assert_eq!(GetFileAttributesW(path("a.txt").as_ptr()) & 0x10, 0);
    let mut data = [0u8; 36];
    assert_eq!(
        GetFileAttributesExW(path("A.TXT").as_ptr(), 0, data.as_mut_ptr()),
        1
    );
    assert_eq!(u32::from_le_bytes(data[32..36].try_into().unwrap()), 1);

    assert_eq!(CreateDirectoryW(path("sub").as_ptr(), 0), 1);
    assert_eq!(CreateDirectoryW(path("sub").as_ptr(), 0), 0);
    assert_eq!(CreateDirectoryW(path(r"no\such").as_ptr(), 0), 0);
    assert_eq!(GetFileAttributesW(path("sub").as_ptr()) & 0x10, 0x10);
    assert_eq!(DeleteFileW(path("sub").as_ptr()), 0);
    assert_eq!(RemoveDirectoryW(path("sub").as_ptr()), 1);
    assert_eq!(DeleteFileW(path("a.txt").as_ptr()), 1);
    assert_eq!(DeleteFileW(path("a.txt").as_ptr()), 0);
}

/// The names `FindFirstFileW` finds.
fn find(pattern: &str) -> Vec<String> {
    let mut data = [0u8; 592];
    let search = FindFirstFileW(w(pattern).as_ptr(), data.as_mut_ptr());
    if search == INVALID {
        return Vec::new();
    }
    let name = |data: &[u8; 592]| {
        let units: Vec<u16> = data[44..564]
            .chunks(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        text(&units)
    };
    let mut names = vec![name(&data)];
    while FindNextFileW(search, data.as_mut_ptr()) == 1 {
        names.push(name(&data));
    }
    assert_eq!(FindClose(search), 1);
    names
}

#[test]
fn files_are_found_with_wildcards() {
    let folder = folder("find");
    for name in ["Beta.txt", "alpha.TXT", "gamma.dat", "noextension"] {
        fs::write(mac_path(&format!(r"{folder}\{name}")), name).unwrap();
    }
    fs::create_dir(mac_path(&format!(r"{folder}\Folder"))).unwrap();
    assert_eq!(find(&format!(r"{folder}\*.txt")), ["alpha.TXT", "Beta.txt"]);
    assert_eq!(
        find(&format!(r"{folder}\*")),
        [
            ".",
            "..",
            "alpha.TXT",
            "Beta.txt",
            "Folder",
            "gamma.dat",
            "noextension"
        ]
    );
    assert_eq!(find(&format!(r"{folder}\*.*")).len(), 7);
    assert_eq!(find(&format!(r"{folder}\g?mma.*")), ["gamma.dat"]);
    assert_eq!(find(&format!(r"{folder}\BETA.TXT")), ["Beta.txt"]);
    assert!(find(&format!(r"{folder}\*.png")).is_empty());
    assert!(find(r"S:\no\such\folder\*").is_empty());

    let mut data = [0u8; 320];
    let search = FindFirstFileA(a(&format!(r"{folder}\gamma*")).as_ptr(), data.as_mut_ptr());
    assert_ne!(search, INVALID);
    assert_eq!(&data[44..54], b"gamma.dat\0");
    assert_eq!(u32::from_le_bytes(data[32..36].try_into().unwrap()), 9);
    FindClose(search);

    assert!(kernel32::wildcard_match("*.arc", "Game0.ARC"));
    assert!(kernel32::wildcard_match("data.*", "data"));
    assert!(!kernel32::wildcard_match("?.tab", "10.tab"));
}

#[test]
fn temporary_files_get_new_names() {
    let folder = folder("temp");
    let mut first = [0u16; 260];
    let mut second = [0u16; 260];
    let one = GetTempFileNameW(
        w(&folder).as_ptr(),
        w("jc3x").as_ptr(),
        0,
        first.as_mut_ptr(),
    );
    let two = GetTempFileNameW(
        w(&folder).as_ptr(),
        w("jc3x").as_ptr(),
        0,
        second.as_mut_ptr(),
    );
    assert_ne!(one, two);
    assert!(text(&first).starts_with(&format!(r"{folder}\jc3")));
    assert!(text(&first).ends_with(".tmp"));
    assert!(mac_path(&text(&first)).is_file());
    assert!(mac_path(&text(&second)).is_file());
    // A number given is used as is, and no file is made.
    assert_eq!(
        GetTempFileNameW(
            w(&folder).as_ptr(),
            w("x").as_ptr(),
            0x1abc,
            first.as_mut_ptr()
        ),
        0x1abc
    );
    assert_eq!(text(&first), format!(r"{folder}\x1abc.tmp"));
}

#[test]
fn ini_files_keep_settings() {
    let folder = folder("ini");
    let file = w(&format!(r"{folder}\crashrpt.ini"));
    let set = |section: &str, key: Option<&str>, value: Option<&str>| {
        let key = key.map(w);
        let value = value.map(w);
        WritePrivateProfileStringW(
            w(section).as_ptr(),
            key.as_ref().map_or(ptr::null(), |key| key.as_ptr()),
            value.as_ref().map_or(ptr::null(), |value| value.as_ptr()),
            file.as_ptr(),
        )
    };
    assert_eq!(set("General", Some("Language"), Some("English")), 1);
    assert_eq!(set("General", Some("Volume"), Some("\"7\"")), 1);
    assert_eq!(set("Other", Some("Removed"), Some("yes")), 1);
    assert_eq!(set("Other", Some("Removed"), None), 1);
    let mut buffer = [0u16; 64];
    let get = |section: Option<&str>, key: Option<&str>, buffer: &mut [u16]| {
        let section = section.map(w);
        let key = key.map(w);
        GetPrivateProfileStringW(
            section
                .as_ref()
                .map_or(ptr::null(), |section| section.as_ptr()),
            key.as_ref().map_or(ptr::null(), |key| key.as_ptr()),
            w("none").as_ptr(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            file.as_ptr(),
        )
    };
    assert_eq!(get(Some("general"), Some("LANGUAGE"), &mut buffer), 7);
    assert_eq!(text(&buffer), "English");
    get(Some("General"), Some("Volume"), &mut buffer);
    assert_eq!(text(&buffer), "7");
    get(Some("Other"), Some("Removed"), &mut buffer);
    assert_eq!(text(&buffer), "none");
    let length = get(None, None, &mut buffer);
    assert_eq!(
        &buffer[..length as usize + 1],
        &w("General\0Other\0")[..length as usize + 1]
    );
    // Values that don't fit are cut short.
    assert_eq!(get(Some("General"), Some("Language"), &mut buffer[..4]), 3);
    assert_eq!(text(&buffer), "Eng");
    let saved = fs::read_to_string(mac_path(&format!(r"{folder}\crashrpt.ini"))).unwrap();
    assert!(saved.contains("[General]\r\nLanguage=English\r\n"));
}

#[test]
fn file_mappings_share_memory() {
    const PAGE_READWRITE: u32 = 4;
    const FILE_MAP_ALL_ACCESS: u32 = 0xF001F;
    let name = w(&format!("Local\\kernel32-test-{}", std::process::id()));
    let mapping = CreateFileMappingW(INVALID, 0, PAGE_READWRITE, 0, 65536, name.as_ptr());
    assert_ne!(mapping, 0);
    let first = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, 0);
    assert_ne!(first, 0);
    let opened = OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, name.as_ptr());
    assert_ne!(opened, 0);
    let second = MapViewOfFile(opened, FILE_MAP_ALL_ACCESS, 0, 0, 4096);
    assert_ne!(second, first);
    unsafe {
        *(first as *mut u32) = 0x1234_5678;
        assert_eq!(*(second as *const u32), 0x1234_5678);
    }
    let mut info = [0u8; 48];
    assert_eq!(VirtualQuery(second + 100, info.as_mut_ptr(), 48), 48);
    assert_eq!(
        u32::from_le_bytes(info[40..44].try_into().unwrap()),
        0x40000
    ); // MEM_MAPPED
    assert_eq!(UnmapViewOfFile(first), 1);
    assert_eq!(UnmapViewOfFile(second), 1);
    assert_eq!(UnmapViewOfFile(second), 0);
    CloseHandle(mapping);
    CloseHandle(opened);

    // A file's mapping shows what's in the file.
    let folder = folder("mapping");
    fs::write(mac_path(&format!(r"{folder}\data.bin")), b"mapped file").unwrap();
    let file = CreateFileW(
        w(&format!(r"{folder}\data.bin")).as_ptr(),
        GENERIC_READ,
        1,
        0,
        OPEN_EXISTING,
        0,
        0,
    );
    let mapping = CreateFileMappingW(file, 0, 2, 0, 0, ptr::null());
    let view = MapViewOfFile(mapping, 4, 0, 0, 0);
    assert_eq!(
        unsafe { std::slice::from_raw_parts(view as *const u8, 11) },
        b"mapped file"
    );
    UnmapViewOfFile(view);
    CloseHandle(mapping);
    CloseHandle(file);
}

#[test]
fn views_only_go_where_nothing_is() {
    const PAGE_READWRITE: u32 = 4;
    const FILE_MAP_ALL_ACCESS: u32 = 0xF001F;
    const MEM_COMMIT_RESERVE: u32 = 0x3000;
    const MEM_RELEASE: u32 = 0x8000;
    let mapping = CreateFileMappingW(INVALID, 0, PAGE_READWRITE, 0, 65536, ptr::null());
    assert_ne!(mapping, 0);
    // Memory that's in use stays as it is.
    let used = VirtualAlloc(0, 65536, MEM_COMMIT_RESERVE, PAGE_READWRITE);
    assert_ne!(used, 0);
    unsafe { *(used as *mut u32) = 0x600d };
    assert_eq!(
        MapViewOfFileEx(mapping, FILE_MAP_ALL_ACCESS, 0, 0, 0, used),
        0
    );
    assert_eq!(unsafe { *(used as *const u32) }, 0x600d);
    // Only 64 KB boundaries.
    assert_eq!(VirtualFree(used, 0, MEM_RELEASE), 1);
    assert_eq!(
        MapViewOfFileEx(mapping, FILE_MAP_ALL_ACCESS, 0, 0, 0, used + 0x1000),
        0
    );
    // A free place works, unless another test's thread took it first.
    let mut place = used;
    let mut view = MapViewOfFileEx(mapping, FILE_MAP_ALL_ACCESS, 0, 0, 0, place);
    for _ in 0..10 {
        if view != 0 {
            break;
        }
        place = VirtualAlloc(0, 65536, MEM_COMMIT_RESERVE, PAGE_READWRITE);
        assert_eq!(VirtualFree(place, 0, MEM_RELEASE), 1);
        view = MapViewOfFileEx(mapping, FILE_MAP_ALL_ACCESS, 0, 0, 0, place);
    }
    assert_eq!(view, place);
    assert_eq!(UnmapViewOfFile(view), 1);
    CloseHandle(mapping);
}

#[test]
fn virtual_memory_is_reserved_and_committed() {
    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_DECOMMIT: u32 = 0x4000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READONLY: u32 = 2;
    const PAGE_READWRITE: u32 = 4;
    let query = |address: usize| {
        let mut info = [0u8; 48];
        assert_eq!(VirtualQuery(address, info.as_mut_ptr(), 48), 48);
        let field =
            |offset: usize| u32::from_le_bytes(info[offset..offset + 4].try_into().unwrap());
        let size = usize::from_le_bytes(info[24..32].try_into().unwrap());
        (
            usize::from_le_bytes(info[8..16].try_into().unwrap()),
            size,
            field(32),
            field(36),
        )
    };
    let base = VirtualAlloc(0, 1 << 20, MEM_RESERVE, PAGE_READWRITE);
    assert_ne!(base, 0);
    assert_eq!(base % 0x10000, 0);
    assert_eq!(query(base), (base, 1 << 20, MEM_RESERVE, 0));
    assert_eq!(
        VirtualAlloc(base + 0x3000, 0x2000, MEM_COMMIT, PAGE_READWRITE),
        base + 0x3000
    );
    assert_eq!(
        query(base + 0x3800),
        (base, 0x2000, MEM_COMMIT, PAGE_READWRITE)
    );
    unsafe { *((base + 0x3000) as *mut u64) = 42 };
    let mut old = 0;
    assert_eq!(
        VirtualProtect(base + 0x3000, 0x1000, PAGE_READONLY, &mut old),
        1
    );
    assert_eq!(old, PAGE_READWRITE);
    assert_eq!(query(base + 0x3000).3, PAGE_READONLY);
    assert_eq!(unsafe { *((base + 0x3000) as *const u64) }, 42);
    // Pages that aren't committed can't be protected.
    assert_eq!(VirtualProtect(base, 0x1000, PAGE_READONLY, &mut old), 0);
    // Decommitted pages come back as zeros.
    assert_eq!(VirtualFree(base + 0x3000, 0x2000, MEM_DECOMMIT), 1);
    assert_eq!(query(base + 0x3000).2, MEM_RESERVE);
    VirtualAlloc(base + 0x3000, 0x1000, MEM_COMMIT, PAGE_READWRITE);
    assert_eq!(unsafe { *((base + 0x3000) as *const u64) }, 0);
    assert_eq!(VirtualFree(base + 0x3000, 0, MEM_RELEASE), 0);
    assert_eq!(VirtualFree(base, 0, MEM_RELEASE), 1);

    let committed = VirtualAlloc(0, 100, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    unsafe { *(committed as *mut u8).add(99) = 1 };
    assert_eq!(query(committed).2, MEM_COMMIT);
    assert_eq!(VirtualFree(committed, 0, MEM_RELEASE), 1);

    // Memory nobody reserved here, such as the stack, is described too.
    let local = 0u64;
    let (allocation, _, state, protect) = query(&local as *const u64 as usize);
    assert!(allocation != 0 && state == MEM_COMMIT && protect == PAGE_READWRITE);
}

#[test]
fn heaps_allocate_memory() {
    let heap = GetProcessHeap();
    let memory = HeapAlloc(heap, 8, 100);
    assert!(!memory.is_null());
    assert_eq!(memory as usize % 16, 0);
    assert_eq!(HeapSize(heap, 0, memory), 100);
    assert!(
        unsafe { std::slice::from_raw_parts(memory, 100) }
            .iter()
            .all(|&byte| byte == 0)
    );
    unsafe { memory.write_bytes(7, 100) };
    let grown = HeapReAlloc(heap, 8, memory, 300);
    assert_eq!(HeapSize(heap, 0, grown), 300);
    let bytes = unsafe { std::slice::from_raw_parts(grown, 300) };
    assert!(
        bytes[..100].iter().all(|&byte| byte == 7) && bytes[100..].iter().all(|&byte| byte == 0)
    );
    assert_eq!(HeapFree(heap, 0, grown), 1);
    assert_eq!(HeapFree(heap, 0, ptr::null_mut()), 1);
    // GMEM_FIXED: the handle is the memory.
    let global = GlobalAlloc(0x40, 10);
    assert_eq!(GlobalLock(global), global);
    assert!(GlobalFree(global).is_null());
    // GHND: moveable, so the handle keeps its value when the memory moves.
    let global = GlobalAlloc(0x42, 10);
    let memory = GlobalLock(global);
    assert_ne!(memory, global);
    assert_eq!(GlobalHandle(memory), global);
    assert_eq!(GlobalSize(global), 10);
    unsafe { memory.write_bytes(7, 10) };
    assert_eq!(GlobalReAlloc(global, 1 << 20, 0x42), global);
    assert_eq!(GlobalSize(global), 1 << 20);
    let bytes = unsafe { std::slice::from_raw_parts(GlobalLock(global), 1 << 20) };
    assert!(bytes[..10].iter().all(|&byte| byte == 7) && bytes[10..].iter().all(|&byte| byte == 0));
    assert!(GlobalFree(global).is_null());
    let mut status = [0u8; 64];
    status[0] = 64;
    assert_eq!(GlobalMemoryStatusEx(status.as_mut_ptr()), 1);
    let total = u64::from_le_bytes(status[8..16].try_into().unwrap());
    let available = u64::from_le_bytes(status[16..24].try_into().unwrap());
    assert!(total >= 1 << 30 && available <= total && available > 0);
    // Files macOS caches count as available, as Windows' standby list does.
    let vm_stat = String::from_utf8(Command::new("vm_stat").output().unwrap().stdout).unwrap();
    let pages = |name: &str| -> u64 {
        let line = vm_stat.lines().find(|line| line.starts_with(name)).unwrap();
        line.rsplit(' ')
            .next()
            .unwrap()
            .trim_end_matches('.')
            .parse()
            .unwrap()
    };
    let page: u64 = vm_stat
        .split("page size of ")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let cached =
        (pages("Pages free") + pages("Pages speculative") + pages("File-backed pages")) * page;
    assert!(
        available + (512 << 20) >= cached,
        "{available} available, {cached} free or cached"
    );
}

#[test]
fn events_wake_waiters() {
    let manual = CreateEventW(0, 1, 0, ptr::null());
    let automatic = CreateEventW(0, 0, 1, ptr::null());
    assert_eq!(WaitForSingleObject(manual, 0), WAIT_TIMEOUT);
    assert_eq!(WaitForSingleObject(automatic, 0), 0);
    assert_eq!(WaitForSingleObject(automatic, 0), WAIT_TIMEOUT);
    let start = Instant::now();
    assert_eq!(WaitForSingleObject(manual, 30), WAIT_TIMEOUT);
    assert!(start.elapsed() >= Duration::from_millis(30));
    // Another thread sets it.
    let setter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        handles::set_event(manual)
    });
    assert_eq!(WaitForSingleObject(manual, 5000), 0);
    assert!(setter.join().unwrap());
    assert_eq!(WaitForSingleObject(manual, 0), 0);
    assert_eq!(ResetEvent(manual), 1);
    assert_eq!(WaitForSingleObject(manual, 0), WAIT_TIMEOUT);

    let both = [manual, automatic];
    SetEvent(automatic);
    assert_eq!(WaitForMultipleObjects(2, both.as_ptr(), 0, 0), 1);
    SetEvent(automatic);
    assert_eq!(WaitForMultipleObjects(2, both.as_ptr(), 1, 0), WAIT_TIMEOUT);
    // Waiting for all didn't take the automatic one.
    SetEvent(manual);
    assert_eq!(WaitForMultipleObjects(2, both.as_ptr(), 1, 0), 0);
    assert_eq!(WaitForSingleObject(automatic, 0), WAIT_TIMEOUT);

    // Copies of a handle are the same event, and closed handles aren't.
    let mut copy = 0;
    assert_eq!(
        DuplicateHandle(usize::MAX, manual, usize::MAX, &mut copy, 0, 0, 2),
        1
    );
    assert_eq!(WaitForSingleObject(copy, 0), 0);
    assert_eq!(CloseHandle(manual), 1);
    assert_eq!(CloseHandle(manual), 0);
    assert_eq!(WaitForSingleObject(manual, 0), u32::MAX);
    CloseHandle(copy);
    CloseHandle(automatic);
}

#[test]
fn pulsing_an_event_wakes_its_waiters_and_leaves_it_reset() {
    for manual in [1, 0] {
        let event = CreateEventW(0, manual, 0, ptr::null());
        // Nobody is waiting, so nothing happens.
        assert_eq!(PulseEvent(event), 1);
        assert_eq!(WaitForSingleObject(event, 0), WAIT_TIMEOUT);
        let waiters: Vec<_> = (0..2)
            .map(|_| thread::spawn(move || WaitForSingleObject(event, 3000)))
            .collect();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(PulseEvent(event), 1);
        assert_eq!(WaitForSingleObject(event, 0), WAIT_TIMEOUT);
        let woken = waiters
            .into_iter()
            .map(|waiter| waiter.join().unwrap())
            .filter(|&result| result == 0)
            .count();
        // All of them for a manual-reset event, one for an auto-reset one.
        assert_eq!(woken, if manual == 1 { 2 } else { 1 });
        CloseHandle(event);
    }
}

#[test]
fn a_pulse_only_ends_waits_for_all_whose_other_objects_are_ready() {
    const WAIT_ABANDONED: u32 = 0x80;
    let event = CreateEventW(0, 1, 0, ptr::null());
    let mutex = CreateMutexW(0, 0, ptr::null());
    // Another thread has the mutex when the event is pulsed.
    let (held, holding) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = thread::spawn(move || {
        assert_eq!(WaitForSingleObject(mutex, 0), 0);
        held.send(()).unwrap();
        released.recv().unwrap();
        ReleaseMutex(mutex)
    });
    holding.recv().unwrap();
    let both = move || {
        let both = [event, mutex];
        WaitForMultipleObjects(2, both.as_ptr(), 1, 1000)
    };
    let waiter = thread::spawn(both);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(PulseEvent(event), 1);
    // The mutex is free after the pulse, which is too late.
    release.send(()).unwrap();
    assert_eq!(holder.join().unwrap(), 1);
    assert_eq!(waiter.join().unwrap(), WAIT_TIMEOUT);
    // With the mutex free, a pulse ends the wait, which takes the mutex.
    let waiter = thread::spawn(both);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(PulseEvent(event), 1);
    assert_eq!(waiter.join().unwrap(), 0);
    assert_eq!(WaitForSingleObject(event, 0), WAIT_TIMEOUT);
    // That thread ended owning it.
    assert_eq!(WaitForSingleObject(mutex, 0), WAIT_ABANDONED);
    ReleaseMutex(mutex);
    CloseHandle(event);
    CloseHandle(mutex);
}

#[test]
fn a_semaphore_goes_to_its_waiters_in_the_order_they_started() {
    let semaphore = CreateSemaphoreA(0, 0, 3, ptr::null());
    let (done, finished) = std::sync::mpsc::channel();
    let waiters: Vec<_> = (0..3)
        .map(|i| {
            let done = done.clone();
            let waiter = thread::spawn(move || {
                assert_eq!(WaitForSingleObject(semaphore, 5000), 0);
                done.send(i).unwrap();
            });
            // Each starts once the one before waits.
            once_waiting(&[(semaphore, i + 1)]);
            waiter
        })
        .collect();
    for i in 0..3 {
        assert_eq!(ReleaseSemaphore(semaphore, 1, ptr::null_mut()), 1);
        assert_eq!(finished.recv_timeout(Duration::from_secs(5)), Ok(i));
    }
    for waiter in waiters {
        waiter.join().unwrap();
    }
    CloseHandle(semaphore);
}

#[test]
fn a_mutex_whose_owner_ended_is_abandoned() {
    const WAIT_ABANDONED: u32 = 0x80;
    let mutex = CreateMutexW(0, 0, ptr::null());
    let owner = thread::spawn(move || WaitForSingleObject(mutex, 0));
    assert_eq!(owner.join().unwrap(), 0);
    // The next thread gets it, and hears it was abandoned, once.
    assert_eq!(WaitForSingleObject(mutex, 1000), WAIT_ABANDONED);
    assert_eq!(ReleaseMutex(mutex), 1);
    assert_eq!(WaitForSingleObject(mutex, 0), 0);
    assert_eq!(ReleaseMutex(mutex), 1);
    // One made owned, too.
    let made = thread::spawn(|| CreateMutexW(0, 1, ptr::null()));
    let mutex = made.join().unwrap();
    assert_eq!(WaitForSingleObject(mutex, 1000), WAIT_ABANDONED);
    // But not one that was released.
    let released = thread::spawn(|| {
        let mutex = CreateMutexW(0, 1, ptr::null());
        ReleaseMutex(mutex);
        mutex
    });
    assert_eq!(WaitForSingleObject(released.join().unwrap(), 1000), 0);
}

#[test]
fn named_events_are_shared() {
    let name = format!("Global\\jc3-test-{}", std::process::id());
    let event = CreateEventW(0, 1, 0, w(&name).as_ptr());
    let again = CreateEventW(0, 1, 0, w(&name.replace("Global\\", "")).as_ptr());
    let opened = OpenEventA(0x1F0003, 0, a(&name).as_ptr());
    assert!(event != 0 && again != 0 && opened != 0);
    SetEvent(opened);
    assert_eq!(WaitForSingleObject(event, 0), 0);
    assert_eq!(WaitForSingleObject(again, 0), 0);
    assert_eq!(
        OpenEventA(0, 0, a("Global\\nothing-is-called-this").as_ptr()),
        0
    );
    // A mutex can't have an event's name.
    assert_eq!(CreateMutexW(0, 0, w(&name).as_ptr()), 0);
    for handle in [event, again, opened] {
        CloseHandle(handle);
    }
}

#[test]
fn mutexes_and_semaphores_count() {
    let mutex = CreateMutexW(0, 1, ptr::null());
    assert_eq!(WaitForSingleObject(mutex, 0), 0);
    let taken = thread::spawn(move || {
        let waited = WaitForSingleObject(mutex, 0);
        (waited, ReleaseMutex(mutex))
    });
    assert_eq!(taken.join().unwrap(), (WAIT_TIMEOUT, 0));
    assert_eq!(ReleaseMutex(mutex), 1);
    assert_eq!(ReleaseMutex(mutex), 1);
    assert_eq!(ReleaseMutex(mutex), 0);
    let free = thread::spawn(move || WaitForSingleObject(mutex, 0));
    assert_eq!(free.join().unwrap(), 0);

    let semaphore = CreateSemaphoreA(0, 1, 2, ptr::null());
    assert_eq!(WaitForSingleObject(semaphore, 0), 0);
    assert_eq!(WaitForSingleObject(semaphore, 0), WAIT_TIMEOUT);
    let mut previous = -1;
    assert_eq!(ReleaseSemaphore(semaphore, 2, &mut previous), 1);
    assert_eq!(previous, 0);
    assert_eq!(ReleaseSemaphore(semaphore, 1, &mut previous), 0);
    assert_eq!(WaitForSingleObject(semaphore, 0), 0);
    assert_eq!(WaitForSingleObject(semaphore, 0), 0);
    assert_eq!(WaitForSingleObject(semaphore, 0), WAIT_TIMEOUT);
    assert_eq!(CreateSemaphoreA(0, 3, 2, ptr::null()), 0);
    CloseHandle(mutex);
    CloseHandle(semaphore);
}

#[test]
fn waitable_timers_go_off() {
    let timer = CreateWaitableTimerA(0, 0, ptr::null());
    assert_eq!(WaitForSingleObject(timer, 0), WAIT_TIMEOUT);
    // 30 ms from now, in 100 ns steps, then every 10 ms.
    let due = -300_000i64;
    let start = Instant::now();
    assert_eq!(SetWaitableTimer(timer, &due, 10, 0, 0, 0), 1);
    assert_eq!(WaitForSingleObject(timer, 5000), 0);
    assert!(start.elapsed() >= Duration::from_millis(29));
    assert_eq!(WaitForSingleObject(timer, 5000), 0);
    assert!(start.elapsed() >= Duration::from_millis(39));
    CloseHandle(timer);
}

/// A timer due by the time a wait gives up ends the wait, even when the
/// waiting thread wakes a little late.
#[test]
fn timers_due_at_the_timeout_end_the_wait() {
    let timer = CreateWaitableTimerA(0, 0, ptr::null());
    for _ in 0..5 {
        // 20 ms from now, and a wait of 20 ms, which ends a moment later.
        let due = -200_000i64;
        assert_eq!(SetWaitableTimer(timer, &due, 0, 0, 0, 0), 1);
        assert_eq!(WaitForSingleObject(timer, 20), 0);
    }
    CloseHandle(timer);
}

/// Holds the tests that hold every signal one at a time, as a hold would
/// make the others' threads wake late too.
fn one_hold_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static HOLDS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    HOLDS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Waits until `count` threads wait for each object.
fn once_waiting(waits: &[(Handle, usize)]) {
    let start = Instant::now();
    for &(handle, count) in waits {
        let object = handles::get(handle).unwrap();
        while object.waitable().unwrap().waiting() < count {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "no wait for {handle:#x}"
            );
            thread::yield_now();
        }
    }
}

/// Once the `waits` started, holds every kernel object's signal for
/// `time`, longer than they wait, so their threads wake late. Then it
/// changes `object` with `work` before they look again.
fn hold_then(
    waits: Vec<(Handle, usize)>,
    time: Duration,
    object: Handle,
    work: impl FnOnce(&mut handles::Signal) + Send + 'static,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        once_waiting(&waits);
        let held = handles::hold();
        thread::sleep(time);
        let object = handles::get(object).unwrap();
        object.waitable().unwrap().change_held(&held, work);
    })
}

fn set_event(signal: &mut handles::Signal) {
    if let handles::Signal::Event { set, .. } = signal {
        *set = true;
    }
}

/// A thread that wakes after its wait for an event or a timer gave up gets
/// the timer that went off in time, not an event set after.
#[test]
fn late_waits_only_take_what_was_signalled_in_time() {
    let _one = one_hold_at_a_time();
    let event = CreateEventW(0, 0, 0, ptr::null());
    let timer = CreateWaitableTimerA(0, 0, ptr::null());
    let both = [event, timer];
    let ms = Duration::from_millis;
    // Due at 30 ms, in the 50 ms wait, which only looks again once the
    // event was set, after it gave up.
    let due = -300_000i64;
    for all in [0, 1] {
        assert_eq!(SetWaitableTimer(timer, &due, 0, 0, 0, 0), 1);
        let hold = hold_then(vec![(event, 1)], ms(100), event, set_event);
        let result = WaitForMultipleObjects(2, both.as_ptr(), all, 50);
        hold.join().unwrap();
        if all == 0 {
            assert_eq!(result, 1, "the timer, not the late event");
        } else {
            assert_eq!(result, WAIT_TIMEOUT, "the event came too late for both");
        }
        assert_eq!(WaitForSingleObject(event, 0), 0, "the event was still set");
    }
    // Set in time, the event counts with the timer.
    assert_eq!(SetEvent(event), 1);
    assert_eq!(SetWaitableTimer(timer, &due, 0, 0, 0, 0), 1);
    let hold = hold_then(vec![(event, 1)], ms(100), event, |_| {});
    assert_eq!(WaitForMultipleObjects(2, both.as_ptr(), 1, 50), 0);
    hold.join().unwrap();
    assert_eq!(
        WaitForSingleObject(event, 0),
        WAIT_TIMEOUT,
        "it took the event"
    );
    for handle in [event, timer] {
        CloseHandle(handle);
    }
}

/// A thread that wakes after its wait gave up still gets a manual-reset
/// event set in time that something left as it was since: a change that
/// didn't change it, or another thread taking it.
#[test]
fn late_waits_get_what_was_left_as_it_was() {
    let _one = one_hold_at_a_time();
    let event = CreateEventW(0, 1, 1, ptr::null());
    let timer = CreateWaitableTimerA(0, 0, ptr::null());
    let both = [event, timer];
    let ms = Duration::from_millis;
    let due = -300_000i64;
    assert_eq!(SetWaitableTimer(timer, &due, 0, 0, 0, 0), 1);
    let hold = hold_then(vec![(event, 1)], ms(100), event, |_| {});
    assert_eq!(
        WaitForMultipleObjects(2, both.as_ptr(), 1, 50),
        0,
        "after a change"
    );
    hold.join().unwrap();
    // Another thread waits for the event and `other`. Setting `other` as
    // the hold ends lets it take both, before this one looks again.
    let other = CreateEventW(0, 1, 0, ptr::null());
    assert_eq!(SetWaitableTimer(timer, &due, 0, 0, 0, 0), 1);
    let taker = thread::spawn(move || {
        let pair = [event, other];
        WaitForMultipleObjects(2, pair.as_ptr(), 1, 1000)
    });
    let hold = hold_then(vec![(event, 2), (other, 1)], ms(100), other, set_event);
    assert_eq!(
        WaitForMultipleObjects(2, both.as_ptr(), 1, 50),
        0,
        "after a take"
    );
    hold.join().unwrap();
    assert_eq!(taker.join().unwrap(), 0);
    for handle in [event, timer, other] {
        CloseHandle(handle);
    }
}

/// A timer that went off after a wait gave up doesn't end it, though
/// another thread saw it go off before the waiting thread looked again.
#[test]
fn late_waits_skip_timers_due_after_them() {
    let _one = one_hold_at_a_time();
    let timer = CreateWaitableTimerA(0, 0, ptr::null());
    let never = CreateEventW(0, 1, 0, ptr::null());
    let watcher = thread::spawn(move || {
        let pair = [timer, never];
        WaitForMultipleObjects(2, pair.as_ptr(), 1, 300)
    });
    let holder = thread::spawn(move || {
        once_waiting(&[(timer, 2), (never, 1)]);
        // Due 60 ms after both waits started, after the 50 ms one gives up.
        assert_eq!(SetWaitableTimer(timer, &-600_000, 0, 0, 0, 0), 1);
        let held = handles::hold();
        thread::sleep(Duration::from_millis(100));
        // As the hold ends, the watcher's wait sees the timer go off, but
        // takes nothing without the event.
        let object = handles::get(never).unwrap();
        object.waitable().unwrap().change_held(&held, |_| {});
    });
    assert_eq!(WaitForSingleObject(timer, 50), WAIT_TIMEOUT);
    holder.join().unwrap();
    assert_eq!(watcher.join().unwrap(), WAIT_TIMEOUT);
    assert_eq!(WaitForSingleObject(timer, 0), 0, "it's still set");
    for handle in [timer, never] {
        CloseHandle(handle);
    }
}

/// Cancelling a timer that went off leaves it set, as it has been since it
/// went off, so a wait that wakes late still gets it.
#[test]
fn cancelled_timers_stay_set() {
    let _one = one_hold_at_a_time();
    let timer = CreateWaitableTimerA(0, 0, ptr::null());
    let holder = thread::spawn(move || {
        once_waiting(&[(timer, 1)]);
        let object = handles::get(timer).unwrap();
        let waitable = object.waitable().unwrap();
        // Set under the hold, as SetWaitableTimer sets it, so the wait can't
        // take it in time: due at 20 ms, in the wait, and again each second.
        let held = handles::hold();
        let at = Instant::now() + Duration::from_millis(20);
        let every = Duration::from_secs(1);
        waitable.change_held(&held, |signal| handles::set_timer(signal, at, every));
        thread::sleep(Duration::from_millis(100));
        // Cancelled before the wait looks again, as CancelWaitableTimer does.
        waitable.change_held(&held, handles::cancel_timer);
    });
    assert_eq!(WaitForSingleObject(timer, 50), 0, "the late wait got it");
    holder.join().unwrap();
    // Cancelled after it was due, before anything saw it go off.
    assert_eq!(SetWaitableTimer(timer, &-100_000, 0, 0, 0, 0), 1);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(CancelWaitableTimer(timer), 1);
    assert_eq!(WaitForSingleObject(timer, 0), 0, "it went off");
    assert_eq!(WaitForSingleObject(timer, 0), WAIT_TIMEOUT, "and was taken");
    CloseHandle(timer);
}

/// Available memory counts free pages, which include the speculative ones,
/// once.
#[test]
fn speculative_pages_count_once() {
    let mut stats = [0i32; 38];
    // 1,000 free pages, 400 of them speculative, and the rest of 16 GB used.
    stats[0] = 1000;
    stats[23] = 400;
    stats[3] = 1 << 20;
    let available = kernel32::testing::available_memory(16 << 30, 16384, &stats);
    assert_eq!(available, 1000 * 16384);
}

/// Room for a CRITICAL_SECTION, CONDITION_VARIABLE or SRWLOCK.
#[repr(C, align(16))]
struct Lock([u8; 48]);

struct Shared<T>(T);
unsafe impl<T> Sync for Shared<T> {}
unsafe impl<T> Send for Shared<T> {}

#[test]
fn critical_sections_keep_threads_apart() {
    let shared = Arc::new(Shared((Lock([0; 48]), std::cell::UnsafeCell::new(0u64))));
    let section = || &shared.0.0 as *const Lock as *mut c_void;
    InitializeCriticalSection(section());
    // A thread can enter it more than once.
    EnterCriticalSection(section());
    assert_eq!(TryEnterCriticalSection(section()), 1);
    let other = {
        let shared = shared.clone();
        thread::spawn(move || TryEnterCriticalSection(&shared.0.0 as *const Lock as *mut c_void))
    };
    assert_eq!(other.join().unwrap(), 0);
    LeaveCriticalSection(section());
    LeaveCriticalSection(section());

    let threads: Vec<_> = (0..8)
        .map(|_| {
            let shared = shared.clone();
            thread::spawn(move || {
                let section = &shared.0.0 as *const Lock as *mut c_void;
                for _ in 0..2000 {
                    RtlEnterCriticalSection(section);
                    unsafe { *shared.0.1.get() += 1 };
                    LeaveCriticalSection(section);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(unsafe { *shared.0.1.get() }, 16_000);
}

#[test]
fn condition_variables_wake_sleepers() {
    let shared = Arc::new(Shared((
        Lock([0; 48]),
        Lock([0; 48]),
        std::cell::UnsafeCell::new(false),
    )));
    let pointers = |shared: &Shared<(Lock, Lock, std::cell::UnsafeCell<bool>)>| {
        (
            &shared.0.0 as *const Lock as *mut c_void,
            &shared.0.1 as *const Lock as *mut c_void,
        )
    };
    let (section, variable) = pointers(&shared);
    InitializeCriticalSection(section);
    InitializeConditionVariable(variable);
    EnterCriticalSection(section);
    assert_eq!(SleepConditionVariableCS(variable, section, 20), 0);
    let waker = {
        let shared = shared.clone();
        thread::spawn(move || {
            let (section, variable) = pointers(&shared);
            thread::sleep(Duration::from_millis(20));
            EnterCriticalSection(section);
            unsafe { *shared.0.2.get() = true };
            LeaveCriticalSection(section);
            WakeAllConditionVariable(variable);
        })
    };
    while !unsafe { *shared.0.2.get() } {
        assert_eq!(SleepConditionVariableCS(variable, section, 5000), 1);
    }
    LeaveCriticalSection(section);
    waker.join().unwrap();
}

#[test]
fn srw_locks_share_or_not() {
    let shared = Arc::new(Shared((Lock([0; 48]), std::cell::UnsafeCell::new(0u64))));
    let lock = |shared: &Shared<(Lock, std::cell::UnsafeCell<u64>)>| {
        &shared.0.0 as *const Lock as *mut c_void
    };
    AcquireSRWLockShared(lock(&shared));
    AcquireSRWLockShared(lock(&shared));
    assert_eq!(TryAcquireSRWLockExclusive(lock(&shared)), 0);
    ReleaseSRWLockShared(lock(&shared));
    ReleaseSRWLockShared(lock(&shared));
    assert_eq!(TryAcquireSRWLockExclusive(lock(&shared)), 1);
    ReleaseSRWLockExclusive(lock(&shared));
    let threads: Vec<_> = (0..6)
        .map(|_| {
            let shared = shared.clone();
            thread::spawn(move || {
                for _ in 0..2000 {
                    AcquireSRWLockExclusive(lock(&shared));
                    unsafe { *shared.0.1.get() += 1 };
                    ReleaseSRWLockExclusive(lock(&shared));
                    AcquireSRWLockShared(lock(&shared));
                    ReleaseSRWLockShared(lock(&shared));
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(unsafe { *shared.0.1.get() }, 12_000);
}

static ONCE_CALLS: AtomicU32 = AtomicU32::new(0);

unsafe extern "win64" fn run_once(
    _once: *mut c_void,
    parameter: usize,
    context: *mut usize,
) -> i32 {
    ONCE_CALLS.fetch_add(1, Ordering::SeqCst);
    // Windows keeps the low two bits of the context for itself.
    unsafe { *context = parameter * 8 };
    1
}

#[test]
fn once_runs_once_and_lists_stack() {
    let mut once = 0usize;
    let mut context = 0usize;
    let once_pointer = &mut once as *mut usize as *mut c_void;
    assert_eq!(
        InitOnceExecuteOnce(
            once_pointer,
            run_once as *const () as usize,
            21,
            &mut context
        ),
        1
    );
    assert_eq!(context, 168);
    // Later calls get the context the first one made.
    context = 0;
    assert_eq!(
        InitOnceExecuteOnce(
            once_pointer,
            run_once as *const () as usize,
            50,
            &mut context
        ),
        1
    );
    assert_eq!((ONCE_CALLS.load(Ordering::SeqCst), context), (1, 168));

    #[repr(C, align(16))]
    struct Entry([usize; 2]);
    #[repr(C, align(16))]
    struct Head([u64; 2]);
    let mut head = Head([0; 2]);
    let mut entries = [Entry([0, 1]), Entry([0, 2]), Entry([0, 3])];
    InitializeSListHead(head.0.as_mut_ptr());
    assert_eq!(InterlockedPopEntrySList(head.0.as_mut_ptr()), 0);
    for entry in &mut entries {
        InterlockedPushEntrySList(head.0.as_mut_ptr(), entry.0.as_mut_ptr());
    }
    assert_eq!(QueryDepthSList(head.0.as_ptr()), 3);
    let popped = InterlockedPopEntrySList(head.0.as_mut_ptr());
    assert_eq!(unsafe { *(popped as *const usize).add(1) }, 3);
    assert_eq!(QueryDepthSList(head.0.as_ptr()), 2);
}

#[test]
fn time_is_right() {
    let mut now = 0;
    GetSystemTimeAsFileTime(&mut now);
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(((now / 10_000_000) as i64 - 11_644_473_600 - unix as i64).abs() <= 1);
    // 1 December 2015, when Just Cause 3 came out, was a Tuesday.
    let fields: [u16; 8] = [2015, 12, 0, 1, 13, 45, 30, 250];
    let mut file_time = 0;
    assert_eq!(SystemTimeToFileTime(fields.as_ptr(), &mut file_time), 1);
    assert_eq!(file_time, 130_934_511_302_500_000);
    let mut back = [0u16; 8];
    assert_eq!(FileTimeToSystemTime(&file_time, back.as_mut_ptr()), 1);
    assert_eq!(back, [2015, 12, 2, 1, 13, 45, 30, 250]);
    let bad: [u16; 8] = [2015, 2, 0, 30, 0, 0, 0, 0];
    assert_eq!(SystemTimeToFileTime(bad.as_ptr(), &mut file_time), 0);

    let mut frequency = 0;
    let (mut first, mut second) = (0, 0);
    assert_eq!(QueryPerformanceFrequency(&mut frequency), 1);
    QueryPerformanceCounter(&mut first);
    let ticks = GetTickCount64();
    Sleep(20);
    QueryPerformanceCounter(&mut second);
    assert!(second - first >= frequency / 50);
    assert!(GetTickCount64() >= ticks + 19);
}

#[test]
fn the_system_looks_like_windows_10() {
    let mut info = [0u8; 48];
    GetSystemInfo(info.as_mut_ptr());
    assert_eq!(u16::from_le_bytes([info[0], info[1]]), 9);
    assert_eq!(u32::from_le_bytes(info[4..8].try_into().unwrap()), 4096);
    assert_eq!(u32::from_le_bytes(info[40..44].try_into().unwrap()), 65536);
    let processors = u32::from_le_bytes(info[32..36].try_into().unwrap());
    assert!(processors >= 1);

    let mut length = 0;
    assert_eq!(
        GetLogicalProcessorInformation(ptr::null_mut(), &mut length),
        0
    );
    let mut buffer = vec![0u8; length as usize];
    assert_eq!(
        GetLogicalProcessorInformation(buffer.as_mut_ptr(), &mut length),
        1
    );
    let cores = buffer.chunks(32).filter(|entry| entry[8] == 0).count();
    assert_eq!(cores as u32, processors);

    let mut version = [0u8; 284];
    version[..4].copy_from_slice(&284u32.to_le_bytes());
    assert_eq!(GetVersionExW(version.as_mut_ptr()), 1);
    assert_eq!(&version[4..8], &10u32.to_le_bytes());
    // Windows 7 or newer, which Just Cause 3 checks for.
    let mut wanted = [0u8; 284];
    wanted[..4].copy_from_slice(&284u32.to_le_bytes());
    wanted[4] = 6;
    wanted[8] = 1;
    wanted[276] = 1;
    let mut mask = VerSetConditionMask(0, 2, 3);
    mask = VerSetConditionMask(mask, 1, 3);
    mask = VerSetConditionMask(mask, 0x20, 3);
    assert_eq!(VerifyVersionInfoW(wanted.as_mut_ptr(), 0x23, mask), 1);
    wanted[4] = 11;
    assert_eq!(VerifyVersionInfoW(wanted.as_mut_ptr(), 0x23, mask), 0);

    let mut name = [0u16; 32];
    let mut size = 32;
    assert_eq!(GetComputerNameW(name.as_mut_ptr(), &mut size), 1);
    assert_eq!((text(&name).as_str(), size), ("JUSTONMAC", 9));
    let mut user = [0u8; 4];
    let mut size = 4;
    assert_eq!(GetUserNameA(user.as_mut_ptr(), &mut size), 0);
    assert_eq!(size, 10);
}

#[test]
fn text_converts_between_code_pages() {
    let euro = [0x80u8, b'1', 0];
    let mut wide = [0u16; 8];
    assert_eq!(
        MultiByteToWideChar(1252, 0, euro.as_ptr(), -1, ptr::null_mut(), 0),
        3
    );
    assert_eq!(
        MultiByteToWideChar(0, 0, euro.as_ptr(), -1, wide.as_mut_ptr(), 8),
        3
    );
    assert_eq!(&wide[..3], &[0x20AC, b'1' as u16, 0]);
    let utf8 = "Médici ✓".as_bytes();
    let length = MultiByteToWideChar(
        65001,
        0,
        utf8.as_ptr(),
        utf8.len() as i32,
        wide.as_mut_ptr(),
        8,
    );
    assert_eq!(
        String::from_utf16(&wide[..length as usize]).unwrap(),
        "Médici ✓"
    );
    assert_eq!(
        MultiByteToWideChar(
            65001,
            0,
            utf8.as_ptr(),
            utf8.len() as i32,
            wide.as_mut_ptr(),
            3
        ),
        0
    );

    let mut bytes = [0u8; 16];
    let mut used = 0;
    let source = w("é✓");
    let length = WideCharToMultiByte(
        1252,
        0,
        source.as_ptr(),
        -1,
        bytes.as_mut_ptr(),
        16,
        ptr::null(),
        &mut used,
    );
    assert_eq!((&bytes[..length as usize], used), (&[0xe9, b'?', 0][..], 1));
    let length = WideCharToMultiByte(
        65001,
        0,
        source.as_ptr(),
        2,
        bytes.as_mut_ptr(),
        16,
        ptr::null(),
        ptr::null_mut(),
    );
    assert_eq!(&bytes[..length as usize], "é✓".as_bytes());

    let compare = |flags: u32, first: &str, second: &str| {
        CompareStringW(0x409, flags, w(first).as_ptr(), -1, w(second).as_ptr(), -1)
    };
    assert_eq!(compare(0, "apple", "Banana"), 1);
    assert_eq!(compare(0, "a", "A"), 1);
    assert_eq!(compare(1, "RICO", "rico"), 2);
    assert_eq!(compare(0, "b", "a"), 3);
    assert_eq!(lstrcmpiA(a("Medici").as_ptr(), a("MEDICI").as_ptr()), 0);
    assert!(lstrcmpW(w("abc").as_ptr(), w("abd").as_ptr()) < 0);

    let mut upper = [0u16; 8];
    assert_eq!(
        LCMapStringW(
            0x409,
            0x200,
            w("grapple").as_ptr(),
            -1,
            upper.as_mut_ptr(),
            8
        ),
        8
    );
    assert_eq!(text(&upper), "GRAPPLE");
    let mut types = [0u16; 3];
    assert_eq!(
        GetStringTypeW(1, w("a5 ").as_ptr(), 3, types.as_mut_ptr()),
        1
    );
    assert_eq!(types[0] & 0x102, 0x102);
    assert_eq!(types[1] & 0x84, 0x84);
    assert_eq!(types[2] & 0x48, 0x48);

    let mut locale = [0u8; 8];
    assert_eq!(GetLocaleInfoA(0x409, 0x1004, locale.as_mut_ptr(), 8), 5);
    assert_eq!(&locale[..5], b"1252\0");
    assert_eq!(MulDiv(10, 3, 4), 8);
    assert_eq!(MulDiv(1, 1, 0), -1);
}

#[test]
fn messages_are_formatted() {
    let mut buffer = [0u16; 128];
    let length = FormatMessageW(
        0x1000,
        ptr::null(),
        2,
        0,
        buffer.as_mut_ptr(),
        128,
        ptr::null(),
    );
    assert_eq!(
        text(&buffer),
        "The system cannot find the file specified.\r\n"
    );
    assert_eq!(length as usize, text(&buffer).len());
    let name = w("Rico");
    let arguments = [name.as_ptr() as usize, 3];
    let template = w("%1 has %2!d! lives%%%n");
    FormatMessageW(
        0x2400,
        template.as_ptr(),
        0,
        0,
        buffer.as_mut_ptr(),
        128,
        arguments.as_ptr(),
    );
    assert_eq!(text(&buffer), "Rico has 3 lives%\r\n");
    // With FORMAT_MESSAGE_ALLOCATE_BUFFER, the message is in new memory.
    let mut allocated: *mut u16 = ptr::null_mut();
    let length = FormatMessageW(
        0x1100,
        ptr::null(),
        5,
        0,
        (&raw mut allocated).cast(),
        0,
        ptr::null(),
    );
    let message = unsafe { std::slice::from_raw_parts(allocated, length as usize) };
    assert_eq!(String::from_utf16_lossy(message), "Access is denied.\r\n");
}

#[test]
fn the_environment_looks_like_windows() {
    let mut buffer = [0u16; 128];
    let length = GetEnvironmentVariableW(w("userprofile").as_ptr(), buffer.as_mut_ptr(), 128);
    assert_eq!(text(&buffer), kernel32::USER_FOLDER);
    assert_eq!(length as usize, kernel32::USER_FOLDER.len());
    assert_eq!(
        GetEnvironmentVariableW(w("USERPROFILE").as_ptr(), buffer.as_mut_ptr(), 2),
        19
    );
    assert!(std::env::var("HOME").is_ok());
    assert_eq!(
        GetEnvironmentVariableW(w("HOME").as_ptr(), buffer.as_mut_ptr(), 128),
        0
    );

    assert_eq!(
        SetEnvironmentVariableW(w("JC3_TEST").as_ptr(), w("yes").as_ptr()),
        1
    );
    assert_eq!(kernel32::get_env("jc3_test").as_deref(), Some("yes"));
    let length = ExpandEnvironmentStringsW(
        w(r"%SystemRoot%\%JC3_TEST%\%unknown%").as_ptr(),
        buffer.as_mut_ptr(),
        128,
    );
    assert_eq!(text(&buffer), r"C:\windows\yes\%unknown%");
    assert_eq!(length as usize, text(&buffer).len() + 1);

    let block = GetEnvironmentStringsW();
    let mut variables = Vec::new();
    let mut at = block;
    unsafe {
        while *at != 0 {
            let length = (0..).take_while(|&i| *at.add(i) != 0).count();
            variables.push(String::from_utf16_lossy(std::slice::from_raw_parts(
                at, length,
            )));
            at = at.add(length + 1);
        }
    }
    assert!(variables.contains(&"JC3_TEST=yes".to_string()));
    assert!(variables.contains(&r"windir=C:\windows".to_string()));
    assert_eq!(FreeEnvironmentStringsW(block), 1);
    assert_eq!(
        SetEnvironmentVariableW(w("JC3_TEST").as_ptr(), ptr::null()),
        1
    );
    assert_eq!(kernel32::get_env("JC3_TEST"), None);
}

/// A tiny PE image with one resource: type 10, named "DATA", in English.
fn image_with_resource() -> Vec<u8> {
    let mut image = vec![0u8; 0x400];
    let put16 = |image: &mut Vec<u8>, at: usize, value: u16| {
        image[at..at + 2].copy_from_slice(&value.to_le_bytes())
    };
    let put32 = |image: &mut Vec<u8>, at: usize, value: u32| {
        image[at..at + 4].copy_from_slice(&value.to_le_bytes())
    };
    image[..2].copy_from_slice(b"MZ");
    put32(&mut image, 0x3c, 0x40);
    image[0x40..0x44].copy_from_slice(b"PE\0\0");
    put16(&mut image, 0x40 + 24, 0x20b);
    put32(&mut image, 0x40 + 24 + 56, 0x400);
    put32(&mut image, 0x40 + 24 + 112 + 16, 0x200);
    let root = 0x200;
    // The types, with one numbered entry.
    put16(&mut image, root + 14, 1);
    put32(&mut image, root + 16, 10);
    put32(&mut image, root + 20, 0x8000_0018);
    // The names, with one named entry.
    put16(&mut image, root + 0x18 + 12, 1);
    put32(&mut image, root + 0x18 + 16, 0x8000_0060);
    put32(&mut image, root + 0x18 + 20, 0x8000_0030);
    // The languages.
    put16(&mut image, root + 0x30 + 14, 1);
    put32(&mut image, root + 0x30 + 16, 0x409);
    put32(&mut image, root + 0x30 + 20, 0x48);
    put32(&mut image, root + 0x48, 0x300);
    put32(&mut image, root + 0x48 + 4, 5);
    put16(&mut image, root + 0x60, 4);
    for (i, unit) in "DATA".encode_utf16().enumerate() {
        put16(&mut image, root + 0x62 + i * 2, unit);
    }
    image[0x300..0x305].copy_from_slice(b"hello");
    image
}

#[test]
fn resources_are_found_in_modules() {
    let image = image_with_resource();
    let module = image.as_ptr() as usize;
    let name = w("data");
    let found = FindResourceW(module, name.as_ptr() as usize, 10);
    assert_ne!(found, 0);
    assert_eq!(SizeofResource(module, found), 5);
    let data = LoadResource(module, found);
    assert_eq!(
        unsafe { std::slice::from_raw_parts(data as *const u8, 5) },
        b"hello"
    );
    assert_eq!(
        FindResourceW(module, name.as_ptr() as usize, w("#10").as_ptr() as usize),
        found
    );
    assert_eq!(FindResourceW(module, name.as_ptr() as usize, 11), 0);
    assert_eq!(FindResourceW(module, w("other").as_ptr() as usize, 10), 0);
}

/// Reads a registry value with `RegQueryValueExW`.
fn query(key: usize, name: &str) -> Option<(u32, Vec<u8>)> {
    let name = w(name);
    let (mut kind, mut size) = (0, 0);
    if RegQueryValueExW(key, name.as_ptr(), 0, &mut kind, ptr::null_mut(), &mut size) != 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    assert_eq!(
        RegQueryValueExW(
            key,
            name.as_ptr(),
            0,
            &mut kind,
            data.as_mut_ptr(),
            &mut size
        ),
        0
    );
    Some((kind, data))
}

fn utf16_bytes(text: &str) -> Vec<u8> {
    w(text).iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

#[test]
fn the_registry_is_read_and_saved() {
    let mut key = 0;
    // What was saved before.
    assert_eq!(
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w(r"software\SAVED").as_ptr(),
            0,
            0x20019,
            &mut key
        ),
        0
    );
    assert_eq!(
        query(key, "name"),
        Some((1, utf16_bytes("Rico \"Scorpio\"")))
    );
    assert_eq!(query(key, "Count"), Some((4, 7u32.to_le_bytes().to_vec())));
    assert_eq!(query(key, ""), Some((3, vec![1, 2])));
    let mut ansi = [0u8; 4];
    let mut size = 4;
    assert_eq!(
        RegQueryValueExA(
            key,
            a("Name").as_ptr(),
            0,
            ptr::null_mut(),
            ansi.as_mut_ptr(),
            &mut size
        ),
        234
    );
    assert_eq!(size, 15);
    RegCloseKey(key);

    // What Windows always has.
    let mut version = 0;
    let path = w(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    assert_eq!(
        RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, 0x20019, &mut version),
        0
    );
    assert_eq!(
        query(version, "CurrentMajorVersionNumber").unwrap().1,
        10u32.to_le_bytes()
    );
    let mut product = [0u8; 64];
    let mut size = 64;
    let flags = 2; // RRF_RT_REG_SZ
    assert_eq!(
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            w("ProductName").as_ptr(),
            flags,
            ptr::null_mut(),
            product.as_mut_ptr(),
            &mut size
        ),
        0
    );
    assert_eq!(&product[..size as usize], utf16_bytes("Windows 10 Pro"));
    assert_eq!(
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            w("CurrentMajorVersionNumber").as_ptr(),
            flags,
            ptr::null_mut(),
            product.as_mut_ptr(),
            &mut size
        ),
        1630
    );
    RegCloseKey(version);

    // New keys and values.
    let mut disposition = 0;
    let path = w(r"Software\Square Enix\Just Cause 3");
    assert_eq!(
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            ptr::null(),
            0,
            0xF003F,
            0,
            &mut key,
            &mut disposition
        ),
        0
    );
    assert_eq!(disposition, 1);
    assert_eq!(
        RegSetValueExW(
            key,
            w("Answer").as_ptr(),
            0,
            4,
            42u32.to_le_bytes().as_ptr(),
            4
        ),
        0
    );
    assert_eq!(
        RegSetValueExA(
            key,
            a("Island").as_ptr(),
            0,
            1,
            c"M\xe9dici".as_ptr().cast(),
            7
        ),
        0
    );
    let mut sub = 0;
    assert_eq!(
        RegCreateKeyExW(
            key,
            w("Settings").as_ptr(),
            0,
            ptr::null(),
            0,
            0xF003F,
            0,
            &mut sub,
            &mut disposition
        ),
        0
    );
    RegCloseKey(sub);
    assert_eq!(
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            ptr::null(),
            0,
            0xF003F,
            0,
            &mut sub,
            &mut disposition
        ),
        0
    );
    assert_eq!(disposition, 2);
    RegCloseKey(sub);
    assert_eq!(query(key, "island").unwrap().0, 1);

    let mut name = [0u16; 32];
    let mut length = 32;
    assert_eq!(
        RegEnumKeyExW(
            key,
            0,
            name.as_mut_ptr(),
            &mut length,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut()
        ),
        0
    );
    assert_eq!((text(&name).as_str(), length), ("Settings", 8));
    length = 32;
    assert_eq!(
        RegEnumKeyExW(
            key,
            1,
            name.as_mut_ptr(),
            &mut length,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut()
        ),
        259
    );
    let (mut kind, mut data, mut data_size) = (0, [0u8; 8], 8);
    length = 32;
    assert_eq!(
        RegEnumValueW(
            key,
            0,
            name.as_mut_ptr(),
            &mut length,
            0,
            &mut kind,
            data.as_mut_ptr(),
            &mut data_size
        ),
        0
    );
    assert_eq!((text(&name).as_str(), kind, data_size), ("Answer", 4, 4));
    let (mut subkeys, mut values, mut longest_name, mut longest_data) = (0, 0, 0, 0);
    let null = ptr::null_mut::<u32>;
    let info = RegQueryInfoKeyW(
        key,
        ptr::null_mut(),
        null(),
        0,
        &mut subkeys,
        null(),
        null(),
        &mut values,
        &mut longest_name,
        &mut longest_data,
        null(),
        ptr::null_mut(),
    );
    assert_eq!(info, 0);
    assert_eq!((subkeys, values, longest_name, longest_data), (1, 2, 6, 14));

    // Changes are saved to the file straight away.
    let saved = fs::read_to_string(kernel32::registry_file()).unwrap();
    assert!(saved.contains("[HKEY_CURRENT_USER\\Software\\Square Enix\\Just Cause 3]\n\"Answer\"=dword:0000002a\n\"Island\"=\"Médici\"\n"));
    assert!(saved.contains("\"Name\"=\"Rico \\\"Scorpio\\\"\""));

    assert_eq!(RegDeleteValueW(key, w("Answer").as_ptr()), 0);
    assert_eq!(RegDeleteValueW(key, w("Answer").as_ptr()), 2);
    assert_eq!(RegDeleteKeyW(HKEY_CURRENT_USER, path.as_ptr()), 5);
    assert_eq!(RegDeleteKeyW(key, w("Settings").as_ptr()), 0);
    assert_eq!(RegDeleteKeyW(HKEY_CURRENT_USER, path.as_ptr()), 0);
    assert_eq!(query(key, "Island"), None);
    RegCloseKey(key);
    assert_eq!(
        RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, 0x20019, &mut key),
        2
    );
}

#[test]
fn random_numbers_are_random() {
    let (mut first, mut second) = ([0u8; 32], [0u8; 32]);
    assert_eq!(CryptGenRandom(1, 32, first.as_mut_ptr()), 1);
    assert_eq!(CryptGenRandom(1, 32, second.as_mut_ptr()), 1);
    assert_ne!(first, second);
}

#[test]
fn other_dlls_can_use_events() {
    let event = handles::new_event(false, false);
    let waiter = thread::spawn(move || handles::wait(&[event], false, 5000));
    thread::sleep(Duration::from_millis(10));
    assert!(handles::set_event(event));
    assert_eq!(waiter.join().unwrap(), 0);
    assert_eq!(handles::wait(&[event], false, 0), WAIT_TIMEOUT);
    assert!(handles::close(event));
    assert_eq!(handles::wait(&[event], false, 0), u32::MAX);
}
