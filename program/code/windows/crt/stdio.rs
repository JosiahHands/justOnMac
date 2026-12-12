//! `FILE` streams, and the file system.
//!
//! The game's std::basic_filebuf reads and writes a `FILE`'s buffer itself,
//! through its `_ptr`, `_cnt` and `_base` fields, as Visual C++ 2010's
//! headers do. So streams keep Visual C++'s layout and its rules for them:
//! when reading, `_ptr` is the next byte and `_cnt` how many are left; when
//! writing, `_ptr` is where the next byte goes and `_cnt` how much room is
//! left. Text mode turns "\r\n" into "\n" when reading, and back when
//! writing, below the buffer.
//!
//! stdout and stderr go to the game's log. stdin is always at its end.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use super::{
    EACCES, EBADF, EINVAL, ENOENT, ERANGE, Lock, Shared, c_bytes, errno_for, invalid_parameter,
    mac_path, malloc, named, set_errno, text, w_text, w_units, windows,
};

/// Visual C++'s FILE.
#[repr(C)]
pub(super) struct File {
    ptr: *mut u8,
    cnt: i32,
    base: *mut u8,
    flag: i32,
    file: i32,
    charbuf: i32,
    bufsiz: i32,
    tmpfname: *mut u8,
}

impl File {
    const EMPTY: File = File {
        ptr: std::ptr::null_mut(),
        cnt: 0,
        base: std::ptr::null_mut(),
        flag: 0,
        file: -1,
        charbuf: 0,
        bufsiz: 0,
        tmpfname: std::ptr::null_mut(),
    };
}

const IOREAD: i32 = 0x1;
const IOWRT: i32 = 0x2;
const IONBF: i32 = 0x4;
const IOMYBUF: i32 = 0x8;
const IOEOF: i32 = 0x10;
const IOERR: i32 = 0x20;
const IORW: i32 = 0x80;
const IOYOURBUF: i32 = 0x100;
const IOSETVBUF: i32 = 0x400;
const BUFSIZ: usize = 4096;
const EOF: i32 = -1;

/// `_fmode`: _O_BINARY makes files binary unless their mode says text.
pub(super) static FMODE: Shared<i32> = Shared::new(0);
const O_BINARY: i32 = 0x8000;

enum Target {
    File(fs::File),
    /// stdin.
    Input,
    /// stdout or stderr: the name, and the line so far.
    Output(&'static str, Vec<u8>),
    Closed,
}

/// What a stream has besides its FILE.
struct Inner {
    target: Target,
    text: bool,
    buffer: Option<Box<[u8]>>,
    /// In text mode, where each byte in the read buffer came from in the
    /// file, and where the buffer's bytes ended.
    map: Vec<u64>,
    map_end: u64,
}

struct Stream {
    lock: Lock,
    inner: UnsafeCell<Inner>,
}

unsafe impl Sync for Stream {}
unsafe impl Send for Stream {}

impl Stream {
    fn new(target: Target, text: bool) -> Arc<Self> {
        let inner = Inner {
            target,
            text,
            buffer: None,
            map: Vec::new(),
            map_end: 0,
        };
        Arc::new(Stream {
            lock: Lock::new(),
            inner: UnsafeCell::new(inner),
        })
    }
}

impl Inner {
    fn read_raw(&mut self, buffer: &mut [u8]) -> Option<usize> {
        match &mut self.target {
            Target::File(file) => loop {
                match file.read(buffer) {
                    Ok(n) => return Some(n),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return None,
                }
            },
            Target::Input => Some(0),
            _ => None,
        }
    }

    fn write_raw(&mut self, data: &[u8]) -> bool {
        let translated: Vec<u8>;
        let data = match self.text && data.contains(&b'\n') {
            true => {
                let mut with_returns = Vec::with_capacity(data.len() + data.len() / 8);
                for &byte in data {
                    if byte == b'\n' {
                        with_returns.push(b'\r');
                    }
                    with_returns.push(byte);
                }
                translated = with_returns;
                &translated
            }
            false => data,
        };
        match &mut self.target {
            Target::File(file) => file.write_all(data).is_ok(),
            Target::Output(name, line) => {
                line.extend_from_slice(data);
                while let Some(end) = line.iter().position(|&b| b == b'\n') {
                    let text = text(&line.drain(..=end).collect::<Vec<u8>>());
                    crate::log!("{name}: {}", text.trim_end());
                }
                true
            }
            _ => false,
        }
    }

    fn position(&mut self) -> u64 {
        match &mut self.target {
            Target::File(file) => file.stream_position().unwrap_or(0),
            _ => 0,
        }
    }

    /// Whether fclose has closed it. Its FILE may be freed then.
    fn closed(&self) -> bool {
        matches!(self.target, Target::Closed)
    }

    fn seek(&mut self, to: SeekFrom) -> Option<u64> {
        match &mut self.target {
            Target::File(file) => file.seek(to).ok(),
            Target::Input | Target::Output(..) => Some(0),
            Target::Closed => None,
        }
    }
}

static STANDARD: Shared<[File; 3]> = Shared::new([File::EMPTY; 3]);
static NEXT_NUMBER: AtomicI32 = AtomicI32::new(3);

type Streams = Mutex<HashMap<usize, Arc<Stream>>>;

fn streams() -> &'static Streams {
    static STREAMS: OnceLock<Streams> = OnceLock::new();
    STREAMS.get_or_init(|| {
        let standard = STANDARD.get().cast::<File>();
        let mut map = HashMap::new();
        let targets = [
            (IOREAD, Target::Input),
            (IOWRT | IONBF, Target::Output("stdout", Vec::new())),
            (IOWRT | IONBF, Target::Output("stderr", Vec::new())),
        ];
        for (i, (flag, target)) in targets.into_iter().enumerate() {
            unsafe {
                let file = standard.add(i);
                *file = File {
                    flag,
                    file: i as i32,
                    ..File::EMPTY
                };
                map.insert(file as usize, Stream::new(target, false));
            }
        }
        Mutex::new(map)
    })
}

