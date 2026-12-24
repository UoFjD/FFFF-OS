//! Typed, bounds-checked user pointers and user memory adapters.
//!
//! Syscall code must not dereference raw user addresses directly. `UserPtr<T, Access>` carries a
//! user virtual address plus a compile-time access mode (`In`, `Out`, `InOut`) and performs
//! overflow/range validation before delegating to [`UserMemory`], whose kernel implementation is
//! implemented below on top of `task::ensure_user_range` and `Sv39::copy_*_user`.
//!
//! All syscall user-memory accesses go through this module: paths/strings/argv/structs/arrays and
//! bulk read/write buffers are validated for overflow, user-range bounds and cross-page faults
//! before copying. The kernel adapter is only compiled in the kernel crate; host tests provide a
//! mock `UserMemory` implementation.

#![allow(dead_code)]

use alloc::vec;
use alloc::vec::Vec;
use core::marker::PhantomData;
use core::mem::{self, MaybeUninit};
use core::slice;

use crate::errno;

/// User page size used to split C strings at page boundaries (matches Sv39/BSP 4 KiB pages).
pub const USER_PAGE_SIZE: usize = 4096;

/// Upper bound for a single `UserPtr` bulk transfer (`read`/`write`/`read_array`/`write_array`).
/// Mirrors the 64 KiB cap used by the current syscall copy paths.
pub const MAX_USER_TRANSFER_BYTES: usize = 64 * 1024;

/// Upper bound for one C string including its trailing NUL. Mirrors the 4 KiB scan cap in the
/// native user runtime and the 512-byte path convention when callers pass a smaller buffer.
pub const MAX_CSTRING_BYTES: usize = 4096;

/// Default/maximum number of arguments accepted by `read_argv`.
pub const MAX_ARGV_ARGS: usize = 64;

/// Default/maximum total payload bytes (excluding each string's NUL) accepted by `read_argv`.
pub const MAX_ARGV_BYTES: usize = 64 * 1024;

/// Backend that validates user ranges and copies bytes across the user/kernel boundary.
///
/// Implementations must be safe to call with interrupts enabled (the kernel implementation uses
/// the existing demand-paging path without holding the process lock across page faults).
pub trait UserMemory {
    /// Highest valid canonical user virtual address (inclusive), e.g. Sv39 `USER_VA_MAX`.
    const USER_VA_MAX: u64;

    /// Ensure every page covering `[va, va + len)` is present; `write` requests write intent.
    fn ensure_user_range(&self, va: u64, len: usize, write: bool) -> Result<(), i32>;

    /// Copy `dst.len()` bytes from user `va` into `dst`.
    fn copy_from_user(&self, va: u64, dst: &mut [u8]) -> Result<(), i32>;

    /// Copy `src` bytes into user `va`.
    fn copy_to_user(&self, va: u64, src: &[u8]) -> Result<(), i32>;
}

impl<M: UserMemory + ?Sized> UserMemory for &M {
    const USER_VA_MAX: u64 = <M as UserMemory>::USER_VA_MAX;

    fn ensure_user_range(&self, va: u64, len: usize, write: bool) -> Result<(), i32> {
        (*self).ensure_user_range(va, len, write)
    }

    fn copy_from_user(&self, va: u64, dst: &mut [u8]) -> Result<(), i32> {
        (*self).copy_from_user(va, dst)
    }

    fn copy_to_user(&self, va: u64, src: &[u8]) -> Result<(), i32> {
        (*self).copy_to_user(va, src)
    }
}

/// Validate `[va, va + len)` against overflow and the inclusive canonical user address limit.
///
/// A zero length is a no-op and does not require `va` to be valid (matching the existing
/// `ensure_user_range` semantics). Failures return `-EFAULT`.
pub fn validate_user_range(va: u64, len: usize, user_va_max: u64) -> Result<(), i32> {
    if len == 0 {
        return Ok(());
    }
    let len_u64 = u64::try_from(len).map_err(|_| -errno::EFAULT)?;
    let end = va.checked_add(len_u64).ok_or(-errno::EFAULT)?;
    if end - 1 > user_va_max {
        return Err(-errno::EFAULT);
    }
    Ok(())
}

