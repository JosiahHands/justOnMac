//! Tests for windows/audio.rs. They call its Windows functions and COM
//! objects the way Just Cause 3, FMOD and Bink do, through their addresses.
//! Most use a fake sound device that plays only when the test asks, so they
//! never make a sound. One opens the Mac's real speakers and plays silence.

#![cfg(target_arch = "x86_64")]

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use just_on_mac::windows::audio::{com_classes, testing};
use just_on_mac::windows::exports;

unsafe extern "C" {
    fn free(memory: *mut c_void);
}

type Guid = [u8; 16];

/// A GUID from its usual text.
fn guid(text: &str) -> Guid {
    let hex: String = text.chars().filter(char::is_ascii_hexdigit).collect();
    let bytes: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
        .collect();
    let mut g = [0; 16];
    g.copy_from_slice(&bytes);
    g[..4].reverse();
    g[4..6].reverse();
    g[6..8].reverse();
    g
}

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Lets one test at a time use the sound code, with fake speakers or not.
fn speakers(fake: bool) -> MutexGuard<'static, ()> {
    let guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    testing::use_fake_speakers(fake);
    testing::reset();
    guard
}

/// The address of one of the Windows functions.
fn export(dll: &str, name: &str) -> usize {
    exports()
        .into_iter()
        .find(|export| export.dll == dll && export.name == name)
        .unwrap_or_else(|| panic!("{dll}!{name} is missing"))
        .address
}

/// Calls a Windows function: `win!("dll", "name", (value => type, ...) -> result)`.
macro_rules! win {
    ($dll:expr, $name:expr, ($($argument:expr => $type:ty),* $(,)?) -> $result:ty) => {{
        let function: unsafe extern "win64" fn($($type),*) -> $result =
            unsafe { std::mem::transmute(export($dll, $name)) };
        unsafe { function($($argument),*) }
    }};
}

/// Calls a COM method by its place in the table:
/// `com!(object, index, (value => type, ...) -> result)`.
macro_rules! com {
    ($object:expr, $index:expr, ($($argument:expr => $type:ty),* $(,)?) -> $result:ty) => {{
        let object: *mut c_void = $object;
        let function: unsafe extern "win64" fn(*mut c_void $(, $type)*) -> $result = unsafe {
            let table = *(object as *const *const usize);
            std::mem::transmute(*table.add($index))
        };
        unsafe { function(object $(, $argument)*) }
    }};
}

fn release(object: *mut c_void) -> u32 {
    com!(object, 2, () -> u32)
}

fn create(clsid: Guid, iid: Guid) -> *mut c_void {
    let class = com_classes()
        .into_iter()
        .find(|class| class.clsid == clsid)
        .expect("class");
    let mut object = null_mut();
    assert_eq!(unsafe { (class.create)(&iid, &mut object) }, 0);
    object
}

/// A WAVEFORMATEX for PCM.
fn pcm(rate: u32, channels: u16, bits: u16) -> Vec<u8> {
    let block = channels * bits / 8;
    let mut format = Vec::new();
    format.extend(1u16.to_le_bytes());
    format.extend(channels.to_le_bytes());
    format.extend(rate.to_le_bytes());
    format.extend((rate * block as u32).to_le_bytes());
    format.extend(block.to_le_bytes());
    format.extend(bits.to_le_bytes());
    format.extend(0u16.to_le_bytes());
    format
}

fn read<T: Copy>(bytes: &[u8], at: usize) -> T {
    unsafe { std::ptr::read_unaligned(bytes[at..].as_ptr() as *const T) }
}

