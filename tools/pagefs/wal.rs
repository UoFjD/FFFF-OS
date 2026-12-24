// Sidecar write-ahead/redo log (DEC-1). Included by main.rs.
//
// Layout on the host filesystem beside disk.qcow2:
//   [0..72)   header slot 0
//   [72..144) header slot 1
//   [144..)   sequential committed-transaction records
//
// A header slot has magic/version/header_size/identity/last_seq/generation/crc32.
// Slots alternate generation numbers so a torn header update never destroys the
// previous valid header. Each transaction is:
//   txn header (40 B: magic/version/seq/block_count/payload_len/crc32/header_crc)
//   payload    (block_count * (u32 block_no + 4096 B block data))
//   commit     (16 B: magic/seq/crc32)
// Data is fsynced before the commit marker is written and fsynced; then blocks are
// checkpointed to qcow2 through NBD + FLUSH and only then the WAL is compacted and
// ACKed. On mount, committed transactions are replayed (idempotent whole-block
// writes) and uncommitted/torn trailing records are discarded.

use std::fs::{File, OpenOptions};
use std::path::PathBuf;

const WAL_SLOT_SIZE: usize = 72;
const WAL_HEADER_AREA: usize = WAL_SLOT_SIZE * 2;
const WAL_VERSION: u32 = 1;
const WAL_TXN_HEADER: usize = 40;
const WAL_COMMIT_LEN: usize = 16;
const WAL_ENTRY_SIZE: usize = 4 + 4096;
const WAL_MAX_PAYLOAD: u64 = 256 * 1024 * 1024;

const fn wal_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}
static WAL_CRC_TABLE: [u32; 256] = wal_crc_table();

fn wal_crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = WAL_CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

fn wal_fault(name: &str) {
    if std::env::var("FFFF_PAGEFS_FAULT").ok().as_deref() == Some(name) {
        eprintln!("[pagefs] fault injection: {}", name);
        std::process::exit(86);
    }
}

struct Wal {
    path: PathBuf,
    file: File,
    identity: [u8; 32],
    generation: u64,
    last_seq: u64,
}

impl Wal {
    fn open(path: &str, identity: [u8; 32], _disk_blocks: u32) -> R<Self> {
        let path = PathBuf::from(path);
        let existed = path.exists();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .map_err(|_| -EIO)?;
        let len = file.metadata().map_err(|_| -EIO)?.len();
        let mut wal = Wal {
            path,
            file,
            identity,
            generation: 0,
            last_seq: 0,
        };
        if len < WAL_HEADER_AREA as u64 {
            // Fresh file or a torn initial header: no transaction can exist yet.
            wal.file.set_len(0).map_err(|_| -EIO)?;
            wal.write_slot(0, 1, 0)?;
            wal.file.set_len(WAL_HEADER_AREA as u64).map_err(|_| -EIO)?;
            wal.file.sync_all().map_err(|_| -EIO)?;
            wal.generation = 1;
            wal.last_seq = 0;
            if !existed {
                wal.sync_parent();
            }
        } else {
            let (gen, seq) = wal.pick_slot()?;
            wal.generation = gen;
            wal.last_seq = seq;
        }
        Ok(wal)
    }

