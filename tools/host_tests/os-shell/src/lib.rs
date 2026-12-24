//! Host-side offline tests for `os/src/shell_parse.rs`.
//!
//! The real `no_std`+`alloc` module is pulled in verbatim with `#[path]`; the
//! host test crate supplies `std`/`alloc` and exercises tokenizer, expansion,
//! AST, cwd/environment state, history and completion without touching UART,
//! VFS, syscalls or any process/network state.

extern crate alloc;

#[path = "../../../../os/src/shell_parse.rs"]
pub mod shell_parse;
