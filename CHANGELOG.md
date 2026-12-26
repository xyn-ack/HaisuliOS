# Changelog

What changed in each version of HaisuliOS. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); the goals and the
roadmap are in [TODO.md](TODO.md).

## Unreleased

### Added

- `make bench`: a benchmark of IPC and the calls built on it (`/bin/ipc_bench`, run by
  `test/bench_ipc.py`), in instructions per operation, or in time. `make check` holds every case to
  `test/ipc_baseline.json`.
- `user/fs_test` (`/bin/fs_test`) and `test/test_fs.py`: what programs may rely on of files,
  directories and descriptors, as tests, before the file system moves out of the kernel; and
  `ipc_bench open`, `file-read N` and `file-write N`: what it costs.
- `user/vfs`: a file system server, a boot module after the process server. It unpacks the ramdisk
  into its own memory and has every file (`abi::vfs`). The kernel panics if it ends. `module_info`
  and `module_read` are now for any privileged task.
- `lseek`, `mkdirat` and `unlinkat` (also with `AT_REMOVEDIR`), and x86_64's `mkdir`, `rmdir` and
  `unlink`. A file that is removed while it is open stays until it is closed.
- `ipc_reply_recv`: `ipc_reply` and `ipc_recv` in one system call, which every server's loop uses.
- `vm_copy` (0x102D), for the memory server: copies the memory of a range of one address space into
  another.

### Changed

- Files are no longer the kernel's: it keeps the file descriptors, and forwards `openat`, `read`,
  `write` and `getdents64` to the file system server. Large transfers are cheaper, since they are
  copied a page at a time (reading 64 KiB: 6.2 us instead of 27 under KVM), and small ones dearer,
  since each is a call to a server (reading 8 bytes: 1.1 us instead of 0.3). 64 files can be open at
  once instead of 63.
- `ipc_recv` fills in 14 words instead of 4 (`abi::message`): also flags, the address space of the
  caller's task (for the memory server), and the first 64 bytes of the call's buffer or the
  arguments of a forwarded call. With `ipc_reply_recv`, a small request takes 2 system calls
  instead of 4: 6,800 instructions instead of 8,900 on x86_64, and 1.6 us instead of 2.1 under KVM.
- `ipc_read` and `ipc_write` copy straight from one task's frames to the other's, up to a page at a
  time, instead of through a 256-byte buffer in the kernel. A call whose server reads 64 KiB takes
  about 34,000 instructions instead of 161,000 on x86_64, one that reads 4 KiB 10,400 instead of
  18,100.
- A call hands the CPU straight to the server's waiting thread, and `ipc_reply_recv` hands it back;
  threads that do so share one quantum. The kernel no longer takes the scheduler's lock to learn
  what the CPU runs, nor on every return from a system call, and keeps the threads in each state as
  bit sets instead of searching the table. An empty call takes about 2,500 instructions instead of
  6,200 on x86_64, and 1.1 us instead of 1.4 under KVM.
- The memory server handles many pages per system call: `fork` copies neighbouring areas with
  `vm_copy`, `execve` fills and maps a segment with one `frame_write` (which takes a list of frames,
  and zeroes what it does not write) and one `vm_map`, and a page fault maps its window at once. The
  kernel reads page tables 32 entries at a time to walk or destroy an address space. On x86_64, a
  `fork` with its child's exit takes about 102,000 instructions instead of 217,000, with an
  `execve` 268,000 instead of 470,000, and a page fault 14,700 instead of 28,500.
- x86_64: the kernel uses the local APIC in x2APIC mode if the CPU has it, so that interrupting
  another CPU is one register write; in the older mode, it takes three accesses instead of four. It
  logs the mode at boot. In a virtual machine every access can be an exit to the hypervisor.
- A CPU keeps the translations of the last 8 address spaces it ran in, tagged with address space ids
  (PCIDs on x86_64, if the CPU has them; ASIDs on arm64), instead of forgetting them at every
  switch. Under KVM on x86_64, a call to a server and back takes 0.76 us instead of 1.09, and a page
  fault 3.5 instead of 3.9. The kernel logs at boot whether an x86_64 CPU has the ids.
- The process server reads the file of a program for `execve` and passes it to the memory server
  (`OP_LOAD`), which opens no files any more: a file system server will need it for its own memory.
