//! Windows sound, played with CoreAudio. See mod.rs for the shared contract.
//!
//! # What the game uses
//!
//! Found from the imports of JustCause3.exe, fmod_studio_F.dll and
//! bink2w64.dll, and from the libraries and COM classes their code loads:
//!
//! - **FMOD** (fmod_studio_F.dll, FMOD Studio 1.5.17) plays the game's sound
//!   with WASAPI. It creates `MMDeviceEnumerator`, lists the active playback
//!   endpoints, names each one "`PKEY_Device_DeviceDesc`
//!   (`PKEY_DeviceInterface_FriendlyName`)", reads its ID and data flow
//!   (`IMMEndpoint`), finds it again with `GetDevice` and activates an
//!   `IAudioClient`. It mixes in the `GetMixFormat` format, which it frees
//!   with `CoTaskMemFree`, and asks for a shared stream four device periods
//!   long without an event. Its feeder thread fills the `IAudioRenderClient`
//!   buffer on a waitable timer. It loads avrt.dll for
//!   `AvSetMmThreadCharacteristicsA`. Its other outputs, used only if WASAPI
//!   fails, are DirectSound (dsound.dll, loaded at run time) and winmm's
//!   waveOut. It imports waveIn for recording and msacm32 for compressed .wav
//!   files.
//! - **Bink** (bink2w64.dll) plays the videos' sound. The game calls
//!   `BinkSetSoundSystem(BinkOpenDirectSound, 0)`, so Bink loads DSOUND.DLL,
//!   calls `DirectSoundCreate`, sets the priority level, reads the caps, makes
//!   the primary buffer (`SetFormat`, `Play`) and a looping secondary buffer
//!   per track with volume, pan and frequency controls, and polls its play
//!   cursor. It also imports waveOut, for `BinkOpenWaveOut`.
//! - **The game** uses winmm's `timeGetTime`, `timeBeginPeriod` and
//!   `timeEndPeriod`, which user32.rs provides with the other timers.
//!
//! # How it works
//!
//! Each stream (a WASAPI client, a DirectSound device or a waveOut handle)
//! has its own CoreAudio output unit. Our code turns the stream's samples
//! into 32-bit float stereo at the stream's own rate, and CoreAudio converts
//! that for the device and mixes it with the others. Surround sound is mixed
//! down to stereo. DirectSound mixes its own buffers, because each one can
//! change its frequency while it plays.
//!
//! Memory the game frees with `CoTaskMemFree` or `PropVariantClear`, such as
//! device IDs, mix formats and property values, comes from `malloc`, so
//! ole32's versions of those must use `free`.
//!
//! Callbacks into the game's code, and `SetEvent`, run on a Windows thread of
//! our own, never on CoreAudio's thread.

// Nearly every line here works with the game's raw pointers, and the Windows
// names keep their own spelling.
#![allow(unsafe_op_in_unsafe_fn, non_snake_case, clippy::too_many_arguments)]

use std::cell::UnsafeCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::mem::offset_of;
use std::panic::AssertUnwindSafe;
use std::ptr::{self, null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError, Weak};

use super::{ComClass, Export, Guid};

pub fn exports() -> Vec<Export> {
    macro_rules! list {
        ($($dll:literal: [$($name:ident),* $(,)?]),* $(,)?) => {
            vec![$($(Export { dll: $dll, name: stringify!($name), address: $name as *const () as usize },)*)*]
        };
    }
    list! {
        "winmm.dll": [
            waveOutGetNumDevs, waveOutGetDevCapsW, waveOutGetDevCapsA, waveOutOpen,
            waveOutClose, waveOutPrepareHeader, waveOutUnprepareHeader, waveOutWrite,
            waveOutPause, waveOutRestart, waveOutReset, waveOutGetPosition,
            waveOutSetVolume, waveOutGetVolume,
            waveInGetNumDevs, waveInGetDevCapsW, waveInGetDevCapsA, waveInOpen, waveInClose,
            waveInPrepareHeader, waveInUnprepareHeader, waveInAddBuffer, waveInStart,
            waveInStop, waveInReset,
        ],
        "msacm32.dll": [
            acmFormatSuggest, acmStreamOpen, acmStreamClose, acmStreamSize,
            acmStreamPrepareHeader, acmStreamUnprepareHeader, acmStreamConvert, acmStreamReset,
        ],
        "dsound.dll": [
            DirectSoundCreate, DirectSoundCreate8, DirectSoundEnumerateA, DirectSoundEnumerateW,
            DirectSoundCaptureCreate, DirectSoundCaptureCreate8, DirectSoundCaptureEnumerateA,
            DirectSoundCaptureEnumerateW, GetDeviceID,
        ],
        "avrt.dll": [
            AvSetMmThreadCharacteristicsA, AvSetMmThreadCharacteristicsW,
            AvRevertMmThreadCharacteristics, AvSetMmThreadPriority,
        ],
    }
}

pub fn com_classes() -> Vec<ComClass> {
    vec![
        ComClass {
            clsid: CLSID_MM_DEVICE_ENUMERATOR,
            create: create_enumerator,
        },
        ComClass {
            clsid: CLSID_DIRECT_SOUND,
            create: create_direct_sound,
        },
        ComClass {
            clsid: CLSID_DIRECT_SOUND8,
            create: create_direct_sound,
        },
    ]
}

/// For tests: a pretend sound device that plays when asked, not out loud.
pub mod testing {
    use super::*;

    /// With `true`, the only sound device is "Test Speakers", 48 kHz stereo,
    /// for streams made after this. They play only when [`play`] asks.
    pub fn use_fake_speakers(on: bool) {
        FAKE.store(on, Ordering::SeqCst);
    }

    /// Forgets every fake stream, so the next [`play`] only has new ones,
    /// and lets them start again.
    pub fn reset() {
        lock(&FAKE_OUTPUTS).clear();
        FAKE_STARTS_FAIL.store(false, Ordering::SeqCst);
        *lock(&BETWEEN_COUNTS) = None;
        HAS_BETWEEN_COUNTS.store(false, Ordering::SeqCst);
    }

    /// With `true`, fake streams fail to start, as CoreAudio's can.
    pub fn fail_starts(on: bool) {
        FAKE_STARTS_FAIL.store(on, Ordering::SeqCst);
    }

    /// Runs `work` once, inside this thread's next `GetCurrentPadding`,
    /// between its reads of the two counts.
    pub fn between_counts(work: impl FnOnce() + Send + 'static) {
        let me = std::thread::current().id();
        *lock(&BETWEEN_COUNTS) = Some((me, Box::new(work)));
        HAS_BETWEEN_COUNTS.store(true, Ordering::SeqCst);
    }

    /// Plays `frames` frames of every started fake stream, oldest first.
    /// Each comes back as float stereo: left, right, left, right...
    pub fn play(frames: usize) -> Vec<Vec<f32>> {
        let sources: Vec<_> = lock(&FAKE_OUTPUTS)
            .iter()
            .filter(|output| output.started)
            .map(|output| output.source.clone())
            .collect();
        sources
            .iter()
            .map(|source| {
                let mut out = vec![0.0; frames * 2];
                source.render(&mut out);
                out
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Shared pieces
// ---------------------------------------------------------------------------

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether CoreAudio's thread found a lock busy since the jobs thread last
/// looked, and whether that has been logged.
static FOUND_BUSY: AtomicBool = AtomicBool::new(false);
static LOGGED_BUSY: AtomicBool = AtomicBool::new(false);

/// Locks `mutex` if no other thread has it. CoreAudio's real-time thread
/// uses this instead of waiting for the game's threads, and skips that part
/// of its work if it can't: what's ready still plays, and the rest is a
/// moment of silence. It never waits, as CoreAudio would then miss its
/// deadline and play nothing at all.
fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
        Err(TryLockError::WouldBlock) => {
            // Logging here could make CoreAudio miss its deadline, so the
            // jobs thread does it.
            if !FOUND_BUSY.swap(true, Ordering::Relaxed) && !LOGGED_BUSY.load(Ordering::Relaxed) {
                wake_jobs();
            }
            None
        }
    }
}

/// Logs, once, that CoreAudio's thread found a lock busy.
fn log_busy() {
    if FOUND_BUSY.swap(false, Ordering::Relaxed) && !LOGGED_BUSY.swap(true, Ordering::Relaxed) {
        crate::log!(
            "audio: a game thread held a sound lock while CoreAudio played, so part of a slice was silent"
        );
    }
}

const fn hr(code: u32) -> i32 {
    code as i32
}

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOINTERFACE: i32 = hr(0x8000_4002);
const E_POINTER: i32 = hr(0x8000_4003);
const E_FAIL: i32 = hr(0x8000_4005);
const E_OUTOFMEMORY: i32 = hr(0x8007_000E);
const E_INVALIDARG: i32 = hr(0x8007_0057);
const E_NOTFOUND: i32 = hr(0x8007_0490);
const CLASS_E_NOAGGREGATION: i32 = hr(0x8004_0110);
const STG_E_ACCESSDENIED: i32 = hr(0x8003_0005);
const ERROR_INVALID_PARAMETER: u32 = 87;

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn clock_gettime_nsec_np(clock: i32) -> u64;
    fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
    fn dispatch_semaphore_create(value: isize) -> *mut c_void;
    fn dispatch_semaphore_signal(semaphore: *mut c_void) -> isize;
    fn dispatch_semaphore_wait(semaphore: *mut c_void, timeout: u64) -> isize;
}

const DISPATCH_TIME_FOREVER: u64 = !0;

const CLOCK_MONOTONIC: i32 = 6;
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

fn now_ns() -> u64 {
    unsafe { clock_gettime_nsec_np(CLOCK_MONOTONIC) }
}

unsafe fn get<T: Copy>(base: *const u8, at: usize) -> T {
    ptr::read_unaligned(base.add(at) as *const T)
}

unsafe fn set<T>(base: *mut u8, at: usize, value: T) {
    ptr::write_unaligned(base.add(at) as *mut T, value)
}

/// Copies bytes into memory the game frees with `CoTaskMemFree`.
unsafe fn co_task_copy(bytes: &[u8]) -> *mut c_void {
    let memory = malloc(bytes.len().max(1));
    if !memory.is_null() {
        ptr::copy_nonoverlapping(bytes.as_ptr(), memory as *mut u8, bytes.len());
    }
    memory
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

unsafe fn co_task_wide(text: &str) -> *mut u16 {
    let text = wide(text);
    let bytes: Vec<u8> = text.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    co_task_copy(&bytes) as *mut u16
}

unsafe fn read_wide(text: *const u16) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let mut length = 0;
    while *text.add(length) != 0 {
        length += 1;
    }
    Some(String::from_utf16_lossy(std::slice::from_raw_parts(
        text, length,
    )))
}

/// The ANSI version of some text, with "?" for what ASCII doesn't have.
fn ansi(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
        .chain([0])
        .collect()
}

/// A GUID from its usual text, such as "BCDE0395-E52F-467C-8E3D-C4579291692E".
const fn guid(text: &str) -> Guid {
    let text = text.as_bytes();
    let mut digits = [0u8; 32];
    let (mut at, mut count) = (0, 0);
    while at < text.len() {
        let digit = match text[at] {
            b'0'..=b'9' => text[at] - b'0',
            b'a'..=b'f' => text[at] - b'a' + 10,
            b'A'..=b'F' => text[at] - b'A' + 10,
            _ => 16,
        };
        if digit < 16 {
            digits[count] = digit;
            count += 1;
        }
        at += 1;
    }
    assert!(count == 32);
    let mut bytes = [0u8; 16];
    let mut index = 0;
    while index < 16 {
        bytes[index] = digits[index * 2] << 4 | digits[index * 2 + 1];
        index += 1;
    }
    // The first three groups are stored little-endian.
    [
        bytes[3], bytes[2], bytes[1], bytes[0], bytes[5], bytes[4], bytes[7], bytes[6], bytes[8],
        bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]
}

unsafe fn read_guid(guid: *const Guid) -> Option<Guid> {
    (!guid.is_null()).then(|| ptr::read_unaligned(guid))
}

fn guid_text(g: &Guid) -> String {
    format!(
        "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
        u32::from_le_bytes([g[0], g[1], g[2], g[3]]),
        u16::from_le_bytes([g[4], g[5]]),
        u16::from_le_bytes([g[6], g[7]]),
        g[8],
        g[9],
        g[10],
        g[11],
        g[12],
        g[13],
        g[14],
        g[15]
    )
}

const IID_IUNKNOWN: Guid = guid("00000000-0000-0000-C000-000000000046");

// Jobs on a Windows thread, which can call the game's code.

type Job = Box<dyn FnOnce() + Send>;

/// A stream that CoreAudio's thread can ask to tell the game something. It
/// does the telling on our Windows thread.
trait Notify: Send + Sync {
    fn notify(&self);
}

/// What our Windows thread does: jobs from the game's threads, and the
/// streams that rendered something the game should hear about.
struct Jobs {
    queue: Mutex<VecDeque<Job>>,
    streams: Mutex<Vec<Weak<dyn Notify>>>,
    /// A dispatch semaphore, signalled for each job and render. CoreAudio's
    /// thread can signal it without waiting or allocating.
    wake: usize,
}

static JOBS: OnceLock<&'static Jobs> = OnceLock::new();

/// The Windows thread's work, which starts the thread the first time. Only
/// the game's threads call this, never CoreAudio's.
fn jobs() -> &'static Jobs {
    JOBS.get_or_init(|| {
        let jobs: &'static Jobs = Box::leak(Box::new(Jobs {
            queue: Mutex::new(VecDeque::new()),
            streams: Mutex::new(Vec::new()),
            wake: unsafe { dispatch_semaphore_create(0) } as usize,
        }));
        let parameter = jobs as *const Jobs as usize;
        if FAKE.load(Ordering::SeqCst) {
            let _ = std::thread::Builder::new()
                .name("audio callbacks".into())
                .spawn(move || run_jobs(parameter));
        } else if let Err(error) =
            super::loader::new_thread(jobs_thread as *const () as usize, parameter, 0)
        {
            crate::log!("audio: can't start the callback thread: {error}");
        }
        jobs
    })
}

/// Runs `job` soon on our Windows thread. Jobs run one at a time, in order.
fn on_windows_thread(job: Job) {
    let jobs = jobs();
    lock(&jobs.queue).push_back(job);
    unsafe { dispatch_semaphore_signal(jobs.wake as *mut c_void) };
}

/// Has our Windows thread call `stream`'s `notify` after each render that
/// asks with [`wake_jobs`].
fn watch(stream: Weak<dyn Notify>) {
    let jobs = jobs();
    let mut streams = lock(&jobs.streams);
    streams.retain(|stream| stream.strong_count() > 0);
    streams.push(stream);
}

/// Wakes our Windows thread to notify the watched streams. CoreAudio's
/// thread calls this, so it doesn't wait, allocate or start a thread.
fn wake_jobs() {
    if let Some(jobs) = JOBS.get() {
        unsafe { dispatch_semaphore_signal(jobs.wake as *mut c_void) };
    }
}

unsafe extern "win64" fn jobs_thread(parameter: usize) -> u32 {
    run_jobs(parameter);
    0
}

fn run_jobs(jobs: usize) {
    let jobs = unsafe { &*(jobs as *const Jobs) };
    loop {
        unsafe { dispatch_semaphore_wait(jobs.wake as *mut c_void, DISPATCH_TIME_FOREVER) };
        loop {
            // The queue is unlocked while the job runs.
            let job = lock(&jobs.queue).pop_front();
            let Some(job) = job else { break };
            job();
        }
        log_busy();
        let streams: Vec<Arc<dyn Notify>> = lock(&jobs.streams)
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for stream in streams {
            stream.notify();
        }
    }
}

/// The address of a Windows function another part of our code provides.
fn windows_function(dll: &str, name: &str) -> Option<usize> {
    static FUNCTIONS: OnceLock<HashMap<String, usize>> = OnceLock::new();
    FUNCTIONS
        .get_or_init(|| {
            super::exports()
                .into_iter()
                .map(|export| (format!("{}!{}", export.dll, export.name), export.address))
                .collect()
        })
        .get(&format!("{dll}!{name}"))
        .copied()
}

fn set_event(event: usize) {
    match windows_function("kernel32.dll", "SetEvent") {
        Some(function) => unsafe {
            let function: unsafe extern "win64" fn(usize) -> i32 = std::mem::transmute(function);
            function(event);
        },
        None => crate::log!("audio: no SetEvent for event {event:#x}"),
    }
}

fn post_message(window: usize, message: u32, w: usize, l: usize) {
    if let Some(function) = windows_function("user32.dll", "PostMessageW") {
        unsafe {
            let function: unsafe extern "win64" fn(usize, u32, usize, usize) -> i32 =
                std::mem::transmute(function);
            function(window, message, w, l);
        }
    }
}

fn post_thread_message(thread: u32, message: u32, w: usize, l: usize) {
    if let Some(function) = windows_function("user32.dll", "PostThreadMessageW") {
        unsafe {
            let function: unsafe extern "win64" fn(u32, u32, usize, usize) -> i32 =
                std::mem::transmute(function);
            function(thread, message, w, l);
        }
    }
}

// ---------------------------------------------------------------------------
// Sample formats
// ---------------------------------------------------------------------------

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_ADPCM: u16 = 2;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_IMA_ADPCM: u16 = 0x11;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

const KSDATAFORMAT_SUBTYPE_PCM: Guid = guid("00000001-0000-0010-8000-00AA00389B71");
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: Guid = guid("00000003-0000-0010-8000-00AA00389B71");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sample {
    U8,
    I16,
    I24,
    I32,
    F32,
}

impl Sample {
    fn bytes(self) -> usize {
        match self {
            Sample::U8 => 1,
            Sample::I16 => 2,
            Sample::I24 => 3,
            Sample::I32 | Sample::F32 => 4,
        }
    }

    fn int(bits: u16) -> Option<Sample> {
        match bits {
            8 => Some(Sample::U8),
            16 => Some(Sample::I16),
            24 => Some(Sample::I24),
            32 => Some(Sample::I32),
            _ => None,
        }
    }
}

/// The start of a WAVEFORMATEX.
#[derive(Clone, Copy, Debug)]
struct WaveHeader {
    tag: u16,
    channels: u16,
    rate: u32,
    block: u16,
    bits: u16,
    /// cbSize, the bytes after the header. Always 0 for plain PCM, whose
    /// older PCMWAVEFORMAT doesn't have it.
    extra: u16,
}

unsafe fn wave_header(format: *const u8) -> WaveHeader {
    let tag = get(format, 0);
    WaveHeader {
        tag,
        channels: get(format, 2),
        rate: get(format, 4),
        block: get(format, 12),
        bits: get(format, 14),
        extra: if tag == WAVE_FORMAT_PCM {
            0
        } else {
            get(format, 16)
        },
    }
}

/// A copy of a WAVEFORMATEX and the bytes after it.
unsafe fn wave_bytes(format: *const u8) -> Vec<u8> {
    let header = wave_header(format);
    let length = if header.tag == WAVE_FORMAT_PCM {
        16
    } else {
        18 + header.extra as usize
    };
    let mut bytes = std::slice::from_raw_parts(format, length).to_vec();
    bytes.resize(length.max(18), 0);
    bytes
}

/// A plain PCM WAVEFORMATEX.
fn pcm_format(rate: u32, channels: u16, bits: u16) -> Vec<u8> {
    let block = channels * bits / 8;
    let mut format = vec![0; 18];
    unsafe {
        let p = format.as_mut_ptr();
        set(p, 0, WAVE_FORMAT_PCM);
        set(p, 2, channels);
        set(p, 4, rate);
        set(p, 8, rate * block as u32);
        set(p, 12, block);
        set(p, 14, bits);
    }
    format
}