/// Marker trait for plain-old-data values that may be copied bytewise to/from user memory.
///
/// # Safety
/// Implementers must be `Copy` with every bit pattern valid for all fields, no interior
/// mutability/niches, and no implicit uninitialized padding bytes (use explicit pad fields as
/// ABI structs do). Primitive integers/floats and arrays of `Pod` satisfy this contract.
pub unsafe trait Pod: Copy {}

unsafe impl Pod for u8 {}
unsafe impl Pod for u16 {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}
unsafe impl Pod for u128 {}
unsafe impl Pod for i8 {}
unsafe impl Pod for i16 {}
unsafe impl Pod for i32 {}
unsafe impl Pod for i64 {}
unsafe impl Pod for i128 {}
unsafe impl Pod for usize {}
unsafe impl Pod for isize {}
unsafe impl Pod for f32 {}
unsafe impl Pod for f64 {}
unsafe impl<T: Pod, const N: usize> Pod for [T; N] {}

// Generated ABI boundary structures (`abi/ffff_abi.json`): `#[repr(C)]` PODs with explicit
// padding fields, so bytewise user copies are valid without alignment assumptions.
macro_rules! impl_abi_pod {
    ($($ty:ty),* $(,)?) => {
        $(unsafe impl Pod for $ty {})*
    };
}
impl_abi_pod!(
    crate::errno::VmMapFileReq,
    crate::errno::VmStatsAbi,
    crate::errno::StatVfsAbi,
    crate::errno::ClockInfoAbi,
    crate::errno::UdpPeerAbi,
    crate::errno::DirEntryAbi,
    crate::errno::FileStat,
    crate::errno::FileStatEx,
    crate::errno::PollFdAbi,
    crate::errno::PipeFdsAbi,
    crate::errno::SpawnStrRefAbi,
    crate::errno::SpawnFdActionAbi,
    crate::errno::SpawnSpecAbi,
    crate::errno::SigActionAbi,
    crate::errno::SignalFrameAbi,
);

/// Sealed access-mode base trait.
mod sealed {
    pub trait Sealed {}
}

/// Access-mode marker: read-only user input (`In`), write-only output (`Out`), or both (`InOut`).
pub trait Access: sealed::Sealed {
    /// True when this pointer may read from user memory.
    const CAN_READ: bool;
    /// True when this pointer may write to user memory.
    const CAN_WRITE: bool;
}

/// Read-only access marker.
pub struct In;
/// Write-only access marker.
pub struct Out;
/// Read/write access marker.
pub struct InOut;

impl sealed::Sealed for In {}
impl sealed::Sealed for Out {}
impl sealed::Sealed for InOut {}

impl Access for In {
    const CAN_READ: bool = true;
    const CAN_WRITE: bool = false;
}
impl Access for Out {
    const CAN_READ: bool = false;
    const CAN_WRITE: bool = true;
}
impl Access for InOut {
    const CAN_READ: bool = true;
    const CAN_WRITE: bool = true;
}

/// Sealed marker for access modes that can read from user memory.
pub trait ReadAccess: Access {}
/// Sealed marker for access modes that can write to user memory.
pub trait WriteAccess: Access {}

impl ReadAccess for In {}
impl ReadAccess for InOut {}
impl WriteAccess for Out {}
impl WriteAccess for InOut {}

/// Typed user virtual address with a compile-time access mode.
///
/// `addr` is an unvalidated raw user VA. Validation happens on each operation because a user
/// mapping may change between operations. `T` determines the element type for `read`/`write`/
/// `*_array`; C strings use `UserPtr<u8, _>` and argv arrays use `UserPtr<u64, _>`.
pub struct UserPtr<T, A: Access = In> {
    addr: u64,
    _marker: PhantomData<fn(T) -> A>,
}

impl<T, A: Access> Copy for UserPtr<T, A> {}

