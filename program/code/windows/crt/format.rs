//! printf and scanf, as Visual C++ 2010 formats them. That differs from C99
//! in a few ways the game may show: exponents have three digits
//! (1.000000e+000), infinity is "1.#INF00" and NaN is "1.#QNAN0" or
//! "-1.#IND00", `%p` is 16 capital hex digits, and `long` is 32 bits.

use std::ffi::c_void;

use super::stdio::{self, File};
use super::strings::parse_float;
use super::{EINVAL, ERANGE, STRUNCATE, c_bytes, invalid_parameter, named, set_errno, w_units};
use crate::variadic;

/// The arguments after a format: 8-byte slots, first one first.
pub(super) struct Args(*const u64);

impl Args {
    pub(super) unsafe fn new(slots: *const u64) -> Self {
        Self(slots)
    }

    unsafe fn next(&mut self) -> u64 {
        let value = self.0.read_unaligned();
        self.0 = self.0.add(1);
        value
    }

    unsafe fn float(&mut self) -> f64 {
        f64::from_bits(self.next())
    }

    unsafe fn pointer<T>(&mut self) -> *mut T {
        self.next() as usize as *mut T
    }
}

/// A character of a narrow (u8) or wide (u16) string.
pub(super) trait Unit: Copy + Into<u32> + Default + 'static {
    const WIDE: bool;
    fn from_u32(c: u32) -> Self;
}

impl Unit for u8 {
    const WIDE: bool = false;
    fn from_u32(c: u32) -> Self {
        c as u8
    }
}

impl Unit for u16 {
    const WIDE: bool = true;
    fn from_u32(c: u32) -> Self {
        c as u16
    }
}

unsafe fn units<'a, U: Unit>(string: *const U) -> &'a [U] {
    if string.is_null() {
        return &[];
    }
    let mut length = 0;
    while (*string.add(length)).into() != 0 {
        length += 1;
    }
    std::slice::from_raw_parts(string, length)
}

