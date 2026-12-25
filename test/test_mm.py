# SPDX-License-Identifier: MIT
"""Memory server tests: memory management moves out of the kernel into a user-space server.

These tests were written before the memory server existed (test first). They are explicit tests:
`make check` skips them, and

    make check TEST_EXPLICIT="mm"

runs them (and only them).

The kernel used to manage memory itself: a frame allocator, every address space's layout, the
ELF loader, `mmap` (eager, with no `munmap`), and a copy of every page for `fork`. The policy moves
into a user-space *memory server*, and the kernel keeps the mechanisms: it isolates address
spaces, updates page tables on the server's behalf, keeps kernel memory out of user space's reach,
and forwards page faults and the memory calls to the server. What a user, or a program, can see:

* Boot: the kernel starts only the memory server, a boot module named `mm`, as task 1. It has no
  frame allocator of its own (no `[pmm]` line): it hands the machine's free memory to the memory
  server, which says how much it manages and with which allocator, and then starts the other boot
  modules, init and the process server. init is still pid 1 and the process server pid 2; the
  memory server is not a POSIX process (`ps` does not list it).
* Demand paging: `mmap` gives address space, and a page gets memory when it is first touched, as
  zeros. So a program may map more than the machine has.
* `munmap`, `mprotect` (never writable and executable at once), `MAP_FIXED` and `brk`, with their
  Linux numbers and flags; touching what is not mapped, or not allowed, is `SIGSEGV`.
* The stack grows as a program uses it, up to a limit.
* `fork` copies memory, `execve` replaces it, and the memory of a process that ends, or of
  unmapped pages, comes back; a process that touches more memory than there is dies, and the
  system goes on.
* System calls may pass buffers that were never touched: the kernel has them faulted in.

The test program `/bin/mm_test` (`user/mm_test`) does what the shell cannot: `mm_test CASE`
runs one case, prints `ok` or `FAIL` for each check and then `CASE: passed` or `CASE: failed`,
and exits with status 0 only if every check passed. See `user/mm_test/src/main.rs` for what each
case does.
"""
import re

from haisuli import PROMPT, Timeout, cpus

# Run by `make check TEST_EXPLICIT="mm"` only (see run_tests.py).
EXPLICIT = "mm"

# The kernel, the memory server and the process server log to the same serial line, so their lines
# can appear anywhere in the output.
LOG_LINE = re.compile(r"\[(?:kernel|mm|proc)\] [^\n]*\n")

# The kernel's report of a process's CPU exception: a line after an empty one, and indented
# details. A child that faults on purpose reports in the middle of its parent's output.
FAULT_REPORT = re.compile(r"\n?\[user\] #\S+ [^\n]*\n(?: {4}[^\n]*\n)*")


def run(sh, line, timeout=None):
    """Like `sh.run()`, but ignores log lines and fault reports."""
    sh.send(line + "\r")
    chunk = FAULT_REPORT.sub("", LOG_LINE.sub("", sh.expect(PROMPT, timeout)))[: -len(PROMPT)]
    return chunk.partition("\n")[2]


def mm_test(sh, *args, timeout=None, faults=False):
    """Runs `mm_test ARGS...` and checks that the case passed; returns its output.

    With `faults`, children that fault on purpose make the kernel report it.
    """
    if faults:
        sh.allow("[user] #")
    case = args[0]
    command = " ".join(("mm_test",) + args)
    try:
        out = run(sh, command, timeout)
    except Timeout:
        raise AssertionError(f"`{command}` did not finish")
    code = run(sh, "echo $?")
    assert "FAIL" not in out and f"{case}: passed\n" in out, f"`{command}` failed:\n{out}"
    assert code == "0\n", f"`{command}` exited with status {code!r}:\n{out}"
    return out


def ps(sh):
    """The `ps` listing as [(pid, name)]."""
    out = run(sh, "ps")
    lines = out.splitlines()
    assert lines and "PID" in lines[0], f"`ps` should print a header: {out!r}"
    return [(int(row[0]), row[-1]) for row in (line.split() for line in lines[1:]) if row]


# ---- boot -------------------------------------------------------------------------------------


def test_the_kernel_starts_only_the_memory_server(sh):
    out = sh.boot_output
    assert re.search(r"^\[kernel\] started task 1 \(mm\): \d+ KiB image$", out, re.M), out
    started = re.findall(r"^\[kernel\] started task \d+ \((\w+)\)", out, re.M)
    assert started == ["mm"], f"the kernel should start the memory server only: {started}"