fn stream(file: *mut File) -> Option<Arc<Stream>> {
    streams()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(file as usize))
        .cloned()
}

pub(super) fn stdout() -> *mut File {
    streams();
    unsafe { STANDARD.get().cast::<File>().add(1) }
}

/// Runs `op` with the stream locked, or returns `failed` if `file` isn't
/// an open stream.
unsafe fn with<R>(file: *mut File, failed: R, op: impl FnOnce(&mut File, &mut Inner) -> R) -> R {
    let Some(stream) = stream(file) else {
        set_errno(EINVAL);
        invalid_parameter();
        return failed;
    };
    stream.lock.lock();
    // Another thread may have closed it while this one waited.
    if (*stream.inner.get()).closed() {
        stream.lock.unlock();
        set_errno(EINVAL);
        invalid_parameter();
        return failed;
    }
    let result = op(&mut *file, &mut *stream.inner.get());
    stream.lock.unlock();
    result
}

fn unbuffered(file: &File) -> bool {
    file.flag & IONBF != 0
}

/// Gives a stream its buffer.
fn get_buffer(file: &mut File, inner: &mut Inner) {
    if unbuffered(file) {
        file.base = (&raw mut file.charbuf).cast();
        file.bufsiz = 1;
    } else {
        let mut buffer = vec![0; BUFSIZ].into_boxed_slice();
        file.base = buffer.as_mut_ptr();
        file.bufsiz = BUFSIZ as i32;
        file.flag |= IOMYBUF;
        inner.buffer = Some(buffer);
    }
    file.ptr = file.base;
    file.cnt = 0;
}

/// Reads into an empty buffer.
unsafe fn fill(file: &mut File, inner: &mut Inner) -> Option<usize> {
    let size = file.bufsiz as usize;
    let buffer = std::slice::from_raw_parts_mut(file.base, size);
    file.ptr = file.base;
    file.cnt = 0;
    if !inner.text {
        let n = inner.read_raw(buffer)?;
        file.cnt = n as i32;
        return Some(n);
    }
    let start = inner.position();
    let mut raw = vec![0; size];
    let n = inner.read_raw(&mut raw)?;
    raw.truncate(n);
    inner.map.clear();
    let mut end = start + n as u64;
    let mut out = 0;
    let mut k = 0;
    while k < raw.len() {
        let mut byte = raw[k];
        let from = start + k as u64;
        if byte == b'\r' {
            if k + 1 < raw.len() {
                if raw[k + 1] == b'\n' {
                    byte = b'\n';
                    k += 1;
                }
            } else {
                // A \r at the end: see if \n follows.
                let mut next = [0];
                match inner.read_raw(&mut next) {
                    Some(1) if next[0] == b'\n' => {
                        byte = b'\n';
                        end += 1;
                    }
                    Some(1) => {
                        inner.seek(SeekFrom::Current(-1));
                    }
                    _ => {}
                }
            }
        }
        buffer[out] = byte;
        inner.map.push(from);
        out += 1;
        k += 1;
    }
    inner.map_end = end;
    file.cnt = out as i32;
    Some(out)
}

/// The position in the file, counting what's in the buffer.
unsafe fn tell(file: &File, inner: &mut Inner) -> i64 {
    let position = inner.position() as i64;
    if file.base.is_null() || file.ptr.is_null() {
        return position;
    }
    let used = file.ptr.offset_from(file.base).max(0) as usize;
    if file.flag & IOREAD != 0 {
        if file.cnt <= 0 {
            return position;
        }
        if inner.text {
            return inner.map.get(used).copied().unwrap_or(inner.map_end) as i64;
        }
        return position - file.cnt as i64;
    }
    if file.flag & IOWRT != 0 && !unbuffered(file) {
        let pending = std::slice::from_raw_parts(file.base, used);
        let added = if inner.text {
            pending.iter().filter(|&&b| b == b'\n').count()
        } else {
            0
        };
        return position + (used + added) as i64;
    }
    position
}

/// Visual C++'s `_flush`: writes what's waiting, and empties the buffer.
/// That throws away what was read ahead, as Visual C++ 2010 does.
unsafe fn flush(file: &mut File, inner: &mut Inner) -> bool {
    let mut ok = true;
    if file.flag & (IOREAD | IOWRT) == IOWRT && !file.base.is_null() && !unbuffered(file) {
        let n = file.ptr.offset_from(file.base).max(0) as usize;
        if n == 0 || inner.write_raw(std::slice::from_raw_parts(file.base, n)) {
            if file.flag & IORW != 0 {
                file.flag &= !IOWRT;
            }
        } else {
            file.flag |= IOERR;
            ok = false;
        }
    }
    file.ptr = file.base;
    file.cnt = 0;
    inner.map.clear();
    ok
}

unsafe fn seek(file: &mut File, inner: &mut Inner, offset: i64, whence: i32) -> i32 {
    if !(0..=2).contains(&whence) || file.flag == 0 {
        set_errno(EINVAL);
        return -1;
    }
    file.flag &= !IOEOF;
    let (offset, whence) = match whence {
        1 => (offset + tell(file, inner), 0),
        _ => (offset, whence),
    };
    flush(file, inner);
    if file.flag & IORW != 0 {
        file.flag &= !(IOWRT | IOREAD);
    }
    let to = match whence {
        0 => match u64::try_from(offset) {
            Ok(offset) => SeekFrom::Start(offset),
            Err(_) => {
                set_errno(EINVAL);
                return -1;
            }
        },
        _ => SeekFrom::End(offset),
    };
    match inner.seek(to) {
        Some(_) => 0,
        None => {
            set_errno(EINVAL);
            -1
        }
    }
}

