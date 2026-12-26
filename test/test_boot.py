# SPDX-License-Identifier: MIT
"""Boot tests.

Checks that the kernel starts the memory server, which starts init and the process server, that
the process server starts the console server from the file system, and that init shows
/etc/motd.
"""
import os
import re

from haisuli import PROMPT, Config, read_rootfs


def version():
    """The version in the top-level Cargo.toml: the kernel's (and the project's)."""
    with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "Cargo.toml"),
              encoding="utf-8") as f:
        return re.search(r'^version = "([^"]+)"$', f.read(), re.M)[1]


def test_kernel_starts_init_and_console_server(sh):
    out = sh.boot_output
    assert out.startswith(f"HaisuliOS {version()} - {Config.arch.name} microkernel\n")
    # The kernel starts the memory server, which starts the other boot modules; the process
    # server makes processes of them. The kernel unpacks the ramdisk into its file system; init
    # is not handed a copy.
    assert re.search(r"^\[kernel\] started task 1 \(mm\): \d+ KiB image$", out, re.M)
    assert re.search(r"^\[mm\] started task 2 \(init\): \d+ KiB image$", out, re.M)
    assert re.search(r"^\[mm\] started task 3 \(proc\): \d+ KiB image$", out, re.M)
    # The console server is not a boot module: the process server starts it from the file
    # system, as /etc/servers says.
    assert "(console): " not in out
    assert "[proc] started pid 3 (console) from /sbin/console\n" in out
    assert re.search(r'^\[kernel\] ramdisk "initrd.tar": \d+ KiB$', out, re.M)
    name, irq = Config.arch.console
    assert f"[console] serving {name} (IRQ {irq})\n" in out


# Servers log to the same serial line, so their lines can appear anywhere: also between the motd
# and the prompt, even between two pieces of the motd (on several CPUs, they run at the same time
# as init).
LOG_LINE = re.compile(r"\[(?:kernel|mm|proc|vfs|console)\] [^\n]*\n")


def test_motd_is_shown_before_the_first_prompt(sh):
    out = LOG_LINE.sub("", sh.boot_output)
    assert out.endswith("\n" + read_rootfs("etc/motd") + PROMPT), out


def test_motd_appears_exactly_once(sh):
    motd = read_rootfs("etc/motd")
    assert LOG_LINE.sub("", sh.boot_output).count(motd) == 1


def test_shell_responds_after_boot(sh):
    assert sh.run("echo ready") == "ready\n"
