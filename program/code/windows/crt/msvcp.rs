//! msvcp100.dll: the iostream classes the game builds on, locales,
//! `_Lockit`, and the functions that throw the standard exceptions.
//!
//! The game was compiled with Visual C++ 2010's headers, whose inline code
//! reads and writes these objects directly, so they keep that version's
//! 64-bit layouts. The game makes its own stream buffers (a `basic_filebuf`
//! over our `FILE`s), so the base classes here only need their defaults.
//!
//! Member functions take `this` first. Those that return an object, such as
//! an `fpos` or a `locale`, take where to put it second and return it.
//! Constructors of classes with a virtual base take a last argument that
//! says whether to build that base too. The destructors of `basic_istream`,
//! `basic_ostream` and `basic_iostream` get their `basic_ios`, as their
//! virtual destructor came from `ios_base`.
//!
//! An exception can't pass through Rust code, so a `clear` that should throw
//! `ios_base::failure` logs instead, and these call the game's stream
//! functions without catching what they throw.

use std::ffi::c_void;
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Lock, Shared, code, free, malloc, named, text, w_text, w_units};

const EOF: i32 = -1;

/// `_BADOFF`: the offset for a failed seek.
const BAD_OFFSET: i64 = -1;
static BADOFF: i64 = BAD_OFFSET;

// ios_base's flags.
const GOOD: i32 = 0;
const EOF_BIT: i32 = 1;
const FAIL: i32 = 2;
const BAD: i32 = 4;
const STATE_MASK: i32 = 0x17;

const SKIPWS: i32 = 0x1;
const UNITBUF: i32 = 0x2;
const UPPERCASE: i32 = 0x4;
const SHOWBASE: i32 = 0x8;
const SHOWPOS: i32 = 0x20;
const LEFT: i32 = 0x40;
const INTERNAL: i32 = 0x100;
const ADJUSTFIELD: i32 = 0x1c0;
const DEC: i32 = 0x200;
const OCT: i32 = 0x400;
const HEX: i32 = 0x800;
const BASEFIELD: i32 = 0xe00;

// Open modes and seek directions.
const IN: i32 = 0x1;
const OUT: i32 = 0x2;
const ATE: i32 = 0x4;
const APP: i32 = 0x8;
const TRUNC: i32 = 0x10;
const BINARY: i32 = 0x20;
const NOCREATE: i32 = 0x40;
const NOREPLACE: i32 = 0x80;
const SEEK_CUR: i32 = 1;

/// A function table, with the missing type information before it.
#[repr(C)]
struct VTable<const N: usize>([*const (); N]);

unsafe impl<const N: usize> Sync for VTable<N> {}

impl<const N: usize> VTable<N> {
    fn address(&'static self) -> usize {
        &self.0[1] as *const *const () as usize
    }
}

/// Calls entry `slot` of an object's function table, as `F`.
unsafe fn virtual_function<F: Copy>(object: *const c_void, slot: usize) -> F {
    let table = *object.cast::<*const usize>();
    code::<F>(*table.add(slot))
}

// Locales. There's one, the C locale, with no facets of its own, so the
// game's `use_facet` makes each facet it needs through its `_Getcat`.

/// locale::facet.
#[repr(C)]
struct Facet {
    vtable: usize,
    references: AtomicUsize,
}

/// A count that never goes down, for facets that are never freed.
const FOREVER: usize = usize::MAX;

/// locale::_Locimp.
#[repr(C)]
struct Locimp {
    facet: Facet,
    facets: *mut *mut Facet,
    count: usize,
    categories: i32,
    transparent: bool,
    /// The name, as a std::string.
    name: [u8; 32],
}

/// std::locale.
#[repr(C)]
struct Locale {
    imp: *mut Locimp,
}

/// A std::string holding a short string, which fits inside it.
const fn short_string(text: &[u8]) -> [u8; 32] {
    let mut string = [0; 32];
    let mut i = 0;
    while i < text.len() {
        string[i] = text[i];
        i += 1;
    }
    string[16] = text.len() as u8;
    string[24] = 15;
    string
}

static LOCIMP_VTABLE: VTable<2> = VTable([std::ptr::null(), facet_delete as *const ()]);

static GLOBAL: Shared<Locimp> = Shared::new(Locimp {
    facet: Facet {
        vtable: 0,
        references: AtomicUsize::new(FOREVER),
    },
    facets: std::ptr::null_mut(),
    count: 0,
    categories: 0x3f,
    transparent: false,
    name: short_string(b"C"),
});

fn global_locale() -> *mut Locimp {
    static ONCE: Once = Once::new();
    let global = GLOBAL.get();
    // Other threads may be reading it, so it's written only once.
    ONCE.call_once(|| unsafe { (*global).facet.vtable = LOCIMP_VTABLE.address() });
    global
}

unsafe extern "win64" fn get_global_locale() -> *mut Locimp {
    global_locale()
}

unsafe extern "win64" fn facet_incref(facet: *mut Facet) {
    let references = &(*facet).references;
    let _ = references.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        (n != FOREVER).then(|| n + 1)
    });
}

/// Takes away a reference. Returns the facet if that was the last, for the
/// caller to delete.
unsafe extern "win64" fn facet_decref(facet: *mut Facet) -> *mut Facet {
    let references = &(*facet).references;
    // What the count was before is what tells whether this took the last:
    // reading it again afterwards could see another thread's 0 too.
    let before = references.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        (n != 0 && n != FOREVER).then(|| n - 1)
    });
    match before {
        Ok(1) | Err(0) => facet,
        _ => std::ptr::null_mut(),
    }
}

/// A facet's deleting destructor.
unsafe extern "win64" fn facet_delete(facet: *mut Facet, flags: u32) -> *mut Facet {
    if flags & 1 != 0 && facet.cast() != GLOBAL.get() {
        free(facet.cast());
    }
    facet
}

/// A new locale holding the global one.
unsafe fn new_locale() -> *mut Locale {
    let locale = malloc(size_of::<Locale>()).cast::<Locale>();
    if !locale.is_null() {
        let imp = global_locale();
        facet_incref(imp.cast());
        locale.write(Locale { imp });
    }
    locale
}

/// Deletes a locale made by `new_locale`.
unsafe fn delete_locale(locale: *mut Locale) {
    if locale.is_null() {
        return;
    }
    drop_locale(locale);
    free(locale.cast());
}

