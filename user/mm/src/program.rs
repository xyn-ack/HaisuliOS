// SPDX-License-Identifier: MIT

//! Programs: what an ELF file and an argument block say.
//!
//! The server loads every program but itself (the kernel starts it): a static ELF64 executable
//! (`ET_EXEC`) for this CPU. This module reads what the file says ([`Elf::parse`]: its loadable
//! segments, their permissions, the entry point), what the [argument block](haisuli_rt::abi::exec)
//! says ([`Args::parse`]), and lays out the initial stack ([`initial_stack`]); the server puts
//! them into an address space.
//!
//! The rules: segments that are both writable and executable are refused (W^X), as are segments
//! outside the program-image region and segments that share a page with another one. The entry
//! point must be in an executable segment.

use crate::frames::PAGE;
use crate::space::layout;
use haisuli_rt::abi::errno::{E2BIG, EINVAL, ENOENT, ENOEXEC};
use haisuli_rt::abi::exec::{HEADER, STRINGS_MAX};
use haisuli_rt::abi::mman::{PROT_EXEC, PROT_READ, PROT_WRITE};

/// `e_machine` of the programs this CPU runs.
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
/// `p_flags`: executable, writable, readable.
const PF_X: u32 = 1;
const PF_W: u32 = 2;
/// The smallest program header with every field read here.
const PROGRAM_HEADER_MIN: usize = 56;
/// The most loadable segments of a program.
const MAX_SEGMENTS: usize = 8;

/// Whether `image` is an ELF file at all.
pub(crate) fn is_elf(image: &[u8]) -> bool {
    image.starts_with(MAGIC)
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// A segment to load.
#[derive(Clone, Copy, Default)]
pub(crate) struct Segment {
    /// Where it goes.
    pub(crate) vaddr: u64,
    /// Its size in memory; beyond `filesz`, zeros.
    pub(crate) memsz: u64,
    /// Where its bytes are in the file, and how many.
    pub(crate) offset: u64,
    pub(crate) filesz: u64,
    /// `PROT_*` bits.
    pub(crate) prot: u64,
}

impl Segment {
    /// The pages it takes: `[start, end)`.
    pub(crate) fn pages(&self) -> (u64, u64) {
        (
            self.vaddr & !(PAGE - 1),
            (self.vaddr + self.memsz).next_multiple_of(PAGE),
        )
    }
}

/// What an ELF file says.
pub(crate) struct Elf {
    pub(crate) entry: u64,
    segments: [Segment; MAX_SEGMENTS],
    count: usize,
}

impl Elf {
    /// Reads the ELF file `image`: `ENOEXEC` if it is not a program that runs here.
    pub(crate) fn parse(image: &[u8]) -> Result<Elf, i64> {
        const BAD: i64 = -ENOEXEC;
        if !is_elf(image) || image.get(4) != Some(&CLASS_64) || image.get(5) != Some(&LITTLE_ENDIAN)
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
        let mut elf = Elf {
            entry,
            segments: [Segment::default(); MAX_SEGMENTS],
            count: 0,
        };
        let mut entry_ok = false;
        for i in 0..phnum {
            let ph = phoff.checked_add(i * phentsize).ok_or(BAD)?;
            let ty = u32_at(image, ph).ok_or(BAD)?;
            let flags = u32_at(image, ph + 4).ok_or(BAD)?;
            let s = Segment {
                offset: u64_at(image, ph + 8).ok_or(BAD)?,
                vaddr: u64_at(image, ph + 16).ok_or(BAD)?,
                filesz: u64_at(image, ph + 32).ok_or(BAD)?,
                memsz: u64_at(image, ph + 40).ok_or(BAD)?,
                prot: PROT_READ
                    | if flags & PF_W != 0 { PROT_WRITE } else { 0 }
                    | if flags & PF_X != 0 { PROT_EXEC } else { 0 },
            };
            if ty != LOAD || s.memsz == 0 {
                continue;
            }
            if s.prot & PROT_WRITE != 0 && s.prot & PROT_EXEC != 0 {
                return Err(BAD); // W^X.
            }
            let end = s.vaddr.checked_add(s.memsz).ok_or(BAD)?;
            if s.vaddr < layout::BASE || end > layout::IMAGE_END || s.filesz > s.memsz {
                return Err(BAD);
            }
            let file_end = s.offset.checked_add(s.filesz).ok_or(BAD)?;
            if file_end > image.len() as u64 {
                return Err(BAD);
            }
            // No page of two segments: each page has one protection.
            let (start, stop) = s.pages();
            if elf.segments().iter().any(|o| {
                let (a, b) = o.pages();
                a < stop && start < b
            }) {
                return Err(BAD);
            }
            if s.prot & PROT_EXEC != 0 && (s.vaddr..end).contains(&entry) {
                entry_ok = true;
            }
            if elf.count == MAX_SEGMENTS {
                return Err(BAD);
            }
            elf.segments[elf.count] = s;
            elf.count += 1;
        }
        if elf.count == 0 || !entry_ok {
            return Err(BAD);
        }
        Ok(elf)
    }

    /// The segments to load.
    pub(crate) fn segments(&self) -> &[Segment] {
        &self.segments[..self.count]
    }

    /// The end of the image: where the heap starts (page aligned).
    pub(crate) fn end(&self) -> u64 {
        self.segments()
            .iter()
            .map(|s| s.pages().1)
            .max()
            .unwrap_or(layout::BASE)
    }
}

/// A parsed argument block: the program's path, arguments and environment.
pub(crate) struct Args<'a> {
    path: &'a [u8],
    argc: usize,
    envc: usize,
    /// The arguments and then the environment strings, each NUL-terminated.
    strings: &'a [u8],
}

