//! C++ exceptions, C's `__try`, `setjmp` and `longjmp`, and the
//! std::exception classes.
//!
//! These work the way Visual C++'s do on 64-bit Windows. `throw` calls
//! [`cxx_throw`], which raises exception 0xE06D7363 with the loader's
//! RaiseException. The loader walks the stack with each function's unwind
//! information and calls its handler: `__CxxFrameHandler3` for C++ functions
//! and `__C_specific_handler` for C functions with `__try`. The compiler puts
//! tables after each function that say which code is in which `try`, which
//! types each `catch` takes, and which destructors to run. When a `catch`
//! matches, the handler calls RtlUnwindEx with STATUS_UNWIND_CONSOLIDATE,
//! which runs the destructors of the frames in between, then calls our catch
//! trampoline to run the catch block. RtlUnwindEx then
//! continues the function at the address the catch block returns.
//!
//! The functions that sit on the stack between the game's frames (throwing,
//! catching and `longjmp`) are assembly with their own unwind information,
//! which they give the loader with RtlAddFunctionTable, so the loader can
//! walk through them like Microsoft's.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{c_bytes, code, free, malloc_copy, named, windows};

pub(super) const CXX_EXCEPTION: u32 = 0xE06D_7363;
const MAGIC_VC6: u32 = 0x1993_0520;
const MAGIC_VC7: u32 = 0x1993_0521;
const MAGIC_VC8: u32 = 0x1993_0522;

const NONCONTINUABLE: u32 = 0x1;
const UNWINDING: u32 = 0x2;
const EXIT_UNWIND: u32 = 0x4;
const TARGET_UNWIND: u32 = 0x20;
const UNWIND_CONSOLIDATE: u32 = 0x8000_0029;
const LONGJUMP: u32 = 0x8000_0026;

const CONTINUE_EXECUTION: u32 = 0;
const CONTINUE_SEARCH: u32 = 1;

/// Windows' EXCEPTION_RECORD.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExceptionRecord {
    pub code: u32,
    pub flags: u32,
    pub record: *mut ExceptionRecord,
    pub address: usize,
    pub count: u32,
    pub info: [usize; 15],
}

impl ExceptionRecord {
    const fn new(code: u32, flags: u32) -> Self {
        Self {
            code,
            flags,
            record: std::ptr::null_mut(),
            address: 0,
            count: 0,
            info: [0; 15],
        }
    }

    /// Whether this is a C++ exception from Visual C++.
    fn is_cxx(&self) -> bool {
        self.code == CXX_EXCEPTION
            && self.count >= 3
            && (MAGIC_VC6 as usize..=MAGIC_VC8 as usize).contains(&self.info[0])
    }

    /// Whether this is `throw;`, which throws the exception being handled.
    fn is_rethrow(&self) -> bool {
        self.is_cxx() && self.info[1] == 0 && self.info[2] == 0
    }
}

/// Windows' DISPATCHER_CONTEXT, which the loader gives each handler.
#[repr(C)]
pub struct DispatcherContext {
    pub control_pc: usize,
    pub image_base: usize,
    pub function_entry: *const RuntimeFunction,
    pub establisher_frame: usize,
    pub target_ip: usize,
    pub context: *mut c_void,
    pub language_handler: usize,
    pub handler_data: *const c_void,
    pub history_table: *mut c_void,
    pub scope_index: u32,
    pub fill: u32,
}

/// Windows' RUNTIME_FUNCTION: where a function is, from its module's base.
#[repr(C)]
pub struct RuntimeFunction {
    pub begin: u32,
    pub end: u32,
    pub unwind: u32,
}

/// Space for a Windows CONTEXT.
#[repr(C, align(16))]
struct Context([u8; 0x4d0]);

type RaiseException = unsafe extern "win64" fn(u32, u32, u32, *const usize);
type RtlUnwindEx =
    unsafe extern "win64" fn(usize, usize, *mut ExceptionRecord, usize, *mut Context, *mut c_void);
type RtlPcToFileHeader = unsafe extern "win64" fn(usize, *mut usize) -> usize;
type RtlAddFunctionTable = unsafe extern "win64" fn(*const RuntimeFunction, u32, usize) -> u8;

/// Calls RtlUnwindEx, which doesn't return when it works.
unsafe fn unwind(
    frame: usize,
    target: usize,
    record: *mut ExceptionRecord,
    value: usize,
    history: *mut c_void,
) {
    let Some(unwind) = windows::<RtlUnwindEx>("RtlUnwindEx") else {
        crate::log!("crt: RtlUnwindEx is missing");
        terminate();
    };
    register_functions();
    let mut context = Context([0; 0x4d0]);
    unwind(frame, target, record, value, &mut context, history);
}

// The compiler's tables, in Visual C++'s layout. Positions are offsets from
// the module's base ("RVAs").

#[repr(C)]
#[allow(dead_code)]
struct FuncInfo {
    magic: u32,
    max_state: i32,
    unwind_map: u32,
    try_count: u32,
    try_map: u32,
    ip_count: u32,
    ip_map: u32,
    /// Where the function keeps 8 bytes for us, from its frame. The
    /// function sets them to -2.
    unwind_help: i32,
    es_list: u32,
    flags: u32,
}

#[repr(C)]
struct UnwindEntry {
    prev: i32,
    action: u32,
}

#[repr(C)]
struct TryBlock {
    low: i32,
    high: i32,
    catch_high: i32,
    catch_count: i32,
    catches: u32,
}

#[repr(C)]
struct Catch {
    adjectives: u32,
    type_descriptor: u32,
    /// Where the caught object goes, from the function's frame.
    object: i32,
    handler: u32,
    /// Where a catch block's frame keeps its function's frame.
    frame: u32,
}

#[repr(C)]
struct IpState {
    ip: u32,
    state: i32,
}

#[repr(C)]
pub(super) struct ThrowInfo {
    attributes: u32,
    destructor: u32,
    forward_compat: u32,
    catchable_types: u32,
}

#[repr(C)]
pub(super) struct CatchableType {
    properties: u32,
    type_descriptor: u32,
    this_offset: i32,
    vbase_offset: i32,
    vbase_index: i32,
    size: i32,
    copy: u32,
}

const IS_CONST: u32 = 1;
const IS_VOLATILE: u32 = 2;
const IS_REFERENCE: u32 = 8;
const IS_SIMPLE_TYPE: u32 = 1;
/// The type can only be caught by reference, not copied.
const BY_REFERENCE_ONLY: u32 = 2;
const HAS_VIRTUAL_BASE: u32 = 4;
/// /EHs: the function only catches C++ exceptions.
const SYNCHRONOUS: u32 = 1;