fn wide_text(text: *const u16) -> String {
    let mut length = 0;
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

const CLSID_MM_DEVICE_ENUMERATOR: &str = "BCDE0395-E52F-467C-8E3D-C4579291692E";
const IID_IMM_DEVICE_ENUMERATOR: &str = "A95664D2-9614-4F35-A746-DE8DB63617E6";
const IID_IMM_ENDPOINT: &str = "1BE09788-6894-4089-8586-9A2A6C265AC5";
const IID_IAUDIO_CLIENT: &str = "1CB9AD4C-DBFA-4C32-B178-C2F568A703B2";
const IID_IAUDIO_RENDER_CLIENT: &str = "F294ACFC-3146-4483-A7BF-ADDCA7C260E2";
const IID_IAUDIO_CLOCK: &str = "CD63314F-3FBA-4A1B-812C-EF96358728E7";
const IID_IAUDIO_CAPTURE_CLIENT: &str = "C8ADBD64-E71E-48A0-A4DE-185C395CD317";
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: &str = "00000003-0000-0010-8000-00AA00389B71";

#[test]
fn every_sound_function_the_game_imports_is_there() {
    // From the import tables of fmod_studio_F.dll, bink2w64.dll and
    // JustCause3.exe, and what FMOD and Bink load with GetProcAddress.
    let wanted = [
        ("winmm.dll", "timeGetTime"),
        ("winmm.dll", "timeBeginPeriod"),
        ("winmm.dll", "timeEndPeriod"),
        ("winmm.dll", "waveOutGetNumDevs"),
        ("winmm.dll", "waveOutGetDevCapsW"),
        ("winmm.dll", "waveOutOpen"),
        ("winmm.dll", "waveOutClose"),
        ("winmm.dll", "waveOutPrepareHeader"),
        ("winmm.dll", "waveOutUnprepareHeader"),
        ("winmm.dll", "waveOutWrite"),
        ("winmm.dll", "waveOutReset"),
        ("winmm.dll", "waveOutGetPosition"),
        ("winmm.dll", "waveOutSetVolume"),
        ("winmm.dll", "waveOutRestart"),
        ("winmm.dll", "waveOutPause"),
        ("winmm.dll", "waveInGetNumDevs"),
        ("winmm.dll", "waveInGetDevCapsW"),
        ("winmm.dll", "waveInOpen"),
        ("winmm.dll", "waveInClose"),
        ("winmm.dll", "waveInPrepareHeader"),
        ("winmm.dll", "waveInUnprepareHeader"),
        ("winmm.dll", "waveInAddBuffer"),
        ("winmm.dll", "waveInStart"),
        ("winmm.dll", "waveInReset"),
        ("msacm32.dll", "acmFormatSuggest"),
        ("msacm32.dll", "acmStreamOpen"),
        ("msacm32.dll", "acmStreamConvert"),
        ("msacm32.dll", "acmStreamPrepareHeader"),
        ("msacm32.dll", "acmStreamSize"),
        ("msacm32.dll", "acmStreamUnprepareHeader"),
        ("dsound.dll", "DirectSoundCreate"),
        ("dsound.dll", "DirectSoundCreate8"),
        ("dsound.dll", "DirectSoundEnumerateW"),
        ("dsound.dll", "DirectSoundCaptureCreate"),
        ("dsound.dll", "DirectSoundCaptureCreate8"),
        ("dsound.dll", "DirectSoundCaptureEnumerateW"),
        ("avrt.dll", "AvSetMmThreadCharacteristicsA"),
    ];
    for (dll, name) in wanted {
        export(dll, name);
    }
    let all = exports();
    for export in &all {
        assert_eq!(export.dll, export.dll.to_lowercase());
        assert_ne!(export.address, 0);
        let count = all
            .iter()
            .filter(|other| other.dll == export.dll && other.name == export.name)
            .count();
        assert_eq!(count, 1, "{}!{} twice", export.dll, export.name);
    }
    let classes = com_classes();
    assert!(
        classes
            .iter()
            .any(|class| class.clsid == guid(CLSID_MM_DEVICE_ENUMERATOR))
    );
}

/// Opens the first playback device and an IAudioClient on it, like FMOD.
fn first_device() -> *mut c_void {
    let enumerator = create(
        guid(CLSID_MM_DEVICE_ENUMERATOR),
        guid(IID_IMM_DEVICE_ENUMERATOR),
    );
    let mut collection = null_mut();
    // EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
    assert_eq!(
        com!(enumerator, 3, (0 => u32, 1 => u32, &mut collection => *mut *mut c_void) -> i32),
        0
    );
    let mut count = 0;
    assert_eq!(com!(collection, 3, (&mut count => *mut u32) -> i32), 0);
    assert!(count >= 1);
    let mut device = null_mut();
    assert_eq!(
        com!(collection, 4, (0 => u32, &mut device => *mut *mut c_void) -> i32),
        0
    );
    release(collection);
    release(enumerator);
    device
}

#[test]
fn fmod_finds_and_names_the_speakers() {
    let _guard = speakers(true);
    let enumerator = create(
        guid(CLSID_MM_DEVICE_ENUMERATOR),
        guid(IID_IMM_DEVICE_ENUMERATOR),
    );
    let device = first_device();

    // GetId, then GetDevice with it finds the same device.
    let mut id = null_mut();
    assert_eq!(com!(device, 5, (&mut id => *mut *mut u16) -> i32), 0);
    let id_text = wide_text(id);
    assert!(id_text.starts_with("{0.0.0.00000000}.{"), "{id_text}");
    let mut again = null_mut();
    assert_eq!(
        com!(enumerator, 5, (id => *const u16, &mut again => *mut *mut c_void) -> i32),
        0
    );
    release(again);
    unsafe { free(id as *mut c_void) };

    // OpenPropertyStore, then the two names FMOD shows as "%s (%s)".
    let mut store = null_mut();
    assert_eq!(
        com!(device, 4, (0 => u32, &mut store => *mut *mut c_void) -> i32),
        0
    );
    let name = |format: &str, id: u32| {
        let mut key = guid(format).to_vec();
        key.extend(id.to_le_bytes());
        let mut value = [0u8; 24];
        assert_eq!(
            com!(store, 5, (key.as_ptr() => *const u8, value.as_mut_ptr() => *mut u8) -> i32),
            0
        );
        assert_eq!(read::<u16>(&value, 0), 31, "VT_LPWSTR");
        let text: *mut u16 = read(&value, 8);
        let name = wide_text(text);
        unsafe { free(text as *mut c_void) };
        name
    };
    assert_eq!(
        name("A45C254E-DF1C-4EFD-8020-67D146A850E0", 2),
        "Test Speakers"
    );
    assert_eq!(name("026E516E-B814-414B-83CD-856D6FEF4822", 2), "macOS");
    release(store);

    // QueryInterface(IMMEndpoint), then GetDataFlow says it plays.
    let mut endpoint = null_mut();
    assert_eq!(
        com!(device, 0, (&guid(IID_IMM_ENDPOINT) => *const Guid, &mut endpoint => *mut *mut c_void) -> i32),
        0
    );
    let mut flow = 9;
    assert_eq!(com!(endpoint, 3, (&mut flow => *mut u32) -> i32), 0);
    assert_eq!(flow, 0);
    release(endpoint);

    // There are no recording devices.
    let mut collection = null_mut();
    assert_eq!(
        com!(enumerator, 3, (1 => u32, 1 => u32, &mut collection => *mut *mut c_void) -> i32),
        0
    );
    let mut count = 9;
    assert_eq!(com!(collection, 3, (&mut count => *mut u32) -> i32), 0);
    assert_eq!(count, 0);
    release(collection);

    assert_eq!(release(device), 0);
    assert_eq!(release(enumerator), 0);
}

/// Activates an IAudioClient on `device`.
fn audio_client(device: *mut c_void) -> *mut c_void {
    let mut client = null_mut();
    let iid = guid(IID_IAUDIO_CLIENT);
    assert_eq!(
        com!(device, 3, (&iid => *const Guid, 0x17 => u32, null_mut() => *mut c_void, &mut client => *mut *mut c_void) -> i32),
        0
    );
    client
}

/// GetMixFormat, as a copy.
fn mix_format(client: *mut c_void) -> Vec<u8> {
    let mut format: *mut u8 = null_mut();
    assert_eq!(com!(client, 8, (&mut format => *mut *mut u8) -> i32), 0);
    let copy = unsafe { std::slice::from_raw_parts(format, 40) }.to_vec();
    unsafe { free(format as *mut c_void) };
    copy
}

fn padding(client: *mut c_void) -> u32 {
    let mut padding = 0;
    assert_eq!(com!(client, 6, (&mut padding => *mut u32) -> i32), 0);
    padding
}

fn get_service(client: *mut c_void, iid: &str) -> *mut c_void {
    let mut service = null_mut();
    assert_eq!(
        com!(client, 14, (&guid(iid) => *const Guid, &mut service => *mut *mut c_void) -> i32),
        0
    );
    service
}

#[test]
fn fmod_plays_through_wasapi() {
    let _guard = speakers(true);
    let device = first_device();
    let client = audio_client(device);

    // 32-bit float stereo at the device's rate.
    let format = mix_format(client);
    assert_eq!(read::<u16>(&format, 0), 0xFFFE);
    assert_eq!(read::<u16>(&format, 2), 2);
    assert_eq!(read::<u32>(&format, 4), 48_000);
    assert_eq!(read::<u16>(&format, 14), 32);
    assert_eq!(
        read::<Guid>(&format, 24),
        guid(KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)
    );

    // Before Initialize, the stream isn't there.
    assert_eq!(com!(client, 10, () -> i32), 0x8889_0001u32 as i32);

    // Like FMOD: GetDevicePeriod, then a shared stream four periods long.
    let mut period = 0i64;
    assert_eq!(
        com!(client, 9, (&mut period => *mut i64, null_mut() => *mut i64) -> i32),
        0
    );
    assert_eq!(period, 100_000);
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 4 * period => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    let mut frames = 0u32;
    assert_eq!(com!(client, 4, (&mut frames => *mut u32) -> i32), 0);
    assert_eq!(frames, 48_000 * 4 / 100);
    let render = get_service(client, IID_IAUDIO_RENDER_CLIENT);

    // A ramp, written in two parts.
    let mut written = Vec::new();
    for part in 0..2 {
        let count = 500u32;
        let mut buffer: *mut f32 = null_mut();
        assert_eq!(
            com!(render, 3, (count => u32, &mut buffer as *mut *mut f32 as *mut *mut u8 => *mut *mut u8) -> i32),
            0
        );
        let buffer = unsafe { std::slice::from_raw_parts_mut(buffer, count as usize * 2) };
        assert!(
            buffer.iter().all(|&sample| sample == 0.0),
            "GetBuffer gives silence"
        );
        for (index, sample) in buffer.iter_mut().enumerate() {
            *sample = (part * 1000 + index) as f32 / 4000.0;
        }
        written.extend_from_slice(buffer);
        assert_eq!(com!(render, 4, (count => u32, 0 => u32) -> i32), 0);
    }
    assert_eq!(padding(client), 1000);

    // Nothing plays until Start.
    assert!(testing::play(256).is_empty());
    assert_eq!(com!(client, 10, () -> i32), 0);
    let first = testing::play(600);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0], written[..1200]);
    assert_eq!(padding(client), 400);

    // When the client runs dry, it plays silence after what's left.
    let second = testing::play(600);
    assert_eq!(second[0][..800], written[1200..]);
    assert!(second[0][800..].iter().all(|&sample| sample == 0.0));
    assert_eq!(padding(client), 0);

    // IAudioClock counts the frames that played.
    let clock = get_service(client, IID_IAUDIO_CLOCK);
    let mut position = 0u64;
    assert_eq!(
        com!(clock, 4, (&mut position => *mut u64, null_mut() => *mut u64) -> i32),
        0
    );
    assert_eq!(position, 1000);
    release(clock);

    // Reset needs Stop first, then empties the buffer.
    assert_eq!(com!(client, 12, () -> i32), 0x8889_0005u32 as i32);
    assert_eq!(com!(client, 11, () -> i32), 0);
    assert_eq!(com!(client, 12, () -> i32), 0);

    release(render);
    assert_eq!(release(client), 0);
    release(device);
}

