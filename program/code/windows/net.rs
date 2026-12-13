//! Windows' networking DLLs, made with what macOS has built in. See mod.rs for
//! the shared contract.
//!
//! - **ws2_32 and wsock32** (sockets) use BSD sockets. A Windows `SOCKET` is
//!   the macOS file descriptor's number. Windows numbers some address
//!   families, options, flags and errors differently, so they're converted.
//!   `WSAAsyncSelect` and `WSAAsyncGetHostByName` post window messages with
//!   user32's `PostMessageA`.
//! - **winhttp and wininet** (HTTP) send HTTPS with NSURLSession, which checks
//!   the server's certificate the way macOS does. Plain HTTP goes over a socket
//!   here instead, because NSURLSession only allows it for apps whose
//!   Info.plist says so.
//! - **crypt32** (certificates) reads them itself and checks them with
//!   Security.framework, so the game trusts what this Mac trusts.
//! - **iphlpapi** lists the network adapters and their IPv4 addresses.
//! - **rpcrt4** only turns UUIDs into text.
//!
//! This covers every function that Just Cause 3, its DLLs and CrashSender
//! import from these DLLs.

#![allow(non_snake_case, clippy::missing_safety_doc, clippy::too_many_arguments)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, null, null_mut};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock, PoisonError};
use std::thread::LocalKey;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{Export, last_error, loader, set_last_error};
use crate::objc::{
    CFRelease, Id, autoreleasepool, class, class_addIvar, class_addMethod, ivar,
    objc_allocateClassPair, objc_registerClassPair, selector, string, to_string,
};
use crate::{call_block, log, send};

/// Lists functions by name, and also by number for those that have one.
macro_rules! table {
    ($dll:literal; $($name:ident $(= $number:literal)? => $function:path),* $(,)?) => {
        vec![$(
            Export { dll: $dll, name: stringify!($name), address: $function as *const () as usize },
            $(Export { dll: $dll, name: concat!("#", $number), address: $function as *const () as usize },)?
        )*]
    };
}

pub fn exports() -> Vec<Export> {
    [
        // The game imports most of these by number. Winsock 1.1 (wsock32)
        // numbers a few of them differently from Winsock 2 (ws2_32).
        table!("ws2_32.dll";
            accept = 1 => accept,
            bind = 2 => bind,
            closesocket = 3 => closesocket,
            connect = 4 => connect,
            getpeername = 5 => getpeername,
            getsockname = 6 => getsockname,
            getsockopt = 7 => getsockopt,
            htonl = 8 => htonl,
            htons = 9 => htons,
            ioctlsocket = 10 => ioctlsocket,
            inet_addr = 11 => inet_addr,
            inet_ntoa = 12 => inet_ntoa,
            listen = 13 => listen,
            ntohl = 14 => ntohl,
            ntohs = 15 => ntohs,
            recv = 16 => recv,
            recvfrom = 17 => recvfrom,
            select = 18 => select,
            send = 19 => send,
            sendto = 20 => sendto,
            setsockopt = 21 => setsockopt,
            shutdown = 22 => shutdown,
            socket = 23 => socket,
            gethostbyaddr = 51 => gethostbyaddr,
            gethostbyname = 52 => gethostbyname,
            getservbyname = 55 => getservbyname,
            getservbyport = 56 => getservbyport,
            gethostname = 57 => gethostname,
            WSAAsyncSelect = 101 => WSAAsyncSelect,
            WSAAsyncGetHostByName = 103 => WSAAsyncGetHostByName,
            WSACancelAsyncRequest = 108 => WSACancelAsyncRequest,
            WSAGetLastError = 111 => WSAGetLastError,
            WSASetLastError = 112 => WSASetLastError,
            WSAStartup = 115 => WSAStartup,
            WSACleanup = 116 => WSACleanup,
            __WSAFDIsSet = 151 => __WSAFDIsSet,
            WSASocketA => WSASocketA,
            getaddrinfo => getaddrinfo,
            freeaddrinfo => freeaddrinfo,
            getnameinfo => getnameinfo,
            inet_pton => inet_pton,
            inet_ntop => inet_ntop,
        ),
        table!("wsock32.dll";
            accept = 1 => accept,
            bind = 2 => bind,
            closesocket = 3 => closesocket,
            connect = 4 => connect,
            getpeername = 5 => getpeername,
            getsockname = 6 => getsockname,
            getsockopt = 7 => ws1_getsockopt,
            htonl = 8 => htonl,
            htons = 9 => htons,
            inet_addr = 10 => inet_addr,
            inet_ntoa = 11 => inet_ntoa,
            ioctlsocket = 12 => ioctlsocket,
            listen = 13 => listen,
            ntohl = 14 => ntohl,
            ntohs = 15 => ntohs,
            recv = 16 => recv,
            recvfrom = 17 => recvfrom,
            select = 18 => select,
            send = 19 => send,
            sendto = 20 => sendto,
            setsockopt = 21 => ws1_setsockopt,
            shutdown = 22 => shutdown,
            socket = 23 => socket,
            gethostbyaddr = 51 => gethostbyaddr,
            gethostbyname = 52 => gethostbyname,
            getservbyname = 55 => getservbyname,
            getservbyport = 56 => getservbyport,
            gethostname = 57 => gethostname,
            WSAAsyncSelect = 101 => WSAAsyncSelect,
            WSAAsyncGetHostByName = 103 => WSAAsyncGetHostByName,
            WSACancelAsyncRequest = 108 => WSACancelAsyncRequest,
            WSAGetLastError = 111 => WSAGetLastError,
            WSASetLastError = 112 => WSASetLastError,
            WSAStartup = 115 => WSAStartup,
            WSACleanup = 116 => WSACleanup,
            __WSAFDIsSet = 151 => __WSAFDIsSet,
        ),
        table!("winhttp.dll";
            WinHttpCheckPlatform => WinHttpCheckPlatform,
            WinHttpOpen => WinHttpOpen,
            WinHttpConnect => WinHttpConnect,
            WinHttpOpenRequest => WinHttpOpenRequest,
            WinHttpAddRequestHeaders => WinHttpAddRequestHeaders,
            WinHttpSendRequest => WinHttpSendRequest,
            WinHttpReceiveResponse => WinHttpReceiveResponse,
            WinHttpQueryHeaders => WinHttpQueryHeaders,
            WinHttpQueryDataAvailable => WinHttpQueryDataAvailable,
            WinHttpReadData => WinHttpReadData,
            WinHttpSetStatusCallback => WinHttpSetStatusCallback,
            WinHttpCloseHandle => WinHttpCloseHandle,
            WinHttpCrackUrl => WinHttpCrackUrl,
        ),
        table!("wininet.dll";
            InternetOpenA => InternetOpenA,
            InternetOpenW => InternetOpenW,
            InternetOpenUrlA => InternetOpenUrlA,
            InternetConnectW => InternetConnectW,
            HttpOpenRequestW => HttpOpenRequestW,
            HttpSendRequestExW => HttpSendRequestExW,
            InternetWriteFile => InternetWriteFile,
            HttpEndRequestW => HttpEndRequestW,
            HttpQueryInfoW => HttpQueryInfoW,
            InternetReadFile => InternetReadFile,
            InternetSetOptionW => InternetSetOptionW,
            InternetQueryOptionW => InternetQueryOptionW,
            InternetGetConnectedState => InternetGetConnectedState,
            InternetCloseHandle => InternetCloseHandle,
        ),
        table!("crypt32.dll";
            CertOpenStore => CertOpenStore,
            CertCloseStore => CertCloseStore,
            CertCreateCertificateContext => CertCreateCertificateContext,
            CertAddEncodedCertificateToStore => CertAddEncodedCertificateToStore,
            CertDuplicateCertificateContext => CertDuplicateCertificateContext,
            CertFreeCertificateContext => CertFreeCertificateContext,
            CertGetCertificateChain => CertGetCertificateChain,
            CertVerifyCertificateChainPolicy => CertVerifyCertificateChainPolicy,
            CertFreeCertificateChain => CertFreeCertificateChain,
        ),
        table!("iphlpapi.dll";
            GetIpAddrTable => GetIpAddrTable,
            GetAdaptersInfo => GetAdaptersInfo,
        ),
        table!("rpcrt4.dll";
            UuidToStringA => UuidToStringA,
            RpcStringFreeA => RpcStringFreeA,
        ),
    ]
    .concat()
}

// ---- Shared helpers ----

const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// TRUE, or FALSE after setting the last error.
fn bool_result(result: Result<(), u32>) -> i32 {
    match result {
        Ok(()) => 1,
        Err(code) => {
            set_last_error(code);
            0
        }
    }
}

/// A handle, or NULL after setting the last error.
fn handle_result(result: Result<usize, u32>) -> usize {
    result.unwrap_or_else(|code| {
        set_last_error(code);
        0
    })
}

/// Text that Windows code passed as UTF-16 and NUL-terminated.
unsafe fn wide(text: *const u16) -> Option<String> {
    if text.is_null() {
        return None;
    }
    unsafe {
        let mut length = 0;
        while *text.add(length) != 0 {
            length += 1;
        }
        Some(String::from_utf16_lossy(slice::from_raw_parts(
            text, length,
        )))
    }
}

/// UTF-16 text with a length in characters, where `u32::MAX` (-1) means
/// NUL-terminated.
unsafe fn wide_counted(text: *const u16, length: u32) -> Option<String> {
    if text.is_null() {
        None
    } else if length == u32::MAX {
        unsafe { wide(text) }
    } else {
        let units = unsafe { slice::from_raw_parts(text, length as usize) };
        Some(String::from_utf16_lossy(units))
    }
}

/// Text in Windows' ANSI code page. It's nearly always ASCII. Anything that
/// isn't UTF-8 is read as Latin-1, which is close to Windows-1252.
unsafe fn ansi(text: *const c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    Some(ansi_text(bytes))
}

fn ansi_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|&byte| char::from(byte)).collect(),
    }
}

/// ANSI text with a length, where `u32::MAX` (-1) means NUL-terminated.
unsafe fn ansi_counted(text: *const c_char, length: u32) -> Option<String> {
    if text.is_null() {
        None
    } else if length == u32::MAX {
        unsafe { ansi(text) }
    } else {
        let bytes = unsafe { slice::from_raw_parts(text.cast::<u8>(), length as usize) };
        Some(ansi_text(bytes))
    }
}

fn bytes_of<T>(value: &T) -> &[u8] {
    // SAFETY: any value can be read as bytes. These are only C structs.
    unsafe { slice::from_raw_parts((value as *const T).cast(), size_of::<T>()) }
}

fn bytes_of_mut<T>(value: &mut T) -> &mut [u8] {
    // SAFETY: only used for C structs made of integers, which any bytes fit.
    unsafe { slice::from_raw_parts_mut((value as *mut T).cast(), size_of::<T>()) }
}

/// Runs `work` on a new Windows thread, so it can call the game's code, such
/// as a WinHTTP callback or `PostMessageA`. Until the loader can start Windows
/// threads (as in tests), it uses a plain thread.
fn spawn(work: impl FnOnce() + Send + 'static) {
    type Work = Box<dyn FnOnce() + Send>;
    unsafe extern "win64" fn start(parameter: usize) -> u32 {
        let work = unsafe { Box::from_raw(parameter as *mut Work) };
        work();
        0
    }
    static WINDOWS_THREADS: AtomicBool = AtomicBool::new(true);
    let parameter = Box::into_raw(Box::new(Box::new(work) as Work)) as usize;
    if WINDOWS_THREADS.load(Ordering::Relaxed) {
        let started = catch_unwind(AssertUnwindSafe(|| {
            loader::new_thread(start as *const () as usize, parameter, 0)
        }));
        match started {
            Ok(Ok(_)) => return,
            Ok(Err(error)) => log!("net: couldn't start a Windows thread: {error}"),
            Err(_) => WINDOWS_THREADS.store(false, Ordering::Relaxed),
        }
    }
    // SAFETY: the new thread was never started, so `parameter` is still ours.
    std::thread::spawn(move || unsafe { start(parameter) });
}

/// What this file uses from macOS's C library, which every program has.
#[allow(non_camel_case_types)]
mod sys {
    use std::ffi::{c_char, c_int, c_void};

    pub const AF_UNSPEC: c_int = 0;
    pub const AF_INET: c_int = 2;
    pub const AF_INET6: c_int = 30;
    pub const SOCK_STREAM: c_int = 1;
    pub const SOCK_DGRAM: c_int = 2;
    pub const SOL_SOCKET: c_int = 0xffff;
    pub const SO_ACCEPTCONN: c_int = 0x2;
    pub const SO_REUSEADDR: c_int = 0x4;
    pub const SO_REUSEPORT: c_int = 0x200;
    pub const SO_ERROR: c_int = 0x1007;
    pub const SO_TYPE: c_int = 0x1008;
    pub const SO_SNDTIMEO: c_int = 0x1005;
    pub const SO_RCVTIMEO: c_int = 0x1006;
    pub const SO_NOSIGPIPE: c_int = 0x1022;
    /// SO_LINGER on macOS counts in ticks. This one counts in seconds.
    pub const SO_LINGER_SEC: c_int = 0x1080;
    pub const IPPROTO_IP: c_int = 0;
    pub const IPPROTO_TCP: c_int = 6;
    pub const IPPROTO_IPV6: c_int = 41;
    pub const IPV6_V6ONLY: c_int = 27;
    pub const IP_DONTFRAG: c_int = 28;
    pub const TCP_KEEPALIVE: c_int = 0x10;
    pub const TCP_KEEPINTVL: c_int = 0x101;
    pub const TCP_KEEPCNT: c_int = 0x102;
    pub const MSG_PEEK: c_int = 0x2;
    pub const MSG_TRUNC: c_int = 0x10;
    pub const MSG_WAITALL: c_int = 0x40;
    pub const MSG_DONTWAIT: c_int = 0x80;
    pub const SHUT_RDWR: c_int = 2;
    pub const F_SETFD: c_int = 2;
    pub const F_GETFL: c_int = 3;
    pub const F_SETFL: c_int = 4;
    pub const FD_CLOEXEC: c_int = 1;
    pub const O_NONBLOCK: c_int = 4;
    pub const FIONREAD: u64 = 0x4004_667f;
    pub const POLLIN: i16 = 0x1;
    pub const POLLPRI: i16 = 0x2;
    pub const POLLOUT: i16 = 0x4;
    pub const POLLERR: i16 = 0x8;
    pub const POLLHUP: i16 = 0x10;
    pub const POLLNVAL: i16 = 0x20;
    pub const EINTR: c_int = 4;
    pub const EAGAIN: c_int = 35;
    pub const EINPROGRESS: c_int = 36;
    pub const AI_CANONNAME: c_int = 0x2;
    pub const AI_NUMERICSERV: c_int = 0x1000;
    pub const NI_NAMEREQD: c_int = 0x4;
    pub const EAI_SYSTEM: c_int = 11;
    pub const IFF_UP: u32 = 0x1;
    pub const IFF_LOOPBACK: u32 = 0x8;
    pub const IFF_RUNNING: u32 = 0x40;

    #[repr(C)]
    pub struct addrinfo {
        pub flags: c_int,
        pub family: c_int,
        pub socktype: c_int,
        pub protocol: c_int,
        pub addrlen: u32,
        pub canonname: *mut c_char,
        pub addr: *const u8,
        pub next: *mut addrinfo,
    }

    #[repr(C)]
    pub struct pollfd {
        pub fd: c_int,
        pub events: i16,
        pub revents: i16,
    }

    #[repr(C)]
    pub struct iovec {
        pub base: *mut c_void,
        pub len: usize,
    }