/// The thing `rva` points to in the module at `base`. 0 is null.
fn at<T>(base: usize, rva: u32) -> *const T {
    match rva {
        0 => std::ptr::null(),
        _ => (base + rva as usize) as *const T,
    }
}

/// The name in a type descriptor, such as ".?AVexception@std@@".
unsafe fn type_name<'a>(descriptor: *const u8) -> &'a [u8] {
    c_bytes(descriptor.add(16))
}

/// A catch block that's running on this thread.
struct Running {
    record: ExceptionRecord,
    /// The record RtlUnwindEx gave the catch trampoline, which identifies it.
    consolidation: usize,
    rethrown: bool,
}

thread_local! {
    /// The catch blocks that are running, innermost last.
    static CATCHING: RefCell<Vec<Running>> = const { RefCell::new(Vec::new()) };
    /// C++ exceptions thrown but not caught yet.
    static THROWING: Cell<i32> = const { Cell::new(0) };
}

/// Whether a C++ exception is on its way to a catch block.
pub(super) fn uncaught() -> bool {
    THROWING.get() > 0
}

/// The exception that the innermost running catch block handles.
fn current() -> Option<ExceptionRecord> {
    CATCHING.with(|running| running.borrow().last().map(|catch| catch.record))
}

/// The state a function is in at `pc`: which objects exist and which `try`
/// it's in.
unsafe fn state_at(info: &FuncInfo, base: usize, pc: usize) -> i32 {
    let map = at::<IpState>(base, info.ip_map);
    let mut state = -1;
    for i in 0..info.ip_count as usize {
        let entry = &*map.add(i);
        if base + entry.ip as usize > pc {
            break;
        }
        state = entry.state;
    }
    state
}

/// Runs the destructors that take a function from `state` back to `target`.
unsafe fn local_unwind(info: &FuncInfo, base: usize, frame: usize, mut state: i32, target: i32) {
    let map = at::<UnwindEntry>(base, info.unwind_map);
    while state > target {
        if state >= info.max_state || map.is_null() {
            crate::log!("crt: a function's unwind state {state} is out of range");
            terminate();
        }
        let entry = &*map.add(state as usize);
        if entry.action != 0 {
            code::<unsafe extern "win64" fn(usize, usize)>(base + entry.action as usize)(0, frame);
        }
        state = entry.prev;
    }
}

/// The function's two cookies: the state that unwinding has reached
/// (-2: none), and the highest state the search has seen (-1: none).
unsafe fn unwind_help(info: &FuncInfo, frame: usize) -> *mut i32 {
    (frame as isize + info.unwind_help as isize) as *mut i32
}

unsafe fn try_blocks<'a>(info: &FuncInfo, base: usize) -> &'a [TryBlock] {
    match info.try_count {
        0 => &[],
        n => std::slice::from_raw_parts(at(base, info.try_map), n as usize),
    }
}

unsafe fn catches<'a>(block: &TryBlock, base: usize) -> &'a [Catch] {
    match block.catch_count {
        n if n > 0 => std::slice::from_raw_parts(at(base, block.catches), n as usize),
        _ => &[],
    }
}

/// `__CxxFrameHandler3`, msvcrt's `__CxxFrameHandler`: the handler of
/// functions that use C++ exceptions.
unsafe extern "win64" fn cxx_frame_handler(
    record: *mut ExceptionRecord,
    frame: usize,
    context: *mut c_void,
    dispatch: *mut DispatcherContext,
) -> u32 {
    let dispatch = &*dispatch;
    let info = &*at::<FuncInfo>(dispatch.image_base, *dispatch.handler_data.cast::<u32>());
    frame_handler(&mut *record, frame, context, dispatch, info)
}

unsafe fn frame_handler(
    record: &mut ExceptionRecord,
    frame: usize,
    context: *mut c_void,
    dispatch: &DispatcherContext,
    info: &FuncInfo,
) -> u32 {
    let magic = info.magic & 0x1fff_ffff;
    if !(MAGIC_VC6..=MAGIC_VC8).contains(&magic) {
        crate::log!("crt: unknown C++ function information {magic:#x}");
        return CONTINUE_SEARCH;
    }
    if magic >= MAGIC_VC8
        && info.flags & SYNCHRONOUS != 0
        && !record.is_cxx()
        && record.code != UNWIND_CONSOLIDATE
        && record.code != LONGJUMP
    {
        return CONTINUE_SEARCH;
    }
    let base = dispatch.image_base;
    let state = state_at(info, base, dispatch.control_pc);

    // A catch block is a function of its own, with its own frame. It keeps
    // its function's frame, where the function's objects are.
    let mut parent = frame;
    let mut in_catch: Option<&TryBlock> = None;
    if !dispatch.function_entry.is_null() {
        let begin = (*dispatch.function_entry).begin;
        for block in try_blocks(info, base).iter().rev() {
            if state > block.high && state <= block.catch_high {
                for catch in catches(block, base) {
                    if catch.handler == begin {
                        in_catch = Some(block);
                        parent = *((frame + catch.frame as usize) as *const usize);
                    }
                }
            }
        }
    }

    if record.flags & (UNWINDING | EXIT_UNWIND) != 0 {
        if info.max_state == 0 {
            return CONTINUE_SEARCH;
        }
        let target = match record.flags & TARGET_UNWIND {
            0 => None,
            _ if record.code == UNWIND_CONSOLIDATE && record.info[0] == catch_trampoline() => {
                Some(record.info[3] as i32)
            }
            _ => Some(state_at(info, base, dispatch.target_ip)),
        };
        match in_catch {
            // Leaving a catch block destroys its own objects.
            Some(block) => {
                local_unwind(info, base, parent, state, target.unwrap_or(block.high));
            }
            None => {
                let help = unwind_help(info, parent);
                let current = if *help == -2 { state } else { *help };
                let target = target.unwrap_or(-1);
                local_unwind(info, base, parent, current, target);
                *help = target;
            }
        }
        return CONTINUE_SEARCH;
    }
    if info.try_count == 0 {
        return CONTINUE_SEARCH;
    }

    let mut throw = std::ptr::null::<ThrowInfo>();
    if record.is_cxx() {
        if record.is_rethrow() {
            let Some(handled) = current() else {
                crate::log!("crt: throw; without an exception");
                terminate();
            };
            let flags = record.flags;
            *record = handled;
            record.flags = flags;
        }
        throw = record.info[2] as *const ThrowInfo;
        if magic >= MAGIC_VC7 && !throw.is_null() && (*throw).forward_compat != 0 {
            type Custom = unsafe extern "win64" fn(
                *mut ExceptionRecord,
                usize,
                *mut c_void,
                *const DispatcherContext,
                *const FuncInfo,
                i32,
                usize,
                u32,
            ) -> u32;
            let custom = code::<Custom>(record.info[3] + (*throw).forward_compat as usize);
            return custom(record, frame, context, dispatch, info, 0, 0, 0);
        }
    }
    find_catch(
        record, frame, parent, dispatch, info, throw, in_catch, state,
    );
    CONTINUE_SEARCH
}

