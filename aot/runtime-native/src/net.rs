//! BSD socket / UDP multiplayer / `poll` / `getaddrinfo` layer over FFFF-OS `SYS_UDP_*`.

#![allow(dead_code)]

use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::abi::{
    AddrInfo, LinuxPollFd, LinuxTimespec, LinuxTimeval, SockAddrIn, SockAddrIn6, EAFNOSUPPORT,
    EAGAIN, EBADF, EINVAL, ENOMEM, ENOTSOCK,
};
use crate::allocator::{alloc_aligned, free_ptr};
use crate::strings::aot_memcpy;
use crate::sync::set_errno;
use crate::sys::{
    sys_sleep_until, sys_udp_bind, sys_udp_close, sys_udp_getsockname, sys_udp_open, sys_udp_poll,
    sys_udp_recvfrom, sys_udp_sendto, sys_yield, UdpPeer,
};
use crate::time::now_monotonic_ns;
use crate::vfs::{
    create_pipe_pair, cstr_to_str, pipe_is_readable, FD_PIPE_BASE, FD_PIPE_LIMIT, FD_UDP_BASE,
    FD_UDP_LIMIT,
};

const AF_UNIX: i32 = 1;
const AF_INET: i32 = 2;
const AF_INET6: i32 = 10;
const SOCK_DGRAM: i32 = 2;
const IPPROTO_UDP: i32 = 17;

const POLLIN: i16 = 0x0001;
const POLLOUT: i16 = 0x0004;

/// Guest data symbol `in6addr_any` (16 zero bytes).
#[no_mangle]
pub static in6addr_any: [u8; 16] = [0u8; 16];

struct UdpSlot {
    os_id: u32,
    is_v6: bool,
    nonblock: bool,
    peer_ip: [u8; 4],
    peer_port: u16,
}

static UDP_LOCK: AtomicBool = AtomicBool::new(false);
static mut UDP_SLOTS: [Option<UdpSlot>; 512] = [const { None }; 512];

fn lock_udp() {
    while UDP_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        sys_yield();
    }
}
fn unlock_udp() {
    UDP_LOCK.store(false, Ordering::Release);
}

#[no_mangle]
pub extern "C" fn htons(v: u16) -> u16 {
    v.to_be()
}

#[no_mangle]
pub extern "C" fn ntohs(v: u16) -> u16 {
    u16::from_be(v)
}

pub fn set_udp_nonblock(fd: i32, nb: bool) {
    if fd < FD_UDP_BASE || fd >= FD_UDP_LIMIT {
        return;
    }
    lock_udp();
    unsafe {
        if let Some(ref mut s) = UDP_SLOTS[(fd - FD_UDP_BASE) as usize] {
            s.nonblock = nb;
        }
    }
    unlock_udp();
}

pub fn close_udp_fd(fd: i32) -> i32 {
    if fd < FD_UDP_BASE || fd >= FD_UDP_LIMIT {
        set_errno(EBADF);
        return -1;
    }
    lock_udp();
    let slot = unsafe { UDP_SLOTS[(fd - FD_UDP_BASE) as usize].take() };
    unlock_udp();
    if let Some(s) = slot {
        let _ = sys_udp_close(s.os_id);
        0
    } else {
        set_errno(EBADF);
        -1
    }
}

