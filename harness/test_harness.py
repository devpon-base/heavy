"""Negative controls for the experiments. No installed limiter is needed."""

import contextlib
import io
import json
import os
from pathlib import Path
import random
import select
import signal
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import bench
from common import Children, environment
import cost
import mix
import stress


def ask(job="a", t=0, short=False, resources=(), clear=False):
    return dict(kind="ask", time=t, job=job, resources=resources, short=short, clear=clear)


def start(job="a", t=1, held="0 10"):
    return dict(kind="start", time=t, job=job, held=held)


def finish(job="a", t=2):
    return [dict(kind="end", time=t, job=job), dict(kind="exit", time=t + .1, job=job, code=0)]


class Histories(unittest.TestCase):
    def test_lost_even_on_success(self):
        with self.assertRaisesRegex(ValueError, "lost job"):
            stress.check([ask(), finish()[1]])

    def test_duplicate(self):
        with self.assertRaisesRegex(ValueError, "twice"):
            stress.check([ask(), start(), finish()[0], start(t=3)])

    def test_same_slot(self):
        with self.assertRaisesRegex(ValueError, "two holders"):
            stress.check([ask(), ask("b"), start(), start("b", held="0 11")])

    def test_too_many(self):
        with self.assertRaisesRegex(ValueError, "slot limit"):
            stress.check([ask(), ask("b"), start(), start("b", held="1 11")], slots=1)

    def test_resource_across_lanes(self):
        with self.assertRaisesRegex(ValueError, "overlaps resource"):
            stress.check([ask(resources=["disk"]), ask("b", short=True, resources=["disk"]),
                          start(), start("b", held="2 11")])

    def test_idle(self):
        with self.assertRaisesRegex(ValueError, "idle"):
            stress.check([ask(), start(t=16), *finish(t=17)])

    def test_ineligible_waits_and_shared_slot(self):
        events = [ask(resources=["port"]), start(), ask("b", 2, resources=["port"]),
                  ask("a.1", 3), start("a.1", 4), finish("a.1", 5)[0],
                  *finish(t=20), start("b", 21), *finish("b", 22)]
        self.assertEqual(stress.check(events)["end"], 3)

    def test_stopped_and_killed_waiters(self):
        events = [ask(), dict(kind="stop", job="a", time=1),
                  dict(kind="continue", job="a", time=20), start(t=21),
                  ask("b", 22), dict(kind="kill", job="b", time=23, target="waiter"), *finish(t=24)]
        self.assertEqual(stress.check(events)["kill"], 1)


