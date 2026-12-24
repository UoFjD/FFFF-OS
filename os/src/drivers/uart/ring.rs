//! Fixed-capacity byte ring with explicit overwrite-oldest semantics.
//!
//! Used by the UART driver for both RX and TX queues.  All operations are
//! O(1), allocation-free and non-blocking.  When the ring is full, a push
//! discards the **oldest** queued byte and records the overwrite; callers can
//! observe the cumulative count via [`Self::overwritten`].  This is the
//! documented UART policy: output/IRQ/panic paths never back-pressure, never
//! poll-wait on hardware, and never silently drop without accounting.

/// Fixed-capacity byte ring (`N` must be >= 1).
#[derive(Clone, Copy, Debug)]
pub struct OverwriteRing<const N: usize> {
    buf: [u8; N],
    head: usize,
    tail: usize,
    len: usize,
    overwritten: u64,
    pushed: u64,
    popped: u64,
}

impl<const N: usize> OverwriteRing<N> {
    pub const fn new() -> Self {
        Self {
            buf: [0u8; N],
            head: 0,
            tail: 0,
            len: 0,
            overwritten: 0,
            pushed: 0,
            popped: 0,
        }
    }

    pub const fn capacity(&self) -> usize {
        N
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn is_full(&self) -> bool {
        self.len == N
    }

    pub const fn overwritten(&self) -> u64 {
        self.overwritten
    }

    pub const fn pushed(&self) -> u64 {
        self.pushed
    }

    pub const fn popped(&self) -> u64 {
        self.popped
    }

    pub fn clear(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.len = 0;
    }

    /// Push one byte.  If full, overwrite the oldest byte (advance `tail`) and
    /// increment the overwrite counter.  Returns `true` when an old byte was
    /// discarded to make room.  Never blocks.
    pub fn push(&mut self, byte: u8) -> bool {
        let mut overwrote = false;
        if self.len == N {
            self.tail = (self.tail + 1) % N;
            self.len -= 1;
            self.overwritten = self.overwritten.wrapping_add(1);
            overwrote = true;
        }
        self.buf[self.head] = byte;
        self.head = (self.head + 1) % N;
        self.len += 1;
        self.pushed = self.pushed.wrapping_add(1);
        overwrote
    }

    /// Push a byte slice, returning the number of bytes overwritten by this
    /// slice.  O(slice length), never blocks.
    pub fn push_slice(&mut self, bytes: &[u8]) -> u64 {
        let before = self.overwritten;
        for &b in bytes {
            self.push(b);
        }
        self.overwritten - before
    }

    /// Pop the oldest byte if present.
    pub fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        let b = self.buf[self.tail];
        self.tail = (self.tail + 1) % N;
        self.len -= 1;
        self.popped = self.popped.wrapping_add(1);
        Some(b)
    }

    /// Peek the oldest byte without consuming it.
    pub fn peek(&self) -> Option<u8> {
        if self.len == 0 {
            None
        } else {
            Some(self.buf[self.tail])
        }
    }
}

impl<const N: usize> Default for OverwriteRing<N> {
    fn default() -> Self {
        Self::new()
    }
}
