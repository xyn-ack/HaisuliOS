// SPDX-License-Identifier: MIT

//! `ipc_bench`: a benchmark of IPC and what is built on it.
//!
//! `ipc_bench CASE` measures one case and prints `ipc_bench: CASE COUNT NS`: how many operations it
//! made, and how many nanoseconds they took together. It makes as many as it takes to run for
//! [`TARGET_NS`], from one tick of the (coarse) clock to another; `ipc_bench -q CASE` only for
//! [`QUICK_NS`], which is enough where the clock counts instructions. `test/bench_ipc.py` runs every case and
//! prints a table. The cases:
//!
//! - `syscall`: `gettid`, a system call that does next to nothing.
//! - `call N`: a call to another task, which replies at once and does not touch the call's buffer
//!   of `N` bytes. What a call costs however its data travels.
//! - `read N`: the same, but the server first gets the `N` bytes: they come with the message if
//!   they fit ([`DATA_LEN`]), or else it copies them with `ipc_read`.
//! - `write N`: the same, with `ipc_write`: the server answers with `N` bytes.
//! - `getpid`: a request without data to the process server.
//! - `sigprocmask`: a request with a few words each way to the process server.
//! - `page`: `mmap` of one page, touching it, and `munmap`: three calls to the memory server.
//! - `fault`: page faults that the memory server resolves (each gives memory to
//!   [`WINDOW`] bytes).
//! - `open`: `open` of a file, and `close`.
//! - `file-read N`: `read` of the next `N` bytes of a file of [`MAX_FILE`] bytes, which is opened
//!   again at its end.
//! - `file-write N`: `write` of `N` bytes, to a file that is emptied (by opening it again) whenever
//!   it has [`MAX_FILE`] bytes.
//! - `fork`: a child that exits at once, and `waitpid`.
//! - `exec`: the same, but the child runs `/bin/true`.
//!
//! The difference between `read N` and `call N` is what copying `N` bytes costs, and so the most
//! that sharing the memory instead could save.

#![no_std]
#![no_main]
// The only unsafe code touches freshly mapped memory (see `touch`).
#![deny(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};
use haisuli_rt::abi::errno::{ECHILD, EINVAL, EIO};
use haisuli_rt::abi::fcntl::{O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY};
use haisuli_rt::abi::message::DATA_LEN;
use haisuli_rt::abi::mman::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use haisuli_rt::abi::signal::SIG_BLOCK;
use haisuli_rt::println;
use haisuli_rt::sys::{self, Errno, Result};

haisuli_rt::entry!(main);

/// How long a measurement takes at least: many ticks of the clock (10 ms each).
const TARGET_NS: u64 = 500_000_000;
/// The same with `-q`.
const QUICK_NS: u64 = 50_000_000;
/// How long this run's measurement takes at least.
static TARGET: AtomicU64 = AtomicU64::new(TARGET_NS);
/// The most bytes a call carries.
const MAX_LEN: usize = 64 * 1024;
/// Bytes that one page fault gives memory to: the memory server's fault-around.
const WINDOW: u64 = 8 * PAGE;
/// Bytes per page.
const PAGE: u64 = 4096;
/// Page faults per mapping of the `fault` case, so that the mapping itself hardly counts.
const FAULTS: u64 = 64;

/// The file of the `file-read` and `file-write` cases.
const FILE: &str = "/ipc_bench.data";
/// Its largest size.
const MAX_FILE: usize = 128 * 1024;

/// Requests to the benchmark's server: reply at once.
const OP_CALL: u64 = 1;
/// Copy the call's buffer, then reply.
const OP_READ: u64 = 2;
/// Fill the call's buffer, then reply.
const OP_WRITE: u64 = 3;
/// Reply, then exit.
const OP_STOP: u64 = 4;

