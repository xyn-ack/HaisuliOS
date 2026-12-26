# SPDX-License-Identifier: MIT
"""File system server tests: `user/vfs`, which has the files that programs use.

What programs may rely on of files is in `test_fs.py`, whoever serves them. Here is what matters
because it is a server: how it starts, that it answers to the kernel alone, and that nothing it
keeps for a process is left behind, or lost, whatever happens to the process.
"""
import re

from haisuli import cpus
from test_fs import fs_test


def test_the_memory_server_starts_it_with_the_ramdisks_files(sh):
    out = sh.boot_output
    assert re.search(r"^\[mm\] started task 4 \(vfs\): \d+ KiB image$", out, re.M), out
    served = re.search(r"^\[vfs\] serving (\d+) files from the ramdisk$", out, re.M)
    assert served and int(served[1]) > 10, out
    # The process server waits for it, and starts the other servers after that.
    assert out.index(served[0]) < out.index("[proc] started pid 3 (console)"), out


def test_it_is_not_a_process(sh):
    assert "vfs" not in sh.run("ps")


def test_it_keeps_what_is_written(sh):
    fs_test(sh, "storage")


def test_paths_anywhere_in_memory_and_opens_that_fail(sh):
    fs_test(sh, "paths")


def test_it_answers_to_the_kernel_alone(sh):
    fs_test(sh, "server")


def test_processes_killed_while_they_use_files_leave_none_open(sh):
    fs_test(sh, "killed")


@cpus(4)
def test_processes_killed_on_other_cpus_leave_none_open(sh):
    fs_test(sh, "killed")
