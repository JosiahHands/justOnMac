//! Math, and the floating-point control word, which on 64-bit Windows is
//! the SSE unit's MXCSR register.

use super::{EINVAL, invalid_parameter, named, set_errno};

/// The Mac's math library.
mod libm {
    unsafe extern "C" {
        pub safe fn acos(x: f64) -> f64;
        pub safe fn asin(x: f64) -> f64;
        pub safe fn atan(x: f64) -> f64;
        pub safe fn atan2(y: f64, x: f64) -> f64;
        pub safe fn cos(x: f64) -> f64;
        pub safe fn sin(x: f64) -> f64;
        pub safe fn tan(x: f64) -> f64;
        pub safe fn exp(x: f64) -> f64;
        pub safe fn log(x: f64) -> f64;
        pub safe fn pow(x: f64, y: f64) -> f64;
        pub safe fn fmod(x: f64, y: f64) -> f64;
        pub safe fn ldexp(x: f64, exponent: i32) -> f64;
        pub safe fn acosf(x: f32) -> f32;
        pub safe fn asinf(x: f32) -> f32;
        pub safe fn atanf(x: f32) -> f32;
        pub safe fn atan2f(y: f32, x: f32) -> f32;
        pub safe fn cosf(x: f32) -> f32;
        pub safe fn sinf(x: f32) -> f32;
        pub safe fn tanf(x: f32) -> f32;
        pub safe fn expf(x: f32) -> f32;
        pub safe fn logf(x: f32) -> f32;
        pub safe fn log10f(x: f32) -> f32;
        pub safe fn powf(x: f32, y: f32) -> f32;
        pub safe fn fmodf(x: f32, y: f32) -> f32;
        pub fn frexp(x: f64, exponent: *mut i32) -> f64;
        pub fn modf(x: f64, whole: *mut f64) -> f64;
    }
}

/// Makes a Windows function for each Mac math function of the same name.
macro_rules! math {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty;)*) => {
        $(unsafe extern "win64" fn $name($($arg: $t),*) -> $r { libm::$name($($arg),*) })*
        fn libm_functions() -> Vec<(&'static str, usize)> {
            vec![$((stringify!($name), $name as *const () as usize)),*]
        }
    };
}

math! {
    acos(x: f64) -> f64;
    asin(x: f64) -> f64;
    atan(x: f64) -> f64;
    atan2(y: f64, x: f64) -> f64;
    cos(x: f64) -> f64;
    sin(x: f64) -> f64;
    tan(x: f64) -> f64;
    exp(x: f64) -> f64;
    log(x: f64) -> f64;
    pow(x: f64, y: f64) -> f64;
    fmod(x: f64, y: f64) -> f64;
    ldexp(x: f64, exponent: i32) -> f64;
    acosf(x: f32) -> f32;
    asinf(x: f32) -> f32;
    atanf(x: f32) -> f32;
    atan2f(y: f32, x: f32) -> f32;
    cosf(x: f32) -> f32;
    sinf(x: f32) -> f32;
    tanf(x: f32) -> f32;
    expf(x: f32) -> f32;
    logf(x: f32) -> f32;
    log10f(x: f32) -> f32;
    powf(x: f32, y: f32) -> f32;
    fmodf(x: f32, y: f32) -> f32;
}

unsafe extern "win64" fn frexp(x: f64, exponent: *mut i32) -> f64 {
    libm::frexp(x, exponent)
}

unsafe extern "win64" fn modf(x: f64, whole: *mut f64) -> f64 {
    libm::modf(x, whole)
}

unsafe extern "win64" fn sqrt(x: f64) -> f64 {
    x.sqrt()
}

unsafe extern "win64" fn sqrtf(x: f32) -> f32 {
    x.sqrt()
}

unsafe extern "win64" fn ceil(x: f64) -> f64 {
    x.ceil()
}

unsafe extern "win64" fn ceilf(x: f32) -> f32 {
    x.ceil()
}

unsafe extern "win64" fn floor(x: f64) -> f64 {
    x.floor()
}

unsafe extern "win64" fn floorf(x: f32) -> f32 {
    x.floor()
}

unsafe extern "win64" fn isnan(x: f64) -> i32 {
    x.is_nan() as i32
}

fn mxcsr() -> u32 {
    let mut value = 0u32;
    unsafe { core::arch::asm!("stmxcsr [{}]", in(reg) &mut value, options(nostack)) };
    value
}

fn set_mxcsr(value: u32) {
    unsafe { core::arch::asm!("ldmxcsr [{}]", in(reg) &value, options(nostack)) };
}

