//! String, memory, ctype, wide-char, locale, number-parsing, and `qsort` native bindings.

#![allow(dead_code, suspicious_runtime_symbol_definitions)]

use core::ptr;

use crate::abi::{EINVAL, ERANGE};
use crate::allocator::alloc_aligned;
use crate::sync::set_errno;

extern "C" {
    pub fn aot_memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8;
    pub fn aot_memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8;
    pub fn aot_memset(dst: *mut u8, c: i32, n: usize) -> *mut u8;
    pub fn aot_memcmp(a: *const u8, b: *const u8, n: usize) -> i32;
    pub fn aot_memchr(s: *const u8, c: i32, n: usize) -> *const u8;
    pub fn aot_strlen(s: *const u8) -> usize;
}

pub unsafe extern "C" fn aot_strcmp(a: *const u8, b: *const u8) -> i32 {
    let mut i = 0;
    loop {
        let ca = *a.add(i);
        let cb = *b.add(i);
        if ca != cb || ca == 0 {
            return (ca as i32) - (cb as i32);
        }
        i += 1;
    }
}

// Standard C memory/string exports (needed by helpers.c, crypto.c, and Rust compiler).
#[allow(improper_ctypes_definitions)]
#[no_mangle]
pub unsafe extern "C" fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    aot_memcpy(dst, src, n)
}

#[no_mangle]
pub unsafe extern "C" fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    aot_memmove(dst, src, n)
}

#[no_mangle]
pub unsafe extern "C" fn memset(dst: *mut u8, c: i32, n: usize) -> *mut u8 {
    aot_memset(dst, c, n)
}

#[no_mangle]
pub unsafe extern "C" fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    aot_memcmp(a, b, n)
}

#[no_mangle]
pub unsafe extern "C" fn bcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    aot_memcmp(a, b, n)
}

#[no_mangle]
pub unsafe extern "C" fn memchr(s: *const u8, c: i32, n: usize) -> *const u8 {
    aot_memchr(s, c, n)
}

#[no_mangle]
pub unsafe extern "C" fn strlen(s: *const u8) -> usize {
    aot_strlen(s)
}

#[no_mangle]
pub unsafe extern "C" fn strnlen(s: *const u8, maxlen: usize) -> usize {
    let mut i = 0;
    while i < maxlen && *s.add(i) != 0 {
        i += 1;
    }
    i
}

#[no_mangle]
pub unsafe extern "C" fn strcmp(a: *const u8, b: *const u8) -> i32 {
    aot_strcmp(a, b)
}

#[no_mangle]
pub unsafe extern "C" fn strncmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    for i in 0..n {
        let ca = *a.add(i);
        let cb = *b.add(i);
        if ca != cb || ca == 0 {
            return (ca as i32) - (cb as i32);
        }
    }
    0
}

#[inline(always)]
fn ascii_lower(c: u8) -> u8 {
    if c.is_ascii_uppercase() {
        c + 32
    } else {
        c
    }
}