/// Gets a stream ready to read. False if it's writing.
fn prepare_read(file: &mut File, inner: &mut Inner) -> bool {
    if file.flag & (IOREAD | IOWRT | IORW) == 0 {
        return false;
    }
    if file.flag & IOWRT != 0 {
        file.flag |= IOERR;
        return false;
    }
    file.flag |= IOREAD;
    if file.base.is_null() {
        get_buffer(file, inner);
    }
    true
}

unsafe fn take(file: &mut File) -> i32 {
    file.cnt -= 1;
    let c = *file.ptr;
    file.ptr = file.ptr.add(1);
    c as i32
}

unsafe fn getc(file: &mut File, inner: &mut Inner) -> i32 {
    if file.cnt > 0 && !file.ptr.is_null() {
        return take(file);
    }
    if !prepare_read(file, inner) {
        return EOF;
    }
    match fill(file, inner) {
        Some(0) => {
            file.flag |= IOEOF;
            EOF
        }
        None => {
            file.flag |= IOERR;
            EOF
        }
        Some(_) => take(file),
    }
}

unsafe fn read(file: &mut File, inner: &mut Inner, out: &mut [u8]) -> usize {
    let mut done = 0;
    while done < out.len() {
        if file.cnt > 0 && !file.ptr.is_null() && file.flag & IOREAD != 0 {
            let n = (file.cnt as usize).min(out.len() - done);
            out[done..done + n].copy_from_slice(std::slice::from_raw_parts(file.ptr, n));
            file.ptr = file.ptr.add(n);
            file.cnt -= n as i32;
            done += n;
            continue;
        }
        if !prepare_read(file, inner) {
            break;
        }
        let rest = out.len() - done;
        let size = file.bufsiz as usize;
        let got = if !inner.text && size > 1 && rest >= size {
            // Big reads skip the buffer.
            inner
                .read_raw(&mut out[done..done + rest - rest % size])
                .inspect(|&n| done += n)
        } else {
            fill(file, inner)
        };
        match got {
            Some(0) => {
                file.flag |= IOEOF;
                break;
            }
            None => {
                file.flag |= IOERR;
                break;
            }
            Some(_) => {}
        }
    }
    done
}

/// Gets a stream ready to write, as Visual C++'s `_flsbuf` does. A stream
/// that was reading can only switch at its end.
fn prepare_write(file: &mut File, inner: &mut Inner) -> bool {
    if file.flag & (IOWRT | IORW) == 0 {
        set_errno(EBADF);
        file.flag |= IOERR;
        return false;
    }
    if file.flag & IOREAD != 0 {
        file.cnt = 0;
        if file.flag & IOEOF == 0 {
            file.flag |= IOERR;
            return false;
        }
        file.ptr = file.base;
        file.flag &= !IOREAD;
    }
    if file.flag & IOWRT == 0 || file.base.is_null() {
        file.flag |= IOWRT;
        file.flag &= !IOEOF;
        if file.base.is_null() {
            get_buffer(file, inner);
        }
        file.ptr = file.base;
        file.cnt = if unbuffered(file) { 0 } else { file.bufsiz };
    }
    true
}

/// Writes what's in the buffer, leaving it empty and ready.
unsafe fn flush_pending(file: &mut File, inner: &mut Inner) -> bool {
    let n = file.ptr.offset_from(file.base).max(0) as usize;
    let ok = n == 0 || inner.write_raw(std::slice::from_raw_parts(file.base, n));
    file.ptr = file.base;
    file.cnt = file.bufsiz;
    if !ok {
        file.flag |= IOERR;
    }
    ok
}

unsafe fn putc(c: u8, file: &mut File, inner: &mut Inner) -> i32 {
    if file.flag & IOWRT != 0 && file.cnt > 0 && !file.ptr.is_null() {
        *file.ptr = c;
        file.ptr = file.ptr.add(1);
        file.cnt -= 1;
        return c as i32;
    }
    if !prepare_write(file, inner) {
        return EOF;
    }
    if unbuffered(file) {
        if inner.write_raw(&[c]) {
            return c as i32;
        }
        file.flag |= IOERR;
        return EOF;
    }
    if file.cnt <= 0 && !flush_pending(file, inner) {
        return EOF;
    }
    *file.ptr = c;
    file.ptr = file.ptr.add(1);
    file.cnt -= 1;
    c as i32
}

unsafe fn write(file: &mut File, inner: &mut Inner, data: &[u8]) -> usize {
    if data.is_empty() || !prepare_write(file, inner) {
        return 0;
    }
    if unbuffered(file) {
        if inner.write_raw(data) {
            return data.len();
        }
        file.flag |= IOERR;
        return 0;
    }
    let mut done = 0;
    while done < data.len() {
        if file.cnt > 0 {
            let n = (file.cnt as usize).min(data.len() - done);
            file.ptr.copy_from_nonoverlapping(data[done..].as_ptr(), n);
            file.ptr = file.ptr.add(n);
            file.cnt -= n as i32;
            done += n;
            continue;
        }
        if !flush_pending(file, inner) {
            break;
        }
        // Big writes skip the buffer.
        let rest = data.len() - done;
        let size = file.bufsiz as usize;
        if rest >= size {
            let n = rest - rest % size;
            if !inner.write_raw(&data[done..done + n]) {
                file.flag |= IOERR;
                break;
            }
            done += n;
        }
    }
    done
}

