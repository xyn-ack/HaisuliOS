// SPDX-License-Identifier: MIT

//! Virtual memory: address spaces, their page tables, and every access to user memory.
//!
//! What an address space holds is the memory server's decision: where a program's image, its
//! stack and its other mappings go, which frame backs each page, and when. This module does what
//! needs the page tables, on the memory server's behalf (see [`crate::memory`], its system calls):
//! it makes an address space from a root frame, maps frames and device registers, unmaps pages
//! and changes their protection (making every CPU forget the old translations, see
//! [`crate::tlb`]), reports what is mapped, and takes an address space apart once nothing uses
//! it. Every page table comes from the memory server too (a *spare* frame it passes along), and
//! goes back to it with the address space. The frame table ([`crate::frames`]) checks all of it:
//! only the memory server's frames are ever mapped into user space.
//!
//! User space is `[USER_BASE, USER_LIMIT)` on every architecture; the kernel's half is the
//! architecture's business. The page tables are the architecture's ([`PageTables`]): this
//! module walks them generically (a root table and the levels below it), and the architecture
//! encodes the entries. User space is mapped with 4 KiB pages only.
//!
//! Page tables and user pages are frames of RAM, read and written through [`crate::arch::phys`].
//! User memory is only ever reached through the page tables of its address space (never by
//! dereferencing a user pointer), which also checks that it is mapped, user-accessible and, for
//! writes, writable. The kernel reaches a page under its address space's lock, which unmapping
//! takes too: so its frame cannot be freed, and reused, while the kernel copies to or from it.
//!
//! The kernel itself builds one address space, at boot: the memory server's ([`boot_space`]).

use crate::arch::{phys, PageTables, Paging, Prot};
use crate::frames::{self, Use, PAGE_SIZE};
use crate::sync::{Guard, Lock};
use crate::tlb;
use core::ops::Range;
use haisuli_abi::errno::{EACCES, EEXIST, EFAULT, EINVAL, ENOMEM};
use haisuli_abi::mman::{VM_DEVICE, VM_EXEC, VM_USER, VM_WRITE};

/// The bits of an address below its page: the offset in the page.
const PAGE_OFFSET: u64 = PAGE_SIZE - 1;
/// Entries per page table, at every level.
const TABLE_ENTRIES: usize = 1 << Paging::INDEX_BITS;
/// Bytes per page-table entry.
const ENTRY_SIZE: u64 = size_of::<u64>() as u64;
/// The level of the tables whose entries map pages.
const PAGE_LEVEL: usize = Paging::LEVELS - 1;
const _: () = assert!(
    1 << Paging::PAGE_SHIFT == PAGE_SIZE,
    "the architecture's pages"
);

pub(crate) const USER_BASE: u64 = haisuli_abi::USER_BASE;
pub(crate) const USER_LIMIT: u64 = haisuli_abi::USER_LIMIT;
const _: () = assert!(
    USER_BASE >= (Paging::USER_ROOT_ENTRIES.start as u64) << shift(0)
        && USER_LIMIT <= (Paging::USER_ROOT_ENTRIES.end as u64) << shift(0),
    "user space lies in the root entries for it"
);

/// An address space: the physical address of its root page table, which names it.
///
/// Only this module makes them, so every one (but [`AddressSpace::NONE`]) is a root that was
/// prepared here, or the kernel's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct AddressSpace(u64);

impl AddressSpace {
    /// No address space: what an unused task record holds. Never switched to or walked.
    pub(crate) const NONE: AddressSpace = AddressSpace(0);

    /// The address space with no user pages, for a CPU that runs no thread.
    pub(crate) fn kernel() -> AddressSpace {
        AddressSpace(Paging::kernel_root())
    }

    /// The address space whose root is frame `root`, if there is one.
    pub(crate) fn from_root(root: u64) -> Option<AddressSpace> {
        (frames::state(root) == Use::Root).then_some(AddressSpace(root))
    }

    /// Its root frame: its name, for the memory server.
    pub(crate) fn root(self) -> u64 {
        self.0
    }
}

