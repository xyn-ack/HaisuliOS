// SPDX-License-Identifier: MIT

//! Programs: the address space a program starts in.
//!
//! Builds it from a static ELF64 executable (`ET_EXEC`) for this CPU and an *argument block*
//! ([`haisuli_rt::abi::exec`]): the program's image, where it is linked, and its stack with the
//! arguments, in the System V layout, as on Linux (so a libc ported later finds them where it
//! expects them).
//!
//! Every `PT_LOAD` segment becomes an area with matching permissions: writable only if `PF_W`,
//! executable only if `PF_X`, never both (W^X). The pages that hold bytes of the file get them at
//! once; the rest of a segment (its `.bss`) gets zeroed pages on first use, as the stack below
//! the arguments does. Segments must lie in the image region and share no page.

use crate::frames::FrameAllocator;
use crate::space::{Area, Kind, Memory, IMAGE_BASE, MMAP_BASE, PAGE, STACK_TOP};
use haisuli_rt::abi::errno::{E2BIG, EINVAL, ENOENT, ENOEXEC};
use haisuli_rt::abi::exec::{HEADER, STRINGS_MAX};
use haisuli_rt::abi::mman::{PROT_EXEC, PROT_READ, PROT_WRITE};

/// A program's start: its address space, its entry point and its initial stack pointer.
pub(crate) struct Program {
    pub(crate) space: u64,
    pub(crate) entry: u64,
    pub(crate) sp: u64,
}

/// The machine type of this CPU's programs (`e_machine`).
#[cfg(target_arch = "x86_64")]
const MACHINE: u16 = 62; // EM_X86_64
#[cfg(target_arch = "aarch64")]
const MACHINE: u16 = 183; // EM_AARCH64

/// The file starts with these four bytes.
const MAGIC: &[u8; 4] = b"\x7fELF";
/// `e_ident[EI_CLASS]` of a 64-bit file, `e_ident[EI_DATA]` of a little-endian one.
const CLASS_64: u8 = 2;
const LITTLE_ENDIAN: u8 = 1;
/// `e_type` of a static executable.
const EXECUTABLE: u16 = 2;
/// `p_type` of a segment to load.
const LOAD: u32 = 1;
/// `p_flags`: executable, writable.
const PF_X: u32 = 1;
const PF_W: u32 = 2;
/// The smallest program header with every field that is read.
const PROGRAM_HEADER_MIN: usize = 56;
/// `AT_NULL`: the type of the auxiliary vector's last entry.
const AT_NULL: u64 = 0;
/// Words of the initial stack besides the `argv` and `envp` pointers: `argc`, the null pointers
/// ending `argv` and `envp`, and the `AT_NULL` entry (type and value).
const FIXED_WORDS: usize = 5;

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// A parsed argument block.
pub(crate) struct Args<'a> {
    /// The program's path.
    pub(crate) path: &'a str,
    argc: usize,
    envc: usize,
    /// The arguments and then the environment strings, each NUL-terminated.
    strings: &'a [u8],
}

