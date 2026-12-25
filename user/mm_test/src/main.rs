// SPDX-License-Identifier: MIT

//! `mm_test`: a test program for the memory server.
//!
//! Exercises what the memory server provides, for the tests (`test/test_mm.py`): demand paging,
//! `mmap`, `munmap`, `mprotect` and `brk`, the stack that grows on demand, and what `fork`,
//! `execve` and the end of a process do to memory. It was written before the memory server
//! existed (test first).
//!
//! It makes the memory calls as a libc would, by their Linux numbers and flags (see [`linux`]),
//! not through the runtime's wrappers: what it tests is the ABI.
//!
//! `mm_test CASE [N]` runs one case. It prints a line for every check, `ok` or `FAIL`, and then
//! `CASE: passed` or `CASE: failed`; it exits with status 0 only if every check passed. What is
//! meant to fault does so in a child process, whose end the case checks. The cases:
//!
//! - `lazy`: 1 GiB, more than the machine has, can be mapped; only what is touched gets memory.
//! - `zero`: every page of a fresh mapping reads as zero, and keeps what is written.
//! - `munmap`: unmapping part of a mapping removes those pages only (touching them is
//!   `SIGSEGV`); the rest keeps its contents; bad arguments fail with `EINVAL`.
//! - `reuse`: mapping, filling and unmapping 16 MiB, 12 times: memory that leaked would run out.
//! - `mprotect`: read-only pages cannot be written, `PROT_NONE` pages not even read, and the
//!   protection can be changed back; unmapped ranges fail with `ENOMEM`.
//! - `wx`: memory is never writable and executable at once (`EACCES`).
//! - `fixed`: `MAP_FIXED` replaces what was mapped at that address, with fresh pages.
//! - `stack`: a program may use 1 MiB of stack (the stack grows on demand).
//! - `stack-overflow`: a runaway recursion ends in `SIGSEGV`, not in other memory.
//! - `brk`: the program break moves up and down; memory above it is gone.
//! - `fork`: a child gets a copy of its parent's memory, touched or not, and its writes stay its
//!   own.
//! - `fork-map`: a child's copy of a large mapping with holes in it, over several page tables, has
//!   every page's contents and protection.
//! - `fork-oom`: a `fork` that there is not enough memory for fails with `ENOMEM`, every time, and
//!   gives back what it took.
//! - `fault-around`: a fault next to pages that have memory leaves those alone.
//! - `fork-loop N`: `N` children in a row each fill 1 MiB and exit: a leak would run out.
//! - `syscall-buffers`: the kernel reads into and writes from pages that were never touched;
//!   read-only and unmapped buffers fail with `EFAULT`.
//! - `oom`: a child that touches more memory than the machine has dies of a signal; afterwards
//!   its memory is back.
//! - `exec`: after `execve`, nothing of the old program's mappings is left, nor of what the new
//!   program's memory held before.
//! - `threads N`: `N` threads fault in pages of one mapping at the same time, some the same page.
//! - `not-the-server`: the calls that build address spaces fail with `EPERM` for any task but the
//!   memory server.
//! - `layout`: code and constants are not writable, data is not executable, and the first page is
//!   not mapped.

#![no_std]
#![no_main]
// The only unsafe code is in `raw`: memory calls by number, and touching memory by address.
#![deny(unsafe_code)]

use core::fmt;
use core::hint::black_box;
use core::sync::atomic::{AtomicU64, Ordering};
use haisuli_rt::abi::errno::{EACCES, EFAULT, EINVAL, ENOMEM, EPERM};
use haisuli_rt::abi::fcntl::{O_CREAT, O_RDONLY, O_RDWR, O_TRUNC};
use haisuli_rt::abi::signal::SIGSEGV;
use haisuli_rt::abi::{nr, Termination};
use haisuli_rt::println;
use haisuli_rt::sys::{self, WaitStatus};
use haisuli_rt::thread;

haisuli_rt::entry!(main);

/// This program, for `execve`.
const SELF: &str = "/bin/mm_test";
/// Bytes per page.
const PAGE: u64 = 4096;
/// Exit status of a child whose own checks passed (and failed).
const CHILD_OK: i32 = 0;
const CHILD_FAILED: i32 = 1;
/// A file that the `syscall-buffers` case writes.
const TMP_FILE: &str = "/mm_test.tmp";
/// The most threads the `threads` case starts (besides the main thread).
const MAX_THREADS: u64 = 7;
/// Pages each thread of the `threads` case fills.
const THREAD_PAGES: u64 = 64;

/// The Linux memory calls and their flags (the same values on x86_64 and arm64, but for the
/// call numbers).
mod linux {
    /// System call numbers.
    #[cfg(target_arch = "x86_64")]
    pub(crate) mod nr {
        pub(crate) const MMAP: u64 = 9;
        pub(crate) const MPROTECT: u64 = 10;
        pub(crate) const MUNMAP: u64 = 11;
        pub(crate) const BRK: u64 = 12;
    }
    /// System call numbers.
    #[cfg(target_arch = "aarch64")]
    pub(crate) mod nr {
        pub(crate) const MMAP: u64 = 222;
        pub(crate) const MPROTECT: u64 = 226;
        pub(crate) const MUNMAP: u64 = 215;
        pub(crate) const BRK: u64 = 214;
    }
    pub(crate) const PROT_NONE: u64 = 0;
    pub(crate) const PROT_READ: u64 = 1;
    pub(crate) const PROT_WRITE: u64 = 2;
    pub(crate) const PROT_EXEC: u64 = 4;
    pub(crate) const MAP_PRIVATE: u64 = 0x02;
    pub(crate) const MAP_FIXED: u64 = 0x10;
    pub(crate) const MAP_ANONYMOUS: u64 = 0x20;
}