    #[repr(C)]
    pub struct msghdr {
        pub name: *mut c_void,
        pub namelen: u32,
        pub iov: *mut iovec,
        pub iovlen: c_int,
        pub control: *mut c_void,
        pub controllen: u32,
        pub flags: c_int,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct timeval {
        pub sec: i64,
        pub usec: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct linger {
        pub onoff: c_int,
        pub seconds: c_int,
    }

    #[repr(C)]
    pub struct servent {
        pub name: *mut c_char,
        pub aliases: *mut *mut c_char,
        pub port: c_int,
        pub proto: *mut c_char,
    }

    #[repr(C)]
    pub struct ifaddrs {
        pub next: *mut ifaddrs,
        pub name: *mut c_char,
        pub flags: u32,
        pub addr: *const u8,
        pub netmask: *const u8,
        pub dstaddr: *const u8,
        pub data: *mut c_void,
    }

    unsafe extern "C" {
        pub fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
        pub fn bind(fd: c_int, address: *const c_void, length: u32) -> c_int;
        pub fn connect(fd: c_int, address: *const c_void, length: u32) -> c_int;
        pub fn listen(fd: c_int, backlog: c_int) -> c_int;
        pub fn accept(fd: c_int, address: *mut c_void, length: *mut u32) -> c_int;
        pub fn recv(fd: c_int, buffer: *mut c_void, length: usize, flags: c_int) -> isize;
        pub fn recvmsg(fd: c_int, message: *mut msghdr, flags: c_int) -> isize;
        pub fn send(fd: c_int, buffer: *const c_void, length: usize, flags: c_int) -> isize;
        pub fn sendto(
            fd: c_int,
            buffer: *const c_void,
            length: usize,
            flags: c_int,
            address: *const c_void,
            address_length: u32,
        ) -> isize;
        pub fn shutdown(fd: c_int, how: c_int) -> c_int;
        pub fn close(fd: c_int) -> c_int;
        pub fn read(fd: c_int, buffer: *mut c_void, length: usize) -> isize;
        pub fn write(fd: c_int, buffer: *const c_void, length: usize) -> isize;
        pub fn pipe(fds: *mut c_int) -> c_int;
        pub fn getsockopt(
            fd: c_int,
            level: c_int,
            name: c_int,
            value: *mut c_void,
            length: *mut u32,
        ) -> c_int;
        pub fn setsockopt(
            fd: c_int,
            level: c_int,
            name: c_int,
            value: *const c_void,
            length: u32,
        ) -> c_int;
        pub fn getsockname(fd: c_int, address: *mut c_void, length: *mut u32) -> c_int;
        pub fn getpeername(fd: c_int, address: *mut c_void, length: *mut u32) -> c_int;
        pub fn ioctl(fd: c_int, request: u64, ...) -> c_int;
        pub fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
        pub fn poll(fds: *mut pollfd, count: u32, timeout: c_int) -> c_int;
        pub fn getaddrinfo(
            node: *const c_char,
            service: *const c_char,
            hints: *const addrinfo,
            result: *mut *mut addrinfo,
        ) -> c_int;
        pub fn freeaddrinfo(list: *mut addrinfo);
        pub fn getnameinfo(
            address: *const c_void,
            address_length: u32,
            host: *mut c_char,
            host_length: u32,
            service: *mut c_char,
            service_length: u32,
            flags: c_int,
        ) -> c_int;
        pub fn gethostname(name: *mut c_char, length: usize) -> c_int;
        pub fn inet_pton(family: c_int, text: *const c_char, address: *mut c_void) -> c_int;
        pub fn inet_addr(text: *const c_char) -> u32;
        pub fn getservbyname(name: *const c_char, protocol: *const c_char) -> *mut servent;
        pub fn getservbyport(port: c_int, protocol: *const c_char) -> *mut servent;
        pub fn getifaddrs(list: *mut *mut ifaddrs) -> c_int;
        pub fn freeifaddrs(list: *mut ifaddrs);
        pub fn malloc(size: usize) -> *mut c_void;
        pub fn free(pointer: *mut c_void);
        pub fn __error() -> *mut c_int;
    }
}

fn errno() -> c_int {
    // SAFETY: always points to this thread's errno.
    unsafe { *sys::__error() }
}

/// A Windows ANSI result that stays until this thread's next call, such as
/// `gethostbyname`'s, as Windows does. `pack` lays it out in a buffer of the
/// size given, and returns the size it used, or the size it needs.
fn per_thread(
    key: &'static LocalKey<RefCell<Vec<u64>>>,
    pack: impl Fn(*mut u8, usize) -> Result<usize, usize>,
) -> *mut u8 {
    key.with(|cell| {
        let mut buffer = cell.borrow_mut();
        if let Err(needed) = pack(buffer.as_mut_ptr().cast(), buffer.len() * 8) {
            buffer.resize(needed.div_ceil(8), 0);
            let _ = pack(buffer.as_mut_ptr().cast(), buffer.len() * 8);
        }
        buffer.as_mut_ptr().cast()
    })
}

thread_local! {
    static HOST_RESULT: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    static SERVICE_RESULT: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    static TEXT_RESULT: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

// ---- Winsock (ws2_32 and wsock32) ----

const INVALID_SOCKET: usize = !0;
const SOCKET_ERROR: i32 = -1;

const WIN_AF_INET: u16 = 2;
const WIN_AF_INET6: u16 = 23;

pub const WSAEINTR: u32 = 10004;
pub const WSAEACCES: u32 = 10013;
pub const WSAEFAULT: u32 = 10014;
pub const WSAEINVAL: u32 = 10022;
pub const WSAEMFILE: u32 = 10024;
pub const WSAEWOULDBLOCK: u32 = 10035;
pub const WSAEALREADY: u32 = 10037;
pub const WSAENOTSOCK: u32 = 10038;
pub const WSAEMSGSIZE: u32 = 10040;
pub const WSAENOPROTOOPT: u32 = 10042;
pub const WSAESOCKTNOSUPPORT: u32 = 10044;
pub const WSAEAFNOSUPPORT: u32 = 10047;
pub const WSAENOBUFS: u32 = 10055;
pub const WSAESHUTDOWN: u32 = 10058;
pub const WSAETIMEDOUT: u32 = 10060;
pub const WSAECONNREFUSED: u32 = 10061;
pub const WSAVERNOTSUPPORTED: u32 = 10092;
pub const WSANOTINITIALISED: u32 = 10093;
pub const WSATYPE_NOT_FOUND: u32 = 10109;
pub const WSAHOST_NOT_FOUND: u32 = 11001;
pub const WSATRY_AGAIN: u32 = 11002;
pub const WSANO_RECOVERY: u32 = 11003;
pub const WSANO_DATA: u32 = 11004;
const WSA_NOT_ENOUGH_MEMORY: u32 = 8;

/// The Winsock error for a macOS errno. Winsock numbers its errors 10000 plus
/// BSD's numbers, which macOS mostly shares.
pub fn socket_error(errno: i32) -> u32 {
    match errno {
        4 => WSAEINTR,
        9 | 38 => WSAENOTSOCK,
        13 | 1 => WSAEACCES,
        14 => WSAEFAULT,
        22 => WSAEINVAL,
        24 | 23 => WSAEMFILE,
        12 | 55 => WSAENOBUFS,
        // A broken pipe means this side has shut down sending.
        32 => WSAESHUTDOWN,
        // Windows says a non-blocking connect "would block" instead.
        35 | 36 => WSAEWOULDBLOCK,
        37..=65 => 10000 + errno as u32,
        _ => WSAEINVAL,
    }
}

/// The last macOS error, as a Winsock error.
fn last_socket_error() -> u32 {
    socket_error(errno())
}

fn check(result: c_int) -> Result<c_int, u32> {
    if result < 0 {
        Err(last_socket_error())
    } else {
        Ok(result)
    }
}

/// A Winsock integer result, or SOCKET_ERROR after setting the last error.
fn int_result(result: Result<i32, u32>) -> i32 {
    result.unwrap_or_else(|code| {
        set_last_error(code);
        SOCKET_ERROR
    })
}

fn fd(socket: usize) -> Result<c_int, u32> {
    c_int::try_from(socket).map_err(|_| WSAENOTSOCK)
}

/// A socket address in macOS's layout, which starts with its length and
/// numbers IPv6 30. Windows' has no length and numbers IPv6 23.
#[derive(Clone, Copy)]
#[repr(C, align(8))]
struct MacAddress {
    bytes: [u8; 128],
    len: u32,
}

impl MacAddress {
    fn empty() -> Self {
        MacAddress {
            bytes: [0; 128],
            len: 128,
        }
    }

    unsafe fn from_windows(address: *const u8, len: i32) -> Result<Self, u32> {
        if address.is_null() || len < 2 {
            return Err(WSAEFAULT);
        }
        let windows = unsafe { slice::from_raw_parts(address, len as usize) };
        let mut mac = Self::empty();
        match u16::from_le_bytes([windows[0], windows[1]]) {
            WIN_AF_INET => {
                if windows.len() < 16 {
                    return Err(WSAEFAULT);
                }
                mac.bytes[..2].copy_from_slice(&[16, sys::AF_INET as u8]);
                // The port and address.
                mac.bytes[2..8].copy_from_slice(&windows[2..8]);
                mac.len = 16;
            }
            WIN_AF_INET6 => {
                // Old programs leave out the scope at the end.
                if windows.len() < 24 {
                    return Err(WSAEFAULT);
                }
                mac.bytes[..2].copy_from_slice(&[28, sys::AF_INET6 as u8]);
                let end = windows.len().min(28);
                mac.bytes[2..end].copy_from_slice(&windows[2..end]);
                mac.len = 28;
            }
            // AF_UNSPEC, which disconnects a UDP socket.
            0 => {
                mac.bytes[0] = 16;
                mac.len = 16;
            }
            _ => return Err(WSAEAFNOSUPPORT),
        }
        Ok(mac)
    }

    fn family(&self) -> c_int {
        c_int::from(self.bytes[1])
    }

    fn windows_bytes(&self) -> Vec<u8> {
        match self.family() {
            sys::AF_INET => {
                let mut windows = vec![0; 16];
                windows[0] = WIN_AF_INET as u8;
                windows[2..8].copy_from_slice(&self.bytes[2..8]);
                windows
            }
            sys::AF_INET6 => {
                let mut windows = vec![0; 28];
                windows[0] = WIN_AF_INET6 as u8;
                windows[2..28].copy_from_slice(&self.bytes[2..28]);
                windows
            }
            _ => vec![0; 16],
        }
    }

    fn pointer(&self) -> *const c_void {
        self.bytes.as_ptr().cast()
    }

    fn pointer_mut(&mut self) -> *mut c_void {
        self.bytes.as_mut_ptr().cast()
    }
}

/// Writes an address into the game's buffer, as `accept` and `recvfrom` do.
/// The buffer is optional.
unsafe fn put_address(address: &MacAddress, out: *mut u8, out_len: *mut i32) -> Result<(), u32> {
    if out.is_null() {
        return Ok(());
    }
    if out_len.is_null() {
        return Err(WSAEFAULT);
    }
    let windows = address.windows_bytes();
    unsafe {
        if out_len.read_unaligned() < windows.len() as i32 {
            return Err(WSAEFAULT);
        }
        ptr::copy_nonoverlapping(windows.as_ptr(), out, windows.len());
        out_len.write_unaligned(windows.len() as i32);
    }
    Ok(())
}

unsafe fn get_int(fd: c_int, level: c_int, name: c_int) -> Result<c_int, u32> {
    let mut value: c_int = 0;
    let mut length = 4;
    check(unsafe { sys::getsockopt(fd, level, name, (&raw mut value).cast(), &mut length) })?;
    Ok(value)
}

unsafe fn set_int(fd: c_int, level: c_int, name: c_int, value: c_int) -> Result<(), u32> {
    check(unsafe { sys::setsockopt(fd, level, name, (&raw const value).cast(), 4) }).map(drop)
}

fn socket_type(fd: c_int) -> c_int {
    unsafe { get_int(fd, sys::SOL_SOCKET, sys::SO_TYPE) }.unwrap_or(0)
}

fn is_blocking(fd: c_int) -> bool {
    unsafe { sys::fcntl(fd, sys::F_GETFL) & sys::O_NONBLOCK == 0 }
}

fn set_blocking(fd: c_int, blocking: bool) -> Result<(), u32> {
    unsafe {
        let flags = check(sys::fcntl(fd, sys::F_GETFL))?;
        let flags = match blocking {
            true => flags & !sys::O_NONBLOCK,
            false => flags | sys::O_NONBLOCK,
        };
        check(sys::fcntl(fd, sys::F_SETFL, flags)).map(drop)
    }
}

/// Sets up a new socket the way Windows' behave: writing to a closed
/// connection is an error rather than a signal, and child processes don't get
/// it.
fn prepare(fd: c_int) {
    unsafe {
        let _ = set_int(fd, sys::SOL_SOCKET, sys::SO_NOSIGPIPE, 1);
        sys::fcntl(fd, sys::F_SETFD, sys::FD_CLOEXEC);
    }
    // A socket with this number may have been closed without closesocket.
    lock(&SOCKETS).remove(&fd);
    lock(&GAME_SOCKETS).remove(&fd);
}

static STARTED: AtomicUsize = AtomicUsize::new(0);

/// The sockets the game has open, which the last WSACleanup closes.
static GAME_SOCKETS: Mutex<BTreeSet<c_int>> = Mutex::new(BTreeSet::new());

pub unsafe extern "win64" fn WSAStartup(version: u16, data: *mut u8) -> i32 {
    if data.is_null() {
        return WSAEFAULT as i32;
    }
    let (major, minor) = (version & 0xff, version >> 8);
    let supported = if major > 2 || (major == 2 && minor > 2) {
        0x0202
    } else {
        version
    };
    // WSADATA as 64-bit Windows lays it out: two versions, two unused
    // counts, a pointer, then two strings of 257 and 129 bytes.
    unsafe {
        ptr::write_bytes(data, 0, 408);
        data.cast::<u16>().write_unaligned(supported);
        data.add(2).cast::<u16>().write_unaligned(0x0202);
        let description = b"WinSock 2.0";
        ptr::copy_nonoverlapping(description.as_ptr(), data.add(16), description.len());
        let status = b"Running";
        ptr::copy_nonoverlapping(status.as_ptr(), data.add(16 + 257), status.len());
    }
    if major < 1 || (major == 1 && minor < 1) {
        return WSAVERNOTSUPPORTED as i32;
    }
    STARTED.fetch_add(1, Ordering::Relaxed);
    0
}

pub unsafe extern "win64" fn WSACleanup() -> i32 {
    let ended = STARTED.try_update(Ordering::AcqRel, Ordering::Relaxed, |count| {
        count.checked_sub(1)
    });
    if ended == Ok(1) {
        // The last one ends Winsock: Windows closes the sockets and drops
        // the lookups that haven't finished, so no more messages come.
        lock(&LOOKUPS).clear();
        for fd in std::mem::take(&mut *lock(&GAME_SOCKETS)) {
            forget(fd);
            unsafe { sys::close(fd) };
        }
    }
    int_result(ended.map(|_| 0).map_err(|_| WSANOTINITIALISED))
}

pub unsafe extern "win64" fn WSAGetLastError() -> i32 {
    last_error() as i32
}

pub unsafe extern "win64" fn WSASetLastError(error: i32) {
    set_last_error(error as u32);
}

pub unsafe extern "win64" fn socket(family: i32, kind: i32, protocol: i32) -> usize {
    new_socket(family, kind, protocol)
}

pub unsafe extern "win64" fn WSASocketA(
    family: i32,
    kind: i32,
    protocol: i32,
    info: *const u8,
    _group: u32,
    _flags: u32,
) -> usize {
    // FROM_PROTOCOL_INFO takes them from the WSAPROTOCOL_INFOA.
    const FROM_INFO: i32 = -1;
    let (mut family, mut kind, mut protocol) = (family, kind, protocol);
    if !info.is_null() {
        let field = |offset| unsafe { info.add(offset).cast::<i32>().read_unaligned() };
        if family == FROM_INFO {
            family = field(76);
        }
        if kind == FROM_INFO {
            kind = field(88);
        }
        if protocol == FROM_INFO {
            protocol = field(92);
        }
    }
    // Overlapped I/O needs nothing here, because the game doesn't use it.
    new_socket(family, kind, protocol)
}

fn new_socket(family: i32, kind: i32, protocol: i32) -> usize {
    let family = match family as u16 {
        WIN_AF_INET => sys::AF_INET,
        WIN_AF_INET6 => sys::AF_INET6,
        _ => {
            set_last_error(WSAEAFNOSUPPORT);
            return INVALID_SOCKET;
        }
    };
    if !(1..=3).contains(&kind) {
        set_last_error(WSAESOCKTNOSUPPORT);
        return INVALID_SOCKET;
    }
    let fd = unsafe { sys::socket(family, kind, protocol) };
    if fd < 0 {
        set_last_error(last_socket_error());
        return INVALID_SOCKET;
    }
    prepare(fd);
    lock(&GAME_SOCKETS).insert(fd);
    if family == sys::AF_INET6 {
        // Windows' IPv6 sockets don't take IPv4 unless asked to.
        let _ = unsafe { set_int(fd, sys::IPPROTO_IPV6, sys::IPV6_V6ONLY, 1) };
    }
    fd as usize
}

pub unsafe extern "win64" fn bind(socket: usize, address: *const u8, length: i32) -> i32 {
    int_result((|| {
        let fd = fd(socket)?;
        let address = unsafe { MacAddress::from_windows(address, length) }?;
        check(unsafe { sys::bind(fd, address.pointer(), address.len) })
    })())
}

pub unsafe extern "win64" fn connect(socket: usize, address: *const u8, length: i32) -> i32 {
    int_result((|| {
        let fd = fd(socket)?;
        let address = unsafe { MacAddress::from_windows(address, length) }?;
        if unsafe { sys::connect(fd, address.pointer(), address.len) } == 0 {
            finished_connecting(fd);
            return Ok(0);
        }
        match errno() {
            sys::EINPROGRESS => {
                started_connecting(fd);
                Err(WSAEWOULDBLOCK)
            }
            // Disconnecting a UDP socket works, though macOS says it didn't.
            _ if address.family() == sys::AF_UNSPEC => Ok(0),
            error => Err(socket_error(error)),
        }
    })())
}

pub unsafe extern "win64" fn listen(socket: usize, backlog: i32) -> i32 {
    int_result((|| {
        let fd = fd(socket)?;
        // SOMAXCONN_HINT(n) is -n.
        let backlog = backlog.checked_abs().unwrap_or(i32::MAX).min(4096);
        check(unsafe { sys::listen(fd, backlog) })
    })())
}

pub unsafe extern "win64" fn accept(socket: usize, address: *mut u8, length: *mut i32) -> usize {
    let accepted = (|| unsafe {
        let fd = fd(socket)?;
        if !address.is_null() && length.is_null() {
            return Err(WSAEFAULT);
        }
        let mut peer = MacAddress::empty();
        let new = sys::accept(fd, peer.pointer_mut(), &mut peer.len);
        rearm(fd, FD_ACCEPT);
        if new < 0 {
            return Err(last_socket_error());
        }
        prepare(new);
        lock(&GAME_SOCKETS).insert(new);
        let _ = set_blocking(new, is_blocking(fd));
        inherit_watch(fd, new);
        if let Err(error) = put_address(&peer, address, length) {
            closesocket(new as usize);
            return Err(error);
        }
        Ok(new as usize)
    })();
    accepted.unwrap_or_else(|code| {
        set_last_error(code);
        INVALID_SOCKET
    })
}

pub unsafe extern "win64" fn recv(socket: usize, buffer: *mut u8, length: i32, flags: i32) -> i32 {
    int_result(unsafe { receive(socket, buffer, length, flags, null_mut(), null_mut()) })
}

pub unsafe extern "win64" fn recvfrom(
    socket: usize,
    buffer: *mut u8,
    length: i32,
    flags: i32,
    from: *mut u8,
    from_length: *mut i32,
) -> i32 {
    int_result(unsafe { receive(socket, buffer, length, flags, from, from_length) })
}

unsafe fn receive(
    socket: usize,
    buffer: *mut u8,
    length: i32,
    flags: i32,
    from: *mut u8,
    from_length: *mut i32,
) -> Result<i32, u32> {
    const MSG_OOB: i32 = 1;
    const MSG_WAITALL: i32 = 8;
    let fd = fd(socket)?;
    if length < 0 || (buffer.is_null() && length > 0) || (!from.is_null() && from_length.is_null())
    {
        return Err(WSAEFAULT);
    }
    let mut mac_flags = flags & (MSG_OOB | sys::MSG_PEEK);
    if flags & MSG_WAITALL != 0 {
        mac_flags |= sys::MSG_WAITALL;
    }
    let mut address = MacAddress::empty();
    let mut part = sys::iovec {
        base: buffer.cast(),
        len: length as usize,
    };
    let mut message = sys::msghdr {
        name: address.pointer_mut(),
        namelen: 128,
        iov: &mut part,
        iovlen: 1,
        control: null_mut(),
        controllen: 0,
        flags: 0,
    };
    let received = unsafe { sys::recvmsg(fd, &mut message, mac_flags) };
    rearm(
        fd,
        if flags & MSG_OOB != 0 {
            FD_OOB
        } else {
            FD_READ
        },
    );
    if received < 0 {
        let error = errno();
        // A blocking socket only stops early when its timeout runs out.
        if error == sys::EAGAIN && is_blocking(fd) {
            return Err(WSAETIMEDOUT);
        }
        return Err(socket_error(error));
    }
    // Connected sockets leave out where it came from.
    if message.namelen > 0 {
        address.len = message.namelen;
        unsafe { put_address(&address, from, from_length) }?;
    }
    // Windows fills the buffer with the start of a datagram that's too big,
    // and says so.
    if message.flags & sys::MSG_TRUNC != 0 && socket_type(fd) == sys::SOCK_DGRAM {
        return Err(WSAEMSGSIZE);
    }
    Ok(received as i32)
}

pub unsafe extern "win64" fn send(
    socket: usize,
    buffer: *const u8,
    length: i32,
    flags: i32,
) -> i32 {
    int_result(unsafe { transmit(socket, buffer, length, flags, null(), 0) })
}

pub unsafe extern "win64" fn sendto(
    socket: usize,
    buffer: *const u8,
    length: i32,
    flags: i32,
    to: *const u8,
    to_length: i32,
) -> i32 {
    int_result(unsafe { transmit(socket, buffer, length, flags, to, to_length) })
}

unsafe fn transmit(
    socket: usize,
    buffer: *const u8,
    length: i32,
    flags: i32,
    to: *const u8,
    to_length: i32,
) -> Result<i32, u32> {
    // MSG_OOB and MSG_DONTROUTE are the same on macOS.
    let mac_flags = flags & 0x5;
    let fd = fd(socket)?;
    if length < 0 || (buffer.is_null() && length > 0) {
        return Err(WSAEFAULT);
    }
    // Windows ignores the address for connected sockets.
    let sent = if to.is_null() || socket_type(fd) == sys::SOCK_STREAM {
        unsafe { sys::send(fd, buffer.cast(), length as usize, mac_flags) }
    } else {
        let address = unsafe { MacAddress::from_windows(to, to_length) }?;
        unsafe {
            sys::sendto(
                fd,
                buffer.cast(),
                length as usize,
                mac_flags,
                address.pointer(),
                address.len,
            )
        }
    };
    if sent < 0 {
        let error = errno();
        if error == sys::EAGAIN {
            rearm(fd, FD_WRITE);
            return Err(if is_blocking(fd) {
                WSAETIMEDOUT
            } else {
                WSAEWOULDBLOCK
            });
        }
        return Err(socket_error(error));
    }
    Ok(sent as i32)
}

pub unsafe extern "win64" fn shutdown(socket: usize, how: i32) -> i32 {
    // SD_RECEIVE, SD_SEND and SD_BOTH are macOS's SHUT_ numbers.
    int_result(fd(socket).and_then(|fd| check(unsafe { sys::shutdown(fd, how) })))
}

pub unsafe extern "win64" fn closesocket(socket: usize) -> i32 {
    int_result(fd(socket).and_then(|fd| {
        // Taking it out of the set is what makes it this call's to close, so
        // the last WSACleanup, which takes them all, can't close it as well.
        // A socket that isn't the game's may be a file this program opened
        // since, with the same number.
        if !lock(&GAME_SOCKETS).remove(&fd) {
            return Err(WSAENOTSOCK);
        }
        forget(fd);
        check(unsafe { sys::close(fd) })
    }))
}

pub unsafe extern "win64" fn getsockname(socket: usize, address: *mut u8, length: *mut i32) -> i32 {
    int_result(unsafe { name_of(socket, address, length, false) })
}

pub unsafe extern "win64" fn getpeername(socket: usize, address: *mut u8, length: *mut i32) -> i32 {
    int_result(unsafe { name_of(socket, address, length, true) })
}

unsafe fn name_of(socket: usize, out: *mut u8, out_len: *mut i32, peer: bool) -> Result<i32, u32> {
    let fd = fd(socket)?;
    if out.is_null() || out_len.is_null() {
        return Err(WSAEFAULT);
    }
    let mut address = MacAddress::empty();
    let function = if peer {
        sys::getpeername
    } else {
        sys::getsockname
    };
    check(unsafe { function(fd, address.pointer_mut(), &mut address.len) })?;
    // macOS gives an unbound socket port 0, where Windows gives an error.
    if !peer && address.bytes[2..4] == [0, 0] {
        return Err(WSAEINVAL);
    }
    unsafe { put_address(&address, out, out_len) }?;
    Ok(0)
}

pub unsafe extern "win64" fn ioctlsocket(socket: usize, command: i32, argument: *mut u32) -> i32 {
    const FIONBIO: u32 = 0x8004_667e;
    const FIONREAD: u32 = 0x4004_667f;
    const SIOCATMARK: u32 = 0x4004_7307;
    int_result((|| unsafe {
        let fd = fd(socket)?;
        if argument.is_null() {
            return Err(WSAEFAULT);
        }
        match command as u32 {
            FIONBIO => {
                let blocking = argument.read_unaligned() == 0;
                // WSAAsyncSelect needs non-blocking sockets.
                if blocking && is_watched(fd) {
                    return Err(WSAEINVAL);
                }
                set_blocking(fd, blocking)?;
            }
            FIONREAD => {
                let mut waiting: c_int = 0;
                check(sys::ioctl(fd, sys::FIONREAD, &mut waiting))?;
                argument.write_unaligned(waiting as u32);
            }
            // TRUE: there's no urgent data waiting.
            SIOCATMARK => argument.write_unaligned(1),
            _ => return Err(WSAEINVAL),
        }
        Ok(0)
    })())
}

// fd_set on 64-bit Windows: a count, then that many 8-byte SOCKETs after 4
// bytes of padding.
unsafe fn read_set(set: *const u8) -> Vec<usize> {
    if set.is_null() {
        return Vec::new();
    }
    unsafe {
        let count = set.cast::<u32>().read_unaligned() as usize;
        (0..count)
            .map(|index| set.add(8 + 8 * index).cast::<usize>().read_unaligned())
            .collect()
    }
}

unsafe fn write_set(set: *mut u8, sockets: &[usize]) {
    if set.is_null() {
        return;
    }
    unsafe {
        set.cast::<u32>().write_unaligned(sockets.len() as u32);
        for (index, &socket) in sockets.iter().enumerate() {
            set.add(8 + 8 * index)
                .cast::<usize>()
                .write_unaligned(socket);
        }
    }
}

pub unsafe extern "win64" fn __WSAFDIsSet(socket: usize, set: *const u8) -> i32 {
    i32::from(unsafe { read_set(set) }.contains(&socket))
}

pub unsafe extern "win64" fn select(
    _count: i32,
    read: *mut u8,
    write: *mut u8,
    except: *mut u8,
    timeout: *const i32,
) -> i32 {
    int_result(unsafe { select_sockets([read, write, except], timeout) })
}

unsafe fn select_sockets(sets: [*mut u8; 3], timeout: *const i32) -> Result<i32, u32> {
    let wanted = sets.map(|set| unsafe { read_set(set) });
    // Windows can't wait with no sockets.
    if wanted.iter().all(Vec::is_empty) {
        return Err(WSAEINVAL);
    }
    for set in &wanted {
        for &socket in set {
            fd(socket)?;
        }
    }
    // TIMEVAL on Windows is two 32-bit numbers.
    let end = if timeout.is_null() {
        None
    } else {
        let (seconds, micros) =
            unsafe { (timeout.read_unaligned(), timeout.add(1).read_unaligned()) };
        if seconds < 0 || micros < 0 {
            return Err(WSAEINVAL);
        }
        let wait = Duration::from_secs(seconds as u64) + Duration::from_micros(micros as u64);
        Some(Instant::now() + wait)
    };
    loop {
        let (ready, woke) = select_once(&wanted, end)?;
        let count = ready.iter().map(Vec::len).sum::<usize>();
        let timed_out = end.is_some_and(|end| Instant::now() >= end);
        if count > 0 || timed_out {
            for (set, ready) in sets.iter().zip(&ready) {
                unsafe { write_set(*set, ready) };
            }
            return Ok(count as i32);
        }
        // Something changed that the game didn't ask about, such as a
        // connection finishing for a socket only in the exception set.
        // Windows waits on, so this does too.
        if woke {
            let left = end.map_or(Duration::MAX, |end| {
                end.saturating_duration_since(Instant::now())
            });
            std::thread::sleep(left.min(Duration::from_millis(10)));
        }
    }
}

/// Waits once, until `end`, for the sockets in the read, write and exception
/// sets. Returns those that are ready, and whether poll saw anything.
fn select_once(
    wanted: &[Vec<usize>; 3],
    end: Option<Instant>,
) -> Result<([Vec<usize>; 3], bool), u32> {
    let mut fds: Vec<sys::pollfd> = Vec::new();
    let mut index: BTreeMap<usize, usize> = BTreeMap::new();
    for (which, set) in wanted.iter().enumerate() {
        for &socket in set {
            let fd = fd(socket)?;
            let at = *index.entry(socket).or_insert_with(|| {
                fds.push(sys::pollfd {
                    fd,
                    events: 0,
                    revents: 0,
                });
                fds.len() - 1
            });
            fds[at].events |= match which {
                0 => sys::POLLIN,
                1 => sys::POLLOUT,
                // A failed connection counts as an exception.
                _ if connecting(fd) => sys::POLLPRI | sys::POLLOUT,
                _ => sys::POLLPRI,
            };
        }
    }
    let woke = loop {
        let wait = match end {
            None => -1,
            Some(end) => {
                let left = end.saturating_duration_since(Instant::now());
                left.as_micros().div_ceil(1000).min(i32::MAX as u128) as c_int
            }
        };
        let count = unsafe { sys::poll(fds.as_mut_ptr(), fds.len() as u32, wait) };
        if count >= 0 {
            break count > 0;
        }
        if errno() != sys::EINTR {
            return Err(last_socket_error());
        }
    };
    let mut failed = BTreeMap::new();
    let mut ready: [Vec<usize>; 3] = Default::default();
    for (which, set) in wanted.iter().enumerate() {
        for &socket in set {
            let result = &fds[index[&socket]];
            if result.revents & sys::POLLNVAL != 0 {
                return Err(WSAENOTSOCK);
            }
            let failed = *failed
                .entry(socket)
                .or_insert_with(|| connection_failed(result.fd, result.revents));
            let set = match which {
                0 => result.revents & (sys::POLLIN | sys::POLLHUP | sys::POLLERR) != 0,
                1 => result.revents & sys::POLLOUT != 0 && !failed,
                _ => result.revents & sys::POLLPRI != 0 || failed,
            };
            if set && !ready[which].contains(&socket) {
                ready[which].push(socket);
            }
        }
    }
    Ok((ready, woke))
}

/// Whether a socket that was connecting has failed to connect. One that has
/// connected stops counting as connecting.
fn connection_failed(fd: c_int, revents: i16) -> bool {
    if !connecting(fd) || revents & (sys::POLLOUT | sys::POLLERR | sys::POLLHUP) == 0 {
        return false;
    }
    let mut peer = MacAddress::empty();
    if unsafe { sys::getpeername(fd, peer.pointer_mut(), &mut peer.len) } == 0 {
        finished_connecting(fd);
        return false;
    }
    // Leaves the error for getsockopt(SO_ERROR), which the game checks next.
    true
}

const WIN_SOL_SOCKET: i32 = 0xffff;
const WIN_SO_DEBUG: i32 = 0x1;
const WIN_SO_ACCEPTCONN: i32 = 0x2;
const WIN_SO_REUSEADDR: i32 = 0x4;
const WIN_SO_KEEPALIVE: i32 = 0x8;
const WIN_SO_DONTROUTE: i32 = 0x10;
const WIN_SO_BROADCAST: i32 = 0x20;
const WIN_SO_USELOOPBACK: i32 = 0x40;
const WIN_SO_LINGER: i32 = 0x80;
const WIN_SO_OOBINLINE: i32 = 0x100;
const WIN_SO_DONTLINGER: i32 = !WIN_SO_LINGER;
const WIN_SO_EXCLUSIVEADDRUSE: i32 = !WIN_SO_REUSEADDR;
const WIN_SO_SNDBUF: i32 = 0x1001;
const WIN_SO_RCVLOWAT: i32 = 0x1004;
const WIN_SO_SNDTIMEO: i32 = 0x1005;
const WIN_SO_RCVTIMEO: i32 = 0x1006;
const WIN_SO_ERROR: i32 = 0x1007;
const WIN_SO_TYPE: i32 = 0x1008;
const WIN_SO_MAX_MSG_SIZE: i32 = 0x2003;
const WIN_SO_CONDITIONAL_ACCEPT: i32 = 0x3002;
const WIN_SO_UPDATE_ACCEPT_CONTEXT: i32 = 0x700b;
const WIN_SO_UPDATE_CONNECT_CONTEXT: i32 = 0x7010;
const WIN_IPPROTO_IP: i32 = 0;
const WIN_IPPROTO_TCP: i32 = 6;
const WIN_IPPROTO_UDP: i32 = 17;
const WIN_IPPROTO_IPV6: i32 = 41;
const WIN_TCP_NODELAY: i32 = 1;
const WIN_TCP_KEEPALIVE: i32 = 3;
const WIN_TCP_KEEPCNT: i32 = 16;
const WIN_TCP_KEEPINTVL: i32 = 17;
// IPPROTO_IP options. macOS numbers these the same, except IP_DONTFRAGMENT.
const WIN_IP_HDRINCL: i32 = 2;
const WIN_IP_TOS: i32 = 3;
const WIN_IP_TTL: i32 = 4;
const WIN_IP_MULTICAST_IF: i32 = 9;
const WIN_IP_MULTICAST_TTL: i32 = 10;
const WIN_IP_MULTICAST_LOOP: i32 = 11;
const WIN_IP_ADD_MEMBERSHIP: i32 = 12;
const WIN_IP_DROP_MEMBERSHIP: i32 = 13;
const WIN_IP_DONTFRAGMENT: i32 = 14;

/// Winsock 1.1 numbered the IPPROTO_IP options differently.
fn ws1_option(level: i32, name: i32) -> i32 {
    if level != WIN_IPPROTO_IP {
        return name;
    }
    match name {
        2 => WIN_IP_MULTICAST_IF,
        3 => WIN_IP_MULTICAST_TTL,
        4 => WIN_IP_MULTICAST_LOOP,
        5 => WIN_IP_ADD_MEMBERSHIP,
        6 => WIN_IP_DROP_MEMBERSHIP,
        7 => WIN_IP_TTL,
        8 => WIN_IP_TOS,
        9 => WIN_IP_DONTFRAGMENT,
        _ => name,
    }
}

pub unsafe extern "win64" fn setsockopt(
    socket: usize,
    level: i32,
    name: i32,
    value: *const u8,
    length: i32,
) -> i32 {
    int_result(unsafe { set_option(socket, level, name, value, length) }.map(|()| 0))
}

pub unsafe extern "win64" fn ws1_setsockopt(
    socket: usize,
    level: i32,
    name: i32,
    value: *const u8,
    length: i32,
) -> i32 {
    unsafe { setsockopt(socket, level, ws1_option(level, name), value, length) }
}

pub unsafe extern "win64" fn getsockopt(
    socket: usize,
    level: i32,
    name: i32,
    value: *mut u8,
    length: *mut i32,
) -> i32 {
    int_result(unsafe { get_option(socket, level, name, value, length) }.map(|()| 0))
}

pub unsafe extern "win64" fn ws1_getsockopt(
    socket: usize,
    level: i32,
    name: i32,
    value: *mut u8,
    length: *mut i32,
) -> i32 {
    unsafe { getsockopt(socket, level, ws1_option(level, name), value, length) }
}

unsafe fn set_option(
    socket: usize,
    level: i32,
    name: i32,
    value: *const u8,
    length: i32,
) -> Result<(), u32> {
    let fd = fd(socket)?;
    if length < 0 || (value.is_null() && length > 0) {
        return Err(WSAEFAULT);
    }
    let bytes = match value.is_null() {
        true => &[][..],
        false => unsafe { slice::from_raw_parts(value, length as usize) },
    };
    // Windows takes BOOLs and DWORDs, and some programs pass one byte.
    let int = || match bytes.len() {
        0 => Err(WSAEFAULT),
        1..=3 => Ok(c_int::from(bytes[0])),
        _ => Ok(c_int::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ])),
    };
    let flag = || int().map(|value| c_int::from(value != 0));
    let set = |level: c_int, name: c_int, data: &[u8]| {
        check(unsafe { sys::setsockopt(fd, level, name, data.as_ptr().cast(), data.len() as u32) })
            .map(drop)
    };
    let set_int = |level, name, value: c_int| set(level, name, &value.to_ne_bytes());
    match (level, name) {
        // Windows counts milliseconds.
        (WIN_SOL_SOCKET, WIN_SO_RCVTIMEO | WIN_SO_SNDTIMEO) => {
            let ms = int()? as u32;
            let time = sys::timeval {
                sec: i64::from(ms / 1000),
                usec: (ms % 1000 * 1000) as i32,
            };
            set(sys::SOL_SOCKET, name, bytes_of(&time))
        }
        // Windows' struct linger is two 16-bit numbers.
        (WIN_SOL_SOCKET, WIN_SO_LINGER) => {
            if bytes.len() < 4 {
                return Err(WSAEFAULT);
            }
            let linger = sys::linger {
                onoff: c_int::from(u16::from_le_bytes([bytes[0], bytes[1]]) != 0),
                seconds: c_int::from(u16::from_le_bytes([bytes[2], bytes[3]])),
            };
            set(sys::SOL_SOCKET, sys::SO_LINGER_SEC, bytes_of(&linger))
        }
        (WIN_SOL_SOCKET, WIN_SO_DONTLINGER) => match flag()? {
            0 => Ok(()),
            _ => set(
                sys::SOL_SOCKET,
                sys::SO_LINGER_SEC,
                bytes_of(&sys::linger::default()),
            ),
        },
        // Windows' SO_REUSEADDR also lets two sockets share a port, which is
        // SO_REUSEPORT on macOS.
        (WIN_SOL_SOCKET, WIN_SO_REUSEADDR) => {
            let on = flag()?;
            set_int(sys::SOL_SOCKET, sys::SO_REUSEADDR, on)?;
            set_int(sys::SOL_SOCKET, sys::SO_REUSEPORT, on)
        }
        (
            WIN_SOL_SOCKET,
            WIN_SO_DEBUG | WIN_SO_KEEPALIVE | WIN_SO_DONTROUTE | WIN_SO_BROADCAST
            | WIN_SO_USELOOPBACK | WIN_SO_OOBINLINE,
        ) => set_int(sys::SOL_SOCKET, name, flag()?),
        // Buffer sizes. Windows takes any size, even 0, so this does too.
        (WIN_SOL_SOCKET, WIN_SO_SNDBUF..=WIN_SO_RCVLOWAT) => {
            let _ = set_int(sys::SOL_SOCKET, name, int()?.max(1));
            Ok(())
        }
        // Nothing to do on macOS.
        (
            WIN_SOL_SOCKET,
            WIN_SO_EXCLUSIVEADDRUSE
            | WIN_SO_CONDITIONAL_ACCEPT
            | WIN_SO_UPDATE_ACCEPT_CONTEXT
            | WIN_SO_UPDATE_CONNECT_CONTEXT,
        ) => Ok(()),
        (WIN_SOL_SOCKET, _) => Err(WSAENOPROTOOPT),
        (WIN_IPPROTO_TCP, WIN_TCP_NODELAY) => set_int(sys::IPPROTO_TCP, name, flag()?),
        (WIN_IPPROTO_TCP, WIN_TCP_KEEPALIVE) => {
            set_int(sys::IPPROTO_TCP, sys::TCP_KEEPALIVE, int()?)
        }
        (WIN_IPPROTO_TCP, WIN_TCP_KEEPCNT) => set_int(sys::IPPROTO_TCP, sys::TCP_KEEPCNT, int()?),
        (WIN_IPPROTO_TCP, WIN_TCP_KEEPINTVL) => {
            set_int(sys::IPPROTO_TCP, sys::TCP_KEEPINTVL, int()?)
        }
        (WIN_IPPROTO_TCP, _) => Err(WSAENOPROTOOPT),
        (WIN_IPPROTO_IP, WIN_IP_HDRINCL | WIN_IP_TOS | WIN_IP_TTL) => {
            set_int(sys::IPPROTO_IP, name, int()?)
        }
        // These take addresses, laid out the same on both.
        (WIN_IPPROTO_IP, WIN_IP_MULTICAST_IF | WIN_IP_ADD_MEMBERSHIP | WIN_IP_DROP_MEMBERSHIP) => {
            set(sys::IPPROTO_IP, name, bytes)
        }
        // macOS takes one byte for these.
        (WIN_IPPROTO_IP, WIN_IP_MULTICAST_TTL | WIN_IP_MULTICAST_LOOP) => {
            set(sys::IPPROTO_IP, name, &[int()? as u8])
        }
        (WIN_IPPROTO_IP, WIN_IP_DONTFRAGMENT) => {
            set_int(sys::IPPROTO_IP, sys::IP_DONTFRAG, flag()?)
        }
        (WIN_IPPROTO_IP, _) => Err(WSAENOPROTOOPT),
        // IPv6 options are numbered and laid out the same.
        (WIN_IPPROTO_IPV6, _) => set(sys::IPPROTO_IPV6, name, bytes),
        // UDP_NOCHECKSUM and the like.
        (WIN_IPPROTO_UDP, _) => Ok(()),
        _ => Err(WSAEINVAL),
    }
}

unsafe fn get_option(
    socket: usize,
    level: i32,
    name: i32,
    value: *mut u8,
    length: *mut i32,
) -> Result<(), u32> {
    let fd = fd(socket)?;
    if value.is_null() || length.is_null() {
        return Err(WSAEFAULT);
    }
    let room = unsafe { length.read_unaligned() };
    let get = |level: c_int, name: c_int, out: &mut [u8]| {
        let mut size = out.len() as u32;
        check(unsafe { sys::getsockopt(fd, level, name, out.as_mut_ptr().cast(), &mut size) })?;
        Ok::<usize, u32>(size as usize)
    };
    let int = |level, name| unsafe { get_int(fd, level, name) };
    let dword = |value: u32| value.to_le_bytes().to_vec();
    let flag = |level, name| int(level, name).map(|value| dword(u32::from(value != 0)));
    let linger = || {
        let mut linger = sys::linger::default();
        get(
            sys::SOL_SOCKET,
            sys::SO_LINGER_SEC,
            bytes_of_mut(&mut linger),
        )
        .map(|_| linger)
    };
    let result: Vec<u8> = match (level, name) {
        (WIN_SOL_SOCKET, WIN_SO_RCVTIMEO | WIN_SO_SNDTIMEO) => {
            let mut time = sys::timeval::default();
            get(sys::SOL_SOCKET, name, bytes_of_mut(&mut time))?;
            let ms = time.sec as u64 * 1000 + time.usec as u64 / 1000;
            dword(ms.min(u64::from(u32::MAX)) as u32)
        }
        (WIN_SOL_SOCKET, WIN_SO_LINGER) => {
            let linger = linger()?;
            let mut bytes = (linger.onoff as u16).to_le_bytes().to_vec();
            bytes.extend((linger.seconds as u16).to_le_bytes());
            bytes
        }
        (WIN_SOL_SOCKET, WIN_SO_DONTLINGER) => dword(u32::from(linger()?.onoff == 0)),
        (WIN_SOL_SOCKET, WIN_SO_ERROR) => match int(sys::SOL_SOCKET, sys::SO_ERROR)? {
            0 => dword(0),
            error => dword(socket_error(error)),
        },
        (WIN_SOL_SOCKET, WIN_SO_ACCEPTCONN | WIN_SO_TYPE | WIN_SO_SNDBUF..=WIN_SO_RCVLOWAT) => {
            dword(int(sys::SOL_SOCKET, name)? as u32)
        }
        (
            WIN_SOL_SOCKET,
            WIN_SO_DEBUG | WIN_SO_REUSEADDR | WIN_SO_KEEPALIVE | WIN_SO_DONTROUTE
            | WIN_SO_BROADCAST | WIN_SO_USELOOPBACK | WIN_SO_OOBINLINE,
        ) => flag(sys::SOL_SOCKET, name)?,
        (WIN_SOL_SOCKET, WIN_SO_EXCLUSIVEADDRUSE) => dword(0),
        // The biggest UDP datagram.
        (WIN_SOL_SOCKET, WIN_SO_MAX_MSG_SIZE) if socket_type(fd) == sys::SOCK_DGRAM => dword(65507),
        (WIN_SOL_SOCKET, _) => return Err(WSAENOPROTOOPT),
        (WIN_IPPROTO_TCP, WIN_TCP_NODELAY) => flag(sys::IPPROTO_TCP, name)?,
        (WIN_IPPROTO_TCP, WIN_TCP_KEEPALIVE) => {
            dword(int(sys::IPPROTO_TCP, sys::TCP_KEEPALIVE)? as u32)
        }
        (WIN_IPPROTO_TCP, WIN_TCP_KEEPCNT) => {
            dword(int(sys::IPPROTO_TCP, sys::TCP_KEEPCNT)? as u32)
        }
        (WIN_IPPROTO_TCP, WIN_TCP_KEEPINTVL) => {
            dword(int(sys::IPPROTO_TCP, sys::TCP_KEEPINTVL)? as u32)
        }
        (WIN_IPPROTO_TCP, _) => return Err(WSAENOPROTOOPT),
        (WIN_IPPROTO_IP, WIN_IP_HDRINCL | WIN_IP_TOS | WIN_IP_TTL) => {
            dword(int(sys::IPPROTO_IP, name)? as u32)
        }
        (WIN_IPPROTO_IP, WIN_IP_MULTICAST_IF) => {
            let mut address = [0; 4];
            get(sys::IPPROTO_IP, name, &mut address)?;
            address.to_vec()
        }
        (WIN_IPPROTO_IP, WIN_IP_MULTICAST_TTL | WIN_IP_MULTICAST_LOOP) => {
            let mut bytes = [0; 4];
            let size = get(sys::IPPROTO_IP, name, &mut bytes)?;
            match size {
                1 => dword(u32::from(bytes[0])),
                _ => dword(u32::from_ne_bytes(bytes)),
            }
        }
        (WIN_IPPROTO_IP, WIN_IP_DONTFRAGMENT) => flag(sys::IPPROTO_IP, sys::IP_DONTFRAG)?,
        (WIN_IPPROTO_IP, _) => return Err(WSAENOPROTOOPT),
        (WIN_IPPROTO_IPV6, _) => {
            let mut bytes = vec![0; room.max(0) as usize];
            let size = get(sys::IPPROTO_IPV6, name, &mut bytes)?;
            bytes.truncate(size);
            bytes
        }
        _ => return Err(WSAEINVAL),
    };
    if (room as usize) < result.len() || room < 0 {
        return Err(WSAEFAULT);
    }
    unsafe {
        ptr::copy_nonoverlapping(result.as_ptr(), value, result.len());
        length.write_unaligned(result.len() as i32);
    }
    Ok(())
}

pub unsafe extern "win64" fn htonl(value: u32) -> u32 {
    value.to_be()
}

pub unsafe extern "win64" fn htons(value: u16) -> u16 {
    value.to_be()
}

pub unsafe extern "win64" fn ntohl(value: u32) -> u32 {
    u32::from_be(value)
}

pub unsafe extern "win64" fn ntohs(value: u16) -> u16 {
    u16::from_be(value)
}

/// INADDR_NONE if it isn't an address.
pub unsafe extern "win64" fn inet_addr(text: *const c_char) -> u32 {
    match text.is_null() {
        true => u32::MAX,
        false => unsafe { sys::inet_addr(text) },
    }
}

/// `address` is an in_addr, which Windows passes in a register.
pub unsafe extern "win64" fn inet_ntoa(address: u32) -> *const c_char {
    let [a, b, c, d] = address.to_le_bytes();
    let text = format!("{a}.{b}.{c}.{d}\0");
    per_thread(&TEXT_RESULT, |buffer, room| {
        if room < text.len() {
            return Err(text.len());
        }
        unsafe { ptr::copy_nonoverlapping(text.as_ptr(), buffer, text.len()) };
        Ok(text.len())
    })
    .cast()
}

fn mac_family(family: i32) -> Option<c_int> {
    match family as u16 {
        WIN_AF_INET => Some(sys::AF_INET),
        WIN_AF_INET6 => Some(sys::AF_INET6),
        _ => None,
    }
}

pub unsafe extern "win64" fn inet_pton(
    family: i32,
    text: *const c_char,
    address: *mut c_void,
) -> i32 {
    let Some(family) = mac_family(family) else {
        set_last_error(WSAEAFNOSUPPORT);
        return -1;
    };
    if text.is_null() || address.is_null() {
        set_last_error(WSAEFAULT);
        return -1;
    }
    unsafe { sys::inet_pton(family, text, address) }
}

pub unsafe extern "win64" fn inet_ntop(
    family: i32,
    address: *const u8,
    buffer: *mut c_char,
    size: usize,
) -> *const c_char {
    if address.is_null() || buffer.is_null() {
        set_last_error(WSAEFAULT);
        return null();
    }
    let text = unsafe {
        match family as u16 {
            WIN_AF_INET => {
                std::net::Ipv4Addr::from(address.cast::<[u8; 4]>().read_unaligned()).to_string()
            }
            WIN_AF_INET6 => {
                std::net::Ipv6Addr::from(address.cast::<[u8; 16]>().read_unaligned()).to_string()
            }
            _ => {
                set_last_error(WSAEAFNOSUPPORT);
                return null();
            }
        }
    };
    if text.len() >= size {
        set_last_error(ERROR_INVALID_PARAMETER);
        return null();
    }
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr(), buffer.cast(), text.len());
        *buffer.add(text.len()) = 0;
    }
    buffer
}