/// The WAVEFORMATEXTENSIBLE for 32-bit float stereo, which we mix in.
fn float_stereo(rate: u32) -> [u8; 40] {
    let mut format = [0; 40];
    unsafe {
        let p = format.as_mut_ptr();
        set(p, 0, WAVE_FORMAT_EXTENSIBLE);
        set(p, 2, 2u16);
        set(p, 4, rate);
        set(p, 8, rate * 8);
        set(p, 12, 8u16);
        set(p, 14, 32u16);
        set(p, 16, 22u16);
        set(p, 18, 32u16);
        set(p, 20, 3u32);
        set(p, 24, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
    }
    format
}

/// An uncompressed sample format we can play.
#[derive(Clone, Debug)]
struct Format {
    sample: Sample,
    channels: usize,
    rate: u32,
    /// Bytes in a frame: one sample for each channel.
    block: usize,
    /// How much of each channel goes to the left and right speakers.
    gains: Vec<[f32; 2]>,
    /// The WAVEFORMATEX it came from.
    raw: Vec<u8>,
}

impl Format {
    /// Reads a WAVEFORMATEX (PCM or float) or WAVEFORMATEXTENSIBLE.
    unsafe fn read(format: *const u8) -> Option<Format> {
        if format.is_null() {
            return None;
        }
        let header = wave_header(format);
        let (sample, mask) = match header.tag {
            WAVE_FORMAT_PCM => (Sample::int(header.bits)?, 0),
            WAVE_FORMAT_IEEE_FLOAT if header.bits == 32 => (Sample::F32, 0),
            WAVE_FORMAT_EXTENSIBLE if header.extra >= 22 => {
                let mask: u32 = get(format, 20);
                let kind: Guid = get(format, 24);
                if kind == KSDATAFORMAT_SUBTYPE_PCM {
                    (Sample::int(header.bits)?, mask)
                } else if kind == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && header.bits == 32 {
                    (Sample::F32, mask)
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        let channels = header.channels as usize;
        let block = channels * sample.bytes();
        if !(1..=8).contains(&channels)
            || !(1000..=384_000).contains(&header.rate)
            || header.block as usize != block
        {
            return None;
        }
        Some(Format {
            sample,
            channels,
            rate: header.rate,
            block,
            gains: stereo_gains(channels, mask),
            raw: wave_bytes(format),
        })
    }

    /// The byte that silence is made of: 8-bit samples are unsigned, so
    /// theirs is 0x80.
    fn silence(&self) -> u8 {
        if matches!(self.sample, Sample::U8) {
            0x80
        } else {
            0
        }
    }

    /// One channel of the frame at `frame`, from -1 to 1.
    unsafe fn sample(&self, frame: *const u8, channel: usize) -> f32 {
        let at = channel * self.sample.bytes();
        match self.sample {
            Sample::U8 => (get::<u8>(frame, at) as f32 - 128.0) / 128.0,
            Sample::I16 => get::<i16>(frame, at) as f32 / 32768.0,
            Sample::I24 => {
                let bytes: [u8; 3] = get(frame, at);
                (i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8) as f32 / 8_388_608.0
            }
            Sample::I32 => get::<i32>(frame, at) as f32 / 2_147_483_648.0,
            Sample::F32 => get::<f32>(frame, at),
        }
    }

    /// The frame at `frame`, mixed to stereo.
    unsafe fn stereo(&self, frame: *const u8) -> (f32, f32) {
        let (mut left, mut right) = (0.0, 0.0);
        for (channel, [to_left, to_right]) in self.gains.iter().enumerate() {
            let value = self.sample(frame, channel);
            left += value * to_left;
            right += value * to_right;
        }
        (left, right)
    }
}

/// Writes one channel of a frame, from -1 to 1.
unsafe fn put_sample(sample: Sample, frame: *mut u8, channel: usize, value: f32) {
    let at = channel * sample.bytes();
    match sample {
        Sample::U8 => set(
            frame,
            at,
            (value * 128.0 + 128.0).round().clamp(0.0, 255.0) as u8,
        ),
        Sample::I16 => set(
            frame,
            at,
            (value * 32768.0).round().clamp(-32768.0, 32767.0) as i16,
        ),
        Sample::I24 => {
            let value = (value as f64 * 8_388_608.0)
                .round()
                .clamp(-8_388_608.0, 8_388_607.0);
            let bytes = (value as i32).to_le_bytes();
            set(frame, at, [bytes[0], bytes[1], bytes[2]]);
        }
        Sample::I32 => {
            let value = (value as f64 * 2_147_483_648.0).round();
            set(
                frame,
                at,
                value.clamp(-2_147_483_648.0, 2_147_483_647.0) as i32,
            )
        }
        Sample::F32 => set(frame, at, value),
    }
}

/// How much of each channel goes to the left and right speakers. Channels
/// follow Windows' speaker order, as `mask` or the usual layout says.
fn stereo_gains(channels: usize, mask: u32) -> Vec<[f32; 2]> {
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    if channels == 1 {
        return vec![[1.0, 1.0]];
    }
    let mask = match (mask, channels) {
        (0, 2) => 0x3,
        (0, 3) => 0x7,
        (0, 4) => 0x33,
        (0, 5) => 0x37,
        (0, 6) => 0x3F,
        (0, 7) => 0x13F,
        (0, _) => 0x63F,
        (mask, _) => mask,
    };
    let mut speakers = (0..32).map(|bit| 1u32 << bit).filter(|bit| mask & bit != 0);
    (0..channels)
        .map(|_| match speakers.next() {
            // Front left and front left of center.
            Some(0x1 | 0x40) => [1.0, 0.0],
            Some(0x2 | 0x80) => [0.0, 1.0],
            // Front center and back center.
            Some(0x4 | 0x100) => [HALF, HALF],
            // The subwoofer.
            Some(0x8) => [0.0, 0.0],
            // Back and side left.
            Some(0x10 | 0x200) => [HALF, 0.0],
            Some(0x20 | 0x400) => [0.0, HALF],
            Some(_) => [0.5, 0.5],
            None => [0.0, 0.0],
        })
        .collect()
}

// ---------------------------------------------------------------------------
// CoreAudio
// ---------------------------------------------------------------------------

mod core_audio {
    use std::ffi::{c_char, c_void};

    pub type Status = i32;

    #[repr(C)]
    pub struct ComponentDescription {
        pub kind: u32,
        pub sub_kind: u32,
        pub manufacturer: u32,
        pub flags: u32,
        pub flags_mask: u32,
    }

    #[repr(C)]
    pub struct StreamDescription {
        pub sample_rate: f64,
        pub format: u32,
        pub format_flags: u32,
        pub bytes_per_packet: u32,
        pub frames_per_packet: u32,
        pub bytes_per_frame: u32,
        pub channels_per_frame: u32,
        pub bits_per_channel: u32,
        pub reserved: u32,
    }

    pub type RenderProc = unsafe extern "C" fn(
        refcon: *mut c_void,
        flags: *mut u32,
        time: *const c_void,
        bus: u32,
        frames: u32,
        data: *mut BufferList,
    ) -> Status;

    #[repr(C)]
    pub struct RenderCallback {
        pub function: RenderProc,
        pub refcon: *mut c_void,
    }

    #[repr(C)]
    pub struct Buffer {
        pub channels: u32,
        pub size: u32,
        pub data: *mut c_void,
    }

    #[repr(C)]
    pub struct BufferList {
        pub count: u32,
        pub buffers: [Buffer; 1],
    }

    #[repr(C)]
    pub struct PropertyAddress {
        pub selector: u32,
        pub scope: u32,
        pub element: u32,
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        pub fn AudioComponentFindNext(
            after: *mut c_void,
            description: *const ComponentDescription,
        ) -> *mut c_void;
        pub fn AudioComponentInstanceNew(component: *mut c_void, unit: *mut *mut c_void) -> Status;
        pub fn AudioComponentInstanceDispose(unit: *mut c_void) -> Status;
        pub fn AudioUnitSetProperty(
            unit: *mut c_void,
            property: u32,
            scope: u32,
            element: u32,
            data: *const c_void,
            size: u32,
        ) -> Status;
        pub fn AudioUnitInitialize(unit: *mut c_void) -> Status;
        pub fn AudioUnitUninitialize(unit: *mut c_void) -> Status;
        pub fn AudioOutputUnitStart(unit: *mut c_void) -> Status;
        pub fn AudioOutputUnitStop(unit: *mut c_void) -> Status;
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        pub fn AudioObjectGetPropertyDataSize(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
        ) -> Status;
        pub fn AudioObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
            data: *mut c_void,
        ) -> Status;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFStringGetCString(
            string: *mut c_void,
            buffer: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
    }
}

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

/// Something that makes sound: it adds float stereo frames to `out`.
trait Source: Send + Sync {
    fn render(&self, out: &mut [f32]);
}

/// A sound device that a stream can play on.
#[derive(Clone, Debug)]
struct Device {
    /// The CoreAudio device, or 0 for the fake one.
    core: u32,
    name: String,
    /// Its sample rate, which we mix at.
    rate: u32,
    /// Whether it's the Mac's default output, which streams follow when it
    /// changes.
    default: bool,
    guid: Guid,
}

impl Device {
    /// Its Windows endpoint ID.
    fn id(&self) -> String {
        format!("{{0.0.0.00000000}}.{}", guid_text(&self.guid))
    }
}

static FAKE: AtomicBool = AtomicBool::new(false);
static FAKE_STARTS_FAIL: AtomicBool = AtomicBool::new(false);

struct FakeOutput {
    id: u64,
    source: Arc<dyn Source>,
    started: bool,
}

static FAKE_OUTPUTS: Mutex<Vec<FakeOutput>> = Mutex::new(Vec::new());
static NEXT_FAKE: AtomicU64 = AtomicU64::new(1);

/// The Mac's sound output devices, the default one first.
fn output_devices() -> Vec<Device> {
    if FAKE.load(Ordering::SeqCst) {
        return vec![Device {
            core: 0,
            name: "Test Speakers".into(),
            rate: 48_000,
            default: true,
            guid: guid_from("test speakers"),
        }];
    }
    unsafe { core_devices() }
}

const SYSTEM_OBJECT: u32 = 1;
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const SCOPE_OUTPUT: u32 = fourcc(b"outp");

unsafe fn property<T: Copy>(object: u32, selector: u32, scope: u32) -> Option<T> {
    let address = core_audio::PropertyAddress {
        selector,
        scope,
        element: 0,
    };
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let mut size = size_of::<T>() as u32;
    let status = core_audio::AudioObjectGetPropertyData(
        object,
        &address,
        0,
        null(),
        &mut size,
        value.as_mut_ptr() as *mut c_void,
    );
    (status == 0 && size as usize == size_of::<T>()).then(|| value.assume_init())
}

unsafe fn property_bytes(object: u32, selector: u32, scope: u32) -> Vec<u64> {
    let address = core_audio::PropertyAddress {
        selector,
        scope,
        element: 0,
    };
    let mut size = 0;
    if core_audio::AudioObjectGetPropertyDataSize(object, &address, 0, null(), &mut size) != 0 {
        return Vec::new();
    }
    let mut data = vec![0u64; (size as usize).div_ceil(8)];
    let status = core_audio::AudioObjectGetPropertyData(
        object,
        &address,
        0,
        null(),
        &mut size,
        data.as_mut_ptr() as *mut c_void,
    );
    if status != 0 {
        return Vec::new();
    }
    data.truncate((size as usize).div_ceil(8));
    data
}

unsafe fn property_text(object: u32, selector: u32) -> Option<String> {
    let text: *mut c_void = property(object, selector, SCOPE_GLOBAL)?;
    if text.is_null() {
        return None;
    }
    let mut buffer = [0 as c_char; 512];
    const UTF8: u32 = 0x0800_0100;
    let copied = core_audio::CFStringGetCString(text, buffer.as_mut_ptr(), 512, UTF8);
    crate::objc::CFRelease(text);
    (copied != 0).then(|| {
        CStr::from_ptr(buffer.as_ptr())
            .to_string_lossy()
            .into_owned()
    })
}

/// How many output channels a CoreAudio device has.
unsafe fn output_channels(device: u32) -> u32 {
    let list = property_bytes(device, fourcc(b"slay"), SCOPE_OUTPUT);
    let Some(&first) = list.first() else { return 0 };
    let count = first as u32 as usize;
    let bytes = std::slice::from_raw_parts(list.as_ptr() as *const u8, list.len() * 8);
    // AudioBufferList: a count, then 16-byte AudioBuffers from byte 8.
    (0..count)
        .filter_map(|index| bytes.get(8 + index * 16..12 + index * 16))
        .map(|channels| u32::from_le_bytes(channels.try_into().unwrap_or_default()))
        .sum()
}

unsafe fn core_devices() -> Vec<Device> {
    let default: u32 = property(SYSTEM_OBJECT, fourcc(b"dOut"), SCOPE_GLOBAL).unwrap_or(0);
    let list = property_bytes(SYSTEM_OBJECT, fourcc(b"dev#"), SCOPE_GLOBAL);
    let ids = std::slice::from_raw_parts(list.as_ptr() as *const u32, list.len() * 2);
    let mut devices: Vec<Device> = ids
        .iter()
        .copied()
        .filter(|&id| id != 0 && output_channels(id) > 0)
        .map(|id| {
            let name = property_text(id, fourcc(b"lnam")).unwrap_or_else(|| "Speakers".into());
            let uid = property_text(id, fourcc(b"uid ")).unwrap_or_else(|| name.clone());
            let rate: f64 = property(id, fourcc(b"nsrt"), SCOPE_GLOBAL).unwrap_or(48_000.0);
            let rate = if (8000.0..=384_000.0).contains(&rate) {
                rate.round() as u32
            } else {
                48_000
            };
            Device {
                core: id,
                name,
                rate,
                default: id == default,
                guid: guid_from(&uid),
            }
        })
        .collect();
    devices.sort_by_key(|device| !device.default);
    devices
}

/// A GUID that's always the same for the same text.
fn guid_from(text: &str) -> Guid {
    let hash = |seed: u64| {
        text.bytes().fold(seed, |hash, byte| {
            (hash ^ byte as u64).wrapping_mul(0x100_0000_01B3)
        })
    };
    let mut g = [0; 16];
    g[..8].copy_from_slice(&hash(0xCBF2_9CE4_8422_2325).to_le_bytes());
    g[8..].copy_from_slice(&hash(0x6C62_272E_07BB_0142).to_le_bytes());
    // Version 4 and the usual variant, like other GUIDs.
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

/// One CoreAudio output unit, which plays a [`Source`] until it's dropped.
struct Output {
    unit: *mut c_void,
    source: *mut Arc<dyn Source>,
    /// The fake output's number, or 0 for a real one.
    fake: u64,
}

// CoreAudio's output units can start and stop on any thread.
unsafe impl Send for Output {}
unsafe impl Sync for Output {}

impl Output {
    /// Opens an output on `device` that plays `source` at `rate`. It starts
    /// stopped. Errors are CoreAudio's.
    fn open(device: &Device, rate: u32, source: Arc<dyn Source>) -> Result<Output, i32> {
        if device.core == 0 {
            let id = NEXT_FAKE.fetch_add(1, Ordering::Relaxed);
            lock(&FAKE_OUTPUTS).push(FakeOutput {
                id,
                source,
                started: false,
            });
            return Ok(Output {
                unit: null_mut(),
                source: null_mut(),
                fake: id,
            });
        }
        unsafe { Output::open_unit(device, rate, source) }
    }

    unsafe fn open_unit(
        device: &Device,
        rate: u32,
        source: Arc<dyn Source>,
    ) -> Result<Output, i32> {
        use core_audio::*;
        let description = ComponentDescription {
            kind: fourcc(b"auou"),
            sub_kind: if device.default {
                fourcc(b"def ")
            } else {
                fourcc(b"ahal")
            },
            manufacturer: fourcc(b"appl"),
            flags: 0,
            flags_mask: 0,
        };
        let component = AudioComponentFindNext(null_mut(), &description);
        if component.is_null() {
            return Err(-1);
        }
        let mut unit = null_mut();
        let status = AudioComponentInstanceNew(component, &mut unit);
        if status != 0 {
            return Err(status);
        }
        let source = Box::into_raw(Box::new(source));
        // From here, dropping `output` cleans up.
        let output = Output {
            unit,
            source,
            fake: 0,
        };
        let check = |status: i32| if status == 0 { Ok(()) } else { Err(status) };
        let set_property = |property: u32, scope: u32, data: *const c_void, size: usize| {
            check(AudioUnitSetProperty(
                unit,
                property,
                scope,
                0,
                data,
                size as u32,
            ))
        };
        const CURRENT_DEVICE: u32 = 2000;
        const STREAM_FORMAT: u32 = 8;
        const RENDER_CALLBACK: u32 = 23;
        const GLOBAL: u32 = 0;
        const INPUT: u32 = 1;
        if !device.default {
            set_property(CURRENT_DEVICE, GLOBAL, &device.core as *const u32 as _, 4)?;
        }
        let format = StreamDescription {
            sample_rate: rate as f64,
            format: fourcc(b"lpcm"),
            // Float and packed, with the channels together.
            format_flags: 1 | 8,
            bytes_per_packet: 8,
            frames_per_packet: 1,
            bytes_per_frame: 8,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        };
        set_property(
            STREAM_FORMAT,
            INPUT,
            &format as *const _ as _,
            size_of::<StreamDescription>(),
        )?;
        let callback = RenderCallback {
            function: render_unit,
            refcon: source as *mut c_void,
        };
        set_property(
            RENDER_CALLBACK,
            INPUT,
            &callback as *const _ as _,
            size_of::<RenderCallback>(),
        )?;
        check(AudioUnitInitialize(unit))?;
        Ok(output)
    }

    fn start(&self) -> bool {
        if self.fake != 0 {
            if FAKE_STARTS_FAIL.load(Ordering::SeqCst) {
                return false;
            }
            self.set_fake_started(true);
            return true;
        }
        let status = unsafe { core_audio::AudioOutputUnitStart(self.unit) };
        if status != 0 {
            crate::log!("audio: CoreAudio wouldn't start an output ({status})");
        }
        status == 0
    }

    /// Stops playing, and says whether it did. Once it has, CoreAudio is
    /// done calling the source.
    fn stop(&self) -> bool {
        if self.fake != 0 {
            self.set_fake_started(false);
            return true;
        }
        unsafe { core_audio::AudioOutputUnitStop(self.unit) == 0 }
    }

    fn set_fake_started(&self, started: bool) {
        for output in lock(&FAKE_OUTPUTS)
            .iter_mut()
            .filter(|output| output.id == self.fake)
        {
            output.started = started;
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if self.fake != 0 {
            let removed = {
                let mut outputs = lock(&FAKE_OUTPUTS);
                let index = outputs.iter().position(|output| output.id == self.fake);
                index.map(|index| outputs.remove(index))
            };
            // Drops the source outside the lock.
            drop(removed);
            return;
        }
        unsafe {
            core_audio::AudioOutputUnitStop(self.unit);
            core_audio::AudioUnitUninitialize(self.unit);
            core_audio::AudioComponentInstanceDispose(self.unit);
            drop(Box::from_raw(self.source));
        }
    }
}

unsafe extern "C" fn render_unit(
    refcon: *mut c_void,
    _flags: *mut u32,
    _time: *const c_void,
    _bus: u32,
    frames: u32,
    data: *mut core_audio::BufferList,
) -> i32 {
    let source = &*(refcon as *const Arc<dyn Source>);
    let list = &mut *data;
    if list.count == 0 || list.buffers[0].data.is_null() {
        return 0;
    }
    let buffer = &mut list.buffers[0];
    let samples = (buffer.size as usize / 4).min(frames as usize * 2);
    let out = std::slice::from_raw_parts_mut(buffer.data as *mut f32, samples);
    out.fill(0.0);
    if std::panic::catch_unwind(AssertUnwindSafe(|| source.render(out))).is_err() {
        out.fill(0.0);
    }
    0
}

// ---------------------------------------------------------------------------
// COM objects
// ---------------------------------------------------------------------------

type QueryFn = unsafe extern "win64" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
type RefFn = unsafe extern "win64" fn(*mut c_void) -> u32;

/// A COM object: its function table, its count of references, then its data.
#[repr(C)]
struct Com<T> {
    table: *const c_void,
    references: AtomicU32,
    data: T,
}

fn new_com<T, V>(table: &'static V, data: T) -> *mut c_void {
    let table = table as *const V as *const c_void;
    Box::into_raw(Box::new(Com {
        table,
        references: AtomicU32::new(1),
        data,
    })) as *mut c_void
}

unsafe fn data<'a, T>(this: *mut c_void) -> &'a T {
    &(*(this as *const Com<T>)).data
}

unsafe extern "win64" fn add_ref<T>(this: *mut c_void) -> u32 {
    (*(this as *const Com<T>))
        .references
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "win64" fn release<T>(this: *mut c_void) -> u32 {
    let object = this as *mut Com<T>;
    let left = (*object).references.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        drop(Box::from_raw(object));
    }
    left
}

/// QueryInterface for an object that has one interface, `iids`, and the
/// ones it's based on.
unsafe fn query<T>(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
    iids: &[Guid],
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    let Some(iid) = read_guid(iid) else {
        return E_POINTER;
    };
    if iid != IID_IUNKNOWN && !iids.contains(&iid) {
        crate::log!("audio: no interface {}", guid_text(&iid));
        return E_NOINTERFACE;
    }
    add_ref::<T>(this);
    *out = this;
    S_OK
}

// ---------------------------------------------------------------------------
// WASAPI: MMDevice and IAudioClient
// ---------------------------------------------------------------------------

const CLSID_MM_DEVICE_ENUMERATOR: Guid = guid("BCDE0395-E52F-467C-8E3D-C4579291692E");
const IID_IMM_DEVICE_ENUMERATOR: Guid = guid("A95664D2-9614-4F35-A746-DE8DB63617E6");
const IID_IMM_DEVICE_COLLECTION: Guid = guid("0BD7A1BE-7A1A-44DB-8397-CC5392387B5E");
const IID_IMM_DEVICE: Guid = guid("D666063F-1587-4E43-81F1-B948E807363F");
const IID_IMM_ENDPOINT: Guid = guid("1BE09788-6894-4089-8586-9A2A6C265AC5");
const IID_IPROPERTY_STORE: Guid = guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99");
const IID_IAUDIO_CLIENT: Guid = guid("1CB9AD4C-DBFA-4C32-B178-C2F568A703B2");
const IID_IAUDIO_RENDER_CLIENT: Guid = guid("F294ACFC-3146-4483-A7BF-ADDCA7C260E2");
const IID_IAUDIO_CLOCK: Guid = guid("CD63314F-3FBA-4A1B-812C-EF96358728E7");
const IID_ISIMPLE_AUDIO_VOLUME: Guid = guid("87CE5498-68D6-44E5-9215-6DA47EF883D8");

const E_RENDER: u32 = 0;
const E_CAPTURE: u32 = 1;
const E_ALL: u32 = 2;
const DEVICE_STATE_ACTIVE: u32 = 1;

const AUDCLNT_E_NOT_INITIALIZED: i32 = hr(0x8889_0001);
const AUDCLNT_E_ALREADY_INITIALIZED: i32 = hr(0x8889_0002);
const AUDCLNT_E_WRONG_ENDPOINT_TYPE: i32 = hr(0x8889_0003);
const AUDCLNT_E_NOT_STOPPED: i32 = hr(0x8889_0005);
const AUDCLNT_E_BUFFER_TOO_LARGE: i32 = hr(0x8889_0006);
const AUDCLNT_E_OUT_OF_ORDER: i32 = hr(0x8889_0007);
const AUDCLNT_E_UNSUPPORTED_FORMAT: i32 = hr(0x8889_0008);
const AUDCLNT_E_INVALID_SIZE: i32 = hr(0x8889_0009);
const AUDCLNT_E_BUFFER_OPERATION_PENDING: i32 = hr(0x8889_000B);
const AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED: i32 = hr(0x8889_000E);
const AUDCLNT_E_ENDPOINT_CREATE_FAILED: i32 = hr(0x8889_000F);
const AUDCLNT_E_EVENTHANDLE_NOT_EXPECTED: i32 = hr(0x8889_0011);
const AUDCLNT_E_EVENTHANDLE_NOT_SET: i32 = hr(0x8889_0014);
const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x2_0000;
const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x4_0000;
const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 2;

/// Device periods, in 100-nanosecond units.
const DEFAULT_PERIOD: i64 = 100_000;
const MINIMUM_PERIOD: i64 = 30_000;
/// The shortest buffer a stream gets, so CoreAudio's ~10 ms requests never
/// find it empty.
const MINIMUM_BUFFER: i64 = 300_000;

unsafe extern "win64" fn create_enumerator(iid: *const Guid, out: *mut *mut c_void) -> i32 {
    let enumerator = new_com(&ENUMERATOR_TABLE, ());
    let result = enumerator_query(enumerator, iid, out);
    release::<()>(enumerator);
    result
}

#[repr(C)]
struct EnumeratorTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    enum_audio_endpoints: unsafe extern "win64" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32,
    get_default_audio_endpoint:
        unsafe extern "win64" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32,
    get_device: unsafe extern "win64" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
    register_endpoint_notification_callback:
        unsafe extern "win64" fn(*mut c_void, *mut c_void) -> i32,
    unregister_endpoint_notification_callback:
        unsafe extern "win64" fn(*mut c_void, *mut c_void) -> i32,
}

static ENUMERATOR_TABLE: EnumeratorTable = EnumeratorTable {
    query: enumerator_query,
    add_ref: add_ref::<()>,
    release: release::<()>,
    enum_audio_endpoints: enumerator_enum_audio_endpoints,
    get_default_audio_endpoint: enumerator_get_default_audio_endpoint,
    get_device: enumerator_get_device,
    register_endpoint_notification_callback: enumerator_notification,
    unregister_endpoint_notification_callback: enumerator_notification,
};

unsafe extern "win64" fn enumerator_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query::<()>(this, iid, out, &[IID_IMM_DEVICE_ENUMERATOR])
}

unsafe extern "win64" fn enumerator_enum_audio_endpoints(
    _this: *mut c_void,
    flow: u32,
    states: u32,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    if flow > E_ALL || states > 0xF {
        return E_INVALIDARG;
    }
    // There are only playback devices, and they're all active.
    let devices = if flow != E_CAPTURE && states & DEVICE_STATE_ACTIVE != 0 {
        output_devices()
    } else {
        Vec::new()
    };
    *out = new_com(&COLLECTION_TABLE, devices);
    S_OK
}

unsafe extern "win64" fn enumerator_get_default_audio_endpoint(
    _this: *mut c_void,
    flow: u32,
    role: u32,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    if flow >= E_ALL || role > 2 {
        return E_INVALIDARG;
    }
    match output_devices().into_iter().next() {
        Some(device) if flow == E_RENDER => {
            *out = new_device(device);
            S_OK
        }
        _ => E_NOTFOUND,
    }
}

unsafe extern "win64" fn enumerator_get_device(
    _this: *mut c_void,
    id: *const u16,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() || id.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    let id = read_wide(id).unwrap_or_default();
    match output_devices()
        .into_iter()
        .find(|device| device.id().eq_ignore_ascii_case(&id))
    {
        Some(device) => {
            *out = new_device(device);
            S_OK
        }
        None => E_NOTFOUND,
    }
}

/// Register and UnregisterEndpointNotificationCallback. Devices never
/// change while the game runs, as far as it knows.
unsafe extern "win64" fn enumerator_notification(_this: *mut c_void, client: *mut c_void) -> i32 {
    if client.is_null() { E_POINTER } else { S_OK }
}

#[repr(C)]
struct CollectionTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    get_count: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
    item: unsafe extern "win64" fn(*mut c_void, u32, *mut *mut c_void) -> i32,
}

static COLLECTION_TABLE: CollectionTable = CollectionTable {
    query: collection_query,
    add_ref: add_ref::<Vec<Device>>,
    release: release::<Vec<Device>>,
    get_count: collection_get_count,
    item: collection_item,
};

unsafe extern "win64" fn collection_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query::<Vec<Device>>(this, iid, out, &[IID_IMM_DEVICE_COLLECTION])
}

unsafe extern "win64" fn collection_get_count(this: *mut c_void, count: *mut u32) -> i32 {
    if count.is_null() {
        return E_POINTER;
    }
    *count = data::<Vec<Device>>(this).len() as u32;
    S_OK
}

unsafe extern "win64" fn collection_item(
    this: *mut c_void,
    index: u32,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    match data::<Vec<Device>>(this).get(index as usize) {
        Some(device) => {
            *out = new_device(device.clone());
            S_OK
        }
        None => E_INVALIDARG,
    }
}

/// An IMMDevice, which is also an IMMEndpoint through its second table.
#[repr(C)]
struct DeviceData {
    endpoint: *const c_void,
    device: Device,
}

const ENDPOINT_OFFSET: usize = offset_of!(Com<DeviceData>, data) + offset_of!(DeviceData, endpoint);

fn new_device(device: Device) -> *mut c_void {
    let endpoint = &ENDPOINT_TABLE as *const EndpointTable as *const c_void;
    new_com(&DEVICE_TABLE, DeviceData { endpoint, device })
}

#[repr(C)]
struct DeviceTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    activate: unsafe extern "win64" fn(
        *mut c_void,
        *const Guid,
        u32,
        *mut c_void,
        *mut *mut c_void,
    ) -> i32,
    open_property_store: unsafe extern "win64" fn(*mut c_void, u32, *mut *mut c_void) -> i32,
    get_id: unsafe extern "win64" fn(*mut c_void, *mut *mut u16) -> i32,
    get_state: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
}

static DEVICE_TABLE: DeviceTable = DeviceTable {
    query: device_query,
    add_ref: add_ref::<DeviceData>,
    release: release::<DeviceData>,
    activate: device_activate,
    open_property_store: device_open_property_store,
    get_id: device_get_id,
    get_state: device_get_state,
};

#[repr(C)]
struct EndpointTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    get_data_flow: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
}