#[test]
fn wasapi_plays_16_bit_mono_on_both_speakers() {
    let _guard = speakers(true);
    let device = first_device();
    let client = audio_client(device);
    let format = pcm(22_050, 1, 16);
    assert_eq!(
        com!(client, 7, (0 => u32, format.as_ptr() => *const u8, null_mut() => *mut *mut u8) -> i32),
        0
    );
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 0 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    let render = get_service(client, IID_IAUDIO_RENDER_CLIENT);
    let mut buffer: *mut i16 = null_mut();
    assert_eq!(
        com!(render, 3, (4 => u32, &mut buffer as *mut *mut i16 as *mut *mut u8 => *mut *mut u8) -> i32),
        0
    );
    unsafe { std::slice::from_raw_parts_mut(buffer, 4) }
        .copy_from_slice(&[16384, -16384, 32767, 0]);
    assert_eq!(com!(render, 4, (4 => u32, 0 => u32) -> i32), 0);

    // A silent buffer, whatever was written in it.
    assert_eq!(
        com!(render, 3, (2 => u32, &mut buffer as *mut *mut i16 as *mut *mut u8 => *mut *mut u8) -> i32),
        0
    );
    unsafe { std::slice::from_raw_parts_mut(buffer, 2) }.copy_from_slice(&[1000, 1000]);
    assert_eq!(com!(render, 4, (2 => u32, 2 => u32) -> i32), 0);

    assert_eq!(com!(client, 10, () -> i32), 0);
    let out = &testing::play(6)[0];
    let expected = [
        0.5,
        0.5,
        -0.5,
        -0.5,
        32767.0 / 32768.0,
        32767.0 / 32768.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
    ];
    assert!(
        out.iter().zip(expected).all(|(&a, b)| close(a, b)),
        "{out:?}"
    );

    release(render);
    release(client);
    release(device);
}

