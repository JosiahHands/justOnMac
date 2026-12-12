//! Tests for windows/steam.rs, the steamclient64.dll that passes the game's
//! Steam calls to Mac Steam. Most call fake Mac Steam objects through the
//! Windows methods, the way the game does. One talks to the real Mac Steam, so
//! it's ignored unless run with --ignored.

#![cfg(target_arch = "x86_64")]

use std::ffi::{CStr, c_char, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use just_on_mac::windows::steam::{
    self, Field, MAC_PACK, RegistryData, STEAMCLIENT64, WINDOWS_PACK, bridge, callback_sizes,
    callback_to_windows, convert, layout, registry_for,
};

type Ptr = *mut c_void;

/// Set when a fake object's method is called that the test didn't expect.
static WRONG_METHOD: AtomicBool = AtomicBool::new(false);

extern "C" fn wrong_method() -> u64 {
    WRONG_METHOD.store(true, Ordering::SeqCst);
    0
}

/// A fake Mac C++ object with `count` methods. `methods` puts functions in
/// some of the places.
fn fake_object(count: usize, methods: &[(usize, *const ())]) -> Ptr {
    let mut vtable = vec![wrong_method as *const () as usize; count];
    for &(slot, method) in methods {
        vtable[slot] = method as usize;
    }
    let vtable = Box::leak(vtable.into_boxed_slice());
    Box::leak(Box::new(vtable.as_ptr())) as *mut *const usize as Ptr
}

/// Windows method `slot` of a bridged object, as this function type.
unsafe fn windows_method<F: Copy>(object: Ptr, slot: usize) -> F {
    assert_eq!(size_of::<F>(), size_of::<usize>());
    unsafe {
        let vtable = *(object as *const *const usize);
        std::mem::transmute_copy(&*vtable.add(slot))
    }
}

// ---------------------------------------------------------------------------
// Interfaces

static GAME_CONNECTION: Mutex<Option<(u64, u32, u16, bool)>> = Mutex::new(None);

extern "C" fn user_logged_on(_this: Ptr) -> bool {
    true
}

extern "C" fn user_steam_id(_this: Ptr) -> u64 {
    76561197960287930
}

extern "C" fn user_initiate_game_connection(
    _this: Ptr,
    _blob: Ptr,
    _size: i32,
    server: u64,
    ip: u32,
    port: u16,
    secure: bool,
) -> i32 {
    *GAME_CONNECTION.lock().unwrap() = Some((server, ip, port, secure));
    77
}

fn fake_user() -> Ptr {
    fake_object(
        25,
        &[
            (1, user_logged_on as *const ()),
            (2, user_steam_id as *const ()),
            (3, user_initiate_game_connection as *const ()),
        ],
    )
}

#[test]
fn user_methods_reach_mac_steam() {
    let user = bridge(fake_user(), "SteamUser018");
    assert!(!user.is_null());
    unsafe {
        let logged_on: extern "win64" fn(Ptr) -> bool = windows_method(user, 1);
        assert!(logged_on(user));

        // Windows returns the CSteamID through a pointer after `this`.
        let steam_id: extern "win64" fn(Ptr, *mut u64) -> *mut u64 = windows_method(user, 2);
        let mut id = 0;
        assert_eq!(steam_id(user, &mut id), &mut id as *mut u64);
        assert_eq!(id, 76561197960287930);
        // CSteamID is packed to 1 byte, so the game's buffer may not be
        // aligned.
        let mut buffer = [0u8; 9];
        let unaligned = buffer.as_mut_ptr().wrapping_add(1).cast::<u64>();
        assert_eq!(steam_id(user, unaligned), unaligned);
        assert_eq!(buffer[1..], 76561197960287930u64.to_le_bytes());

        // The port and `secure` come with junk above them, as Windows code
        // can leave. They're on the stack, after the four register arguments.
        type Connect = extern "win64" fn(Ptr, Ptr, i32, u64, u32, u64, u64) -> i32;
        let connect: Connect = windows_method(user, 3);
        let junk = 0x5a5a_5a5a_5a5a_0000;
        assert_eq!(
            connect(user, null_mut(), 0, 99, 0x7f00_0001, junk | 27015, junk | 1),
            77
        );
        assert_eq!(
            *GAME_CONNECTION.lock().unwrap(),
            Some((99, 0x7f00_0001, 27015, true))
        );
        connect(user, null_mut(), 0, 99, 1, junk | 1, junk);
        assert_eq!(*GAME_CONNECTION.lock().unwrap(), Some((99, 1, 1, false)));
    }
    assert!(!WRONG_METHOD.load(Ordering::SeqCst));
}

#[test]
fn the_same_object_gets_the_same_bridge() {
    let mac = fake_user();
    assert_eq!(bridge(mac, "SteamUser018"), bridge(mac, "SteamUser018"));
    assert_ne!(
        bridge(mac, "SteamUser018"),
        bridge(fake_user(), "SteamUser018")
    );
    assert!(bridge(mac, "SteamUser999").is_null());
    assert!(bridge(null_mut(), "SteamUser018").is_null());
}

extern "C" fn stats_get_stat_int(_this: Ptr, _name: *const c_char, data: *mut i32) -> bool {
    unsafe { *data = 5 };
    true
}

extern "C" fn stats_get_stat_float(_this: Ptr, _name: *const c_char, data: *mut f32) -> bool {
    unsafe { *data = 2.5 };
    true
}

static AVERAGE: Mutex<Option<(f32, f64)>> = Mutex::new(None);

extern "C" fn stats_update_avg_rate_stat(
    _this: Ptr,
    _name: *const c_char,
    count: f32,
    length: f64,
) -> bool {
    *AVERAGE.lock().unwrap() = Some((count, length));
    true
}

#[test]
fn overloaded_methods_are_in_microsofts_order() {
    // The headers declare GetStat(int32 *) first, then GetStat(float *).
    // Microsoft's compiler puts them the other way around.
    let mac = fake_object(
        43,
        &[
            (1, stats_get_stat_int as *const ()),
            (2, stats_get_stat_float as *const ()),
            (5, stats_update_avg_rate_stat as *const ()),
        ],
    );
    let stats = bridge(mac, "STEAMUSERSTATS_INTERFACE_VERSION011");
    unsafe {
        let get_float: extern "win64" fn(Ptr, *const c_char, *mut f32) -> bool =
            windows_method(stats, 1);
        let mut float = 0.0;
        assert!(get_float(stats, c"kills".as_ptr(), &mut float));
        assert_eq!(float, 2.5);

        let get_int: extern "win64" fn(Ptr, *const c_char, *mut i32) -> bool =
            windows_method(stats, 2);
        let mut int = 0;
        assert!(get_int(stats, c"kills".as_ptr(), &mut int));
        assert_eq!(int, 5);

        // Windows passes floats by place, macOS in order.
        type Update = extern "win64" fn(Ptr, *const c_char, f32, f64) -> bool;
        let update: Update = windows_method(stats, 5);
        assert!(update(stats, c"rate".as_ptr(), 1.5, 60.25));
        assert_eq!(*AVERAGE.lock().unwrap(), Some((1.5, 60.25)));
    }
    assert!(!WRONG_METHOD.load(Ordering::SeqCst));
}

extern "C" fn html_init(_this: Ptr) -> bool {
    true
}

#[test]
fn a_virtual_destructor_takes_two_places_on_macos() {
    let mac = fake_object(36, &[(2, html_init as *const ())]);
    let html = bridge(mac, "STEAMHTMLSURFACE_INTERFACE_VERSION_002");
    unsafe {
        let init: extern "win64" fn(Ptr) -> bool = windows_method(html, 1);
        assert!(init(html));
    }
    assert!(!WRONG_METHOD.load(Ordering::SeqCst));
}

static FAKE_USER: Mutex<usize> = Mutex::new(0);

extern "C" fn client_get_user(_this: Ptr, _user: i32, _pipe: i32, version: *const c_char) -> Ptr {
    assert_eq!(unsafe { CStr::from_ptr(version) }, c"SteamUser018");
    *FAKE_USER.lock().unwrap() as Ptr
}

#[test]
fn interfaces_from_the_client_are_bridged() {
    let mac_user = fake_user();
    *FAKE_USER.lock().unwrap() = mac_user as usize;
    let client = bridge(
        fake_object(36, &[(5, client_get_user as *const ())]),
        "SteamClient017",
    );
    unsafe {
        type GetUser = extern "win64" fn(Ptr, i32, i32, *const c_char) -> Ptr;
        let get_user: GetUser = windows_method(client, 5);
        let user = get_user(client, 1, 1, c"SteamUser018".as_ptr());
        assert_eq!(user, bridge(mac_user, "SteamUser018"));
        let logged_on: extern "win64" fn(Ptr) -> bool = windows_method(user, 1);
        assert!(logged_on(user));
    }
}

extern "C" fn utils_get_api_call_result(
    _this: Ptr,
    call: u64,
    data: *mut u8,
    size: i32,
    id: i32,
    failed: *mut bool,
) -> bool {
    // LobbyCreated_t: EResult, then the lobby's CSteamID 4 bytes later.
    assert_eq!((call, size, id), (123, 12, 513));
    let mac = unsafe { std::slice::from_raw_parts_mut(data, 12) };
    mac[..4].copy_from_slice(&1u32.to_le_bytes());
    mac[4..].copy_from_slice(&0x0110_0000_1234_5678u64.to_le_bytes());
    unsafe { *failed = false };
    true
}

#[test]
fn api_call_results_get_windows_packing() {
    let utils = bridge(
        fake_object(25, &[(13, utils_get_api_call_result as *const ())]),
        "SteamUtils007",
    );
    unsafe {
        type Get = extern "win64" fn(Ptr, u64, *mut u8, i32, i32, *mut bool) -> bool;
        let get: Get = windows_method(utils, 13);
        let mut windows = [0xffu8; 16];
        let mut failed = true;
        assert!(get(utils, 123, windows.as_mut_ptr(), 16, 513, &mut failed));
        assert!(!failed);
        assert_eq!(windows[..4], 1u32.to_le_bytes());
        assert_eq!(windows[4..8], [0; 4]);
        assert_eq!(windows[8..], 0x0110_0000_1234_5678u64.to_le_bytes());
    }
}

// ---------------------------------------------------------------------------
// Struct layouts

#[test]
fn layouts_match_valves_packing_check() {
    // Valve's ValvePackingSentinel_t: 24 bytes on macOS, 32 on Windows.
    let sentinel = [
        Field::Scalar(4),
        Field::Scalar(8),
        Field::Scalar(2),
        Field::Scalar(8),
    ];
    assert_eq!(layout(&sentinel, MAC_PACK), (vec![0, 4, 12, 16], 24, 4));
    assert_eq!(layout(&sentinel, WINDOWS_PACK), (vec![0, 8, 16, 24], 32, 8));
}

#[test]
fn callback_sizes_match_the_sdk() {
    assert_eq!(callback_sizes(304), Some((12, 16))); // PersonaStateChange_t
    assert_eq!(callback_sizes(1101), Some((20, 24))); // UserStatsReceived_t
    assert_eq!(callback_sizes(1106), Some((28, 32))); // LeaderboardScoreUploaded_t
    assert_eq!(callback_sizes(3402), Some((9768, 9784))); // SteamUGCRequestUGCDetailsResult_t
    assert_eq!(callback_sizes(331), None); // GameOverlayActivated_t is the same
}

#[test]
fn only_callbacks_that_differ_are_listed() {
    for id in 0..10_000 {
        if let Some((mac, windows)) = callback_sizes(id) {
            assert_ne!(mac, windows, "callback {id}");
        }
    }
    // CSteamID is packed to 1 byte, so these are the same on both.
    for id in [
        143,  // ValidateAuthTicketResponse_t
        203,  // GSClientKick_t
        1203, // P2PSessionConnectFail_t
        1800, // GSStatsReceived_t
    ] {
        assert_eq!(callback_sizes(id), None, "callback {id}");
    }
}

#[test]
fn callbacks_move_to_windows_places() {
    // UserStatsReceived_t: game ID, EResult, then the user's CSteamID, which
    // isn't aligned.
    let mut mac = Vec::new();
    mac.extend(225540u64.to_le_bytes());
    mac.extend(1u32.to_le_bytes());
    mac.extend(76561197960287930u64.to_le_bytes());
    let windows = callback_to_windows(1101, &mac).unwrap();
    assert_eq!(windows.len(), 24);
    assert_eq!(windows[..8], 225540u64.to_le_bytes());
    assert_eq!(windows[8..12], 1u32.to_le_bytes());
    assert_eq!(windows[12..20], 76561197960287930u64.to_le_bytes());
    assert_eq!(windows[20..], [0; 4]);

    // A newer Steam can send more than the game knows about.
    mac.extend([9; 8]);
    assert_eq!(callback_to_windows(1101, &mac).unwrap(), windows);

    assert_eq!(callback_to_windows(331, &[1]), None);
}

#[test]
fn nested_structs_are_converted() {
    // SteamUGCRequestUGCDetailsResult_t: SteamUGCDetails_t, then a bool.
    let mut details = details_prefix();
    details.push(Field::Scalar(8)); // m_hFile
    let (mac_file, windows_file) = (
        layout(&details, MAC_PACK).0[16],
        layout(&details, WINDOWS_PACK).0[16],
    );
    assert_eq!((mac_file, windows_file), (9208, 9216));

    let mut mac = vec![0u8; 9768];
    mac[..8].copy_from_slice(&42u64.to_le_bytes());
    mac[mac_file..mac_file + 8].copy_from_slice(&7u64.to_le_bytes());
    mac[9764] = 1; // m_bCachedData
    let windows = callback_to_windows(3402, &mac).unwrap();
    assert_eq!(windows.len(), 9784);
    assert_eq!(windows[..8], 42u64.to_le_bytes());
    assert_eq!(windows[windows_file..windows_file + 8], 7u64.to_le_bytes());
    assert_eq!(windows[9776], 1);
}

/// SteamUGCDetails_t's fields before m_hFile.
fn details_prefix() -> Vec<Field> {
    use Field::{Array, Scalar};
    vec![
        Scalar(8),
        Scalar(4),
        Scalar(4),
        Scalar(4),
        Scalar(4),
        Array(1, 129),
        Array(1, 8000),
        Scalar(8),
        Scalar(4),
        Scalar(4),
        Scalar(4),
        Scalar(4),
        Scalar(1),
        Scalar(1),
        Scalar(1),
        Array(1, 1025),
    ]
}

#[test]
fn converting_back_and_forth_keeps_the_fields() {
    let fields = [Field::Scalar(4), Field::Scalar(8), Field::Scalar(1)];
    let mac: Vec<u8> = (1..=13).collect();
    let mut windows = vec![0; 24];
    convert(&fields, &mac, MAC_PACK, &mut windows, WINDOWS_PACK);
    let mut back = vec![0; 16];
    convert(&fields, &windows, WINDOWS_PACK, &mut back, MAC_PACK);
    assert_eq!(back[..13], mac[..]);
    assert_eq!(back[13..], [0; 3]);
}

// ---------------------------------------------------------------------------
// Exports and the registry

#[test]
fn exports_what_steam_api64_looks_up() {
    let exports = steam::exports();
    for name in [
        "CreateInterface",
        "Steam_BGetCallback",
        "Steam_FreeLastCallback",
        "Steam_GetAPICallResult",
        "Breakpad_SteamMiniDumpInit",
        "Breakpad_SteamSetAppID",
        "Breakpad_SteamSetSteamID",
        "Breakpad_SteamWriteMiniDumpSetComment",
        "Breakpad_SteamWriteMiniDumpUsingExceptionInfoWithBuildId",
    ] {
        let export = exports.iter().find(|e| e.name == name).expect(name);
        assert_eq!(export.dll, "steamclient64.dll");
        assert_ne!(export.address, 0);
    }
    let known = exports
        .iter()
        .find(|e| e.name == "Steam_IsKnownInterface")
        .unwrap();
    let known: extern "win64" fn(*const c_char) -> bool =
        unsafe { std::mem::transmute(known.address) };
    assert!(known(c"SteamClient017".as_ptr()));
    assert!(known(c"STEAMAPPS_INTERFACE_VERSION007".as_ptr()));
    assert!(!known(c"SteamClient099".as_ptr()));
}

/// A folder like Mac Steam's, whose registry.vdf has this process ID.
fn steam_folder(name: &str, pid: u32) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("steam-{name}"));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let vdf = format!(
        "\"Registry\"\n{{\n\t\"HKLM\"\n\t{{\n\t\t\"Software\"\n\t\t{{\n\t\t\t\"Valve\"\n\t\t\t{{\n\
         \t\t\t\t\"Steam\"\n\t\t\t\t{{\n\t\t\t\t\t\"SteamPID\"\t\t\"{pid}\"\n\t\t\t\t}}\n\t\t\t}}\n\
         \t\t}}\n\t}}\n}}\n"
    );
    fs::write(folder.join("registry.vdf"), vdf).unwrap();
    folder
}