static ENDPOINT_TABLE: EndpointTable = EndpointTable {
    query: endpoint_query,
    add_ref: endpoint_add_ref,
    release: endpoint_release,
    get_data_flow: endpoint_get_data_flow,
};

unsafe extern "win64" fn device_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    let Some(iid) = read_guid(iid) else {
        return E_POINTER;
    };
    let interface = if iid == IID_IUNKNOWN || iid == IID_IMM_DEVICE {
        this
    } else if iid == IID_IMM_ENDPOINT {
        (this as *mut u8).add(ENDPOINT_OFFSET) as *mut c_void
    } else {
        crate::log!("audio: no device interface {}", guid_text(&iid));
        return E_NOINTERFACE;
    };
    add_ref::<DeviceData>(this);
    *out = interface;
    S_OK
}

unsafe fn endpoint_device(this: *mut c_void) -> *mut c_void {
    (this as *mut u8).sub(ENDPOINT_OFFSET) as *mut c_void
}

unsafe extern "win64" fn endpoint_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    device_query(endpoint_device(this), iid, out)
}

unsafe extern "win64" fn endpoint_add_ref(this: *mut c_void) -> u32 {
    add_ref::<DeviceData>(endpoint_device(this))
}

unsafe extern "win64" fn endpoint_release(this: *mut c_void) -> u32 {
    release::<DeviceData>(endpoint_device(this))
}

unsafe extern "win64" fn endpoint_get_data_flow(_this: *mut c_void, flow: *mut u32) -> i32 {
    if flow.is_null() {
        return E_POINTER;
    }
    *flow = E_RENDER;
    S_OK
}

unsafe extern "win64" fn device_activate(
    this: *mut c_void,
    iid: *const Guid,
    _context: u32,
    _parameters: *mut c_void,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    let Some(iid) = read_guid(iid) else {
        return E_POINTER;
    };
    if iid != IID_IAUDIO_CLIENT {
        crate::log!("audio: can't activate {}", guid_text(&iid));
        return E_NOINTERFACE;
    }
    let device = data::<DeviceData>(this).device.clone();
    *out = new_com(
        &CLIENT_TABLE,
        Client {
            device,
            state: Mutex::default(),
        },
    );
    S_OK
}

unsafe extern "win64" fn device_open_property_store(
    this: *mut c_void,
    _access: u32,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = new_com(
        &PROPERTY_STORE_TABLE,
        data::<DeviceData>(this).device.clone(),
    );
    S_OK
}

unsafe extern "win64" fn device_get_id(this: *mut c_void, out: *mut *mut u16) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = co_task_wide(&data::<DeviceData>(this).device.id());
    if (*out).is_null() {
        E_OUTOFMEMORY
    } else {
        S_OK
    }
}

unsafe extern "win64" fn device_get_state(_this: *mut c_void, state: *mut u32) -> i32 {
    if state.is_null() {
        return E_POINTER;
    }
    *state = DEVICE_STATE_ACTIVE;
    S_OK
}

// The property store.

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct PropertyKey {
    format: Guid,
    id: u32,
}

const DEVICE_PROPERTIES: Guid = guid("A45C254E-DF1C-4EFD-8020-67D146A850E0");
const INTERFACE_PROPERTIES: Guid = guid("026E516E-B814-414B-83CD-856D6FEF4822");
const ENDPOINT_PROPERTIES: Guid = guid("1DA5D803-D492-4EDD-8C23-E0C0FFEE7F0E");
const ENGINE_PROPERTIES: Guid = guid("F19F064D-082C-4E27-BC73-6882A1BB8E4C");

const PKEY_DEVICE_DEVICE_DESC: PropertyKey = PropertyKey {
    format: DEVICE_PROPERTIES,
    id: 2,
};
const PKEY_DEVICE_FRIENDLY_NAME: PropertyKey = PropertyKey {
    format: DEVICE_PROPERTIES,
    id: 14,
};
const PKEY_DEVICE_INTERFACE_FRIENDLY_NAME: PropertyKey = PropertyKey {
    format: INTERFACE_PROPERTIES,
    id: 2,
};
const PKEY_AUDIO_ENDPOINT_FORM_FACTOR: PropertyKey = PropertyKey {
    format: ENDPOINT_PROPERTIES,
    id: 0,
};
const PKEY_AUDIO_ENDPOINT_PHYSICAL_SPEAKERS: PropertyKey = PropertyKey {
    format: ENDPOINT_PROPERTIES,
    id: 3,
};
const PKEY_AUDIO_ENDPOINT_GUID: PropertyKey = PropertyKey {
    format: ENDPOINT_PROPERTIES,
    id: 4,
};
const PKEY_AUDIO_ENGINE_DEVICE_FORMAT: PropertyKey = PropertyKey {
    format: ENGINE_PROPERTIES,
    id: 0,
};

const PROPERTY_KEYS: [PropertyKey; 7] = [
    PKEY_DEVICE_DEVICE_DESC,
    PKEY_DEVICE_FRIENDLY_NAME,
    PKEY_DEVICE_INTERFACE_FRIENDLY_NAME,
    PKEY_AUDIO_ENDPOINT_FORM_FACTOR,
    PKEY_AUDIO_ENDPOINT_PHYSICAL_SPEAKERS,
    PKEY_AUDIO_ENDPOINT_GUID,
    PKEY_AUDIO_ENGINE_DEVICE_FORMAT,
];

/// What Windows calls the driver, after the device's name.
const INTERFACE_NAME: &str = "macOS";

const VT_UI4: u16 = 19;
const VT_LPWSTR: u16 = 31;
const VT_BLOB: u16 = 65;

#[repr(C)]
struct PropertyStoreTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    get_count: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
    get_at: unsafe extern "win64" fn(*mut c_void, u32, *mut PropertyKey) -> i32,
    get_value: unsafe extern "win64" fn(*mut c_void, *const PropertyKey, *mut u8) -> i32,
    set_value: unsafe extern "win64" fn(*mut c_void, *const PropertyKey, *const u8) -> i32,
    commit: unsafe extern "win64" fn(*mut c_void) -> i32,
}

static PROPERTY_STORE_TABLE: PropertyStoreTable = PropertyStoreTable {
    query: property_store_query,
    add_ref: add_ref::<Device>,
    release: release::<Device>,
    get_count: property_store_get_count,
    get_at: property_store_get_at,
    get_value: property_store_get_value,
    set_value: property_store_set_value,
    commit: property_store_commit,
};

unsafe extern "win64" fn property_store_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query::<Device>(this, iid, out, &[IID_IPROPERTY_STORE])
}

unsafe extern "win64" fn property_store_get_count(_this: *mut c_void, count: *mut u32) -> i32 {
    if count.is_null() {
        return E_POINTER;
    }
    *count = PROPERTY_KEYS.len() as u32;
    S_OK
}

unsafe extern "win64" fn property_store_get_at(
    _this: *mut c_void,
    index: u32,
    key: *mut PropertyKey,
) -> i32 {
    if key.is_null() {
        return E_POINTER;
    }
    match PROPERTY_KEYS.get(index as usize) {
        Some(found) => {
            ptr::write_unaligned(key, *found);
            S_OK
        }
        None => E_INVALIDARG,
    }
}

/// Fills in a PROPVARIANT. Properties the device doesn't have are empty.
unsafe extern "win64" fn property_store_get_value(
    this: *mut c_void,
    key: *const PropertyKey,
    value: *mut u8,
) -> i32 {
    if key.is_null() || value.is_null() {
        return E_POINTER;
    }
    let device = data::<Device>(this);
    let key = ptr::read_unaligned(key);
    ptr::write_bytes(value, 0, 24);
    let text = |text: &str| {
        set(value, 0, VT_LPWSTR);
        set(value, 8, co_task_wide(text));
    };
    let number = |number: u32| {
        set(value, 0, VT_UI4);
        set(value, 8, number);
    };
    if key == PKEY_DEVICE_DEVICE_DESC {
        text(&device.name);
    } else if key == PKEY_DEVICE_FRIENDLY_NAME {
        text(&format!("{} ({INTERFACE_NAME})", device.name));
    } else if key == PKEY_DEVICE_INTERFACE_FRIENDLY_NAME {
        text(INTERFACE_NAME);
    } else if key == PKEY_AUDIO_ENDPOINT_FORM_FACTOR {
        // Speakers.
        number(1);
    } else if key == PKEY_AUDIO_ENDPOINT_PHYSICAL_SPEAKERS {
        // Front left and front right.
        number(3);
    } else if key == PKEY_AUDIO_ENDPOINT_GUID {
        text(&guid_text(&device.guid));
    } else if key == PKEY_AUDIO_ENGINE_DEVICE_FORMAT {
        let format = float_stereo(device.rate);
        set(value, 0, VT_BLOB);
        set(value, 8, format.len() as u32);
        set(value, 16, co_task_copy(&format));
    }
    S_OK
}

unsafe extern "win64" fn property_store_set_value(
    _this: *mut c_void,
    _key: *const PropertyKey,
    _value: *const u8,
) -> i32 {
    STG_E_ACCESSDENIED
}

unsafe extern "win64" fn property_store_commit(_this: *mut c_void) -> i32 {
    STG_E_ACCESSDENIED
}

