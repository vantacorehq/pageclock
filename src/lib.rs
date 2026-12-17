//! Clock-sweep buffer pool for fixed-size pages.
//!
//! A database does not read bytes. It pins pages, marks them dirty, and
//! hopes the eviction policy does not throw away the wrong one. This crate
//! is that policy, and nothing else: no WAL, no filesystem, no locks.
//!
//! The directory is a scan of frame headers. A miss is dominated by the
//! `load` callback, not by looking at a few thousand headers, and eviction
//! cannot desynchronise a side index that does not exist.
//!
//! # Rules
//!
//! * The pool is single-threaded. Share it behind a lock if you must.
//! * `load` and `flush` must not call back into the same pool.
//! * [`Pool::bytes_mut`] marks the frame dirty. A later eviction of that
//!   frame calls `flush` before the image is replaced. If `flush` returns
//!   an error, the resident page is left in place.
//! * A failed `load` does not evict anything. A page that was flushed first
//!   stays resident and clean.
//!
//! # Example
//!
//! ```
//! use pageclock::Pool;
//!
//! let mut pool: Pool<64, 2> = Pool::new();
//! let frame = pool
//!     .pin(
//!         7,
//!         |dst| {
//!             dst[..4].copy_from_slice(&7u32.to_le_bytes());
//!             Ok(())
//!         },
//!         |_id, _bytes| Ok(()),
//!     )
//!     .unwrap();
//! assert_eq!(&pool.bytes(frame).unwrap()[..4], &7u32.to_le_bytes());
//! ```

#![no_std]

mod crc;

pub use crc::{crc32, Crc32};

/// Caller-chosen page identity. The pool does not interpret it.
pub type PageId = u64;

/// Why a pool operation refused to change state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Every frame is pinned, so the clock cannot take one.
    Full,
    /// The frame index is out of range, or the frame holds no page.
    BadFrame,
    /// The frame is not pinned.
    NotPinned,
    /// The CRC-32 trailer does not match the page image.
    Checksum,
    /// `load` rejected the page. No frame was replaced.
    Load,
    /// `flush` rejected a dirty page. That page is still resident.
    Flush,
    /// Pin count would overflow its u32 representation.
    PinOverflow,
    /// The frame is pinned and cannot be invalidated.
    Pinned,
    /// A dirty frame must be flushed before it can be invalidated.
    Dirty,
    /// Page size must be at least 8 bytes and frame count must be non-zero.
    InvalidConfig,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Error::Full => "every frame is pinned",
            Error::BadFrame => "frame is empty or out of range",
            Error::NotPinned => "frame is not pinned",
            Error::Checksum => "page checksum mismatch",
            Error::Load => "page load failed",
            Error::Flush => "dirty page flush failed",
            Error::PinOverflow => "frame pin count overflow",
            Error::Pinned => "frame is pinned",
            Error::Dirty => "dirty frame must be flushed before invalidation",
            Error::InvalidConfig => {
                "page size must be at least 8 bytes and frame count must be non-zero"
            }
        })
    }
}

/// Counters since [`Pool::new`]. They are exact on this single thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// `pin` found the page already resident.
    pub hits: u64,
    /// `pin` installed a page that was not resident.
    pub misses: u64,
    /// A resident page was replaced by a different page.
    pub evictions: u64,
    /// A dirty page was handed to `flush` and `flush` succeeded.
    pub flushes: u64,
}

#[derive(Clone, Copy)]
struct Frame<const PAGE: usize> {
    page: Option<PageId>,
    pins: u32,
    dirty: bool,
    referenced: bool,
    bytes: [u8; PAGE],
}

impl<const PAGE: usize> Frame<PAGE> {
    const fn empty() -> Self {
        Self {
            page: None,
            pins: 0,
            dirty: false,
            referenced: false,
            bytes: [0; PAGE],
        }
    }
}