unsafe fn drop_locale(locale: *mut Locale) {
    let imp = (*locale).imp;
    if !imp.is_null() {
        let last = facet_decref(imp.cast());
        if !last.is_null() {
            virtual_function::<unsafe extern "win64" fn(*mut Facet, u32) -> *mut Facet>(
                last.cast(),
                0,
            )(last, 1);
        }
    }
}

unsafe fn copy_locale(to: *mut Locale, from: *const Locale) -> *mut Locale {
    let imp = (*from).imp;
    if !imp.is_null() {
        facet_incref(imp.cast());
    }
    to.write(Locale { imp });
    to
}

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// `locale::id::operator size_t`: the facet's number, given out on first use.
unsafe extern "win64" fn locale_id(id: *mut usize) -> usize {
    let lock = lockit(LOCK_LOCALE);
    if *id == 0 {
        *id = NEXT_ID.fetch_add(1, Ordering::Relaxed) + 1;
    }
    unlock(lock);
    *id
}

/// `codecvt<char, char, int>::id`.
static CODECVT_ID: Shared<usize> = Shared::new(0);

/// codecvt<char, char, int>, which changes nothing.
static CODECVT_VTABLE: VTable<9> = VTable([
    std::ptr::null(),
    facet_delete as *const (),
    codecvt_always_noconv as *const (),
    codecvt_max_length as *const (),
    codecvt_encoding as *const (),
    codecvt_do_in as *const (),
    codecvt_do_out as *const (),
    codecvt_do_unshift as *const (),
    codecvt_do_length as *const (),
]);

const NOCONV: i32 = 3;

/// `codecvt::_Getcat`: makes the facet, and says it's a ctype category.
unsafe extern "win64" fn codecvt_getcat(facet: *mut *const Facet, _locale: *const Locale) -> usize {
    if !facet.is_null() && (*facet).is_null() {
        let new = malloc(size_of::<Facet>()).cast::<Facet>();
        if !new.is_null() {
            new.write(Facet {
                vtable: CODECVT_VTABLE.address(),
                references: AtomicUsize::new(0),
            });
        }
        *facet = new;
    }
    2
}

unsafe extern "win64" fn codecvt_always_noconv(_this: *const Facet) -> bool {
    true
}

unsafe extern "win64" fn codecvt_max_length(_this: *const Facet) -> i32 {
    1
}

unsafe extern "win64" fn codecvt_encoding(_this: *const Facet) -> i32 {
    1
}

type Convert = unsafe extern "win64" fn(
    *const Facet,
    *mut i32,
    *const u8,
    *const u8,
    *mut *const u8,
    *mut u8,
    *mut u8,
    *mut *mut u8,
) -> i32;

#[allow(clippy::too_many_arguments)]
unsafe extern "win64" fn codecvt_do_in(
    _this: *const Facet,
    _state: *mut i32,
    from: *const u8,
    _from_end: *const u8,
    from_next: *mut *const u8,
    to: *mut u8,
    _to_end: *mut u8,
    to_next: *mut *mut u8,
) -> i32 {
    *from_next = from;
    *to_next = to;
    NOCONV
}

#[allow(clippy::too_many_arguments)]
unsafe extern "win64" fn codecvt_do_out(
    this: *const Facet,
    state: *mut i32,
    from: *const u8,
    from_end: *const u8,
    from_next: *mut *const u8,
    to: *mut u8,
    to_end: *mut u8,
    to_next: *mut *mut u8,
) -> i32 {
    codecvt_do_in(this, state, from, from_end, from_next, to, to_end, to_next)
}

unsafe extern "win64" fn codecvt_do_unshift(
    _this: *const Facet,
    _state: *mut i32,
    to: *mut u8,
    _to_end: *mut u8,
    to_next: *mut *mut u8,
) -> i32 {
    *to_next = to;
    NOCONV
}

unsafe extern "win64" fn codecvt_do_length(
    _this: *const Facet,
    _state: *const i32,
    from: *const u8,
    from_end: *const u8,
    most: usize,
) -> i32 {
    (from_end as usize).saturating_sub(from as usize).min(most) as i32
}

// The non-virtual members call the virtual ones, as a facet the game made
// may replace them.

unsafe extern "win64" fn always_noconv(this: *const Facet) -> bool {
    virtual_function::<unsafe extern "win64" fn(*const Facet) -> bool>(this.cast(), 1)(this)
}

#[allow(clippy::too_many_arguments)]
unsafe extern "win64" fn codecvt_in(
    this: *const Facet,
    state: *mut i32,
    from: *const u8,
    from_end: *const u8,
    from_next: *mut *const u8,
    to: *mut u8,
    to_end: *mut u8,
    to_next: *mut *mut u8,
) -> i32 {
    virtual_function::<Convert>(this.cast(), 4)(
        this, state, from, from_end, from_next, to, to_end, to_next,
    )
}

#[allow(clippy::too_many_arguments)]
unsafe extern "win64" fn codecvt_out(
    this: *const Facet,
    state: *mut i32,
    from: *const u8,
    from_end: *const u8,
    from_next: *mut *const u8,
    to: *mut u8,
    to_end: *mut u8,
    to_next: *mut *mut u8,
) -> i32 {
    virtual_function::<Convert>(this.cast(), 5)(
        this, state, from, from_end, from_next, to, to_end, to_next,
    )
}

unsafe extern "win64" fn codecvt_unshift(
    this: *const Facet,
    state: *mut i32,
    to: *mut u8,
    to_end: *mut u8,
    to_next: *mut *mut u8,
) -> i32 {
    type Unshift =
        unsafe extern "win64" fn(*const Facet, *mut i32, *mut u8, *mut u8, *mut *mut u8) -> i32;
    virtual_function::<Unshift>(this.cast(), 6)(this, state, to, to_end, to_next)
}

// _Lockit: the library's own locks, which a thread can take again.

const LOCK_LOCALE: i32 = 0;
const LOCK_DEBUG: i32 = 3;
static LOCKS: [Lock; 8] = [const { Lock::new() }; 8];

fn lockit(kind: i32) -> i32 {
    if let Some(lock) = LOCKS.get(kind as usize) {
        lock.lock();
    }
    kind
}

fn unlock(kind: i32) {
    if let Some(lock) = LOCKS.get(kind as usize) {
        lock.unlock();
    }
}

unsafe extern "win64" fn lockit_new(this: *mut i32, kind: i32) -> *mut i32 {
    *this = lockit(kind);
    this
}

unsafe extern "win64" fn lockit_drop(this: *mut i32) {
    unlock(*this);
}

// The containers' iterator tracking, which the game only uses in debug
// builds.