/// Looks for a catch block in this function that takes the exception, and
/// if there is one, unwinds the stack to it. `throw` is null for exceptions
/// that aren't C++ exceptions, which only `catch (...)` takes.
#[allow(clippy::too_many_arguments)]
unsafe fn find_catch(
    record: &mut ExceptionRecord,
    frame: usize,
    parent: usize,
    dispatch: &DispatcherContext,
    info: &FuncInfo,
    throw: *const ThrowInfo,
    in_catch: Option<&TryBlock>,
    mut state: i32,
) {
    let base = dispatch.image_base;
    // After a throw from a catch block, its function's own frame is searched
    // too, from the catch block's state, so the same try doesn't catch it.
    let help = unwind_help(info, parent);
    if state > *help.add(1) {
        *help.add(1) = state;
    } else {
        state = *help.add(1);
    }
    for block in try_blocks(info, base) {
        if state < block.low || state > block.high {
            continue;
        }
        if let Some(outer) = in_catch
            && (block.low <= outer.high || block.high > outer.catch_high)
        {
            continue;
        }
        for catch in catches(block, base) {
            let catch_type = at::<u8>(base, catch.type_descriptor);
            let is_ellipsis = catch_type.is_null() || type_name(catch_type).is_empty();
            if throw.is_null() {
                if !is_ellipsis {
                    continue;
                }
            } else {
                let Some(found) = find_type(&*throw, record.info[3], catch_type, catch.adjectives)
                else {
                    continue;
                };
                if !is_ellipsis && catch.object != 0 {
                    copy_object(record, parent, catch, &*found);
                }
            }
            let mut consolidate = ExceptionRecord::new(UNWIND_CONSOLIDATE, NONCONTINUABLE);
            consolidate.count = 7;
            consolidate.info[0] = catch_trampoline();
            consolidate.info[1] = parent;
            consolidate.info[2] = info as *const FuncInfo as usize;
            consolidate.info[3] = block.low as usize;
            consolidate.info[4] = record as *mut ExceptionRecord as usize;
            consolidate.info[5] = base + catch.handler as usize;
            consolidate.info[6] = in_catch.is_none() as usize;
            unwind(
                frame,
                dispatch.control_pc,
                &mut consolidate,
                0,
                dispatch.history_table,
            );
            return;
        }
    }
}

/// The type in the exception's list that `catch_type` takes, if any. Null
/// `catch_type` is `catch (...)`, which takes the first.
unsafe fn find_type(
    throw: &ThrowInfo,
    throw_base: usize,
    catch_type: *const u8,
    adjectives: u32,
) -> Option<*const CatchableType> {
    let list = at::<i32>(throw_base, throw.catchable_types);
    if list.is_null() {
        return None;
    }
    let types = list.add(1).cast::<u32>();
    for i in 0..(*list).max(0) as usize {
        let found = at::<CatchableType>(throw_base, *types.add(i));
        if catch_type.is_null() || type_name(catch_type).is_empty() {
            return Some(found);
        }
        let thrown_type = at::<u8>(throw_base, (*found).type_descriptor);
        if thrown_type != catch_type && type_name(thrown_type) != type_name(catch_type) {
            continue;
        }
        if throw.attributes & IS_CONST != 0 && adjectives & IS_CONST == 0 {
            continue;
        }
        if throw.attributes & IS_VOLATILE != 0 && adjectives & IS_VOLATILE == 0 {
            continue;
        }
        if (*found).properties & BY_REFERENCE_ONLY != 0 && adjectives & IS_REFERENCE == 0 {
            continue;
        }
        return Some(found);
    }
    None
}

/// The part of `object` that has the caught type, such as a base class.
unsafe fn adjust(found: &CatchableType, object: usize) -> usize {
    if object == 0 {
        return 0;
    }
    let mut this = object;
    if found.vbase_offset >= 0 {
        let table = *((object as isize + found.vbase_offset as isize) as *const usize);
        let offset = *((table as isize + found.vbase_index as isize) as *const i32);
        this = (object as isize + found.vbase_offset as isize + offset as isize) as usize;
    }
    (this as isize + found.this_offset as isize) as usize
}

/// Puts the thrown object where the catch block expects it.
unsafe fn copy_object(
    record: &ExceptionRecord,
    parent: usize,
    catch: &Catch,
    found: &CatchableType,
) {
    let object = record.info[1];
    let destination = (parent as isize + catch.object as isize) as *mut usize;
    if catch.adjectives & IS_REFERENCE != 0 {
        *destination = adjust(found, object);
    } else if found.properties & IS_SIMPLE_TYPE != 0 {
        std::ptr::copy(
            object as *const u8,
            destination.cast::<u8>(),
            found.size as usize,
        );
        if found.size as usize == size_of::<usize>() {
            *destination = adjust(found, *destination);
        }
    } else if found.copy != 0 {
        let copy = record.info[3] + found.copy as usize;
        if found.properties & HAS_VIRTUAL_BASE != 0 {
            code::<unsafe extern "win64" fn(usize, usize, i32)>(copy)(
                destination as usize,
                adjust(found, object),
                1,
            );
        } else {
            code::<unsafe extern "win64" fn(usize, usize)>(copy)(
                destination as usize,
                adjust(found, object),
            );
        }
    } else {
        let source = adjust(found, object) as *const u8;
        std::ptr::copy(source, destination.cast::<u8>(), found.size as usize);
    }
}

/// Calls the exception's destructor.
unsafe fn destroy(record: &ExceptionRecord) {
    let throw = record.info[2] as *const ThrowInfo;
    if record.info[1] == 0 || throw.is_null() || (*throw).destructor == 0 {
        return;
    }
    let destructor = record.info[3] + (*throw).destructor as usize;
    code::<unsafe extern "win64" fn(usize)>(destructor)(record.info[1]);
}

/// Called by the catch trampoline before a catch block. Returns the block.
unsafe extern "win64" fn catch_enter(consolidation: *const ExceptionRecord) -> usize {
    let consolidation = &*consolidation;
    let record = *(consolidation.info[4] as *const ExceptionRecord);
    CATCHING.with(|running| {
        running.borrow_mut().push(Running {
            record,
            consolidation: consolidation as *const ExceptionRecord as usize,
            rethrown: false,
        })
    });
    if record.is_cxx() {
        THROWING.set((THROWING.get() - 1).max(0));
    }
    consolidation.info[5]
}

