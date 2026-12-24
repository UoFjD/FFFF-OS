use std::cell::RefCell;
use std::collections::BTreeMap;

use crate::errno;
use crate::userptr::{
    ArgvLimits, In, InOut, Out, Pod, UserMemory, UserPtr, MAX_ARGV_BYTES, MAX_CSTRING_BYTES,
    MAX_USER_TRANSFER_BYTES, USER_PAGE_SIZE,
};

const MOCK_USER_MAX: u64 = 0xFFFF;

struct Page {
    data: Vec<u8>,
    readable: bool,
    writable: bool,
}

#[derive(Default)]
struct MockState {
    pages: BTreeMap<u64, Page>,
    ensures: Vec<(u64, usize, bool)>,
    copy_ins: usize,
    copy_outs: usize,
    trace: Vec<String>,
}

struct MockMem {
    state: RefCell<MockState>,
}

impl MockMem {
    fn new() -> Self {
        Self {
            state: RefCell::new(MockState::default()),
        }
    }

    fn map_page(&self, page_va: u64, readable: bool, writable: bool) {
        assert_eq!(page_va & (USER_PAGE_SIZE as u64 - 1), 0);
        self.state.borrow_mut().pages.insert(
            page_va,
            Page {
                data: vec![0u8; USER_PAGE_SIZE],
                readable,
                writable,
            },
        );
    }

    fn map_rw(&self, page_va: u64) {
        self.map_page(page_va, true, true);
    }

    fn set_perms(&self, page_va: u64, readable: bool, writable: bool) {
        let mut st = self.state.borrow_mut();
        let page = st.pages.get_mut(&page_va).expect("page not mapped");
        page.readable = readable;
        page.writable = writable;
    }

    fn unmap(&self, page_va: u64) {
        assert!(self.state.borrow_mut().pages.remove(&page_va).is_some());
    }

    /// Test setup helper: write bytes directly through mapped pages.
    fn put(&self, va: u64, bytes: &[u8]) {
        let mut st = self.state.borrow_mut();
        let mut off = 0usize;
        while off < bytes.len() {
            let cur = va + off as u64;
            let page_va = cur & !(USER_PAGE_SIZE as u64 - 1);
            let page_off = (cur as usize) & (USER_PAGE_SIZE - 1);
            let chunk = (USER_PAGE_SIZE - page_off).min(bytes.len() - off);
            let page = st.pages.get_mut(&page_va).expect("put on unmapped page");
            page.data[page_off..page_off + chunk].copy_from_slice(&bytes[off..off + chunk]);
            off += chunk;
        }
    }

    /// Test helper: read bytes directly from mapped pages.
    fn peek(&self, va: u64, len: usize) -> Vec<u8> {
        let st = self.state.borrow();
        let mut out = vec![0u8; len];
        let mut off = 0usize;
        while off < len {
            let cur = va + off as u64;
            let page_va = cur & !(USER_PAGE_SIZE as u64 - 1);
            let page_off = (cur as usize) & (USER_PAGE_SIZE - 1);
            let chunk = (USER_PAGE_SIZE - page_off).min(len - off);
            let page = st.pages.get(&page_va).expect("peek on unmapped page");
            out[off..off + chunk].copy_from_slice(&page.data[page_off..page_off + chunk]);
            off += chunk;
        }
        out
    }

    fn put_u64(&self, va: u64, value: u64) {
        self.put(va, &value.to_le_bytes());
    }

    fn ensures(&self) -> Vec<(u64, usize, bool)> {
        self.state.borrow().ensures.clone()
    }

    fn clear_records(&self) {
        let mut st = self.state.borrow_mut();
        st.ensures.clear();
        st.copy_ins = 0;
        st.copy_outs = 0;
        st.trace.clear();
    }

    fn copy_counts(&self) -> (usize, usize) {
        let st = self.state.borrow();
        (st.copy_ins, st.copy_outs)
    }

    fn trace(&self) -> Vec<String> {
        self.state.borrow().trace.clone()
    }
}

impl UserMemory for MockMem {
    const USER_VA_MAX: u64 = MOCK_USER_MAX;

