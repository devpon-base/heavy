"""Measure startup, waiters behind busy normal slots, and the transfer of a single occupied slot."""

import argparse
import ctypes
from pathlib import Path
import random
import select
import statistics
import subprocess
import sys
import tempfile
from time import monotonic

from common import Children, arms, environment, percentile, positive


def usage(pid):
    if sys.platform == "darwin":
        lib = ctypes.CDLL(None)
        # rusage_info_v2 begins with a UUID, then counters in Mach ticks and bytes.
        info = (ctypes.c_uint64 * 20)()
        scale = (ctypes.c_uint32 * 2)()
        if lib.proc_pid_rusage(pid, 2, ctypes.byref(info)) or lib.mach_timebase_info(scale):
            raise OSError(f"cannot sample waiter {pid}")
        return (info[2] + info[3]) * scale[0] / scale[1] / 1e9, info[9]
    import os
    proc = Path("/proc") / str(pid)
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    cpu = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    for line in (proc / "smaps_rollup").read_text().splitlines():
        if line.startswith("Pss:"):
            return cpu, int(line.split()[1]) * 1024
    raise OSError(f"cannot read PSS for waiter {pid}")


def marker(p):
    if not select.select([p.stdout], [], [], 15)[0] or p.stdout.read(1) != b"x":
        raise RuntimeError(f"missing marker from {p.pid}")
    return monotonic()


def queued(children, cmd, cwd, env, count):
    # Wait for published tickets so interpreter startup is outside the sample.
    queue = Path(env["HEAVY_DIR"]) / "queue"
    waiters = []
    directories = [cwd / f"project{i}" for i in range(4)]
    for directory in directories:
        directory.mkdir()
    for i in range(count):
        waiters.append(children.start(cmd + ["/bin/sh", "-c", "printf x"], directories[i % 4], env,
                                      stdout=subprocess.PIPE))
        if (i + 1) % 4 and i + 1 < count:
            continue
        deadline = monotonic() + 10
        wanted = {str(p.pid) for p in waiters}
        while True:
            if any(children.finished(p) for p in waiters):
                raise RuntimeError("waiter exited while slot held")
            if queue.exists() and wanted <= {f.name.split("-")[-1] for f in queue.glob("[0-9]*")}:
                break
            if monotonic() >= deadline:
                raise TimeoutError("waiters did not queue")
            children.pause(.01)
    return waiters


def totals(children, waiters):
    samples = [usage(p.pid) for p in waiters]
    if any(children.finished(p) for p in waiters):
        raise RuntimeError("waiter died during measurement")
    return tuple(map(sum, zip(*samples)))


def measure(children, cmd, cwd, kind, args):
    # Waiting is measured as agents meet it: the normal slots are busy and the slot for short jobs is free.
    normal_slots = 3 if kind == "wait" else 1
    env = environment(cwd / "state", 4 if kind == "wait" else 1)
    # A busy machine must not hold a start back while the cost of the start is measured.
    (cwd / "state" / "config.toml").write_text("extra = 0\n[overload]\nhold_seconds = 0\n")
    if kind in ("startup", "nested"):
        argv = cmd * (2 if kind == "nested" else 1) + ["/usr/bin/true"]
        start = monotonic()
        children.wait(children.start(argv, cwd, env))
        return (monotonic() - start) * 1000

    hold = ["/bin/sh", "-c", "printf x; read release; printf x"]
    holders = [children.start(cmd + hold, cwd, env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
               for _ in range(normal_slots)]
    for holder in holders:
        marker(holder)
    waiters = queued(children, cmd, cwd, env, args.waiters if kind == "wait" else 1)
    if kind == "wait":
        cpu, _ = totals(children, waiters)
        deadline = monotonic() + args.seconds
        while monotonic() < deadline:
            children.pause(deadline - monotonic())
            if any(children.finished(p) for p in holders + waiters):
                raise RuntimeError("holder or waiter died during measurement")
        end_cpu, memory = totals(children, waiters)
        for p in waiters:
            children.stop(p)
    for holder in holders:
        holder.stdin.write(b"go\n")
        holder.stdin.flush()
        released = marker(holder)
    if kind == "handoff":
        delay = marker(waiters[0]) - released
        children.wait(waiters[0])
    for holder in holders:
        children.wait(holder)
    if kind == "wait":
        return end_cpu - cpu, memory / 2**20
    return delay * 1000


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arm", action="append", metavar="NAME=PATH", default=[])
    parser.add_argument("--bin")
    parser.add_argument("--runs", type=positive, default=200)
    parser.add_argument("--waiters", type=positive, default=100)
    parser.add_argument("--seconds", type=positive, default=60)
    parser.add_argument("--seed", type=int, default=1)
    args = parser.parse_args()
    if not args.arm and not args.bin:
        parser.error("supply --bin PATH or --arm NAME=PATH")
    if args.waiters > 100:
        parser.error("at most 100 waiters")
    configs = arms(args.arm + (["test=" + args.bin] if args.bin else []))
    rng = random.Random(args.seed)
    metric = "footprint" if sys.platform == "darwin" else "PSS"
    for kind in ("startup", "nested", "wait", "handoff"):
        samples = {name: [] for name in configs}
        for _ in range(1 if kind == "wait" else args.runs):
            for name in rng.sample(list(configs), len(configs)):
                with tempfile.TemporaryDirectory() as tmp, Children() as children:
                    samples[name].append(measure(children, configs[name], Path(tmp), kind, args))
        for name, data in samples.items():
            if kind == "wait":
                cpu, mib = data[0]
                print(f"{name} {args.waiters} waiters {args.seconds}s: CPU {cpu:.3f}s, {metric} {mib:.2f} MiB")
            else:
                print(f"{name} {kind} n={len(data)}: median {statistics.median(data):.2f} ms, "
                      f"p95 {percentile(data, .95):.2f} ms", flush=True)


if __name__ == "__main__":
    main()