/// _Container_proxy.
#[repr(C)]
struct ContainerProxy {
    container: *const c_void,
    first: *mut IteratorBase,
}

/// _Iterator_base12.
#[repr(C)]
struct IteratorBase {
    proxy: *mut ContainerProxy,
    next: *mut IteratorBase,
}

/// `_Container_base12::_Orphan_all`: forgets the container's iterators.
unsafe extern "win64" fn orphan_all(this: *mut *mut ContainerProxy) {
    let proxy = *this;
    if proxy.is_null() {
        return;
    }
    let lock = lockit(LOCK_DEBUG);
    let mut iterator = (*proxy).first;
    while !iterator.is_null() {
        (*iterator).proxy = std::ptr::null_mut();
        iterator = (*iterator).next;
    }
    (*proxy).first = std::ptr::null_mut();
    unlock(lock);
}

unsafe extern "win64" fn nothing(_this: *mut c_void) {}

unsafe extern "win64" fn nothing2(_this: *mut c_void, _other: *mut c_void) {}

// basic_streambuf<char>.

#[repr(C)]
struct Streambuf {
    vtable: usize,
    lock: *mut Lock,
    get_first: *mut u8,
    put_first: *mut u8,
    i_get_first: *mut *mut u8,
    i_put_first: *mut *mut u8,
    get_next: *mut u8,
    put_next: *mut u8,
    i_get_next: *mut *mut u8,
    i_put_next: *mut *mut u8,
    get_count: i32,
    put_count: i32,
    i_get_count: *mut i32,
    i_put_count: *mut i32,
    locale: *mut Locale,
}

/// std::fpos<int>: a stream position.
#[repr(C)]
#[derive(Clone, Copy)]
struct Fpos {
    offset: i64,
    file_position: i64,
    state: i32,
}

impl Fpos {
    fn at(offset: i64) -> Self {
        Self {
            offset,
            file_position: 0,
            state: 0,
        }
    }

    fn offset(&self) -> i64 {
        self.offset + self.file_position
    }
}

static STREAMBUF_VTABLE: VTable<17> = VTable([
    std::ptr::null(),
    streambuf_delete as *const (),
    streambuf_lock as *const (),
    streambuf_unlock as *const (),
    streambuf_eof as *const (),
    streambuf_pbackfail as *const (),
    showmanyc as *const (),
    streambuf_eof as *const (),
    uflow as *const (),
    xsgetn as *const (),
    xsgetn_s as *const (),
    xsputn as *const (),
    streambuf_seekoff as *const (),
    streambuf_seekpos as *const (),
    setbuf as *const (),
    sync as *const (),
    imbue as *const (),
]);

// The function table's entries.
const OVERFLOW: usize = 3;
const SHOWMANYC: usize = 5;
const UNDERFLOW: usize = 6;
const UFLOW: usize = 7;
const XSGETN: usize = 8;
const XSPUTN: usize = 10;
const SEEKOFF: usize = 11;
const SEEKPOS: usize = 12;
const SYNC: usize = 14;

type Seekoff = unsafe extern "win64" fn(*mut Streambuf, *mut Fpos, i64, i32, i32) -> *mut Fpos;
type Seekpos = unsafe extern "win64" fn(*mut Streambuf, *mut Fpos, *const Fpos, i32) -> *mut Fpos;
type Sized = unsafe extern "win64" fn(*mut Streambuf) -> i64;
type Meta = unsafe extern "win64" fn(*mut Streambuf) -> i32;
type MetaOf = unsafe extern "win64" fn(*mut Streambuf, i32) -> i32;
type Get = unsafe extern "win64" fn(*mut Streambuf, *mut u8, i64) -> i64;
type Put = unsafe extern "win64" fn(*mut Streambuf, *const u8, i64) -> i64;

unsafe fn call<F: Copy>(this: *mut Streambuf, slot: usize) -> F {
    virtual_function::<F>(this.cast(), slot)
}

unsafe extern "win64" fn streambuf_new(this: *mut Streambuf) -> *mut Streambuf {
    std::ptr::write_bytes(this, 0, 1);
    (*this).vtable = STREAMBUF_VTABLE.address();
    (*this).lock = Box::into_raw(Box::new(Lock::new()));
    (*this).locale = new_locale();
    streambuf_init(this);
    this
}

unsafe extern "win64" fn streambuf_drop(this: *mut Streambuf) {
    (*this).vtable = STREAMBUF_VTABLE.address();
    delete_locale((*this).locale);
    (*this).locale = std::ptr::null_mut();
    if !(*this).lock.is_null() {
        drop(Box::from_raw((*this).lock));
        (*this).lock = std::ptr::null_mut();
    }
}

unsafe extern "win64" fn streambuf_delete(this: *mut Streambuf, flags: u32) -> *mut Streambuf {
    streambuf_drop(this);
    if flags & 1 != 0 {
        free(this.cast());
    }
    this
}

/// `_Init`: points the buffer at its own pointers, and empties it.
unsafe extern "win64" fn streambuf_init(this: *mut Streambuf) {
    let s = &mut *this;
    s.i_get_first = &mut s.get_first;
    s.i_put_first = &mut s.put_first;
    s.i_get_next = &mut s.get_next;
    s.i_put_next = &mut s.put_next;
    s.i_get_count = &mut s.get_count;
    s.i_put_count = &mut s.put_count;
    setp(this, std::ptr::null_mut(), std::ptr::null_mut());
    setg(
        this,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    );
}

unsafe extern "win64" fn streambuf_lock(this: *mut Streambuf) {
    if let Some(lock) = (*this).lock.as_ref() {
        lock.lock();
    }
}

unsafe extern "win64" fn streambuf_unlock(this: *mut Streambuf) {
    if let Some(lock) = (*this).lock.as_ref() {
        lock.unlock();
    }
}

/// The defaults of overflow and underflow: nothing to read or write.
unsafe extern "win64" fn streambuf_eof(_this: *mut Streambuf) -> i32 {
    EOF
}

unsafe extern "win64" fn streambuf_pbackfail(_this: *mut Streambuf, _c: i32) -> i32 {
    EOF
}

unsafe extern "win64" fn showmanyc(_this: *mut Streambuf) -> i64 {
    0
}

unsafe extern "win64" fn streambuf_seekoff(
    _this: *mut Streambuf,
    result: *mut Fpos,
    _offset: i64,
    _way: i32,
    _mode: i32,
) -> *mut Fpos {
    result.write(Fpos::at(BAD_OFFSET));
    result
}