impl<T, A: Access> Clone for UserPtr<T, A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, A: Access> UserPtr<T, A> {
    /// Wrap a raw user virtual address without accessing it.
    pub const fn new(addr: u64) -> Self {
        Self {
            addr,
            _marker: PhantomData,
        }
    }

    /// Raw user virtual address.
    pub const fn addr(self) -> u64 {
        self.addr
    }

    /// Return a pointer at `self.addr + offset`, or `None` on address overflow.
    pub fn add(self, offset: u64) -> Option<Self> {
        self.addr.checked_add(offset).map(Self::new)
    }

    /// Validate and pre-fault one `T` at this address (write intent follows the access mode).
    pub fn ensure<M: UserMemory + ?Sized>(&self, mem: &M) -> Result<(), i32> {
        let size = mem::size_of::<T>();
        if size == 0 || size > MAX_USER_TRANSFER_BYTES {
            return Err(-errno::EINVAL);
        }
        validate_user_range(self.addr, size, M::USER_VA_MAX)?;
        mem.ensure_user_range(self.addr, size, A::CAN_WRITE)
    }

    /// Validate and pre-fault `count` contiguous `T` values at this address.
    pub fn ensure_count<M: UserMemory + ?Sized>(&self, mem: &M, count: usize) -> Result<(), i32> {
        let bytes = checked_transfer_bytes::<T>(count)?;
        if bytes == 0 {
            return Ok(());
        }
        validate_user_range(self.addr, bytes, M::USER_VA_MAX)?;
        mem.ensure_user_range(self.addr, bytes, A::CAN_WRITE)
    }

    fn read_bytes_into<M: UserMemory + ?Sized>(&self, mem: &M, dst: &mut [u8]) -> Result<(), i32> {
        let len = dst.len();
        if len == 0 {
            return Ok(());
        }
        if len > MAX_USER_TRANSFER_BYTES {
            return Err(-errno::EINVAL);
        }
        validate_user_range(self.addr, len, M::USER_VA_MAX)?;
        mem.ensure_user_range(self.addr, len, false)?;
        mem.copy_from_user(self.addr, dst)
    }

    fn write_bytes_from<M: UserMemory + ?Sized>(&self, mem: &M, src: &[u8]) -> Result<(), i32> {
        let len = src.len();
        if len == 0 {
            return Ok(());
        }
        if len > MAX_USER_TRANSFER_BYTES {
            return Err(-errno::EINVAL);
        }
        validate_user_range(self.addr, len, M::USER_VA_MAX)?;
        mem.ensure_user_range(self.addr, len, true)?;
        mem.copy_to_user(self.addr, src)
    }
}

fn checked_transfer_bytes<T>(count: usize) -> Result<usize, i32> {
    let elem_size = mem::size_of::<T>();
    if elem_size == 0 {
        return if count == 0 {
            Ok(0)
        } else {
            Err(-errno::EINVAL)
        };
    }
    let bytes = count.checked_mul(elem_size).ok_or(-errno::EINVAL)?;
    if bytes > MAX_USER_TRANSFER_BYTES {
        return Err(-errno::EINVAL);
    }
    Ok(bytes)
}

impl<T: Pod, A: ReadAccess> UserPtr<T, A> {
    /// Read one `T` from user memory (bytewise; no alignment assumption).
    pub fn read<M: UserMemory + ?Sized>(&self, mem: &M) -> Result<T, i32> {
        let size = mem::size_of::<T>();
        if size == 0 {
            return Err(-errno::EINVAL);
        }
        let mut value = MaybeUninit::<T>::uninit();
        let dst = unsafe { slice::from_raw_parts_mut(value.as_mut_ptr() as *mut u8, size) };
        self.read_bytes_into(mem, dst)?;
        // SAFETY: `T: Pod` guarantees all bytes were initialized by `read_bytes_into` and every
        // bit pattern is valid for `T`.
        Ok(unsafe { value.assume_init() })
    }