/// Locks for the page tables of address spaces: [`SPACE_LOCKS`] of them, shared by the spaces
/// whose roots have the same frame number modulo that.
///
/// A change to an address space's page tables happens under its lock, and so does every access
/// of the kernel to one of its pages (the walk that finds the frame, and the copy). The hardware
/// walks the tables without the lock: entries are changed with single writes, and what it may
/// have cached is invalidated ([`crate::tlb`]) before a frame may be used elsewhere.
///
/// Two spaces may share a lock. Only [`lock_both`] takes two locks at once, always the lower one
/// first, so that two CPUs never wait for each other's.
static LOCKS: [Lock<()>; SPACE_LOCKS] = [const { Lock::new(()) }; SPACE_LOCKS];
const SPACE_LOCKS: usize = 32;

/// The index of the lock of `space` in [`LOCKS`].
fn lock_index(space: AddressSpace) -> usize {
    (space.0 / PAGE_SIZE) as usize % SPACE_LOCKS
}

fn lock(space: AddressSpace) -> Guard<'static, ()> {
    LOCKS[lock_index(space)].lock()
}

/// Takes the locks of both `a` and `b`, or the one that they share.
fn lock_both(a: AddressSpace, b: AddressSpace) -> (Guard<'static, ()>, Option<Guard<'static, ()>>) {
    let (a, b) = (lock_index(a), lock_index(b));
    let first = LOCKS[a.min(b)].lock();
    (first, (a != b).then(|| LOCKS[a.max(b)].lock()))
}

/// The protection of a user mapping with the `mmap` protection `prot`: readable by user mode
/// unless `PROT_NONE`, never executable unless asked.
pub(crate) fn user_prot(prot: u64) -> Prot {
    use haisuli_abi::mman::{PROT_EXEC, PROT_READ, PROT_WRITE};
    Prot {
        user: prot & (PROT_READ | PROT_WRITE | PROT_EXEC) != 0,
        write: prot & PROT_WRITE != 0,
        exec: prot & PROT_EXEC != 0,
    }
}

fn entry(table: u64, i: usize) -> u64 {
    phys::read_u64(table + ENTRY_SIZE * i as u64)
}

fn set_entry(table: u64, i: usize, v: u64) {
    phys::write_u64(table + ENTRY_SIZE * i as u64, v)
}

/// The lowest address bit that the tables at `level` translate.
const fn shift(level: usize) -> u32 {
    Paging::PAGE_SHIFT + Paging::INDEX_BITS * (PAGE_LEVEL - level) as u32
}

/// The index of `virt` in a table at `level`.
fn idx(virt: u64, level: usize) -> usize {
    ((virt >> shift(level)) as usize) & (TABLE_ENTRIES - 1)
}

/// Whether `virt` is a page-aligned user address.
fn is_user_page(virt: u64) -> bool {
    (USER_BASE..USER_LIMIT).contains(&virt) && virt & PAGE_OFFSET == 0
}

/// This CPU's address space: the running thread's.
pub(crate) fn current() -> AddressSpace {
    AddressSpace(tlb::active())
}

/// Makes `space` this CPU's address space (unless it is already).
pub(crate) fn switch(space: AddressSpace) {
    tlb::switch(space.0);
}

// ---- Building page tables ---------------------------------------------------------------------

/// Why a page could not be mapped.
enum MapError {
    /// A page table is missing, and there is no frame for it.
    NoTable,
    /// A page is mapped there already.
    Exists,
}

/// The page-level table that maps `virt` in `space`, making the missing tables on the way with
/// frames from `new_table` (which takes them from the frame table). Call with the space's lock
/// held.
fn page_table_for(
    space: AddressSpace,
    virt: u64,
    new_table: &mut impl FnMut() -> Option<u64>,
) -> Result<u64, MapError> {
    let mut t = space.0;
    for lvl in 0..PAGE_LEVEL {
        let e = entry(t, idx(virt, lvl));
        t = if Paging::is_present(e) {
            Paging::target(e)
        } else {
            let f = new_table().ok_or(MapError::NoTable)?;
            phys::zero(f, PAGE_SIZE as usize);
            set_entry(t, idx(virt, lvl), Paging::table_entry(f));
            f
        };
    }
    Ok(t)
}

/// The page-level table that maps `virt` in `space`, if there is one. Call with the space's
/// lock held.
fn existing_page_table(space: AddressSpace, virt: u64) -> Option<u64> {
    let mut t = space.0;
    for lvl in 0..PAGE_LEVEL {
        let e = entry(t, idx(virt, lvl));
        if !Paging::is_present(e) {
            return None;
        }
        t = Paging::target(e);
    }
    Some(t)
}

