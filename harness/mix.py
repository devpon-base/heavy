"""Synthetic agent chains and the single-threaded check they run."""

import json
import math
import os
from pathlib import Path
import sys
import time


# (representative service seconds, attempts per thousand), rounded within lanes.
SHORT = [(2, 130), (10, 185), (22, 152), (43, 161), (74, 94), (109, 68)]
NORMAL = [(2, 9), (10, 20), (22, 26), (45, 45), (75, 25), (106, 17),
          (185, 38), (446, 17), (819, 6), (3000, 7)]


def sample(histogram, count, rng):
    """Stratify a random draw so small blocks still cover the distribution."""
    population = [seconds for seconds, weight in histogram for _ in range(weight)]
    offset = rng.random()
    return [population[int((i + offset) * len(population) / count)] for i in range(count)]


def squares(start, stop):
    return sum(i * i for i in range(start, stop))


def calibrate():
    start = time.process_time()
    squares(0, 1_000_000)
    return round(1_000_000 / (time.process_time() - start))


def plan(args, rng):
    total = args.agents * args.jobs
    short = round(total * .79)
    durations = [(True, t) for t in sample(SHORT, short, rng)]
    durations += [(False, t) for t in sample(NORMAL, total - short, rng)]
    rng.shuffle(durations)
    failures = set(rng.sample(range(total), round(.19 * total)))
    demand = "0000011123"
    directories = ["work" + demand[i % len(demand)] for i in range(args.agents)]
    rng.shuffle(directories)
    chains = []
    for agent, directory in enumerate(directories):
        chain = []
        for seq in range(args.jobs):
            index = agent * args.jobs + seq
            short, duration = durations[index]
            seconds = duration * args.scale
            busy = agent < args.busy_agents
            n = round(args.cpu_share * seconds * args.rate) if busy else 0
            mib = args.mib if busy else 0
            checksum = n * (n - 1) * (2 * n - 1) // 6 + mib * 256
            chain.append(dict(short=short, command="unit" if duration <= 60 else "suite",
                              directory=directory, seconds=seconds, cpu_share=args.cpu_share,
                              iterations=n, mib=mib,
                              think=rng.uniform(2, 25) * args.scale, expected=str(checksum),
                              expected_code=int(index in failures)))
        chains.append(chain)
    return chains


def prepare(root, plan):
    # A local stand-in for a restartable command. The limiter sees stable cwd and argv.
    for name in {chain[0]["directory"] for chain in plan}:
        directory = root / name
        directory.mkdir()
        script = directory / "pytest"
        script.write_text('#!/bin/sh\nexec "$BENCH_PYTHON" "$BENCH_SCRIPT" "$@"\n')
        script.chmod(0o700)


def command(env, job, result):
    data = dict(seconds=job["seconds"], cpu_share=job["cpu_share"], n=job["iterations"], mib=job["mib"],
                code=job["expected_code"], path=str(result))
    env = dict(env, BENCH_JOB=json.dumps(data), BENCH_AGENT=str(job["agent"]),
               BENCH_PYTHON=sys.executable, BENCH_SCRIPT=str(Path(__file__).resolve()))
    return ["./pytest", job["command"]], env


def work(seconds, cpu_share, n, mib, code, path):
    data = bytearray(mib * 2**20)
    data[::4096] = b"\1" * (mib * 256)
    result = 0
    if n:
        pulses = math.ceil(seconds / .05)
        for i in range(pulses):
            result += squares(i * n // pulses, (i + 1) * n // pulses)
            time.sleep((1 - cpu_share) * seconds / pulses)
    else:
        time.sleep(seconds)
    with open(path, "a") as output:
        print(result + sum(data[::4096]), file=output)
    return code


if __name__ == "__main__":
    sys.exit(work(**json.loads(os.environ["BENCH_JOB"])))
