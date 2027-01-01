"""Compare closed-loop workloads. Write JSON to stdout and a summary to stderr."""

import argparse
from collections import defaultdict
import contextlib
import ctypes
import itertools
import json
import math
import mmap
import os
from pathlib import Path
import random
import statistics
import sys
import tempfile
import time

from common import Children, arms, environment, percentile, positive
import mix


def cgroup_dirs(controller):
    if sys.platform != "linux":
        return
    root = Path("/sys/fs/cgroup")
    for line in Path("/proc/self/cgroup").read_text().splitlines():
        _, controllers, path = line.split(":", 2)
        if not controllers:
            folder = root
        elif controller in controllers.split(","):
            folder = root / controller
        else:
            continue
        for part in ["", *Path(path).parts[1:]]:
            if part == "..":
                break
            folder /= part
            yield folder, not controllers


def memory_cap():
    """Return a finite Linux cgroup memory limit in bytes, if visible."""
    limits = []
    for folder, unified in cgroup_dirs("memory"):
        name = "memory.max" if unified else "memory.limit_in_bytes"
        with contextlib.suppress(OSError, ValueError):
            limit = int((folder / name).read_text())
            if 0 < limit < 2**60:
                limits.append(limit)
    return min(limits, default=None)


def cpu_cap():
    limits = []
    for folder, unified in cgroup_dirs("cpu"):
        with contextlib.suppress(OSError, ValueError):
            if unified:
                quota, period = map(int, (folder / "cpu.max").read_text().split())
            else:
                quota = int((folder / "cpu.cfs_quota_us").read_text())
                period = int((folder / "cpu.cfs_period_us").read_text())
            if quota > 0 and period > 0:
                limits.append(quota / period)
    return min(limits, default=None)


def machine():
    if sys.platform == "darwin":
        swap = (ctypes.c_uint64 * 4)()
        size = ctypes.c_size_t(ctypes.sizeof(swap))
        lib = ctypes.CDLL(None)
        if lib.sysctlbyname(b"vm.swapusage", swap, ctypes.byref(size), None, 0):
            raise OSError("cannot measure swap")
        used = swap[2]
        # Use the limiter's proxy, free plus active and inactive pages.
        counters = (ctypes.c_uint32 * 64)()
        count = ctypes.c_uint32(38)
        host = lib.mach_host_self()
        try:
            if lib.host_statistics64(host, 4, counters, ctypes.byref(count)):
                raise OSError("cannot measure free memory")
        finally:
            lib.mach_port_deallocate(ctypes.c_uint32.in_dll(lib, "mach_task_self_"), host)
        free = 100 * sum(counters[:3]) / os.sysconf("SC_PHYS_PAGES")
    else:
        mem = {k: int(v.split()[0]) for k, v in
               (line.split(":") for line in Path("/proc/meminfo").read_text().splitlines())}
        used = (mem["SwapTotal"] - mem["SwapFree"]) * 1024
        free = 100 * mem["MemAvailable"] / mem["MemTotal"]
    return dict(load=os.getloadavg(), swap_bytes=used, free_percent=free)


def work(n, mib, passes, light, path):
    start = time.process_time()
    data = bytearray(mib * 1024 * 1024)
    touched = 0
    for _ in range(passes):
        for i in range(0, len(data), 4096):
            data[i] = (data[i] + 1) % 256
        touched += sum(data[::4096])
    result = sum(i * i for i in range(n)) + touched
    if light:
        time.sleep((time.process_time() - start) * 2 / 3)
    with open(path, "a") as output:
        print(result, file=output)


def workload(args, short):
    light = args.scenario == "light"
    mib = args.mib if args.scenario != "cpu" else 0
    n = 0 if args.scenario == "memory" else args.iterations
    if light and short:
        n = n * 22 // 64
    passes = 1 if light else args.passes
    cycles, tail = divmod(passes, 256)
    page_sum = cycles * 255 * 128 + tail * (tail + 1) // 2
    expected = n * (n - 1) * (2 * n - 1) // 6 + mib * 256 * page_sum
    return [n, mib, passes, int(light)], str(expected)