fn registry_value(folder: &Path, name: &str) -> RegistryData {
    let active = r"HKEY_CURRENT_USER\Software\Valve\Steam\ActiveProcess";
    registry_for(folder)
        .into_iter()
        .find(|value| value.key == active && value.name == name)
        .expect(name)
        .data
}

#[test]
fn the_registry_points_to_steamclient64() {
    let folder = steam_folder("open", std::process::id());
    assert_eq!(
        registry_value(&folder, "SteamClientDll64"),
        RegistryData::Text(STEAMCLIENT64.into())
    );
    assert_eq!(
        STEAMCLIENT64,
        r"C:\Program Files (x86)\Steam\steamclient64.dll"
    );
    // This test stands in for Steam.
    assert_eq!(
        registry_value(&folder, "pid"),
        RegistryData::Number(std::process::id())
    );
}

#[test]
fn the_registry_has_no_pid_when_steam_is_closed() {
    let mut child = Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let folder = steam_folder("closed", pid);
    assert_eq!(registry_value(&folder, "pid"), RegistryData::Number(0));
    let _ = fs::remove_file(folder.join("registry.vdf"));
    assert_eq!(registry_value(&folder, "pid"), RegistryData::Number(0));
}

// ---------------------------------------------------------------------------
// The real Mac Steam

