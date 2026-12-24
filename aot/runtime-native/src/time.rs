//! Clocks, sleep, calendar conversion, and `strftime` over native FFFF-OS `SYS_CLOCK_INFO`/`SYS_SLEEP_UNTIL`.

#![allow(dead_code)]

use crate::abi::{LinuxTimespec, LinuxTimeval, LinuxTm, EINVAL};
use crate::sync::set_errno;
use crate::sys::{sys_clock_info, sys_sleep_until};

const CLOCK_REALTIME: i32 = 0;
const CLOCK_MONOTONIC: i32 = 1;
const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
const CLOCK_MONOTONIC_RAW: i32 = 4;
const CLOCK_REALTIME_COARSE: i32 = 5;
const CLOCK_MONOTONIC_COARSE: i32 = 6;
const CLOCK_BOOTTIME: i32 = 7;

static UTC_STR: &[u8] = b"UTC\0";
static mut STATIC_TM: LinuxTm = LinuxTm {
    tm_sec: 0,
    tm_min: 0,
    tm_hour: 0,
    tm_mday: 1,
    tm_mon: 0,
    tm_year: 70,
    tm_wday: 4,
    tm_yday: 0,
    tm_isdst: 0,
    _pad: 0,
    tm_gmtoff: 0,
    tm_zone: core::ptr::null(),
};

pub fn now_monotonic_ns() -> u64 {
    sys_clock_info().monotonic_ns
}

pub fn now_realtime_ns() -> u64 {
    let ci = sys_clock_info();
    let boot = if ci.boot_unix_sec == 0 {
        1_735_689_600u64 // 2025-01-01 fallback if offline
    } else {
        ci.boot_unix_sec
    };
    boot.saturating_mul(1_000_000_000)
        .saturating_add(ci.monotonic_ns)
}

#[no_mangle]
pub unsafe extern "C" fn clock_gettime(clk_id: i32, tp: *mut LinuxTimespec) -> i32 {
    if tp.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    let ns = match clk_id {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => now_realtime_ns(),
        CLOCK_MONOTONIC
        | CLOCK_MONOTONIC_RAW
        | CLOCK_MONOTONIC_COARSE
        | CLOCK_BOOTTIME
        | CLOCK_PROCESS_CPUTIME_ID
        | CLOCK_THREAD_CPUTIME_ID => now_monotonic_ns(),
        _ => {
            set_errno(EINVAL);
            return -1;
        }
    };
    (*tp).tv_sec = (ns / 1_000_000_000) as i64;
    (*tp).tv_nsec = (ns % 1_000_000_000) as i64;
    0
}