/// A host's name and addresses, for a hostent.
struct Host {
    name: String,
    /// AF_INET or AF_INET6, as Windows numbers them.
    family: u16,
    addresses: Vec<Vec<u8>>,
}

/// hostent on 64-bit Windows.
#[repr(C)]
pub struct HostEnt {
    pub name: *mut c_char,
    pub aliases: *mut *mut c_char,
    pub family: i16,
    pub length: i16,
    pub addresses: *mut *mut u8,
}

/// servent on 64-bit Windows, which puts the port last.
#[repr(C)]
pub struct ServEnt {
    pub name: *mut c_char,
    pub aliases: *mut *mut c_char,
    pub protocol: *mut c_char,
    pub port: i16,
}

/// Lays out a hostent and everything it points to in a buffer, as Windows
/// does. Returns the size used, or the size needed.
unsafe fn pack_host(host: &Host, buffer: *mut u8, room: usize) -> Result<usize, usize> {
    let address_size = if host.family == WIN_AF_INET { 4 } else { 16 };
    let aliases = size_of::<HostEnt>();
    let list = aliases + 8;
    let data = list + (host.addresses.len() + 1) * 8;
    let name = data + host.addresses.len() * address_size;
    let needed = name + host.name.len() + 1;
    if needed > room {
        return Err(needed);
    }
    unsafe {
        let at = |offset: usize| buffer.add(offset);
        at(aliases).cast::<usize>().write_unaligned(0);
        for (index, address) in host.addresses.iter().enumerate() {
            let place = at(data + index * address_size);
            ptr::copy_nonoverlapping(address.as_ptr(), place, address_size.min(address.len()));
            at(list + index * 8)
                .cast::<*mut u8>()
                .write_unaligned(place);
        }
        at(list + host.addresses.len() * 8)
            .cast::<usize>()
            .write_unaligned(0);
        ptr::copy_nonoverlapping(host.name.as_ptr(), at(name), host.name.len());
        *at(name + host.name.len()) = 0;
        buffer.cast::<HostEnt>().write_unaligned(HostEnt {
            name: at(name).cast(),
            aliases: at(aliases).cast(),
            family: host.family as i16,
            length: address_size as i16,
            addresses: at(list).cast(),
        });
    }
    Ok(needed)
}

/// The Winsock error for a getaddrinfo error.
fn lookup_error(error: c_int) -> u32 {
    match error {
        2 => WSATRY_AGAIN,
        3 => WSAEINVAL,
        5 => WSAEAFNOSUPPORT,
        6 => WSA_NOT_ENOUGH_MEMORY,
        7 => WSANO_DATA,
        8 => WSAHOST_NOT_FOUND,
        9 => WSATYPE_NOT_FOUND,
        10 => WSAESOCKTNOSUPPORT,
        sys::EAI_SYSTEM => last_socket_error(),
        // EAI_OVERFLOW: a buffer was too small.
        14 => WSAEFAULT,
        _ => WSANO_RECOVERY,
    }
}

/// Looks up a host's IPv4 addresses, as gethostbyname does.
fn look_up_host(name: &str) -> Result<Host, u32> {
    let text = CString::new(name).map_err(|_| WSAHOST_NOT_FOUND)?;
    let hints = sys::addrinfo {
        flags: sys::AI_CANONNAME,
        family: sys::AF_INET,
        socktype: sys::SOCK_STREAM,
        protocol: 0,
        addrlen: 0,
        canonname: null_mut(),
        addr: null(),
        next: null_mut(),
    };
    let mut list = null_mut();
    let error = unsafe { sys::getaddrinfo(text.as_ptr(), null(), &hints, &mut list) };
    if error != 0 {
        return Err(lookup_error(error));
    }
    let mut host = Host {
        name: name.to_string(),
        family: WIN_AF_INET,
        addresses: Vec::new(),
    };
    let mut entry = list;
    while let Some(info) = unsafe { entry.as_ref() } {
        if !info.canonname.is_null() && entry == list {
            host.name = unsafe { CStr::from_ptr(info.canonname) }
                .to_string_lossy()
                .into_owned();
        }
        if info.family == sys::AF_INET && !info.addr.is_null() {
            let address = unsafe { slice::from_raw_parts(info.addr.add(4), 4) }.to_vec();
            if !host.addresses.contains(&address) {
                host.addresses.push(address);
            }
        }
        entry = info.next;
    }
    unsafe { sys::freeaddrinfo(list) };
    if host.addresses.is_empty() {
        return Err(WSANO_DATA);
    }
    Ok(host)
}

fn local_host_name() -> String {
    let mut name = [0u8; 256];
    unsafe { sys::gethostname(name.as_mut_ptr().cast(), name.len() - 1) };
    let end = name.iter().position(|&byte| byte == 0).unwrap_or(0);
    ansi_text(&name[..end])
}

fn host_result(host: Result<Host, u32>) -> *mut HostEnt {
    match host {
        Ok(host) => per_thread(&HOST_RESULT, |buffer, room| unsafe {
            pack_host(&host, buffer, room)
        })
        .cast(),
        Err(code) => {
            set_last_error(code);
            null_mut()
        }
    }
}

pub unsafe extern "win64" fn gethostbyname(name: *const c_char) -> *mut HostEnt {
    let name = unsafe { ansi(name) }.unwrap_or_else(local_host_name);
    host_result(look_up_host(&name))
}

pub unsafe extern "win64" fn gethostbyaddr(
    address: *const u8,
    length: i32,
    family: i32,
) -> *mut HostEnt {
    host_result((|| {
        let size = match family as u16 {
            WIN_AF_INET => 4,
            WIN_AF_INET6 => 16,
            _ => return Err(WSAEAFNOSUPPORT),
        };
        if address.is_null() || length < size {
            return Err(WSAEFAULT);
        }
        let bytes = unsafe { slice::from_raw_parts(address, size as usize) }.to_vec();
        let mut windows = vec![0u8; if size == 4 { 16 } else { 28 }];
        windows[0] = family as u8;
        windows[if size == 4 { 4 } else { 8 }..][..bytes.len()].copy_from_slice(&bytes);
        let mac = unsafe { MacAddress::from_windows(windows.as_ptr(), windows.len() as i32) }?;
        let mut name = [0u8; 1025];
        let error = unsafe {
            sys::getnameinfo(
                mac.pointer(),
                mac.len,
                name.as_mut_ptr().cast(),
                name.len() as u32,
                null_mut(),
                0,
                sys::NI_NAMEREQD,
            )
        };
        if error != 0 {
            return Err(lookup_error(error));
        }
        let end = name.iter().position(|&byte| byte == 0).unwrap_or(0);
        Ok(Host {
            name: ansi_text(&name[..end]),
            family: family as u16,
            addresses: vec![bytes],
        })
    })())
}

pub unsafe extern "win64" fn gethostname(name: *mut c_char, length: i32) -> i32 {
    let host = local_host_name();
    if name.is_null() || length <= host.len() as i32 {
        return int_result(Err(WSAEFAULT));
    }
    unsafe {
        ptr::copy_nonoverlapping(host.as_ptr(), name.cast(), host.len());
        *name.add(host.len()) = 0;
    }
    0
}

/// macOS's getservbyname and getservbyport share one result, so one thread
/// uses them at a time.
static SERVICES: Mutex<()> = Mutex::new(());

unsafe fn service_result(entry: *mut sys::servent) -> *mut ServEnt {
    let Some(entry) = (unsafe { entry.as_ref() }) else {
        set_last_error(WSANO_DATA);
        return null_mut();
    };
    let text = |pointer: *const c_char| unsafe { CStr::from_ptr(pointer) }.to_bytes().to_vec();
    let name = text(entry.name);
    let protocol = if entry.proto.is_null() {
        Vec::new()
    } else {
        text(entry.proto)
    };
    let mut aliases = Vec::new();
    // macOS doesn't always align the list.
    let mut alias = entry.aliases;
    while !alias.is_null() && !unsafe { alias.read_unaligned() }.is_null() {
        aliases.push(text(unsafe { alias.read_unaligned() }));
        alias = unsafe { alias.add(1) };
    }
    // The port is already in network order.
    let port = entry.port as u16 as i16;
    per_thread(&SERVICE_RESULT, |buffer, room| unsafe {
        let list = size_of::<ServEnt>();
        let mut place = list + (aliases.len() + 1) * 8;
        let needed = place
            + name.len()
            + protocol.len()
            + 2
            + aliases.iter().map(|alias| alias.len() + 1).sum::<usize>();
        if needed > room {
            return Err(needed);
        }
        let mut put = |text: &[u8]| {
            let at = buffer.add(place);
            ptr::copy_nonoverlapping(text.as_ptr(), at, text.len());
            *at.add(text.len()) = 0;
            place += text.len() + 1;
            at.cast::<c_char>()
        };
        let name = put(&name);
        let protocol = put(&protocol);
        for (index, alias) in aliases.iter().enumerate() {
            let alias = put(alias);
            buffer
                .add(list + index * 8)
                .cast::<*mut c_char>()
                .write_unaligned(alias);
        }
        buffer
            .add(list + aliases.len() * 8)
            .cast::<usize>()
            .write_unaligned(0);
        buffer.cast::<ServEnt>().write_unaligned(ServEnt {
            name,
            aliases: buffer.add(list).cast(),
            protocol,
            port,
        });
        Ok(needed)
    })
    .cast()
}

pub unsafe extern "win64" fn getservbyname(
    name: *const c_char,
    protocol: *const c_char,
) -> *mut ServEnt {
    if name.is_null() {
        set_last_error(WSAEFAULT);
        return null_mut();
    }
    let _only = lock(&SERVICES);
    unsafe { service_result(sys::getservbyname(name, protocol)) }
}

/// `port` is in network order.
pub unsafe extern "win64" fn getservbyport(port: i32, protocol: *const c_char) -> *mut ServEnt {
    let _only = lock(&SERVICES);
    unsafe { service_result(sys::getservbyport(port, protocol)) }
}

/// ADDRINFOA on 64-bit Windows.
#[repr(C)]
pub struct AddrInfo {
    pub flags: i32,
    pub family: i32,
    pub socktype: i32,
    pub protocol: i32,
    pub addrlen: usize,
    pub canonname: *mut c_char,
    pub addr: *mut u8,
    pub next: *mut AddrInfo,
}

/// One ADDRINFOA from getaddrinfo, with what it points to.
#[repr(C)]
struct AddrInfoNode {
    info: AddrInfo,
    address: [u8; 28],
    canonname: Option<CString>,
}

pub unsafe extern "win64" fn getaddrinfo(
    node: *const c_char,
    service: *const c_char,
    hints: *const AddrInfo,
    result: *mut *mut AddrInfo,
) -> i32 {
    match unsafe { get_addresses(node, service, hints, result) } {
        Ok(()) => 0,
        Err(code) => {
            set_last_error(code);
            code as i32
        }
    }
}

unsafe fn get_addresses(
    node: *const c_char,
    service: *const c_char,
    hints: *const AddrInfo,
    result: *mut *mut AddrInfo,
) -> Result<(), u32> {
    // AI_PASSIVE, AI_CANONNAME, AI_NUMERICHOST, AI_ALL, AI_ADDRCONFIG and
    // AI_V4MAPPED are the same. AI_NUMERICSERV isn't.
    const SHARED_FLAGS: i32 = 0x1 | 0x2 | 0x4 | 0x100 | 0x400 | 0x800;
    const WIN_AI_NUMERICSERV: i32 = 0x8;
    if result.is_null() {
        return Err(WSAEINVAL);
    }
    unsafe { result.write(null_mut()) };
    if node.is_null() && service.is_null() {
        return Err(WSAHOST_NOT_FOUND);
    }
    let mut mac_hints = sys::addrinfo {
        flags: 0,
        family: 0,
        socktype: 0,
        protocol: 0,
        addrlen: 0,
        canonname: null_mut(),
        addr: null(),
        next: null_mut(),
    };
    if let Some(hints) = unsafe { hints.as_ref() } {
        mac_hints.family = match hints.family {
            0 => sys::AF_UNSPEC,
            family => mac_family(family).ok_or(WSAEAFNOSUPPORT)?,
        };
        mac_hints.socktype = hints.socktype;
        mac_hints.protocol = hints.protocol;
        mac_hints.flags = hints.flags & SHARED_FLAGS;
        if hints.flags & WIN_AI_NUMERICSERV != 0 {
            mac_hints.flags |= sys::AI_NUMERICSERV;
        }
    }
    // macOS lists each address once for each kind of socket. Windows lists it
    // once, unless asked for a kind.
    let any_kind = mac_hints.socktype == 0 && mac_hints.protocol == 0;
    let mut list = null_mut();
    let error = unsafe { sys::getaddrinfo(node, service, &mac_hints, &mut list) };
    if error != 0 {
        return Err(lookup_error(error));
    }
    let mut nodes: Vec<*mut AddrInfoNode> = Vec::new();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let mut entry = list;
    while let Some(info) = unsafe { entry.as_ref() } {
        entry = info.next;
        if (info.family != sys::AF_INET && info.family != sys::AF_INET6) || info.addr.is_null() {
            continue;
        }
        let mut mac = MacAddress::empty();
        let size = (info.addrlen as usize).min(128);
        mac.bytes[..size].copy_from_slice(unsafe { slice::from_raw_parts(info.addr, size) });
        let windows = mac.windows_bytes();
        if any_kind && seen.contains(&windows) {
            continue;
        }
        seen.push(windows.clone());
        let canonname = match info.canonname.is_null() {
            true => None,
            false => Some(unsafe { CStr::from_ptr(info.canonname) }.to_owned()),
        };
        let mut node = Box::new(AddrInfoNode {
            info: AddrInfo {
                flags: 0,
                family: i32::from(u16::from_le_bytes([windows[0], windows[1]])),
                socktype: if any_kind { 0 } else { info.socktype },
                protocol: if any_kind { 0 } else { info.protocol },
                addrlen: windows.len(),
                canonname: null_mut(),
                addr: null_mut(),
                next: null_mut(),
            },
            address: [0; 28],
            canonname,
        });
        node.address[..windows.len()].copy_from_slice(&windows);
        node.info.addr = node.address.as_mut_ptr();
        if let Some(name) = &node.canonname {
            node.info.canonname = name.as_ptr().cast_mut();
        }
        nodes.push(Box::into_raw(node));
    }
    unsafe { sys::freeaddrinfo(list) };
    if nodes.is_empty() {
        return Err(WSANO_DATA);
    }
    for pair in nodes.windows(2) {
        unsafe { (*pair[0]).info.next = pair[1].cast() };
    }
    unsafe { result.write(nodes[0].cast()) };
    Ok(())
}

pub unsafe extern "win64" fn freeaddrinfo(list: *mut AddrInfo) {
    let mut node = list;
    while !node.is_null() {
        let owned = unsafe { Box::from_raw(node.cast::<AddrInfoNode>()) };
        node = owned.info.next;
    }
}

pub unsafe extern "win64" fn getnameinfo(
    address: *const u8,
    length: i32,
    host: *mut c_char,
    host_length: u32,
    service: *mut c_char,
    service_length: u32,
    flags: i32,
) -> i32 {
    let result = (|| {
        let mac = unsafe { MacAddress::from_windows(address, length) }?;
        // The NI_ flags are the same.
        let error = unsafe {
            sys::getnameinfo(
                mac.pointer(),
                mac.len,
                host,
                if host.is_null() { 0 } else { host_length },
                service,
                if service.is_null() { 0 } else { service_length },
                flags & 0x1f,
            )
        };
        match error {
            0 => Ok(()),
            error => Err(lookup_error(error)),
        }
    })();
    match result {
        Ok(()) => 0,
        Err(code) => {
            set_last_error(code);
            code as i32
        }
    }
}

// ---- WSAAsyncSelect and WSAAsyncGetHostByName ----

const FD_READ: u32 = 0x1;
const FD_WRITE: u32 = 0x2;
const FD_OOB: u32 = 0x4;
const FD_ACCEPT: u32 = 0x8;
const FD_CONNECT: u32 = 0x10;
const FD_CLOSE: u32 = 0x20;

/// What Windows tracks about a socket that macOS doesn't.
#[derive(Default)]
struct SocketState {
    /// A non-blocking connect has started, and not been seen to finish.
    connecting: bool,
    watch: Option<Watch>,
}

/// A WSAAsyncSelect: which window gets which message, for which events.
struct Watch {
    window: usize,
    message: u32,
    events: u32,
    /// The events that can be posted. Windows posts each once, until the game
    /// calls the function that lets it happen again, such as recv.
    armed: u32,
    /// Data is waiting that FD_READ has already been posted for.
    unread: bool,
}

static SOCKETS: Mutex<BTreeMap<c_int, SocketState>> = Mutex::new(BTreeMap::new());

fn started_connecting(fd: c_int) {
    let mut sockets = lock(&SOCKETS);
    let state = sockets.entry(fd).or_default();
    state.connecting = true;
    if let Some(watch) = &mut state.watch {
        watch.armed |= watch.events & FD_CONNECT;
        wake_watcher();
    }
}

fn finished_connecting(fd: c_int) {
    if let Some(state) = lock(&SOCKETS).get_mut(&fd) {
        state.connecting = false;
    }
}

fn connecting(fd: c_int) -> bool {
    lock(&SOCKETS)
        .get(&fd)
        .is_some_and(|state| state.connecting)
}

fn is_watched(fd: c_int) -> bool {
    lock(&SOCKETS)
        .get(&fd)
        .is_some_and(|state| state.watch.is_some())
}

/// Lets WSAAsyncSelect post these events again.
fn rearm(fd: c_int, events: u32) {
    let mut sockets = lock(&SOCKETS);
    if let Some(watch) = sockets.get_mut(&fd).and_then(|state| state.watch.as_mut()) {
        watch.armed |= events & watch.events;
        if events & FD_READ != 0 {
            watch.unread = false;
        }
        wake_watcher();
    }
}

fn forget(fd: c_int) {
    if lock(&SOCKETS)
        .remove(&fd)
        .is_some_and(|state| state.watch.is_some())
    {
        wake_watcher();
    }
}

/// Accepted sockets get the listening socket's WSAAsyncSelect.
fn inherit_watch(listener: c_int, new: c_int) {
    let mut sockets = lock(&SOCKETS);
    let Some(watch) = sockets
        .get(&listener)
        .and_then(|state| state.watch.as_ref())
    else {
        return;
    };
    let watch = Watch {
        window: watch.window,
        message: watch.message,
        events: watch.events,
        armed: watch.events & (FD_READ | FD_WRITE | FD_OOB | FD_CLOSE),
        unread: false,
    };
    sockets.entry(new).or_default().watch = Some(watch);
    wake_watcher();
}

/// Posts a message with user32's PostMessageA, as Windows' Winsock does.
fn post_message(window: usize, message: u32, wparam: usize, lparam: isize) {
    static POST: OnceLock<usize> = OnceLock::new();
    let address = *POST.get_or_init(|| {
        super::exports()
            .iter()
            .find(|export| export.dll == "user32.dll" && export.name == "PostMessageA")
            .map_or(0, |export| export.address)
    });
    if address == 0 {
        log!("net: can't post message {message:#x}, because user32!PostMessageA is missing");
        return;
    }
    // SAFETY: user32 exports PostMessageA with Windows' signature.
    unsafe {
        let post: unsafe extern "win64" fn(usize, u32, usize, isize) -> i32 =
            std::mem::transmute(address);
        post(window, message, wparam, lparam);
    }
}

pub unsafe extern "win64" fn WSAAsyncSelect(
    socket: usize,
    window: usize,
    message: u32,
    events: i32,
) -> i32 {
    int_result((|| {
        let fd = fd(socket)?;
        set_blocking(fd, false)?;
        let events = events as u32;
        let mut sockets = lock(&SOCKETS);
        let state = sockets.entry(fd).or_default();
        state.watch = (events != 0).then_some(Watch {
            window,
            message,
            events,
            armed: events & !FD_CONNECT
                | if state.connecting {
                    events & FD_CONNECT
                } else {
                    0
                },
            unread: false,
        });
        drop(sockets);
        static WATCHER: Once = Once::new();
        WATCHER.call_once(|| spawn(watch_sockets));
        wake_watcher();
        Ok(0)
    })())
}

