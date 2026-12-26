# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

HaisuliOS is a small microkernel in stable Rust (`no_std`, no external crates) for x86_64 (PC) and arm64 (QEMU `virt`), with POSIX-flavoured syscalls. Policy lives in user-space servers; the kernel keeps only mechanisms.

## Commands

```sh
make                                   # build kernel + user programs + ramdisk into build/ (build/aarch64/ for arm64)
make run CPUS=4                        # boot in QEMU, console on the terminal (Ctrl-A X quits)
make debug                             # same, halted with a gdb stub on :1234 and interrupt logging
make check                             # build, then run the default tests
make check TEST_ARGS="test_exec::"     # only tests whose id (file::function) contains the string
make check TEST_ARGS="-v -j 1 echo"    # one at a time, with transcripts
make check TEST_ARGS="--cpus 4"        # default tests on 4-CPU machines
make check TEST_EXPLICIT="mm smp process-server"   # the explicit suites
python3 test/run_tests.py --list       # all test ids
make bench                             # IPC benchmark: instructions per operation, against test/ipc_baseline.json
make bench BENCH_ARGS=--update-baseline   # after an intended change in IPC cost (both architectures)
make portcheck                         # portability rules (see below)
make rustfmt / make rustfmtcheck
cargo clippy --release --workspace --target x86_64-unknown-none
```

- `make`, `run`, `debug`, `check` and `bench` take `ARCH=aarch64`.
- **`make check` alone does not run everything.** Test files with `EXPLICIT = "name"` (`test_mm.py`, `test_smp.py`, `test_process_server.py`) run only through `TEST_EXPLICIT`, and then only they run. A kernel, memory or process change should pass the default and explicit suites on both architectures, the default suite with `--cpus 4`, and `portcheck`.
- Always pass `--target` when calling cargo directly. The README mentions a `.cargo/config.toml` that sets a default target, but it is not in the repository; without `--target`, cargo builds for the host and fails to link.
- QEMU exits with status 1 on a normal x86_64 power-off.

## Architecture

`docs/ARCHITECTURE.md` is the detailed reference (file-by-file map, boot, memory, syscall tables, signals); `docs/TESTING.md` covers the tests and `TODO.md` the roadmap.

### Who does what

- **Kernel** (`kernel/`): tasks and threads, one SMP scheduler, IPC, page tables, the frame ownership table, IRQ forwarding, device grants, and file descriptors. It knows *tasks*, not POSIX processes, and does not allocate memory after boot.
- **Memory server** (`user/mm`, the kernel's *memory manager*): frame allocator, address-space layout, demand paging, ELF loading, `mmap`/`munmap`/`mprotect`/`brk`, memory copies for `fork`. The kernel panics if it ends.
- **Process server** (`user/proc`, the *task manager*, service `PROC`): pids, `fork`/`execve`/`wait4`, zombies, process groups, signals. Starts and restarts the servers listed in `/etc/servers`.
- **File system server** (`user/vfs`, service `VFS`): every file, in RAM, unpacked from the ramdisk; paths, open files and offsets. Not a POSIX process; the kernel panics if it ends.
- **Console server** (`user/console`): UART driver, line discipline, Ctrl-C to the foreground process group.
- **init** (`user/init`): pid 1 and the job-control shell. When it exits, the machine powers off.

Boot order matters: the kernel starts `mm` (the first boot module) itself; `mm` starts `init`, `proc` and `vfs`; `proc` waits for `vfs` and starts `/sbin/console` from the ramdisk.

### How calls travel

- `abi/src/lib.rs` is the single source of syscall numbers, errno values, IPC protocols and device descriptions, shared by kernel and user space. Linux-equivalent calls use each architecture's own Linux numbers (`per_arch!`); native calls are 0x1000 and up.
- Process calls are *not* syscalls: `user/rt` turns `fork`, `exit`, `kill`, etc. into `ipc_call`s to the process server.
- Memory calls and user page faults *are* kernel entries, which the kernel forwards to the memory server as IPC calls made on the thread's behalf (the message carries the arguments, marked `FORWARDED`).
- `openat`, `read`, `write`, `getdents64`, `lseek`, `mkdirat` and `unlinkat` are forwarded to the file system server, terminal `read`/`write` to the console server. The kernel picks and counts the handles of open files (`kernel/files.rs`), and tells the server which are closed (`KMSG_FILES_CLOSED`).
- A message carries the first 64 bytes of the call's buffer (`Message::words`, `Message::bytes`); only longer requests need `ipc_read`. A server's loop makes its reply and receives the next message with `ipc_reply_recv` (`sys::ipc_next`).
- A server can defer a reply indefinitely (`wait4`, `pause`, console `read`), so servers never block on a client. `proc` calls `mm` and uses files, and so waits for `vfs`; `vfs` must never call `proc`, and `mm` must never call another server.
- `fork` and `execve` span three parties: `proc` asks `mm` for an address space, then uses the kernel's `task_fork` / `task_exec`.

A new syscall usually touches `abi`, `kernel/syscall.rs`, `user/rt/src/sys.rs` and the table in `docs/ARCHITECTURE.md`. A new `/bin` program needs the Makefile's `BIN` list; a new crate also needs the workspace `members` and the Makefile's `USER_CRATES`.

### Hardware layer

`kernel/arch/<cpu>/` (CPU) and `kernel/platform/<machine>/` (board) are selected at compile time and sit behind the traits in their `mod.rs` files (`UserRegs`, `PageTables`, `Processor`, `CpuInterrupts`, `IoPermissions`; `Machine`, `BootInfo`, `InterruptController`). Generic kernel files (`kernel/*.rs`) must use only those re-exports, and user-space assembly may live only in `user/rt/src/arch/`; `make portcheck` enforces both.

### Kernel invariants

- Kernel code runs with interrupts disabled. `sync::Lock` panics on re-entrant use, and the scheduler's table lock must be released before switching context or idling.
- The kernel never faults on user memory: a syscall makes the caller's buffers present first (`task::user_buffer`, which may ask `mm`) before taking any lock.
- User space can map only frames owned by `mm`; memory is never writable and executable at once; unmapping or reducing permissions completes only after TLB shootdown on every CPU.

## Conventions

- Style follows the Linux kernel's Rust guidelines. Every file starts with an SPDX MIT identifier; Rust files follow it with a `//!` header: module name, blank line, one-sentence summary.
- Comments and docs are Markdown sentences, capitalised and ending with a period. The first paragraph of a doc comment is one sentence. Use `# Panics` and `# Safety` sections where they apply.
- No magic numbers: hardware and format values are documented enums (combined with `bits(&[...])`) or constants, and assembly takes them as `const` operands.
- `unsafe` is allowed in the kernel only in `arch`, `platform` and `sync`; user programs deny or forbid it apart from marked exceptions, leaving it to `user/rt`. Every unsafe block needs a `// SAFETY:` comment.
- Use `#[expect]`, not `#[allow]`, for lint exceptions.
- Python tests: standard library only, PEP 8, 100 columns.
- Tests are `test_*(sh)` functions, each on its own QEMU machine at the first shell prompt (`sh.run`, `sh.send`/`sh.expect`, `@cpus(n)`). Any panic or CPU exception in the transcript fails the test unless allowed with `sh.allow(marker)`. What the shell cannot reach goes in a case of `/bin/probe_test`, `/bin/smp_test`, `/bin/mm_test` or `/bin/fs_test`. Architecture differences belong in `haisuli.ARCHES`.
- User-visible changes are recorded in `CHANGELOG.md`, with the README, `docs/` and `TODO.md` kept in step.