fn push_text<U: Unit>(out: &mut Vec<U>, text: &str) {
    if U::WIDE {
        out.extend(text.encode_utf16().map(|c| U::from_u32(c.into())));
    } else {
        out.extend(text.bytes().map(|b| U::from_u32(b.into())));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Size {
    Default,
    Char,
    Short,
    Long,
    LongLong,
    Wide,
}

#[derive(Default)]
struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
    alternate: bool,
    width: usize,
    precision: Option<usize>,
}

/// Formats like printf, with `U` as both the format's and the output's
/// characters.
pub(super) unsafe fn printf<U: Unit>(format: *const U, args: &mut Args) -> Vec<U> {
    let format = units(format);
    let mut out = Vec::with_capacity(format.len() + 16);
    let mut i = 0;
    let at = |i: usize| format.get(i).map_or(0, |&c| c.into());
    while i < format.len() {
        let c = at(i);
        i += 1;
        if c != '%' as u32 {
            out.push(U::from_u32(c));
            continue;
        }
        let mut spec = Spec::default();
        loop {
            match char::from_u32(at(i)) {
                Some('-') => spec.left = true,
                Some('+') => spec.plus = true,
                Some(' ') => spec.space = true,
                Some('0') => spec.zero = true,
                Some('#') => spec.alternate = true,
                _ => break,
            }
            i += 1;
        }
        if at(i) == '*' as u32 {
            let width = args.next() as i32;
            spec.left |= width < 0;
            spec.width = width.unsigned_abs() as usize;
            i += 1;
        } else {
            while let Some(digit) = char::from_u32(at(i)).and_then(|c| c.to_digit(10)) {
                spec.width = spec.width * 10 + digit as usize;
                i += 1;
            }
        }
        if at(i) == '.' as u32 {
            i += 1;
            if at(i) == '*' as u32 {
                let precision = args.next() as i32;
                spec.precision = usize::try_from(precision).ok();
                i += 1;
            } else {
                let mut precision = 0;
                while let Some(digit) = char::from_u32(at(i)).and_then(|c| c.to_digit(10)) {
                    precision = precision * 10 + digit as usize;
                    i += 1;
                }
                spec.precision = Some(precision);
            }
        }
        let size = match char::from_u32(at(i)) {
            Some('h') if at(i + 1) == 'h' as u32 => {
                i += 2;
                Size::Char
            }
            Some('h') => {
                i += 1;
                Size::Short
            }
            Some('l') if at(i + 1) == 'l' as u32 => {
                i += 2;
                Size::LongLong
            }
            Some('l') => {
                i += 1;
                Size::Long
            }
            Some('w') => {
                i += 1;
                Size::Wide
            }
            Some('I') if at(i + 1) == '6' as u32 && at(i + 2) == '4' as u32 => {
                i += 3;
                Size::LongLong
            }
            Some('I') if at(i + 1) == '3' as u32 && at(i + 2) == '2' as u32 => {
                i += 3;
                Size::Default
            }
            Some('I' | 'z' | 'j' | 't') => {
                i += 1;
                Size::LongLong
            }
            Some('L') => {
                i += 1;
                Size::Default
            }
            _ => Size::Default,
        };
        let Some(conversion) = char::from_u32(at(i)).filter(|_| i < format.len()) else {
            break;
        };
        i += 1;
        match conversion {
            'd' | 'i' => {
                let value = args.next();
                let value = match size {
                    Size::Char => value as i8 as i64,
                    Size::Short => value as i16 as i64,
                    Size::LongLong => value as i64,
                    _ => value as i32 as i64,
                };
                let sign = sign(&spec, value < 0);
                integer(&mut out, &spec, sign, value.unsigned_abs(), 10, false);
            }
            'u' | 'o' | 'x' | 'X' => {
                let value = args.next();
                let value = match size {
                    Size::Char => value as u8 as u64,
                    Size::Short => value as u16 as u64,
                    Size::LongLong => value,
                    _ => value as u32 as u64,
                };
                let base = match conversion {
                    'o' => 8,
                    'u' => 10,
                    _ => 16,
                };
                integer(&mut out, &spec, "", value, base, conversion == 'X');
            }
            'p' => {
                let value = args.next();
                let digits = format!("{value:016X}");
                pad(&mut out, &spec, "", &digits, false);
            }
            'c' | 'C' => {
                let value = args.next() as u32;
                let wide = wide_argument(size, conversion, U::WIDE);
                let mut body = Vec::new();
                match (wide, U::WIDE) {
                    // The same kind of character goes in as it is.
                    (true, true) => body.push(U::from_u32(value & 0xffff)),
                    (false, false) => body.push(U::from_u32(value & 0xff)),
                    (true, false) => {
                        let text = char::from_u32(value & 0xffff).unwrap_or('\u{fffd}');
                        push_text(&mut body, &text.to_string());
                    }
                    (false, true) => push_text(&mut body, &super::text(&[value as u8])),
                }
                pad_units(&mut out, &spec, &body);
            }
            's' | 'S' => {
                let mut body: Vec<U> = Vec::new();
                if wide_argument(size, conversion, U::WIDE) {
                    let string = args.pointer::<u16>();
                    if string.is_null() {
                        push_text(&mut body, "(null)");
                    } else {
                        let mut string = w_units(string);
                        if U::WIDE {
                            if let Some(precision) = spec.precision {
                                string = &string[..string.len().min(precision)];
                            }
                            body.extend(string.iter().map(|&c| U::from_u32(c.into())));
                        } else {
                            push_limited(&mut body, &super::w_text(string), spec.precision);
                        }
                    }
                } else {
                    let string = args.pointer::<u8>();
                    if string.is_null() {
                        push_text(&mut body, "(null)");
                    } else {
                        let mut string = c_bytes(string);
                        if U::WIDE {
                            push_limited(&mut body, &super::text(string), spec.precision);
                        } else {
                            if let Some(precision) = spec.precision {
                                string = &string[..string.len().min(precision)];
                            }
                            body.extend(string.iter().map(|&c| U::from_u32(c.into())));
                        }
                    }
                }
                pad_units(&mut out, &spec, &body);
            }
            'e' | 'E' | 'f' | 'F' | 'g' | 'G' | 'a' | 'A' => {
                let value = args.float();
                let (sign, digits, finite) = float(&spec, conversion, value);
                pad(&mut out, &spec, sign, &digits, finite);
            }
            // Visual C++ turns %n off by default.
            'n' => {
                args.next();
            }
            other => out.push(U::from_u32(other as u32)),
        }
    }
    out
}

/// Whether %c or %s takes a wide character.
fn wide_argument(size: Size, conversion: char, wide: bool) -> bool {
    match size {
        Size::Short => false,
        Size::Long | Size::Wide => true,
        _ => conversion.is_ascii_lowercase() == wide,
    }
}

/// Adds `text`, at most `limit` characters of it.
fn push_limited<U: Unit>(out: &mut Vec<U>, text: &str, limit: Option<usize>) {
    for c in text.chars() {
        let mut one: Vec<U> = Vec::new();
        push_text(&mut one, c.encode_utf8(&mut [0; 4]));
        if limit.is_some_and(|limit| out.len() + one.len() > limit) {
            break;
        }
        out.extend(one);
    }
}

fn sign(spec: &Spec, negative: bool) -> &'static str {
    if negative {
        "-"
    } else if spec.plus {
        "+"
    } else if spec.space {
        " "
    } else {
        ""
    }
}