/// A pipe that wakes the watcher thread when what it watches changes.
fn wake_pipe() -> Option<(c_int, c_int)> {
    static PIPE: OnceLock<Option<(c_int, c_int)>> = OnceLock::new();
    *PIPE.get_or_init(|| {
        let mut fds = [0; 2];
        if unsafe { sys::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        for fd in fds {
            prepare(fd);
            let _ = set_blocking(fd, false);
        }
        Some((fds[0], fds[1]))
    })
}

fn wake_watcher() {
    if let Some((_, write)) = wake_pipe() {
        unsafe { sys::write(write, [1u8].as_ptr().cast(), 1) };
    }
}

/// What a peek at a socket's incoming data found.
enum Peek {
    Data,
    End,
    Error(u32),
    Nothing,
}

fn peek(fd: c_int) -> Peek {
    let mut byte = 0u8;
    let flags = sys::MSG_PEEK | sys::MSG_DONTWAIT;
    let received = unsafe { sys::recv(fd, (&raw mut byte).cast(), 1, flags) };
    match received {
        1.. => Peek::Data,
        // An empty datagram is still data.
        0 if socket_type(fd) == sys::SOCK_DGRAM => Peek::Data,
        0 => Peek::End,
        _ if errno() == sys::EAGAIN => Peek::Nothing,
        _ => Peek::Error(last_socket_error()),
    }
}

/// Watches the sockets that WSAAsyncSelect was asked to, and posts their
/// messages. Runs for as long as the game does.
fn watch_sockets() {
    let Some((wake, _)) = wake_pipe() else {
        return;
    };
    loop {
        let mut fds = vec![sys::pollfd {
            fd: wake,
            events: sys::POLLIN,
            revents: 0,
        }];
        for (&fd, state) in lock(&SOCKETS).iter() {
            let Some(watch) = &state.watch else {
                continue;
            };
            let mut events = 0;
            if watch.armed & (FD_READ | FD_ACCEPT) != 0
                || (watch.armed & FD_CLOSE != 0 && !watch.unread)
            {
                events |= sys::POLLIN;
            }
            if watch.armed & FD_OOB != 0 {
                events |= sys::POLLPRI;
            }
            if watch.armed & (FD_WRITE | if state.connecting { FD_CONNECT } else { 0 }) != 0 {
                events |= sys::POLLOUT;
            }
            if events != 0 {
                fds.push(sys::pollfd {
                    fd,
                    events,
                    revents: 0,
                });
            }
        }
        if unsafe { sys::poll(fds.as_mut_ptr(), fds.len() as u32, -1) } < 0 {
            if errno() != sys::EINTR {
                std::thread::sleep(Duration::from_millis(10));
            }
            continue;
        }
        if fds[0].revents != 0 {
            let mut drain = [0u8; 64];
            while unsafe { sys::read(wake, drain.as_mut_ptr().cast(), drain.len()) } > 0 {}
        }
        let mut posts = Vec::new();
        let mut sockets = lock(&SOCKETS);
        for result in &fds[1..] {
            if result.revents == 0 {
                continue;
            }
            let fd = result.fd;
            let Some(state) = sockets.get_mut(&fd) else {
                continue;
            };
            let was_connecting = state.connecting;
            let Some(watch) = state.watch.as_mut() else {
                continue;
            };
            let before = posts.len();
            let mut post = |watch: &mut Watch, event: u32, error: u32| {
                if watch.armed & event != 0 {
                    watch.armed &= !event;
                    posts.push((watch.window, watch.message, fd, event | error << 16));
                }
            };
            let revents = result.revents;
            if was_connecting && revents & (sys::POLLOUT | sys::POLLERR | sys::POLLHUP) != 0 {
                let error = connect_error(fd);
                post(watch, FD_CONNECT, error);
                if error == 0 {
                    post(watch, FD_WRITE, 0);
                } else {
                    watch.armed = 0;
                }
                state.connecting = false;
                continue;
            }
            if revents & sys::POLLOUT != 0 {
                post(watch, FD_WRITE, 0);
            }
            if revents & sys::POLLPRI != 0 {
                post(watch, FD_OOB, 0);
            }
            if revents & (sys::POLLIN | sys::POLLHUP | sys::POLLERR) != 0 {
                let listening = unsafe { get_int(fd, sys::SOL_SOCKET, sys::SO_ACCEPTCONN) };
                if listening.is_ok_and(|listening| listening != 0) {
                    post(watch, FD_ACCEPT, 0);
                } else {
                    match peek(fd) {
                        Peek::Data if watch.armed & FD_READ != 0 => post(watch, FD_READ, 0),
                        Peek::Data => watch.unread = true,
                        // Windows posts FD_CLOSE once the data has been read.
                        Peek::End => {
                            post(watch, FD_CLOSE, 0);
                            watch.armed &= !(FD_READ | FD_CLOSE);
                        }
                        Peek::Error(error) => {
                            post(watch, FD_CLOSE, error);
                            watch.armed &= !(FD_READ | FD_CLOSE);
                        }
                        Peek::Nothing => {}
                    }
                }
            }
            // Nothing to post means nothing changes until the game uses the
            // socket again, so this stops waiting on it until then.
            if posts.len() == before && revents & (sys::POLLHUP | sys::POLLERR) != 0 {
                watch.armed = 0;
            }
        }
        drop(sockets);
        for (window, message, fd, lparam) in posts {
            post_message(window, message, fd as usize, lparam as isize);
        }
    }
}

/// 0 if a non-blocking connect worked, or the Winsock error if it didn't.
fn connect_error(fd: c_int) -> u32 {
    let mut peer = MacAddress::empty();
    if unsafe { sys::getpeername(fd, peer.pointer_mut(), &mut peer.len) } == 0 {
        return 0;
    }
    match unsafe { get_int(fd, sys::SOL_SOCKET, sys::SO_ERROR) } {
        Ok(0) | Err(_) => WSAECONNREFUSED,
        Ok(error) => socket_error(error),
    }
}

/// WSAAsyncGetHostByName requests that haven't finished. Cancelling one
/// removes it.
static LOOKUPS: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());
static NEXT_LOOKUP: AtomicUsize = AtomicUsize::new(1);

pub unsafe extern "win64" fn WSAAsyncGetHostByName(
    window: usize,
    message: u32,
    name: *const c_char,
    buffer: *mut u8,
    length: i32,
) -> usize {
    let Some(name) = (unsafe { ansi(name) }) else {
        set_last_error(WSAEFAULT);
        return 0;
    };
    if buffer.is_null() || length < 0 {
        set_last_error(WSAEFAULT);
        return 0;
    }
    let id = NEXT_LOOKUP.fetch_add(1, Ordering::Relaxed);
    lock(&LOOKUPS).insert(id);
    let buffer = buffer as usize;
    spawn(move || {
        let host = look_up_host(&name);
        let mut lookups = lock(&LOOKUPS);
        if !lookups.remove(&id) {
            return;
        }
        let (size, error) = match host {
            Ok(host) => match unsafe { pack_host(&host, buffer as *mut u8, length as usize) } {
                Ok(size) => (size, 0),
                Err(needed) => (needed, WSAENOBUFS),
            },
            Err(error) => (0, error),
        };
        drop(lookups);
        // WSAMAKEASYNCREPLY: the size in the low 16 bits, the error above.
        let lparam = (size as u32 & 0xffff) | error << 16;
        post_message(window, message, id, lparam as isize);
    });
    id
}

pub unsafe extern "win64" fn WSACancelAsyncRequest(id: usize) -> i32 {
    match lock(&LOOKUPS).remove(&id) {
        true => 0,
        false => int_result(Err(WSAEALREADY)),
    }
}

// ---- HTTP, shared by WinHTTP and WinINet ----

/// Which DLL a handle belongs to. They number a few errors differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Api {
    WinHttp,
    WinInet,
}

/// Why an HTTP request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Timeout,
    InvalidUrl,
    BadScheme,
    NameNotResolved,
    Cancelled,
    CannotConnect,
    ConnectionLost,
    BadResponse,
    Redirects,
    /// The server's certificate wasn't accepted. Holds WinHTTP's
    /// WINHTTP_CALLBACK_STATUS_FLAG_ bits for why.
    Secure(u32),
}

const SECURE_INVALID_CA: u32 = 0x8;
const SECURE_DATE_INVALID: u32 = 0x20;
const SECURE_CHANNEL_ERROR: u32 = 0x8000_0000;

impl Failure {
    /// The Windows error. Both DLLs share most of their numbers.
    fn code(self, api: Api) -> u32 {
        match self {
            Failure::Timeout => 12002,
            Failure::InvalidUrl => 12005,
            Failure::BadScheme => 12006,
            Failure::NameNotResolved => 12007,
            Failure::Cancelled => 12017,
            Failure::CannotConnect => 12029,
            Failure::ConnectionLost => 12030,
            Failure::BadResponse => 12152,
            Failure::Redirects => 12156,
            // ERROR_WINHTTP_SECURE_FAILURE
            Failure::Secure(_) if api == Api::WinHttp => 12175,
            // ERROR_INTERNET_INVALID_CA, _SEC_CERT_DATE_INVALID and
            // _SECURITY_CHANNEL_ERROR
            Failure::Secure(flags) if flags & SECURE_INVALID_CA != 0 => 12045,
            Failure::Secure(flags) if flags & SECURE_DATE_INVALID != 0 => 12037,
            Failure::Secure(_) => 12157,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Response {
    status: u16,
    reason: String,
    version: String,
    headers: Vec<(String, String)>,
}

/// A request to send.
#[derive(Clone)]
struct Outgoing {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    follow_redirects: bool,
    /// The certificate problems the game asked to ignore: SECURITY_FLAG_*.
    ignore: u32,
    connect_timeout: Duration,
    receive_timeout: Duration,
}

/// One request and its response, shared with whatever is carrying it.
#[derive(Default)]
struct Exchange {
    progress: Mutex<Progress>,
    changed: Condvar,
}

#[derive(Default)]
struct Progress {
    response: Option<Response>,
    /// What's arrived of the body and not been read yet.
    body: VecDeque<u8>,
    /// Whether the request has gone, body and all, which a response also
    /// shows.
    sent: bool,
    finished: bool,
    failure: Option<Failure>,
    cancelled: bool,
    /// The retained NSURLSessionTask, to cancel it.
    task: usize,
    /// The socket carrying plain HTTP, to cancel it.
    socket: Option<c_int>,
}

impl Exchange {
    fn lock(&self) -> MutexGuard<'_, Progress> {
        lock(&self.progress)
    }

    /// Waits until `ready`, or the exchange is over.
    fn wait(&self, ready: impl Fn(&Progress) -> bool) -> MutexGuard<'_, Progress> {
        let mut progress = self.lock();
        while !ready(&progress) && !progress.finished {
            progress = self
                .changed
                .wait(progress)
                .unwrap_or_else(PoisonError::into_inner);
        }
        progress
    }

    /// Waits until the request has gone.
    fn sent(&self) -> Result<(), Failure> {
        let progress = self.wait(|progress| progress.sent || progress.response.is_some());
        match progress.sent || progress.response.is_some() {
            true => Ok(()),
            false => Err(progress.failure.unwrap_or(Failure::ConnectionLost)),
        }
    }

    fn mark_sent(&self) {
        self.lock().sent = true;
        self.changed.notify_all();
    }

    fn response(&self) -> Result<Response, Failure> {
        let progress = self.wait(|progress| progress.response.is_some());
        match &progress.response {
            Some(response) => Ok(response.clone()),
            None => Err(progress.failure.unwrap_or(Failure::ConnectionLost)),
        }
    }

    /// How much of the body can be read now. 0 means it's all been read.
    fn available(&self) -> Result<usize, Failure> {
        let progress = self.wait(|progress| !progress.body.is_empty());
        match progress.failure {
            Some(failure) if progress.body.is_empty() => Err(failure),
            _ => Ok(progress.body.len()),
        }
    }

    /// Reads some of the body, or with `fill` as much as fits. 0 means it's
    /// all been read.
    fn read(&self, buffer: &mut [u8], fill: bool) -> Result<usize, Failure> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut progress = self.wait(|progress| match fill {
            true => progress.body.len() >= buffer.len(),
            false => !progress.body.is_empty(),
        });
        let count = progress.body.len().min(buffer.len());
        if count == 0 {
            return progress.failure.map_or(Ok(0), Err);
        }
        for (place, byte) in buffer.iter_mut().zip(progress.body.drain(..count)) {
            *place = byte;
        }
        Ok(count)
    }

    fn respond(&self, response: Response) {
        self.lock().response = Some(response);
        self.changed.notify_all();
    }

    fn receive(&self, data: &[u8]) {
        self.lock().body.extend(data);
        self.changed.notify_all();
    }

    fn finish(&self, failure: Option<Failure>) {
        let mut progress = self.lock();
        if !progress.finished {
            progress.finished = true;
            progress.failure = match progress.cancelled {
                true => Some(Failure::Cancelled),
                false => failure,
            };
        }
        if progress.task != 0 {
            unsafe { send!(progress.task as Id, "release"; ()) };
            progress.task = 0;
        }
        drop(progress);
        self.changed.notify_all();
    }

    fn cancel(&self) {
        let mut progress = self.lock();
        progress.cancelled = true;
        if progress.task != 0 {
            // SAFETY: tasks can be cancelled from any thread.
            unsafe { send!(progress.task as Id, "cancel"; ()) };
        }
        if let Some(fd) = progress.socket {
            unsafe { sys::shutdown(fd, sys::SHUT_RDWR) };
        }
    }
}

/// Starts sending a request.
fn start_exchange(request: Outgoing) -> Arc<Exchange> {
    let exchange = Arc::new(Exchange::default());
    begin(request, &exchange);
    exchange
}

fn begin(request: Outgoing, exchange: &Arc<Exchange>) {
    let scheme = split_url(&request.url).map(|url| url.scheme.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("https") => {
            if let Err(failure) = unsafe { start_task(&request, exchange) } {
                exchange.finish(Some(failure));
            }
        }
        Some("http") => {
            let exchange = Arc::clone(exchange);
            std::thread::spawn(move || send_plain(request, exchange));
        }
        Some(_) => exchange.finish(Some(Failure::BadScheme)),
        None => exchange.finish(Some(Failure::InvalidUrl)),
    }
}

/// The parts of a URL, as slices of it.
#[derive(Debug, Clone, Copy)]
struct UrlParts<'a> {
    scheme: &'a str,
    user: &'a str,
    password: &'a str,
    /// IPv6 addresses keep their brackets.
    host: &'a str,
    port: Option<u16>,
    path: &'a str,
    /// The query and fragment.
    extra: &'a str,
}

impl UrlParts<'_> {
    fn port_or_default(&self) -> u16 {
        self.port
            .unwrap_or(match self.scheme.to_ascii_lowercase().as_str() {
                "https" => 443,
                "ftp" => 21,
                _ => 80,
            })
    }
}

fn split_url(url: &str) -> Option<UrlParts<'_>> {
    let (scheme, rest) = url.split_once("://")?;
    let valid = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
    if scheme.is_empty() || !scheme.chars().all(valid) {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let (user_info, host_port) = match authority.rfind('@') {
        Some(at) => (&authority[..at], &authority[at + 1..]),
        None => ("", authority),
    };
    let (user, password) = user_info.split_once(':').unwrap_or((user_info, ""));
    let (host, port) = if host_port.starts_with('[') {
        let close = host_port.find(']')?;
        let after = &host_port[close + 1..];
        match after {
            "" => (&host_port[..=close], None),
            _ => (&host_port[..=close], Some(after.strip_prefix(':')?)),
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        Some(port) => Some(port.parse().ok()?),
        None => None,
    };
    let query = tail.find(['?', '#']).unwrap_or(tail.len());
    Some(UrlParts {
        scheme,
        user,
        password,
        host,
        port,
        path: &tail[..query],
        extra: &tail[query..],
    })
}

/// Escapes what can't be in a URL, but leaves % escapes there already.
fn escape_url(text: &str) -> String {
    let mut escaped = String::new();
    for &byte in text.as_bytes() {
        if byte <= b' ' || byte >= 0x7f || b"\"<>\\^`{|}".contains(&byte) {
            escaped.push_str(&format!("%{byte:02X}"));
        } else {
            escaped.push(char::from(byte));
        }
    }
    escaped
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Where a redirect goes, from the URL it came from.
fn resolve_url(from: &str, location: &str) -> String {
    if split_url(location).is_some() {
        return location.to_string();
    }
    let Some(base) = split_url(from) else {
        return location.to_string();
    };
    if let Some(rest) = location.strip_prefix("//") {
        return format!("{}://{rest}", base.scheme);
    }
    let origin = &from[..from.len() - base.path.len() - base.extra.len()];
    if location.starts_with('/') {
        return format!("{origin}{location}");
    }
    let folder = &base.path[..base.path.rfind('/').map_or(0, |slash| slash + 1)];
    let folder = if folder.is_empty() { "/" } else { folder };
    format!("{origin}{folder}{location}")
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The usual reason for a status code. NSURLSession doesn't give the server's.
fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

// -- Plain HTTP, over a socket --

/// Sends a plain HTTP request and reads the response, following redirects.
fn send_plain(mut request: Outgoing, exchange: Arc<Exchange>) {
    let result = (|| {
        for _ in 0..=10 {
            match plain_once(&request, &exchange)? {
                Some((location, status)) => {
                    let to = resolve_url(&request.url, &location);
                    if status == 303 || (matches!(status, 301 | 302) && request.method == "POST") {
                        request.method = "GET".into();
                        request.body.clear();
                    }
                    request.url = to;
                    if split_url(&request.url)
                        .is_some_and(|url| url.scheme.eq_ignore_ascii_case("https"))
                    {
                        // NSURLSession carries on, and finishes the exchange.
                        begin(request, &exchange);
                        return Ok(false);
                    }
                }
                None => return Ok(true),
            }
        }
        Err(Failure::Redirects)
    })();
    match result {
        Ok(false) => {}
        Ok(true) => exchange.finish(None),
        Err(failure) => exchange.finish(Some(failure)),
    }
}

/// A connected socket that closes when dropped, after telling the exchange
/// it's gone.
struct Connection<'a> {
    fd: c_int,
    exchange: &'a Exchange,
    buffer: Vec<u8>,
    start: usize,
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.exchange.lock().socket = None;
        unsafe { sys::close(self.fd) };
    }
}

impl Connection<'_> {
    fn failure(&self, failure: Failure) -> Failure {
        match self.exchange.lock().cancelled {
            true => Failure::Cancelled,
            false => failure,
        }
    }

    /// Reads more. Returns how much, which is 0 at the end.
    fn fill(&mut self) -> Result<usize, Failure> {
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        }
        let mut chunk = [0u8; 16384];
        loop {
            let read = unsafe { sys::recv(self.fd, chunk.as_mut_ptr().cast(), chunk.len(), 0) };
            if read >= 0 {
                self.buffer.extend_from_slice(&chunk[..read as usize]);
                return Ok(read as usize);
            }
            match errno() {
                sys::EINTR => continue,
                sys::EAGAIN => return Err(self.failure(Failure::Timeout)),
                _ => return Err(self.failure(Failure::ConnectionLost)),
            }
        }
    }

    fn write_all(&mut self, mut data: &[u8]) -> Result<(), Failure> {
        while !data.is_empty() {
            let sent = unsafe { sys::send(self.fd, data.as_ptr().cast(), data.len(), 0) };
            if sent < 0 {
                match errno() {
                    sys::EINTR => continue,
                    sys::EAGAIN => return Err(self.failure(Failure::Timeout)),
                    _ => return Err(self.failure(Failure::ConnectionLost)),
                }
            }
            data = &data[sent as usize..];
        }
        Ok(())
    }

    fn read_line(&mut self) -> Result<String, Failure> {
        loop {
            if let Some(end) = self.buffer[self.start..].iter().position(|&b| b == b'\n') {
                let line = &self.buffer[self.start..self.start + end];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                let line = ansi_text(line);
                self.start += end + 1;
                return Ok(line);
            }
            if self.buffer.len() - self.start > 65536 {
                return Err(Failure::BadResponse);
            }
            if self.fill()? == 0 {
                return Err(self.failure(Failure::ConnectionLost));
            }
        }
    }

    /// Passes `count` bytes of the body to the exchange, or all of it until
    /// the connection closes.
    fn copy_body(&mut self, mut count: Option<u64>) -> Result<(), Failure> {
        loop {
            let waiting = (self.buffer.len() - self.start) as u64;
            let take = count.map_or(waiting, |count| count.min(waiting)) as usize;
            if take > 0 {
                self.exchange
                    .receive(&self.buffer[self.start..self.start + take]);
                self.start += take;
                count = count.map(|count| count - take as u64);
            }
            if count == Some(0) {
                return Ok(());
            }
            if self.fill()? == 0 {
                return match count {
                    None => Ok(()),
                    Some(_) => Err(self.failure(Failure::ConnectionLost)),
                };
            }
        }
    }

    fn read_head(&mut self) -> Result<Response, Failure> {
        let status_line = self.read_line()?;
        let mut parts = status_line.splitn(3, ' ');
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/") {
            return Err(Failure::BadResponse);
        }
        let status = parts
            .next()
            .and_then(|status| status.parse().ok())
            .ok_or(Failure::BadResponse)?;
        let mut response = Response {
            status,
            reason: parts.next().unwrap_or("").to_string(),
            version: version.to_string(),
            headers: Vec::new(),
        };
        loop {
            let line = self.read_line()?;
            if line.is_empty() {
                return Ok(response);
            }
            if line.starts_with([' ', '\t']) {
                if let Some((_, value)) = response.headers.last_mut() {
                    value.push(' ');
                    value.push_str(line.trim());
                }
                continue;
            }
            let (name, value) = line.split_once(':').ok_or(Failure::BadResponse)?;
            response
                .headers
                .push((name.trim().to_string(), value.trim().to_string()));
        }
    }
}

fn set_timeouts(fd: c_int, timeout: Duration) {
    let time = sys::timeval {
        sec: timeout.as_secs() as i64,
        usec: timeout.subsec_micros() as i32,
    };
    for name in [sys::SO_RCVTIMEO, sys::SO_SNDTIMEO] {
        let size = size_of::<sys::timeval>() as u32;
        unsafe { sys::setsockopt(fd, sys::SOL_SOCKET, name, (&raw const time).cast(), size) };
    }
}

/// Connects to a host, trying each of its addresses.
fn connect_plain(host: &str, port: u16, request: &Outgoing) -> Result<c_int, Failure> {
    let name = CString::new(host).map_err(|_| Failure::InvalidUrl)?;
    let service = CString::new(port.to_string()).unwrap_or_default();
    let hints = sys::addrinfo {
        flags: 0,
        family: sys::AF_UNSPEC,
        socktype: sys::SOCK_STREAM,
        protocol: 0,
        addrlen: 0,
        canonname: null_mut(),
        addr: null(),
        next: null_mut(),
    };
    let mut list = null_mut();
    if unsafe { sys::getaddrinfo(name.as_ptr(), service.as_ptr(), &hints, &mut list) } != 0 {
        return Err(Failure::NameNotResolved);
    }
    let mut failure = Failure::CannotConnect;
    let mut connected = None;
    let mut entry = list;
    while let Some(info) = unsafe { entry.as_ref() } {
        entry = info.next;
        let fd = unsafe { sys::socket(info.family, info.socktype, info.protocol) };
        if fd < 0 {
            continue;
        }
        prepare(fd);
        let _ = set_blocking(fd, false);
        let started = unsafe { sys::connect(fd, info.addr.cast(), info.addrlen) } == 0
            || errno() == sys::EINPROGRESS;
        let mut result = sys::pollfd {
            fd,
            events: sys::POLLOUT,
            revents: 0,
        };
        let wait = request.connect_timeout.as_millis().min(i32::MAX as u128) as c_int;
        let wait = if wait == 0 { -1 } else { wait };
        if started && unsafe { sys::poll(&mut result, 1, wait) } == 0 {
            failure = Failure::Timeout;
        } else if started && unsafe { get_int(fd, sys::SOL_SOCKET, sys::SO_ERROR) } == Ok(0) {
            let _ = set_blocking(fd, true);
            set_timeouts(fd, request.receive_timeout);
            connected = Some(fd);
            break;
        }
        unsafe { sys::close(fd) };
    }
    unsafe { sys::freeaddrinfo(list) };
    connected.ok_or(failure)
}

/// Sends the request once. Returns where it's redirected to, if it is.
/// Sends the request once. Returns the redirect to follow, if there is one,
/// with its status: the game never sees that response.
fn plain_once(request: &Outgoing, exchange: &Exchange) -> Result<Option<(String, u16)>, Failure> {
    let url = split_url(&request.url).ok_or(Failure::InvalidUrl)?;
    let host = url.host.trim_start_matches('[').trim_end_matches(']');
    let port = url.port_or_default();
    let fd = connect_plain(host, port, request)?;
    let mut connection = Connection {
        fd,
        exchange,
        buffer: Vec::new(),
        start: 0,
    };
    {
        let mut progress = exchange.lock();
        if progress.cancelled {
            return Err(Failure::Cancelled);
        }
        progress.socket = Some(fd);
    }
    let query = url.extra.split('#').next().unwrap_or("");
    let path = if url.path.is_empty() { "/" } else { url.path };
    let mut head = format!("{} {path}{query} HTTP/1.1\r\n", request.method);
    if find_header(&request.headers, "Host").is_none() {
        match url.port {
            Some(port) if port != 80 => head.push_str(&format!("Host: {}:{port}\r\n", url.host)),
            _ => head.push_str(&format!("Host: {}\r\n", url.host)),
        }
    }
    for (name, value) in &request.headers {
        let ours = ["Connection", "Content-Length", "Transfer-Encoding"];
        if !ours.iter().any(|ours| name.eq_ignore_ascii_case(ours)) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    if !request.body.is_empty() || matches!(request.method.as_str(), "POST" | "PUT" | "PATCH") {
        head.push_str(&format!("Content-Length: {}\r\n", request.body.len()));
    }
    // One request for each connection keeps this simple.
    head.push_str("Connection: close\r\n\r\n");
    connection.write_all(head.as_bytes())?;
    connection.write_all(&request.body)?;
    exchange.mark_sent();

    let response = loop {
        let response = connection.read_head()?;
        // Skips 100 Continue and the like.
        if response.status / 100 != 1 || response.status == 101 {
            break response;
        }
    };
    let status = response.status;
    let location = find_header(&response.headers, "Location").map(str::to_string);
    let chunked = find_header(&response.headers, "Transfer-Encoding")
        .is_some_and(|coding| coding.to_ascii_lowercase().contains("chunked"));
    let length = find_header(&response.headers, "Content-Length").and_then(|n| n.parse().ok());
    if request.follow_redirects
        && matches!(status, 301 | 302 | 303 | 307 | 308)
        && let Some(location) = location
    {
        return Ok(Some((location, status)));
    }
    exchange.respond(response);
    if request.method == "HEAD" || status == 204 || status == 304 {
        return Ok(None);
    }
    if chunked {
        loop {
            let line = connection.read_line()?;
            let size = line.split(';').next().unwrap_or("").trim();
            let size = u64::from_str_radix(size, 16).map_err(|_| Failure::BadResponse)?;
            if size == 0 {
                // Trailers, then a blank line.
                while !connection.read_line()?.is_empty() {}
                return Ok(None);
            }
            connection.copy_body(Some(size))?;
            connection.read_line()?;
        }
    }
    connection.copy_body(length)?;
    Ok(None)
}

// -- HTTPS, with NSURLSession --

/// What the NSURLSession delegate needs for its task.
struct Delegated {
    exchange: Arc<Exchange>,
    follow_redirects: bool,
    /// SECURITY_FLAG_*, as in [`Outgoing`].
    ignore: u32,
    /// Whether the request has no body, so NSURLSession won't say when it's
    /// gone.
    bodyless: bool,
}

/// Starts an NSURLSession task for the request.
unsafe fn start_task(request: &Outgoing, exchange: &Arc<Exchange>) -> Result<(), Failure> {
    // NSURLSession counts in seconds, and Windows uses 0 to mean forever.
    let seconds = |time: Duration| match time.is_zero() {
        true => 86400.0 * 365.0,
        false => time.as_secs_f64(),
    };
    autoreleasepool(|| unsafe {
        let address = send!(class("NSURL"), "URLWithString:", string(&request.url) => Id);
        if address.is_null() {
            return Err(Failure::InvalidUrl);
        }
        let outgoing = send!(class("NSMutableURLRequest"), "requestWithURL:", address => Id);
        send!(outgoing, "setHTTPMethod:", string(&request.method) => Id; ());
        for (name, value) in &request.headers {
            send!(outgoing, "addValue:forHTTPHeaderField:",
                string(value) => Id, string(name) => Id; ());
        }
        // NSURLSession would otherwise ask for a compressed body and unpack
        // it, so the game's Content-Length wouldn't match it.
        if find_header(&request.headers, "Accept-Encoding").is_none() {
            send!(outgoing, "setValue:forHTTPHeaderField:",
                string("identity") => Id, string("Accept-Encoding") => Id; ());
        }
        if !request.body.is_empty() {
            let body = send!(class("NSData"), "dataWithBytes:length:",
                request.body.as_ptr() => *const u8, request.body.len() => usize);
            send!(outgoing, "setHTTPBody:", body => Id; ());
        }
        send!(outgoing, "setHTTPShouldHandleCookies:", false => bool; ());
        send!(outgoing, "setTimeoutInterval:", seconds(request.receive_timeout) => f64; ());

        let configuration = send!(
            class("NSURLSessionConfiguration"),
            "ephemeralSessionConfiguration"
        );
        // NSURLRequestReloadIgnoringLocalCacheData
        send!(configuration, "setRequestCachePolicy:", 1 => usize; ());
        send!(configuration, "setURLCache:", null_mut() => Id; ());
        send!(configuration, "setHTTPShouldSetCookies:", false => bool; ());
        send!(configuration, "setTimeoutIntervalForRequest:",
            seconds(request.receive_timeout) => f64; ());

        let delegate = send!(delegate_class(), "new");
        let pointer: *mut *const Delegated = ivar(delegate, delegate_class(), "delegated");
        // The delegate keeps this until NSURLSession has finished with it.
        *pointer = Arc::into_raw(Arc::new(Delegated {
            exchange: Arc::clone(exchange),
            follow_redirects: request.follow_redirects,
            ignore: request.ignore,
            bodyless: request.body.is_empty(),
        }));
        let queue = send!(class("NSOperationQueue"), "new");
        send!(queue, "setMaxConcurrentOperationCount:", 1 => isize; ());
        let session = send!(
            class("NSURLSession"),
            "sessionWithConfiguration:delegate:delegateQueue:",
            configuration => Id,
            delegate => Id,
            queue => Id
        );
        send!(delegate, "release"; ());
        send!(queue, "release"; ());
        let task = send!(session, "dataTaskWithRequest:", outgoing => Id);
        {
            let mut progress = exchange.lock();
            send!(task, "retain"; Id);
            progress.task = task as usize;
            if progress.cancelled {
                send!(task, "cancel"; ());
            }
        }
        send!(task, "resume"; ());
        // Ends the session once the task finishes. Then NSURLSession calls
        // URLSession:didBecomeInvalidWithError:, the delegate's last call.
        send!(session, "finishTasksAndInvalidate"; ());
        Ok(())
    })
}

/// The class of the delegates, made the first time it's needed.
fn delegate_class() -> Id {
    static CLASS: OnceLock<usize> = OnceLock::new();
    // SAFETY: the methods' types match what NSURLSession calls them with.
    *CLASS.get_or_init(|| unsafe {
        let new = objc_allocateClassPair(class("NSObject"), c"JustOnMacWindowsHttp".as_ptr(), 0);
        let size = size_of::<*const Delegated>();
        class_addIvar(
            new,
            c"delegated".as_ptr(),
            size,
            size.trailing_zeros() as u8,
            c"^v".as_ptr(),
        );
        let methods: [(&str, *const c_void, &CStr); 7] = [
            (
                "URLSession:task:didSendBodyData:totalBytesSent:totalBytesExpectedToSend:",
                sent_body as *const c_void,
                c"v@:@@qqq",
            ),
            (
                "URLSession:didReceiveChallenge:completionHandler:",
                received_challenge as *const c_void,
                c"v@:@@@?",
            ),
            (
                "URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:",
                redirecting as *const c_void,
                c"v@:@@@@@?",
            ),
            (
                "URLSession:dataTask:didReceiveResponse:completionHandler:",
                received_response as *const c_void,
                c"v@:@@@@?",
            ),
            (
                "URLSession:dataTask:didReceiveData:",
                received_data as *const c_void,
                c"v@:@@@",
            ),
            (
                "URLSession:task:didCompleteWithError:",
                completed as *const c_void,
                c"v@:@@@",
            ),
            (
                "URLSession:didBecomeInvalidWithError:",
                became_invalid as *const c_void,
                c"v@:@@",
            ),
        ];
        for (name, method, types) in methods {
            class_addMethod(new, selector(name), method, types.as_ptr());
        }
        objc_registerClassPair(new);
        new as usize
    }) as Id
}

unsafe fn delegated<'a>(delegate: Id) -> Option<&'a Delegated> {
    unsafe { (*ivar::<*const Delegated>(delegate, delegate_class(), "delegated")).as_ref() }
}

/// Checks the server. If the game asked to ignore some certificate
/// problems, accepts a certificate whose only problems are those, and
/// otherwise lets macOS check it.
extern "C" fn received_challenge(delegate: Id, _: Id, _: Id, challenge: Id, handler: Id) {
    unsafe {
        let space = send!(challenge, "protectionSpace");
        let method = to_string(send!(space, "authenticationMethod"));
        let delegated = delegated(delegate);
        let ignore = delegated.map_or(0, |delegated| delegated.ignore);
        let trust = send!(space, "serverTrust");
        let server_trust =
            method.as_deref() == Some("NSURLAuthenticationMethodServerTrust") && !trust.is_null();
        let accepted = ignore != 0
            && server_trust
            && accepts_server(
                ignore,
                &to_string(send!(space, "host")).unwrap_or_default(),
                &trust_chain(trust),
            );
        // Once the server is trusted, NSURLSession sends the request, which
        // is as near as it says to a request without a body having gone.
        if let Some(delegated) = delegated
            && delegated.bodyless
            && server_trust
            && (accepted || SecTrustEvaluateWithError(trust, null_mut()))
        {
            delegated.exchange.mark_sent();
        }
        if accepted {
            let credential = send!(class("NSURLCredential"), "credentialForTrust:", trust => Id);
            // NSURLSessionAuthChallengeUseCredential
            call_block!(handler, 0 => isize, credential => Id);
        } else {
            // NSURLSessionAuthChallengePerformDefaultHandling
            call_block!(handler, 1 => isize, null_mut() => Id);
        }
    }
}

extern "C" fn redirecting(delegate: Id, _: Id, _: Id, _: Id, _: Id, request: Id, handler: Id) {
    unsafe {
        let follow = delegated(delegate).is_some_and(|delegated| delegated.follow_redirects);
        // nil gives the game the redirect itself.
        call_block!(handler, if follow { request } else { null_mut() } => Id);
    }
}

extern "C" fn received_response(delegate: Id, _: Id, _: Id, _: Id, response: Id, handler: Id) {
    unsafe {
        if let Some(delegated) = delegated(delegate) {
            let http = send!(response, "isKindOfClass:", class("NSHTTPURLResponse") => Id; bool);
            let status = match http {
                true => send!(response, "statusCode"; isize) as u16,
                false => 200,
            };
            let mut headers = Vec::new();
            if http {
                let fields = send!(response, "allHeaderFields");
                let names = send!(fields, "allKeys");
                let count: usize = send!(names, "count"; usize);
                for index in 0..count {
                    let name = send!(names, "objectAtIndex:", index => usize);
                    let value = send!(fields, "objectForKey:", name => Id);
                    if let (Some(name), Some(value)) = (to_string(name), to_string(value)) {
                        headers.push((name, value));
                    }
                }
                headers.sort();
            }
            delegated.exchange.respond(Response {
                status,
                reason: reason(status).to_string(),
                version: "HTTP/1.1".to_string(),
                headers,
            });
        }
        // NSURLSessionResponseAllow
        call_block!(handler, 1 => isize);
    }
}

/// NSURLSession tells when a body has gone. A request without one has gone
/// once the server is trusted, or by the time the response comes.
extern "C" fn sent_body(delegate: Id, _: Id, _: Id, _: Id, _: i64, sent: i64, expected: i64) {
    unsafe {
        if let Some(delegated) = delegated(delegate)
            && sent >= expected
        {
            delegated.exchange.mark_sent();
        }
    }
}

extern "C" fn received_data(delegate: Id, _: Id, _: Id, _: Id, data: Id) {
    unsafe {
        let Some(delegated) = delegated(delegate) else {
            return;
        };
        let length: usize = send!(data, "length"; usize);
        let bytes: *const u8 = send!(data, "bytes"; *const u8);
        if length > 0 && !bytes.is_null() {
            delegated
                .exchange
                .receive(slice::from_raw_parts(bytes, length));
        }
    }
}

extern "C" fn completed(delegate: Id, _: Id, _: Id, _: Id, error: Id) {
    unsafe {
        let Some(delegated) = delegated(delegate) else {
            return;
        };
        let failure = (!error.is_null()).then(|| {
            let code: isize = send!(error, "code"; isize);
            match code {
                -999 => Failure::Cancelled,
                -1000 => Failure::InvalidUrl,
                -1001 => Failure::Timeout,
                -1002 => Failure::BadScheme,
                -1003 | -1006 => Failure::NameNotResolved,
                -1004 | -1009 => Failure::CannotConnect,
                -1007 => Failure::Redirects,
                -1011 | -1017 => Failure::BadResponse,
                // A certificate that expired or isn't valid yet.
                -1201 | -1204 => Failure::Secure(SECURE_DATE_INVALID),
                // A certificate that isn't trusted.
                -1202 | -1203 => Failure::Secure(SECURE_INVALID_CA),
                -1206..=-1200 => Failure::Secure(SECURE_CHANNEL_ERROR),
                _ => Failure::ConnectionLost,
            }
        });
        delegated.exchange.finish(failure);
    }
}

extern "C" fn became_invalid(delegate: Id, _: Id, _: Id, _: Id) {
    unsafe {
        let pointer: *mut *const Delegated = ivar(delegate, delegate_class(), "delegated");
        if !pointer.read().is_null() {
            let delegated = Arc::from_raw(pointer.replace(null()));
            // In case NSURLSession never said the task completed.
            delegated.exchange.finish(Some(Failure::ConnectionLost));
        }
    }
}

// ---- Handles, shared by WinHTTP and WinINet ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Session,
    Connect,
    Request,
}

