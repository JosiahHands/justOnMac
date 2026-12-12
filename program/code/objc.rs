//! Calls Objective-C parts of macOS, such as Foundation, by name. They're part
//! of macOS, so this needs no libraries.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// An Objective-C object, class or method name.
pub type Id = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    pub fn objc_getClass(name: *const c_char) -> Id;
    pub fn objc_allocateClassPair(parent: Id, name: *const c_char, extra: usize) -> Id;
    pub fn objc_registerClassPair(class: Id);
    pub fn class_addMethod(
        class: Id,
        name: Id,
        method: *const c_void,
        types: *const c_char,
    ) -> bool;
    pub fn class_addIvar(
        class: Id,
        name: *const c_char,
        size: usize,
        alignment: u8,
        types: *const c_char,
    ) -> bool;
    pub fn class_getInstanceVariable(class: Id, name: *const c_char) -> Id;
    pub fn ivar_getOffset(ivar: Id) -> isize;
    pub fn sel_registerName(name: *const c_char) -> Id;
    pub fn objc_msgSend();
    pub fn objc_autoreleasePoolPush() -> *mut c_void;
    pub fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub fn CFRelease(object: Id);
}

// Part of libSystem, which every program uses.
unsafe extern "C" {
    static _NSConcreteStackBlock: c_void;
}

/// Calls an Objective-C method. Each argument and the result need the exact
/// types from Apple's documentation, because nothing else checks them.
#[macro_export]
macro_rules! send {
    ($object:expr, $name:expr $(, $argument:expr => $type:ty)*) => {
        $crate::send!($object, $name $(, $argument => $type)*; $crate::objc::Id)
    };
    ($object:expr, $name:expr $(, $argument:expr => $type:ty)*; $result:ty) => {{
        let method: unsafe extern "C" fn($crate::objc::Id, $crate::objc::Id $(, $type)*) -> $result =
            std::mem::transmute($crate::objc::objc_msgSend as *const ());
        method($object, $crate::objc::selector($name) $(, $argument)*)
    }};
}

/// The start of every block. Apple's APIs pass blocks to some methods, such as
/// completion handlers, and `invoke` is what calling one runs.
#[repr(C)]
pub struct BlockHeader {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    pub invoke: *const c_void,
}

/// Calls a block that Apple passed in. Like [`send!`], each argument needs the
/// exact type from Apple's documentation.
#[macro_export]
macro_rules! call_block {
    ($block:expr $(, $argument:expr => $type:ty)*) => {{
        let block: $crate::objc::Id = $block;
        let invoke: unsafe extern "C" fn($crate::objc::Id $(, $type)*) =
            std::mem::transmute((*block.cast::<$crate::objc::BlockHeader>()).invoke);
        invoke(block $(, $argument)*)
    }};
}

/// # Safety
/// Only call Objective-C methods that exist on the result.
pub unsafe fn class(name: &str) -> Id {
    unsafe { objc_getClass(c_string(name).as_ptr()) }
}

/// # Safety
/// Always safe to call. It's marked unsafe to match the other helpers.
pub unsafe fn selector(name: &str) -> Id {
    unsafe { sel_registerName(c_string(name).as_ptr()) }
}

/// An autoreleased NSString.
///
/// # Safety
/// Call this inside an autorelease pool.
pub unsafe fn string(text: &str) -> Id {
    unsafe {
        let text = c_string(text);
        crate::send!(class("NSString"), "stringWithUTF8String:", text.as_ptr() => *const c_char)
    }
}

/// Where an instance variable added with `class_addIvar` is stored in
/// `object`.
///
/// # Safety
/// `object` must be an instance of `class`, which must have the variable.
pub unsafe fn ivar<T>(object: Id, class: Id, name: &str) -> *mut T {
    unsafe {
        let ivar = class_getInstanceVariable(class, c_string(name).as_ptr());
        object.byte_offset(ivar_getOffset(ivar)).cast()
    }
}

/// C marks the end of text with a NUL, so it can't contain any.
pub fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// Runs `work` inside an autorelease pool, which frees the autoreleased
/// objects it made when it returns.
pub fn autoreleasepool<T>(work: impl FnOnce() -> T) -> T {
    // SAFETY: pushes and pops are paired, even if `work` returns early.
    struct Pool(*mut c_void);
    impl Drop for Pool {
        fn drop(&mut self) {
            unsafe { objc_autoreleasePoolPop(self.0) }
        }
    }
    let _pool = Pool(unsafe { objc_autoreleasePoolPush() });
    work()
}

