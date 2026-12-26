#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""HaisuliOS IPC benchmark.

Runs the cases of `/bin/ipc_bench` (`user/ipc_bench`), each on a freshly booted QEMU machine, one
at a time, and prints what one operation costs. Usually invoked through `make bench`.

What the numbers mean depends on `--mode`:

* `icount` (the default): QEMU's `-icount shift=0`, in which the machine's clock advances 1 ns
  per instruction. The result is the number of *instructions* per operation: the same on every
  host and in every run, so small changes to the code show. But every instruction counts the same:
  it says nothing of what TLB misses, cache misses or entering the kernel cost on real hardware.
  One CPU only.
* `tcg`: plain emulation, in nanoseconds of the host's time. Rough, but works with several CPUs.
* `kvm`: the host's CPU, in nanoseconds. The only mode with realistic costs; it needs access to
  /dev/kvm, and a host of the machine's architecture.

`--save FILE` keeps the results, and `--compare FILE` shows the change since then. In `icount` mode
the results are compared with `test/ipc_baseline.json` anyway, which `test_ipc_bench.py` holds
the kernel to; `--update-baseline` writes them there.
"""
import argparse
import json
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.dont_write_bytecode = True  # Keep test/ free of __pycache__.

import haisuli  # noqa: E402

SIZES = (8, 256, 4096, 65536)
CASES = (
    "syscall",
    "call 0",
    *(f"{case} {n}" for case in ("call", "read", "write") for n in SIZES),
    "getpid",
    "sigprocmask",
    "page",
    "fault",
    "open",
    *(f"{case} {n}" for case in ("file-read", "file-write") for n in SIZES),
    "fork",
    "exec",
)

# What each case costs on each architecture, in instructions, when the baseline was last updated.
BASELINE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "ipc_baseline.json")

MODES = {
    "icount": haisuli.ICOUNT,
    "tcg": ["-accel", "tcg"],
    "kvm": ["-accel", "kvm", "-cpu", "host"],
}

# Seconds that a case may take, including its rounds of warming up.
TIMEOUT = 300.0


def measure(machine, case, quick):
    """Nanoseconds (or instructions) per operation of `case`, on `machine`."""
    output = machine.run(f"ipc_bench {'-q ' if quick else ''}{case}")
    m = re.search(r"ipc_bench: \S+ (\d+) (\d+)\n", output)
    assert m, f"`ipc_bench {case}` failed:\n{output}"
    return int(m[2]) / int(m[1])


def run_case(case, mode):
    """Boots a machine for `case` and measures it."""
    machine = haisuli.Machine(qemu_args=MODES[mode])
    try:
        cost = measure(machine, case, quick=mode == "icount")
        machine.check_healthy()
        return cost
    finally:
        machine.close()


def read_baseline():
    """{architecture: {case: instructions}}."""
    with open(BASELINE, encoding="utf-8") as f:
        return json.load(f)


def write_json(path, value):
    with open(path, "w", encoding="utf-8") as f:
        json.dump(value, f, indent=2)
        f.write("\n")


def main():
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("selectors", nargs="*", help="run only cases that contain one of these")
    ap.add_argument("--arch", choices=sorted(haisuli.ARCHES), default="x86_64")
    ap.add_argument("--qemu", help="the QEMU binary (default: the architecture's)")
    ap.add_argument("--kernel", default=haisuli.Config.kernel)
    ap.add_argument("--modules", default=haisuli.Config.modules)
    ap.add_argument("--mode", choices=MODES, default="icount",
                    help="how to run and time the machine (default %(default)s)")
    ap.add_argument("--cpus", type=int, default=1, help="CPUs of the machine (default 1)")
    ap.add_argument("--repeat", type=int, metavar="N",
                    help="run each case N times, keep the fastest (default 1; 3 unless icount)")
    ap.add_argument("--save", metavar="FILE", help="write the results to FILE (JSON)")
    ap.add_argument("--compare", metavar="FILE", help="show the change since FILE was saved")
    ap.add_argument("--update-baseline", action="store_true",
                    help="write the results to test/ipc_baseline.json (icount only)")
    args = ap.parse_args()
    if args.update_baseline and args.mode != "icount":
        ap.error("the baseline is in instructions: --mode icount")
    if args.mode == "icount" and args.cpus != 1:
        ap.error("--mode icount measures one CPU only: use tcg or kvm")
    repeat = args.repeat or (1 if args.mode == "icount" else 3)

    config = haisuli.Config
    config.arch = haisuli.ARCHES[args.arch]
    config.qemu = args.qemu or config.arch.qemu
    config.kernel = args.kernel
    config.modules = args.modules
    config.timeout = TIMEOUT
    config.cpus = args.cpus

    setup = {"arch": args.arch, "mode": args.mode, "cpus": args.cpus}
    old = {}
    if args.compare:
        with open(args.compare, encoding="utf-8") as f:
            saved = json.load(f)
        if saved["setup"] != setup:
            ap.error(f"{args.compare} was measured with {saved['setup']}, not {setup}")
        old = saved["results"]
    elif args.mode == "icount" and os.path.exists(BASELINE):
        old = read_baseline().get(args.arch, {})

    unit = "instructions" if args.mode == "icount" else "ns"
    print(f"{args.arch}, {args.mode}, {args.cpus} CPU(s): {unit} per operation")
    results = {}
    for case in CASES:
        if args.selectors and not any(s in case for s in args.selectors):
            continue
        cost = min(run_case(case, args.mode) for _ in range(repeat))
        results[case] = cost
        change = ""
        if case in old:
            change = f"{old[case]:12.0f} {100 * (cost / old[case] - 1):+7.1f}%"
        print(f"{case:16} {cost:12.0f} {change}".rstrip(), flush=True)
    if args.save:
        write_json(args.save, {"setup": setup, "results": results})
    if args.update_baseline:
        baseline = read_baseline() if os.path.exists(BASELINE) else {}
        # Cases that were not selected keep their numbers.
        baseline.setdefault(args.arch, {}).update((c, round(v)) for c, v in results.items())
        write_json(BASELINE, baseline)
    return 0


if __name__ == "__main__":
    sys.exit(main())