/// Takes page tables from the memory server's `spares`, zeroing each word it takes.
fn from_spares(spares: &mut [u64]) -> impl FnMut() -> Option<u64> + '_ {
    move || {
        let slot = spares
            .iter_mut()
            .find(|f| **f != 0 && frames::take_table(**f))?;
        Some(core::mem::take(slot))
    }
}

// ---- The memory server's address spaces ----------------------------------------------------------

/// Makes free frame `root` the root of a new, empty address space.
pub(crate) fn space_new(root: u64) -> Result<AddressSpace, i64> {
    if !frames::take_root(root) {
        return Err(-EINVAL);
    }
    phys::zero(root, PAGE_SIZE as usize);
    Paging::init_root(root);
    Ok(AddressSpace(root))
}

/// Maps `frames` at the pages from `virt` on in `space`, with `prot`; zeroes each first if
/// `zero` (then it must be free). Page tables come from `spares`.
///
/// Returns how many pages it mapped; if none, why not (`-ENOMEM`: no spare for a page table).
pub(crate) fn map(
    space: AddressSpace,
    virt: u64,
    frames: &[u64],
    prot: Prot,
    zero: bool,
    spares: &mut [u64],
) -> Result<usize, i64> {
    if prot.write && prot.exec {
        return Err(-EACCES);
    }
    let mut mapped = 0;
    let mut failure = 0;
    let mut new_table = from_spares(spares);
    for (i, &frame) in frames.iter().enumerate() {
        let va = virt.wrapping_add(i as u64 * PAGE_SIZE);
        if !is_user_page(va) {
            failure = -EINVAL;
            break;
        }
        // The frame first: only the memory server's own, which nothing maps yet if it is to be
        // zeroed (nothing could then see it change).
        if !frames::map_ref(frame, zero) {
            failure = -EINVAL;
            break;
        }
        if zero {
            phys::zero(frame, PAGE_SIZE as usize);
        }
        let serialised = lock(space);
        let installed = page_table_for(space, va, &mut new_table).and_then(|t| {
            if Paging::is_present(entry(t, idx(va, PAGE_LEVEL))) {
                return Err(MapError::Exists);
            }
            set_entry(t, idx(va, PAGE_LEVEL), Paging::page_entry(frame, prot));
            Ok(())
        });
        drop(serialised);
        if let Err(e) = installed {
            frames::unmap_ref(frame);
            failure = match e {
                MapError::NoTable => -ENOMEM,
                MapError::Exists => -EEXIST,
            };
            break;
        }
        mapped += 1;
    }
    Paging::sync_tables();
    if mapped == 0 && !frames.is_empty() {
        Err(failure)
    } else {
        Ok(mapped)
    }
}

/// Maps `pages` pages of device registers at physical `regs` (page aligned) at `virt` in
/// `space`, for its task's own use; page tables come from `spares`. Returns how many it mapped.
///
/// Only for a device that the machine describes (see [`crate::device`]): its registers are not
/// memory, so they have no record in the frame table, and are never listed as freed.
pub(crate) fn map_device(
    space: AddressSpace,
    virt: u64,
    regs: u64,
    pages: u64,
    spares: &mut [u64],
) -> Result<usize, i64> {
    let prot = Prot {
        user: true,
        write: true,
        exec: false,
    };
    let mut mapped = 0;
    let mut failure = 0;
    let mut new_table = from_spares(spares);
    for i in 0..pages {
        let va = virt.wrapping_add(i * PAGE_SIZE);
        if !is_user_page(va) {
            failure = -EINVAL;
            break;
        }
        let serialised = lock(space);
        let installed = page_table_for(space, va, &mut new_table).and_then(|t| {
            if Paging::is_present(entry(t, idx(va, PAGE_LEVEL))) {
                return Err(MapError::Exists);
            }
            let e = Paging::device_entry(regs + i * PAGE_SIZE, prot);
            set_entry(t, idx(va, PAGE_LEVEL), e);
            Ok(())
        });
        drop(serialised);
        if let Err(e) = installed {
            failure = match e {
                MapError::NoTable => -ENOMEM,
                MapError::Exists => -EEXIST,
            };
            break;
        }
        mapped += 1;
    }
    Paging::sync_tables();
    if mapped == 0 && pages > 0 {
        Err(failure)
    } else {
        Ok(mapped)
    }
}