use linux::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE};

/// Readable and writable.
const RW: u64 = PROT_READ | PROT_WRITE;

/// What needs unsafe code: system calls by number, and memory that is not a Rust object.
#[expect(unsafe_code)]
mod raw {
    use haisuli_rt::sys;

    /// Makes system call `n`.
    ///
    /// Only for calls whose pointers are mappings of this program that hold no Rust object (the
    /// memory calls, and `read` and `write` into and from such mappings).
    pub(crate) fn call(n: u64, a: [u64; 6]) -> i64 {
        // SAFETY: The callers pass no pointer to a Rust object, only addresses of mappings that
        // this program made and treats as raw memory (see `peek` and `poke`); what the kernel
        // does to them cannot break a Rust invariant.
        unsafe { sys::syscall(n, a[0], a[1], a[2], a[3], a[4], a[5]) }
    }

    /// Reads the word at `addr`.
    pub(crate) fn peek(addr: u64) -> u64 {
        // SAFETY: `addr` is in a mapping of this program that holds no Rust object; or, in a
        // child meant to fault, not mapped at all: then the CPU faults and the process ends.
        unsafe {
            core::ptr::read_volatile(core::ptr::with_exposed_provenance::<u64>(addr as usize))
        }
    }

    /// Reads the byte at `addr`.
    pub(crate) fn peek_byte(addr: u64) -> u8 {
        // SAFETY: As for `peek`.
        unsafe { core::ptr::read_volatile(core::ptr::with_exposed_provenance::<u8>(addr as usize)) }
    }

    /// Writes `value` to the word at `addr`.
    pub(crate) fn poke(addr: u64, value: u64) {
        // SAFETY: As for `peek`: memory of no Rust object, or a fault that ends the process
        // (also for addresses of code and constants, which are never writable).
        unsafe {
            core::ptr::write_volatile(
                core::ptr::with_exposed_provenance_mut::<u64>(addr as usize),
                value,
            )
        }
    }

    /// Calls the code at `addr`.
    pub(crate) fn jump(addr: u64) {
        // SAFETY: Only in a child meant to fault: `addr` is never executable, so the CPU faults
        // at the first instruction fetch and the process ends.
        let f: extern "C" fn() = unsafe { core::mem::transmute(addr as usize) };
        f();
    }
}

use raw::{peek, peek_byte, poke};

/// `mmap`: the address, or the error number.
fn mmap(addr: u64, len: u64, prot: u64, flags: u64) -> Result<u64, i64> {
    let fd = u64::MAX; // -1: anonymous memory has no file.
    let r = raw::call(linux::nr::MMAP, [addr, len, prot, flags, fd, 0]);
    if r < 0 {
        Err(-r)
    } else {
        Ok(r as u64)
    }
}

/// Fresh private anonymous memory, wherever the memory server puts it.
fn anon(len: u64, prot: u64) -> Result<u64, i64> {
    mmap(0, len, prot, MAP_PRIVATE | MAP_ANONYMOUS)
}

/// `munmap`: 0, or the negated error number.
fn munmap(addr: u64, len: u64) -> i64 {
    raw::call(linux::nr::MUNMAP, [addr, len, 0, 0, 0, 0])
}

/// `mprotect`: 0, or the negated error number.
fn mprotect(addr: u64, len: u64, prot: u64) -> i64 {
    raw::call(linux::nr::MPROTECT, [addr, len, prot, 0, 0, 0])
}

/// The `brk` system call: the new break, or the old one if it cannot move.
fn brk(addr: u64) -> u64 {
    raw::call(linux::nr::BRK, [addr, 0, 0, 0, 0, 0]) as u64
}

/// `read` into memory at `addr`: the bytes read, or the negated error number.
fn read_into(fd: u64, addr: u64, len: u64) -> i64 {
    raw::call(nr::READ, [fd, addr, len, 0, 0, 0])
}

/// `write` from memory at `addr`: the bytes written, or the negated error number.
fn write_from(fd: u64, addr: u64, len: u64) -> i64 {
    raw::call(nr::WRITE, [fd, addr, len, 0, 0, 0])
}

/// The checks of a case, and whether one failed.
struct Checks {
    failed: bool,
}

impl Checks {
    fn new() -> Checks {
        Checks { failed: false }
    }

    /// Reports one check; returns whether it passed.
    fn check(&mut self, ok: bool, what: fmt::Arguments<'_>) -> bool {
        println!("  {} {}", if ok { "ok  " } else { "FAIL" }, what);
        self.failed |= !ok;
        ok
    }

    /// Reports the end of case `case`; returns the exit status.
    fn finish(&self, case: &str) -> i32 {
        println!(
            "{}: {}",
            case,
            if self.failed { "failed" } else { "passed" }
        );
        if self.failed {
            1
        } else {
            0
        }
    }
}

/// The wait status of a process that exited with `code`.
fn exited(code: i32) -> WaitStatus {
    WaitStatus(Termination::exit(code).wait_status())
}

/// The wait status of a process that signal `sig` killed.
fn killed(sig: u64) -> WaitStatus {
    WaitStatus(Termination::Signalled(sig).wait_status())
}