    fn ensure_user_range(&self, va: u64, len: usize, write: bool) -> Result<(), i32> {
        let mut st = self.state.borrow_mut();
        st.ensures.push((va, len, write));
        st.trace
            .push(format!("ensure(va={:#x},len={},write={})", va, len, write));
        let mut off = 0usize;
        while off < len {
            let cur = va.checked_add(off as u64).ok_or(-errno::EFAULT)?;
            let page_va = cur & !(USER_PAGE_SIZE as u64 - 1);
            if !st.pages.contains_key(&page_va) {
                return Err(-errno::EFAULT);
            }
            let page_off = (cur as usize) & (USER_PAGE_SIZE - 1);
            off += (USER_PAGE_SIZE - page_off).min(len - off);
        }
        Ok(())
    }

    fn copy_from_user(&self, va: u64, dst: &mut [u8]) -> Result<(), i32> {
        let mut st = self.state.borrow_mut();
        st.copy_ins += 1;
        st.trace
            .push(format!("copy_in(va={:#x},len={})", va, dst.len()));
        let mut off = 0usize;
        while off < dst.len() {
            let cur = va.checked_add(off as u64).ok_or(-errno::EFAULT)?;
            let page_va = cur & !(USER_PAGE_SIZE as u64 - 1);
            let page_off = (cur as usize) & (USER_PAGE_SIZE - 1);
            let chunk = (USER_PAGE_SIZE - page_off).min(dst.len() - off);
            let page = st.pages.get(&page_va).ok_or(-errno::EFAULT)?;
            if !page.readable {
                return Err(-errno::EFAULT);
            }
            dst[off..off + chunk].copy_from_slice(&page.data[page_off..page_off + chunk]);
            off += chunk;
        }
        Ok(())
    }

    fn copy_to_user(&self, va: u64, src: &[u8]) -> Result<(), i32> {
        let mut st = self.state.borrow_mut();
        st.copy_outs += 1;
        st.trace
            .push(format!("copy_out(va={:#x},len={})", va, src.len()));
        let mut off = 0usize;
        while off < src.len() {
            let cur = va.checked_add(off as u64).ok_or(-errno::EFAULT)?;
            let page_va = cur & !(USER_PAGE_SIZE as u64 - 1);
            let page_off = (cur as usize) & (USER_PAGE_SIZE - 1);
            let chunk = (USER_PAGE_SIZE - page_off).min(src.len() - off);
            let page = st.pages.get_mut(&page_va).ok_or(-errno::EFAULT)?;
            if !page.writable {
                return Err(-errno::EFAULT);
            }
            page.data[page_off..page_off + chunk].copy_from_slice(&src[off..off + chunk]);
            off += chunk;
        }
        Ok(())
    }
}

fn page_of(va: u64) -> u64 {
    va & !(USER_PAGE_SIZE as u64 - 1)
}