/// Unmaps the mapped pages among the `count` from `virt` on in `space` (`count` at most
/// `freed.len()`); writes the frames that became free to `freed` and returns how many.
///
/// Every CPU has forgotten the pages before a frame is counted free.
pub(crate) fn unmap(space: AddressSpace, virt: u64, count: usize, freed: &mut [u64]) -> usize {
    let count = count.min(freed.len());
    let mut taken = 0;
    {
        let _serialised = lock(space);
        for i in 0..count as u64 {
            let va = virt.wrapping_add(i * PAGE_SIZE);
            if !is_user_page(va) {
                break;
            }
            let Some(t) = existing_page_table(space, va) else {
                continue;
            };
            let e = entry(t, idx(va, PAGE_LEVEL));
            if !Paging::is_present(e) {
                continue;
            }
            set_entry(t, idx(va, PAGE_LEVEL), 0);
            if !Paging::is_device(e) {
                freed[taken] = Paging::target(e);
                taken += 1;
            }
        }
    }
    tlb::shootdown(space.0);
    let mut n = 0;
    for i in 0..taken {
        if frames::unmap_ref(freed[i]) {
            freed[n] = freed[i];
            n += 1;
        }
    }
    n
}

/// Changes the protection of the mapped pages among the `count` from `virt` on in `space` to
/// `prot`; returns how many. Every CPU has forgotten the old protection when it returns.
pub(crate) fn protect(space: AddressSpace, virt: u64, count: u64, prot: Prot) -> Result<u64, i64> {
    if prot.write && prot.exec {
        return Err(-EACCES);
    }
    let mut changed = 0;
    {
        let _serialised = lock(space);
        for i in 0..count {
            let va = virt.wrapping_add(i * PAGE_SIZE);
            if !is_user_page(va) {
                break;
            }
            let Some(t) = existing_page_table(space, va) else {
                continue;
            };
            let e = entry(t, idx(va, PAGE_LEVEL));
            if !Paging::is_present(e) || Paging::is_device(e) {
                continue;
            }
            set_entry(
                t,
                idx(va, PAGE_LEVEL),
                Paging::page_entry(Paging::target(e), prot),
            );
            changed += 1;
        }
    }
    if changed > 0 {
        tlb::shootdown(space.0);
    }
    Ok(changed)
}

/// What a page entry says, for the memory server: the frame and the `VM_*` bits.
fn describe(e: u64) -> u64 {
    let prot = Paging::page_prot(e);
    let mut flags = 0;
    if prot.write {
        flags |= VM_WRITE;
    }
    if prot.exec {
        flags |= VM_EXEC;
    }
    if prot.user {
        flags |= VM_USER;
    }
    if Paging::is_device(e) {
        flags |= VM_DEVICE;
    }
    Paging::target(e) | flags
}

/// Entries of a page table that a scan reads in one go.
const SCAN: usize = 32;
const _: () = assert!(TABLE_ENTRIES.is_multiple_of(SCAN));

/// The mapped pages of a range of an address space, lowest first: `(address, page entry)`.
///
/// Make it, and use it, with the space's lock held.
struct MappedPages {
    space: AddressSpace,
    /// The page to look at next, and the end of the range.
    next: u64,
    end: u64,
    /// The entries of the `loaded` pages from `first` on.
    entries: [u64; SCAN],
    first: u64,
    loaded: usize,
}

impl MappedPages {
    /// The mapped pages of `[from, to)` in `space`, as far as that is user space.
    fn new(space: AddressSpace, from: u64, to: u64) -> MappedPages {
        let from = from.max(USER_BASE) & !PAGE_OFFSET;
        MappedPages {
            space,
            next: from,
            end: to.min(USER_LIMIT),
            entries: [0; SCAN],
            first: from,
            loaded: 0,
        }
    }

    /// Reads the entries from `next` on, up to [`SCAN`] of them from one table; or skips the
    /// addresses of a table that is missing.
    fn load(&mut self) {
        let mut t = self.space.0;
        for lvl in 0..PAGE_LEVEL {
            let e = entry(t, idx(self.next, lvl));
            if !Paging::is_present(e) {
                let span = 1u64 << shift(lvl);
                self.next = (self.next & !(span - 1)).saturating_add(span);
                return;
            }
            t = Paging::target(e);
        }
        let i = idx(self.next, PAGE_LEVEL);
        let wanted = (self.end - self.next).div_ceil(PAGE_SIZE);
        self.first = self.next;
        self.loaded = wanted.min((SCAN - i % SCAN) as u64) as usize;
        phys::read_words(t + ENTRY_SIZE * i as u64, &mut self.entries[..self.loaded]);
    }
}