// IAudioClient and its services.

struct Client {
    device: Device,
    state: Mutex<ClientState>,
}

#[derive(Default)]
struct ClientState {
    stream: Option<Arc<Stream>>,
    output: Option<Output>,
    started: bool,
    flags: u32,
}

/// The samples a WASAPI client has written that haven't played yet.
struct Stream {
    format: Format,
    /// How many frames the buffer holds.
    frames: usize,
    ring: Ring,
    /// What `GetBuffer` gives out, until `ReleaseBuffer` copies it in.
    scratch: Mutex<Scratch>,
    /// Frames played since the start or the last reset.
    played: AtomicU64,
    volume: AtomicU32,
    muted: AtomicBool,
    /// The event to set each time CoreAudio takes some frames, or 0.
    event: AtomicUsize,
    /// Whether CoreAudio took frames since the event was last set.
    rendered: AtomicBool,
    /// For JUSTONMAC_LOG: frames CoreAudio wanted but the game hadn't
    /// written, once the stream had started playing.
    short: AtomicU64,
    /// For JUSTONMAC_LOG: when the stream was last logged, and the frames
    /// played by then.
    logged: Mutex<(u64, u64)>,
}

struct Scratch {
    data: Box<[u8]>,
    /// The frames given out by `GetBuffer` and not released yet.
    given: Option<usize>,
}

/// Bytes in a circle, oldest first, that one thread writes and CoreAudio
/// reads without a lock. With a lock, CoreAudio had to play silence whenever
/// a game thread held it, which clicks.
///
/// Only one thread at a time may call [`Ring::push`]: `ReleaseBuffer` holds
/// the stream's scratch lock. Reading takes a [`Reading`], which only one
/// thread can have at a time.
struct Ring {
    data: Box<[UnsafeCell<u8>]>,
    /// Bytes ever written and ever read. The ring holds the difference.
    written: AtomicUsize,
    read: AtomicUsize,
    /// Whether a thread is reading.
    reading: AtomicBool,
}

/// What [`testing::between_counts`] runs, and on which thread.
type BetweenCounts = (std::thread::ThreadId, Box<dyn FnOnce() + Send>);
static BETWEEN_COUNTS: Mutex<Option<BetweenCounts>> = Mutex::new(None);
static HAS_BETWEEN_COUNTS: AtomicBool = AtomicBool::new(false);

#[cold]
fn between_counts() {
    let me = std::thread::current().id();
    let work = {
        let mut waiting = lock(&BETWEEN_COUNTS);
        match &*waiting {
            Some((thread, _)) if *thread == me => waiting.take(),
            _ => None,
        }
    };
    if let Some((_, work)) = work {
        HAS_BETWEEN_COUNTS.store(false, Ordering::SeqCst);
        work();
    }
}

/// The right to read a [`Ring`], until dropped.
struct Reading<'a>(&'a Ring);

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.reading.store(false, Ordering::Release);
    }
}

// The writer only touches bytes the reader has finished with, and the
// reader only bytes the writer has finished, as the counts say.
unsafe impl Sync for Ring {}

impl Ring {
    fn new(size: usize) -> Ring {
        Ring {
            data: (0..size).map(|_| UnsafeCell::new(0)).collect(),
            written: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            reading: AtomicBool::new(false),
        }
    }

    /// Lets this thread read, unless another is.
    fn reader(&self) -> Option<Reading<'_>> {
        // Made only once the flag is ours: dropping one ends the reading.
        if self.reading.swap(true, Ordering::Acquire) {
            None
        } else {
            Some(Reading(self))
        }
    }

    /// Forgets the bytes waiting, once no other thread is reading.
    fn clear(&self) {
        loop {
            if let Some(reading) = self.reader() {
                let written = self.written.load(Ordering::Acquire);
                reading.0.read.store(written, Ordering::Release);
                return;
            }
            std::thread::yield_now();
        }
    }

    fn start(&self) -> *mut u8 {
        UnsafeCell::raw_get(self.data.as_ptr())
    }

    /// The bytes waiting to play. Both counts move while this reads them,
    /// so it reads `written` on both sides of `read` until it's the same,
    /// which makes them a pair that held at once.
    fn len(&self) -> usize {
        self.len_with(|| {})
    }

    /// [`Ring::len`], running `between` between the first two reads.
    fn len_with(&self, between: impl FnOnce()) -> usize {
        let mut written = self.written.load(Ordering::Acquire);
        between();
        loop {
            let read = self.read.load(Ordering::Acquire);
            let again = self.written.load(Ordering::Acquire);
            if again == written {
                return written.wrapping_sub(read).min(self.data.len());
            }
            written = again;
        }
    }

    fn free(&self) -> usize {
        self.data.len() - self.len()
    }

    /// Adds what fits of `bytes`.
    fn push(&self, bytes: &[u8]) {
        let size = self.data.len();
        let written = self.written.load(Ordering::Relaxed);
        let bytes = &bytes[..bytes.len().min(self.free())];
        let end = written % size.max(1);
        let first = bytes.len().min(size - end);
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), self.start().add(end), first);
            ptr::copy_nonoverlapping(bytes[first..].as_ptr(), self.start(), bytes.len() - first);
        }
        self.written
            .store(written.wrapping_add(bytes.len()), Ordering::Release);
    }
}

impl Reading<'_> {
    /// The byte `offset` after the oldest one.
    fn at(&self, offset: usize) -> *const u8 {
        let ring = self.0;
        let read = ring.read.load(Ordering::Relaxed);
        unsafe {
            ring.start()
                .add(read.wrapping_add(offset) % ring.data.len())
        }
    }

    fn pop(&self, bytes: usize) {
        let ring = self.0;
        let bytes = bytes.min(ring.len());
        let read = ring.read.load(Ordering::Relaxed);
        ring.read.store(read.wrapping_add(bytes), Ordering::Release);
    }
}

impl Source for Stream {
    fn render(&self, out: &mut [f32]) {
        let block = self.format.block;
        // Two threads reading at once would play the same frames twice.
        let Some(ring) = self.ring.reader() else {
            return;
        };
        let played = {
            let frames = (self.ring.len() / block).min(out.len() / 2);
            if frames < out.len() / 2 && self.played.load(Ordering::Relaxed) > 0 {
                let missing = out.len() / 2 - frames;
                self.short.fetch_add(missing as u64, Ordering::Relaxed);
            }
            for (frame, pair) in out
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .take(frames)
                .enumerate()
            {
                // Frames never wrap, because the ring holds whole frames.
                let (left, right) = unsafe { self.format.stereo(ring.at(frame * block)) };
                pair[0] = left;
                pair[1] = right;
            }
            ring.pop(frames * block);
            drop(ring);
            frames
        };
        self.played.fetch_add(played as u64, Ordering::Relaxed);
        let gain = if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            f32::from_bits(self.volume.load(Ordering::Relaxed))
        };
        if gain != 1.0 {
            out[..played * 2]
                .iter_mut()
                .for_each(|sample| *sample *= gain);
        }
        if self.event.load(Ordering::Relaxed) != 0 {
            self.rendered.store(true, Ordering::Release);
            wake_jobs();
        }
    }
}

impl Stream {
    /// Every 10 seconds, logs how fast the stream plays and how often it ran
    /// dry, which is what crackles and drop-outs sound like.
    fn log(&self, padding: u32) {
        let now = now_ns();
        let played = self.played.load(Ordering::Relaxed);
        let mut logged = lock(&self.logged);
        let seconds = now.saturating_sub(logged.0) as f64 / 1e9;
        if seconds < 10.0 {
            return;
        }
        let rate = played.saturating_sub(logged.1) as f64 / seconds;
        *logged = (now, played);
        crate::log!(
            "audio: {} Hz stream played {rate:.0} frames a second, {padding} waiting; \
             {} frames short so far",
            self.format.rate,
            self.short.load(Ordering::Relaxed),
        );
    }
}

impl Notify for Stream {
    fn notify(&self) {
        let event = self.event.load(Ordering::Relaxed);
        if self.rendered.swap(false, Ordering::Acquire) && event != 0 {
            set_event(event);
        }
    }
}

#[repr(C)]
struct ClientTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    initialize:
        unsafe extern "win64" fn(*mut c_void, u32, u32, i64, i64, *const u8, *const Guid) -> i32,
    get_buffer_size: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
    get_stream_latency: unsafe extern "win64" fn(*mut c_void, *mut i64) -> i32,
    get_current_padding: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
    is_format_supported: unsafe extern "win64" fn(*mut c_void, u32, *const u8, *mut *mut u8) -> i32,
    get_mix_format: unsafe extern "win64" fn(*mut c_void, *mut *mut u8) -> i32,
    get_device_period: unsafe extern "win64" fn(*mut c_void, *mut i64, *mut i64) -> i32,
    start: unsafe extern "win64" fn(*mut c_void) -> i32,
    stop: unsafe extern "win64" fn(*mut c_void) -> i32,
    reset: unsafe extern "win64" fn(*mut c_void) -> i32,
    set_event_handle: unsafe extern "win64" fn(*mut c_void, usize) -> i32,
    get_service: unsafe extern "win64" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
}

static CLIENT_TABLE: ClientTable = ClientTable {
    query: client_query,
    add_ref: add_ref::<Client>,
    release: release::<Client>,
    initialize: client_initialize,
    get_buffer_size: client_get_buffer_size,
    get_stream_latency: client_get_stream_latency,
    get_current_padding: client_get_current_padding,
    is_format_supported: client_is_format_supported,
    get_mix_format: client_get_mix_format,
    get_device_period: client_get_device_period,
    start: client_start,
    stop: client_stop,
    reset: client_reset,
    set_event_handle: client_set_event_handle,
    get_service: client_get_service,
};

unsafe extern "win64" fn client_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query::<Client>(this, iid, out, &[IID_IAUDIO_CLIENT])
}

/// The client's stream, once it's initialized.
unsafe fn client_stream(this: *mut c_void) -> Result<Arc<Stream>, i32> {
    lock(&data::<Client>(this).state)
        .stream
        .clone()
        .ok_or(AUDCLNT_E_NOT_INITIALIZED)
}

unsafe extern "win64" fn client_initialize(
    this: *mut c_void,
    share_mode: u32,
    flags: u32,
    duration: i64,
    _periodicity: i64,
    format: *const u8,
    _session: *const Guid,
) -> i32 {
    let client = data::<Client>(this);
    let mut state = lock(&client.state);
    if state.stream.is_some() {
        return AUDCLNT_E_ALREADY_INITIALIZED;
    }
    if share_mode != 0 {
        return AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED;
    }
    if format.is_null() {
        return E_POINTER;
    }
    if flags & AUDCLNT_STREAMFLAGS_LOOPBACK != 0 {
        return AUDCLNT_E_WRONG_ENDPOINT_TYPE;
    }
    let Some(format) = Format::read(format) else {
        return AUDCLNT_E_UNSUPPORTED_FORMAT;
    };
    let duration = duration.max(MINIMUM_BUFFER) as u128;
    let frames = (duration * format.rate as u128).div_ceil(10_000_000) as usize;
    let bytes = frames * format.block;
    let stream = Arc::new(Stream {
        ring: Ring::new(bytes),
        scratch: Mutex::new(Scratch {
            data: vec![0; bytes].into_boxed_slice(),
            given: None,
        }),
        frames,
        played: AtomicU64::new(0),
        volume: AtomicU32::new(1.0f32.to_bits()),
        muted: AtomicBool::new(false),
        event: AtomicUsize::new(0),
        rendered: AtomicBool::new(false),
        short: AtomicU64::new(0),
        logged: Mutex::new((now_ns(), 0)),
        format,
    });
    let output = match Output::open(&client.device, stream.format.rate, stream.clone()) {
        Ok(output) => output,
        Err(status) => {
            crate::log!("audio: can't open {} ({status})", client.device.name);
            return AUDCLNT_E_ENDPOINT_CREATE_FAILED;
        }
    };
    state.stream = Some(stream);
    state.output = Some(output);
    state.flags = flags;
    S_OK
}

unsafe extern "win64" fn client_get_buffer_size(this: *mut c_void, frames: *mut u32) -> i32 {
    if frames.is_null() {
        return E_POINTER;
    }
    match client_stream(this) {
        Ok(stream) => {
            *frames = stream.frames as u32;
            S_OK
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn client_get_stream_latency(this: *mut c_void, latency: *mut i64) -> i32 {
    if latency.is_null() {
        return E_POINTER;
    }
    match client_stream(this) {
        Ok(_) => {
            *latency = DEFAULT_PERIOD;
            S_OK
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn client_get_current_padding(this: *mut c_void, padding: *mut u32) -> i32 {
    if padding.is_null() {
        return E_POINTER;
    }
    match client_stream(this) {
        Ok(stream) => {
            let bytes = match HAS_BETWEEN_COUNTS.load(Ordering::Relaxed) {
                true => stream.ring.len_with(between_counts),
                false => stream.ring.len(),
            };
            let frames = bytes / stream.format.block;
            *padding = frames.min(stream.frames) as u32;
            if crate::windows::loader::logging() {
                stream.log(*padding);
            }
            S_OK
        }
        Err(error) => error,
    }
}

/// Every format we can read works, at any rate, because CoreAudio converts.
unsafe extern "win64" fn client_is_format_supported(
    _this: *mut c_void,
    share_mode: u32,
    format: *const u8,
    closest: *mut *mut u8,
) -> i32 {
    if !closest.is_null() {
        *closest = null_mut();
    }
    if format.is_null() {
        return E_POINTER;
    }
    if share_mode != 0 || Format::read(format).is_none() {
        return AUDCLNT_E_UNSUPPORTED_FORMAT;
    }
    S_OK
}

unsafe extern "win64" fn client_get_mix_format(this: *mut c_void, out: *mut *mut u8) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = co_task_copy(&float_stereo(data::<Client>(this).device.rate)) as *mut u8;
    if (*out).is_null() {
        E_OUTOFMEMORY
    } else {
        S_OK
    }
}

unsafe extern "win64" fn client_get_device_period(
    _this: *mut c_void,
    default: *mut i64,
    minimum: *mut i64,
) -> i32 {
    if default.is_null() && minimum.is_null() {
        return E_POINTER;
    }
    if !default.is_null() {
        *default = DEFAULT_PERIOD;
    }
    if !minimum.is_null() {
        *minimum = MINIMUM_PERIOD;
    }
    S_OK
}

unsafe extern "win64" fn client_start(this: *mut c_void) -> i32 {
    let mut state = lock(&data::<Client>(this).state);
    let (Some(stream), Some(output)) = (&state.stream, &state.output) else {
        return AUDCLNT_E_NOT_INITIALIZED;
    };
    if state.started {
        return AUDCLNT_E_NOT_STOPPED;
    }
    if state.flags & AUDCLNT_STREAMFLAGS_EVENTCALLBACK != 0
        && stream.event.load(Ordering::Relaxed) == 0
    {
        return AUDCLNT_E_EVENTHANDLE_NOT_SET;
    }
    if !output.start() {
        return AUDCLNT_E_ENDPOINT_CREATE_FAILED;
    }
    state.started = true;
    S_OK
}

unsafe extern "win64" fn client_stop(this: *mut c_void) -> i32 {
    let mut state = lock(&data::<Client>(this).state);
    let Some(output) = &state.output else {
        return AUDCLNT_E_NOT_INITIALIZED;
    };
    if !state.started {
        return S_FALSE;
    }
    // A stream that didn't stop may still be playing, so it can't be reset.
    if !output.stop() {
        return E_FAIL;
    }
    state.started = false;
    S_OK
}

unsafe extern "win64" fn client_reset(this: *mut c_void) -> i32 {
    let state = lock(&data::<Client>(this).state);
    let Some(stream) = &state.stream else {
        return AUDCLNT_E_NOT_INITIALIZED;
    };
    if state.started {
        return AUDCLNT_E_NOT_STOPPED;
    }
    if lock(&stream.scratch).given.is_some() {
        return AUDCLNT_E_BUFFER_OPERATION_PENDING;
    }
    stream.ring.clear();
    stream.played.store(0, Ordering::Relaxed);
    lock(&stream.logged).1 = 0;
    S_OK
}

unsafe extern "win64" fn client_set_event_handle(this: *mut c_void, event: usize) -> i32 {
    let state = lock(&data::<Client>(this).state);
    let Some(stream) = &state.stream else {
        return AUDCLNT_E_NOT_INITIALIZED;
    };
    if state.flags & AUDCLNT_STREAMFLAGS_EVENTCALLBACK == 0 {
        return AUDCLNT_E_EVENTHANDLE_NOT_EXPECTED;
    }
    if event == 0 {
        return E_INVALIDARG;
    }
    let first = stream.event.swap(event, Ordering::Relaxed) == 0;
    if first {
        let weak: Weak<Stream> = Arc::downgrade(stream);
        watch(weak);
    }
    S_OK
}

unsafe extern "win64" fn client_get_service(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    let stream = match client_stream(this) {
        Ok(stream) => stream,
        Err(error) => return error,
    };
    let Some(iid) = read_guid(iid) else {
        return E_POINTER;
    };
    let service = || {
        add_ref::<Client>(this);
        Service {
            client: this,
            stream,
        }
    };
    *out = match iid {
        IID_IAUDIO_RENDER_CLIENT => new_com(&RENDER_CLIENT_TABLE, service()),
        IID_IAUDIO_CLOCK => new_com(&CLOCK_TABLE, service()),
        IID_ISIMPLE_AUDIO_VOLUME => new_com(&VOLUME_TABLE, service()),
        _ => {
            crate::log!("audio: no client service {}", guid_text(&iid));
            return E_NOINTERFACE;
        }
    };
    S_OK
}

/// An object from `GetService`, which keeps its client alive.
struct Service {
    client: *mut c_void,
    stream: Arc<Stream>,
}

impl Drop for Service {
    fn drop(&mut self) {
        unsafe { release::<Client>(self.client) };
    }
}

#[repr(C)]
struct RenderClientTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    get_buffer: unsafe extern "win64" fn(*mut c_void, u32, *mut *mut u8) -> i32,
    release_buffer: unsafe extern "win64" fn(*mut c_void, u32, u32) -> i32,
}

static RENDER_CLIENT_TABLE: RenderClientTable = RenderClientTable {
    query: render_client_query,
    add_ref: add_ref::<Service>,
    release: release::<Service>,
    get_buffer: render_client_get_buffer,
    release_buffer: render_client_release_buffer,
};

unsafe extern "win64" fn render_client_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query::<Service>(this, iid, out, &[IID_IAUDIO_RENDER_CLIENT])
}

/// Gives out room for `frames` frames, cleared to silence.
unsafe extern "win64" fn render_client_get_buffer(
    this: *mut c_void,
    frames: u32,
    out: *mut *mut u8,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    let stream = &data::<Service>(this).stream;
    let mut scratch = lock(&stream.scratch);
    if scratch.given.is_some() {
        return AUDCLNT_E_OUT_OF_ORDER;
    }
    let frames = frames as usize;
    if frames > stream.ring.free() / stream.format.block {
        return AUDCLNT_E_BUFFER_TOO_LARGE;
    }
    scratch.data[..frames * stream.format.block].fill(stream.format.silence());
    scratch.given = Some(frames);
    *out = scratch.data.as_mut_ptr();
    S_OK
}

unsafe extern "win64" fn render_client_release_buffer(
    this: *mut c_void,
    frames: u32,
    flags: u32,
) -> i32 {
    let stream = &data::<Service>(this).stream;
    let mut scratch = lock(&stream.scratch);
    let Some(given) = scratch.given.take() else {
        return AUDCLNT_E_OUT_OF_ORDER;
    };
    let frames = frames as usize;
    if frames > given {
        return AUDCLNT_E_INVALID_SIZE;
    }
    let bytes = &mut scratch.data[..frames * stream.format.block];
    if flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 {
        bytes.fill(stream.format.silence());
    }
    stream.ring.push(bytes);
    S_OK
}

#[repr(C)]
struct ClockTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    get_frequency: unsafe extern "win64" fn(*mut c_void, *mut u64) -> i32,
    get_position: unsafe extern "win64" fn(*mut c_void, *mut u64, *mut u64) -> i32,
    get_characteristics: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
}

static CLOCK_TABLE: ClockTable = ClockTable {
    query: clock_query,
    add_ref: add_ref::<Service>,
    release: release::<Service>,
    get_frequency: clock_get_frequency,
    get_position: clock_get_position,
    get_characteristics: clock_get_characteristics,
};

unsafe extern "win64" fn clock_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query::<Service>(this, iid, out, &[IID_IAUDIO_CLOCK])
}

/// Positions count frames.
unsafe extern "win64" fn clock_get_frequency(this: *mut c_void, frequency: *mut u64) -> i32 {
    if frequency.is_null() {
        return E_POINTER;
    }
    *frequency = data::<Service>(this).stream.format.rate as u64;
    S_OK
}

unsafe extern "win64" fn clock_get_position(
    this: *mut c_void,
    position: *mut u64,
    time: *mut u64,
) -> i32 {
    if position.is_null() {
        return E_POINTER;
    }
    *position = data::<Service>(this).stream.played.load(Ordering::Relaxed);
    if !time.is_null() {
        *time = now_ns() / 100;
    }
    S_OK
}

unsafe extern "win64" fn clock_get_characteristics(
    _this: *mut c_void,
    characteristics: *mut u32,
) -> i32 {
    if characteristics.is_null() {
        return E_POINTER;
    }
    *characteristics = 0;
    S_OK
}

#[repr(C)]
struct VolumeTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    set_master_volume: unsafe extern "win64" fn(*mut c_void, f32, *const Guid) -> i32,
    get_master_volume: unsafe extern "win64" fn(*mut c_void, *mut f32) -> i32,
    set_mute: unsafe extern "win64" fn(*mut c_void, i32, *const Guid) -> i32,
    get_mute: unsafe extern "win64" fn(*mut c_void, *mut i32) -> i32,
}

