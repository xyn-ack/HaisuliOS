// SPDX-License-Identifier: MIT

//! `probe_test`: a test program.
//!
//! Exercises the process and signal mechanisms that the shell cannot reach, for the tests
//! (`test/test_probe.py`).
//!
//! `probe_test CASE` runs one case. It prints a line for every check, `ok` or `FAIL`, and then
//! `CASE: passed` or `CASE: failed`; it exits with status 0 only if every check passed. The cases:
//!
//! - `restart`: a `SA_RESTART` handler makes an interrupted `waitpid` again.
//! - `eintr`: without `SA_RESTART`, the interrupted `waitpid` fails with `EINTR`.
//! - `fault`: a child that causes a page fault dies of `SIGSEGV`.
//! - `task-exit`: a child that ends its task through the kernel (`task_exit`), not the process
//!   server, is reported as exited with status 0.
//! - `two-signals`: two caught signals unblocked at once both run their handlers, although the
//!   kernel holds only one upcall per task at a time.
//! - `pause-race`: a signal that becomes an upcall while the `pause` request of its target is
//!   still queued at the process server ends that `pause` (the target would sleep forever
//!   otherwise).
//! - `blocked-ignored`: a signal that is ignored but blocked when it is sent stays pending, and
//!   the action at the time it is unblocked decides (what a shell's job relies on between `fork`
//!   and resetting the shell's actions); making it ignored discards it.
//! - `files`: `openat` relative to a directory, `dup3` and `dup2`'s special cases, and on x86_64
//!   the calls that arm64 does not have (`open`, `dup2`).
//! - `devices`: what `device_info` says about the console, and that an ordinary program is not
//!   granted devices.
//! - `clock`: the monotonic clock never goes back, and advances.
//! - `ipc-copy`: `ipc_read` and `ipc_write` copy exactly the bytes asked for, wherever the two
//!   buffers lie in their pages.
//! - `ipc-message`: a message carries the start of the call's buffer and nothing else, and only
//!   the kernel can make a call that looks forwarded.
//! - `ipc-reply-recv`: an `ipc_reply_recv` that a `SA_RESTART` handler interrupts waits again, but
//!   does not reply again.
//! - `fair`: a client and a server that hand the CPU to each other all the time, and programs
//!   that only compute, all get their turns.
//! - `spaces`: more processes than a CPU has address space ids hand it to each other all the time,
//!   and each always finds its own memory at an address that all of them use.
//! - `log N`: writes `N` numbered lines to the kernel's log without a pause, for the test to look
//!   for (`test_servers.py`).
//! - `exec`: what `execve` keeps and what it resets, and that a failed `execve` returns.
//! - `exec-loop N`: `N` `execve`s in a row: a leak would run out of memory.

#![no_std]
#![no_main]
// The only unsafe code makes the page fault of the `fault` case.
#![deny(unsafe_code)]

use core::fmt;
use core::sync::atomic::{AtomicU32, Ordering};
use haisuli_rt::abi::errno::{E2BIG, EACCES, EBADF, EINTR, EIO, ENODEV, ENOENT, ENOEXEC};
use haisuli_rt::abi::errno::{ENOTDIR, EPERM};
use haisuli_rt::abi::fcntl::{AT_FDCWD, O_CREAT, O_DIRECTORY, O_RDONLY, O_RDWR, O_TRUNC};
use haisuli_rt::abi::signal::{
    bit, NSIG, SA_RESTART, SIGHUP, SIGKILL, SIGSEGV, SIGTERM, SIGUSR1, SIGUSR2, SIG_BLOCK,
    SIG_SETMASK,
};
use haisuli_rt::abi::{device, message, mm, proc_state, svc, ProcInfo, Termination, WNOHANG};
use haisuli_rt::println;
use haisuli_rt::sys::{self, Errno, SigHandler, WaitStatus};
use haisuli_rt::thread;

haisuli_rt::entry!(main);

/// This program, for `execve`.
const SELF: &str = "/bin/probe_test";
/// The file that the `exec` case opens before `execve` and reads after it.
const EXEC_FILE: &str = "/probe_test.exec";
/// What the `exec` case writes into [`EXEC_FILE`].
const EXEC_FILE_TEXT: &[u8] = b"kept across execve";
/// The environment that the `exec` case passes.
const EXEC_ENV: [&str; 2] = ["HOME=/", "X=1"];
/// Exit status of a child whose own checks passed (and failed).
const CHILD_OK: i32 = 0;
const CHILD_FAILED: i32 = 1;

/// How often each signal's handler ran, by signal number.
static CAUGHT: [AtomicU32; NSIG as usize] = [const { AtomicU32::new(0) }; NSIG as usize];

/// The handler of every signal the program catches: counts it.
extern "C" fn on_signal(sig: i32) {
    if let Some(count) = CAUGHT.get(sig as usize) {
        count.fetch_add(1, Ordering::Relaxed);
    }
}

/// How often the handler of `sig` ran.
fn caught(sig: u64) -> u32 {
    CAUGHT[sig as usize].load(Ordering::Relaxed)
}

/// The checks of a case, and whether one failed.
struct Checks {
    failed: bool,
}

impl Checks {
    fn new() -> Checks {
        Checks { failed: false }
    }