/// Runs `child` in a child process, which exits with its result, and returns how the child
/// ended (`None` if there is no child: the failure is reported).
fn in_child(c: &mut Checks, child: impl FnOnce() -> i32) -> Option<WaitStatus> {
    match sys::fork() {
        Ok(0) => sys::exit(child()),
        Ok(pid) => match sys::waitpid(pid as i64, 0) {
            Ok((_, status)) => Some(status),
            Err(e) => {
                c.check(false, format_args!("wait for the child: errno {}", e.0));
                None
            }
        },
        Err(e) => {
            c.check(false, format_args!("fork: errno {}", e.0));
            None
        }
    }
}

/// Checks that a child doing `what` dies of `SIGSEGV`.
fn faults(c: &mut Checks, what: &str, child: impl FnOnce()) {
    let status = in_child(c, || {
        child();
        CHILD_OK
    });
    c.check(
        status == Some(killed(SIGSEGV)),
        format_args!("{}: SIGSEGV ({:?})", what, status),
    );
}

/// Checks that a child doing `what` exits with status 0.
fn works(c: &mut Checks, what: &str, child: impl FnOnce() -> bool) {
    let status = in_child(c, || if child() { CHILD_OK } else { CHILD_FAILED });
    c.check(
        status == Some(exited(CHILD_OK)),
        format_args!("{}: works ({:?})", what, status),
    );
}

fn main(info: haisuli_rt::StartInfo) -> i32 {
    let mut args = info.args().skip(1);
    let Some(case) = args.next() else {
        println!("usage: mm_test CASE [N] (see the source)");
        return 2;
    };
    let n = args.next().and_then(|s| s.parse::<u64>().ok());
    let mut c = Checks::new();
    match (case, n) {
        ("lazy", None) => lazy(&mut c),
        ("zero", None) => zero(&mut c),
        ("munmap", None) => unmap(&mut c),
        ("reuse", None) => reuse(&mut c),
        ("mprotect", None) => protect(&mut c),
        ("wx", None) => wx(&mut c),
        ("fixed", None) => fixed(&mut c),
        ("stack", None) => stack(&mut c),
        ("stack-overflow", None) => stack_overflow(&mut c),
        ("brk", None) => program_break(&mut c),
        ("fork", None) => fork(&mut c),
        ("fork-map", None) => fork_map(&mut c),
        ("fork-oom", None) => fork_oom(&mut c),
        ("fault-around", None) => fault_around(&mut c),
        ("fork-loop", Some(n)) => fork_loop(&mut c, n),
        ("syscall-buffers", None) => syscall_buffers(&mut c),
        ("oom", None) => oom(&mut c),
        ("exec", None) => exec(&mut c),
        ("exec-stage2", Some(addr)) => exec_stage2(&mut c, addr),
        ("threads", Some(n)) if (1..=MAX_THREADS + 1).contains(&n) => threads(&mut c, n),
        ("not-the-server", None) => not_the_server(&mut c),
        ("layout", None) => layout(&mut c),
        _ => {
            println!("mm_test: bad case or N: {}", case);
            return 2;
        }
    }
    // The second stage of `exec` finishes the case it started.
    c.finish(if case == "exec-stage2" { "exec" } else { case })
}

// ---- demand paging --------------------------------------------------------------------------

/// `lazy`: mapping more than the machine has.
fn lazy(c: &mut Checks) {
    const LEN: u64 = 1 << 30;
    let m = anon(LEN, RW);
    if !c.check(m.is_ok(), format_args!("map 1 GiB: {:?}", m)) {
        return;
    }
    let Ok(base) = m else { return };
    let (first, middle, last) = (base, base + LEN / 2, base + LEN - 8);
    let zeros = [first, middle, last].map(peek);
    c.check(
        zeros == [0; 3],
        format_args!("untouched memory reads as zero: {:x?}", zeros),
    );
    for (i, &addr) in [first, middle, last].iter().enumerate() {
        poke(addr, 0x1000 + i as u64);
    }
    let seen = [first, middle, last].map(peek);
    c.check(
        seen == [0x1000, 0x1001, 0x1002],
        format_args!("written words read back: {:x?}", seen),
    );
    let r = munmap(base, LEN);
    c.check(r == 0, format_args!("unmap the 1 GiB: {}", r));
}

/// `zero`: every page of a fresh mapping.
fn zero(c: &mut Checks) {
    const PAGES: u64 = 64;
    let Ok(base) = anon(PAGES * PAGE, RW) else {
        c.check(false, format_args!("map {} pages", PAGES));
        return;
    };
    let nonzero = (0..PAGES * PAGE / 8)
        .map(|i| base + i * 8)
        .filter(|&addr| peek(addr) != 0)
        .count();
    c.check(
        nonzero == 0,
        format_args!(
            "every word of {} fresh pages is zero: {} are not",
            PAGES, nonzero
        ),
    );
    for page in 0..PAGES {
        poke(base + page * PAGE + 8, page + 1);
    }
    let wrong = (0..PAGES)
        .filter(|&page| peek(base + page * PAGE + 8) != page + 1)
        .count();
    c.check(
        wrong == 0,
        format_args!("every page keeps what was written: {} do not", wrong),
    );
}