fn integer<U: Unit>(out: &mut Vec<U>, spec: &Spec, sign: &str, value: u64, base: u32, upper: bool) {
    let mut digits = match base {
        8 => format!("{value:o}"),
        16 if upper => format!("{value:X}"),
        16 => format!("{value:x}"),
        _ => value.to_string(),
    };
    if spec.precision == Some(0) && value == 0 {
        digits.clear();
    }
    if let Some(precision) = spec.precision
        && digits.len() < precision
    {
        digits.insert_str(0, &"0".repeat(precision - digits.len()));
    }
    let mut prefix = sign.to_owned();
    if spec.alternate {
        if base == 8 && !digits.starts_with('0') {
            digits.insert(0, '0');
        } else if base == 16 && value != 0 {
            prefix.push_str(if upper { "0X" } else { "0x" });
        }
    }
    pad(out, spec, &prefix, &digits, spec.precision.is_none());
}

/// Adds `prefix` and `digits`, padded to the width. Zeros go between them
/// when the format asks for zeros and `zeros_allowed`.
fn pad<U: Unit>(out: &mut Vec<U>, spec: &Spec, prefix: &str, digits: &str, zeros_allowed: bool) {
    let length = prefix.len() + digits.len();
    let fill = spec.width.saturating_sub(length);
    if spec.left {
        push_text(out, prefix);
        push_text(out, digits);
        push_text(out, &" ".repeat(fill));
    } else if spec.zero && zeros_allowed {
        push_text(out, prefix);
        push_text(out, &"0".repeat(fill));
        push_text(out, digits);
    } else {
        push_text(out, &" ".repeat(fill));
        push_text(out, prefix);
        push_text(out, digits);
    }
}

fn pad_units<U: Unit>(out: &mut Vec<U>, spec: &Spec, body: &[U]) {
    let fill = spec.width.saturating_sub(body.len());
    let space = U::from_u32(if spec.zero && !spec.left { '0' } else { ' ' } as u32);
    if !spec.left {
        out.extend(std::iter::repeat_n(space, fill));
    }
    out.extend_from_slice(body);
    if spec.left {
        out.extend(std::iter::repeat_n(space, fill));
    }
}

/// Formats a double. Returns the sign, the rest, and whether it's finite.
fn float(spec: &Spec, conversion: char, value: f64) -> (&'static str, String, bool) {
    let sign = sign(spec, value.is_sign_negative());
    let upper = conversion.is_ascii_uppercase();
    let conversion = conversion.to_ascii_lowercase();
    let magnitude = value.abs();
    let precision = spec
        .precision
        .unwrap_or(if conversion == 'a' { 13 } else { 6 });
    if !value.is_finite() {
        return (sign, special(value, precision, conversion), false);
    }
    let body = match conversion {
        'f' => {
            let mut body = format!("{magnitude:.precision$}");
            if spec.alternate && precision == 0 {
                body.push('.');
            }
            body
        }
        'e' => exponential(magnitude, precision, upper, spec.alternate),
        'g' => {
            let precision = precision.max(1);
            let exponent = match magnitude {
                0.0 => 0,
                _ => exponent_of(&format!("{magnitude:.*e}", precision - 1)),
            };
            if exponent < -4 || exponent >= precision as i32 {
                let body = exponential(magnitude, precision - 1, upper, spec.alternate);
                match spec.alternate {
                    true => body,
                    false => {
                        let (mantissa, rest) = body.split_at(body.find(['e', 'E']).unwrap());
                        format!("{}{rest}", trim_zeros(mantissa))
                    }
                }
            } else {
                let decimals = (precision as i32 - 1 - exponent).max(0) as usize;
                let body = format!("{magnitude:.decimals$}");
                match spec.alternate {
                    true if !body.contains('.') => body + ".",
                    true => body,
                    false => trim_zeros(&body).to_owned(),
                }
            }
        }
        _ => hexadecimal(magnitude, spec.precision, upper),
    };
    (sign, body, true)
}