static VOLUME_TABLE: VolumeTable = VolumeTable {
    query: volume_query,
    add_ref: add_ref::<Service>,
    release: release::<Service>,
    set_master_volume: volume_set_master_volume,
    get_master_volume: volume_get_master_volume,
    set_mute: volume_set_mute,
    get_mute: volume_get_mute,
};

unsafe extern "win64" fn volume_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query::<Service>(this, iid, out, &[IID_ISIMPLE_AUDIO_VOLUME])
}

unsafe extern "win64" fn volume_set_master_volume(
    this: *mut c_void,
    level: f32,
    _context: *const Guid,
) -> i32 {
    if !(0.0..=1.0).contains(&level) {
        return E_INVALIDARG;
    }
    data::<Service>(this)
        .stream
        .volume
        .store(level.to_bits(), Ordering::Relaxed);
    S_OK
}

unsafe extern "win64" fn volume_get_master_volume(this: *mut c_void, level: *mut f32) -> i32 {
    if level.is_null() {
        return E_POINTER;
    }
    *level = f32::from_bits(data::<Service>(this).stream.volume.load(Ordering::Relaxed));
    S_OK
}

unsafe extern "win64" fn volume_set_mute(
    this: *mut c_void,
    mute: i32,
    _context: *const Guid,
) -> i32 {
    data::<Service>(this)
        .stream
        .muted
        .store(mute != 0, Ordering::Relaxed);
    S_OK
}

unsafe extern "win64" fn volume_get_mute(this: *mut c_void, mute: *mut i32) -> i32 {
    if mute.is_null() {
        return E_POINTER;
    }
    *mute = data::<Service>(this).stream.muted.load(Ordering::Relaxed) as i32;
    S_OK
}

// ---------------------------------------------------------------------------
// DirectSound
// ---------------------------------------------------------------------------

const CLSID_DIRECT_SOUND: Guid = guid("47D4D946-62E8-11CF-93BC-444553540000");
const CLSID_DIRECT_SOUND8: Guid = guid("3901CC3F-84B5-4FA4-BA35-AA8172B8A09B");
const IID_IDIRECT_SOUND: Guid = guid("279AFA83-4981-11CE-A521-0020AF0BE560");
const IID_IDIRECT_SOUND8: Guid = guid("C50A7E93-F395-4834-9EF6-7FA99DE50966");
const IID_IDIRECT_SOUND_BUFFER: Guid = guid("279AFA85-4981-11CE-A521-0020AF0BE560");
const IID_IDIRECT_SOUND_BUFFER8: Guid = guid("6825A449-7524-4D82-920F-50E36AB3AB1E");
const DSDEVID_DEFAULT_PLAYBACK: Guid = guid("DEF00000-9C6D-47ED-AAF1-4DDA8F2B5C03");
const DSDEVID_DEFAULT_CAPTURE: Guid = guid("DEF00001-9C6D-47ED-AAF1-4DDA8F2B5C03");
const DSDEVID_DEFAULT_VOICE_PLAYBACK: Guid = guid("DEF00002-9C6D-47ED-AAF1-4DDA8F2B5C03");
const DSDEVID_DEFAULT_VOICE_CAPTURE: Guid = guid("DEF00003-9C6D-47ED-AAF1-4DDA8F2B5C03");

const DS_OK: i32 = 0;
const DSERR_ALLOCATED: i32 = hr(0x8878_000A);
const DSERR_CONTROLUNAVAIL: i32 = hr(0x8878_001E);
const DSERR_INVALIDPARAM: i32 = E_INVALIDARG;
const DSERR_INVALIDCALL: i32 = hr(0x8878_0032);
const DSERR_PRIORITYLEVELNEEDED: i32 = hr(0x8878_0046);
const DSERR_BADFORMAT: i32 = hr(0x8878_0064);
const DSERR_NODRIVER: i32 = hr(0x8878_0078);
const DSERR_ALREADYINITIALIZED: i32 = hr(0x8878_0082);
const DSERR_NOAGGREGATION: i32 = CLASS_E_NOAGGREGATION;
const DSERR_UNINITIALIZED: i32 = hr(0x8878_00AA);

const DSSCL_NORMAL: u32 = 1;
const DSSCL_PRIORITY: u32 = 2;
const DSSCL_WRITEPRIMARY: u32 = 4;

const DSBCAPS_PRIMARYBUFFER: u32 = 0x1;
const DSBCAPS_LOCHARDWARE: u32 = 0x4;
const DSBCAPS_LOCSOFTWARE: u32 = 0x8;
const DSBCAPS_CTRLFREQUENCY: u32 = 0x20;
const DSBCAPS_CTRLPAN: u32 = 0x40;
const DSBCAPS_CTRLVOLUME: u32 = 0x80;
const DSBPLAY_LOOPING: u32 = 1;
const DSBLOCK_FROMWRITECURSOR: u32 = 1;
const DSBLOCK_ENTIREBUFFER: u32 = 2;
const DSBSTATUS_PLAYING: u32 = 1;
const DSBSTATUS_LOOPING: u32 = 4;
const DSBSIZE_MIN: u32 = 4;
const DSBSIZE_MAX: u32 = 0x0FFF_FFFF;
const DSBFREQUENCY_MIN: u32 = 100;
const DSBFREQUENCY_MAX: u32 = 200_000;
const DSBVOLUME_MIN: i32 = -10_000;
const DSBPAN_RIGHT: i32 = 10_000;
/// Stereo, with the speakers wide apart.
const DSSPEAKER_STEREO_WIDE: u32 = 4 | (20 << 16);
/// The bytes in the primary buffer we pretend to have.
const PRIMARY_BYTES: u32 = 32_768;
/// How far ahead of the play cursor the write cursor is.
const WRITE_AHEAD_MS: usize = 15;

/// An IDirectSound(8) object. It plays once `Initialize` picks a device.
struct Sound {
    device: OnceLock<Arc<DsDevice>>,
    level: AtomicU32,
    speakers: AtomicU32,
    primary: Mutex<PrimaryState>,
}

struct PrimaryState {
    format: Vec<u8>,
    playing: bool,
    volume: i32,
    pan: i32,
}

/// The output a DirectSound object plays its buffers on.
struct DsDevice {
    mixer: Arc<Mixer>,
    _output: Output,
}

struct Mixer {
    rate: u32,
    voices: Mutex<Vec<Weak<Voice>>>,
    /// Frames mixed so far, for the primary buffer's cursor.
    mixed: AtomicU64,
}

/// A secondary buffer's sound.
struct Voice {
    memory: Arc<Memory>,
    format: Format,
    flags: u32,
    state: Mutex<VoiceState>,
}

#[derive(Clone, Copy, Default)]
struct VoiceState {
    playing: bool,
    looping: bool,
    /// The play cursor, in frames.
    position: f64,
    /// Hundredths of a decibel, -10000 to 0.
    volume: i32,
    /// -10000 (left) to 10000 (right).
    pan: i32,
    /// Samples a second, or 0 for the format's own.
    frequency: u32,
}

/// A secondary buffer's bytes, which duplicates share. The game writes
/// them while they play, like on Windows, but not where the mixer reads:
/// `Lock` gives it `staging`, and `Unlock` copies what it wrote to `live`.
struct Memory {
    staging: *mut u8,
    live: Mutex<Box<[u8]>>,
    len: usize,
}

unsafe impl Send for Memory {}
unsafe impl Sync for Memory {}

impl Memory {
    fn new(len: usize) -> Memory {
        let staging = Box::into_raw(vec![0u8; len].into_boxed_slice()) as *mut u8;
        Memory {
            staging,
            live: Mutex::new(vec![0u8; len].into_boxed_slice()),
            len,
        }
    }

    /// Plays the `bytes` bytes the game wrote at `pointer`, which `Lock`
    /// gave it. False if `Lock` didn't.
    unsafe fn publish(&self, pointer: *const u8, bytes: usize) -> bool {
        if pointer.is_null() {
            return true;
        }
        let offset = (pointer as usize).wrapping_sub(self.staging as usize);
        if offset >= self.len {
            return false;
        }
        let bytes = bytes.min(self.len - offset);
        let mut live = lock(&self.live);
        ptr::copy_nonoverlapping(pointer, live.as_mut_ptr().add(offset), bytes);
        true
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(ptr::slice_from_raw_parts_mut(
                self.staging,
                self.len,
            )))
        };
    }
}

/// Converts hundredths of a decibel to a gain.
fn decibels(hundredths: i32) -> f32 {
    if hundredths <= DSBVOLUME_MIN {
        0.0
    } else {
        10f32.powf(hundredths as f32 / 2000.0)
    }
}

impl VoiceState {
    fn rate(&self, format: &Format) -> u32 {
        if self.frequency == 0 {
            format.rate
        } else {
            self.frequency
        }
    }

    fn gains(&self) -> [f32; 2] {
        let volume = decibels(self.volume);
        [
            volume * decibels(-self.pan.max(0)),
            volume * decibels(self.pan.min(0)),
        ]
    }
}

impl Voice {
    fn frames(&self) -> usize {
        self.memory.len / self.format.block
    }

    /// Adds this buffer's sound to `out` at the mixer's `rate`.
    fn mix(&self, out: &mut [f32], rate: u32) {
        // A game thread is changing the buffer: it stays where it is this
        // time.
        let Some(mut state) = try_lock(&self.state) else {
            return;
        };
        let frames = self.frames();
        if !state.playing || frames == 0 {
            return;
        }
        let Some(live) = try_lock(&self.memory.live) else {
            return;
        };
        let data = live.as_ptr();
        let step = state.rate(&self.format) as f64 / rate as f64;
        let [to_left, to_right] = state.gains();
        let block = self.format.block;
        for pair in out.as_chunks_mut::<2>().0 {
            let index = (state.position as usize).min(frames - 1);
            let fraction = (state.position - index as f64) as f32;
            let next = if index + 1 < frames {
                index + 1
            } else if state.looping {
                0
            } else {
                index
            };
            let (left, right, next_left, next_right) = unsafe {
                let (left, right) = self.format.stereo(data.add(index * block));
                let (next_left, next_right) = self.format.stereo(data.add(next * block));
                (left, right, next_left, next_right)
            };
            pair[0] += (left + (next_left - left) * fraction) * to_left;
            pair[1] += (right + (next_right - right) * fraction) * to_right;
            state.position += step;
            if state.position >= frames as f64 {
                if state.looping {
                    state.position %= frames as f64;
                } else {
                    state.playing = false;
                    state.position = 0.0;
                    break;
                }
            }
        }
    }
}

impl Source for Mixer {
    fn render(&self, out: &mut [f32]) {
        // The game's threads add and forget voices, so nothing here
        // allocates or frees.
        if let Some(voices) = try_lock(&self.voices) {
            for voice in voices.iter().filter_map(Weak::upgrade) {
                voice.mix(out, self.rate);
            }
        }
        self.mixed
            .fetch_add(out.len() as u64 / 2, Ordering::Relaxed);
    }
}

fn new_sound() -> *mut c_void {
    let sound = Sound {
        device: OnceLock::new(),
        level: AtomicU32::new(0),
        speakers: AtomicU32::new(DSSPEAKER_STEREO_WIDE),
        primary: Mutex::new(PrimaryState {
            format: pcm_format(44_100, 2, 16),
            playing: false,
            volume: 0,
            pan: 0,
        }),
    };
    new_com(&SOUND_TABLE, Arc::new(sound))
}

unsafe extern "win64" fn create_direct_sound(iid: *const Guid, out: *mut *mut c_void) -> i32 {
    let sound = new_sound();
    let result = sound_query(sound, iid, out);
    release::<Arc<Sound>>(sound);
    result
}

unsafe fn direct_sound_create(
    device: *const Guid,
    out: *mut *mut c_void,
    outer: *mut c_void,
) -> i32 {
    if out.is_null() {
        return DSERR_INVALIDPARAM;
    }
    *out = null_mut();
    if !outer.is_null() {
        return DSERR_NOAGGREGATION;
    }
    let sound = new_sound();
    let result = sound_initialize(sound, device);
    if result != DS_OK {
        release::<Arc<Sound>>(sound);
        return result;
    }
    *out = sound;
    DS_OK
}

unsafe extern "win64" fn DirectSoundCreate(
    device: *const Guid,
    out: *mut *mut c_void,
    outer: *mut c_void,
) -> i32 {
    direct_sound_create(device, out, outer)
}

unsafe extern "win64" fn DirectSoundCreate8(
    device: *const Guid,
    out: *mut *mut c_void,
    outer: *mut c_void,
) -> i32 {
    direct_sound_create(device, out, outer)
}

/// The playback device a DirectSound GUID means: null or a default means
/// the default device.
unsafe fn playback_device(device: *const Guid) -> Option<Device> {
    let devices = output_devices();
    match read_guid(device) {
        None | Some(DSDEVID_DEFAULT_PLAYBACK | DSDEVID_DEFAULT_VOICE_PLAYBACK) => {
            devices.into_iter().next()
        }
        Some(wanted) => devices.into_iter().find(|device| device.guid == wanted),
    }
}

type EnumerateW = unsafe extern "win64" fn(*const Guid, *const u16, *const u16, *mut c_void) -> i32;
type EnumerateA =
    unsafe extern "win64" fn(*const Guid, *const c_char, *const c_char, *mut c_void) -> i32;

/// Calls `callback` with the primary sound driver, then each device, until
/// it returns FALSE.
unsafe extern "win64" fn DirectSoundEnumerateW(
    callback: Option<EnumerateW>,
    context: *mut c_void,
) -> i32 {
    let Some(callback) = callback else {
        return DSERR_INVALIDPARAM;
    };
    let primary = wide("Primary Sound Driver");
    if callback(null(), primary.as_ptr(), wide("").as_ptr(), context) == 0 {
        return DS_OK;
    }
    for device in output_devices() {
        let (name, id) = (wide(&device.name), wide(&device.id()));
        if callback(&device.guid, name.as_ptr(), id.as_ptr(), context) == 0 {
            break;
        }
    }
    DS_OK
}

unsafe extern "win64" fn DirectSoundEnumerateA(
    callback: Option<EnumerateA>,
    context: *mut c_void,
) -> i32 {
    let Some(callback) = callback else {
        return DSERR_INVALIDPARAM;
    };
    let primary = ansi("Primary Sound Driver");
    if callback(null(), primary.as_ptr() as _, c"".as_ptr(), context) == 0 {
        return DS_OK;
    }
    for device in output_devices() {
        let (name, id) = (ansi(&device.name), ansi(&device.id()));
        if callback(&device.guid, name.as_ptr() as _, id.as_ptr() as _, context) == 0 {
            break;
        }
    }
    DS_OK
}

/// There are no recording devices.
unsafe extern "win64" fn DirectSoundCaptureCreate(
    _device: *const Guid,
    out: *mut *mut c_void,
    _outer: *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    DSERR_NODRIVER
}

unsafe extern "win64" fn DirectSoundCaptureCreate8(
    device: *const Guid,
    out: *mut *mut c_void,
    outer: *mut c_void,
) -> i32 {
    DirectSoundCaptureCreate(device, out, outer)
}

unsafe extern "win64" fn DirectSoundCaptureEnumerateW(
    callback: Option<EnumerateW>,
    _context: *mut c_void,
) -> i32 {
    if callback.is_none() {
        DSERR_INVALIDPARAM
    } else {
        DS_OK
    }
}

unsafe extern "win64" fn DirectSoundCaptureEnumerateA(
    callback: Option<EnumerateA>,
    _context: *mut c_void,
) -> i32 {
    if callback.is_none() {
        DSERR_INVALIDPARAM
    } else {
        DS_OK
    }
}

/// The GUID of the device a default device GUID means.
unsafe extern "win64" fn GetDeviceID(source: *const Guid, out: *mut Guid) -> i32 {
    if out.is_null() {
        return DSERR_INVALIDPARAM;
    }
    if let Some(DSDEVID_DEFAULT_CAPTURE | DSDEVID_DEFAULT_VOICE_CAPTURE) = read_guid(source) {
        return DSERR_NODRIVER;
    }
    match playback_device(source) {
        Some(device) => {
            ptr::write_unaligned(out, device.guid);
            DS_OK
        }
        None => DSERR_INVALIDPARAM,
    }
}

#[repr(C)]
struct SoundTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    create_sound_buffer:
        unsafe extern "win64" fn(*mut c_void, *const u8, *mut *mut c_void, *mut c_void) -> i32,
    get_caps: unsafe extern "win64" fn(*mut c_void, *mut u8) -> i32,
    duplicate_sound_buffer:
        unsafe extern "win64" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32,
    set_cooperative_level: unsafe extern "win64" fn(*mut c_void, usize, u32) -> i32,
    compact: unsafe extern "win64" fn(*mut c_void) -> i32,
    get_speaker_config: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
    set_speaker_config: unsafe extern "win64" fn(*mut c_void, u32) -> i32,
    initialize: unsafe extern "win64" fn(*mut c_void, *const Guid) -> i32,
    verify_certification: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
}

static SOUND_TABLE: SoundTable = SoundTable {
    query: sound_query,
    add_ref: add_ref::<Arc<Sound>>,
    release: release::<Arc<Sound>>,
    create_sound_buffer: sound_create_sound_buffer,
    get_caps: sound_get_caps,
    duplicate_sound_buffer: sound_duplicate_sound_buffer,
    set_cooperative_level: sound_set_cooperative_level,
    compact: sound_compact,
    get_speaker_config: sound_get_speaker_config,
    set_speaker_config: sound_set_speaker_config,
    initialize: sound_initialize,
    verify_certification: sound_verify_certification,
};