impl<'a> Args<'a> {
    /// Parses an argument block; every string must be NUL-terminated.
    pub(crate) fn parse(block: &'a [u8]) -> Result<Args<'a>, i64> {
        let word = |i: usize| u64_at(block, i * 8).map(|w| w as usize);
        let (Some(argc), Some(envc)) = (word(0), word(1)) else {
            return Err(-EINVAL);
        };
        if argc.saturating_add(envc) > STRINGS_MAX {
            return Err(-E2BIG);
        }
        let rest = &block[HEADER..];
        let path_end = rest.iter().position(|&b| b == 0).ok_or(-EINVAL)?;
        let strings = &rest[path_end + 1..];
        let terminated = strings.last().is_none_or(|&b| b == 0);
        if !terminated || strings.iter().filter(|&&b| b == 0).count() != argc + envc {
            return Err(-EINVAL);
        }
        if path_end == 0 {
            return Err(-ENOENT);
        }
        let path = core::str::from_utf8(&rest[..path_end]).map_err(|_| -ENOENT)?;
        Ok(Args {
            path,
            argc,
            envc,
            strings,
        })
    }
}

/// Builds the address space of program `image`, started with `args`; `scratch` is room to lay
/// the initial stack out in.
pub(crate) fn build<A: FrameAllocator>(
    memory: &mut Memory<A>,
    image: &[u8],
    args: &Args<'_>,
    scratch: &mut [u8],
) -> Result<Program, i64> {
    let space = memory.new_space()?;
    let built = load(memory, space, image).and_then(|entry| {
        let sp = push_args(memory, space, args, scratch)?;
        Ok(Program { space, entry, sp })
    });
    if built.is_err() {
        memory.destroy(space);
    }
    built
}

/// Loads ELF `image` into address space `space`; returns its entry point.
fn load<A: FrameAllocator>(memory: &mut Memory<A>, space: u64, image: &[u8]) -> Result<u64, i64> {
    const BAD: i64 = -ENOEXEC;
    if !image.starts_with(MAGIC)
        || image.get(4) != Some(&CLASS_64)
        || image.get(5) != Some(&LITTLE_ENDIAN)
    {
        return Err(BAD);
    }
    if u16_at(image, 16) != Some(EXECUTABLE) || u16_at(image, 18) != Some(MACHINE) {
        return Err(BAD);
    }
    let entry = u64_at(image, 24).ok_or(BAD)?;
    let phoff = u64_at(image, 32).ok_or(BAD)? as usize;
    let phentsize = u16_at(image, 54).ok_or(BAD)? as usize;
    let phnum = u16_at(image, 56).ok_or(BAD)? as usize;
    if phentsize < PROGRAM_HEADER_MIN {
        return Err(BAD);
    }
    let mut entry_ok = false;
    let mut loaded = 0;
    for i in 0..phnum {
        let ph = phoff.checked_add(i * phentsize).ok_or(BAD)?;
        let field32 = |off: usize| u32_at(image, ph + off).ok_or(BAD);
        let field64 = |off: usize| u64_at(image, ph + off).ok_or(BAD);
        let (kind, flags) = (field32(0)?, field32(4)?);
        let (offset, vaddr, filesz, memsz) =
            (field64(8)?, field64(16)?, field64(32)?, field64(40)?);
        if kind != LOAD || memsz == 0 {
            continue;
        }
        if flags & PF_W != 0 && flags & PF_X != 0 {
            return Err(BAD); // W^X.
        }
        let end = vaddr.checked_add(memsz).ok_or(BAD)?;
        if vaddr < IMAGE_BASE || end > MMAP_BASE || filesz > memsz {
            return Err(BAD);
        }
        let file_end = offset.checked_add(filesz).ok_or(BAD)?;
        let data = image.get(offset as usize..file_end as usize).ok_or(BAD)?;
        let prot = PROT_READ
            | if flags & PF_W != 0 { PROT_WRITE } else { 0 }
            | if flags & PF_X != 0 { PROT_EXEC } else { 0 };
        if prot & PROT_EXEC != 0 && (vaddr..end).contains(&entry) {
            entry_ok = true;
        }
        let first = vaddr & !(PAGE - 1);
        let area = Area {
            start: first,
            end: end.next_multiple_of(PAGE),
            prot,
            kind: Kind::Image,
        };
        // Segments may not share a page.
        memory.add_area(space, area).map_err(|_| BAD)?;
        // The pages that hold bytes of the file get them now; the others on first use.
        let data_end = vaddr + filesz;
        let mut page = first;
        while page < data_end {
            let mut bytes = [0u8; PAGE as usize];
            let lo = page.max(vaddr);
            let hi = (page + PAGE).min(data_end);
            bytes[(lo - page) as usize..(hi - page) as usize]
                .copy_from_slice(&data[(lo - vaddr) as usize..(hi - vaddr) as usize]);
            memory.map_new(space, page, &bytes, prot)?;
            page += PAGE;
        }
        loaded += 1;
    }
    if loaded == 0 || !entry_ok {
        return Err(BAD);
    }
    Ok(entry)
}

/// Lays out the initial stack of `space` below [`STACK_TOP`] (see [`haisuli_rt::abi::exec`]),
/// in `scratch`, maps its pages and the stack's area; returns the stack pointer.
fn push_args<A: FrameAllocator>(
    memory: &mut Memory<A>,
    space: u64,
    args: &Args<'_>,
    scratch: &mut [u8],
) -> Result<u64, i64> {
    let top = STACK_TOP;
    let strings = (top - args.strings.len() as u64) & !7;
    let words = FIXED_WORDS + args.argc + args.envc;
    // 16-byte aligned, as the ABI wants the stack pointer at the entry point.
    let sp = (strings - words as u64 * 8) & !15;
    let base = sp & !(PAGE - 1);
    if top - base > scratch.len() as u64 {
        return Err(-E2BIG);
    }
    let stack = &mut scratch[..(top - base) as usize];
    stack.fill(0);
    let at = |addr: u64| (addr - base) as usize;
    stack[at(strings)..at(strings) + args.strings.len()].copy_from_slice(args.strings);
    // argc, argv[], NULL, envp[], NULL, AT_NULL (type and value).
    let mut put = {
        let mut next = at(sp);
        move |stack: &mut [u8], word: u64| {
            stack[next..next + 8].copy_from_slice(&word.to_ne_bytes());
            next += 8;
        }
    };
    put(stack, args.argc as u64);
    let mut offset = 0;
    for (i, s) in args.strings.split_inclusive(|&b| b == 0).enumerate() {
        if i == args.argc {
            put(stack, 0);
        }
        put(stack, strings + offset);
        offset += s.len() as u64;
    }
    if args.envc == 0 {
        put(stack, 0); // `argv` ended where the strings did.
    }
    for word in [0, AT_NULL, 0] {
        put(stack, word);
    }
    let mut page = base;
    while page < top {
        let bytes = &stack[at(page)..at(page) + PAGE as usize];
        memory.map_new(space, page, bytes, PROT_READ | PROT_WRITE)?;
        page += PAGE;
    }
    memory.add_area(
        space,
        Area {
            start: base,
            end: top,
            prot: PROT_READ | PROT_WRITE,
            kind: Kind::Stack,
        },
    )?;
    Ok(sp)
}
