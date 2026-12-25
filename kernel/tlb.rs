// SPDX-License-Identifier: MIT

//! TLB shootdown: making every CPU forget translations that are no longer true.
//!
//! A CPU caches the translations of the address space it runs in. Adding a mapping needs
//! nothing (a missing translation is never cached), but when a page is unmapped, or its
//! protection is reduced, every CPU that may have cached it must forget it before the page's
//! frame can be used for anything else (the memory server may reuse it at once): otherwise a
//! thread on that CPU could still reach it.
//!
//! A CPU keeps the translations of the last few address spaces it ran in: each has an *id* there
//! (a PCID on x86_64, an ASID on arm64) that tags its translations, so that switching to a server
//! and back need not forget either's. The ids are the CPU's own: [`KNOWN`] says which address
//! space has which, and one that is not listed gets an id whose old translations are forgotten
//! first. So to make a CPU forget an address space that it does not use right now, striking it
//! off that CPU's list is enough ([`forget_unused`]), which any CPU can do. (An x86_64 CPU
//! without PCIDs lists nothing, and forgets everything at every switch.)
//!
//! What remains is the CPUs that use the address space at that moment. When no other CPU does,
//! which is the usual case (the memory server unmaps pages of a process whose thread waits for
//! it), this CPU forgets its translations, if it uses it, and that is all. Otherwise, on arm64
//! one instruction reaches every CPU ([`PageTables::BROADCAST_INVALIDATION`]); on x86 each CPU
//! must invalidate its own translations, so [`shootdown`] interrupts the CPUs that use the
//! address space (the reschedule IPI), and waits until each has done so ([`poll`]) or has
//! switched to another address space: then it is off that CPU's list, and forgotten before the
//! CPU uses it again.
//!
//! Kernel code runs with interrupts disabled, so a CPU that waits for a lock, or for another
//! CPU, would never take that interrupt: every such wait calls [`poll`] instead (see
//! [`crate::sync::Lock`]), and so does the interrupt handler. That also keeps two CPUs that
//! shoot down at once from waiting for each other forever.

use crate::arch::percpu::{self, MAX_CPUS};
use crate::arch::{Cpu, CpuInterrupts, PageTables, Paging};
use core::hint::spin_loop;
use core::sync::atomic::{fence, AtomicU64, AtomicUsize, Ordering};

/// The address space (its root) each CPU uses.
static ACTIVE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Invalidations asked of each CPU, counted.
static REQUESTED: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Invalidations each CPU has done, counted.
static DONE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// How many address spaces a CPU keeps translations of: enough for the servers, the shell and a
/// few programs.
const IDS: usize = 8;

/// The address spaces that a CPU may have translations of.
#[repr(align(64))] // A cache line of its own.
struct Known {
    /// The address space (its root) with id `i + 1`; 0 if that id is free. Only the CPU itself
    /// enters one; any CPU may strike one off.
    roots: [AtomicU64; IDS],
}

static KNOWN: [Known; MAX_CPUS] = [const {
    Known {
        roots: [const { AtomicU64::new(0) }; IDS],
    }
}; MAX_CPUS];
/// The entry of [`KNOWN`] that each CPU gives away next when none is free (round robin).
static VICTIM: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
/// CPUs with this index or above have never used an address space.
static CPUS: AtomicUsize = AtomicUsize::new(0);

/// The id of the address space with no user pages, on every CPU: there is nothing to forget.
const KERNEL_ID: u64 = 0;

/// Makes `root` this CPU's address space (unless it is already).
///
/// The order matters to a [`shootdown`] on another CPU at the same time, which changes the page
/// tables, strikes `root` off the lists, and only then looks at which CPUs use it. If this CPU
/// still finds `root` on its list, it has said before that it uses it, so the shootdown will see
/// that and wait for it; if not, this CPU forgets its old translations, after the change.
pub(crate) fn switch(root: u64) {
    let me = percpu::index();
    let old = ACTIVE[me].load(Ordering::Relaxed);
    if old == root {
        return;
    }
    if old == 0 {
        CPUS.fetch_max(me + 1, Ordering::SeqCst); // This CPU's first.
    }
    ACTIVE[me].store(root, Ordering::SeqCst);
    if !Paging::has_ids() {
        Paging::activate(root, KERNEL_ID, false);
    } else if root == Paging::kernel_root() {
        Paging::activate(root, KERNEL_ID, true);
    } else {
        let (id, known) = id_for(me, root);
        Paging::activate(root, id, known);
    }
}