    /// Read `out.len()` contiguous `T` values from user memory.
    pub fn read_array<M: UserMemory + ?Sized>(&self, mem: &M, out: &mut [T]) -> Result<(), i32> {
        let bytes = checked_transfer_bytes::<T>(out.len())?;
        if bytes == 0 {
            return Ok(());
        }
        // SAFETY: `out` is a valid mutable slice of `T: Pod`; reinterpreting initialized/storage
        // bytes as `u8` for the copy is valid and the slice length is exactly `bytes`.
        let raw = unsafe { slice::from_raw_parts_mut(out.as_mut_ptr() as *mut u8, bytes) };
        self.read_bytes_into(mem, raw)
    }
}

impl<T: Pod, A: WriteAccess> UserPtr<T, A> {
    /// Write one `T` to user memory (bytewise; no alignment assumption).
    pub fn write<M: UserMemory + ?Sized>(&self, mem: &M, value: &T) -> Result<(), i32> {
        let size = mem::size_of::<T>();
        if size == 0 {
            return Err(-errno::EINVAL);
        }
        // SAFETY: `value` is a valid `T: Pod`; no implicit padding bytes per `Pod` contract.
        let src = unsafe { slice::from_raw_parts(value as *const T as *const u8, size) };
        self.write_bytes_from(mem, src)
    }

    /// Write `values.len()` contiguous `T` values to user memory.
    pub fn write_array<M: UserMemory + ?Sized>(&self, mem: &M, values: &[T]) -> Result<(), i32> {
        let bytes = checked_transfer_bytes::<T>(values.len())?;
        if bytes == 0 {
            return Ok(());
        }
        // SAFETY: `values` is a valid slice of `T: Pod`; no implicit padding bytes.
        let raw = unsafe { slice::from_raw_parts(values.as_ptr() as *const u8, bytes) };
        self.write_bytes_from(mem, raw)
    }
}

impl<A: ReadAccess> UserPtr<u8, A> {
    /// Read a NUL-terminated byte string into `buf`, returning the number of bytes before NUL.
    ///
    /// Stops as soon as NUL is found (so unmapped pages beyond the string are not touched),
    /// copies at most one page at a time to make cross-page strings explicit, and returns:
    /// - `-EINVAL` if `buf` is empty or exceeds [`MAX_CSTRING_BYTES`];
    /// - `-EFAULT` if the address range overflows, leaves user space, or faults;
    /// - `-ENAMETOOLONG` if no NUL appears within `buf`.
    pub fn read_cstring_bytes<M: UserMemory + ?Sized>(
        &self,
        mem: &M,
        buf: &mut [u8],
    ) -> Result<usize, i32> {
        if buf.is_empty() || buf.len() > MAX_CSTRING_BYTES {
            return Err(-errno::EINVAL);
        }
        let mut off = 0usize;
        while off < buf.len() {
            let va = self
                .addr
                .checked_add(u64::try_from(off).map_err(|_| -errno::EFAULT)?)
                .ok_or(-errno::EFAULT)?;
            let page_off = (va as usize) & (USER_PAGE_SIZE - 1);
            let chunk = (USER_PAGE_SIZE - page_off).min(buf.len() - off);
            validate_user_range(va, chunk, M::USER_VA_MAX)?;
            mem.ensure_user_range(va, chunk, false)?;
            mem.copy_from_user(va, &mut buf[off..off + chunk])?;
            if let Some(pos) = buf[off..off + chunk].iter().position(|&b| b == 0) {
                return Ok(off + pos);
            }
            off += chunk;
        }
        Err(-errno::ENAMETOOLONG)
    }

    /// Read a UTF-8 NUL-terminated string into `buf`, returning a borrowed `&str`.
    /// Invalid UTF-8 maps to `-EINVAL`.
    pub fn read_cstring<'a, M: UserMemory + ?Sized>(
        &self,
        mem: &M,
        buf: &'a mut [u8],
    ) -> Result<&'a str, i32> {
        let len = self.read_cstring_bytes(mem, buf)?;
        core::str::from_utf8(&buf[..len]).map_err(|_| -errno::EINVAL)
    }
}