impl Iterator for MappedPages {
    type Item = (u64, u64);

    fn next(&mut self) -> Option<(u64, u64)> {
        while self.next < self.end {
            let at = (self.next - self.first) / PAGE_SIZE;
            if at >= self.loaded as u64 {
                self.load();
                continue;
            }
            let (va, e) = (self.next, self.entries[at as usize]);
            self.next += PAGE_SIZE;
            if Paging::is_present(e) {
                return Some((va, e));
            }
        }
        None
    }
}

/// Writes the mapped pages of `[from, to)` in `space` to `out`, as `[address, mapping]` pairs,
/// lowest first; returns how many.
pub(crate) fn mappings(space: AddressSpace, from: u64, to: u64, out: &mut [[u64; 2]]) -> usize {
    let _serialised = lock(space);
    let mut n = 0;
    for (slot, (va, e)) in out.iter_mut().zip(MappedPages::new(space, from, to)) {
        *slot = [va, describe(e)];
        n += 1;
    }
    n
}

/// Copies the memory mapped in `[virt, end)` of `from` to the same addresses of `to`, with the
/// same protection, into free frames from `list`, which the page tables that `to` needs come from
/// too; zeroes the words of `list` that it takes.
///
/// Returns the address to go on from: `end`, or the first page that `list` had no frame left for.
///
/// It keeps both address spaces locked throughout, which `list` bounds: another CPU that changes
/// one of them, or copies to or from its memory, waits.
pub(crate) fn copy_pages(
    from: AddressSpace,
    to: AddressSpace,
    virt: u64,
    end: u64,
    list: &mut [u64],
) -> Result<u64, i64> {
    if from == to {
        return Err(-EINVAL);
    }
    let mut unused = list.iter_mut().filter(|f| **f != 0);
    // The next frame that `claim` gets from the frame table.
    let mut take = |claim: fn(u64) -> bool| unused.find(|f| claim(**f)).map(core::mem::take);
    let _serialised = lock_both(from, to);
    // The page-level table of `to` in use, and the addresses it maps.
    let mut current = None;
    let mut stopped = Ok(end);
    for (va, e) in MappedPages::new(from, virt, end) {
        if Paging::is_device(e) {
            continue;
        }
        let span = va >> shift(PAGE_LEVEL - 1);
        let table = match current {
            Some((s, table)) if s == span => table,
            _ => match page_table_for(to, va, &mut || take(frames::take_table)) {
                Ok(table) => {
                    current = Some((span, table));
                    table
                }
                Err(_) => {
                    stopped = Ok(va);
                    break;
                }
            },
        };
        if Paging::is_present(entry(table, idx(va, PAGE_LEVEL))) {
            stopped = Err(-EEXIST);
            break;
        }
        let Some(frame) = take(|f| frames::map_ref(f, true)) else {
            stopped = Ok(va);
            break;
        };
        phys::copy(frame, Paging::target(e), PAGE_SIZE as usize);
        set_entry(
            table,
            idx(va, PAGE_LEVEL),
            Paging::page_entry(frame, Paging::page_prot(e)),
        );
    }
    Paging::sync_tables();
    stopped
}

/// Takes address space `space` apart, which nothing uses: unmaps its pages and frees its page
/// tables, writing the frames that became free to `freed`; returns how many.
///
/// It stops when `freed` is full, and goes on from there the next time. The root comes last: the
/// space is gone once it is listed.
pub(crate) fn destroy(space: AddressSpace, freed: &mut [u64]) -> usize {
    // Before a frame is free: a CPU may still have translations from when it used the space.
    tlb::forget_unused(space.0, None);
    let _serialised = lock(space);
    let mut n = 0;
    let root = space.0;
    if !destroy_entries(root, Paging::USER_ROOT_ENTRIES, 0, freed, &mut n) {
        return n;
    }
    if n == freed.len() {
        return n;
    }
    frames::release_table(root);
    freed[n] = root;
    n + 1
}

