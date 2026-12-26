# Testing

How HaisuliOS is tested. The [README](../README.md) has the overview;
[ARCHITECTURE.md](ARCHITECTURE.md) describes what the tests exercise.

## Running the tests

```sh
make check                          # build, then run every test
make check TEST_ARGS="echo"         # only tests whose id contains "echo"
make check TEST_ARGS="-v -j 1"      # one at a time, print every transcript
make check TEST_EXPLICIT="process-server"  # only the explicit tests named process-server
make check TEST_EXPLICIT="smp"      # only the SMP and thread tests (see below)
make check TEST_EXPLICIT="mm"       # only the memory server tests (see below)
make check TEST_ARGS="--cpus 4"     # every machine gets 4 CPUs, unless its test asks otherwise
make check ARCH=aarch64             # the same tests on arm64 (QEMU's virt machine)
python3 test/run_tests.py --list    # list the test ids
```

The tests are the same on every architecture. What legitimately differs (QEMU's binary and
machine, QEMU's exit status on power-off, the console device's name, IRQ line and description)
is in one table, `haisuli.ARCHES`, which the runner picks with `--arch` (`make check` passes
`ARCH`); a test compares with that rather than accept anything.

*Explicit* tests, such as the tests of a feature that is still being written, never run by
default. A test file makes its tests explicit with `EXPLICIT = "name"` at module level. They
run only when `TEST_EXPLICIT` gives that exact name (a substring does not match, unlike
`TEST_ARGS`), and then only they run. `TEST_ARGS` can still narrow them down.

