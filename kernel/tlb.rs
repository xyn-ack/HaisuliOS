// SPDX-License-Identifier: MIT

//! TLB shootdown: making every CPU forget translations that are no longer true.
//!
//! A CPU caches the translations of the address space it runs in. Adding a mapping needs
//! nothing (a missing translation is never cached), but when a page is unmapped, or its
//! protection is reduced, every CPU that may have cached it must forget it before the page's
//! frame can be used for anything else (the memory server may reuse it at once): otherwise a
//! thread on that CPU could still reach it.
//!
//! Only the CPUs that use the address space right now can have its translations: switching to
//! another address space forgets the old one's (there are no address space ids yet). So when
//! no other CPU uses it, which is the usual case (the memory server unmaps pages of a process
//! whose thread waits for it), this CPU forgets them, if it has them, and that is all. Otherwise,
//! on arm64 one instruction reaches every CPU ([`PageTables::BROADCAST_INVALIDATION`]); on x86
//! each CPU must invalidate its own translations, so [`shootdown`] interrupts the CPUs that use
//! the address space (the reschedule IPI), and waits until each has done so ([`poll`]) or has
//! switched to another address space, which forgets the old one's translations anyway.
//!
//! Kernel code runs with interrupts disabled, so a CPU that waits for a lock, or for another
//! CPU, would never take that interrupt: every such wait calls [`poll`] instead (see
//! [`crate::sync::Lock`]), and so does the interrupt handler. That also keeps two CPUs that
//! shoot down at once from waiting for each other forever.

use crate::arch::percpu::{self, MAX_CPUS};
use crate::arch::{Cpu, CpuInterrupts, PageTables, Paging};
use core::hint::spin_loop;
use core::sync::atomic::{fence, AtomicU64, Ordering};

/// The address space (its root) each CPU uses.
static ACTIVE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Invalidations asked of each CPU, counted.
static REQUESTED: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Invalidations each CPU has done, counted.
static DONE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Records that this CPU is about to use address space `root` (before it switches to it).
///
/// A shootdown that misses the new value happened before: the switch forgets what it changed.
pub(crate) fn activate(root: u64) {
    ACTIVE[percpu::index()].store(root, Ordering::SeqCst);
}

/// The address space (its root) that this CPU uses.
pub(crate) fn active() -> u64 {
    ACTIVE[percpu::index()].load(Ordering::Relaxed)
}

/// Makes every CPU forget the translations of address space `root` whose page tables changed
/// before (an unmapping or a reduced protection), and waits until they have.
pub(crate) fn shootdown(root: u64) {
    Paging::sync_tables();
    // The page-table writes come before looking at which CPUs use the space (see `activate`).
    fence(Ordering::SeqCst);
    let me = percpu::index();
    if ACTIVE[me].load(Ordering::SeqCst) == root {
        Paging::invalidate_local();
    }
    let others = (0..MAX_CPUS).any(|c| c != me && ACTIVE[c].load(Ordering::SeqCst) == root);
    if !others {
        return;
    }
    if Paging::BROADCAST_INVALIDATION {
        Paging::invalidate_everywhere();
        return;
    }
    let mut asked = [0u64; MAX_CPUS];
    for cpu in (0..MAX_CPUS).filter(|&c| c != me) {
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

/// Does what other CPUs asked of this one: forgets its translations if asked to.
///
/// Called wherever a CPU waits with interrupts disabled, and by the interrupt handler.
pub(crate) fn poll() {
    let me = percpu::index();
    let requested = REQUESTED[me].load(Ordering::Acquire);
    if DONE[me].load(Ordering::Relaxed) < requested {
        Paging::invalidate_local();
        DONE[me].store(requested, Ordering::Release);
    }
}