/// An NSString's text. Returns `None` for nil.
///
/// # Safety
/// `text` must be nil or an NSString.
pub unsafe fn to_string(text: Id) -> Option<String> {
    if text.is_null() {
        return None;
    }
    unsafe {
        let utf8 = send!(text, "UTF8String"; *const c_char);
        (!utf8.is_null()).then(|| CStr::from_ptr(utf8).to_string_lossy().into_owned())
    }
}

/// An autoreleased NSString for a path. Unlike `string`, it keeps paths that
/// aren't valid UTF-8.
///
/// # Safety
/// Call this inside an autorelease pool.
pub unsafe fn path_string(path: &Path) -> Id {
    let bytes = path.as_os_str().as_bytes();
    unsafe {
        let files = send!(class("NSFileManager"), "defaultManager");
        send!(files, "stringWithFileSystemRepresentation:length:",
            bytes.as_ptr().cast::<c_char>() => *const c_char, bytes.len() => usize)
    }
}

/// An autoreleased file NSURL, which is also a CFURL.
///
/// # Safety
/// Call this inside an autorelease pool.
pub unsafe fn file_url(path: &Path) -> Id {
    unsafe { send!(class("NSURL"), "fileURLWithPath:", path_string(path) => Id) }
}

/// Whether `object` is an instance of the class, or of one based on it.
///
/// # Safety
/// `object` must be nil or an Objective-C object.
pub unsafe fn is_kind(object: Id, class_name: &str) -> bool {
    !object.is_null() && unsafe { send!(object, "isKindOfClass:", class(class_name) => Id; bool) }
}

/// What an NSError says went wrong.
///
/// # Safety
/// `error` must be an NSError, or nil.
pub unsafe fn error_text(error: Id) -> String {
    if error.is_null() {
        return "macOS gave no reason.".into();
    }
    unsafe { to_string(send!(error, "localizedDescription")) }.unwrap_or_default()
}

// ---- Blocks ----
// macOS's newer methods report back by calling a block. Blocks are closures
// with a fixed layout: https://clang.llvm.org/docs/Block-ABI-Apple.html

type Outcome = (Mutex<Option<Result<(), String>>>, Condvar);

#[repr(C)]
struct Block {
    isa: *const c_void,
    flags: c_int,
    reserved: c_int,
    invoke: unsafe extern "C" fn(*mut Block, Id, Id),
    descriptor: *const Descriptor,
    /// Owned by the block once macOS copies it.
    outcome: *const Outcome,
}

#[repr(C)]
struct Descriptor {
    reserved: usize,
    size: usize,
    copy: unsafe extern "C" fn(*mut Block, *const Block),
    dispose: unsafe extern "C" fn(*const Block),
}

const BLOCK_HAS_COPY_DISPOSE: c_int = 1 << 25;

static DESCRIPTOR: Descriptor = Descriptor {
    reserved: 0,
    size: size_of::<Block>(),
    copy: copy_block,
    dispose: dispose_block,
};

/// macOS copies the block to keep it, so each copy holds the outcome too.
unsafe extern "C" fn copy_block(_copy: *mut Block, block: *const Block) {
    unsafe { Arc::increment_strong_count((*block).outcome) }
}

unsafe extern "C" fn dispose_block(block: *const Block) {
    unsafe { Arc::decrement_strong_count((*block).outcome) }
}

unsafe extern "C" fn completed(block: *mut Block, _result: Id, error: Id) {
    let outcome = unsafe { &*(*block).outcome };
    let result = match error.is_null() {
        true => Ok(()),
        false => Err(autoreleasepool(|| unsafe { error_text(error) })),
    };
    *outcome.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
    outcome.1.notify_all();
}

/// Calls `start` with a completion handler of type
/// `void (^)(id result, NSError *error)`, then waits for macOS to call it.
/// Returns `None` if that takes longer than `timeout`.
///
/// # Safety
/// `start` must pass the block to a method that takes that type of handler.
pub unsafe fn wait_for_completion(
    timeout: Duration,
    start: impl FnOnce(Id),
) -> Option<Result<(), String>> {
    let outcome: Arc<Outcome> = Arc::default();
    let mut block = Block {
        isa: &raw const _NSConcreteStackBlock,
        flags: BLOCK_HAS_COPY_DISPOSE,
        reserved: 0,
        invoke: completed,
        descriptor: &DESCRIPTOR,
        outcome: Arc::as_ptr(&outcome),
    };
    start((&raw mut block).cast());
    let (result, done) = &*outcome;
    let result = result.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut result, _) = done
        .wait_timeout_while(result, timeout, |result| result.is_none())
        .unwrap_or_else(PoisonError::into_inner);
    result.take()
}