A machine has one CPU unless its test asks for more with the `@cpus(n)` decorator from
`haisuli` (QEMU's `-smp n`). `--cpus N` gives every other machine `N` CPUs, e.g. to run the
whole suite on several CPUs: `make check TEST_ARGS="--cpus 4"` passes too.

`@arch_args(x86_64=(...))` gives a test's machine more QEMU arguments on one architecture, such as
the `-cpu` that has x2APIC mode: QEMU's default x86_64 CPU does not, a KVM host's usually does.

Address space ids are tested only with KVM: QEMU's emulated x86_64 CPUs have no PCIDs, and its
emulated arm64 CPUs forget cached translations at every switch, whatever the kernel asks for. So
a change to `kernel/tlb.rs` needs the default and explicit suites on a KVM host too, with
`-accel kvm -cpu host` (a wrapper script for `--qemu`).

A test that asks for `n` CPUs may keep them all busy, so it also holds `n` of the host's CPUs
while it runs (`--cpu-budget`, by default the host's number): the runner never starts more
emulated CPUs that spin than the host has, which would make every test slow and its timeouts
wrong. Machines that get their CPUs from `--cpus` mostly idle, and count as one.

## How the tests work

The tests drive the shell the way a user would. Each test boots its own
QEMU machine with the console on a pipe, types at the prompt, and checks what
appears on the screen. Tests run in parallel, and only the Python 3 standard
library is needed. After every test, the transcript is also checked for
kernel panics, CPU exceptions and user-space panics (a test that causes one on
purpose says so with `sh.allow(marker)`). On failure, the runner prints the
traceback and the full console transcript.

## The test program

What the shell cannot reach, the test program `/bin/probe_test` does: `probe_test CASE` runs one
case (`restart`, `eintr`, `fault`, `task-exit`, `two-signals`, `pause-race`, `blocked-ignored`,
`files`, `devices`, `clock`, `ipc-copy`, `ipc-message`, `ipc-reply-recv`, `fair`, `spaces`, `log
N`, `exec`, `exec-loop N`), prints `ok` or `FAIL` for each check, and exits with status 0 only
if all passed. `test_probe.py` runs every case.

`/bin/smp_test` does the same for multiple CPUs and threads (`test_smp.py`): `smp_test CASE [N]`,
where `N` is the machine's number of CPUs, runs one case (`spin`, `threads`, `parallel N`,
`thread-loop N`, `syscalls N`, `exit N`, `kill N`, `fault N`, `exec N`, `fork`, `signals`, `ipc`). It
starts threads with the runtime's `thread::spawn`, on the kernel's `clone`.

`/bin/mm_test` does the same for the memory server (`test_mm.py`): `mm_test CASE [N]` runs one
case (`lazy`, `zero`, `munmap`, `reuse`, `mprotect`, `wx`, `fixed`, `stack`, `stack-overflow`,
`brk`, `fork`, `fork-map`, `fork-oom`, `fault-around`, `fork-loop N`, `syscall-buffers`, `oom`,
`exec`, `threads N`, `not-the-server`, `layout`). It makes the memory calls by their Linux
numbers and flags, as a libc would, and what is meant to fault does so in a child, whose end the
case checks.

`/bin/fs_test` does the same for files and descriptors (`test_fs.py`): `fs_test CASE [N]` runs one
case (`modes`, `offsets`, `buffers`, `limits`, `release`, `list`, `programs`, `append N`, `seek`,
`unlink`, `dirs`, `storage`, `paths`, `killed`, `server`). Most cases check what programs may rely
on, whoever implements it. `killed` and `server` are about the file system server (`test_vfs.py`):
what is left of processes that are killed in the middle of a call, and that it answers to the kernel
alone.

## The benchmark

`make bench` measures what IPC, and the calls built on it, cost: `test/bench_ipc.py` runs each case
of `/bin/ipc_bench` on a machine of its own and prints a table. By default (`--mode icount`) the unit
is *instructions* per operation, with QEMU's clock advancing 1 ns per instruction: the same in every
run, so it shows small changes, but blind to what TLB misses, cache misses and entering the kernel
cost on real hardware. `--mode kvm` measures that (with access to `/dev/kvm`), and `--mode tcg`
gives rough times, also on several CPUs.

```sh
make bench                                     # measure, and compare with the baseline
make bench BENCH_ARGS="--update-baseline"      # measure, and make that the baseline
make bench BENCH_ARGS="--save before.json"     # measure, and keep the results
make bench BENCH_ARGS="--compare before.json"  # measure again, and show the change
make bench BENCH_ARGS="--mode tcg --cpus 4 fork"  # only the cases that contain "fork"
```

`read N` less `call N` is the cost of copying `N` bytes to the server: the most that sharing the
memory instead could save.

`test_ipc_bench.py` runs the same cases as ordinary tests of `make check`, and fails if one costs
over 10% more instructions than `test/ipc_baseline.json` says. A change that makes IPC cheaper, or
dearer for a good reason, updates the baseline on both architectures (`make ARCH=aarch64 bench ...`
too), so that the file's history shows the progress. A new compiler version may need that as well.

## The test files

```
test/run_tests.py         runner: discovery, parallel execution, reporting
test/haisuli.py           harness: Machine (boot, send, expect, run, run_raw)
test/bench_ipc.py         the IPC benchmark's runner (see above)
test/test_ipc_bench.py    what IPC costs, against test/ipc_baseline.json
test/test_boot.py         boot messages, /etc/motd shown before the first prompt
test/test_commands.py     help, echo, ls, cat, unknown commands, odd input
test/test_line_editing.py echo, Backspace, Ctrl-U/C, escape sequences, long lines
test/test_exit.py         exit and Ctrl-D power the machine off
test/test_exec.py         programs from the file system: execve, /bin, /sbin/console
test/test_probe.py        /bin/probe_test: SA_RESTART, faults, task_exit, back-to-back signals,
                          the queued-pause race, blocked signals that are ignored when sent,
                          openat/dup3 (and x86_64's open/dup2), device descriptions and
                          grants, the monotonic clock, what execve keeps, 1000 execs in a row
test/test_fs.py           /bin/fs_test: open's flags, shared offsets, bad buffers, limits, files of
                          processes that end, directories in pieces, appends at the same time,
                          lseek, files removed while they are open, mkdir and rmdir
test/test_vfs.py          the file system server: its start, writes of every size, processes killed
                          in the middle of a call, calls that are not the kernel's
test/test_process.py      signals, process groups/sessions, waitpid semantics; jobs signalled
                          the moment they start
test/test_process_server.py  explicit ("process-server"): process management lives in the
                          process server (pids, exit statuses, zombies), not the kernel
test/test_servers.py      the process server restarts a system server that dies (the console
                          server: killed, killed under the shell's read), and gives up one that
                          keeps dying
test/test_shell_redirection.py  >, >>, <, 2> and 2>&1
test/test_smp.py          explicit ("smp"): written before SMP and threads existed. The CPUs are
                          started and counted (boot log, nproc); jobs that keep CPUs busy leave
                          the shell one; threads run at once on different CPUs and end with
                          their process (exit, kill, fault, execve); fork copies one thread;
                          a signal ends the pause of the thread that waits
test/test_mm.py           explicit ("mm"): written before the memory server existed. The kernel
                          starts only the memory server, which manages the memory and starts init
                          and the process server; demand paging, munmap, mprotect (W^X), MAP_FIXED,
                          brk, a stack that grows, fork, execve, running out of memory, system
                          calls on untouched buffers, faults from several threads at once
```

## Portability

`make portcheck` checks what keeps the system portable to a second architecture (see
[TODO.md](../TODO.md)), without running anything: every user crate builds for
`aarch64-unknown-none` (without warnings), user space has no assembly outside
`user/rt/src/arch/`, and the kernel's generic files use the hardware layer through its contracts
only. `AARCH64_TOOLCHAIN=+<toolchain>` picks the toolchain for the arm64 build.

## Writing a test

A test is a function `test_*(sh)` in a `test/test_*.py` file. It receives a
machine waiting at its first prompt: `sh.run("echo hi")` types a command and
returns its output (`"hi\n"`), `sh.run_raw(keys)` also returns the echoed
line, and `sh.send()` / `sh.expect()` give full control. A test that needs several CPUs says so
with `@cpus(n)` (`from haisuli import cpus`).
