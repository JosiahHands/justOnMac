//! Tests for windows/net.rs: Winsock, WinHTTP, WinINet, crypt32 and rpcrt4.
//! They call the Windows functions the way the game does. They use this
//! Mac's loopback network and a small HTTP server of their own, so they don't
//! need the internet. The ones that do are ignored unless run with --ignored.
//!
//! Windows' last error is kept by the loader. Until it is, error codes are
//! only checked where a function returns them itself.

#![cfg(target_arch = "x86_64")]

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_void};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use std::{slice, thread};

use just_on_mac::windows::net::*;
use just_on_mac::windows::{last_error, set_last_error};

// ---- Helpers ----

const INVALID_SOCKET: usize = !0;
const SOCKET_ERROR: i32 = -1;
const FIONBIO: i32 = 0x8004_667e_u32 as i32;
const FIONREAD: i32 = 0x4004_667f;
const LOOPBACK: [u8; 4] = [127, 0, 0, 1];

/// Checks Windows' last error, if the loader keeps it yet.
fn expect_error(expected: u32) {
    let error = last_error();
    set_last_error(1234);
    if last_error() == 1234 {
        assert_eq!(error, expected);
    }
}

/// A Windows sockaddr_in.
fn v4(address: [u8; 4], port: u16) -> [u8; 16] {
    let mut windows = [0u8; 16];
    windows[0] = 2;
    windows[2..4].copy_from_slice(&port.to_be_bytes());
    windows[4..8].copy_from_slice(&address);
    windows
}

fn port_of(address: &[u8]) -> u16 {
    u16::from_be_bytes([address[2], address[3]])
}

/// NUL-terminated UTF-16, as Windows' W functions take.
fn w(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn from_wide(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn c_text(text: *const c_char) -> String {
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// fd_set as 64-bit Windows lays it out.
#[repr(C)]
struct FdSet {
    count: u32,
    sockets: [usize; 64],
}

impl FdSet {
    fn of(sockets: &[usize]) -> FdSet {
        let mut set = FdSet {
            count: sockets.len() as u32,
            sockets: [0; 64],
        };
        set.sockets[..sockets.len()].copy_from_slice(sockets);
        set
    }

    fn sockets(&self) -> &[usize] {
        &self.sockets[..self.count as usize]
    }

    fn pointer(&mut self) -> *mut u8 {
        (self as *mut FdSet).cast()
    }
}

/// A listening TCP socket on loopback, and its port.
fn listener() -> (usize, u16) {
    unsafe {
        let server = socket(2, 1, 6);
        assert_ne!(server, INVALID_SOCKET);
        let address = v4(LOOPBACK, 0);
        assert_eq!(bind(server, address.as_ptr(), 16), 0);
        assert_eq!(listen(server, 5), 0);
        let mut name = [0u8; 16];
        let mut length = 16;
        assert_eq!(getsockname(server, name.as_mut_ptr(), &mut length), 0);
        assert_eq!(length, 16);
        (server, port_of(&name))
    }
}

/// A port that nothing listens on.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// A connected pair of TCP sockets: the client and the server's end.
fn connected_pair() -> (usize, usize) {
    unsafe {
        let (server, port) = listener();
        let client = socket(2, 1, 0);
        assert_eq!(connect(client, v4(LOOPBACK, port).as_ptr(), 16), 0);
        let accepted = accept(server, null_mut(), null_mut());
        assert_ne!(accepted, INVALID_SOCKET);
        assert_eq!(closesocket(server), 0);
        (client, accepted)
    }
}

/// Waits until `done`, for up to 10 seconds.
fn wait_until(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "timed out");
        thread::sleep(Duration::from_millis(10));
    }
}

// ---- Winsock ----

/// Keeps Winsock started for the whole test program, so a test's last
/// WSACleanup doesn't close the other tests' sockets.
fn keep_started() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| assert_eq!(unsafe { WSAStartup(0x0202, [0u8; 408].as_mut_ptr()) }, 0));
}

#[test]
fn starts_winsock() {
    keep_started();
    unsafe {
        let mut data = [0u8; 408];
        assert_eq!(WSAStartup(0x0202, data.as_mut_ptr()), 0);
        assert_eq!(u16::from_le_bytes([data[0], data[1]]), 0x0202);
        assert_eq!(u16::from_le_bytes([data[2], data[3]]), 0x0202);
        assert_eq!(&data[16..27], b"WinSock 2.0");
        // Asking for a newer version gets 2.2. An older one gets itself.
        assert_eq!(WSAStartup(0x0303, data.as_mut_ptr()), 0);
        assert_eq!(u16::from_le_bytes([data[0], data[1]]), 0x0202);
        assert_eq!(WSAStartup(0x0101, data.as_mut_ptr()), 0);
        assert_eq!(u16::from_le_bytes([data[0], data[1]]), 0x0101);
        assert_eq!(
            WSAStartup(0x0001, data.as_mut_ptr()),
            WSAVERNOTSUPPORTED as i32
        );
        assert_eq!(WSAStartup(0x0202, null_mut()), WSAEFAULT as i32);
        for _ in 0..3 {
            assert_eq!(WSACleanup(), 0);
        }
        WSASetLastError(10054);
        expect_error(10054);
    }
}

/// Run by [`the_last_cleanup_closes_sockets`] in a program of its own, as
/// no other test can be using sockets.
#[test]
#[ignore]
fn cleanup_alone() {
    if std::env::var_os("JUSTONMAC_CLEANUP_ALONE").is_none() {
        return;
    }
    unsafe {
        let mut data = [0u8; 408];
        assert_eq!(WSAStartup(0x0202, data.as_mut_ptr()), 0);
        assert_eq!(WSAStartup(0x0202, data.as_mut_ptr()), 0);
        let (server, _) = listener();
        let mut host = [0u8; 1024];
        let lookup =
            WSAAsyncGetHostByName(1, 0x400, c"localhost".as_ptr(), host.as_mut_ptr(), 1024);
        assert_ne!(lookup, 0);
        assert_eq!(WSACleanup(), 0);
        // Still started once.
        let mut length = 4;
        let mut value = 0u32;
        assert_eq!(
            getsockopt(server, 0xffff, 0x1007, (&raw mut value).cast(), &mut length),
            0
        );
        assert_eq!(WSACleanup(), 0);
        assert_eq!(
            getsockopt(server, 0xffff, 0x1007, (&raw mut value).cast(), &mut length),
            SOCKET_ERROR
        );
        // The lookup was dropped, so it's too late to cancel it.
        assert_eq!(WSACancelAsyncRequest(lookup), SOCKET_ERROR);

        // Closing the socket now, as a closesocket racing that WSACleanup
        // might, mustn't close what has its number since.
        let mut others = Vec::new();
        let reused = loop {
            let other = TcpListener::bind("127.0.0.1:0").unwrap();
            if std::os::fd::AsRawFd::as_raw_fd(&other) as usize == server {
                break other;
            }
            assert!(others.len() < 200, "the socket's number wasn't reused");
            others.push(other);
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(closesocket(server), SOCKET_ERROR);
        expect_error(WSAENOTSOCK);
        assert!(reused.local_addr().is_ok());
    }
}

#[test]
fn the_last_cleanup_closes_sockets() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "cleanup_alone", "--test-threads=1"])
        .env("JUSTONMAC_CLEANUP_ALONE", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
}

#[test]
fn converts_errors() {
    assert_eq!(socket_error(35), WSAEWOULDBLOCK);
    // A connect that has started.
    assert_eq!(socket_error(36), WSAEWOULDBLOCK);
    assert_eq!(socket_error(61), WSAECONNREFUSED);
    assert_eq!(socket_error(54), 10054);
    assert_eq!(socket_error(9), WSAENOTSOCK);
    assert_eq!(socket_error(32), WSAESHUTDOWN);
}

#[test]
fn talks_over_tcp() {
    unsafe {
        let (server, port) = listener();
        let client = socket(2, 1, 0);
        assert_eq!(connect(client, v4(LOOPBACK, port).as_ptr(), 16), 0);
        let mut peer = [0u8; 16];
        let mut length = 16;
        let accepted = accept(server, peer.as_mut_ptr(), &mut length);
        assert_ne!(accepted, INVALID_SOCKET);
        assert_eq!(length, 16);
        assert_eq!(peer[..2], [2, 0]);
        assert_eq!(peer[4..8], LOOPBACK);

        let mut name = [0u8; 16];
        let mut length = 16;
        assert_eq!(getpeername(client, name.as_mut_ptr(), &mut length), 0);
        assert_eq!(port_of(&name), port);

        assert_eq!(send(client, b"hello".as_ptr(), 5, 0), 5);
        let mut buffer = [0u8; 16];
        // MSG_PEEK leaves it there.
        assert_eq!(recv(accepted, buffer.as_mut_ptr(), 16, 2), 5);
        assert_eq!(recv(accepted, buffer.as_mut_ptr(), 16, 0), 5);
        assert_eq!(&buffer[..5], b"hello");

        // The other end sees the connection close.
        assert_eq!(shutdown(client, 1), 0);
        assert_eq!(recv(accepted, buffer.as_mut_ptr(), 16, 0), 0);

        for socket in [client, accepted, server] {
            assert_eq!(closesocket(socket), 0);
        }
        // Not a socket. (A closed one's number can be reused by another test.)
        assert_eq!(closesocket(100_000), SOCKET_ERROR);
        expect_error(WSAENOTSOCK);
        assert_eq!(closesocket(INVALID_SOCKET), SOCKET_ERROR);
    }
}

#[test]
fn refuses_bad_sockets() {
    unsafe {
        assert_eq!(socket(99, 1, 0), INVALID_SOCKET);
        expect_error(WSAEAFNOSUPPORT);
        assert_eq!(socket(2, 99, 0), INVALID_SOCKET);
        expect_error(WSAESOCKTNOSUPPORT);
        // An address that's too short.
        let address = v4(LOOPBACK, 0);
        let fd = socket(2, 1, 0);
        assert_eq!(bind(fd, address.as_ptr(), 8), SOCKET_ERROR);
        expect_error(WSAEFAULT);
        // An unbound socket has no name on Windows.
        let mut name = [0u8; 16];
        let mut length = 16;
        assert_eq!(
            getsockname(fd, name.as_mut_ptr(), &mut length),
            SOCKET_ERROR
        );
        expect_error(WSAEINVAL);
        closesocket(fd);
    }
}

#[test]
fn uses_non_blocking_sockets() {
    unsafe {
        let (client, accepted) = connected_pair();
        let mut on = 1u32;
        assert_eq!(ioctlsocket(accepted, FIONBIO, &mut on), 0);
        let mut buffer = [0u8; 16];
        assert_eq!(recv(accepted, buffer.as_mut_ptr(), 16, 0), SOCKET_ERROR);
        expect_error(WSAEWOULDBLOCK);

        assert_eq!(send(client, b"abc".as_ptr(), 3, 0), 3);
        let mut waiting = 0u32;
        wait_until(|| {
            assert_eq!(ioctlsocket(accepted, FIONREAD, &mut waiting), 0);
            waiting == 3
        });
        assert_eq!(recv(accepted, buffer.as_mut_ptr(), 16, 0), 3);
        assert_eq!(ioctlsocket(accepted, 0x1234, &mut waiting), SOCKET_ERROR);
        closesocket(client);
        closesocket(accepted);
    }
}

#[test]
fn times_out_blocking_reads() {
    unsafe {
        let (client, accepted) = connected_pair();
        let timeout = 100u32;
        assert_eq!(
            setsockopt(accepted, 0xffff, 0x1006, (&raw const timeout).cast(), 4),
            0
        );
        let mut buffer = [0u8; 4];
        let start = Instant::now();
        assert_eq!(recv(accepted, buffer.as_mut_ptr(), 4, 0), SOCKET_ERROR);
        assert!(start.elapsed() >= Duration::from_millis(90));
        expect_error(WSAETIMEDOUT);
        closesocket(client);
        closesocket(accepted);
    }
}