def summary(jobs, expected):
    if len(jobs) != expected or any(
        j["code"] != j.get("expected_code", 0) or j["checksum"] != j["expected"] or j["timeout"]
        for j in jobs
    ):
        return None
    times = [j["end"] - j["start"] for j in jobs]
    span = max(j["end"] for j in jobs)
    return dict(makespan=span, mean=statistics.mean(times), p95=percentile(times, .95),
                finished_per_hour=3600 * sum(j["code"] == 0 for j in jobs) / span)


def run_arm(args, cmd, plan, root, children, config=None):
    state = root / "state"
    mixed = args.scenario == "mix"
    env = environment(state, None if mixed or config is not None else 3)
    if args.slots:
        env["HEAVY_SLOTS"] = str(args.slots)
    if config is not None:
        (state / "config.toml").write_bytes(config)
    if mixed:
        mix.prepare(root, plan)
    pressure = args.pressure_mib if mixed else 0
    # Reserve address space only. Fault in the pages at the first quartile.
    with (mmap.mmap(-1, pressure * 2**20) if pressure else contextlib.nullcontext()) as outside:
        return run_jobs(args, cmd, plan, root, children, env, outside)


def run_jobs(args, cmd, plan, root, children, env, outside):
    before = machine()
    samples, phase = [], []
    mixed = args.scenario == "mix"
    total = args.agents * args.jobs
    jobs, live = [], {}
    ready = {i: (0, 0) for i in range(args.agents)}
    start = time.monotonic()
    while ready or live:
        now = time.monotonic() - start
        if mixed and (not samples or now >= samples[-1]["time"] + .25):
            samples.append(dict(time=now, **machine()))
        for agent, (seq, due) in list(ready.items()):
            if now < due:
                continue
            result = root / f"{agent}.{seq}"
            spec = plan[agent][seq]
            if mixed:
                job = dict(agent=agent, seq=seq, **spec)
                argv, job_env = mix.command(env, job, result)
                cwd = root / job["directory"]
            else:
                params, expected = workload(args, spec)
                job = dict(agent=agent, seq=seq, short=spec, expected=expected)
                argv = [sys.executable, str(Path(__file__).resolve()), "work", *map(str, params), str(result)]
                cwd, job_env = root, env
            argv = cmd + (["--short"] if job["short"] and cmd else []) + argv
            job["start"] = time.monotonic() - start
            live[agent] = children.start(argv, cwd, job_env), job, result
            del ready[agent]
        for agent, (proc, job, result) in list(live.items()):
            expired = time.monotonic() - start - job["start"] > args.timeout
            if not expired and not children.finished(proc):
                continue
            code = children.stop(proc)
            job.update(end=time.monotonic() - start, code=code, timeout=expired,
                       checksum=result.read_text().strip() if result.exists() else None)
            jobs.append(job)
            del live[agent]
            if job["seq"] + 1 < args.jobs:
                think = job["think"] if mixed else args.think
                ready[agent] = job["seq"] + 1, job["end"] + think
            if outside is not None and len(jobs) == math.ceil(total / 4):
                outside[::4096] = b"\1" * (args.pressure_mib * 256)
                phase.append(time.monotonic() - start)
                samples.append(dict(time=phase[-1], **machine()))
            if outside is not None and len(jobs) == math.ceil(3 * total / 4):
                samples.append(dict(time=time.monotonic() - start, **machine()))
                outside.close()
                phase.append(time.monotonic() - start)
        deadlines = [due for _, due in ready.values()] + [j["start"] + args.timeout for _, j, _ in live.values()]
        if deadlines:
            if mixed:
                deadlines.append(samples[-1]["time"] + .25)
            children.pause(start + min(deadlines) - time.monotonic())
    after = machine()
    metrics = summary(jobs, total)
    result = dict(before=before, after=after, jobs=jobs, metrics=metrics)
    if mixed:
        result.update(samples=samples, pressure=phase)
        if metrics:
            summarize_mix(result)
    return result