/// Writes all of `data` to a stream, for printf and its kin.
pub(super) unsafe fn write_bytes(file: *mut File, data: &[u8]) -> bool {
    with(file, false, |file, inner| {
        data.is_empty() || write(file, inner, data) == data.len()
    })
}

/// Flushes every stream, for exit.
pub(super) unsafe fn flush_all() -> i32 {
    let all: Vec<(usize, Arc<Stream>)> = streams()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(&file, stream)| (file, stream.clone()))
        .collect();
    let mut count = 0;
    for (file, stream) in all {
        stream.lock.lock();
        let inner = &mut *stream.inner.get();
        // fclose may have freed the FILE since the list was made.
        if !inner.closed() {
            let file = &mut *(file as *mut File);
            if file.flag & IOWRT != 0 {
                flush(file, inner);
            }
            count += 1;
        }
        stream.lock.unlock();
    }
    count
}

struct Mode {
    options: OpenOptions,
    flag: i32,
    text: bool,
}

/// Reads an fopen mode, such as "rb" or "w+t, ccs=UTF-8".
fn parse_mode(mode: &[u8]) -> Option<Mode> {
    let mut chars = mode.iter().copied().skip_while(|&c| c == b' ');
    let kind = chars.next()?;
    let mut plus = false;
    let mut text = unsafe { *FMODE.get() } & O_BINARY == 0;
    for c in chars {
        match c {
            b'+' => plus = true,
            b't' => text = true,
            b'b' => text = false,
            b'c' | b'n' | b'S' | b'R' | b'T' | b'D' | b'N' | b' ' => {}
            b',' => break,
            _ => return None,
        }
    }
    let mut options = OpenOptions::new();
    let flag = match kind {
        b'r' => {
            options.read(true).write(plus);
            IOREAD
        }
        b'w' => {
            options.write(true).create(true).truncate(true).read(plus);
            IOWRT
        }
        b'a' => {
            options.append(true).create(true).read(plus);
            IOWRT
        }
        _ => return None,
    };
    Some(Mode {
        options,
        flag: if plus { IORW } else { flag },
        text,
    })
}

fn new_stream(target: Target, flag: i32, text: bool) -> *mut File {
    let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
    let file = Box::into_raw(Box::new(File {
        flag,
        file: number,
        ..File::EMPTY
    }));
    let stream = Stream::new(target, text);
    streams()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(file as usize, stream);
    file
}

/// Opens a file, like fopen.
pub(super) unsafe fn open(path: &str, mode: &[u8]) -> *mut File {
    let Some(mode) = parse_mode(mode).filter(|_| !path.is_empty()) else {
        set_errno(EINVAL);
        invalid_parameter();
        return std::ptr::null_mut();
    };
    let mac = mac_path(path);
    if mac.is_dir() {
        set_errno(EACCES);
        return std::ptr::null_mut();
    }
    match mode.options.open(&mac) {
        Ok(file) => new_stream(Target::File(file), mode.flag, mode.text),
        Err(error) => {
            set_errno(errno_for(&error));
            std::ptr::null_mut()
        }
    }
}

unsafe extern "win64" fn fopen(path: *const u8, mode: *const u8) -> *mut File {
    open(&text(c_bytes(path)), c_bytes(mode))
}

unsafe extern "win64" fn wfopen(path: *const u16, mode: *const u16) -> *mut File {
    open(&w_text(w_units(path)), w_text(w_units(mode)).as_bytes())
}

