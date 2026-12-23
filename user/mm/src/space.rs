// SPDX-License-Identifier: MIT

//! Address spaces: what the server knows about each one.
//!
//! An address space is named by its root frame (the kernel's name for it). The server records
//! its *areas*: the ranges of addresses that the program may use, each with its protection and
//! what it is (the program's image, its heap, its stack, memory it mapped, a device's
//! registers). The layout is the server's own decision ([`layout`]); the page tables only say
//! which pages have memory so far.
//!
//! Areas are kept sorted, do not overlap, and neighbours of the same kind and protection are
//! merged, so that a program that maps a lot (its threads' stacks, say) takes few of them.

use crate::frames::PAGE;
use haisuli_rt::abi::errno::ENOMEM;

/// Where things go in every address space: the server's layout.
pub(crate) mod layout {
    use haisuli_rt::abi::{USER_BASE, USER_LIMIT, USER_STACK_TOP};

    /// The lowest address of user space.
    pub(crate) const BASE: u64 = USER_BASE;
    /// The program image (from its ELF file) lies in `[BASE, IMAGE_END)`, and the heap
    /// (`brk`) right above it, up to [`HEAP_MAX`] bytes, also below `IMAGE_END`.
    pub(crate) const IMAGE_END: u64 = 0x0000_0100_0000_0000;
    /// How far the heap may grow.
    pub(crate) const HEAP_MAX: u64 = 1 << 30;
    /// Mappings (`mmap`) go in `[MMAP_BASE, MMAP_END)`, lowest first, with an unmapped page
    /// after each.
    pub(crate) const MMAP_BASE: u64 = IMAGE_END;
    /// The top of the stack; the program's arguments lie right below it.
    pub(crate) const STACK_TOP: u64 = USER_STACK_TOP;
    /// How far the stack may grow down.
    pub(crate) const STACK_MAX: u64 = 8 << 20;
    /// Where the stack's area starts: below it, nothing is ever mapped but by `MAP_FIXED`.
    pub(crate) const STACK_BOTTOM: u64 = STACK_TOP - STACK_MAX;
    /// The end of the mappings' region: a gap of 1 GiB stays below the stack.
    pub(crate) const MMAP_END: u64 = STACK_BOTTOM - (1 << 30);
    /// The first address above user space.
    pub(crate) const LIMIT: u64 = USER_LIMIT;
}

/// What an area is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// A segment of the program's ELF file.
    Image,
    /// The heap, between the image and the program break.
    Heap,
    /// The stack, which gets memory as it grows.
    Stack,
    /// Memory that the program mapped.
    Anon,
    /// A device's registers: no memory, never copied.
    Device,
}

/// A range of addresses that the program may use.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Area {
    pub(crate) start: u64,
    pub(crate) end: u64,
    /// `PROT_*` bits.
    pub(crate) prot: u64,
    pub(crate) kind: Kind,
}

impl Area {
    const NONE: Area = Area {
        start: 0,
        end: 0,
        prot: 0,
        kind: Kind::Anon,
    };

    fn contains(&self, addr: u64) -> bool {
        (self.start..self.end).contains(&addr)
    }
}

/// The most areas one address space has.
const MAX_AREAS: usize = 96;

/// What the server knows about one address space.
#[derive(Clone, Copy)]
pub(crate) struct Space {
    /// The root frame: the address space's name; 0 if the record is free.
    pub(crate) root: u64,
    /// Whether it runs a system server (whose faults get memory from the reserve).
    pub(crate) privileged: bool,
    /// Where the heap starts (the page above the image).
    pub(crate) brk_start: u64,
    /// The program break.
    pub(crate) brk: u64,
    areas: [Area; MAX_AREAS],
    count: usize,
}

impl Space {
    /// A free record.
    pub(crate) const FREE: Space = Space {
        root: 0,
        privileged: false,
        brk_start: 0,
        brk: 0,
        areas: [Area::NONE; MAX_AREAS],
        count: 0,
    };

    /// A record for the new, empty address space `root`.
    pub(crate) fn new(root: u64, privileged: bool) -> Space {
        Space {
            root,
            privileged,
            ..Space::FREE
        }
    }

    /// The areas, lowest first.
    pub(crate) fn areas(&self) -> &[Area] {
        &self.areas[..self.count]
    }