#[no_mangle]
pub extern "C" fn socket(domain: i32, socktype: i32, _protocol: i32) -> i32 {
    let base_type = socktype & 0xFF;
    let nonblock = (socktype & 0o4000) != 0;
    // FFFF-OS `smoltcp` is IPv4-only (`AF_INET`). Returning `EAFNOSUPPORT` for `AF_INET6`
    // lets Factorio cleanly bind a single IPv4 UDP socket without dual-stack port collision!
    if domain != AF_INET {
        set_errno(EAFNOSUPPORT);
        return -1;
    }
    if base_type != SOCK_DGRAM {
        // Factorio server only needs UDP; fail cleanly for TCP (e.g. matching server HTTPS)
        // so Factorio falls back to offline/LAN hosting cleanly!
        set_errno(EAFNOSUPPORT);
        return -1;
    }
    let os_id = sys_udp_open();
    if os_id < 0 {
        set_errno((-os_id) as i32);
        return -1;
    }
    lock_udp();
    let mut chosen = None;
    unsafe {
        for i in 0..512 {
            if UDP_SLOTS[i].is_none() {
                UDP_SLOTS[i] = Some(UdpSlot {
                    os_id: os_id as u32,
                    is_v6: domain == AF_INET6,
                    nonblock,
                    peer_ip: [0; 4],
                    peer_port: 0,
                });
                chosen = Some(FD_UDP_BASE + i as i32);
                break;
            }
        }
    }
    unlock_udp();
    match chosen {
        Some(fd) => fd,
        None => {
            let _ = sys_udp_close(os_id as u32);
            set_errno(ENOMEM);
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn socketpair(
    domain: i32,
    socktype: i32,
    _protocol: i32,
    sv: *mut i32,
) -> i32 {
    if sv.is_null() || domain != AF_UNIX {
        set_errno(EINVAL);
        return -1;
    }
    let nb = (socktype & 0o4000) != 0;
    match create_pipe_pair(true, nb) {
        Ok((a, b)) => {
            *sv = a;
            *sv.add(1) = b;
            0
        }
        Err(e) => {
            set_errno(e);
            -1
        }
    }
}

unsafe fn extract_port_ip(addr: *const u8, addrlen: u32) -> Result<([u8; 4], u16), i32> {
    if addr.is_null() || addrlen < 2 {
        return Err(EINVAL);
    }
    let family = *(addr as *const u16);
    if family == AF_INET as u16 && addrlen >= 16 {
        let sin = &*(addr as *const SockAddrIn);
        let ip = sin.sin_addr.to_ne_bytes();
        let port = u16::from_be(sin.sin_port);
        Ok((ip, port))
    } else if family == AF_INET6 as u16 && addrlen >= 28 {
        let sin6 = &*(addr as *const SockAddrIn6);
        let port = u16::from_be(sin6.sin6_port);
        // Handle IPv4-mapped IPv6 `::ffff:a.b.c.d` and `::` (any)
        let ip = if sin6.sin6_addr[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] {
            [
                sin6.sin6_addr[12],
                sin6.sin6_addr[13],
                sin6.sin6_addr[14],
                sin6.sin6_addr[15],
            ]
        } else {
            [0, 0, 0, 0]
        };
        Ok((ip, port))
    } else {
        Err(EAFNOSUPPORT)
    }
}

#[no_mangle]
pub unsafe extern "C" fn bind(fd: i32, addr: *const u8, addrlen: u32) -> i32 {
    if fd < FD_UDP_BASE || fd >= FD_UDP_LIMIT {
        set_errno(ENOTSOCK);
        return -1;
    }
    let (_, port) = match extract_port_ip(addr, addrlen) {
        Ok(v) => v,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    lock_udp();
    let os_id = UDP_SLOTS[(fd - FD_UDP_BASE) as usize]
        .as_ref()
        .map(|s| s.os_id);
    unlock_udp();
    let Some(os_id) = os_id else {
        set_errno(EBADF);
        return -1;
    };
    let r = sys_udp_bind(os_id, port);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn connect(fd: i32, addr: *const u8, addrlen: u32) -> i32 {
    if fd < FD_UDP_BASE || fd >= FD_UDP_LIMIT {
        set_errno(ENOTSOCK);
        return -1;
    }
    let (ip, port) = match extract_port_ip(addr, addrlen) {
        Ok(v) => v,
        Err(e) => {
            set_errno(e);
            return -1;
        }
    };
    lock_udp();
    if let Some(ref mut s) = UDP_SLOTS[(fd - FD_UDP_BASE) as usize] {
        s.peer_ip = ip;
        s.peer_port = port;
    }
    unlock_udp();
    0
}

#[no_mangle]
pub unsafe extern "C" fn sendto(
    fd: i32,
    buf: *const u8,
    len: usize,
    _flags: i32,
    dest_addr: *const u8,
    addrlen: u32,
) -> isize {
    if fd < FD_UDP_BASE || fd >= FD_UDP_LIMIT {
        set_errno(ENOTSOCK);
        return -1;
    }
    lock_udp();
    let info = UDP_SLOTS[(fd - FD_UDP_BASE) as usize]
        .as_ref()
        .map(|s| (s.os_id, s.peer_ip, s.peer_port));
    unlock_udp();
    let Some((os_id, def_ip, def_port)) = info else {
        set_errno(EBADF);
        return -1;
    };
    let (ip, port) = if !dest_addr.is_null() {
        match extract_port_ip(dest_addr, addrlen) {
            Ok(v) => v,
            Err(e) => {
                set_errno(e);
                return -1;
            }
        }
    } else {
        (def_ip, def_port)
    };
    let ip_be = u32::from_be_bytes(ip);
    let data = core::slice::from_raw_parts(buf, len);
    let r = sys_udp_sendto(os_id, ip_be, port, data);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        r
    }
}

#[no_mangle]
pub unsafe extern "C" fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize {
    sendto(fd, buf, len, flags, ptr::null(), 0)
}

#[no_mangle]
pub unsafe extern "C" fn recvfrom(
    fd: i32,
    buf: *mut u8,
    len: usize,
    flags: i32,
    src_addr: *mut u8,
    addrlen: *mut u32,
) -> isize {
    if fd < FD_UDP_BASE || fd >= FD_UDP_LIMIT {
        set_errno(ENOTSOCK);
        return -1;
    }
    lock_udp();
    let info = UDP_SLOTS[(fd - FD_UDP_BASE) as usize]
        .as_ref()
        .map(|s| (s.os_id, s.is_v6, s.nonblock));
    unlock_udp();
    let Some((os_id, is_v6, nonblock)) = info else {
        set_errno(EBADF);
        return -1;
    };
    let timeout_ms = if nonblock || (flags & 0x40) != 0 {
        0
    } else {
        50
    };
    let mut peer = UdpPeer::default();
    let slice = core::slice::from_raw_parts_mut(buf, len);
    let r = sys_udp_recvfrom(os_id, slice, timeout_ms, &mut peer as *mut UdpPeer);
    if r < 0 {
        let e = (-r) as i32;
        set_errno(if e == crate::abi::ETIMEDOUT {
            EAGAIN
        } else {
            e
        });
        return -1;
    }
    if !src_addr.is_null() && !addrlen.is_null() {
        if is_v6 && *addrlen >= 28 {
            let mut s6 = SockAddrIn6::default();
            s6.sin6_family = AF_INET6 as u16;
            s6.sin6_port = peer.port.to_be();
            s6.sin6_addr[10] = 0xFF;
            s6.sin6_addr[11] = 0xFF;
            s6.sin6_addr[12..16].copy_from_slice(&peer.ip);
            *(src_addr as *mut SockAddrIn6) = s6;
            *addrlen = 28;
        } else if *addrlen >= 16 {
            let mut s4 = SockAddrIn::default();
            s4.sin_family = AF_INET as u16;
            s4.sin_port = peer.port.to_be();
            s4.sin_addr = u32::from_ne_bytes(peer.ip);
            *(src_addr as *mut SockAddrIn) = s4;
            *addrlen = 16;
        }
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize {
    recvfrom(fd, buf, len, flags, ptr::null_mut(), ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn getsockname(fd: i32, addr: *mut u8, addrlen: *mut u32) -> i32 {
    if fd < FD_UDP_BASE || fd >= FD_UDP_LIMIT || addr.is_null() || addrlen.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    lock_udp();
    let info = UDP_SLOTS[(fd - FD_UDP_BASE) as usize]
        .as_ref()
        .map(|s| (s.os_id, s.is_v6));
    unlock_udp();
    let Some((os_id, is_v6)) = info else {
        set_errno(EBADF);
        return -1;
    };
    let mut peer = UdpPeer::default();
    if sys_udp_getsockname(os_id, &mut peer) < 0 {
        set_errno(EBADF);
        return -1;
    }
    if is_v6 && *addrlen >= 28 {
        let mut s6 = SockAddrIn6::default();
        s6.sin6_family = AF_INET6 as u16;
        s6.sin6_port = peer.port.to_be();
        s6.sin6_addr[10] = 0xFF;
        s6.sin6_addr[11] = 0xFF;
        s6.sin6_addr[12..16].copy_from_slice(&peer.ip);
        *(addr as *mut SockAddrIn6) = s6;
        *addrlen = 28;
    } else if *addrlen >= 16 {
        let mut s4 = SockAddrIn::default();
        s4.sin_family = AF_INET as u16;
        s4.sin_port = peer.port.to_be();
        s4.sin_addr = u32::from_ne_bytes(peer.ip);
        *(addr as *mut SockAddrIn) = s4;
        *addrlen = 16;
    }
    0
}

#[no_mangle]
pub extern "C" fn setsockopt(_fd: i32, _lvl: i32, _opt: i32, _v: *const u8, _l: u32) -> i32 {
    0
}
#[no_mangle]
pub unsafe extern "C" fn getsockopt(
    _fd: i32,
    _lvl: i32,
    _opt: i32,
    v: *mut u8,
    l: *mut u32,
) -> i32 {
    if !v.is_null() && !l.is_null() && *l >= 4 {
        *(v as *mut i32) = 0;
        *l = 4;
    }
    0
}
#[no_mangle]
pub extern "C" fn shutdown(_fd: i32, _how: i32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn listen(_fd: i32, _backlog: i32) -> i32 {
    set_errno(crate::abi::ENOSYS);
    -1
}
#[no_mangle]
pub extern "C" fn accept(_fd: i32, _a: *mut u8, _l: *mut u32) -> i32 {
    set_errno(crate::abi::ENOSYS);
    -1
}

#[no_mangle]
pub unsafe extern "C" fn poll(fds: *mut LinuxPollFd, nfds: u64, timeout_ms: i32) -> i32 {
    let n = nfds as usize;
    if n == 0 {
        if timeout_ms > 0 {
            sys_sleep_until(now_monotonic_ns().saturating_add((timeout_ms as u64) * 1_000_000));
        }
        return 0;
    }
    let slice = core::slice::from_raw_parts_mut(fds, n);
    let deadline = if timeout_ms < 0 {
        u64::MAX
    } else if timeout_ms == 0 {
        0
    } else {
        now_monotonic_ns().saturating_add((timeout_ms as u64) * 1_000_000)
    };

    loop {
        let mut ready = 0i32;
        let mut udp_ids: Vec<u32> = Vec::new();
        let mut udp_indices: Vec<usize> = Vec::new();

        for (i, pfd) in slice.iter_mut().enumerate() {
            pfd.revents = 0;
            if pfd.fd < 0 {
                continue;
            }
            if pfd.fd >= FD_PIPE_BASE && pfd.fd < FD_PIPE_LIMIT {
                if (pfd.events & POLLIN) != 0 && pipe_is_readable(pfd.fd) {
                    pfd.revents |= POLLIN;
                }
                if (pfd.events & POLLOUT) != 0 {
                    pfd.revents |= POLLOUT;
                }
                if pfd.revents != 0 {
                    ready += 1;
                }
            } else if pfd.fd >= FD_UDP_BASE && pfd.fd < FD_UDP_LIMIT {
                if (pfd.events & POLLOUT) != 0 {
                    pfd.revents |= POLLOUT;
                }
                if (pfd.events & POLLIN) != 0 {
                    lock_udp();
                    if let Some(ref s) = UDP_SLOTS[(pfd.fd - FD_UDP_BASE) as usize] {
                        udp_ids.push(s.os_id);
                        udp_indices.push(i);
                    }
                    unlock_udp();
                }
                if pfd.revents != 0 {
                    ready += 1;
                }
            } else {
                // Regular file/console FD: always ready for write, avoid blocking forever on stdin
                if (pfd.events & POLLOUT) != 0 {
                    pfd.revents |= POLLOUT;
                    ready += 1;
                }
            }
        }

        if !udp_ids.is_empty() {
            let poll_wait = if ready > 0 || timeout_ms == 0 { 0 } else { 4 };
            let mask = sys_udp_poll(&udp_ids, poll_wait);
            if mask > 0 {
                for (bit, &idx) in udp_indices.iter().enumerate() {
                    if ((mask as u64) & (1u64 << bit)) != 0 {
                        if slice[idx].revents == 0 {
                            ready += 1;
                        }
                        slice[idx].revents |= POLLIN;
                    }
                }
            }
        }

        if ready > 0 || timeout_ms == 0 || now_monotonic_ns() >= deadline {
            return ready;
        }
        sys_yield();
    }
}

#[no_mangle]
pub unsafe extern "C" fn ppoll(
    fds: *mut LinuxPollFd,
    nfds: u64,
    tmo: *const LinuxTimespec,
    _sigmask: *const u8,
) -> i32 {
    let ms = if tmo.is_null() {
        -1
    } else {
        ((*tmo).tv_sec * 1000 + (*tmo).tv_nsec / 1_000_000) as i32
    };
    poll(fds, nfds, ms)
}

#[no_mangle]
pub unsafe extern "C" fn select(
    _nfds: i32,
    _rfds: *mut u8,
    _wfds: *mut u8,
    _efds: *mut u8,
    tv: *mut LinuxTimeval,
) -> i32 {
    if !tv.is_null() {
        let us = ((*tv).tv_sec as u64) * 1_000_000 + ((*tv).tv_usec as u64);
        if us > 0 {
            sys_sleep_until(now_monotonic_ns().saturating_add(us * 1_000));
        }
    }
    0
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut parts = [0u8; 4];
    let mut count = 0usize;
    for seg in s.split('.') {
        if count >= 4 || seg.is_empty() {
            return None;
        }
        let v: u32 = seg.parse().ok()?;
        if v > 255 {
            return None;
        }
        parts[count] = v as u8;
        count += 1;
    }
    if count == 4 {
        Some(parts)
    } else {
        None
    }
}

#[no_mangle]
pub unsafe extern "C" fn inet_pton(af: i32, src: *const u8, dst: *mut u8) -> i32 {
    let Some(s) = cstr_to_str(src) else {
        return 0;
    };
    if af == AF_INET {
        if let Some(ip) = parse_ipv4(s) {
            aot_memcpy(dst, ip.as_ptr(), 4);
            return 1;
        }
        return 0;
    }
    if af == AF_INET6 && (s == "::" || s == "::1") {
        let mut out = [0u8; 16];
        if s == "::1" {
            out[15] = 1;
        }
        aot_memcpy(dst, out.as_ptr(), 16);
        return 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn inet_ntop(af: i32, src: *const u8, dst: *mut u8, size: u32) -> *const u8 {
    if src.is_null() || dst.is_null() || size < 16 {
        set_errno(EINVAL);
        return ptr::null();
    }
    if af == AF_INET {
        let b = core::slice::from_raw_parts(src, 4);
        let s = alloc::format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]);
        let bytes = s.as_bytes();
        if bytes.len() + 1 > size as usize {
            set_errno(crate::abi::ERANGE);
            return ptr::null();
        }
        aot_memcpy(dst, bytes.as_ptr(), bytes.len());
        *dst.add(bytes.len()) = 0;
        return dst;
    }
    if af == AF_INET6 {
        let b = core::slice::from_raw_parts(src, 16);
        let s = if b[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] {
            alloc::format!("::ffff:{}.{}.{}.{}", b[12], b[13], b[14], b[15])
        } else if b == [0u8; 16] {
            alloc::string::String::from("::")
        } else {
            alloc::format!(
                "{:x}:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}",
                u16::from_be_bytes([b[0], b[1]]),
                u16::from_be_bytes([b[2], b[3]]),
                u16::from_be_bytes([b[4], b[5]]),
                u16::from_be_bytes([b[6], b[7]]),
                u16::from_be_bytes([b[8], b[9]]),
                u16::from_be_bytes([b[10], b[11]]),
                u16::from_be_bytes([b[12], b[13]]),
                u16::from_be_bytes([b[14], b[15]])
            )
        };
        let bytes = s.as_bytes();
        if bytes.len() + 1 > size as usize {
            set_errno(crate::abi::ERANGE);
            return ptr::null();
        }
        aot_memcpy(dst, bytes.as_ptr(), bytes.len());
        *dst.add(bytes.len()) = 0;
        return dst;
    }
    set_errno(EAFNOSUPPORT);
    ptr::null()
}

#[no_mangle]
pub unsafe extern "C" fn getaddrinfo(
    node: *const u8,
    service: *const u8,
    hints: *const AddrInfo,
    res: *mut *mut AddrInfo,
) -> i32 {
    if res.is_null() {
        return -1;
    }
    let host_str = cstr_to_str(node).unwrap_or("");
    let port: u16 = cstr_to_str(service)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let ip = if host_str.is_empty() || host_str == "0.0.0.0" || host_str == "::" {
        [0, 0, 0, 0]
    } else if host_str == "localhost" || host_str == "127.0.0.1" {
        [127, 0, 0, 1]
    } else if let Some(parsed) = parse_ipv4(host_str) {
        parsed
    } else {
        // External DNS lookup not available on isolated test network -> EAI_NONAME (-2)
        return -2;
    };

    let want_family = if !hints.is_null() {
        (*hints).ai_family
    } else {
        0
    };
    if want_family != 0 && want_family != AF_INET {
        // Prefer IPv4; if caller strictly asks AF_INET6 only, still return IPv4-mapped if wildcard.
        if want_family == AF_INET6 && ip == [0, 0, 0, 0] {
            let sa = alloc_aligned(core::mem::size_of::<SockAddrIn6>(), 8) as *mut SockAddrIn6;
            let ai = alloc_aligned(core::mem::size_of::<AddrInfo>(), 8) as *mut AddrInfo;
            *sa = SockAddrIn6::default();
            (*sa).sin6_family = AF_INET6 as u16;
            (*sa).sin6_port = port.to_be();
            *ai = AddrInfo {
                ai_flags: 0,
                ai_family: AF_INET6,
                ai_socktype: if !hints.is_null() && (*hints).ai_socktype != 0 {
                    (*hints).ai_socktype
                } else {
                    SOCK_DGRAM
                },
                ai_protocol: IPPROTO_UDP,
                ai_addrlen: 28,
                _pad: 0,
                ai_addr: sa as *mut u8,
                ai_canonname: ptr::null_mut(),
                ai_next: ptr::null_mut(),
            };
            *res = ai;
            return 0;
        }
        return -2;
    }

    let sa = alloc_aligned(core::mem::size_of::<SockAddrIn>(), 8) as *mut SockAddrIn;
    let ai = alloc_aligned(core::mem::size_of::<AddrInfo>(), 8) as *mut AddrInfo;
    *sa = SockAddrIn {
        sin_family: AF_INET as u16,
        sin_port: port.to_be(),
        sin_addr: u32::from_ne_bytes(ip),
        sin_zero: [0; 8],
    };
    *ai = AddrInfo {
        ai_flags: 0,
        ai_family: AF_INET,
        ai_socktype: if !hints.is_null() && (*hints).ai_socktype != 0 {
            (*hints).ai_socktype
        } else {
            SOCK_DGRAM
        },
        ai_protocol: IPPROTO_UDP,
        ai_addrlen: 16,
        _pad: 0,
        ai_addr: sa as *mut u8,
        ai_canonname: ptr::null_mut(),
        ai_next: ptr::null_mut(),
    };
    *res = ai;
    0
}

#[no_mangle]
pub unsafe extern "C" fn freeaddrinfo(mut res: *mut AddrInfo) {
    while !res.is_null() {
        let next = (*res).ai_next;
        if !(*res).ai_addr.is_null() {
            free_ptr((*res).ai_addr);
        }
        free_ptr(res as *mut u8);
        res = next;
    }
}

#[no_mangle]
pub extern "C" fn gai_strerror(_code: i32) -> *const u8 {
    b"getaddrinfo error\0".as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn gethostname(name: *mut u8, len: usize) -> i32 {
    let h = b"ffff-os\0";
    if !name.is_null() && len > 0 {
        let n = (h.len() - 1).min(len - 1);
        aot_memcpy(name, h.as_ptr(), n);
        *name.add(n) = 0;
    }
    0
}

#[no_mangle]
pub extern "C" fn if_nametoindex(_name: *const u8) -> u32 {
    1
}
#[no_mangle]
pub unsafe extern "C" fn getifaddrs(ifap: *mut *mut u8) -> i32 {
    if !ifap.is_null() {
        *ifap = ptr::null_mut();
    }
    0
}
#[no_mangle]
pub extern "C" fn freeifaddrs(_ifa: *mut u8) {}
#[no_mangle]
pub extern "C" fn getnameinfo(
    _sa: *const u8,
    _sal: u32,
    _h: *mut u8,
    _hl: u32,
    _s: *mut u8,
    _sl: u32,
    _f: i32,
) -> i32 {
    -2
}
#[no_mangle]
pub extern "C" fn gethostbyname(_name: *const u8) -> *mut u8 {
    ptr::null_mut()
}
#[no_mangle]
pub extern "C" fn getservbyname(_name: *const u8, _proto: *const u8) -> *mut u8 {
    ptr::null_mut()
}