fn main(info: haisuli_rt::StartInfo) -> i32 {
    let mut args = info.args().skip(1);
    let mut case = args.next();
    if case == Some("-q") {
        TARGET.store(QUICK_NS, Ordering::Relaxed);
        case = args.next();
    }
    let Some(case) = case else {
        println!("usage: ipc_bench [-q] CASE [N] (see the source)");
        return 2;
    };
    let len = args.next().and_then(|s| s.parse::<usize>().ok());
    let result = match (case, len) {
        ("syscall", None) => measure(1, || {
            sys::gettid();
            Ok(())
        }),
        ("call", Some(n)) if n <= MAX_LEN => calls(OP_CALL, n),
        ("read", Some(n)) if n <= MAX_LEN => calls(OP_READ, n),
        ("write", Some(n)) if n <= MAX_LEN => calls(OP_WRITE, n),
        ("getpid", None) => measure(1, || {
            sys::getpid();
            Ok(())
        }),
        ("sigprocmask", None) => measure(1, || sys::sigprocmask(SIG_BLOCK, 0).map(drop)),
        ("page", None) => measure(1, || map_and_touch(PAGE)),
        ("fault", None) => measure(FAULTS, || map_and_touch(FAULTS * WINDOW)),
        ("open", None) => measure(1, || sys::close(sys::open("/etc/motd", O_RDONLY)?)),
        ("file-read", Some(n)) if (1..=MAX_LEN).contains(&n) => file_reads(n),
        ("file-write", Some(n)) if (1..=MAX_LEN).contains(&n) => file_writes(n),
        ("fork", None) => measure(1, || child(|| 0)),
        ("exec", None) => measure(1, || {
            child(|| {
                sys::execve("/bin/true", &["true"], &[]);
                1
            })
        }),
        _ => {
            println!("ipc_bench: bad case or N (0 to {}): {}", MAX_LEN, case);
            return 2;
        }
    };
    match result {
        Ok((count, ns)) => {
            println!("ipc_bench: {} {} {}", case, count, ns);
            0
        }
        Err(e) => {
            println!("ipc_bench: {} failed: errno {}", case, e.0);
            1
        }
    }
}

/// Runs `op`, which makes `each` operations, more and more times until that takes
/// [`TARGET`]; returns the number of operations and the nanoseconds of the last round.
fn measure(each: u64, mut op: impl FnMut() -> Result<()>) -> Result<(u64, u64)> {
    let target = TARGET.load(Ordering::Relaxed);
    let mut rounds = 1;
    loop {
        // From one tick on: the clock says nothing about the time between two.
        let before = sys::monotonic_ns()?;
        let mut start = before;
        while start == before {
            start = sys::monotonic_ns()?;
        }
        for _ in 0..rounds {
            op()?;
        }
        let end = sys::monotonic_ns()?;
        if end - start >= target {
            // Up to the next tick, so that the end is as exact as the start.
            let mut now = end;
            while now == end {
                op()?;
                rounds += 1;
                now = sys::monotonic_ns()?;
            }
            return Ok((rounds * each, now - start));
        }
        let ns = end - start;
        rounds *= if ns < target / 16 { 8 } else { 2 };
    }
}

/// Measures calls `op` with a buffer of `len` bytes to a server in another task.
#[inline(never)]
fn calls(op: u64, len: usize) -> Result<(u64, u64)> {
    let me = sys::task_self();
    let pid = match sys::fork()? {
        0 => sys::exit(serve(me)),
        pid => pid,
    };
    // The server says that it is ready, which tells its task id.
    let server = sys::ipc_recv()?.sender;
    let mut buf = [0u8; MAX_LEN];
    let result = measure(1, || {
        let done = sys::ipc_call(server, op, &mut buf[..len])?;
        if done == len as u64 {
            Ok(())
        } else {
            Err(Errno(EIO))
        }
    });
    sys::ipc_call(server, OP_STOP, &mut [])?;
    sys::waitpid(pid as i64, 0)?;
    result
}