#[test]
fn talks_over_udp() {
    unsafe {
        let receiver = socket(2, 2, 17);
        assert_eq!(bind(receiver, v4(LOOPBACK, 0).as_ptr(), 16), 0);
        let mut name = [0u8; 16];
        let mut length = 16;
        assert_eq!(getsockname(receiver, name.as_mut_ptr(), &mut length), 0);
        let to = v4(LOOPBACK, port_of(&name));

        let sender = socket(2, 2, 17);
        assert_eq!(
            sendto(sender, b"datagram".as_ptr(), 8, 0, to.as_ptr(), 16),
            8
        );
        let mut buffer = [0u8; 64];
        let mut from = [0u8; 16];
        let mut from_length = 16;
        let got = recvfrom(
            receiver,
            buffer.as_mut_ptr(),
            64,
            0,
            from.as_mut_ptr(),
            &mut from_length,
        );
        assert_eq!(got, 8);
        assert_eq!(&buffer[..8], b"datagram");
        assert_eq!(from_length, 16);
        assert_eq!(from[..2], [2, 0]);
        assert_eq!(from[4..8], LOOPBACK);

        // A datagram too big for the buffer fills it, and is an error.
        assert_eq!(
            sendto(sender, b"0123456789".as_ptr(), 10, 0, to.as_ptr(), 16),
            10
        );
        let got = recvfrom(receiver, buffer.as_mut_ptr(), 4, 0, null_mut(), null_mut());
        assert_eq!(got, SOCKET_ERROR);
        expect_error(WSAEMSGSIZE);
        assert_eq!(&buffer[..4], b"0123");

        // The biggest datagram.
        let mut size = 0u32;
        let mut length = 4;
        assert_eq!(
            getsockopt(
                receiver,
                0xffff,
                0x2003,
                (&raw mut size).cast(),
                &mut length
            ),
            0
        );
        assert_eq!(size, 65507);
        closesocket(sender);
        closesocket(receiver);
    }
}

#[test]
fn talks_over_ipv6() {
    unsafe {
        let server = socket(23, 1, 0);
        assert_ne!(server, INVALID_SOCKET);
        let mut address = [0u8; 28];
        address[0] = 23;
        address[23] = 1; // ::1
        assert_eq!(bind(server, address.as_ptr(), 28), 0);
        assert_eq!(listen(server, 1), 0);
        let mut name = [0u8; 28];
        let mut length = 28;
        assert_eq!(getsockname(server, name.as_mut_ptr(), &mut length), 0);
        assert_eq!(length, 28);
        assert_eq!(name[..2], [23, 0]);
        address[2..4].copy_from_slice(&name[2..4]);
        let client = socket(23, 1, 0);
        assert_eq!(connect(client, address.as_ptr(), 28), 0);
        let mut peer = [0u8; 28];
        let mut length = 28;
        let accepted = accept(server, peer.as_mut_ptr(), &mut length);
        assert_ne!(accepted, INVALID_SOCKET);
        assert_eq!(peer[8..24], address[8..24]);
        // A buffer for IPv4 is too small.
        let mut small = [0u8; 16];
        let mut length = 16;
        assert_eq!(
            getpeername(client, small.as_mut_ptr(), &mut length),
            SOCKET_ERROR
        );
        expect_error(WSAEFAULT);
        // Like Windows, IPv6 sockets don't take IPv4.
        let mut only = 0u32;
        let mut length = 4;
        assert_eq!(
            getsockopt(server, 41, 27, (&raw mut only).cast(), &mut length),
            0
        );
        assert_eq!(only, 1);
        for socket in [client, accepted, server] {
            closesocket(socket);
        }
    }
}

#[test]
fn selects_ready_sockets() {
    unsafe {
        let (client, accepted) = connected_pair();
        let now = [0i32, 0];
        let mut read = FdSet::of(&[accepted]);
        assert_eq!(
            select(0, read.pointer(), null_mut(), null_mut(), now.as_ptr()),
            0
        );
        assert!(read.sockets().is_empty());

        assert_eq!(send(client, b"x".as_ptr(), 1, 0), 1);
        let mut waiting = 0u32;
        wait_until(|| ioctlsocket(accepted, FIONREAD, &mut waiting) == 0 && waiting == 1);
        let soon = [5i32, 0];
        let mut read = FdSet::of(&[accepted, client]);
        let mut write = FdSet::of(&[client]);
        let ready = select(
            0,
            read.pointer(),
            write.pointer(),
            null_mut(),
            soon.as_ptr(),
        );
        assert_eq!(ready, 2);
        assert_eq!(read.sockets(), [accepted]);
        assert_eq!(write.sockets(), [client]);
        assert_eq!(__WSAFDIsSet(accepted, read.pointer()), 1);
        assert_eq!(__WSAFDIsSet(client, read.pointer()), 0);

        // Windows can't wait on nothing.
        assert_eq!(
            select(0, null_mut(), null_mut(), null_mut(), now.as_ptr()),
            SOCKET_ERROR
        );
        expect_error(WSAEINVAL);
        // A timeout waits.
        let start = Instant::now();
        let a_bit = [0i32, 100_000];
        let mut except = FdSet::of(&[accepted]);
        assert_eq!(
            select(0, null_mut(), null_mut(), except.pointer(), a_bit.as_ptr()),
            0
        );
        assert!(start.elapsed() >= Duration::from_millis(90));
        closesocket(client);
        closesocket(accepted);
    }
}

#[test]
fn connects_without_blocking() {
    unsafe {
        let (server, port) = listener();
        let client = socket(2, 1, 0);
        let mut on = 1u32;
        assert_eq!(ioctlsocket(client, FIONBIO, &mut on), 0);
        let started = connect(client, v4(LOOPBACK, port).as_ptr(), 16);
        if started == SOCKET_ERROR {
            expect_error(WSAEWOULDBLOCK);
        }
        let soon = [5i32, 0];
        let mut write = FdSet::of(&[client]);
        let mut except = FdSet::of(&[client]);
        let ready = select(
            0,
            null_mut(),
            write.pointer(),
            except.pointer(),
            soon.as_ptr(),
        );
        assert_eq!(ready, 1);
        assert_eq!(write.sockets(), [client]);
        assert!(except.sockets().is_empty());
        closesocket(client);
        closesocket(server);
    }
}

#[test]
fn waits_for_exceptions_after_connecting() {
    unsafe {
        let (server, port) = listener();
        let client = socket(2, 1, 0);
        let mut on = 1u32;
        assert_eq!(ioctlsocket(client, FIONBIO, &mut on), 0);
        connect(client, v4(LOOPBACK, port).as_ptr(), 16);
        // Connecting isn't an exception, so select waits it out.
        let soon = [0i32, 300_000];
        let mut except = FdSet::of(&[client]);
        let start = Instant::now();
        let ready = select(0, null_mut(), null_mut(), except.pointer(), soon.as_ptr());
        assert_eq!(ready, 0);
        assert!(start.elapsed() >= Duration::from_millis(250));
        closesocket(client);
        closesocket(server);
    }
}

#[test]
fn reports_failed_connections() {
    unsafe {
        let client = socket(2, 1, 0);
        let mut on = 1u32;
        assert_eq!(ioctlsocket(client, FIONBIO, &mut on), 0);
        let started = connect(client, v4(LOOPBACK, closed_port()).as_ptr(), 16);
        if started == SOCKET_ERROR && last_error() == WSAECONNREFUSED {
            // macOS can refuse straight away.
            closesocket(client);
            return;
        }
        let soon = [5i32, 0];
        let mut write = FdSet::of(&[client]);
        let mut except = FdSet::of(&[client]);
        let ready = select(
            0,
            null_mut(),
            write.pointer(),
            except.pointer(),
            soon.as_ptr(),
        );
        assert_eq!(ready, 1);
        assert!(write.sockets().is_empty());
        assert_eq!(except.sockets(), [client]);
        let mut error = 0u32;
        let mut length = 4;
        assert_eq!(
            getsockopt(client, 0xffff, 0x1007, (&raw mut error).cast(), &mut length),
            0
        );
        assert_eq!(error, WSAECONNREFUSED);
        closesocket(client);
    }
}

#[test]
fn sets_and_gets_options() {
    unsafe {
        let fd = socket(2, 1, 6);
        let get = |level, name| {
            let mut value = [0u8; 8];
            let mut length = 8;
            assert_eq!(
                getsockopt(fd, level, name, value.as_mut_ptr(), &mut length),
                0
            );
            value[..length as usize].to_vec()
        };
        let set = |level, name, value: &[u8]| {
            setsockopt(fd, level, name, value.as_ptr(), value.len() as i32)
        };
        // SO_RCVTIMEO is in milliseconds.
        assert_eq!(set(0xffff, 0x1006, &1500u32.to_le_bytes()), 0);
        assert_eq!(get(0xffff, 0x1006), 1500u32.to_le_bytes());
        // SO_REUSEADDR, read back as TRUE.
        assert_eq!(set(0xffff, 0x4, &1u32.to_le_bytes()), 0);
        assert_eq!(get(0xffff, 0x4), 1u32.to_le_bytes());
        // SO_LINGER is two 16-bit numbers.
        assert_eq!(set(0xffff, 0x80, &[1, 0, 7, 0]), 0);
        assert_eq!(get(0xffff, 0x80), [1, 0, 7, 0]);
        // SO_DONTLINGER
        assert_eq!(get(0xffff, !0x80), 0u32.to_le_bytes());
        assert_eq!(set(0xffff, !0x80, &1u32.to_le_bytes()), 0);
        assert_eq!(get(0xffff, 0x80)[..2], [0, 0]);
        // SO_TYPE and SO_ERROR
        assert_eq!(get(0xffff, 0x1008), 1u32.to_le_bytes());
        assert_eq!(get(0xffff, 0x1007), 0u32.to_le_bytes());
        // TCP_NODELAY, with one byte.
        assert_eq!(set(6, 1, &[1]), 0);
        assert_eq!(get(6, 1), 1u32.to_le_bytes());
        // SO_EXCLUSIVEADDRUSE has nothing to do.
        assert_eq!(set(0xffff, !0x4, &1u32.to_le_bytes()), 0);
        assert_eq!(set(0xffff, 0x9999, &1u32.to_le_bytes()), SOCKET_ERROR);
        expect_error(WSAENOPROTOOPT);
        assert_eq!(set(0x1234, 1, &1u32.to_le_bytes()), SOCKET_ERROR);
        expect_error(WSAEINVAL);
        // Too small for the answer.
        let mut value = 0u8;
        let mut length = 1;
        assert_eq!(
            getsockopt(fd, 0xffff, 0x1008, &mut value, &mut length),
            SOCKET_ERROR
        );
        expect_error(WSAEFAULT);
        closesocket(fd);

        // Winsock 1.1 numbers IP_TTL 7, and Winsock 2 numbers it 4.
        let udp = socket(2, 2, 17);
        let ttl = 33u32.to_le_bytes();
        assert_eq!(ws1_setsockopt(udp, 0, 7, ttl.as_ptr(), 4), 0);
        let mut value = [0u8; 4];
        let mut length = 4;
        assert_eq!(getsockopt(udp, 0, 4, value.as_mut_ptr(), &mut length), 0);
        assert_eq!(value, ttl);
        // IP_MULTICAST_TTL takes a DWORD on Windows.
        assert_eq!(setsockopt(udp, 0, 10, 5u32.to_le_bytes().as_ptr(), 4), 0);
        assert_eq!(getsockopt(udp, 0, 10, value.as_mut_ptr(), &mut length), 0);
        assert_eq!(value, 5u32.to_le_bytes());
        closesocket(udp);
    }
}

/// An ADDRINFOA list, as (family, socktype, address).
fn addresses(list: *mut AddrInfo) -> Vec<(i32, i32, Vec<u8>)> {
    let mut found = Vec::new();
    let mut entry = list;
    while let Some(info) = unsafe { entry.as_ref() } {
        let address = unsafe { slice::from_raw_parts(info.addr, info.addrlen) }.to_vec();
        found.push((info.family, info.socktype, address));
        entry = info.next;
    }
    found
}

fn no_hints() -> AddrInfo {
    AddrInfo {
        flags: 0,
        family: 0,
        socktype: 0,
        protocol: 0,
        addrlen: 0,
        canonname: null_mut(),
        addr: null_mut(),
        next: null_mut(),
    }
}