/// `munmap`: part of a mapping.
fn unmap(c: &mut Checks) {
    let Ok(base) = anon(4 * PAGE, RW) else {
        c.check(false, format_args!("map 4 pages"));
        return;
    };
    for page in 0..4 {
        poke(base + page * PAGE, page + 1);
    }
    let r = munmap(base + PAGE, 2 * PAGE);
    c.check(r == 0, format_args!("unmap the middle 2 pages: {}", r));
    let kept = [peek(base), peek(base + 3 * PAGE)];
    c.check(
        kept == [1, 4],
        format_args!("the first and last pages keep their contents: {:?}", kept),
    );
    faults(c, "reading an unmapped page", || {
        black_box(peek(base + PAGE));
    });
    faults(c, "writing an unmapped page", || poke(base + 2 * PAGE, 7));
    let r = munmap(base + 1, PAGE);
    c.check(r == -EINVAL, format_args!("unaligned address: {}", r));
    let r = munmap(base, 0);
    c.check(r == -EINVAL, format_args!("no length: {}", r));
    let r = munmap(base + PAGE, PAGE);
    c.check(r == 0, format_args!("unmapping what is not mapped: {}", r));
    let again = mmap(
        base + PAGE,
        2 * PAGE,
        RW,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    );
    c.check(
        again == Ok(base + PAGE),
        format_args!("the hole can be mapped again: {:x?}", again),
    );
    if again.is_ok() {
        let fresh = [peek(base + PAGE), peek(base + 2 * PAGE)];
        c.check(
            fresh == [0, 0],
            format_args!("with fresh pages: {:?}", fresh),
        );
    }
    let r = munmap(base, 4 * PAGE);
    c.check(r == 0, format_args!("unmap all of it: {}", r));
}

/// `reuse`: the memory of unmapped pages comes back.
fn reuse(c: &mut Checks) {
    const LEN: u64 = 16 << 20;
    const ROUNDS: u64 = 12;
    for round in 0..ROUNDS {
        let Ok(base) = anon(LEN, RW) else {
            c.check(false, format_args!("round {}: map 16 MiB", round));
            return;
        };
        for page in 0..LEN / PAGE {
            poke(base + page * PAGE, round);
        }
        let r = munmap(base, LEN);
        if r != 0 {
            c.check(false, format_args!("round {}: unmap: {}", round, r));
            return;
        }
    }
    c.check(
        true,
        format_args!("{} rounds of 16 MiB filled and unmapped", ROUNDS),
    );
}

// ---- protection -----------------------------------------------------------------------------

/// `mprotect`: what pages allow.
fn protect(c: &mut Checks) {
    let Ok(base) = anon(2 * PAGE, RW) else {
        c.check(false, format_args!("map 2 pages"));
        return;
    };
    poke(base, 7);
    let r = mprotect(base, PAGE, PROT_READ);
    c.check(r == 0, format_args!("make the first page read-only: {}", r));
    c.check(
        peek(base) == 7,
        format_args!("it can be read: {}", peek(base)),
    );
    faults(c, "writing the read-only page", || poke(base, 8));
    works(c, "writing the other page", || {
        poke(base + PAGE, 9);
        peek(base + PAGE) == 9
    });
    let r = mprotect(base, PAGE, RW);
    c.check(r == 0, format_args!("make it writable again: {}", r));
    poke(base, 10);
    c.check(
        peek(base) == 10,
        format_args!("it can be written: {}", peek(base)),
    );
    let r = mprotect(base, 2 * PAGE, PROT_NONE);
    c.check(r == 0, format_args!("make both pages inaccessible: {}", r));
    faults(c, "reading an inaccessible page", || {
        black_box(peek(base + PAGE));
    });
    let r = mprotect(base, 2 * PAGE, PROT_READ);
    c.check(r == 0, format_args!("make them readable: {}", r));
    c.check(
        peek(base) == 10,
        format_args!("the contents stayed: {}", peek(base)),
    );
    // Untouched pages can change protection too, before they have memory.
    match anon(PAGE, RW) {
        Ok(lazy) => {
            let r = mprotect(lazy, PAGE, PROT_READ);
            c.check(r == 0, format_args!("an untouched page read-only: {}", r));
            c.check(
                peek(lazy) == 0,
                format_args!("reads as zero: {}", peek(lazy)),
            );
            faults(c, "writing it", || poke(lazy, 1));
        }
        Err(e) => {
            c.check(false, format_args!("map a page: errno {}", e));
        }
    }
    let r = mprotect(base + 1, PAGE, PROT_READ);
    c.check(r == -EINVAL, format_args!("unaligned address: {}", r));
    let _ = munmap(base, 2 * PAGE);
    let r = mprotect(base, PAGE, PROT_READ);
    c.check(r == -ENOMEM, format_args!("an unmapped range: {}", r));
}

/// `wx`: never writable and executable at once.
fn wx(c: &mut Checks) {
    let m = anon(PAGE, PROT_WRITE | PROT_EXEC);
    c.check(
        m == Err(EACCES),
        format_args!("map writable and executable: {:?}", m),
    );
    let m = anon(PAGE, PROT_READ | PROT_WRITE | PROT_EXEC);
    c.check(
        m == Err(EACCES),
        format_args!("map readable, writable and executable: {:?}", m),
    );
    let m = anon(PAGE, PROT_READ | PROT_EXEC);
    c.check(
        m.is_ok(),
        format_args!("map readable and executable: {:x?}", m),
    );
    let Ok(base) = anon(PAGE, RW) else {
        c.check(false, format_args!("map a page"));
        return;
    };
    poke(base, 1);
    let r = mprotect(base, PAGE, RW | PROT_EXEC);
    c.check(
        r == -EACCES,
        format_args!("make writable memory executable too: {}", r),
    );
    poke(base, 2);
    c.check(
        peek(base) == 2,
        format_args!("it stays writable: {}", peek(base)),
    );
}

