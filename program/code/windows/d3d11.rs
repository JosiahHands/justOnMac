//! Direct3D 11 and DXGI on Metal, plus the little of d3d9 that the game
//! touches. See mod.rs for the shared contract.
//!
//! # How it fits together
//!
//! The game talks to COM objects: a device that makes resources, views,
//! states, shaders and queries, a context that draws with them, and a DXGI
//! swap chain that shows each frame. Each object here is a `#[repr(C)]` struct
//! whose first field is a [`Header`] that points to its table of `extern
//! "win64"` methods, in the order Microsoft's headers declare them.
//!
//! The device context records Direct3D's state (what's bound where) and turns
//! draws into Metal commands only when they happen. Buffers live in memory the
//! CPU and GPU share, so mapping one returns its memory directly. When the
//! game asks to throw a buffer's contents away (`WRITE_DISCARD`) while the GPU
//! may still be reading it, the buffer gets fresh memory instead of waiting.
//! Textures live in GPU memory and are filled with blits. Textures the CPU
//! reads back (`USAGE_STAGING`) are plain shared buffers laid out like
//! Direct3D's mapped memory.
//!
//! Deferred contexts record each call and replay it on the immediate context
//! when the game executes the command list.
//!
//! Shaders come from [`super::shaders::translate`], which turns DXBC into
//! Metal Shading Language. Metal compiles that source here, on background
//! threads, and translations are kept on disk for the next start. See
//! "Compiling shaders in the background" below.
//!
//! The swap chain draws its back buffer into the window's `CAMetalLayer`.
//! user32.rs owns the windows, so it tells this file which layer belongs to
//! each window with [`set_layer_provider`]. Without one, frames are drawn but
//! not shown, which is also how the tests run.
//!
//! Each Direct3D slot goes to the Metal slot shaders.rs chose: constant
//! buffers, textures and samplers by number, and raw and structured buffers,
//! their sizes and UAV counters where `Translated::buffers` says. Vertex
//! buffers go below those, or in whatever slots a shader with many buffers
//! leaves.
//!
//! Metal has no hull or geometry shaders, so as the top of shaders.rs
//! explains, a draw with them runs the vertex shader into a buffer (in a
//! render pass that draws nothing), then the hull or geometry shader as a
//! compute kernel, then draws with Metal's tessellator and the domain shader,
//! or draws what the geometry shader wrote, reading an indirect draw's
//! arguments on the CPU first. Stream output and a geometry shader after
//! tessellation aren't supported; those are logged once each.

#![allow(
    unsafe_op_in_unsafe_fn,
    non_snake_case,
    clippy::missing_safety_doc,
    clippy::too_many_arguments,
    clippy::type_complexity
)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem::{ManuallyDrop, size_of, transmute};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull, null_mut};
use std::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use super::shaders::{
    self, Buffer, CONSTANT_BUFFERS, Stage, StageParams, Tessellation, Translated, UAVS,
    VERTEX_BUFFERS,
};
use super::{ComClass, Export, Guid};
use crate::objc::{Id, autoreleasepool, objc_getClass, objc_msgSend, sel_registerName};

// ---- What other files use ----

/// Gives the `CAMetalLayer` that shows a window, by its HWND, retained for
/// the caller, which releases it. user32.rs sets this.
pub type LayerProvider = fn(hwnd: usize) -> *mut c_void;

static LAYER_PROVIDER: RwLock<Option<LayerProvider>> = RwLock::new(None);

/// Tells swap chains how to find each window's `CAMetalLayer`.
pub fn set_layer_provider(provider: LayerProvider) {
    *LAYER_PROVIDER
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(provider);
}

/// Whether a window, by its HWND, covers the screen. user32.rs sets this.
pub type FullScreenCheck = fn(hwnd: usize) -> bool;

static FULL_SCREEN_CHECK: RwLock<Option<FullScreenCheck>> = RwLock::new(None);

/// Tells swap chains how to know whether their windows are full screen.
pub fn set_full_screen_check(check: FullScreenCheck) {
    *FULL_SCREEN_CHECK
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(check);
}

fn is_full_screen(hwnd: usize) -> bool {
    let check = *FULL_SCREEN_CHECK
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    check.is_some_and(|check| check(hwnd))
}

/// Whether a window is minimised, which a swap chain can't show frames in.
pub type MinimizedCheck = fn(hwnd: usize) -> bool;

static MINIMIZED_CHECK: RwLock<Option<MinimizedCheck>> = RwLock::new(None);

/// Tells swap chains how to know whether their windows are minimised.
pub fn set_minimized_check(check: MinimizedCheck) {
    *MINIMIZED_CHECK
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(check);
}

fn is_minimized(hwnd: usize) -> bool {
    let check = *MINIMIZED_CHECK
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    check.is_some_and(|check| check(hwnd))
}

static LEAVING_CHECK: RwLock<Option<MinimizedCheck>> = RwLock::new(None);

/// Tells swap chains how to know whether DXGI is taking a window out of
/// full screen. Nothing else changes the window until it's done.
pub fn set_leaving_check(check: MinimizedCheck) {
    *LEAVING_CHECK
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(check);
}

fn is_leaving(hwnd: usize) -> bool {
    let check = *LEAVING_CHECK.read().unwrap_or_else(PoisonError::into_inner);
    check.is_some_and(|check| check(hwnd))
}

/// Windows that DXGI took out of full screen when the game lost the focus.
/// Their swap chains say they're windowed from then on, as on Windows.
static LEFT_FULL_SCREEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Notes that DXGI took a window out of full screen. user32.rs calls this
/// once the window is minimised.
pub fn left_full_screen(hwnd: usize) {
    let mut left = lock(&LEFT_FULL_SCREEN);
    if !left.contains(&hwnd) {
        left.push(hwnd);
    }
}

/// What a swap chain asks of its window, as DXGI does on Windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowTarget {
    /// Cover the screen, first switching the display to this mode if there is
    /// one. DXGI only switches modes for swap chains made with
    /// DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH; the others keep the mode the
    /// display has.
    FullScreen(Option<(u32, u32)>),
    /// Put a full-screen window back as it was.
    Windowed,
    /// Give a window a client area of this size.
    Resize(u32, u32),
}

/// Changes a swap chain's window. user32.rs sets this.
pub type TargetHandler = fn(hwnd: usize, target: WindowTarget);

static TARGET_HANDLER: RwLock<Option<TargetHandler>> = RwLock::new(None);

/// Tells swap chains how to change their windows.
pub fn set_target_handler(handler: TargetHandler) {
    *TARGET_HANDLER
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(handler);
}

/// Asks a swap chain's window to change.
fn change_target(window: usize, target: WindowTarget) {
    let handler = *TARGET_HANDLER
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(handler) = handler {
        handler(window, target);
    }
}

/// DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.
const ALLOW_MODE_SWITCH: u32 = 2;

/// How a swap chain covers the screen: in a display mode of this size if it
/// may switch modes, or in the display's own.
fn full_screen(desc: &SwapChainDesc, width: u32, height: u32) -> WindowTarget {
    let switch = desc.Flags & ALLOW_MODE_SWITCH != 0 && width != 0 && height != 0;
    WindowTarget::FullScreen(switch.then_some((width, height)))
}

/// Gives the display modes DXGI's output lists, as (width, height, refresh
/// rate), smallest first, and the mode the display has now. user32.rs sets
/// this, so DXGI and user32 agree.
pub type ModeProvider = fn() -> (Vec<(u32, u32, u32)>, (u32, u32, u32));

static MODE_PROVIDER: RwLock<Option<ModeProvider>> = RwLock::new(None);

/// Tells DXGI's output which display modes there are.
pub fn set_mode_provider(provider: ModeProvider) {
    *MODE_PROVIDER
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(provider);
}

fn mode_provider() -> Option<ModeProvider> {
    *MODE_PROVIDER.read().unwrap_or_else(PoisonError::into_inner)
}

/// Turns the game's DXBC into Metal Shading Language.
pub type Translator = fn(&[u8]) -> Result<Translated, String>;

static TRANSLATOR: RwLock<Translator> = RwLock::new(shaders::translate);

/// Replaces the shader translator, which is [`shaders::translate`] unless
/// changed. Tests use this to give Metal source directly.
pub fn set_translator(translator: Translator) {
    *TRANSLATOR.write().unwrap_or_else(PoisonError::into_inner) = translator;
}

pub fn exports() -> Vec<Export> {
    macro_rules! export {
        ($dll:literal, $name:ident) => {
            Export {
                dll: $dll,
                name: stringify!($name),
                address: $name as *const () as usize,
            }
        };
    }
    vec![
        export!("d3d11.dll", D3D11CreateDevice),
        export!("d3d11.dll", D3D11CreateDeviceAndSwapChain),
        export!("dxgi.dll", CreateDXGIFactory),
        export!("dxgi.dll", CreateDXGIFactory1),
        export!("dxgi.dll", CreateDXGIFactory2),
        export!("dxgi.dll", DXGIGetDebugInterface1),
        export!("d3d9.dll", D3DPERF_SetOptions),
        export!("d3d9.dll", D3DPERF_BeginEvent),
        export!("d3d9.dll", D3DPERF_EndEvent),
        export!("d3d9.dll", D3DPERF_SetMarker),
        export!("d3d9.dll", D3DPERF_SetRegion),
        export!("d3d9.dll", D3DPERF_QueryRepeatFrame),
        export!("d3d9.dll", D3DPERF_GetStatus),
        export!("d3d9.dll", Direct3DCreate9),
        export!("d3d9.dll", Direct3DCreate9Ex),
    ]
}

pub fn com_classes() -> Vec<ComClass> {
    Vec::new()
}

// ---- Windows results ----

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOTIMPL: i32 = 0x80004001u32 as i32;
const E_NOINTERFACE: i32 = 0x80004002u32 as i32;
const E_POINTER: i32 = 0x80004003u32 as i32;
const E_FAIL: i32 = 0x80004005u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007000Eu32 as i32;
const E_INVALIDARG: i32 = 0x80070057u32 as i32;
const DXGI_ERROR_INVALID_CALL: i32 = 0x887A0001u32 as i32;
const DXGI_ERROR_NOT_FOUND: i32 = 0x887A0002u32 as i32;
const DXGI_ERROR_MORE_DATA: i32 = 0x887A0003u32 as i32;
const DXGI_ERROR_UNSUPPORTED: i32 = 0x887A0004u32 as i32;
const DXGI_ERROR_WAS_STILL_DRAWING: i32 = 0x887A000Au32 as i32;
const DXGI_ERROR_FRAME_STATISTICS_DISJOINT: i32 = 0x887A000Bu32 as i32;
/// A success code: another call is changing the window, so this one didn't.
pub const DXGI_STATUS_MODE_CHANGE_IN_PROGRESS: i32 = 0x087A0008;
pub const DXGI_STATUS_OCCLUDED: i32 = 0x087A0001;
const D3DERR_NOTAVAILABLE: i32 = 0x8876086Au32 as i32;

// ---- Direct3D values ----

const FEATURE_LEVEL_11_0: u32 = 0xb000;

const USAGE_DEFAULT: u32 = 0;
const USAGE_DYNAMIC: u32 = 2;
const USAGE_STAGING: u32 = 3;

const BIND_SHADER_RESOURCE: u32 = 0x8;
const BIND_STREAM_OUTPUT: u32 = 0x10;
const BIND_RENDER_TARGET: u32 = 0x20;
const BIND_DEPTH_STENCIL: u32 = 0x40;
const BIND_UNORDERED_ACCESS: u32 = 0x80;

const MISC_TEXTURECUBE: u32 = 0x4;
const MISC_BUFFER_ALLOW_RAW_VIEWS: u32 = 0x20;
const MISC_BUFFER_STRUCTURED: u32 = 0x40;

const MAP_READ: u32 = 1;
const MAP_WRITE: u32 = 2;
const MAP_READ_WRITE: u32 = 3;
const MAP_WRITE_DISCARD: u32 = 4;
const MAP_WRITE_NO_OVERWRITE: u32 = 5;
const MAP_FLAG_DO_NOT_WAIT: u32 = 0x100000;

const DIM_BUFFER: u32 = 1;
const DIM_TEXTURE1D: u32 = 2;
const DIM_TEXTURE2D: u32 = 3;
const DIM_TEXTURE3D: u32 = 4;

const CLEAR_DEPTH: u32 = 1;
const CLEAR_STENCIL: u32 = 2;

const APPEND_ALIGNED_ELEMENT: u32 = 0xffffffff;

// Shader stages, in the order the context keeps them.
const VS: usize = 0;
const HS: usize = 1;
const DS: usize = 2;
const GS: usize = 3;
const PS: usize = 4;
const CS: usize = 5;

const CB_SLOTS: usize = 14;
const SRV_SLOTS: usize = 128;
const SAMPLER_SLOTS: usize = 16;
const VB_SLOTS: usize = 32;
const RT_SLOTS: usize = 8;
const UAV_SLOTS: usize = 8;

/// Metal's buffer argument table has 31 entries per stage.
const METAL_BUFFERS: usize = 31;
const METAL_TEXTURES: usize = 128;

// ---- Metal values ----

const MTL_STORAGE_PRIVATE: u64 = 2;
const MTL_RESOURCE_SHARED: u64 = 0;
const MTL_RESOURCE_PRIVATE: u64 = 2 << 4;
const MTL_USAGE_SHADER_READ: u64 = 1;
const MTL_USAGE_SHADER_WRITE: u64 = 2;
const MTL_USAGE_RENDER_TARGET: u64 = 4;
const MTL_USAGE_PIXEL_FORMAT_VIEW: u64 = 0x10;

const MTL_TEX_1D: u64 = 0;
const MTL_TEX_1D_ARRAY: u64 = 1;
const MTL_TEX_2D: u64 = 2;
const MTL_TEX_2D_ARRAY: u64 = 3;
const MTL_TEX_2D_MS: u64 = 4;
const MTL_TEX_CUBE: u64 = 5;
const MTL_TEX_CUBE_ARRAY: u64 = 6;
const MTL_TEX_3D: u64 = 7;
const MTL_TEX_2D_MS_ARRAY: u64 = 8;
const MTL_TEX_BUFFER: u64 = 9;

const MTL_LOAD: u64 = 1;
const MTL_CLEAR: u64 = 2;
const MTL_DONT_CARE: u64 = 0;
const MTL_STORE: u64 = 1;
/// Store and resolve, as resolving must leave the multisampled texture as
/// it was, and resolving alone lets Metal throw its samples away.
const MTL_STORE_AND_RESOLVE: u64 = 3;

const MTL_PIXEL_BGRA8: u64 = 80;
const MTL_PIXEL_BGRA8_SRGB: u64 = 81;
const MTL_PIXEL_RGBA8: u64 = 70;
const MTL_PIXEL_RGBA16F: u64 = 115;
const MTL_PIXEL_BGR10A2: u64 = 94;
const MTL_PIXEL_RGBA32U: u64 = 123;
const MTL_PIXEL_RGBA32S: u64 = 124;
const MTL_PIXEL_R32U: u64 = 53;
const MTL_PIXEL_D16: u64 = 250;
const MTL_PIXEL_D32: u64 = 252;
const MTL_PIXEL_D32S8: u64 = 260;
const MTL_PIXEL_X32S8: u64 = 261;

const MTL_BLIT_DEPTH: u64 = 1;
const MTL_BLIT_STENCIL: u64 = 2;

const MTL_VERTEX_FLOAT4: u64 = 31;
const MTL_VERTEX_INT4: u64 = 35;
const MTL_VERTEX_UINT4: u64 = 39;
const MTL_STEP_CONSTANT: u64 = 0;
const MTL_STEP_VERTEX: u64 = 1;
const MTL_STEP_INSTANCE: u64 = 2;

const MTL_CB_COMPLETED: u64 = 4;
const MTL_CB_ERROR: u64 = 5;

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> Id;
}

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[link(name = "MetalFX", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayCopyAllDisplayModes(display: u32, options: Id) -> Id;
    fn CGDisplayCopyDisplayMode(display: u32) -> Id;
    fn CGDisplayModeGetPixelWidth(mode: Id) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: Id) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: Id) -> f64;
    fn CGDisplayModeRelease(mode: Id);
    fn CGColorSpaceCreateWithName(name: Id) -> Id;
    fn CGColorSpaceRelease(space: Id);
    static kCGColorSpaceSRGB: Id;
    static kCGColorSpaceLinearSRGB: Id;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: Id) -> isize;
    fn CFArrayGetValueAtIndex(array: Id, index: isize) -> Id;
    fn CFRelease(object: Id);
}

#[link(name = "objc")]
unsafe extern "C" {
    /// Calls methods that return a large struct, on Intel.
    fn objc_msgSend_stret();
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct MTLOrigin {
    x: usize,
    y: usize,
    z: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct MTLSize {
    width: usize,
    height: usize,
    depth: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NSRange {
    location: usize,
    length: usize,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct MTLViewport {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    znear: f64,
    zfar: f64,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct MTLScissorRect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MTLClearColor {
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// Calls an Objective-C method, like `crate::send!`, but looks up the
/// method's name only once.
macro_rules! msg {
    ($object:expr, $name:literal $(, $argument:expr => $type:ty)*; $result:ty) => {{
        static SELECTOR: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
        let mut selector = SELECTOR.load(Relaxed);
        if selector.is_null() {
            selector = sel_registerName(concat!($name, "\0").as_ptr().cast());
            SELECTOR.store(selector, Relaxed);
        }
        let method: unsafe extern "C" fn(Id, Id $(, $type)*) -> $result =
            transmute(objc_msgSend as *const ());
        method($object, selector $(, $argument)*)
    }};
    ($object:expr, $name:literal $(, $argument:expr => $type:ty)*) => {
        msg!($object, $name $(, $argument => $type)*; Id)
    };
}

/// An Objective-C class, looked up once.
macro_rules! class {
    ($name:literal) => {{
        static CLASS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
        let mut class = CLASS.load(Relaxed);
        if class.is_null() {
            class = objc_getClass(concat!($name, "\0").as_ptr().cast());
            CLASS.store(class, Relaxed);
        }
        class
    }};
}

/// A Metal object we hold a reference to. Metal objects can be used from any
/// thread.
#[derive(Debug, PartialEq, Eq)]
struct Mtl(Id);

unsafe impl Send for Mtl {}
unsafe impl Sync for Mtl {}

impl Mtl {
    /// Takes an object we already own, such as one from a `new...` method.
    fn owned(object: Id) -> Option<Mtl> {
        (!object.is_null()).then_some(Mtl(object))
    }

    /// Keeps an object we don't own, such as an autoreleased one.
    unsafe fn retain(object: Id) -> Option<Mtl> {
        if object.is_null() {
            return None;
        }
        msg!(object, "retain");
        Some(Mtl(object))
    }

    fn id(&self) -> Id {
        self.0
    }
}

impl Clone for Mtl {
    fn clone(&self) -> Self {
        unsafe { msg!(self.0, "retain") };
        Mtl(self.0)
    }
}

impl Drop for Mtl {
    fn drop(&mut self) {
        unsafe { msg!(self.0, "release"; ()) }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Logs a problem once, so it doesn't fill the log every frame.
fn log_once(what: &str) {
    static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut seen = lock(&SEEN);
    if seen
        .get_or_insert_with(HashSet::new)
        .insert(what.to_string())
    {
        crate::log!("d3d11: {what}");
    }
}

/// Whether this is macOS 26 or later.
fn macos_26() -> bool {
    #[repr(C)]
    struct Version(isize, isize, isize);
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| unsafe {
        let info = msg!(class!("NSProcessInfo"), "processInfo"; Id);
        msg!(info, "isOperatingSystemAtLeastVersion:", Version(26, 0, 0) => Version; bool)
    })
}

unsafe fn ns_string(text: Id) -> String {
    crate::objc::to_string(text).unwrap_or_default()
}

unsafe fn error_text(error: Id) -> String {
    crate::objc::error_text(error)
}

/// A quick hasher for keys made of our own hashes and small numbers, which
/// need no defence against chosen collisions.
#[derive(Default)]
struct QuickHasher(u64);

impl QuickHasher {
    fn mix(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for QuickHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.mix(u64::from_le_bytes(*word));
        }
        if !rest.is_empty() {
            let mut last = [0u8; 8];
            last[..rest.len()].copy_from_slice(rest);
            self.mix(u64::from_le_bytes(last));
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.mix(value as u64);
    }

    fn write_u32(&mut self, value: u32) {
        self.mix(value as u64);
    }

    fn write_u64(&mut self, value: u64) {
        self.mix(value);
    }

    fn write_usize(&mut self, value: usize) {
        self.mix(value as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

type QuickMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<QuickHasher>>;

fn hash_of(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Hashes a description's bytes, for ones with floats, which aren't `Hash`.
/// Only for structs of 4-byte fields, which have no padding to read.
fn hash_bytes<T: Copy>(value: &T) -> u64 {
    const { assert!(size_of::<T>().is_multiple_of(4)) };
    let bytes =
        unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) };
    hash_of(bytes)
}

/// Draws and dispatches since the last Present, for the frame log.
static FRAME_DRAWS: AtomicU32 = AtomicU32::new(0);
/// Metal encoders begun since the last Present: render passes, blits and
/// compute passes, then staged draws, for the frame log and JUSTONMAC_LOG.
static FRAME_ENCODERS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
const COUNT_RENDER: usize = 0;
const COUNT_BLIT: usize = 1;
const COUNT_COMPUTE: usize = 2;
const COUNT_STAGED: usize = 3;

fn count(what: usize) {
    FRAME_ENCODERS[what].fetch_add(1, Relaxed);
}

/// Render passes since the last Present that draw into the same targets as
/// the pass before them, which something else ended, then how many of them
/// each [`Broke`] ended, for JUSTONMAC_LOG.
static FRAME_AGAIN: [AtomicU32; 6] = [const { AtomicU32::new(0) }; 6];

/// What ended a render pass that a later one carries on.
#[derive(Clone, Copy)]
enum Broke {
    Blit = 1,
    Compute = 2,
    Clear = 4,
    /// A pass of its own, such as a resolve.
    Other = 8,
    /// Sending the command buffer.
    Flush = 16,
}

/// Time the game's threads waited for shaders and pipelines to compile
/// since the last Present, in nanoseconds.
static FRAME_WAIT_NS: AtomicU64 = AtomicU64::new(0);

/// Time the GPU was busy with command buffers that finished since the last
/// Present, in nanoseconds. Command buffers that overlap count once.
static FRAME_GPU_NS: AtomicU64 = AtomicU64::new(0);

/// How many draws to encode before sending them at the next pass.
/// How many draws go to the GPU together, at most, before the next pass:
/// `JUSTONMAC_D3D11_FLUSH_DRAWS`, or 100. Sending them as they're encoded
/// lets the GPU work on a frame while the rest is encoded, rather than
/// after.
fn flush_draws() -> u32 {
    static DRAWS: OnceLock<u32> = OnceLock::new();
    *DRAWS.get_or_init(|| {
        std::env::var("JUSTONMAC_D3D11_FLUSH_DRAWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100)
    })
}

thread_local! {
    /// Whether this is a background compile thread, whose waits don't
    /// hold up a frame.
    static COMPILE_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// On an encoding thread, its worker's address, as it can't wait for
    /// itself. 0 on other threads.
    static ENCODER_THREAD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// On an encoding thread, the references its calls unbound in this
    /// batch, for the game's threads to let go of: see [`bury`].
    static GRAVES: std::cell::RefCell<Vec<Grave>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A reference of ours, of any type, waiting to be let go of.
struct Grave(NonNull<Header>);

// SAFETY: as for `Ref`.
unsafe impl Send for Grave {}

impl Drop for Grave {
    fn drop(&mut self) {
        // The same as dropping the `Ref` it was, which only needs the header.
        drop(Ref::<Header>(self.0));
    }
}

/// Lets go of a reference the bindings no longer hold. On an encoding
/// thread it waits for the game's threads, as letting go there costs that
/// thread a lot: the game's thread added the reference just before, and
/// the count moves between the cores. They let go at Present and Flush.
fn bury<T>(reference: Ref<T>) {
    if ENCODER_THREAD.get() == 0 {
        return drop(reference);
    }
    let reference = ManuallyDrop::new(reference);
    GRAVES.with_borrow_mut(|graves| graves.push(Grave(reference.0.cast())));
}

/// Runs `work`, counting its time as waiting for a compile.
fn compile_wait<T>(work: impl FnOnce() -> T) -> T {
    if COMPILE_THREAD.get() {
        return work();
    }
    let start = Instant::now();
    let result = work();
    FRAME_WAIT_NS.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
    result
}

/// The frame log that JUSTONMAC_FRAMES names. See frames.rs.
fn frame_log() -> Option<&'static Mutex<crate::frames::FrameLog>> {
    static LOG: OnceLock<Option<Mutex<crate::frames::FrameLog>>> = OnceLock::new();
    LOG.get_or_init(|| {
        let path = std::env::var_os("JUSTONMAC_FRAMES").filter(|p| !p.is_empty())?;
        match crate::frames::FrameLog::create(Path::new(&path)) {
            Ok(log) => Some(Mutex::new(log)),
            Err(error) => {
                crate::log!("d3d11: can't write the frame log: {error}");
                None
            }
        }
    })
    .as_ref()
}

fn now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

// ---- Interface identifiers ----

const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> Guid {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    let c = c.to_le_bytes();
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

pub const IID_IUNKNOWN: Guid = guid(0x00000000, 0x0000, 0x0000, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub const IID_D3D11_DEVICE_CHILD: Guid = guid(
    0x1841e5c8,
    0x16b0,
    0x489b,
    [0xbc, 0xc8, 0x44, 0xcf, 0xb0, 0xd5, 0xde, 0xae],
);
pub const IID_D3D11_DEPTH_STENCIL_STATE: Guid = guid(
    0x03823efb,
    0x8d8f,
    0x4e1c,
    [0x9a, 0xa2, 0xf6, 0x4b, 0xb2, 0xcb, 0xfd, 0xf1],
);
pub const IID_D3D11_BLEND_STATE: Guid = guid(
    0x75b68faa,
    0x347d,
    0x4159,
    [0x8f, 0x45, 0xa0, 0x64, 0x0f, 0x01, 0xcd, 0x9a],
);
pub const IID_D3D11_RASTERIZER_STATE: Guid = guid(
    0x9bb4ab81,
    0xab1a,
    0x4d8f,
    [0xb5, 0x06, 0xfc, 0x04, 0x20, 0x0b, 0x6e, 0xe7],
);
pub const IID_D3D11_RESOURCE: Guid = guid(
    0xdc8e63f3,
    0xd12b,
    0x4952,
    [0xb4, 0x7b, 0x5e, 0x45, 0x02, 0x6a, 0x86, 0x2d],
);
pub const IID_D3D11_BUFFER: Guid = guid(
    0x48570b85,
    0xd1ee,
    0x4fcd,
    [0xa2, 0x50, 0xeb, 0x35, 0x07, 0x22, 0xb0, 0x37],
);
pub const IID_D3D11_TEXTURE1D: Guid = guid(
    0xf8fb5c27,
    0xc6b3,
    0x4f75,
    [0xa4, 0xc8, 0x43, 0x9a, 0xf2, 0xef, 0x56, 0x4c],
);
pub const IID_D3D11_TEXTURE2D: Guid = guid(
    0x6f15aaf2,
    0xd208,
    0x4e89,
    [0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c],
);
pub const IID_D3D11_TEXTURE3D: Guid = guid(
    0x037e866e,
    0xf56d,
    0x4357,
    [0xa8, 0xaf, 0x9d, 0xab, 0xbe, 0x6e, 0x25, 0x0e],
);
pub const IID_D3D11_VIEW: Guid = guid(
    0x839d1216,
    0xbb2e,
    0x412b,
    [0xb7, 0xf4, 0xa9, 0xdb, 0xeb, 0xe0, 0x8e, 0xd1],
);
pub const IID_D3D11_SHADER_RESOURCE_VIEW: Guid = guid(
    0xb0e06fe0,
    0x8192,
    0x4e1a,
    [0xb1, 0xca, 0x36, 0xd7, 0x41, 0x47, 0x10, 0xb2],
);
pub const IID_D3D11_RENDER_TARGET_VIEW: Guid = guid(
    0xdfdba067,
    0x0b8d,
    0x4865,
    [0x87, 0x5b, 0xd7, 0xb4, 0x51, 0x6c, 0xc1, 0x64],
);
pub const IID_D3D11_DEPTH_STENCIL_VIEW: Guid = guid(
    0x9fdac92a,
    0x1876,
    0x48c3,
    [0xaf, 0xad, 0x25, 0xb9, 0x4f, 0x84, 0xa9, 0xb6],
);
pub const IID_D3D11_UNORDERED_ACCESS_VIEW: Guid = guid(
    0x28acf509,
    0x7f5c,
    0x48f6,
    [0x86, 0x11, 0xf3, 0x16, 0x01, 0x0a, 0x63, 0x80],
);
pub const IID_D3D11_VERTEX_SHADER: Guid = guid(
    0x3b301d64,
    0xd678,
    0x4289,
    [0x88, 0x97, 0x22, 0xf8, 0x92, 0x8b, 0x72, 0xf3],
);
pub const IID_D3D11_HULL_SHADER: Guid = guid(
    0x8e5c6061,
    0x628a,
    0x4c8e,
    [0x82, 0x64, 0xbb, 0xe4, 0x5c, 0xb3, 0xd5, 0xdd],
);
pub const IID_D3D11_DOMAIN_SHADER: Guid = guid(
    0xf582c508,
    0x0f36,
    0x490c,
    [0x99, 0x77, 0x31, 0xee, 0xce, 0x26, 0x8c, 0xfa],
);
pub const IID_D3D11_GEOMETRY_SHADER: Guid = guid(
    0x38325b96,
    0xeffb,
    0x4022,
    [0xba, 0x02, 0x2e, 0x79, 0x5b, 0x70, 0x27, 0x5c],
);
pub const IID_D3D11_PIXEL_SHADER: Guid = guid(
    0xea82e40d,
    0x51dc,
    0x4f33,
    [0x93, 0xd4, 0xdb, 0x7c, 0x91, 0x25, 0xae, 0x8c],
);
pub const IID_D3D11_COMPUTE_SHADER: Guid = guid(
    0x4f5b196e,
    0xc2bd,
    0x495e,
    [0xbd, 0x01, 0x1f, 0xde, 0xd3, 0x8e, 0x49, 0x69],
);
pub const IID_D3D11_INPUT_LAYOUT: Guid = guid(
    0xe4819ddc,
    0x4cf0,
    0x4025,
    [0xbd, 0x26, 0x5d, 0xe8, 0x2a, 0x3e, 0x07, 0xb7],
);
pub const IID_D3D11_SAMPLER_STATE: Guid = guid(
    0xda6fea51,
    0x564c,
    0x4487,
    [0x98, 0x10, 0xf0, 0xd0, 0xf9, 0xb4, 0xe3, 0xa5],
);
pub const IID_D3D11_ASYNCHRONOUS: Guid = guid(
    0x4b35d0cd,
    0x1e15,
    0x4258,
    [0x9c, 0x98, 0x1b, 0x13, 0x33, 0xf6, 0xdd, 0x3b],
);
pub const IID_D3D11_QUERY: Guid = guid(
    0xd6c00747,
    0x87b7,
    0x425e,
    [0xb8, 0x4d, 0x44, 0xd1, 0x08, 0x56, 0x0a, 0xfd],
);
pub const IID_D3D11_PREDICATE: Guid = guid(
    0x9eb576dd,
    0x9f77,
    0x4d86,
    [0x81, 0xaa, 0x8b, 0xab, 0x5f, 0xe4, 0x90, 0xe2],
);
pub const IID_D3D11_CLASS_LINKAGE: Guid = guid(
    0xddf57cba,
    0x9543,
    0x46e4,
    [0xa1, 0x2b, 0xf2, 0x07, 0xa0, 0xfe, 0x7f, 0xed],
);
pub const IID_D3D11_COMMAND_LIST: Guid = guid(
    0xa24bc4d1,
    0x769e,
    0x43f7,
    [0x80, 0x13, 0x98, 0xff, 0x56, 0x6c, 0x18, 0xe2],
);
pub const IID_D3D11_DEVICE_CONTEXT: Guid = guid(
    0xc0bfa96c,
    0xe089,
    0x44fb,
    [0x8e, 0xaf, 0x26, 0xf8, 0x79, 0x61, 0x90, 0xda],
);
pub const IID_D3D11_DEVICE: Guid = guid(
    0xdb6f6ddb,
    0xac77,
    0x4e88,
    [0x82, 0x53, 0x81, 0x9d, 0xf9, 0xbb, 0xf1, 0x40],
);
pub const IID_DXGI_OBJECT: Guid = guid(
    0xaec22fb8,
    0x76f3,
    0x4639,
    [0x9b, 0xe0, 0x28, 0xeb, 0x43, 0xa6, 0x7a, 0x2e],
);
pub const IID_DXGI_DEVICE_SUB_OBJECT: Guid = guid(
    0x3d3e0379,
    0xf9de,
    0x4d58,
    [0xbb, 0x6c, 0x18, 0xd6, 0x29, 0x92, 0xf1, 0xa6],
);
pub const IID_DXGI_FACTORY: Guid = guid(
    0x7b7166ec,
    0x21c7,
    0x44ae,
    [0xb2, 0x1a, 0xc9, 0xae, 0x32, 0x1a, 0xe3, 0x69],
);
pub const IID_DXGI_FACTORY1: Guid = guid(
    0x770aae78,
    0xf26f,
    0x4dba,
    [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
);
pub const IID_DXGI_ADAPTER: Guid = guid(
    0x2411e7e1,
    0x12ac,
    0x4ccf,
    [0xbd, 0x14, 0x97, 0x98, 0xe8, 0x53, 0x4d, 0xc0],
);
pub const IID_DXGI_ADAPTER1: Guid = guid(
    0x29038f61,
    0x3839,
    0x4626,
    [0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05],
);
pub const IID_DXGI_OUTPUT: Guid = guid(
    0xae02eedb,
    0xc735,
    0x4690,
    [0x8d, 0x52, 0x5a, 0x8d, 0xc2, 0x02, 0x13, 0xaa],
);
pub const IID_DXGI_SWAP_CHAIN: Guid = guid(
    0x310d36a0,
    0xd2e7,
    0x4c0a,
    [0xaa, 0x04, 0x6a, 0x9d, 0x23, 0xb8, 0x88, 0x6a],
);
pub const IID_DXGI_DEVICE: Guid = guid(
    0x54ec77fa,
    0x1377,
    0x44e6,
    [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c],
);
pub const IID_DXGI_DEVICE1: Guid = guid(
    0x77db970f,
    0x6276,
    0x48ba,
    [0xba, 0x28, 0x07, 0x01, 0x43, 0xb4, 0x39, 0x2c],
);

// ---- COM objects ----

/// A table of methods, in the order the interface declares them.
#[repr(transparent)]
struct Vtbl<const N: usize>([*const c_void; N]);

unsafe impl<const N: usize> Sync for Vtbl<N> {}

impl<const N: usize> Vtbl<N> {
    fn ptr(&'static self) -> *const c_void {
        self.0.as_ptr().cast()
    }
}

/// Data the game attached to an object with `SetPrivateData`.
enum Private {
    Data(Vec<u8>),
    /// Shared, so `GetPrivateData` can keep it alive past the lock without
    /// running the game's `AddRef` under it.
    Interface(Arc<Unknown>),
}

/// A reference to someone's COM object, released when dropped.
struct Unknown(*mut c_void);

// COM objects that are private data can be used from any thread.
unsafe impl Send for Unknown {}
unsafe impl Sync for Unknown {}

impl Drop for Unknown {
    fn drop(&mut self) {
        // The game's code doesn't run on an encoding thread, which has no
        // TEB and may hold the context's lock. The game's own threads
        // release it later, in `release_game_objects`.
        let worker = ENCODER_THREAD.get();
        if worker != 0 {
            // SAFETY: the thread holds its worker while it runs.
            let worker = unsafe { &*(worker as *const Worker) };
            lock(&worker.game_releases).push(self.0 as usize);
            worker.releases_waiting.store(true, Release);
            return;
        }
        unsafe { release_unknown(self.0) };
    }
}

/// The game's objects that a context's encoding thread let go of, and our
/// references it unbound, to release on the game's thread. This can free
/// any of our objects, the context too, so it comes last in a call.
fn release_game_objects(context: &Context) {
    let Some(worker) = &context.worker else {
        return;
    };
    take_game_releases(worker).let_go();
}

/// What an encoding thread left for the game's threads to let go of.
#[derive(Default)]
struct Released {
    objects: Vec<usize>,
    graves: Vec<Grave>,
}

impl Released {
    fn let_go(self) {
        drop(self.graves);
        for object in self.objects {
            unsafe { release_unknown(object as *mut c_void) };
        }
    }
}

fn take_game_releases(worker: &Worker) -> Released {
    if ENCODER_THREAD.get() != 0 {
        return Released::default();
    }
    let mut released = take_orphans();
    if worker.releases_waiting.swap(false, Acquire) {
        released.objects.append(&mut lock(&worker.game_releases));
        // Drained, so the thread keeps the list's memory.
        released.graves = lock(&worker.graves).drain(..).collect();
    }
    released
}

/// Whether the immediate context `context` has an encoding thread. For
/// tests.
///
/// # Safety
/// `context` is an immediate ID3D11DeviceContext.
pub unsafe fn has_encoding_thread(context: *mut c_void) -> bool {
    unsafe { (*context.cast::<Context>()).worker.is_some() }
}

/// What [`when_frames_wait`] runs.
static FRAME_WAIT: Mutex<Option<Box<dyn FnMut() + Send>>> = Mutex::new(None);
static FRAME_WAIT_SET: AtomicBool = AtomicBool::new(false);

/// Runs `work` each time a Present on the game's thread starts to wait for
/// an earlier frame's GPU work. For tests.
pub fn when_frames_wait(work: impl FnMut() + Send + 'static) {
    *lock(&FRAME_WAIT) = Some(Box::new(work));
    FRAME_WAIT_SET.store(true, Relaxed);
}

fn frame_waits() {
    if FRAME_WAIT_SET.load(Relaxed)
        && let Some(work) = lock(&FRAME_WAIT).as_mut()
    {
        work();
    }
}

/// A hold on the GPU from [`hold_gpu`], until it opens. For tests.
pub struct GpuGate(Mtl);

impl GpuGate {
    /// Lets the GPU go on.
    pub fn open(&self) {
        unsafe { msg!(self.0.id(), "setSignaledValue:", 1u64 => u64; ()) };
    }
}

/// Makes the GPU wait, before what the immediate context `context` sends
/// after this, until the gate opens. For tests.
///
/// # Safety
/// `context` is an immediate ID3D11DeviceContext.
pub unsafe fn hold_gpu(context: *mut c_void) -> GpuGate {
    let context = unsafe { &*context.cast::<Context>() };
    let device = context.device.gpu.device;
    let event = Mtl::owned(unsafe { msg!(device, "newSharedEvent") }).expect("an event");
    let gate = event.clone();
    context.run_once(move |imm| {
        imm.exec(|ex, _| unsafe {
            ex.flush_clears();
            ex.end_encoder();
            msg!(ex.commands(), "encodeWaitForEvent:value:", gate.id() => Id, 1u64 => u64; ());
        })
    });
    GpuGate(event)
}

/// The game's objects that encoding threads let go of as they ended, for
/// the next game thread that looks.
static ORPHANED_RELEASES: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static ORPHANS_WAITING: AtomicBool = AtomicBool::new(false);

fn take_orphans() -> Released {
    if ENCODER_THREAD.get() != 0 || !ORPHANS_WAITING.swap(false, Acquire) {
        return Released::default();
    }
    Released {
        objects: std::mem::take(&mut *lock(&ORPHANED_RELEASES)),
        graves: Vec::new(),
    }
}

/// Releases the game's objects that ended encoding threads left. user32.rs
/// calls this on the game's main thread as it checks for messages.
pub fn release_orphans() {
    take_orphans().let_go();
}

/// How many unbound references an encoding thread keeps for the game's
/// threads before it lets go of them itself, for games that rarely call
/// Present or Flush.
const MAX_GRAVES: usize = 1 << 16;

/// The start of every COM object here.
#[repr(C)]
struct Header {
    vtbl: *const c_void,
    refs: AtomicU32,
    /// Frees the whole object when the last reference goes.
    free: unsafe fn(*mut Header),
    /// The interfaces it has, besides IUnknown.
    iids: &'static [Guid],
    private: Mutex<Vec<(Guid, Private)>>,
    /// The references the game holds: those it was given, and those it
    /// added through the object's methods, less those it released.
    game: AtomicU32,
}

impl Header {
    fn new<T>(vtbl: *const c_void, iids: &'static [Guid]) -> Header {
        Header {
            vtbl,
            refs: AtomicU32::new(1),
            free: free_object::<T>,
            iids,
            private: Mutex::new(Vec::new()),
            game: AtomicU32::new(0),
        }
    }
}

unsafe fn free_object<T>(object: *mut Header) {
    drop(Box::from_raw(object.cast::<T>()));
}

/// A counted reference to one of our COM objects, whose first field is a
/// [`Header`].
struct Ref<T>(NonNull<T>);

unsafe impl<T> Send for Ref<T> {}
unsafe impl<T> Sync for Ref<T> {}

impl<T> Ref<T> {
    /// Makes a new object. Its count starts at 1, for this reference.
    fn new(object: T) -> Ref<T> {
        Ref(NonNull::from(Box::leak(Box::new(object))))
    }

    /// Adds a reference to an object the game passed in.
    unsafe fn from_raw(object: *mut T) -> Option<Ref<T>> {
        let object = NonNull::new(object)?;
        add_ref_counted(object.as_ptr().cast());
        Some(Ref(object))
    }

    /// Gives this reference to the game.
    fn into_raw(self) -> *mut T {
        let object = self.0.as_ptr();
        if let Some(internal) = unsafe { internal_refs(object.cast()) } {
            *lock(internal) -= 1;
        }
        unsafe { note_game_ref(object.cast(), true) };
        std::mem::forget(self);
        object
    }

    fn ptr(&self) -> *mut T {
        self.0.as_ptr()
    }

    fn header(&self) -> &Header {
        unsafe { &*self.0.as_ptr().cast::<Header>() }
    }
}

impl<T> Deref for Ref<T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { self.0.as_ref() }
    }
}

impl<T> Clone for Ref<T> {
    fn clone(&self) -> Self {
        unsafe { add_ref_counted(self.0.as_ptr().cast()) };
        Ref(self.0)
    }
}

impl<T> Drop for Ref<T> {
    fn drop(&mut self) {
        let object: *mut Header = self.0.as_ptr().cast();
        unsafe {
            let Some(internal) = internal_refs(object) else {
                release(object);
                return;
            };
            let mut internal = lock(internal);
            *internal -= 1;
            let left = (*object).refs.fetch_sub(1, AcqRel) - 1;
            drop(internal);
            if left == 0 {
                ((*object).free)(object);
            }
        }
    }
}

/// For a device, how many of its references are [`Ref`]s here, not the
/// game's. They change together with its count, under this lock.
unsafe fn internal_refs<'a>(object: *mut Header) -> Option<&'a Mutex<u32>> {
    ((*object).vtbl == DEVICE_VTBL.ptr()).then(|| &(*object.cast::<Device>()).internal)
}

/// Adds a reference that a [`Ref`] holds.
unsafe fn add_ref_counted(object: *mut Header) {
    match internal_refs(object) {
        Some(internal) => {
            let mut internal = lock(internal);
            add_ref(object);
            *internal += 1;
        }
        None => {
            add_ref(object);
        }
    }
}

impl<T> PartialEq for Ref<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

/// Returns a new reference to the game through `out`, or null.
unsafe fn give<T>(out: *mut *mut T, object: Option<&Ref<T>>) {
    if !out.is_null() {
        *out = object.map_or(null_mut(), |object| object.clone().into_raw());
    }
}

unsafe fn release_unknown(object: *mut c_void) {
    if !object.is_null() {
        let vtbl = *(object as *const *const usize);
        let release: unsafe extern "win64" fn(*mut c_void) -> u32 = transmute(*vtbl.add(2));
        release(object);
    }
}

unsafe fn add_ref_unknown(object: *mut c_void) {
    if !object.is_null() {
        let vtbl = *(object as *const *const usize);
        let add_ref: unsafe extern "win64" fn(*mut c_void) -> u32 = transmute(*vtbl.add(1));
        add_ref(object);
    }
}

unsafe extern "win64" fn query_interface(
    this: *mut Header,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    if iid.is_null() {
        return E_POINTER;
    }
    if *iid == IID_IUNKNOWN || (*this).iids.contains(&*iid) {
        note_game_ref(this, true);
        add_ref(this);
        *out = this.cast();
        return S_OK;
    }
    log_once(&format!("no interface {:02x?}", *iid));
    E_NOINTERFACE
}

unsafe extern "win64" fn add_ref(this: *mut Header) -> u32 {
    (*this).refs.fetch_add(1, Relaxed) + 1
}

/// AddRef, as the game calls it.
unsafe extern "win64" fn game_add_ref(this: *mut Header) -> u32 {
    note_game_ref(this, true);
    add_ref(this)
}

/// Release, as the game calls it.
unsafe extern "win64" fn game_release(this: *mut Header) -> u32 {
    note_game_ref(this, false);
    release(this)
}

/// Counts a reference the game gains or lets go of, and for a view, whether
/// the game holds any view of its resource.
unsafe fn note_game_ref(object: *mut Header, gained: bool) {
    let game = &(*object).game;
    let before = match gained {
        true => game.fetch_add(1, Relaxed),
        false => game
            .try_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1)))
            .unwrap_or(0),
    };
    let vtbl = (*object).vtbl;
    let is_view = [&SRV_VTBL, &RTV_VTBL, &DSV_VTBL, &UAV_VTBL]
        .iter()
        .any(|table| table.ptr() == vtbl);
    if is_view {
        let view = &*object.cast::<View>();
        let views = &view.resource.game_views;
        match (gained, before) {
            (true, 0) => {
                views.fetch_add(1, Relaxed);
            }
            (false, 1) => {
                let _ = views.try_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1)));
            }
            _ => {}
        }
    }
}

unsafe extern "win64" fn release(this: *mut Header) -> u32 {
    let left = (*this).refs.fetch_sub(1, AcqRel) - 1;
    if left == 0 {
        ((*this).free)(this);
    }
    left
}

unsafe fn get_private(
    header: &Header,
    guid: *const Guid,
    size: *mut u32,
    data: *mut c_void,
) -> i32 {
    if guid.is_null() || size.is_null() {
        return E_INVALIDARG;
    }
    let private = lock(&header.private);
    let Some((_, value)) = private.iter().find(|(id, _)| *id == *guid) else {
        *size = 0;
        return DXGI_ERROR_NOT_FOUND;
    };
    let needed = match value {
        Private::Data(bytes) => bytes.len(),
        Private::Interface(_) => size_of::<usize>(),
    } as u32;
    if data.is_null() {
        *size = needed;
        return S_OK;
    }
    if *size < needed {
        *size = needed;
        return DXGI_ERROR_MORE_DATA;
    }
    *size = needed;
    let object = match value {
        Private::Data(bytes) => {
            ptr::copy_nonoverlapping(bytes.as_ptr(), data.cast(), bytes.len());
            return S_OK;
        }
        // Kept alive by this clone if another thread replaces it.
        Private::Interface(object) => object.clone(),
    };
    // The object's AddRef is the game's code, which may use this object's
    // private data, so it runs after unlocking, as does the clone's Release.
    drop(private);
    add_ref_unknown(object.0);
    *data.cast::<*mut c_void>() = object.0;
    S_OK
}

unsafe fn set_private(header: &Header, guid: *const Guid, value: Option<Private>) -> i32 {
    if guid.is_null() {
        return E_INVALIDARG;
    }
    let old = {
        let mut private = lock(&header.private);
        let old = private
            .iter()
            .position(|(id, _)| *id == *guid)
            .map(|at| private.remove(at));
        if let Some(value) = value {
            private.push((*guid, value));
        }
        old
    };
    // Releasing an interface runs the game's code, which may set private
    // data on this object again, so it happens after unlocking.
    drop(old);
    S_OK
}

unsafe extern "win64" fn child_get_private_data(
    this: *mut Child,
    guid: *const Guid,
    size: *mut u32,
    data: *mut c_void,
) -> i32 {
    get_private(&(*this).head, guid, size, data)
}

unsafe extern "win64" fn child_set_private_data(
    this: *mut Child,
    guid: *const Guid,
    size: u32,
    data: *const c_void,
) -> i32 {
    let value = (!data.is_null() && size > 0).then(|| {
        Private::Data(std::slice::from_raw_parts(data.cast::<u8>(), size as usize).to_vec())
    });
    set_private(&(*this).head, guid, value)
}

unsafe extern "win64" fn child_set_private_data_interface(
    this: *mut Child,
    guid: *const Guid,
    object: *mut c_void,
) -> i32 {
    add_ref_unknown(object);
    set_private(
        &(*this).head,
        guid,
        (!object.is_null()).then(|| Private::Interface(Arc::new(Unknown(object)))),
    )
}

/// The start of every object a device makes.
#[repr(C)]
struct Child {
    head: Header,
    device: Ref<Device>,
}

unsafe extern "win64" fn child_get_device(this: *mut Child, out: *mut *mut Device) {
    give(out, Some(&(*this).device));
}

/// The first seven methods of every ID3D11DeviceChild.
macro_rules! child_methods {
    () => {
        [
            query_interface as *const c_void,
            game_add_ref as *const c_void,
            game_release as *const c_void,
            child_get_device as *const c_void,
            child_get_private_data as *const c_void,
            child_set_private_data as *const c_void,
            child_set_private_data_interface as *const c_void,
        ]
    };
}

/// Joins the shared methods with an object's own ones into one table.
macro_rules! vtbl {
    ($first:expr; $($method:expr),* $(,)?) => {{
        const FIRST: [*const c_void; 7] = $first;
        const REST: &[*const c_void] = &[$($method as *const c_void),*];
        let mut all = [ptr::null::<c_void>(); 7 + REST.len()];
        let mut i = 0;
        while i < 7 {
            all[i] = FIRST[i];
            i += 1;
        }
        while i < all.len() {
            all[i] = REST[i - 7];
            i += 1;
        }
        Vtbl(all)
    }};
}

// ---- Formats ----

const F_TYPELESS: u32 = 1;
const F_DEPTH: u32 = 2;
const F_STENCIL: u32 = 4;
/// Integer formats, which can't be blended or filtered.
const F_INT: u32 = 8;
const F_SRGB: u32 = 16;
/// Block-compressed.
const F_BC: u32 = 32;
/// Can't be drawn into.
const F_NO_RT: u32 = 64;
/// Has no alpha channel, so alpha reads as 1.
const F_NO_ALPHA: u32 = 128;

/// How Metal stores a DXGI format.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Fmt {
    dxgi: u32,
    /// The MTLPixelFormat, or 0 if Metal has none.
    mtl: u64,
    /// Bytes per pixel, or per 4x4 block if compressed.
    bytes: u32,
    /// 4 for compressed formats, otherwise 1.
    block: u32,
    flags: u32,
}

impl Fmt {
    fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }
}

fn fmt(dxgi: u32) -> Fmt {
    const T: u32 = F_TYPELESS;
    const I: u32 = F_INT;
    let (mtl, bytes, block, flags) = match dxgi {
        1 => (125, 16, 1, T),
        2 => (125, 16, 1, 0),
        3 => (123, 16, 1, I),
        4 => (124, 16, 1, I),
        5 | 6 => (0, 12, 1, F_NO_RT),
        7 | 8 => (0, 12, 1, F_NO_RT | I),
        9 => (115, 8, 1, T),
        10 => (115, 8, 1, 0),
        11 => (110, 8, 1, 0),
        12 => (113, 8, 1, I),
        13 => (112, 8, 1, 0),
        14 => (114, 8, 1, I),
        15 => (105, 8, 1, T),
        16 => (105, 8, 1, 0),
        17 => (103, 8, 1, I),
        18 => (104, 8, 1, I),
        19 => (MTL_PIXEL_D32S8, 8, 1, T | F_DEPTH | F_STENCIL),
        20 => (MTL_PIXEL_D32S8, 8, 1, F_DEPTH | F_STENCIL),
        21 => (MTL_PIXEL_D32S8, 8, 1, F_DEPTH),
        22 => (MTL_PIXEL_X32S8, 8, 1, F_STENCIL | I),
        23 => (90, 4, 1, T),
        24 => (90, 4, 1, 0),
        25 => (91, 4, 1, I),
        26 => (92, 4, 1, 0),
        27 => (70, 4, 1, T),
        28 => (70, 4, 1, 0),
        29 => (71, 4, 1, F_SRGB),
        30 => (73, 4, 1, I),
        31 => (72, 4, 1, 0),
        32 => (74, 4, 1, I),
        33 => (65, 4, 1, T),
        34 => (65, 4, 1, 0),
        35 => (60, 4, 1, 0),
        36 => (63, 4, 1, I),
        37 => (62, 4, 1, 0),
        38 => (64, 4, 1, I),
        39 => (55, 4, 1, T),
        40 => (MTL_PIXEL_D32, 4, 1, F_DEPTH),
        41 => (55, 4, 1, 0),
        42 => (53, 4, 1, I),
        43 => (54, 4, 1, I),
        // Apple's GPUs have no 24-bit depth, so it's 32-bit float.
        44 => (MTL_PIXEL_D32S8, 4, 1, T | F_DEPTH | F_STENCIL),
        45 => (MTL_PIXEL_D32S8, 4, 1, F_DEPTH | F_STENCIL),
        46 => (MTL_PIXEL_D32S8, 4, 1, F_DEPTH),
        47 => (MTL_PIXEL_X32S8, 4, 1, F_STENCIL | I),
        48 => (30, 2, 1, T),
        49 => (30, 2, 1, 0),
        50 => (33, 2, 1, I),
        51 => (32, 2, 1, 0),
        52 => (34, 2, 1, I),
        53 => (25, 2, 1, T),
        54 => (25, 2, 1, 0),
        55 => (MTL_PIXEL_D16, 2, 1, F_DEPTH),
        56 => (20, 2, 1, 0),
        57 => (23, 2, 1, I),
        58 => (22, 2, 1, 0),
        59 => (24, 2, 1, I),
        60 => (10, 1, 1, T),
        61 => (10, 1, 1, 0),
        62 => (13, 1, 1, I),
        63 => (12, 1, 1, 0),
        64 => (14, 1, 1, I),
        65 => (1, 1, 1, 0),
        67 => (93, 4, 1, F_NO_RT),
        68 => (241, 4, 1, F_NO_RT),
        69 => (240, 4, 1, F_NO_RT),
        70 => (130, 8, 4, F_BC | T),
        71 => (130, 8, 4, F_BC),
        72 => (131, 8, 4, F_BC | F_SRGB),
        73 => (132, 16, 4, F_BC | T),
        74 => (132, 16, 4, F_BC),
        75 => (133, 16, 4, F_BC | F_SRGB),
        76 => (134, 16, 4, F_BC | T),
        77 => (134, 16, 4, F_BC),
        78 => (135, 16, 4, F_BC | F_SRGB),
        79 => (140, 8, 4, F_BC | T),
        80 => (140, 8, 4, F_BC),
        81 => (141, 8, 4, F_BC),
        82 => (142, 16, 4, F_BC | T),
        83 => (142, 16, 4, F_BC),
        84 => (143, 16, 4, F_BC),
        85 => (40, 2, 1, F_NO_ALPHA),
        86 => (43, 2, 1, 0),
        87 => (80, 4, 1, 0),
        88 => (80, 4, 1, F_NO_ALPHA),
        89 => (90, 4, 1, 0),
        90 => (80, 4, 1, T),
        91 => (81, 4, 1, F_SRGB),
        92 => (80, 4, 1, T | F_NO_ALPHA),
        93 => (81, 4, 1, F_SRGB | F_NO_ALPHA),
        94 => (151, 16, 4, F_BC | T),
        95 => (151, 16, 4, F_BC),
        96 => (150, 16, 4, F_BC),
        97 => (152, 16, 4, F_BC | T),
        98 => (152, 16, 4, F_BC),
        99 => (153, 16, 4, F_BC | F_SRGB),
        115 => (42, 2, 1, 0),
        _ => (0, 0, 1, 0),
    };
    let flags = if block == 4 { flags | F_NO_RT } else { flags };
    Fmt {
        dxgi,
        mtl,
        bytes,
        block,
        flags,
    }
}

/// The Metal format for a texture, which depends on whether it's a depth
/// buffer when its format is typeless.
fn texture_pixel(format: u32, bind: u32) -> u64 {
    let depth = bind & BIND_DEPTH_STENCIL != 0;
    match format {
        39 if depth => MTL_PIXEL_D32,
        53 if depth => MTL_PIXEL_D16,
        19 | 44 if depth => MTL_PIXEL_D32S8,
        19 => 103,
        44 => MTL_PIXEL_R32U,
        _ => fmt(format).mtl,
    }
}

fn is_depth_pixel(pixel: u64) -> bool {
    matches!(pixel, MTL_PIXEL_D16 | MTL_PIXEL_D32 | MTL_PIXEL_D32S8)
}

fn has_stencil_pixel(pixel: u64) -> bool {
    pixel == MTL_PIXEL_D32S8
}

/// The Metal format for a view of a texture stored as `texture`.
fn view_pixel(texture: u64, format: u32) -> u64 {
    if is_depth_pixel(texture) {
        let info = fmt(format);
        if info.has(F_STENCIL) && !info.has(F_DEPTH) && texture == MTL_PIXEL_D32S8 {
            return MTL_PIXEL_X32S8;
        }
        return texture;
    }
    match fmt(format).mtl {
        0 => texture,
        pixel => pixel,
    }
}

/// Whether a format is integer, from its Metal format.
fn is_int_pixel(pixel: u64) -> bool {
    matches!(
        pixel,
        13 | 14
            | 23
            | 24
            | 33
            | 34
            | 53
            | 54
            | 63
            | 64
            | 73
            | 74
            | 91
            | 103
            | 104
            | 113
            | 114
            | 123
            | 124
            | 261
    )
}

fn vertex_format(dxgi: u32) -> u64 {
    match dxgi {
        2 => 31,
        3 => 39,
        4 => 35,
        6 => 30,
        7 => 38,
        8 => 34,
        10 => 27,
        11 => 21,
        12 => 15,
        13 => 24,
        14 => 18,
        16 => 29,
        17 => 37,
        18 => 33,
        24 => 41,
        26 => 54,
        28 => 9,
        30 => 3,
        31 => 12,
        32 => 6,
        34 => 25,
        35 => 19,
        36 => 13,
        37 => 22,
        38 => 16,
        41 => 28,
        42 => 36,
        43 => 32,
        49 => 7,
        50 => 1,
        51 => 10,
        52 => 4,
        54 => 53,
        56 => 51,
        57 => 49,
        58 => 52,
        59 => 50,
        61 => 47,
        62 => 45,
        63 => 48,
        64 => 46,
        87 | 88 => 42,
        _ => 0,
    }
}

/// How the CPU lays out one subresource.
#[derive(Clone, Copy, Debug, Default)]
struct Sub {
    offset: usize,
    row: usize,
    slice: usize,
    width: u32,
    height: u32,
    depth: u32,
}

impl Sub {
    fn size(&self) -> usize {
        self.slice * self.depth as usize
    }
}

fn mip_size(size: u32, mip: u32) -> u32 {
    (size >> mip).max(1)
}

fn full_mips(width: u32, height: u32, depth: u32) -> u32 {
    32 - width.max(height).max(depth).max(1).leading_zeros()
}

/// The tightly packed layout of one mip level.
fn sub_layout(info: Fmt, width: u32, height: u32, depth: u32) -> Sub {
    let row = width.div_ceil(info.block) as usize * info.bytes as usize;
    let slice = row * height.div_ceil(info.block) as usize;
    Sub {
        offset: 0,
        row,
        slice,
        width,
        height,
        depth,
    }
}

/// The value of one pixel in a format, for clearing.
/// Packs a clear value as a pixel of `info`. Clearing with integers
/// (`as_uint`) copies each value's low bits into its channel, whatever the
/// format, as Direct3D's ClearUnorderedAccessViewUint does.
fn pack_pixel(info: Fmt, float: [f32; 4], uint: [u32; 4], as_uint: bool) -> Option<Vec<u8>> {
    let low = |i: usize, bits: u32| uint[i] & ((1u64 << bits) - 1) as u32;
    let unorm = |i: usize, bits: u32| match as_uint {
        true => low(i, bits),
        false => (float[i].clamp(0.0, 1.0) * ((1u64 << bits) - 1) as f32).round() as u32,
    };
    let snorm = |i: usize, bits: u32| match as_uint {
        true => low(i, bits),
        false => {
            let max = ((1u32 << (bits - 1)) - 1) as f32;
            ((float[i].clamp(-1.0, 1.0) * max).round() as i32 as u32) & ((1u64 << bits) - 1) as u32
        }
    };
    let half = |i: usize| {
        if as_uint {
            low(i, 16)
        } else {
            f32_to_f16(float[i]) as u32
        }
    };
    let full = |i: usize| if as_uint { uint[i] } else { float[i].to_bits() };
    let u = |i: usize| if as_uint { uint[i] } else { float[i] as u32 };
    let channels = |values: &[u32], bits: u32| {
        let mut bytes = Vec::new();
        for &value in values {
            match bits {
                8 => bytes.push(value as u8),
                16 => bytes.extend((value as u16).to_le_bytes()),
                _ => bytes.extend(value.to_le_bytes()),
            }
        }
        bytes
    };
    Some(match info.dxgi {
        2 => channels(&[full(0), full(1), full(2), full(3)], 32),
        3 | 4 => channels(&[u(0), u(1), u(2), u(3)], 32),
        10 => channels(&[half(0), half(1), half(2), half(3)], 16),
        11 => channels(
            &[unorm(0, 16), unorm(1, 16), unorm(2, 16), unorm(3, 16)],
            16,
        ),
        12 | 14 => channels(&[u(0), u(1), u(2), u(3)], 16),
        13 => channels(
            &[snorm(0, 16), snorm(1, 16), snorm(2, 16), snorm(3, 16)],
            16,
        ),
        16 => channels(&[full(0), full(1)], 32),
        17 | 18 => channels(&[u(0), u(1)], 32),
        24 => {
            let v = unorm(0, 10) | unorm(1, 10) << 10 | unorm(2, 10) << 20 | unorm(3, 2) << 30;
            v.to_le_bytes().to_vec()
        }
        28 | 29 => channels(&[unorm(0, 8), unorm(1, 8), unorm(2, 8), unorm(3, 8)], 8),
        30 | 32 => channels(&[u(0), u(1), u(2), u(3)], 8),
        31 => channels(&[snorm(0, 8), snorm(1, 8), snorm(2, 8), snorm(3, 8)], 8),
        34 => channels(&[half(0), half(1)], 16),
        35 => channels(&[unorm(0, 16), unorm(1, 16)], 16),
        36 | 38 => channels(&[u(0), u(1)], 16),
        41 => full(0).to_le_bytes().to_vec(),
        42 | 43 => u(0).to_le_bytes().to_vec(),
        49 => channels(&[unorm(0, 8), unorm(1, 8)], 8),
        50 | 52 => channels(&[u(0), u(1)], 8),
        54 => channels(&[half(0)], 16),
        56 => channels(&[unorm(0, 16)], 16),
        57 | 59 => channels(&[u(0)], 16),
        61 => vec![unorm(0, 8) as u8],
        62 | 64 => vec![u(0) as u8],
        65 => vec![unorm(3, 8) as u8],
        87 | 88 | 91 | 93 => channels(&[unorm(2, 8), unorm(1, 8), unorm(0, 8), unorm(3, 8)], 8),
        _ if as_uint && info.bytes == 4 && info.block == 1 => uint[0].to_le_bytes().to_vec(),
        _ => return None,
    })
}

fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32;
    let mantissa = bits & 0x7fffff;
    if exponent == 0xff {
        return sign | 0x7c00 | if mantissa != 0 { 0x200 } else { 0 };
    }
    let exponent = exponent - 127 + 15;
    if exponent >= 31 {
        return sign | 0x7c00;
    }
    if exponent <= 0 {
        if exponent < -10 {
            return sign;
        }
        let mantissa = (mantissa | 0x800000) >> (1 - exponent);
        return sign | ((mantissa + 0x1000) >> 13) as u16;
    }
    let rounded = ((exponent as u32) << 10 | mantissa >> 13) + ((mantissa >> 12) & 1);
    sign | rounded as u16
}

// ---- Metal ----

/// What a device shares with everything it makes.
struct Gpu {
    device: Id,
    queue: Mtl,
    /// The newest command buffer the GPU has finished.
    completed: AtomicU64,
    /// The newest command buffer sent to the GPU.
    sent: AtomicU64,
    /// Command buffers sent and not seen finished, oldest first. Any thread
    /// can look, so the game can see the GPU finish while the encoding
    /// thread is busy.
    inflight: Mutex<Inflight>,
    /// Zeros, for anything a shader reads that the game didn't bind.
    zeros: Mtl,
    /// Where shaders write the counters of UAVs the game didn't bind.
    trash: Mtl,
    /// Occlusion query results, 8 bytes each.
    visibility: Mtl,
    /// Which of its slots are free.
    visibility_slots: Mutex<VisibilitySlots>,
    /// Every shader the game made, by a hash of its bytecode, compiled or
    /// compiling.
    libraries: Mutex<HashMap<u64, Arc<Pending>>>,
    pipelines: Mutex<HashMap<PipeKey, Arc<PipeSlot>>>,
    /// How often Metal failed to make each pipeline.
    pipe_failures: Mutex<HashMap<PipeKey, u32>>,
    /// Which pipelines from the cache file this device queued to make.
    prebuilds: Mutex<HashSet<usize>>,
    compute_pipelines: Mutex<HashMap<u64, Option<Mtl>>>,
    depth_states: Mutex<HashMap<(u64, u32), Mtl>>,
    dummies: Mutex<HashMap<(u64, u8), Mtl>>,
    buffer_pool: Mutex<BufferPool>,
    default_sampler: Mtl,
    present: Mutex<HashMap<(u64, bool), Mtl>>,
    present_sampler: Mtl,
    /// The kernel that packs depth and stencil as Direct3D lays them out.
    pack_depth: OnceLock<Option<Mtl>>,
}

unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

const VISIBILITY_SLOTS: u32 = 1 << 16;

fn metal_device() -> Option<Id> {
    static DEVICE: OnceLock<usize> = OnceLock::new();
    let device = *DEVICE.get_or_init(|| unsafe { MTLCreateSystemDefaultDevice() } as usize);
    (device != 0).then_some(device as Id)
}

impl Gpu {
    unsafe fn new() -> Option<Arc<Gpu>> {
        let device = metal_device()?;
        let queue = Mtl::owned(msg!(device, "newCommandQueue"))?;
        let zero_size = 1 << 16;
        let zeros = Mtl::owned(
            msg!(device, "newBufferWithLength:options:", zero_size => usize, MTL_RESOURCE_SHARED => u64),
        )?;
        ptr::write_bytes(buffer_contents(zeros.id()), 0, zero_size);
        let trash = Mtl::owned(
            msg!(device, "newBufferWithLength:options:", 256usize => usize, MTL_RESOURCE_PRIVATE => u64),
        )?;
        let visibility_size = VISIBILITY_SLOTS as usize * 8;
        let visibility = Mtl::owned(
            msg!(device, "newBufferWithLength:options:", visibility_size => usize, MTL_RESOURCE_SHARED => u64),
        )?;
        ptr::write_bytes(buffer_contents(visibility.id()), 0, visibility_size);
        let sampler = |linear: bool| {
            let desc = msg!(msg!(class!("MTLSamplerDescriptor"), "alloc"), "init");
            msg!(desc, "setMinFilter:", linear as u64 => u64; ());
            msg!(desc, "setMagFilter:", linear as u64 => u64; ());
            let state = msg!(device, "newSamplerStateWithDescriptor:", desc => Id);
            msg!(desc, "release"; ());
            Mtl::owned(state)
        };
        Some(Arc::new(Gpu {
            device,
            queue,
            completed: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            inflight: Mutex::new(Inflight {
                times: super::loader::logging().then(GpuTimes::default),
                ..Inflight::default()
            }),
            zeros,
            trash,
            visibility,
            visibility_slots: Mutex::default(),
            libraries: Mutex::default(),
            pipelines: Mutex::default(),
            pipe_failures: Mutex::default(),
            prebuilds: Mutex::default(),
            compute_pipelines: Mutex::default(),
            depth_states: Mutex::default(),
            dummies: Mutex::default(),
            buffer_pool: Mutex::default(),
            default_sampler: new_sampler(device, &DEFAULT_SAMPLER)?,
            present: Mutex::default(),
            present_sampler: sampler(true)?,
            pack_depth: OnceLock::new(),
        }))
    }

    /// Shared memory of `size` bytes that a released buffer had, if the GPU
    /// is done with it. It holds what that buffer last had.
    /// Notes which command buffers the GPU has finished, and returns the
    /// newest.
    unsafe fn poll(&self) -> u64 {
        let mut inflight = lock(&self.inflight);
        let Inflight {
            list,
            busy_until,
            times,
        } = &mut *inflight;
        while let Some((serial, commands)) = list.front() {
            let status = msg!(commands.id(), "status"; u64);
            if status < MTL_CB_COMPLETED {
                break;
            }
            if status == MTL_CB_ERROR {
                let error = autoreleasepool(|| error_text(msg!(commands.id(), "error")));
                crate::log!("d3d11: the GPU failed a command buffer: {error}");
            }
            let (began, ended): (f64, f64) = (
                msg!(commands.id(), "GPUStartTime"; f64),
                msg!(commands.id(), "GPUEndTime"; f64),
            );
            let busy = ended - began.max(*busy_until);
            if busy > 0.0 {
                FRAME_GPU_NS.fetch_add((busy * 1e9) as u64, Relaxed);
            }
            *busy_until = busy_until.max(ended);
            if let Some(times) = times {
                times.ran(began, ended);
            }
            let serial = *serial;
            list.pop_front();
            // A serial's early and side command buffers come before its
            // main one, which finishes it.
            if list.front().is_none_or(|(next, _)| *next != serial) {
                self.completed.store(serial, Release);
                if let Some((average, slowest)) = times.as_mut().and_then(|t| t.done(serial)) {
                    crate::log!(
                        "d3d11: the GPU takes {average:.1} ms a frame, {slowest:.1} ms in the slowest 1%"
                    );
                }
            }
        }
        self.completed.load(Acquire)
    }

    /// Waits for the GPU to finish command buffer `serial`, which was sent.
    unsafe fn wait_sent(&self, serial: u64) {
        let last = {
            let inflight = lock(&self.inflight);
            let list = &inflight.list;
            list.iter()
                .rev()
                .find(|(s, _)| *s <= serial)
                .map(|(_, commands)| commands.clone())
        };
        if let Some(commands) = last {
            msg!(commands.id(), "waitUntilCompleted"; ());
        }
        self.poll();
    }

    /// Whether the GPU has finished command buffer `serial`.
    unsafe fn done(&self, serial: u64) -> bool {
        serial <= self.completed.load(Acquire) || serial <= self.poll()
    }

    /// The place for a pipeline, made or not.
    fn pipe_slot(&self, key: &PipeKey) -> Arc<PipeSlot> {
        lock(&self.pipelines)
            .entry(key.clone())
            .or_default()
            .clone()
    }

    /// Metal couldn't make a pipeline. The next draw tries again, a few
    /// times, as some errors pass.
    fn pipe_failed(&self, key: &PipeKey, slot: &Arc<PipeSlot>) {
        let mut failures = lock(&self.pipe_failures);
        let tries = failures.entry(key.clone()).or_default();
        *tries += 1;
        if *tries < PIPE_TRIES {
            let mut pipelines = lock(&self.pipelines);
            if pipelines.get(key).is_some_and(|s| Arc::ptr_eq(s, slot)) {
                pipelines.remove(key);
            }
        }
    }

    fn reuse_buffer(&self, size: usize) -> Option<Mtl> {
        let completed = self.completed.load(Relaxed);
        lock(&self.buffer_pool).take(size, completed)
    }

    unsafe fn new_buffer(&self, size: usize) -> Option<Mtl> {
        Mtl::owned(
            msg!(self.device, "newBufferWithLength:options:", size.max(16) => usize, MTL_RESOURCE_SHARED => u64),
        )
    }

    /// A buffer only the GPU uses, for passing vertices between stages.
    /// Command buffers keep what they use, so it can go once it's bound.
    unsafe fn scratch(&self, size: usize) -> Option<Mtl> {
        Mtl::owned(
            msg!(self.device, "newBufferWithLength:options:", size.max(16) => usize, MTL_RESOURCE_PRIVATE => u64),
        )
    }

    /// Runs `work` in a command buffer of its own, which the GPU runs before
    /// any the context hasn't sent yet.
    unsafe fn submit_now(&self, work: impl FnOnce(Id)) {
        autoreleasepool(|| {
            let commands = msg!(self.queue.id(), "commandBuffer");
            work(commands);
            msg!(commands, "commit"; ());
        });
    }

    /// A texture of zeros, for a texture a shader reads that isn't bound.
    unsafe fn dummy(&self, kind: TexKind) -> Id {
        let key = (kind.ty, kind.element);
        let mut dummies = lock(&self.dummies);
        if let Some(texture) = dummies.get(&key) {
            return texture.id();
        }
        let pixel = match kind.element {
            ELEMENT_DEPTH => MTL_PIXEL_D32,
            ELEMENT_UINT => MTL_PIXEL_RGBA32U,
            ELEMENT_SINT => MTL_PIXEL_RGBA32S,
            _ => MTL_PIXEL_RGBA8,
        };
        let texture = autoreleasepool(|| {
            if kind.ty == MTL_TEX_BUFFER {
                let desc = msg!(class!("MTLTextureDescriptor"), "textureBufferDescriptorWithPixelFormat:width:resourceOptions:usage:",
                    pixel => u64, 64usize => usize, MTL_RESOURCE_SHARED => u64, MTL_USAGE_SHADER_READ | MTL_USAGE_SHADER_WRITE => u64);
                return msg!(self.zeros.id(), "newTextureWithDescriptor:offset:bytesPerRow:", desc => Id, 0usize => usize, 1024usize => usize);
            }
            let desc = msg!(msg!(class!("MTLTextureDescriptor"), "alloc"), "init");
            msg!(desc, "setTextureType:", kind.ty => u64; ());
            msg!(desc, "setPixelFormat:", pixel => u64; ());
            msg!(desc, "setWidth:", 1usize => usize; ());
            msg!(desc, "setHeight:", 1usize => usize; ());
            let layers = match kind.ty {
                MTL_TEX_1D_ARRAY | MTL_TEX_2D_ARRAY | MTL_TEX_2D_MS_ARRAY | MTL_TEX_CUBE_ARRAY => {
                    1usize
                }
                _ => 1,
            };
            msg!(desc, "setArrayLength:", layers => usize; ());
            let multisample = matches!(kind.ty, MTL_TEX_2D_MS | MTL_TEX_2D_MS_ARRAY);
            if multisample {
                msg!(desc, "setSampleCount:", 4usize => usize; ());
            }
            msg!(desc, "setStorageMode:", MTL_STORAGE_PRIVATE => u64; ());
            let mut usage = MTL_USAGE_SHADER_READ | MTL_USAGE_RENDER_TARGET;
            if kind.element != ELEMENT_DEPTH && !multisample {
                usage |= MTL_USAGE_SHADER_WRITE;
            }
            msg!(desc, "setUsage:", usage => u64; ());
            let texture = msg!(self.device, "newTextureWithDescriptor:", desc => Id);
            msg!(desc, "release"; ());
            if texture.is_null() {
                return texture;
            }
            // Fill it with zeros: clear each face with a render pass.
            let faces = match kind.ty {
                MTL_TEX_CUBE | MTL_TEX_CUBE_ARRAY => 6,
                _ => 1,
            };
            self.submit_now(|commands| {
                for face in 0..faces {
                    let pass = msg!(class!("MTLRenderPassDescriptor"), "renderPassDescriptor");
                    if kind.element == ELEMENT_DEPTH {
                        let depth = msg!(pass, "depthAttachment");
                        msg!(depth, "setTexture:", texture => Id; ());
                        msg!(depth, "setLoadAction:", MTL_CLEAR => u64; ());
                        msg!(depth, "setStoreAction:", MTL_STORE => u64; ());
                        msg!(depth, "setClearDepth:", 0.0f64 => f64; ());
                    } else {
                        let color = msg!(msg!(pass, "colorAttachments"), "objectAtIndexedSubscript:", 0usize => usize);
                        msg!(color, "setTexture:", texture => Id; ());
                        msg!(color, "setSlice:", face => usize; ());
                        msg!(color, "setLoadAction:", MTL_CLEAR => u64; ());
                        msg!(color, "setStoreAction:", MTL_STORE => u64; ());
                        msg!(color, "setClearColor:", MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 0.0 } => MTLClearColor; ());
                    }
                    let encoder = msg!(commands, "renderCommandEncoderWithDescriptor:", pass => Id);
                    msg!(encoder, "endEncoding"; ());
                }
            });
            texture
        });
        match Mtl::owned(texture) {
            Some(texture) => {
                let id = texture.id();
                dummies.insert(key, texture);
                id
            }
            None => null_mut(),
        }
    }

    /// Starts compiling a shader on a background thread, once per shader.
    /// Metal takes about a tenth of a second for each of the game's, and it
    /// makes over a thousand while it loads, so its thread mustn't wait.
    fn compile(self: &Arc<Self>, bytecode: &[u8], want: Stage) -> Arc<Pending> {
        let key = hash_of(bytecode);
        // MSL in the frame dump folder wins over what's compiled already.
        let msl = dump_override(key);
        let mut libraries = lock(&self.libraries);
        let replaced = match libraries.get(&key) {
            Some(pending) if msl.is_none() => return pending.clone(),
            found => found.is_some(),
        };
        let pending = Arc::new(Pending::new(Job {
            device: self.device as usize,
            key,
            bytecode: bytecode.to_vec(),
            want,
            translator: *TRANSLATOR.read().unwrap_or_else(PoisonError::into_inner),
            msl,
        }));
        libraries.insert(key, pending.clone());
        drop(libraries);
        if replaced {
            // Pipelines made with the old MSL go too.
            let uses = |pipe: &PipeKey| [pipe.vs, pipe.hs, pipe.ps].contains(&key);
            lock(&self.pipelines).retain(|pipe, _| !uses(pipe));
            lock(&self.compute_pipelines).remove(&key);
            OVERRIDES.fetch_add(1, Relaxed);
        }
        dump_bytecode(key, bytecode);
        compile_later(pending.clone());
        queue_prebuilds(self, key);
        pending
    }

    /// A depth and stencil state, made once for each description.
    unsafe fn depth_state(&self, desc: &DepthStencilDesc, read_only: u32) -> Id {
        let key = (hash_of(desc), read_only);
        let mut states = lock(&self.depth_states);
        if let Some(state) = states.get(&key) {
            return state.id();
        }
        let state = autoreleasepool(|| {
            let d = msg!(msg!(class!("MTLDepthStencilDescriptor"), "alloc"), "init");
            if desc.DepthEnable != 0 {
                msg!(d, "setDepthCompareFunction:", compare(desc.DepthFunc) => u64; ());
                let write = desc.DepthWriteMask != 0 && read_only & 1 == 0;
                msg!(d, "setDepthWriteEnabled:", write => bool; ());
            } else {
                msg!(d, "setDepthCompareFunction:", 7u64 => u64; ());
                msg!(d, "setDepthWriteEnabled:", false => bool; ());
            }
            if desc.StencilEnable != 0 {
                let write_mask = if read_only & 2 != 0 {
                    0
                } else {
                    desc.StencilWriteMask as u32
                };
                for (face, selector) in [(&desc.FrontFace, true), (&desc.BackFace, false)] {
                    let s = msg!(msg!(class!("MTLStencilDescriptor"), "alloc"), "init");
                    msg!(s, "setStencilFailureOperation:", stencil_op(face.StencilFailOp) => u64; ());
                    msg!(s, "setDepthFailureOperation:", stencil_op(face.StencilDepthFailOp) => u64; ());
                    msg!(s, "setDepthStencilPassOperation:", stencil_op(face.StencilPassOp) => u64; ());
                    msg!(s, "setStencilCompareFunction:", compare(face.StencilFunc) => u64; ());
                    msg!(s, "setReadMask:", desc.StencilReadMask as u32 => u32; ());
                    msg!(s, "setWriteMask:", write_mask => u32; ());
                    if selector {
                        msg!(d, "setFrontFaceStencil:", s => Id; ());
                    } else {
                        msg!(d, "setBackFaceStencil:", s => Id; ());
                    }
                    msg!(s, "release"; ());
                }
            }
            let state = msg!(self.device, "newDepthStencilStateWithDescriptor:", d => Id);
            msg!(d, "release"; ());
            state
        });
        let state = Mtl::owned(state).expect("Metal made no depth state");
        let id = state.id();
        states.insert(key, state);
        id
    }

    /// The kernel that packs separate depths and stencils into Direct3D's
    /// layout of a depth-stencil format.
    unsafe fn pack_depth_pipeline(&self) -> Option<Id> {
        let pipeline = self.pack_depth.get_or_init(|| {
            autoreleasepool(|| {
                let mut error: Id = null_mut();
                let library = msg!(self.device, "newLibraryWithSource:options:error:",
                    crate::objc::string(PACK_DEPTH_SHADER) => Id, null_mut::<c_void>() => Id, &mut error => *mut Id);
                let library = Mtl::owned(library)?;
                let function = Mtl::owned(
                    msg!(library.id(), "newFunctionWithName:", crate::objc::string("pack_depth") => Id),
                )?;
                let state = msg!(self.device, "newComputePipelineStateWithFunction:error:", function.id() => Id, &mut error => *mut Id);
                if state.is_null() {
                    crate::log!("d3d11: can't make the depth packing kernel: {}", error_text(error));
                }
                Mtl::owned(state)
            })
        });
        pipeline.as_ref().map(Mtl::id)
    }

    /// The pipeline that copies a back buffer into a window's drawable.
    /// The pipeline that draws a back buffer into a drawable of this pixel
    /// format, sharpening it if `sharpen`.
    unsafe fn present_pipeline(&self, pixel: u64, sharpen: bool) -> Option<Id> {
        let mut pipelines = lock(&self.present);
        if let Some(pipeline) = pipelines.get(&(pixel, sharpen)) {
            return Some(pipeline.id());
        }
        let pipeline = autoreleasepool(|| {
            let mut error: Id = null_mut();
            let library = msg!(self.device, "newLibraryWithSource:options:error:",
                crate::objc::string(PRESENT_SHADER) => Id, null_mut::<c_void>() => Id, &mut error => *mut Id);
            let library = Mtl::owned(library)?;
            let vertex = Mtl::owned(
                msg!(library.id(), "newFunctionWithName:", crate::objc::string("present_vertex") => Id),
            )?;
            let fragment = Mtl::owned(
                msg!(library.id(), "newFunctionWithName:", crate::objc::string(if sharpen { "present_sharpen" } else { "present_fragment" }) => Id),
            )?;
            let desc = msg!(msg!(class!("MTLRenderPipelineDescriptor"), "alloc"), "init");
            msg!(desc, "setVertexFunction:", vertex.id() => Id; ());
            msg!(desc, "setFragmentFunction:", fragment.id() => Id; ());
            let color =
                msg!(msg!(desc, "colorAttachments"), "objectAtIndexedSubscript:", 0usize => usize);
            msg!(color, "setPixelFormat:", pixel => u64; ());
            let state = msg!(self.device, "newRenderPipelineStateWithDescriptor:error:", desc => Id, &mut error => *mut Id);
            msg!(desc, "release"; ());
            if state.is_null() {
                crate::log!(
                    "d3d11: can't make the present pipeline: {}",
                    error_text(error)
                );
            }
            Mtl::owned(state)
        })?;
        let id = pipeline.id();
        pipelines.insert((pixel, sharpen), pipeline);
        Some(id)
    }
}

/// Draws a back buffer into a drawable, and sharpens it after MetalFX.
pub const PRESENT_SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct Corner { float4 position [[position]]; float2 uv; };
vertex Corner present_vertex(uint id [[vertex_id]]) {
    float2 uv = float2((id << 1) & 2, id & 2);
    Corner corner;
    corner.position = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
    corner.uv = uv;
    return corner;
}
fragment float4 present_fragment(Corner corner [[stage_in]], texture2d<float> image [[texture(0)]],
                                 sampler linear [[sampler(0)]]) {
    // Clipped as a desktop that isn't HDR does with a float swap chain.
    return float4(saturate(image.sample(linear, corner.uv).rgb), 1);
}
static float3 texel(texture2d<float> image, int2 at) {
    int2 last = int2(image.get_width(), image.get_height()) - 1;
    return image.read(uint2(clamp(at, int2(0), last))).rgb;
}
// Contrast-adaptive sharpening, after AMD's FidelityFX CAS: each pixel
// moves away from its four neighbours, less where they already differ a
// lot, so edges don't ring. The image has the drawable's size.
fragment float4 present_sharpen(Corner corner [[stage_in]], texture2d<float> image [[texture(0)]],
                                constant float& sharpness [[buffer(0)]]) {
    int2 at = int2(corner.position.xy);
    float3 c = texel(image, at);
    float3 n = texel(image, at + int2(0, -1));
    float3 s = texel(image, at + int2(0, 1));
    float3 w = texel(image, at + int2(-1, 0));
    float3 e = texel(image, at + int2(1, 0));
    float3 lo = min(c, min(min(n, s), min(w, e)));
    float3 hi = max(c, max(max(n, s), max(w, e)));
    float3 amount = sqrt(saturate(min(lo, 1.0f - hi) / max(hi, 1e-5f)));
    float3 weight = amount * -mix(0.125f, 0.2f, sharpness);
    return float4(saturate((c + (n + s + w + e) * weight) / (1.0f + 4.0f * weight)), 1);
}
"#;

/// Packs each depth and stencil: with `wide` as DXGI_FORMAT_R32G8X24's
/// float depth then stencil, and otherwise as R24G8's 24-bit depth with
/// stencil in the top 8 bits.
const PACK_DEPTH_SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void pack_depth(const device float* depth [[buffer(0)]], const device uchar* stencil [[buffer(1)]],
                       device uint* out [[buffer(2)]], constant uint2& count_wide [[buffer(3)]],
                       uint i [[thread_position_in_grid]]) {
    if (i >= count_wide.x) return;
    if (count_wide.y != 0u) {
        out[i * 2u] = as_type<uint>(depth[i]);
        out[i * 2u + 1u] = uint(stencil[i]);
    } else {
        out[i] = uint(rint(saturate(depth[i]) * 16777215.0f)) | uint(stencil[i]) << 24u;
    }
}
"#;

unsafe fn buffer_contents(buffer: Id) -> *mut u8 {
    msg!(buffer, "contents"; *mut c_void).cast()
}

fn compare(func: u32) -> u64 {
    (func.clamp(1, 8) - 1) as u64
}

fn stencil_op(op: u32) -> u64 {
    (op.clamp(1, 8) - 1) as u64
}

const ELEMENT_FLOAT: u8 = 0;
const ELEMENT_UINT: u8 = 1;
const ELEMENT_SINT: u8 = 2;
const ELEMENT_DEPTH: u8 = 3;

/// The kind of texture a shader expects in a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TexKind {
    ty: u64,
    element: u8,
}

/// Which Metal slots a shader reads, found in its source, so unbound ones
/// can get zeros instead of crashing the GPU.
#[derive(Clone, Debug, Default)]
struct Uses {
    buffers: u32,
    textures: Vec<(u32, TexKind)>,
    samplers: u32,
    /// The vertex attributes it reads, each with whether it's a float, uint
    /// or int vector (`ELEMENT_FLOAT` and so on). Metal won't make a
    /// pipeline unless each one is in its vertex descriptor.
    attributes: Vec<(u32, u8)>,
}

impl Uses {
    fn scan(msl: &str) -> Uses {
        let mut uses = Uses::default();
        let mut rest = msl;
        let mut start = 0;
        while let Some(found) = rest.find("[[") {
            let open = start + found;
            let Some(close) = msl[open..].find("]]") else {
                break;
            };
            let inside = &msl[open + 2..open + close];
            for attribute in inside.split(',') {
                let attribute = attribute.trim();
                let Some((name, number)) = attribute.split_once('(') else {
                    continue;
                };
                let Ok(index) = number.trim_end_matches(')').trim().parse::<u32>() else {
                    continue;
                };
                match name.trim() {
                    "buffer" if (index as usize) < METAL_BUFFERS => uses.buffers |= 1 << index,
                    "sampler" if index < 32 => uses.samplers |= 1 << index,
                    "attribute" => {
                        if !uses.attributes.iter().any(|(i, _)| *i == index) {
                            uses.attributes
                                .push((index, attribute_element(&msl[..open])));
                        }
                    }
                    "texture" if (index as usize) < METAL_TEXTURES => {
                        let kind = texture_kind(&msl[..open]);
                        if !uses.textures.iter().any(|(i, _)| *i == index) {
                            uses.textures.push((index, kind));
                        }
                    }
                    _ => {}
                }
            }
            start = open + close + 2;
            rest = &msl[start..];
        }
        uses
    }
}

/// Whether the struct member that ends at the end of `before`, such as
/// `uint4 a3 `, is a float, uint or int vector.
fn attribute_element(before: &str) -> u8 {
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == ':';
    // Skip the member's name.
    let text = before.trim_end().trim_end_matches(ident).trim_end();
    let ty = &text[text.trim_end_matches(ident).len()..];
    let ty = ty.rsplit("::").next().unwrap_or(ty);
    if ["uint", "ushort", "uchar"]
        .iter()
        .any(|t| ty.starts_with(t))
    {
        ELEMENT_UINT
    } else if ["int", "short", "char"].iter().any(|t| ty.starts_with(t)) {
        ELEMENT_SINT
    } else {
        ELEMENT_FLOAT
    }
}

/// The texture type of the parameter that ends at the end of `before`.
fn texture_kind(before: &str) -> TexKind {
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == ':';
    // Skip the parameter's name.
    let text = before.trim_end().trim_end_matches(ident).trim_end();
    let (name_end, args) = if let Some(stripped) = text.strip_suffix('>') {
        let mut depth = 1;
        let mut open = None;
        for (i, c) in stripped.char_indices().rev() {
            match c {
                '>' => depth += 1,
                '<' => {
                    depth -= 1;
                    if depth == 0 {
                        open = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        match open {
            Some(i) => (i, &stripped[i + 1..]),
            None => (stripped.len(), ""),
        }
    } else {
        (text.len(), "")
    };
    let head = &text[..name_end];
    let name = &head[head.trim_end_matches(ident).len()..];
    let name = name.rsplit("::").next().unwrap_or(name);
    let depth = name.starts_with("depth");
    let ty = match name
        .trim_start_matches("texture")
        .trim_start_matches("depth")
    {
        "1d" => MTL_TEX_1D,
        "1d_array" => MTL_TEX_1D_ARRAY,
        "2d_array" => MTL_TEX_2D_ARRAY,
        "2d_ms" => MTL_TEX_2D_MS,
        "2d_ms_array" => MTL_TEX_2D_MS_ARRAY,
        "cube" => MTL_TEX_CUBE,
        "cube_array" => MTL_TEX_CUBE_ARRAY,
        "3d" => MTL_TEX_3D,
        "_buffer" => MTL_TEX_BUFFER,
        _ => MTL_TEX_2D,
    };
    let element = args.split(',').next().unwrap_or("").trim();
    let element = if depth {
        ELEMENT_DEPTH
    } else if element.starts_with("uint") || element.starts_with("ushort") {
        ELEMENT_UINT
    } else if element.starts_with("int") || element.starts_with("short") {
        ELEMENT_SINT
    } else {
        ELEMENT_FLOAT
    };
    TexKind { ty, element }
}

/// A shader Metal has compiled.
struct Compiled {
    key: u64,
    function: Mtl,
    /// `buffer_entry` for vertex shaders, `draw_entry` for geometry shaders.
    extra: Option<Mtl>,
    uses: Uses,
    /// The Metal buffers it binds, in order, with what each is, worked out
    /// once rather than for each draw.
    binds: Vec<(u32, Option<Buffer>)>,
    /// How many bytes it reads of each constant buffer.
    cb_sizes: [u32; CB_SLOTS],
    /// Whether `uses` came from its MSL. If not, every slot is bound.
    scanned: bool,
    /// Whether it writes SV_RenderTargetArrayIndex, which pipelines need
    /// to know. Looking through the MSL for each draw costs too much.
    picks_layer: bool,
    shader: Translated,
}

// ---- Compiling shaders in the background ----
//
// Creating a shader only queues it. Background threads translate it and
// have Metal compile it, and the first draw that needs one waits for it, or
// compiles it itself if no thread has got to it yet. Translations are kept
// on disk (see `cache_folder`) and Metal keeps its own cache of what it
// compiled, so the second start compiles almost nothing.

/// What compiling one shader needs.
struct Job {
    /// The `MTLDevice`, which lives as long as the program.
    device: usize,
    key: u64,
    bytecode: Vec<u8>,
    want: Stage,
    translator: Translator,
    /// MSL from the frame dump folder to use instead.
    msl: Option<String>,
}

/// A shader that is compiled, or will be.
struct Pending {
    /// Until someone starts compiling it.
    job: Mutex<Option<Job>>,
    done: OnceLock<Option<Arc<Compiled>>>,
    /// Signaled, with `job` locked, when `done` is set.
    finished: Condvar,
}

// Metal's libraries and functions can be used from any thread.
unsafe impl Send for Pending {}
unsafe impl Sync for Pending {}

impl Pending {
    fn new(job: Job) -> Pending {
        Pending {
            job: Mutex::new(Some(job)),
            done: OnceLock::new(),
            finished: Condvar::new(),
        }
    }

    /// The compiled shader, or `None` if it can't be. Waits for it to
    /// compile, and compiles it here if no thread has started.
    fn get(&self) -> Option<&Arc<Compiled>> {
        if let Some(done) = self.done.get() {
            return done.as_ref();
        }
        compile_wait(|| {
            let mut job = lock(&self.job);
            if let Some(work) = job.take() {
                drop(job);
                self.run(work);
                return;
            }
            while self.done.get().is_none() {
                job = self
                    .finished
                    .wait(job)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        });
        self.done.get()?.as_ref()
    }

    /// Compiles it, unless someone else already started.
    fn start(&self) {
        let work = lock(&self.job).take();
        if let Some(work) = work {
            self.run(work);
        }
    }

    fn run(&self, work: Job) -> Option<Arc<Compiled>> {
        let compiled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            autoreleasepool(|| compile_job(work))
        }))
        .unwrap_or_else(|_| {
            log_once("compiling a shader panicked");
            None
        });
        let compiled = self.done.get_or_init(|| compiled).clone();
        let _job = lock(&self.job);
        self.finished.notify_all();
        compiled
    }
}

/// Work waiting for a background thread: shaders, then pipelines that
/// earlier starts made (see `prebuild`), which wait for shaders.
static COMPILE_QUEUE: Mutex<(VecDeque<Arc<Pending>>, VecDeque<Prebuild>)> =
    Mutex::new((VecDeque::new(), VecDeque::new()));
static COMPILE_READY: Condvar = Condvar::new();

/// Starts the background threads the first time. Returns how many there are.
fn compile_threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        // Metal compiles in its own process, and these threads mostly wait
        // for it, so leave a core or two for the game.
        let wanted = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .saturating_sub(2)
            .clamp(2, 8);
        (0..wanted)
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("d3d11 shaders {i}"))
                    .spawn(compile_thread)
                    .is_ok()
            })
            .count()
    })
}

/// Hands a shader to the background threads, starting them the first time.
fn compile_later(pending: Arc<Pending>) {
    if compile_threads() == 0 {
        pending.start();
        return;
    }
    lock(&COMPILE_QUEUE).0.push_back(pending);
    COMPILE_READY.notify_one();
}

fn compile_thread() {
    COMPILE_THREAD.set(true);
    loop {
        let (shader, pipeline) = {
            let mut queue = lock(&COMPILE_QUEUE);
            loop {
                if let Some(next) = queue.0.pop_front() {
                    break (Some(next), None);
                }
                if let Some(next) = queue.1.pop_front() {
                    break (None, Some(next));
                }
                queue = COMPILE_READY
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        if let Some(shader) = shader {
            shader.start();
        }
        if let Some(pipeline) = pipeline {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                autoreleasepool(|| prebuild(pipeline))
            }));
        }
    }
}

/// Translates a shader, or reads its translation from the disk cache, and
/// has Metal compile it.
unsafe fn compile_job(work: Job) -> Option<Arc<Compiled>> {
    let Job {
        device,
        key,
        bytecode,
        want,
        translator,
        msl,
    } = work;
    let cache = cache_folder(translator).map(|folder| folder.join(format!("{key:016x}")));
    let cached = cache.as_ref().and_then(|file| read_cached(file, &bytecode));
    let shader = match cached {
        Some(shader) => shader,
        None => match translator(&bytecode) {
            Err(why) => {
                log_once(&format!("can't translate a {want:?} shader: {why}"));
                return None;
            }
            Ok(shader) => {
                if let Some(file) = &cache {
                    write_cached(file, &bytecode, &shader);
                }
                shader
            }
        },
    };
    if shader.stage != want {
        log_once(&format!(
            "a {want:?} shader translated as {:?}",
            shader.stage
        ));
        return None;
    }
    let mut shader = shader;
    if let Some(msl) = msl {
        crate::log!("d3d11: shader {key:016x} uses the MSL in the frame dump folder");
        shader.msl = msl;
    }
    build(device as Id, key, shader)
}

/// Returns new `MTLCompileOptions` for game shaders, which the caller
/// releases. They keep Metal's fast math, which is much faster than its safe
/// math. shaders.rs keeps the NaN and infinity results HLSL relies on itself:
/// for `isnan` and `isinf`, `min`, `max`, `saturate` and `frc`. Fast math
/// still makes `x - x` and `x * 0` 0 for the same `x`, even if it's a NaN.
pub unsafe fn compile_options() -> Id {
    let options = msg!(msg!(class!("MTLCompileOptions"), "alloc"), "init");
    // Keeps `invariant` positions identical between shaders.
    msg!(options, "setPreserveInvariance:", true => bool; ());
    options
}

unsafe fn build(device: Id, key: u64, shader: Translated) -> Option<Arc<Compiled>> {
    let options = compile_options();
    let mut error: Id = null_mut();
    let source = crate::objc::string(&shader.msl);
    let library = msg!(device, "newLibraryWithSource:options:error:", source => Id, options => Id, &mut error => *mut Id);
    msg!(options, "release"; ());
    let Some(library) = Mtl::owned(library) else {
        crate::log!(
            "d3d11: Metal can't compile a {:?} shader: {}\n{}",
            shader.stage,
            error_text(error),
            shader.msl
        );
        return None;
    };
    let function =
        msg!(library.id(), "newFunctionWithName:", crate::objc::string(&shader.entry) => Id);
    let Some(function) = Mtl::owned(function) else {
        crate::log!(
            "d3d11: a {:?} shader has no function {}",
            shader.stage,
            shader.entry
        );
        return None;
    };
    // Vertex shaders that feed hull or geometry shaders, and geometry
    // shaders' drawing, use a second function.
    let extra = match shader.buffer_entry.as_ref().or(shader.draw_entry.as_ref()) {
        Some(name) => {
            let extra = Mtl::owned(
                msg!(library.id(), "newFunctionWithName:", crate::objc::string(name) => Id),
            );
            if extra.is_none() {
                crate::log!("d3d11: a {:?} shader has no function {name}", shader.stage);
            }
            extra
        }
        None => None,
    };
    let uses = Uses::scan(&shader.msl);
    let scanned = uses.buffers != 0 || !uses.textures.is_empty() || uses.samplers != 0;
    let mask = if scanned {
        uses.buffers
    } else {
        (1 << CB_SLOTS) - 1
    };
    let binds = bits(mask)
        .map(|index| {
            let kind = shader.buffers.iter().find(|(_, at)| *at == index);
            (index, kind.map(|(kind, _)| *kind))
        })
        .collect();
    let mut cb_sizes = [0; CB_SLOTS];
    for &(slot, size) in &shader.constant_buffers {
        if let Some(entry) = cb_sizes.get_mut(slot as usize) {
            *entry = size;
        }
    }
    Some(Arc::new(Compiled {
        key,
        function,
        extra,
        uses,
        binds,
        cb_sizes,
        scanned,
        picks_layer: shader.msl.contains("[[render_target_array_index]]"),
        shader,
    }))
}

// ---- The disk cache of pipelines ----
//
// Metal makes a pipeline for each mix of shaders and states the game draws
// with, and the draw that needs a new one waits for it, which can drop a
// frame. So each pipeline made is noted in a file next to the translations,
// in Direct3D's terms, and on later starts a background thread makes it
// again as soon as the game has made its shaders, before a draw needs it.
// Metal keeps what it compiled, so that's quick.

const PIPE_MAGIC: &[u8; 8] = b"JOMPIP01";

#[derive(Default)]
struct Inflight {
    list: VecDeque<(u64, Mtl)>,
    /// When the last command buffer seen finished on the GPU, in seconds,
    /// to count busy time once where command buffers overlap.
    busy_until: f64,
    /// With JUSTONMAC_LOG=1: the GPU's time for each frame.
    times: Option<GpuTimes>,
}

/// A pipeline, made once by whichever thread gets to it first while
/// others wait, or None if Metal couldn't make it.
#[derive(Default)]
struct PipeSlot {
    made: OnceLock<Option<Arc<Pipe>>>,
}

/// How many times to try making a pipeline that Metal fails to make.
const PIPE_TRIES: u32 = 3;

/// What a pipeline is made from.
struct Prebuild {
    gpu: Arc<Gpu>,
    key: PipeKey,
    elements: Option<Vec<Element>>,
    blend: BlendDesc,
}

#[derive(Default)]
struct PipeCache {
    /// Pipelines from the file: key, layout and blend. Each device makes
    /// the ones it can (see `Gpu::prebuilds`).
    waiting: Vec<(PipeKey, Option<Vec<Element>>, BlendDesc)>,
    /// Which of those use each shader.
    by_shader: HashMap<u64, Vec<usize>>,
    /// Every pipeline in the file.
    known: HashSet<PipeKey>,
    file: Option<fs::File>,
}

/// The pipeline cache, read from its file the first time.
fn pipe_cache() -> &'static Mutex<PipeCache> {
    static CACHE: OnceLock<Mutex<PipeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(read_pipe_cache().unwrap_or_default()))
}

fn read_pipe_cache() -> Option<PipeCache> {
    use std::io::Write;
    let base = shader_cache()?;
    fs::create_dir_all(&base).ok()?;
    let path = base.join("pipelines");
    let data = fs::read(&path).unwrap_or_default();
    let mut cache = PipeCache::default();
    let mut good = 0;
    if let Some(records) = data.strip_prefix(PIPE_MAGIC) {
        let mut reader = Reader(records);
        good = PIPE_MAGIC.len();
        while !reader.0.is_empty() {
            let before = reader.0.len();
            let Some((key, elements, blend)) = decode_pipeline(&mut reader) else {
                break;
            };
            good += before - reader.0.len();
            if !cache.known.insert(key.clone()) {
                continue;
            }
            let at = cache.waiting.len();
            for shader in [key.vs, key.hs, key.ps].into_iter().filter(|&k| k != 0) {
                cache.by_shader.entry(shader).or_default().push(at);
            }
            cache.waiting.push((key, elements, blend));
        }
    }
    // Start again if it's from another version, and drop a damaged end.
    // Appending keeps two starts at once from writing over each other.
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    if good == 0 {
        file.set_len(0).ok()?;
        file.write_all(PIPE_MAGIC).ok()?;
    } else if good < data.len() {
        file.set_len(good as u64).ok()?;
    }
    cache.file = Some(file);
    crate::log!(
        "d3d11: {} pipelines from earlier starts to make again",
        cache.waiting.len()
    );
    Some(cache)
}

/// Notes a pipeline a draw made, for later starts. A thread of its own
/// writes the file, so the draw doesn't wait for the disk.
fn note_pipeline(key: &PipeKey, elements: Option<&[Element]>, blend: &BlendDesc) {
    use std::io::Write;
    static WRITER: OnceLock<Option<std::sync::mpsc::Sender<Vec<u8>>>> = OnceLock::new();
    if !lock(pipe_cache()).known.insert(key.clone()) {
        return;
    }
    let writer = WRITER.get_or_init(|| {
        let mut file = lock(pipe_cache()).file.take()?;
        let (send, records) = std::sync::mpsc::channel::<Vec<u8>>();
        let spawned = std::thread::Builder::new()
            .name("d3d11 pipeline notes".into())
            .spawn(move || {
                for record in records {
                    if file.write_all(&record).is_err() {
                        log_once("can't write the pipeline cache");
                        return;
                    }
                }
            });
        spawned.is_ok().then_some(send)
    });
    if let Some(writer) = writer {
        let mut data = Vec::new();
        encode_pipeline(&mut data, key, elements, blend);
        let _ = writer.send(data);
    }
}

/// Queues the cached pipelines that `shader` lets the background threads
/// make now that the game has made it, as the others they need exist.
fn queue_prebuilds(gpu: &Arc<Gpu>, shader: u64) {
    if compile_threads() == 0 {
        return;
    }
    let cache = lock(pipe_cache());
    let Some(list) = cache.by_shader.get(&shader) else {
        return;
    };
    let libraries = lock(&gpu.libraries);
    let mut queued = lock(&gpu.prebuilds);
    let mut ready = Vec::new();
    for &at in list {
        let Some((key, elements, blend)) = cache.waiting.get(at) else {
            continue;
        };
        let made = [key.vs, key.hs, key.ps]
            .iter()
            .all(|k| *k == 0 || libraries.contains_key(k));
        if made && queued.insert(at) {
            ready.push(Prebuild {
                gpu: gpu.clone(),
                key: key.clone(),
                elements: elements.clone(),
                blend: *blend,
            });
        }
    }
    drop((queued, libraries, cache));
    if !ready.is_empty() {
        lock(&COMPILE_QUEUE).1.extend(ready);
        COMPILE_READY.notify_all();
    }
}

/// Makes a pipeline from the cache, unless a draw already has.
unsafe fn prebuild(work: Prebuild) {
    let Prebuild {
        gpu,
        key,
        elements,
        blend,
    } = work;
    if lock(&gpu.pipelines)
        .get(&key)
        .is_some_and(|slot| slot.made.get().is_some())
    {
        return;
    }
    let shader = |k: u64| -> Option<Option<Arc<Compiled>>> {
        if k == 0 {
            return Some(None);
        }
        let pending = lock(&gpu.libraries).get(&k).cloned()?;
        pending.get().cloned().map(Some)
    };
    let (Some(Some(vs)), Some(hs), Some(ps)) = (shader(key.vs), shader(key.hs), shader(key.ps))
    else {
        return;
    };
    let tessellation = hs.as_ref().and_then(|hs| hs.shader.tessellation.as_ref());
    let slot = gpu.pipe_slot(&key);
    // Only the thread that tried counts a failure.
    let mut tried = false;
    let made = slot.made.get_or_init(|| {
        tried = true;
        make_pipeline(
            &gpu,
            &key,
            &vs,
            tessellation,
            ps.as_ref(),
            elements.as_deref(),
            &blend,
        )
        .map(Arc::new)
    });
    if made.is_none() && tried {
        gpu.pipe_failed(&key, &slot);
    }
}

fn encode_pipeline(
    out: &mut Vec<u8>,
    key: &PipeKey,
    elements: Option<&[Element]>,
    blend: &BlendDesc,
) {
    out.push(key.mode);
    for value in [key.vs, key.hs, key.ps, key.layout, key.blend, key.depth] {
        out.extend(value.to_le_bytes());
    }
    for &stride in &key.strides {
        put_u32(out, stride);
    }
    for &color in &key.colors {
        out.extend(color.to_le_bytes());
    }
    put_u32(out, key.samples);
    out.push(key.topology_class);
    put_option(out, elements.as_ref(), |out, elements| {
        put_u32(out, elements.len() as u32);
        for e in *elements {
            put_str(out, &e.semantic);
            for value in [e.index, e.format, e.slot, e.offset, e.step] {
                put_u32(out, value);
            }
            out.push(e.per_instance as u8);
        }
    });
    put_u32(out, blend.AlphaToCoverageEnable as u32);
    put_u32(out, blend.IndependentBlendEnable as u32);
    for rt in &blend.RenderTarget {
        for value in [
            rt.BlendEnable as u32,
            rt.SrcBlend,
            rt.DestBlend,
            rt.BlendOp,
            rt.SrcBlendAlpha,
            rt.DestBlendAlpha,
            rt.BlendOpAlpha,
        ] {
            put_u32(out, value);
        }
        out.push(rt.RenderTargetWriteMask);
    }
}

fn decode_pipeline(r: &mut Reader) -> Option<(PipeKey, Option<Vec<Element>>, BlendDesc)> {
    let mode = r.u8()?;
    let [vs, hs, ps, layout, blend_hash, depth] = [(); 6].map(|_| r.u64());
    let mut strides = [0; VB_SLOTS];
    for stride in &mut strides {
        *stride = r.u32()?;
    }
    let mut colors = [0; RT_SLOTS];
    for color in &mut colors {
        *color = r.u64()?;
    }
    let samples = r.u32()?;
    let topology_class = r.u8()?;
    let elements = r.option(|r| {
        r.list(|r| {
            let semantic = r.string()?;
            let [index, format, slot, offset, step] = [(); 5].map(|_| r.u32());
            Some(Element {
                semantic,
                index: index?,
                format: format?,
                slot: slot?,
                offset: offset?,
                per_instance: r.u8()? != 0,
                step: step?,
            })
        })
    })?;
    let mut blend = DEFAULT_BLEND;
    blend.AlphaToCoverageEnable = r.u32()? as i32;
    blend.IndependentBlendEnable = r.u32()? as i32;
    for rt in &mut blend.RenderTarget {
        let [enable, src, dest, op, src_alpha, dest_alpha, op_alpha] = [(); 7].map(|_| r.u32());
        *rt = RenderTargetBlendDesc {
            BlendEnable: enable? as i32,
            SrcBlend: src?,
            DestBlend: dest?,
            BlendOp: op?,
            SrcBlendAlpha: src_alpha?,
            DestBlendAlpha: dest_alpha?,
            BlendOpAlpha: op_alpha?,
            RenderTargetWriteMask: r.u8()?,
        };
    }
    let key = PipeKey {
        mode,
        vs: vs?,
        hs: hs?,
        ps: ps?,
        layout: layout?,
        strides,
        blend: blend_hash?,
        colors,
        depth: depth?,
        samples,
        topology_class,
    };
    // A key that doesn't match what it's made from would never be found.
    let layout_hash = elements.as_ref().map_or(0, hash_of);
    (key.blend == hash_of(blend) && key.layout == layout_hash).then_some((key, elements, blend))
}

// ---- The disk cache of translations ----
//
// Each translation is a file named by its bytecode's hash, in a folder for
// this build of the program and its translator, so a new version never
// reads an old one's files. Folders of other builds are deleted.

static CACHE_FOLDER: RwLock<Option<Option<PathBuf>>> = RwLock::new(None);

/// Where translated shaders are kept between starts, or `None` to keep
/// none. Unless this is called, it is JUSTONMAC_SHADER_CACHE if that's set
/// (empty or 0 for none), or else ~/Library/Caches/justOnMac/shaders.
pub fn set_shader_cache(folder: Option<PathBuf>) {
    *CACHE_FOLDER.write().unwrap_or_else(PoisonError::into_inner) = Some(folder);
}

fn shader_cache() -> Option<PathBuf> {
    if let Some(chosen) = &*CACHE_FOLDER.read().unwrap_or_else(PoisonError::into_inner) {
        return chosen.clone();
    }
    match std::env::var_os("JUSTONMAC_SHADER_CACHE") {
        Some(folder) if folder.is_empty() || folder == "0" => None,
        Some(folder) => Some(PathBuf::from(folder)),
        None => std::env::home_dir().map(|home| home.join("Library/Caches/justOnMac/shaders")),
    }
}

/// The folder for this build's translations by `translator`, made if needed.
fn cache_folder(translator: Translator) -> Option<PathBuf> {
    static MADE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static PROGRAM: OnceLock<Option<(u64, u128)>> = OnceLock::new();
    let base = shader_cache()?;
    // A new build is a new program file. Translators are told apart by
    // where they are in it.
    let (size, modified) = (*PROGRAM.get_or_init(|| {
        let exe = std::env::current_exe().and_then(fs::metadata).ok()?;
        let modified = exe
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some((exe.len(), modified.as_nanos()))
    }))?;
    let place = (translator as usize).wrapping_sub(set_translator as *const () as usize);
    let build = hash_of((size, modified, place));
    let folder = base.join(format!("{build:016x}"));
    let mut made = lock(&MADE);
    if made.contains(&folder) {
        return Some(folder);
    }
    if let Err(why) = fs::create_dir_all(&folder) {
        log_once(&format!(
            "can't make the shader cache {}: {why}",
            folder.display()
        ));
        return None;
    }
    // Only one build uses the cache at a time, so the others' folders go,
    // unless another translator in this one made them.
    let ours: Vec<&PathBuf> = made.iter().chain([&folder]).collect();
    for entry in fs::read_dir(&base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        let is_build = name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit());
        if is_build && !ours.contains(&&path) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = fs::remove_dir_all(&path);
        }
    }
    made.push(folder.clone());
    Some(folder)
}

/// The first bytes of each cache file, which change when its layout does.
const CACHE_MAGIC: &[u8; 8] = b"JOMSHD01";

/// A second hash of the bytecode, so a file whose name collides isn't used.
fn check_hash(bytecode: &[u8]) -> u64 {
    hash_of((bytecode.len(), "check", bytecode))
}

fn read_cached(file: &Path, bytecode: &[u8]) -> Option<Translated> {
    let data = fs::read(file).ok()?;
    let mut reader = Reader(data.strip_prefix(CACHE_MAGIC)?);
    if reader.u64()? != check_hash(bytecode) {
        return None;
    }
    let shader = decode_translated(&mut reader);
    if shader.is_none() || !reader.0.is_empty() {
        log_once("a cached shader translation is damaged, so it's translated again");
        return None;
    }
    shader
}

fn write_cached(file: &Path, bytecode: &[u8], shader: &Translated) {
    let mut data = CACHE_MAGIC.to_vec();
    data.extend(check_hash(bytecode).to_le_bytes());
    encode_translated(&mut data, shader);
    // Write it whole under another name first, so a crash or another
    // process never leaves half a file.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temporary = file.with_extension(format!(
        "{}-{}.part",
        std::process::id(),
        NEXT.fetch_add(1, Relaxed)
    ));
    if fs::write(&temporary, &data).is_err() || fs::rename(&temporary, file).is_err() {
        let _ = fs::remove_file(&temporary);
        log_once(&format!(
            "can't write the shader cache in {}",
            file.display()
        ));
    }
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend(value.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, text: &str) {
    put_u32(out, text.len() as u32);
    out.extend(text.as_bytes());
}

fn put_option<T>(out: &mut Vec<u8>, value: Option<&T>, put: impl FnOnce(&mut Vec<u8>, &T)) {
    out.push(value.is_some() as u8);
    if let Some(value) = value {
        put(out, value);
    }
}

fn put_signatures(out: &mut Vec<u8>, signatures: &[shaders::Signature]) {
    put_u32(out, signatures.len() as u32);
    for shaders::Signature {
        semantic,
        index,
        register,
        mask,
    } in signatures
    {
        put_str(out, semantic);
        put_u32(out, *index);
        put_u32(out, *register);
        out.push(*mask);
    }
}

fn stage_number(stage: Stage) -> u8 {
    match stage {
        Stage::Vertex => 0,
        Stage::Pixel => 1,
        Stage::Geometry => 2,
        Stage::Hull => 3,
        Stage::Domain => 4,
        Stage::Compute => 5,
    }
}

fn buffer_number(buffer: Buffer) -> (u8, u32) {
    match buffer {
        Buffer::Resource(n) => (0, n),
        Buffer::Uav(n) => (1, n),
        Buffer::Counter(n) => (2, n),
        Buffer::Sizes => (3, 0),
        Buffer::Params => (4, 0),
        Buffer::Indices => (5, 0),
        Buffer::StageIn => (6, 0),
        Buffer::StageOut => (7, 0),
        Buffer::Patches => (8, 0),
        Buffer::TessFactors => (9, 0),
        Buffer::Counts => (10, 0),
    }
}

fn encode_translated(out: &mut Vec<u8>, shader: &Translated) {
    // Naming every field makes this fail to build when one is added.
    let Translated {
        stage,
        msl,
        entry,
        inputs,
        outputs,
        threads,
        buffers,
        constant_buffers,
        buffer_entry,
        draw_entry,
        output_registers,
        tessellation,
        geometry,
        early_depth,
    } = shader;
    out.push(stage_number(*stage));
    put_str(out, msl);
    put_str(out, entry);
    put_signatures(out, inputs);
    put_signatures(out, outputs);
    for n in threads {
        put_u32(out, *n);
    }
    put_u32(out, buffers.len() as u32);
    for (buffer, slot) in buffers {
        let (kind, n) = buffer_number(*buffer);
        out.push(kind);
        put_u32(out, n);
        put_u32(out, *slot);
    }
    put_u32(out, constant_buffers.len() as u32);
    for (slot, size) in constant_buffers {
        put_u32(out, *slot);
        put_u32(out, *size);
    }
    put_option(out, buffer_entry.as_ref(), |out, name| put_str(out, name));
    put_option(out, draw_entry.as_ref(), |out, name| put_str(out, name));
    put_u32(out, *output_registers);
    put_option(out, tessellation.as_ref(), |out, t| {
        let Tessellation {
            domain,
            partitioning,
            output_primitive,
            input_points,
            output_points,
            max_factor,
            patch_registers,
        } = t;
        for n in [
            domain,
            partitioning,
            output_primitive,
            input_points,
            output_points,
            &max_factor.to_bits(),
            patch_registers,
        ] {
            put_u32(out, *n);
        }
    });
    put_option(out, geometry.as_ref(), |out, g| {
        let shaders::Geometry {
            input_vertices,
            output_primitive,
            vertices,
            instances,
        } = g;
        for n in [input_vertices, output_primitive, vertices, instances] {
            put_u32(out, *n);
        }
    });
    out.push(*early_depth as u8);
}

/// Reads what `encode_translated` wrote.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes(&mut self, count: usize) -> Option<&[u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }

    fn string(&mut self) -> Option<String> {
        let size = self.u32()? as usize;
        String::from_utf8(self.bytes(size)?.to_vec()).ok()
    }

    fn option<T>(&mut self, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<Option<T>> {
        match self.u8()? {
            0 => Some(None),
            1 => read(self).map(Some),
            _ => None,
        }
    }

    fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let count = self.u32()? as usize;
        // Each item takes at least a byte, so a damaged count can't make a
        // huge list.
        if count > self.0.len() {
            return None;
        }
        (0..count).map(|_| read(self)).collect()
    }

    fn signatures(&mut self) -> Option<Vec<shaders::Signature>> {
        self.list(|r| {
            Some(shaders::Signature {
                semantic: r.string()?,
                index: r.u32()?,
                register: r.u32()?,
                mask: r.u8()?,
            })
        })
    }
}

fn decode_translated(r: &mut Reader) -> Option<Translated> {
    let stage = match r.u8()? {
        0 => Stage::Vertex,
        1 => Stage::Pixel,
        2 => Stage::Geometry,
        3 => Stage::Hull,
        4 => Stage::Domain,
        5 => Stage::Compute,
        _ => return None,
    };
    Some(Translated {
        stage,
        msl: r.string()?,
        entry: r.string()?,
        inputs: r.signatures()?,
        outputs: r.signatures()?,
        threads: [r.u32()?, r.u32()?, r.u32()?],
        buffers: r.list(|r| {
            let kind = r.u8()?;
            let n = r.u32()?;
            let buffer = match kind {
                0 => Buffer::Resource(n),
                1 => Buffer::Uav(n),
                2 => Buffer::Counter(n),
                3 => Buffer::Sizes,
                4 => Buffer::Params,
                5 => Buffer::Indices,
                6 => Buffer::StageIn,
                7 => Buffer::StageOut,
                8 => Buffer::Patches,
                9 => Buffer::TessFactors,
                10 => Buffer::Counts,
                _ => return None,
            };
            Some((buffer, r.u32()?))
        })?,
        constant_buffers: r.list(|r| Some((r.u32()?, r.u32()?)))?,
        buffer_entry: r.option(Reader::string)?,
        draw_entry: r.option(Reader::string)?,
        output_registers: r.u32()?,
        tessellation: r.option(|r| {
            Some(Tessellation {
                domain: r.u32()?,
                partitioning: r.u32()?,
                output_primitive: r.u32()?,
                input_points: r.u32()?,
                output_points: r.u32()?,
                max_factor: f32::from_bits(r.u32()?),
                patch_registers: r.u32()?,
            })
        })?,
        geometry: r.option(|r| {
            Some(shaders::Geometry {
                input_vertices: r.u32()?,
                output_primitive: r.u32()?,
                vertices: r.u32()?,
                instances: r.u32()?,
            })
        })?,
        early_depth: match r.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        },
    })
}

// ---- DXGI ----

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct ModeDesc {
    pub Width: u32,
    pub Height: u32,
    pub RefreshNumerator: u32,
    pub RefreshDenominator: u32,
    pub Format: u32,
    pub ScanlineOrdering: u32,
    pub Scaling: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SwapChainDesc {
    pub BufferDesc: ModeDesc,
    pub SampleCount: u32,
    pub SampleQuality: u32,
    pub BufferUsage: u32,
    pub BufferCount: u32,
    pub OutputWindow: usize,
    pub Windowed: i32,
    pub SwapEffect: u32,
    pub Flags: u32,
}

#[repr(C)]
pub struct AdapterDesc1 {
    pub Description: [u16; 128],
    pub VendorId: u32,
    pub DeviceId: u32,
    pub SubSysId: u32,
    pub Revision: u32,
    pub DedicatedVideoMemory: usize,
    pub DedicatedSystemMemory: usize,
    pub SharedSystemMemory: usize,
    pub LuidLow: u32,
    pub LuidHigh: i32,
    pub Flags: u32,
}

#[repr(C)]
pub struct OutputDesc {
    pub DeviceName: [u16; 32],
    pub DesktopCoordinates: [i32; 4],
    pub AttachedToDesktop: i32,
    pub Rotation: u32,
    pub Monitor: usize,
}

/// Games pick their code paths by GPU maker. Saying AMD keeps the game away
/// from NVIDIA-only features, such as CUDA, that macOS doesn't have.
const VENDOR_ID: u32 = 0x1002;
const DEVICE_ID: u32 = 0x67df;
/// The HMONITOR of the only display we report.
const MONITOR: usize = 0x10001;

unsafe extern "win64" fn dxgi_set_private_data(
    this: *mut Header,
    guid: *const Guid,
    size: u32,
    data: *const c_void,
) -> i32 {
    let value = (!data.is_null() && size > 0).then(|| {
        Private::Data(std::slice::from_raw_parts(data.cast::<u8>(), size as usize).to_vec())
    });
    set_private(&*this, guid, value)
}

unsafe extern "win64" fn dxgi_set_private_data_interface(
    this: *mut Header,
    guid: *const Guid,
    object: *mut c_void,
) -> i32 {
    add_ref_unknown(object);
    set_private(
        &*this,
        guid,
        (!object.is_null()).then(|| Private::Interface(Arc::new(Unknown(object)))),
    )
}

unsafe extern "win64" fn dxgi_get_private_data(
    this: *mut Header,
    guid: *const Guid,
    size: *mut u32,
    data: *mut c_void,
) -> i32 {
    get_private(&*this, guid, size, data)
}

unsafe extern "win64" fn no_parent(
    _this: *mut Header,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    E_NOINTERFACE
}

#[repr(C)]
pub struct Factory {
    head: Header,
    window: AtomicUsize,
}

static FACTORY_IIDS: [Guid; 3] = [IID_DXGI_OBJECT, IID_DXGI_FACTORY, IID_DXGI_FACTORY1];

static FACTORY_VTBL: Vtbl<14> = Vtbl([
    query_interface as *const c_void,
    add_ref as *const c_void,
    release as *const c_void,
    dxgi_set_private_data as *const c_void,
    dxgi_set_private_data_interface as *const c_void,
    dxgi_get_private_data as *const c_void,
    no_parent as *const c_void,
    factory_enum_adapters as *const c_void,
    factory_make_window_association as *const c_void,
    factory_get_window_association as *const c_void,
    factory_create_swap_chain as *const c_void,
    factory_create_software_adapter as *const c_void,
    factory_enum_adapters as *const c_void,
    factory_is_current as *const c_void,
]);

fn new_factory() -> Ref<Factory> {
    Ref::new(Factory {
        head: Header::new::<Factory>(FACTORY_VTBL.ptr(), &FACTORY_IIDS),
        window: AtomicUsize::new(0),
    })
}

unsafe extern "win64" fn factory_enum_adapters(
    this: *mut Factory,
    index: u32,
    out: *mut *mut Adapter,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    *out = null_mut();
    if index > 0 || metal_device().is_none() {
        return DXGI_ERROR_NOT_FOUND;
    }
    let factory = Ref::from_raw(this).unwrap();
    *out = new_adapter(factory).into_raw();
    S_OK
}

unsafe extern "win64" fn factory_make_window_association(
    this: *mut Factory,
    window: usize,
    _flags: u32,
) -> i32 {
    (*this).window.store(window, Relaxed);
    S_OK
}

unsafe extern "win64" fn factory_get_window_association(
    this: *mut Factory,
    window: *mut usize,
) -> i32 {
    if window.is_null() {
        return E_INVALIDARG;
    }
    *window = (*this).window.load(Relaxed);
    S_OK
}

unsafe extern "win64" fn factory_create_software_adapter(
    _this: *mut Factory,
    _module: usize,
    out: *mut *mut Adapter,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    DXGI_ERROR_UNSUPPORTED
}

unsafe extern "win64" fn factory_is_current(_this: *mut Factory) -> i32 {
    1
}

unsafe extern "win64" fn factory_create_swap_chain(
    this: *mut Factory,
    device: *mut c_void,
    desc: *const SwapChainDesc,
    out: *mut *mut SwapChain,
) -> i32 {
    if out.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    *out = null_mut();
    let Some(device) = device_from_unknown(device) else {
        return E_INVALIDARG;
    };
    let factory = Ref::from_raw(this).unwrap();
    match new_swap_chain(factory, device, *desc) {
        Ok(chain) => {
            *out = chain.into_raw();
            S_OK
        }
        Err(code) => code,
    }
}

#[repr(C)]
pub struct Adapter {
    head: Header,
    factory: Ref<Factory>,
}

static ADAPTER_IIDS: [Guid; 3] = [IID_DXGI_OBJECT, IID_DXGI_ADAPTER, IID_DXGI_ADAPTER1];

static ADAPTER_VTBL: Vtbl<11> = Vtbl([
    query_interface as *const c_void,
    add_ref as *const c_void,
    release as *const c_void,
    dxgi_set_private_data as *const c_void,
    dxgi_set_private_data_interface as *const c_void,
    dxgi_get_private_data as *const c_void,
    adapter_get_parent as *const c_void,
    adapter_enum_outputs as *const c_void,
    adapter_get_desc as *const c_void,
    adapter_check_interface_support as *const c_void,
    adapter_get_desc1 as *const c_void,
]);

fn new_adapter(factory: Ref<Factory>) -> Ref<Adapter> {
    Ref::new(Adapter {
        head: Header::new::<Adapter>(ADAPTER_VTBL.ptr(), &ADAPTER_IIDS),
        factory,
    })
}

unsafe extern "win64" fn adapter_get_parent(
    this: *mut Adapter,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query_interface((*this).factory.ptr().cast(), iid, out)
}

unsafe extern "win64" fn adapter_enum_outputs(
    this: *mut Adapter,
    index: u32,
    out: *mut *mut Output,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    *out = null_mut();
    if index > 0 {
        return DXGI_ERROR_NOT_FOUND;
    }
    let adapter = Ref::from_raw(this).unwrap();
    *out = Ref::new(Output {
        head: Header::new::<Output>(OUTPUT_VTBL.ptr(), &OUTPUT_IIDS),
        adapter,
    })
    .into_raw();
    S_OK
}

unsafe fn fill_adapter_desc(desc: *mut AdapterDesc1, with_flags: bool) {
    let Some(device) = metal_device() else { return };
    let name = autoreleasepool(|| ns_string(msg!(device, "name")));
    let mut description = [0u16; 128];
    for (slot, unit) in description.iter_mut().take(127).zip(name.encode_utf16()) {
        *slot = unit;
    }
    let memory = msg!(device, "recommendedMaxWorkingSetSize"; u64) as usize;
    let size = if with_flags {
        size_of::<AdapterDesc1>()
    } else {
        304
    };
    ptr::write_bytes(desc.cast::<u8>(), 0, size);
    (*desc).Description = description;
    (*desc).VendorId = VENDOR_ID;
    (*desc).DeviceId = DEVICE_ID;
    (*desc).DedicatedVideoMemory = memory.min(usize::MAX / 2);
    (*desc).SharedSystemMemory = memory / 2;
    (*desc).LuidLow = 0x1234;
}

unsafe extern "win64" fn adapter_get_desc(_this: *mut Adapter, desc: *mut AdapterDesc1) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    fill_adapter_desc(desc, false);
    S_OK
}

unsafe extern "win64" fn adapter_get_desc1(_this: *mut Adapter, desc: *mut AdapterDesc1) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    fill_adapter_desc(desc, true);
    S_OK
}

unsafe extern "win64" fn adapter_check_interface_support(
    _this: *mut Adapter,
    iid: *const Guid,
    version: *mut i64,
) -> i32 {
    // Only Direct3D 10 asks this, and we don't provide it.
    let _ = (iid, version);
    DXGI_ERROR_UNSUPPORTED
}

#[repr(C)]
pub struct Output {
    head: Header,
    adapter: Ref<Adapter>,
}

static OUTPUT_IIDS: [Guid; 2] = [IID_DXGI_OBJECT, IID_DXGI_OUTPUT];

static OUTPUT_VTBL: Vtbl<19> = Vtbl([
    query_interface as *const c_void,
    add_ref as *const c_void,
    release as *const c_void,
    dxgi_set_private_data as *const c_void,
    dxgi_set_private_data_interface as *const c_void,
    dxgi_get_private_data as *const c_void,
    output_get_parent as *const c_void,
    output_get_desc as *const c_void,
    output_get_display_mode_list as *const c_void,
    output_find_closest_matching_mode as *const c_void,
    output_wait_for_vblank as *const c_void,
    output_take_ownership as *const c_void,
    output_release_ownership as *const c_void,
    output_get_gamma_control_capabilities as *const c_void,
    output_set_gamma_control as *const c_void,
    output_get_gamma_control as *const c_void,
    output_set_display_surface as *const c_void,
    output_get_display_surface_data as *const c_void,
    output_get_frame_statistics as *const c_void,
]);

unsafe extern "win64" fn output_get_parent(
    this: *mut Output,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query_interface((*this).adapter.ptr().cast(), iid, out)
}

/// The main display's modes as (width, height, refresh rate), smallest first.
fn display_modes() -> Vec<(u32, u32, u32)> {
    if let Some(provider) = mode_provider() {
        return provider().0;
    }
    let mut modes = Vec::new();
    unsafe {
        let display = CGMainDisplayID();
        let all = CGDisplayCopyAllDisplayModes(display, null_mut());
        if !all.is_null() {
            for i in 0..CFArrayGetCount(all) {
                let mode = CFArrayGetValueAtIndex(all, i);
                let rate = CGDisplayModeGetRefreshRate(mode).round() as u32;
                modes.push((
                    CGDisplayModeGetPixelWidth(mode) as u32,
                    CGDisplayModeGetPixelHeight(mode) as u32,
                    if rate == 0 { 60 } else { rate },
                ));
            }
            CFRelease(all);
        }
    }
    if modes.is_empty() {
        modes.push(current_display_mode());
    }
    for common in [(1280, 720), (1600, 900), (1920, 1080)] {
        let (width, height, rate) = current_display_mode();
        if common.0 <= width && common.1 <= height {
            modes.push((common.0, common.1, rate));
        }
    }
    modes.sort();
    modes.dedup();
    modes
}

fn current_display_mode() -> (u32, u32, u32) {
    if let Some(provider) = mode_provider() {
        return provider().1;
    }
    unsafe {
        let mode = CGDisplayCopyDisplayMode(CGMainDisplayID());
        if mode.is_null() {
            return (1920, 1080, 60);
        }
        let rate = CGDisplayModeGetRefreshRate(mode).round() as u32;
        let current = (
            CGDisplayModeGetPixelWidth(mode) as u32,
            CGDisplayModeGetPixelHeight(mode) as u32,
            if rate == 0 { 60 } else { rate },
        );
        CGDisplayModeRelease(mode);
        current
    }
}

unsafe extern "win64" fn output_get_desc(_this: *mut Output, desc: *mut OutputDesc) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let (width, height, _) = current_display_mode();
    let mut name = [0u16; 32];
    for (slot, unit) in name.iter_mut().zip(r"\\.\DISPLAY1".encode_utf16()) {
        *slot = unit;
    }
    *desc = OutputDesc {
        DeviceName: name,
        DesktopCoordinates: [0, 0, width as i32, height as i32],
        AttachedToDesktop: 1,
        Rotation: 1,
        Monitor: MONITOR,
    };
    S_OK
}

/// The formats a display can show.
fn display_format(format: u32) -> bool {
    matches!(format, 24 | 28 | 29 | 87 | 91 | 10)
}

unsafe extern "win64" fn output_get_display_mode_list(
    _this: *mut Output,
    format: u32,
    _flags: u32,
    count: *mut u32,
    desc: *mut ModeDesc,
) -> i32 {
    if count.is_null() {
        return E_INVALIDARG;
    }
    let modes = if display_format(format) {
        display_modes()
    } else {
        Vec::new()
    };
    if desc.is_null() {
        *count = modes.len() as u32;
        return S_OK;
    }
    let room = *count as usize;
    for (i, (width, height, rate)) in modes.iter().take(room).enumerate() {
        *desc.add(i) = ModeDesc {
            Width: *width,
            Height: *height,
            RefreshNumerator: *rate,
            RefreshDenominator: 1,
            Format: format,
            ScanlineOrdering: 1,
            Scaling: 0,
        };
    }
    *count = modes.len().min(room) as u32;
    if room < modes.len() {
        DXGI_ERROR_MORE_DATA
    } else {
        S_OK
    }
}

unsafe extern "win64" fn output_find_closest_matching_mode(
    _this: *mut Output,
    want: *const ModeDesc,
    closest: *mut ModeDesc,
    _device: *mut c_void,
) -> i32 {
    if want.is_null() || closest.is_null() {
        return E_INVALIDARG;
    }
    let want = *want;
    let rate = |m: &ModeDesc| {
        if m.RefreshDenominator == 0 {
            0.0
        } else {
            m.RefreshNumerator as f64 / m.RefreshDenominator as f64
        }
    };
    let wanted_rate = rate(&want);
    let best = display_modes()
        .into_iter()
        .min_by_key(|&(width, height, refresh)| {
            let size = if want.Width == 0 {
                0
            } else {
                (width as i64 - want.Width as i64).abs()
                    + (height as i64 - want.Height as i64).abs()
            };
            let refresh = if wanted_rate == 0.0 {
                0
            } else {
                (refresh as f64 - wanted_rate).abs() as i64
            };
            size * 1000 + refresh
        });
    let Some((width, height, refresh)) = best else {
        return DXGI_ERROR_NOT_FOUND;
    };
    *closest = ModeDesc {
        Width: width,
        Height: height,
        RefreshNumerator: refresh,
        RefreshDenominator: 1,
        Format: if want.Format == 0 { 28 } else { want.Format },
        ScanlineOrdering: 1,
        Scaling: 0,
    };
    S_OK
}

unsafe extern "win64" fn output_wait_for_vblank(_this: *mut Output) -> i32 {
    let (_, _, rate) = current_display_mode();
    std::thread::sleep(Duration::from_micros(1_000_000 / rate.max(1) as u64));
    S_OK
}

unsafe extern "win64" fn output_take_ownership(
    _this: *mut Output,
    _device: *mut c_void,
    _exclusive: i32,
) -> i32 {
    S_OK
}

unsafe extern "win64" fn output_release_ownership(_this: *mut Output) {}

unsafe extern "win64" fn output_get_gamma_control_capabilities(
    _this: *mut Output,
    caps: *mut c_void,
) -> i32 {
    let _ = caps;
    DXGI_ERROR_INVALID_CALL
}

unsafe extern "win64" fn output_set_gamma_control(
    _this: *mut Output,
    _gamma: *const c_void,
) -> i32 {
    S_OK
}

unsafe extern "win64" fn output_get_gamma_control(_this: *mut Output, _gamma: *mut c_void) -> i32 {
    DXGI_ERROR_INVALID_CALL
}

unsafe extern "win64" fn output_set_display_surface(
    _this: *mut Output,
    _surface: *mut c_void,
) -> i32 {
    E_NOTIMPL
}

unsafe extern "win64" fn output_get_display_surface_data(
    _this: *mut Output,
    _surface: *mut c_void,
) -> i32 {
    E_NOTIMPL
}

unsafe extern "win64" fn output_get_frame_statistics(
    _this: *mut Output,
    _stats: *mut c_void,
) -> i32 {
    DXGI_ERROR_FRAME_STATISTICS_DISJOINT
}

// ---- The device ----

/// Our ID3D11Device. It's also the game's IDXGIDevice1, through `dxgi`.
#[repr(C)]
pub struct Device {
    head: Header,
    dxgi: DxgiFace,
    gpu: Arc<Gpu>,
    adapter: Ref<Adapter>,
    context: OnceLock<Ref<Context>>,
    flags: u32,
    level: u32,
    exception_mode: AtomicU32,
    latency: AtomicU32,
    /// See [`internal_refs`].
    internal: Mutex<u32>,
}

/// The IDXGIDevice1 face of a device.
#[repr(C)]
struct DxgiFace {
    vtbl: *const c_void,
    device: *mut Device,
}

static DEVICE_VTBL: Vtbl<43> = Vtbl([
    device_query_interface as *const c_void,
    add_ref as *const c_void,
    device_release as *const c_void,
    device_create_buffer as *const c_void,
    device_create_texture1d as *const c_void,
    device_create_texture2d as *const c_void,
    device_create_texture3d as *const c_void,
    device_create_shader_resource_view as *const c_void,
    device_create_unordered_access_view as *const c_void,
    device_create_render_target_view as *const c_void,
    device_create_depth_stencil_view as *const c_void,
    device_create_input_layout as *const c_void,
    device_create_vertex_shader as *const c_void,
    device_create_geometry_shader as *const c_void,
    device_create_geometry_shader_with_stream_output as *const c_void,
    device_create_pixel_shader as *const c_void,
    device_create_hull_shader as *const c_void,
    device_create_domain_shader as *const c_void,
    device_create_compute_shader as *const c_void,
    device_create_class_linkage as *const c_void,
    device_create_blend_state as *const c_void,
    device_create_depth_stencil_state as *const c_void,
    device_create_rasterizer_state as *const c_void,
    device_create_sampler_state as *const c_void,
    device_create_query as *const c_void,
    device_create_predicate as *const c_void,
    device_create_counter as *const c_void,
    device_create_deferred_context as *const c_void,
    device_open_shared_resource as *const c_void,
    device_check_format_support as *const c_void,
    device_check_multisample_quality_levels as *const c_void,
    device_check_counter_info as *const c_void,
    device_check_counter as *const c_void,
    device_check_feature_support as *const c_void,
    device_get_private_data as *const c_void,
    device_set_private_data as *const c_void,
    device_set_private_data_interface as *const c_void,
    device_get_feature_level as *const c_void,
    device_get_creation_flags as *const c_void,
    device_get_device_removed_reason as *const c_void,
    device_get_immediate_context as *const c_void,
    device_set_exception_mode as *const c_void,
    device_get_exception_mode as *const c_void,
]);

static DXGI_DEVICE_VTBL: Vtbl<14> = Vtbl([
    dxgi_device_query_interface as *const c_void,
    dxgi_device_add_ref as *const c_void,
    dxgi_device_release as *const c_void,
    dxgi_device_set_private_data as *const c_void,
    dxgi_device_set_private_data_interface as *const c_void,
    dxgi_device_get_private_data as *const c_void,
    dxgi_device_get_parent as *const c_void,
    dxgi_device_get_adapter as *const c_void,
    dxgi_device_create_surface as *const c_void,
    dxgi_device_query_resource_residency as *const c_void,
    dxgi_device_set_gpu_thread_priority as *const c_void,
    dxgi_device_get_gpu_thread_priority as *const c_void,
    dxgi_device_set_maximum_frame_latency as *const c_void,
    dxgi_device_get_maximum_frame_latency as *const c_void,
]);

unsafe fn new_device(
    adapter: Option<Ref<Adapter>>,
    flags: u32,
    level: u32,
) -> Result<Ref<Device>, i32> {
    let gpu = Gpu::new().ok_or(DXGI_ERROR_UNSUPPORTED)?;
    let adapter = adapter.unwrap_or_else(|| new_adapter(new_factory()));
    let device = Ref::new(Device {
        head: Header::new::<Device>(DEVICE_VTBL.ptr(), &[]),
        dxgi: DxgiFace {
            vtbl: DXGI_DEVICE_VTBL.ptr(),
            device: null_mut(),
        },
        gpu,
        adapter,
        context: OnceLock::new(),
        flags,
        level,
        exception_mode: AtomicU32::new(0),
        latency: AtomicU32::new(3),
        internal: Mutex::new(1),
    });
    (*device.ptr()).dxgi.device = device.ptr();
    // Not counted, as the device owns its immediate context.
    let context = new_context(Ref(device.0), false, 0);
    let _ = device.context.set(context);
    Ok(device)
}

/// Our device, from any of its interfaces.
unsafe fn device_from_unknown(object: *mut c_void) -> Option<Ref<Device>> {
    if object.is_null() {
        return None;
    }
    let vtbl = *(object as *const *const c_void);
    if vtbl == DEVICE_VTBL.ptr() {
        Ref::from_raw(object.cast::<Device>())
    } else if vtbl == DXGI_DEVICE_VTBL.ptr() {
        Ref::from_raw((*object.cast::<DxgiFace>()).device)
    } else {
        None
    }
}

impl Device {
    fn context(&self) -> &Ref<Context> {
        self.context.get().expect("the device has its context")
    }
}

/// The game's Release of the device, through any of its interfaces or its
/// immediate context.
///
/// The immediate context holds what's bound to it, and each of those holds
/// the device, so they'd keep each other alive forever. When the game lets
/// go of its last reference, then, the context lets go of what's bound,
/// which frees the device unless the game still holds one of its objects.
/// Getting the device from that object works as before.
unsafe extern "win64" fn device_release(this: *mut Device) -> u32 {
    let mut internal = lock(&(*this).internal);
    let left = (*this).head.refs.fetch_sub(1, AcqRel) - 1;
    // Once only our own references are left, it lets go of what the
    // immediate context holds. A reference of its own keeps the device
    // until then, as the encoding thread may let go of the others.
    let keep = (left != 0 && left == *internal).then(|| {
        add_ref(this.cast());
        *internal += 1;
        Ref(NonNull::new_unchecked(this))
    });
    drop(internal);
    if left == 0 {
        ((*this).head.free)(this.cast());
    } else if let Some(keep) = keep {
        unbind_all(keep);
    }
    left
}

/// Lets go of everything the immediate context holds, once the work it
/// has recorded is sent to the GPU, then of `device`, which may free it.
unsafe fn unbind_all(device: Ref<Device>) {
    let Some(context) = device.context.get().cloned() else {
        return;
    };
    if let Some(worker) = context.worker.clone() {
        drop(std::mem::take(&mut *lock(&context.shadow)));
        // Only the game's threads let go of the game's references, and the
        // encoding thread can't wait for itself.
        let on_worker = ENCODER_THREAD.get() == Arc::as_ptr(&worker) as usize;
        let (device, here) = match on_worker {
            true => (Some(device), None),
            false => (None, Some(device)),
        };
        context.run_once(move |imm| {
            // Before the device, which they may hold. The game's thread may
            // look for the thread's graves before this batch hands them over.
            drop(GRAVES.with_borrow_mut(std::mem::take));
            let state = std::mem::take(&mut imm.st);
            let occlusion = imm.ex.as_mut().and_then(|ex| {
                autoreleasepool(|| ex.flush());
                // They hold the device. Their answers come from their slots.
                ex.counting.clear();
                ex.occlusion.take()
            });
            drop((state, occlusion));
            // Last, as it may free the device and its context.
            drop(device);
        });
        drop(context);
        worker.catch_up();
        // Here, on the game's thread, as is the device's teardown.
        let released = take_game_releases(&worker);
        drop(worker);
        released.let_go();
        drop(here);
        return;
    }
    // Something here may be releasing the device while it holds the lock.
    // It'll check again when the game next lets go.
    let Ok(mut imm) = context.imm.try_lock() else {
        return;
    };
    let state = std::mem::take(&mut imm.st);
    let occlusion = imm.ex.as_mut().and_then(|ex| {
        autoreleasepool(|| ex.flush());
        ex.counting.clear();
        ex.occlusion.take()
    });
    drop(imm);
    drop((state, occlusion, context));
    drop(device);
}

unsafe extern "win64" fn device_query_interface(
    this: *mut Device,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    let iid = *iid;
    if iid == IID_IUNKNOWN || iid == IID_D3D11_DEVICE {
        add_ref(this.cast());
        *out = this.cast();
        S_OK
    } else if iid == IID_DXGI_OBJECT || iid == IID_DXGI_DEVICE || iid == IID_DXGI_DEVICE1 {
        add_ref(this.cast());
        *out = (&raw mut (*this).dxgi).cast();
        S_OK
    } else {
        *out = null_mut();
        log_once(&format!("device has no interface {iid:02x?}"));
        E_NOINTERFACE
    }
}

unsafe extern "win64" fn device_get_private_data(
    this: *mut Device,
    guid: *const Guid,
    size: *mut u32,
    data: *mut c_void,
) -> i32 {
    get_private(&(*this).head, guid, size, data)
}

unsafe extern "win64" fn device_set_private_data(
    this: *mut Device,
    guid: *const Guid,
    size: u32,
    data: *const c_void,
) -> i32 {
    dxgi_set_private_data(this.cast(), guid, size, data)
}

unsafe extern "win64" fn device_set_private_data_interface(
    this: *mut Device,
    guid: *const Guid,
    object: *mut c_void,
) -> i32 {
    dxgi_set_private_data_interface(this.cast(), guid, object)
}

unsafe extern "win64" fn device_get_feature_level(this: *mut Device) -> u32 {
    (*this).level
}

unsafe extern "win64" fn device_get_creation_flags(this: *mut Device) -> u32 {
    (*this).flags
}

unsafe extern "win64" fn device_get_device_removed_reason(_this: *mut Device) -> i32 {
    S_OK
}

unsafe extern "win64" fn device_get_immediate_context(this: *mut Device, out: *mut *mut Context) {
    give_context(out, (*this).context());
}

unsafe extern "win64" fn device_set_exception_mode(this: *mut Device, flags: u32) -> i32 {
    (*this).exception_mode.store(flags, Relaxed);
    S_OK
}

unsafe extern "win64" fn device_get_exception_mode(this: *mut Device) -> u32 {
    (*this).exception_mode.load(Relaxed)
}

unsafe extern "win64" fn device_open_shared_resource(
    _this: *mut Device,
    _handle: usize,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    E_NOTIMPL
}

/// What a format can do, as D3D11_FORMAT_SUPPORT bits.
fn format_support(format: u32) -> u32 {
    let info = fmt(format);
    let mut support = 0;
    if vertex_format(format) != 0 {
        support |= 0x2; // vertex buffer
    }
    if matches!(format, 42 | 57) {
        support |= 0x4; // index buffer
    }
    if info.mtl != 0 && !info.has(F_TYPELESS)
        || info.bytes > 0 && !info.has(F_DEPTH) && !info.has(F_BC)
    {
        support |= 0x1; // buffer
    }
    if info.mtl == 0 {
        return support;
    }
    if info.has(F_TYPELESS) {
        return support | 0x10 | 0x20 | 0x40 | 0x80 | 0x1000 | 0x100000;
    }
    support |= 0x10 | 0x20 | 0x80 | 0x100 | 0x1000 | 0x20000 | 0x100000; // textures, load, mips, CPU, cast
    if !info.has(F_DEPTH) {
        support |= 0x40; // 3D
    }
    if !info.has(F_INT) {
        support |= 0x200 | 0x800 | 0x800000; // sample, gather
    }
    if info.has(F_DEPTH) {
        support |= 0x10000 | 0x400 | 0x4000000 | 0x200000 | 0x400000;
    } else if !info.has(F_NO_RT) {
        support |= 0x4000 | 0x200000 | 0x400000; // render target, multisample
        if !info.has(F_INT) {
            support |= 0x8000 | 0x2000 | 0x40000; // blend, mip autogen, resolve
        }
        if !info.has(F_SRGB) {
            support |= 0x2000000; // typed UAV
        }
    }
    if display_format(format) {
        support |= 0x80000 | 0x1000000;
    }
    support
}

unsafe extern "win64" fn device_check_format_support(
    _this: *mut Device,
    format: u32,
    support: *mut u32,
) -> i32 {
    if support.is_null() {
        return E_INVALIDARG;
    }
    *support = format_support(format);
    if *support == 0 { E_FAIL } else { S_OK }
}

unsafe extern "win64" fn device_check_multisample_quality_levels(
    this: *mut Device,
    format: u32,
    count: u32,
    levels: *mut u32,
) -> i32 {
    if levels.is_null() {
        return E_INVALIDARG;
    }
    let info = fmt(format);
    let supported = count == 1
        || info.mtl != 0
            && !info.has(F_BC)
            && !info.has(F_NO_RT)
            && msg!(Arc::as_ref(&(*this).gpu).device, "supportsTextureSampleCount:", count as usize => usize; bool);
    *levels = supported as u32;
    S_OK
}

unsafe extern "win64" fn device_check_counter_info(_this: *mut Device, info: *mut [u32; 3]) {
    if !info.is_null() {
        *info = [0x40000000, 0, 0];
    }
}

unsafe extern "win64" fn device_check_counter(
    _this: *mut Device,
    _desc: *const c_void,
    _ty: *mut u32,
    _active: *mut u32,
    _name: *mut c_char,
    _name_length: *mut u32,
    _units: *mut c_char,
    _units_length: *mut u32,
    _description: *mut c_char,
    _description_length: *mut u32,
) -> i32 {
    E_INVALIDARG
}

unsafe extern "win64" fn device_check_feature_support(
    _this: *mut Device,
    feature: u32,
    data: *mut c_void,
    size: u32,
) -> i32 {
    if data.is_null() {
        return E_INVALIDARG;
    }
    let words = data.cast::<u32>();
    let expect = |want: u32| size == want;
    match feature {
        // Threading: creating from many threads works, and command lists
        // count as the driver's. Games told they aren't work around an old
        // runtime bug by moving a deferred UpdateSubresource's source back
        // by its box's offset, which here would read the wrong memory.
        0 if expect(8) => {
            *words = 1;
            *words.add(1) = 1;
        }
        // Doubles in shaders.
        1 if expect(4) => *words = 0,
        2 if expect(8) => *words.add(1) = format_support(*words),
        3 if expect(8) => *words.add(1) = 0,
        // Compute shaders and raw buffers on 10.x hardware.
        4 if expect(4) => *words = 1,
        5 if expect(56) => ptr::write_bytes(data.cast::<u8>(), 0, 56),
        6 if expect(4) => *words = 0,
        7 if expect(4) => *words = 1,
        8 if expect(8) => ptr::write_bytes(data.cast::<u8>(), 0, 8),
        9 if expect(4) => *words = 1,
        _ => return E_INVALIDARG,
    }
    S_OK
}

unsafe fn dxgi_face_device(this: *mut DxgiFace) -> *mut Device {
    (*this).device
}

unsafe extern "win64" fn dxgi_device_query_interface(
    this: *mut DxgiFace,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    device_query_interface(dxgi_face_device(this), iid, out)
}

unsafe extern "win64" fn dxgi_device_add_ref(this: *mut DxgiFace) -> u32 {
    add_ref(dxgi_face_device(this).cast())
}

unsafe extern "win64" fn dxgi_device_release(this: *mut DxgiFace) -> u32 {
    device_release(dxgi_face_device(this))
}

unsafe extern "win64" fn dxgi_device_set_private_data(
    this: *mut DxgiFace,
    guid: *const Guid,
    size: u32,
    data: *const c_void,
) -> i32 {
    dxgi_set_private_data(dxgi_face_device(this).cast(), guid, size, data)
}

unsafe extern "win64" fn dxgi_device_set_private_data_interface(
    this: *mut DxgiFace,
    guid: *const Guid,
    object: *mut c_void,
) -> i32 {
    dxgi_set_private_data_interface(dxgi_face_device(this).cast(), guid, object)
}

unsafe extern "win64" fn dxgi_device_get_private_data(
    this: *mut DxgiFace,
    guid: *const Guid,
    size: *mut u32,
    data: *mut c_void,
) -> i32 {
    get_private(&(*dxgi_face_device(this)).head, guid, size, data)
}

unsafe extern "win64" fn dxgi_device_get_parent(
    this: *mut DxgiFace,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query_interface((*dxgi_face_device(this)).adapter.ptr().cast(), iid, out)
}

unsafe extern "win64" fn dxgi_device_get_adapter(
    this: *mut DxgiFace,
    out: *mut *mut Adapter,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    give(out, Some(&(*dxgi_face_device(this)).adapter));
    S_OK
}

unsafe extern "win64" fn dxgi_device_create_surface(
    _this: *mut DxgiFace,
    _desc: *const c_void,
    _count: u32,
    _usage: u32,
    _shared: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    E_NOTIMPL
}

unsafe extern "win64" fn dxgi_device_query_resource_residency(
    _this: *mut DxgiFace,
    _resources: *const *mut c_void,
    status: *mut u32,
    count: u32,
) -> i32 {
    for i in 0..count as usize {
        if !status.is_null() {
            *status.add(i) = 1; // fully resident
        }
    }
    S_OK
}

unsafe extern "win64" fn dxgi_device_set_gpu_thread_priority(
    _this: *mut DxgiFace,
    _priority: i32,
) -> i32 {
    S_OK
}

unsafe extern "win64" fn dxgi_device_get_gpu_thread_priority(
    _this: *mut DxgiFace,
    priority: *mut i32,
) -> i32 {
    if priority.is_null() {
        return E_INVALIDARG;
    }
    *priority = 0;
    S_OK
}

unsafe extern "win64" fn dxgi_device_set_maximum_frame_latency(
    this: *mut DxgiFace,
    latency: u32,
) -> i32 {
    let latency = if latency == 0 { 3 } else { latency.min(16) };
    (*dxgi_face_device(this)).latency.store(latency, Relaxed);
    S_OK
}

unsafe extern "win64" fn dxgi_device_get_maximum_frame_latency(
    this: *mut DxgiFace,
    latency: *mut u32,
) -> i32 {
    if latency.is_null() {
        return E_INVALIDARG;
    }
    *latency = (*dxgi_face_device(this)).latency.load(Relaxed);
    S_OK
}

// ---- Resources ----

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct BufferDesc {
    pub ByteWidth: u32,
    pub Usage: u32,
    pub BindFlags: u32,
    pub CPUAccessFlags: u32,
    pub MiscFlags: u32,
    pub StructureByteStride: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SubresourceData {
    pub pSysMem: *const c_void,
    pub SysMemPitch: u32,
    pub SysMemSlicePitch: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Texture1DDesc {
    pub Width: u32,
    pub MipLevels: u32,
    pub ArraySize: u32,
    pub Format: u32,
    pub Usage: u32,
    pub BindFlags: u32,
    pub CPUAccessFlags: u32,
    pub MiscFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Texture2DDesc {
    pub Width: u32,
    pub Height: u32,
    pub MipLevels: u32,
    pub ArraySize: u32,
    pub Format: u32,
    pub SampleCount: u32,
    pub SampleQuality: u32,
    pub Usage: u32,
    pub BindFlags: u32,
    pub CPUAccessFlags: u32,
    pub MiscFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Texture3DDesc {
    pub Width: u32,
    pub Height: u32,
    pub Depth: u32,
    pub MipLevels: u32,
    pub Format: u32,
    pub Usage: u32,
    pub BindFlags: u32,
    pub CPUAccessFlags: u32,
    pub MiscFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Box3 {
    pub left: u32,
    pub top: u32,
    pub front: u32,
    pub right: u32,
    pub bottom: u32,
    pub back: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MappedSubresource {
    pub pData: *mut c_void,
    pub RowPitch: u32,
    pub DepthPitch: u32,
}

/// Every resource's description, whatever its kind.
#[derive(Clone, Copy, Default, Debug)]
struct Desc {
    width: u32,
    height: u32,
    depth: u32,
    mips: u32,
    array: u32,
    format: u32,
    samples: u32,
    quality: u32,
    usage: u32,
    bind: u32,
    cpu: u32,
    misc: u32,
    stride: u32,
}

/// Our ID3D11Buffer, ID3D11Texture1D, ID3D11Texture2D and ID3D11Texture3D.
#[repr(C)]
pub struct Resource {
    head: Header,
    device: Ref<Device>,
    dim: u32,
    desc: Desc,
    fmt: Fmt,
    /// The newest command buffer that uses it.
    used: AtomicU64,
    /// Whether the GPU writes it, so the CPU's copy may be stale.
    gpu_written: AtomicBool,
    /// The newest command buffer that writes it. Once that's done, the CPU
    /// sees what the GPU wrote.
    written: AtomicU64,
    /// The newest command buffer whose main part writes it, after its early
    /// uploads. Work moved before that part can read it if this is older.
    main_written: AtomicU64,
    /// Calls the encoding thread hasn't run yet that use it, counted for
    /// staging resources only (see `QueuedUse`).
    queued: AtomicU32,
    /// The encoding thread's queue position of the last of those calls.
    last_queued: AtomicU64,
    eviction: AtomicU32,
    /// How many of its views the game holds, for ResizeBuffers.
    game_views: AtomicU32,
    /// Whether it's a swap chain's back buffer.
    back_buffer: AtomicBool,
    /// For a back buffer, how many deferred contexts and command lists use
    /// it, which ResizeBuffers counts as references, as Windows does.
    list_uses: AtomicU32,
    /// SetResourceMinLOD's clamp, which only GetResourceMinLOD reads.
    min_lod: AtomicU32,
    /// A buffer's current Metal buffer, which only the encoding side
    /// changes, so draws read it without locking the buffer's memory.
    buffer_id: AtomicPtr<c_void>,
    kind: Kind,
}

enum Kind {
    Buffer(Mutex<BufferMemory>),
    Texture(Texture),
    /// A texture only the CPU uses, laid out as Direct3D maps it.
    Staging(Staging),
}

struct BufferMemory {
    current: Mtl,
    data: *mut u8,
    /// Memory replaced by WRITE_DISCARD, and the command buffer that last
    /// used it, oldest first.
    spare: VecDeque<(Mtl, u64)>,
    /// What the game writes when it maps a dynamic buffer: the memory its
    /// last Map with WRITE_DISCARD gave it, which `current` becomes once
    /// the encoding thread gets to that Map.
    game_data: *mut u8,
    /// The queue position of a command list run since then that may give
    /// the buffer new memory with its own WRITE_DISCARD, or 0. The game's
    /// next WRITE_NO_OVERWRITE gets that memory, once the list has run.
    list_discard: u64,
}

unsafe impl Send for BufferMemory {}

struct Texture {
    mtl: Mtl,
    pixel: u64,
    ty: u64,
    /// The levels Metal has, which differs for 1D textures.
    levels: u32,
    /// Memory the game is writing with Map, by subresource.
    mapped: Mutex<HashMap<u32, (Vec<u8>, Sub)>>,
}

struct Staging {
    buffer: Mtl,
    data: *mut u8,
    subs: Vec<Sub>,
    /// Subresources a depth copy wrote as floats, to turn into Direct3D's
    /// depth formats when mapped.
    depth_floats: Mutex<Vec<bool>>,
}

unsafe impl Send for Staging {}
unsafe impl Sync for Staging {}

static BUFFER_IIDS: [Guid; 3] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_RESOURCE, IID_D3D11_BUFFER];
static TEXTURE1D_IIDS: [Guid; 3] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_RESOURCE,
    IID_D3D11_TEXTURE1D,
];
static TEXTURE2D_IIDS: [Guid; 3] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_RESOURCE,
    IID_D3D11_TEXTURE2D,
];
static TEXTURE3D_IIDS: [Guid; 3] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_RESOURCE,
    IID_D3D11_TEXTURE3D,
];

static BUFFER_VTBL: Vtbl<11> = vtbl!(child_methods!(); resource_get_type, resource_set_eviction_priority, resource_get_eviction_priority, buffer_get_desc);
static TEXTURE1D_VTBL: Vtbl<11> = vtbl!(child_methods!(); resource_get_type, resource_set_eviction_priority, resource_get_eviction_priority, texture1d_get_desc);
static TEXTURE2D_VTBL: Vtbl<11> = vtbl!(child_methods!(); resource_get_type, resource_set_eviction_priority, resource_get_eviction_priority, texture2d_get_desc);
static TEXTURE3D_VTBL: Vtbl<11> = vtbl!(child_methods!(); resource_get_type, resource_set_eviction_priority, resource_get_eviction_priority, texture3d_get_desc);

unsafe extern "win64" fn resource_get_type(this: *mut Resource, dim: *mut u32) {
    if !dim.is_null() {
        *dim = (*this).dim;
    }
}

unsafe extern "win64" fn resource_set_eviction_priority(this: *mut Resource, priority: u32) {
    (*this).eviction.store(priority, Relaxed);
}

unsafe extern "win64" fn resource_get_eviction_priority(this: *mut Resource) -> u32 {
    (*this).eviction.load(Relaxed)
}

unsafe extern "win64" fn buffer_get_desc(this: *mut Resource, out: *mut BufferDesc) {
    let d = (*this).desc;
    if !out.is_null() {
        *out = BufferDesc {
            ByteWidth: d.width,
            Usage: d.usage,
            BindFlags: d.bind,
            CPUAccessFlags: d.cpu,
            MiscFlags: d.misc,
            StructureByteStride: d.stride,
        };
    }
}

unsafe extern "win64" fn texture1d_get_desc(this: *mut Resource, out: *mut Texture1DDesc) {
    let d = (*this).desc;
    if !out.is_null() {
        *out = Texture1DDesc {
            Width: d.width,
            MipLevels: d.mips,
            ArraySize: d.array,
            Format: d.format,
            Usage: d.usage,
            BindFlags: d.bind,
            CPUAccessFlags: d.cpu,
            MiscFlags: d.misc,
        };
    }
}

unsafe extern "win64" fn texture2d_get_desc(this: *mut Resource, out: *mut Texture2DDesc) {
    let d = (*this).desc;
    if !out.is_null() {
        *out = Texture2DDesc {
            Width: d.width,
            Height: d.height,
            MipLevels: d.mips,
            ArraySize: d.array,
            Format: d.format,
            SampleCount: d.samples,
            SampleQuality: d.quality,
            Usage: d.usage,
            BindFlags: d.bind,
            CPUAccessFlags: d.cpu,
            MiscFlags: d.misc,
        };
    }
}

unsafe extern "win64" fn texture3d_get_desc(this: *mut Resource, out: *mut Texture3DDesc) {
    let d = (*this).desc;
    if !out.is_null() {
        *out = Texture3DDesc {
            Width: d.width,
            Height: d.height,
            Depth: d.depth,
            MipLevels: d.mips,
            Format: d.format,
            Usage: d.usage,
            BindFlags: d.bind,
            CPUAccessFlags: d.cpu,
            MiscFlags: d.misc,
        };
    }
}

impl Drop for Resource {
    /// Keeps a buffer's Metal memory for a new buffer of the same size.
    fn drop(&mut self) {
        if let Kind::Buffer(memory) = &mut self.kind {
            let memory = memory.get_mut().unwrap_or_else(PoisonError::into_inner);
            let used = self.used.load(Relaxed);
            let mut pool = lock(&self.device.gpu.buffer_pool);
            let size = self.desc.width as usize;
            let current = std::mem::replace(&mut memory.current, self.device.gpu.zeros.clone());
            pool.give(size, current, used);
            for (buffer, used) in memory.spare.drain(..) {
                pool.give(size, buffer, used);
            }
        }
    }
}

/// Metal memory of buffers the game released, by size, to use for new
/// ones once the GPU is done with it. Games make and release buffers every
/// frame, and Metal takes much longer to make one.
#[derive(Default)]
struct BufferPool {
    /// Each size's memories, with the last command buffer that used each,
    /// in the order they came back.
    sizes: HashMap<usize, VecDeque<(Mtl, u64)>>,
    bytes: usize,
}

/// The most memory the pool keeps, and the biggest buffer it keeps.
const POOL_BYTES: usize = 128 << 20;
const POOL_BIGGEST: usize = 4 << 20;
/// The most memories it keeps of one size.
const POOL_EACH: usize = 64;

impl BufferPool {
    fn give(&mut self, size: usize, buffer: Mtl, used: u64) {
        if size > POOL_BIGGEST || self.bytes + size > POOL_BYTES {
            return;
        }
        let list = self.sizes.entry(size).or_default();
        if list.len() < POOL_EACH {
            list.push_back((buffer, used));
            self.bytes += size;
        }
    }

    fn take(&mut self, size: usize, completed: u64) -> Option<Mtl> {
        let list = self.sizes.get_mut(&size)?;
        // Buffers come back in the order the game lets them go, not the
        // order the GPU last used them.
        let i = list.iter().position(|(_, used)| *used <= completed)?;
        self.bytes -= size;
        list.remove(i).map(|(buffer, _)| buffer)
    }
}

impl Resource {
    fn is_buffer(&self) -> bool {
        matches!(self.kind, Kind::Buffer(_))
    }

    /// The Metal buffer that holds a buffer's contents now.
    fn buffer(&self) -> Option<Id> {
        match &self.kind {
            Kind::Buffer(_) => Some(self.buffer_id.load(Relaxed)),
            _ => None,
        }
    }

    fn texture(&self) -> Option<&Texture> {
        match &self.kind {
            Kind::Texture(texture) => Some(texture),
            _ => None,
        }
    }

    fn subresources(&self) -> u32 {
        if self.is_buffer() {
            1
        } else {
            self.desc.mips * self.array_layers()
        }
    }

    fn array_layers(&self) -> u32 {
        if self.dim == DIM_TEXTURE3D {
            1
        } else {
            self.desc.array.max(1)
        }
    }

    /// A subresource's width, height and depth in pixels.
    fn sub_size(&self, sub: u32) -> [u32; 3] {
        let (_, _, width, height, depth) = self.sub(sub);
        [width, height, depth]
    }

    /// A subresource's mip level, array slice and size in pixels.
    fn sub(&self, sub: u32) -> (u32, u32, u32, u32, u32) {
        let mips = self.desc.mips.max(1);
        let (mip, slice) = (sub % mips, sub / mips);
        let d = self.desc;
        let depth = if self.dim == DIM_TEXTURE3D {
            mip_size(d.depth, mip)
        } else {
            1
        };
        (
            mip,
            slice,
            mip_size(d.width, mip),
            mip_size(d.height.max(1), mip),
            depth,
        )
    }
}

fn staging_layout(desc: &Desc, dim: u32, info: Fmt) -> (Vec<Sub>, usize) {
    let mut subs = Vec::new();
    let mut offset = 0;
    let layers = if dim == DIM_TEXTURE3D {
        1
    } else {
        desc.array.max(1)
    };
    for _ in 0..layers {
        for mip in 0..desc.mips {
            let depth = if dim == DIM_TEXTURE3D {
                mip_size(desc.depth, mip)
            } else {
                1
            };
            let mut sub = sub_layout(
                info,
                mip_size(desc.width, mip),
                mip_size(desc.height.max(1), mip),
                depth,
            );
            sub.offset = offset;
            offset = (offset + sub.size()).next_multiple_of(256);
            subs.push(sub);
        }
    }
    (subs, offset.max(16))
}

unsafe fn new_buffer_resource(
    device: &Ref<Device>,
    desc: &BufferDesc,
    init: *const SubresourceData,
) -> Result<Ref<Resource>, i32> {
    if desc.ByteWidth == 0 {
        return Err(E_INVALIDARG);
    }
    let size = desc.ByteWidth as usize;
    let reused = device.gpu.reuse_buffer(size);
    let fresh = reused.is_none();
    let buffer = match reused {
        Some(buffer) => buffer,
        None => device.gpu.new_buffer(size).ok_or(E_OUTOFMEMORY)?,
    };
    let data = buffer_contents(buffer.id());
    if !init.is_null() && !(*init).pSysMem.is_null() {
        ptr::copy_nonoverlapping((*init).pSysMem.cast::<u8>(), data, size);
    } else if !fresh {
        // New buffers start as zeros.
        ptr::write_bytes(data, 0, size);
    }
    let gpu_writes = desc.BindFlags & (BIND_UNORDERED_ACCESS | BIND_STREAM_OUTPUT) != 0;
    Ok(Ref::new(Resource {
        head: Header::new::<Resource>(BUFFER_VTBL.ptr(), &BUFFER_IIDS),
        device: device.clone(),
        dim: DIM_BUFFER,
        desc: Desc {
            width: desc.ByteWidth,
            height: 1,
            depth: 1,
            mips: 1,
            array: 1,
            usage: desc.Usage,
            bind: desc.BindFlags,
            cpu: desc.CPUAccessFlags,
            misc: desc.MiscFlags,
            stride: desc.StructureByteStride,
            samples: 1,
            ..Desc::default()
        },
        fmt: fmt(0),
        used: AtomicU64::new(0),
        gpu_written: AtomicBool::new(gpu_writes),
        written: AtomicU64::new(0),
        main_written: AtomicU64::new(0),
        queued: AtomicU32::new(0),
        last_queued: AtomicU64::new(0),
        eviction: AtomicU32::new(0),
        game_views: AtomicU32::new(0),
        back_buffer: AtomicBool::new(false),
        list_uses: AtomicU32::new(0),
        min_lod: AtomicU32::new(0),
        buffer_id: AtomicPtr::new(buffer.id()),
        kind: Kind::Buffer(Mutex::new(BufferMemory {
            current: buffer,
            data,
            spare: VecDeque::new(),
            game_data: data,
            list_discard: 0,
        })),
    }))
}

unsafe fn new_texture_resource(
    device: &Ref<Device>,
    dim: u32,
    mut desc: Desc,
    init: *const SubresourceData,
) -> Result<Ref<Resource>, i32> {
    let info = fmt(desc.format);
    if desc.width == 0 || desc.height == 0 || desc.depth == 0 || desc.array == 0 || info.bytes == 0
    {
        log_once(&format!(
            "can't make a texture of format {} ({}x{})",
            desc.format, desc.width, desc.height
        ));
        return Err(E_INVALIDARG);
    }
    desc.samples = desc.samples.max(1);
    let full = full_mips(
        desc.width,
        desc.height,
        if dim == DIM_TEXTURE3D { desc.depth } else { 1 },
    );
    desc.mips = if desc.mips == 0 {
        full
    } else {
        desc.mips.min(full)
    };
    if desc.samples > 1 {
        desc.mips = 1;
    }
    let (vtbl, iids): (*const c_void, &'static [Guid]) = match dim {
        DIM_TEXTURE1D => (TEXTURE1D_VTBL.ptr(), &TEXTURE1D_IIDS),
        DIM_TEXTURE2D => (TEXTURE2D_VTBL.ptr(), &TEXTURE2D_IIDS),
        _ => (TEXTURE3D_VTBL.ptr(), &TEXTURE3D_IIDS),
    };
    let kind = if desc.usage == USAGE_STAGING {
        let (subs, size) = staging_layout(&desc, dim, info);
        let buffer = device.gpu.new_buffer(size).ok_or(E_OUTOFMEMORY)?;
        let data = buffer_contents(buffer.id());
        let count = subs.len();
        let staging = Staging {
            buffer,
            data,
            subs,
            depth_floats: Mutex::new(vec![false; count]),
        };
        if !init.is_null() {
            for (i, sub) in staging.subs.iter().enumerate() {
                let init = &*init.add(i);
                copy_rows(
                    init.pSysMem.cast(),
                    init.SysMemPitch as usize,
                    init.SysMemSlicePitch as usize,
                    data.add(sub.offset),
                    sub.row,
                    sub.slice,
                    sub.row,
                    sub.height.div_ceil(info.block),
                    sub.depth,
                );
            }
        }
        Kind::Staging(staging)
    } else {
        let pixel = texture_pixel(desc.format, desc.bind);
        if pixel == 0 {
            log_once(&format!(
                "Metal has no format for DXGI format {}",
                desc.format
            ));
            return Err(E_INVALIDARG);
        }
        let cube = desc.misc & MISC_TEXTURECUBE != 0 && desc.array.is_multiple_of(6);
        let ty = match dim {
            DIM_TEXTURE1D if desc.array > 1 => MTL_TEX_1D_ARRAY,
            DIM_TEXTURE1D => MTL_TEX_1D,
            DIM_TEXTURE3D => MTL_TEX_3D,
            _ if desc.samples > 1 && desc.array > 1 => MTL_TEX_2D_MS_ARRAY,
            _ if desc.samples > 1 => MTL_TEX_2D_MS,
            _ if cube && desc.array > 6 => MTL_TEX_CUBE_ARRAY,
            _ if cube => MTL_TEX_CUBE,
            _ if desc.array > 1 => MTL_TEX_2D_ARRAY,
            _ => MTL_TEX_2D,
        };
        // Metal's 1D textures have one level.
        let levels = if dim == DIM_TEXTURE1D { 1 } else { desc.mips };
        let mut usage = MTL_USAGE_SHADER_READ;
        if desc.bind & (BIND_RENDER_TARGET | BIND_DEPTH_STENCIL) != 0 {
            usage |= MTL_USAGE_RENDER_TARGET;
        }
        if desc.bind & BIND_UNORDERED_ACCESS != 0 {
            usage |= MTL_USAGE_SHADER_WRITE;
        }
        if info.has(F_TYPELESS) || has_stencil_pixel(pixel) && desc.bind & BIND_SHADER_RESOURCE != 0
        {
            usage |= MTL_USAGE_PIXEL_FORMAT_VIEW;
        }
        let texture = autoreleasepool(|| {
            let d = msg!(msg!(class!("MTLTextureDescriptor"), "alloc"), "init");
            msg!(d, "setTextureType:", ty => u64; ());
            msg!(d, "setPixelFormat:", pixel => u64; ());
            msg!(d, "setWidth:", desc.width as usize => usize; ());
            msg!(d, "setHeight:", if dim == DIM_TEXTURE1D { 1 } else { desc.height as usize } => usize; ());
            msg!(d, "setDepth:", if dim == DIM_TEXTURE3D { desc.depth as usize } else { 1 } => usize; ());
            msg!(d, "setMipmapLevelCount:", levels as usize => usize; ());
            let layers = match ty {
                MTL_TEX_CUBE | MTL_TEX_CUBE_ARRAY => desc.array / 6,
                MTL_TEX_3D => 1,
                _ => desc.array,
            };
            msg!(d, "setArrayLength:", layers as usize => usize; ());
            msg!(d, "setSampleCount:", desc.samples as usize => usize; ());
            msg!(d, "setStorageMode:", MTL_STORAGE_PRIVATE => u64; ());
            msg!(d, "setUsage:", usage => u64; ());
            let texture = msg!(device.gpu.device, "newTextureWithDescriptor:", d => Id);
            msg!(d, "release"; ());
            Mtl::owned(texture)
        });
        let Some(mtl) = texture else {
            log_once(&format!(
                "Metal can't make a {}x{}x{} texture of format {}",
                desc.width, desc.height, desc.depth, desc.format
            ));
            return Err(E_OUTOFMEMORY);
        };
        Kind::Texture(Texture {
            mtl,
            pixel,
            ty,
            levels,
            mapped: Mutex::default(),
        })
    };
    let resource = Ref::new(Resource {
        head: Header::new::<Resource>(vtbl, iids),
        device: device.clone(),
        dim,
        desc,
        fmt: info,
        used: AtomicU64::new(0),
        gpu_written: AtomicBool::new(false),
        written: AtomicU64::new(0),
        main_written: AtomicU64::new(0),
        queued: AtomicU32::new(0),
        last_queued: AtomicU64::new(0),
        eviction: AtomicU32::new(0),
        game_views: AtomicU32::new(0),
        back_buffer: AtomicBool::new(false),
        list_uses: AtomicU32::new(0),
        min_lod: AtomicU32::new(0),
        buffer_id: AtomicPtr::new(null_mut()),
        kind,
    });
    if !init.is_null() && resource.texture().is_some() {
        let gpu = &device.gpu;
        gpu.submit_now(|commands| {
            let blit = msg!(commands, "blitCommandEncoder");
            for sub in 0..resource.subresources() {
                let data = &*init.add(sub as usize);
                if data.pSysMem.is_null() {
                    continue;
                }
                let (_, _, width, height, depth) = resource.sub(sub);
                let region = Box3 {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: width,
                    bottom: height,
                    back: depth,
                };
                upload_texture(
                    blit,
                    &mut |size| Upload::own(gpu, size),
                    &resource,
                    sub,
                    region,
                    data.pSysMem.cast(),
                    data.SysMemPitch as usize,
                    data.SysMemSlicePitch as usize,
                );
            }
            msg!(blit, "endEncoding"; ());
        });
    }
    Ok(resource)
}

/// Copies rows of pixels between two pitches.
unsafe fn copy_rows(
    from: *const u8,
    from_row: usize,
    from_slice: usize,
    to: *mut u8,
    to_row: usize,
    to_slice: usize,
    row_bytes: usize,
    rows: u32,
    slices: u32,
) {
    if from.is_null() || to.is_null() {
        return;
    }
    let from_row = if from_row == 0 { row_bytes } else { from_row };
    let from_slice = if from_slice == 0 {
        from_row * rows as usize
    } else {
        from_slice
    };
    for z in 0..slices as usize {
        for y in 0..rows as usize {
            ptr::copy_nonoverlapping(
                from.add(z * from_slice + y * from_row),
                to.add(z * to_slice + y * to_row),
                row_bytes,
            );
        }
    }
}

/// Encodes copying CPU pixels into part of a texture, through memory from
/// `alloc`.
unsafe fn upload_texture(
    blit: Id,
    alloc: &mut dyn FnMut(usize) -> Option<Upload>,
    resource: &Resource,
    sub: u32,
    region: Box3,
    data: *const u8,
    row_pitch: usize,
    slice_pitch: usize,
) {
    let Some(texture) = resource.texture() else {
        return;
    };
    let (mip, slice, ..) = resource.sub(sub);
    if mip >= texture.levels {
        return;
    }
    let info = resource.fmt;
    let width = region.right.saturating_sub(region.left);
    let height = region.bottom.saturating_sub(region.top);
    let depth = region.back.saturating_sub(region.front).max(1);
    if width == 0 || height == 0 {
        return;
    }
    let tight = sub_layout(info, width, height, depth);
    let rows = height.div_ceil(info.block);
    let origin = MTLOrigin {
        x: region.left as usize,
        y: region.top as usize,
        z: region.front as usize,
    };
    let size = MTLSize {
        width: width as usize,
        height: height as usize,
        depth: depth as usize,
    };
    let image = if resource.dim == DIM_TEXTURE3D {
        tight.slice
    } else {
        0
    };
    let copy = |from: &Upload, row: usize, image: usize, options: u64| {
        msg!(blit, "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:options:",
            from.buffer => Id, from.offset => usize, row => usize, image => usize, size => MTLSize,
            texture.mtl.id() => Id, slice as usize => usize, mip as usize => usize, origin => MTLOrigin, options => u64; ());
    };
    let copy_bytes =
        |alloc: &mut dyn FnMut(usize) -> Option<Upload>, bytes: &[u8], row: usize, options: u64| {
            if let Some(to) = alloc(bytes.len()) {
                ptr::copy_nonoverlapping(bytes.as_ptr(), to.data, bytes.len());
                copy(&to, row, 0, options);
            }
        };
    if !matches!(info.dxgi, 19 | 20 | 44 | 45) {
        let Some(to) = alloc(tight.size()) else {
            return;
        };
        copy_rows(
            data,
            row_pitch,
            slice_pitch,
            to.data,
            tight.row,
            tight.slice,
            tight.row,
            rows,
            depth,
        );
        copy(&to, tight.row, image, 0);
        return;
    }
    let mut bytes = vec![0u8; tight.size()];
    copy_rows(
        data,
        row_pitch,
        slice_pitch,
        bytes.as_mut_ptr(),
        tight.row,
        tight.slice,
        tight.row,
        rows,
        depth,
    );
    // Direct3D's depth formats differ from Metal's, so convert them.
    let (depth_bytes, stencil_bytes) = match info.dxgi {
        45 | 44 => {
            let pixels: Vec<u32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                .collect();
            let depth: Vec<u8> = pixels
                .iter()
                .flat_map(|p| ((p & 0xffffff) as f32 / 16777215.0).to_le_bytes())
                .collect();
            let stencil: Vec<u8> = pixels.iter().map(|p| (p >> 24) as u8).collect();
            (Some(depth), Some(stencil))
        }
        20 | 19 => {
            let depth: Vec<u8> = bytes
                .as_chunks::<8>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2], p[3]])
                .collect();
            let stencil: Vec<u8> = bytes.as_chunks::<8>().0.iter().map(|p| p[4]).collect();
            (Some(depth), Some(stencil))
        }
        _ => (None, None),
    };
    if let (Some(depth_bytes), Some(stencil_bytes)) = (depth_bytes, stencil_bytes) {
        copy_bytes(alloc, &depth_bytes, width as usize * 4, MTL_BLIT_DEPTH);
        copy_bytes(alloc, &stencil_bytes, width as usize, MTL_BLIT_STENCIL);
    }
}

unsafe extern "win64" fn device_create_buffer(
    this: *mut Device,
    desc: *const BufferDesc,
    init: *const SubresourceData,
    out: *mut *mut Resource,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return S_FALSE;
    }
    *out = null_mut();
    let device = Ref::from_raw(this).unwrap();
    match new_buffer_resource(&device, &*desc, init) {
        Ok(buffer) => {
            *out = buffer.into_raw();
            S_OK
        }
        Err(code) => code,
    }
}

unsafe fn finish_texture(
    this: *mut Device,
    dim: u32,
    desc: Desc,
    init: *const SubresourceData,
    out: *mut *mut Resource,
) -> i32 {
    if out.is_null() {
        return S_FALSE;
    }
    *out = null_mut();
    let device = Ref::from_raw(this).unwrap();
    match new_texture_resource(&device, dim, desc, init) {
        Ok(texture) => {
            *out = texture.into_raw();
            S_OK
        }
        Err(code) => code,
    }
}

unsafe extern "win64" fn device_create_texture1d(
    this: *mut Device,
    desc: *const Texture1DDesc,
    init: *const SubresourceData,
    out: *mut *mut Resource,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let d = *desc;
    let desc = Desc {
        width: d.Width,
        height: 1,
        depth: 1,
        mips: d.MipLevels,
        array: d.ArraySize,
        format: d.Format,
        samples: 1,
        quality: 0,
        usage: d.Usage,
        bind: d.BindFlags,
        cpu: d.CPUAccessFlags,
        misc: d.MiscFlags,
        stride: 0,
    };
    finish_texture(this, DIM_TEXTURE1D, desc, init, out)
}

unsafe extern "win64" fn device_create_texture2d(
    this: *mut Device,
    desc: *const Texture2DDesc,
    init: *const SubresourceData,
    out: *mut *mut Resource,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let d = *desc;
    let desc = Desc {
        width: d.Width,
        height: d.Height,
        depth: 1,
        mips: d.MipLevels,
        array: d.ArraySize,
        format: d.Format,
        samples: d.SampleCount,
        quality: d.SampleQuality,
        usage: d.Usage,
        bind: d.BindFlags,
        cpu: d.CPUAccessFlags,
        misc: d.MiscFlags,
        stride: 0,
    };
    finish_texture(this, DIM_TEXTURE2D, desc, init, out)
}

unsafe extern "win64" fn device_create_texture3d(
    this: *mut Device,
    desc: *const Texture3DDesc,
    init: *const SubresourceData,
    out: *mut *mut Resource,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let d = *desc;
    let desc = Desc {
        width: d.Width,
        height: d.Height,
        depth: d.Depth,
        mips: d.MipLevels,
        array: 1,
        format: d.Format,
        samples: 1,
        quality: 0,
        usage: d.Usage,
        bind: d.BindFlags,
        cpu: d.CPUAccessFlags,
        misc: d.MiscFlags,
        stride: 0,
    };
    finish_texture(this, DIM_TEXTURE3D, desc, init, out)
}

// ---- Views ----

const VIEW_SRV: u8 = 0;
const VIEW_RTV: u8 = 1;
const VIEW_DSV: u8 = 2;
const VIEW_UAV: u8 = 3;

/// Our ID3D11ShaderResourceView, ID3D11RenderTargetView,
/// ID3D11DepthStencilView and ID3D11UnorderedAccessView.
#[repr(C)]
pub struct View {
    head: Header,
    device: Ref<Device>,
    resource: Ref<Resource>,
    kind: u8,
    /// The description, as GetDesc returns it.
    desc: [u32; 6],
    /// What to bind, or to draw into.
    texture: Option<Mtl>,
    level: u32,
    slice: u32,
    plane: u32,
    layers: u32,
    width: u32,
    height: u32,
    samples: u32,
    pixel: u64,
    /// The first mip and slice of the resource it covers, and how many.
    first_mip: u32,
    mips: u32,
    first_slice: u32,
    slices: u32,
    /// For depth-stencil views: bit 1 read-only depth, bit 2 read-only stencil.
    read_only: u32,
    /// For buffer views: the bytes they cover, as texels of `pixel`.
    first_byte: usize,
    bytes: usize,
    elements: usize,
    /// For typed buffer views: how many texels before `first_byte` their
    /// Metal texture starts, as Metal needs an aligned start. Shaders add
    /// it to each element, from [`Buffer::Sizes`].
    skip: usize,
    /// For typed buffer views: Metal textures of the buffer's memories,
    /// newest first. A buffer that WRITE_DISCARD maps takes turns with a
    /// few memories, so this keeps one for each. Each texture keeps its
    /// memory, so another buffer can't take its address.
    buffer_view: Mutex<Vec<(usize, Mtl)>>,
    /// For UAVs: the hidden counter of append, consume and counter buffers.
    counter: OnceLock<Option<Mtl>>,
    /// For GenerateMips: a Metal view of its mips and slices.
    mips_view: OnceLock<Option<Mtl>>,
}

static SRV_IIDS: [Guid; 3] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_VIEW,
    IID_D3D11_SHADER_RESOURCE_VIEW,
];
static RTV_IIDS: [Guid; 3] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_VIEW,
    IID_D3D11_RENDER_TARGET_VIEW,
];
static DSV_IIDS: [Guid; 3] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_VIEW,
    IID_D3D11_DEPTH_STENCIL_VIEW,
];
static UAV_IIDS: [Guid; 3] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_VIEW,
    IID_D3D11_UNORDERED_ACCESS_VIEW,
];

static SRV_VTBL: Vtbl<9> = vtbl!(child_methods!(); view_get_resource, view_get_desc24);
static RTV_VTBL: Vtbl<9> = vtbl!(child_methods!(); view_get_resource, view_get_desc20);
static DSV_VTBL: Vtbl<9> = vtbl!(child_methods!(); view_get_resource, view_get_desc24);
static UAV_VTBL: Vtbl<9> = vtbl!(child_methods!(); view_get_resource, view_get_desc20);

unsafe extern "win64" fn view_get_resource(this: *mut View, out: *mut *mut Resource) {
    give(out, Some(&(*this).resource));
}

unsafe extern "win64" fn view_get_desc24(this: *mut View, out: *mut [u32; 6]) {
    if !out.is_null() {
        *out = (*this).desc;
    }
}

unsafe extern "win64" fn view_get_desc20(this: *mut View, out: *mut [u32; 5]) {
    if !out.is_null() {
        let d = (*this).desc;
        *out = [d[0], d[1], d[2], d[3], d[4]];
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Swizzle {
    red: u8,
    green: u8,
    blue: u8,
    alpha: u8,
}

/// A view of part of a texture, or the texture itself if that's all of it.
unsafe fn texture_view(
    texture: &Texture,
    resource: &Resource,
    pixel: u64,
    ty: u64,
    mips: (u32, u32),
    slices: (u32, u32),
    no_alpha: bool,
) -> Option<Mtl> {
    let levels = (
        mips.0.min(texture.levels - 1),
        mips.1
            .min(texture.levels - mips.0.min(texture.levels - 1))
            .max(1),
    );
    let total_slices = if resource.dim == DIM_TEXTURE3D {
        1
    } else {
        resource.desc.array.max(1)
    };
    let slices = if resource.dim == DIM_TEXTURE3D {
        (0, 1)
    } else {
        slices
    };
    if pixel == texture.pixel
        && ty == texture.ty
        && levels == (0, texture.levels)
        && slices == (0, total_slices)
        && !no_alpha
    {
        return Some(texture.mtl.clone());
    }
    let levels = NSRange {
        location: levels.0 as usize,
        length: levels.1 as usize,
    };
    let slices = NSRange {
        location: slices.0 as usize,
        length: slices.1 as usize,
    };
    let view = if no_alpha {
        let swizzle = Swizzle {
            red: 2,
            green: 3,
            blue: 4,
            alpha: 1,
        };
        msg!(texture.mtl.id(), "newTextureViewWithPixelFormat:textureType:levels:slices:swizzle:",
            pixel => u64, ty => u64, levels => NSRange, slices => NSRange, swizzle => Swizzle)
    } else {
        msg!(texture.mtl.id(), "newTextureViewWithPixelFormat:textureType:levels:slices:",
            pixel => u64, ty => u64, levels => NSRange, slices => NSRange)
    };
    if view.is_null() {
        log_once(&format!(
            "Metal can't view a texture of format {} as {pixel} type {ty}",
            texture.pixel
        ));
    }
    Mtl::owned(view)
}

impl View {
    fn gpu(&self) -> &Gpu {
        &self.device.gpu
    }

    /// The Metal texture to bind for this view, which for buffers is made
    /// from the buffer's current memory.
    unsafe fn bind_texture(&self) -> Option<Id> {
        if let Some(texture) = &self.texture {
            return Some(texture.id());
        }
        let buffer = self.resource.buffer()?;
        let mut cached = lock(&self.buffer_view);
        if let Some((_, view)) = cached.iter().find(|(from, _)| *from == buffer as usize) {
            return Some(view.id());
        }
        let gpu = self.gpu();
        let alignment = msg!(gpu.device, "minimumLinearTextureAlignmentForPixelFormat:", self.pixel => u64; usize).max(1);
        let texel = fmt_bytes_of_pixel(self.pixel);
        // The texture starts `skip` texels early, which shaders skip.
        let offset = self.first_byte - self.skip * texel;
        let total = self.resource.desc.width as usize;
        let elements = (self.skip + self.elements)
            .min(total.saturating_sub(offset) / texel)
            .max(1);
        let view = autoreleasepool(|| {
            let desc = msg!(class!("MTLTextureDescriptor"), "textureBufferDescriptorWithPixelFormat:width:resourceOptions:usage:",
                self.pixel => u64, elements => usize, MTL_RESOURCE_SHARED => u64, MTL_USAGE_SHADER_READ | MTL_USAGE_SHADER_WRITE => u64);
            msg!(buffer, "newTextureWithDescriptor:offset:bytesPerRow:", desc => Id, offset => usize,
                (elements * texel).next_multiple_of(alignment) => usize)
        });
        let view = Mtl::owned(view)?;
        let id = view.id();
        cached.truncate(7);
        cached.insert(0, (buffer as usize, view));
        Some(id)
    }
}

impl View {
    /// Whether writing through this view (a render target, depth-stencil
    /// or unordered access view) changes what `input` reads.
    fn writes_into(&self, input: &View) -> bool {
        if self.resource != input.resource {
            return false;
        }
        if self.kind == VIEW_DSV {
            // Read-only depth or stencil can be read at the same time.
            let reads_stencil = input.pixel == MTL_PIXEL_X32S8;
            let read_only = if reads_stencil { 2 } else { 1 };
            if self.read_only & read_only != 0 {
                return false;
            }
        }
        if self.resource.is_buffer() {
            return self.first_byte < input.first_byte + input.bytes
                && input.first_byte < self.first_byte + self.bytes;
        }
        let meet = |a: u32, n: u32, b: u32, m: u32| a < b + m && b < a + n;
        meet(self.first_mip, self.mips, input.first_mip, input.mips)
            && meet(
                self.first_slice,
                self.slices,
                input.first_slice,
                input.slices,
            )
    }

    /// The UAV's hidden counter, made when a shader first needs it.
    unsafe fn counter(&self) -> Option<Id> {
        let counter = self.counter.get_or_init(|| {
            let buffer = self.gpu().new_buffer(16)?;
            ptr::write_bytes(buffer_contents(buffer.id()), 0, 16);
            Some(buffer)
        });
        counter.as_ref().map(Mtl::id)
    }
}

fn fmt_bytes_of_pixel(pixel: u64) -> usize {
    match pixel {
        10..=14 | 1 => 1,
        20..=25 | 30..=34 | 40..=43 => 2,
        103..=105 | 110..=115 => 8,
        123..=125 => 16,
        _ => 4,
    }
}

const ALL: u32 = u32::MAX;

fn range(first: u32, count: u32, total: u32) -> (u32, u32) {
    let first = first.min(total.saturating_sub(1));
    let count = if count == ALL || count == 0 {
        total - first
    } else {
        count.min(total - first)
    };
    (first, count)
}

/// Makes a view of `resource`, from a description in the shape `kind` uses.
unsafe fn new_view(
    device: &Ref<Device>,
    resource: Ref<Resource>,
    kind: u8,
    desc: Option<[u32; 6]>,
) -> Result<Ref<View>, i32> {
    let d = resource.desc;
    let cube = d.misc & MISC_TEXTURECUBE != 0 && d.array.is_multiple_of(6);
    // Direct3D's view dimension numbers, which differ by kind of view.
    let default_dim = match (kind, resource.dim) {
        (_, DIM_BUFFER) => {
            if kind == VIEW_SRV {
                11
            } else {
                1
            }
        }
        (VIEW_DSV, DIM_TEXTURE1D) => {
            if d.array > 1 {
                2
            } else {
                1
            }
        }
        (VIEW_DSV, _) => match (d.samples > 1, d.array > 1) {
            (true, true) => 6,
            (true, false) => 5,
            (false, true) => 4,
            (false, false) => 3,
        },
        (_, DIM_TEXTURE1D) => {
            if d.array > 1 {
                3
            } else {
                2
            }
        }
        (_, DIM_TEXTURE3D) => 8,
        (VIEW_SRV, _) if cube => {
            if d.array > 6 {
                10
            } else {
                9
            }
        }
        (_, _) => match (d.samples > 1, d.array > 1) {
            (true, true) => 7,
            (true, false) => 6,
            (false, true) => 5,
            (false, false) => 4,
        },
    };
    let mut desc = desc.unwrap_or_else(|| match (kind, default_dim) {
        (_, 11) => [
            0,
            11,
            0,
            d.width / d.stride.max(4),
            if d.misc & MISC_BUFFER_STRUCTURED != 0 {
                0
            } else {
                1
            },
            0,
        ],
        (VIEW_UAV, 1) => [
            0,
            1,
            0,
            d.width / d.stride.max(4),
            if d.misc & MISC_BUFFER_STRUCTURED != 0 {
                0
            } else {
                1
            },
            0,
        ],
        (VIEW_SRV, 9) => [d.format, 9, 0, ALL, 0, 0],
        (VIEW_SRV, 10) => [d.format, 10, 0, ALL, 0, d.array / 6],
        (VIEW_SRV, 5 | 3) => [d.format, default_dim, 0, ALL, 0, d.array],
        (VIEW_SRV, 7) => [d.format, 7, 0, d.array, 0, 0],
        (VIEW_SRV, _) => [d.format, default_dim, 0, ALL, 0, 0],
        (VIEW_DSV, 2 | 4) => [d.format, default_dim, 0, 0, 0, d.array],
        (VIEW_DSV, 6) => [d.format, 6, 0, 0, d.array, 0],
        (VIEW_DSV, _) => [d.format, default_dim, 0, 0, 0, 0],
        (_, 3 | 5) => [d.format, default_dim, 0, 0, d.array, 0],
        (_, 7) => [d.format, 7, 0, d.array, 0, 0],
        (_, 8) => [d.format, 8, 0, 0, ALL, 0],
        _ => [d.format, default_dim, 0, 0, 0, 0],
    });
    if desc[0] == 0 && !resource.is_buffer() {
        desc[0] = d.format;
    }
    let format = desc[0];
    let dim = desc[1];
    let (vtbl, iids): (*const c_void, &'static [Guid]) = match kind {
        VIEW_SRV => (SRV_VTBL.ptr(), &SRV_IIDS),
        VIEW_RTV => (RTV_VTBL.ptr(), &RTV_IIDS),
        VIEW_DSV => (DSV_VTBL.ptr(), &DSV_IIDS),
        _ => (UAV_VTBL.ptr(), &UAV_IIDS),
    };
    let mut view = View {
        head: Header::new::<View>(vtbl, iids),
        device: device.clone(),
        resource: resource.clone(),
        kind,
        desc,
        texture: None,
        level: 0,
        slice: 0,
        plane: 0,
        layers: 1,
        width: d.width,
        height: d.height.max(1),
        samples: d.samples.max(1),
        pixel: 0,
        first_mip: 0,
        mips: 1,
        first_slice: 0,
        slices: 1,
        read_only: 0,
        first_byte: 0,
        bytes: 0,
        elements: 0,
        skip: 0,
        buffer_view: Mutex::new(Vec::new()),
        counter: OnceLock::new(),
        mips_view: OnceLock::new(),
    };
    if resource.is_buffer() {
        // Buffers: typed views use their format, and structured or raw
        // views are 32-bit words.
        let (first, count, flags) = (desc[2], desc[3], desc[4]);
        let structured = d.misc & MISC_BUFFER_STRUCTURED != 0 && format == 0;
        let raw =
            !structured && (kind == VIEW_SRV && dim == 11 || kind == VIEW_UAV) && flags & 1 != 0;
        let (element, pixel) = if structured {
            (d.stride.max(4) as usize, MTL_PIXEL_R32U)
        } else if raw || d.misc & MISC_BUFFER_ALLOW_RAW_VIEWS != 0 && format == 0 {
            (4, MTL_PIXEL_R32U)
        } else {
            let info = fmt(format);
            if info.mtl == 0 || info.bytes == 0 {
                log_once(&format!("Metal can't view a buffer as format {format}"));
                (info.bytes.max(4) as usize, MTL_PIXEL_R32U)
            } else {
                (info.bytes as usize, info.mtl)
            }
        };
        view.first_byte = first as usize * element;
        view.bytes =
            (count as usize * element).min((d.width as usize).saturating_sub(view.first_byte));
        view.pixel = pixel;
        let texel = fmt_bytes_of_pixel(pixel);
        view.elements = view.bytes / texel;
        let alignment = msg!(device.gpu.device, "minimumLinearTextureAlignmentForPixelFormat:", pixel => u64; usize).max(1);
        view.skip = view.first_byte % alignment / texel;
        if kind == VIEW_RTV || kind == VIEW_DSV {
            return Err(E_INVALIDARG);
        }
        return Ok(Ref::new(view));
    }
    let Some(texture) = resource.texture() else {
        return Err(E_INVALIDARG);
    };
    let info = fmt(format);
    let pixel = view_pixel(texture.pixel, format);
    view.pixel = pixel;
    let layers = resource.array_layers();
    let a = [desc[2], desc[3], desc[4], desc[5]];
    match kind {
        VIEW_SRV => {
            let (ty, mips, slices) = match dim {
                2 => (MTL_TEX_1D, (a[0], a[1]), (0, 1)),
                3 => (MTL_TEX_1D_ARRAY, (a[0], a[1]), (a[2], a[3])),
                4 => (MTL_TEX_2D, (a[0], a[1]), (0, 1)),
                5 => (MTL_TEX_2D_ARRAY, (a[0], a[1]), (a[2], a[3])),
                6 => (MTL_TEX_2D_MS, (0, 1), (0, 1)),
                7 => (MTL_TEX_2D_MS_ARRAY, (0, 1), (a[0], a[1])),
                8 => (MTL_TEX_3D, (a[0], a[1]), (0, 1)),
                9 => (MTL_TEX_CUBE, (a[0], a[1]), (0, 6)),
                10 => (
                    MTL_TEX_CUBE_ARRAY,
                    (a[0], a[1]),
                    (a[2], a[3].saturating_mul(6)),
                ),
                _ => return Err(E_INVALIDARG),
            };
            let mips = range(mips.0, mips.1, d.mips);
            let slices = range(slices.0, slices.1, layers);
            view.first_mip = mips.0;
            view.mips = mips.1;
            view.first_slice = slices.0;
            view.slices = slices.1;
            view.texture = texture_view(
                texture,
                &resource,
                pixel,
                ty,
                mips,
                slices,
                info.has(F_NO_ALPHA),
            );
        }
        VIEW_RTV | VIEW_UAV => {
            let (mip, slices, plane) = match dim {
                2 | 4 | 6 => (if dim == 6 { 0 } else { a[0] }, (0, 1), 0),
                3 | 5 => (a[0], (a[1], a[2]), 0),
                7 => (0, (a[0], a[1]), 0),
                8 => (a[0], (0, 1), a[1]),
                _ => return Err(E_INVALIDARG),
            };
            let mip = mip.min(d.mips - 1);
            let slices = range(slices.0, slices.1, layers);
            view.first_mip = mip;
            view.first_slice = slices.0;
            view.slices = slices.1;
            view.width = mip_size(d.width, mip);
            view.height = mip_size(d.height.max(1), mip);
            if kind == VIEW_UAV
                || pixel != texture.pixel
                || info.has(F_NO_ALPHA) && kind == VIEW_SRV
            {
                let ty = match texture.ty {
                    MTL_TEX_3D => MTL_TEX_3D,
                    MTL_TEX_1D | MTL_TEX_1D_ARRAY => {
                        if slices.1 > 1 {
                            MTL_TEX_1D_ARRAY
                        } else {
                            MTL_TEX_1D
                        }
                    }
                    MTL_TEX_2D_MS | MTL_TEX_2D_MS_ARRAY => {
                        if slices.1 > 1 {
                            MTL_TEX_2D_MS_ARRAY
                        } else {
                            MTL_TEX_2D_MS
                        }
                    }
                    _ => {
                        if slices.1 > 1 || dim == 5 {
                            MTL_TEX_2D_ARRAY
                        } else {
                            MTL_TEX_2D
                        }
                    }
                };
                view.texture = texture_view(texture, &resource, pixel, ty, (mip, 1), slices, false);
                view.level = 0;
                view.slice = 0;
            } else {
                view.texture = Some(texture.mtl.clone());
                view.level = mip;
                view.slice = slices.0;
            }
            if dim == 8 {
                let depth = mip_size(d.depth, mip);
                let (first, count) = range(plane, a[2], depth);
                view.plane = first;
                view.layers = count;
            } else {
                view.layers = slices.1;
            }
        }
        _ => {
            let (mip, slices) = match dim {
                1 | 3 | 5 => (if dim == 5 { 0 } else { a[1] }, (0, 1)),
                2 | 4 => (a[1], (a[2], a[3])),
                6 => (0, (a[1], a[2])),
                _ => return Err(E_INVALIDARG),
            };
            let mip = mip.min(d.mips - 1);
            let slices = range(slices.0, slices.1, layers);
            view.read_only = desc[2] & 3;
            view.first_mip = mip;
            view.first_slice = slices.0;
            view.slices = slices.1;
            view.width = mip_size(d.width, mip);
            view.height = mip_size(d.height.max(1), mip);
            view.texture = Some(texture.mtl.clone());
            view.level = mip;
            view.slice = slices.0;
            view.layers = slices.1;
            view.pixel = texture.pixel;
            if !is_depth_pixel(texture.pixel) {
                return Err(E_INVALIDARG);
            }
        }
    }
    if view.texture.is_none() {
        return Err(E_INVALIDARG);
    }
    Ok(Ref::new(view))
}

unsafe fn finish_view(
    this: *mut Device,
    resource: *mut Resource,
    kind: u8,
    desc: *const u32,
    size: usize,
    out: *mut *mut View,
) -> i32 {
    let Some(resource) = Ref::from_raw(resource) else {
        return E_INVALIDARG;
    };
    let desc = (!desc.is_null()).then(|| {
        let mut words = [0u32; 6];
        ptr::copy_nonoverlapping(desc, words.as_mut_ptr(), size / 4);
        words
    });
    if out.is_null() {
        return S_FALSE;
    }
    *out = null_mut();
    let device = Ref::from_raw(this).unwrap();
    match new_view(&device, resource, kind, desc) {
        Ok(view) => {
            *out = view.into_raw();
            S_OK
        }
        Err(code) => code,
    }
}

unsafe extern "win64" fn device_create_shader_resource_view(
    this: *mut Device,
    resource: *mut Resource,
    desc: *const u32,
    out: *mut *mut View,
) -> i32 {
    finish_view(this, resource, VIEW_SRV, desc, 24, out)
}

unsafe extern "win64" fn device_create_unordered_access_view(
    this: *mut Device,
    resource: *mut Resource,
    desc: *const u32,
    out: *mut *mut View,
) -> i32 {
    finish_view(this, resource, VIEW_UAV, desc, 20, out)
}

unsafe extern "win64" fn device_create_render_target_view(
    this: *mut Device,
    resource: *mut Resource,
    desc: *const u32,
    out: *mut *mut View,
) -> i32 {
    finish_view(this, resource, VIEW_RTV, desc, 20, out)
}

unsafe extern "win64" fn device_create_depth_stencil_view(
    this: *mut Device,
    resource: *mut Resource,
    desc: *const u32,
    out: *mut *mut View,
) -> i32 {
    finish_view(this, resource, VIEW_DSV, desc, 24, out)
}

// ---- States ----

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct RenderTargetBlendDesc {
    pub BlendEnable: i32,
    pub SrcBlend: u32,
    pub DestBlend: u32,
    pub BlendOp: u32,
    pub SrcBlendAlpha: u32,
    pub DestBlendAlpha: u32,
    pub BlendOpAlpha: u32,
    pub RenderTargetWriteMask: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct BlendDesc {
    pub AlphaToCoverageEnable: i32,
    pub IndependentBlendEnable: i32,
    pub RenderTarget: [RenderTargetBlendDesc; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct StencilOpDesc {
    pub StencilFailOp: u32,
    pub StencilDepthFailOp: u32,
    pub StencilPassOp: u32,
    pub StencilFunc: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct DepthStencilDesc {
    pub DepthEnable: i32,
    pub DepthWriteMask: u32,
    pub DepthFunc: u32,
    pub StencilEnable: i32,
    pub StencilReadMask: u8,
    pub StencilWriteMask: u8,
    pub FrontFace: StencilOpDesc,
    pub BackFace: StencilOpDesc,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct RasterizerDesc {
    pub FillMode: u32,
    pub CullMode: u32,
    pub FrontCounterClockwise: i32,
    pub DepthBias: i32,
    pub DepthBiasClamp: f32,
    pub SlopeScaledDepthBias: f32,
    pub DepthClipEnable: i32,
    pub ScissorEnable: i32,
    pub MultisampleEnable: i32,
    pub AntialiasedLineEnable: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct SamplerDesc {
    pub Filter: u32,
    pub AddressU: u32,
    pub AddressV: u32,
    pub AddressW: u32,
    pub MipLODBias: f32,
    pub MaxAnisotropy: u32,
    pub ComparisonFunc: u32,
    pub BorderColor: [f32; 4],
    pub MinLOD: f32,
    pub MaxLOD: f32,
}

// `hash_bytes` reads these whole, so they must have no padding.
const _: () = assert!(size_of::<RasterizerDesc>() == 10 * 4);
const _: () = assert!(size_of::<SamplerDesc>() == 13 * 4);

const DEFAULT_BLEND: BlendDesc = BlendDesc {
    AlphaToCoverageEnable: 0,
    IndependentBlendEnable: 0,
    RenderTarget: [RenderTargetBlendDesc {
        BlendEnable: 0,
        SrcBlend: 2,
        DestBlend: 1,
        BlendOp: 1,
        SrcBlendAlpha: 2,
        DestBlendAlpha: 1,
        BlendOpAlpha: 1,
        RenderTargetWriteMask: 0xf,
    }; 8],
};

const NO_DEPTH: DepthStencilDesc = DepthStencilDesc {
    DepthEnable: 0,
    DepthWriteMask: 0,
    StencilEnable: 0,
    ..DEFAULT_DEPTH
};

const DEFAULT_DEPTH: DepthStencilDesc = DepthStencilDesc {
    DepthEnable: 1,
    DepthWriteMask: 1,
    DepthFunc: 2,
    StencilEnable: 0,
    StencilReadMask: 0xff,
    StencilWriteMask: 0xff,
    FrontFace: StencilOpDesc {
        StencilFailOp: 1,
        StencilDepthFailOp: 1,
        StencilPassOp: 1,
        StencilFunc: 8,
    },
    BackFace: StencilOpDesc {
        StencilFailOp: 1,
        StencilDepthFailOp: 1,
        StencilPassOp: 1,
        StencilFunc: 8,
    },
};

const DEFAULT_RASTERIZER: RasterizerDesc = RasterizerDesc {
    FillMode: 3,
    CullMode: 3,
    FrontCounterClockwise: 0,
    DepthBias: 0,
    DepthBiasClamp: 0.0,
    SlopeScaledDepthBias: 0.0,
    DepthClipEnable: 1,
    ScissorEnable: 0,
    MultisampleEnable: 0,
    AntialiasedLineEnable: 0,
};

enum StateDesc {
    Blend(Box<BlendDesc>),
    Depth(DepthStencilDesc),
    Raster(RasterizerDesc),
    Sampler(SamplerDesc, Mtl),
}

/// Our blend, depth-stencil, rasterizer and sampler states.
#[repr(C)]
pub struct StateObject {
    head: Header,
    device: Ref<Device>,
    hash: u64,
    state: StateDesc,
    /// For depth states, the Metal state for each read-only kind of depth
    /// view, once made. The device keeps them, so this doesn't count them.
    metal_depth: [AtomicUsize; 4],
}

static BLEND_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_BLEND_STATE];
static DEPTH_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_DEPTH_STENCIL_STATE];
static RASTER_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_RASTERIZER_STATE];
static SAMPLER_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_SAMPLER_STATE];

static BLEND_VTBL: Vtbl<8> = vtbl!(child_methods!(); state_get_desc);
static DEPTH_VTBL: Vtbl<8> = vtbl!(child_methods!(); state_get_desc);
static RASTER_VTBL: Vtbl<8> = vtbl!(child_methods!(); state_get_desc);
static SAMPLER_VTBL: Vtbl<8> = vtbl!(child_methods!(); state_get_desc);

unsafe extern "win64" fn state_get_desc(this: *mut StateObject, out: *mut c_void) {
    if out.is_null() {
        return;
    }
    match &(*this).state {
        StateDesc::Blend(desc) => *out.cast() = **desc,
        StateDesc::Depth(desc) => *out.cast() = *desc,
        StateDesc::Raster(desc) => *out.cast() = *desc,
        StateDesc::Sampler(desc, _) => *out.cast() = *desc,
    }
}

impl StateObject {
    fn blend(&self) -> &BlendDesc {
        match &self.state {
            StateDesc::Blend(desc) => desc,
            _ => &DEFAULT_BLEND,
        }
    }

    fn depth(&self) -> &DepthStencilDesc {
        match &self.state {
            StateDesc::Depth(desc) => desc,
            _ => &DEFAULT_DEPTH,
        }
    }

    fn raster(&self) -> &RasterizerDesc {
        match &self.state {
            StateDesc::Raster(desc) => desc,
            _ => &DEFAULT_RASTERIZER,
        }
    }

    fn sampler(&self) -> Option<Id> {
        match &self.state {
            StateDesc::Sampler(_, sampler) => Some(sampler.id()),
            _ => None,
        }
    }
}

unsafe fn finish_state(
    this: *mut Device,
    state: StateDesc,
    hash: u64,
    out: *mut *mut StateObject,
) -> i32 {
    if out.is_null() {
        return S_FALSE;
    }
    let (vtbl, iids): (*const c_void, &'static [Guid]) = match state {
        StateDesc::Blend(_) => (BLEND_VTBL.ptr(), &BLEND_IIDS),
        StateDesc::Depth(_) => (DEPTH_VTBL.ptr(), &DEPTH_IIDS),
        StateDesc::Raster(_) => (RASTER_VTBL.ptr(), &RASTER_IIDS),
        StateDesc::Sampler(..) => (SAMPLER_VTBL.ptr(), &SAMPLER_IIDS),
    };
    let device = Ref::from_raw(this).unwrap();
    *out = Ref::new(StateObject {
        head: Header::new::<StateObject>(vtbl, iids),
        device,
        hash,
        state,
        metal_depth: Default::default(),
    })
    .into_raw();
    S_OK
}

unsafe extern "win64" fn device_create_blend_state(
    this: *mut Device,
    desc: *const BlendDesc,
    out: *mut *mut StateObject,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let mut desc = *desc;
    if desc.IndependentBlendEnable == 0 {
        desc.RenderTarget = [desc.RenderTarget[0]; 8];
    }
    for target in &mut desc.RenderTarget {
        // Only the low 4 bits mean anything, so states that differ above
        // them are the same.
        target.RenderTargetWriteMask &= 0xf;
        if target.BlendEnable == 0 {
            *target = RenderTargetBlendDesc {
                RenderTargetWriteMask: target.RenderTargetWriteMask,
                ..DEFAULT_BLEND.RenderTarget[0]
            };
        } else {
            target.BlendEnable = 1;
        }
    }
    desc.AlphaToCoverageEnable = (desc.AlphaToCoverageEnable != 0) as i32;
    desc.IndependentBlendEnable = (desc.IndependentBlendEnable != 0) as i32;
    finish_state(this, StateDesc::Blend(Box::new(desc)), hash_of(desc), out)
}

unsafe extern "win64" fn device_create_depth_stencil_state(
    this: *mut Device,
    desc: *const DepthStencilDesc,
    out: *mut *mut StateObject,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let desc = *desc;
    finish_state(this, StateDesc::Depth(desc), hash_of(desc), out)
}

unsafe extern "win64" fn device_create_rasterizer_state(
    this: *mut Device,
    desc: *const RasterizerDesc,
    out: *mut *mut StateObject,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let desc = *desc;
    finish_state(this, StateDesc::Raster(desc), hash_bytes(&desc), out)
}

/// Direct3D's sampler for slots with none bound.
const DEFAULT_SAMPLER: SamplerDesc = SamplerDesc {
    Filter: 0x15,
    AddressU: 3,
    AddressV: 3,
    AddressW: 3,
    MipLODBias: 0.0,
    MaxAnisotropy: 1,
    ComparisonFunc: 1,
    BorderColor: [1.0; 4],
    MinLOD: f32::MIN,
    MaxLOD: f32::MAX,
};

/// A Metal sampler that samples as `desc` says.
unsafe fn new_sampler(device: Id, desc: &SamplerDesc) -> Option<Mtl> {
    autoreleasepool(|| {
        let d = msg!(msg!(class!("MTLSamplerDescriptor"), "alloc"), "init");
        let filter = desc.Filter;
        let anisotropic = filter & 0x40 != 0;
        let linear = |bit: u32| (anisotropic || filter & bit != 0) as u64;
        msg!(d, "setMinFilter:", linear(0x10) => u64; ());
        msg!(d, "setMagFilter:", linear(0x4) => u64; ());
        msg!(d, "setMipFilter:", 1 + linear(0x1) => u64; ());
        if anisotropic {
            msg!(d, "setMaxAnisotropy:", desc.MaxAnisotropy.clamp(1, 16) as usize => usize; ());
        }
        let address = |mode: u32| -> u64 {
            match mode {
                1 => 2,
                2 => 3,
                3 => 0,
                4 => 5,
                5 => 1,
                _ => 2,
            }
        };
        msg!(d, "setSAddressMode:", address(desc.AddressU) => u64; ());
        msg!(d, "setTAddressMode:", address(desc.AddressV) => u64; ());
        msg!(d, "setRAddressMode:", address(desc.AddressW) => u64; ());
        let [r, g, b, a] = desc.BorderColor;
        let border = if a < 0.5 {
            0u64
        } else if r + g + b > 1.5 {
            2
        } else {
            1
        };
        msg!(d, "setBorderColor:", border => u64; ());
        msg!(d, "setLodMinClamp:", desc.MinLOD.max(0.0) => f32; ());
        msg!(d, "setLodMaxClamp:", desc.MaxLOD.max(desc.MinLOD.max(0.0)) => f32; ());
        // Metal has a sampler bias from macOS 26.
        if desc.MipLODBias != 0.0 {
            // macOS 15's Metal answers to setLodBias: but ignores it.
            if macos_26() {
                msg!(d, "setLodBias:", desc.MipLODBias.clamp(-16.0, 15.99) => f32; ());
            } else {
                log_once("samplers' MipLODBias needs macOS 26, so it's ignored");
            }
        }
        if (filter >> 7) & 3 == 1 {
            msg!(d, "setCompareFunction:", compare(desc.ComparisonFunc) => u64; ());
        }
        let sampler = msg!(device, "newSamplerStateWithDescriptor:", d => Id);
        msg!(d, "release"; ());
        Mtl::owned(sampler)
    })
}

unsafe extern "win64" fn device_create_sampler_state(
    this: *mut Device,
    desc: *const SamplerDesc,
    out: *mut *mut StateObject,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let desc = *desc;
    let sampler = new_sampler(Arc::as_ref(&(*this).gpu).device, &desc);
    let Some(sampler) = sampler else {
        return E_INVALIDARG;
    };
    finish_state(
        this,
        StateDesc::Sampler(desc, sampler),
        hash_bytes(&desc),
        out,
    )
}

// ---- Shaders and input layouts ----

/// Our shaders, of every stage.
#[repr(C)]
pub struct Shader {
    head: Header,
    device: Ref<Device>,
    stage: Stage,
    code: Arc<Pending>,
}

impl Shader {
    /// The compiled shader, waiting for it if it's still compiling. `None`
    /// if it can't be translated or compiled.
    fn code(&self) -> Option<&Arc<Compiled>> {
        self.code.get()
    }
}

static VS_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_VERTEX_SHADER];
static HS_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_HULL_SHADER];
static DS_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_DOMAIN_SHADER];
static GS_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_GEOMETRY_SHADER];
static PS_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_PIXEL_SHADER];
static CS_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_COMPUTE_SHADER];
static LAYOUT_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_INPUT_LAYOUT];
static LINKAGE_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_CLASS_LINKAGE];

static CHILD_VTBL: Vtbl<7> = Vtbl(child_methods!());
static LINKAGE_VTBL: Vtbl<9> =
    vtbl!(child_methods!(); linkage_get_class_instance, linkage_create_class_instance);

unsafe fn finish_shader(
    this: *mut Device,
    code: *const c_void,
    size: usize,
    stage: Stage,
    out: *mut *mut Shader,
) -> i32 {
    if code.is_null() || size == 0 {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return S_FALSE;
    }
    let iids: &'static [Guid] = match stage {
        Stage::Vertex => &VS_IIDS,
        Stage::Hull => &HS_IIDS,
        Stage::Domain => &DS_IIDS,
        Stage::Geometry => &GS_IIDS,
        Stage::Pixel => &PS_IIDS,
        Stage::Compute => &CS_IIDS,
    };
    let bytecode = std::slice::from_raw_parts(code.cast::<u8>(), size);
    let code = (*this).gpu.compile(bytecode, stage);
    let device = Ref::from_raw(this).unwrap();
    *out = Ref::new(Shader {
        head: Header::new::<Shader>(CHILD_VTBL.ptr(), iids),
        device,
        stage,
        code,
    })
    .into_raw();
    S_OK
}

unsafe extern "win64" fn device_create_vertex_shader(
    this: *mut Device,
    code: *const c_void,
    size: usize,
    _linkage: *mut c_void,
    out: *mut *mut Shader,
) -> i32 {
    finish_shader(this, code, size, Stage::Vertex, out)
}

unsafe extern "win64" fn device_create_geometry_shader(
    this: *mut Device,
    code: *const c_void,
    size: usize,
    _linkage: *mut c_void,
    out: *mut *mut Shader,
) -> i32 {
    finish_shader(this, code, size, Stage::Geometry, out)
}

unsafe extern "win64" fn device_create_geometry_shader_with_stream_output(
    this: *mut Device,
    code: *const c_void,
    size: usize,
    _declaration: *const c_void,
    _entries: u32,
    _strides: *const u32,
    _num_strides: u32,
    _rasterized_stream: u32,
    _linkage: *mut c_void,
    out: *mut *mut Shader,
) -> i32 {
    finish_shader(this, code, size, Stage::Geometry, out)
}

unsafe extern "win64" fn device_create_pixel_shader(
    this: *mut Device,
    code: *const c_void,
    size: usize,
    _linkage: *mut c_void,
    out: *mut *mut Shader,
) -> i32 {
    finish_shader(this, code, size, Stage::Pixel, out)
}

unsafe extern "win64" fn device_create_hull_shader(
    this: *mut Device,
    code: *const c_void,
    size: usize,
    _linkage: *mut c_void,
    out: *mut *mut Shader,
) -> i32 {
    finish_shader(this, code, size, Stage::Hull, out)
}

unsafe extern "win64" fn device_create_domain_shader(
    this: *mut Device,
    code: *const c_void,
    size: usize,
    _linkage: *mut c_void,
    out: *mut *mut Shader,
) -> i32 {
    finish_shader(this, code, size, Stage::Domain, out)
}

unsafe extern "win64" fn device_create_compute_shader(
    this: *mut Device,
    code: *const c_void,
    size: usize,
    _linkage: *mut c_void,
    out: *mut *mut Shader,
) -> i32 {
    finish_shader(this, code, size, Stage::Compute, out)
}

unsafe extern "win64" fn device_create_class_linkage(
    this: *mut Device,
    out: *mut *mut Child,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let device = Ref::from_raw(this).unwrap();
    *out = Ref::new(Child {
        head: Header::new::<Child>(LINKAGE_VTBL.ptr(), &LINKAGE_IIDS),
        device,
    })
    .into_raw();
    S_OK
}

unsafe extern "win64" fn linkage_get_class_instance(
    _this: *mut Child,
    _name: *const c_char,
    _index: u32,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    E_NOTIMPL
}

unsafe extern "win64" fn linkage_create_class_instance(
    _this: *mut Child,
    _name: *const c_char,
    _cb_offset: u32,
    _cb_vector_offset: u32,
    _texture_offset: u32,
    _sampler_offset: u32,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    E_NOTIMPL
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InputElementDesc {
    pub SemanticName: *const c_char,
    pub SemanticIndex: u32,
    pub Format: u32,
    pub InputSlot: u32,
    pub AlignedByteOffset: u32,
    pub InputSlotClass: u32,
    pub InstanceDataStepRate: u32,
}

#[derive(Clone, Debug, Hash)]
struct Element {
    semantic: String,
    index: u32,
    format: u32,
    slot: u32,
    offset: u32,
    per_instance: bool,
    step: u32,
}

#[repr(C)]
pub struct InputLayout {
    head: Header,
    device: Ref<Device>,
    hash: u64,
    elements: Vec<Element>,
    /// Which vertex buffer slots it reads, as bits.
    slots: u32,
}

unsafe extern "win64" fn device_create_input_layout(
    this: *mut Device,
    descs: *const InputElementDesc,
    count: u32,
    _code: *const c_void,
    _size: usize,
    out: *mut *mut InputLayout,
) -> i32 {
    if descs.is_null() && count > 0 {
        return E_INVALIDARG;
    }
    let mut ends = [0u32; VB_SLOTS];
    let mut elements = Vec::new();
    let mut slots = 0;
    for i in 0..count as usize {
        let d = *descs.add(i);
        if d.SemanticName.is_null() || d.InputSlot as usize >= VB_SLOTS {
            return E_INVALIDARG;
        }
        let semantic = CStr::from_ptr(d.SemanticName)
            .to_string_lossy()
            .to_ascii_uppercase();
        let slot = d.InputSlot as usize;
        let offset = if d.AlignedByteOffset == APPEND_ALIGNED_ELEMENT {
            ends[slot]
        } else {
            d.AlignedByteOffset
        };
        ends[slot] = offset + fmt(d.Format).bytes;
        if vertex_format(d.Format) == 0 {
            log_once(&format!(
                "Metal has no vertex format for DXGI format {}",
                d.Format
            ));
        }
        slots |= 1 << slot;
        elements.push(Element {
            semantic,
            index: d.SemanticIndex,
            format: d.Format,
            slot: d.InputSlot,
            offset,
            per_instance: d.InputSlotClass == 1,
            step: d.InstanceDataStepRate,
        });
    }
    if out.is_null() {
        return S_FALSE;
    }
    let device = Ref::from_raw(this).unwrap();
    let hash = hash_of(&elements);
    *out = Ref::new(InputLayout {
        head: Header::new::<InputLayout>(CHILD_VTBL.ptr(), &LAYOUT_IIDS),
        device,
        hash,
        elements,
        slots,
    })
    .into_raw();
    S_OK
}

// ---- Queries ----

const QUERY_EVENT: u32 = 0;
const QUERY_OCCLUSION: u32 = 1;
const QUERY_TIMESTAMP: u32 = 2;
const QUERY_TIMESTAMP_DISJOINT: u32 = 3;
const QUERY_PIPELINE_STATISTICS: u32 = 4;
const QUERY_OCCLUSION_PREDICATE: u32 = 5;

/// The slots of the occlusion results buffer. A query keeps its slots
/// until the GPU is done with them and its answer is kept.
#[derive(Default)]
struct VisibilitySlots {
    free: Vec<u32>,
    /// Slots never used yet start here.
    unused: u32,
    /// Slots the GPU may still write, freed once it finishes the command
    /// buffer given.
    retired: VecDeque<(u64, Vec<u32>)>,
}

impl VisibilitySlots {
    fn take(&mut self) -> Option<u32> {
        if let Some(slot) = self.free.pop() {
            return Some(slot);
        }
        (self.unused < VISIBILITY_SLOTS).then(|| {
            self.unused += 1;
            self.unused - 1
        })
    }

    /// Frees slots once the GPU finishes the command buffer `serial`.
    fn retire(&mut self, serial: u64, slots: Vec<u32>) {
        if !slots.is_empty() {
            self.retired.push_back((serial, slots));
        }
    }

    /// Frees the slots of every command buffer up to `completed`. They
    /// aren't retired in order of serial, so it looks at them all.
    fn collect(&mut self, completed: u64) {
        let free = &mut self.free;
        self.retired.retain_mut(|(serial, slots)| {
            let done = *serial <= completed;
            if done {
                free.append(slots);
            }
            !done
        });
    }
}

#[derive(Default)]
struct QueryState {
    /// The command buffer whose end gives the answer.
    serial: u64,
    ended: bool,
    /// Where Metal counted samples, one slot per render pass.
    slots: Vec<u32>,
    /// Their sum once the GPU finished, when the slots are freed.
    samples: Option<u64>,
    time: u64,
}

/// Our ID3D11Query and ID3D11Predicate.
#[repr(C)]
pub struct Query {
    head: Header,
    device: Ref<Device>,
    ty: u32,
    misc: u32,
    state: Mutex<QueryState>,
    /// Its Begin and End calls the encoding thread hasn't run yet.
    pending: AtomicU32,
}

impl Drop for Query {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let slots = std::mem::take(&mut state.slots);
        // Passes in the command buffer after the last one sent may still
        // count into them.
        let gpu = &self.device.gpu;
        let serial = gpu.sent.load(Acquire) + 1;
        lock(&gpu.visibility_slots).retire(serial, slots);
    }
}

static QUERY_IIDS: [Guid; 3] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_ASYNCHRONOUS,
    IID_D3D11_QUERY,
];
static PREDICATE_IIDS: [Guid; 4] = [
    IID_D3D11_DEVICE_CHILD,
    IID_D3D11_ASYNCHRONOUS,
    IID_D3D11_QUERY,
    IID_D3D11_PREDICATE,
];
static QUERY_VTBL: Vtbl<9> = vtbl!(child_methods!(); query_get_data_size, query_get_desc);

fn query_size(ty: u32) -> u32 {
    match ty {
        QUERY_EVENT | QUERY_OCCLUSION_PREDICATE | 7 | 12..=15 => 4,
        QUERY_OCCLUSION | QUERY_TIMESTAMP => 8,
        QUERY_TIMESTAMP_DISJOINT => 16,
        QUERY_PIPELINE_STATISTICS => 88,
        _ => 16,
    }
}

unsafe extern "win64" fn query_get_data_size(this: *mut Query) -> u32 {
    query_size((*this).ty)
}

unsafe extern "win64" fn query_get_desc(this: *mut Query, out: *mut [u32; 2]) {
    if !out.is_null() {
        *out = [(*this).ty, (*this).misc];
    }
}

unsafe fn finish_query(
    this: *mut Device,
    desc: *const [u32; 2],
    out: *mut *mut Query,
    predicate: bool,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    let [ty, misc] = *desc;
    if ty > 15 || predicate && ty != QUERY_OCCLUSION_PREDICATE && ty != 7 {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return S_FALSE;
    }
    let iids: &'static [Guid] = if ty == QUERY_OCCLUSION_PREDICATE || ty == 7 || ty >= 12 {
        &PREDICATE_IIDS
    } else {
        &QUERY_IIDS
    };
    let device = Ref::from_raw(this).unwrap();
    *out = Ref::new(Query {
        head: Header::new::<Query>(QUERY_VTBL.ptr(), iids),
        device,
        ty,
        misc,
        state: Mutex::default(),
        pending: AtomicU32::new(0),
    })
    .into_raw();
    S_OK
}

unsafe extern "win64" fn device_create_query(
    this: *mut Device,
    desc: *const [u32; 2],
    out: *mut *mut Query,
) -> i32 {
    finish_query(this, desc, out, false)
}

unsafe extern "win64" fn device_create_predicate(
    this: *mut Device,
    desc: *const [u32; 2],
    out: *mut *mut Query,
) -> i32 {
    finish_query(this, desc, out, true)
}

unsafe extern "win64" fn device_create_counter(
    _this: *mut Device,
    _desc: *const c_void,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    DXGI_ERROR_UNSUPPORTED
}

// ---- What a context has bound ----

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Viewport {
    pub TopLeftX: f32,
    pub TopLeftY: f32,
    pub Width: f32,
    pub Height: f32,
    pub MinDepth: f32,
    pub MaxDepth: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

fn nones<T, const N: usize>() -> [Option<T>; N] {
    std::array::from_fn(|_| None)
}

#[derive(Clone)]
struct StageState {
    shader: Option<Ref<Shader>>,
    cbs: [Option<Ref<Resource>>; CB_SLOTS],
    srvs: Vec<Option<Ref<View>>>,
    samplers: [Option<Ref<StateObject>>; SAMPLER_SLOTS],
    /// Compute shaders' UAVs.
    uavs: [Option<Ref<View>>; UAV_SLOTS],
}

impl Default for StageState {
    fn default() -> Self {
        StageState {
            shader: None,
            cbs: nones(),
            srvs: vec![None; SRV_SLOTS],
            samplers: nones(),
            uavs: nones(),
        }
    }
}

#[derive(Clone, Default)]
struct VertexBuffer {
    buffer: Option<Ref<Resource>>,
    stride: u32,
    offset: u32,
}

#[derive(Clone)]
struct State {
    stages: [StageState; 6],
    layout: Option<Ref<InputLayout>>,
    vbs: [VertexBuffer; VB_SLOTS],
    ib: Option<Ref<Resource>>,
    ib_format: u32,
    ib_offset: u32,
    topology: u32,
    rtvs: [Option<Ref<View>>; RT_SLOTS],
    dsv: Option<Ref<View>>,
    /// Pixel shaders' UAVs, by UAV slot.
    ps_uavs: [Option<Ref<View>>; UAV_SLOTS],
    blend: Option<Ref<StateObject>>,
    blend_factor: [f32; 4],
    sample_mask: u32,
    depth: Option<Ref<StateObject>>,
    stencil_ref: u32,
    raster: Option<Ref<StateObject>>,
    viewports: Vec<Viewport>,
    scissors: Vec<Rect>,
    so: [Option<Ref<Resource>>; 4],
    so_offsets: [u32; 4],
    predicate: Option<Ref<Query>>,
    predicate_value: i32,
}

/// The stages that draws use, which share the output merger's views.
const GRAPHICS: [usize; 5] = [VS, HS, DS, GS, PS];

/// Whether draws with `state` read `r`, or write it through a UAV.
fn reads(state: &State, r: &Resource) -> bool {
    let mut views = GRAPHICS
        .iter()
        .flat_map(|&stage| &state.stages[stage].srvs)
        .chain(&state.ps_uavs)
        .flatten();
    views.any(|view| ptr::eq(&*view.resource, r))
}

impl State {
    /// Whether a view of `r` is bound anywhere.
    fn holds(&self, r: &Resource) -> bool {
        let stages = self
            .stages
            .iter()
            .flat_map(|stage| stage.srvs.iter().chain(&stage.uavs));
        let mut views = stages
            .chain(&self.rtvs)
            .chain([&self.dsv])
            .chain(&self.ps_uavs)
            .flatten();
        views.any(|view| ptr::eq(&*view.resource, r))
    }

    /// Whether a shader resource view overlaps a view bound for writing,
    /// by draws or by compute shaders. Direct3D binds nothing in its place
    /// then, whichever stage it's for.
    fn writing(&self, input: &View) -> bool {
        let outputs = self.rtvs.iter().chain([&self.dsv]).chain(&self.ps_uavs);
        let mut outputs = outputs.chain(&self.stages[CS].uavs).flatten();
        outputs.any(|output| output.writes_into(input))
    }

    /// Unbinds the views that write into the resource at `r`, as a flip
    /// model Present does with the back buffer.
    fn unbind_writes(&mut self, r: usize) {
        let writes = |slot: &Option<Ref<View>>| {
            slot.as_ref()
                .is_some_and(|view| Ref::ptr(&view.resource) as usize == r)
        };
        let stages = self
            .stages
            .iter_mut()
            .flat_map(|stage| stage.uavs.iter_mut());
        let slots = stages
            .chain(self.rtvs.iter_mut())
            .chain([&mut self.dsv])
            .chain(self.ps_uavs.iter_mut());
        for slot in slots {
            if writes(slot)
                && let Some(view) = slot.take()
            {
                bury(view);
            }
        }
    }

    /// Unbinds the shader resource views of every stage, compute too, that
    /// `outputs`, just bound for writing, overlap, as Direct3D does.
    fn unbind_inputs(&mut self, outputs: &[Option<Ref<View>>]) {
        if outputs.iter().all(Option::is_none) {
            return;
        }
        // Once over the slots, as most are empty.
        for stage in &mut self.stages {
            for slot in &mut stage.srvs {
                if let Some(input) = slot
                    && outputs
                        .iter()
                        .flatten()
                        .any(|output| output.writes_into(input))
                {
                    *slot = None;
                }
            }
        }
    }
}

impl Default for State {
    fn default() -> Self {
        State {
            stages: Default::default(),
            layout: None,
            vbs: Default::default(),
            ib: None,
            ib_format: 0,
            ib_offset: 0,
            topology: 0,
            rtvs: nones(),
            dsv: None,
            ps_uavs: nones(),
            blend: None,
            blend_factor: [1.0; 4],
            sample_mask: u32::MAX,
            depth: None,
            stencil_ref: 0,
            raster: None,
            viewports: Vec::new(),
            scissors: Vec::new(),
            so: nones(),
            so_offsets: [0; 4],
            predicate: None,
            predicate_value: 0,
        }
    }
}

// ---- Turning a context's calls into Metal commands ----

/// Something a render pass draws into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Target {
    texture: usize,
    level: u32,
    slice: u32,
    plane: u32,
    layers: u32,
    pixel: u64,
    width: u32,
    height: u32,
    samples: u32,
}

impl View {
    fn target(&self) -> Target {
        Target {
            texture: self.texture.as_ref().map_or(0, |t| t.id() as usize),
            level: self.level,
            slice: self.slice,
            plane: self.plane,
            layers: if self.resource.dim == DIM_TEXTURE3D {
                1
            } else {
                self.layers
            },
            pixel: self.pixel,
            width: self.width,
            height: self.height,
            samples: self.samples,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
struct PassKey {
    colors: [Option<Target>; RT_SLOTS],
    depth: Option<Target>,
    width: u32,
    height: u32,
}

struct PendingClear {
    target: Target,
    view: Ref<View>,
    color: Option<[f32; 4]>,
    depth: Option<f32>,
    stencil: Option<u8>,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct PipeKey {
    /// One of the `PIPE_` kinds.
    mode: u8,
    /// The shader whose function draws: the vertex, domain or geometry shader.
    vs: u64,
    /// For tessellation: the hull shader, which sets how it's done.
    hs: u64,
    ps: u64,
    layout: u64,
    strides: [u32; VB_SLOTS],
    blend: u64,
    colors: [u64; RT_SLOTS],
    depth: u64,
    samples: u32,
    /// Metal's primitive topology class, for shaders that pick the render
    /// target array layer, which Metal must know it for. Otherwise 0.
    topology_class: u8,
}

struct Pipe {
    state: Mtl,
    /// The Metal buffer of zeros that vertex inputs the layout lacks read.
    zeros: Option<usize>,
    /// The vertex buffer slots it reads.
    slots: u32,
    /// The Metal buffer each vertex buffer slot is bound to.
    vertex_buffers: [u8; VB_SLOTS],
}

/// A vertex shader drawing as usual.
const PIPE_VERTEX: u8 = 0;
/// A vertex shader writing its vertices to a buffer for a hull or geometry
/// shader, without drawing anything.
const PIPE_TO_BUFFER: u8 = 1;
/// A domain shader drawing what Metal's tessellator makes.
const PIPE_DOMAIN: u8 = 2;
/// Drawing what a geometry shader wrote.
const PIPE_GEOMETRY: u8 = 3;

const ENC_NONE: u8 = 0;
const ENC_RENDER: u8 = 1;
const ENC_BLIT: u8 = 2;
const ENC_COMPUTE: u8 = 3;

/// What's set on the open encoder, so unchanged things aren't set again.
struct Bound {
    buffers: [[(usize, usize); METAL_BUFFERS]; 3],
    textures: [[usize; METAL_TEXTURES]; 3],
    samplers: [[usize; 16]; 3],
    pipeline: usize,
    depth: usize,
    stencil_ref: Option<u32>,
    raster: Option<[u32; 8]>,
    viewport: Option<MTLViewport>,
    scissor: Option<MTLScissorRect>,
    blend_factor: Option<[f32; 4]>,
}

impl Default for Bound {
    fn default() -> Self {
        Bound {
            buffers: [[(0, 0); METAL_BUFFERS]; 3],
            textures: [[0; METAL_TEXTURES]; 3],
            samplers: [[0; 16]; 3],
            pipeline: 0,
            depth: 0,
            stencil_ref: None,
            raster: None,
            viewport: None,
            scissor: None,
            blend_factor: None,
        }
    }
}

/// The immediate context's link to Metal.
struct Exec {
    gpu: Arc<Gpu>,
    commands: Option<Mtl>,
    /// The number of the command buffer being recorded.
    serial: u64,
    encoder: Option<Mtl>,
    kind: u8,
    pass: Option<PassKey>,
    clears: Vec<PendingClear>,
    bound: Box<Bound>,
    /// With the count of [`OVERRIDES`] when it was made.
    last_pipe: Option<(PipeKey, Arc<Pipe>, u32)>,
    /// The pipelines this context has drawn with, so a draw finds one
    /// without locking the device's, while [`OVERRIDES`] stays at the count
    /// with them.
    pipes: QuickMap<PipeKey, Arc<Pipe>>,
    pipes_made: u32,
    /// The depth states for passes without a depth buffer, and for draws
    /// with none set, for each kind of read-only depth view, or 0 if not
    /// looked up yet. The device keeps them.
    fixed_depth: [[usize; 4]; 2],
    occlusion: Option<Ref<Query>>,
    frames: VecDeque<u64>,
    /// Shared memory the GPU copies the game's data from.
    uploads: Ring,
    /// Memory only the GPU uses, to pass vertices between stages.
    scratch: Ring,
    /// Buffers to keep until the command buffer is sent, which then keeps
    /// them itself.
    keep: Vec<Mtl>,
    /// Draws since the commands were last sent.
    unsent_draws: u32,
    /// A command buffer sent just before `commands`, and its blit encoder,
    /// for uploads to resources that `commands` doesn't use yet. Doing them
    /// there doesn't end the render pass.
    early: Option<(Mtl, Mtl)>,
    /// Command buffers sent after `early` and before `commands`, for the
    /// vertex shaders and then the hull or geometry shaders of draws that
    /// need them, when nothing in `commands` writes what they read. That
    /// saves ending the render pass for each such draw.
    sides: [Side; 2],
    /// The targets of the last pass draws began, and the [`Broke`]s since.
    last_targets: Option<PassKey>,
    broke: u8,
    dump: Option<Box<Dump>>,
    burst: Option<Box<Burst>>,
    /// Whether a side command buffer is in place, between two
    /// [`Exec::swap_side`]s.
    in_side: bool,
    /// Occlusion queries that ended, with their command buffers, whose
    /// counts to keep once the GPU finishes.
    counting: VecDeque<(u64, Ref<Query>)>,
    /// The render targets and depth view the open pass is for, if it's
    /// known, so a draw into the same views needn't work out its targets.
    pass_views: Option<PassViews>,
}

type PassViews = [Option<Ref<View>>; RT_SLOTS + 1];

/// The side command buffer that runs vertex shaders into buffers.
const SIDE_VERTICES: usize = 0;
/// The one that runs hull and geometry shaders' kernels.
const SIDE_KERNELS: usize = 1;

/// A command buffer and encoder that [`Exec::swap_side`] puts in place of
/// the usual ones.
#[derive(Default)]
struct Side {
    commands: Option<Mtl>,
    encoder: Option<Mtl>,
    kind: u8,
    pass: Option<PassKey>,
    pass_views: Option<PassViews>,
    bound: Box<Bound>,
    clears: Vec<PendingClear>,
    occlusion: Option<Ref<Query>>,
}

/// Memory for the GPU to copy from: part of a shared Metal buffer.
struct Upload {
    buffer: Id,
    offset: usize,
    data: *mut u8,
    /// A buffer of its own, for data too big to share one. Command buffers
    /// keep what they use, so it can go once its copy is encoded.
    _own: Option<Mtl>,
}

impl Upload {
    unsafe fn own(gpu: &Gpu, size: usize) -> Option<Upload> {
        let buffer = gpu.new_buffer(size)?;
        Some(Upload {
            buffer: buffer.id(),
            offset: 0,
            data: buffer_contents(buffer.id()),
            _own: Some(buffer),
        })
    }
}

/// Memory for one command buffer at a time: big Metal buffers, handed out
/// in pieces and used again once the GPU has run the command buffers that
/// used them. Making a Metal buffer costs much more than a draw.
struct Ring {
    /// Metal's resource options for its buffers.
    options: u64,
    /// The buffer being handed out, and how much of it is.
    current: Option<(Mtl, usize)>,
    /// Buffers handed out, with the last command buffer that uses each,
    /// oldest first.
    full: VecDeque<(Mtl, u64)>,
    /// Buffers past the ones kept. What was handed out of them may not be
    /// bound yet, so they last until the command buffer is sent.
    retired: Vec<Mtl>,
}

const RING_CHUNK: usize = 4 << 20;
/// Full buffers kept to use again. More are released.
const RING_KEEP: usize = 16;

impl Ring {
    fn new(options: u64) -> Ring {
        Ring {
            options,
            current: None,
            full: VecDeque::new(),
            retired: Vec::new(),
        }
    }

    /// Whether `size` bytes need another buffer.
    fn needs_buffer(&self, size: usize) -> bool {
        // 256 bytes keeps every format's pixels and blocks aligned.
        !self
            .current
            .as_ref()
            .is_some_and(|(_, used)| used.next_multiple_of(256) + size <= RING_CHUNK)
    }

    /// `size` bytes for command buffer `serial`: a buffer and an offset in
    /// it. The GPU has finished command buffers up to `completed`.
    unsafe fn take(
        &mut self,
        device: Id,
        size: usize,
        serial: u64,
        completed: u64,
    ) -> Option<(Id, usize)> {
        if self.needs_buffer(size) {
            if let Some((buffer, _)) = self.current.take() {
                if self.full.len() < RING_KEEP {
                    self.full.push_back((buffer, serial));
                } else {
                    self.retired.push(buffer);
                }
            }
            let buffer = match self.full.front() {
                Some((_, last)) if *last <= completed => self.full.pop_front().map(|(b, _)| b),
                _ => None,
            };
            let buffer = match buffer {
                Some(buffer) => buffer,
                None => Mtl::owned(
                    msg!(device, "newBufferWithLength:options:", RING_CHUNK => usize, self.options => u64),
                )?,
            };
            self.current = Some((buffer, 0));
        }
        let (buffer, used) = self.current.as_mut()?;
        let offset = used.next_multiple_of(256);
        *used = offset + size;
        Some((buffer.id(), offset))
    }
}

/// A swap chain's MetalFX spatial scaler, which scales its back buffer up
/// to a larger drawable, and the texture it draws into.
#[derive(Default)]
pub struct Upscaling {
    /// What it's for: the back buffer's size, the drawable's and the pixel
    /// format.
    key: Option<(u32, u32, u32, u32, u64)>,
    /// How many presents in a row wanted `key`. Making a scaler waits for a
    /// few, so resizing a window doesn't make one for every size on the way.
    steady: u32,
    /// The scaler and its output, once made. `None` with `tried` set if
    /// MetalFX couldn't make one for `key`.
    made: Option<(Mtl, Mtl)>,
    tried: bool,
}

/// How many presents a size must last before MetalFX scales to it.
const STEADY_PRESENTS: u32 = 3;

/// How much to sharpen an upscaled picture, from 0 to 1: JUSTONMAC_SHARPEN,
/// or 0.5, which brings edges and text close to the display's own
/// resolution without halos.
fn sharpness() -> f32 {
    static SHARPNESS: OnceLock<f32> = OnceLock::new();
    *SHARPNESS.get_or_init(|| {
        std::env::var("JUSTONMAC_SHARPEN")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0.5f32)
            .clamp(0.0, 1.0)
    })
}

/// Whether this Mac has MetalFX's spatial upscaler.
fn can_upscale(device: Id) -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(|| unsafe {
        let class = class!("MTLFXSpatialScalerDescriptor");
        !class.is_null() && msg!(class, "supportsDevice:", device => Id; bool)
    })
}

/// Adds up the GPU's time for each frame, to log how long frames take on
/// the GPU alone.
#[derive(Debug, Default)]
pub struct GpuTimes {
    /// The command buffers that end frames, oldest first.
    ends: VecDeque<u64>,
    /// The GPU's time so far for the frame it's on, in seconds.
    frame: f64,
    /// When the last command buffer ended, so time two command buffers
    /// overlap counts once.
    last_end: f64,
    /// The frames' times since the last log, in milliseconds.
    frames: Vec<f64>,
}

impl GpuTimes {
    /// Notes that command buffer `serial` ends a frame.
    pub fn frame_ends(&mut self, serial: u64) {
        self.ends.push_back(serial);
    }

    /// Counts a finished command buffer's time, from `start` to `end` in
    /// seconds.
    pub fn ran(&mut self, start: f64, end: f64) {
        self.frame += (end - start.max(self.last_end)).max(0.0);
        self.last_end = self.last_end.max(end);
    }

    /// Notes that the GPU finished `serial`'s command buffers. Every 600
    /// frames, gives the average and the slowest 1% of them, in
    /// milliseconds.
    pub fn done(&mut self, serial: u64) -> Option<(f64, f64)> {
        if self.ends.front() != Some(&serial) {
            return None;
        }
        self.ends.pop_front();
        self.frames.push(std::mem::take(&mut self.frame) * 1000.0);
        if self.frames.len() < 600 {
            return None;
        }
        let mut frames = std::mem::take(&mut self.frames);
        frames.sort_by(f64::total_cmp);
        let average = frames.iter().sum::<f64>() / frames.len() as f64;
        let slowest = &frames[frames.len() - frames.len() / 100..];
        Some((average, slowest.iter().sum::<f64>() / slowest.len() as f64))
    }
}

/// Raises a resource's serial to `to`. Only the encoding side writes them,
/// so looking first saves writing memory the game's threads read, for each
/// draw.
/// The views a draw goes into, which say its pass unless there are none.
fn pass_views(state: &State) -> PassViews {
    let mut views: PassViews = nones();
    for (slot, view) in views.iter_mut().zip(state.rtvs.iter().chain([&state.dsv])) {
        *slot = view.clone();
    }
    views
}

/// What [`clear_groups`] needs of a clear waiting for a pass.
pub struct ClearSpot {
    /// The target's width, height, samples and layers.
    pub size: [u32; 4],
    /// The resource it clears, which views of other formats or slices of
    /// it share.
    pub resource: usize,
    /// Bytes a pixel for a color target, or None for depth and stencil.
    pub bytes: Option<u32>,
}

/// The most bytes a pixel that clears put together in one pass may have
/// in all, well within what Apple's GPUs keep in tile memory.
const CLEAR_PASS_BYTES: u32 = 32;

/// Which clears waiting for a pass can share one, as indices into `spots`,
/// in order: a pass costs the encoding thread more than its clears. Clears
/// share one when their targets are alike in size, samples and layers, no
/// resource is in it twice, it has room in its color slots and tile memory
/// for their colors, and at most one is of depth and stencil. Multisampled
/// targets are cleared alone. A clear goes after every earlier clear of its
/// resource, as its views may overlap them.
pub fn clear_groups(spots: &[ClearSpot]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, spot) in spots.iter().enumerate() {
        let after = groups
            .iter()
            .rposition(|group| group.iter().any(|&j| spots[j].resource == spot.resource))
            .map_or(0, |last| last + 1);
        let fits = |group: &Vec<usize>| {
            let first = &spots[group[0]];
            let colors = group.iter().filter_map(|&j| spots[j].bytes);
            let room = match spot.bytes {
                Some(bytes) => {
                    colors.clone().count() < RT_SLOTS
                        && colors.sum::<u32>() + bytes <= CLEAR_PASS_BYTES
                }
                None => group.iter().all(|&j| spots[j].bytes.is_some()),
            };
            spot.size == first.size && spot.size[2] <= 1 && room
        };
        match groups.iter_mut().skip(after).find(|group| fits(group)) {
            Some(group) => group.push(i),
            None => groups.push(vec![i]),
        }
    }
    groups
}

/// The targets and size of the pass a draw goes into.
fn pass_key(state: &State) -> PassKey {
    let mut key = PassKey {
        colors: [None; RT_SLOTS],
        depth: None,
        width: 0,
        height: 0,
    };
    for (slot, view) in key.colors.iter_mut().zip(&state.rtvs) {
        *slot = view.as_ref().map(|view| view.target());
    }
    key.depth = state.dsv.as_ref().map(|view| view.target());
    let first = key
        .colors
        .iter()
        .flatten()
        .chain(key.depth.iter())
        .next()
        .copied();
    match first {
        Some(target) => {
            key.width = target.width;
            key.height = target.height;
        }
        None => {
            let viewport = state.viewports.first().copied().unwrap_or_default();
            key.width = (viewport.TopLeftX + viewport.Width).max(1.0) as u32;
            key.height = (viewport.TopLeftY + viewport.Height).max(1.0) as u32;
        }
    }
    key
}

fn raise(serial: &AtomicU64, to: u64) {
    if serial.load(Relaxed) < to {
        serial.store(to, Relaxed);
    }
}

fn bits(mut mask: u32) -> impl Iterator<Item = u32> {
    std::iter::from_fn(move || {
        let bit = (mask != 0).then(|| mask.trailing_zeros())?;
        mask &= mask - 1;
        Some(bit)
    })
}

/// Metal's topology class (1 points, 2 lines, 3 triangles) of what `vs`
/// draws, if it writes SV_RenderTargetArrayIndex; otherwise 0. The vertex
/// function's MSL says so, which covers geometry shaders too.
fn topology_class(state: &State, mode: u8, vs: &Compiled) -> u8 {
    if !vs.picks_layer {
        return 0;
    }
    match mode {
        // Its vertex function writes to a buffer and is drawn as points.
        PIPE_TO_BUFFER => 0,
        PIPE_GEOMETRY => vs
            .shader
            .geometry
            .map_or(3, |g| g.output_primitive.min(3) as u8),
        // Metal's tessellator only makes triangles.
        PIPE_DOMAIN => 3,
        _ => match state.topology {
            1 => 1,
            2 | 3 | 10 | 11 => 2,
            _ => 3,
        },
    }
}

/// Whether a draw is sure to draw nothing, so it needn't start a pass:
/// one of no vertices or instances, of indices with no index buffer, or
/// into an empty viewport or scissor rectangle.
fn draws_nothing(state: &State, draw: Draw) -> bool {
    let indexed = match draw {
        Draw::Plain {
            count, instances, ..
        }
        | Draw::Indexed {
            count, instances, ..
        } if count == 0 || instances == 0 => return true,
        Draw::Plain { .. } => false,
        Draw::Indexed { .. } => true,
        Draw::Indirect { indexed, .. } => indexed,
    };
    if indexed && state.ib.as_ref().and_then(|ib| ib.buffer()).is_none() {
        return true;
    }
    if state
        .viewports
        .first()
        .is_some_and(|v| v.Width <= 0.0 || v.Height <= 0.0)
    {
        return true;
    }
    let scissor = state
        .raster
        .as_ref()
        .is_some_and(|r| r.raster().ScissorEnable != 0);
    let r = state.scissors.first().copied().unwrap_or_default();
    scissor && (r.right <= r.left || r.bottom <= r.top)
}

fn primitive(topology: u32) -> Option<u64> {
    match topology {
        1 => Some(0),
        2 => Some(1),
        3 => Some(2),
        4 => Some(3),
        5 => Some(4),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
enum Draw {
    Plain {
        count: u32,
        start: u32,
        instances: u32,
        first_instance: u32,
    },
    Indexed {
        count: u32,
        start: u32,
        base: i32,
        instances: u32,
        first_instance: u32,
    },
    Indirect {
        offset: u32,
        indexed: bool,
    },
}

impl Drop for Exec {
    /// Sends what's left when the device goes, as Metal stops if an
    /// encoder is released before it's ended.
    fn drop(&mut self) {
        unsafe { autoreleasepool(|| self.flush()) };
    }
}

impl Exec {
    fn new(gpu: Arc<Gpu>) -> Exec {
        Exec {
            gpu,
            commands: None,
            serial: 1,
            encoder: None,
            kind: ENC_NONE,
            pass: None,
            clears: Vec::new(),
            bound: Box::default(),
            last_pipe: None,
            pipes: QuickMap::default(),
            pipes_made: 0,
            fixed_depth: [[0; 4]; 2],
            occlusion: None,
            frames: VecDeque::new(),
            uploads: Ring::new(MTL_RESOURCE_SHARED),
            scratch: Ring::new(MTL_RESOURCE_PRIVATE),
            keep: Vec::new(),
            unsent_draws: 0,
            early: None,
            sides: Default::default(),
            last_targets: None,
            broke: 0,
            dump: None,
            burst: None,
            in_side: false,
            counting: VecDeque::new(),
            pass_views: None,
        }
    }

    fn broke(&mut self, why: Broke) {
        self.broke |= why as u8;
    }

    /// Swaps the command buffer, encoder and what's bound with side `i`'s,
    /// so the usual methods record into it. Swapping again goes back. The
    /// side has no clears or queries of its own.
    fn swap_side(&mut self, i: usize) {
        self.in_side = !self.in_side;
        let side = &mut self.sides[i];
        std::mem::swap(&mut self.commands, &mut side.commands);
        std::mem::swap(&mut self.encoder, &mut side.encoder);
        std::mem::swap(&mut self.kind, &mut side.kind);
        std::mem::swap(&mut self.pass, &mut side.pass);
        std::mem::swap(&mut self.pass_views, &mut side.pass_views);
        std::mem::swap(&mut self.bound, &mut side.bound);
        std::mem::swap(&mut self.clears, &mut side.clears);
        std::mem::swap(&mut self.occlusion, &mut side.occlusion);
    }

    /// Whether a staged draw's vertex shader and its hull or geometry
    /// shader `stage` can run in the side command buffers: only if nothing
    /// in this one so far writes what they read.
    fn can_go_early(&self, state: &State, stage: usize) -> bool {
        let early = |r: &Resource| {
            r.main_written.load(Relaxed) < self.serial
                && !self.clears.iter().any(|c| ptr::eq(&*c.view.resource, r))
        };
        // The CPU reads the indices too, and mustn't wait for this one.
        if let Some(ib) = &state.ib
            && (ib.written.load(Relaxed) >= self.serial || !early(ib))
        {
            return false;
        }
        let stages = [&state.stages[VS], &state.stages[stage]];
        state
            .vbs
            .iter()
            .filter_map(|vb| vb.buffer.as_ref())
            .all(|r| early(r))
            && stages.iter().all(|s| {
                s.cbs.iter().flatten().all(|r| early(r))
                    && s.srvs.iter().flatten().all(|v| early(&v.resource))
            })
    }

    /// A blit encoder for uploading into `r`: the early one if nothing
    /// before it in this command buffer uses `r`, otherwise the usual one.
    unsafe fn upload_blit(&mut self, r: &Resource) -> Id {
        let untouched = r.used.load(Relaxed) < self.serial
            && !self.clears.iter().any(|c| ptr::eq(&*c.view.resource, r));
        if !untouched {
            self.wrote(r);
            return self.blit();
        }
        if self.early.is_none() {
            let commands = Mtl::retain(msg!(self.gpu.queue.id(), "commandBuffer"));
            if let Some(commands) = commands {
                let blit = Mtl::retain(msg!(commands.id(), "blitCommandEncoder"));
                count(COUNT_BLIT);
                self.early = blit.map(|blit| (commands, blit));
            }
        }
        match &self.early {
            Some((_, blit)) => blit.id(),
            None => {
                self.wrote(r);
                self.blit()
            }
        }
    }

    /// The GPU's newest finished command buffer, asking Metal if `ring`
    /// will want a buffer for `size` bytes.
    unsafe fn completed_for(&mut self, private: bool, size: usize) -> u64 {
        let ring = if private {
            &self.scratch
        } else {
            &self.uploads
        };
        if ring.needs_buffer(size) {
            self.poll();
        }
        self.gpu.completed.load(Relaxed)
    }

    /// GPU memory for this command buffer to pass vertices between stages.
    unsafe fn scratch(&mut self, size: usize) -> Option<(Id, usize)> {
        let size = size.max(16);
        if size > RING_CHUNK / 4 {
            let buffer = self.gpu.scratch(size)?;
            let id = buffer.id();
            self.keep.push(buffer);
            return Some((id, 0));
        }
        let completed = self.completed_for(true, size);
        self.scratch
            .take(self.gpu.device, size, self.serial, completed)
    }

    /// Memory the GPU can copy from in this command buffer.
    unsafe fn upload(&mut self, size: usize) -> Option<Upload> {
        if size > RING_CHUNK / 4 {
            return Upload::own(&self.gpu, size);
        }
        let completed = self.completed_for(false, size);
        let (buffer, offset) = self
            .uploads
            .take(self.gpu.device, size, self.serial, completed)?;
        Some(Upload {
            buffer,
            offset,
            data: buffer_contents(buffer).add(offset),
            _own: None,
        })
    }

    /// Upload memory holding `bytes`.
    unsafe fn upload_bytes(&mut self, bytes: &[u8]) -> Option<Upload> {
        let upload = self.upload(bytes.len())?;
        ptr::copy_nonoverlapping(bytes.as_ptr(), upload.data, bytes.len());
        Some(upload)
    }

    unsafe fn commands(&mut self) -> Id {
        if self.commands.is_none() {
            self.commands = Mtl::retain(msg!(self.gpu.queue.id(), "commandBuffer"));
        }
        self.commands.as_ref().map_or(null_mut(), Mtl::id)
    }

    fn mark(&self, resource: &Resource) {
        raise(&resource.used, self.serial);
    }

    /// Notes that the current command buffer writes a resource with the GPU.
    fn mark_written(&self, resource: &Resource) {
        self.mark_uploaded(resource);
        self.wrote(resource);
    }

    /// The same for a copy that [`Exec::upload_blit`] may have put early.
    fn mark_uploaded(&self, resource: &Resource) {
        self.mark(resource);
        resource.gpu_written.store(true, Relaxed);
        raise(&resource.written, self.serial);
    }

    /// Notes that the main part of the current command buffer writes a
    /// resource.
    fn wrote(&self, resource: &Resource) {
        raise(&resource.main_written, self.serial);
    }

    unsafe fn end_encoder(&mut self) {
        if let Some(encoder) = self.encoder.take() {
            if self.kind == ENC_RENDER && self.occlusion.is_some() {
                msg!(encoder.id(), "setVisibilityResultMode:offset:", 0u64 => u64, 0usize => usize; ());
            }
            msg!(encoder.id(), "endEncoding"; ());
        }
        // A side's passes have nothing to show, as they draw into no target.
        if self.kind == ENC_RENDER
            && self.dump.is_some()
            && !self.in_side
            && let Some(pass) = self.pass.clone()
        {
            self.dump_pass(&pass);
        }
        self.kind = ENC_NONE;
        self.pass = None;
        self.pass_views = None;
    }

    /// Sends the commands so far to the GPU.
    unsafe fn flush(&mut self) {
        self.flush_clears();
        self.end_encoder();
        self.broke(Broke::Flush);
        let mut sent = Vec::new();
        if let Some((commands, blit)) = self.early.take() {
            msg!(blit.id(), "endEncoding"; ());
            msg!(commands.id(), "commit"; ());
            // It counts as part of the next, which waits for it.
            sent.push(commands);
            self.commands();
        }
        for i in 0..self.sides.len() {
            self.swap_side(i);
            self.end_encoder();
            let commands = self.commands.take();
            self.swap_side(i);
            if let Some(commands) = commands {
                msg!(commands.id(), "commit"; ());
                sent.push(commands);
                self.commands();
            }
        }
        if let Some(commands) = self.commands.take() {
            msg!(commands.id(), "commit"; ());
            sent.push(commands);
        }
        if !sent.is_empty() {
            // All at once, so nobody sees a serial's early command buffer
            // finish before its main one is in the list.
            let serial = self.serial;
            lock(&self.gpu.inflight)
                .list
                .extend(sent.into_iter().map(|commands| (serial, commands)));
            self.gpu.sent.store(serial, Release);
            self.serial += 1;
        }
        self.unsent_draws = 0;
        self.keep.clear();
        self.uploads.retired.clear();
        self.scratch.retired.clear();
        self.poll();
    }

    /// Notes which command buffers the GPU has finished.
    unsafe fn poll(&mut self) -> u64 {
        let completed = self.gpu.poll();
        while let Some((serial, _)) = self.counting.front()
            && *serial <= completed
        {
            let (serial, query) = self.counting.pop_front().unwrap();
            let mut state = lock(&query.state);
            // Unless it began again since, which retired its slots.
            if state.ended && state.serial == serial {
                state.samples = Some(visible_samples(&self.gpu, &state.slots));
                let slots = std::mem::take(&mut state.slots);
                lock(&self.gpu.visibility_slots).retire(serial, slots);
            }
        }
        lock(&self.gpu.visibility_slots).collect(completed);
        completed
    }

    unsafe fn done(&mut self, serial: u64) -> bool {
        self.gpu.done(serial)
    }

    /// Waits for the GPU to finish the command buffer `serial`.
    unsafe fn wait(&mut self, serial: u64) {
        if self.done(serial) {
            return;
        }
        if serial >= self.serial {
            self.flush();
        }
        let last = {
            let inflight = lock(&self.gpu.inflight);
            let list = &inflight.list;
            list.iter()
                .rev()
                .find(|(s, _)| *s <= serial)
                .or(list.front())
                .map(|(_, commands)| commands.clone())
        };
        if let Some(commands) = last {
            msg!(commands.id(), "waitUntilCompleted"; ());
        }
        self.poll();
    }

    /// Waits for the GPU to stop using a resource. Returns false if it's busy
    /// and the game asked not to wait.
    unsafe fn wait_for(&mut self, resource: &Resource, wait: bool) -> bool {
        let used = resource.used.load(Relaxed);
        if self.done(used) {
            return true;
        }
        if !wait {
            if used >= self.serial {
                self.flush();
            }
            return false;
        }
        self.wait(used);
        true
    }

    unsafe fn blit(&mut self) -> Id {
        self.flush_clears();
        if self.kind != ENC_BLIT {
            self.end_encoder();
            let commands = self.commands();
            self.encoder = Mtl::retain(msg!(commands, "blitCommandEncoder"));
            count(COUNT_BLIT);
            self.broke(Broke::Blit);
            self.kind = ENC_BLIT;
        }
        self.encoder.as_ref().map_or(null_mut(), Mtl::id)
    }

    unsafe fn compute(&mut self) -> Id {
        self.flush_clears();
        if self.kind != ENC_COMPUTE {
            self.end_encoder();
            let commands = self.commands();
            self.encoder = Mtl::retain(msg!(commands, "computeCommandEncoder"));
            count(COUNT_COMPUTE);
            self.broke(Broke::Compute);
            self.kind = ENC_COMPUTE;
            *self.bound = Bound::default();
        }
        self.encoder.as_ref().map_or(null_mut(), Mtl::id)
    }

    /// Runs clears that no render pass picked up.
    unsafe fn flush_clears(&mut self) {
        if self.clears.is_empty() {
            return;
        }
        let clears = std::mem::take(&mut self.clears);
        self.end_encoder();
        self.broke(Broke::Clear);
        for clear in &clears {
            // Used by this command buffer, which may be later than the one
            // the clear was asked in, so an upload waits for it.
            self.mark(&clear.view.resource);
            self.wrote(&clear.view.resource);
        }
        let spots: Vec<ClearSpot> = clears
            .iter()
            .map(|c| ClearSpot {
                size: [
                    c.target.width,
                    c.target.height,
                    c.target.samples,
                    c.target.layers,
                ],
                resource: Ref::ptr(&c.view.resource) as usize,
                bytes: c.color.map(|_| fmt_bytes_of_pixel(c.target.pixel) as u32),
            })
            .collect();
        // Each clear is of its own target, so they can run in any order.
        for group in clear_groups(&spots) {
            let first = &clears[group[0]].target;
            let mut key = PassKey {
                colors: [None; RT_SLOTS],
                depth: None,
                width: first.width,
                height: first.height,
            };
            let mut colors = key.colors.iter_mut();
            for &i in &group {
                let clear = &clears[i];
                match clear.color {
                    Some(_) => *colors.next().unwrap() = Some(clear.target),
                    None => key.depth = Some(clear.target),
                }
            }
            // It finds each attachment's clear by its target.
            self.begin_pass(key, &clears);
            self.end_encoder();
        }
    }

    /// Sends what's encoded every so many draws, so the GPU starts on a
    /// frame while the rest is encoded. Only before a draw that starts a
    /// pass, and before it sets anything aside: sending drops the scratch
    /// memory and buffers that a staged draw's steps share.
    unsafe fn flush_if_due(&mut self, state: &State) {
        if self.unsent_draws < flush_draws() || self.in_side || self.in_pass(state) {
            return;
        }
        // Clears waiting for a pass that draws into them can go on waiting.
        let later = std::mem::take(&mut self.clears);
        self.flush();
        self.clears = later;
    }

    /// The render encoder for what `state` draws into, starting a pass if
    /// it changed.
    unsafe fn render(&mut self, state: &State) -> Id {
        // Clears of other textures wait for a pass that draws into them,
        // so a draw that reads one runs them first, in a pass of their own.
        if self.in_pass(state) && !self.reads_cleared(state) {
            return self.encoder.as_ref().map_or(null_mut(), Mtl::id);
        }
        let key = pass_key(state);
        self.end_encoder();
        let targets: Vec<Target> = key
            .colors
            .iter()
            .flatten()
            .chain(key.depth.iter())
            .copied()
            .collect();
        // Clears of textures this pass neither draws into nor reads wait
        // for a pass that draws into them. The rest run first, in passes of
        // their own, and so do the pass's own clears of a resource that one
        // of them clears through another view, to keep their order.
        let outputs = state.rtvs.iter().chain([&state.dsv]).flatten();
        let outputs = outputs.map(|view| &*view.resource);
        let first: Vec<*const Resource> = self
            .clears
            .iter()
            .filter(|c| !targets.contains(&c.target))
            .map(|c| &*c.view.resource)
            .filter(|&r| outputs.clone().any(|output| ptr::eq(output, r)) || reads(state, r))
            .map(|r| r as *const Resource)
            .collect();
        let mut mine = Vec::new();
        let (mut now, mut later) = (Vec::new(), Vec::new());
        for clear in std::mem::take(&mut self.clears) {
            let r: *const Resource = &*clear.view.resource;
            if first.contains(&r) {
                now.push(clear);
            } else if targets.contains(&clear.target) {
                mine.push(clear);
            } else {
                later.push(clear);
            }
        }
        self.clears = now;
        self.flush_clears();
        self.clears = later;
        for view in state.rtvs.iter().flatten().chain(state.dsv.iter()) {
            self.mark(&view.resource);
            self.wrote(&view.resource);
        }
        if self.last_targets.as_ref() == Some(&key) {
            FRAME_AGAIN[0].fetch_add(1, Relaxed);
            for (i, counter) in FRAME_AGAIN[1..].iter().enumerate() {
                if self.broke & (1 << i) != 0 {
                    counter.fetch_add(1, Relaxed);
                }
            }
        }
        self.begin_pass(key.clone(), &mine);
        self.pass_views = Some(pass_views(state));
        self.last_targets = Some(key);
        self.broke = 0;
        self.encoder.as_ref().map_or(null_mut(), Mtl::id)
    }

    /// Whether the open pass is the one `state` draws into.
    fn in_pass(&mut self, state: &State) -> bool {
        if self.kind != ENC_RENDER || self.pass.is_none() {
            return false;
        }
        let views = state.rtvs.iter().chain([&state.dsv]);
        if let Some(known) = &self.pass_views
            && views.clone().zip(known).all(|(a, b)| a == b)
            && views.clone().any(Option::is_some)
        {
            return true;
        }
        let same = self.pass.as_ref() == Some(&pass_key(state));
        if same {
            self.pass_views = Some(pass_views(state));
        }
        same
    }

    /// Whether a draw reads a texture whose clear hasn't run yet.
    fn reads_cleared(&self, state: &State) -> bool {
        self.clears.iter().any(|c| reads(state, &c.view.resource))
    }

    unsafe fn begin_pass(&mut self, key: PassKey, clears: &[PendingClear]) {
        let commands = self.commands();
        let desc = msg!(class!("MTLRenderPassDescriptor"), "renderPassDescriptor");
        let colors = msg!(desc, "colorAttachments");
        let setup = |attachment: Id, target: &Target| {
            msg!(attachment, "setTexture:", target.texture as Id => Id; ());
            msg!(attachment, "setLevel:", target.level as usize => usize; ());
            msg!(attachment, "setSlice:", target.slice as usize => usize; ());
            msg!(attachment, "setDepthPlane:", target.plane as usize => usize; ());
            msg!(attachment, "setLoadAction:", MTL_LOAD => u64; ());
            msg!(attachment, "setStoreAction:", MTL_STORE => u64; ());
        };
        let mut layers = 1;
        for (i, target) in key.colors.iter().enumerate() {
            let Some(target) = target else { continue };
            let attachment = msg!(colors, "objectAtIndexedSubscript:", i => usize);
            setup(attachment, target);
            layers = layers.max(target.layers);
            if let Some(color) = clears
                .iter()
                .rev()
                .filter(|c| c.target == *target)
                .find_map(|c| c.color)
            {
                msg!(attachment, "setLoadAction:", MTL_CLEAR => u64; ());
                let color = MTLClearColor {
                    red: color[0] as f64,
                    green: color[1] as f64,
                    blue: color[2] as f64,
                    alpha: color[3] as f64,
                };
                msg!(attachment, "setClearColor:", color => MTLClearColor; ());
            }
        }
        if let Some(target) = &key.depth {
            let depth = msg!(desc, "depthAttachment");
            setup(depth, target);
            layers = layers.max(target.layers);
            if let Some(value) = clears
                .iter()
                .rev()
                .filter(|c| c.target == *target)
                .find_map(|c| c.depth)
            {
                msg!(depth, "setLoadAction:", MTL_CLEAR => u64; ());
                msg!(depth, "setClearDepth:", value as f64 => f64; ());
            }
            if has_stencil_pixel(target.pixel) {
                let stencil = msg!(desc, "stencilAttachment");
                setup(stencil, target);
                if let Some(value) = clears
                    .iter()
                    .rev()
                    .filter(|c| c.target == *target)
                    .find_map(|c| c.stencil)
                {
                    msg!(stencil, "setLoadAction:", MTL_CLEAR => u64; ());
                    msg!(stencil, "setClearStencil:", value as u32 => u32; ());
                }
            }
        }
        if layers > 1 {
            msg!(desc, "setRenderTargetArrayLength:", layers as usize => usize; ());
        }
        if key.colors.iter().all(Option::is_none) && key.depth.is_none() {
            msg!(desc, "setRenderTargetWidth:", key.width.max(1) as usize => usize; ());
            msg!(desc, "setRenderTargetHeight:", key.height.max(1) as usize => usize; ());
            msg!(desc, "setDefaultRasterSampleCount:", 1usize => usize; ());
        }
        msg!(desc, "setVisibilityResultBuffer:", self.gpu.visibility.id() => Id; ());
        self.encoder =
            Mtl::retain(msg!(commands, "renderCommandEncoderWithDescriptor:", desc => Id));
        count(COUNT_RENDER);
        self.kind = ENC_RENDER;
        self.pass = Some(key);
        *self.bound = Bound::default();
        if let Some(query) = self.occlusion.clone() {
            self.count_samples(&query);
        }
    }

    /// Starts counting samples for an occlusion query in the open pass.
    unsafe fn count_samples(&mut self, query: &Query) {
        let Some(encoder) = &self.encoder else { return };
        let Some(slot) = lock(&self.gpu.visibility_slots).take() else {
            log_once("d3d11: occlusion queries ran out of result slots");
            return;
        };
        *buffer_contents(self.gpu.visibility.id())
            .cast::<u64>()
            .add(slot as usize) = 0;
        lock(&query.state).slots.push(slot);
        msg!(encoder.id(), "setVisibilityResultMode:offset:", 2u64 => u64, slot as usize * 8 => usize; ());
    }

    unsafe fn set_buffer(
        &mut self,
        encoder: Id,
        stage: usize,
        buffer: Id,
        offset: usize,
        index: usize,
    ) {
        if index >= METAL_BUFFERS || self.bound.buffers[stage][index] == (buffer as usize, offset) {
            return;
        }
        self.bound.buffers[stage][index] = (buffer as usize, offset);
        match stage {
            0 => {
                msg!(encoder, "setVertexBuffer:offset:atIndex:", buffer => Id, offset => usize, index => usize; ())
            }
            1 => {
                msg!(encoder, "setFragmentBuffer:offset:atIndex:", buffer => Id, offset => usize, index => usize; ())
            }
            _ => {
                msg!(encoder, "setBuffer:offset:atIndex:", buffer => Id, offset => usize, index => usize; ())
            }
        }
    }

    unsafe fn set_texture(&mut self, encoder: Id, stage: usize, texture: Id, index: usize) {
        if index >= METAL_TEXTURES || self.bound.textures[stage][index] == texture as usize {
            return;
        }
        self.bound.textures[stage][index] = texture as usize;
        match stage {
            0 => msg!(encoder, "setVertexTexture:atIndex:", texture => Id, index => usize; ()),
            1 => msg!(encoder, "setFragmentTexture:atIndex:", texture => Id, index => usize; ()),
            _ => msg!(encoder, "setTexture:atIndex:", texture => Id, index => usize; ()),
        }
    }

    unsafe fn set_sampler(&mut self, encoder: Id, stage: usize, sampler: Id, index: usize) {
        if index >= 16 || self.bound.samplers[stage][index] == sampler as usize {
            return;
        }
        self.bound.samplers[stage][index] = sampler as usize;
        match stage {
            0 => msg!(encoder, "setVertexSamplerState:atIndex:", sampler => Id, index => usize; ()),
            1 => {
                msg!(encoder, "setFragmentSamplerState:atIndex:", sampler => Id, index => usize; ())
            }
            _ => msg!(encoder, "setSamplerState:atIndex:", sampler => Id, index => usize; ()),
        }
    }

    /// Sets a small buffer's bytes directly, as Metal allows up to 4 KB.
    unsafe fn set_bytes(&mut self, encoder: Id, stage: usize, bytes: &[u8], index: usize) {
        if index >= METAL_BUFFERS {
            return;
        }
        self.bound.buffers[stage][index] = (usize::MAX, 0);
        let (data, length) = (bytes.as_ptr().cast::<c_void>(), bytes.len());
        match stage {
            0 => {
                msg!(encoder, "setVertexBytes:length:atIndex:", data => *const c_void, length => usize, index => usize; ())
            }
            1 => {
                msg!(encoder, "setFragmentBytes:length:atIndex:", data => *const c_void, length => usize, index => usize; ())
            }
            _ => {
                msg!(encoder, "setBytes:length:atIndex:", data => *const c_void, length => usize, index => usize; ())
            }
        }
    }

    /// A constant buffer for slot `slot`, at least as long as the shader
    /// reads, since Metal doesn't stop reads past the end. A padded copy
    /// comes with it, to keep until it's bound.
    unsafe fn constant_buffer(
        &mut self,
        code: &Compiled,
        s: &StageState,
        slot: u32,
    ) -> Option<(Id, Option<Mtl>)> {
        let cb = s.cbs.get(slot as usize)?.as_ref()?;
        self.mark(cb);
        let buffer = cb.buffer()?;
        let needed = code
            .cb_sizes
            .get(slot as usize)
            .map_or(0, |&size| size as usize);
        // Its Metal buffer is as long as it, or 16 bytes if that's more.
        let length = (cb.desc.width as usize).max(16);
        if needed <= length {
            return Some((buffer, None));
        }
        log_once(
            "a constant buffer is smaller than its shader reads, so it gets zeros after its end",
        );
        let padded = self.gpu.new_buffer(needed)?;
        ptr::write_bytes(buffer_contents(padded.id()), 0, needed);
        ptr::copy_nonoverlapping(
            buffer_contents(buffer),
            buffer_contents(padded.id()),
            length,
        );
        Some((padded.id(), Some(padded)))
    }

    /// Binds what a shader reads: constant buffers, views and samplers.
    /// Buffers that pass vertices between stages are left to the caller.
    unsafe fn bind(
        &mut self,
        encoder: Id,
        stage: usize,
        code: &Compiled,
        s: &StageState,
        uavs: &[Option<Ref<View>>; UAV_SLOTS],
    ) {
        let uses = &code.uses;
        let zeros = self.gpu.zeros.id();
        let scanned = code.scanned;
        for &(index, kind) in &code.binds {
            let mut _padded = None;
            let (buffer, offset) = match kind {
                Some(Buffer::Resource(slot)) => {
                    match s.srvs.get(slot as usize).and_then(Option::as_ref) {
                        Some(view) => {
                            self.mark(&view.resource);
                            (view.resource.buffer().unwrap_or(zeros), view.first_byte)
                        }
                        None => (zeros, 0),
                    }
                }
                Some(Buffer::Uav(slot)) => match uavs.get(slot as usize).and_then(Option::as_ref) {
                    Some(view) => {
                        self.mark_written(&view.resource);
                        (view.resource.buffer().unwrap_or(zeros), view.first_byte)
                    }
                    // The sizes buffer says it's empty, so nothing is written.
                    None => (zeros, 0),
                },
                Some(Buffer::Counter(slot)) => {
                    let counter = uavs
                        .get(slot as usize)
                        .and_then(Option::as_ref)
                        .and_then(|view| view.counter());
                    (counter.unwrap_or(self.gpu.trash.id()), 0)
                }
                Some(Buffer::Sizes) => {
                    // Sizes of raw and structured buffers, and how many
                    // texels typed ones skip.
                    let entry = |kind: Buffer, view: &View| match code
                        .shader
                        .buffers
                        .iter()
                        .any(|(b, _)| *b == kind)
                    {
                        true => view.bytes as u32,
                        false => view.skip as u32,
                    };
                    let mut sizes = [0u32; 256];
                    for (slot, view) in s.srvs.iter().enumerate().take(128) {
                        if let Some(view) = view.as_ref().filter(|v| v.resource.is_buffer()) {
                            sizes[slot] = entry(Buffer::Resource(slot as u32), view);
                        }
                    }
                    for (slot, view) in uavs.iter().enumerate() {
                        if let Some(view) = view.as_ref().filter(|v| v.resource.is_buffer()) {
                            sizes[128 + slot] = entry(Buffer::Uav(slot as u32), view);
                        }
                    }
                    let bytes = std::slice::from_raw_parts(
                        sizes.as_ptr().cast::<u8>(),
                        size_of_val(&sizes),
                    );
                    self.set_bytes(encoder, stage, bytes, index as usize);
                    continue;
                }
                Some(_) => continue,
                None if (CONSTANT_BUFFERS..CONSTANT_BUFFERS + CB_SLOTS as u32).contains(&index) => {
                    match self.constant_buffer(code, s, index - CONSTANT_BUFFERS) {
                        Some((buffer, padded)) => {
                            _padded = padded;
                            (buffer, 0)
                        }
                        None if !scanned => continue,
                        None => (zeros, 0),
                    }
                }
                None if (VERTEX_BUFFERS..METAL_BUFFERS as u32).contains(&index) => continue,
                None => (zeros, 0),
            };
            self.set_buffer(encoder, stage, buffer, offset, index as usize);
        }
        let mut unscanned = Vec::new();
        if !scanned {
            let srvs = s
                .srvs
                .iter()
                .enumerate()
                .filter(|(_, v)| v.is_some())
                .map(|(i, _)| i as u32);
            let uav_slots = uavs
                .iter()
                .enumerate()
                .filter(|(_, v)| v.is_some())
                .map(|(i, _)| UAVS + i as u32);
            unscanned = srvs
                .chain(uav_slots)
                .map(|i| {
                    (
                        i,
                        TexKind {
                            ty: MTL_TEX_2D,
                            element: ELEMENT_FLOAT,
                        },
                    )
                })
                .collect();
        }
        let textures = if scanned { &uses.textures } else { &unscanned };
        for &(index, kind) in textures {
            let view = if index >= UAVS {
                uavs.get((index - UAVS) as usize)
            } else {
                s.srvs.get(index as usize)
            };
            let texture = view.and_then(Option::as_ref).and_then(|view| {
                if view.kind == VIEW_UAV {
                    self.mark_written(&view.resource);
                } else {
                    self.mark(&view.resource);
                }
                view.bind_texture()
            });
            let texture = match texture {
                Some(texture) => texture,
                None => self.gpu.dummy(kind),
            };
            self.set_texture(encoder, stage, texture, index as usize);
        }
        let samplers = if scanned {
            uses.samplers
        } else {
            (1 << SAMPLER_SLOTS) - 1
        };
        for index in bits(samplers) {
            let state = s.samplers.get(index as usize).and_then(Option::as_ref);
            let sampler = state.and_then(|s| s.sampler());
            if sampler.is_none() {
                if !scanned {
                    continue;
                }
                static TOLD: AtomicBool = AtomicBool::new(false);
                if !TOLD.swap(true, Relaxed) {
                    log_once(
                        "a shader samples with no sampler bound, so it gets Direct3D's default",
                    );
                }
            }
            let sampler = sampler.unwrap_or(self.gpu.default_sampler.id());
            self.set_sampler(encoder, stage, sampler, index as usize);
        }
    }

    /// The pipeline for a draw. `vs` is the shader whose function draws,
    /// as `mode` says, and `hs` the hull shader for tessellation.
    unsafe fn pipeline(
        &mut self,
        state: &State,
        mode: u8,
        vs: &Arc<Compiled>,
        hs: Option<&Arc<Compiled>>,
        ps: Option<&Arc<Compiled>>,
    ) -> Option<Arc<Pipe>> {
        let pass = self.pass.as_ref()?;
        let layout = state
            .layout
            .as_ref()
            .filter(|_| matches!(mode, PIPE_VERTEX | PIPE_TO_BUFFER));
        let mut strides = [0; VB_SLOTS];
        if let Some(layout) = layout {
            for slot in bits(layout.slots) {
                strides[slot as usize] = state.vbs[slot as usize].stride;
            }
        }
        let blend = state.blend.as_ref().map_or(&DEFAULT_BLEND, |b| b.blend());
        let blend_hash = match &state.blend {
            Some(b) => b.hash,
            None => {
                static DEFAULT: OnceLock<u64> = OnceLock::new();
                *DEFAULT.get_or_init(|| hash_of(DEFAULT_BLEND))
            }
        };
        let key = PipeKey {
            mode,
            vs: vs.key,
            hs: hs.map_or(0, |hs| hs.key),
            ps: ps.map_or(0, |ps| ps.key),
            layout: layout.map_or(0, |l| l.hash),
            strides,
            blend: blend_hash,
            colors: pass.colors.map(|c| c.map_or(0, |c| c.pixel)),
            depth: pass.depth.map_or(0, |d| d.pixel),
            samples: pass
                .colors
                .iter()
                .flatten()
                .chain(pass.depth.iter())
                .next()
                .map_or(1, |t| t.samples),
            topology_class: topology_class(state, mode, vs),
        };
        let overrides = OVERRIDES.load(Relaxed);
        if let Some((last, pipe, made)) = &self.last_pipe
            && *last == key
            && *made == overrides
        {
            return Some(pipe.clone());
        }
        if self.pipes_made != overrides {
            self.pipes.clear();
            self.pipes_made = overrides;
        }
        if let Some(pipe) = self.pipes.get(&key) {
            let pipe = pipe.clone();
            self.last_pipe = Some((key, pipe.clone(), overrides));
            return Some(pipe);
        }
        let slot = self.gpu.pipe_slot(&key);
        // Only the thread that tried counts a failure.
        let mut tried = false;
        let pipe = match slot.made.get() {
            Some(pipe) => pipe.clone(),
            // Waits if a background thread is making it.
            None => compile_wait(|| {
                slot.made
                    .get_or_init(|| {
                        tried = true;
                        let tessellation = hs.and_then(|hs| hs.shader.tessellation.as_ref());
                        let elements = layout.map(|l| &l.elements[..]);
                        let pipe =
                            make_pipeline(&self.gpu, &key, vs, tessellation, ps, elements, blend);
                        if pipe.is_some() {
                            note_pipeline(&key, elements, blend);
                        }
                        pipe.map(Arc::new)
                    })
                    .clone()
            }),
        };
        let Some(pipe) = pipe else {
            if tried {
                self.gpu.pipe_failed(&key, &slot);
            }
            return None;
        };
        self.pipes.insert(key.clone(), pipe.clone());
        self.last_pipe = Some((key, pipe.clone(), overrides));
        Some(pipe)
    }

    /// Sets the depth, stencil, rasterizer, viewport and scissor state.
    /// Returns false if nothing can be drawn.
    unsafe fn fixed_function(&mut self, encoder: Id, state: &State) -> bool {
        let Some((has_depth, pass_width, pass_height)) = self
            .pass
            .as_ref()
            .map(|p| (p.depth.is_some(), p.width, p.height))
        else {
            return false;
        };
        let read_only = state.dsv.as_ref().map_or(0, |d| d.read_only);
        // Without a depth buffer, Direct3D tests neither depth nor stencil.
        // Metal doesn't promise that, and Apple's GPUs may still test depth.
        let mut fixed = |which: usize, desc: &DepthStencilDesc| {
            let cached = &mut self.fixed_depth[which][read_only as usize & 3];
            if *cached == 0 {
                *cached = self.gpu.depth_state(desc, read_only) as usize;
            }
            *cached as Id
        };
        let depth_state = match (has_depth, &state.depth) {
            (false, _) => fixed(0, &NO_DEPTH),
            (true, Some(depth)) => {
                let cached = &depth.metal_depth[read_only as usize & 3];
                match cached.load(Relaxed) {
                    0 => {
                        let made = self.gpu.depth_state(depth.depth(), read_only);
                        cached.store(made as usize, Relaxed);
                        made
                    }
                    made => made as Id,
                }
            }
            (true, None) => fixed(1, &DEFAULT_DEPTH),
        };
        if self.bound.depth != depth_state as usize {
            self.bound.depth = depth_state as usize;
            msg!(encoder, "setDepthStencilState:", depth_state => Id; ());
        }
        if self.bound.stencil_ref != Some(state.stencil_ref) {
            self.bound.stencil_ref = Some(state.stencil_ref);
            msg!(encoder, "setStencilReferenceValue:", state.stencil_ref & 0xff => u32; ());
        }
        let raster = state
            .raster
            .as_ref()
            .map_or(&DEFAULT_RASTERIZER, |r| r.raster());
        let raster_key = [
            raster.CullMode,
            raster.FrontCounterClockwise as u32,
            raster.FillMode,
            raster.DepthBias as u32,
            raster.SlopeScaledDepthBias.to_bits(),
            raster.DepthBiasClamp.to_bits(),
            raster.DepthClipEnable as u32,
            0,
        ];
        if self.bound.raster != Some(raster_key) {
            self.bound.raster = Some(raster_key);
            let cull: u64 = match raster.CullMode {
                2 => 1,
                3 => 2,
                _ => 0,
            };
            msg!(encoder, "setCullMode:", cull => u64; ());
            msg!(encoder, "setFrontFacingWinding:", (raster.FrontCounterClockwise != 0) as u64 => u64; ());
            msg!(encoder, "setTriangleFillMode:", (raster.FillMode == 2) as u64 => u64; ());
            msg!(encoder, "setDepthBias:slopeScale:clamp:", raster.DepthBias as f32 => f32, raster.SlopeScaledDepthBias => f32, raster.DepthBiasClamp => f32; ());
            msg!(encoder, "setDepthClipMode:", (raster.DepthClipEnable == 0) as u64 => u64; ());
        }
        let viewport = match state.viewports.first() {
            Some(v) => MTLViewport {
                x: v.TopLeftX as f64,
                y: v.TopLeftY as f64,
                width: v.Width as f64,
                height: v.Height as f64,
                znear: v.MinDepth as f64,
                zfar: v.MaxDepth as f64,
            },
            None => MTLViewport {
                x: 0.0,
                y: 0.0,
                width: pass_width as f64,
                height: pass_height as f64,
                znear: 0.0,
                zfar: 1.0,
            },
        };
        if viewport.width <= 0.0 || viewport.height <= 0.0 {
            return false;
        }
        if self.bound.viewport != Some(viewport) {
            self.bound.viewport = Some(viewport);
            msg!(encoder, "setViewport:", viewport => MTLViewport; ());
        }
        let (width, height) = (pass_width as i64, pass_height as i64);
        let rect = if raster.ScissorEnable != 0 {
            let r = state.scissors.first().copied().unwrap_or_default();
            let left = (r.left as i64).clamp(0, width);
            let top = (r.top as i64).clamp(0, height);
            let right = (r.right as i64).clamp(left, width);
            let bottom = (r.bottom as i64).clamp(top, height);
            MTLScissorRect {
                x: left as usize,
                y: top as usize,
                width: (right - left) as usize,
                height: (bottom - top) as usize,
            }
        } else {
            MTLScissorRect {
                x: 0,
                y: 0,
                width: width as usize,
                height: height as usize,
            }
        };
        if rect.width == 0 || rect.height == 0 {
            return false;
        }
        if self.bound.scissor != Some(rect) {
            self.bound.scissor = Some(rect);
            msg!(encoder, "setScissorRect:", rect => MTLScissorRect; ());
        }
        if self.bound.blend_factor != Some(state.blend_factor) {
            self.bound.blend_factor = Some(state.blend_factor);
            let [r, g, b, a] = state.blend_factor;
            msg!(encoder, "setBlendColorRed:green:blue:alpha:", r => f32, g => f32, b => f32, a => f32; ());
        }
        true
    }

    unsafe fn draw(&mut self, state: &State, draw: Draw, indirect: Option<&Ref<Resource>>) {
        self.flush_if_due(state);
        FRAME_DRAWS.fetch_add(1, Relaxed);
        self.unsent_draws += 1;
        let Some(vs) = state.stages[VS].shader.as_ref().and_then(|s| s.code()) else {
            return;
        };
        // A stage the game set but Metal couldn't build draws nothing.
        let code = |stage: usize| -> Result<Option<&Arc<Compiled>>, ()> {
            match &state.stages[stage].shader {
                None => Ok(None),
                Some(shader) => shader.code().map(Some).ok_or(()),
            }
        };
        let (Ok(ps), Ok(gs), Ok(hs), Ok(ds)) = (code(PS), code(GS), code(HS), code(DS)) else {
            return;
        };
        if gs.is_some() || hs.is_some() || ds.is_some() {
            let draw = match draw {
                Draw::Indirect { offset, indexed } => {
                    match indirect.and_then(|args| self.read_indirect(args, offset, indexed)) {
                        Some(draw) => draw,
                        None => return,
                    }
                }
                draw => draw,
            };
            self.draw_staged(
                state,
                draw,
                vs,
                gs.cloned(),
                hs.cloned(),
                ds.cloned(),
                ps.cloned(),
            );
            // After, as the stages before the draw end the pass it was in.
            if self.dump.is_some() {
                self.dump_draw(state, &format!("staged {draw:?}"), &[VS, HS, DS, GS, PS]);
            }
            return;
        }
        let Some(primitive) = primitive(state.topology) else {
            if state.topology != 0 {
                log_once(&format!("Metal can't draw topology {}", state.topology));
            }
            return;
        };
        if draws_nothing(state, draw) {
            return;
        }
        let encoder = self.render(state);
        if encoder.is_null() {
            return;
        }
        let Some(pipe) = self.pipeline(state, PIPE_VERTEX, vs, None, ps) else {
            return;
        };
        if !self.fixed_function(encoder, state) {
            return;
        }
        self.set_pipeline(encoder, &pipe);
        self.bind_vertices(encoder, state, &pipe);
        let no_uavs: [Option<Ref<View>>; UAV_SLOTS] = nones();
        self.bind(encoder, 0, vs, &state.stages[VS], &no_uavs);
        if let Some(ps) = &ps {
            self.bind(encoder, 1, ps, &state.stages[PS], &state.ps_uavs);
        }
        if self.dump.is_some() {
            self.dump_draw(state, &format!("{draw:?}"), &[VS, PS]);
        }
        let index = |exec: &Exec| {
            let ib = state.ib.as_ref()?;
            exec.mark(ib);
            let (ty, size) = if state.ib_format == 42 {
                (1u64, 4usize)
            } else {
                (0, 2)
            };
            Some((ib.buffer()?, ty, size))
        };
        match draw {
            Draw::Plain {
                count,
                start,
                instances,
                first_instance,
            } => {
                if count == 0 || instances == 0 {
                    return;
                }
                msg!(encoder, "drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:",
                    primitive => u64, start as usize => usize, count as usize => usize, instances as usize => usize, first_instance as usize => usize; ());
            }
            Draw::Indexed {
                count,
                start,
                base,
                instances,
                first_instance,
            } => {
                let Some((buffer, ty, size)) = index(self) else {
                    return;
                };
                if count == 0 || instances == 0 {
                    return;
                }
                let offset = state.ib_offset as usize + start as usize * size;
                msg!(encoder, "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:",
                    primitive => u64, count as usize => usize, ty => u64, buffer => Id, offset => usize,
                    instances as usize => usize, base as isize => isize, first_instance as usize => usize; ());
            }
            Draw::Indirect { offset, indexed } => {
                let Some(args) = indirect else { return };
                self.mark(args);
                let Some(args) = args.buffer() else { return };
                if indexed {
                    let Some((buffer, ty, _)) = index(self) else {
                        return;
                    };
                    msg!(encoder, "drawIndexedPrimitives:indexType:indexBuffer:indexBufferOffset:indirectBuffer:indirectBufferOffset:",
                        primitive => u64, ty => u64, buffer => Id, state.ib_offset as usize => usize, args => Id, offset as usize => usize; ());
                } else {
                    msg!(encoder, "drawPrimitives:indirectBuffer:indirectBufferOffset:",
                        primitive => u64, args => Id, offset as usize => usize; ());
                }
            }
        }
    }

    unsafe fn set_counter(&mut self, view: &View, count: u32) {
        let Some(counter) = view.counter() else {
            return;
        };
        let Some(value) = self.upload_bytes(&count.to_le_bytes()) else {
            return;
        };
        let blit = self.blit();
        msg!(blit, "copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:",
            value.buffer => Id, value.offset => usize, counter => Id, 0usize => usize, 4usize => usize; ());
    }

    unsafe fn set_pipeline(&mut self, encoder: Id, pipe: &Pipe) {
        if self.bound.pipeline != pipe.state.id() as usize {
            self.bound.pipeline = pipe.state.id() as usize;
            msg!(encoder, "setRenderPipelineState:", pipe.state.id() => Id; ());
        }
    }

    /// Binds the vertex buffers a pipeline reads.
    unsafe fn bind_vertices(&mut self, encoder: Id, state: &State, pipe: &Pipe) {
        let zeros = self.gpu.zeros.id();
        if let Some(index) = pipe.zeros {
            self.set_buffer(encoder, 0, zeros, 0, index);
        }
        for slot in bits(pipe.slots) {
            let vb = &state.vbs[slot as usize];
            let (buffer, offset) = match &vb.buffer {
                Some(buffer) => {
                    self.mark(buffer);
                    (buffer.buffer().unwrap_or(zeros), vb.offset as usize)
                }
                None => (zeros, 0),
            };
            let index = pipe.vertex_buffers[slot as usize] as usize;
            self.set_buffer(encoder, 0, buffer, offset, index);
        }
    }

    /// Reads an indirect draw's arguments, for the stages Metal draws in
    /// steps, which need them on the CPU. Waits if the GPU may be writing
    /// them.
    unsafe fn read_indirect(
        &mut self,
        args: &Resource,
        offset: u32,
        indexed: bool,
    ) -> Option<Draw> {
        let Kind::Buffer(memory) = &args.kind else {
            return None;
        };
        let size = if indexed { 20 } else { 16 };
        if offset as usize + size > args.desc.width as usize {
            return None;
        }
        self.wait_for(args, true);
        let data = lock(memory).data.add(offset as usize).cast::<u32>();
        let word = |i: usize| ptr::read_unaligned(data.add(i));
        Some(if indexed {
            Draw::Indexed {
                count: word(0),
                instances: word(1),
                start: word(2),
                base: word(3) as i32,
                first_instance: word(4),
            }
        } else {
            Draw::Plain {
                count: word(0),
                instances: word(1),
                start: word(2),
                first_instance: word(3),
            }
        })
    }

    /// Draws through hull and domain shaders, or a geometry shader, which
    /// Metal lacks. As the top of shaders.rs explains, the vertex shader
    /// writes its vertices to a buffer, a compute kernel runs the hull or
    /// geometry shader on them, and then Metal draws what that made.
    unsafe fn draw_staged(
        &mut self,
        state: &State,
        draw: Draw,
        vs: &Arc<Compiled>,
        gs: Option<Arc<Compiled>>,
        hs: Option<Arc<Compiled>>,
        ds: Option<Arc<Compiled>>,
        ps: Option<Arc<Compiled>>,
    ) {
        let (count, start, base, instances, first_instance, indexed) = match draw {
            Draw::Plain {
                count,
                start,
                instances,
                first_instance,
            } => (count, start, 0, instances, first_instance, false),
            Draw::Indexed {
                count,
                start,
                base,
                instances,
                first_instance,
            } => (count, start, base, instances, first_instance, true),
            Draw::Indirect { .. } => return,
        };
        if count == 0 || instances == 0 {
            return;
        }
        self::count(COUNT_STAGED);
        let tessellate = hs.is_some() || ds.is_some();
        let (Some(hs), Some(ds)) = (hs, ds) else {
            if tessellate {
                log_once(
                    "a draw has a hull shader without a domain shader, or the other way, so it's skipped",
                );
                return;
            }
            let Some(gs) = gs else { return };
            return self.draw_geometry(
                state,
                (count, start, base, instances, first_instance, indexed),
                vs,
                &gs,
                ps,
            );
        };
        if gs.is_some() {
            log_once("Metal can't run a geometry shader after tessellation, so it's left out");
        }
        let Some(tess) = hs.shader.tessellation else {
            return;
        };
        // Patch lists are topologies 33 to 64, for 1 to 32 control points.
        let points = state.topology.wrapping_sub(32);
        if !(1..=32).contains(&points) {
            log_once(&format!(
                "a draw with a hull shader has topology {}, not a patch list",
                state.topology
            ));
            return;
        }
        let patches = count / points;
        if patches == 0 {
            return;
        }
        let early = self.can_go_early(state, HS);
        let staged = self.on_side(early, SIDE_VERTICES, |ex| {
            ex.run_vertices(
                state,
                (count, start, base, instances, first_instance, indexed),
                vs,
            )
        });
        let Some(staged) = staged else {
            return;
        };
        let output_points = tess.output_points.max(1);
        let total = patches as usize * instances as usize;
        let factor_size = if tess.domain == 2 { 8 } else { 12 };
        let (Some(control), Some(constants), Some(factors)) = (
            self.scratch(
                total * output_points as usize * hs.shader.output_registers.max(1) as usize * 16,
            ),
            self.scratch(total * tess.patch_registers.max(1) as usize * 16),
            self.scratch(total * factor_size),
        ) else {
            return;
        };
        let mut params = staged.params;
        params.count = patches;
        params.patch_stride = tess.patch_registers;
        let buffers = [
            (Buffer::StageIn, staged.vertices),
            (Buffer::StageOut, control),
            (Buffer::Patches, constants),
            (Buffer::TessFactors, factors),
        ];
        let ran = self.on_side(early, SIDE_KERNELS, |ex| {
            ex.run_kernel(
                state,
                HS,
                &hs,
                &params,
                staged.indices,
                &buffers,
                [patches, instances],
            )
        });
        if !ran {
            return;
        }
        let encoder = self.render(state);
        if encoder.is_null() {
            return;
        }
        let Some(pipe) = self.pipeline(state, PIPE_DOMAIN, &ds, Some(&hs), ps.as_ref()) else {
            return;
        };
        if !self.fixed_function(encoder, state) {
            return;
        }
        self.set_pipeline(encoder, &pipe);
        let no_uavs: [Option<Ref<View>>; UAV_SLOTS] = nones();
        self.bind(encoder, 0, &ds, &state.stages[DS], &no_uavs);
        if let Some(ps) = &ps {
            self.bind(encoder, 1, ps, &state.stages[PS], &state.ps_uavs);
        }
        params.input_stride = hs.shader.output_registers;
        self.set_stage_buffers(
            encoder,
            0,
            &ds,
            &params,
            None,
            &[(Buffer::StageIn, control), (Buffer::Patches, constants)],
        );
        msg!(encoder, "setTessellationFactorBuffer:offset:instanceStride:",
            factors.0 => Id, factors.1 => usize, patches as usize * factor_size => usize; ());
        msg!(encoder, "drawPatches:patchStart:patchCount:patchIndexBuffer:patchIndexBufferOffset:instanceCount:baseInstance:",
            output_points as usize => usize, 0usize => usize, patches as usize => usize, null_mut::<c_void>() => Id, 0usize => usize,
            instances as usize => usize, 0usize => usize; ());
    }

    /// Runs a geometry shader's kernel, then draws what it wrote.
    unsafe fn draw_geometry(
        &mut self,
        state: &State,
        draw: (u32, u32, i32, u32, u32, bool),
        vs: &Arc<Compiled>,
        gs: &Arc<Compiled>,
        ps: Option<Arc<Compiled>>,
    ) {
        let Some(geometry) = gs.shader.geometry else {
            return;
        };
        let count = draw.0;
        // Direct3D's topologies: lists and strips of points, lines and
        // triangles, then the same with adjacency.
        let (primitives, strip) = match state.topology {
            1 => (count, false),
            2 => (count / 2, false),
            3 => (count.saturating_sub(1), true),
            4 => (count / 3, false),
            5 => (count.saturating_sub(2), true),
            10 => (count / 4, false),
            11 => (count.saturating_sub(3), true),
            12 => (count / 6, false),
            other => {
                log_once(&format!(
                    "geometry shaders can't draw topology {other} yet, so those draws are skipped"
                ));
                return;
            }
        };
        let instances = draw.3;
        let threads = primitives as usize * instances as usize * geometry.instances.max(1) as usize;
        if threads == 0 {
            return;
        }
        let early = self.can_go_early(state, GS);
        let staged = self.on_side(early, SIDE_VERTICES, |ex| ex.run_vertices(state, draw, vs));
        let Some(staged) = staged else {
            return;
        };
        let vertices = threads * geometry.vertices.max(1) as usize;
        let (Some(out), Some(counts)) = (
            self.scratch(vertices * gs.shader.output_registers.max(1) as usize * 16),
            self.scratch(threads * 4),
        ) else {
            return;
        };
        let mut params = staged.params;
        params.count = primitives;
        params.strip = strip as u32;
        let buffers = [
            (Buffer::StageIn, staged.vertices),
            (Buffer::StageOut, out),
            (Buffer::Counts, counts),
        ];
        let grid = [primitives, instances * geometry.instances.max(1)];
        let ran = self.on_side(early, SIDE_KERNELS, |ex| {
            ex.run_kernel(state, GS, gs, &params, staged.indices, &buffers, grid)
        });
        if !ran {
            return;
        }
        let Some(primitive) = (match geometry.output_primitive {
            1 => Some(0u64),
            2 => Some(1),
            3 => Some(3),
            _ => None,
        }) else {
            return;
        };
        let encoder = self.render(state);
        if encoder.is_null() {
            return;
        }
        let Some(pipe) = self.pipeline(state, PIPE_GEOMETRY, gs, None, ps.as_ref()) else {
            return;
        };
        if !self.fixed_function(encoder, state) {
            return;
        }
        self.set_pipeline(encoder, &pipe);
        if let Some(ps) = &ps {
            self.bind(encoder, 1, ps, &state.stages[PS], &state.ps_uavs);
        }
        for (kind, (buffer, offset)) in [(Buffer::StageOut, out), (Buffer::Counts, counts)] {
            if let Some(at) = slot_of(gs, kind) {
                self.set_buffer(encoder, 0, buffer, offset, at);
            }
        }
        msg!(encoder, "drawPrimitives:vertexStart:vertexCount:",
            primitive => u64, 0usize => usize, vertices => usize; ());
    }

    /// Runs `work` on side command buffer `i` if `side`, otherwise as usual.
    unsafe fn on_side<R>(&mut self, side: bool, i: usize, work: impl FnOnce(&mut Self) -> R) -> R {
        if !side {
            return work(self);
        }
        self.swap_side(i);
        let result = work(self);
        self.swap_side(i);
        result
    }

    /// Runs the vertex shader's `buffer_entry`, which writes each vertex to
    /// a buffer instead of drawing it.
    unsafe fn run_vertices(
        &mut self,
        state: &State,
        draw: (u32, u32, i32, u32, u32, bool),
        vs: &Arc<Compiled>,
    ) -> Option<Staged> {
        let (count, start, base, instances, first_instance, indexed) = draw;
        if vs.extra.is_none() {
            log_once(
                "a vertex shader can't write its vertices to a buffer, so its draw is skipped",
            );
            return None;
        }
        let ib = match indexed {
            true => {
                let ib = state.ib.as_ref()?;
                // The indices are read below, so writes the GPU hasn't done
                // yet must finish first. Draws that only read them don't.
                self.wait(ib.written.load(Relaxed));
                self.mark(ib);
                let size = if state.ib_format == 42 { 4usize } else { 2 };
                Some((ib.buffer()?, size))
            }
            false => None,
        };
        // How many vertices each instance has: in an indexed draw, enough
        // for the highest index it uses.
        let vertices = match ib {
            None => start as usize + count as usize,
            Some((buffer, size)) => {
                let length = msg!(buffer, "length"; usize);
                let first = state.ib_offset as usize + start as usize * size;
                let last = (first + count as usize * size).min(length);
                let bytes = std::slice::from_raw_parts(
                    buffer_contents(buffer).add(first.min(last)),
                    last - first.min(last),
                );
                let highest = match size {
                    4 => bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                        .max(),
                    _ => bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| u16::from_le_bytes([b[0], b[1]]) as u32)
                        .max(),
                };
                (highest.unwrap_or(0) as i64 + base as i64 + 1).max(1) as usize
            }
        };
        let registers = vs.shader.output_registers.max(1) as usize;
        let out = self.scratch(vertices * instances as usize * registers * 16)?;
        let params = StageParams {
            input_stride: vs.shader.output_registers,
            index_size: ib.map_or(0, |(_, size)| size as u32),
            first: start,
            base_vertex: base,
            count: 0,
            vertices: vertices as u32,
            instances,
            patch_stride: 0,
            strip: 0,
        };
        // A render pass without attachments, as nothing is drawn. Draws
        // like this one after another share it.
        let key = PassKey {
            colors: [None; RT_SLOTS],
            depth: None,
            width: 1,
            height: 1,
        };
        if self.kind != ENC_RENDER || self.pass.as_ref() != Some(&key) {
            self.flush_clears();
            self.end_encoder();
            self.broke(Broke::Other);
            self.begin_pass(key, &[]);
        }
        let encoder = self.encoder.as_ref().map_or(null_mut(), Mtl::id);
        if encoder.is_null() {
            return None;
        }
        let pipe = self.pipeline(state, PIPE_TO_BUFFER, vs, None, None)?;
        self.set_pipeline(encoder, &pipe);
        self.bind_vertices(encoder, state, &pipe);
        let no_uavs: [Option<Ref<View>>; UAV_SLOTS] = nones();
        self.bind(encoder, 0, vs, &state.stages[VS], &no_uavs);
        self.set_stage_buffers(encoder, 0, vs, &params, None, &[(Buffer::StageOut, out)]);
        match ib {
            Some((buffer, size)) => {
                let ty = if size == 4 { 1u64 } else { 0 };
                let offset = state.ib_offset as usize + start as usize * size;
                msg!(encoder, "drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:",
                    0u64 => u64, count as usize => usize, ty => u64, buffer => Id, offset => usize,
                    instances as usize => usize, base as isize => isize, first_instance as usize => usize; ());
            }
            None => {
                msg!(encoder, "drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:",
                    0u64 => u64, start as usize => usize, count as usize => usize, instances as usize => usize, first_instance as usize => usize; ());
            }
        }
        let indices = ib.map(|(buffer, _)| (buffer, state.ib_offset as usize));
        Some(Staged {
            vertices: out,
            params,
            indices,
        })
    }

    /// Binds a shader's [`StageParams`] and the buffers it passes vertices in.
    unsafe fn set_stage_buffers(
        &mut self,
        encoder: Id,
        stage: usize,
        code: &Compiled,
        params: &StageParams,
        indices: Option<(Id, usize)>,
        buffers: &[(Buffer, (Id, usize))],
    ) {
        if let Some(at) = slot_of(code, Buffer::Params) {
            let bytes = std::slice::from_raw_parts(
                (params as *const StageParams).cast::<u8>(),
                size_of::<StageParams>(),
            );
            self.set_bytes(encoder, stage, bytes, at);
        }
        if let Some(at) = slot_of(code, Buffer::Indices) {
            let (buffer, offset) = indices.unwrap_or((self.gpu.zeros.id(), 0));
            self.set_buffer(encoder, stage, buffer, offset, at);
        }
        for &(kind, (buffer, offset)) in buffers {
            if let Some(at) = slot_of(code, kind) {
                self.set_buffer(encoder, stage, buffer, offset, at);
            }
        }
    }

    /// Runs a hull or geometry shader's kernel over a grid of primitives by
    /// instances. Returns false if it can't.
    unsafe fn run_kernel(
        &mut self,
        state: &State,
        stage: usize,
        code: &Arc<Compiled>,
        params: &StageParams,
        indices: Option<(Id, usize)>,
        buffers: &[(Buffer, (Id, usize))],
        grid: [u32; 2],
    ) -> bool {
        let Some(pipeline) = compute_pipeline(&self.gpu, code) else {
            return false;
        };
        let encoder = self.compute();
        if self.bound.pipeline != pipeline as usize {
            self.bound.pipeline = pipeline as usize;
            msg!(encoder, "setComputePipelineState:", pipeline => Id; ());
        }
        let no_uavs: [Option<Ref<View>>; UAV_SLOTS] = nones();
        self.bind(encoder, 2, code, &state.stages[stage], &no_uavs);
        self.set_stage_buffers(encoder, 2, code, params, indices, buffers);
        let most = msg!(pipeline, "maxTotalThreadsPerThreadgroup"; usize).clamp(1, 64);
        let threads = MTLSize {
            width: most,
            height: 1,
            depth: 1,
        };
        let grid = MTLSize {
            width: grid[0] as usize,
            height: grid[1] as usize,
            depth: 1,
        };
        msg!(encoder, "dispatchThreads:threadsPerThreadgroup:", grid => MTLSize, threads => MTLSize; ());
        true
    }

    unsafe fn dispatch(
        &mut self,
        state: &State,
        groups: [u32; 3],
        indirect: Option<(&Ref<Resource>, u32)>,
    ) {
        FRAME_DRAWS.fetch_add(1, Relaxed);
        let Some(cs) = state.stages[CS].shader.as_ref().and_then(|s| s.code()) else {
            return;
        };
        let Some(pipeline) = compute_pipeline(&self.gpu, cs) else {
            return;
        };
        // A frame dump notes the group counts an indirect dispatch reads,
        // which waits for the GPU, so before the encoder.
        let what = match indirect {
            _ if self.dump.is_none() => None,
            Some((args, offset)) => Some(format!(
                "dispatch indirect {:?}",
                self.read_dispatch(args, offset)
            )),
            None => Some(format!("dispatch {groups:?}")),
        };
        let encoder = self.compute();
        if self.bound.pipeline != pipeline as usize {
            self.bound.pipeline = pipeline as usize;
            msg!(encoder, "setComputePipelineState:", pipeline => Id; ());
        }
        self.bind(encoder, 2, cs, &state.stages[CS], &state.stages[CS].uavs);
        if let Some(what) = what {
            self.dump_draw(state, &what, &[CS]);
        }
        let [x, y, z] = cs.shader.threads;
        let threads = MTLSize {
            width: x.max(1) as usize,
            height: y.max(1) as usize,
            depth: z.max(1) as usize,
        };
        match indirect {
            Some((args, offset)) => {
                self.mark(args);
                let Some(args) = args.buffer() else { return };
                msg!(encoder, "dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:",
                    args => Id, offset as usize => usize, threads => MTLSize; ());
            }
            None => {
                if groups.contains(&0) {
                    return;
                }
                let groups = MTLSize {
                    width: groups[0] as usize,
                    height: groups[1] as usize,
                    depth: groups[2] as usize,
                };
                msg!(encoder, "dispatchThreadgroups:threadsPerThreadgroup:", groups => MTLSize, threads => MTLSize; ());
            }
        }
    }
}

/// What a vertex shader wrote for a hull or geometry shader.
struct Staged {
    vertices: (Id, usize),
    params: StageParams,
    /// The draw's index buffer and where its indices start.
    indices: Option<(Id, usize)>,
}

/// The Metal buffer slot a shader uses for `kind`.
fn slot_of(code: &Compiled, kind: Buffer) -> Option<usize> {
    code.shader
        .buffers
        .iter()
        .find(|(b, _)| *b == kind)
        .map(|(_, at)| *at as usize)
}

unsafe fn make_pipeline(
    gpu: &Gpu,
    key: &PipeKey,
    vs: &Compiled,
    tessellation: Option<&Tessellation>,
    ps: Option<&Arc<Compiled>>,
    layout: Option<&[Element]>,
    blend: &BlendDesc,
) -> Option<Pipe> {
    autoreleasepool(|| {
        let function = match key.mode {
            PIPE_TO_BUFFER | PIPE_GEOMETRY => vs.extra.as_ref()?,
            _ => &vs.function,
        };
        let desc = msg!(msg!(class!("MTLRenderPipelineDescriptor"), "alloc"), "init");
        msg!(desc, "setVertexFunction:", function.id() => Id; ());
        if let Some(ps) = ps.filter(|_| key.mode != PIPE_TO_BUFFER) {
            msg!(desc, "setFragmentFunction:", ps.function.id() => Id; ());
        }
        let mut zeros = None;
        let mut used_slots = 0u32;
        let mut vertex_buffers = [0u8; VB_SLOTS];
        if matches!(key.mode, PIPE_VERTEX | PIPE_TO_BUFFER) {
            // Vertex buffers go below the shader's own buffers, and the
            // buffer of zeros in the first free slot after them. A shader
            // with many buffers leaves fewer slots, so then vertex buffers
            // go wherever the shader leaves room, which may be below.
            let mut taken: u32 = vs
                .shader
                .buffers
                .iter()
                .fold(vs.uses.buffers | ((1 << CB_SLOTS) - 1), |taken, (_, at)| {
                    taken | 1 << at
                });
            // Each attribute the function reads, with the layout's element
            // for it. Direct3D matches them by semantic, even ones named like
            // system values, such as an "SV_Position" that isn't one.
            let elements = layout.unwrap_or(&[]);
            let reads: Vec<(u32, u8, Option<&Element>)> = vs
                .uses
                .attributes
                .iter()
                .map(|&(register, kind)| {
                    let element = vs
                        .shader
                        .inputs
                        .iter()
                        .filter(|input| input.register == register)
                        .find_map(|input| {
                            elements.iter().find(|e| {
                                e.semantic.eq_ignore_ascii_case(&input.semantic)
                                    && e.index == input.index
                                    && vertex_format(e.format) != 0
                            })
                        });
                    (register, kind, element)
                })
                .collect();
            for e in reads.iter().filter_map(|(_, _, e)| *e) {
                used_slots |= 1 << e.slot;
            }
            for slot in bits(used_slots) {
                let usual = VERTEX_BUFFERS + slot;
                let at = if usual < METAL_BUFFERS as u32 && taken & 1 << usual == 0 {
                    Some(usual)
                } else {
                    (CB_SLOTS as u32..METAL_BUFFERS as u32).find(|at| taken & 1 << at == 0)
                };
                let Some(at) = at else {
                    log_once(
                        "a draw has more vertex buffers than Metal has slots left, so it's skipped",
                    );
                    msg!(desc, "release"; ());
                    return None;
                };
                taken |= 1 << at;
                vertex_buffers[slot as usize] = at as u8;
            }
            let free = (CB_SLOTS as u32..METAL_BUFFERS as u32).find(|at| taken & 1 << at == 0);
            let vertex = msg!(class!("MTLVertexDescriptor"), "vertexDescriptor");
            let attributes = msg!(vertex, "attributes");
            let layouts = msg!(vertex, "layouts");
            let mut done_slots = 0u32;
            for &(register, kind, element) in &reads {
                let attribute =
                    msg!(attributes, "objectAtIndexedSubscript:", register as usize => usize);
                match element {
                    Some(e) => {
                        msg!(attribute, "setFormat:", vertex_format(e.format) => u64; ());
                        msg!(attribute, "setOffset:", e.offset as usize => usize; ());
                        let index = vertex_buffers[e.slot as usize] as usize;
                        msg!(attribute, "setBufferIndex:", index => usize; ());
                        if done_slots & (1 << e.slot) == 0 {
                            done_slots |= 1 << e.slot;
                            let l = msg!(layouts, "objectAtIndexedSubscript:", index => usize);
                            let stride = key.strides[e.slot as usize];
                            let (step, rate) = match (e.per_instance, e.step) {
                                (true, 0) => (MTL_STEP_CONSTANT, 0),
                                (true, rate) => (MTL_STEP_INSTANCE, rate),
                                (false, _) if stride == 0 => (MTL_STEP_CONSTANT, 0),
                                (false, _) => (MTL_STEP_VERTEX, 1),
                            };
                            // Metal needs a stride that holds the slot's inputs.
                            let stride = if stride == 0 {
                                let end = elements
                                    .iter()
                                    .filter(|o| o.slot == e.slot)
                                    .map(|o| o.offset + fmt(o.format).bytes)
                                    .max()
                                    .unwrap_or(16);
                                end.next_multiple_of(4).max(4)
                            } else {
                                stride
                            };
                            msg!(l, "setStride:", stride as usize => usize; ());
                            msg!(l, "setStepFunction:", step => u64; ());
                            msg!(l, "setStepRate:", rate as usize => usize; ());
                        }
                    }
                    None => {
                        // Direct3D reads zeros for inputs the layout lacks.
                        let Some(free) = free else {
                            log_once(
                                "a vertex shader has no buffer slot left for zeros, so its draw is skipped",
                            );
                            msg!(desc, "release"; ());
                            return None;
                        };
                        // Metal reads ints only from int formats.
                        let format = match kind {
                            ELEMENT_UINT => MTL_VERTEX_UINT4,
                            ELEMENT_SINT => MTL_VERTEX_INT4,
                            _ => MTL_VERTEX_FLOAT4,
                        };
                        msg!(attribute, "setFormat:", format => u64; ());
                        msg!(attribute, "setOffset:", 0usize => usize; ());
                        msg!(attribute, "setBufferIndex:", free as usize => usize; ());
                        zeros = Some(free as usize);
                    }
                }
            }
            if let Some(free) = zeros {
                let l = msg!(layouts, "objectAtIndexedSubscript:", free => usize);
                msg!(l, "setStride:", 16usize => usize; ());
                msg!(l, "setStepFunction:", MTL_STEP_CONSTANT => u64; ());
                msg!(l, "setStepRate:", 0usize => usize; ());
            }
            msg!(desc, "setVertexDescriptor:", vertex => Id; ());
        }
        if key.mode == PIPE_TO_BUFFER {
            msg!(desc, "setRasterizationEnabled:", false => bool; ());
        }
        if key.topology_class != 0 {
            let class = key.topology_class as u64;
            msg!(desc, "setInputPrimitiveTopology:", class => u64; ());
        }
        if let Some(t) = tessellation.filter(|_| key.mode == PIPE_DOMAIN) {
            // Direct3D numbers partitioning integer, pow2, fractional odd,
            // fractional even, and Metal pow2, integer, odd, even.
            let partition = match t.partitioning {
                2 => 0u64,
                3 => 2,
                4 => 3,
                _ => 1,
            };
            // Metal wants a power of two for pow2 and an even number for the
            // others, even fractional odd, which then stops one below it.
            // Not clamp, which keeps a NaN factor instead of choosing 1.
            #[allow(clippy::manual_clamp)]
            let most = t.max_factor.max(1.0).min(64.0).ceil() as u32;
            let most = match partition {
                0 => most.next_power_of_two(),
                _ => most.next_multiple_of(2),
            };
            msg!(desc, "setTessellationPartitionMode:", partition => u64; ());
            msg!(desc, "setMaxTessellationFactor:", most as usize => usize; ());
            msg!(desc, "setTessellationFactorFormat:", 0u64 => u64; ());
            msg!(desc, "setTessellationControlPointIndexType:", 0u64 => u64; ());
            msg!(desc, "setTessellationFactorStepFunction:", 3u64 => u64; ());
            // Metal's patch coordinates wind the other way from Direct3D's:
            // a clockwise patch whose domain shader weighs its control points
            // by them comes out counterclockwise, so the order is swapped.
            let winding = (t.output_primitive != 4) as u64;
            msg!(desc, "setTessellationOutputWindingOrder:", winding => u64; ());
        }
        let colors = msg!(desc, "colorAttachments");
        let factor = |f: u32| -> u64 {
            match f {
                1 => 0,
                2 => 1,
                3 => 2,
                4 => 3,
                5 => 4,
                6 => 5,
                7 => 8,
                8 => 9,
                9 => 6,
                10 => 7,
                11 => 10,
                14 => 11,
                15 => 12,
                16 => 15,
                17 => 16,
                18 => 17,
                19 => 18,
                _ => 1,
            }
        };
        let op = |o: u32| (o.clamp(1, 5) - 1) as u64;
        for (i, &pixel) in key.colors.iter().enumerate() {
            if pixel == 0 {
                continue;
            }
            let attachment = msg!(colors, "objectAtIndexedSubscript:", i => usize);
            msg!(attachment, "setPixelFormat:", pixel => u64; ());
            let rt = blend.RenderTarget[i];
            if rt.BlendEnable != 0 && !is_int_pixel(pixel) {
                msg!(attachment, "setBlendingEnabled:", true => bool; ());
                msg!(attachment, "setSourceRGBBlendFactor:", factor(rt.SrcBlend) => u64; ());
                msg!(attachment, "setDestinationRGBBlendFactor:", factor(rt.DestBlend) => u64; ());
                msg!(attachment, "setRgbBlendOperation:", op(rt.BlendOp) => u64; ());
                msg!(attachment, "setSourceAlphaBlendFactor:", factor(rt.SrcBlendAlpha) => u64; ());
                msg!(attachment, "setDestinationAlphaBlendFactor:", factor(rt.DestBlendAlpha) => u64; ());
                msg!(attachment, "setAlphaBlendOperation:", op(rt.BlendOpAlpha) => u64; ());
            }
            let m = rt.RenderTargetWriteMask as u64;
            let mask = (m & 1) << 3 | (m & 2) << 1 | (m & 4) >> 1 | (m & 8) >> 3;
            msg!(attachment, "setWriteMask:", mask => u64; ());
        }
        if key.depth != 0 {
            msg!(desc, "setDepthAttachmentPixelFormat:", key.depth => u64; ());
            if has_stencil_pixel(key.depth) {
                msg!(desc, "setStencilAttachmentPixelFormat:", key.depth => u64; ());
            }
        }
        msg!(desc, "setRasterSampleCount:", key.samples.max(1) as usize => usize; ());
        msg!(desc, "setAlphaToCoverageEnabled:", blend.AlphaToCoverageEnable != 0 => bool; ());
        let mut error: Id = null_mut();
        let state = msg!(gpu.device, "newRenderPipelineStateWithDescriptor:error:", desc => Id, &mut error => *mut Id);
        msg!(desc, "release"; ());
        match Mtl::owned(state) {
            Some(state) => Some(Pipe {
                state,
                zeros,
                slots: used_slots,
                vertex_buffers,
            }),
            None => {
                crate::log!(
                    "d3d11: Metal can't make a pipeline: {}\nvertex shader:\n{}\npixel shader:\n{}",
                    error_text(error),
                    vs.shader.msl,
                    ps.map_or("(none)", |ps| &ps.shader.msl)
                );
                None
            }
        }
    })
}

unsafe fn compute_pipeline(gpu: &Gpu, cs: &Compiled) -> Option<Id> {
    let mut pipelines = lock(&gpu.compute_pipelines);
    let pipeline = pipelines.entry(cs.key).or_insert_with(|| compile_wait(|| {
        let mut error: Id = null_mut();
        let state = msg!(gpu.device, "newComputePipelineStateWithFunction:error:", cs.function.id() => Id, &mut error => *mut Id);
        if state.is_null() {
            crate::log!("d3d11: Metal can't make a compute pipeline: {}\n{}", autoreleasepool(|| error_text(error)), cs.shader.msl);
        }
        Mtl::owned(state)
    }));
    pipeline.as_ref().map(Mtl::id)
}

impl Exec {
    unsafe fn map(
        &mut self,
        r: &Resource,
        sub: u32,
        ty: u32,
        flags: u32,
    ) -> Result<MappedSubresource, i32> {
        let wait = flags & MAP_FLAG_DO_NOT_WAIT == 0;
        match &r.kind {
            Kind::Buffer(memory) => {
                let width = r.desc.width;
                match ty {
                    MAP_WRITE_DISCARD => self.discard(r),
                    MAP_WRITE_NO_OVERWRITE => {}
                    MAP_READ | MAP_WRITE | MAP_READ_WRITE => {
                        if !self.wait_for(r, wait) {
                            return Err(DXGI_ERROR_WAS_STILL_DRAWING);
                        }
                    }
                    _ => return Err(E_INVALIDARG),
                }
                let data = lock(memory).data;
                Ok(MappedSubresource {
                    pData: data.cast(),
                    RowPitch: width,
                    DepthPitch: width,
                })
            }
            Kind::Staging(staging) => {
                if staging.subs.get(sub as usize).is_none() {
                    return Err(E_INVALIDARG);
                }
                if !self.wait_for(r, wait) {
                    return Err(DXGI_ERROR_WAS_STILL_DRAWING);
                }
                staging_memory(r, sub)
            }
            Kind::Texture(texture) => {
                if r.desc.usage != USAGE_DYNAMIC || sub >= r.subresources() {
                    return Err(E_INVALIDARG);
                }
                let (_, _, width, height, depth) = r.sub(sub);
                let layout = sub_layout(r.fmt, width, height, depth);
                let mut memory = vec![0u8; layout.size()];
                let data = memory.as_mut_ptr();
                lock(&texture.mapped).insert(sub, (memory, layout));
                Ok(MappedSubresource {
                    pData: data.cast(),
                    RowPitch: layout.row as u32,
                    DepthPitch: layout.slice as u32,
                })
            }
        }
    }

    /// Uploads what the game wrote into a mapped dynamic texture.
    unsafe fn upload_mapped(&mut self, r: &Resource, sub: u32, memory: &[u8], layout: Sub) {
        let region = Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: layout.width,
            bottom: layout.height,
            back: layout.depth,
        };
        let blit = self.upload_blit(r);
        upload_texture(
            blit,
            &mut |size| self.upload(size),
            r,
            sub,
            region,
            memory.as_ptr(),
            layout.row,
            layout.slice,
        );
        self.mark(r);
    }

    /// Switches a dynamic buffer to the memory a Map with WRITE_DISCARD gave
    /// the game. The old memory is used again once the GPU is done with it.
    unsafe fn adopt(&mut self, r: &Resource, fresh: Mtl) {
        let Kind::Buffer(memory) = &r.kind else {
            return;
        };
        let mut m = lock(memory);
        m.data = buffer_contents(fresh.id());
        r.buffer_id.store(fresh.id(), Relaxed);
        let old = std::mem::replace(&mut m.current, fresh);
        m.spare.push_back((old, r.used.load(Relaxed)));
        r.used.store(0, Relaxed);
        r.written.store(0, Relaxed);
        r.main_written.store(0, Relaxed);
    }

    /// Gives a buffer new memory if the GPU may still read its old memory.
    unsafe fn discard(&mut self, r: &Resource) {
        let Kind::Buffer(memory) = &r.kind else {
            return;
        };
        let used = r.used.load(Relaxed);
        if self.done(used) {
            return;
        }
        let completed = self.gpu.completed.load(Relaxed);
        let mut m = lock(memory);
        let fresh = match m.spare.front() {
            Some((_, serial)) if *serial <= completed => m.spare.pop_front().unwrap().0,
            _ => match (self.gpu.reuse_buffer(r.desc.width as usize))
                .or_else(|| self.gpu.new_buffer(r.desc.width as usize))
            {
                Some(buffer) => buffer,
                None => return,
            },
        };
        // Not `game_data`: only the game's Map changes what it writes, and
        // it may already have newer memory than this replay.
        m.data = buffer_contents(fresh.id());
        r.buffer_id.store(fresh.id(), Relaxed);
        let old = std::mem::replace(&mut m.current, fresh);
        m.spare.push_back((old, used));
        r.used.store(0, Relaxed);
        // Nothing has written the new memory but the CPU.
        r.written.store(0, Relaxed);
        r.main_written.store(0, Relaxed);
    }

    /// Writes a deferred context's mapped memory into a resource.
    unsafe fn write_mapped(
        &mut self,
        r: &Resource,
        sub: u32,
        data: &[u8],
        discard: bool,
        row: usize,
        slice: usize,
    ) {
        match &r.kind {
            Kind::Buffer(memory) => {
                if discard {
                    self.discard(r);
                }
                let m = lock(memory);
                ptr::copy_nonoverlapping(
                    data.as_ptr(),
                    m.data,
                    data.len().min(r.desc.width as usize),
                );
            }
            _ => self.update(r, sub, None, data.as_ptr(), row, slice),
        }
    }

    unsafe fn update(
        &mut self,
        r: &Resource,
        sub: u32,
        region: Option<Box3>,
        data: *const u8,
        row: usize,
        slice: usize,
    ) {
        if data.is_null() {
            return;
        }
        match &r.kind {
            Kind::Buffer(memory) => {
                let size = r.desc.width as usize;
                let Some((start, end)) = buffer_range(region, size) else {
                    return;
                };
                let used = r.used.load(Relaxed);
                if self.done(used) {
                    ptr::copy_nonoverlapping(data, lock(memory).data.add(start), end - start);
                } else if !r.gpu_written.load(Relaxed) && size <= 1 << 20 {
                    // The CPU's copy is current, so copy it to new memory
                    // and change that, leaving the old memory to the GPU.
                    let old = lock(memory).data;
                    self.discard(r);
                    let m = lock(memory);
                    if m.data != old {
                        ptr::copy_nonoverlapping(old, m.data, size);
                    }
                    ptr::copy_nonoverlapping(data, m.data.add(start), end - start);
                } else {
                    let bytes = std::slice::from_raw_parts(data, end - start);
                    let Some(temporary) = self.upload_bytes(bytes) else {
                        return;
                    };
                    let target = lock(memory).current.id();
                    let blit = self.upload_blit(r);
                    msg!(blit, "copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:",
                        temporary.buffer => Id, temporary.offset => usize, target => Id, start => usize, end - start => usize; ());
                    // The CPU's copy is behind until the GPU runs this.
                    self.mark_uploaded(r);
                }
            }
            Kind::Texture(_) => {
                if sub >= r.subresources() {
                    return;
                }
                let size = r.sub_size(sub);
                let Some(region) = clip_box(region.unwrap_or(whole_box(size)), size) else {
                    return;
                };
                let blit = self.upload_blit(r);
                upload_texture(
                    blit,
                    &mut |size| self.upload(size),
                    r,
                    sub,
                    region,
                    data,
                    row,
                    slice,
                );
                self.mark(r);
            }
            Kind::Staging(staging) => {
                let Some(layout) = staging.subs.get(sub as usize).copied() else {
                    return;
                };
                let size = [layout.width, layout.height, layout.depth];
                let Some(b) = clip_box(region.unwrap_or(whole_box(size)), size) else {
                    return;
                };
                self.wait_for(r, true);
                let info = r.fmt;
                let to = staging.data.add(
                    layout.offset
                        + b.front as usize * layout.slice
                        + (b.top / info.block) as usize * layout.row
                        + (b.left / info.block) as usize * info.bytes as usize,
                );
                let row_bytes =
                    (b.right - b.left).div_ceil(info.block) as usize * info.bytes as usize;
                copy_rows(
                    data,
                    row,
                    slice,
                    to,
                    layout.row,
                    layout.slice,
                    row_bytes,
                    (b.bottom - b.top).div_ceil(info.block),
                    b.back - b.front,
                );
            }
        }
    }

    unsafe fn copy(
        &mut self,
        dst: &Resource,
        dst_sub: u32,
        at: [u32; 3],
        src: &Resource,
        src_sub: u32,
        region: Option<Box3>,
    ) {
        match (&dst.kind, &src.kind) {
            (Kind::Buffer(to), Kind::Buffer(from)) => {
                let Some((start, end)) = buffer_range(region, src.desc.width as usize) else {
                    return;
                };
                let length =
                    (end - start).min((dst.desc.width as usize).saturating_sub(at[0] as usize));
                if length == 0 {
                    return;
                }
                let (from, to) = (lock(from).current.id(), lock(to).current.id());
                let blit = self.blit();
                msg!(blit, "copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:",
                    from => Id, start => usize, to => Id, at[0] as usize => usize, length => usize; ());
                self.mark(src);
                self.mark_written(dst);
            }
            (Kind::Texture(to), Kind::Texture(from)) => {
                let Some((origin, size, src_mip, src_slice)) = copy_region(src, src_sub, region)
                else {
                    return;
                };
                if dst_sub >= dst.subresources() {
                    return;
                }
                let (dst_mip, dst_slice, ..) = dst.sub(dst_sub);
                if dst_mip >= to.levels || src_mip >= from.levels {
                    return;
                }
                let Some(size) = fit_copy(at, mtl_size(size), dst.sub_size(dst_sub)) else {
                    return;
                };
                let size = MTLSize {
                    width: size[0] as usize,
                    height: size[1] as usize,
                    depth: size[2] as usize,
                };
                let dst_origin = MTLOrigin {
                    x: at[0] as usize,
                    y: at[1] as usize,
                    z: at[2] as usize,
                };
                if has_stencil_pixel(from.pixel) && !is_depth_pixel(to.pixel) {
                    // Metal only blits between textures of one format, and
                    // a buffer gets the depths and stencils apart.
                    let place = (to.mtl.id(), dst_slice, dst_mip, dst_origin);
                    self.copy_depth_stencil(
                        from,
                        (src_slice, src_mip, origin, size),
                        place,
                        dst.fmt,
                    );
                } else if from.pixel == to.pixel
                    || is_depth_pixel(from.pixel) && is_depth_pixel(to.pixel)
                {
                    let blit = self.blit();
                    msg!(blit, "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                        from.mtl.id() => Id, src_slice as usize => usize, src_mip as usize => usize, origin => MTLOrigin, size => MTLSize,
                        to.mtl.id() => Id, dst_slice as usize => usize, dst_mip as usize => usize, dst_origin => MTLOrigin; ());
                } else {
                    // Formats of the same size, through a buffer.
                    let info = src.fmt;
                    let layout = sub_layout(
                        info,
                        size.width as u32,
                        size.height as u32,
                        size.depth as u32,
                    );
                    let Some(temporary) = self.gpu.new_buffer(layout.size()) else {
                        return;
                    };
                    let image = if src.dim == DIM_TEXTURE3D {
                        layout.slice
                    } else {
                        0
                    };
                    let blit = self.blit();
                    msg!(blit, "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:",
                        from.mtl.id() => Id, src_slice as usize => usize, src_mip as usize => usize, origin => MTLOrigin, size => MTLSize,
                        temporary.id() => Id, 0usize => usize, layout.row => usize, image => usize; ());
                    self.end_encoder();
                    let blit = self.blit();
                    msg!(blit, "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                        temporary.id() => Id, 0usize => usize, layout.row => usize, image => usize, size => MTLSize,
                        to.mtl.id() => Id, dst_slice as usize => usize, dst_mip as usize => usize, dst_origin => MTLOrigin; ());
                }
                self.mark(src);
                self.mark(dst);
                self.wrote(dst);
            }
            (Kind::Staging(to), Kind::Texture(from)) => {
                let Some((origin, size, src_mip, src_slice)) = copy_region(src, src_sub, region)
                else {
                    return;
                };
                let Some(layout) = to.subs.get(dst_sub as usize).copied() else {
                    return;
                };
                if src_mip >= from.levels {
                    return;
                }
                let dims = [layout.width, layout.height, layout.depth];
                let Some(fitted) = fit_copy(at, mtl_size(size), dims) else {
                    return;
                };
                let size = MTLSize {
                    width: fitted[0] as usize,
                    height: fitted[1] as usize,
                    depth: fitted[2] as usize,
                };
                let info = dst.fmt;
                let offset = layout.offset
                    + at[2] as usize * layout.slice
                    + (at[1] / info.block) as usize * layout.row
                    + (at[0] / info.block) as usize * info.bytes as usize;
                let image = if src.dim == DIM_TEXTURE3D {
                    layout.slice
                } else {
                    0
                };
                let options = if has_stencil_pixel(from.pixel) {
                    MTL_BLIT_DEPTH
                } else {
                    0
                };
                // Metal copies depth buffers out as floats, which Map turns
                // into Direct3D's layout. Color textures are copied as
                // they are, even in a depth-stencil format.
                if matches!(info.dxgi, 19 | 20 | 44 | 45) {
                    lock(&to.depth_floats)[dst_sub as usize] = is_depth_pixel(from.pixel);
                }
                let blit = self.blit();
                msg!(blit, "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:options:",
                    from.mtl.id() => Id, src_slice as usize => usize, src_mip as usize => usize, origin => MTLOrigin, size => MTLSize,
                    to.buffer.id() => Id, offset => usize, layout.row => usize, image => usize, options => u64; ());
                self.mark(src);
                self.mark(dst);
            }
            (Kind::Texture(_), Kind::Staging(from)) => {
                let Some(layout) = from.subs.get(src_sub as usize).copied() else {
                    return;
                };
                if dst_sub >= dst.subresources() {
                    return;
                }
                let dims = [layout.width, layout.height, layout.depth];
                let Some(b) = clip_box(region.unwrap_or(whole_box(dims)), dims) else {
                    return;
                };
                let size = [b.right - b.left, b.bottom - b.top, b.back - b.front];
                let Some(size) = fit_copy(at, size, dst.sub_size(dst_sub)) else {
                    return;
                };
                self.wait_for(src, true);
                let info = src.fmt;
                let data = from.data.add(
                    layout.offset
                        + b.front as usize * layout.slice
                        + (b.top / info.block) as usize * layout.row
                        + (b.left / info.block) as usize * info.bytes as usize,
                );
                let place = Box3 {
                    left: at[0],
                    top: at[1],
                    front: at[2],
                    right: at[0] + size[0],
                    bottom: at[1] + size[1],
                    back: at[2] + size[2],
                };
                let blit = self.blit();
                upload_texture(
                    blit,
                    &mut |size| self.upload(size),
                    dst,
                    dst_sub,
                    place,
                    data,
                    layout.row,
                    layout.slice,
                );
                self.mark(dst);
                self.wrote(dst);
            }
            (Kind::Staging(to), Kind::Staging(from)) => {
                let (Some(from_layout), Some(to_layout)) = (
                    from.subs.get(src_sub as usize).copied(),
                    to.subs.get(dst_sub as usize).copied(),
                ) else {
                    return;
                };
                let dims = [from_layout.width, from_layout.height, from_layout.depth];
                let Some(b) = clip_box(region.unwrap_or(whole_box(dims)), dims) else {
                    return;
                };
                let size = [b.right - b.left, b.bottom - b.top, b.back - b.front];
                let to_dims = [to_layout.width, to_layout.height, to_layout.depth];
                let Some(size) = fit_copy(at, size, to_dims) else {
                    return;
                };
                self.wait_for(src, true);
                self.wait_for(dst, true);
                let info = src.fmt;
                let at_offset = |l: Sub, x: u32, y: u32, z: u32| {
                    l.offset
                        + z as usize * l.slice
                        + (y / info.block) as usize * l.row
                        + (x / info.block) as usize * info.bytes as usize
                };
                let row_bytes = size[0].div_ceil(info.block) as usize * info.bytes as usize;
                copy_rows(
                    from.data
                        .add(at_offset(from_layout, b.left, b.top, b.front)),
                    from_layout.row,
                    from_layout.slice,
                    to.data.add(at_offset(to_layout, at[0], at[1], at[2])),
                    to_layout.row,
                    to_layout.slice,
                    row_bytes,
                    size[1].div_ceil(info.block),
                    size[2],
                );
            }
            _ => log_once("can't copy between a buffer and a texture"),
        }
    }

    /// Copies part of a depth-stencil texture into a color texture, as
    /// Direct3D lays the format out: `to` is the texture, slice, mip and
    /// origin, and `format` the destination's format.
    unsafe fn copy_depth_stencil(
        &mut self,
        from: &Texture,
        (slice, mip, origin, size): (u32, u32, MTLOrigin, MTLSize),
        to: (Id, u32, u32, MTLOrigin),
        format: Fmt,
    ) {
        let wide = format.bytes == 8;
        if format.bytes != 4 && !wide {
            return log_once(&format!(
                "can't copy depth and stencil into format {}",
                format.dxgi
            ));
        }
        let Some(pipeline) = self.gpu.pack_depth_pipeline() else {
            return;
        };
        let pixels = size.width * size.height * size.depth;
        let (Some(depths), Some(stencils), Some(packed)) = (
            self.gpu.new_buffer(pixels * 4),
            self.gpu.new_buffer(pixels),
            self.gpu.new_buffer(pixels * format.bytes as usize),
        ) else {
            return;
        };
        let images = |bytes: usize| match from.ty {
            MTL_TEX_3D => size.width * size.height * bytes,
            _ => 0,
        };
        let blit = self.blit();
        for (buffer, bytes, option) in [
            (&depths, 4, MTL_BLIT_DEPTH),
            (&stencils, 1, MTL_BLIT_STENCIL),
        ] {
            msg!(blit, "copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:options:",
                from.mtl.id() => Id, slice as usize => usize, mip as usize => usize, origin => MTLOrigin, size => MTLSize,
                buffer.id() => Id, 0usize => usize, size.width * bytes => usize, images(bytes) => usize, option => u64; ());
        }
        self.end_encoder();
        let encoder = self.compute();
        msg!(encoder, "setComputePipelineState:", pipeline => Id; ());
        for (index, buffer) in [&depths, &stencils, &packed].into_iter().enumerate() {
            msg!(encoder, "setBuffer:offset:atIndex:", buffer.id() => Id, 0usize => usize, index => usize; ());
        }
        let count_wide = [pixels as u32, wide as u32];
        msg!(encoder, "setBytes:length:atIndex:", count_wide.as_ptr() => *const u32, 8usize => usize, 3usize => usize; ());
        let grid = MTLSize {
            width: pixels,
            height: 1,
            depth: 1,
        };
        let group = MTLSize {
            width: 64,
            height: 1,
            depth: 1,
        };
        msg!(encoder, "dispatchThreads:threadsPerThreadgroup:", grid => MTLSize, group => MTLSize; ());
        // This encoder's bindings aren't in `bound`, so no one else uses it.
        self.end_encoder();
        let (texture, dst_slice, dst_mip, dst_origin) = to;
        let bytes = format.bytes as usize;
        let blit = self.blit();
        msg!(blit, "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
            packed.id() => Id, 0usize => usize, size.width * bytes => usize, images(bytes) => usize, size => MTLSize,
            texture => Id, dst_slice as usize => usize, dst_mip as usize => usize, dst_origin => MTLOrigin; ());
    }

    unsafe fn clear_target(
        &mut self,
        view: &Ref<View>,
        color: Option<[f32; 4]>,
        depth: Option<f32>,
        stencil: Option<u8>,
    ) {
        let mut targets = vec![view.target()];
        // Each slice of a 3D texture is its own render target.
        if view.resource.dim == DIM_TEXTURE3D && view.layers > 1 {
            targets = (0..view.layers)
                .map(|i| Target {
                    plane: view.plane + i,
                    ..view.target()
                })
                .collect();
        }
        // A pass that draws into the resource, through any view, ends: its
        // later draws come after the clear.
        let drawn = self
            .pass_views
            .iter()
            .flatten()
            .flatten()
            .any(|v| ptr::eq(&*v.resource, &*view.resource));
        for target in targets {
            if drawn
                || self
                    .pass
                    .as_ref()
                    .is_some_and(|p| p.colors.contains(&Some(target)) || p.depth == Some(target))
            {
                self.end_encoder();
            }
            let mut previous = self.clears.iter().position(|c| c.target == target);
            // A depth or stencil value it keeps can't move past a clear of
            // the same resource through another view: those clears run first.
            if let Some(i) = previous
                && ((depth.is_none() && self.clears[i].depth.is_some())
                    || (stencil.is_none() && self.clears[i].stencil.is_some()))
                && self.clears[i + 1..]
                    .iter()
                    .any(|c| ptr::eq(&*c.view.resource, &*view.resource))
            {
                self.flush_clears();
                previous = None;
            }
            let (mut old_depth, mut old_stencil) = (None, None);
            if let Some(i) = previous {
                let old = self.clears.remove(i);
                old_depth = old.depth;
                old_stencil = old.stencil;
            }
            self.clears.push(PendingClear {
                target,
                view: view.clone(),
                color,
                depth: depth.or(old_depth),
                stencil: stencil.or(old_stencil),
            });
        }
        self.mark(&view.resource);
    }

    unsafe fn clear_uav(
        &mut self,
        view: &Ref<View>,
        float: [f32; 4],
        uint: [u32; 4],
        as_uint: bool,
    ) {
        let r = &view.resource;
        if let Kind::Buffer(memory) = &r.kind {
            let info = fmt(view.desc[0]);
            let pixel = if view.pixel == MTL_PIXEL_R32U || info.bytes == 0 {
                if as_uint {
                    uint[0].to_le_bytes().to_vec()
                } else {
                    float[0].to_bits().to_le_bytes().to_vec()
                }
            } else {
                match pack_pixel(info, float, uint, as_uint) {
                    Some(pixel) => pixel,
                    None => {
                        return log_once(&format!(
                            "can't clear a buffer view of format {}",
                            info.dxgi
                        ));
                    }
                }
            };
            let bytes: Vec<u8> = pixel.iter().copied().cycle().take(view.bytes).collect();
            if bytes.is_empty() {
                return;
            }
            let Some(temporary) = self.upload_bytes(&bytes) else {
                return;
            };
            let target = lock(memory).current.id();
            let blit = self.blit();
            msg!(blit, "copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:",
                temporary.buffer => Id, temporary.offset => usize, target => Id, view.first_byte => usize, bytes.len() => usize; ());
            self.mark_written(r);
            return;
        }
        let Some(texture) = r.texture() else { return };
        let info = fmt(view.desc[0]);
        let Some(pixel) = pack_pixel(info, float, uint, as_uint) else {
            return log_once(&format!(
                "can't clear a texture view of format {}",
                info.dxgi
            ));
        };
        let mip = view.first_mip;
        let (width, height) = (mip_size(r.desc.width, mip), mip_size(r.desc.height, mip));
        let depth = if r.dim == DIM_TEXTURE3D {
            mip_size(r.desc.depth, mip)
        } else {
            1
        };
        let layout = sub_layout(info, width, height, depth);
        let bytes: Vec<u8> = pixel.iter().copied().cycle().take(layout.size()).collect();
        let Some(temporary) = self.upload_bytes(&bytes) else {
            return;
        };
        let blit = self.blit();
        let size = MTLSize {
            width: width as usize,
            height: height as usize,
            depth: depth as usize,
        };
        let image = if r.dim == DIM_TEXTURE3D {
            layout.slice
        } else {
            0
        };
        for slice in view.first_slice..view.first_slice + view.slices {
            msg!(blit, "copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:",
                temporary.buffer => Id, temporary.offset => usize, layout.row => usize, image => usize, size => MTLSize,
                texture.mtl.id() => Id, slice as usize => usize, mip.min(texture.levels - 1) as usize => usize, MTLOrigin::default() => MTLOrigin; ());
        }
        self.mark_written(r);
    }

    unsafe fn generate_mips(&mut self, view: &Ref<View>) {
        let Some(texture) = view.resource.texture() else {
            return;
        };
        if view.mips < 2 || texture.ty == MTL_TEX_1D || texture.ty == MTL_TEX_1D_ARRAY {
            return;
        }
        // Only the view's mips and slices change, from its first mip, so
        // Metal gets a view of those, in the view's format: an sRGB view
        // averages colors as sRGB, not as the UNORM the texture may be.
        let ty = match texture.ty {
            MTL_TEX_CUBE | MTL_TEX_CUBE_ARRAY => MTL_TEX_2D_ARRAY,
            ty => ty,
        };
        let mips = (view.first_mip, view.mips);
        let slices = (view.first_slice, view.slices);
        let resource = &view.resource;
        // Made once, as games make mips of the same view each frame.
        let part = view
            .mips_view
            .get_or_init(|| texture_view(texture, resource, view.pixel, ty, mips, slices, false));
        let Some(part) = part else {
            return;
        };
        let blit = self.blit();
        msg!(blit, "generateMipmapsForTexture:", part.id() => Id; ());
        self.mark(&view.resource);
        self.wrote(&view.resource);
    }

    unsafe fn resolve(
        &mut self,
        dst: &Resource,
        dst_sub: u32,
        src: &Resource,
        src_sub: u32,
        format: u32,
    ) {
        let (Some(to), Some(from)) = (dst.texture(), src.texture()) else {
            return;
        };
        if is_depth_pixel(from.pixel) {
            return log_once("can't resolve a depth buffer");
        }
        let pixel = view_pixel(from.pixel, format);
        let view = |texture: &Texture, resource: &Resource| -> Option<Mtl> {
            if texture.pixel == pixel {
                return Some(texture.mtl.clone());
            }
            let layers = resource.array_layers();
            texture_view(
                texture,
                resource,
                pixel,
                texture.ty,
                (0, texture.levels),
                (0, layers),
                false,
            )
        };
        let (Some(from_view), Some(to_view)) = (view(from, src), view(to, dst)) else {
            return;
        };
        let (_, src_slice, ..) = src.sub(src_sub);
        let (dst_mip, dst_slice, ..) = dst.sub(dst_sub);
        self.flush_clears();
        self.end_encoder();
        let commands = self.commands();
        let desc = msg!(class!("MTLRenderPassDescriptor"), "renderPassDescriptor");
        let attachment =
            msg!(msg!(desc, "colorAttachments"), "objectAtIndexedSubscript:", 0usize => usize);
        msg!(attachment, "setTexture:", from_view.id() => Id; ());
        msg!(attachment, "setSlice:", src_slice as usize => usize; ());
        msg!(attachment, "setLoadAction:", MTL_LOAD => u64; ());
        msg!(attachment, "setStoreAction:", MTL_STORE_AND_RESOLVE => u64; ());
        msg!(attachment, "setResolveTexture:", to_view.id() => Id; ());
        msg!(attachment, "setResolveLevel:", dst_mip as usize => usize; ());
        msg!(attachment, "setResolveSlice:", dst_slice as usize => usize; ());
        let encoder = msg!(commands, "renderCommandEncoderWithDescriptor:", desc => Id);
        msg!(encoder, "endEncoding"; ());
        count(COUNT_RENDER);
        self.broke(Broke::Other);
        self.mark(src);
        self.mark(dst);
        self.wrote(dst);
    }

    unsafe fn begin_query(&mut self, query: &Ref<Query>) {
        let mut state = lock(&query.state);
        state.ended = false;
        // Passes up to this command buffer may still count into them.
        let slots = std::mem::take(&mut state.slots);
        lock(&self.gpu.visibility_slots).retire(self.serial, slots);
        state.samples = None;
        drop(state);
        if matches!(query.ty, QUERY_OCCLUSION | QUERY_OCCLUSION_PREDICATE) {
            self.occlusion = Some(query.clone());
            if self.kind == ENC_RENDER {
                self.count_samples(query);
            }
        }
    }

    unsafe fn end_query(&mut self, query: &Ref<Query>) {
        if self.occlusion.as_ref() == Some(query) {
            if self.kind == ENC_RENDER
                && let Some(encoder) = &self.encoder
            {
                msg!(encoder.id(), "setVisibilityResultMode:offset:", 0u64 => u64, 0usize => usize; ());
            }
            self.occlusion = None;
        }
        self.commands();
        let mut state = lock(&query.state);
        state.serial = self.serial;
        state.ended = true;
        state.samples = None;
        state.time = now_ns();
        drop(state);
        if matches!(query.ty, QUERY_OCCLUSION | QUERY_OCCLUSION_PREDICATE) {
            self.counting.push_back((self.serial, query.clone()));
        }
    }

    unsafe fn query_data(
        &mut self,
        query: &Query,
        data: *mut c_void,
        size: u32,
        flags: u32,
    ) -> i32 {
        let (serial, ended) = {
            let state = lock(&query.state);
            (state.serial, state.ended)
        };
        if !ended && query.ty != QUERY_TIMESTAMP_DISJOINT {
            return DXGI_ERROR_INVALID_CALL;
        }
        if ended && !self.done(serial) {
            if flags & 1 == 0 && serial >= self.serial {
                self.flush();
            }
            if !self.done(serial) {
                return S_FALSE;
            }
        }
        query_answer(&self.gpu, query, data, size)
    }

    /// Whether `SetPredication` turns off a draw, dispatch, clear or copy
    /// now: when the predicate's answer is the value it was set with. That
    /// waits for the GPU to answer, unless the predicate is only a hint.
    unsafe fn predicated_off(&mut self, state: &State) -> bool {
        let Some(query) = &state.predicate else {
            return false;
        };
        let (serial, ended) = {
            let state = lock(&query.state);
            (state.serial, state.ended)
        };
        if !ended {
            return false;
        }
        const PREDICATE_HINT: u32 = 1;
        if !self.done(serial) {
            if query.misc & PREDICATE_HINT != 0 {
                return false;
            }
            self.wait(serial);
        }
        let mut answer = 0u32;
        let result = self.query_data(query, (&raw mut answer).cast(), 4, 0);
        result == S_OK && (answer != 0) == (state.predicate_value != 0)
    }

    /// Draws a back buffer into a window's next drawable and shows it.
    unsafe fn present(
        &mut self,
        back: &Resource,
        layer: Option<Id>,
        scaling: &Mutex<Upscaling>,
        sync: u32,
        latency: u32,
    ) -> u64 {
        self.flush_clears();
        self.end_encoder();
        if let (Some(layer), Some(texture)) = (layer, back.texture()) {
            msg!(layer, "setDisplaySyncEnabled:", sync > 0 => bool; ());
            let drawable = Mtl::retain(msg!(layer, "nextDrawable"));
            let pixel = msg!(layer, "pixelFormat"; u64);
            if let Some(drawable) = drawable {
                let commands = self.commands();
                let target = msg!(drawable.id(), "texture");
                let size = (
                    msg!(target, "width"; usize) as u32,
                    msg!(target, "height"; usize) as u32,
                );
                let upscaled = self.upscale(&mut lock(scaling), back, texture, size);
                let image = upscaled.unwrap_or(texture.mtl.id());
                // MetalFX's spatial scaler leaves the picture soft.
                let sharpness = upscaled.map(|_| sharpness());
                let pipeline = self.gpu.present_pipeline(pixel, sharpness.is_some());
                if let Some(pipeline) = pipeline {
                    let desc = msg!(class!("MTLRenderPassDescriptor"), "renderPassDescriptor");
                    let attachment = msg!(msg!(desc, "colorAttachments"), "objectAtIndexedSubscript:", 0usize => usize);
                    msg!(attachment, "setTexture:", target => Id; ());
                    msg!(attachment, "setLoadAction:", MTL_DONT_CARE => u64; ());
                    msg!(attachment, "setStoreAction:", MTL_STORE => u64; ());
                    let encoder = msg!(commands, "renderCommandEncoderWithDescriptor:", desc => Id);
                    msg!(encoder, "setRenderPipelineState:", pipeline => Id; ());
                    msg!(encoder, "setFragmentTexture:atIndex:", image => Id, 0usize => usize; ());
                    msg!(encoder, "setFragmentSamplerState:atIndex:", self.gpu.present_sampler.id() => Id, 0usize => usize; ());
                    if let Some(sharpness) = sharpness {
                        msg!(encoder, "setFragmentBytes:length:atIndex:", (&raw const sharpness).cast::<c_void>() => *const c_void, 4usize => usize, 0usize => usize; ());
                    }
                    msg!(encoder, "drawPrimitives:vertexStart:vertexCount:", 3u64 => u64, 0usize => usize, 3usize => usize; ());
                    msg!(encoder, "endEncoding"; ());
                    count(COUNT_RENDER);
                    msg!(commands, "presentDrawable:", drawable.id() => Id; ());
                    self.mark(back);
                }
            }
        }
        self.commands();
        let frame = self.serial;
        if let Some(times) = &mut lock(&self.gpu.inflight).times {
            times.frame_ends(frame);
        }
        self.flush();
        self.limit_frames(frame, latency);
        self.dump_frame();
        self.burst_frame(back);
        frame
    }

    /// Ends a frame that isn't shown, as a minimised window's: its work
    /// goes to the GPU, and it counts as a frame toward the latency.
    unsafe fn hidden_frame(&mut self, latency: u32) -> u64 {
        self.flush_clears();
        self.end_encoder();
        self.commands();
        let frame = self.serial;
        self.flush();
        self.limit_frames(frame, latency);
        frame
    }

    /// Doesn't let this thread get more than `latency` frames ahead of the
    /// GPU.
    unsafe fn limit_frames(&mut self, frame: u64, latency: u32) {
        self.frames.push_back(frame);
        while self.frames.len() > latency.max(1) as usize {
            let oldest = self.frames.pop_front().unwrap_or(0);
            // With an encoding thread, the game's wait is in `end_frame`.
            if ENCODER_THREAD.get() == 0 {
                frame_waits();
            }
            self.wait(oldest);
        }
    }
}

// ---- Frame dumps ----
//
// For finding drawing faults. With JUSTONMAC_FRAME_DUMP set to a folder,
// making a file named `go` in it records the next frame there, or as many
// frames in a row as the file says, up to 10: what each
// render pass drew into, as it was when the pass ended, as TGA pictures, and
// what each draw and dispatch used, in frame.txt. NaN and infinity show as
// magenta. Shaders are named as in the shader cache, and their bytecode is in
// dxbc/. A file `<name>.metal` in the folder replaces that shader's MSL, for
// shaders the game makes once it's there, to try changes.
//
// A file named `burst` instead records the next frames that are shown, 90
// or as many as the file says, as the game made them, to find what moves
// between frames.
//
// Not recorded: the samples of a multisampled target past the first,
// multisampled integer targets, stencils, 3D targets, and the pass that
// copies the back buffer to the window. frame.txt says so too.

/// What frame.txt starts with.
const DUMP_HEADER: &str = "Not recorded: samples of multisampled targets past the first, \
multisampled integer targets, stencils, 3D targets, and the pass that copies the back buffer \
to the window.\n";

fn dump_folder() -> Option<&'static Path> {
    static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOLDER
        .get_or_init(|| {
            std::env::var_os("JUSTONMAC_FRAME_DUMP")
                .filter(|folder| !folder.is_empty())
                .map(PathBuf::from)
        })
        .as_deref()
}

/// How many times MSL in the frame dump folder has replaced a shader that
/// was already compiled, so draws don't keep its pipeline.
static OVERRIDES: AtomicU32 = AtomicU32::new(0);

/// The MSL in the frame dump folder that replaces a shader's, if any.
fn dump_override(key: u64) -> Option<String> {
    let folder = dump_folder()?;
    fs::read_to_string(folder.join(format!("{key:016x}.metal"))).ok()
}

/// Keeps a shader's bytecode for frame dumps.
fn dump_bytecode(key: u64, bytecode: &[u8]) {
    if let Some(folder) = dump_folder() {
        let folder = folder.join("dxbc");
        let _ = fs::create_dir_all(&folder);
        let _ = fs::write(folder.join(format!("{key:016x}")), bytecode);
    }
}

/// Copies a texture's level and slice into a buffer: colors as 8-bit RGBA,
/// HDR ones tone mapped (`mode` 2) and both those and sRGB ones encoded as
/// sRGB (`mode` 1 or 2), and depths as floats. NaN and infinity are found
/// from their bits, as Metal's fast math would take them as never there.
const DUMP_SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct DumpInfo { uint width; uint height; uint mode; };
static bool dump_bad(float4 c) { return any((as_type<uint4>(c) & 0x7fffffffu) >= 0x7f800000u); }
static float3 dump_srgb(float3 c) {
    c = saturate(c);
    return select(1.055f * precise::pow(c, float3(1.0f / 2.4f)) - 0.055f, c * 12.92f, c <= 0.0031308f);
}
static uchar4 dump_pack(float4 c, uint mode) {
    if (dump_bad(c)) return uchar4(255, 0, 255, 255);
    if (mode == 2u) c.rgb = c.rgb / (1.0f + abs(c.rgb));
    if (mode != 0u) c.rgb = dump_srgb(c.rgb);
    return uchar4(rint(saturate(c) * 255.0f));
}
kernel void dump_color(texture2d<float, access::read> t [[texture(0)]], device uchar4* out [[buffer(0)]],
                       constant DumpInfo& info [[buffer(1)]], uint2 p [[thread_position_in_grid]]) {
    if (p.x < info.width && p.y < info.height) out[p.y * info.width + p.x] = dump_pack(t.read(p), info.mode);
}
kernel void dump_color_ms(texture2d_ms<float, access::read> t [[texture(0)]], device uchar4* out [[buffer(0)]],
                          constant DumpInfo& info [[buffer(1)]], uint2 p [[thread_position_in_grid]]) {
    if (p.x < info.width && p.y < info.height) out[p.y * info.width + p.x] = dump_pack(t.read(p, 0), info.mode);
}
kernel void dump_uint(texture2d<uint, access::read> t [[texture(0)]], device uchar4* out [[buffer(0)]],
                      constant DumpInfo& info [[buffer(1)]], uint2 p [[thread_position_in_grid]]) {
    if (p.x < info.width && p.y < info.height) out[p.y * info.width + p.x] = uchar4(min(t.read(p), uint4(255u)));
}
kernel void dump_sint(texture2d<int, access::read> t [[texture(0)]], device uchar4* out [[buffer(0)]],
                      constant DumpInfo& info [[buffer(1)]], uint2 p [[thread_position_in_grid]]) {
    if (p.x < info.width && p.y < info.height) out[p.y * info.width + p.x] = uchar4(clamp(t.read(p), int4(0), int4(255)));
}
kernel void dump_depth(depth2d<float, access::read> t [[texture(0)]], device float* out [[buffer(0)]],
                       constant DumpInfo& info [[buffer(1)]], uint2 p [[thread_position_in_grid]]) {
    if (p.x < info.width && p.y < info.height) out[p.y * info.width + p.x] = t.read(p);
}
kernel void dump_depth_ms(depth2d_ms<float, access::read> t [[texture(0)]], device float* out [[buffer(0)]],
                          constant DumpInfo& info [[buffer(1)]], uint2 p [[thread_position_in_grid]]) {
    if (p.x < info.width && p.y < info.height) out[p.y * info.width + p.x] = t.read(p, 0);
}
"#;

const DUMP_KERNELS: [&str; 6] = [
    "dump_color",
    "dump_color_ms",
    "dump_uint",
    "dump_sint",
    "dump_depth",
    "dump_depth_ms",
];

unsafe fn dump_kernels(device: Id) -> Option<&'static [Mtl]> {
    static KERNELS: OnceLock<Option<Vec<Mtl>>> = OnceLock::new();
    let kernels = KERNELS.get_or_init(|| {
        autoreleasepool(|| {
            let mut error: Id = null_mut();
            let library = msg!(device, "newLibraryWithSource:options:error:",
                crate::objc::string(DUMP_SHADER) => Id, null_mut::<c_void>() => Id, &mut error => *mut Id);
            let Some(library) = Mtl::owned(library) else {
                crate::log!("d3d11: can't make the frame dump kernels: {}", error_text(error));
                return None;
            };
            DUMP_KERNELS
                .iter()
                .map(|name| {
                    let function = Mtl::owned(
                        msg!(library.id(), "newFunctionWithName:", crate::objc::string(name) => Id),
                    )?;
                    Mtl::owned(msg!(device, "newComputePipelineStateWithFunction:error:",
                        function.id() => Id, &mut error => *mut Id))
                })
                .collect()
        })
    });
    kernels.as_deref()
}

/// Whether a format holds signed integers, from its Metal format.
fn is_signed_pixel(pixel: u64) -> bool {
    matches!(pixel, 14 | 24 | 34 | 54 | 64 | 74 | 104 | 114 | 124)
}

/// A picture the GPU copies for a frame dump.
struct DumpCopy {
    name: String,
    buffer: Mtl,
    width: u32,
    height: u32,
    /// Whether it holds depths, as floats, rather than RGBA.
    depth: bool,
}

/// How many frames a burst records, unless its file gives a number.
const BURST_FRAMES: u32 = 90;

/// A burst being recorded: how many frames, how many have started, and
/// the copies the GPU is making, with the command buffer that makes each.
struct Burst {
    folder: PathBuf,
    frames: u32,
    next: u32,
    copies: VecDeque<(u64, u32, DumpCopy)>,
}

/// A burst's work for its writer thread.
enum BurstWrite {
    Frame {
        path: PathBuf,
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
    /// Every frame of the burst in this folder is written once this is.
    Done(PathBuf),
}

/// How many frames a burst can have waiting to be written. Each is a whole
/// back buffer, so a burst waits for room rather than keep more.
const BURST_QUEUE: usize = 4;

/// How many of a burst's writes are waiting or being written.
static BURST_WRITES: Mutex<u32> = Mutex::new(0);
static BURST_WRITTEN: Condvar = Condvar::new();

/// Gives work to the burst's writer thread, off the game's threads so its
/// timing changes little, waiting if the writer has too much already.
fn write_burst(work: BurstWrite) {
    static WRITER: OnceLock<SyncSender<BurstWrite>> = OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        let (send, receive) = mpsc::sync_channel(BURST_QUEUE);
        std::thread::spawn(move || {
            for work in receive {
                match work {
                    BurstWrite::Frame {
                        path,
                        width,
                        height,
                        bgra,
                    } => {
                        if let Err(error) = write_tga(&path, width, height, &bgra) {
                            crate::log!("d3d11: can't write {}: {error}", path.display());
                        }
                    }
                    BurstWrite::Done(folder) => {
                        crate::log!("d3d11: recorded frames in {}", folder.display())
                    }
                }
                *lock(&BURST_WRITES) -= 1;
                BURST_WRITTEN.notify_all();
            }
        });
        send
    });
    *lock(&BURST_WRITES) += 1;
    if writer.send(work).is_err() {
        *lock(&BURST_WRITES) -= 1;
    }
}

/// Waits up to `timeout` for a burst's frames to be written, as the game
/// exits.
pub fn finish_burst(timeout: Duration) {
    let writes = lock(&BURST_WRITES);
    let _ = BURST_WRITTEN.wait_timeout_while(writes, timeout, |writes| *writes > 0);
}

/// A copy of a color picture, as BGRA with no alpha, for a TGA file.
unsafe fn opaque_picture(copy: &DumpCopy) -> Vec<u8> {
    let count = copy.width as usize * copy.height as usize;
    let data = buffer_contents(copy.buffer.id());
    let rgba = std::slice::from_raw_parts(data.cast::<[u8; 4]>(), count);
    let mut bgra = Vec::with_capacity(count * 4);
    for c in rgba {
        bgra.extend_from_slice(&[c[2], c[1], c[0], 255]);
    }
    bgra
}

/// A frame being recorded.
struct Dump {
    folder: PathBuf,
    /// How many frames to record after this one.
    left: u32,
    passes: u32,
    text: String,
    copies: Vec<DumpCopy>,
}

/// How a frame dump names a view.
fn describe_view(view: &View) -> String {
    let d = &view.resource.desc;
    let resource = &*view.resource as *const Resource as usize & 0xffffff;
    if let Kind::Buffer(memory) = &view.resource.kind {
        // What the view covers, if the CPU's copy is current.
        let contents = match view.resource.gpu_written.load(Relaxed) {
            true => "written by the GPU".to_string(),
            false => {
                let data = lock(memory).data;
                let end = (view.first_byte + view.bytes).min(d.width as usize);
                let start = view.first_byte.min(end);
                let bytes = unsafe { std::slice::from_raw_parts(data.add(start), end - start) };
                format!("contents {:016x}", hash_of(bytes))
            }
        };
        return format!(
            "{resource:x} buffer of {} | view from byte {} for {} stride {} | {contents}",
            d.width, view.first_byte, view.bytes, d.stride
        );
    }
    format!(
        "{resource:x} fmt{} {}x{}x{} mips{} array{} samples{} | view pixel{} level{} slice{} mips{} slices{}",
        d.format,
        d.width,
        d.height,
        d.depth,
        d.mips,
        d.array,
        d.samples,
        view.pixel,
        view.first_mip,
        view.first_slice,
        view.mips,
        view.slices
    )
}

impl Exec {
    /// At each present: finishes a frame dump, or starts one if asked to.
    unsafe fn dump_frame(&mut self) {
        if let Some(dump) = self.dump.take() {
            let serial = self.serial;
            self.commands();
            self.flush();
            self.wait(serial);
            let (folder, left) = (dump.folder.clone(), dump.left);
            write_dump(*dump);
            if left > 0 {
                self.start_dump(folder.with_extension(format!("{left}")), left - 1);
            }
            return;
        }
        let Some(folder) = dump_folder() else { return };
        // Looking for the file is a system call, so not at every frame.
        static NEXT_LOOK: AtomicU64 = AtomicU64::new(0);
        let now = now_ns();
        if now < NEXT_LOOK.load(Relaxed) {
            return;
        }
        NEXT_LOOK.store(now + 1_000_000_000, Relaxed);
        // It can say how many frames in a row to record.
        let Ok(text) = fs::read_to_string(folder.join("go")) else {
            return;
        };
        let _ = fs::remove_file(folder.join("go"));
        let frames = text.trim().parse::<u32>().unwrap_or(1).clamp(1, 10);
        self.start_dump(
            folder.join(format!("frame-{}", now / 1_000_000)),
            frames - 1,
        );
    }

    /// Starts recording a frame in `folder`, and `left` more after it.
    unsafe fn start_dump(&mut self, folder: PathBuf, left: u32) {
        if let Err(error) = fs::create_dir_all(&folder) {
            crate::log!("d3d11: can't dump a frame to {}: {error}", folder.display());
            return;
        }
        crate::log!("d3d11: dumping a frame to {}", folder.display());
        self.dump = Some(Box::new(Dump {
            folder,
            left,
            passes: 0,
            text: DUMP_HEADER.into(),
            copies: Vec::new(),
        }));
    }

    /// At each present: starts a burst if asked to, copies the back
    /// buffer for one, and writes the copies the GPU has done.
    unsafe fn burst_frame(&mut self, back: &Resource) {
        if self.burst.is_none() {
            let Some(folder) = dump_folder() else { return };
            // Looks for the file once a second, as `dump_frame` does.
            static NEXT_LOOK: AtomicU64 = AtomicU64::new(0);
            let now = now_ns();
            if now < NEXT_LOOK.load(Relaxed) {
                return;
            }
            NEXT_LOOK.store(now + 1_000_000_000, Relaxed);
            let Ok(text) = fs::read_to_string(folder.join("burst")) else {
                return;
            };
            if fs::remove_file(folder.join("burst")).is_err() {
                return;
            }
            let frames = text.trim().parse().unwrap_or(BURST_FRAMES).clamp(1, 10_000);
            let folder = folder.join(format!("burst-{}", now / 1_000_000));
            if let Err(error) = fs::create_dir_all(&folder) {
                crate::log!(
                    "d3d11: can't record frames in {}: {error}",
                    folder.display()
                );
                return;
            }
            crate::log!("d3d11: recording {frames} frames in {}", folder.display());
            self.burst = Some(Box::new(Burst {
                folder,
                frames,
                next: 0,
                copies: VecDeque::new(),
            }));
        }
        let completed = self.gpu.completed.load(Acquire);
        let device = self.gpu.device;
        let Some(burst) = self.burst.as_mut() else {
            return;
        };
        while burst
            .copies
            .front()
            .is_some_and(|(serial, ..)| *serial <= completed)
        {
            let Some((_, number, copy)) = burst.copies.pop_front() else {
                break;
            };
            write_burst(BurstWrite::Frame {
                path: burst.folder.join(format!("{number:04}.tga")),
                width: copy.width,
                height: copy.height,
                bgra: opaque_picture(&copy),
            });
        }
        if burst.next >= burst.frames {
            if burst.copies.is_empty() {
                let folder = std::mem::take(&mut burst.folder);
                write_burst(BurstWrite::Done(folder));
                self.burst = None;
            }
            return;
        }
        let (Some(kernels), Some(texture)) = (dump_kernels(device), back.texture()) else {
            return;
        };
        let size = (back.desc.width, back.desc.height);
        let commands = self.commands();
        let encoder = msg!(commands, "computeCommandEncoder");
        let copy = encode_dump_copy(
            device,
            encoder,
            kernels,
            texture.mtl.id(),
            texture.pixel,
            0,
            0,
            size,
        );
        msg!(encoder, "endEncoding"; ());
        let serial = self.serial;
        self.flush();
        let Some(burst) = self.burst.as_mut() else {
            return;
        };
        if let Ok(copy) = copy {
            burst.copies.push_back((serial, burst.next, copy));
        }
        burst.next += 1;
    }

    /// Scales a back buffer up to `size` with MetalFX, if it's smaller.
    /// Gives the texture it's scaled into.
    unsafe fn upscale(
        &mut self,
        scaling: &mut Upscaling,
        back: &Resource,
        texture: &Texture,
        size: (u32, u32),
    ) -> Option<Id> {
        let (width, height) = (back.desc.width, back.desc.height);
        if !needs_upscale((width, height), size)
            || back.desc.samples > 1
            || !metalfx_scales(texture.pixel)
        {
            return None;
        }
        let device = self.gpu.device;
        if !can_upscale(device) {
            return None;
        }
        let key = (width, height, size.0, size.1, texture.pixel);
        if scaling.key != Some(key) {
            *scaling = Upscaling {
                key: Some(key),
                ..Upscaling::default()
            };
        }
        scaling.steady = scaling.steady.saturating_add(1);
        if scaling.made.is_none() && !scaling.tried && scaling.steady >= STEADY_PRESENTS {
            scaling.tried = true;
            scaling.made = new_scaler(device, (width, height), size, texture.pixel);
            match scaling.made {
                Some(_) => crate::log!(
                    "d3d11: MetalFX scales the picture from {width} by {height} to {} by {}",
                    size.0,
                    size.1
                ),
                None => crate::log!(
                    "d3d11: MetalFX can't scale the picture from {width} by {height} to {} by {}",
                    size.0,
                    size.1
                ),
            }
        }
        let (scaler, output) = scaling.made.as_ref()?;
        let commands = self.commands();
        let scaler = scaler.id();
        msg!(scaler, "setColorTexture:", texture.mtl.id() => Id; ());
        msg!(scaler, "setOutputTexture:", output.id() => Id; ());
        msg!(scaler, "setInputContentWidth:", width as usize => usize; ());
        msg!(scaler, "setInputContentHeight:", height as usize => usize; ());
        msg!(scaler, "encodeToCommandBuffer:", commands => Id; ());
        Some(output.id())
    }

    /// The group counts an indirect dispatch reads, for a frame dump.
    unsafe fn read_dispatch(&mut self, args: &Resource, offset: u32) -> Option<[u32; 3]> {
        let Kind::Buffer(memory) = &args.kind else {
            return None;
        };
        if offset as usize + 12 > args.desc.width as usize {
            return None;
        }
        self.wait_for(args, true);
        let data = lock(memory).data.add(offset as usize).cast::<u32>();
        Some([0, 1, 2].map(|i| ptr::read_unaligned(data.add(i))))
    }

    /// Notes a draw or dispatch for a frame dump.
    fn dump_draw(&mut self, state: &State, what: &str, stages: &[usize]) {
        use std::fmt::Write;
        let Some(dump) = self.dump.as_mut() else {
            return;
        };
        let text = &mut dump.text;
        let _ = writeln!(
            text,
            "  {what} (pass {}) topology {}",
            dump.passes, state.topology
        );
        for &stage in stages {
            let Some(code) = state.stages[stage].shader.as_ref().and_then(|s| s.code()) else {
                continue;
            };
            let s = &state.stages[stage];
            // As bind gets them: other stages have no UAVs.
            let uavs = match stage {
                PS => Some(&state.ps_uavs),
                CS => Some(&s.uavs),
                _ => None,
            };
            let uav = |slot: u32| uavs.and_then(|uavs| uavs.get(slot as usize)?.as_ref());
            let _ = writeln!(
                text,
                "    {} {:016x}",
                ["vs", "hs", "ds", "gs", "ps", "cs"][stage],
                code.key
            );
            let mut views: Vec<(String, Option<&Ref<View>>)> = Vec::new();
            for (slot, _) in &code.uses.textures {
                match slot.checked_sub(UAVS) {
                    Some(slot) => views.push((format!("u{slot}"), uav(slot))),
                    None => views.push((
                        format!("t{slot}"),
                        s.srvs.get(*slot as usize).and_then(Option::as_ref),
                    )),
                }
            }
            for (kind, _) in &code.shader.buffers {
                match *kind {
                    Buffer::Resource(slot) => views.push((
                        format!("t{slot}"),
                        s.srvs.get(slot as usize).and_then(Option::as_ref),
                    )),
                    Buffer::Uav(slot) => views.push((format!("u{slot}"), uav(slot))),
                    _ => {}
                }
            }
            for (name, view) in views {
                let _ = match view {
                    Some(view) => writeln!(text, "      {name}: {}", describe_view(view)),
                    None => writeln!(text, "      {name}: none"),
                };
            }
            for slot in bits(code.uses.samplers) {
                if let Some(StateDesc::Sampler(d, _)) = s
                    .samplers
                    .get(slot as usize)
                    .and_then(Option::as_ref)
                    .map(|s| &s.state)
                {
                    let _ = writeln!(
                        text,
                        "      s{slot}: filter {:#x} address {} {} {} bias {} aniso {} compare {} lod {}..{}",
                        d.Filter,
                        d.AddressU,
                        d.AddressV,
                        d.AddressW,
                        d.MipLODBias,
                        d.MaxAnisotropy,
                        d.ComparisonFunc,
                        d.MinLOD,
                        d.MaxLOD
                    );
                }
            }
        }
        if stages.contains(&PS) {
            let raster = state
                .raster
                .as_ref()
                .map_or(&DEFAULT_RASTERIZER, |r| r.raster());
            let depth = state.depth.as_ref().map_or(&DEFAULT_DEPTH, |d| d.depth());
            let blend = state.blend.as_ref().map_or(&DEFAULT_BLEND, |b| b.blend());
            let _ = writeln!(text, "    raster {raster:?}");
            let _ = writeln!(text, "    depth {depth:?}");
            let _ = writeln!(text, "    blend0 {:?}", blend.RenderTarget[0]);
            let _ = writeln!(text, "    viewport {:?}", state.viewports.first());
        }
    }

    /// Copies what a render pass drew into, for a frame dump: each slice
    /// of a layered target.
    unsafe fn dump_pass(&mut self, pass: &PassKey) {
        use std::fmt::Write;
        let Some(kernels) = dump_kernels(self.gpu.device) else {
            return;
        };
        let device = self.gpu.device;
        let commands = self.commands();
        let Some(dump) = self.dump.as_mut() else {
            return;
        };
        let number = dump.passes;
        dump.passes += 1;
        let _ = writeln!(dump.text, "pass {number}: {}x{}", pass.width, pass.height);
        let targets = pass
            .colors
            .iter()
            .enumerate()
            .filter_map(|(i, t)| Some((format!("c{i}"), (*t)?)))
            .chain(pass.depth.map(|t| ("depth".to_string(), t)));
        let encoder = msg!(commands, "computeCommandEncoder");
        for (name, target) in targets {
            let _ = writeln!(
                dump.text,
                "  {name}: texture {:x} pixel {} level {} slice {} layers {} {}x{} samples {}",
                target.texture & 0xffffff,
                target.pixel,
                target.level,
                target.slice,
                target.layers,
                target.width,
                target.height,
                target.samples
            );
            let layers = target.layers.max(1);
            for layer in 0..layers {
                let copy = encode_dump_copy(
                    device,
                    encoder,
                    kernels,
                    target.texture as Id,
                    target.pixel,
                    target.level,
                    target.slice + layer,
                    (target.width.max(1), target.height.max(1)),
                );
                match copy {
                    Ok(mut copy) => {
                        copy.name = match layers {
                            1 => format!("{number:04}-{name}"),
                            _ => format!("{number:04}-{name}-slice{layer}"),
                        };
                        dump.copies.push(copy);
                    }
                    Err(why) => {
                        let _ = writeln!(dump.text, "    not recorded: {why}");
                        break;
                    }
                }
            }
        }
        msg!(encoder, "endEncoding"; ());
    }
}

/// Has the GPU copy one level and slice of a texture into a buffer, for a
/// frame dump, or says why it can't.
unsafe fn encode_dump_copy(
    device: Id,
    encoder: Id,
    kernels: &[Mtl],
    texture: Id,
    pixel: u64,
    level: u32,
    slice: u32,
    (width, height): (u32, u32),
) -> Result<DumpCopy, &'static str> {
    let multisampled = msg!(texture, "sampleCount"; usize) > 1;
    if msg!(texture, "textureType"; u64) == MTL_TEX_3D {
        return Err("it's 3D");
    }
    let depth = is_depth_pixel(pixel);
    let kernel = match (depth, multisampled, is_int_pixel(pixel)) {
        (true, false, _) => 4,
        (true, true, _) => 5,
        (false, true, true) => return Err("it's multisampled integers"),
        (false, false, true) if is_signed_pixel(pixel) => 3,
        (false, false, true) => 2,
        (false, true, false) => 1,
        (false, false, false) => 0,
    };
    let ty = if multisampled {
        MTL_TEX_2D_MS
    } else {
        MTL_TEX_2D
    };
    let mode: u32 = match pixel {
        MTL_PIXEL_BGRA8_SRGB | 71 => 1,
        25 | 55 | 65 | 92 | 93 | 105 | 115 | 125 => 2,
        _ => 0,
    };
    let view = Mtl::owned(
        msg!(texture, "newTextureViewWithPixelFormat:textureType:levels:slices:",
        pixel => u64, ty => u64,
        NSRange { location: level as usize, length: 1 } => NSRange,
        NSRange { location: slice as usize, length: 1 } => NSRange),
    )
    .ok_or("Metal can't make a view of it")?;
    let size = width as usize * height as usize * 4;
    let buffer = Mtl::owned(
        msg!(device, "newBufferWithLength:options:", size => usize, MTL_RESOURCE_SHARED => u64),
    )
    .ok_or("Metal can't make a buffer for it")?;
    let info = [width, height, mode];
    msg!(encoder, "setComputePipelineState:", kernels[kernel].id() => Id; ());
    msg!(encoder, "setTexture:atIndex:", view.id() => Id, 0usize => usize; ());
    msg!(encoder, "setBuffer:offset:atIndex:", buffer.id() => Id, 0usize => usize, 0usize => usize; ());
    msg!(encoder, "setBytes:length:atIndex:", info.as_ptr() => *const u32, 12usize => usize, 1usize => usize; ());
    let threads = MTLSize {
        width: 8,
        height: 8,
        depth: 1,
    };
    let groups = MTLSize {
        width: width.div_ceil(8) as usize,
        height: height.div_ceil(8) as usize,
        depth: 1,
    };
    msg!(encoder, "dispatchThreadgroups:threadsPerThreadgroup:", groups => MTLSize, threads => MTLSize; ());
    Ok(DumpCopy {
        name: String::new(),
        buffer,
        width,
        height,
        depth,
    })
}

/// A copy's picture in BGRA, and for colors its alpha as a picture too.
unsafe fn dump_picture(copy: &DumpCopy) -> (Vec<[u8; 4]>, Option<Vec<[u8; 4]>>) {
    let count = copy.width as usize * copy.height as usize;
    let data = buffer_contents(copy.buffer.id());
    if copy.depth {
        return (
            depth_picture(std::slice::from_raw_parts(data.cast::<f32>(), count)),
            None,
        );
    }
    let rgba = std::slice::from_raw_parts(data.cast::<[u8; 4]>(), count);
    let alpha = rgba.iter().map(|c| [c[3], c[3], c[3], 255]).collect();
    (
        rgba.iter().map(|c| [c[2], c[1], c[0], c[3]]).collect(),
        Some(alpha),
    )
}

/// What a frame dump makes of the first level and slice of a Metal texture:
/// BGRA, with alpha. For tests.
pub unsafe fn frame_dump_picture(device: Id, texture: Id) -> Option<Vec<[u8; 4]>> {
    let kernels = dump_kernels(device)?;
    autoreleasepool(|| {
        let queue = Mtl::owned(msg!(device, "newCommandQueue"))?;
        let commands = msg!(queue.id(), "commandBuffer");
        let encoder = msg!(commands, "computeCommandEncoder");
        let size = (
            msg!(texture, "width"; usize) as u32,
            msg!(texture, "height"; usize) as u32,
        );
        let pixel = msg!(texture, "pixelFormat"; u64);
        let copy = encode_dump_copy(device, encoder, kernels, texture, pixel, 0, 0, size);
        msg!(encoder, "endEncoding"; ());
        msg!(commands, "commit"; ());
        msg!(commands, "waitUntilCompleted"; ());
        Some(dump_picture(&copy.ok()?).0)
    })
}

/// The 8-bit pictures of a dump's depths: stretched between the nearest and
/// farthest that aren't 0 or 1, which are usually what the pass cleared to,
/// or between all of them if there are only those. NaN and infinity are
/// magenta. In BGRA.
fn depth_picture(depths: &[f32]) -> Vec<[u8; 4]> {
    let span = |list: &mut dyn Iterator<Item = f32>| {
        list.fold((f32::MAX, f32::MIN), |(low, high), d| {
            (low.min(d), high.max(d))
        })
    };
    let finite = || depths.iter().copied().filter(|d| d.is_finite());
    let mut inside = finite().filter(|d| *d > 0.0 && *d < 1.0);
    let (mut low, mut high) = span(&mut inside);
    if low > high {
        (low, high) = span(&mut finite());
    }
    depths
        .iter()
        .map(|&d| {
            if !d.is_finite() {
                return [255, 0, 255, 255];
            }
            let v = match high > low {
                true => ((d - low) / (high - low)).clamp(0.0, 1.0).sqrt(),
                false => d.clamp(0.0, 1.0),
            };
            let v = (v * 255.0).round() as u8;
            [v, v, v, 255]
        })
        .collect()
}

/// Writes a recorded frame's pictures and notes, and logs what it couldn't
/// write.
unsafe fn write_dump(dump: Dump) {
    let mut failed = Vec::new();
    let mut write = |path: PathBuf, result: std::io::Result<()>| {
        if let Err(error) = result {
            failed.push(format!("{}: {error}", path.display()));
        }
    };
    let path = dump.folder.join("frame.txt");
    write(path.clone(), fs::write(&path, &dump.text));
    for copy in &dump.copies {
        let (pixels, alpha) = dump_picture(copy);
        let opaque: Vec<[u8; 4]> = pixels.iter().map(|&[b, g, r, _]| [b, g, r, 255]).collect();
        // Alpha goes in a picture of its own.
        if let Some(alpha) = alpha {
            let path = dump.folder.join(format!("{}-alpha.tga", copy.name));
            write(
                path.clone(),
                write_tga(&path, copy.width, copy.height, alpha.as_flattened()),
            );
        }
        let path = dump.folder.join(format!("{}.tga", copy.name));
        write(
            path.clone(),
            write_tga(&path, copy.width, copy.height, opaque.as_flattened()),
        );
    }
    match failed.is_empty() {
        true => crate::log!("d3d11: dumped a frame to {}", dump.folder.display()),
        false => crate::log!(
            "d3d11: the frame dump in {} failed for {} files: {}",
            dump.folder.display(),
            failed.len(),
            failed.join("; ")
        ),
    }
}

/// Writes an uncompressed 32-bit TGA, top row first.
fn write_tga(path: &Path, width: u32, height: u32, bgra: &[u8]) -> std::io::Result<()> {
    let mut data = vec![0u8; 18];
    data[2] = 2;
    data[12..14].copy_from_slice(&(width as u16).to_le_bytes());
    data[14..16].copy_from_slice(&(height as u16).to_le_bytes());
    data[16] = 32;
    data[17] = 0x28;
    data.extend_from_slice(bgra);
    fs::write(path, data)
}

/// Whether a back buffer of size `back` is scaled up to a drawable of size
/// `size`: if it's larger one way or both, and smaller neither way.
pub fn needs_upscale(back: (u32, u32), size: (u32, u32)) -> bool {
    size.0 >= back.0 && size.1 >= back.1 && size != back
}

/// Makes MetalFX's spatial scaler for these sizes and Metal pixel format,
/// and the texture it draws into.
unsafe fn new_scaler(
    device: Id,
    (width, height): (u32, u32),
    size: (u32, u32),
    pixel: u64,
) -> Option<(Mtl, Mtl)> {
    let desc = Mtl::owned(msg!(
        msg!(class!("MTLFXSpatialScalerDescriptor"), "alloc"),
        "init"
    ))?;
    let d = desc.id();
    msg!(d, "setInputWidth:", width as usize => usize; ());
    msg!(d, "setInputHeight:", height as usize => usize; ());
    msg!(d, "setOutputWidth:", size.0 as usize => usize; ());
    msg!(d, "setOutputHeight:", size.1 as usize => usize; ());
    msg!(d, "setColorTextureFormat:", pixel => u64; ());
    msg!(d, "setOutputTextureFormat:", pixel => u64; ());
    // Colors as they're shown, the only mode MetalFX takes for sRGB.
    msg!(d, "setColorProcessingMode:", 0 => isize; ());
    let scaler = Mtl::owned(msg!(d, "newSpatialScalerWithDevice:", device => Id))?;
    let usage = msg!(scaler.id(), "outputTextureUsage"; u64) | MTL_USAGE_SHADER_READ;
    let tex = msg!(class!("MTLTextureDescriptor"), "texture2DDescriptorWithPixelFormat:width:height:mipmapped:",
        pixel => u64, size.0 as usize => usize, size.1 as usize => usize, false => bool);
    msg!(tex, "setStorageMode:", MTL_STORAGE_PRIVATE => u64; ());
    msg!(tex, "setUsage:", usage => u64; ());
    let output = Mtl::owned(msg!(device, "newTextureWithDescriptor:", tex => Id))?;
    Some((scaler, output))
}

/// Whether MetalFX scales back buffers of this Metal pixel format. Not
/// floats, which can be outside 0 to 1 and then give NaNs at edges. Core
/// Animation scales those, as it does a window's.
pub fn metalfx_scales(pixel: u64) -> bool {
    pixel != MTL_PIXEL_RGBA16F
}

/// Where a copy reads from a texture: origin, size, mip and slice.
fn copy_region(
    src: &Resource,
    sub: u32,
    region: Option<Box3>,
) -> Option<(MTLOrigin, MTLSize, u32, u32)> {
    if sub >= src.subresources() {
        return None;
    }
    let (mip, slice, ..) = src.sub(sub);
    let dims = src.sub_size(sub);
    let b = clip_box(region.unwrap_or(whole_box(dims)), dims)?;
    let origin = MTLOrigin {
        x: b.left as usize,
        y: b.top as usize,
        z: b.front as usize,
    };
    let size = MTLSize {
        width: (b.right - b.left) as usize,
        height: (b.bottom - b.top) as usize,
        depth: (b.back - b.front) as usize,
    };
    Some((origin, size, mip, slice))
}

fn mtl_size(size: MTLSize) -> [u32; 3] {
    [size.width as u32, size.height as u32, size.depth as u32]
}

/// A box over a whole subresource of this size.
fn whole_box([width, height, depth]: [u32; 3]) -> Box3 {
    Box3 {
        left: 0,
        top: 0,
        front: 0,
        right: width,
        bottom: height,
        back: depth,
    }
}

/// The part of a box inside a subresource of this size, or `None` if that's
/// empty. Direct3D does nothing for an empty box, even one that's only
/// empty in depth, so this doesn't make empty depths one slice.
fn clip_box(b: Box3, [width, height, depth]: [u32; 3]) -> Option<Box3> {
    let b = Box3 {
        right: b.right.min(width),
        bottom: b.bottom.min(height),
        back: b.back.min(depth),
        ..b
    };
    (b.left < b.right && b.top < b.bottom && b.front < b.back).then_some(b)
}

/// The size of a copy of `size` texels to `at`, made to fit in a
/// destination of `dims`, or `None` if none of it does.
fn fit_copy(at: [u32; 3], size: [u32; 3], dims: [u32; 3]) -> Option<[u32; 3]> {
    let fitted: [u32; 3] = std::array::from_fn(|i| size[i].min(dims[i].saturating_sub(at[i])));
    fitted.iter().all(|&n| n > 0).then_some(fitted)
}

/// A buffer's byte range in a box, or `None` if the box is empty.
fn buffer_range(region: Option<Box3>, size: usize) -> Option<(usize, usize)> {
    let (start, end) = match region {
        Some(b) if b.top >= b.bottom || b.front >= b.back => return None,
        Some(b) => (b.left as usize, (b.right as usize).min(size)),
        None => (0, size),
    };
    (start < end).then_some((start, end))
}

/// Turns the 32-bit float depths that Metal copied into Direct3D's layout.
unsafe fn depth_floats_to_d3d(info: Fmt, data: *mut u8, layout: Sub) {
    for z in 0..layout.depth as usize {
        for y in 0..layout.height as usize {
            let row = data.add(z * layout.slice + y * layout.row);
            match info.bytes {
                4 => {
                    let pixels = row.cast::<u32>();
                    for x in 0..layout.width as usize {
                        let depth = f32::from_bits(pixels.add(x).read_unaligned()).clamp(0.0, 1.0);
                        pixels
                            .add(x)
                            .write_unaligned((depth * 16777215.0).round() as u32);
                    }
                }
                8 => {
                    let floats = row.cast::<u32>();
                    for x in (0..layout.width as usize).rev() {
                        let depth = floats.add(x).read_unaligned();
                        floats.add(x * 2).write_unaligned(depth);
                        floats.add(x * 2 + 1).write_unaligned(0);
                    }
                }
                _ => {}
            }
        }
    }
}

// ---- The encoding thread ----
//
// Turning a draw into Metal commands costs more than the game's own work
// for it, so the immediate context only records its calls, and a thread of
// its own runs them in order: the game's threads go on while it encodes.
// Calls that answer something, such as a Map that reads or a query's data,
// wait for the thread to catch up and then run on the game's thread. Maps
// of dynamic buffers don't wait: they get memory nothing uses straight
// away, and the thread switches the buffer to it when it gets to the Map.

/// Recorded calls of the immediate context, each stored in place after a
/// header, so recording one allocates nothing once the buffer has grown.
/// Boxing each call cost the encoding thread more in freeing them, which
/// macOS does slowly for memory another thread allocated, than in
/// encoding.
#[derive(Default)]
struct Calls {
    words: Vec<std::mem::MaybeUninit<u64>>,
    count: usize,
}

// SAFETY: only calls that are Send go in.
unsafe impl Send for Calls {}

/// Runs the call stored at the pointer, or with None only drops it.
type Thunk = unsafe fn(*mut u8, Option<&mut Imm>);

unsafe fn thunk<F: FnOnce(&mut Imm)>(at: *mut u8, imm: Option<&mut Imm>) {
    let call = ptr::read(at.cast::<F>());
    if let Some(imm) = imm {
        call(imm)
    }
}

/// Each call's header: its thunk, and its size in words.
const CALL_HEADER: usize = 2;

impl Calls {
    fn push<F: FnOnce(&mut Imm) + Send + 'static>(&mut self, call: F) {
        if align_of::<F>() > 8 {
            let call: Box<dyn FnOnce(&mut Imm) + Send> = Box::new(call);
            return self.push_aligned(move |imm: &mut Imm| call(imm));
        }
        self.push_aligned(call)
    }

    fn push_aligned<F: FnOnce(&mut Imm) + Send + 'static>(&mut self, call: F) {
        debug_assert!(align_of::<F>() <= 8);
        let words = size_of::<F>().div_ceil(8);
        let at = self.words.len();
        self.words.reserve(CALL_HEADER + words);
        // SAFETY: there's room, and the call is aligned to 8 bytes.
        unsafe {
            let base = self.words.as_mut_ptr().add(at);
            base.cast::<Thunk>().write(thunk::<F>);
            base.add(1).cast::<usize>().write(words);
            base.add(CALL_HEADER).cast::<F>().write(call);
            self.words.set_len(at + CALL_HEADER + words);
        }
        self.count += 1;
    }

    /// Hands each call to `each` in order, which must run or drop it.
    fn drain(&mut self, mut each: impl FnMut(Thunk, *mut u8)) {
        let len = self.words.len();
        // The calls move out as they go, so the buffer forgets them first.
        // If `each` panics, the rest leak.
        unsafe { self.words.set_len(0) };
        let base = self.words.as_mut_ptr();
        let mut i = 0;
        while i < len {
            // SAFETY: `push` wrote a header here and the call after it.
            unsafe {
                let thunk = base.add(i).cast::<Thunk>().read();
                let words = base.add(i + 1).cast::<usize>().read();
                each(thunk, base.add(i + CALL_HEADER).cast());
                i += CALL_HEADER + words;
            }
        }
        self.count = 0;
    }
}

impl Drop for Calls {
    fn drop(&mut self) {
        self.drain(|thunk, at| unsafe { thunk(at, None) });
    }
}

/// A context's bindings, locked: see `Context::bindings`.
enum Bindings<'a> {
    Shadow(MutexGuard<'a, State>),
    Imm(MutexGuard<'a, Imm>),
}

impl Deref for Bindings<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        match self {
            Bindings::Shadow(state) => state,
            Bindings::Imm(imm) => &imm.st,
        }
    }
}

/// A value on cache lines of its own, so writes to it don't slow another
/// thread's use of what would be next to it. Apple's lines are 128 bytes.
#[repr(align(128))]
#[derive(Default)]
struct Padded<T>(T);

impl<T> Deref for Padded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

struct Worker {
    /// The game's threads write this and `queued` for each call, and the
    /// encoding thread writes `ran`, so each has its own lines.
    queue: Padded<Mutex<Queue>>,
    /// Wakes the thread when calls come.
    work: Condvar,
    /// Wakes game threads waiting for it to catch up.
    caught_up: Condvar,
    /// Calls recorded, and calls run.
    queued: Padded<AtomicU64>,
    ran: Padded<AtomicU64>,
    /// How many calls a game thread asleep in `wait_for` wants run, or
    /// u64::MAX, so the thread can wake it as soon as they have.
    wanted: AtomicU64,
    /// The queue positions of the last Presents, oldest first.
    frames: Mutex<VecDeque<u64>>,
    /// The queue positions of Presents the thread has run, with the command
    /// buffers that end their frames, oldest first.
    shown: Mutex<VecDeque<(u64, u64)>>,
    /// A call after which the thread sends its work to the GPU, or 0.
    flush_at: AtomicU64,
    /// The game's objects it let go of, which the game's threads release.
    game_releases: Mutex<Vec<usize>>,
    releases_waiting: AtomicBool,
    /// References the thread unbound, for the game's threads to let go of.
    graves: Mutex<Vec<Grave>>,
    /// The thread, for the context to wait for it to end.
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct Queue {
    calls: Calls,
    /// The thread waits for `work`.
    sleeping: bool,
    /// A game thread waits for `caught_up`.
    waiting: bool,
    stop: bool,
}

/// How long the thread looks for more calls before it sleeps. Calls come
/// microseconds apart while the game draws, and waking it costs more.
const WORKER_SPIN: Duration = Duration::from_micros(200);

/// How long the thread waits with nothing to do before it lets go of the
/// references it unbound itself, as the game's threads haven't.
const IDLE_LET_GO: Duration = Duration::from_millis(100);

/// How often a game thread waiting for the encoding thread looks again.
const WAITER_RECHECK: Duration = Duration::from_micros(500);

/// Times a game thread had to wait for the encoding thread since the last
/// Present, for JUSTONMAC_LOG.
static FRAME_SYNCS: AtomicU32 = AtomicU32::new(0);

/// How long the encoding thread had nothing to do since the last Present,
/// for the frame log.
static FRAME_IDLE_NS: AtomicU64 = AtomicU64::new(0);

impl Worker {
    fn start(imm: Arc<Mutex<Imm>>) -> Option<Arc<Worker>> {
        let worker = Arc::new(Worker {
            queue: Padded::default(),
            work: Condvar::new(),
            caught_up: Condvar::new(),
            queued: Padded::default(),
            ran: Padded::default(),
            wanted: AtomicU64::new(u64::MAX),
            frames: Mutex::default(),
            shown: Mutex::default(),
            flush_at: AtomicU64::new(0),
            game_releases: Mutex::default(),
            releases_waiting: AtomicBool::new(false),
            graves: Mutex::default(),
            thread: Mutex::default(),
        });
        let serving = worker.clone();
        let started = std::thread::Builder::new()
            .name("d3d11 encoder".into())
            .spawn(move || {
                // The game's frame waits for this thread, so it shouldn't
                // wait for a fast core.
                unsafe extern "C" {
                    fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
                }
                const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
                unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
                ENCODER_THREAD.set(Arc::as_ptr(&serving) as usize);
                serving.serve(&imm);
                serving.hand_over();
            });
        match started {
            Ok(thread) => {
                *lock(&worker.thread) = Some(thread);
                Some(worker)
            }
            Err(error) => {
                log_once(&format!(
                    "d3d11: the encoding thread didn't start ({error}), so the game's threads encode"
                ));
                None
            }
        }
    }

    /// Queues a call, and returns its position: the calls run once it has.
    fn push(&self, call: impl FnOnce(&mut Imm) + Send + 'static) -> u64 {
        let mut queue = lock(&self.queue);
        queue.calls.push(call);
        let at = self.queued.fetch_add(1, Release) + 1;
        if queue.sleeping {
            queue.sleeping = false;
            self.work.notify_one();
        }
        at
    }

    fn stop(&self) {
        let mut queue = lock(&self.queue);
        queue.stop = true;
        self.work.notify_one();
    }

    fn serve(&self, imm: &Mutex<Imm>) {
        let mut calls = Calls::default();
        loop {
            let start = Instant::now();
            // Reading the clock costs more than a look at the count.
            let mut spins = 0u32;
            while self.queued.load(Acquire) == self.ran.load(Relaxed)
                && (!spins.is_multiple_of(64) || start.elapsed() < WORKER_SPIN)
            {
                spins = spins.wrapping_add(1);
                std::hint::spin_loop();
            }
            {
                let mut queue = lock(&self.queue);
                while queue.calls.count == 0 {
                    if queue.stop {
                        return;
                    }
                    queue.sleeping = true;
                    if lock(&self.graves).is_empty() {
                        queue = self
                            .work
                            .wait(queue)
                            .unwrap_or_else(PoisonError::into_inner);
                        continue;
                    }
                    let (again, waited) = self
                        .work
                        .wait_timeout(queue, IDLE_LET_GO)
                        .unwrap_or_else(PoisonError::into_inner);
                    queue = again;
                    if waited.timed_out() && queue.calls.count == 0 {
                        // The game went quiet after it last took them, and
                        // no Present or Flush may come for a long time.
                        queue.sleeping = false;
                        drop(queue);
                        let graves: Vec<Grave> = lock(&self.graves).drain(..).collect();
                        // Unlocked, as letting go may queue calls.
                        drop(graves);
                        // What that buried in turn waits for the next look.
                        self.send_graves();
                        queue = lock(&self.queue);
                    }
                }
                std::mem::swap(&mut queue.calls, &mut calls);
            }
            FRAME_IDLE_NS.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
            {
                let mut imm = lock(imm);
                // Only this thread changes it.
                let mut ran = self.ran.load(Relaxed);
                autoreleasepool(|| {
                    calls.drain(|thunk, at| {
                        let result =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                                thunk(at, Some(&mut imm))
                            }));
                        if result.is_err() {
                            log_once("d3d11: a call panicked on the encoding thread");
                        }
                        ran += 1;
                        // Counted as each runs, so a Present waiting for the
                        // frame before goes on without waiting for the rest.
                        self.ran.store(ran, Release);
                        self.flush_if_asked(&mut imm, ran);
                        // A waiter this misses looks again soon by itself.
                        if ran >= self.wanted.load(Relaxed) {
                            self.wake_waiters();
                        }
                    });
                });
            }
            self.send_graves();
            // `flush_after` stores `flush_at` and then reads `ran`, so one of
            // the two sees the other. A flush asked for while the calls ran
            // may have been missed until here.
            std::sync::atomic::fence(SeqCst);
            if self.flush_at.load(Relaxed) != 0 {
                self.flush_if_asked(&mut lock(imm), self.ran.load(Relaxed));
            }
            self.wake_waiters();
        }
    }

    /// As the thread ends, lets go of the references it unbound, and leaves
    /// the game's objects it let go of for whichever game thread looks next.
    fn hand_over(&self) {
        loop {
            let graves: Vec<Grave> = GRAVES.with_borrow_mut(std::mem::take);
            let sent: Vec<Grave> = lock(&self.graves).drain(..).collect();
            if graves.is_empty() && sent.is_empty() {
                break;
            }
            drop((graves, sent));
        }
        let objects = std::mem::take(&mut *lock(&self.game_releases));
        if !objects.is_empty() {
            lock(&ORPHANED_RELEASES).extend(objects);
            ORPHANS_WAITING.store(true, Release);
        }
    }

    /// Hands the references this batch of calls unbound to the game's
    /// threads.
    fn send_graves(&self) {
        let full = GRAVES.with_borrow_mut(|graves| {
            if graves.is_empty() {
                return None;
            }
            let mut all = lock(&self.graves);
            if all.len() >= MAX_GRAVES {
                return Some(std::mem::take(graves));
            }
            all.append(graves);
            drop(all);
            self.releases_waiting.store(true, Release);
            None
        });
        // Outside the borrow, as letting go may free objects.
        drop(full);
    }

    /// Sends the work to the GPU if `flush_after` asked for it by call `ran`.
    fn flush_if_asked(&self, imm: &mut Imm, ran: u64) {
        let flush_at = self.flush_at.load(Relaxed);
        if flush_at != 0
            && ran >= flush_at
            && self
                .flush_at
                .compare_exchange(flush_at, 0, Relaxed, Relaxed)
                .is_ok()
        {
            imm.exec(|ex, _| unsafe { ex.flush() });
        }
    }

    /// Wakes the game threads waiting in `wait_for`, to look again.
    fn wake_waiters(&self) {
        let mut queue = lock(&self.queue);
        if queue.waiting {
            queue.waiting = false;
            self.wanted.store(u64::MAX, SeqCst);
            self.caught_up.notify_all();
        }
    }

    /// Waits until the thread has run `calls` calls.
    fn wait_for(&self, calls: u64) {
        // The thread may let go of the last reference to its device, whose
        // teardown gets here. The calls it would wait for come after the
        // one it's in.
        if ENCODER_THREAD.get() == self as *const Worker as usize {
            return;
        }
        let start = Instant::now();
        while self.ran.load(Acquire) < calls {
            if start.elapsed() < WORKER_SPIN {
                std::hint::spin_loop();
                continue;
            }
            let mut queue = lock(&self.queue);
            loop {
                queue.waiting = true;
                self.wanted.fetch_min(calls, SeqCst);
                if self.ran.load(SeqCst) >= calls {
                    break;
                }
                // Not for long: the thread looks at `wanted` without a
                // fence, so it can miss it.
                queue = self
                    .caught_up
                    .wait_timeout(queue, WAITER_RECHECK)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            return;
        }
    }

    /// Has the thread send its work to the GPU once it has run `call`.
    /// Returns false if it may have run it already.
    fn flush_after(&self, call: u64) -> bool {
        if self.ran.load(Acquire) >= call {
            return false;
        }
        self.flush_at.fetch_max(call, SeqCst);
        self.ran.load(SeqCst) < call
    }

    /// Waits until the thread has run every call recorded so far.
    fn catch_up(&self) {
        self.wait_for(self.queued.load(Acquire));
    }

    /// Notes, on the thread, that the Present it's running ended its frame
    /// with command buffer `serial`.
    fn frame_sent(&self, serial: u64) {
        // `ran` counts the calls before this one.
        let at = self.ran.load(Relaxed) + 1;
        lock(&self.shown).push_back((at, serial));
    }

    /// Ends the frame of the Present at queue position `at`: waits until
    /// no more than `limit` frames are unfinished, on this thread or the
    /// GPU, and returns how long that took.
    fn end_frame(&self, at: u64, limit: usize, gpu: &Gpu) -> Duration {
        let oldest = {
            let mut frames = lock(&self.frames);
            frames.push_back(at);
            let mut oldest = None;
            while frames.len() > limit {
                oldest = frames.pop_front();
            }
            oldest
        };
        let start = Instant::now();
        if let Some(oldest) = oldest {
            self.wait_for(oldest);
            let serial = {
                let mut shown = lock(&self.shown);
                let mut serial = None;
                while let Some(&(position, sent)) = shown.front()
                    && position <= oldest
                {
                    shown.pop_front();
                    if position == oldest {
                        serial = Some(sent);
                    }
                }
                serial
            };
            if let Some(serial) = serial {
                frame_waits();
                unsafe { gpu.wait_sent(serial) };
            }
        }
        start.elapsed()
    }
}

// ---- Device contexts ----

/// A recorded call, replayed when a command list runs.
type Command = Box<dyn Fn(&mut Imm) + Send + Sync>;

/// A context's bindings and, for the immediate context, its link to Metal.
struct Imm {
    st: State,
    ex: Option<Exec>,
}

impl Imm {
    fn exec(&mut self, work: impl FnOnce(&mut Exec, &State)) {
        let Imm { st, ex } = self;
        let Some(ex) = ex else { return };
        // The encoding thread has a pool around each batch of calls.
        if ENCODER_THREAD.get() != 0 {
            work(ex, st)
        } else {
            autoreleasepool(|| work(ex, st))
        }
    }

    /// Like `exec`, for the calls `SetPredication` can turn off.
    fn exec_predicated(&mut self, work: impl FnOnce(&mut Exec, &State)) {
        self.exec(|ex, st| {
            if !unsafe { ex.predicated_off(st) } {
                work(ex, st)
            }
        })
    }

    fn execute(&mut self, list: &CommandList, restore: bool) {
        let saved = restore.then(|| self.st.clone());
        self.st = State::default();
        for command in &list.commands {
            command(self);
        }
        self.st = saved.unwrap_or_default();
    }
}

struct DeferredMap {
    data: Vec<u8>,
    row: usize,
    slice: usize,
    discard: bool,
}

/// Our ID3D11DeviceContext, immediate or deferred.
///
/// The immediate context is part of its device, as in Direct3D: the game's
/// references to it count as references to the device, and it doesn't hold
/// one of its own, which would keep the device alive forever.
#[repr(C)]
pub struct Context {
    head: Header,
    /// Counted only for deferred contexts.
    device: ManuallyDrop<Ref<Device>>,
    deferred: bool,
    flags: u32,
    imm: Arc<Mutex<Imm>>,
    /// For the immediate context, the thread that runs its calls.
    worker: Option<Arc<Worker>>,
    /// With an encoding thread, its queue's length just after the last
    /// flush the game asked for.
    flush_queued: AtomicU64,
    /// With an encoding thread, the bindings as the game has set them,
    /// which may be ahead of the thread's. Getters read these.
    shadow: Mutex<State>,
    /// For a deferred context, the staging resources its calls use, which
    /// go with the command list.
    staging: Mutex<Vec<Ref<Resource>>>,
    /// The same for the queries its calls begin and end, once each call.
    queries: Mutex<Vec<Ref<Query>>>,
    /// The same for the dynamic buffers it maps with WRITE_DISCARD.
    discards: Mutex<Vec<Ref<Resource>>>,
    /// The same for the back buffers its calls use.
    back_buffers: Mutex<Vec<BackBufferUse>>,
    /// The back buffers it still binds after a FinishCommandList that kept
    /// its bindings. A command list starts from no bindings, so these stay
    /// with the context rather than going with its next list.
    kept_back_buffers: Mutex<Vec<BackBufferUse>>,
    commands: Mutex<Vec<Command>>,
    maps: Mutex<HashMap<(usize, u32), DeferredMap>>,
}

static CONTEXT_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_DEVICE_CONTEXT];

/// A context. For the immediate one, `device` isn't counted.
fn new_context(device: Ref<Device>, deferred: bool, flags: u32) -> Ref<Context> {
    let ex = (!deferred).then(|| Exec::new(device.gpu.clone()));
    let imm = Arc::new(Mutex::new(Imm {
        st: State::default(),
        ex,
    }));
    let threaded = std::env::var("JUSTONMAC_D3D11_THREAD").map_or(true, |v| v != "0");
    let worker = (!deferred && threaded)
        .then(|| Worker::start(imm.clone()))
        .flatten();
    Ref::new(Context {
        head: Header::new::<Context>(CONTEXT_VTBL.ptr(), &CONTEXT_IIDS),
        device: ManuallyDrop::new(device),
        deferred,
        flags,
        imm,
        worker,
        flush_queued: AtomicU64::new(0),
        shadow: Mutex::default(),
        staging: Mutex::default(),
        queries: Mutex::default(),
        discards: Mutex::default(),
        back_buffers: Mutex::default(),
        kept_back_buffers: Mutex::default(),
        commands: Mutex::default(),
        maps: Mutex::default(),
    })
}

impl Drop for Context {
    fn drop(&mut self) {
        if self.deferred {
            unsafe { ManuallyDrop::drop(&mut self.device) };
        }
        // The thread runs what's left, then ends. Its last releases of the
        // game's objects wait for a game thread: this one, unless the thread
        // itself is letting go of the context.
        if let Some(worker) = &self.worker {
            worker.stop();
            if ENCODER_THREAD.get() == 0
                && let Some(thread) = lock(&worker.thread).take()
            {
                let _ = thread.join();
                take_game_releases(worker).let_go();
            }
        }
    }
}

unsafe extern "win64" fn ctx_add_ref(this: *mut Context) -> u32 {
    match (*this).deferred {
        true => add_ref(this.cast()),
        false => add_ref((*this).device.ptr().cast()),
    }
}

unsafe extern "win64" fn ctx_release(this: *mut Context) -> u32 {
    match (*this).deferred {
        true => release(this.cast()),
        false => device_release((*this).device.ptr()),
    }
}

unsafe extern "win64" fn ctx_query_interface(
    this: *mut Context,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    if iid.is_null() {
        return E_POINTER;
    }
    if *iid == IID_IUNKNOWN || CONTEXT_IIDS.contains(&*iid) {
        ctx_add_ref(this);
        *out = this.cast();
        return S_OK;
    }
    log_once(&format!("context has no interface {:02x?}", *iid));
    E_NOINTERFACE
}

/// The device child methods, counting references as contexts do.
const fn context_methods() -> [*const c_void; 7] {
    let mut methods = child_methods!();
    methods[0] = ctx_query_interface as *const c_void;
    methods[1] = ctx_add_ref as *const c_void;
    methods[2] = ctx_release as *const c_void;
    methods
}

/// Gives the game a reference to a context, counted as its methods count.
unsafe fn give_context(out: *mut *mut Context, context: &Ref<Context>) {
    if !out.is_null() {
        ctx_add_ref(context.ptr());
        *out = context.ptr();
    }
}

impl Context {
    /// Runs a call now, and records it too if this context is deferred.
    /// Deferred contexts have no Metal link, so only their bindings change.
    /// The immediate context's encoding thread runs its calls, in order.
    fn run(&self, call: impl Fn(&mut Imm) + Send + Sync + 'static) {
        self.run_at(call);
    }

    /// Like `run`, and returns the call's position in the encoding thread's
    /// queue, if it has one.
    fn run_at(&self, call: impl Fn(&mut Imm) + Send + Sync + 'static) -> Option<u64> {
        if let Some(worker) = &self.worker {
            return Some(worker.push(call));
        }
        call(&mut lock(&self.imm));
        if self.deferred {
            lock(&self.commands).push(Box::new(call));
        }
        None
    }

    /// Like `run`, for the immediate context's calls, which run once.
    fn run_once(&self, call: impl FnOnce(&mut Imm) + Send + 'static) -> Option<u64> {
        match &self.worker {
            Some(worker) => Some(worker.push(call)),
            None => {
                call(&mut lock(&self.imm));
                None
            }
        }
    }

    /// Changes the bindings: straight away in the game's copy, and in turn
    /// on the encoding thread.
    ///
    /// The game's copy stays locked until the call is queued, so threads
    /// that use the context at once, which Direct3D doesn't allow, still
    /// change both copies in the same order.
    fn set(&self, change: impl Fn(&mut State) + Send + Sync + 'static) {
        if self.worker.is_some() {
            let mut shadow = lock(&self.shadow);
            change(&mut shadow);
            return self.run(move |imm| change(&mut imm.st));
        }
        self.run(move |imm| change(&mut imm.st));
    }

    /// Like `set`, but does nothing when `same` finds the game's copy
    /// already as asked, as games often set what's already set.
    fn set_unless(
        &self,
        same: impl FnOnce(&State) -> bool,
        change: impl Fn(&mut State) + Send + Sync + 'static,
    ) {
        if self.worker.is_some() {
            let mut shadow = lock(&self.shadow);
            if same(&shadow) {
                return;
            }
            change(&mut shadow);
            return self.run(move |imm| change(&mut imm.st));
        }
        self.run(move |imm| change(&mut imm.st));
    }

    /// Like `set_unless`, with what's set in `data`. The encoding thread
    /// moves it in with `take`, rather than copying it with `copy`, so it
    /// doesn't change the reference counts the game's threads share. With
    /// an encoding thread, `prepare` first changes `data` as the game's
    /// copy of the bindings says, so `take` can do less.
    fn set_moving<D: Send + Sync + 'static>(
        &self,
        same: impl FnOnce(&State) -> bool,
        mut data: D,
        prepare: impl FnOnce(&State, &mut D),
        copy: impl Fn(&mut State, &D) + Send + Sync + 'static,
        take: impl FnOnce(&mut State, D) + Send + 'static,
    ) {
        if self.worker.is_none() {
            return self.run(move |imm| copy(&mut imm.st, &data));
        }
        let mut shadow = lock(&self.shadow);
        if same(&shadow) {
            return;
        }
        prepare(&shadow, &mut data);
        copy(&mut shadow, &data);
        self.run_once(move |imm| take(&mut imm.st, data));
    }

    /// The bindings as the game has set them, for getters, which then
    /// don't wait for the encoding thread.
    fn bindings(&self) -> Bindings<'_> {
        match self.worker {
            Some(_) => Bindings::Shadow(lock(&self.shadow)),
            None => Bindings::Imm(lock(&self.imm)),
        }
    }

    /// Has the encoding thread send what it has to the GPU, once however
    /// often the game asks before it gets there, unless calls came since.
    fn ask_flush(&self) {
        let flush = |imm: &mut Imm| imm.exec(|ex, _| unsafe { ex.flush() });
        let Some(worker) = &self.worker else {
            self.run_once(flush);
            return;
        };
        if self.flush_queued.load(Relaxed) >= worker.queued.load(Acquire) {
            return;
        }
        let at = worker.push(flush);
        self.flush_queued.fetch_max(at, Relaxed);
    }

    /// The bindings and Metal link, once the encoding thread has run every
    /// call so far, for calls that answer the game.
    fn locked(&self) -> MutexGuard<'_, Imm> {
        if let Some(worker) = &self.worker {
            FRAME_SYNCS.fetch_add(1, Relaxed);
            worker.catch_up();
        }
        lock(&self.imm)
    }

    fn exec(&self, work: impl Fn(&mut Exec, &State) + Send + Sync + 'static) {
        self.run(move |imm| imm.exec(&work));
    }

    fn exec_predicated(&self, work: impl Fn(&mut Exec, &State) + Send + Sync + 'static) {
        self.run(move |imm| imm.exec_predicated(&work));
    }
}

unsafe extern "win64" fn device_create_deferred_context(
    this: *mut Device,
    flags: u32,
    out: *mut *mut Context,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let device = Ref::from_raw(this).unwrap();
    *out = new_context(device, true, flags).into_raw();
    S_OK
}

unsafe fn refs<T>(list: *const *mut T, count: u32) -> Few<Option<Ref<T>>> {
    Few::new(count as usize, |i| {
        if list.is_null() {
            None
        } else {
            Ref::from_raw(*list.add(i))
        }
    })
}

/// A short list kept in place, so a recorded call that holds one doesn't
/// allocate, and the encoding thread doesn't free.
enum Few<T, const N: usize = 16> {
    Inline(usize, [T; N]),
    Heap(Vec<T>),
}

impl<T: Default, const N: usize> Few<T, N> {
    fn new(count: usize, mut item: impl FnMut(usize) -> T) -> Few<T, N> {
        if count <= N {
            Few::Inline(
                count,
                std::array::from_fn(|i| if i < count { item(i) } else { T::default() }),
            )
        } else {
            Few::Heap((0..count).map(item).collect())
        }
    }
}

impl<T, const N: usize> Few<T, N> {
    /// Hands each item to `f`, with its index.
    fn each(self, mut f: impl FnMut(usize, T)) {
        match self {
            Few::Inline(count, items) => {
                for (i, item) in items.into_iter().take(count).enumerate() {
                    f(i, item)
                }
            }
            Few::Heap(items) => {
                for (i, item) in items.into_iter().enumerate() {
                    f(i, item)
                }
            }
        }
    }
}

/// Sets slots from the game's list of references, keeping only those
/// `keep` lets bind.
unsafe fn set_list<T: 'static>(
    context: &Context,
    same: impl FnOnce(&State) -> bool,
    start: u32,
    list: Few<Option<Ref<T>>>,
    slots: fn(&mut State) -> &mut [Option<Ref<T>>],
    keep: fn(&State, &Ref<T>) -> bool,
) {
    let put = move |st: &mut State, i: usize, item: Option<Ref<T>>| {
        if let Some(slot) = slots(st).get_mut(start as usize + i)
            && let Some(old) = std::mem::replace(slot, item)
        {
            bury(old);
        }
    };
    // The game's thread drops what `keep` doesn't, so the encoding thread,
    // whose bindings are the same by then, needn't look again.
    let prepare = move |st: &State, list: &mut Few<Option<Ref<T>>>| {
        for item in list.iter_mut() {
            if item.as_ref().is_some_and(|item| !keep(st, item)) {
                *item = None;
            }
        }
    };
    let copy = move |st: &mut State, list: &Few<Option<Ref<T>>>| {
        for (i, item) in list.iter().enumerate() {
            let item = item.clone().filter(|item| keep(st, item));
            put(st, i, item);
        }
    };
    let take =
        move |st: &mut State, list: Few<Option<Ref<T>>>| list.each(|i, item| put(st, i, item));
    context.set_moving(same, list, prepare, copy, take);
}

fn cbs<const S: usize>(st: &mut State) -> &mut [Option<Ref<Resource>>] {
    &mut st.stages[S].cbs
}

fn srvs<const S: usize>(st: &mut State) -> &mut [Option<Ref<View>>] {
    &mut st.stages[S].srvs
}

fn samplers<const S: usize>(st: &mut State) -> &mut [Option<Ref<StateObject>>] {
    &mut st.stages[S].samplers
}

fn any<T>(_: &State, _: &Ref<T>) -> bool {
    true
}

impl<T, const N: usize> Deref for Few<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        match self {
            Few::Inline(count, items) => &items[..*count],
            Few::Heap(items) => items,
        }
    }
}

impl<T, const N: usize> std::ops::DerefMut for Few<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        match self {
            Few::Inline(count, items) => &mut items[..*count],
            Few::Heap(items) => items,
        }
    }
}

/// Sets the hidden counters of UAVs being bound, except where the count
/// is -1, which keeps it.
unsafe fn set_counters(context: &Context, views: &[Option<Ref<View>>], counts: *const u32) {
    if counts.is_null() {
        return;
    }
    for (i, view) in views.iter().enumerate() {
        let count = *counts.add(i);
        let Some(view) = view
            .clone()
            .filter(|v| v.resource.is_buffer() && count != u32::MAX)
        else {
            continue;
        };
        context.exec(move |ex, _| ex.set_counter(&view, count));
    }
}

/// The `i`th of a list the game passed, which may be null.
unsafe fn item<T>(list: *const *mut T, i: usize) -> Option<Ref<T>> {
    if list.is_null() {
        None
    } else {
        Ref::from_raw(*list.add(i))
    }
}

/// Sets slots on the immediate context straight away, which the game calls
/// thousands of times a frame, so without making a list.
unsafe fn set_now<T>(
    context: &Context,
    start: u32,
    count: u32,
    list: *const *mut T,
    mut set: impl FnMut(&mut Imm, usize, Option<Ref<T>>),
) -> bool {
    if context.deferred || context.worker.is_some() {
        return false;
    }
    let mut imm = lock(&context.imm);
    for i in 0..count as usize {
        set(&mut imm, start as usize + i, item(list, i));
    }
    true
}

unsafe fn set_slots<T>(slots: &mut [Option<Ref<T>>], start: u32, list: &[Option<Ref<T>>]) {
    for (i, item) in list.iter().enumerate() {
        if let Some(slot) = slots.get_mut(start as usize + i) {
            *slot = item.clone();
        }
    }
}

/// Whether the slots already hold the game's list, each item as `want`
/// would bind it. Slots past the end are ignored, as setting them is.
unsafe fn same_slots<T>(
    slots: &[Option<Ref<T>>],
    start: u32,
    count: u32,
    list: *const *mut T,
    want: impl Fn(*mut T) -> *mut T,
) -> bool {
    (0..count as usize).all(|i| {
        let item = if list.is_null() {
            null_mut()
        } else {
            want(*list.add(i))
        };
        slots
            .get(start as usize + i)
            .is_none_or(|slot| slot.as_ref().map_or(null_mut(), Ref::ptr) == item)
    })
}

fn ptr_of<T>(item: &Option<Ref<T>>) -> *mut T {
    item.as_ref().map_or(null_mut(), Ref::ptr)
}

unsafe fn get_slots<T>(slots: &[Option<Ref<T>>], start: u32, count: u32, out: *mut *mut T) {
    if out.is_null() {
        return;
    }
    for i in 0..count as usize {
        give(
            out.add(i),
            slots.get(start as usize + i).and_then(Option::as_ref),
        );
    }
}

unsafe extern "win64" fn set_cbs<const S: usize>(
    this: *mut Context,
    start: u32,
    count: u32,
    list: *const *mut Resource,
) {
    let set = |imm: &mut Imm, slot: usize, cb| {
        if let Some(slot) = imm.st.stages[S].cbs.get_mut(slot) {
            *slot = cb;
        }
    };
    if set_now(&*this, start, count, list, set) {
        return;
    }
    let same = |st: &State| same_slots(&st.stages[S].cbs, start, count, list, |cb| cb);
    set_list(&*this, same, start, refs(list, count), cbs::<S>, any);
}

unsafe extern "win64" fn set_srvs<const S: usize>(
    this: *mut Context,
    start: u32,
    count: u32,
    list: *const *mut View,
) {
    let set = |imm: &mut Imm, slot: usize, view: Option<Ref<View>>| {
        let view = view.filter(|view| !imm.st.writing(view));
        if let Some(slot) = imm.st.stages[S].srvs.get_mut(slot) {
            *slot = view;
        }
    };
    if set_now(&*this, start, count, list, set) {
        return;
    }
    let same = |st: &State| {
        let want = |view: *mut View| match view.is_null() || st.writing(&*view) {
            true => null_mut(),
            false => view,
        };
        same_slots(&st.stages[S].srvs, start, count, list, want)
    };
    let readable = |st: &State, view: &Ref<View>| !st.writing(view);
    let list = refs(list, count);
    note_views(&*this, list.iter());
    set_list(&*this, same, start, list, srvs::<S>, readable);
}

unsafe extern "win64" fn set_samplers<const S: usize>(
    this: *mut Context,
    start: u32,
    count: u32,
    list: *const *mut StateObject,
) {
    let set = |imm: &mut Imm, slot: usize, sampler| {
        if let Some(slot) = imm.st.stages[S].samplers.get_mut(slot) {
            *slot = sampler;
        }
    };
    if set_now(&*this, start, count, list, set) {
        return;
    }
    let same = |st: &State| same_slots(&st.stages[S].samplers, start, count, list, |s| s);
    set_list(&*this, same, start, refs(list, count), samplers::<S>, any);
}

unsafe extern "win64" fn set_shader<const S: usize>(
    this: *mut Context,
    shader: *mut Shader,
    _classes: *const *mut c_void,
    _count: u32,
) {
    let same = |st: &State| ptr_of(&st.stages[S].shader) == shader;
    let shader = Ref::from_raw(shader);
    (*this).set_unless(same, move |st| st.stages[S].shader = shader.clone());
}

unsafe extern "win64" fn get_cbs<const S: usize>(
    this: *mut Context,
    start: u32,
    count: u32,
    out: *mut *mut Resource,
) {
    get_slots(&(*this).bindings().stages[S].cbs, start, count, out);
}

unsafe extern "win64" fn get_srvs<const S: usize>(
    this: *mut Context,
    start: u32,
    count: u32,
    out: *mut *mut View,
) {
    get_slots(&(*this).bindings().stages[S].srvs, start, count, out);
}

unsafe extern "win64" fn get_samplers<const S: usize>(
    this: *mut Context,
    start: u32,
    count: u32,
    out: *mut *mut StateObject,
) {
    get_slots(&(*this).bindings().stages[S].samplers, start, count, out);
}

unsafe extern "win64" fn get_shader<const S: usize>(
    this: *mut Context,
    out: *mut *mut Shader,
    _classes: *mut *mut c_void,
    count: *mut u32,
) {
    give(out, (*this).bindings().stages[S].shader.as_ref());
    if !count.is_null() {
        *count = 0;
    }
}

unsafe extern "win64" fn ctx_draw_indexed(this: *mut Context, count: u32, start: u32, base: i32) {
    (*this).exec_predicated(move |ex, st| {
        ex.draw(
            st,
            Draw::Indexed {
                count,
                start,
                base,
                instances: 1,
                first_instance: 0,
            },
            None,
        )
    });
}

unsafe extern "win64" fn ctx_draw(this: *mut Context, count: u32, start: u32) {
    (*this).exec_predicated(move |ex, st| {
        ex.draw(
            st,
            Draw::Plain {
                count,
                start,
                instances: 1,
                first_instance: 0,
            },
            None,
        )
    });
}

unsafe extern "win64" fn ctx_draw_indexed_instanced(
    this: *mut Context,
    count: u32,
    instances: u32,
    start: u32,
    base: i32,
    first_instance: u32,
) {
    (*this).exec_predicated(move |ex, st| {
        ex.draw(
            st,
            Draw::Indexed {
                count,
                start,
                base,
                instances,
                first_instance,
            },
            None,
        )
    });
}

unsafe extern "win64" fn ctx_draw_instanced(
    this: *mut Context,
    count: u32,
    instances: u32,
    start: u32,
    first_instance: u32,
) {
    (*this).exec_predicated(move |ex, st| {
        ex.draw(
            st,
            Draw::Plain {
                count,
                start,
                instances,
                first_instance,
            },
            None,
        )
    });
}

unsafe extern "win64" fn ctx_draw_auto(_this: *mut Context) {
    log_once("DrawAuto needs stream output, which Metal doesn't have");
}

unsafe extern "win64" fn ctx_draw_indexed_instanced_indirect(
    this: *mut Context,
    args: *mut Resource,
    offset: u32,
) {
    let args = Ref::from_raw(args);
    (*this).exec_predicated(move |ex, st| {
        ex.draw(
            st,
            Draw::Indirect {
                offset,
                indexed: true,
            },
            args.as_ref(),
        )
    });
}

unsafe extern "win64" fn ctx_draw_instanced_indirect(
    this: *mut Context,
    args: *mut Resource,
    offset: u32,
) {
    let args = Ref::from_raw(args);
    (*this).exec_predicated(move |ex, st| {
        ex.draw(
            st,
            Draw::Indirect {
                offset,
                indexed: false,
            },
            args.as_ref(),
        )
    });
}

unsafe extern "win64" fn ctx_dispatch(this: *mut Context, x: u32, y: u32, z: u32) {
    (*this).exec_predicated(move |ex, st| ex.dispatch(st, [x, y, z], None));
}

unsafe extern "win64" fn ctx_dispatch_indirect(
    this: *mut Context,
    args: *mut Resource,
    offset: u32,
) {
    let Some(args) = Ref::from_raw(args) else {
        return;
    };
    (*this).exec_predicated(move |ex, st| ex.dispatch(st, [0; 3], Some((&args, offset))));
}

/// The bytes of a mapped subresource as a deferred context keeps them.
fn mapped_layout(r: &Resource, sub: u32) -> (usize, usize, usize) {
    if r.is_buffer() {
        let width = r.desc.width as usize;
        return (width, width, width);
    }
    let (_, _, width, height, depth) = r.sub(sub);
    let layout = sub_layout(r.fmt, width, height, depth);
    (layout.size(), layout.row, layout.slice)
}

/// Maps a dynamic resource for the immediate context without waiting for
/// its encoding thread, or returns None. A dynamic buffer only takes
/// WRITE_DISCARD, which gets memory nothing uses, and WRITE_NO_OVERWRITE,
/// which gets what the last discard did. A dynamic texture's memory is the
/// game's until it unmaps.
unsafe fn map_now(
    context: &Context,
    r: &Ref<Resource>,
    sub: u32,
    ty: u32,
) -> Option<Result<MappedSubresource, i32>> {
    context.worker.as_ref()?;
    if r.desc.usage != USAGE_DYNAMIC {
        return None;
    }
    match &r.kind {
        Kind::Buffer(memory) => {
            let data = match ty {
                MAP_WRITE_DISCARD => {
                    let gpu = &context.device.gpu;
                    let completed = gpu.completed.load(Relaxed);
                    let mut m = lock(memory);
                    let fresh = match m.spare.front() {
                        Some((_, serial)) if *serial <= completed => m.spare.pop_front()?.0,
                        _ => {
                            let size = r.desc.width as usize;
                            gpu.reuse_buffer(size).or_else(|| gpu.new_buffer(size))?
                        }
                    };
                    m.game_data = buffer_contents(fresh.id());
                    m.list_discard = 0;
                    let data = m.game_data;
                    drop(m);
                    let r = r.clone();
                    context.run_once(move |imm| imm.exec(|ex, _| ex.adopt(&r, fresh)));
                    data
                }
                MAP_WRITE_NO_OVERWRITE => {
                    let list = lock(memory).list_discard;
                    if list != 0 {
                        // Only the game's thread queues calls, so nothing
                        // after the list changes the buffer's memory yet.
                        FRAME_SYNCS.fetch_add(1, Relaxed);
                        context.worker.as_ref()?.wait_for(list);
                        let mut m = lock(memory);
                        m.game_data = m.data;
                        m.list_discard = 0;
                    }
                    lock(memory).game_data
                }
                _ => return Some(Err(E_INVALIDARG)),
            };
            Some(Ok(MappedSubresource {
                pData: data.cast(),
                RowPitch: r.desc.width,
                DepthPitch: r.desc.width,
            }))
        }
        Kind::Texture(texture) => {
            if sub >= r.subresources() {
                return Some(Err(E_INVALIDARG));
            }
            let (_, _, width, height, depth) = r.sub(sub);
            let layout = sub_layout(r.fmt, width, height, depth);
            let mut memory = vec![0u8; layout.size()];
            let data = memory.as_mut_ptr();
            lock(&texture.mapped).insert(sub, (memory, layout));
            Some(Ok(MappedSubresource {
                pData: data.cast(),
                RowPitch: layout.row as u32,
                DepthPitch: layout.slice as u32,
            }))
        }
        Kind::Staging(_) => None,
    }
}

/// Notes dynamic buffers that a command list maps with WRITE_DISCARD: in
/// a deferred context's next list, or for the immediate context, at the
/// queue position `at` of the call that runs the list.
fn note_discards(context: &Context, buffers: Vec<Ref<Resource>>, at: Option<u64>) {
    if context.deferred {
        let mut discards = lock(&context.discards);
        for r in buffers {
            if !discards.contains(&r) {
                discards.push(r);
            }
        }
        return;
    }
    let Some(at) = at else { return };
    for r in buffers {
        if let Kind::Buffer(memory) = &r.kind {
            let mut m = lock(memory);
            m.list_discard = m.list_discard.max(at);
        }
    }
}

/// A deferred context's or command list's use of a back buffer, counted
/// while it lasts.
struct BackBufferUse(Ref<Resource>);

impl BackBufferUse {
    fn new(r: Ref<Resource>) -> BackBufferUse {
        r.list_uses.fetch_add(1, Relaxed);
        BackBufferUse(r)
    }
}

impl Clone for BackBufferUse {
    fn clone(&self) -> BackBufferUse {
        BackBufferUse::new(self.0.clone())
    }
}

impl Drop for BackBufferUse {
    fn drop(&mut self) {
        self.0.list_uses.fetch_sub(1, Relaxed);
    }
}

/// Notes that a deferred context's calls use `r`, if it's a back buffer.
/// The command list they go into then holds it.
fn note_back_buffer(context: &Context, r: &Ref<Resource>) {
    if !context.deferred || !r.back_buffer.load(Relaxed) {
        return;
    }
    let mut uses = lock(&context.back_buffers);
    if !uses.iter().any(|u| u.0 == *r) {
        uses.push(BackBufferUse::new(r.clone()));
    }
}

/// The same for views.
fn note_views<'a>(context: &Context, views: impl IntoIterator<Item = &'a Option<Ref<View>>>) {
    if context.deferred {
        for view in views.into_iter().flatten() {
            note_back_buffer(context, &view.resource);
        }
    }
}

/// A staging resource's memory for subresource `sub`, once the GPU is done
/// with it.
unsafe fn staging_memory(r: &Resource, sub: u32) -> Result<MappedSubresource, i32> {
    match &r.kind {
        Kind::Staging(staging) => {
            let Some(layout) = staging.subs.get(sub as usize).copied() else {
                return Err(E_INVALIDARG);
            };
            let data = staging.data.add(layout.offset);
            let mut floats = lock(&staging.depth_floats);
            if std::mem::take(&mut floats[sub as usize]) {
                depth_floats_to_d3d(r.fmt, data, layout);
            }
            Ok(MappedSubresource {
                pData: data.cast(),
                RowPitch: layout.row as u32,
                DepthPitch: layout.slice as u32,
            })
        }
        Kind::Buffer(memory) => Ok(MappedSubresource {
            pData: lock(memory).data.cast(),
            RowPitch: r.desc.width,
            DepthPitch: r.desc.width,
        }),
        Kind::Texture(_) => Err(E_INVALIDARG),
    }
}

/// A queued call's use of a staging resource. While there are any, a Map
/// of it waits for the encoding thread. A deferred context's go with its
/// command list, and count once the list is queued.
struct QueuedUse(Ref<Resource>);

impl QueuedUse {
    fn new(context: &Context, r: &Ref<Resource>) -> Option<QueuedUse> {
        note_back_buffer(context, r);
        if r.desc.usage != USAGE_STAGING {
            return None;
        }
        if context.deferred {
            let mut staging = lock(&context.staging);
            if !staging.contains(r) {
                staging.push(r.clone());
            }
            return None;
        }
        let worker = context.worker.as_ref()?;
        r.queued.fetch_add(1, Relaxed);
        // The call is queued next, as only one thread may use the
        // immediate context at a time.
        r.last_queued
            .fetch_max(worker.queued.load(Acquire) + 1, Relaxed);
        Some(QueuedUse(r.clone()))
    }
}

impl Drop for QueuedUse {
    fn drop(&mut self) {
        self.0.queued.fetch_sub(1, Release);
    }
}

/// Maps a staging resource for the immediate context without waiting for
/// its encoding thread, if no queued call uses it: then only the GPU can
/// still be using it. Returns None to wait for the thread after all.
unsafe fn map_staging_now(
    context: &Context,
    r: &Resource,
    sub: u32,
    ty: u32,
    flags: u32,
) -> Option<Result<MappedSubresource, i32>> {
    let worker = context.worker.as_ref()?;
    if r.desc.usage != USAGE_STAGING
        || !matches!(ty, MAP_READ | MAP_WRITE | MAP_READ_WRITE)
        || matches!(r.kind, Kind::Texture(_))
    {
        return None;
    }
    let wait = flags & MAP_FLAG_DO_NOT_WAIT == 0;
    if r.queued.load(Acquire) > 0 {
        // Sent to the GPU as soon as the thread has run the last call that
        // uses it, rather than after what came since.
        let last = r.last_queued.load(Relaxed);
        if !worker.flush_after(last) {
            context.ask_flush();
        }
        if !wait {
            return Some(Err(DXGI_ERROR_WAS_STILL_DRAWING));
        }
        // Only until the thread has run the calls that use it.
        FRAME_SYNCS.fetch_add(1, Relaxed);
        worker.wait_for(last);
        if r.queued.load(Acquire) > 0 {
            return None;
        }
    }
    let gpu = &context.device.gpu;
    let used = r.used.load(Acquire);
    if !gpu.done(used) {
        // Not sent yet: the encoding thread has to send it.
        if used > gpu.sent.load(Acquire) {
            if !wait {
                context.ask_flush();
                return Some(Err(DXGI_ERROR_WAS_STILL_DRAWING));
            }
            context.ask_flush();
            worker.wait_for(context.flush_queued.load(Relaxed));
            if used > gpu.sent.load(Acquire) {
                return None;
            }
        }
        if !wait {
            return Some(Err(DXGI_ERROR_WAS_STILL_DRAWING));
        }
        gpu.wait_sent(used);
    }
    Some(staging_memory(r, sub))
}

unsafe extern "win64" fn ctx_map(
    this: *mut Context,
    resource: *mut Resource,
    sub: u32,
    ty: u32,
    flags: u32,
    out: *mut MappedSubresource,
) -> i32 {
    if resource.is_null() {
        return E_INVALIDARG;
    }
    let context = &*this;
    let Some(r) = Ref::from_raw(resource) else {
        return E_INVALIDARG;
    };
    let r = &r;
    let result = if context.deferred {
        if !matches!(ty, MAP_WRITE_DISCARD | MAP_WRITE_NO_OVERWRITE) || sub >= r.subresources() {
            Err(E_INVALIDARG)
        } else {
            let (size, row, slice) = mapped_layout(r, sub);
            let mut maps = lock(&context.maps);
            let entry = maps
                .entry((resource as usize, sub))
                .or_insert_with(|| DeferredMap {
                    data: vec![0; size],
                    row,
                    slice,
                    discard: true,
                });
            entry.discard = ty == MAP_WRITE_DISCARD;
            Ok(MappedSubresource {
                pData: entry.data.as_mut_ptr().cast(),
                RowPitch: row as u32,
                DepthPitch: slice as u32,
            })
        }
    } else if let Some(mapped) = map_now(context, r, sub, ty) {
        mapped
    } else if let Some(mapped) = map_staging_now(context, r, sub, ty, flags) {
        mapped
    } else {
        let mut imm = context.locked();
        let ex = imm.ex.as_mut().expect("the immediate context has Metal");
        autoreleasepool(|| ex.map(r, sub, ty, flags))
    };
    match result {
        Ok(mapped) => {
            if !out.is_null() {
                *out = mapped;
            }
            S_OK
        }
        Err(code) => {
            if !out.is_null() {
                *out = MappedSubresource {
                    pData: null_mut(),
                    RowPitch: 0,
                    DepthPitch: 0,
                };
            }
            code
        }
    }
}

unsafe extern "win64" fn ctx_unmap(this: *mut Context, resource: *mut Resource, sub: u32) {
    let context = &*this;
    let Some(r) = Ref::from_raw(resource) else {
        return;
    };
    if context.deferred {
        let Some((data, row, slice, discard)) = lock(&context.maps)
            .get(&(resource as usize, sub))
            .map(|m| (m.data.clone(), m.row, m.slice, m.discard))
        else {
            return;
        };
        if discard && matches!(r.kind, Kind::Buffer(_)) {
            note_discards(context, vec![r.clone()], None);
        }
        context.exec(move |ex, _| ex.write_mapped(&r, sub, &data, discard, row, slice));
    } else if let Kind::Texture(texture) = &r.kind {
        // The memory goes with the call, as the game may map it again first.
        let Some((memory, layout)) = lock(&texture.mapped).remove(&sub) else {
            return;
        };
        context.run_once(move |imm| imm.exec(|ex, _| ex.upload_mapped(&r, sub, &memory, layout)));
    }
}

unsafe extern "win64" fn ctx_ia_set_input_layout(this: *mut Context, layout: *mut InputLayout) {
    let same = |st: &State| ptr_of(&st.layout) == layout;
    let layout = Ref::from_raw(layout);
    (*this).set_unless(same, move |st| st.layout = layout.clone());
}

unsafe extern "win64" fn ctx_ia_set_vertex_buffers(
    this: *mut Context,
    start: u32,
    count: u32,
    list: *const *mut Resource,
    strides: *const u32,
    offsets: *const u32,
) {
    let number = |list: *const u32, i: usize| if list.is_null() { 0 } else { *list.add(i) };
    let set = |imm: &mut Imm, slot: usize, buffer| {
        if let Some(vb) = imm.st.vbs.get_mut(slot) {
            let i = slot - start as usize;
            *vb = VertexBuffer {
                buffer,
                stride: number(strides, i),
                offset: number(offsets, i),
            };
        }
    };
    if set_now(&*this, start, count, list, set) {
        return;
    }
    let same = |st: &State| {
        (0..count as usize).all(|i| {
            let buffer = if list.is_null() {
                null_mut()
            } else {
                *list.add(i)
            };
            st.vbs.get(start as usize + i).is_none_or(|vb| {
                ptr_of(&vb.buffer) == buffer
                    && vb.stride == number(strides, i)
                    && vb.offset == number(offsets, i)
            })
        })
    };
    // Few at a time, so the recorded call is small.
    let buffers: Few<VertexBuffer, 4> = Few::new(count as usize, |i| VertexBuffer {
        buffer: if list.is_null() {
            None
        } else {
            Ref::from_raw(*list.add(i))
        },
        stride: number(strides, i),
        offset: number(offsets, i),
    });
    let put = move |st: &mut State, i: usize, vb: VertexBuffer| {
        if let Some(slot) = st.vbs.get_mut(start as usize + i)
            && let Some(old) = std::mem::replace(slot, vb).buffer
        {
            bury(old);
        }
    };
    let copy = move |st: &mut State, buffers: &Few<VertexBuffer, 4>| {
        for (i, vb) in buffers.iter().enumerate() {
            put(st, i, vb.clone());
        }
    };
    let take =
        move |st: &mut State, buffers: Few<VertexBuffer, 4>| buffers.each(|i, vb| put(st, i, vb));
    (*this).set_moving(same, buffers, |_, _| {}, copy, take);
}

unsafe extern "win64" fn ctx_ia_set_index_buffer(
    this: *mut Context,
    buffer: *mut Resource,
    format: u32,
    offset: u32,
) {
    let same =
        |st: &State| ptr_of(&st.ib) == buffer && st.ib_format == format && st.ib_offset == offset;
    let buffer = Ref::from_raw(buffer);
    (*this).set_unless(same, move |st| {
        st.ib = buffer.clone();
        st.ib_format = format;
        st.ib_offset = offset;
    });
}

unsafe extern "win64" fn ctx_ia_set_primitive_topology(this: *mut Context, topology: u32) {
    let same = |st: &State| st.topology == topology;
    (*this).set_unless(same, move |st| st.topology = topology);
}

/// Counts a query's Begin or End as pending while the immediate context's
/// call for it waits for the encoding thread, until the call is dropped.
struct QueryCall(Ref<Query>);

impl QueryCall {
    /// None for a deferred context: its calls count when a command list
    /// with them is queued.
    fn new(context: &Context, query: &Ref<Query>) -> Option<QueryCall> {
        if context.deferred {
            lock(&context.queries).push(query.clone());
            return None;
        }
        query.pending.fetch_add(1, Relaxed);
        Some(QueryCall(query.clone()))
    }
}

impl Drop for QueryCall {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Release);
    }
}

unsafe extern "win64" fn ctx_begin(this: *mut Context, query: *mut Query) {
    let Some(query) = Ref::from_raw(query) else {
        return;
    };
    let call = QueryCall::new(&*this, &query);
    (*this).exec(move |ex, _| {
        let _ = &call;
        ex.begin_query(&query);
    });
}

unsafe extern "win64" fn ctx_end(this: *mut Context, query: *mut Query) {
    let Some(query) = Ref::from_raw(query) else {
        return;
    };
    let call = QueryCall::new(&*this, &query);
    (*this).exec(move |ex, _| {
        let _ = &call;
        ex.end_query(&query);
    });
}

/// A finished query's answer, written to `data`.
/// The samples counted in occlusion result slots.
unsafe fn visible_samples(gpu: &Gpu, slots: &[u32]) -> u64 {
    let counts = buffer_contents(gpu.visibility.id()).cast::<u64>();
    slots.iter().map(|&slot| *counts.add(slot as usize)).sum()
}

unsafe fn query_answer(gpu: &Gpu, query: &Query, data: *mut c_void, size: u32) -> i32 {
    if data.is_null() || size == 0 {
        return S_OK;
    }
    let (samples, time) = {
        let state = lock(&query.state);
        // Read under the lock, while the query still has its slots.
        let samples = state
            .samples
            .unwrap_or_else(|| visible_samples(gpu, &state.slots));
        (samples, state.time)
    };
    let mut answer = [0u8; 88];
    match query.ty {
        QUERY_EVENT => answer[..4].copy_from_slice(&1u32.to_le_bytes()),
        QUERY_OCCLUSION | QUERY_OCCLUSION_PREDICATE => {
            if query.ty == QUERY_OCCLUSION {
                answer[..8].copy_from_slice(&samples.to_le_bytes());
            } else {
                answer[..4].copy_from_slice(&((samples > 0) as u32).to_le_bytes());
            }
        }
        QUERY_TIMESTAMP => answer[..8].copy_from_slice(&time.to_le_bytes()),
        QUERY_TIMESTAMP_DISJOINT => answer[..8].copy_from_slice(&1_000_000_000u64.to_le_bytes()),
        _ => {}
    }
    let size = (size as usize).min(query_size(query.ty) as usize);
    ptr::copy_nonoverlapping(answer.as_ptr(), data.cast::<u8>(), size);
    S_OK
}

unsafe extern "win64" fn ctx_get_data(
    this: *mut Context,
    query: *mut Query,
    data: *mut c_void,
    size: u32,
    flags: u32,
) -> i32 {
    let context = &*this;
    if query.is_null() || context.deferred {
        return DXGI_ERROR_INVALID_CALL;
    }
    let query = &*query;
    if context.worker.is_none() {
        let mut imm = lock(&context.imm);
        let ex = imm.ex.as_mut().expect("the immediate context has Metal");
        return autoreleasepool(|| ex.query_data(query, data, size, flags));
    }
    // Without waiting for the encoding thread: the answer isn't ready until
    // it has run the query's calls and the GPU has finished them.
    const DONOTFLUSH: u32 = 1;
    let gpu = &context.device.gpu;
    if query.pending.load(Acquire) > 0 {
        if flags & DONOTFLUSH == 0 {
            context.ask_flush();
        }
        return S_FALSE;
    }
    let (serial, ended) = {
        let state = lock(&query.state);
        (state.serial, state.ended)
    };
    if !ended && query.ty != QUERY_TIMESTAMP_DISJOINT {
        return DXGI_ERROR_INVALID_CALL;
    }
    if ended && !gpu.done(serial) {
        if flags & DONOTFLUSH == 0 && serial > gpu.sent.load(Acquire) {
            context.ask_flush();
        }
        return S_FALSE;
    }
    query_answer(gpu, query, data, size)
}

unsafe extern "win64" fn ctx_set_predication(
    this: *mut Context,
    predicate: *mut Query,
    value: i32,
) {
    let predicate = Ref::from_raw(predicate);
    (*this).set(move |st| {
        st.predicate = predicate.clone();
        st.predicate_value = value;
    });
}

const KEEP: u32 = u32::MAX;

unsafe extern "win64" fn ctx_om_set_render_targets(
    this: *mut Context,
    count: u32,
    rtvs: *const *mut View,
    dsv: *mut View,
) {
    let rtvs = refs(rtvs, count.min(RT_SLOTS as u32));
    let dsv = Ref::from_raw(dsv);
    note_views(&*this, rtvs.iter().chain([&dsv]));
    (*this).set(move |st| {
        st.rtvs = nones();
        set_slots(&mut st.rtvs, 0, &rtvs);
        st.dsv = dsv.clone();
        st.unbind_inputs(&rtvs);
        st.unbind_inputs(std::slice::from_ref(&dsv));
    });
}

unsafe extern "win64" fn ctx_om_set_render_targets_and_uavs(
    this: *mut Context,
    count: u32,
    rtvs: *const *mut View,
    dsv: *mut View,
    uav_start: u32,
    uav_count: u32,
    uavs: *const *mut View,
    initial_counts: *const u32,
) {
    let targets =
        (count != KEEP).then(|| (refs(rtvs, count.min(RT_SLOTS as u32)), Ref::from_raw(dsv)));
    let uavs = (uav_count != KEEP).then(|| refs(uavs, uav_count.min(UAV_SLOTS as u32)));
    if let Some((rtvs, dsv)) = &targets {
        note_views(&*this, rtvs.iter().chain([dsv]));
    }
    if let Some(uavs) = &uavs {
        note_views(&*this, uavs.iter());
        set_counters(&*this, uavs, initial_counts);
    }
    (*this).set(move |st| {
        if let Some((rtvs, dsv)) = &targets {
            st.rtvs = nones();
            set_slots(&mut st.rtvs, 0, rtvs);
            st.dsv = dsv.clone();
            st.unbind_inputs(rtvs);
            st.unbind_inputs(std::slice::from_ref(dsv));
        }
        if let Some(uavs) = &uavs {
            st.ps_uavs = nones();
            set_slots(&mut st.ps_uavs, uav_start, uavs);
            st.unbind_inputs(uavs);
        }
    });
}

unsafe extern "win64" fn ctx_om_set_blend_state(
    this: *mut Context,
    state: *mut StateObject,
    factor: *const [f32; 4],
    mask: u32,
) {
    let factor = if factor.is_null() { [1.0; 4] } else { *factor };
    let same = |st: &State| {
        ptr_of(&st.blend) == state && st.blend_factor == factor && st.sample_mask == mask
    };
    let state = Ref::from_raw(state);
    (*this).set_unless(same, move |st| {
        st.blend = state.clone();
        st.blend_factor = factor;
        st.sample_mask = mask;
    });
}

unsafe extern "win64" fn ctx_om_set_depth_stencil_state(
    this: *mut Context,
    state: *mut StateObject,
    stencil_ref: u32,
) {
    let same = |st: &State| ptr_of(&st.depth) == state && st.stencil_ref == stencil_ref;
    let state = Ref::from_raw(state);
    (*this).set_unless(same, move |st| {
        st.depth = state.clone();
        st.stencil_ref = stencil_ref;
    });
}

unsafe extern "win64" fn ctx_so_set_targets(
    this: *mut Context,
    count: u32,
    buffers: *const *mut Resource,
    offsets: *const u32,
) {
    let buffers = refs(buffers, count.min(4));
    let offsets: Vec<u32> = (0..buffers.len())
        .map(|i| {
            if offsets.is_null() {
                0
            } else {
                *offsets.add(i)
            }
        })
        .collect();
    if buffers.iter().any(Option::is_some) {
        log_once("Metal has no stream output");
    }
    (*this).set(move |st| {
        st.so = nones();
        set_slots(&mut st.so, 0, &buffers);
        for (i, offset) in offsets.iter().enumerate() {
            st.so_offsets[i] = *offset;
        }
    });
}

unsafe extern "win64" fn ctx_rs_set_state(this: *mut Context, state: *mut StateObject) {
    let same = |st: &State| ptr_of(&st.raster) == state;
    let state = Ref::from_raw(state);
    (*this).set_unless(same, move |st| st.raster = state.clone());
}

unsafe extern "win64" fn ctx_rs_set_viewports(
    this: *mut Context,
    count: u32,
    viewports: *const Viewport,
) {
    let given: &[Viewport] = if viewports.is_null() {
        &[]
    } else {
        std::slice::from_raw_parts(viewports, count.min(16) as usize)
    };
    let same = |st: &State| st.viewports == given;
    let viewports = given.to_vec();
    (*this).set_unless(same, move |st| st.viewports = viewports.clone());
}

unsafe extern "win64" fn ctx_rs_set_scissor_rects(
    this: *mut Context,
    count: u32,
    rects: *const Rect,
) {
    let given: &[Rect] = if rects.is_null() {
        &[]
    } else {
        std::slice::from_raw_parts(rects, count.min(16) as usize)
    };
    let same = |st: &State| st.scissors == given;
    let rects = given.to_vec();
    (*this).set_unless(same, move |st| st.scissors = rects.clone());
}

unsafe extern "win64" fn ctx_copy_subresource_region(
    this: *mut Context,
    dst: *mut Resource,
    dst_sub: u32,
    x: u32,
    y: u32,
    z: u32,
    src: *mut Resource,
    src_sub: u32,
    region: *const Box3,
) {
    let (Some(dst), Some(src)) = (Ref::from_raw(dst), Ref::from_raw(src)) else {
        return;
    };
    let region = region.as_ref().copied();
    let uses = (QueuedUse::new(&*this, &dst), QueuedUse::new(&*this, &src));
    (*this).exec_predicated(move |ex, _| {
        let _ = &uses;
        ex.copy(&dst, dst_sub, [x, y, z], &src, src_sub, region)
    });
}

unsafe extern "win64" fn ctx_copy_resource(
    this: *mut Context,
    dst: *mut Resource,
    src: *mut Resource,
) {
    let (Some(dst), Some(src)) = (Ref::from_raw(dst), Ref::from_raw(src)) else {
        return;
    };
    let uses = (QueuedUse::new(&*this, &dst), QueuedUse::new(&*this, &src));
    (*this).exec_predicated(move |ex, _| {
        let _ = &uses;
        for sub in 0..src.subresources().min(dst.subresources()) {
            ex.copy(&dst, sub, [0; 3], &src, sub, None);
        }
    });
}

/// How many bytes UpdateSubresource reads from the game, which is 0 for an
/// empty box.
fn update_size(r: &Resource, sub: u32, region: Option<Box3>, row: usize, slice: usize) -> usize {
    if r.is_buffer() {
        return buffer_range(region, r.desc.width as usize).map_or(0, |(start, end)| end - start);
    }
    if sub >= r.subresources() {
        return 0;
    }
    let dims = r.sub_size(sub);
    let Some(b) = clip_box(region.unwrap_or(whole_box(dims)), dims) else {
        return 0;
    };
    let info = r.fmt;
    let row_bytes = (b.right - b.left).div_ceil(info.block) as usize * info.bytes as usize;
    let rows = (b.bottom - b.top).div_ceil(info.block) as usize;
    let slices = (b.back - b.front) as usize;
    let row = if row == 0 { row_bytes } else { row };
    let slice = if slice == 0 { row * rows } else { slice };
    (slices - 1) * slice + (rows - 1) * row + row_bytes
}

unsafe extern "win64" fn ctx_update_subresource(
    this: *mut Context,
    dst: *mut Resource,
    sub: u32,
    region: *const Box3,
    data: *const c_void,
    row: u32,
    slice: u32,
) {
    let context = &*this;
    let Some(dst) = Ref::from_raw(dst) else {
        return;
    };
    if data.is_null() {
        return;
    }
    let region = region.as_ref().copied();
    let (row, slice) = (row as usize, slice as usize);
    if context.deferred || context.worker.is_some() {
        let size = update_size(&dst, sub, region, row, slice);
        if size == 0 {
            return;
        }
        let bytes = std::slice::from_raw_parts(data.cast::<u8>(), size).to_vec();
        let used = QueuedUse::new(context, &dst);
        context.exec_predicated(move |ex, _| {
            let _ = &used;
            ex.update(&dst, sub, region, bytes.as_ptr(), row, slice)
        });
    } else {
        lock(&context.imm)
            .exec_predicated(|ex, _| ex.update(&dst, sub, region, data.cast(), row, slice));
    }
}

unsafe extern "win64" fn ctx_copy_structure_count(
    this: *mut Context,
    dst: *mut Resource,
    offset: u32,
    uav: *mut View,
) {
    let (Some(dst), Some(uav)) = (Ref::from_raw(dst), Ref::from_raw(uav)) else {
        return;
    };
    let used = QueuedUse::new(&*this, &dst);
    (*this).exec_predicated(move |ex, _| {
        let _ = &used;
        let (Some(counter), Some(target)) = (uav.counter(), dst.buffer()) else { return };
        if offset as usize + 4 > dst.desc.width as usize {
            return;
        }
        ex.mark_written(&dst);
        let blit = ex.blit();
        msg!(blit, "copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:",
            counter => Id, 0usize => usize, target => Id, offset as usize => usize, 4usize => usize; ());
    });
}

unsafe extern "win64" fn ctx_clear_render_target_view(
    this: *mut Context,
    view: *mut View,
    color: *const [f32; 4],
) {
    let Some(view) = Ref::from_raw(view) else {
        return;
    };
    note_back_buffer(&*this, &view.resource);
    let color = if color.is_null() { [0.0; 4] } else { *color };
    (*this).exec_predicated(move |ex, _| ex.clear_target(&view, Some(color), None, None));
}

unsafe extern "win64" fn ctx_clear_uav_uint(
    this: *mut Context,
    view: *mut View,
    values: *const [u32; 4],
) {
    let Some(view) = Ref::from_raw(view) else {
        return;
    };
    note_back_buffer(&*this, &view.resource);
    let values = if values.is_null() { [0; 4] } else { *values };
    let floats = values.map(|v| v as f32);
    (*this).exec_predicated(move |ex, _| ex.clear_uav(&view, floats, values, true));
}

unsafe extern "win64" fn ctx_clear_uav_float(
    this: *mut Context,
    view: *mut View,
    values: *const [f32; 4],
) {
    let Some(view) = Ref::from_raw(view) else {
        return;
    };
    note_back_buffer(&*this, &view.resource);
    let values = if values.is_null() { [0.0; 4] } else { *values };
    let uints = values.map(|v| v as u32);
    (*this).exec_predicated(move |ex, _| ex.clear_uav(&view, values, uints, false));
}

unsafe extern "win64" fn ctx_clear_depth_stencil_view(
    this: *mut Context,
    view: *mut View,
    flags: u32,
    depth: f32,
    stencil: u8,
) {
    let Some(view) = Ref::from_raw(view) else {
        return;
    };
    note_back_buffer(&*this, &view.resource);
    let depth = (flags & CLEAR_DEPTH != 0).then_some(depth);
    let stencil = (flags & CLEAR_STENCIL != 0 && has_stencil_pixel(view.pixel)).then_some(stencil);
    if depth.is_none() && stencil.is_none() {
        return;
    }
    (*this).exec_predicated(move |ex, _| ex.clear_target(&view, None, depth, stencil));
}

unsafe extern "win64" fn ctx_generate_mips(this: *mut Context, view: *mut View) {
    let Some(view) = Ref::from_raw(view) else {
        return;
    };
    note_back_buffer(&*this, &view.resource);
    (*this).exec_predicated(move |ex, _| ex.generate_mips(&view));
}

/// Keeps the clamp for GetResourceMinLOD. Sampling doesn't follow it:
/// Metal can only clamp in a sampler, which other textures share, and Just
/// Cause 3 never sets one.
unsafe extern "win64" fn ctx_set_resource_min_lod(
    _this: *mut Context,
    resource: *mut Resource,
    lod: f32,
) {
    if resource.is_null() {
        return;
    }
    if lod != 0.0 {
        log_once("SetResourceMinLOD is set, but sampling doesn't follow it");
    }
    (*resource).min_lod.store(lod.to_bits(), Relaxed);
}

unsafe extern "win64" fn ctx_get_resource_min_lod(
    _this: *mut Context,
    resource: *mut Resource,
) -> f32 {
    if resource.is_null() {
        0.0
    } else {
        f32::from_bits((*resource).min_lod.load(Relaxed))
    }
}

unsafe extern "win64" fn ctx_resolve_subresource(
    this: *mut Context,
    dst: *mut Resource,
    dst_sub: u32,
    src: *mut Resource,
    src_sub: u32,
    format: u32,
) {
    let (Some(dst), Some(src)) = (Ref::from_raw(dst), Ref::from_raw(src)) else {
        return;
    };
    note_back_buffer(&*this, &dst);
    note_back_buffer(&*this, &src);
    (*this).exec_predicated(move |ex, _| ex.resolve(&dst, dst_sub, &src, src_sub, format));
}

unsafe extern "win64" fn ctx_execute_command_list(
    this: *mut Context,
    list: *mut CommandList,
    restore: i32,
) {
    let Some(list) = Ref::from_raw(list) else {
        return;
    };
    let context = &*this;
    // Locked until the call is queued, as in `Context::set`.
    let mut shadow = context.worker.as_ref().map(|_| lock(&context.shadow));
    if restore == 0
        && let Some(shadow) = &mut shadow
    {
        **shadow = State::default();
    }
    // Staging maps wait for the encoding thread while it hasn't run the
    // list, but only for what the list uses.
    let uses: Vec<QueuedUse> = list
        .staging
        .iter()
        .filter_map(|r| QueuedUse::new(context, r))
        .collect();
    let calls: Vec<QueryCall> = list
        .queries
        .iter()
        .filter_map(|q| QueryCall::new(context, q))
        .collect();
    let discards = list.discards.clone();
    let at = context.run_at(move |imm| {
        let _ = (&uses, &calls);
        imm.execute(&list, restore != 0);
    });
    note_discards(context, discards, at);
    drop(shadow);
}

unsafe extern "win64" fn ctx_cs_set_uavs(
    this: *mut Context,
    start: u32,
    count: u32,
    list: *const *mut View,
    initial_counts: *const u32,
) {
    let list = refs(list, count);
    note_views(&*this, list.iter());
    set_counters(&*this, &list, initial_counts);
    (*this).set(move |st| {
        set_slots(&mut st.stages[CS].uavs, start, &list);
        st.unbind_inputs(&list);
    });
}

unsafe extern "win64" fn ctx_cs_get_uavs(
    this: *mut Context,
    start: u32,
    count: u32,
    out: *mut *mut View,
) {
    get_slots(&(*this).bindings().stages[CS].uavs, start, count, out);
}

unsafe extern "win64" fn ctx_ia_get_input_layout(this: *mut Context, out: *mut *mut InputLayout) {
    give(out, (*this).bindings().layout.as_ref());
}

unsafe extern "win64" fn ctx_ia_get_vertex_buffers(
    this: *mut Context,
    start: u32,
    count: u32,
    out: *mut *mut Resource,
    strides: *mut u32,
    offsets: *mut u32,
) {
    let st = (*this).bindings();
    for i in 0..count as usize {
        let vb = st.vbs.get(start as usize + i).cloned().unwrap_or_default();
        if !out.is_null() {
            give(out.add(i), vb.buffer.as_ref());
        }
        if !strides.is_null() {
            *strides.add(i) = vb.stride;
        }
        if !offsets.is_null() {
            *offsets.add(i) = vb.offset;
        }
    }
}

unsafe extern "win64" fn ctx_ia_get_index_buffer(
    this: *mut Context,
    out: *mut *mut Resource,
    format: *mut u32,
    offset: *mut u32,
) {
    let st = (*this).bindings();
    give(out, st.ib.as_ref());
    if !format.is_null() {
        *format = st.ib_format;
    }
    if !offset.is_null() {
        *offset = st.ib_offset;
    }
}

unsafe extern "win64" fn ctx_ia_get_primitive_topology(this: *mut Context, out: *mut u32) {
    if !out.is_null() {
        *out = (*this).bindings().topology;
    }
}

unsafe extern "win64" fn ctx_get_predication(
    this: *mut Context,
    out: *mut *mut Query,
    value: *mut i32,
) {
    let st = (*this).bindings();
    give(out, st.predicate.as_ref());
    if !value.is_null() {
        *value = st.predicate_value;
    }
}

unsafe extern "win64" fn ctx_om_get_render_targets(
    this: *mut Context,
    count: u32,
    rtvs: *mut *mut View,
    dsv: *mut *mut View,
) {
    let st = (*this).bindings();
    get_slots(&st.rtvs, 0, count, rtvs);
    give(dsv, st.dsv.as_ref());
}

unsafe extern "win64" fn ctx_om_get_render_targets_and_uavs(
    this: *mut Context,
    count: u32,
    rtvs: *mut *mut View,
    dsv: *mut *mut View,
    uav_start: u32,
    uav_count: u32,
    uavs: *mut *mut View,
) {
    let st = (*this).bindings();
    get_slots(&st.rtvs, 0, count, rtvs);
    give(dsv, st.dsv.as_ref());
    get_slots(&st.ps_uavs, uav_start, uav_count, uavs);
}

unsafe extern "win64" fn ctx_om_get_blend_state(
    this: *mut Context,
    out: *mut *mut StateObject,
    factor: *mut [f32; 4],
    mask: *mut u32,
) {
    let st = (*this).bindings();
    give(out, st.blend.as_ref());
    if !factor.is_null() {
        *factor = st.blend_factor;
    }
    if !mask.is_null() {
        *mask = st.sample_mask;
    }
}

unsafe extern "win64" fn ctx_om_get_depth_stencil_state(
    this: *mut Context,
    out: *mut *mut StateObject,
    stencil_ref: *mut u32,
) {
    let st = (*this).bindings();
    give(out, st.depth.as_ref());
    if !stencil_ref.is_null() {
        *stencil_ref = st.stencil_ref;
    }
}

unsafe extern "win64" fn ctx_so_get_targets(
    this: *mut Context,
    count: u32,
    out: *mut *mut Resource,
) {
    get_slots(&(*this).bindings().so, 0, count, out);
}

unsafe extern "win64" fn ctx_rs_get_state(this: *mut Context, out: *mut *mut StateObject) {
    give(out, (*this).bindings().raster.as_ref());
}

unsafe extern "win64" fn ctx_rs_get_viewports(
    this: *mut Context,
    count: *mut u32,
    out: *mut Viewport,
) {
    if count.is_null() {
        return;
    }
    let st = (*this).bindings();
    let viewports = &st.viewports;
    if out.is_null() {
        *count = viewports.len() as u32;
        return;
    }
    for i in 0..*count as usize {
        *out.add(i) = viewports.get(i).copied().unwrap_or_default();
    }
    *count = viewports.len().min(*count as usize) as u32;
}

unsafe extern "win64" fn ctx_rs_get_scissor_rects(
    this: *mut Context,
    count: *mut u32,
    out: *mut Rect,
) {
    if count.is_null() {
        return;
    }
    let st = (*this).bindings();
    let rects = &st.scissors;
    if out.is_null() {
        *count = rects.len() as u32;
        return;
    }
    for i in 0..*count as usize {
        *out.add(i) = rects.get(i).copied().unwrap_or_default();
    }
    *count = rects.len().min(*count as usize) as u32;
}

unsafe extern "win64" fn ctx_clear_state(this: *mut Context) {
    (*this).set(|st| *st = State::default());
}

unsafe extern "win64" fn ctx_flush(this: *mut Context) {
    let context = &*this;
    if context.deferred {
        return;
    }
    // As in Windows, this doesn't wait for the work to be sent. What the
    // queue still holds is freed once the encoding thread is done with it.
    context.ask_flush();
    release_game_objects(context);
}

unsafe extern "win64" fn ctx_get_type(this: *mut Context) -> u32 {
    (*this).deferred as u32
}

unsafe extern "win64" fn ctx_get_context_flags(this: *mut Context) -> u32 {
    (*this).flags
}

unsafe extern "win64" fn ctx_finish_command_list(
    this: *mut Context,
    restore: i32,
    out: *mut *mut CommandList,
) -> i32 {
    let context = &*this;
    if !context.deferred {
        return DXGI_ERROR_INVALID_CALL;
    }
    let commands = std::mem::take(&mut *lock(&context.commands));
    let staging = std::mem::take(&mut *lock(&context.staging));
    let queries = std::mem::take(&mut *lock(&context.queries));
    let discards = std::mem::take(&mut *lock(&context.discards));
    let back_buffers = std::mem::take(&mut *lock(&context.back_buffers));
    let kept = std::mem::take(&mut *lock(&context.kept_back_buffers));
    lock(&context.maps).clear();
    if restore == 0 {
        lock(&context.imm).st = State::default();
    } else {
        // A context that keeps its bindings still uses the back buffers
        // they hold.
        let bound: Vec<BackBufferUse> = {
            let imm = lock(&context.imm);
            let mut bound: Vec<BackBufferUse> = Vec::new();
            for u in kept.iter().chain(&back_buffers) {
                if imm.st.holds(&u.0) && !bound.iter().any(|b| b.0 == u.0) {
                    bound.push(u.clone());
                }
            }
            bound
        };
        *lock(&context.kept_back_buffers) = bound;
    }
    let list = Ref::new(CommandList {
        head: Header::new::<CommandList>(COMMAND_LIST_VTBL.ptr(), &COMMAND_LIST_IIDS),
        device: Ref::clone(&context.device),
        flags: context.flags,
        commands,
        staging,
        queries,
        discards,
        back_buffers,
    });
    if out.is_null() {
        return S_OK;
    }
    *out = list.into_raw();
    S_OK
}

/// Our ID3D11CommandList: the calls a deferred context recorded.
#[repr(C)]
pub struct CommandList {
    head: Header,
    device: Ref<Device>,
    flags: u32,
    commands: Vec<Command>,
    /// The staging resources its calls use.
    staging: Vec<Ref<Resource>>,
    /// The queries it begins and ends, once each call.
    queries: Vec<Ref<Query>>,
    /// The dynamic buffers it maps with WRITE_DISCARD.
    discards: Vec<Ref<Resource>>,
    /// The back buffers its calls use.
    back_buffers: Vec<BackBufferUse>,
}

static COMMAND_LIST_IIDS: [Guid; 2] = [IID_D3D11_DEVICE_CHILD, IID_D3D11_COMMAND_LIST];
static COMMAND_LIST_VTBL: Vtbl<8> = vtbl!(child_methods!(); command_list_get_context_flags);

unsafe extern "win64" fn command_list_get_context_flags(this: *mut CommandList) -> u32 {
    (*this).flags
}

static CONTEXT_VTBL: Vtbl<115> = vtbl!(context_methods();
    set_cbs::<VS>,
    set_srvs::<PS>,
    set_shader::<PS>,
    set_samplers::<PS>,
    set_shader::<VS>,
    ctx_draw_indexed,
    ctx_draw,
    ctx_map,
    ctx_unmap,
    set_cbs::<PS>,
    ctx_ia_set_input_layout,
    ctx_ia_set_vertex_buffers,
    ctx_ia_set_index_buffer,
    ctx_draw_indexed_instanced,
    ctx_draw_instanced,
    set_cbs::<GS>,
    set_shader::<GS>,
    ctx_ia_set_primitive_topology,
    set_srvs::<VS>,
    set_samplers::<VS>,
    ctx_begin,
    ctx_end,
    ctx_get_data,
    ctx_set_predication,
    set_srvs::<GS>,
    set_samplers::<GS>,
    ctx_om_set_render_targets,
    ctx_om_set_render_targets_and_uavs,
    ctx_om_set_blend_state,
    ctx_om_set_depth_stencil_state,
    ctx_so_set_targets,
    ctx_draw_auto,
    ctx_draw_indexed_instanced_indirect,
    ctx_draw_instanced_indirect,
    ctx_dispatch,
    ctx_dispatch_indirect,
    ctx_rs_set_state,
    ctx_rs_set_viewports,
    ctx_rs_set_scissor_rects,
    ctx_copy_subresource_region,
    ctx_copy_resource,
    ctx_update_subresource,
    ctx_copy_structure_count,
    ctx_clear_render_target_view,
    ctx_clear_uav_uint,
    ctx_clear_uav_float,
    ctx_clear_depth_stencil_view,
    ctx_generate_mips,
    ctx_set_resource_min_lod,
    ctx_get_resource_min_lod,
    ctx_resolve_subresource,
    ctx_execute_command_list,
    set_srvs::<HS>,
    set_shader::<HS>,
    set_samplers::<HS>,
    set_cbs::<HS>,
    set_srvs::<DS>,
    set_shader::<DS>,
    set_samplers::<DS>,
    set_cbs::<DS>,
    set_srvs::<CS>,
    ctx_cs_set_uavs,
    set_shader::<CS>,
    set_samplers::<CS>,
    set_cbs::<CS>,
    get_cbs::<VS>,
    get_srvs::<PS>,
    get_shader::<PS>,
    get_samplers::<PS>,
    get_shader::<VS>,
    get_cbs::<PS>,
    ctx_ia_get_input_layout,
    ctx_ia_get_vertex_buffers,
    ctx_ia_get_index_buffer,
    get_cbs::<GS>,
    get_shader::<GS>,
    ctx_ia_get_primitive_topology,
    get_srvs::<VS>,
    get_samplers::<VS>,
    ctx_get_predication,
    get_srvs::<GS>,
    get_samplers::<GS>,
    ctx_om_get_render_targets,
    ctx_om_get_render_targets_and_uavs,
    ctx_om_get_blend_state,
    ctx_om_get_depth_stencil_state,
    ctx_so_get_targets,
    ctx_rs_get_state,
    ctx_rs_get_viewports,
    ctx_rs_get_scissor_rects,
    get_srvs::<HS>,
    get_shader::<HS>,
    get_samplers::<HS>,
    get_cbs::<HS>,
    get_srvs::<DS>,
    get_shader::<DS>,
    get_samplers::<DS>,
    get_cbs::<DS>,
    get_srvs::<CS>,
    ctx_cs_get_uavs,
    get_shader::<CS>,
    get_samplers::<CS>,
    get_cbs::<CS>,
    ctx_clear_state,
    ctx_flush,
    ctx_get_type,
    ctx_get_context_flags,
    ctx_finish_command_list,
);

// ---- The swap chain ----

/// Our IDXGISwapChain. It draws its back buffer into the window's
/// `CAMetalLayer` when the game presents.
#[repr(C)]
pub struct SwapChain {
    head: Header,
    factory: Ref<Factory>,
    device: Ref<Device>,
    desc: Mutex<SwapChainDesc>,
    buffer: Mutex<Option<Ref<Resource>>>,
    fullscreen: AtomicBool,
    /// The display mode's size in full screen: the back buffer's when it
    /// went full screen, or what ResizeTarget picked since.
    mode: Mutex<(u32, u32)>,
    /// Whether a call is changing the window, which others then leave alone.
    changing: AtomicBool,
    presents: AtomicU32,
    /// How long the last Present waited for the encoding thread, which the
    /// next frame's row in the frame log shows, as it held that frame up.
    behind_ns: AtomicU64,
    /// How long the last Present took on the game's thread, which the
    /// next frame's row adds to its time on the encoding thread.
    present_ns: AtomicU64,
    frame_rate: Mutex<FrameRate>,
    /// The layer we set up, and how: (layer, pixel format, width, height).
    layer: Mutex<(usize, u64, u32, u32)>,
    upscaling: Mutex<Upscaling>,
    /// Whether the layer scales frames up with nearest filtering.
    nearest: AtomicBool,
}

static SWAP_CHAIN_IIDS: [Guid; 3] = [
    IID_DXGI_OBJECT,
    IID_DXGI_DEVICE_SUB_OBJECT,
    IID_DXGI_SWAP_CHAIN,
];

static SWAP_CHAIN_VTBL: Vtbl<18> = Vtbl([
    query_interface as *const c_void,
    add_ref as *const c_void,
    release as *const c_void,
    dxgi_set_private_data as *const c_void,
    dxgi_set_private_data_interface as *const c_void,
    dxgi_get_private_data as *const c_void,
    swap_chain_get_parent as *const c_void,
    swap_chain_get_device as *const c_void,
    swap_chain_present as *const c_void,
    swap_chain_get_buffer as *const c_void,
    swap_chain_set_fullscreen_state as *const c_void,
    swap_chain_get_fullscreen_state as *const c_void,
    swap_chain_get_desc as *const c_void,
    swap_chain_resize_buffers as *const c_void,
    swap_chain_resize_target as *const c_void,
    swap_chain_get_containing_output as *const c_void,
    swap_chain_get_frame_statistics as *const c_void,
    swap_chain_get_last_present_count as *const c_void,
]);

fn window_layer(window: usize) -> Option<Mtl> {
    let provider = (*LAYER_PROVIDER
        .read()
        .unwrap_or_else(PoisonError::into_inner))?;
    Mtl::owned(provider(window))
}

/// A layer's size in pixels.
unsafe fn layer_size(layer: Id) -> Option<(u32, u32)> {
    let bounds: unsafe extern "C" fn(Id, Id) -> CGRect = transmute(objc_msgSend_stret as *const ());
    let rect = bounds(layer, crate::objc::selector("bounds"));
    let scale = msg!(layer, "contentsScale"; f64).max(1.0);
    let (width, height) = (
        (rect.width * scale).round() as u32,
        (rect.height * scale).round() as u32,
    );
    (width > 0 && height > 0).then_some((width, height))
}

fn layer_pixel(format: u32) -> u64 {
    match format {
        29 | 91 | 93 => MTL_PIXEL_BGRA8_SRGB,
        10 => MTL_PIXEL_RGBA16F,
        24 => MTL_PIXEL_BGR10A2,
        _ => MTL_PIXEL_BGRA8,
    }
}

unsafe fn new_back_buffer(
    device: &Ref<Device>,
    desc: &SwapChainDesc,
) -> Result<Ref<Resource>, i32> {
    let mode = desc.BufferDesc;
    let texture = Desc {
        width: mode.Width,
        height: mode.Height,
        depth: 1,
        mips: 1,
        array: 1,
        format: mode.Format,
        samples: desc.SampleCount.max(1),
        quality: desc.SampleQuality,
        usage: USAGE_DEFAULT,
        bind: BIND_RENDER_TARGET
            | BIND_SHADER_RESOURCE
            | if desc.BufferUsage & 0x400 != 0 {
                BIND_UNORDERED_ACCESS
            } else {
                0
            },
        cpu: 0,
        misc: 0,
        stride: 0,
    };
    let buffer = new_texture_resource(device, DIM_TEXTURE2D, texture, ptr::null())?;
    buffer.back_buffer.store(true, Relaxed);
    Ok(buffer)
}

/// Fills in a size of 0 from the window, as Windows does.
unsafe fn window_size(desc: &mut SwapChainDesc) {
    if desc.BufferDesc.Width != 0 && desc.BufferDesc.Height != 0 {
        return;
    }
    let size = window_layer(desc.OutputWindow)
        .and_then(|layer| autoreleasepool(|| layer_size(layer.id())));
    let (width, height) = size.unwrap_or((1280, 720));
    if desc.BufferDesc.Width == 0 {
        desc.BufferDesc.Width = width;
    }
    if desc.BufferDesc.Height == 0 {
        desc.BufferDesc.Height = height;
    }
}

unsafe fn new_swap_chain(
    factory: Ref<Factory>,
    device: Ref<Device>,
    mut desc: SwapChainDesc,
) -> Result<Ref<SwapChain>, i32> {
    window_size(&mut desc);
    if desc.BufferDesc.Format == 0 {
        return Err(E_INVALIDARG);
    }
    let buffer = new_back_buffer(&device, &desc)?;
    lock(&LEFT_FULL_SCREEN).retain(|&hwnd| hwnd != desc.OutputWindow);
    if desc.Windowed == 0 {
        let (width, height) = (desc.BufferDesc.Width, desc.BufferDesc.Height);
        change_target(desc.OutputWindow, full_screen(&desc, width, height));
    }
    Ok(Ref::new(SwapChain {
        head: Header::new::<SwapChain>(SWAP_CHAIN_VTBL.ptr(), &SWAP_CHAIN_IIDS),
        factory,
        device,
        fullscreen: AtomicBool::new(desc.Windowed == 0),
        mode: Mutex::new((desc.BufferDesc.Width, desc.BufferDesc.Height)),
        changing: AtomicBool::new(false),
        desc: Mutex::new(desc),
        buffer: Mutex::new(Some(buffer)),
        presents: AtomicU32::new(0),
        behind_ns: AtomicU64::new(0),
        present_ns: AtomicU64::new(0),
        frame_rate: Mutex::new(FrameRate::default()),
        layer: Mutex::new((0, 0, 0, 0)),
        upscaling: Mutex::default(),
        nearest: AtomicBool::new(false),
    }))
}

unsafe extern "win64" fn swap_chain_get_parent(
    this: *mut SwapChain,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query_interface((*this).factory.ptr().cast(), iid, out)
}

unsafe extern "win64" fn swap_chain_get_device(
    this: *mut SwapChain,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    device_query_interface((*this).device.ptr(), iid, out)
}

/// Takes `hwnd` off the windows DXGI left full screen for, if it's there,
/// and if `back`, only if it isn't minimised: the window may have been
/// minimised and left since the Present looked.
fn take_left(hwnd: usize, back: bool) -> bool {
    let mut left = lock(&LEFT_FULL_SCREEN);
    let index = left.iter().position(|&left| left == hwnd);
    let take = index.filter(|_| !back || !is_minimized(hwnd));
    take.map(|index| left.swap_remove(index)).is_some()
}

/// Whether a frame for `hwnd` would bring it back to full screen: DXGI
/// left it, and it's no longer minimised.
fn coming_back(hwnd: usize) -> bool {
    lock(&LEFT_FULL_SCREEN).contains(&hwnd) && !is_minimized(hwnd)
}

impl SwapChain {
    /// Catches up with DXGI having left full screen while the game was away,
    /// once the game asks about it.
    fn catch_up(&self) {
        if !self.fullscreen.load(Relaxed) {
            return;
        }
        let mut desc = lock(&self.desc);
        if take_left(desc.OutputWindow, false) {
            desc.Windowed = 1;
            self.fullscreen.store(false, Relaxed);
        }
    }

    /// Goes back to full screen if DXGI left it while the game was away and
    /// the game is back, showing frames, without ever having asked. Just
    /// Cause 3 sometimes misses that it left, and it would then think it's
    /// in full screen while its window isn't, for good. As it never asked,
    /// it can't tell this from Windows.
    fn come_back(&self, desc: &SwapChainDesc) {
        // While another call changes the window, it stays left for later.
        if !self.fullscreen.load(Relaxed)
            || self.changing.load(Acquire)
            || !coming_back(desc.OutputWindow)
        {
            return;
        }
        changing_target(self, || {
            if take_left(desc.OutputWindow, true) {
                let (width, height) = *lock(&self.mode);
                change_target(desc.OutputWindow, full_screen(desc, width, height));
            }
        });
    }
}

/// Gets the window's layer ready to show this swap chain's frames.
unsafe fn setup_layer(chain: &SwapChain, desc: &SwapChainDesc) -> Option<Mtl> {
    let kept = window_layer(desc.OutputWindow)?;
    let layer = kept.id();
    let pixel = layer_pixel(desc.BufferDesc.Format);
    let back = (desc.BufferDesc.Width, desc.BufferDesc.Height);
    // In full screen, a back buffer smaller than the layer is shown at the
    // layer's size, which MetalFX scales it up to. A window's is scaled by
    // Core Animation, which costs nothing.
    let upscale = desc.SampleCount <= 1
        && metalfx_scales(pixel)
        && is_full_screen(desc.OutputWindow)
        && can_upscale(chain.device.gpu.device);
    let (width, height) = drawable_size(back, layer_size(layer).filter(|_| upscale));
    let mut setup = lock(&chain.layer);
    let new_layer = setup.0 != layer as usize;
    if new_layer {
        msg!(layer, "setDevice:", chain.device.gpu.device => Id; ());
        msg!(layer, "setFramebufferOnly:", true => bool; ());
    }
    if new_layer || setup.1 != pixel {
        msg!(layer, "setPixelFormat:", pixel => u64; ());
        show_as_sdr(layer, pixel);
    }
    if *setup != (layer as usize, pixel, width, height) {
        crate::log!(
            "d3d11: the swap chain shows {} by {} at {width} by {height}",
            back.0,
            back.1
        );
        msg!(layer, "setDrawableSize:", CGSize { width: width as f64, height: height as f64 } => CGSize; ());
        *setup = (layer as usize, pixel, width, height);
    }
    // macOS scales frames to the layer's pixels, twice as many on a Retina
    // screen, and smooths them. Scaled by a whole number, each pixel can
    // stay sharp, as on a Windows screen of the frame's size. Frames that
    // MetalFX scales up are already the layer's size.
    let nearest = (width, height) == back
        && layer_size(layer).is_some_and(|(w, h)| {
            width > 0
                && height > 0
                && w >= width
                && w % width == 0
                && h % height == 0
                && w / width == h / height
        });
    if new_layer || chain.nearest.swap(nearest, Relaxed) != nearest {
        let filter = if nearest { "nearest" } else { "linear" };
        msg!(layer, "setMagnificationFilter:", crate::objc::string(filter) => Id; ());
    }
    Some(kept)
}

/// The size of a swap chain's drawables: its back buffer's, or the
/// layer's size in pixels if [`needs_upscale`] scales it up to that.
pub fn drawable_size(back: (u32, u32), layer: Option<(u32, u32)>) -> (u32, u32) {
    match layer {
        Some(layer) if needs_upscale(back, layer) => layer,
        _ => back,
    }
}

/// Shows a layer's pixels as an ordinary Windows desktop does, which isn't
/// HDR: as sRGB, or a float swap chain's as linear sRGB, which the present
/// shader also clips at 1. Without a color space, macOS would send the
/// values to the display as they are, which on a wide gamut display
/// oversaturates them. This is set again whenever the format changes.
unsafe fn show_as_sdr(layer: Id, pixel: u64) {
    let name = match pixel {
        MTL_PIXEL_RGBA16F => kCGColorSpaceLinearSRGB,
        _ => kCGColorSpaceSRGB,
    };
    let space = CGColorSpaceCreateWithName(name);
    if !space.is_null() {
        msg!(layer, "setColorspace:", space => Id; ());
        CGColorSpaceRelease(space);
    }
    msg!(layer, "setWantsExtendedDynamicRangeContent:", false => bool; ());
}

unsafe extern "win64" fn swap_chain_present(this: *mut SwapChain, sync: u32, flags: u32) -> i32 {
    let called = Instant::now();
    // Kept past the Present, which may let go of the swap chain's device.
    let context = (*this).device.context().clone();
    let result = present(this, sync, flags, called);
    let released = context.worker.as_ref().map(|w| take_game_releases(w));
    drop(context);
    // Last, as this can free any of our objects.
    if let Some(released) = released {
        released.let_go();
    }
    result
}

unsafe fn present(this: *mut SwapChain, sync: u32, flags: u32, called: Instant) -> i32 {
    let chain = &*this;
    let desc = *lock(&chain.desc);
    // A minimised window shows nothing, and Windows says so.
    let occluded = is_minimized(desc.OutputWindow);
    // DXGI_PRESENT_TEST only asks whether the window is visible.
    if flags & 1 != 0 {
        return if occluded { DXGI_STATUS_OCCLUDED } else { S_OK };
    }
    if !occluded {
        chain.come_back(&desc);
    }
    let Some(buffer) = lock(&chain.buffer).clone() else {
        return DXGI_ERROR_INVALID_CALL;
    };
    let context = chain.device.context().clone();
    // A flip model swap chain's Present unbinds the back buffer, so games
    // can resize it without unbinding it. One that doesn't count as a new
    // frame, with DXGI_PRESENT_DO_NOT_SEQUENCE, leaves it.
    if desc.SwapEffect >= 3 && flags & 2 == 0 {
        let r = Ref::ptr(&buffer) as usize;
        context.set(move |st| st.unbind_writes(r));
    }
    let latency = chain.device.latency.load(Relaxed);
    let (limit, encoder_limit) = frames_in_flight(latency);
    // Without an encoding thread, the game's thread encodes, and its own
    // wait is the encoder's.
    let encoder_limit = if context.worker.is_some() {
        encoder_limit
    } else {
        limit
    };
    // Windows counts these too, for GetLastPresentCount.
    chain.presents.fetch_add(1, Relaxed);
    if occluded {
        // The frame's work still runs, and counts toward the latency as a
        // shown frame does, so a minimised game can't build a backlog.
        let worker = context.worker.clone();
        let at = context.run_once(move |imm| {
            imm.exec(|ex, _| {
                let frame = ex.hidden_frame(encoder_limit);
                if let Some(worker) = &worker {
                    worker.frame_sent(frame);
                }
            });
            skip_frame();
        });
        if let (Some(worker), Some(at)) = (&context.worker, at) {
            worker.end_frame(at, limit as usize, &chain.device.gpu);
        }
        return DXGI_STATUS_OCCLUDED;
    }
    // Kept until the encoding thread has shown the frame, in case the
    // window goes first.
    let layer = autoreleasepool(|| setup_layer(chain, &desc));
    let Some(chain) = Ref::from_raw(this) else {
        return S_OK;
    };
    let waited_ns = chain.behind_ns.swap(0, Relaxed);
    let game_ns = chain.present_ns.swap(0, Relaxed);
    let shown = chain.clone();
    let worker = context.worker.clone();
    let at = context.run_once(move |imm| {
        let start = Instant::now();
        // Its own pool, so drawables go back every frame.
        autoreleasepool(|| {
            imm.exec(|ex, _| {
                let frame = ex.present(
                    &buffer,
                    layer.as_ref().map(Mtl::id),
                    &shown.upscaling,
                    sync,
                    encoder_limit,
                );
                if let Some(worker) = &worker {
                    worker.frame_sent(frame);
                }
            })
        });
        let present = start.elapsed() + Duration::from_nanos(game_ns);
        frame_done(&shown, present, waited_ns);
    });
    // Every swap chain's frames count, so none can queue without limit.
    if let (Some(worker), Some(at)) = (&context.worker, at) {
        let behind = worker.end_frame(at, limit as usize, &chain.device.gpu);
        chain.behind_ns.store(behind.as_nanos() as u64, Relaxed);
    }
    chain
        .present_ns
        .store(called.elapsed().as_nanos() as u64, Relaxed);
    S_OK
}

/// How many frames may be unfinished once a Present returns, whether the
/// encoding thread or the GPU has them: the game's maximum frame latency,
/// 3 unless it sets another, and at least 1. Then how many the encoding
/// thread lets the GPU have: one more, which the game's own wait keeps it
/// from reaching, so the encoding thread doesn't wait for the GPU.
pub fn frames_in_flight(latency: u32) -> (u32, u32) {
    let limit = latency.max(1);
    (limit, limit + 1)
}

/// The swap chain whose frames the counts and the frame log follow, so a
/// second one doesn't mix its frames in. 0 until one presents.
static FRAME_CHAIN: AtomicUsize = AtomicUsize::new(0);

impl Drop for SwapChain {
    fn drop(&mut self) {
        let me = self as *const SwapChain as usize;
        let _ = FRAME_CHAIN.compare_exchange(me, 0, Relaxed, Relaxed);
    }
}

/// Drops the counts of a frame that wasn't shown, so the frame log only
/// has frames that were.
fn skip_frame() {
    FRAME_DRAWS.store(0, Relaxed);
    FRAME_WAIT_NS.store(0, Relaxed);
    FRAME_GPU_NS.store(0, Relaxed);
    FRAME_IDLE_NS.store(0, Relaxed);
    FRAME_SYNCS.store(0, Relaxed);
    for count in FRAME_ENCODERS.iter().chain(&FRAME_AGAIN) {
        count.store(0, Relaxed);
    }
}

/// Logs a frame that was just shown, whose Present took `present`, on the
/// game's thread and the encoding thread together.
fn frame_done(chain: &SwapChain, present: Duration, behind_ns: u64) {
    let me = chain as *const SwapChain as usize;
    if let Err(followed) = FRAME_CHAIN.compare_exchange(0, me, Relaxed, Relaxed)
        && followed != me
    {
        return;
    }
    let draws = FRAME_DRAWS.swap(0, Relaxed);
    let wait_ns = FRAME_WAIT_NS.swap(0, Relaxed);
    let gpu_ns = FRAME_GPU_NS.swap(0, Relaxed);
    let encoders = FRAME_ENCODERS.each_ref().map(|c| c.swap(0, Relaxed));
    let again = FRAME_AGAIN.each_ref().map(|c| c.swap(0, Relaxed));
    if let Some(log) = frame_log() {
        let now = Instant::now();
        let counts = crate::frames::Frame {
            present_ms: present.as_secs_f64() * 1000.0,
            draws,
            wait_ms: wait_ns as f64 / 1e6,
            encoders: encoders[COUNT_RENDER] + encoders[COUNT_BLIT] + encoders[COUNT_COMPUTE],
            gpu_ms: gpu_ns as f64 / 1e6,
            idle_ms: FRAME_IDLE_NS.swap(0, Relaxed) as f64 / 1e6,
            behind_ms: behind_ns as f64 / 1e6,
            ..Default::default()
        };
        lock(log).present(now, counts);
    }
    let syncs = FRAME_SYNCS.swap(0, Relaxed);
    if super::loader::logging()
        && let Some(rate) = lock(&chain.frame_rate).present(Instant::now())
    {
        let [render, blit, compute, staged] = encoders;
        let [again, blits, computes, clears, others, flushes] = again;
        let gpu_ms = gpu_ns as f64 / 1e6;
        crate::log!(
            "d3d11: {rate:.1} frames a second; the last had {draws} draws, {render} render \
             passes, {blit} blits, {compute} compute passes and {staged} staged draws, and \
             kept the GPU busy for {gpu_ms:.2} ms. {again} passes went on with the last \
             one's targets, after {blits} blits, {computes} compute passes, {clears} clears, \
             {others} other passes and {flushes} flushes. The game waited for the encoding \
             thread {syncs} times"
        );
    }
}

/// Counts one swap chain's frames, to log how many it shows a second.
#[derive(Debug, Default)]
pub struct FrameRate {
    /// When this count started, and the frames presented since.
    since: Option<(Instant, u32)>,
}

impl FrameRate {
    /// Counts a frame presented at `now`. Every ten seconds, gives the frames
    /// a second since the last time, and starts again.
    pub fn present(&mut self, now: Instant) -> Option<f64> {
        let Some((start, frames)) = self.since else {
            self.since = Some((now, 0));
            return None;
        };
        let frames = frames.saturating_add(1);
        let seconds = now.saturating_duration_since(start);
        if seconds < Duration::from_secs(10) {
            self.since = Some((start, frames));
            return None;
        }
        self.since = Some((now, 0));
        Some(frames as f64 / seconds.as_secs_f64())
    }
}

unsafe extern "win64" fn swap_chain_get_buffer(
    this: *mut SwapChain,
    index: u32,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    *out = null_mut();
    let buffer = lock(&(*this).buffer).clone();
    let Some(buffer) = buffer else {
        return DXGI_ERROR_INVALID_CALL;
    };
    if index > 0 && index >= lock(&(*this).desc).BufferCount {
        return DXGI_ERROR_INVALID_CALL;
    }
    query_interface(buffer.ptr().cast(), iid, out)
}

unsafe extern "win64" fn swap_chain_set_fullscreen_state(
    this: *mut SwapChain,
    fullscreen: i32,
    _output: *mut c_void,
) -> i32 {
    let chain = &*this;
    // A call from the window procedure while DXGI takes the window out of
    // full screen waits, rather than undoing that.
    if is_leaving(lock(&chain.desc).OutputWindow) {
        return DXGI_STATUS_MODE_CHANGE_IN_PROGRESS;
    }
    chain.catch_up();
    let on = fullscreen != 0;
    changing_target(chain, || {
        let was = chain.fullscreen.swap(on, Relaxed);
        let desc = {
            let mut desc = lock(&chain.desc);
            desc.Windowed = (!on) as i32;
            *desc
        };
        if on != was {
            let target = if on {
                let mode = desc.BufferDesc;
                *lock(&chain.mode) = (mode.Width, mode.Height);
                full_screen(&desc, mode.Width, mode.Height)
            } else {
                WindowTarget::Windowed
            };
            change_target(desc.OutputWindow, target);
        }
    })
}

/// Changes a swap chain's window, unless another call is already changing
/// it, as DXGI does: the window then has only one change at a time, and DXGI
/// keeps up with it.
fn changing_target(chain: &SwapChain, change: impl FnOnce()) -> i32 {
    if is_leaving(lock(&chain.desc).OutputWindow) || chain.changing.swap(true, Acquire) {
        return DXGI_STATUS_MODE_CHANGE_IN_PROGRESS;
    }
    struct Done<'a>(&'a AtomicBool);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(false, Release);
        }
    }
    let _done = Done(&chain.changing);
    change();
    S_OK
}

unsafe extern "win64" fn swap_chain_get_fullscreen_state(
    this: *mut SwapChain,
    fullscreen: *mut i32,
    output: *mut *mut Output,
) -> i32 {
    (*this).catch_up();
    let on = (*this).fullscreen.load(Relaxed);
    if !fullscreen.is_null() {
        *fullscreen = on as i32;
    }
    if !output.is_null() {
        *output = null_mut();
        if on {
            adapter_enum_outputs(
                std::ops::Deref::deref(&(*this).device).adapter.ptr(),
                0,
                output,
            );
        }
    }
    S_OK
}

unsafe extern "win64" fn swap_chain_get_desc(
    this: *mut SwapChain,
    desc: *mut SwapChainDesc,
) -> i32 {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    (*this).catch_up();
    *desc = *lock(&(*this).desc);
    S_OK
}

unsafe extern "win64" fn swap_chain_resize_buffers(
    this: *mut SwapChain,
    count: u32,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
) -> i32 {
    let chain = &*this;
    chain.catch_up();
    let mut desc = *lock(&chain.desc);
    if count != 0 {
        desc.BufferCount = count;
    }
    desc.BufferDesc.Width = width;
    desc.BufferDesc.Height = height;
    if format != 0 {
        desc.BufferDesc.Format = format;
    }
    desc.Flags = flags;
    window_size(&mut desc);
    crate::log!(
        "d3d11: ResizeBuffers to {} by {}",
        desc.BufferDesc.Width,
        desc.BufferDesc.Height
    );
    let mut buffer = lock(&chain.buffer);
    let bound = {
        let mut imm = chain.device.context().locked();
        // Let the old back buffer go once the GPU is done with it.
        imm.exec(|ex, _| ex.flush());
        buffer.as_ref().is_some_and(|old| imm.st.holds(old))
    };
    // As in Windows, the game must let go of the old back buffer and its
    // views first, unbind them, and release command lists that use them.
    if let Some(old) = &*buffer {
        let (game, views) = (
            old.header().game.load(Relaxed),
            old.game_views.load(Relaxed),
        );
        let lists = old.list_uses.load(Relaxed);
        if game > 0 || views > 0 || lists > 0 || bound {
            crate::log!(
                "d3d11: ResizeBuffers fails, as the game still holds {game} references to the \
                 old back buffer, {views} of its views and {lists} deferred contexts or \
                 command lists that use it, and it's{} bound",
                if bound { "" } else { " not" }
            );
            return DXGI_ERROR_INVALID_CALL;
        }
    }
    match new_back_buffer(&chain.device, &desc) {
        Ok(new) => {
            *buffer = Some(new);
            // Only what this changes, as another thread may change the rest,
            // as SetFullscreenState does Windowed.
            let mut now = lock(&chain.desc);
            now.BufferCount = desc.BufferCount;
            now.BufferDesc = desc.BufferDesc;
            now.Flags = desc.Flags;
            S_OK
        }
        Err(code) => code,
    }
}

unsafe extern "win64" fn swap_chain_resize_target(
    this: *mut SwapChain,
    mode: *const ModeDesc,
) -> i32 {
    if mode.is_null() {
        return E_INVALIDARG;
    }
    let chain = &*this;
    chain.catch_up();
    let (width, height) = ((*mode).Width, (*mode).Height);
    changing_target(chain, || {
        let desc = *lock(&chain.desc);
        // In full screen, this picks the display mode, if the swap chain may
        // switch modes. In a window, it sizes the window to fit.
        let target = if chain.fullscreen.load(Relaxed) {
            if width != 0 && height != 0 {
                *lock(&chain.mode) = (width, height);
            }
            full_screen(&desc, width, height)
        } else if width != 0 && height != 0 {
            WindowTarget::Resize(width, height)
        } else {
            return;
        };
        change_target(desc.OutputWindow, target);
    })
}

unsafe extern "win64" fn swap_chain_get_containing_output(
    this: *mut SwapChain,
    out: *mut *mut Output,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    adapter_enum_outputs(
        std::ops::Deref::deref(&(*this).device).adapter.ptr(),
        0,
        out,
    )
}

unsafe extern "win64" fn swap_chain_get_frame_statistics(
    _this: *mut SwapChain,
    _stats: *mut c_void,
) -> i32 {
    DXGI_ERROR_FRAME_STATISTICS_DISJOINT
}

unsafe extern "win64" fn swap_chain_get_last_present_count(
    this: *mut SwapChain,
    count: *mut u32,
) -> i32 {
    if count.is_null() {
        return E_INVALIDARG;
    }
    *count = (*this).presents.load(Relaxed);
    S_OK
}

// ---- Exported functions ----

/// The feature level to make, from the ones the game will take.
unsafe fn pick_level(levels: *const u32, count: u32) -> Option<u32> {
    if levels.is_null() || count == 0 {
        return Some(FEATURE_LEVEL_11_0);
    }
    (0..count as usize)
        .map(|i| *levels.add(i))
        .find(|&level| (0x9100..=FEATURE_LEVEL_11_0).contains(&level))
}

unsafe fn create_device(
    adapter: *mut Adapter,
    flags: u32,
    levels: *const u32,
    count: u32,
    out_device: *mut *mut Device,
    out_level: *mut u32,
    out_context: *mut *mut Context,
) -> Result<Option<Ref<Device>>, i32> {
    if !out_device.is_null() {
        *out_device = null_mut();
    }
    if !out_context.is_null() {
        *out_context = null_mut();
    }
    let adapter = if adapter.is_null() {
        None
    } else if (*adapter.cast::<Header>()).vtbl == ADAPTER_VTBL.ptr() {
        Ref::from_raw(adapter)
    } else {
        return Err(E_INVALIDARG);
    };
    let level = pick_level(levels, count).ok_or(E_INVALIDARG)?;
    if !out_level.is_null() {
        *out_level = level;
    }
    if out_device.is_null() && out_context.is_null() {
        return Ok(None);
    }
    let device = new_device(adapter, flags, level)?;
    give_context(out_context, device.context());
    if !out_device.is_null() {
        *out_device = device.clone().into_raw();
    }
    Ok(Some(device))
}

pub unsafe extern "win64" fn D3D11CreateDevice(
    adapter: *mut Adapter,
    _driver: u32,
    _software: usize,
    flags: u32,
    levels: *const u32,
    count: u32,
    _sdk: u32,
    out_device: *mut *mut Device,
    out_level: *mut u32,
    out_context: *mut *mut Context,
) -> i32 {
    match create_device(
        adapter,
        flags,
        levels,
        count,
        out_device,
        out_level,
        out_context,
    ) {
        Ok(Some(_)) => S_OK,
        Ok(None) => S_FALSE,
        Err(code) => code,
    }
}

pub unsafe extern "win64" fn D3D11CreateDeviceAndSwapChain(
    adapter: *mut Adapter,
    _driver: u32,
    _software: usize,
    flags: u32,
    levels: *const u32,
    count: u32,
    _sdk: u32,
    desc: *const SwapChainDesc,
    out_chain: *mut *mut SwapChain,
    out_device: *mut *mut Device,
    out_level: *mut u32,
    out_context: *mut *mut Context,
) -> i32 {
    if !out_chain.is_null() {
        *out_chain = null_mut();
    }
    let device = match create_device(
        adapter,
        flags,
        levels,
        count,
        out_device,
        out_level,
        out_context,
    ) {
        Ok(Some(device)) => device,
        Ok(None) => return S_FALSE,
        Err(code) => return code,
    };
    if out_chain.is_null() || desc.is_null() {
        return S_OK;
    }
    match new_swap_chain(device.adapter.factory.clone(), device.clone(), *desc) {
        Ok(chain) => {
            *out_chain = chain.into_raw();
            S_OK
        }
        Err(code) => code,
    }
}

pub unsafe extern "win64" fn CreateDXGIFactory(iid: *const Guid, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    let factory = new_factory();
    query_interface(factory.ptr().cast(), iid, out)
}

pub unsafe extern "win64" fn CreateDXGIFactory1(iid: *const Guid, out: *mut *mut c_void) -> i32 {
    CreateDXGIFactory(iid, out)
}

pub unsafe extern "win64" fn CreateDXGIFactory2(
    _flags: u32,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    CreateDXGIFactory(iid, out)
}

pub unsafe extern "win64" fn DXGIGetDebugInterface1(
    _flags: u32,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    E_NOINTERFACE
}

// d3d9's markers for graphics debuggers, which nothing here listens to.

pub unsafe extern "win64" fn D3DPERF_SetOptions(_options: u32) {}

pub unsafe extern "win64" fn D3DPERF_BeginEvent(_color: u32, _name: *const u16) -> i32 {
    0
}

pub unsafe extern "win64" fn D3DPERF_EndEvent() -> i32 {
    0
}

pub unsafe extern "win64" fn D3DPERF_SetMarker(_color: u32, _name: *const u16) {}

pub unsafe extern "win64" fn D3DPERF_SetRegion(_color: u32, _name: *const u16) {}

pub unsafe extern "win64" fn D3DPERF_QueryRepeatFrame() -> i32 {
    0
}

pub unsafe extern "win64" fn D3DPERF_GetStatus() -> u32 {
    0
}

/// The game uses Direct3D 11, so there's no Direct3D 9 device.
pub unsafe extern "win64" fn Direct3DCreate9(_sdk: u32) -> *mut c_void {
    log_once("the game asked for Direct3D 9");
    null_mut()
}

pub unsafe extern "win64" fn Direct3DCreate9Ex(_sdk: u32, out: *mut *mut c_void) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    D3DERR_NOTAVAILABLE
}
