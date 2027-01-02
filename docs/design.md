# Design

This document explains how `heavy` decides and why it is built this way. Read [configuration.md](configuration.md) for the values.

## The problem

One developer machine now runs many coding agents. Each agent starts test suites and builds as if it owned the machine. Nobody sees the total. When too many run at once they fight over memory, the machine swaps, and every suite gets slower, often slow enough to hit its own timeouts.

A fixed limit on parallel jobs prevents that, and it wastes the machine when the jobs are light. So `heavy` has two parts: a small number of base slots that are always open, and extra slots that open only while the machine has room.

## No daemon

Every `heavy` process is equal. There is no server to install, start, upgrade or find dead. All state is files in one directory:

| File | Purpose |
| --- | --- |
| `slot-N.lock` | an advisory lock held by the `heavy` that runs a job in slot N. The text names the holder |
| `slot-N.lock.loan` | the lock of a nested job that borrows slot N |
| `slot-extra.lock` | lets one extra job start at a time, and records when the last one did |
| `NAME.lock` | the lock of a resource |
| `queue/`, `queue-short/`, `queue-NAME/` | one ticket per waiter, named by arrival time, directory and process |
| `log.jsonl` | one line per finished job |

Locks come from `flock`. The kernel frees them when a process ends for any reason, `kill -9` and a crash included, so a slot cannot leak. That rules out the token pools of a jobserver, where a killed client takes its token with it.

Waiters poll. The next in line looks every 50 ms and all others once a second. A daemon could wake them sooner, and would need its own recovery.

## One pure decision

Each pass of the waiting loop takes one look at the files and at the machine, then calls `decide(view, me, policy)`. That function touches no file, clock or process. It returns what to try or how long to wait. This is what makes the rules testable: `tests/simulator.rs` runs many waiters through random schedules, some with stale looks, and checks that no slot is used twice and none stays idle while someone may use it.

| Module | Responsibility |
| --- | --- |
| `cli`, `config` | read arguments, environment and file |
| `classify` | find the program in a command line, its resources, and whether it may start twice |
| `place` | find out whether this process runs inside another job |
| `policy` | every rule, as pure functions |
| `store` | every file under `HEAVY_DIR` |
| `acquire` | the loop: look, decide, take |
| `run` | start the job, forward signals, stop a short job that runs over |
| `journal`, `status` | the log, the report and the status output |
| `sys` | every system call |

## Who goes next

**Lanes.** A job is normal or short. Short jobs have one slot that no normal job can take, so a typecheck does not wait behind an hour of end-to-end tests. Short jobs run in arrival order, and use a normal slot when no normal job waits for it.

**Fairness.** A free normal slot goes to the working directory that used the normal slots least in the last hour. One directory with twenty agents therefore cannot starve a directory with one. A job that waited four hours goes first regardless.

**Disagreement.** Waiters compute the turn on their own, and can disagree, for example when a sandbox denies one of them the log. A slot that stays free for 4.5 seconds goes to the oldest waiter. After 8.5 seconds anyone may take it.

## When extra slots open

The next extra job has a rank: one more than the number of extra jobs running now. Each rank asks for more room than the one before, in four readings: the 1-minute load, free memory, idle cores and the rate at which pages come back from swap. Rank 2 and above also follow these rules:

- All four readings must exist. What cannot be measured counts as no room.
- A job that started a moment ago has not used its memory yet. For ten seconds `heavy` counts a falling share of one core and 2% of memory as taken by it.
- Two such starts are at least two seconds apart across the machine, and the readings are checked again under one lock just before the start.

Nothing is stopped when the room goes away. The extra jobs run to their end and no new one starts.

The swap rule uses the rate, not the amount. Swap in use stays high for hours after the pressure ended, while pages being read back mean that programs are waiting for memory now.

**Overload hold.** Off by default. With `overload.hold_seconds` set, a free base slot stays closed for that long when load or memory is far past the limits because of work outside `heavy`. The bound matters. An outside program that never stops must not stop the queue. It is off because it showed no proven effect, good or bad, in the two [benchmarks](benchmarks.md) that run short of memory. Those benchmarks shorten the jobs and not the hold, so they say little about a hold during long builds. Turn it on if programs outside `heavy` overload your machine.

## Jobs inside jobs

A script that runs under `heavy` may call `heavy` again. If the inner call waited for a slot of its own, the outer job would hold one slot while waiting for a second, and enough such jobs would block each other forever. So a nested job shares the slot of the job around it.

