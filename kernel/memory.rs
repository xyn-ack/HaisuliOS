// SPDX-License-Identifier: MIT

//! The memory manager's system calls.
//!
//! What the memory server, the kernel's *memory manager* (see [`crate::task`]), asks of the
//! kernel: address spaces from its frames, mapping frames and device registers into them and
//! unmapping them, changing protections, finding what is mapped, copying it, filling its frames,
//! and, at boot, which memory is its and the boot modules it starts. The decisions are all the
//! memory server's; what the kernel keeps is the mechanism, and the checks that keep memory
//! isolated whatever it asks: only the memory manager may make these calls, address spaces are
//! named by root frames that the kernel prepared, and every frame is checked against the frame
//! table ([`crate::frames`]), so that user space never gets the kernel's memory or a page table.

use crate::frames::{self, PAGE_SIZE};
use crate::platform::{Board, Machine, Registers};
use crate::task;
use crate::vmm::{self, AddressSpace};
use haisuli_abi::errno::{EBUSY, EFAULT, EINVAL, ENODEV, EPERM};
use haisuli_abi::mman::{VM_BATCH, VM_LIST, VM_SPARES, VM_ZERO};
use haisuli_abi::PROC_NAME_LEN;

/// Entries that one call handles in one go, through a buffer on the kernel stack.
const BATCH: usize = 128;
const _: () = assert!(VM_LIST <= BATCH);

/// The caller's address space: where the memory manager's arguments are.
fn my_space() -> AddressSpace {
    task::current_space()
}

/// Checks that the caller is the memory manager and `space` is an address space.
fn checked(space: u64) -> Result<AddressSpace, i64> {
    if !task::current_is_memory_manager() {
        return Err(-EPERM);
    }
    AddressSpace::from_root(space).ok_or(-EINVAL)
}

/// Reads the `u64` words at user address `at` into `out`.
fn read_words(at: u64, out: &mut [u64]) -> Result<(), i64> {
    let mut bytes = [0u8; BATCH * 8];
    let bytes = &mut bytes[..out.len() * 8];
    if !vmm::copy_from_user(my_space(), at, bytes) {
        return Err(-EFAULT);
    }
    for (w, b) in out.iter_mut().zip(bytes.as_chunks::<8>().0) {
        *w = u64::from_ne_bytes(*b);
    }
    Ok(())
}

/// Writes `words` to user address `at`.
fn write_words(at: u64, words: &[u64]) -> Result<(), i64> {
    let mut bytes = [0u8; BATCH * 8];
    let bytes = &mut bytes[..words.len() * 8];
    for (b, w) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *b = w.to_ne_bytes();
    }
    if vmm::copy_to_user(my_space(), at, bytes) {
        Ok(())
    } else {
        Err(-EFAULT)
    }
}

/// The result of a call: a count, or a negative errno.
fn result(r: Result<u64, i64>) -> i64 {
    r.map_or_else(|e| e, |n| n as i64)
}

/// `vm_space_new(root)`: makes free frame `root` the root of a new, empty address space.
pub(crate) fn space_new(root: u64) -> i64 {
    if !task::current_is_memory_manager() {
        return -EPERM;
    }
    result(vmm::space_new(root).map(|_| 0))
}

/// `vm_space_destroy(space, out, cap)`: takes `space` apart (if no task uses it), listing the
/// frames that became free.
pub(crate) fn space_destroy(space: u64, out: u64, cap: u64) -> i64 {
    result((|| {
        let space = checked(space)?;
        if !task::space_unused(space) {
            return Err(-EBUSY);
        }
        let mut freed = [0u64; BATCH];
        let n = vmm::destroy(space, &mut freed[..(cap as usize).min(BATCH)]);
        write_words(out, &freed[..n])?;
        Ok(n as u64)
    })())
}

