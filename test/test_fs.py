# SPDX-License-Identifier: MIT
"""File tests: files, directories and descriptors, beyond what the shell can reach.

The test program `/bin/fs_test` (`user/fs_test`) makes the calls: `fs_test CASE` runs one case,
prints `ok` or `FAIL` for each of its checks and then `CASE: passed` or `CASE: failed`, and exits
with status 0 only if every check passed. See `user/fs_test/src/main.rs` for what each case does.

The cases check what programs may rely on, whoever implements it.
"""
from haisuli import cpus


def fs_test(sh, *args):
    """Runs `fs_test ARGS...` and checks that the case passed."""
    command = " ".join(("fs_test",) + args)
    out = sh.run(command)
    assert "FAIL" not in out and f"{args[0]}: passed\n" in out, f"`{command}` failed:\n{out}"
    assert sh.run("echo $?") == "0\n", f"`{command}` failed:\n{out}"


def test_open_flags_decide_what_a_descriptor_allows(sh):
    fs_test(sh, "modes")


def test_dup_and_fork_share_the_offset(sh):
    fs_test(sh, "offsets")


def test_large_unaligned_and_bad_buffers(sh):
    fs_test(sh, "buffers")


def test_the_largest_file_longest_path_and_most_descriptors(sh):
    fs_test(sh, "limits")


def test_a_process_that_ends_closes_its_files(sh):
    fs_test(sh, "release")


def test_a_directory_reads_the_same_in_pieces(sh):
    fs_test(sh, "list")


def test_execve_runs_written_files_and_refuses_broken_ones(sh):
    fs_test(sh, "programs")


def test_lseek_in_files_and_directories(sh):
    fs_test(sh, "seek")


def test_removed_files_stay_while_open_and_leave_nothing(sh):
    fs_test(sh, "unlink")


def test_directories_come_and_go(sh):
    fs_test(sh, "dirs")


@cpus(4)
def test_appends_from_several_processes_are_whole(sh):
    fs_test(sh, "append", "4")
