// SPDX-License-Identifier: MIT

//! Page tables.
//!
//! x86_64's 4-level page tables, as [`crate::arch::PageTables`] describes them to the generic
//! [`crate::vmm`]: the PML4, the PDPT, the page directory and the page table, 512 entries of 8
//! bytes each, translating 9 bits per level above a 12-bit page offset.
//!
//! The kernel half of every address space is the boot page tables' PML4 entry 0, the identity
//! map of the first 1 GiB (and the local APIC's page): every new root gets a copy of it, and user
//! space is the rest of the lower half, entries 1 to 255.

use super::x86::PageFlag;
use super::{boot, cpu, phys};
use crate::arch::{PageTables, Prot};
use core::arch::x86_64::__cpuid;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

/// The bits of an entry that hold the physical address it points to.
const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
/// Entries per table: 2^[`PageTables::INDEX_BITS`].
const TABLE_ENTRIES: usize = 512;

/// The CPUID leaf with the feature bits, and the one in ECX that says the CPU has PCIDs.
const CPUID_FEATURES: u32 = 1;
const CPUID_PCID: u32 = 1 << 17;

/// Whether the CPUs use PCIDs (process-context identifiers, SDM 4.10.1): the boot CPU decides.
static PCID: AtomicBool = AtomicBool::new(false);

/// Turns on this CPU's PCIDs, if the boot CPU has them; every CPU calls it once, the boot CPU
/// first, while it still uses the boot page tables.
///
/// # Panics
///
/// Panics if the boot CPU has PCIDs and this one does not.
pub(crate) fn init_cpu(boot_cpu: bool) {
    let has_pcid = __cpuid(CPUID_FEATURES).ecx & CPUID_PCID != 0;
    if boot_cpu {
        PCID.store(has_pcid, Ordering::Relaxed);
        let ids = if has_pcid { "PCID" } else { "none" };
        crate::println!("[kernel] address space ids: {}", ids);
    }
    if Paging::has_ids() {
        assert!(has_pcid, "this CPU has no PCIDs, the boot CPU has");
        cpu::enable_pcid();
    }
}

/// The x86_64 page-table format.
pub(crate) struct Paging;

impl PageTables for Paging {
    const LEVELS: usize = 4;
    const INDEX_BITS: u32 = 9;
    const PAGE_SHIFT: u32 = 12;
    // Entry 0 is the kernel's; the upper half is unused.
    const USER_ROOT_ENTRIES: Range<usize> = 1..TABLE_ENTRIES / 2;

    fn is_present(entry: u64) -> bool {
        entry & PageFlag::Present as u64 != 0
    }

    fn target(entry: u64) -> u64 {
        entry & ADDR_MASK
    }

    fn table_entry(table: u64) -> u64 {
        // Intermediate tables allow everything; the page entry restricts.
        (table & ADDR_MASK)
            | PageFlag::bits(&[PageFlag::Present, PageFlag::Writable, PageFlag::User])
    }

    fn page_entry(frame: u64, prot: Prot) -> u64 {
        let mut entry = (frame & ADDR_MASK) | PageFlag::Present as u64;
        if prot.user {
            entry |= PageFlag::User as u64;
        }
        if prot.write {
            entry |= PageFlag::Writable as u64;
        }
        if !prot.exec {
            entry |= PageFlag::NoExecute as u64;
        }
        entry
    }

    fn device_entry(frame: u64, prot: Prot) -> u64 {
        Self::page_entry(frame, prot)
            | PageFlag::bits(&[
                PageFlag::WriteThrough,
                PageFlag::CacheDisable,
                PageFlag::Device,
            ])
    }

    fn is_device(entry: u64) -> bool {
        entry & PageFlag::Device as u64 != 0
    }

    fn page_prot(entry: u64) -> Prot {
        Prot {
            user: entry & PageFlag::User as u64 != 0,
            write: entry & PageFlag::Writable as u64 != 0,
            exec: entry & PageFlag::NoExecute as u64 == 0,
        }
    }

    fn kernel_root() -> u64 {
        boot::kernel_pml4()
    }

    fn init_root(root: u64) {
        phys::write_u64(root, boot::kernel_pml4_entry());
    }

    fn has_ids() -> bool {
        PCID.load(Ordering::Relaxed)
    }

    fn activate(root: u64, id: u64, keep: bool) {
        cpu::set_page_table(root, id, keep);
    }

    // x86 CPUs forget translations only for themselves: the kernel interrupts the others.
    const BROADCAST_INVALIDATION: bool = false;

    fn sync_tables() {
        // Page-table writes are ordinary stores, which the walker sees in order.
    }

    fn invalidate_local() {
        // Reloading CR3 forgets every translation (with this PCID) that is not global, and user
        // pages never are.
        cpu::reload_page_table();
    }

    fn invalidate_everywhere() {
        unreachable!("x86 has no broadcast invalidation");
    }
}