/// An HINTERNET.
struct Internet {
    id: usize,
    api: Api,
    kind: Kind,
    /// Keeps the session and connection open while their requests are.
    _parent: Option<Arc<Internet>>,
    state: Mutex<HandleState>,
}

type Job = Box<dyn FnOnce() + Send>;

/// What a handle keeps. Children copy their parent's when they're made.
#[derive(Default)]
struct HandleState {
    agent: Option<String>,
    asynchronous: bool,
    host: String,
    port: u16,
    callback: usize,
    notifications: u32,
    context: usize,
    connect_timeout: u32,
    send_timeout: u32,
    receive_timeout: u32,
    security_flags: u32,
    request: RequestState,
    closed: bool,
    /// Runs this request's asynchronous calls in order.
    worker: Option<Sender<Job>>,
}

#[derive(Default)]
struct RequestState {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    follow_redirects: bool,
    exchange: Option<Arc<Exchange>>,
    response: Option<Response>,
}

static HANDLES: Mutex<BTreeMap<usize, Arc<Internet>>> = Mutex::new(BTreeMap::new());
static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(0xcc_0004);

const ERROR_INCORRECT_HANDLE_TYPE: u32 = 12018;
const ERROR_INCORRECT_HANDLE_STATE: u32 = 12019;
const ERROR_HEADER_NOT_FOUND: u32 = 12150;
const ERROR_INVALID_OPTION: u32 = 12009;

fn new_handle(
    api: Api,
    kind: Kind,
    parent: Option<Arc<Internet>>,
    set_up: impl FnOnce(&mut HandleState),
) -> usize {
    let mut state = HandleState {
        connect_timeout: 60_000,
        send_timeout: 30_000,
        receive_timeout: 30_000,
        ..HandleState::default()
    };
    if let Some(parent) = &parent {
        let from = parent.lock();
        state.agent.clone_from(&from.agent);
        state.asynchronous = from.asynchronous;
        state.host.clone_from(&from.host);
        state.port = from.port;
        state.callback = from.callback;
        state.notifications = from.notifications;
        state.connect_timeout = from.connect_timeout;
        state.send_timeout = from.send_timeout;
        state.receive_timeout = from.receive_timeout;
        state.security_flags = from.security_flags;
    }
    set_up(&mut state);
    let id = NEXT_HANDLE.fetch_add(4, Ordering::Relaxed);
    let internet = Arc::new(Internet {
        id,
        api,
        kind,
        _parent: parent,
        state: Mutex::new(state),
    });
    lock(&HANDLES).insert(id, internet);
    id
}

fn find_handle(handle: usize, api: Api, kind: Option<Kind>) -> Result<Arc<Internet>, u32> {
    let internet = lock(&HANDLES)
        .get(&handle)
        .cloned()
        .ok_or(ERROR_INVALID_HANDLE)?;
    if internet.api != api || kind.is_some_and(|kind| kind != internet.kind) {
        return Err(ERROR_INCORRECT_HANDLE_TYPE);
    }
    Ok(internet)
}

const STATUS_HANDLE_CLOSING: u32 = 0x800;
const STATUS_SECURE_FAILURE: u32 = 0x1_0000;
const STATUS_HEADERS_AVAILABLE: u32 = 0x2_0000;
const STATUS_DATA_AVAILABLE: u32 = 0x4_0000;
const STATUS_READ_COMPLETE: u32 = 0x8_0000;
const STATUS_REQUEST_ERROR: u32 = 0x20_0000;
const STATUS_SENDREQUEST_COMPLETE: u32 = 0x40_0000;
const API_RECEIVE_RESPONSE: usize = 1;
const API_QUERY_DATA_AVAILABLE: usize = 2;
const API_READ_DATA: usize = 3;
const API_SEND_REQUEST: usize = 5;

/// WINHTTP_ASYNC_RESULT
#[repr(C)]
struct AsyncResult {
    api: usize,
    error: u32,
}

type StatusCallback = unsafe extern "win64" fn(usize, usize, u32, *mut c_void, u32);

impl Internet {
    fn lock(&self) -> MutexGuard<'_, HandleState> {
        lock(&self.state)
    }

    /// Calls the game's WinHTTP status callback, if it asked for this. After
    /// the handle is closed, a call that was still going ends with a
    /// cancelled REQUEST_ERROR, and HANDLE_CLOSING comes last.
    fn notify(&self, status: u32, info: *mut c_void, length: u32) {
        if self.lock().closed {
            let api = match status {
                STATUS_SENDREQUEST_COMPLETE => API_SEND_REQUEST,
                STATUS_HEADERS_AVAILABLE => API_RECEIVE_RESPONSE,
                STATUS_DATA_AVAILABLE => API_QUERY_DATA_AVAILABLE,
                STATUS_READ_COMPLETE => API_READ_DATA,
                STATUS_REQUEST_ERROR => {
                    // SAFETY: REQUEST_ERROR's information is an AsyncResult.
                    unsafe { (*info.cast::<AsyncResult>()).api }
                }
                STATUS_HANDLE_CLOSING => return self.call_back(status, info, length),
                _ => return,
            };
            let mut result = AsyncResult {
                api,
                error: Failure::Cancelled.code(self.api),
            };
            let size = size_of::<AsyncResult>() as u32;
            return self.call_back(STATUS_REQUEST_ERROR, (&raw mut result).cast(), size);
        }
        self.call_back(status, info, length);
    }

    fn call_back(&self, status: u32, info: *mut c_void, length: u32) {
        let (callback, notifications, context) = {
            let state = self.lock();
            (state.callback, state.notifications, state.context)
        };
        if callback == 0 || callback == usize::MAX || notifications & status == 0 {
            return;
        }
        log!("net: status callback {status:#x}");
        // SAFETY: the game gave a WINHTTP_STATUS_CALLBACK.
        unsafe {
            let callback: StatusCallback = std::mem::transmute(callback);
            callback(self.id, context, status, info, length);
        }
    }

    fn fail_async(&self, api: usize, failure: Failure) {
        log!("net: asynchronous call {api} failed: {failure:?}");
        if let Failure::Secure(mut flags) = failure {
            self.notify(STATUS_SECURE_FAILURE, (&raw mut flags).cast(), 4);
        }
        let mut result = AsyncResult {
            api,
            error: failure.code(self.api),
        };
        let size = size_of::<AsyncResult>() as u32;
        self.notify(STATUS_REQUEST_ERROR, (&raw mut result).cast(), size);
    }

    /// Runs an asynchronous call's work on the request's Windows thread, after
    /// the calls before it. Fails once the handle is closed: the call came too
    /// late, as its job wouldn't run. Closing takes the same lock, so a job
    /// that's queued runs before HANDLE_CLOSING.
    fn later(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) -> Result<(), u32> {
        let mut state = self.lock();
        if state.closed {
            return Err(ERROR_INVALID_HANDLE);
        }
        let worker = state.worker.get_or_insert_with(|| {
            let (jobs, receive) = channel::<Job>();
            spawn(move || {
                for job in receive {
                    job();
                }
            });
            jobs
        });
        let _ = worker.send(Box::new(job));
        Ok(())
    }

    /// The request to send, from what the game set.
    fn outgoing(&self) -> Outgoing {
        // SECURITY_FLAG_IGNORE_UNKNOWN_CA, _WRONG_USAGE, _CERT_CN_INVALID and
        // _CERT_DATE_INVALID.
        const IGNORE_CERTIFICATES: u32 = 0x100 | 0x200 | 0x1000 | 0x2000;
        let state = self.lock();
        let request = &state.request;
        let mut headers = request.headers.clone();
        if let Some(agent) = &state.agent
            && find_header(&headers, "User-Agent").is_none()
        {
            headers.insert(0, ("User-Agent".into(), agent.clone()));
        }
        let milliseconds = |ms: u32| Duration::from_millis(u64::from(ms));
        Outgoing {
            method: request.method.clone(),
            url: request.url.clone(),
            headers,
            body: request.body.clone(),
            follow_redirects: request.follow_redirects,
            ignore: state.security_flags & IGNORE_CERTIFICATES,
            connect_timeout: milliseconds(state.connect_timeout),
            receive_timeout: milliseconds(state.receive_timeout.max(state.send_timeout)),
        }
    }

    fn exchange(&self) -> Result<Arc<Exchange>, u32> {
        self.lock()
            .request
            .exchange
            .clone()
            .ok_or(ERROR_INCORRECT_HANDLE_STATE)
    }

    /// Sends the request and waits for the response's headers.
    fn send_and_wait(&self) -> Result<(), Failure> {
        let exchange = self.start();
        let response = exchange.response()?;
        self.lock().request.response = Some(response);
        Ok(())
    }

    fn start(&self) -> Arc<Exchange> {
        let outgoing = self.outgoing();
        // Only the scheme, host and path: a user name, password, query or
        // fragment can carry secrets.
        let url = outgoing.url.split(['?', '#']).next().unwrap_or_default();
        let url = match url.split_once("://") {
            Some((scheme, rest)) => {
                let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
                let host = authority.rsplit('@').next().unwrap_or_default();
                format!("{scheme}://{host}{path}")
            }
            None => String::new(),
        };
        log!("net: {} {url}", outgoing.method);
        let exchange = start_exchange(outgoing);
        let mut state = self.lock();
        if let Some(old) = state.request.exchange.replace(Arc::clone(&exchange)) {
            old.cancel();
        }
        // Closing cancelled the one before, if it closed while this started.
        if state.closed {
            exchange.cancel();
        }
        state.request.response = None;
        exchange
    }
}

fn close_handle(handle: usize, api: Api) -> Result<(), u32> {
    let internet = {
        let mut handles = lock(&HANDLES);
        match handles.get(&handle) {
            Some(internet) if internet.api == api => handles.remove(&handle),
            Some(_) => return Err(ERROR_INCORRECT_HANDLE_TYPE),
            None => return Err(ERROR_INVALID_HANDLE),
        }
    }
    .ok_or(ERROR_INVALID_HANDLE)?;
    let (exchange, worker) = {
        let mut state = internet.lock();
        state.closed = true;
        (state.request.exchange.clone(), state.worker.take())
    };
    if let Some(exchange) = exchange {
        exchange.cancel();
    }
    let closing = move || {
        let mut id = internet.id;
        internet.notify(STATUS_HANDLE_CLOSING, (&raw mut id).cast(), 8);
    };
    // After the calls that are still running, if there are any.
    match worker {
        Some(worker) => {
            let _ = worker.send(Box::new(closing));
        }
        None => closing(),
    }
    Ok(())
}

/// Adds headers that the game gave as text, one on each line.
fn add_headers(headers: &mut Vec<(String, String)>, text: &str, modifiers: u32) -> Result<(), u32> {
    const ADD: u32 = 0x2000_0000;
    const ADD_IF_NEW: u32 = 0x1000_0000;
    const COALESCE_WITH_COMMA: u32 = 0x4000_0000;
    const COALESCE_WITH_SEMICOLON: u32 = 0x0100_0000;
    const REPLACE: u32 = 0x8000_0000;
    for line in text
        .split(['\r', '\n'])
        .filter(|line| !line.trim().is_empty())
    {
        // ERROR_WINHTTP_INVALID_HEADER
        let (name, value) = line.split_once(':').ok_or(12153u32)?;
        let (name, value) = (name.trim().to_string(), value.trim().to_string());
        let existing = headers
            .iter()
            .position(|(header, _)| header.eq_ignore_ascii_case(&name));
        match existing {
            Some(at) if modifiers & REPLACE != 0 && value.is_empty() => {
                headers.remove(at);
            }
            // ERROR_WINHTTP_HEADER_ALREADY_EXISTS
            Some(_) if modifiers & ADD_IF_NEW != 0 => return Err(12155),
            Some(at) if modifiers & (COALESCE_WITH_COMMA | COALESCE_WITH_SEMICOLON) != 0 => {
                let separator = match modifiers & COALESCE_WITH_COMMA {
                    0 => "; ",
                    _ => ", ",
                };
                headers[at].1 = format!("{}{separator}{value}", headers[at].1);
            }
            Some(at) => headers[at].1 = value,
            None if modifiers & REPLACE != 0 && modifiers & ADD == 0 => {
                return Err(ERROR_HEADER_NOT_FOUND);
            }
            None if value.is_empty() && modifiers & REPLACE != 0 => {}
            None => headers.push((name, value)),
        }
    }
    Ok(())
}

/// The URL for a request on a connection.
fn request_url(secure: bool, host: &str, port: u16, path: &str) -> String {
    let scheme = if secure { "https" } else { "http" };
    let default = if secure { 443 } else { 80 };
    let port = if port == 0 { default } else { port };
    let host = match host.contains(':') && !host.starts_with('[') {
        true => format!("[{host}]"),
        false => host.to_string(),
    };
    let port = match port == default {
        true => String::new(),
        false => format!(":{port}"),
    };
    let path = match path.starts_with('/') {
        true => escape_url(path),
        false => format!("/{}", escape_url(path)),
    };
    format!("{scheme}://{host}{port}{path}")
}

const FLAG_SECURE: u32 = 0x0080_0000;

unsafe fn open_request(
    api: Api,
    connect: usize,
    verb: *const u16,
    object: *const u16,
    referrer: *const u16,
    accept_types: *const *const u16,
    flags: u32,
) -> Result<usize, u32> {
    // INTERNET_FLAG_NO_AUTO_REDIRECT, and the flags that ignore certificate
    // problems.
    const NO_AUTO_REDIRECT: u32 = 0x0020_0000;
    const IGNORE_CERTIFICATES: u32 = 0x1000 | 0x2000;
    let parent = find_handle(connect, api, Some(Kind::Connect))?;
    let (host, port) = {
        let state = parent.lock();
        (state.host.clone(), state.port)
    };
    let method = unsafe { wide(verb) }
        .filter(|verb| !verb.is_empty())
        .unwrap_or_else(|| "GET".into());
    let path = unsafe { wide(object) }.unwrap_or_default();
    let url = request_url(flags & FLAG_SECURE != 0, &host, port, &path);
    let mut headers = Vec::new();
    if let Some(referrer) = unsafe { wide(referrer) } {
        headers.push(("Referer".to_string(), referrer));
    }
    let mut types = Vec::new();
    while !accept_types.is_null() {
        match unsafe { wide(*accept_types.add(types.len())) } {
            Some(kind) => types.push(kind),
            None => break,
        }
    }
    if !types.is_empty() {
        headers.push(("Accept".to_string(), types.join(", ")));
    }
    let follow_redirects = api == Api::WinHttp || flags & NO_AUTO_REDIRECT == 0;
    Ok(new_handle(api, Kind::Request, Some(parent), |state| {
        if api == Api::WinInet {
            state.security_flags |= flags & IGNORE_CERTIFICATES;
        }
        state.request = RequestState {
            method,
            url,
            headers,
            follow_redirects,
            ..RequestState::default()
        };
    }))
}

/// HTTP_QUERY_ and WINHTTP_QUERY_ numbers, which are the same, for headers.
fn header_name(info: u32) -> Option<&'static str> {
    const NAMES: [&str; 71] = [
        "Mime-Version",
        "Content-Type",
        "Content-Transfer-Encoding",
        "Content-ID",
        "Content-Description",
        "Content-Length",
        "Content-Language",
        "Allow",
        "Public",
        "Date",
        "Expires",
        "Last-Modified",
        "Message-ID",
        "URI",
        "Derived-From",
        "Cost",
        "Link",
        "Pragma",
        "",
        "",
        "",
        "",
        "",
        "Connection",
        "Accept",
        "Accept-Charset",
        "Accept-Encoding",
        "Accept-Language",
        "Authorization",
        "Content-Encoding",
        "Forwarded",
        "From",
        "If-Modified-Since",
        "Location",
        "Orig-URI",
        "Referer",
        "Retry-After",
        "Server",
        "Title",
        "User-Agent",
        "WWW-Authenticate",
        "Proxy-Authenticate",
        "Accept-Ranges",
        "Set-Cookie",
        "Cookie",
        "",
        "Refresh",
        "Content-Disposition",
        "Age",
        "Cache-Control",
        "Content-Base",
        "Content-Location",
        "Content-MD5",
        "Content-Range",
        "ETag",
        "Host",
        "If-Match",
        "If-None-Match",
        "If-Range",
        "If-Unmodified-Since",
        "Max-Forwards",
        "Proxy-Authorization",
        "Range",
        "Transfer-Encoding",
        "Upgrade",
        "Vary",
        "Via",
        "Warning",
        "Expect",
        "Proxy-Connection",
        "Unless-Modified-Since",
    ];
    NAMES
        .get(info as usize)
        .copied()
        .filter(|name| !name.is_empty())
}

const QUERY_VERSION: u32 = 18;
const QUERY_STATUS_CODE: u32 = 19;
const QUERY_STATUS_TEXT: u32 = 20;
const QUERY_RAW_HEADERS: u32 = 21;
const QUERY_RAW_HEADERS_CRLF: u32 = 22;
const QUERY_REQUEST_METHOD: u32 = 45;
const QUERY_CUSTOM: u32 = 65535;
const QUERY_FLAG_NUMBER64: u32 = 0x0800_0000;
const QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const QUERY_FLAG_SYSTEMTIME: u32 = 0x4000_0000;
const QUERY_FLAG_REQUEST_HEADERS: u32 = 0x8000_0000;

/// Answers HttpQueryInfo and WinHttpQueryHeaders, as text. `index` picks
/// between headers with the same name.
fn query_text(
    state: &RequestState,
    level: u32,
    custom: Option<&str>,
    index: u32,
) -> Result<String, u32> {
    let info = level & 0xffff;
    let only = |text: String| match index {
        0 => Ok(text),
        _ => Err(ERROR_HEADER_NOT_FOUND),
    };
    let nth = |headers: &[(String, String)], name: &str| {
        headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .nth(index as usize)
            .map(|(_, value)| value.clone())
            .ok_or(ERROR_HEADER_NOT_FOUND)
    };
    let name = match info {
        QUERY_CUSTOM => custom.ok_or(ERROR_INVALID_PARAMETER)?,
        _ => header_name(info).unwrap_or(""),
    };
    if level & QUERY_FLAG_REQUEST_HEADERS != 0 {
        return match info {
            QUERY_REQUEST_METHOD => only(state.method.clone()),
            QUERY_RAW_HEADERS_CRLF | QUERY_RAW_HEADERS => {
                let separator = if info == QUERY_RAW_HEADERS {
                    "\0"
                } else {
                    "\r\n"
                };
                let path = split_url(&state.url).map_or("/", |url| url.path);
                let mut text = format!("{} {path} HTTP/1.1{separator}", state.method);
                for (name, value) in &state.headers {
                    text.push_str(&format!("{name}: {value}{separator}"));
                }
                only(text + separator)
            }
            _ => nth(&state.headers, name),
        };
    }
    let response = state
        .response
        .as_ref()
        .ok_or(ERROR_INCORRECT_HANDLE_STATE)?;
    match info {
        QUERY_STATUS_CODE => only(response.status.to_string()),
        QUERY_STATUS_TEXT => only(response.reason.clone()),
        QUERY_VERSION => only(response.version.clone()),
        QUERY_REQUEST_METHOD => only(state.method.clone()),
        QUERY_RAW_HEADERS_CRLF | QUERY_RAW_HEADERS => {
            let separator = if info == QUERY_RAW_HEADERS {
                "\0"
            } else {
                "\r\n"
            };
            let mut text = format!(
                "{} {} {}{separator}",
                response.version, response.status, response.reason
            );
            for (name, value) in &response.headers {
                text.push_str(&format!("{name}: {value}{separator}"));
            }
            only(text + separator)
        }
        _ if name.is_empty() => Err(ERROR_HEADER_NOT_FOUND),
        _ => nth(&response.headers, name),
    }
}