/// `fixed`: `MAP_FIXED` over an existing mapping.
fn fixed(c: &mut Checks) {
    let Ok(base) = anon(2 * PAGE, RW) else {
        c.check(false, format_args!("map 2 pages"));
        return;
    };
    poke(base, 1);
    poke(base + PAGE, 2);
    let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    let m = mmap(base + PAGE, PAGE, RW, flags);
    c.check(
        m == Ok(base + PAGE),
        format_args!("map over the second page: {:x?}", m),
    );
    let seen = [peek(base), peek(base + PAGE)];
    c.check(
        seen == [1, 0],
        format_args!("the first page stays, the second is fresh: {:?}", seen),
    );
    let m = mmap(base + 1, PAGE, RW, flags);
    c.check(
        m == Err(EINVAL),
        format_args!("an unaligned fixed address: {:x?}", m),
    );
}

// ---- the stack and the break ----------------------------------------------------------------

/// Recurses `depth` times with a 4 KiB frame each time; returns the sum of the depths, modulo
/// 256, which the compiler cannot know in advance.
#[inline(never)]
fn recurse(depth: u64) -> u64 {
    let mut frame = [0u8; 4096];
    frame[0] = depth as u8;
    black_box(&mut frame);
    if depth == 0 {
        return 0;
    }
    let below = recurse(depth - 1);
    black_box(&frame);
    (below + frame[0] as u64) % 256
}

/// `stack`: 1 MiB of stack.
fn stack(c: &mut Checks) {
    const DEPTH: u64 = 256;
    let expected = (1..=DEPTH).sum::<u64>() % 256;
    works(c, "a recursion that uses 1 MiB of stack", || {
        recurse(DEPTH) == expected
    });
}

/// `stack-overflow`: a recursion without end.
fn stack_overflow(c: &mut Checks) {
    faults(c, "a recursion without end", || {
        black_box(recurse(black_box(u64::MAX)));
    });
    // And nothing else was hurt.
    works(c, "a recursion that uses 1 MiB of stack", || {
        recurse(256) == (1..=256u64).sum::<u64>() % 256
    });
}

/// `brk`: the program break.
fn program_break(c: &mut Checks) {
    let start = brk(0);
    c.check(start != 0, format_args!("the break: {:#x}", start));
    let grown = start + 64 * 1024;
    let r = brk(grown);
    c.check(r == grown, format_args!("grow it by 64 KiB: {:#x}", r));
    if r == grown {
        c.check(
            peek(start) == 0 && peek(grown - 8) == 0,
            format_args!("the new memory reads as zero"),
        );
        poke(start, 5);
        poke(grown - 8, 6);
        c.check(
            peek(start) == 5 && peek(grown - 8) == 6,
            format_args!("and keeps what is written"),
        );
    }
    let r = brk(start);
    c.check(r == start, format_args!("shrink it back: {:#x}", r));
    let above = start.next_multiple_of(PAGE) + PAGE;
    faults(c, "touching memory above the break", || poke(above, 1));
    let r = brk(start + (1 << 40));
    c.check(
        r == start,
        format_args!("a break of 1 TiB more fails, the break stays: {:#x}", r),
    );
}

// ---- processes ------------------------------------------------------------------------------

/// `fork`: the child's copy.
fn fork(c: &mut Checks) {
    let Ok(base) = anon(2 * PAGE, RW) else {
        c.check(false, format_args!("map 2 pages"));
        return;
    };
    poke(base, 42); // The second page is not touched.
    works(c, "the child sees the parent's memory", || {
        let ok = peek(base) == 42 && peek(base + PAGE) == 0;
        poke(base, 43);
        poke(base + PAGE, 44);
        ok && peek(base) == 43 && peek(base + PAGE) == 44
    });
    let seen = [peek(base), peek(base + PAGE)];
    c.check(
        seen == [42, 0],
        format_args!("the child's writes stayed its own: {:?}", seen),
    );
}

/// `fork-map`: a large mapping with holes and mixed protections, copied.
fn fork_map(c: &mut Checks) {
    /// Pages of the mapping: more than one page table maps (2 MiB), wherever it starts.
    const PAGES: u64 = 1200;
    /// The first pages all have memory: more than the server copies in one go.
    const DENSE: u64 = 300;
    /// After them, one page in this many is touched: the ones between have no memory.
    const STRIDE: u64 = 37;
    /// Pages that lose permissions once they are filled.
    const READ_ONLY: u64 = 5;
    const NO_ACCESS: u64 = 130;

    let Ok(base) = anon(PAGES * PAGE, RW) else {
        c.check(false, format_args!("map {} pages", PAGES));
        return;
    };
    let filled = |page: u64| page < DENSE || page.is_multiple_of(STRIDE);
    for page in (0..PAGES).filter(|&p| filled(p)) {
        poke(base + page * PAGE, page + 1);
        poke(base + page * PAGE + PAGE - 8, !page);
    }
    let r = [
        mprotect(base + READ_ONLY * PAGE, PAGE, PROT_READ),
        mprotect(base + NO_ACCESS * PAGE, PAGE, PROT_NONE),
    ];
    c.check(r == [0, 0], format_args!("protect two pages: {:?}", r));
    let intact = || {
        (0..PAGES).filter(|&p| p != NO_ACCESS).all(|page| {
            let at = base + page * PAGE;
            let expected = if filled(page) {
                [page + 1, !page]
            } else {
                [0, 0]
            };
            [peek(at), peek(at + PAGE - 8)] == expected
        })
    };
    works(c, "the child has every page's contents", intact);
    works(c, "the child can write its pages", || {
        (0..PAGES)
            .filter(|&p| p != NO_ACCESS && p != READ_ONLY)
            .for_each(|page| poke(base + page * PAGE, 0));
        true
    });
    works(c, "a page without access kept its contents", || {
        let at = base + NO_ACCESS * PAGE;
        mprotect(at, PAGE, PROT_READ) == 0 && peek(at) == NO_ACCESS + 1
    });
    faults(c, "the child writes a read-only page", || {
        poke(base + READ_ONLY * PAGE, 1)
    });
    faults(c, "the child reads a page without access", || {
        peek(base + NO_ACCESS * PAGE);
    });
    c.check(intact(), format_args!("the parent's pages are unchanged"));
}