    fn sync_parent(&self) {
        if let Some(dir) = self.path.parent() {
            let dir = if dir.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                dir
            };
            if let Ok(f) = File::open(dir) {
                let _ = f.sync_all();
            }
        }
    }

    fn slot_bytes(&self, generation: u64, last_seq: u64) -> [u8; WAL_SLOT_SIZE] {
        let mut slot = [0u8; WAL_SLOT_SIZE];
        slot[0..8].copy_from_slice(b"FFFFWAL1");
        slot[8..12].copy_from_slice(&WAL_VERSION.to_le_bytes());
        slot[12..16].copy_from_slice(&(WAL_SLOT_SIZE as u32).to_le_bytes());
        slot[16..48].copy_from_slice(&self.identity);
        slot[48..56].copy_from_slice(&last_seq.to_le_bytes());
        slot[56..64].copy_from_slice(&generation.to_le_bytes());
        slot[64..68].copy_from_slice(&0u32.to_le_bytes());
        let crc = wal_crc32(&slot[..68]);
        slot[68..72].copy_from_slice(&crc.to_le_bytes());
        slot
    }

    fn write_slot(&mut self, slot_index: u64, generation: u64, last_seq: u64) -> R<()> {
        let slot = self.slot_bytes(generation, last_seq);
        self.file
            .seek(SeekFrom::Start(slot_index * WAL_SLOT_SIZE as u64))
            .map_err(|_| -EIO)?;
        self.file.write_all(&slot).map_err(|_| -EIO)?;
        self.file.sync_all().map_err(|_| -EIO)?;
        Ok(())
    }

    fn parse_slot(&self, raw: &[u8; WAL_SLOT_SIZE]) -> R<Option<(u64, u64)>> {
        if raw[0..8] != *b"FFFFWAL1" {
            return Ok(None);
        }
        if wal_crc32(&raw[..68]) != u32::from_le_bytes(raw[68..72].try_into().unwrap()) {
            return Ok(None);
        }
        let version = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let size = u32::from_le_bytes(raw[12..16].try_into().unwrap());
        if version != WAL_VERSION || size as usize != WAL_SLOT_SIZE {
            return Ok(None);
        }
        if raw[16..48] != self.identity {
            return Err(-ESTALE);
        }
        let last_seq = u64::from_le_bytes(raw[48..56].try_into().unwrap());
        let generation = u64::from_le_bytes(raw[56..64].try_into().unwrap());
        Ok(Some((generation, last_seq)))
    }

    fn pick_slot(&mut self) -> R<(u64, u64)> {
        let mut best: Option<(u64, u64)> = None;
        for idx in 0..2u64 {
            let mut raw = [0u8; WAL_SLOT_SIZE];
            self.file
                .seek(SeekFrom::Start(idx * WAL_SLOT_SIZE as u64))
                .map_err(|_| -EIO)?;
            if self.file.read_exact(&mut raw).is_err() {
                continue;
            }
            if let Some((gen, seq)) = self.parse_slot(&raw)? {
                if best.map_or(true, |(g, _)| gen > g) {
                    best = Some((gen, seq));
                }
            }
        }
        best.ok_or(-EIO)
    }

    /// Replay committed transactions, discard uncommitted/torn tail, and compact.
    fn recover(&mut self, dev: &mut NbdClient, blocks: u32) -> R<()> {
        let len = self.file.metadata().map_err(|_| -EIO)?.len();
        self.file
            .seek(SeekFrom::Start(WAL_HEADER_AREA as u64))
            .map_err(|_| -EIO)?;
        let mut pos = WAL_HEADER_AREA as u64;
        let mut max_seq = self.last_seq;
        let mut applied = false;
        loop {
            if pos + (WAL_TXN_HEADER + WAL_COMMIT_LEN) as u64 > len {
                break;
            }
            let mut h = [0u8; WAL_TXN_HEADER];
            if self.file.read_exact(&mut h).is_err() {
                break;
            }
            if &h[0..4] != b"WTXN" {
                break;
            }
            let version = u32::from_le_bytes(h[4..8].try_into().unwrap());
            let seq = u64::from_le_bytes(h[8..16].try_into().unwrap());
            let block_count = u32::from_le_bytes(h[16..20].try_into().unwrap());
            let reserved = u32::from_le_bytes(h[20..24].try_into().unwrap());
            let payload_len = u64::from_le_bytes(h[24..32].try_into().unwrap());
            let payload_crc = u32::from_le_bytes(h[32..36].try_into().unwrap());
            let header_crc = u32::from_le_bytes(h[36..40].try_into().unwrap());
            if version != WAL_VERSION
                || reserved != 0
                || wal_crc32(&h[..36]) != header_crc
                || payload_len > WAL_MAX_PAYLOAD
                || payload_len != block_count as u64 * WAL_ENTRY_SIZE as u64
                || payload_len % WAL_ENTRY_SIZE as u64 != 0
            {
                break;
            }
            let next = pos + WAL_TXN_HEADER as u64 + payload_len + WAL_COMMIT_LEN as u64;
            if next > len {
                break;
            }
            let mut payload = vec![0u8; payload_len as usize];
            if self.file.read_exact(&mut payload).is_err() {
                break;
            }
            if wal_crc32(&payload) != payload_crc {
                break;
            }
            let mut c = [0u8; WAL_COMMIT_LEN];
            if self.file.read_exact(&mut c).is_err() {
                break;
            }
            if &c[0..4] != b"WCMT"
                || u64::from_le_bytes(c[4..12].try_into().unwrap()) != seq
                || wal_crc32(&c[..12]) != u32::from_le_bytes(c[12..16].try_into().unwrap())
            {
                break;
            }
            // Fully committed: apply every block record (whole-block writes are idempotent).
            for entry in payload.chunks_exact(WAL_ENTRY_SIZE) {
                let block = u32::from_le_bytes(entry[0..4].try_into().unwrap());
                if block >= blocks {
                    return Err(-EIO);
                }
                dev.write_at(block as u64 * 4096, &entry[4..])?;
                applied = true;
            }
            if seq > max_seq {
                max_seq = seq;
            }
            pos = next;
        }
        if applied {
            dev.flush()?;
        }
        // Always compact: committed data is now in qcow2 (FLUSHed), uncommitted tail dropped.
        self.reset(max_seq)
    }

    fn reset(&mut self, last_seq: u64) -> R<()> {
        let generation = self.generation + 1;
        let slot_index = (generation + 1) % 2;
        self.write_slot(slot_index, generation, last_seq)?;
        self.file
            .set_len(WAL_HEADER_AREA as u64)
            .map_err(|_| -EIO)?;
        self.file.sync_all().map_err(|_| -EIO)?;
        self.generation = generation;
        self.last_seq = last_seq;
        Ok(())
    }

    fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Append transaction data (without commit marker). Returns the tentative sequence.
    fn begin(&mut self, entries: &[(u32, Vec<u8>)]) -> R<u64> {
        let seq = self.last_seq + 1;
        let payload_len = entries.len() as u64 * WAL_ENTRY_SIZE as u64;
        if payload_len > WAL_MAX_PAYLOAD {
            return Err(-EINVAL);
        }
        let mut payload = Vec::with_capacity(payload_len as usize);
        for (block, data) in entries {
            if data.len() != 4096 {
                return Err(-EINVAL);
            }
            payload.extend(block.to_le_bytes());
            payload.extend_from_slice(data);
        }
        let mut h = [0u8; WAL_TXN_HEADER];
        h[0..4].copy_from_slice(b"WTXN");
        h[4..8].copy_from_slice(&WAL_VERSION.to_le_bytes());
        h[8..16].copy_from_slice(&seq.to_le_bytes());
        h[16..20].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        h[20..24].copy_from_slice(&0u32.to_le_bytes());
        h[24..32].copy_from_slice(&payload_len.to_le_bytes());
        let payload_crc = wal_crc32(&payload);
        h[32..36].copy_from_slice(&payload_crc.to_le_bytes());
        let header_crc = wal_crc32(&h[..36]);
        h[36..40].copy_from_slice(&header_crc.to_le_bytes());
        self.file.seek(SeekFrom::End(0)).map_err(|_| -EIO)?;
        self.file.write_all(&h).map_err(|_| -EIO)?;
        self.file.write_all(&payload).map_err(|_| -EIO)?;
        self.file.sync_all().map_err(|_| -EIO)?;
        Ok(seq)
    }

    /// Write and fsync the commit marker for `seq`.
    fn commit_marker(&mut self, seq: u64) -> R<()> {
        let mut c = [0u8; WAL_COMMIT_LEN];
        c[0..4].copy_from_slice(b"WCMT");
        c[4..12].copy_from_slice(&seq.to_le_bytes());
        let crc = wal_crc32(&c[..12]);
        c[12..16].copy_from_slice(&crc.to_le_bytes());
        self.file.seek(SeekFrom::End(0)).map_err(|_| -EIO)?;
        self.file.write_all(&c).map_err(|_| -EIO)?;
        self.file.sync_all().map_err(|_| -EIO)?;
        Ok(())
    }

    /// Compact the WAL after qcow2 checkpoint FLUSH and advance the durable sequence.
    fn finish(&mut self, seq: u64) -> R<()> {
        self.reset(seq)
    }

    fn sync_host(&mut self) -> R<()> {
        self.file.sync_all().map_err(|_| -EIO)
    }
}
