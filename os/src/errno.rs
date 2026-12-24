//! Platform-independent negative error codes shared between kernel VFS/VM/Task and native OS ABI.
//!
//! All ABI error numbers, syscall numbers, flag bits, capability bits and `#[repr(C)]` boundary
//! structures are generated from the single source `abi/ffff_abi.json` by `tools/abi_gen.py`
//! (invoked from `os/build.rs` into `OUT_DIR/ffff_abi.rs`).  The remaining kernel modules consume
//! them through `crate::errno` rather than keeping hand-written copies.

#![allow(dead_code)]

include!(concat!(env!("OUT_DIR"), "/ffff_abi.rs"));