unsafe extern "win64" fn streambuf_seekpos(
    _this: *mut Streambuf,
    result: *mut Fpos,
    _position: *const Fpos,
    _mode: i32,
) -> *mut Fpos {
    result.write(Fpos::at(BAD_OFFSET));
    result
}

unsafe extern "win64" fn setbuf(
    this: *mut Streambuf,
    _buffer: *mut u8,
    _size: i64,
) -> *mut Streambuf {
    this
}

unsafe extern "win64" fn sync(_this: *mut Streambuf) -> i32 {
    0
}

unsafe extern "win64" fn imbue(_this: *mut Streambuf, _locale: *const Locale) {}

unsafe fn gptr(this: *mut Streambuf) -> *mut u8 {
    *(*this).i_get_next
}

unsafe fn pptr(this: *mut Streambuf) -> *mut u8 {
    *(*this).i_put_next
}

/// How many characters are left to read in the buffer.
unsafe fn get_available(this: *mut Streambuf) -> i64 {
    if gptr(this).is_null() {
        0
    } else {
        *(*this).i_get_count as i64
    }
}

unsafe fn put_available(this: *mut Streambuf) -> i64 {
    if pptr(this).is_null() {
        0
    } else {
        *(*this).i_put_count as i64
    }
}

/// `_Gninc`: the next character to read, moving past it.
unsafe fn get_next(this: *mut Streambuf) -> *mut u8 {
    *(*this).i_get_count -= 1;
    let next = *(*this).i_get_next;
    *(*this).i_get_next = next.add(1);
    next
}

/// `_Pninc`: where to write the next character, moving past it.
unsafe extern "win64" fn put_next(this: *mut Streambuf) -> *mut u8 {
    *(*this).i_put_count -= 1;
    let next = *(*this).i_put_next;
    *(*this).i_put_next = next.add(1);
    next
}

unsafe extern "win64" fn setg(this: *mut Streambuf, first: *mut u8, next: *mut u8, last: *mut u8) {
    *(*this).i_get_first = first;
    *(*this).i_get_next = next;
    *(*this).i_get_count = (last as isize - next as isize) as i32;
}

unsafe fn setp(this: *mut Streambuf, first: *mut u8, last: *mut u8) {
    *(*this).i_put_first = first;
    *(*this).i_put_next = first;
    *(*this).i_put_count = (last as isize - first as isize) as i32;
}

unsafe extern "win64" fn gbump(this: *mut Streambuf, count: i32) {
    *(*this).i_get_count -= count;
    *(*this).i_get_next = (*(*this).i_get_next).offset(count as isize);
}

unsafe extern "win64" fn pbump(this: *mut Streambuf, count: i32) {
    *(*this).i_put_count -= count;
    *(*this).i_put_next = (*(*this).i_put_next).offset(count as isize);
}

unsafe extern "win64" fn in_avail(this: *mut Streambuf) -> i64 {
    match get_available(this) {
        0 => call::<Sized>(this, SHOWMANYC)(this),
        available => available,
    }
}

unsafe fn sgetc(this: *mut Streambuf) -> i32 {
    match get_available(this) {
        0 => call::<Meta>(this, UNDERFLOW)(this),
        _ => *gptr(this) as i32,
    }
}

unsafe extern "win64" fn sbumpc(this: *mut Streambuf) -> i32 {
    match get_available(this) {
        0 => call::<Meta>(this, UFLOW)(this),
        _ => *get_next(this) as i32,
    }
}

unsafe fn snextc(this: *mut Streambuf) -> i32 {
    match sbumpc(this) {
        EOF => EOF,
        _ => sgetc(this),
    }
}

unsafe extern "win64" fn sputc(this: *mut Streambuf, c: u8) -> i32 {
    match put_available(this) {
        0 => call::<MetaOf>(this, OVERFLOW)(this, c as i32),
        _ => {
            *put_next(this) = c;
            c as i32
        }
    }
}

unsafe extern "win64" fn sgetn(this: *mut Streambuf, buffer: *mut u8, count: i64) -> i64 {
    call::<Get>(this, XSGETN)(this, buffer, count)
}

unsafe extern "win64" fn sputn(this: *mut Streambuf, buffer: *const u8, count: i64) -> i64 {
    call::<Put>(this, XSPUTN)(this, buffer, count)
}

unsafe fn pubsync(this: *mut Streambuf) -> i32 {
    call::<Meta>(this, SYNC)(this)
}

unsafe extern "win64" fn pubseekoff(
    this: *mut Streambuf,
    result: *mut Fpos,
    offset: i64,
    way: i32,
    mode: i32,
) -> *mut Fpos {
    call::<Seekoff>(this, SEEKOFF)(this, result, offset, way, mode)
}

unsafe extern "win64" fn pubseekpos(
    this: *mut Streambuf,
    result: *mut Fpos,
    position: *const Fpos,
    mode: i32,
) -> *mut Fpos {
    call::<Seekpos>(this, SEEKPOS)(this, result, position, mode)
}

unsafe extern "win64" fn getloc(this: *const Streambuf, result: *mut Locale) -> *mut Locale {
    match (*this).locale.as_ref() {
        Some(locale) => copy_locale(result, locale),
        None => {
            let imp = global_locale();
            facet_incref(imp.cast());
            result.write(Locale { imp });
            result
        }
    }
}

/// The default uflow: underflow, then move past what it found.
unsafe extern "win64" fn uflow(this: *mut Streambuf) -> i32 {
    match call::<Meta>(this, UNDERFLOW)(this) {
        EOF => EOF,
        _ => *get_next(this) as i32,
    }
}

unsafe extern "win64" fn xsgetn(this: *mut Streambuf, buffer: *mut u8, count: i64) -> i64 {
    let mut done = 0;
    while done < count {
        let available = get_available(this);
        if available > 0 {
            let n = available.min(count - done);
            buffer.add(done as usize).copy_from(gptr(this), n as usize);
            gbump(this, n as i32);
            done += n;
            continue;
        }
        match call::<Meta>(this, UFLOW)(this) {
            EOF => break,
            c => {
                *buffer.add(done as usize) = c as u8;
                done += 1;
            }
        }
    }
    done
}

unsafe extern "win64" fn xsgetn_s(
    this: *mut Streambuf,
    buffer: *mut u8,
    _size: usize,
    count: i64,
) -> i64 {
    call::<Get>(this, XSGETN)(this, buffer, count)
}