/// Writes a header query's answer in the form the game asked for.
unsafe fn put_query(
    level: u32,
    text: String,
    buffer: *mut c_void,
    length: *mut u32,
) -> Result<(), u32> {
    if length.is_null() {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let number = || {
        let digits: String = text
            .trim()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse::<u64>().unwrap_or(0)
    };
    let bytes: Vec<u8> = if level & QUERY_FLAG_NUMBER64 != 0 {
        number().to_le_bytes().to_vec()
    } else if level & QUERY_FLAG_NUMBER != 0 {
        (number().min(u64::from(u32::MAX)) as u32)
            .to_le_bytes()
            .to_vec()
    } else if level & QUERY_FLAG_SYSTEMTIME != 0 {
        let time = http_date(&text).ok_or(ERROR_HEADER_NOT_FOUND)?;
        time.iter().flat_map(|part| part.to_le_bytes()).collect()
    } else {
        return unsafe { put_wide(&text, buffer.cast(), length) };
    };
    unsafe {
        if buffer.is_null() || (length.read_unaligned() as usize) < bytes.len() {
            length.write_unaligned(bytes.len() as u32);
            return Err(ERROR_INSUFFICIENT_BUFFER);
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.cast(), bytes.len());
        length.write_unaligned(bytes.len() as u32);
    }
    Ok(())
}

/// Writes UTF-16 text and a NUL, with the length in bytes, as WinHTTP and
/// WinINet do. The length returned leaves out the NUL, unless the buffer was
/// too small.
unsafe fn put_wide(text: &str, buffer: *mut u16, length: *mut u32) -> Result<(), u32> {
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let size = units.len() * 2;
    unsafe {
        if buffer.is_null() || (length.read_unaligned() as usize) < size {
            length.write_unaligned(size as u32);
            return Err(ERROR_INSUFFICIENT_BUFFER);
        }
        ptr::copy_nonoverlapping(units.as_ptr(), buffer, units.len());
        length.write_unaligned(size as u32 - 2);
    }
    Ok(())
}

/// Reads an HTTP date, in any of its three forms, as a SYSTEMTIME.
fn http_date(text: &str) -> Option<[u16; 8]> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let words: Vec<&str> = text
        .split([' ', ',', '-'])
        .filter(|word| !word.is_empty())
        .collect();
    let month = words.iter().find_map(|word| {
        let start = word.get(..3)?.to_ascii_lowercase();
        MONTHS.iter().position(|month| *month == start)
    })? as u32
        + 1;
    let mut clock = words
        .iter()
        .find(|word| word.contains(':'))?
        .split(':')
        .map(|part| part.parse::<u32>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    let numbers: Vec<u32> = words
        .iter()
        .filter(|word| !word.contains(':'))
        .filter_map(|word| word.parse().ok())
        .collect();
    let (day, year) = (*numbers.first()?, *numbers.get(1)?);
    let year = match year {
        0..70 => 2000 + year,
        70..100 => 1900 + year,
        _ => year,
    };
    let days = days_from_civil(i64::from(year), month, day);
    let weekday = (days + 4).rem_euclid(7);
    Some([
        year as u16,
        month as u16,
        weekday as u16,
        day as u16,
        hour as u16,
        minute as u16,
        second as u16,
        0,
    ])
}

/// Days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

// ---- WinHTTP ----

const WINHTTP_FLAG_ASYNC: u32 = 0x1000_0000;

pub unsafe extern "win64" fn WinHttpCheckPlatform() -> i32 {
    1
}

pub unsafe extern "win64" fn WinHttpOpen(
    agent: *const u16,
    _access: u32,
    _proxy: *const u16,
    _bypass: *const u16,
    flags: u32,
) -> usize {
    // macOS's own proxy settings apply.
    let agent = unsafe { wide(agent) };
    new_handle(Api::WinHttp, Kind::Session, None, |state| {
        state.agent = agent;
        state.asynchronous = flags & WINHTTP_FLAG_ASYNC != 0;
    })
}

pub unsafe extern "win64" fn WinHttpConnect(
    session: usize,
    server: *const u16,
    port: u16,
    _reserved: u32,
) -> usize {
    handle_result((|| {
        let parent = find_handle(session, Api::WinHttp, Some(Kind::Session))?;
        let host = unsafe { wide(server) }
            .filter(|host| !host.is_empty())
            .ok_or(ERROR_INVALID_PARAMETER)?;
        Ok(new_handle(
            Api::WinHttp,
            Kind::Connect,
            Some(parent),
            |state| {
                state.host = host;
                state.port = port;
            },
        ))
    })())
}

pub unsafe extern "win64" fn WinHttpOpenRequest(
    connect: usize,
    verb: *const u16,
    object: *const u16,
    _version: *const u16,
    referrer: *const u16,
    accept_types: *const *const u16,
    flags: u32,
) -> usize {
    handle_result(unsafe {
        open_request(
            Api::WinHttp,
            connect,
            verb,
            object,
            referrer,
            accept_types,
            flags,
        )
    })
}

pub unsafe extern "win64" fn WinHttpAddRequestHeaders(
    request: usize,
    headers: *const u16,
    length: u32,
    modifiers: u32,
) -> i32 {
    bool_result((|| {
        let request = find_handle(request, Api::WinHttp, Some(Kind::Request))?;
        let text = unsafe { wide_counted(headers, length) }.ok_or(ERROR_INVALID_PARAMETER)?;
        add_headers(&mut request.lock().request.headers, &text, modifiers)
    })())
}

pub unsafe extern "win64" fn WinHttpSendRequest(
    request: usize,
    headers: *const u16,
    headers_length: u32,
    optional: *const u8,
    optional_length: u32,
    _total_length: u32,
    context: usize,
) -> i32 {
    bool_result((|| {
        let request = find_handle(request, Api::WinHttp, Some(Kind::Request))?;
        let extra = match headers_length {
            0 => None,
            length => unsafe { wide_counted(headers, length) },
        };
        let asynchronous = {
            let mut state = request.lock();
            state.context = context;
            if let Some(extra) = extra {
                // WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE
                add_headers(&mut state.request.headers, &extra, 0xa000_0000)?;
            }
            state.request.body = match optional.is_null() {
                true => Vec::new(),
                false => {
                    unsafe { slice::from_raw_parts(optional, optional_length as usize) }.to_vec()
                }
            };
            state.asynchronous
        };
        // Waits until the request has gone, so connection problems show up
        // where Windows reports them. WinHttpReceiveResponse waits for the
        // response.
        let exchange = request.start();
        if !asynchronous {
            return exchange
                .sent()
                .map_err(|failure| failure.code(Api::WinHttp));
        }
        let handle = Arc::clone(&request);
        request.later(move || match exchange.sent() {
            Ok(()) => handle.notify(STATUS_SENDREQUEST_COMPLETE, null_mut(), 0),
            Err(failure) => handle.fail_async(API_SEND_REQUEST, failure),
        })
    })())
}

pub unsafe extern "win64" fn WinHttpReceiveResponse(request: usize, _reserved: *mut c_void) -> i32 {
    bool_result((|| {
        let request = find_handle(request, Api::WinHttp, Some(Kind::Request))?;
        let exchange = request.exchange()?;
        if !request.lock().asynchronous {
            let response = exchange
                .response()
                .map_err(|failure| failure.code(Api::WinHttp))?;
            request.lock().request.response = Some(response);
            return Ok(());
        }
        let handle = Arc::clone(&request);
        request.later(move || match exchange.response() {
            Ok(response) => {
                handle.lock().request.response = Some(response);
                handle.notify(STATUS_HEADERS_AVAILABLE, null_mut(), 0);
            }
            Err(failure) => handle.fail_async(API_RECEIVE_RESPONSE, failure),
        })
    })())
}

pub unsafe extern "win64" fn WinHttpQueryDataAvailable(request: usize, available: *mut u32) -> i32 {
    let available = available as usize;
    bool_result((|| {
        let request = find_handle(request, Api::WinHttp, Some(Kind::Request))?;
        let exchange = request.exchange()?;
        let write = move |count: u32| {
            if available != 0 {
                unsafe { (available as *mut u32).write_unaligned(count) };
            }
        };
        if !request.lock().asynchronous {
            let count = exchange
                .available()
                .map_err(|failure| failure.code(Api::WinHttp))?;
            write(count.min(u32::MAX as usize) as u32);
            return Ok(());
        }
        let handle = Arc::clone(&request);
        request.later(move || match exchange.available() {
            Ok(count) => {
                let mut count = count.min(u32::MAX as usize) as u32;
                write(count);
                handle.notify(STATUS_DATA_AVAILABLE, (&raw mut count).cast(), 4);
            }
            Err(failure) => handle.fail_async(API_QUERY_DATA_AVAILABLE, failure),
        })
    })())
}

pub unsafe extern "win64" fn WinHttpReadData(
    request: usize,
    buffer: *mut u8,
    to_read: u32,
    read: *mut u32,
) -> i32 {
    let (buffer, read) = (buffer as usize, read as usize);
    bool_result((|| {
        let request = find_handle(request, Api::WinHttp, Some(Kind::Request))?;
        if buffer == 0 && to_read > 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let exchange = request.exchange()?;
        let read_into = move || {
            let into = match buffer {
                0 => &mut [][..],
                _ => unsafe { slice::from_raw_parts_mut(buffer as *mut u8, to_read as usize) },
            };
            let count = exchange.read(into, false)? as u32;
            if read != 0 {
                unsafe { (read as *mut u32).write_unaligned(count) };
            }
            Ok(count)
        };
        if !request.lock().asynchronous {
            return read_into()
                .map(drop)
                .map_err(|failure: Failure| failure.code(Api::WinHttp));
        }
        let handle = Arc::clone(&request);
        request.later(move || match read_into() {
            Ok(count) => handle.notify(STATUS_READ_COMPLETE, buffer as *mut c_void, count),
            Err(failure) => handle.fail_async(API_READ_DATA, failure),
        })
    })())
}

pub unsafe extern "win64" fn WinHttpQueryHeaders(
    request: usize,
    level: u32,
    name: *const u16,
    buffer: *mut c_void,
    length: *mut u32,
    index: *mut u32,
) -> i32 {
    let custom = unsafe { wide(name) };
    bool_result(unsafe {
        query_headers(Api::WinHttp, request, level, custom, buffer, length, index)
    })
}

unsafe fn query_headers(
    api: Api,
    request: usize,
    level: u32,
    custom: Option<String>,
    buffer: *mut c_void,
    length: *mut u32,
    index: *mut u32,
) -> Result<(), u32> {
    let request = find_handle(request, api, Some(Kind::Request))?;
    let wanted = match index.is_null() {
        true => 0,
        false => unsafe { index.read_unaligned() },
    };
    let text = query_text(&request.lock().request, level, custom.as_deref(), wanted)?;
    unsafe { put_query(level, text, buffer, length) }?;
    if !index.is_null() {
        unsafe { index.write_unaligned(wanted + 1) };
    }
    Ok(())
}

pub unsafe extern "win64" fn WinHttpSetStatusCallback(
    handle: usize,
    callback: usize,
    notifications: u32,
    _reserved: usize,
) -> usize {
    match find_handle(handle, Api::WinHttp, None) {
        Ok(internet) => {
            let mut state = internet.lock();
            state.notifications = notifications;
            std::mem::replace(&mut state.callback, callback)
        }
        Err(code) => {
            set_last_error(code);
            // WINHTTP_INVALID_STATUS_CALLBACK
            usize::MAX
        }
    }
}

pub unsafe extern "win64" fn WinHttpCloseHandle(handle: usize) -> i32 {
    bool_result(close_handle(handle, Api::WinHttp))
}

/// URL_COMPONENTS on 64-bit Windows.
#[repr(C)]
pub struct UrlComponents {
    pub size: u32,
    pub scheme: *mut u16,
    pub scheme_length: u32,
    pub scheme_number: i32,
    pub host: *mut u16,
    pub host_length: u32,
    pub port: u16,
    pub user: *mut u16,
    pub user_length: u32,
    pub password: *mut u16,
    pub password_length: u32,
    pub path: *mut u16,
    pub path_length: u32,
    pub extra: *mut u16,
    pub extra_length: u32,
}

pub unsafe extern "win64" fn WinHttpCrackUrl(
    url: *const u16,
    length: u32,
    flags: u32,
    parts: *mut UrlComponents,
) -> i32 {
    bool_result(unsafe { crack_url(url, length, flags, parts) })
}

unsafe fn crack_url(
    url: *const u16,
    length: u32,
    flags: u32,
    parts: *mut UrlComponents,
) -> Result<(), u32> {
    const ICU_DECODE: u32 = 0x1000_0000;
    const ERROR_INVALID_URL: u32 = 12005;
    const ERROR_UNRECOGNIZED_SCHEME: u32 = 12006;
    if url.is_null() || parts.is_null() {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let units = unsafe {
        match length {
            0 => {
                let mut end = 0;
                while *url.add(end) != 0 {
                    end += 1;
                }
                slice::from_raw_parts(url, end)
            }
            length => slice::from_raw_parts(url, length as usize),
        }
    };
    let text = String::from_utf16(units).map_err(|_| ERROR_INVALID_URL)?;
    let split = split_url(&text).ok_or(ERROR_INVALID_URL)?;
    let number = match split.scheme.to_ascii_lowercase().as_str() {
        "http" => 1,
        "https" => 2,
        _ => return Err(ERROR_UNRECOGNIZED_SCHEME),
    };
    let parts = unsafe { &mut *parts };
    if parts.size as usize != size_of::<UrlComponents>() {
        return Err(ERROR_INVALID_PARAMETER);
    }
    parts.scheme_number = number;
    parts.port = split.port_or_default();
    let decode = flags & ICU_DECODE != 0;
    // Each part is wanted as a pointer into the URL, or copied into the
    // game's buffer, or not at all.
    let fill = |part: &str, pointer: &mut *mut u16, length: &mut u32| {
        if pointer.is_null() {
            if *length != 0 && part.is_empty() {
                *length = 0;
            } else if *length != 0 {
                // Parts are slices of the URL's text.
                let start = part.as_ptr() as usize - text.as_ptr() as usize;
                let offset = text[..start].encode_utf16().count();
                *pointer = unsafe { url.add(offset).cast_mut() };
                *length = part.encode_utf16().count() as u32;
            }
            return Ok(());
        }
        let value = if decode {
            percent_decode(part)
        } else {
            part.to_string()
        };
        let units: Vec<u16> = value.encode_utf16().collect();
        if units.len() >= *length as usize {
            *length = units.len() as u32 + 1;
            return Err(ERROR_INSUFFICIENT_BUFFER);
        }
        unsafe {
            ptr::copy_nonoverlapping(units.as_ptr(), *pointer, units.len());
            *pointer.add(units.len()) = 0;
        }
        *length = units.len() as u32;
        Ok(())
    };
    fill(split.scheme, &mut parts.scheme, &mut parts.scheme_length)?;
    fill(split.host, &mut parts.host, &mut parts.host_length)?;
    fill(split.user, &mut parts.user, &mut parts.user_length)?;
    fill(
        split.password,
        &mut parts.password,
        &mut parts.password_length,
    )?;
    fill(split.path, &mut parts.path, &mut parts.path_length)?;
    fill(split.extra, &mut parts.extra, &mut parts.extra_length)
}

// ---- WinINet ----

pub unsafe extern "win64" fn InternetOpenA(
    agent: *const c_char,
    _access: u32,
    _proxy: *const c_char,
    _bypass: *const c_char,
    _flags: u32,
) -> usize {
    let agent = unsafe { ansi(agent) };
    new_handle(Api::WinInet, Kind::Session, None, |state| {
        state.agent = agent
    })
}

pub unsafe extern "win64" fn InternetOpenW(
    agent: *const u16,
    _access: u32,
    _proxy: *const u16,
    _bypass: *const u16,
    _flags: u32,
) -> usize {
    let agent = unsafe { wide(agent) };
    new_handle(Api::WinInet, Kind::Session, None, |state| {
        state.agent = agent
    })
}

pub unsafe extern "win64" fn InternetConnectW(
    session: usize,
    server: *const u16,
    port: u16,
    _user: *const u16,
    _password: *const u16,
    _service: u32,
    _flags: u32,
    context: usize,
) -> usize {
    handle_result((|| {
        let parent = find_handle(session, Api::WinInet, Some(Kind::Session))?;
        let host = unsafe { wide(server) }
            .filter(|host| !host.is_empty())
            .ok_or(ERROR_INVALID_PARAMETER)?;
        Ok(new_handle(
            Api::WinInet,
            Kind::Connect,
            Some(parent),
            |state| {
                state.host = host;
                state.port = port;
                state.context = context;
            },
        ))
    })())
}

pub unsafe extern "win64" fn HttpOpenRequestW(
    connect: usize,
    verb: *const u16,
    object: *const u16,
    _version: *const u16,
    referrer: *const u16,
    accept_types: *const *const u16,
    flags: u32,
    context: usize,
) -> usize {
    handle_result((|| {
        let handle = unsafe {
            open_request(
                Api::WinInet,
                connect,
                verb,
                object,
                referrer,
                accept_types,
                flags,
            )
        }?;
        find_handle(handle, Api::WinInet, None)?.lock().context = context;
        Ok(handle)
    })())
}

pub unsafe extern "win64" fn HttpSendRequestExW(
    request: usize,
    buffers: *const u8,
    _buffers_out: *mut u8,
    _flags: u32,
    context: usize,
) -> i32 {
    bool_result((|| {
        let request = find_handle(request, Api::WinInet, Some(Kind::Request))?;
        let mut state = request.lock();
        state.context = context;
        state.request.body.clear();
        // INTERNET_BUFFERSW on 64-bit Windows, which can be chained.
        let mut buffer = buffers;
        while !buffer.is_null() {
            unsafe {
                let field = |offset: usize| buffer.add(offset);
                let headers = field(16).cast::<*const u16>().read_unaligned();
                let headers_length = field(24).cast::<u32>().read_unaligned();
                let data = field(32).cast::<*const u8>().read_unaligned();
                let data_length = field(40).cast::<u32>().read_unaligned();
                let length = if headers_length == 0 {
                    u32::MAX
                } else {
                    headers_length
                };
                if let Some(headers) = wide_counted(headers, length) {
                    add_headers(&mut state.request.headers, &headers, 0xa000_0000)?;
                }
                if !data.is_null() {
                    let data = slice::from_raw_parts(data, data_length as usize);
                    state.request.body.extend_from_slice(data);
                }
                buffer = field(8).cast::<*const u8>().read_unaligned();
            }
        }
        // The body is sent with the request, once HttpEndRequest says it's
        // all there.
        Ok(())
    })())
}

pub unsafe extern "win64" fn InternetWriteFile(
    handle: usize,
    buffer: *const u8,
    length: u32,
    written: *mut u32,
) -> i32 {
    bool_result((|| {
        let request = find_handle(handle, Api::WinInet, Some(Kind::Request))?;
        if buffer.is_null() && length > 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if length > 0 {
            let data = unsafe { slice::from_raw_parts(buffer, length as usize) };
            request.lock().request.body.extend_from_slice(data);
        }
        if !written.is_null() {
            unsafe { written.write_unaligned(length) };
        }
        Ok(())
    })())
}

pub unsafe extern "win64" fn HttpEndRequestW(
    request: usize,
    _buffers_out: *mut u8,
    _flags: u32,
    _context: usize,
) -> i32 {
    bool_result((|| {
        let request = find_handle(request, Api::WinInet, Some(Kind::Request))?;
        request
            .send_and_wait()
            .map_err(|failure| failure.code(Api::WinInet))
    })())
}

pub unsafe extern "win64" fn HttpQueryInfoW(
    request: usize,
    level: u32,
    buffer: *mut c_void,
    length: *mut u32,
    index: *mut u32,
) -> i32 {
    // HTTP_QUERY_CUSTOM's header name is in the buffer.
    let custom = match level & 0xffff == QUERY_CUSTOM {
        true => unsafe { wide(buffer.cast()) },
        false => None,
    };
    bool_result(unsafe {
        query_headers(Api::WinInet, request, level, custom, buffer, length, index)
    })
}

pub unsafe extern "win64" fn InternetReadFile(
    handle: usize,
    buffer: *mut u8,
    to_read: u32,
    read: *mut u32,
) -> i32 {
    bool_result((|| {
        let request = find_handle(handle, Api::WinInet, Some(Kind::Request))?;
        if read.is_null() || (buffer.is_null() && to_read > 0) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let exchange = request.exchange()?;
        let into = match buffer.is_null() {
            true => &mut [][..],
            false => unsafe { slice::from_raw_parts_mut(buffer, to_read as usize) },
        };
        let count = exchange
            .read(into, true)
            .map_err(|failure| failure.code(Api::WinInet))?;
        unsafe { read.write_unaligned(count as u32) };
        Ok(())
    })())
}

pub unsafe extern "win64" fn InternetOpenUrlA(
    session: usize,
    url: *const c_char,
    headers: *const c_char,
    headers_length: u32,
    flags: u32,
    context: usize,
) -> usize {
    const NO_AUTO_REDIRECT: u32 = 0x0020_0000;
    const IGNORE_CERTIFICATES: u32 = 0x1000 | 0x2000;
    handle_result((|| {
        let parent = find_handle(session, Api::WinInet, Some(Kind::Session))?;
        let url = unsafe { ansi(url) }.ok_or(ERROR_INVALID_PARAMETER)?;
        match split_url(&url).map(|url| url.scheme.to_ascii_lowercase()) {
            Some(scheme) if scheme == "http" || scheme == "https" => {}
            Some(_) => return Err(Failure::BadScheme.code(Api::WinInet)),
            None => return Err(Failure::InvalidUrl.code(Api::WinInet)),
        }
        let mut list = Vec::new();
        if let Some(text) = unsafe { ansi_counted(headers, headers_length) } {
            add_headers(&mut list, &text, 0xa000_0000)?;
        }
        let handle = new_handle(Api::WinInet, Kind::Request, Some(parent), |state| {
            state.context = context;
            state.security_flags |= flags & IGNORE_CERTIFICATES;
            state.request = RequestState {
                method: "GET".into(),
                url: escape_url(&url),
                headers: list,
                follow_redirects: flags & NO_AUTO_REDIRECT == 0,
                ..RequestState::default()
            };
        });
        let request = find_handle(handle, Api::WinInet, None)?;
        if let Err(failure) = request.send_and_wait() {
            let _ = close_handle(handle, Api::WinInet);
            return Err(failure.code(Api::WinInet));
        }
        Ok(handle)
    })())
}

pub unsafe extern "win64" fn InternetCloseHandle(handle: usize) -> i32 {
    bool_result(close_handle(handle, Api::WinInet))
}

const OPTION_CONNECT_TIMEOUT: u32 = 2;
const OPTION_CONNECT_RETRIES: u32 = 3;
const OPTION_SEND_TIMEOUT: u32 = 5;
const OPTION_RECEIVE_TIMEOUT: u32 = 6;
const OPTION_DATA_SEND_TIMEOUT: u32 = 7;
const OPTION_DATA_RECEIVE_TIMEOUT: u32 = 8;
const OPTION_HANDLE_TYPE: u32 = 9;
const OPTION_SECURITY_FLAGS: u32 = 31;
const OPTION_URL: u32 = 34;
const OPTION_USER_AGENT: u32 = 41;
const OPTION_CONTEXT_VALUE: u32 = 45;

pub unsafe extern "win64" fn InternetSetOptionW(
    handle: usize,
    option: u32,
    buffer: *const c_void,
    length: u32,
) -> i32 {
    bool_result((|| {
        // Options for every handle, such as the number of connections to a
        // server, don't matter here.
        if handle == 0 {
            return Ok(());
        }
        let internet = find_handle(handle, Api::WinInet, None)?;
        let dword = || match buffer.is_null() || length < 4 {
            true => Err(ERROR_INVALID_PARAMETER),
            false => Ok(unsafe { buffer.cast::<u32>().read_unaligned() }),
        };
        let mut state = internet.lock();
        match option {
            OPTION_CONNECT_TIMEOUT => state.connect_timeout = dword()?,
            OPTION_SEND_TIMEOUT | OPTION_DATA_SEND_TIMEOUT => state.send_timeout = dword()?,
            OPTION_RECEIVE_TIMEOUT | OPTION_DATA_RECEIVE_TIMEOUT => {
                state.receive_timeout = dword()?
            }
            OPTION_SECURITY_FLAGS => state.security_flags = dword()?,
            OPTION_CONTEXT_VALUE if !buffer.is_null() && length >= 8 => {
                state.context = unsafe { buffer.cast::<usize>().read_unaligned() };
            }
            OPTION_USER_AGENT => state.agent = unsafe { wide(buffer.cast()) },
            _ => log!("net: ignoring InternetSetOptionW option {option}"),
        }
        Ok(())
    })())
}

pub unsafe extern "win64" fn InternetQueryOptionW(
    handle: usize,
    option: u32,
    buffer: *mut c_void,
    length: *mut u32,
) -> i32 {
    // INTERNET_HANDLE_TYPE_INTERNET, _CONNECT_HTTP and _HTTP_REQUEST
    const HANDLE_TYPES: [u32; 3] = [1, 3, 13];
    const SECURITY_FLAG_SECURE: u32 = 0x1;
    bool_result((|| {
        if length.is_null() {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let internet = match handle {
            0 => None,
            handle => Some(find_handle(handle, Api::WinInet, None)?),
        };
        let defaults = HandleState {
            connect_timeout: 60_000,
            send_timeout: 30_000,
            receive_timeout: 30_000,
            ..HandleState::default()
        };
        let guard = internet.as_ref().map(|internet| internet.lock());
        let state = guard.as_deref().unwrap_or(&defaults);
        let secure = state.request.url.to_ascii_lowercase().starts_with("https:");
        let value: Vec<u8> = match option {
            OPTION_CONNECT_TIMEOUT => state.connect_timeout.to_le_bytes().to_vec(),
            OPTION_SEND_TIMEOUT | OPTION_DATA_SEND_TIMEOUT => {
                state.send_timeout.to_le_bytes().to_vec()
            }
            OPTION_RECEIVE_TIMEOUT | OPTION_DATA_RECEIVE_TIMEOUT => {
                state.receive_timeout.to_le_bytes().to_vec()
            }
            OPTION_CONNECT_RETRIES => 5u32.to_le_bytes().to_vec(),
            OPTION_SECURITY_FLAGS => {
                let flags = state.security_flags | if secure { SECURITY_FLAG_SECURE } else { 0 };
                flags.to_le_bytes().to_vec()
            }
            OPTION_HANDLE_TYPE => {
                let internet = internet.as_ref().ok_or(ERROR_INVALID_HANDLE)?;
                let index = internet.kind as usize;
                HANDLE_TYPES[index].to_le_bytes().to_vec()
            }
            OPTION_CONTEXT_VALUE => state.context.to_le_bytes().to_vec(),
            OPTION_URL => return unsafe { put_wide(&state.request.url, buffer.cast(), length) },
            OPTION_USER_AGENT => {
                let agent = state.agent.clone().unwrap_or_default();
                return unsafe { put_wide(&agent, buffer.cast(), length) };
            }
            _ => return Err(ERROR_INVALID_OPTION),
        };
        unsafe {
            if buffer.is_null() || (length.read_unaligned() as usize) < value.len() {
                length.write_unaligned(value.len() as u32);
                return Err(ERROR_INSUFFICIENT_BUFFER);
            }
            ptr::copy_nonoverlapping(value.as_ptr(), buffer.cast(), value.len());
            length.write_unaligned(value.len() as u32);
        }
        Ok(())
    })())
}

pub unsafe extern "win64" fn InternetGetConnectedState(flags: *mut u32, _reserved: u32) -> i32 {
    // INTERNET_CONNECTION_LAN, or INTERNET_CONNECTION_OFFLINE.
    let connected = has_network();
    if !flags.is_null() {
        unsafe { flags.write_unaligned(if connected { 0x2 } else { 0x20 }) };
    }
    i32::from(connected)
}

/// Whether this Mac has a network connection: a working interface, other
/// than loopback, with an address that isn't link-local.
fn has_network() -> bool {
    interfaces().iter().any(|interface| {
        interface.up
            && !interface.loopback
            && (interface
                .v4
                .iter()
                .any(|(address, _)| address[..2] != [169, 254])
                || interface.v6_routable)
    })
}

/// What kind of network port an interface is, from its media.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Media {
    /// No media, such as a tunnel or a bridge.
    #[default]
    None,
    Ethernet,
    WiFi,
}

/// One of this Mac's network interfaces, from `getifaddrs`.
#[derive(Default)]
struct Interface {
    name: String,
    index: u32,
    up: bool,
    loopback: bool,
    point_to_point: bool,
    /// IPv4 addresses and their masks.
    v4: Vec<([u8; 4], [u8; 4])>,
    /// Whether it has an IPv6 address that isn't link-local.
    v6_routable: bool,
    /// The hardware (MAC) address.
    hardware: Vec<u8>,
    media: Media,
}

/// This Mac's network interfaces, in the order macOS lists them.
fn interfaces() -> Vec<Interface> {
    const AF_LINK: c_int = 18;
    const IFF_POINTOPOINT: u32 = 0x10;
    let mut list = null_mut();
    if unsafe { sys::getifaddrs(&mut list) } != 0 {
        return Vec::new();
    }
    let mut found: Vec<Interface> = Vec::new();
    let mut entry = list;
    while let Some(item) = unsafe { entry.as_ref() } {
        entry = item.next;
        if item.name.is_null() {
            continue;
        }
        let name = unsafe { CStr::from_ptr(item.name) }
            .to_string_lossy()
            .into_owned();
        let at = match found.iter().position(|interface| interface.name == name) {
            Some(at) => at,
            None => {
                let up = sys::IFF_UP | sys::IFF_RUNNING;
                found.push(Interface {
                    up: item.flags & up == up,
                    loopback: item.flags & sys::IFF_LOOPBACK != 0,
                    point_to_point: item.flags & IFF_POINTOPOINT != 0,
                    name,
                    ..Interface::default()
                });
                found.len() - 1
            }
        };
        let interface = &mut found[at];
        let Some(address) = (unsafe { item.addr.as_ref() }) else {
            continue;
        };
        // The address starts with its length, then its family.
        let header = unsafe { slice::from_raw_parts(address, 2) };
        let length = usize::from(header[0]);
        let address = unsafe { slice::from_raw_parts(address, length.max(2)) };
        match c_int::from(header[1]) {
            sys::AF_INET if length >= 8 => {
                let mut mask = [0u8; 4];
                if let Some(netmask) = unsafe { item.netmask.as_ref() } {
                    // The mask can be shorter than a whole sockaddr_in.
                    let length = usize::from(*netmask).clamp(4, 8);
                    let netmask = unsafe { slice::from_raw_parts(netmask, length) };
                    mask[..length - 4].copy_from_slice(&netmask[4..length]);
                }
                let mut v4 = [0u8; 4];
                v4.copy_from_slice(&address[4..8]);
                interface.v4.push((v4, mask));
            }
            sys::AF_INET6 if length >= 24 => {
                interface.v6_routable |= !(address[8] == 0xfe && address[9] & 0xc0 == 0x80);
            }
            // A sockaddr_dl: its index, then the name's and the address's
            // lengths, then the name and the address.
            AF_LINK if length >= 8 => {
                interface.index = u32::from(u16::from_ne_bytes([address[2], address[3]]));
                let (name, size) = (usize::from(address[5]), usize::from(address[6]));
                if let Some(hardware) = address.get(8 + name..8 + name + size) {
                    interface.hardware = hardware.to_vec();
                }
            }
            _ => {}
        }
    }
    unsafe { sys::freeifaddrs(list) };
    for interface in &mut found {
        interface.media = media(&interface.name);
    }
    found
}

/// An interface's kind of media, from SIOCGIFMEDIA.
fn media(name: &str) -> Media {
    /// _IOWR('i', 56, struct ifmediareq), which is 44 bytes.
    const SIOCGIFMEDIA: u64 = 0xC02C_6938;
    const IFM_NMASK: i32 = 0xE0;
    const IFM_TMASK: i32 = 0x1F;
    const IFM_ETHER: i32 = 0x20;
    const IFM_IEEE80211: i32 = 0x80;
    /// A port that can't have media, such as the Mac's own USB network.
    const IFM_NONE: i32 = 2;
    /// struct ifmediareq, which macOS packs to 4 bytes.
    #[repr(C, packed(4))]
    struct MediaRequest {
        name: [u8; 16],
        current: i32,
        mask: i32,
        status: i32,
        active: i32,
        count: i32,
        list: *mut i32,
    }
    if name.len() >= 16 {
        return Media::None;
    }
    let mut request = MediaRequest {
        name: [0; 16],
        current: 0,
        mask: 0,
        status: 0,
        active: 0,
        count: 0,
        list: null_mut(),
    };
    request.name[..name.len()].copy_from_slice(name.as_bytes());
    let fd = unsafe { sys::socket(sys::AF_INET, sys::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Media::None;
    }
    let result = unsafe { sys::ioctl(fd, SIOCGIFMEDIA, &raw mut request) };
    unsafe { sys::close(fd) };
    if result != 0 {
        return Media::None;
    }
    let current = request.current;
    if current & IFM_TMASK == IFM_NONE {
        return Media::None;
    }
    match current & IFM_NMASK {
        IFM_ETHER => Media::Ethernet,
        IFM_IEEE80211 => Media::WiFi,
        _ => Media::None,
    }
}

/// The IPv4 default gateway of each interface that has one, by its index,
/// from the routing table.
fn default_gateways() -> Vec<(u32, [u8; 4])> {
    const CTL_NET: c_int = 4;
    const PF_ROUTE: c_int = 17;
    const NET_RT_FLAGS: c_int = 2;
    const RTF_GATEWAY: c_int = 0x2;
    unsafe extern "C" {
        fn sysctl(
            name: *const c_int,
            count: u32,
            old: *mut u8,
            old_size: *mut usize,
            new: *const u8,
            new_size: usize,
        ) -> c_int;
    }
    let name = [
        CTL_NET,
        PF_ROUTE,
        0,
        sys::AF_INET,
        NET_RT_FLAGS,
        RTF_GATEWAY,
    ];
    let mut table = Vec::new();
    // The table can grow between the two calls.
    for _ in 0..4 {
        let mut size = 0;
        if unsafe { sysctl(name.as_ptr(), 6, null_mut(), &mut size, null(), 0) } != 0 {
            return Vec::new();
        }
        size += size / 2 + 1024;
        table = vec![0u8; size];
        if unsafe { sysctl(name.as_ptr(), 6, table.as_mut_ptr(), &mut size, null(), 0) } == 0 {
            table.truncate(size);
            break;
        }
        table.clear();
    }
    default_routes(&table)
}

/// The size of a struct rt_msghdr, which a route's addresses follow.
pub const ROUTE_HEADER: usize = 92;

/// The interface index and gateway of each IPv4 default route in `table`,
/// a list of rt_msghdr messages, one for each interface. A default route
/// goes to 0.0.0.0 with a netmask of 0. A route to 0.0.0.0 with another
/// netmask, or with none, which makes it a host route, isn't one.
pub fn default_routes(table: &[u8]) -> Vec<(u32, [u8; 4])> {
    const RTA_DST: i32 = 0x1;
    const RTA_GATEWAY: i32 = 0x2;
    const RTA_NETMASK: i32 = 0x4;
    const HEADER: usize = ROUTE_HEADER;
    let read_u16 = |at: usize, bytes: &[u8]| u16::from_ne_bytes([bytes[at], bytes[at + 1]]);
    let mut gateways = Vec::new();
    let mut at = 0;
    while at + HEADER <= table.len() {
        let length = usize::from(read_u16(at, table));
        if length < HEADER || at + length > table.len() {
            break;
        }
        let message = &table[at..at + length];
        at += length;
        let index = u32::from(read_u16(4, message));
        let addresses = i32::from_ne_bytes(message[12..16].try_into().unwrap_or_default());
        // Each address is a sockaddr, rounded up to 4 bytes.
        let mut offset = HEADER;
        let mut destination = None;
        let mut gateway = None;
        let mut netmask = None;
        for bit in [RTA_DST, RTA_GATEWAY, RTA_NETMASK] {
            if addresses & bit == 0 {
                continue;
            }
            let Some(&size) = message.get(offset) else {
                break;
            };
            let size = usize::from(size);
            let address = message.get(offset..offset + size.max(2));
            offset += if size == 0 {
                4
            } else {
                size.next_multiple_of(4)
            };
            let v4 = address
                .filter(|address| address.len() >= 8 && c_int::from(address[1]) == sys::AF_INET)
                .map(|address| [address[4], address[5], address[6], address[7]]);
            match bit {
                RTA_DST => destination = v4,
                RTA_GATEWAY => gateway = v4,
                // A mask leaves out its family and its trailing zeros, so
                // a mask of 0 can have no bytes at all.
                _ => {
                    netmask = address.map(|address| {
                        let mask = address.iter().take(size).skip(4).take(4);
                        mask.into_iter().all(|&byte| byte == 0)
                    })
                }
            }
        }
        if destination == Some([0; 4])
            && netmask == Some(true)
            && let Some(gateway) = gateway
            && !gateways.iter().any(|&(other, _)| other == index)
        {
            gateways.push((index, gateway));
        }
    }
    gateways
}

// ---- iphlpapi ----
//
// The game's online code loads iphlpapi.dll when it starts, for these two.
// Windows always has it.

const NO_ERROR: u32 = 0;
const ERROR_BUFFER_OVERFLOW: u32 = 111;
const ERROR_NO_DATA: u32 = 232;

/// The size of a MIB_IPADDRROW.
const IP_ADDR_ROW: usize = 24;

/// Lists the IPv4 addresses, like Windows, with loopback's too. `order` sorts
/// them by address.
pub unsafe extern "win64" fn GetIpAddrTable(table: *mut u8, size: *mut u32, order: i32) -> u32 {
    if size.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    let mut rows: Vec<(u32, [u8; 4], [u8; 4])> = Vec::new();
    for interface in interfaces().iter().filter(|interface| interface.up) {
        for &(address, mask) in &interface.v4 {
            rows.push((interface.index, address, mask));
        }
    }
    if order != 0 {
        rows.sort_by_key(|&(_, address, _)| u32::from_be_bytes(address));
    }
    let needed = 4 + rows.len() * IP_ADDR_ROW;
    // A null table only asks for the size, which can be anything.
    let fits = !table.is_null() && unsafe { size.read_unaligned() } as usize >= needed;
    unsafe { size.write_unaligned(needed as u32) };
    if !fits {
        return ERROR_INSUFFICIENT_BUFFER;
    }
    let mut bytes = (rows.len() as u32).to_le_bytes().to_vec();
    for (index, address, mask) in rows {
        bytes.extend_from_slice(&address);
        bytes.extend_from_slice(&index.to_le_bytes());
        bytes.extend_from_slice(&mask);
        // The broadcast address's low bit, the largest datagram, and
        // MIB_IPADDR_PRIMARY.
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&0xffffu32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 1, 0]);
    }
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), table, bytes.len()) };
    NO_ERROR
}

