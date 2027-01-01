# Checking a job limiter

Run these commands from the repository root with Python 3.9 or newer on macOS
or Linux. They need only the standard library. Replace the example paths with
executables or Python scripts. Each experiment creates its own temporary
`HEAVY_DIR` and removes inherited limiter settings. The tools start each
command in a new process group and clean up on exit, interrupt, HUP or TERM.
Use TERM for timeouts. KILL gives the driver no chance to clean up. Use
limiters that keep the workload in the same process group.

## B. Stress and replay

```sh
python3 harness/stress.py --bin ./heavy --peer ./other-heavy --seed 42 --seconds 60 --history run.json
python3 harness/stress.py --check run.json
```

Omit `--peer` for a single implementation. With two, both see the same queue.
The seed selects the proposed starts and faults. Timing changes which jobs
are still available to signal. Save the history to replay the exact checks
without starting processes. Histories and benchmark JSON can contain local
executable paths. Review them before sharing.

The driver varies the lane, working directory and nesting up to four levels.
Some children keep the holder environment. Others clear the holder, lender
and resource variables while keeping the queue location. A job starts up
to two children at once. A second clear under a borrower can hide its slot, so
the workload avoids that case. The driver suspends and resumes waiters and
kills whole groups, including active holders. It allows 30 seconds to drain
after the last start.

Each witness records its own start, end and reported holder. The checker
compares those intervals with the driver's submissions, kills and exits.
Unrelated jobs cannot share a slot, even if both claim the same holder.
Requests for the same resource cannot overlap. A nested job asks only for a
name that sorts after those around it, because any other can be refused.
A limiter rejecting the resource flag with usage error 2 still gets normal
lane tests with the built-in batch flag. The tool announces skipped coverage.

Two slots serve normal work and one is reserved for short work. Short work
can use spare normal slots. The extra slot and overload delay are disabled.
An idle slot fails after 15 seconds with the same eligible waiter, excluding
suspension, unavailable resources and children sharing their parent's slot.
The jobs are short enough that a restart would be unexpected. Every second
start fails. This experiment does not test legitimate cuts, hidden process
trees, killing only the wrapper, or behavior under an overload hold. It
observes witness lifetimes, so it can miss overlap outside those lifetimes.

## C. Compare closed-loop workloads

```sh
python3 harness/bench.py --arm old=./old-heavy --arm new=./heavy --scenario cpu > cpu.json
python3 harness/bench.py --arm old=./old-heavy --arm new=./heavy --scenario light > light.json
python3 harness/bench.py --arm old=./old-heavy --arm new=./heavy --scenario memory --mib 640 > memory.json
```

Choose the guest limits, job sizes, metrics and expected outcome before
running. For example, try a two-core disposable guest with 2 GiB of memory.
The memory case requires a visible finite Linux cgroup memory limit.
Use `--force` only after independently checking containment, for example in
a dedicated VM. The detector cannot tell whether the limit is sensible.
Leave room for the OS. A guest can run out of memory and kill the driver.

These scenarios support up to four agents. Each submits a single-threaded
job, waits for exit, then thinks for `--think` seconds. Set `--jobs` per agent and
`--slots` for the limiter. Each block shuffles the unlimited arm (`none`)
and the supplied arms. All get the same job lists and fresh queues.
By default these scenarios use three slots with extras disabled.
The CPU case sums squares over `--iterations`
integers. Memory jobs update one byte per 4 KiB for `--passes` passes.
Light jobs combine allocation, CPU and sleep, with roughly one in five jobs
using the short lane and 22/64 of the iterations. These proportions scale
the work. Actual runtimes depend on the machine.

JSON records the order, each job's elapsed start and end, checksum, exit,
timeout, and load and swap at arm boundaries. A missing or incorrect result,
timeout or unexpected exit invalidates the block, suppresses comparison and exits
nonzero. The table on stderr averages block makespan, mean submission-to-exit
time, within-block p95 and successful jobs per elapsed hour. Positive
differences mean longer times or higher throughput for the compared arm.
With at least ten blocks the tool resamples whole pairs 10,000
times and reports the 1st and 99th percentiles of the mean difference and
its percentage of the resampled reference mean.

A speedup needs the upper bound below zero on the chosen metric. To rule
out a slowdown above 5% against the old limiter, check the upper percentage
bound against 5%. Report losses too. A queue can improve mean time under
CPU contention while increasing makespan. Light jobs often expose startup
cost. Repeated page touches can favor limiting concurrency more than real
work does. Boundary samples can miss spikes. Small samples, shared load and
choosing the best metric after seeing results weaken any confidence claim.

## G. Compare policies with a queue of agents

For a small host smoke test, use three busy agents and nine that only sleep.
The maximum payload is 256 MiB including the temporary 64 MiB allocation.

```sh
python3 harness/bench.py --scenario mix --arm old=./old-heavy --agents 12 --jobs 3 --blocks 1 --busy-agents 3 --mib 64 --pressure-mib 64 --scale 0.003 --seed 1 > smoke.json
```

For the full mix, use an isolated guest. For example, give a Linux cgroup
four CPUs and 16 GiB for the following comparison. Supply two valid config
files for the same binary, one with extras disabled and one with them enabled.

```sh
python3 harness/bench.py --scenario mix --arm old=./old-heavy --arm base=./heavy,base.toml --arm extra=./heavy,extra.toml --agents 12 --jobs 12 --blocks 10 --scale 0.01 --pressure-mib 1024 > mix.json
```

Any scenario accepts `--arm NAME=PATH[,CONFIG]`. The driver reads each
file once and copies its bytes to that arm's fresh `HEAVY_DIR/config.toml`
in every block. Configured arms and all mix arms use the limiter's own
defaults for unspecified settings. An explicit `--slots` overrides the
slot count across arms. Verify configs with the limiter first. The driver
cannot tell whether a binary ignored a file or fell back to defaults.

