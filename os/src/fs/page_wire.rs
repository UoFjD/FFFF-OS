//! Shared PageFS v2 wire protocol (little-endian, single outstanding request).
//!
//! Shared verbatim by `os/src/fs/pagefs.rs` and `tools/pagefs/main.rs`.  v2 adds an
//! explicit protocol version/feature handshake, a durable acknowledgement sequence
//! (`ack_seq`) in every response, a FLUSH barrier, extended real metadata attributes,
//! and a shared retry/idempotency classification for reconnect after a broken link.
#![allow(dead_code)]
pub const MAGIC: &[u8; 8] = b"FFFFPG02";
pub const LEGACY_MAGIC: &[u8; 8] = b"FFFFPG01";
pub const PROTOCOL_VERSION: u32 = 2;
pub const PAGE: usize = 4096;
pub const BATCH: usize = 16;
pub const MAX: usize = BATCH * PAGE;

/// 48 B legacy prefix + version/features/max_payload/max_batch extension.
pub const HELLO_LEN: usize = 64;
/// seq, op, id/flags, arg, payload_len.
pub const REQUEST_LEN: usize = 20;
/// seq, signed status, payload_len, durable ack_seq (u64).
pub const RESPONSE_LEN: usize = 20;
/// Real ext2 metadata record attached to STAT/OPEN/LIST/WRITE/TRUNCATE replies.
pub const ATTR_LEN: usize = 48;

pub const STAT: u32 = 1;
pub const LIST: u32 = 2;
pub const OPEN: u32 = 3;
pub const MKDIR: u32 = 4;
pub const REMOVE: u32 = 5;
pub const RENAME: u32 = 6;
pub const READV: u32 = 7;
pub const WRITE: u32 = 8;
pub const TRUNCATE: u32 = 9;
pub const SYNC: u32 = 10;
pub const SPACE: u32 = 11;
pub const RELEASE: u32 = 12;
/// Explicit durability barrier (same host commit path as fsync/SYNC).
pub const FLUSH: u32 = 13;

pub const FEAT_WAL: u32 = 1 << 0;
pub const FEAT_METADATA: u32 = 1 << 1;
pub const FEAT_ACK_SEQ: u32 = 1 << 2;
pub const FEATURES: u32 = FEAT_WAL | FEAT_METADATA | FEAT_ACK_SEQ;

// Open flags are duplicated here as bit literals so this header stays dependency-free
// for the host server. They must match `crate::fs::open_flags`.
const OPEN_MUTATING_MASK: u32 = (1 << 4) | (1 << 5) | (1 << 7); // O_CREAT | O_TRUNC | O_EXCL

/// RET-1 reconnect rule: reads and absolute-position/size mutations are safe to replay
/// after an ambiguous transport failure. Namespace mutations and create/trunc/excl opens
/// are never replayed automatically.
pub fn retryable(op: u32, id_or_flags: u32) -> bool {
    match op {
        STAT | LIST | READV | SPACE | SYNC | FLUSH | WRITE | TRUNCATE => true,
        OPEN => id_or_flags & OPEN_MUTATING_MASK == 0,
        MKDIR | REMOVE | RENAME | RELEASE => false,
        _ => false,
    }
}

pub fn word(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
}

pub fn half(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(data[off..off + 2].try_into().unwrap())
}

pub fn long(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(data[off..off + 8].try_into().unwrap())
}
