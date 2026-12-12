//! Strings, characters and number conversion, in the C locale. Wide strings
//! are UTF-16, as on Windows.

use std::cell::Cell;
use std::ffi::c_void;

use super::format::Unit;
use super::{EINVAL, ERANGE, STRUNCATE, c_bytes, invalid_parameter, malloc_copy, named, set_errno};

/// The length of a string, in units.
unsafe fn length<U: Unit>(string: *const U) -> usize {
    let mut length = 0;
    while (*string.add(length)).into() != 0 {
        length += 1;
    }
    length
}

/// The length of a string, but at most `limit`.
unsafe fn length_within<U: Unit>(string: *const U, limit: usize) -> usize {
    let mut length = 0;
    while length < limit && (*string.add(length)).into() != 0 {
        length += 1;
    }
    length
}

unsafe fn compare<U: Unit>(a: *const U, b: *const U, limit: usize, fold: bool) -> i32 {
    for i in 0..limit {
        let (mut x, mut y): (u32, u32) = ((*a.add(i)).into(), (*b.add(i)).into());
        if fold {
            x = lower(x);
            y = lower(y);
        }
        if x != y {
            return if x < y { -1 } else { 1 };
        }
        if x == 0 {
            break;
        }
    }
    0
}

fn lower(c: u32) -> u32 {
    if (b'A' as u32..=b'Z' as u32).contains(&c) {
        c + 32
    } else {
        c
    }
}

/// Finds `c` in a string, including its 0. `last` finds the last one.
unsafe fn find<U: Unit>(string: *const U, c: u32, last: bool) -> *mut U {
    let mut found = std::ptr::null_mut();
    let mut p = string;
    loop {
        let unit: u32 = (*p).into();
        if unit == c {
            found = p as *mut U;
            if !last {
                return found;
            }
        }
        if unit == 0 {
            return found;
        }
        p = p.add(1);
    }
}

unsafe fn find_string<U: Unit>(haystack: *const U, needle: *const U) -> *mut U {
    let needle_length = length(needle);
    if needle_length == 0 {
        return haystack as *mut U;
    }
    let needle = std::slice::from_raw_parts(needle, needle_length);
    let mut p = haystack;
    while (*p).into() != 0 {
        if (0..needle_length).all(|i| (*p.add(i)).into() == needle[i].into()) {
            return p as *mut U;
        }
        p = p.add(1);
    }
    std::ptr::null_mut()
}

unsafe fn contains<U: Unit>(set: *const U, c: u32) -> bool {
    let mut p = set;
    while (*p).into() != 0 {
        if (*p).into() == c {
            return true;
        }
        p = p.add(1);
    }
    false
}

/// strtok: the next token, ending it with a 0. `context` remembers where.
unsafe fn tokenize<U: Unit>(string: *mut U, delimiters: *const U, context: *mut *mut U) -> *mut U {
    let mut p = if string.is_null() { *context } else { string };
    if p.is_null() {
        return p;
    }
    while (*p).into() != 0 && contains(delimiters, (*p).into()) {
        p = p.add(1);
    }
    if (*p).into() == 0 {
        *context = p;
        return std::ptr::null_mut();
    }
    let token = p;
    while (*p).into() != 0 && !contains(delimiters, (*p).into()) {
        p = p.add(1);
    }
    if (*p).into() != 0 {
        *p = U::default();
        p = p.add(1);
    }
    *context = p;
    token
}

