//! Tests for windows/user32.rs. AppKit only works on the main thread, so
//! this file runs its own tests there instead of using Rust's test runner.
//! They only build for Intel, like the code they test:
//! `cargo test --target x86_64-apple-darwin --test user32 [name]`.
//!
//! The game's functions are found through `exports()`, as the loader finds
//! them. A few tests show a small window for a moment.

#[cfg(not(target_arch = "x86_64"))]
fn main() {}

#[cfg(target_arch = "x86_64")]
fn main() {
    tests::run();
}

#[cfg(target_arch = "x86_64")]
mod tests {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::mem::{size_of, transmute_copy};
    use std::panic::{self, AssertUnwindSafe};
    use std::ptr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use just_on_mac::objc::{Id, autoreleasepool, class, string, to_string};
    use just_on_mac::send;
    use just_on_mac::windows::d3d11::WindowTarget;
    use just_on_mac::windows::user32::{self, *};

    // ---- The test runner ----

    pub fn run() {
        use_thread_ids(test_thread_id);
        let filter = std::env::args()
            .skip(1)
            .find(|argument| !argument.starts_with('-'));
        let tests: &[(&str, fn())] = &[
            (
                "exports_cover_the_games_imports",
                exports_cover_the_games_imports,
            ),
            ("keys_map_to_windows_keys", keys_map_to_windows_keys),
            ("guids_read_and_write", guids_read_and_write),
            ("com_creates_known_classes", com_creates_known_classes),
            (
                "network_list_manager_answers_by_name",
                network_list_manager_answers_by_name,
            ),
            ("bstrs_and_variants", bstrs_and_variants),
            ("streams_read_write_and_seek", streams_read_write_and_seek),
            ("command_lines_split", command_lines_split),
            (
                "message_box_buttons_match_windows",
                message_box_buttons_match_windows,
            ),
            ("dialog_templates_parse", dialog_templates_parse),
            (
                "version_blocks_answer_queries",
                version_blocks_answer_queries,
            ),
            ("the_games_own_version", the_games_own_version),
            ("folders_are_windows_paths", folders_are_windows_paths),
            (
                "setupapi_lists_the_graphics_card",
                setupapi_lists_the_graphics_card,
            ),
            (
                "registry_values_fall_back_to_the_default",
                registry_values_fall_back_to_the_default,
            ),
            (
                "windows_are_created_and_destroyed",
                windows_are_created_and_destroyed,
            ),
            ("window_classes_register_once", window_classes_register_once),
            ("windows_move_and_resize", windows_move_and_resize),
            ("posted_messages_are_filtered", posted_messages_are_filtered),
            ("quit_ends_the_queue", quit_ends_the_queue),
            ("other_threads_send_messages", other_threads_send_messages),
            (
                "sent_messages_are_answered_or_withdrawn",
                sent_messages_are_answered_or_withdrawn,
            ),
            (
                "quit_comes_whatever_the_range",
                quit_comes_whatever_the_range,
            ),
            (
                "window_filters_include_children",
                window_filters_include_children,
            ),
            (
                "get_message_refuses_a_missing_window",
                get_message_refuses_a_missing_window,
            ),
            ("filtered_waits_dont_spin", filtered_waits_dont_spin),
            (
                "unchanged_positions_send_nothing",
                unchanged_positions_send_nothing,
            ),
            (
                "style_changes_resize_the_client_area",
                style_changes_resize_the_client_area,
            ),
            ("message_only_windows_hide", message_only_windows_hide),
            ("streams_share_their_memory", streams_share_their_memory),
            ("modifiers_without_side_bits", modifiers_without_side_bits),
            ("key_presses_become_messages", key_presses_become_messages),
            (
                "direct_input_reads_the_keyboard",
                direct_input_reads_the_keyboard,
            ),
            ("direct_input_reads_the_mouse", direct_input_reads_the_mouse),
            ("direct_input_lists_devices", direct_input_lists_devices),
            ("controllers_are_optional", controllers_are_optional),
            ("gdi_draws_in_memory", gdi_draws_in_memory),
            ("display_modes_change", display_modes_change),
            (
                "full_screen_uses_the_displays_own_resolution",
                full_screen_uses_the_displays_own_resolution,
            ),
            (
                "dxgi_full_screen_covers_the_screen",
                dxgi_full_screen_covers_the_screen,
            ),
            (
                "dxgi_full_screen_keeps_the_mode_unless_asked",
                dxgi_full_screen_keeps_the_mode_unless_asked,
            ),
            (
                "dxgi_resizes_windowed_windows",
                dxgi_resizes_windowed_windows,
            ),
            (
                "leaving_full_screen_keeps_the_games_rect",
                leaving_full_screen_keeps_the_games_rect,
            ),
            (
                "the_first_window_asks_to_come_forward",
                the_first_window_asks_to_come_forward,
            ),
            (
                "another_window_is_in_front_when_the_games_isnt",
                another_window_is_in_front_when_the_games_isnt,
            ),
            ("system_settings", system_settings),
            ("time_counts_milliseconds", time_counts_milliseconds),
            ("cursor_counts", cursor_counts),
            (
                "shown_windows_get_a_metal_layer",
                shown_windows_get_a_metal_layer,
            ),
            (
                "windows_can_reach_past_the_screen",
                windows_can_reach_past_the_screen,
            ),
            (
                "switching_apps_goes_as_on_windows",
                switching_apps_goes_as_on_windows,
            ),
            (
                "leaving_full_screen_reaches_every_thread",
                leaving_full_screen_reaches_every_thread,
            ),
            (
                "coming_back_first_keeps_full_screen",
                coming_back_first_keeps_full_screen,
            ),
        ];
        let mut failed = Vec::new();
        let mut ran = 0;
        for &(name, test) in tests {
            if filter
                .as_ref()
                .is_some_and(|filter| !name.contains(filter.as_str()))
            {
                continue;
            }
            ran += 1;
            let result = panic::catch_unwind(AssertUnwindSafe(|| autoreleasepool(test)));
            println!(
                "test {name} ... {}",
                if result.is_ok() { "ok" } else { "FAILED" }
            );
            if result.is_err() {
                failed.push(name);
            }
        }
        println!("\n{} passed, {} failed", ran - failed.len(), failed.len());
        if !failed.is_empty() {
            println!("failed: {failed:?}");
            std::process::exit(1);
        }
    }

    static NEXT_THREAD: AtomicU32 = AtomicU32::new(1);

    thread_local! {
        static THREAD: Cell<u32> = const { Cell::new(0) };
    }

    /// Stands in for the loader's thread IDs.
    fn test_thread_id() -> u32 {
        THREAD.with(|id| {
            if id.get() == 0 {
                id.set(NEXT_THREAD.fetch_add(1, Ordering::Relaxed) * 4);
            }
            id.get()
        })
    }

    /// A Windows function, found as the loader finds it.
    fn function<F: Copy>(dll: &str, name: &str) -> F {
        assert_eq!(size_of::<F>(), size_of::<usize>());
        let export = user32::exports()
            .into_iter()
            .find(|export| export.dll == dll && export.name == name)
            .unwrap_or_else(|| panic!("no {dll}!{name}"));
        unsafe { transmute_copy(&export.address) }
    }