impl<'a> Args<'a> {
    /// Parses an argument block; every string must be NUL-terminated.
    pub(crate) fn parse(block: &'a [u8]) -> Result<Args<'a>, i64> {
        const BAD: i64 = -EINVAL;
        let word = |i: usize| {
            let mut w = [0u8; 8];
            w.copy_from_slice(block.get(i * 8..i * 8 + 8)?);
            Some(u64::from_ne_bytes(w) as usize)
        };
        let (Some(argc), Some(envc)) = (word(0), word(1)) else {
            return Err(BAD);
        };
        if argc.saturating_add(envc) > STRINGS_MAX {
            return Err(-E2BIG);
        }
        let rest = &block[HEADER..];
        let path_end = rest.iter().position(|&b| b == 0).ok_or(BAD)?;
        let strings = &rest[path_end + 1..];
        let terminated = strings.last().is_none_or(|&b| b == 0);
        if !terminated || strings.iter().filter(|&&b| b == 0).count() != argc + envc {
            return Err(BAD);
        }
        if path_end == 0 {
            return Err(-ENOENT);
        }
        Ok(Args {
            path: &rest[..path_end],
            argc,
            envc,
            strings,
        })
    }

    /// The path of the program.
    pub(crate) fn path(&self) -> &'a [u8] {
        self.path
    }

    /// The program's name: the last component of its path.
    pub(crate) fn name(&self) -> &'a [u8] {
        self.path.rsplit(|&b| b == b'/').next().unwrap_or(self.path)
    }
}

/// Bytes at the top of the stack that the arguments may take (they must fit, or `E2BIG`).
pub(crate) const ARGS_SPACE: u64 = 4 * PAGE;

/// Lays out the initial stack for `args`, below [`layout::STACK_TOP`], in the System V layout
/// (see [`haisuli_rt::abi::exec`]): writes `[STACK_TOP - ARGS_SPACE, STACK_TOP)` to `out`, and
/// returns the stack pointer.
pub(crate) fn initial_stack(
    args: &Args<'_>,
    out: &mut [u8; ARGS_SPACE as usize],
) -> Result<u64, i64> {
    /// `AT_NULL`: the type of the auxiliary vector's last entry.
    const AT_NULL: u64 = 0;
    /// Words besides the `argv` and `envp` pointers: `argc`, the null pointers ending `argv` and
    /// `envp`, and the `AT_NULL` entry (type and value).
    const FIXED_WORDS: usize = 5;
    let top = layout::STACK_TOP;
    let base = top - ARGS_SPACE;
    let strings = (top - args.strings.len() as u64) & !7;
    let words = FIXED_WORDS + args.argc + args.envc;
    // 16-byte aligned, as the ABI wants the stack pointer at the entry point.
    let sp = strings.checked_sub(words as u64 * 8).ok_or(-E2BIG)? & !15;
    if sp < base {
        return Err(-E2BIG);
    }
    out.fill(0);
    let at = (strings - base) as usize;
    out[at..at + args.strings.len()].copy_from_slice(args.strings);
    // argc, argv[], NULL, envp[], NULL, AT_NULL.
    let mut put_at = (sp - base) as usize;
    let mut put = |word: u64| {
        out[put_at..put_at + 8].copy_from_slice(&word.to_ne_bytes());
        put_at += 8;
    };
    put(args.argc as u64);
    let mut offset = 0;
    for (i, s) in args.strings.split_inclusive(|&b| b == 0).enumerate() {
        if i == args.argc {
            put(0);
        }
        put(strings + offset);
        offset += s.len() as u64;
    }
    if args.envc == 0 {
        put(0); // `argv` ended where the strings did.
    }
    for word in [0, AT_NULL, 0] {
        put(word);
    }
    Ok(sp)
}