/// Called by the catch trampoline after a catch block, which returned where
/// its function continues.
unsafe extern "win64" fn catch_leave(
    consolidation: *const ExceptionRecord,
    continuation: usize,
) -> usize {
    let consolidation = &*consolidation;
    end_catch(consolidation as *const ExceptionRecord as usize);
    let info = &*(consolidation.info[2] as *const FuncInfo);
    let help = unwind_help(info, consolidation.info[1]);
    if consolidation.info[6] != 0 {
        *help = -2;
    }
    *help.add(1) = -1;
    continuation
}

/// Ends a catch block. Destroys its exception unless the block threw it
/// again or another running block has it.
unsafe fn end_catch(consolidation: usize) {
    let ended = CATCHING.with(|running| {
        let mut running = running.borrow_mut();
        let i = running
            .iter()
            .rposition(|c| c.consolidation == consolidation)?;
        let ended = running.remove(i);
        let shared = running
            .iter()
            .any(|other| other.record.is_cxx() && other.record.info[1] == ended.record.info[1]);
        Some((ended, shared))
    });
    if let Some((ended, false)) = ended
        && !ended.rethrown
        && ended.record.is_cxx()
    {
        destroy(&ended.record);
    }
}

/// The catch trampoline's handler. Exceptions that leave a catch block pass
/// through it: it notes `throw;` and ends the catch block when unwinding.
unsafe extern "win64" fn catch_handler(
    record: *mut ExceptionRecord,
    frame: usize,
    _context: *mut c_void,
    _dispatch: *mut DispatcherContext,
) -> u32 {
    // The trampoline keeps the consolidation record at its frame + 0x30.
    let consolidation = *((frame + 0x30) as *const usize);
    let record = &*record;
    if record.flags & (UNWINDING | EXIT_UNWIND) != 0 {
        end_catch(consolidation);
    } else if record.is_cxx() {
        CATCHING.with(|running| {
            let mut running = running.borrow_mut();
            if let Some(catch) = running
                .iter_mut()
                .rev()
                .find(|c| c.consolidation == consolidation)
                && (record.is_rethrow() || record.info[1] == catch.record.info[1])
            {
                catch.rethrown = true;
            }
        });
    }
    CONTINUE_SEARCH
}

/// Fills in `_CxxThrowException`'s exception parameters. Returns
/// RaiseException.
unsafe extern "win64" fn throw_parameters(
    object: usize,
    throw_info: usize,
    parameters: *mut usize,
) -> usize {
    let mut base = 0;
    if throw_info != 0
        && let Some(find) = windows::<RtlPcToFileHeader>("RtlPcToFileHeader")
    {
        find(throw_info, &mut base);
    }
    let parameters = std::slice::from_raw_parts_mut(parameters, 4);
    parameters.copy_from_slice(&[MAGIC_VC6 as usize, object, throw_info, base]);
    // `throw;` sends the handled exception on its way again too.
    THROWING.set(THROWING.get() + 1);
    raise_exception()
}

/// RaiseException, or a function that stops the game if there isn't one.
unsafe fn raise_exception() -> usize {
    unsafe extern "win64" fn missing(_: u32, _: u32, _: u32, _: *const usize) {
        crate::log!("crt: RaiseException is missing");
        terminate();
    }
    register_functions();
    match windows::<RaiseException>("RaiseException") {
        Some(raise) => raise as usize,
        None => missing as *const () as usize,
    }
}

// The exceptions our own code throws, numbered as the assembly passes them:
// 0 std::bad_alloc, 1 std::length_error, 2 std::out_of_range and
// 3 std::tr1::bad_function_call.

/// Our exception objects. The first part is std::exception's layout; the
/// string after it is empty, as std::logic_error's would be.
const OBJECT_SIZE: usize = 56;
/// std::exception's size, which std::bad_alloc and
/// std::tr1::bad_function_call add nothing to.
const EXCEPTION_SIZE: usize = 24;
/// Which of the names below are std::logic_error or derive from it, so have
/// the string.
const HAS_STRING: [bool; 6] = [false, false, true, true, true, false];

/// Builds a standard exception in `object` and its exception parameters.
/// Returns RaiseException.
unsafe extern "win64" fn standard_parameters(
    message: *const u8,
    kind: u32,
    object: *mut u8,
    parameters: *mut usize,
) -> usize {
    let types = standard_types();
    std::ptr::write_bytes(object, 0, OBJECT_SIZE);
    exception_new_copy(object.cast(), &message);
    *object.add(48).cast::<usize>() = 15; // the empty string's capacity
    let parameters = std::slice::from_raw_parts_mut(parameters, 4);
    let throw = &types.throws[kind as usize] as *const ThrowInfo as usize;
    parameters.copy_from_slice(&[MAGIC_VC6 as usize, object as usize, throw, types.base]);
    THROWING.set(THROWING.get() + 1);
    raise_exception()
}

/// Microsoft's tables for our exceptions, in our own memory.
#[repr(C)]
struct StandardTypes {
    names: [[u8; 48]; 6],
    types: [CatchableType; 6],
    lists: [[u32; 4]; 4],
    throws: [ThrowInfo; 4],
    /// What the tables' offsets are from: below them and our functions.
    base: usize,
}

static STANDARD_TYPES: super::Shared<StandardTypes> =
    super::Shared::new(unsafe { std::mem::zeroed() });

fn standard_types() -> &'static StandardTypes {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe { build_standard_types(STANDARD_TYPES.get()) });
    unsafe { &*STANDARD_TYPES.get() }
}

