//! Runs the Windows version of Just Cause 3 on macOS without Wine or
//! Bridgeplay. Everything here is our own Rust, and it uses only what macOS
//! has built in (Metal, AppKit, CoreAudio, GameController, Security, Network).
//!
//! # How it works
//!
//! The game is Intel (x86-64) Windows code. justOnMac starts a copy of itself
//! as its Intel version, which Rosetta runs. That copy loads the game's .exe
//! and .dll files into its own memory, and the game's code runs directly. When
//! the game calls a Windows function, such as `kernel32!CreateFileW`, it calls
//! our Rust version of it instead, which does the same thing with macOS.
//!
//! # The shared contract
//!
//! Each file here provides some Windows DLLs. Every one of them follows these
//! rules, so they fit together without knowing about each other:
//!
//! - **Functions** are `extern "win64"` Rust functions, which use Windows'
//!   calling convention. Each file lists them in its `exports()`, by DLL and
//!   name (or `#ordinal`). The loader links the game to them.
//! - **Variadic functions**, such as `printf`, use [`variadic!`]. It makes a
//!   naked function that saves the four register arguments next to the stack
//!   ones, and passes the Rust version a pointer to all of them.
//! - **Missing functions**: the loader links any Windows function that nobody
//!   exports to a stub that logs `missing dll!name` and stops the game, so
//!   every run shows the next thing to build.
//! - **COM classes**, created by `CoCreateInstance`, are listed in each file's
//!   `com_classes()`. COM objects are `#[repr(C)]` structs whose first field
//!   points to a table of `extern "win64"` functions.
//! - **Handles** for kernel objects (files, events, threads...) come from
//!   [`handles`], so `CloseHandle` and `WaitForSingleObject` work on all of
//!   them.
//! - **Errors**: set Windows' last error with [`set_last_error`].
//! - **Paths**: Windows paths become Mac paths with [`mac_path`] and back with
//!   [`windows_path`].
//! - **Logging**: [`log!`] writes to the game's log, so it doesn't slow the
//!   game down when nobody is looking.
//!
//! This only builds for Intel, because the game's code is Intel code.

#![cfg(target_arch = "x86_64")]

pub mod audio;
pub mod crt;
pub mod d3d11;
pub mod kernel32;
pub mod loader;
pub mod net;
pub mod shaders;
pub mod steam;
pub mod user32;

use std::ffi::c_void;
use std::path::{Path, PathBuf};

/// One Windows function that our code provides.
#[derive(Clone, Copy, Debug)]
pub struct Export {
    /// Lowercase DLL name, such as "kernel32.dll".
    pub dll: &'static str,
    /// The function's name, or "#123" for one only exported by number.
    pub name: &'static str,
    /// The `extern "win64"` function, or the data, it points to.
    pub address: usize,
}

/// A Windows class identifier or interface identifier.
pub type Guid = [u8; 16];

/// A COM class that `CoCreateInstance` can create.
#[derive(Clone, Copy)]
pub struct ComClass {
    pub clsid: Guid,
    /// Creates the object and asks it for `iid`, like `CoCreateInstance`.
    /// Returns a Windows HRESULT.
    pub create: unsafe extern "win64" fn(iid: *const Guid, object: *mut *mut c_void) -> i32,
}

/// Every Windows function that our code provides.
pub fn exports() -> Vec<Export> {
    [
        audio::exports(),
        crt::exports(),
        d3d11::exports(),
        kernel32::exports(),
        loader::exports(),
        net::exports(),
        steam::exports(),
        user32::exports(),
    ]
    .concat()
}

/// Every COM class that our code provides.
pub fn com_classes() -> Vec<ComClass> {
    [
        audio::com_classes(),
        d3d11::com_classes(),
        user32::com_classes(),
    ]
    .concat()
}

pub use kernel32::handles;
pub use kernel32::{mac_path, windows_path};
pub use loader::{last_error, set_last_error};

/// The folders the game sees as drives, and where Windows keeps its files.
#[derive(Clone, Debug)]
pub struct Drives {
    /// C:, which holds Windows' own folders, such as the user's documents.
    pub c: PathBuf,
    /// S:, the Steam library that has the game.
    pub s: PathBuf,
}

/// Writes a line to the game's log if logging is on (JUSTONMAC_LOG=1).
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        if $crate::windows::loader::logging() {
            $crate::windows::loader::write_log(&format!($($arg)*));
        }
    };
}

/// Makes a Windows variadic function, such as `sprintf`. The Rust function
/// gets a pointer to all the arguments as 8-byte slots, first one first.
/// Windows also passes floating-point arguments in these slots.
///
/// ```ignore
/// variadic!(sprintf => sprintf_rust);
/// unsafe extern "win64" fn sprintf_rust(args: *const u64) -> u64 { ... }
/// ```
#[macro_export]
macro_rules! variadic {
    ($name:ident => $body:path) => {
        #[unsafe(naked)]
        pub unsafe extern "win64" fn $name() {
            // The caller leaves 32 bytes above the return address for the
            // register arguments. Saving them there puts all the arguments
            // next to each other. 40 more bytes keep the stack aligned and
            // leave the same space for the Rust function.
            core::arch::naked_asm!(
                "mov [rsp + 8], rcx",
                "mov [rsp + 16], rdx",
                "mov [rsp + 24], r8",
                "mov [rsp + 32], r9",
                "lea rcx, [rsp + 8]",
                "sub rsp, 40",
                "call {body}",
                "add rsp, 40",
                "ret",
                body = sym $body,
            )
        }
    };
}

/// Connects the parts that need each other. The loader runs this once, before
/// any of the game's code.
pub fn connect() {
    // Swap chains draw into the Metal layer of the game's window.
    d3d11::set_layer_provider(|hwnd| {
        user32::retained_metal_layer(hwnd).map_or(std::ptr::null_mut(), |layer| layer.cast())
    });
    // DXGI changes the window, and the display mode for full screen.
    d3d11::set_target_handler(user32::set_swap_chain_target);
    d3d11::set_full_screen_check(user32::is_full_screen);
    d3d11::set_minimized_check(user32::is_minimized);
    d3d11::set_leaving_check(user32::is_leaving_full_screen);
    user32::set_full_screen_left(d3d11::left_full_screen);
    // Releases of the game's objects that ended encoding threads left.
    user32::set_message_check(d3d11::release_orphans);
    d3d11::set_mode_provider(|| {
        let mode = |mode: user32::Mode| (mode.width, mode.height, mode.refresh);
        let modes = user32::display_modes().into_iter().map(mode).collect();
        (modes, mode(user32::current_mode()))
    });
    // Full screen shows the display at its own resolution.
    user32::allow_real_mode_switch(true);

    // steam_api64.dll finds steamclient64.dll, and checks that Steam is
    // open, through these registry values.
    const REG_SZ: u32 = 1;
    const REG_DWORD: u32 = 4;
    for value in steam::registry() {
        let (kind, data) = match value.data {
            steam::RegistryData::Text(text) => (
                REG_SZ,
                text.encode_utf16()
                    .chain([0])
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            ),
            steam::RegistryData::Number(number) => (REG_DWORD, number.to_le_bytes().to_vec()),
        };
        kernel32::set_registry_value(value.key, value.name, kind, &data);
    }
}

/// Where Windows paths point on this Mac. The loader sets this once at start.
pub fn drives() -> &'static Drives {
    loader::drives()
}

/// A Mac path for a folder, made if it's missing.
pub fn folder(path: &Path) -> PathBuf {
    let _ = std::fs::create_dir_all(path);
    path.to_path_buf()
}