#[test]
fn looks_up_addresses() {
    unsafe {
        let mut list = null_mut();
        let hints = AddrInfo {
            family: 2,
            socktype: 1,
            ..no_hints()
        };
        assert_eq!(
            getaddrinfo(c"localhost".as_ptr(), c"80".as_ptr(), &hints, &mut list),
            0
        );
        let found = addresses(list);
        assert!(!found.is_empty());
        for (family, socktype, address) in &found {
            assert_eq!((*family, *socktype, address.len()), (2, 1, 16));
            assert_eq!(address[..2], [2, 0]);
            assert_eq!(port_of(address), 80);
        }
        assert!(
            found
                .iter()
                .any(|(_, _, address)| address[4..8] == LOOPBACK)
        );
        freeaddrinfo(list);

        // IPv6, and AI_NUMERICHOST.
        let hints = AddrInfo {
            family: 23,
            flags: 4,
            ..no_hints()
        };
        assert_eq!(
            getaddrinfo(c"::1".as_ptr(), c"8080".as_ptr(), &hints, &mut list),
            0
        );
        let found = addresses(list);
        let (family, _, address) = &found[0];
        assert_eq!((*family, address.len()), (23, 28));
        assert_eq!(address[..2], [23, 0]);
        assert_eq!(port_of(address), 8080);
        assert_eq!(address[8..24], std::net::Ipv6Addr::LOCALHOST.octets());
        freeaddrinfo(list);

        // Without hints, each address is listed once.
        assert_eq!(
            getaddrinfo(c"127.0.0.1".as_ptr(), null(), null(), &mut list),
            0
        );
        let found = addresses(list);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, 0);
        freeaddrinfo(list);

        // AI_NUMERICSERV is numbered differently on macOS.
        let hints = AddrInfo {
            flags: 8,
            ..no_hints()
        };
        let error = getaddrinfo(c"127.0.0.1".as_ptr(), c"http".as_ptr(), &hints, &mut list);
        assert_ne!(error, 0);
        assert!(list.is_null());

        let error = getaddrinfo(c"no-such-host.invalid".as_ptr(), null(), null(), &mut list);
        assert!([WSAHOST_NOT_FOUND, WSANO_DATA, WSATRY_AGAIN].contains(&(error as u32)));
        assert_eq!(
            getaddrinfo(null(), null(), null(), &mut list),
            WSAHOST_NOT_FOUND as i32
        );
    }
}

#[test]
fn looks_up_names() {
    unsafe {
        let address = v4(LOOPBACK, 80);
        let mut host = [0 as c_char; 64];
        let mut service = [0 as c_char; 32];
        // NI_NUMERICHOST | NI_NUMERICSERV
        let error = getnameinfo(
            address.as_ptr(),
            16,
            host.as_mut_ptr(),
            64,
            service.as_mut_ptr(),
            32,
            2 | 8,
        );
        assert_eq!(error, 0);
        assert_eq!(c_text(host.as_ptr()), "127.0.0.1");
        assert_eq!(c_text(service.as_ptr()), "80");
        let error = getnameinfo(address.as_ptr(), 4, host.as_mut_ptr(), 64, null_mut(), 0, 0);
        assert_eq!(error, WSAEFAULT as i32);

        let entry = gethostbyaddr(LOOPBACK.as_ptr(), 4, 2).as_ref().unwrap();
        assert_eq!(c_text(entry.name), "localhost");
        assert_eq!(*entry.addresses.cast::<*const [u8; 4]>().read(), LOOPBACK);

        let mut name = [0 as c_char; 256];
        assert_eq!(gethostname(name.as_mut_ptr(), 256), 0);
        assert!(!c_text(name.as_ptr()).is_empty());
        assert_eq!(gethostname(name.as_mut_ptr(), 1), SOCKET_ERROR);
    }
}

#[test]
fn looks_up_hosts() {
    unsafe {
        for name in [c"localhost", c"127.0.0.1"] {
            let entry = gethostbyname(name.as_ptr()).as_ref().unwrap();
            assert_eq!((entry.family, entry.length), (2, 4));
            assert!(!c_text(entry.name).is_empty());
            assert!(entry.aliases.read().is_null());
            assert_eq!(*entry.addresses.read().cast::<[u8; 4]>(), LOOPBACK);
        }
        assert!(gethostbyname(c"no-such-host.invalid".as_ptr()).is_null());
    }
}

#[test]
fn looks_up_services() {
    unsafe {
        let entry = getservbyname(c"http".as_ptr(), c"tcp".as_ptr())
            .as_ref()
            .unwrap();
        assert_eq!(c_text(entry.name), "http");
        assert_eq!(c_text(entry.protocol), "tcp");
        assert_eq!(entry.port as u16, htons(80));
        let entry = getservbyport(i32::from(htons(443)), c"tcp".as_ptr())
            .as_ref()
            .unwrap();
        assert_eq!(c_text(entry.name), "https");
        assert!(getservbyname(c"no-such-service".as_ptr(), null()).is_null());
    }
}

#[test]
fn converts_addresses() {
    unsafe {
        assert_eq!(htons(0x1234), 0x3412);
        assert_eq!(htonl(0x1234_5678), 0x7856_3412);
        assert_eq!(ntohs(htons(80)), 80);
        assert_eq!(ntohl(htonl(7)), 7);
        assert_eq!(
            inet_addr(c"1.2.3.4".as_ptr()),
            u32::from_ne_bytes([1, 2, 3, 4])
        );
        assert_eq!(inet_addr(c"not an address".as_ptr()), u32::MAX);
        assert_eq!(
            c_text(inet_ntoa(u32::from_ne_bytes([10, 0, 0, 7]))),
            "10.0.0.7"
        );

        let mut address = [0u8; 16];
        assert_eq!(
            inet_pton(2, c"10.1.2.3".as_ptr(), address.as_mut_ptr().cast()),
            1
        );
        assert_eq!(address[..4], [10, 1, 2, 3]);
        assert_eq!(
            inet_pton(2, c"nope".as_ptr(), address.as_mut_ptr().cast()),
            0
        );
        assert_eq!(
            inet_pton(23, c"::1".as_ptr(), address.as_mut_ptr().cast()),
            1
        );
        assert_eq!(address[15], 1);
        assert_eq!(
            inet_pton(5, c"::1".as_ptr(), address.as_mut_ptr().cast()),
            -1
        );

        let mut text = [0 as c_char; 64];
        assert!(!inet_ntop(23, address.as_ptr(), text.as_mut_ptr(), 64).is_null());
        assert_eq!(c_text(text.as_ptr()), "::1");
        assert!(inet_ntop(2, address.as_ptr(), text.as_mut_ptr(), 3).is_null());
    }
}

#[test]
fn looks_up_hosts_in_the_background() {
    unsafe {
        let mut buffer = vec![0u64; 128];
        let place = buffer.as_mut_ptr().cast::<u8>();
        let id = WSAAsyncGetHostByName(0x1234, 0x400, c"localhost".as_ptr(), place, 1024);
        assert_ne!(id, 0);
        let entry = place.cast::<HostEnt>();
        wait_until(|| !std::ptr::read_volatile(&raw const (*entry).name).is_null());
        thread::sleep(Duration::from_millis(10));
        let entry = &*entry;
        assert_eq!((entry.family, entry.length), (2, 4));
        // Everything is in the buffer.
        let inside = |pointer: usize| (place as usize..place as usize + 1024).contains(&pointer);
        assert!(inside(entry.name as usize) && inside(entry.addresses as usize));
        assert_eq!(*entry.addresses.read().cast::<[u8; 4]>(), LOOPBACK);
        // It's finished, so it can't be cancelled.
        assert_eq!(WSACancelAsyncRequest(id), SOCKET_ERROR);
        expect_error(WSAEALREADY);
    }
}

#[test]
fn watches_sockets_for_messages() {
    unsafe {
        let (client, accepted) = connected_pair();
        // FD_READ | FD_CLOSE makes the socket non-blocking.
        assert_eq!(WSAAsyncSelect(accepted, 0x1234, 0x401, 0x21), 0);
        let mut buffer = [0u8; 4];
        assert_eq!(recv(accepted, buffer.as_mut_ptr(), 4, 0), SOCKET_ERROR);
        expect_error(WSAEWOULDBLOCK);
        // It can't be made blocking while it's watched.
        let mut off = 0u32;
        assert_eq!(ioctlsocket(accepted, FIONBIO, &mut off), SOCKET_ERROR);
        assert_eq!(send(client, b"hi".as_ptr(), 2, 0), 2);
        wait_until(|| recv(accepted, buffer.as_mut_ptr(), 4, 0) == 2);
        assert_eq!(WSAAsyncSelect(accepted, 0, 0, 0), 0);
        assert_eq!(ioctlsocket(accepted, FIONBIO, &mut off), 0);
        closesocket(client);
        closesocket(accepted);
    }
}

// ---- HTTP ----

/// What the test server got.
struct Received {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Received {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map_or("", |(_, value)| value)
    }
}

fn reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

/// The test server's answers.
fn respond(request: &Received) -> Vec<u8> {
    match request.path.as_str() {
        "/hello" => reply(
            "200 OK",
            "Content-Type: text/plain\r\nX-Test: yes\r\nX-Twice: one\r\nX-Twice: two\r\n\
             Date: Sun, 06 Nov 1994 08:49:37 GMT\r\n",
            b"Hello, world!",
        ),
        "/echo" => {
            let mut body = format!(
                "{}\n{}\n{}\n",
                request.method,
                request.header("X-Game"),
                request.header("User-Agent")
            )
            .into_bytes();
            body.extend_from_slice(&request.body);
            reply("200 OK", "", &body)
        }
        "/chunked" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
            3\r\nHel\r\n3;note=x\r\nlo!\r\n0\r\nTrailer: x\r\n\r\n"
            .to_vec(),
        // No length, so it ends when the connection closes.
        "/big" => {
            let mut response = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
            response.extend(big_body());
            response
        }
        "/redirect" => reply("302 Found", "Location: /hello\r\n", b""),
        // Answers late, or not at all.
        "/slow" => {
            thread::sleep(Duration::from_millis(1500));
            reply("200 OK", "", b"late")
        }
        "/silent" => {
            thread::sleep(Duration::from_secs(5));
            Vec::new()
        }
        _ => reply("404 Not Found", "", b"missing"),
    }
}

fn big_body() -> Vec<u8> {
    (0..300_000u32).map(|n| (n % 251) as u8).collect()
}

/// Starts a small HTTP server for a test. Returns its port.
fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || answer(stream));
        }
    });
    port
}

fn answer(mut stream: TcpStream) {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(count) => data.extend_from_slice(&chunk[..count]),
        }
    };
    let head = String::from_utf8_lossy(&data[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let mut request = Received {
        method: first.next().unwrap_or("").to_string(),
        path: first.next().unwrap_or("").to_string(),
        headers: lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
            .collect(),
        body: data[end + 4..].to_vec(),
    };
    let length: usize = request.header("Content-Length").parse().unwrap_or(0);
    while request.body.len() < length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => request.body.extend_from_slice(&chunk[..count]),
        }
    }
    let _ = stream.write_all(&respond(&request));
}

/// A WinHTTP request on the test server.
fn winhttp_request(port: u16, verb: &str, path: &str, flags: u32) -> (usize, usize, usize) {
    unsafe {
        let session = WinHttpOpen(w("justOnMac test").as_ptr(), 0, null(), null(), flags);
        assert_ne!(session, 0);
        let connect = WinHttpConnect(session, w("127.0.0.1").as_ptr(), port, 0);
        assert_ne!(connect, 0);
        let request = WinHttpOpenRequest(
            connect,
            w(verb).as_ptr(),
            w(path).as_ptr(),
            null(),
            null(),
            null(),
            0,
        );
        assert_ne!(request, 0);
        (session, connect, request)
    }
}

fn close_all(handles: [usize; 3]) {
    for handle in handles.into_iter().rev() {
        assert_eq!(unsafe { WinHttpCloseHandle(handle) }, 1);
    }
}