unsafe fn open_into(result: *mut *mut File, file: impl FnOnce() -> *mut File) -> i32 {
    if result.is_null() {
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    super::ERRNO.set(0);
    *result = file();
    match (*result).is_null() {
        true => super::ERRNO.get().max(1),
        false => 0,
    }
}

unsafe extern "win64" fn fopen_s(result: *mut *mut File, path: *const u8, mode: *const u8) -> i32 {
    open_into(result, || fopen(path, mode))
}

unsafe extern "win64" fn wfopen_s(
    result: *mut *mut File,
    path: *const u16,
    mode: *const u16,
) -> i32 {
    open_into(result, || wfopen(path, mode))
}

unsafe extern "win64" fn tmpfile() -> *mut File {
    static COUNT: AtomicI32 = AtomicI32::new(0);
    for _ in 0..100 {
        let name = format!(
            "justonmac-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path);
        if let Ok(file) = opened {
            let _ = fs::remove_file(&path);
            return new_stream(Target::File(file), IORW, false);
        }
    }
    set_errno(EACCES);
    std::ptr::null_mut()
}

pub(super) unsafe extern "win64" fn fclose(file: *mut File) -> i32 {
    let Some(stream) = stream(file) else {
        set_errno(EINVAL);
        invalid_parameter();
        return EOF;
    };
    // It stays listed until it's locked, so a thread that holds it with
    // _lock_file can still find it to unlock it.
    stream.lock.lock();
    let inner = &mut *stream.inner.get();
    if inner.closed() {
        stream.lock.unlock();
        set_errno(EINVAL);
        invalid_parameter();
        return EOF;
    }
    {
        let mut streams = streams().lock().unwrap_or_else(|e| e.into_inner());
        if streams
            .get(&(file as usize))
            .is_some_and(|listed| Arc::ptr_eq(listed, &stream))
        {
            streams.remove(&(file as usize));
        }
    }
    let ok = (*file).flag & IOWRT == 0 || flush(&mut *file, inner);
    inner.target = Target::Closed;
    inner.buffer = None;
    let standard = STANDARD.get().cast::<File>();
    let is_standard = (0..3).any(|i| standard.add(i) == file);
    *file = File::EMPTY;
    stream.lock.unlock();
    if !is_standard {
        drop(Box::from_raw(file));
    }
    if ok { 0 } else { EOF }
}

unsafe extern "win64" fn feof(file: *mut File) -> i32 {
    with(file, 0, |file, _| file.flag & IOEOF)
}

unsafe extern "win64" fn ferror(file: *mut File) -> i32 {
    with(file, 0, |file, _| file.flag & IOERR)
}

pub(super) unsafe extern "win64" fn fflush(file: *mut File) -> i32 {
    if file.is_null() {
        flush_all();
        return 0;
    }
    with(
        file,
        EOF,
        |file, inner| if flush(file, inner) { 0 } else { EOF },
    )
}

pub(super) unsafe extern "win64" fn fgetc(file: *mut File) -> i32 {
    with(file, EOF, |file, inner| getc(file, inner))
}

unsafe extern "win64" fn fgets(buffer: *mut u8, count: i32, file: *mut File) -> *mut u8 {
    if buffer.is_null() || count <= 0 {
        set_errno(EINVAL);
        invalid_parameter();
        return std::ptr::null_mut();
    }
    with(file, std::ptr::null_mut(), |file, inner| {
        let mut i = 0;
        while i + 1 < count as usize {
            let c = getc(file, inner);
            if c == EOF {
                if i == 0 {
                    return std::ptr::null_mut();
                }
                break;
            }
            *buffer.add(i) = c as u8;
            i += 1;
            if c == b'\n' as i32 {
                break;
            }
        }
        *buffer.add(i) = 0;
        buffer
    })
}

pub(super) unsafe extern "win64" fn fputc(c: i32, file: *mut File) -> i32 {
    with(file, EOF, |file, inner| putc(c as u8, file, inner))
}

unsafe extern "win64" fn fputs(string: *const u8, file: *mut File) -> i32 {
    if write_bytes(file, c_bytes(string)) {
        0
    } else {
        EOF
    }
}

pub(super) unsafe extern "win64" fn fread(
    buffer: *mut u8,
    size: usize,
    count: usize,
    file: *mut File,
) -> usize {
    let Some(total) = size.checked_mul(count).filter(|&total| total > 0) else {
        return 0;
    };
    let out = std::slice::from_raw_parts_mut(buffer, total);
    with(file, 0, |file, inner| read(file, inner, out) / size)
}

pub(super) unsafe extern "win64" fn fwrite(
    buffer: *const u8,
    size: usize,
    count: usize,
    file: *mut File,
) -> usize {
    let Some(total) = size.checked_mul(count).filter(|&total| total > 0) else {
        return 0;
    };
    let data = std::slice::from_raw_parts(buffer, total);
    with(file, 0, |file, inner| write(file, inner, data) / size)
}

unsafe extern "win64" fn fseek(file: *mut File, offset: i32, whence: i32) -> i32 {
    with(file, -1, |file, inner| {
        seek(file, inner, offset as i64, whence)
    })
}

pub(super) unsafe extern "win64" fn fseeki64(file: *mut File, offset: i64, whence: i32) -> i32 {
    with(file, -1, |file, inner| seek(file, inner, offset, whence))
}

unsafe extern "win64" fn ftell(file: *mut File) -> i32 {
    match ftelli64(file) {
        position if position > i32::MAX as i64 => {
            set_errno(EINVAL);
            -1
        }
        position => position as i32,
    }
}

pub(super) unsafe extern "win64" fn ftelli64(file: *mut File) -> i64 {
    with(file, -1, |file, inner| tell(file, inner))
}

unsafe extern "win64" fn fgetpos(file: *mut File, position: *mut i64) -> i32 {
    match ftelli64(file) {
        -1 => -1,
        now => {
            *position = now;
            0
        }
    }
}

unsafe extern "win64" fn fsetpos(file: *mut File, position: *const i64) -> i32 {
    fseeki64(file, *position, 0)
}

unsafe extern "win64" fn rewind(file: *mut File) {
    with(file, (), |file, inner| {
        seek(file, inner, 0, 0);
        file.flag &= !(IOERR | IOEOF);
    })
}

pub(super) unsafe extern "win64" fn ungetc(c: i32, file: *mut File) -> i32 {
    with(file, EOF, |file, inner| {
        let reading = file.flag & IOREAD != 0 || (file.flag & IORW != 0 && file.flag & IOWRT == 0);
        if c == EOF || !reading {
            return EOF;
        }
        if file.base.is_null() {
            get_buffer(file, inner);
        }
        if file.ptr == file.base {
            if file.cnt > 0 {
                return EOF;
            }
            file.ptr = file.ptr.add(1);
            if inner.text {
                let position = inner.position();
                inner.map = vec![position.saturating_sub(1)];
                inner.map_end = position;
            }
        }
        file.ptr = file.ptr.sub(1);
        *file.ptr = c as u8;
        file.cnt += 1;
        file.flag &= !IOEOF;
        file.flag |= IOREAD;
        c & 0xff
    })
}

unsafe extern "win64" fn setvbuf(file: *mut File, buffer: *mut u8, mode: i32, size: usize) -> i32 {
    const IOFBF: i32 = 0;
    const IOLBF: i32 = 0x40;
    if !matches!(mode, IOFBF | IOLBF | IONBF)
        || (mode != IONBF && !(2..=i32::MAX as usize).contains(&size))
    {
        set_errno(EINVAL);
        invalid_parameter();
        return -1;
    }
    with(file, -1, |file, inner| {
        flush(file, inner);
        inner.buffer = None;
        file.flag &= !(IOMYBUF | IOYOURBUF | IONBF | IOSETVBUF);
        if mode == IONBF {
            file.flag |= IONBF;
            file.base = (&raw mut file.charbuf).cast();
            file.bufsiz = 1;
        } else if buffer.is_null() {
            let mut own = vec![0; size & !1].into_boxed_slice();
            file.base = own.as_mut_ptr();
            file.bufsiz = own.len() as i32;
            file.flag |= IOMYBUF | IOSETVBUF;
            inner.buffer = Some(own);
        } else {
            file.base = buffer;
            file.bufsiz = (size & !1) as i32;
            file.flag |= IOYOURBUF | IOSETVBUF;
        }
        file.ptr = file.base;
        file.cnt = 0;
        0
    })
}

unsafe extern "win64" fn fileno(file: *mut File) -> i32 {
    with(file, -1, |file, _| file.file)
}

unsafe extern "win64" fn isatty(_: i32) -> i32 {
    0
}

unsafe extern "win64" fn lock_file(file: *mut File) {
    if let Some(stream) = stream(file) {
        stream.lock.lock();
    }
}

unsafe extern "win64" fn unlock_file(file: *mut File) {
    if let Some(stream) = stream(file) {
        stream.lock.unlock();
    }
}

unsafe extern "win64" fn iob_func() -> *mut File {
    streams();
    STANDARD.get().cast()
}

// The file system.

unsafe fn narrow_path(path: *const u8) -> String {
    text(c_bytes(path))
}

unsafe fn wide_path(path: *const u16) -> String {
    w_text(w_units(path))
}

/// The game's current folder, as a Windows path.
fn current_folder() -> String {
    type GetCurrentDirectoryW = unsafe extern "win64" fn(u32, *mut u16) -> u32;
    let mut buffer = vec![0u16; 1024];
    unsafe {
        if let Some(get) = windows::<GetCurrentDirectoryW>("GetCurrentDirectoryW") {
            let length = get(buffer.len() as u32, buffer.as_mut_ptr()) as usize;
            if length > 0 && length < buffer.len() {
                return w_text(&buffer[..length]);
            }
        }
    }
    "C:\\".to_owned()
}

/// The full Windows path for `relative`, like `_fullpath`.
pub(super) fn full_path(relative: &str) -> String {
    let relative = relative.replace('/', "\\");
    let current = current_folder();
    let drive = current.get(..2).unwrap_or("C:");
    let bytes = relative.as_bytes();
    let joined = if relative.starts_with("\\\\") {
        relative.clone()
    } else if bytes.len() >= 2 && bytes[1] == b':' {
        if bytes.get(2) == Some(&b'\\') {
            relative.clone()
        } else if relative[..2].eq_ignore_ascii_case(drive) {
            format!("{current}\\{}", &relative[2..])
        } else {
            format!("{}\\{}", &relative[..2], &relative[2..])
        }
    } else if relative.starts_with('\\') {
        format!("{drive}{relative}")
    } else {
        format!("{current}\\{relative}")
    };
    // Keep "C:" or "\\server\share", and resolve the rest.
    let (prefix, rest) = if let Some(unc) = joined.strip_prefix("\\\\") {
        let mut parts = unc.splitn(3, '\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        (
            format!("\\\\{server}\\{share}"),
            parts.next().unwrap_or("").to_owned(),
        )
    } else {
        (joined[..2].to_owned(), joined[2..].to_owned())
    };
    let mut parts = Vec::new();
    for part in rest.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let trailing = if rest.ends_with('\\') && !parts.is_empty() {
        "\\"
    } else {
        ""
    };
    format!("{prefix}\\{}{trailing}", parts.join("\\"))
}

/// Stores a path for `_getcwd` or `_fullpath`: in new memory if `buffer`
/// is null, or in `buffer`, which holds `size` units.
unsafe fn store_path<U: Copy + Default>(buffer: *mut U, size: usize, path: &[U]) -> *mut U {
    if buffer.is_null() {
        let memory = malloc(size.max(path.len() + 1) * size_of::<U>()).cast::<U>();
        if memory.is_null() {
            set_errno(super::ENOMEM);
            return memory;
        }
        memory.copy_from_nonoverlapping(path.as_ptr(), path.len());
        *memory.add(path.len()) = U::default();
        return memory;
    }
    if path.len() + 1 > size {
        set_errno(ERANGE);
        return std::ptr::null_mut();
    }
    buffer.copy_from_nonoverlapping(path.as_ptr(), path.len());
    *buffer.add(path.len()) = U::default();
    buffer
}

unsafe extern "win64" fn getcwd(buffer: *mut u8, size: i32) -> *mut u8 {
    store_path(buffer, size.max(0) as usize, current_folder().as_bytes())
}

unsafe extern "win64" fn fullpath(buffer: *mut u8, relative: *const u8, size: usize) -> *mut u8 {
    let path = full_path(&narrow_path(relative));
    store_path(
        buffer,
        if buffer.is_null() { 260 } else { size },
        path.as_bytes(),
    )
}

unsafe extern "win64" fn wfullpath(
    buffer: *mut u16,
    relative: *const u16,
    size: usize,
) -> *mut u16 {
    let path = super::wide(&full_path(&wide_path(relative)));
    store_path(buffer, if buffer.is_null() { 260 } else { size }, &path)
}

unsafe extern "win64" fn access(path: *const u8, mode: i32) -> i32 {
    if !matches!(mode, 0 | 2 | 4 | 6) {
        set_errno(EINVAL);
        invalid_parameter();
        return -1;
    }
    match fs::metadata(mac_path(&narrow_path(path))) {
        Ok(metadata) if mode & 2 != 0 && metadata.permissions().readonly() => {
            set_errno(EACCES);
            -1
        }
        Ok(_) => 0,
        Err(error) => {
            set_errno(errno_for(&error));
            -1
        }
    }
}

fn make_folder(path: PathBuf) -> i32 {
    match fs::create_dir(path) {
        Ok(()) => 0,
        Err(error) => {
            set_errno(errno_for(&error));
            -1
        }
    }
}

unsafe extern "win64" fn mkdir(path: *const u8) -> i32 {
    make_folder(mac_path(&narrow_path(path)))
}

unsafe extern "win64" fn wmkdir(path: *const u16) -> i32 {
    make_folder(mac_path(&wide_path(path)))
}

unsafe extern "win64" fn wremove(path: *const u16) -> i32 {
    let path = mac_path(&wide_path(path));
    if path.is_dir() {
        set_errno(EACCES);
        return -1;
    }
    match fs::remove_file(path) {
        Ok(()) => 0,
        Err(error) => {
            set_errno(errno_for(&error));
            -1
        }
    }
}

fn seconds(time: std::io::Result<SystemTime>) -> i64 {
    match time.map(|t| t.duration_since(SystemTime::UNIX_EPOCH)) {
        Ok(Ok(since)) => since.as_secs() as i64,
        _ => 0,
    }
}

/// What `_stat` and `_findfirst` say about a file.
struct Info {
    folder: bool,
    read_only: bool,
    size: u64,
    created: i64,
    accessed: i64,
    written: i64,
}

fn info(metadata: &fs::Metadata) -> Info {
    Info {
        folder: metadata.is_dir(),
        read_only: metadata.permissions().readonly(),
        size: metadata.len(),
        created: seconds(metadata.created()),
        accessed: seconds(metadata.accessed()),
        written: seconds(metadata.modified()),
    }
}

#[repr(C)]
struct Stat64i32 {
    dev: u32,
    ino: u16,
    mode: u16,
    nlink: i16,
    uid: i16,
    gid: i16,
    rdev: u32,
    size: i32,
    atime: i64,
    mtime: i64,
    ctime: i64,
}

#[repr(C)]
struct Stat64 {
    dev: u32,
    ino: u16,
    mode: u16,
    nlink: i16,
    uid: i16,
    gid: i16,
    rdev: u32,
    size: i64,
    atime: i64,
    mtime: i64,
    ctime: i64,
}

/// Looks up a file for `_stat`. Returns its info, mode and drive number.
fn stat(path: &str) -> Option<(Info, u16, u32)> {
    let metadata = match fs::metadata(mac_path(path)) {
        Ok(metadata) => metadata,
        Err(error) => {
            set_errno(errno_for(&error));
            return None;
        }
    };
    let info = info(&metadata);
    let mut mode: u16 = if info.folder { 0x4000 | 0x40 } else { 0x8000 };
    mode |= 0x100;
    if !info.read_only {
        mode |= 0x80;
    }
    let lower = path.to_ascii_lowercase();
    if [".exe", ".bat", ".cmd", ".com"]
        .iter()
        .any(|e| lower.ends_with(e))
    {
        mode |= 0x40;
    }
    mode |= ((mode & 0x1c0) >> 3) | ((mode & 0x1c0) >> 6);
    let full = full_path(path);
    let drive = match full.as_bytes() {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => {
            (letter.to_ascii_uppercase() - b'A') as u32
        }
        _ => 2,
    };
    Some((info, mode, drive))
}

unsafe fn stat_small(path: &str, result: *mut Stat64i32) -> i32 {
    let Some((info, mode, drive)) = stat(path) else {
        return -1;
    };
    result.write(Stat64i32 {
        dev: drive,
        ino: 0,
        mode,
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: drive,
        size: info.size.min(i32::MAX as u64) as i32,
        atime: info.accessed,
        mtime: info.written,
        ctime: info.created,
    });
    0
}

unsafe extern "win64" fn stat64i32(path: *const u8, result: *mut Stat64i32) -> i32 {
    stat_small(&narrow_path(path), result)
}

unsafe extern "win64" fn wstat64i32(path: *const u16, result: *mut Stat64i32) -> i32 {
    stat_small(&wide_path(path), result)
}

unsafe extern "win64" fn wstat64(path: *const u16, result: *mut Stat64) -> i32 {
    let Some((info, mode, drive)) = stat(&wide_path(path)) else {
        return -1;
    };
    result.write(Stat64 {
        dev: drive,
        ino: 0,
        mode,
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: drive,
        size: info.size as i64,
        atime: info.accessed,
        mtime: info.written,
        ctime: info.created,
    });
    0
}

#[repr(C)]
struct FindData<U, const N: usize> {
    attributes: u32,
    created: i64,
    accessed: i64,
    written: i64,
    size: u32,
    name: [U; N],
}

struct Found {
    name: String,
    info: Info,
}

struct Search {
    found: Vec<Found>,
    next: usize,
}

static SEARCHES: Mutex<Option<HashMap<isize, Search>>> = Mutex::new(None);
static NEXT_SEARCH: AtomicIsize = AtomicIsize::new(0x1000);

/// Whether `name` matches a Windows wildcard pattern, ignoring case.
fn matches(pattern: &[char], name: &[char]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some('*'), _) => {
            matches(&pattern[1..], name) || (!name.is_empty() && matches(pattern, &name[1..]))
        }
        (Some('?'), Some(_)) => matches(&pattern[1..], &name[1..]),
        (Some(p), Some(n)) => {
            p.to_lowercase().eq(n.to_lowercase()) && matches(&pattern[1..], &name[1..])
        }
        _ => false,
    }
}