unsafe fn build_standard_types(types: *mut StandardTypes) {
    const NAMES: [&[u8]; 6] = [
        b".?AVexception@std@@",
        b".?AVbad_alloc@std@@",
        b".?AVlogic_error@std@@",
        b".?AVlength_error@std@@",
        b".?AVout_of_range@std@@",
        b".?AVbad_function_call@tr1@std@@",
    ];
    // Each exception and its base classes, as indexes into NAMES, in the
    // assembly's numbering.
    const LISTS: [&[usize]; 4] = [&[1, 0], &[3, 2, 0], &[4, 2, 0], &[5, 0]];
    let copy = standard_copy as *const () as usize;
    let copy_exception = exception_copy as *const () as usize;
    let destructor = exception_drop as *const () as usize;
    let base = (types as usize)
        .min(copy)
        .min(copy_exception)
        .min(destructor);
    let rva = |address: usize| u32::try_from(address - base).expect("our code is under 4 GB");
    let types = &mut *types;
    for (i, name) in NAMES.iter().enumerate() {
        types.names[i][16..16 + name.len()].copy_from_slice(name);
        // A catch by value has room for just the type it names.
        let (size, copy) = match HAS_STRING[i] {
            true => (OBJECT_SIZE, copy),
            false => (EXCEPTION_SIZE, copy_exception),
        };
        types.types[i] = CatchableType {
            properties: 0,
            type_descriptor: rva(types.names[i].as_ptr() as usize),
            this_offset: 0,
            vbase_offset: -1,
            vbase_index: 0,
            size: size as i32,
            copy: rva(copy),
        };
    }
    for (i, list) in LISTS.iter().enumerate() {
        types.lists[i][0] = list.len() as u32;
        for (j, &index) in list.iter().enumerate() {
            types.lists[i][j + 1] = rva(&types.types[index] as *const CatchableType as usize);
        }
        types.throws[i] = ThrowInfo {
            attributes: 0,
            destructor: rva(destructor),
            forward_compat: 0,
            catchable_types: rva(types.lists[i].as_ptr() as usize),
        };
    }
    types.base = base;
}

/// The exception classes' function table: the deleting destructor, then
/// `what`. Before it is the type information, which we don't have.
#[repr(C)]
struct VTable([*const (); 3]);

unsafe impl Sync for VTable {}

static EXCEPTION_VTABLE: VTable = VTable([
    std::ptr::null(),
    exception_delete as *const (),
    exception_what as *const (),
]);

fn exception_vtable() -> usize {
    &EXCEPTION_VTABLE.0[1] as *const *const () as usize
}

/// std::exception's layout.
#[repr(C)]
struct Exception {
    vtable: usize,
    what: *const u8,
    owned: bool,
}

const _: () = assert!(size_of::<Exception>() == EXCEPTION_SIZE);

unsafe extern "win64" fn exception_new(this: *mut Exception) -> *mut Exception {
    this.write(Exception {
        vtable: exception_vtable(),
        what: std::ptr::null(),
        owned: false,
    });
    this
}

/// `exception(const char* const&)`, which copies the message.
unsafe extern "win64" fn exception_new_copy(
    this: *mut Exception,
    message: *const *const u8,
) -> *mut Exception {
    let what = *message;
    let copy = if what.is_null() {
        std::ptr::null()
    } else {
        malloc_copy(c_bytes(what))
    };
    this.write(Exception {
        vtable: exception_vtable(),
        what: copy,
        owned: !what.is_null(),
    });
    this
}

/// `exception(const char* const&, int)`, which keeps the message.
unsafe extern "win64" fn exception_new_keep(
    this: *mut Exception,
    message: *const *const u8,
    _: i32,
) -> *mut Exception {
    this.write(Exception {
        vtable: exception_vtable(),
        what: *message,
        owned: false,
    });
    this
}

unsafe extern "win64" fn exception_copy(
    this: *mut Exception,
    other: *const Exception,
) -> *mut Exception {
    let other = &*other;
    if other.owned {
        exception_new_copy(this, &other.what);
    } else {
        this.write(Exception {
            vtable: exception_vtable(),
            what: other.what,
            owned: false,
        });
    }
    this
}

/// The copy constructor in our exceptions' tables, which also copies the
/// empty string after the std::exception part.
unsafe extern "win64" fn standard_copy(this: *mut u8, other: *const u8) -> *mut u8 {
    std::ptr::copy_nonoverlapping(other, this, OBJECT_SIZE);
    exception_copy(this.cast(), other.cast());
    this
}

unsafe extern "win64" fn exception_drop(this: *mut Exception) {
    let this = &mut *this;
    if this.owned {
        free(this.what as *mut c_void);
        this.what = std::ptr::null();
        this.owned = false;
    }
}

unsafe extern "win64" fn exception_delete(this: *mut Exception, flags: u32) -> *mut Exception {
    exception_drop(this);
    if flags & 1 != 0 {
        free(this.cast());
    }
    this
}

unsafe extern "win64" fn exception_what(this: *const Exception) -> *const u8 {
    match (*this).what {
        what if what.is_null() => c"Unknown exception".as_ptr().cast(),
        what => what,
    }
}

/// `bad_cast(const char*)`.
unsafe extern "win64" fn bad_cast_new(this: *mut Exception, message: *const u8) -> *mut Exception {
    exception_new_copy(this, &message)
}

/// `type_info`'s destructor, which frees the name `name()` made.
unsafe extern "win64" fn type_info_drop(this: *mut usize) {
    let name = this.add(1);
    if *name != 0 {
        free(*name as *mut c_void);
        *name = 0;
    }
}

unsafe extern "win64" fn clean_type_info_names(_: *mut c_void) {}

static TERMINATE: AtomicUsize = AtomicUsize::new(0);
static UNEXPECTED: AtomicUsize = AtomicUsize::new(0);

/// `std::terminate`: calls the game's handler, then stops the game.
pub(super) unsafe extern "win64" fn terminate() -> ! {
    let handler = TERMINATE.load(Ordering::Relaxed);
    if handler != 0 {
        code::<unsafe extern "win64" fn()>(handler)();
    }
    crate::log!("crt: terminate");
    super::runtime::abort()
}

unsafe extern "win64" fn unexpected() {
    let handler = UNEXPECTED.load(Ordering::Relaxed);
    if handler != 0 {
        code::<unsafe extern "win64" fn()>(handler)();
    }
    terminate();
}

unsafe extern "win64" fn set_terminate(handler: usize) -> usize {
    TERMINATE.swap(handler, Ordering::Relaxed)
}

unsafe extern "win64" fn set_unexpected(handler: usize) -> usize {
    UNEXPECTED.swap(handler, Ordering::Relaxed)
}

#[repr(C)]
struct ScopeRecord {
    begin: u32,
    end: u32,
    handler: u32,
    target: u32,
}

