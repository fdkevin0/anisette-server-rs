// SPDX-License-Identifier: GPL-2.0-only
// Allocation strategy adapted from os-findmy-e macOS-ADI-emulator/harness.py.
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.as_str())]
#[non_exhaustive]
pub enum MemoryError {
    InvalidRange,
    InvalidAlignment,
    Overflow,
    Exhausted,
    InvalidRelease,
}

impl MemoryError {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRange => "invalid heap range",
            Self::InvalidAlignment => "invalid allocation alignment",
            Self::Overflow => "allocation overflow",
            Self::Exhausted => "emulated heap exhausted",
            Self::InvalidRelease => "invalid heap release",
        }
    }
}

#[derive(Debug)]
pub struct Heap {
    // Index free [start, end) ranges so first-fit allocation skips live blocks.
    free: BTreeMap<u64, u64>,
    used: BTreeMap<u64, Allocation>,
}

#[derive(Debug)]
struct Allocation {
    end: u64,
    size: u64,
}
impl Heap {
    /// Creates an allocator over a nonzero, nonempty guest address range.
    ///
    /// # Errors
    /// Returns an error if the start is zero, the size is zero, or the range overflows `u64`.
    pub fn new(start: u64, size: u64) -> Result<Self, MemoryError> {
        if start == 0 || size == 0 {
            return Err(MemoryError::InvalidRange);
        }
        let end = start.checked_add(size).ok_or(MemoryError::InvalidRange)?;
        Ok(Self {
            free: BTreeMap::from([(start, end)]),
            used: BTreeMap::new(),
        })
    }
    /// Allocates at least 32 bytes with the requested power-of-two alignment.
    ///
    /// # Errors
    /// Returns an error for invalid alignment, size overflow, or insufficient free space.
    pub fn allocate(&mut self, size: u64, alignment: u64) -> Result<u64, MemoryError> {
        if !alignment.is_power_of_two() {
            return Err(MemoryError::InvalidAlignment);
        }
        let padded = size
            .max(32)
            .checked_next_multiple_of(alignment)
            .ok_or(MemoryError::Overflow)?;
        let (start, limit, address, end) = self
            .free
            .iter()
            .find_map(|(&start, &limit)| {
                let address = start.checked_next_multiple_of(alignment)?;
                let end = address.checked_add(padded)?;
                (end <= limit).then_some((start, limit, address, end))
            })
            .ok_or(MemoryError::Exhausted)?;
        self.free.remove(&start);
        if address > start {
            self.free.insert(start, address);
        }
        if end < limit {
            self.free.insert(end, limit);
        }
        self.used.insert(address, Allocation { end, size });
        Ok(address)
    }

    /// Returns the size requested by the guest, excluding allocator padding.
    #[must_use]
    pub fn requested_size(&self, address: u64) -> Option<u64> {
        self.used.get(&address).map(|a| a.size)
    }
    /// Releases an allocation and coalesces adjacent free ranges; zero is a no-op.
    ///
    /// # Errors
    /// Returns an error if a nonzero address is not the start of a live allocation.
    pub fn release(&mut self, address: u64) -> Result<(), MemoryError> {
        if address == 0 {
            return Ok(());
        }
        let allocation = self
            .used
            .remove(&address)
            .ok_or(MemoryError::InvalidRelease)?;
        let end = self.free.remove(&allocation.end).unwrap_or(allocation.end);
        if let Some((_, prev)) = self.free.range_mut(..address).next_back()
            && *prev == address
        {
            *prev = end;
        } else {
            self.free.insert(address, end);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Heap;
    #[test]
    fn rejects_null_empty_and_overflowing_ranges() {
        assert!(Heap::new(0, 32).is_err());
        assert!(Heap::new(1, 0).is_err());
        assert!(Heap::new(u64::MAX, 1).is_err());
        let mut heap = Heap::new(1, 64).unwrap();
        let address = heap.allocate(32, 1).unwrap();
        assert_ne!(address, 0);
        heap.release(0).unwrap();
        heap.release(address).unwrap();
        assert_eq!(
            heap.allocate(64, 1).unwrap(),
            1,
            "released memory is reusable"
        );
    }
    #[test]
    fn releases_coalesce_and_alignment_does_not_lose_space() {
        let mut h = Heap::new(0x1000, 0x2000).unwrap();
        let a = h.allocate(64, 16).unwrap();
        let b = h.allocate(1, 4096).unwrap();
        assert_eq!(b, 0x2000);
        assert_eq!(h.requested_size(b), Some(1));
        assert!(h.allocate(u64::MAX, 16).is_err());
        h.release(a).unwrap();
        h.release(b).unwrap();
        assert_eq!(h.requested_size(b), None);
        assert_eq!(h.allocate(0x2000, 4096).unwrap(), 0x1000);
        assert!(h.allocate(1, 16).is_err());
        assert!(h.release(0x1001).is_err());
        h.release(0x1000).unwrap();
        assert!(h.release(0x1000).is_err());
    }
    #[test]
    fn rejects_non_power_of_two_alignment_tracks_zero_size_and_coalesces_middle() {
        use super::MemoryError;
        let mut h = Heap::new(0x1000, 0x100).unwrap();
        assert_eq!(h.allocate(16, 0), Err(MemoryError::InvalidAlignment));
        assert_eq!(h.allocate(16, 3), Err(MemoryError::InvalidAlignment));
        let a = h.allocate(0, 16).unwrap();
        assert_eq!(h.requested_size(a), Some(0));
        let b = h.allocate(32, 16).unwrap();
        let c = h.allocate(32, 16).unwrap();
        h.release(a).unwrap();
        h.release(c).unwrap();
        h.release(b).unwrap();
        assert_eq!(h.allocate(0x100, 16).unwrap(), 0x1000);
    }
}