/// Empties the `entries` of the table at `table`, at `level`, and frees what they map; returns
/// whether it is done (rather than stopped because `freed` is full).
fn destroy_entries(
    table: u64,
    entries: Range<usize>,
    level: usize,
    freed: &mut [u64],
    n: &mut usize,
) -> bool {
    for first in entries.clone().step_by(SCAN) {
        let mut chunk = [0u64; SCAN];
        let chunk = &mut chunk[..SCAN.min(entries.end - first)];
        phys::read_words(table + ENTRY_SIZE * first as u64, chunk);
        for (i, &e) in (first..).zip(chunk.iter()) {
            if !Paging::is_present(e) {
                continue;
            }
            if *n == freed.len() {
                return false;
            }
            if level == PAGE_LEVEL {
                if !Paging::is_device(e) && frames::unmap_ref(Paging::target(e)) {
                    freed[*n] = Paging::target(e);
                    *n += 1;
                }
            } else if !destroy_table(Paging::target(e), level + 1, freed, n) {
                return false;
            }
            set_entry(table, i, 0);
        }
    }
    true
}

/// [`destroy`] below the root: empties the table at `table`, at `level`, and frees it; returns
/// whether it is gone.
fn destroy_table(table: u64, level: usize, freed: &mut [u64], n: &mut usize) -> bool {
    if !destroy_entries(table, 0..TABLE_ENTRIES, level, freed, n) || *n == freed.len() {
        return false;
    }
    frames::release_table(table);
    freed[*n] = table;
    *n += 1;
    true
}

// ---- The kernel's own address space: the memory server's, at boot -----------------------------

/// Makes an empty address space at boot, with a frame of the kernel's own taking.
pub(crate) fn boot_space() -> Option<AddressSpace> {
    let root = frames::boot_take(Use::Root)?;
    Paging::init_root(root);
    Some(AddressSpace(root))
}

/// Maps fresh pages at boot covering `[virt, virt + size)` in `space`, with frames of the
/// kernel's own taking, which then become the memory server's (mapped).
///
/// `data` is placed at `virt` (which need not be page aligned); the rest is zero. Fails if out
/// of memory or if a page is already mapped.
pub(crate) fn boot_map(
    space: AddressSpace,
    virt: u64,
    size: u64,
    data: &[u8],
    prot: Prot,
) -> Result<(), ()> {
    let end = virt.checked_add(size).ok_or(())?;
    if (data.len() as u64) > size {
        return Err(());
    }
    let data_end = virt + data.len() as u64;
    let mut page = virt & !PAGE_OFFSET;
    let mut new_table = || frames::boot_take(Use::Table);
    while page < end {
        if !is_user_page(page) {
            return Err(());
        }
        let f = frames::boot_take(Use::Mapped(1)).ok_or(())?;
        // Part of `data` that falls into this page.
        let lo = page.max(virt);
        let hi = (page + PAGE_SIZE).min(data_end);
        if lo < hi {
            phys::write(
                f + (lo - page),
                &data[(lo - virt) as usize..(hi - virt) as usize],
            );
        }
        let t = page_table_for(space, page, &mut new_table).map_err(|_| ())?;
        if Paging::is_present(entry(t, idx(page, PAGE_LEVEL))) {
            return Err(());
        }
        set_entry(t, idx(page, PAGE_LEVEL), Paging::page_entry(f, prot));
        page += PAGE_SIZE;
    }
    Ok(())
}

// ---- Access to user memory ----------------------------------------------------------------------

/// The physical address of user address `va` in `space`, if the page is mapped user memory
/// (writable, if `write`). Call with the space's lock held, and use the address only under it.
///
/// Device registers are not memory: they are never found.
#[inline(always)] // The walk is most of what a small copy costs.
fn user_address(space: AddressSpace, va: u64, write: bool) -> Option<u64> {
    if !(USER_BASE..USER_LIMIT).contains(&va) {
        return None; // The kernel's half is not walked here.
    }
    let t = existing_page_table(space, va)?;
    let e = entry(t, idx(va, PAGE_LEVEL));
    if !Paging::is_present(e) || Paging::is_device(e) {
        return None;
    }
    let prot = Paging::page_prot(e);
    if !prot.user || (write && !prot.write) {
        return None;
    }
    Some(Paging::target(e) | (va & PAGE_OFFSET))
}