/// The size of an IP_ADAPTER_INFO, and where its fields are.
const ADAPTER_INFO: usize = 704;
const ADAPTER_NAME: usize = 12;
const ADAPTER_DESCRIPTION: usize = 272;
const ADAPTER_ADDRESS_LENGTH: usize = 404;
const ADAPTER_INDEX: usize = 416;
const ADAPTER_ADDRESSES: usize = 440;
/// GatewayList, DhcpServer, then after HaveWins, the two WINS servers.
const ADAPTER_OTHER_LISTS: [usize; 4] = [488, 536, 592, 640];
/// The size of an IP_ADDR_STRING: the next one, then the address and the
/// mask as text, and a context number.
const ADDR_STRING: usize = 48;
/// MIB_IF_TYPE_ETHERNET, MIB_IF_TYPE_PPP and IF_TYPE_IEEE80211.
const IF_TYPE_ETHERNET: u32 = 6;
const IF_TYPE_PPP: u32 = 23;
const IF_TYPE_WIFI: u32 = 71;

/// Fills in an IP_ADDR_STRING, without its link to the next one.
fn put_addr_string(entry: &mut [u8], address: [u8; 4], mask: [u8; 4]) {
    let dotted = |bytes: [u8; 4]| std::net::Ipv4Addr::from(bytes).to_string();
    let (address, mask) = (dotted(address), dotted(mask));
    entry[8..8 + address.len()].copy_from_slice(address.as_bytes());
    entry[24..24 + mask.len()].copy_from_slice(mask.as_bytes());
}

/// The adapters Windows would list: those with an IPv4 address, and network
/// ports that could have one but aren't connected, which Windows lists with
/// 0.0.0.0. Not loopback.
fn adapters() -> Vec<Interface> {
    interfaces()
        .into_iter()
        .filter(|interface| {
            !interface.loopback
                && (!interface.v4.is_empty()
                    || (interface.hardware.len() == 6 && interface.media != Media::None))
        })
        .collect()
}

/// Lists the network adapters, without loopback, like Windows. Each one has
/// all its IPv4 addresses, its default gateway and its kind.
pub unsafe extern "win64" fn GetAdaptersInfo(info: *mut u8, size: *mut u32) -> u32 {
    if size.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    let adapters = adapters();
    if adapters.is_empty() {
        return ERROR_NO_DATA;
    }
    // More addresses than the first go after the adapters.
    let extra: usize = adapters
        .iter()
        .map(|adapter| adapter.v4.len().saturating_sub(1))
        .sum();
    let needed = adapters.len() * ADAPTER_INFO + extra * ADDR_STRING;
    // A null buffer only asks for the size, which can be anything.
    let fits = !info.is_null() && unsafe { size.read_unaligned() } as usize >= needed;
    unsafe { size.write_unaligned(needed as u32) };
    if !fits {
        return ERROR_BUFFER_OVERFLOW;
    }
    let gateways = default_gateways();
    let base = info as usize;
    let mut bytes = vec![0u8; needed];
    let mut next_extra = adapters.len() * ADAPTER_INFO;
    for (i, adapter) in adapters.iter().enumerate() {
        let at = i * ADAPTER_INFO;
        if i + 1 < adapters.len() {
            let next = base + at + ADAPTER_INFO;
            bytes[at..at + 8].copy_from_slice(&next.to_le_bytes());
        }
        let entry = &mut bytes[at..at + ADAPTER_INFO];
        entry[8..12].copy_from_slice(&adapter.index.to_le_bytes());
        // Windows names adapters with a GUID.
        let name = format!("{{4A55534F-4E4D-4143-0000-{:012X}}}", adapter.index);
        entry[ADAPTER_NAME..ADAPTER_NAME + name.len()].copy_from_slice(name.as_bytes());
        let description = &adapter.name.as_bytes()[..adapter.name.len().min(127)];
        entry[ADAPTER_DESCRIPTION..ADAPTER_DESCRIPTION + description.len()]
            .copy_from_slice(description);
        let hardware = &adapter.hardware[..adapter.hardware.len().min(8)];
        entry[ADAPTER_ADDRESS_LENGTH..ADAPTER_ADDRESS_LENGTH + 4]
            .copy_from_slice(&(hardware.len() as u32).to_le_bytes());
        entry[ADAPTER_ADDRESS_LENGTH + 4..ADAPTER_ADDRESS_LENGTH + 4 + hardware.len()]
            .copy_from_slice(hardware);
        let kind = match adapter.media {
            Media::WiFi => IF_TYPE_WIFI,
            _ if adapter.point_to_point => IF_TYPE_PPP,
            _ => IF_TYPE_ETHERNET,
        };
        entry[ADAPTER_INDEX..ADAPTER_INDEX + 4].copy_from_slice(&adapter.index.to_le_bytes());
        entry[ADAPTER_INDEX + 4..ADAPTER_INDEX + 8].copy_from_slice(&kind.to_le_bytes());
        let (first, more) = match adapter.v4.split_first() {
            Some((first, more)) => (*first, more),
            None => (([0; 4], [0; 4]), &[][..]),
        };
        put_addr_string(&mut entry[ADAPTER_ADDRESSES..], first.0, first.1);
        let gateway = gateways
            .iter()
            .find(|&&(index, _)| index == adapter.index)
            .map_or([0; 4], |&(_, gateway)| gateway);
        for (n, list) in ADAPTER_OTHER_LISTS.into_iter().enumerate() {
            let address = if n == 0 { gateway } else { [0; 4] };
            put_addr_string(&mut entry[list..], address, [0; 4]);
        }
        // Chain the rest of the addresses after the first.
        let mut link = at + ADAPTER_ADDRESSES;
        for &(address, mask) in more {
            let next = base + next_extra;
            bytes[link..link + 8].copy_from_slice(&next.to_le_bytes());
            put_addr_string(
                &mut bytes[next_extra..next_extra + ADDR_STRING],
                address,
                mask,
            );
            link = next_extra;
            next_extra += ADDR_STRING;
        }
    }
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), info, bytes.len()) };
    NO_ERROR
}

// ---- crypt32 ----

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecCertificateCreateWithData(allocator: Id, data: Id) -> Id;
    fn SecCertificateCopyData(certificate: Id) -> Id;
    fn SecPolicyCreateBasicX509() -> Id;
    fn SecPolicyCreateSSL(server: bool, hostname: Id) -> Id;
    fn SecTrustCreateWithCertificates(certificates: Id, policies: Id, trust: *mut Id) -> i32;
    fn SecTrustSetVerifyDate(trust: Id, date: Id) -> i32;
    fn SecTrustEvaluateWithError(trust: Id, error: *mut Id) -> bool;
    fn SecTrustCopyCertificateChain(trust: Id) -> Id;
    fn SecTrustCopyResult(trust: Id) -> Id;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreate(allocator: Id, bytes: *const u8, length: isize) -> Id;
    fn CFDataGetLength(data: Id) -> isize;
    fn CFDataGetBytePtr(data: Id) -> *const u8;
    fn CFArrayCreate(
        allocator: Id,
        values: *const Id,
        count: isize,
        callbacks: *const c_void,
    ) -> Id;
    fn CFArrayGetCount(array: Id) -> isize;
    fn CFArrayGetValueAtIndex(array: Id, index: isize) -> Id;
    fn CFDateCreate(allocator: Id, seconds_since_2001: f64) -> Id;
    static kCFTypeArrayCallBacks: c_void;
}

const E_INVALIDARG: u32 = 0x8007_0057;
const CRYPT_E_ASN1_BADTAG: u32 = 0x8009_310b;
const CRYPT_E_EXISTS: u32 = 0x8009_2005;
pub const CERT_E_EXPIRED: u32 = 0x800b_0101;
pub const CERT_E_UNTRUSTEDROOT: u32 = 0x800b_0109;
pub const CERT_E_CHAINING: u32 = 0x800b_010a;
pub const CERT_E_CN_NO_MATCH: u32 = 0x800b_010f;
pub const CERT_E_WRONG_USAGE: u32 = 0x800b_0110;
pub const CERT_E_INVALID_POLICY: u32 = 0x800b_0113;
pub const CERT_E_INVALID_NAME: u32 = 0x800b_0114;
pub const TRUST_E_BASIC_CONSTRAINTS: u32 = 0x8009_6019;
pub const CRYPT_E_REVOKED: u32 = 0x8009_2010;
pub const TRUST_E_CERT_SIGNATURE: u32 = 0x8009_6004;

pub const CERT_TRUST_IS_NOT_TIME_VALID: u32 = 0x1;
pub const CERT_TRUST_IS_REVOKED: u32 = 0x4;
pub const CERT_TRUST_IS_NOT_SIGNATURE_VALID: u32 = 0x8;
pub const CERT_TRUST_IS_NOT_VALID_FOR_USAGE: u32 = 0x10;
pub const CERT_TRUST_IS_UNTRUSTED_ROOT: u32 = 0x20;
pub const CERT_TRUST_INVALID_EXTENSION: u32 = 0x100;
pub const CERT_TRUST_INVALID_BASIC_CONSTRAINTS: u32 = 0x400;
pub const CERT_TRUST_INVALID_NAME_CONSTRAINTS: u32 = 0x800;
pub const CERT_TRUST_IS_PARTIAL_CHAIN: u32 = 0x1_0000;
const CERT_TRUST_HAS_NAME_MATCH_ISSUER: u32 = 0x4;
const CERT_TRUST_IS_SELF_SIGNED: u32 = 0x8;
const CERT_TRUST_HAS_PREFERRED_ISSUER: u32 = 0x100;

/// CRYPT_INTEGER_BLOB and the other blobs.
#[repr(C)]
pub struct Blob {
    pub length: u32,
    pub data: *const u8,
}

/// CRYPT_BIT_STRING_BLOB
#[repr(C)]
pub struct BitBlob {
    pub length: u32,
    pub data: *const u8,
    pub unused_bits: u32,
}

/// CRYPT_ALGORITHM_IDENTIFIER
#[repr(C)]
pub struct Algorithm {
    pub oid: *const c_char,
    pub parameters: Blob,
}

/// CERT_PUBLIC_KEY_INFO
#[repr(C)]
pub struct PublicKeyInfo {
    pub algorithm: Algorithm,
    pub key: BitBlob,
}

/// CERT_EXTENSION
#[repr(C)]
pub struct CertExtension {
    pub oid: *const c_char,
    pub critical: i32,
    pub value: Blob,
}

/// FILETIME: 100 ns steps since 1601.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FileTime {
    pub low: u32,
    pub high: u32,
}

/// CERT_INFO: a certificate, read.
#[repr(C)]
pub struct CertInfo {
    pub version: u32,
    pub serial: Blob,
    pub signature_algorithm: Algorithm,
    pub issuer: Blob,
    pub not_before: FileTime,
    pub not_after: FileTime,
    pub subject: Blob,
    pub public_key: PublicKeyInfo,
    pub issuer_unique_id: BitBlob,
    pub subject_unique_id: BitBlob,
    pub extension_count: u32,
    pub extensions: *const CertExtension,
}

/// CERT_CONTEXT
#[repr(C)]
pub struct CertContext {
    pub encoding: u32,
    pub encoded: *const u8,
    pub encoded_length: u32,
    pub info: *const CertInfo,
    pub store: usize,
}

/// What a certificate's DER holds, as ranges of it.
struct Parsed {
    version: u32,
    serial: Range<usize>,
    signature: (String, Range<usize>),
    issuer: Range<usize>,
    not_before: i64,
    not_after: i64,
    subject: Range<usize>,
    key_algorithm: (String, Range<usize>),
    key: (Range<usize>, u32),
    issuer_id: Option<(Range<usize>, u32)>,
    subject_id: Option<(Range<usize>, u32)>,
    extensions: Vec<(String, bool, Range<usize>)>,
}

/// A certificate, with its CERT_CONTEXT first so a pointer to one is a
/// pointer to the other.
#[repr(C)]
struct Certificate {
    context: CertContext,
    references: AtomicUsize,
    info: CertInfo,
    der: Vec<u8>,
    serial: Vec<u8>,
    oids: Vec<CString>,
    extensions: Vec<CertExtension>,
    parsed: Parsed,
    /// The SecCertificate, or null if macOS couldn't read it.
    sec: usize,
}

// Raw pointers into the certificate's own data, which never changes.
unsafe impl Send for Certificate {}
unsafe impl Sync for Certificate {}

/// The certificates that exist, by address.
static CERTIFICATES: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());

/// Reads DER, the encoding certificates use.
struct Der<'a>(&'a [u8]);

impl<'a> Der<'a> {
    /// The next element's tag, contents and whole encoding.
    fn next(&mut self) -> Option<(u8, &'a [u8], &'a [u8])> {
        let data = self.0;
        let tag = *data.first()?;
        if tag & 0x1f == 0x1f {
            return None;
        }
        let first = usize::from(*data.get(1)?);
        let (length, header) = if first < 0x80 {
            (first, 2)
        } else {
            let count = first & 0x7f;
            if count == 0 || count > 4 {
                return None;
            }
            let mut length = 0;
            for index in 0..count {
                length = length << 8 | usize::from(*data.get(2 + index)?);
            }
            (length, 2 + count)
        };
        let end = header.checked_add(length)?;
        if end > data.len() {
            return None;
        }
        self.0 = &data[end..];
        Some((tag, &data[header..end], &data[..end]))
    }

    fn expect(&mut self, tag: u8) -> Option<(&'a [u8], &'a [u8])> {
        let (found, contents, whole) = self.next()?;
        (found == tag).then_some((contents, whole))
    }

    fn peek(&self) -> Option<u8> {
        self.0.first().copied()
    }
}

/// An OBJECT IDENTIFIER's dotted text, such as "2.5.29.17".
fn oid_text(contents: &[u8]) -> Option<String> {
    let (&first, rest) = contents.split_first()?;
    let top = (first / 40).min(2);
    let mut parts = vec![u64::from(top), u64::from(first - top * 40)];
    let mut value = 0u64;
    for &byte in rest {
        value = value.checked_mul(128)? | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            parts.push(value);
            value = 0;
        }
    }
    Some(
        parts
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join("."),
    )
}

/// UTCTime or GeneralizedTime, as seconds since 1970.
fn der_time(tag: u8, contents: &[u8]) -> Option<i64> {
    let text = std::str::from_utf8(contents).ok()?;
    let digits = text.trim_end_matches('Z');
    let (year, rest) = match tag {
        0x17 => {
            let year: i64 = digits.get(..2)?.parse().ok()?;
            (
                if year < 50 { 2000 + year } else { 1900 + year },
                &digits[2..],
            )
        }
        0x18 => (digits.get(..4)?.parse().ok()?, &digits[4..]),
        _ => return None,
    };
    let field = |at: usize| -> Option<u32> { rest.get(at..at + 2)?.parse().ok() };
    let seconds = field(8).unwrap_or(0);
    let days = days_from_civil(year, field(0)?, field(2)?);
    Some(
        days * 86400 + i64::from(field(4)?) * 3600 + i64::from(field(6)?) * 60 + i64::from(seconds),
    )
}

fn file_time(unix: i64) -> FileTime {
    let steps = (unix + 11_644_473_600).max(0) as u64 * 10_000_000;
    FileTime {
        low: steps as u32,
        high: (steps >> 32) as u32,
    }
}

fn unix_time(time: FileTime) -> i64 {
    let steps = u64::from(time.high) << 32 | u64::from(time.low);
    (steps / 10_000_000) as i64 - 11_644_473_600
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

fn parse_certificate(der: &[u8]) -> Option<Parsed> {
    let range = |part: &[u8]| {
        let start = part.as_ptr() as usize - der.as_ptr() as usize;
        start..start + part.len()
    };
    let algorithm = |reader: &mut Der| -> Option<(String, Range<usize>)> {
        let (contents, _) = reader.expect(0x30)?;
        let mut inner = Der(contents);
        let (oid, _) = inner.expect(0x06)?;
        let parameters = inner.next().map_or(0..0, |(_, _, whole)| range(whole));
        Some((oid_text(oid)?, parameters))
    };
    let bits = |contents: &[u8]| {
        let (&unused, bits) = contents.split_first()?;
        Some((range(bits), u32::from(unused)))
    };
    let (certificate, _) = Der(der).expect(0x30)?;
    let (tbs, _) = Der(certificate).expect(0x30)?;
    let mut tbs = Der(tbs);
    let version = match tbs.peek() {
        Some(0xa0) => {
            let (explicit, _) = tbs.expect(0xa0)?;
            let (number, _) = Der(explicit).expect(0x02)?;
            u32::from(*number.last()?)
        }
        _ => 0,
    };
    let (serial, _) = tbs.expect(0x02)?;
    let signature = algorithm(&mut tbs)?;
    let (_, issuer) = tbs.expect(0x30)?;
    let (validity, _) = tbs.expect(0x30)?;
    let mut validity = Der(validity);
    let (tag, contents, _) = validity.next()?;
    let not_before = der_time(tag, contents)?;
    let (tag, contents, _) = validity.next()?;
    let not_after = der_time(tag, contents)?;
    let (_, subject) = tbs.expect(0x30)?;
    let (key_info, _) = tbs.expect(0x30)?;
    let mut key_info = Der(key_info);
    let key_algorithm = algorithm(&mut key_info)?;
    let (key, _) = key_info.expect(0x03)?;
    let mut parsed = Parsed {
        version,
        serial: range(serial),
        signature,
        issuer: range(issuer),
        not_before,
        not_after,
        subject: range(subject),
        key_algorithm,
        key: bits(key)?,
        issuer_id: None,
        subject_id: None,
        extensions: Vec::new(),
    };
    while let Some((tag, contents, _)) = tbs.next() {
        match tag {
            0x81 => parsed.issuer_id = bits(contents),
            0x82 => parsed.subject_id = bits(contents),
            0xa3 => {
                let (list, _) = Der(contents).expect(0x30)?;
                let mut list = Der(list);
                while let Some((contents, _)) = list.expect(0x30) {
                    let mut extension = Der(contents);
                    let (oid, _) = extension.expect(0x06)?;
                    let critical = match extension.peek() {
                        Some(0x01) => extension.expect(0x01)?.0.first() != Some(&0),
                        _ => false,
                    };
                    let (value, _) = extension.expect(0x04)?;
                    parsed
                        .extensions
                        .push((oid_text(oid)?, critical, range(value)));
                }
            }
            _ => {}
        }
    }
    Some(parsed)
}

/// Makes a certificate from its DER, with one reference for the caller.
fn new_certificate(der: &[u8], store: usize) -> Result<*mut Certificate, u32> {
    let parsed = parse_certificate(der).ok_or(CRYPT_E_ASN1_BADTAG)?;
    let sec = unsafe {
        let data = CFDataCreate(null_mut(), der.as_ptr(), der.len() as isize);
        let certificate = SecCertificateCreateWithData(null_mut(), data);
        CFRelease(data);
        certificate as usize
    };
    let mut serial = der[parsed.serial.clone()].to_vec();
    // Windows keeps integers least significant byte first.
    serial.reverse();
    let mut certificate = Box::new(Certificate {
        context: CertContext {
            encoding: 0,
            encoded: null(),
            encoded_length: 0,
            info: null(),
            store,
        },
        references: AtomicUsize::new(1),
        info: CertInfo {
            version: parsed.version,
            serial: Blob {
                length: 0,
                data: null(),
            },
            signature_algorithm: Algorithm {
                oid: null(),
                parameters: Blob {
                    length: 0,
                    data: null(),
                },
            },
            issuer: Blob {
                length: 0,
                data: null(),
            },
            not_before: file_time(parsed.not_before),
            not_after: file_time(parsed.not_after),
            subject: Blob {
                length: 0,
                data: null(),
            },
            public_key: PublicKeyInfo {
                algorithm: Algorithm {
                    oid: null(),
                    parameters: Blob {
                        length: 0,
                        data: null(),
                    },
                },
                key: BitBlob {
                    length: 0,
                    data: null(),
                    unused_bits: 0,
                },
            },
            issuer_unique_id: BitBlob {
                length: 0,
                data: null(),
                unused_bits: 0,
            },
            subject_unique_id: BitBlob {
                length: 0,
                data: null(),
                unused_bits: 0,
            },
            extension_count: 0,
            extensions: null(),
        },
        der: der.to_vec(),
        serial,
        oids: Vec::new(),
        extensions: Vec::new(),
        parsed,
        sec,
    });
    // Everything points into the certificate's own data, which stays put now
    // that it's boxed.
    let base = certificate.der.as_ptr();
    let blob = |range: &Range<usize>| Blob {
        length: range.len() as u32,
        data: if range.is_empty() {
            null()
        } else {
            unsafe { base.add(range.start) }
        },
    };
    let bit_blob = |bits: &Option<(Range<usize>, u32)>| match bits {
        Some((range, unused_bits)) => BitBlob {
            length: range.len() as u32,
            data: unsafe { base.add(range.start) },
            unused_bits: *unused_bits,
        },
        None => BitBlob {
            length: 0,
            data: null(),
            unused_bits: 0,
        },
    };
    let parsed = &certificate.parsed;
    let mut oids: Vec<CString> = [&parsed.signature.0, &parsed.key_algorithm.0]
        .into_iter()
        .chain(parsed.extensions.iter().map(|(oid, _, _)| oid))
        .map(|oid| CString::new(oid.as_str()).unwrap_or_default())
        .collect();
    let extensions: Vec<CertExtension> = parsed
        .extensions
        .iter()
        .zip(&oids[2..])
        .map(|((_, critical, value), oid)| CertExtension {
            oid: oid.as_ptr(),
            critical: i32::from(*critical),
            value: blob(value),
        })
        .collect();
    let info = CertInfo {
        version: parsed.version,
        serial: Blob {
            length: certificate.serial.len() as u32,
            data: certificate.serial.as_ptr(),
        },
        signature_algorithm: Algorithm {
            oid: oids[0].as_ptr(),
            parameters: blob(&parsed.signature.1),
        },
        issuer: blob(&parsed.issuer),
        not_before: file_time(parsed.not_before),
        not_after: file_time(parsed.not_after),
        subject: blob(&parsed.subject),
        public_key: PublicKeyInfo {
            algorithm: Algorithm {
                oid: oids[1].as_ptr(),
                parameters: blob(&parsed.key_algorithm.1),
            },
            key: bit_blob(&Some(parsed.key.clone())),
        },
        issuer_unique_id: bit_blob(&parsed.issuer_id),
        subject_unique_id: bit_blob(&parsed.subject_id),
        extension_count: extensions.len() as u32,
        extensions: if extensions.is_empty() {
            null()
        } else {
            extensions.as_ptr()
        },
    };
    certificate.info = info;
    certificate.extensions = extensions;
    std::mem::swap(&mut certificate.oids, &mut oids);
    certificate.context = CertContext {
        // X509_ASN_ENCODING | PKCS_7_ASN_ENCODING
        encoding: 0x1_0001,
        encoded: base,
        encoded_length: certificate.der.len() as u32,
        info: &raw const certificate.info,
        store,
    };
    let pointer = Box::into_raw(certificate);
    lock(&CERTIFICATES).insert(pointer as usize);
    Ok(pointer)
}

/// Takes a reference to a certificate. One in a store keeps the store open
/// too, as Windows does, until it's released.
fn retain(certificate: *mut Certificate) -> *mut Certificate {
    unsafe {
        (*certificate).references.fetch_add(1, Ordering::Relaxed);
        if let Some(store) = ((*certificate).context.store as *const Store).as_ref() {
            store.references.fetch_add(1, Ordering::Relaxed);
        }
    }
    certificate
}

fn release(certificate: *mut Certificate) {
    let store = unsafe { (*certificate).context.store };
    drop_reference(certificate);
    if store != 0 {
        unsafe { release_store(store) };
    }
}

/// Takes away a reference to a certificate without its store's: the store's
/// own one, or one taken with [`retain`] that [`release`] gives back.
fn drop_reference(certificate: *mut Certificate) {
    unsafe {
        if (*certificate).references.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        lock(&CERTIFICATES).remove(&(certificate as usize));
        let certificate = Box::from_raw(certificate);
        if certificate.sec != 0 {
            CFRelease(certificate.sec as Id);
        }
    }
}

/// One of our certificates, if `context` is one.
fn ours(context: *const CertContext) -> Option<*mut Certificate> {
    let address = context as usize;
    lock(&CERTIFICATES)
        .contains(&address)
        .then_some(address as *mut Certificate)
}

/// A reference to a certificate for `context`, which might have been made
/// elsewhere.
unsafe fn reference(context: *const CertContext) -> Result<*mut Certificate, u32> {
    if let Some(certificate) = ours(context) {
        return Ok(retain(certificate));
    }
    let context = unsafe { context.as_ref() }.ok_or(E_INVALIDARG)?;
    if context.encoded.is_null() {
        return Err(E_INVALIDARG);
    }
    let der = unsafe { slice::from_raw_parts(context.encoded, context.encoded_length as usize) };
    new_certificate(der, 0)
}

/// An HCERTSTORE: certificates kept together, each with a reference.
struct Store {
    certificates: Mutex<Vec<usize>>,
    /// One for the handle and one for each reference to its certificates,
    /// besides its own: certificates point at their store, so it lasts until
    /// the game has closed it and let go of them all.
    references: AtomicUsize,
}

/// Takes away a reference to a store, and frees it if that was the last.
unsafe fn release_store(store: usize) {
    let references = unsafe { &(*(store as *const Store)).references };
    if references.fetch_sub(1, Ordering::AcqRel) != 1 {
        return;
    }
    let store = unsafe { Box::from_raw(store as *mut Store) };
    for certificate in std::mem::take(&mut *lock(&store.certificates)) {
        drop_reference(certificate as *mut Certificate);
    }
}

pub unsafe extern "win64" fn CertOpenStore(
    _provider: usize,
    _encoding: u32,
    _provider_handle: usize,
    _flags: u32,
    _parameter: *const c_void,
) -> usize {
    // Every kind starts empty. macOS's own certificates are checked when a
    // chain is built, so the system stores, such as "ROOT", need nothing in
    // them.
    let store = Store {
        certificates: Mutex::new(Vec::new()),
        references: AtomicUsize::new(1),
    };
    Box::into_raw(Box::new(store)) as usize
}

pub unsafe extern "win64" fn CertCloseStore(store: usize, flags: u32) -> i32 {
    const CHECK: u32 = 2;
    const CRYPT_E_PENDING_CLOSE: u32 = 0x8009_200F;
    if store == 0 {
        return 1;
    }
    // Certificates the game still has keep the store open.
    let pending = unsafe {
        (*(store as *const Store))
            .references
            .load(Ordering::Acquire)
    } > 1;
    unsafe { release_store(store) };
    if pending && flags & CHECK != 0 {
        set_last_error(CRYPT_E_PENDING_CLOSE);
        return 0;
    }
    1
}

pub unsafe extern "win64" fn CertCreateCertificateContext(
    _encoding: u32,
    data: *const u8,
    length: u32,
) -> *const CertContext {
    if data.is_null() {
        set_last_error(E_INVALIDARG);
        return null();
    }
    let der = unsafe { slice::from_raw_parts(data, length as usize) };
    match new_certificate(der, 0) {
        Ok(certificate) => certificate.cast(),
        Err(code) => {
            set_last_error(code);
            null()
        }
    }
}

pub unsafe extern "win64" fn CertAddEncodedCertificateToStore(
    store: usize,
    _encoding: u32,
    data: *const u8,
    length: u32,
    disposition: u32,
    out: *mut *const CertContext,
) -> i32 {
    const ADD_NEW: u32 = 1;
    const REPLACE_EXISTING: u32 = 3;
    const ADD_ALWAYS: u32 = 4;
    const REPLACE_EXISTING_INHERIT_PROPERTIES: u32 = 5;
    bool_result((|| {
        if data.is_null() {
            return Err(E_INVALIDARG);
        }
        let der = unsafe { slice::from_raw_parts(data, length as usize) };
        let store = unsafe { (store as *const Store).as_ref() };
        if let Some(store) = store {
            let mut certificates = lock(&store.certificates);
            let existing = certificates.iter().position(|&certificate| unsafe {
                (*(certificate as *const Certificate)).der == der
            });
            if let Some(at) = existing {
                match disposition {
                    ADD_NEW => return Err(CRYPT_E_EXISTS),
                    REPLACE_EXISTING | REPLACE_EXISTING_INHERIT_PROPERTIES => {
                        drop_reference(certificates.remove(at) as *mut Certificate);
                    }
                    ADD_ALWAYS => {}
                    // USE_EXISTING, and the NEWER ones, as they're the same.
                    _ => {
                        if !out.is_null() {
                            let certificate = retain(certificates[at] as *mut Certificate);
                            unsafe { out.write(certificate.cast()) };
                        }
                        return Ok(());
                    }
                }
            }
        }
        let certificate =
            new_certificate(der, store.map_or(0, |store| store as *const _ as usize))?;
        // The store keeps the first reference, and the game gets another.
        match store {
            Some(store) => lock(&store.certificates).push(certificate as usize),
            None if out.is_null() => release(certificate),
            None => {}
        }
        if !out.is_null() {
            if store.is_some() {
                retain(certificate);
            }
            unsafe { out.write(certificate.cast()) };
        }
        Ok(())
    })())
}

pub unsafe extern "win64" fn CertDuplicateCertificateContext(
    context: *const CertContext,
) -> *const CertContext {
    match ours(context) {
        Some(certificate) => retain(certificate).cast(),
        None => context,
    }
}

pub unsafe extern "win64" fn CertFreeCertificateContext(context: *const CertContext) -> i32 {
    if let Some(certificate) = ours(context) {
        release(certificate);
    }
    1
}

/// CERT_TRUST_STATUS
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TrustStatus {
    pub error: u32,
    pub info: u32,
}

/// CERT_CHAIN_ELEMENT
#[repr(C)]
pub struct ChainElement {
    pub size: u32,
    pub certificate: *const CertContext,
    pub status: TrustStatus,
    pub revocation: usize,
    pub issuance_usage: usize,
    pub application_usage: usize,
    pub extended_error: *const u16,
}

/// CERT_SIMPLE_CHAIN
#[repr(C)]
pub struct SimpleChain {
    pub size: u32,
    pub status: TrustStatus,
    pub element_count: u32,
    pub elements: *const *const ChainElement,
    pub trust_list: usize,
    pub has_freshness_time: i32,
    pub freshness_time: u32,
}

/// CERT_CHAIN_CONTEXT
#[repr(C)]
pub struct ChainContext {
    pub size: u32,
    pub status: TrustStatus,
    pub chain_count: u32,
    pub chains: *const *const SimpleChain,
    pub lower_quality_count: u32,
    pub lower_quality: usize,
    pub has_freshness_time: i32,
    pub freshness_time: u32,
    pub create_flags: u32,
    pub chain_id: [u8; 16],
}

/// A chain, with its CERT_CHAIN_CONTEXT first.
#[repr(C)]
struct Chain {
    context: ChainContext,
    simple: SimpleChain,
    simple_pointer: *const SimpleChain,
    elements: Vec<ChainElement>,
    element_pointers: Vec<*const ChainElement>,
    /// Each has a reference. The leaf is first.
    members: Vec<*mut Certificate>,
}

static CHAINS: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());