/// Reads the whole body with WinHTTP.
fn winhttp_body(request: usize, chunk: usize) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let mut available = 0u32;
        assert_eq!(
            unsafe { WinHttpQueryDataAvailable(request, &mut available) },
            1
        );
        if available == 0 {
            return body;
        }
        let mut buffer = vec![0u8; chunk];
        let mut read = 0u32;
        assert_eq!(
            unsafe { WinHttpReadData(request, buffer.as_mut_ptr(), chunk as u32, &mut read) },
            1
        );
        body.extend_from_slice(&buffer[..read as usize]);
    }
}

/// A header, as text, with WinHTTP.
fn winhttp_header(request: usize, level: u32, name: &str) -> Option<String> {
    let mut buffer = [0u16; 512];
    let mut length = 1024u32;
    let name = w(name);
    let name = if name.len() > 1 {
        name.as_ptr()
    } else {
        null()
    };
    let found = unsafe {
        WinHttpQueryHeaders(
            request,
            level,
            name,
            buffer.as_mut_ptr().cast(),
            &mut length,
            null_mut(),
        )
    };
    (found == 1).then(|| from_wide(&buffer[..length as usize / 2]))
}

fn winhttp_number(request: usize, level: u32) -> u32 {
    let mut number = 0u32;
    let mut length = 4u32;
    let found = unsafe {
        WinHttpQueryHeaders(
            request,
            level | 0x2000_0000,
            null(),
            (&raw mut number).cast(),
            &mut length,
            null_mut(),
        )
    };
    assert_eq!(found, 1);
    number
}

#[test]
fn gets_with_winhttp() {
    let port = serve();
    let (session, connect, request) = winhttp_request(port, "GET", "/hello", 0);
    unsafe {
        assert_eq!(WinHttpCheckPlatform(), 1);
        assert_eq!(WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0), 1);
        assert_eq!(WinHttpReceiveResponse(request, null_mut()), 1);
    }
    assert_eq!(winhttp_number(request, 19), 200);
    assert_eq!(winhttp_number(request, 5), 13);
    assert_eq!(winhttp_header(request, 20, "").as_deref(), Some("OK"));
    assert_eq!(
        winhttp_header(request, 65535, "x-test").as_deref(),
        Some("yes")
    );
    assert_eq!(
        winhttp_header(request, 1, "").as_deref(),
        Some("text/plain")
    );
    assert_eq!(winhttp_header(request, 65535, "X-Missing"), None);
    let raw = winhttp_header(request, 22, "").unwrap();
    assert!(raw.starts_with("HTTP/1.1 200 OK\r\n"), "{raw}");
    assert!(
        raw.contains("\r\nX-Test: yes\r\n") && raw.ends_with("\r\n\r\n"),
        "{raw}"
    );
    unsafe {
        // The Date header, as a SYSTEMTIME.
        let mut time = [0u16; 8];
        let mut length = 16u32;
        let level = 9 | 0x4000_0000;
        assert_eq!(
            WinHttpQueryHeaders(
                request,
                level,
                null(),
                time.as_mut_ptr().cast(),
                &mut length,
                null_mut()
            ),
            1
        );
        assert_eq!(time, [1994, 11, 0, 6, 8, 49, 37, 0]);
        // Too small a buffer says how big it needs to be.
        let mut buffer = [0u16; 1];
        let mut length = 2u32;
        let name = w("X-Test");
        let found = WinHttpQueryHeaders(
            request,
            65535,
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut length,
            null_mut(),
        );
        assert_eq!((found, length), (0, 8));
        // Headers with the same name, by index.
        let name = w("X-Twice");
        let mut values = Vec::new();
        let mut index = 0u32;
        loop {
            let mut buffer = [0u16; 32];
            let mut length = 64u32;
            let found = WinHttpQueryHeaders(
                request,
                65535,
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut length,
                &mut index,
            );
            if found == 0 {
                break;
            }
            values.push(from_wide(&buffer));
        }
        assert_eq!(values, ["one", "two"]);
        assert_eq!(index, 2);
    }
    assert_eq!(winhttp_body(request, 5), b"Hello, world!");
    close_all([session, connect, request]);
    assert_eq!(unsafe { WinHttpCloseHandle(request) }, 0);
}

#[test]
fn posts_with_winhttp() {
    let port = serve();
    let (session, connect, request) = winhttp_request(port, "POST", "/echo", 0);
    unsafe {
        let header = w("X-Game: jc3\r\n");
        assert_eq!(
            WinHttpAddRequestHeaders(request, header.as_ptr(), u32::MAX, 0x2000_0000),
            1
        );
        // ADD_IF_NEW fails when it's there.
        let again = w("X-Game: other");
        assert_eq!(
            WinHttpAddRequestHeaders(request, again.as_ptr(), u32::MAX, 0x1000_0000),
            0
        );
        let body = b"payload";
        assert_eq!(
            WinHttpSendRequest(request, null(), 0, body.as_ptr(), 7, 7, 0),
            1
        );
        assert_eq!(WinHttpReceiveResponse(request, null_mut()), 1);
    }
    assert_eq!(
        winhttp_header(request, 65535 | 0x8000_0000, "X-Game").as_deref(),
        Some("jc3")
    );
    let body = winhttp_body(request, 64);
    assert_eq!(
        String::from_utf8(body).unwrap(),
        "POST\njc3\njustOnMac test\npayload"
    );
    close_all([session, connect, request]);
}

#[test]
fn reads_every_kind_of_body() {
    let port = serve();
    for (path, expected) in [
        ("/chunked", b"Hello!".to_vec()),
        ("/big", big_body()),
        ("/redirect", b"Hello, world!".to_vec()),
    ] {
        let (session, connect, request) = winhttp_request(port, "GET", path, 0);
        unsafe {
            assert_eq!(WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0), 1);
            assert_eq!(WinHttpReceiveResponse(request, null_mut()), 1);
        }
        assert_eq!(winhttp_number(request, 19), 200, "{path}");
        assert!(winhttp_body(request, 7000) == expected, "{path}");
        close_all([session, connect, request]);
    }
    let (session, connect, request) = winhttp_request(port, "GET", "/missing", 0);
    unsafe {
        assert_eq!(WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0), 1);
        assert_eq!(WinHttpReceiveResponse(request, null_mut()), 1);
    }
    assert_eq!(winhttp_number(request, 19), 404);
    assert_eq!(
        winhttp_header(request, 20, "").as_deref(),
        Some("Not Found")
    );
    close_all([session, connect, request]);
}

#[test]
fn fails_to_connect_with_winhttp() {
    for flags in [0, 0x0080_0000] {
        let (session, connect, request) = winhttp_request(closed_port(), "GET", "/", 0);
        // Plain HTTP goes over a socket, and HTTPS through NSURLSession.
        if flags != 0 {
            close_all([session, connect, request]);
            let session = unsafe { WinHttpOpen(null(), 0, null(), null(), 0) };
            let connect =
                unsafe { WinHttpConnect(session, w("127.0.0.1").as_ptr(), closed_port(), 0) };
            let request = unsafe {
                WinHttpOpenRequest(
                    connect,
                    null(),
                    w("/").as_ptr(),
                    null(),
                    null(),
                    null(),
                    flags,
                )
            };
            assert_eq!(
                unsafe { WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0) },
                0
            );
            expect_error(12029);
            close_all([session, connect, request]);
            continue;
        }
        assert_eq!(
            unsafe { WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0) },
            0
        );
        expect_error(12029);
        // Nothing to receive.
        close_all([session, connect, request]);
    }
}

/// What the asynchronous test's callback saw, by request context.
#[derive(Default)]
struct Callbacks {
    statuses: Vec<u32>,
    body: Vec<u8>,
    error: Option<(usize, u32)>,
    secure_flags: u32,
    done: bool,
    closed: bool,
}

static CALLBACKS: Mutex<BTreeMap<usize, Callbacks>> = Mutex::new(BTreeMap::new());

fn with_callbacks<T>(context: usize, work: impl FnOnce(&mut Callbacks) -> T) -> T {
    work(CALLBACKS.lock().unwrap().entry(context).or_default())
}

/// Drives a request the way asynchronous WinHTTP programs do: each callback
/// starts the next step.
unsafe extern "win64" fn callback(
    handle: usize,
    context: usize,
    status: u32,
    info: *mut c_void,
    length: u32,
) {
    static BUFFERS: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());
    with_callbacks(context, |seen| seen.statuses.push(status));
    unsafe {
        match status {
            // SENDREQUEST_COMPLETE
            0x40_0000 => assert_eq!(WinHttpReceiveResponse(handle, null_mut()), 1),
            // HEADERS_AVAILABLE, then READ_COMPLETE
            0x2_0000 | 0x8_0000 => {
                if status == 0x8_0000 {
                    let data = slice::from_raw_parts(info.cast::<u8>(), length as usize);
                    with_callbacks(context, |seen| seen.body.extend_from_slice(data));
                }
                assert_eq!(WinHttpQueryDataAvailable(handle, null_mut()), 1);
            }
            // DATA_AVAILABLE
            0x4_0000 => {
                let available = info.cast::<u32>().read();
                if available == 0 {
                    with_callbacks(context, |seen| seen.done = true);
                    return;
                }
                let buffer = *BUFFERS.lock().unwrap().entry(context).or_insert_with(|| {
                    Box::leak(vec![0u8; 65536].into_boxed_slice()).as_mut_ptr() as usize
                });
                let count = available.min(65536);
                assert_eq!(
                    WinHttpReadData(handle, buffer as *mut u8, count, null_mut()),
                    1
                );
            }
            // SECURE_FAILURE
            0x1_0000 => {
                let flags = info.cast::<u32>().read();
                with_callbacks(context, |seen| seen.secure_flags = flags);
            }
            // REQUEST_ERROR
            0x20_0000 => {
                let result = info.cast::<[usize; 2]>().read();
                with_callbacks(context, |seen| {
                    seen.error = Some((result[0], result[1] as u32));
                    seen.done = true;
                });
            }
            // HANDLE_CLOSING
            0x800 => {
                assert_eq!(info.cast::<usize>().read(), handle);
                with_callbacks(context, |seen| seen.closed = true);
            }
            _ => {}
        }
    }
}

/// Starts an asynchronous WinHTTP request, and waits until it's done.
fn send_async(port: u16, path: &str, open_flags: u32, context: usize) -> [usize; 3] {
    // WINHTTP_FLAG_ASYNC
    let session = unsafe { WinHttpOpen(null(), 0, null(), null(), 0x1000_0000) };
    let connect = unsafe { WinHttpConnect(session, w("127.0.0.1").as_ptr(), port, 0) };
    let request = unsafe {
        WinHttpOpenRequest(
            connect,
            null(),
            w(path).as_ptr(),
            null(),
            null(),
            null(),
            open_flags,
        )
    };
    let previous =
        unsafe { WinHttpSetStatusCallback(request, callback as *const () as usize, u32::MAX, 0) };
    assert_eq!(previous, 0);
    assert_eq!(
        unsafe { WinHttpSendRequest(request, null(), 0, null(), 0, 0, context) },
        1
    );
    wait_until(|| with_callbacks(context, |seen| seen.done));
    [session, connect, request]
}

#[test]
fn gets_asynchronously_with_winhttp() {
    let port = serve();
    let handles = send_async(port, "/big", 0, 1);
    with_callbacks(1, |seen| {
        assert_eq!(seen.error, None);
        assert!(seen.body == big_body());
        assert_eq!(seen.statuses[..2], [0x40_0000, 0x2_0000]);
    });
    close_all(handles);
    wait_until(|| with_callbacks(1, |seen| seen.closed));
    assert_eq!(
        with_callbacks(1, |seen| *seen.statuses.last().unwrap()),
        0x800
    );
}

#[test]
fn sends_without_waiting_for_the_response() {
    let port = serve();
    let (session, connect, request) = winhttp_request(port, "GET", "/slow", 0);
    let start = Instant::now();
    assert_eq!(
        unsafe { WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0) },
        1
    );
    assert!(start.elapsed() < Duration::from_millis(1000));
    assert_eq!(unsafe { WinHttpReceiveResponse(request, null_mut()) }, 1);
    assert!(start.elapsed() >= Duration::from_millis(1400));
    assert_eq!(winhttp_body(request, 64), b"late");
    close_all([session, connect, request]);
}