- The process server logs the end of a process only if its wait status is not 0: a signal, a fault
  or an unsuccessful exit. The serial line made that line most of what a `fork` cost.

### Fixed

- x86_64: a console server that started (at boot, or again) while another CPU wrote to the kernel's
  log could make it lose a character. The driver set the baud rate again, and a byte sent meanwhile
  went into the divisor. It now leaves the line's settings to the kernel, as on arm64.

### Removed

- The kernel's RAM file system (`kernel/fs.rs`), and its 8 MiB of memory.
- `ipc_args` (0x101D): the message has what it reported.
- `frame_copy` (0x1028): `vm_copy` copies a range.

## 0.5.0

Memory management moves out of the kernel into a user-space **memory server** (`user/mm`). The
kernel has no frame allocator any more, lays out no address space and loads no program but one:
it starts the memory server first, hands it the machine's memory, and keeps the mechanisms (the
page tables, TLB shootdown between CPUs, and a record of every frame that keeps memory isolated
whatever the server asks). Every decision is the server's: its own frame allocator, behind a
trait so that another policy (a buddy allocator, say) needs no kernel change; where everything
goes in an address space; loading programs; and, new, demand paging, with `munmap`, `mprotect`,
`brk` and `MAP_FIXED`, and a stack that grows. The tests came first, as an explicit group
(`make check TEST_EXPLICIT="mm"`), and pass on x86_64 and arm64.

### Added

The memory server, `user/mm` (boot module `mm`, which must come first):

- It has every free frame of RAM (`mem_ranges` at boot: `[mm] serving memory: 29577 frames
  (115 MiB) free, bitmap allocator`). Its frame allocator is a `FrameAllocator`: a bitmap that
  hands out the lowest free frame, so far. The last 256 frames go to system servers and page
  tables only, so a program that takes all the memory it can gets its faults refused, not the
  servers.
- It builds every address space but its own, and decides its layout: the image, a heap above it
  (`brk`, up to 1 GiB), `mmap`s from `0x0000_0100_0000_0000` on (lowest free first, an unmapped
  page after each), and an 8 MiB stack below `0x0000_7FFF_FFFF_F000`.
- It loads every program: init and the process server from the boot modules (`[mm] started task
  2 (init): 71 KiB image`), every other from the file system for the process server
  (`abi::mm::OP_LOAD`: `execve`, and the system servers), with the ELF checks and the initial
  stack that the kernel used to have. It copies memory for `fork` (`OP_FORK`).
- Demand paging: a page gets memory when it is first touched: the bss, the heap, the stack and
  every `mmap`. The kernel forwards page faults of user mode (`OP_FAULT`); the server resolves
  them, or the process dies of `SIGSEGV`. A fault also gives memory to the pages around it
  (the aligned window of 8 pages: *fault-around*). A program may map more than the machine has.
- `mmap` (private anonymous memory, optionally `MAP_FIXED` or at a hinted address), `munmap`,
  `mprotect` and `brk`, with their Linux numbers; memory is never writable and executable at
  once (`EACCES`). The kernel forwards the system calls; `rt::sys` has `mmap`, `munmap`,
  `mprotect` and `brk`.
- It maps the registers of a device granted to a driver (`OP_MAP_DEVICE`), where it likes.

In the kernel:

