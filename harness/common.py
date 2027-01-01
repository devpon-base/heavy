"""Shared process isolation and measurements for the command-line experiments."""

import argparse
import contextlib
import math
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time


def positive(value):
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("expected a positive integer")
    return number


def binary(path):
    path = Path(path).resolve(strict=True)
    if not path.is_file():
        raise ValueError(f"not a file: {path}")
    return ([sys.executable] if path.suffix == ".py" else []) + [str(path)]


def arms(values):
    result = {}
    for value in values:
        name, sep, path = value.partition("=")
        if not name or not sep or name == "none" or name in result:
            raise ValueError("use unique NAME=PATH arms ('none' is reserved)")
        result[name] = binary(path)
    return result


def environment(directory, slots=None):
    directory.mkdir(exist_ok=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("HEAVY_")}
    env["HEAVY_DIR"] = str(directory.resolve())
    if slots is not None:
        env.update(HEAVY_SLOTS=str(slots), HEAVY_MAX_LOAD="0", HEAVY_SHORT_SECONDS="120")
    return env


def percentile(values, fraction):
    return sorted(values)[max(0, math.ceil(len(values) * fraction) - 1)]


def interrupt(signum, frame):
    raise SystemExit(128 + signum)


class Children:
    """Own one session per command, including descendants of a failed limiter."""

    def __enter__(self):
        self.live = set()
        self.signals = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
        self.old = {sig: signal.signal(sig, interrupt) for sig in self.signals}
        self.reader, self.writer = os.pipe()
        os.set_blocking(self.writer, False)
        self.wakeup = signal.set_wakeup_fd(self.writer)
        self.handler = signal.signal(signal.SIGCHLD, lambda *_: None)
        return self

    def start(self, cmd, cwd, env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL):
        # Defer interruption until ownership is recorded, without masking child signals.
        pending = []
        for sig in self.signals:
            signal.signal(sig, lambda s, _: pending.append(s))
        try:
            p = subprocess.Popen(cmd, cwd=cwd, env=env, start_new_session=True,
                                 stdin=stdin, stdout=stdout, stderr=subprocess.DEVNULL)
            self.live.add(p)
        finally:
            for sig in self.signals:
                signal.signal(sig, interrupt)
        if pending:
            interrupt(pending[0], None)
        return p

    def pause(self, seconds):
        if select.select([self.reader], [], [], max(0, seconds))[0]:
            os.read(self.reader, 4096)

    def finished(self, p):
        if hasattr(os, "waitid"):
            flags = os.WNOHANG | os.WNOWAIT | os.WEXITED
            info = os.waitid(os.P_PID, p.pid, flags)
            return info is not None and info.si_code in (os.CLD_EXITED, os.CLD_KILLED, os.CLD_DUMPED)
        return p.poll() is not None

    def stop(self, p):
        if p not in self.live:
            return p.returncode
        # One signal can miss a process that is being forked, so repeat it until the group is empty.
        give_up = time.monotonic() + 5
        while True:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except ProcessLookupError:
                break
            except PermissionError:
                # Darwin reports EPERM while only processes that end or wait to be reaped remain.
                if sys.platform != "darwin":
                    raise
            if time.monotonic() > give_up:
                raise TimeoutError(f"process group {p.pid} did not end")
            p.poll()
            time.sleep(.002)
        p.wait()
        self.live.remove(p)
        for stream in (p.stdin, p.stdout):
            if stream:
                stream.close()
        return p.returncode

    def wait(self, p, timeout=15):
        deadline = time.monotonic() + timeout
        while not self.finished(p):
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError(f"process {p.pid} timed out")
            self.pause(left)
        code = self.stop(p)
        if code:
            raise RuntimeError(f"process {p.pid} exited {code}")

    def __exit__(self, *_):
        for sig in self.signals:
            signal.signal(sig, signal.SIG_IGN)
        for p in list(self.live):
            self.stop(p)
        signal.signal(signal.SIGCHLD, self.handler)
        signal.set_wakeup_fd(self.wakeup)
        os.close(self.reader)
        os.close(self.writer)
        for sig, handler in self.old.items():
            signal.signal(sig, handler)