#[test]
fn closing_cancels_what_is_still_going() {
    let port = serve();
    // WINHTTP_FLAG_ASYNC
    let session = unsafe { WinHttpOpen(null(), 0, null(), null(), 0x1000_0000) };
    let connect = unsafe { WinHttpConnect(session, w("127.0.0.1").as_ptr(), port, 0) };
    let path = w("/silent");
    let request =
        unsafe { WinHttpOpenRequest(connect, null(), path.as_ptr(), null(), null(), null(), 0) };
    unsafe { WinHttpSetStatusCallback(request, callback as *const () as usize, u32::MAX, 0) };
    let context = 10;
    assert_eq!(
        unsafe { WinHttpSendRequest(request, null(), 0, null(), 0, 0, context) },
        1
    );
    // The callback asks for the response, which doesn't come.
    wait_until(|| with_callbacks(context, |seen| seen.statuses.contains(&0x40_0000)));
    close_all([session, connect, request]);
    wait_until(|| with_callbacks(context, |seen| seen.closed));
    with_callbacks(context, |seen| {
        // API_RECEIVE_RESPONSE and ERROR_WINHTTP_OPERATION_CANCELLED
        assert_eq!(seen.error, Some((1, 12017)));
        assert_eq!(seen.statuses.last(), Some(&0x800));
    });
}

/// The statuses each request got, for [`closing_while_calling`].
static STATUSES: Mutex<BTreeMap<usize, Vec<u32>>> = Mutex::new(BTreeMap::new());

unsafe extern "win64" fn record(handle: usize, _: usize, status: u32, _: *mut c_void, _: u32) {
    STATUSES
        .lock()
        .unwrap()
        .entry(handle)
        .or_default()
        .push(status);
}

#[test]
fn closing_while_calling() {
    // A call that succeeds while the handle is being closed still finishes,
    // with a callback, before HANDLE_CLOSING. One that's too late fails.
    let port = closed_port();
    let mut succeeded = 0;
    for attempt in 0..300 {
        // WINHTTP_FLAG_ASYNC, and WINHTTP_FLAG_SECURE, whose requests take a
        // while to start.
        let session = unsafe { WinHttpOpen(null(), 0, null(), null(), 0x1000_0000) };
        let connect = unsafe { WinHttpConnect(session, w("127.0.0.1").as_ptr(), port, 0) };
        let path = w("/");
        let request = unsafe {
            WinHttpOpenRequest(
                connect,
                null(),
                path.as_ptr(),
                null(),
                null(),
                null(),
                0x80_0000,
            )
        };
        unsafe { WinHttpSetStatusCallback(request, record as *const () as usize, u32::MAX, 0) };
        let closer = thread::spawn(move || {
            let wait = Instant::now() + Duration::from_micros(attempt as u64 % 30 * 50);
            while Instant::now() < wait {}
            assert_eq!(unsafe { WinHttpCloseHandle(request) }, 1);
        });
        let sent = unsafe { WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0) };
        closer.join().unwrap();
        let closed = || {
            STATUSES
                .lock()
                .unwrap()
                .get(&request)?
                .contains(&0x800)
                .then_some(())
        };
        wait_until(|| closed().is_some());
        let statuses = STATUSES.lock().unwrap().remove(&request).unwrap();
        assert_eq!(statuses.last(), Some(&0x800));
        // SENDREQUEST_COMPLETE or REQUEST_ERROR
        let finished = statuses.iter().any(|&s| s == 0x40_0000 || s == 0x20_0000);
        assert_eq!(finished, sent == 1, "{attempt}: {statuses:x?}");
        succeeded += sent;
        for handle in [connect, session] {
            assert_eq!(unsafe { WinHttpCloseHandle(handle) }, 1);
        }
    }
    assert!(succeeded > 0);
}

#[test]
fn fails_asynchronously_with_winhttp() {
    let handles = send_async(closed_port(), "/", 0, 2);
    // API_SEND_REQUEST and ERROR_WINHTTP_CANNOT_CONNECT
    assert_eq!(with_callbacks(2, |seen| seen.error), Some((5, 12029)));
    close_all(handles);

    // A server that doesn't speak TLS, for an HTTPS request.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.write_all(b"this isn't TLS\r\n\r\n");
        }
    });
    let handles = send_async(port, "/", 0x0080_0000, 3);
    let (api, error) = with_callbacks(3, |seen| seen.error).unwrap();
    assert_eq!(api, 5);
    // ERROR_WINHTTP_SECURE_FAILURE, or the connection closing.
    assert!([12175, 12030].contains(&error), "{error}");
    if error == 12175 {
        assert_ne!(with_callbacks(3, |seen| seen.secure_flags), 0);
    }
    close_all(handles);
}

/// URL_COMPONENTS asking for every part as a pointer into the URL.
fn pointer_parts() -> UrlComponents {
    UrlComponents {
        size: size_of::<UrlComponents>() as u32,
        scheme: null_mut(),
        scheme_length: 1,
        scheme_number: 0,
        host: null_mut(),
        host_length: 1,
        port: 0,
        user: null_mut(),
        user_length: 1,
        password: null_mut(),
        password_length: 1,
        path: null_mut(),
        path_length: 1,
        extra: null_mut(),
        extra_length: 1,
    }
}

fn part(pointer: *const u16, length: u32) -> String {
    match pointer.is_null() {
        true => String::new(),
        false => {
            String::from_utf16_lossy(unsafe { slice::from_raw_parts(pointer, length as usize) })
        }
    }
}

#[test]
fn cracks_urls() {
    unsafe {
        let url = w("https://user:pass@example.com:8443/path/to%20file?x=1#top");
        let mut parts = pointer_parts();
        assert_eq!(WinHttpCrackUrl(url.as_ptr(), 0, 0, &mut parts), 1);
        assert_eq!((parts.scheme_number, parts.port), (2, 8443));
        assert_eq!(part(parts.scheme, parts.scheme_length), "https");
        assert_eq!(part(parts.host, parts.host_length), "example.com");
        assert_eq!(part(parts.user, parts.user_length), "user");
        assert_eq!(part(parts.password, parts.password_length), "pass");
        assert_eq!(part(parts.path, parts.path_length), "/path/to%20file");
        assert_eq!(part(parts.extra, parts.extra_length), "?x=1#top");

        // Copied, and decoded.
        let mut host = [0u16; 64];
        let mut path = [0u16; 64];
        let mut parts = UrlComponents {
            host: host.as_mut_ptr(),
            host_length: 64,
            path: path.as_mut_ptr(),
            path_length: 64,
            ..pointer_parts()
        };
        assert_eq!(WinHttpCrackUrl(url.as_ptr(), 0, 0x1000_0000, &mut parts), 1);
        assert_eq!(
            (from_wide(&host), parts.host_length),
            ("example.com".into(), 11)
        );
        assert_eq!(from_wide(&path), "/path/to file");
        // Too small.
        let mut parts = UrlComponents {
            host: host.as_mut_ptr(),
            host_length: 4,
            ..pointer_parts()
        };
        assert_eq!(WinHttpCrackUrl(url.as_ptr(), 0, 0, &mut parts), 0);
        assert_eq!(parts.host_length, 12);

        let mut parts = pointer_parts();
        let url = w("http://a.example");
        assert_eq!(WinHttpCrackUrl(url.as_ptr(), 0, 0, &mut parts), 1);
        assert_eq!(
            (parts.scheme_number, parts.port, parts.path_length),
            (1, 80, 0)
        );
        // A length leaves out the rest.
        let url = w("http://a.example/one/two");
        let mut parts = pointer_parts();
        assert_eq!(WinHttpCrackUrl(url.as_ptr(), 20, 0, &mut parts), 1);
        assert_eq!(part(parts.path, parts.path_length), "/one");
        for bad in ["ftp://a.example/", "nonsense", "http://a.example:99999/"] {
            let url = w(bad);
            assert_eq!(
                WinHttpCrackUrl(url.as_ptr(), 0, 0, &mut pointer_parts()),
                0,
                "{bad}"
            );
        }
    }
}

/// HttpQueryInfoW's number for a header.
fn wininet_number(request: usize, level: u32) -> u32 {
    let mut number = 0u32;
    let mut length = 4u32;
    let found = unsafe {
        HttpQueryInfoW(
            request,
            level | 0x2000_0000,
            (&raw mut number).cast(),
            &mut length,
            null_mut(),
        )
    };
    assert_eq!(found, 1);
    number
}

/// The whole body, with InternetReadFile.
fn wininet_body(request: usize) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let mut buffer = [0u8; 4096];
        let mut read = 0u32;
        assert_eq!(
            unsafe { InternetReadFile(request, buffer.as_mut_ptr(), 4096, &mut read) },
            1
        );
        if read == 0 {
            return body;
        }
        body.extend_from_slice(&buffer[..read as usize]);
    }
}

#[test]
fn opens_urls_with_wininet() {
    let port = serve();
    unsafe {
        let session = InternetOpenA(c"justOnMac test".as_ptr(), 0, null(), null(), 0);
        assert_ne!(session, 0);
        let url = format!("http://127.0.0.1:{port}/hello\0");
        let request = InternetOpenUrlA(session, url.as_ptr().cast(), null(), 0, 0, 7);
        assert_ne!(request, 0);
        assert_eq!(wininet_number(request, 19), 200);
        // HTTP_QUERY_CUSTOM takes the header's name in the buffer.
        let mut buffer = [0u16; 32];
        buffer[..7].copy_from_slice(&w("X-Test"));
        let mut length = 64u32;
        assert_eq!(
            HttpQueryInfoW(
                request,
                65535,
                buffer.as_mut_ptr().cast(),
                &mut length,
                null_mut()
            ),
            1
        );
        assert_eq!((from_wide(&buffer), length), ("yes".into(), 6));
        // InternetReadFile fills the buffer if it can.
        let mut body = [0u8; 64];
        let mut read = 0u32;
        assert_eq!(
            InternetReadFile(request, body.as_mut_ptr(), 64, &mut read),
            1
        );
        assert_eq!(&body[..read as usize], b"Hello, world!");
        assert_eq!(
            InternetReadFile(request, body.as_mut_ptr(), 64, &mut read),
            1
        );
        assert_eq!(read, 0);
        // The context and URL.
        let mut context = 0usize;
        let mut length = 8u32;
        assert_eq!(
            InternetQueryOptionW(request, 45, (&raw mut context).cast(), &mut length),
            1
        );
        assert_eq!(context, 7);
        let mut text = [0u16; 128];
        let mut length = 256u32;
        assert_eq!(
            InternetQueryOptionW(request, 34, text.as_mut_ptr().cast(), &mut length),
            1
        );
        assert_eq!(from_wide(&text), url.trim_end_matches('\0'));
        assert_eq!(InternetCloseHandle(request), 1);
        assert_eq!(InternetCloseHandle(request), 0);

        // Bad addresses and servers that aren't there.
        let url = format!("http://127.0.0.1:{}/\0", closed_port());
        assert_eq!(
            InternetOpenUrlA(session, url.as_ptr().cast(), null(), 0, 0, 0),
            0
        );
        expect_error(12029);
        assert_eq!(
            InternetOpenUrlA(session, c"ftp://127.0.0.1/".as_ptr(), null(), 0, 0, 0),
            0
        );
        expect_error(12006);
        assert_eq!(InternetCloseHandle(session), 1);

        let mut flags = 0u32;
        let connected = InternetGetConnectedState(&mut flags, 0);
        assert_eq!(flags, if connected == 1 { 0x2 } else { 0x20 });
    }
}

