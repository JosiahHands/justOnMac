//! The Windows parts that face the player: windows, messages, the keyboard,
//! the mouse and controllers, plus the smaller DLLs that go with them. See
//! mod.rs for the shared contract.
//!
//! - **user32**: windows, window classes, messages, the cursor, the display,
//!   message boxes and simple dialogs.
//! - **gdi32**: memory bitmaps and device contexts, device details and the
//!   gamma ramp.
//! - **dinput8**: the keyboard and the mouse.
//! - **xinput**: controllers, through Apple's GameController framework.
//! - **winmm**: timers and the old joystick functions. (audio.rs has the
//!   wave functions.)
//! - **shell32**, **shlwapi**, **version**, **setupapi**: folders, opening
//!   links, the registry's per-user values, file versions and the graphics
//!   card.
//! - **ole32** and **oleaut32**: COM, which creates objects from
//!   [`super::com_classes`], plus memory, streams and BSTRs.
//!
//! # Windows on a Mac
//!
//! Each top-level window the game shows is an AppKit window. Its content
//! is a CAMetalLayer, which d3d11.rs draws into. Windows' screen is the main
//! display, in "Windows pixels": the desktop has the display's size in
//! points, and it and any other display mode (`ChangeDisplaySettings`, or
//! [`set_display_mode`]) are scaled to fit the display's points. Modes go up
//! to the display's own resolution, such as 3024 by 1964 on a 14-inch MacBook
//! Pro. A window with no title bar that covers the whole screen is full
//! screen: it hides the Dock and the menu bar, and d3d11.rs scales the game
//! up to every pixel of the display. While it's active, a display in a
//! scaled mode shows its own resolution instead.
//!
//! The game's own state for each window (its rectangle, style, and so on) is
//! kept here, so any thread can read it. AppKit only runs on the main thread,
//! which is the game's main thread too. AppKit's events, such as key presses,
//! are read whenever that thread checks for messages, and become Windows
//! messages. Window changes made on other threads reach AppKit the next time.
//!
//! # For d3d11.rs
//!
//! [`metal_layer`] gives a window's CAMetalLayer, and [`client_size`] the size
//! of its drawing area. [`display_modes`], [`current_mode`] and
//! [`set_display_mode`] are the screen's display modes, for DXGI's outputs.
//!
//! # For the others
//!
//! `CoTaskMemAlloc` is the C library's `malloc`, so memory that the game frees
//! with `CoTaskMemFree` can come from `malloc` too.

#![allow(non_snake_case, clippy::missing_safety_doc, clippy::too_many_arguments)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use std::{mem, ptr, slice, thread};

use super::d3d11::WindowTarget;
use super::{ComClass, Export, Guid, set_last_error};
use crate::objc::{Id, autoreleasepool, class, selector, string, to_string};
use crate::{log, send};

// ---- macOS ----

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSDefaultRunLoopMode: Id;
}

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> Id;
}

#[link(name = "GameController", kind = "framework")]
unsafe extern "C" {
    static GCHapticsLocalityDefault: Id;
    static GCHapticDurationInfinite: f32;
}

#[link(name = "CoreHaptics", kind = "framework")]
unsafe extern "C" {
    static CHHapticEventTypeHapticContinuous: Id;
    static CHHapticEventParameterIDHapticIntensity: Id;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: *mut c_void) -> f64;
    fn CGDisplayModeRelease(mode: *mut c_void);
    fn CGDisplayCopyAllDisplayModes(display: u32, options: Id) -> Id;
    fn CGDisplayModeGetWidth(mode: Id) -> usize;
    fn CGDisplayModeGetHeight(mode: Id) -> usize;
    fn CGDisplayModeGetIOFlags(mode: Id) -> u32;
    fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
    fn CGConfigureDisplayWithDisplayMode(
        config: *mut c_void,
        display: u32,
        mode: Id,
        options: Id,
    ) -> i32;
    fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
    fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
    static kCGDisplayShowDuplicateLowResolutionModes: *const c_void;
    fn CGWarpMouseCursorPosition(point: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: i32) -> i32;
    fn CGEventCreate(source: *mut c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
    fn CGSetDisplayTransferByTable(
        display: u32,
        size: u32,
        red: *const f32,
        green: *const f32,
        blue: *const f32,
    ) -> i32;
    fn CGDisplayRestoreColorSyncSettings();
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *mut c_void);
    fn CFArrayGetCount(array: Id) -> isize;
    fn CFArrayGetValueAtIndex(array: Id, index: isize) -> Id;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> Id;
    static kCFBooleanTrue: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: u8;
    static kCFTypeDictionaryValueCallBacks: u8;
    fn CFUserNotificationDisplayAlert(
        timeout: f64,
        flags: usize,
        icon: Id,
        sound: Id,
        localization: Id,
        header: Id,
        message: Id,
        default_button: Id,
        alternate_button: Id,
        other_button: Id,
        response: *mut usize,
    ) -> i32;
}

#[link(name = "objc")]
unsafe extern "C" {
    /// objc_msgSend for methods that return a large struct, such as NSRect.
    fn objc_msgSend_stret();
}

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn pthread_main_np() -> i32;
    fn malloc(size: usize) -> *mut c_void;
    fn calloc(count: usize, size: usize) -> *mut c_void;
    fn realloc(memory: *mut c_void, size: usize) -> *mut c_void;
    fn free(memory: *mut c_void);
    fn getentropy(buffer: *mut c_void, size: usize) -> i32;
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

impl CGRect {
    fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        CGRect {
            origin: CGPoint { x, y },
            size: CGSize { width, height },
        }
    }
}

/// Calls an Objective-C method that returns an NSRect. Intel Macs return
/// large structs through memory, which needs `objc_msgSend_stret`.
unsafe fn send_rect(object: Id, name: &str) -> CGRect {
    unsafe {
        let method: unsafe extern "C" fn(Id, Id) -> CGRect =
            mem::transmute(objc_msgSend_stret as *const ());
        method(object, selector(name))
    }
}

/// Like `send_rect`, for methods that take an NSRect and an integer.
unsafe fn send_rect_rect(object: Id, name: &str, rect: CGRect, extra: u64) -> CGRect {
    unsafe {
        let method: unsafe extern "C" fn(Id, Id, CGRect, u64) -> CGRect =
            mem::transmute(objc_msgSend_stret as *const ());
        method(object, selector(name), rect, extra)
    }
}

fn is_main_thread() -> bool {
    unsafe { pthread_main_np() != 0 }
}

/// Runs `work` on the main thread: now if this is it, or the next time the
/// main thread checks for messages.
fn on_main(work: impl FnOnce() + Send + 'static) {
    if is_main_thread() {
        autoreleasepool(work);
        return;
    }
    type Work = Box<dyn FnOnce() + Send>;
    extern "C" fn run(context: *mut c_void) {
        let work = unsafe { Box::from_raw(context.cast::<Work>()) };
        autoreleasepool(*work);
    }
    let work: Box<Work> = Box::new(Box::new(work));
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, Box::into_raw(work).cast(), run) }
}

// ---- Threads ----

static THREAD_IDS: AtomicPtr<()> = AtomicPtr::new(ptr::null_mut());

/// Uses `source` for Windows thread IDs instead of the loader. Tests use
/// this, because they run without the loader.
pub fn use_thread_ids(source: fn() -> u32) {
    THREAD_IDS.store(source as *mut (), Ordering::Relaxed);
}

fn thread_id() -> u32 {
    let source = THREAD_IDS.load(Ordering::Relaxed);
    if source.is_null() {
        super::loader::thread_id()
    } else {
        let source: fn() -> u32 = unsafe { mem::transmute(source) };
        source()
    }
}

// ---- Text ----

/// Reads a Windows "A" string. The game's text is ASCII or UTF-8; anything
/// else is read as Latin-1, like Windows' code page 1252 mostly is.
unsafe fn read_a(text: *const u8) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let bytes = unsafe { std::ffi::CStr::from_ptr(text.cast()) }.to_bytes();
    Some(match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    })
}

/// Reads a Windows "W" (UTF-16) string.
unsafe fn read_w(text: *const u16) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let mut length = 0;
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    Some(String::from_utf16_lossy(unsafe {
        slice::from_raw_parts(text, length)
    }))
}

/// Reads an "A" or "W" string, depending on `wide`.
unsafe fn read_text(text: *const c_void, wide: bool) -> Option<String> {
    unsafe {
        if wide {
            read_w(text.cast())
        } else {
            read_a(text.cast())
        }
    }
}

/// Copies text into a buffer of `capacity` units, with a NUL. Returns the
/// units written, not counting the NUL.
unsafe fn write_a(text: &str, buffer: *mut u8, capacity: usize) -> usize {
    if buffer.is_null() || capacity == 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    let length = bytes.len().min(capacity - 1);
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, length);
        *buffer.add(length) = 0;
    }
    length
}

unsafe fn write_w(text: &str, buffer: *mut u16, capacity: usize) -> usize {
    if buffer.is_null() || capacity == 0 {
        return 0;
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let length = units.len().min(capacity - 1);
    unsafe {
        ptr::copy_nonoverlapping(units.as_ptr(), buffer, length);
        *buffer.add(length) = 0;
    }
    length
}

unsafe fn write_text(text: &str, buffer: *mut c_void, capacity: usize, wide: bool) -> usize {
    unsafe {
        if wide {
            write_w(text, buffer.cast(), capacity)
        } else {
            write_a(text, buffer.cast(), capacity)
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Windows passes small numbers in place of some names (`MAKEINTRESOURCE`).
fn is_number(name: usize) -> bool {
    name >> 16 == 0
}

fn low_word(value: usize) -> u16 {
    value as u16
}

/// Two 16-bit values in one LPARAM, like `MAKELPARAM`.
fn make_long(low: i32, high: i32) -> isize {
    ((low as u16 as u32) | ((high as u16 as u32) << 16)) as isize
}

// ---- Windows' constants ----

pub const WM_NULL: u32 = 0x0000;
pub const WM_CREATE: u32 = 0x0001;
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_MOVE: u32 = 0x0003;
pub const WM_SIZE: u32 = 0x0005;
pub const WM_ACTIVATE: u32 = 0x0006;
pub const WM_SETFOCUS: u32 = 0x0007;
pub const WM_KILLFOCUS: u32 = 0x0008;
pub const WM_ENABLE: u32 = 0x000A;
pub const WM_SETTEXT: u32 = 0x000C;
pub const WM_GETTEXT: u32 = 0x000D;
pub const WM_GETTEXTLENGTH: u32 = 0x000E;
pub const WM_PAINT: u32 = 0x000F;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_QUIT: u32 = 0x0012;
pub const WM_ERASEBKGND: u32 = 0x0014;
pub const WM_SHOWWINDOW: u32 = 0x0018;
pub const WM_ACTIVATEAPP: u32 = 0x001C;
pub const WM_SETCURSOR: u32 = 0x0020;
pub const WM_MOUSEACTIVATE: u32 = 0x0021;
pub const WM_GETMINMAXINFO: u32 = 0x0024;
pub const WM_WINDOWPOSCHANGING: u32 = 0x0046;
pub const WM_WINDOWPOSCHANGED: u32 = 0x0047;
pub const WM_GETICON: u32 = 0x007F;
pub const WM_SETICON: u32 = 0x0080;
pub const WM_NCCREATE: u32 = 0x0081;
pub const WM_NCDESTROY: u32 = 0x0082;
pub const WM_NCCALCSIZE: u32 = 0x0083;
pub const WM_NCHITTEST: u32 = 0x0084;
pub const WM_NCACTIVATE: u32 = 0x0086;
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_CHAR: u32 = 0x0102;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_SYSCHAR: u32 = 0x0106;
pub const WM_INITDIALOG: u32 = 0x0110;
pub const WM_COMMAND: u32 = 0x0111;
pub const WM_SYSCOMMAND: u32 = 0x0112;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_RBUTTONDBLCLK: u32 = 0x0206;
pub const WM_MBUTTONDOWN: u32 = 0x0207;
pub const WM_MBUTTONUP: u32 = 0x0208;
pub const WM_MBUTTONDBLCLK: u32 = 0x0209;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_XBUTTONDOWN: u32 = 0x020B;
pub const WM_XBUTTONUP: u32 = 0x020C;
pub const WM_XBUTTONDBLCLK: u32 = 0x020D;
pub const WM_MOUSEHWHEEL: u32 = 0x020E;
pub const WM_ENTERSIZEMOVE: u32 = 0x0231;
pub const WM_EXITSIZEMOVE: u32 = 0x0232;
pub const WM_DISPLAYCHANGE: u32 = 0x007E;
pub const WM_USER: u32 = 0x0400;

pub const WS_OVERLAPPED: u32 = 0x0000_0000;
pub const WS_MAXIMIZEBOX: u32 = 0x0001_0000;
pub const WS_MINIMIZEBOX: u32 = 0x0002_0000;
pub const WS_THICKFRAME: u32 = 0x0004_0000;
pub const WS_SYSMENU: u32 = 0x0008_0000;
pub const WS_DLGFRAME: u32 = 0x0040_0000;
pub const WS_BORDER: u32 = 0x0080_0000;
pub const WS_CAPTION: u32 = 0x00C0_0000;
pub const WS_MAXIMIZE: u32 = 0x0100_0000;
pub const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
pub const WS_DISABLED: u32 = 0x0800_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
pub const WS_MINIMIZE: u32 = 0x2000_0000;
pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_OVERLAPPEDWINDOW: u32 =
    WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;
pub const WS_EX_TOPMOST: u32 = 0x0000_0008;

pub const VK_LBUTTON: u8 = 0x01;
pub const VK_RBUTTON: u8 = 0x02;
pub const VK_MBUTTON: u8 = 0x04;
pub const VK_XBUTTON1: u8 = 0x05;
pub const VK_XBUTTON2: u8 = 0x06;
pub const VK_SHIFT: u8 = 0x10;
pub const VK_CONTROL: u8 = 0x11;
pub const VK_MENU: u8 = 0x12;
pub const VK_CAPITAL: u8 = 0x14;
pub const VK_LSHIFT: u8 = 0xA0;
pub const VK_RSHIFT: u8 = 0xA1;
pub const VK_LCONTROL: u8 = 0xA2;
pub const VK_RCONTROL: u8 = 0xA3;
pub const VK_LMENU: u8 = 0xA4;
pub const VK_RMENU: u8 = 0xA5;

const MK_LBUTTON: usize = 0x01;
const MK_RBUTTON: usize = 0x02;
const MK_SHIFT: usize = 0x04;
const MK_CONTROL: usize = 0x08;
const MK_MBUTTON: usize = 0x10;
const MK_XBUTTON1: usize = 0x20;
const MK_XBUTTON2: usize = 0x40;

const SIZE_RESTORED: usize = 0;
const SIZE_MINIMIZED: usize = 1;
const SIZE_MAXIMIZED: usize = 2;
const HTCLIENT: i32 = 1;
const WA_INACTIVE: usize = 0;
const WA_ACTIVE: usize = 1;
const SC_MINIMIZE: usize = 0xF020;
const SC_MAXIMIZE: usize = 0xF030;
const SC_CLOSE: usize = 0xF060;
const SC_RESTORE: usize = 0xF120;
const CS_DBLCLKS: u32 = 0x0008;
const CW_USEDEFAULT: i32 = 0x8000_0000_u32 as i32;

const ERROR_INVALID_WINDOW_HANDLE: u32 = 1400;
const ERROR_CANNOT_FIND_WND_CLASS: u32 = 1407;
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
const ERROR_CLASS_DOES_NOT_EXIST: u32 = 1411;
const ERROR_CLASS_HAS_WINDOWS: u32 = 1412;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_NO_MORE_ITEMS: u32 = 259;
const ERROR_RESOURCE_TYPE_NOT_FOUND: u32 = 1813;
const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const E_POINTER: i32 = 0x8000_4003_u32 as i32;
const E_FAIL: i32 = 0x8000_4005_u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000E_u32 as i32;
const REGDB_E_CLASSNOTREG: i32 = 0x8004_0154_u32 as i32;
const CO_E_CLASSSTRING: i32 = 0x8004_01F3_u32 as i32;

/// The desktop window, which is the screen.
pub const DESKTOP: usize = 0x0001_0010;
const MONITOR: usize = 0x0001_0020;
const HWND_BROADCAST: usize = 0xFFFF;
/// `HWND_MESSAGE`, the parent of windows that only get messages.
const HWND_MESSAGE: usize = -3_isize as usize;

/// A Windows GUID from its usual written parts.
pub const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
    let a = data1.to_le_bytes();
    let b = data2.to_le_bytes();
    let c = data3.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], data4[0], data4[1], data4[2], data4[3],
        data4[4], data4[5], data4[6], data4[7],
    ]
}

const IID_IUNKNOWN: Guid = guid(0, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);

unsafe fn read_guid(pointer: *const Guid) -> Option<Guid> {
    (!pointer.is_null()).then(|| unsafe { ptr::read_unaligned(pointer) })
}

/// Sets `*pointer` if `pointer` isn't null.
unsafe fn put<T>(pointer: *mut T, value: T) {
    if !pointer.is_null() {
        unsafe { ptr::write_unaligned(pointer, value) }
    }
}

/// Finds another file's Windows function, such as kernel32's `SetEvent`, so
/// this file can call it without knowing that file.
fn windows_function(dll: &str, name: &str) -> Option<usize> {
    static ALL: OnceLock<HashMap<(String, String), usize>> = OnceLock::new();
    let all = ALL.get_or_init(|| {
        super::exports()
            .into_iter()
            .map(|export| {
                (
                    (export.dll.to_owned(), export.name.to_owned()),
                    export.address,
                )
            })
            .collect()
    });
    all.get(&(dll.to_owned(), name.to_owned())).copied()
}

/// Sets a kernel32 event, if kernel32 has `SetEvent`.
fn set_event(event: usize) {
    if event == 0 {
        return;
    }
    if let Some(address) = windows_function("kernel32.dll", "SetEvent") {
        let set: unsafe extern "win64" fn(usize) -> i32 = unsafe { mem::transmute(address) };
        unsafe { set(event) };
    }
}

// ---- The display ----

/// A display mode, in Windows pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// In hertz.
    pub refresh: u32,
}

#[derive(Clone, Copy)]
struct Screen {
    /// The main display, in points, with the origin at its top left.
    bounds: CGRect,
    /// Its size in real pixels.
    pixels: (u32, u32),
    /// The display's own resolution, which its sharpest modes have.
    native: (u32, u32),
    refresh: u32,
}

static SCREEN: Mutex<Option<(Instant, Screen)>> = Mutex::new(None);

fn screen() -> Screen {
    let mut cache = SCREEN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((when, screen)) = *cache
        && when.elapsed() < Duration::from_secs(2)
    {
        return screen;
    }
    let screen = unsafe {
        let display = CGMainDisplayID();
        let mut bounds = CGDisplayBounds(display);
        if bounds.size.width < 1.0 || bounds.size.height < 1.0 {
            bounds = CGRect::new(0.0, 0.0, 1920.0, 1080.0);
        }
        let mode = CGDisplayCopyDisplayMode(display);
        let (mut pixels, mut refresh) = ((0, 0), 0.0);
        if !mode.is_null() {
            pixels = (
                CGDisplayModeGetPixelWidth(mode) as u32,
                CGDisplayModeGetPixelHeight(mode) as u32,
            );
            refresh = CGDisplayModeGetRefreshRate(mode);
            CGDisplayModeRelease(mode);
        }
        if pixels.0 == 0 {
            pixels = (bounds.size.width as u32, bounds.size.height as u32);
        }
        Screen {
            bounds,
            pixels,
            native: native_size(&real_modes(display)).unwrap_or(pixels),
            // Built-in displays report 0. Most run at 60 Hz, or up to 120.
            refresh: if refresh >= 1.0 {
                refresh.round() as u32
            } else {
                60
            },
        }
    };
    *cache = Some((Instant::now(), screen));
    screen
}

/// Makes the next `screen()` ask macOS again, after a mode change.
fn forget_screen() {
    *SCREEN.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// One of the display's real modes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RealMode {
    /// Its size in points, which is half its pixels on a Retina display.
    pub points: (u32, u32),
    pub pixels: (u32, u32),
    /// In hertz, such as 59.94 or 60, or 0 for a built-in display's.
    pub refresh: f64,
    /// Whether it has the display's own resolution.
    pub native: bool,
}

/// The display's real modes, each with its CGDisplayMode. Release the list
/// with `CFRelease` once done with the modes.
unsafe fn copy_real_modes(display: u32) -> (Id, Vec<(RealMode, Id)>) {
    // IOKit's kDisplayModeNativeFlag.
    const NATIVE: u32 = 0x0200_0000;
    unsafe {
        let keys = [kCGDisplayShowDuplicateLowResolutionModes];
        let values = [kCFBooleanTrue];
        let options = CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast(),
        );
        let list = CGDisplayCopyAllDisplayModes(display, options);
        if !options.is_null() {
            CFRelease(options);
        }
        let mut modes = Vec::new();
        if list.is_null() {
            return (list, modes);
        }
        for index in 0..CFArrayGetCount(list) {
            let mode = CFArrayGetValueAtIndex(list, index);
            modes.push((
                RealMode {
                    points: (
                        CGDisplayModeGetWidth(mode) as u32,
                        CGDisplayModeGetHeight(mode) as u32,
                    ),
                    pixels: (
                        CGDisplayModeGetPixelWidth(mode) as u32,
                        CGDisplayModeGetPixelHeight(mode) as u32,
                    ),
                    refresh: CGDisplayModeGetRefreshRate(mode),
                    native: CGDisplayModeGetIOFlags(mode) & NATIVE != 0,
                },
                mode,
            ));
        }
        (list, modes)
    }
}

/// The display's real modes, and the display they're for. Asking macOS
/// takes a while, so this asks once for each display.
fn real_modes(display: u32) -> Vec<RealMode> {
    static MODES: Mutex<Option<(u32, Vec<RealMode>)>> = Mutex::new(None);
    let mut cache = MODES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((id, modes)) = &*cache
        && *id == display
    {
        return modes.clone();
    }
    let modes: Vec<RealMode> = unsafe {
        let (list, modes) = copy_real_modes(display);
        let modes = modes.into_iter().map(|(mode, _)| mode).collect();
        if !list.is_null() {
            CFRelease(list);
        }
        modes
    };
    *cache = Some((display, modes.clone()));
    modes
}

/// The display's own resolution, from its modes.
pub fn native_size(modes: &[RealMode]) -> Option<(u32, u32)> {
    modes
        .iter()
        .filter(|mode| mode.native)
        .map(|mode| mode.pixels)
        .max_by_key(|&(width, height)| width as u64 * height as u64)
}

/// The size for a game to start in full screen if it hasn't chosen one: the
/// points of the main display's own resolution, which is the size macOS
/// starts the display at. On a Retina display that's half its resolution,
/// which the GPU draws four times as fast as the whole, and which d3d11.rs
/// scales up to every pixel with MetalFX.
pub fn first_full_screen_size() -> Option<(u32, u32)> {
    first_size(&real_modes(unsafe { CGMainDisplayID() }))
}

/// [`first_full_screen_size`] for a display with these modes.
pub fn first_size(modes: &[RealMode]) -> Option<(u32, u32)> {
    let native = native_size(modes)?;
    modes
        .iter()
        .filter(|mode| mode.pixels == native)
        .map(|mode| mode.points)
        .min_by_key(|&(width, height)| width as u64 * height as u64)
}

/// The real mode to show a full-screen game in: one with the display's own
/// resolution, so each of the game's pixels is one of the display's, and
/// never slower than `refresh`, the display's rate now. The fastest of
/// those, then a Retina one, which keeps the cursor its usual size, then a
/// whole number of hertz, such as 60 over 59.94. None if none is that fast.
pub fn full_screen_mode(modes: &[RealMode], refresh: f64) -> Option<usize> {
    let native = native_size(modes)?;
    // 59.94 and 60 are the same rate to a player.
    let hertz = |rate: f64| rate.round() as u32;
    (0..modes.len())
        .filter(|&index| {
            modes[index].pixels == native && hertz(modes[index].refresh) >= hertz(refresh)
        })
        .max_by_key(|&index| {
            let mode = modes[index];
            (
                hertz(mode.refresh),
                mode.points.0 * 2 == mode.pixels.0,
                mode.refresh.fract() == 0.0,
            )
        })
}

/// The display mode the game set, if it changed it.
static CHANGED_MODE: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// The desktop's own mode: the main display's size in points, as the
/// player set it, even while full screen has switched the display.
pub fn desktop_mode() -> Mode {
    let screen = screen();
    let saved = lock_saved_mode().as_ref().map(|saved| saved.points);
    let (width, height) = saved.unwrap_or((
        screen.bounds.size.width.round() as u32,
        screen.bounds.size.height.round() as u32,
    ));
    Mode {
        width,
        height,
        refresh: screen.refresh,
    }
}

/// The mode the game sees now.
pub fn current_mode() -> Mode {
    let desktop = desktop_mode();
    match *CHANGED_MODE.lock().unwrap_or_else(PoisonError::into_inner) {
        Some((width, height)) => Mode {
            width,
            height,
            ..desktop
        },
        None => desktop,
    }
}

/// The modes the game can choose, smallest first: common sizes, and the
/// sizes of the display's own modes, in pixels and in points, up to the
/// display's own resolution. Full screen in a smaller mode is scaled up to
/// that. The sizes in points keep a game that saved one, as Just Cause 3 did
/// when the desktop had that size, in a mode that fills the screen.
pub fn display_modes() -> Vec<Mode> {
    let screen = screen();
    let desktop = desktop_mode();
    let real = real_modes(unsafe { CGMainDisplayID() });
    mode_sizes(&real, (desktop.width, desktop.height))
        .into_iter()
        .map(|(width, height)| Mode {
            width,
            height,
            refresh: screen.refresh,
        })
        .collect()
}

/// The sizes [`display_modes`] offers on a display with these real modes,
/// whose desktop has this size. They go up to the display's own resolution.
pub fn mode_sizes(real: &[RealMode], desktop: (u32, u32)) -> Vec<(u32, u32)> {
    let native = native_size(real).unwrap_or(desktop);
    let (max_width, max_height) = (native.0.max(desktop.0), native.1.max(desktop.1));
    let mut sizes: Vec<(u32, u32)> = [
        (640, 480),
        (800, 600),
        (1024, 768),
        (1280, 720),
        (1280, 800),
        (1280, 1024),
        (1366, 768),
        (1440, 900),
        (1600, 900),
        (1680, 1050),
        (1920, 1080),
        (1920, 1200),
        (2560, 1440),
        (2560, 1600),
        (2880, 1800),
        (3840, 2160),
        (5120, 2880),
    ]
    .into_iter()
    .chain(real.iter().flat_map(|mode| [mode.pixels, mode.points]))
    .filter(|&(width, height)| width >= 640 && width <= max_width && height <= max_height)
    .chain([desktop])
    .collect();
    sizes.sort();
    sizes.dedup();
    sizes
}

/// Whether full-screen windows may switch the display's real mode. The
/// loader turns this on; tests leave the display alone.
static SWITCH_REAL_MODES: AtomicBool = AtomicBool::new(false);

/// Lets full-screen windows switch the display to its own resolution.
pub fn allow_real_mode_switch(allow: bool) {
    SWITCH_REAL_MODES.store(allow, Ordering::Relaxed);
}

/// The player's mode, kept while full screen has switched the display.
struct SavedMode {
    /// The display it's for, which needn't be the main one by the time it
    /// goes back.
    display: u32,
    /// A CGDisplayMode.
    mode: Id,
    points: (u32, u32),
}

unsafe impl Send for SavedMode {}

static SAVED_MODE: Mutex<Option<SavedMode>> = Mutex::new(None);

fn lock_saved_mode() -> MutexGuard<'static, Option<SavedMode>> {
    SAVED_MODE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether macOS refused a switch, so full screen doesn't ask again.
static SWITCH_FAILED: AtomicBool = AtomicBool::new(false);

/// Sets the main display's mode while this app runs, as
/// kCGConfigureForAppOnly does. Returns whether macOS did.
unsafe fn configure_display(display: u32, mode: Id) -> bool {
    unsafe {
        let mut config = ptr::null_mut();
        if CGBeginDisplayConfiguration(&mut config) != 0 {
            return false;
        }
        if CGConfigureDisplayWithDisplayMode(config, display, mode, ptr::null_mut()) != 0 {
            CGCancelDisplayConfiguration(config);
            return false;
        }
        CGCompleteDisplayConfiguration(config, 0) == 0
    }
}

/// While a full-screen window is active on a display whose mode is scaled,
/// shows the display in its own resolution, and puts the player's mode back
/// after. A Retina mode at that resolution, such as a 14-inch MacBook Pro's
/// usual one, already has a pixel for each of the display's, so it stays.
/// macOS puts the mode back too if the game stops. Runs on the main thread.
fn switch_real_mode(full_screen: bool) {
    let on = full_screen && SWITCH_REAL_MODES.load(Ordering::Relaxed);
    if on == lock_saved_mode().is_some() || (on && SWITCH_FAILED.load(Ordering::Relaxed)) {
        return;
    }
    let display = unsafe { CGMainDisplayID() };
    let changed = unsafe {
        if on {
            let screen = screen();
            if screen.pixels == screen.native {
                return;
            }
            let player = CGDisplayCopyDisplayMode(display) as Id;
            let (list, modes) = copy_real_modes(display);
            let real: Vec<RealMode> = modes.iter().map(|(mode, _)| *mode).collect();
            let refresh = if player.is_null() {
                0.0
            } else {
                CGDisplayModeGetRefreshRate(player)
            };
            let chosen = full_screen_mode(&real, refresh);
            let changed = !player.is_null()
                && chosen.is_some_and(|index| configure_display(display, modes[index].1));
            if let Some(index) = chosen {
                log!(
                    "user32: full screen shows the display at {} by {} pixels{}",
                    real[index].pixels.0,
                    real[index].pixels.1,
                    if changed { "" } else { ", but macOS said no" }
                );
            }
            if !list.is_null() {
                CFRelease(list);
            }
            if changed {
                let points = (
                    screen.bounds.size.width.round() as u32,
                    screen.bounds.size.height.round() as u32,
                );
                *lock_saved_mode() = Some(SavedMode {
                    display,
                    mode: player,
                    points,
                });
            } else {
                SWITCH_FAILED.store(true, Ordering::Relaxed);
                if !player.is_null() {
                    CGDisplayModeRelease(player.cast());
                }
            }
            changed
        } else {
            let Some(saved) = lock_saved_mode().take() else {
                return;
            };
            let back = configure_display(saved.display, saved.mode);
            CGDisplayModeRelease(saved.mode.cast());
            log!(
                "user32: the display has the player's mode again{}",
                if back { "" } else { ", but macOS said no" }
            );
            true
        }
    };
    if !changed {
        return;
    }
    forget_screen();
    // A new mode loses the game's gamma ramp. STATE is let go first, as
    // SetDeviceGammaRamp takes GAMMA and then STATE.
    let active = state().app_active;
    gamma_activated(active);
    // The game's windows keep their size in Windows pixels, so they cover the
    // same part of the screen.
    let windows: Vec<usize> = state().z.clone();
    for hwnd in windows {
        sync_now(hwnd);
    }
}

/// Changes the mode the game sees. 0 by 0 goes back to the desktop's.
/// Windows keep their positions in Windows pixels, so they're scaled too.
pub fn set_display_mode(width: u32, height: u32) -> bool {
    let desktop = desktop_mode();
    let mode = if width == 0 || height == 0 || (width, height) == (desktop.width, desktop.height) {
        None
    } else if display_modes()
        .iter()
        .any(|mode| (mode.width, mode.height) == (width, height))
    {
        Some((width, height))
    } else {
        return false;
    };
    let changed = {
        let mut current = CHANGED_MODE.lock().unwrap_or_else(PoisonError::into_inner);
        mem::replace(&mut *current, mode) != mode
    };
    if changed {
        let mode = current_mode();
        let windows: Vec<usize> = state().z.clone();
        for &hwnd in &windows {
            sync(hwnd);
            notify(
                hwnd,
                WM_DISPLAYCHANGE,
                32,
                make_long(mode.width as i32, mode.height as i32),
            );
        }
    }
    true
}

/// Windows that DXGI made full screen, with the style and rectangle each had
/// before, and whether DXGI changed the display mode for them.
static BEFORE_FULL_SCREEN: Mutex<BTreeMap<usize, (usize, Rect, bool)>> =
    Mutex::new(BTreeMap::new());

/// Changes a swap chain's window, as DXGI does on Windows. Full screen makes
/// it a frameless window that covers the screen, after setting the display
/// mode if DXGI asks for one; windowed puts it back as it was, and the mode
/// too; a resize gives it a client area of that size.
pub fn set_swap_chain_target(hwnd: usize, target: WindowTarget) {
    const FRAME: u32 = WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    let (style, ex_style) = match state().windows.get(&hwnd) {
        Some(window) => (window.style, window.ex_style),
        None => return,
    };
    unsafe {
        match target {
            WindowTarget::FullScreen(mode) => {
                // A size the display can't show keeps the mode it has.
                let switched = mode.is_some_and(|(width, height)| set_display_mode(width, height));
                let mut rect = Rect::default();
                GetWindowRect(hwnd, &mut rect);
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                lock_before_full_screen()
                    .entry(hwnd)
                    .or_insert((style, rect, false))
                    .2 |= switched;
                let full = (style as u32 & !FRAME) | WS_POPUP;
                SetWindowLongPtrW(hwnd, GWL_STYLE, full as usize);
                let mode = current_mode();
                SetWindowPos(
                    hwnd,
                    0,
                    0,
                    0,
                    mode.width as i32,
                    mode.height as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            WindowTarget::Windowed => {
                let Some((style, rect, switched)) = lock_before_full_screen().remove(&hwnd) else {
                    return;
                };
                if switched {
                    set_display_mode(0, 0);
                }
                SetWindowLongPtrW(hwnd, GWL_STYLE, style);
                // The window goes back exactly where it was, even with its
                // title bar above the screen. The display mode is back to the
                // one it was placed in.
                SetWindowPos(
                    hwnd,
                    0,
                    rect.left,
                    rect.top,
                    rect.width(),
                    rect.height(),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            WindowTarget::Resize(width, height) => {
                let (left, top, right, bottom) = nonclient(style, ex_style);
                SetWindowPos(
                    hwnd,
                    0,
                    0,
                    0,
                    width as i32 + left + right,
                    height as i32 + top + bottom,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    update_presentation();
}

fn lock_before_full_screen() -> MutexGuard<'static, BTreeMap<usize, (usize, Rect, bool)>> {
    BEFORE_FULL_SCREEN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Tells the window's swap chain that DXGI left full screen for it.
static FULL_SCREEN_LEFT: OnceLock<fn(usize)> = OnceLock::new();

/// Sets what tells swap chains that DXGI left full screen. mod.rs wires it.
pub fn set_full_screen_left(handler: fn(usize)) {
    let _ = FULL_SCREEN_LEFT.set(handler);
}

/// Whether `hwnd` is a minimised window, which can't show frames. One
/// DXGI is taking out of full screen counts already.
pub fn is_minimized(hwnd: usize) -> bool {
    leaving(hwnd)
        || state()
            .windows
            .get(&hwnd)
            .is_some_and(|window| window.minimized)
}

/// Does what DXGI does on Windows when a full-screen game loses the focus:
/// the window goes back to how it was before full screen, with the display
/// mode it had, and is minimised. The game puts it back in full screen
/// when it gets the focus again.
fn leave_full_screen() {
    let thread = thread_id();
    let windows: Vec<usize> = lock_before_full_screen().keys().copied().collect();
    for hwnd in windows {
        // Windows' messages have to reach the window on its own thread. A
        // window on another thread leaves when that thread next checks its
        // messages, after WM_ACTIVATEAPP.
        match window_thread(hwnd) {
            Some(owner) if owner == thread => leave_full_screen_for(hwnd),
            Some(_) => notify(hwnd, LEAVE_FULL_SCREEN, 0, 0),
            None => {}
        }
    }
}

/// Takes one window out of full screen, on its own thread. A player who
/// came back before the window's thread got to it stays in full screen.
fn leave_full_screen_for(hwnd: usize) {
    if state().app_active || !lock_before_full_screen().contains_key(&hwnd) {
        return;
    }
    // The swap chain hears it left, and the window counts as minimised,
    // before any WM_SIZE for putting it back, which the game may handle by
    // presenting. A frame before then would put it back in full screen.
    lock_leaving().push(hwnd);
    tell_left(hwnd);
    set_swap_chain_target(hwnd, WindowTarget::Windowed);
    unsafe { ShowWindow(hwnd, 7) };
    lock_leaving().retain(|&leaving| leaving != hwnd);
    // Switching the display mode back takes Windows a moment, and Just
    // Cause 3 counts on that time passing: its next frame is the one that
    // notes it's minimised, and it only does so after long enough.
    thread::sleep(MODE_SWITCH);
}

/// The windows DXGI is taking out of full screen.
static LEAVING: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn lock_leaving() -> MutexGuard<'static, Vec<usize>> {
    LEAVING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn leaving(hwnd: usize) -> bool {
    lock_leaving().contains(&hwnd)
}

/// Whether DXGI is taking `hwnd` out of full screen.
pub fn is_leaving_full_screen(hwnd: usize) -> bool {
    leaving(hwnd)
}

/// Tells the window's swap chain that it left full screen.
fn tell_left(hwnd: usize) {
    if let Some(handler) = FULL_SCREEN_LEFT.get() {
        handler(hwnd);
    }
}

/// A message of this file's own that has a window's thread take it out of
/// full screen. It's above WM_APP's range and never reaches the window.
const LEAVE_FULL_SCREEN: u32 = 0x0001_0000;

/// About how long Windows takes to switch the display mode.
const MODE_SWITCH: Duration = Duration::from_millis(300);

/// How Windows pixels map to the display's points.
#[derive(Clone, Copy, Debug)]
struct Mapping {
    /// Points per Windows pixel.
    scale: f64,
    /// Where Windows' (0, 0) is, in points.
    left: f64,
    top: f64,
    /// The main display's height in points, to flip to AppKit's coordinates.
    flip: f64,
}

fn mapping() -> Mapping {
    let screen = screen();
    let mode = current_mode();
    let bounds = screen.bounds;
    let scale =
        (bounds.size.width / mode.width as f64).min(bounds.size.height / mode.height as f64);
    Mapping {
        scale,
        left: bounds.origin.x + (bounds.size.width - mode.width as f64 * scale) / 2.0,
        top: bounds.origin.y + (bounds.size.height - mode.height as f64 * scale) / 2.0,
        flip: bounds.size.height,
    }
}

impl Mapping {
    fn to_points(self, x: f64, y: f64) -> CGPoint {
        CGPoint {
            x: self.left + x * self.scale,
            y: self.top + y * self.scale,
        }
    }

    fn to_pixels(self, point: CGPoint) -> (f64, f64) {
        (
            (point.x - self.left) / self.scale,
            (point.y - self.top) / self.scale,
        )
    }

    /// A rectangle in Windows pixels as AppKit's screen rectangle, whose
    /// origin is the bottom left of the main display.
    fn to_appkit(self, rect: Rect) -> CGRect {
        let top_left = self.to_points(rect.left as f64, rect.top as f64);
        let width = rect.width() as f64 * self.scale;
        let height = rect.height() as f64 * self.scale;
        CGRect::new(top_left.x, self.flip - top_left.y - height, width, height)
    }

    fn appkit_to_pixels(self, rect: CGRect) -> Rect {
        let top = self.flip - rect.origin.y - rect.size.height;
        let (left, top) = self.to_pixels(CGPoint {
            x: rect.origin.x,
            y: top,
        });
        let width = rect.size.width / self.scale;
        let height = rect.size.height / self.scale;
        Rect {
            left: left.round() as i32,
            top: top.round() as i32,
            right: (left + width).round() as i32,
            bottom: (top + height).round() as i32,
        }
    }
}

/// The height of a title bar, in points.
fn title_bar_points() -> f64 {
    static HEIGHT: OnceLock<f64> = OnceLock::new();
    *HEIGHT.get_or_init(|| unsafe {
        autoreleasepool(|| {
            let content = CGRect::new(0.0, 0.0, 400.0, 300.0);
            let frame = send_rect_rect(
                class("NSWindow"),
                "frameRectForContentRect:styleMask:",
                content,
                1,
            );
            let height = frame.size.height - content.size.height;
            if height > 0.0 { height } else { 28.0 }
        })
    })
}

/// The title bar's height in Windows pixels.
fn title_bar() -> i32 {
    (title_bar_points() / mapping().scale).round() as i32
}

// ---- Windows and their classes ----

/// A Windows RECT.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    fn offset(self, x: i32, y: i32) -> Rect {
        Rect {
            left: self.left + x,
            top: self.top + y,
            right: self.right + x,
            bottom: self.bottom + y,
        }
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

type WndProc = unsafe extern "win64" fn(usize, u32, usize, isize) -> isize;

struct Class {
    atom: u16,
    /// Lowercase, because Windows ignores case.
    name: String,
    style: u32,
    wndproc: usize,
    class_extra: Vec<u8>,
    window_extra: usize,
    instance: usize,
    icon: usize,
    cursor: usize,
    background: usize,
    menu: usize,
    icon_small: usize,
}

struct Window {
    atom: u16,
    wndproc: usize,
    style: u32,
    ex_style: u32,
    /// Top-level windows' rectangles are on the screen. Child windows' are in
    /// their parent's client area.
    rect: Rect,
    parent: usize,
    owner: usize,
    id: usize,
    instance: usize,
    user_data: usize,
    extra: Vec<u8>,
    text: String,
    thread: u32,
    needs_paint: bool,
    minimized: bool,
    /// The CAMetalLayer and the NSWindow, or 0 until they're needed.
    layer: usize,
    ns_window: usize,
    dialog: Option<Dialog>,
    icons: [usize; 2],
    /// Made with `HWND_MESSAGE` as its parent: it only gets messages. It
    /// isn't shown, activated or listed, and broadcasts skip it.
    message_only: bool,
    /// The client area's size and where it was, as of the last WM_SIZE,
    /// WM_MOVE or SetWindowPos. Like Windows, SetWindowPos compares the
    /// client area with these, so a style change that keeps the window's
    /// rectangle still sends WM_SIZE.
    client_size: Option<(i32, i32)>,
    client_origin: Option<(i32, i32)>,
}

impl Window {
    fn visible(&self) -> bool {
        self.style & WS_VISIBLE != 0
    }

    fn child(&self) -> bool {
        self.style & WS_CHILD != 0
    }

    /// The client area, relative to the window's own top left.
    fn client(&self) -> Rect {
        let (left, top, right, bottom) = nonclient(self.style, self.ex_style);
        Rect {
            left,
            top,
            right: (self.rect.width() - right).max(left),
            bottom: (self.rect.height() - bottom).max(top),
        }
    }

    /// Whether it covers the whole screen with no title bar.
    fn full_screen(&self) -> bool {
        let mode = current_mode();
        !self.child()
            && self.style & WS_CAPTION != WS_CAPTION
            && self.rect.left <= 0
            && self.rect.top <= 0
            && self.rect.right >= mode.width as i32
            && self.rect.bottom >= mode.height as i32
    }
}

/// What a window's frame adds around its client area: left, top, right and
/// bottom. Mac windows only have a title bar, so that's all there is.
fn nonclient(style: u32, _ex_style: u32) -> (i32, i32, i32, i32) {
    if style & WS_CHILD == 0 && style & WS_CAPTION == WS_CAPTION {
        (0, title_bar(), 0, 0)
    } else {
        (0, 0, 0, 0)
    }
}

struct State {
    classes: Vec<Class>,
    next_atom: u16,
    windows: HashMap<usize, Window>,
    /// Top-level windows, frontmost first.
    z: Vec<usize>,
    next_window: usize,
    active: usize,
    focus: usize,
    capture: usize,
    app_active: bool,
    /// The window the player last came back to after switching apps, and
    /// when. The game may minimise it soon after, still handling them
    /// leaving.
    returned: Option<(usize, Instant)>,
    /// The player switched to another app and hasn't come back yet.
    away: bool,
    by_ns_window: HashMap<usize, usize>,
    /// Windows' key state, by virtual key: 0x80 is down, 1 is toggled.
    keys: [u8; 256],
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    let mut state = State {
        classes: Vec::new(),
        next_atom: 0xC000,
        windows: HashMap::new(),
        z: Vec::new(),
        next_window: 0x0002_0000,
        active: 0,
        focus: 0,
        capture: 0,
        app_active: false,
        returned: None,
        away: false,
        by_ns_window: HashMap::new(),
        keys: [0; 256],
    };
    // Windows' own classes, which only need to exist here.
    for (atom, name) in [
        (0x0080, "button"),
        (0x0081, "edit"),
        (0x0082, "static"),
        (0x0083, "listbox"),
        (0x0084, "scrollbar"),
        (0x0085, "combobox"),
        (0x8002, "#32770"),
        (0x8003, "message"),
    ] {
        state.classes.push(Class {
            atom,
            name: name.into(),
            style: 0,
            wndproc: DefWindowProcA as *const () as usize,
            class_extra: Vec::new(),
            window_extra: if atom == 0x8002 { 30 } else { 0 },
            instance: 0,
            icon: 0,
            cursor: system_cursor(32512),
            background: 0,
            menu: 0,
            icon_small: 0,
        });
    }
    Mutex::new(state)
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    fn class_index(&self, name: ClassName) -> Option<usize> {
        self.classes.iter().position(|class| match &name {
            ClassName::Atom(atom) => class.atom == *atom,
            ClassName::Name(name) => class.name == *name,
        })
    }

    /// A window's top left on the screen, and its client area's.
    fn origin(&self, hwnd: usize) -> Option<((i32, i32), (i32, i32))> {
        let window = self.windows.get(&hwnd)?;
        let (mut x, mut y) = (window.rect.left, window.rect.top);
        if window.child()
            && let Some((_, (px, py))) = self.origin(window.parent)
        {
            x += px;
            y += py;
        }
        let client = window.client();
        Some(((x, y), (x + client.left, y + client.top)))
    }

    /// The window rectangle on the screen.
    fn screen_rect(&self, hwnd: usize) -> Option<Rect> {
        let ((x, y), _) = self.origin(hwnd)?;
        let rect = self.windows.get(&hwnd)?.rect;
        Some(Rect {
            left: x,
            top: y,
            right: x + rect.width(),
            bottom: y + rect.height(),
        })
    }

    /// A window and its children, and theirs.
    fn family(&self, hwnd: usize) -> Vec<usize> {
        let mut family = vec![hwnd];
        let mut index = 0;
        while index < family.len() {
            family.extend(self.children(family[index]));
            index += 1;
        }
        family
    }

    fn children(&self, hwnd: usize) -> Vec<usize> {
        let mut children: Vec<usize> = self
            .windows
            .iter()
            .filter(|(_, w)| w.parent == hwnd && w.child())
            .map(|(&h, _)| h)
            .collect();
        children.sort();
        children
    }

    /// The visible top-level window under a point on the screen.
    fn window_at(&self, x: i32, y: i32) -> usize {
        self.z
            .iter()
            .copied()
            .find(|hwnd| {
                self.windows.get(hwnd).is_some_and(|window| {
                    window.visible() && !window.minimized && window.rect.contains(x, y)
                })
            })
            .unwrap_or(0)
    }
}

enum ClassName {
    Atom(u16),
    Name(String),
}

unsafe fn class_name(name: *const c_void, wide: bool) -> Option<ClassName> {
    if is_number(name as usize) {
        return (name as usize != 0).then_some(ClassName::Atom(name as usize as u16));
    }
    let name = unsafe { read_text(name, wide) }?;
    Some(ClassName::Name(name.to_lowercase()))
}

/// The window shown covering the screen, with no title bar, as AppKit
/// last showed it, or 0. Swap chains ask on every present, so it's not in
/// STATE.
static FULL_SCREEN_WINDOW: AtomicUsize = AtomicUsize::new(0);

/// Whether a window is shown covering the screen, with no title bar.
pub fn is_full_screen(hwnd: usize) -> bool {
    hwnd != 0 && FULL_SCREEN_WINDOW.load(Ordering::Relaxed) == hwnd
}

/// Notes whether `hwnd` is shown full screen now.
fn note_full_screen(hwnd: usize, full_screen: bool) {
    if full_screen {
        FULL_SCREEN_WINDOW.store(hwnd, Ordering::Relaxed);
    } else {
        let _ = FULL_SCREEN_WINDOW.compare_exchange(hwnd, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
}

pub fn is_window(hwnd: usize) -> bool {
    state().windows.contains_key(&hwnd)
}

fn window_thread(hwnd: usize) -> Option<u32> {
    state().windows.get(&hwnd).map(|window| window.thread)
}

/// The size of a window's drawing area, in Windows pixels.
pub fn client_size(hwnd: usize) -> Option<(u32, u32)> {
    if hwnd == DESKTOP {
        let mode = current_mode();
        return Some((mode.width, mode.height));
    }
    let state = state();
    let client = state.windows.get(&hwnd)?.client();
    Some((client.width().max(0) as u32, client.height().max(0) as u32))
}

/// The CAMetalLayer that shows a window's client area. It lives until the
/// window is destroyed, so retain it to keep it longer. Any thread can ask.
pub fn metal_layer(hwnd: usize) -> Option<Id> {
    let (layer, new) = make_layer(hwnd)?;
    if new {
        sync(hwnd);
    }
    Some(layer as Id)
}

/// Like [`metal_layer`], but retained, so the caller has it even if the
/// window goes. The caller releases it.
pub fn retained_metal_layer(hwnd: usize) -> Option<Id> {
    metal_layer(hwnd)?;
    // Retained under the lock, while the window still holds it.
    let state = state();
    let layer = state.windows.get(&hwnd)?.layer;
    if layer == 0 {
        return None;
    }
    // SAFETY: the window holds the layer while the lock is held.
    Some(unsafe { send!(layer as Id, "retain") })
}

/// Makes a window's CAMetalLayer if it has none yet. Returns it, and
/// whether it's new.
fn make_layer(hwnd: usize) -> Option<(usize, bool)> {
    let (layer, size) = {
        let mut state = state();
        let window = state.windows.get_mut(&hwnd)?;
        if window.layer != 0 {
            return Some((window.layer, false));
        }
        let client = window.client();
        // SAFETY: CAMetalLayer can be made on any thread.
        let layer = unsafe { send!(send!(class("CAMetalLayer"), "alloc"), "init") };
        if layer.is_null() {
            return None;
        }
        window.layer = layer as usize;
        (layer, client)
    };
    unsafe {
        let size = CGSize {
            width: size.width().max(1) as f64,
            height: size.height().max(1) as f64,
        };
        send!(layer, "setDrawableSize:", size => CGSize; ());
        // BGRA8Unorm, like a Windows swap chain's usual format.
        send!(layer, "setPixelFormat:", 80_u64 => u64; ());
    }
    Some((layer as usize, true))
}

unsafe extern "win64" fn RegisterClassExA(class: *const u8) -> u16 {
    unsafe { register_class(class, false, true) }
}

unsafe extern "win64" fn RegisterClassExW(class: *const u8) -> u16 {
    unsafe { register_class(class, true, true) }
}

unsafe extern "win64" fn RegisterClassA(class: *const u8) -> u16 {
    unsafe { register_class(class, false, false) }
}

unsafe extern "win64" fn RegisterClassW(class: *const u8) -> u16 {
    unsafe { register_class(class, true, false) }
}

/// Reads a WNDCLASS or a WNDCLASSEX. Only the style moves: a WNDCLASS pads
/// it to 8 bytes, where a WNDCLASSEX has its size first.
unsafe fn register_class(fields: *const u8, wide: bool, extended: bool) -> u16 {
    unsafe {
        let word = |offset: usize| ptr::read_unaligned(fields.add(offset).cast::<usize>());
        let style = ptr::read_unaligned(fields.add(if extended { 4 } else { 0 }).cast::<u32>());
        let class_extra = ptr::read_unaligned(fields.add(16).cast::<i32>()).max(0) as usize;
        let window_extra = ptr::read_unaligned(fields.add(20).cast::<i32>()).max(0) as usize;
        let Some(ClassName::Name(name)) = class_name(word(64) as *const c_void, wide) else {
            set_last_error(ERROR_INVALID_PARAMETER);
            return 0;
        };
        let mut state = state();
        if state.class_index(ClassName::Name(name.clone())).is_some() {
            set_last_error(ERROR_CLASS_ALREADY_EXISTS);
            return 0;
        }
        let atom = state.next_atom;
        state.next_atom = state.next_atom.wrapping_add(1).max(0xC000);
        state.classes.push(Class {
            atom,
            name,
            style,
            wndproc: word(8),
            class_extra: vec![0; class_extra],
            window_extra,
            instance: word(24),
            icon: word(32),
            cursor: word(40),
            background: word(48),
            menu: word(56),
            icon_small: if extended { word(72) } else { 0 },
        });
        atom
    }
}

unsafe extern "win64" fn UnregisterClassA(name: *const u8, _instance: usize) -> i32 {
    unsafe { unregister_class(name.cast(), false) }
}

unsafe extern "win64" fn UnregisterClassW(name: *const u16, _instance: usize) -> i32 {
    unsafe { unregister_class(name.cast(), true) }
}

unsafe fn unregister_class(name: *const c_void, wide: bool) -> i32 {
    let Some(name) = (unsafe { class_name(name, wide) }) else {
        set_last_error(ERROR_CLASS_DOES_NOT_EXIST);
        return 0;
    };
    let mut state = state();
    let Some(index) = state.class_index(name) else {
        set_last_error(ERROR_CLASS_DOES_NOT_EXIST);
        return 0;
    };
    let atom = state.classes[index].atom;
    if state.windows.values().any(|window| window.atom == atom) {
        set_last_error(ERROR_CLASS_HAS_WINDOWS);
        return 0;
    }
    state.classes.remove(index);
    1
}

/// Windows' CREATESTRUCT, which WM_NCCREATE and WM_CREATE point to.
#[repr(C)]
struct CreateStruct {
    params: usize,
    instance: usize,
    menu: usize,
    parent: usize,
    cy: i32,
    cx: i32,
    y: i32,
    x: i32,
    style: i32,
    name: *const c_void,
    class: *const c_void,
    ex_style: u32,
}

unsafe extern "win64" fn CreateWindowExA(
    ex_style: u32,
    class: *const u8,
    name: *const u8,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: usize,
    menu: usize,
    instance: usize,
    param: usize,
) -> usize {
    unsafe {
        create_window(
            ex_style,
            class.cast(),
            name.cast(),
            style,
            [x, y, width, height],
            parent,
            menu,
            instance,
            param,
            false,
        )
    }
}

unsafe extern "win64" fn CreateWindowExW(
    ex_style: u32,
    class: *const u16,
    name: *const u16,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: usize,
    menu: usize,
    instance: usize,
    param: usize,
) -> usize {
    unsafe {
        create_window(
            ex_style,
            class.cast(),
            name.cast(),
            style,
            [x, y, width, height],
            parent,
            menu,
            instance,
            param,
            true,
        )
    }
}

unsafe fn create_window(
    ex_style: u32,
    class_pointer: *const c_void,
    name_pointer: *const c_void,
    mut style: u32,
    [mut x, mut y, mut width, mut height]: [i32; 4],
    parent: usize,
    menu: usize,
    instance: usize,
    param: usize,
    wide: bool,
) -> usize {
    let class = unsafe { class_name(class_pointer, wide) };
    let text = unsafe { read_text(name_pointer, wide) }.unwrap_or_default();
    let mode = current_mode();
    if width == CW_USEDEFAULT {
        width = mode.width as i32 * 3 / 4;
        height = mode.height as i32 * 3 / 4;
    }
    if x == CW_USEDEFAULT {
        x = (mode.width as i32 - width) / 2;
        y = (mode.height as i32 - height) / 2;
    }
    // Windows gives top-level windows that aren't popups a title bar.
    if style & (WS_CHILD | WS_POPUP) == 0 {
        style |= WS_CAPTION | WS_CLIPSIBLINGS;
    }
    let visible = style & WS_VISIBLE != 0;
    style &= !WS_VISIBLE;
    let hwnd = {
        let mut state = state();
        let Some(index) = class.and_then(|class| state.class_index(class)) else {
            drop(state);
            log!("user32: no window class {:?}", unsafe {
                read_text(class_pointer, wide)
            });
            set_last_error(ERROR_CANNOT_FIND_WND_CLASS);
            return 0;
        };
        let class = &state.classes[index];
        let (atom, wndproc, extra) = (class.atom, class.wndproc, class.window_extra);
        let child = style & WS_CHILD != 0;
        if child && !state.windows.contains_key(&parent) {
            drop(state);
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            return 0;
        }
        let hwnd = state.next_window;
        state.next_window += 4;
        let message_only = !child && parent == HWND_MESSAGE;
        let window = Window {
            atom,
            wndproc,
            style,
            ex_style,
            rect: Rect {
                left: x,
                top: y,
                right: x + width.max(0),
                bottom: y + height.max(0),
            },
            parent: if child { parent } else { 0 },
            owner: if child || parent == HWND_MESSAGE {
                0
            } else {
                parent
            },
            id: if child { menu } else { 0 },
            instance,
            user_data: 0,
            extra: vec![0; extra],
            text,
            thread: thread_id(),
            needs_paint: true,
            minimized: false,
            layer: 0,
            ns_window: 0,
            dialog: None,
            icons: [0; 2],
            message_only,
            client_size: None,
            client_origin: None,
        };
        state.windows.insert(hwnd, window);
        if !child && !message_only {
            state.z.push(hwnd);
        }
        hwnd
    };
    let create = CreateStruct {
        params: param,
        instance,
        menu,
        parent,
        cy: height,
        cx: width,
        y,
        x,
        style: style as i32,
        name: name_pointer,
        class: class_pointer,
        ex_style,
    };
    let create_pointer = &raw const create as isize;
    if call_window(hwnd, WM_NCCREATE, 0, create_pointer) == 0 {
        destroy(hwnd);
        return 0;
    }
    if call_window(hwnd, WM_CREATE, 0, create_pointer) == -1 {
        destroy(hwnd);
        return 0;
    }
    if !is_window(hwnd) {
        return 0;
    }
    send_size_and_move(hwnd);
    if visible {
        unsafe { ShowWindow(hwnd, 1) };
    }
    hwnd
}

/// Sends WM_SIZE and WM_MOVE, as Windows does after a window changes.
fn send_size_and_move(hwnd: usize) {
    send_size(hwnd);
    send_move(hwnd);
}

fn send_size(hwnd: usize) {
    let Some((client, _, minimized)) = client_and_origin(hwnd) else {
        return;
    };
    let maximized = state()
        .windows
        .get(&hwnd)
        .is_some_and(|w| w.style & WS_MAXIMIZE != 0);
    let kind = if minimized {
        SIZE_MINIMIZED
    } else if maximized {
        SIZE_MAXIMIZED
    } else {
        SIZE_RESTORED
    };
    if let Some(window) = state().windows.get_mut(&hwnd) {
        window.client_size = Some((client.width(), client.height()));
    }
    send(
        hwnd,
        WM_SIZE,
        kind,
        make_long(client.width(), client.height()),
    );
}

fn send_move(hwnd: usize) {
    let Some((_, origin, _)) = client_and_origin(hwnd) else {
        return;
    };
    if let Some(window) = state().windows.get_mut(&hwnd) {
        window.client_origin = Some(origin);
    }
    send(hwnd, WM_MOVE, 0, make_long(origin.0, origin.1));
}

/// A window's client area, where it is in its parent's client area or on
/// the screen, and whether it's minimized.
fn client_and_origin(hwnd: usize) -> Option<(Rect, (i32, i32), bool)> {
    let state = state();
    let window = state.windows.get(&hwnd)?;
    let origin = if window.child() {
        let client = window.client();
        (window.rect.left + client.left, window.rect.top + client.top)
    } else {
        state
            .origin(hwnd)
            .map(|(_, client)| client)
            .unwrap_or_default()
    };
    Some((window.client(), origin, window.minimized))
}

unsafe extern "win64" fn DestroyWindow(hwnd: usize) -> i32 {
    if !is_window(hwnd) {
        set_last_error(ERROR_INVALID_WINDOW_HANDLE);
        return 0;
    }
    let (owned, was_active) = {
        let state = state();
        let owned: Vec<usize> = state
            .windows
            .iter()
            .filter(|(_, window)| window.owner == hwnd)
            .map(|(&owned, _)| owned)
            .collect();
        (owned, state.active == hwnd)
    };
    for owned in owned {
        unsafe { DestroyWindow(owned) };
    }
    if was_active {
        set_active(0, false);
    }
    unsafe { ShowWindow(hwnd, 0) };
    destroy(hwnd);
    1
}

/// Sends WM_DESTROY to a window and its children, then forgets them.
fn destroy(hwnd: usize) {
    if !is_window(hwnd) {
        return;
    }
    send(hwnd, WM_DESTROY, 0, 0);
    let children = state().children(hwnd);
    for child in children {
        destroy(child);
    }
    send(hwnd, WM_NCDESTROY, 0, 0);
    let window = {
        let mut state = state();
        let Some(window) = state.windows.remove(&hwnd) else {
            return;
        };
        note_full_screen(hwnd, false);
        state.z.retain(|&other| other != hwnd);
        state.by_ns_window.remove(&window.ns_window);
        let state = &mut *state;
        for field in [&mut state.active, &mut state.focus, &mut state.capture] {
            if *field == hwnd {
                *field = 0;
            }
        }
        window
    };
    let (ns_window, layer) = (window.ns_window, window.layer);
    if ns_window != 0 || layer != 0 {
        on_main(move || unsafe {
            if ns_window != 0 {
                let ns_window = ns_window as Id;
                send!(ns_window, "orderOut:", ptr::null_mut::<c_void>() => Id; ());
                send!(ns_window, "setDelegate:", ptr::null_mut::<c_void>() => Id; ());
                send!(ns_window, "close"; ());
                send!(ns_window, "release"; ());
            }
            if layer != 0 {
                send!(layer as Id, "release"; ());
            }
        });
    }
    update_presentation();
}

unsafe extern "win64" fn IsWindow(hwnd: usize) -> i32 {
    (hwnd == DESKTOP || is_window(hwnd)) as i32
}

unsafe extern "win64" fn ShowWindow(hwnd: usize, command: i32) -> i32 {
    let (was_visible, show, activate, minimize, maximize, restore) = {
        let mut state = state();
        let Some(window) = state.windows.get_mut(&hwnd) else {
            drop(state);
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            return 0;
        };
        let was_visible = window.visible();
        let show = command != 0;
        let minimize = matches!(command, 2 | 6 | 7 | 11);
        let maximize = command == 3;
        let restore = matches!(command, 1 | 9) && window.minimized;
        let activate =
            matches!(command, 1 | 3 | 5 | 9 | 10) && !window.child() && !window.message_only;
        (was_visible, show, activate, minimize, maximize, restore)
    };
    if show != was_visible {
        send(hwnd, WM_SHOWWINDOW, show as usize, 0);
    }
    let resized = {
        let mut state = state();
        let Some(window) = state.windows.get_mut(&hwnd) else {
            return 0;
        };
        if show {
            window.style |= WS_VISIBLE;
            window.needs_paint = true;
        } else {
            window.style &= !WS_VISIBLE;
        }
        let mut resized = false;
        if minimize && !window.minimized {
            window.minimized = true;
            window.style |= WS_MINIMIZE;
            resized = true;
        }
        if restore {
            window.minimized = false;
            window.style &= !WS_MINIMIZE;
            resized = true;
        }
        if maximize && !window.child() {
            let mode = current_mode();
            window.rect = Rect {
                left: 0,
                top: 0,
                right: mode.width as i32,
                bottom: mode.height as i32,
            };
            window.style |= WS_MAXIMIZE;
            resized = true;
        }
        resized
    };
    sync(hwnd);
    if resized {
        send_size_and_move(hwnd);
    }
    if minimize && late_minimise(hwnd) {
        defer(move || restore_if_still_active(hwnd));
    }
    if activate {
        set_active(hwnd, false);
    } else if !show && state().active == hwnd {
        let next = {
            let state = state();
            state.z.iter().copied().find(|&other| {
                other != hwnd && state.windows.get(&other).is_some_and(Window::visible)
            })
        };
        set_active(next.unwrap_or(0), false);
    }
    was_visible as i32
}

unsafe extern "win64" fn IsWindowVisible(hwnd: usize) -> i32 {
    if hwnd == DESKTOP {
        return 1;
    }
    let state = state();
    let mut current = hwnd;
    // A child window is only visible if its parents are.
    while let Some(window) = state.windows.get(&current) {
        if !window.visible() {
            return 0;
        }
        if !window.child() {
            return 1;
        }
        current = window.parent;
    }
    0
}

unsafe extern "win64" fn IsIconic(hwnd: usize) -> i32 {
    is_minimized(hwnd) as i32
}

unsafe extern "win64" fn IsZoomed(hwnd: usize) -> i32 {
    state()
        .windows
        .get(&hwnd)
        .is_some_and(|window| window.style & WS_MAXIMIZE != 0) as i32
}

/// Windows' WINDOWPOS, which WM_WINDOWPOSCHANGED points to.
#[repr(C)]
struct WindowPos {
    hwnd: usize,
    insert_after: usize,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: u32,
}

const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_SHOWWINDOW: u32 = 0x0040;
const SWP_HIDEWINDOW: u32 = 0x0080;
const SWP_NOCLIENTSIZE: u32 = 0x0800;
const SWP_NOCLIENTMOVE: u32 = 0x1000;

unsafe extern "win64" fn SetWindowPos(
    hwnd: usize,
    insert_after: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    flags: u32,
) -> i32 {
    let mut flags = flags;
    let rect = {
        let mut state = state();
        let Some(window) = state.windows.get_mut(&hwnd) else {
            drop(state);
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            return 0;
        };
        let old = window.rect;
        let mut rect = old;
        if flags & SWP_NOMOVE == 0 {
            rect = rect.offset(x - rect.left, y - rect.top);
        }
        if flags & SWP_NOSIZE == 0 {
            rect.right = rect.left + width.max(0);
            rect.bottom = rect.top + height.max(0);
        }
        // Like Windows, what didn't change gets no WM_MOVE or WM_SIZE.
        if (rect.left, rect.top) == (old.left, old.top) {
            flags |= SWP_NOMOVE;
        }
        if (rect.width(), rect.height()) == (old.width(), old.height()) {
            flags |= SWP_NOSIZE;
        }
        window.rect = rect;
        if flags & SWP_NOZORDER == 0 {
            match insert_after {
                // HWND_TOPMOST and HWND_NOTOPMOST.
                usize::MAX => window.ex_style |= WS_EX_TOPMOST,
                0xFFFF_FFFF_FFFF_FFFE => window.ex_style &= !WS_EX_TOPMOST,
                _ => {}
            }
            if !window.child() && !window.message_only {
                state.z.retain(|&other| other != hwnd);
                if insert_after == 1 {
                    state.z.push(hwnd);
                } else {
                    state.z.insert(0, hwnd);
                }
            }
        }
        rect
    };
    // WM_SIZE and WM_MOVE are about the client area, which a style change
    // moves inside a window that stays where it is.
    if let Some((client, origin, _)) = client_and_origin(hwnd)
        && let Some(window) = state().windows.get_mut(&hwnd)
    {
        let size = (client.width(), client.height());
        if window.client_size == Some(size) {
            flags |= SWP_NOCLIENTSIZE;
        }
        if window.client_origin == Some(origin) {
            flags |= SWP_NOCLIENTMOVE;
        }
        window.client_size = Some(size);
        window.client_origin = Some(origin);
    }
    if flags & SWP_SHOWWINDOW != 0 {
        let command = if flags & SWP_NOACTIVATE != 0 { 8 } else { 5 };
        unsafe { ShowWindow(hwnd, command) };
    } else if flags & SWP_HIDEWINDOW != 0 {
        unsafe { ShowWindow(hwnd, 0) };
    }
    sync(hwnd);
    let position = WindowPos {
        hwnd,
        insert_after,
        x: rect.left,
        y: rect.top,
        cx: rect.width(),
        cy: rect.height(),
        flags,
    };
    send(hwnd, WM_WINDOWPOSCHANGED, 0, &raw const position as isize);
    if flags & (SWP_NOACTIVATE | SWP_HIDEWINDOW) == 0 && flags & SWP_NOZORDER == 0 {
        let top_level = state()
            .windows
            .get(&hwnd)
            .is_some_and(|w| !w.child() && w.visible());
        if top_level {
            set_active(hwnd, false);
        }
    }
    1
}

unsafe extern "win64" fn MoveWindow(
    hwnd: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    _repaint: i32,
) -> i32 {
    unsafe { SetWindowPos(hwnd, 0, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE) }
}

unsafe extern "win64" fn BringWindowToTop(hwnd: usize) -> i32 {
    unsafe { SetWindowPos(hwnd, 0, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE) }
}

unsafe extern "win64" fn GetWindowRect(hwnd: usize, rect: *mut Rect) -> i32 {
    let found = if hwnd == DESKTOP {
        Some(desktop_rect())
    } else {
        state().screen_rect(hwnd)
    };
    match found {
        Some(found) => {
            unsafe { put(rect, found) };
            1
        }
        None => {
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            0
        }
    }
}

/// The screen below the menu bar, in Windows pixels.
fn work_area() -> Rect {
    let mut area = desktop_rect();
    area.top = (25.0 / mapping().scale).round() as i32;
    area
}

fn desktop_rect() -> Rect {
    let mode = current_mode();
    Rect {
        left: 0,
        top: 0,
        right: mode.width as i32,
        bottom: mode.height as i32,
    }
}

unsafe extern "win64" fn GetClientRect(hwnd: usize, rect: *mut Rect) -> i32 {
    match client_size(hwnd) {
        Some((width, height)) => {
            unsafe {
                put(
                    rect,
                    Rect {
                        left: 0,
                        top: 0,
                        right: width as i32,
                        bottom: height as i32,
                    },
                )
            };
            1
        }
        None => {
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            0
        }
    }
}

/// Where a window's client area starts on the screen.
fn client_origin(hwnd: usize) -> Option<(i32, i32)> {
    if hwnd == DESKTOP || hwnd == 0 {
        return Some((0, 0));
    }
    state().origin(hwnd).map(|(_, client)| client)
}

unsafe extern "win64" fn ClientToScreen(hwnd: usize, point: *mut [i32; 2]) -> i32 {
    let Some((x, y)) = client_origin(hwnd) else {
        return 0;
    };
    if point.is_null() {
        return 0;
    }
    unsafe {
        (*point)[0] += x;
        (*point)[1] += y;
    }
    1
}

unsafe extern "win64" fn ScreenToClient(hwnd: usize, point: *mut [i32; 2]) -> i32 {
    let Some((x, y)) = client_origin(hwnd) else {
        return 0;
    };
    if point.is_null() {
        return 0;
    }
    unsafe {
        (*point)[0] -= x;
        (*point)[1] -= y;
    }
    1
}

unsafe extern "win64" fn MapWindowPoints(
    from: usize,
    to: usize,
    points: *mut [i32; 2],
    count: u32,
) -> i32 {
    let (Some(from), Some(to)) = (client_origin(from), client_origin(to)) else {
        set_last_error(ERROR_INVALID_WINDOW_HANDLE);
        return 0;
    };
    let (dx, dy) = (from.0 - to.0, from.1 - to.1);
    for index in 0..count as usize {
        unsafe {
            (*points.add(index))[0] += dx;
            (*points.add(index))[1] += dy;
        }
    }
    make_long(dx, dy) as i32
}

unsafe extern "win64" fn AdjustWindowRect(rect: *mut Rect, style: u32, menu: i32) -> i32 {
    unsafe { AdjustWindowRectEx(rect, style, menu, 0) }
}

unsafe extern "win64" fn AdjustWindowRectEx(
    rect: *mut Rect,
    style: u32,
    _menu: i32,
    ex_style: u32,
) -> i32 {
    if rect.is_null() {
        return 0;
    }
    let (left, top, right, bottom) = nonclient(style, ex_style);
    unsafe {
        (*rect).left -= left;
        (*rect).top -= top;
        (*rect).right += right;
        (*rect).bottom += bottom;
    }
    1
}

const GWL_WNDPROC: i32 = -4;
const GWL_HINSTANCE: i32 = -6;
const GWL_HWNDPARENT: i32 = -8;
const GWL_ID: i32 = -12;
const GWL_STYLE: i32 = -16;
const GWL_EXSTYLE: i32 = -20;
const GWL_USERDATA: i32 = -21;

/// Reads `size` bytes at `offset` in a window's or class's extra bytes.
fn read_extra(extra: &[u8], offset: i32, size: usize) -> Option<usize> {
    let offset = usize::try_from(offset).ok()?;
    let bytes = extra.get(offset..offset + size)?;
    let mut value = [0; 8];
    value[..size].copy_from_slice(bytes);
    Some(usize::from_le_bytes(value))
}

fn write_extra(extra: &mut [u8], offset: i32, size: usize, value: usize) -> Option<usize> {
    let old = read_extra(extra, offset, size)?;
    let offset = offset as usize;
    extra[offset..offset + size].copy_from_slice(&value.to_le_bytes()[..size]);
    Some(old)
}

fn get_window_long(hwnd: usize, index: i32, size: usize) -> usize {
    let state = state();
    let Some(window) = state.windows.get(&hwnd) else {
        drop(state);
        set_last_error(ERROR_INVALID_WINDOW_HANDLE);
        return 0;
    };
    let value = match index {
        GWL_WNDPROC => window.wndproc,
        GWL_HINSTANCE => window.instance,
        GWL_HWNDPARENT => {
            if window.child() {
                window.parent
            } else {
                window.owner
            }
        }
        GWL_ID => window.id,
        GWL_STYLE => window.style as usize,
        GWL_EXSTYLE => window.ex_style as usize,
        GWL_USERDATA => window.user_data,
        _ => match read_extra(&window.extra, index, size) {
            Some(value) => value,
            None => {
                drop(state);
                set_last_error(ERROR_INVALID_PARAMETER);
                return 0;
            }
        },
    };
    if size == 4 {
        value as u32 as i32 as isize as usize
    } else {
        value
    }
}

fn set_window_long(hwnd: usize, index: i32, value: usize, size: usize) -> usize {
    let value = if size == 4 {
        value as u32 as usize
    } else {
        value
    };
    let mut state = state();
    let Some(window) = state.windows.get_mut(&hwnd) else {
        drop(state);
        set_last_error(ERROR_INVALID_WINDOW_HANDLE);
        return 0;
    };
    let old = match index {
        GWL_WNDPROC => mem::replace(&mut window.wndproc, value),
        GWL_HINSTANCE => mem::replace(&mut window.instance, value),
        GWL_HWNDPARENT => mem::replace(&mut window.owner, value),
        GWL_ID => mem::replace(&mut window.id, value),
        GWL_USERDATA => mem::replace(&mut window.user_data, value),
        GWL_STYLE | GWL_EXSTYLE => {
            let old = if index == GWL_STYLE {
                // WS_VISIBLE only changes through ShowWindow.
                let visible = window.style & WS_VISIBLE;
                mem::replace(&mut window.style, (value as u32 & !WS_VISIBLE) | visible)
            } else {
                mem::replace(&mut window.ex_style, value as u32)
            };
            drop(state);
            sync(hwnd);
            return old as usize;
        }
        _ => match write_extra(&mut window.extra, index, size, value) {
            Some(old) => old,
            None => {
                drop(state);
                set_last_error(ERROR_INVALID_PARAMETER);
                return 0;
            }
        },
    };
    if size == 4 {
        old as u32 as i32 as isize as usize
    } else {
        old
    }
}

unsafe extern "win64" fn GetWindowLongA(hwnd: usize, index: i32) -> i32 {
    get_window_long(hwnd, index, 4) as i32
}

unsafe extern "win64" fn GetWindowLongW(hwnd: usize, index: i32) -> i32 {
    get_window_long(hwnd, index, 4) as i32
}

unsafe extern "win64" fn GetWindowLongPtrA(hwnd: usize, index: i32) -> usize {
    get_window_long(hwnd, index, 8)
}

unsafe extern "win64" fn GetWindowLongPtrW(hwnd: usize, index: i32) -> usize {
    get_window_long(hwnd, index, 8)
}

unsafe extern "win64" fn SetWindowLongA(hwnd: usize, index: i32, value: i32) -> i32 {
    set_window_long(hwnd, index, value as u32 as usize, 4) as i32
}

unsafe extern "win64" fn SetWindowLongW(hwnd: usize, index: i32, value: i32) -> i32 {
    set_window_long(hwnd, index, value as u32 as usize, 4) as i32
}

unsafe extern "win64" fn SetWindowLongPtrA(hwnd: usize, index: i32, value: usize) -> usize {
    set_window_long(hwnd, index, value, 8)
}

unsafe extern "win64" fn SetWindowLongPtrW(hwnd: usize, index: i32, value: usize) -> usize {
    set_window_long(hwnd, index, value, 8)
}

const GCL_MENUNAME: i32 = -8;
const GCL_HBRBACKGROUND: i32 = -10;
const GCL_HCURSOR: i32 = -12;
const GCL_HICON: i32 = -14;
const GCL_HMODULE: i32 = -16;
const GCL_CBWNDEXTRA: i32 = -18;
const GCL_CBCLSEXTRA: i32 = -20;
const GCL_WNDPROC: i32 = -24;
const GCL_STYLE: i32 = -26;
const GCW_ATOM: i32 = -32;
const GCL_HICONSM: i32 = -34;

fn class_long(hwnd: usize, index: i32, new: Option<usize>) -> usize {
    let mut state = state();
    let Some(atom) = state.windows.get(&hwnd).map(|window| window.atom) else {
        drop(state);
        set_last_error(ERROR_INVALID_WINDOW_HANDLE);
        return 0;
    };
    let Some(class_index) = state.class_index(ClassName::Atom(atom)) else {
        return 0;
    };
    let class = &mut state.classes[class_index];
    let field = match index {
        GCL_MENUNAME => &mut class.menu,
        GCL_HBRBACKGROUND => &mut class.background,
        GCL_HCURSOR => &mut class.cursor,
        GCL_HICON => &mut class.icon,
        GCL_HMODULE => &mut class.instance,
        GCL_WNDPROC => &mut class.wndproc,
        GCL_HICONSM => &mut class.icon_small,
        GCL_CBWNDEXTRA => return class.window_extra,
        GCL_CBCLSEXTRA => return class.class_extra.len(),
        GCL_STYLE => {
            let old = class.style as usize;
            if let Some(new) = new {
                class.style = new as u32;
            }
            return old;
        }
        GCW_ATOM => return class.atom as usize,
        _ => {
            return match new {
                Some(new) => write_extra(&mut class.class_extra, index, 8, new),
                None => read_extra(&class.class_extra, index, 8),
            }
            .unwrap_or(0);
        }
    };
    match new {
        Some(new) => mem::replace(field, new),
        None => *field,
    }
}

unsafe extern "win64" fn GetClassLongPtrA(hwnd: usize, index: i32) -> usize {
    class_long(hwnd, index, None)
}

unsafe extern "win64" fn GetClassLongPtrW(hwnd: usize, index: i32) -> usize {
    class_long(hwnd, index, None)
}

unsafe extern "win64" fn GetClassLongA(hwnd: usize, index: i32) -> u32 {
    class_long(hwnd, index, None) as u32
}

unsafe extern "win64" fn SetClassLongPtrA(hwnd: usize, index: i32, value: usize) -> usize {
    class_long(hwnd, index, Some(value))
}

unsafe extern "win64" fn SetClassLongPtrW(hwnd: usize, index: i32, value: usize) -> usize {
    class_long(hwnd, index, Some(value))
}

unsafe extern "win64" fn GetClassNameA(hwnd: usize, buffer: *mut u8, size: i32) -> i32 {
    let name = window_class_name(hwnd);
    unsafe { write_a(&name, buffer, size.max(0) as usize) as i32 }
}

unsafe extern "win64" fn GetClassNameW(hwnd: usize, buffer: *mut u16, size: i32) -> i32 {
    let name = window_class_name(hwnd);
    unsafe { write_w(&name, buffer, size.max(0) as usize) as i32 }
}

fn window_class_name(hwnd: usize) -> String {
    let state = state();
    let atom = state
        .windows
        .get(&hwnd)
        .map(|window| window.atom)
        .unwrap_or(0);
    state
        .class_index(ClassName::Atom(atom))
        .map(|index| state.classes[index].name.clone())
        .unwrap_or_default()
}

fn set_text(hwnd: usize, text: String) -> i32 {
    {
        let mut state = state();
        let Some(window) = state.windows.get_mut(&hwnd) else {
            drop(state);
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            return 0;
        };
        window.text = text;
    }
    sync(hwnd);
    1
}

unsafe extern "win64" fn SetWindowTextA(hwnd: usize, text: *const u8) -> i32 {
    set_text(hwnd, unsafe { read_a(text) }.unwrap_or_default())
}

unsafe extern "win64" fn SetWindowTextW(hwnd: usize, text: *const u16) -> i32 {
    set_text(hwnd, unsafe { read_w(text) }.unwrap_or_default())
}

fn window_text(hwnd: usize) -> String {
    state()
        .windows
        .get(&hwnd)
        .map(|window| window.text.clone())
        .unwrap_or_default()
}

unsafe extern "win64" fn GetWindowTextA(hwnd: usize, buffer: *mut u8, size: i32) -> i32 {
    unsafe { write_a(&window_text(hwnd), buffer, size.max(0) as usize) as i32 }
}

unsafe extern "win64" fn GetWindowTextW(hwnd: usize, buffer: *mut u16, size: i32) -> i32 {
    unsafe { write_w(&window_text(hwnd), buffer, size.max(0) as usize) as i32 }
}

unsafe extern "win64" fn GetWindowTextLengthA(hwnd: usize) -> i32 {
    window_text(hwnd).len() as i32
}

unsafe extern "win64" fn GetWindowTextLengthW(hwnd: usize) -> i32 {
    window_text(hwnd).encode_utf16().count() as i32
}

/// The desktop window's thread and process, which aren't the game's, as on
/// Windows. Games check whether the window in front is their own this way.
/// macOS gives pids this low only to its own daemons.
const DESKTOP_THREAD: u32 = 0x10;
const DESKTOP_PROCESS: u32 = 4;

unsafe extern "win64" fn GetWindowThreadProcessId(hwnd: usize, process: *mut u32) -> u32 {
    if hwnd == DESKTOP {
        unsafe { put(process, DESKTOP_PROCESS) };
        return DESKTOP_THREAD;
    }
    match window_thread(hwnd) {
        Some(thread) => {
            unsafe { put(process, std::process::id()) };
            thread
        }
        None => {
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            0
        }
    }
}

unsafe extern "win64" fn GetDesktopWindow() -> usize {
    DESKTOP
}

unsafe extern "win64" fn GetParent(hwnd: usize) -> usize {
    let state = state();
    state.windows.get(&hwnd).map_or(0, |window| {
        if window.child() {
            window.parent
        } else {
            window.owner
        }
    })
}

unsafe extern "win64" fn GetActiveWindow() -> usize {
    state().active
}

/// The game's active window, or the desktop's while another app is in
/// front: on Windows another program's window is in front then, not none.
/// Just Cause 3 checks this every frame. It leaves full screen while another
/// window is in front and comes back when its own is, but with none in front
/// it loses track, and every second time it comes back it leaves full screen
/// for good.
unsafe extern "win64" fn GetForegroundWindow() -> usize {
    match state().active {
        0 => DESKTOP,
        active => active,
    }
}

unsafe extern "win64" fn SetForegroundWindow(hwnd: usize) -> i32 {
    if !is_window(hwnd) {
        return 0;
    }
    set_active(hwnd, false);
    1
}

unsafe extern "win64" fn SetActiveWindow(hwnd: usize) -> usize {
    let old = state().active;
    if is_window(hwnd) {
        set_active(hwnd, false);
    }
    old
}

unsafe extern "win64" fn GetFocus() -> usize {
    state().focus
}

unsafe extern "win64" fn SetFocus(hwnd: usize) -> usize {
    let old = {
        let mut state = state();
        if hwnd != 0 && !state.windows.contains_key(&hwnd) {
            drop(state);
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            return 0;
        }
        mem::replace(&mut state.focus, hwnd)
    };
    if old != hwnd {
        if old != 0 {
            send_activation(old, WM_KILLFOCUS, hwnd, 0);
        }
        if hwnd != 0 {
            send_activation(hwnd, WM_SETFOCUS, old, 0);
        }
    }
    old
}

unsafe extern "win64" fn EnableWindow(hwnd: usize, enable: i32) -> i32 {
    let was_disabled = {
        let mut state = state();
        let Some(window) = state.windows.get_mut(&hwnd) else {
            return 0;
        };
        let was_disabled = window.style & WS_DISABLED != 0;
        if enable != 0 {
            window.style &= !WS_DISABLED;
        } else {
            window.style |= WS_DISABLED;
        }
        was_disabled
    };
    if was_disabled != (enable == 0) {
        send(hwnd, WM_ENABLE, (enable != 0) as usize, 0);
    }
    was_disabled as i32
}

unsafe extern "win64" fn IsWindowEnabled(hwnd: usize) -> i32 {
    state()
        .windows
        .get(&hwnd)
        .is_some_and(|window| window.style & WS_DISABLED == 0) as i32
}

const GW_HWNDFIRST: u32 = 0;
const GW_HWNDLAST: u32 = 1;
const GW_HWNDNEXT: u32 = 2;
const GW_HWNDPREV: u32 = 3;
const GW_OWNER: u32 = 4;
const GW_CHILD: u32 = 5;

unsafe extern "win64" fn GetWindow(hwnd: usize, command: u32) -> usize {
    let state = state();
    let Some(window) = state.windows.get(&hwnd) else {
        if hwnd == DESKTOP && command == GW_CHILD {
            return state.z.first().copied().unwrap_or(0);
        }
        return 0;
    };
    let siblings = if window.child() {
        state.children(window.parent)
    } else {
        state.z.clone()
    };
    let position = siblings.iter().position(|&other| other == hwnd);
    match command {
        GW_HWNDFIRST => siblings.first().copied().unwrap_or(0),
        GW_HWNDLAST => siblings.last().copied().unwrap_or(0),
        GW_HWNDNEXT => position
            .and_then(|i| siblings.get(i + 1))
            .copied()
            .unwrap_or(0),
        GW_HWNDPREV => position
            .and_then(|i| i.checked_sub(1))
            .map_or(0, |i| siblings[i]),
        GW_OWNER => window.owner,
        GW_CHILD => state.children(hwnd).first().copied().unwrap_or(0),
        _ => 0,
    }
}

unsafe extern "win64" fn GetTopWindow(hwnd: usize) -> usize {
    if hwnd == 0 || hwnd == DESKTOP {
        return state().z.first().copied().unwrap_or(0);
    }
    state().children(hwnd).first().copied().unwrap_or(0)
}

type EnumWindowsProc = unsafe extern "win64" fn(usize, isize) -> i32;

unsafe extern "win64" fn EnumWindows(callback: EnumWindowsProc, parameter: isize) -> i32 {
    let windows = state().z.clone();
    for hwnd in windows {
        if is_window(hwnd) && unsafe { callback(hwnd, parameter) } == 0 {
            break;
        }
    }
    1
}

unsafe extern "win64" fn EnumDesktopWindows(
    _desktop: usize,
    callback: EnumWindowsProc,
    parameter: isize,
) -> i32 {
    unsafe { EnumWindows(callback, parameter) }
}

unsafe extern "win64" fn EnumChildWindows(
    parent: usize,
    callback: EnumWindowsProc,
    parameter: isize,
) -> i32 {
    let children = state().children(parent);
    for hwnd in children {
        if unsafe { callback(hwnd, parameter) } == 0 {
            break;
        }
    }
    1
}

unsafe extern "win64" fn OpenDesktopA(
    _name: *const u8,
    _flags: u32,
    _inherit: i32,
    _access: u32,
) -> usize {
    0x0001_0030
}

unsafe extern "win64" fn CloseDesktop(_desktop: usize) -> i32 {
    1
}

unsafe extern "win64" fn FindWindowA(class: *const u8, name: *const u8) -> usize {
    unsafe { find_window(class.cast(), name.cast(), false) }
}

unsafe extern "win64" fn FindWindowW(class: *const u16, name: *const u16) -> usize {
    unsafe { find_window(class.cast(), name.cast(), true) }
}

unsafe fn find_window(class: *const c_void, name: *const c_void, wide: bool) -> usize {
    let class = unsafe { class_name(class, wide) };
    let name = unsafe { read_text(name, wide) };
    let state = state();
    let atom = class
        .and_then(|class| state.class_index(class))
        .map(|index| state.classes[index].atom);
    state
        .z
        .iter()
        .copied()
        .find(|hwnd| {
            let window = &state.windows[hwnd];
            atom.is_none_or(|atom| window.atom == atom)
                && name.as_ref().is_none_or(|name| window.text == *name)
        })
        .unwrap_or(0)
}

/// Makes a window the active one, and tells the windows that changed. When
/// AppKit made the change itself, it isn't told again.
fn set_active(hwnd: usize, from_appkit: bool) {
    let old = {
        let mut state = state();
        if hwnd != 0
            && state
                .windows
                .get(&hwnd)
                .is_none_or(|window| window.message_only)
        {
            return;
        }
        if state.active == hwnd {
            return;
        }
        if hwnd != 0 {
            state.z.retain(|&other| other != hwnd);
            state.z.insert(0, hwnd);
        }
        mem::replace(&mut state.active, hwnd)
    };
    if old != 0 {
        send_activation(old, WM_NCACTIVATE, 0, 0);
        send_activation(old, WM_ACTIVATE, WA_INACTIVE, hwnd as isize);
    }
    activated(old, hwnd, from_appkit);
}

/// Tells `hwnd`, the active window now, that it is, and gives it the focus.
fn activated(old: usize, hwnd: usize, from_appkit: bool) {
    if hwnd != 0 {
        send_activation(hwnd, WM_NCACTIVATE, 1, 0);
        send_activation(hwnd, WM_ACTIVATE, WA_ACTIVE, old as isize);
        unsafe { SetFocus(hwnd) };
        if !from_appkit {
            on_main(move || unsafe {
                let ns_window = state()
                    .windows
                    .get(&hwnd)
                    .map_or(0, |window| window.ns_window);
                if ns_window != 0 {
                    send!(ns_window as Id, "makeKeyAndOrderFront:", ptr::null_mut::<c_void>() => Id; ());
                    let app = send!(class("NSApplication"), "sharedApplication");
                    send!(app, "activateIgnoringOtherApps:", true => bool; ());
                }
            });
        }
    } else {
        unsafe { SetFocus(0) };
    }
    update_presentation();
}

// ---- Messages ----

/// Windows' MSG.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Msg {
    pub hwnd: usize,
    pub message: u32,
    pub wparam: usize,
    pub lparam: isize,
    pub time: u32,
    pub pt: [i32; 2],
    pub private: u32,
}

struct Posted {
    msg: Msg,
    /// The characters a key press typed, for TranslateMessage.
    text: String,
}

struct Reply {
    result: Mutex<Option<isize>>,
    done: Condvar,
}

/// A message sent from another thread (or from AppKit, with no reply).
struct Sent {
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
    reply: Option<Arc<Reply>>,
}

#[derive(Default)]
struct Queue {
    posted: VecDeque<Posted>,
    sent: VecDeque<Sent>,
    quit: Option<i32>,
    /// The last key press that PeekMessage returned, and its characters.
    last_key: Option<(Msg, String)>,
}

struct Queues {
    queues: Mutex<HashMap<u32, Queue>>,
    changed: Condvar,
}

static QUEUES: LazyLock<Queues> = LazyLock::new(|| Queues {
    queues: Mutex::new(HashMap::new()),
    changed: Condvar::new(),
});

fn queues() -> MutexGuard<'static, HashMap<u32, Queue>> {
    QUEUES.queues.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_msg(hwnd: usize, message: u32, wparam: usize, lparam: isize) -> Msg {
    let (x, y) = cursor_position();
    Msg {
        hwnd,
        message,
        wparam,
        lparam,
        time: unsafe { timeGetTime() },
        pt: [x, y],
        private: 0,
    }
}

fn post_to_thread(thread: u32, msg: Msg, text: String) {
    queues()
        .entry(thread)
        .or_default()
        .posted
        .push_back(Posted { msg, text });
    QUEUES.changed.notify_all();
}

/// Posts a message to the thread that owns `hwnd`.
fn post(hwnd: usize, message: u32, wparam: usize, lparam: isize, text: String) -> bool {
    let Some(thread) = window_thread(hwnd) else {
        return false;
    };
    post_to_thread(thread, new_msg(hwnd, message, wparam, lparam), text);
    true
}

/// Calls a window procedure.
fn call_wndproc(wndproc: usize, hwnd: usize, message: u32, wparam: usize, lparam: isize) -> isize {
    if wndproc == 0 {
        return 0;
    }
    let wndproc: WndProc = unsafe { mem::transmute(wndproc) };
    unsafe { wndproc(hwnd, message, wparam, lparam) }
}

/// Calls a window's procedure on this thread.
fn call_window(hwnd: usize, message: u32, wparam: usize, lparam: isize) -> isize {
    let wndproc = state()
        .windows
        .get(&hwnd)
        .map_or(0, |window| window.wndproc);
    call_wndproc(wndproc, hwnd, message, wparam, lparam)
}

/// Sends a message and waits for the answer, like SendMessage. A window
/// that another thread owns gets it the next time that thread checks for
/// messages.
fn send(hwnd: usize, message: u32, wparam: usize, lparam: isize) -> isize {
    let Some(owner) = window_thread(hwnd) else {
        set_last_error(ERROR_INVALID_WINDOW_HANDLE);
        return 0;
    };
    let thread = thread_id();
    if owner == thread {
        return call_window(hwnd, message, wparam, lparam);
    }
    let reply = Arc::new(Reply {
        result: Mutex::new(None),
        done: Condvar::new(),
    });
    queues().entry(owner).or_default().sent.push_back(Sent {
        hwnd,
        message,
        wparam,
        lparam,
        reply: Some(reply.clone()),
    });
    QUEUES.changed.notify_all();
    // Windows waits forever. A thread that never checks its messages would
    // stop the game, so this gives up after a while, but only while the
    // message is still waiting: once the window has it, `lparam` may point
    // at this thread's memory, so this waits for the answer.
    let start = Instant::now();
    let mut gave_up = false;
    loop {
        process_sent(thread);
        let result = reply.result.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut result, _) = reply
            .done
            .wait_timeout_while(result, Duration::from_millis(20), |result| result.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(result) = result.take() {
            return result;
        }
        drop(result);
        if !gave_up && start.elapsed() > SEND_TIMEOUT {
            let mut queues = queues();
            let queue = queues.entry(owner).or_default();
            let waiting = queue.sent.iter().position(|sent| {
                sent.reply
                    .as_ref()
                    .is_some_and(|other| Arc::ptr_eq(other, &reply))
            });
            if let Some(index) = waiting {
                queue.sent.remove(index);
                drop(queues);
                log!("user32: thread {owner} didn't answer message {message:#x}");
                return 0;
            }
            gave_up = true;
            drop(queues);
            log!("user32: thread {owner} is still answering message {message:#x}");
        }
    }
}

/// How long SendMessage waits for another thread to take its message.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Sends an activation or focus message. The main thread doesn't wait for a
/// window on another thread: it runs AppKit's events, and a thread that
/// isn't checking its messages would hold them up for seconds. The window
/// gets the message the next time its thread checks, in order. These
/// messages carry no pointers, so nothing has to outlive the wait.
fn send_activation(hwnd: usize, message: u32, wparam: usize, lparam: isize) -> isize {
    let elsewhere = window_thread(hwnd).is_some_and(|owner| owner != thread_id());
    if elsewhere && is_main_thread() {
        notify(hwnd, message, wparam, lparam);
        return 0;
    }
    send(hwnd, message, wparam, lparam)
}

/// Tells a window something without waiting, like SendNotifyMessage. It
/// arrives the next time its thread checks for messages, before posted ones.
fn notify(hwnd: usize, message: u32, wparam: usize, lparam: isize) {
    let Some(owner) = window_thread(hwnd) else {
        return;
    };
    queues().entry(owner).or_default().sent.push_back(Sent {
        hwnd,
        message,
        wparam,
        lparam,
        reply: None,
    });
    QUEUES.changed.notify_all();
}

/// Handles the messages that other threads sent to this one.
fn process_sent(thread: u32) {
    loop {
        let Some(sent) = queues()
            .get_mut(&thread)
            .and_then(|queue| queue.sent.pop_front())
        else {
            return;
        };
        if sent.message == LEAVE_FULL_SCREEN {
            leave_full_screen_for(sent.hwnd);
            continue;
        }
        let result = call_window(sent.hwnd, sent.message, sent.wparam, sent.lparam);
        if let Some(reply) = sent.reply {
            *reply.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            reply.done.notify_all();
        }
    }
}

const PM_REMOVE: u32 = 1;

/// Which messages PeekMessage and GetMessage look for.
struct Filter {
    /// None for any window's and the thread's own messages. Otherwise
    /// these windows': a window and its children, or 0 for the thread's.
    windows: Option<Vec<usize>>,
    min: u32,
    max: u32,
}

impl Filter {
    fn new(hwnd: usize, min: u32, max: u32) -> Filter {
        let windows = match hwnd {
            0 => None,
            usize::MAX => Some(vec![0]),
            hwnd => Some(state().family(hwnd)),
        };
        Filter { windows, min, max }
    }

    fn window(&self, hwnd: usize) -> bool {
        self.windows
            .as_ref()
            .is_none_or(|windows| windows.contains(&hwnd))
    }

    fn matches(&self, msg: &Msg) -> bool {
        self.window(msg.hwnd) && in_range(msg.message, self.min, self.max)
    }

    /// Whether WM_QUIT counts. It comes whatever the range is.
    fn quit(&self) -> bool {
        self.windows.is_none() || self.window(0)
    }
}

fn in_range(message: u32, min: u32, max: u32) -> bool {
    (min == 0 && max == 0) || (min <= message && message <= max)
}

fn is_key_down(message: u32) -> bool {
    message == WM_KEYDOWN || message == WM_SYSKEYDOWN
}

/// PeekMessage: reads AppKit's events, handles sent messages, then returns
/// the next message that matches.
fn peek(hwnd: usize, min: u32, max: u32, flags: u32) -> Option<Msg> {
    let thread = thread_id();
    pump_events();
    process_sent(thread);
    let remove = flags & PM_REMOVE != 0;
    let filter = Filter::new(hwnd, min, max);
    {
        let mut queues = queues();
        let queue = queues.entry(thread).or_default();
        if let Some(index) = queue
            .posted
            .iter()
            .position(|posted| filter.matches(&posted.msg))
        {
            let (msg, text) = if remove {
                let posted = queue.posted.remove(index).unwrap();
                (posted.msg, posted.text)
            } else {
                (queue.posted[index].msg, queue.posted[index].text.clone())
            };
            if is_key_down(msg.message) {
                queue.last_key = Some((msg, text));
            }
            return Some(msg);
        }
        if let Some(code) = queue.quit
            && filter.quit()
        {
            if remove {
                queue.quit = None;
            }
            return Some(new_msg(0, WM_QUIT, code as usize, 0));
        }
    }
    if in_range(WM_PAINT, min, max) {
        let state = state();
        let mut windows: Vec<(&usize, &Window)> = state.windows.iter().collect();
        windows.sort_by_key(|(hwnd, _)| **hwnd);
        let painting = windows.into_iter().find(|(handle, window)| {
            window.thread == thread
                && window.needs_paint
                && window.visible()
                && filter.window(**handle)
        });
        if let Some((&handle, _)) = painting {
            drop(state);
            return Some(new_msg(handle, WM_PAINT, 0, 0));
        }
    }
    None
}

unsafe extern "win64" fn PeekMessageA(
    msg: *mut Msg,
    hwnd: usize,
    min: u32,
    max: u32,
    flags: u32,
) -> i32 {
    match peek(hwnd, min, max, flags) {
        Some(found) => {
            unsafe { put(msg, found) };
            1
        }
        None => 0,
    }
}

unsafe extern "win64" fn PeekMessageW(
    msg: *mut Msg,
    hwnd: usize,
    min: u32,
    max: u32,
    flags: u32,
) -> i32 {
    unsafe { PeekMessageA(msg, hwnd, min, max, flags) }
}

unsafe extern "win64" fn GetMessageA(msg: *mut Msg, hwnd: usize, min: u32, max: u32) -> i32 {
    loop {
        if hwnd != 0 && hwnd != usize::MAX && !is_window(hwnd) {
            set_last_error(ERROR_INVALID_WINDOW_HANDLE);
            return -1;
        }
        if let Some(found) = peek(hwnd, min, max, PM_REMOVE) {
            unsafe { put(msg, found) };
            return (found.message != WM_QUIT) as i32;
        }
        wait_for_messages(&Filter::new(hwnd, min, max), Duration::from_millis(10));
    }
}

unsafe extern "win64" fn GetMessageW(msg: *mut Msg, hwnd: usize, min: u32, max: u32) -> i32 {
    unsafe { GetMessageA(msg, hwnd, min, max) }
}

unsafe extern "win64" fn WaitMessage() -> i32 {
    wait_for_messages(&Filter::new(0, 0, 0), Duration::from_millis(10));
    1
}

/// Waits a little for an AppKit event, or for a message from another
/// thread that `filter` takes.
fn wait_for_messages(filter: &Filter, timeout: Duration) {
    if is_main_thread() {
        autoreleasepool(|| unsafe {
            let app = app();
            let until = send!(class("NSDate"), "dateWithTimeIntervalSinceNow:", timeout.as_secs_f64() => f64);
            send!(app, "nextEventMatchingMask:untilDate:inMode:dequeue:",
                u64::MAX => u64, until => Id, NSDefaultRunLoopMode => Id, false => bool);
        });
    } else {
        let queues = queues();
        let thread = thread_id();
        let _ = QUEUES
            .changed
            .wait_timeout_while(queues, timeout, |queues| {
                queues.get(&thread).is_none_or(|queue| {
                    queue.sent.is_empty()
                        && !queue
                            .posted
                            .iter()
                            .any(|posted| filter.matches(&posted.msg))
                        && (queue.quit.is_none() || !filter.quit())
                })
            });
    }
}

unsafe extern "win64" fn TranslateMessage(msg: *const Msg) -> i32 {
    let Some(msg) = (unsafe { msg.as_ref() }) else {
        return 0;
    };
    if !is_key_down(msg.message) {
        return (msg.message == WM_KEYUP || msg.message == WM_SYSKEYUP) as i32;
    }
    let thread = thread_id();
    let mut queues = queues();
    let queue = queues.entry(thread).or_default();
    let text = match &queue.last_key {
        Some((last, text))
            if last.hwnd == msg.hwnd && last.wparam == msg.wparam && last.lparam == msg.lparam =>
        {
            text.clone()
        }
        _ => return 1,
    };
    let message = if msg.message == WM_SYSKEYDOWN {
        WM_SYSCHAR
    } else {
        WM_CHAR
    };
    // The characters come next, before anything else.
    for unit in text.encode_utf16().collect::<Vec<_>>().into_iter().rev() {
        let posted = Msg {
            message,
            wparam: unit as usize,
            ..*msg
        };
        queue.posted.push_front(Posted {
            msg: posted,
            text: String::new(),
        });
    }
    1
}

unsafe extern "win64" fn DispatchMessageA(msg: *const Msg) -> isize {
    let Some(msg) = (unsafe { msg.as_ref() }) else {
        return 0;
    };
    if msg.message == WM_TIMER && msg.lparam != 0 {
        let timer: unsafe extern "win64" fn(usize, u32, usize, u32) =
            unsafe { mem::transmute(msg.lparam) };
        unsafe { timer(msg.hwnd, WM_TIMER, msg.wparam, msg.time) };
        return 0;
    }
    if msg.hwnd == 0 {
        return 0;
    }
    call_window(msg.hwnd, msg.message, msg.wparam, msg.lparam)
}

unsafe extern "win64" fn DispatchMessageW(msg: *const Msg) -> isize {
    unsafe { DispatchMessageA(msg) }
}

unsafe extern "win64" fn PostMessageA(
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> i32 {
    if hwnd == 0 {
        post_to_thread(
            thread_id(),
            new_msg(0, message, wparam, lparam),
            String::new(),
        );
        return 1;
    }
    if hwnd == HWND_BROADCAST {
        let windows = state().z.clone();
        for hwnd in windows {
            post(hwnd, message, wparam, lparam, String::new());
        }
        return 1;
    }
    if post(hwnd, message, wparam, lparam, String::new()) {
        1
    } else {
        set_last_error(ERROR_INVALID_WINDOW_HANDLE);
        0
    }
}

unsafe extern "win64" fn PostMessageW(
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> i32 {
    unsafe { PostMessageA(hwnd, message, wparam, lparam) }
}

unsafe extern "win64" fn PostThreadMessageA(
    thread: u32,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> i32 {
    post_to_thread(thread, new_msg(0, message, wparam, lparam), String::new());
    1
}

unsafe extern "win64" fn PostThreadMessageW(
    thread: u32,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> i32 {
    unsafe { PostThreadMessageA(thread, message, wparam, lparam) }
}

unsafe extern "win64" fn PostQuitMessage(code: i32) {
    queues().entry(thread_id()).or_default().quit = Some(code);
    QUEUES.changed.notify_all();
}

unsafe extern "win64" fn SendMessageA(
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if hwnd == HWND_BROADCAST {
        let windows = state().z.clone();
        for hwnd in windows {
            send(hwnd, message, wparam, lparam);
        }
        return 0;
    }
    send(hwnd, message, wparam, lparam)
}

unsafe extern "win64" fn SendMessageW(
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    unsafe { SendMessageA(hwnd, message, wparam, lparam) }
}

unsafe extern "win64" fn CallWindowProcA(
    wndproc: usize,
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    call_wndproc(wndproc, hwnd, message, wparam, lparam)
}

unsafe extern "win64" fn CallWindowProcW(
    wndproc: usize,
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    call_wndproc(wndproc, hwnd, message, wparam, lparam)
}

pub unsafe extern "win64" fn DefWindowProcA(
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    def_window_proc(hwnd, message, wparam, lparam, false)
}

pub unsafe extern "win64" fn DefWindowProcW(
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    def_window_proc(hwnd, message, wparam, lparam, true)
}

const VK_F4: usize = 0x73;

fn def_window_proc(hwnd: usize, message: u32, wparam: usize, lparam: isize, wide: bool) -> isize {
    match message {
        WM_NCCREATE | WM_ERASEBKGND | WM_NCACTIVATE | 0x0011 => 1,
        WM_MOUSEACTIVATE => 1,
        WM_NCHITTEST => HTCLIENT as isize,
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_PAINT => {
            validate(hwnd);
            0
        }
        WM_SETCURSOR => {
            if low_word(lparam as usize) as i32 != HTCLIENT {
                return 0;
            }
            let cursor = class_long(hwnd, GCL_HCURSOR, None);
            unsafe { SetCursor(cursor) };
            1
        }
        WM_SYSCOMMAND => {
            match wparam & 0xFFF0 {
                SC_CLOSE => {
                    send(hwnd, WM_CLOSE, 0, 0);
                }
                SC_MINIMIZE => unsafe {
                    ShowWindow(hwnd, 6);
                },
                SC_MAXIMIZE => unsafe {
                    ShowWindow(hwnd, 3);
                },
                SC_RESTORE => unsafe {
                    ShowWindow(hwnd, 9);
                },
                _ => {}
            }
            0
        }
        WM_SYSKEYDOWN => {
            if wparam == VK_F4 {
                send(hwnd, WM_SYSCOMMAND, SC_CLOSE, 0);
            }
            0
        }
        WM_SETTEXT => {
            let text = unsafe { read_text(lparam as *const c_void, wide) }.unwrap_or_default();
            set_text(hwnd, text) as isize
        }
        WM_GETTEXT => unsafe {
            write_text(&window_text(hwnd), lparam as *mut c_void, wparam, wide) as isize
        },
        WM_GETTEXTLENGTH => {
            let text = window_text(hwnd);
            (if wide {
                text.encode_utf16().count()
            } else {
                text.len()
            }) as isize
        }
        WM_WINDOWPOSCHANGED => {
            let flags = unsafe { (lparam as *const WindowPos).as_ref() }.map_or(0, |pos| pos.flags);
            if flags & SWP_NOCLIENTSIZE == 0 {
                send_size(hwnd);
            }
            if flags & SWP_NOCLIENTMOVE == 0 {
                send_move(hwnd);
            }
            0
        }
        WM_ACTIVATE => {
            if low_word(wparam) != 0 && state().focus != hwnd {
                unsafe { SetFocus(hwnd) };
            }
            0
        }
        WM_SETICON | WM_GETICON => {
            let mut state = state();
            let Some(window) = state.windows.get_mut(&hwnd) else {
                return 0;
            };
            let slot = &mut window.icons[(wparam & 1) ^ 1];
            if message == WM_SETICON {
                mem::replace(slot, lparam as usize) as isize
            } else {
                *slot as isize
            }
        }
        _ => 0,
    }
}

// ---- AppKit ----

fn app() -> Id {
    static READY: OnceLock<usize> = OnceLock::new();
    *READY.get_or_init(|| unsafe {
        let app = send!(class("NSApplication"), "sharedApplication");
        add_menu(app);
        send!(app, "finishLaunching"; ());
        // Controllers connect while the main thread reads events. Windows
        // also gives the game its controllers while it's behind other apps.
        let controllers = class("GCController");
        if send!(controllers, "respondsToSelector:", selector("setShouldMonitorBackgroundEvents:") => Id; bool) {
            send!(controllers, "setShouldMonitorBackgroundEvents:", true => bool; ());
        }
        send!(controllers, "controllers");
        app as usize
    }) as Id
}

/// The app menu, so ⌘Q and ⌘H work.
unsafe fn add_menu(app: Id) {
    unsafe {
        let bar = send!(send!(class("NSMenu"), "alloc"), "init");
        let item = send!(send!(class("NSMenuItem"), "alloc"), "init");
        send!(bar, "addItem:", item => Id; ());
        let menu = send!(send!(class("NSMenu"), "alloc"), "init");
        let hide = send!(menu, "addItemWithTitle:action:keyEquivalent:",
            string("Hide Just Cause 3") => Id, selector("hide:") => Id, string("h") => Id);
        let _ = hide;
        let quit = send!(menu, "addItemWithTitle:action:keyEquivalent:",
            string("Quit Just Cause 3") => Id, selector("quit:") => Id, string("q") => Id);
        send!(quit, "setTarget:", delegate() => Id; ());
        send!(item, "setSubmenu:", menu => Id; ());
        send!(app, "setMainMenu:", bar => Id; ());
    }
}

/// Set while this file changes an NSWindow itself, so the window's
/// delegate doesn't report the change back as if the player made it.
static SYNCING: AtomicBool = AtomicBool::new(false);

/// Work that AppKit's callbacks leave for after the current event, so the
/// game's code never runs in the middle of AppKit's.
static DEFERRED: Mutex<Vec<Box<dyn FnOnce() + Send>>> = Mutex::new(Vec::new());

fn defer(work: impl FnOnce() + Send + 'static) {
    DEFERRED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Box::new(work));
}

fn run_deferred() {
    loop {
        let work = mem::take(&mut *DEFERRED.lock().unwrap_or_else(PoisonError::into_inner));
        if work.is_empty() {
            return;
        }
        for work in work {
            work();
        }
    }
}

/// Reads AppKit's events and turns them into Windows messages. Only the
/// main thread can.
fn pump_events() {
    if !is_main_thread() {
        return;
    }
    autoreleasepool(|| unsafe {
        let app = app();
        loop {
            let event = send!(app, "nextEventMatchingMask:untilDate:inMode:dequeue:",
                u64::MAX => u64, send!(class("NSDate"), "distantPast") => Id,
                NSDefaultRunLoopMode => Id, true => bool);
            if event.is_null() {
                break;
            }
            if translate_event(event) {
                send!(app, "sendEvent:", event => Id; ());
            }
        }
        send!(app, "updateWindows"; ());
        let active = send!(app, "isActive"; bool);
        if lock_first_activation().should_ask(Instant::now(), active) {
            send!(app, "activateIgnoringOtherApps:", true => bool; ());
        }
        if active != state().app_active {
            app_activated(active);
        }
    });
    run_deferred();
    if let Some(work) = MESSAGE_CHECK.get() {
        work();
    }
    update_cursor();
}

/// Work for the game's main thread each time it checks its messages.
static MESSAGE_CHECK: OnceLock<fn()> = OnceLock::new();

/// Sets what the main thread does as it checks its messages. mod.rs wires
/// it.
pub fn set_message_check(work: fn()) {
    let _ = MESSAGE_CHECK.set(work);
}

/// Brings the game to the front when its first window shows, as Windows does
/// for a program that was just started. macOS may say no for a while, such as
/// when the game was started from a process in the background, so this asks
/// again until the app is active or a few seconds have passed. Once the app
/// has been active, it's the player's to switch away from.
#[derive(Debug, Default)]
pub struct FirstActivation {
    /// When the first window showed.
    shown: Option<Instant>,
    /// When this last asked.
    asked: Option<Instant>,
    done: bool,
}

impl FirstActivation {
    /// How often to ask, and for how long.
    const EVERY: Duration = Duration::from_millis(250);
    const FOR: Duration = Duration::from_secs(10);

    /// The first window showed, and the app asked to be active.
    pub fn shown(&mut self, now: Instant) {
        if self.shown.is_none() {
            self.shown = Some(now);
            self.asked = Some(now);
        }
    }

    /// Whether to ask macOS to make the app active, now that it is `active`
    /// or not.
    pub fn should_ask(&mut self, now: Instant, active: bool) -> bool {
        let Some(shown) = self.shown else {
            return false;
        };
        if active || now.saturating_duration_since(shown) > Self::FOR {
            self.done = true;
        }
        if self.done
            || self
                .asked
                .is_some_and(|asked| now.saturating_duration_since(asked) < Self::EVERY)
        {
            return false;
        }
        self.asked = Some(now);
        true
    }
}

fn lock_first_activation() -> MutexGuard<'static, FirstActivation> {
    static FIRST_ACTIVATION: Mutex<FirstActivation> = Mutex::new(FirstActivation {
        shown: None,
        asked: None,
        done: false,
    });
    FIRST_ACTIVATION
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Tells the game that the app became active or inactive, in Windows'
/// order. As on Windows, which window is in front and whether it's minimised
/// are already right when the game hears.
fn app_activated(active: bool) {
    let (windows, old, returning) = {
        let mut state = state();
        state.app_active = active;
        let old = state.active;
        let returning = if active { returning_window(&state) } else { 0 };
        let mut restored = false;
        if let Some(window) = state.windows.get_mut(&returning) {
            // Alt-Tab brings a minimised game back on Windows; Cmd-Tab
            // leaves it in the Dock.
            restored = mem::take(&mut window.minimized);
            window.style &= !WS_MINIMIZE;
        }
        if returning != 0 {
            state.z.retain(|&other| other != returning);
            state.z.insert(0, returning);
        }
        state.active = returning;
        // Starting up isn't coming back.
        let came_back = active && state.away;
        state.away = !active;
        state.returned = (came_back && returning != 0).then(|| (returning, Instant::now()));
        (state.z.clone(), old, (returning, restored))
    };
    let (returning, restored) = returning;
    if !active {
        release_all_keys();
        if old != 0 {
            send_activation(old, WM_NCACTIVATE, 0, 0);
            send_activation(old, WM_ACTIVATE, WA_INACTIVE, 0);
        }
    }
    // AppKit waits for this, so windows on other threads hear it when they
    // next check their messages, instead of AppKit waiting for them.
    let thread = thread_id();
    for hwnd in windows {
        if window_thread(hwnd) == Some(thread) {
            call_window(hwnd, WM_ACTIVATEAPP, active as usize, 0);
        } else {
            notify(hwnd, WM_ACTIVATEAPP, active as usize, 0);
        }
    }
    if active {
        if restored {
            send_size_and_move(returning);
        }
        if returning != 0 {
            sync(returning);
        }
        activated(old, returning, true);
    } else {
        unsafe { SetFocus(0) };
        leave_full_screen();
    }
    gamma_activated(active);
    update_presentation();
}

/// For tests: what macOS does when the player switches apps.
pub mod testing {
    /// Tells the game that the app became active or inactive, as when the
    /// player Cmd-Tabs.
    pub fn app_activated(active: bool) {
        super::app_activated(active);
    }

    /// Runs what AppKit's callbacks left for the game's thread.
    pub fn run_deferred() {
        super::run_deferred();
    }
}

/// The window the player comes back to: the one AppKit made key, such as a
/// window they clicked, or else the top one.
fn returning_window(state: &State) -> usize {
    let key = unsafe { send!(app(), "keyWindow") } as usize;
    if let Some(&hwnd) = state.by_ns_window.get(&key) {
        return hwnd;
    }
    state
        .z
        .iter()
        .copied()
        .find(|hwnd| {
            state
                .windows
                .get(hwnd)
                .is_some_and(|window| window.visible() && !window.child() && window.ns_window != 0)
        })
        .unwrap_or(0)
}

/// How long after the player comes back the game may still minimise its
/// window for them having left.
const LATE_MINIMISE: Duration = Duration::from_secs(3);

/// Whether minimising `hwnd` is the game catching up with the player having
/// left: the app is active, the player came back to this window a moment
/// ago, and it's the first minimise since. Other minimises, such as the
/// player's or a launcher's, stay.
fn late_minimise(hwnd: usize) -> bool {
    let mut state = state();
    state.app_active
        && state
            .returned
            .take_if(|&mut (returned, at)| returned == hwnd && at.elapsed() < LATE_MINIMISE)
            .is_some()
}

/// Puts a window the game minimised just after the player came back. The
/// game may handle the player leaving after they've come back, as Windows
/// tells it straight away and macOS doesn't, and nothing would bring the
/// window back.
fn restore_if_still_active(hwnd: usize) {
    let activate = {
        let mut state = state();
        let active = state.active;
        if !state.app_active {
            return;
        }
        match state.windows.get_mut(&hwnd) {
            Some(window) if window.minimized && !window.child() => {
                window.minimized = false;
                window.style &= !WS_MINIMIZE;
            }
            _ => return,
        }
        // Another window the player is in keeps the focus.
        active == 0 || active == hwnd
    };
    sync(hwnd);
    send_size_and_move(hwnd);
    if activate {
        set_active(hwnd, false);
    }
}

/// Releases every key and button, so none stays down while the game can't
/// see it come up.
fn release_all_keys() {
    let (focus, keys) = {
        let mut state = state();
        let keys = mem::replace(&mut state.keys, [0; 256]);
        (state.focus, keys)
    };
    for (vk, &state) in keys.iter().enumerate() {
        if state & 0x80 != 0 && vk > VK_XBUTTON2 as usize && focus != 0 {
            let message = if vk == VK_MENU as usize {
                WM_SYSKEYUP
            } else {
                WM_KEYUP
            };
            post(
                focus,
                message,
                vk,
                0xC000_0001_u32 as i32 as isize,
                String::new(),
            );
        }
    }
    dinput_release_all();
}

/// Hides the Dock and the menu bar, and shows the display at its own
/// resolution, while a full-screen window is active.
fn update_presentation() {
    on_main(|| {
        let full_screen = {
            let state = state();
            state.app_active
                && state
                    .windows
                    .get(&state.active)
                    .is_some_and(|w| w.visible() && w.full_screen())
        };
        // NSApplicationPresentationHideDock | NSApplicationPresentationHideMenuBar.
        let options: u64 = if full_screen { 2 | 8 } else { 0 };
        unsafe {
            let app = app();
            if send!(app, "presentationOptions"; u64) != options {
                send!(app, "setPresentationOptions:", options => u64; ());
            }
        }
        switch_real_mode(full_screen);
    });
}

/// Makes AppKit match a window's state.
fn sync(hwnd: usize) {
    on_main(move || sync_now(hwnd));
}

fn sync_now(hwnd: usize) {
    let mapping = mapping();
    let (visible, minimized, full_screen, style, client, text, mut ns_window, active) = {
        let state = state();
        let Some(window) = state.windows.get(&hwnd) else {
            return;
        };
        if window.child() || window.message_only {
            return;
        }
        let client = window.client().offset(window.rect.left, window.rect.top);
        (
            window.visible(),
            window.minimized,
            window.full_screen(),
            window.style,
            client,
            window.text.clone(),
            window.ns_window,
            state.active == hwnd,
        )
    };
    note_full_screen(hwnd, visible && full_screen);
    if !visible && ns_window == 0 {
        return;
    }
    let layer = ensure_layer(hwnd);
    if layer == 0 {
        // Destroyed since, on another thread.
        return;
    }
    let mask: u64 = if full_screen || style & WS_CAPTION != WS_CAPTION {
        0
    } else {
        1 | if style & WS_SYSMENU != 0 { 2 } else { 0 }
            | if style & WS_MINIMIZEBOX != 0 { 4 } else { 0 }
            | if style & WS_THICKFRAME != 0 { 8 } else { 0 }
    };
    let screen = screen().bounds;
    let content = if full_screen {
        CGRect::new(0.0, 0.0, screen.size.width, screen.size.height)
    } else {
        mapping.to_appkit(client)
    };
    // Where the game's picture goes in the window's content.
    let picture = if full_screen {
        let picture = mapping.to_appkit(client);
        CGRect {
            origin: CGPoint {
                x: picture.origin.x - content.origin.x,
                y: picture.origin.y - content.origin.y,
            },
            ..picture
        }
    } else {
        CGRect::new(0.0, 0.0, content.size.width, content.size.height)
    };
    SYNCING.store(true, Ordering::Relaxed);
    autoreleasepool(|| unsafe {
        let app = app();
        if ns_window == 0 {
            // The first window: the app gets its Dock icon and comes forward.
            send!(app, "setActivationPolicy:", 0_isize => isize; bool);
            ns_window = create_ns_window(hwnd, content, mask, layer as Id) as usize;
            if ns_window == 0 {
                return;
            }
            send!(app, "activateIgnoringOtherApps:", true => bool; ());
            lock_first_activation().shown(Instant::now());
        }
        let window = ns_window as Id;
        if send!(window, "styleMask"; u64) != mask {
            send!(window, "setStyleMask:", mask => u64; ());
        }
        let frame = send_rect_rect(window, "frameRectForContentRect:", content, 0);
        if send_rect(window, "frame") != frame {
            send!(window, "setFrame:display:", frame => CGRect, true => bool; ());
        }
        send!(window, "setTitle:", string(&text) => Id; ());
        let layer = layer as Id;
        send!(class("CATransaction"), "begin"; ());
        send!(class("CATransaction"), "setDisableActions:", true => bool; ());
        send!(layer, "setFrame:", picture => CGRect; ());
        send!(layer, "setContentsScale:", send!(window, "backingScaleFactor"; f64) => f64; ());
        send!(class("CATransaction"), "commit"; ());
        if !visible {
            send!(window, "orderOut:", ptr::null_mut::<c_void>() => Id; ());
        } else if minimized {
            if !send!(window, "isMiniaturized"; bool) {
                send!(window, "miniaturize:", ptr::null_mut::<c_void>() => Id; ());
            }
        } else {
            if send!(window, "isMiniaturized"; bool) {
                send!(window, "deminiaturize:", ptr::null_mut::<c_void>() => Id; ());
            }
            if active {
                send!(window, "makeKeyAndOrderFront:", ptr::null_mut::<c_void>() => Id; ());
            } else if !send!(window, "isVisible"; bool) {
                send!(window, "orderFront:", ptr::null_mut::<c_void>() => Id; ());
            }
        }
    });
    SYNCING.store(false, Ordering::Relaxed);
    update_presentation();
}

/// Makes a window's CAMetalLayer if it has none yet.
fn ensure_layer(hwnd: usize) -> usize {
    make_layer(hwnd).map_or(0, |(layer, _)| layer)
}

unsafe fn create_ns_window(hwnd: usize, content: CGRect, mask: u64, layer: Id) -> Id {
    unsafe {
        let window = send!(send!(game_window_class(), "alloc"),
            "initWithContentRect:styleMask:backing:defer:",
            content => CGRect, mask => u64, 2_u64 => u64, false => bool);
        send!(window, "setReleasedWhenClosed:", false => bool; ());
        send!(window, "setDelegate:", delegate() => Id; ());
        send!(window, "setAcceptsMouseMovedEvents:", true => bool; ());
        let black = send!(class("NSColor"), "blackColor");
        send!(window, "setBackgroundColor:", black => Id; ());
        let bounds = CGRect::new(0.0, 0.0, content.size.width, content.size.height);
        let view = send!(send!(game_view_class(), "alloc"), "initWithFrame:", bounds => CGRect);
        let root = send!(class("CALayer"), "layer");
        send!(root, "setBackgroundColor:", send!(black, "CGColor") => Id; ());
        send!(view, "setLayer:", root => Id; ());
        send!(view, "setWantsLayer:", true => bool; ());
        send!(root, "addSublayer:", layer => Id; ());
        send!(window, "setContentView:", view => Id; ());
        send!(window, "makeFirstResponder:", view => Id; bool);
        send!(view, "release"; ());
        let mut state = state();
        let Some(record) = state.windows.get_mut(&hwnd) else {
            // Another thread destroyed the window while this made it. It
            // saw no NSWindow to close, so this closes it.
            drop(state);
            send!(window, "setDelegate:", ptr::null_mut::<c_void>() => Id; ());
            send!(window, "close"; ());
            send!(window, "release"; ());
            return ptr::null_mut();
        };
        record.ns_window = window as usize;
        state.by_ns_window.insert(window as usize, hwnd);
        window
    }
}

fn hwnd_for(ns_window: Id) -> usize {
    state()
        .by_ns_window
        .get(&(ns_window as usize))
        .copied()
        .unwrap_or(0)
}

/// Makes an Objective-C class once, with the given methods.
unsafe fn make_class(
    name: &std::ffi::CStr,
    parent: &str,
    methods: &[(&str, *const c_void, &std::ffi::CStr)],
) -> Id {
    use crate::objc::{
        class_addMethod, objc_allocateClassPair, objc_getClass, objc_registerClassPair,
    };
    unsafe {
        let existing = objc_getClass(name.as_ptr());
        if !existing.is_null() {
            return existing;
        }
        let made = objc_allocateClassPair(class(parent), name.as_ptr(), 0);
        for &(method, function, types) in methods {
            class_addMethod(made, selector(method), function, types.as_ptr());
        }
        objc_registerClassPair(made);
        made
    }
}

extern "C" fn yes(_: Id, _: Id) -> bool {
    true
}

extern "C" fn yes_with(_: Id, _: Id, _: Id) -> bool {
    true
}

extern "C" fn ignore_event(_: Id, _: Id, _: Id) {}

/// Leaves a window where the game put it. Windows lets a window reach past
/// the screen, and Just Cause 3 puts its title bar above the screen so its
/// client area fills it. AppKit would squeeze the window instead, and the
/// game's picture and clicks would no longer line up.
extern "C" fn keep_frame(_: Id, _: Id, frame: CGRect, _: Id) -> CGRect {
    frame
}

fn game_window_class() -> Id {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| unsafe {
        make_class(
            c"JustOnMacGameWindow",
            "NSWindow",
            &[
                ("canBecomeKeyWindow", yes as *const c_void, c"c@:"),
                ("canBecomeMainWindow", yes as *const c_void, c"c@:"),
                (
                    "constrainFrameRect:toScreen:",
                    keep_frame as *const c_void,
                    c"{CGRect={CGPoint=dd}{CGSize=dd}}@:{CGRect={CGPoint=dd}{CGSize=dd}}@",
                ),
            ],
        ) as usize
    }) as Id
}

fn game_view_class() -> Id {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| unsafe {
        make_class(
            c"JustOnMacGameView",
            "NSView",
            &[
                ("acceptsFirstResponder", yes as *const c_void, c"c@:"),
                ("acceptsFirstMouse:", yes_with as *const c_void, c"c@:@"),
                ("isOpaque", yes as *const c_void, c"c@:"),
                ("keyDown:", ignore_event as *const c_void, c"v@:@"),
                ("keyUp:", ignore_event as *const c_void, c"v@:@"),
                ("flagsChanged:", ignore_event as *const c_void, c"v@:@"),
            ],
        ) as usize
    }) as Id
}

/// The one delegate for every game window, which is also the Quit item's
/// target.
fn delegate() -> Id {
    static DELEGATE: OnceLock<usize> = OnceLock::new();
    *DELEGATE.get_or_init(|| unsafe {
        let made = make_class(
            c"JustOnMacGameDelegate",
            "NSObject",
            &[
                (
                    "windowShouldClose:",
                    window_should_close as *const c_void,
                    c"c@:@",
                ),
                ("windowDidResize:", window_moved as *const c_void, c"v@:@"),
                ("windowDidMove:", window_moved as *const c_void, c"v@:@"),
                (
                    "windowDidBecomeKey:",
                    window_became_key as *const c_void,
                    c"v@:@",
                ),
                (
                    "windowDidResignKey:",
                    window_resigned_key as *const c_void,
                    c"v@:@",
                ),
                (
                    "windowDidMiniaturize:",
                    window_miniaturized as *const c_void,
                    c"v@:@",
                ),
                (
                    "windowDidDeminiaturize:",
                    window_deminiaturized as *const c_void,
                    c"v@:@",
                ),
                (
                    "windowWillStartLiveResize:",
                    window_will_resize as *const c_void,
                    c"v@:@",
                ),
                (
                    "windowDidEndLiveResize:",
                    window_did_resize as *const c_void,
                    c"v@:@",
                ),
                (
                    "windowDidChangeBackingProperties:",
                    window_moved as *const c_void,
                    c"v@:@",
                ),
                ("quit:", quit as *const c_void, c"v@:@"),
            ],
        );
        send!(send!(made, "alloc"), "init") as usize
    }) as Id
}

unsafe fn notification_hwnd(notification: Id) -> usize {
    hwnd_for(unsafe { send!(notification, "object") })
}

extern "C" fn window_should_close(_: Id, _: Id, window: Id) -> bool {
    let hwnd = hwnd_for(window);
    if hwnd != 0 {
        notify(hwnd, WM_SYSCOMMAND, SC_CLOSE, 0);
    }
    false
}

extern "C" fn window_moved(_: Id, _: Id, notification: Id) {
    unsafe {
        let window = send!(notification, "object");
        let hwnd = hwnd_for(window);
        if hwnd == 0 {
            return;
        }
        let frame = send_rect(window, "frame");
        let content = send_rect_rect(window, "contentRectForFrameRect:", frame, 0);
        let layer = state().windows.get(&hwnd).map_or(0, |w| w.layer);
        if layer != 0 && !SYNCING.load(Ordering::Relaxed) {
            send!(class("CATransaction"), "begin"; ());
            send!(class("CATransaction"), "setDisableActions:", true => bool; ());
            let bounds = CGRect::new(0.0, 0.0, content.size.width, content.size.height);
            send!(layer as Id, "setFrame:", bounds => CGRect; ());
            send!(layer as Id, "setContentsScale:", send!(window, "backingScaleFactor"; f64) => f64; ());
            send!(class("CATransaction"), "commit"; ());
        }
        if SYNCING.load(Ordering::Relaxed) {
            return;
        }
        let client = mapping().appkit_to_pixels(content);
        let changed = {
            let mut state = state();
            let Some(record) = state.windows.get_mut(&hwnd) else {
                return;
            };
            if record.full_screen() {
                return;
            }
            let (left, top, right, bottom) = nonclient(record.style, record.ex_style);
            let rect = Rect {
                left: client.left - left,
                top: client.top - top,
                right: client.right + right,
                bottom: client.bottom + bottom,
            };
            mem::replace(&mut record.rect, rect) != rect
        };
        if changed {
            defer(move || send_size_and_move(hwnd));
        }
    }
}

extern "C" fn window_became_key(_: Id, _: Id, notification: Id) {
    let hwnd = unsafe { notification_hwnd(notification) };
    if hwnd != 0 {
        defer(move || set_active(hwnd, true));
    }
}

extern "C" fn window_resigned_key(_: Id, _: Id, notification: Id) {
    let hwnd = unsafe { notification_hwnd(notification) };
    defer(move || {
        if state().active == hwnd {
            release_all_keys();
            set_active(0, true);
        }
    });
}

extern "C" fn window_miniaturized(_: Id, _: Id, notification: Id) {
    let hwnd = unsafe { notification_hwnd(notification) };
    defer(move || {
        let changed = state().windows.get_mut(&hwnd).is_some_and(|window| {
            window.style |= WS_MINIMIZE;
            !mem::replace(&mut window.minimized, true)
        });
        if changed {
            send_size_and_move(hwnd);
        }
    });
}

extern "C" fn window_deminiaturized(_: Id, _: Id, notification: Id) {
    let hwnd = unsafe { notification_hwnd(notification) };
    defer(move || {
        let changed = state().windows.get_mut(&hwnd).is_some_and(|window| {
            window.style &= !WS_MINIMIZE;
            mem::replace(&mut window.minimized, false)
        });
        if changed {
            send_size_and_move(hwnd);
        }
    });
}

extern "C" fn window_will_resize(_: Id, _: Id, notification: Id) {
    let hwnd = unsafe { notification_hwnd(notification) };
    defer(move || {
        send(hwnd, WM_ENTERSIZEMOVE, 0, 0);
    });
}

extern "C" fn window_did_resize(_: Id, _: Id, notification: Id) {
    let hwnd = unsafe { notification_hwnd(notification) };
    defer(move || {
        send(hwnd, WM_EXITSIZEMOVE, 0, 0);
    });
}

/// ⌘Q: closes the game's window, as Alt-F4 does.
extern "C" fn quit(_: Id, _: Id, _: Id) {
    defer(|| {
        let target = {
            let state = state();
            if state.active != 0 {
                Some(state.active)
            } else {
                state.z.first().copied()
            }
        };
        match target {
            Some(hwnd) => {
                send(hwnd, WM_SYSCOMMAND, SC_CLOSE, 0);
            }
            None => std::process::exit(0),
        }
    });
}

// ---- The keyboard ----

/// A Mac key's Windows virtual key, scan code, and whether it's an extended
/// key (a second copy of a key, such as the right Control key).
pub fn windows_key(mac_key_code: u16) -> Option<(u8, u8, bool)> {
    Some(match mac_key_code {
        0x00 => (b'A', 0x1E, false),
        0x01 => (b'S', 0x1F, false),
        0x02 => (b'D', 0x20, false),
        0x03 => (b'F', 0x21, false),
        0x04 => (b'H', 0x23, false),
        0x05 => (b'G', 0x22, false),
        0x06 => (b'Z', 0x2C, false),
        0x07 => (b'X', 0x2D, false),
        0x08 => (b'C', 0x2E, false),
        0x09 => (b'V', 0x2F, false),
        0x0A => (0xE2, 0x56, false),
        0x0B => (b'B', 0x30, false),
        0x0C => (b'Q', 0x10, false),
        0x0D => (b'W', 0x11, false),
        0x0E => (b'E', 0x12, false),
        0x0F => (b'R', 0x13, false),
        0x10 => (b'Y', 0x15, false),
        0x11 => (b'T', 0x14, false),
        0x12 => (b'1', 0x02, false),
        0x13 => (b'2', 0x03, false),
        0x14 => (b'3', 0x04, false),
        0x15 => (b'4', 0x05, false),
        0x16 => (b'6', 0x07, false),
        0x17 => (b'5', 0x06, false),
        0x18 => (0xBB, 0x0D, false),
        0x19 => (b'9', 0x0A, false),
        0x1A => (b'7', 0x08, false),
        0x1B => (0xBD, 0x0C, false),
        0x1C => (b'8', 0x09, false),
        0x1D => (b'0', 0x0B, false),
        0x1E => (0xDD, 0x1B, false),
        0x1F => (b'O', 0x18, false),
        0x20 => (b'U', 0x16, false),
        0x21 => (0xDB, 0x1A, false),
        0x22 => (b'I', 0x17, false),
        0x23 => (b'P', 0x19, false),
        0x24 => (0x0D, 0x1C, false),
        0x25 => (b'L', 0x26, false),
        0x26 => (b'J', 0x24, false),
        0x27 => (0xDE, 0x28, false),
        0x28 => (b'K', 0x25, false),
        0x29 => (0xBA, 0x27, false),
        0x2A => (0xDC, 0x2B, false),
        0x2B => (0xBC, 0x33, false),
        0x2C => (0xBF, 0x35, false),
        0x2D => (b'N', 0x31, false),
        0x2E => (b'M', 0x32, false),
        0x2F => (0xBE, 0x34, false),
        0x30 => (0x09, 0x0F, false),
        0x31 => (0x20, 0x39, false),
        0x32 => (0xC0, 0x29, false),
        0x33 => (0x08, 0x0E, false),
        0x35 => (0x1B, 0x01, false),
        0x36 => (0x5C, 0x5C, true),
        0x37 => (0x5B, 0x5B, true),
        0x38 => (VK_SHIFT, 0x2A, false),
        0x39 => (VK_CAPITAL, 0x3A, false),
        0x3A => (VK_MENU, 0x38, false),
        0x3B => (VK_CONTROL, 0x1D, false),
        0x3C => (VK_SHIFT, 0x36, false),
        0x3D => (VK_MENU, 0x38, true),
        0x3E => (VK_CONTROL, 0x1D, true),
        0x40 => (0x80, 0x68, false),
        0x41 => (0x6E, 0x53, false),
        0x43 => (0x6A, 0x37, false),
        0x45 => (0x6B, 0x4E, false),
        0x47 => (0x90, 0x45, false),
        0x48 => (0xAF, 0x30, true),
        0x49 => (0xAE, 0x2E, true),
        0x4A => (0xAD, 0x20, true),
        0x4B => (0x6F, 0x35, true),
        0x4C => (0x0D, 0x1C, true),
        0x4E => (0x6D, 0x4A, false),
        0x4F => (0x81, 0x69, false),
        0x50 => (0x82, 0x6A, false),
        0x51 => (0x92, 0x59, false),
        0x52 => (0x60, 0x52, false),
        0x53 => (0x61, 0x4F, false),
        0x54 => (0x62, 0x50, false),
        0x55 => (0x63, 0x51, false),
        0x56 => (0x64, 0x4B, false),
        0x57 => (0x65, 0x4C, false),
        0x58 => (0x66, 0x4D, false),
        0x59 => (0x67, 0x47, false),
        0x5A => (0x83, 0x6B, false),
        0x5B => (0x68, 0x48, false),
        0x5C => (0x69, 0x49, false),
        0x5E => (0xC1, 0x73, false),
        0x5F => (0x6C, 0x7E, false),
        0x60 => (0x74, 0x3F, false),
        0x61 => (0x75, 0x40, false),
        0x62 => (0x76, 0x41, false),
        0x63 => (0x72, 0x3D, false),
        0x64 => (0x77, 0x42, false),
        0x65 => (0x78, 0x43, false),
        0x67 => (0x7A, 0x57, false),
        0x69 => (0x7C, 0x64, false),
        0x6A => (0x7F, 0x67, false),
        0x6B => (0x7D, 0x65, false),
        0x6D => (0x79, 0x44, false),
        0x6E => (0x5D, 0x5D, true),
        0x6F => (0x7B, 0x58, false),
        0x71 => (0x7E, 0x66, false),
        0x72 => (0x2D, 0x52, true),
        0x73 => (0x24, 0x47, true),
        0x74 => (0x21, 0x49, true),
        0x75 => (0x2E, 0x53, true),
        0x76 => (0x73, 0x3E, false),
        0x77 => (0x23, 0x4F, true),
        0x78 => (0x71, 0x3C, false),
        0x79 => (0x22, 0x51, true),
        0x7A => (0x70, 0x3B, false),
        0x7B => (0x25, 0x4B, true),
        0x7C => (0x27, 0x4D, true),
        0x7D => (0x28, 0x50, true),
        0x7E => (0x26, 0x48, true),
        _ => return None,
    })
}

/// DirectInput's key number (DIK_*) for a scan code.
pub fn dik(scan: u8, extended: bool) -> u8 {
    scan | if extended { 0x80 } else { 0 }
}

// AppKit's modifier flags.
const NS_SHIFT: u64 = 1 << 17;
const NS_CONTROL: u64 = 1 << 18;
const NS_OPTION: u64 = 1 << 19;
const NS_COMMAND: u64 = 1 << 20;
const NS_CAPS_LOCK: u64 = 1 << 16;

/// Whether a modifier key is down after a flagsChanged event. AppKit's
/// device-dependent bits tell the left and right keys apart.
fn modifier_down(key_code: u16, flags: u64) -> Option<bool> {
    let (device_bit, general) = match key_code {
        0x38 => (0x02, NS_SHIFT),
        0x3C => (0x04, NS_SHIFT),
        0x3B => (0x01, NS_CONTROL),
        0x3E => (0x2000, NS_CONTROL),
        0x3A => (0x20, NS_OPTION),
        0x3D => (0x40, NS_OPTION),
        0x37 => (0x08, NS_COMMAND),
        0x36 => (0x10, NS_COMMAND),
        _ => return None,
    };
    // Some keyboards don't set the device bits. 0x100, which AppKit sets on
    // every event, isn't one of them.
    const DEVICE_BITS: u64 = 0x01 | 0x02 | 0x04 | 0x08 | 0x10 | 0x20 | 0x40 | 0x2000;
    if flags & DEVICE_BITS == 0 {
        return Some(flags & general != 0);
    }
    Some(flags & device_bit != 0)
}

/// The VK_L*/VK_R* key for a modifier, which GetKeyState also knows.
fn sided_key(vk: u8, scan: u8, extended: bool) -> Option<u8> {
    match vk {
        VK_SHIFT => Some(if scan == 0x36 { VK_RSHIFT } else { VK_LSHIFT }),
        VK_CONTROL => Some(if extended { VK_RCONTROL } else { VK_LCONTROL }),
        VK_MENU => Some(if extended { VK_RMENU } else { VK_LMENU }),
        _ => None,
    }
}

/// The characters a key press types, as Windows would send them.
fn typed_text(text: &str) -> String {
    text.chars()
        .filter(|&c| !('\u{F700}'..='\u{F8FF}').contains(&c))
        .map(|c| match c {
            '\u{7F}' => '\u{8}',
            '\u{3}' => '\r',
            c => c,
        })
        .collect()
}

/// Handles a key going down or up.
fn key_event(key_code: u16, down: bool, repeat: bool, text: String) {
    let Some((vk, scan, extended)) = windows_key(key_code) else {
        return;
    };
    let (focus, alt) = {
        let mut state = state();
        if vk == VK_CAPITAL && down {
            state.keys[vk as usize] ^= 1;
        }

        let side = sided_key(vk, scan, extended);
        let set = |keys: &mut [u8; 256], key: u8, down: bool| {
            if down {
                keys[key as usize] |= 0x80;
            } else {
                keys[key as usize] &= !0x80;
            }
        };
        if let Some(side) = side {
            set(&mut state.keys, side, down);
            let (left, right) = match vk {
                VK_SHIFT => (VK_LSHIFT, VK_RSHIFT),
                VK_CONTROL => (VK_LCONTROL, VK_RCONTROL),
                _ => (VK_LMENU, VK_RMENU),
            };
            let either = (state.keys[left as usize] | state.keys[right as usize]) & 0x80 != 0;
            set(&mut state.keys, vk, either);
        } else {
            set(&mut state.keys, vk, down);
        }
        let alt =
            state.keys[VK_MENU as usize] & 0x80 != 0 && state.keys[VK_CONTROL as usize] & 0x80 == 0;
        (
            if state.focus != 0 {
                state.focus
            } else {
                state.active
            },
            alt,
        )
    };
    if !repeat {
        dinput_key(dik(scan, extended), down);
    }
    if focus == 0 {
        return;
    }
    let system = alt || vk == VK_MENU || vk == 0x79;
    let message = match (down, system) {
        (true, false) => WM_KEYDOWN,
        (true, true) => WM_SYSKEYDOWN,
        (false, false) => WM_KEYUP,
        (false, true) => WM_SYSKEYUP,
    };
    let mut lparam: u32 = 1 | (scan as u32) << 16;
    if extended {
        lparam |= 1 << 24;
    }
    if alt {
        lparam |= 1 << 29;
    }
    if repeat || !down {
        lparam |= 1 << 30;
    }
    if !down {
        lparam |= 1 << 31;
    }
    post(
        focus,
        message,
        vk as usize,
        lparam as i32 as isize,
        if down {
            typed_text(&text)
        } else {
            String::new()
        },
    );
}

/// Turns an AppKit event into Windows messages. Returns whether AppKit
/// should still handle it.
unsafe fn translate_event(event: Id) -> bool {
    unsafe {
        let kind = send!(event, "type"; u64);
        match kind {
            // Key down and key up.
            10 | 11 => {
                let flags = send!(event, "modifierFlags"; u64);
                if kind == 10 && flags & NS_COMMAND != 0 {
                    let menu = send!(app(), "mainMenu");
                    if !menu.is_null() && send!(menu, "performKeyEquivalent:", event => Id; bool) {
                        return false;
                    }
                }
                let key_code = send!(event, "keyCode"; u16);
                let repeat = kind == 10 && send!(event, "isARepeat"; bool);
                let characters = if flags & NS_OPTION != 0 {
                    send!(event, "charactersIgnoringModifiers")
                } else {
                    send!(event, "characters")
                };
                let text = to_string(characters).unwrap_or_default();
                key_event(key_code, kind == 10, repeat, text);
                false
            }
            // Modifier keys.
            12 => {
                let key_code = send!(event, "keyCode"; u16);
                let flags = send!(event, "modifierFlags"; u64);
                if key_code == 0x39 {
                    // Caps Lock: a press and a release each time it changes.
                    key_event(key_code, true, false, String::new());
                    key_event(key_code, false, false, String::new());
                    let on = flags & NS_CAPS_LOCK != 0;
                    let mut state = state();
                    let key = &mut state.keys[VK_CAPITAL as usize];
                    *key = (*key & !1) | on as u8;
                } else if let Some(down) = modifier_down(key_code, flags) {
                    key_event(key_code, down, false, String::new());
                }
                false
            }
            1..=7 | 22 | 25..=27 => {
                mouse_event(event, kind);
                true
            }
            _ => true,
        }
    }
}

// ---- The mouse and the cursor ----

struct Cursor {
    /// ShowCursor's count. The cursor shows while it's 0 or more.
    count: i32,
    /// SetCursor's cursor. 0 hides it.
    current: usize,
    /// ClipCursor's rectangle.
    clip: Option<Rect>,
    /// While the game hides the cursor and keeps it in place, AppKit's
    /// cursor stays still, and this is where the game's cursor is.
    locked: Option<(f64, f64)>,
    hidden: bool,
    /// The NSCursor shown now.
    shown: usize,
    /// The window that a button went down in, which gets the button's
    /// release and the moves in between.
    pressed_in: usize,
    buttons: u8,
    wheel: (f64, f64),
}

static CURSOR: Mutex<Cursor> = Mutex::new(Cursor {
    count: 0,
    current: ARROW_CURSOR,
    clip: None,
    locked: None,
    hidden: false,
    shown: 0,
    pressed_in: 0,
    buttons: 0,
    wheel: (0.0, 0.0),
});

fn cursor() -> MutexGuard<'static, Cursor> {
    CURSOR.lock().unwrap_or_else(PoisonError::into_inner)
}

const CURSORS: usize = 0x0003_0000;
const ARROW_CURSOR: usize = CURSORS + 32512;

/// The handle of one of Windows' own cursors, such as IDC_ARROW (32512).
fn system_cursor(id: usize) -> usize {
    CURSORS + id
}

/// Where AppKit's cursor is, in Windows pixels.
fn mac_cursor_position() -> (f64, f64) {
    unsafe {
        let event = CGEventCreate(ptr::null_mut());
        if event.is_null() {
            return (0.0, 0.0);
        }
        let point = CGEventGetLocation(event);
        CFRelease(event);
        mapping().to_pixels(point)
    }
}

/// Where the game's cursor is, in Windows pixels.
fn cursor_position() -> (i32, i32) {
    let locked = cursor().locked;
    let (x, y) = locked.unwrap_or_else(mac_cursor_position);
    (x.floor() as i32, y.floor() as i32)
}

/// Whether ClipCursor's rectangle holds AppKit's cursor: while one of the
/// game's windows is active, as it can't hold it outside the game.
fn confining() -> bool {
    let state = state();
    state.app_active && state.active != 0
}

/// Moves AppKit's cursor back inside `clip` if it left, and says where it
/// is now.
fn confine(clip: Rect, position: (f64, f64)) -> (f64, f64) {
    let inside = clamp_to_clip(Some(clip), position);
    if inside != position {
        unsafe {
            CGWarpMouseCursorPosition(mapping().to_points(inside.0, inside.1));
            // Without this, macOS ignores the mouse for a moment.
            CGAssociateMouseAndMouseCursorPosition(1);
        }
    }
    inside
}

fn clamp_to_clip(clip: Option<Rect>, (x, y): (f64, f64)) -> (f64, f64) {
    let area = clip.unwrap_or_else(desktop_rect);
    (
        x.clamp(area.left as f64, (area.right - 1).max(area.left) as f64),
        y.clamp(area.top as f64, (area.bottom - 1).max(area.top) as f64),
    )
}

fn key_flags() -> usize {
    let state = state();
    let down = |vk: u8| state.keys[vk as usize] & 0x80 != 0;
    let mut flags = 0;
    for (vk, flag) in [
        (VK_LBUTTON, MK_LBUTTON),
        (VK_RBUTTON, MK_RBUTTON),
        (VK_SHIFT, MK_SHIFT),
        (VK_CONTROL, MK_CONTROL),
        (VK_MBUTTON, MK_MBUTTON),
        (VK_XBUTTON1, MK_XBUTTON1),
        (VK_XBUTTON2, MK_XBUTTON2),
    ] {
        if down(vk) {
            flags |= flag;
        }
    }
    flags
}

unsafe fn mouse_event(event: Id, kind: u64) {
    let (dx, dy) = unsafe { (send!(event, "deltaX"; f64), send!(event, "deltaY"; f64)) };
    let scale = mapping().scale;
    let confining = confining();
    // Where the game's cursor is now.
    let position = {
        let mut cursor = cursor();
        let clip = cursor.clip;
        match &mut cursor.locked {
            Some(locked) => {
                *locked = clamp_to_clip(clip, (locked.0 + dx / scale, locked.1 + dy / scale));
                *locked
            }
            None => unsafe {
                let location = CGEventGetLocation(send!(event, "CGEvent"));
                let position = mapping().to_pixels(location);
                match clip {
                    Some(clip) if confining => confine(clip, position),
                    _ => position,
                }
            },
        }
    };
    let (x, y) = (position.0.floor() as i32, position.1.floor() as i32);
    // Which button changed, and how.
    let button = match kind {
        1 | 2 => Some(0),
        3 | 4 => Some(1),
        25 | 26 => Some(unsafe { send!(event, "buttonNumber"; isize) }.clamp(2, 4) as u8),
        _ => None,
    };
    let down = matches!(kind, 1 | 3 | 25);
    if kind == 22 {
        let (horizontal, vertical) = unsafe {
            (
                send!(event, "scrollingDeltaX"; f64),
                send!(event, "scrollingDeltaY"; f64),
            )
        };
        let precise = unsafe { send!(event, "hasPreciseScrollingDeltas"; bool) };
        // Trackpads count in points, and wheels in lines. Windows counts
        // 120 for each line.
        let per_line = if precise { 12.0 } else { 120.0 };
        mouse_wheel(vertical * per_line, -horizontal * per_line, (x, y));
        return;
    }
    if dx != 0.0 || dy != 0.0 {
        dinput_mouse_move(dx, dy);
    }
    if let Some(button) = button {
        let vk = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2][button as usize];
        {
            let mut state = state();
            if down {
                state.keys[vk as usize] |= 0x80;
            } else {
                state.keys[vk as usize] &= !0x80;
            }
        }
        dinput_mouse_button(button, down);
    }
    // Which window gets it.
    let (target, client_origin, double_clicks) = {
        let cursor = cursor();
        let state = state();
        let mut target = if state.capture != 0 {
            state.capture
        } else if cursor.pressed_in != 0 && (!down || button.is_none()) {
            cursor.pressed_in
        } else if cursor.locked.is_some() {
            state.active
        } else {
            state.window_at(x, y)
        };
        let origin = state.origin(target).map(|(_, client)| client);
        let inside = origin.is_some_and(|(cx, cy)| {
            let (width, height) = state
                .windows
                .get(&target)
                .map_or((0, 0), |w| (w.client().width(), w.client().height()));
            Rect {
                left: cx,
                top: cy,
                right: cx + width,
                bottom: cy + height,
            }
            .contains(x, y)
        });
        if !inside && state.capture == 0 && cursor.pressed_in == 0 && cursor.locked.is_none() {
            target = 0;
        }
        let double_clicks = state
            .windows
            .get(&target)
            .and_then(|window| state.class_index(ClassName::Atom(window.atom)))
            .is_some_and(|index| state.classes[index].style & CS_DBLCLKS != 0);
        (target, origin.unwrap_or_default(), double_clicks)
    };
    {
        let mut cursor = cursor();
        if let Some(button) = button {
            if down {
                cursor.buttons |= 1 << button;
                if target != 0 {
                    cursor.pressed_in = target;
                }
            } else {
                cursor.buttons &= !(1 << button);
                if cursor.buttons == 0 {
                    cursor.pressed_in = 0;
                }
            }
        }
    }
    if target == 0 {
        return;
    }
    let lparam = make_long(x - client_origin.0, y - client_origin.1);
    let message = match (button, down) {
        (None, _) => {
            notify(
                target,
                WM_SETCURSOR,
                target,
                make_long(HTCLIENT, WM_MOUSEMOVE as i32),
            );
            WM_MOUSEMOVE
        }
        (Some(button), true) => {
            let double = double_clicks && unsafe { send!(event, "clickCount"; isize) } == 2;
            match (button, double) {
                (0, false) => WM_LBUTTONDOWN,
                (0, true) => WM_LBUTTONDBLCLK,
                (1, false) => WM_RBUTTONDOWN,
                (1, true) => WM_RBUTTONDBLCLK,
                (2, false) => WM_MBUTTONDOWN,
                (2, true) => WM_MBUTTONDBLCLK,
                (_, false) => WM_XBUTTONDOWN,
                (_, true) => WM_XBUTTONDBLCLK,
            }
        }
        (Some(button), false) => [
            WM_LBUTTONUP,
            WM_RBUTTONUP,
            WM_MBUTTONUP,
            WM_XBUTTONUP,
            WM_XBUTTONUP,
        ][button as usize],
    };
    let mut wparam = key_flags();
    if let Some(button @ 3..) = button {
        wparam |= ((button as usize) - 2) << 16;
    }
    post(target, message, wparam, lparam, String::new());
}

fn mouse_wheel(vertical: f64, horizontal: f64, (x, y): (i32, i32)) {
    let (vertical, horizontal) = {
        let mut cursor = cursor();
        cursor.wheel.0 += vertical;
        cursor.wheel.1 += horizontal;
        let whole = (cursor.wheel.0.trunc(), cursor.wheel.1.trunc());
        cursor.wheel.0 -= whole.0;
        cursor.wheel.1 -= whole.1;
        (whole.0 as i32, whole.1 as i32)
    };
    if vertical != 0 {
        dinput_wheel(vertical);
    }
    let target = {
        let state = state();
        if state.focus != 0 {
            state.focus
        } else {
            state.active
        }
    };
    if target == 0 {
        return;
    }
    for (amount, message) in [(vertical, WM_MOUSEWHEEL), (horizontal, WM_MOUSEHWHEEL)] {
        if amount != 0 {
            let wparam = key_flags() | ((amount as i16 as u16 as usize) << 16);
            post(target, message, wparam, make_long(x, y), String::new());
        }
    }
}

/// Makes AppKit's cursor match what the game asked for.
fn update_cursor() {
    if !is_main_thread() {
        on_main(update_cursor);
        return;
    }
    let (active, full_screen) = {
        let state = state();
        let full_screen = state
            .windows
            .get(&state.active)
            .is_some_and(|w| w.full_screen());
        (state.app_active && state.active != 0, full_screen)
    };
    let mut cursor = cursor();
    let hide = active && (cursor.count < 0 || cursor.current == 0);
    let lock = hide && (cursor.clip.is_some() || full_screen);
    unsafe {
        match (lock, cursor.locked.is_some()) {
            (true, false) => {
                let clip = cursor.clip;
                cursor.locked = Some(clamp_to_clip(clip, mac_cursor_position()));
                CGAssociateMouseAndMouseCursorPosition(0);
            }
            (false, true) => {
                let (x, y) = cursor.locked.take().unwrap_or_default();
                CGWarpMouseCursorPosition(mapping().to_points(x, y));
                CGAssociateMouseAndMouseCursorPosition(1);
            }
            _ => {}
        }
        if hide != cursor.hidden {
            cursor.hidden = hide;
            send!(class("NSCursor"), if hide { "hide" } else { "unhide" }; ());
        }
        if !hide && cursor.shown != cursor.current {
            cursor.shown = cursor.current;
            let name = match cursor.current.wrapping_sub(CURSORS) {
                32513 => "IBeamCursor",
                32515 => "crosshairCursor",
                32642 | 32643 => "arrowCursor",
                32644 => "resizeLeftRightCursor",
                32645 => "resizeUpDownCursor",
                32648 => "operationNotAllowedCursor",
                32649 => "pointingHandCursor",
                _ => "arrowCursor",
            };
            send!(send!(class("NSCursor"), name), "set"; ());
        }
    }
}

unsafe extern "win64" fn ShowCursor(show: i32) -> i32 {
    let count = {
        let mut cursor = cursor();
        cursor.count += if show != 0 { 1 } else { -1 };
        cursor.count
    };
    update_cursor();
    count
}

unsafe extern "win64" fn SetCursor(new: usize) -> usize {
    let old = mem::replace(&mut cursor().current, new);
    if old != new {
        update_cursor();
    }
    old
}

unsafe extern "win64" fn GetCursor() -> usize {
    cursor().current
}

unsafe extern "win64" fn GetCursorPos(point: *mut [i32; 2]) -> i32 {
    let (x, y) = cursor_position();
    unsafe { put(point, [x, y]) };
    1
}

unsafe extern "win64" fn SetCursorPos(x: i32, y: i32) -> i32 {
    let mut cursor = cursor();
    let clip = cursor.clip;
    let (x, y) = clamp_to_clip(clip, (x as f64, y as f64));
    match &mut cursor.locked {
        Some(locked) => *locked = (x + 0.5, y + 0.5),
        None => unsafe {
            CGWarpMouseCursorPosition(mapping().to_points(x + 0.5, y + 0.5));
            // Without this, macOS ignores the mouse for a moment.
            CGAssociateMouseAndMouseCursorPosition(1);
        },
    }
    1
}

#[repr(C)]
struct CursorInfo {
    size: u32,
    flags: u32,
    cursor: usize,
    position: [i32; 2],
}

unsafe extern "win64" fn GetCursorInfo(info: *mut CursorInfo) -> i32 {
    let Some(info) = (unsafe { info.as_mut() }) else {
        return 0;
    };
    let (x, y) = cursor_position();
    let cursor = cursor();
    info.flags = (cursor.count >= 0 && cursor.current != 0) as u32;
    info.cursor = cursor.current;
    info.position = [x, y];
    1
}

unsafe extern "win64" fn ClipCursor(rect: *const Rect) -> i32 {
    let clip = unsafe { rect.as_ref() }.copied();
    let full = clip.is_some_and(|clip| {
        let desktop = desktop_rect();
        clip.left <= desktop.left
            && clip.top <= desktop.top
            && clip.right >= desktop.right
            && clip.bottom >= desktop.bottom
    });
    let clip = if full { None } else { clip };
    cursor().clip = clip;
    update_cursor();
    // A visible cursor outside the new rectangle moves into it, as on Windows.
    if let Some(clip) = clip
        && confining()
    {
        let unlocked = cursor().locked.is_none();
        if unlocked {
            confine(clip, mac_cursor_position());
        }
    }
    1
}

unsafe extern "win64" fn GetClipCursor(rect: *mut Rect) -> i32 {
    let clip = cursor().clip.unwrap_or_else(desktop_rect);
    unsafe { put(rect, clip) };
    1
}

unsafe extern "win64" fn SetCapture(hwnd: usize) -> usize {
    mem::replace(&mut state().capture, hwnd)
}

unsafe extern "win64" fn ReleaseCapture() -> i32 {
    state().capture = 0;
    1
}

unsafe extern "win64" fn GetCapture() -> usize {
    state().capture
}

unsafe extern "win64" fn LoadCursorA(instance: usize, name: *const u8) -> usize {
    load_cursor(instance, name as usize)
}

unsafe extern "win64" fn LoadCursorW(instance: usize, name: *const u16) -> usize {
    load_cursor(instance, name as usize)
}

/// Windows' own cursors are known. The game's own are shown as the arrow.
fn load_cursor(instance: usize, name: usize) -> usize {
    if instance == 0 && is_number(name) {
        system_cursor(name)
    } else {
        ARROW_CURSOR
    }
}

const ICONS: usize = 0x0005_0000;

unsafe extern "win64" fn LoadIconA(_instance: usize, name: *const u8) -> usize {
    ICONS
        + if is_number(name as usize) {
            name as usize
        } else {
            1
        }
}

unsafe extern "win64" fn LoadIconW(_instance: usize, name: *const u16) -> usize {
    ICONS
        + if is_number(name as usize) {
            name as usize
        } else {
            1
        }
}

unsafe extern "win64" fn DestroyIcon(_icon: usize) -> i32 {
    1
}

unsafe extern "win64" fn DestroyCursor(_cursor: usize) -> i32 {
    1
}

unsafe extern "win64" fn LoadImageA(
    instance: usize,
    name: *const u8,
    kind: u32,
    _cx: i32,
    _cy: i32,
    _flags: u32,
) -> usize {
    load_image(instance, name as usize, kind)
}

unsafe extern "win64" fn LoadImageW(
    instance: usize,
    name: *const u16,
    kind: u32,
    _cx: i32,
    _cy: i32,
    _flags: u32,
) -> usize {
    load_image(instance, name as usize, kind)
}

/// Icons and cursors only show in Windows' own window frames, so any will
/// do. Bitmaps aren't loaded.
fn load_image(instance: usize, name: usize, kind: u32) -> usize {
    match kind {
        1 => ICONS + if is_number(name) { name } else { 1 },
        2 => load_cursor(instance, name),
        _ => {
            log!("user32: LoadImage of a bitmap");
            set_last_error(ERROR_RESOURCE_TYPE_NOT_FOUND);
            0
        }
    }
}

unsafe extern "win64" fn GetKeyState(vk: i32) -> i16 {
    let key = state().keys[(vk & 0xFF) as usize];
    ((key as u16 & 0x80) << 8 | key as u16 & 1) as i16
}

unsafe extern "win64" fn GetAsyncKeyState(vk: i32) -> i16 {
    let key = state().keys[(vk & 0xFF) as usize];
    ((key as u16 & 0x80) << 8) as i16
}

unsafe extern "win64" fn GetKeyboardState(keys: *mut u8) -> i32 {
    if keys.is_null() {
        return 0;
    }
    let state = state();
    unsafe { ptr::copy_nonoverlapping(state.keys.as_ptr(), keys, 256) };
    1
}

/// MapVirtualKey: between virtual keys and scan codes.
fn map_virtual_key(code: u32, kind: u32) -> u32 {
    let all = (0..0x80_u16).filter_map(windows_key);
    let mut all = all.chain([
        (VK_LSHIFT, 0x2A, false),
        (VK_RSHIFT, 0x36, false),
        (VK_LCONTROL, 0x1D, false),
        (VK_LMENU, 0x38, false),
    ]);
    match kind {
        // MAPVK_VK_TO_VSC and MAPVK_VK_TO_VSC_EX.
        0 | 4 => all
            .find(|&(vk, _, _)| vk as u32 == code)
            .map_or(0, |(_, scan, extended)| {
                scan as u32 | if kind == 4 && extended { 0xE000 } else { 0 }
            }),
        // MAPVK_VSC_TO_VK and MAPVK_VSC_TO_VK_EX.
        1 | 3 => {
            let extended = code & 0xE000 != 0;
            let found = all.find(|&(_, scan, ext)| {
                scan as u32 == code & 0xFF && (kind == 1 || ext == extended)
            });
            found.map_or(0, |(vk, scan, extended)| match (kind, vk) {
                (3, _) => sided_key(vk, scan, extended).unwrap_or(vk) as u32,
                _ => vk as u32,
            })
        }
        // MAPVK_VK_TO_CHAR.
        2 => match code {
            0x30..=0x39 | 0x41..=0x5A => code,
            0x20 => 0x20,
            _ => 0,
        },
        _ => 0,
    }
}

unsafe extern "win64" fn MapVirtualKeyA(code: u32, kind: u32) -> u32 {
    map_virtual_key(code, kind)
}

unsafe extern "win64" fn MapVirtualKeyW(code: u32, kind: u32) -> u32 {
    map_virtual_key(code, kind)
}

// ---- The screen and settings ----

unsafe extern "win64" fn GetSystemMetrics(index: i32) -> i32 {
    system_metric(index)
}

fn system_metric(index: i32) -> i32 {
    let mode = current_mode();
    let (width, height) = (mode.width as i32, mode.height as i32);
    match index {
        // SM_CXSCREEN, SM_CYSCREEN, the full-screen client area, the
        // maximized size, and the virtual screen.
        0 | 16 | 61 | 78 => width,
        1 | 62 | 79 => height,
        17 => height - title_bar(),
        // SM_CXVSCROLL, SM_CYHSCROLL, SM_CYVTHUMB, SM_CXHTHUMB.
        2 | 3 | 9 | 10 => 15,
        // SM_CYCAPTION.
        4 => title_bar(),
        // Borders and frames: Mac windows have none.
        5 | 6 | 7 | 8 | 32 | 33 | 45 | 46 => 0,
        // SM_CXICON, SM_CYICON, SM_CXCURSOR, SM_CYCURSOR.
        11..=14 => 32,
        // SM_CYMENU.
        15 => 24,
        // SM_MOUSEPRESENT, SM_MOUSEWHEELPRESENT, SM_CMONITORS,
        // SM_SAMEDISPLAYFORMAT.
        19 | 75 | 80 | 81 => 1,
        // SM_CXMIN, SM_CYMIN.
        28 => 100,
        29 => title_bar(),
        // SM_CXMINTRACK, SM_CYMINTRACK.
        34 | 35 => 100,
        // SM_CXDOUBLECLK, SM_CYDOUBLECLK, SM_CXDRAG, SM_CYDRAG.
        36 | 37 | 68 | 69 => 4,
        // SM_CMOUSEBUTTONS.
        43 => 5,
        // SM_CXSMICON, SM_CYSMICON.
        49 | 50 => 16,
        // SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SM_REMOTESESSION, and the
        // rest.
        _ => 0,
    }
}

unsafe extern "win64" fn GetDoubleClickTime() -> u32 {
    500
}

unsafe extern "win64" fn GetSysColor(_index: i32) -> u32 {
    0x00F0_F0F0
}

unsafe extern "win64" fn SetProcessDPIAware() -> i32 {
    1
}

unsafe extern "win64" fn IsProcessDPIAware() -> i32 {
    1
}

unsafe extern "win64" fn SystemParametersInfoA(
    action: u32,
    parameter: u32,
    data: *mut c_void,
    _ini: u32,
) -> i32 {
    unsafe { system_parameters(action, parameter, data) }
}

unsafe extern "win64" fn SystemParametersInfoW(
    action: u32,
    parameter: u32,
    data: *mut c_void,
    _ini: u32,
) -> i32 {
    unsafe { system_parameters(action, parameter, data) }
}

/// The accessibility settings that games turn off while they run, such as
/// sticky keys. They don't exist on a Mac, so they're only remembered.
static ACCESSIBILITY: Mutex<[[u32; 2]; 3]> = Mutex::new([[0; 2]; 3]);

unsafe fn system_parameters(action: u32, _parameter: u32, data: *mut c_void) -> i32 {
    unsafe {
        match action {
            // SPI_GETWORKAREA.
            0x30 => put(data.cast::<Rect>(), work_area()),
            // SPI_GETSCREENSAVEACTIVE, SPI_GETSCREENSAVERRUNNING.
            0x10 | 0x72 => put(data.cast::<i32>(), 0),
            // SPI_GETMOUSE: the thresholds and the acceleration.
            0x03 => put(data.cast::<[i32; 3]>(), [6, 10, 1]),
            // SPI_GETKEYBOARDSPEED, SPI_GETKEYBOARDDELAY.
            0x0A => put(data.cast::<u32>(), 31),
            0x16 => put(data.cast::<u32>(), 1),
            // SPI_GETMOUSESPEED, SPI_GETWHEELSCROLLLINES, SPI_GETWHEELSCROLLCHARS.
            0x70 => put(data.cast::<u32>(), 10),
            0x68 | 0x6C => put(data.cast::<u32>(), 3),
            // SPI_GETFILTERKEYS, SPI_GETTOGGLEKEYS, SPI_GETSTICKYKEYS and
            // their SET versions: the size, then the flags.
            0x32..=0x35 | 0x3A | 0x3B => {
                let index = match action {
                    0x32 | 0x33 => 0,
                    0x34 | 0x35 => 1,
                    _ => 2,
                };
                if data.is_null() {
                    return 0;
                }
                let mut settings = ACCESSIBILITY.lock().unwrap_or_else(PoisonError::into_inner);
                let flags = data.cast::<u32>().add(1);
                // The GET actions are the even ones.
                if action.is_multiple_of(2) {
                    *flags = settings[index][1];
                } else {
                    settings[index][1] = *flags;
                }
            }
            // SPI_SETSCREENSAVEACTIVE and other settings the game changes.
            0x11 | 0x0B | 0x17 | 0x71 | 0x69 | 0x6D | 0x04 => {}
            _ => {
                log!("user32: SystemParametersInfo({action:#x}) isn't known");
                return 0;
            }
        }
        1
    }
}

// DEVMODE's fields: DEVMODEW's names are twice as long, so its fields
// come later.
const DM_POSITION: u32 = 0x20;
const DM_DISPLAYORIENTATION: u32 = 0x80;
const DM_BITSPERPEL: u32 = 0x40000;
const DM_PELSWIDTH: u32 = 0x80000;
const DM_PELSHEIGHT: u32 = 0x100000;
const DM_DISPLAYFLAGS: u32 = 0x200000;
const DM_DISPLAYFREQUENCY: u32 = 0x400000;

/// Fills a DEVMODEA or DEVMODEW with a mode. Their display fields are the
/// same, after the wide version's longer names.
unsafe fn fill_devmode(devmode: *mut u8, mode: Mode, wide: bool) {
    let shift = if wide { 32 } else { 0 };
    unsafe {
        let size = ptr::read_unaligned(devmode.add(36 + shift).cast::<u16>()) as usize;
        if size < 124 + 2 * shift {
            return;
        }
        let name = b"\\\\.\\DISPLAY1";
        for (index, &byte) in name.iter().enumerate() {
            if wide {
                ptr::write_unaligned(devmode.cast::<u16>().add(index), byte as u16);
            } else {
                *devmode.add(index) = byte;
            }
        }
        let fields = devmode.add(shift);
        let write = |offset: usize, value: u32| {
            ptr::write_unaligned(fields.add(offset).cast::<u32>(), value)
        };
        write(
            40,
            DM_POSITION
                | DM_DISPLAYORIENTATION
                | DM_BITSPERPEL
                | DM_PELSWIDTH
                | DM_PELSHEIGHT
                | DM_DISPLAYFLAGS
                | DM_DISPLAYFREQUENCY,
        );
        write(44, 0);
        write(48, 0);
        write(52, 0);
        let fields = fields.add(if wide { 32 } else { 0 });
        let write = |offset: usize, value: u32| {
            ptr::write_unaligned(fields.add(offset).cast::<u32>(), value)
        };
        write(104, 32);
        write(108, mode.width);
        write(112, mode.height);
        write(116, 0);
        write(120, mode.refresh);
    }
}

unsafe extern "win64" fn EnumDisplaySettingsA(
    device: *const u8,
    number: u32,
    devmode: *mut u8,
) -> i32 {
    unsafe { EnumDisplaySettingsExA(device, number, devmode, 0) }
}

unsafe extern "win64" fn EnumDisplaySettingsW(
    device: *const u16,
    number: u32,
    devmode: *mut u8,
) -> i32 {
    unsafe { EnumDisplaySettingsExW(device, number, devmode, 0) }
}

unsafe extern "win64" fn EnumDisplaySettingsExA(
    _device: *const u8,
    number: u32,
    devmode: *mut u8,
    _flags: u32,
) -> i32 {
    unsafe { enum_display_settings(number, devmode, false) }
}

unsafe extern "win64" fn EnumDisplaySettingsExW(
    _device: *const u16,
    number: u32,
    devmode: *mut u8,
    _flags: u32,
) -> i32 {
    unsafe { enum_display_settings(number, devmode, true) }
}

unsafe fn enum_display_settings(number: u32, devmode: *mut u8, wide: bool) -> i32 {
    let mode = match number {
        // ENUM_CURRENT_SETTINGS and ENUM_REGISTRY_SETTINGS.
        0xFFFF_FFFF => Some(current_mode()),
        0xFFFF_FFFE => Some(desktop_mode()),
        number => display_modes().get(number as usize).copied(),
    };
    match mode {
        Some(mode) if !devmode.is_null() => {
            unsafe { fill_devmode(devmode, mode, wide) };
            1
        }
        _ => 0,
    }
}

unsafe extern "win64" fn ChangeDisplaySettingsA(devmode: *const u8, flags: u32) -> i32 {
    unsafe { change_display_settings(devmode, flags, false) }
}

unsafe extern "win64" fn ChangeDisplaySettingsW(devmode: *const u8, flags: u32) -> i32 {
    unsafe { change_display_settings(devmode, flags, true) }
}

unsafe extern "win64" fn ChangeDisplaySettingsExA(
    _device: *const u8,
    devmode: *const u8,
    _hwnd: usize,
    flags: u32,
    _param: usize,
) -> i32 {
    unsafe { change_display_settings(devmode, flags, false) }
}

unsafe extern "win64" fn ChangeDisplaySettingsExW(
    _device: *const u16,
    devmode: *const u8,
    _hwnd: usize,
    flags: u32,
    _param: usize,
) -> i32 {
    unsafe { change_display_settings(devmode, flags, true) }
}

const DISP_CHANGE_SUCCESSFUL: i32 = 0;
const DISP_CHANGE_BADMODE: i32 = -2;

unsafe fn change_display_settings(devmode: *const u8, flags: u32, wide: bool) -> i32 {
    let (width, height) = if devmode.is_null() {
        (0, 0)
    } else {
        unsafe {
            let fields = devmode.add(if wide { 64 } else { 0 });
            let field = |offset: usize| ptr::read_unaligned(fields.add(offset).cast::<u32>());
            let set =
                ptr::read_unaligned(devmode.add(40 + if wide { 32 } else { 0 }).cast::<u32>());
            let current = current_mode();
            (
                if set & DM_PELSWIDTH != 0 {
                    field(108)
                } else {
                    current.width
                },
                if set & DM_PELSHEIGHT != 0 {
                    field(112)
                } else {
                    current.height
                },
            )
        }
    };
    let known = (width == 0 && height == 0)
        || (width, height) == (desktop_mode().width, desktop_mode().height)
        || display_modes()
            .iter()
            .any(|mode| (mode.width, mode.height) == (width, height));
    if !known {
        return DISP_CHANGE_BADMODE;
    }
    // CDS_TEST only asks.
    if flags & 2 == 0 {
        set_display_mode(width, height);
    }
    DISP_CHANGE_SUCCESSFUL
}

/// The graphics card's name, such as "Apple M2".
fn gpu_name() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        autoreleasepool(|| unsafe {
            let device = MTLCreateSystemDefaultDevice();
            if device.is_null() {
                return "Apple GPU".into();
            }
            let name = to_string(send!(device, "name")).unwrap_or_else(|| "Apple GPU".into());
            send!(device, "release"; ());
            name
        })
    })
    .clone()
}

unsafe extern "win64" fn EnumDisplayDevicesA(
    device: *const u8,
    number: u32,
    info: *mut u8,
    _flags: u32,
) -> i32 {
    unsafe { enum_display_devices(read_a(device), number, info, false) }
}

unsafe extern "win64" fn EnumDisplayDevicesW(
    device: *const u16,
    number: u32,
    info: *mut u8,
    _flags: u32,
) -> i32 {
    unsafe { enum_display_devices(read_w(device), number, info, true) }
}

/// Fills a DISPLAY_DEVICE. One graphics card has one display.
unsafe fn enum_display_devices(
    device: Option<String>,
    number: u32,
    info: *mut u8,
    wide: bool,
) -> i32 {
    if number != 0 || info.is_null() {
        return 0;
    }
    let (name, text, flags, id) = match device {
        None => (
            r"\\.\DISPLAY1".to_owned(),
            gpu_name(),
            // DISPLAY_DEVICE_ATTACHED_TO_DESKTOP | DISPLAY_DEVICE_PRIMARY_DEVICE.
            1 | 4,
            GPU_HARDWARE_ID.to_owned(),
        ),
        Some(device) if device.eq_ignore_ascii_case(r"\\.\DISPLAY1") => (
            r"\\.\DISPLAY1\Monitor0".to_owned(),
            "Generic PnP Monitor".to_owned(),
            // DISPLAY_DEVICE_ACTIVE | DISPLAY_DEVICE_ATTACHED.
            1 | 2,
            r"MONITOR\APP0000".to_owned(),
        ),
        Some(_) => return 0,
    };
    let unit = if wide { 2 } else { 1 };
    unsafe {
        // cb, then DeviceName[32], DeviceString[128], StateFlags,
        // DeviceID[128] and DeviceKey[128].
        write_text(&name, info.add(4).cast(), 32, wide);
        write_text(&text, info.add(4 + 32 * unit).cast(), 128, wide);
        let flags_at = 4 + (32 + 128) * unit;
        ptr::write_unaligned(info.add(flags_at).cast::<u32>(), flags);
        write_text(&id, info.add(flags_at + 4).cast(), 128, wide);
        write_text("", info.add(flags_at + 4 + 128 * unit).cast(), 128, wide);
    }
    1
}

const GPU_HARDWARE_ID: &str = r"PCI\VEN_106B&DEV_0001&SUBSYS_00000000&REV_00";

unsafe extern "win64" fn MonitorFromWindow(_hwnd: usize, _flags: u32) -> usize {
    MONITOR
}

unsafe extern "win64" fn MonitorFromPoint(_point: u64, _flags: u32) -> usize {
    MONITOR
}

unsafe extern "win64" fn MonitorFromRect(_rect: *const Rect, _flags: u32) -> usize {
    MONITOR
}

unsafe extern "win64" fn GetMonitorInfoA(monitor: usize, info: *mut u8) -> i32 {
    unsafe { monitor_info(monitor, info, false) }
}

unsafe extern "win64" fn GetMonitorInfoW(monitor: usize, info: *mut u8) -> i32 {
    unsafe { monitor_info(monitor, info, true) }
}

/// Fills a MONITORINFO, or a MONITORINFOEX if it's big enough.
unsafe fn monitor_info(monitor: usize, info: *mut u8, wide: bool) -> i32 {
    if monitor != MONITOR || info.is_null() {
        return 0;
    }
    unsafe {
        let size = ptr::read_unaligned(info.cast::<u32>());
        let mut work = desktop_rect();
        system_parameters(0x30, 0, (&raw mut work).cast());
        ptr::write_unaligned(info.add(4).cast::<Rect>(), desktop_rect());
        ptr::write_unaligned(info.add(20).cast::<Rect>(), work);
        // MONITORINFOF_PRIMARY.
        ptr::write_unaligned(info.add(36).cast::<u32>(), 1);
        if size >= 40 + 32 {
            write_text(r"\\.\DISPLAY1", info.add(40).cast(), 32, wide);
        }
    }
    1
}

type MonitorEnumProc = unsafe extern "win64" fn(usize, usize, *const Rect, isize) -> i32;

unsafe extern "win64" fn EnumDisplayMonitors(
    _hdc: usize,
    _clip: *const Rect,
    callback: MonitorEnumProc,
    parameter: isize,
) -> i32 {
    let rect = desktop_rect();
    unsafe { callback(MONITOR, 0, &rect, parameter) };
    1
}

// ---- Message boxes and dialogs ----

pub const IDOK: i32 = 1;
pub const IDCANCEL: i32 = 2;
pub const IDABORT: i32 = 3;
pub const IDRETRY: i32 = 4;
pub const IDIGNORE: i32 = 5;
pub const IDYES: i32 = 6;
pub const IDNO: i32 = 7;
pub const IDTRYAGAIN: i32 = 10;
pub const IDCONTINUE: i32 = 11;

/// The buttons of a message box of this type, by name and by what
/// MessageBox returns for them. The first is the default unless the type
/// says otherwise, and the last answers Escape.
pub fn message_box_buttons(kind: u32) -> Vec<(&'static str, i32)> {
    let mut buttons = match kind & 0xF {
        1 => vec![("OK", IDOK), ("Cancel", IDCANCEL)],
        2 => vec![("Abort", IDABORT), ("Retry", IDRETRY), ("Ignore", IDIGNORE)],
        3 => vec![("Yes", IDYES), ("No", IDNO), ("Cancel", IDCANCEL)],
        4 => vec![("Yes", IDYES), ("No", IDNO)],
        5 => vec![("Retry", IDRETRY), ("Cancel", IDCANCEL)],
        6 => vec![
            ("Cancel", IDCANCEL),
            ("Try Again", IDTRYAGAIN),
            ("Continue", IDCONTINUE),
        ],
        _ => vec![("OK", IDOK)],
    };
    // MB_DEFBUTTON2 and MB_DEFBUTTON3.
    let default = ((kind >> 8) & 0xF) as usize;
    if default > 0 && default < buttons.len() {
        let chosen = buttons.remove(default);
        buttons.insert(0, chosen);
    }
    buttons
}

/// Shows an alert with up to three buttons, and returns which was clicked.
/// It works on any thread, because macOS shows it for us.
fn alert(title: &str, text: &str, buttons: &[&str], level: usize) -> usize {
    log!("user32: alert {title:?}: {text:?}");
    // Show the cursor while the alert is up.
    let hidden = {
        let mut cursor = cursor();
        let shown = cursor.count.max(0);
        mem::replace(&mut cursor.count, shown)
    };
    update_cursor();
    let response = autoreleasepool(|| unsafe {
        let button = |index: usize| {
            buttons
                .get(index)
                .map_or(ptr::null_mut(), |name| string(name))
        };
        let mut response = 0;
        CFUserNotificationDisplayAlert(
            0.0,
            level,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            string(title),
            string(text),
            button(0),
            button(1),
            button(2),
            &mut response,
        );
        response & 3
    });
    cursor().count = hidden;
    update_cursor();
    response.min(buttons.len().saturating_sub(1))
}

fn message_box(text: &str, title: &str, kind: u32) -> i32 {
    let buttons = message_box_buttons(kind);
    let names: Vec<&str> = buttons.iter().map(|&(name, _)| name).collect();
    // Stop, note or caution, by MB_ICONERROR, MB_ICONINFORMATION or
    // MB_ICONWARNING.
    let level = match kind & 0xF0 {
        0x10 => 0,
        0x30 => 2,
        _ => 1,
    };
    let title = if title.is_empty() { "Error" } else { title };
    buttons[alert(title, text, &names, level)].1
}

unsafe extern "win64" fn MessageBoxA(
    _hwnd: usize,
    text: *const u8,
    title: *const u8,
    kind: u32,
) -> i32 {
    unsafe {
        message_box(
            &read_a(text).unwrap_or_default(),
            &read_a(title).unwrap_or_default(),
            kind,
        )
    }
}

unsafe extern "win64" fn MessageBoxW(
    _hwnd: usize,
    text: *const u16,
    title: *const u16,
    kind: u32,
) -> i32 {
    unsafe {
        message_box(
            &read_w(text).unwrap_or_default(),
            &read_w(title).unwrap_or_default(),
            kind,
        )
    }
}

unsafe extern "win64" fn MessageBoxExA(
    hwnd: usize,
    text: *const u8,
    title: *const u8,
    kind: u32,
    _language: u16,
) -> i32 {
    unsafe { MessageBoxA(hwnd, text, title, kind) }
}

unsafe extern "win64" fn MessageBoxExW(
    hwnd: usize,
    text: *const u16,
    title: *const u16,
    kind: u32,
    _language: u16,
) -> i32 {
    unsafe { MessageBoxW(hwnd, text, title, kind) }
}

unsafe extern "win64" fn MessageBoxIndirectA(params: *const u8) -> i32 {
    unsafe { message_box_indirect(params, false) }
}

unsafe extern "win64" fn MessageBoxIndirectW(params: *const u8) -> i32 {
    unsafe { message_box_indirect(params, true) }
}

/// Reads a MSGBOXPARAMS. Its text and title can be string resources.
unsafe fn message_box_indirect(params: *const u8, wide: bool) -> i32 {
    if params.is_null() {
        return 0;
    }
    unsafe {
        let word = |offset: usize| ptr::read_unaligned(params.add(offset).cast::<usize>());
        let instance = word(16);
        let text = |pointer: usize| {
            if is_number(pointer) {
                load_string(instance, pointer as u32).unwrap_or_default()
            } else {
                read_text(pointer as *const c_void, wide).unwrap_or_default()
            }
        };
        let kind = ptr::read_unaligned(params.add(40).cast::<u32>());
        message_box(&text(word(24)), &text(word(32)), kind)
    }
}

/// A dialog's template, from `DialogBoxIndirectParam`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DialogTemplate {
    pub style: u32,
    pub title: String,
    pub items: Vec<DialogItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogItem {
    pub style: u32,
    pub id: u32,
    /// Windows' own control classes are numbers: 0x80 is a button, and
    /// 0x82 is text.
    pub class: Result<u16, String>,
    pub text: String,
}

/// Reads a DLGTEMPLATE or a DLGTEMPLATEEX.
pub unsafe fn parse_dialog(template: *const u8) -> DialogTemplate {
    struct Reader(*const u8);
    impl Reader {
        unsafe fn u16(&mut self) -> u16 {
            let value = unsafe { ptr::read_unaligned(self.0.cast::<u16>()) };
            self.0 = unsafe { self.0.add(2) };
            value
        }
        unsafe fn u32(&mut self) -> u32 {
            let value = unsafe { ptr::read_unaligned(self.0.cast::<u32>()) };
            self.0 = unsafe { self.0.add(4) };
            value
        }
        unsafe fn skip(&mut self, bytes: usize) {
            self.0 = unsafe { self.0.add(bytes) };
        }
        fn align(&mut self) {
            self.0 = ((self.0 as usize + 3) & !3) as *const u8;
        }
        unsafe fn text(&mut self) -> String {
            let mut units = Vec::new();
            loop {
                match unsafe { self.u16() } {
                    0 => return String::from_utf16_lossy(&units),
                    unit => units.push(unit),
                }
            }
        }
        /// A name or a number.
        unsafe fn name(&mut self) -> Result<u16, String> {
            unsafe {
                match ptr::read_unaligned(self.0.cast::<u16>()) {
                    0 => {
                        self.skip(2);
                        Err(String::new())
                    }
                    0xFFFF => {
                        self.skip(2);
                        Ok(self.u16())
                    }
                    _ => Err(self.text()),
                }
            }
        }
    }
    let mut reader = Reader(template);
    unsafe {
        let extended = ptr::read_unaligned(template.add(2).cast::<u16>()) == 0xFFFF;
        let (style, count) = if extended {
            reader.skip(8);
            let _ex_style = reader.u32();
            let style = reader.u32();
            (style, reader.u16())
        } else {
            let style = reader.u32();
            let _ex_style = reader.u32();
            (style, reader.u16())
        };
        reader.skip(8);
        let _menu = reader.name();
        let _class = reader.name();
        let title = reader.text();
        // DS_SETFONT, or DS_SHELLFONT too.
        if style & 0x40 != 0 {
            reader.skip(if extended { 6 } else { 2 });
            reader.text();
        }
        let mut items = Vec::new();
        for _ in 0..count {
            reader.align();
            let (style, id) = if extended {
                reader.skip(8);
                let style = reader.u32();
                reader.skip(8);
                (style, reader.u32())
            } else {
                let style = reader.u32();
                reader.skip(12);
                (style, reader.u16() as u32)
            };
            let class = reader.name();
            let text = match reader.name() {
                Ok(_) => String::new(),
                Err(text) => text,
            };
            let extra = reader.u16() as usize;
            reader.skip(extra);
            items.push(DialogItem {
                style,
                id,
                class,
                text,
            });
        }
        DialogTemplate {
            style,
            title,
            items,
        }
    }
}

struct Dialog {
    procedure: usize,
    result: Option<isize>,
}

unsafe extern "win64" fn dialog_wndproc(
    hwnd: usize,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    let procedure = state()
        .windows
        .get(&hwnd)
        .and_then(|w| w.dialog.as_ref())
        .map_or(0, |d| d.procedure);
    if procedure != 0 && call_wndproc(procedure, hwnd, message, wparam, lparam) != 0 {
        return 1;
    }
    match message {
        WM_CLOSE => {
            send(hwnd, WM_COMMAND, IDCANCEL as usize, 0);
            0
        }
        WM_INITDIALOG => 1,
        _ => def_window_proc(hwnd, message, wparam, lparam, false),
    }
}

fn dialog_result(hwnd: usize) -> Option<isize> {
    state()
        .windows
        .get(&hwnd)
        .and_then(|w| w.dialog.as_ref())
        .and_then(|d| d.result)
}

unsafe extern "win64" fn DialogBoxIndirectParamA(
    instance: usize,
    template: *const u8,
    parent: usize,
    procedure: usize,
    parameter: isize,
) -> isize {
    unsafe { dialog_box(instance, template, parent, procedure, parameter) }
}

unsafe extern "win64" fn DialogBoxIndirectParamW(
    instance: usize,
    template: *const u8,
    parent: usize,
    procedure: usize,
    parameter: isize,
) -> isize {
    unsafe { dialog_box(instance, template, parent, procedure, parameter) }
}

/// Runs a dialog as an alert: its text, and its push buttons.
unsafe fn dialog_box(
    instance: usize,
    template: *const u8,
    parent: usize,
    procedure: usize,
    parameter: isize,
) -> isize {
    if template.is_null() {
        return -1;
    }
    let template = unsafe { parse_dialog(template) };
    let hwnd = {
        let mut state = state();
        let hwnd = state.next_window;
        state.next_window += 4;
        let mode = current_mode();
        let window = Window {
            atom: 0x8002,
            wndproc: dialog_wndproc as *const () as usize,
            style: template.style & !WS_VISIBLE,
            ex_style: 0,
            rect: Rect {
                left: 0,
                top: 0,
                right: mode.width as i32 / 3,
                bottom: mode.height as i32 / 3,
            },
            parent: 0,
            owner: parent,
            id: 0,
            instance,
            user_data: 0,
            extra: vec![0; 30],
            text: template.title.clone(),
            thread: thread_id(),
            needs_paint: false,
            minimized: false,
            layer: 0,
            ns_window: 0,
            dialog: Some(Dialog {
                procedure,
                result: None,
            }),
            icons: [0; 2],
            message_only: false,
            client_size: None,
            client_origin: None,
        };
        state.windows.insert(hwnd, window);
        state.z.push(hwnd);
        for item in &template.items {
            let child = state.next_window;
            state.next_window += 4;
            let atom = match &item.class {
                Ok(atom) => *atom,
                Err(name) => {
                    let name = name.to_lowercase();
                    state
                        .class_index(ClassName::Name(name))
                        .map_or(0x0082, |index| state.classes[index].atom)
                }
            };
            state.windows.insert(
                child,
                Window {
                    atom,
                    wndproc: DefWindowProcA as *const () as usize,
                    style: item.style | WS_CHILD,
                    ex_style: 0,
                    rect: Rect::default(),
                    parent: hwnd,
                    owner: 0,
                    id: item.id as usize,
                    instance,
                    user_data: 0,
                    extra: Vec::new(),
                    text: item.text.clone(),
                    thread: thread_id(),
                    needs_paint: false,
                    minimized: false,
                    layer: 0,
                    ns_window: 0,
                    dialog: None,
                    icons: [0; 2],
                    message_only: false,
                    client_size: None,
                    client_origin: None,
                },
            );
        }
        hwnd
    };
    let first = state().children(hwnd).first().copied().unwrap_or(0);
    unsafe { dialog_wndproc(hwnd, WM_INITDIALOG, first, parameter) };
    for _ in 0..5 {
        if dialog_result(hwnd).is_some() || !is_window(hwnd) {
            break;
        }
        let (title, text, buttons) = {
            let state = state();
            let window = &state.windows[&hwnd];
            let mut text = Vec::new();
            let mut buttons = Vec::new();
            for child in state.children(hwnd) {
                let control = &state.windows[&child];
                if control.style & WS_VISIBLE == 0
                    && !template.items.is_empty()
                    && control.text.is_empty()
                {
                    continue;
                }
                match control.atom {
                    // Push buttons, with BS_DEFPUSHBUTTON first.
                    0x0080 if control.style & 0xF <= 1 => {
                        let name = control.text.replace('&', "");
                        if control.style & 0xF == 1 || control.id == IDOK as usize {
                            buttons.insert(0, (name, control.id, child));
                        } else {
                            buttons.push((name, control.id, child));
                        }
                    }
                    0x0082 | 0x0081 if !control.text.is_empty() => text.push(control.text.clone()),
                    _ => {}
                }
            }
            buttons.truncate(3);
            if buttons.is_empty() {
                buttons.push(("OK".into(), IDOK as usize, 0));
            }
            (window.text.clone(), text.join("\n\n"), buttons)
        };
        let names: Vec<&str> = buttons.iter().map(|(name, _, _)| name.as_str()).collect();
        let (_, id, control) = buttons[alert(&title, &text, &names, 1)];
        unsafe { dialog_wndproc(hwnd, WM_COMMAND, id, control as isize) };
        if dialog_result(hwnd).is_none() && (id == IDOK as usize || id == IDCANCEL as usize) {
            unsafe { EndDialog(hwnd, id as isize) };
        }
    }
    let result = dialog_result(hwnd).unwrap_or(IDCANCEL as isize);
    destroy(hwnd);
    result
}

unsafe extern "win64" fn EndDialog(hwnd: usize, result: isize) -> i32 {
    let mut state = state();
    match state.windows.get_mut(&hwnd).and_then(|w| w.dialog.as_mut()) {
        Some(dialog) => {
            dialog.result = Some(result);
            1
        }
        None => 0,
    }
}

unsafe extern "win64" fn GetDlgItem(dialog: usize, id: i32) -> usize {
    let state = state();
    state
        .children(dialog)
        .into_iter()
        .find(|child| state.windows[child].id == id as usize)
        .unwrap_or(0)
}

unsafe extern "win64" fn SetDlgItemTextA(dialog: usize, id: i32, text: *const u8) -> i32 {
    unsafe { SetWindowTextA(GetDlgItem(dialog, id), text) }
}

unsafe extern "win64" fn SetDlgItemTextW(dialog: usize, id: i32, text: *const u16) -> i32 {
    unsafe { SetWindowTextW(GetDlgItem(dialog, id), text) }
}

unsafe extern "win64" fn GetDlgCtrlID(hwnd: usize) -> i32 {
    state().windows.get(&hwnd).map_or(0, |w| w.id as i32)
}

// Menus: the game only switches items in the window menu off and on, and
// Mac windows have no window menu.
const MENU: usize = 0x0004_0000;

unsafe extern "win64" fn GetSystemMenu(_hwnd: usize, _revert: i32) -> usize {
    MENU
}

unsafe extern "win64" fn GetMenu(_hwnd: usize) -> usize {
    0
}

unsafe extern "win64" fn EnableMenuItem(_menu: usize, _item: u32, _enable: u32) -> i32 {
    0
}

unsafe extern "win64" fn DrawMenuBar(_hwnd: usize) -> i32 {
    1
}

unsafe extern "win64" fn DeleteMenu(_menu: usize, _item: u32, _flags: u32) -> i32 {
    1
}

unsafe extern "win64" fn RemoveMenu(_menu: usize, _item: u32, _flags: u32) -> i32 {
    1
}

unsafe extern "win64" fn CharNextW(text: *const u16) -> *const u16 {
    if text.is_null() || unsafe { *text } == 0 {
        return text;
    }
    unsafe { text.add(1) }
}

unsafe extern "win64" fn CharNextA(text: *const u8) -> *const u8 {
    if text.is_null() || unsafe { *text } == 0 {
        return text;
    }
    unsafe { text.add(1) }
}

// ---- Resources in .exe and .dll files ----

/// A Windows executable: a file, or a module the loader loaded.
struct Image<'a> {
    bytes: &'a [u8],
    /// Loaded modules are laid out by address, and files by section.
    loaded: bool,
}

/// A resource's type, name or language: a number, or the first.
#[derive(Clone, Debug)]
enum ResourceId {
    Number(u16),
    First,
}

impl<'a> Image<'a> {
    fn u16(&self, offset: usize) -> Option<u16> {
        Some(u16::from_le_bytes(
            self.bytes.get(offset..offset + 2)?.try_into().ok()?,
        ))
    }

    fn u32(&self, offset: usize) -> Option<u32> {
        Some(u32::from_le_bytes(
            self.bytes.get(offset..offset + 4)?.try_into().ok()?,
        ))
    }

    /// Where an address in the loaded module is in `bytes`.
    fn at(&self, rva: u32) -> Option<usize> {
        if self.loaded {
            return Some(rva as usize);
        }
        let header = self.u32(0x3C)? as usize;
        let sections = self.u16(header + 6)? as usize;
        let optional_size = self.u16(header + 20)? as usize;
        let table = header + 24 + optional_size;
        (0..sections).find_map(|index| {
            let section = table + index * 40;
            let size = self.u32(section + 8)?.max(self.u32(section + 16)?);
            let address = self.u32(section + 12)?;
            let raw = self.u32(section + 20)?;
            (rva >= address && rva < address + size).then(|| (rva - address + raw) as usize)
        })
    }

    /// Finds a resource's bytes.
    fn resource(&self, kind: &ResourceId, name: &ResourceId) -> Option<&'a [u8]> {
        let header = self.u32(0x3C)? as usize;
        let optional = header + 24;
        let directories = optional
            + if self.u16(optional)? == 0x20B {
                112
            } else {
                96
            };
        let root_rva = self.u32(directories + 2 * 8)?;
        if root_rva == 0 {
            return None;
        }
        let root = self.at(root_rva)?;
        // Type, name, then language. The first two point to directories,
        // and the last to the data.
        let mut directory = root;
        let mut entry = 0;
        for (level, id) in [kind, name, &ResourceId::First].into_iter().enumerate() {
            entry = self.find_entry(directory, id)?;
            if (entry & 0x8000_0000 != 0) != (level < 2) {
                return None;
            }
            directory = root + (entry & 0x7FFF_FFFF) as usize;
        }
        let data = root + entry as usize;
        let address = self.at(self.u32(data)?)?;
        let size = self.u32(data + 4)? as usize;
        self.bytes.get(address..address + size)
    }

    fn find_entry(&self, directory: usize, id: &ResourceId) -> Option<u32> {
        let named = self.u16(directory + 12)? as usize;
        let numbered = self.u16(directory + 14)? as usize;
        (0..named + numbered).find_map(|index| {
            let entry = directory + 16 + index * 8;
            let key = self.u32(entry)?;
            let matches = match id {
                ResourceId::First => true,
                ResourceId::Number(number) => key & 0x8000_0000 == 0 && key == *number as u32,
            };
            if matches { self.u32(entry + 4) } else { None }
        })
    }
}

/// A loaded module's image, from its handle (its base address).
unsafe fn loaded_image(module: usize) -> Option<Image<'static>> {
    if module == 0 {
        return None;
    }
    unsafe {
        let base = module as *const u8;
        if ptr::read_unaligned(base.cast::<u16>()) != 0x5A4D {
            return None;
        }
        let header = ptr::read_unaligned(base.add(0x3C).cast::<u32>()) as usize;
        // SizeOfImage is at the same place in 32- and 64-bit headers.
        let size = ptr::read_unaligned(base.add(header + 24 + 56).cast::<u32>()) as usize;
        Some(Image {
            bytes: slice::from_raw_parts(base, size),
            loaded: true,
        })
    }
}

fn module_or_exe(module: usize) -> usize {
    if module != 0 {
        module
    } else {
        super::loader::module_handle(None).unwrap_or(0)
    }
}

/// A string resource.
fn load_string(module: usize, id: u32) -> Option<String> {
    let image = unsafe { loaded_image(module_or_exe(module)) }?;
    let block = image.resource(
        &ResourceId::Number(6),
        &ResourceId::Number((id / 16 + 1) as u16),
    )?;
    let mut offset = 0;
    for index in 0..16 {
        let length = u16::from_le_bytes(block.get(offset..offset + 2)?.try_into().ok()?) as usize;
        if index == id % 16 {
            let units: Vec<u16> = block
                .get(offset + 2..offset + 2 + length * 2)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .collect();
            return Some(String::from_utf16_lossy(&units));
        }
        offset += 2 + length * 2;
    }
    None
}

unsafe extern "win64" fn LoadStringW(module: usize, id: u32, buffer: *mut u16, size: i32) -> i32 {
    let Some(text) = load_string(module, id) else {
        if size > 0 {
            unsafe { put(buffer, 0) };
        }
        return 0;
    };
    if size == 0 {
        // The caller wants a pointer to the resource itself, which this
        // copy stands in for.
        let copy = Box::leak(wide(&text).into_boxed_slice());
        unsafe { put(buffer.cast::<*const u16>(), copy.as_ptr()) };
        return text.encode_utf16().count() as i32;
    }
    unsafe { write_w(&text, buffer, size as usize) as i32 }
}

unsafe extern "win64" fn LoadStringA(module: usize, id: u32, buffer: *mut u8, size: i32) -> i32 {
    match load_string(module, id) {
        Some(text) => unsafe { write_a(&text, buffer, size.max(0) as usize) as i32 },
        None => 0,
    }
}

// ---- Painting and GDI ----

#[derive(Default)]
struct Dc {
    /// The window it draws in: a window, DESKTOP for the screen, or 0 for a
    /// memory DC.
    window: usize,
    bitmap: usize,
    stretch_mode: i32,
    layout: u32,
    objects: HashMap<u8, usize>,
    text_color: u32,
    background: u32,
    background_mode: i32,
}

struct Bitmap {
    width: i32,
    height: i32,
    top_down: bool,
    bits_per_pixel: u16,
    stride: usize,
    pixels: Box<[u8]>,
}

impl Bitmap {
    fn new(width: i32, height: i32, bits_per_pixel: u16, top_down: bool) -> Bitmap {
        let stride = ((width.max(0) as usize * bits_per_pixel as usize).div_ceil(32)) * 4;
        Bitmap {
            width,
            height,
            top_down,
            bits_per_pixel,
            stride,
            pixels: vec![0; stride * height.max(0) as usize].into_boxed_slice(),
        }
    }

    /// Where a pixel starts, counting rows from the top.
    fn offset(&self, x: i32, y: i32) -> Option<usize> {
        if x < 0 || y < 0 || x >= self.width || y >= self.height || self.bits_per_pixel < 24 {
            return None;
        }
        let row = if self.top_down {
            y
        } else {
            self.height - 1 - y
        } as usize;
        Some(row * self.stride + x as usize * (self.bits_per_pixel as usize / 8))
    }

    /// A pixel as a COLORREF: 0x00BBGGRR.
    fn get(&self, x: i32, y: i32) -> Option<u32> {
        let at = self.offset(x, y)?;
        let pixel = &self.pixels[at..];
        Some(pixel[2] as u32 | (pixel[1] as u32) << 8 | (pixel[0] as u32) << 16)
    }

    fn set(&mut self, x: i32, y: i32, color: u32) {
        if let Some(at) = self.offset(x, y) {
            let pixel = &mut self.pixels[at..];
            pixel[0] = (color >> 16) as u8;
            pixel[1] = (color >> 8) as u8;
            pixel[2] = color as u8;
            if self.bits_per_pixel == 32 {
                pixel[3] = 0;
            }
        }
    }
}

enum Gdi {
    Dc(Dc),
    Bitmap(Bitmap),
    /// A brush, pen, font, region or palette, which nothing draws with.
    Other(u8),
}

struct Gdis {
    objects: HashMap<usize, Gdi>,
    next: usize,
}

static GDI: LazyLock<Mutex<Gdis>> = LazyLock::new(|| {
    Mutex::new(Gdis {
        objects: HashMap::new(),
        next: 0x0A00_0000,
    })
});

fn gdi() -> MutexGuard<'static, Gdis> {
    GDI.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Gdis {
    fn add(&mut self, object: Gdi) -> usize {
        let handle = self.next;
        self.next += 4;
        self.objects.insert(handle, object);
        handle
    }

    fn dc(&mut self, handle: usize) -> Option<&mut Dc> {
        match self.objects.get_mut(&handle) {
            Some(Gdi::Dc(dc)) => Some(dc),
            _ => None,
        }
    }

    fn bitmap_of(&self, dc: usize) -> Option<&Bitmap> {
        let Some(Gdi::Dc(dc)) = self.objects.get(&dc) else {
            return None;
        };
        match self.objects.get(&dc.bitmap) {
            Some(Gdi::Bitmap(bitmap)) => Some(bitmap),
            _ => None,
        }
    }
}

/// Windows' stock objects, such as BLACK_BRUSH, which are never freed.
const STOCK: usize = 0x0090_0000;
/// The 1 by 1 bitmap that a new memory DC has.
const STOCK_BITMAP: usize = STOCK + 0x100;

// What kind of object SelectObject is choosing.
const KIND_BITMAP: u8 = 0;
const KIND_BRUSH: u8 = 1;
const KIND_PEN: u8 = 2;
const KIND_FONT: u8 = 3;
const KIND_REGION: u8 = 4;
const KIND_PALETTE: u8 = 5;

fn stock_kind(index: usize) -> u8 {
    match index {
        0..=5 | 18 => KIND_BRUSH,
        6..=8 | 19 => KIND_PEN,
        10..=17 => KIND_FONT,
        _ => KIND_PALETTE,
    }
}

unsafe extern "win64" fn GetStockObject(index: i32) -> usize {
    STOCK + index.clamp(0, 0xFF) as usize
}

unsafe extern "win64" fn GetDC(hwnd: usize) -> usize {
    if hwnd != 0 && hwnd != DESKTOP && !is_window(hwnd) {
        return 0;
    }
    gdi().add(Gdi::Dc(Dc {
        window: if hwnd == 0 { DESKTOP } else { hwnd },
        ..Dc::default()
    }))
}

unsafe extern "win64" fn GetWindowDC(hwnd: usize) -> usize {
    unsafe { GetDC(hwnd) }
}

unsafe extern "win64" fn ReleaseDC(_hwnd: usize, dc: usize) -> i32 {
    let mut gdi = gdi();
    match gdi.dc(dc) {
        Some(found) if found.window != 0 => {
            gdi.objects.remove(&dc);
            1
        }
        _ => 0,
    }
}

unsafe extern "win64" fn CreateCompatibleDC(_dc: usize) -> usize {
    gdi().add(Gdi::Dc(Dc {
        bitmap: STOCK_BITMAP,
        ..Dc::default()
    }))
}

unsafe extern "win64" fn CreateDCA(
    _driver: *const u8,
    _device: *const u8,
    _port: *const u8,
    _devmode: *const u8,
) -> usize {
    unsafe { GetDC(0) }
}

unsafe extern "win64" fn CreateDCW(
    _driver: *const u16,
    _device: *const u16,
    _port: *const u16,
    _devmode: *const u8,
) -> usize {
    unsafe { GetDC(0) }
}

unsafe extern "win64" fn DeleteDC(dc: usize) -> i32 {
    match gdi().objects.remove(&dc) {
        Some(Gdi::Dc(_)) => 1,
        _ => 0,
    }
}

unsafe extern "win64" fn DeleteObject(object: usize) -> i32 {
    if (STOCK..STOCK + 0x200).contains(&object) {
        return 1;
    }
    let mut gdi = gdi();
    match gdi.objects.get(&object) {
        Some(Gdi::Bitmap(_) | Gdi::Other(_)) => {
            gdi.objects.remove(&object);
            1
        }
        _ => 0,
    }
}

unsafe extern "win64" fn SelectObject(dc: usize, object: usize) -> usize {
    let mut gdi = gdi();
    let kind = if (STOCK..STOCK + 0x100).contains(&object) {
        stock_kind(object - STOCK)
    } else if object == STOCK_BITMAP {
        KIND_BITMAP
    } else {
        match gdi.objects.get(&object) {
            Some(Gdi::Bitmap(_)) => KIND_BITMAP,
            Some(Gdi::Other(kind)) => *kind,
            _ => return 0,
        }
    };
    let Some(dc) = gdi.dc(dc) else { return 0 };
    if kind == KIND_BITMAP {
        if dc.window != 0 {
            return 0;
        }
        return mem::replace(&mut dc.bitmap, object);
    }
    if kind == KIND_REGION {
        // SIMPLEREGION.
        return 2;
    }
    let default = STOCK
        + match kind {
            KIND_BRUSH => 0,
            KIND_PEN => 7,
            KIND_FONT => 13,
            _ => 15,
        };
    dc.objects.insert(kind, object).unwrap_or(default)
}

unsafe extern "win64" fn CreateCompatibleBitmap(_dc: usize, width: i32, height: i32) -> usize {
    gdi().add(Gdi::Bitmap(Bitmap::new(width, height.abs(), 32, false)))
}

/// Reads a BITMAPINFOHEADER: width, height, top-down, and bits per pixel.
unsafe fn bitmap_header(info: *const u8) -> (i32, i32, bool, u16) {
    unsafe {
        let width = ptr::read_unaligned(info.add(4).cast::<i32>());
        let height = ptr::read_unaligned(info.add(8).cast::<i32>());
        let bits = ptr::read_unaligned(info.add(14).cast::<u16>());
        (width, height.abs(), height < 0, bits)
    }
}

unsafe extern "win64" fn CreateDIBSection(
    _dc: usize,
    info: *const u8,
    _usage: u32,
    bits: *mut *mut u8,
    _section: usize,
    _offset: u32,
) -> usize {
    if info.is_null() {
        return 0;
    }
    let (width, height, top_down, bits_per_pixel) = unsafe { bitmap_header(info) };
    let mut bitmap = Bitmap::new(width, height, bits_per_pixel.max(1), top_down);
    unsafe { put(bits, bitmap.pixels.as_mut_ptr()) };
    gdi().add(Gdi::Bitmap(bitmap))
}

unsafe extern "win64" fn GetObjectA(object: usize, size: i32, buffer: *mut u8) -> i32 {
    unsafe { GetObjectW(object, size, buffer) }
}

unsafe extern "win64" fn GetObjectW(object: usize, size: i32, buffer: *mut u8) -> i32 {
    let gdi = gdi();
    let Some(Gdi::Bitmap(bitmap)) = gdi.objects.get(&object) else {
        return 0;
    };
    // A BITMAP: type, width, height, stride, planes, bits per pixel, bits.
    if buffer.is_null() {
        return 32;
    }
    if size < 32 {
        return 0;
    }
    unsafe {
        ptr::write_unaligned(buffer.cast::<i32>(), 0);
        ptr::write_unaligned(buffer.add(4).cast::<i32>(), bitmap.width);
        ptr::write_unaligned(buffer.add(8).cast::<i32>(), bitmap.height);
        ptr::write_unaligned(buffer.add(12).cast::<i32>(), bitmap.stride as i32);
        ptr::write_unaligned(buffer.add(16).cast::<u16>(), 1);
        ptr::write_unaligned(buffer.add(18).cast::<u16>(), bitmap.bits_per_pixel);
        ptr::write_unaligned(buffer.add(24).cast::<*const u8>(), bitmap.pixels.as_ptr());
    }
    32
}

unsafe extern "win64" fn GetDIBits(
    _dc: usize,
    bitmap: usize,
    start: u32,
    lines: u32,
    bits: *mut u8,
    info: *mut u8,
    _usage: u32,
) -> i32 {
    if info.is_null() {
        return 0;
    }
    let gdi = gdi();
    let Some(Gdi::Bitmap(source)) = gdi.objects.get(&bitmap) else {
        return 0;
    };
    unsafe {
        if bits.is_null() {
            // Only describe the bitmap.
            let bits_per_pixel = ptr::read_unaligned(info.add(14).cast::<u16>());
            let bits_per_pixel = if bits_per_pixel == 0 {
                source.bits_per_pixel
            } else {
                bits_per_pixel
            };
            ptr::write_unaligned(info.add(4).cast::<i32>(), source.width);
            ptr::write_unaligned(info.add(8).cast::<i32>(), source.height);
            ptr::write_unaligned(info.add(12).cast::<u16>(), 1);
            ptr::write_unaligned(info.add(14).cast::<u16>(), bits_per_pixel);
            ptr::write_unaligned(info.add(16).cast::<u32>(), 0);
            let stride = (source.width as usize * bits_per_pixel as usize).div_ceil(32) * 4;
            ptr::write_unaligned(
                info.add(20).cast::<u32>(),
                (stride * source.height as usize) as u32,
            );
            return source.height;
        }
        let (width, height, top_down, bits_per_pixel) = bitmap_header(info);
        if bits_per_pixel < 24 || width <= 0 {
            return 0;
        }
        let mut target = Bitmap::new(width, height, bits_per_pixel, top_down);
        let target_stride = target.stride;
        let mut copied = 0;
        for line in start..(start + lines).min(height as u32) {
            // Scan lines count from the bottom unless the bitmap is top-down.
            let y = if top_down {
                line as i32
            } else {
                height - 1 - line as i32
            };
            for x in 0..width {
                if let Some(color) = source.get(x, y) {
                    target.set(x, y, color);
                }
            }
            let row = if top_down { y } else { height - 1 - y } as usize;
            let from = &target.pixels[row * target_stride..(row + 1) * target_stride];
            ptr::copy_nonoverlapping(
                from.as_ptr(),
                bits.add((line - start) as usize * target_stride),
                target_stride,
            );
            copied += 1;
        }
        copied
    }
}

unsafe extern "win64" fn GetPixel(dc: usize, x: i32, y: i32) -> u32 {
    gdi()
        .bitmap_of(dc)
        .and_then(|bitmap| bitmap.get(x, y))
        .unwrap_or(0xFFFF_FFFF)
}

unsafe extern "win64" fn SetPixel(dc: usize, x: i32, y: i32, color: u32) -> u32 {
    let mut gdi = gdi();
    let Some(bitmap) = gdi.dc(dc).map(|dc| dc.bitmap) else {
        return 0xFFFF_FFFF;
    };
    match gdi.objects.get_mut(&bitmap) {
        Some(Gdi::Bitmap(bitmap)) => {
            bitmap.set(x, y, color);
            color
        }
        _ => 0xFFFF_FFFF,
    }
}

unsafe extern "win64" fn StretchBlt(
    target: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    source: usize,
    source_x: i32,
    source_y: i32,
    source_width: i32,
    source_height: i32,
    _operation: u32,
) -> i32 {
    let mut gdi = gdi();
    let (Some(target_bitmap), Some(_)) = (gdi.dc(target).map(|dc| dc.bitmap), gdi.dc(source))
    else {
        return 0;
    };
    // Windows and the screen can't be drawn in with GDI here: the game
    // draws with Direct3D.
    let Some(from) = gdi.bitmap_of(source) else {
        return 1;
    };
    if width == 0 || height == 0 {
        return 1;
    }
    let mut pixels = Vec::with_capacity((width.unsigned_abs() * height.unsigned_abs()) as usize);
    for row in 0..height.abs() {
        for column in 0..width.abs() {
            let sx = source_x + (column as i64 * source_width as i64 / width.abs() as i64) as i32;
            let sy = source_y + (row as i64 * source_height as i64 / height.abs() as i64) as i32;
            pixels.push(from.get(sx, sy));
        }
    }
    let Some(Gdi::Bitmap(to)) = gdi.objects.get_mut(&target_bitmap) else {
        return 1;
    };
    let mut pixels = pixels.into_iter();
    for row in 0..height.abs() {
        for column in 0..width.abs() {
            let tx = if width < 0 {
                x - column - 1
            } else {
                x + column
            };
            let ty = if height < 0 { y - row - 1 } else { y + row };
            if let Some(Some(color)) = pixels.next() {
                to.set(tx, ty, color);
            }
        }
    }
    1
}

unsafe extern "win64" fn BitBlt(
    target: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    source: usize,
    source_x: i32,
    source_y: i32,
    operation: u32,
) -> i32 {
    unsafe {
        StretchBlt(
            target, x, y, width, height, source, source_x, source_y, width, height, operation,
        )
    }
}

unsafe extern "win64" fn SetStretchBltMode(dc: usize, mode: i32) -> i32 {
    gdi()
        .dc(dc)
        .map_or(0, |dc| match mem::replace(&mut dc.stretch_mode, mode) {
            0 => 1,
            old => old,
        })
}

unsafe extern "win64" fn SetLayout(dc: usize, layout: u32) -> u32 {
    gdi()
        .dc(dc)
        .map_or(0xFFFF_FFFF, |dc| mem::replace(&mut dc.layout, layout))
}

unsafe extern "win64" fn SetTextColor(dc: usize, color: u32) -> u32 {
    gdi()
        .dc(dc)
        .map_or(0xFFFF_FFFF, |dc| mem::replace(&mut dc.text_color, color))
}

unsafe extern "win64" fn SetBkColor(dc: usize, color: u32) -> u32 {
    gdi()
        .dc(dc)
        .map_or(0xFFFF_FFFF, |dc| mem::replace(&mut dc.background, color))
}

unsafe extern "win64" fn SetBkMode(dc: usize, mode: i32) -> i32 {
    gdi()
        .dc(dc)
        .map_or(0, |dc| match mem::replace(&mut dc.background_mode, mode) {
            0 => 2,
            old => old,
        })
}

unsafe extern "win64" fn CreateSolidBrush(_color: u32) -> usize {
    gdi().add(Gdi::Other(KIND_BRUSH))
}

unsafe extern "win64" fn CreatePen(_style: i32, _width: i32, _color: u32) -> usize {
    gdi().add(Gdi::Other(KIND_PEN))
}

unsafe extern "win64" fn CreateFontIndirectA(_font: *const u8) -> usize {
    gdi().add(Gdi::Other(KIND_FONT))
}

unsafe extern "win64" fn CreateFontIndirectW(_font: *const u8) -> usize {
    gdi().add(Gdi::Other(KIND_FONT))
}

unsafe extern "win64" fn CreateRectRgn(_left: i32, _top: i32, _right: i32, _bottom: i32) -> usize {
    gdi().add(Gdi::Other(KIND_REGION))
}

unsafe extern "win64" fn GetDeviceCaps(dc: usize, index: i32) -> i32 {
    let mode = current_mode();
    let bitmap = gdi()
        .bitmap_of(dc)
        .map(|bitmap| (bitmap.width, bitmap.height, bitmap.bits_per_pixel));
    let (width, height, bits) = bitmap
        .map_or((mode.width as i32, mode.height as i32, 32), |(w, h, b)| {
            (w, h, b as i32)
        });
    match index {
        // TECHNOLOGY: DT_RASDISPLAY.
        2 => 1,
        // HORZSIZE and VERTSIZE, in millimetres at 96 dots per inch.
        4 => width * 254 / 960,
        6 => height * 254 / 960,
        8 | 118 => width,
        10 | 117 => height,
        12 => bits,
        14 => 1,
        // NUMCOLORS.
        24 => -1,
        // RASTERCAPS: bit blocks, device-independent bitmaps, stretching.
        38 => 0x7E99,
        88 | 90 => 96,
        // SIZEPALETTE, NUMRESERVED.
        104 | 106 => 0,
        108 => 24,
        116 => mode.refresh as i32,
        // COLORMGMTCAPS: CM_GAMMA_RAMP.
        121 => 2,
        _ => 0,
    }
}

static GAMMA: Mutex<Option<Box<[u16; 768]>>> = Mutex::new(None);

/// Whether a gamma ramp is Windows' default, which changes nothing.
fn is_linear(ramp: &[u16; 768]) -> bool {
    ramp.iter().enumerate().all(|(index, &value)| {
        let expected = (index % 256) as i32 * 257;
        (value as i32 - expected).abs() <= 512
    })
}

fn apply_gamma(ramp: Option<&[u16; 768]>) {
    unsafe {
        match ramp {
            Some(ramp) if !is_linear(ramp) => {
                let table: Vec<f32> = ramp.iter().map(|&value| value as f32 / 65535.0).collect();
                CGSetDisplayTransferByTable(
                    CGMainDisplayID(),
                    256,
                    table.as_ptr(),
                    table[256..].as_ptr(),
                    table[512..].as_ptr(),
                );
            }
            // The display's own calibration.
            _ => CGDisplayRestoreColorSyncSettings(),
        }
    }
}

/// The game's gamma only applies while it's in front.
fn gamma_activated(active: bool) {
    let gamma = GAMMA.lock().unwrap_or_else(PoisonError::into_inner);
    if gamma.is_some() {
        apply_gamma(if active { gamma.as_deref() } else { None });
    }
}

unsafe extern "win64" fn SetDeviceGammaRamp(_dc: usize, ramp: *const [u16; 768]) -> i32 {
    let Some(ramp) = (unsafe { ramp.as_ref() }) else {
        return 0;
    };
    // Before GAMMA, which other callers take while not holding STATE.
    let active = state().app_active;
    let mut gamma = GAMMA.lock().unwrap_or_else(PoisonError::into_inner);
    *gamma = Some(Box::new(*ramp));
    if active {
        apply_gamma(gamma.as_deref());
    }
    1
}

unsafe extern "win64" fn GetDeviceGammaRamp(_dc: usize, ramp: *mut [u16; 768]) -> i32 {
    let gamma = GAMMA.lock().unwrap_or_else(PoisonError::into_inner);
    let mut linear = [0; 768];
    for (index, value) in linear.iter_mut().enumerate() {
        *value = (index % 256) as u16 * 257;
    }
    unsafe { put(ramp, gamma.as_deref().copied().unwrap_or(linear)) };
    1
}

fn validate(hwnd: usize) {
    if let Some(window) = state().windows.get_mut(&hwnd) {
        window.needs_paint = false;
    }
}

/// Windows' PAINTSTRUCT.
#[repr(C)]
struct PaintStruct {
    dc: usize,
    erase: i32,
    paint: Rect,
    restore: i32,
    include_update: i32,
    reserved: [u8; 32],
}

unsafe extern "win64" fn BeginPaint(hwnd: usize, paint: *mut PaintStruct) -> usize {
    if !is_window(hwnd) {
        return 0;
    }
    let dc = unsafe { GetDC(hwnd) };
    let mut client = Rect::default();
    unsafe { GetClientRect(hwnd, &mut client) };
    validate(hwnd);
    unsafe {
        put(
            paint,
            PaintStruct {
                dc,
                erase: 0,
                paint: client,
                restore: 0,
                include_update: 0,
                reserved: [0; 32],
            },
        )
    };
    dc
}

unsafe extern "win64" fn EndPaint(hwnd: usize, paint: *const PaintStruct) -> i32 {
    if let Some(paint) = unsafe { paint.as_ref() } {
        unsafe { ReleaseDC(hwnd, paint.dc) };
    }
    1
}

unsafe extern "win64" fn ValidateRect(hwnd: usize, _rect: *const Rect) -> i32 {
    validate(hwnd);
    1
}

unsafe extern "win64" fn InvalidateRect(hwnd: usize, _rect: *const Rect, _erase: i32) -> i32 {
    if let Some(window) = state().windows.get_mut(&hwnd) {
        window.needs_paint = true;
    }
    1
}

unsafe extern "win64" fn UpdateWindow(hwnd: usize) -> i32 {
    let needs_paint = state()
        .windows
        .get(&hwnd)
        .is_some_and(|window| window.needs_paint && window.visible());
    if needs_paint {
        send(hwnd, WM_PAINT, 0, 0);
    }
    1
}

unsafe extern "win64" fn RedrawWindow(
    hwnd: usize,
    rect: *const Rect,
    _region: usize,
    _flags: u32,
) -> i32 {
    unsafe {
        InvalidateRect(hwnd, rect, 0);
        UpdateWindow(hwnd)
    }
}

// ---- COM helpers ----

/// A COM object's table of functions.
#[repr(transparent)]
struct Vtable<const N: usize>([*const (); N]);

// SAFETY: it only holds function pointers.
unsafe impl<const N: usize> Sync for Vtable<N> {}

unsafe extern "win64" fn com_not_implemented() -> i32 {
    E_NOTIMPL
}

unsafe extern "win64" fn com_ok() -> i32 {
    S_OK
}

// ---- dinput8: the keyboard and the mouse ----

const DI_OK: i32 = 0;
const DI_NOEFFECT: i32 = 1;
const DI_BUFFEROVERFLOW: i32 = 1;
const DIERR_INVALIDPARAM: i32 = E_INVALIDARG;
const DIERR_NOTACQUIRED: i32 = 0x8007_000C_u32 as i32;
const DIERR_INPUTLOST: i32 = 0x8007_001E_u32 as i32;
const DIERR_ACQUIRED: i32 = 0x8007_00AA_u32 as i32;
const DIERR_OTHERAPPHASPRIO: i32 = 0x8007_0005_u32 as i32;
const DIERR_DEVICENOTREG: i32 = REGDB_E_CLASSNOTREG;
const DIERR_UNSUPPORTED: i32 = E_NOTIMPL;
const DIERR_OBJECTNOTFOUND: i32 = 0x8007_0002_u32 as i32;

const IID_IDIRECTINPUT8A: Guid = guid(
    0xBF79_8030,
    0x483A,
    0x4DA2,
    [0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00],
);
const IID_IDIRECTINPUT8W: Guid = guid(
    0xBF79_8031,
    0x483A,
    0x4DA2,
    [0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00],
);
const IID_IDIRECTINPUTDEVICE8A: Guid = guid(
    0x54D4_1080,
    0xDC15,
    0x4833,
    [0xA4, 0x1B, 0x74, 0x8F, 0x73, 0xA3, 0x81, 0x79],
);
const IID_IDIRECTINPUTDEVICE8W: Guid = guid(
    0x54D4_1081,
    0xDC15,
    0x4833,
    [0xA4, 0x1B, 0x74, 0x8F, 0x73, 0xA3, 0x81, 0x79],
);
pub const GUID_SYS_MOUSE: Guid = guid(
    0x6F1D_2B60,
    0xD5A0,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);
pub const GUID_SYS_KEYBOARD: Guid = guid(
    0x6F1D_2B61,
    0xD5A0,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);
pub const GUID_X_AXIS: Guid = guid(
    0xA36D_02E0,
    0xC9F3,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);
pub const GUID_Y_AXIS: Guid = guid(
    0xA36D_02E1,
    0xC9F3,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);
pub const GUID_Z_AXIS: Guid = guid(
    0xA36D_02E2,
    0xC9F3,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);
pub const GUID_BUTTON: Guid = guid(
    0xA36D_02F0,
    0xC9F3,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);
pub const GUID_KEY: Guid = guid(
    0x5572_8220,
    0xD33C,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);

const DIDFT_AXIS: u32 = 0x03;
const DIDFT_RELAXIS: u32 = 0x01;
const DIDFT_BUTTON: u32 = 0x0C;
const DIDFT_PSHBUTTON: u32 = 0x04;
const DIDFT_ANYINSTANCE: u32 = 0xFFFF;
const DIDFT_OPTIONAL: u32 = 0x8000_0000;

/// One thing a device reports: a mouse axis (x, y, wheel), a mouse button,
/// or a key, by its DIK number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Object {
    Axis(u8),
    Button(u8),
    Key(u8),
}

/// Where the game wants each object in its data, from SetDataFormat.
struct Format {
    size: usize,
    objects: Vec<(Object, u32)>,
}

impl Format {
    fn offset(&self, object: Object) -> Option<u32> {
        self.objects
            .iter()
            .find(|(found, _)| *found == object)
            .map(|&(_, offset)| offset)
    }
}

/// Reads a DIDATAFORMAT.
unsafe fn parse_format(format: *const u8, mouse: bool) -> Option<Format> {
    if format.is_null() {
        return None;
    }
    unsafe {
        let object_size = ptr::read_unaligned(format.add(4).cast::<u32>()) as usize;
        let size = ptr::read_unaligned(format.add(12).cast::<u32>()) as usize;
        let count = ptr::read_unaligned(format.add(16).cast::<u32>()) as usize;
        let objects = ptr::read_unaligned(format.add(24).cast::<*const u8>());
        if object_size < 20 || (count > 0 && objects.is_null()) {
            return None;
        }
        let mut found: Vec<(Object, u32)> = Vec::new();
        for index in 0..count {
            let entry = objects.add(index * object_size);
            let guid = read_guid(ptr::read_unaligned(entry.cast::<*const Guid>()));
            let offset = ptr::read_unaligned(entry.add(8).cast::<u32>());
            let kind = ptr::read_unaligned(entry.add(12).cast::<u32>());
            let instance = (kind >> 8) & 0xFFFF;
            let any = instance == DIDFT_ANYINSTANCE;
            let taken = |object: Object| found.iter().any(|(other, _)| *other == object);
            let object = if mouse {
                let axis = match guid {
                    Some(GUID_X_AXIS) => Some(0),
                    Some(GUID_Y_AXIS) => Some(1),
                    Some(GUID_Z_AXIS) => Some(2),
                    _ => None,
                };
                if kind & DIDFT_AXIS != 0 && guid.is_none_or(|g| g != GUID_BUTTON) {
                    let axis = axis.or_else(|| {
                        if any {
                            (0..3).find(|&a| !taken(Object::Axis(a)))
                        } else {
                            (instance < 3).then_some(instance as u8)
                        }
                    });
                    axis.map(Object::Axis)
                } else if kind & DIDFT_BUTTON != 0 {
                    let button = if any {
                        (0..8).find(|&b| !taken(Object::Button(b)))
                    } else {
                        (instance < 8).then_some(instance as u8)
                    };
                    button.map(Object::Button)
                } else {
                    None
                }
            } else if kind & DIDFT_BUTTON != 0 {
                let key = if any {
                    (1..=255).find(|&k| !taken(Object::Key(k)))
                } else {
                    (instance < 256).then_some(instance as u8)
                };
                key.map(Object::Key)
            } else {
                None
            };
            match object {
                Some(object) => found.push((object, offset)),
                None if kind & DIDFT_OPTIONAL != 0 => {}
                None => log!("dinput8: data format object {kind:#x} isn't known"),
            }
        }
        Some(Format {
            size,
            objects: found,
        })
    }
}

struct Device {
    mouse: bool,
    acquired: bool,
    /// DISCL_FOREGROUND: only while the game is in front.
    foreground: bool,
    format: Option<Format>,
    buffer_size: usize,
    /// Buffered events: offset, data, time and sequence number.
    buffer: VecDeque<[u32; 4]>,
    overflow: bool,
    keys: [u8; 256],
    buttons: [u8; 8],
    /// Relative axes since GetDeviceState last read them, and the totals.
    moved: [i32; 3],
    totals: [i32; 3],
    absolute: bool,
    event: usize,
}

impl Device {
    fn record(&mut self, object: Object, data: u32, sequence: u32) {
        if !self.acquired || self.buffer_size == 0 {
            return;
        }
        let Some(offset) = self
            .format
            .as_ref()
            .and_then(|format| format.offset(object))
        else {
            return;
        };
        if self.buffer.len() >= self.buffer_size {
            self.overflow = true;
            return;
        }
        self.buffer
            .push_back([offset, data, unsafe { timeGetTime() }, sequence]);
    }
}

type SharedDevice = Arc<Mutex<Device>>;

static DEVICES: Mutex<Vec<std::sync::Weak<Mutex<Device>>>> = Mutex::new(Vec::new());
static SEQUENCE: AtomicU32 = AtomicU32::new(1);
static MOUSE_REMAINDER: Mutex<(f64, f64)> = Mutex::new((0.0, 0.0));

/// Gives every keyboard or every mouse an input event.
fn each_device(mouse: bool, mut work: impl FnMut(&mut Device, u32)) {
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut devices = DEVICES.lock().unwrap_or_else(PoisonError::into_inner);
    devices.retain(|device| device.strong_count() > 0);
    let mut events = Vec::new();
    for device in devices.iter().filter_map(std::sync::Weak::upgrade) {
        let mut device = device.lock().unwrap_or_else(PoisonError::into_inner);
        if device.mouse == mouse {
            work(&mut device, sequence);
            if device.acquired {
                events.push(device.event);
            }
        }
    }
    drop(devices);
    for event in events {
        set_event(event);
    }
}

fn dinput_key(dik: u8, down: bool) {
    each_device(false, |device, sequence| {
        device.keys[dik as usize] = if down { 0x80 } else { 0 };
        device.record(Object::Key(dik), if down { 0x80 } else { 0 }, sequence);
    });
}

fn dinput_mouse_move(dx: f64, dy: f64) {
    let (dx, dy) = {
        let mut remainder = MOUSE_REMAINDER
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let x = remainder.0 + dx;
        let y = remainder.1 + dy;
        *remainder = (x - x.trunc(), y - y.trunc());
        (x.trunc() as i32, y.trunc() as i32)
    };
    if dx == 0 && dy == 0 {
        return;
    }
    each_device(true, |device, sequence| {
        for (axis, amount) in [(0, dx), (1, dy)] {
            if amount != 0 {
                device.moved[axis] += amount;
                device.totals[axis] += amount;
                let data = if device.absolute {
                    device.totals[axis]
                } else {
                    amount
                };
                device.record(Object::Axis(axis as u8), data as u32, sequence);
            }
        }
    });
}

fn dinput_wheel(amount: i32) {
    each_device(true, |device, sequence| {
        device.moved[2] += amount;
        device.totals[2] += amount;
        let data = if device.absolute {
            device.totals[2]
        } else {
            amount
        };
        device.record(Object::Axis(2), data as u32, sequence);
    });
}

fn dinput_mouse_button(button: u8, down: bool) {
    each_device(true, |device, sequence| {
        if let Some(state) = device.buttons.get_mut(button as usize) {
            *state = if down { 0x80 } else { 0 };
        }
        device.record(
            Object::Button(button),
            if down { 0x80 } else { 0 },
            sequence,
        );
    });
}

fn dinput_release_all() {
    each_device(false, |device, sequence| {
        for key in 0..=255_u8 {
            if device.keys[key as usize] != 0 {
                device.keys[key as usize] = 0;
                device.record(Object::Key(key), 0, sequence);
            }
        }
    });
    each_device(true, |device, sequence| {
        for button in 0..8_u8 {
            if device.buttons[button as usize] != 0 {
                device.buttons[button as usize] = 0;
                device.record(Object::Button(button), 0, sequence);
            }
        }
    });
}

#[repr(C)]
struct DirectInput {
    vtable: *const Vtable<11>,
    references: AtomicU32,
    wide: bool,
}

#[repr(C)]
struct DirectInputDevice {
    vtable: *const Vtable<32>,
    references: AtomicU32,
    wide: bool,
    device: SharedDevice,
}

static DIRECT_INPUT_VTABLE: Vtable<11> = Vtable([
    di_query_interface as *const (),
    di_add_ref as *const (),
    di_release as *const (),
    di_create_device as *const (),
    di_enum_devices as *const (),
    di_get_device_status as *const (),
    com_ok as *const (),
    com_ok as *const (),
    di_find_device as *const (),
    com_ok as *const (),
    com_not_implemented as *const (),
]);

unsafe extern "win64" fn DirectInput8Create(
    _instance: usize,
    _version: u32,
    iid: *const Guid,
    out: *mut *mut c_void,
    _outer: usize,
) -> i32 {
    if out.is_null() {
        return DIERR_INVALIDPARAM;
    }
    let wide = match unsafe { read_guid(iid) } {
        Some(IID_IDIRECTINPUT8W) => true,
        Some(IID_IDIRECTINPUT8A | IID_IUNKNOWN) => false,
        _ => {
            unsafe { *out = ptr::null_mut() };
            return E_NOINTERFACE;
        }
    };
    let object = Box::new(DirectInput {
        vtable: &DIRECT_INPUT_VTABLE,
        references: AtomicU32::new(1),
        wide,
    });
    unsafe { *out = Box::into_raw(object).cast() };
    DI_OK
}

unsafe extern "win64" fn di_query_interface(
    this: *mut DirectInput,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    match unsafe { read_guid(iid) } {
        Some(IID_IUNKNOWN | IID_IDIRECTINPUT8A | IID_IDIRECTINPUT8W) => unsafe {
            di_add_ref(this);
            *out = this.cast();
            S_OK
        },
        _ => unsafe {
            *out = ptr::null_mut();
            E_NOINTERFACE
        },
    }
}

unsafe extern "win64" fn di_add_ref(this: *mut DirectInput) -> u32 {
    unsafe { (*this).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "win64" fn di_release(this: *mut DirectInput) -> u32 {
    let left = unsafe { (*this).references.fetch_sub(1, Ordering::AcqRel) } - 1;
    if left == 0 {
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn system_device(guid: Option<Guid>) -> Option<bool> {
    match guid {
        Some(GUID_SYS_MOUSE) => Some(true),
        Some(GUID_SYS_KEYBOARD) => Some(false),
        _ => None,
    }
}

unsafe extern "win64" fn di_create_device(
    this: *mut DirectInput,
    guid: *const Guid,
    out: *mut *mut c_void,
    _outer: usize,
) -> i32 {
    if out.is_null() {
        return DIERR_INVALIDPARAM;
    }
    let Some(mouse) = system_device(unsafe { read_guid(guid) }) else {
        unsafe { *out = ptr::null_mut() };
        return DIERR_DEVICENOTREG;
    };
    let keys = {
        // A new keyboard knows which keys are down already.
        let mut keys = [0; 256];
        let state = state();
        for code in 0..0x80 {
            if let Some((vk, scan, extended)) = windows_key(code) {
                let down = match sided_key(vk, scan, extended) {
                    Some(side) => state.keys[side as usize] & 0x80 != 0,
                    None => state.keys[vk as usize] & 0x80 != 0,
                };
                if down {
                    keys[dik(scan, extended) as usize] = 0x80;
                }
            }
        }
        keys
    };
    let device = Arc::new(Mutex::new(Device {
        mouse,
        acquired: false,
        foreground: false,
        format: None,
        buffer_size: 0,
        buffer: VecDeque::new(),
        overflow: false,
        keys,
        buttons: [0; 8],
        moved: [0; 3],
        totals: [0; 3],
        absolute: false,
        event: 0,
    }));
    DEVICES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Arc::downgrade(&device));
    let object = Box::new(DirectInputDevice {
        vtable: &DEVICE_VTABLE,
        references: AtomicU32::new(1),
        wide: unsafe { (*this).wide },
        device,
    });
    unsafe { *out = Box::into_raw(object).cast() };
    DI_OK
}

const DI8DEVTYPE_MOUSE: u32 = 0x12;
const DI8DEVTYPE_KEYBOARD: u32 = 0x13;

/// Fills a DIDEVICEINSTANCE for the mouse or the keyboard.
unsafe fn fill_device_instance(out: *mut u8, mouse: bool, wide: bool) -> i32 {
    if out.is_null() {
        return DIERR_INVALIDPARAM;
    }
    let unit = if wide { 2 } else { 1 };
    unsafe {
        let size = ptr::read_unaligned(out.cast::<u32>()) as usize;
        if size < 40 + 520 * unit {
            return DIERR_INVALIDPARAM;
        }
        ptr::write_bytes(out.add(4), 0, size - 4);
        let guid = if mouse {
            GUID_SYS_MOUSE
        } else {
            GUID_SYS_KEYBOARD
        };
        ptr::write_unaligned(out.add(4).cast::<Guid>(), guid);
        ptr::write_unaligned(out.add(20).cast::<Guid>(), guid);
        // Mice are DI8DEVTYPEMOUSE_UNKNOWN, keyboards DI8DEVTYPEKEYBOARD_PCENH.
        let kind = if mouse {
            DI8DEVTYPE_MOUSE | 1 << 8
        } else {
            DI8DEVTYPE_KEYBOARD | 4 << 8
        };
        ptr::write_unaligned(out.add(36).cast::<u32>(), kind);
        let name = if mouse { "Mouse" } else { "Keyboard" };
        write_text(name, out.add(40).cast(), 260, wide);
        write_text(name, out.add(40 + 260 * unit).cast(), 260, wide);
        let tail = 40 + 520 * unit + 16;
        if size >= tail + 4 {
            // HID's generic desktop page: mouse 2, keyboard 6.
            ptr::write_unaligned(out.add(tail).cast::<u16>(), 1);
            ptr::write_unaligned(out.add(tail + 2).cast::<u16>(), if mouse { 2 } else { 6 });
        }
    }
    DI_OK
}

type EnumDevicesCallback = unsafe extern "win64" fn(*const u8, usize) -> i32;

unsafe extern "win64" fn di_enum_devices(
    this: *mut DirectInput,
    kind: u32,
    callback: Option<EnumDevicesCallback>,
    reference: usize,
    flags: u32,
) -> i32 {
    let Some(callback) = callback else {
        return DIERR_INVALIDPARAM;
    };
    let wide = unsafe { (*this).wide };
    // DIEDFL_FORCEFEEDBACK: neither has force feedback.
    if flags & 0x100 != 0 {
        return DI_OK;
    }
    for mouse in [true, false] {
        let wanted = match kind & 0xFF {
            0 | 1 => true,
            2 | DI8DEVTYPE_MOUSE => mouse,
            3 | DI8DEVTYPE_KEYBOARD => !mouse,
            _ => false,
        };
        if !wanted {
            continue;
        }
        let mut instance = vec![0_u8; 1100];
        let size: u32 = if wide { 1100 } else { 580 };
        instance[..4].copy_from_slice(&size.to_le_bytes());
        unsafe {
            fill_device_instance(instance.as_mut_ptr(), mouse, wide);
            // DIENUM_STOP.
            if callback(instance.as_ptr(), reference) == 0 {
                break;
            }
        }
    }
    DI_OK
}

unsafe extern "win64" fn di_get_device_status(_this: *mut DirectInput, guid: *const Guid) -> i32 {
    if system_device(unsafe { read_guid(guid) }).is_some() {
        DI_OK
    } else {
        DIERR_DEVICENOTREG
    }
}

unsafe extern "win64" fn di_find_device() -> i32 {
    DIERR_DEVICENOTREG
}

static DEVICE_VTABLE: Vtable<32> = Vtable([
    device_query_interface as *const (),
    device_add_ref as *const (),
    device_release as *const (),
    device_get_capabilities as *const (),
    device_enum_objects as *const (),
    device_get_property as *const (),
    device_set_property as *const (),
    device_acquire as *const (),
    device_unacquire as *const (),
    device_get_state as *const (),
    device_get_data as *const (),
    device_set_data_format as *const (),
    device_set_event_notification as *const (),
    device_set_cooperative_level as *const (),
    device_get_object_info as *const (),
    device_get_info as *const (),
    com_ok as *const (),
    com_ok as *const (),
    com_not_implemented as *const (),
    com_ok as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    com_ok as *const (),
    com_not_implemented as *const (),
    device_poll as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
]);

unsafe fn device_of(this: *mut DirectInputDevice) -> MutexGuard<'static, Device> {
    // SAFETY: the device lives as long as its COM object.
    let device: &'static SharedDevice = unsafe { &(*this).device };
    device.lock().unwrap_or_else(PoisonError::into_inner)
}

unsafe extern "win64" fn device_query_interface(
    this: *mut DirectInputDevice,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    let known = matches!(
        unsafe { read_guid(iid) },
        Some(IID_IUNKNOWN | IID_IDIRECTINPUTDEVICE8A | IID_IDIRECTINPUTDEVICE8W)
    );
    unsafe {
        if known {
            device_add_ref(this);
            *out = this.cast();
            S_OK
        } else {
            *out = ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "win64" fn device_add_ref(this: *mut DirectInputDevice) -> u32 {
    unsafe { (*this).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "win64" fn device_release(this: *mut DirectInputDevice) -> u32 {
    let left = unsafe { (*this).references.fetch_sub(1, Ordering::AcqRel) } - 1;
    if left == 0 {
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

unsafe extern "win64" fn device_get_capabilities(
    this: *mut DirectInputDevice,
    caps: *mut u32,
) -> i32 {
    if caps.is_null() {
        return DIERR_INVALIDPARAM;
    }
    let mouse = unsafe { device_of(this) }.mouse;
    unsafe {
        let size = (*caps as usize / 4).min(11);
        let values = [
            *caps,
            // DIDC_ATTACHED.
            1,
            if mouse {
                DI8DEVTYPE_MOUSE | 1 << 8
            } else {
                DI8DEVTYPE_KEYBOARD | 4 << 8
            },
            if mouse { 3 } else { 0 },
            if mouse { 8 } else { 128 },
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        ptr::copy_nonoverlapping(values.as_ptr(), caps, size);
    }
    DI_OK
}

/// The objects a device has, with their default offsets and types.
fn device_objects(mouse: bool) -> Vec<(Object, Guid, u32, u32, String)> {
    if mouse {
        let axes = [
            (GUID_X_AXIS, "X-axis"),
            (GUID_Y_AXIS, "Y-axis"),
            (GUID_Z_AXIS, "Wheel"),
        ];
        let mut objects: Vec<_> = axes
            .iter()
            .enumerate()
            .map(|(index, &(guid, name))| {
                (
                    Object::Axis(index as u8),
                    guid,
                    index as u32 * 4,
                    DIDFT_RELAXIS | (index as u32) << 8,
                    name.to_owned(),
                )
            })
            .collect();
        for button in 0..8_u32 {
            objects.push((
                Object::Button(button as u8),
                GUID_BUTTON,
                12 + button,
                DIDFT_PSHBUTTON | button << 8,
                format!("Button {button}"),
            ));
        }
        objects
    } else {
        (0..0x80_u16)
            .filter_map(windows_key)
            .map(|(_, scan, extended)| dik(scan, extended))
            .collect::<std::collections::BTreeSet<u8>>()
            .into_iter()
            .map(|key| {
                (
                    Object::Key(key),
                    GUID_KEY,
                    key as u32,
                    DIDFT_PSHBUTTON | (key as u32) << 8,
                    format!("Key {key:#04x}"),
                )
            })
            .collect()
    }
}

type EnumObjectsCallback = unsafe extern "win64" fn(*const u8, usize) -> i32;

unsafe extern "win64" fn device_enum_objects(
    this: *mut DirectInputDevice,
    callback: Option<EnumObjectsCallback>,
    reference: usize,
    flags: u32,
) -> i32 {
    let Some(callback) = callback else {
        return DIERR_INVALIDPARAM;
    };
    let wide = unsafe { (*this).wide };
    let (mouse, offsets): (bool, Vec<(Object, u32)>) = {
        let device = unsafe { device_of(this) };
        (
            device.mouse,
            device
                .format
                .as_ref()
                .map(|format| format.objects.clone())
                .unwrap_or_default(),
        )
    };
    let size = if wide { 576 } else { 316 };
    for (object, guid, default_offset, kind, name) in device_objects(mouse) {
        // DIDFT_ALL, or the types asked for.
        if flags & 0xFF != 0 && kind & flags & 0xFF == 0 {
            continue;
        }
        let offset = offsets
            .iter()
            .find(|(found, _)| *found == object)
            .map_or(default_offset, |&(_, offset)| offset);
        let mut instance = vec![0_u8; size];
        instance[..4].copy_from_slice(&(size as u32).to_le_bytes());
        instance[4..20].copy_from_slice(&guid);
        instance[20..24].copy_from_slice(&offset.to_le_bytes());
        instance[24..28].copy_from_slice(&kind.to_le_bytes());
        unsafe {
            write_text(&name, instance.as_mut_ptr().add(32).cast(), 260, wide);
            if callback(instance.as_ptr(), reference) == 0 {
                break;
            }
        }
    }
    DI_OK
}

// DIPROP_BUFFERSIZE, DIPROP_AXISMODE, DIPROP_GRANULARITY, DIPROP_RANGE,
// DIPROP_PRODUCTNAME, DIPROP_INSTANCENAME.
const DIPROP_BUFFERSIZE: usize = 1;
const DIPROP_AXISMODE: usize = 2;
const DIPROP_GRANULARITY: usize = 3;
const DIPROP_RANGE: usize = 4;
const DIPROP_PRODUCTNAME: usize = 16;
const DIPROP_INSTANCENAME: usize = 17;

unsafe extern "win64" fn device_get_property(
    this: *mut DirectInputDevice,
    property: usize,
    header: *mut u8,
) -> i32 {
    if header.is_null() {
        return DIERR_INVALIDPARAM;
    }
    let device = unsafe { device_of(this) };
    unsafe {
        let data = header.add(16);
        match property {
            DIPROP_BUFFERSIZE => {
                ptr::write_unaligned(data.cast::<u32>(), device.buffer_size as u32)
            }
            DIPROP_AXISMODE if device.mouse => {
                ptr::write_unaligned(data.cast::<u32>(), (!device.absolute) as u32)
            }
            DIPROP_GRANULARITY if device.mouse => {
                let object = ptr::read_unaligned(header.add(8).cast::<u32>());
                let wheel = device
                    .format
                    .as_ref()
                    .and_then(|format| format.offset(Object::Axis(2)))
                    == Some(object);
                ptr::write_unaligned(data.cast::<u32>(), if wheel { 120 } else { 1 });
            }
            DIPROP_PRODUCTNAME | DIPROP_INSTANCENAME => {
                write_w(
                    if device.mouse { "Mouse" } else { "Keyboard" },
                    data.cast(),
                    260,
                );
            }
            DIPROP_RANGE => return DIERR_UNSUPPORTED,
            _ => return DIERR_UNSUPPORTED,
        }
    }
    DI_OK
}

unsafe extern "win64" fn device_set_property(
    this: *mut DirectInputDevice,
    property: usize,
    header: *const u8,
) -> i32 {
    if header.is_null() {
        return DIERR_INVALIDPARAM;
    }
    let mut device = unsafe { device_of(this) };
    let value = unsafe { ptr::read_unaligned(header.add(16).cast::<u32>()) };
    match property {
        DIPROP_BUFFERSIZE => {
            if device.acquired {
                return DIERR_ACQUIRED;
            }
            device.buffer_size = value as usize;
            device.buffer.truncate(value as usize);
        }
        DIPROP_AXISMODE => device.absolute = value == 0,
        _ => return DI_NOEFFECT,
    }
    DI_OK
}

/// Whether a foreground device can't be used now.
fn in_background() -> bool {
    !state().app_active
}

unsafe extern "win64" fn device_acquire(this: *mut DirectInputDevice) -> i32 {
    let mut device = unsafe { device_of(this) };
    if device.format.is_none() {
        return DIERR_INVALIDPARAM;
    }
    if device.foreground && in_background() {
        return DIERR_OTHERAPPHASPRIO;
    }
    if device.acquired {
        return DI_NOEFFECT;
    }
    device.acquired = true;
    device.moved = [0; 3];
    DI_OK
}

unsafe extern "win64" fn device_unacquire(this: *mut DirectInputDevice) -> i32 {
    let mut device = unsafe { device_of(this) };
    if !mem::replace(&mut device.acquired, false) {
        return DI_NOEFFECT;
    }
    DI_OK
}

/// Whether the game can read a device now.
fn readable(device: &mut Device) -> Result<(), i32> {
    if !device.acquired {
        return Err(DIERR_NOTACQUIRED);
    }
    if device.foreground && in_background() {
        device.acquired = false;
        return Err(DIERR_INPUTLOST);
    }
    Ok(())
}

unsafe extern "win64" fn device_get_state(
    this: *mut DirectInputDevice,
    size: u32,
    data: *mut u8,
) -> i32 {
    if data.is_null() {
        return DIERR_INVALIDPARAM;
    }
    let mut device = unsafe { device_of(this) };
    if let Err(error) = readable(&mut device) {
        return error;
    }
    let device = &mut *device;
    let Some(format) = &device.format else {
        return DIERR_INVALIDPARAM;
    };
    if size as usize != format.size {
        return DIERR_INVALIDPARAM;
    }
    unsafe {
        ptr::write_bytes(data, 0, size as usize);
        for &(object, offset) in &format.objects {
            let at = data.add(offset as usize);
            match object {
                Object::Axis(axis) => {
                    let value = if device.absolute {
                        device.totals[axis as usize]
                    } else {
                        device.moved[axis as usize]
                    };
                    if offset as usize + 4 <= size as usize {
                        ptr::write_unaligned(at.cast::<i32>(), value);
                    }
                }
                Object::Button(button) if (offset as usize) < size as usize => {
                    *at = device.buttons[button as usize]
                }
                Object::Key(key) if (offset as usize) < size as usize => {
                    *at = device.keys[key as usize]
                }
                _ => {}
            }
        }
    }
    device.moved = [0; 3];
    DI_OK
}

unsafe extern "win64" fn device_get_data(
    this: *mut DirectInputDevice,
    object_size: u32,
    data: *mut u8,
    count: *mut u32,
    flags: u32,
) -> i32 {
    if count.is_null() || object_size < 16 {
        return DIERR_INVALIDPARAM;
    }
    let mut device = unsafe { device_of(this) };
    if let Err(error) = readable(&mut device) {
        return error;
    }
    if device.buffer_size == 0 {
        return DIERR_NOTACQUIRED;
    }
    let peek = flags & 1 != 0;
    let wanted = unsafe { *count } as usize;
    let available = device.buffer.len().min(wanted);
    if !data.is_null() {
        for (index, event) in device.buffer.iter().take(available).enumerate() {
            unsafe {
                let at = data.add(index * object_size as usize);
                ptr::write_bytes(at, 0, object_size as usize);
                ptr::copy_nonoverlapping(event.as_ptr().cast::<u8>(), at, 16);
            }
        }
    }
    if !peek {
        device.buffer.drain(..available);
    }
    unsafe { *count = available as u32 };
    if mem::replace(&mut device.overflow, false) {
        DI_BUFFEROVERFLOW
    } else {
        DI_OK
    }
}

unsafe extern "win64" fn device_set_data_format(
    this: *mut DirectInputDevice,
    format: *const u8,
) -> i32 {
    let mut device = unsafe { device_of(this) };
    if device.acquired {
        return DIERR_ACQUIRED;
    }
    match unsafe { parse_format(format, device.mouse) } {
        Some(format) => {
            device.format = Some(format);
            DI_OK
        }
        None => DIERR_INVALIDPARAM,
    }
}

unsafe extern "win64" fn device_set_event_notification(
    this: *mut DirectInputDevice,
    event: usize,
) -> i32 {
    let mut device = unsafe { device_of(this) };
    if device.acquired {
        return DIERR_ACQUIRED;
    }
    device.event = event;
    DI_OK
}

unsafe extern "win64" fn device_set_cooperative_level(
    this: *mut DirectInputDevice,
    _hwnd: usize,
    flags: u32,
) -> i32 {
    // DISCL_BACKGROUND or DISCL_FOREGROUND, and one of DISCL_EXCLUSIVE and
    // DISCL_NONEXCLUSIVE.
    let foreground = flags & 4 != 0;
    if foreground == (flags & 8 != 0) || (flags & 1 != 0) == (flags & 2 != 0) {
        return DIERR_INVALIDPARAM;
    }
    unsafe { device_of(this) }.foreground = foreground;
    DI_OK
}

unsafe extern "win64" fn device_get_object_info() -> i32 {
    DIERR_OBJECTNOTFOUND
}

unsafe extern "win64" fn device_get_info(this: *mut DirectInputDevice, out: *mut u8) -> i32 {
    let mouse = unsafe { device_of(this) }.mouse;
    unsafe { fill_device_instance(out, mouse, (*this).wide) }
}

unsafe extern "win64" fn device_poll(this: *mut DirectInputDevice) -> i32 {
    let mut device = unsafe { device_of(this) };
    match readable(&mut device) {
        Ok(()) => DI_NOEFFECT,
        Err(error) => error,
    }
}

// ---- xinput: controllers ----

/// XINPUT_GAMEPAD.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gamepad {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub thumb_lx: i16,
    pub thumb_ly: i16,
    pub thumb_rx: i16,
    pub thumb_ry: i16,
}

/// XINPUT_STATE.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XInputState {
    pub packet: u32,
    pub gamepad: Gamepad,
}

pub const XINPUT_GAMEPAD_DPAD_UP: u16 = 0x0001;
pub const XINPUT_GAMEPAD_DPAD_DOWN: u16 = 0x0002;
pub const XINPUT_GAMEPAD_DPAD_LEFT: u16 = 0x0004;
pub const XINPUT_GAMEPAD_DPAD_RIGHT: u16 = 0x0008;
pub const XINPUT_GAMEPAD_START: u16 = 0x0010;
pub const XINPUT_GAMEPAD_BACK: u16 = 0x0020;
pub const XINPUT_GAMEPAD_LEFT_THUMB: u16 = 0x0040;
pub const XINPUT_GAMEPAD_RIGHT_THUMB: u16 = 0x0080;
pub const XINPUT_GAMEPAD_LEFT_SHOULDER: u16 = 0x0100;
pub const XINPUT_GAMEPAD_RIGHT_SHOULDER: u16 = 0x0200;
pub const XINPUT_GAMEPAD_GUIDE: u16 = 0x0400;
pub const XINPUT_GAMEPAD_A: u16 = 0x1000;
pub const XINPUT_GAMEPAD_B: u16 = 0x2000;
pub const XINPUT_GAMEPAD_X: u16 = 0x4000;
pub const XINPUT_GAMEPAD_Y: u16 = 0x8000;

#[derive(Default)]
struct Rumble {
    engine: usize,
    player: usize,
    level: u16,
}

#[derive(Default)]
struct Pads {
    /// The GCController in each of XInput's four slots, retained, or 0.
    slots: [usize; 4],
    last: [Gamepad; 4],
    packets: [u32; 4],
    checked: Option<Instant>,
    rumble: [Rumble; 4],
    disabled: bool,
}

static PADS: LazyLock<Mutex<Pads>> = LazyLock::new(Mutex::default);

fn pads() -> MutexGuard<'static, Pads> {
    PADS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Gives newly connected controllers a slot, and frees disconnected ones'.
fn refresh_pads(pads: &mut Pads) {
    if pads
        .checked
        .is_some_and(|checked| checked.elapsed() < Duration::from_millis(500))
    {
        return;
    }
    pads.checked = Some(Instant::now());
    autoreleasepool(|| unsafe {
        let list = send!(class("GCController"), "controllers");
        let count = if list.is_null() {
            0
        } else {
            send!(list, "count"; usize)
        };
        let connected: Vec<usize> = (0..count)
            .map(|index| send!(list, "objectAtIndex:", index => usize) as usize)
            .collect();
        for slot in 0..4 {
            let controller = pads.slots[slot];
            if controller != 0 && !connected.contains(&controller) {
                // The engine belongs to this controller, so the next one in
                // the slot makes its own.
                forget_rumble(&mut pads.rumble[slot]);
                send!(controller as Id, "release"; ());
                pads.slots[slot] = 0;
            }
        }
        for controller in connected {
            if pads.slots.contains(&controller)
                || send!(controller as Id, "extendedGamepad").is_null()
            {
                continue;
            }
            if let Some(slot) = pads.slots.iter().position(|&slot| slot == 0) {
                send!(controller as Id, "retain"; Id);
                pads.slots[slot] = controller;
                send!(controller as Id, "setPlayerIndex:", slot as isize => isize; ());
            }
        }
    });
}

unsafe fn pressed(button: Id) -> bool {
    !button.is_null() && unsafe { send!(button, "isPressed"; bool) }
}

unsafe fn axis(stick: Id, name: &str) -> i16 {
    if stick.is_null() {
        return 0;
    }
    let value = unsafe { send!(send!(stick, name), "value"; f32) };
    (value.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

unsafe fn trigger(button: Id) -> u8 {
    if button.is_null() {
        return 0;
    }
    (unsafe { send!(button, "value"; f32) }.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Reads a controller as an Xbox controller.
unsafe fn read_gamepad(controller: Id) -> Gamepad {
    autoreleasepool(|| unsafe {
        let pad = send!(controller, "extendedGamepad");
        if pad.is_null() {
            return Gamepad::default();
        }
        let dpad = send!(pad, "dpad");
        let mut buttons = 0;
        let button = |name: &str| send!(pad, name);
        for (input, flag) in [
            (send!(dpad, "up"), XINPUT_GAMEPAD_DPAD_UP),
            (send!(dpad, "down"), XINPUT_GAMEPAD_DPAD_DOWN),
            (send!(dpad, "left"), XINPUT_GAMEPAD_DPAD_LEFT),
            (send!(dpad, "right"), XINPUT_GAMEPAD_DPAD_RIGHT),
            (button("buttonMenu"), XINPUT_GAMEPAD_START),
            (button("buttonOptions"), XINPUT_GAMEPAD_BACK),
            (button("leftThumbstickButton"), XINPUT_GAMEPAD_LEFT_THUMB),
            (button("rightThumbstickButton"), XINPUT_GAMEPAD_RIGHT_THUMB),
            (button("leftShoulder"), XINPUT_GAMEPAD_LEFT_SHOULDER),
            (button("rightShoulder"), XINPUT_GAMEPAD_RIGHT_SHOULDER),
            (button("buttonHome"), XINPUT_GAMEPAD_GUIDE),
            (button("buttonA"), XINPUT_GAMEPAD_A),
            (button("buttonB"), XINPUT_GAMEPAD_B),
            (button("buttonX"), XINPUT_GAMEPAD_X),
            (button("buttonY"), XINPUT_GAMEPAD_Y),
        ] {
            if pressed(input) {
                buttons |= flag;
            }
        }
        let left = send!(pad, "leftThumbstick");
        let right = send!(pad, "rightThumbstick");
        Gamepad {
            buttons,
            left_trigger: trigger(send!(pad, "leftTrigger")),
            right_trigger: trigger(send!(pad, "rightTrigger")),
            thumb_lx: axis(left, "xAxis"),
            thumb_ly: axis(left, "yAxis"),
            thumb_rx: axis(right, "xAxis"),
            thumb_ry: axis(right, "yAxis"),
        }
    })
}

/// A slot's controller state, or `None` if no controller is in it.
fn gamepad(slot: u32) -> Option<(u32, Gamepad)> {
    if slot >= 4 {
        return None;
    }
    let slot = slot as usize;
    let mut pads = pads();
    refresh_pads(&mut pads);
    let controller = pads.slots[slot];
    if controller == 0 {
        return None;
    }
    let state = if pads.disabled {
        Gamepad::default()
    } else {
        unsafe { read_gamepad(controller as Id) }
    };
    if state != pads.last[slot] {
        pads.last[slot] = state;
        pads.packets[slot] = pads.packets[slot].wrapping_add(1);
    }
    Some((pads.packets[slot], state))
}

unsafe extern "win64" fn XInputGetState(slot: u32, out: *mut XInputState) -> u32 {
    unsafe { get_state(slot, out, false) }
}

unsafe extern "win64" fn XInputGetStateEx(slot: u32, out: *mut XInputState) -> u32 {
    unsafe { get_state(slot, out, true) }
}

unsafe fn get_state(slot: u32, out: *mut XInputState, guide: bool) -> u32 {
    if out.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    match gamepad(slot) {
        Some((packet, mut gamepad)) => {
            if !guide {
                gamepad.buttons &= !XINPUT_GAMEPAD_GUIDE;
            }
            unsafe { *out = XInputState { packet, gamepad } };
            0
        }
        None => ERROR_DEVICE_NOT_CONNECTED,
    }
}

fn stop_rumble(rumble: &mut Rumble) {
    if rumble.player != 0 {
        unsafe {
            let player = rumble.player as Id;
            send!(player, "stopAtTime:error:", 0.0_f64 => f64, ptr::null_mut::<Id>() => *mut Id; bool);
            send!(player, "release"; ());
        }
        rumble.player = 0;
    }
    rumble.level = 0;
}

/// Stops a controller's rumble and lets go of its haptic engine.
fn forget_rumble(rumble: &mut Rumble) {
    stop_rumble(rumble);
    if rumble.engine != 0 {
        unsafe {
            let engine = rumble.engine as Id;
            send!(engine, "stopWithCompletionHandler:", ptr::null_mut::<c_void>() => Id; ());
            send!(engine, "release"; ());
        }
        rumble.engine = 0;
    }
}

/// Starts or changes a controller's rumble, through Core Haptics.
unsafe fn rumble(controller: Id, rumble: &mut Rumble, level: u16) {
    // Small changes aren't worth a new haptic pattern.
    let level = level >> 12;
    if level == rumble.level {
        return;
    }
    stop_rumble(rumble);
    if level == 0 {
        return;
    }
    autoreleasepool(|| unsafe {
        if rumble.engine == 0 {
            if !send!(controller, "respondsToSelector:", selector("haptics") => Id; bool) {
                return;
            }
            let haptics = send!(controller, "haptics");
            if haptics.is_null() {
                return;
            }
            let engine =
                send!(haptics, "createEngineWithLocality:", GCHapticsLocalityDefault => Id);
            if engine.is_null() {
                return;
            }
            send!(engine, "retain"; Id);
            send!(engine, "startAndReturnError:", ptr::null_mut::<Id>() => *mut Id; bool);
            rumble.engine = engine as usize;
        }
        let intensity = level as f32 / 15.0;
        let parameter = send!(send!(class("CHHapticEventParameter"), "alloc"),
            "initWithParameterID:value:", CHHapticEventParameterIDHapticIntensity => Id, intensity => f32);
        let parameters = send!(class("NSArray"), "arrayWithObject:", parameter => Id);
        let event = send!(send!(class("CHHapticEvent"), "alloc"),
            "initWithEventType:parameters:relativeTime:duration:",
            CHHapticEventTypeHapticContinuous => Id, parameters => Id, 0.0_f64 => f64,
            GCHapticDurationInfinite as f64 => f64);
        let events = send!(class("NSArray"), "arrayWithObject:", event => Id);
        let pattern = send!(send!(class("CHHapticPattern"), "alloc"),
            "initWithEvents:parameters:error:", events => Id, send!(class("NSArray"), "array") => Id,
            ptr::null_mut::<Id>() => *mut Id);
        send!(parameter, "release"; ());
        send!(event, "release"; ());
        if pattern.is_null() {
            return;
        }
        let player = send!(rumble.engine as Id, "createPlayerWithPattern:error:", pattern => Id, ptr::null_mut::<Id>() => *mut Id);
        send!(pattern, "release"; ());
        if player.is_null() {
            return;
        }
        send!(player, "retain"; Id);
        send!(player, "startAtTime:error:", 0.0_f64 => f64, ptr::null_mut::<Id>() => *mut Id; bool);
        rumble.player = player as usize;
        rumble.level = level;
    });
}

unsafe extern "win64" fn XInputSetState(slot: u32, vibration: *const [u16; 2]) -> u32 {
    if slot >= 4 || vibration.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    let [left, right] = unsafe { *vibration };
    let mut pads = pads();
    refresh_pads(&mut pads);
    let controller = pads.slots[slot as usize];
    if controller == 0 {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    let level = if pads.disabled { 0 } else { left.max(right) };
    unsafe { rumble(controller as Id, &mut pads.rumble[slot as usize], level) };
    0
}

unsafe extern "win64" fn XInputGetCapabilities(slot: u32, _flags: u32, caps: *mut u8) -> u32 {
    if caps.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    if gamepad(slot).is_none() {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    // XINPUT_DEVTYPE_GAMEPAD, XINPUT_DEVSUBTYPE_GAMEPAD, then everything a
    // gamepad has, and both motors.
    let full = Gamepad {
        buttons: 0xF3FF,
        left_trigger: 0xFF,
        right_trigger: 0xFF,
        thumb_lx: -64,
        thumb_ly: -64,
        thumb_rx: -64,
        thumb_ry: -64,
    };
    unsafe {
        *caps = 1;
        *caps.add(1) = 1;
        ptr::write_unaligned(caps.add(2).cast::<u16>(), 0);
        ptr::write_unaligned(caps.add(4).cast::<Gamepad>(), full);
        ptr::write_unaligned(caps.add(16).cast::<[u16; 2]>(), [0xFFFF, 0xFFFF]);
    }
    0
}

unsafe extern "win64" fn XInputEnable(enable: i32) {
    let mut pads = pads();
    pads.disabled = enable == 0;
    if pads.disabled {
        for rumble in &mut pads.rumble {
            stop_rumble(rumble);
        }
    }
}

unsafe extern "win64" fn XInputGetBatteryInformation(
    slot: u32,
    _kind: u8,
    info: *mut [u8; 2],
) -> u32 {
    if gamepad(slot).is_none() {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    // BATTERY_TYPE_NIMH, BATTERY_LEVEL_FULL: macOS doesn't say.
    unsafe { put(info, [3, 3]) };
    0
}

unsafe extern "win64" fn XInputGetKeystroke(slot: u32, _reserved: u32, _keystroke: *mut u8) -> u32 {
    if gamepad(slot & 3).is_none() {
        return ERROR_DEVICE_NOT_CONNECTED;
    }
    // ERROR_EMPTY.
    4306
}

// ---- winmm: timers and joysticks ----

/// Milliseconds since the Mac started, like Windows' timeGetTime.
pub unsafe extern "win64" fn timeGetTime() -> u32 {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let (numerator, denominator) = *TIMEBASE.get_or_init(|| {
        let mut info = [0, 0];
        unsafe { mach_timebase_info(&mut info) };
        (info[0].max(1) as u64, info[1].max(1) as u64)
    });
    let ticks = unsafe { mach_absolute_time() } as u128;
    (ticks * numerator as u128 / denominator as u128 / 1_000_000) as u32
}

unsafe extern "win64" fn timeBeginPeriod(period: u32) -> u32 {
    // TIMERR_NOCANDO for 0.
    if period == 0 { 97 } else { 0 }
}

unsafe extern "win64" fn timeEndPeriod(period: u32) -> u32 {
    if period == 0 { 97 } else { 0 }
}

unsafe extern "win64" fn timeGetDevCaps(caps: *mut [u32; 2], size: u32) -> u32 {
    if caps.is_null() || size < 8 {
        return 97;
    }
    unsafe { *caps = [1, 1_000_000] };
    0
}

unsafe extern "win64" fn timeGetSystemTime(time: *mut u8, size: u32) -> u32 {
    if time.is_null() || size < 8 {
        return 97;
    }
    unsafe {
        // TIME_MS.
        ptr::write_unaligned(time.cast::<u32>(), 1);
        ptr::write_unaligned(time.add(4).cast::<u32>(), timeGetTime());
    }
    0
}

const JOYERR_UNPLUGGED: u32 = 167;
const MMSYSERR_BADDEVICEID: u32 = 2;
const MMSYSERR_INVALPARAM: u32 = 11;

unsafe extern "win64" fn joyGetNumDevs() -> u32 {
    16
}

unsafe extern "win64" fn joyGetDevCapsA(id: usize, caps: *mut u8, size: u32) -> u32 {
    unsafe { joy_caps(id, caps, size, false) }
}

unsafe extern "win64" fn joyGetDevCapsW(id: usize, caps: *mut u8, size: u32) -> u32 {
    unsafe { joy_caps(id, caps, size, true) }
}

/// Fills a JOYCAPS for an Xbox controller.
unsafe fn joy_caps(id: usize, caps: *mut u8, size: u32, wide: bool) -> u32 {
    if id >= 16 {
        return MMSYSERR_BADDEVICEID;
    }
    let unit = if wide { 2 } else { 1 };
    if caps.is_null() || (size as usize) < 4 + 32 * unit + 21 * 4 {
        return MMSYSERR_INVALPARAM;
    }
    if gamepad(id as u32).is_none() {
        return JOYERR_UNPLUGGED;
    }
    unsafe {
        ptr::write_bytes(caps, 0, size as usize);
        ptr::write_unaligned(caps.cast::<u16>(), 0x045E);
        ptr::write_unaligned(caps.add(2).cast::<u16>(), 0x028E);
        write_text("Controller", caps.add(4).cast(), 32, wide);
        let numbers = caps.add(4 + 32 * unit).cast::<u32>();
        // Ranges for X, Y, Z, then buttons and timing, then R, U, V, then
        // JOYCAPS_HASZ|HASR|HASU|HASPOV|POV4DIR and the counts.
        let values: [u32; 21] = [
            0,
            65535,
            0,
            65535,
            0,
            65535,
            10,
            10,
            1000,
            0,
            65535,
            0,
            65535,
            0,
            65535,
            0x1 | 0x2 | 0x4 | 0x10 | 0x20,
            6,
            5,
            32,
            0,
            0,
        ];
        for (index, value) in values.iter().enumerate().take(19) {
            ptr::write_unaligned(numbers.add(index), *value);
        }
    }
    0
}

/// A controller as an old joystick: axes, buttons and a hat.
fn joystick(id: usize) -> Result<([u32; 6], u32, u32), u32> {
    if id >= 16 {
        return Err(MMSYSERR_BADDEVICEID);
    }
    let (_, pad) = gamepad(id as u32).ok_or(JOYERR_UNPLUGGED)?;
    let unsigned = |value: i16| (value as i32 + 32768) as u32;
    let inverted = |value: i16| (32767 - value as i32) as u32;
    let triggers =
        (32767 + (pad.left_trigger as i32 - pad.right_trigger as i32) * 128).clamp(0, 65535) as u32;
    let axes = [
        unsigned(pad.thumb_lx),
        inverted(pad.thumb_ly),
        triggers,
        inverted(pad.thumb_ry),
        unsigned(pad.thumb_rx),
        32767,
    ];
    let mut buttons = 0;
    for (index, flag) in [
        XINPUT_GAMEPAD_A,
        XINPUT_GAMEPAD_B,
        XINPUT_GAMEPAD_X,
        XINPUT_GAMEPAD_Y,
        XINPUT_GAMEPAD_LEFT_SHOULDER,
        XINPUT_GAMEPAD_RIGHT_SHOULDER,
        XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_RIGHT_THUMB,
    ]
    .into_iter()
    .enumerate()
    {
        if pad.buttons & flag != 0 {
            buttons |= 1 << index;
        }
    }
    let dpad = pad.buttons & 0xF;
    let hat = match (dpad & 1 != 0, dpad & 2 != 0, dpad & 4 != 0, dpad & 8 != 0) {
        (true, _, _, true) => 4500,
        (_, true, _, true) => 13500,
        (_, true, true, _) => 22500,
        (true, _, true, _) => 31500,
        (true, ..) => 0,
        (_, _, _, true) => 9000,
        (_, true, ..) => 18000,
        (_, _, true, _) => 27000,
        _ => 0xFFFF,
    };
    Ok((axes, buttons, hat))
}

unsafe extern "win64" fn joyGetPos(id: usize, info: *mut [u32; 4]) -> u32 {
    match joystick(id) {
        Ok((axes, buttons, _)) => {
            unsafe { put(info, [axes[0], axes[1], axes[2], buttons & 0xF]) };
            0
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn joyGetPosEx(id: usize, info: *mut [u32; 13]) -> u32 {
    if info.is_null() {
        return MMSYSERR_INVALPARAM;
    }
    match joystick(id) {
        Ok((axes, buttons, hat)) => {
            let info = unsafe { &mut *info };
            info[2..8].copy_from_slice(&axes);
            info[8] = buttons;
            info[9] = buttons.count_ones();
            info[10] = hat;
            0
        }
        Err(error) => error,
    }
}

// ---- shell32: folders and opening things ----

/// The Windows user's profile folder. It's the one Proton uses, so saves
/// copied from a Proton or Wine game have the same place.
pub const PROFILE: &str = r"C:\users\steamuser";

/// A Windows folder by its CSIDL number, as a Windows path.
pub fn known_folder(csidl: u32) -> Option<String> {
    let profile = |path: &str| Some(format!(r"{PROFILE}\{path}"));
    let roaming = |path: &str| profile(&format!(r"AppData\Roaming\{path}"));
    match csidl & 0xFF {
        0x00 | 0x10 => profile("Desktop"),
        0x02 => roaming(r"Microsoft\Windows\Start Menu\Programs"),
        0x05 => profile("Documents"),
        0x06 => profile("Favorites"),
        0x07 => roaming(r"Microsoft\Windows\Start Menu\Programs\Startup"),
        0x08 => roaming(r"Microsoft\Windows\Recent"),
        0x0B => roaming(r"Microsoft\Windows\Start Menu"),
        0x0D => profile("Music"),
        0x0E => profile("Videos"),
        0x14 => Some(r"C:\windows\Fonts".into()),
        0x15 => roaming(r"Microsoft\Windows\Templates"),
        0x19 => Some(r"C:\users\Public\Desktop".into()),
        0x1A => profile(r"AppData\Roaming"),
        0x1C => profile(r"AppData\Local"),
        0x20 => profile(r"AppData\Local\Microsoft\Windows\INetCache"),
        0x21 => profile(r"AppData\Local\Microsoft\Windows\INetCookies"),
        0x22 => profile(r"AppData\Local\Microsoft\Windows\History"),
        0x23 => Some(r"C:\ProgramData".into()),
        0x24 => Some(r"C:\windows".into()),
        0x25 | 0x29 => Some(r"C:\windows\system32".into()),
        0x26 => Some(r"C:\Program Files".into()),
        0x27 => profile("Pictures"),
        0x28 => Some(PROFILE.into()),
        0x2A => Some(r"C:\Program Files (x86)".into()),
        0x2B => Some(r"C:\Program Files\Common Files".into()),
        0x2E => Some(r"C:\users\Public\Documents".into()),
        _ => None,
    }
}

/// A folder's Windows path, made if it's missing, as Windows has them all.
fn folder_path(csidl: u32) -> Option<String> {
    let path = known_folder(csidl)?;
    super::folder(&super::mac_path(&path));
    Some(path)
}

unsafe extern "win64" fn SHGetFolderPathW(
    _hwnd: usize,
    csidl: i32,
    _token: usize,
    _flags: u32,
    path: *mut u16,
) -> i32 {
    match folder_path(csidl as u32) {
        Some(found) => {
            unsafe { write_w(&found, path, 260) };
            S_OK
        }
        None => {
            log!("shell32: no folder {csidl:#x}");
            E_INVALIDARG
        }
    }
}

unsafe extern "win64" fn SHGetFolderPathA(
    _hwnd: usize,
    csidl: i32,
    _token: usize,
    _flags: u32,
    path: *mut u8,
) -> i32 {
    match folder_path(csidl as u32) {
        Some(found) => {
            unsafe { write_a(&found, path, 260) };
            S_OK
        }
        None => E_INVALIDARG,
    }
}

unsafe extern "win64" fn SHGetSpecialFolderPathW(
    hwnd: usize,
    path: *mut u16,
    csidl: i32,
    _create: i32,
) -> i32 {
    (unsafe { SHGetFolderPathW(hwnd, csidl, 0, 0, path) } == S_OK) as i32
}

unsafe extern "win64" fn SHGetSpecialFolderPathA(
    hwnd: usize,
    path: *mut u8,
    csidl: i32,
    _create: i32,
) -> i32 {
    (unsafe { SHGetFolderPathA(hwnd, csidl, 0, 0, path) } == S_OK) as i32
}

/// Opens a link or a document, like ShellExecute. Returns what
/// ShellExecute does: more than 32 if it worked.
fn shell_execute(file: &str, parameters: &str) -> usize {
    log!("shell32: open {file:?} {parameters:?}");
    if file.contains("://") || file.starts_with("mailto:") {
        return match crate::mac::open_url(file, None, false) {
            Ok(()) => 42,
            Err(error) => {
                log!("shell32: {error}");
                ERROR_FILE_NOT_FOUND as usize
            }
        };
    }
    let path = super::mac_path(file);
    let program = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if program || !path.exists() {
        // Windows programs can't start from here.
        return ERROR_FILE_NOT_FOUND as usize;
    }
    let url = autoreleasepool(|| unsafe {
        to_string(send!(crate::objc::file_url(&path), "absoluteString"))
    });
    match url.map(|url| crate::mac::open_url(&url, None, false)) {
        Some(Ok(())) => 42,
        _ => ERROR_FILE_NOT_FOUND as usize,
    }
}

unsafe extern "win64" fn ShellExecuteA(
    _hwnd: usize,
    _operation: *const u8,
    file: *const u8,
    parameters: *const u8,
    _directory: *const u8,
    _show: i32,
) -> usize {
    unsafe {
        shell_execute(
            &read_a(file).unwrap_or_default(),
            &read_a(parameters).unwrap_or_default(),
        )
    }
}

unsafe extern "win64" fn ShellExecuteW(
    _hwnd: usize,
    _operation: *const u16,
    file: *const u16,
    parameters: *const u16,
    _directory: *const u16,
    _show: i32,
) -> usize {
    unsafe {
        shell_execute(
            &read_w(file).unwrap_or_default(),
            &read_w(parameters).unwrap_or_default(),
        )
    }
}

unsafe extern "win64" fn ShellExecuteExA(info: *mut u8) -> i32 {
    unsafe { shell_execute_ex(info, false) }
}

unsafe extern "win64" fn ShellExecuteExW(info: *mut u8) -> i32 {
    unsafe { shell_execute_ex(info, true) }
}

/// Reads a SHELLEXECUTEINFO.
unsafe fn shell_execute_ex(info: *mut u8, wide: bool) -> i32 {
    if info.is_null() {
        set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    unsafe {
        let text = |offset: usize| {
            read_text(
                ptr::read_unaligned(info.add(offset).cast::<*const c_void>()),
                wide,
            )
            .unwrap_or_default()
        };
        let result = shell_execute(&text(24), &text(32));
        ptr::write_unaligned(info.add(56).cast::<usize>(), result);
        ptr::write_unaligned(info.add(104).cast::<usize>(), 0);
        if result > 32 {
            1
        } else {
            set_last_error(result as u32);
            0
        }
    }
}

/// The paths in a list that ends with two NULs.
unsafe fn path_list(list: *const u16) -> Vec<String> {
    let mut paths = Vec::new();
    let mut at = list;
    if at.is_null() {
        return paths;
    }
    unsafe {
        while *at != 0 {
            let path = read_w(at).unwrap_or_default();
            at = at.add(path.encode_utf16().count() + 1);
            paths.push(path);
        }
    }
    paths
}

/// The files a path names: one file, or "folder\*" for what's in it.
fn expand(path: &str) -> Vec<PathBuf> {
    let mac = super::mac_path(path);
    let name = mac
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if name == "*" || name == "*.*" {
        let Some(parent) = mac.parent() else {
            return Vec::new();
        };
        return std::fs::read_dir(parent)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
    }
    vec![mac]
}

fn copy_all(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    if from.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_all(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(from, to).map(|_| ())
    }
}

unsafe extern "win64" fn SHFileOperationW(operation: *mut u8) -> i32 {
    if operation.is_null() {
        return ERROR_INVALID_PARAMETER as i32;
    }
    unsafe {
        let function = ptr::read_unaligned(operation.add(8).cast::<u32>());
        let from = path_list(ptr::read_unaligned(operation.add(16).cast::<*const u16>()));
        let to = path_list(ptr::read_unaligned(operation.add(24).cast::<*const u16>()));
        ptr::write_unaligned(operation.add(36).cast::<i32>(), 0);
        let target = to.first().map(|to| super::mac_path(to));
        for path in from.iter().flat_map(|path| expand(path)) {
            let result = match (function, &target) {
                // FO_DELETE.
                (3, _) => {
                    if path.is_dir() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
                    }
                }
                // FO_MOVE, FO_COPY and FO_RENAME.
                (1 | 2 | 4, Some(target)) => {
                    let destination = if target.is_dir() && function != 4 {
                        target.join(path.file_name().unwrap_or_default())
                    } else {
                        target.clone()
                    };
                    if function == 2 {
                        copy_all(&path, &destination)
                    } else {
                        std::fs::rename(&path, &destination)
                    }
                }
                _ => return ERROR_INVALID_PARAMETER as i32,
            };
            if let Err(error) = result {
                log!("shell32: SHFileOperation on {path:?}: {error}");
                return error
                    .raw_os_error()
                    .map_or(ERROR_FILE_NOT_FOUND as i32, |_| ERROR_FILE_NOT_FOUND as i32);
            }
        }
    }
    0
}

unsafe extern "win64" fn CommandLineToArgvW(line: *const u16, count: *mut i32) -> *mut *mut u16 {
    let line = unsafe { read_w(line) }.unwrap_or_default();
    let arguments = split_command_line(&line);
    // One block, which LocalFree frees: the pointers, then the text.
    let texts: Vec<Vec<u16>> = arguments.iter().map(|argument| wide(argument)).collect();
    let pointers = (texts.len() + 1) * 8;
    let size = pointers + texts.iter().map(|text| text.len() * 2).sum::<usize>();
    let local_alloc = windows_function("kernel32.dll", "LocalAlloc");
    let block = match local_alloc {
        Some(address) => {
            let alloc: unsafe extern "win64" fn(u32, usize) -> *mut u8 =
                unsafe { mem::transmute(address) };
            unsafe { alloc(0x40, size) }
        }
        None => unsafe { calloc(1, size).cast::<u8>() },
    };
    if block.is_null() {
        return ptr::null_mut();
    }
    unsafe {
        let mut text_at = block.add(pointers).cast::<u16>();
        for (index, text) in texts.iter().enumerate() {
            *block.cast::<*mut u16>().add(index) = text_at;
            ptr::copy_nonoverlapping(text.as_ptr(), text_at, text.len());
            text_at = text_at.add(text.len());
        }
        *block.cast::<*mut u16>().add(texts.len()) = ptr::null_mut();
        put(count, texts.len() as i32);
    }
    block.cast()
}

/// Splits a Windows command line the way CommandLineToArgvW does.
pub fn split_command_line(line: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut backslashes = 0;
    for c in line.chars() {
        match c {
            '\\' => {
                backslashes += 1;
                started = true;
                continue;
            }
            '"' => {
                current.extend(std::iter::repeat_n('\\', backslashes / 2));
                if backslashes % 2 == 1 {
                    current.push('"');
                } else {
                    quoted = !quoted;
                }
                started = true;
            }
            ' ' | '\t' if !quoted => {
                current.extend(std::iter::repeat_n('\\', backslashes));
                if started {
                    arguments.push(mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.extend(std::iter::repeat_n('\\', backslashes));
                current.push(c);
                started = true;
            }
        }
        backslashes = 0;
    }
    current.extend(std::iter::repeat_n('\\', backslashes));
    if started {
        arguments.push(current);
    }
    arguments
}

// ---- shlwapi: per-user registry values ----

unsafe extern "win64" fn SHRegGetUSValueA(
    key: *const u8,
    value: *const u8,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
    ignore_user: i32,
    default: *const u8,
    default_size: u32,
) -> i32 {
    unsafe {
        reg_get_us_value(
            key.cast(),
            value.cast(),
            kind,
            data,
            size,
            ignore_user,
            default,
            default_size,
            false,
        )
    }
}

unsafe extern "win64" fn SHRegGetUSValueW(
    key: *const u16,
    value: *const u16,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
    ignore_user: i32,
    default: *const u8,
    default_size: u32,
) -> i32 {
    unsafe {
        reg_get_us_value(
            key.cast(),
            value.cast(),
            kind,
            data,
            size,
            ignore_user,
            default,
            default_size,
            true,
        )
    }
}

/// Reads a value from HKEY_CURRENT_USER, then HKEY_LOCAL_MACHINE, through
/// advapi32's own functions, or gives the default.
unsafe fn reg_get_us_value(
    key: *const c_void,
    value: *const c_void,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
    ignore_user: i32,
    default: *const u8,
    default_size: u32,
    wide: bool,
) -> i32 {
    let suffix = if wide { "W" } else { "A" };
    let functions = (
        windows_function("advapi32.dll", &format!("RegOpenKeyEx{suffix}")),
        windows_function("advapi32.dll", &format!("RegQueryValueEx{suffix}")),
        windows_function("advapi32.dll", "RegCloseKey"),
    );
    if let (Some(open), Some(query), Some(close)) = functions {
        type Open = unsafe extern "win64" fn(usize, *const c_void, u32, u32, *mut usize) -> i32;
        type Query = unsafe extern "win64" fn(
            usize,
            *const c_void,
            *mut u32,
            *mut u32,
            *mut u8,
            *mut u32,
        ) -> i32;
        type Close = unsafe extern "win64" fn(usize) -> i32;
        let (open, query, close): (Open, Query, Close) = unsafe {
            (
                mem::transmute::<usize, Open>(open),
                mem::transmute::<usize, Query>(query),
                mem::transmute::<usize, Close>(close),
            )
        };
        let roots: &[usize] = if ignore_user != 0 {
            &[0x8000_0002]
        } else {
            &[0x8000_0001, 0x8000_0002]
        };
        for &root in roots {
            let mut handle = 0;
            // KEY_QUERY_VALUE.
            if unsafe { open(root, key, 0, 1, &mut handle) } != 0 {
                continue;
            }
            let result = unsafe { query(handle, value, ptr::null_mut(), kind, data, size) };
            unsafe { close(handle) };
            if result == 0 || result == 234 {
                return result;
            }
        }
    }
    if !default.is_null() && default_size > 0 {
        unsafe {
            if !size.is_null() {
                let capacity = *size;
                *size = default_size;
                if data.is_null() {
                    return 0;
                }
                if capacity < default_size {
                    // ERROR_MORE_DATA.
                    return 234;
                }
            }
            if !data.is_null() {
                ptr::copy_nonoverlapping(default, data, default_size as usize);
            }
        }
        return 0;
    }
    ERROR_FILE_NOT_FOUND as i32
}

// ---- version: file versions ----

/// The version resource (VS_VERSIONINFO) in a Windows .exe or .dll.
pub fn version_resource(file: &[u8]) -> Option<&[u8]> {
    let image = Image {
        bytes: file,
        loaded: false,
    };
    image.resource(&ResourceId::Number(16), &ResourceId::First)
}

/// Finds a value in a VS_VERSIONINFO, by a path such as `\` or
/// `\StringFileInfo\040904b0\ProductVersion`. Returns where its value is,
/// its length as VerQueryValue gives it (characters for text, bytes
/// otherwise), and whether it's text.
pub fn version_value(block: &[u8], path: &str) -> Option<(usize, usize, bool)> {
    let read = |at: usize| {
        block
            .get(at..at + 2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]) as usize)
    };
    let align = |at: usize| (at + 3) & !3;
    // A node's length, value length, type, key, value and children.
    let node = |at: usize| -> Option<(usize, usize, bool, String, usize, usize)> {
        let length = read(at)?;
        let value_length = read(at + 2)?;
        let text = read(at + 4)? == 1;
        let mut key = Vec::new();
        let mut cursor = at + 6;
        loop {
            let unit = read(cursor)? as u16;
            cursor += 2;
            if unit == 0 {
                break;
            }
            key.push(unit);
        }
        let value = align(cursor);
        let value_bytes = if text { value_length * 2 } else { value_length };
        Some((
            length,
            value_length,
            text,
            String::from_utf16_lossy(&key),
            value,
            align(value + value_bytes),
        ))
    };
    let mut current = 0;
    for part in path.split('\\').filter(|part| !part.is_empty()) {
        let (length, _, _, _, _, children) = node(current)?;
        let end = (current + length).min(block.len());
        let mut child = children;
        let mut found = None;
        while child + 6 <= end {
            let (child_length, _, _, key, _, _) = node(child)?;
            if child_length == 0 {
                break;
            }
            if key.eq_ignore_ascii_case(part) {
                found = Some(child);
                break;
            }
            child = align(child + child_length);
        }
        current = found?;
    }
    let (_, value_length, text, _, value, _) = node(current)?;
    Some((value, value_length, text))
}

/// A file's version resource, from a module the game loaded or from disk.
fn version_file(name: &str) -> Option<Vec<u8>> {
    let path = super::loader::module_handle(Some(name))
        .and_then(super::loader::module_path)
        .unwrap_or_else(|| super::mac_path(name));
    let file = std::fs::read(path).ok()?;
    version_resource(&file).map(<[u8]>::to_vec)
}

unsafe extern "win64" fn GetFileVersionInfoSizeA(name: *const u8, handle: *mut u32) -> u32 {
    unsafe { version_size(read_a(name), handle) }
}

unsafe extern "win64" fn GetFileVersionInfoSizeW(name: *const u16, handle: *mut u32) -> u32 {
    unsafe { version_size(read_w(name), handle) }
}

unsafe fn version_size(name: Option<String>, handle: *mut u32) -> u32 {
    unsafe { put(handle, 0) };
    match name.as_deref().and_then(version_file) {
        // Room for the resource, and for VerQueryValueA's copies of text.
        Some(resource) => resource.len() as u32 * 2,
        None => {
            set_last_error(ERROR_RESOURCE_TYPE_NOT_FOUND);
            0
        }
    }
}

unsafe extern "win64" fn GetFileVersionInfoA(
    name: *const u8,
    _handle: u32,
    size: u32,
    data: *mut u8,
) -> i32 {
    unsafe { version_info(read_a(name), size, data) }
}

unsafe extern "win64" fn GetFileVersionInfoW(
    name: *const u16,
    _handle: u32,
    size: u32,
    data: *mut u8,
) -> i32 {
    unsafe { version_info(read_w(name), size, data) }
}

unsafe fn version_info(name: Option<String>, size: u32, data: *mut u8) -> i32 {
    let Some(resource) = name.as_deref().and_then(version_file) else {
        set_last_error(ERROR_RESOURCE_TYPE_NOT_FOUND);
        return 0;
    };
    if data.is_null() {
        return 0;
    }
    unsafe {
        ptr::write_bytes(data, 0, size as usize);
        ptr::copy_nonoverlapping(resource.as_ptr(), data, resource.len().min(size as usize));
    }
    1
}

unsafe extern "win64" fn VerQueryValueW(
    block: *const u8,
    path: *const u16,
    value: *mut *const u8,
    length: *mut u32,
) -> i32 {
    unsafe { ver_query_value(block, read_w(path), value, length, false) }
}

unsafe extern "win64" fn VerQueryValueA(
    block: *const u8,
    path: *const u8,
    value: *mut *const u8,
    length: *mut u32,
) -> i32 {
    unsafe { ver_query_value(block, read_a(path), value, length, true) }
}

unsafe fn ver_query_value(
    block: *const u8,
    path: Option<String>,
    value: *mut *const u8,
    length: *mut u32,
    ansi: bool,
) -> i32 {
    if block.is_null() {
        return 0;
    }
    let size = unsafe { ptr::read_unaligned(block.cast::<u16>()) } as usize;
    let bytes = unsafe { slice::from_raw_parts(block, size) };
    let Some((at, count, text)) = version_value(bytes, &path.unwrap_or_default()) else {
        unsafe {
            put(value, ptr::null());
            put(length, 0);
        }
        return 0;
    };
    unsafe {
        if text && ansi {
            // The text as ANSI goes in the room after the resource.
            let units: Vec<u16> = bytes[at..]
                .as_chunks::<2>()
                .0
                .iter()
                .take(count)
                .map(|&pair| u16::from_le_bytes(pair))
                .collect();
            let text = String::from_utf16_lossy(&units);
            let text = text.trim_end_matches('\0');
            let copy = block.add(size + at / 2).cast_mut();
            write_a(text, copy, count.max(1));
            put(value, copy.cast_const());
        } else {
            put(value, block.add(at));
        }
        put(length, count as u32);
    }
    1
}

// ---- setupapi: the graphics card ----

const GUID_DEVCLASS_DISPLAY: Guid = guid(
    0x4D36_E968,
    0xE325,
    0x11CE,
    [0xBF, 0xC1, 0x08, 0x00, 0x2B, 0xE1, 0x03, 0x18],
);
const GUID_DEVINTERFACE_DISPLAY_ADAPTER: Guid = guid(
    0x5B45_201D,
    0xF2F2,
    0x4F3B,
    [0x85, 0xBB, 0x30, 0xFF, 0x1F, 0x95, 0x35, 0x99],
);

/// Device lists, by handle: how many devices (graphics cards) each has.
static DEVICE_LISTS: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());
static NEXT_DEVICE_LIST: AtomicU32 = AtomicU32::new(1);

unsafe extern "win64" fn SetupDiGetClassDevsA(
    class: *const Guid,
    _enumerator: *const u8,
    _hwnd: usize,
    flags: u32,
) -> usize {
    unsafe { class_devices(class, flags) }
}

unsafe extern "win64" fn SetupDiGetClassDevsW(
    class: *const Guid,
    _enumerator: *const u16,
    _hwnd: usize,
    flags: u32,
) -> usize {
    unsafe { class_devices(class, flags) }
}

unsafe fn class_devices(class: *const Guid, flags: u32) -> usize {
    // DIGCF_ALLCLASSES, or the display class or interface.
    let display = flags & 4 != 0
        || matches!(
            unsafe { read_guid(class) },
            Some(GUID_DEVCLASS_DISPLAY | GUID_DEVINTERFACE_DISPLAY_ADAPTER)
        );
    let handle = 0x0006_0000 + NEXT_DEVICE_LIST.fetch_add(1, Ordering::Relaxed) as usize * 4;
    DEVICE_LISTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((handle, display as u32));
    handle
}

fn device_count(list: usize) -> Option<u32> {
    let lists = DEVICE_LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    lists
        .iter()
        .find(|(handle, _)| *handle == list)
        .map(|&(_, count)| count)
}

unsafe extern "win64" fn SetupDiEnumDeviceInfo(list: usize, index: u32, data: *mut u8) -> i32 {
    let Some(count) = device_count(list) else {
        set_last_error(6);
        return 0;
    };
    if index >= count {
        set_last_error(ERROR_NO_MORE_ITEMS);
        return 0;
    }
    if data.is_null() || unsafe { ptr::read_unaligned(data.cast::<u32>()) } != 32 {
        set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    unsafe {
        ptr::write_unaligned(data.add(4).cast::<Guid>(), GUID_DEVCLASS_DISPLAY);
        ptr::write_unaligned(data.add(20).cast::<u32>(), index + 1);
        ptr::write_unaligned(data.add(24).cast::<usize>(), 0);
    }
    1
}

unsafe extern "win64" fn SetupDiDestroyDeviceInfoList(list: usize) -> i32 {
    let mut lists = DEVICE_LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    let before = lists.len();
    lists.retain(|(handle, _)| *handle != list);
    (lists.len() != before) as i32
}

/// A property of the graphics card: its text, and whether it's a list.
fn device_property(property: u32) -> Option<(String, bool)> {
    let class = "{4d36e968-e325-11ce-bfc1-08002be10318}";
    Some(match property {
        // SPDRP_DEVICEDESC and SPDRP_FRIENDLYNAME.
        0 | 0xC => (gpu_name(), false),
        // SPDRP_HARDWAREID and SPDRP_COMPATIBLEIDS.
        1 => (GPU_HARDWARE_ID.into(), true),
        2 => (r"PCI\CC_0300".into(), true),
        4 => ("AppleGPU".into(), false),
        7 => ("Display".into(), false),
        8 => (class.into(), false),
        9 => (format!(r"{class}\0000"), false),
        0xB => ("Apple".into(), false),
        0xD => ("PCI bus 0, device 0, function 0".into(), false),
        _ => return None,
    })
}

unsafe extern "win64" fn SetupDiGetDeviceRegistryPropertyA(
    list: usize,
    data: *const u8,
    property: u32,
    kind: *mut u32,
    buffer: *mut u8,
    size: u32,
    required: *mut u32,
) -> i32 {
    unsafe { registry_property(list, data, property, kind, buffer, size, required, false) }
}

unsafe extern "win64" fn SetupDiGetDeviceRegistryPropertyW(
    list: usize,
    data: *const u8,
    property: u32,
    kind: *mut u32,
    buffer: *mut u8,
    size: u32,
    required: *mut u32,
) -> i32 {
    unsafe { registry_property(list, data, property, kind, buffer, size, required, true) }
}

unsafe fn registry_property(
    list: usize,
    data: *const u8,
    property: u32,
    kind: *mut u32,
    buffer: *mut u8,
    size: u32,
    required: *mut u32,
    wide: bool,
) -> i32 {
    if device_count(list).is_none_or(|count| count == 0) || data.is_null() {
        set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    let Some((text, multiple)) = device_property(property) else {
        // ERROR_INVALID_DATA.
        set_last_error(13);
        return 0;
    };
    let mut bytes: Vec<u8> = if wide {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    } else {
        text.bytes().chain([0]).collect()
    };
    if multiple {
        bytes.extend(std::iter::repeat_n(0, if wide { 2 } else { 1 }));
    }
    unsafe {
        // REG_MULTI_SZ or REG_SZ.
        put(kind, if multiple { 7 } else { 1 });
        put(required, bytes.len() as u32);
        if buffer.is_null() || (size as usize) < bytes.len() {
            set_last_error(ERROR_INSUFFICIENT_BUFFER);
            return 0;
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
    }
    1
}

// ---- ole32 and oleaut32: COM ----

unsafe extern "win64" fn CoInitialize(_reserved: usize) -> i32 {
    S_OK
}

unsafe extern "win64" fn CoInitializeEx(_reserved: usize, _flags: u32) -> i32 {
    S_OK
}

unsafe extern "win64" fn OleInitialize(_reserved: usize) -> i32 {
    S_OK
}

unsafe extern "win64" fn CoUninitialize() {}

unsafe extern "win64" fn OleUninitialize() {}

fn all_com_classes() -> &'static [ComClass] {
    static CLASSES: OnceLock<Vec<ComClass>> = OnceLock::new();
    CLASSES.get_or_init(super::com_classes)
}

/// Formats a GUID as Windows writes it, with braces.
pub fn guid_text(guid: &Guid) -> String {
    let data1 = u32::from_le_bytes([guid[0], guid[1], guid[2], guid[3]]);
    let data2 = u16::from_le_bytes([guid[4], guid[5]]);
    let data3 = u16::from_le_bytes([guid[6], guid[7]]);
    let rest: String = guid[8..].iter().map(|byte| format!("{byte:02X}")).collect();
    format!(
        "{{{data1:08X}-{data2:04X}-{data3:04X}-{}-{}}}",
        &rest[..4],
        &rest[4..]
    )
}

/// Reads a GUID written as `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`.
pub fn parse_guid(text: &str) -> Option<Guid> {
    let inner = text.strip_prefix('{')?.strip_suffix('}')?;
    let parts: Vec<&str> = inner.split('-').collect();
    let lengths = [8, 4, 4, 4, 12];
    if parts.len() != 5
        || parts
            .iter()
            .zip(lengths)
            .any(|(part, length)| part.len() != length)
    {
        return None;
    }
    let data1 = u32::from_str_radix(parts[0], 16).ok()?;
    let data2 = u16::from_str_radix(parts[1], 16).ok()?;
    let data3 = u16::from_str_radix(parts[2], 16).ok()?;
    let rest = format!("{}{}", parts[3], parts[4]);
    let mut data4 = [0; 8];
    for (index, byte) in data4.iter_mut().enumerate() {
        *byte = u8::from_str_radix(rest.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(guid(data1, data2, data3, data4))
}

unsafe extern "win64" fn CoCreateInstance(
    class: *const Guid,
    _outer: usize,
    _context: u32,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = ptr::null_mut() };
    let Some(clsid) = (unsafe { read_guid(class) }) else {
        return E_INVALIDARG;
    };
    match all_com_classes().iter().find(|known| known.clsid == clsid) {
        Some(known) => unsafe { (known.create)(iid, out) },
        None => {
            log!("ole32: no COM class {}", guid_text(&clsid));
            REGDB_E_CLASSNOTREG
        }
    }
}

unsafe extern "win64" fn CoCreateGuid(out: *mut Guid) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let mut bytes: Guid = [0; 16];
    if unsafe { getentropy(bytes.as_mut_ptr().cast(), 16) } != 0 {
        return E_FAIL;
    }
    // Version 4, the random kind, and the standard variant.
    bytes[7] = (bytes[7] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    unsafe { ptr::write_unaligned(out, bytes) };
    S_OK
}

unsafe extern "win64" fn CLSIDFromString(text: *const u16, out: *mut Guid) -> i32 {
    match unsafe { read_w(text) }.as_deref().and_then(parse_guid) {
        Some(found) if !out.is_null() => {
            unsafe { ptr::write_unaligned(out, found) };
            S_OK
        }
        _ => CO_E_CLASSSTRING,
    }
}

unsafe extern "win64" fn IIDFromString(text: *const u16, out: *mut Guid) -> i32 {
    match unsafe { CLSIDFromString(text, out) } {
        S_OK => S_OK,
        _ => E_INVALIDARG,
    }
}

unsafe extern "win64" fn StringFromGUID2(guid: *const Guid, buffer: *mut u16, size: i32) -> i32 {
    let Some(guid) = (unsafe { read_guid(guid) }) else {
        return 0;
    };
    if size < 39 {
        return 0;
    }
    unsafe { write_w(&guid_text(&guid), buffer, size as usize) as i32 + 1 }
}

pub unsafe extern "win64" fn CoTaskMemAlloc(size: usize) -> *mut c_void {
    unsafe { malloc(size.max(1)) }
}

pub unsafe extern "win64" fn CoTaskMemFree(memory: *mut c_void) {
    unsafe { free(memory) }
}

unsafe extern "win64" fn CoTaskMemRealloc(memory: *mut c_void, size: usize) -> *mut c_void {
    unsafe { realloc(memory, size.max(1)) }
}

/// Releases a COM object through its IUnknown.
unsafe fn release(object: *mut c_void) {
    if object.is_null() {
        return;
    }
    unsafe {
        let vtable = *object.cast::<*const usize>();
        let release: unsafe extern "win64" fn(*mut c_void) -> u32 = mem::transmute(*vtable.add(2));
        release(object);
    }
}

/// Frees what a VARIANT or PROPVARIANT holds, then empties it.
unsafe fn clear_variant(variant: *mut u8, size: usize) {
    unsafe {
        let kind = ptr::read_unaligned(variant.cast::<u16>());
        let value = ptr::read_unaligned(variant.add(8).cast::<*mut c_void>());
        match kind {
            // VT_BSTR.
            8 => SysFreeString(value.cast()),
            // VT_DISPATCH and VT_UNKNOWN.
            9 | 13 => release(value),
            // VT_LPSTR, VT_LPWSTR, VT_CLSID.
            30 | 31 | 72 => free(value),
            // VT_BLOB and VT_BLOB_OBJECT: a size, then the bytes.
            65 | 70 => free(ptr::read_unaligned(variant.add(16).cast::<*mut c_void>())),
            // Vectors: a count, then the items.
            _ if kind & 0x1000 != 0 => {
                let count = ptr::read_unaligned(variant.add(8).cast::<u32>()) as usize;
                let items = ptr::read_unaligned(variant.add(16).cast::<*mut *mut c_void>());
                if matches!(kind & 0xFFF, 30 | 31) && !items.is_null() {
                    for index in 0..count {
                        free(*items.add(index));
                    }
                }
                free(items.cast());
            }
            _ => {}
        }
        ptr::write_bytes(variant, 0, size);
    }
}

unsafe extern "win64" fn PropVariantClear(variant: *mut u8) -> i32 {
    if variant.is_null() {
        return E_INVALIDARG;
    }
    unsafe { clear_variant(variant, 24) };
    S_OK
}

unsafe extern "win64" fn VariantInit(variant: *mut u8) {
    if !variant.is_null() {
        unsafe { ptr::write_bytes(variant, 0, 24) };
    }
}

unsafe extern "win64" fn VariantClear(variant: *mut u8) -> i32 {
    if variant.is_null() {
        return E_INVALIDARG;
    }
    unsafe { clear_variant(variant, 24) };
    S_OK
}

/// Makes a BSTR: its length in bytes, then the text and a NUL.
unsafe fn new_bstr(text: *const u8, bytes: usize) -> *mut u16 {
    unsafe {
        let block = malloc(4 + bytes + 2).cast::<u8>();
        if block.is_null() {
            return ptr::null_mut();
        }
        ptr::write_unaligned(block.cast::<u32>(), bytes as u32);
        if text.is_null() {
            ptr::write_bytes(block.add(4), 0, bytes);
        } else {
            ptr::copy_nonoverlapping(text, block.add(4), bytes);
        }
        ptr::write_unaligned(block.add(4 + bytes).cast::<u16>(), 0);
        block.add(4).cast()
    }
}

fn wide_length(text: *const u16) -> usize {
    let mut length = 0;
    if !text.is_null() {
        while unsafe { *text.add(length) } != 0 {
            length += 1;
        }
    }
    length
}

pub unsafe extern "win64" fn SysAllocString(text: *const u16) -> *mut u16 {
    if text.is_null() {
        return ptr::null_mut();
    }
    unsafe { new_bstr(text.cast(), wide_length(text) * 2) }
}

unsafe extern "win64" fn SysAllocStringLen(text: *const u16, length: u32) -> *mut u16 {
    unsafe { new_bstr(text.cast(), length as usize * 2) }
}

unsafe extern "win64" fn SysAllocStringByteLen(text: *const u8, length: u32) -> *mut u16 {
    unsafe { new_bstr(text, length as usize) }
}

pub unsafe extern "win64" fn SysFreeString(text: *mut u16) {
    if !text.is_null() {
        unsafe { free(text.cast::<u8>().sub(4).cast()) }
    }
}

pub unsafe extern "win64" fn SysStringLen(text: *const u16) -> u32 {
    if text.is_null() {
        return 0;
    }
    unsafe { ptr::read_unaligned(text.cast::<u8>().sub(4).cast::<u32>()) / 2 }
}

unsafe extern "win64" fn SysStringByteLen(text: *const u16) -> u32 {
    if text.is_null() {
        return 0;
    }
    unsafe { ptr::read_unaligned(text.cast::<u8>().sub(4).cast::<u32>()) }
}

unsafe extern "win64" fn SysReAllocString(old: *mut *mut u16, text: *const u16) -> i32 {
    unsafe { SysReAllocStringLen(old, text, wide_length(text) as u32) }
}

unsafe extern "win64" fn SysReAllocStringLen(
    old: *mut *mut u16,
    text: *const u16,
    length: u32,
) -> i32 {
    if old.is_null() {
        return 0;
    }
    unsafe {
        let new = SysAllocStringLen(text, length);
        if new.is_null() {
            return 0;
        }
        SysFreeString(*old);
        *old = new;
    }
    1
}

const IID_ISTREAM: Guid = guid(0x0000_000C, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_ISEQUENTIALSTREAM: Guid = guid(
    0x0C73_3A30,
    0x2A1C,
    0x11CE,
    [0xAD, 0xE5, 0x00, 0xAA, 0x00, 0x44, 0x77, 0x3D],
);

/// An IStream over memory, from CreateStreamOnHGlobal.
#[repr(C)]
struct Stream {
    vtable: *const Vtable<14>,
    references: AtomicU32,
    data: Arc<Mutex<Global>>,
    position: Mutex<u64>,
}

/// The HGLOBAL under a stream, which its clones share.
struct Global {
    /// The memory the stream reads and writes: the game's, or the
    /// stream's own if the game gave none or gave fixed memory that the
    /// stream outgrew.
    handle: usize,
    /// The stream's size, which may be less than the memory's.
    size: usize,
    /// The game's HGLOBAL, or 0 if it gave none.
    given: usize,
    /// Whether the last Release frees the game's HGLOBAL.
    delete: bool,
}

// The memory is the stream's, behind its Mutex.
unsafe impl Send for Global {}

/// A kernel32 function the stream uses.
fn global_function(name: &str) -> usize {
    windows_function("kernel32.dll", name).unwrap_or_else(|| panic!("no kernel32!{name}"))
}

unsafe fn global_size(handle: usize) -> usize {
    let size: unsafe extern "win64" fn(usize) -> usize =
        unsafe { mem::transmute(global_function("GlobalSize")) };
    if handle == 0 {
        0
    } else {
        unsafe { size(handle) }
    }
}

unsafe fn global_lock(handle: usize) -> *mut u8 {
    let lock: unsafe extern "win64" fn(usize) -> *mut u8 =
        unsafe { mem::transmute(global_function("GlobalLock")) };
    unsafe { lock(handle) }
}

unsafe fn global_alloc(size: usize) -> usize {
    let alloc: unsafe extern "win64" fn(u32, usize) -> usize =
        unsafe { mem::transmute(global_function("GlobalAlloc")) };
    // GMEM_MOVEABLE, as CreateStreamOnHGlobal makes it.
    unsafe { alloc(2, size) }
}

/// Grows or shrinks moveable memory, which keeps its handle. False if
/// there's no memory for it.
unsafe fn global_realloc(handle: usize, size: usize) -> bool {
    let realloc: unsafe extern "win64" fn(usize, usize, u32) -> usize =
        unsafe { mem::transmute(global_function("GlobalReAlloc")) };
    unsafe { realloc(handle, size, 2) != 0 }
}

unsafe fn global_free(handle: usize) {
    let free: unsafe extern "win64" fn(usize) -> usize =
        unsafe { mem::transmute(global_function("GlobalFree")) };
    unsafe { free(handle) };
}

impl Global {
    /// The stream's bytes.
    fn bytes(&mut self) -> &mut [u8] {
        if self.size == 0 {
            return &mut [];
        }
        unsafe { slice::from_raw_parts_mut(global_lock(self.handle), self.size) }
    }

    /// Makes the stream `size` bytes long. New bytes are zeros. False if
    /// there's no memory for it.
    fn resize(&mut self, size: usize) -> bool {
        let room = unsafe { global_size(self.handle) };
        if size > room {
            let room = size.max(room * 2);
            // Moveable memory's handle isn't its pointer, and it keeps its
            // handle when it grows, as on Windows, so the game's HGLOBAL has
            // everything the stream wrote.
            if unsafe { global_lock(self.handle) } as usize != self.handle {
                if !unsafe { global_realloc(self.handle, room) } {
                    return false;
                }
            } else {
                // Fixed memory would move from under the game's pointer, so
                // the stream moves to a copy, and the game's keeps what fit.
                let new = unsafe { global_alloc(room) };
                if new == 0 {
                    return false;
                }
                unsafe {
                    if self.size > 0 {
                        ptr::copy_nonoverlapping(
                            global_lock(self.handle),
                            global_lock(new),
                            self.size,
                        );
                    }
                    if self.handle != self.given {
                        global_free(self.handle);
                    }
                }
                self.handle = new;
            }
        }
        if size > self.size {
            let old = self.size;
            self.size = size;
            self.bytes()[old..].fill(0);
        }
        self.size = size;
        true
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        unsafe {
            if self.handle != self.given {
                global_free(self.handle);
            }
            if self.given != 0 && self.delete {
                global_free(self.given);
            }
        }
    }
}

static STREAM_VTABLE: Vtable<14> = Vtable([
    stream_query_interface as *const (),
    stream_add_ref as *const (),
    stream_release as *const (),
    stream_read as *const (),
    stream_write as *const (),
    stream_seek as *const (),
    stream_set_size as *const (),
    stream_copy_to as *const (),
    com_ok as *const (),
    com_ok as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    stream_stat as *const (),
    stream_clone as *const (),
]);

/// A stream that reads and writes `memory`, an HGLOBAL, or new memory.
unsafe extern "win64" fn CreateStreamOnHGlobal(
    memory: usize,
    delete: i32,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let handle = if memory != 0 {
        memory
    } else {
        unsafe { global_alloc(0) }
    };
    if handle == 0 {
        return E_OUTOFMEMORY;
    }
    let data = Global {
        handle,
        size: unsafe { global_size(handle) },
        given: memory,
        delete: delete != 0,
    };
    let stream = Box::new(Stream {
        vtable: &STREAM_VTABLE,
        references: AtomicU32::new(1),
        data: Arc::new(Mutex::new(data)),
        position: Mutex::new(0),
    });
    unsafe { *out = Box::into_raw(stream).cast() };
    S_OK
}

unsafe extern "win64" fn stream_query_interface(
    this: *mut Stream,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe {
        if matches!(
            read_guid(iid),
            Some(IID_IUNKNOWN | IID_ISTREAM | IID_ISEQUENTIALSTREAM)
        ) {
            stream_add_ref(this);
            *out = this.cast();
            S_OK
        } else {
            *out = ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "win64" fn stream_add_ref(this: *mut Stream) -> u32 {
    unsafe { (*this).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "win64" fn stream_release(this: *mut Stream) -> u32 {
    let left = unsafe { (*this).references.fetch_sub(1, Ordering::AcqRel) } - 1;
    if left == 0 {
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

unsafe fn stream_parts(
    this: *mut Stream,
) -> (MutexGuard<'static, Global>, MutexGuard<'static, u64>) {
    // SAFETY: the stream lives while the game uses it.
    let stream: &'static Stream = unsafe { &*this };
    (
        stream.data.lock().unwrap_or_else(PoisonError::into_inner),
        stream
            .position
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    )
}

unsafe extern "win64" fn stream_read(
    this: *mut Stream,
    buffer: *mut u8,
    size: u32,
    read: *mut u32,
) -> i32 {
    let (mut data, mut position) = unsafe { stream_parts(this) };
    let data = data.bytes();
    let start = (*position as usize).min(data.len());
    let count = (size as usize).min(data.len() - start);
    if count > 0 && !buffer.is_null() {
        unsafe { ptr::copy_nonoverlapping(data.as_ptr().add(start), buffer, count) };
    }
    *position = (start + count) as u64;
    unsafe { put(read, count as u32) };
    if count < size as usize { S_FALSE } else { S_OK }
}

unsafe extern "win64" fn stream_write(
    this: *mut Stream,
    buffer: *const u8,
    size: u32,
    written: *mut u32,
) -> i32 {
    if buffer.is_null() && size > 0 {
        return E_POINTER;
    }
    let (mut data, mut position) = unsafe { stream_parts(this) };
    let start = *position as usize;
    let end = start + size as usize;
    if data.size < end && !data.resize(end) {
        // STG_E_MEDIUMFULL.
        return 0x8003_0070_u32 as i32;
    }
    if size > 0 {
        let bytes = data.bytes();
        unsafe { ptr::copy_nonoverlapping(buffer, bytes.as_mut_ptr().add(start), size as usize) };
    }
    *position = end as u64;
    unsafe { put(written, size) };
    S_OK
}

unsafe extern "win64" fn stream_seek(
    this: *mut Stream,
    distance: i64,
    origin: u32,
    new: *mut u64,
) -> i32 {
    let (data, mut position) = unsafe { stream_parts(this) };
    let base = match origin {
        0 => 0,
        1 => *position as i64,
        2 => data.size as i64,
        _ => return E_INVALIDARG,
    };
    let target = base + distance;
    if target < 0 {
        // STG_E_INVALIDFUNCTION.
        return 0x8003_0001_u32 as i32;
    }
    *position = target as u64;
    unsafe { put(new, target as u64) };
    S_OK
}

unsafe extern "win64" fn stream_set_size(this: *mut Stream, size: u64) -> i32 {
    let (mut data, _position) = unsafe { stream_parts(this) };
    if !data.resize(size as usize) {
        // STG_E_MEDIUMFULL.
        return 0x8003_0070_u32 as i32;
    }
    S_OK
}

unsafe extern "win64" fn stream_copy_to(
    this: *mut Stream,
    target: *mut c_void,
    size: u64,
    read: *mut u64,
    written: *mut u64,
) -> i32 {
    if target.is_null() {
        return E_POINTER;
    }
    let chunk: Vec<u8> = {
        let (mut data, mut position) = unsafe { stream_parts(this) };
        let data = data.bytes();
        let start = (*position as usize).min(data.len());
        let count = (size as usize).min(data.len() - start);
        *position = (start + count) as u64;
        data[start..start + count].to_vec()
    };
    let mut done = 0;
    unsafe {
        let vtable = *target.cast::<*const usize>();
        let write: unsafe extern "win64" fn(*mut c_void, *const u8, u32, *mut u32) -> i32 =
            mem::transmute(*vtable.add(4));
        let result = write(target, chunk.as_ptr(), chunk.len() as u32, &mut done);
        put(read, chunk.len() as u64);
        put(written, done as u64);
        result
    }
}

unsafe extern "win64" fn stream_stat(this: *mut Stream, stat: *mut u8, _flags: u32) -> i32 {
    if stat.is_null() {
        return E_POINTER;
    }
    let (data, _position) = unsafe { stream_parts(this) };
    unsafe {
        ptr::write_bytes(stat, 0, 80);
        // STGTY_STREAM.
        ptr::write_unaligned(stat.add(8).cast::<u32>(), 2);
        ptr::write_unaligned(stat.add(16).cast::<u64>(), data.size as u64);
    }
    S_OK
}

unsafe extern "win64" fn stream_clone(this: *mut Stream, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    let (data, position) = unsafe { (&(*this).data, *stream_parts(this).1) };
    let clone = Box::new(Stream {
        vtable: &STREAM_VTABLE,
        references: AtomicU32::new(1),
        data: data.clone(),
        position: Mutex::new(position),
    });
    unsafe { *out = Box::into_raw(clone).cast() };
    S_OK
}

// ---- netprofm: the network list manager ----

const CLSID_NETWORK_LIST_MANAGER: Guid = guid(
    0xDCB0_0C01,
    0x570F,
    0x4A9B,
    [0x8D, 0x69, 0x19, 0x9F, 0xDB, 0xA5, 0x72, 0x3B],
);
const IID_INETWORK_LIST_MANAGER: Guid = guid(
    0xDCB0_0000,
    0x570F,
    0x4A9B,
    [0x8D, 0x69, 0x19, 0x9F, 0xDB, 0xA5, 0x72, 0x3B],
);
const IID_IDISPATCH: Guid = guid(0x0002_0400, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
const VARIANT_TRUE: i16 = -1;
/// NLM_CONNECTIVITY_IPV4_INTERNET | NLM_CONNECTIVITY_IPV6_INTERNET.
const NLM_CONNECTIVITY_INTERNET: u32 = 0x40 | 0x400;

/// INetworkListManager, which games ask whether the computer is online. It
/// always says it is, and Steam finds out for itself if it isn't. There is only
/// one, so it isn't counted.
#[repr(C)]
struct NetworkListManager {
    vtable: *const Vtable<16>,
}

// SAFETY: it only points at a static table.
unsafe impl Sync for NetworkListManager {}

static NETWORK_LIST_MANAGER: NetworkListManager = NetworkListManager {
    vtable: &NETWORK_LIST_MANAGER_VTABLE,
};

static NETWORK_LIST_MANAGER_VTABLE: Vtable<16> = Vtable([
    network_list_query_interface as *const (),
    network_list_reference as *const (),
    network_list_reference as *const (),
    network_list_type_info_count as *const (),
    // GetTypeInfo: there is no type library, so callers find names below.
    com_not_implemented as *const (),
    network_list_ids_of_names as *const (),
    network_list_invoke as *const (),
    // GetNetworks, GetNetwork, GetNetworkConnections, GetNetworkConnection.
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    com_not_implemented as *const (),
    network_list_connected as *const (),
    network_list_connected as *const (),
    network_list_connectivity as *const (),
    // SetSimulatedProfileInfo, ClearSimulatedProfileInfo.
    com_ok as *const (),
    com_ok as *const (),
]);

unsafe extern "win64" fn create_network_list_manager(
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    let this = ptr::addr_of!(NETWORK_LIST_MANAGER).cast_mut();
    unsafe { network_list_query_interface(this, iid, out) }
}

unsafe extern "win64" fn network_list_query_interface(
    this: *mut NetworkListManager,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe {
        if matches!(
            read_guid(iid),
            Some(IID_IUNKNOWN | IID_IDISPATCH | IID_INETWORK_LIST_MANAGER)
        ) {
            *out = this.cast();
            S_OK
        } else {
            *out = ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "win64" fn network_list_reference(_this: *mut NetworkListManager) -> u32 {
    1
}

unsafe extern "win64" fn network_list_type_info_count(
    _this: *mut NetworkListManager,
    count: *mut u32,
) -> i32 {
    if count.is_null() {
        return E_POINTER;
    }
    unsafe { *count = 0 };
    S_OK
}

/// INetworkListManager's methods, by their DISPIDs in netlistmgr.idl.
const NETWORK_LIST_NAMES: [&str; 9] = [
    "GetNetworks",
    "GetNetwork",
    "GetNetworkConnections",
    "GetNetworkConnection",
    "IsConnectedToInternet",
    "IsConnected",
    "GetConnectivity",
    "SetSimulatedProfileInfo",
    "ClearSimulatedProfileInfo",
];
const DISPID_UNKNOWN: i32 = -1;
const DISP_E_MEMBERNOTFOUND: i32 = 0x8002_0003_u32 as i32;
const DISP_E_UNKNOWNNAME: i32 = 0x8002_0006_u32 as i32;
const DISP_E_BADPARAMCOUNT: i32 = 0x8002_000E_u32 as i32;
const VT_I4: u16 = 3;
const VT_BOOL: u16 = 11;

/// IDispatch::GetIDsOfNames, for games that call the methods by name. The
/// first name is a method's; the others would name its arguments, which
/// these don't take by name.
unsafe extern "win64" fn network_list_ids_of_names(
    _this: *mut NetworkListManager,
    _iid: *const Guid,
    names: *const *const u16,
    count: u32,
    _locale: u32,
    ids: *mut i32,
) -> i32 {
    if names.is_null() || ids.is_null() {
        return E_POINTER;
    }
    let mut result = S_OK;
    for index in 0..count as usize {
        let id = unsafe { read_w(*names.add(index)) }
            .filter(|_| index == 0)
            .and_then(|name| {
                NETWORK_LIST_NAMES
                    .iter()
                    .position(|known| known.eq_ignore_ascii_case(&name))
            })
            .map_or(DISPID_UNKNOWN, |position| position as i32 + 1);
        if id == DISPID_UNKNOWN {
            result = DISP_E_UNKNOWNNAME;
        }
        unsafe { *ids.add(index) = id };
    }
    result
}

/// IDispatch::Invoke. The methods that answer whether the computer is online
/// give a VARIANT; the ones that hand out networks aren't there, as in the
/// method table.
#[allow(clippy::too_many_arguments)]
unsafe extern "win64" fn network_list_invoke(
    _this: *mut NetworkListManager,
    id: i32,
    _iid: *const Guid,
    _locale: u32,
    flags: u16,
    params: *const DispParams,
    result: *mut [u8; 24],
    _exception: *mut c_void,
    _bad_argument: *mut u32,
) -> i32 {
    const DISPATCH_METHOD: u16 = 1;
    const DISPATCH_PROPERTYGET: u16 = 2;
    if flags & (DISPATCH_METHOD | DISPATCH_PROPERTYGET) == 0 {
        return DISP_E_MEMBERNOTFOUND;
    }
    let arguments = unsafe { params.as_ref() }.map_or(0, |params| params.arguments);
    let (kind, value) = match id {
        5 | 6 => (VT_BOOL, VARIANT_TRUE as u16 as u64),
        7 => (VT_I4, NLM_CONNECTIVITY_INTERNET as u64),
        9 => {
            return if arguments == 0 {
                S_OK
            } else {
                DISP_E_BADPARAMCOUNT
            };
        }
        1..=4 | 8 => return E_NOTIMPL,
        _ => return DISP_E_MEMBERNOTFOUND,
    };
    if arguments != 0 {
        return DISP_E_BADPARAMCOUNT;
    }
    if let Some(result) = unsafe { result.as_mut() } {
        *result = [0; 24];
        result[..2].copy_from_slice(&kind.to_le_bytes());
        result[8..16].copy_from_slice(&value.to_le_bytes());
    }
    S_OK
}

/// DISPPARAMS.
#[repr(C)]
struct DispParams {
    values: *mut c_void,
    named: *mut i32,
    arguments: u32,
    named_arguments: u32,
}

unsafe extern "win64" fn network_list_connected(
    _this: *mut NetworkListManager,
    connected: *mut i16,
) -> i32 {
    if connected.is_null() {
        return E_POINTER;
    }
    unsafe { ptr::write_unaligned(connected, VARIANT_TRUE) };
    S_OK
}

unsafe extern "win64" fn network_list_connectivity(
    _this: *mut NetworkListManager,
    connectivity: *mut u32,
) -> i32 {
    if connectivity.is_null() {
        return E_POINTER;
    }
    unsafe { ptr::write_unaligned(connectivity, NLM_CONNECTIVITY_INTERNET) };
    S_OK
}

const CLSID_DIRECT_INPUT8: Guid = guid(
    0x25E6_09E4,
    0xB259,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);

unsafe extern "win64" fn create_direct_input(iid: *const Guid, out: *mut *mut c_void) -> i32 {
    unsafe { DirectInput8Create(0, 0x0800, iid, out, 0) }
}

pub fn com_classes() -> Vec<ComClass> {
    vec![
        ComClass {
            clsid: CLSID_DIRECT_INPUT8,
            create: create_direct_input,
        },
        ComClass {
            clsid: CLSID_NETWORK_LIST_MANAGER,
            create: create_network_list_manager,
        },
    ]
}

// ---- The list ----

macro_rules! exports {
    ($($dll:literal => [$($name:ident),* $(,)?]),* $(,)?) => {
        vec![$($(Export { dll: $dll, name: stringify!($name), address: $name as *const () as usize }),*),*]
    };
}

pub fn exports() -> Vec<Export> {
    let mut list = exports![
        "user32.dll" => [
            AdjustWindowRect, AdjustWindowRectEx, BeginPaint, BringWindowToTop,
            CallWindowProcA, CallWindowProcW, ChangeDisplaySettingsA, ChangeDisplaySettingsExA,
            ChangeDisplaySettingsExW, ChangeDisplaySettingsW, CharNextA, CharNextW, ClientToScreen,
            ClipCursor, CloseDesktop, CreateWindowExA, CreateWindowExW, DefWindowProcA,
            DefWindowProcW, DeleteMenu, DestroyCursor, DestroyIcon, DestroyWindow,
            DialogBoxIndirectParamA, DialogBoxIndirectParamW, DispatchMessageA, DispatchMessageW,
            DrawMenuBar, EnableMenuItem, EnableWindow, EndDialog, EndPaint, EnumChildWindows,
            EnumDesktopWindows, EnumDisplayDevicesA, EnumDisplayDevicesW, EnumDisplayMonitors,
            EnumDisplaySettingsA, EnumDisplaySettingsExA, EnumDisplaySettingsExW,
            EnumDisplaySettingsW, EnumWindows, FindWindowA, FindWindowW, GetActiveWindow,
            GetAsyncKeyState, GetCapture, GetClassLongA, GetClassLongPtrA, GetClassLongPtrW,
            GetClassNameA, GetClassNameW, GetClientRect, GetClipCursor, GetCursor, GetCursorInfo,
            GetCursorPos, GetDC, GetDesktopWindow, GetDlgCtrlID, GetDlgItem, GetDoubleClickTime,
            GetFocus, GetForegroundWindow, GetKeyState, GetKeyboardState, GetMenu, GetMessageA,
            GetMessageW, GetMonitorInfoA, GetMonitorInfoW, GetParent, GetSysColor, GetSystemMenu,
            GetSystemMetrics, GetTopWindow, GetWindow, GetWindowDC, GetWindowLongA,
            GetWindowLongPtrA, GetWindowLongPtrW, GetWindowLongW, GetWindowRect, GetWindowTextA,
            GetWindowTextLengthA, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
            InvalidateRect, IsIconic, IsProcessDPIAware, IsWindow, IsWindowEnabled,
            IsWindowVisible, IsZoomed, LoadCursorA, LoadCursorW, LoadIconA, LoadIconW, LoadImageA,
            LoadImageW, LoadStringA, LoadStringW, MapVirtualKeyA, MapVirtualKeyW, MapWindowPoints,
            MessageBoxA, MessageBoxExA, MessageBoxExW, MessageBoxIndirectA, MessageBoxIndirectW,
            MessageBoxW, MonitorFromPoint, MonitorFromRect, MonitorFromWindow, MoveWindow,
            OpenDesktopA, PeekMessageA, PeekMessageW, PostMessageA, PostMessageW, PostQuitMessage,
            PostThreadMessageA, PostThreadMessageW, RedrawWindow, RegisterClassA,
            RegisterClassExA, RegisterClassExW, RegisterClassW, ReleaseCapture, ReleaseDC,
            RemoveMenu, ScreenToClient, SendMessageA, SendMessageW, SetActiveWindow, SetCapture,
            SetClassLongPtrA, SetClassLongPtrW, SetCursor, SetCursorPos, SetDlgItemTextA,
            SetDlgItemTextW, SetFocus, SetForegroundWindow, SetProcessDPIAware, SetWindowLongA,
            SetWindowLongPtrA, SetWindowLongPtrW, SetWindowLongW, SetWindowPos, SetWindowTextA,
            SetWindowTextW, ShowCursor, ShowWindow, SystemParametersInfoA, SystemParametersInfoW,
            TranslateMessage, UnregisterClassA, UnregisterClassW, UpdateWindow, ValidateRect,
            WaitMessage,
        ],
        "gdi32.dll" => [
            BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDCA, CreateDCW,
            CreateDIBSection, CreateFontIndirectA, CreateFontIndirectW, CreatePen, CreateRectRgn,
            CreateSolidBrush, DeleteDC, DeleteObject, GetDIBits, GetDeviceCaps, GetDeviceGammaRamp,
            GetObjectA, GetObjectW, GetPixel, GetStockObject, SelectObject, SetBkColor, SetBkMode,
            SetDeviceGammaRamp, SetLayout, SetPixel, SetStretchBltMode, SetTextColor, StretchBlt,
        ],
        "dinput8.dll" => [DirectInput8Create],
        "winmm.dll" => [
            joyGetDevCapsA, joyGetDevCapsW, joyGetNumDevs, joyGetPos, joyGetPosEx,
            timeBeginPeriod, timeEndPeriod, timeGetDevCaps, timeGetSystemTime, timeGetTime,
        ],
        "shell32.dll" => [
            CommandLineToArgvW, SHFileOperationW, SHGetFolderPathA, SHGetFolderPathW,
            SHGetSpecialFolderPathA, SHGetSpecialFolderPathW, ShellExecuteA, ShellExecuteExA,
            ShellExecuteExW, ShellExecuteW,
        ],
        "shlwapi.dll" => [SHRegGetUSValueA, SHRegGetUSValueW],
        "version.dll" => [
            GetFileVersionInfoA, GetFileVersionInfoSizeA, GetFileVersionInfoSizeW,
            GetFileVersionInfoW, VerQueryValueA, VerQueryValueW,
        ],
        "setupapi.dll" => [
            SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsA,
            SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyA,
            SetupDiGetDeviceRegistryPropertyW,
        ],
        "ole32.dll" => [
            CLSIDFromString, CoCreateGuid, CoCreateInstance, CoInitialize, CoInitializeEx,
            CoTaskMemAlloc, CoTaskMemFree, CoTaskMemRealloc, CoUninitialize,
            CreateStreamOnHGlobal, IIDFromString, OleInitialize, OleUninitialize,
            PropVariantClear, StringFromGUID2,
        ],
        "oleaut32.dll" => [
            SysAllocString, SysAllocStringByteLen, SysAllocStringLen, SysFreeString,
            SysReAllocString, SysReAllocStringLen, SysStringByteLen, SysStringLen, VariantClear,
            VariantInit,
        ],
    ];
    // XInput's DLLs all have the same functions.
    for dll in [
        "xinput1_4.dll",
        "xinput1_3.dll",
        "xinput1_2.dll",
        "xinput1_1.dll",
        "xinput9_1_0.dll",
    ] {
        list.extend(exports![
            "" => [
                XInputEnable, XInputGetBatteryInformation, XInputGetCapabilities, XInputGetKeystroke,
                XInputGetState, XInputSetState,
            ],
        ].into_iter().map(|export| Export { dll, ..export }));
        if dll == "xinput1_4.dll" || dll == "xinput1_3.dll" {
            list.push(Export {
                dll,
                name: "#100",
                address: XInputGetStateEx as *const () as usize,
            });
        }
    }
    // oleaut32's functions by number, which is how the game imports them.
    for (name, address) in [
        ("#2", SysAllocString as *const () as usize),
        ("#3", SysReAllocString as *const () as usize),
        ("#4", SysAllocStringLen as *const () as usize),
        ("#5", SysReAllocStringLen as *const () as usize),
        ("#6", SysFreeString as *const () as usize),
        ("#7", SysStringLen as *const () as usize),
        ("#8", VariantInit as *const () as usize),
        ("#9", VariantClear as *const () as usize),
        ("#149", SysStringByteLen as *const () as usize),
        ("#150", SysAllocStringByteLen as *const () as usize),
    ] {
        list.push(Export {
            dll: "oleaut32.dll",
            name,
            address,
        });
    }
    list
}
