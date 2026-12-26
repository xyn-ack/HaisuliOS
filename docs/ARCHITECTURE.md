# Architecture

How HaisuliOS works inside: the layout of the source, the kernel's mechanisms and the user-space
servers built on them. The [README](../README.md) has the overview and how to build and run it;
[TESTING.md](TESTING.md) how it is tested.

* [Source layout](#source-layout)
* [Unsafe code](#unsafe-code)
* [Boot](#boot)
* [CPUs and threads](#cpus-and-threads)
* [Virtual address space (per task)](#virtual-address-space-per-task)
* [Syscall ABI](#syscall-abi)
* [Processes](#processes)
* [Programs](#programs)
* [Files](#files)
* [Devices](#devices)
* [Console server](#console-server)
* [Signals and job control](#signals-and-job-control)

## Source layout

The kernel's hardware layer has two axes, so that another CPU architecture (ARM, say) can be
added beside the first: `kernel/arch/` is the CPU architecture (traps, context switch, page
tables, per-CPU data, the CPU's own interrupts), and `kernel/platform/` is the machine around it
(the boot protocol, the interrupt controller, the serial line, firmware tables, power). Each has
one implementation per architecture or platform, in its own directory, selected at compile time;
the rest of the kernel uses only what their `mod.rs` files re-export, and never names an
architecture's or a platform's directory (`arch::x86_64`, `platform::pc`). That re-export list is
the contract a new architecture or platform implements, and traits make the compiler check it.

The architecture's contract (`kernel/arch/mod.rs`):

* `UserRegs`, for `UserContext`: everything generic code may do with a thread's saved user
  registers (read the system call's number and arguments, set the return value, restart the
  call, move the stack pointer, tell user mode from kernel mode), so no generic file names a
  register.
* `PageTables`, for `Paging`: the shape of the page tables (levels, bits per level, page size,
  which root entries are user space), the format of an entry, how an address space gets the
  kernel's half and becomes a CPU's, and how CPUs forget translations (one CPU's, or every CPU's
  at once where the hardware broadcasts it, as arm64's does). `vmm` walks them generically, with
  `Prot` (user, write, execute) for permissions and an `AddressSpace` for a root, so no generic
  file knows an entry's bits or what a PML4 is.
* `Processor`, for `Cpu`: setting up a CPU (`init_cpu`: on x86_64 the GDT and TSS, the IDT, the
  local APIC and its timer's calibration, `syscall`), starting the others from the hardware ids
  the platform lists (`start_cpus`), preparing a CPU for a thread (`prepare_thread`: on x86_64
  the TSS's kernel stack and I/O bitmap, and the `syscall` stack), waiting for an interrupt and
  halting.
* `CpuInterrupts`, for `Cpu`: the CPU's own interrupts: starting the tick, sending the
  reschedule IPI to a CPU (by the kernel's index for it, not a hardware id), end of interrupt.
* `IoPermissions`, for `IoPorts`: the I/O ports a task may use, opaque to generic code (on x86_64
  the TSS's bitmap); what a device grant does for registers in the I/O port space, which arm64
  does not have.
  The architecture's interrupt entry tells the generic dispatch (`irq::dispatch`) where an
  interrupt came from as an `Interrupt`: the tick, a reschedule, a platform interrupt line, or
  nothing (spurious), so `irq` knows no vectors.

Plus the modules that every architecture provides with the same interface, `context` (kernel
stacks, the context switch), `percpu`, `phys` and `upcall` (the upcall frame), and constants such
as `ELF_MACHINE`, the machine type of the programs the CPU runs.

The platform's contract (`kernel/platform/mod.rs`), all for `Board`:

* `Machine`: the early console (where the kernel's log goes), a busy-wait for the delays of
  booting, the hardware ids of the CPUs the firmware lists (`CpuIds`), powering off, and the
  devices that user-space drivers may be given (`Device`; see *Devices*).
* `BootInfo`: what the boot loader left, in platform-neutral terms: the available memory, the
  memory its own data takes (which the kernel keeps out of the allocator), and the boot modules
  (`Module`: contents and name). Multiboot on the PC; a device tree on arm64.
* `InterruptController`: the platform's interrupt lines: how many, which are reserved, masking,
  unmasking, and acknowledging one that fired.

The platform may use the architecture it is built on, by name (the PC's devices are reached with
`arch::x86_64`'s port I/O); the architecture does not depend on the platform, except that the
boot entry speaks the boot loader's protocol (x86_64's takes the Multiboot handshake from
`platform::pc`). So booting reads, in `main.rs`: the platform's early console, the architecture's
`init_cpu` (with the platform's delays), the frame table from the platform's memory map, the
platform's interrupt controller, the memory server from the first boot module, handing it the
rest of the memory, then the architecture's `start_cpus` for the platform's `cpus()`. [TODO.md](../TODO.md) has what the arm64 port leaves for later.

```
kernel/            the kernel
  main.rs          kmain (booting, through the contracts), panic handler; denies unsafe code
                   crate-wide
  arch/            hardware layer, the CPU architecture: one directory per architecture,
                   selected at compile time behind one contract (see mod.rs: what it
                   re-exports, and the UserRegs, PageTables, Processor and CpuInterrupts traits)
    x86_64/
      mod.rs       Cpu: the Processor and CpuInterrupts traits, on the modules below
      boot.rs      Multiboot entry, 32->64-bit switch, boot page tables (asm)
      cpu.rs       privileged instructions; port I/O on a fixed list of devices
      percpu.rs    each CPU's own block, through GS (swapgs on every user/kernel switch)
      apic.rs      local APICs: the tick, IPIs (each CPU's APIC id), starting CPUs
      smp.rs       starting the other CPUs: the real-mode trampoline (asm)
      entry.rs     exception/IRQ/syscall entry stubs, UserRegs, return to user mode (asm)
      context.rs   kernel stacks, per-CPU idle contexts, context switch
      gdt.rs       GDT + a TSS per CPU (layout chosen for SYSCALL/SYSRET), I/O bitmap
      idt.rs       IDT: every gate; CPU exception handling; vectors to interrupt sources
      upcall.rs    the frame that enters a handler (Linux x86_64 signal frame layout)
      paging.rs    the 4-level page-table format (PageTables), the kernel's half (PML4[0])
      phys.rs      physical memory access, limited to allocator-owned frames
      x86.rs       names for the CPU's numbers: register bits, vectors, descriptors
    aarch64/
      mod.rs       Cpu: the Processor and CpuInterrupts traits, on the modules below
      boot.rs      Linux Image header and entry (EL1, device tree), boot tables, MMU (asm)
      cpu.rs       privileged instructions and system registers
      percpu.rs    each CPU's own block, through TPIDR_EL1
      entry.rs     exception vectors, the trap frame (with FP/SIMD), UserRegs (asm)
      context.rs   kernel stacks, per-CPU idle contexts, context switch
      paging.rs    the stage 1 tables (PageTables), user space in TTBR0_EL1
      phys.rs      physical memory access through the linear map
      gic.rs       the GICv3 CPU interface: taking and ending interrupts, SGIs
      timer.rs     the generic timer: the tick, short waits
      psci.rs      PSCI: CPU_ON, SYSTEM_OFF
      smp.rs       starting the other CPUs
      upcall.rs    the frame that enters a handler (Linux arm64 signal frame layout)
  platform/        hardware layer, the machine around the CPU: one directory per platform,
                   behind one contract (see mod.rs: the Machine, BootInfo and
                   InterruptController traits)
    pc/
      mod.rs       Board (the PC): the platform's traits, on the modules below
      multiboot.rs boot-loader information: memory map, boot modules
      acpi.rs      the CPUs the firmware's MADT lists
      pic.rs       the 8259 interrupt controllers
      pit.rs       the 8254 timer, as a boot-time stopwatch
      uart.rs      the COM1 16550, the serial line's transmitter
      power.rs     powering off (QEMU's isa-debug-exit)
    qemu_virt/
      mod.rs       Board (QEMU's virt): the platform's traits; the boot modules in the initrd
      fdt.rs       the device tree
      gic.rs       the GICv3 distributor and redistributors
      pl011.rs     the PL011 UART, the serial line's transmitter
  sync.rs          Lock: a ticket spinlock that panics on re-entrant use
  irq.rs           forwarding interrupt lines to drivers; every interrupt's dispatch, by
                   source (the tick, a reschedule, a line)
  frames.rs        the frame table: who owns each frame of RAM (the kernel, the memory
                   server, a page table); the frames taken at boot, the rest handed over
  vmm.rs           address spaces: a generic page-table walk (map, unmap, protect, list,
                   take apart, on the memory server's behalf) and every access to user memory
  tlb.rs           TLB shootdown: making every CPU forget translations that changed
  memory.rs        the memory server's system calls (vm_map and the others), and their checks
  elf.rs           ELF64 loader for the memory server itself (it loads every other program)
  program.rs       the memory server's first address space: its image, stack and arguments
  files.rs         open files: references to the file system server's handles
  task.rs          Tasks and threads, the scheduler of every CPU, task control, upcalls,
                   calls forwarded to the memory server, IPC, services
  upcall.rs        an upcall request (the handler to enter; the frame is the architecture's)
  device.rs        devices for user-space drivers: their descriptions, and granting them
  syscall.rs       Syscall dispatcher (the architecture's Linux numbers)
  serial.rs        the kernel debug log (and the console's transmitter), print!/println!
abi/               syscall numbers (per architecture), errno values, IPC protocols,
                   device descriptions, the 16550's and PL011's registers (kernel + user)
user/rt/           user runtime: entry point, syscall wrappers (the memory calls too), POSIX
                   process calls (requests to the process server), print!, panics
  src/arch/        all of user space's assembly, one file per architecture: the
                   system call, _start, the clone and sigreturn stubs, port I/O
  src/device.rs    a granted device's registers (I/O ports or memory-mapped)
  src/thread.rs    threads: spawn and join, on the kernel's clone and exit
user/mm/           memory server: the machine's memory, every address space, programs
  src/frames.rs    the frame allocator (a FrameAllocator: a bitmap so far) and its reserve
  src/space.rs     an address space's layout: its areas (image, heap, stack, mappings)
  src/program.rs   ELF files, argument blocks and the initial stack
user/proc/         process server: POSIX processes and signals
  src/signals.rs   dispositions, default actions, signal sets
user/vfs/          file system server: every file, in RAM
  src/path.rs      paths, normalised
  src/ramfs.rs     the RAM file system, behind the FileSystem trait
  src/ramdisk.rs   unpacks the boot ramdisk (ustar)
user/console/      console server (/sbin/console)
user/coreutils/    programs for /bin: echo, true, false, nproc
user/probe_test/   /bin/probe_test: a test program for what the shell cannot reach
user/smp_test/     /bin/smp_test: a test program for multiple CPUs and threads
user/mm_test/      /bin/mm_test: a test program for the memory server
user/fs_test/      /bin/fs_test: a test program for files and descriptors
user/ipc_bench/    /bin/ipc_bench: a benchmark of IPC and what is built on it
user/init/         init (pid 1): /etc/motd, then a job control shell
  src/words.rs     command line words: quotes, `$?`, `&`, redirection operators
  src/redirect.rs  applying (and undoing) redirections
  src/traps.rs     the shell's signal handling and `trap`
user/user.ld       linker script for user programs
docs/              this file and TESTING.md
rootfs/            contents of the boot ramdisk (rootfs/etc/motd = /etc/motd), besides
                   the programs in /sbin and /bin, which the build adds
test/              tests (see TESTING.md)
```

## Unsafe code

Unsafe Rust is used only where nothing else can do the job: privileged
instructions, the entry and context-switch assembly, and memory that the
boot loader or the hardware defines. It lives in a few small modules that
wrap it in safe interfaces. The restrictions of those interfaces are what
make them safe:

* `kernel/arch/` and `kernel/platform/`: device registers (x86 port I/O, or
  memory-mapped registers in arm64's linear map) only of a fixed list of
  devices that cannot do DMA, with bounds-checked register offsets. Physical
  memory access only to frames the allocator owns; `phys` itself refuses
  anything in the kernel image, in boot-loader data (recorded with its
  `keep_out`) or, on x86_64, below 1 MiB. A context switch only to contexts that the
  context module itself saved, and never to one that another CPU has not
  finished leaving. (On top of that, `vmm::map_user` maps only allocator
  frames, so user space never sees kernel memory.) The local APIC's
  registers only at their fixed offsets, in the page the boot page tables
  map, or as their MSRs. Firmware tables (ACPI) only where no allocator frame or kernel data
  lies, read-only; likewise the device tree and the initrd on arm64, which
  are kept out of the allocator. The CPU trampoline only in its one page of
  conventional memory, which nothing else uses. The GS base (TPIDR_EL1 on
  arm64) only as a pointer to the CPU's own block. Device registers are mapped
  into a driver only for a device the machine lists (`device_grant`), and those
  pages are neither copied by `task_fork` nor read by the kernel for the task.
* `kernel/sync.rs`: `Lock`, a ticket spinlock, which guards the task table,
  the TSSs, the serial line and the page-table changes (all
  other shared kernel state is atomics). Kernel code runs with interrupts
  disabled, so only another CPU can hold it while this one waits; if the
  same CPU finds it held, that is re-entrant use, which panics instead of
  deadlocking (or creating aliased `&mut`).
* `user/rt`: all of user space's assembly, in `src/arch/` (one file per
  architecture: the system call instruction, `_start`, the thread and
  signal-return stubs, x86's port I/O), and the start-up code, which reads
  the arguments only within the initial stack area. The wrappers
  pass the kernel only pointers taken from borrows of the right length and
  mutability (`&mut` whenever the kernel or an IPC server may write). A
  `write()` buffer can be a shared borrow because the kernel enforces that
  the console server only reads it (see below). `thread` starts a thread
  with `clone` on a stack that no Rust object lives in, and ends it without
  touching that stack once it has said so. `device` accesses a device's
  registers only once the kernel has granted them, and only within them.
* `user/proc` and `user/vfs`: handing out the server's state, which is too big for the stack,
  as a `&'static mut` from a `static`: once, which an atomic flag enforces.

Every other kernel module is checked by the compiler: `main.rs` sets
`#![deny(unsafe_code)]` and allows it only for `arch`, `platform` and
`sync`. `init` is
`#![forbid(unsafe_code)]`. Every unsafe block carries a `SAFETY:` comment
(`clippy::undocumented_unsafe_blocks` is denied). The kernel also relies on
compiler-builtins for `memcpy` and friends instead of defining them itself.

## Boot

The boot loader loads the kernel and a list of **boot modules**: only what it
takes to load programs from the file system. The kernel starts the first one,
the **memory server**, as task 1, and hands it the machine's memory (see
*Memory*): `[kernel] 31580 frames (123 MiB) for the memory server`. The memory
server starts the other modules that are ELF files, in order: init, the process
server and the file system server, as tasks 2, 3 and 4. The process server
adopts the first two as processes, with pids in the order they started, so init
is pid 1 and the process server pid 2; the memory server and the file system
server are no processes. (The process server waits for the file system server to
register, to know which task it is, so the system does not start without that
module.) A module that is not an ELF file is the **ramdisk**, a ustar archive:
the file system server unpacks it (see *Files* below), so `/etc/motd` is an
ordinary file that init opens, and the programs in `/sbin` and `/bin` are
ordinary files too.

On x86_64 the boot loader speaks Multiboot v1, which passes any number of
modules. On arm64 the kernel is a Linux Image, booted as Linux is: the loader
(QEMU's `-kernel`) enters it at EL1 with the MMU off and the device tree's
address in `x0`, and passes one initrd, so the modules travel in it as a ustar
archive, in order (`build/aarch64/boot.tar`: mm, init, proc, vfs, initrd.tar). The boot
code turns on the MMU with the kernel in `TTBR1_EL1` and jumps there; the
device tree says where the memory, the CPUs, the GIC, the UART and the initrd
are.

The other servers are not critical to booting, so they come from the file
system: the process server starts the **system servers** listed in
`/etc/servers`, one path per line. Today that is the console server,
`/sbin/console`, which becomes pid 3. Like a boot module, a system server has
no parent and leads its own session and process group. init waits for the
console while it starts: a terminal `read` or `write` waits for the console
service to register.

The process server keeps the system servers running, like MINIX's
reincarnation server: when one dies (of a signal, a fault or a non-zero exit
status), it starts the program again, as a new process, and logs
`[proc] restarting /sbin/console`. One that exits with status 0 has finished.
A server that keeps dying soon after it starts (6 times in a row, each within
10 seconds of its start, on the kernel's monotonic clock) is given up rather
than restarted forever. What the kernel does for the clients of a server that
dies makes this work: their pending calls fail with `-EPIPE`, its service
registration goes, and their next terminal `read` or `write` waits for the new
one to register. A restarted server starts with nothing of the old one's
state: the console server has lost the line being typed and the terminal's
foreground process group, which the shell gives it again before every prompt
(as POSIX shells take the terminal back), and a shell whose `read` failed
with `-EPIPE` just prompts again.

Before it starts any task, the boot CPU starts the others (see *CPUs and
threads*) and logs how many run: `[kernel] 4 CPUs online`.

Boot modules and system servers are *privileged*: they may use `device_grant`,
`irq_bind`, `svc_register`, `serial_write` and `power_off`. Nothing else is:
neither copies made with `task_fork` (forked children) nor programs started
with `execve`.

If the memory server ends, the kernel panics: nobody else knows where any page
of memory is.

When init exits, the process server powers the machine off.

## CPUs and threads

**CPUs.** The boot CPU finds the others in the firmware's ACPI tables (the
MADT's enabled local APICs, up to 16 CPUs) and starts them one at a time with
the INIT / start-up IPI sequence: each wakes in 16-bit real mode in a
*trampoline* that the boot CPU copied below 1 MiB, switches to long mode with
the boot page tables, and enters Rust on a stack of its own. Every CPU has its
own GDT entry and TSS (its kernel stack for interrupts, its I/O bitmap), its
own `syscall` stack, and a small *per-CPU block* that its GS base points to in
the kernel: every entry from user mode does `swapgs`, every return does it
again. A CPU that takes too long to start is given up for good (it halts if it
comes late), and no more are started.

Each CPU's local APIC runs a periodic timer, the scheduler's *tick* (10 ms,
calibrated against the PIT), and carries the *reschedule IPI*, with which one
CPU makes another look at the scheduler. The kernel uses the APIC in x2APIC mode
if the CPU has it: its registers are then MSRs, and an IPI is one write. That
counts in a virtual machine, where each access may be an exit to the hypervisor.
Otherwise the registers are memory-mapped (xAPIC mode), and an IPI takes three
accesses. The kernel logs which (`[kernel] local APIC in x2APIC mode`). Device
IRQs still come from the 8259 PICs, to the boot CPU only.

On arm64, the boot CPU starts the CPUs of the device tree's `/cpus` with PSCI
`CPU_ON`, one at a time as on x86_64; each turns on its MMU with the boot
tables and enters Rust on a stack of its own. Its per-CPU block is in
TPIDR_EL1, which user mode cannot touch, so nothing needs swapping on the way
in and out. The tick is each CPU's generic timer (its virtual timer), the
reschedule IPI is SGI 0 of the GICv3, and device IRQs (SPIs) are routed to the
boot CPU. An exception from user mode saves the registers, the FP/SIMD ones
included (the kernel's own code uses them), at the top of the thread's kernel
stack, where the stack pointer was left by the return to user mode. The serial line has one transmitter, the kernel's:
its log and the console server's output (`serial_write`) each go out in one
piece, however many CPUs write at once.

**Threads.** A task is an address space (with its file descriptors, mailbox,
services and privileges) and one or more threads. `clone` (with exactly
`CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD`: a thread,
not a process) starts another thread in the caller's task, which returns 0 on
the new stack; `exit` ends the calling thread, and when the last one ends,
the task ends as with `task_exit`. Thread and task ids share one range: a
task's id is the id of its first thread, and stays taken until the task is
gone. Ids are handed out round robin, so an id that was just freed is the last
to be reused. The runtime's `thread::spawn` and `join` are built on these
calls (see *Processes* for what they mean to POSIX).

**Scheduling.** Every thread is in one table; each CPU takes the next runnable
thread after the one it ran last (round robin). A thread runs until it blocks
or yields; after its quantum (two ticks) the tick preempts it on its way back
to user mode, if another thread waits. A thread that becomes runnable wakes
an idle CPU with an IPI, except when the thread that made it runnable is about
to give up its own CPU: a server's reply, the program after `execve`, a new
task or thread wake an idle CPU only if their maker is still running at the
next tick. A CPU with nothing to run halts in its own *idle
context* (its boot stack), until a reschedule IPI, or every tenth tick, makes
it look again. The last step on every way back to
user mode, at the end of a system call or of an interrupt that arrived in user
mode, is where a thread ends if its task has ended, waits while its task is
stopped, gives way when preempted, and enters an upcall.

**Hand-off.** A client that calls a server whose thread waits in `ipc_recv`
gives it the CPU directly, whoever else is ready, and a server that waits
again after its reply (`ipc_reply_recv`) gives it back to the client. So a
call needs no search for a thread, and its answer does not wait for the other
threads' turns. It is not unfair to them: the threads that hand a CPU to each
other share one quantum, after which the round robin goes on from where it
was. A thread blocks and gives up its CPU under one hold of the scheduler's
lock (`task::leave`), so no other CPU finds it blocked but still running.

The scheduler's state is behind one lock, which every CPU takes: so the
frequent paths (the tick, the return to user mode, an idle CPU waking up)
first look at per-CPU hints (atomics) and skip the lock when there is nothing
to do. What a CPU knows about the thread it runs (its id, its task, its address
space) is per-CPU data too, which only that CPU writes. The table keeps the
threads in each state as a bit set, so nobody scans it for the few that
matter, and IPIs go out only once the lock is released (an
IPI is a device access, which can be slow). The lock is a ticket lock, handed
out in order: a CPU that retakes it in a loop cannot starve the others.

**Ending tasks.** A task never vanishes from under a CPU. Ending one (a kill,
a fault, `task_exit`, or the exit of its last thread) makes it *dying*: its
threads that are on no CPU end at once; the others are marked, their CPUs
interrupted, and they end themselves at their next return to user mode or
when they block. Its calls fail and its services go at once, but its file
descriptors are freed, and its address space goes back to the memory server,
only once none of its threads is on a CPU any more (a CPU switches to another
address space before it lets go of a thread's context) and no other task is
copying to or from its memory (an IPC copy *pins* the task). `execve` ends the
other threads of the task the same way, and gives the old address space back
once they are gone.

## Memory

The kernel manages no memory: the **memory server** (`user/mm`) does, and the kernel keeps the
mechanisms that need the hardware, and the checks that keep memory isolated whatever the server
asks for.

**Frames.** At boot the kernel records every frame of RAM in its *frame table* (`frames.rs`), takes
the few it needs itself, one after another (the memory server's first address space, which it builds
from the first boot module), and hands all the others to the memory server. It has no frame
allocator: the memory server's is its own, a `FrameAllocator` (a bitmap that hands out the lowest
free frame, so far; another policy, such as a buddy allocator, is another implementation, without
touching the kernel), and it says what it has:
`[mm] serving memory: 31580 frames (123 MiB) free, bitmap allocator`. The frame table records what each frame is used for: the kernel's own, the memory
server's (free, or mapped into user space, with a count), or a page table. That is the isolation:
user space can only ever map the memory server's frames, never the kernel's nor a page table, and
the memory server can only fill frames that are free.

**Address spaces.** The memory server builds every address space but its own, from its frames: a
root frame names one (`vm_space_new`), and the kernel maps frames into it on the server's behalf
(`vm_map`), taking the page tables it needs from *spare* frames that the server passes along. It
unmaps pages (`vm_unmap`), changes their protection (`vm_protect`), lists what is mapped
(`vm_walk`), copies the memory of a range into another address space (`vm_copy`, for `fork`),
and takes an address space apart once no task uses it (`vm_space_destroy`), handing back the
frames that came free. Every kernel access to user memory goes through the page tables, under
the address space's lock, so a frame is never freed (and reused) while the kernel copies to or
from it. `ipc_read` and `ipc_write` copy straight from one task's frames to the other's, up to a
page at a time, under the locks of both address spaces. A task runs in the address space it is
started with (`task_spawn`, `task_exec`, `task_fork` take one); when nothing uses it any more,
the kernel tells the memory server (`KMSG_SPACE_FREE`), which takes it apart.

**TLB shootdown.** When pages are unmapped or lose permissions, every CPU that may have cached
their translations must forget them before the frames can be reused. On arm64 one instruction
reaches every CPU (`TLBI VMALLE1IS`); on x86_64 the kernel interrupts each CPU that uses the
address space (the reschedule IPI) and waits until it has invalidated its translations, or moved
to another address space. A CPU that has used the address space but does not now is not
interrupted: the address space is struck off its list, so it gets a fresh id when it is used there
again. The same happens before an address space is taken apart. A CPU that waits with interrupts disabled (for a lock, for another
CPU) does what it is asked meanwhile, so two CPUs that shoot down at once never wait for each
other forever.

**Layout.** User space is `[0x0000_0080_0000_0000, 0x0000_8000_0000_0000)` on every
architecture, and what goes where in it is the memory server's decision:

```
0x0000_0080_0000_0000  program image   (ELF segments: R-X / R-- / RW-), then the heap (brk, 1 GiB)
0x0000_0100_0000_0000  mmap() region   (lowest free first, an unmapped page after each)
0x0000_7FFF_FF7F_F000  stack           (RW-, NX, 8 MiB, gets memory as it grows down)
0x0000_7FFF_FFFF_F000  top of stack    (the arguments lie right below)
```

The memory server loads every program but itself: it reads the ELF file (which the
process server passes along, or a boot module), lays out the image, the heap, the stack and the arguments, and fills the
pages that hold bytes of the file, and the arguments'. `mmap` (private anonymous memory, also at
a fixed address), `munmap`, `mprotect` and `brk` are system calls with their Linux numbers, which
the kernel forwards to it as calls that the thread makes: their arguments travel with the
message. `fork` copies the pages of the parent that have memory into a new address space. A system
call per page would cost more than the page: the server fills and maps a segment's pages with one
`frame_write` and one `vm_map`, and copies neighbouring areas with one `vm_copy` for up to 64 frames.
The server is no POSIX process, and its own memory, which the kernel mapped when it started it,
never faults.

**Demand paging.** A mapping is only a promise: the server records an *area* (where, what it
allows, what it is), and a page gets memory when it is first touched. The bss, the heap, the
stack and every `mmap` work that way, so a program may map more than the machine has (1 GiB on a
machine with 128 MiB, say), and pays only for what it uses. A page fault of user mode (x86's
`#PF`, arm64's translation, access flag and permission faults) becomes a call that the faulting
thread makes to the memory server (`abi::mm::OP_FAULT`, with the address and whether it was a
write or a fetch): the server gives the page a zeroed frame if its area allows the access, and
the thread makes the access again; otherwise the kernel reports the fault, as before, and the
process dies of `SIGSEGV`. A fault also gives memory to the pages around it, up to the next ones
that have some (in the aligned window of 8 pages, within the area: *fault-around*), with one
`vm_map`, since memory is mostly touched in order and every fault is a round trip through the
kernel and the server: a program that fills a buffer faults once every 32 KiB, not every 4 KiB.
Which pages, when, and how many is the server's policy, like the allocator. The stack is an area
of 8 MiB that gets memory as it grows; beyond it nothing is mapped, so a runaway recursion ends
in `SIGSEGV`, not in other memory. A thread that waited for its fault to be resolved then looks
at what happened meanwhile (an upcall, a stop), as at the end of a system call.

The kernel itself never faults on user memory. A system call that reads or writes the caller's
memory first makes sure its pages are present (`task::user_buffer`), asking the memory server for
the ones that are not, as a fault would, before it takes any lock; so `read` into a buffer that
was never touched works, and a buffer that is not mapped (or not writable, for `read`) still
fails with `EFAULT`. An IPC call's buffer is made present when the client calls, so a server's
`ipc_read` and `ipc_write` never wait.

**Running out.** The last 256 frames go to system servers (boot modules and the servers the
process server starts) and to page tables only. A program that touches more memory than there
is gets its fault refused (`[mm] out of memory: ...`), and dies of `SIGSEGV`; the servers that
keep the system going, and the ones that take the dead program's memory back, still get theirs.

How the kernel's half gets there is the architecture's business. On x86_64, PML4 entry 0, the
identity map of the first 1 GiB (supervisor only), is shared by every address space, and user
space is entries 1 to 255. On arm64, user space has `TTBR0_EL1` to itself, one root table per
address space that starts empty, and the kernel lives in `TTBR1_EL1`: its image and a linear map
of physical memory (devices uncached) from `0xFFFF_0000_0000_0000` on.

**Address space ids.** A CPU tags the translations it caches with an id of their address space (a
PCID on x86_64, an ASID on arm64), so a switch to a server and back forgets neither side's. Each CPU
gives out its own ids and remembers its last 8 address spaces (`kernel/tlb.rs`); another one takes
an old one's id, whose translations are forgotten first. An x86_64 CPU without PCIDs forgets
everything at every switch, as before (`[kernel] address space ids: none` in the log).

User pages are mapped 4 KiB at a time, and `fork` is a copy of every page (no copy-on-write).
Memory is never writable and executable at once (W^X): the kernel refuses such mappings
(`-EACCES`) whatever the memory server asks, and the server refuses them in ELF files, `mmap`
and `mprotect` (on x86_64 with the NX bit, EFER.NXE on; on arm64 with UXN, and PXN keeps the
kernel from running user pages).

## Syscall ABI

The architecture's Linux convention: on x86_64 the `syscall` instruction, with the number in `rax`,
the arguments in `rdi rsi rdx r10 r8 r9` and the result in `rax`; on arm64 `svc #0`, with the number
in `x8`, the arguments in `x0` to `x5` and the result in `x0`. A negative result is an errno. File,
memory and thread calls use **the architecture's Linux numbers**, which differ: x86_64 has its own
table, arm64 the generic one, which lacks `open` and `dup2` (only `openat` and `dup3`). The runtime
makes the calls that both have; x86_64 keeps `open`, `dup2`, `mkdir`, `rmdir` and `unlink` for a
libc. The HaisuliOS-native calls (0x1000 and up) are the same everywhere. All numbers and constants
live in `abi/src/lib.rs`. There are no process calls: `fork`, `exit`, `wait4`, `getpid`, `kill`,
`sigaction` and the rest are requests to the process server (see *Processes*). The memory calls are
system calls, which the kernel forwards to the memory server (see *Memory*).

| x86_64 | arm64  | Call                              | Notes                                                   |
|--------|--------|-----------------------------------|---------------------------------------------------------|
| 0      | 63     | `read(fd,buf,len)`                | a file, or the terminal (one line per read)             |
| 1      | 64     | `write(fd,buf,len)`               | a file, or the terminal                                 |
| 2      |        | `open(path,flags,mode)`           | x86_64 only: `openat(AT_FDCWD, ...)`                    |
| 257    | 56     | `openat(dirfd,path,flags,mode)`   | `O_CREAT`/`EXCL`/`TRUNC`/`APPEND`/`DIRECTORY`; no modes; a relative path starts at `dirfd`, or at the root (`AT_FDCWD`: there is no current directory) |
| 8      | 62     | `lseek(fd,offset,whence)`         | also past the end (the gap reads as zeros), and to a directory entry's `d_off` |
| 258    | 34     | `mkdirat(dirfd,path,mode)`        | `mode` is ignored                                       |
| 263    | 35     | `unlinkat(dirfd,path,flags)`      | `AT_REMOVEDIR` for an empty directory                   |
| 83, 84, 87 |    | `mkdir`, `rmdir`, `unlink`        | x86_64 only: the same with `AT_FDCWD`                   |
| 3      | 57     | `close(fd)`                       |                                                         |
| 9      | 222    | `mmap(addr,len,prot,flags,fd,off)`| the memory server's; private anonymous memory only, also `MAP_FIXED`; never W+X |
| 10     | 226    | `mprotect(addr,len,prot)`         | the memory server's; never W+X                          |
| 11     | 215    | `munmap(addr,len)`                | the memory server's                                     |
| 12     | 214    | `brk(addr)`                       | the memory server's; the heap above the image            |
| 15     | 139    | `rt_sigreturn()`                  | from an upcall's restorer; restores the saved registers |
| 24     | 124    | `sched_yield()`                   | lets the other ready threads run                        |
| 32     | 23     | `dup(fd)`                         | lowest free descriptor; shares the open file description |
| 33     |        | `dup2(fd,newfd)`                  | x86_64 only                                             |
| 292    | 24     | `dup3(fd,newfd,flags)`            | `fd` and `newfd` differ; `flags` 0 (no `O_CLOEXEC` yet) |
| 72     | 25     | `fcntl(fd,cmd,arg)`               | `F_DUPFD` and `F_GETFD` only                            |
| 56     | 220    | `clone(flags,stack,...)`          | a thread in the caller's task (`clone::THREAD_FLAGS` only) |
| 60     | 93     | `exit(status)`                    | ends the calling thread (the last one ends the task)    |
| 186    | 178    | `gettid()`                        | the calling thread's id                                 |
| 204    | 123    | `sched_getaffinity(0,len,mask)`   | the online CPUs, one bit each                           |
| 217    | 61     | `getdents64(fd,buf,len)`          | Linux `struct linux_dirent64` records                   |
| 309    | 168    | `getcpu(&cpu,&node,_)`            | the CPU the caller runs on                              |
| 228    | 113    | `clock_gettime(clock,&timespec)`  | `CLOCK_MONOTONIC` only: the time since boot, in ticks (10 ms) |

| Nr     | Call                              | Notes                                                   |
|--------|-----------------------------------|---------------------------------------------------------|
| 0x1000 | `ipc_send(tid,a,b)`               | async; non-blocking; `-EAGAIN` if mailbox (8) is full   |
| 0x1001 | `ipc_recv(&[u64;14])`             | blocking; `[sender, a, b, task, flags, space, data...]` (see below) |
| 0x1002 | `ipc_call(tid,op,buf,len)`        | synchronous; blocks until the server replies            |
| 0x1003 | `ipc_reply(client,status)`        | completes a received call; client gets `status`         |
| 0x1004 | `ipc_read(client,off,dst,len)`    | copy from the client's call buffer (if the call allows) |
| 0x1005 | `ipc_write(client,off,src,len)`   | copy into the client's call buffer (if the call allows) |
| 0x1006 | `irq_bind(line)`                  | privileged; route an IRQ line to the caller             |
| 0x1007 | `irq_ack(line)`                   | unmask the line after servicing the device              |
| 0x1008 | `svc_register(id)`                | privileged; become a well-known service (1 = console, 2 = processes, 4 = files; 3 = memory is the kernel's) |
| 0x1009 | `svc_lookup(id)`                  | task id of a registered service                         |
| 0x100A | `debug_log(buf,len)`              | kernel debug log; never blocks (used for panics)        |
| 0x100D | `svc_wait(id)`                    | `svc_lookup`, but waits until the service registers     |
| 0x100E | `task_self()`                     | the caller's task id                                    |
| 0x1010 | `task_exit()`                     | ends the calling task; reported to the task manager     |
| 0x1011 | `task_fork(thread,space)`         | task manager; copies the task of a thread blocked in a call to it, with only that thread, into the memory server's copy of its memory |
| 0x1012 | `task_kill(tid)`                  | task manager; ends a task                               |
| 0x1013 | `task_stop(tid)`                  | task manager; stops scheduling a task                   |
| 0x1014 | `task_cont(tid)`                  | task manager; schedules a stopped task again            |
| 0x1015 | `task_upcall(tid,&[u64;6])`       | task manager; enter a handler on the way to user mode; returns the thread that takes it |
| 0x1016 | `task_info(tid,buf,len)`          | a `TaskInfo`: running, blocked or stopped; its name     |
| 0x1017 | `power_off()`                     | privileged                                              |
| 0x1018 | `task_exec(thread,image,flags)`   | task manager; the task of a thread blocked in a call to it runs the program that the memory server built (its other threads end) |
| 0x1019 | `task_spawn(image,flags)`         | task manager, memory server; the program that the memory server built, in a new task |
| 0x101A | `serial_write(buf,len)`           | privileged; raw bytes out of the serial line, in one piece (the console's output) |
| 0x101B | `device_info(id,buf,len)`         | a `DeviceInfo`: what the device is, where its registers are, its IRQ line |
| 0x101C | `device_grant(id)`                | privileged; the device's registers for a driver (see *Devices*) |
| 0x101E | `ipc_reply_recv(&[u64;14],client,status)` | `ipc_reply`, then `ipc_recv`                    |
| 0x1020 | `vm_space_new(root)`              | memory server; a new, empty address space, named by its root frame |
| 0x1021 | `vm_space_destroy(space,out,cap)` | memory server; takes an unused address space apart, lists the frames that came free |
| 0x1022 | `vm_map(space,addr,frames,n,prot,spares)` | memory server; maps its frames (zeroed, with `VM_ZERO`); page tables from `spares` |
| 0x1023 | `vm_unmap(space,addr,n,out)`      | memory server; unmaps pages, lists the frames that came free (after the TLB shootdown) |
| 0x1024 | `vm_protect(space,addr,n,prot)`   | memory server; changes the protection of mapped pages  |
| 0x1025 | `vm_walk(space,addr,end,out,cap)` | memory server; lists the mapped pages: `[address, frame + VM_* bits]` |
| 0x1026 | `vm_map_device(space,addr,id,spares)` | memory server; maps the registers of a device granted to the space's task |
| 0x1027 | `frame_write(frames,n,off,buf,len)` | memory server; fills free frames: its bytes, and zeros around them |
| 0x1029 | `mem_ranges(out,cap)`             | memory server; the free frames, as ranges (at boot: all of its memory) |
| 0x102A | `module_info(index,out)`          | privileged; a boot module's size and name               |
| 0x102B | `module_read(index,off,buf,len)`  | privileged; a boot module's contents                    |
| 0x102C | `task_space(tid)`                 | memory server; the address space a task runs in         |
| 0x102D | `vm_copy(from,to,addr,end,frames,n)` | memory server; copies the memory of a range into another address space, in frames (and page tables) from `frames` |

Task ids are the kernel's; pids are the process server's. IPC addresses
tasks, and any thread of a server may receive its calls; a call is made by a
thread, and the reply goes to that thread. The *task manager* is whichever task registered as service 2, the
process server: only it may use the task control calls (`task_fork` to
`task_upcall`), and the kernel reports to it the tasks that end by
themselves. The *memory manager* is the task the kernel started first, the
memory server, registered as service 3 by the kernel itself, for good: only it
may use the memory calls (`vm_space_new` to `task_space`), and the kernel
forwards it the memory system calls and hands it the address spaces that
nothing uses any more.

`ipc_recv` delivers, in order: for the memory manager the address spaces that
nothing uses any more (`[0, KMSG_SPACE_FREE, space, 0]`), for the file system
server the files that are closed (`[0, KMSG_FILES_CLOSED, handles, 0]`), IRQ
notifications `[0, KMSG_IRQ, line, 0]` (sender 0 is the kernel and cannot be
forged), for the task manager the reports of ended tasks (`[0, KMSG_TASK_EXIT, tid, 0]`
after `task_exit` or the end of its last thread, `[0, KMSG_TASK_FAULT, tid, 0]`
after a CPU exception), mailbox messages `[task, a, b, task]`, then the
oldest pending call `[client thread, op, len, client task]`. A server may keep a
call pending, without replying, for as long as it likes. The console server does
this for `read` until a full line has been typed, and the process server for
`pause` and `wait4`. If a server exits, its clients' calls fail with `-EPIPE`. The
message of a call that the kernel makes on a thread's behalf has the flag
`FORWARDED`: a system call for files, with the program's buffer, or one for
memory (or a page fault), which has no buffer and carries the arguments.

A message is 14 words (`abi::message`): the four above, the flags, for the
memory manager the address space of the caller's task, and 64 bytes of data.
For an explicit call, or a `write` or `openat`, the data is the start of the
client's buffer, which the kernel copies when the client calls. So a small
request, which is nearly every request to the servers, takes no `ipc_read`.
A server usually ends one request and waits for the next with
`ipc_reply_recv`, so such a request takes two system calls: the client's
`ipc_call` and the server's `ipc_reply_recv`. If a signal interrupts the wait
and its handler restarts the call, only the `ipc_recv` is made again: the
client has its reply, and may have made another call since.

While a call is pending, the server can only reach the rest of the client's
buffer through `ipc_read` / `ipc_write`, and the kernel limits even that to what the
call allows. An explicit `ipc_call` lets the server read and write the
buffer. For the terminal `write` and `read` calls it forwards, the kernel
lets the console server only *read* a `write()` buffer and only *write* a
`read()` buffer. Anything else fails with `-EACCES`, so not even a buggy or
malicious console server can modify memory that a writer only lent it, or
see what a reader's buffer held before.

## Processes

POSIX processes live in user space, in the **process server** (`user/proc`),
like the terminal lives in the console server. The kernel only provides the
mechanisms it needs: tasks, and the task control calls above. The process
server keeps the process table: pids (the lowest free one, not reused while it
names a process group or session), parents and children, process groups and
sessions, exit statuses and signal state. The user runtime (`user/rt`) turns
the POSIX calls into `ipc_call`s to it; the protocol, `abi::proc`, passes a
few `u64` words per request:

* `fork`: the server has the memory server copy the caller's memory into a
  new address space (`abi::mm::OP_FORK`), then the kernel copy the caller's
  task into it with only the calling thread (`task_fork`, whose copy returns
  0 from the pending call), and records the child, with its parent's process
  group, session and signal dispositions.
* `exit`, a signal's default action, a fault: the server ends the task, with
  all its threads (`task_kill`; a fault has ended it already) and the process
  becomes a **zombie**, which is only a record in the server with its POSIX
  wait status. The task's memory and kernel slot are freed as soon as no CPU
  uses them any more. The server
  logs the end, e.g. `[proc] pid 4 (init) exited (wait status 0xf)`, unless the
  wait status is 0 (the serial line is slow), reparents the orphans to init and completes the parent's `wait4`.
* `wait4` and `pause` are answered later: the server keeps the call pending,
  so it never blocks on a client. Several threads of a process may wait at
  once; each gets its own answer.
* `execve`: the server reads the program's file and has the memory server build
  its address space, then the kernel make the caller's task run it (`task_exec`; see
  *Programs*), which also ends the process's other threads, and resets the
  caught signals to their default action.
* `getpid`, `getppid`, `setpgid`, `getpgid`, `setsid`, `getsid`, `kill`, the
  terminal's `kill_pgrp` and the listing that `ps` shows are answered from
  the table.

A process is a task with all its threads. The kernel starts threads itself
(`clone`: a mechanism), and the server learns about them as they make
requests: with every call, `ipc_recv` tells it the calling thread, which
gets the reply, and its task, which names the process. So every thread gets
the same `getpid`, `exit` in any thread ends the whole process, and a
`wait4` or `pause` in one thread leaves the others running. Signal
dispositions, masks and pending signals belong to the process (POSIX gives
each thread its own mask; HaisuliOS does not yet). A caught signal goes to a
thread that waits in `pause` or `wait4` in the server, whose wait it ends, or
else to the thread that is about to get a reply from the server, or else to
one the kernel picks (`task_upcall`, see *Signals*). `ps` shows how many
threads each process has (`THR`).

When init exits, the process server powers the machine off. The process
server itself cannot be signalled (`kill` fails with `EPERM`).

## Programs

`execve(path, argv, envp)` runs a program from the file system: a static
ELF executable for the CPU. The runtime sends the process server an *argument
block* (`abi::exec`: the path, the arguments and the environment, at most
4 KiB). The server reads the program's file and passes both to the memory server
(`abi::mm::OP_LOAD`), which builds a new address space (the image, the heap, the
stack and the arguments); then the kernel's `task_exec` makes the task run
it, and only then gives the task's old one back, so a failed `execve` returns
to the caller: `ENOENT`, `EACCES` for a directory, `ENOEXEC` for a file that
is not a program, `E2BIG` for too many arguments. The program starts
with the System V initial stack, as on Linux: `argc`, `argv`, `envp` and an
empty auxiliary vector; the runtime hands them to `main` as `StartInfo::args()`
and `env()`.

The process keeps its pid, parent, process group, session, file descriptors
(so redirections carry over), signal mask and ignored signals. It loses its
signal handlers, and with them its upcall, and the kernel-side state of the
old program: I/O permissions, IRQs, services, messages, and privileges.
`task_spawn` is the same for a new task; it is how the process server starts
the system servers, and the memory server the boot modules, with the
`PRIVILEGED` flag, which only a privileged task may ask for and which
`execve` never passes.

The shell runs a command that is not built in as a program: the file it
names if it contains a `/`, or else the file of that name in `/bin` (there is
no `PATH` variable yet). If there is no such file, the shell says so itself
(status 127); otherwise a child runs it (status 126 if it cannot).

```
haisuli# /bin/echo hello world
hello world
haisuli# false
[proc] pid 4 (false) exited (wait status 0x100)
haisuli# echo $?
1
```

## Files

Files live in a user-space server, the **file system server** (`user/vfs`): a small RAM file
system, filled at boot from the boot ramdisk and writable from then on, like Linux's initramfs: up
to 64 files and directories, of up to 128 KiB each. Paths are normalised (`//`, `.` and `..`), and
there is no current directory, so a relative path starts at the root. Files can be created (in an
existing directory), written, appended to, truncated and removed, and directories made and removed;
there are no permissions, links or `rename` yet. A file that is removed while it is open loses its
name at once, and its contents when nobody has it open any more, as POSIX says.

File descriptors follow POSIX. They still belong to the kernel's tasks (see
[TODO.md](../TODO.md)): each task has 16, which refer to *open file descriptions* (a file, an
offset and an access mode), of which there are at most 64 in the whole system. `dup`, `dup2` and
`fork` (`task_fork`) make descriptors share a description, and so its offset, which is what makes
`cmd > f 2>&1` write the output and the errors one after the other. Every boot task starts with
descriptors 0, 1 and 2 on the terminal.

**Who has what.** The server has the descriptions: which file, which offset, which mode. The kernel
knows a description only by its *handle*, a number below 64, and counts who refers to it
(`kernel/files.rs`): descriptors, and system calls under way. It forwards `openat`, `read`, `write`,
`getdents64`, `lseek`, `mkdirat` and `unlinkat` to the server as IPC calls that the thread makes
(`abi::vfs`, marked `FORWARDED`; the server refuses any other call). Operation, handle and `O_*`
flags share the call's first word, so the call's buffer is exactly the program's, and `ipc_read` and
`ipc_write` copy straight between it and the pages of the file; a path or a write of up to 64 bytes
comes with the message. The server can only read the buffer of a `write`, and only write that of a
`read`. `close`, `dup` and `fcntl` never leave the kernel.

**No file stays open by accident.** The kernel picks the handle before it asks the server to open
a file, so there is never one that only the server knows of. A thread notes the handles that its
system call uses (`USING` in `kernel/task.rs`), and whoever ends the thread drops them: one that is
killed while it waits for the server never runs again. When nothing refers to a handle any more,
the server hears of it with its next message (`KMSG_FILES_CLOSED`, many handles at once), before
any call that could tell the difference; so closing a file wakes nobody.

**The server.** Paths, open files and access modes are in `main.rs` and `path.rs`; what stores the
files is behind the `FileSystem` trait, with one implementation so far, in RAM (`ramfs.rs`). Its
8 MiB are touched when the server starts, so that a full machine never fails a write to a file, let
alone ends the server. It unpacks the ramdisk itself, which it reads with `module_read`.

The server is not a POSIX process, so nothing can signal it. If it ends, the files are gone, and
the kernel panics. It depends on the memory server alone: the memory server must never use files,
and the file system server must never call the process server, which reads programs from it.

The shell's redirections are built on these: for a command that runs in the
shell itself, the descriptors it redirects are saved (as copies from
descriptor 10 up) and restored afterwards; a job applies its redirections in
the child.

```
haisuli# echo hello > greeting
haisuli# cat /nope greeting > both 2>&1
haisuli# cat < both
cat: /nope: no such file
hello
```

## Devices

The kernel drives no devices for user space. The machine (the kernel's platform) describes the
ones a driver may have, by well-known ids (`abi::device`; so far `CONSOLE`, the serial line):
what each one is (a 16550 or a PL011), where its registers are (I/O ports, or memory-mapped) and
which IRQ line it raises. `device_info` tells anyone; `device_grant` gives a privileged task the
registers, for as long as its program runs: I/O ports become usable (x86's per-task I/O bitmap,
loaded into the TSS whenever a thread of the task runs), and memory-mapped registers are mapped
into the task's address space, uncached (QEMU `virt`'s PL011): the kernel records the grant and
asks the memory server where (`abi::mm::OP_MAP_DEVICE`), and the server maps them there with
`vm_map_device`, which the kernel allows only for a device granted to that address space's task.
Such pages are not memory: the kernel never reads or writes them for the task, `fork` does not
copy them, and they have no frame to free. Only the devices the machine lists can be granted, and only their
registers. The runtime's `device` module turns a grant into register access that does not depend
on where the registers are, so a driver does not depend on the architecture.

## Console server

`user/console` asks the kernel for the machine's console device
(`device_info`), gets its registers (`device_grant`), picks its driver by
the kind of UART it is (a 16550, which the PC has at I/O ports
`0x3F8..0x3FF`, or a PL011, memory-mapped, on arm64), binds its IRQ line (4
on a PC) and registers as the console service. It is a canonical-mode terminal: input is
echoed and can be edited (Backspace, Ctrl-U kills the line, Ctrl-C abandons
it, cursor-key escape sequences are ignored) until Enter. A `read` then
returns that line. Ctrl-D on an empty line is end-of-file. Output turns `\n`
into `\r\n`, and goes out through the kernel's transmitter (`serial_write`):
the kernel's log shares the line, and on several CPUs the two would otherwise
cut into each other's lines. For the same reason the driver leaves the line's
settings (baud rate, 8N1) as the kernel made them: the kernel may be sending on
another CPU while the server starts. The protocol (`OP_WRITE`, `OP_READ`,
`OP_SET_FG_PGRP`) is in `abi/src/lib.rs`.

It is also the *job control terminal*: it remembers a foreground process
group (`OP_SET_FG_PGRP`, the `tcsetpgrp()` of HaisuliOS), and on Ctrl-C it
abandons the line being typed and has the process server send `SIGINT` to
that group (`kill_pgrp`). (Not `kill(-pgid)`: between jobs the foreground
group is the shell's, group 1, and `kill(-1)` is POSIX's broadcast to every
process.) The shell catches `SIGINT` with a signal handler, so its pending
`read` fails with `-EINTR` and it prompts again. The kernel withdraws an
interrupted call, so the server can no longer touch the reader's buffer; it
just finds the reader gone.

## Signals and job control

Signals are implemented by the process server; the kernel provides only the
mechanisms underneath. Every process has a process group and a session
(inherited by `fork`, changed with `setpgid` / `setsid`), a disposition for
every signal and a mask of blocked signals (both inherited by `fork`), and its
pending signals, all kept by the process server.

A signal's *default action* happens as soon as it is sent: the process server
terminates the target (`task_kill`; its wait status is the signal number),
stops it (`task_stop`) or continues it (`task_cont`). POSIX's rules for a stopped process hold: only
`SIGKILL` and `SIGCONT` act on it, anything else stays pending until it is
continued, and `SIGCONT` discards pending stop signals. Terminating a process
wakes its parent out of `wait4`, fails the calls it was serving with `-EPIPE`,
and reparents its children to init. A blocked signal waits until it is
unblocked, even one that is ignored when it is sent (as on Linux): the action
it meets when it is unblocked decides. Making a signal ignored discards it if
it is pending.

A *caught* signal runs a handler when a thread of its process next returns to
user mode. The process server asks the kernel for an **upcall**
(`task_upcall`), giving the handler, the restorer, the signal, the sender and
the signal mask to restore afterwards (and, with `upcall::THREAD`, the thread
to run it in), and blocks the signal (unless `SA_NODEFER`) and `sa_mask`
meanwhile. It asks before it replies to a request of the process, so that the
handler has run by the time the call returns, even when the reply reaches the
thread on another CPU at once (as POSIX requires of `sigprocmask` and of a
`kill` to oneself). The kernel enters an upcall on the thread's way back to
user mode, at the end of a system call or of an interrupt: a thread busy on
another CPU is interrupted for it. It pushes a frame on the user stack and
enters the handler with the signal number, a `siginfo_t` and a
`ucontext_t`. The frame has the architecture's Linux layout, so a libc ported later
finds things where it expects them. The handler returns to its
`SA_RESTORER`, which hands the saved mask back to the process server and
calls `rt_sigreturn` to restore the interrupted registers. The kernel treats
that context as untrusted: it keeps the user code and stack segments, only
takes the arithmetic flags from it, and a frame that cannot be read or
written, or that would resume at a kernel address, is a fault: the process
dies of `SIGSEGV`. The kernel holds one upcall per task at a time; further
caught signals wait in the process server until the handler returns.

A process asleep in `pause` or `wait4` (in the process server), or in
`ipc_recv` or a console `read` (in the kernel), is woken by a caught signal,
and the call fails with `-EINTR`, or is restarted after the handler with
`SA_RESTART` (except `pause`, as POSIX requires). Only the thread that runs
the handler is woken: `task_upcall` tells the process server which thread
the kernel gave the upcall to, and a `pause` or `wait4` of another thread
waits on. Console writes and other
IPC calls always complete. `SA_RESETHAND` makes a handler one-shot.

The pieces fit together like a Unix terminal session: init is a session
leader (`sid` = `pgid` = 1); every job it starts is a new process group in
that session; the shell hands the terminal to a foreground job with
`tcsetpgrp()` and takes it back afterwards; and the console server sends
Ctrl-C's `SIGINT` to whichever group holds the terminal. The shell catches
`SIGINT` (and ignores the other job control signals), so Ctrl-C interrupts
the job and not the shell; jobs reset those dispositions (and the traps) right
after `fork`. The shell blocks every signal from before the `fork` until the
child has done so, so a signal sent to a job that has only just started waits
for the job's own dispositions instead of meeting the shell's.
`trap` attaches commands to signals: the shell's one handler only records the
signal, and the commands run between commands, as in any POSIX shell.

```
haisuli# pause &          a job of its own, in process group 4
[1] 4
haisuli# kill -STOP 4     ps then shows it as T (stopped)
haisuli# kill -TERM 4     pending: a stopped process is not terminated yet
haisuli# kill -CONT 4     continued, and the pending SIGTERM arrives
haisuli# wait 4
haisuli# echo $?
143                       128 + SIGTERM, as POSIX requires
haisuli# trap 'echo caught USR1' USR1
haisuli# kill -USR1 $$    the shell's handler runs, then the trap command
caught USR1
```