/// `__C_specific_handler`: the handler of C functions that use `__try`.
unsafe extern "win64" fn c_specific_handler(
    record: *mut ExceptionRecord,
    frame: usize,
    context: *mut c_void,
    dispatch: *mut DispatcherContext,
) -> u32 {
    let dispatch = &mut *dispatch;
    let base = dispatch.image_base;
    let table = dispatch.handler_data.cast::<u32>();
    let scopes = std::slice::from_raw_parts(table.add(1).cast::<ScopeRecord>(), *table as usize);
    let pc = dispatch.control_pc.wrapping_sub(base) as u32;
    let flags = (*record).flags;
    if flags & (UNWINDING | EXIT_UNWIND) == 0 {
        let mut pointers = [record as usize, context as usize];
        for scope in scopes.iter().skip(dispatch.scope_index as usize) {
            if pc < scope.begin || pc >= scope.end || scope.target == 0 {
                continue;
            }
            let value = match scope.handler {
                1 => 1, // EXCEPTION_EXECUTE_HANDLER
                filter => {
                    type Filter = unsafe extern "win64" fn(*mut [usize; 2], usize) -> i32;
                    code::<Filter>(base + filter as usize)(&mut pointers, frame)
                }
            };
            if value < 0 {
                return CONTINUE_EXECUTION;
            }
            if value > 0 {
                // A C++ exception that `__except` takes is caught too.
                if (*record).is_cxx() {
                    THROWING.set((THROWING.get() - 1).max(0));
                }
                let target = base + scope.target as usize;
                let code = (*record).code as usize;
                unwind_with_context(frame, target, record, code, dispatch);
                return CONTINUE_SEARCH;
            }
        }
        return CONTINUE_SEARCH;
    }
    let target = dispatch.target_ip.wrapping_sub(base) as u32;
    for (i, scope) in scopes
        .iter()
        .enumerate()
        .skip(dispatch.scope_index as usize)
    {
        if pc < scope.begin || pc >= scope.end {
            continue;
        }
        if flags & TARGET_UNWIND != 0 {
            let same_scope = scopes[..i].iter().any(|other| {
                other.begin <= target
                    && target < other.end
                    && other.handler == scope.handler
                    && other.target == scope.target
            });
            if same_scope {
                break;
            }
        }
        if scope.target != 0 {
            if flags & TARGET_UNWIND != 0 && target == scope.target {
                break;
            }
        } else {
            dispatch.scope_index = i as u32 + 1;
            code::<unsafe extern "win64" fn(u8, usize)>(base + scope.handler as usize)(1, frame);
        }
    }
    CONTINUE_SEARCH
}

/// RtlUnwindEx with the dispatcher's own context, as `__C_specific_handler`
/// calls it.
unsafe fn unwind_with_context(
    frame: usize,
    target: usize,
    record: *mut ExceptionRecord,
    value: usize,
    dispatch: &DispatcherContext,
) {
    let Some(unwind) = windows::<RtlUnwindEx>("RtlUnwindEx") else {
        crate::log!("crt: RtlUnwindEx is missing");
        terminate();
    };
    register_functions();
    unwind(
        frame,
        target,
        record,
        value,
        dispatch.context.cast(),
        dispatch.history_table,
    );
}

// What Windows exceptions the C runtime turns into signals.
const ACCESS_VIOLATION: u32 = 0xC000_0005;
const ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
const PRIVILEGED_INSTRUCTION: u32 = 0xC000_0096;

fn signal_for(code: u32) -> Option<(i32, i32)> {
    use super::runtime::{SIGFPE, SIGILL, SIGSEGV};
    Some(match code {
        ACCESS_VIOLATION => (SIGSEGV, 0),
        ILLEGAL_INSTRUCTION | PRIVILEGED_INSTRUCTION => (SIGILL, 0),
        0xC000_008D => (SIGFPE, 0x82), // denormal
        0xC000_008E => (SIGFPE, 0x83), // divide by zero
        0xC000_008F => (SIGFPE, 0x86), // inexact
        0xC000_0090 => (SIGFPE, 0x81), // invalid
        0xC000_0091 => (SIGFPE, 0x84), // overflow
        0xC000_0092 => (SIGFPE, 0x8a), // stack check
        0xC000_0093 => (SIGFPE, 0x85), // underflow
        0xC000_02B4 => (SIGFPE, 0x8e), // multiple faults
        0xC000_02B5 => (SIGFPE, 0x8d), // multiple traps
        _ => return None,
    })
}

/// `_XcptFilter`: the filter around `main`. Runs the game's signal handler
/// for the exception, if it has one.
unsafe extern "win64" fn xcpt_filter(exception: u32, pointers: *mut c_void) -> i32 {
    use super::runtime::{SIG_DFL, SIG_IGN};
    if let Some((signal, fpe)) = signal_for(exception) {
        let handler = super::runtime::signal_handler(signal);
        if handler == SIG_IGN {
            return -1; // EXCEPTION_CONTINUE_EXECUTION
        }
        if handler != SIG_DFL {
            super::runtime::set_signal_handler(signal, SIG_DFL);
            let saved = super::runtime::swap_exception_pointers(pointers);
            if signal == super::runtime::SIGFPE {
                code::<unsafe extern "win64" fn(i32, i32)>(handler)(signal, fpe);
            } else {
                code::<unsafe extern "win64" fn(i32)>(handler)(signal);
            }
            super::runtime::swap_exception_pointers(saved);
            return -1;
        }
    }
    type Filter = unsafe extern "win64" fn(*mut c_void) -> i32;
    match windows::<Filter>("UnhandledExceptionFilter") {
        Some(filter) => filter(pointers),
        None => 0, // EXCEPTION_CONTINUE_SEARCH
    }
}

unsafe extern "win64" fn cpp_xcpt_filter(code: u32, pointers: *mut c_void) -> i32 {
    match code {
        CXX_EXCEPTION => xcpt_filter(code, pointers),
        _ => 0,
    }
}

/// `longjmp`'s buffer.
#[repr(C)]
struct JumpBuffer {
    frame: usize,
    rbx: usize,
    rsp: usize,
    rbp: usize,
    rsi: usize,
    rdi: usize,
    r12: usize,
    r13: usize,
    r14: usize,
    r15: usize,
    rip: usize,
}

/// `_setjmp`. The compiler passes the function's frame in rdx, which
/// `longjmp` unwinds to. 0 means don't unwind.
#[unsafe(naked)]
unsafe extern "win64" fn setjmp() {
    core::arch::naked_asm!(
        "mov [rcx], rdx",
        "mov [rcx + 0x08], rbx",
        "lea rax, [rsp + 8]",
        "mov [rcx + 0x10], rax",
        "mov [rcx + 0x18], rbp",
        "mov [rcx + 0x20], rsi",
        "mov [rcx + 0x28], rdi",
        "mov [rcx + 0x30], r12",
        "mov [rcx + 0x38], r13",
        "mov [rcx + 0x40], r14",
        "mov [rcx + 0x48], r15",
        "mov rax, [rsp]",
        "mov [rcx + 0x50], rax",
        "stmxcsr [rcx + 0x58]",
        "fnstcw [rcx + 0x5c]",
        "movdqu [rcx + 0x60], xmm6",
        "movdqu [rcx + 0x70], xmm7",
        "movdqu [rcx + 0x80], xmm8",
        "movdqu [rcx + 0x90], xmm9",
        "movdqu [rcx + 0xa0], xmm10",
        "movdqu [rcx + 0xb0], xmm11",
        "movdqu [rcx + 0xc0], xmm12",
        "movdqu [rcx + 0xd0], xmm13",
        "movdqu [rcx + 0xe0], xmm14",
        "movdqu [rcx + 0xf0], xmm15",
        "xor eax, eax",
        "ret",
    )
}

