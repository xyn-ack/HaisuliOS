// SPDX-License-Identifier: MIT

//! Physical frames: who owns each page of RAM.
//!
//! The kernel has no frame allocator. At boot it takes the few frames it needs itself, one after
//! another ([`boot_take`]): the file system's pages and the first address space, the memory
//! server's. Then it hands every other free frame to the memory server ([`hand_over`]), whose
//! own frame allocator decides everything from then on: which frame a page gets, and when it is
//! free again. A frame comes back to the kernel only on loan, as a page table of an address
//! space that the memory server builds; it goes back when the address space is taken apart.
//!
//! What the kernel does keep is a record of every frame, the *frame table*, which is what keeps
//! memory isolated whatever the memory server asks for: user space can only ever map frames that
//! are the memory server's ([`Use::Free`] or [`Use::Mapped`]), never the kernel's own or a page
//! table; a frame that is mapped somewhere is never lent out as a page table; and the memory
//! server can only write frames that are its own. Each record changes with one atomic
//! compare-and-swap, so CPUs need no lock for it.

use crate::arch::phys;
use crate::platform::{Board, BootInfo};
use core::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

pub(crate) use crate::arch::phys::{MAX_PHYS, PAGE_SIZE};
const FRAMES: usize = (MAX_PHYS / PAGE_SIZE) as usize;

/// What a frame is used for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Use {
    /// The kernel's own (or not RAM that the kernel manages): never the memory server's.
    Kernel,
    /// The memory server's, and unused.
    Free,
    /// The memory server's, mapped into user address spaces this many times (at least once).
    Mapped(u16),
    /// A page table of an address space (below its root): the kernel's until the space goes.
    Table,
    /// The root page table of an address space, which the address space is named by.
    Root,
}

/// How a record encodes a [`Use`]: the kind in the top bits, the count of mappings below.
const KIND_SHIFT: u32 = 13;
const COUNT_MASK: u16 = (1 << KIND_SHIFT) - 1;
const KERNEL: u16 = 0;
const FREE: u16 = 1 << KIND_SHIFT;
const MAPPED: u16 = 2 << KIND_SHIFT;
const TABLE: u16 = 3 << KIND_SHIFT;
const ROOT: u16 = 4 << KIND_SHIFT;

/// The most mappings of one frame.
pub(crate) const MAX_MAPPINGS: u16 = COUNT_MASK;

/// The frame table: one record per frame below [`MAX_PHYS`].
static TABLE_OF_FRAMES: [AtomicU16; FRAMES] = [const { AtomicU16::new(KERNEL) }; FRAMES];
/// Where [`boot_take`] looks next (a frame number).
static BOOT_NEXT: AtomicUsize = AtomicUsize::new(0);

fn encode(u: Use) -> u16 {
    match u {
        Use::Kernel => KERNEL,
        Use::Free => FREE,
        Use::Mapped(n) => MAPPED | (n & COUNT_MASK),
        Use::Table => TABLE,
        Use::Root => ROOT,
    }
}

fn decode(v: u16) -> Use {
    match v & !COUNT_MASK {
        FREE => Use::Free,
        MAPPED => Use::Mapped(v & COUNT_MASK),
        TABLE => Use::Table,
        ROOT => Use::Root,
        _ => Use::Kernel,
    }
}

/// The record of `frame`, if it is a frame of RAM that the kernel manages.
fn record(frame: u64) -> Option<&'static AtomicU16> {
    if !frame.is_multiple_of(PAGE_SIZE) || frame >= MAX_PHYS || !phys::is_managed(frame) {
        return None;
    }
    Some(&TABLE_OF_FRAMES[(frame / PAGE_SIZE) as usize])
}

/// What `frame` is used for ([`Use::Kernel`] for anything that is not managed RAM).
pub(crate) fn state(frame: u64) -> Use {
    record(frame).map_or(Use::Kernel, |r| decode(r.load(Ordering::Acquire)))
}

/// Changes the record `r` with `f`, which gets the current value and returns the new one (or
/// `None` to leave it); returns the value it changed, or `None`.
fn swap_record(r: &AtomicU16, f: impl Fn(u16) -> Option<u16>) -> Option<u16> {
    let mut now = r.load(Ordering::Acquire);
    loop {
        let new = f(now)?;
        match r.compare_exchange_weak(now, new, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(now),
            Err(seen) => now = seen,
        }
    }
}

/// Changes the record of `frame` with `f`, which gets the current use and returns the new one
/// (or `None` to leave it); returns whether it changed.
fn update(frame: u64, f: impl Fn(Use) -> Option<Use>) -> bool {
    record(frame).is_some_and(|r| swap_record(r, |v| f(decode(v)).map(encode)).is_some())
}

/// Takes free `frame` as a page table (below a root).
pub(crate) fn take_table(frame: u64) -> bool {
    update(frame, |u| (u == Use::Free).then_some(Use::Table))
}

/// Takes free `frame` as the root of an address space.
pub(crate) fn take_root(frame: u64) -> bool {
    update(frame, |u| (u == Use::Free).then_some(Use::Root))
}

