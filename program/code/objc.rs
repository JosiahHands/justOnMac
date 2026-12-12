//! Calls Objective-C parts of macOS, such as Foundation, by name. They're part
//! of macOS, so this needs no libraries.

use std::ffi::{CString, c_char, c_void};

/// An Objective-C object, class or method name.
pub type Id = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    pub fn objc_getClass(name: *const c_char) -> Id;
    pub fn objc_allocateClassPair(parent: Id, name: *const c_char, extra: usize) -> Id;
    pub fn objc_registerClassPair(class: Id);
    pub fn class_addMethod(class: Id, name: Id, method: *const c_void, types: *const c_char)
    -> bool;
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

/// C marks the end of text with a NUL, so it can't contain any.
pub fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}
