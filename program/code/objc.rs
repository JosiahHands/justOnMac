//! Calls Objective-C parts of macOS, such as Foundation, by name. They're part
//! of macOS, so this needs no libraries.

use std::ffi::{CStr, CString, c_char, c_void};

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
pub struct Block {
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
            std::mem::transmute((*block.cast::<$crate::objc::Block>()).invoke);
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

/// Runs `work` in an autorelease pool, which then releases the objects that
/// `work` autoreleased.
///
/// # Safety
/// `work` mustn't use those objects after it returns.
pub unsafe fn autoreleasing<T>(work: impl FnOnce() -> T) -> T {
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let result = work();
        objc_autoreleasePoolPop(pool);
        result
    }
}

/// Copies an NSString, or gives None for nil.
///
/// # Safety
/// `text` must be nil or an NSString.
pub unsafe fn rust_string(text: Id) -> Option<String> {
    unsafe {
        if text.is_null() {
            return None;
        }
        let bytes: *const c_char = crate::send!(text, "UTF8String"; *const c_char);
        (!bytes.is_null()).then(|| CStr::from_ptr(bytes).to_string_lossy().into_owned())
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