def summarize_mix(result):
    times = defaultdict(list)
    for job in result["jobs"]:
        times[job["directory"]].append(job["end"] - job["start"])
    means = {name: statistics.mean(values) for name, values in times.items()}
    result["directory_means"] = means
    result["worst_directory"] = max(means, key=means.get)
    readings = [result["before"], *result["samples"], result["after"]]
    result["metrics"].update(worst_directory_mean=max(means.values()),
                             lowest_free_percent=min(s["free_percent"] for s in readings),
                             highest_load=max(s["load"][0] for s in readings))


def paired(a, b, rng, draws=10000):
    """Bootstrap resamples of whole pairs preserve within-block covariance."""
    diff = [x - y for x, y in zip(a, b)]
    stats = dict(differences=diff, mean=statistics.mean(diff))
    if len(diff) < 10:
        return stats
    effects, percentages = [], []
    for _ in range(draws):
        indices = rng.choices(range(len(diff)), k=len(diff))
        change = sum(diff[i] for i in indices)
        effects.append(change / len(diff))
        percentages.append(100 * change / sum(b[i] for i in indices))

    def interval(values):
        return [percentile(values, q) for q in (.01, .99)]

    return dict(**stats, ci98=interval(effects), percent_ci98=interval(percentages))


def report(blocks, names, seed):
    def show(*args):
        print(*args, file=sys.stderr)

    bad = [i for i, b in enumerate(blocks) if any(not r["metrics"] for r in b.values())]
    if bad:
        show("FAILED blocks", bad, "with bad checksums, timeouts or unexpected exits")
        return None
    metrics = ["makespan", "mean", "p95", "finished_per_hour"]
    header = "arm              makespan     mean      p95   done/h"
    mixed = "worst_directory_mean" in blocks[0]["none"]["metrics"]
    if mixed:
        metrics.append("worst_directory_mean")
        header += "  worst_s  minFree%  maxLoad1"
    show(header)
    series = {}
    for name in names:
        rows = [b[name]["metrics"] for b in blocks]
        series[name] = {k: [row[k] for row in rows] for k in metrics}
        values = [statistics.mean(v) for v in series[name].values()]
        if mixed:
            values.extend([min(r["lowest_free_percent"] for r in rows), max(r["highest_load"] for r in rows)])
        show(f"{name:<16}", *(f"{v:8.3f}" for v in values))
    if len(blocks) < 10:
        show("Smoke test only. Use at least 10 blocks for intervals.")
    rng = random.Random(seed)
    pairs = []
    for ref, arm in itertools.combinations(names, 2):
        for metric in series[arm]:
            stats = paired(series[arm][metric], series[ref][metric], rng)
            pairs.append(dict(arm=arm, reference=ref, metric=metric, **stats))
            if "ci98" not in stats:
                continue
            lo, hi = stats["percent_ci98"]
            unit = "/h" if metric == "finished_per_hour" else "s"
            show(f"{arm} vs {ref} {metric}: {stats['mean']:+.4f}{unit}, 98% [{lo:+.2f}%, {hi:+.2f}%]")
    return pairs


def configurations(values):
    specs = [value.partition(",") for value in values]
    commands = arms(path for path, _, _ in specs)
    result = {"none": ([], None)}
    for (name, cmd), (_, comma, config) in zip(commands.items(), specs):
        if comma and not config:
            raise ValueError("expected a config file after the comma")
        result[name] = cmd, Path(config).read_bytes() if config else None
    return result