unsafe extern "win64" fn xsputn(this: *mut Streambuf, buffer: *const u8, count: i64) -> i64 {
    let mut done = 0;
    while done < count {
        let available = put_available(this);
        if available > 0 {
            let n = available.min(count - done);
            pptr(this).copy_from(buffer.add(done as usize), n as usize);
            pbump(this, n as i32);
            done += n;
            continue;
        }
        if call::<MetaOf>(this, OVERFLOW)(this, *buffer.add(done as usize) as i32) == EOF {
            break;
        }
        done += 1;
    }
    done
}

// ios_base and basic_ios<char>.

#[repr(C)]
struct Ios {
    vtable: usize,
    standard: usize,
    state: i32,
    exceptions: i32,
    flags: i32,
    precision: i64,
    width: i64,
    words: *mut c_void,
    callbacks: *mut c_void,
    locale: *mut Locale,
    // basic_ios's own.
    streambuf: *mut Streambuf,
    tie: *mut Ostream,
    fill: u8,
}

static IOS_BASE_VTABLE: VTable<2> = VTable([std::ptr::null(), ios_base_delete as *const ()]);
static IOS_VTABLE: VTable<2> = VTable([std::ptr::null(), ios_delete as *const ()]);

unsafe extern "win64" fn ios_new(this: *mut Ios) -> *mut Ios {
    std::ptr::write_bytes(this, 0, 1);
    (*this).vtable = IOS_VTABLE.address();
    this
}

/// `ios_base::_Ios_base_dtor`.
unsafe extern "win64" fn ios_base_dtor(this: *mut Ios) {
    delete_locale((*this).locale);
    (*this).locale = std::ptr::null_mut();
}

unsafe extern "win64" fn ios_drop(this: *mut Ios) {
    (*this).vtable = IOS_BASE_VTABLE.address();
    ios_base_dtor(this);
}

unsafe extern "win64" fn ios_base_delete(this: *mut Ios, flags: u32) -> *mut Ios {
    ios_base_dtor(this);
    if flags & 1 != 0 {
        free(this.cast());
    }
    this
}

unsafe extern "win64" fn ios_delete(this: *mut Ios, flags: u32) -> *mut Ios {
    ios_drop(this);
    if flags & 1 != 0 {
        free(this.cast());
    }
    this
}

/// `basic_ios::init`.
unsafe fn ios_init(this: *mut Ios, streambuf: *mut Streambuf, standard: bool) {
    let ios = &mut *this;
    ios.locale = std::ptr::null_mut();
    ios.standard = 0;
    ios.exceptions = GOOD;
    ios.flags = SKIPWS | DEC;
    ios.precision = 6;
    ios.width = 0;
    ios.words = std::ptr::null_mut();
    ios.callbacks = std::ptr::null_mut();
    ios.state = GOOD;
    ios.locale = new_locale();
    ios.streambuf = streambuf;
    ios.tie = std::ptr::null_mut();
    ios.fill = b' ';
    if streambuf.is_null() {
        ios.state = BAD;
    }
    if standard {
        crate::log!("crt: a game stream is a standard one");
    }
}

/// `ios_base::clear`. Throwing `failure` isn't supported, so it logs.
unsafe fn ios_base_clear(this: *mut Ios, state: i32) {
    (*this).state = state & STATE_MASK;
    if (*this).state & (*this).exceptions != 0 {
        crate::log!(
            "crt: a stream would throw ios_base::failure, state {:#x}",
            (*this).state
        );
    }
}

unsafe extern "win64" fn ios_clear(this: *mut Ios, state: i32, _reraise: bool) {
    let missing = if (*this).streambuf.is_null() { BAD } else { 0 };
    ios_base_clear(this, state | missing);
}

unsafe extern "win64" fn ios_setstate(this: *mut Ios, state: i32, reraise: bool) {
    if state != GOOD {
        ios_clear(this, (*this).state | state, reraise);
    }
}

// The streams. Each points at its basic_ios through its table of virtual
// base offsets.

#[repr(C)]
struct Istream {
    bases: *const i32,
    count: i64,
}

#[repr(C)]
struct Ostream {
    bases: *const i32,
}

#[repr(C)]
struct Iostream {
    input: Istream,
    output: Ostream,
}

static ISTREAM_BASES: [i32; 2] = [0, size_of::<Istream>() as i32];
static OSTREAM_BASES: [i32; 2] = [0, size_of::<Ostream>() as i32];
static IOSTREAM_INPUT_BASES: [i32; 2] = [0, size_of::<Iostream>() as i32];
static IOSTREAM_OUTPUT_BASES: [i32; 2] = [0, (size_of::<Iostream>() - size_of::<Istream>()) as i32];

static ISTREAM_VTABLE: VTable<2> = VTable([std::ptr::null(), istream_delete as *const ()]);
static OSTREAM_VTABLE: VTable<2> = VTable([std::ptr::null(), ostream_delete as *const ()]);
static IOSTREAM_VTABLE: VTable<2> = VTable([std::ptr::null(), iostream_delete as *const ()]);

/// A stream's basic_ios.
unsafe fn ios_of<T>(stream: *mut T) -> *mut Ios {
    let bases = *stream.cast::<*const i32>();
    stream.cast::<u8>().offset(*bases.add(1) as isize).cast()
}

unsafe extern "win64" fn istream_new(
    this: *mut Istream,
    streambuf: *mut Streambuf,
    standard: bool,
    build_base: i32,
) -> *mut Istream {
    if build_base != 0 {
        (*this).bases = ISTREAM_BASES.as_ptr();
        ios_new(ios_of(this));
    }
    let ios = ios_of(this);
    (*ios).vtable = ISTREAM_VTABLE.address();
    (*this).count = 0;
    ios_init(ios, streambuf, standard);
    this
}

unsafe extern "win64" fn ostream_new(
    this: *mut Ostream,
    streambuf: *mut Streambuf,
    standard: bool,
    build_base: i32,
) -> *mut Ostream {
    if build_base != 0 {
        (*this).bases = OSTREAM_BASES.as_ptr();
        ios_new(ios_of(this));
    }
    let ios = ios_of(this);
    (*ios).vtable = OSTREAM_VTABLE.address();
    ios_init(ios, streambuf, standard);
    this
}

unsafe extern "win64" fn iostream_new(
    this: *mut Iostream,
    streambuf: *mut Streambuf,
    build_base: i32,
) -> *mut Iostream {
    if build_base != 0 {
        (*this).input.bases = IOSTREAM_INPUT_BASES.as_ptr();
        (*this).output.bases = IOSTREAM_OUTPUT_BASES.as_ptr();
        ios_new(ios_of(this));
    }
    istream_new(&mut (*this).input, streambuf, false, 0);
    // The output half shares the input half's basic_ios, already set up.
    (*ios_of(this)).vtable = IOSTREAM_VTABLE.address();
    this
}

