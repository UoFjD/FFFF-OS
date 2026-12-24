//! Host-side test harness for `os/src/userptr.rs` (no_std kernel module compiled for host tests).
//!
//! This crate provides mock `crate::bsp` / `crate::task` stubs only so the kernel-oriented
//! `userptr.rs` module (including its `ProcessRef` adapter) type-checks on the host. All real
//! behavioral tests use the `MockMem` backend in `tests.rs`.

#![allow(dead_code)]

extern crate alloc;

#[path = "../../../../os/src/errno.rs"]
mod errno;

mod bsp {
    pub const USER_VA_MAX: u64 = 0x0000_003F_FFFF_FFFF;
}

mod task {
    pub struct Space;

    impl Space {
        pub fn copy_from_user(&self, _va: u64, _dst: &mut [u8]) -> Result<(), i32> {
            Ok(())
        }

        pub fn copy_to_user(&self, _va: u64, _src: &[u8]) -> Result<(), i32> {
            Ok(())
        }
    }

    pub struct Guard {
        pub space: Space,
    }

    pub struct ProcessRef;

    impl ProcessRef {
        pub fn lock(&self) -> Guard {
            Guard { space: Space }
        }
    }

    pub fn ensure_user_range(
        _proc: &ProcessRef,
        _va: u64,
        _len: usize,
        _write: bool,
    ) -> Result<(), i32> {
        Ok(())
    }
}

#[path = "../../../../os/src/userptr.rs"]
mod userptr;

#[cfg(test)]
mod tests;
