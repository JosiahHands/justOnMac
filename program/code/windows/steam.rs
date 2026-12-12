//! steamclient64.dll: passes the game's Steam calls to Mac Steam. See mod.rs
//! for the shared contract.
//!
//! # How it works
//!
//! The game talks to Steam through its own steam_api64.dll, a real Windows
//! DLL from Valve. On Windows, that DLL loads Steam's steamclient64.dll, which
//! talks to the running Steam app. Here, we provide steamclient64.dll, and
//! every call goes on to Mac Steam's own steamclient.dylib, which we load into
//! the same process. Rosetta runs its Intel half. So Mac Steam still checks
//! that this user owns the game, and achievements and stats work. Proton's
//! lsteamclient does the same thing on Linux.
//!
//! Windows and macOS build the same C++ classes differently, so each call is
//! converted:
//!
//! - **Calling convention.** Steam's interfaces are C++ objects whose first
//!   field points to a table of methods. Each interface the game gets is a
//!   [`Bridge`] whose table holds `extern "win64"` functions, and each one
//!   calls the same method on the Mac object with macOS's convention.
//! - **Method order.** Microsoft's compiler groups overloaded methods, such as
//!   `ISteamUserStats::GetStat`, at the first one's place and in reverse
//!   order. A virtual destructor takes one place on Windows and two on macOS.
//! - **Returned structs.** On Windows, a method that returns a `CSteamID`
//!   writes it through a hidden pointer. On macOS it comes back in a register.
//! - **Small numbers.** Windows code can leave junk in the unused part of a
//!   register that holds a `bool`, `uint8` or `uint16`. macOS code expects
//!   zeros there, so we clear them.
//! - **Struct packing.** Steam packs its callback structs to 8 bytes on
//!   Windows and 4 on macOS, so a `uint64` after a `uint32` moves. [`Field`]
//!   lists describe the structs that differ, and the data is copied field by
//!   field.
//! - **Paths.** Steam returns and takes Mac paths, which become Windows paths.
//! - **Calls back into the game.** Steam's warning hook can run on Steam's own
//!   threads, so its messages wait for the game's next `Steam_BGetCallback`.
//!
//! This covers Steamworks SDK 1.32, which Just Cause 3 was built with
//! (`SteamClient017`). The method lists come from that SDK's headers.
//!
//! # How steam_api64.dll finds this
//!
//! Like on Windows, steam_api64.dll reads the registry. [`registry`] lists the
//! values Windows' Steam sets, which kernel32.rs's advapi32 functions serve:
//!
//! - `HKEY_CURRENT_USER\Software\Valve\Steam\ActiveProcess`, value `pid`: the
//!   running Mac Steam's process ID. steam_api64.dll passes it to `OpenProcess`
//!   with `PROCESS_QUERY_INFORMATION`, and expects `GetExitCodeProcess` to say
//!   `STILL_ACTIVE` (259), so those must work for another Mac process.
//! - The same key's `SteamClientDll64`: [`STEAMCLIENT64`], which it loads with
//!   `LoadLibraryExW`. The loader gives our exports for this DLL name, whatever
//!   folder the path has.
//!
//! Mac Steam reads the game's app ID from the `SteamAppId` environment
//! variable. Steam sets it when it starts the game, and steam_api64.dll sets
//! it with `SetEnvironmentVariableA` otherwise, so that must change the Mac
//! environment too. If it's missing, we read `steam_appid.txt` from the
//! current folder, like steam_api64.dll does.
//!
//! # What's left out
//!
//! - The server browser's `ISteamMatchmakingServers` requests, which take
//!   objects that Steam calls back. They stop the game with a log line, like
//!   any missing function. Just Cause 3 doesn't use them.
//! - Steam's old `Steam_GS*`, `Steam_LogOn` style exports, which only games
//!   from before 2008 use. `GetProcAddress` doesn't find them.
//! - Breakpad crash reports, which Steam would send for the game. The
//!   functions are there, but do nothing, like on Proton.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

use super::{Export, mac_path, windows_path};

type Ptr = *mut c_void;

/// Where Windows' Steam is installed, as the game sees it.
pub const STEAM_FOLDER: &str = r"C:\Program Files (x86)\Steam";

/// The Windows path that steam_api64.dll loads us from.
pub const STEAMCLIENT64: &str = r"C:\Program Files (x86)\Steam\steamclient64.dll";

const DLL: &str = "steamclient64.dll";

pub fn exports() -> Vec<Export> {
    let export = |name, address| Export {
        dll: DLL,
        name,
        address,
    };
    vec![
        export("CreateInterface", create_interface as *const () as usize),
        export(
            "Steam_BGetCallback",
            steam_b_get_callback as *const () as usize,
        ),
        export(
            "Steam_FreeLastCallback",
            steam_free_last_callback as *const () as usize,
        ),
        export(
            "Steam_GetAPICallResult",
            steam_get_api_call_result as *const () as usize,
        ),
        export(
            "Steam_ReleaseThreadLocalMemory",
            steam_release_thread_local_memory as *const () as usize,
        ),
        export(
            "Steam_IsKnownInterface",
            steam_is_known_interface as *const () as usize,
        ),
        export(
            "Steam_NotifyMissingInterface",
            steam_notify_missing_interface as *const () as usize,
        ),
        export(
            "Breakpad_SteamMiniDumpInit",
            breakpad_mini_dump_init as *const () as usize,
        ),
        export(
            "Breakpad_SteamSendMiniDump",
            breakpad_ignore as *const () as usize,
        ),
        export(
            "Breakpad_SteamSetAppID",
            breakpad_ignore as *const () as usize,
        ),
        export(
            "Breakpad_SteamSetSteamID",
            breakpad_succeed as *const () as usize,
        ),
        export(
            "Breakpad_SteamWriteMiniDumpSetComment",
            breakpad_succeed as *const () as usize,
        ),
        export(
            "Breakpad_SteamWriteMiniDumpUsingExceptionInfoWithBuildId",
            breakpad_ignore as *const () as usize,
        ),
    ]
}

// ---------------------------------------------------------------------------
// The registry

/// A registry value that Windows' Steam sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryValue {
    /// The key's full path, such as `HKEY_CURRENT_USER\Software\Valve\Steam`.
    pub key: &'static str,
    pub name: &'static str,
    pub data: RegistryData,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryData {
    /// REG_SZ
    Text(String),
    /// REG_DWORD
    Number(u32),
}

const ACTIVE_PROCESS: &str = r"HKEY_CURRENT_USER\Software\Valve\Steam\ActiveProcess";

/// The registry values that steam_api64.dll uses to find steamclient64.dll and
/// to check that Steam is open. Read them again each time the game asks,
/// because Steam can start or quit while the game runs.
pub fn registry() -> Vec<RegistryValue> {
    registry_for(&mac_steam_folder())
}

/// Like [`registry`], for the Mac Steam data folder `steam`.
pub fn registry_for(steam: &Path) -> Vec<RegistryValue> {
    use RegistryData::{Number, Text};
    let user = r"HKEY_CURRENT_USER\Software\Valve\Steam";
    let machine = r"HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Valve\Steam";
    let value = |key, name, data| RegistryValue { key, name, data };
    let pid = running_steam(steam).unwrap_or(0);
    vec![
        value(ACTIVE_PROCESS, "pid", Number(pid)),
        value(
            ACTIVE_PROCESS,
            "SteamClientDll64",
            Text(STEAMCLIENT64.into()),
        ),
        value(
            ACTIVE_PROCESS,
            "SteamClientDll",
            Text(format!(r"{STEAM_FOLDER}\steamclient.dll")),
        ),
        value(ACTIVE_PROCESS, "Universe", Number(1)),
        value(user, "SteamPath", Text(STEAM_FOLDER.into())),
        value(user, "SteamExe", Text(format!(r"{STEAM_FOLDER}\steam.exe"))),
        value(machine, "InstallPath", Text(STEAM_FOLDER.into())),
    ]
}

/// Mac Steam's data folder.
fn mac_steam_folder() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    Path::new(&home).join("Library/Application Support/Steam")
}

unsafe extern "C" {
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn dlopen(path: *const c_char, mode: c_int) -> Ptr;
    fn dlsym(handle: Ptr, name: *const c_char) -> Ptr;
    fn dlerror() -> *const c_char;
}

/// The process ID of the Mac Steam that's open, from the registry.vdf that
/// Mac Steam keeps. It's under HKLM, unlike on Windows.
fn running_steam(steam: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(steam.join("registry.vdf")).ok()?;
    let after = &text[text.find("\"SteamPID\"")? + "\"SteamPID\"".len()..];
    let pid: u32 = after.split('"').nth(1)?.parse().ok()?;
    let pid_c = c_int::try_from(pid).ok().filter(|&pid| pid > 0)?;
    // Signal 0 only checks that the process is there. EPERM means it's there,
    // but belongs to someone else.
    let alive =
        unsafe { kill(pid_c, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1);
    alive.then_some(pid)
}

// ---------------------------------------------------------------------------
// Mac Steam's steamclient.dylib

// The Mac steamclient.dylib functions we use.
type CreateInterface = unsafe extern "C" fn(*const c_char, *mut c_int) -> Ptr;
type GetCallback = unsafe extern "C" fn(i32, *mut CallbackMsg, *mut i32) -> u64;
type FreeLastCallback = unsafe extern "C" fn(i32) -> u64;
type GetApiCallResult = unsafe extern "C" fn(i32, u64, Ptr, i32, i32, *mut bool) -> u64;
type ReleaseThreadLocalMemory = unsafe extern "C" fn(bool);

struct MacSteam {
    create_interface: CreateInterface,
    get_callback: GetCallback,
    free_last_callback: FreeLastCallback,
    get_api_call_result: GetApiCallResult,
    release_thread_local_memory: ReleaseThreadLocalMemory,
}

/// The Mac steamclient.dylib that comes with Mac Steam.
fn mac_steamclient_path() -> PathBuf {
    mac_steam_folder().join("Steam.AppBundle/Steam/Contents/MacOS/steamclient.dylib")
}

/// Loads Mac Steam's steamclient.dylib the first time. `None` if it can't.
fn mac_steam() -> Option<&'static MacSteam> {
    static STEAM: OnceLock<Option<MacSteam>> = OnceLock::new();
    STEAM
        .get_or_init(|| {
            use_steam_appid_txt();
            let path = mac_steamclient_path();
            let path_c = CString::new(path.as_os_str().as_bytes()).ok()?;
            const RTLD_NOW: c_int = 2;
            let library = unsafe { dlopen(path_c.as_ptr(), RTLD_NOW) };
            if library.is_null() {
                let error = unsafe { dlerror() };
                let error = if error.is_null() {
                    "unknown error".into()
                } else {
                    unsafe { CStr::from_ptr(error) }.to_string_lossy()
                };
                crate::log!("steamclient64.dll: can't load {}: {error}", path.display());
                return None;
            }
            let find = |name: &CStr| {
                let address = unsafe { dlsym(library, name.as_ptr()) };
                if address.is_null() {
                    crate::log!("steamclient64.dll: Mac Steam has no {name:?}");
                }
                (!address.is_null()).then_some(address)
            };
            use std::mem::transmute;
            // SAFETY: these are the functions' types in Steam's headers.
            unsafe {
                Some(MacSteam {
                    create_interface: transmute::<Ptr, CreateInterface>(find(c"CreateInterface")?),
                    get_callback: transmute::<Ptr, GetCallback>(find(c"Steam_BGetCallback")?),
                    free_last_callback: transmute::<Ptr, FreeLastCallback>(find(
                        c"Steam_FreeLastCallback",
                    )?),
                    get_api_call_result: transmute::<Ptr, GetApiCallResult>(find(
                        c"Steam_GetAPICallResult",
                    )?),
                    release_thread_local_memory: transmute::<Ptr, ReleaseThreadLocalMemory>(find(
                        c"Steam_ReleaseThreadLocalMemory",
                    )?),
                })
            }
        })
        .as_ref()
}

