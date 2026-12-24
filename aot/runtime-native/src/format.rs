//! Native AArch64 `va_list` formatter (`printf`, `fprintf`, `vfprintf`, `sprintf`, `snprintf`,
//! `vsnprintf`) and `sscanf`/`fscanf` — zero glibc `<printf.h>` dependency.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::abi::AotState;
use crate::strings::{aot_strlen, isspace, strtod, strtol, strtoul};
use crate::vfs::{fwrite, stdout, NativeFile};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ArmVa {
    pub stack: usize,
    pub gr_top: usize,
    pub vr_top: usize,
    pub gr_offs: i32,
    pub vr_offs: i32,
}

impl ArmVa {
    fn from_state(s: &AotState, fixed_gp: usize) -> Self {
        Self {
            stack: s.x[31] as usize,
            gr_top: unsafe { s.x.as_ptr().add(8) as usize },
            vr_top: unsafe { s.v.as_ptr().add(8) as usize },
            gr_offs: ((fixed_gp as i32) - 8) * 8,
            vr_offs: -128,
        }
    }

    unsafe fn next_gp(&mut self) -> u64 {
        if self.gr_offs < 0 {
            let addr = (self.gr_top as isize + self.gr_offs as isize) as *const u64;
            self.gr_offs += 8;
            *addr
        } else {
            let addr = self.stack as *const u64;
            self.stack += 8;
            *addr
        }
    }

    unsafe fn next_f64(&mut self) -> f64 {
        if self.vr_offs < 0 {
            let addr = (self.vr_top as isize + self.vr_offs as isize) as *const u64;
            self.vr_offs += 16;
            f64::from_bits(*addr)
        } else {
            let addr = self.stack as *const u64;
            self.stack += 8;
            f64::from_bits(*addr)
        }
    }

