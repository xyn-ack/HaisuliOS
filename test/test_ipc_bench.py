# SPDX-License-Identifier: MIT
"""IPC benchmark tests: IPC, and the calls built on it, do not get more expensive.

Each case of the benchmark `/bin/ipc_bench` (see `bench_ipc.py`) runs on a machine whose clock
counts instructions, so its cost is a number that does not depend on the host or its load. It may
exceed what `ipc_baseline.json` says by `TOLERANCE` at most: that leaves room for another compiler
version, and small changes to code on the way.

A change that makes a case cheaper, or more expensive for a good reason, updates the baseline
(for each architecture), so that the file's history shows the progress:

    make bench BENCH_ARGS=--update-baseline
"""
from bench_ipc import CASES, measure, read_baseline
from haisuli import Config, icount

TOLERANCE = 0.10


def check(sh, *names):
    """Measures the cases with these names (`call` is every `call N`)."""
    baseline = read_baseline()[Config.arch.name]
    slower = []
    for case in CASES:
        if case.split()[0] not in names:
            continue
        cost, limit = measure(sh, case, quick=True), baseline[case] * (1 + TOLERANCE)
        if cost > limit:
            slower.append(f"{case}: {cost:.0f} instructions, {baseline[case]} in the baseline "
                          f"({100 * (cost / baseline[case] - 1):+.1f}%)")
    assert not slower, "more expensive than before:\n" + "\n".join(slower)


@icount
def test_the_cost_of_a_call(sh):
    check(sh, "syscall", "call")


@icount
def test_the_cost_of_reading_a_clients_buffer(sh):
    check(sh, "read")


@icount
def test_the_cost_of_writing_a_clients_buffer(sh):
    check(sh, "write")


@icount
def test_the_cost_of_requests_to_the_process_server(sh):
    check(sh, "getpid", "sigprocmask")


@icount
def test_the_cost_of_requests_to_the_memory_server(sh):
    check(sh, "page", "fault")


@icount
def test_the_cost_of_opening_and_reading_files(sh):
    check(sh, "open", "file-read")


@icount
def test_the_cost_of_writing_files(sh):
    check(sh, "file-write")


@icount
def test_the_cost_of_fork_and_exec(sh):
    check(sh, "fork", "exec")
