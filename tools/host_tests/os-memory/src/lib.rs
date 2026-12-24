//! Host-side offline test crate for `os/src/mm/{vm,accounting,oom,cache_budget}.rs`
//! (Wave 2a W2A-MEM: memory accounting, OOM policy, dynamic cache budget, msync semantics).
//!
//! The kernel is `no_std` bare-metal; this crate supplies the minimal `bsp`/`sv39`
//! constants those modules import and includes the real kernel modules via `#[path]`.

extern crate alloc;

#[allow(dead_code)]
#[path = "../../../../os/src/errno.rs"]
pub mod errno;

#[allow(dead_code)]
pub mod bsp {
    pub const PAGE_SIZE: usize = 4096;
    pub const PAGE_SHIFT: usize = 12;
    pub const USER_VA_MAX: u64 = 0x0000_003F_FFFF_FFFF;
    pub const USER_MMAP_BASE: u64 = 0x0000_0000_6000_0000;
    pub const USER_MMAP_END: u64 = 0x0000_0030_0000_0000;
}

#[allow(dead_code)]
#[path = "../../../../os/src/mm/vm.rs"]
pub mod vm;

#[allow(dead_code)]
#[path = "../../../../os/src/mm/accounting.rs"]
pub mod accounting;

#[allow(dead_code)]
#[path = "../../../../os/src/mm/oom.rs"]
pub mod oom;

#[allow(dead_code)]
#[path = "../../../../os/src/mm/cache_budget.rs"]
pub mod cache_budget;

pub mod mm {
    pub mod sv39 {
        pub const PTE_R: u64 = 1 << 1;
        pub const PTE_W: u64 = 1 << 2;
        pub const PTE_X: u64 = 1 << 3;
        pub const PTE_U: u64 = 1 << 4;
    }

    pub use crate::accounting;
    pub use crate::cache_budget;
    pub use crate::oom;
    pub use crate::vm;
}