Mix runs 12 to 40 agents, by default 12 agents with 12 jobs each. The
unlimited arm can run one busy thread per agent. Each busy job touches
and holds `--mib` MiB (default 650). Peak payload is busy agents times
MiB per job plus `--pressure-mib`. The example peaks at 12 worker threads
and 8,824 MiB, excluding interpreters, wrappers and driver overhead.
Above four busy workers the driver requires a visible Linux cgroup CPU
quota of at most four cores and a finite memory limit. Above 2,600 MiB
it requires a memory limit even with fewer workers. Use `--force` only
in a separately contained guest. A quota limits CPU time, and can still
allow bursts. Use `--busy-agents` for smoke tests only. Other agents
allocate no job payload and sleep for the service time.

### How the plan is made

The following rounded histogram comes from a 24-hour sample of 5,555
attempts. Each row represents a duration bucket by its rounded mean
service time in seconds. Weights are attempts per thousand, adjusted
for rounding to give 79% short requests. The last bucket combines all
normal runs over 20 minutes. It accounts for about 29% of the work.

| Short seconds | Weight | Normal seconds | Weight |
| ---: | ---: | ---: | ---: |
| 2 | 130 | 2 | 9 |
| 10 | 185 | 10 | 20 |
| 22 | 152 | 22 | 26 |
| 43 | 161 | 45 | 45 |
| 74 | 94 | 75 | 25 |
| 109 | 68 | 106 | 17 |
| | | 185 | 38 |
| | | 446 | 17 |
| | | 819 | 6 |
| | | 3000 | 7 |

Each block rounds the short count, samples evenly spaced quantiles with
a random offset in each lane, then shuffles jobs. Small blocks can miss
the tail. Agents stay in one of four directories. Each group of ten
assigns five, three, one and one agents, in that order for any remainder,
then shuffles the assignments. A local synthetic `./pytest` command runs
`unit` for jobs up to 60 original seconds and `suite` for longer jobs.
It needs no installed test runner. Per-job parameters travel in the
environment so the same working directory and arguments recur. A limiter
can learn from prior completions and change the actual lane.

Each agent waits for exit before thinking for a uniform 2 to 25 seconds.
`--scale` multiplies both service and think time. At 0.01 a 3000-second
job targets 30 seconds. One CPU calibration per invocation sets a fixed
iteration count for each busy job. It alternates counted work with sleep so
that a job uses `--cpu-share` of a core on average, 0.6 by default. To model
a machine with more cores than the guest, scale the share down: 0.6 core of
18 is the same part of the machine as 0.13 of 4. Contention slows the work.
Memory allocation, process startup, polling and limiter thresholds stay
at real speed. Increase `--timeout` from 110 seconds when a request can
spend longer waiting and running. All arms get the same chains, including
19% planned failures. Those jobs must finish the work, write the correct
checksum and exit 1. They count toward elapsed and latency metrics. Only
successful exits earn throughput credit.

### Reading a mix result

The optional outside allocation touches one byte per 4 KiB after a quarter
of the jobs finish and releases the mapping after three quarters. The JSON
`pressure` array gives the two times relative to arm start. These points
follow progress, so faster arms face a shorter squeeze. Allocating in the
driver can delay observing exits. The pages are compressible.

The table adds the largest directory mean request time in seconds, averaged
over blocks, and the lowest free percentage and highest one-minute load
seen across blocks. JSON includes each directory mean and the worst name,
plus memory, swap and load samples roughly every 250 ms and at pressure
changes. Linux uses MemAvailable divided by MemTotal. macOS uses the
limiter's proxy, the share of free, active and inactive pages combined.
These are host signals, which can miss guest pressure and short spikes.
Load also carries over from earlier arms. Check the raw readings before
attributing a change to policy.

The mix preserves rounded marginals. It cannot reproduce correlations
between commands, durations and failures, production arrivals, real
compiler memory bursts or the effects of unscaled cut and retry timers.
Report the paired intervals for makespan and mean against the baseline
and check the 5% regression bound in every scenario. One smoke block
only checks that the experiment runs.

## D. Measure overhead

```sh
python3 harness/cost.py --arm old=./old-heavy --arm new=./heavy
python3 harness/cost.py --bin ./heavy --runs 3 --waiters 4 --seconds 2
```

The full run shuffles arm order for each repetition. It times 200 plain
and 200 nested invocations of `true`, then measures 100 queued processes
for 60 seconds and times 200 hand-offs. The queued processes come from four
directories and wait while the three normal slots are busy and the short slot
is free, as in daily use. Startup includes process launch
and exit. The waiter test uses the shared queue's published ticket names
to exclude startup, admitting at most four new waiters per batch. It sums
CPU time over the interval and reports the final sum of macOS physical
footprints or Linux proportional set sizes (PSS). Only the waiting limiter
processes are sampled. These memory metrics differ across systems.

Hand-off timing starts at the holder's last output just before exit and
ends at the waiter's first output. It includes shell startup, scheduling
and pipe latency. Releasing just after the waiter queues can consistently
hit the slow part of a polling cycle. Randomly timed releases can produce
a different average.

## Check the instruments

```sh
python3 harness/test_harness.py -v
```

The tests feed invalid histories to the checker, run a fake limiter that
drops jobs or bypasses the queue, and check cleanup with a stopped child
group. They also verify failure accounting, the resource guards and pairing.
The same fake limiter runs the same mix with one and four slots. With one
slot it must take longer, raise mean latency and finish fewer jobs per hour.
A passing self-test establishes that these faults are detectable. It gives
no evidence about a particular limiter until you run the experiments.
