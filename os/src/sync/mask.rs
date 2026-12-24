//! Waitable event bits.
//!
//! `EventMask` is a small bitmask describing the conditions a waiter is
//! interested in (or the subset that actually became ready).  Event bits are
//! deliberately object-agnostic: pipes, UDP sockets, UART/console, PageFS
//! requests and processes all share the same vocabulary.

use core::fmt;
use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

/// Bitmask of waitable events.
///
/// Conditions are level-triggered and sticky in [`EventState`](super::EventState):
/// an owner sets/notifies bits when a condition becomes true and clears them
/// when it is no longer true.  Waiters observe the intersection of the current
/// bits and their requested mask.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct EventMask(u32);

impl EventMask {
    /// No events.
    pub const NONE: Self = Self(0);
    /// Data can be read (pipe/socket/UART/PageFS reply).
    pub const READABLE: Self = Self(1 << 0);
    /// Data can be written / buffer space is available.
    pub const WRITABLE: Self = Self(1 << 1);
    /// Peer closed its end (readable side may still drain buffered data).
    pub const PEER_CLOSED: Self = Self(1 << 2);
    /// Observed process or thread terminated.
    pub const TERMINATED: Self = Self(1 << 3);
    /// Child process state changed (`SIGCHLD` analogue used by `wait`).
    pub const SIGCHLD: Self = Self(1 << 4);
    /// Asynchronous error condition.
    pub const ERROR: Self = Self(1 << 5);

    /// Union of all defined condition bits.
    pub const ALL: Self = Self(
        Self::READABLE.0
            | Self::WRITABLE.0
            | Self::PEER_CLOSED.0
            | Self::TERMINATED.0
            | Self::SIGCHLD.0
            | Self::ERROR.0,
    );

    /// Build a mask from raw bits (unknown bits are preserved).
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// Build a mask from raw bits, dropping bits that are not defined.
    pub const fn from_bits_truncate(bits: u32) -> Self {
        Self(bits & Self::ALL.0)
    }

    /// Raw bit representation.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// True if no bits are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// True if every bit of `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// True if any bit of `other` is set in `self`.
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Bits present in both masks.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Bits present in either mask.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Bits in `self` that are not in `other`.
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// All bits not in `self` (including undefined bits).
    pub const fn complement(self) -> Self {
        Self(!self.0)
    }

    /// Return `self` with `other` added.
    pub const fn with(self, other: Self) -> Self {
        self.union(other)
    }

    /// Return `self` with `other` removed.
    pub const fn without(self, other: Self) -> Self {
        self.difference(other)
    }
}

impl BitOr for EventMask {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl BitOrAssign for EventMask {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for EventMask {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self {
        self.intersection(rhs)
    }
}

impl BitAndAssign for EventMask {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for EventMask {
    type Output = Self;
    #[inline]
    fn not(self) -> Self {
        self.complement()
    }
}

impl fmt::Debug for EventMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("NONE");
        }
        let named = [
            (Self::READABLE, "READABLE"),
            (Self::WRITABLE, "WRITABLE"),
            (Self::PEER_CLOSED, "PEER_CLOSED"),
            (Self::TERMINATED, "TERMINATED"),
            (Self::SIGCHLD, "SIGCHLD"),
            (Self::ERROR, "ERROR"),
        ];
        let mut first = true;
        let mut known = 0u32;
        for (bit, name) in named {
            known |= bit.0;
            if self.contains(bit) {
                if !first {
                    f.write_str("|")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        let unknown = self.0 & !known;
        if unknown != 0 {
            if !first {
                f.write_str("|")?;
            }
            write!(f, "0x{unknown:x}")?;
        }
        Ok(())
    }
}