/// Lists the files that a `_findfirst` pattern, such as "data\*.txt", matches.
fn search(spec: &str) -> Vec<Found> {
    let spec = spec.replace('/', "\\");
    let (folder, pattern) = match spec.rfind(['\\', ':']) {
        Some(i) => (&spec[..=i], &spec[i + 1..]),
        None => ("", &spec[..]),
    };
    let pattern = if pattern == "*.*" { "*" } else { pattern };
    let pattern: Vec<char> = pattern.chars().collect();
    let is_root = folder == "\\" || (folder.len() == 3 && folder.ends_with(":\\"));
    let folder = match folder {
        "" => ".".to_owned(),
        folder if is_root || folder.ends_with(':') => folder.to_owned(),
        folder => folder.trim_end_matches('\\').to_owned(),
    };
    let mac = mac_path(&folder);
    let Ok(entries) = fs::read_dir(&mac) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    if !is_root && let Ok(metadata) = fs::metadata(&mac) {
        for name in [".", ".."] {
            let chars: Vec<char> = name.chars().collect();
            if matches(&pattern, &chars) {
                found.push(Found {
                    name: name.to_owned(),
                    info: info(&metadata),
                });
            }
        }
    }
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let chars: Vec<char> = name.chars().collect();
        if matches(&pattern, &chars)
            && let Ok(metadata) = fs::metadata(entry.path())
        {
            files.push(Found {
                name,
                info: info(&metadata),
            });
        }
    }
    files.sort_by_key(|file| file.name.to_lowercase());
    found.extend(files);
    found
}