fn exponent_of(text: &str) -> i32 {
    text.split(['e', 'E'])
        .nth(1)
        .and_then(|e| e.parse().ok())
        .unwrap_or(0)
}

/// Like %e, with Visual C++'s three-digit exponent.
fn exponential(magnitude: f64, precision: usize, upper: bool, alternate: bool) -> String {
    let text = format!("{magnitude:.precision$e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let point = if alternate && precision == 0 { "." } else { "" };
    let e = if upper { 'E' } else { 'e' };
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}{point}{e}{sign}{:03}", exponent.unsigned_abs())
}

fn trim_zeros(text: &str) -> &str {
    match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.'),
        false => text,
    }
}

/// %a: 0x1.8000000000000p+1.
fn hexadecimal(magnitude: f64, precision: Option<usize>, upper: bool) -> String {
    let bits = magnitude.to_bits();
    let raw_exponent = (bits >> 52) as i32;
    let mut mantissa = bits & ((1 << 52) - 1);
    let (mut lead, exponent) = match (raw_exponent, mantissa) {
        (0, 0) => (0, 0),
        (0, _) => (0, -1022),
        _ => (1, raw_exponent - 1023),
    };
    let wanted = precision.unwrap_or(13);
    let digits = wanted.min(13);
    if digits < 13 {
        let drop = 4 * (13 - digits) as u32;
        let rounded = (mantissa + (1 << (drop - 1))) >> drop;
        let kept = 52 - drop;
        lead += rounded >> kept;
        mantissa = rounded & ((1 << kept) - 1);
    }
    let mut fraction = match digits {
        0 => String::new(),
        _ => format!("{mantissa:0digits$x}"),
    };
    fraction.push_str(&"0".repeat(wanted - digits));
    let point = if fraction.is_empty() { "" } else { "." };
    let sign = if exponent < 0 { '-' } else { '+' };
    let text = format!(
        "0x{lead}{point}{fraction}p{sign}{}",
        exponent.unsigned_abs()
    );
    if upper { text.to_uppercase() } else { text }
}

/// Visual C++ 2010's infinity and NaN.
fn special(value: f64, precision: usize, conversion: char) -> String {
    let bits = value.to_bits();
    let word = if value.is_infinite() {
        "#INF"
    } else if bits == 0xfff8_0000_0000_0000 {
        "#IND"
    } else if bits & (1 << 51) != 0 {
        "#QNAN"
    } else {
        "#SNAN"
    };
    if conversion == 'g' {
        return format!("1.{word}");
    }
    let mut digits = word.to_owned();
    while digits.len() < precision {
        digits.push('0');
    }
    digits.truncate(precision);
    let mut text = match precision {
        0 => "1".to_owned(),
        _ => format!("1.{digits}"),
    };
    if conversion == 'e' {
        text.push_str("e+000");
    }
    text
}

// How each function stores what it formatted.

/// sprintf: everything, then a 0.
unsafe fn store_all<U: Unit>(buffer: *mut U, out: &[U]) -> i32 {
    buffer.copy_from_nonoverlapping(out.as_ptr(), out.len());
    *buffer.add(out.len()) = U::default();
    out.len() as i32
}

/// _snprintf: at most `count` characters, with a 0 if there's room. -1 if
/// it didn't all fit.
unsafe fn store_count<U: Unit>(buffer: *mut U, count: usize, out: &[U]) -> i32 {
    if buffer.is_null() && count > 0 {
        set_errno(EINVAL);
        invalid_parameter();
        return -1;
    }
    let length = out.len().min(count);
    buffer.copy_from_nonoverlapping(out.as_ptr(), length);
    if out.len() < count {
        *buffer.add(out.len()) = U::default();
    }
    if out.len() > count {
        -1
    } else {
        out.len() as i32
    }
}