// Visual C++'s control word bits.
const EM_INEXACT: u32 = 0x1;
const EM_UNDERFLOW: u32 = 0x2;
const EM_OVERFLOW: u32 = 0x4;
const EM_ZERODIVIDE: u32 = 0x8;
const EM_INVALID: u32 = 0x10;
const EM_DENORMAL: u32 = 0x8_0000;
const RC_DOWN: u32 = 0x100;
const RC_UP: u32 = 0x200;
const DN_FLUSH: u32 = 0x100_0000;
const DN_FLUSH_OPERANDS: u32 = 0x200_0000;
const DN_FLUSH_RESULTS: u32 = 0x300_0000;
const MCW_EM: u32 = 0x8_001f;
const MCW_RC: u32 = 0x300;
const MCW_DN: u32 = 0x300_0000;

/// Pairs of a Visual C++ exception mask bit and the MXCSR bit.
const MASKS: [(u32, u32); 6] = [
    (EM_INVALID, 0x80),
    (EM_DENORMAL, 0x100),
    (EM_ZERODIVIDE, 0x200),
    (EM_OVERFLOW, 0x400),
    (EM_UNDERFLOW, 0x800),
    (EM_INEXACT, 0x1000),
];

/// The control word, from MXCSR.
fn control_word() -> u32 {
    let mxcsr = mxcsr();
    let mut word = 0;
    for (ours, sse) in MASKS {
        if mxcsr & sse != 0 {
            word |= ours;
        }
    }
    word |= match (mxcsr >> 13) & 3 {
        1 => RC_DOWN,
        2 => RC_UP,
        3 => RC_DOWN | RC_UP,
        _ => 0,
    };
    word |= match mxcsr & 0x8040 {
        0x8040 => DN_FLUSH,
        0x0040 => DN_FLUSH_OPERANDS,
        0x8000 => DN_FLUSH_RESULTS,
        _ => 0,
    };
    word
}

/// Changes the bits of the control word in `mask` to `new`'s, in MXCSR.
/// Precision and infinity bits don't exist on 64-bit Windows.
fn set_control_word(new: u32, mask: u32) -> u32 {
    let word = (control_word() & !mask) | (new & mask & (MCW_EM | MCW_RC | MCW_DN));
    let mut mxcsr = mxcsr() & !(0x1f80 | 0x6000 | 0x8040);
    for (ours, sse) in MASKS {
        if word & ours != 0 {
            mxcsr |= sse;
        }
    }
    mxcsr |= match word & MCW_RC {
        RC_DOWN => 1 << 13,
        RC_UP => 2 << 13,
        MCW_RC => 3 << 13,
        _ => 0,
    };
    mxcsr |= match word & MCW_DN {
        DN_FLUSH => 0x8040,
        DN_FLUSH_OPERANDS => 0x0040,
        DN_FLUSH_RESULTS => 0x8000,
        _ => 0,
    };
    set_mxcsr(mxcsr);
    control_word()
}

unsafe extern "win64" fn controlfp(new: u32, mask: u32) -> u32 {
    set_control_word(new, mask)
}

unsafe extern "win64" fn controlfp_s(current: *mut u32, new: u32, mask: u32) -> i32 {
    let allowed = MCW_EM | MCW_RC | MCW_DN | 0x3_0000 | 0x4_0000;
    if mask & !allowed != 0 {
        if !current.is_null() {
            *current = control_word();
        }
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    let word = set_control_word(new, mask);
    if !current.is_null() {
        *current = word;
    }
    0
}

/// Returns the exception flags, as Visual C++'s status word, and clears them.
unsafe extern "win64" fn clearfp() -> u32 {
    let mxcsr = mxcsr();
    const FLAGS: [(u32, u32); 6] = [
        (0x1, EM_INVALID),
        (0x2, EM_DENORMAL),
        (0x4, EM_ZERODIVIDE),
        (0x8, EM_OVERFLOW),
        (0x10, EM_UNDERFLOW),
        (0x20, EM_INEXACT),
    ];
    let status = FLAGS
        .iter()
        .filter(|(sse, _)| mxcsr & sse != 0)
        .fold(0, |s, (_, ours)| s | ours);
    set_mxcsr(mxcsr & !0x3f);
    status
}

pub(super) fn functions() -> Vec<(&'static str, usize)> {
    let mut list = libm_functions();
    list.extend(named! {
        "frexp" => frexp,
        "modf" => modf,
        "sqrt" => sqrt,
        "sqrtf" => sqrtf,
        "ceil" => ceil,
        "ceilf" => ceilf,
        "floor" => floor,
        "floorf" => floorf,
        "_isnan" => isnan,
        "_controlfp" => controlfp,
        "_controlfp_s" => controlfp_s,
        "_clearfp" => clearfp,
    });
    list
}