    unsafe fn next_ld_as_f64(&mut self) -> f64 {
        let bits: [u64; 2] = if self.vr_offs < 0 {
            let addr = (self.vr_top as isize + self.vr_offs as isize) as *const [u64; 2];
            self.vr_offs += 16;
            *addr
        } else {
            self.stack = (self.stack + 15) & !15;
            let addr = self.stack as *const [u64; 2];
            self.stack += 16;
            *addr
        };
        let sign = (bits[1] >> 63) & 1;
        let exp128 = ((bits[1] >> 48) & 0x7FFF) as i32;
        if exp128 == 0 {
            return f64::from_bits(sign << 63);
        }
        if exp128 == 0x7FFF {
            return f64::from_bits((sign << 63) | (0x7FFu64 << 52));
        }
        let exp64 = exp128 - 16383 + 1023;
        if exp64 <= 0 {
            return f64::from_bits(sign << 63);
        }
        if exp64 >= 0x7FF {
            return f64::from_bits((sign << 63) | (0x7FFu64 << 52));
        }
        let mant52 = ((bits[1] & 0xFFFF_FFFF_FFFF) << 4) | (bits[0] >> 60);
        f64::from_bits((sign << 63) | ((exp64 as u64) << 52) | mant52)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FmtKind {
    Printf,
    Fprintf,
    Vfprintf,
    Sprintf,
    Snprintf,
    Vsnprintf,
}

fn push_padded(
    out: &mut Vec<u8>,
    prefix: &[u8],
    body: &[u8],
    width: usize,
    left: bool,
    zero: bool,
) {
    let total = prefix.len() + body.len();
    let pad = width.saturating_sub(total);
    if left {
        out.extend_from_slice(prefix);
        out.extend_from_slice(body);
        for _ in 0..pad {
            out.push(b' ');
        }
    } else if zero {
        out.extend_from_slice(prefix);
        for _ in 0..pad {
            out.push(b'0');
        }
        out.extend_from_slice(body);
    } else {
        for _ in 0..pad {
            out.push(b' ');
        }
        out.extend_from_slice(prefix);
        out.extend_from_slice(body);
    }
}

fn fmt_uint(mut v: u64, base: u64, upper: bool, min_digits: usize) -> Vec<u8> {
    let digits = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut rev = Vec::new();
    if v == 0 && min_digits == 0 {
        return rev;
    }
    if v == 0 {
        rev.push(b'0');
    } else {
        while v > 0 {
            rev.push(digits[(v % base) as usize]);
            v /= base;
        }
    }
    while rev.len() < min_digits {
        rev.push(b'0');
    }
    rev.reverse();
    rev
}

unsafe fn format_arm_va(fmt_ptr: *const u8, va: &mut ArmVa) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    if fmt_ptr.is_null() {
        return out;
    }
    let mut p = fmt_ptr;
    while *p != 0 {
        if *p != b'%' {
            out.push(*p);
            p = p.add(1);
            continue;
        }
        p = p.add(1);
        if *p == b'%' {
            out.push(b'%');
            p = p.add(1);
            continue;
        }
        // Flags
        let mut left = false;
        let mut plus = false;
        let mut space = false;
        let mut alt = false;
        let mut zero = false;
        loop {
            match *p {
                b'-' => left = true,
                b'+' => plus = true,
                b' ' => space = true,
                b'#' => alt = true,
                b'0' => zero = true,
                _ => break,
            }
            p = p.add(1);
        }
        // Width
        let mut width: usize = 0;
        if *p == b'*' {
            p = p.add(1);
            let w = va.next_gp() as i32;
            if w < 0 {
                left = true;
                width = (-w) as usize;
            } else {
                width = w as usize;
            }
        } else {
            while *p >= b'0' && *p <= b'9' {
                width = width * 10 + (*p - b'0') as usize;
                p = p.add(1);
            }
        }
        // Precision
        let mut prec: Option<usize> = None;
        if *p == b'.' {
            p = p.add(1);
            if *p == b'*' {
                p = p.add(1);
                let pr = va.next_gp() as i32;
                if pr >= 0 {
                    prec = Some(pr as usize);
                }
            } else {
                let mut pr = 0usize;
                while *p >= b'0' && *p <= b'9' {
                    pr = pr * 10 + (*p - b'0') as usize;
                    p = p.add(1);
                }
                prec = Some(pr);
            }
        }
        // Length modifier
        let mut long_cnt = 0u8;
        let mut is_short = 0u8;
        let mut is_ld = false;
        loop {
            match *p {
                b'l' => {
                    long_cnt += 1;
                    p = p.add(1);
                }
                b'h' => {
                    is_short += 1;
                    p = p.add(1);
                }
                b'z' | b't' | b'j' => {
                    long_cnt = 2;
                    p = p.add(1);
                }
                b'L' => {
                    is_ld = true;
                    p = p.add(1);
                }
                _ => break,
            }
        }
        let spec = *p;
        if spec == 0 {
            break;
        }
        p = p.add(1);

        match spec {
            b'd' | b'i' => {
                let raw = va.next_gp();
                let val: i64 = if long_cnt >= 1 {
                    raw as i64
                } else if is_short == 2 {
                    (raw as i8) as i64
                } else if is_short == 1 {
                    (raw as i16) as i64
                } else {
                    (raw as i32) as i64
                };
                let (prefix, mag): (&[u8], u64) = if val < 0 {
                    (b"-", val.wrapping_neg() as u64)
                } else if plus {
                    (b"+", val as u64)
                } else if space {
                    (b" ", val as u64)
                } else {
                    (b"", val as u64)
                };
                let min_d = prec.unwrap_or(1);
                let body = fmt_uint(mag, 10, false, min_d);
                push_padded(&mut out, prefix, &body, width, left, zero && prec.is_none());
            }
            b'u' | b'x' | b'X' | b'o' => {
                let raw = va.next_gp();
                let val: u64 = if long_cnt >= 1 {
                    raw
                } else if is_short == 2 {
                    raw as u8 as u64
                } else if is_short == 1 {
                    raw as u16 as u64
                } else {
                    raw as u32 as u64
                };
                let (base, upper, pfx): (u64, bool, &[u8]) = match spec {
                    b'u' => (10, false, b""),
                    b'o' => (8, false, if alt && val != 0 { b"0" } else { b"" }),
                    b'x' => (16, false, if alt && val != 0 { b"0x" } else { b"" }),
                    _ => (16, true, if alt && val != 0 { b"0X" } else { b"" }),
                };
                let min_d = prec.unwrap_or(1);
                let body = fmt_uint(val, base, upper, min_d);
                push_padded(&mut out, pfx, &body, width, left, zero && prec.is_none());
            }
            b'p' => {
                let val = va.next_gp();
                if val == 0 {
                    push_padded(&mut out, b"", b"(nil)", width, left, false);
                } else {
                    let body = fmt_uint(val, 16, false, 1);
                    push_padded(&mut out, b"0x", &body, width, left, false);
                }
            }
            b'c' => {
                let ch = va.next_gp() as u8;
                push_padded(&mut out, b"", &[ch], width, left, false);
            }
            b's' => {
                let sptr = va.next_gp() as *const u8;
                let bytes = if sptr.is_null() {
                    b"(null)" as &[u8]
                } else {
                    let full = aot_strlen(sptr);
                    let n = prec.map(|pr| pr.min(full)).unwrap_or(full);
                    core::slice::from_raw_parts(sptr, n)
                };
                push_padded(&mut out, b"", bytes, width, left, false);
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
                let v = if is_ld {
                    va.next_ld_as_f64()
                } else {
                    va.next_f64()
                };
                let pr = prec.unwrap_or(6);
                let mut s = String::new();
                if v.is_nan() {
                    let _ = s.write_str(if spec.is_ascii_uppercase() {
                        "NAN"
                    } else {
                        "nan"
                    });
                } else if v.is_infinite() {
                    if v.is_sign_negative() {
                        let _ = s.write_char('-');
                    }
                    let _ = s.write_str(if spec.is_ascii_uppercase() {
                        "INF"
                    } else {
                        "inf"
                    });
                } else {
                    let neg = v.is_sign_negative();
                    let av = libm::fabs(v);
                    if neg {
                        let _ = s.write_char('-');
                    } else if plus {
                        let _ = s.write_char('+');
                    } else if space {
                        let _ = s.write_char(' ');
                    }
                    match spec {
                        b'e' => {
                            let _ = write!(s, "{:.*}", pr, av);
                        } // compact fallback below
                        b'E' => {
                            let _ = write!(s, "{:.*E}", pr, av);
                        }
                        b'g' | b'G' => {
                            if av != 0.0 && (av < 1e-4 || av >= libm::pow(10.0, pr.max(1) as f64)) {
                                if spec == b'G' {
                                    let _ = write!(s, "{:.*E}", pr.saturating_sub(1), av);
                                } else {
                                    let _ = write!(s, "{:.*e}", pr.saturating_sub(1), av);
                                }
                            } else {
                                let _ = write!(s, "{:.*}", pr, av);
                                if !alt && s.contains('.') {
                                    while s.ends_with('0') {
                                        s.pop();
                                    }
                                    if s.ends_with('.') {
                                        s.pop();
                                    }
                                }
                            }
                        }
                        _ => {
                            let _ = write!(s, "{:.*}", pr, av);
                        }
                    }
                }
                push_padded(&mut out, b"", s.as_bytes(), width, left, zero);
            }
            b'n' => {
                let ptr_n = va.next_gp() as *mut i32;
                if !ptr_n.is_null() {
                    *ptr_n = out.len() as i32;
                }
            }
            other => {
                out.push(b'%');
                out.push(other);
            }
        }
    }
    out
}

pub unsafe fn aot_format_dispatch(s: &mut AotState, kind: FmtKind) {
    let fixed: usize = match kind {
        FmtKind::Printf => 1,
        FmtKind::Snprintf | FmtKind::Vsnprintf => 3,
        _ => 2,
    };
    let fmt = s.x[fixed - 1] as *const u8;
    let mut va = if kind == FmtKind::Vfprintf || kind == FmtKind::Vsnprintf {
        *(s.x[fixed] as *const ArmVa)
    } else {
        ArmVa::from_state(s, fixed)
    };

    let formatted = format_arm_va(fmt, &mut va);
    let len = formatted.len();
    match kind {
        FmtKind::Printf => {
            if len > 0 {
                fwrite(formatted.as_ptr(), 1, len, stdout);
            }
            s.x[0] = len as u64;
        }
        FmtKind::Fprintf | FmtKind::Vfprintf => {
            let stream = s.x[0] as *mut NativeFile;
            if len > 0 && !stream.is_null() {
                fwrite(formatted.as_ptr(), 1, len, stream);
            }
            s.x[0] = len as u64;
        }
        FmtKind::Sprintf => {
            let dst = s.x[0] as *mut u8;
            if !dst.is_null() {
                crate::strings::aot_memcpy(dst, formatted.as_ptr(), len);
                *dst.add(len) = 0;
            }
            s.x[0] = len as u64;
        }
        FmtKind::Snprintf | FmtKind::Vsnprintf => {
            let dst = s.x[0] as *mut u8;
            let cap = s.x[1] as usize;
            if !dst.is_null() && cap > 0 {
                let copy = len.min(cap - 1);
                crate::strings::aot_memcpy(dst, formatted.as_ptr(), copy);
                *dst.add(copy) = 0;
            }
            s.x[0] = len as u64;
        }
    }
}

/// Native AArch64 `sscanf` / `vsscanf` implementation (supports `%d %i %u %x %X %f %lf %s %c %n` + widths).
pub unsafe fn aot_sscanf_dispatch(s: &mut AotState, is_va: bool) {
    let mut input = s.x[0] as *const u8;
    let mut fmt = s.x[1] as *const u8;
    let mut va = if is_va {
        *(s.x[2] as *const ArmVa)
    } else {
        ArmVa::from_state(s, 2)
    };
    let start = input;
    let mut assigned = 0i32;

    while *fmt != 0 {
        if isspace(*fmt as i32) != 0 {
            while isspace(*input as i32) != 0 {
                input = input.add(1);
            }
            fmt = fmt.add(1);
            continue;
        }
        if *fmt != b'%' {
            if *input != *fmt {
                break;
            }
            input = input.add(1);
            fmt = fmt.add(1);
            continue;
        }
        fmt = fmt.add(1);
        if *fmt == b'%' {
            if *input != b'%' {
                break;
            }
            input = input.add(1);
            fmt = fmt.add(1);
            continue;
        }
        let mut suppress = false;
        if *fmt == b'*' {
            suppress = true;
            fmt = fmt.add(1);
        }
        let mut width: usize = 0;
        while *fmt >= b'0' && *fmt <= b'9' {
            width = width * 10 + (*fmt - b'0') as usize;
            fmt = fmt.add(1);
        }
        let mut long_cnt = 0u8;
        let mut short_cnt = 0u8;
        loop {
            match *fmt {
                b'l' => {
                    long_cnt += 1;
                    fmt = fmt.add(1);
                }
                b'h' => {
                    short_cnt += 1;
                    fmt = fmt.add(1);
                }
                b'z' | b't' | b'j' => {
                    long_cnt = 2;
                    fmt = fmt.add(1);
                }
                _ => break,
            }
        }
        let spec = *fmt;
        if spec == 0 {
            break;
        }
        fmt = fmt.add(1);

        if spec == b'n' {
            if !suppress {
                let p = va.next_gp() as *mut i32;
                if !p.is_null() {
                    *p = (input as usize - start as usize) as i32;
                }
            }
            continue;
        }
        if spec != b'c' && spec != b'[' {
            while isspace(*input as i32) != 0 {
                input = input.add(1);
            }
        }
        if *input == 0 {
            if assigned == 0 {
                assigned = -1;
            }
            break;
        }
        match spec {
            b'd' | b'i' | b'u' | b'x' | b'X' | b'o' => {
                let base = match spec {
                    b'd' | b'u' => 10,
                    b'x' | b'X' => 16,
                    b'o' => 8,
                    _ => 0,
                };
                // Copy bounded slice if width specified
                let mut tmp = [0u8; 64];
                let parse_src = if width > 0 {
                    let mut n = 0;
                    while n < width.min(63) && *input.add(n) != 0 {
                        tmp[n] = *input.add(n);
                        n += 1;
                    }
                    tmp[n] = 0;
                    tmp.as_ptr()
                } else {
                    input
                };
                let mut ep = core::ptr::null_mut();
                let val = if spec == b'd' || spec == b'i' {
                    strtol(parse_src, &mut ep, base) as u64
                } else {
                    strtoul(parse_src, &mut ep, base)
                };
                let consumed = (ep as usize).saturating_sub(parse_src as usize);
                if consumed == 0 {
                    break;
                }
                input = input.add(consumed);
                if !suppress {
                    let dst = va.next_gp();
                    if long_cnt >= 1 {
                        *(dst as *mut u64) = val;
                    } else if short_cnt == 2 {
                        *(dst as *mut u8) = val as u8;
                    } else if short_cnt == 1 {
                        *(dst as *mut u16) = val as u16;
                    } else {
                        *(dst as *mut u32) = val as u32;
                    }
                    assigned += 1;
                }
            }
            b'f' | b'g' | b'e' | b'E' | b'G' | b'F' => {
                let mut ep = core::ptr::null_mut();
                let val = strtod(input, &mut ep);
                if ep as usize == input as usize {
                    break;
                }
                input = ep;
                if !suppress {
                    let dst = va.next_gp();
                    if long_cnt >= 1 {
                        *(dst as *mut f64) = val;
                    } else {
                        *(dst as *mut f32) = val as f32;
                    }
                    assigned += 1;
                }
            }
            b's' => {
                let max = if width > 0 { width } else { usize::MAX };
                let dst = if suppress {
                    core::ptr::null_mut()
                } else {
                    va.next_gp() as *mut u8
                };
                let mut n = 0;
                while n < max && *input != 0 && isspace(*input as i32) == 0 {
                    if !dst.is_null() {
                        *dst.add(n) = *input;
                    }
                    input = input.add(1);
                    n += 1;
                }
                if n == 0 {
                    break;
                }
                if !dst.is_null() {
                    *dst.add(n) = 0;
                    assigned += 1;
                }
            }
            b'c' => {
                let cnt = if width > 0 { width } else { 1 };
                let dst = if suppress {
                    core::ptr::null_mut()
                } else {
                    va.next_gp() as *mut u8
                };
                for i in 0..cnt {
                    if *input == 0 {
                        break;
                    }
                    if !dst.is_null() {
                        *dst.add(i) = *input;
                    }
                    input = input.add(1);
                }
                if !suppress {
                    assigned += 1;
                }
            }
            _ => break,
        }
    }
    s.x[0] = assigned as i64 as u64;
}
