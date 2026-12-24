//! Host-side test crate for `os/src/mm/vm.rs`.
//!
//! The kernel is `no_std` bare-metal; this crate supplies only the small `bsp`/`sv39`
//! constants that `vm.rs` imports and uses the real `errno.rs` and `vm.rs` via `#[path]`.

extern crate alloc;

#[allow(dead_code)]
#[path = "../../../../os/src/errno.rs"]
mod errno;

pub mod mm {
    pub mod sv39 {
        pub const PTE_R: u64 = 1 << 1;
        pub const PTE_W: u64 = 1 << 2;
        pub const PTE_X: u64 = 1 << 3;
        pub const PTE_U: u64 = 1 << 4;
    }
}

#[allow(dead_code)]
mod bsp {
    pub const PAGE_SIZE: usize = 4096;
    pub const PAGE_SHIFT: usize = 12;
    pub const USER_VA_MAX: u64 = 0x0000_003F_FFFF_FFFF;
    pub const USER_MMAP_BASE: u64 = 0x0000_0000_6000_0000;
    pub const USER_MMAP_END: u64 = 0x0000_0030_0000_0000;
}

#[allow(dead_code)]
#[path = "../../../../os/src/mm/vm.rs"]
pub mod vm;