/// Bounds for [`UserPtr::read_argv`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArgvLimits {
    /// Maximum number of pointer slots inspected, including the terminating NULL slot.
    pub max_args: usize,
    /// Maximum argument payload length in bytes, excluding the trailing NUL.
    pub max_arg_len: usize,
    /// Maximum sum of all argument payload lengths, excluding trailing NULs.
    pub max_total: usize,
}

impl ArgvLimits {
    /// Default limits: 64 args, up to 4095 bytes each, up to 64 KiB total.
    pub const DEFAULT: Self = Self {
        max_args: MAX_ARGV_ARGS,
        max_arg_len: MAX_CSTRING_BYTES - 1,
        max_total: MAX_ARGV_BYTES,
    };

    fn validate(&self) -> Result<(), i32> {
        if self.max_args == 0
            || self.max_args > MAX_ARGV_ARGS
            || self.max_arg_len >= MAX_CSTRING_BYTES
            || self.max_total > MAX_ARGV_BYTES
        {
            return Err(-errno::EINVAL);
        }
        Ok(())
    }
}

impl<A: ReadAccess> UserPtr<u64, A> {
    /// Read a NULL-terminated user pointer array (`u64` slots) and each pointed-to C string.
    ///
    /// Strings are returned as raw byte vectors without the trailing NUL. The pointer array is
    /// read incrementally, so mappings beyond the first NULL terminator are not required.
    /// Errors:
    /// - `-EINVAL` for invalid `limits` or if no NULL terminator is found within `max_args`;
    /// - `-EFAULT` for pointer-array/string faults, overflow, or out-of-range addresses;
    /// - `-ENAMETOOLONG` for an unterminated/oversized argument or exceeding `max_total`.
    pub fn read_argv<M: UserMemory + ?Sized>(
        &self,
        mem: &M,
        limits: ArgvLimits,
    ) -> Result<Vec<Vec<u8>>, i32> {
        limits.validate()?;
        // Read the pointer array incrementally; only inspect slots up to the first NULL. In
        // particular, do not require the full `max_args` slot range to be mapped or even inside
        // user space when an early terminator is present.

        let mut args = Vec::new();
        let mut total = 0usize;
        let mut scratch = vec![0u8; limits.max_arg_len + 1];
        for index in 0..limits.max_args {
            let slot_off = index
                .checked_mul(mem::size_of::<u64>())
                .ok_or(-errno::EFAULT)?;
            let slot_va = self
                .addr
                .checked_add(u64::try_from(slot_off).map_err(|_| -errno::EFAULT)?)
                .ok_or(-errno::EFAULT)?;
            let ptr = UserPtr::<u64, In>::new(slot_va).read(mem)?;
            if ptr == 0 {
                return Ok(args);
            }
            let len = UserPtr::<u8, In>::new(ptr).read_cstring_bytes(mem, &mut scratch)?;
            total = total.checked_add(len).ok_or(-errno::ENAMETOOLONG)?;
            if total > limits.max_total {
                return Err(-errno::ENAMETOOLONG);
            }
            args.push(scratch[..len].to_vec());
        }
        Err(-errno::EINVAL)
    }
}

/// Kernel adapter: `ProcessRef` implements `UserMemory` using the existing demand-paging and
/// Sv39 copy helpers. Host tests compile a mock `crate::task` module instead of this kernel type,
/// so no cfg switch is needed.
impl UserMemory for crate::task::ProcessRef {
    const USER_VA_MAX: u64 = crate::bsp::USER_VA_MAX;

    fn ensure_user_range(&self, va: u64, len: usize, write: bool) -> Result<(), i32> {
        crate::task::ensure_user_range(self, va, len, write)
    }

    fn copy_from_user(&self, va: u64, dst: &mut [u8]) -> Result<(), i32> {
        self.lock().space.copy_from_user(va, dst)
    }

    fn copy_to_user(&self, va: u64, src: &[u8]) -> Result<(), i32> {
        self.lock().space.copy_to_user(va, src)
    }
}