- `kernel/frames.rs`, the frame table: what every frame of RAM is for (the kernel's, the memory
  server's free or mapped ones, with a count of mappings, or a page table). The kernel takes what
  it needs at boot (the file system's pool, the memory server's first address space) and hands
  the rest over (`[kernel] 29577 frames (115 MiB) for the memory server`).
- `kernel/memory.rs`, the memory server's system calls: `vm_space_new`, `vm_space_destroy`,
  `vm_map` (with the page tables it needs from *spare* frames that the server passes along),
  `vm_unmap`, `vm_protect`, `vm_walk`, `vm_map_device`, `frame_write`, `frame_copy`,
  `mem_ranges`, `module_info`, `module_read` and `task_space`, all checked against the frame
  table; at most `VM_BATCH` (512) pages a call.
- `kernel/tlb.rs`, TLB shootdown: when pages are unmapped or lose permissions, the CPUs that use
  the address space forget them before their frames can be reused (an IPI on x86_64, which
  every CPU that waits with interrupts disabled serves meanwhile; `TLBI VMALLE1IS` on arm64).
  The arch contract's `PageTables` says how.
- The kernel registers the memory server as `svc::MM`, its *memory manager*, for good; it hands
  it the address spaces that nothing uses any more (`KMSG_SPACE_FREE`), and forwards the memory
  system calls and page faults to it as calls that the thread makes. `ipc_args` gives a server
  the arguments of such a call.
- A page fault of user mode can be resolved: x86_64 has a page-fault stub that returns, and
  arm64's translation, access flag and permission faults go to the memory server too. A thread
  that waited for its fault looks at what happened meanwhile (an upcall, a stop) before it goes
  back.
- System calls fault in the pages of the buffers they are given before they touch them
  (`task::user_buffer`): the kernel itself never faults on user memory.
- `abi::ProgramImage` (what `task_spawn` and `task_exec` take), `abi::mm` (the memory server's
  protocol), `abi::USER_BASE`, `abi::ipc_args` and the `MAP_*`, `PROT_NONE` and `VM_*` values.
- `user/mm_test` (`/bin/mm_test`) and `test/test_mm.py` (explicit, `"mm"`): the memory server's
  tests, written before it.

### Changed

- Boot: the kernel starts only the first boot module, the memory server, as task 1; the memory
  server starts init and the process server (tasks 2 and 3). The process server gives boot
  processes pids in the order they started, so init is still pid 1 and the process server pid
  2; the memory server is no process. The boot modules are `mm`, `init`, `proc` and
  `initrd.tar` (the Makefile, the arm64 bundle and the test harness).
- `task_fork(thread, space)`, `task_exec(thread, image, flags)` and `task_spawn(image, flags)`
  take the address space that the memory server built; `task_spawn` is the memory server's too.
  A task's old address space goes back to the memory server rather than being freed.
- `mmap` takes Linux's arguments (`addr`, `len`, `prot`, `flags`, `fd`, `offset`); the runtime's
  `sys::mmap(addr, len, prot, flags)` adds `MAP_ANONYMOUS`.
- Every access of the kernel to a user page happens under its address space's lock (which
  unmapping takes too), without panics: a page that went meanwhile is `EFAULT`.
- The RAM file system has a pool of frames of its own (8 MiB, taken at boot), no longer the
  kernel's allocator.
- `device_grant` of memory-mapped registers records the grant and has the memory server map them.
- The process server calls the memory server (which never calls it) for `fork` and `execve`.
- The stack of a program is 8 MiB and gets memory as it grows (it was 32 KiB, all mapped).

### Fixed

