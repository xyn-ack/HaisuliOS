# SPDX-License-Identifier: MIT
"""File system server tests: `user/vfs`, which programs do not use yet.

The server unpacks the ramdisk for itself, next to the kernel's file system, and is called directly
here, by `/bin/fs_test` (see `test_fs.py` for how it reports): it must have the same files.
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


def test_it_has_the_same_files_and_keeps_what_is_written(sh):
    fs_test(sh, "server")


def test_it_refuses_other_tasks_handles_and_bad_requests(sh):
    fs_test(sh, "handles")


@cpus(4)
def test_it_serves_with_several_cpus(sh):
    fs_test(sh, "server")
