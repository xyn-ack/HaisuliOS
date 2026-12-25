# SPDX-License-Identifier: MIT
"""Probe tests: process and signal mechanisms that the shell cannot reach.

The shell only catches signals without SA_RESTART, never faults, never ends a task behind the
process server's back and never runs into the scheduling races of the process server. The test
program /bin/probe_test (`user/probe_test`) does: `probe_test CASE` runs one case, prints `ok` or
`FAIL` for each of its checks and then `CASE: passed` or `CASE: failed`, and exits with status 0
only if every check passed. See `user/probe_test/src/main.rs` for what each case does.
"""
import re

from haisuli import PROMPT, Config, Timeout, cpus

# The kernel and the process server share the console, so their lines can appear anywhere.
LOG_LINE = re.compile(r"\[(?:kernel|proc)\] [^\n]*\n")


def run(sh, line, timeout=None):
    """Like `sh.run()`, but ignores log lines."""
    sh.send(line + "\r")
    chunk = LOG_LINE.sub("", sh.expect(PROMPT, timeout))[: -len(PROMPT)]
    return chunk.partition("\n")[2]


def probe(sh, *args, timeout=None):
    """Runs `probe_test ARGS...` and checks that the case passed; returns its output."""
    case = args[0]
    command = " ".join(("probe_test",) + args)
    try:
        out = run(sh, command, timeout)
    except Timeout:
        raise AssertionError(f"`{command}` did not finish: something sleeps forever")
    code = run(sh, "echo $?")
    assert "FAIL" not in out and f"{case}: passed\n" in out, f"`{command}` failed:\n{out}"
    assert code == "0\n", f"`{command}` exited with status {code!r}:\n{out}"
    return out


def test_sa_restart_makes_an_interrupted_wait_again(sh):
    probe(sh, "restart")


def test_without_sa_restart_an_interrupted_wait_fails_with_eintr(sh):
    probe(sh, "eintr")


def test_a_cpu_fault_kills_the_process_with_sigsegv(sh):
    sh.allow("[user] #")  # The kernel reports the fault of the child, which is the point.
    since = len(sh.transcript)
    probe(sh, "fault")
    faults = re.findall(r"\[user\] #\S+ \(page fault\)", sh.transcript[since:])
    assert len(faults) == 1, f"expected the child's page fault only: {sh.transcript[since:]!r}"


def test_a_task_that_ends_itself_is_reported_as_exited(sh):
    # `task_exit` bypasses the process server: the kernel tells it.
    probe(sh, "task-exit")


def test_two_caught_signals_both_run_their_handlers(sh):
    # The kernel holds one upcall per task: the second handler runs when the first returns.
    probe(sh, "two-signals")


@cpus(1)
def test_a_signal_for_a_queued_pause_ends_it(sh):
    # The process server turns the signal into an upcall before it receives the pause request; the
    # pause must not go to sleep then. The case relies on the order in which one CPU runs the
    # parent and the child (with more, the handler may run before the child even asks to pause, and
    # then the pause rightly sleeps: the race that POSIX's `sigsuspend` exists for), so it always
    # runs on one, whatever `--cpus` says. A tick can still cause that race there, rarely: the case
    # then tries another child.
    probe(sh, "pause-race")


def test_a_blocked_signal_waits_for_the_action_it_meets_when_unblocked(sh):
    # A signal that is ignored when it is sent, but blocked, stays pending: the action when it is
    # unblocked decides. A shell's job relies on that: it blocks every signal from before `fork`
    # until it has reset the shell's actions (the shell ignores SIGTERM), so that a signal sent to
    # it meanwhile is not lost. Making a pending signal ignored discards it, as POSIX requires.
    probe(sh, "blocked-ignored")


def test_files_openat_dup3_and_the_x86_only_calls(sh):
    # arm64 has only `openat` and `dup3`; the runtime uses them everywhere, and x86_64 keeps its
    # `open` and `dup2` for a libc.
    probe(sh, "files")


def test_devices_are_described_and_granted_to_privileged_programs_only(sh):
    out = probe(sh, "devices")
    # The PC's console: COM1, a 16550 (kind 1) in the I/O port space (space 1); QEMU virt's:
    # UART0, a PL011 (kind 2), memory-mapped (space 2).
    assert Config.arch.console_info + "\n" in out, out


def test_the_monotonic_clock_advances(sh):
    probe(sh, "clock")


def test_ipc_copies_exactly_the_bytes_asked_for(sh):
    # The kernel copies a page at a time, straight from the client's frames to the server's (or
    # back): the pages of the two buffers need not end together.
    probe(sh, "ipc-copy")


def test_a_message_carries_the_start_of_the_calls_buffer(sh):
    probe(sh, "ipc-message")


def test_an_interrupted_ipc_reply_recv_does_not_reply_twice(sh):
    # Its client may have called again meanwhile, and another thread may have received that call.
    probe(sh, "ipc-reply-recv")


@cpus(1)
def test_threads_that_call_each_other_share_the_cpu_with_others(sh):
    # A call hands the CPU straight to the server, and the reply hands it back.
    probe(sh, "fair")


@cpus(1)
def test_more_processes_than_address_space_ids_keep_their_memory_apart(sh):
    # A CPU keeps the translations of the last few address spaces it ran in: one kept too long
    # shows a process another one's memory. (QEMU's emulation keeps none: this can fail only with
    # KVM.)
    if Config.arch.name == "x86_64":
        assert re.search(r"\[kernel\] address space ids: (PCID|none)\n", sh.boot_output)
    probe(sh, "spaces")


def test_execve_keeps_and_resets_what_posix_says(sh):
    probe(sh, "exec")


def test_many_execve_in_a_row_leak_nothing(sh):
    # Every execve builds a new address space (about 35 page frames here) and frees the old one:
    # 1000 of them would use more than the 32000 free frames if the old ones leaked.
    probe(sh, "exec-loop", "1000", timeout=60)