#[test]
fn typed_read_write_unaligned_and_validate_order() {
    let mem = MockMem::new();
    mem.map_rw(0x1000);

    let ptr = UserPtr::<u64, InOut>::new(0x1003);
    let value = 0x1122_3344_5566_7788u64;
    assert_eq!(ptr.write(&mem, &value), Ok(()));
    assert_eq!(ptr.read(&mem), Ok(value));
    assert_eq!(
        mem.peek(0x1003, 8),
        vec![0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
    );
    assert_eq!(mem.ensures(), vec![(0x1003, 8, true), (0x1003, 8, false)]);
    assert_eq!(
        mem.trace(),
        vec![
            "ensure(va=0x1003,len=8,write=true)".to_string(),
            "copy_out(va=0x1003,len=8)".to_string(),
            "ensure(va=0x1003,len=8,write=false)".to_string(),
            "copy_in(va=0x1003,len=8)".to_string(),
        ]
    );
    assert_eq!(mem.copy_counts(), (1, 1));
}

#[test]
fn typed_array_crosses_page_boundary() {
    let mem = MockMem::new();
    mem.map_rw(0x1000);
    mem.map_rw(0x2000);

    let data = [0x10u8, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70];
    let ptr = UserPtr::<u8, InOut>::new(0x1FFD);
    assert_eq!(ptr.write_array(&mem, &data), Ok(()));
    assert_eq!(mem.peek(0x1FFD, data.len()), data);
    let mut out = [0u8; 7];
    assert_eq!(ptr.read_array(&mem, &mut out), Ok(()));
    assert_eq!(out, data);

    // Unaligned u32 array also crosses 0x2000 boundary (2 bytes before, 2 bytes after).
    let vals = [0xAABB_CCDDu32, 0x0102_0304];
    let u32_ptr = UserPtr::<u32, InOut>::new(0x1FFE);
    assert_eq!(u32_ptr.write_array(&mem, &vals), Ok(()));
    let mut vals_out = [0u32; 2];
    assert_eq!(u32_ptr.read_array(&mem, &mut vals_out), Ok(()));
    assert_eq!(vals_out, vals);
}

#[test]
fn missing_cross_page_mapping_returns_efault_before_copy() {
    let mem = MockMem::new();
    mem.map_rw(0x1000);
    let ptr = UserPtr::<u8, Out>::new(0x1FFE);
    assert_eq!(ptr.write_array(&mem, &[1, 2, 3, 4]), Err(-errno::EFAULT));
    assert_eq!(mem.copy_counts(), (0, 0));
    assert_eq!(mem.ensures(), vec![(0x1FFE, 4, true)]);
}

#[test]
fn range_checks_precede_backend_even_if_page_exists() {
    let mem = MockMem::new();
    // Map a page above the configured user VA maximum; UserPtr must reject before consulting it.
    mem.map_rw(0x10000);
    let out_of_range = UserPtr::<u32, In>::new(0x10000);
    assert_eq!(out_of_range.read(&mem), Err(-errno::EFAULT));
    assert!(mem.ensures().is_empty());
    assert_eq!(mem.copy_counts(), (0, 0));

    let overflow = UserPtr::<u16, In>::new(u64::MAX - 1);
    assert_eq!(overflow.read(&mem), Err(-errno::EFAULT));
    assert!(mem.ensures().is_empty());

    let overflow_write = UserPtr::<u8, Out>::new(u64::MAX);
    assert_eq!(overflow_write.write(&mem, &0u8), Err(-errno::EFAULT));
    assert!(mem.ensures().is_empty());

    // Inclusive maximum address is accepted syntactically and then faults only if unmapped.
    let boundary = UserPtr::<u8, In>::new(MOCK_USER_MAX);
    assert_eq!(boundary.read(&mem), Err(-errno::EFAULT));
    assert_eq!(mem.ensures(), vec![(MOCK_USER_MAX, 1, false)]);

    mem.map_rw(0xF000);
    assert_eq!(boundary.read(&mem), Ok(0u8));
}

#[test]
fn zero_length_is_noop_and_invalid_lengths_are_rejected() {
    let mem = MockMem::new();
    let bogus = UserPtr::<u8, InOut>::new(u64::MAX);
    let mut empty_mut: [u8; 0] = [];
    assert_eq!(bogus.read_array(&mem, &mut empty_mut), Ok(()));
    assert_eq!(bogus.write_array(&mem, &[]), Ok(()));
    assert!(mem.ensures().is_empty());

    let cstr_empty_buf = UserPtr::<u8, In>::new(0x1000);
    let mut empty_buf: [u8; 0] = [];
    assert_eq!(
        cstr_empty_buf.read_cstring_bytes(&mem, &mut empty_buf),
        Err(-errno::EINVAL)
    );
    assert!(mem.ensures().is_empty());

    for page in 0..16u64 {
        mem.map_rw(page * USER_PAGE_SIZE as u64);
    }
    let max_ok = UserPtr::<u8, InOut>::new(0);
    let mut max_buf = vec![0x5Au8; MAX_USER_TRANSFER_BYTES];
    assert_eq!(max_ok.write_array(&mem, &max_buf), Ok(()));
    assert_eq!(max_ok.read_array(&mem, &mut max_buf), Ok(()));
    assert!(max_buf.iter().all(|&b| b == 0x5A));

    mem.clear_records();
    let too_big = vec![0u8; MAX_USER_TRANSFER_BYTES + 1];
    assert_eq!(max_ok.write_array(&mem, &too_big), Err(-errno::EINVAL));
    assert!(mem.ensures().is_empty());
    let mut too_big_out = vec![0u8; MAX_USER_TRANSFER_BYTES + 1];
    assert_eq!(
        max_ok.read_array(&mem, &mut too_big_out),
        Err(-errno::EINVAL)
    );
    assert!(mem.ensures().is_empty());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Zst;

unsafe impl Pod for Zst {}

#[test]
fn zero_sized_pod_operations_are_invalid() {
    let mem = MockMem::new();
    let zst = UserPtr::<Zst, InOut>::new(0x1000);
    assert_eq!(zst.read(&mem), Err(-errno::EINVAL));
    assert_eq!(zst.write(&mem, &Zst), Err(-errno::EINVAL));
    let mut one = [Zst];
    assert_eq!(zst.read_array(&mem, &mut one), Err(-errno::EINVAL));
    assert_eq!(zst.write_array(&mem, &one), Err(-errno::EINVAL));
    assert!(mem.ensures().is_empty());
}

#[test]
fn page_permission_failures_map_to_efault() {
    let mem = MockMem::new();
    mem.map_page(0x1000, true, false); // readable, not writable
    let p = UserPtr::<u32, InOut>::new(0x1000);
    assert_eq!(p.read(&mem), Ok(0));
    assert_eq!(p.write(&mem, &1), Err(-errno::EFAULT));

    mem.map_page(0x2000, false, true); // writable, not readable
    let q = UserPtr::<u32, InOut>::new(0x2000);
    assert_eq!(q.write(&mem, &7), Ok(()));
    assert_eq!(q.read(&mem), Err(-errno::EFAULT));
}

#[test]
fn cstring_basic_utf8_and_errors() {
    let mem = MockMem::new();
    mem.map_rw(0x1000);
    mem.put(0x1004, b"hello\0ignored");
    let p = UserPtr::<u8, In>::new(0x1004);
    let mut buf = [0u8; 32];
    assert_eq!(p.read_cstring(&mem, &mut buf), Ok("hello"));
    assert_eq!(p.read_cstring_bytes(&mem, &mut buf), Ok(5));
    // Buffer ending exactly after NUL is sufficient.
    let mut exact = [0u8; 6];
    assert_eq!(p.read_cstring(&mem, &mut exact), Ok("hello"));
    // Buffer one byte too short must not find NUL.
    let mut short = [0u8; 5];
    assert_eq!(
        p.read_cstring_bytes(&mem, &mut short),
        Err(-errno::ENAMETOOLONG)
    );

    // Empty C string (NUL at first byte) is valid.
    mem.put(0x1100, &[0u8]);
    let empty = UserPtr::<u8, In>::new(0x1100);
    let mut ebuf = [0u8; 4];
    assert_eq!(empty.read_cstring(&mem, &mut ebuf), Ok(""));

    // Invalid UTF-8 is rejected with EINVAL.
    mem.put(0x1200, &[0xFF, 0xFE, 0]);
    let bad = UserPtr::<u8, In>::new(0x1200);
    let mut bbuf = [0u8; 8];
    assert_eq!(bad.read_cstring(&mem, &mut bbuf), Err(-errno::EINVAL));

    // Buffer larger than MAX_CSTRING_BYTES is rejected before touching memory.
    mem.clear_records();
    let mut huge = vec![0u8; MAX_CSTRING_BYTES + 1];
    assert_eq!(p.read_cstring_bytes(&mem, &mut huge), Err(-errno::EINVAL));
    assert!(mem.ensures().is_empty());

    // Out-of-range start aborts before backend calls.
    let oor = UserPtr::<u8, In>::new(0x10000);
    let mut obuf = [0u8; 8];
    assert_eq!(oor.read_cstring_bytes(&mem, &mut obuf), Err(-errno::EFAULT));
    assert!(mem.ensures().is_empty());
}

#[test]
fn cstring_cross_page_and_no_touch_past_nul() {
    let mem = MockMem::new();
    mem.map_rw(0x1000);
    mem.map_rw(0x2000);
    let text = b"page-crossing\0";
    mem.put(0x1FFC, text);
    let p = UserPtr::<u8, In>::new(0x1FFC);
    let mut buf = [0u8; 32];
    assert_eq!(p.read_cstring(&mem, &mut buf), Ok("page-crossing"));
    let ensures = mem.ensures();
    assert_eq!(ensures[0], (0x1FFC, 4, false));
    assert_eq!(ensures[1].0, 0x2000);
    assert_eq!(ensures[1].2, false);

    // NUL at the end of page 0x1000 with page 0x2000 unmapped must still succeed.
    let mem2 = MockMem::new();
    mem2.map_rw(0x1000);
    mem2.put(0x1FFD, b"ab\0");
    let p2 = UserPtr::<u8, In>::new(0x1FFD);
    let mut buf2 = [0u8; 64];
    assert_eq!(p2.read_cstring(&mem2, &mut buf2), Ok("ab"));
    assert_eq!(mem2.ensures(), vec![(0x1FFD, 3, false)]);

    // No NUL before an unmapped next page returns EFAULT.
    let mem3 = MockMem::new();
    mem3.map_rw(0x1000);
    mem3.put(0x1FFE, b"xy");
    let p3 = UserPtr::<u8, In>::new(0x1FFE);
    let mut buf3 = [0u8; 16];
    assert_eq!(p3.read_cstring_bytes(&mem3, &mut buf3), Err(-errno::EFAULT));
    assert_eq!(
        mem3.ensures(),
        vec![(0x1FFE, 2, false), (0x2000, 14, false)]
    );
}

#[test]
fn argv_valid_cross_page_and_empty() {
    let mem = MockMem::new();
    mem.map_rw(0x1000);
    mem.map_rw(0x2000);
    mem.map_rw(0x3000);
    mem.map_rw(0x4000);
    // Pointer array starts near the page end so slot 1 crosses into page 0x2000.
    mem.put_u64(0x1FF8, 0x3000);
    mem.put_u64(0x2000, 0x4000);
    mem.put_u64(0x2008, 0);
    mem.put(0x3000, b"first\0ignored");
    mem.put(0x4000, b"second\0ignored");
    let argv = UserPtr::<u64, In>::new(0x1FF8);
    let args = argv.read_argv(&mem, ArgvLimits::DEFAULT).unwrap();
    assert_eq!(args, vec![b"first".to_vec(), b"second".to_vec()]);

    // Empty argv: NULL in first slot returns no strings without needing later pages.
    let mem_empty = MockMem::new();
    mem_empty.map_rw(0x1000);
    mem_empty.put_u64(0x1000, 0);
    let args = UserPtr::<u64, In>::new(0x1000)
        .read_argv(&mem_empty, ArgvLimits::DEFAULT)
        .unwrap();
    assert!(args.is_empty());

    // Empty argument string is distinct from terminator: pointer to a NUL byte.
    let mem_empty_arg = MockMem::new();
    mem_empty_arg.map_rw(0x1000);
    mem_empty_arg.map_rw(0x2000);
    mem_empty_arg.put_u64(0x1000, 0x2000);
    mem_empty_arg.put_u64(0x1008, 0);
    mem_empty_arg.put(0x2000, &[0u8]);
    let args = UserPtr::<u64, In>::new(0x1000)
        .read_argv(&mem_empty_arg, ArgvLimits::DEFAULT)
        .unwrap();
    assert_eq!(args, vec![Vec::<u8>::new()]);

    // Early NULL terminator near USER_VA_MAX must succeed without requiring max_args slots to fit.
    let mem_top = MockMem::new();
    mem_top.map_rw(0xF000);
    mem_top.put_u64(0xFFF8, 0);
    let args = UserPtr::<u64, In>::new(0xFFF8)
        .read_argv(&mem_top, ArgvLimits::DEFAULT)
        .unwrap();
    assert!(args.is_empty());

    // Pointer array itself crossing a page boundary.
    let mem_cross = MockMem::new();
    mem_cross.map_rw(0x1000);
    mem_cross.map_rw(0x2000);
    mem_cross.map_rw(0x3000);
    mem_cross.put_u64(0x1FF8, 0x3000);
    mem_cross.put_u64(0x2008, 0); // terminator in page 0x2000
    mem_cross.put(0x3000, b"x\0");
    let args = UserPtr::<u64, In>::new(0x1FF8)
        .read_argv(&mem_cross, ArgvLimits::DEFAULT)
        .unwrap();
    assert_eq!(args, vec![b"x".to_vec()]);
}

#[test]
fn argv_limits_and_fault_boundaries() {
    let mem = MockMem::new();
    mem.map_rw(0x1000);
    mem.map_rw(0x2000);
    mem.map_rw(0x3000);
    mem.put_u64(0x1000, 0x2000);
    mem.put_u64(0x1008, 0x3000);
    mem.put_u64(0x1010, 0);
    mem.put(0x2000, b"abc\0");
    mem.put(0x3000, b"def\0");

    let argv = UserPtr::<u64, In>::new(0x1000);

    // Invalid limits are rejected before touching memory.
    mem.clear_records();
    let bad_limits = [
        ArgvLimits {
            max_args: 0,
            ..ArgvLimits::DEFAULT
        },
        ArgvLimits {
            max_arg_len: MAX_CSTRING_BYTES,
            ..ArgvLimits::DEFAULT
        },
        ArgvLimits {
            max_total: MAX_ARGV_BYTES + 1,
            ..ArgvLimits::DEFAULT
        },
    ];
    for limits in bad_limits {
        assert_eq!(argv.read_argv(&mem, limits), Err(-errno::EINVAL));
    }
    assert!(mem.ensures().is_empty());

    // Missing NULL within max_args => EINVAL.
    let limits = ArgvLimits {
        max_args: 2,
        ..ArgvLimits::DEFAULT
    };
    assert_eq!(argv.read_argv(&mem, limits), Err(-errno::EINVAL));

    // String exceeding per-arg limit => ENAMETOOLONG (max_arg_len 2 -> buffer 3, "abc" needs 4).
    let limits = ArgvLimits {
        max_arg_len: 2,
        ..ArgvLimits::DEFAULT
    };
    assert_eq!(argv.read_argv(&mem, limits), Err(-errno::ENAMETOOLONG));

    // Total limit is checked across arguments.
    let limits = ArgvLimits {
        max_total: 5,
        ..ArgvLimits::DEFAULT
    };
    assert_eq!(argv.read_argv(&mem, limits), Err(-errno::ENAMETOOLONG));

    // Total limit exact match is accepted.
    let limits = ArgvLimits {
        max_total: 6,
        ..ArgvLimits::DEFAULT
    };
    assert_eq!(
        argv.read_argv(&mem, limits),
        Ok(vec![b"abc".to_vec(), b"def".to_vec()])
    );

    // Argument pointer above USER_VA_MAX is rejected before backend even if mapped.
    mem.map_rw(0x10000);
    mem.put(0x10000, b"q\0");
    let bad_ptr_mem = MockMem::new();
    bad_ptr_mem.map_rw(0x1000);
    bad_ptr_mem.put_u64(0x1000, 0x10000);
    bad_ptr_mem.put_u64(0x1008, 0);
    assert_eq!(
        UserPtr::<u64, In>::new(0x1000).read_argv(&bad_ptr_mem, ArgvLimits::DEFAULT),
        Err(-errno::EFAULT)
    );

    // Missing pointer array page => EFAULT.
    let missing = UserPtr::<u64, In>::new(0x5000);
    assert_eq!(
        missing.read_argv(&mem, ArgvLimits::DEFAULT),
        Err(-errno::EFAULT)
    );

    // Pointer array address overflow => EFAULT before backend.
    mem.clear_records();
    let overflow = UserPtr::<u64, In>::new(u64::MAX - 3);
    assert_eq!(
        overflow.read_argv(&mem, ArgvLimits::DEFAULT),
        Err(-errno::EFAULT)
    );
    assert!(mem.ensures().is_empty());

    // Mapped high page must still be rejected by pointer-array range validation.
    let high = UserPtr::<u64, In>::new(0x10000);
    assert_eq!(
        high.read_argv(&mem, ArgvLimits::DEFAULT),
        Err(-errno::EFAULT)
    );
    assert!(mem.ensures().is_empty());

    // Sanity: mapped page at 0x10000 was never accessed by the failing high pointer above.
    assert_eq!(mem.peek(0x10000, 2), b"q\0");
}

#[test]
fn user_ptr_helpers_and_modes() {
    let base = UserPtr::<u32, InOut>::new(0x1000);
    assert_eq!(base.addr(), 0x1000);
    let next = base.add(16).expect("no overflow");
    assert_eq!(next.addr(), 0x1010);
    let copied: UserPtr<u32, InOut> = base;
    assert_eq!(copied.addr(), 0x1000);
    assert!(base.add(u64::MAX).is_none());

    let mem = MockMem::new();
    mem.map_rw(0x1000);
    let out: UserPtr<u32, Out> = UserPtr::new(0x1000);
    assert_eq!(out.write(&mem, &0xDEAD_BEEFu32), Ok(()));
    let inp: UserPtr<u32, In> = UserPtr::new(0x1000);
    assert_eq!(inp.read(&mem), Ok(0xDEAD_BEEFu32));
    let both: UserPtr<u32, InOut> = UserPtr::new(0x1000);
    assert_eq!(both.read(&mem), Ok(0xDEAD_BEEFu32));
}

#[test]
fn ensure_helpers_preserve_access_and_overflow_rules() {
    let mem = MockMem::new();
    mem.map_rw(0x1000);
    mem.clear_records();
    assert_eq!(UserPtr::<u32, In>::new(0x1000).ensure(&mem), Ok(()));
    assert_eq!(UserPtr::<u32, Out>::new(0x1000).ensure(&mem), Ok(()));
    assert_eq!(mem.ensures(), vec![(0x1000, 4, false), (0x1000, 4, true)]);
    assert_eq!(mem.copy_counts(), (0, 0));

    mem.clear_records();
    assert_eq!(
        UserPtr::<u16, Out>::new(u64::MAX - 1).ensure(&mem),
        Err(-errno::EFAULT)
    );
    assert!(mem.ensures().is_empty());

    // Array ensure validates count * elem_size overflow and size cap.
    mem.clear_records();
    let arr = UserPtr::<u32, Out>::new(0x1000);
    assert_eq!(arr.ensure_count(&mem, 3), Ok(()));
    assert_eq!(mem.ensures(), vec![(0x1000, 12, true)]);
    mem.clear_records();
    assert_eq!(arr.ensure_count(&mem, 0), Ok(()));
    assert!(mem.ensures().is_empty());
    assert_eq!(
        arr.ensure_count(&mem, MAX_USER_TRANSFER_BYTES / 4 + 1),
        Err(-errno::EINVAL)
    );
    assert!(mem.ensures().is_empty());

    // Generated ABI structs are Pod and can be copied bytewise across a page boundary.
    use crate::userptr::UserPtr as P;
    mem.map_rw(0x2000);
    let st = crate::errno::FileStatEx {
        version: crate::errno::STATX_VERSION,
        kind: 1,
        _pad0: [0; 3],
        mode: 0o644,
        _pad1: 0,
        file_id: 7,
        size: 4096,
        blocks: 8,
        mtime: 1,
        ctime: 2,
        atime: 3,
        uid: 0,
        gid: 0,
        links: 1,
        raw_mode: 0o100644,
    };
    let p = P::<crate::errno::FileStatEx, Out>::new(0x1FF9);
    assert_eq!(p.write(&mem, &st), Ok(()));
    let q = P::<crate::errno::FileStatEx, In>::new(0x1FF9);
    assert_eq!(q.read(&mem), Ok(st));
}