unsafe fn store_found<U: super::format::Unit, const N: usize>(
    found: &Found,
    data: *mut FindData<U, N>,
) {
    let mut name = [U::default(); N];
    let mut units = Vec::new();
    if U::WIDE {
        units.extend(found.name.encode_utf16().map(|c| U::from_u32(c.into())));
    } else {
        units.extend(found.name.bytes().map(|c| U::from_u32(c.into())));
    }
    units.truncate(N - 1);
    name[..units.len()].copy_from_slice(&units);
    let attributes = match (found.info.folder, found.info.read_only) {
        (true, read_only) => 0x10 | read_only as u32,
        (false, read_only) => 0x20 | read_only as u32,
    };
    data.write(FindData {
        attributes,
        created: found.info.created,
        accessed: found.info.accessed,
        written: found.info.written,
        size: found.info.size.min(u32::MAX as u64) as u32,
        name,
    });
}

unsafe fn find_first<U: super::format::Unit, const N: usize>(
    spec: &str,
    data: *mut FindData<U, N>,
) -> isize {
    let found = search(spec);
    let Some(first) = found.first() else {
        set_errno(ENOENT);
        return -1;
    };
    store_found(first, data);
    let handle = NEXT_SEARCH.fetch_add(1, Ordering::Relaxed);
    let mut searches = SEARCHES.lock().unwrap_or_else(|e| e.into_inner());
    searches
        .get_or_insert_default()
        .insert(handle, Search { found, next: 1 });
    handle
}