#[test]
fn posts_with_wininet() {
    let port = serve();
    unsafe {
        let session = InternetOpenW(w("CrashSender").as_ptr(), 0, null(), null(), 0);
        let timeout = 5000u32;
        assert_eq!(
            InternetSetOptionW(session, 6, (&raw const timeout).cast(), 4),
            1
        );
        let connect = InternetConnectW(
            session,
            w("127.0.0.1").as_ptr(),
            port,
            null(),
            null(),
            3,
            0,
            0,
        );
        assert_ne!(connect, 0);
        // Children get their parent's options.
        let mut value = 0u32;
        let mut length = 4u32;
        assert_eq!(
            InternetQueryOptionW(connect, 6, (&raw mut value).cast(), &mut length),
            1
        );
        assert_eq!(value, 5000);
        let request = HttpOpenRequestW(
            connect,
            w("POST").as_ptr(),
            w("/echo").as_ptr(),
            null(),
            null(),
            null(),
            0,
            0,
        );
        assert_ne!(request, 0);
        assert_eq!(
            InternetQueryOptionW(request, 9, (&raw mut value).cast(), &mut length),
            1
        );
        assert_eq!(value, 13);
        assert_eq!(
            InternetQueryOptionW(request, 9999, (&raw mut value).cast(), &mut length),
            0
        );

        // INTERNET_BUFFERSW on 64-bit Windows.
        let header = w("X-Game: crash\r\n");
        let mut buffers = [0u8; 56];
        buffers[..4].copy_from_slice(&56u32.to_le_bytes());
        buffers[16..24].copy_from_slice(&(header.as_ptr() as usize).to_le_bytes());
        buffers[24..28].copy_from_slice(&(header.len() as u32 - 1).to_le_bytes());
        buffers[44..48].copy_from_slice(&10u32.to_le_bytes());
        assert_eq!(
            HttpSendRequestExW(request, buffers.as_ptr(), null_mut(), 0, 0),
            1
        );
        let mut written = 0u32;
        for part in [b"part1", b"part2"] {
            assert_eq!(
                InternetWriteFile(request, part.as_ptr(), 5, &mut written),
                1
            );
            assert_eq!(written, 5);
        }
        assert_eq!(HttpEndRequestW(request, null_mut(), 0, 0), 1);
        assert_eq!(wininet_number(request, 19), 200);
        let body = String::from_utf8(wininet_body(request)).unwrap();
        assert_eq!(body, "POST\ncrash\nCrashSender\npart1part2");
        for handle in [request, connect, session] {
            assert_eq!(InternetCloseHandle(handle), 1);
        }
    }
}

#[test]
#[ignore = "uses the internet"]
fn gets_https_with_winhttp_and_wininet() {
    unsafe {
        let session = WinHttpOpen(w("justOnMac test").as_ptr(), 0, null(), null(), 0);
        let connect = WinHttpConnect(session, w("example.com").as_ptr(), 0, 0);
        let request = WinHttpOpenRequest(
            connect,
            null(),
            w("/").as_ptr(),
            null(),
            null(),
            null(),
            0x0080_0000,
        );
        assert_eq!(WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0), 1);
        assert_eq!(WinHttpReceiveResponse(request, null_mut()), 1);
        assert_eq!(winhttp_number(request, 19), 200);
        let body = String::from_utf8_lossy(&winhttp_body(request, 1000)).into_owned();
        assert!(body.contains("Example Domain"));
        close_all([session, connect, request]);

        let session = InternetOpenA(c"justOnMac test".as_ptr(), 0, null(), null(), 0);
        let request = InternetOpenUrlA(session, c"https://example.com/".as_ptr(), null(), 0, 0, 0);
        assert_ne!(request, 0);
        assert_eq!(wininet_number(request, 19), 200);
        assert!(String::from_utf8_lossy(&wininet_body(request)).contains("Example Domain"));
        InternetCloseHandle(request);
        InternetCloseHandle(session);
    }
}

#[test]
#[ignore = "uses the internet"]
fn sends_https_without_waiting_for_the_response() {
    // WinHTTP here can't be told to accept a certificate this Mac doesn't
    // trust, so this needs a real server: one that answers after 3 seconds.
    unsafe {
        let session = WinHttpOpen(w("justOnMac test").as_ptr(), 0, null(), null(), 0);
        let connect = WinHttpConnect(session, w("httpbin.org").as_ptr(), 0, 0);
        let request = WinHttpOpenRequest(
            connect,
            null(),
            w("/delay/3").as_ptr(),
            null(),
            null(),
            null(),
            0x0080_0000,
        );
        let start = Instant::now();
        assert_eq!(WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0), 1);
        let sent = start.elapsed();
        assert!(sent < Duration::from_millis(2500), "{sent:?}");
        assert_eq!(WinHttpReceiveResponse(request, null_mut()), 1);
        assert!(start.elapsed() >= Duration::from_secs(3));
        assert_eq!(winhttp_number(request, 19), 200);
        close_all([session, connect, request]);
    }
}

// ---- crypt32 ----

// Made for these tests with OpenSSL: a test CA, a certificate it signed for
// test.example, *.wild.example and 127.0.0.1 from 2020 to 2120, the same
// one valid only in 2000, and one that signed itself for test.example and
// 127.0.0.1 from 2020 to 2120 that's only for TLS clients.
const CA: &str = "\
3082019f30820145a00302010202143e98bc7c3507d2a749221e804ec7e4426f76c115300a06082a8648ce3d04030230
1c311a301806035504030c116a7573744f6e4d616320546573742043413020170d3230303130313030303030305a180f
32313230303130313030303030305a301c311a301806035504030c116a7573744f6e4d61632054657374204341305930
1306072a8648ce3d020106082a8648ce3d03010703420004f4525429209a6064d4d4e4721c523cafe30bee8ee16c51ac
066ee1efd6ebc8de0dc547a3ddbbcd89fa00c257d3bd87a45997d0baec6d609ce9157db3a8b1285aa3633061301d0603
551d0e04160414703d5976304438f19371a19bcf6ec7ffcc3064de301f0603551d23041830168014703d5976304438f1
9371a19bcf6ec7ffcc3064de300f0603551d130101ff040530030101ff300e0603551d0f0101ff040403020106300a06
082a8648ce3d0403020348003045022100a834127b3e6d8ff0c20d9bf2f2699eee983c6c34056c428779ba24e3762325
b402206db40fcc0bfacd024562065ece2fa713f0097c15e4da90b40e464513d0f9d689";
const LEAF: &str = "\
308201cc30820171a003020102020500c0ffee01300a06082a8648ce3d040302301c311a301806035504030c116a7573
744f6e4d616320546573742043413020170d3230303130313030303030305a180f32313230303130313030303030305a
30173115301306035504030c0c746573742e6578616d706c653059301306072a8648ce3d020106082a8648ce3d030107
0342000488c12ed292143199fcf527cdd0c8a9da839e6bf7179330cc05c147c18a4210ab763d773ecdfec913f592a12d
23611b12cffecf657ac4cc1ff4030ff0f2510e0ba381a230819f30090603551d1304023000300e0603551d0f0101ff04
040302078030130603551d25040c300a06082b06010505070301302d0603551d1104263024820c746573742e6578616d
706c65820e2a2e77696c642e6578616d706c6587047f000001301d0603551d0e041604143790d651c250e677ec80daff
876282c49277e927301f0603551d23041830168014703d5976304438f19371a19bcf6ec7ffcc3064de300a06082a8648
ce3d0403020349003046022100cd5f3d44781e12f6766a1fd655653ccc7330fe8a175b32fb0053ccaf023a8f88022100
ee3bbfa69734de32b05e6629df63b2336d64438fdbc48834f7198ba89da6b4dc";
const OLD_LEAF: &str = "\
308201c63082016ba003020102020107300a06082a8648ce3d040302301c311a301806035504030c116a7573744f6e4d
61632054657374204341301e170d3030303130313030303030305a170d3031303130313030303030305a301731153013
06035504030c0c746573742e6578616d706c653059301306072a8648ce3d020106082a8648ce3d0301070342000488c1
2ed292143199fcf527cdd0c8a9da839e6bf7179330cc05c147c18a4210ab763d773ecdfec913f592a12d23611b12cffe
cf657ac4cc1ff4030ff0f2510e0ba381a230819f30090603551d1304023000300e0603551d0f0101ff04040302078030
130603551d25040c300a06082b06010505070301302d0603551d1104263024820c746573742e6578616d706c65820e2a
2e77696c642e6578616d706c6587047f000001301d0603551d0e041604143790d651c250e677ec80daff876282c49277
e927301f0603551d23041830168014703d5976304438f19371a19bcf6ec7ffcc3064de300a06082a8648ce3d04030203
49003046022100ac50dca11137da484568b030707d6a9d67e4ad843ebe8eafdc1be33698e58f25022100b029d4484e0c
bf5f7b39fb7cf9d34f8a0d2c7f97c2c37186f0e788df083be8bc";
const CLIENT_ONLY: &str = "\
3082017030820116a003020102020101300a06082a8648ce3d04030230173115301306035504030c0c746573742e6578
616d706c653020170d3230303130313030303030305a180f32313230303130313030303030305a301731153013060355
04030c0c746573742e6578616d706c653059301306072a8648ce3d020106082a8648ce3d03010703420004e7cdf54f0e
292a93cec681b3207b9f7c0b2b8d4fa962b8e6f0e37c4b918d12177fca6ab6603f407faf7785237b94159a9f0d277cd8
71432a119983649e38ff5ea351304f30090603551d1304023000300e0603551d0f0101ff04040302078030130603551d
25040c300a06082b06010505070302301d0603551d1104163014820c746573742e6578616d706c6587047f000001300a
06082a8648ce3d0403020348003045022100b419c4b69b539ac89ca2b037c3ae57c488c2e0482e87bbb5078e962700cb
75f102205ee294aee1f49dcdd3f3e8bdba663d3d2c8c09f174e42838005a2559b260f350";

fn certificate(der: &[u8]) -> *const CertContext {
    let context = unsafe { CertCreateCertificateContext(1, der.as_ptr(), der.len() as u32) };
    assert!(!context.is_null());
    context
}

fn blob(blob: &Blob) -> &[u8] {
    unsafe { slice::from_raw_parts(blob.data, blob.length as usize) }
}

fn file_time(unix: i64) -> u64 {
    (unix as u64 + 11_644_473_600) * 10_000_000
}

#[test]
fn reads_certificates() {
    let der = hex(LEAF);
    let context = certificate(&der);
    unsafe {
        let context = &*context;
        assert_eq!(
            slice::from_raw_parts(context.encoded, context.encoded_length as usize),
            der
        );
        let info = &*context.info;
        assert_eq!(info.version, 2);
        // Least significant byte first.
        assert_eq!(blob(&info.serial), [0x01, 0xee, 0xff, 0xc0, 0x00]);
        assert_eq!(c_text(info.signature_algorithm.oid), "1.2.840.10045.4.3.2");
        assert_eq!(c_text(info.public_key.algorithm.oid), "1.2.840.10045.2.1");
        assert_eq!(info.public_key.key.length, 65);
        assert_eq!(info.public_key.key.unused_bits, 0);
        assert!(
            blob(&info.issuer)
                .windows(17)
                .any(|w| w == b"justOnMac Test CA")
        );
        assert!(
            blob(&info.subject)
                .windows(12)
                .any(|w| w == b"test.example")
        );
        let time = |time: FileTime| u64::from(time.high) << 32 | u64::from(time.low);
        // 2020-01-01, and 2120-01-01, a GeneralizedTime.
        assert_eq!(time(info.not_before), file_time(1_577_836_800));
        assert_eq!(time(info.not_after), file_time(4_733_510_400));
        let extensions = slice::from_raw_parts(info.extensions, info.extension_count as usize);
        let oids: Vec<String> = extensions.iter().map(|e| c_text(e.oid)).collect();
        assert_eq!(
            oids,
            [
                "2.5.29.19",
                "2.5.29.15",
                "2.5.29.37",
                "2.5.29.17",
                "2.5.29.14",
                "2.5.29.35"
            ]
        );
        let critical: Vec<i32> = extensions.iter().map(|e| e.critical).collect();
        assert_eq!(critical, [0, 1, 0, 0, 0, 0]);
        // basicConstraints: not a CA.
        assert_eq!(blob(&extensions[0].value), [0x30, 0x00]);
        assert_eq!(CertFreeCertificateContext(context), 1);
        assert!(CertCreateCertificateContext(1, b"nope".as_ptr(), 4).is_null());
        assert_eq!(CertFreeCertificateContext(null()), 1);
    }
}