/// Fills in `longjmp`'s unwind record. Returns RtlUnwindEx, or 0 if the
/// buffer doesn't ask for unwinding.
unsafe extern "win64" fn longjmp_parameters(
    buffer: *const JumpBuffer,
    record: *mut ExceptionRecord,
) -> usize {
    let mut longjmp = ExceptionRecord::new(LONGJUMP, 0);
    longjmp.count = 1;
    longjmp.info[0] = buffer as usize;
    record.write(longjmp);
    if (*buffer).frame == 0 {
        return 0;
    }
    register_functions();
    windows::<RtlUnwindEx>("RtlUnwindEx").map_or(0, |unwind| unwind as usize)
}

// The assembly functions. They start with their RUNTIME_FUNCTIONs, which are
// relative to the start, then the offsets of the other entry points. The
// unwind information says how each function moves the stack pointer.
//
// Visual C++'s catch blocks are called with rdx = their function's frame, and
// return where it continues. RtlUnwindEx calls the trampoline with
// rcx = the consolidation record, and continues at what it returns.
core::arch::global_asm!(
    ".p2align 4",
    ".globl _justonmac_crt_code",
    ".private_extern _justonmac_crt_code",
    "_justonmac_crt_code:",
    ".long Lcrt_catch - _justonmac_crt_code",
    ".long Lcrt_catch_end - _justonmac_crt_code",
    ".long Lcrt_catch_info - _justonmac_crt_code",
    ".long Lcrt_throw - _justonmac_crt_code",
    ".long Lcrt_throw_end - _justonmac_crt_code",
    ".long Lcrt_throw_info - _justonmac_crt_code",
    ".long Lcrt_standard - _justonmac_crt_code",
    ".long Lcrt_standard_end - _justonmac_crt_code",
    ".long Lcrt_standard_info - _justonmac_crt_code",
    ".long Lcrt_new - _justonmac_crt_code",
    ".long Lcrt_new_end - _justonmac_crt_code",
    ".long Lcrt_new_info - _justonmac_crt_code",
    ".long Lcrt_longjmp - _justonmac_crt_code",
    ".long Lcrt_longjmp_end - _justonmac_crt_code",
    ".long Lcrt_longjmp_info - _justonmac_crt_code",
    // Entry points that don't need unwind information.
    ".long Lcrt_length_error - _justonmac_crt_code",
    ".long Lcrt_out_of_range - _justonmac_crt_code",
    ".long Lcrt_bad_function_call - _justonmac_crt_code",
    //
    ".p2align 4",
    "Lcrt_catch:",
    "sub rsp, 0x38",
    "mov [rsp + 0x30], rcx",
    "call {catch_enter}",
    "mov rcx, [rsp + 0x30]",
    "mov rdx, [rcx + 0x28]",
    "xor ecx, ecx",
    "call rax",
    "mov rdx, rax",
    "mov rcx, [rsp + 0x30]",
    "call {catch_leave}",
    "add rsp, 0x38",
    "ret",
    "Lcrt_catch_end:",
    "Lcrt_catch_handler:",
    "jmp {catch_handler}",
    //
    // _CxxThrowException(object, throw info)
    ".p2align 4",
    "Lcrt_throw:",
    "sub rsp, 0x48",
    "lea r8, [rsp + 0x20]",
    "call {throw_parameters}",
    "mov ecx, 0xE06D7363",
    "mov edx, 1",
    "mov r8d, 4",
    "lea r9, [rsp + 0x20]",
    "call rax",
    "add rsp, 0x48",
    "ret",
    "Lcrt_throw_end:",
    //
    // Throws one of our standard exceptions: rcx = message, edx = kind.
    ".p2align 4",
    "Lcrt_standard:",
    "sub rsp, 0x78",
    "lea r8, [rsp + 0x40]",
    "lea r9, [rsp + 0x20]",
    "call {standard_parameters}",
    "mov ecx, 0xE06D7363",
    "mov edx, 1",
    "mov r8d, 4",
    "lea r9, [rsp + 0x20]",
    "call rax",
    "add rsp, 0x78",
    "ret",
    "Lcrt_standard_end:",
    "Lcrt_length_error:",
    "mov edx, 1",
    "jmp Lcrt_standard",
    "Lcrt_out_of_range:",
    "mov edx, 2",
    "jmp Lcrt_standard",
    "Lcrt_bad_function_call:",
    "lea rcx, [rip + Lcrt_bad_function_call_message]",
    "mov edx, 3",
    "jmp Lcrt_standard",
    //
    // operator new(size), which throws std::bad_alloc when memory runs out.
    ".p2align 4",
    "Lcrt_new:",
    "sub rsp, 0x28",
    "call {allocate}",
    "add rsp, 0x28",
    "test rax, rax",
    "jz 1f",
    "ret",
    "1:",
    "lea rcx, [rip + Lcrt_bad_alloc_message]",
    "xor edx, edx",
    "jmp Lcrt_standard",
    "Lcrt_new_end:",
    //
    // longjmp(buffer, value). Unwinds with RtlUnwindEx if the buffer has a
    // frame. Its record is at rsp + 0x30 and its context at rsp + 0xd0.
    ".p2align 4",
    "Lcrt_longjmp:",
    "sub rsp, 0x5a8",
    "mov [rsp + 0x5b0], rcx",
    "mov [rsp + 0x5b8], rdx",
    "lea rdx, [rsp + 0x30]",
    "call {longjmp_parameters}",
    "test rax, rax",
    "jz 2f",
    "mov rcx, [rsp + 0x5b0]",
    "mov r9d, [rsp + 0x5b8]",
    "test r9d, r9d",
    "jnz 3f",
    "mov r9d, 1",
    "3:",
    "mov rdx, [rcx + 0x50]",
    "mov rcx, [rcx]",
    "lea r8, [rsp + 0x30]",
    "lea r10, [rsp + 0xd0]",
    "mov [rsp + 0x20], r10",
    "mov qword ptr [rsp + 0x28], 0",
    "call rax",
    "2:",
    "mov rcx, [rsp + 0x5b0]",
    "mov eax, [rsp + 0x5b8]",
    "test eax, eax",
    "jnz 4f",
    "mov eax, 1",
    "4:",
    "mov rbx, [rcx + 0x08]",
    "mov rbp, [rcx + 0x18]",
    "mov rsi, [rcx + 0x20]",
    "mov rdi, [rcx + 0x28]",
    "mov r12, [rcx + 0x30]",
    "mov r13, [rcx + 0x38]",
    "mov r14, [rcx + 0x40]",
    "mov r15, [rcx + 0x48]",
    "ldmxcsr [rcx + 0x58]",
    "fnclex",
    "fldcw [rcx + 0x5c]",
    "movdqu xmm6, [rcx + 0x60]",
    "movdqu xmm7, [rcx + 0x70]",
    "movdqu xmm8, [rcx + 0x80]",
    "movdqu xmm9, [rcx + 0x90]",
    "movdqu xmm10, [rcx + 0xa0]",
    "movdqu xmm11, [rcx + 0xb0]",
    "movdqu xmm12, [rcx + 0xc0]",
    "movdqu xmm13, [rcx + 0xd0]",
    "movdqu xmm14, [rcx + 0xe0]",
    "movdqu xmm15, [rcx + 0xf0]",
    "mov rsp, [rcx + 0x10]",
    "jmp qword ptr [rcx + 0x50]",
    "Lcrt_longjmp_end:",
    //
    // UNWIND_INFO: version 1 and flags, prologue size, code count, frame
    // register, then the codes. UWOP_ALLOC_SMALL is 2 | (size - 8) / 8 << 4.
    ".p2align 2",
    "Lcrt_catch_info:",
    ".byte 0x19, 4, 1, 0, 4, 0x62, 0, 0", // exception and unwind handler
    ".long Lcrt_catch_handler - _justonmac_crt_code",
    ".long 0",
    "Lcrt_throw_info:",
    ".byte 0x01, 4, 1, 0, 4, 0x82, 0, 0",
    "Lcrt_standard_info:",
    ".byte 0x01, 4, 1, 0, 4, 0xe2, 0, 0",
    "Lcrt_new_info:",
    ".byte 0x01, 4, 1, 0, 4, 0x42, 0, 0",
    "Lcrt_longjmp_info:",
    ".byte 0x01, 7, 2, 0, 7, 0x01, 0xb5, 0", // UWOP_ALLOC_LARGE, 0x5a8 / 8
    "Lcrt_bad_alloc_message:",
    ".asciz \"bad allocation\"",
    "Lcrt_bad_function_call_message:",
    ".asciz \"bad function call\"",
    catch_enter = sym catch_enter,
    catch_leave = sym catch_leave,
    catch_handler = sym catch_handler,
    throw_parameters = sym throw_parameters,
    standard_parameters = sym standard_parameters,
    allocate = sym super::runtime::allocate,
    longjmp_parameters = sym longjmp_parameters,
);