#[test]
fn wasapi_refuses_what_windows_refuses() {
    let _guard = speakers(true);
    let device = first_device();
    let client = audio_client(device);
    let format = mix_format(client);

    // Exclusive mode, an unknown format, loopback and recording.
    assert_eq!(
        com!(client, 3, (1 => u32, 0 => u32, 0 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0x8889_000Eu32 as i32
    );
    let mut odd = pcm(48_000, 2, 12);
    odd[12] = 3;
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 0 => i64, 0 => i64, odd.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0x8889_0008u32 as i32
    );
    assert_eq!(
        com!(client, 3, (0 => u32, 0x20000 => u32, 0 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0x8889_0003u32 as i32
    );

    // An event stream can't start without its event.
    assert_eq!(
        com!(client, 3, (0 => u32, 0x40000 => u32, 0 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 0 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0x8889_0002u32 as i32
    );
    assert_eq!(com!(client, 10, () -> i32), 0x8889_0014u32 as i32);
    let mut capture = null_mut();
    assert_eq!(
        com!(client, 14, (&guid(IID_IAUDIO_CAPTURE_CLIENT) => *const Guid, &mut capture => *mut *mut c_void) -> i32),
        0x8000_4002u32 as i32
    );

    // Asking for too much, twice in a row, or releasing more than given.
    let render = get_service(client, IID_IAUDIO_RENDER_CLIENT);
    let mut frames = 0u32;
    com!(client, 4, (&mut frames => *mut u32) -> i32);
    let mut buffer: *mut u8 = null_mut();
    assert_eq!(
        com!(render, 3, (frames + 1 => u32, &mut buffer => *mut *mut u8) -> i32),
        0x8889_0006u32 as i32
    );
    assert_eq!(
        com!(render, 3, (10 => u32, &mut buffer => *mut *mut u8) -> i32),
        0
    );
    assert_eq!(
        com!(render, 3, (10 => u32, &mut buffer => *mut *mut u8) -> i32),
        0x8889_0007u32 as i32
    );
    assert_eq!(
        com!(render, 4, (11 => u32, 0 => u32) -> i32),
        0x8889_0009u32 as i32
    );
    assert_eq!(
        com!(render, 4, (0 => u32, 0 => u32) -> i32),
        0x8889_0007u32 as i32
    );

    release(render);
    release(client);
    release(device);
}

#[test]
fn wasapi_8_bit_silence_is_silent() {
    let _guard = speakers(true);
    let device = first_device();
    let client = audio_client(device);
    let format = pcm(48_000, 1, 8);
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 0 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    let render = get_service(client, IID_IAUDIO_RENDER_CLIENT);
    let mut buffer: *mut u8 = null_mut();
    assert_eq!(
        com!(render, 3, (4 => u32, &mut buffer => *mut *mut u8) -> i32),
        0
    );
    let bytes = unsafe { std::slice::from_raw_parts_mut(buffer, 4) };
    assert_eq!(bytes, [0x80; 4], "8-bit silence is 0x80");
    bytes.copy_from_slice(&[0, 255, 0, 255]);
    // AUDCLNT_BUFFERFLAGS_SILENT
    assert_eq!(com!(render, 4, (4 => u32, 2 => u32) -> i32), 0);
    assert_eq!(com!(client, 10, () -> i32), 0);
    let out = &testing::play(4)[0];
    assert!(out.iter().all(|&sample| sample == 0.0), "{out:?}");

    release(render);
    release(client);
    release(device);
}

#[test]
fn wasapi_events_are_set_after_each_render() {
    let _guard = speakers(true);
    let create_event = export("kernel32.dll", "CreateEventW");
    let wait = export("kernel32.dll", "WaitForSingleObject");
    let create_event: unsafe extern "win64" fn(usize, i32, i32, *const u16) -> usize =
        unsafe { std::mem::transmute(create_event) };
    let wait: unsafe extern "win64" fn(usize, u32) -> u32 = unsafe { std::mem::transmute(wait) };
    // Auto-reset, not set.
    let event = unsafe { create_event(0, 0, 0, null()) };
    assert_ne!(event, 0);

    let device = first_device();
    let client = audio_client(device);
    let format = mix_format(client);
    // AUDCLNT_STREAMFLAGS_EVENTCALLBACK
    assert_eq!(
        com!(client, 3, (0 => u32, 0x40000 => u32, 0 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    assert_eq!(com!(client, 13, (event => usize) -> i32), 0);
    assert_eq!(com!(client, 10, () -> i32), 0);
    assert_eq!(unsafe { wait(event, 0) }, 0x102, "not before a render");
    testing::play(10);
    assert_eq!(unsafe { wait(event, 2000) }, 0, "set after the render");

    release(client);
    release(device);
}

#[test]
fn wasapi_plays_without_gaps_while_the_game_writes() {
    let _guard = speakers(true);
    let device = first_device();
    let client = audio_client(device);
    let format = mix_format(client);
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 400_000 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    let render = get_service(client, IID_IAUDIO_RENDER_CLIENT) as usize;
    assert_eq!(com!(client, 10, () -> i32), 0);

    // Like FMOD's feeder thread: a ramp that never reaches 0, written in
    // small parts whenever there's room.
    const FRAMES: usize = 200_000;
    // Gives up instead of hanging if GetBuffer keeps failing.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let writer = std::thread::spawn(move || {
        let render = render as *mut c_void;
        let mut next = 0;
        while next < FRAMES {
            assert!(
                std::time::Instant::now() < deadline,
                "GetBuffer kept failing"
            );
            let count = 48.min(FRAMES - next) as u32;
            let mut buffer: *mut f32 = null_mut();
            let result = com!(render, 3, (count => u32, &mut buffer as *mut *mut f32 as *mut *mut u8 => *mut *mut u8) -> i32);
            if result != 0 {
                std::thread::yield_now();
                continue;
            }
            let buffer = unsafe { std::slice::from_raw_parts_mut(buffer, count as usize * 2) };
            for (index, sample) in buffer.iter_mut().enumerate() {
                *sample = 1.0 + ((next + index / 2) % 1000) as f32;
            }
            assert_eq!(com!(render, 4, (count => u32, 0 => u32) -> i32), 0);
            next += count as usize;
        }
    });

    // Like CoreAudio: whenever enough is waiting, play it. None of it may be
    // silence, and it must be the ramp in order.
    let mut played = 0;
    while played < FRAMES {
        assert!(std::time::Instant::now() < deadline, "the writer stalled");
        let waiting = padding(client) as usize;
        if waiting < 32.min(FRAMES - played) {
            // A writer that stopped, or panicked, won't write the rest.
            if writer.is_finished() {
                break;
            }
            std::thread::yield_now();
            continue;
        }
        let frames = waiting.min(32);
        let out = &testing::play(frames)[0];
        for (index, pair) in out.chunks(2).enumerate() {
            let expected = 1.0 + ((played + index) % 1000) as f32;
            assert_eq!(pair, [expected, expected], "frame {}", played + index);
        }
        played += frames;
    }
    writer.join().unwrap();
    assert_eq!(played, FRAMES);

    release(render as *mut c_void);
    release(client);
    release(device);
}

#[test]
fn two_threads_playing_a_stream_never_play_a_frame_twice() {
    let _guard = speakers(true);
    let device = first_device();
    let client = audio_client(device);
    let format = mix_format(client);
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 400_000 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    let render = get_service(client, IID_IAUDIO_RENDER_CLIENT);
    const FRAMES: usize = 1_600;
    let mut buffer: *mut f32 = null_mut();
    assert_eq!(
        com!(render, 3, (FRAMES as u32 => u32, &mut buffer as *mut *mut f32 as *mut *mut u8 => *mut *mut u8) -> i32),
        0
    );
    let samples = unsafe { std::slice::from_raw_parts_mut(buffer, FRAMES * 2) };
    for (index, sample) in samples.iter_mut().enumerate() {
        *sample = 1.0 + (index / 2) as f32;
    }
    assert_eq!(com!(render, 4, (FRAMES as u32 => u32, 0 => u32) -> i32), 0);
    assert_eq!(com!(client, 10, () -> i32), 0);

    // Two threads play at once, as CoreAudio and a test helper might.
    let players: Vec<_> = (0..2)
        .map(|_| {
            std::thread::spawn(|| {
                let mut heard = Vec::new();
                for _ in 0..400 {
                    for out in testing::play(16) {
                        heard.extend(out.chunks(2).map(|pair| pair[0]).filter(|&s| s != 0.0));
                    }
                }
                heard
            })
        })
        .collect();
    let mut heard: Vec<f32> = players
        .into_iter()
        .flat_map(|player| player.join().unwrap())
        .collect();
    let count = heard.len();
    heard.sort_by(f32::total_cmp);
    heard.dedup();
    assert_eq!(heard.len(), count, "a frame played twice");

    assert_eq!(com!(client, 11, () -> i32), 0);
    release(render);
    release(client);
    release(device);
}

/// The padding never says more is waiting than the buffer holds, while one
/// thread writes and another plays.
#[test]
fn padding_fits_in_the_buffer_while_the_stream_plays() {
    let _guard = speakers(true);
    let device = first_device();
    let client = audio_client(device);
    let format = mix_format(client);
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 400_000 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    let mut size = 0u32;
    assert_eq!(com!(client, 4, (&mut size => *mut u32) -> i32), 0);
    let render = get_service(client, IID_IAUDIO_RENDER_CLIENT);
    assert_eq!(com!(client, 10, () -> i32), 0);
    let padding = move |client: usize| {
        let client = client as *mut c_void;
        let mut padding = 0u32;
        assert_eq!(com!(client, 6, (&mut padding => *mut u32) -> i32), 0);
        padding
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (client_at, render_at) = (client as usize, render as usize);
    // One thread keeps the buffer full, one plays, and one asks.
    let writer = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let render = render_at as *mut c_void;
            while !stop.load(Ordering::Relaxed) {
                let free = size - padding(client_at).min(size);
                let mut buffer: *mut u8 = null_mut();
                if free > 0
                    && com!(render, 3, (free => u32, &mut buffer as *mut *mut u8 => *mut *mut u8) -> i32)
                        == 0
                {
                    assert_eq!(com!(render, 4, (free => u32, 0 => u32) -> i32), 0);
                }
            }
        })
    };
    let player = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                testing::play(7);
            }
        })
    };
    let start = Instant::now();
    let mut most = 0;
    while start.elapsed() < Duration::from_millis(300) {
        most = most.max(padding(client_at));
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    player.join().unwrap();
    assert!(most <= size, "{most} frames waiting in a buffer of {size}");

    assert_eq!(com!(client, 11, () -> i32), 0);
    release(render);
    release(client);
    release(device);
}

#[test]
fn outputs_that_cant_start_fail_to_open() {
    let _guard = speakers(true);
    testing::fail_starts(true);
    let mut sound = null_mut();
    let created = win!("dsound.dll", "DirectSoundCreate", (null() => *const Guid, &mut sound => *mut *mut c_void, null_mut() => *mut c_void) -> i32);
    assert_ne!(created, 0, "DirectSound");
    assert!(sound.is_null());

    let format = pcm(44_100, 2, 16);
    let mut handle = 0usize;
    let opened = win!("winmm.dll", "waveOutOpen", (&mut handle => *mut usize, u32::MAX => u32, format.as_ptr() => *const u8, 0 => usize, 0 => usize, 0 => u32) -> u32);
    assert_eq!(opened, 4, "waveOut: MMSYSERR_ALLOCATED");
    testing::fail_starts(false);
}

/// A DSBUFFERDESC, the 24-byte one Bink uses.
fn buffer_description(flags: u32, bytes: u32, format: *const u8) -> [u8; 24] {
    let mut description = [0u8; 24];
    description[0..4].copy_from_slice(&24u32.to_le_bytes());
    description[4..8].copy_from_slice(&flags.to_le_bytes());
    description[8..12].copy_from_slice(&bytes.to_le_bytes());
    description[16..24].copy_from_slice(&(format as usize).to_le_bytes());
    description
}

fn create_buffer(sound: *mut c_void, description: &[u8; 24]) -> *mut c_void {
    let mut buffer = null_mut();
    assert_eq!(
        com!(sound, 3, (description.as_ptr() => *const u8, &mut buffer => *mut *mut c_void, null_mut() => *mut c_void) -> i32),
        0
    );
    buffer
}

/// Writes 16-bit samples into a DirectSound buffer with Lock and Unlock.
fn fill(buffer: *mut c_void, samples: &[i16]) {
    let (mut first, mut first_bytes, mut second, mut second_bytes) =
        (null_mut(), 0u32, null_mut(), 0u32);
    // DSBLOCK_ENTIREBUFFER
    assert_eq!(
        com!(buffer, 11, (0 => u32, 0 => u32, &mut first => *mut *mut u8, &mut first_bytes => *mut u32, &mut second => *mut *mut u8, &mut second_bytes => *mut u32, 2 => u32) -> i32),
        0
    );
    assert_eq!(first_bytes as usize, samples.len() * 2);
    assert!(second.is_null() && second_bytes == 0);
    unsafe { std::slice::from_raw_parts_mut(first as *mut i16, samples.len()) }
        .copy_from_slice(samples);
    assert_eq!(
        com!(buffer, 19, (first => *mut u8, first_bytes => u32, second => *mut u8, second_bytes => u32) -> i32),
        0
    );
}

fn position(buffer: *mut c_void) -> (u32, u32) {
    let (mut play, mut write) = (0, 0);
    assert_eq!(
        com!(buffer, 4, (&mut play => *mut u32, &mut write => *mut u32) -> i32),
        0
    );
    (play, write)
}

fn status(buffer: *mut c_void) -> u32 {
    let mut status = 0;
    assert_eq!(com!(buffer, 9, (&mut status => *mut u32) -> i32), 0);
    status
}

#[test]
fn bink_plays_through_direct_sound() {
    let _guard = speakers(true);
    // Like Bink: DirectSoundCreate, the priority level, then the caps.
    let mut sound = null_mut();
    let created = win!("dsound.dll", "DirectSoundCreate", (null() => *const Guid, &mut sound => *mut *mut c_void, null_mut() => *mut c_void) -> i32);
    assert_eq!(created, 0);
    assert_eq!(com!(sound, 6, (0x1234 => usize, 2 => u32) -> i32), 0);
    let mut caps = [0u8; 96];
    caps[..4].copy_from_slice(&96u32.to_le_bytes());
    assert_eq!(com!(sound, 4, (caps.as_mut_ptr() => *mut u8) -> i32), 0);
    assert_eq!(read::<u32>(&caps, 4) & 0x20, 0, "not emulated");

    // The primary buffer: SetFormat, then Play looping.
    let primary = create_buffer(sound, &buffer_description(1, 0, null()));
    let format = pcm(48_000, 2, 16);
    assert_eq!(com!(primary, 14, (format.as_ptr() => *const u8) -> i32), 0);
    assert_eq!(com!(primary, 12, (0 => u32, 0 => u32, 1 => u32) -> i32), 0);

    // A secondary buffer with volume, pan and frequency, filled with a ramp.
    let frames = 1000;
    let secondary = create_buffer(
        sound,
        &buffer_description(0x180E0, frames * 4, format.as_ptr()),
    );
    let ramp: Vec<i16> = (0..frames as i16 * 2).map(|index| index * 8).collect();
    fill(secondary, &ramp);
    assert_eq!(status(secondary), 0);
    assert_eq!(
        com!(secondary, 12, (0 => u32, 0 => u32, 1 => u32) -> i32),
        0
    );
    assert_eq!(status(secondary), 1 | 4);

    let out = &testing::play(300)[0];
    let expected: Vec<f32> = ramp[..600]
        .iter()
        .map(|&sample| sample as f32 / 32768.0)
        .collect();
    assert!(out.iter().zip(&expected).all(|(&a, &b)| close(a, b)));
    // The write cursor is 15 ms ahead, past the end and round to the start.
    assert_eq!(position(secondary), (300 * 4, (300 + 720) * 4 % 4000));

    // Pan right: the left speaker is silent.
    assert_eq!(com!(secondary, 16, (10_000 => i32) -> i32), 0);
    let out = &testing::play(10)[0];
    assert!(out.chunks(2).all(|pair| pair[0] == 0.0 && pair[1] > 0.0));
    assert_eq!(com!(secondary, 16, (0 => i32) -> i32), 0);

    // At half the frequency, it moves half as fast, halfway between samples.
    assert_eq!(com!(secondary, 17, (24_000 => u32) -> i32), 0);
    let out = &testing::play(100)[0];
    assert_eq!(position(secondary).0, 360 * 4);
    let halfway = (ramp[620] as f32 + ramp[622] as f32) / 2.0 / 32768.0;
    assert!(close(out[2], halfway), "{} {halfway}", out[2]);

    // Volume -100 dB is silent; it loops round to the start.
    assert_eq!(com!(secondary, 15, (-10_000 => i32) -> i32), 0);
    assert_eq!(com!(secondary, 17, (0 => u32) -> i32), 0);
    assert!(testing::play(700)[0].iter().all(|&sample| sample == 0.0));
    assert_eq!(position(secondary).0, 60 * 4);

    assert_eq!(com!(secondary, 18, () -> i32), 0);
    assert_eq!(status(secondary), 0);

    // A buffer without volume control can't change its volume.
    let plain = create_buffer(sound, &buffer_description(0, 64, format.as_ptr()));
    assert_eq!(com!(plain, 15, (-100 => i32) -> i32), 0x8878_001Eu32 as i32);

    release(plain);
    release(secondary);
    release(primary);
    assert_eq!(release(sound), 0);
    assert!(
        testing::play(1).is_empty(),
        "the output closes with the last buffer"
    );
}

#[test]
fn direct_sound_buffers_stop_at_their_end() {
    let _guard = speakers(true);
    let mut sound = null_mut();
    let created = win!("dsound.dll", "DirectSoundCreate8", (null() => *const Guid, &mut sound => *mut *mut c_void, null_mut() => *mut c_void) -> i32);
    assert_eq!(created, 0);
    let format = pcm(48_000, 1, 16);
    let buffer = create_buffer(sound, &buffer_description(0xE0, 8, format.as_ptr()));
    fill(buffer, &[8192, 8192, 8192, 8192]);
    assert_eq!(com!(buffer, 12, (0 => u32, 0 => u32, 0 => u32) -> i32), 0);
    assert_eq!(status(buffer), 1);
    let out = &testing::play(6)[0];
    assert!(out[..8].iter().all(|&sample| close(sample, 0.25)));
    assert!(out[8..].iter().all(|&sample| sample == 0.0));
    assert_eq!(status(buffer), 0);
    assert_eq!(position(buffer), (0, 0));

    // Duplicates share the sound but play on their own.
    let mut copy = null_mut();
    assert_eq!(
        com!(sound, 5, (buffer => *mut c_void, &mut copy => *mut *mut c_void) -> i32),
        0
    );
    assert_eq!(com!(copy, 13, (4 => u32) -> i32), 0);
    assert_eq!(com!(copy, 12, (0 => u32, 0 => u32, 0 => u32) -> i32), 0);
    let out = &testing::play(3)[0];
    assert!(out[..4].iter().all(|&sample| close(sample, 0.25)));
    assert!(out[4..].iter().all(|&sample| sample == 0.0));

    release(copy);
    release(buffer);
    release(sound);
}

#[test]
fn direct_sound_plays_what_was_unlocked() {
    let _guard = speakers(true);
    let mut sound = null_mut();
    let created = win!("dsound.dll", "DirectSoundCreate8", (null() => *const Guid, &mut sound => *mut *mut c_void, null_mut() => *mut c_void) -> i32);
    assert_eq!(created, 0);
    let format = pcm(48_000, 1, 16);
    let buffer = create_buffer(sound, &buffer_description(0xE0, 8, format.as_ptr()));
    // Playing, looping.
    assert_eq!(com!(buffer, 12, (0 => u32, 0 => u32, 1 => u32) -> i32), 0);
    let (mut first, mut first_bytes, mut second, mut second_bytes) =
        (null_mut::<u8>(), 0u32, null_mut::<u8>(), 0u32);
    // Bytes 4 to 8, then round to 0 to 2.
    assert_eq!(
        com!(buffer, 11, (4 => u32, 6 => u32, &mut first => *mut *mut u8, &mut first_bytes => *mut u32, &mut second => *mut *mut u8, &mut second_bytes => *mut u32, 0 => u32) -> i32),
        0
    );
    assert_eq!((first_bytes, second_bytes), (4, 2));
    unsafe {
        std::slice::from_raw_parts_mut(first as *mut i16, 2).fill(8192);
        std::slice::from_raw_parts_mut(second as *mut i16, 1).fill(8192);
    }
    // Locked memory is the game's until it unlocks it.
    assert!(testing::play(4)[0].iter().all(|&sample| sample == 0.0));
    // A pointer Lock didn't give is refused.
    let other = [0u8; 4];
    assert_eq!(
        com!(buffer, 19, (other.as_ptr() as *mut u8 => *mut u8, 4 => u32, null_mut() => *mut u8, 0 => u32) -> i32),
        0x8007_0057u32 as i32
    );
    assert_eq!(
        com!(buffer, 19, (first => *mut u8, first_bytes => u32, second => *mut u8, second_bytes => u32) -> i32),
        0
    );
    let out = &testing::play(4)[0];
    let expected = [0.25, 0.25, 0.0, 0.0, 0.25, 0.25, 0.25, 0.25];
    assert!(
        out.iter().zip(expected).all(|(&a, b)| close(a, b)),
        "{out:?}"
    );

    release(buffer);
    release(sound);
}

static CALLBACKS: Mutex<Vec<(u32, usize)>> = Mutex::new(Vec::new());

unsafe extern "win64" fn wave_callback(
    _handle: usize,
    message: u32,
    instance: usize,
    parameter: usize,
    _: usize,
) {
    assert_eq!(instance, 77);
    CALLBACKS.lock().unwrap().push((message, parameter));
}

fn header_flags(header: &[u8; 48]) -> u32 {
    unsafe { std::ptr::read_volatile(header[24..].as_ptr() as *const u32) }
}

#[test]
fn wave_out_plays_headers_in_order() {
    let _guard = speakers(true);
    CALLBACKS.lock().unwrap().clear();
    assert_eq!(win!("winmm.dll", "waveOutGetNumDevs", () -> u32), 1);
    let mut caps = [0u8; 84];
    assert_eq!(
        win!("winmm.dll", "waveOutGetDevCapsW", (u32::MAX as usize => usize, caps.as_mut_ptr() => *mut u8, 84 => u32) -> u32),
        0
    );
    assert_eq!(wide_text(caps[8..].as_ptr() as *const u16), "Test Speakers");

    let format = pcm(44_100, 2, 8);
    let mut handle = 0usize;
    // WAVE_FORMAT_QUERY only checks.
    assert_eq!(
        win!("winmm.dll", "waveOutOpen", (null_mut() => *mut usize, u32::MAX => u32, format.as_ptr() => *const u8, 0 => usize, 0 => usize, 1 => u32) -> u32),
        0
    );
    let bad = pcm(44_100, 2, 7);
    assert_eq!(
        win!("winmm.dll", "waveOutOpen", (&mut handle => *mut usize, 0 => u32, bad.as_ptr() => *const u8, 0 => usize, 0 => usize, 0 => u32) -> u32),
        32
    );
    // CALLBACK_FUNCTION
    let opened = win!("winmm.dll", "waveOutOpen", (&mut handle => *mut usize, u32::MAX => u32, format.as_ptr() => *const u8, wave_callback as *const () as usize => usize, 77 => usize, 0x30000 => u32) -> u32);
    assert_eq!(opened, 0);
    assert_eq!(CALLBACKS.lock().unwrap()[..], [(0x3BB, 0)], "WOM_OPEN");

    let first_data = [255u8, 128, 0, 128];
    let second_data = [192u8, 64];
    let mut first = [0u8; 48];
    let mut second = [0u8; 48];
    for (header, data) in [
        (&mut first, &first_data[..]),
        (&mut second, &second_data[..]),
    ] {
        header[..8].copy_from_slice(&(data.as_ptr() as usize).to_le_bytes());
        header[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        // Unprepared headers can't play.
        assert_eq!(
            win!("winmm.dll", "waveOutWrite", (handle => usize, header.as_mut_ptr() => *mut u8, 48 => u32) -> u32),
            34
        );
        assert_eq!(
            win!("winmm.dll", "waveOutPrepareHeader", (handle => usize, header.as_mut_ptr() => *mut u8, 48 => u32) -> u32),
            0
        );
        assert_eq!(
            win!("winmm.dll", "waveOutWrite", (handle => usize, header.as_mut_ptr() => *mut u8, 48 => u32) -> u32),
            0
        );
    }
    assert_eq!(header_flags(&first), 2 | 0x10, "prepared and queued");
    assert_eq!(
        win!("winmm.dll", "waveOutClose", (handle => usize) -> u32),
        33,
        "still playing"
    );

    let out = &testing::play(4)[0];
    let expected = [127.0 / 128.0, 0.0, -1.0, 0.0, 0.5, -0.5, 0.0, 0.0];
    assert!(
        out.iter().zip(expected).all(|(&a, b)| close(a, b)),
        "{out:?}"
    );
    assert_eq!(header_flags(&first), 2 | 1, "prepared and done");
    assert_eq!(header_flags(&second), 2 | 1);

    let mut time = [0u8; 12];
    time[..4].copy_from_slice(&4u32.to_le_bytes());
    assert_eq!(
        win!("winmm.dll", "waveOutGetPosition", (handle => usize, time.as_mut_ptr() => *mut u8, 12 => u32) -> u32),
        0
    );
    assert_eq!(read::<u32>(&time, 4), 6, "bytes played");

    // WOM_DONE comes from another thread, for each header in order.
    let deadline = Instant::now() + Duration::from_secs(5);
    while CALLBACKS.lock().unwrap().len() < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let done = [
        (0x3BD, first.as_ptr() as usize),
        (0x3BD, second.as_ptr() as usize),
    ];
    assert_eq!(CALLBACKS.lock().unwrap()[1..], done);

    for header in [&mut first, &mut second] {
        assert_eq!(
            win!("winmm.dll", "waveOutUnprepareHeader", (handle => usize, header.as_mut_ptr() => *mut u8, 48 => u32) -> u32),
            0
        );
    }
    assert_eq!(
        win!("winmm.dll", "waveOutClose", (handle => usize) -> u32),
        0
    );
    assert_eq!(
        CALLBACKS.lock().unwrap().last(),
        Some(&(0x3BC, 0)),
        "WOM_CLOSE"
    );
    assert_eq!(
        win!("winmm.dll", "waveOutClose", (handle => usize) -> u32),
        5,
        "closed"
    );
    assert_eq!(win!("winmm.dll", "waveInGetNumDevs", () -> u32), 0);
}

/// Converts `input` with an ACM stream from `source` to `target`.
fn acm_convert(source: &[u8], target: &[u8], input: &[u8], room: usize) -> Vec<u8> {
    let mut stream = 0usize;
    let opened = win!("msacm32.dll", "acmStreamOpen", (&mut stream => *mut usize, 0 => usize, source.as_ptr() => *const u8, target.as_ptr() => *const u8, null() => *const u8, 0 => usize, 0 => usize, 0 => u32) -> u32);
    assert_eq!(opened, 0);
    let mut output = vec![0u8; room];
    let mut header = [0u8; 128];
    header[..4].copy_from_slice(&128u32.to_le_bytes());
    header[16..24].copy_from_slice(&(input.as_ptr() as usize).to_le_bytes());
    header[24..28].copy_from_slice(&(input.len() as u32).to_le_bytes());
    header[40..48].copy_from_slice(&(output.as_mut_ptr() as usize).to_le_bytes());
    header[48..52].copy_from_slice(&(room as u32).to_le_bytes());
    assert_eq!(
        win!("msacm32.dll", "acmStreamConvert", (stream => usize, header.as_mut_ptr() => *mut u8, 0 => u32) -> u32),
        514,
        "unprepared"
    );
    assert_eq!(
        win!("msacm32.dll", "acmStreamPrepareHeader", (stream => usize, header.as_mut_ptr() => *mut u8, 0 => u32) -> u32),
        0
    );
    assert_eq!(
        win!("msacm32.dll", "acmStreamConvert", (stream => usize, header.as_mut_ptr() => *mut u8, 0 => u32) -> u32),
        0
    );
    assert_ne!(read::<u32>(&header, 4) & 0x10000, 0, "done");
    assert_eq!(
        win!("msacm32.dll", "acmStreamUnprepareHeader", (stream => usize, header.as_mut_ptr() => *mut u8, 0 => u32) -> u32),
        0
    );
    assert_eq!(
        win!("msacm32.dll", "acmStreamClose", (stream => usize, 0 => u32) -> u32),
        0
    );
    output.truncate(read::<u32>(&header, 52) as usize);
    output
}

fn samples(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect()
}

#[test]
fn acm_converts_pcm() {
    let _guard = speakers(true);
    let source = pcm(22_050, 1, 8);
    let target = pcm(22_050, 2, 16);
    let output = acm_convert(&source, &target, &[128, 255, 0], 100);
    assert_eq!(samples(&output), [0, 0, 32512, 32512, -32768, -32768]);

    // Different rates aren't possible, and QUERY just checks.
    let other = pcm(44_100, 2, 16);
    let query = |target: &[u8]| win!("msacm32.dll", "acmStreamOpen", (null_mut() => *mut usize, 0 => usize, source.as_ptr() => *const u8, target.as_ptr() => *const u8, null() => *const u8, 0 => usize, 0 => usize, 1 => u32) -> u32);
    assert_eq!(query(&target), 0);
    assert_eq!(query(&other), 512);
}

/// An ADPCM WAVEFORMATEX with the extra bytes after it.
fn adpcm_format(tag: u16, channels: u16, block: u16, extra: &[u8]) -> Vec<u8> {
    let mut format = pcm(8000, channels, 4);
    format[0..2].copy_from_slice(&tag.to_le_bytes());
    format[12..14].copy_from_slice(&block.to_le_bytes());
    format[16..18].copy_from_slice(&(extra.len() as u16).to_le_bytes());
    format.extend_from_slice(extra);
    format
}

#[test]
fn acm_decodes_ima_adpcm() {
    let _guard = speakers(true);
    // One mono block: 4 header bytes, then 4 bytes of 8 samples: 9 samples.
    let source = adpcm_format(0x11, 1, 8, &9u16.to_le_bytes());
    let target = pcm(8000, 1, 16);
    let mut suggested = [0u8; 18];
    assert_eq!(
        win!("msacm32.dll", "acmFormatSuggest", (0 => usize, source.as_ptr() => *const u8, suggested.as_mut_ptr() => *mut u8, 18 => u32, 0 => u32) -> u32),
        0
    );
    assert_eq!(suggested.to_vec(), target);
    let mut size = 0u32;
    let mut stream = 0usize;
    win!("msacm32.dll", "acmStreamOpen", (&mut stream => *mut usize, 0 => usize, source.as_ptr() => *const u8, target.as_ptr() => *const u8, null() => *const u8, 0 => usize, 0 => usize, 0 => u32) -> u32);
    assert_eq!(
        win!("msacm32.dll", "acmStreamSize", (stream => usize, 8 => u32, &mut size => *mut u32, 0 => u32) -> u32),
        0
    );
    assert_eq!(size, 18);
    win!("msacm32.dll", "acmStreamClose", (stream => usize, 0 => u32) -> u32);

    // Starting at 1000 with step 7: nibble 7 adds 11 (step 16 next), 7 adds
    // 30 (step 34 next), then 0 adds 34 >> 3 = 4 and the step falls to 31.
    let block = [0xE8, 0x03, 0, 0, 0x77, 0x00, 0x00, 0x00];
    let output = acm_convert(&source, &target, &block, 100);
    assert_eq!(
        samples(&output),
        [1000, 1011, 1041, 1045, 1048, 1051, 1054, 1056, 1058]
    );
}

#[test]
fn acm_decodes_microsoft_adpcm() {
    let _guard = speakers(true);
    // One mono block: predictor 0 (256, 0), delta 16, then the newest sample
    // 100 and the one before it 50, then one byte of two nibbles.
    let mut extra = Vec::new();
    extra.extend(4u16.to_le_bytes());
    extra.extend(7u16.to_le_bytes());
    for (first, second) in [
        (256i16, 0i16),
        (512, -256),
        (0, 0),
        (192, 64),
        (240, 0),
        (460, -208),
        (392, -232),
    ] {
        extra.extend(first.to_le_bytes());
        extra.extend(second.to_le_bytes());
    }
    let source = adpcm_format(2, 1, 8, &extra);
    let target = pcm(8000, 1, 16);
    let block = [0, 16, 0, 100, 0, 50, 0, 0x2F];
    let output = acm_convert(&source, &target, &block, 100);
    // Nibble 2: 100 + 2 * 16 = 132, delta stays 16 (230 * 16 / 256 = 14 -> 16).
    // Nibble -1: 132 - 16 = 116.
    assert_eq!(samples(&output), [50, 100, 132, 116]);
}

#[test]
fn timers_and_thread_priorities() {
    let _guard = speakers(true);
    let before = win!("winmm.dll", "timeGetTime", () -> u32);
    std::thread::sleep(Duration::from_millis(20));
    let after = win!("winmm.dll", "timeGetTime", () -> u32);
    assert!(
        (15..1000).contains(&after.wrapping_sub(before)),
        "{before} {after}"
    );
    assert_eq!(win!("winmm.dll", "timeBeginPeriod", (1 => u32) -> u32), 0);
    assert_eq!(win!("winmm.dll", "timeEndPeriod", (1 => u32) -> u32), 0);
    assert_eq!(win!("winmm.dll", "timeBeginPeriod", (0 => u32) -> u32), 97);

    let mut index = 0u32;
    let task = win!("avrt.dll", "AvSetMmThreadCharacteristicsA", (c"Pro Audio".as_ptr() => *const std::ffi::c_char, &mut index => *mut u32) -> usize);
    assert_ne!(task, 0);
    assert_ne!(index, 0);
    assert_eq!(
        win!("avrt.dll", "AvRevertMmThreadCharacteristics", (task => usize) -> i32),
        1
    );
}

#[test]
fn real_speakers_play_silence() {
    let _guard = speakers(false);
    let enumerator = create(
        guid(CLSID_MM_DEVICE_ENUMERATOR),
        guid(IID_IMM_DEVICE_ENUMERATOR),
    );
    let mut device = null_mut();
    let found = com!(enumerator, 4, (0 => u32, 0 => u32, &mut device => *mut *mut c_void) -> i32);
    release(enumerator);
    if found != 0 {
        eprintln!("This Mac has no sound output, so this test can't check CoreAudio.");
        return;
    }
    let client = audio_client(device);
    let format = mix_format(client);
    assert!(read::<u32>(&format, 4) >= 8000);
    assert_eq!(
        com!(client, 3, (0 => u32, 0 => u32, 2_000_000 => i64, 0 => i64, format.as_ptr() => *const u8, null() => *const Guid) -> i32),
        0
    );
    let mut frames = 0u32;
    assert_eq!(com!(client, 4, (&mut frames => *mut u32) -> i32), 0);
    let render = get_service(client, IID_IAUDIO_RENDER_CLIENT);
    let mut buffer: *mut u8 = null_mut();
    assert_eq!(
        com!(render, 3, (frames => u32, &mut buffer => *mut *mut u8) -> i32),
        0
    );
    // AUDCLNT_BUFFERFLAGS_SILENT
    assert_eq!(com!(render, 4, (frames => u32, 2 => u32) -> i32), 0);
    assert_eq!(padding(client), frames);

    // CoreAudio takes the silence as it plays.
    assert_eq!(com!(client, 10, () -> i32), 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while padding(client) == frames && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(padding(client) < frames, "CoreAudio never asked for sound");
    assert_eq!(com!(client, 11, () -> i32), 0);

    release(render);
    release(client);
    release(device);
}