    /// Reports one check.
    fn check(&mut self, ok: bool, what: fmt::Arguments<'_>) {
        println!("  {} {}", if ok { "ok  " } else { "FAIL" }, what);
        self.failed |= !ok;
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

/// Lets the other tasks run for a while (the scheduler is cooperative).
fn yield_a_while() {
    for _ in 0..5 {
        sys::sched_yield();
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

fn main(info: haisuli_rt::StartInfo) -> i32 {
    let mut args = info.args().skip(1);
    let Some(case) = args.next() else {
        println!("usage: probe_test CASE (see the source)");
        return 2;
    };
    let mut c = Checks::new();
    match case {
        "restart" => interrupted_wait(&mut c, true),
        "eintr" => interrupted_wait(&mut c, false),
        "fault" => fault(&mut c),
        "task-exit" => task_exit(&mut c),
        "two-signals" => two_signals(&mut c),
        "pause-race" => pause_race(&mut c),
        "blocked-ignored" => blocked_ignored(&mut c),
        "files" => files(&mut c),
        "devices" => devices(&mut c),
        "clock" => clock(&mut c),
        "ipc-copy" => ipc_copy(&mut c),
        "ipc-message" => ipc_message(&mut c),
        "ipc-reply-recv" => ipc_reply_recv(&mut c),
        "fair" => fair(&mut c),
        "spaces" => spaces(&mut c),
        "log" => {
            let Some(n) = parse(args.next()) else {
                println!("usage: probe_test log N");
                return 2;
            };
            log_lines(&mut c, n);
        }
        "exec" => exec(&mut c),
        "exec-stage2" => exec_stage2(&mut c, info),
        "exec-loop" => {
            let Some(n) = parse(args.next()) else {
                println!("usage: probe_test exec-loop N");
                return 2;
            };
            exec_loop(&mut c, n, parse(args.next()));
        }
        _ => {
            println!("probe_test: unknown case {}", case);
            return 2;
        }
    }
    // The second stage of `exec` finishes the case it started.
    c.finish(if case == "exec-stage2" { "exec" } else { case })
}

/// Forks; `child` runs in the child, which then exits with its result.
fn fork_child(c: &mut Checks, child: impl FnOnce() -> i32) -> Option<u64> {
    match sys::fork() {
        Ok(0) => sys::exit(child()),
        Ok(pid) => Some(pid),
        Err(e) => {
            c.check(false, format_args!("fork: errno {}", e.0));
            None
        }
    }
}

/// The file with which the parent of `interrupted_wait` says that its next sleep is the wait
/// (its pid follows, so that concurrent cases stay apart).
const WAITING_PREFIX: &str = "/probe_test.waiting.";
/// How often a waiting loop looks before it gives up.
const PATIENCE: u32 = 100_000;

/// The waiting file of the `interrupted_wait` whose parent is `pid`.
fn waiting_file(pid: u64, buf: &mut [u8; 40]) -> &str {
    let prefix = WAITING_PREFIX.as_bytes();
    buf[..prefix.len()].copy_from_slice(prefix);
    let mut num = [0u8; 20];
    let digits = decimal(pid, &mut num);
    let end = prefix.len() + digits.len();
    buf[prefix.len()..end].copy_from_slice(digits.as_bytes());
    core::str::from_utf8(&buf[..end]).unwrap_or(WAITING_PREFIX)
}

/// Waits until process `pid` sleeps in a call.
///
/// For `interrupted_wait`'s child: once the parent has announced the wait (the file exists, so
/// its `fork` and the file calls, which never sleep, are behind it), the parent sleeping means
/// it is in `waitpid`: a signal now arrives during the wait, on one CPU or several.
fn wait_until_waiting(pid: u64) {
    let mut buf = [0u8; 40];
    let file = waiting_file(pid, &mut buf);
    let mut announced = false;
    for _ in 0..PATIENCE {
        if !announced {
            announced = sys::open(file, O_RDONLY).map(sys::close).is_ok();
        } else {
            let mut procs = [ProcInfo::default(); sys::PROC_LIST_MAX];
            let n = sys::proc_list(&mut procs).unwrap_or(0);
            if procs[..n]
                .iter()
                .any(|p| p.pid == pid && p.state == proc_state::SLEEPING)
            {
                return;
            }
        }
        sys::sched_yield();
    }
}

/// `restart` and `eintr`: a child signals the parent while it waits for it.
fn interrupted_wait(c: &mut Checks, restart: bool) {
    let flags = if restart { SA_RESTART } else { 0 };
    let set = sys::sigaction(SIGUSR1, SigHandler::Catch(on_signal), flags, 0);
    c.check(
        set.is_ok(),
        format_args!("catch SIGUSR1 (SA_RESTART: {})", restart),
    );
    let parent = sys::getpid();
    let Some(child) = fork_child(c, || {
        wait_until_waiting(parent); // The signal must arrive during the wait.
        let _ = sys::kill(parent as i64, SIGUSR1);
        yield_a_while();
        5
    }) else {
        return;
    };
    let mut buf = [0u8; 40];
    let announced = sys::open(waiting_file(parent, &mut buf), O_CREAT | O_RDWR).map(sys::close);
    if announced.is_err() {
        // Only on failure: printing sleeps in the console server, and the child takes any
        // sleep after the announcement for the wait.
        c.check(false, format_args!("announce the wait: {:?}", announced));
    }
    let r = sys::waitpid(child as i64, 0);
    if restart {
        c.check(
            r == Ok((child, exited(5))),
            format_args!("the wait is made again and reaps the child: {:?}", r),
        );
    } else {
        c.check(
            r == Err(Errno(EINTR)),
            format_args!("the wait fails with EINTR: {:?}", r),
        );
        let r = sys::waitpid(child as i64, 0);
        c.check(
            r == Ok((child, exited(5))),
            format_args!("a second wait reaps the child: {:?}", r),
        );
    }
    c.check(
        caught(SIGUSR1) == 1,
        format_args!("the handler ran once: {}", caught(SIGUSR1)),
    );
}

/// Bytes per page.
const PAGE: usize = 4096;
/// The size of the buffers of `ipc-copy`.
const COPY_BUF: usize = 5 * PAGE;
/// What the bytes that `ipc-copy` must not touch hold.
const UNTOUCHED: u8 = 0xEE;
/// The transfers of `ipc-copy`: where the client's buffer and the server's start in their first
/// page, the offset in the client's buffer, and how many bytes.
const TRANSFERS: [(usize, usize, usize, usize); 9] = [
    (0, 0, 0, 1),
    (0, 0, 0, PAGE),
    (0, 0, 0, 3 * PAGE),
    (8, 8, 0, 3 * PAGE),           // The pages of both end together.
    (1, 0, 0, 2 * PAGE),           // Never together.
    (PAGE - 1, 3, 0, PAGE + 2),    // One byte in the client's first page.
    (3, PAGE - 1, 5, PAGE + 2),    // One byte in the server's.
    (100, 2000, PAGE - 100, PAGE), // The offset ends the client's first page.
    (4000, 1234, 777, 2 * PAGE + 13),
];

/// A buffer that starts at a page.
#[repr(align(4096))]
struct Pages([u8; COPY_BUF]);

/// The byte at `i` of what `ipc-copy` copies: its period does not divide a page.
fn pattern(i: usize) -> u8 {
    (i % 251) as u8
}

/// Whether `buf` holds the pattern at `at..at + len`, and is untouched elsewhere.
fn copied_exactly(buf: &[u8], at: usize, len: usize) -> bool {
    buf.iter().enumerate().all(|(i, &b)| {
        b == if (at..at + len).contains(&i) {
            pattern(i - at)
        } else {
            UNTOUCHED
        }
    })
}

/// `ipc-copy`: every one of [`TRANSFERS`], in both directions, between this process and a child.
///
/// The operation of a call is twice the transfer's index, plus one for `ipc_write`.
fn ipc_copy(c: &mut Checks) {
    let me = sys::task_self();
    let Some(child) = fork_child(c, || copy_server(me)) else {
        return;
    };
    let server = match sys::ipc_recv() {
        Ok(m) => m.sender,
        Err(e) => return c.check(false, format_args!("the server is ready: errno {}", e.0)),
    };
    let mut pages = Pages([0; COPY_BUF]);
    for (i, &(start, _, offset, len)) in TRANSFERS.iter().enumerate() {
        let (at, end) = (start + offset, start + offset + len);
        pages.0.fill(UNTOUCHED);
        for (j, b) in pages.0[at..end].iter_mut().enumerate() {
            *b = pattern(j);
        }
        let r = sys::ipc_call(server, 2 * i as u64, &mut pages.0[start..end]);
        c.check(
            r == Ok(len as u64) && copied_exactly(&pages.0, at, len),
            format_args!("ipc_read {:?}: {:?}", TRANSFERS[i], r),
        );
        pages.0.fill(UNTOUCHED);
        let r = sys::ipc_call(server, 2 * i as u64 + 1, &mut pages.0[start..end]);
        c.check(
            r == Ok(len as u64) && copied_exactly(&pages.0, at, len),
            format_args!("ipc_write {:?}: {:?}", TRANSFERS[i], r),
        );
    }
    let r = sys::waitpid(child as i64, 0);
    c.check(
        r == Ok((child, exited(CHILD_OK))),
        format_args!("the server served every call: {:?}", r),
    );
}

/// The server of [`ipc_copy`], for the client task `client`: replies with the number of bytes
/// copied, or `-EIO` if they are not the right ones.
fn copy_server(client: u64) -> i32 {
    let mut pages = Pages([0; COPY_BUF]);
    if sys::ipc_send(client, 0, 0).is_err() {
        return CHILD_FAILED;
    }
    for _ in 0..2 * TRANSFERS.len() {
        let Ok(m) = sys::ipc_recv() else {
            return CHILD_FAILED;
        };
        let (_, start, offset, len) = TRANSFERS[m.a as usize / 2];
        pages.0.fill(UNTOUCHED);
        let copied = if m.a % 2 == 0 {
            // More than there is: the kernel stops at the end of the client's buffer.
            sys::ipc_read(m.sender, offset, &mut pages.0[start..start + len + 1])
        } else {
            for (j, b) in pages.0[start..start + len].iter_mut().enumerate() {
                *b = pattern(j);
            }
            sys::ipc_write(m.sender, offset, &pages.0[start..start + len])
        };
        let status = match copied {
            Ok(n) if copied_exactly(&pages.0, start, len) => n as i64,
            Ok(_) => -EIO,
            Err(e) => -e.0,
        };
        if sys::ipc_reply(m.sender, status).is_err() {
            return CHILD_FAILED;
        }
    }
    CHILD_OK
}

/// The buffer lengths of `ipc-message`, around a word, the data of a message and beyond.
const MESSAGE_LENS: [usize; 9] = [0, 1, 7, 8, 9, 63, 64, 65, 200];

/// `ipc-message`: a child checks the message of a call with each of [`MESSAGE_LENS`] bytes.
fn ipc_message(c: &mut Checks) {
    let me = sys::task_self();
    let Some(child) = fork_child(c, || message_server(me)) else {
        return;
    };
    let server = match sys::ipc_recv() {
        Ok(m) => {
            let expected = (m.task, 7, 9, 0, 0, [0; message::DATA_WORDS]);
            c.check(
                (m.sender, m.a, m.b, m.flags, m.space, m.data) == expected,
                format_args!("a notification is two words: {:?}", m),
            );
            m.sender
        }
        Err(e) => return c.check(false, format_args!("the server is ready: errno {}", e.0)),
    };
    for (i, &len) in MESSAGE_LENS.iter().enumerate() {
        // At the end of a page, and across it.
        let mut pages = Pages([UNTOUCHED; COPY_BUF]);
        let start = PAGE - len / 2;
        for (j, b) in pages.0[start..start + len].iter_mut().enumerate() {
            *b = pattern(j + 1);
        }
        let r = sys::ipc_call(server, i as u64, &mut pages.0[start..start + len]);
        c.check(
            r == Ok(len as u64),
            format_args!("the message of {} bytes: {:?}", len, r),
        );
    }
    let r = sys::waitpid(child as i64, 0);
    c.check(
        r == Ok((child, exited(CHILD_OK))),
        format_args!("the server served every call: {:?}", r),
    );
    let r = sys::svc_lookup(svc::MM)
        .and_then(|server| sys::ipc_call(server, mm::OP_FAULT, &mut [0xFF; message::DATA_LEN]));
    c.check(
        r == Err(Errno(EPERM)),
        format_args!("a page fault that the kernel did not report: {:?}", r),
    );
}

/// The server of [`ipc_message`], for the client task `client`: replies with the length of the
/// buffer, or `-EIO` if the message is not right.
fn message_server(client: u64) -> i32 {
    if sys::ipc_send(client, 7, 9).is_err() {
        return CHILD_FAILED;
    }
    let mut reply = None;
    for (i, &len) in MESSAGE_LENS.iter().enumerate() {
        let Ok(m) = sys::ipc_next(reply.take()) else {
            return CHILD_FAILED;
        };
        let data = m
            .bytes()
            .iter()
            .enumerate()
            .all(|(j, &b)| b == if j < len { pattern(j + 1) } else { 0 });
        let good = (m.a, m.b, m.task) == (i as u64, len as u64, client)
            && (m.flags, m.space) == (0, 0)
            && data;
        reply = Some((m.sender, if good { len as i64 } else { -EIO }));
    }
    match reply {
        Some((client, status)) if sys::ipc_reply(client, status).is_ok() => CHILD_OK,
        _ => CHILD_FAILED,
    }
}

/// How far the server of `ipc-reply-recv` has got: its first thread is in the handler, and its
/// second thread has received a call.
static IN_HANDLER: AtomicU32 = AtomicU32::new(0);
static SECOND_CALL: AtomicU32 = AtomicU32::new(0);

/// How long [`wait_for`] waits at most: much longer than [`SETTLE_NS`].
const FLAG_NS: u64 = 5_000_000_000;

/// Lets others run until `flag` is set (or [`FLAG_NS`] have passed).
fn wait_for(flag: &AtomicU32) {
    let end = sys::monotonic_ns().map_or(0, |now| now + FLAG_NS);
    while flag.load(Ordering::SeqCst) == 0 && sys::monotonic_ns().is_ok_and(|now| now < end) {
        sys::sched_yield();
    }
}

/// Long enough for other threads to do a few steps and block: several ticks of the clock.
const SETTLE_NS: u64 = 50_000_000;

/// Lets others run for `ns` nanoseconds.
fn let_others_run(ns: u64) -> sys::Result<()> {
    let end = sys::monotonic_ns()? + ns;
    while sys::monotonic_ns()? < end {
        sys::sched_yield();
    }
    Ok(())
}

/// `ipc-reply-recv`: the server's first thread replies to the first call and waits. A signal
/// interrupts it, and while its handler runs, the second thread receives the same client's second
/// call. If the first thread's `ipc_reply_recv` were made again as it was, it would complete that
/// call with the first one's status.
fn ipc_reply_recv(c: &mut Checks) {
    let me = sys::task_self();
    let Some(child) = fork_child(c, || reply_recv_server(me)) else {
        return;
    };
    let server = match sys::ipc_recv() {
        Ok(m) => m.sender,
        Err(e) => return c.check(false, format_args!("the server is ready: errno {}", e.0)),
    };
    let r = sys::ipc_call(server, 1, &mut []);
    c.check(r == Ok(1), format_args!("the first call: {:?}", r));
    let settled = let_others_run(SETTLE_NS); // The server waits again.
    let r = settled.and_then(|_| sys::kill(child as i64, SIGUSR1));
    c.check(r.is_ok(), format_args!("signal the server: {:?}", r));
    // The first thread is in its handler: a call that came before would end its wait instead.
    let r = let_others_run(SETTLE_NS);
    c.check(r.is_ok(), format_args!("the handler runs: {:?}", r));
    let r = sys::ipc_call(server, 2, &mut []);
    c.check(
        r == Ok(2),
        format_args!("the second call gets its own reply: {:?}", r),
    );
    let r = sys::ipc_call(server, 3, &mut []);
    c.check(
        r == Ok(3),
        format_args!("the interrupted thread receives again: {:?}", r),
    );
    let r = sys::waitpid(child as i64, 0);
    c.check(
        r == Ok((child, exited(CHILD_OK))),
        format_args!("the server served every call: {:?}", r),
    );
}

/// The server of [`ipc_reply_recv`], for the client task `client`: replies with each call's
/// operation.
fn reply_recv_server(client: u64) -> i32 {
    extern "C" fn handler(sig: i32) {
        on_signal(sig);
        IN_HANDLER.store(1, Ordering::SeqCst);
        wait_for(&SECOND_CALL);
    }
    extern "C" fn second_thread(_: u64) {
        wait_for(&IN_HANDLER);
        if let Ok(m) = sys::ipc_recv() {
            SECOND_CALL.store(1, Ordering::SeqCst);
            // The first thread leaves its handler and waits again meanwhile.
            let _ = let_others_run(SETTLE_NS);
            let _ = sys::ipc_reply(m.sender, m.a as i64);
        }
    }
    if sys::sigaction(SIGUSR1, SigHandler::Catch(handler), SA_RESTART, 0).is_err() {
        return CHILD_FAILED;
    }
    let Ok(second) = thread::spawn(second_thread, 0) else {
        return CHILD_FAILED;
    };
    if sys::ipc_send(client, 0, 0).is_err() {
        return CHILD_FAILED;
    }
    let served = sys::ipc_recv()
        .and_then(|m| sys::ipc_reply_recv(m.sender, m.a as i64))
        .and_then(|m| sys::ipc_reply(m.sender, m.a as i64).map(|_| m.a));
    second.join();
    if served == Ok(3) && caught(SIGUSR1) == 1 {
        CHILD_OK
    } else {
        CHILD_FAILED
    }
}

/// How long the children of `fair` compete.
const FAIR_NS: u64 = 1_000_000_000;
/// How many times as many turns as another a child of `fair` may get.
const FAIR_RATIO: i32 = 5;

/// Does `work` until `end`; returns in how many ticks of the clock it got to run (at most 250, to
/// fit an exit status).
fn ticks_seen(end: u64, mut work: impl FnMut()) -> i32 {
    let (mut last, mut seen) = (0, 0);
    loop {
        let now = sys::monotonic_ns().unwrap_or(u64::MAX);
        if now >= end {
            return seen.min(250);
        }
        if now != last {
            last = now;
            seen += 1;
        }
        work();
    }
}

/// `fair`: a client that calls its server without a pause, and two children that never block. The
/// client and the server must not keep the CPU by handing it to each other.
fn fair(c: &mut Checks) {
    let Ok(now) = sys::monotonic_ns() else {
        return c.check(false, format_args!("the clock works"));
    };
    let end = now + FAIR_NS;
    let me = sys::task_self();
    let Some(server) = fork_child(c, || {
        let mut reply = None;
        if sys::ipc_send(me, 0, 0).is_ok() {
            while let Ok(m) = sys::ipc_next(reply.take()) {
                reply = Some((m.sender, 0));
            }
        }
        CHILD_FAILED
    }) else {
        return;
    };
    let task = match sys::ipc_recv() {
        Ok(m) => m.sender,
        Err(e) => return c.check(false, format_args!("the server is ready: errno {}", e.0)),
    };
    let compute = || ticks_seen(end, || ());
    let children = [
        fork_child(c, compute),
        fork_child(c, || {
            ticks_seen(end, || {
                let _ = sys::ipc_call(task, 0, &mut []);
            })
        }),
        fork_child(c, compute),
    ];
    let mut turns = [0; 3];
    for (turn, child) in turns.iter_mut().zip(children) {
        if let Some((_, status)) = child.and_then(|pid| sys::waitpid(pid as i64, 0).ok()) {
            *turn = (status.0 >> 8) & 0xFF;
        }
    }
    let _ = sys::kill(server as i64, SIGTERM);
    let _ = sys::waitpid(server as i64, 0);
    let (min, max) = turns
        .iter()
        .fold((i32::MAX, 0), |(lo, hi), &t| (lo.min(t), hi.max(t)));
    c.check(
        min > 0 && min * FAIR_RATIO >= max,
        format_args!("turns of a spinner, the client, a spinner: {:?}", turns),
    );
}

/// `fault`: a page fault in a child.
fn fault(c: &mut Checks) {
    let Some(child) = fork_child(c, || {
        page_fault();
        CHILD_OK
    }) else {
        return;
    };
    let r = sys::waitpid(child as i64, 0);
    c.check(
        r == Ok((child, killed(SIGSEGV))),
        format_args!("the child died of SIGSEGV: {:?}", r),
    );
}

/// Writes to an unmapped address.
#[expect(unsafe_code)]
fn page_fault() {
    let address = core::ptr::without_provenance_mut::<u64>(8);
    // SAFETY: Not safe at all, on purpose: the first page is never mapped, so
    // the CPU faults before anything is written, and the task ends there.
    unsafe { core::ptr::write_volatile(address, 1) };
}

/// `blocked-ignored`: what happens to a signal sent while it is blocked, depending on whether it
/// is ignored when it is sent, and when it is unblocked. Each child signals itself.
fn blocked_ignored(c: &mut Checks) {
    let cases: [(&str, [SigHandler; 3], WaitStatus); 3] = [
        (
            "ignored when sent, default when unblocked: it terminates",
            [SigHandler::Ignore, SigHandler::Default, SigHandler::Default],
            killed(SIGTERM),
        ),
        (
            "ignored when sent and when unblocked: it is discarded",
            [SigHandler::Ignore, SigHandler::Ignore, SigHandler::Ignore],
            exited(CHILD_OK),
        ),
        (
            "made ignored while pending, then default again: it was discarded",
            [SigHandler::Default, SigHandler::Ignore, SigHandler::Default],
            exited(CHILD_OK),
        ),
    ];
    for (what, [when_sent, meanwhile, when_unblocked], expected) in cases {
        // The child sets `when_sent`, blocks SIGTERM and sends it to itself, then sets
        // `meanwhile` and `when_unblocked`, and unblocks it.
        let Some(child) = fork_child(c, || {
            let ok = sys::sigaction(SIGTERM, when_sent, 0, 0).is_ok()
                && sys::sigprocmask(SIG_BLOCK, bit(SIGTERM)).is_ok()
                && sys::kill(sys::getpid() as i64, SIGTERM).is_ok()
                && sys::sigaction(SIGTERM, meanwhile, 0, 0).is_ok()
                && sys::sigaction(SIGTERM, when_unblocked, 0, 0).is_ok()
                && sys::sigprocmask(SIG_SETMASK, 0).is_ok();
            if ok {
                CHILD_OK
            } else {
                CHILD_FAILED
            }
        }) else {
            return;
        };
        let r = sys::waitpid(child as i64, 0);
        c.check(
            r == Ok((child, expected)),
            format_args!("{}: {:?}", what, r),
        );
    }
}

/// The first bytes of the file open at `fd` (at most 32), as a buffer and its length.
fn head(fd: Result<u64, Errno>) -> Option<([u8; 32], usize)> {
    let fd = fd.ok()?;
    let mut buf = [0u8; 32];
    let n = sys::read(fd, &mut buf);
    let _ = sys::close(fd);
    Some((buf, n.ok()?))
}

/// `files`: the file calls that differ between the architectures.
fn files(c: &mut Checks) {
    let motd = head(sys::open("/etc/motd", O_RDONLY));
    c.check(motd.is_some(), format_args!("open /etc/motd"));
    let relative = head(sys::openat(AT_FDCWD, "etc/motd", O_RDONLY));
    c.check(
        relative == motd,
        format_args!("openat(AT_FDCWD) starts a relative path at the root"),
    );
    let etc = sys::open("/etc", O_RDONLY | O_DIRECTORY);
    c.check(etc.is_ok(), format_args!("open /etc: {:?}", etc));
    let etc = etc.unwrap_or(u64::MAX);
    let in_etc = head(sys::openat(etc, "motd", O_RDONLY));
    c.check(
        in_etc == motd,
        format_args!("openat(/etc, \"motd\") opens /etc/motd"),
    );
    let up = head(sys::openat(etc, "../etc/./motd", O_RDONLY));
    c.check(up == motd, format_args!("openat(/etc, \"../etc/./motd\")"));
    let absolute = head(sys::openat(etc, "/etc/motd", O_RDONLY));
    c.check(
        absolute == motd,
        format_args!("an absolute path ignores the directory"),
    );
    let file = sys::open("/etc/motd", O_RDONLY).unwrap_or(u64::MAX);
    for (dirfd, what, expected) in [
        (file, "a file", ENOTDIR),
        (0, "the terminal", ENOTDIR),
        (13, "a descriptor that is not open", EBADF),
    ] {
        let r = sys::openat(dirfd, "motd", O_RDONLY);
        c.check(
            r == Err(Errno(expected)),
            format_args!("openat relative to {}: {:?}", what, r),
        );
    }
    let _ = sys::close(etc);

    // `dup2`'s special case, which `dup3` does not have.
    let same = sys::dup2(file, file);
    c.check(
        same == Ok(file),
        format_args!("dup2(fd, fd) returns fd: {:?}", same),
    );
    let closed = sys::dup2(13, 13);
    c.check(
        closed == Err(Errno(EBADF)),
        format_args!("dup2(fd, fd) of a closed fd: {:?}", closed),
    );
    let copy = sys::dup2(file, 12);
    c.check(copy == Ok(12), format_args!("dup2 onto 12: {:?}", copy));
    let _ = sys::close(12);
    let _ = sys::close(file);
    legacy_calls(c);
}

/// Calls a system call by number (for the calls that the runtime does not make).
#[cfg(target_arch = "x86_64")]
#[expect(unsafe_code)]
fn raw_call(n: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    // SAFETY: Only used below, with pointers to live, NUL-terminated buffers where the call reads
    // a path, and nothing the kernel writes.
    unsafe { sys::syscall(n, a0, a1, a2, 0, 0, 0) }
}

/// On x86_64: `open`, `dup2` and `dup3`'s checks by number; `ioperm` is gone (devices are granted
/// instead).
#[cfg(target_arch = "x86_64")]
fn legacy_calls(c: &mut Checks) {
    use haisuli_rt::abi::errno::{EINVAL, ENOSYS};
    use haisuli_rt::abi::nr;
    let path = b"/etc/motd\0";
    let fd = raw_call(nr::OPEN, path.as_ptr() as u64, O_RDONLY, 0);
    c.check(fd >= 0, format_args!("x86_64's open: {}", fd));
    let copy = raw_call(nr::DUP2, fd as u64, 11, 0);
    c.check(copy == 11, format_args!("x86_64's dup2: {}", copy));
    let same = raw_call(nr::DUP3, fd as u64, fd as u64, 0);
    c.check(
        same == -EINVAL,
        format_args!("dup3(fd, fd) fails with EINVAL: {}", same),
    );
    let flags = raw_call(nr::DUP3, fd as u64, 10, 1);
    c.check(
        flags == -EINVAL,
        format_args!("dup3 with flags fails with EINVAL: {}", flags),
    );
    let ioperm = raw_call(173, 0x3F8, 8, 1);
    c.check(
        ioperm == -ENOSYS,
        format_args!("there is no ioperm: {}", ioperm),
    );
    for fd in [fd as u64, 11] {
        let _ = sys::close(fd);
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn legacy_calls(_: &mut Checks) {}

/// `clock`: `clock_gettime(CLOCK_MONOTONIC)` never goes back, and advances while the program
/// waits (it counts the scheduler's ticks, so it moves in their steps).
fn clock(c: &mut Checks) {
    let start = sys::monotonic_ns();
    c.check(start.is_ok(), format_args!("read the clock: {:?}", start));
    let start = start.unwrap_or(0);
    let mut last = start;
    let mut went_back = false;
    for _ in 0..PATIENCE {
        let now = sys::monotonic_ns().unwrap_or(0);
        went_back |= now < last;
        last = now;
        if now > start {
            break;
        }
        sys::sched_yield();
    }
    c.check(!went_back, format_args!("it never went back"));
    c.check(
        last > start,
        format_args!("it advanced: {} ns to {} ns", start, last),
    );
}

/// `devices`: the console's description, and what an unprivileged program may not do.
fn devices(c: &mut Checks) {
    use device::{KIND_UART_16550, KIND_UART_PL011, NO_IRQ, SPACE_MMIO, SPACE_PORTS};
    match sys::device_info(device::CONSOLE) {
        Ok(info) => {
            println!(
                "console: {} kind {} space {} base {:#x} len {} irq {}",
                info.name(),
                info.kind,
                info.space,
                info.base,
                info.len,
                info.irq
            );
            c.check(
                [KIND_UART_16550, KIND_UART_PL011].contains(&info.kind)
                    && [SPACE_PORTS, SPACE_MMIO].contains(&info.space)
                    && info.len > 0
                    && info.irq != NO_IRQ
                    && !info.name().is_empty(),
                format_args!("the console is a UART with registers and an interrupt"),
            );
        }
        Err(e) => c.check(false, format_args!("device_info(CONSOLE): {:?}", e)),
    }
    let none = sys::device_info(99);
    c.check(
        none == Err(Errno(ENODEV)),
        format_args!("no device 99: {:?}", none),
    );
    for id in [device::CONSOLE, 99] {
        let grant = sys::device_grant(id);
        c.check(
            grant == Err(Errno(EPERM)),
            format_args!(
                "an ordinary program is granted no device ({}): {:?}",
                id, grant
            ),
        );
    }
}

/// `task-exit`: a child ends its task behind the process server's back.
fn task_exit(c: &mut Checks) {
    let Some(child) = fork_child(c, || sys::task_exit()) else {
        return;
    };
    let r = sys::waitpid(child as i64, 0);
    c.check(
        r == Ok((child, exited(0))),
        format_args!("the child is reported as exited with status 0: {:?}", r),
    );
}

/// `two-signals`: two blocked signals, unblocked at once.
fn two_signals(c: &mut Checks) {
    let both = bit(SIGUSR1) | bit(SIGUSR2);
    for sig in [SIGUSR1, SIGUSR2] {
        let set = sys::sigaction(sig, SigHandler::Catch(on_signal), 0, 0);
        c.check(set.is_ok(), format_args!("catch signal {}", sig));
    }
    let blocked = sys::sigprocmask(SIG_BLOCK, both);
    c.check(blocked.is_ok(), format_args!("block them"));
    let me = sys::getpid() as i64;
    let sent = (sys::kill(me, SIGUSR1), sys::kill(me, SIGUSR2));
    c.check(
        sent == (Ok(()), Ok(())),
        format_args!("send both: {:?}", sent),
    );
    c.check(
        (caught(SIGUSR1), caught(SIGUSR2)) == (0, 0),
        format_args!("while blocked, no handler runs"),
    );
    let old = sys::sigprocmask(SIG_SETMASK, 0);
    c.check(
        old == Ok(both),
        format_args!("unblock both (the mask was {:?})", old),
    );
    let counts = (caught(SIGUSR1), caught(SIGUSR2));
    c.check(
        counts == (1, 1),
        format_args!(
            "both handlers ran once by the time sigprocmask returned: {:?}",
            counts
        ),
    );
    let mask = sys::sigprocmask(SIG_BLOCK, 0);
    c.check(
        mask == Ok(0),
        format_args!("the handlers restored the mask: {:?}", mask),
    );
}

/// `pause-race`: the parent signals a child that is about to pause.
///
/// On one CPU, the process server gets the parent's `kill` before the child has run. So it turns
/// the signal into an upcall, which the child enters when it next comes out of the kernel: that is
/// from its `pause`, which must not go to sleep then.
///
/// Unless a tick interrupts the child on its way to `pause`: then the handler runs first, and the
/// `pause` rightly sleeps (the race that POSIX has `sigsuspend` for). That is rare, but it happens
/// on a busy host, so a child that sleeps is given up for another one. Without the server's care,
/// all of them sleep.
fn pause_race(c: &mut Checks) {
    /// Children that are tried.
    const TRIES: usize = 5;
    /// How long a child may take: much longer than it needs.
    const PATIENCE_NS: u64 = 1_000_000_000;

    let set = sys::sigaction(SIGUSR1, SigHandler::Catch(on_signal), 0, 0);
    c.check(set.is_ok(), format_args!("catch SIGUSR1"));
    for _ in 0..TRIES {
        let Some(child) = fork_child(c, || {
            // The child's first request: nothing may come before it.
            let e = sys::pause();
            if e == Errno(EINTR) && caught(SIGUSR1) == 1 {
                CHILD_OK
            } else {
                CHILD_FAILED
            }
        }) else {
            return;
        };
        // Nothing may come before this either.
        let sent = sys::kill(child as i64, SIGUSR1);
        let end = sys::monotonic_ns().map_or(0, |now| now + PATIENCE_NS);
        let r = loop {
            match sys::waitpid(child as i64, WNOHANG) {
                Ok((0, _)) if sys::monotonic_ns().is_ok_and(|now| now < end) => {
                    sys::sched_yield();
                }
                r => break r,
            }
        };
        if sent.is_ok() && matches!(r, Ok((0, _))) {
            let _ = sys::kill(child as i64, SIGKILL);
            let _ = sys::waitpid(child as i64, 0);
            continue;
        }
        c.check(sent.is_ok(), format_args!("signal the child: {:?}", sent));
        c.check(
            r == Ok((child, exited(CHILD_OK))),
            format_args!(
                "the child's pause ended with EINTR once its handler ran: {:?}",
                r
            ),
        );
        return;
    }
    c.check(false, format_args!("{} children slept in pause", TRIES));
}

/// `exec`, first stage: failed `execve`s, then one that keeps the program's state.
fn exec(c: &mut Checks) {
    for (path, errno, what) in [
        ("/bin/nope", ENOENT, "a missing file"),
        ("/etc/motd", ENOEXEC, "a file that is not a program"),
        ("/bin", EACCES, "a directory"),
    ] {
        let e = sys::execve(path, &[path], &[]);
        c.check(
            e == Errno(errno),
            format_args!("execve of {} fails: errno {}", what, e.0),
        );
    }
    let big = [b'x'; 3000];
    let big = core::str::from_utf8(&big).unwrap_or("");
    let e = sys::execve(SELF, &["probe_test", big, big], &[]);
    c.check(
        e == Errno(E2BIG),
        format_args!("execve of too many arguments fails: errno {}", e.0),
    );
    // What must cross the `execve`: the pids, a descriptor, the mask, the
    // ignored signals; and what must not: the handlers.
    let prepared = sys::sigaction(SIGUSR1, SigHandler::Catch(on_signal), 0, 0).is_ok()
        && sys::sigaction(SIGUSR2, SigHandler::Ignore, 0, 0).is_ok()
        && sys::sigprocmask(SIG_SETMASK, bit(SIGHUP)).is_ok();
    c.check(
        prepared,
        format_args!("catch SIGUSR1, ignore SIGUSR2, block SIGHUP"),
    );
    let fd = match sys::open(EXEC_FILE, O_CREAT | O_RDWR | O_TRUNC) {
        Ok(fd) => {
            let _ = sys::write(fd, EXEC_FILE_TEXT);
            let _ = sys::close(fd);
            sys::open(EXEC_FILE, O_RDONLY)
        }
        Err(e) => Err(e),
    };
    c.check(fd.is_ok(), format_args!("open {}: {:?}", EXEC_FILE, fd));
    let Ok(fd) = fd else {
        return;
    };
    if c.failed {
        return;
    }
    let (mut pid, mut ppid, mut fd_buf) = ([0u8; 20], [0u8; 20], [0u8; 20]);
    let argv = [
        "probe_test",
        "exec-stage2",
        decimal(sys::getpid(), &mut pid),
        decimal(sys::getppid(), &mut ppid),
        decimal(fd, &mut fd_buf),
        "two words",
        "ünï",
    ];
    let e = sys::execve(SELF, &argv, &EXEC_ENV);
    c.check(
        false,
        format_args!("execve of probe_test itself: errno {}", e.0),
    );
}

/// `n` in decimal, written into `buf`.
fn decimal(mut n: u64, buf: &mut [u8; 20]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    core::str::from_utf8(&buf[i..]).unwrap_or("0")
}

/// Parses what [`decimal`] wrote.
fn parse(s: Option<&str>) -> Option<u64> {
    s?.parse().ok()
}

/// `exec`, second stage: the program after `execve`.
///
/// Its arguments are `exec-stage2 PID PPID FD` and then two more to check.
fn exec_stage2(c: &mut Checks, info: haisuli_rt::StartInfo) {
    let mut args = info.args();
    let expected = ["probe_test", "exec-stage2"];
    let head_ok = expected.iter().all(|&e| args.next() == Some(e));
    let (pid, ppid, fd) = (parse(args.next()), parse(args.next()), parse(args.next()));
    let tail_ok = args.next() == Some("two words") && args.next() == Some("ünï");
    let all_read = args.next().is_none();
    c.check(
        head_ok && tail_ok && all_read && pid.is_some() && ppid.is_some() && fd.is_some(),
        format_args!("the arguments arrived intact"),
    );
    let mut env = info.env();
    let env_ok = EXEC_ENV.iter().all(|&e| env.next() == Some(e)) && env.next().is_none();
    c.check(env_ok, format_args!("the environment arrived intact"));
    let (now_pid, now_ppid) = (sys::getpid(), sys::getppid());
    c.check(
        Some(now_pid) == pid && Some(now_ppid) == ppid,
        format_args!("same pid and parent: {} {}", now_pid, now_ppid),
    );
    let mask = sys::sigprocmask(SIG_SETMASK, 0);
    c.check(
        mask == Ok(bit(SIGHUP)),
        format_args!("the signal mask is kept: {:?}", mask),
    );
    let mut buf = [0u8; 32];
    let n = sys::read(fd.unwrap_or(0), &mut buf).unwrap_or(0);
    c.check(
        &buf[..n] == EXEC_FILE_TEXT,
        format_args!("the open descriptor is kept"),
    );
    let grant = sys::device_grant(device::CONSOLE);
    c.check(
        grant == Err(Errno(EPERM)),
        format_args!("no privileges: device_grant fails: {:?}", grant),
    );
    // The dispositions, by what the signals do to a child that inherits them:
    // the handler of SIGUSR1 is gone (it would run in the new image, and the
    // child would survive), SIGUSR2 is still ignored.
    for (sig, expected, what) in [
        (
            SIGUSR1,
            killed(SIGUSR1),
            "caught SIGUSR1 is back to its default action",
        ),
        (
            SIGUSR2,
            exited(CHILD_OK),
            "ignored SIGUSR2 is still ignored",
        ),
    ] {
        let Some(child) = fork_child(c, || {
            let _ = sys::kill(sys::getpid() as i64, sig);
            CHILD_OK
        }) else {
            return;
        };
        let r = sys::waitpid(child as i64, 0);
        c.check(
            r == Ok((child, expected)),
            format_args!("{}: {:?}", what, r),
        );
    }
}

/// `spaces`: every process sees its own memory, however often the CPU changes address spaces.
fn spaces(c: &mut Checks) {
    /// More than the kernel's 8 ids per CPU (`IDS` in `kernel/tlb.rs`), and few enough for its
    /// 16 tasks.
    const PROCESSES: u32 = 10;
    const ROUNDS: u32 = 2000;
    /// At the same address in every process, in a page that `fork` copied.
    static MINE: AtomicU32 = AtomicU32::new(u32::MAX);
    let mut children = [None; PROCESSES as usize];
    for (i, child) in (0..PROCESSES).zip(children.iter_mut()) {
        *child = fork_child(c, || {
            for round in 0..ROUNDS {
                let value = i * ROUNDS + round;
                MINE.store(value, Ordering::Relaxed);
                sys::sched_yield();
                if MINE.load(Ordering::Relaxed) != value {
                    return CHILD_FAILED;
                }
            }
            CHILD_OK
        });
    }
    let mut good = 0;
    for pid in children.into_iter().flatten() {
        good += u32::from(sys::waitpid(pid as i64, 0) == Ok((pid, exited(CHILD_OK))));
    }
    c.check(
        good == PROCESSES,
        format_args!("{} of {} processes kept their memory", good, PROCESSES),
    );
}

/// `log N`: numbered lines in the kernel's log.
fn log_lines(c: &mut Checks, n: u64) {
    for i in 0..n {
        let mut line = *b"[probe] line 0000000000 of the log\n";
        let mut rest = i;
        for digit in line[13..23].iter_mut().rev() {
            *digit = b'0' + (rest % 10) as u8;
            rest /= 10;
        }
        sys::debug_log(&line);
    }
    c.check(true, format_args!("logged {} lines", n));
}

/// `exec-loop N [PID]`: `execve`s itself `N` more times, then checks that its
/// pid is still `PID` (the pid of the first one).
fn exec_loop(c: &mut Checks, n: u64, pid: Option<u64>) {
    let pid = pid.unwrap_or_else(sys::getpid);
    if n == 0 {
        let now = sys::getpid();
        c.check(
            now == pid,
            format_args!("the pid survived every execve: {}", now),
        );
        return;
    }
    let (mut n_buf, mut pid_buf) = ([0u8; 20], [0u8; 20]);
    let argv = [
        "probe_test",
        "exec-loop",
        decimal(n - 1, &mut n_buf),
        decimal(pid, &mut pid_buf),
    ];
    let e = sys::execve(SELF, &argv, &[]);
    c.check(
        false,
        format_args!("execve, {} from the end: errno {}", n, e.0),
    );
}