unsafe extern "win64" fn sound_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    query::<Arc<Sound>>(this, iid, out, &[IID_IDIRECT_SOUND, IID_IDIRECT_SOUND8])
}

unsafe extern "win64" fn sound_initialize(this: *mut c_void, device: *const Guid) -> i32 {
    let sound = data::<Arc<Sound>>(this);
    if sound.device.get().is_some() {
        return DSERR_ALREADYINITIALIZED;
    }
    if let Some(DSDEVID_DEFAULT_CAPTURE | DSDEVID_DEFAULT_VOICE_CAPTURE) = read_guid(device) {
        return DSERR_NODRIVER;
    }
    let Some(device) = playback_device(device) else {
        return DSERR_NODRIVER;
    };
    let mixer = Arc::new(Mixer {
        rate: device.rate,
        voices: Mutex::default(),
        mixed: AtomicU64::new(0),
    });
    let output = match Output::open(&device, device.rate, mixer.clone()) {
        Ok(output) => output,
        Err(status) => {
            crate::log!(
                "audio: can't open {} for DirectSound ({status})",
                device.name
            );
            return DSERR_ALLOCATED;
        }
    };
    if !output.start() {
        crate::log!("audio: can't start {} for DirectSound", device.name);
        return DSERR_ALLOCATED;
    }
    match sound.device.set(Arc::new(DsDevice {
        mixer,
        _output: output,
    })) {
        Ok(()) => DS_OK,
        Err(_) => DSERR_ALREADYINITIALIZED,
    }
}

unsafe extern "win64" fn sound_create_sound_buffer(
    this: *mut c_void,
    description: *const u8,
    out: *mut *mut c_void,
    outer: *mut c_void,
) -> i32 {
    if out.is_null() || description.is_null() {
        return DSERR_INVALIDPARAM;
    }
    *out = null_mut();
    if !outer.is_null() {
        return DSERR_NOAGGREGATION;
    }
    let sound = data::<Arc<Sound>>(this);
    let Some(device) = sound.device.get() else {
        return DSERR_UNINITIALIZED;
    };
    // DSBUFFERDESC: 24 bytes before DirectX 7, 40 after.
    let size: u32 = get(description, 0);
    if size != 24 && size != 40 {
        return DSERR_INVALIDPARAM;
    }
    let flags: u32 = get(description, 4);
    let bytes: u32 = get(description, 8);
    let format: *const u8 = get(description, 16);
    if flags & DSBCAPS_PRIMARYBUFFER != 0 {
        if bytes != 0 || !format.is_null() {
            return DSERR_INVALIDPARAM;
        }
        *out = new_com(
            &BUFFER_TABLE,
            BufferData {
                flags,
                kind: Buffer::Primary(sound.clone()),
            },
        );
        return DS_OK;
    }
    if format.is_null() || !(DSBSIZE_MIN..=DSBSIZE_MAX).contains(&bytes) {
        return DSERR_INVALIDPARAM;
    }
    let Some(format) = Format::read(format) else {
        return DSERR_BADFORMAT;
    };
    let bytes = bytes as usize / format.block * format.block;
    if bytes == 0 {
        return DSERR_INVALIDPARAM;
    }
    let flags = if flags & (DSBCAPS_LOCHARDWARE | DSBCAPS_LOCSOFTWARE) == 0 {
        flags | DSBCAPS_LOCSOFTWARE
    } else {
        flags
    };
    let voice = Voice {
        memory: Arc::new(Memory::new(bytes)),
        format,
        flags,
        state: Mutex::default(),
    };
    *out = new_secondary(device, voice);
    DS_OK
}

fn new_secondary(device: &Arc<DsDevice>, voice: Voice) -> *mut c_void {
    let flags = voice.flags;
    let voice = Arc::new(voice);
    {
        let mut voices = lock(&device.mixer.voices);
        voices.retain(|voice| voice.strong_count() > 0);
        voices.push(Arc::downgrade(&voice));
    }
    let secondary = Secondary {
        _device: device.clone(),
        voice,
    };
    new_com(
        &BUFFER_TABLE,
        BufferData {
            flags,
            kind: Buffer::Secondary(secondary),
        },
    )
}

unsafe extern "win64" fn sound_get_caps(this: *mut c_void, caps: *mut u8) -> i32 {
    if caps.is_null() || get::<u32>(caps, 0) != 96 {
        return DSERR_INVALIDPARAM;
    }
    if data::<Arc<Sound>>(this).device.get().is_none() {
        return DSERR_UNINITIALIZED;
    }
    ptr::write_bytes(caps.add(4), 0, 92);
    // Mono, stereo, 8 and 16 bits for the primary and secondary buffers, at
    // any rate, and not emulated.
    set(caps, 4, 0x0F0Fu32 | 0x10);
    set(caps, 8, DSBFREQUENCY_MIN);
    set(caps, 12, DSBFREQUENCY_MAX);
    set(caps, 16, 1u32);
    DS_OK
}

unsafe extern "win64" fn sound_duplicate_sound_buffer(
    this: *mut c_void,
    original: *mut c_void,
    out: *mut *mut c_void,
) -> i32 {
    if original.is_null() || out.is_null() {
        return DSERR_INVALIDPARAM;
    }
    *out = null_mut();
    let Some(device) = data::<Arc<Sound>>(this).device.get() else {
        return DSERR_UNINITIALIZED;
    };
    let Buffer::Secondary(original) = &data::<BufferData>(original).kind else {
        return DSERR_INVALIDCALL;
    };
    let voice = &original.voice;
    let state = *lock(&voice.state);
    let copy = Voice {
        memory: voice.memory.clone(),
        format: voice.format.clone(),
        flags: voice.flags,
        state: Mutex::new(VoiceState {
            playing: false,
            position: 0.0,
            ..state
        }),
    };
    *out = new_secondary(device, copy);
    DS_OK
}

unsafe extern "win64" fn sound_set_cooperative_level(
    this: *mut c_void,
    _window: usize,
    level: u32,
) -> i32 {
    if !(DSSCL_NORMAL..=DSSCL_WRITEPRIMARY).contains(&level) {
        return DSERR_INVALIDPARAM;
    }
    data::<Arc<Sound>>(this)
        .level
        .store(level, Ordering::Relaxed);
    DS_OK
}

unsafe extern "win64" fn sound_compact(_this: *mut c_void) -> i32 {
    DS_OK
}

unsafe extern "win64" fn sound_get_speaker_config(this: *mut c_void, config: *mut u32) -> i32 {
    if config.is_null() {
        return DSERR_INVALIDPARAM;
    }
    *config = data::<Arc<Sound>>(this).speakers.load(Ordering::Relaxed);
    DS_OK
}

unsafe extern "win64" fn sound_set_speaker_config(this: *mut c_void, config: u32) -> i32 {
    data::<Arc<Sound>>(this)
        .speakers
        .store(config, Ordering::Relaxed);
    DS_OK
}

unsafe extern "win64" fn sound_verify_certification(
    _this: *mut c_void,
    certified: *mut u32,
) -> i32 {
    if certified.is_null() {
        return DSERR_INVALIDPARAM;
    }
    // DS_CERTIFIED.
    *certified = 0;
    DS_OK
}

// Sound buffers.

struct BufferData {
    flags: u32,
    kind: Buffer,
}

enum Buffer {
    Primary(Arc<Sound>),
    Secondary(Secondary),
}

struct Secondary {
    /// Keeps the output playing while the buffer is alive.
    _device: Arc<DsDevice>,
    voice: Arc<Voice>,
}

#[repr(C)]
struct BufferTable {
    query: QueryFn,
    add_ref: RefFn,
    release: RefFn,
    get_caps: unsafe extern "win64" fn(*mut c_void, *mut u8) -> i32,
    get_current_position: unsafe extern "win64" fn(*mut c_void, *mut u32, *mut u32) -> i32,
    get_format: unsafe extern "win64" fn(*mut c_void, *mut u8, u32, *mut u32) -> i32,
    get_volume: unsafe extern "win64" fn(*mut c_void, *mut i32) -> i32,
    get_pan: unsafe extern "win64" fn(*mut c_void, *mut i32) -> i32,
    get_frequency: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
    get_status: unsafe extern "win64" fn(*mut c_void, *mut u32) -> i32,
    initialize: unsafe extern "win64" fn(*mut c_void, *mut c_void, *const u8) -> i32,
    lock: unsafe extern "win64" fn(
        *mut c_void,
        u32,
        u32,
        *mut *mut u8,
        *mut u32,
        *mut *mut u8,
        *mut u32,
        u32,
    ) -> i32,
    play: unsafe extern "win64" fn(*mut c_void, u32, u32, u32) -> i32,
    set_current_position: unsafe extern "win64" fn(*mut c_void, u32) -> i32,
    set_format: unsafe extern "win64" fn(*mut c_void, *const u8) -> i32,
    set_volume: unsafe extern "win64" fn(*mut c_void, i32) -> i32,
    set_pan: unsafe extern "win64" fn(*mut c_void, i32) -> i32,
    set_frequency: unsafe extern "win64" fn(*mut c_void, u32) -> i32,
    stop: unsafe extern "win64" fn(*mut c_void) -> i32,
    unlock: unsafe extern "win64" fn(*mut c_void, *mut u8, u32, *mut u8, u32) -> i32,
    restore: unsafe extern "win64" fn(*mut c_void) -> i32,
    set_fx: unsafe extern "win64" fn(*mut c_void, u32, *const c_void, *mut u32) -> i32,
    acquire_resources: unsafe extern "win64" fn(*mut c_void, u32, u32, *mut u32) -> i32,
    get_object_in_path: unsafe extern "win64" fn(
        *mut c_void,
        *const Guid,
        u32,
        *const Guid,
        *mut *mut c_void,
    ) -> i32,
}

static BUFFER_TABLE: BufferTable = BufferTable {
    query: buffer_query,
    add_ref: add_ref::<BufferData>,
    release: release::<BufferData>,
    get_caps: buffer_get_caps,
    get_current_position: buffer_get_current_position,
    get_format: buffer_get_format,
    get_volume: buffer_get_volume,
    get_pan: buffer_get_pan,
    get_frequency: buffer_get_frequency,
    get_status: buffer_get_status,
    initialize: buffer_initialize,
    lock: buffer_lock,
    play: buffer_play,
    set_current_position: buffer_set_current_position,
    set_format: buffer_set_format,
    set_volume: buffer_set_volume,
    set_pan: buffer_set_pan,
    set_frequency: buffer_set_frequency,
    stop: buffer_stop,
    unlock: buffer_unlock,
    restore: buffer_restore,
    set_fx: buffer_set_fx,
    acquire_resources: buffer_acquire_resources,
    get_object_in_path: buffer_get_object_in_path,
};

unsafe fn buffer<'a>(this: *mut c_void) -> &'a BufferData {
    data::<BufferData>(this)
}

unsafe extern "win64" fn buffer_query(
    this: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    match buffer(this).kind {
        Buffer::Primary(_) => query::<BufferData>(this, iid, out, &[IID_IDIRECT_SOUND_BUFFER]),
        Buffer::Secondary(_) => query::<BufferData>(
            this,
            iid,
            out,
            &[IID_IDIRECT_SOUND_BUFFER, IID_IDIRECT_SOUND_BUFFER8],
        ),
    }
}

unsafe extern "win64" fn buffer_get_caps(this: *mut c_void, caps: *mut u8) -> i32 {
    if caps.is_null() || get::<u32>(caps, 0) < 20 {
        return DSERR_INVALIDPARAM;
    }
    let buffer = buffer(this);
    let bytes = match &buffer.kind {
        Buffer::Primary(_) => PRIMARY_BYTES,
        Buffer::Secondary(secondary) => secondary.voice.memory.len as u32,
    };
    set(caps, 4, buffer.flags);
    set(caps, 8, bytes);
    set(caps, 12, 0u32);
    set(caps, 16, 0u32);
    DS_OK
}

unsafe extern "win64" fn buffer_get_current_position(
    this: *mut c_void,
    play: *mut u32,
    write: *mut u32,
) -> i32 {
    let (play_at, write_at) = match &buffer(this).kind {
        Buffer::Primary(sound) => {
            let mixed = sound
                .device
                .get()
                .map_or(0, |device| device.mixer.mixed.load(Ordering::Relaxed));
            let at = (mixed * 4 % PRIMARY_BYTES as u64) as u32;
            (at, at)
        }
        Buffer::Secondary(secondary) => {
            let voice = &secondary.voice;
            let state = lock(&voice.state);
            let block = voice.format.block;
            let at = (state.position as usize).min(voice.frames() - 1) * block;
            let write_at = if state.playing {
                let ahead = state.rate(&voice.format) as usize * WRITE_AHEAD_MS / 1000 * block;
                (at + ahead.min(voice.memory.len)) % voice.memory.len
            } else {
                at
            };
            (at as u32, write_at as u32)
        }
    };
    if !play.is_null() {
        *play = play_at;
    }
    if !write.is_null() {
        *write = write_at;
    }
    DS_OK
}

unsafe extern "win64" fn buffer_get_format(
    this: *mut c_void,
    format: *mut u8,
    size: u32,
    written: *mut u32,
) -> i32 {
    let raw = match &buffer(this).kind {
        Buffer::Primary(sound) => lock(&sound.primary).format.clone(),
        Buffer::Secondary(secondary) => secondary.voice.format.raw.clone(),
    };
    if format.is_null() {
        if written.is_null() {
            return DSERR_INVALIDPARAM;
        }
        *written = raw.len() as u32;
        return DS_OK;
    }
    if (size as usize) < raw.len() {
        return DSERR_INVALIDPARAM;
    }
    ptr::copy_nonoverlapping(raw.as_ptr(), format, raw.len());
    if !written.is_null() {
        *written = raw.len() as u32;
    }
    DS_OK
}

/// The secondary buffer's state, if it has the `control` it needs.
unsafe fn controlled<'a>(
    this: *mut c_void,
    control: u32,
) -> Result<MutexGuard<'a, VoiceState>, i32> {
    let buffer = buffer(this);
    match &buffer.kind {
        Buffer::Secondary(secondary) if buffer.flags & control != 0 => {
            Ok(lock(&secondary.voice.state))
        }
        _ => Err(DSERR_CONTROLUNAVAIL),
    }
}