Some programs clear the environment of what they start. `heavy` then finds the outer job through the process tree, and the nested jobs borrow its slot one at a time. A job inside a step that holds a resource does not wait for that, because the borrower may be waiting for the resource.

Resources follow the same idea. A job takes its slot and every resource it needs in one attempt or takes none, so no job waits while it holds a lock that another needs. A nested job that needs a resource held by a job around it uses it. When it needs a second one, it waits only if the name sorts after all names already held, which rules out a circle. It also stands in no line. It takes the resource as soon as it is free, because a job ahead of it in the line may be waiting for the very slot it runs in.

## Known limits

- **Your processes are yours to stop.** INT, TERM, HUP, QUIT, USR1 and USR2 sent to `heavy` go to the job's own process, as in a shell. When INT, TERM, HUP, USR1 or USR2 ends the job, `heavy` ends by the same signal. A shell shows that as 128 plus its number, and a program that starts `heavy` sees the signal itself. What that process leaves running in the background is no longer counted, and its slot is free.
- **A job can hide from its own stop.** A short job over its limit is stopped with everything it started. A process that the job starts while it is being stopped, in a process group of its own, can escape that and run beside the second start. So can a worker that it detached before the limit, such as a build daemon: `heavy` cannot tell whose it is. Use `--short` only for a job that may start beside what its first run left.
- **A signal to the whole process group reaches the job twice.** The job gets its own and the one that `heavy` forwards. Linux says when a signal came from the terminal, so Ctrl+C arrives once there. macOS does not.
- **Nested jobs pass the line of a resource.** A job that names a resource on the outermost `heavy` gets it only when the resource and a slot are free at the same moment. While nested jobs keep asking for the same resource, it can wait for as long as they do. Name a resource at the same level in every job that uses it.
- **A step that lost its parent is known by its env only.** A terminal multiplexer or a daemon can start a step outside the process tree of its job. When such a step, or one below it, also clears all `HEAVY_` variables, nothing tells `heavy` which job it is part of, and it waits for a slot like a new job. If the job around it waits for that step and no other slot comes free, both wait for good. Keep the variables in such a step.
- **The line of a resource goes by arrival.** A job that is first in it and still waits for a slot, or for a second resource, keeps later jobs out, also short ones that could start.
- **The log grows.** `heavy` never cuts `log.jsonl`. You can delete or rotate it at any time. Fairness and the short lane then start to learn again.
- **Do not delete the lock files while jobs run.** A new file is a new lock, and two jobs would then share a slot. To start over, stop all jobs first.
- **Cooperative.** A program started without `heavy` is not limited. Its load is seen, and it is never stopped.
- **Light work can be slower.** When all jobs together fit on the machine, no limiter at all finishes sooner. See [benchmarks.md](benchmarks.md).
- **Killing only the wrapper.** If someone sends `kill -9` to `heavy` alone, its slot frees while its job still runs. Kill the process group instead. The signals named above go to the job. Any other one that ends a process, such as ALRM, has the same effect as `kill -9`.
- **The machine is the unit.** Jobs do not declare CPU or memory needs. `heavy` reads the total and does not predict the peak of a single job.
- **Fairness goes by the name of the working directory.** Two worktrees with different names are two directories, and two projects that both run from a folder called `web` count as one.
- **Free memory on macOS is an estimate.** It is the percentage that `memory_pressure` prints, which counts pages in use that the system could reclaim. The swap rate covers what it misses, from the second extra slot on.
- **Readings lag.** The 1-minute load needs time to rise and fall. The settle time and the ramp exist to cover that.
- **Containers.** Inside a container, load, idle cores and memory are those of the host or virtual machine, not of the container's own quota.
- **Local file systems only.** `flock` on a network share is not reliable enough to depend on.
- **macOS and Linux only.**

## Alternatives considered

| Approach | Why not here |
| --- | --- |
| A daemon with a socket | one more process to supervise, and a single point of failure, to save at most a second per hand-off |
| A jobserver, as in GNU make and Ninja | one pool across tools, but a client killed with `kill -9` never returns its token |
| `nice` or cgroups only | they divide the CPU and do not stop ten suites from filling the memory together |
| Suspending jobs when memory runs short, as `parallel --memsuspend` does | a suspended test hits its timeouts, and its memory has to move to swap to help anyone |
| Jobs that declare their needs, as in Bazel | agents start arbitrary commands, and nobody knows their peak in advance |