/// `fork-oom`: a parent whose memory does not fit twice.
fn fork_oom(c: &mut Checks) {
    /// Most of the 128 MiB that the tests' machines have: about 115 MiB are free at first.
    const LEN: u64 = 96 << 20;
    /// What the machine has left besides: gone, if a failed copy kept its memory.
    const REST: u64 = 12 << 20;
    const TRIES: u64 = 5;
    let Ok(base) = anon(LEN, RW) else {
        c.check(false, format_args!("map {} bytes", LEN));
        return;
    };
    for page in 0..LEN / PAGE {
        poke(base + page * PAGE, page);
    }
    let failed = (0..TRIES)
        .take_while(|_| match sys::fork() {
            Ok(0) => sys::exit(CHILD_FAILED),
            r => r.err().map(|e| e.0) == Some(ENOMEM),
        })
        .count();
    c.check(
        failed as u64 == TRIES,
        format_args!("{} forks failed with ENOMEM", failed),
    );
    let wrong = (0..LEN / PAGE)
        .filter(|&page| peek(base + page * PAGE) != page)
        .count();
    c.check(wrong == 0, format_args!("{} pages changed", wrong));
    match anon(REST, RW) {
        Ok(rest) => {
            // Without memory, this process dies here.
            for page in 0..REST / PAGE {
                poke(rest + page * PAGE, page);
            }
            c.check(true, format_args!("the memory they took is back"));
        }
        Err(e) => {
            c.check(false, format_args!("map {} bytes: errno {}", REST, e));
        }
    }
    let r = [munmap(base, LEN)];
    c.check(r == [0], format_args!("unmap: {:?}", r));
    works(c, "fork with enough memory", || true);
}

/// `fault-around`: faults in a hole between pages that have memory.
fn fault_around(c: &mut Checks) {
    /// Pages of the mapping, and those that are replaced by fresh ones.
    const PAGES: u64 = 32;
    const HOLES: [(u64, u64); 4] = [(0, 1), (3, 2), (9, 6), (23, 3)];
    let in_hole = |page: u64| HOLES.iter().any(|&(at, n)| (at..at + n).contains(&page));
    // Each page of each hole in turn is the first to be touched.
    for first in (0..PAGES).filter(|&p| in_hole(p)) {
        let Ok(base) = anon(PAGES * PAGE, RW) else {
            c.check(false, format_args!("map {} pages", PAGES));
            return;
        };
        for page in 0..PAGES {
            poke(base + page * PAGE, page + 1);
        }
        for (at, n) in HOLES {
            let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
            let r = mmap(base + at * PAGE, n * PAGE, RW, flags);
            if r != Ok(base + at * PAGE) {
                c.check(false, format_args!("replace {} pages: {:?}", n, r));
                return;
            }
        }
        let fresh = peek(base + first * PAGE);
        poke(base + first * PAGE, first + 1);
        let wrong = (0..PAGES)
            .filter(|&p| {
                let expected = if in_hole(p) && p != first { 0 } else { p + 1 };
                peek(base + p * PAGE) != expected
            })
            .count();
        let r = munmap(base, PAGES * PAGE);
        if fresh != 0 || wrong != 0 || r != 0 {
            c.check(
                false,
                format_args!("page {}: read {}, {} pages wrong", first, fresh, wrong),
            );
            return;
        }
    }
    c.check(true, format_args!("fresh pages between others"));
}

/// `not-the-server`: the memory server's own system calls, made by a program.
fn not_the_server(c: &mut Checks) {
    let calls = [
        nr::VM_SPACE_NEW,
        nr::VM_SPACE_DESTROY,
        nr::VM_MAP,
        nr::VM_UNMAP,
        nr::VM_PROTECT,
        nr::VM_WALK,
        nr::VM_MAP_DEVICE,
        nr::VM_COPY,
        nr::FRAME_WRITE,
        nr::MEM_RANGES,
        nr::MODULE_INFO,
        nr::MODULE_READ,
        nr::TASK_SPACE,
    ];
    for n in calls {
        let r = raw::call(n, [0; 6]);
        c.check(r == -EPERM, format_args!("call {:#x}: {}", n, r));
    }
}

/// `fork-loop N`: children that fill memory, one after another.
fn fork_loop(c: &mut Checks, n: u64) {
    const LEN: u64 = 1 << 20;
    for i in 0..n {
        let status = in_child(c, || {
            let Ok(base) = anon(LEN, RW) else {
                return CHILD_FAILED;
            };
            for page in 0..LEN / PAGE {
                poke(base + page * PAGE, page);
            }
            CHILD_OK
        });
        if status != Some(exited(CHILD_OK)) {
            c.check(false, format_args!("child {}: {:?}", i, status));
            return;
        }
    }
    c.check(
        true,
        format_args!("{} children filled 1 MiB each and exited", n),
    );
}