class Benchmark(unittest.TestCase):
    def test_mix_histogram_and_chains(self):
        args = SimpleNamespace(agents=40, jobs=25, scale=.01, cpu_share=.6, busy_agents=40, mib=650, rate=1000)
        plan = mix.plan(args, random.Random(8))
        self.assertEqual(plan, mix.plan(args, random.Random(8)))
        jobs = [j for chain in plan for j in chain]
        self.assertEqual(sum(j["short"] for j in jobs), 790)
        self.assertEqual(sum(j["expected_code"] for j in jobs), 190)
        self.assertEqual(sum(j["seconds"] > 12 for j in jobs), 7)
        tail = sum(j["seconds"] for j in jobs if j["seconds"] > 12)
        self.assertAlmostEqual(tail / sum(j["seconds"] for j in jobs), .29, delta=.01)
        self.assertTrue(all(.02 <= j["think"] <= .25 and j["mib"] == 650 for j in jobs))
        demand = [sum(j["directory"] == f"work{i}" for j in jobs) for i in range(4)]
        self.assertEqual(demand, [500, 300, 100, 100])
        self.assertTrue(all(len({j["directory"] for j in chain}) == 1 for chain in plan))
        self.assertLess(len({(j["directory"], j["command"]) for j in jobs}), len(jobs))

    def test_mix_guards(self):
        argv = ["bench.py", "--arm", "x=/bin/sh", "--scenario", "mix"]
        for memory, cpu, extra in [
            (None, None, []), (2**34, None, []), (None, 4, []), (2**34, 5, []),
            (None, None, ["--busy-agents", "4", "--pressure-mib", "1"]),
            (2**34, 4, ["--agents", "11"]), (2**34, 4, ["--agents", "41"]),
            (2**34, 4, ["--scale", "nan"]), (2**34, 4, ["--scale", "0"]),
        ]:
            with self.subTest(memory=memory, cpu=cpu, extra=extra), \
                    patch.object(bench, "memory_cap", return_value=memory), \
                    patch.object(bench, "cpu_cap", return_value=cpu), \
                    patch.object(sys, "argv", argv + extra), patch.object(mix, "calibrate") as run, \
                    contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
                bench.main()
            self.assertEqual(error.exception.code, 2)
            run.assert_not_called()

    def test_cpu_cap_uses_tightest_finite_ancestor(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "cpu.max").write_text("max 100000")
            (root / "cpu.cfs_quota_us").write_text("350000")
            (root / "cpu.cfs_period_us").write_text("100000")
            with patch.object(bench, "cgroup_dirs", return_value=[(root, True), (root, False)]):
                self.assertEqual(bench.cpu_cap(), 3.5)
                (root / "cpu.max").write_text("200000 100000")
                self.assertEqual(bench.cpu_cap(), 2)

    def test_mix_scores_failures_and_midrun_pressure(self):
        good = dict(start=0, end=2, code=0, expected="20", checksum="20", timeout=False, directory="a")
        bad = dict(good, end=4, code=1, expected_code=1, directory="b")
        jobs = [good, bad]
        metrics = bench.summary(jobs, 2)
        self.assertEqual(metrics["finished_per_hour"], 900)
        self.assertEqual(metrics["mean"], 3)
        self.assertIsNone(bench.summary([good, dict(bad, code=0)], 2))
        self.assertIsNone(bench.summary([good, dict(bad, checksum=None)], 2))
        boundary = dict(free_percent=45, load=[2, 3, 4])
        result = dict(before=boundary, after=boundary, jobs=jobs, metrics=metrics,
                      samples=[dict(free_percent=11, load=[9, 10, 11])])
        bench.summarize_mix(result)
        self.assertEqual(result["worst_directory"], "b")
        self.assertEqual(metrics["worst_directory_mean"], 4)
        self.assertEqual(metrics["lowest_free_percent"], 11)
        self.assertEqual(metrics["highest_load"], 9)

    def test_serial_limiter_loses_on_the_same_mix(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            limiter = root / "limit.py"
            limiter.write_text("""import fcntl, os, sys
from pathlib import Path
state = Path(os.environ["HEAVY_DIR"])
assert "HEAVY_MAX_LOAD" not in os.environ and "HEAVY_SLOTS" not in os.environ
slots = int((state / "config.toml").read_text().split("=")[1])
lane = int(os.environ["BENCH_AGENT"]) % slots
lock = (state / str(lane)).open("w")
fcntl.flock(lock, fcntl.LOCK_EX)
os.set_inheritable(lock.fileno(), True)
args = sys.argv[2:] if sys.argv[1] == "--short" else sys.argv[1:]
os.execv(args[0], args)
""")
            argv = ["bench.py", "--scenario", "mix", "--agents", "12", "--jobs", "2",
                    "--blocks", "1", "--seed", "4", "--busy-agents", "3", "--mib", "1",
                    "--scale", "0.004", "--pressure-mib", "2"]
            for slots in (1, 4):
                config = root / f"{slots}.toml"
                config.write_text(f"slots = {slots}\n")
                argv += ["--arm", f"s{slots}={limiter},{config}"]
            reading = dict(free_percent=45, load=[2, 3, 4], swap_bytes=0)
            with patch.object(sys, "argv", argv), patch.object(bench, "machine", return_value=reading), \
                    contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(bench.main(), 0)
            block = json.loads(out.getvalue())["blocks"][0]
        plans = []
        for arm in block.values():
            plans.append(sorted((j["agent"], j["seq"], j["short"], j["directory"], j["command"],
                                 j["think"], j["seconds"], j["expected"], j["expected_code"])
                                for j in arm["jobs"]))
            self.assertEqual(len(arm["pressure"]), 2)
            self.assertLess(arm["pressure"][0], arm["pressure"][1])
            self.assertEqual(sum(j["short"] for j in arm["jobs"]), 19)
            self.assertTrue(any(j["code"] == 1 for j in arm["jobs"]))
        self.assertEqual(plans[0], plans[1])
        self.assertEqual(plans[0], plans[2])
        slow, fast = block["s1"]["metrics"], block["s4"]["metrics"]
        self.assertGreater(slow["makespan"], fast["makespan"])
        self.assertGreater(slow["mean"], fast["mean"])
        self.assertLess(slow["finished_per_hour"], fast["finished_per_hour"])

    def test_incomplete_or_failed_block(self):
        good = dict(start=0, end=1, code=0, expected="20", checksum="20", timeout=False)
        self.assertEqual(bench.summary([good], 1)["mean"], 1)
        self.assertIsNone(bench.summary([good], 2))
        for bad in (dict(code=-9), dict(checksum="21"), dict(checksum=None),
                    dict(checksum="20\n20"), dict(timeout=True)):
            self.assertIsNone(bench.summary([{**good, **bad}], 1))

    def test_paired_interval_keeps_blocks_together(self):
        stats = bench.paired(range(2, 12), range(1, 11), random.Random(3), draws=500)
        self.assertEqual(stats["ci98"], [1, 1])
        self.assertGreater(stats["percent_ci98"][0], 5)

    def test_uncapped_memory_refused(self):
        with patch.object(bench, "memory_cap", return_value=None), \
                patch.object(sys, "argv", ["bench.py", "--arm", "x=/bin/sh", "--scenario", "memory"]), \
                contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
            bench.main()
        self.assertEqual(error.exception.code, 2)


class BrokenLimiter(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.fake = self.root / "broken.py"
        self.fake.write_text("import os, sys\n"
                             "if sys.argv[1] == '/bin/sh':\n"
                             "    os.execv('/bin/sh', sys.argv[1:])\n"
                             "sys.exit(0)\n")

    def test_dropped_witness(self):
        args = SimpleNamespace(seed=1, seconds=1, bin=self.fake, peer=None)
        with Children() as children:
            events = stress.run(args, self.root, children)
        with self.assertRaisesRegex(ValueError, "lost job"):
            stress.check(events)

    def test_dropped_work(self):
        args = SimpleNamespace(slots=1, scenario="cpu", agents=1, jobs=1, iterations=10,
                               mib=1, passes=1, timeout=5)
        with Children() as children, patch.object(bench, "machine", return_value={}):
            result = bench.run_arm(args, [sys.executable, str(self.fake)], [[False]], self.root, children)
        self.assertIsNone(result["metrics"])
        self.assertIsNone(result["jobs"][0]["checksum"])

    def test_unlimited_waiter(self):
        with Children() as children, self.assertRaisesRegex(RuntimeError, "while slot held"):
            cost.measure(children, [sys.executable, str(self.fake)], self.root, "handoff", None)
        self.assertFalse(children.live)

    def test_interrupted_group_closes_descendant_pipe(self):
        env = environment(self.root / "state", 1)
        with self.assertRaises(SystemExit), Children() as children:
            proc = children.start(["/bin/sh", "-c", "sleep 10 & printf x; wait"],
                                  self.root, env, stdout=subprocess.PIPE)
            cost.marker(proc)
            reader = os.dup(proc.stdout.fileno())
            self.addCleanup(os.close, reader)
            os.killpg(proc.pid, signal.SIGSTOP)
            os.kill(os.getpid(), signal.SIGTERM)
        self.assertTrue(select.select([reader], [], [], 2)[0])
        self.assertEqual(os.read(reader, 1), b"")


if __name__ == "__main__":
    unittest.main()