// The destructors get the basic_ios, and leave it for the caller to destroy.

unsafe extern "win64" fn istream_drop(ios: *mut Ios) {
    (*ios).vtable = ISTREAM_VTABLE.address();
}

unsafe extern "win64" fn ostream_drop(ios: *mut Ios) {
    (*ios).vtable = OSTREAM_VTABLE.address();
}

unsafe extern "win64" fn iostream_drop(ios: *mut Ios) {
    (*ios).vtable = IOSTREAM_VTABLE.address();
    ostream_drop(ios);
    istream_drop(ios);
}

/// A deleting destructor for a stream of ours, whose basic_ios is `before`
/// bytes after its start.
unsafe fn delete_stream(
    ios: *mut Ios,
    flags: u32,
    before: usize,
    drop: unsafe extern "win64" fn(*mut Ios),
) {
    drop(ios);
    ios_drop(ios);
    if flags & 1 != 0 {
        free(ios.cast::<u8>().sub(before).cast());
    }
}

unsafe extern "win64" fn istream_delete(ios: *mut Ios, flags: u32) -> *mut Ios {
    delete_stream(ios, flags, size_of::<Istream>(), istream_drop);
    ios
}

unsafe extern "win64" fn ostream_delete(ios: *mut Ios, flags: u32) -> *mut Ios {
    delete_stream(ios, flags, size_of::<Ostream>(), ostream_drop);
    ios
}

unsafe extern "win64" fn iostream_delete(ios: *mut Ios, flags: u32) -> *mut Ios {
    delete_stream(ios, flags, size_of::<Iostream>(), iostream_drop);
    ios
}

/// A sentry: locks the stream buffer while a stream uses it.
struct Sentry(*mut Streambuf);

impl Sentry {
    unsafe fn new(ios: *mut Ios) -> Self {
        let streambuf = (*ios).streambuf;
        if !streambuf.is_null() {
            call::<unsafe extern "win64" fn(*mut Streambuf)>(streambuf, 1)(streambuf);
        }
        Self(streambuf)
    }
}

impl Drop for Sentry {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { call::<unsafe extern "win64" fn(*mut Streambuf)>(self.0, 2)(self.0) };
        }
    }
}

/// `_Ipfx`: gets an input stream ready, skipping spaces unless `noskip`.
unsafe extern "win64" fn ipfx(this: *mut Istream, noskip: bool) -> bool {
    let ios = ios_of(this);
    if (*ios).state == GOOD {
        if !(*ios).tie.is_null() {
            flush((*ios).tie);
        }
        if !noskip && (*ios).flags & SKIPWS != 0 {
            let streambuf = (*ios).streambuf;
            let mut c = sgetc(streambuf);
            loop {
                if c == EOF {
                    ios_setstate(ios, EOF_BIT, false);
                    break;
                }
                if !super::strings::is_space(c as u8) {
                    break;
                }
                c = snextc(streambuf);
            }
        }
        if (*ios).state == GOOD {
            return true;
        }
    }
    ios_setstate(ios, FAIL, false);
    false
}

/// `_Osfx`: flushes after output if the stream asks for it.
unsafe extern "win64" fn osfx(this: *mut Ostream) {
    let ios = ios_of(this);
    if (*ios).state == GOOD && (*ios).flags & UNITBUF != 0 && pubsync((*ios).streambuf) == EOF {
        ios_setstate(ios, BAD, false);
    }
}

/// The output sentry: flushes the tied stream, and whether output may go on.
unsafe fn output_ready(this: *mut Ostream) -> bool {
    let ios = ios_of(this);
    if (*ios).state == GOOD && !(*ios).tie.is_null() && (*ios).tie != this {
        flush((*ios).tie);
    }
    (*ios).state == GOOD
}

/// What the output sentry does when it's done.
unsafe fn output_done(this: *mut Ostream) {
    if !super::eh::uncaught() {
        osfx(this);
    }
}

unsafe extern "win64" fn flush(this: *mut Ostream) -> *mut Ostream {
    let ios = ios_of(this);
    if !(*ios).streambuf.is_null() {
        let _sentry = Sentry::new(ios);
        if output_ready(this) && pubsync((*ios).streambuf) == EOF {
            ios_setstate(ios, BAD, false);
        }
        output_done(this);
    }
    this
}

unsafe extern "win64" fn write(this: *mut Ostream, data: *const u8, count: i64) -> *mut Ostream {
    let ios = ios_of(this);
    let _sentry = Sentry::new(ios);
    let ready = output_ready(this);
    let state = if ready && sputn((*ios).streambuf, data, count) == count {
        GOOD
    } else {
        BAD
    };
    ios_setstate(ios, state, false);
    output_done(this);
    this
}

unsafe fn put(this: *mut Ostream, c: u8) {
    let ios = ios_of(this);
    let _sentry = Sentry::new(ios);
    let mut state = GOOD;
    if !output_ready(this) || sputc((*ios).streambuf, c) == EOF {
        state = BAD;
    }
    ios_setstate(ios, state, false);
    output_done(this);
}

unsafe extern "win64" fn endl(this: *mut Ostream) -> *mut Ostream {
    put(this, b'\n');
    flush(this)
}

/// Writes a number as num_put does in the C locale: in the stream's base,
/// with its flags, padded to its width with its fill.
unsafe fn put_number(this: *mut Ostream, value: u64) -> *mut Ostream {
    let flags = (*ios_of(this)).flags;
    let show_base = flags & SHOWBASE != 0 && value != 0;
    let (prefix, digits) = match flags & BASEFIELD {
        OCT => (if show_base { "0" } else { "" }, format!("{value:o}")),
        HEX if flags & UPPERCASE != 0 => (if show_base { "0X" } else { "" }, format!("{value:X}")),
        HEX => (if show_base { "0x" } else { "" }, format!("{value:x}")),
        _ => ("", value.to_string()),
    };
    write_padded(this, prefix.as_bytes(), digits.as_bytes())
}

/// Like `put_number` for a signed number, which may show a plus sign.
unsafe fn put_signed(this: *mut Ostream, value: i64, bits: u32) -> *mut Ostream {
    let ios = ios_of(this);
    let flags = (*ios).flags;
    if matches!(flags & BASEFIELD, OCT | HEX) {
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1 << bits) - 1
        };
        return put_number(this, value as u64 & mask);
    }
    let digits = value.unsigned_abs().to_string();
    let prefix = match () {
        _ if value < 0 => "-",
        _ if flags & SHOWPOS != 0 => "+",
        _ => "",
    };
    write_padded(this, prefix.as_bytes(), digits.as_bytes())
}