unsafe extern "C" {
    static justonmac_crt_code: [u32; 18];
}

/// The start of the assembly, which RUNTIME_FUNCTIONs are relative to.
pub(super) fn code_base() -> usize {
    (&raw const justonmac_crt_code) as usize
}

/// The address of one of the assembly's entry points, from its table.
fn entry(index: usize) -> usize {
    code_base() + unsafe { justonmac_crt_code[index] } as usize
}

fn catch_trampoline() -> usize {
    entry(0)
}

fn cxx_throw() -> usize {
    entry(3)
}

fn new() -> usize {
    entry(9)
}

fn longjmp() -> usize {
    entry(12)
}

/// Tells the loader how to walk through the assembly functions.
fn register_functions() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        match windows::<RtlAddFunctionTable>("RtlAddFunctionTable") {
            Some(add) => {
                let table = (&raw const justonmac_crt_code).cast::<RuntimeFunction>();
                add(table, 5, code_base());
            }
            None => crate::log!("crt: RtlAddFunctionTable is missing"),
        }
    });
}

pub(super) fn functions() -> Vec<(&'static str, usize)> {
    let mut list = named! {
        "??0bad_cast@std@@QEAA@AEBV01@@Z" => exception_copy,
        "??0bad_cast@std@@QEAA@PEBD@Z" => bad_cast_new,
        "??0exception@std@@QEAA@AEBQEBD@Z" => exception_new_copy,
        "??0exception@std@@QEAA@AEBQEBDH@Z" => exception_new_keep,
        "??0exception@std@@QEAA@AEBV01@@Z" => exception_copy,
        "??0exception@std@@QEAA@XZ" => exception_new,
        "??1bad_cast@std@@UEAA@XZ" => exception_drop,
        "??1exception@std@@UEAA@XZ" => exception_drop,
        "?what@exception@std@@UEBAPEBDXZ" => exception_what,
        "?_type_info_dtor_internal_method@type_info@@QEAAXXZ" => type_info_drop,
        "__clean_type_info_names_internal" => clean_type_info_names,
        "?set_terminate@@YAP6AXXZP6AXXZ@Z" => set_terminate,
        "?set_unexpected@@YAP6AXXZP6AXXZ@Z" => set_unexpected,
        "?terminate@@YAXXZ" => terminate,
        "?unexpected@@YAXXZ" => unexpected,
        "__CxxFrameHandler3" => cxx_frame_handler,
        "__C_specific_handler" => c_specific_handler,
        "_XcptFilter" => xcpt_filter,
        "__CppXcptFilter" => cpp_xcpt_filter,
        "_setjmp" => setjmp,
    };
    list.extend([
        ("_CxxThrowException", cxx_throw()),
        ("longjmp", longjmp()),
        ("??2@YAPEAX_K@Z", new()),
    ]);
    list
}

/// What only msvcrt.dll has, under its own names.
pub(super) fn msvcrt_functions() -> Vec<(&'static str, usize)> {
    named! {
        "??0exception@@QEAA@AEBQEBDH@Z" => exception_new_keep,
        "??0exception@@QEAA@AEBV0@@Z" => exception_copy,
        "??1exception@@UEAA@XZ" => exception_drop,
        "?what@exception@@UEBAPEBDXZ" => exception_what,
        "??1type_info@@UEAA@XZ" => type_info_drop,
        "__CxxFrameHandler" => cxx_frame_handler,
    }
}

/// msvcp100's functions that throw our standard exceptions.
pub(super) fn throwing_functions() -> Vec<(&'static str, usize)> {
    vec![
        ("?_Xlength_error@std@@YAXPEBD@Z", entry(15)),
        ("?_Xout_of_range@std@@YAXPEBD@Z", entry(16)),
        ("?_Xfunc@tr1@std@@YAXXZ", entry(17)),
    ]
}