unsafe extern "win64" fn buffer_get_volume(this: *mut c_void, volume: *mut i32) -> i32 {
    if volume.is_null() {
        return DSERR_INVALIDPARAM;
    }
    if let Buffer::Primary(sound) = &buffer(this).kind {
        *volume = lock(&sound.primary).volume;
        return DS_OK;
    }
    match controlled(this, DSBCAPS_CTRLVOLUME) {
        Ok(state) => {
            *volume = state.volume;
            DS_OK
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn buffer_get_pan(this: *mut c_void, pan: *mut i32) -> i32 {
    if pan.is_null() {
        return DSERR_INVALIDPARAM;
    }
    if let Buffer::Primary(sound) = &buffer(this).kind {
        *pan = lock(&sound.primary).pan;
        return DS_OK;
    }
    match controlled(this, DSBCAPS_CTRLPAN) {
        Ok(state) => {
            *pan = state.pan;
            DS_OK
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn buffer_get_frequency(this: *mut c_void, frequency: *mut u32) -> i32 {
    if frequency.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let Buffer::Secondary(secondary) = &buffer(this).kind else {
        return DSERR_CONTROLUNAVAIL;
    };
    match controlled(this, DSBCAPS_CTRLFREQUENCY) {
        Ok(state) => {
            *frequency = state.rate(&secondary.voice.format);
            DS_OK
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn buffer_get_status(this: *mut c_void, status: *mut u32) -> i32 {
    if status.is_null() {
        return DSERR_INVALIDPARAM;
    }
    *status = match &buffer(this).kind {
        Buffer::Primary(sound) => {
            if lock(&sound.primary).playing {
                DSBSTATUS_PLAYING | DSBSTATUS_LOOPING
            } else {
                0
            }
        }
        Buffer::Secondary(secondary) => {
            let state = lock(&secondary.voice.state);
            match (state.playing, state.looping) {
                (false, _) => 0,
                (true, false) => DSBSTATUS_PLAYING,
                (true, true) => DSBSTATUS_PLAYING | DSBSTATUS_LOOPING,
            }
        }
    };
    DS_OK
}

unsafe extern "win64" fn buffer_initialize(
    _this: *mut c_void,
    _sound: *mut c_void,
    _description: *const u8,
) -> i32 {
    DSERR_ALREADYINITIALIZED
}

unsafe extern "win64" fn buffer_lock(
    this: *mut c_void,
    offset: u32,
    bytes: u32,
    first: *mut *mut u8,
    first_bytes: *mut u32,
    second: *mut *mut u8,
    second_bytes: *mut u32,
    flags: u32,
) -> i32 {
    if first.is_null() || first_bytes.is_null() {
        return DSERR_INVALIDPARAM;
    }
    let secondary = match &buffer(this).kind {
        Buffer::Secondary(secondary) => secondary,
        Buffer::Primary(sound) if sound.level.load(Ordering::Relaxed) < DSSCL_WRITEPRIMARY => {
            return DSERR_PRIORITYLEVELNEEDED;
        }
        // We mix the primary buffer ourselves.
        Buffer::Primary(_) => return DSERR_INVALIDCALL,
    };
    let memory = &secondary.voice.memory;
    let length = memory.len;
    let mut offset = offset as usize;
    if flags & DSBLOCK_FROMWRITECURSOR != 0 {
        let mut write = 0;
        buffer_get_current_position(this, null_mut(), &mut write);
        offset = write as usize;
    }
    let bytes = if flags & DSBLOCK_ENTIREBUFFER != 0 {
        length
    } else {
        bytes as usize
    };
    if offset >= length || bytes == 0 || bytes > length {
        return DSERR_INVALIDPARAM;
    }
    let first_length = bytes.min(length - offset);
    *first = memory.staging.add(offset);
    *first_bytes = first_length as u32;
    if !second.is_null() {
        *second = if bytes > first_length {
            memory.staging
        } else {
            null_mut()
        };
    }
    if !second_bytes.is_null() {
        *second_bytes = (bytes - first_length) as u32;
    }
    DS_OK
}

unsafe extern "win64" fn buffer_play(
    this: *mut c_void,
    _reserved: u32,
    _priority: u32,
    flags: u32,
) -> i32 {
    match &buffer(this).kind {
        Buffer::Primary(sound) => {
            if flags & DSBPLAY_LOOPING == 0 {
                return DSERR_INVALIDPARAM;
            }
            lock(&sound.primary).playing = true;
        }
        Buffer::Secondary(secondary) => {
            let mut state = lock(&secondary.voice.state);
            state.playing = true;
            state.looping = flags & DSBPLAY_LOOPING != 0;
        }
    }
    DS_OK
}

unsafe extern "win64" fn buffer_set_current_position(this: *mut c_void, position: u32) -> i32 {
    let Buffer::Secondary(secondary) = &buffer(this).kind else {
        return DSERR_INVALIDCALL;
    };
    let voice = &secondary.voice;
    if position as usize >= voice.memory.len {
        return DSERR_INVALIDPARAM;
    }
    lock(&voice.state).position = (position as usize / voice.format.block) as f64;
    DS_OK
}

unsafe extern "win64" fn buffer_set_format(this: *mut c_void, format: *const u8) -> i32 {
    let Buffer::Primary(sound) = &buffer(this).kind else {
        return DSERR_INVALIDCALL;
    };
    if sound.level.load(Ordering::Relaxed) < DSSCL_PRIORITY {
        return DSERR_PRIORITYLEVELNEEDED;
    }
    // We always mix at the device's rate, so this is just remembered.
    match Format::read(format) {
        Some(format) => {
            lock(&sound.primary).format = format.raw;
            DS_OK
        }
        None if format.is_null() => DSERR_INVALIDPARAM,
        None => DSERR_BADFORMAT,
    }
}

unsafe extern "win64" fn buffer_set_volume(this: *mut c_void, volume: i32) -> i32 {
    if !(DSBVOLUME_MIN..=0).contains(&volume) {
        return DSERR_INVALIDPARAM;
    }
    if let Buffer::Primary(sound) = &buffer(this).kind {
        lock(&sound.primary).volume = volume;
        return DS_OK;
    }
    match controlled(this, DSBCAPS_CTRLVOLUME) {
        Ok(mut state) => {
            state.volume = volume;
            DS_OK
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn buffer_set_pan(this: *mut c_void, pan: i32) -> i32 {
    if !(-DSBPAN_RIGHT..=DSBPAN_RIGHT).contains(&pan) {
        return DSERR_INVALIDPARAM;
    }
    if let Buffer::Primary(sound) = &buffer(this).kind {
        lock(&sound.primary).pan = pan;
        return DS_OK;
    }
    match controlled(this, DSBCAPS_CTRLPAN) {
        Ok(mut state) => {
            state.pan = pan;
            DS_OK
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn buffer_set_frequency(this: *mut c_void, frequency: u32) -> i32 {
    if frequency != 0 && !(DSBFREQUENCY_MIN..=DSBFREQUENCY_MAX).contains(&frequency) {
        return DSERR_INVALIDPARAM;
    }
    match controlled(this, DSBCAPS_CTRLFREQUENCY) {
        Ok(mut state) => {
            state.frequency = frequency;
            DS_OK
        }
        Err(error) => error,
    }
}

unsafe extern "win64" fn buffer_stop(this: *mut c_void) -> i32 {
    match &buffer(this).kind {
        Buffer::Primary(sound) => lock(&sound.primary).playing = false,
        Buffer::Secondary(secondary) => lock(&secondary.voice.state).playing = false,
    }
    DS_OK
}

/// Plays what the game wrote where `Lock` pointed it.
unsafe extern "win64" fn buffer_unlock(
    this: *mut c_void,
    first: *mut u8,
    first_bytes: u32,
    second: *mut u8,
    second_bytes: u32,
) -> i32 {
    let memory = match &buffer(this).kind {
        Buffer::Secondary(secondary) => &secondary.voice.memory,
        Buffer::Primary(_) => return DSERR_INVALIDCALL,
    };
    if first.is_null()
        || !memory.publish(first, first_bytes as usize)
        || !memory.publish(second, second_bytes as usize)
    {
        return DSERR_INVALIDPARAM;
    }
    DS_OK
}

unsafe extern "win64" fn buffer_restore(_this: *mut c_void) -> i32 {
    DS_OK
}

unsafe extern "win64" fn buffer_set_fx(
    _this: *mut c_void,
    _count: u32,
    _effects: *const c_void,
    _results: *mut u32,
) -> i32 {
    DSERR_CONTROLUNAVAIL
}

unsafe extern "win64" fn buffer_acquire_resources(
    _this: *mut c_void,
    _flags: u32,
    _count: u32,
    _results: *mut u32,
) -> i32 {
    DS_OK
}

unsafe extern "win64" fn buffer_get_object_in_path(
    _this: *mut c_void,
    _object: *const Guid,
    _index: u32,
    _iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    DSERR_CONTROLUNAVAIL
}

// ---------------------------------------------------------------------------
// winmm: waveOut, waveIn and timers
// ---------------------------------------------------------------------------

const MMSYSERR_NOERROR: u32 = 0;
const MMSYSERR_BADDEVICEID: u32 = 2;
const MMSYSERR_ALLOCATED: u32 = 4;
const MMSYSERR_INVALHANDLE: u32 = 5;
const MMSYSERR_INVALFLAG: u32 = 10;
const MMSYSERR_INVALPARAM: u32 = 11;
const WAVERR_BADFORMAT: u32 = 32;
const WAVERR_STILLPLAYING: u32 = 33;
const WAVERR_UNPREPARED: u32 = 34;

const WAVE_MAPPER: u32 = u32::MAX;
const WAVE_FORMAT_QUERY: u32 = 1;
const CALLBACK_TYPEMASK: u32 = 0x7_0000;
const CALLBACK_NULL: u32 = 0;
const CALLBACK_WINDOW: u32 = 0x1_0000;
const CALLBACK_THREAD: u32 = 0x2_0000;
const CALLBACK_FUNCTION: u32 = 0x3_0000;
const CALLBACK_EVENT: u32 = 0x5_0000;

const WOM_OPEN: u32 = 0x3BB;
const WOM_CLOSE: u32 = 0x3BC;
const WOM_DONE: u32 = 0x3BD;

// WAVEHDR, 48 bytes.
const WAVEHDR_SIZE: u32 = 48;
const HEADER_DATA: usize = 0;
const HEADER_LENGTH: usize = 8;
const HEADER_FLAGS: usize = 24;
const WHDR_DONE: u32 = 1;
const WHDR_PREPARED: u32 = 2;
const WHDR_INQUEUE: u32 = 0x10;

const TIME_MS: u32 = 1;
const TIME_SAMPLES: u32 = 2;
const TIME_BYTES: u32 = 4;

#[derive(Clone, Copy)]
enum Callback {
    Null,
    Function { function: usize, instance: usize },
    Event(usize),
    Window(usize),
    Thread(u32),
}

/// An open waveOut device.
struct WaveOut {
    handle: usize,
    device: Device,
    format: Format,
    callback: Callback,
    state: Mutex<WaveState>,
}

struct WaveState {
    /// Headers waiting to play, the first one playing.
    queue: VecDeque<usize>,
    /// Bytes of the first header already played.
    offset: usize,
    paused: bool,
    /// Bytes played since the start or the last reset.
    played: u64,
    /// Left volume in the low 16 bits, right in the high.
    volume: u32,
    /// Headers that finished, for our Windows thread to give back. It has
    /// room for every queued header, so CoreAudio's thread never grows it.
    done: VecDeque<usize>,
    /// Set by waveOutClose, after which nothing more can be queued.
    closed: bool,
}

struct WaveEntry {
    wave: Arc<WaveOut>,
    _output: Output,
}

static WAVE_OUTS: Mutex<Option<HashMap<usize, WaveEntry>>> = Mutex::new(None);
static NEXT_WAVE: AtomicUsize = AtomicUsize::new(0x10_000);

fn wave_out(handle: usize) -> Option<Arc<WaveOut>> {
    lock(&WAVE_OUTS)
        .as_ref()?
        .get(&handle)
        .map(|entry| entry.wave.clone())
}

impl WaveOut {
    /// Tells the game about `message`, now on this thread if it's a function.
    fn send(&self, message: u32, parameter: usize) {
        match self.callback {
            Callback::Function { .. } => self.tell(message, parameter),
            _ => self.post(message, parameter),
        }
    }

    /// Tells the game about `message` soon, from our Windows thread.
    fn post(&self, message: u32, parameter: usize) {
        if matches!(self.callback, Callback::Null) {
            return;
        }
        let (callback, handle) = (self.callback, self.handle);
        on_windows_thread(Box::new(move || tell(callback, handle, message, parameter)));
    }

    /// Tells the game about `message` on this thread.
    fn tell(&self, message: u32, parameter: usize) {
        tell(self.callback, self.handle, message, parameter);
    }

    /// Gives back the headers that finished, in order, on this thread.
    fn give_back(&self, tell_now: bool) {
        let done: Vec<usize> = lock(&self.state).done.drain(..).collect();
        for header in done {
            if tell_now {
                self.tell(WOM_DONE, header);
            } else {
                self.send(WOM_DONE, header);
            }
        }
    }
}

impl Notify for WaveOut {
    fn notify(&self) {
        self.give_back(true);
    }
}

fn tell(callback: Callback, handle: usize, message: u32, parameter: usize) {
    match callback {
        Callback::Null => {}
        Callback::Function { function, instance } => unsafe {
            call_wave_function(function, handle, message, instance, parameter);
        },
        Callback::Event(event) => set_event(event),
        Callback::Window(window) => post_message(window, message, handle, parameter),
        Callback::Thread(thread) => post_thread_message(thread, message, handle, parameter),
    }
}

unsafe fn call_wave_function(
    function: usize,
    handle: usize,
    message: u32,
    instance: usize,
    parameter: usize,
) {
    let function: unsafe extern "win64" fn(usize, u32, usize, usize, usize) =
        std::mem::transmute(function);
    function(handle, message, instance, parameter, 0);
}

unsafe fn finish_header(header: usize) {
    let header = header as *mut u8;
    let flags: u32 = get(header, HEADER_FLAGS);
    set(header, HEADER_FLAGS, (flags & !WHDR_INQUEUE) | WHDR_DONE);
}

impl Source for WaveOut {
    fn render(&self, out: &mut [f32]) {
        let finished = {
            // A game thread is queueing or resetting: this time, play nothing.
            let Some(mut state) = try_lock(&self.state) else {
                return;
            };
            if state.paused {
                return;
            }
            let mut finished = false;
            let block = self.format.block;
            let to_left = (state.volume & 0xFFFF) as f32 / 65535.0;
            let to_right = (state.volume >> 16) as f32 / 65535.0;
            let mut pairs = out.as_chunks_mut::<2>().0.iter_mut();
            while let Some(&header) = state.queue.front() {
                let (data, length) = unsafe {
                    let header = header as *const u8;
                    let length: u32 = get(header, HEADER_LENGTH);
                    (
                        get::<*const u8>(header, HEADER_DATA),
                        length as usize / block * block,
                    )
                };
                if state.offset >= length || data.is_null() {
                    state.queue.pop_front();
                    state.offset = 0;
                    unsafe { finish_header(header) };
                    state.done.push_back(header);
                    finished = true;
                    continue;
                }
                let Some(pair) = pairs.next() else { break };
                let (left, right) = unsafe { self.format.stereo(data.add(state.offset)) };
                pair[0] = left * to_left;
                pair[1] = right * to_right;
                state.offset += block;
                state.played += block as u64;
            }
            finished
        };
        if finished {
            wake_jobs();
        }
    }
}

/// The device for a waveOut device ID, which may be `WAVE_MAPPER`, or for a
/// waveOut handle.
fn wave_device(id: usize) -> Option<Device> {
    if let Some(wave) = wave_out(id) {
        return Some(wave.device.clone());
    }
    let index = if id == WAVE_MAPPER as usize || id == usize::MAX {
        0
    } else {
        id
    };
    output_devices().into_iter().nth(index)
}

unsafe extern "win64" fn waveOutGetNumDevs() -> u32 {
    output_devices().len() as u32
}

/// Fills in WAVEOUTCAPSW or WAVEOUTCAPSA, whose name is `name`'s bytes.
unsafe fn wave_out_caps(
    id: usize,
    caps: *mut u8,
    size: u32,
    name: impl FnOnce(&Device) -> Vec<u8>,
) -> u32 {
    if caps.is_null() {
        return MMSYSERR_INVALPARAM;
    }
    let Some(device) = wave_device(id) else {
        return MMSYSERR_BADDEVICEID;
    };
    let name = name(&device);
    let at = 8 + name.len();
    let mut full = vec![0u8; at + 12];
    let p = full.as_mut_ptr();
    // Microsoft's driver, version 1.0.
    set(p, 0, 1u16);
    set(p, 2, 2u16);
    set(p, 4, 0x0100u32);
    ptr::copy_nonoverlapping(name.as_ptr(), p.add(8), name.len());
    // Every standard format, two channels, and volume control for each.
    set(p, at, 0x000F_FFFFu32);
    set(p, at + 4, 2u16);
    set(p, at + 8, 0x4u32 | 0x8 | 0x20);
    let length = full.len().min(size as usize);
    ptr::copy_nonoverlapping(full.as_ptr(), caps, length);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutGetDevCapsW(id: usize, caps: *mut u8, size: u32) -> u32 {
    wave_out_caps(id, caps, size, |device| {
        let mut name: Vec<u16> = device.name.encode_utf16().take(31).collect();
        name.resize(32, 0);
        name.iter().flat_map(|unit| unit.to_le_bytes()).collect()
    })
}

unsafe extern "win64" fn waveOutGetDevCapsA(id: usize, caps: *mut u8, size: u32) -> u32 {
    wave_out_caps(id, caps, size, |device| {
        let mut name = ansi(&device.name);
        name.truncate(31);
        name.resize(32, 0);
        name
    })
}

unsafe extern "win64" fn waveOutOpen(
    out: *mut usize,
    id: u32,
    format: *const u8,
    callback: usize,
    instance: usize,
    flags: u32,
) -> u32 {
    let Some(device) =
        output_devices()
            .into_iter()
            .nth(if id == WAVE_MAPPER { 0 } else { id as usize })
    else {
        return MMSYSERR_BADDEVICEID;
    };
    let Some(format) = Format::read(format) else {
        return WAVERR_BADFORMAT;
    };
    if flags & WAVE_FORMAT_QUERY != 0 {
        return MMSYSERR_NOERROR;
    }
    if out.is_null() {
        return MMSYSERR_INVALPARAM;
    }
    let callback = match flags & CALLBACK_TYPEMASK {
        _ if callback == 0 => Callback::Null,
        CALLBACK_NULL => Callback::Null,
        CALLBACK_FUNCTION => Callback::Function {
            function: callback,
            instance,
        },
        CALLBACK_EVENT => Callback::Event(callback),
        CALLBACK_WINDOW => Callback::Window(callback),
        CALLBACK_THREAD => Callback::Thread(callback as u32),
        _ => return MMSYSERR_INVALFLAG,
    };
    let handle = NEXT_WAVE.fetch_add(4, Ordering::Relaxed);
    let wave = Arc::new(WaveOut {
        handle,
        format,
        callback,
        state: Mutex::new(WaveState {
            queue: VecDeque::new(),
            offset: 0,
            paused: false,
            played: 0,
            volume: u32::MAX,
            done: VecDeque::new(),
            closed: false,
        }),
        device: device.clone(),
    });
    let output = match Output::open(&device, wave.format.rate, wave.clone()) {
        Ok(output) => output,
        Err(status) => {
            crate::log!("audio: can't open {} for waveOut ({status})", device.name);
            return MMSYSERR_ALLOCATED;
        }
    };
    if !output.start() {
        crate::log!("audio: can't start {} for waveOut", device.name);
        return MMSYSERR_ALLOCATED;
    }
    let weak: Weak<WaveOut> = Arc::downgrade(&wave);
    watch(weak);
    lock(&WAVE_OUTS).get_or_insert_with(HashMap::new).insert(
        handle,
        WaveEntry {
            wave: wave.clone(),
            _output: output,
        },
    );
    *out = handle;
    wave.send(WOM_OPEN, 0);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutClose(handle: usize) -> u32 {
    let entry = {
        let mut waves = lock(&WAVE_OUTS);
        let Some(waves) = waves.as_mut() else {
            return MMSYSERR_INVALHANDLE;
        };
        let Some(entry) = waves.get(&handle) else {
            return MMSYSERR_INVALHANDLE;
        };
        {
            // waveOutWrite checks this under the same lock, so nothing can
            // be queued after the queue is found empty.
            let mut state = lock(&entry.wave.state);
            if !state.queue.is_empty() {
                return WAVERR_STILLPLAYING;
            }
            state.closed = true;
        }
        waves.remove(&handle)
    };
    if let Some(entry) = entry {
        let wave = entry.wave.clone();
        // Stops the output before the game hears it's closed, and gives
        // back the last headers first.
        drop(entry);
        wave.give_back(false);
        wave.send(WOM_CLOSE, 0);
    }
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutPrepareHeader(handle: usize, header: *mut u8, size: u32) -> u32 {
    if wave_out(handle).is_none() {
        return MMSYSERR_INVALHANDLE;
    }
    if header.is_null() || size < WAVEHDR_SIZE {
        return MMSYSERR_INVALPARAM;
    }
    let flags: u32 = get(header, HEADER_FLAGS);
    if flags & WHDR_INQUEUE != 0 {
        return WAVERR_STILLPLAYING;
    }
    set(header, HEADER_FLAGS, flags | WHDR_PREPARED);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutUnprepareHeader(handle: usize, header: *mut u8, size: u32) -> u32 {
    if wave_out(handle).is_none() {
        return MMSYSERR_INVALHANDLE;
    }
    if header.is_null() || size < WAVEHDR_SIZE {
        return MMSYSERR_INVALPARAM;
    }
    let flags: u32 = get(header, HEADER_FLAGS);
    if flags & WHDR_INQUEUE != 0 {
        return WAVERR_STILLPLAYING;
    }
    set(header, HEADER_FLAGS, flags & !WHDR_PREPARED);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutWrite(handle: usize, header: *mut u8, size: u32) -> u32 {
    let Some(wave) = wave_out(handle) else {
        return MMSYSERR_INVALHANDLE;
    };
    if header.is_null() || size < WAVEHDR_SIZE {
        return MMSYSERR_INVALPARAM;
    }
    let mut state = lock(&wave.state);
    if state.closed {
        return MMSYSERR_INVALHANDLE;
    }
    let flags: u32 = get(header, HEADER_FLAGS);
    if flags & WHDR_PREPARED == 0 {
        return WAVERR_UNPREPARED;
    }
    if flags & WHDR_INQUEUE != 0 {
        return WAVERR_STILLPLAYING;
    }
    set(header, HEADER_FLAGS, (flags & !WHDR_DONE) | WHDR_INQUEUE);
    state.queue.push_back(header as usize);
    let queued = state.queue.len();
    state.done.reserve(queued);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutPause(handle: usize) -> u32 {
    let Some(wave) = wave_out(handle) else {
        return MMSYSERR_INVALHANDLE;
    };
    lock(&wave.state).paused = true;
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutRestart(handle: usize) -> u32 {
    let Some(wave) = wave_out(handle) else {
        return MMSYSERR_INVALHANDLE;
    };
    lock(&wave.state).paused = false;
    MMSYSERR_NOERROR
}

/// Stops playing, gives back every header and starts the position again.
unsafe extern "win64" fn waveOutReset(handle: usize) -> u32 {
    let Some(wave) = wave_out(handle) else {
        return MMSYSERR_INVALHANDLE;
    };
    {
        // They go back after any that finished before, in order.
        let mut state = lock(&wave.state);
        state.offset = 0;
        state.played = 0;
        state.paused = false;
        while let Some(header) = state.queue.pop_front() {
            finish_header(header);
            state.done.push_back(header);
        }
    }
    wake_jobs();
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutGetPosition(handle: usize, time: *mut u8, size: u32) -> u32 {
    let Some(wave) = wave_out(handle) else {
        return MMSYSERR_INVALHANDLE;
    };
    if time.is_null() || size < 8 {
        return MMSYSERR_INVALPARAM;
    }
    let bytes = lock(&wave.state).played;
    let frames = bytes / wave.format.block as u64;
    match get::<u32>(time, 0) {
        TIME_MS => set(time, 4, (frames * 1000 / wave.format.rate as u64) as u32),
        TIME_SAMPLES => set(time, 4, frames as u32),
        _ => {
            set(time, 0, TIME_BYTES);
            set(time, 4, bytes as u32);
        }
    }
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutSetVolume(handle: usize, volume: u32) -> u32 {
    match wave_out(handle) {
        Some(wave) => lock(&wave.state).volume = volume,
        // A device ID: there's nothing to change but the Mac's own volume.
        None if wave_device(handle).is_some() => {}
        None => return MMSYSERR_INVALHANDLE,
    }
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn waveOutGetVolume(handle: usize, volume: *mut u32) -> u32 {
    if volume.is_null() {
        return MMSYSERR_INVALPARAM;
    }
    *volume = match wave_out(handle) {
        Some(wave) => lock(&wave.state).volume,
        None if wave_device(handle).is_some() => u32::MAX,
        None => return MMSYSERR_INVALHANDLE,
    };
    MMSYSERR_NOERROR
}

// There's nothing to record from: the game never records.

unsafe extern "win64" fn waveInGetNumDevs() -> u32 {
    0
}

unsafe extern "win64" fn waveInGetDevCapsW(_id: usize, _caps: *mut u8, _size: u32) -> u32 {
    MMSYSERR_BADDEVICEID
}

unsafe extern "win64" fn waveInGetDevCapsA(_id: usize, _caps: *mut u8, _size: u32) -> u32 {
    MMSYSERR_BADDEVICEID
}

unsafe extern "win64" fn waveInOpen(
    out: *mut usize,
    _id: u32,
    _format: *const u8,
    _callback: usize,
    _instance: usize,
    _flags: u32,
) -> u32 {
    if !out.is_null() {
        *out = 0;
    }
    MMSYSERR_BADDEVICEID
}

unsafe extern "win64" fn waveInClose(_handle: usize) -> u32 {
    MMSYSERR_INVALHANDLE
}

unsafe extern "win64" fn waveInPrepareHeader(_handle: usize, _header: *mut u8, _size: u32) -> u32 {
    MMSYSERR_INVALHANDLE
}

unsafe extern "win64" fn waveInUnprepareHeader(
    _handle: usize,
    _header: *mut u8,
    _size: u32,
) -> u32 {
    MMSYSERR_INVALHANDLE
}

unsafe extern "win64" fn waveInAddBuffer(_handle: usize, _header: *mut u8, _size: u32) -> u32 {
    MMSYSERR_INVALHANDLE
}

unsafe extern "win64" fn waveInStart(_handle: usize) -> u32 {
    MMSYSERR_INVALHANDLE
}

unsafe extern "win64" fn waveInStop(_handle: usize) -> u32 {
    MMSYSERR_INVALHANDLE
}

unsafe extern "win64" fn waveInReset(_handle: usize) -> u32 {
    MMSYSERR_INVALHANDLE
}

// ---------------------------------------------------------------------------
// msacm32: converting PCM and decoding ADPCM
// ---------------------------------------------------------------------------

const ACMERR_NOTPOSSIBLE: u32 = 512;
const ACMERR_UNPREPARED: u32 = 514;
const ACM_STREAMOPENF_QUERY: u32 = 1;
const ACM_STREAMSIZEF_DESTINATION: u32 = 1;
const ACM_FORMATSUGGESTF_WFORMATTAG: u32 = 0x1_0000;
const ACM_FORMATSUGGESTF_NCHANNELS: u32 = 0x2_0000;
const ACM_FORMATSUGGESTF_NSAMPLESPERSEC: u32 = 0x4_0000;
const ACM_FORMATSUGGESTF_WBITSPERSAMPLE: u32 = 0x8_0000;
const STATUS_DONE: u32 = 0x1_0000;
const STATUS_PREPARED: u32 = 0x2_0000;
/// The bytes of ACMSTREAMHEADER we use.
const ACM_HEADER_SIZE: u32 = 64;

/// IMA ADPCM step sizes.
const IMA_STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const IMA_INDEX_CHANGE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
/// Microsoft ADPCM's step size changes.
const MS_ADAPTATION: [i32; 16] = [
    230, 230, 230, 230, 307, 409, 512, 614, 768, 614, 512, 409, 307, 230, 230, 230,
];
/// Microsoft ADPCM's usual predictor coefficients.
const MS_COEFFICIENTS: [(i32, i32); 7] = [
    (256, 0),
    (512, -256),
    (0, 0),
    (192, 64),
    (240, 0),
    (460, -208),
    (392, -232),
];

/// ADPCM blocks: each one has `samples` frames in `block` bytes.
#[derive(Clone, Debug)]
struct Adpcm {
    channels: usize,
    block: usize,
    samples: usize,
}

#[derive(Clone, Debug)]
enum Codec {
    Pcm(Format),
    Ima(Adpcm),
    Microsoft(Adpcm, Vec<(i32, i32)>),
}

/// An open ACM stream.
#[derive(Clone, Debug)]
struct AcmStream {
    codec: Codec,
    target: Format,
}

static ACM_STREAMS: Mutex<Option<HashMap<usize, AcmStream>>> = Mutex::new(None);
static NEXT_ACM: AtomicUsize = AtomicUsize::new(0x20_000);

fn acm_stream(handle: usize) -> Option<AcmStream> {
    lock(&ACM_STREAMS).as_ref()?.get(&handle).cloned()
}

/// Reads an ADPCM format. Its blocks start with `header_bytes` for each
/// channel, which hold `extra` frames, then two frames a byte.
unsafe fn adpcm(
    format: *const u8,
    header: WaveHeader,
    header_bytes: usize,
    extra: usize,
) -> Option<Adpcm> {
    let channels = header.channels as usize;
    let block = header.block as usize;
    if !(1..=2).contains(&channels) || header.bits != 4 || block <= header_bytes * channels {
        return None;
    }
    let samples = (block - header_bytes * channels) * 2 / channels + extra;
    let declared = if header.extra >= 2 {
        get::<u16>(format, 18) as usize
    } else {
        0
    };
    let samples = if declared > 0 {
        declared.min(samples)
    } else {
        samples
    };
    (samples >= extra).then_some(Adpcm {
        channels,
        block,
        samples,
    })
}

impl AcmStream {
    unsafe fn new(source: *const u8, target: *const u8) -> Option<AcmStream> {
        if source.is_null() {
            return None;
        }
        let target = Format::read(target)?;
        let header = wave_header(source);
        let codec = match header.tag {
            WAVE_FORMAT_IMA_ADPCM => Codec::Ima(adpcm(source, header, 4, 1)?),
            WAVE_FORMAT_ADPCM => {
                let blocks = adpcm(source, header, 7, 2)?;
                let count = if header.extra >= 4 {
                    get::<u16>(source, 20) as usize
                } else {
                    0
                };
                let coefficients = if count > 0 && header.extra as usize >= 4 + count * 4 {
                    (0..count)
                        .map(|index| {
                            let at = 22 + index * 4;
                            (
                                get::<i16>(source, at) as i32,
                                get::<i16>(source, at + 2) as i32,
                            )
                        })
                        .collect()
                } else {
                    MS_COEFFICIENTS.to_vec()
                };
                Codec::Microsoft(blocks, coefficients)
            }
            _ => Codec::Pcm(Format::read(source)?),
        };
        let possible = match &codec {
            Codec::Pcm(from) => {
                from.rate == target.rate
                    && (from.channels == target.channels
                        || (from.channels <= 2 && target.channels <= 2))
            }
            Codec::Ima(blocks) | Codec::Microsoft(blocks, _) => {
                header.rate == target.rate
                    && blocks.channels == target.channels
                    && target.sample == Sample::I16
            }
        };
        possible.then_some(AcmStream { codec, target })
    }

    /// The bytes and frames in each unit of the source.
    fn unit(&self) -> (usize, usize) {
        match &self.codec {
            Codec::Pcm(from) => (from.block, 1),
            Codec::Ima(blocks) | Codec::Microsoft(blocks, _) => (blocks.block, blocks.samples),
        }
    }

    fn target_size(&self, source: usize) -> usize {
        let (bytes, frames) = self.unit();
        let units = if frames == 1 {
            source / bytes
        } else {
            source.div_ceil(bytes)
        };
        units * frames * self.target.block
    }

    fn source_size(&self, target: usize) -> usize {
        let (bytes, frames) = self.unit();
        target / (frames * self.target.block) * bytes
    }

    /// Converts as much as fits. Returns the source and target bytes used.
    unsafe fn convert(&self, source: &[u8], target: &mut [u8]) -> (usize, usize) {
        let (unit_bytes, unit_frames) = self.unit();
        let out_bytes = unit_frames * self.target.block;
        let units = (source.len() / unit_bytes).min(target.len() / out_bytes);
        for unit in 0..units {
            let input = &source[unit * unit_bytes..(unit + 1) * unit_bytes];
            let output = &mut target[unit * out_bytes..(unit + 1) * out_bytes];
            match &self.codec {
                Codec::Pcm(from) => {
                    let (from_frame, to_frame) = (input.as_ptr(), output.as_mut_ptr());
                    for channel in 0..self.target.channels {
                        let value = if from.channels == self.target.channels {
                            from.sample(from_frame, channel)
                        } else if from.channels == 1 {
                            from.sample(from_frame, 0)
                        } else {
                            (from.sample(from_frame, 0) + from.sample(from_frame, 1)) / 2.0
                        };
                        put_sample(self.target.sample, to_frame, channel, value);
                    }
                }
                Codec::Ima(blocks) => write_i16(output, &decode_ima(input, blocks)),
                Codec::Microsoft(blocks, coefficients) => {
                    write_i16(output, &decode_microsoft(input, blocks, coefficients))
                }
            }
        }
        (units * unit_bytes, units * out_bytes)
    }
}

fn write_i16(output: &mut [u8], samples: &[i16]) {
    for (bytes, sample) in output.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
        bytes.copy_from_slice(&sample.to_le_bytes());
    }
}

/// Decodes one IMA ADPCM block into interleaved 16-bit samples.
fn decode_ima(block: &[u8], format: &Adpcm) -> Vec<i16> {
    let channels = format.channels;
    let mut out = vec![0i16; format.samples * channels];
    let mut states = [(0i32, 0i32); 2];
    for (channel, state) in states.iter_mut().enumerate().take(channels) {
        let header = &block[channel * 4..channel * 4 + 4];
        let sample = i16::from_le_bytes([header[0], header[1]]);
        *state = (sample as i32, (header[2] as i32).clamp(0, 88));
        out[channel] = sample;
    }
    // Then 4 bytes (8 samples) for each channel in turn, low nibble first.
    for (group, chunk) in block[channels * 4..].chunks_exact(4 * channels).enumerate() {
        for channel in 0..channels {
            let (sample, index) = &mut states[channel];
            for (byte_index, &byte) in chunk[channel * 4..channel * 4 + 4].iter().enumerate() {
                for (half, nibble) in [byte & 0xF, byte >> 4].into_iter().enumerate() {
                    let frame = 1 + group * 8 + byte_index * 2 + half;
                    let step = IMA_STEPS[*index as usize];
                    let mut difference = step >> 3;
                    if nibble & 4 != 0 {
                        difference += step;
                    }
                    if nibble & 2 != 0 {
                        difference += step >> 1;
                    }
                    if nibble & 1 != 0 {
                        difference += step >> 2;
                    }
                    *sample = if nibble & 8 != 0 {
                        *sample - difference
                    } else {
                        *sample + difference
                    };
                    *sample = (*sample).clamp(-32768, 32767);
                    *index = (*index + IMA_INDEX_CHANGE[nibble as usize]).clamp(0, 88);
                    if frame < format.samples {
                        out[frame * channels + channel] = *sample as i16;
                    }
                }
            }
        }
    }
    out
}

/// Decodes one Microsoft ADPCM block into interleaved 16-bit samples.
fn decode_microsoft(block: &[u8], format: &Adpcm, coefficients: &[(i32, i32)]) -> Vec<i16> {
    let channels = format.channels;
    let mut out = vec![0i16; format.samples * channels];
    let word = |at: usize| i16::from_le_bytes([block[at], block[at + 1]]) as i32;
    // Each channel's predictor, step size, newest sample and the one before.
    let mut states: Vec<(i32, i32, i32, i32, i32)> = (0..channels)
        .map(|channel| {
            let (first, second) = coefficients
                .get(block[channel] as usize)
                .copied()
                .unwrap_or((0, 0));
            let delta = word(channels + channel * 2);
            let newest = word(channels * 3 + channel * 2);
            let older = word(channels * 5 + channel * 2);
            out[channel] = older as i16;
            out[channels + channel] = newest as i16;
            (first, second, delta, newest, older)
        })
        .collect();
    // Then a nibble for each sample, high one first, the channels in turn.
    let nibbles = block[channels * 7..]
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0xF]);
    for (index, nibble) in nibbles.enumerate().take((format.samples - 2) * channels) {
        let channel = index % channels;
        let (first, second, delta, newest, older) = &mut states[channel];
        let predicted = (*newest * *first + *older * *second) / 256;
        let signed = if nibble & 8 != 0 {
            nibble as i32 - 16
        } else {
            nibble as i32
        };
        let sample = (predicted + signed * *delta).clamp(-32768, 32767);
        *older = *newest;
        *newest = sample;
        *delta = (MS_ADAPTATION[nibble as usize] * *delta / 256).max(16);
        out[(2 + index / channels) * channels + channel] = sample as i16;
    }
    out
}

unsafe extern "win64" fn acmFormatSuggest(
    _driver: usize,
    source: *const u8,
    target: *mut u8,
    size: u32,
    flags: u32,
) -> u32 {
    if source.is_null() || target.is_null() {
        return MMSYSERR_INVALPARAM;
    }
    let header = wave_header(source);
    let mut channels = header.channels;
    let mut rate = header.rate;
    let mut bits = if header.tag == WAVE_FORMAT_PCM {
        header.bits
    } else {
        16
    };
    if flags & ACM_FORMATSUGGESTF_WFORMATTAG != 0 && get::<u16>(target, 0) != WAVE_FORMAT_PCM {
        return ACMERR_NOTPOSSIBLE;
    }
    if flags & ACM_FORMATSUGGESTF_NCHANNELS != 0 {
        channels = get(target, 2);
    }
    if flags & ACM_FORMATSUGGESTF_NSAMPLESPERSEC != 0 {
        rate = get(target, 4);
    }
    if flags & ACM_FORMATSUGGESTF_WBITSPERSAMPLE != 0 {
        bits = get(target, 14);
    }
    let suggestion = pcm_format(rate, channels, bits);
    if AcmStream::new(source, suggestion.as_ptr()).is_none() {
        return ACMERR_NOTPOSSIBLE;
    }
    let length = match size {
        18.. => 18,
        16..18 => 16,
        _ => return MMSYSERR_INVALPARAM,
    };
    ptr::copy_nonoverlapping(suggestion.as_ptr(), target, length);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn acmStreamOpen(
    out: *mut usize,
    _driver: usize,
    source: *const u8,
    target: *const u8,
    filter: *const u8,
    _callback: usize,
    _instance: usize,
    flags: u32,
) -> u32 {
    if !out.is_null() {
        *out = 0;
    }
    if source.is_null() || target.is_null() {
        return MMSYSERR_INVALPARAM;
    }
    if !filter.is_null() {
        return ACMERR_NOTPOSSIBLE;
    }
    let Some(stream) = AcmStream::new(source, target) else {
        return ACMERR_NOTPOSSIBLE;
    };
    if flags & ACM_STREAMOPENF_QUERY != 0 {
        return MMSYSERR_NOERROR;
    }
    if out.is_null() {
        return MMSYSERR_INVALPARAM;
    }
    // Conversions finish straight away, so asynchronous streams work too.
    let handle = NEXT_ACM.fetch_add(4, Ordering::Relaxed);
    lock(&ACM_STREAMS)
        .get_or_insert_with(HashMap::new)
        .insert(handle, stream);
    *out = handle;
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn acmStreamClose(handle: usize, _flags: u32) -> u32 {
    match lock(&ACM_STREAMS)
        .as_mut()
        .and_then(|streams| streams.remove(&handle))
    {
        Some(_) => MMSYSERR_NOERROR,
        None => MMSYSERR_INVALHANDLE,
    }
}

unsafe extern "win64" fn acmStreamSize(
    handle: usize,
    input: u32,
    output: *mut u32,
    flags: u32,
) -> u32 {
    let Some(stream) = acm_stream(handle) else {
        return MMSYSERR_INVALHANDLE;
    };
    if output.is_null() {
        return MMSYSERR_INVALPARAM;
    }
    let size = if flags & ACM_STREAMSIZEF_DESTINATION != 0 {
        stream.source_size(input as usize)
    } else {
        stream.target_size(input as usize)
    };
    *output = size as u32;
    MMSYSERR_NOERROR
}

/// Checks a handle and an ACMSTREAMHEADER.
unsafe fn acm_header(handle: usize, header: *mut u8) -> Result<AcmStream, u32> {
    let stream = acm_stream(handle).ok_or(MMSYSERR_INVALHANDLE)?;
    if header.is_null() || get::<u32>(header, 0) < ACM_HEADER_SIZE {
        return Err(MMSYSERR_INVALPARAM);
    }
    Ok(stream)
}

unsafe extern "win64" fn acmStreamPrepareHeader(
    handle: usize,
    header: *mut u8,
    _flags: u32,
) -> u32 {
    if let Err(error) = acm_header(handle, header) {
        return error;
    }
    let status: u32 = get(header, 4);
    set(header, 4, status | STATUS_PREPARED);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn acmStreamUnprepareHeader(
    handle: usize,
    header: *mut u8,
    _flags: u32,
) -> u32 {
    if let Err(error) = acm_header(handle, header) {
        return error;
    }
    let status: u32 = get(header, 4);
    if status & STATUS_PREPARED == 0 {
        return ACMERR_UNPREPARED;
    }
    set(header, 4, status & !STATUS_PREPARED);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn acmStreamConvert(handle: usize, header: *mut u8, _flags: u32) -> u32 {
    let stream = match acm_header(handle, header) {
        Ok(stream) => stream,
        Err(error) => return error,
    };
    let status: u32 = get(header, 4);
    if status & STATUS_PREPARED == 0 {
        return ACMERR_UNPREPARED;
    }
    let source: *const u8 = get(header, 16);
    let source_length: u32 = get(header, 24);
    let target: *mut u8 = get(header, 40);
    let target_length: u32 = get(header, 48);
    let (used, made) = if source.is_null() || target.is_null() {
        (0, 0)
    } else {
        stream.convert(
            std::slice::from_raw_parts(source, source_length as usize),
            std::slice::from_raw_parts_mut(target, target_length as usize),
        )
    };
    set(header, 28, used as u32);
    set(header, 52, made as u32);
    set(header, 4, status | STATUS_DONE);
    MMSYSERR_NOERROR
}

unsafe extern "win64" fn acmStreamReset(handle: usize, _flags: u32) -> u32 {
    if acm_stream(handle).is_some() {
        MMSYSERR_NOERROR
    } else {
        MMSYSERR_INVALHANDLE
    }
}

// ---------------------------------------------------------------------------
// avrt: thread priorities for sound
// ---------------------------------------------------------------------------

static NEXT_TASK: AtomicUsize = AtomicUsize::new(1);

/// Asks macOS to run the calling thread like a sound thread.
unsafe fn sound_thread(index: *mut u32) -> usize {
    if index.is_null() {
        super::set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    let task = NEXT_TASK.fetch_add(1, Ordering::Relaxed);
    *index = task as u32;
    task
}

unsafe extern "win64" fn AvSetMmThreadCharacteristicsA(
    _task: *const c_char,
    index: *mut u32,
) -> usize {
    sound_thread(index)
}

unsafe extern "win64" fn AvSetMmThreadCharacteristicsW(
    _task: *const u16,
    index: *mut u32,
) -> usize {
    sound_thread(index)
}

unsafe extern "win64" fn AvRevertMmThreadCharacteristics(task: usize) -> i32 {
    (task != 0) as i32
}

unsafe extern "win64" fn AvSetMmThreadPriority(task: usize, _priority: i32) -> i32 {
    (task != 0) as i32
}