/// The id of address space `root` on this CPU, `me`, and whether it had it already. If not, the
/// translations with that id are an older address space's.
fn id_for(me: usize, root: u64) -> (u64, bool) {
    let roots = &KNOWN[me].roots;
    let mut free = None;
    for (i, known) in roots.iter().enumerate() {
        match known.load(Ordering::SeqCst) {
            r if r == root => return (i as u64 + 1, true),
            0 => free = Some(i),
            _ => {}
        }
    }
    let i = free.unwrap_or_else(|| VICTIM[me].fetch_add(1, Ordering::Relaxed) % IDS);
    roots[i].store(root, Ordering::SeqCst);
    (i as u64 + 1, false)
}

/// Strikes address space `root` off the lists of the CPUs, but for CPU `except`: they forget its
/// translations before they use it again.
///
/// That is all it takes if no CPU uses it, as when it is taken apart: its frames, the root
/// included, may then become another address space's.
pub(crate) fn forget_unused(root: u64, except: Option<usize>) {
    if !Paging::has_ids() {
        return;
    }
    for cpu in cpus().filter(|&c| Some(c) != except) {
        for known in &KNOWN[cpu].roots {
            if known.load(Ordering::SeqCst) == root {
                // Unless the CPU has just given the id to another one.
                let _ = known.compare_exchange(root, 0, Ordering::SeqCst, Ordering::SeqCst);
            }
        }
    }
}

/// The CPUs that have used an address space.
fn cpus() -> core::ops::Range<usize> {
    0..CPUS.load(Ordering::SeqCst)
}

/// The address space (its root) that this CPU uses.
pub(crate) fn active() -> u64 {
    ACTIVE[percpu::index()].load(Ordering::Relaxed)
}

/// Makes every CPU forget the translations of address space `root` whose page tables changed
/// before (an unmapping or a reduced protection), and waits until they have.
pub(crate) fn shootdown(root: u64) {
    Paging::sync_tables();
    // The page-table writes come before looking at which CPUs know the space (see `switch`).
    fence(Ordering::SeqCst);
    let me = percpu::index();
    let mine = ACTIVE[me].load(Ordering::SeqCst) == root;
    if mine {
        Paging::invalidate_local();
    }
    forget_unused(root, mine.then_some(me));
    let others = cpus().any(|c| c != me && ACTIVE[c].load(Ordering::SeqCst) == root);
    if !others {
        return;
    }
    if Paging::BROADCAST_INVALIDATION {
        Paging::invalidate_everywhere();
        return;
    }
    let mut asked = [0u64; MAX_CPUS];
    for cpu in cpus().filter(|&c| c != me) {
        if ACTIVE[cpu].load(Ordering::SeqCst) == root {
            asked[cpu] = REQUESTED[cpu].fetch_add(1, Ordering::SeqCst) + 1;
            Cpu::send_reschedule(cpu);
        }
    }
    for cpu in (0..MAX_CPUS).filter(|&c| asked[c] != 0) {
        while DONE[cpu].load(Ordering::Acquire) < asked[cpu]
            && ACTIVE[cpu].load(Ordering::SeqCst) == root
        {
            poll(); // Another CPU may wait for this one at the same time.
            spin_loop();
        }
    }
}

/// Does what other CPUs asked of this one: forgets the translations of its address space if asked
/// to.
///
/// Called wherever a CPU waits with interrupts disabled, and by the interrupt handler.
pub(crate) fn poll() {
    let me = percpu::index();
    let requested = REQUESTED[me].load(Ordering::Acquire);
    if DONE[me].load(Ordering::Relaxed) < requested {
        answer(me, requested);
    }
}

/// [`poll`], when asked: rare, so it stays out of the locks, which poll.
#[cold]
fn answer(me: usize, requested: u64) {
    Paging::invalidate_local();
    DONE[me].store(requested, Ordering::Release);
}