/// `vm_map(space, addr, frames, count, prot, spares)`: maps the frames listed at `frames`.
pub(crate) fn map(space: u64, addr: u64, list: u64, count: u64, prot: u64, spares: u64) -> i64 {
    result((|| {
        let space = checked(space)?;
        if count > VM_BATCH as u64 {
            return Err(-EINVAL);
        }
        let mut spare = [0u64; VM_SPARES];
        read_words(spares, &mut spare)?;
        let protection = vmm::user_prot(prot);
        let zero = prot & VM_ZERO != 0;
        let mut mapped = 0u64;
        let mut outcome = Ok(());
        while mapped < count {
            let n = (count - mapped).min(BATCH as u64) as usize;
            let mut batch = [0u64; BATCH];
            if let Err(e) = read_words(list + mapped * 8, &mut batch[..n]) {
                outcome = Err(e);
                break;
            }
            let at = addr.wrapping_add(mapped * PAGE_SIZE);
            match vmm::map(space, at, &batch[..n], protection, zero, &mut spare) {
                Ok(done) => {
                    mapped += done as u64;
                    if done < n {
                        break;
                    }
                }
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        write_words(spares, &spare)?;
        match outcome {
            Err(e) if mapped == 0 => Err(e),
            _ => Ok(mapped),
        }
    })())
}

/// `vm_unmap(space, addr, count, out)`: unmaps pages, listing the frames that became free.
pub(crate) fn unmap(space: u64, addr: u64, count: u64, out: u64) -> i64 {
    result((|| {
        let space = checked(space)?;
        if count > VM_BATCH as u64 {
            return Err(-EINVAL);
        }
        let mut listed = 0u64;
        let mut done = 0u64;
        while done < count {
            let n = (count - done).min(BATCH as u64) as usize;
            let mut freed = [0u64; BATCH];
            let at = addr.wrapping_add(done * PAGE_SIZE);
            let got = vmm::unmap(space, at, n, &mut freed);
            write_words(out + listed * 8, &freed[..got])?;
            listed += got as u64;
            done += n as u64;
        }
        Ok(listed)
    })())
}

/// `vm_protect(space, addr, count, prot)`: changes the protection of mapped pages.
pub(crate) fn protect(space: u64, addr: u64, count: u64, prot: u64) -> i64 {
    result((|| {
        let space = checked(space)?;
        if count > VM_BATCH as u64 {
            return Err(-EINVAL);
        }
        vmm::protect(space, addr, count, vmm::user_prot(prot))
    })())
}

/// `vm_walk(space, addr, end, out, cap)`: lists the mapped pages of `[addr, end)`.
pub(crate) fn walk(space: u64, addr: u64, end: u64, out: u64, cap: u64) -> i64 {
    result((|| {
        let space = checked(space)?;
        let mut found = 0u64;
        let mut from = addr;
        while found < cap && from < end {
            let mut pairs = [[0u64; 2]; BATCH / 2];
            let room = ((cap - found) as usize).min(pairs.len());
            let n = vmm::mappings(space, from, end, &mut pairs[..room]);
            if n == 0 {
                break;
            }
            write_words(out + found * 16, pairs[..n].as_flattened())?;
            found += n as u64;
            from = pairs[n - 1][0] + PAGE_SIZE;
        }
        Ok(found)
    })())
}

/// `vm_map_device(space, addr, device, spares)`: maps the registers of device `device`, which
/// the task of `space` has been granted.
pub(crate) fn map_device(space: u64, addr: u64, device: u64, spares: u64) -> i64 {
    result((|| {
        let space = checked(space)?;
        if !task::device_granted(space, device) {
            return Err(-EPERM);
        }
        let Some(Registers::Mmio { base, len }) = Board::device(device).map(|d| d.registers) else {
            return Err(-ENODEV);
        };
        let mut spare = [0u64; VM_SPARES];
        read_words(spares, &mut spare)?;
        let mapped = vmm::map_device(space, addr, base, len.div_ceil(PAGE_SIZE), &mut spare);
        write_words(spares, &spare)?;
        mapped.map(|n| n as u64)
    })())
}

/// `vm_copy(from, to, addr, end, frames, count)`: copies the memory of `[addr, end)`.
pub(crate) fn copy(from: u64, to: u64, addr: u64, end: u64, list: u64, count: u64) -> i64 {
    result((|| {
        let (from, to) = (checked(from)?, checked(to)?);
        let mut frames = [0u64; VM_LIST];
        let frames = frames.get_mut(..count as usize).ok_or(-EINVAL)?;
        read_words(list, frames)?;
        let copied = vmm::copy_pages(from, to, addr, end, frames);
        write_words(list, frames)?;
        copied
    })())
}

/// `frame_write(frames, count, offset, buf, len)`: fills the frames listed at `frames` with the
/// caller's `buf[..len]` at `offset`, and zeros around it.
pub(crate) fn frame_write(list: u64, count: u64, offset: u64, buf: u64, len: u64) -> i64 {
    if !task::current_is_memory_manager() {
        return -EPERM;
    }
    result((|| {
        let mut frames = [0u64; VM_LIST];
        let frames = frames.get_mut(..count as usize).ok_or(-EINVAL)?;
        read_words(list, frames)?;
        let end = offset.checked_add(len).ok_or(-EINVAL)?;
        if end > count * PAGE_SIZE {
            return Err(-EINVAL);
        }
        for (i, &frame) in (0u64..).zip(frames.iter()) {
            // The part of `[offset, end)` that falls into this frame.
            let base = i * PAGE_SIZE;
            let lo = offset.clamp(base, base + PAGE_SIZE);
            let hi = end.clamp(lo, base + PAGE_SIZE);
            let src = buf.wrapping_add(lo - offset.min(lo));
            vmm::frame_fill(frame, lo - base, my_space(), src, hi - lo)?;
        }
        Ok(0)
    })())
}

/// `mem_ranges(out, cap)`: lists the ranges of free frames.
pub(crate) fn mem_ranges(out: u64, cap: u64) -> i64 {
    if !task::current_is_memory_manager() {
        return -EPERM;
    }
    let mut n = 0u64;
    let mut failed = false;
    frames::free_ranges(|start, end| {
        if n == cap {
            return false;
        }
        if write_words(out + n * 16, &[start, end]).is_err() {
            failed = true;
            return false;
        }
        n += 1;
        true
    });
    if failed {
        -EFAULT
    } else {
        n as i64
    }
}

/// `module_info(index, out)`: the size and name of boot module `index`.
pub(crate) fn module_info(index: u64, out: u64) -> i64 {
    let (data, name) = match task::boot_module(index) {
        Ok(m) => m,
        Err(e) => return e,
    };
    let mut bytes = [0u8; 8 + PROC_NAME_LEN];
    bytes[..8].copy_from_slice(&(data.len() as u64).to_ne_bytes());
    let n = name.len().min(PROC_NAME_LEN - 1);
    bytes[8..8 + n].copy_from_slice(&name[..n]);
    // The pages present: only the memory manager's memory always is.
    if task::user_buffer(out, bytes.len() as u64, true)
        && vmm::copy_to_user(my_space(), out, &bytes)
    {
        0
    } else {
        -EFAULT
    }
}

/// `module_read(index, offset, buf, len)`: copies part of boot module `index`.
pub(crate) fn module_read(index: u64, offset: u64, buf: u64, len: u64) -> i64 {
    let (data, _) = match task::boot_module(index) {
        Ok(m) => m,
        Err(e) => return e,
    };
    let start = (offset as usize).min(data.len());
    let end = start.saturating_add(len as usize).min(data.len());
    let n = (end - start) as u64;
    if task::user_buffer(buf, n, true) && vmm::copy_to_user(my_space(), buf, &data[start..end]) {
        (end - start) as i64
    } else {
        -EFAULT
    }
}
