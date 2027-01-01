"""Run a seeded workload or check its recorded events offline."""

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import random
import signal
import subprocess
import sys
import tempfile
from time import monotonic, sleep

from common import Children, binary, environment, positive

SLOTS = 3
SCRIPT = str(Path(__file__).resolve())


def event(kind, job, **fields):
    return dict(time=monotonic(), kind=kind, job=job, **fields)


def command(plan, job, path):
    spec = plan
    cmd = spec["bin"] + (["--short"] if spec["short"] else [])
    for name in spec["resources"]:
        if name != "unity":
            cmd += ["--resource", name]
    cmd += [sys.executable, SCRIPT, "witness", job, str(path), json.dumps(plan)]
    if "unity" in spec["resources"]:
        # Keep the marker out of the script text scanned by the limiter.
        cmd.append("-batch" + "mode")
    return cmd


def witness(job, path, plan):
    def record(kind, key, **fields):
        line = json.dumps(event(kind, key, **fields)) + "\n"
        with open(path, "ab", buffering=0) as f:
            f.write(line.encode())

    record("start", job, held=os.getenv("HEAVY_HELD"), res=os.getenv("HEAVY_RESOURCES"))
    steps = []
    for number, step in enumerate(plan["steps"], 1):
        child = f"{job}.{number}"
        env = os.environ.copy()
        if step["clear"]:
            for key in ("HEAVY_HELD", "HEAVY_LENDER", "HEAVY_RESOURCES"):
                env.pop(key, None)
        record("ask", child, **{key: value for key, value in step.items() if key != "steps"})
        steps.append(subprocess.Popen(command(step, child, path), env=env))
    if any([step.wait() for step in steps]):
        raise SystemExit("a nested job failed")
    sleep(plan["duration"])
    record("end", job)


def eligible_pairs(slots, active, waiting, stopped):
    busy = {slot for slot, _, _ in active.values()}
    held = set().union(*(res for _, _, res in active.values()))
    lanes = {False: [], True: []}
    for key, spec in waiting.items():
        if key.split(".")[0] in stopped or held.intersection(spec["resources"]):
            continue
        if "." not in key or spec["clear"]:
            lanes[spec["short"]].append(key)
    for slot in set(range(slots)) - busy:
        if slots == 1:
            jobs = lanes[False] + lanes[True]
        elif slot == slots - 1:
            jobs = lanes[True]
        else:
            jobs = lanes[False] or lanes[True]
        for job in jobs:
            yield slot, job


def check(events, slots=SLOTS):
    """Sweep half-open intervals. The generated workload fits within one short attempt."""
    waiting, active, idle = {}, {}, {}
    stopped, seen, ended, done = set(), set(), set(), set()
    counts = Counter()
    for row in sorted(events, key=lambda e: e["time"]):
        t, kind, job = row["time"], row["kind"], row["job"]
        counts[kind] += 1
        for (slot, waiter), since in idle.items():
            if t - since > 15:
                raise ValueError(f"slot {slot} idle for {t - since:.2f}s with eligible waiter {waiter}")
        if kind == "ask":
            waiting[job] = row
            counts["short" if row["short"] else "normal"] += 1
            if "." in job:
                counts["cleared" if row["clear"] else "kept"] += 1
            if row["resources"]:
                counts["resource"] += 1
        elif kind == "start":
            if job in seen:
                raise ValueError(f"{job} ran twice without a cut")
            seen.add(job)
            spec = waiting.pop(job)
            held = (row["held"] or "").split()
            if len(held) != 2 or not all(part.isdecimal() for part in held):
                raise ValueError(f"{job} missing or invalid HEAVY_HELD")
            slot, pid = map(int, held)
            parent = job.rpartition(".")[0]
            shared = parent and (slot, pid) == active[parent][:2]
            if parent and not spec["clear"] and not shared:
                raise ValueError(f"{job} did not share its parent's slot")
            if not shared:
                occupied = [s for s, _, _ in active.values()]
                if len(set(occupied)) >= slots:
                    raise ValueError(f"{job} exceeds slot limit")
                if slot in occupied:
                    raise ValueError(f"two holders of slot {slot}")
                if slot not in range(slots) or (slots > 1 and slot == slots - 1 and not spec["short"]):
                    raise ValueError(f"{job} used ineligible slot {slot}")
            resources = set(spec["resources"])
            if any(resources & other for _, _, other in active.values()):
                raise ValueError(f"{job} overlaps resource {sorted(resources)}")
            active[job] = slot, pid, resources
        elif kind == "end":
            active.pop(job)
            ended.add(job)
        elif kind == "stop":
            stopped.add(job)
        elif kind == "continue":
            stopped.remove(job)
        elif kind in ("kill", "exit"):
            if kind == "kill":
                counts["killed_" + row["target"]] += 1
            done.add(job)
            stopped.discard(job)
            if kind == "exit" and (row["code"] or job not in ended):
                raise ValueError(f"lost job {job}, exit {row['code']}")
            for table in (waiting, active):
                for key in list(table):
                    if key.split(".")[0] == job:
                        if kind == "exit":
                            raise ValueError(f"lost job {key}")
                        del table[key]
        else:
            raise ValueError(f"unknown event {kind}")

        idle = {pair: idle.get(pair, t) for pair in eligible_pairs(slots, active, waiting, stopped)}
    if waiting or active or any(j.split(".")[0] not in done for j in seen):
        raise ValueError("lost job or unfinished history")
    if not ended:
        raise ValueError("no completed witnesses")
    return dict(counts)