/// sprintf_s: everything and a 0 must fit in `size`.
unsafe fn store_secure<U: Unit>(buffer: *mut U, size: usize, out: &[U]) -> i32 {
    if buffer.is_null() || size == 0 {
        set_errno(EINVAL);
        invalid_parameter();
        return -1;
    }
    if out.len() >= size {
        *buffer = U::default();
        set_errno(ERANGE);
        invalid_parameter();
        return -1;
    }
    store_all(buffer, out)
}

/// _snprintf_s: at most `count` characters, which must fit in `size` with a
/// 0. `count` _TRUNCATE (-1) fits as much as `size` takes.
unsafe fn store_secure_count<U: Unit>(buffer: *mut U, size: usize, count: usize, out: &[U]) -> i32 {
    if buffer.is_null() || size == 0 {
        set_errno(EINVAL);
        invalid_parameter();
        return -1;
    }
    if count == usize::MAX {
        if out.len() >= size {
            store_all(buffer, &out[..size - 1]);
            set_errno(STRUNCATE);
            return -1;
        }
        return store_all(buffer, out);
    }
    let length = out.len().min(count);
    if length >= size {
        *buffer = U::default();
        set_errno(ERANGE);
        invalid_parameter();
        return -1;
    }
    store_all(buffer, &out[..length]);
    if length < out.len() {
        -1
    } else {
        length as i32
    }
}

/// The old swprintf: at most `count` characters with the 0, always ended
/// with one. -1 if it didn't all fit.
unsafe fn store_ended<U: Unit>(buffer: *mut U, count: usize, out: &[U]) -> i32 {
    if count == 0 {
        return -1;
    }
    if out.len() < count {
        return store_all(buffer, out);
    }
    store_all(buffer, &out[..count - 1]);
    -1
}

unsafe fn write_to(file: *mut File, out: &[u8]) -> i32 {
    match stdio::write_bytes(file, out) {
        true => out.len() as i32,
        false => -1,
    }
}

variadic!(sprintf => sprintf_rust);
unsafe extern "win64" fn sprintf_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let buffer = args.pointer::<u8>();
    let out = printf(args.pointer::<u8>(), &mut args);
    store_all(buffer, &out)
}

variadic!(sprintf_s => sprintf_s_rust);
unsafe extern "win64" fn sprintf_s_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let buffer = args.pointer::<u8>();
    let size = args.next() as usize;
    let out = printf(args.pointer::<u8>(), &mut args);
    store_secure(buffer, size, &out)
}

variadic!(snprintf => snprintf_rust);
unsafe extern "win64" fn snprintf_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let buffer = args.pointer::<u8>();
    let count = args.next() as usize;
    let out = printf(args.pointer::<u8>(), &mut args);
    store_count(buffer, count, &out)
}

variadic!(snprintf_s => snprintf_s_rust);
unsafe extern "win64" fn snprintf_s_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let buffer = args.pointer::<u8>();
    let size = args.next() as usize;
    let count = args.next() as usize;
    let out = printf(args.pointer::<u8>(), &mut args);
    store_secure_count(buffer, size, count, &out)
}

variadic!(snwprintf => snwprintf_rust);
unsafe extern "win64" fn snwprintf_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let buffer = args.pointer::<u16>();
    let count = args.next() as usize;
    let out = printf(args.pointer::<u16>(), &mut args);
    store_count(buffer, count, &out)
}

variadic!(swprintf_s => swprintf_s_rust);
unsafe extern "win64" fn swprintf_s_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let buffer = args.pointer::<u16>();
    let size = args.next() as usize;
    let out = printf(args.pointer::<u16>(), &mut args);
    store_secure(buffer, size, &out)
}

variadic!(printf_c => printf_rust);
unsafe extern "win64" fn printf_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let out = printf(args.pointer::<u8>(), &mut args);
    write_to(stdio::stdout(), &out)
}

variadic!(fprintf => fprintf_rust);
unsafe extern "win64" fn fprintf_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let file = args.pointer::<File>();
    let out = printf(args.pointer::<u8>(), &mut args);
    write_to(file, &out)
}

