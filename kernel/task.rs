// SPDX-License-Identifier: MIT

//! Tasks and threads.
//!
//! Tasks, their threads, the scheduler of every CPU and inter-process communication.
//!
//! A *task* is a private address space with its file descriptors, mailbox and privileges; a
//! *thread* is an execution context in it (a kernel stack and saved registers, see
//! [`crate::arch::context`]). A task starts with one thread, its *leader*, whose id is also the
//! task's id; `clone` adds threads, `exit` ends one, and the task ends when its last thread does
//! (or when it is killed, faults or calls `task_exit`: then all of its threads end). All
//! user-to-kernel transitions save the user registers (a [`UserContext`]) at the top of the
//! thread's kernel stack.
//!
//! Every CPU runs the same scheduler over all threads: a thread is *runnable* if it is ready,
//! on no CPU, and its task is alive and not stopped; each CPU takes the next runnable thread after
//! the one it ran last (round robin). A thread runs until it blocks or yields, or until the
//! periodic tick finds that it has had its quantum while another thread waits: then it is
//! preempted on its way back to user mode. A CPU with nothing to run idles in its own context
//! ([`idle`]) until an interrupt: its tick, a device IRQ (which reaches the boot CPU only), or a
//! *reschedule IPI*, which other CPUs send when they make a thread runnable, or when a thread
//! running there must stop, end or enter an upcall.
//!
//! A task never vanishes from under a CPU. Ending it only marks it *dying*: its threads that are
//! on no CPU end at once, the others are marked killed and end themselves the next time they
//! return to user mode or block (their CPU is interrupted so that this happens soon). Its address
//! space and file descriptors are freed ([`reap`]) only once none of its threads is on a CPU any
//! more, and no other task's call is copying to or from its memory (a *pin*, see
//! [`ipc_transfer`]). A slot is not reused before that.
//!
//! IPC comes in two flavours:
//!
//! - Asynchronous notifications ([`ipc_send`]): two words into a small per-task mailbox; the
//!   kernel uses the same path for IRQs.
//! - Synchronous calls ([`ipc_call`]): the calling thread blocks until the server replies. While
//!   the call is pending, the server may copy data from and to the client's buffer (`ipc_read` /
//!   `ipc_write`), as far as the call's [`Access`] allows. So requests of any size need no kernel
//!   buffering, and a server can defer a reply (e.g. a console `read` until a line has been typed)
//!   without blocking itself. Every thread has at most one call outstanding, so callers simply
//!   queue in the thread table. Calls are addressed to tasks; any thread of the server may
//!   receive them, and replies go to the calling thread. The first bytes of the buffer travel
//!   with the message, so that the server of a small request need not fetch them, and a server
//!   replies and waits for the next request in one system call ([`ipc_reply_recv`]).
//!
//! The kernel knows nothing about POSIX processes. Process ids, parents and children, exit
//! statuses, process groups, sessions and signals are the business of the process server, which
//! the kernel knows only as the *task manager*: the task registered as service [`svc::PROC`]. It
//! alone may use the task control calls, the mechanisms that processes and signals are built on:
//! copying a task ([`task_fork`]), ending ([`task_kill`]), stopping and continuing one, making one
//! enter a handler ([`task_upcall`]), and running a program from the file system, in a task
//! ([`task_exec`]) or a new one ([`task_spawn`]). A task that ends by itself (with
//! [`end_current`], or when its last thread exits) is reported to it with a kernel notification.
//!
//! Nor does the kernel manage memory. The task it starts first, from the first boot module, is
//! the *memory manager* (the memory server, registered as [`svc::MM`] for good): it has every
//! free frame of memory, builds the address space of every other task (a task runs in the
//! address space it is started with, [`task_spawn`], [`task_exec`], [`task_fork`]), and gets it
//! back once nothing uses it any more (a kernel notification, [`KMSG_SPACE_FREE`]). The kernel
//! forwards it the memory system calls (`mmap`, ...) as calls that a thread makes: a call the
//! kernel makes on a thread's behalf ([`forward`]) carries the system call's arguments, which the
//! server gets with the message.
//!
//! All scheduler state lives in one `Table` behind a [`Lock`]. Functions take it for short,
//! explicit scopes and always release it before switching context or idling. What a CPU knows
//! about the thread it runs ([`CURRENT`], [`current_tid`], [`current_space`]) needs no lock.
//!
//! A thread that blocks in a call hands its CPU straight to the server's waiting thread, and a
//! server that waits again after a reply hands it back ([`leave`]). Nobody else waits longer for
//! that: the threads that pass a CPU on to each other share one quantum, and the round robin
//! goes on from where it was.

use crate::arch::percpu::{self, MAX_CPUS};
use crate::arch::upcall::{Frame, SavedContext};
use crate::arch::{self, context, CpuInterrupts, IoPermissions, IoPorts, Processor};
use crate::arch::{UserContext, UserRegs};
use crate::platform::{Board, BootInfo, Machine, Module};
use crate::program::{self, Args};
use crate::sync::{Guard, Lock};
use crate::upcall::{is_user_address, Upcall};
use crate::vmm::AddressSpace;
use crate::{elf, files, irq, tlb, vmm};
use core::hint::spin_loop;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use haisuli_abi::clone::THREAD_FLAGS;
use haisuli_abi::errno::*;
use haisuli_abi::exec;
use haisuli_abi::fcntl::{AT_FDCWD, F_DUPFD, F_GETFD, OPEN_MAX};
use haisuli_abi::{console, message, nr, svc, task_state, upcall, vfs, TaskInfo, TASK_INFO_LEN};
use haisuli_abi::{ProgramImage, IMAGE_LEN};
use haisuli_abi::{KMSG_FILES_CLOSED, KMSG_IRQ, KMSG_SPACE_FREE};
use haisuli_abi::{KMSG_TASK_EXIT, KMSG_TASK_FAULT, PID_KERNEL};

/// Thread slots: every thread of every task. A task's id is its leader's slot + 1.
pub(crate) const MAX_THREADS: usize = 64;
/// The most tasks at once (each takes the slot of its leader thread).
pub(crate) const MAX_TASKS: usize = 16;
const MBOX_SIZE: usize = 8;
const NAME_LEN: usize = 16;
/// A file descriptor that is not open.
const NO_FD: u8 = u8::MAX;
/// Descriptors per task.
const FDS: usize = OPEN_MAX as usize;
/// [`Thread::cpu`] of a thread that is on no CPU.
const NO_CPU: usize = usize::MAX;
/// [`Cpu::current`] of a CPU that idles.
const IDLE: usize = usize::MAX;
/// Ticks a thread may run before another runnable thread may take its CPU.
const QUANTUM_TICKS: u32 = 2;
/// Ticks after which an idle CPU looks at the scheduler, even if nobody told it to.
const IDLE_CHECK_TICKS: u32 = 10;
/// Address spaces waiting to go back to the memory manager: one per task slot, and more, so
/// that a task that `execve`s does not wait for room.
const RELEASED_MAX: usize = 2 * MAX_THREADS;

// What each CPU runs, for the CPU itself to read without the scheduler's lock: only the CPU
// writes it (in `run`, `pick`), and none of it changes while the thread is on the CPU.

/// The thread slot the CPU runs, or [`IDLE`].
static CURRENT: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(IDLE) }; MAX_CPUS];
/// The slot of that thread's task.
static CURRENT_TASK: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(IDLE) }; MAX_CPUS];

/// The task id of the memory manager, once it has started (0 before): it is never another one.
static MEMORY_MANAGER: AtomicU64 = AtomicU64::new(0);

/// The task id of the file system server, once it has registered (0 before): it is never another
/// one, for the kernel panics if it ends.
static FILE_SERVER: AtomicU64 = AtomicU64::new(0);

/// The open files (a bit for each handle) that each thread's system call holds a reference to
/// ([`Description`]).
///
/// Only the thread itself changes its own, while it runs; when it ends, whoever ends it drops the
/// references ([`Table::set_state`]): a thread that is killed while it waits for a server never
/// runs again, and the variables on its kernel stack are never dropped.
static USING: [AtomicU64; MAX_THREADS] = [const { AtomicU64::new(0) }; MAX_THREADS];

/// The result of each thread's last call: set by `ipc_reply` (or to -EPIPE if the server dies,
/// -EINTR if an upcall interrupts the call) under the scheduler's lock, before the thread
/// becomes ready, and read by the thread when it runs again.
static CALL_RESULT: [AtomicI64; MAX_THREADS] = [const { AtomicI64::new(0) }; MAX_THREADS];

// Per-CPU hints that let the frequent paths (the tick, the return from an interrupt, an idle
// CPU waking up) skip the scheduler's lock when they have nothing to do: the lock is shared by
// every CPU, and the fewer CPUs wait for it, the better it works. They are only hints: whoever
// acts on one takes the lock and looks at the real state.

/// Ticks since the CPU picked a thread (or last looked, while idle).
static TICKS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
/// Something may concern the thread the CPU runs (it must end, stop or enter an upcall, or
/// give way): look on the way back to user mode. Set for whatever happens while the thread is on
/// the CPU ([`Table::kick`], [`tick`]), and when it gets there with an upcall ([`run`]).
static ATTENTION: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// An idle CPU was told that there may be work.
static KICKED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// The thread running on the CPU made another one runnable and did not wake an idle CPU for it
/// yet (see [`Table::make_ready_later`]).
static KICK_LATER: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// The CPUs (one bit each) that this CPU is to interrupt once it lets go of the scheduler's
/// lock (see [`TableGuard`]).
static IPIS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
const _: () = assert!(MAX_CPUS <= 32, "IPI sets are u32 bit masks");
/// Tasks that are dying, for [`reap`] to look at.
static DYING: AtomicUsize = AtomicUsize::new(0);

/// What a thread is doing.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum State {
    /// The slot is free.
    Unused,
    /// Reserved for a task being created (`task_fork`, `task_spawn`).
    New,
    /// Running (see [`Thread::cpu`]) or ready to.
    Ready,
    BlockedRecv,
    /// In `ipc_call`, waiting for the server's reply.
    BlockedCall,
    /// Waiting for a well-known service to register.
    BlockedService,
    /// Ended. Its context may still be on its way off its CPU: the slot is free once
    /// [`context::on_cpu`] says it is not.
    Exited,
}
/// How many states there are.
const STATES: usize = State::Exited as usize + 1;

#[derive(Clone, Copy)]
struct Msg {
    from: u64,
    a: u64,
    b: u64,
}

/// What the server of a call may do with the client's buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// Only `ipc_read` (e.g. the buffer of a forwarded `write()`).
    ReadOnly,
    /// Only `ipc_write` (e.g. the buffer of a forwarded `read()`).
    WriteOnly,
    /// Both (an explicit `ipc_call`).
    ReadWrite,
}

impl Access {
    fn allows(self, to_client: bool) -> bool {
        match self {
            Access::ReadOnly => !to_client,
            Access::WriteOnly => to_client,
            Access::ReadWrite => true,
        }
    }
}

/// The outstanding `ipc_call` of a thread in `State::BlockedCall`.
#[derive(Clone, Copy)]
struct Call {
    /// The server's task id.
    server: u64,
    op: u64,
    buf: u64,
    len: u64,
    access: Access,
    /// Arrival order, so the server receives calls first come, first served.
    seq: u64,
    /// Whether the server has picked the call up with `ipc_recv` yet.
    received: bool,
    /// Whether an upcall may interrupt the call (a terminal `read`).
    interruptible: bool,
    /// Whether the kernel made the call on the thread's behalf ([`Origin`]).
    forwarded: bool,
    /// The address space of the caller's task when it called (which the memory manager learns
    /// with the message).
    space: AddressSpace,
    /// What the message carries: the arguments of an [`Origin::Forwarded`] call, or the start of
    /// the buffer.
    data: [u64; message::DATA_WORDS],
}