/// Calls `f` with the physical address of user address `va` in `space` (see [`user_address`]),
/// under the space's lock; `None` if there is none.
fn with_page<R>(space: AddressSpace, va: u64, write: bool, f: impl FnOnce(u64) -> R) -> Option<R> {
    let _serialised = lock(space);
    user_address(space, va, write).map(f)
}

/// The first page of `[ptr, ptr + len)` in `space` that is not mapped user memory (writable if
/// `write`), if any; `Err` if the range is not in user space at all.
pub(crate) fn first_missing(
    space: AddressSpace,
    ptr: u64,
    len: u64,
    write: bool,
) -> Result<Option<u64>, ()> {
    if len == 0 {
        return Ok(None);
    }
    let end = ptr.checked_add(len).ok_or(())?;
    if ptr < USER_BASE || end > USER_LIMIT {
        return Err(());
    }
    let mut page = ptr & !PAGE_OFFSET;
    while page < end {
        if with_page(space, page, write, |_| ()).is_none() {
            return Ok(Some(page));
        }
        page += PAGE_SIZE;
    }
    Ok(None)
}

/// Bytes from `va` to the end of its page.
fn page_rest(va: u64) -> u64 {
    PAGE_SIZE - (va & (PAGE_SIZE - 1))
}

/// Copies `src` to user memory at `dst` in address space `space`; `false` if part of it is not
/// mapped and writable (then what came before may have been written).
pub(crate) fn copy_to_user(space: AddressSpace, dst: u64, src: &[u8]) -> bool {
    let mut done = 0;
    while done < src.len() {
        let Some(va) = dst.checked_add(done as u64) else {
            return false;
        };
        let n = (page_rest(va) as usize).min(src.len() - done);
        let chunk = &src[done..done + n];
        if with_page(space, va, true, |pa| phys::write(pa, chunk)).is_none() {
            return false;
        }
        done += n;
    }
    true
}

/// Fills `dst` from user memory at `src` in address space `space`; `false` if part of it is
/// not mapped.
pub(crate) fn copy_from_user(space: AddressSpace, src: u64, dst: &mut [u8]) -> bool {
    let mut done = 0;
    while done < dst.len() {
        let Some(va) = src.checked_add(done as u64) else {
            return false;
        };
        let n = (page_rest(va) as usize).min(dst.len() - done);
        let chunk = &mut dst[done..done + n];
        if with_page(space, va, false, |pa| phys::read(pa, chunk)).is_none() {
            return false;
        }
        done += n;
    }
    true
}

/// Copies `len` bytes of user memory from one address space to another; `false` if part of
/// either range is not mapped (writable, for `dst`; then what came before may have been written).
///
/// It copies straight from frame to frame, as much at a time as lies in one page on both sides,
/// under the locks of both address spaces.
pub(crate) fn copy_user_to_user(
    dst_space: AddressSpace,
    dst: u64,
    src_space: AddressSpace,
    src: u64,
    len: u64,
) -> bool {
    let mut done = 0;
    while done < len {
        let (Some(s), Some(d)) = (src.checked_add(done), dst.checked_add(done)) else {
            return false;
        };
        let n = (len - done).min(page_rest(s)).min(page_rest(d));
        let _serialised = lock_both(src_space, dst_space);
        let (Some(from), Some(to)) = (
            user_address(src_space, s, false),
            user_address(dst_space, d, true),
        ) else {
            return false;
        };
        phys::copy(to, from, n as usize);
        done += n;
    }
    true
}

/// Fills free `frame` with the `len` bytes at user address `src` in `space`, at `offset` (within
/// the page), and zeros before and after them.
pub(crate) fn frame_fill(
    frame: u64,
    offset: u64,
    space: AddressSpace,
    src: u64,
    len: u64,
) -> Result<(), i64> {
    let end = offset + len;
    if end > PAGE_SIZE || frames::state(frame) != Use::Free {
        return Err(-EINVAL);
    }
    phys::zero(frame, offset as usize);
    let mut done = 0;
    while done < len {
        let va = src.checked_add(done).ok_or(-EFAULT)?;
        let n = (len - done).min(page_rest(va));
        let to = frame + offset + done;
        with_page(space, va, false, |pa| phys::copy(to, pa, n as usize)).ok_or(-EFAULT)?;
        done += n;
    }
    phys::zero(frame + end, (PAGE_SIZE - end) as usize);
    Ok(())
}
