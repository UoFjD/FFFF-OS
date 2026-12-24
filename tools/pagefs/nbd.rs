// Local-only fixed-newstyle NBD backend. qemu-nbd owns the qcow2 image.
use std::os::unix::net::UnixStream;
struct NbdClient {
    socket: UnixStream,
    size: u64,
    seq: u64,
}
impl NbdClient {
    fn connect(path: &str) -> std::io::Result<Self> {
        let mut socket = UnixStream::connect(path)?;
        let mut hello = [0; 18];
        socket.read_exact(&mut hello)?;
        assert_eq!(&hello[..16], b"NBDMAGICIHAVEOPT");
        assert_eq!(hello[17] & 3, 3);
        socket.write_all(&3u32.to_be_bytes())?;
        socket.write_all(b"IHAVEOPT")?;
        socket.write_all(&1u32.to_be_bytes())?;
        socket.write_all(&0u32.to_be_bytes())?;
        let mut export = [0; 10];
        socket.read_exact(&mut export)?;
        assert_eq!(export[9] & 7, 5);
        Ok(Self {
            socket,
            size: u64::from_be_bytes(export[..8].try_into().unwrap()),
            seq: 0,
        })
    }
    fn size(&self) -> u64 {
        self.size
    }
    fn request(&mut self, cmd: u16, offset: u64, len: usize, src: &[u8], dst: &mut [u8]) -> R<()> {
        self.seq += 1;
        let mut h = [0u8; 28];
        h[..4].copy_from_slice(&0x25609513u32.to_be_bytes());
        h[6..8].copy_from_slice(&cmd.to_be_bytes());
        h[8..16].copy_from_slice(&self.seq.to_be_bytes());
        h[16..24].copy_from_slice(&offset.to_be_bytes());
        h[24..].copy_from_slice(&(len as u32).to_be_bytes());
        let mut rep = [0u8; 16];
        self.socket
            .write_all(&h)
            .and_then(|_| self.socket.write_all(src))
            .and_then(|_| self.socket.read_exact(&mut rep))
            .map_err(|_| -EIO)?;
        check(
            rep[..4] == 0x67446698u32.to_be_bytes() && rep[4..8] == [0; 4] && rep[8..] == h[8..16],
        )?;
        self.socket.read_exact(dst).map_err(|_| -EIO)
    }
    fn read_at(&mut self, o: u64, b: &mut [u8]) -> R<()> {
        self.request(0, o, b.len(), &[], b)
    }
    fn write_at(&mut self, o: u64, b: &[u8]) -> R<()> {
        self.request(1, o, b.len(), b, &mut [])
    }
    fn flush(&mut self) -> R<()> {
        self.request(3, 0, 0, &[], &mut [])
    }
}