/// A thread: an execution context in a task.
#[derive(Clone, Copy)]
struct Thread {
    /// Changed only with [`Table::set_state`] and [`Table::set_thread`].
    state: State,
    /// The slot of its task.
    task: usize,
    /// The CPU running it, or [`NO_CPU`].
    cpu: usize,
    /// Its task is ending: the thread must end as soon as it can (it was running then).
    killed: bool,
    /// `task_exec` waits for this thread, which it ended, to leave its CPU: the slot is not
    /// free before it has seen that.
    held: bool,
    /// An upcall to enter on the way back to user mode.
    upcall: Option<Upcall>,
    call: Call,
}

impl Thread {
    const EMPTY: Thread = Thread {
        state: State::Unused,
        task: 0,
        cpu: NO_CPU,
        killed: false,
        held: false,
        upcall: None,
        call: Call {
            server: 0,
            op: 0,
            buf: 0,
            len: 0,
            access: Access::ReadWrite,
            seq: 0,
            received: false,
            interruptible: false,
            forwarded: false,
            space: AddressSpace::NONE,
            data: [0; message::DATA_WORDS],
        },
    };

    /// Whether the thread exists and has not ended.
    fn live(&self) -> bool {
        matches!(
            self.state,
            State::Ready | State::BlockedRecv | State::BlockedCall | State::BlockedService
        )
    }

    /// Whether the thread sleeps in a wait that an upcall interrupts.
    fn interruptible(&self) -> bool {
        match self.state {
            State::BlockedRecv | State::BlockedService => true,
            State::BlockedCall => self.call.interruptible,
            _ => false,
        }
    }
}

/// Whether a task slot is in use.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Life {
    Unused,
    /// Reserved for a task being created.
    New,
    Alive,
    /// Ended, but a CPU may still be using it (see the module documentation).
    Dying,
}

struct Task {
    life: Life,
    /// The task id: its leader's thread id.
    id: u64,
    /// Stopped by the task manager, until it continues the task: its threads keep their state
    /// but do not run.
    stopped: bool,
    /// Threads that have not ended.
    threads: usize,
    /// Calls of other tasks that are copying from or to this task's memory.
    pins: usize,
    /// File descriptors: the open file description each refers to ([`files`]),
    /// or [`NO_FD`].
    fds: [u8; FDS],
    space: AddressSpace,
    /// The devices granted to the task (by id, one bit each), whose registers it may have mapped.
    devices: u64,
    mbox: [Msg; MBOX_SIZE],
    mb_head: usize,
    mb_len: usize,
    name: Name,
    /// Whether the task may be granted devices, bind IRQs and register services.
    ///
    /// Boot modules may; a copy made with `task_fork` may not.
    privileged: bool,
    /// The I/O ports that devices granted to the task have (on an architecture with ports).
    io: IoPorts,
    /// IRQ lines that fired and have not been delivered by `ipc_recv` yet, one bit each.
    irq_pending: u64,
}
const _: () = assert!(irq::LINES <= 64, "pending IRQ lines are u64 bit masks");

impl Task {
    const EMPTY: Task = Task {
        life: Life::Unused,
        id: 0,
        stopped: false,
        threads: 0,
        pins: 0,
        fds: [NO_FD; FDS],
        space: AddressSpace::NONE,
        devices: 0,
        mbox: [Msg {
            from: 0,
            a: 0,
            b: 0,
        }; MBOX_SIZE],
        mb_head: 0,
        mb_len: 0,
        name: Name([0; NAME_LEN]),
        privileged: false,
        io: IoPorts::NONE,
        irq_pending: 0,
    };

    fn alive(&self) -> bool {
        self.life == Life::Alive
    }
}

/// A task name (NUL-padded).
#[derive(Clone, Copy)]
struct Name([u8; NAME_LEN]);

impl Name {
    fn new(s: &[u8]) -> Name {
        let mut n = [0; NAME_LEN];
        let len = s.len().min(NAME_LEN - 1);
        n[..len].copy_from_slice(&s[..len]);
        Name(n)
    }
}

impl core::fmt::Display for Name {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let n = self.0.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
        f.write_str(core::str::from_utf8(&self.0[..n]).unwrap_or("?"))
    }
}

/// What the scheduler knows about a CPU.
#[derive(Clone, Copy)]
struct Cpu {
    /// Whether the CPU runs the scheduler.
    online: bool,
    /// The thread slot it runs, or [`IDLE`].
    current: usize,
    /// The thread slot it picked last: the round robin goes on after it. (Not one that got the
    /// CPU from another thread, see [`leave`]: it had no turn of its own.)
    last: usize,
    /// The current thread has had its quantum and another one waits: switch on the way back to
    /// user mode.
    resched: bool,
}

impl Cpu {
    const OFFLINE: Cpu = Cpu {
        online: false,
        current: IDLE,
        // So that the first scan starts at slot 0: boot tasks start in order.
        last: MAX_THREADS - 1,
        resched: false,
    };
}

struct Table {
    threads: [Thread; MAX_THREADS],
    /// The threads in each [`State`], as sets (see [`slots`]): so that nobody has to look at
    /// every slot to find the few that matter.
    in_state: [u64; STATES],
    /// Tasks, in the slot of their leader thread.
    tasks: [Task; MAX_THREADS],
    cpus: [Cpu; MAX_CPUS],
    /// The CPUs (one bit each) that idle with nothing to do (and may be halted): they need an
    /// IPI to notice work.
    idle_cpus: u32,
    call_seq: u64,
    /// Well-known services: task registered for each service id (0 = none).
    services: [u64; svc::MAX as usize],
    /// Slots of tasks that ended themselves, not yet reported to the task manager.
    ///
    /// Such a slot is not reused before the report, so the id in it stays unambiguous.
    ended: u64,
    /// Slots of tasks that faulted, not yet reported to the task manager.
    faulted: u64,
    /// Address spaces that nothing uses any more, not yet reported to the memory manager
    /// ([`KMSG_SPACE_FREE`]); the first `released_len`.
    released: [AddressSpace; RELEASED_MAX],
    released_len: usize,
    /// Open files (a bit for each handle) that nothing refers to any more, not yet reported to the
    /// file system server ([`KMSG_FILES_CLOSED`]).
    closed: u64,
    /// Whether the CPUs may run threads yet (see [`start`]).
    started: bool,
    /// Where the search for a free slot starts: after the last one taken. Ids are handed out
    /// round robin, so an id that was just freed is the last to be used again.
    next_slot: usize,
}

impl Table {
    /// Changes the state of thread `slot`.
    fn set_state(&mut self, slot: usize, state: State) {
        self.in_state[self.threads[slot].state as usize] &= !(1 << slot);
        self.in_state[state as usize] |= 1 << slot;
        self.threads[slot].state = state;
        if state == State::Exited {
            for file in slots(USING[slot].swap(0, Ordering::Relaxed)) {
                self.release_file(file as u8);
            }
        }
    }

    /// Drops a reference to open file `handle`. The last one closes the file: the file system
    /// server hears of it with its next message. Nothing before that can tell the difference, so
    /// it is not woken up.
    fn release_file(&mut self, handle: u8) {
        if files::release(handle) {
            self.file_closed(handle);
        }
    }

    /// Notes that nothing refers to open file `handle` any more, and frees the handle: the server
    /// hears that the file is closed before it is asked to open another one under it.
    fn file_closed(&mut self, handle: u8) {
        self.closed |= 1 << handle;
        files::free(handle);
    }

    /// Puts `thread` into `slot`.
    fn set_thread(&mut self, slot: usize, thread: Thread) {
        self.set_state(slot, thread.state);
        self.threads[slot] = thread;
    }

    /// The threads in state `state`.
    fn threads_in(&self, state: State) -> impl Iterator<Item = usize> {
        slots(self.in_state[state as usize])
    }