#[no_mangle]
pub unsafe extern "C" fn gettimeofday(tv: *mut LinuxTimeval, _tz: *mut u8) -> i32 {
    if !tv.is_null() {
        let ns = now_realtime_ns();
        (*tv).tv_sec = (ns / 1_000_000_000) as i64;
        (*tv).tv_usec = ((ns % 1_000_000_000) / 1_000) as i64;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn time(tloc: *mut i64) -> i64 {
    let sec = (now_realtime_ns() / 1_000_000_000) as i64;
    if !tloc.is_null() {
        *tloc = sec;
    }
    sec
}

#[no_mangle]
pub extern "C" fn clock() -> i64 {
    (now_monotonic_ns() / 1_000) as i64 // CLOCKS_PER_SEC = 1_000_000
}

#[no_mangle]
pub unsafe extern "C" fn nanosleep(req: *const LinuxTimespec, rem: *mut LinuxTimespec) -> i32 {
    if req.is_null() || (*req).tv_sec < 0 || (*req).tv_nsec < 0 || (*req).tv_nsec >= 1_000_000_000 {
        set_errno(EINVAL);
        return -1;
    }
    let dur = ((*req).tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add((*req).tv_nsec as u64);
    if dur > 0 {
        let target = now_monotonic_ns().saturating_add(dur);
        sys_sleep_until(target);
    }
    if !rem.is_null() {
        (*rem).tv_sec = 0;
        (*rem).tv_nsec = 0;
    }
    0
}

#[no_mangle]
pub extern "C" fn usleep(usec: u32) -> i32 {
    if usec > 0 {
        let target = now_monotonic_ns().saturating_add((usec as u64) * 1_000);
        sys_sleep_until(target);
    }
    0
}

/// Howard Hinnant's civil-from-days algorithm (pure integer, exact for all Unix timestamps).
fn unix_to_tm(unix_sec: i64) -> LinuxTm {
    let days = unix_sec.div_euclid(86400);
    let secs_of_day = unix_sec.rem_euclid(86400);
    let hour = (secs_of_day / 3600) as i32;
    let min = ((secs_of_day % 3600) / 60) as i32;
    let sec = (secs_of_day % 60) as i32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as i32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as i32;
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;

    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    const MDAYS: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let yday = MDAYS[(m - 1) as usize] + d - 1 + if is_leap && m > 2 { 1 } else { 0 };
    let wday = (days + 4).rem_euclid(7) as i32;

    LinuxTm {
        tm_sec: sec,
        tm_min: min,
        tm_hour: hour,
        tm_mday: d,
        tm_mon: m - 1,
        tm_year: year - 1900,
        tm_wday: wday,
        tm_yday: yday,
        tm_isdst: 0,
        _pad: 0,
        tm_gmtoff: 0,
        tm_zone: UTC_STR.as_ptr(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn gmtime_r(timep: *const i64, res: *mut LinuxTm) -> *mut LinuxTm {
    if timep.is_null() || res.is_null() {
        return core::ptr::null_mut();
    }
    *res = unix_to_tm(*timep);
    res
}

#[no_mangle]
pub unsafe extern "C" fn localtime_r(timep: *const i64, res: *mut LinuxTm) -> *mut LinuxTm {
    gmtime_r(timep, res)
}

#[no_mangle]
pub unsafe extern "C" fn localtime(timep: *const i64) -> *mut LinuxTm {
    if timep.is_null() {
        return core::ptr::null_mut();
    }
    STATIC_TM = unix_to_tm(*timep);
    &raw mut STATIC_TM
}

fn push_bytes(out: *mut u8, max: usize, pos: &mut usize, s: &[u8]) {
    for &b in s {
        if *pos + 1 < max {
            unsafe {
                *out.add(*pos) = b;
            }
            *pos += 1;
        }
    }
}

fn push_dec(out: *mut u8, max: usize, pos: &mut usize, val: i32, width: usize) {
    let mut tmp = [b'0'; 16];
    let mut v = if val < 0 { -val } else { val } as u32;
    let mut i = 16;
    while v > 0 || (16 - i) < width {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    push_bytes(out, max, pos, &tmp[i..16]);
}

#[no_mangle]
pub unsafe extern "C" fn strftime(
    s: *mut u8,
    max: usize,
    fmt: *const u8,
    tm: *const LinuxTm,
) -> usize {
    if s.is_null() || max == 0 || fmt.is_null() || tm.is_null() {
        return 0;
    }
    let t = &*tm;
    let mut pos = 0usize;
    let mut p = fmt;
    while *p != 0 {
        if *p != b'%' {
            push_bytes(s, max, &mut pos, &[*p]);
            p = p.add(1);
            continue;
        }
        p = p.add(1);
        if *p == b'E' || *p == b'O' {
            p = p.add(1);
        }
        match *p {
            0 => break,
            b'%' => push_bytes(s, max, &mut pos, b"%"),
            b'Y' => push_dec(s, max, &mut pos, t.tm_year + 1900, 4),
            b'y' => push_dec(s, max, &mut pos, (t.tm_year + 1900) % 100, 2),
            b'm' => push_dec(s, max, &mut pos, t.tm_mon + 1, 2),
            b'd' => push_dec(s, max, &mut pos, t.tm_mday, 2),
            b'e' => push_dec(s, max, &mut pos, t.tm_mday, 1),
            b'H' => push_dec(s, max, &mut pos, t.tm_hour, 2),
            b'M' => push_dec(s, max, &mut pos, t.tm_min, 2),
            b'S' => push_dec(s, max, &mut pos, t.tm_sec, 2),
            b'F' => {
                push_dec(s, max, &mut pos, t.tm_year + 1900, 4);
                push_bytes(s, max, &mut pos, b"-");
                push_dec(s, max, &mut pos, t.tm_mon + 1, 2);
                push_bytes(s, max, &mut pos, b"-");
                push_dec(s, max, &mut pos, t.tm_mday, 2);
            }
            b'T' | b'X' => {
                push_dec(s, max, &mut pos, t.tm_hour, 2);
                push_bytes(s, max, &mut pos, b":");
                push_dec(s, max, &mut pos, t.tm_min, 2);
                push_bytes(s, max, &mut pos, b":");
                push_dec(s, max, &mut pos, t.tm_sec, 2);
            }
            b'Z' => push_bytes(s, max, &mut pos, b"UTC"),
            b'z' => push_bytes(s, max, &mut pos, b"+0000"),
            other => push_bytes(s, max, &mut pos, &[b'%', other]),
        }
        p = p.add(1);
    }
    *s.add(pos) = 0;
    pos
}

#[no_mangle]
pub unsafe extern "C" fn __strftime_l(
    s: *mut u8,
    max: usize,
    fmt: *const u8,
    tm: *const LinuxTm,
    _loc: *mut u8,
) -> usize {
    strftime(s, max, fmt, tm)
}