/// Fixed table of `FRAMES` pages, each `PAGE` bytes.
///
/// `PAGE` must be at least 8. `FRAMES` must be at least 1.
/// [`Pool::new`] panics if either constant is outside that range.
pub struct Pool<const PAGE: usize, const FRAMES: usize> {
    frames: [Frame<PAGE>; FRAMES],
    scratch: [u8; PAGE],
    hand: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    flushes: u64,
}

impl<const PAGE: usize, const FRAMES: usize> Pool<PAGE, FRAMES> {
    /// Empty pool. The clock hand starts on frame 0.
    ///
    /// # Panics
    ///
    /// Panics if `FRAMES == 0` or `PAGE < 8`. Use `try_new` when
    /// configuration is not statically guaranteed.
    pub fn new() -> Self {
        Self::try_new().expect("invalid pageclock pool configuration")
    }

    /// Fallible constructor for configurations supplied at a generic boundary.
    ///
    /// Returns `Error::InvalidConfig` when the page cannot hold its checksum
    /// trailer or when the pool has no frames.
    pub fn try_new() -> Result<Self, Error> {
        if FRAMES == 0 || PAGE < 8 {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            frames: [Frame::empty(); FRAMES],
            scratch: [0; PAGE],
            hand: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
            flushes: 0,
        })
    }

    pub const fn page_size(&self) -> usize {
        PAGE
    }
    pub const fn frame_count(&self) -> usize {
        FRAMES
    }

    pub fn stats(&self) -> Stats {
        Stats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            flushes: self.flushes,
        }
    }

    /// How many frames currently hold a page, pinned or not.
    pub fn resident_count(&self) -> usize {
        self.frames
            .iter()
            .filter(|frame| frame.page.is_some())
            .count()
    }

    /// Returns true if `id` currently occupies a frame.
    pub fn is_resident(&self, id: PageId) -> bool {
        self.find(id).is_some()
    }

    /// Current pin count of a frame, or `None` if the index is bad / empty.
    pub fn pin_count(&self, frame: usize) -> Option<u32> {
        self.frames.get(frame).and_then(|f| f.page.map(|_| f.pins))
    }

    /// How many frames are currently pinned (>0 pins).
    pub fn pinned_count(&self) -> usize {
        self.frames.iter().filter(|f| f.pins > 0).count()
    }

    /// How many resident frames are dirty.
    pub fn dirty_count(&self) -> usize {
        self.frames
            .iter()
            .filter(|f| f.page.is_some() && f.dirty)
            .count()
    }

    /// Unpin every frame. Useful for orderly shutdown / testing.
    /// Does not flush; call your own flush loop if needed.
    pub fn unpin_all(&mut self) {
        for frame in &mut self.frames {
            frame.pins = 0;
        }
    }

    /// Reset hit/miss/eviction/flush counters.
    pub fn reset_stats(&mut self) {
        self.hits = 0;
        self.misses = 0;
        self.evictions = 0;
        self.flushes = 0;
    }

    /// Pin `id`, loading it if it is not resident.
    pub fn pin<L, F>(&mut self, id: PageId, load: L, mut flush: F) -> Result<usize, Error>
    where
        L: FnOnce(&mut [u8]) -> Result<(), ()>,
        F: FnMut(PageId, &[u8]) -> Result<(), ()>,
    {
        if let Some(index) = self.find(id) {
            let frame = &mut self.frames[index];
            let Some(next_pins) = frame.pins.checked_add(1) else {
                return Err(Error::PinOverflow);
            };
            frame.pins = next_pins;
            frame.referenced = true;
            self.hits = self.hits.saturating_add(1);
            return Ok(index);
        }

        // Victim selection advances the clock hand and clears second-chance
        // bits. Preserve that metadata until the replacement load succeeds.
        let old_hand = self.hand;
        let old_referenced: [bool; FRAMES] = core::array::from_fn(|i| self.frames[i].referenced);
        let index = match self.select_victim() {
            Ok(index) => index,
            Err(error) => {
                self.hand = old_hand;
                for (frame, referenced) in self.frames.iter_mut().zip(old_referenced) {
                    frame.referenced = referenced;
                }
                return Err(error);
            }
        };
        if let Some(old_id) = self.frames[index].page {
            if self.frames[index].dirty {
                if flush(old_id, &self.frames[index].bytes).is_err() {
                    self.hand = old_hand;
                    for (frame, referenced) in self.frames.iter_mut().zip(old_referenced) {
                        frame.referenced = referenced;
                    }
                    return Err(Error::Flush);
                }
                self.frames[index].dirty = false;
                self.flushes = self.flushes.saturating_add(1);
            }
        }

        self.scratch = [0; PAGE];
        if load(&mut self.scratch).is_err() {
            self.hand = old_hand;
            for (frame, referenced) in self.frames.iter_mut().zip(old_referenced) {
                frame.referenced = referenced;
            }
            return Err(Error::Load);
        }

        let replaced = self.frames[index].page;
        self.frames[index].bytes = self.scratch;
        self.frames[index].page = Some(id);
        self.frames[index].pins = 1;
        self.frames[index].dirty = false;
        self.frames[index].referenced = true;
        if replaced.is_some() {
            self.evictions = self.evictions.saturating_add(1);
        }
        self.misses = self.misses.saturating_add(1);
        self.hand = (index + 1) % FRAMES;
        Ok(index)
    }

    /// Flush every resident dirty page without evicting it or changing pin counts.
    ///
    /// If a callback fails, already-flushed frames stay clean and the failing
    /// frame plus all later dirty frames remain dirty.
    pub fn flush_all<F>(&mut self, mut flush: F) -> Result<usize, Error>
    where
        F: FnMut(PageId, &[u8]) -> Result<(), ()>,
    {
        let mut flushed = 0usize;
        for frame in &mut self.frames {
            let Some(id) = frame.page else {
                continue;
            };
            if !frame.dirty {
                continue;
            }
            flush(id, &frame.bytes).map_err(|_| Error::Flush)?;
            frame.dirty = false;
            self.flushes = self.flushes.saturating_add(1);
            flushed += 1;
        }
        Ok(flushed)
    }

    /// Flush one resident frame without evicting it or changing its pin count.
    ///
    /// Returns false when the frame is already clean and true after a
    /// successful writeback. A failed callback leaves the frame dirty.
    pub fn flush_frame<F>(&mut self, index: usize, mut flush: F) -> Result<bool, Error>
    where
        F: FnMut(PageId, &[u8]) -> Result<(), ()>,
    {
        let frame = self.frame(index)?;
        if !frame.dirty {
            return Ok(false);
        }
        let id = frame.page.ok_or(Error::BadFrame)?;
        flush(id, &frame.bytes).map_err(|_| Error::Flush)?;
        self.frames[index].dirty = false;
        self.flushes = self.flushes.saturating_add(1);
        Ok(true)
    }

    /// Remove a clean, unpinned page from the pool immediately.
    ///
    /// Dirty frames must first pass through flush_frame or flush_all.
    /// The returned page image is cleared so a later resident page cannot
    /// observe bytes left by the invalidated page.
    pub fn invalidate(&mut self, index: usize) -> Result<PageId, Error> {
        let frame = self.frames.get(index).ok_or(Error::BadFrame)?;
        let id = frame.page.ok_or(Error::BadFrame)?;
        if frame.pins != 0 {
            return Err(Error::Pinned);
        }
        if frame.dirty {
            return Err(Error::Dirty);
        }
        let frame = &mut self.frames[index];
        frame.bytes.fill(0);
        frame.page = None;
        frame.referenced = false;
        Ok(id)
    }

    /// Drop one pin. The page stays resident until the clock reuses the frame.
    pub fn unpin(&mut self, frame: usize) -> Result<(), Error> {
        let frame = self.frames.get_mut(frame).ok_or(Error::BadFrame)?;
        if frame.page.is_none() || frame.pins == 0 {
            return Err(Error::NotPinned);
        }
        frame.pins -= 1;
        Ok(())
    }

    /// Mark a pinned frame dirty without writing its bytes.
    pub fn mark_dirty(&mut self, frame: usize) -> Result<(), Error> {
        let frame = self.frame_mut_pinned(frame)?;
        frame.dirty = true;
        frame.referenced = true;
        Ok(())
    }

    pub fn is_dirty(&self, frame: usize) -> Result<bool, Error> {
        Ok(self.frame(frame)?.dirty)
    }

    pub fn pins(&self, frame: usize) -> Result<u32, Error> {
        Ok(self.frame(frame)?.pins)
    }

    pub fn page_id(&self, frame: usize) -> Result<PageId, Error> {
        self.frame(frame)?.page.ok_or(Error::BadFrame)
    }

    /// Borrow a resident page. The frame does not have to be pinned.
    pub fn bytes(&self, frame: usize) -> Result<&[u8], Error> {
        Ok(&self.frame(frame)?.bytes)
    }

    /// Borrow a pinned page for writing and mark it dirty.
    pub fn bytes_mut(&mut self, frame: usize) -> Result<&mut [u8], Error> {
        let frame = self.frame_mut_pinned(frame)?;
        frame.dirty = true;
        frame.referenced = true;
        Ok(&mut frame.bytes)
    }

    /// Write a CRC-32 of `bytes[..PAGE - 4]` into the last four bytes.
    pub fn seal(&mut self, frame: usize) -> Result<(), Error> {
        let frame = self.frame_mut_pinned(frame)?;
        let digest = crc32(&frame.bytes[..PAGE - 4]);
        frame.bytes[PAGE - 4..].copy_from_slice(&digest.to_le_bytes());
        frame.dirty = true;
        frame.referenced = true;
        Ok(())
    }

    /// Check the CRC-32 trailer of a resident frame.
    pub fn verify(&self, frame: usize) -> Result<(), Error> {
        let bytes = &self.frame(frame)?.bytes;
        let digest = crc32(&bytes[..PAGE - 4]);
        let stored = u32::from_le_bytes([
            bytes[PAGE - 4],
            bytes[PAGE - 3],
            bytes[PAGE - 2],
            bytes[PAGE - 1],
        ]);
        if digest == stored {
            Ok(())
        } else {
            Err(Error::Checksum)
        }
    }

    fn find(&self, id: PageId) -> Option<usize> {
        self.frames.iter().position(|frame| frame.page == Some(id))
    }

    fn frame(&self, index: usize) -> Result<&Frame<PAGE>, Error> {
        let frame = self.frames.get(index).ok_or(Error::BadFrame)?;
        if frame.page.is_none() {
            return Err(Error::BadFrame);
        }
        Ok(frame)
    }

    fn frame_mut_pinned(&mut self, index: usize) -> Result<&mut Frame<PAGE>, Error> {
        let frame = self.frames.get_mut(index).ok_or(Error::BadFrame)?;
        if frame.page.is_none() {
            return Err(Error::BadFrame);
        }
        if frame.pins == 0 {
            return Err(Error::NotPinned);
        }
        Ok(frame)
    }

    fn select_victim(&mut self) -> Result<usize, Error> {
        for step in 0..FRAMES {
            let index = (self.hand + step) % FRAMES;
            if self.frames[index].page.is_none() {
                return Ok(index);
            }
        }
        for _ in 0..(FRAMES * 2) {
            let index = self.hand;
            self.hand = (self.hand + 1) % FRAMES;
            let frame = &mut self.frames[index];
            if frame.pins > 0 {
                continue;
            }
            if frame.referenced {
                frame.referenced = false;
                continue;
            }
            return Ok(index);
        }
        Err(Error::Full)
    }
}