def setup_mix(args, parser, memory, cpu):
    if not 12 <= args.agents <= 40:
        parser.error("mix needs 12 to 40 agents")
    if not 0 < args.scale <= 1:
        parser.error("--scale must be greater than zero and at most one")
    args.cpu_share = .6 if args.cpu_share is None else args.cpu_share
    if not 0 < args.cpu_share <= 1:
        parser.error("--cpu-share must be greater than zero and at most one")
    args.busy_agents = args.busy_agents or args.agents
    if args.busy_agents > args.agents:
        parser.error("--busy-agents cannot exceed --agents")
    if args.pressure_mib < 0:
        parser.error("--pressure-mib must be nonnegative")
    peak = args.busy_agents * args.mib + args.pressure_mib
    print(f"mix peak: {args.busy_agents} busy workers, {peak} MiB payload including outside memory",
          file=sys.stderr)
    if args.busy_agents > 4 and not (args.force or (cpu and cpu <= 4 and memory)):
        parser.error("above 4 busy agents use a cgroup capped at 4 CPUs and finite memory, or --force")
    if peak > 4 * 650 and not (memory or args.force):
        parser.error("above 2600 MiB use a cgroup memory cap or --force")
    args.rate = mix.calibrate()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arm", action="append", required=True, metavar="NAME=PATH[,CONFIG]")
    parser.add_argument("--scenario", choices=["cpu", "memory", "light", "mix"], required=True)
    parser.add_argument("--force", action="store_true")
    parser.add_argument("--agents", type=positive)
    parser.add_argument("--jobs", type=positive)
    parser.add_argument("--blocks", type=positive, default=10)
    parser.add_argument("--think", type=float, help="fixed delay outside mix (default 0.05 seconds)")
    parser.add_argument("--slots", type=positive)
    parser.add_argument("--iterations", type=positive, default=4_000_000)
    parser.add_argument("--mib", type=positive)
    parser.add_argument("--scale", type=float, help="mix service and think time multiplier (default 0.01)")
    parser.add_argument("--cpu-share", type=float, help="cores a busy mix job uses on average (default 0.6)")
    parser.add_argument("--busy-agents", type=positive, help="mix smoke run, remaining agents only sleep")
    parser.add_argument("--pressure-mib", type=int, help="outside memory held during the middle half of mix")
    parser.add_argument("--passes", type=positive, default=32)
    parser.add_argument("--timeout", type=positive, default=110)
    parser.add_argument("--seed", type=int, default=1)
    args = parser.parse_args()
    mixed = args.scenario == "mix"
    args.agents = args.agents or (12 if mixed else 4)
    args.jobs = args.jobs or (12 if mixed else 3)
    args.mib = args.mib or (650 if mixed else 64)
    cap, cpu = memory_cap(), cpu_cap()
    if mixed:
        if args.think is not None:
            parser.error("mix scales think time with --scale")
        args.scale = .01 if args.scale is None else args.scale
        args.pressure_mib = args.pressure_mib or 0
        setup_mix(args, parser, cap, cpu)
    elif any(v is not None for v in (args.scale, args.cpu_share, args.busy_agents, args.pressure_mib)):
        parser.error("--scale, --cpu-share, --busy-agents and --pressure-mib require mix")
    elif args.agents > 4:
        parser.error("at most 4 agents outside mix")
    if args.scenario == "memory" and not (cap or args.force):
        parser.error("memory needs a detected cgroup memory cap or --force")
    if args.scenario == "light" and args.mib > 650:
        parser.error("light jobs use at most 650 MiB")
    if not mixed and args.think is None:
        args.think = .05
    if args.think is not None and (not math.isfinite(args.think) or args.think < 0):
        parser.error("--think must be finite and nonnegative")
    try:
        configs = configurations(args.arm)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    rng = random.Random(args.seed)
    blocks = []
    for _ in range(args.blocks):
        if mixed:
            plan = mix.plan(args, rng)
        else:
            plan = [[args.scenario == "light" and rng.random() < .21
                     for _ in range(args.jobs)] for _ in range(args.agents)]
        block = {}
        for name in rng.sample(list(configs), len(configs)):
            with tempfile.TemporaryDirectory() as tmp, Children() as children:
                cmd, config = configs[name]
                block[name] = run_arm(args, cmd, plan, Path(tmp), children, config)
        blocks.append(block)
        if any(r["metrics"] is None for r in block.values()):
            break
    comparisons = report(blocks, configs, args.seed)
    json.dump(dict(settings=vars(args), memory_cap=cap, cpu_cap=cpu, blocks=blocks,
                   comparisons=comparisons), sys.stdout)
    print()
    return int(comparisons is None)


if __name__ == "__main__":
    if sys.argv[1:2] == ["work"]:
        work(*map(int, sys.argv[2:6]), sys.argv[6])
    else:
        sys.exit(main())