/// What macOS said was wrong with one certificate of a chain, as
/// CERT_TRUST_* bits. [`UNKNOWN_CA`] stands for the chain not reaching a
/// root this Mac trusts, which [`get_chain`] puts on the right certificate.
type Problems = u32;

const UNKNOWN_CA: Problems = 0x8000_0000;

/// The problem one of macOS's reasons for not trusting a certificate is.
/// They're the keys of SecTrustCopyResult's TrustResultDetails. A reason this
/// doesn't know is one nothing waives.
fn problem(reason: &str) -> Problems {
    match reason {
        "StatusCodes" => 0,
        "TemporalValidity" | "ValidLeaf" | "ValidIntermediates" | "ValidRoot" => {
            CERT_TRUST_IS_NOT_TIME_VALID
        }
        // OtherTrustValidityPeriod is macOS's limit on how long certificates
        // from roots that aren't Apple's can last, which Windows doesn't have.
        "AnchorTrusted" | "MissingIntermediate" | "OtherTrustValidityPeriod" => UNKNOWN_CA,
        "Revocation" | "BlackListedLeaf" | "GrayListedLeaf" | "BlackListedKey"
        | "GrayListedKey" => CERT_TRUST_IS_REVOKED,
        "ExtendedKeyUsage" | "ServerAuthEKU" | "KeyUsage" => CERT_TRUST_IS_NOT_VALID_FOR_USAGE,
        "BasicConstraints" | "BasicConstraintsCA" | "BasicConstraintsPathLen" => {
            CERT_TRUST_INVALID_BASIC_CONSTRAINTS
        }
        "NameConstraints" => CERT_TRUST_INVALID_NAME_CONSTRAINTS,
        "SignatureHashAlgorithms" | "WeakKeySize" | "WeakSignature" | "KeySize" => {
            CERT_TRUST_IS_NOT_SIGNATURE_VALID
        }
        _ => CERT_TRUST_INVALID_EXTENSION,
    }
}

/// Asks macOS to build and check a chain for `leaf`, from `others` and the
/// certificates this Mac has, at `when`. With `ssl` it's checked as a TLS
/// server's, as NSURLSession would, but for its name, which Windows' rules
/// check. Returns the chain's DER, leaf first, and each one's problems. A
/// chain macOS couldn't build is just the leaf, which nothing can fix.
unsafe fn evaluate(
    leaf: &Certificate,
    others: &[*mut Certificate],
    when: i64,
    ssl: bool,
) -> (Vec<Vec<u8>>, Vec<Problems>) {
    let unreadable = (
        vec![leaf.der.clone()],
        vec![CERT_TRUST_IS_NOT_SIGNATURE_VALID],
    );
    if leaf.sec == 0 {
        return unreadable;
    }
    autoreleasepool(|| unsafe {
        let mut certificates = vec![leaf.sec as Id];
        certificates.extend(
            others
                .iter()
                .map(|&other| (*other).sec as Id)
                .filter(|sec| !sec.is_null()),
        );
        let array = CFArrayCreate(
            null_mut(),
            certificates.as_ptr(),
            certificates.len() as isize,
            &raw const kCFTypeArrayCallBacks,
        );
        let policy = match ssl {
            true => SecPolicyCreateSSL(true, null_mut()),
            false => SecPolicyCreateBasicX509(),
        };
        let mut trust = null_mut();
        let status = SecTrustCreateWithCertificates(array, policy, &mut trust);
        CFRelease(array);
        CFRelease(policy);
        if status != 0 || trust.is_null() {
            return unreadable;
        }
        // CFDate counts from 2001.
        let date = CFDateCreate(null_mut(), (when - 978_307_200) as f64);
        SecTrustSetVerifyDate(trust, date);
        CFRelease(date);
        let mut error = null_mut();
        let trusted = SecTrustEvaluateWithError(trust, &mut error);
        if !error.is_null() {
            CFRelease(error);
        }
        let chain = trust_chain(trust);
        let mut problems = vec![0; chain.len().max(1)];
        if !trusted {
            // Every reason for every certificate, where the error is only
            // the first.
            let result = SecTrustCopyResult(trust);
            let details = match result.is_null() {
                true => null_mut(),
                false => send!(result, "objectForKey:", string("TrustResultDetails") => Id),
            };
            if !details.is_null() {
                let count = send!(details, "count"; usize).min(problems.len());
                for (index, found) in problems.iter_mut().enumerate().take(count) {
                    let reasons = send!(details, "objectAtIndex:", index => usize);
                    let names = send!(reasons, "allKeys");
                    for name in 0..send!(names, "count"; usize) {
                        let name = to_string(send!(names, "objectAtIndex:", name => usize));
                        *found |= problem(name.as_deref().unwrap_or(""));
                    }
                }
            }
            if !result.is_null() {
                CFRelease(result);
            }
            // Untrusted, but not saying why, is something nothing waives.
            if problems.iter().all(|&found| found == 0) {
                problems[0] = CERT_TRUST_INVALID_EXTENSION;
            }
        }
        CFRelease(trust);
        match chain.is_empty() {
            true => (vec![leaf.der.clone()], problems),
            false => (chain, problems),
        }
    })
}

/// A trust's certificates, leaf first, as DER: the chain, once it's been
/// evaluated.
unsafe fn trust_chain(trust: Id) -> Vec<Vec<u8>> {
    let mut chain = Vec::new();
    unsafe {
        let list = SecTrustCopyCertificateChain(trust);
        if list.is_null() {
            return chain;
        }
        for index in 0..CFArrayGetCount(list) {
            let data = SecCertificateCopyData(CFArrayGetValueAtIndex(list, index));
            if data.is_null() {
                continue;
            }
            let bytes =
                slice::from_raw_parts(CFDataGetBytePtr(data), CFDataGetLength(data) as usize);
            chain.push(bytes.to_vec());
            CFRelease(data);
        }
        CFRelease(list);
    }
    chain
}

/// Whether a server's certificates, leaf first, are good for a TLS server
/// called `host` apart from the problems `ignore` covers:
/// SECURITY_FLAG_IGNORE_UNKNOWN_CA, _WRONG_USAGE, _CERT_CN_INVALID and
/// _CERT_DATE_INVALID, as WinHTTP and WinINet take them. It's the check
/// Windows makes with CertVerifyCertificateChainPolicy.
pub fn accepts_server(ignore: u32, host: &str, chain: &[Vec<u8>]) -> bool {
    const AUTHTYPE_SERVER: u32 = 2;
    let Some((leaf, rest)) = chain.split_first() else {
        return false;
    };
    unsafe {
        let store = CertOpenStore(0, 0, 0, 0, null());
        for der in rest {
            CertAddEncodedCertificateToStore(
                store,
                1,
                der.as_ptr(),
                der.len() as u32,
                4,
                null_mut(),
            );
        }
        let leaf = CertCreateCertificateContext(1, leaf.as_ptr(), leaf.len() as u32);
        let mut accepted = false;
        let mut chain = null();
        if !leaf.is_null() && get_chain(leaf, null(), store, &mut chain, true).is_ok() {
            let name: Vec<u16> = host.encode_utf16().chain([0]).collect();
            let extra = SslPolicyPara {
                size: size_of::<SslPolicyPara>() as u32,
                auth_type: AUTHTYPE_SERVER,
                checks: ignore,
                server_name: name.as_ptr(),
            };
            let parameters = PolicyPara {
                size: size_of::<PolicyPara>() as u32,
                flags: 0,
                extra: (&raw const extra).cast(),
            };
            let mut status = PolicyStatus {
                size: size_of::<PolicyStatus>() as u32,
                error: 0,
                chain_index: 0,
                element_index: 0,
                extra: null_mut(),
            };
            accepted = verify_policy(CERT_CHAIN_POLICY_SSL, chain, &parameters, &mut status)
                .is_ok()
                && status.error == 0;
            CertFreeCertificateChain(chain);
        }
        CertFreeCertificateContext(leaf);
        CertCloseStore(store, 0);
        accepted
    }
}

fn self_signed(certificate: &Certificate) -> bool {
    let parsed = &certificate.parsed;
    certificate.der[parsed.issuer.clone()] == certificate.der[parsed.subject.clone()]
}

pub unsafe extern "win64" fn CertGetCertificateChain(
    _engine: usize,
    context: *const CertContext,
    time: *const FileTime,
    additional_store: usize,
    _parameters: *const c_void,
    _flags: u32,
    _reserved: *mut c_void,
    out: *mut *const ChainContext,
) -> i32 {
    bool_result(unsafe { get_chain(context, time, additional_store, out, false) })
}

/// Builds a chain for CertGetCertificateChain, or with `ssl` for a TLS
/// server, which macOS has more rules for.
unsafe fn get_chain(
    context: *const CertContext,
    time: *const FileTime,
    additional_store: usize,
    out: *mut *const ChainContext,
    ssl: bool,
) -> Result<(), u32> {
    if context.is_null() || out.is_null() {
        return Err(E_INVALIDARG);
    }
    let leaf = unsafe { reference(context) }?;
    // Other certificates to build the chain from: the extra store's, and
    // those in the leaf's own store.
    let mut others = Vec::new();
    for store in [additional_store, unsafe { (*leaf).context.store }] {
        if let Some(store) = unsafe { (store as *const Store).as_ref() } {
            for &certificate in lock(&store.certificates).iter() {
                let certificate = certificate as *mut Certificate;
                if certificate != leaf && !others.contains(&certificate) {
                    others.push(retain(certificate));
                }
            }
        }
    }
    let when = match unsafe { time.as_ref() } {
        Some(&time) => unix_time(time),
        None => now(),
    };
    let (der_chain, problems) = unsafe { evaluate(&*leaf, &others, when, ssl) };
    let mut members = vec![leaf];
    let mut errors = vec![problems[0]];
    for (index, der) in der_chain.iter().enumerate().skip(1) {
        let known = others
            .iter()
            .copied()
            .find(|&other| unsafe { (*other).der == *der });
        let member = match known {
            Some(other) => retain(other),
            None => match new_certificate(der, 0) {
                Ok(certificate) => certificate,
                // The chain ends here, with the problems of the rest.
                Err(_) => {
                    let rest = problems[index..].iter().fold(0, |all, found| all | found);
                    *errors.last_mut().unwrap() |= rest | CERT_TRUST_INVALID_EXTENSION;
                    break;
                }
            },
        };
        members.push(member);
        errors.push(problems[index]);
    }
    let certificates: Vec<&Certificate> =
        members.iter().map(|&member| unsafe { &*member }).collect();
    for (error, certificate) in errors.iter_mut().zip(&certificates) {
        let parsed = &certificate.parsed;
        if when < parsed.not_before || when > parsed.not_after {
            *error |= CERT_TRUST_IS_NOT_TIME_VALID;
        }
    }
    // Not reaching a trusted root is the last certificate's problem: its
    // root isn't trusted, or its issuer is missing. If the issuer was there,
    // its signature on this one is what was wrong.
    if errors.iter().any(|error| error & UNKNOWN_CA != 0) {
        for error in &mut errors {
            *error &= !UNKNOWN_CA;
        }
        let last = certificates.len() - 1;
        let top = certificates[last];
        let issuer = &top.der[top.parsed.issuer.clone()];
        let issuer_given = others.iter().any(|&other| unsafe {
            let other = &*other;
            other.der[other.parsed.subject.clone()] == *issuer
                && !certificates.iter().any(|member| member.der == other.der)
        });
        errors[last] |= match (self_signed(top), issuer_given) {
            (true, _) => CERT_TRUST_IS_UNTRUSTED_ROOT,
            (false, true) => CERT_TRUST_IS_NOT_SIGNATURE_VALID,
            (false, false) => CERT_TRUST_IS_PARTIAL_CHAIN,
        };
    }
    for other in others {
        release(other);
    }
    let elements: Vec<ChainElement> = certificates
        .iter()
        .zip(&errors)
        .map(|(certificate, &error)| {
            let mut info = CERT_TRUST_HAS_NAME_MATCH_ISSUER | CERT_TRUST_HAS_PREFERRED_ISSUER;
            if self_signed(certificate) {
                info |= CERT_TRUST_IS_SELF_SIGNED;
            }
            ChainElement {
                size: size_of::<ChainElement>() as u32,
                certificate: &certificate.context,
                status: TrustStatus { error, info },
                revocation: 0,
                issuance_usage: 0,
                application_usage: 0,
                extended_error: null(),
            }
        })
        .collect();
    let status = TrustStatus {
        error: errors.iter().fold(0, |all, error| all | error),
        info: CERT_TRUST_HAS_PREFERRED_ISSUER,
    };
    let element_pointers: Vec<*const ChainElement> =
        elements.iter().map(|e| e as *const _).collect();
    let mut chain = Box::new(Chain {
        context: ChainContext {
            size: size_of::<ChainContext>() as u32,
            status,
            chain_count: 1,
            chains: null(),
            lower_quality_count: 0,
            lower_quality: 0,
            has_freshness_time: 0,
            freshness_time: 0,
            create_flags: 0,
            chain_id: [0; 16],
        },
        simple: SimpleChain {
            size: size_of::<SimpleChain>() as u32,
            status,
            element_count: elements.len() as u32,
            elements: element_pointers.as_ptr(),
            trust_list: 0,
            has_freshness_time: 0,
            freshness_time: 0,
        },
        simple_pointer: null(),
        elements,
        element_pointers,
        members,
    });
    chain.simple_pointer = &raw const chain.simple;
    chain.context.chains = &raw const chain.simple_pointer;
    let pointer = Box::into_raw(chain);
    lock(&CHAINS).insert(pointer as usize);
    unsafe { out.write(pointer.cast()) };
    Ok(())
}

pub unsafe extern "win64" fn CertFreeCertificateChain(chain: *const ChainContext) {
    if !lock(&CHAINS).remove(&(chain as usize)) {
        return;
    }
    let chain = unsafe { Box::from_raw(chain as *mut Chain) };
    for &member in &chain.members {
        release(member);
    }
}

/// CERT_CHAIN_POLICY_PARA
#[repr(C)]
pub struct PolicyPara {
    pub size: u32,
    pub flags: u32,
    pub extra: *const c_void,
}

/// CERT_CHAIN_POLICY_STATUS
#[repr(C)]
pub struct PolicyStatus {
    pub size: u32,
    pub error: u32,
    pub chain_index: i32,
    pub element_index: i32,
    pub extra: *mut c_void,
}

/// SSL_EXTRA_CERT_CHAIN_POLICY_PARA
#[repr(C)]
pub struct SslPolicyPara {
    pub size: u32,
    pub auth_type: u32,
    pub checks: u32,
    pub server_name: *const u16,
}

pub const CERT_CHAIN_POLICY_SSL: usize = 4;

pub unsafe extern "win64" fn CertVerifyCertificateChainPolicy(
    policy: usize,
    chain: *const ChainContext,
    parameters: *const PolicyPara,
    status: *mut PolicyStatus,
) -> i32 {
    bool_result(unsafe { verify_policy(policy, chain, parameters, status) })
}

unsafe fn verify_policy(
    policy: usize,
    chain: *const ChainContext,
    parameters: *const PolicyPara,
    status: *mut PolicyStatus,
) -> Result<(), u32> {
    // CERT_CHAIN_POLICY_IGNORE_ALL_NOT_TIME_VALID_FLAGS and
    // CERT_CHAIN_POLICY_ALLOW_UNKNOWN_CA_FLAG
    const IGNORE_TIME: u32 = 0x7;
    const ALLOW_UNKNOWN_CA: u32 = 0x10;
    // SECURITY_FLAG_IGNORE_UNKNOWN_CA, _WRONG_USAGE, _CERT_CN_INVALID and
    // _CERT_DATE_INVALID
    const SSL_IGNORE_UNKNOWN_CA: u32 = 0x100;
    const SSL_IGNORE_USAGE: u32 = 0x200;
    const SSL_IGNORE_NAME: u32 = 0x1000;
    const SSL_IGNORE_DATE: u32 = 0x2000;
    if status.is_null() || !lock(&CHAINS).contains(&(chain as usize)) {
        return Err(E_INVALIDARG);
    }
    let chain = unsafe { &*(chain as *const Chain) };
    let parameters = unsafe { parameters.as_ref() };
    let flags = parameters.map_or(0, |parameters| parameters.flags);
    let mut ignore = 0;
    if flags & IGNORE_TIME != 0 {
        ignore |= CERT_TRUST_IS_NOT_TIME_VALID;
    }
    if flags & ALLOW_UNKNOWN_CA != 0 {
        ignore |= CERT_TRUST_IS_UNTRUSTED_ROOT;
    }
    let mut server_name = None;
    if policy == CERT_CHAIN_POLICY_SSL {
        let extra = parameters.and_then(|p| unsafe { p.extra.cast::<SslPolicyPara>().as_ref() });
        if let Some(extra) = extra {
            if extra.checks & SSL_IGNORE_UNKNOWN_CA != 0 {
                ignore |= CERT_TRUST_IS_UNTRUSTED_ROOT | CERT_TRUST_IS_PARTIAL_CHAIN;
            }
            if extra.checks & SSL_IGNORE_USAGE != 0 {
                ignore |= CERT_TRUST_IS_NOT_VALID_FOR_USAGE;
            }
            if extra.checks & SSL_IGNORE_DATE != 0 {
                ignore |= CERT_TRUST_IS_NOT_TIME_VALID;
            }
            if extra.checks & SSL_IGNORE_NAME == 0 {
                server_name = unsafe { wide(extra.server_name) };
            }
        }
    }
    let checks = [
        (CERT_TRUST_IS_NOT_SIGNATURE_VALID, TRUST_E_CERT_SIGNATURE),
        (CERT_TRUST_IS_UNTRUSTED_ROOT, CERT_E_UNTRUSTEDROOT),
        (CERT_TRUST_IS_PARTIAL_CHAIN, CERT_E_CHAINING),
        (CERT_TRUST_IS_NOT_TIME_VALID, CERT_E_EXPIRED),
        (CERT_TRUST_IS_REVOKED, CRYPT_E_REVOKED),
        (CERT_TRUST_IS_NOT_VALID_FOR_USAGE, CERT_E_WRONG_USAGE),
        (
            CERT_TRUST_INVALID_BASIC_CONSTRAINTS,
            TRUST_E_BASIC_CONSTRAINTS,
        ),
        (CERT_TRUST_INVALID_NAME_CONSTRAINTS, CERT_E_INVALID_NAME),
        (CERT_TRUST_INVALID_EXTENSION, CERT_E_INVALID_POLICY),
    ];
    let mut result = (0, -1, -1);
    for (bit, error) in checks {
        if bit & ignore != 0 {
            continue;
        }
        if let Some(index) = chain
            .elements
            .iter()
            .position(|e| e.status.error & bit != 0)
        {
            result = (error, 0, index as i32);
            break;
        }
    }
    if result.0 == 0
        && let Some(name) = server_name.filter(|name| !name.is_empty())
        && !matches_host(unsafe { &*chain.members[0] }, &name)
    {
        result = (CERT_E_CN_NO_MATCH, 0, 0);
    }
    unsafe {
        let status = &mut *status;
        status.error = result.0;
        status.chain_index = result.1;
        status.element_index = result.2;
    }
    Ok(())
}

/// The names a certificate is for: its DNS names and IP addresses, or its
/// common name if it has no DNS names.
fn certificate_names(certificate: &Certificate) -> (Vec<String>, Vec<Vec<u8>>) {
    let der = &certificate.der;
    let (mut names, mut addresses) = (Vec::new(), Vec::new());
    let alternative = certificate
        .parsed
        .extensions
        .iter()
        .find(|(oid, _, _)| oid == "2.5.29.17");
    if let Some((_, _, value)) = alternative
        && let Some((list, _)) = Der(&der[value.clone()]).expect(0x30)
    {
        let mut list = Der(list);
        while let Some((tag, contents, _)) = list.next() {
            match tag {
                0x82 => names.push(ansi_text(contents)),
                0x87 => addresses.push(contents.to_vec()),
                _ => {}
            }
        }
    }
    if names.is_empty()
        && let Some((subject, _)) = Der(&der[certificate.parsed.subject.clone()]).expect(0x30)
    {
        let mut subject = Der(subject);
        while let Some((set, _)) = subject.expect(0x31) {
            let mut set = Der(set);
            while let Some((pair, _)) = set.expect(0x30) {
                let mut pair = Der(pair);
                let common_name = pair
                    .expect(0x06)
                    .is_some_and(|(oid, _)| oid == [0x55, 4, 3]);
                if let (true, Some((tag, text, _))) = (common_name, pair.next()) {
                    let text = match tag {
                        // BMPString is UTF-16.
                        0x1e => String::from_utf16_lossy(
                            &text
                                .chunks(2)
                                .map(|pair| {
                                    u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)])
                                })
                                .collect::<Vec<_>>(),
                        ),
                        _ => ansi_text(text),
                    };
                    names.push(text);
                }
            }
        }
    }
    (names, addresses)
}

/// Whether a certificate is for a host, as SSL checks it.
fn matches_host(certificate: &Certificate, host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let (names, addresses) = certificate_names(certificate);
    if let Ok(address) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
    {
        let octets = match address {
            std::net::IpAddr::V4(address) => address.octets().to_vec(),
            std::net::IpAddr::V6(address) => address.octets().to_vec(),
        };
        if addresses.contains(&octets) {
            return true;
        }
    }
    names.iter().any(|name| {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if name == host {
            return true;
        }
        // A wildcard stands for one whole label, on the left.
        match (name.strip_prefix("*."), host.split_once('.')) {
            (Some(rest), Some((label, host_rest))) => {
                !label.is_empty() && rest == host_rest && rest.contains('.')
            }
            _ => false,
        }
    })
}

// ---- rpcrt4 ----

const RPC_S_OUT_OF_MEMORY: i32 = 14;
const RPC_S_INVALID_ARG: i32 = 87;

/// Writes a UUID as text, such as "6b29fc40-ca47-1067-b31d-00dd010662da", in
/// memory that RpcStringFreeA frees.
pub unsafe extern "win64" fn UuidToStringA(uuid: *const u8, out: *mut *mut u8) -> i32 {
    if out.is_null() {
        return RPC_S_INVALID_ARG;
    }
    // NULL means the nil UUID.
    let bytes = match uuid.is_null() {
        true => [0u8; 16],
        false => unsafe { uuid.cast::<[u8; 16]>().read_unaligned() },
    };
    let first = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let second = u16::from_le_bytes([bytes[4], bytes[5]]);
    let third = u16::from_le_bytes([bytes[6], bytes[7]]);
    let rest: String = bytes[8..]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let text = format!(
        "{first:08x}-{second:04x}-{third:04x}-{}-{}\0",
        &rest[..4],
        &rest[4..]
    );
    unsafe {
        let memory = sys::malloc(text.len()).cast::<u8>();
        if memory.is_null() {
            return RPC_S_OUT_OF_MEMORY;
        }
        ptr::copy_nonoverlapping(text.as_ptr(), memory, text.len());
        out.write(memory);
    }
    0
}

pub unsafe extern "win64" fn RpcStringFreeA(text: *mut *mut u8) -> i32 {
    if text.is_null() {
        return RPC_S_INVALID_ARG;
    }
    unsafe {
        sys::free(text.read().cast());
        text.write(null_mut());
    }
    0
}