#[no_mangle]
pub unsafe extern "C" fn strcasecmp(a: *const u8, b: *const u8) -> i32 {
    let mut i = 0;
    loop {
        let ca = ascii_lower(*a.add(i));
        let cb = ascii_lower(*b.add(i));
        if ca != cb || ca == 0 {
            return (ca as i32) - (cb as i32);
        }
        i += 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn strncasecmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    for i in 0..n {
        let ca = ascii_lower(*a.add(i));
        let cb = ascii_lower(*b.add(i));
        if ca != cb || ca == 0 {
            return (ca as i32) - (cb as i32);
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn strcpy(dst: *mut u8, src: *const u8) -> *mut u8 {
    let n = aot_strlen(src) + 1;
    aot_memcpy(dst, src, n)
}

#[no_mangle]
pub unsafe extern "C" fn stpcpy(dst: *mut u8, src: *const u8) -> *mut u8 {
    let n = aot_strlen(src);
    aot_memcpy(dst, src, n + 1);
    dst.add(n)
}

#[no_mangle]
pub unsafe extern "C" fn strncpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    let mut i = 0;
    while i < n && *src.add(i) != 0 {
        *dst.add(i) = *src.add(i);
        i += 1;
    }
    while i < n {
        *dst.add(i) = 0;
        i += 1;
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn strcat(dst: *mut u8, src: *const u8) -> *mut u8 {
    let dlen = aot_strlen(dst);
    let slen = aot_strlen(src);
    aot_memcpy(dst.add(dlen), src, slen + 1);
    dst
}

#[no_mangle]
pub unsafe extern "C" fn strchr(s: *const u8, c: i32) -> *const u8 {
    let target = c as u8;
    let mut p = s;
    loop {
        let ch = *p;
        if ch == target {
            return p;
        }
        if ch == 0 {
            return ptr::null();
        }
        p = p.add(1);
    }
}

#[no_mangle]
pub unsafe extern "C" fn strrchr(s: *const u8, c: i32) -> *const u8 {
    let target = c as u8;
    let mut last = ptr::null();
    let mut p = s;
    loop {
        let ch = *p;
        if ch == target {
            last = p;
        }
        if ch == 0 {
            return last;
        }
        p = p.add(1);
    }
}

#[no_mangle]
pub unsafe extern "C" fn strstr(haystack: *const u8, needle: *const u8) -> *const u8 {
    let nlen = aot_strlen(needle);
    if nlen == 0 {
        return haystack;
    }
    let first = *needle;
    let mut p = haystack;
    while *p != 0 {
        if *p == first {
            let mut matched = true;
            for i in 1..nlen {
                let hc = *p.add(i);
                if hc == 0 {
                    return ptr::null();
                }
                if hc != *needle.add(i) {
                    matched = false;
                    break;
                }
            }
            if matched {
                return p;
            }
        }
        p = p.add(1);
    }
    ptr::null()
}

#[no_mangle]
pub unsafe extern "C" fn strpbrk(s: *const u8, accept: *const u8) -> *const u8 {
    let mut p = s;
    while *p != 0 {
        let ch = *p;
        let mut a = accept;
        while *a != 0 {
            if *a == ch {
                return p;
            }
            a = a.add(1);
        }
        p = p.add(1);
    }
    ptr::null()
}

#[no_mangle]
pub unsafe extern "C" fn strspn(s: *const u8, accept: *const u8) -> usize {
    let mut n = 0;
    while *s.add(n) != 0 {
        let ch = *s.add(n);
        let mut ok = false;
        let mut a = accept;
        while *a != 0 {
            if *a == ch {
                ok = true;
                break;
            }
            a = a.add(1);
        }
        if !ok {
            break;
        }
        n += 1;
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn strcspn(s: *const u8, reject: *const u8) -> usize {
    let mut n = 0;
    while *s.add(n) != 0 {
        let ch = *s.add(n);
        let mut r = reject;
        while *r != 0 {
            if *r == ch {
                return n;
            }
            r = r.add(1);
        }
        n += 1;
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn strdup(s: *const u8) -> *mut u8 {
    let n = aot_strlen(s) + 1;
    let p = alloc_aligned(n, 16);
    if !p.is_null() {
        aot_memcpy(p, s, n);
    }
    p
}

#[no_mangle]
pub unsafe extern "C" fn strtok_r(s: *mut u8, delim: *const u8, saveptr: *mut *mut u8) -> *mut u8 {
    let mut p = if !s.is_null() { s } else { *saveptr };
    if p.is_null() {
        return ptr::null_mut();
    }
    p = p.add(strspn(p, delim));
    if *p == 0 {
        *saveptr = ptr::null_mut();
        return ptr::null_mut();
    }
    let tok = p;
    let len = strcspn(tok, delim);
    let end = tok.add(len);
    if *end != 0 {
        *end = 0;
        *saveptr = end.add(1);
    } else {
        *saveptr = ptr::null_mut();
    }
    tok
}

// ---------------------------------------------------------------------------
// Ctype & glibc __ctype_b_loc / __ctype_tolower_loc tables (C locale)
// ---------------------------------------------------------------------------

// Glibc little-endian `_ISbit(bit)` encoding for `__ctype_b_loc`:
const _ISUPPER: u16 = 1 << 8;
const _ISLOWER: u16 = 1 << 9;
const _ISALPHA: u16 = 1 << 10;
const _ISDIGIT: u16 = 1 << 11;
const _ISXDIGIT: u16 = 1 << 12;
const _ISSPACE: u16 = 1 << 13;
const _ISPRINT: u16 = 1 << 14;
const _ISGRAPH: u16 = 1 << 15;
const _ISBLANK: u16 = 1 << 0;
const _ISCNTRL: u16 = 1 << 1;
const _ISPUNCT: u16 = 1 << 2;
const _ISALNUM: u16 = 1 << 3;

const fn build_ctype_b() -> [u16; 384] {
    let mut t = [0u16; 384];
    let mut i = 0usize;
    while i < 128 {
        let c = i as u8;
        let mut f = 0u16;
        if c >= b'A' && c <= b'Z' {
            f |= _ISUPPER | _ISALPHA | _ISALNUM | _ISGRAPH | _ISPRINT;
        }
        if c >= b'a' && c <= b'z' {
            f |= _ISLOWER | _ISALPHA | _ISALNUM | _ISGRAPH | _ISPRINT;
        }
        if c >= b'0' && c <= b'9' {
            f |= _ISDIGIT | _ISXDIGIT | _ISALNUM | _ISGRAPH | _ISPRINT;
        }
        if (c >= b'a' && c <= b'f') || (c >= b'A' && c <= b'F') {
            f |= _ISXDIGIT;
        }
        if c == b' ' || c == b'\t' {
            f |= _ISBLANK | _ISSPACE;
        }
        if c == b'\n' || c == b'\r' || c == 0x0b || c == 0x0c {
            f |= _ISSPACE;
        }
        if c == b' ' {
            f |= _ISPRINT;
        }
        if c < 0x20 || c == 0x7f {
            f |= _ISCNTRL;
        }
        if c >= 0x21 && c <= 0x7e && (f & _ISALNUM) == 0 {
            f |= _ISPUNCT | _ISGRAPH | _ISPRINT;
        }
        t[128 + i] = f;
        i += 1;
    }
    t
}

const fn build_ctype_tolower() -> [i32; 384] {
    let mut t = [0i32; 384];
    let mut i = 0usize;
    while i < 384 {
        let v = (i as i32) - 128;
        t[i] = if v >= (b'A' as i32) && v <= (b'Z' as i32) {
            v + 32
        } else {
            v
        };
        i += 1;
    }
    t
}

const fn build_ctype_toupper() -> [i32; 384] {
    let mut t = [0i32; 384];
    let mut i = 0usize;
    while i < 384 {
        let v = (i as i32) - 128;
        t[i] = if v >= (b'a' as i32) && v <= (b'z' as i32) {
            v - 32
        } else {
            v
        };
        i += 1;
    }
    t
}

static CTYPE_B_TABLE: [u16; 384] = build_ctype_b();
static CTYPE_TOLOWER_TABLE: [i32; 384] = build_ctype_tolower();
static CTYPE_TOUPPER_TABLE: [i32; 384] = build_ctype_toupper();
static mut CTYPE_B_PTR: *const u16 = unsafe { CTYPE_B_TABLE.as_ptr().add(128) };
static mut CTYPE_TOLOWER_PTR: *const i32 = unsafe { CTYPE_TOLOWER_TABLE.as_ptr().add(128) };
static mut CTYPE_TOUPPER_PTR: *const i32 = unsafe { CTYPE_TOUPPER_TABLE.as_ptr().add(128) };

#[no_mangle]
pub unsafe extern "C" fn __ctype_b_loc() -> *const *const u16 {
    &raw const CTYPE_B_PTR
}

#[no_mangle]
pub unsafe extern "C" fn __ctype_tolower_loc() -> *const *const i32 {
    &raw const CTYPE_TOLOWER_PTR
}

#[no_mangle]
pub unsafe extern "C" fn __ctype_toupper_loc() -> *const *const i32 {
    &raw const CTYPE_TOUPPER_PTR
}

#[no_mangle]
pub extern "C" fn tolower(c: i32) -> i32 {
    if c >= b'A' as i32 && c <= b'Z' as i32 {
        c + 32
    } else {
        c
    }
}
#[no_mangle]
pub extern "C" fn toupper(c: i32) -> i32 {
    if c >= b'a' as i32 && c <= b'z' as i32 {
        c - 32
    } else {
        c
    }
}
#[no_mangle]
pub extern "C" fn isupper(c: i32) -> i32 {
    if c >= b'A' as i32 && c <= b'Z' as i32 {
        1
    } else {
        0
    }
}
#[no_mangle]
pub extern "C" fn islower(c: i32) -> i32 {
    if c >= b'a' as i32 && c <= b'z' as i32 {
        1
    } else {
        0
    }
}
#[no_mangle]
pub extern "C" fn isalpha(c: i32) -> i32 {
    if (c >= b'A' as i32 && c <= b'Z' as i32) || (c >= b'a' as i32 && c <= b'z' as i32) {
        1
    } else {
        0
    }
}
#[no_mangle]
pub extern "C" fn isalnum(c: i32) -> i32 {
    if isalpha(c) != 0 || (c >= b'0' as i32 && c <= b'9' as i32) {
        1
    } else {
        0
    }
}
#[no_mangle]
pub extern "C" fn isspace(c: i32) -> i32 {
    if matches!(c, 0x20 | 0x09 | 0x0a | 0x0b | 0x0c | 0x0d) {
        1
    } else {
        0
    }
}
#[no_mangle]
pub extern "C" fn isgraph(c: i32) -> i32 {
    if c >= 0x21 && c <= 0x7e {
        1
    } else {
        0
    }
}
#[no_mangle]
pub extern "C" fn ispunct(c: i32) -> i32 {
    if isgraph(c) != 0 && isalnum(c) == 0 {
        1
    } else {
        0
    }
}
#[no_mangle]
pub extern "C" fn iscntrl(c: i32) -> i32 {
    if (c >= 0 && c < 0x20) || c == 0x7f {
        1
    } else {
        0
    }
}
#[no_mangle]
pub extern "C" fn isxdigit(c: i32) -> i32 {
    if (c >= b'0' as i32 && c <= b'9' as i32)
        || (c >= b'a' as i32 && c <= b'f' as i32)
        || (c >= b'A' as i32 && c <= b'F' as i32)
    {
        1
    } else {
        0
    }
}

// Wide char / multibyte / C locale
#[no_mangle]
pub extern "C" fn __ctype_get_mb_cur_max() -> usize {
    1
}
#[no_mangle]
pub extern "C" fn btowc(c: i32) -> i32 {
    if c >= 0 && c <= 0x7f {
        c
    } else {
        -1
    }
}
#[no_mangle]
pub extern "C" fn wctob(c: i32) -> i32 {
    if c >= 0 && c <= 0x7f {
        c
    } else {
        -1
    }
}

#[no_mangle]
pub unsafe extern "C" fn mblen(s: *const u8, n: usize) -> i32 {
    if s.is_null() {
        return 0; // stateless encoding
    }
    if n == 0 {
        return -1;
    }
    if *s == 0 {
        return 0;
    }
    // UTF-8 sequence length
    let b = *s;
    let need = if b < 0x80 {
        1
    } else if (b & 0xE0) == 0xC0 {
        2
    } else if (b & 0xF0) == 0xE0 {
        3
    } else if (b & 0xF8) == 0xF0 {
        4
    } else {
        return 1;
    };
    if n < need {
        -1
    } else {
        need as i32
    }
}

#[no_mangle]
pub unsafe extern "C" fn mbrtowc(pwc: *mut u32, s: *const u8, n: usize, _ps: *mut u8) -> usize {
    if s.is_null() {
        return 0;
    }
    if n == 0 {
        return (-2isize) as usize;
    }
    let ch = *s;
    if !pwc.is_null() {
        *pwc = ch as u32;
    }
    if ch == 0 {
        0
    } else {
        1
    }
}

#[no_mangle]
pub unsafe extern "C" fn wcrtomb(s: *mut u8, wc: u32, _ps: *mut u8) -> usize {
    if s.is_null() {
        return 1;
    }
    *s = (wc & 0xFF) as u8;
    1
}

#[no_mangle]
pub unsafe extern "C" fn mbstowcs(dst: *mut u32, src: *const u8, n: usize) -> usize {
    let mut i = 0;
    while *src.add(i) != 0 {
        if !dst.is_null() {
            if i >= n {
                return i;
            }
            *dst.add(i) = *src.add(i) as u32;
        }
        i += 1;
    }
    if !dst.is_null() && i < n {
        *dst.add(i) = 0;
    }
    i
}

#[no_mangle]
pub unsafe extern "C" fn mbsrtowcs(
    dst: *mut u32,
    src: *mut *const u8,
    len: usize,
    _ps: *mut u8,
) -> usize {
    let s = *src;
    let mut i = 0;
    while *s.add(i) != 0 {
        if !dst.is_null() {
            if i >= len {
                *src = s.add(i);
                return i;
            }
            *dst.add(i) = *s.add(i) as u32;
        }
        i += 1;
    }
    if !dst.is_null() && i < len {
        *dst.add(i) = 0;
        *src = ptr::null();
    }
    i
}

#[no_mangle]
pub unsafe extern "C" fn mbsnrtowcs(
    dst: *mut u32,
    src: *mut *const u8,
    nms: usize,
    len: usize,
    _ps: *mut u8,
) -> usize {
    let s = *src;
    let mut i = 0;
    while i < nms && *s.add(i) != 0 {
        if !dst.is_null() {
            if i >= len {
                *src = s.add(i);
                return i;
            }
            *dst.add(i) = *s.add(i) as u32;
        }
        i += 1;
    }
    if !dst.is_null() && i < len {
        *dst.add(i) = 0;
    }
    *src = if i < nms && *s.add(i) == 0 {
        ptr::null()
    } else {
        s.add(i)
    };
    i
}

#[no_mangle]
pub unsafe extern "C" fn wcsnrtombs(
    dst: *mut u8,
    src: *mut *const u32,
    nwc: usize,
    len: usize,
    _ps: *mut u8,
) -> usize {
    let s = *src;
    let mut i = 0;
    while i < nwc && *s.add(i) != 0 {
        if !dst.is_null() {
            if i >= len {
                *src = s.add(i);
                return i;
            }
            *dst.add(i) = (*s.add(i) & 0xFF) as u8;
        }
        i += 1;
    }
    if !dst.is_null() && i < len {
        *dst.add(i) = 0;
    }
    *src = if i < nwc && *s.add(i) == 0 {
        ptr::null()
    } else {
        s.add(i)
    };
    i
}

#[no_mangle]
pub unsafe extern "C" fn wcslen(s: *const u32) -> usize {
    let mut i = 0;
    while *s.add(i) != 0 {
        i += 1;
    }
    i
}
#[no_mangle]
pub unsafe extern "C" fn wcsnlen(s: *const u32, max: usize) -> usize {
    let mut i = 0;
    while i < max && *s.add(i) != 0 {
        i += 1;
    }
    i
}
#[no_mangle]
pub unsafe extern "C" fn wcscmp(a: *const u32, b: *const u32) -> i32 {
    let mut i = 0;
    loop {
        let ca = *a.add(i);
        let cb = *b.add(i);
        if ca != cb || ca == 0 {
            return (ca as i64 - cb as i64).signum() as i32;
        }
        i += 1;
    }
}
#[no_mangle]
pub unsafe extern "C" fn wcsncmp(a: *const u32, b: *const u32, n: usize) -> i32 {
    for i in 0..n {
        let ca = *a.add(i);
        let cb = *b.add(i);
        if ca != cb || ca == 0 {
            return (ca as i64 - cb as i64).signum() as i32;
        }
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn wcsncpy(d: *mut u32, s: *const u32, n: usize) -> *mut u32 {
    let mut i = 0;
    while i < n && *s.add(i) != 0 {
        *d.add(i) = *s.add(i);
        i += 1;
    }
    while i < n {
        *d.add(i) = 0;
        i += 1;
    }
    d
}
#[no_mangle]
pub unsafe extern "C" fn wmemcpy(d: *mut u32, s: *const u32, n: usize) -> *mut u32 {
    ptr::copy_nonoverlapping(s, d, n);
    d
}
#[no_mangle]
pub unsafe extern "C" fn wmemmove(d: *mut u32, s: *const u32, n: usize) -> *mut u32 {
    ptr::copy(s, d, n);
    d
}
#[no_mangle]
pub unsafe extern "C" fn wmemset(d: *mut u32, c: u32, n: usize) -> *mut u32 {
    for i in 0..n {
        *d.add(i) = c;
    }
    d
}
#[no_mangle]
pub unsafe extern "C" fn wmemcmp(a: *const u32, b: *const u32, n: usize) -> i32 {
    for i in 0..n {
        if *a.add(i) != *b.add(i) {
            return if *a.add(i) < *b.add(i) { -1 } else { 1 };
        }
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn wmemchr(s: *const u32, c: u32, n: usize) -> *const u32 {
    for i in 0..n {
        if *s.add(i) == c {
            return s.add(i);
        }
    }
    ptr::null()
}
#[no_mangle]
pub unsafe extern "C" fn wcsdup(s: *const u32) -> *mut u32 {
    let n = wcslen(s) + 1;
    let p = alloc_aligned(n * 4, 16) as *mut u32;
    if !p.is_null() {
        ptr::copy_nonoverlapping(s, p, n);
    }
    p
}
#[no_mangle]
pub unsafe extern "C" fn wcsstr(h: *const u32, nd: *const u32) -> *const u32 {
    let nl = wcslen(nd);
    if nl == 0 {
        return h;
    }
    let mut p = h;
    while *p != 0 {
        if *p == *nd && wmemcmp(p, nd, nl) == 0 {
            return p;
        }
        p = p.add(1);
    }
    ptr::null()
}

// Real glibc `struct __locale_struct` so libstdc++ `std::ctype<char>` reads valid C-locale tables!
static C_STR: &[u8] = b"C\0";
static DOT_STR: &[u8] = b".\0";
static EMPTY_STR: &[u8] = b"\0";

#[repr(C)]
struct GlibcLocaleStruct {
    __locales: [*const u8; 13],
    __ctype_b: *const u16,
    __ctype_tolower: *const i32,
    __ctype_toupper: *const i32,
    __names: [*const u8; 13],
}

unsafe impl Sync for GlibcLocaleStruct {}

static C_LOCALE_STRUCT: GlibcLocaleStruct = GlibcLocaleStruct {
    __locales: [ptr::null(); 13],
    __ctype_b: unsafe { CTYPE_B_TABLE.as_ptr().add(128) },
    __ctype_tolower: unsafe { CTYPE_TOLOWER_TABLE.as_ptr().add(128) },
    __ctype_toupper: unsafe { CTYPE_TOUPPER_TABLE.as_ptr().add(128) },
    __names: [C_STR.as_ptr(); 13],
};

#[repr(C)]
pub struct CLconv {
    pub decimal_point: *const u8,
    pub thousands_sep: *const u8,
    pub grouping: *const u8,
    pub pad: [usize; 9],
}

static mut C_LCONV: CLconv = CLconv {
    decimal_point: DOT_STR.as_ptr(),
    thousands_sep: EMPTY_STR.as_ptr(),
    grouping: EMPTY_STR.as_ptr(),
    pad: [0; 9],
};

#[no_mangle]
pub unsafe extern "C" fn __newlocale(_mask: i32, _loc: *const u8, _base: *mut u8) -> *mut u8 {
    &C_LOCALE_STRUCT as *const GlibcLocaleStruct as *mut u8
}
#[no_mangle]
pub unsafe extern "C" fn __uselocale(_loc: *mut u8) -> *mut u8 {
    &C_LOCALE_STRUCT as *const GlibcLocaleStruct as *mut u8
}
#[no_mangle]
pub unsafe extern "C" fn __duplocale(_loc: *mut u8) -> *mut u8 {
    &C_LOCALE_STRUCT as *const GlibcLocaleStruct as *mut u8
}
#[no_mangle]
pub unsafe extern "C" fn __freelocale(_loc: *mut u8) {}
#[no_mangle]
pub unsafe extern "C" fn setlocale(_cat: i32, _loc: *const u8) -> *const u8 {
    C_STR.as_ptr()
}
#[no_mangle]
pub unsafe extern "C" fn localeconv() -> *mut CLconv {
    &raw mut C_LCONV
}
#[no_mangle]
pub unsafe extern "C" fn nl_langinfo(_item: i32) -> *const u8 {
    EMPTY_STR.as_ptr()
}
#[no_mangle]
pub unsafe extern "C" fn __nl_langinfo_l(_item: i32, _loc: *mut u8) -> *const u8 {
    EMPTY_STR.as_ptr()
}
#[no_mangle]
pub unsafe extern "C" fn strcoll(a: *const u8, b: *const u8) -> i32 {
    aot_strcmp(a, b)
}
#[no_mangle]
pub unsafe extern "C" fn __strcoll_l(a: *const u8, b: *const u8, _l: *mut u8) -> i32 {
    aot_strcmp(a, b)
}
#[no_mangle]
pub unsafe extern "C" fn __wcscoll_l(a: *const u32, b: *const u32, _l: *mut u8) -> i32 {
    wcscmp(a, b)
}
#[no_mangle]
pub unsafe extern "C" fn __towlower_l(c: u32, _l: *mut u8) -> u32 {
    tolower(c as i32) as u32
}
#[no_mangle]
pub unsafe extern "C" fn __towupper_l(c: u32, _l: *mut u8) -> u32 {
    toupper(c as i32) as u32
}
#[no_mangle]
pub unsafe extern "C" fn __strxfrm_l(dst: *mut u8, src: *const u8, n: usize, _l: *mut u8) -> usize {
    let slen = aot_strlen(src);
    if !dst.is_null() && n > 0 {
        let copy = slen.min(n - 1);
        aot_memcpy(dst, src, copy);
        *dst.add(copy) = 0;
    }
    slen
}
#[no_mangle]
pub unsafe extern "C" fn __wcsxfrm_l(
    dst: *mut u32,
    src: *const u32,
    n: usize,
    _l: *mut u8,
) -> usize {
    let slen = wcslen(src);
    if !dst.is_null() && n > 0 {
        let copy = slen.min(n - 1);
        ptr::copy_nonoverlapping(src, dst, copy);
        *dst.add(copy) = 0;
    }
    slen
}

#[no_mangle]
pub unsafe extern "C" fn __wctype_l(prop: *const u8, _l: *mut u8) -> usize {
    if prop.is_null() {
        return 0;
    }
    let s = core::slice::from_raw_parts(prop, aot_strlen(prop));
    match s {
        b"alnum" => 1,
        b"alpha" => 2,
        b"blank" => 3,
        b"cntrl" => 4,
        b"digit" => 5,
        b"graph" => 6,
        b"lower" => 7,
        b"print" => 8,
        b"punct" => 9,
        b"space" => 10,
        b"upper" => 11,
        b"xdigit" => 12,
        _ => 0,
    }
}

#[no_mangle]
pub extern "C" fn __iswctype_l(wc: u32, desc: usize, _l: *mut u8) -> i32 {
    let c = wc as i32;
    match desc {
        1 => isalnum(c),
        2 => isalpha(c),
        3 => {
            if c == b' ' as i32 || c == b'\t' as i32 {
                1
            } else {
                0
            }
        }
        4 => iscntrl(c),
        5 => {
            if c >= b'0' as i32 && c <= b'9' as i32 {
                1
            } else {
                0
            }
        }
        6 => isgraph(c),
        7 => islower(c),
        8 => {
            if c >= 0x20 && c <= 0x7e {
                1
            } else {
                0
            }
        }
        9 => ispunct(c),
        10 => isspace(c),
        11 => isupper(c),
        12 => isxdigit(c),
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Number parsing: strtol/strtoul/strtoll/strtoull/strtod/strtof/atoi
// ---------------------------------------------------------------------------

unsafe fn parse_int_generic(
    nptr: *const u8,
    endptr: *mut *mut u8,
    mut base: i32,
    signed: bool,
) -> u64 {
    let mut p = nptr;
    while isspace(*p as i32) != 0 {
        p = p.add(1);
    }
    let mut neg = false;
    if *p == b'-' {
        neg = true;
        p = p.add(1);
    } else if *p == b'+' {
        p = p.add(1);
    }
    if base == 0 {
        if *p == b'0' {
            if *p.add(1) == b'x' || *p.add(1) == b'X' {
                base = 16;
                p = p.add(2);
            } else {
                base = 8;
            }
        } else {
            base = 10;
        }
    } else if base == 16 && *p == b'0' && (*p.add(1) == b'x' || *p.add(1) == b'X') {
        p = p.add(2);
    } else if base < 2 || base > 36 {
        set_errno(EINVAL);
        if !endptr.is_null() {
            *endptr = nptr as *mut u8;
        }
        return 0;
    }

    let mut acc: u64 = 0;
    let mut any = false;
    let mut overflow = false;
    let b = base as u64;
    loop {
        let ch = *p;
        let d = if ch >= b'0' && ch <= b'9' {
            (ch - b'0') as u64
        } else if ch >= b'a' && ch <= b'z' {
            (ch - b'a' + 10) as u64
        } else if ch >= b'A' && ch <= b'Z' {
            (ch - b'A' + 10) as u64
        } else {
            break;
        };
        if d >= b {
            break;
        }
        any = true;
        match acc.checked_mul(b).and_then(|v| v.checked_add(d)) {
            Some(v) => acc = v,
            None => overflow = true,
        }
        p = p.add(1);
    }
    if !endptr.is_null() {
        *endptr = if any { p as *mut u8 } else { nptr as *mut u8 };
    }
    if !any {
        return 0;
    }
    if signed {
        if overflow || (!neg && acc > i64::MAX as u64) || (neg && acc > (i64::MAX as u64) + 1) {
            set_errno(ERANGE);
            return if neg {
                i64::MIN as u64
            } else {
                i64::MAX as u64
            };
        }
        if neg {
            acc.wrapping_neg()
        } else {
            acc
        }
    } else {
        if overflow {
            set_errno(ERANGE);
            return u64::MAX;
        }
        if neg {
            acc.wrapping_neg()
        } else {
            acc
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn strtol(s: *const u8, e: *mut *mut u8, b: i32) -> i64 {
    parse_int_generic(s, e, b, true) as i64
}
#[no_mangle]
pub unsafe extern "C" fn strtoll(s: *const u8, e: *mut *mut u8, b: i32) -> i64 {
    parse_int_generic(s, e, b, true) as i64
}
#[no_mangle]
pub unsafe extern "C" fn __isoc23_strtol(s: *const u8, e: *mut *mut u8, b: i32) -> i64 {
    strtol(s, e, b)
}
#[no_mangle]
pub unsafe extern "C" fn __isoc23_strtoll(s: *const u8, e: *mut *mut u8, b: i32) -> i64 {
    strtoll(s, e, b)
}
#[no_mangle]
pub unsafe extern "C" fn strtoul(s: *const u8, e: *mut *mut u8, b: i32) -> u64 {
    parse_int_generic(s, e, b, false)
}
#[no_mangle]
pub unsafe extern "C" fn strtoull(s: *const u8, e: *mut *mut u8, b: i32) -> u64 {
    parse_int_generic(s, e, b, false)
}
#[no_mangle]
pub unsafe extern "C" fn __isoc23_strtoul(s: *const u8, e: *mut *mut u8, b: i32) -> u64 {
    strtoul(s, e, b)
}
#[no_mangle]
pub unsafe extern "C" fn __isoc23_strtoull(s: *const u8, e: *mut *mut u8, b: i32) -> u64 {
    strtoull(s, e, b)
}
#[no_mangle]
pub unsafe extern "C" fn atoi(s: *const u8) -> i32 {
    strtol(s, ptr::null_mut(), 10) as i32
}

#[no_mangle]
pub unsafe extern "C" fn __isoc23_wcstol(s: *const u32, endptr: *mut *mut u32, base: i32) -> i64 {
    let mut buf = [0u8; 64];
    let mut n = 0;
    while n < 63 && *s.add(n) != 0 && *s.add(n) < 128 {
        buf[n] = *s.add(n) as u8;
        n += 1;
    }
    buf[n] = 0;
    let mut ep = ptr::null_mut();
    let v = strtol(buf.as_ptr(), &mut ep, base);
    if !endptr.is_null() {
        let consumed = (ep as usize).saturating_sub(buf.as_ptr() as usize);
        *endptr = s.add(consumed) as *mut u32;
    }
    v
}

#[no_mangle]
pub unsafe extern "C" fn strtod(nptr: *const u8, endptr: *mut *mut u8) -> f64 {
    let mut p = nptr;
    while isspace(*p as i32) != 0 {
        p = p.add(1);
    }
    let start = p;
    if *p == b'+' || *p == b'-' {
        p = p.add(1);
    }
    // Check inf/nan
    let neg = *start == b'-';
    if (ascii_lower(*p) == b'i')
        && (ascii_lower(*p.add(1)) == b'n')
        && (ascii_lower(*p.add(2)) == b'f')
    {
        p = p.add(3);
        if ascii_lower(*p) == b'i'
            && ascii_lower(*p.add(1)) == b'n'
            && ascii_lower(*p.add(2)) == b'i'
            && ascii_lower(*p.add(3)) == b't'
            && ascii_lower(*p.add(4)) == b'y'
        {
            p = p.add(5);
        }
        if !endptr.is_null() {
            *endptr = p as *mut u8;
        }
        return if neg {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if (ascii_lower(*p) == b'n')
        && (ascii_lower(*p.add(1)) == b'a')
        && (ascii_lower(*p.add(2)) == b'n')
    {
        p = p.add(3);
        if *p == b'(' {
            let mut q = p.add(1);
            while *q != 0 && *q != b')' {
                q = q.add(1);
            }
            if *q == b')' {
                p = q.add(1);
            }
        }
        if !endptr.is_null() {
            *endptr = p as *mut u8;
        }
        return f64::NAN;
    }
    // Hex float fallback via quad_math
    if *p == b'0' && (*p.add(1) == b'x' || *p.add(1) == b'X') {
        let mut bits = [0u64; 2];
        crate::math::aot_strtold_l_out(nptr, endptr, ptr::null_mut(), bits.as_mut_ptr());
        // Convert binary128 bits -> f64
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
        return f64::from_bits((sign << 63) | ((exp64 as u64) << 52) | mant52);
    }

    // Scan valid decimal float token and parse with Rust core::str::parse::<f64>() (exact Eisel-Lemire!).
    let mut digits = false;
    while *p >= b'0' && *p <= b'9' {
        digits = true;
        p = p.add(1);
    }
    if *p == b'.' {
        p = p.add(1);
        while *p >= b'0' && *p <= b'9' {
            digits = true;
            p = p.add(1);
        }
    }
    if !digits {
        if !endptr.is_null() {
            *endptr = nptr as *mut u8;
        }
        return 0.0;
    }
    if *p == b'e' || *p == b'E' {
        let mut ep = p.add(1);
        if *ep == b'+' || *ep == b'-' {
            ep = ep.add(1);
        }
        if *ep >= b'0' && *ep <= b'9' {
            while *ep >= b'0' && *ep <= b'9' {
                ep = ep.add(1);
            }
            p = ep;
        }
    }
    if !endptr.is_null() {
        *endptr = p as *mut u8;
    }
    let slice = core::slice::from_raw_parts(start, (p as usize) - (start as usize));
    if let Ok(s) = core::str::from_utf8(slice) {
        if let Ok(v) = s.parse::<f64>() {
            return v;
        }
    }
    0.0
}

#[no_mangle]
pub unsafe extern "C" fn __strtod_l(s: *const u8, e: *mut *mut u8, _l: *mut u8) -> f64 {
    strtod(s, e)
}
#[no_mangle]
pub unsafe extern "C" fn strtof(s: *const u8, e: *mut *mut u8) -> f32 {
    strtod(s, e) as f32
}
#[no_mangle]
pub unsafe extern "C" fn __strtof_l(s: *const u8, e: *mut *mut u8, _l: *mut u8) -> f32 {
    strtod(s, e) as f32
}

// ---------------------------------------------------------------------------
// strerror / __xpg_strerror_r
// ---------------------------------------------------------------------------

fn errno_msg(e: i32) -> &'static [u8] {
    match e {
        0 => b"Success\0",
        1 => b"Operation not permitted\0",
        2 => b"No such file or directory\0",
        4 => b"Interrupted system call\0",
        5 => b"Input/output error\0",
        9 => b"Bad file descriptor\0",
        11 => b"Resource temporarily unavailable\0",
        12 => b"Cannot allocate memory\0",
        13 => b"Permission denied\0",
        14 => b"Bad address\0",
        16 => b"Device or resource busy\0",
        17 => b"File exists\0",
        20 => b"Not a directory\0",
        21 => b"Is a directory\0",
        22 => b"Invalid argument\0",
        28 => b"No space left on device\0",
        30 => b"Read-only file system\0",
        38 => b"Function not implemented\0",
        39 => b"Directory not empty\0",
        98 => b"Address already in use\0",
        110 => b"Connection timed out\0",
        _ => b"Unknown error\0",
    }
}

#[no_mangle]
pub extern "C" fn strerror(errnum: i32) -> *const u8 {
    errno_msg(errnum).as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn __xpg_strerror_r(errnum: i32, buf: *mut u8, buflen: usize) -> i32 {
    if buf.is_null() || buflen == 0 {
        return ERANGE;
    }
    let msg = errno_msg(errnum);
    let copy = (msg.len() - 1).min(buflen - 1);
    aot_memcpy(buf, msg.as_ptr(), copy);
    *buf.add(copy) = 0;
    0
}

#[no_mangle]
pub unsafe extern "C" fn strerror_r(errnum: i32, buf: *mut u8, buflen: usize) -> *mut u8 {
    let _ = __xpg_strerror_r(errnum, buf, buflen);
    buf
}

// ---------------------------------------------------------------------------
// In-place heapsort for guest `qsort` (O(N log N) worst-case, O(1) stack!)
// ---------------------------------------------------------------------------

unsafe fn swap_elem(a: *mut u8, b: *mut u8, size: usize) {
    if a == b {
        return;
    }
    let mut i = 0;
    while i + 8 <= size {
        let va = ptr::read_unaligned(a.add(i) as *const u64);
        let vb = ptr::read_unaligned(b.add(i) as *const u64);
        ptr::write_unaligned(a.add(i) as *mut u64, vb);
        ptr::write_unaligned(b.add(i) as *mut u64, va);
        i += 8;
    }
    while i < size {
        let t = *a.add(i);
        *a.add(i) = *b.add(i);
        *b.add(i) = t;
        i += 1;
    }
}

pub unsafe fn guest_qsort(base: *mut u8, nmemb: usize, size: usize, cmp_guest_pc: u64) {
    if nmemb < 2 || size == 0 || base.is_null() {
        return;
    }
    let sift = |mut root: usize, end: usize| loop {
        let child = root * 2 + 1;
        if child >= end {
            break;
        }
        let mut swap_idx = root;
        if (crate::callback(
            cmp_guest_pc,
            base.add(swap_idx * size) as u64,
            base.add(child * size) as u64,
            0,
        ) as i32)
            < 0
        {
            swap_idx = child;
        }
        if child + 1 < end
            && (crate::callback(
                cmp_guest_pc,
                base.add(swap_idx * size) as u64,
                base.add((child + 1) * size) as u64,
                0,
            ) as i32)
                < 0
        {
            swap_idx = child + 1;
        }
        if swap_idx == root {
            break;
        }
        swap_elem(base.add(root * size), base.add(swap_idx * size), size);
        root = swap_idx;
    };
    let mut start = nmemb / 2;
    while start > 0 {
        start -= 1;
        sift(start, nmemb);
    }
    let mut end = nmemb;
    while end > 1 {
        end -= 1;
        swap_elem(base, base.add(end * size), size);
        sift(0, end);
    }
}