unsafe fn write_padded(this: *mut Ostream, prefix: &[u8], digits: &[u8]) -> *mut Ostream {
    let ios = ios_of(this);
    let _sentry = Sentry::new(ios);
    if !output_ready(this) {
        ios_setstate(ios, BAD, false);
        output_done(this);
        return this;
    }
    let length = prefix.len() + digits.len();
    let padding = ((*ios).width.max(0) as usize).saturating_sub(length);
    let fill = vec![(*ios).fill; padding];
    let pieces: [&[u8]; 3] = match (*ios).flags & ADJUSTFIELD {
        LEFT => [prefix, digits, &fill],
        INTERNAL => [prefix, &fill, digits],
        _ => [&fill, prefix, digits],
    };
    (*ios).width = 0;
    let streambuf = (*ios).streambuf;
    let mut state = GOOD;
    for piece in pieces {
        if !piece.is_empty()
            && sputn(streambuf, piece.as_ptr(), piece.len() as i64) != piece.len() as i64
        {
            state = BAD;
        }
    }
    ios_setstate(ios, state, false);
    output_done(this);
    this
}

unsafe extern "win64" fn put_int(this: *mut Ostream, value: i32) -> *mut Ostream {
    put_signed(this, value as i64, 32)
}

unsafe extern "win64" fn put_unsigned(this: *mut Ostream, value: u32) -> *mut Ostream {
    put_number(this, value as u64)
}

unsafe extern "win64" fn put_u64(this: *mut Ostream, value: u64) -> *mut Ostream {
    put_number(this, value)
}

unsafe extern "win64" fn put_manipulator(
    this: *mut Ostream,
    manipulator: unsafe extern "win64" fn(*mut Ostream) -> *mut Ostream,
) -> *mut Ostream {
    manipulator(this);
    this
}

unsafe extern "win64" fn put_ios_manipulator(
    this: *mut Ostream,
    manipulator: unsafe extern "win64" fn(*mut Ios) -> *mut Ios,
) -> *mut Ostream {
    manipulator(ios_of(this));
    this
}

/// `operator>>(unsigned int&)`, as num_get reads it in the C locale.
unsafe extern "win64" fn get_unsigned(this: *mut Istream, value: *mut u32) -> *mut Istream {
    let ios = ios_of(this);
    let _sentry = Sentry::new(ios);
    let mut state = GOOD;
    if ipfx(this, false) {
        let streambuf = (*ios).streambuf;
        let mut field = Vec::new();
        let mut c = sgetc(streambuf);
        let take = |field: &mut Vec<u8>, c: &mut i32| {
            field.push(*c as u8);
            *c = snextc(streambuf);
        };
        if c == b'+' as i32 || c == b'-' as i32 {
            take(&mut field, &mut c);
        }
        let mut base = match (*ios).flags & BASEFIELD {
            OCT => 8,
            HEX => 16,
            DEC => 10,
            _ => 0,
        };
        let mut digits = 0;
        if (base == 0 || base == 16) && c == b'0' as i32 {
            take(&mut field, &mut c);
            digits += 1;
            if c == b'x' as i32 || c == b'X' as i32 {
                field.pop();
                take(&mut field, &mut c);
                field.pop();
                digits = 0;
                base = 16;
            } else if base == 0 {
                base = 8;
            }
        }
        if base == 0 {
            base = 10;
        }
        while c != EOF && (c as u8 as char).is_digit(base) {
            take(&mut field, &mut c);
            digits += 1;
        }
        if c == EOF {
            state |= EOF_BIT;
        }
        let text = text(&field);
        let (negative, number) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(&text)),
        };
        let number = if number.is_empty() && digits > 0 {
            "0"
        } else {
            number
        };
        match u32::from_str_radix(number, base) {
            Ok(number) if digits > 0 => {
                *value = if negative {
                    number.wrapping_neg()
                } else {
                    number
                }
            }
            _ => state |= FAIL,
        }
    }
    ios_setstate(ios, state, false);
    this
}

unsafe extern "win64" fn read(this: *mut Istream, buffer: *mut u8, count: i64) -> *mut Istream {
    let ios = ios_of(this);
    let _sentry = Sentry::new(ios);
    let mut state = GOOD;
    (*this).count = 0;
    if ipfx(this, true) {
        let got = sgetn((*ios).streambuf, buffer, count);
        (*this).count += got;
        if got != count {
            state |= EOF_BIT | FAIL;
        }
    }
    ios_setstate(ios, state, false);
    this
}

unsafe extern "win64" fn seekg(this: *mut Istream, offset: i64, way: i32) -> *mut Istream {
    let ios = ios_of(this);
    if (*ios).state & (FAIL | BAD) == 0 {
        let mut position = Fpos::at(0);
        pubseekoff((*ios).streambuf, &mut position, offset, way, IN);
        if position.offset() == BAD_OFFSET {
            ios_setstate(ios, FAIL, false);
        }
    }
    this
}

unsafe extern "win64" fn tellg(this: *mut Istream, result: *mut Fpos) -> *mut Fpos {
    let ios = ios_of(this);
    if (*ios).state & (FAIL | BAD) == 0 {
        pubseekoff((*ios).streambuf, result, 0, SEEK_CUR, IN)
    } else {
        result.write(Fpos::at(BAD_OFFSET));
        result
    }
}

/// `_Fiopen`: opens a file for a `basic_filebuf`.
unsafe extern "win64" fn fiopen(
    path: *const u16,
    mut mode: i32,
    _protection: i32,
) -> *mut super::stdio::File {
    const MODES: [(i32, &[u8]); 14] = [
        (IN, b"r"),
        (OUT, b"w"),
        (OUT | TRUNC, b"w"),
        (OUT | APP, b"a"),
        (IN | BINARY, b"rb"),
        (OUT | BINARY, b"wb"),
        (OUT | TRUNC | BINARY, b"wb"),
        (OUT | APP | BINARY, b"ab"),
        (IN | OUT, b"r+"),
        (IN | OUT | TRUNC, b"w+"),
        (IN | OUT | APP, b"a+"),
        (IN | OUT | BINARY, b"r+b"),
        (IN | OUT | TRUNC | BINARY, b"w+b"),
        (IN | OUT | APP | BINARY, b"a+b"),
    ];
    let path = w_text(w_units(path));
    let at_end = mode & ATE != 0;
    let no_replace = mode & NOREPLACE != 0;
    if mode & NOCREATE != 0 {
        mode |= IN;
    }
    if mode & APP != 0 {
        mode |= OUT;
    }
    mode &= !(ATE | NOCREATE | NOREPLACE);
    let Some(&(_, letters)) = MODES.iter().find(|(m, _)| *m == mode) else {
        return std::ptr::null_mut();
    };
    if no_replace && mode & (OUT | APP) != 0 {
        let existing = super::stdio::open(&path, b"r");
        if !existing.is_null() {
            super::stdio::fclose(existing);
            return std::ptr::null_mut();
        }
    }
    let file = super::stdio::open(&path, letters);
    if file.is_null() || !at_end || super::stdio::fseeki64(file, 0, 2) == 0 {
        return file;
    }
    super::stdio::fclose(file);
    std::ptr::null_mut()
}

