//! Tests for windows/crt.rs: Microsoft's C and C++ runtimes. They call the
//! functions by their exported names, as the game does, with fake kernel32
//! and ntdll functions. The C++ exception tests build the tables that Visual
//! C++ makes for a function, and a fake RtlUnwindEx runs a catch block as
//! Windows would.

#![cfg(target_arch = "x86_64")]

use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::HashMap;
use std::ffi::CStr;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use just_on_mac::windows::crt::{self, Fakes};

// Finding the functions.

fn address(dll: &str, name: &str) -> usize {
    static TABLE: OnceLock<HashMap<(String, String), usize>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        crt::use_fakes(Fakes {
            function: fake_function,
            mac_path: fake_mac_path,
        });
        crt::exports()
            .into_iter()
            .map(|e| ((e.dll.to_owned(), e.name.to_owned()), e.address))
            .collect()
    });
    *table
        .get(&(dll.to_owned(), name.to_owned()))
        .unwrap_or_else(|| panic!("{dll}!{name} is missing"))
}

/// msvcr100's function `name`, as the function pointer type `F`.
unsafe fn c<F: Copy>(name: &str) -> F {
    unsafe { function("msvcr100.dll", name) }
}

/// msvcp100's function `name`.
unsafe fn cpp<F: Copy>(name: &str) -> F {
    unsafe { function("msvcp100.dll", name) }
}

unsafe fn function<F: Copy>(dll: &str, name: &str) -> F {
    assert_eq!(size_of::<F>(), size_of::<usize>());
    unsafe { std::mem::transmute_copy(&address(dll, name)) }
}

#[test]
fn every_import_is_exported() {
    let mut missing = Vec::new();
    for line in include_str!("crt_imports.txt").lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let (dll, name) = line.split_once(' ').unwrap();
        let found = std::panic::catch_unwind(|| address(dll, name));
        if found.is_err() {
            missing.push(line);
        }
    }
    assert!(missing.is_empty(), "missing: {missing:#?}");
}

// The fake Windows functions.

fn fake_function(dll: &str, name: &str) -> Option<usize> {
    if dll != "kernel32.dll" {
        return None;
    }
    let address = match name {
        "RaiseException" => fake_raise_exception as *const () as usize,
        "RtlUnwindEx" => fake_unwind as *const () as usize,
        "RtlPcToFileHeader" => fake_pc_to_file_header as *const () as usize,
        "RtlAddFunctionTable" => fake_add_function_table as *const () as usize,
        "GetCommandLineW" => fake_command_line as *const () as usize,
        "GetEnvironmentStringsW" => fake_environment as *const () as usize,
        "GetCurrentDirectoryW" => fake_current_directory as *const () as usize,
        _ => return None,
    };
    Some(address)
}