impl<const PAGE: usize, const FRAMES: usize> Default for Pool<PAGE, FRAMES> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructors_reject_invalid_const_generic_configurations() {
        assert_eq!(Pool::<7, 1>::try_new().err(), Some(Error::InvalidConfig));
        assert_eq!(Pool::<8, 0>::try_new().err(), Some(Error::InvalidConfig));
        assert!(Pool::<8, 1>::try_new().is_ok());
    }

    #[test]
    fn repeated_pin_hits_existing_page_without_reloading_or_flushing() {
        let mut pool: Pool<32, 2> = Pool::new();
        let first = pool
            .pin(
                77,
                |dst| {
                    dst[0] = 0xA4;
                    Ok(())
                },
                |_, _| panic!("no eviction"),
            )
            .unwrap();
        let second = pool
            .pin(
                77,
                |_| panic!("resident page must not reload"),
                |_, _| panic!("no eviction"),
            )
            .unwrap();

        assert_eq!(first, second);
        assert_eq!(pool.pins(first).unwrap(), 2);
        assert_eq!(pool.bytes(first).unwrap()[0], 0xA4);
        assert_eq!(
            pool.stats(),
            Stats {
                hits: 1,
                misses: 1,
                evictions: 0,
                flushes: 0,
            }
        );
    }

    #[test]
    fn page_checksum_seal_verify_and_corruption_detection() {
        let mut pool: Pool<32, 1> = Pool::new();
        let frame = pool
            .pin(
                5,
                |dst| {
                    dst[..4].copy_from_slice(b"data");
                    Ok(())
                },
                |_, _| Ok(()),
            )
            .unwrap();
        pool.seal(frame).unwrap();
        assert_eq!(pool.verify(frame), Ok(()));

        pool.bytes_mut(frame).unwrap()[0] ^= 0xFF;
        assert_eq!(pool.verify(frame), Err(Error::Checksum));
    }

    #[test]
    fn failed_load_restores_clock_selection_metadata() {
        let mut pool: Pool<16, 1> = Pool::new();
        let frame = pool.pin(1, |_| Ok(()), |_, _| Ok(())).unwrap();
        pool.unpin(frame).unwrap();
        pool.frames[frame].referenced = true;
        let hand = pool.hand;

        assert_eq!(pool.pin(2, |_| Err(()), |_, _| Ok(())), Err(Error::Load));
        assert_eq!(pool.hand, hand);
        assert!(pool.frames[frame].referenced);
        assert_eq!(pool.page_id(frame), Ok(1));
    }

    #[test]
    fn statistics_counters_saturate_instead_of_wrapping() {
        let mut pool: Pool<64, 1> = Pool::new();
        pool.pin(1, |_| Ok(()), |_, _| Ok(())).unwrap();
        pool.hits = u64::MAX;
        pool.pin(1, |_| Ok(()), |_, _| Ok(())).unwrap();
        assert_eq!(pool.stats().hits, u64::MAX);
        pool.unpin_all();
        pool.misses = u64::MAX;
        pool.evictions = u64::MAX;
        pool.pin(2, |_| Ok(()), |_, _| Ok(())).unwrap();
        assert_eq!(pool.stats().misses, u64::MAX);
        assert_eq!(pool.stats().evictions, u64::MAX);
    }

    #[test]
    fn targeted_flush_preserves_residency_and_pin_count() {
        let mut pool: Pool<32, 2> = Pool::new();
        let frame = pool
            .pin(
                41,
                |dst| {
                    dst[0] = 0xA7;
                    Ok(())
                },
                |_, _| Ok(()),
            )
            .unwrap();
        pool.bytes_mut(frame).unwrap()[1] = 0x5C;
        let pins = pool.pins(frame).unwrap();
        assert_eq!(
            pool.flush_frame(frame, |id, bytes| {
                assert_eq!(id, 41);
                assert_eq!(bytes[0..2], [0xA7, 0x5C]);
                Ok(())
            }),
            Ok(true)
        );
        assert_eq!(
            pool.flush_frame(frame, |_, _| panic!("clean frame must not flush")),
            Ok(false)
        );
        assert_eq!(pool.page_id(frame), Ok(41));
        assert_eq!(pool.pins(frame).unwrap(), pins);
        assert!(!pool.is_dirty(frame).unwrap());
        assert_eq!(pool.stats().flushes, 1);
    }

    #[test]
    fn failed_targeted_flush_keeps_frame_dirty_and_invalidation_is_guarded() {
        let mut pool: Pool<32, 1> = Pool::new();
        let frame = pool
            .pin(
                9,
                |dst| {
                    dst[0] = 0xD1;
                    Ok(())
                },
                |_, _| Ok(()),
            )
            .unwrap();
        pool.bytes_mut(frame).unwrap()[1] = 0xE2;
        assert_eq!(pool.invalidate(frame), Err(Error::Pinned));
        pool.unpin(frame).unwrap();
        assert_eq!(pool.invalidate(frame), Err(Error::Dirty));
        assert_eq!(pool.flush_frame(frame, |_, _| Err(())), Err(Error::Flush));
        assert!(pool.is_dirty(frame).unwrap());
        assert_eq!(
            pool.flush_frame(frame, |_, bytes| {
                assert_eq!(bytes[0..2], [0xD1, 0xE2]);
                Ok(())
            }),
            Ok(true)
        );
        assert_eq!(pool.invalidate(frame), Ok(9));
        assert_eq!(pool.resident_count(), 0);
        assert_eq!(pool.bytes(frame), Err(Error::BadFrame));
    }

    #[test]
    fn failed_eviction_flush_preserves_the_dirty_resident_page() {
        let mut pool: Pool<16, 1> = Pool::new();
        let frame = pool
            .pin(
                7,
                |dst| {
                    dst[0] = 0xA5;
                    Ok(())
                },
                |_, _| Ok(()),
            )
            .unwrap();
        pool.bytes_mut(frame).unwrap()[1] = 0x5A;
        pool.unpin(frame).unwrap();
        let hand = pool.hand;
        let stats = pool.stats();

        assert_eq!(pool.pin(8, |_| Ok(()), |_, _| Err(())), Err(Error::Flush));
        assert_eq!(pool.page_id(frame), Ok(7));
        assert_eq!(pool.bytes(frame).unwrap()[..2], [0xA5, 0x5A]);
        assert!(pool.is_dirty(frame).unwrap());
        assert_eq!(pool.hand, hand);
        assert_eq!(pool.stats(), stats);
    }

    #[test]
    fn flush_all_keeps_partial_success_and_failure_state_consistent() {
        let mut pool: Pool<16, 2> = Pool::new();
        let first = pool
            .pin(
                1,
                |dst| {
                    dst[0] = 1;
                    Ok(())
                },
                |_, _| Ok(()),
            )
            .unwrap();
        let second = pool
            .pin(
                2,
                |dst| {
                    dst[0] = 2;
                    Ok(())
                },
                |_, _| Ok(()),
            )
            .unwrap();
        pool.bytes_mut(first).unwrap()[1] = 11;
        pool.bytes_mut(second).unwrap()[1] = 22;
        pool.unpin_all();
        let pins_before = [pool.pins(first).unwrap(), pool.pins(second).unwrap()];

        let mut calls = 0;
        assert_eq!(
            pool.flush_all(|id, _| {
                calls += 1;
                if id == 2 {
                    Err(())
                } else {
                    Ok(())
                }
            }),
            Err(Error::Flush)
        );
        assert_eq!(calls, 2);
        assert!(!pool.is_dirty(first).unwrap());
        assert!(pool.is_dirty(second).unwrap());
        assert_eq!(pool.stats().flushes, 1);
        assert_eq!(
            [pool.pins(first).unwrap(), pool.pins(second).unwrap()],
            pins_before
        );

        assert_eq!(pool.flush_all(|_, _| Ok(())), Ok(1));
        assert_eq!(pool.dirty_count(), 0);
        assert_eq!(pool.stats().flushes, 2);
    }

    #[test]
    fn pin_count_overflow_is_rejected_without_mutating_state() {
        let mut pool: Pool<64, 1> = Pool::new();
        let frame = pool.pin(1, |_| Ok(()), |_, _| Ok(())).unwrap();
        pool.frames[frame].pins = u32::MAX;
        assert_eq!(
            pool.pin(1, |_| Ok(()), |_, _| Ok(())),
            Err(Error::PinOverflow)
        );
        assert_eq!(pool.pin_count(frame), Some(u32::MAX));
        assert_eq!(pool.stats().hits, 0);
    }
}
