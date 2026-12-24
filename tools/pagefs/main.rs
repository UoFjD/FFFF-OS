//! Single-client PageFS export. Paths are interpreted only inside ext2.
#[path = "../../os/src/errno.rs"]
mod errno;
#[path = "../../os/src/fs/page_wire.rs"]
mod wire;
use errno::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek, SeekFrom, Write},
    net::{TcpListener, TcpStream},
};
use wire::*;

#[derive(Clone, Copy)]
struct FileStat {
    file_id: u32,
    mode: u32,
    size: u64,
    mtime: u32,
    ctime: u32,
    atime: u32,
    blocks: u32,
    kind: u8,
    uid: u16,
    gid: u16,
    links: u16,
}

include!("nbd.rs");
include!("wal.rs");
include!("ext2.rs");

fn path(bytes: &[u8]) -> R<&str> {
    let p = std::str::from_utf8(bytes).map_err(|_| -EINVAL)?;
    if p.len() > 512
        || p.contains('\0')
        || (!p.is_empty()
            && p.split('/')
                .any(|s| s.is_empty() || s == "." || s == ".." || s.len() > 255))
    {
        return Err(-EINVAL);
    }
    Ok(p)
}

fn encode(out: &mut Vec<u8>, s: FileStat) {
    let start = out.len();
    out.extend(s.file_id.to_le_bytes());
    out.extend(s.mode.to_le_bytes());
    out.extend(s.size.to_le_bytes());
    out.extend(s.mtime.to_le_bytes());
    out.extend(s.ctime.to_le_bytes());
    out.extend(s.atime.to_le_bytes());
    out.extend(s.blocks.to_le_bytes());
    out.push(s.kind);
    out.extend([0u8; 3]);
    out.extend(s.uid.to_le_bytes());
    out.extend(s.gid.to_le_bytes());
    out.extend(s.links.to_le_bytes());
    out.extend([0u8; 6]);
    assert_eq!(out.len() - start, ATTR_LEN);
}