def test_the_kernel_has_no_frame_allocator(sh):
    out = sh.boot_output
    assert "[pmm]" not in out, f"the kernel should not allocate frames itself:\n{out}"
    handed = re.search(r"^\[kernel\] (\d+) frames \((\d+) MiB\) for the memory server$", out, re.M)
    assert handed, f"the kernel should say how much memory it hands over:\n{out}"
    managed = re.search(
        r"^\[mm\] serving memory: (\d+) frames \((\d+) MiB\) free, (\w+) allocator$", out, re.M)
    assert managed, f"the memory server should say what it manages, and how:\n{out}"
    assert 0 < int(managed[1]) <= int(handed[1]), (handed[0], managed[0])


def test_the_memory_server_starts_init_and_the_process_server(sh):
    out = sh.boot_output
    for name in ("init", "proc"):
        assert re.search(rf"^\[mm\] started task \d+ \({name}\): \d+ KiB image$", out, re.M), out
    procs = dict(ps(sh))
    assert procs.get(1) == "init", f"init should be pid 1: {procs}"
    assert procs.get(2) == "proc", f"the process server should be pid 2: {procs}"


def test_the_memory_server_is_not_a_process(sh):
    names = [name for _, name in ps(sh)]
    assert "mm" not in names, f"`ps` should not list the memory server: {names}"


# ---- demand paging ----------------------------------------------------------------------------


def test_mapping_more_than_the_machine_has_gives_memory_on_first_touch(sh):
    mm_test(sh, "lazy")


def test_fresh_pages_read_as_zero(sh):
    mm_test(sh, "zero")


def test_a_fault_leaves_the_pages_around_it_alone(sh):
    mm_test(sh, "fault-around")


def test_munmap_removes_pages(sh):
    mm_test(sh, "munmap", faults=True)


def test_unmapped_memory_is_reused(sh):
    # 12 rounds of 16 MiB, on a machine with 128 MiB.
    mm_test(sh, "reuse", timeout=120)


# ---- protection -------------------------------------------------------------------------------


def test_mprotect_changes_what_pages_allow(sh):
    mm_test(sh, "mprotect", faults=True)


def test_memory_is_never_writable_and_executable(sh):
    mm_test(sh, "wx")


def test_map_fixed_replaces_a_mapping(sh):
    mm_test(sh, "fixed")


def test_programs_are_laid_out_write_xor_execute(sh):
    out = mm_test(sh, "layout", faults=True)
    assert out.count("SIGSEGV") == 5, out


def test_only_the_memory_server_builds_address_spaces(sh):
    mm_test(sh, "not-the-server")


# ---- the stack and the break ------------------------------------------------------------------


def test_the_stack_grows_on_demand(sh):
    mm_test(sh, "stack")


def test_a_runaway_recursion_ends_in_sigsegv(sh):
    mm_test(sh, "stack-overflow", faults=True, timeout=60)
    assert run(sh, "echo still here") == "still here\n"


def test_brk_moves_the_program_break(sh):
    mm_test(sh, "brk", faults=True)


# ---- processes --------------------------------------------------------------------------------


def test_fork_copies_memory(sh):
    mm_test(sh, "fork")


def test_fork_copies_a_large_mapping_with_holes(sh):
    mm_test(sh, "fork-map", faults=True)


def test_fork_without_enough_memory_fails_and_leaks_nothing(sh):
    mm_test(sh, "fork-oom", timeout=120)
    assert run(sh, "echo still here") == "still here\n"


def test_the_memory_of_ended_processes_comes_back(sh):
    # 200 children of 1 MiB each, on a machine with 128 MiB.
    mm_test(sh, "fork-loop", "200", timeout=120)


def test_execve_drops_the_old_mappings(sh):
    mm_test(sh, "exec")


def test_running_out_of_memory_kills_the_process_not_the_system(sh):
    mm_test(sh, "oom", faults=True, timeout=120)
    assert run(sh, "echo still here") == "still here\n"


def test_system_calls_may_pass_untouched_buffers(sh):
    mm_test(sh, "syscall-buffers")


# ---- several CPUs -----------------------------------------------------------------------------


@cpus(4)
def test_threads_fault_in_memory_at_once(sh):
    mm_test(sh, "threads", "4")


@cpus(4)
def test_several_processes_page_at_once(sh):
    # Programs that map, fill and unmap memory, side by side. Each job writes to a file of its
    # own: on the terminal, the output of jobs would mix with that of the shell's commands.
    commands = ["mm_test reuse", "mm_test fork-loop 20", "mm_test threads 2", "mm_test zero"]
    jobs = []
    for i, command in enumerate(commands):
        out = run(sh, f"{command} > /job{i}.out 2>&1 &")
        m = re.search(r"^\[\d+\] (\d+)$", out, re.M)
        assert m, f"`{command} &` should print the job number and pid: {out!r}"
        jobs.append((command, f"/job{i}.out", m[1]))
    for command, out, pid in jobs:
        assert run(sh, f"wait {pid}", 120) == "", "`wait` prints nothing"
        code = run(sh, "echo $?")
        assert code == "0\n", f"`{command}` exited with status {code!r}:\n{run(sh, f'cat {out}')}"