unsafe extern "win64" fn uncaught_exception() -> bool {
    super::eh::uncaught()
}

/// `_FInf` and `_FNan`: a float's infinity and NaN, in a `_Dconst`.
static FINF: [u32; 4] = [0x7f80_0000, 0, 0, 0];
static FNAN: [u32; 4] = [0x7fc0_0000, 0, 0, 0];

pub(super) fn functions() -> Vec<(&'static str, usize)> {
    let mut list = named! {
        "??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ" => ios_new,
        "??0?$basic_iostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@@Z" => iostream_new,
        "??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z" => istream_new,
        "??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z" => ostream_new,
        "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ" => streambuf_new,
        "??0_Lockit@std@@QEAA@H@Z" => lockit_new,
        "??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ" => ios_drop,
        "??1?$basic_iostream@DU?$char_traits@D@std@@@std@@UEAA@XZ" => iostream_drop,
        "??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ" => istream_drop,
        "??1?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAA@XZ" => ostream_drop,
        "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ" => streambuf_drop,
        "??1_Container_base12@std@@QEAA@XZ" => orphan_all,
        "??1_Lockit@std@@QEAA@XZ" => lockit_drop,
        "??5?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@AEAI@Z" => get_unsigned,
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@H@Z" => put_int,
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@I@Z" => put_unsigned,
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@P6AAEAV01@AEAV01@@Z@Z" => put_manipulator,
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@P6AAEAVios_base@1@AEAV21@@Z@Z" => put_ios_manipulator,
        "??6?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV01@_K@Z" => put_u64,
        "??Bid@locale@std@@QEAA_KXZ" => locale_id,
        "??_7?$basic_ios@DU?$char_traits@D@std@@@std@@6B@" => IOS_VTABLE.address(),
        "??_7?$basic_istream@DU?$char_traits@D@std@@@std@@6B@" => ISTREAM_VTABLE.address(),
        "??_7?$basic_ostream@DU?$char_traits@D@std@@@std@@6B@" => OSTREAM_VTABLE.address(),
        "??_7ios_base@std@@6B@" => IOS_BASE_VTABLE.address(),
        "?_BADOFF@std@@3_JB" => &BADOFF as *const i64,
        "?_Decref@facet@locale@std@@QEAAPEAV123@XZ" => facet_decref,
        "?_Fiopen@std@@YAPEAU_iobuf@@PEB_WHH@Z" => fiopen,
        "?_Getcat@?$codecvt@DDH@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z" => codecvt_getcat,
        "?_Getgloballocale@locale@std@@CAPEAV_Locimp@12@XZ" => get_global_locale,
        "?_Incref@facet@locale@std@@QEAAXXZ" => facet_incref,
        "?_Init@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXXZ" => streambuf_init,
        "?_Ios_base_dtor@ios_base@std@@CAXPEAV12@@Z" => ios_base_dtor,
        "?_Ipfx@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA_N_N@Z" => ipfx,
        "?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ" => streambuf_lock,
        "?_Orphan_all@_Container_base0@std@@QEAAXXZ" => nothing,
        "?_Orphan_all@_Container_base12@std@@QEAAXXZ" => orphan_all,
        "?_Osfx@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ" => osfx,
        "?_Pninc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAPEADXZ" => put_next,
        "?_Swap_all@_Container_base0@std@@QEAAXAEAU12@@Z" => nothing2,
        "?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ" => streambuf_unlock,
        "?always_noconv@codecvt_base@std@@QEBA_NXZ" => always_noconv,
        "?clear@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z" => ios_clear,
        "?endl@std@@YAAEAV?$basic_ostream@DU?$char_traits@D@std@@@1@AEAV21@@Z" => endl,
        "?flush@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@XZ" => flush,
        "?gbump@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXH@Z" => gbump,
        "?getloc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEBA?AVlocale@2@XZ" => getloc,
        "?id@?$codecvt@DDH@std@@2V0locale@2@A" => CODECVT_ID.get(),
        "?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z" => imbue,
        "?in@?$codecvt@DDH@std@@QEBAHAEAHPEBD1AEAPEBDPEAD3AEAPEAD@Z" => codecvt_in,
        "?in_avail@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAA_JXZ" => in_avail,
        "?out@?$codecvt@DDH@std@@QEBAHAEAHPEBD1AEAPEBDPEAD3AEAPEAD@Z" => codecvt_out,
        "?pbump@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXH@Z" => pbump,
        "?pubseekoff@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@H@2@_JHH@Z" => pubseekoff,
        "?pubseekpos@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@H@2@V32@H@Z" => pubseekpos,
        "?read@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEAD_J@Z" => read,
        "?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ" => sbumpc,
        "?seekg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@_JH@Z" => seekg,
        "?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z" => setbuf,
        "?setg@?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAAXPEAD00@Z" => setg,
        "?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z" => ios_setstate,
        "?sgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAA_JPEAD_J@Z" => sgetn,
        "?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ" => showmanyc,
        "?sputc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHD@Z" => sputc,
        "?sputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAA_JPEBD_J@Z" => sputn,
        "?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ" => sync,
        "?tellg@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA?AV?$fpos@H@2@XZ" => tellg,
        "?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ" => uflow,
        "?uncaught_exception@std@@YA_NXZ" => uncaught_exception,
        "?unshift@?$codecvt@DDH@std@@QEBAHAEAHPEAD1AEAPEAD@Z" => codecvt_unshift,
        "?write@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEBD_J@Z" => write,
        "?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z" => xsgetn,
        "?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z" => xsputn,
        "_FInf" => &FINF as *const [u32; 4],
        "_FNan" => &FNAN as *const [u32; 4],
    };
    list.extend(super::eh::throwing_functions());
    list
}