    /// The threads that may run now on a CPU that looks for work.
    fn waiting(&self) -> impl Iterator<Item = usize> + '_ {
        self.threads_in(State::Ready).filter(|&i| self.runnable(i))
    }

    /// The thread slot running on this CPU.
    ///
    /// # Panics
    ///
    /// Panics on a CPU that idles: only threads make system calls.
    fn me(&self) -> usize {
        let slot = self.cpus[percpu::index()].current;
        assert!(slot != IDLE, "no thread runs on this CPU");
        slot
    }

    /// The slot of the running thread's task.
    fn my_task(&self) -> usize {
        self.threads[self.me()].task
    }

    /// The running thread's task.
    fn cur(&self) -> &Task {
        &self.tasks[self.my_task()]
    }

    fn cur_mut(&mut self) -> &mut Task {
        let slot = self.my_task();
        &mut self.tasks[slot]
    }

    /// The slot of a live task. tid = slot + 1.
    fn live_slot(&self, tid: u64) -> Option<usize> {
        if tid == 0 || tid > MAX_THREADS as u64 {
            return None;
        }
        let slot = (tid - 1) as usize;
        self.tasks[slot].alive().then_some(slot)
    }

    /// The slot of live thread `id`, of a live task. id = slot + 1.
    fn thread_slot(&self, id: u64) -> Option<usize> {
        if id == 0 || id > MAX_THREADS as u64 {
            return None;
        }
        let slot = (id - 1) as usize;
        let th = &self.threads[slot];
        (th.live() && self.tasks[th.task].alive()).then_some(slot)
    }

    /// A slot for a new thread: no thread, no task (a task keeps its leader's slot until it is
    /// gone), and no unreported end.
    fn free_slot(&self) -> Option<usize> {
        let unreported = self.ended | self.faulted;
        (0..MAX_THREADS)
            .map(|off| (self.next_slot + off) % MAX_THREADS)
            .find(|&i| {
                let th = &self.threads[i];
                let free = match th.state {
                    State::Unused => true,
                    State::Exited => !th.held && !context::on_cpu(i),
                    _ => false,
                };
                free && self.tasks[i].life == Life::Unused && unreported & (1 << i) == 0
            })
    }

    /// A slot for a new task, if there is room for one.
    fn new_task_slot(&self) -> Option<usize> {
        let tasks = self.tasks.iter().filter(|p| p.life != Life::Unused).count();
        if tasks < MAX_TASKS {
            self.free_slot()
        } else {
            None
        }
    }

    /// Reserves `slot` for a task being created.
    fn reserve(&mut self, slot: usize) {
        self.set_thread(
            slot,
            Thread {
                state: State::New,
                ..Thread::EMPTY
            },
        );
        self.tasks[slot].life = Life::New;
        self.next_slot = slot + 1;
    }

    /// The live threads of the task in `slot`.
    fn threads_of(&self, slot: usize) -> impl Iterator<Item = usize> + '_ {
        (0..MAX_THREADS).filter(move |&i| self.threads[i].task == slot && self.threads[i].live())
    }

    /// The live threads of the task in `slot`, as a set (see [`slots`]).
    fn thread_set(&self, slot: usize) -> u64 {
        self.threads_of(slot).fold(0, |set, i| set | 1 << i)
    }

    /// Wakes a thread of the task in `slot` that waits in `ipc_recv`, and an idle CPU for it.
    fn wake_receiver(&mut self, slot: usize) {
        if self.wake_receiver_here(slot).is_some() {
            self.kick_idle();
        }
    }

    /// Wakes a thread of the task in `slot` that waits in `ipc_recv`, but no other CPU: the
    /// caller is about to block, and hands its CPU over ([`leave`]). Returns the thread, if
    /// there is one.
    fn wake_receiver_here(&mut self, slot: usize) -> Option<usize> {
        let receiver = self
            .threads_in(State::BlockedRecv)
            .find(|&i| self.threads[i].task == slot)?;
        self.set_state(receiver, State::Ready);
        Some(receiver)
    }

    /// Makes thread `slot` ready (it got what it waited for).
    ///
    /// A thread of a stopped task stays stopped: it only runs once the task is continued, so
    /// that a reply or a message cannot un-stop it.
    fn make_ready(&mut self, slot: usize) {
        self.set_state(slot, State::Ready);
        self.kick_idle();
    }

    /// Wakes idle CPUs for the runnable threads at the next tick (see [`tick`]), unless this CPU
    /// schedules before.
    ///
    /// For what a thread makes runnable just before it usually blocks: a server's reply (before
    /// it waits for the next request), the program after `execve`, a new task or thread. Then
    /// this CPU runs it next, and no other CPU is woken up just to find it gone, which costs
    /// both of them (they contend for the scheduler's lock).
    fn kick_later(&mut self) {
        if self.cpus[percpu::index()].current == IDLE {
            self.kick_idle(); // An interrupt handler on an idle CPU: nothing runs here.
        } else {
            KICK_LATER[percpu::index()].store(true, Ordering::Relaxed);
        }
    }

    /// Slot of the task manager (the task registered as [`svc::PROC`]).
    fn manager_slot(&self) -> Option<usize> {
        self.live_slot(self.services[svc::PROC as usize])
    }

    /// Whether the running thread belongs to the task manager.
    fn is_manager(&self) -> bool {
        self.manager_slot() == Some(self.my_task())
    }

    /// Slot of the memory manager (the task registered as [`svc::MM`]).
    fn mm_slot(&self) -> Option<usize> {
        self.live_slot(self.services[svc::MM as usize])
    }

    /// Whether the running thread belongs to the memory manager.
    fn is_memory_manager(&self) -> bool {
        self.mm_slot() == Some(self.my_task())
    }

    /// Whether a task runs in `space` (or did, and the memory manager has not heard that it is
    /// free yet).
    fn space_in_use(&self, space: AddressSpace) -> bool {
        self.tasks
            .iter()
            .any(|p| p.life != Life::Unused && p.space == space)
            || self.released[..self.released_len].contains(&space)
    }

    /// The slot of task `tid`, if the running task is the task manager and may control it (any
    /// live task but itself).
    fn controlled_slot(&self, tid: u64) -> Result<usize, i64> {
        if !self.is_manager() {
            return Err(-EPERM);
        }
        match self.live_slot(tid) {
            Some(slot) if slot == self.my_task() => Err(-EINVAL),
            // The memory manager and the file system server are no processes: nobody controls them.
            Some(slot) if Some(slot) == self.mm_slot() => Err(-EPERM),
            Some(_) if tid == FILE_SERVER.load(Ordering::Relaxed) => Err(-EPERM),
            Some(slot) => Ok(slot),
            None => Err(-ESRCH),
        }
    }

    /// The slot of thread `client`, if the running task is the task manager and `client` is
    /// blocked in a call to it that it has received, from a task it may control.
    fn controlled_client(&self, client: u64) -> Result<usize, i64> {
        let slot = self.received_call(client)?;
        self.controlled_slot(self.tasks[self.threads[slot].task].id)?;
        Ok(slot)
    }

    /// Whether thread `slot` may run now on a CPU that looks for work.
    fn runnable(&self, slot: usize) -> bool {
        let th = &self.threads[slot];
        let task = &self.tasks[th.task];
        th.state == State::Ready
            && th.cpu == NO_CPU
            && !th.killed
            && task.alive()
            && !task.stopped
            && self.started
    }

    /// Interrupts CPU `cpu`, so that it looks at the scheduler again: an idle one for work,
    /// a busy one for what concerns its thread (unless it is this one, which will anyway).
    fn kick(&self, cpu: usize) {
        let c = &self.cpus[cpu];
        KICKED[cpu].store(true, Ordering::Release);
        ATTENTION[cpu].store(true, Ordering::Release);
        let me = percpu::index();
        if cpu != me && c.online {
            // Sent once the lock is free: it is a device access, which can be slow (emulated,
            // it may wait for the emulator), and every CPU waits for whoever holds the lock.
            IPIS[me].fetch_or(1 << cpu, Ordering::Relaxed);
        }
    }

    /// Wakes idle CPUs, one for each runnable thread that no CPU runs. This CPU counts too, if
    /// it idles (an interrupt made a thread runnable): it looks once the interrupt is handled.
    fn kick_idle(&mut self) {
        if self.idle_cpus == 0 {
            return;
        }
        let me = percpu::index();
        for _ in 0..self.waiting().count() {
            let cpu = match self.idle_cpus {
                0 => break,
                idle if idle & (1 << me) != 0 => me,
                idle => idle.trailing_zeros() as usize,
            };
            self.idle_cpus &= !(1 << cpu);
            self.kick(cpu);
        }
    }

    /// The received call from thread `client` to the running task, not yet replied to: the
    /// client's slot.
    fn received_call(&self, client: u64) -> Result<usize, i64> {
        let slot = self.thread_slot(client).ok_or(-ESRCH)?;
        let c = &self.threads[slot];
        if c.state == State::BlockedCall && c.call.server == self.cur().id && c.call.received {
            Ok(slot)
        } else {
            Err(-EINVAL)
        }
    }

    /// Completes the received call from thread `client`, which gets `status`; returns its slot.
    ///
    /// The client is ready, but no CPU is told: the caller hands it this one ([`leave`]) or
    /// calls [`kick_later`](Self::kick_later).
    fn complete_call(&mut self, client: u64, status: u64) -> Result<usize, i64> {
        let slot = self.received_call(client)?;
        CALL_RESULT[slot].store(status as i64, Ordering::Relaxed);
        self.set_state(slot, State::Ready);
        Ok(slot)
    }

    /// The online CPUs, one bit each.
    fn online_mask(&self) -> u64 {
        (0..MAX_CPUS)
            .filter(|&c| self.cpus[c].online)
            .fold(0, |mask, c| mask | 1 << c)
    }
}

/// The thread slots in a set of them (one bit each).
fn slots(mut set: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        let slot = (set != 0).then_some(set.trailing_zeros() as usize)?;
        set &= set - 1; // Without its lowest bit.
        Some(slot)
    })
}
const _: () = assert!(MAX_THREADS <= 64, "thread sets are u64 bit masks");

static TABLE: Lock<Table> = Lock::new(Table {
    threads: [Thread::EMPTY; MAX_THREADS],
    in_state: {
        let mut sets = [0; STATES];
        sets[State::Unused as usize] = u64::MAX >> (u64::BITS as usize - MAX_THREADS);
        sets
    },
    tasks: [Task::EMPTY; MAX_THREADS],
    cpus: [Cpu::OFFLINE; MAX_CPUS],
    idle_cpus: 0,
    call_seq: 0,
    services: [0; svc::MAX as usize],
    ended: 0,
    faulted: 0,
    released: [AddressSpace::NONE; RELEASED_MAX],
    released_len: 0,
    closed: 0,
    started: false,
    next_slot: 0,
});