/// Gives page table or root `frame` back to the memory server.
///
/// # Panics
///
/// Panics if it is neither: the address space it belonged to was not what the kernel thought.
pub(crate) fn release_table(frame: u64) {
    assert!(
        update(frame, |u| matches!(u, Use::Table | Use::Root)
            .then_some(Use::Free)),
        "frame {:#x} is not a page table",
        frame
    );
}

/// Counts one more mapping of `frame` into user space: it must be the memory server's, and, if
/// `fresh`, unmapped so far. Returns whether it may be mapped.
pub(crate) fn map_ref(frame: u64, fresh: bool) -> bool {
    update(frame, |u| match u {
        Use::Free => Some(Use::Mapped(1)),
        Use::Mapped(n) if !fresh && n < MAX_MAPPINGS => Some(Use::Mapped(n + 1)),
        _ => None,
    })
}

/// Counts one mapping of `frame` less; returns whether that was the last one (the frame is free
/// again).
///
/// # Panics
///
/// Panics if `frame` is not mapped: the page tables and the frame table disagree.
pub(crate) fn unmap_ref(frame: u64) -> bool {
    let before = record(frame).and_then(|r| {
        swap_record(r, |v| match decode(v) {
            Use::Mapped(1) => Some(FREE),
            Use::Mapped(n) if n > 1 => Some(encode(Use::Mapped(n - 1))),
            _ => None,
        })
    });
    match before.map(decode) {
        Some(Use::Mapped(n)) => n == 1,
        _ => panic!("frame {:#x} is not mapped", frame),
    }
}

/// Whether `frame` is the memory server's (free, or mapped into user space): what it may write.
pub(crate) fn is_servers(frame: u64) -> bool {
    matches!(state(frame), Use::Free | Use::Mapped(_))
}

/// Records the RAM that the boot loader describes: every frame of it that holds nothing (not
/// the kernel, not the boot loader's data, not low memory) becomes managed, and free.
pub(crate) fn init() {
    // Boot modules (user programs, ramdisk) and the boot information that describes them stay
    // in use: keep them intact, and tell `phys`, which refuses them from then on.
    for range in Board::boot_data() {
        phys::keep_out(range.start, range.end);
    }
    let (image_start, image_end) = phys::kernel_image();
    // BIOS, VGA, boot-loader scratch space, frame 0 (on a PC).
    let low = 0..phys::LOW_MEMORY;
    for range in Board::memory() {
        let stop = (range.end & !(PAGE_SIZE - 1)).min(MAX_PHYS);
        let mut frame = range.start.next_multiple_of(PAGE_SIZE);
        while frame < stop {
            let in_image = frame < image_end && frame + PAGE_SIZE > image_start;
            if !in_image && !low.contains(&frame) && !phys::is_kept_out(frame, frame + PAGE_SIZE) {
                phys::manage(frame);
                TABLE_OF_FRAMES[(frame / PAGE_SIZE) as usize].store(FREE, Ordering::Relaxed);
            }
            frame += PAGE_SIZE;
        }
    }
}

/// Takes a free frame at boot, before the memory server has the rest, for `u`; zeroes it.
///
/// Frames come in address order, so what the kernel takes lies together at the bottom.
pub(crate) fn boot_take(u: Use) -> Option<u64> {
    let mut f = BOOT_NEXT.load(Ordering::Relaxed);
    while f < FRAMES {
        let frame = f as u64 * PAGE_SIZE;
        f += 1;
        if update(frame, |now| (now == Use::Free).then_some(u)) {
            BOOT_NEXT.store(f, Ordering::Relaxed);
            phys::zero(frame, PAGE_SIZE as usize);
            return Some(frame);
        }
    }
    BOOT_NEXT.store(f, Ordering::Relaxed);
    None
}

/// The free frames: the memory server's to use.
pub(crate) fn free_frames() -> usize {
    TABLE_OF_FRAMES
        .iter()
        .filter(|r| r.load(Ordering::Relaxed) == FREE)
        .count()
}

/// Hands the free frames to the memory server: [`boot_take`] takes nothing from then on.
pub(crate) fn hand_over() {
    BOOT_NEXT.store(FRAMES, Ordering::Relaxed);
    let free = free_frames();
    crate::println!(
        "[kernel] {} frames ({} MiB) for the memory server",
        free,
        free as u64 * PAGE_SIZE / (1 << 20)
    );
}

/// Calls `f` with each range of free frames, `[start, end)`, lowest first, until it returns
/// `false`.
pub(crate) fn free_ranges(mut f: impl FnMut(u64, u64) -> bool) {
    let mut start = None;
    for (i, r) in TABLE_OF_FRAMES.iter().enumerate() {
        let free = r.load(Ordering::Relaxed) == FREE;
        let frame = i as u64 * PAGE_SIZE;
        match (free, start) {
            (true, None) => start = Some(frame),
            (false, Some(s)) => {
                start = None;
                if !f(s, frame) {
                    return;
                }
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        f(s, MAX_PHYS);
    }
}