    /// The area that `addr` lies in.
    pub(crate) fn find(&self, addr: u64) -> Option<Area> {
        self.areas().iter().copied().find(|a| a.contains(addr))
    }

    /// Whether no area overlaps `[start, end)`.
    pub(crate) fn is_free(&self, start: u64, end: u64) -> bool {
        !self.areas().iter().any(|a| a.start < end && start < a.end)
    }

    /// Adds `area`, which overlaps no other one, merging it with neighbours of the same kind
    /// and protection.
    pub(crate) fn insert(&mut self, area: Area) -> Result<(), i64> {
        let at = self
            .areas()
            .iter()
            .position(|a| a.start >= area.end)
            .unwrap_or(self.count);
        if self.count == MAX_AREAS {
            return Err(-ENOMEM);
        }
        self.areas.copy_within(at..self.count, at + 1);
        self.areas[at] = area;
        self.count += 1;
        self.merge();
        Ok(())
    }

    /// Merges neighbours of the same kind and protection that touch.
    fn merge(&mut self) {
        let mut i = 1;
        while i < self.count {
            let (a, b) = (self.areas[i - 1], self.areas[i]);
            if a.end == b.start && a.kind == b.kind && a.prot == b.prot && a.kind != Kind::Device {
                self.areas[i - 1].end = b.end;
                self.areas.copy_within(i + 1..self.count, i);
                self.count -= 1;
            } else {
                i += 1;
            }
        }
    }

    /// Makes `[start, end)` a boundary of areas: splits the areas that straddle `start` or
    /// `end`. Fails without a record for the split.
    fn split_at(&mut self, start: u64, end: u64) -> Result<(), i64> {
        for cut in [start, end] {
            let Some(i) = self
                .areas()
                .iter()
                .position(|a| a.start < cut && cut < a.end)
            else {
                continue;
            };
            if self.count == MAX_AREAS {
                return Err(-ENOMEM);
            }
            self.areas.copy_within(i..self.count, i + 1);
            self.count += 1;
            self.areas[i].end = cut;
            self.areas[i + 1].start = cut;
        }
        Ok(())
    }

    /// Removes whatever areas cover `[start, end)` (cutting the ones that reach beyond).
    pub(crate) fn remove(&mut self, start: u64, end: u64) -> Result<(), i64> {
        self.split_at(start, end)?;
        let mut i = 0;
        while i < self.count {
            let a = self.areas[i];
            if start <= a.start && a.end <= end {
                self.areas.copy_within(i + 1..self.count, i);
                self.count -= 1;
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    /// Whether areas cover every page of `[start, end)`.
    pub(crate) fn covers(&self, start: u64, end: u64) -> bool {
        let mut at = start;
        for a in self.areas() {
            if a.start <= at && at < a.end {
                at = a.end;
            }
        }
        at >= end
    }

    /// Gives the areas of `[start, end)`, which areas cover, protection `prot`.
    pub(crate) fn protect(&mut self, start: u64, end: u64, prot: u64) -> Result<(), i64> {
        self.split_at(start, end)?;
        for a in self.areas[..self.count].iter_mut() {
            if start <= a.start && a.end <= end {
                a.prot = prot;
            }
        }
        self.merge();
        Ok(())
    }

    /// Changes the end of the area that ends at `old_end` (the heap) to `new_end`.
    pub(crate) fn resize(&mut self, old_end: u64, new_end: u64) {
        if let Some(a) = self.areas[..self.count]
            .iter_mut()
            .find(|a| a.end == old_end)
        {
            a.end = new_end;
        }
        self.areas[..self.count].sort_unstable_by_key(|a| a.start);
    }

    /// Where `len` bytes (a multiple of the page size) fit among the mappings: the lowest free
    /// range of the mappings' region, with a free page after it (and after the area before).
    pub(crate) fn find_gap(&self, len: u64) -> Option<u64> {
        let mut candidate = layout::MMAP_BASE;
        for a in self.areas() {
            if a.end + PAGE <= candidate {
                continue;
            }
            if a.start >= candidate.checked_add(len)?.checked_add(PAGE)? {
                break;
            }
            candidate = candidate.max(a.end + PAGE);
        }
        (candidate.checked_add(len)? <= layout::MMAP_END).then_some(candidate)
    }
}
