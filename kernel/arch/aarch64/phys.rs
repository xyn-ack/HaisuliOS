// SPDX-License-Identifier: MIT

//! Physical memory access.
//!
//! Reads and writes allocator-owned physical frames through the kernel's linear map of physical
//! memory ([`virt`]).
//!
//! Only *managed* frames can be accessed: frames handed to the frame allocator at boot, which hold
//! page tables and user pages and nothing else. No Rust object ever lives in one (kernel code,
//! data, statics and stacks are all in the kernel image; the boot loader's memory is recorded
//! here first, with [`keep_out`], and refused), and this module never hands out references into
//! them, only copies. That is what makes these functions safe. Whether a page table *says* the
//! right thing is [`crate::vmm`]'s business.

use super::KERNEL_OFFSET;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub(crate) const PAGE_SIZE: u64 = 4096;
/// Top of the physical memory the allocator may use (QEMU's `virt` has its RAM from 1 GiB on, so
/// up to 1 GiB of it); RAM above is unused.
pub(crate) const MAX_PHYS: u64 = 2 << 30;
const FRAMES: usize = (MAX_PHYS / PAGE_SIZE) as usize;
/// Nothing below the RAM is special: the memory map has no RAM there.
pub(crate) const LOW_MEMORY: u64 = 0;

/// The kernel's virtual address of physical address `phys`, in the linear map.
///
/// Device registers are mapped there too (uncached): the platform reaches its devices this way.
pub(crate) const fn virt(phys: u64) -> u64 {
    phys + KERNEL_OFFSET
}

/// One bit per frame: set = managed.
static MANAGED: [AtomicU64; FRAMES / 64] = [const { AtomicU64::new(0) }; FRAMES / 64];

extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

/// The physical range occupied by the kernel image (code, data, bss).
pub(crate) fn kernel_image() -> (u64, u64) {
    (
        core::ptr::addr_of!(__kernel_start) as u64 - KERNEL_OFFSET,
        core::ptr::addr_of!(__kernel_end) as u64 - KERNEL_OFFSET,
    )
}

fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// Memory that holds the boot loader's data, recorded with [`keep_out`]: never managed.
const KEEP_OUT_MAX: usize = 24;
static KEEP_OUT: [[AtomicU64; 2]; KEEP_OUT_MAX] =
    [const { [AtomicU64::new(0), AtomicU64::new(0)] }; KEEP_OUT_MAX];
static KEEP_OUT_LEN: AtomicUsize = AtomicUsize::new(0);

/// Records `[from, to)` as the boot loader's memory: [`manage`] will refuse it.
///
/// The platform calls this for everything the loader left, before any frame is managed.
///
/// # Panics
///
/// Panics if more than [`KEEP_OUT_MAX`] ranges are recorded.
pub(crate) fn keep_out(from: u64, to: u64) {
    let i = KEEP_OUT_LEN.fetch_add(1, Ordering::Relaxed);
    assert!(i < KEEP_OUT_MAX, "too many boot-loader ranges");
    KEEP_OUT[i][0].store(from, Ordering::Relaxed);
    KEEP_OUT[i][1].store(to, Ordering::Release);
}

/// Whether `[from, to)` overlaps memory recorded with [`keep_out`].
pub(crate) fn is_kept_out(from: u64, to: u64) -> bool {
    (0..KEEP_OUT_LEN.load(Ordering::Acquire)).any(|i| {
        overlaps(
            (from, to),
            (
                KEEP_OUT[i][0].load(Ordering::Relaxed),
                KEEP_OUT[i][1].load(Ordering::Relaxed),
            ),
        )
    })
}

/// Hands `frame` to the allocator.
///
/// # Panics
///
/// Panics for any frame that might hold something Rust code refers to: in the kernel image, in
/// boot-loader data ([`keep_out`]), or above `MAX_PHYS`.
pub(crate) fn manage(frame: u64) {
    let range = (frame, frame + PAGE_SIZE);
    assert!(frame.is_multiple_of(PAGE_SIZE) && range.1 <= MAX_PHYS);
    assert!(
        !overlaps(range, kernel_image()),
        "frame {:#x} is part of the kernel",
        frame
    );
    assert!(
        !is_kept_out(range.0, range.1),
        "frame {:#x} holds boot-loader data",
        frame
    );
    let f = (frame / PAGE_SIZE) as usize;
    MANAGED[f / 64].fetch_or(1 << (f % 64), Ordering::Relaxed);
}

pub(crate) fn is_managed(frame: u64) -> bool {
    let f = (frame / PAGE_SIZE) as usize;
    f < FRAMES && MANAGED[f / 64].load(Ordering::Relaxed) & (1 << (f % 64)) != 0
}

/// Returns whether `root` can be loaded into TTBR0_EL1 (the kernel's empty root or a managed
/// frame).
pub(crate) fn is_page_table_root(root: u64) -> bool {
    root.is_multiple_of(PAGE_SIZE) && (root == super::paging::empty_root() || is_managed(root))
}

/// Checks that every frame of `[addr, addr + len)` is managed.
///
/// # Panics
///
/// Panics if one is not; every accessor below does the same.
fn check(addr: u64, len: usize) {
    let end = addr
        .checked_add(len as u64)
        .expect("physical range overflows");
    let mut f = addr & !(PAGE_SIZE - 1);
    while f < end {
        assert!(
            is_managed(f),
            "physical address {:#x} is not an allocator frame",
            f
        );
        f += PAGE_SIZE;
    }
}

pub(crate) fn read(addr: u64, buf: &mut [u8]) {
    check(addr, buf.len());
    // SAFETY: The source lies in managed frames (checked), which no Rust
    // reference points into, and `buf` is a distinct kernel buffer.
    unsafe { core::ptr::copy_nonoverlapping(virt(addr) as *const u8, buf.as_mut_ptr(), buf.len()) };
}

pub(crate) fn write(addr: u64, data: &[u8]) {
    check(addr, data.len());
    // SAFETY: As in `read`, in the other direction.
    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), virt(addr) as *mut u8, data.len()) };
}

/// Copy between two managed ranges (`copy` semantics: may overlap).
pub(crate) fn copy(dst: u64, src: u64, len: usize) {
    check(dst, len);
    check(src, len);
    // SAFETY: Both ranges lie in managed frames (checked).
    unsafe { core::ptr::copy(virt(src) as *const u8, virt(dst) as *mut u8, len) };
}

pub(crate) fn zero(addr: u64, len: usize) {
    check(addr, len);
    // SAFETY: The range lies in managed frames (checked).
    unsafe { core::ptr::write_bytes(virt(addr) as *mut u8, 0, len) };
}

pub(crate) fn read_u64(addr: u64) -> u64 {
    let mut b = [0; 8];
    read(addr, &mut b);
    u64::from_ne_bytes(b)
}

/// Reads the words from `addr` on (8-byte aligned) into `out`.
pub(crate) fn read_words(addr: u64, out: &mut [u64]) {
    check(addr, size_of_val(out));
    // SAFETY: As in `read`; any bytes make a `u64`.
    unsafe {
        core::ptr::copy_nonoverlapping(virt(addr) as *const u64, out.as_mut_ptr(), out.len())
    };
}

pub(crate) fn write_u64(addr: u64, v: u64) {
    write(addr, &v.to_ne_bytes());
}