fn decode_identity(hex: &str) -> [u8; 32] {
    assert_eq!(hex.len(), 64);
    let mut id = [0u8; 32];
    for i in 0..32 {
        id[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    id
}

impl Disk {
    fn rpc(&mut self, op: u32, id: u32, arg: u32, b: &[u8]) -> R<Vec<u8>> {
        let mut out = Vec::new();
        match op {
            STAT => {
                let i = self.lookup(path(b)?)?;
                encode(&mut out, self.stat(i)?);
            }
            OPEN => {
                let p = path(b)?;
                let i = match self.lookup(p) {
                    Ok(i) => {
                        if id & 0x90 == 0x90 {
                            return Err(-EEXIST);
                        }
                        i
                    }
                    Err(e) if e == -ENOENT && id & 16 != 0 => self.create(p, arg, false)?,
                    Err(e) => return Err(e),
                };
                if self.stat(i)?.kind == 2 && id & 0x23 != 0 {
                    return Err(-EISDIR);
                }
                if id & 32 != 0 {
                    self.resize(i, 0)?;
                }
                encode(&mut out, self.stat(i)?);
            }
            LIST => {
                let i = self.lookup(path(b)?)?;
                let mut names = Vec::new();
                self.scan(i, |_, _, ino, name| {
                    if ino != 0 && name != "." && name != ".." {
                        names.push((ino, name.to_owned()));
                    }
                    false
                })?;
                check(arg as usize <= names.len())?;
                out.extend(0u32.to_le_bytes());
                for (index, (ino, name)) in names.into_iter().enumerate().skip(arg as usize) {
                    if out.len() + ATTR_LEN + 1 + name.len() > MAX {
                        out[..4].copy_from_slice(&(index as u32).to_le_bytes());
                        break;
                    }
                    encode(&mut out, self.stat(ino)?);
                    out.push(name.len() as u8);
                    out.extend(name.as_bytes());
                }
            }
            MKDIR => {
                self.create(path(b)?, arg, true)?;
            }
            REMOVE | RENAME => {
                let n = id as usize;
                check(n <= b.len() && n % 4 == 0)?;
                let held = b[..n].chunks_exact(4).map(|v| word(v, 0)).collect();
                if op == REMOVE {
                    self.remove(path(&b[n..])?, arg != 0, &held)?;
                } else {
                    let split = b[n..].iter().position(|&x| x == 0).ok_or(-EINVAL)? + n;
                    self.rename(path(&b[n..split])?, path(&b[split + 1..])?, &held)?;
                }
            }
            READV => {
                check(!b.is_empty() && b.len() % 4 == 0 && b.len() <= BATCH * 4)?;
                let st = self.stat(id)?;
                check(st.kind == 1)?;
                for index in b.chunks_exact(4) {
                    let pos = word(index, 0) as u64 * 4096;
                    check(pos < st.size)?;
                    let start = out.len();
                    out.resize(start + B, 0);
                    self.read(id, pos, &mut out[start..])?;
                }
            }
            WRITE | TRUNCATE => {
                check(id >= 11 && self.stat(id)?.kind == 1)?;
                if op == WRITE {
                    self.write(id, arg as u64, b)?;
                } else {
                    self.resize(id, arg)?;
                }
                encode(&mut out, self.stat(id)?);
            }
            RELEASE => {
                check(id >= 11)?;
                if u16at(self.node(id)?, 26) == 0 {
                    let dir = self.stat(id)?.kind == 2;
                    self.destroy(id, dir)?;
                }
            }
            SPACE => {
                let sb = &self.page(0)?[1024..];
                for o in [4, 12, 0, 16] {
                    out.extend(get(sb, o).to_le_bytes())
                }
            }
            SYNC | FLUSH => {}
            _ => return Err(-EINVAL),
        }
        Ok(out)
    }

    fn serve(&mut self, mut c: TcpStream, hello: &[u8]) -> std::io::Result<()> {
        c.set_nodelay(true)?;
        c.write_all(hello)?;
        loop {
            let mut h = [0u8; REQUEST_LEN];
            c.read_exact(&mut h)?;
            let (op, id, arg, len) = (
                word(&h, 4),
                word(&h, 8),
                word(&h, 12),
                word(&h, 16) as usize,
            );
            if len > MAX {
                return Ok(());
            }
            let mut payload = vec![0; len];
            c.read_exact(&mut payload)?;
            let response = self.txn(|d| d.rpc(op, id, arg, &payload));
            let (status, data, ack_seq) = match response {
                Ok(data) => {
                    // DEC-1: WAL data+commit -> qcow2 checkpoint+FLUSH -> WAL compact -> ACK.
                    if !self.dirty.is_empty() || op == SYNC || op == FLUSH {
                        match self.commit_dirty() {
                            Ok(seq) => (0, data, seq),
                            Err(_) => {
                                return Err(std::io::Error::other("block commit failed"));
                            }
                        }
                    } else {
                        (0, data, self.wal.last_seq())
                    }
                }
                Err(e) => (e, Vec::new(), self.wal.last_seq()),
            };
            let mut frame = Vec::with_capacity(RESPONSE_LEN + data.len());
            frame.extend(&h[..4]);
            frame.extend(status.to_le_bytes());
            frame.extend((data.len() as u32).to_le_bytes());
            frame.extend(ack_seq.to_le_bytes());
            frame.extend(data);
            c.write_all(&frame)?;
        }
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!("usage: pagefs <nbd-socket> <bind:port> <identity-hex> <wal-path>");
        std::process::exit(2);
    }
    let identity = decode_identity(&args[3]);
    let mut dev = NbdClient::connect(&args[1])?;
    let blocks =
        u32::try_from(dev.size() / 4096).map_err(|_| std::io::Error::other("bad nbd size"))?;
    let mut wal = Wal::open(&args[4], identity, blocks).expect("open WAL");
    wal.recover(&mut dev, blocks).expect("replay WAL");
    let mut d = Disk::mount(dev, wal).expect("mount ext2");
    let mut hello = MAGIC.to_vec();
    hello.extend(identity);
    hello.extend(d.blocks.to_le_bytes());
    hello.extend(d.nin.to_le_bytes());
    hello.extend(PROTOCOL_VERSION.to_le_bytes());
    hello.extend(FEATURES.to_le_bytes());
    hello.extend((MAX as u32).to_le_bytes());
    hello.extend((BATCH as u32).to_le_bytes());
    assert_eq!(hello.len(), HELLO_LEN);
    let listener = TcpListener::bind(&args[2])?;
    println!("PageFS ready");
    for s in listener.incoming() {
        if let Err(e) = d.serve(s?, &hello) {
            if e.kind() == std::io::ErrorKind::Other {
                return Err(e);
            }
        }
    }
    Ok(())
}