/// `syscall-buffers`: what the kernel reads and writes for a system call.
fn syscall_buffers(c: &mut Checks) {
    // The reference: /etc/motd, read into a buffer of the program's own.
    let mut motd = [0u8; 2048];
    let len = match sys::open("/etc/motd", O_RDONLY) {
        Ok(fd) => {
            let n = sys::read(fd, &mut motd).unwrap_or(0);
            let _ = sys::close(fd);
            n as u64
        }
        Err(_) => 0,
    };
    if !c.check(len > 0, format_args!("read /etc/motd: {} bytes", len)) {
        return;
    }
    let Ok(lazy) = anon(2 * PAGE, RW) else {
        c.check(false, format_args!("map 2 pages"));
        return;
    };
    // Across the boundary of two pages, neither of which has been touched.
    let at = lazy + PAGE - 10;
    let n = sys::open("/etc/motd", O_RDONLY).map_or(-1, |fd| {
        let n = read_into(fd, at, len);
        let _ = sys::close(fd);
        n
    });
    let same = (0..len).all(|i| peek_byte(at + i) == motd[i as usize]);
    c.check(
        n == len as i64 && same,
        format_args!("read into untouched pages: {} bytes, same: {}", n, same),
    );
    // Writing untouched memory writes zeros.
    let Ok(blank) = anon(PAGE, RW) else {
        c.check(false, format_args!("map a page"));
        return;
    };
    let written = sys::open(TMP_FILE, O_CREAT | O_RDWR | O_TRUNC).map_or(-1, |fd| {
        let n = write_from(fd, blank, PAGE);
        let _ = sys::close(fd);
        n
    });
    let mut back = [0xFFu8; PAGE as usize];
    let read = sys::open(TMP_FILE, O_RDONLY).map_or(0, |fd| {
        let n = sys::read(fd, &mut back).unwrap_or(0);
        let _ = sys::close(fd);
        n
    });
    c.check(
        written == PAGE as i64 && read == PAGE as usize && back.iter().all(|&b| b == 0),
        format_args!(
            "write from an untouched page: {} bytes, read back {} zeros",
            written, read
        ),
    );
    // A buffer the kernel may not write.
    let fd = sys::open("/etc/motd", O_RDONLY).unwrap_or(u64::MAX);
    match anon(PAGE, PROT_READ) {
        Ok(ro) => {
            let r = read_into(fd, ro, 16);
            c.check(
                r == -EFAULT,
                format_args!("read into a read-only page: {}", r),
            );
        }
        Err(e) => {
            c.check(false, format_args!("map a read-only page: errno {}", e));
        }
    }
    let _ = munmap(blank, PAGE);
    let r = read_into(fd, blank, 16);
    c.check(
        r == -EFAULT,
        format_args!("read into an unmapped page: {}", r),
    );
    let _ = sys::close(fd);
    let r = sys::open(TMP_FILE, O_RDWR).map_or(-1, |fd| {
        let r = write_from(fd, blank, 16);
        let _ = sys::close(fd);
        r
    });
    c.check(
        r == -EFAULT,
        format_args!("write from an unmapped page: {}", r),
    );
}

/// `oom`: more memory than the machine has.
fn oom(c: &mut Checks) {
    const LEN: u64 = 1 << 30;
    let status = in_child(c, || {
        let Ok(base) = anon(LEN, RW) else {
            return CHILD_FAILED;
        };
        for page in 0..LEN / PAGE {
            poke(base + page * PAGE, page);
        }
        CHILD_FAILED // It cannot have had 1 GiB.
    });
    let signalled = matches!(
        status.map(WaitStatus::termination),
        Some(Termination::Signalled(_))
    );
    c.check(
        signalled,
        format_args!("a child that touches 1 GiB dies of a signal: {:?}", status),
    );
    // Its memory came back.
    const BACK: u64 = 32 << 20;
    works(c, "then 32 MiB can be filled", || {
        let Ok(base) = anon(BACK, RW) else {
            return false;
        };
        for page in 0..BACK / PAGE {
            poke(base + page * PAGE, page);
        }
        (0..BACK / PAGE).all(|page| peek(base + page * PAGE) == page)
    });
}

/// Writes `value` in hexadecimal into `buf`.
fn hex(value: u64, buf: &mut [u8; 16]) -> &str {
    for (i, b) in buf.iter_mut().enumerate() {
        let digit = (value >> (60 - 4 * i)) & 0xF;
        *b = b"0123456789abcdef"[digit as usize];
    }
    core::str::from_utf8(buf).unwrap_or("0")
}

/// `exec`: maps memory, then runs `exec-stage2` with its address.
fn exec(c: &mut Checks) {
    // The new program gets the frames that this child leaves full of ones.
    const DIRTY: u64 = 4 << 20;
    works(c, "fill 4 MiB and exit", || {
        let Ok(base) = anon(DIRTY, RW) else {
            return false;
        };
        for word in 0..DIRTY / 8 {
            poke(base + word * 8, u64::MAX);
        }
        true
    });
    let Ok(base) = anon(PAGE, RW) else {
        c.check(false, format_args!("map a page"));
        return;
    };
    poke(base, 1);
    let mut buf = [0u8; 16];
    let addr = hex(base, &mut buf);
    // The address goes in decimal, which `main` parses.
    let mut dec = [0u8; 20];
    let decimal = decimal(base, &mut dec);
    let e = sys::execve(SELF, &["mm_test", "exec-stage2", decimal], &[]);
    c.check(
        false,
        format_args!("execve: errno {} (mapping at {})", e.0, addr),
    );
}