/// The scheduler's lock, held: on release, it sends the IPIs that [`Table::kick`] asked for.
struct TableGuard(Option<Guard<'static, Table>>);

impl core::ops::Deref for TableGuard {
    type Target = Table;
    fn deref(&self) -> &Table {
        self.0
            .as_ref()
            .expect("the table guard is held until dropped")
    }
}

impl core::ops::DerefMut for TableGuard {
    fn deref_mut(&mut self) -> &mut Table {
        self.0
            .as_mut()
            .expect("the table guard is held until dropped")
    }
}

impl Drop for TableGuard {
    fn drop(&mut self) {
        drop(self.0.take());
        let cpus = IPIS[percpu::index()].swap(0, Ordering::Relaxed);
        for cpu in (0..MAX_CPUS).filter(|&c| cpus & (1 << c) != 0) {
            arch::Cpu::send_reschedule(cpu);
        }
    }
}

fn table() -> TableGuard {
    TableGuard(Some(TABLE.lock()))
}

/// The slot of the thread that this CPU runs.
///
/// # Panics
///
/// Panics on a CPU that idles: only threads make system calls.
fn current_thread() -> usize {
    let slot = CURRENT[percpu::index()].load(Ordering::Relaxed);
    assert!(slot != IDLE, "no thread runs on this CPU");
    slot
}

/// The running task's id.
pub(crate) fn current_tid() -> u64 {
    current_thread(); // There is one.
    CURRENT_TASK[percpu::index()].load(Ordering::Relaxed) as u64 + 1
}

/// The address space that the running thread uses: its task's.
///
/// (If the task runs another program meanwhile, still the old one: the thread has yet to end.)
pub(crate) fn current_space() -> AddressSpace {
    vmm::current()
}
pub(crate) fn current_privileged() -> bool {
    table().cur().privileged
}
pub(crate) fn is_alive(tid: u64) -> bool {
    table().live_slot(tid).is_some()
}

// ---- CPUs ---------------------------------------------------------------------

/// Makes this CPU one that runs threads (once [`Processor::init_cpu`] has set it up).
pub(crate) fn cpu_online() {
    let mut t = table();
    t.cpus[percpu::index()].online = true;
}

/// How many CPUs run threads.
pub(crate) fn cpus_online() -> usize {
    table().online_mask().count_ones() as usize
}

// ---- Creating tasks -------------------------------------------------------------

/// Starts the memory server, the first ELF boot module, as the memory manager: privileged, and
/// registered as [`svc::MM`] for good. It starts the other boot modules itself.
///
/// A module that is not an ELF file is the boot ramdisk, which the file system server unpacks.
///
/// # Panics
///
/// Panics if there is no ELF module, or it cannot be started: there is no system without it.
pub(crate) fn start_memory_server() {
    let ramdisk = Board::modules().find(|m| !elf::is_elf(m.data));
    let Some(m) = Board::modules().find(|m| elf::is_elf(m.data)) else {
        panic!("no runnable boot modules (boot with the modules listed in the README)");
    };
    match spawn(&m) {
        Ok(tid) => {
            crate::println!(
                "[kernel] started task {} ({}): {} KiB image",
                tid,
                Name::new(m.name),
                m.data.len().div_ceil(1024),
            );
            table().services[svc::MM as usize] = tid;
            MEMORY_MANAGER.store(tid, Ordering::Relaxed); // No CPU runs a thread yet.
        }
        Err((_, why)) => panic!(
            "cannot start the memory server, boot module \"{}\": {}",
            Name::new(m.name),
            why
        ),
    }
    if let Some(r) = ramdisk {
        crate::println!(
            "[kernel] ramdisk \"{}\": {} KiB",
            Name::new(r.name),
            r.data.len().div_ceil(1024)
        );
    }
}

/// Starts boot module `m`, with its name as its only argument.
fn spawn(m: &Module) -> Result<u64, program::Error> {
    let name = core::str::from_utf8(m.name).unwrap_or("?");
    let mut block = [0u8; 64];
    let len = exec::build(name, &[name], &[], &mut block).map_err(|e| (e, "name too long"))?;
    let args = Args::parse(&block[..len])?;
    let slot = {
        let mut t = table();
        let slot = t.new_task_slot().ok_or((-EAGAIN, "task table full"))?;
        t.reserve(slot);
        slot
    };
    let (space, frame) = program::load(m.data, &args)?;
    let fds = console_fds();
    Ok(install(
        &mut table(),
        slot,
        space,
        &frame,
        Name::new(args.name()),
        true,
        fds,
    ))
}

/// Boot module `index` (in the order the boot loader lists them), for a privileged task: the
/// memory manager starts the programs among them, the file system server unpacks the ramdisk.
/// Returns its data and name.
pub(crate) fn boot_module(index: u64) -> Result<(&'static [u8], &'static [u8]), i64> {
    if !current_privileged() {
        return Err(-EPERM);
    }
    let m = Board::modules().nth(index as usize).ok_or(-ENOENT)?;
    Ok((m.data, m.name))
}

/// Descriptors 0, 1 and 2 on the terminal, and nothing else.
fn console_fds() -> [u8; FDS] {
    let mut fds = [NO_FD; FDS];
    fds[..3].fill(files::CONSOLE);
    fds
}

/// Makes the reserved `slot` a new task running `space` from `frame`, with one thread; returns
/// its id. The task owns the references of `fds`.
fn install(
    t: &mut Table,
    slot: usize,
    space: AddressSpace,
    frame: &UserContext,
    name: Name,
    privileged: bool,
    fds: [u8; FDS],
) -> u64 {
    context::init(slot, frame);
    let id = slot as u64 + 1;
    t.tasks[slot] = Task {
        life: Life::Alive,
        id,
        threads: 1,
        space,
        name,
        privileged,
        fds,
        ..Task::EMPTY
    };
    t.set_thread(
        slot,
        Thread {
            state: State::Ready,
            task: slot,
            ..Thread::EMPTY
        },
    );
    t.kick_later();
    id
}

// ---- Scheduling -------------------------------------------------------------------

/// Where a CPU goes next: a thread (with what it needs to run), or idling.
struct Next {
    slot: usize,
    space: AddressSpace,
    io: IoPorts,
}

/// Picks the next runnable thread for this CPU after the one it picked last, and makes it the
/// CPU's current thread; or idles. Thread `leaving`, which gives up the CPU, only gets it back if
/// there is no other.
fn pick(t: &mut Table, leaving: Option<usize>) -> Next {
    let cpu = percpu::index();
    let ready = t.in_state[State::Ready as usize];
    let after = u64::MAX
        .checked_shl(t.cpus[cpu].last as u32 + 1)
        .unwrap_or(0);
    let next = slots(ready & after)
        .chain(slots(ready & !after))
        .filter(|&i| Some(i) != leaving)
        .chain(leaving)
        .find(|&i| t.runnable(i));
    let c = &mut t.cpus[cpu];
    c.resched = false;
    TICKS[cpu].store(0, Ordering::Relaxed);
    let Some(slot) = next else {
        c.current = IDLE;
        CURRENT[cpu].store(IDLE, Ordering::Relaxed);
        return Next {
            slot: IDLE,
            space: AddressSpace::kernel(),
            io: IoPorts::NONE,
        };
    };
    c.last = slot;
    t.idle_cpus &= !(1 << cpu);
    run(t, slot)
}

/// Makes the runnable thread `slot` this CPU's current thread.
fn run(t: &mut Table, slot: usize) -> Next {
    let cpu = percpu::index();
    t.cpus[cpu].current = slot;
    let th = &mut t.threads[slot];
    th.cpu = cpu;
    CURRENT[cpu].store(slot, Ordering::Relaxed);
    CURRENT_TASK[cpu].store(th.task, Ordering::Relaxed);
    // It is runnable, so it need not end or stop; what comes from now on kicks this CPU.
    ATTENTION[cpu].store(th.upcall.is_some(), Ordering::Relaxed);
    let task = &t.tasks[th.task];
    Next {
        slot,
        space: task.space,
        io: task.io,
    }
}

/// Switches this CPU to `next`: its address space, whatever else the CPU needs for the thread
/// ([`Processor::prepare_thread`]), then its context. Returns when the thread that calls it runs
/// again.
///
/// The address space changes first: once the old context is off this CPU (which is what lets
/// another CPU free the old address space, see [`reap`]), this CPU no longer uses it.
fn switch(next: Next) {
    vmm::switch(next.space);
    if next.slot == IDLE {
        context::switch_to(context::idle(percpu::index()));
    } else {
        arch::Cpu::prepare_thread(next.slot, &next.io);
        context::switch_to(context::thread(next.slot));
    }
}

/// Lets this CPU run another thread (round robin), or idle.
///
/// The running thread leaves its CPU: it runs again once it is runnable and a CPU picks it
/// (possibly another one), and then this returns. A thread whose task ended never returns.
pub(crate) fn schedule() {
    leave(table(), None);
}

/// [`schedule`], under the lock `t` in which the running thread has just changed its state (to
/// blocked, say), so that nobody ever sees it blocked but still on its CPU.
///
/// The CPU goes to thread `to`, which the running thread has just made ready and which will
/// usually answer it (or has just been answered), if it can run now. It then has what is left of
/// the quantum, and the round robin does not move. Otherwise the CPU picks a thread.
fn leave(mut t: TableGuard, to: Option<usize>) {
    let me = t.me();
    if t.threads[me].killed {
        drop(t);
        exit_current();
    }
    t.threads[me].cpu = NO_CPU;
    let cpu = percpu::index();
    let to = to.filter(|&slot| !t.cpus[cpu].resched && t.runnable(slot));
    let made_ready = KICK_LATER[cpu].swap(false, Ordering::Relaxed);
    let next = match to {
        Some(slot) => run(&mut t, slot),
        None => pick(&mut t, Some(me)),
    };
    // What this CPU does not run (what the thread made runnable; if it did not hand the CPU
    // over, also the thread itself, or the one it meant to), other CPUs may.
    if made_ready || (to.is_none() && next.slot != me) {
        t.kick_idle();
    }
    drop(t);
    if next.slot != me {
        switch(next);
        reap();
    }
}

/// Where CPUs go when they have nothing else to do, forever: every CPU calls this once, on the
/// stack it started on, which becomes its idle context.
///
/// The CPU runs threads as they become runnable and halts in between, until an interrupt (its
/// tick, an IRQ, or a reschedule IPI) brings news. If every CPU idles and no interrupt can make
/// progress possible any more, the machine powers off.
pub(crate) fn idle() -> ! {
    context::enter_idle();
    arch::Cpu::start_tick();
    let cpu = percpu::index();
    loop {
        reap();
        let next = {
            let mut t = table();
            let next = pick(&mut t, None);
            if next.slot == IDLE {
                t.idle_cpus |= 1 << cpu;
                if t.started {
                    check_deadlock(&t);
                }
                None
            } else {
                Some(next)
            }
        };
        match next {
            Some(next) => switch(next),
            None => {
                // Until someone says there may be work (a kick, also from an interrupt handler
                // on this CPU), or it is time to look anyway.
                loop {
                    arch::Cpu::wait_for_interrupt();
                    if KICKED[cpu].swap(false, Ordering::Acquire)
                        || TICKS[cpu].load(Ordering::Relaxed) >= IDLE_CHECK_TICKS
                    {
                        TICKS[cpu].store(0, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
    }
}

/// Lets the CPUs run threads, then idles (the boot CPU's last step of booting).
pub(crate) fn start() -> ! {
    {
        let mut t = table();
        t.started = true;
        t.kick_idle();
    }
    idle()
}

/// Whether an interrupt can still make progress possible.
///
/// That is the case if some IRQ line's owner is waiting in `ipc_recv`: its
/// notification will wake it up.
fn irq_can_wake(t: &Table) -> bool {
    (0..irq::LINES).any(|line| {
        t.live_slot(irq::owner(line)).is_some_and(|s| {
            !t.tasks[s].stopped
                && t.threads_of(s)
                    .any(|i| t.threads[i].state == State::BlockedRecv)
        })
    })
}

/// Stops the machine if nothing can ever run again: every CPU idles, no thread is runnable and
/// no interrupt can change that.
fn check_deadlock(t: &Table) {
    let busy = t.cpus.iter().any(|c| c.online && c.current != IDLE);
    if busy || t.waiting().next().is_some() || irq_can_wake(t) {
        return;
    }
    if t.tasks.iter().any(Task::alive) {
        crate::println!("[kernel] deadlock: tasks blocked, none runnable");
    } else {
        crate::println!("[kernel] all tasks have ended - shutting down");
    }
    Board::power_off(0);
}

/// The scheduler's tick, on every CPU (from its [`CpuInterrupts::start_tick`] interrupt).
///
/// Once the running thread has had its quantum, and another thread waits for a CPU, it is
/// preempted on its way back to user mode (see [`return_to_user`]).
pub(crate) fn tick() {
    let cpu = percpu::index();
    let ticks = TICKS[cpu].fetch_add(1, Ordering::Relaxed) + 1;
    if KICK_LATER[cpu].swap(false, Ordering::Relaxed) {
        // The thread that made others runnable went on running: wake idle CPUs for them.
        table().kick_idle();
    }
    // Idle, or within the quantum: nothing to decide. After it, look once per quantum.
    if CURRENT[cpu].load(Ordering::Relaxed) == IDLE || !ticks.is_multiple_of(QUANTUM_TICKS) {
        return;
    }
    let mut t = table();
    if t.waiting().next().is_some() {
        t.cpus[cpu].resched = true;
        ATTENTION[cpu].store(true, Ordering::Release);
    }
}

pub(crate) fn yield_now() -> i64 {
    schedule();
    0
}

// ---- Ending threads and tasks ---------------------------------------------------------

/// Why a task ended by itself.
#[derive(Clone, Copy)]
pub(crate) enum Why {
    /// It called `TASK_EXIT`, or its last thread ended.
    Exit,
    /// It caused a CPU exception, or its upcall frame could not be used.
    Fault,
}

/// Ends the task in `slot`: it becomes dying, and every thread of it ends (see the module
/// documentation).
///
/// The calls it was serving fail, its services are dropped and its IRQs released at once. If
/// it ended by itself (`why`), the task manager is told.
fn end_task(t: &mut Table, slot: usize, why: Option<Why>) {
    if !t.tasks[slot].alive() {
        return;
    }
    if Some(slot) == t.mm_slot() {
        // Nobody else knows where any page of memory is.
        panic!("the memory server ended");
    }
    if t.tasks[slot].id == FILE_SERVER.load(Ordering::Relaxed) {
        // It has the files, and nowhere to get them back from.
        panic!("the file system server ended");
    }
    t.tasks[slot].life = Life::Dying;
    DYING.fetch_add(1, Ordering::Relaxed);
    let id = t.tasks[slot].id;
    let me = percpu::index();
    for i in 0..MAX_THREADS {
        let th = t.threads[i];
        if th.task != slot || !th.live() {
            continue;
        }
        if th.cpu == NO_CPU {
            t.set_state(i, State::Exited);
            t.threads[i].upcall = None;
            t.tasks[slot].threads -= 1;
        } else {
            t.threads[i].killed = true;
            if th.cpu != me {
                t.kick(th.cpu);
            }
        }
    }
    release_server_state(t, id);
    irq::release_all(id);
    // Ending the task manager itself dropped its registration: then there is nobody to tell.
    if let (Some(why), Some(manager)) = (why, t.manager_slot()) {
        match why {
            Why::Exit => t.ended |= 1 << slot,
            Why::Fault => t.faulted |= 1 << slot,
        }
        t.wake_receiver(manager);
    }
}

/// Ends the running thread. If it was the last thread of its task, the task ends too (and the
/// task manager is told: it ended by itself).
fn exit_current() -> ! {
    let next = {
        let mut t = table();
        let me = t.me();
        let slot = t.threads[me].task;
        t.set_state(me, State::Exited);
        let th = &mut t.threads[me];
        th.cpu = NO_CPU;
        th.killed = false;
        th.upcall = None;
        t.tasks[slot].threads -= 1;
        if t.tasks[slot].threads == 0 {
            end_task(&mut t, slot, Some(Why::Exit));
        }
        let next = pick(&mut t, None);
        KICK_LATER[percpu::index()].store(false, Ordering::Relaxed);
        t.kick_idle();
        next
    };
    switch(next);
    unreachable!("an exited thread was resumed");
}

/// Frees what dying tasks held, once nothing uses it any more (see the module documentation):
/// their file descriptors, and their address spaces, which go back to the memory manager.
///
/// Called after every context switch and while idling, and by whatever drops the last use.
pub(crate) fn reap() {
    while DYING.load(Ordering::Relaxed) != 0 {
        let mut t = table();
        if t.released_len == RELEASED_MAX {
            return; // Until the memory manager has taken the ones before.
        }
        let Some(slot) = (0..MAX_THREADS).find(|&slot| reapable(&t, slot)) else {
            return;
        };
        for i in t.threads_in(State::Exited) {
            if t.threads[i].task == slot {
                t.set_thread(i, Thread::EMPTY);
            }
        }
        let Task { fds, space, .. } = t.tasks[slot];
        t.tasks[slot] = Task::EMPTY;
        for file in fds.into_iter().filter(|&file| file != NO_FD) {
            t.release_file(file);
        }
        release_space(&mut t, space);
        DYING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Gives address space `space`, which nothing uses any more, back to the memory manager: it
/// hears of it with its next `ipc_recv` ([`KMSG_SPACE_FREE`]).
fn release_space(t: &mut Table, space: AddressSpace) {
    if space == AddressSpace::NONE {
        return;
    }
    let n = t.released_len;
    t.released[n] = space;
    t.released_len += 1;
    if let Some(mm) = t.mm_slot() {
        t.wake_receiver(mm);
    }
}

/// Whether the dying task in `slot` is no longer used by anything: no thread of it runs or is
/// still leaving a CPU, and no other task's call copies its memory.
fn reapable(t: &Table, slot: usize) -> bool {
    let p = &t.tasks[slot];
    p.life == Life::Dying
        && p.threads == 0
        && p.pins == 0
        && !(0..MAX_THREADS).any(|i| {
            t.threads[i].task == slot && t.threads[i].state == State::Exited && context::on_cpu(i)
        })
}

/// Ends the running task (every thread of it) and reports it to the task manager.
pub(crate) fn end_current(why: Why) -> ! {
    {
        let mut t = table();
        let slot = t.my_task();
        end_task(&mut t, slot, Some(why));
    }
    exit_current()
}

/// Ends the calling thread (the `exit` system call).
pub(crate) fn thread_exit() -> ! {
    exit_current()
}

/// Fails the pending calls and drops the service registrations of task `tid`, which is gone.
///
/// Its IRQ lines are released separately.
fn release_server_state(t: &mut Table, tid: u64) {
    for i in t.threads_in(State::BlockedCall) {
        if t.threads[i].call.server == tid {
            CALL_RESULT[i].store(-EPIPE, Ordering::Relaxed);
            t.make_ready(i);
        }
    }
    for s in t.services.iter_mut() {
        if *s == tid {
            *s = 0;
        }
    }
}

// ---- Threads ----------------------------------------------------------------------

/// Starts a thread in the running task (the `clone` system call): a copy of the calling thread
/// `f`, which returns 0 on `stack`. Returns its id.
pub(crate) fn clone(f: &UserContext, flags: u64, stack: u64) -> i64 {
    if flags != THREAD_FLAGS || stack == 0 || !is_user_address(stack) {
        return -EINVAL;
    }
    let mut t = table();
    let task = t.my_task();
    if t.threads[t.me()].killed || !t.tasks[task].alive() {
        // The task is ending (the caller ends on its way out): a new thread would never run,
        // and the task never be freed.
        return -ESRCH;
    }
    let Some(slot) = t.free_slot() else {
        return -EAGAIN;
    };
    let mut frame = *f;
    frame.set_return(0); // What the new thread's `clone` gives back.
    frame.set_sp(stack);
    context::init(slot, &frame);
    t.next_slot = slot + 1;
    t.set_thread(
        slot,
        Thread {
            state: State::Ready,
            task,
            ..Thread::EMPTY
        },
    );
    t.tasks[task].threads += 1;
    t.kick_later();
    slot as i64 + 1
}

/// The calling thread's id (the `gettid` system call).
pub(crate) fn gettid() -> i64 {
    current_thread() as i64 + 1
}

/// Stores the caller's CPU in `*cpu` and 0 in `*node` (the `getcpu` system call); null
/// pointers are skipped.
pub(crate) fn getcpu(cpu_out: u64, node_out: u64) -> i64 {
    // Where it runs now: faulting a page in below may move it elsewhere.
    let cpu = percpu::index() as u32;
    for (ptr, value) in [(cpu_out, cpu), (node_out, 0)] {
        if ptr != 0 && !copy_out(ptr, &value.to_ne_bytes()) {
            return -EFAULT;
        }
    }
    0
}

/// Writes the online CPUs to `mask[..len]` (the `sched_getaffinity` system call): every thread
/// may run on each of them.
pub(crate) fn sched_getaffinity(pid: u64, len: u64, mask: u64) -> i64 {
    if pid != 0 {
        return -ESRCH; // The kernel knows no pids: only the caller itself.
    }
    if len < 8 {
        return -EINVAL;
    }
    let online = table().online_mask();
    if !copy_out(mask, &online.to_ne_bytes()) {
        return -EFAULT;
    }
    8
}

// ---- File descriptors ---------------------------------------------------------

/// A reference to an open file description, held while a system call uses it.
///
/// Another thread of the task may close the descriptor meanwhile: the description stays
/// until the reference is dropped, and cannot be reused (for another task's file, say) before.
/// The thread itself may be killed while it waits for a server: so the reference is noted in
/// [`USING`]. A thread holds at most one to the same description.
pub(crate) struct Description(u8);

impl Description {
    /// The running thread's reference to `file`, which was counted for it already.
    fn hold(file: u8) -> Description {
        if file != files::CONSOLE {
            USING[current_thread()].fetch_or(1 << file, Ordering::Relaxed);
        }
        Description(file)
    }

    /// Whether it is the terminal's, which the console server serves.
    pub(crate) fn is_console(&self) -> bool {
        self.0 == files::CONSOLE
    }

    /// Hands the reference over to the caller.
    fn into_reference(self) -> u8 {
        let file = self.0;
        core::mem::forget(self);
        if file != files::CONSOLE {
            USING[current_thread()].fetch_and(!(1 << file), Ordering::Relaxed);
        }
        file
    }
}

impl Drop for Description {
    fn drop(&mut self) {
        let file = Description(self.0).into_reference();
        if files::release(file) {
            table().file_closed(file);
        }
    }
}

/// The open file description that the caller's descriptor `fd` refers to.
pub(crate) fn description(fd: u64) -> Option<Description> {
    let t = table();
    let &file = t.cur().fds.get(fd as usize)?;
    if file == NO_FD {
        return None;
    }
    files::retain(file);
    Some(Description::hold(file))
}

/// Gives `file` the caller's lowest free descriptor that is at least `min`.
fn install_fd(file: Description, min: u64) -> i64 {
    let mut t = table();
    let fds = &mut t.cur_mut().fds;
    let Some(fd) = (min as usize..FDS).find(|&fd| fds[fd] == NO_FD) else {
        drop(t);
        return -EMFILE; // Which drops `file`.
    };
    fds[fd] = file.into_reference();
    fd as i64
}

/// A path in the running task's memory.
pub(crate) struct UserPath {
    /// Its address.
    pub(crate) at: u64,
    /// Its length, without the NUL at its end.
    pub(crate) len: u64,
    /// Whether it starts with `/`.
    pub(crate) absolute: bool,
}

/// Has the file system server do `op` on `path`, with `flags`, and with `handle` if it opens it.
///
/// A relative path starts at directory `dirfd` (which must be open: `-EBADF`), or at the root
/// for [`AT_FDCWD`]; an absolute path ignores `dirfd`.
fn call_with_path(op: u64, handle: u64, dirfd: u64, path: &UserPath, flags: u64) -> i64 {
    let dir = if path.absolute || dirfd == AT_FDCWD {
        None
    } else {
        match description(dirfd) {
            None => return -EBADF,
            Some(dir) if dir.is_console() => return -ENOTDIR,
            dir => dir,
        }
    };
    let request = vfs::Request {
        dir: dir.as_ref().map_or(vfs::NO_HANDLE, |dir| dir.0 as u64),
        flags,
        ..vfs::Request::new(op, handle)
    };
    call_file_server(request, path.at, path.len, Access::ReadOnly, Origin::Kernel)
}

/// Has the file system server do `op`, which opens nothing, on `path` (see [`openat`]).
pub(crate) fn path_call(op: u64, dirfd: u64, path: &UserPath, flags: u64) -> i64 {
    call_with_path(op, vfs::NO_HANDLE, dirfd, path, flags)
}

/// Opens a file (the `openat` system call): `path`, which starts at directory `dirfd` if it is
/// relative.
pub(crate) fn openat(dirfd: u64, path: &UserPath, flags: u64) -> i64 {
    let Some(handle) = files::take() else {
        return -ENFILE;
    };
    let file = Description::hold(handle);
    match call_with_path(vfs::OP_OPEN, handle as u64, dirfd, path, flags) {
        0 => install_fd(file, 0),
        e => {
            files::free(file.into_reference()); // The server has nothing to close.
            e
        }
    }
}

/// Closes descriptor `fd` (the `close` system call).
pub(crate) fn close(fd: u64) -> i64 {
    let mut t = table();
    match t.cur_mut().fds.get_mut(fd as usize) {
        Some(slot) if *slot != NO_FD => {
            let file = core::mem::replace(slot, NO_FD);
            t.release_file(file);
            0
        }
        _ => -EBADF,
    }
}

/// Duplicates `fd` onto the lowest free descriptor that is at least `min`
/// (the `dup` system call, and `fcntl(F_DUPFD)`).
pub(crate) fn dup(fd: u64, min: u64) -> i64 {
    let Some(file) = description(fd) else {
        return -EBADF;
    };
    if min >= FDS as u64 {
        return -EINVAL;
    }
    install_fd(file, min)
}

/// Makes `newfd` refer to what `fd` refers to, closing it first (the `dup3` system call).
///
/// Unlike `dup2`, `fd` and `newfd` must differ, and `flags` must be 0: there is no `O_CLOEXEC`
/// yet.
pub(crate) fn dup3(fd: u64, newfd: u64, flags: u64) -> i64 {
    if fd == newfd || flags != 0 {
        return -EINVAL;
    }
    dup2(fd, newfd)
}

/// Makes `newfd` refer to what `fd` refers to, closing it first (the `dup2`
/// system call, and [`dup3`]).
pub(crate) fn dup2(fd: u64, newfd: u64) -> i64 {
    let Some(file) = description(fd) else {
        return -EBADF;
    };
    if newfd >= FDS as u64 {
        return -EBADF;
    }
    if fd == newfd {
        return newfd as i64;
    }
    let mut t = table();
    let slot = &mut t.cur_mut().fds[newfd as usize];
    let old = core::mem::replace(slot, file.into_reference());
    if old != NO_FD {
        t.release_file(old);
    }
    newfd as i64
}

/// The `fcntl` system call: only `F_DUPFD`, and `F_GETFD` (a descriptor has no flags yet).
pub(crate) fn fcntl(fd: u64, cmd: u64, arg: u64) -> i64 {
    match cmd {
        F_DUPFD => dup(fd, arg),
        F_GETFD => match description(fd) {
            Some(_) => 0,
            None => -EBADF,
        },
        _ => -EINVAL,
    }
}

// ---- Task control (the task manager's mechanisms) ------------------------------

/// Creates a copy of the task of thread `client`, in address space `space` (the `task_fork`
/// system call).
///
/// `client` must be blocked in a call to the caller, the task manager, that it has received.
/// `space` is the memory manager's copy of the task's memory, which no task uses yet. The copy
/// gets one thread with `client`'s registers, whose pending call returns 0, and the file
/// descriptors, which share their open file descriptions. It gets no privileges, I/O
/// permissions, devices, IRQs, messages or upcalls. Returns the new task's id.
pub(crate) fn task_fork(client: u64, space: u64) -> i64 {
    let Some(space) = AddressSpace::from_root(space) else {
        return -EINVAL;
    };
    let mut t = table();
    let cslot = match t.controlled_client(client) {
        Ok(slot) => slot,
        Err(e) => return e,
    };
    if t.space_in_use(space) {
        return -EBUSY;
    }
    let Some(slot) = t.new_task_slot() else {
        return -EAGAIN;
    };
    let parent = &t.tasks[t.threads[cslot].task];
    let (fds, name) = (parent.fds, parent.name);
    // The copy's descriptors refer to the same descriptions.
    for &file in fds.iter().filter(|&&file| file != NO_FD) {
        files::retain(file);
    }
    let mut frame = context::user_frame(cslot);
    frame.set_return(0); // The result of the copy's call.
    install(&mut t, slot, space, &frame, name, false, fds) as i64
}

/// Ends task `tid` at once (the `task_kill` system call).
///
/// Whatever its threads were blocked in is abandoned: a call one made is withdrawn, and
/// calls it was serving fail with `-EPIPE`. Threads running on other CPUs end as soon as
/// those notice.
pub(crate) fn task_kill(tid: u64) -> i64 {
    {
        let mut t = table();
        match t.controlled_slot(tid) {
            Ok(slot) => end_task(&mut t, slot, None),
            Err(e) => return e,
        }
    }
    reap();
    0
}

/// Stops scheduling the threads of task `tid` (the `task_stop` system call).
///
/// Each keeps its place in whatever it was blocked in: a reply or message that arrives
/// meanwhile only makes it runnable once the task is continued. One running on another CPU
/// stops when it next returns to user mode (its CPU is interrupted for that).
pub(crate) fn task_stop(tid: u64) -> i64 {
    let mut t = table();
    match t.controlled_slot(tid) {
        Ok(slot) => {
            t.tasks[slot].stopped = true;
            for i in t.threads_of(slot) {
                if t.threads[i].cpu != NO_CPU {
                    t.kick(t.threads[i].cpu);
                }
            }
            0
        }
        Err(e) => e,
    }
}

/// Lets a stopped task `tid` run again (the `task_cont` system call).
pub(crate) fn task_cont(tid: u64) -> i64 {
    let mut t = table();
    match t.controlled_slot(tid) {
        Ok(slot) => {
            t.tasks[slot].stopped = false;
            t.kick_idle();
            0
        }
        Err(e) => e,
    }
}

/// Makes a thread of task `tid` enter a handler (the `task_upcall` system call).
///
/// `request` points at the caller's [`upcall::WORDS`] words (see
/// [`haisuli_abi::upcall`]); with [`upcall::THREAD`], `tid` names the thread. The handler is
/// entered when the thread next returns to user mode; its interruptible wait ends with `-EINTR`
/// now. Returns the id of the thread that takes the upcall: the task manager needs it when the
/// kernel picked the thread, to know which thread the handler is waiting for.
pub(crate) fn task_upcall(tid: u64, request: u64) -> i64 {
    let mut bytes = [0u8; upcall::WORDS * 8];
    if !copy_in(request, &mut bytes) {
        return -EFAULT;
    }
    let mut words = [0u64; upcall::WORDS];
    for (w, b) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
        *w = u64::from_ne_bytes(*b);
    }
    let Some(up) = Upcall::from_words(&words) else {
        return -EINVAL;
    };
    let to_thread = words[upcall::WORDS - 1] & upcall::THREAD != 0;
    let mut t = table();
    let target = if to_thread {
        t.thread_slot(tid).ok_or(-ESRCH).and_then(|th| {
            t.controlled_slot(t.tasks[t.threads[th].task].id)
                .map(|slot| (slot, th))
        })
    } else {
        t.controlled_slot(tid)
            .map(|slot| (slot, upcall_target(&t, slot)))
    };
    let (slot, th) = match target {
        Ok(target) => target,
        Err(e) => return e,
    };
    if (0..MAX_THREADS).any(|i| t.threads[i].task == slot && t.threads[i].upcall.is_some()) {
        return -EBUSY;
    }
    t.threads[th].upcall = Some(up);
    if interrupt_sleep(&mut t, th) {
        t.kick_idle();
    }
    let cpu = t.threads[th].cpu;
    if cpu != NO_CPU {
        t.kick(cpu); // It enters the handler when it next returns to user mode: soon.
    }
    th as i64 + 1 // Its thread id (see `gettid`).
}

/// The thread of the task in `slot` that an upcall goes to: one in an interruptible wait, else
/// one that runs or may run, else any.
fn upcall_target(t: &Table, slot: usize) -> usize {
    t.threads_of(slot)
        .find(|&i| t.threads[i].interruptible())
        .or_else(|| {
            t.threads_of(slot)
                .find(|&i| t.threads[i].state == State::Ready)
        })
        .or_else(|| t.threads_of(slot).next())
        .expect("a live task without threads")
}

/// Reports on task `tid` (the `task_info` system call): a [`TaskInfo`] in `buf`.
pub(crate) fn task_info(tid: u64, buf: u64, len: u64) -> i64 {
    if len < TASK_INFO_LEN as u64 {
        return -EINVAL;
    }
    let info = {
        let t = table();
        let Some(slot) = t.live_slot(tid) else {
            return -ESRCH;
        };
        let p = &t.tasks[slot];
        let state = if p.stopped {
            task_state::STOPPED
        } else if t
            .threads_of(slot)
            .any(|i| t.threads[i].state == State::Ready)
        {
            task_state::READY
        } else {
            task_state::BLOCKED
        };
        let info = TaskInfo {
            state,
            upcall: t.threads_of(slot).any(|i| t.threads[i].upcall.is_some()),
            threads: p.threads as u64,
            name: p.name.0,
        };
        info
    };
    if !copy_out(buf, &info.to_bytes()) {
        return -EFAULT;
    }
    0
}

/// A program to start, as the memory manager built it (see [`ProgramImage`]).
struct Image {
    space: AddressSpace,
    frame: UserContext,
    name: Name,
    privileged: bool,
}

/// Reads the [`ProgramImage`] at user address `image`, and `flags` ([`exec::PRIVILEGED`], which
/// only a privileged caller may give).
fn read_image(image: u64, flags: u64) -> Result<Image, i64> {
    if flags & !exec::PRIVILEGED != 0 {
        return Err(-EINVAL);
    }
    let privileged = flags & exec::PRIVILEGED != 0;
    if privileged && !current_privileged() {
        return Err(-EPERM);
    }
    let mut bytes = [0u8; IMAGE_LEN];
    if !copy_in(image, &mut bytes) {
        return Err(-EFAULT);
    }
    let image = ProgramImage::from_bytes(&bytes);
    let space = AddressSpace::from_root(image.space).ok_or(-EINVAL)?;
    if !is_user_address(image.entry) || !is_user_address(image.sp) {
        return Err(-EINVAL);
    }
    let len = image.name.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
    Ok(Image {
        space,
        frame: UserContext::new_program(image.entry, image.sp),
        name: Name::new(&image.name[..len]),
        privileged,
    })
}

/// Makes the task of thread `client` run the program in the [`ProgramImage`] at `image` (the
/// `task_exec` system call).
///
/// `client` must be blocked in a call to the caller, the task manager, that it has received;
/// the call is abandoned. The program's address space, which the memory manager built and no
/// task uses yet, replaces the task's, which goes back to the memory manager; the task's other
/// threads end. The task keeps its id and its file descriptors; it loses its privileges (unless
/// `flags` has [`exec::PRIVILEGED`]), granted devices, IRQs, services, messages and upcalls, and
/// the calls it was serving fail. On error the task is left as it was.
pub(crate) fn task_exec(client: u64, image: u64, flags: u64) -> i64 {
    let mut cslot = match table().controlled_client(client) {
        Ok(slot) => slot,
        Err(e) => return e,
    };
    let Image {
        space,
        frame,
        name,
        privileged,
    } = match read_image(image, flags) {
        Ok(image) => image,
        Err(e) => return e,
    };
    let (slot, old_space, old_threads) = loop {
        // The caller's context is rebuilt below, which must wait until it is off its CPU. The
        // caller may not be yet: it blocked in its call, but its CPU may not have switched away
        // (an emulated CPU can be held up for a long time). That CPU needs the scheduler's lock
        // to switch, so wait without holding it, and look again once it is taken: a thread still
        // blocked in the received call cannot have gone back onto a CPU, and one that is not
        // any more abandons the exec.
        while context::on_cpu(cslot) {
            tlb::poll();
            spin_loop();
        }
        let mut t = table();
        cslot = match t.controlled_client(client) {
            Ok(slot) => slot,
            // The task ended meanwhile: the new address space stays the memory manager's.
            Err(e) => return e,
        };
        if context::on_cpu(cslot) {
            continue;
        }
        if t.space_in_use(space) {
            return -EBUSY;
        }
        let slot = t.threads[cslot].task;
        let me = percpu::index();
        // POSIX: the other threads end. Those on a CPU notice soon, and use the old address
        // space until they are off it; all of them are held until this has seen them go.
        let old_threads = t.thread_set(slot) & !(1 << cslot);
        for i in slots(old_threads) {
            let th = &mut t.threads[i];
            th.held = true;
            th.upcall = None;
            let cpu = th.cpu;
            if cpu == NO_CPU {
                t.set_state(i, State::Exited);
                t.tasks[slot].threads -= 1;
            } else {
                th.killed = true;
                if cpu != me {
                    t.kick(cpu);
                }
            }
        }
        context::init(cslot, &frame);
        t.set_thread(
            cslot,
            Thread {
                state: State::Ready,
                task: slot,
                ..Thread::EMPTY
            },
        );
        let p = &mut t.tasks[slot];
        let old_space = p.space;
        *p = Task {
            life: Life::Alive,
            id: p.id,
            threads: p.threads,
            // Pinned until the old address space is gone: the task cannot be reaped (and its
            // slot reused) meanwhile, even if it ends.
            pins: p.pins + 1,
            stopped: p.stopped,
            space,
            name,
            privileged,
            fds: p.fds,
            ..Task::EMPTY
        };
        let id = p.id;
        release_server_state(&mut t, id);
        irq::release_all(id);
        t.kick_later();
        break (slot, old_space, old_threads);
    };
    // The old address space goes once nothing uses it: no old thread on a CPU, no copy (only
    // this function's own pin left).
    loop {
        {
            let t = table();
            let gone = slots(old_threads)
                .all(|i| t.threads[i].state == State::Exited && !context::on_cpu(i));
            if gone && t.tasks[slot].pins == 1 {
                break;
            }
        }
        tlb::poll();
        spin_loop();
    }
    {
        let mut t = table();
        for i in slots(old_threads) {
            t.threads[i].held = false;
        }
        t.tasks[slot].pins -= 1;
        release_space(&mut t, old_space);
    }
    reap();
    0
}

/// Starts the program in the [`ProgramImage`] at `image` in a new task (the `task_spawn` system
/// call); task manager and memory manager only.
///
/// The task's standard input, output and error are the terminal. It is privileged if `flags`
/// has [`exec::PRIVILEGED`] (which the caller must be). Returns its id.
pub(crate) fn task_spawn(image: u64, flags: u64) -> i64 {
    let Image {
        space,
        frame,
        name,
        privileged,
    } = match read_image(image, flags) {
        Ok(image) => image,
        Err(e) => return e,
    };
    let mut t = table();
    if !t.is_manager() && !t.is_memory_manager() {
        return -EPERM;
    }
    if t.space_in_use(space) {
        return -EBUSY;
    }
    let Some(slot) = t.new_task_slot() else {
        return -EAGAIN;
    };
    install(&mut t, slot, space, &frame, name, privileged, console_fds()) as i64
}

/// The address space of task `tid` (the `task_space` system call); memory manager only.
pub(crate) fn task_space(tid: u64) -> i64 {
    let t = table();
    if !t.is_memory_manager() {
        return -EPERM;
    }
    match t.live_slot(tid) {
        Some(slot) => t.tasks[slot].space.root() as i64,
        None => -ESRCH,
    }
}

/// Powers the machine off (the `power_off` system call); privileged tasks only.
pub(crate) fn power_off() -> i64 {
    if !current_privileged() {
        return -EPERM;
    }
    crate::println!("[kernel] powering off");
    Board::power_off(0)
}

// ---- Upcalls ------------------------------------------------------------------
//
// An upcall waits for its thread to return to user mode: at the end of a system call, or of
// an interrupt that arrived in user mode (the tick, an IPI, an IRQ) ([`return_to_user`]). If
// the thread is asleep in an interruptible wait (`ipc_recv`, `svc_wait`, a terminal `read`),
// the wait ends with `-EINTR`, or is made again after the handler if the upcall asks for that.

/// Whether thread `th` has an upcall waiting: a blocking call must end with `-EINTR`
/// so that the handler can run.
fn interrupting(th: &Thread) -> bool {
    th.upcall.is_some()
}

/// Wakes thread `slot` if it sleeps in a wait that an upcall interrupts (also while its task is
/// stopped); returns whether it did.
///
/// The wait notices the upcall and fails with `-EINTR` (see [`interrupting`]);
/// an interrupted IPC call is withdrawn, so its server can no longer touch the
/// client's buffer.
fn interrupt_sleep(t: &mut Table, slot: usize) -> bool {
    if !t.threads[slot].interruptible() {
        return false;
    }
    if t.threads[slot].state == State::BlockedCall {
        CALL_RESULT[slot].store(-EINTR, Ordering::Relaxed);
    }
    t.set_state(slot, State::Ready);
    true
}

/// What the running thread must do before it returns to user mode.
enum Before {
    /// Its task has ended: end.
    Exit,
    /// Its task is stopped, or its quantum is over: let others run first.
    Wait,
    /// Go, entering this upcall if there is one.
    Go(Option<Upcall>),
}

/// The last step on every way back to user mode, with the user registers `f`: at the end of
/// every system call (number `nr`, whose result is in `f`) and of every interrupt that
/// arrived in user mode (`nr` is `None`).
///
/// The thread ends if its task has ended, waits while its task is stopped, gives way once it
/// has had its quantum and others wait (preemption), and enters its upcall, if it has one. A
/// thread whose stack cannot take the upcall's frame has faulted.
pub(crate) fn return_to_user(f: &mut UserContext, nr: Option<u64>) {
    // Only if something concerns this CPU's thread. (What comes after this looks interrupts the
    // CPU as soon as it is in user mode.)
    let attention = &ATTENTION[percpu::index()];
    if attention.load(Ordering::Relaxed) && attention.swap(false, Ordering::Acquire) {
        attend(f, nr);
    }
}

/// [`return_to_user`], when something concerns this CPU's thread. On its own, so that the way back
/// from most system calls need not save the registers that this uses.
#[inline(never)]
fn attend(f: &mut UserContext, nr: Option<u64>) {
    let up = loop {
        let before = {
            let mut t = table();
            let me = t.me();
            let cpu = percpu::index();
            let task = &t.tasks[t.threads[me].task];
            if t.threads[me].killed || !task.alive() {
                Before::Exit
            } else if task.stopped || t.cpus[cpu].resched {
                Before::Wait
            } else {
                Before::Go(t.threads[me].upcall.take())
            }
        };
        match before {
            Before::Exit => exit_current(),
            Before::Wait => schedule(),
            Before::Go(up) => break up,
        }
    };
    let Some(up) = up else {
        return;
    };
    if let Some(nr) = nr {
        if f.returned() == -EINTR && up.restart {
            // So that returning from the handler makes the call again. A reply is made only once:
            // its client may have made another call since, which is not the one to complete.
            f.restart_syscall(match nr {
                nr::IPC_REPLY_RECV => nr::IPC_RECV, // It has the same first argument.
                nr => nr,
            });
        }
    }
    let frame = Frame::new(&up, f);
    // Only mapped, writable user memory: the stack may have to grow for it.
    match Frame::address(f.sp()) {
        Some(addr) if copy_out(addr, frame.as_bytes()) => {
            Frame::enter_handler(f, &up, addr);
        }
        _ => end_current(Why::Fault),
    }
}

/// Returns from an upcall handler (the `rt_sigreturn` system call).
///
/// The handler's `ret` went to its restorer, which made this call with the
/// stack pointer at the frame's `ucontext`. Restores the registers saved
/// there, and returns the interrupted `rax`, so that the system call
/// dispatcher hands it back unchanged. A frame that cannot be read, or that
/// would resume at a kernel address, is a fault.
pub(crate) fn rt_sigreturn(f: &mut UserContext) -> i64 {
    let mut saved = SavedContext::empty();
    if copy_in(f.sp(), saved.as_mut_bytes()) && saved.restore(f) {
        f.returned()
    } else {
        end_current(Why::Fault)
    }
}

// ---- The memory manager ----------------------------------------------------------------------

/// Makes the memory manager's operation `op` with `args` on the running thread's behalf (a
/// memory system call, the mapping of a device's registers, a page fault), as a call that the
/// thread makes (its message carries `args`); the thread waits for the reply, which is the result.
///
/// `-ENOSYS` before there is a memory manager, and `-EDEADLK` from the memory manager itself.
pub(crate) fn forward(op: u64, args: [u64; 6]) -> i64 {
    let mm = MEMORY_MANAGER.load(Ordering::Relaxed);
    if mm == 0 {
        return -ENOSYS;
    }
    call(
        mm,
        op,
        0,
        0,
        Access::ReadOnly,
        false,
        Origin::Forwarded(args),
    )
}

/// Returns to user mode after a page fault that the memory manager resolved ([`page_fault`]), with
/// the user registers `f`: the thread makes the access again.
///
/// It is the end of an interrupt, but one in which the thread waited, as in a system call: what
/// happened meanwhile (an upcall, a stop) must be looked at, and [`run`] and [`Table::kick`] have
/// noted it.
pub(crate) fn fault_return(f: &mut UserContext) {
    return_to_user(f, None);
}

/// Asks the memory manager to resolve a page fault of the running thread at `addr` (`access`
/// has the `FAULT_*` bits of [`haisuli_abi::mm`]), as a call the thread makes; returns whether it
/// did, and the thread may make the access again (see [`fault_return`]). Otherwise the fault is
/// fatal.
///
/// The memory manager's own memory never faults: its faults are fatal.
pub(crate) fn page_fault(addr: u64, access: u64) -> bool {
    !current_is_memory_manager()
        && forward(haisuli_abi::mm::OP_FAULT, [addr, access, 0, 0, 0, 0]) == 0
}

/// Makes the pages of `[ptr, ptr + len)` of the running task's memory present (and writable, if
/// `write`), asking the memory manager for the ones that are not, as a page fault would; returns
/// whether they are now.
///
/// The kernel itself never faults on user memory: a system call calls this before it touches a
/// buffer, without any lock held (it may wait for the memory manager). A page may still go
/// before the copy (another thread may unmap it): then the copy fails with `-EFAULT`.
pub(crate) fn user_buffer(ptr: u64, len: u64, write: bool) -> bool {
    user_buffer_in(current_space(), ptr, len, write)
}

/// [`user_buffer`], for a caller that knows the running task's address space already.
fn user_buffer_in(space: AddressSpace, ptr: u64, len: u64, write: bool) -> bool {
    let Some(end) = ptr.checked_add(len) else {
        return false;
    };
    let access = if write {
        haisuli_abi::mm::FAULT_WRITE
    } else {
        0
    };
    let mut from = ptr;
    let mut faulted = None;
    loop {
        match vmm::first_missing(space, from, end - from, write) {
            Ok(None) => return true,
            Err(()) => return false,
            // Once per page: if the memory manager said yes, and it is still missing, no.
            Ok(Some(page)) if faulted == Some(page) => return false,
            Ok(Some(page)) => {
                if !page_fault(page, access) {
                    return false;
                }
                faulted = Some(page);
                from = page.max(ptr);
            }
        }
    }
}

/// Copies `data` to the running task's memory at `dst`, with its pages faulted in first (see
/// [`user_buffer`]); `false` if it cannot.
pub(crate) fn copy_out(dst: u64, data: &[u8]) -> bool {
    user_buffer(dst, data.len() as u64, true) && vmm::copy_to_user(current_space(), dst, data)
}

/// Fills `buf` from the running task's memory at `src`, with its pages faulted in first (see
/// [`user_buffer`]); `false` if it cannot.
pub(crate) fn copy_in(src: u64, buf: &mut [u8]) -> bool {
    user_buffer(src, buf.len() as u64, false) && vmm::copy_from_user(current_space(), src, buf)
}

/// Grants the running, privileged task device `id`, whose registers are memory-mapped at
/// physical `regs..regs + len` (see [`crate::device`]): the memory manager maps them into its
/// address space, where it likes. Returns their address.
pub(crate) fn grant_device_memory(id: u64, regs: u64, len: u64) -> i64 {
    if id >= 64 {
        return -ENODEV;
    }
    {
        let mut t = table();
        let p = t.cur_mut();
        if !p.privileged {
            return -EPERM;
        }
        p.devices |= 1 << id;
    }
    forward(haisuli_abi::mm::OP_MAP_DEVICE, [id, regs, len, 0, 0, 0])
}

/// Whether device `id` is granted to the task that runs in `space` (whose registers the memory
/// manager may map there).
pub(crate) fn device_granted(space: AddressSpace, id: u64) -> bool {
    id < 64
        && table()
            .tasks
            .iter()
            .any(|p| p.alive() && p.space == space && p.devices & (1 << id) != 0)
}

/// Whether the running thread belongs to the memory manager: the only task that may make the
/// memory calls (see [`crate::memory`]).
pub(crate) fn current_is_memory_manager() -> bool {
    current_tid() == MEMORY_MANAGER.load(Ordering::Relaxed)
}

/// Whether `space` is free for the memory manager to take apart: no task runs in it (any more),
/// and the memory manager has heard that it is free.
pub(crate) fn space_unused(space: AddressSpace) -> bool {
    !table().space_in_use(space)
}

/// Lets the running, privileged task use the I/O ports `ports`, of a device granted to it (see
/// [`crate::device`]).
///
/// Fails with `-ENODEV` on an architecture without I/O ports. Other threads of the task get the
/// new permissions the next time they are switched to.
pub(crate) fn allow_ports(ports: core::ops::Range<u64>) -> Result<(), i64> {
    let mut t = table();
    let me = t.me();
    let p = t.cur_mut();
    if !p.privileged {
        return Err(-EPERM);
    }
    if !p.io.allow(ports) {
        return Err(-ENODEV);
    }
    // Takes effect on return to user mode.
    arch::Cpu::prepare_thread(me, &p.io);
    Ok(())
}

// ---- IPC: asynchronous per-task mailbox (microkernel message passing) ----

pub(crate) fn ipc_send(dest: u64, a: u64, b: u64) -> i64 {
    let mut t = table();
    let from = t.cur().id;
    let Some(slot) = t.live_slot(dest) else {
        return -ESRCH;
    };
    let d = &mut t.tasks[slot];
    if d.mb_len == MBOX_SIZE {
        return -EAGAIN; // The mailbox is full.
    }
    let tail = (d.mb_head + d.mb_len) % MBOX_SIZE;
    d.mbox[tail] = Msg { from, a, b };
    d.mb_len += 1;
    t.wake_receiver(slot);
    0
}

/// Called from the interrupt handler: line `line` fired for task `tid`.
pub(crate) fn irq_notify(tid: u64, line: u64) {
    let mut t = table();
    if let Some(slot) = t.live_slot(tid) {
        t.tasks[slot].irq_pending |= 1 << line;
        t.wake_receiver(slot);
    }
}

/// A message, as `ipc_recv` writes it (see [`haisuli_abi::message`]).
type Message = [u64; message::WORDS];

/// The message `[from, a, b, from]`, with nothing else in it: a notification.
fn notification(from: u64, a: u64, b: u64) -> Message {
    let mut msg = [0; message::WORDS];
    msg[..4].copy_from_slice(&[from, a, b, from]);
    msg
}

/// Waits for the next message and writes it to `out` (the `ipc_recv` system call).
///
/// Delivers, in order of priority: for the memory manager the address spaces that nothing uses
/// any more (`[0, KMSG_SPACE_FREE, space, 0]`), for the file system server the files that are
/// closed (`[0, KMSG_FILES_CLOSED, handles, 0]`), IRQ notifications `[0, KMSG_IRQ, line, 0]`,
/// for the task manager the reports of ended tasks (`[0, KMSG_TASK_EXIT, tid, 0]`
/// and `[0, KMSG_TASK_FAULT, tid, 0]`), mailbox messages `[task, a, b, task]`, then the oldest
/// pending call `[client thread, op, len, client task, ...]`.
pub(crate) fn ipc_recv(out: u64) -> i64 {
    reply_and_receive(out, None)
}

/// Completes a received call from thread `client`, then waits for the next message (the
/// `ipc_reply_recv` system call): [`ipc_reply`] and [`ipc_recv`] under one hold of the lock.
///
/// Whether the client was still there to get the reply is not reported.
pub(crate) fn ipc_reply_recv(out: u64, client: u64, status: u64) -> i64 {
    reply_and_receive(out, Some((client, status)))
}

/// [`ipc_recv`], after the reply `(client, status)`, if any.
fn reply_and_receive(out: u64, mut reply: Option<(u64, u64)>) -> i64 {
    let space = current_space();
    if !user_buffer_in(space, out, size_of::<Message>() as u64, true) {
        return -EFAULT;
    }
    loop {
        let mut t = table();
        // An error means that the client is gone: there is nobody to tell.
        let client = reply
            .take()
            .and_then(|(client, status)| t.complete_call(client, status).ok());
        let msg = next_message(&mut t);
        let me = t.me();
        if msg.is_none() && !interrupting(&t.threads[me]) {
            t.set_state(me, State::BlockedRecv);
            leave(t, client);
            continue;
        }
        if client.is_some() {
            t.kick_later(); // This thread goes on.
        }
        let Some(msg) = msg else {
            return -EINTR;
        };
        drop(t);
        let mut bytes = [0u8; size_of::<Message>()];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(msg) {
            *chunk = word.to_ne_bytes();
        }
        // The pages were present above; only if they went meanwhile, once more with a fault.
        let copied = vmm::copy_to_user(space, out, &bytes) || copy_out(out, &bytes);
        return if copied { 0 } else { -EFAULT };
    }
}

/// Take the current task's next message, if any.
fn next_message(t: &mut Table) -> Option<Message> {
    let my = t.my_task();
    let is_manager = t.manager_slot() == Some(my);
    let is_memory_manager = t.mm_slot() == Some(my);
    if is_memory_manager && t.released_len > 0 {
        t.released_len -= 1;
        let space = t.released[t.released_len];
        return Some(notification(PID_KERNEL, KMSG_SPACE_FREE, space.root()));
    }
    if t.closed != 0 && t.tasks[my].id == FILE_SERVER.load(Ordering::Relaxed) {
        let handles = core::mem::take(&mut t.closed);
        return Some(notification(PID_KERNEL, KMSG_FILES_CLOSED, handles));
    }
    let me = &mut t.tasks[my];
    if me.irq_pending != 0 {
        let line = me.irq_pending.trailing_zeros() as u64;
        me.irq_pending &= !(1 << line);
        return Some(notification(PID_KERNEL, KMSG_IRQ, line));
    }
    if is_manager {
        for (kind, slots) in [
            (KMSG_TASK_EXIT, &mut t.ended),
            (KMSG_TASK_FAULT, &mut t.faulted),
        ] {
            if *slots != 0 {
                let slot = slots.trailing_zeros() as u64;
                *slots &= !(1 << slot);
                return Some(notification(PID_KERNEL, kind, slot + 1));
            }
        }
    }
    let me = &mut t.tasks[my];
    if me.mb_len > 0 {
        let m = me.mbox[me.mb_head];
        me.mb_head = (me.mb_head + 1) % MBOX_SIZE;
        me.mb_len -= 1;
        return Some(notification(m.from, m.a, m.b));
    }
    let server = me.id;
    let client = t
        .threads_in(State::BlockedCall)
        .filter(|&i| {
            let call = &t.threads[i].call;
            call.server == server && !call.received
        })
        .min_by_key(|&i| t.threads[i].call.seq)?;
    let c = &mut t.threads[client];
    c.call.received = true;
    let task = t.tasks[c.task].id;
    let call = &t.threads[client].call;
    let mut msg = [0; message::WORDS];
    msg[..message::HEADER_WORDS].copy_from_slice(&[
        client as u64 + 1,
        call.op,
        call.len,
        task,
        if call.forwarded {
            message::FORWARDED
        } else {
            0
        },
        // Only the memory manager learns the address space of the caller's task.
        if is_memory_manager {
            call.space.root()
        } else {
            0
        },
    ]);
    msg[message::HEADER_WORDS..].copy_from_slice(&call.data);
    Some(msg)
}

// ---- IPC: synchronous calls -------------------------------------------------

/// Sends request `op` with buffer `buf[..len]` to task `dest` and waits for the reply.
///
/// Returns the reply status. `access` limits what the server may do with the
/// buffer (the `IPC_CALL` system call grants both reading and writing). An
/// `interruptible` call fails with `-EINTR` when an upcall arrives; it is then
/// withdrawn, so the server can no longer reach the buffer.
pub(crate) fn ipc_call(
    dest: u64,
    op: u64,
    buf: u64,
    len: u64,
    access: Access,
    interruptible: bool,
) -> i64 {
    call(dest, op, buf, len, access, interruptible, Origin::Thread)
}

/// Whose call it is, as its server sees it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The thread's own, as far as the server knows.
    Thread,
    /// The kernel's, on the thread's behalf ([`message::FORWARDED`]).
    Kernel,
    /// The same, and the message carries these arguments instead of the start of the buffer.
    Forwarded([u64; 6]),
}

/// [`ipc_call`], for a call of any origin.
fn call(
    dest: u64,
    op: u64,
    buf: u64,
    len: u64,
    access: Access,
    interruptible: bool,
    origin: Origin,
) -> i64 {
    let space = current_space();
    // The buffer's pages present: the server reaches it while the caller waits.
    if !user_buffer_in(space, buf, len, access != Access::ReadOnly) {
        return -EFAULT;
    }
    let mut data = [0u64; message::DATA_WORDS];
    if let Origin::Forwarded(args) = origin {
        data[..args.len()].copy_from_slice(&args);
    } else if access.allows(false) && len > 0 {
        let mut bytes = [0u8; message::DATA_LEN];
        let n = len.min(message::DATA_LEN as u64) as usize;
        if !vmm::copy_from_user(space, buf, &mut bytes[..n]) {
            return -EFAULT;
        }
        for (word, chunk) in data.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_ne_bytes(*chunk);
        }
    }
    let mut t = table();
    let me = t.me();
    if interruptible && interrupting(&t.threads[me]) {
        return -EINTR;
    }
    let Some(server) = t.live_slot(dest) else {
        return -ESRCH;
    };
    if server == t.my_task() {
        return -EDEADLK;
    }
    t.call_seq += 1;
    t.threads[me].call = Call {
        server: dest,
        op,
        buf,
        len,
        access,
        seq: t.call_seq,
        received: false,
        interruptible,
        forwarded: origin != Origin::Thread,
        space,
        data,
    };
    t.set_state(me, State::BlockedCall);
    let receiver = t.wake_receiver_here(server);
    leave(t, receiver); // Until `ipc_reply` (or the server's death) makes us ready.
    CALL_RESULT[me].load(Ordering::Relaxed)
}

/// Completes a received call from thread `client` (the `ipc_reply` system call).
pub(crate) fn ipc_reply(client: u64, status: u64) -> i64 {
    let mut t = table();
    match t.complete_call(client, status) {
        Ok(_) => {
            t.kick_later();
            0
        }
        Err(e) => e,
    }
}

/// Copies between the caller's `local[..len]` and thread `client`'s call buffer at `offset`.
///
/// This implements the `ipc_read` and `ipc_write` system calls. It copies at
/// most the rest of the client's buffer and returns the number of bytes
/// copied, or `-EACCES` if the call's [`Access`] does not allow this
/// direction. The client's task is *pinned* meanwhile: its memory stays, even if it ends.
pub(crate) fn ipc_transfer(client: u64, offset: u64, local: u64, len: u64, to_client: bool) -> i64 {
    // The caller's own buffer present; the client's was made present when it called.
    if !user_buffer(local, len, !to_client) {
        return -EFAULT;
    }
    let (remote, n, task, client_space, my_space) = {
        let mut t = table();
        let slot = match t.received_call(client) {
            Ok(slot) => slot,
            Err(e) => return e,
        };
        let call = &t.threads[slot].call;
        if !call.access.allows(to_client) {
            return -EACCES;
        }
        if offset > call.len {
            return -EINVAL;
        }
        let (remote, n) = (call.buf + offset, len.min(call.len - offset));
        let task = t.threads[slot].task;
        t.tasks[task].pins += 1;
        (remote, n, task, t.tasks[task].space, t.cur().space)
    };
    let ok = if to_client {
        vmm::copy_user_to_user(client_space, remote, my_space, local, n)
    } else {
        vmm::copy_user_to_user(my_space, local, client_space, remote, n)
    };
    table().tasks[task].pins -= 1;
    reap();
    if ok {
        n as i64
    } else {
        -EFAULT
    }
}

// ---- Well-known services ----------------------------------------------------

/// Registers the current, privileged task as service `id` (the `svc_register` system call).
///
/// Registering as [`svc::PROC`] makes it the task manager.
pub(crate) fn svc_register(id: u64) -> i64 {
    if id == 0 || id >= svc::MAX {
        return -EINVAL;
    }
    let mut t = table();
    // The kernel registers the memory manager, for good.
    if !t.cur().privileged || id == svc::MM {
        return -EPERM;
    }
    let me = t.cur().id;
    let holder = t.services[id as usize];
    if holder != 0 && holder != me && t.live_slot(holder).is_some() {
        return -EBUSY;
    }
    t.services[id as usize] = me;
    if id == svc::VFS {
        FILE_SERVER.store(me, Ordering::Relaxed);
    }
    for i in t.threads_in(State::BlockedService) {
        t.set_state(i, State::Ready); // They retry their lookup.
    }
    t.kick_idle();
    0
}

/// The live task registered as service `id` (valid), if there is one.
fn service(t: &Table, id: u64) -> Option<u64> {
    let tid = t.services[id as usize];
    t.live_slot(tid).map(|_| tid)
}

/// Returns the task providing service `id` (the `svc_lookup` system call).
pub(crate) fn svc_lookup(id: u64) -> i64 {
    if id == 0 || id >= svc::MAX {
        return -EINVAL;
    }
    service(&table(), id).map_or(-ESRCH, |tid| tid as i64)
}

/// Returns the task providing service `id`, waiting for it to register (the
/// `svc_wait` system call).
///
/// `interruptible`: whether an upcall ends the wait with `-EINTR`.
///
/// The lookup and going to sleep happen under one hold of the lock: a registration on another
/// CPU in between would otherwise wake the waiters before this thread is one of them, and it
/// would sleep until the next registration.
fn wait_for_service(id: u64, interruptible: bool) -> i64 {
    if id == 0 || id >= svc::MAX {
        return -EINVAL;
    }
    loop {
        let mut t = table();
        if let Some(tid) = service(&t, id) {
            return tid as i64;
        }
        let me = t.me();
        if interruptible && interrupting(&t.threads[me]) {
            return -EINTR;
        }
        t.set_state(me, State::BlockedService);
        leave(t, None);
    }
}

/// The `svc_wait` system call: [`svc_lookup`], but waits for the service.
pub(crate) fn svc_wait(id: u64) -> i64 {
    wait_for_service(id, true)
}

/// Forwards `read(0)` / `write(1|2)` to the console server as an `ipc_call`.
///
/// The call lets the server only write / only read the caller's buffer.
/// During boot the console may not have registered yet: wait for it.
///
/// A `read` may wait for a long time, for someone to type a line, so an
/// upcall interrupts it; a `write` always completes.
pub(crate) fn console_call(op: u64, buf: u64, len: u64, access: Access) -> i64 {
    let interruptible = op == console::OP_READ;
    match wait_for_service(svc::CONSOLE, interruptible) {
        // The console server itself must drive the hardware directly (a call
        // to itself fails with EDEADLK).
        tid if tid > 0 => ipc_call(tid as u64, op, buf, len, access, interruptible),
        e => e,
    }
}

/// Forwards operation `op` on an open file, with the caller's buffer `buf[..len]`, to the file
/// system server, as a call that the thread makes ([`Origin::Kernel`]).
///
/// It is not interruptible: the server never waits for anything but memory.
pub(crate) fn file_call(op: u64, file: &Description, buf: u64, len: u64, access: Access) -> i64 {
    let request = vfs::Request::new(op, file.0 as u64);
    call_file_server(request, buf, len, access, Origin::Kernel)
}

/// Moves the offset of an open file, in the file system server (the `lseek` system call).
pub(crate) fn file_seek(file: &Description, offset: u64, whence: u64) -> i64 {
    let request = vfs::Request::new(vfs::OP_SEEK, file.0 as u64);
    let args = Origin::Forwarded([offset, whence, 0, 0, 0, 0]);
    call_file_server(request, 0, 0, Access::ReadOnly, args)
}

/// Makes the call for `request` to the file system server, waiting for it to register first:
/// during boot, init may be faster.
fn call_file_server(
    request: vfs::Request,
    buf: u64,
    len: u64,
    access: Access,
    origin: Origin,
) -> i64 {
    let server = match FILE_SERVER.load(Ordering::Relaxed) {
        0 => match wait_for_service(svc::VFS, false) {
            tid if tid > 0 => tid as u64,
            e => return e,
        },
        tid => tid,
    };
    call(server, request.word(), buf, len, access, false, origin)
}