- A thread's `pause` (or `wait4`) could end with `EINTR` although no handler had run in it: a
  signal that became an upcall while the `pause` was still queued at the process server, and
  that the kernel gave to another thread, ended it anyway. `task_upcall` now returns the thread
  that takes the upcall, and the process server ends only that thread's wait. (`smp_test
  signals` failed now and then, looking like a hang.)

### Removed

- `kernel/pmm.rs`, the frame allocator, and the kernel's loading of programs from the file
  system (`fs::read_file`, the exec buffers): the memory server loads them.
- `vmm::clone_user_space` (the memory server copies memory for `fork`) and the per-task `mmap`
  bump pointer.

## 0.4.0

HaisuliOS runs on a second CPU architecture: arm64, on QEMU's `virt` machine. `make ARCH=aarch64`
builds it, and `make check ARCH=aarch64` passes the same tests as on x86_64, on one CPU or
several. Getting there took three steps. The machine and the CPU's own devices went behind
contracts that the compiler checks, so generic kernel code no longer names the local APIC, the
IDT, the GDT, the SMP start-up, the entry stubs or any module of the PC. The ABI and user space
became portable: system call numbers per architecture, devices granted to drivers instead of
`ioperm`, and all of user space's assembly in the runtime's `arch/`. Then the arm64 bring-up
itself. On the way, the races that made tests fail now and then on several CPUs were found and
fixed, and the process server now restarts a system server that dies.

### Added

arm64:

- `kernel/arch/aarch64`: a Linux arm64 Image, entered at EL1 with the device tree; the kernel in
  `TTBR1_EL1` (its image and a linear map of physical memory) and user space in `TTBR0_EL1`, one
  root per address space, so a new one has nothing of the kernel to copy; exception vectors that
  save the general-purpose and FP/SIMD registers in the trap frame (the kernel's own code uses the
  SIMD registers); `UserRegs` for `x0` to `x30`, `SP_EL0` and `ELR_EL1` (a restart backs up 4
  bytes and puts `x0` back); the Linux arm64 signal frame, with the FP/SIMD state in its
  `fpsimd_context`; per-CPU data in `TPIDR_EL1`; the GICv3 CPU interface (system registers) and
  the generic timer for the tick and the reschedule IPI (SGI 0); PSCI `CPU_ON` for the other
  CPUs and `SYSTEM_OFF` to power off.
- `kernel/platform/qemu_virt`: the memory, the CPUs, the PSCI method, the PL011 and the GIC from
  the device tree; the PL011 for the log; the GICv3 distributor for the device lines and each
  CPU's redistributor; the boot modules as a ustar archive in the one initrd that the Linux boot
  protocol has.
- `make ARCH=x86_64|aarch64` for every target (outputs for arm64 in `build/aarch64/`), and the
  test runner's `--arch`; what the tests may expect of each architecture is in
  `haisuli.ARCHES`. [TODO.md](TODO.md) lists what the port leaves for later (entry at EL2, cache
  maintenance while the MMU is off, more than 1 GiB of RAM, address space ids).

The hardware layer's contracts (see [ARCHITECTURE.md](docs/ARCHITECTURE.md#source-layout)):

- The architecture's `Processor` trait (for `arch::Cpu`): `init_cpu(boot_cpu, wait)` sets up a
  CPU, `start_cpus` starts the others from the hardware ids the platform lists, `prepare_thread`
  is the one call that prepares a CPU for a thread (on x86_64 the TSS's kernel stack and I/O
  bitmap and the `syscall` stack), plus `wait_for_interrupt` and `halt`.
- The architecture's `CpuInterrupts` trait: the tick and its length, the reschedule IPI (which
  names CPUs by the kernel's index), end of interrupt. `arch::Interrupt`: the architecture's
  interrupt entry tells `irq::dispatch` where an interrupt came from (the tick, a reschedule, a
  platform line, or nothing), not an x86 vector.
- The architecture's `IoPermissions` trait (for `arch::IoPorts`): a task's I/O ports, opaque to
  generic code (the TSS's bitmap on x86_64, nothing on arm64); `PageTables::device_entry` and
  `is_device`.
- The platform's traits (for `platform::Board`): `Machine` (the early console, start-up delays,
  the CPUs the firmware lists, power-off, the devices that drivers may be given), `BootInfo` (the
  available memory, the boot loader's own data and the boot modules, without Multiboot's types)
  and `InterruptController` (lines, mask, unmask, acknowledge, and the controller's per-CPU part,
  such as the GIC's redistributor).
- `make portcheck`: every user crate builds for `aarch64-unknown-none` without warnings, no
  assembly outside `user/rt/src/arch/`, and no generic kernel file names the hardware layer's
  insides.

System calls and devices:

- Devices for drivers: `device_info` (0x101B) describes a device the machine has (what it is,
  where its registers are, its IRQ line; `abi::device`, so far `CONSOLE`), and `device_grant`
  (0x101C) gives a privileged task its registers: I/O ports (the PC's COM1) become usable, and
  memory-mapped registers (QEMU `virt`'s PL011) are mapped uncached into the driver, which
  `task_fork` does not copy and which are not freed as memory. The runtime's `device` module
  reads and writes granted registers, in the I/O port space or memory-mapped alike.
- The console server picks its UART driver by the device's kind, the 16550 or the PL011, and
  takes its IRQ line from the description.
- `openat` (257 on x86_64, 56 on arm64), `dup3` (292, 24) and `fcntl(F_GETFD)`: the calls that
  arm64 has instead of `open` and `dup2`, which the runtime now uses everywhere. A relative path
  of `openat` starts at a directory descriptor (or at the root for `AT_FDCWD`).
- `clock_gettime` (228 on x86_64, 113 on arm64), `CLOCK_MONOTONIC` only: the time since boot, in
  the scheduler's ticks; the runtime's `sys::monotonic_ns`.

Reliability:

- System servers are kept running, like MINIX's reincarnation server: when one dies (of a signal,
  a fault or a non-zero exit status), the process server starts its program again, as a new
  process; one that keeps dying soon after it starts (6 times in a row, each within 10 s) is
  given up. Killing the console server used to take the whole system down (the shell gave up,
  or the kernel found every task blocked and powered off); now the terminal comes back.

Tests:

- `test_servers.py`: a killed console server is restarted (also under the shell's `read`), Ctrl-C
  works after that, and one that keeps dying is given up.
- `probe_test blocked-ignored`, `files`, `devices` and `clock` (`test_probe.py`): a signal that
  is blocked when it is sent, whether or not it is ignored then and when it is unblocked;
  `openat` relative to a directory, `dup3`'s and `dup2`'s special cases, x86_64's `open` and
  `dup2`; the console's description, and that an ordinary program is granted no device; the
  monotonic clock.
- `test_a_job_signalled_as_soon_as_it_starts_gets_the_default_action` (`test_process.py`): types
  `kill` together with `pause &`, so that the signal arrives while the job still resets the
  shell's actions.

### Changed

- `abi::nr` has the architecture's Linux numbers, declared side by side for x86_64 and arm64;
  `open` and `dup2` are x86_64's only. `UC_SIGMASK` (now counted from the restorer's stack
  pointer) and `O_DIRECTORY` are per architecture too; the native calls are shared.
- `user/rt/src/arch/{x86_64,aarch64}.rs` hold all of user space's assembly: the system call,
  `_start` (which `entry!` expands to), the `clone` and thread-exit stubs, the signal restorer,
  and x86's port I/O. The console server has no unsafe code any more.
- `abi::uart` is `abi::uart16550`, without the PC's COM1 constants (the PC platform describes
  COM1 now); `abi::pl011` has the PL011's registers.
- Booting (`main.rs`) goes through the contracts only. The boot CPU sets itself up before the
  frame allocator and the 8259s rather than around them (interrupts are off throughout, so the
  order does not matter to the hardware). `arch::x86_64` and `platform::pc` are named only by
  the hardware layer: by the PC for its port I/O and vectors, and by x86_64's boot entry for the
  Multiboot handshake.
- A task's pending IRQ lines are a 64-bit set (the platform says how many lines there are; the
  compiler checks that they fit).
- The shell survives its console server dying: a `read` that fails with `EPIPE` prompts again,
  and the shell takes the terminal (`tcsetpgrp`) before every prompt, so that a restarted
  console server learns the foreground process group. `tcsetpgrp` waits for the console server,
  as terminal reads and writes do.
- A CPU exception's report is one log message, so that nothing cuts into it.
- User programs are linked with 4 KiB segment alignment (lld's default for arm64 is 64 KiB).
- `rust-toolchain.toml` asks for the `aarch64-unknown-none` target and `llvm-tools` (arm64's
  image is made with `llvm-objcopy`); where the stable release lacks the target, the Makefile
  builds arm64 with 1.98.0 (or `AARCH64_TOOLCHAIN=+<toolchain>`).
- The tests that checked x86 specifics check the architecture's (the banner, the console's device
  and IRQ, QEMU's exit status on power-off, a page fault's report).
- `/etc/motd` no longer says x86_64.

### Fixed

Races that made tests fail now and then when every machine had several CPUs (`make check
TEST_ARGS="--cpus 4"`):

- The kernel could lose the wake-up of a thread waiting for a service to register (`svc_wait`,
  and a terminal `read` or `write` before the console server is up): it looked the service up and
  went to sleep under two holds of the scheduler's lock, and a registration on another CPU in
  between left it asleep. At boot, init then never printed anything.
- `execve` could deadlock the kernel: `task_exec` rebuilt the calling thread's context while
  holding the scheduler's lock, and waited for the thread to be off its CPU, but that CPU could
  still be about to switch away from it, which takes the same lock. It happens when a CPU is held
  up between blocking in its call and switching away (on a busy host, an emulated CPU can be
  stopped for a long time; `probe_test exec-loop` hung about once in 35 runs then). It now waits
  without the lock.
- A signal sent to a job that had only just started could meet the shell's actions instead of
  the job's: the shell ignores `SIGTERM` and catches `SIGINT` and its trapped signals, and the
  job resets them only after `fork`. `kill -15` then did nothing (and `wait` waited forever), and
  a trapped signal ran the shell's handler in the job. The shell now blocks every signal from
  before the `fork` until the job has reset them.
- The process server discarded a signal that was ignored when it was sent even if it was
  blocked, so blocking it did not help either. A blocked signal now stays pending, and the action
  it meets when it is unblocked decides, as on Linux (POSIX leaves it open).
- `echo` (the shell's and `/bin/echo`) wrote every word, and the newline, separately: a log line
  from another CPU could land in the middle of its output. It now writes its line at once.
- `test_motd_appears_exactly_once` did not allow for a log line in the middle of the motd.

### Removed

- `ioperm` (173), `IO_PORTS` and `abi::uart::{COM1, PORTS, COM1_IRQ}`: devices are granted.
- Dead code: `kernel/process/` (`signal.rs`, `group.rs`), left over from 0.1, which no module
  included since `kernel/process.rs` went in 0.3.1; `user/init/src/jobs.rs`, `signals.rs` and
  `ustar.rs`, which the shell no longer included; `user/proctest/`, a test program outside the
  workspace that nothing built (`probe_test` replaced it).

## 0.3.1

In preparation for a second CPU architecture (ARM), the hardware layer is split along two axes:
`kernel/arch/` is the CPU architecture (one directory per architecture, `arch/x86_64` today,
selected at compile time) and `kernel/platform/` is the machine around it (`platform/pc`: the
boot loader's data, the 8259 PICs, the COM1 UART, the 8254 timer, the ACPI tables, power-off).
Each is used only through what its `mod.rs` re-exports: that list is the contract a new
architecture implements.

### Added

- The first compiler-checked piece of the architecture contract: the `UserRegs` trait, everything
  generic code may do with a thread's saved user registers (the system call's number and
  arguments, the return value, restarting the call, the stack pointer). No generic file names a
  register any more; the upcall frame's layout (Linux's signal frame) belongs to the
  architecture.
- The second piece, the `PageTables` trait: the page tables' shape, the format of their entries,
  and how an address space gets the kernel's half and becomes a CPU's (`arch/x86_64/paging.rs`).
  `vmm` walks them generically (one recursive walk for `task_fork`'s copy and for freeing),
  with the portable `Prot` (user, write, execute) instead of x86 page flags, and the
  `AddressSpace` type instead of a PML4 address in a `u64`. The ELF loader takes the machine type
  from the architecture (`ELF_MACHINE`).
- `phys::keep_out`: the platform records the boot loader's memory once, and `phys` refuses it
  from then on, instead of asking the platform on every check.
- [TODO.md](TODO.md) lists the steps that remain before arm64 (the interrupt controller and
  timers, booting, the ABI and user space, the build and the bring-up).

### Changed

- The GDT, IDT and TSS moved into `arch/x86_64` (the IDT now installs every gate itself); the
  8259, COM1, 8254, ACPI, Multiboot and power-off code into `platform/pc`. The local APIC's
  timer calibration and CPU start-up take the platform's `wait` function instead of using the
  PIT themselves.
- The `restart` and `eintr` cases of `probe_test` no longer guess when the parent waits: the
  parent announces the wait (a file), the child watches `ps` until the parent sleeps in it, and
  only then signals. They are exact on any number of CPUs now, and `eintr` joined the
  side-by-side SMP test. `pause-race`, which is about one CPU's order, always runs on one CPU
  (`@cpus(1)`), also under `--cpus`.

### Removed

- The dead files `kernel/process.rs` and `kernel/signal.rs`, left over from 0.1.

## 0.3.0

Multiple CPUs, threads and preemption. The kernel runs on every CPU of the machine, a task can
have any number of threads, and the scheduler preempts; the process server makes threads POSIX
(one pid, one exit, signals), and the runtime gives programs `thread::spawn` and `join`. The tests
came first (`test_smp.py`).

### Added

- SMP: the boot CPU starts the other CPUs listed in the ACPI MADT (up to 16) through a real-mode
  trampoline, and logs how many run (`[kernel] 4 CPUs online`). Every CPU has a per-CPU block
  (GS, `swapgs`), its own TSS and `syscall` stack, a local APIC timer and an idle context; CPUs
  wake each other with a reschedule IPI.
- Preemption: the APIC timer ticks every 10 ms; a thread that has run for its quantum (two ticks)
  while another waits gives way on its way back to user mode. Upcalls are entered on every way
  back to user mode, after interrupts too.
- Threads, with the Linux calls (and numbers) `clone` (56, `clone::THREAD_FLAGS` only), `exit`
  (60, of one thread), `gettid` (186), `sched_getaffinity` (204) and `getcpu` (309). A task ends
  when its last thread does, and all its threads end with it.
- `serial_write` (0x101A): the console server's output goes through the kernel's transmitter, so
  it never mixes with the kernel's log lines on several CPUs.
- The runtime: `thread::spawn`, `Thread::join`, `sys::gettid`, `getcpu`, `sched_getaffinity`,
  `nprocs`, `thread_exit`, `mmap` and `serial_write`.
- The process server handles threads: any thread may make requests; `fork` copies the calling
  thread only; `execve` ends the other threads; several threads may wait in `pause` or `wait4`;
  a caught signal goes to a waiting thread (whose wait it ends), and runs before the reply to a
  request of its process (POSIX's rule for `sigprocmask` and `kill` to oneself).
- `/bin/nproc`; `ps` shows the threads of every process (`THR`); `make run CPUS=4`.
- Tests: `test_smp.py`, explicit tests of multiple CPUs and threads (run with
  `make check TEST_EXPLICIT="smp"`), and the test program `/bin/smp_test` (`user/smp_test`).
- Test runner: the `@cpus(n)` decorator (`haisuli.cpus`) boots a test's machine with `n` CPUs;
  `--cpus N` (e.g. `make check TEST_ARGS="--cpus 4"`) sets the number for every other test; a test
  that asks for `n` CPUs holds `n` of the host's while it runs (`--cpu-budget`).

### Changed

- A task is an address space with one or more threads; thread and task ids share one range (a
  task's id is its first thread's), and are handed out round robin. `MAX_THREADS` is 64; still
  at most 16 tasks.
- `ipc_recv` fills in four words, `[sender, a, b, task]`: for a call, the calling thread (to reply
  to) and its task. `task_fork` and `task_exec` take the calling thread; `task_upcall` takes a
  thread with the new `upcall::THREAD` flag. `TaskInfo` and `ProcInfo` report thread counts.
- `Lock` is a ticket spinlock (it still panics on re-entrant use); the kernel log takes a lock per
  message. A dying task's memory and descriptors are freed once no CPU uses them any more.
- The console server sends its output with `serial_write` instead of its own port I/O (it still
  owns the UART's input).

### Fixed

- The frame allocator could give the same frame to two CPUs at once.
- The test harness left QEMU running when a machine never reached its first prompt.

## 0.2.0

POSIX process management moves out of the kernel into a user-space process
server, and programs load from the file system. The kernel now knows only
*tasks*: it provides mechanisms, and the process server builds processes,
signals and `execve` on top of them. The servers that booting does not need
come from the file system too.

### Added

- The **process server** (`user/proc`), a boot module (pid 2). It keeps the
  process table and implements, on top of the kernel's tasks: pids (separate
  from kernel task ids), parents and children, `fork`, `execve`, `exit` and
  `wait4`, zombies and wait statuses, `getpid` and `getppid`, process groups
  and sessions (`setpgid`, `getpgid`, `setsid`, `getsid`), `kill` and the
  terminal's `kill_pgrp`, signals (dispositions, masks, pending signals,
  default actions, stop and continue) and the listing behind `ps`. It logs the
  end of every process (`[proc] pid N (name) exited (wait status 0x...)`) and
  powers the machine off when init exits. Its protocol is `abi::proc`; the
  user runtime keeps the same API and turns the calls into requests to it.
- Kernel **task control** for the *task manager*, the task registered as
  service 2 (the process server): `task_fork`, `task_kill`, `task_stop`,
  `task_cont`, `task_upcall`, `task_exec` and `task_spawn`, with reports of
  tasks that end by themselves (`KMSG_TASK_EXIT`, `KMSG_TASK_FAULT`). Also
  `task_info`, `task_self`, `task_exit`, `svc_wait` and `power_off`.
- **Upcalls** (`task_upcall`): the kernel mechanism under signal handlers. The
  kernel enters a handler with a Linux `rt_sigframe` on the way back to user
  mode, ends an interruptible wait with `EINTR`, and can make the interrupted
  call again (`SA_RESTART`).
- **`execve`**: static ELF programs run from the file system, with `argv`
  and `envp` on the System V initial stack (`StartInfo::args()` and `env()`
  in the runtime). Argument blocks are `abi::exec`; new error numbers `E2BIG`
  and `ENOEXEC`.
- The shell runs a command that is not built in as a program: by its path,
  or by its name in `/bin` (status 127 if there is none, 126 if it cannot
  run). `help` lists this.
- Programs in `/bin`: `echo`, `true` and `false` (`user/coreutils`), and the
  test program `probe_test` (`user/probe_test`).
- `/etc/servers`: the system servers that the process server starts at boot,
  privileged. Today that is `/sbin/console`.
- Tests: `test_process_server.py` (explicit tests, run with
  `make check TEST_EXPLICIT="process-server"`), `test_exec.py` and
  `test_probe.py`, which runs `/bin/probe_test` for what the shell cannot
  reach (`SA_RESTART`, faults, `task_exit`, back-to-back signals, a race of
  `pause` in the process server, `execve` semantics, 1000 `execve`s in a row).
- Test runner: *explicit* tests (`EXPLICIT = "name"` in a test file), which
  run only with `--explicit name` / `TEST_EXPLICIT`; `Machine.allow()` for
  tests that cause a crash on purpose; `Machine.wait_exit()` waits for the
  last console output.
- `CHANGELOG.md`, `TODO.md`, `docs/ARCHITECTURE.md` and `docs/TESTING.md`, split out of
  the README, which keeps the overview.

### Changed

- The kernel's process table is a task table (`kernel/process.rs` became
  `kernel/task.rs`); of `kernel/signal.rs` only the frame of an upcall is
  left (`kernel/upcall.rs`); `kernel/program.rs` builds the address space of a
  program.
- Boot modules: init and the process server (`build/init,build/proc,build/initrd.tar`).
  The console server is no longer one: the process server starts it from
  `/sbin/console`, as pid 3, with no parent. Jobs get pids from 4 on.
- The ramdisk contains the programs of `/bin` and `/sbin` besides `rootfs/`,
  packed in sorted order.
- The kernel's boot log says `started task N` (was `started pid N`). Exits
  are logged by the process server, not the kernel; shutting down logs
  `[proc] init exited - shutting down` and `[kernel] powering off` (was
  `[kernel] init exited - shutting down`).
- A zombie no longer holds one of the kernel's 16 task slots: it is only a
  record in the process server, which keeps up to 64 processes.
- `kill -0` of a zombie succeeds, as POSIX says. The process server cannot be
  signalled (`EPERM`).
- Privileges: boot modules and the servers in `/etc/servers` are privileged;
  forked children and programs started with `execve` never are.
- Files may be up to 128 KiB (was 64 KiB).
- `ps` lists up to 64 processes (was 16).
- A user-space panic names the task: `[task N] panic: ...` (was `[pid N]`).
- The kernel's banner takes its version from `Cargo.toml`.

### Removed

- The kernel's system calls of POSIX process management, now requests to the
  process server: `rt_sigaction` (13), `rt_sigprocmask` (14), `pause` (34),
  `getpid` (39), `fork` (57), `exit` (60), `wait4` (61), `kill` (62),
  `setpgid` (109), `getppid` (110), `setsid` (112), `getpgid` (121),
  `getsid` (124), `proc_list` (0x100B) and `kill_pgrp` (0x100C). The kernel
  answers them with `ENOSYS`.
- The unused source files `kernel/process/group.rs` and
  `kernel/process/signal.rs`.

## 0.1.0

The first version: a microkernel with POSIX processes in the kernel.

- Kernel: Multiboot v1 boot with its own switch to 64-bit mode, a bitmap
  frame allocator, 4-level paging with a private address space per process
  and W^X, a cooperative round-robin scheduler, and an ELF loader for boot
  modules. Unsafe code is confined to `kernel/arch` and `kernel/sync.rs`.
- Processes in the kernel: `fork`, `exit`, `wait4`, `getpid`, `getppid`,
  process groups and sessions, and signals with POSIX job control (handlers
  with a Linux signal frame, masks, stop and continue, `SA_RESTART`).
- IPC: asynchronous notifications and synchronous calls whose servers copy
  data from and to the client's buffer, as far as the call allows; IRQ
  forwarding and I/O-port permissions for user-space drivers; well-known
  services.
- A RAM file system filled from the boot ramdisk, with POSIX file
  descriptors and open file descriptions.
- User space: the console server (COM1 driver, line discipline, job control
  terminal) and init, which shows `/etc/motd` and runs a job control shell
  with redirections and `trap`. Both are boot modules.
- Tests that boot QEMU and drive the shell (`make check`).