/// Builds a chain for `leaf` with `others` in a store, at `time` if given.
fn build_chain(leaf: &str, others: &[&str], time: Option<i64>) -> *const ChainContext {
    unsafe {
        let store = CertOpenStore(2, 0, 0, 0, null());
        assert_ne!(store, 0);
        for other in others {
            let der = hex(other);
            assert_eq!(
                CertAddEncodedCertificateToStore(
                    store,
                    1,
                    der.as_ptr(),
                    der.len() as u32,
                    4,
                    null_mut()
                ),
                1
            );
        }
        let leaf = certificate(&hex(leaf));
        let time = time.map(|unix| {
            let steps = file_time(unix);
            FileTime {
                low: steps as u32,
                high: (steps >> 32) as u32,
            }
        });
        let time = time.as_ref().map_or(null(), |time| time as *const FileTime);
        let mut chain = null();
        assert_eq!(
            CertGetCertificateChain(0, leaf, time, store, null(), 0, null_mut(), &mut chain),
            1
        );
        assert!(!chain.is_null());
        CertFreeCertificateContext(leaf);
        assert_eq!(CertCloseStore(store, 0), 1);
        chain
    }
}

fn elements(chain: *const ChainContext) -> Vec<&'static ChainElement> {
    unsafe {
        let chain = &*chain;
        assert_eq!(chain.chain_count, 1);
        let simple = &**chain.chains;
        let pointers = slice::from_raw_parts(simple.elements, simple.element_count as usize);
        pointers.iter().map(|&element| &*element).collect()
    }
}

/// Checks a chain with a policy. Returns the error and the element it's for.
fn verify(
    chain: *const ChainContext,
    policy: usize,
    flags: u32,
    ssl: Option<(&str, u32)>,
) -> (u32, i32) {
    let name = ssl.map(|(name, _)| w(name));
    let extra = ssl.map(|(_, checks)| SslPolicyPara {
        size: size_of::<SslPolicyPara>() as u32,
        auth_type: 2,
        checks,
        server_name: name.as_ref().unwrap().as_ptr(),
    });
    let parameters = PolicyPara {
        size: size_of::<PolicyPara>() as u32,
        flags,
        extra: extra
            .as_ref()
            .map_or(null(), |extra| (extra as *const SslPolicyPara).cast()),
    };
    let mut status = PolicyStatus {
        size: size_of::<PolicyStatus>() as u32,
        error: 0xdead,
        chain_index: 99,
        element_index: 99,
        extra: null_mut(),
    };
    assert_eq!(
        unsafe { CertVerifyCertificateChainPolicy(policy, chain, &parameters, &mut status) },
        1
    );
    if status.error == 0 {
        assert_eq!((status.chain_index, status.element_index), (-1, -1));
    }
    (status.error, status.element_index)
}

#[test]
fn checks_untrusted_chains() {
    let chain = build_chain(LEAF, &[CA], None);
    let found = elements(chain);
    assert_eq!(found.len(), 2);
    let encoded = |element: &ChainElement| unsafe {
        let context = &*element.certificate;
        slice::from_raw_parts(context.encoded, context.encoded_length as usize).to_vec()
    };
    assert_eq!(encoded(found[0]), hex(LEAF));
    assert_eq!(encoded(found[1]), hex(CA));
    // The test CA isn't one this Mac trusts.
    assert_eq!(found[0].status.error, 0);
    assert_eq!(found[1].status.error, CERT_TRUST_IS_UNTRUSTED_ROOT);
    assert_ne!(found[1].status.info & 0x8, 0);
    assert_eq!(
        unsafe { (*chain).status.error },
        CERT_TRUST_IS_UNTRUSTED_ROOT
    );

    assert_eq!(verify(chain, 1, 0, None), (CERT_E_UNTRUSTEDROOT, 1));
    assert_eq!(verify(chain, 1, 0x10, None).0, 0);
    let ssl = CERT_CHAIN_POLICY_SSL;
    assert_eq!(
        verify(chain, ssl, 0, Some(("test.example", 0))).0,
        CERT_E_UNTRUSTEDROOT
    );
    // SECURITY_FLAG_IGNORE_UNKNOWN_CA
    for (name, error) in [
        ("test.example", 0),
        ("TEST.example.", 0),
        ("a.wild.example", 0),
        ("b.a.wild.example", CERT_E_CN_NO_MATCH),
        ("wild.example", CERT_E_CN_NO_MATCH),
        ("127.0.0.1", 0),
        ("other.example", CERT_E_CN_NO_MATCH),
    ] {
        assert_eq!(
            verify(chain, ssl, 0, Some((name, 0x100))).0,
            error,
            "{name}"
        );
    }
    // SECURITY_FLAG_IGNORE_CERT_CN_INVALID
    assert_eq!(verify(chain, ssl, 0, Some(("other.example", 0x1100))).0, 0);
    unsafe { CertFreeCertificateChain(chain) };

    // Without the CA, the chain can't be finished.
    let chain = build_chain(LEAF, &[], None);
    let found = elements(chain);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].status.error, CERT_TRUST_IS_PARTIAL_CHAIN);
    assert_eq!(verify(chain, 1, 0, None), (CERT_E_CHAINING, 0));
    unsafe { CertFreeCertificateChain(chain) };
}

#[test]
fn checks_certificate_dates() {
    let chain = build_chain(OLD_LEAF, &[CA], None);
    let found = elements(chain);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].status.error, CERT_TRUST_IS_NOT_TIME_VALID);
    // Still untrusted, though macOS reports the date first.
    assert_eq!(found[1].status.error, CERT_TRUST_IS_UNTRUSTED_ROOT);
    assert_eq!(verify(chain, 1, 0x10, None), (CERT_E_EXPIRED, 0));
    // CERT_CHAIN_POLICY_IGNORE_ALL_NOT_TIME_VALID_FLAGS
    assert_eq!(verify(chain, 1, 0x17, None).0, 0);
    // SECURITY_FLAG_IGNORE_UNKNOWN_CA and _CERT_DATE_INVALID
    let ssl = CERT_CHAIN_POLICY_SSL;
    assert_eq!(verify(chain, ssl, 0, Some(("test.example", 0x2100))).0, 0);
    unsafe { CertFreeCertificateChain(chain) };

    // In 2000 it was valid, though the CA wasn't yet.
    let chain = build_chain(OLD_LEAF, &[CA], Some(960_000_000));
    let found = elements(chain);
    assert_eq!(found[0].status.error, 0);
    assert_ne!(found[1].status.error & CERT_TRUST_IS_NOT_TIME_VALID, 0);
    assert_eq!(verify(chain, 1, 0x10, None), (CERT_E_EXPIRED, 1));
    unsafe { CertFreeCertificateChain(chain) };
}

#[test]
fn keeps_certificates_in_stores() {
    let der = hex(CA);
    unsafe {
        let store = CertOpenStore(2, 0, 0, 0, null());
        let mut first = null();
        assert_eq!(
            CertAddEncodedCertificateToStore(
                store,
                1,
                der.as_ptr(),
                der.len() as u32,
                1,
                &mut first
            ),
            1
        );
        assert_eq!((*first).store, store);
        // CERT_STORE_ADD_NEW fails for one that's there, and
        // CERT_STORE_ADD_USE_EXISTING gives it.
        assert_eq!(
            CertAddEncodedCertificateToStore(
                store,
                1,
                der.as_ptr(),
                der.len() as u32,
                1,
                null_mut()
            ),
            0
        );
        let mut again = null();
        assert_eq!(
            CertAddEncodedCertificateToStore(
                store,
                1,
                der.as_ptr(),
                der.len() as u32,
                2,
                &mut again
            ),
            1
        );
        assert_eq!(again, first);
        let copy = CertDuplicateCertificateContext(first);
        assert_eq!(copy, first);
        for context in [first, again, copy] {
            assert_eq!(CertFreeCertificateContext(context), 1);
        }
        assert_eq!(CertCloseStore(store, 0), 1);
    }
}

#[test]
fn ignores_only_the_certificate_problems_asked_for() {
    // SECURITY_FLAG_IGNORE_UNKNOWN_CA, _CERT_CN_INVALID and _CERT_DATE_INVALID
    const CA_FLAG: u32 = 0x100;
    const NAME: u32 = 0x1000;
    const DATE: u32 = 0x2000;
    let (ca, leaf, old) = (hex(CA), hex(LEAF), hex(OLD_LEAF));
    let current = [leaf.clone(), ca.clone()];
    let expired = [old, ca];
    for (ignore, host, chain, accepted) in [
        (CA_FLAG, "test.example", &current, true),
        // Ignoring the date doesn't ignore an untrusted CA or a wrong name.
        (DATE, "test.example", &current, false),
        (CA_FLAG | DATE, "other.example", &current, false),
        (CA_FLAG | NAME, "other.example", &current, true),
        (CA_FLAG, "test.example", &expired, false),
        (CA_FLAG | DATE, "test.example", &expired, true),
    ] {
        assert_eq!(
            accepts_server(ignore, host, chain),
            accepted,
            "{ignore:#x} {host}"
        );
    }
    assert!(!accepts_server(CA_FLAG, "test.example", &[]));
}