    macro_rules! win {
        ($dll:literal, $name:literal, fn($($argument:ty),* $(,)?) -> $result:ty $(,)?) => {
            function::<unsafe extern "win64" fn($($argument),*) -> $result>($dll, $name)
        };
        ($dll:literal, $name:literal, fn($($argument:ty),* $(,)?) $(,)?) => {
            function::<unsafe extern "win64" fn($($argument),*)>($dll, $name)
        };
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn c(text: &str) -> Vec<u8> {
        text.bytes().chain([0]).collect()
    }

    // ---- What the game needs ----

    /// Every function that Just Cause 3 and its DLLs import from these DLLs,
    /// read from the game's files. The wave functions are audio.rs's.
    const GAME_IMPORTS: &[(&str, &[&str])] = &[
        ("dinput8.dll", &["DirectInput8Create"]),
        (
            "gdi32.dll",
            &[
                "CreateCompatibleBitmap",
                "CreateCompatibleDC",
                "CreateDIBSection",
                "DeleteDC",
                "DeleteObject",
                "GetDIBits",
                "GetDeviceCaps",
                "GetPixel",
                "GetStockObject",
                "SelectObject",
                "SetDeviceGammaRamp",
                "SetLayout",
                "SetPixel",
                "SetStretchBltMode",
                "StretchBlt",
            ],
        ),
        (
            "ole32.dll",
            &[
                "CLSIDFromString",
                "CoCreateGuid",
                "CoCreateInstance",
                "CoInitialize",
                "CoInitializeEx",
                "CoTaskMemFree",
                "CoUninitialize",
                "CreateStreamOnHGlobal",
                "PropVariantClear",
            ],
        ),
        ("oleaut32.dll", &["#2", "#6"]),
        (
            "setupapi.dll",
            &[
                "SetupDiDestroyDeviceInfoList",
                "SetupDiEnumDeviceInfo",
                "SetupDiGetClassDevsA",
                "SetupDiGetDeviceRegistryPropertyA",
            ],
        ),
        (
            "shell32.dll",
            &[
                "SHFileOperationW",
                "SHGetFolderPathW",
                "SHGetSpecialFolderPathW",
                "ShellExecuteA",
                "ShellExecuteExA",
            ],
        ),
        ("shlwapi.dll", &["SHRegGetUSValueA"]),
        (
            "user32.dll",
            &[
                "AdjustWindowRect",
                "AdjustWindowRectEx",
                "BeginPaint",
                "ChangeDisplaySettingsA",
                "CharNextW",
                "ClientToScreen",
                "ClipCursor",
                "CloseDesktop",
                "CreateWindowExA",
                "DefWindowProcA",
                "DestroyWindow",
                "DialogBoxIndirectParamA",
                "DispatchMessageA",
                "DrawMenuBar",
                "EnableMenuItem",
                "EndDialog",
                "EndPaint",
                "EnumDesktopWindows",
                "EnumDisplayDevicesA",
                "EnumDisplaySettingsExA",
                "GetActiveWindow",
                "GetClassLongPtrA",
                "GetClientRect",
                "GetCursorPos",
                "GetDC",
                "GetDesktopWindow",
                "GetDlgItem",
                "GetForegroundWindow",
                "GetKeyState",
                "GetSystemMenu",
                "GetSystemMetrics",
                "GetTopWindow",
                "GetWindow",
                "GetWindowLongA",
                "GetWindowLongPtrA",
                "GetWindowLongW",
                "GetWindowRect",
                "GetWindowThreadProcessId",
                "IsIconic",
                "IsWindowVisible",
                "LoadCursorA",
                "LoadIconA",
                "LoadImageA",
                "LoadStringW",
                "MapWindowPoints",
                "MessageBoxA",
                "MessageBoxIndirectA",
                "MessageBoxW",
                "MoveWindow",
                "OpenDesktopA",
                "PeekMessageA",
                "PostMessageA",
                "PostQuitMessage",
                "RegisterClassA",
                "RegisterClassExA",
                "ReleaseDC",
                "ScreenToClient",
                "SendMessageA",
                "SetCursor",
                "SetCursorPos",
                "SetWindowLongW",
                "SetWindowPos",
                "SetWindowTextA",
                "ShowCursor",
                "ShowWindow",
                "SystemParametersInfoA",
                "TranslateMessage",
                "UnregisterClassA",
                "ValidateRect",
            ],
        ),
        (
            "version.dll",
            &[
                "GetFileVersionInfoA",
                "GetFileVersionInfoSizeA",
                "GetFileVersionInfoSizeW",
                "GetFileVersionInfoW",
                "VerQueryValueA",
                "VerQueryValueW",
            ],
        ),
        (
            "winmm.dll",
            &["timeBeginPeriod", "timeEndPeriod", "timeGetTime"],
        ),
        ("xinput9_1_0.dll", &["XInputGetState", "XInputSetState"]),
    ];

    fn exports_cover_the_games_imports() {
        let exports = user32::exports();
        let mut missing = Vec::new();
        for &(dll, names) in GAME_IMPORTS {
            for &name in names {
                if !exports
                    .iter()
                    .any(|export| export.dll == dll && export.name == name)
                {
                    missing.push(format!("{dll}!{name}"));
                }
            }
        }
        assert!(missing.is_empty(), "missing: {missing:?}");
        // DLL names are lowercase, and nothing is exported twice.
        let mut seen = std::collections::HashSet::new();
        for export in &exports {
            assert_eq!(export.dll, export.dll.to_lowercase());
            assert!(
                seen.insert((export.dll, export.name)),
                "{}!{} twice",
                export.dll,
                export.name
            );
            assert_ne!(export.address, 0);
        }
    }

    // ---- Small pieces ----

    fn keys_map_to_windows_keys() {
        assert_eq!(windows_key(0x00), Some((b'A', 0x1E, false)));
        assert_eq!(windows_key(0x0D), Some((b'W', 0x11, false)));
        assert_eq!(windows_key(0x31), Some((0x20, 0x39, false)));
        assert_eq!(windows_key(0x35), Some((0x1B, 0x01, false)));
        // The arrows and the right Control key are extended keys.
        assert_eq!(windows_key(0x7E), Some((0x26, 0x48, true)));
        assert_eq!(windows_key(0x3E), Some((VK_CONTROL, 0x1D, true)));
        assert_eq!(windows_key(0x3F), None);
        // DIK_UP, DIK_RCONTROL, DIK_W.
        assert_eq!(dik(0x48, true), 0xC8);
        assert_eq!(dik(0x1D, true), 0x9D);
        assert_eq!(dik(0x11, false), 0x11);
        let map = win!("user32.dll", "MapVirtualKeyA", fn(u32, u32) -> u32);
        unsafe {
            assert_eq!(map(b'W' as u32, 0), 0x11);
            assert_eq!(map(0x11, 1), b'W' as u32);
            assert_eq!(map(0x2A, 3), VK_LSHIFT as u32);
            assert_eq!(map(b'Q' as u32, 2), b'Q' as u32);
        }
    }

    fn guids_read_and_write() {
        let text = "{6F1D2B61-D5A0-11CF-BFC7-444553540000}";
        assert_eq!(parse_guid(text), Some(GUID_SYS_KEYBOARD));
        assert_eq!(guid_text(&GUID_SYS_KEYBOARD), text);
        assert_eq!(parse_guid("6F1D2B61-D5A0-11CF-BFC7-444553540000"), None);
        assert_eq!(parse_guid("{6F1D2B61-D5A0-11CF-BFC7-44455354000}"), None);
        let from_string = win!(
            "ole32.dll",
            "CLSIDFromString",
            fn(*const u16, *mut [u8; 16]) -> i32
        );
        let mut guid = [0; 16];
        unsafe {
            assert_eq!(
                from_string(wide(&text.to_lowercase()).as_ptr(), &mut guid),
                0
            );
            assert_eq!(guid, GUID_SYS_KEYBOARD);
            assert_ne!(from_string(wide("nonsense").as_ptr(), &mut guid), 0);
        }
        let create = win!("ole32.dll", "CoCreateGuid", fn(*mut [u8; 16]) -> i32);
        let (mut first, mut second) = ([0; 16], [0; 16]);
        unsafe {
            assert_eq!(create(&mut first), 0);
            assert_eq!(create(&mut second), 0);
        }
        assert_ne!(first, second);
        assert_eq!(first[7] >> 4, 4, "version 4");
        assert_eq!(first[8] >> 6, 2, "the standard variant");
    }

    unsafe fn call_release(object: *mut c_void) -> u32 {
        unsafe {
            let vtable = *object.cast::<*const usize>();
            let release: unsafe extern "win64" fn(*mut c_void) -> u32 =
                std::mem::transmute(*vtable.add(2));
            release(object)
        }
    }

    fn com_creates_known_classes() {
        let create = win!(
            "ole32.dll",
            "CoCreateInstance",
            fn(*const [u8; 16], usize, u32, *const [u8; 16], *mut *mut c_void) -> i32
        );
        let direct_input = guid(
            0x25E6_09E4,
            0xB259,
            0x11CF,
            [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
        );
        let interface = guid(
            0xBF79_8030,
            0x483A,
            0x4DA2,
            [0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00],
        );
        let mut object = ptr::null_mut();
        unsafe {
            assert_eq!(create(&direct_input, 0, 1, &interface, &mut object), 0);
            assert!(!object.is_null());
            assert_eq!(call_release(object), 0);
            let unknown = guid(0x1234_5678, 1, 2, [3; 8]);
            assert_eq!(
                create(&unknown, 0, 1, &interface, &mut object),
                0x8004_0154_u32 as i32
            );
            assert!(object.is_null());
        }
        let initialize = win!("ole32.dll", "CoInitializeEx", fn(usize, u32) -> i32);
        unsafe { assert_eq!(initialize(0, 0), 0) };
    }

    fn network_list_manager_answers_by_name() {
        let create = win!(
            "ole32.dll",
            "CoCreateInstance",
            fn(*const [u8; 16], usize, u32, *const [u8; 16], *mut *mut c_void) -> i32
        );
        let network_list_manager = guid(
            0xDCB0_0C01,
            0x570F,
            0x4A9B,
            [0x8D, 0x69, 0x19, 0x9F, 0xDB, 0xA5, 0x72, 0x3B],
        );
        let dispatch = guid(0x0002_0400, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
        let no_iid = [0_u8; 16];
        type Ids = unsafe extern "win64" fn(
            *mut c_void,
            *const [u8; 16],
            *const *const u16,
            u32,
            u32,
            *mut i32,
        ) -> i32;
        type Invoke = unsafe extern "win64" fn(
            *mut c_void,
            i32,
            *const [u8; 16],
            u32,
            u16,
            *const [usize; 3],
            *mut [u8; 24],
            *mut c_void,
            *mut u32,
        ) -> i32;
        let mut object = ptr::null_mut();
        unsafe {
            assert_eq!(
                create(&network_list_manager, 0, 1, &dispatch, &mut object),
                0
            );
            let ids: Ids = method(object, 5);
            let invoke: Invoke = method(object, 6);
            let id_of = |name: &str| {
                let name = wide(name);
                let names = [name.as_ptr()];
                let mut id = 0;
                let code = ids(object, &no_iid, names.as_ptr(), 1, 0, &mut id);
                (code, id)
            };
            // Late-bound callers find the methods by name, in any case.
            assert_eq!(id_of("IsConnectedToInternet"), (0, 5));
            assert_eq!(id_of("isconnected"), (0, 6));
            assert_eq!(id_of("GetConnectivity"), (0, 7));
            assert_eq!(id_of("Rico"), (0x8002_0006_u32 as i32, -1));
            let no_arguments = [0_usize; 3];
            let get = |id: i32| {
                let mut result = [0_u8; 24];
                let code = invoke(
                    object,
                    id,
                    &no_iid,
                    0,
                    2,
                    &no_arguments,
                    &mut result,
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                let kind = u16::from_le_bytes([result[0], result[1]]);
                let value = u32::from_le_bytes(result[8..12].try_into().unwrap());
                (code, kind, value)
            };
            assert_eq!(get(5), (0, 11, 0xFFFF), "VT_BOOL, VARIANT_TRUE");
            assert_eq!(get(6), (0, 11, 0xFFFF));
            assert_eq!(get(7), (0, 3, 0x440), "VT_I4, online");
            assert_eq!(get(99).0, 0x8002_0003_u32 as i32);
        }
    }

    fn bstrs_and_variants() {
        let allocate = win!("oleaut32.dll", "#2", fn(*const u16) -> *mut u16);
        let length = win!("oleaut32.dll", "#7", fn(*const u16) -> u32);
        let release = win!("oleaut32.dll", "#6", fn(*mut u16));
        unsafe {
            let text = allocate(wide("Rico").as_ptr());
            assert_eq!(length(text), 4);
            assert_eq!(std::slice::from_raw_parts(text, 5), wide("Rico").as_slice());
            assert_eq!(
                *text.cast::<u32>().sub(1),
                8,
                "the length before it, in bytes"
            );
            release(text);
            assert!(allocate(ptr::null()).is_null());
            release(ptr::null_mut());
        }
        // PROPVARIANT with VT_LPWSTR, from CoTaskMemAlloc.
        let task_alloc = win!("ole32.dll", "CoTaskMemAlloc", fn(usize) -> *mut u16);
        let clear = win!("ole32.dll", "PropVariantClear", fn(*mut u8) -> i32);
        unsafe {
            let name = task_alloc(16);
            ptr::copy_nonoverlapping(wide("Mic").as_ptr(), name, 4);
            let mut variant = [0_u8; 24];
            variant[..2].copy_from_slice(&31_u16.to_le_bytes());
            variant[8..16].copy_from_slice(&(name as usize).to_le_bytes());
            assert_eq!(clear(variant.as_mut_ptr()), 0);
            assert_eq!(variant, [0; 24]);
        }
    }

    unsafe fn method<F: Copy>(object: *mut c_void, index: usize) -> F {
        unsafe {
            let vtable = *object.cast::<*const usize>();
            transmute_copy(&*vtable.add(index))
        }
    }

    fn streams_read_write_and_seek() {
        let create = win!(
            "ole32.dll",
            "CreateStreamOnHGlobal",
            fn(usize, i32, *mut *mut c_void) -> i32
        );
        let mut stream = ptr::null_mut();
        unsafe {
            assert_eq!(create(0, 1, &mut stream), 0);
            type Write = unsafe extern "win64" fn(*mut c_void, *const u8, u32, *mut u32) -> i32;
            type Read = unsafe extern "win64" fn(*mut c_void, *mut u8, u32, *mut u32) -> i32;
            type Seek = unsafe extern "win64" fn(*mut c_void, i64, u32, *mut u64) -> i32;
            type Stat = unsafe extern "win64" fn(*mut c_void, *mut u8, u32) -> i32;
            let write: Write = method(stream, 4);
            let read: Read = method(stream, 3);
            let seek: Seek = method(stream, 5);
            let stat: Stat = method(stream, 12);
            let mut count = 0;
            assert_eq!(write(stream, b"hello world".as_ptr(), 11, &mut count), 0);
            assert_eq!(count, 11);
            let mut position = 99;
            assert_eq!(seek(stream, 6, 0, &mut position), 0);
            assert_eq!(position, 6);
            let mut buffer = [0_u8; 16];
            assert_eq!(
                read(stream, buffer.as_mut_ptr(), 16, &mut count),
                1,
                "S_FALSE at the end"
            );
            assert_eq!(&buffer[..count as usize], b"world");
            assert_eq!(seek(stream, -5, 1, &mut position), 0);
            assert_eq!(position, 6);
            let mut info = [0_u8; 80];
            assert_eq!(stat(stream, info.as_mut_ptr(), 1), 0);
            assert_eq!(u64::from_le_bytes(info[16..24].try_into().unwrap()), 11);
            assert_eq!(call_release(stream), 0);
        }
    }

    fn command_lines_split() {
        assert_eq!(
            split_command_line(r#"game.exe --x "two words" c:\path\"#),
            ["game.exe", "--x", "two words", r"c:\path\"]
        );
        assert_eq!(
            split_command_line(r#"a\\\"b "c\\" d"#),
            [r#"a\"b"#, r"c\", "d"]
        );
        assert_eq!(split_command_line(r#""" x"#), ["", "x"]);
        assert!(split_command_line("   ").is_empty());
    }

    fn message_box_buttons_match_windows() {
        assert_eq!(message_box_buttons(0), [("OK", IDOK)]);
        assert_eq!(message_box_buttons(4), [("Yes", IDYES), ("No", IDNO)]);
        // MB_YESNOCANCEL | MB_DEFBUTTON2: No comes first, as the default.
        assert_eq!(
            message_box_buttons(3 | 0x100),
            [("No", IDNO), ("Yes", IDYES), ("Cancel", IDCANCEL)]
        );
        assert_eq!(
            message_box_buttons(0x10 | 5),
            [("Retry", IDRETRY), ("Cancel", IDCANCEL)]
        );
    }

    /// Adds UTF-16 text and a NUL.
    fn push_text(bytes: &mut Vec<u8>, text: &str) {
        for unit in wide(text) {
            bytes.extend(unit.to_le_bytes());
        }
    }

    fn align(bytes: &mut Vec<u8>) {
        while !bytes.len().is_multiple_of(4) {
            bytes.push(0);
        }
    }

    fn dialog_templates_parse() {
        // A DLGTEMPLATE with a font, some text and a button.
        let mut template = Vec::new();
        let style: u32 = 0x8000_0000 | 0x00C0_0000 | 0x40;
        template.extend(style.to_le_bytes());
        template.extend(0_u32.to_le_bytes());
        template.extend(2_u16.to_le_bytes());
        template.extend([0; 8]);
        template.extend([0, 0, 0, 0]);
        push_text(&mut template, "Just Cause 3");
        template.extend(8_u16.to_le_bytes());
        push_text(&mut template, "MS Shell Dlg");
        for (class, id, text) in [
            (0x82_u16, 0xFFFF_u16, "Something went wrong."),
            (0x80, 1, "&OK"),
        ] {
            align(&mut template);
            template.extend((0x5000_0000_u32 | if class == 0x80 { 1 } else { 0 }).to_le_bytes());
            template.extend(0_u32.to_le_bytes());
            template.extend([0; 8]);
            template.extend(id.to_le_bytes());
            template.extend(0xFFFF_u16.to_le_bytes());
            template.extend(class.to_le_bytes());
            push_text(&mut template, text);
            template.extend(0_u16.to_le_bytes());
        }
        let dialog = unsafe { parse_dialog(template.as_ptr()) };
        assert_eq!(dialog.style, style);
        assert_eq!(dialog.title, "Just Cause 3");
        assert_eq!(dialog.items.len(), 2);
        assert_eq!(dialog.items[0].class, Ok(0x82));
        assert_eq!(dialog.items[0].text, "Something went wrong.");
        assert_eq!(
            dialog.items[1],
            DialogItem {
                style: 0x5000_0001,
                id: 1,
                class: Ok(0x80),
                text: "&OK".into()
            }
        );

        // The same as a DLGTEMPLATEEX, with a class name.
        let mut template = Vec::new();
        template.extend(1_u16.to_le_bytes());
        template.extend(0xFFFF_u16.to_le_bytes());
        template.extend([0; 8]);
        template.extend(0x8000_0000_u32.to_le_bytes());
        template.extend(1_u16.to_le_bytes());
        template.extend([0; 8]);
        template.extend([0, 0, 0, 0]);
        push_text(&mut template, "Title");
        align(&mut template);
        template.extend([0; 8]);
        template.extend(0x5000_0000_u32.to_le_bytes());
        template.extend([0; 8]);
        template.extend(7_u32.to_le_bytes());
        push_text(&mut template, "Button");
        push_text(&mut template, "Go");
        template.extend(0_u16.to_le_bytes());
        let dialog = unsafe { parse_dialog(template.as_ptr()) };
        assert_eq!(dialog.title, "Title");
        assert_eq!(
            dialog.items,
            [DialogItem {
                style: 0x5000_0000,
                id: 7,
                class: Err("Button".into()),
                text: "Go".into()
            }]
        );
    }

    /// One node of a VS_VERSIONINFO.
    fn version_node(key: &str, value: &[u8], text: bool, children: &[Vec<u8>]) -> Vec<u8> {
        let mut node = vec![0, 0];
        let value_length = if text { value.len() / 2 } else { value.len() };
        node.extend((value_length as u16).to_le_bytes());
        node.extend((text as u16).to_le_bytes());
        push_text(&mut node, key);
        align(&mut node);
        node.extend(value);
        for child in children {
            align(&mut node);
            node.extend(child);
        }
        let length = node.len() as u16;
        node[..2].copy_from_slice(&length.to_le_bytes());
        node
    }

    fn version_blocks_answer_queries() {
        let mut fixed = vec![0_u8; 52];
        fixed[..4].copy_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
        fixed[8..12].copy_from_slice(&0x0001_0002_u32.to_le_bytes());
        let mut version = Vec::new();
        push_text(&mut version, "1.2.3");
        let strings = version_node(
            "040904b0",
            &[],
            true,
            &[version_node("ProductVersion", &version, true, &[])],
        );
        let string_info = version_node("StringFileInfo", &[], true, &[strings]);
        let translation = version_node("Translation", &[0x09, 0x04, 0xB0, 0x04], false, &[]);
        let var_info = version_node("VarFileInfo", &[], true, &[translation]);
        let block = version_node("VS_VERSION_INFO", &fixed, false, &[string_info, var_info]);

        let (at, length, text) = version_value(&block, "\\").unwrap();
        assert_eq!((length, text), (52, false));
        assert_eq!(&block[at..at + 4], &0xFEEF_04BD_u32.to_le_bytes());
        let (at, length, text) =
            version_value(&block, r"\StringFileInfo\040904B0\productversion").unwrap();
        assert_eq!((length, text), (6, true));
        assert_eq!(&block[at..at + 12], &version[..12]);
        let (at, length, _) = version_value(&block, r"\VarFileInfo\Translation").unwrap();
        assert_eq!(&block[at..at + length], &[0x09, 0x04, 0xB0, 0x04]);
        assert_eq!(
            version_value(&block, r"\StringFileInfo\040904b0\Missing"),
            None
        );

        // VerQueryValueA copies text as ANSI after the block, where
        // GetFileVersionInfoSize leaves room.
        let mut buffer = block.clone();
        buffer.resize(block.len() * 2, 0);
        let query = win!(
            "version.dll",
            "VerQueryValueA",
            fn(*const u8, *const u8, *mut *const u8, *mut u32) -> i32
        );
        let query_wide = win!(
            "version.dll",
            "VerQueryValueW",
            fn(*const u8, *const u16, *mut *const u8, *mut u32) -> i32
        );
        let mut value = ptr::null();
        let mut length = 0;
        unsafe {
            let path = c(r"\StringFileInfo\040904b0\ProductVersion");
            assert_eq!(
                query(buffer.as_ptr(), path.as_ptr(), &mut value, &mut length),
                1
            );
            assert_eq!(std::ffi::CStr::from_ptr(value.cast()).to_str(), Ok("1.2.3"));
            assert!(value as usize >= buffer.as_ptr() as usize + block.len());
            assert_eq!(
                query_wide(
                    buffer.as_ptr(),
                    wide("\\").as_ptr(),
                    &mut value,
                    &mut length
                ),
                1
            );
            assert_eq!(length, 52);
            assert_eq!(*value.cast::<u32>(), 0xFEEF_04BD);
        }
    }

    fn game_folder() -> std::path::PathBuf {
        std::path::PathBuf::from(std::env::var("HOME").unwrap())
            .join("Library/Application Support/Steam/steamapps/common/Just Cause 3")
    }

    fn the_games_own_version() {
        let folder = game_folder();
        let (Ok(exe), Ok(dll)) = (
            std::fs::read(folder.join("JustCause3.exe")),
            std::fs::read(folder.join("d3dx11_43.dll")),
        ) else {
            println!("  (the game isn't installed, so this only checks a little)");
            assert!(version_resource(b"not a program").is_none());
            return;
        };
        // The game itself has no version, so GetFileVersionInfoSize fails for it.
        assert!(version_resource(&exe).is_none());
        let block = version_resource(&dll).expect("d3dx11_43.dll has a version");
        let (at, length, _) = version_value(block, "\\").unwrap();
        assert_eq!(length, 52);
        assert_eq!(
            u32::from_le_bytes(block[at..at + 4].try_into().unwrap()),
            0xFEEF_04BD
        );
        let (at, length, _) = version_value(block, r"\VarFileInfo\Translation").unwrap();
        assert!(length >= 4);
        let language = u16::from_le_bytes([block[at], block[at + 1]]);
        let code_page = u16::from_le_bytes([block[at + 2], block[at + 3]]);
        let path = format!(r"\StringFileInfo\{language:04x}{code_page:04x}\OriginalFilename");
        let (at, length, text) = version_value(block, &path).expect("a file name");
        assert!(text);
        let units: Vec<u16> = block[at..at + length * 2]
            .chunks(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let name = String::from_utf16_lossy(&units);
        assert_eq!(name.trim_end_matches('\0'), "D3DX11.dll");

        // version.dll finds files through kernel32 paths, which are still placeholders.
    }

    fn folders_are_windows_paths() {
        assert_eq!(
            known_folder(0x05).as_deref(),
            Some(r"C:\users\steamuser\Documents")
        );
        // CSIDL_FLAG_CREATE doesn't change the folder.
        assert_eq!(
            known_folder(0x801C).as_deref(),
            Some(r"C:\users\steamuser\AppData\Local")
        );
        assert_eq!(
            known_folder(0x1A).as_deref(),
            Some(r"C:\users\steamuser\AppData\Roaming")
        );
        assert_eq!(known_folder(0x23).as_deref(), Some(r"C:\ProgramData"));
        assert_eq!(known_folder(0x28).as_deref(), Some(PROFILE));
        assert_eq!(known_folder(0x3F), None);
    }

    fn setupapi_lists_the_graphics_card() {
        let display = guid(
            0x4D36_E968,
            0xE325,
            0x11CE,
            [0xBF, 0xC1, 0x08, 0x00, 0x2B, 0xE1, 0x03, 0x18],
        );
        let get = win!(
            "setupapi.dll",
            "SetupDiGetClassDevsA",
            fn(*const [u8; 16], *const u8, usize, u32) -> usize
        );
        let next = win!(
            "setupapi.dll",
            "SetupDiEnumDeviceInfo",
            fn(usize, u32, *mut u8) -> i32
        );
        let property = win!(
            "setupapi.dll",
            "SetupDiGetDeviceRegistryPropertyA",
            fn(usize, *const u8, u32, *mut u32, *mut u8, u32, *mut u32) -> i32
        );
        let destroy = win!(
            "setupapi.dll",
            "SetupDiDestroyDeviceInfoList",
            fn(usize) -> i32
        );
        unsafe {
            let list = get(&display, ptr::null(), 0, 2);
            assert_ne!(list, 0);
            let mut info = [0_u8; 32];
            info[0] = 32;
            assert_eq!(next(list, 0, info.as_mut_ptr()), 1);
            assert_eq!(&info[4..20], &display);
            assert_eq!(next(list, 1, info.as_mut_ptr()), 0);
            let (mut kind, mut needed) = (0, 0);
            let mut small = [0_u8; 2];
            assert_eq!(
                property(
                    list,
                    info.as_ptr(),
                    0,
                    &mut kind,
                    small.as_mut_ptr(),
                    2,
                    &mut needed
                ),
                0
            );
            assert!(needed > 2);
            let mut name = vec![0_u8; needed as usize];
            assert_eq!(
                property(
                    list,
                    info.as_ptr(),
                    0,
                    &mut kind,
                    name.as_mut_ptr(),
                    needed,
                    &mut needed
                ),
                1
            );
            assert_eq!(kind, 1);
            let name = std::ffi::CStr::from_bytes_with_nul(&name)
                .unwrap()
                .to_str()
                .unwrap();
            println!("  graphics card: {name}");
            assert!(!name.is_empty());
            assert_eq!(
                property(
                    list,
                    info.as_ptr(),
                    1,
                    &mut kind,
                    ptr::null_mut(),
                    0,
                    &mut needed
                ),
                0
            );
            assert_eq!(kind, 7, "hardware IDs are a list");
            assert_eq!(destroy(list), 1);
            assert_eq!(destroy(list), 0);
            // Other kinds of device have none.
            let list = get(&[7; 16], ptr::null(), 0, 2);
            assert_eq!(next(list, 0, info.as_mut_ptr()), 0);
            destroy(list);
        }
    }

    fn registry_values_fall_back_to_the_default() {
        let get = win!(
            "shlwapi.dll",
            "SHRegGetUSValueA",
            fn(*const u8, *const u8, *mut u32, *mut u8, *mut u32, i32, *const u8, u32) -> i32
        );
        let key = c(r"Software\Square Enix\Just Cause 3");
        let value = c("Language");
        let default = 7_u32.to_le_bytes();
        let mut data = [0_u8; 4];
        let mut size = 4;
        let mut kind = 0;
        unsafe {
            let result = get(
                key.as_ptr(),
                value.as_ptr(),
                &mut kind,
                data.as_mut_ptr(),
                &mut size,
                0,
                default.as_ptr(),
                4,
            );
            assert_eq!(result, 0);
            assert_eq!(data, default);
            assert_eq!(
                get(
                    key.as_ptr(),
                    value.as_ptr(),
                    &mut kind,
                    data.as_mut_ptr(),
                    &mut size,
                    0,
                    ptr::null(),
                    0
                ),
                2
            );
        }
    }

    // ---- Windows and messages ----

    /// What the test window procedure saw: window, message, wParam, lParam.
    static SEEN: Mutex<Vec<(usize, u32, usize, isize)>> = Mutex::new(Vec::new());

    fn seen() -> Vec<(usize, u32, usize, isize)> {
        std::mem::take(&mut *SEEN.lock().unwrap())
    }

    /// The foreground window, and whether the window was minimised, each
    /// time a window heard WM_ACTIVATEAPP.
    static AT_ACTIVATEAPP: Mutex<Vec<(usize, i32)>> = Mutex::new(Vec::new());

    /// Each time a window heard WM_SIZE: whether it was minimised, and
    /// whether its swap chain had heard that DXGI left full screen for it.
    static AT_SIZE: Mutex<Vec<(usize, i32, bool)>> = Mutex::new(Vec::new());

    /// The WM_SIZEs `hwnd` heard, as [`AT_SIZE`] has them.
    fn sizes_of(hwnd: usize) -> Vec<(i32, bool)> {
        AT_SIZE
            .lock()
            .unwrap()
            .iter()
            .filter(|&&(of, ..)| of == hwnd)
            .map(|&(_, iconic, left)| (iconic, left))
            .collect()
    }

    fn messages() -> Vec<u32> {
        seen()
            .into_iter()
            .map(|(_, message, _, _)| message)
            .collect()
    }

    unsafe extern "win64" fn test_wndproc(
        hwnd: usize,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        SEEN.lock().unwrap().push((hwnd, message, wparam, lparam));
        if message == WM_SIZE {
            let iconic = win!("user32.dll", "IsIconic", fn(usize) -> i32);
            let left = LEFT.lock().unwrap().iter().any(|&(left, _)| left == hwnd);
            AT_SIZE
                .lock()
                .unwrap()
                .push((hwnd, unsafe { iconic(hwnd) }, left));
        }
        if message == WM_ACTIVATEAPP {
            let foreground = win!("user32.dll", "GetForegroundWindow", fn() -> usize);
            let iconic = win!("user32.dll", "IsIconic", fn(usize) -> i32);
            let state = unsafe { (foreground(), iconic(hwnd)) };
            AT_ACTIVATEAPP.lock().unwrap().push(state);
        }
        match message {
            m if m == WM_USER + 2 => 42,
            // Longer than SendMessage waits for a thread to take a message.
            m if m == WM_USER + 50 => {
                thread::sleep(Duration::from_millis(10_500));
                7
            }
            _ => unsafe { DefWindowProcA(hwnd, message, wparam, lparam) },
        }
    }

    const CLASS_NAME: &str = "JustCause3TestWindow";

    fn register_class() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let register = win!("user32.dll", "RegisterClassExA", fn(*const u8) -> u16);
            let name = Box::leak(c(CLASS_NAME).into_boxed_slice());
            let mut class = [0_u8; 80];
            class[..4].copy_from_slice(&80_u32.to_le_bytes());
            // CS_DBLCLKS.
            class[4..8].copy_from_slice(&8_u32.to_le_bytes());
            class[8..16].copy_from_slice(&(test_wndproc as *const () as usize).to_le_bytes());
            class[20..24].copy_from_slice(&16_i32.to_le_bytes());
            class[64..72].copy_from_slice(&(name.as_ptr() as usize).to_le_bytes());
            let atom = unsafe { register(class.as_ptr()) };
            assert!(atom >= 0xC000);
        });
    }

    fn create_window(style: u32, rect: [i32; 4]) -> usize {
        register_class();
        let create = win!(
            "user32.dll",
            "CreateWindowExA",
            fn(
                u32,
                *const u8,
                *const u8,
                u32,
                i32,
                i32,
                i32,
                i32,
                usize,
                usize,
                usize,
                usize,
            ) -> usize
        );
        let class = c(CLASS_NAME);
        let title = c("Just Cause 3");
        let hwnd = unsafe {
            create(
                0,
                class.as_ptr(),
                title.as_ptr(),
                style,
                rect[0],
                rect[1],
                rect[2],
                rect[3],
                0,
                0,
                0,
                0,
            )
        };
        assert_ne!(hwnd, 0);
        hwnd
    }

    fn destroy_window(hwnd: usize) {
        let destroy = win!("user32.dll", "DestroyWindow", fn(usize) -> i32);
        unsafe { assert_eq!(destroy(hwnd), 1) };
        seen();
    }

    fn window_rect(hwnd: usize) -> Rect {
        let get = win!("user32.dll", "GetWindowRect", fn(usize, *mut Rect) -> i32);
        let mut rect = Rect::default();
        unsafe { assert_eq!(get(hwnd, &mut rect), 1) };
        rect
    }

    fn client_rect(hwnd: usize) -> Rect {
        let get = win!("user32.dll", "GetClientRect", fn(usize, *mut Rect) -> i32);
        let mut rect = Rect::default();
        unsafe { assert_eq!(get(hwnd, &mut rect), 1) };
        rect
    }

    fn windows_are_created_and_destroyed() {
        seen();
        let hwnd = create_window(WS_OVERLAPPEDWINDOW, [100, 50, 640, 480]);
        let created = messages();
        for message in [WM_NCCREATE, WM_CREATE, WM_SIZE, WM_MOVE] {
            assert!(created.contains(&message), "{message:#x} in {created:x?}");
        }
        assert!(
            created.iter().position(|&m| m == WM_NCCREATE)
                < created.iter().position(|&m| m == WM_CREATE)
        );
        assert_eq!(
            window_rect(hwnd),
            Rect {
                left: 100,
                top: 50,
                right: 740,
                bottom: 530
            }
        );
        let client = client_rect(hwnd);
        let caption = unsafe { win!("user32.dll", "GetSystemMetrics", fn(i32) -> i32)(4) };
        assert!(caption > 0);
        assert_eq!(
            client,
            Rect {
                left: 0,
                top: 0,
                right: 640,
                bottom: 480 - caption
            }
        );
        assert_eq!(client_size(hwnd), Some((640, (480 - caption) as u32)));

        // AdjustWindowRect turns that client area back into the window.
        let adjust = win!(
            "user32.dll",
            "AdjustWindowRectEx",
            fn(*mut Rect, u32, i32, u32) -> i32
        );
        let mut rect = Rect {
            left: 0,
            top: 0,
            right: 640,
            bottom: 480 - caption,
        };
        unsafe { adjust(&mut rect, WS_OVERLAPPEDWINDOW, 0, 0) };
        assert_eq!((rect.width(), rect.height()), (640, 480));
        let mut popup = Rect {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        };
        unsafe { adjust(&mut popup, WS_POPUP, 0, 0) };
        assert_eq!(
            popup,
            Rect {
                left: 0,
                top: 0,
                right: 800,
                bottom: 600
            }
        );

        let to_screen = win!(
            "user32.dll",
            "ClientToScreen",
            fn(usize, *mut [i32; 2]) -> i32
        );
        let to_client = win!(
            "user32.dll",
            "ScreenToClient",
            fn(usize, *mut [i32; 2]) -> i32
        );
        let mut point = [10, 20];
        unsafe { to_screen(hwnd, &mut point) };
        assert_eq!(point, [110, 70 + caption]);
        unsafe { to_client(hwnd, &mut point) };
        assert_eq!(point, [10, 20]);

        // Its own values, the extra bytes, and its text.
        let set_ptr = win!(
            "user32.dll",
            "SetWindowLongPtrA",
            fn(usize, i32, usize) -> usize
        );
        let get_ptr = win!("user32.dll", "GetWindowLongPtrA", fn(usize, i32) -> usize);
        let get_long = win!("user32.dll", "GetWindowLongA", fn(usize, i32) -> i32);
        unsafe {
            assert_eq!(set_ptr(hwnd, -21, 0xDEAD_BEEF_1234), 0);
            assert_eq!(get_ptr(hwnd, -21), 0xDEAD_BEEF_1234);
            assert_eq!(set_ptr(hwnd, 8, 77), 0);
            assert_eq!(get_ptr(hwnd, 8), 77);
            assert_eq!(get_ptr(hwnd, 16), 0, "past the extra bytes");
            assert_eq!(get_ptr(hwnd, -4), test_wndproc as *const () as usize);
            let style = get_long(hwnd, -16) as u32;
            assert_eq!(style & WS_CAPTION, WS_CAPTION);
            assert_eq!(style & WS_VISIBLE, 0);
        }
        let set_text = win!("user32.dll", "SetWindowTextA", fn(usize, *const u8) -> i32);
        let get_text = win!(
            "user32.dll",
            "GetWindowTextA",
            fn(usize, *mut u8, i32) -> i32
        );
        let mut buffer = [0_u8; 32];
        unsafe {
            assert_eq!(get_text(hwnd, buffer.as_mut_ptr(), 32), 12);
            assert_eq!(&buffer[..12], b"Just Cause 3");
            set_text(hwnd, c("Rico").as_ptr());
            assert_eq!(
                get_text(hwnd, buffer.as_mut_ptr(), 3),
                2,
                "cut to fit, with a NUL"
            );
            assert_eq!(&buffer[..3], b"Ri\0");
        }
        let thread = win!(
            "user32.dll",
            "GetWindowThreadProcessId",
            fn(usize, *mut u32) -> u32
        );
        let mut process = 0;
        unsafe { assert_eq!(thread(hwnd, &mut process), test_thread_id()) };
        assert_eq!(process, std::process::id());
        let class_long = win!("user32.dll", "GetClassLongPtrA", fn(usize, i32) -> usize);
        unsafe { assert_eq!(class_long(hwnd, -26), 8) };

        seen();
        destroy_window_and_check(hwnd);
    }

    fn destroy_window_and_check(hwnd: usize) {
        let destroy = win!("user32.dll", "DestroyWindow", fn(usize) -> i32);
        let is_window = win!("user32.dll", "IsWindow", fn(usize) -> i32);
        unsafe { assert_eq!(destroy(hwnd), 1) };
        let destroyed = messages();
        assert!(
            destroyed.ends_with(&[WM_DESTROY, WM_NCDESTROY]),
            "{destroyed:x?}"
        );
        unsafe {
            assert_eq!(is_window(hwnd), 0);
            assert_eq!(destroy(hwnd), 0);
        }
    }

    fn window_classes_register_once() {
        register_class();
        let register = win!("user32.dll", "RegisterClassA", fn(*const u8) -> u16);
        let unregister = win!(
            "user32.dll",
            "UnregisterClassA",
            fn(*const u8, usize) -> i32
        );
        let name = c(&CLASS_NAME.to_uppercase());
        let mut class = [0_u8; 72];
        class[8..16].copy_from_slice(&(test_wndproc as *const () as usize).to_le_bytes());
        class[64..72].copy_from_slice(&(name.as_ptr() as usize).to_le_bytes());
        unsafe {
            assert_eq!(register(class.as_ptr()), 0, "names ignore case");
            let other = c("AnotherTestClass");
            class[64..72].copy_from_slice(&(other.as_ptr() as usize).to_le_bytes());
            assert_ne!(register(class.as_ptr()), 0);
            assert_eq!(unregister(other.as_ptr(), 0), 1);
            assert_eq!(unregister(other.as_ptr(), 0), 0);
            // A class with windows stays.
            let hwnd = create_window(WS_POPUP, [0, 0, 10, 10]);
            assert_eq!(unregister(c(CLASS_NAME).as_ptr(), 0), 0);
            destroy_window(hwnd);
        }
        // A missing class makes no window.
        let create = win!(
            "user32.dll",
            "CreateWindowExA",
            fn(
                u32,
                *const u8,
                *const u8,
                u32,
                i32,
                i32,
                i32,
                i32,
                usize,
                usize,
                usize,
                usize,
            ) -> usize
        );
        unsafe {
            assert_eq!(
                create(
                    0,
                    c("NoSuchClass").as_ptr(),
                    ptr::null(),
                    0,
                    0,
                    0,
                    1,
                    1,
                    0,
                    0,
                    0,
                    0
                ),
                0
            )
        };
    }

    fn windows_move_and_resize() {
        let hwnd = create_window(WS_POPUP, [0, 0, 320, 200]);
        seen();
        let set_position = win!(
            "user32.dll",
            "SetWindowPos",
            fn(usize, usize, i32, i32, i32, i32, u32) -> i32
        );
        // SWP_NOZORDER | SWP_NOACTIVATE.
        unsafe { assert_eq!(set_position(hwnd, 0, 30, 40, 1024, 768, 0x14), 1) };
        let changes = seen();
        let size = changes
            .iter()
            .find(|&&(_, message, _, _)| message == WM_SIZE)
            .expect("WM_SIZE");
        assert_eq!(size.3, (768 << 16) | 1024);
        let moved = changes
            .iter()
            .find(|&&(_, message, _, _)| message == WM_MOVE)
            .expect("WM_MOVE");
        assert_eq!(moved.3, (40 << 16) | 30);
        assert!(
            changes
                .iter()
                .any(|&(_, message, _, _)| message == WM_WINDOWPOSCHANGED)
        );
        assert_eq!(
            window_rect(hwnd),
            Rect {
                left: 30,
                top: 40,
                right: 1054,
                bottom: 808
            }
        );
        let move_window = win!(
            "user32.dll",
            "MoveWindow",
            fn(usize, i32, i32, i32, i32, i32) -> i32
        );
        unsafe { move_window(hwnd, 0, 0, 640, 360, 1) };
        assert_eq!(
            client_rect(hwnd),
            Rect {
                left: 0,
                top: 0,
                right: 640,
                bottom: 360
            }
        );
        // A popup that covers the screen is full screen; its style can change.
        let set_long = win!("user32.dll", "SetWindowLongW", fn(usize, i32, i32) -> i32);
        let get_long = win!("user32.dll", "GetWindowLongW", fn(usize, i32) -> i32);
        unsafe {
            let old = set_long(hwnd, -16, (WS_OVERLAPPEDWINDOW) as i32);
            assert_eq!(old as u32, WS_POPUP);
            assert_eq!(get_long(hwnd, -16) as u32, WS_OVERLAPPEDWINDOW);
        }
        let caption = unsafe { win!("user32.dll", "GetSystemMetrics", fn(i32) -> i32)(4) };
        assert_eq!(client_rect(hwnd).bottom, 360 - caption);
        destroy_window(hwnd);
    }

    fn peek(hwnd: usize, min: u32, max: u32, remove: bool) -> Option<Msg> {
        let peek = win!(
            "user32.dll",
            "PeekMessageA",
            fn(*mut Msg, usize, u32, u32, u32) -> i32
        );
        let mut msg = Msg::default();
        (unsafe { peek(&mut msg, hwnd, min, max, remove as u32) } != 0).then_some(msg)
    }

    /// Empties this thread's queue, painting windows that ask.
    fn drain() {
        let validate = win!("user32.dll", "ValidateRect", fn(usize, *const Rect) -> i32);
        while let Some(msg) = peek(0, 0, 0, true) {
            if msg.message == WM_PAINT {
                unsafe { validate(msg.hwnd, ptr::null()) };
            }
        }
        seen();
    }

    fn posted_messages_are_filtered() {
        let hwnd = create_window(WS_POPUP, [0, 0, 100, 100]);
        drain();
        let post = win!(
            "user32.dll",
            "PostMessageA",
            fn(usize, u32, usize, isize) -> i32
        );
        let dispatch = win!("user32.dll", "DispatchMessageA", fn(*const Msg) -> isize);
        unsafe {
            assert_eq!(post(hwnd, WM_USER + 1, 5, 6), 1);
            assert_eq!(post(hwnd, WM_USER + 7, 0, 0), 1);
            assert_eq!(post(0, WM_USER + 3, 0, 0), 1);
            assert_eq!(post(0xBAD0, WM_USER, 0, 0), 0);
        }
        // Not removed, then removed.
        let msg = peek(0, 0, 0, false).unwrap();
        assert_eq!(
            (msg.hwnd, msg.message, msg.wparam, msg.lparam),
            (hwnd, WM_USER + 1, 5, 6)
        );
        assert_eq!(peek(0, 0, 0, true).unwrap().message, WM_USER + 1);
        // By range, and by window.
        assert_eq!(
            peek(0, WM_USER + 3, WM_USER + 3, true).unwrap().message,
            WM_USER + 3
        );
        assert_eq!(peek(usize::MAX, 0, 0, false), None, "only thread messages");
        let msg = peek(hwnd, 0, 0, true).unwrap();
        assert_eq!(msg.message, WM_USER + 7);
        assert_eq!(peek(0, 0, 0, true), None);
        unsafe { assert_eq!(dispatch(&msg), 0) };
        assert_eq!(seen(), [(hwnd, WM_USER + 7, 0, 0)]);
        unsafe {
            assert_eq!(
                dispatch(&Msg {
                    message: WM_USER + 2,
                    ..msg
                }),
                42
            )
        };
        destroy_window(hwnd);
    }

    fn quit_ends_the_queue() {
        drain();
        let quit = win!("user32.dll", "PostQuitMessage", fn(i32));
        let get = win!(
            "user32.dll",
            "GetMessageA",
            fn(*mut Msg, usize, u32, u32) -> i32
        );
        unsafe { quit(3) };
        let mut msg = Msg::default();
        unsafe { assert_eq!(get(&mut msg, 0, 0, 0), 0) };
        assert_eq!((msg.message, msg.wparam), (WM_QUIT, 3));
        assert_eq!(peek(0, 0, 0, true), None);
    }

    fn other_threads_send_messages() {
        let hwnd = create_window(WS_POPUP, [0, 0, 100, 100]);
        drain();
        let worker = thread::spawn(move || {
            let send = win!(
                "user32.dll",
                "SendMessageA",
                fn(usize, u32, usize, isize) -> isize
            );
            let post = win!(
                "user32.dll",
                "PostMessageA",
                fn(usize, u32, usize, isize) -> i32
            );
            unsafe {
                post(hwnd, WM_USER + 9, 1, 2);
                send(hwnd, WM_USER + 2, 0, 0)
            }
        });
        // The window's thread answers when it checks its messages.
        let start = Instant::now();
        let mut posted = None;
        while !worker.is_finished() && start.elapsed() < Duration::from_secs(5) {
            if let Some(msg) = peek(0, 0, 0, true)
                && msg.message == WM_USER + 9
            {
                posted = Some(msg);
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(worker.join().unwrap(), 42);
        assert!(
            seen()
                .iter()
                .any(|&(window, message, _, _)| window == hwnd && message == WM_USER + 2)
        );
        assert_eq!(
            posted
                .map(|msg| (msg.wparam, msg.lparam))
                .or_else(|| peek(0, 0, 0, true).map(|m| (m.wparam, m.lparam))),
            Some((1, 2))
        );
        destroy_window(hwnd);
    }

    fn sent_messages_are_answered_or_withdrawn() {
        let send = || {
            win!(
                "user32.dll",
                "SendMessageA",
                fn(usize, u32, usize, isize) -> isize
            )
        };
        // A window on another thread that won't check its messages for a
        // while, so SendMessage gives up and takes its message back.
        let (made, window) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let owner = thread::spawn(move || {
            let hwnd = create_window(WS_POPUP, [0, 0, 10, 10]);
            made.send(hwnd).unwrap();
            wait.recv().unwrap();
            for _ in 0..10 {
                peek(0, 0, 0, true);
            }
            destroy_window(hwnd);
        });
        let slow = window.recv().unwrap();
        let withdrawn = thread::spawn(move || {
            let mut text = [0_u8; 16];
            let start = Instant::now();
            let result = unsafe { send()(slow, WM_USER + 51, 16, text.as_mut_ptr() as isize) };
            (result, start.elapsed())
        });

        // A window on this thread whose answer takes longer than that, so
        // SendMessage waits for it.
        let hwnd = create_window(WS_POPUP, [0, 0, 10, 10]);
        drain();
        let answered = thread::spawn(move || unsafe { send()(hwnd, WM_USER + 50, 0, 0) });
        let start = Instant::now();
        while !answered.is_finished() && start.elapsed() < Duration::from_secs(15) {
            peek(0, 0, 0, true);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            answered.join().unwrap(),
            7,
            "the answer, though it was slow"
        );

        let (result, waited) = withdrawn.join().unwrap();
        assert_eq!(result, 0);
        assert!(waited >= Duration::from_secs(10), "{waited:?}");
        go.send(()).unwrap();
        owner.join().unwrap();
        assert!(
            !SEEN
                .lock()
                .unwrap()
                .iter()
                .any(|&(window, message, _, _)| window == slow && message == WM_USER + 51),
            "the withdrawn message never arrives"
        );
        destroy_window(hwnd);
    }

    fn quit_comes_whatever_the_range() {
        drain();
        let quit = win!("user32.dll", "PostQuitMessage", fn(i32));
        unsafe { quit(5) };
        let msg = peek(0, WM_USER, WM_USER, true).expect("WM_QUIT");
        assert_eq!((msg.message, msg.wparam), (WM_QUIT, 5));
        assert_eq!(peek(0, 0, 0, true), None);
    }

    fn window_filters_include_children() {
        let parent = create_window(WS_POPUP, [0, 0, 100, 100]);
        let create = win!(
            "user32.dll",
            "CreateWindowExA",
            fn(
                u32,
                *const u8,
                *const u8,
                u32,
                i32,
                i32,
                i32,
                i32,
                usize,
                usize,
                usize,
                usize,
            ) -> usize
        );
        let class = c(CLASS_NAME);
        let child = unsafe {
            create(
                0,
                class.as_ptr(),
                ptr::null(),
                WS_CHILD,
                0,
                0,
                10,
                10,
                parent,
                0,
                0,
                0,
            )
        };
        assert_ne!(child, 0);
        drain();
        let post = win!(
            "user32.dll",
            "PostMessageA",
            fn(usize, u32, usize, isize) -> i32
        );
        unsafe { assert_eq!(post(child, WM_USER + 4, 0, 0), 1) };
        let msg = peek(parent, 0, 0, true).expect("the child's message");
        assert_eq!((msg.hwnd, msg.message), (child, WM_USER + 4));
        destroy_window(parent);
    }

    fn get_message_refuses_a_missing_window() {
        let worker = thread::spawn(|| {
            let get = win!(
                "user32.dll",
                "GetMessageA",
                fn(*mut Msg, usize, u32, u32) -> i32
            );
            let mut msg = Msg::default();
            unsafe { get(&mut msg, 0xBAD0, 0, 0) }
        });
        let start = Instant::now();
        while !worker.is_finished() {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "GetMessage waits forever"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(worker.join().unwrap(), -1);
    }

    unsafe extern "C" {
        fn clock() -> u64;
    }

    fn filtered_waits_dont_spin() {
        let (ready, thread_id) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let post = win!(
                "user32.dll",
                "PostThreadMessageA",
                fn(u32, u32, usize, isize) -> i32
            );
            let get = win!(
                "user32.dll",
                "GetMessageA",
                fn(*mut Msg, usize, u32, u32) -> i32
            );
            let me = test_thread_id();
            // A message the wait doesn't want stays in the queue.
            unsafe { assert_eq!(post(me, WM_USER + 61, 0, 0), 1) };
            ready.send(me).unwrap();
            let mut msg = Msg::default();
            let cpu = unsafe { clock() };
            unsafe { assert_eq!(get(&mut msg, 0, WM_USER + 60, WM_USER + 60), 1) };
            let used = Duration::from_micros(unsafe { clock() } - cpu);
            assert_eq!(msg.message, WM_USER + 60);
            assert_eq!(
                peek(0, 0, 0, true).map(|msg| msg.message),
                Some(WM_USER + 61)
            );
            used
        });
        let target = thread_id.recv().unwrap();
        thread::sleep(Duration::from_millis(300));
        let post = win!(
            "user32.dll",
            "PostThreadMessageA",
            fn(u32, u32, usize, isize) -> i32
        );
        unsafe { assert_eq!(post(target, WM_USER + 60, 0, 0), 1) };
        let used = worker.join().unwrap();
        assert!(used < Duration::from_millis(100), "{used:?} of CPU time");
    }

    fn unchanged_positions_send_nothing() {
        let hwnd = create_window(WS_POPUP, [10, 20, 300, 200]);
        drain();
        let set_position = win!(
            "user32.dll",
            "SetWindowPos",
            fn(usize, usize, i32, i32, i32, i32, u32) -> i32
        );
        // SWP_NOZORDER | SWP_NOACTIVATE.
        unsafe { assert_eq!(set_position(hwnd, 0, 10, 20, 300, 200, 0x14), 1) };
        let same = messages();
        assert!(
            !same.contains(&WM_SIZE) && !same.contains(&WM_MOVE),
            "{same:x?}"
        );
        unsafe { assert_eq!(set_position(hwnd, 0, 50, 60, 300, 200, 0x14), 1) };
        let moved = messages();
        assert!(
            moved.contains(&WM_MOVE) && !moved.contains(&WM_SIZE),
            "{moved:x?}"
        );
        unsafe { assert_eq!(set_position(hwnd, 0, 50, 60, 320, 200, 0x14), 1) };
        let resized = messages();
        assert!(
            resized.contains(&WM_SIZE) && !resized.contains(&WM_MOVE),
            "{resized:x?}"
        );
        destroy_window(hwnd);
    }

    /// A new style keeps the window where it is but changes its client
    /// area, so SetWindowPos with SWP_FRAMECHANGED sends WM_SIZE and WM_MOVE.
    fn style_changes_resize_the_client_area() {
        let hwnd = create_window(WS_POPUP, [10, 20, 300, 200]);
        drain();
        let set_long = win!("user32.dll", "SetWindowLongW", fn(usize, i32, i32) -> i32);
        let set_position = win!(
            "user32.dll",
            "SetWindowPos",
            fn(usize, usize, i32, i32, i32, i32, u32) -> i32
        );
        let caption = unsafe { win!("user32.dll", "GetSystemMetrics", fn(i32) -> i32)(4) };
        assert!(caption > 0);
        unsafe { set_long(hwnd, -16, WS_OVERLAPPEDWINDOW as i32) };
        // SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED.
        unsafe { assert_eq!(set_position(hwnd, 0, 0, 0, 0, 0, 0x37), 1) };
        let changed = seen();
        let lparam_of = |message: u32| {
            changed
                .iter()
                .find(|&&(window, seen, _, _)| window == hwnd && seen == message)
                .map(|&(_, _, _, lparam)| lparam)
        };
        assert_eq!(
            lparam_of(WM_SIZE),
            Some(((200 - caption) as isize) << 16 | 300),
            "{changed:x?}"
        );
        assert_eq!(
            lparam_of(WM_MOVE),
            Some(((20 + caption) as isize) << 16 | 10),
            "{changed:x?}"
        );
        // Nothing changes the second time.
        unsafe { assert_eq!(set_position(hwnd, 0, 0, 0, 0, 0, 0x37), 1) };
        let same = messages();
        assert!(
            !same.contains(&WM_SIZE) && !same.contains(&WM_MOVE),
            "{same:x?}"
        );
        destroy_window(hwnd);
    }

    static LISTED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    unsafe extern "win64" fn list_window(hwnd: usize, _: isize) -> i32 {
        LISTED.lock().unwrap().push(hwnd);
        1
    }

    fn message_only_windows_hide() {
        register_class();
        let create = win!(
            "user32.dll",
            "CreateWindowExA",
            fn(
                u32,
                *const u8,
                *const u8,
                u32,
                i32,
                i32,
                i32,
                i32,
                usize,
                usize,
                usize,
                usize,
            ) -> usize
        );
        let class = c(CLASS_NAME);
        let title = c("Messages only");
        // HWND_MESSAGE.
        let hwnd = unsafe {
            create(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                10,
                10,
                -3_isize as usize,
                0,
                0,
                0,
            )
        };
        assert_ne!(hwnd, 0);
        let enumerate = win!(
            "user32.dll",
            "EnumWindows",
            fn(unsafe extern "win64" fn(usize, isize) -> i32, isize) -> i32
        );
        LISTED.lock().unwrap().clear();
        unsafe { enumerate(list_window, 0) };
        assert!(!LISTED.lock().unwrap().contains(&hwnd), "not listed");
        let find = win!(
            "user32.dll",
            "FindWindowA",
            fn(*const u8, *const u8) -> usize
        );
        unsafe { assert_ne!(find(ptr::null(), title.as_ptr()), hwnd, "not found") };
        let show = win!("user32.dll", "ShowWindow", fn(usize, i32) -> i32);
        let active = win!("user32.dll", "GetActiveWindow", fn() -> usize);
        unsafe {
            show(hwnd, 5);
            assert_ne!(active(), hwnd, "not activated");
        }
        drain();
        let post = win!(
            "user32.dll",
            "PostMessageA",
            fn(usize, u32, usize, isize) -> i32
        );
        // HWND_BROADCAST.
        unsafe { post(0xFFFF, WM_USER + 5, 0, 0) };
        while let Some(msg) = peek(0, 0, 0, true) {
            assert_ne!(msg.hwnd, hwnd, "no broadcasts");
        }
        destroy_window(hwnd);
    }

    fn kernel32<F: Copy>(name: &str) -> F {
        assert_eq!(size_of::<F>(), size_of::<usize>());
        let export = just_on_mac::windows::exports()
            .into_iter()
            .find(|export| export.dll == "kernel32.dll" && export.name == name)
            .unwrap_or_else(|| panic!("no kernel32!{name}"));
        unsafe { transmute_copy(&export.address) }
    }

    fn streams_share_their_memory() {
        type Write = unsafe extern "win64" fn(*mut c_void, *const u8, u32, *mut u32) -> i32;
        type Read = unsafe extern "win64" fn(*mut c_void, *mut u8, u32, *mut u32) -> i32;
        type Seek = unsafe extern "win64" fn(*mut c_void, i64, u32, *mut u64) -> i32;
        let create = win!(
            "ole32.dll",
            "CreateStreamOnHGlobal",
            fn(usize, i32, *mut *mut c_void) -> i32
        );
        let alloc: unsafe extern "win64" fn(u32, usize) -> *mut u8 = kernel32("GlobalAlloc");
        let free: unsafe extern "win64" fn(*mut u8) -> usize = kernel32("GlobalFree");
        let lock: unsafe extern "win64" fn(*mut u8) -> *mut u8 = kernel32("GlobalLock");
        let size: unsafe extern "win64" fn(*mut u8) -> usize = kernel32("GlobalSize");
        unsafe {
            // GMEM_MOVEABLE.
            let memory = alloc(2, 8);
            ptr::copy_nonoverlapping(b"abcdefgh".as_ptr(), lock(memory), 8);
            let mut stream = ptr::null_mut();
            assert_eq!(create(memory as usize, 0, &mut stream), 0);
            let write: Write = method(stream, 4);
            let read: Read = method(stream, 3);
            let seek: Seek = method(stream, 5);
            let mut buffer = [0_u8; 8];
            let mut count = 0;
            assert_eq!(read(stream, buffer.as_mut_ptr(), 8, &mut count), 0);
            assert_eq!(&buffer, b"abcdefgh");
            assert_eq!(seek(stream, 0, 0, ptr::null_mut()), 0);
            assert_eq!(write(stream, b"XY".as_ptr(), 2, &mut count), 0);
            assert_eq!(
                std::slice::from_raw_parts(lock(memory), 8),
                b"XYcdefgh",
                "writes reach the HGLOBAL"
            );
            // Past the end, it grows.
            assert_eq!(seek(stream, 0, 2, ptr::null_mut()), 0);
            assert_eq!(write(stream, b"ij".as_ptr(), 2, &mut count), 0);
            assert_eq!(seek(stream, 6, 0, ptr::null_mut()), 0);
            assert_eq!(read(stream, buffer.as_mut_ptr(), 8, &mut count), 1);
            assert_eq!(&buffer[..count as usize], b"ghij");
            assert_eq!(call_release(stream), 0);
            // Without fDeleteOnRelease, the HGLOBAL is still the game's, and
            // it grew with the stream.
            assert!(size(memory) >= 10);
            assert_eq!(std::slice::from_raw_parts(lock(memory), 10), b"XYcdefghij");
            assert_eq!(free(memory), 0);

            // Fixed memory can't move from under the game's pointer: the
            // stream grows a copy, and the game's keeps what fit.
            let memory = alloc(0, 2);
            ptr::copy_nonoverlapping(b"ab".as_ptr(), memory, 2);
            assert_eq!(create(memory as usize, 0, &mut stream), 0);
            let write: Write = method(stream, 4);
            assert_eq!(seek(stream, 0, 2, ptr::null_mut()), 0);
            assert_eq!(write(stream, b"cd".as_ptr(), 2, &mut count), 0);
            assert_eq!(seek(stream, 0, 0, ptr::null_mut()), 0);
            assert_eq!(read(stream, buffer.as_mut_ptr(), 8, &mut count), 1);
            assert_eq!(&buffer[..count as usize], b"abcd");
            assert_eq!(call_release(stream), 0);
            assert_eq!(std::slice::from_raw_parts(memory, 2), b"ab");
            assert_eq!(free(memory), 0);

            // With it, the last Release frees it.
            let memory = alloc(2, 4);
            assert_eq!(create(memory as usize, 1, &mut stream), 0);
            assert_eq!(call_release(stream), 0);
        }
    }

    // ---- Input from AppKit ----

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point {
        x: f64,
        y: f64,
    }

    fn app() -> Id {
        unsafe { send!(class("NSApplication"), "sharedApplication") }
    }

    /// Posts a key event, as if the keyboard sent it.
    fn post_key(down: bool, key_code: u16, characters: &str, flags: u64) {
        unsafe {
            let event = send!(class("NSEvent"),
                "keyEventWithType:location:modifierFlags:timestamp:windowNumber:context:characters:charactersIgnoringModifiers:isARepeat:keyCode:",
                if down { 10_u64 } else { 11 } => u64, Point { x: 0.0, y: 0.0 } => Point, flags => u64,
                0.0_f64 => f64, 0_isize => isize, ptr::null_mut::<c_void>() => Id,
                string(characters) => Id, string(characters) => Id, false => bool, key_code => u16);
            assert!(!event.is_null());
            send!(app(), "postEvent:atStart:", event => Id, false => bool; ());
        }
    }

    /// Posts a modifier key's change, as if the keyboard sent it.
    fn post_flags(key_code: u16, flags: u64) {
        unsafe {
            let event = send!(class("NSEvent"),
                "keyEventWithType:location:modifierFlags:timestamp:windowNumber:context:characters:charactersIgnoringModifiers:isARepeat:keyCode:",
                12_u64 => u64, Point { x: 0.0, y: 0.0 } => Point, flags => u64,
                0.0_f64 => f64, 0_isize => isize, ptr::null_mut::<c_void>() => Id,
                string("") => Id, string("") => Id, false => bool, key_code => u16);
            assert!(!event.is_null());
            send!(app(), "postEvent:atStart:", event => Id, false => bool; ());
        }
    }

    fn modifiers_without_side_bits() {
        let hwnd = focused_window();
        // Shift, and 0x100, which AppKit sets on every event, but neither
        // side's bit.
        post_flags(0x38, (1 << 17) | 0x100);
        let down = next_message(hwnd, &[WM_KEYDOWN, WM_KEYUP]).expect("a key message");
        assert_eq!(
            (down.message, down.wparam),
            (WM_KEYDOWN, 0x10),
            "Shift down"
        );
        post_flags(0x38, 0x100);
        let up = next_message(hwnd, &[WM_KEYDOWN, WM_KEYUP]).expect("a key message");
        assert_eq!((up.message, up.wparam), (WM_KEYUP, 0x10), "Shift up");
        destroy_window(hwnd);
    }

    /// A window that has the keyboard.
    fn focused_window() -> usize {
        let hwnd = create_window(WS_POPUP, [0, 0, 100, 100]);
        let focus = win!("user32.dll", "SetFocus", fn(usize) -> usize);
        unsafe { focus(hwnd) };
        drain();
        hwnd
    }

    /// The next message for `hwnd` of one of these kinds.
    fn next_message(hwnd: usize, kinds: &[u32]) -> Option<Msg> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            match peek(0, 0, 0, true) {
                Some(msg) if msg.hwnd == hwnd && kinds.contains(&msg.message) => return Some(msg),
                Some(_) => {}
                None => thread::sleep(Duration::from_millis(1)),
            }
        }
        None
    }

    fn key_presses_become_messages() {
        let hwnd = focused_window();
        let key_state = win!("user32.dll", "GetKeyState", fn(i32) -> i16);
        let translate = win!("user32.dll", "TranslateMessage", fn(*const Msg) -> i32);
        post_key(true, 0x00, "a", 0);
        let down = next_message(hwnd, &[WM_KEYDOWN]).expect("WM_KEYDOWN");
        assert_eq!(down.wparam, b'A' as usize);
        assert_eq!(down.lparam, 1 | (0x1E << 16));
        unsafe {
            assert!(key_state(b'A' as i32) < 0);
            assert_eq!(translate(&down), 1);
        }
        let typed = next_message(hwnd, &[WM_CHAR]).expect("WM_CHAR");
        assert_eq!(typed.wparam, 'a' as usize);
        post_key(false, 0x00, "a", 0);
        let up = next_message(hwnd, &[WM_KEYUP]).expect("WM_KEYUP");
        assert_eq!(up.lparam as u32, 1 | (0x1E << 16) | (3 << 30));
        unsafe { assert!(key_state(b'A' as i32) >= 0) };

        // Arrow keys are extended, and type nothing.
        post_key(true, 0x7E, "\u{F700}", 1 << 23);
        let arrow = next_message(hwnd, &[WM_KEYDOWN]).expect("the up arrow");
        assert_eq!(arrow.wparam, 0x26);
        assert_ne!(arrow.lparam & (1 << 24), 0);
        unsafe { translate(&arrow) };
        post_key(false, 0x7E, "\u{F700}", 1 << 23);
        assert!(next_message(hwnd, &[WM_KEYUP]).is_some());
        assert!(seen().iter().all(|&(_, message, _, _)| message != WM_CHAR));
        destroy_window(hwnd);
    }

    /// c_dfDIKeyboard: 256 optional keys, each at its own number.
    fn keyboard_format() -> (Vec<u8>, Vec<u8>) {
        let key = Box::leak(Box::new(GUID_KEY));
        let mut objects = Vec::new();
        for index in 0..256_u32 {
            objects.extend((key as *const _ as usize).to_le_bytes());
            objects.extend(index.to_le_bytes());
            objects.extend((0x8000_000C_u32 | (index << 8)).to_le_bytes());
            objects.extend(0_u32.to_le_bytes());
            objects.extend(0_u32.to_le_bytes());
        }
        let format = data_format(256, 256, &objects);
        (format, objects)
    }

    /// A DIDATAFORMAT for objects of 24 bytes each.
    fn data_format(size: u32, count: u32, objects: &[u8]) -> Vec<u8> {
        let mut format = Vec::new();
        format.extend(32_u32.to_le_bytes());
        format.extend(24_u32.to_le_bytes());
        format.extend(0_u32.to_le_bytes());
        format.extend(size.to_le_bytes());
        format.extend(count.to_le_bytes());
        format.extend(0_u32.to_le_bytes());
        format.extend((objects.as_ptr() as usize).to_le_bytes());
        format
    }

    struct Devices {
        input: *mut c_void,
    }

    impl Devices {
        fn new() -> Devices {
            let create = win!(
                "dinput8.dll",
                "DirectInput8Create",
                fn(usize, u32, *const [u8; 16], *mut *mut c_void, usize) -> i32
            );
            let interface = guid(
                0xBF79_8030,
                0x483A,
                0x4DA2,
                [0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00],
            );
            let mut input = ptr::null_mut();
            unsafe { assert_eq!(create(0, 0x0800, &interface, &mut input, 0), 0) };
            Devices { input }
        }

        fn device(&self, guid: &[u8; 16]) -> *mut c_void {
            let mut device = ptr::null_mut();
            unsafe {
                let create: unsafe extern "win64" fn(
                    *mut c_void,
                    *const [u8; 16],
                    *mut *mut c_void,
                    usize,
                ) -> i32 = method(self.input, 3);
                assert_eq!(create(self.input, guid, &mut device, 0), 0);
            }
            device
        }
    }

    impl Drop for Devices {
        fn drop(&mut self) {
            unsafe { call_release(self.input) };
        }
    }

    /// Sets up a device for the background, with a buffer, and acquires it.
    unsafe fn acquire(device: *mut c_void, hwnd: usize, format: &[u8]) {
        unsafe {
            let set_format: unsafe extern "win64" fn(*mut c_void, *const u8) -> i32 =
                method(device, 11);
            let cooperate: unsafe extern "win64" fn(*mut c_void, usize, u32) -> i32 =
                method(device, 13);
            let set_property: unsafe extern "win64" fn(*mut c_void, usize, *const u32) -> i32 =
                method(device, 6);
            let acquire: unsafe extern "win64" fn(*mut c_void) -> i32 = method(device, 7);
            assert_eq!(
                acquire(device),
                0x8007_0057_u32 as i32,
                "no data format yet"
            );
            assert_eq!(set_format(device, format.as_ptr()), 0);
            // DISCL_BACKGROUND | DISCL_NONEXCLUSIVE.
            assert_eq!(cooperate(device, hwnd, 8 | 2), 0);
            // DIPROPDWORD: the header (size, header size, object, how), then 16.
            let buffer = [20, 16, 0, 0, 16];
            assert_eq!(set_property(device, 1, buffer.as_ptr()), 0);
            assert_eq!(acquire(device), 0);
            assert_eq!(acquire(device), 1, "already");
        }
    }

    unsafe fn device_data(device: *mut c_void) -> Vec<[u32; 4]> {
        unsafe {
            let get: unsafe extern "win64" fn(*mut c_void, u32, *mut u8, *mut u32, u32) -> i32 =
                method(device, 10);
            let mut buffer = [0_u8; 24 * 16];
            let mut count = 16;
            assert!(get(device, 24, buffer.as_mut_ptr(), &mut count, 0) >= 0);
            buffer
                .chunks(24)
                .take(count as usize)
                .map(|event| {
                    std::array::from_fn(|i| {
                        u32::from_le_bytes(event[i * 4..i * 4 + 4].try_into().unwrap())
                    })
                })
                .collect()
        }
    }

    fn direct_input_reads_the_keyboard() {
        let hwnd = focused_window();
        let devices = Devices::new();
        let keyboard = devices.device(&GUID_SYS_KEYBOARD);
        let (format, _objects) = keyboard_format();
        unsafe {
            acquire(keyboard, hwnd, &format);
            let get_state: unsafe extern "win64" fn(*mut c_void, u32, *mut u8) -> i32 =
                method(keyboard, 9);
            let mut keys = [0_u8; 256];
            assert_eq!(get_state(keyboard, 256, keys.as_mut_ptr()), 0);
            assert_eq!(keys[0x11], 0);
            post_key(true, 0x0D, "w", 0);
            next_message(hwnd, &[WM_KEYDOWN]).expect("W down");
            assert_eq!(get_state(keyboard, 256, keys.as_mut_ptr()), 0);
            assert_eq!(keys[0x11], 0x80, "DIK_W");
            assert_eq!(
                get_state(keyboard, 255, keys.as_mut_ptr()),
                0x8007_0057_u32 as i32,
                "the wrong size"
            );
            post_key(false, 0x0D, "w", 0);
            next_message(hwnd, &[WM_KEYUP]).expect("W up");
            let events = device_data(keyboard);
            assert_eq!(events.len(), 2, "{events:x?}");
            assert_eq!((events[0][0], events[0][1]), (0x11, 0x80));
            assert_eq!((events[1][0], events[1][1]), (0x11, 0));
            assert!(events[1][3] > events[0][3], "in order");
            assert!(device_data(keyboard).is_empty());
            let unacquire: unsafe extern "win64" fn(*mut c_void) -> i32 = method(keyboard, 8);
            assert_eq!(unacquire(keyboard), 0);
            assert_eq!(
                get_state(keyboard, 256, keys.as_mut_ptr()),
                0x8007_000C_u32 as i32
            );
            assert_eq!(call_release(keyboard), 0);
        }
        drop(devices);
        destroy_window(hwnd);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreateMouseEvent(
            source: *mut c_void,
            kind: u32,
            position: Point,
            button: u32,
        ) -> *mut c_void;
        fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
        fn CFRelease(object: *mut c_void);
    }

    /// Posts a mouse event that moved by (dx, dy).
    fn post_mouse(kind: u32, dx: i64, dy: i64) {
        unsafe {
            let event = CGEventCreateMouseEvent(ptr::null_mut(), kind, Point { x: 5.0, y: 5.0 }, 0);
            // kCGMouseEventDeltaX and kCGMouseEventDeltaY.
            CGEventSetIntegerValueField(event, 4, dx);
            CGEventSetIntegerValueField(event, 5, dy);
            let ns_event = send!(class("NSEvent"), "eventWithCGEvent:", event => *mut c_void);
            CFRelease(event);
            send!(app(), "postEvent:atStart:", ns_event => Id, false => bool; ());
        }
    }

    fn direct_input_reads_the_mouse() {
        let hwnd = focused_window();
        let devices = Devices::new();
        let mouse = devices.device(&GUID_SYS_MOUSE);
        // c_dfDIMouse: X, Y and the wheel, then four buttons.
        let axes = Box::leak(Box::new([GUID_X_AXIS, GUID_Y_AXIS, GUID_Z_AXIS]));
        let mut objects = Vec::new();
        for (index, offset) in [0_u32, 4, 8, 12, 13, 14, 15].into_iter().enumerate() {
            let guid = if index < 3 {
                &axes[index] as *const _ as usize
            } else {
                0
            };
            let kind: u32 = if index < 3 { 0x03 } else { 0x0C }
                | 0x00FF_FF00
                | if index >= 2 { 0x8000_0000 } else { 0 };
            objects.extend(guid.to_le_bytes());
            objects.extend(offset.to_le_bytes());
            objects.extend(kind.to_le_bytes());
            objects.extend(0_u32.to_le_bytes());
            objects.extend(0_u32.to_le_bytes());
        }
        let format = data_format(16, 7, &objects);
        unsafe {
            acquire(mouse, hwnd, &format);
            post_mouse(5, 7, -3);
            post_mouse(5, 2, 0);
            // Let AppKit's events through.
            for _ in 0..20 {
                peek(0, 0, 0, true);
                thread::sleep(Duration::from_millis(2));
            }
            let get_state: unsafe extern "win64" fn(*mut c_void, u32, *mut i32) -> i32 =
                method(mouse, 9);
            let mut state = [0_i32; 4];
            assert_eq!(get_state(mouse, 16, state.as_mut_ptr()), 0);
            assert_eq!(&state[..3], &[9, -3, 0], "the movement since last time");
            assert_eq!(get_state(mouse, 16, state.as_mut_ptr()), 0);
            assert_eq!(&state[..3], &[0, 0, 0]);
            let events = device_data(mouse);
            let moves: Vec<(u32, i32)> = events
                .iter()
                .map(|event| (event[0], event[1] as i32))
                .collect();
            assert_eq!(moves, [(0, 7), (4, -3), (0, 2)]);
            assert_eq!(
                events[0][3], events[1][3],
                "X and Y from one event share a number"
            );
            call_release(mouse);
        }
        drop(devices);
        destroy_window(hwnd);
    }

    fn direct_input_lists_devices() {
        let devices = Devices::new();
        static FOUND: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());
        unsafe extern "win64" fn found(instance: *const u8, reference: usize) -> i32 {
            assert_eq!(reference, 99);
            let kind = unsafe { *instance.add(36).cast::<u32>() };
            let name = unsafe { std::ffi::CStr::from_ptr(instance.add(40).cast()) }
                .to_string_lossy()
                .into_owned();
            FOUND.lock().unwrap().push((kind & 0xFF, name));
            1
        }
        unsafe {
            let enumerate: unsafe extern "win64" fn(*mut c_void, u32, usize, usize, u32) -> i32 =
                method(devices.input, 4);
            assert_eq!(
                enumerate(devices.input, 0, found as *const () as usize, 99, 0),
                0
            );
            assert_eq!(
                *FOUND.lock().unwrap(),
                [(0x12, "Mouse".into()), (0x13, "Keyboard".into())]
            );
            FOUND.lock().unwrap().clear();
            // DI8DEVCLASS_GAMECTRL: controllers are XInput's.
            assert_eq!(
                enumerate(devices.input, 4, found as *const () as usize, 99, 0),
                0
            );
            assert!(FOUND.lock().unwrap().is_empty());
            let create: unsafe extern "win64" fn(
                *mut c_void,
                *const [u8; 16],
                *mut *mut c_void,
                usize,
            ) -> i32 = method(devices.input, 3);
            let mut device = ptr::null_mut();
            assert_eq!(
                create(devices.input, &[1; 16], &mut device, 0),
                0x8004_0154_u32 as i32
            );
        }
    }

    fn controllers_are_optional() {
        let get = win!(
            "xinput9_1_0.dll",
            "XInputGetState",
            fn(u32, *mut XInputState) -> u32
        );
        let set = win!(
            "xinput1_3.dll",
            "XInputSetState",
            fn(u32, *const [u16; 2]) -> u32
        );
        let mut state = XInputState::default();
        unsafe {
            let first = get(0, &mut state);
            assert!(first == 0 || first == 1167, "{first}");
            if first == 0 {
                println!("  a controller is connected: {state:?}");
                assert_eq!(set(0, &[0, 0]), 0);
            }
            assert_eq!(get(4, &mut state), 1167);
            assert_eq!(get(0, ptr::null_mut()), 87);
            assert_eq!(win!("winmm.dll", "joyGetNumDevs", fn() -> u32)(), 16);
            let mut info = [0_u32; 13];
            info[0] = 52;
            let joystick = win!("winmm.dll", "joyGetPosEx", fn(usize, *mut [u32; 13]) -> u32);
            assert_eq!(joystick(20, &mut info), 2);
        }
    }

    // ---- GDI, the display and settings ----

    fn gdi_draws_in_memory() {
        let create_dc = win!("gdi32.dll", "CreateCompatibleDC", fn(usize) -> usize);
        let dib = win!(
            "gdi32.dll",
            "CreateDIBSection",
            fn(usize, *const u8, u32, *mut *mut u8, usize, u32) -> usize
        );
        let select = win!("gdi32.dll", "SelectObject", fn(usize, usize) -> usize);
        let set_pixel = win!("gdi32.dll", "SetPixel", fn(usize, i32, i32, u32) -> u32);
        let get_pixel = win!("gdi32.dll", "GetPixel", fn(usize, i32, i32) -> u32);
        let stretch = win!(
            "gdi32.dll",
            "StretchBlt",
            fn(usize, i32, i32, i32, i32, usize, i32, i32, i32, i32, u32) -> i32
        );
        let get_bits = win!(
            "gdi32.dll",
            "GetDIBits",
            fn(usize, usize, u32, u32, *mut u8, *mut u8, u32) -> i32
        );
        let caps = win!("gdi32.dll", "GetDeviceCaps", fn(usize, i32) -> i32);
        let delete_dc = win!("gdi32.dll", "DeleteDC", fn(usize) -> i32);
        let delete = win!("gdi32.dll", "DeleteObject", fn(usize) -> i32);
        let header = |width: i32, height: i32, bits: u16| {
            let mut info = [0_u8; 44];
            info[..4].copy_from_slice(&40_u32.to_le_bytes());
            info[4..8].copy_from_slice(&width.to_le_bytes());
            info[8..12].copy_from_slice(&height.to_le_bytes());
            info[12..14].copy_from_slice(&1_u16.to_le_bytes());
            info[14..16].copy_from_slice(&bits.to_le_bytes());
            info
        };
        unsafe {
            let (small, large) = (create_dc(0), create_dc(0));
            let mut pixels = ptr::null_mut();
            // Top-down, 4 by 4.
            let source = dib(small, header(4, -4, 32).as_ptr(), 0, &mut pixels, 0, 0);
            assert!(!pixels.is_null());
            let old = select(small, source);
            assert_ne!(old, 0);
            assert_eq!(set_pixel(small, 1, 2, 0x0011_2233), 0x0011_2233);
            assert_eq!(
                std::slice::from_raw_parts(pixels.add(2 * 16 + 4), 4),
                &[0x11, 0x22, 0x33, 0]
            );
            assert_eq!(get_pixel(small, 1, 2), 0x0011_2233);
            assert_eq!(get_pixel(small, 9, 9), 0xFFFF_FFFF);
            assert_eq!(caps(small, 12), 32);
            let mut unused = ptr::null_mut();
            let target = dib(large, header(8, 8, 32).as_ptr(), 0, &mut unused, 0, 0);
            select(large, target);
            assert_eq!(
                stretch(large, 0, 0, 8, 8, small, 0, 0, 4, 4, 0x00CC_0020),
                1
            );
            for (x, y) in [(2, 4), (3, 5), (2, 5)] {
                assert_eq!(get_pixel(large, x, y), 0x0011_2233);
            }
            assert_eq!(get_pixel(large, 4, 4), 0);
            // Into a 24-bit, bottom-up copy.
            let mut info = header(8, 8, 24);
            let mut bits = vec![0_u8; 8 * 24];
            assert_eq!(
                get_bits(large, target, 0, 8, bits.as_mut_ptr(), info.as_mut_ptr(), 0),
                8
            );
            // Row 4 from the top is scan line 3 from the bottom.
            assert_eq!(&bits[3 * 24 + 2 * 3..3 * 24 + 3 * 3], &[0x11, 0x22, 0x33]);
            select(small, old);
            assert_eq!(delete(source), 1);
            assert_eq!(delete(target), 1);
            assert_eq!(delete_dc(small), 1);
            assert_eq!(delete_dc(large), 1);
            assert_eq!(delete_dc(small), 0);
            let stock = win!("gdi32.dll", "GetStockObject", fn(i32) -> usize)(4);
            assert_eq!(delete(stock), 1, "stock objects stay");
            // The screen.
            let screen = win!("user32.dll", "GetDC", fn(usize) -> usize)(0);
            assert_eq!(caps(screen, 8), current_mode().width as i32);
            assert_eq!(caps(screen, 121), 2, "it has a gamma ramp");
            assert_eq!(
                win!("user32.dll", "ReleaseDC", fn(usize, usize) -> i32)(0, screen),
                1
            );
        }
    }

    fn dxgi_full_screen_covers_the_screen() {
        let style = win!("user32.dll", "GetWindowLongPtrW", fn(usize, i32) -> usize);
        let hwnd = create_window(WS_OVERLAPPEDWINDOW, [40, 60, 400, 300]);
        let before = window_rect(hwnd);
        let desktop = desktop_mode();
        set_swap_chain_target(
            hwnd,
            WindowTarget::FullScreen(Some((desktop.width, desktop.height))),
        );
        let rect = window_rect(hwnd);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (0, 0, desktop.width as i32, desktop.height as i32)
        );
        assert_eq!(client_rect(hwnd), rect, "no title bar");
        let full = unsafe { style(hwnd, -16) } as u32;
        assert_eq!(full & WS_CAPTION, 0);
        assert_ne!(full & WS_POPUP, 0);
        // Only once it's shown.
        assert!(!user32::is_full_screen(hwnd));
        let show = win!("user32.dll", "ShowWindow", fn(usize, i32) -> i32);
        // SW_SHOWNOACTIVATE.
        unsafe { show(hwnd, 4) };
        assert!(user32::is_full_screen(hwnd));
        // Leaving full screen puts the window back.
        set_swap_chain_target(hwnd, WindowTarget::Windowed);
        assert!(!user32::is_full_screen(hwnd));
        assert_eq!(window_rect(hwnd), before);
        assert_eq!(unsafe { style(hwnd, -16) } as u32 & WS_CAPTION, WS_CAPTION);
        set_swap_chain_target(hwnd, WindowTarget::FullScreen(None));
        assert!(user32::is_full_screen(hwnd));
        destroy_window(hwnd);
        assert!(!user32::is_full_screen(hwnd), "a window that's gone");
    }

    fn dxgi_full_screen_keeps_the_mode_unless_asked() {
        let desktop = desktop_mode();
        let covers = |hwnd: usize, width: u32, height: u32| {
            let rect = window_rect(hwnd);
            assert_eq!(
                (rect.left, rect.top, rect.right, rect.bottom),
                (0, 0, width as i32, height as i32)
            );
        };
        let hwnd = create_window(WS_OVERLAPPEDWINDOW, [40, 60, 400, 300]);
        let before = window_rect(hwnd);
        // A swap chain that may not switch modes covers the desktop.
        set_swap_chain_target(hwnd, WindowTarget::FullScreen(None));
        let mode = current_mode();
        assert_eq!((mode.width, mode.height), (desktop.width, desktop.height));
        covers(hwnd, desktop.width, desktop.height);
        set_swap_chain_target(hwnd, WindowTarget::Windowed);
        assert_eq!(window_rect(hwnd), before);
        // One that may switches, and switches back when it leaves.
        set_swap_chain_target(hwnd, WindowTarget::FullScreen(Some((640, 480))));
        let mode = current_mode();
        assert_eq!((mode.width, mode.height), (640, 480));
        covers(hwnd, 640, 480);
        set_swap_chain_target(hwnd, WindowTarget::Windowed);
        let mode = current_mode();
        assert_eq!((mode.width, mode.height), (desktop.width, desktop.height));
        assert_eq!(window_rect(hwnd), before);
        destroy_window(hwnd);
    }

    fn leaving_full_screen_keeps_the_games_rect() {
        // As on Windows, the window goes back exactly where the game had
        // it: with its title bar above the screen, or wider than the screen,
        // as Just Cause 3 makes one.
        let desktop = desktop_mode();
        let wide = desktop.width as i32 * 2;
        for [left, top, width, height] in [[100, -20, 640, 480], [-660, 10, wide, 775]] {
            let hwnd = create_window(WS_OVERLAPPEDWINDOW, [left, top, width, height]);
            let before = window_rect(hwnd);
            set_swap_chain_target(hwnd, WindowTarget::FullScreen(None));
            set_swap_chain_target(hwnd, WindowTarget::Windowed);
            assert_eq!(window_rect(hwnd), before);
            destroy_window(hwnd);
        }
    }

    fn the_first_window_asks_to_come_forward() {
        let start = Instant::now();
        let at = |millis: u64| start + Duration::from_millis(millis);
        let mut activation = FirstActivation::default();
        assert!(!activation.should_ask(at(0), false), "no window yet");
        activation.shown(at(0));
        // macOS said no, so it asks again now and then.
        assert!(!activation.should_ask(at(100), false));
        assert!(activation.should_ask(at(300), false));
        assert!(!activation.should_ask(at(400), false));
        assert!(activation.should_ask(at(600), false));
        // Once the app is active, the player may switch away.
        assert!(!activation.should_ask(at(700), true));
        assert!(!activation.should_ask(at(2000), false));
        // And it gives up after a while.
        let mut refused = FirstActivation::default();
        refused.shown(at(0));
        assert!(refused.should_ask(at(9_900), false));
        assert!(!refused.should_ask(at(10_500), false));
        assert!(!refused.should_ask(at(20_000), false));
    }

    fn another_window_is_in_front_when_the_games_isnt() {
        let foreground = win!("user32.dll", "GetForegroundWindow", fn() -> usize);
        let desktop = win!("user32.dll", "GetDesktopWindow", fn() -> usize);
        let bring_forward = win!("user32.dll", "SetForegroundWindow", fn(usize) -> i32);
        let hwnd = create_window(WS_OVERLAPPEDWINDOW, [40, 60, 400, 300]);
        unsafe {
            assert_eq!(bring_forward(hwnd), 1);
            assert_eq!(foreground(), hwnd);
        }
        destroy_window(hwnd);
        // Just Cause 3 leaves full screen for good if there's none.
        unsafe {
            assert_ne!(foreground(), 0);
            assert_eq!(foreground(), desktop());
        }
        // And games that ask whose window is in front hear it isn't theirs.
        let owner = win!(
            "user32.dll",
            "GetWindowThreadProcessId",
            fn(usize, *mut u32) -> u32
        );
        let mut process = 0;
        unsafe {
            assert_ne!(owner(foreground(), &mut process), 0);
            assert_ne!(owner(foreground(), ptr::null_mut()), test_thread_id());
        }
        assert_ne!(process, 0);
        assert_ne!(process, std::process::id());
    }

    fn switching_apps_goes_as_on_windows() {
        let show = win!("user32.dll", "ShowWindow", fn(usize, i32) -> i32);
        let bring_forward = win!("user32.dll", "SetForegroundWindow", fn(usize) -> i32);
        let iconic = win!("user32.dll", "IsIconic", fn(usize) -> i32);
        let desktop = win!("user32.dll", "GetDesktopWindow", fn() -> usize);
        let hwnd = create_window(WS_OVERLAPPEDWINDOW, [40, 60, 400, 300]);
        unsafe {
            show(hwnd, 5);
            assert_eq!(bring_forward(hwnd), 1);
        }
        drain();
        let activation = |seen: Vec<(usize, u32, usize, isize)>| -> Vec<u32> {
            seen.into_iter()
                .filter(|&(of, message, _, _)| {
                    of == hwnd
                        && [
                            WM_NCACTIVATE,
                            WM_ACTIVATE,
                            WM_ACTIVATEAPP,
                            WM_SETFOCUS,
                            WM_KILLFOCUS,
                        ]
                        .contains(&message)
                })
                .map(|(_, message, _, _)| message)
                .collect()
        };
        AT_ACTIVATEAPP.lock().unwrap().clear();

        // Leaving: the window is told it isn't active, then the program,
        // then it loses the focus. By then, another window is in front.
        user32::testing::app_activated(false);
        assert_eq!(
            activation(seen()),
            [WM_NCACTIVATE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_KILLFOCUS]
        );
        assert_eq!(
            AT_ACTIVATEAPP.lock().unwrap().pop(),
            Some((unsafe { desktop() }, 0))
        );
        // The game minimises its window while the player is away.
        unsafe { show(hwnd, 6) };
        user32::testing::run_deferred();
        assert_eq!(unsafe { iconic(hwnd) }, 1, "it stays minimised");
        seen();

        // Coming back: the program hears first, with its window already in
        // front and no longer minimised, as after Alt-Tab.
        user32::testing::app_activated(true);
        assert_eq!(
            activation(seen()),
            [WM_ACTIVATEAPP, WM_NCACTIVATE, WM_ACTIVATE, WM_SETFOCUS]
        );
        assert_eq!(AT_ACTIVATEAPP.lock().unwrap().pop(), Some((hwnd, 0)));

        // A window the game minimises just after the player came back comes
        // back: the game may only now be handling the player leaving.
        unsafe { show(hwnd, 6) };
        assert_eq!(unsafe { iconic(hwnd) }, 1);
        user32::testing::run_deferred();
        assert_eq!(unsafe { iconic(hwnd) }, 0, "restored");
        // Only that once: a minimise after, such as the player's, stays.
        unsafe { show(hwnd, 6) };
        user32::testing::run_deferred();
        assert_eq!(unsafe { iconic(hwnd) }, 1, "the player's minimise stays");
        unsafe { show(hwnd, 9) };
        destroy_window(hwnd);
        drain();
    }

    /// The windows DXGI took out of full screen, and whether each was
    /// minimised by then, before the game heard WM_SIZE for it.
    static LEFT: Mutex<Vec<(usize, bool)>> = Mutex::new(Vec::new());

    fn note_left(hwnd: usize) {
        const SIZE_MINIMIZED: usize = 1;
        let sized = SEEN.lock().unwrap().iter().any(|&(of, message, kind, _)| {
            of == hwnd && message == WM_SIZE && kind == SIZE_MINIMIZED
        });
        LEFT.lock()
            .unwrap()
            .push((hwnd, user32::is_minimized(hwnd) && !sized));
    }

    fn leaving_full_screen_reaches_every_thread() {
        user32::set_full_screen_left(note_left);
        let show = win!("user32.dll", "ShowWindow", fn(usize, i32) -> i32);
        let bring_forward = win!("user32.dll", "SetForegroundWindow", fn(usize) -> i32);
        let iconic = win!("user32.dll", "IsIconic", fn(usize) -> i32);
        let here = create_window(WS_OVERLAPPEDWINDOW, [40, 60, 400, 300]);
        let before = window_rect(here);
        unsafe { show(here, 5) };
        set_swap_chain_target(here, WindowTarget::FullScreen(None));
        // A full-screen window on a thread that isn't checking its messages.
        let (made, window) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let owner = thread::spawn(move || {
            let hwnd = create_window(WS_OVERLAPPEDWINDOW, [50, 70, 300, 200]);
            let before = window_rect(hwnd);
            unsafe { show(hwnd, 4) };
            set_swap_chain_target(hwnd, WindowTarget::FullScreen(None));
            made.send(hwnd).unwrap();
            wait.recv().unwrap();
            let start = Instant::now();
            while !LEFT.lock().unwrap().iter().any(|&(left, _)| left == hwnd)
                && start.elapsed() < Duration::from_secs(5)
            {
                peek(0, 0, 0, true);
                thread::sleep(Duration::from_millis(1));
            }
            let heard: Vec<u32> = seen()
                .into_iter()
                .filter(|&(of, message, _, _)| {
                    of == hwnd
                        && [WM_NCACTIVATE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_KILLFOCUS]
                            .contains(&message)
                })
                .map(|(_, message, _, _)| message)
                .collect();
            let result = (
                hwnd,
                unsafe { iconic(hwnd) },
                window_rect(hwnd) == before,
                heard,
            );
            destroy_window(hwnd);
            result
        });
        let there = window.recv().unwrap();
        // The other thread's window is the active one.
        unsafe { assert_eq!(bring_forward(there), 1) };
        LEFT.lock().unwrap().clear();
        AT_SIZE.lock().unwrap().clear();

        // Leaving doesn't wait for that thread.
        let start = Instant::now();
        user32::testing::app_activated(false);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
        // This thread's window is minimised before its swap chain hears.
        assert_eq!(*LEFT.lock().unwrap(), [(here, true)]);
        assert_eq!(unsafe { iconic(here) }, 1);
        assert!(!user32::is_full_screen(here));
        assert_eq!(window_rect(here), before);
        // The game hears it put back and minimised only once it's minimised
        // and its swap chain knows it left.
        let sizes = sizes_of(here);
        assert!(sizes.len() >= 2, "{sizes:?}");
        assert!(sizes.iter().all(|&size| size == (1, true)), "{sizes:?}");

        // The other leaves once its thread checks its messages, after
        // hearing that it's no longer active.
        go.send(()).unwrap();
        let (hwnd, minimised, kept, heard) = owner.join().unwrap();
        assert_eq!(hwnd, there);
        assert!(LEFT.lock().unwrap().contains(&(there, true)));
        assert_eq!(minimised, 1);
        assert!(kept, "back where it was");
        let sizes = sizes_of(there);
        assert!(sizes.len() >= 2, "{sizes:?}");
        assert!(sizes.iter().all(|&size| size == (1, true)), "{sizes:?}");
        assert!(
            heard.ends_with(&[WM_NCACTIVATE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_KILLFOCUS]),
            "{heard:x?}"
        );

        user32::testing::app_activated(true);
        destroy_window(here);
        drain();
    }

    fn coming_back_first_keeps_full_screen() {
        user32::set_full_screen_left(note_left);
        let show = win!("user32.dll", "ShowWindow", fn(usize, i32) -> i32);
        let bring_forward = win!("user32.dll", "SetForegroundWindow", fn(usize) -> i32);
        let iconic = win!("user32.dll", "IsIconic", fn(usize) -> i32);
        // A full-screen window on a thread that only checks its messages
        // once the player has left and come back.
        let (made, window) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let owner = thread::spawn(move || {
            let hwnd = create_window(WS_OVERLAPPEDWINDOW, [50, 70, 300, 200]);
            unsafe { show(hwnd, 5) };
            let before = window_rect(hwnd);
            set_swap_chain_target(hwnd, WindowTarget::FullScreen(None));
            let full = window_rect(hwnd);
            assert_ne!(full, before);
            made.send(hwnd).unwrap();
            wait.recv().unwrap();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(500) {
                peek(0, 0, 0, true);
                thread::sleep(Duration::from_millis(1));
            }
            let result = (hwnd, unsafe { iconic(hwnd) }, window_rect(hwnd) == full);
            set_swap_chain_target(hwnd, WindowTarget::Windowed);
            destroy_window(hwnd);
            result
        });
        let there = window.recv().unwrap();
        unsafe { assert_eq!(bring_forward(there), 1) };
        LEFT.lock().unwrap().clear();
        user32::testing::app_activated(false);
        user32::testing::app_activated(true);
        go.send(()).unwrap();
        let (hwnd, minimised, full_screen) = owner.join().unwrap();
        assert_eq!(hwnd, there);
        assert_eq!(minimised, 0);
        assert!(full_screen, "still in full screen");
        assert!(
            LEFT.lock().unwrap().is_empty(),
            "{:?}",
            LEFT.lock().unwrap()
        );
        drain();
    }

    fn dxgi_resizes_windowed_windows() {
        let hwnd = create_window(WS_OVERLAPPEDWINDOW, [40, 60, 400, 300]);
        set_swap_chain_target(hwnd, WindowTarget::Resize(320, 200));
        let client = client_rect(hwnd);
        assert_eq!((client.right, client.bottom), (320, 200));
        let rect = window_rect(hwnd);
        assert_eq!((rect.left, rect.top), (40, 60), "it stays where it was");
        destroy_window(hwnd);
    }

    fn display_modes_change() {
        let metrics = win!("user32.dll", "GetSystemMetrics", fn(i32) -> i32);
        let enumerate = win!(
            "user32.dll",
            "EnumDisplaySettingsExA",
            fn(*const u8, u32, *mut u8, u32) -> i32
        );
        let change = win!(
            "user32.dll",
            "ChangeDisplaySettingsA",
            fn(*const u8, u32) -> i32
        );
        let desktop = desktop_mode();
        println!(
            "  desktop {}x{} at {} Hz",
            desktop.width, desktop.height, desktop.refresh
        );
        let mode_of = |devmode: &[u8; 156]| {
            let field = |at: usize| u32::from_le_bytes(devmode[at..at + 4].try_into().unwrap());
            (field(108), field(112), field(104))
        };
        let new_devmode = || {
            let mut devmode = [0_u8; 156];
            devmode[36..38].copy_from_slice(&156_u16.to_le_bytes());
            devmode
        };
        unsafe {
            assert_eq!(metrics(0), desktop.width as i32);
            assert_eq!(metrics(1), desktop.height as i32);
            let mut devmode = new_devmode();
            assert_eq!(
                enumerate(ptr::null(), 0xFFFF_FFFF, devmode.as_mut_ptr(), 0),
                1
            );
            assert_eq!(mode_of(&devmode), (desktop.width, desktop.height, 32));
            let mut modes = Vec::new();
            for index in 0.. {
                let mut devmode = new_devmode();
                if enumerate(ptr::null(), index, devmode.as_mut_ptr(), 0) == 0 {
                    break;
                }
                modes.push(mode_of(&devmode));
            }
            assert!(modes.windows(2).all(|pair| pair[0] < pair[1]), "{modes:?}");
            assert!(modes.contains(&(desktop.width, desktop.height, 32)));
            assert!(modes.contains(&(640, 480, 32)));

            // DM_PELSWIDTH | DM_PELSHEIGHT.
            let mut wanted = new_devmode();
            wanted[40..44].copy_from_slice(&0x0018_0000_u32.to_le_bytes());
            wanted[108..112].copy_from_slice(&640_u32.to_le_bytes());
            wanted[112..116].copy_from_slice(&480_u32.to_le_bytes());
            assert_eq!(change(wanted.as_ptr(), 2), 0, "CDS_TEST");
            assert_eq!(metrics(0), desktop.width as i32);
            assert_eq!(change(wanted.as_ptr(), 0), 0);
            assert_eq!((metrics(0), metrics(1)), (640, 480));
            assert_eq!(current_mode().width, 640);
            wanted[108..112].copy_from_slice(&641_u32.to_le_bytes());
            assert_eq!(
                change(wanted.as_ptr(), 0),
                -2,
                "a mode the display doesn't have"
            );
            assert_eq!(change(ptr::null(), 0), 0);
            assert_eq!(metrics(0), desktop.width as i32);
        }
        let devices = win!(
            "user32.dll",
            "EnumDisplayDevicesA",
            fn(*const u8, u32, *mut u8, u32) -> i32
        );
        let mut device = [0_u8; 424];
        device[..4].copy_from_slice(&424_u32.to_le_bytes());
        unsafe {
            assert_eq!(devices(ptr::null(), 0, device.as_mut_ptr(), 0), 1);
            assert_eq!(
                std::ffi::CStr::from_bytes_until_nul(&device[4..36])
                    .unwrap()
                    .to_str(),
                Ok(r"\\.\DISPLAY1")
            );
            assert_eq!(
                u32::from_le_bytes(device[164..168].try_into().unwrap()) & 4,
                4,
                "the primary display"
            );
            assert_eq!(devices(ptr::null(), 1, device.as_mut_ptr(), 0), 0);
        }
    }

    fn full_screen_uses_the_displays_own_resolution() {
        // Some of a 14-inch MacBook Pro's modes, set to look like 1352 by 878.
        let mode = |points: (u32, u32), pixels: (u32, u32), refresh: f64, native: bool| RealMode {
            points,
            pixels,
            refresh,
            native,
        };
        let modes = [
            mode((1352, 878), (2704, 1756), 120.0, false),
            mode((1512, 982), (3024, 1964), 60.0, true),
            mode((1512, 982), (3024, 1964), 120.0, true),
            mode((3024, 1964), (3024, 1964), 120.0, true),
            mode((1800, 1169), (3600, 2338), 120.0, false),
            mode((2704, 1756), (2704, 1756), 120.0, false),
            mode((1512, 982), (3024, 1964), 59.94, true),
        ];
        assert_eq!(native_size(&modes), Some((3024, 1964)));
        // A mode at the display's own resolution, the fastest, then Retina.
        assert_eq!(full_screen_mode(&modes, 120.0), Some(2));
        assert_eq!(full_screen_mode(&modes, 60.0), Some(2));
        assert_eq!(full_screen_mode(&modes[..2], 60.0), Some(1));
        // A whole 60 over 59.94.
        let sixty = [modes[6], modes[1]];
        assert_eq!(full_screen_mode(&sixty, 59.94), Some(1));
        assert_eq!(full_screen_mode(&[modes[6]], 60.0), Some(0), "the only one");
        assert_eq!(full_screen_mode(&modes[..1], 120.0), None, "no native mode");
        // Every pixel at 120 Hz beats Retina at 60, and nothing is slower
        // than the display is now.
        assert_eq!(full_screen_mode(&[modes[1], modes[3]], 60.0), Some(1));
        assert_eq!(full_screen_mode(&[modes[1], modes[6]], 120.0), None);
        // The game can choose the display's sizes up to its own resolution,
        // in pixels and in points, and the desktop's.
        let sizes = mode_sizes(&modes, (1352, 878));
        assert_eq!(sizes.last(), Some(&(3024, 1964)));
        for size in [
            (1352, 878),
            (1512, 982),
            (1800, 1169),
            (2704, 1756),
            (1920, 1080),
        ] {
            assert!(sizes.contains(&size), "{size:?} in {sizes:?}");
        }
        assert!(!sizes.contains(&(3600, 2338)));
        assert!(!sizes.contains(&(3840, 2160)));
        assert!(sizes.windows(2).all(|pair| pair[0] < pair[1]));
        // A desktop larger than the display's resolution is there too.
        assert!(mode_sizes(&modes, (3360, 2100)).contains(&(3360, 2100)));
        // A game that hasn't chosen a size starts at the points of the
        // display's own resolution: half of it on a Retina display, all of
        // it on another.
        assert_eq!(first_size(&modes), Some((1512, 982)));
        assert_eq!(first_size(&modes[3..4]), Some((3024, 1964)));
        assert_eq!(first_size(&modes[..1]), None, "no native mode");
        // The desktop is the display's size in points.
        let desktop = desktop_mode();
        assert!(display_modes().contains(&desktop));
    }

    fn system_settings() {
        let parameters = win!(
            "user32.dll",
            "SystemParametersInfoA",
            fn(u32, u32, *mut u32, u32) -> i32
        );
        unsafe {
            // SPI_GETSTICKYKEYS, SPI_SETSTICKYKEYS.
            let mut sticky = [8_u32, 0x7E];
            assert_eq!(parameters(0x3B, 8, sticky.as_mut_ptr(), 0), 1);
            let mut read = [8_u32, 0];
            assert_eq!(parameters(0x3A, 8, read.as_mut_ptr(), 0), 1);
            assert_eq!(read[1], 0x7E);
            let mut work = [0_u32; 4];
            assert_eq!(parameters(0x30, 0, work.as_mut_ptr(), 0), 1);
            assert_eq!(work[2], current_mode().width);
        }
    }

    fn time_counts_milliseconds() {
        let time = win!("winmm.dll", "timeGetTime", fn() -> u32);
        let start = unsafe { time() };
        let clock = Instant::now();
        thread::sleep(Duration::from_millis(50));
        let elapsed = unsafe { time() }.wrapping_sub(start) as i64;
        assert!(
            (elapsed - clock.elapsed().as_millis() as i64).abs() <= 3,
            "{elapsed}"
        );
        unsafe {
            assert_eq!(win!("winmm.dll", "timeBeginPeriod", fn(u32) -> u32)(1), 0);
            assert_eq!(win!("winmm.dll", "timeEndPeriod", fn(u32) -> u32)(1), 0);
        }
    }

    fn cursor_counts() {
        let show = win!("user32.dll", "ShowCursor", fn(i32) -> i32);
        let set = win!("user32.dll", "SetCursor", fn(usize) -> usize);
        let load = win!("user32.dll", "LoadCursorA", fn(usize, usize) -> usize);
        unsafe {
            assert_eq!(show(0), -1);
            assert_eq!(show(0), -2);
            assert_eq!(show(1), -1);
            assert_eq!(show(1), 0);
            let arrow = load(0, 32512);
            let hand = load(0, 32649);
            assert_ne!(arrow, hand);
            let old = set(hand);
            assert_eq!(set(old), hand);
        }
        let position = win!("user32.dll", "GetCursorPos", fn(*mut [i32; 2]) -> i32);
        let mut point = [i32::MIN; 2];
        unsafe { assert_eq!(position(&mut point), 1) };
        assert_ne!(point, [i32::MIN; 2]);
    }

    fn windows_can_reach_past_the_screen() {
        // Just Cause 3's window puts its title bar above the screen so its
        // client area fills it. Windows allows that, and AppKit must not
        // squeeze the window, or clicks land where the picture isn't.
        let metrics = win!("user32.dll", "GetSystemMetrics", fn(i32) -> i32);
        let (width, height) = unsafe { (metrics(0), metrics(1)) };
        let hwnd = create_window(WS_OVERLAPPEDWINDOW, [0, -40, width / 2, height + 60]);
        let layer = metal_layer(hwnd).expect("a layer");
        let show = win!("user32.dll", "ShowWindow", fn(usize, i32) -> i32);
        unsafe { show(hwnd, 4) };
        drain();
        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        struct Rect64 {
            x: f64,
            y: f64,
            width: f64,
            height: f64,
        }
        let content = unsafe {
            let root = send!(layer, "superlayer");
            let windows = send!(app(), "windows");
            let count = send!(windows, "count"; usize);
            let window = (0..count)
                .map(|index| send!(windows, "objectAtIndex:", index => usize))
                .find(|&window| send!(send!(window, "contentView"), "layer") == root)
                .expect("the NSWindow");
            // Large structs come back through memory on Intel.
            unsafe extern "C" {
                fn objc_msgSend_stret();
            }
            let frame: unsafe extern "C" fn(Id, Id) -> Rect64 =
                std::mem::transmute(objc_msgSend_stret as *const ());
            frame(
                send!(window, "contentView"),
                just_on_mac::objc::selector("frame"),
            )
        };
        let (client_width, client_height) = client_size(hwnd).unwrap();
        let shown = content.height / content.width;
        let asked = client_height as f64 / client_width as f64;
        assert!(
            (shown - asked).abs() < 0.01,
            "{content:?} shows a {client_width} by {client_height} client"
        );
        destroy_window(hwnd);
    }

    fn shown_windows_get_a_metal_layer() {
        let hwnd = create_window(WS_OVERLAPPEDWINDOW, [40, 60, 400, 300]);
        let layer = metal_layer(hwnd).expect("a layer");
        assert_eq!(metal_layer(hwnd), Some(layer));
        unsafe {
            assert!(send!(layer, "isKindOfClass:", class("CAMetalLayer") => Id; bool));
            assert!(
                send!(layer, "superlayer").is_null(),
                "hidden windows have no NSWindow"
            );
        }
        let show = win!("user32.dll", "ShowWindow", fn(usize, i32) -> i32);
        let visible = win!("user32.dll", "IsWindowVisible", fn(usize) -> i32);
        unsafe {
            // SW_SHOWNOACTIVATE.
            assert_eq!(show(hwnd, 4), 0);
            assert_eq!(visible(hwnd), 1);
        }
        drain();
        unsafe {
            let root = send!(layer, "superlayer");
            assert!(!root.is_null(), "the layer is in a window");
            // The view hosts the root layer, so look for it among the windows.
            let windows = send!(app(), "windows");
            let count = send!(windows, "count"; usize);
            let window = (0..count)
                .map(|index| send!(windows, "objectAtIndex:", index => usize))
                .find(|&window| send!(send!(window, "contentView"), "layer") == root)
                .expect("the NSWindow");
            assert!(send!(window, "isVisible"; bool));
            assert_eq!(
                to_string(send!(window, "title")).as_deref(),
                Some("Just Cause 3")
            );
            #[repr(C)]
            #[derive(Clone, Copy, Debug)]
            struct Size {
                width: f64,
                height: f64,
            }
            let size = send!(layer, "drawableSize"; Size);
            let (width, height) = client_size(hwnd).unwrap();
            assert_eq!((size.width as u32, size.height as u32), (width, height));
        }
        // Resizing keeps the window and the game in step.
        let set_position = win!(
            "user32.dll",
            "SetWindowPos",
            fn(usize, usize, i32, i32, i32, i32, u32) -> i32
        );
        unsafe { set_position(hwnd, 0, 50, 70, 500, 320, 0x14) };
        drain();
        assert_eq!(
            window_rect(hwnd),
            Rect {
                left: 50,
                top: 70,
                right: 550,
                bottom: 390
            }
        );
        unsafe {
            assert_eq!(show(hwnd, 0), 1);
            assert_eq!(visible(hwnd), 0);
        }
        destroy_window(hwnd);
        drain();
    }
}