/// Mac Steam needs the app ID in `SteamAppId`. Without it, steam_api64.dll
/// reads steam_appid.txt from the current folder, so we do too.
fn use_steam_appid_txt() {
    if std::env::var_os("SteamAppId").is_some() {
        return;
    }
    let Ok(text) = std::fs::read_to_string("steam_appid.txt") else {
        return;
    };
    let id: String = text
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if !id.is_empty() {
        // SAFETY: this runs once, when the game first loads Steam, before
        // Steam has threads that read the environment.
        unsafe {
            std::env::set_var("SteamAppId", &id);
            if std::env::var_os("SteamGameId").is_none() {
                std::env::set_var("SteamGameId", &id);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The exported functions

unsafe extern "win64" fn create_interface(version: *const c_char, result: *mut c_int) -> Ptr {
    let Some(steam) = mac_steam() else {
        if !result.is_null() {
            unsafe { *result = 1 };
        }
        return null_mut();
    };
    let mac = unsafe { (steam.create_interface)(version, result) };
    unsafe { bridge_by_name(mac, version) }
}

/// Steam's `CallbackMsg_t`. The fields are in the same places on both, and
/// Windows adds 4 bytes at the end.
#[repr(C)]
struct CallbackMsg {
    user: i32,
    id: i32,
    data: *mut u8,
    size: i32,
}

/// The converted callback that each pipe's game code is reading, until
/// `Steam_FreeLastCallback`.
static CURRENT: Mutex<Vec<(i32, Vec<u8>)>> = Mutex::new(Vec::new());

unsafe extern "win64" fn steam_b_get_callback(
    pipe: i32,
    msg: *mut CallbackMsg,
    call: *mut i32,
) -> bool {
    run_warning_hooks();
    let Some(steam) = mac_steam() else {
        return false;
    };
    let mut mac = CallbackMsg {
        user: 0,
        id: 0,
        data: null_mut(),
        size: 0,
    };
    if unsafe { (steam.get_callback)(pipe, &mut mac, call) } as u8 == 0 {
        return false;
    }
    let size = usize::try_from(mac.size).unwrap_or(0);
    let data = if mac.data.is_null() {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(mac.data, size) }
    };
    let (data, size) = match callback_to_windows(mac.id, data) {
        Some(windows) => {
            let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
            current.retain(|(p, _)| *p != pipe);
            current.push((pipe, windows));
            let windows = &mut current.last_mut().unwrap().1;
            (windows.as_mut_ptr(), windows.len() as i32)
        }
        None => (mac.data, mac.size),
    };
    unsafe {
        msg.write(CallbackMsg {
            user: mac.user,
            id: mac.id,
            data,
            size,
        });
    }
    true
}

unsafe extern "win64" fn steam_free_last_callback(pipe: i32) -> bool {
    CURRENT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(p, _)| *p != pipe);
    match mac_steam() {
        Some(steam) => (unsafe { (steam.free_last_callback)(pipe) }) as u8 != 0,
        None => false,
    }
}

unsafe extern "win64" fn steam_get_api_call_result(
    pipe: i32,
    call: u64,
    data: Ptr,
    size: i32,
    id: i32,
    failed: *mut bool,
) -> bool {
    let Some(steam) = mac_steam() else {
        return false;
    };
    api_call_result(id, data, size, |data, size| unsafe {
        (steam.get_api_call_result)(pipe, call, data, size, id, failed) as u8 != 0
    })
}

unsafe extern "win64" fn steam_release_thread_local_memory(thread_exit: i32) {
    if let Some(steam) = mac_steam() {
        unsafe { (steam.release_thread_local_memory)(thread_exit != 0) }
    }
}

/// Mac Steam doesn't have this one, so we answer from what we can bridge.
unsafe extern "win64" fn steam_is_known_interface(version: *const c_char) -> bool {
    !version.is_null() && vtable(&unsafe { CStr::from_ptr(version) }.to_string_lossy()).is_some()
}

unsafe extern "win64" fn steam_notify_missing_interface(pipe: i32, version: *const c_char) {
    if !version.is_null() {
        let version = unsafe { CStr::from_ptr(version) }.to_string_lossy();
        crate::log!("steamclient64.dll: the game is missing {version} (pipe {pipe})");
    }
}

unsafe extern "win64" fn breakpad_mini_dump_init(_version: u32, _date: Ptr, _time: Ptr) {}

unsafe extern "win64" fn breakpad_ignore() {}

unsafe extern "win64" fn breakpad_succeed() -> i32 {
    1
}

/// Gets an API call's result through `get`, which takes a buffer and its
/// size. Results whose layout differs go through a Mac-sized buffer.
fn api_call_result(id: i32, windows: Ptr, size: i32, get: impl FnOnce(Ptr, i32) -> bool) -> bool {
    let fields = callback_fields(id).filter(|fields| {
        let (_, windows_size) = sizes(fields);
        usize::try_from(size) == Ok(windows_size) && !windows.is_null()
    });
    let Some(fields) = fields else {
        return get(windows, size);
    };
    let (mac_size, windows_size) = sizes(fields);
    let mut mac = vec![0u8; mac_size];
    if !get(mac.as_mut_ptr().cast(), mac_size as i32) {
        return false;
    }
    let windows = unsafe { std::slice::from_raw_parts_mut(windows.cast::<u8>(), windows_size) };
    convert(fields, &mac, MAC_PACK, windows, WINDOWS_PACK);
    true
}

// ---------------------------------------------------------------------------
// Warnings from Steam

/// The game's warning hooks, as Windows function addresses.
static CLIENT_HOOK: AtomicUsize = AtomicUsize::new(0);
static UTILS_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Messages for the game's warning hooks: hook, severity, text.
static WARNINGS: Mutex<Vec<(usize, i32, CString)>> = Mutex::new(Vec::new());

fn queue_warning(hook: usize, severity: i32, text: *const c_char) {
    if hook != 0 && !text.is_null() {
        let text = unsafe { CStr::from_ptr(text) }.to_owned();
        WARNINGS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((hook, severity, text));
    }
}

extern "C" fn client_warning(severity: i32, text: *const c_char) {
    queue_warning(CLIENT_HOOK.load(Ordering::Relaxed), severity, text);
}

extern "C" fn utils_warning(severity: i32, text: *const c_char) {
    queue_warning(UTILS_HOOK.load(Ordering::Relaxed), severity, text);
}

/// Gives the waiting warnings to the game, on the game's thread.
fn run_warning_hooks() {
    let warnings = std::mem::take(&mut *WARNINGS.lock().unwrap_or_else(|e| e.into_inner()));
    for (hook, severity, text) in warnings {
        // SAFETY: the game gave this as a SteamAPIWarningMessageHook_t.
        let hook: unsafe extern "win64" fn(i32, *const c_char) =
            unsafe { std::mem::transmute(hook) };
        unsafe { hook(severity, text.as_ptr()) };
    }
}

// ---------------------------------------------------------------------------
// Interfaces

/// A Windows object for a Mac Steam interface.
#[repr(C)]
pub struct Bridge {
    /// The `extern "win64"` methods, in Microsoft's order.
    vtable: *const usize,
    /// The Mac Steam object.
    mac: Ptr,
}

/// Each Mac object and version's Windows object, so the game always gets the
/// same one, as on Windows.
static BRIDGES: LazyLock<Mutex<HashMap<(usize, String), usize>>> = LazyLock::new(Default::default);

fn vtable(version: &str) -> Option<&'static [usize]> {
    INTERFACES
        .iter()
        .find(|(name, _)| *name == version)
        .map(|(_, table)| table())
}

/// The Windows object for `mac`, a Mac Steam interface of this version, such
/// as "SteamUser018". Null if `mac` is null or we don't know the version.
pub fn bridge(mac: *mut c_void, version: &str) -> *mut c_void {
    if mac.is_null() {
        return null_mut();
    }
    let Some(vtable) = vtable(version) else {
        crate::log!("steamclient64.dll: can't bridge {version}");
        return null_mut();
    };
    let mut bridges = BRIDGES.lock().unwrap_or_else(|e| e.into_inner());
    let bridge = bridges
        .entry((mac as usize, version.into()))
        .or_insert_with(|| {
            let bridge = Box::new(Bridge {
                vtable: vtable.as_ptr(),
                mac,
            });
            Box::into_raw(bridge) as usize
        });
    *bridge as *mut c_void
}

/// Like [`bridge`], with the version as the game gave it.
unsafe fn bridge_by_name(mac: Ptr, version: *const c_char) -> Ptr {
    if version.is_null() {
        return null_mut();
    }
    bridge(mac, &unsafe { CStr::from_ptr(version) }.to_string_lossy())
}

/// The address of method `slot` in a Mac C++ object's table.
unsafe fn mac_method(object: Ptr, slot: usize) -> *const () {
    unsafe { *(*(object as *const *const *const ())).add(slot) }
}

/// Stops the game at a method we can't pass on, like the loader does for a
/// missing function.
fn missing(version: &str, method: &str) -> ! {
    crate::log!("missing {DLL}!{version}::{method}");
    eprintln!("missing {DLL}!{version}::{method}");
    std::process::abort()
}

/// How a value travels in a register. Windows code may leave junk above a
/// small number, so the Windows side reads the whole register and keeps only
/// the number's own bits.
trait Abi {
    type Raw;
    fn cook(raw: Self::Raw) -> Self;
}

macro_rules! same_abi {
    ($($t:ty),*) => {$(
        impl Abi for $t {
            type Raw = $t;
            fn cook(raw: $t) -> $t {
                raw
            }
        }
    )*};
}
same_abi!((), i32, u32, i64, u64, f32, f64, Ptr);

macro_rules! narrow_abi {
    ($($t:ty),*) => {$(
        impl Abi for $t {
            type Raw = u64;
            fn cook(raw: u64) -> $t {
                raw as $t
            }
        }
    )*};
}
narrow_abi!(u8, i8, u16, i16);

impl Abi for bool {
    type Raw = u64;
    fn cook(raw: u64) -> bool {
        raw as u8 != 0
    }
}

/// Makes a module for each interface version, with a module for each method.
/// Each method has `mac`, which calls the Mac method, and `win`, the Windows
/// method that calls it. Entries are in Microsoft's order, and each starts
/// with the Mac method's place. Kinds:
///
/// - `plain`: passes the arguments and the result on.
/// - `sret`: returns a `CSteamID` or `CGameID` through a hidden pointer.
/// - `iface version`: returns an interface, which becomes a [`Bridge`].
/// - `manual function`: `function` is the Windows method.
/// - `missing`: stops the game.
macro_rules! interfaces {
    (@method [missing] $slot:literal $name:ident ($($arg:ident : $ty:ty),*) -> $ret:ty) => {
        pub mod $name {
            use super::*;
            pub unsafe extern "win64" fn win() {
                missing(VERSION, stringify!($name))
            }
        }
    };
    (@method [$($kind:tt)*] $slot:literal $name:ident ($($arg:ident : $ty:ty),*) -> $ret:ty) => {
        pub mod $name {
            use super::*;
            /// Calls the Mac method.
            #[allow(clippy::too_many_arguments)]
            pub unsafe fn mac(object: Ptr, $($arg: $ty),*) -> $ret {
                // SAFETY: the method has this type in Steam's headers.
                let method: unsafe extern "C" fn(Ptr, $($ty),*) -> <$ret as Abi>::Raw =
                    unsafe { std::mem::transmute(mac_method(object, $slot)) };
                <$ret as Abi>::cook(unsafe { method(object, $($arg),*) })
            }
            interfaces!(@win [$($kind)*] ($($arg : $ty),*) -> $ret);
        }
    };
    (@win [plain] ($($arg:ident : $ty:ty),*) -> $ret:ty) => {
        #[allow(clippy::too_many_arguments)]
        pub unsafe extern "win64" fn win(this: *mut Bridge, $($arg: <$ty as Abi>::Raw),*) -> $ret {
            unsafe { mac((*this).mac, $(<$ty as Abi>::cook($arg)),*) }
        }
    };
    (@win [sret] ($($arg:ident : $ty:ty),*) -> $ret:ty) => {
        pub unsafe extern "win64" fn win(
            this: *mut Bridge,
            out: *mut $ret,
            $($arg: <$ty as Abi>::Raw),*
        ) -> *mut $ret {
            unsafe { out.write(mac((*this).mac, $(<$ty as Abi>::cook($arg)),*)) };
            out
        }
    };
    (@win [iface $version:ident] ($($arg:ident : $ty:ty),*) -> $ret:ty) => {
        pub unsafe extern "win64" fn win(this: *mut Bridge, $($arg: <$ty as Abi>::Raw),*) -> Ptr {
            unsafe {
                let mac = mac((*this).mac, $(<$ty as Abi>::cook($arg)),*);
                bridge_by_name(mac, $version as *const c_char)
            }
        }
    };
    (@win [manual $function:ident] ($($arg:ident : $ty:ty),*) -> $ret:ty) => {};
    (@address [manual $function:ident] $name:ident) => {
        $function as *const () as usize
    };
    (@address [$($kind:tt)*] $name:ident) => {
        $name::win as *const () as usize
    };
    ($($module:ident $version:literal {
        $($slot:literal [$($kind:tt)*] $name:ident ($($arg:ident : $ty:ty),*) -> $ret:ty;)*
    })*) => {
        $(
            #[allow(non_snake_case, dead_code)]
            mod $module {
                use super::*;
                pub const VERSION: &str = $version;
                $(interfaces!(@method [$($kind)*] $slot $name ($($arg : $ty),*) -> $ret);)*
                /// The Windows method table.
                pub fn vtable() -> &'static [usize] {
                    static TABLE: OnceLock<Vec<usize>> = OnceLock::new();
                    TABLE.get_or_init(|| vec![$(interfaces!(@address [$($kind)*] $name)),*])
                }
            }
        )*
        /// Every interface version we can bridge, with its Windows table.
        const INTERFACES: &[(&str, fn() -> &'static [usize])] = &[$(($version, $module::vtable)),*];
    };
}

// ---------------------------------------------------------------------------
// Methods that need more than the arguments passed on

/// Room for a Mac path that Steam writes.
const PATH_SIZE: usize = 4096;

unsafe extern "win64" fn client_set_warning_message_hook(this: *mut Bridge, hook: Ptr) {
    CLIENT_HOOK.store(hook as usize, Ordering::Relaxed);
    let mac_hook = if hook.is_null() {
        null_mut()
    } else {
        client_warning as Ptr
    };
    unsafe { isteamclient017::SetWarningMessageHook::mac((*this).mac, mac_hook) }
}

unsafe extern "win64" fn utils_set_warning_message_hook(this: *mut Bridge, hook: Ptr) {
    UTILS_HOOK.store(hook as usize, Ordering::Relaxed);
    let mac_hook = if hook.is_null() {
        null_mut()
    } else {
        utils_warning as Ptr
    };
    unsafe { isteamutils007::SetWarningMessageHook::mac((*this).mac, mac_hook) }
}

// steam_api64.dll gives Steam these two so Steam can call it. Steam's own
// threads would run Windows code then, so like Proton, Steam gets functions
// that say every callback is wanted and post nothing.

extern "C" fn post_api_result(_call: u64, _data: Ptr, _size: u32, _id: i32) {}

extern "C" fn check_callback_registered(_id: i32) -> u32 {
    1
}

unsafe extern "win64" fn client_set_post_api_result(this: *mut Bridge, _function: Ptr) {
    let function = post_api_result as Ptr;
    unsafe { isteamclient017::Set_SteamAPI_CPostAPIResultInProcess::mac((*this).mac, function) }
}

unsafe extern "win64" fn client_remove_post_api_result(this: *mut Bridge, _function: Ptr) {
    let function = post_api_result as Ptr;
    unsafe { isteamclient017::Remove_SteamAPI_CPostAPIResultInProcess::mac((*this).mac, function) }
}

unsafe extern "win64" fn client_set_check_callback_registered(this: *mut Bridge, _function: Ptr) {
    let function = check_callback_registered as Ptr;
    unsafe {
        isteamclient017::Set_SteamAPI_CCheckCallbackRegisteredInProcess::mac((*this).mac, function)
    }
}

unsafe extern "win64" fn utils_get_api_call_result(
    this: *mut Bridge,
    call: u64,
    data: Ptr,
    size: i32,
    id: i32,
    failed: Ptr,
) -> bool {
    api_call_result(id, data, size, |data, size| unsafe {
        isteamutils007::GetAPICallResult::mac((*this).mac, call, data, size, id, failed)
    })
}

unsafe extern "win64" fn user_stats_get_downloaded_leaderboard_entry(
    this: *mut Bridge,
    entries: u64,
    index: i32,
    entry: Ptr,
    details: Ptr,
    details_max: i32,
) -> bool {
    let (mac_size, windows_size) = sizes(LEADERBOARD_ENTRY);
    let mut mac = vec![0u8; mac_size];
    let found = unsafe {
        use isteamuserstats011::GetDownloadedLeaderboardEntry as method;
        method::mac(
            (*this).mac,
            entries,
            index,
            mac.as_mut_ptr().cast(),
            details,
            details_max,
        )
    };
    if found && !entry.is_null() {
        let windows = unsafe { std::slice::from_raw_parts_mut(entry.cast::<u8>(), windows_size) };
        convert(LEADERBOARD_ENTRY, &mac, MAC_PACK, windows, WINDOWS_PACK);
    }
    found
}

unsafe extern "win64" fn ugc_get_query_ugc_result(
    this: *mut Bridge,
    query: u64,
    index: u32,
    details: Ptr,
) -> bool {
    let (mac_size, windows_size) = sizes(UGC_DETAILS);
    let mut mac = vec![0u8; mac_size];
    let found = unsafe {
        isteamugc003::GetQueryUGCResult::mac((*this).mac, query, index, mac.as_mut_ptr().cast())
    };
    if found && !details.is_null() {
        let windows = unsafe { std::slice::from_raw_parts_mut(details.cast::<u8>(), windows_size) };
        convert(UGC_DETAILS, &mac, MAC_PACK, windows, WINDOWS_PACK);
    }
    found
}

/// Runs `call` with the Mac path for a Windows path from the game.
unsafe fn with_mac_path<R>(windows: Ptr, call: impl FnOnce(Ptr) -> R) -> R {
    if windows.is_null() {
        return call(windows);
    }
    let text = unsafe { CStr::from_ptr(windows.cast()) }.to_string_lossy();
    let mac = CString::new(mac_path(&text).as_os_str().as_bytes()).unwrap_or_default();
    call(mac.as_ptr() as Ptr)
}

/// Writes the Windows path for the Mac path in `mac` to the game's `buffer`.
/// Returns its length without the 0 at the end, or `None` if it doesn't fit.
unsafe fn put_windows_path(mac: &[u8], buffer: Ptr, size: usize) -> Option<usize> {
    let mac = CStr::from_bytes_until_nul(mac).ok()?;
    let windows = windows_path(Path::new(std::ffi::OsStr::from_bytes(mac.to_bytes())));
    let buffer = buffer.cast::<u8>();
    if buffer.is_null() || size == 0 {
        return None;
    }
    if windows.len() >= size {
        unsafe { *buffer = 0 };
        return None;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(windows.as_ptr(), buffer, windows.len());
        *buffer.add(windows.len()) = 0;
    }
    Some(windows.len())
}

/// For methods that return a path's length: Steam's length, changed by how
/// much longer or shorter the Windows path is.
unsafe fn windows_path_length(mac: &[u8], mac_result: i64, buffer: Ptr, size: usize) -> i64 {
    if mac_result <= 0 {
        if !buffer.is_null() && size > 0 {
            unsafe { *buffer.cast::<u8>() = 0 };
        }
        return mac_result;
    }
    let mac_length = mac.iter().position(|&b| b == 0).unwrap_or(mac.len()) as i64;
    match unsafe { put_windows_path(mac, buffer, size) } {
        Some(length) => length as i64 + (mac_result - mac_length),
        None => 0,
    }
}

unsafe extern "win64" fn user_get_user_data_folder(
    this: *mut Bridge,
    buffer: Ptr,
    size: i32,
) -> bool {
    let mut mac = [0u8; PATH_SIZE];
    let found = unsafe {
        isteamuser018::GetUserDataFolder::mac(
            (*this).mac,
            mac.as_mut_ptr().cast(),
            PATH_SIZE as i32,
        )
    };
    found && unsafe { put_windows_path(&mac, buffer, size.max(0) as usize) }.is_some()
}

unsafe extern "win64" fn apps_get_app_install_dir(
    this: *mut Bridge,
    app: u32,
    folder: Ptr,
    size: u32,
) -> u32 {
    let mut mac = [0u8; PATH_SIZE];
    let result = unsafe {
        isteamapps007::GetAppInstallDir::mac(
            (*this).mac,
            app,
            mac.as_mut_ptr().cast(),
            PATH_SIZE as u32,
        )
    };
    unsafe { windows_path_length(&mac, result.into(), folder, size as *const () as usize) as u32 }
}

unsafe extern "win64" fn app_list_get_app_install_dir(
    this: *mut Bridge,
    app: u32,
    folder: Ptr,
    size: i32,
) -> i32 {
    let mut mac = [0u8; PATH_SIZE];
    let result = unsafe {
        isteamapplist001::GetAppInstallDir::mac(
            (*this).mac,
            app,
            mac.as_mut_ptr().cast(),
            PATH_SIZE as i32,
        )
    };
    unsafe { windows_path_length(&mac, result.into(), folder, size.max(0) as usize) as i32 }
}

unsafe extern "win64" fn ugc_get_item_install_info(
    this: *mut Bridge,
    item: u64,
    size_on_disk: Ptr,
    folder: Ptr,
    folder_size: u32,
    legacy: Ptr,
) -> bool {
    let mut mac = [0u8; PATH_SIZE];
    let found = unsafe {
        use isteamugc003::GetItemInstallInfo as method;
        method::mac(
            (*this).mac,
            item,
            size_on_disk,
            mac.as_mut_ptr().cast(),
            PATH_SIZE as u32,
            legacy,
        )
    };
    found && unsafe { put_windows_path(&mac, folder, folder_size as *const () as usize) }.is_some()
}

unsafe extern "win64" fn utils_check_file_signature(this: *mut Bridge, file: Ptr) -> u64 {
    unsafe {
        with_mac_path(file, |file| {
            isteamutils007::CheckFileSignature::mac((*this).mac, file)
        })
    }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "win64" fn remote_storage_publish_workshop_file(
    this: *mut Bridge,
    file: Ptr,
    preview: Ptr,
    app: u32,
    title: Ptr,
    description: Ptr,
    visibility: i32,
    tags: Ptr,
    file_type: i32,
) -> u64 {
    unsafe {
        with_mac_path(file, |file| {
            with_mac_path(preview, |preview| {
                use isteamremotestorage012::PublishWorkshopFile as method;
                method::mac(
                    (*this).mac,
                    file,
                    preview,
                    app,
                    title,
                    description,
                    visibility,
                    tags,
                    file_type,
                )
            })
        })
    }
}

unsafe extern "win64" fn remote_storage_update_published_file_file(
    this: *mut Bridge,
    update: u64,
    file: Ptr,
) -> bool {
    unsafe {
        with_mac_path(file, |file| {
            isteamremotestorage012::UpdatePublishedFileFile::mac((*this).mac, update, file)
        })
    }
}

unsafe extern "win64" fn remote_storage_update_published_file_preview_file(
    this: *mut Bridge,
    update: u64,
    file: Ptr,
) -> bool {
    unsafe {
        with_mac_path(file, |file| {
            isteamremotestorage012::UpdatePublishedFilePreviewFile::mac((*this).mac, update, file)
        })
    }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "win64" fn remote_storage_publish_video(
    this: *mut Bridge,
    provider: i32,
    account: Ptr,
    video: Ptr,
    preview: Ptr,
    app: u32,
    title: Ptr,
    description: Ptr,
    visibility: i32,
    tags: Ptr,
) -> u64 {
    unsafe {
        with_mac_path(preview, |preview| {
            use isteamremotestorage012::PublishVideo as method;
            method::mac(
                (*this).mac,
                provider,
                account,
                video,
                preview,
                app,
                title,
                description,
                visibility,
                tags,
            )
        })
    }
}

unsafe extern "win64" fn remote_storage_ugc_download_to_location(
    this: *mut Bridge,
    content: u64,
    location: Ptr,
    priority: u32,
) -> u64 {
    unsafe {
        with_mac_path(location, |location| {
            isteamremotestorage012::UGCDownloadToLocation::mac(
                (*this).mac,
                content,
                location,
                priority,
            )
        })
    }
}

unsafe extern "win64" fn screenshots_add_screenshot_to_library(
    this: *mut Bridge,
    file: Ptr,
    thumbnail: Ptr,
    width: i32,
    height: i32,
) -> u32 {
    unsafe {
        with_mac_path(file, |file| {
            with_mac_path(thumbnail, |thumbnail| {
                use isteamscreenshots002::AddScreenshotToLibrary as method;
                method::mac((*this).mac, file, thumbnail, width, height)
            })
        })
    }
}

unsafe extern "win64" fn controller_init(this: *mut Bridge, config: Ptr) -> bool {
    unsafe {
        with_mac_path(config, |config| {
            isteamcontroller::Init::mac((*this).mac, config)
        })
    }
}

unsafe extern "win64" fn ugc_set_item_content(this: *mut Bridge, update: u64, folder: Ptr) -> bool {
    unsafe {
        with_mac_path(folder, |folder| {
            isteamugc003::SetItemContent::mac((*this).mac, update, folder)
        })
    }
}

unsafe extern "win64" fn ugc_set_item_preview(this: *mut Bridge, update: u64, file: Ptr) -> bool {
    unsafe {
        with_mac_path(file, |file| {
            isteamugc003::SetItemPreview::mac((*this).mac, update, file)
        })
    }
}

// ---------------------------------------------------------------------------
// Struct layouts

/// One field of a Steam struct.
#[derive(Clone, Copy, Debug)]
pub enum Field {
    /// A number or pointer of this many bytes.
    Scalar(usize),
    /// An array: each item's size, and how many.
    Array(usize, usize),
    /// A struct inside the struct.
    Struct(&'static [Field]),
}

use Field::{Array as A, Struct as S};
const U8: Field = Field::Scalar(1);
const U16: Field = Field::Scalar(2);
const U32: Field = Field::Scalar(4);
const U64: Field = Field::Scalar(8);

/// Steam's packing for its structs on macOS and on Windows.
pub const MAC_PACK: usize = 4;
pub const WINDOWS_PACK: usize = 8;

/// Each field's offset, the size and the alignment, with this packing.
pub fn layout(fields: &[Field], pack: usize) -> (Vec<usize>, usize, usize) {
    let mut offsets = Vec::with_capacity(fields.len());
    let (mut end, mut alignment) = (0usize, 1);
    for field in fields {
        let (size, align) = match *field {
            Field::Scalar(size) => (size, size.min(pack)),
            Field::Array(size, count) => (size * count, size.min(pack)),
            Field::Struct(fields) => {
                let (_, size, align) = layout(fields, pack);
                (size, align)
            }
        };
        end = end.next_multiple_of(align);
        offsets.push(end);
        end += size;
        alignment = alignment.max(align);
    }
    (offsets, end.next_multiple_of(alignment), alignment)
}

/// The Mac and Windows sizes of a struct.
pub fn sizes(fields: &[Field]) -> (usize, usize) {
    (layout(fields, MAC_PACK).1, layout(fields, WINDOWS_PACK).1)
}

/// Copies each field from one packing to the other. Fields past the end of
/// `from` become zeros. Padding becomes zeros.
pub fn convert(fields: &[Field], from: &[u8], from_pack: usize, to: &mut [u8], to_pack: usize) {
    let (from_offsets, ..) = layout(fields, from_pack);
    let (to_offsets, ..) = layout(fields, to_pack);
    to.fill(0);
    for ((field, &source), &target) in fields.iter().zip(&from_offsets).zip(&to_offsets) {
        let size = match *field {
            Field::Scalar(size) => size,
            Field::Array(size, count) => size * count,
            Field::Struct(inner) => {
                let from_size = layout(inner, from_pack).1;
                let to_size = layout(inner, to_pack).1;
                let from = from.get(source..).unwrap_or_default();
                let to_end = (target + to_size).min(to.len());
                let from = &from[..from_size.min(from.len())];
                if target < to_end {
                    convert(inner, from, from_pack, &mut to[target..to_end], to_pack);
                }
                continue;
            }
        };
        let count = size
            .min(from.len().saturating_sub(source))
            .min(to.len().saturating_sub(target));
        to[target..target + count].copy_from_slice(&from[source..source + count]);
    }
}

fn callback_fields(id: i32) -> Option<&'static [Field]> {
    CALLBACKS
        .iter()
        .find(|(cb, _, _)| *cb == id)
        .map(|(_, _, fields)| *fields)
}

/// A callback's Mac and Windows sizes, if they differ in layout.
pub fn callback_sizes(id: i32) -> Option<(usize, usize)> {
    callback_fields(id).map(sizes)
}

/// The Windows copy of a callback that Mac Steam sent, or `None` if the game
/// can read Mac Steam's copy as it is.
pub fn callback_to_windows(id: i32, mac: &[u8]) -> Option<Vec<u8>> {
    if id == STEAM_API_CALL_COMPLETED {
        return api_call_completed_to_windows(mac);
    }
    let fields = callback_fields(id)?;
    let (_, windows_size) = sizes(fields);
    let mut windows = vec![0u8; windows_size];
    convert(fields, mac, MAC_PACK, &mut windows, WINDOWS_PACK);
    Some(windows)
}

/// The id of `SteamAPICallCompleted_t`.
const STEAM_API_CALL_COMPLETED: i32 = 703;

/// Newer Steam adds the result's id and size to `SteamAPICallCompleted_t`.
/// The size becomes the Windows one.
fn api_call_completed_to_windows(mac: &[u8]) -> Option<Vec<u8>> {
    let id = i32::from_le_bytes(mac.get(8..12)?.try_into().ok()?);
    let size = u32::from_le_bytes(mac.get(12..16)?.try_into().ok()?);
    let (mac_size, windows_size) = callback_sizes(id)?;
    if size as usize != mac_size {
        return None;
    }
    let mut windows = mac.to_vec();
    windows[12..16].copy_from_slice(&(windows_size as u32).to_le_bytes());
    Some(windows)
}

/// The structs that methods fill in, whose layouts differ.
const LEADERBOARD_ENTRY: &[Field] = &[U64, U32, U32, U32, U64]; // Mac 28 bytes, Windows 32
const UGC_DETAILS: &[Field] = &[
    U64,
    U32,
    U32,
    U32,
    U32,
    A(1, 129),
    A(1, 8000),
    U64,
    U32,
    U32,
    U32,
    U32,
    U8,
    U8,
    U8,
    A(1, 1025),
    U64,
    U64,
    A(1, 260),
    U32,
    U32,
    A(1, 256),
    U32,
    U32,
    U32,
    U32,
]; // Mac 9764 bytes, Windows 9776

/// The callbacks whose layouts differ, by id. The rest are the same on both.
static CALLBACKS: &[(i32, &str, &[Field])] = &[
    (143, "ValidateAuthTicketResponse_t", &[U64, U32, U64]),
    (152, "MicroTxnAuthorizationResponse_t", &[U32, U64, U8]),
    (202, "GSClientDeny_t", &[U64, U32, A(1, 128)]),
    (203, "GSClientKick_t", &[U64, U32]),
    (206, "GSClientAchievementStatus_t", &[U64, A(1, 128), U8]),
    (208, "GSClientGroupStatus_t", &[U64, U64, U8, U8]),
    (209, "GSReputation_t", &[U32, U32, U8, U32, U16, U64, U32]),
    (304, "PersonaStateChange_t", &[U64, U32]),
    (334, "AvatarImageLoaded_t", &[U64, U32, U32, U32]),
    (336, "FriendRichPresenceUpdate_t", &[U64, U32]),
    (338, "GameConnectedClanChatMsg_t", &[U64, U64, U32]),
    (340, "GameConnectedChatLeave_t", &[U64, U64, U8, U8]),
    (342, "JoinClanChatRoomCompletionResult_t", &[U64, U32]),
    (343, "GameConnectedFriendChatMsg_t", &[U64, U32]),
    (344, "FriendsGetFollowerCount_t", &[U32, U64, U32]),
    (345, "FriendsIsFollowing_t", &[U32, U64, U8]),
    (
        346,
        "FriendsEnumerateFollowingList_t",
        &[U32, A(8, 50), U32, U32],
    ),
    (504, "LobbyEnter_t", &[U64, U32, U8, U32]),
    (505, "LobbyDataUpdate_t", &[U64, U64, U8]),
    (506, "LobbyChatUpdate_t", &[U64, U64, U64, U32]),
    (512, "LobbyKicked_t", &[U64, U64, U8]),
    (513, "LobbyCreated_t", &[U32, U64]),
    (1101, "UserStatsReceived_t", &[U64, U32, U64]),
    (1102, "UserStatsStored_t", &[U64, U32]),
    (
        1103,
        "UserAchievementStored_t",
        &[U64, U8, A(1, 128), U32, U32],
    ),
    (1104, "LeaderboardFindResult_t", &[U64, U8]),
    (1105, "LeaderboardScoresDownloaded_t", &[U64, U64, U32]),
    (
        1106,
        "LeaderboardScoreUploaded_t",
        &[U8, U64, U32, U8, U32, U32],
    ),
    (1110, "GlobalAchievementPercentagesReady_t", &[U64, U32]),
    (1111, "LeaderboardUGCSet_t", &[U32, U64]),
    (1112, "GlobalStatsReceived_t", &[U64, U32]),
    (1201, "SocketStatusCallback_t", &[U32, U32, U64, U32]),
    (1203, "P2PSessionConnectFail_t", &[U64, U8]),
    (
        1303,
        "RemoteStorageAppSyncProgress_t",
        &[A(1, 260), U32, U32, U64, U8],
    ),
    (
        1307,
        "RemoteStorageFileShareResult_t",
        &[U32, U64, A(1, 260)],
    ),
    (1309, "RemoteStoragePublishFileResult_t", &[U32, U64, U8]),
    (
        1311,
        "RemoteStorageDeletePublishedFileResult_t",
        &[U32, U64],
    ),
    (
        1312,
        "RemoteStorageEnumerateUserPublishedFilesResult_t",
        &[U32, U32, U32, A(8, 50)],
    ),
    (
        1313,
        "RemoteStorageSubscribePublishedFileResult_t",
        &[U32, U64],
    ),
    (
        1314,
        "RemoteStorageEnumerateUserSubscribedFilesResult_t",
        &[U32, U32, U32, A(8, 50), A(4, 50)],
    ),
    (
        1315,
        "RemoteStorageUnsubscribePublishedFileResult_t",
        &[U32, U64],
    ),
    (
        1316,
        "RemoteStorageUpdatePublishedFileResult_t",
        &[U32, U64, U8],
    ),
    (
        1317,
        "RemoteStorageDownloadUGCResult_t",
        &[U32, U64, U32, U32, A(1, 260), U64],
    ),
    (
        1318,
        "RemoteStorageGetPublishedFileDetailsResult_t",
        &[
            U32,
            U64,
            U32,
            U32,
            A(1, 129),
            A(1, 8000),
            U64,
            U64,
            U64,
            U32,
            U32,
            U32,
            U8,
            A(1, 1025),
            U8,
            A(1, 260),
            U32,
            U32,
            A(1, 256),
            U32,
            U8,
        ],
    ),
    (
        1319,
        "RemoteStorageEnumerateWorkshopFilesResult_t",
        &[U32, U32, U32, A(8, 50), A(4, 50), U32, U32],
    ),
    (
        1320,
        "RemoteStorageGetPublishedItemVoteDetailsResult_t",
        &[U32, U64, U32, U32, U32, U32],
    ),
    (1321, "RemoteStoragePublishedFileSubscribed_t", &[U64, U32]),
    (
        1322,
        "RemoteStoragePublishedFileUnsubscribed_t",
        &[U64, U32],
    ),
    (1323, "RemoteStoragePublishedFileDeleted_t", &[U64, U32]),
    (
        1324,
        "RemoteStorageUpdateUserPublishedItemVoteResult_t",
        &[U32, U64],
    ),
    (1325, "RemoteStorageUserVoteDetails_t", &[U32, U64, U32]),
    (
        1326,
        "RemoteStorageEnumerateUserSharedWorkshopFilesResult_t",
        &[U32, U32, U32, A(8, 50)],
    ),
    (
        1327,
        "RemoteStorageSetUserPublishedFileActionResult_t",
        &[U32, U64, U32],
    ),
    (1329, "RemoteStoragePublishFileProgress_t", &[U64, U8]),
    (
        1330,
        "RemoteStoragePublishedFileUpdated_t",
        &[U64, U32, U64],
    ),
    (1800, "GSStatsReceived_t", &[U32, U64]),
    (1801, "GSStatsStored_t", &[U32, U64]),
    (2101, "HTTPRequestCompleted_t", &[U32, U64, U8, U32]),
    (2102, "HTTPRequestHeadersReceived_t", &[U32, U64]),
    (2103, "HTTPRequestDataReceived_t", &[U32, U64, U32, U32]),
    (
        3402,
        "SteamUGCRequestUGCDetailsResult_t",
        &[S(UGC_DETAILS), U8],
    ),
    (3403, "CreateItemResult_t", &[U32, U64, U8]),
    (3405, "ItemInstalled_t", &[U32, U64]),
    (
        4502,
        "HTML_NeedsPaint_t",
        &[U32, U64, U32, U32, U32, U32, U32, U32, U32, U32, U32, U32],
    ),
    (4503, "HTML_StartRequest_t", &[U32, U64, U64, U64, U8]),
    (4505, "HTML_URLChanged_t", &[U32, U64, U64, U8, U64, U8]),
    (4506, "HTML_FinishedRequest_t", &[U32, U64, U64]),
    (4507, "HTML_OpenLinkInNewTab_t", &[U32, U64]),
    (4508, "HTML_ChangedTitle_t", &[U32, U64]),
    (4513, "HTML_LinkAtPosition_t", &[U32, U32, U32, U64, U8, U8]),
    (4514, "HTML_JSAlert_t", &[U32, U64]),
    (4515, "HTML_JSConfirm_t", &[U32, U64]),
    (4516, "HTML_FileOpenDialog_t", &[U32, U64, U64]),
    (4517, "HTML_ComboNeedsPaint_t", &[U32, U64, U32, U32]),
    (4521, "HTML_NewWindow_t", &[U32, U64, U32, U32, U32, U32]),
    (4523, "HTML_StatusText_t", &[U32, U64]),
    (4524, "HTML_ShowToolTip_t", &[U32, U64]),
    (4525, "HTML_UpdateToolTip_t", &[U32, U64]),
];

// ---------------------------------------------------------------------------
// The interfaces of Steamworks SDK 1.32, made from its headers.

interfaces! {
    isteamclient017 "SteamClient017" {
        // ISteamClient
        0 [plain] CreateSteamPipe() -> i32;
        1 [plain] BReleaseSteamPipe(hSteamPipe: i32) -> bool;
        2 [plain] ConnectToGlobalUser(hSteamPipe: i32) -> i32;
        3 [plain] CreateLocalUser(phSteamPipe: Ptr, eAccountType: i32) -> i32;
        4 [plain] ReleaseUser(hSteamPipe: i32, hUser: i32) -> ();
        5 [iface pchVersion] GetISteamUser(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        6 [iface pchVersion] GetISteamGameServer(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        7 [plain] SetLocalIPBinding(unIP: u32, usPort: u16) -> ();
        8 [iface pchVersion] GetISteamFriends(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        9 [iface pchVersion] GetISteamUtils(hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        10 [iface pchVersion] GetISteamMatchmaking(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        11 [iface pchVersion] GetISteamMatchmakingServers(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        12 [iface pchVersion] GetISteamGenericInterface(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        13 [iface pchVersion] GetISteamUserStats(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        14 [iface pchVersion] GetISteamGameServerStats(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        15 [iface pchVersion] GetISteamApps(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        16 [iface pchVersion] GetISteamNetworking(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        17 [iface pchVersion] GetISteamRemoteStorage(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        18 [iface pchVersion] GetISteamScreenshots(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        19 [plain] RunFrame() -> ();
        20 [plain] GetIPCCallCount() -> u32;
        21 [manual client_set_warning_message_hook] SetWarningMessageHook(pFunction: Ptr) -> ();
        22 [plain] BShutdownIfAllPipesClosed() -> bool;
        23 [iface pchVersion] GetISteamHTTP(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        24 [iface pchVersion] GetISteamUnifiedMessages(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        25 [iface pchVersion] GetISteamController(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        26 [iface pchVersion] GetISteamUGC(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        27 [iface pchVersion] GetISteamAppList(hSteamUser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        28 [iface pchVersion] GetISteamMusic(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        29 [iface pchVersion] GetISteamMusicRemote(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        30 [iface pchVersion] GetISteamHTMLSurface(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        31 [manual client_set_post_api_result] Set_SteamAPI_CPostAPIResultInProcess(func: Ptr) -> ();
        32 [manual client_remove_post_api_result] Remove_SteamAPI_CPostAPIResultInProcess(func: Ptr) -> ();
        33 [manual client_set_check_callback_registered] Set_SteamAPI_CCheckCallbackRegisteredInProcess(func: Ptr) -> ();
        34 [iface pchVersion] GetISteamInventory(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
        35 [iface pchVersion] GetISteamVideo(hSteamuser: i32, hSteamPipe: i32, pchVersion: Ptr) -> Ptr;
    }

    isteamuser018 "SteamUser018" {
        // ISteamUser
        0 [plain] GetHSteamUser() -> i32;
        1 [plain] BLoggedOn() -> bool;
        2 [sret] GetSteamID() -> u64;
        3 [plain] InitiateGameConnection(pAuthBlob: Ptr, cbMaxAuthBlob: i32, steamIDGameServer: u64, unIPServer: u32, usPortServer: u16, bSecure: bool) -> i32;
        4 [plain] TerminateGameConnection(unIPServer: u32, usPortServer: u16) -> ();
        5 [plain] TrackAppUsageEvent(gameID: u64, eAppUsageEvent: i32, pchExtraInfo: Ptr) -> ();
        6 [manual user_get_user_data_folder] GetUserDataFolder(pchBuffer: Ptr, cubBuffer: i32) -> bool;
        7 [plain] StartVoiceRecording() -> ();
        8 [plain] StopVoiceRecording() -> ();
        9 [plain] GetAvailableVoice(pcbCompressed: Ptr, pcbUncompressed: Ptr, nUncompressedVoiceDesiredSampleRate: u32) -> i32;
        10 [plain] GetVoice(bWantCompressed: bool, pDestBuffer: Ptr, cbDestBufferSize: u32, nBytesWritten: Ptr, bWantUncompressed: bool, pUncompressedDestBuffer: Ptr, cbUncompressedDestBufferSize: u32, nUncompressBytesWritten: Ptr, nUncompressedVoiceDesiredSampleRate: u32) -> i32;
        11 [plain] DecompressVoice(pCompressed: Ptr, cbCompressed: u32, pDestBuffer: Ptr, cbDestBufferSize: u32, nBytesWritten: Ptr, nDesiredSampleRate: u32) -> i32;
        12 [plain] GetVoiceOptimalSampleRate() -> u32;
        13 [plain] GetAuthSessionTicket(pTicket: Ptr, cbMaxTicket: i32, pcbTicket: Ptr) -> u32;
        14 [plain] BeginAuthSession(pAuthTicket: Ptr, cbAuthTicket: i32, steamID: u64) -> i32;
        15 [plain] EndAuthSession(steamID: u64) -> ();
        16 [plain] CancelAuthTicket(hAuthTicket: u32) -> ();
        17 [plain] UserHasLicenseForApp(steamID: u64, appID: u32) -> i32;
        18 [plain] BIsBehindNAT() -> bool;
        19 [plain] AdvertiseGame(steamIDGameServer: u64, unIPServer: u32, usPortServer: u16) -> ();
        20 [plain] RequestEncryptedAppTicket(pDataToInclude: Ptr, cbDataToInclude: i32) -> u64;
        21 [plain] GetEncryptedAppTicket(pTicket: Ptr, cbMaxTicket: i32, pcbTicket: Ptr) -> bool;
        22 [plain] GetGameBadgeLevel(nSeries: i32, bFoil: bool) -> i32;
        23 [plain] GetPlayerSteamLevel() -> i32;
        24 [plain] RequestStoreAuthURL(pchRedirectURL: Ptr) -> u64;
    }

    isteamgameserver012 "SteamGameServer012" {
        // ISteamGameServer
        0 [plain] InitGameServer(unIP: u32, usGamePort: u16, usQueryPort: u16, unFlags: u32, nGameAppId: u32, pchVersionString: Ptr) -> bool;
        1 [plain] SetProduct(pszProduct: Ptr) -> ();
        2 [plain] SetGameDescription(pszGameDescription: Ptr) -> ();
        3 [plain] SetModDir(pszModDir: Ptr) -> ();
        4 [plain] SetDedicatedServer(bDedicated: bool) -> ();
        5 [plain] LogOn(pszToken: Ptr) -> ();
        6 [plain] LogOnAnonymous() -> ();
        7 [plain] LogOff() -> ();
        8 [plain] BLoggedOn() -> bool;
        9 [plain] BSecure() -> bool;
        10 [sret] GetSteamID() -> u64;
        11 [plain] WasRestartRequested() -> bool;
        12 [plain] SetMaxPlayerCount(cPlayersMax: i32) -> ();
        13 [plain] SetBotPlayerCount(cBotplayers: i32) -> ();
        14 [plain] SetServerName(pszServerName: Ptr) -> ();
        15 [plain] SetMapName(pszMapName: Ptr) -> ();
        16 [plain] SetPasswordProtected(bPasswordProtected: bool) -> ();
        17 [plain] SetSpectatorPort(unSpectatorPort: u16) -> ();
        18 [plain] SetSpectatorServerName(pszSpectatorServerName: Ptr) -> ();
        19 [plain] ClearAllKeyValues() -> ();
        20 [plain] SetKeyValue(pKey: Ptr, pValue: Ptr) -> ();
        21 [plain] SetGameTags(pchGameTags: Ptr) -> ();
        22 [plain] SetGameData(pchGameData: Ptr) -> ();
        23 [plain] SetRegion(pszRegion: Ptr) -> ();
        24 [plain] SendUserConnectAndAuthenticate(unIPClient: u32, pvAuthBlob: Ptr, cubAuthBlobSize: u32, pSteamIDUser: Ptr) -> bool;
        25 [sret] CreateUnauthenticatedUserConnection() -> u64;
        26 [plain] SendUserDisconnect(steamIDUser: u64) -> ();
        27 [plain] BUpdateUserData(steamIDUser: u64, pchPlayerName: Ptr, uScore: u32) -> bool;
        28 [plain] GetAuthSessionTicket(pTicket: Ptr, cbMaxTicket: i32, pcbTicket: Ptr) -> u32;
        29 [plain] BeginAuthSession(pAuthTicket: Ptr, cbAuthTicket: i32, steamID: u64) -> i32;
        30 [plain] EndAuthSession(steamID: u64) -> ();
        31 [plain] CancelAuthTicket(hAuthTicket: u32) -> ();
        32 [plain] UserHasLicenseForApp(steamID: u64, appID: u32) -> i32;
        33 [plain] RequestUserGroupStatus(steamIDUser: u64, steamIDGroup: u64) -> bool;
        34 [plain] GetGameplayStats() -> ();
        35 [plain] GetServerReputation() -> u64;
        36 [plain] GetPublicIP() -> u32;
        37 [plain] HandleIncomingPacket(pData: Ptr, cbData: i32, srcIP: u32, srcPort: u16) -> bool;
        38 [plain] GetNextOutgoingPacket(pOut: Ptr, cbMaxOut: i32, pNetAdr: Ptr, pPort: Ptr) -> i32;
        39 [plain] EnableHeartbeats(bActive: bool) -> ();
        40 [plain] SetHeartbeatInterval(iHeartbeatInterval: i32) -> ();
        41 [plain] ForceHeartbeat() -> ();
        42 [plain] AssociateWithClan(steamIDClan: u64) -> u64;
        43 [plain] ComputeNewPlayerCompatibility(steamIDNewPlayer: u64) -> u64;
    }

    isteamfriends015 "SteamFriends015" {
        // ISteamFriends
        0 [plain] GetPersonaName() -> Ptr;
        1 [plain] SetPersonaName(pchPersonaName: Ptr) -> u64;
        2 [plain] GetPersonaState() -> i32;
        3 [plain] GetFriendCount(iFriendFlags: i32) -> i32;
        4 [sret] GetFriendByIndex(iFriend: i32, iFriendFlags: i32) -> u64;
        5 [plain] GetFriendRelationship(steamIDFriend: u64) -> i32;
        6 [plain] GetFriendPersonaState(steamIDFriend: u64) -> i32;
        7 [plain] GetFriendPersonaName(steamIDFriend: u64) -> Ptr;
        8 [plain] GetFriendGamePlayed(steamIDFriend: u64, pFriendGameInfo: Ptr) -> bool;
        9 [plain] GetFriendPersonaNameHistory(steamIDFriend: u64, iPersonaName: i32) -> Ptr;
        10 [plain] GetFriendSteamLevel(steamIDFriend: u64) -> i32;
        11 [plain] GetPlayerNickname(steamIDPlayer: u64) -> Ptr;
        12 [plain] GetFriendsGroupCount() -> i32;
        13 [plain] GetFriendsGroupIDByIndex(iFG: i32) -> i16;
        14 [plain] GetFriendsGroupName(friendsGroupID: i16) -> Ptr;
        15 [plain] GetFriendsGroupMembersCount(friendsGroupID: i16) -> i32;
        16 [plain] GetFriendsGroupMembersList(friendsGroupID: i16, pOutSteamIDMembers: Ptr, nMembersCount: i32) -> ();
        17 [plain] HasFriend(steamIDFriend: u64, iFriendFlags: i32) -> bool;
        18 [plain] GetClanCount() -> i32;
        19 [sret] GetClanByIndex(iClan: i32) -> u64;
        20 [plain] GetClanName(steamIDClan: u64) -> Ptr;
        21 [plain] GetClanTag(steamIDClan: u64) -> Ptr;
        22 [plain] GetClanActivityCounts(steamIDClan: u64, pnOnline: Ptr, pnInGame: Ptr, pnChatting: Ptr) -> bool;
        23 [plain] DownloadClanActivityCounts(psteamIDClans: Ptr, cClansToRequest: i32) -> u64;
        24 [plain] GetFriendCountFromSource(steamIDSource: u64) -> i32;
        25 [sret] GetFriendFromSourceByIndex(steamIDSource: u64, iFriend: i32) -> u64;
        26 [plain] IsUserInSource(steamIDUser: u64, steamIDSource: u64) -> bool;
        27 [plain] SetInGameVoiceSpeaking(steamIDUser: u64, bSpeaking: bool) -> ();
        28 [plain] ActivateGameOverlay(pchDialog: Ptr) -> ();
        29 [plain] ActivateGameOverlayToUser(pchDialog: Ptr, steamID: u64) -> ();
        30 [plain] ActivateGameOverlayToWebPage(pchURL: Ptr) -> ();
        31 [plain] ActivateGameOverlayToStore(nAppID: u32, eFlag: i32) -> ();
        32 [plain] SetPlayedWith(steamIDUserPlayedWith: u64) -> ();
        33 [plain] ActivateGameOverlayInviteDialog(steamIDLobby: u64) -> ();
        34 [plain] GetSmallFriendAvatar(steamIDFriend: u64) -> i32;
        35 [plain] GetMediumFriendAvatar(steamIDFriend: u64) -> i32;
        36 [plain] GetLargeFriendAvatar(steamIDFriend: u64) -> i32;
        37 [plain] RequestUserInformation(steamIDUser: u64, bRequireNameOnly: bool) -> bool;
        38 [plain] RequestClanOfficerList(steamIDClan: u64) -> u64;
        39 [sret] GetClanOwner(steamIDClan: u64) -> u64;
        40 [plain] GetClanOfficerCount(steamIDClan: u64) -> i32;
        41 [sret] GetClanOfficerByIndex(steamIDClan: u64, iOfficer: i32) -> u64;
        42 [plain] GetUserRestrictions() -> u32;
        43 [plain] SetRichPresence(pchKey: Ptr, pchValue: Ptr) -> bool;
        44 [plain] ClearRichPresence() -> ();
        45 [plain] GetFriendRichPresence(steamIDFriend: u64, pchKey: Ptr) -> Ptr;
        46 [plain] GetFriendRichPresenceKeyCount(steamIDFriend: u64) -> i32;
        47 [plain] GetFriendRichPresenceKeyByIndex(steamIDFriend: u64, iKey: i32) -> Ptr;
        48 [plain] RequestFriendRichPresence(steamIDFriend: u64) -> ();
        49 [plain] InviteUserToGame(steamIDFriend: u64, pchConnectString: Ptr) -> bool;
        50 [plain] GetCoplayFriendCount() -> i32;
        51 [sret] GetCoplayFriend(iCoplayFriend: i32) -> u64;
        52 [plain] GetFriendCoplayTime(steamIDFriend: u64) -> i32;
        53 [plain] GetFriendCoplayGame(steamIDFriend: u64) -> u32;
        54 [plain] JoinClanChatRoom(steamIDClan: u64) -> u64;
        55 [plain] LeaveClanChatRoom(steamIDClan: u64) -> bool;
        56 [plain] GetClanChatMemberCount(steamIDClan: u64) -> i32;
        57 [sret] GetChatMemberByIndex(steamIDClan: u64, iUser: i32) -> u64;
        58 [plain] SendClanChatMessage(steamIDClanChat: u64, pchText: Ptr) -> bool;
        59 [plain] GetClanChatMessage(steamIDClanChat: u64, iMessage: i32, prgchText: Ptr, cchTextMax: i32, peChatEntryType: Ptr, psteamidChatter: Ptr) -> i32;
        60 [plain] IsClanChatAdmin(steamIDClanChat: u64, steamIDUser: u64) -> bool;
        61 [plain] IsClanChatWindowOpenInSteam(steamIDClanChat: u64) -> bool;
        62 [plain] OpenClanChatWindowInSteam(steamIDClanChat: u64) -> bool;
        63 [plain] CloseClanChatWindowInSteam(steamIDClanChat: u64) -> bool;
        64 [plain] SetListenForFriendsMessages(bInterceptEnabled: bool) -> bool;
        65 [plain] ReplyToFriendMessage(steamIDFriend: u64, pchMsgToSend: Ptr) -> bool;
        66 [plain] GetFriendMessage(steamIDFriend: u64, iMessageID: i32, pvData: Ptr, cubData: i32, peChatEntryType: Ptr) -> i32;
        67 [plain] GetFollowerCount(steamID: u64) -> u64;
        68 [plain] IsFollowing(steamID: u64) -> u64;
        69 [plain] EnumerateFollowingList(unStartIndex: u32) -> u64;
    }

    isteamutils007 "SteamUtils007" {
        // ISteamUtils
        0 [plain] GetSecondsSinceAppActive() -> u32;
        1 [plain] GetSecondsSinceComputerActive() -> u32;
        2 [plain] GetConnectedUniverse() -> i32;
        3 [plain] GetServerRealTime() -> u32;
        4 [plain] GetIPCountry() -> Ptr;
        5 [plain] GetImageSize(iImage: i32, pnWidth: Ptr, pnHeight: Ptr) -> bool;
        6 [plain] GetImageRGBA(iImage: i32, pubDest: Ptr, nDestBufferSize: i32) -> bool;
        7 [plain] GetCSERIPPort(unIP: Ptr, usPort: Ptr) -> bool;
        8 [plain] GetCurrentBatteryPower() -> u8;
        9 [plain] GetAppID() -> u32;
        10 [plain] SetOverlayNotificationPosition(eNotificationPosition: i32) -> ();
        11 [plain] IsAPICallCompleted(hSteamAPICall: u64, pbFailed: Ptr) -> bool;
        12 [plain] GetAPICallFailureReason(hSteamAPICall: u64) -> i32;
        13 [manual utils_get_api_call_result] GetAPICallResult(hSteamAPICall: u64, pCallback: Ptr, cubCallback: i32, iCallbackExpected: i32, pbFailed: Ptr) -> bool;
        14 [plain] RunFrame() -> ();
        15 [plain] GetIPCCallCount() -> u32;
        16 [manual utils_set_warning_message_hook] SetWarningMessageHook(pFunction: Ptr) -> ();
        17 [plain] IsOverlayEnabled() -> bool;
        18 [plain] BOverlayNeedsPresent() -> bool;
        19 [manual utils_check_file_signature] CheckFileSignature(szFileName: Ptr) -> u64;
        20 [plain] ShowGamepadTextInput(eInputMode: i32, eLineInputMode: i32, pchDescription: Ptr, unCharMax: u32, pchExistingText: Ptr) -> bool;
        21 [plain] GetEnteredGamepadTextLength() -> u32;
        22 [plain] GetEnteredGamepadTextInput(pchText: Ptr, cchText: u32) -> bool;
        23 [plain] GetSteamUILanguage() -> Ptr;
        24 [plain] IsSteamRunningInVR() -> bool;
    }

    isteammatchmaking009 "SteamMatchMaking009" {
        // ISteamMatchmaking
        0 [plain] GetFavoriteGameCount() -> i32;
        1 [plain] GetFavoriteGame(iGame: i32, pnAppID: Ptr, pnIP: Ptr, pnConnPort: Ptr, pnQueryPort: Ptr, punFlags: Ptr, pRTime32LastPlayedOnServer: Ptr) -> bool;
        2 [plain] AddFavoriteGame(nAppID: u32, nIP: u32, nConnPort: u16, nQueryPort: u16, unFlags: u32, rTime32LastPlayedOnServer: u32) -> i32;
        3 [plain] RemoveFavoriteGame(nAppID: u32, nIP: u32, nConnPort: u16, nQueryPort: u16, unFlags: u32) -> bool;
        4 [plain] RequestLobbyList() -> u64;
        5 [plain] AddRequestLobbyListStringFilter(pchKeyToMatch: Ptr, pchValueToMatch: Ptr, eComparisonType: i32) -> ();
        6 [plain] AddRequestLobbyListNumericalFilter(pchKeyToMatch: Ptr, nValueToMatch: i32, eComparisonType: i32) -> ();
        7 [plain] AddRequestLobbyListNearValueFilter(pchKeyToMatch: Ptr, nValueToBeCloseTo: i32) -> ();
        8 [plain] AddRequestLobbyListFilterSlotsAvailable(nSlotsAvailable: i32) -> ();
        9 [plain] AddRequestLobbyListDistanceFilter(eLobbyDistanceFilter: i32) -> ();
        10 [plain] AddRequestLobbyListResultCountFilter(cMaxResults: i32) -> ();
        11 [plain] AddRequestLobbyListCompatibleMembersFilter(steamIDLobby: u64) -> ();
        12 [sret] GetLobbyByIndex(iLobby: i32) -> u64;
        13 [plain] CreateLobby(eLobbyType: i32, cMaxMembers: i32) -> u64;
        14 [plain] JoinLobby(steamIDLobby: u64) -> u64;
        15 [plain] LeaveLobby(steamIDLobby: u64) -> ();
        16 [plain] InviteUserToLobby(steamIDLobby: u64, steamIDInvitee: u64) -> bool;
        17 [plain] GetNumLobbyMembers(steamIDLobby: u64) -> i32;
        18 [sret] GetLobbyMemberByIndex(steamIDLobby: u64, iMember: i32) -> u64;
        19 [plain] GetLobbyData(steamIDLobby: u64, pchKey: Ptr) -> Ptr;
        20 [plain] SetLobbyData(steamIDLobby: u64, pchKey: Ptr, pchValue: Ptr) -> bool;
        21 [plain] GetLobbyDataCount(steamIDLobby: u64) -> i32;
        22 [plain] GetLobbyDataByIndex(steamIDLobby: u64, iLobbyData: i32, pchKey: Ptr, cchKeyBufferSize: i32, pchValue: Ptr, cchValueBufferSize: i32) -> bool;
        23 [plain] DeleteLobbyData(steamIDLobby: u64, pchKey: Ptr) -> bool;
        24 [plain] GetLobbyMemberData(steamIDLobby: u64, steamIDUser: u64, pchKey: Ptr) -> Ptr;
        25 [plain] SetLobbyMemberData(steamIDLobby: u64, pchKey: Ptr, pchValue: Ptr) -> ();
        26 [plain] SendLobbyChatMsg(steamIDLobby: u64, pvMsgBody: Ptr, cubMsgBody: i32) -> bool;
        27 [plain] GetLobbyChatEntry(steamIDLobby: u64, iChatID: i32, pSteamIDUser: Ptr, pvData: Ptr, cubData: i32, peChatEntryType: Ptr) -> i32;
        28 [plain] RequestLobbyData(steamIDLobby: u64) -> bool;
        29 [plain] SetLobbyGameServer(steamIDLobby: u64, unGameServerIP: u32, unGameServerPort: u16, steamIDGameServer: u64) -> ();
        30 [plain] GetLobbyGameServer(steamIDLobby: u64, punGameServerIP: Ptr, punGameServerPort: Ptr, psteamIDGameServer: Ptr) -> bool;
        31 [plain] SetLobbyMemberLimit(steamIDLobby: u64, cMaxMembers: i32) -> bool;
        32 [plain] GetLobbyMemberLimit(steamIDLobby: u64) -> i32;
        33 [plain] SetLobbyType(steamIDLobby: u64, eLobbyType: i32) -> bool;
        34 [plain] SetLobbyJoinable(steamIDLobby: u64, bLobbyJoinable: bool) -> bool;
        35 [sret] GetLobbyOwner(steamIDLobby: u64) -> u64;
        36 [plain] SetLobbyOwner(steamIDLobby: u64, steamIDNewOwner: u64) -> bool;
        37 [plain] SetLinkedLobby(steamIDLobby: u64, steamIDLobbyDependent: u64) -> bool;
    }

    isteammatchmakingservers002 "SteamMatchMakingServers002" {
        // ISteamMatchmakingServers
        0 [missing] RequestInternetServerList(iApp: u32, ppchFilters: Ptr, nFilters: u32, pRequestServersResponse: Ptr) -> Ptr;
        1 [missing] RequestLANServerList(iApp: u32, pRequestServersResponse: Ptr) -> Ptr;
        2 [missing] RequestFriendsServerList(iApp: u32, ppchFilters: Ptr, nFilters: u32, pRequestServersResponse: Ptr) -> Ptr;
        3 [missing] RequestFavoritesServerList(iApp: u32, ppchFilters: Ptr, nFilters: u32, pRequestServersResponse: Ptr) -> Ptr;
        4 [missing] RequestHistoryServerList(iApp: u32, ppchFilters: Ptr, nFilters: u32, pRequestServersResponse: Ptr) -> Ptr;
        5 [missing] RequestSpectatorServerList(iApp: u32, ppchFilters: Ptr, nFilters: u32, pRequestServersResponse: Ptr) -> Ptr;
        6 [plain] ReleaseRequest(hServerListRequest: Ptr) -> ();
        7 [plain] GetServerDetails(hRequest: Ptr, iServer: i32) -> Ptr;
        8 [plain] CancelQuery(hRequest: Ptr) -> ();
        9 [plain] RefreshQuery(hRequest: Ptr) -> ();
        10 [plain] IsRefreshing(hRequest: Ptr) -> bool;
        11 [plain] GetServerCount(hRequest: Ptr) -> i32;
        12 [plain] RefreshServer(hRequest: Ptr, iServer: i32) -> ();
        13 [missing] PingServer(unIP: u32, usPort: u16, pRequestServersResponse: Ptr) -> i32;
        14 [missing] PlayerDetails(unIP: u32, usPort: u16, pRequestServersResponse: Ptr) -> i32;
        15 [missing] ServerRules(unIP: u32, usPort: u16, pRequestServersResponse: Ptr) -> i32;
        16 [plain] CancelServerQuery(hServerQuery: i32) -> ();
    }

    isteamuserstats011 "STEAMUSERSTATS_INTERFACE_VERSION011" {
        // ISteamUserStats
        0 [plain] RequestCurrentStats() -> bool;
        2 [plain] GetStat_2(pchName: Ptr, pData: Ptr) -> bool;
        1 [plain] GetStat(pchName: Ptr, pData: Ptr) -> bool;
        4 [plain] SetStat_2(pchName: Ptr, fData: f32) -> bool;
        3 [plain] SetStat(pchName: Ptr, nData: i32) -> bool;
        5 [plain] UpdateAvgRateStat(pchName: Ptr, flCountThisSession: f32, dSessionLength: f64) -> bool;
        6 [plain] GetAchievement(pchName: Ptr, pbAchieved: Ptr) -> bool;
        7 [plain] SetAchievement(pchName: Ptr) -> bool;
        8 [plain] ClearAchievement(pchName: Ptr) -> bool;
        9 [plain] GetAchievementAndUnlockTime(pchName: Ptr, pbAchieved: Ptr, punUnlockTime: Ptr) -> bool;
        10 [plain] StoreStats() -> bool;
        11 [plain] GetAchievementIcon(pchName: Ptr) -> i32;
        12 [plain] GetAchievementDisplayAttribute(pchName: Ptr, pchKey: Ptr) -> Ptr;
        13 [plain] IndicateAchievementProgress(pchName: Ptr, nCurProgress: u32, nMaxProgress: u32) -> bool;
        14 [plain] GetNumAchievements() -> u32;
        15 [plain] GetAchievementName(iAchievement: u32) -> Ptr;
        16 [plain] RequestUserStats(steamIDUser: u64) -> u64;
        18 [plain] GetUserStat_2(steamIDUser: u64, pchName: Ptr, pData: Ptr) -> bool;
        17 [plain] GetUserStat(steamIDUser: u64, pchName: Ptr, pData: Ptr) -> bool;
        19 [plain] GetUserAchievement(steamIDUser: u64, pchName: Ptr, pbAchieved: Ptr) -> bool;
        20 [plain] GetUserAchievementAndUnlockTime(steamIDUser: u64, pchName: Ptr, pbAchieved: Ptr, punUnlockTime: Ptr) -> bool;
        21 [plain] ResetAllStats(bAchievementsToo: bool) -> bool;
        22 [plain] FindOrCreateLeaderboard(pchLeaderboardName: Ptr, eLeaderboardSortMethod: i32, eLeaderboardDisplayType: i32) -> u64;
        23 [plain] FindLeaderboard(pchLeaderboardName: Ptr) -> u64;
        24 [plain] GetLeaderboardName(hSteamLeaderboard: u64) -> Ptr;
        25 [plain] GetLeaderboardEntryCount(hSteamLeaderboard: u64) -> i32;
        26 [plain] GetLeaderboardSortMethod(hSteamLeaderboard: u64) -> i32;
        27 [plain] GetLeaderboardDisplayType(hSteamLeaderboard: u64) -> i32;
        28 [plain] DownloadLeaderboardEntries(hSteamLeaderboard: u64, eLeaderboardDataRequest: i32, nRangeStart: i32, nRangeEnd: i32) -> u64;
        29 [plain] DownloadLeaderboardEntriesForUsers(hSteamLeaderboard: u64, prgUsers: Ptr, cUsers: i32) -> u64;
        30 [manual user_stats_get_downloaded_leaderboard_entry] GetDownloadedLeaderboardEntry(hSteamLeaderboardEntries: u64, index: i32, pLeaderboardEntry: Ptr, pDetails: Ptr, cDetailsMax: i32) -> bool;
        31 [plain] UploadLeaderboardScore(hSteamLeaderboard: u64, eLeaderboardUploadScoreMethod: i32, nScore: i32, pScoreDetails: Ptr, cScoreDetailsCount: i32) -> u64;
        32 [plain] AttachLeaderboardUGC(hSteamLeaderboard: u64, hUGC: u64) -> u64;
        33 [plain] GetNumberOfCurrentPlayers() -> u64;
        34 [plain] RequestGlobalAchievementPercentages() -> u64;
        35 [plain] GetMostAchievedAchievementInfo(pchName: Ptr, unNameBufLen: u32, pflPercent: Ptr, pbAchieved: Ptr) -> i32;
        36 [plain] GetNextMostAchievedAchievementInfo(iIteratorPrevious: i32, pchName: Ptr, unNameBufLen: u32, pflPercent: Ptr, pbAchieved: Ptr) -> i32;
        37 [plain] GetAchievementAchievedPercent(pchName: Ptr, pflPercent: Ptr) -> bool;
        38 [plain] RequestGlobalStats(nHistoryDays: i32) -> u64;
        40 [plain] GetGlobalStat_2(pchStatName: Ptr, pData: Ptr) -> bool;
        39 [plain] GetGlobalStat(pchStatName: Ptr, pData: Ptr) -> bool;
        42 [plain] GetGlobalStatHistory_2(pchStatName: Ptr, pData: Ptr, cubData: u32) -> i32;
        41 [plain] GetGlobalStatHistory(pchStatName: Ptr, pData: Ptr, cubData: u32) -> i32;
    }

    isteamgameserverstats001 "SteamGameServerStats001" {
        // ISteamGameServerStats
        0 [plain] RequestUserStats(steamIDUser: u64) -> u64;
        2 [plain] GetUserStat_2(steamIDUser: u64, pchName: Ptr, pData: Ptr) -> bool;
        1 [plain] GetUserStat(steamIDUser: u64, pchName: Ptr, pData: Ptr) -> bool;
        3 [plain] GetUserAchievement(steamIDUser: u64, pchName: Ptr, pbAchieved: Ptr) -> bool;
        5 [plain] SetUserStat_2(steamIDUser: u64, pchName: Ptr, fData: f32) -> bool;
        4 [plain] SetUserStat(steamIDUser: u64, pchName: Ptr, nData: i32) -> bool;
        6 [plain] UpdateUserAvgRateStat(steamIDUser: u64, pchName: Ptr, flCountThisSession: f32, dSessionLength: f64) -> bool;
        7 [plain] SetUserAchievement(steamIDUser: u64, pchName: Ptr) -> bool;
        8 [plain] ClearUserAchievement(steamIDUser: u64, pchName: Ptr) -> bool;
        9 [plain] StoreUserStats(steamIDUser: u64) -> u64;
    }

    isteamapps007 "STEAMAPPS_INTERFACE_VERSION007" {
        // ISteamApps
        0 [plain] BIsSubscribed() -> bool;
        1 [plain] BIsLowViolence() -> bool;
        2 [plain] BIsCybercafe() -> bool;
        3 [plain] BIsVACBanned() -> bool;
        4 [plain] GetCurrentGameLanguage() -> Ptr;
        5 [plain] GetAvailableGameLanguages() -> Ptr;
        6 [plain] BIsSubscribedApp(appID: u32) -> bool;
        7 [plain] BIsDlcInstalled(appID: u32) -> bool;
        8 [plain] GetEarliestPurchaseUnixTime(nAppID: u32) -> u32;
        9 [plain] BIsSubscribedFromFreeWeekend() -> bool;
        10 [plain] GetDLCCount() -> i32;
        11 [plain] BGetDLCDataByIndex(iDLC: i32, pAppID: Ptr, pbAvailable: Ptr, pchName: Ptr, cchNameBufferSize: i32) -> bool;
        12 [plain] InstallDLC(nAppID: u32) -> ();
        13 [plain] UninstallDLC(nAppID: u32) -> ();
        14 [plain] RequestAppProofOfPurchaseKey(nAppID: u32) -> ();
        15 [plain] GetCurrentBetaName(pchName: Ptr, cchNameBufferSize: i32) -> bool;
        16 [plain] MarkContentCorrupt(bMissingFilesOnly: bool) -> bool;
        17 [plain] GetInstalledDepots(appID: u32, pvecDepots: Ptr, cMaxDepots: u32) -> u32;
        18 [manual apps_get_app_install_dir] GetAppInstallDir(appID: u32, pchFolder: Ptr, cchFolderBufferSize: u32) -> u32;
        19 [plain] BIsAppInstalled(appID: u32) -> bool;
        20 [sret] GetAppOwner() -> u64;
        21 [plain] GetLaunchQueryParam(pchKey: Ptr) -> Ptr;
        22 [plain] GetDlcDownloadProgress(nAppID: u32, punBytesDownloaded: Ptr, punBytesTotal: Ptr) -> bool;
        23 [plain] GetAppBuildId() -> i32;
    }

    isteamnetworking005 "SteamNetworking005" {
        // ISteamNetworking
        0 [plain] SendP2PPacket(steamIDRemote: u64, pubData: Ptr, cubData: u32, eP2PSendType: i32, nChannel: i32) -> bool;
        1 [plain] IsP2PPacketAvailable(pcubMsgSize: Ptr, nChannel: i32) -> bool;
        2 [plain] ReadP2PPacket(pubDest: Ptr, cubDest: u32, pcubMsgSize: Ptr, psteamIDRemote: Ptr, nChannel: i32) -> bool;
        3 [plain] AcceptP2PSessionWithUser(steamIDRemote: u64) -> bool;
        4 [plain] CloseP2PSessionWithUser(steamIDRemote: u64) -> bool;
        5 [plain] CloseP2PChannelWithUser(steamIDRemote: u64, nChannel: i32) -> bool;
        6 [plain] GetP2PSessionState(steamIDRemote: u64, pConnectionState: Ptr) -> bool;
        7 [plain] AllowP2PPacketRelay(bAllow: bool) -> bool;
        8 [plain] CreateListenSocket(nVirtualP2PPort: i32, nIP: u32, nPort: u16, bAllowUseOfPacketRelay: bool) -> u32;
        9 [plain] CreateP2PConnectionSocket(steamIDTarget: u64, nVirtualPort: i32, nTimeoutSec: i32, bAllowUseOfPacketRelay: bool) -> u32;
        10 [plain] CreateConnectionSocket(nIP: u32, nPort: u16, nTimeoutSec: i32) -> u32;
        11 [plain] DestroySocket(hSocket: u32, bNotifyRemoteEnd: bool) -> bool;
        12 [plain] DestroyListenSocket(hSocket: u32, bNotifyRemoteEnd: bool) -> bool;
        13 [plain] SendDataOnSocket(hSocket: u32, pubData: Ptr, cubData: u32, bReliable: bool) -> bool;
        14 [plain] IsDataAvailableOnSocket(hSocket: u32, pcubMsgSize: Ptr) -> bool;
        15 [plain] RetrieveDataFromSocket(hSocket: u32, pubDest: Ptr, cubDest: u32, pcubMsgSize: Ptr) -> bool;
        16 [plain] IsDataAvailable(hListenSocket: u32, pcubMsgSize: Ptr, phSocket: Ptr) -> bool;
        17 [plain] RetrieveData(hListenSocket: u32, pubDest: Ptr, cubDest: u32, pcubMsgSize: Ptr, phSocket: Ptr) -> bool;
        18 [plain] GetSocketInfo(hSocket: u32, pSteamIDRemote: Ptr, peSocketStatus: Ptr, punIPRemote: Ptr, punPortRemote: Ptr) -> bool;
        19 [plain] GetListenSocketInfo(hListenSocket: u32, pnIP: Ptr, pnPort: Ptr) -> bool;
        20 [plain] GetSocketConnectionType(hSocket: u32) -> i32;
        21 [plain] GetMaxPacketSize(hSocket: u32) -> i32;
    }

    isteamremotestorage012 "STEAMREMOTESTORAGE_INTERFACE_VERSION012" {
        // ISteamRemoteStorage
        0 [plain] FileWrite(pchFile: Ptr, pvData: Ptr, cubData: i32) -> bool;
        1 [plain] FileRead(pchFile: Ptr, pvData: Ptr, cubDataToRead: i32) -> i32;
        2 [plain] FileForget(pchFile: Ptr) -> bool;
        3 [plain] FileDelete(pchFile: Ptr) -> bool;
        4 [plain] FileShare(pchFile: Ptr) -> u64;
        5 [plain] SetSyncPlatforms(pchFile: Ptr, eRemoteStoragePlatform: i32) -> bool;
        6 [plain] FileWriteStreamOpen(pchFile: Ptr) -> u64;
        7 [plain] FileWriteStreamWriteChunk(writeHandle: u64, pvData: Ptr, cubData: i32) -> bool;
        8 [plain] FileWriteStreamClose(writeHandle: u64) -> bool;
        9 [plain] FileWriteStreamCancel(writeHandle: u64) -> bool;
        10 [plain] FileExists(pchFile: Ptr) -> bool;
        11 [plain] FilePersisted(pchFile: Ptr) -> bool;
        12 [plain] GetFileSize(pchFile: Ptr) -> i32;
        13 [plain] GetFileTimestamp(pchFile: Ptr) -> i64;
        14 [plain] GetSyncPlatforms(pchFile: Ptr) -> i32;
        15 [plain] GetFileCount() -> i32;
        16 [plain] GetFileNameAndSize(iFile: i32, pnFileSizeInBytes: Ptr) -> Ptr;
        17 [plain] GetQuota(pnTotalBytes: Ptr, puAvailableBytes: Ptr) -> bool;
        18 [plain] IsCloudEnabledForAccount() -> bool;
        19 [plain] IsCloudEnabledForApp() -> bool;
        20 [plain] SetCloudEnabledForApp(bEnabled: bool) -> ();
        21 [plain] UGCDownload(hContent: u64, unPriority: u32) -> u64;
        22 [plain] GetUGCDownloadProgress(hContent: u64, pnBytesDownloaded: Ptr, pnBytesExpected: Ptr) -> bool;
        23 [plain] GetUGCDetails(hContent: u64, pnAppID: Ptr, ppchName: Ptr, pnFileSizeInBytes: Ptr, pSteamIDOwner: Ptr) -> bool;
        24 [plain] UGCRead(hContent: u64, pvData: Ptr, cubDataToRead: i32, cOffset: u32, eAction: i32) -> i32;
        25 [plain] GetCachedUGCCount() -> i32;
        26 [plain] GetCachedUGCHandle(iCachedContent: i32) -> u64;
        27 [manual remote_storage_publish_workshop_file] PublishWorkshopFile(pchFile: Ptr, pchPreviewFile: Ptr, nConsumerAppId: u32, pchTitle: Ptr, pchDescription: Ptr, eVisibility: i32, pTags: Ptr, eWorkshopFileType: i32) -> u64;
        28 [plain] CreatePublishedFileUpdateRequest(unPublishedFileId: u64) -> u64;
        29 [manual remote_storage_update_published_file_file] UpdatePublishedFileFile(updateHandle: u64, pchFile: Ptr) -> bool;
        30 [manual remote_storage_update_published_file_preview_file] UpdatePublishedFilePreviewFile(updateHandle: u64, pchPreviewFile: Ptr) -> bool;
        31 [plain] UpdatePublishedFileTitle(updateHandle: u64, pchTitle: Ptr) -> bool;
        32 [plain] UpdatePublishedFileDescription(updateHandle: u64, pchDescription: Ptr) -> bool;
        33 [plain] UpdatePublishedFileVisibility(updateHandle: u64, eVisibility: i32) -> bool;
        34 [plain] UpdatePublishedFileTags(updateHandle: u64, pTags: Ptr) -> bool;
        35 [plain] CommitPublishedFileUpdate(updateHandle: u64) -> u64;
        36 [plain] GetPublishedFileDetails(unPublishedFileId: u64, unMaxSecondsOld: u32) -> u64;
        37 [plain] DeletePublishedFile(unPublishedFileId: u64) -> u64;
        38 [plain] EnumerateUserPublishedFiles(unStartIndex: u32) -> u64;
        39 [plain] SubscribePublishedFile(unPublishedFileId: u64) -> u64;
        40 [plain] EnumerateUserSubscribedFiles(unStartIndex: u32) -> u64;
        41 [plain] UnsubscribePublishedFile(unPublishedFileId: u64) -> u64;
        42 [plain] UpdatePublishedFileSetChangeDescription(updateHandle: u64, pchChangeDescription: Ptr) -> bool;
        43 [plain] GetPublishedItemVoteDetails(unPublishedFileId: u64) -> u64;
        44 [plain] UpdateUserPublishedItemVote(unPublishedFileId: u64, bVoteUp: bool) -> u64;
        45 [plain] GetUserPublishedItemVoteDetails(unPublishedFileId: u64) -> u64;
        46 [plain] EnumerateUserSharedWorkshopFiles(steamId: u64, unStartIndex: u32, pRequiredTags: Ptr, pExcludedTags: Ptr) -> u64;
        47 [manual remote_storage_publish_video] PublishVideo(eVideoProvider: i32, pchVideoAccount: Ptr, pchVideoIdentifier: Ptr, pchPreviewFile: Ptr, nConsumerAppId: u32, pchTitle: Ptr, pchDescription: Ptr, eVisibility: i32, pTags: Ptr) -> u64;
        48 [plain] SetUserPublishedFileAction(unPublishedFileId: u64, eAction: i32) -> u64;
        49 [plain] EnumeratePublishedFilesByUserAction(eAction: i32, unStartIndex: u32) -> u64;
        50 [plain] EnumeratePublishedWorkshopFiles(eEnumerationType: i32, unStartIndex: u32, unCount: u32, unDays: u32, pTags: Ptr, pUserTags: Ptr) -> u64;
        51 [manual remote_storage_ugc_download_to_location] UGCDownloadToLocation(hContent: u64, pchLocation: Ptr, unPriority: u32) -> u64;
    }

    isteamscreenshots002 "STEAMSCREENSHOTS_INTERFACE_VERSION002" {
        // ISteamScreenshots
        0 [plain] WriteScreenshot(pubRGB: Ptr, cubRGB: u32, nWidth: i32, nHeight: i32) -> u32;
        1 [manual screenshots_add_screenshot_to_library] AddScreenshotToLibrary(pchFilename: Ptr, pchThumbnailFilename: Ptr, nWidth: i32, nHeight: i32) -> u32;
        2 [plain] TriggerScreenshot() -> ();
        3 [plain] HookScreenshots(bHook: bool) -> ();
        4 [plain] SetLocation(hScreenshot: u32, pchLocation: Ptr) -> bool;
        5 [plain] TagUser(hScreenshot: u32, steamID: u64) -> bool;
        6 [plain] TagPublishedFile(hScreenshot: u32, unPublishedFileID: u64) -> bool;
    }

    isteamhttp002 "STEAMHTTP_INTERFACE_VERSION002" {
        // ISteamHTTP
        0 [plain] CreateHTTPRequest(eHTTPRequestMethod: i32, pchAbsoluteURL: Ptr) -> u32;
        1 [plain] SetHTTPRequestContextValue(hRequest: u32, ulContextValue: u64) -> bool;
        2 [plain] SetHTTPRequestNetworkActivityTimeout(hRequest: u32, unTimeoutSeconds: u32) -> bool;
        3 [plain] SetHTTPRequestHeaderValue(hRequest: u32, pchHeaderName: Ptr, pchHeaderValue: Ptr) -> bool;
        4 [plain] SetHTTPRequestGetOrPostParameter(hRequest: u32, pchParamName: Ptr, pchParamValue: Ptr) -> bool;
        5 [plain] SendHTTPRequest(hRequest: u32, pCallHandle: Ptr) -> bool;
        6 [plain] SendHTTPRequestAndStreamResponse(hRequest: u32, pCallHandle: Ptr) -> bool;
        7 [plain] DeferHTTPRequest(hRequest: u32) -> bool;
        8 [plain] PrioritizeHTTPRequest(hRequest: u32) -> bool;
        9 [plain] GetHTTPResponseHeaderSize(hRequest: u32, pchHeaderName: Ptr, unResponseHeaderSize: Ptr) -> bool;
        10 [plain] GetHTTPResponseHeaderValue(hRequest: u32, pchHeaderName: Ptr, pHeaderValueBuffer: Ptr, unBufferSize: u32) -> bool;
        11 [plain] GetHTTPResponseBodySize(hRequest: u32, unBodySize: Ptr) -> bool;
        12 [plain] GetHTTPResponseBodyData(hRequest: u32, pBodyDataBuffer: Ptr, unBufferSize: u32) -> bool;
        13 [plain] GetHTTPStreamingResponseBodyData(hRequest: u32, cOffset: u32, pBodyDataBuffer: Ptr, unBufferSize: u32) -> bool;
        14 [plain] ReleaseHTTPRequest(hRequest: u32) -> bool;
        15 [plain] GetHTTPDownloadProgressPct(hRequest: u32, pflPercentOut: Ptr) -> bool;
        16 [plain] SetHTTPRequestRawPostBody(hRequest: u32, pchContentType: Ptr, pubBody: Ptr, unBodyLen: u32) -> bool;
        17 [plain] CreateCookieContainer(bAllowResponsesToModify: bool) -> u32;
        18 [plain] ReleaseCookieContainer(hCookieContainer: u32) -> bool;
        19 [plain] SetCookie(hCookieContainer: u32, pchHost: Ptr, pchUrl: Ptr, pchCookie: Ptr) -> bool;
        20 [plain] SetHTTPRequestCookieContainer(hRequest: u32, hCookieContainer: u32) -> bool;
        21 [plain] SetHTTPRequestUserAgentInfo(hRequest: u32, pchUserAgentInfo: Ptr) -> bool;
        22 [plain] SetHTTPRequestRequiresVerifiedCertificate(hRequest: u32, bRequireVerifiedCertificate: bool) -> bool;
        23 [plain] SetHTTPRequestAbsoluteTimeoutMS(hRequest: u32, unMilliseconds: u32) -> bool;
        24 [plain] GetHTTPRequestWasTimedOut(hRequest: u32, pbWasTimedOut: Ptr) -> bool;
    }

    isteamunifiedmessages001 "STEAMUNIFIEDMESSAGES_INTERFACE_VERSION001" {
        // ISteamUnifiedMessages
        0 [plain] SendMethod(pchServiceMethod: Ptr, pRequestBuffer: Ptr, unRequestBufferSize: u32, unContext: u64) -> u64;
        1 [plain] GetMethodResponseInfo(hHandle: u64, punResponseSize: Ptr, peResult: Ptr) -> bool;
        2 [plain] GetMethodResponseData(hHandle: u64, pResponseBuffer: Ptr, unResponseBufferSize: u32, bAutoRelease: bool) -> bool;
        3 [plain] ReleaseMethod(hHandle: u64) -> bool;
        4 [plain] SendNotification(pchServiceNotification: Ptr, pNotificationBuffer: Ptr, unNotificationBufferSize: u32) -> bool;
    }

    isteamcontroller "STEAMCONTROLLER_INTERFACE_VERSION" {
        // ISteamController
        0 [manual controller_init] Init(pchAbsolutePathToControllerConfigVDF: Ptr) -> bool;
        1 [plain] Shutdown() -> bool;
        2 [plain] RunFrame() -> ();
        3 [plain] GetControllerState(unControllerIndex: u32, pState: Ptr) -> bool;
        4 [plain] TriggerHapticPulse(unControllerIndex: u32, eTargetPad: i32, usDurationMicroSec: u16) -> ();
        5 [plain] SetOverrideMode(pchMode: Ptr) -> ();
    }

    isteamugc003 "STEAMUGC_INTERFACE_VERSION003" {
        // ISteamUGC
        0 [plain] CreateQueryUserUGCRequest(unAccountID: u32, eListType: i32, eMatchingUGCType: i32, eSortOrder: i32, nCreatorAppID: u32, nConsumerAppID: u32, unPage: u32) -> u64;
        1 [plain] CreateQueryAllUGCRequest(eQueryType: i32, eMatchingeMatchingUGCTypeFileType: i32, nCreatorAppID: u32, nConsumerAppID: u32, unPage: u32) -> u64;
        2 [plain] SendQueryUGCRequest(handle: u64) -> u64;
        3 [manual ugc_get_query_ugc_result] GetQueryUGCResult(handle: u64, index: u32, pDetails: Ptr) -> bool;
        4 [plain] ReleaseQueryUGCRequest(handle: u64) -> bool;
        5 [plain] AddRequiredTag(handle: u64, pTagName: Ptr) -> bool;
        6 [plain] AddExcludedTag(handle: u64, pTagName: Ptr) -> bool;
        7 [plain] SetReturnLongDescription(handle: u64, bReturnLongDescription: bool) -> bool;
        8 [plain] SetReturnTotalOnly(handle: u64, bReturnTotalOnly: bool) -> bool;
        9 [plain] SetAllowCachedResponse(handle: u64, unMaxAgeSeconds: u32) -> bool;
        10 [plain] SetCloudFileNameFilter(handle: u64, pMatchCloudFileName: Ptr) -> bool;
        11 [plain] SetMatchAnyTag(handle: u64, bMatchAnyTag: bool) -> bool;
        12 [plain] SetSearchText(handle: u64, pSearchText: Ptr) -> bool;
        13 [plain] SetRankedByTrendDays(handle: u64, unDays: u32) -> bool;
        14 [plain] RequestUGCDetails(nPublishedFileID: u64, unMaxAgeSeconds: u32) -> u64;
        15 [plain] CreateItem(nConsumerAppId: u32, eFileType: i32) -> u64;
        16 [plain] StartItemUpdate(nConsumerAppId: u32, nPublishedFileID: u64) -> u64;
        17 [plain] SetItemTitle(handle: u64, pchTitle: Ptr) -> bool;
        18 [plain] SetItemDescription(handle: u64, pchDescription: Ptr) -> bool;
        19 [plain] SetItemVisibility(handle: u64, eVisibility: i32) -> bool;
        20 [plain] SetItemTags(updateHandle: u64, pTags: Ptr) -> bool;
        21 [manual ugc_set_item_content] SetItemContent(handle: u64, pszContentFolder: Ptr) -> bool;
        22 [manual ugc_set_item_preview] SetItemPreview(handle: u64, pszPreviewFile: Ptr) -> bool;
        23 [plain] SubmitItemUpdate(handle: u64, pchChangeNote: Ptr) -> u64;
        24 [plain] GetItemUpdateProgress(handle: u64, punBytesProcessed: Ptr, punBytesTotal: Ptr) -> i32;
        25 [plain] SubscribeItem(nPublishedFileID: u64) -> u64;
        26 [plain] UnsubscribeItem(nPublishedFileID: u64) -> u64;
        27 [plain] GetNumSubscribedItems() -> u32;
        28 [plain] GetSubscribedItems(pvecPublishedFileID: Ptr, cMaxEntries: u32) -> u32;
        29 [manual ugc_get_item_install_info] GetItemInstallInfo(nPublishedFileID: u64, punSizeOnDisk: Ptr, pchFolder: Ptr, cchFolderSize: u32, pbLegacyItem: Ptr) -> bool;
        30 [plain] GetItemUpdateInfo(nPublishedFileID: u64, pbNeedsUpdate: Ptr, pbIsDownloading: Ptr, punBytesDownloaded: Ptr, punBytesTotal: Ptr) -> bool;
    }

    isteamapplist001 "STEAMAPPLIST_INTERFACE_VERSION001" {
        // ISteamAppList
        0 [plain] GetNumInstalledApps() -> u32;
        1 [plain] GetInstalledApps(pvecAppID: Ptr, unMaxAppIDs: u32) -> u32;
        2 [plain] GetAppName(nAppID: u32, pchName: Ptr, cchNameMax: i32) -> i32;
        3 [manual app_list_get_app_install_dir] GetAppInstallDir(nAppID: u32, pchDirectory: Ptr, cchNameMax: i32) -> i32;
        4 [plain] GetAppBuildId(nAppID: u32) -> i32;
    }

    isteammusic001 "STEAMMUSIC_INTERFACE_VERSION001" {
        // ISteamMusic
        0 [plain] BIsEnabled() -> bool;
        1 [plain] BIsPlaying() -> bool;
        2 [plain] GetPlaybackStatus() -> i32;
        3 [plain] Play() -> ();
        4 [plain] Pause() -> ();
        5 [plain] PlayPrevious() -> ();
        6 [plain] PlayNext() -> ();
        7 [plain] SetVolume(flVolume: f32) -> ();
        8 [plain] GetVolume() -> f32;
    }

    isteammusicremote001 "STEAMMUSICREMOTE_INTERFACE_VERSION001" {
        // ISteamMusicRemote
        0 [plain] RegisterSteamMusicRemote(pchName: Ptr) -> bool;
        1 [plain] DeregisterSteamMusicRemote() -> bool;
        2 [plain] BIsCurrentMusicRemote() -> bool;
        3 [plain] BActivationSuccess(bValue: bool) -> bool;
        4 [plain] SetDisplayName(pchDisplayName: Ptr) -> bool;
        5 [plain] SetPNGIcon_64x64(pvBuffer: Ptr, cbBufferLength: u32) -> bool;
        6 [plain] EnablePlayPrevious(bValue: bool) -> bool;
        7 [plain] EnablePlayNext(bValue: bool) -> bool;
        8 [plain] EnableShuffled(bValue: bool) -> bool;
        9 [plain] EnableLooped(bValue: bool) -> bool;
        10 [plain] EnableQueue(bValue: bool) -> bool;
        11 [plain] EnablePlaylists(bValue: bool) -> bool;
        12 [plain] UpdatePlaybackStatus(nStatus: i32) -> bool;
        13 [plain] UpdateShuffled(bValue: bool) -> bool;
        14 [plain] UpdateLooped(bValue: bool) -> bool;
        15 [plain] UpdateVolume(flValue: f32) -> bool;
        16 [plain] CurrentEntryWillChange() -> bool;
        17 [plain] CurrentEntryIsAvailable(bAvailable: bool) -> bool;
        18 [plain] UpdateCurrentEntryText(pchText: Ptr) -> bool;
        19 [plain] UpdateCurrentEntryElapsedSeconds(nValue: i32) -> bool;
        20 [plain] UpdateCurrentEntryCoverArt(pvBuffer: Ptr, cbBufferLength: u32) -> bool;
        21 [plain] CurrentEntryDidChange() -> bool;
        22 [plain] QueueWillChange() -> bool;
        23 [plain] ResetQueueEntries() -> bool;
        24 [plain] SetQueueEntry(nID: i32, nPosition: i32, pchEntryText: Ptr) -> bool;
        25 [plain] SetCurrentQueueEntry(nID: i32) -> bool;
        26 [plain] QueueDidChange() -> bool;
        27 [plain] PlaylistWillChange() -> bool;
        28 [plain] ResetPlaylistEntries() -> bool;
        29 [plain] SetPlaylistEntry(nID: i32, nPosition: i32, pchEntryText: Ptr) -> bool;
        30 [plain] SetCurrentPlaylistEntry(nID: i32) -> bool;
        31 [plain] PlaylistDidChange() -> bool;
    }

    isteamhtmlsurface002 "STEAMHTMLSURFACE_INTERFACE_VERSION_002" {
        // ISteamHTMLSurface
        0 [missing] Destructor() -> ();
        2 [plain] Init() -> bool;
        3 [plain] Shutdown() -> bool;
        4 [plain] CreateBrowser(pchUserAgent: Ptr, pchUserCSS: Ptr) -> u64;
        5 [plain] RemoveBrowser(unBrowserHandle: u32) -> ();
        6 [plain] LoadURL(unBrowserHandle: u32, pchURL: Ptr, pchPostData: Ptr) -> ();
        7 [plain] SetSize(unBrowserHandle: u32, unWidth: u32, unHeight: u32) -> ();
        8 [plain] StopLoad(unBrowserHandle: u32) -> ();
        9 [plain] Reload(unBrowserHandle: u32) -> ();
        10 [plain] GoBack(unBrowserHandle: u32) -> ();
        11 [plain] GoForward(unBrowserHandle: u32) -> ();
        12 [plain] AddHeader(unBrowserHandle: u32, pchKey: Ptr, pchValue: Ptr) -> ();
        13 [plain] ExecuteJavascript(unBrowserHandle: u32, pchScript: Ptr) -> ();
        14 [plain] MouseUp(unBrowserHandle: u32, eMouseButton: i32) -> ();
        15 [plain] MouseDown(unBrowserHandle: u32, eMouseButton: i32) -> ();
        16 [plain] MouseDoubleClick(unBrowserHandle: u32, eMouseButton: i32) -> ();
        17 [plain] MouseMove(unBrowserHandle: u32, x: i32, y: i32) -> ();
        18 [plain] MouseWheel(unBrowserHandle: u32, nDelta: i32) -> ();
        19 [plain] KeyDown(unBrowserHandle: u32, nNativeKeyCode: u32, eHTMLKeyModifiers: i32) -> ();
        20 [plain] KeyUp(unBrowserHandle: u32, nNativeKeyCode: u32, eHTMLKeyModifiers: i32) -> ();
        21 [plain] KeyChar(unBrowserHandle: u32, cUnicodeChar: u32, eHTMLKeyModifiers: i32) -> ();
        22 [plain] SetHorizontalScroll(unBrowserHandle: u32, nAbsolutePixelScroll: u32) -> ();
        23 [plain] SetVerticalScroll(unBrowserHandle: u32, nAbsolutePixelScroll: u32) -> ();
        24 [plain] SetKeyFocus(unBrowserHandle: u32, bHasKeyFocus: bool) -> ();
        25 [plain] ViewSource(unBrowserHandle: u32) -> ();
        26 [plain] CopyToClipboard(unBrowserHandle: u32) -> ();
        27 [plain] PasteFromClipboard(unBrowserHandle: u32) -> ();
        28 [plain] Find(unBrowserHandle: u32, pchSearchStr: Ptr, bCurrentlyInFind: bool, bReverse: bool) -> ();
        29 [plain] StopFind(unBrowserHandle: u32) -> ();
        30 [plain] GetLinkAtPosition(unBrowserHandle: u32, x: i32, y: i32) -> ();
        31 [plain] SetCookie(pchHostname: Ptr, pchKey: Ptr, pchValue: Ptr, pchPath: Ptr, nExpires: u32, bSecure: bool, bHTTPOnly: bool) -> ();
        32 [plain] SetPageScaleFactor(unBrowserHandle: u32, flZoom: f32, nPointX: i32, nPointY: i32) -> ();
        33 [plain] AllowStartRequest(unBrowserHandle: u32, bAllowed: bool) -> ();
        34 [plain] JSDialogResponse(unBrowserHandle: u32, bResult: bool) -> ();
        35 [plain] FileLoadDialogResponse(unBrowserHandle: u32, pchSelectedFiles: Ptr) -> ();
    }

    isteaminventory001 "STEAMINVENTORY_INTERFACE_V001" {
        // ISteamInventory
        0 [plain] GetResultStatus(resultHandle: i32) -> i32;
        1 [plain] GetResultItems(resultHandle: i32, pOutItemsArray: Ptr, punOutItemsArraySize: Ptr) -> bool;
        2 [plain] GetResultTimestamp(resultHandle: i32) -> u32;
        3 [plain] CheckResultSteamID(resultHandle: i32, steamIDExpected: u64) -> bool;
        4 [plain] DestroyResult(resultHandle: i32) -> ();
        5 [plain] GetAllItems(pResultHandle: Ptr) -> bool;
        6 [plain] GetItemsByID(pResultHandle: Ptr, pInstanceIDs: Ptr, unCountInstanceIDs: u32) -> bool;
        7 [plain] SerializeResult(resultHandle: i32, pOutBuffer: Ptr, punOutBufferSize: Ptr) -> bool;
        8 [plain] DeserializeResult(pOutResultHandle: Ptr, pBuffer: Ptr, unBufferSize: u32, bRESERVED_MUST_BE_FALSE: bool) -> bool;
        9 [plain] GenerateItems(pResultHandle: Ptr, pArrayItemDefs: Ptr, punArrayQuantity: Ptr, unArrayLength: u32) -> bool;
        10 [plain] GrantPromoItems(pResultHandle: Ptr) -> bool;
        11 [plain] AddPromoItem(pResultHandle: Ptr, itemDef: i32) -> bool;
        12 [plain] AddPromoItems(pResultHandle: Ptr, pArrayItemDefs: Ptr, unArrayLength: u32) -> bool;
        13 [plain] ConsumeItem(pResultHandle: Ptr, itemConsume: u64, unQuantity: u32) -> bool;
        14 [plain] ExchangeItems(pResultHandle: Ptr, pArrayGenerate: Ptr, punArrayGenerateQuantity: Ptr, unArrayGenerateLength: u32, pArrayDestroy: Ptr, punArrayDestroyQuantity: Ptr, unArrayDestroyLength: u32) -> bool;
        15 [plain] TransferItemQuantity(pResultHandle: Ptr, itemIdSource: u64, unQuantity: u32, itemIdDest: u64) -> bool;
        16 [plain] SendItemDropHeartbeat() -> ();
        17 [plain] TriggerItemDrop(pResultHandle: Ptr, dropListDefinition: i32) -> bool;
        18 [plain] TradeItems(pResultHandle: Ptr, steamIDTradePartner: u64, pArrayGive: Ptr, pArrayGiveQuantity: Ptr, nArrayGiveLength: u32, pArrayGet: Ptr, pArrayGetQuantity: Ptr, nArrayGetLength: u32) -> bool;
        19 [plain] LoadItemDefinitions() -> bool;
        20 [plain] GetItemDefinitionIDs(pItemDefIDs: Ptr, punItemDefIDsArraySize: Ptr) -> bool;
        21 [plain] GetItemDefinitionProperty(iDefinition: i32, pchPropertyName: Ptr, pchValueBuffer: Ptr, punValueBufferSize: Ptr) -> bool;
    }

    isteamvideo001 "STEAMVIDEO_INTERFACE_V001" {
        // ISteamVideo
        0 [plain] GetVideoURL(unVideoAppID: u32) -> ();
    }
}