/// Writes `value` in decimal into `buf`.
fn decimal(mut value: u64, buf: &mut [u8; 20]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    core::str::from_utf8(&buf[i..]).unwrap_or("0")
}

/// How many bytes are not zero after the end of this program's segments, up to the ends of their
/// last pages (from its ELF file's program headers); `None` if it cannot tell.
fn dirty_tails() -> Option<usize> {
    /// Where the ELF header says how many program headers there are; they follow it.
    const COUNT_AT: usize = 56;
    const HEADERS_AT: usize = 64;
    const HEADER: usize = 56;
    /// Fields of a program header: its type (`PT_LOAD`), address, and size in the file.
    const TYPE_AT: usize = 0;
    const LOAD: u8 = 1;
    const ADDRESS_AT: usize = 16;
    const FILE_SIZE_AT: usize = 32;

    let mut head = [0u8; 512];
    let fd = sys::open(SELF, O_RDONLY).ok()?;
    let read = sys::read(fd, &mut head);
    let _ = sys::close(fd);
    read.ok()?;
    let word = |at: usize| Some(u64::from_le_bytes(head.get(at..at + 8)?.try_into().ok()?));
    let mut dirty = 0;
    let mut segments = 0;
    for i in 0..usize::from(head[COUNT_AT]) {
        let at = HEADERS_AT + i * HEADER;
        let size = word(at + FILE_SIZE_AT)?;
        if head[at + TYPE_AT] != LOAD || size == 0 {
            continue;
        }
        let end = word(at + ADDRESS_AT)? + size;
        segments += 1;
        dirty += (end..end.next_multiple_of(PAGE))
            .filter(|&a| peek_byte(a) != 0)
            .count();
    }
    (segments > 0).then_some(dirty)
}

/// The second stage of `exec`, in the new program: the old mapping at `addr` is gone.
fn exec_stage2(c: &mut Checks, addr: u64) {
    let dirty = dirty_tails();
    c.check(
        dirty == Some(0),
        format_args!("bytes after the program's segments: {:?} not zero", dirty),
    );
    let r = mprotect(addr, PAGE, PROT_READ);
    c.check(
        r == -ENOMEM,
        format_args!("the old program's mapping is gone: {}", r),
    );
    let m = anon(PAGE, RW);
    c.check(
        m.is_ok(),
        format_args!("the new program can map memory: {:x?}", m),
    );
}

// ---- threads --------------------------------------------------------------------------------

/// The mapping of the `threads` case.
static SHARED: AtomicU64 = AtomicU64::new(0);

/// A thread of the `threads` case, number `i`: touches the first page, which every thread does,
/// then fills its own pages.
extern "C" fn filler(i: u64) {
    let base = SHARED.load(Ordering::Acquire);
    black_box(peek(base));
    let mine = base + PAGE + i * THREAD_PAGES * PAGE;
    for page in 0..THREAD_PAGES {
        poke(mine + page * PAGE, (i << 32) | page);
    }
}

/// `threads N`: `N` threads fault in one mapping at once (the main thread is one of them).
fn threads(c: &mut Checks, n: u64) {
    let len = PAGE + n * THREAD_PAGES * PAGE;
    let Ok(base) = anon(len, RW) else {
        c.check(false, format_args!("map {} bytes", len));
        return;
    };
    SHARED.store(base, Ordering::Release);
    let mut started = [const { None }; MAX_THREADS as usize];
    for (i, slot) in started.iter_mut().enumerate().take(n as usize - 1) {
        match thread::spawn(filler, i as u64 + 1) {
            Ok(t) => *slot = Some(t),
            Err(e) => {
                c.check(false, format_args!("start thread {}: errno {}", i + 1, e.0));
            }
        }
    }
    filler(0);
    for t in started.into_iter().flatten() {
        t.join();
    }
    let wrong = (0..n)
        .flat_map(|i| (0..THREAD_PAGES).map(move |page| (i, page)))
        .filter(|&(i, page)| {
            peek(base + PAGE + (i * THREAD_PAGES + page) * PAGE) != (i << 32) | page
        })
        .count();
    c.check(
        wrong == 0,
        format_args!(
            "{} threads filled {} pages each: {} pages are wrong",
            n, THREAD_PAGES, wrong
        ),
    );
}

// ---- layout ---------------------------------------------------------------------------------

/// A constant, in read-only memory.
static CONSTANT: u64 = 0x5EED;

/// `layout`: what the program's memory allows.
fn layout(c: &mut Checks) {
    let code = layout as fn(&mut Checks) as usize as u64;
    faults(c, "writing the program's code", || poke(code, 0));
    let constant = core::ptr::addr_of!(CONSTANT) as u64;
    faults(c, "writing a constant", || poke(constant, 0));
    faults(c, "reading the first page", || {
        black_box(peek(8));
    });
    match anon(PAGE, RW) {
        Ok(data) => faults(c, "running data", || raw::jump(data)),
        Err(e) => {
            c.check(false, format_args!("map a page: errno {}", e));
        }
    }
    let stack = black_box([0u64; 4]);
    let on_stack = stack.as_ptr() as u64;
    faults(c, "running the stack", || raw::jump(on_stack));
}