variadic!(fwprintf => fwprintf_rust);
unsafe extern "win64" fn fwprintf_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let file = args.pointer::<File>();
    let out = printf(args.pointer::<u16>(), &mut args);
    match write_to(file, super::w_text(&out).as_bytes()) {
        -1 => -1,
        _ => out.len() as i32,
    }
}

unsafe extern "win64" fn vsprintf_s(
    buffer: *mut u8,
    size: usize,
    format: *const u8,
    args: *const u64,
) -> i32 {
    store_secure(buffer, size, &printf(format, &mut Args::new(args)))
}

unsafe extern "win64" fn vsnprintf(
    buffer: *mut u8,
    count: usize,
    format: *const u8,
    args: *const u64,
) -> i32 {
    store_count(buffer, count, &printf(format, &mut Args::new(args)))
}

unsafe extern "win64" fn vsnprintf_l(
    buffer: *mut u8,
    count: usize,
    format: *const u8,
    _locale: *mut c_void,
    args: *const u64,
) -> i32 {
    vsnprintf(buffer, count, format, args)
}

unsafe extern "win64" fn vsnprintf_s(
    buffer: *mut u8,
    size: usize,
    count: usize,
    format: *const u8,
    args: *const u64,
) -> i32 {
    store_secure_count(buffer, size, count, &printf(format, &mut Args::new(args)))
}

unsafe extern "win64" fn vsprintf_l(
    buffer: *mut u8,
    format: *const u8,
    _locale: *mut c_void,
    args: *const u64,
) -> i32 {
    store_all(buffer, &printf(format, &mut Args::new(args)))
}

unsafe extern "win64" fn vscprintf(format: *const u8, args: *const u64) -> i32 {
    printf(format, &mut Args::new(args)).len() as i32
}

unsafe extern "win64" fn vswprintf_c_l(
    buffer: *mut u16,
    count: usize,
    format: *const u16,
    _locale: *mut c_void,
    args: *const u64,
) -> i32 {
    store_ended(buffer, count, &printf(format, &mut Args::new(args)))
}

unsafe extern "win64" fn vswprintf_s(
    buffer: *mut u16,
    size: usize,
    format: *const u16,
    args: *const u64,
) -> i32 {
    store_secure(buffer, size, &printf(format, &mut Args::new(args)))
}

unsafe extern "win64" fn vsnwprintf(
    buffer: *mut u16,
    count: usize,
    format: *const u16,
    args: *const u64,
) -> i32 {
    store_count(buffer, count, &printf(format, &mut Args::new(args)))
}

unsafe extern "win64" fn vfprintf(file: *mut File, format: *const u8, args: *const u64) -> i32 {
    write_to(file, &printf(format, &mut Args::new(args)))
}

unsafe extern "win64" fn vprintf(format: *const u8, args: *const u64) -> i32 {
    write_to(stdio::stdout(), &printf(format, &mut Args::new(args)))
}