/// strcpy_s and strncpy_s. `count` is how much of `source` to copy:
/// usize::MAX copies all of it, and with `truncate` it copies what fits.
unsafe fn copy_secure<U: Unit>(
    destination: *mut U,
    size: usize,
    source: *const U,
    count: usize,
    truncate: bool,
) -> i32 {
    if destination.is_null() || size == 0 {
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    if source.is_null() {
        *destination = U::default();
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    let n = length_within(source, count);
    if n >= size {
        if truncate {
            std::ptr::copy(source, destination, size - 1);
            *destination.add(size - 1) = U::default();
            return STRUNCATE;
        }
        *destination = U::default();
        set_errno(ERANGE);
        invalid_parameter();
        return ERANGE;
    }
    std::ptr::copy(source, destination, n);
    *destination.add(n) = U::default();
    0
}

unsafe fn append_secure<U: Unit>(destination: *mut U, size: usize, source: *const U) -> i32 {
    if destination.is_null() || size == 0 {
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    let existing = length_within(destination, size);
    if existing == size || source.is_null() {
        *destination = U::default();
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    match copy_secure(
        destination.add(existing),
        size - existing,
        source,
        usize::MAX,
        false,
    ) {
        0 => 0,
        error => {
            *destination = U::default();
            error
        }
    }
}

unsafe extern "win64" fn strlen(string: *const u8) -> usize {
    length(string)
}

unsafe extern "win64" fn strcmp(a: *const u8, b: *const u8) -> i32 {
    compare(a, b, usize::MAX, false)
}

unsafe extern "win64" fn strncmp(a: *const u8, b: *const u8, count: usize) -> i32 {
    compare(a, b, count, false)
}

unsafe extern "win64" fn stricmp(a: *const u8, b: *const u8) -> i32 {
    compare(a, b, usize::MAX, true)
}

unsafe extern "win64" fn strnicmp(a: *const u8, b: *const u8, count: usize) -> i32 {
    compare(a, b, count, true)
}

unsafe extern "win64" fn strcpy(destination: *mut u8, source: *const u8) -> *mut u8 {
    std::ptr::copy(source, destination, length(source) + 1);
    destination
}

unsafe extern "win64" fn strcpy_s(destination: *mut u8, size: usize, source: *const u8) -> i32 {
    copy_secure(destination, size, source, usize::MAX, false)
}

unsafe extern "win64" fn strncpy(destination: *mut u8, source: *const u8, count: usize) -> *mut u8 {
    let n = length_within(source, count);
    std::ptr::copy(source, destination, n);
    std::ptr::write_bytes(destination.add(n), 0, count - n);
    destination
}

unsafe extern "win64" fn strncpy_s(
    destination: *mut u8,
    size: usize,
    source: *const u8,
    count: usize,
) -> i32 {
    if count == 0 && destination.is_null() && size == 0 {
        return 0;
    }
    if count == 0 && !destination.is_null() && size > 0 {
        *destination = 0;
        return 0;
    }
    copy_secure(destination, size, source, count, count == usize::MAX)
}

unsafe extern "win64" fn strcat_s(destination: *mut u8, size: usize, source: *const u8) -> i32 {
    append_secure(destination, size, source)
}

unsafe extern "win64" fn strncat(destination: *mut u8, source: *const u8, count: usize) -> *mut u8 {
    let end = destination.add(length(destination));
    let n = length_within(source, count);
    std::ptr::copy(source, end, n);
    *end.add(n) = 0;
    destination
}

unsafe extern "win64" fn strchr(string: *const u8, c: i32) -> *mut u8 {
    find(string, c as u8 as u32, false)
}

unsafe extern "win64" fn strrchr(string: *const u8, c: i32) -> *mut u8 {
    find(string, c as u8 as u32, true)
}

unsafe extern "win64" fn strstr(haystack: *const u8, needle: *const u8) -> *mut u8 {
    find_string(haystack, needle)
}

thread_local! {
    static STRTOK: Cell<*mut u8> = const { Cell::new(std::ptr::null_mut()) };
}

unsafe extern "win64" fn strtok(string: *mut u8, delimiters: *const u8) -> *mut u8 {
    let mut context = STRTOK.get();
    let token = tokenize(string, delimiters, &mut context);
    STRTOK.set(context);
    token
}

unsafe extern "win64" fn strtok_s(
    string: *mut u8,
    delimiters: *const u8,
    context: *mut *mut u8,
) -> *mut u8 {
    tokenize(string, delimiters, context)
}

unsafe extern "win64" fn strdup(string: *const u8) -> *mut u8 {
    match string.is_null() {
        true => std::ptr::null_mut(),
        false => malloc_copy(c_bytes(string)),
    }
}

unsafe extern "win64" fn memchr(block: *const u8, c: i32, count: usize) -> *mut u8 {
    let bytes = std::slice::from_raw_parts(block, count);
    match bytes.iter().position(|&b| b == c as u8) {
        Some(i) => block.add(i) as *mut u8,
        None => std::ptr::null_mut(),
    }
}

unsafe extern "win64" fn memcmp(a: *const u8, b: *const u8, count: usize) -> i32 {
    let (a, b) = (
        std::slice::from_raw_parts(a, count),
        std::slice::from_raw_parts(b, count),
    );
    a.cmp(b) as i32
}

unsafe extern "win64" fn memcpy(
    destination: *mut c_void,
    source: *const c_void,
    count: usize,
) -> *mut c_void {
    // Visual C++'s memcpy is also memmove, and some code relies on it.
    std::ptr::copy(source.cast::<u8>(), destination.cast::<u8>(), count);
    destination
}

unsafe extern "win64" fn memmove(
    destination: *mut c_void,
    source: *const c_void,
    count: usize,
) -> *mut c_void {
    std::ptr::copy(source.cast::<u8>(), destination.cast::<u8>(), count);
    destination
}

unsafe extern "win64" fn memset(destination: *mut c_void, c: i32, count: usize) -> *mut c_void {
    std::ptr::write_bytes(destination.cast::<u8>(), c as u8, count);
    destination
}

/// memcpy_s and memmove_s.
unsafe extern "win64" fn memmove_s(
    destination: *mut c_void,
    size: usize,
    source: *const c_void,
    count: usize,
) -> i32 {
    if count == 0 {
        return 0;
    }
    if destination.is_null() {
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    }
    if source.is_null() || size < count {
        std::ptr::write_bytes(destination.cast::<u8>(), 0, size);
        let error = if source.is_null() { EINVAL } else { ERANGE };
        set_errno(error);
        invalid_parameter();
        return error;
    }
    std::ptr::copy(source.cast::<u8>(), destination.cast::<u8>(), count);
    0
}

// The C locale's character classes, with Visual C++'s values.
const UPPER: i32 = 0x1;
const LOWER: i32 = 0x2;
const DIGIT: i32 = 0x4;
const SPACE: i32 = 0x8;
const PUNCT: i32 = 0x10;
const CONTROL: i32 = 0x20;
const BLANK: i32 = 0x40;
const HEX: i32 = 0x80;
const ALPHA: i32 = 0x100 | UPPER | LOWER;

fn class(c: i32) -> i32 {
    let Ok(c) = u8::try_from(c) else {
        return 0;
    };
    match c {
        b'A'..=b'F' => UPPER | HEX | 0x100,
        b'G'..=b'Z' => UPPER | 0x100,
        b'a'..=b'f' => LOWER | HEX | 0x100,
        b'g'..=b'z' => LOWER | 0x100,
        b'0'..=b'9' => DIGIT | HEX,
        b' ' => SPACE | BLANK,
        b'\t' => SPACE | CONTROL | BLANK,
        b'\n' | 0x0b | 0x0c | b'\r' => SPACE | CONTROL,
        0..=0x1f | 0x7f => CONTROL,
        0x21..=0x7e => PUNCT,
        _ => 0,
    }
}

/// Whether a byte is C's whitespace, which includes \v.
pub(super) fn is_space(c: u8) -> bool {
    class(c as i32) & SPACE != 0
}

unsafe extern "win64" fn isalnum(c: i32) -> i32 {
    class(c) & (ALPHA | DIGIT)
}

unsafe extern "win64" fn isalpha(c: i32) -> i32 {
    class(c) & ALPHA
}

unsafe extern "win64" fn isdigit(c: i32) -> i32 {
    class(c) & DIGIT
}

unsafe extern "win64" fn isspace(c: i32) -> i32 {
    class(c) & SPACE
}

unsafe extern "win64" fn isxdigit(c: i32) -> i32 {
    class(c) & HEX
}

unsafe extern "win64" fn tolower(c: i32) -> i32 {
    if (b'A' as i32..=b'Z' as i32).contains(&c) {
        c + 32
    } else {
        c
    }
}

unsafe extern "win64" fn toupper(c: i32) -> i32 {
    if (b'a' as i32..=b'z' as i32).contains(&c) {
        c - 32
    } else {
        c
    }
}

unsafe extern "win64" fn iswdigit(c: u16) -> i32 {
    match c {
        0x30..=0x39 => DIGIT,
        _ => 0,
    }
}

unsafe extern "win64" fn iswspace(c: u16) -> i32 {
    match char::from_u32(c as u32) {
        Some(c) if c.is_whitespace() => SPACE,
        _ => 0,
    }
}

unsafe extern "win64" fn wcschr(string: *const u16, c: u16) -> *mut u16 {
    find(string, c as u32, false)
}

unsafe extern "win64" fn wcsrchr(string: *const u16, c: u16) -> *mut u16 {
    find(string, c as u32, true)
}

unsafe extern "win64" fn wcsstr(haystack: *const u16, needle: *const u16) -> *mut u16 {
    find_string(haystack, needle)
}

unsafe extern "win64" fn wcscmp(a: *const u16, b: *const u16) -> i32 {
    compare(a, b, usize::MAX, false)
}

unsafe extern "win64" fn wcsncmp(a: *const u16, b: *const u16, count: usize) -> i32 {
    compare(a, b, count, false)
}

unsafe extern "win64" fn wcsicmp(a: *const u16, b: *const u16) -> i32 {
    compare(a, b, usize::MAX, true)
}

unsafe extern "win64" fn wcspbrk(string: *const u16, set: *const u16) -> *mut u16 {
    let mut p = string;
    while *p != 0 {
        if contains(set, *p as u32) {
            return p as *mut u16;
        }
        p = p.add(1);
    }
    std::ptr::null_mut()
}

unsafe extern "win64" fn wcscspn(string: *const u16, set: *const u16) -> usize {
    let mut n = 0;
    while *string.add(n) != 0 && !contains(set, *string.add(n) as u32) {
        n += 1;
    }
    n
}

unsafe extern "win64" fn wcsncpy(
    destination: *mut u16,
    source: *const u16,
    count: usize,
) -> *mut u16 {
    let n = length_within(source, count);
    std::ptr::copy(source, destination, n);
    std::ptr::write_bytes(destination.add(n), 0, count - n);
    destination
}

unsafe extern "win64" fn wcscpy_s(destination: *mut u16, size: usize, source: *const u16) -> i32 {
    copy_secure(destination, size, source, usize::MAX, false)
}

unsafe extern "win64" fn wcsncpy_s(
    destination: *mut u16,
    size: usize,
    source: *const u16,
    count: usize,
) -> i32 {
    if count == 0 && destination.is_null() && size == 0 {
        return 0;
    }
    if count == 0 && !destination.is_null() && size > 0 {
        *destination = 0;
        return 0;
    }
    copy_secure(destination, size, source, count, count == usize::MAX)
}

unsafe extern "win64" fn wcscat_s(destination: *mut u16, size: usize, source: *const u16) -> i32 {
    append_secure(destination, size, source)
}

unsafe extern "win64" fn wcstok_s(
    string: *mut u16,
    delimiters: *const u16,
    context: *mut *mut u16,
) -> *mut u16 {
    tokenize(string, delimiters, context)
}

/// mbstowcs: UTF-8 to UTF-16. With no destination, counts.
unsafe extern "win64" fn mbstowcs(destination: *mut u16, source: *const u8, count: usize) -> usize {
    let units = super::wide(&super::text(c_bytes(source)));
    if destination.is_null() {
        return units.len();
    }
    let n = units.len().min(count);
    destination.copy_from_nonoverlapping(units.as_ptr(), n);
    if n < count {
        *destination.add(n) = 0;
    }
    n
}

/// wcstombs: UTF-16 to UTF-8, without splitting a character. With no
/// destination, counts.
unsafe extern "win64" fn wcstombs(destination: *mut u8, source: *const u16, count: usize) -> usize {
    let text = super::w_text(super::w_units(source));
    if destination.is_null() {
        return text.len();
    }
    let mut n = 0;
    for c in text.chars() {
        if n + c.len_utf8() > count {
            break;
        }
        c.encode_utf8(std::slice::from_raw_parts_mut(
            destination.add(n),
            c.len_utf8(),
        ));
        n += c.len_utf8();
    }
    if n < count {
        *destination.add(n) = 0;
    }
    n
}

unsafe extern "win64" fn ismbblead(_: u32) -> i32 {
    0
}

/// The digits of `value`, with a minus sign for negative base-10 numbers.
fn digits(value: i32, radix: i32) -> Option<String> {
    if !(2..=36).contains(&radix) {
        return None;
    }
    let negative = radix == 10 && value < 0;
    let mut magnitude = if negative {
        value.unsigned_abs()
    } else {
        value as u32
    };
    let mut digits = Vec::new();
    loop {
        digits.push(std::char::from_digit(magnitude % radix as u32, radix as u32).unwrap());
        magnitude /= radix as u32;
        if magnitude == 0 {
            break;
        }
    }
    if negative {
        digits.push('-');
    }
    Some(digits.iter().rev().collect())
}

unsafe extern "win64" fn itoa(value: i32, buffer: *mut u8, radix: i32) -> *mut u8 {
    let text = digits(value, radix).unwrap_or_default();
    buffer.copy_from_nonoverlapping(text.as_ptr(), text.len());
    *buffer.add(text.len()) = 0;
    buffer
}

unsafe extern "win64" fn itoa_s(value: i32, buffer: *mut u8, size: usize, radix: i32) -> i32 {
    let Some(text) = digits(value, radix).filter(|_| !buffer.is_null() && size > 0) else {
        if !buffer.is_null() && size > 0 {
            *buffer = 0;
        }
        set_errno(EINVAL);
        invalid_parameter();
        return EINVAL;
    };
    if text.len() >= size {
        *buffer = 0;
        set_errno(ERANGE);
        invalid_parameter();
        return ERANGE;
    }
    itoa(value, buffer, radix);
    0
}

unsafe extern "win64" fn byteswap_uint64(value: u64) -> u64 {
    value.swap_bytes()
}

/// Reads a decimal number like strtod, from the start of `text`: a sign,
/// digits with a point, and an exponent (e or d). Returns it and its length.
pub(super) fn parse_float(text: &[u8]) -> Option<(f64, usize)> {
    let mut i = 0;
    let mut number = String::new();
    if let Some(&sign @ (b'+' | b'-')) = text.first() {
        number.push(sign as char);
        i += 1;
    }
    let mut digits = 0;
    while let Some(&c) = text.get(i).filter(|c| c.is_ascii_digit()) {
        number.push(c as char);
        digits += 1;
        i += 1;
    }
    if text.get(i) == Some(&b'.') {
        number.push('.');
        i += 1;
        while let Some(&c) = text.get(i).filter(|c| c.is_ascii_digit()) {
            number.push(c as char);
            digits += 1;
            i += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if matches!(text.get(i), Some(b'e' | b'E' | b'd' | b'D')) {
        let mut j = i + 1;
        let mut exponent = String::from("e");
        if let Some(&sign @ (b'+' | b'-')) = text.get(j) {
            exponent.push(sign as char);
            j += 1;
        }
        if text.get(j).is_some_and(|c| c.is_ascii_digit()) {
            while let Some(&c) = text.get(j).filter(|c| c.is_ascii_digit()) {
                exponent.push(c as char);
                j += 1;
            }
            number.push_str(&exponent);
            i = j;
        }
    }
    Some((number.parse().unwrap_or(0.0), i))
}

unsafe extern "win64" fn strtod(string: *const u8, end: *mut *mut u8) -> f64 {
    let text = c_bytes(string);
    let start = text.iter().take_while(|&&c| is_space(c)).count();
    let Some((value, length)) = parse_float(&text[start..]) else {
        if !end.is_null() {
            *end = string as *mut u8;
        }
        return 0.0;
    };
    if !end.is_null() {
        *end = string.add(start + length) as *mut u8;
    }
    let nonzero = text[start..start + length]
        .iter()
        .take_while(|c| !matches!(c, b'e' | b'E' | b'd' | b'D'))
        .any(|c| (b'1'..=b'9').contains(c));
    if value.is_infinite() || (value == 0.0 && nonzero) {
        set_errno(ERANGE);
    }
    value
}

unsafe extern "win64" fn strtod_l(string: *const u8, end: *mut *mut u8, _: *mut c_void) -> f64 {
    strtod(string, end)
}

unsafe extern "win64" fn atof(string: *const u8) -> f64 {
    strtod(string, std::ptr::null_mut())
}

/// Reads an integer like strtol. Returns whether it's negative, its value
/// (`None` if it overflowed 64 bits), and how much it read (0: nothing).
fn parse_integer(text: &[u8], base: i32) -> (bool, Option<u64>, usize) {
    if base < 0 || base == 1 || base > 36 {
        set_errno(EINVAL);
        return (false, Some(0), 0);
    }
    let mut base = base as u32;
    let mut i = text.iter().take_while(|&&c| is_space(c)).count();
    let negative = text.get(i) == Some(&b'-');
    if matches!(text.get(i), Some(b'-' | b'+')) {
        i += 1;
    }
    let hex_prefix = text.get(i) == Some(&b'0')
        && matches!(text.get(i + 1), Some(b'x' | b'X'))
        && text.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit());
    if (base == 0 || base == 16) && hex_prefix {
        base = 16;
        i += 2;
    } else if base == 0 {
        base = if text.get(i) == Some(&b'0') { 8 } else { 10 };
    }
    let start = i;
    let mut value = Some(0u64);
    while let Some(digit) = text.get(i).and_then(|&c| (c as char).to_digit(base)) {
        value = value.and_then(|v| v.checked_mul(base as u64)?.checked_add(digit as u64));
        i += 1;
    }
    match i == start {
        true => (false, Some(0), 0),
        false => (negative, value, i),
    }
}

/// strtol and its kin, for a signed type of `bits` bits.
fn signed(text: &[u8], base: i32, bits: u32) -> (i64, usize) {
    let (negative, value, length) = parse_integer(text, base);
    let max = (1u64 << (bits - 1)) - 1;
    let result = match (negative, value) {
        (false, Some(v)) if v <= max => v as i64,
        (true, Some(v)) if v <= max + 1 => (v as i64).wrapping_neg(),
        (false, _) => {
            set_errno(ERANGE);
            max as i64
        }
        (true, _) => {
            set_errno(ERANGE);
            -(max as i64) - 1
        }
    };
    (result, length)
}

/// strtoul and its kin, for an unsigned type of `bits` bits.
fn unsigned(text: &[u8], base: i32, bits: u32) -> (u64, usize) {
    let (negative, value, length) = parse_integer(text, base);
    let max = if bits == 64 {
        u64::MAX
    } else {
        (1 << bits) - 1
    };
    let result = match value {
        Some(v) if v <= max => {
            if negative {
                v.wrapping_neg() & max
            } else {
                v
            }
        }
        _ => {
            set_errno(ERANGE);
            max
        }
    };
    (result, length)
}

unsafe fn set_end<U>(end: *mut *mut U, string: *const U, length: usize) {
    if !end.is_null() {
        *end = string.add(length) as *mut U;
    }
}

unsafe extern "win64" fn strtol(string: *const u8, end: *mut *mut u8, base: i32) -> i32 {
    let (value, length) = signed(c_bytes(string), base, 32);
    set_end(end, string, length);
    value as i32
}

unsafe extern "win64" fn strtoul(string: *const u8, end: *mut *mut u8, base: i32) -> u32 {
    let (value, length) = unsigned(c_bytes(string), base, 32);
    set_end(end, string, length);
    value as u32
}

unsafe extern "win64" fn strtoi64_l(
    string: *const u8,
    end: *mut *mut u8,
    base: i32,
    _: *mut c_void,
) -> i64 {
    let (value, length) = signed(c_bytes(string), base, 64);
    set_end(end, string, length);
    value
}

unsafe extern "win64" fn strtoui64(string: *const u8, end: *mut *mut u8, base: i32) -> u64 {
    let (value, length) = unsigned(c_bytes(string), base, 64);
    set_end(end, string, length);
    value
}

unsafe extern "win64" fn strtoui64_l(
    string: *const u8,
    end: *mut *mut u8,
    base: i32,
    _: *mut c_void,
) -> u64 {
    strtoui64(string, end, base)
}

unsafe extern "win64" fn atoi(string: *const u8) -> i32 {
    signed(c_bytes(string), 10, 32).0 as i32
}

/// A wide string as bytes, one for each unit, so positions match. Units
/// that aren't ASCII become 0xff, which no number has.
unsafe fn ascii(string: *const u16) -> Vec<u8> {
    super::w_units(string)
        .iter()
        .map(|&c| u8::try_from(c).ok().filter(u8::is_ascii).unwrap_or(0xff))
        .collect()
}

unsafe extern "win64" fn wtoi(string: *const u16) -> i32 {
    signed(&ascii(string), 10, 32).0 as i32
}

unsafe extern "win64" fn wcstoul(string: *const u16, end: *mut *mut u16, base: i32) -> u32 {
    let (value, length) = unsigned(&ascii(string), base, 32);
    set_end(end, string, length);
    value as u32
}

pub(super) fn functions() -> Vec<(&'static str, usize)> {
    named! {
        "strlen" => strlen,
        "strcmp" => strcmp,
        "strncmp" => strncmp,
        "_stricmp" => stricmp,
        "_strnicmp" => strnicmp,
        "strcpy" => strcpy,
        "strcpy_s" => strcpy_s,
        "strncpy" => strncpy,
        "strncpy_s" => strncpy_s,
        "strcat_s" => strcat_s,
        "strncat" => strncat,
        "strchr" => strchr,
        "strrchr" => strrchr,
        "strstr" => strstr,
        "strtok" => strtok,
        "strtok_s" => strtok_s,
        "_strdup" => strdup,
        "memchr" => memchr,
        "memcmp" => memcmp,
        "memcpy" => memcpy,
        "memmove" => memmove,
        "memset" => memset,
        "memcpy_s" => memmove_s,
        "memmove_s" => memmove_s,
        "isalnum" => isalnum,
        "isalpha" => isalpha,
        "isdigit" => isdigit,
        "isspace" => isspace,
        "isxdigit" => isxdigit,
        "tolower" => tolower,
        "toupper" => toupper,
        "iswdigit" => iswdigit,
        "iswspace" => iswspace,
        "wcschr" => wcschr,
        "wcsrchr" => wcsrchr,
        "wcsstr" => wcsstr,
        "wcscoll" => wcscmp,
        "wcsncmp" => wcsncmp,
        "_wcsicmp" => wcsicmp,
        "_wcsicoll" => wcsicmp,
        "wcspbrk" => wcspbrk,
        "wcscspn" => wcscspn,
        "wcsncpy" => wcsncpy,
        "wcscpy_s" => wcscpy_s,
        "wcsncpy_s" => wcsncpy_s,
        "wcscat_s" => wcscat_s,
        "wcstok_s" => wcstok_s,
        "mbstowcs" => mbstowcs,
        "wcstombs" => wcstombs,
        "_ismbblead" => ismbblead,
        "_itoa" => itoa,
        "_itoa_s" => itoa_s,
        "_byteswap_uint64" => byteswap_uint64,
        "strtod" => strtod,
        "_strtod_l" => strtod_l,
        "atof" => atof,
        "strtol" => strtol,
        "strtoul" => strtoul,
        "_strtoi64_l" => strtoi64_l,
        "_strtoui64" => strtoui64,
        "_strtoui64_l" => strtoui64_l,
        "atoi" => atoi,
        "_wtoi" => wtoi,
        "_wtol" => wtoi,
        "wcstoul" => wcstoul,
    }
}