def nested_plan(rng, bins, names, around, cleared, depth=1):
    """One step of a job. Steps of one job run at the same time. `around` is the last resource name held around it."""
    # A nested job may wait for names that sort after those around it. Any other can be refused.
    later = [name for name in names if name > around]
    resources = sorted(rng.sample(later, min(len(later), rng.choice([0, 0, 1, 1, 2]))))
    # An older version under a borrower runs a second cleared job with no observable holder.
    clear = rng.choice([True, False]) and not (cleared and not names)
    around = max([around, *resources])
    steps = [nested_plan(rng, bins, names, around, cleared or clear, depth + 1)
             for _ in range(rng.choice([0, 0, 1, 2]) if depth < 3 else 0)]
    return dict(bin=rng.choice(bins), short=rng.choice([True, False]), resources=resources,
                clear=clear, duration=rng.uniform(.08, .38), steps=steps)


def supports_resources(children, cmd, cwd, env):
    p = children.start(cmd + ["--resource", "probe", "/usr/bin/true"], cwd, env)
    try:
        children.wait(p)
    except RuntimeError:
        if p.returncode != 2:
            raise
        print(f"Skipping named and short-lane resources for {Path(cmd[-1]).name}", file=sys.stderr)
        return False
    return True


def run(args, root, children):
    choices = random.Random(args.seed)
    env = environment(root / "state", SLOTS)
    (root / "state/config.toml").write_text("extra = 0\n[overload]\nhold_seconds = 0\n")
    bins = [binary(p) for p in (args.bin, args.peer) if p]
    capable = [supports_resources(children, cmd, root, env) for cmd in bins]
    dirs = [root / f"work{i}" for i in range(4)]
    for path in dirs:
        path.mkdir()
    events, live, paused = [], {}, set()
    start = monotonic()
    tick = 0
    while live or monotonic() - start < args.seconds:
        for job, proc in list(live.items()):
            if children.finished(proc):
                events.append(event("exit", job, code=children.stop(proc)))
                del live[job]
        now = monotonic()
        if now - start >= args.seconds + 30:
            for job, proc in live.items():
                children.stop(proc)
                events.append(event("exit", job, code="timeout"))
            break
        if now < start + tick * .15:
            children.pause(start + tick * .15 - now)
            continue
        for job in paused:
            if job in live:
                os.killpg(live[job].pid, signal.SIGCONT)
                events.append(event("continue", job))
        paused.clear()
        if now - start < args.seconds:
            # Timing affects the available victims, never the next tick's random choices.
            rng = random.Random(choices.getrandbits(64))
            fault = rng.choice(["holder", "waiter", "stop", None, None, None])
            target = rng.random()
            if fault:
                candidates = [j for j in live if (root / f"{j}.jsonl").exists() == (fault == "holder")]
                if candidates:
                    key = candidates[int(target * len(candidates))]
                    if fault == "stop":
                        os.killpg(live[key].pid, signal.SIGSTOP)
                        paused.add(key)
                        events.append(event("stop", key))
                    else:
                        children.stop(live.pop(key))
                        events.append(event("kill", key, target=fault))
            i = rng.randrange(len(bins))
            short = rng.choice([True, False])
            options = [[], []]
            if capable[i] or not short:
                options.append(["unity"])
            if capable[i]:
                options += [["disk"], ["disk", "port"], ["port", "disk"]]
            resources = rng.choice(options)
            # While an older version holds a resource without its name, nested requests can be refused.
            names = ["disk", "port", "unity"] if all(capable) else []
            steps = [nested_plan(rng, bins, names, max(resources, default=""), False)
                     for _ in range(rng.choice([0, 0, 1, 2]))]
            plan = dict(bin=bins[i], short=short, resources=resources, clear=False,
                        duration=rng.uniform(.08, .38), steps=steps)
            cwd = rng.choice(dirs)
            if len(live) < 10:
                job = str(tick)
                asked = {key: value for key, value in plan.items() if key != "steps"}
                events.append(event("ask", job, directory=cwd.name, **asked))
                live[job] = children.start(command(plan, job, root / f"{job}.jsonl"), cwd, env)
        tick += 1
    for path in root.glob("*.jsonl"):
        events.extend(json.loads(line) for line in path.read_text().splitlines())
    return sorted(events, key=lambda e: e["time"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin")
    parser.add_argument("--peer")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--seconds", type=positive, default=60)
    parser.add_argument("--history", type=Path)
    parser.add_argument("--check", type=Path)
    args = parser.parse_args()
    if args.check:
        data = json.loads(args.check.read_text())
    else:
        if not args.bin:
            parser.error("--bin is required to run")
        print(f"seed={args.seed} seconds={args.seconds}", flush=True)
        with tempfile.TemporaryDirectory() as tmp, Children() as children:
            data = dict(seed=args.seed, seconds=args.seconds, events=run(args, Path(tmp), children))
        if args.history:
            args.history.write_text(json.dumps(data, indent=2) + "\n")
    print("PASS", json.dumps(check(data["events"]), sort_keys=True))


if __name__ == "__main__":
    if sys.argv[1:2] == ["witness"]:
        witness(sys.argv[2], sys.argv[3], json.loads(sys.argv[4]))
    else:
        main()
