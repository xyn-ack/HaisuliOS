// SPDX-License-Identifier: MIT

//! CPU instructions.
//!
//! Privileged arm64 instructions and system registers, each behind a safe interface whose
//! restrictions make it safe.

use core::arch::asm;

/// Stops this CPU for good.
pub(crate) fn halt() -> ! {
    loop {
        // SAFETY: Masking every exception and waiting touches no memory.
        unsafe { asm!("msr daifset, #0xf", "wfi", options(nomem, nostack)) };
    }
}

/// Sleeps until an interrupt has been handled, with interrupts masked before and after.
///
/// `wfi` with interrupts masked still wakes up when one is pending; unmasking then takes it (the
/// `isb` makes sure that it is taken here). So one that arrives before the `wfi` is not missed.
pub(crate) fn wait_for_interrupt() {
    // SAFETY: The interrupt handlers save and restore every register (the general-purpose and
    // the FP/SIMD ones). No `nomem`: handlers change kernel state, so the compiler must not cache
    // memory across this point.
    unsafe {
        asm!(
            "wfi",
            "msr daifclr, #2",
            "isb",
            "msr daifset, #2",
            options(nostack)
        )
    };
}

/// This CPU's affinity: MPIDR_EL1's Aff3, Aff2, Aff1 and Aff0 fields, as the device tree's
/// `/cpus` nodes give them.
pub(crate) fn mpidr() -> u64 {
    let v: u64;
    // SAFETY: Reading MPIDR_EL1 has no side effects.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v & MPIDR_AFFINITY
}

/// The affinity fields of MPIDR_EL1: Aff3 (bits 32..40) and Aff2, Aff1, Aff0 (bits 0..24).
pub(crate) const MPIDR_AFFINITY: u64 = 0xFF_00FF_FFFF;

/// The exception syndrome (ESR_EL1) and fault address (FAR_EL1) of the exception being handled.
pub(crate) fn fault_syndrome() -> (u64, u64) {
    let (esr, far): (u64, u64);
    // SAFETY: Reading ESR_EL1 and FAR_EL1 has no side effects.
    unsafe {
        asm!(
            "mrs {}, esr_el1",
            "mrs {}, far_el1",
            out(reg) esr,
            out(reg) far,
            options(nomem, nostack, preserves_flags),
        )
    };
    (esr, far)
}

/// Makes the page-table writes so far visible to the table walkers of every CPU (of the inner
/// shareable domain).
pub(crate) fn sync_tables() {
    // SAFETY: A barrier: no memory or register changes.
    unsafe { asm!("dsb ishst", options(nostack, preserves_flags)) };
}

/// Makes this CPU forget every translation of EL0 and EL1 (the kernel's are found again).
pub(crate) fn invalidate_all_local() {
    // SAFETY: Forgetting translations changes no mapping: the tables are walked again.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            options(nostack, preserves_flags),
        )
    };
}

/// Makes this CPU forget the translations of the ASID in TTBR0_EL1.
pub(crate) fn invalidate_local() {
    // SAFETY: As for `invalidate_all_local`. `tlbi aside1` takes the ASID in the bits where
    // TTBR0_EL1 has it.
    unsafe {
        asm!(
            "dsb ishst",
            "mrs {asid}, ttbr0_el1",
            "and {asid}, {asid}, {mask}",
            "tlbi aside1, {asid}",
            "dsb nsh",
            "isb",
            asid = out(reg) _,
            mask = const ASID_MASK,
            options(nostack, preserves_flags),
        )
    };
}

/// Makes every CPU (of the inner shareable domain) forget every translation of EL0 and EL1,
/// and waits until they have.
pub(crate) fn invalidate_everywhere() {
    // SAFETY: As for `invalidate_local`; the broadcast and its `dsb ish` wait for every CPU.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi vmalle1is",
            "dsb ish",
            "isb",
            options(nostack, preserves_flags),
        )
    };
}

/// Where TTBR0_EL1 and `tlbi aside1` have the ASID.
const ASID_SHIFT: u32 = 48;
const ASID_MASK: u64 = 0xFFFF << ASID_SHIFT;
/// ASIDs have at least 8 bits.
const ASID_MAX: u64 = 0xFF;

/// Makes `root` the root of the user half of the address space, with ASID `asid` (TTBR0_EL1).
///
/// Unless `keep`, the CPU forgets the translations it has with that ASID.
///
/// # Panics
///
/// Panics unless [`super::phys::is_page_table_root`] accepts `root`, or if `asid` is not an ASID.
pub(crate) fn set_user_root(root: u64, asid: u64, keep: bool) {
    assert!(
        super::phys::is_page_table_root(root),
        "not a page table: {:#x}",
        root
    );
    assert!(asid <= ASID_MAX, "not an ASID: {}", asid);
    // SAFETY: `root` is the kernel's empty root or an allocator frame that `vmm` prepared; they
    // map user space only, and the kernel (in TTBR1_EL1) is unaffected. The `dsb` makes the
    // tables' last changes visible to the walker first. Which user translations the CPU keeps is
    // up to [`crate::tlb`].
    unsafe {
        asm!(
            "dsb ishst",
            "msr ttbr0_el1, {}",
            "isb",
            in(reg) root | asid << ASID_SHIFT,
            options(nostack, preserves_flags),
        )
    };
    if !keep {
        invalidate_local();
    }
}