/// The server that [`calls`] measures, started by task `client`; returns its exit status.
fn serve(client: u64) -> i32 {
    let mut buf = [0u8; MAX_LEN];
    if sys::ipc_send(client, 0, 0).is_err() {
        return 1;
    }
    let mut reply = None;
    loop {
        let Ok(m) = sys::ipc_next(reply.take()) else {
            return 1;
        };
        let len = (m.b as usize).min(MAX_LEN);
        let done = match m.a {
            OP_CALL | OP_STOP => Ok(len),
            OP_READ if len <= DATA_LEN => {
                buf[..len].copy_from_slice(&m.bytes()[..len]);
                Ok(len)
            }
            OP_READ => sys::ipc_read(m.sender, 0, &mut buf[..len]),
            OP_WRITE => sys::ipc_write(m.sender, 0, &buf[..len]),
            _ => Err(Errno(EINVAL)),
        };
        let status = done.map_or_else(|e| -e.0, |n| n as i64);
        if m.a == OP_STOP {
            return i32::from(sys::ipc_reply(m.sender, status).is_err());
        }
        reply = Some((m.sender, status));
    }
}

/// Measures reading a file `len` bytes at a time.
///
/// Never inlined, like [`file_writes`] and [`calls`]: their buffers would be on the stack in every
/// case, and `fork` would copy them.
#[inline(never)]
fn file_reads(len: usize) -> Result<(u64, u64)> {
    let mut buf = [0u8; MAX_LEN];
    let fd = sys::open(FILE, O_WRONLY | O_CREAT)?;
    for _ in 0..MAX_FILE / MAX_LEN {
        transferred(sys::write(fd, &buf), MAX_LEN)?;
    }
    sys::close(fd)?;
    let mut fd = sys::open(FILE, O_RDONLY)?;
    let mut left = MAX_FILE;
    measure(1, || {
        if left < len {
            sys::close(fd)?;
            fd = sys::open(FILE, O_RDONLY)?;
            left = MAX_FILE;
        }
        left -= len;
        transferred(sys::read(fd, &mut buf[..len]), len)
    })
}

/// Measures writing a file `len` bytes at a time.
#[inline(never)]
fn file_writes(len: usize) -> Result<(u64, u64)> {
    let buf = [0u8; MAX_LEN];
    let mut fd = sys::open(FILE, O_WRONLY | O_CREAT)?;
    let mut left = MAX_FILE;
    measure(1, || {
        if left < len {
            sys::close(fd)?;
            fd = sys::open(FILE, O_WRONLY | O_TRUNC)?;
            left = MAX_FILE;
        }
        left -= len;
        transferred(sys::write(fd, &buf[..len]), len)
    })
}

/// Whether a `read` or `write` transferred all `len` bytes.
fn transferred(result: Result<usize>, len: usize) -> Result<()> {
    if result? == len {
        Ok(())
    } else {
        Err(Errno(EIO))
    }
}

/// Maps `len` bytes, touches each [`WINDOW`] of them once, and unmaps them.
fn map_and_touch(len: u64) -> Result<()> {
    let start = sys::mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS)?;
    for addr in (start..start + len).step_by(WINDOW as usize) {
        touch(addr);
    }
    sys::munmap(start, len)
}

/// Writes a byte at `addr`, in memory that [`map_and_touch`] has just mapped.
#[expect(unsafe_code)]
fn touch(addr: u64) {
    // SAFETY: `addr` lies in a writable mapping that `mmap` just made at an address of its own
    // choice, so no Rust object lives there, and that is unmapped only afterwards.
    unsafe { (addr as *mut u8).write_volatile(1) };
}

/// Forks a child that exits with what `run` returns, and reaps it; it must be 0.
fn child(run: impl FnOnce() -> i32) -> Result<()> {
    let pid = match sys::fork()? {
        0 => sys::exit(run()),
        pid => pid,
    };
    match sys::waitpid(pid as i64, 0)? {
        (_, status) if status.0 == 0 => Ok(()),
        _ => Err(Errno(ECHILD)),
    }
}