unsafe fn find_next<U: super::format::Unit, const N: usize>(
    handle: isize,
    data: *mut FindData<U, N>,
) -> i32 {
    let mut searches = SEARCHES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(search) = searches.get_or_insert_default().get_mut(&handle) else {
        set_errno(EINVAL);
        return -1;
    };
    let Some(found) = search.found.get(search.next) else {
        set_errno(ENOENT);
        return -1;
    };
    store_found(found, data);
    search.next += 1;
    0
}

unsafe extern "win64" fn findfirst64i32(spec: *const u8, data: *mut FindData<u8, 260>) -> isize {
    find_first(&narrow_path(spec), data)
}

unsafe extern "win64" fn findnext64i32(handle: isize, data: *mut FindData<u8, 260>) -> i32 {
    find_next(handle, data)
}

unsafe extern "win64" fn wfindfirst64i32(spec: *const u16, data: *mut FindData<u16, 260>) -> isize {
    find_first(&wide_path(spec), data)
}

unsafe extern "win64" fn wfindnext64i32(handle: isize, data: *mut FindData<u16, 260>) -> i32 {
    find_next(handle, data)
}

unsafe extern "win64" fn findclose(handle: isize) -> i32 {
    let mut searches = SEARCHES.lock().unwrap_or_else(|e| e.into_inner());
    match searches.get_or_insert_default().remove(&handle) {
        Some(_) => 0,
        None => {
            set_errno(EINVAL);
            -1
        }
    }
}

pub(super) fn functions() -> Vec<(&'static str, usize)> {
    named! {
        "__iob_func" => iob_func,
        "_fmode" => FMODE.get(),
        "fopen" => fopen,
        "fopen_s" => fopen_s,
        "_wfopen" => wfopen,
        "_wfopen_s" => wfopen_s,
        "tmpfile" => tmpfile,
        "fclose" => fclose,
        "feof" => feof,
        "ferror" => ferror,
        "fflush" => fflush,
        "fgetc" => fgetc,
        "fgets" => fgets,
        "fputc" => fputc,
        "fputs" => fputs,
        "fread" => fread,
        "fwrite" => fwrite,
        "fseek" => fseek,
        "_fseeki64" => fseeki64,
        "ftell" => ftell,
        "_ftelli64" => ftelli64,
        "fgetpos" => fgetpos,
        "fsetpos" => fsetpos,
        "rewind" => rewind,
        "ungetc" => ungetc,
        "setvbuf" => setvbuf,
        "_fileno" => fileno,
        "_isatty" => isatty,
        "_lock_file" => lock_file,
        "_unlock_file" => unlock_file,
        "_getcwd" => getcwd,
        "_fullpath" => fullpath,
        "_wfullpath" => wfullpath,
        "_access" => access,
        "_mkdir" => mkdir,
        "_wmkdir" => wmkdir,
        "_wremove" => wremove,
        "_stat64i32" => stat64i32,
        "_wstat64i32" => wstat64i32,
        "_wstat64" => wstat64,
        "_findfirst64i32" => findfirst64i32,
        "_findnext64i32" => findnext64i32,
        "_wfindfirst64i32" => wfindfirst64i32,
        "_wfindnext64i32" => wfindnext64i32,
        "_findclose" => findclose,
    }
}