/// Reads like sscanf. `secure` is sscanf_s, which takes each string's
/// buffer size after its pointer. Returns how many fields it stored, or -1
/// (EOF) if the input ended first.
pub(super) unsafe fn scanf(input: &[u8], format: &[u8], args: &mut Args, secure: bool) -> i32 {
    let mut i = 0;
    let mut f = 0;
    let mut stored = 0;
    let mut converted = false;
    let ended = |stored: i32, converted: bool| if converted { stored } else { -1 };
    while f < format.len() {
        let c = format[f];
        if c.is_ascii_whitespace() {
            while f < format.len() && format[f].is_ascii_whitespace() {
                f += 1;
            }
            while i < input.len() && input[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        if c != b'%' || format.get(f + 1) == Some(&b'%') {
            if c == b'%' {
                f += 1;
                while i < input.len() && input[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
            if i >= input.len() {
                return ended(stored, converted);
            }
            if input[i] != c {
                return stored;
            }
            i += 1;
            f += 1;
            continue;
        }
        f += 1;
        let suppress = format.get(f) == Some(&b'*');
        if suppress {
            f += 1;
        }
        let mut width = 0;
        while let Some(digit) = format.get(f).filter(|c| c.is_ascii_digit()) {
            width = width * 10 + (digit - b'0') as usize;
            f += 1;
        }
        let rest = &format[f..];
        let (size, skip) = match rest {
            [b'h', b'h', ..] => (Size::Char, 2),
            [b'h', ..] => (Size::Short, 1),
            [b'l', b'l', ..] => (Size::LongLong, 2),
            [b'l', ..] | [b'L', ..] => (Size::Long, 1),
            [b'w', ..] => (Size::Wide, 1),
            [b'I', b'6', b'4', ..] => (Size::LongLong, 3),
            [b'I', b'3', b'2', ..] => (Size::Default, 3),
            [b'I' | b'z' | b'j' | b't', ..] => (Size::LongLong, 1),
            _ => (Size::Default, 0),
        };
        f += skip;
        let Some(&conversion) = format.get(f) else {
            break;
        };
        f += 1;
        if !matches!(conversion, b'c' | b'C' | b'[' | b'n') {
            while i < input.len() && input[i].is_ascii_whitespace() {
                i += 1;
            }
        }
        if i >= input.len() && conversion != b'n' {
            return ended(stored, converted);
        }
        let limit = if width == 0 {
            input.len()
        } else {
            (i + width).min(input.len())
        };
        match conversion {
            b'n' => {
                if !suppress {
                    store_int(args.pointer(), size, i as u64);
                }
                continue;
            }
            b'd' | b'i' | b'u' | b'o' | b'x' | b'X' | b'p' => {
                let base = match conversion {
                    b'i' => 0,
                    b'o' => 8,
                    b'x' | b'X' | b'p' => 16,
                    _ => 10,
                };
                let Some((value, length)) = scan_integer(&input[i..limit], base) else {
                    return stored;
                };
                i += length;
                if !suppress {
                    let size = if conversion == b'p' {
                        Size::LongLong
                    } else {
                        size
                    };
                    store_int(args.pointer(), size, value);
                }
            }
            b'e' | b'E' | b'f' | b'g' | b'G' | b'a' | b'A' => {
                let Some((value, length)) = parse_float(&input[i..limit]) else {
                    return stored;
                };
                i += length;
                if !suppress {
                    match size {
                        Size::Long | Size::LongLong => *args.pointer::<f64>() = value,
                        _ => *args.pointer::<f32>() = value as f32,
                    }
                }
            }
            b's' | b'S' | b'c' | b'C' | b'[' => {
                let matched = match conversion {
                    b'c' | b'C' => {
                        let count = width.max(1);
                        if input.len() - i < count {
                            return ended(stored, converted);
                        }
                        &input[i..i + count]
                    }
                    b'[' => {
                        let (set, length) = scan_set(&format[f..]);
                        f += length;
                        let length = input[i..limit].iter().take_while(|&&b| set(b)).count();
                        if length == 0 {
                            return stored;
                        }
                        &input[i..i + length]
                    }
                    _ => {
                        let length = input[i..limit]
                            .iter()
                            .take_while(|b| !b.is_ascii_whitespace())
                            .count();
                        &input[i..i + length]
                    }
                };
                i += matched.len();
                if !suppress {
                    let ended_with_zero = !matches!(conversion, b'c' | b'C');
                    let wide = match size {
                        Size::Short => false,
                        Size::Long | Size::Wide => true,
                        _ => conversion.is_ascii_uppercase() && conversion != b'[',
                    };
                    let destination = args.pointer::<u8>();
                    let room = if secure {
                        args.next() as u32 as usize
                    } else {
                        usize::MAX
                    };
                    if !store_string(destination, room, matched, wide, ended_with_zero) {
                        return stored;
                    }
                }
            }
            _ => return stored,
        }
        converted = true;
        if !suppress {
            stored += 1;
        }
    }
    stored
}

unsafe fn store_int(destination: *mut u8, size: Size, value: u64) {
    match size {
        Size::Char => *destination = value as u8,
        Size::Short => *destination.cast::<u16>() = value as u16,
        Size::LongLong => *destination.cast::<u64>() = value,
        _ => *destination.cast::<u32>() = value as u32,
    }
}

/// Stores a string, as bytes or wide characters, in `room` units.
unsafe fn store_string(
    destination: *mut u8,
    room: usize,
    bytes: &[u8],
    wide: bool,
    ended_with_zero: bool,
) -> bool {
    if wide {
        let units = super::wide(&super::text(bytes));
        if units.len() + ended_with_zero as usize > room {
            if room > 0 {
                *destination.cast::<u16>() = 0;
            }
            return false;
        }
        let destination = destination.cast::<u16>();
        destination.copy_from_nonoverlapping(units.as_ptr(), units.len());
        if ended_with_zero {
            *destination.add(units.len()) = 0;
        }
    } else {
        if bytes.len() + ended_with_zero as usize > room {
            if room > 0 {
                *destination = 0;
            }
            return false;
        }
        destination.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        if ended_with_zero {
            *destination.add(bytes.len()) = 0;
        }
    }
    true
}

/// Reads an integer for scanf. Base 0 reads 0x as hex and 0 as octal.
fn scan_integer(input: &[u8], mut base: u32) -> Option<(u64, usize)> {
    let mut i = 0;
    let negative = matches!(input.first(), Some(b'-'));
    if matches!(input.first(), Some(b'-' | b'+')) {
        i += 1;
    }
    let hex_prefix = input.get(i) == Some(&b'0')
        && matches!(input.get(i + 1), Some(b'x' | b'X'))
        && input.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit());
    if (base == 0 || base == 16) && hex_prefix {
        base = 16;
        i += 2;
    } else if base == 0 {
        base = if input.get(i) == Some(&b'0') { 8 } else { 10 };
    }
    let start = i;
    let mut value: u64 = 0;
    while let Some(digit) = input.get(i).and_then(|&c| (c as char).to_digit(base)) {
        value = value.wrapping_mul(base as u64).wrapping_add(digit as u64);
        i += 1;
    }
    if i == start {
        return None;
    }
    Some((
        if negative {
            value.wrapping_neg()
        } else {
            value
        },
        i,
    ))
}

/// Reads a %[...] set. Returns it and how much of the format it used.
fn scan_set(format: &[u8]) -> (impl Fn(u8) -> bool, usize) {
    let mut i = 0;
    let negated = format.first() == Some(&b'^');
    if negated {
        i += 1;
    }
    let mut members = [false; 256];
    if format.get(i) == Some(&b']') {
        members[b']' as usize] = true;
        i += 1;
    }
    while let Some(&c) = format.get(i) {
        if c == b']' {
            i += 1;
            break;
        }
        if format.get(i + 1) == Some(&b'-') && format.get(i + 2).is_some_and(|&e| e != b']') {
            let end = format[i + 2];
            for member in c.min(end)..=c.max(end) {
                members[member as usize] = true;
            }
            i += 3;
        } else {
            members[c as usize] = true;
            i += 1;
        }
    }
    (move |b: u8| members[b as usize] != negated, i)
}

variadic!(sscanf => sscanf_rust);
unsafe extern "win64" fn sscanf_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let input = c_bytes(args.pointer());
    let format = c_bytes(args.pointer());
    scanf(input, format, &mut args, false)
}

variadic!(sscanf_s => sscanf_s_rust);
unsafe extern "win64" fn sscanf_s_rust(args: *const u64) -> i32 {
    let mut args = Args::new(args);
    let input = c_bytes(args.pointer());
    let format = c_bytes(args.pointer());
    scanf(input, format, &mut args, true)
}

pub(super) fn functions() -> Vec<(&'static str, usize)> {
    named! {
        "sprintf" => sprintf,
        "sprintf_s" => sprintf_s,
        "_snprintf" => snprintf,
        "_snprintf_s" => snprintf_s,
        "_snwprintf" => snwprintf,
        "swprintf_s" => swprintf_s,
        "printf" => printf_c,
        "fprintf" => fprintf,
        "fwprintf" => fwprintf,
        "vsprintf_s" => vsprintf_s,
        "_vsnprintf" => vsnprintf,
        "_vsnprintf_l" => vsnprintf_l,
        "_vsnprintf_s" => vsnprintf_s,
        "_vsprintf_l" => vsprintf_l,
        "_vscprintf" => vscprintf,
        "_vswprintf_c_l" => vswprintf_c_l,
        "vswprintf_s" => vswprintf_s,
        "_vsnwprintf" => vsnwprintf,
        "vfprintf" => vfprintf,
        "vprintf" => vprintf,
        "sscanf" => sscanf,
        "sscanf_s" => sscanf_s,
    }
}