/// Calls Mac Steam through steamclient64.dll's exports, like steam_api64.dll
/// does. Needs Mac Steam open and signed in to an account that owns Just
/// Cause 3. Steam shows the game as playing for a moment.
#[test]
#[ignore]
fn real_steam_says_the_game_is_owned() {
    let home = std::env::var_os("HOME").unwrap();
    let steam_folder = Path::new(&home).join("Library/Application Support/Steam");
    if registry_value(&steam_folder, "pid") == RegistryData::Number(0) {
        eprintln!("Skipped: Steam isn't open.");
        return;
    }
    // SAFETY: nothing else in this test binary reads these.
    unsafe {
        std::env::set_var("SteamAppId", "225540");
        std::env::set_var("SteamGameId", "225540");
    }
    let exports = steam::exports();
    let export = |name: &str| exports.iter().find(|e| e.name == name).unwrap().address;
    unsafe {
        type Create = extern "win64" fn(*const c_char, *mut i32) -> Ptr;
        let create: Create = std::mem::transmute(export("CreateInterface"));
        let client = create(c"SteamClient017".as_ptr(), null_mut());
        assert!(
            !client.is_null(),
            "Mac Steam's steamclient.dylib didn't load"
        );

        let create_pipe: extern "win64" fn(Ptr) -> i32 = windows_method(client, 0);
        let pipe = create_pipe(client);
        assert_ne!(pipe, 0);
        let connect: extern "win64" fn(Ptr, i32) -> i32 = windows_method(client, 2);
        let user = connect(client, pipe);
        if user == 0 {
            eprintln!("Skipped: Steam isn't signed in.");
            return;
        }

        type Get = extern "win64" fn(Ptr, i32, i32, *const c_char) -> Ptr;
        let get_user: Get = windows_method(client, 5);
        let steam_user = get_user(client, user, pipe, c"SteamUser018".as_ptr());
        let logged_on: extern "win64" fn(Ptr) -> bool = windows_method(steam_user, 1);
        assert!(logged_on(steam_user));
        let steam_id: extern "win64" fn(Ptr, *mut u64) -> *mut u64 = windows_method(steam_user, 2);
        let mut id = 0;
        steam_id(steam_user, &mut id);
        assert_eq!(
            id >> 56,
            1,
            "not an account on Steam's public universe: {id:#x}"
        );

        let get_utils: extern "win64" fn(Ptr, i32, *const c_char) -> Ptr =
            windows_method(client, 9);
        let utils = get_utils(client, pipe, c"SteamUtils007".as_ptr());
        let app_id: extern "win64" fn(Ptr) -> u32 = windows_method(utils, 9);
        assert_eq!(app_id(utils), 225540);

        let get_apps: Get = windows_method(client, 15);
        let apps = get_apps(
            client,
            user,
            pipe,
            c"STEAMAPPS_INTERFACE_VERSION007".as_ptr(),
        );
        let subscribed: extern "win64" fn(Ptr) -> bool = windows_method(apps, 0);
        assert!(
            subscribed(apps),
            "Steam says this account doesn't own the game"
        );
        let subscribed_app: extern "win64" fn(Ptr, u32) -> bool = windows_method(apps, 6);
        assert!(subscribed_app(apps, 225540));

        // Asks for the stats, and waits for UserStatsReceived_t, which has a
        // different layout on Windows.
        let get_stats: Get = windows_method(client, 13);
        let stats = get_stats(
            client,
            user,
            pipe,
            c"STEAMUSERSTATS_INTERFACE_VERSION011".as_ptr(),
        );
        let request: extern "win64" fn(Ptr) -> bool = windows_method(stats, 0);
        assert!(request(stats));

        #[repr(C)]
        struct CallbackMsg {
            user: i32,
            id: i32,
            data: *mut u8,
            size: i32,
        }
        type GetCallback = extern "win64" fn(i32, *mut CallbackMsg, *mut i32) -> bool;
        let get_callback: GetCallback = std::mem::transmute(export("Steam_BGetCallback"));
        let free_callback: extern "win64" fn(i32) -> bool =
            std::mem::transmute(export("Steam_FreeLastCallback"));
        let mut received = None;
        for _ in 0..1000 {
            let mut msg = CallbackMsg {
                user: 0,
                id: 0,
                data: null_mut(),
                size: 0,
            };
            let mut call = 0;
            while get_callback(pipe, &mut msg, &mut call) {
                if msg.id == 1101 {
                    let data = std::slice::from_raw_parts(msg.data, msg.size as usize);
                    received = Some(data.to_vec());
                }
                free_callback(pipe);
            }
            if received.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let received = received.expect("no UserStatsReceived_t");
        assert_eq!(received.len(), 24);
        assert_eq!(received[..8], 225540u64.to_le_bytes());
        assert_eq!(received[16..], id.to_le_bytes());

        let release_user: extern "win64" fn(Ptr, i32, i32) = windows_method(client, 4);
        release_user(client, pipe, user);
        let release_pipe: extern "win64" fn(Ptr, i32) -> bool = windows_method(client, 1);
        assert!(release_pipe(client, pipe));
    }
}
