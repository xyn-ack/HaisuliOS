// SPDX-License-Identifier: MIT

//! Frames: the machine's memory, and the policy that hands it out.
//!
//! At boot the kernel hands the memory server every free frame of RAM (`mem_ranges`), and keeps
//! none for itself: from then on, which frame backs which page, and when a frame is free again,
//! is decided here. The decision is a [`FrameAllocator`], chosen at build time ([`Allocator`]):
//! so far a [`Bitmap`] of the frames that hands out the lowest free one. Another policy (a buddy
//! allocator, say) is another implementation of the trait, with no change to the kernel or to the
//! rest of the server.
//!
//! Around the allocator, [`Frames`] keeps a reserve: the last [`RESERVE`] frames go to system
//! servers and to page tables only, so that a program that takes all the memory it can gets its
//! faults refused, not the servers that keep the system going (nor the page tables of the ones
//! that end, whose memory comes back).

/// Bytes per page.
pub(crate) const PAGE: u64 = 4096;
/// The highest physical address a frame may have (above every platform's RAM that the kernel
/// hands over).
const MAX_PHYS: u64 = 2 << 30;
/// Frames that only system servers and page tables get, once the rest is taken.
pub(crate) const RESERVE: usize = 256;

/// A policy for handing out frames.
pub(crate) trait FrameAllocator {
    /// The policy's name, for the boot log (`bitmap`).
    const NAME: &'static str;

    /// Adds the frames of `[start, end)` (page-aligned physical addresses) to the free ones.
    fn add(&mut self, start: u64, end: u64);
    /// Takes a free frame.
    fn alloc(&mut self) -> Option<u64>;
    /// Gives `frame`, which [`alloc`](Self::alloc) handed out, back.
    fn free(&mut self, frame: u64);
    /// How many frames are free.
    fn free_count(&self) -> usize;
}

/// The allocator the server uses.
pub(crate) type Allocator = Bitmap;

/// Words of the bitmap: one bit per frame below [`MAX_PHYS`].
const WORDS: usize = (MAX_PHYS / PAGE / 64) as usize;

/// A bitmap allocator: one bit per frame, set while it is free; hands out the lowest free frame.
pub(crate) struct Bitmap {
    bits: [u64; WORDS],
    /// Free frames.
    free: usize,
    /// No word below this one has a free frame.
    low: usize,
}

impl Bitmap {
    /// An allocator with no frames yet.
    pub(crate) const NEW: Bitmap = Bitmap {
        bits: [0; WORDS],
        free: 0,
        low: WORDS,
    };

    /// The word and bit of `frame`.
    fn locate(frame: u64) -> (usize, u64) {
        let f = (frame / PAGE) as usize;
        (f / 64, 1 << (f % 64))
    }
}

impl FrameAllocator for Bitmap {
    const NAME: &'static str = "bitmap";

    fn add(&mut self, start: u64, end: u64) {
        let mut frame = start.next_multiple_of(PAGE);
        while frame + PAGE <= end.min(MAX_PHYS) {
            self.free(frame);
            frame += PAGE;
        }
    }

    fn alloc(&mut self) -> Option<u64> {
        let w = (self.low..WORDS).find(|&w| self.bits[w] != 0)?;
        self.low = w;
        let bit = self.bits[w].trailing_zeros() as u64;
        self.bits[w] &= !(1 << bit);
        self.free -= 1;
        Some((w as u64 * 64 + bit) * PAGE)
    }

    fn free(&mut self, frame: u64) {
        let (w, mask) = Self::locate(frame);
        assert!(
            w < WORDS && self.bits[w] & mask == 0,
            "freeing frame {:#x} twice",
            frame
        );
        self.bits[w] |= mask;
        self.free += 1;
        self.low = self.low.min(w);
    }

    fn free_count(&self) -> usize {
        self.free
    }
}

/// The server's memory: the allocator, and the reserve around it.
pub(crate) struct Frames {
    allocator: Allocator,
}

impl Frames {
    /// No memory yet.
    pub(crate) const NEW: Frames = Frames {
        allocator: Allocator::NEW,
    };

    /// Takes the memory that the kernel handed over (`[start, end)` ranges).
    pub(crate) fn add(&mut self, start: u64, end: u64) {
        self.allocator.add(start, end);
    }

    /// A frame, for a system server or a page table (`reserved`), or for anything else as long as
    /// more than [`RESERVE`] frames are free.
    pub(crate) fn take(&mut self, reserved: bool) -> Option<u64> {
        if !reserved && self.allocator.free_count() <= RESERVE {
            return None;
        }
        self.allocator.alloc()
    }

    /// Gives `frame` back.
    pub(crate) fn give(&mut self, frame: u64) {
        self.allocator.free(frame);
    }

    /// How many frames are free.
    pub(crate) fn free_count(&self) -> usize {
        self.allocator.free_count()
    }

    /// The allocator's name.
    pub(crate) fn policy(&self) -> &'static str {
        Allocator::NAME
    }
}