/// Where the tests' C: drive is.
fn root() -> &'static PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let root =
            std::env::temp_dir().join(format!("just-on-mac-crt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    })
}

fn fake_mac_path(windows: &str) -> PathBuf {
    let path = windows
        .strip_prefix("C:")
        .or_else(|| windows.strip_prefix("c:"))
        .unwrap_or(windows);
    let mut mac = root().clone();
    for part in path.split(['\\', '/']).filter(|p| !p.is_empty()) {
        mac.push(part);
    }
    mac
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn leak_wide(text: &str) -> *const u16 {
    Box::leak(wide(text).into_boxed_slice()).as_ptr()
}

const COMMAND_LINE: &str = r#""C:\game\JustCause3.exe" a "b c" d\"e f\\"g"#;

unsafe extern "win64" fn fake_command_line() -> *const u16 {
    static LINE: OnceLock<usize> = OnceLock::new();
    *LINE.get_or_init(|| leak_wide(COMMAND_LINE) as usize) as *const u16
}

unsafe extern "win64" fn fake_environment() -> *const u16 {
    static BLOCK: OnceLock<usize> = OnceLock::new();
    *BLOCK.get_or_init(|| leak_wide("A=1\0=C:=C:\\\0B=2\0") as usize) as *const u16
}

unsafe extern "win64" fn fake_current_directory(size: u32, buffer: *mut u16) -> u32 {
    let folder = wide("C:\\game");
    if (size as usize) < folder.len() {
        return folder.len() as u32;
    }
    unsafe { buffer.copy_from_nonoverlapping(folder.as_ptr(), folder.len()) };
    folder.len() as u32 - 1
}

unsafe extern "win64" fn fake_add_function_table(_: *const u32, _: u32, _: usize) -> u8 {
    1
}

thread_local! {
    /// What the code under test did, in order.
    static EVENTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The module base RtlPcToFileHeader gives.
    static BASE: Cell<usize> = const { Cell::new(0) };
    /// The frame and dispatcher context a fake unwind goes back to.
    static UNWIND_TO: Cell<Option<(usize, *const Dispatch)>> = const { Cell::new(None) };
}

fn event(text: impl Into<String>) {
    EVENTS.with(|events| events.borrow_mut().push(text.into()));
}

fn take_events() -> Vec<String> {
    EVENTS.with(|events| std::mem::take(&mut *events.borrow_mut()))
}

unsafe extern "win64" fn fake_pc_to_file_header(_pc: usize, base: *mut usize) -> usize {
    unsafe { *base = BASE.get() };
    BASE.get()
}

/// Windows' EXCEPTION_RECORD.
#[repr(C)]
#[derive(Clone, Copy)]
struct Record {
    code: u32,
    flags: u32,
    record: usize,
    address: usize,
    count: u32,
    info: [usize; 15],
}

impl Record {
    fn new(code: u32, flags: u32, info: &[usize]) -> Self {
        let mut record = Record {
            code,
            flags,
            record: 0,
            address: 0,
            count: info.len() as u32,
            info: [0; 15],
        };
        record.info[..info.len()].copy_from_slice(info);
        record
    }
}

/// Windows' DISPATCHER_CONTEXT.
#[repr(C)]
#[derive(Clone, Copy)]
struct Dispatch {
    control_pc: usize,
    image_base: usize,
    function_entry: *const [u32; 3],
    establisher_frame: usize,
    target_ip: usize,
    context: usize,
    language_handler: usize,
    handler_data: *const u32,
    history_table: usize,
    scope_index: u32,
    fill: u32,
}

const CXX: u32 = 0xE06D_7363;
const CONSOLIDATE: u32 = 0x8000_0029;
const UNWINDING: u32 = 0x2;
const TARGET_UNWIND: u32 = 0x20;

/// RaiseException, which notes the exception and returns, unlike Windows'.
unsafe extern "win64" fn fake_raise_exception(
    code: u32,
    flags: u32,
    count: u32,
    info: *const usize,
) {
    let info = unsafe { std::slice::from_raw_parts(info, count as usize) };
    event(format!("raise {code:#x} {flags} {count}"));
    RAISED.with(|raised| *raised.borrow_mut() = info.to_vec());
    if code == CXX && info[2] != 0 {
        // Note the thrown object's type names and message while it exists.
        unsafe {
            let base = info[3];
            let throw = info[2] as *const u32;
            let list = (base + *throw.add(3) as usize) as *const u32;
            let mut exception = false;
            for i in 0..*list as usize {
                let catchable = (base + *list.add(1 + i) as usize) as *const u32;
                let descriptor = base + *catchable.add(1) as usize;
                let name = CStr::from_ptr((descriptor + 16) as *const _)
                    .to_str()
                    .unwrap();
                exception |= name == ".?AVexception@std@@";
                event(format!("type {name}"));
            }
            if exception {
                let what: unsafe extern "win64" fn(usize) -> *const i8 =
                    c("?what@exception@std@@UEBAPEBDXZ");
                event(format!(
                    "what {}",
                    CStr::from_ptr(what(info[1])).to_str().unwrap()
                ));
            }
        }
    }
}

thread_local! {
    static RAISED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// RtlUnwindEx. For a catch, it unwinds the frame to the catch's try and
/// runs the catch block through the record's callback, as Windows does, then
/// returns instead of going on where the block says.
unsafe extern "win64" fn fake_unwind(
    frame: usize,
    target: usize,
    record: *mut Record,
    value: usize,
    _context: usize,
    _history: usize,
) {
    let record = unsafe { &mut *record };
    event(format!(
        "unwind {:#x} to {target:#x} {value:#x}",
        record.code
    ));
    if record.code != CONSOLIDATE {
        return;
    }
    let Some((frame_of_function, dispatch)) = UNWIND_TO.get() else {
        return;
    };
    assert_eq!(frame, frame_of_function);
    unsafe {
        let mut dispatch = *dispatch;
        dispatch.target_ip = target;
        record.flags |= UNWINDING | TARGET_UNWIND;
        let handler: Handler = c("__CxxFrameHandler3");
        handler(record, frame, 0, &mut dispatch);
        let callback: unsafe extern "win64" fn(*mut Record) -> usize =
            std::mem::transmute(record.info[0]);
        let continuation = callback(record);
        event(format!("continue {continuation:#x}"));
    }
}

type Handler = unsafe extern "win64" fn(*mut Record, usize, usize, *mut Dispatch) -> u32;

// A module for the exception tables, which are offsets from its base. Our
// functions and this memory are in the test program, under 4 GB apart.

struct Memory(UnsafeCell<[u8; 8192]>);

unsafe impl Sync for Memory {}

static MEMORY: Memory = Memory(UnsafeCell::new([0; 8192]));

/// One test at a time uses MEMORY.
static MEMORY_LOCK: Mutex<()> = Mutex::new(());

struct Image {
    base: usize,
    used: usize,
}

impl Image {
    fn new(code: &[usize]) -> Self {
        let memory = MEMORY.0.get() as usize;
        let base = code.iter().copied().fold(memory, usize::min) & !0xfff;
        unsafe { (*MEMORY.0.get()).fill(0) };
        BASE.set(base);
        Image { base, used: 0 }
    }

    fn rva(&self, address: usize) -> u32 {
        u32::try_from(address - self.base).unwrap()
    }

    /// Puts `bytes` in the module, and returns their offset.
    fn bytes(&mut self, bytes: &[u8]) -> u32 {
        self.used = self.used.next_multiple_of(8);
        let memory = MEMORY.0.get() as usize;
        assert!(self.used + bytes.len() <= 4096);
        let at = memory + self.used;
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
        self.used += bytes.len();
        self.rva(at)
    }

    fn put<T: Copy>(&mut self, value: T) -> u32 {
        let bytes =
            unsafe { std::slice::from_raw_parts(&value as *const T as *const u8, size_of::<T>()) };
        self.bytes(bytes)
    }

    fn ints(&mut self, values: &[i32]) -> u32 {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.bytes(&bytes)
    }

    /// A type descriptor, such as ".H" for int.
    fn type_descriptor(&mut self, name: &str) -> u32 {
        let mut bytes = vec![0; 16];
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(0);
        self.bytes(&bytes)
    }

    /// The address `offset` bytes into the function's pretend code, in the
    /// second half of MEMORY.
    fn code(&self, offset: u32) -> u32 {
        self.rva(MEMORY.0.get() as usize + 4096) + offset
    }

    fn address(&self, rva: u32) -> usize {
        self.base + rva as usize
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FuncInfo {
    magic: u32,
    max_state: i32,
    unwind_map: u32,
    try_count: u32,
    try_map: u32,
    ip_count: u32,
    ip_map: u32,
    unwind_help: i32,
    es_list: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Catch {
    adjectives: u32,
    type_descriptor: u32,
    object: i32,
    handler: u32,
    frame: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CatchableType {
    properties: u32,
    type_descriptor: u32,
    this_offset: i32,
    vbase_offset: i32,
    vbase_index: i32,
    size: i32,
    copy: u32,
}

// The pretend function's pieces: destructors for its objects a and b, and
// catch blocks. They get the function's frame in rdx.

unsafe extern "win64" fn destroy_a(_: usize, _frame: usize) {
    event("destroy a");
}

unsafe extern "win64" fn destroy_b(_: usize, _frame: usize) {
    event("destroy b");
}

/// Where catch blocks find their object, in the function's frame.
const CATCH_OBJECT: usize = 0x40;
/// Where the function keeps its unwind help.
const UNWIND_HELP: usize = 0x50;

unsafe extern "win64" fn catch_int(_: usize, frame: usize) -> usize {
    event(format!("catch int {}", unsafe {
        *((frame + CATCH_OBJECT) as *const i32)
    }));
    0x1234
}

unsafe extern "win64" fn catch_thing(_: usize, frame: usize) -> usize {
    event(format!("catch thing {}", unsafe {
        *((frame + CATCH_OBJECT) as *const u32)
    }));
    0x1234
}

unsafe extern "win64" fn catch_reference(_: usize, frame: usize) -> usize {
    let object = unsafe { *((frame + CATCH_OBJECT) as *const usize) };
    event(format!("catch base at +{}", object - THROWN.get()));
    0x1234
}

unsafe extern "win64" fn catch_all(_: usize, _frame: usize) -> usize {
    event("catch all");
    0x1234
}

thread_local! {
    static THROWN: Cell<usize> = const { Cell::new(0) };
}

unsafe extern "win64" fn copy_thing(destination: *mut u32, source: *const u32) -> *mut u32 {
    unsafe { *destination = *source + 1000 };
    event("copy thing");
    destination
}

unsafe extern "win64" fn destroy_thing(this: *const u32) {
    event(format!("destroy thing {}", unsafe { *this }));
}

/// A pretend function:
///
/// ```text
/// A a;              // state 0
/// try {             // state 1
///     B b;          // state 2, where it throws
///     throw ...;
/// } catch (...) {}  // state 3
/// ```
struct Function {
    image: Image,
    info: u32,
    begin: u32,
}

/// What a test's thrown objects are.
struct Thrown {
    throw_info: u32,
}

impl Function {
    /// The function catches `catch_type` ("" for `...`) with `handler`.
    fn new(catch_type: &str, handler: usize, adjectives: u32) -> Self {
        let code = vec![
            destroy_a as *const () as usize,
            destroy_b as *const () as usize,
            catch_int as *const () as usize,
            catch_thing as *const () as usize,
            catch_reference as *const () as usize,
            catch_all as *const () as usize,
            copy_thing as *const () as usize,
            destroy_thing as *const () as usize,
        ];
        let mut image = Image::new(&code);
        let a = image.rva(destroy_a as *const () as usize) as i32;
        let b = image.rva(destroy_b as *const () as usize) as i32;
        let unwind_map = image.ints(&[-1, a, 0, 0, 1, b, 0, 0]);
        let type_descriptor = if catch_type.is_empty() {
            0
        } else {
            image.type_descriptor(catch_type)
        };
        let catches = image.put(Catch {
            adjectives,
            type_descriptor,
            object: CATCH_OBJECT as i32,
            handler: image.rva(handler),
            frame: 0,
        });
        let try_map = image.ints(&[1, 2, 3, 1, catches as i32]);
        let begin = image.code(0);
        let ip_map = image.ints(&[
            begin as i32,
            -1,
            image.code(0x10) as i32,
            0,
            image.code(0x20) as i32,
            1,
            image.code(0x30) as i32,
            2,
            image.code(0x40) as i32,
            3,
        ]);
        let info = image.put(FuncInfo {
            magic: VC6,
            max_state: 4,
            unwind_map,
            try_count: 1,
            try_map,
            ip_count: 5,
            ip_map,
            unwind_help: UNWIND_HELP as i32,
            es_list: 0,
            flags: 0,
        });
        Function { image, info, begin }
    }

    /// A thrown type: its names, most derived first, each with the offset
    /// of that part.
    fn thrown(
        &mut self,
        types: &[(&str, i32)],
        properties: u32,
        size: i32,
        copy: usize,
        destroy: usize,
    ) -> Thrown {
        let mut list = vec![types.len() as i32];
        for &(name, offset) in types {
            let descriptor = self.image.type_descriptor(name);
            let copy = if copy == 0 { 0 } else { self.image.rva(copy) };
            let catchable = self.image.put(CatchableType {
                properties,
                type_descriptor: descriptor,
                this_offset: offset,
                vbase_offset: -1,
                vbase_index: 0,
                size,
                copy,
            });
            list.push(catchable as i32);
        }
        let list = self.image.ints(&list);
        let destroy = if destroy == 0 {
            0
        } else {
            self.image.rva(destroy) as i32
        };
        let throw_info = self.image.ints(&[0, destroy, 0, list as i32]);
        Thrown { throw_info }
    }

    /// Runs the frame handler on `record`, thrown at state 2.
    fn handle(&self, record: &mut Record, frame: &mut Frame) -> u32 {
        let entry = [self.begin, self.image.code(0x100), 0];
        let handler_data = self.info;
        let dispatch = Dispatch {
            control_pc: self.image.address(self.image.code(0x35)),
            image_base: self.image.base,
            function_entry: &entry,
            establisher_frame: frame.address(),
            target_ip: 0,
            context: 0,
            language_handler: 0,
            handler_data: &handler_data,
            history_table: 0,
            scope_index: 0,
            fill: 0,
        };
        UNWIND_TO.set(Some((frame.address(), &dispatch)));
        let handler: Handler = unsafe { c("__CxxFrameHandler3") };
        let mut copy = dispatch;
        let result = unsafe { handler(record, frame.address(), 0, &mut copy) };
        UNWIND_TO.set(None);
        result
    }
}

/// The pretend function's stack frame.
struct Frame([u64; 32]);

impl Frame {
    fn new() -> Self {
        let mut frame = Frame([0; 32]);
        frame.set_help(-2, -1);
        frame
    }

    fn address(&mut self) -> usize {
        self.0.as_mut_ptr() as usize
    }

    fn set_help(&mut self, state: i32, highest: i32) {
        self.0[UNWIND_HELP / 8] = (state as u32 as u64) | ((highest as u32 as u64) << 32);
    }

    fn help(&self) -> (i32, i32) {
        let value = self.0[UNWIND_HELP / 8];
        (value as u32 as i32, (value >> 32) as u32 as i32)
    }
}

const VC6: u32 = 0x1993_0520;
const VC8: u32 = 0x1993_0522;
const IS_SIMPLE_TYPE: u32 = 1;
const IS_REFERENCE: u32 = 8;

#[test]
fn catch_runs_after_destroying_the_try_objects() {
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut function = Function::new(".H", catch_int as *const () as usize, 0);
    let thrown = function.thrown(&[(".H", 0)], IS_SIMPLE_TYPE, 4, 0, 0);
    let mut frame = Frame::new();
    let value = 42i32;
    let base = function.image.base;
    let throw_info = function.image.address(thrown.throw_info);
    let mut record = Record::new(
        CXX,
        1,
        &[
            VC6 as usize,
            &value as *const i32 as usize,
            throw_info,
            base,
        ],
    );
    let pc = function.image.address(function.image.code(0x35));
    let result = function.handle(&mut record, &mut frame);
    assert_eq!(result, 1);
    assert_eq!(
        take_events(),
        [
            format!("unwind {CONSOLIDATE:#x} to {pc:#x} 0x0"),
            "destroy b".to_owned(),
            "catch int 42".to_owned(),
            "continue 0x1234".to_owned(),
        ]
    );
    // The function's unwind help is ready for the next exception.
    assert_eq!(frame.help(), (-2, -1));
}

#[test]
fn catch_copies_the_object_and_destroys_the_exception() {
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut function = Function::new(".?AVThing@@", catch_thing as *const () as usize, 0);
    let thrown = function.thrown(
        &[(".?AVThing@@", 0)],
        0,
        4,
        copy_thing as *const () as usize,
        destroy_thing as *const () as usize,
    );
    let mut frame = Frame::new();
    let thing = 7u32;
    let throw_info = function.image.address(thrown.throw_info);
    let mut record = Record::new(
        CXX,
        1,
        &[
            VC6 as usize,
            &thing as *const u32 as usize,
            throw_info,
            function.image.base,
        ],
    );
    function.handle(&mut record, &mut frame);
    let events = take_events();
    assert_eq!(events[0], "copy thing");
    assert_eq!(
        &events[2..],
        [
            "destroy b",
            "catch thing 1007",
            "destroy thing 7",
            "continue 0x1234"
        ]
    );
}

#[test]
fn catch_by_reference_finds_the_base_class() {
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut function = Function::new(
        ".?AVBase@@",
        catch_reference as *const () as usize,
        IS_REFERENCE,
    );
    let thrown = function.thrown(&[(".?AVDerived@@", 0), (".?AVBase@@", 8)], 0, 16, 0, 0);
    let mut frame = Frame::new();
    let object = [0u64; 2];
    THROWN.set(object.as_ptr() as usize);
    let throw_info = function.image.address(thrown.throw_info);
    let mut record = Record::new(
        CXX,
        1,
        &[
            VC6 as usize,
            object.as_ptr() as usize,
            throw_info,
            function.image.base,
        ],
    );
    function.handle(&mut record, &mut frame);
    let events = take_events();
    assert_eq!(
        &events[1..],
        ["destroy b", "catch base at +8", "continue 0x1234"]
    );
}

#[test]
fn other_types_pass_by() {
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut function = Function::new(".H", catch_int as *const () as usize, 0);
    let thrown = function.thrown(&[(".M", 0)], IS_SIMPLE_TYPE, 4, 0, 0);
    let mut frame = Frame::new();
    let value = 1.5f32;
    let throw_info = function.image.address(thrown.throw_info);
    let mut record = Record::new(
        CXX,
        1,
        &[
            VC6 as usize,
            &value as *const f32 as usize,
            throw_info,
            function.image.base,
        ],
    );
    assert_eq!(function.handle(&mut record, &mut frame), 1);
    assert!(take_events().is_empty());
}

#[test]
fn unwinding_destroys_everything() {
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut function = Function::new(".H", catch_int as *const () as usize, 0);
    let thrown = function.thrown(&[(".M", 0)], IS_SIMPLE_TYPE, 4, 0, 0);
    let mut frame = Frame::new();
    let value = 1.5f32;
    let throw_info = function.image.address(thrown.throw_info);
    let mut record = Record::new(
        CXX,
        1 | UNWINDING,
        &[
            VC6 as usize,
            &value as *const f32 as usize,
            throw_info,
            function.image.base,
        ],
    );
    assert_eq!(function.handle(&mut record, &mut frame), 1);
    assert_eq!(take_events(), ["destroy b", "destroy a"]);
    assert_eq!(frame.help().0, -1);
}

#[test]
fn catch_all_takes_windows_exceptions_unless_compiled_with_ehs() {
    let _lock = MEMORY_LOCK.lock().unwrap();
    let function = Function::new("", catch_all as *const () as usize, 0);
    let mut frame = Frame::new();
    let mut record = Record::new(0xC000_0005, 0, &[0, 0]);
    function.handle(&mut record, &mut frame);
    let events = take_events();
    assert_eq!(&events[1..], ["destroy b", "catch all", "continue 0x1234"]);

    // With /EHs, the function says it only catches C++ exceptions.
    unsafe {
        let info = function.image.address(function.info) as *mut FuncInfo;
        (*info).magic = VC8;
        (*info).flags = 1;
    }
    let mut frame = Frame::new();
    let mut record = Record::new(0xC000_0005, 0, &[0, 0]);
    function.handle(&mut record, &mut frame);
    assert!(take_events().is_empty());
}

#[test]
fn throw_raises_a_cxx_exception() {
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut function = Function::new(".H", catch_int as *const () as usize, 0);
    let thrown = function.thrown(&[(".H", 0)], IS_SIMPLE_TYPE, 4, 0, 0);
    let value = 5i32;
    let throw_info = function.image.address(thrown.throw_info);
    let throw: unsafe extern "win64" fn(*const i32, usize) = unsafe { c("_CxxThrowException") };
    unsafe { throw(&value, throw_info) };
    assert_eq!(
        take_events(),
        [format!("raise {CXX:#x} 1 4"), "type .H".to_owned()]
    );
    let raised = RAISED.with(|r| r.borrow().clone());
    assert_eq!(
        raised,
        [
            VC6 as usize,
            &value as *const i32 as usize,
            throw_info,
            function.image.base
        ]
    );
    // It's on its way to a catch block.
    let uncaught: unsafe extern "win64" fn() -> bool =
        unsafe { cpp("?uncaught_exception@std@@YA_NXZ") };
    assert!(unsafe { uncaught() });
}

#[test]
fn library_errors_throw_standard_exceptions() {
    let length_error: unsafe extern "win64" fn(*const u8) =
        unsafe { cpp("?_Xlength_error@std@@YAXPEBD@Z") };
    unsafe { length_error(c"string too long".as_ptr().cast()) };
    assert_eq!(
        take_events(),
        [
            format!("raise {CXX:#x} 1 4"),
            "type .?AVlength_error@std@@".to_owned(),
            "type .?AVlogic_error@std@@".to_owned(),
            "type .?AVexception@std@@".to_owned(),
            "what string too long".to_owned(),
        ]
    );
}

/// The (name, size) of each type a raised C++ exception can be caught as.
fn raised_types() -> Vec<(String, i32)> {
    let raised = RAISED.with(|r| r.borrow().clone());
    let (base, throw) = (raised[3], raised[2] as *const u32);
    unsafe {
        let list = (base + *throw.add(3) as usize) as *const u32;
        (0..*list as usize)
            .map(|i| {
                let catchable = (base + *list.add(1 + i) as usize) as *const CatchableType;
                let descriptor = base + (*catchable).type_descriptor as usize;
                let name = CStr::from_ptr((descriptor + 16) as *const _);
                (name.to_str().unwrap().to_owned(), (*catchable).size)
            })
            .collect()
    }
}

#[test]
fn standard_exceptions_fit_a_catch_by_value() {
    // `catch (std::exception e)` has room for 24 bytes, and the copy
    // constructor must not write more.
    let bad_function_call: unsafe extern "win64" fn() = unsafe { cpp("?_Xfunc@tr1@std@@YAXXZ") };
    unsafe { bad_function_call() };
    take_events();
    assert_eq!(
        raised_types(),
        [
            (".?AVbad_function_call@tr1@std@@".to_owned(), 24),
            (".?AVexception@std@@".to_owned(), 24),
        ]
    );
    let length_error: unsafe extern "win64" fn(*const u8) =
        unsafe { cpp("?_Xlength_error@std@@YAXPEBD@Z") };
    unsafe { length_error(c"long".as_ptr().cast()) };
    take_events();
    assert_eq!(
        raised_types(),
        [
            (".?AVlength_error@std@@".to_owned(), 56),
            (".?AVlogic_error@std@@".to_owned(), 56),
            (".?AVexception@std@@".to_owned(), 24),
        ]
    );
    let raised = RAISED.with(|r| r.borrow().clone());
    unsafe {
        let list = (raised[3] + *(raised[2] as *const u32).add(3) as usize) as *const u32;
        let exception = (raised[3] + *list.add(3) as usize) as *const CatchableType;
        let copy: unsafe extern "win64" fn(*mut u8, usize) -> *mut u8 =
            std::mem::transmute(raised[3] + (*exception).copy as usize);
        // The thrown object is gone with the throwing function's frame, so
        // copy one of our own.
        let new: unsafe extern "win64" fn(*mut u8, *const *const i8) -> *mut u8 =
            c("??0exception@std@@QEAA@AEBQEBD@Z");
        let mut source = [0u8; 56];
        new(source.as_mut_ptr(), &c"long".as_ptr());
        let mut copied = [0xabu8; 56];
        copy(copied.as_mut_ptr(), source.as_ptr() as usize);
        assert!(copied[24..].iter().all(|&b| b == 0xab));
        let what: unsafe extern "win64" fn(*const u8) -> *const i8 =
            c("?what@exception@std@@UEBAPEBDXZ");
        assert_eq!(CStr::from_ptr(what(copied.as_ptr())), c"long");
        let drop: unsafe extern "win64" fn(*mut u8) = c("??1exception@std@@UEAA@XZ");
        drop(copied.as_mut_ptr());
        drop(source.as_mut_ptr());
    }
}

#[test]
fn by_reference_only_types_are_not_caught_by_value() {
    const BY_REFERENCE_ONLY: u32 = 2;
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut function = Function::new(".?AVThing@@", catch_thing as *const () as usize, 0);
    let thrown = function.thrown(
        &[(".?AVThing@@", 0)],
        BY_REFERENCE_ONLY,
        4,
        copy_thing as *const () as usize,
        0,
    );
    let mut frame = Frame::new();
    let thing = 7u32;
    let throw_info = function.image.address(thrown.throw_info);
    let mut record = Record::new(
        CXX,
        1,
        &[
            VC6 as usize,
            &thing as *const u32 as usize,
            throw_info,
            function.image.base,
        ],
    );
    assert_eq!(function.handle(&mut record, &mut frame), 1);
    assert!(take_events().is_empty());
}

#[test]
fn uncaught_exception_counts_rethrows_and_except_blocks() {
    unsafe extern "win64" fn filter(_pointers: *mut [usize; 2], _frame: usize) -> i32 {
        1
    }
    let uncaught: unsafe extern "win64" fn() -> bool =
        unsafe { cpp("?uncaught_exception@std@@YA_NXZ") };
    let throw: unsafe extern "win64" fn(usize, usize) = unsafe { c("_CxxThrowException") };
    // `throw;` sends an exception on its way again.
    unsafe { throw(0, 0) };
    take_events();
    assert!(unsafe { uncaught() });

    // `__except` catches it.
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut image = Image::new(&[filter as *const () as usize]);
    let table = image.ints(&[
        1,
        image.code(0) as i32,
        image.code(0x40) as i32,
        image.rva(filter as *const () as usize) as i32,
        image.code(0x80) as i32,
    ]);
    let mut frame = Frame::new();
    let mut dispatch = Dispatch {
        control_pc: image.address(image.code(0x10)),
        image_base: image.base,
        function_entry: std::ptr::null(),
        establisher_frame: frame.address(),
        target_ip: 0,
        context: 0,
        language_handler: 0,
        handler_data: image.address(table) as *const u32,
        history_table: 0,
        scope_index: 0,
        fill: 0,
    };
    let thing = 1u32;
    let mut record = Record::new(CXX, 1, &[VC6 as usize, &thing as *const u32 as usize, 0, 0]);
    let handler: Handler = unsafe { c("__C_specific_handler") };
    unsafe { handler(&mut record, frame.address(), 0, &mut dispatch) };
    take_events();
    assert!(!unsafe { uncaught() });
}

#[test]
fn recalloc_zeroes_everything_after_the_old_size() {
    unsafe {
        let recalloc: unsafe extern "win64" fn(*mut u8, usize, usize) -> *mut u8 = c("_recalloc");
        let free: unsafe extern "win64" fn(*mut u8) = c("free");
        let block = recalloc(std::ptr::null_mut(), 1, 10);
        block.write_bytes(0xff, 10);
        // Shrinking keeps the block, with its old bytes after the new size.
        let block = recalloc(block, 1, 1);
        let block = recalloc(block, 1, 16);
        assert_eq!(*block, 0xff);
        assert_eq!(std::slice::from_raw_parts(block.add(1), 15), [0; 15]);
        free(block);
    }
}

#[test]
fn recalloc_zeroes_after_a_strdup_copy() {
    // The Mac's malloc zeroes memory when it's freed, which would hide old
    // bytes, so this runs again with MallocScribble, which fills new memory
    // with 0xaa as Windows' can leave it.
    if std::env::var_os("MallocScribble").is_none() {
        let name = "recalloc_zeroes_after_a_strdup_copy";
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env("MallocScribble", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    unsafe {
        let strdup: unsafe extern "win64" fn(*const u8) -> *mut u8 = c("_strdup");
        let recalloc: unsafe extern "win64" fn(*mut u8, usize, usize) -> *mut u8 = c("_recalloc");
        let free: unsafe extern "win64" fn(*mut u8) = c("free");
        let text = c"twenty letters long!";
        let copy = strdup(text.as_ptr().cast());
        let copied = text.to_bytes_with_nul().len();
        // Grows into the block's extra bytes, which needn't move it.
        let grown = recalloc(copy, 1, 32);
        assert_eq!(
            std::slice::from_raw_parts(grown, copied),
            text.to_bytes_with_nul()
        );
        assert_eq!(
            std::slice::from_raw_parts(grown.add(copied), 32 - copied),
            [0; 11]
        );
        free(grown);
    }
}

#[test]
fn only_one_thread_takes_a_facets_last_reference() {
    let decref: unsafe extern "win64" fn(usize) -> usize =
        unsafe { cpp("?_Decref@facet@locale@std@@QEAAPEAV123@XZ") };
    const THREADS: usize = 8;
    for _ in 0..300 {
        // A facet: its function table, then its count.
        let facet = [0usize, THREADS];
        let address = facet.as_ptr() as usize;
        let barrier = std::sync::Barrier::new(THREADS);
        let last = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    barrier.wait();
                    if unsafe { decref(address) } != 0 {
                        last.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(last.into_inner(), 1);
    }
}

#[test]
fn new_and_delete() {
    unsafe {
        let new: unsafe extern "win64" fn(usize) -> *mut u8 = c("??2@YAPEAX_K@Z");
        let delete: unsafe extern "win64" fn(*mut u8) = c("??3@YAXPEAX@Z");
        let block = new(24);
        assert!(!block.is_null());
        block.write_bytes(0xab, 24);
        delete(block);
    }
}

#[test]
fn c_specific_handler_unwinds_to_the_except_block() {
    unsafe extern "win64" fn filter(pointers: *mut [usize; 2], _frame: usize) -> i32 {
        let code = unsafe { (*((*pointers)[0] as *const Record)).code };
        event(format!("filter {code:#x}"));
        1
    }
    let _lock = MEMORY_LOCK.lock().unwrap();
    let mut image = Image::new(&[filter as *const () as usize]);
    let begin = image.code(0);
    let target = image.code(0x80);
    let table = image.ints(&[
        1,
        begin as i32,
        image.code(0x40) as i32,
        image.rva(filter as *const () as usize) as i32,
        target as i32,
    ]);
    let mut frame = Frame::new();
    let mut dispatch = Dispatch {
        control_pc: image.address(image.code(0x10)),
        image_base: image.base,
        function_entry: std::ptr::null(),
        establisher_frame: frame.address(),
        target_ip: 0,
        context: 0,
        language_handler: 0,
        handler_data: image.address(table) as *const u32,
        history_table: 0,
        scope_index: 0,
        fill: 0,
    };
    let mut record = Record::new(0xC000_0094, 0, &[]);
    let handler: Handler = unsafe { c("__C_specific_handler") };
    unsafe { handler(&mut record, frame.address(), 0, &mut dispatch) };
    let target = image.address(target);
    assert_eq!(
        take_events(),
        [
            "filter 0xc0000094".to_owned(),
            format!("unwind 0xc0000094 to {target:#x} 0xc0000094")
        ]
    );
}

// printf and scanf.

/// Formats with _vsnprintf, whose argument list is 8 bytes for each.
fn format(format: &CStr, args: &[u64]) -> String {
    let vsnprintf: unsafe extern "win64" fn(*mut u8, usize, *const i8, *const u64) -> i32 =
        unsafe { c("_vsnprintf") };
    let mut buffer = [0u8; 256];
    let n = unsafe {
        vsnprintf(
            buffer.as_mut_ptr(),
            buffer.len(),
            format.as_ptr(),
            args.as_ptr(),
        )
    };
    assert!(n >= 0);
    String::from_utf8(buffer[..n as usize].to_vec()).unwrap()
}

fn float(value: f64) -> u64 {
    value.to_bits()
}

#[test]
fn printf_formats_like_visual_cpp_2010() {
    assert_eq!(
        format(
            c"%5.2f|%-6d|%+d|%05d|%x|%X|%o|%#x",
            &[float(3.257), 42, 7, -42i64 as u64, 255, 255, 8, 255]
        ),
        " 3.26|42    |+7|-0042|ff|FF|10|0xff"
    );
    assert_eq!(
        format(
            c"%e|%.3E|%g|%g|%g|%G",
            &[
                float(1234.5),
                float(0.000123),
                float(100000.0),
                float(1e6),
                float(0.0001),
                float(1e-5)
            ]
        ),
        "1.234500e+003|1.230E-004|100000|1e+006|0.0001|1E-005"
    );
    let hello = c"hello".as_ptr() as u64;
    assert_eq!(
        format(
            c"%s|%.2s|%5s|%c|%%|%*d",
            &[hello, hello, c"ab".as_ptr() as u64, b'Z' as u64, 4, 42]
        ),
        "hello|he|   ab|Z|%|  42"
    );
    assert_eq!(format(c"%p", &[0x1234]), "0000000000001234");
    assert_eq!(
        format(c"%I64d|%llu|%Iu", &[i64::MIN as u64, u64::MAX, 7]),
        "-9223372036854775808|18446744073709551615|7"
    );
    assert_eq!(
        format(
            c"%f|%f|%f|%.1f",
            &[
                float(f64::INFINITY),
                float(f64::NAN),
                float(-f64::NAN),
                float(0.05)
            ]
        ),
        "1.#INF00|1.#QNAN0|-1.#IND00|0.1"
    );
    let wide = wide("wide");
    assert_eq!(
        format(c"%ls|%S", &[wide.as_ptr() as u64, wide.as_ptr() as u64]),
        "wide|wide"
    );
    assert_eq!(format(c"(null) %s", &[0]), "(null) (null)");
}

#[test]
fn narrow_c_writes_the_byte_itself() {
    let vsnprintf: unsafe extern "win64" fn(*mut u8, usize, *const i8, *const u64) -> i32 =
        unsafe { c("_vsnprintf") };
    let mut buffer = [0u8; 8];
    let args = [0xe9u64, 0x41];
    let n = unsafe { vsnprintf(buffer.as_mut_ptr(), 8, c"%c%c".as_ptr(), args.as_ptr()) };
    assert_eq!(&buffer[..n as usize], [0xe9, 0x41]);
}

#[test]
fn printf_truncation() {
    unsafe {
        let vsnprintf: unsafe extern "win64" fn(*mut u8, usize, *const i8, *const u64) -> i32 =
            c("_vsnprintf");
        let mut buffer = [b'#'; 8];
        let n = vsnprintf(buffer.as_mut_ptr(), 4, c"hello".as_ptr(), [].as_ptr());
        assert_eq!(n, -1);
        assert_eq!(&buffer, b"hell####");
        let vscprintf: unsafe extern "win64" fn(*const i8, *const u64) -> i32 = c("_vscprintf");
        assert_eq!(vscprintf(c"%d".as_ptr(), [12345].as_ptr()), 5);
    }
}

#[test]
fn variadic_sprintf_and_sscanf() {
    unsafe {
        let sprintf: unsafe extern "win64" fn(*mut u8, *const i8, ...) -> i32 = c("sprintf");
        let mut buffer = [0u8; 64];
        let n = sprintf(
            buffer.as_mut_ptr(),
            c"%d-%s-%.1f-%c".as_ptr(),
            7i32,
            c"x".as_ptr(),
            2.5f64,
            b'q' as i32,
        );
        assert_eq!(CStr::from_bytes_until_nul(&buffer).unwrap(), c"7-x-2.5-q");
        assert_eq!(n, 9);

        let sscanf: unsafe extern "win64" fn(*const i8, *const i8, ...) -> i32 = c("sscanf");
        let (mut i, mut d, mut x) = (0i32, 0f64, 0u32);
        let mut word = [0u8; 16];
        let n = sscanf(
            c"12 abc 3.5 ff".as_ptr(),
            c"%d %s %lf %x".as_ptr(),
            &mut i,
            word.as_mut_ptr(),
            &mut d,
            &mut x,
        );
        assert_eq!((n, i, d, x), (4, 12, 3.5, 255));
        assert_eq!(CStr::from_bytes_until_nul(&word).unwrap(), c"abc");

        let sscanf_s: unsafe extern "win64" fn(*const i8, *const i8, ...) -> i32 = c("sscanf_s");
        let mut small = [0u8; 4];
        let n = sscanf_s(
            c"toolong".as_ptr(),
            c"%s".as_ptr(),
            small.as_mut_ptr(),
            small.len() as u32,
        );
        assert_eq!(n, 0);
        let n = sscanf_s(
            c"ok 9".as_ptr(),
            c"%s %d".as_ptr(),
            small.as_mut_ptr(),
            small.len() as u32,
            &mut i,
        );
        assert_eq!((n, i), (2, 9));
        assert_eq!(CStr::from_bytes_until_nul(&small).unwrap(), c"ok");
    }
}

// Strings and numbers.

fn errno() -> i32 {
    unsafe {
        let errno: unsafe extern "win64" fn() -> *mut i32 = c("_errno");
        *errno()
    }
}

#[test]
fn number_conversion() {
    unsafe {
        let strtod: unsafe extern "win64" fn(*const i8, *mut *const i8) -> f64 = c("strtod");
        let text = c"  1.5e3xyz".as_ptr();
        let mut end = std::ptr::null();
        assert_eq!(strtod(text, &mut end), 1500.0);
        assert_eq!(end.offset_from(text), 7);
        assert_eq!(strtod(c"1d2".as_ptr(), &mut end), 100.0);
        assert_eq!(strtod(c"-.25".as_ptr(), std::ptr::null_mut()), -0.25);

        let strtol: unsafe extern "win64" fn(*const i8, *mut *const i8, i32) -> i32 = c("strtol");
        assert_eq!(strtol(c"  -0x1A".as_ptr(), std::ptr::null_mut(), 16), -26);
        assert_eq!(strtol(c"0777".as_ptr(), std::ptr::null_mut(), 0), 511);
        assert_eq!(
            strtol(c"99999999999".as_ptr(), std::ptr::null_mut(), 10),
            i32::MAX
        );
        assert_eq!(errno(), 34);
        let strtoul: unsafe extern "win64" fn(*const i8, *mut *const i8, i32) -> u32 = c("strtoul");
        assert_eq!(strtoul(c"-1".as_ptr(), std::ptr::null_mut(), 10), u32::MAX);
        let strtoui64: unsafe extern "win64" fn(*const i8, *mut *const i8, i32) -> u64 =
            c("_strtoui64");
        assert_eq!(
            strtoui64(c"18446744073709551615".as_ptr(), std::ptr::null_mut(), 10),
            u64::MAX
        );
        let atoi: unsafe extern "win64" fn(*const i8) -> i32 = c("atoi");
        assert_eq!(atoi(c" 42z".as_ptr()), 42);
        let itoa: unsafe extern "win64" fn(i32, *mut u8, i32) -> *mut u8 = c("_itoa");
        let mut buffer = [0u8; 40];
        itoa(-255, buffer.as_mut_ptr(), 16);
        // Bases other than 10 show the bits of a negative number.
        assert_eq!(CStr::from_bytes_until_nul(&buffer).unwrap(), c"ffffff01");
    }
}

#[test]
fn string_functions() {
    unsafe {
        let stricmp: unsafe extern "win64" fn(*const i8, *const i8) -> i32 = c("_stricmp");
        assert_eq!(stricmp(c"Hello".as_ptr(), c"hELLO".as_ptr()), 0);
        assert!(stricmp(c"apple".as_ptr(), c"Banana".as_ptr()) < 0);

        let strncpy_s: unsafe extern "win64" fn(*mut u8, usize, *const i8, usize) -> i32 =
            c("strncpy_s");
        let mut buffer = [b'#'; 8];
        assert_eq!(
            strncpy_s(buffer.as_mut_ptr(), 4, c"hello".as_ptr(), usize::MAX),
            80
        );
        assert_eq!(CStr::from_bytes_until_nul(&buffer).unwrap(), c"hel");

        let strcat_s: unsafe extern "win64" fn(*mut u8, usize, *const i8) -> i32 = c("strcat_s");
        let mut buffer = *b"ab\0\0\0\0\0\0";
        assert_eq!(strcat_s(buffer.as_mut_ptr(), 8, c"cd".as_ptr()), 0);
        assert_eq!(CStr::from_bytes_until_nul(&buffer).unwrap(), c"abcd");
        assert_eq!(strcat_s(buffer.as_mut_ptr(), 6, c"efgh".as_ptr()), 34);
        assert_eq!(buffer[0], 0);

        let strtok: unsafe extern "win64" fn(*mut u8, *const i8) -> *const i8 = c("strtok");
        let mut text = *b",a,,b c\0";
        let mut words = Vec::new();
        let mut word = strtok(text.as_mut_ptr(), c", ".as_ptr());
        while !word.is_null() {
            words.push(CStr::from_ptr(word).to_str().unwrap().to_owned());
            word = strtok(std::ptr::null_mut(), c", ".as_ptr());
        }
        assert_eq!(words, ["a", "b", "c"]);

        let strstr: unsafe extern "win64" fn(*const i8, *const i8) -> *const i8 = c("strstr");
        let haystack = c"find the needle";
        assert_eq!(
            strstr(haystack.as_ptr(), c"needle".as_ptr()).offset_from(haystack.as_ptr()),
            9
        );
        assert!(strstr(haystack.as_ptr(), c"pin".as_ptr()).is_null());

        let wcsicmp: unsafe extern "win64" fn(*const u16, *const u16) -> i32 = c("_wcsicmp");
        assert_eq!(
            wcsicmp(wide("Data\\X").as_ptr(), wide("data\\x").as_ptr()),
            0
        );

        let mbstowcs: unsafe extern "win64" fn(*mut u16, *const i8, usize) -> usize = c("mbstowcs");
        let mut units = [0u16; 8];
        assert_eq!(mbstowcs(units.as_mut_ptr(), c"h\xc3\xa9".as_ptr(), 8), 2);
        assert_eq!(&units[..3], &[b'h' as u16, 0xe9, 0]);
    }
}

#[test]
fn math_and_the_control_word() {
    unsafe {
        let frexp: unsafe extern "win64" fn(f64, *mut i32) -> f64 = c("frexp");
        let mut exponent = 0;
        assert_eq!(frexp(48.0, &mut exponent), 0.75);
        assert_eq!(exponent, 6);
        let modf: unsafe extern "win64" fn(f64, *mut f64) -> f64 = c("modf");
        let mut whole = 0.0;
        assert_eq!(modf(-2.5, &mut whole), -0.5);
        assert_eq!(whole, -2.0);
        let controlfp: unsafe extern "win64" fn(u32, u32) -> u32 = c("_controlfp");
        let old = controlfp(0, 0);
        // Round toward zero, then back.
        let changed = controlfp(0x300, 0x300);
        assert_eq!(changed & 0x300, 0x300);
        let floor: unsafe extern "win64" fn(f64) -> f64 = c("floor");
        assert_eq!(floor(-1.5), -2.0);
        controlfp(old, 0xffff_ffff);
        assert_eq!(controlfp(0, 0), old);
    }
}

// Files.

type File = *mut u8;

#[test]
fn fclose_waits_for_a_thread_that_locked_the_file() {
    std::fs::create_dir_all(fake_mac_path("C:\\locked")).unwrap();
    let fopen: unsafe extern "win64" fn(*const i8, *const i8) -> File = unsafe { c("fopen") };
    let fclose: unsafe extern "win64" fn(File) -> i32 = unsafe { c("fclose") };
    let lock: unsafe extern "win64" fn(File) = unsafe { c("_lock_file") };
    let unlock: unsafe extern "win64" fn(File) = unsafe { c("_unlock_file") };
    let file = unsafe { fopen(c"C:\\locked\\file.txt".as_ptr(), c"w".as_ptr()) } as usize;
    assert_ne!(file, 0);
    let (locked, is_locked) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || unsafe {
        lock(file as File);
        locked.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        unlock(file as File);
    });
    is_locked.recv().unwrap();
    let (closed, is_closed) = std::sync::mpsc::channel();
    std::thread::spawn(move || closed.send(unsafe { fclose(file as File) }).unwrap());
    let result = is_closed.recv_timeout(std::time::Duration::from_secs(5));
    assert_eq!(result, Ok(0), "fclose never finished");
    holder.join().unwrap();
}

#[test]
fn text_files_turn_newlines_into_crlf() {
    std::fs::create_dir_all(fake_mac_path("C:\\text")).unwrap();
    unsafe {
        let fopen: unsafe extern "win64" fn(*const i8, *const i8) -> File = c("fopen");
        let fputs: unsafe extern "win64" fn(*const i8, File) -> i32 = c("fputs");
        let fclose: unsafe extern "win64" fn(File) -> i32 = c("fclose");
        let fgets: unsafe extern "win64" fn(*mut u8, i32, File) -> *mut u8 = c("fgets");
        let fgetc: unsafe extern "win64" fn(File) -> i32 = c("fgetc");
        let ungetc: unsafe extern "win64" fn(i32, File) -> i32 = c("ungetc");
        let ftell: unsafe extern "win64" fn(File) -> i32 = c("ftell");
        let fseek: unsafe extern "win64" fn(File, i32, i32) -> i32 = c("fseek");
        let feof: unsafe extern "win64" fn(File) -> i32 = c("feof");
        let fread: unsafe extern "win64" fn(*mut u8, usize, usize, File) -> usize = c("fread");

        let path = c"C:\\text\\lines.txt";
        let file = fopen(path.as_ptr(), c"w".as_ptr());
        assert!(!file.is_null());
        assert!(fputs(c"a\nb\n".as_ptr(), file) >= 0);
        assert_eq!(fclose(file), 0);
        assert_eq!(
            std::fs::read(fake_mac_path("C:\\text\\lines.txt")).unwrap(),
            b"a\r\nb\r\n"
        );

        let file = fopen(path.as_ptr(), c"r".as_ptr());
        let mut line = [0u8; 16];
        assert!(!fgets(line.as_mut_ptr(), 16, file).is_null());
        assert_eq!(CStr::from_bytes_until_nul(&line).unwrap(), c"a\n");
        assert_eq!(ftell(file), 3);
        assert_eq!(fgetc(file), b'b' as i32);
        assert_eq!(ungetc(b'x' as i32, file), b'x' as i32);
        assert_eq!(fgetc(file), b'x' as i32);
        assert_eq!(fgetc(file), b'\n' as i32);
        assert_eq!(fgetc(file), -1);
        assert_ne!(feof(file), 0);
        fclose(file);

        let file = fopen(path.as_ptr(), c"rb".as_ptr());
        let mut bytes = [0u8; 16];
        assert_eq!(fread(bytes.as_mut_ptr(), 1, 16, file), 6);
        assert_eq!(&bytes[..6], b"a\r\nb\r\n");
        assert_eq!(fseek(file, 1, 0), 0);
        assert_eq!(fgetc(file), b'\r' as i32);
        assert_eq!(fseek(file, 0, 2), 0);
        assert_eq!(ftell(file), 6);
        fclose(file);

        assert!(fopen(c"C:\\text\\missing.txt".as_ptr(), c"r".as_ptr()).is_null());
        assert_eq!(errno(), 2);
        let access: unsafe extern "win64" fn(*const i8, i32) -> i32 = c("_access");
        assert_eq!(access(path.as_ptr(), 0), 0);
        assert_eq!(access(c"C:\\text\\missing.txt".as_ptr(), 0), -1);
    }
}

#[test]
fn full_paths_start_at_the_current_folder() {
    unsafe {
        let fullpath: unsafe extern "win64" fn(*mut u8, *const i8, usize) -> *mut u8 =
            c("_fullpath");
        let mut buffer = [0u8; 260];
        assert!(!fullpath(buffer.as_mut_ptr(), c"data\\..\\x.txt".as_ptr(), 260).is_null());
        assert_eq!(
            CStr::from_bytes_until_nul(&buffer).unwrap(),
            c"C:\\game\\x.txt"
        );
        fullpath(buffer.as_mut_ptr(), c"D:/a/./b".as_ptr(), 260);
        assert_eq!(CStr::from_bytes_until_nul(&buffer).unwrap(), c"D:\\a\\b");
    }
}

// Starting, and the rest of the runtime.

#[test]
fn main_gets_windows_arguments() {
    unsafe {
        let getmainargs: unsafe extern "win64" fn(
            *mut i32,
            *mut *const *const i8,
            *mut *const *const i8,
            i32,
            *const i32,
        ) -> i32 = c("__getmainargs");
        let (mut argc, mut argv, mut envp) = (0, std::ptr::null(), std::ptr::null());
        let new_mode = 0;
        assert_eq!(
            getmainargs(&mut argc, &mut argv, &mut envp, 0, &new_mode),
            0
        );
        let strings = |list: *const *const i8| {
            let mut strings = Vec::new();
            let mut i = 0;
            while !(*list.add(i)).is_null() {
                strings.push(CStr::from_ptr(*list.add(i)).to_str().unwrap().to_owned());
                i += 1;
            }
            strings
        };
        assert_eq!(argc, 5);
        assert_eq!(
            strings(argv),
            ["C:\\game\\JustCause3.exe", "a", "b c", "d\"e", "f\\g"]
        );
        assert_eq!(strings(envp), ["A=1", "B=2"]);
        let acmdln = address("msvcr100.dll", "_acmdln") as *const *const i8;
        assert_eq!(CStr::from_ptr(*acmdln).to_str().unwrap(), COMMAND_LINE);
    }
}

#[test]
fn runtime_odds_and_ends() {
    unsafe {
        let srand: unsafe extern "win64" fn(u32) = c("srand");
        let rand: unsafe extern "win64" fn() -> i32 = c("rand");
        srand(1);
        assert_eq!([rand(), rand(), rand()], [41, 18467, 6334]);

        unsafe extern "win64" fn compare(a: *const i32, b: *const i32) -> i32 {
            unsafe { (*a).cmp(&*b) as i32 }
        }
        let qsort: unsafe extern "win64" fn(
            *mut i32,
            usize,
            usize,
            unsafe extern "win64" fn(*const i32, *const i32) -> i32,
        ) = c("qsort");
        let mut numbers = [5, -1, 9, 3, 3, 0, 12, -7];
        qsort(numbers.as_mut_ptr(), numbers.len(), 4, compare);
        assert_eq!(numbers, [-7, -1, 0, 3, 3, 5, 9, 12]);

        let gmtime: unsafe extern "win64" fn(*const i64) -> *const [i32; 9] = c("_gmtime64");
        let time = 951_825_600i64; // 2000-02-29 12:00:00
        let tm = *gmtime(&time);
        assert_eq!(tm, [0, 0, 12, 29, 1, 100, 2, 59, 0]);
        let strftime: unsafe extern "win64" fn(
            *mut u8,
            usize,
            *const i8,
            *const [i32; 9],
        ) -> usize = c("strftime");
        let mut buffer = [0u8; 64];
        let n = strftime(
            buffer.as_mut_ptr(),
            64,
            c"%Y-%m-%d %H:%M:%S %a %b %j".as_ptr(),
            &tm,
        );
        assert_eq!(&buffer[..n], b"2000-02-29 12:00:00 Tue Feb 060");

        let ldiv: unsafe extern "win64" fn(i32, i32) -> u64 = c("ldiv");
        let result = ldiv(-7, 2);
        assert_eq!(
            (result as u32 as i32, (result >> 32) as u32 as i32),
            (-3, -1)
        );

        let initterm_e: unsafe extern "win64" fn(*const usize, *const usize) -> i32 =
            c("_initterm_e");
        unsafe extern "win64" fn ok() -> i32 {
            event("ok");
            0
        }
        unsafe extern "win64" fn fails() -> i32 {
            event("fails");
            7
        }
        let table = [
            ok as *const () as usize,
            0,
            fails as *const () as usize,
            ok as *const () as usize,
        ];
        assert_eq!(initterm_e(table.as_ptr(), table.as_ptr().add(4)), 7);
        assert_eq!(take_events(), ["ok", "fails"]);
    }
}

// msvcp100's streams.

/// A stream buffer like the game's: its own function table over ours,
/// writing to EVENTS.
unsafe fn game_streambuf() -> *mut usize {
    unsafe extern "win64" fn overflow(_this: *mut usize, c: i32) -> i32 {
        OUTPUT.with(|output| output.borrow_mut().push(c as u8));
        c
    }
    unsafe extern "win64" fn sync(_this: *mut usize) -> i32 {
        event("sync");
        0
    }
    static TABLE: OnceLock<usize> = OnceLock::new();
    unsafe {
        let this = Box::leak(Box::new([0usize; 14])).as_mut_ptr();
        let new: unsafe extern "win64" fn(*mut usize) -> *mut usize =
            cpp("??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ");
        new(this);
        let ours = *this as *const usize;
        let table = *TABLE.get_or_init(|| {
            // MSVCP100's table: no _Xsgetn_s, so sync is 13th.
            let mut table = std::slice::from_raw_parts(ours, 15).to_vec();
            table[3] = overflow as *const () as usize;
            table[13] = sync as *const () as usize;
            Box::leak(table.into_boxed_slice()).as_ptr() as usize
        });
        *this = table;
        this
    }
}

thread_local! {
    static OUTPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn take_output() -> String {
    OUTPUT.with(|output| String::from_utf8(std::mem::take(&mut *output.borrow_mut())).unwrap())
}

const STREAMBUF: &str = "?$basic_streambuf@DU?$char_traits@D@std@@@std@@";
const OSTREAM: &str = "?$basic_ostream@DU?$char_traits@D@std@@@std@@";
const ISTREAM: &str = "?$basic_istream@DU?$char_traits@D@std@@@std@@";

#[test]
fn stream_buffer_reads_its_buffer() {
    unsafe {
        let this = game_streambuf();
        let mut text = *b"hello";
        let setg: unsafe extern "win64" fn(*mut usize, *mut u8, *mut u8, *mut u8) =
            cpp(&format!("?setg@{STREAMBUF}IEAAXPEAD00@Z"));
        let p = text.as_mut_ptr();
        setg(this, p, p, p.add(5));
        let sbumpc: unsafe extern "win64" fn(*mut usize) -> i32 =
            cpp(&format!("?sbumpc@{STREAMBUF}QEAAHXZ"));
        assert_eq!(sbumpc(this), b'h' as i32);
        let in_avail: unsafe extern "win64" fn(*mut usize) -> i64 =
            cpp(&format!("?in_avail@{STREAMBUF}QEAA_JXZ"));
        assert_eq!(in_avail(this), 4);
        let sgetn: unsafe extern "win64" fn(*mut usize, *mut u8, i64) -> i64 =
            cpp(&format!("?sgetn@{STREAMBUF}QEAA_JPEAD_J@Z"));
        let mut got = [0u8; 10];
        assert_eq!(sgetn(this, got.as_mut_ptr(), 10), 4);
        assert_eq!(&got[..4], b"ello");
        assert_eq!(sbumpc(this), -1);
        // gptr, which the game reads itself.
        assert_eq!(**(this.add(8) as *const *const *const u8), p.add(5));

        let sputn: unsafe extern "win64" fn(*mut usize, *const u8, i64) -> i64 =
            cpp(&format!("?sputn@{STREAMBUF}QEAA_JPEBD_J@Z"));
        assert_eq!(sputn(this, b"out".as_ptr(), 3), 3);
        assert_eq!(take_output(), "out");

        let pubseekoff: unsafe extern "win64" fn(
            *mut usize,
            *mut [i64; 3],
            i64,
            i32,
            i32,
        ) -> *mut [i64; 3] = cpp(&format!("?pubseekoff@{STREAMBUF}QEAA?AV?$fpos@H@2@_JHH@Z"));
        let mut position = [0i64; 3];
        assert_eq!(
            pubseekoff(this, &mut position, 0, 1, 1),
            &mut position as *mut _
        );
        assert_eq!(position[0] + position[1], -1);

        let drop: unsafe extern "win64" fn(*mut usize) = cpp(&format!("??1{STREAMBUF}UEAA@XZ"));
        drop(this);
    }
}

#[test]
fn output_stream_formats_numbers() {
    unsafe {
        let streambuf = game_streambuf();
        // basic_ostream: its table of virtual base offsets, then basic_ios.
        let stream = Box::leak(Box::new([0usize; 13])).as_mut_ptr();
        let new: unsafe extern "win64" fn(*mut usize, *mut usize, bool, i32) -> *mut usize = cpp(
            &format!("??0{OSTREAM}QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z"),
        );
        new(stream, streambuf, false, 1);
        let ios = stream.add(1) as *mut u8;
        assert_eq!(*ios.add(0x10).cast::<i32>(), 0, "state");
        assert_eq!(*ios.add(0x18).cast::<i32>(), 0x201, "flags");
        assert_eq!(*ios.add(0x48).cast::<*mut usize>(), streambuf);

        let put_int: unsafe extern "win64" fn(*mut usize, i32) -> *mut usize =
            cpp(&format!("??6{OSTREAM}QEAAAEAV01@H@Z"));
        let put_u64: unsafe extern "win64" fn(*mut usize, u64) -> *mut usize =
            cpp(&format!("??6{OSTREAM}QEAAAEAV01@_K@Z"));
        put_int(stream, 42);
        *ios.add(0x28).cast::<i64>() = 5; // width
        *ios.add(0x58) = b'*'; // fill
        put_int(stream, -3);
        *ios.add(0x18).cast::<i32>() = 0x800 | 0x8; // hex, showbase
        put_u64(stream, 255);
        *ios.add(0x18).cast::<i32>() = 0x200 | 0x20 | 0x40; // dec, showpos, left
        *ios.add(0x28).cast::<i64>() = 4;
        put_int(stream, 7);
        let endl: unsafe extern "win64" fn(*mut usize) -> *mut usize =
            cpp("?endl@std@@YAAEAV?$basic_ostream@DU?$char_traits@D@std@@@1@AEAV21@@Z");
        let put_manipulator: unsafe extern "win64" fn(*mut usize, usize) -> *mut usize =
            cpp(&format!("??6{OSTREAM}QEAAAEAV01@P6AAEAV01@AEAV01@@Z@Z"));
        put_manipulator(stream, endl as usize);
        let write: unsafe extern "win64" fn(*mut usize, *const u8, i64) -> *mut usize =
            cpp(&format!("?write@{OSTREAM}QEAAAEAV12@PEBD_J@Z"));
        write(stream, b"end".as_ptr(), 3);
        assert_eq!(take_output(), "42***-30xff+7**\nend");
        assert_eq!(take_events(), ["sync"]);

        let drop: unsafe extern "win64" fn(*mut u8) = cpp(&format!("??1{OSTREAM}UEAA@XZ"));
        drop(ios);
        let drop_ios: unsafe extern "win64" fn(*mut u8) =
            cpp("??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ");
        drop_ios(ios);
        assert_eq!(
            *(ios as *const usize),
            address("msvcp100.dll", "??_7ios_base@std@@6B@")
        );
    }
}

#[test]
fn input_stream_reads_numbers() {
    unsafe {
        let streambuf = game_streambuf();
        let mut text = *b"  123 0x1f x";
        let setg: unsafe extern "win64" fn(*mut usize, *mut u8, *mut u8, *mut u8) =
            cpp(&format!("?setg@{STREAMBUF}IEAAXPEAD00@Z"));
        let p = text.as_mut_ptr();
        setg(streambuf, p, p, p.add(text.len()));
        let stream = Box::leak(Box::new([0usize; 14])).as_mut_ptr();
        let new: unsafe extern "win64" fn(*mut usize, *mut usize, bool, i32) -> *mut usize = cpp(
            &format!("??0{ISTREAM}QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z"),
        );
        new(stream, streambuf, false, 1);
        let ios = stream.add(2) as *mut u8;
        let get: unsafe extern "win64" fn(*mut usize, *mut u32) -> *mut usize =
            cpp(&format!("??5{ISTREAM}QEAAAEAV01@AEAI@Z"));
        let mut value = 0;
        get(stream, &mut value);
        assert_eq!(value, 123);
        *ios.add(0x18).cast::<i32>() = 0x1; // skipws, any base
        get(stream, &mut value);
        assert_eq!(value, 31);
        assert_eq!(*ios.add(0x10).cast::<i32>(), 0);
        get(stream, &mut value);
        assert_eq!(value, 31);
        assert_eq!(*ios.add(0x10).cast::<i32>(), 2, "fail");

        let clear: unsafe extern "win64" fn(*mut u8, i32, bool) =
            cpp("?clear@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z");
        clear(ios, 0, false);
        let read: unsafe extern "win64" fn(*mut usize, *mut u8, i64) -> *mut usize =
            cpp(&format!("?read@{ISTREAM}QEAAAEAV12@PEAD_J@Z"));
        let mut rest = [0u8; 8];
        read(stream, rest.as_mut_ptr(), 8);
        // The failed read skipped the space.
        assert_eq!(&rest[..1], b"x");
        assert_eq!(*stream.add(1), 1, "count");
        assert_eq!(*ios.add(0x10).cast::<i32>(), 3, "eof and fail");
    }
}

#[test]
fn locales_make_codecvt_that_changes_nothing() {
    unsafe {
        let streambuf = game_streambuf();
        let getloc: unsafe extern "win64" fn(*mut usize, *mut usize) -> *mut usize =
            cpp(&format!("?getloc@{STREAMBUF}QEBA?AVlocale@2@XZ"));
        let mut locale = 0usize;
        getloc(streambuf, &mut locale);
        let global: unsafe extern "win64" fn() -> usize =
            cpp("?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ");
        assert_eq!(locale, global());
        // The game's use_facet: no facet in the locale, so it asks _Getcat.
        assert_eq!(*((locale + 0x18) as *const usize), 0, "facet count");
        let id = address("msvcp100.dll", "?id@?$codecvt@DDH@std@@2V0locale@2@A") as *mut usize;
        let id_number: unsafe extern "win64" fn(*mut usize) -> usize =
            cpp("??Bid@locale@std@@QEAA_KXZ");
        let number = id_number(id);
        assert_ne!(number, 0);
        assert_eq!(id_number(id), number);
        let getcat: unsafe extern "win64" fn(*mut usize, *const usize) -> usize =
            cpp("?_Getcat@?$codecvt@DDH@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z");
        let mut facet = 0usize;
        assert_eq!(getcat(&mut facet, &locale), 2);
        assert_ne!(facet, 0);
        let incref: unsafe extern "win64" fn(usize) = cpp("?_Incref@facet@locale@std@@QEAAXXZ");
        let decref: unsafe extern "win64" fn(usize) -> usize =
            cpp("?_Decref@facet@locale@std@@QEAAPEAV123@XZ");
        incref(facet);
        let always_noconv: unsafe extern "win64" fn(usize) -> bool =
            cpp("?always_noconv@codecvt_base@std@@QEBA_NXZ");
        assert!(always_noconv(facet));
        type Convert = unsafe extern "win64" fn(
            usize,
            *mut i32,
            *const u8,
            *const u8,
            *mut *const u8,
            *mut u8,
            *mut u8,
            *mut *mut u8,
        ) -> i32;
        let convert_in: Convert = cpp("?in@?$codecvt@DDH@std@@QEBAHAEAHPEBD1AEAPEBDPEAD3AEAPEAD@Z");
        let (mut state, from, mut to) = (0, *b"abc", [0u8; 3]);
        let (mut from_next, mut to_next) = (std::ptr::null(), std::ptr::null_mut());
        let result = convert_in(
            facet,
            &mut state,
            from.as_ptr(),
            from.as_ptr().add(3),
            &mut from_next,
            to.as_mut_ptr(),
            to.as_mut_ptr().add(3),
            &mut to_next,
        );
        assert_eq!(result, 3, "noconv");
        assert_eq!(from_next, from.as_ptr());
        // The last reference gives the facet back to be deleted.
        assert_eq!(decref(facet), facet);
        // The global locale is never deleted.
        assert_eq!(decref(locale), 0);
    }
}

#[test]
fn fiopen_opens_files_for_filebuf() {
    std::fs::create_dir_all(fake_mac_path("C:\\fiopen")).unwrap();
    unsafe {
        let fiopen: unsafe extern "win64" fn(*const u16, i32, i32) -> File =
            cpp("?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z");
        let fwrite: unsafe extern "win64" fn(*const u8, usize, usize, File) -> usize = c("fwrite");
        let fclose: unsafe extern "win64" fn(File) -> i32 = c("fclose");
        let ftell: unsafe extern "win64" fn(File) -> i32 = c("ftell");
        let path = wide("C:\\fiopen\\data.bin");
        let file = fiopen(path.as_ptr(), 0x02 | 0x20, 0x40); // out | binary
        assert!(!file.is_null());
        assert_eq!(fwrite(b"12345\n".as_ptr(), 1, 6, file), 6);
        fclose(file);
        assert_eq!(
            std::fs::read(fake_mac_path("C:\\fiopen\\data.bin")).unwrap(),
            b"12345\n"
        );
        let file = fiopen(path.as_ptr(), 0x01 | 0x04 | 0x20, 0x40); // in | ate | binary
        assert_eq!(ftell(file), 6);
        fclose(file);
        // _Noreplace with a file that's there.
        assert!(fiopen(path.as_ptr(), 0x02 | 0x80, 0x40).is_null());
        // in | trunc isn't a mode.
        assert!(fiopen(path.as_ptr(), 0x01 | 0x10, 0x40).is_null());
    }
}