/// [`LEAF`], with its signature spoiled.
fn badly_signed() -> String {
    let mut der = hex(LEAF);
    let at = der.len() - 10;
    der[at] ^= 0x55;
    der.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn keeps_problems_apart_from_an_unknown_ca() {
    // SECURITY_FLAG_IGNORE_UNKNOWN_CA, _WRONG_USAGE, _CERT_CN_INVALID and
    // _CERT_DATE_INVALID
    const CA_FLAG: u32 = 0x100;
    const USAGE: u32 = 0x200;
    const ALL: u32 = 0x3300;
    // macOS doesn't finish a chain whose CA didn't sign it, but its
    // signature is the problem, not the CA.
    let bad = badly_signed();
    let chain = build_chain(&bad, &[CA], None);
    let found = elements(chain);
    assert_ne!(found[0].status.error & CERT_TRUST_IS_NOT_SIGNATURE_VALID, 0);
    assert_eq!(found[0].status.error & CERT_TRUST_IS_PARTIAL_CHAIN, 0);
    let ssl = CERT_CHAIN_POLICY_SSL;
    assert_eq!(
        verify(chain, ssl, 0, Some(("test.example", ALL))),
        (TRUST_E_CERT_SIGNATURE, 0)
    );
    unsafe { CertFreeCertificateChain(chain) };
    assert!(!accepts_server(ALL, "test.example", &[hex(&bad), hex(CA)]));

    // A server is checked as one, so a certificate only for clients needs
    // _WRONG_USAGE as well.
    let client = [hex(CLIENT_ONLY)];
    for (ignore, host, accepted) in [
        (CA_FLAG, "test.example", false),
        (USAGE, "test.example", false),
        (CA_FLAG | USAGE, "test.example", true),
        (CA_FLAG | USAGE, "127.0.0.1", true),
        (CA_FLAG | USAGE, "other.example", false),
    ] {
        assert_eq!(
            accepts_server(ignore, host, &client),
            accepted,
            "{ignore:#x} {host}"
        );
    }
    // CertGetCertificateChain isn't told what it's for, as Windows' isn't
    // here.
    let chain = build_chain(CLIENT_ONLY, &[], None);
    assert_eq!(
        unsafe { (*chain).status.error },
        CERT_TRUST_IS_UNTRUSTED_ROOT
    );
    unsafe { CertFreeCertificateChain(chain) };
}

#[test]
fn stores_stay_open_for_their_certificates() {
    unsafe {
        let store = CertOpenStore(2, 0, 0, 0, null());
        let mut leaf = null();
        for (der, out) in [(hex(CA), null_mut()), (hex(LEAF), &raw mut leaf)] {
            assert_eq!(
                CertAddEncodedCertificateToStore(store, 1, der.as_ptr(), der.len() as u32, 4, out),
                1
            );
        }
        // CERT_CLOSE_STORE_CHECK_FLAG says the leaf keeps it open.
        assert_eq!(CertCloseStore(store, 2), 0);
        expect_error(0x8009_200F);
        // The chain still finds the CA in the leaf's store.
        let mut chain = null();
        assert_eq!(
            CertGetCertificateChain(0, leaf, null(), 0, null(), 0, null_mut(), &mut chain),
            1
        );
        assert_eq!(CertFreeCertificateContext(leaf), 1);
        assert_eq!(elements(chain).len(), 2);
        CertFreeCertificateChain(chain);
    }
}

/// The certificates a server sends, leaf first, with OpenSSL.
fn server_certificates(host: &str) -> Vec<Vec<u8>> {
    let output = Command::new("/usr/bin/openssl")
        .args(["s_client", "-showcerts", "-servername", host, "-connect"])
        .arg(format!("{host}:443"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut certificates = Vec::new();
    for block in text.split("-----BEGIN CERTIFICATE-----").skip(1) {
        let pem = block.split("-----END CERTIFICATE-----").next().unwrap();
        let file = std::env::temp_dir().join(format!("justonmac-net-{}.pem", std::process::id()));
        std::fs::write(
            &file,
            format!("-----BEGIN CERTIFICATE-----{pem}-----END CERTIFICATE-----\n"),
        )
        .unwrap();
        let der = Command::new("/usr/bin/openssl")
            .args(["x509", "-outform", "der", "-in"])
            .arg(&file)
            .output()
            .unwrap();
        std::fs::remove_file(&file).unwrap();
        certificates.push(der.stdout);
    }
    certificates
}

#[test]
#[ignore = "uses the internet"]
fn trusts_real_servers() {
    let certificates = server_certificates("github.com");
    assert!(!certificates.is_empty());
    unsafe {
        let store = CertOpenStore(2, 0, 0, 0, null());
        for der in &certificates[1..] {
            CertAddEncodedCertificateToStore(
                store,
                1,
                der.as_ptr(),
                der.len() as u32,
                4,
                null_mut(),
            );
        }
        let leaf = certificate(&certificates[0]);
        let mut chain = null();
        assert_eq!(
            CertGetCertificateChain(0, leaf, null(), store, null(), 0, null_mut(), &mut chain),
            1
        );
        assert_eq!((*chain).status.error, 0);
        assert!(elements(chain).len() >= 2);
        assert_eq!(
            verify(chain, CERT_CHAIN_POLICY_SSL, 0, Some(("github.com", 0))).0,
            0
        );
        assert_eq!(
            verify(chain, CERT_CHAIN_POLICY_SSL, 0, Some(("example.com", 0))).0,
            CERT_E_CN_NO_MATCH
        );
        CertFreeCertificateChain(chain);
        CertFreeCertificateContext(leaf);
        CertCloseStore(store, 0);
    }
}

// ---- rpcrt4 ----

#[test]
fn writes_uuids() {
    let uuid = [
        0x40, 0xfc, 0x29, 0x6b, 0x47, 0xca, 0x67, 0x10, 0xb3, 0x1d, 0x00, 0xdd, 0x01, 0x06, 0x62,
        0xda,
    ];
    unsafe {
        let mut text = null_mut();
        assert_eq!(UuidToStringA(uuid.as_ptr(), &mut text), 0);
        assert_eq!(c_text(text.cast()), "6b29fc40-ca47-1067-b31d-00dd010662da");
        assert_eq!(RpcStringFreeA(&mut text), 0);
        assert!(text.is_null());
        assert_eq!(UuidToStringA(null(), &mut text), 0);
        assert_eq!(c_text(text.cast()), "00000000-0000-0000-0000-000000000000");
        assert_eq!(RpcStringFreeA(&mut text), 0);
    }
}

/// Calls an iphlpapi list function until the buffer fits, as the network can
/// change between calls. Returns the result, the buffer and the size used.
fn list_until_it_fits(
    list: impl Fn(*mut u8, *mut u32) -> u32,
    too_small: u32,
) -> (u32, Vec<u64>, usize) {
    // A null buffer only asks for the size, whatever the size says.
    let mut size = u32::MAX;
    let mut result = list(null_mut(), &mut size);
    for _ in 0..10 {
        if result != too_small {
            break;
        }
        // 8-byte aligned, like Windows' lists.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        result = list(buffer.as_mut_ptr().cast(), &mut size);
        if result == 0 {
            return (result, buffer, size as usize);
        }
    }
    (result, Vec::new(), size as usize)
}

/// The text of an IP_ADDR_STRING's address or mask.
unsafe fn dotted(at: *const u8) -> std::net::Ipv4Addr {
    let text = unsafe { CStr::from_ptr(at.cast()) };
    text.to_str().unwrap().parse().unwrap()
}

#[test]
fn lists_ipv4_addresses_with_loopback() {
    let list = |table: *mut u8, size: *mut u32| unsafe { GetIpAddrTable(table, size, 1) };
    let (result, table, size) = list_until_it_fits(list, 122);
    assert_eq!(result, 0);
    let table = unsafe { slice::from_raw_parts(table.as_ptr().cast::<u8>(), size) };
    let count = u32::from_le_bytes(table[..4].try_into().unwrap()) as usize;
    assert_eq!(4 + count * 24, size);
    let rows: Vec<&[u8]> = table[4..].chunks(24).collect();
    let loopback = rows
        .iter()
        .find(|row| row[..4] == LOOPBACK)
        .expect("loopback");
    assert_eq!(loopback[8..12], [255, 0, 0, 0]);
    // Sorted by address.
    let addresses: Vec<u32> = rows
        .iter()
        .map(|row| u32::from_be_bytes(row[..4].try_into().unwrap()))
        .collect();
    assert!(addresses.is_sorted());
    unsafe {
        let mut size = 0u32;
        assert_eq!(GetIpAddrTable(null_mut(), null_mut(), 0), 87);
        assert_eq!(GetIpAddrTable(null_mut(), &mut size, 0), 122);
        assert!(size >= 28);
    }
}

#[test]
fn lists_network_adapters() {
    let list = |info: *mut u8, size: *mut u32| unsafe { GetAdaptersInfo(info, size) };
    let (result, buffer, size) = list_until_it_fits(list, 111);
    if result == 232 {
        // ERROR_NO_DATA: this Mac has no network ports.
        return;
    }
    assert_eq!(result, 0);
    let start = buffer.as_ptr().cast::<u8>();
    let inside = |at: *const u8| (start..start.wrapping_add(size)).contains(&at);
    let mut adapter = start;
    let mut count = 0;
    unsafe {
        while !adapter.is_null() {
            assert!(inside(adapter));
            count += 1;
            let bytes = slice::from_raw_parts(adapter, 704);
            let name = CStr::from_bytes_until_nul(&bytes[12..]).unwrap();
            assert!(name.to_str().unwrap().starts_with('{'));
            let kind = u32::from_le_bytes(bytes[420..424].try_into().unwrap());
            assert!([6, 23, 71].contains(&kind), "type {kind}");
            // Every address, chained from the first.
            let mut address = adapter.add(440);
            while !address.is_null() {
                assert!(inside(address));
                assert!(!dotted(address.add(8)).is_loopback());
                dotted(address.add(24));
                address = (address as *const *const u8).read_unaligned().cast_mut();
            }
            // The default gateway, or 0.0.0.0.
            dotted(adapter.add(488 + 8));
            adapter = (adapter as *const *mut u8).read_unaligned();
        }
    }
    assert!(count * 704 <= size);
}

#[test]
fn lists_every_imported_function() {
    let exports = just_on_mac::windows::net::exports();
    let has = |dll: &str, name: &str| exports.iter().any(|e| e.dll == dll && e.name == name);
    // What Just Cause 3, its DLLs and CrashSender import.
    for number in [
        1, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 51, 52, 55,
        56, 57, 101, 111, 112, 115, 116, 151,
    ] {
        assert!(has("ws2_32.dll", &format!("#{number}")), "ws2_32 #{number}");
    }
    for name in ["WSASocketA", "getnameinfo", "inet_pton", "getaddrinfo"] {
        assert!(has("ws2_32.dll", name), "{name}");
    }
    for number in [
        1, 2, 3, 4, 8, 9, 10, 12, 13, 16, 18, 19, 21, 23, 103, 108, 111, 115, 116,
    ] {
        assert!(
            has("wsock32.dll", &format!("#{number}")),
            "wsock32 #{number}"
        );
    }
    for name in [
        "WinHttpQueryHeaders",
        "WinHttpCrackUrl",
        "WinHttpAddRequestHeaders",
        "WinHttpSendRequest",
        "WinHttpReceiveResponse",
        "WinHttpConnect",
        "WinHttpQueryDataAvailable",
        "WinHttpCheckPlatform",
        "WinHttpCloseHandle",
        "WinHttpOpen",
        "WinHttpSetStatusCallback",
        "WinHttpReadData",
        "WinHttpOpenRequest",
    ] {
        assert!(has("winhttp.dll", name), "{name}");
    }
    for name in [
        "InternetOpenUrlA",
        "InternetOpenA",
        "InternetGetConnectedState",
        "InternetCloseHandle",
        "InternetReadFile",
        "HttpQueryInfoW",
        "HttpSendRequestExW",
        "HttpOpenRequestW",
        "InternetSetOptionW",
        "InternetConnectW",
        "InternetOpenW",
        "InternetWriteFile",
        "InternetQueryOptionW",
        "HttpEndRequestW",
    ] {
        assert!(has("wininet.dll", name), "{name}");
    }
    for name in [
        "CertCreateCertificateContext",
        "CertAddEncodedCertificateToStore",
        "CertGetCertificateChain",
        "CertVerifyCertificateChainPolicy",
        "CertFreeCertificateChain",
        "CertFreeCertificateContext",
        "CertOpenStore",
    ] {
        assert!(has("crypt32.dll", name), "{name}");
    }
    assert!(has("rpcrt4.dll", "UuidToStringA") && has("rpcrt4.dll", "RpcStringFreeA"));
    // The Online Suite loads these itself.
    assert!(has("iphlpapi.dll", "GetIpAddrTable") && has("iphlpapi.dll", "GetAdaptersInfo"));
    // The names match the numbers.
    let address = |dll: &str, name: &str| {
        exports
            .iter()
            .find(|e| e.dll == dll && e.name == name)
            .unwrap()
            .address
    };
    assert_eq!(
        address("ws2_32.dll", "#10"),
        address("ws2_32.dll", "ioctlsocket")
    );
    assert_eq!(
        address("wsock32.dll", "#10"),
        address("wsock32.dll", "inet_addr")
    );
    assert_ne!(address("wsock32.dll", "#21"), address("ws2_32.dll", "#21"));
}

/// A routing message for interface `index`, with its addresses, each a
/// sockaddr as the kernel gives it.
fn route(index: u16, addresses: &[(i32, &[u8])]) -> Vec<u8> {
    let mut message = vec![0u8; ROUTE_HEADER];
    message[4..6].copy_from_slice(&index.to_ne_bytes());
    let bits = addresses.iter().fold(0, |bits, (bit, _)| bits | bit);
    message[12..16].copy_from_slice(&bits.to_ne_bytes());
    for (_, address) in addresses {
        message.extend_from_slice(address);
        message.resize(message.len().next_multiple_of(4), 0);
    }
    let length = message.len() as u16;
    message[0..2].copy_from_slice(&length.to_ne_bytes());
    message
}

#[test]
fn only_routes_with_no_netmask_bits_are_default_gateways() {
    let v4 = |a: [u8; 4]| [16, 2, 0, 0, a[0], a[1], a[2], a[3], 0, 0, 0, 0, 0, 0, 0, 0];
    let (any, router) = (v4([0; 4]), v4([192, 168, 1, 1]));
    let table = [
        // 0.0.0.0/8, as some VPNs add, isn't the default.
        route(3, &[(1, &any), (2, &router), (4, &[5, 0, 0, 0, 255])]),
        // Nor is a host route to 0.0.0.0, which has no netmask.
        route(4, &[(1, &any), (2, &router)]),
        // The kernel leaves out a mask of 0's bytes, even its length's.
        route(5, &[(1, &any), (2, &router), (4, &[0])]),
        // Or gives them all.
        route(
            6,
            &[
                (1, &any),
                (2, &v4([10, 0, 0, 1])),
                (4, &[8, 0, 0, 0, 0, 0, 0, 0]),
            ],
        ),
    ]
    .concat();
    assert_eq!(
        default_routes(&table),
        [(5, [192, 168, 1, 1]), (6, [10, 0, 0, 1])]
    );
}
