# Benchmarks

Short answer: `heavy` helps when the jobs together do not fit in memory. When everything fits, it costs time.

## Agents that all want to run at once

Twelve simulated agents in four directories each run twelve jobs, one after the other, with a pause between them. The job lengths follow a day of real agent work: most are short checks, and a few long builds hold a large part of the time. Every job computes a checksum, touches its memory and ends with an expected exit code.

The machine was a virtual machine with 4 CPUs, 6 GiB of memory and 4 GiB of swap. Each scenario ran ten blocks. A block gives every arm the same jobs, in a random arm order. Intervals are 98% bootstrap intervals over the paired blocks.

| Arm | Meaning |
| --- | --- |
| none | no limiter: all twelve agents run at once |
| fixed | the earlier Python version of `heavy`: four slots and one extra |
| heavy | this version with its defaults: four slots and up to four extra |

A percentage below zero means that `heavy` was faster. An interval that contains zero proves no difference either way. These are all the runs that finished, including the ones that show nothing.

Time until all work was done, mean of ten blocks:

| Scenario | none | fixed | heavy | heavy against none | heavy against fixed |
| --- | ---: | ---: | ---: | ---: | ---: |
| Memory short, seed 12 \* | 175 s | 116 s | 101 s | -53% to -24% | -20% to -5% |
| Memory short, seed 22 | 145 s | 97 s | 94 s | -45% to -23% | -8% to +1% |
| Memory short, seed 31 | 99 s | 95 s | 94 s | -17% to +8% | -7% to +7% |
| Memory short, seed 12 | 131 s | 95 s | 89 s | -41% to -22% | -10% to 0% |
| Memory short in bursts, seed 14 | 95 s | 97 s | 91 s | -14% to +8% | -11% to -2% |
| Memory short in bursts, seed 32 | 94 s | 97 s | 95 s | -11% to +15% | -8% to +6% |
| Everything fits, seed 11 \* | 61 s | 82 s | 74 s | +10% to +30% | -13% to -6% |
| Everything fits, seed 33 | 63 s | 86 s | 83 s | +18% to +46% | -6% to +1% |
| Fits, outside load, seed 13 \* | 64 s | 82 s | 75 s | +9% to +28% | -12% to -5% |
| Fits, outside load, seed 34 | 65 s | 88 s | 83 s | +15% to +41% | -11% to 0% |

Mean time from asking to the end of a job:

| Scenario | none | fixed | heavy | heavy against none | heavy against fixed |
| --- | ---: | ---: | ---: | ---: | ---: |
| Memory short, seed 12 \* | 9.4 s | 5.9 s | 4.5 s | -66% to -26% | -34% to -15% |
| Memory short, seed 22 | 7.5 s | 5.1 s | 4.4 s | -48% to -30% | -20% to -5% |
| Memory short, seed 31 | 3.9 s | 4.7 s | 4.4 s | -2% to +26% | -17% to +8% |
| Memory short, seed 12 | 6.5 s | 4.9 s | 4.1 s | -46% to -24% | -21% to -11% |
| Memory short in bursts, seed 14 | 3.3 s | 5.3 s | 4.5 s | +13% to +65% | -18% to -9% |
| Memory short in bursts, seed 32 | 3.0 s | 5.5 s | 4.8 s | +43% to +80% | -21% to -4% |
| Everything fits, seed 11 \* | 1.3 s | 4.2 s | 3.4 s | +149% to +177% | -25% to -17% |
| Everything fits, seed 33 | 1.3 s | 4.1 s | 3.8 s | +178% to +224% | -15% to -2% |
| Fits, outside load, seed 13 \* | 1.3 s | 4.7 s | 3.8 s | +182% to +219% | -22% to -15% |
| Fits, outside load, seed 34 | 1.3 s | 4.6 s | 4.0 s | +199% to +224% | -19% to -7% |

The time that 95% of the jobs stayed under, from asking to the end:

| Scenario | none | fixed | heavy | heavy against none | heavy against fixed |
| --- | ---: | ---: | ---: | ---: | ---: |
| Memory short, seed 12 \* | 57.6 s | 9.8 s | 7.1 s | -91% to -80% | -43% to -11% |
| Memory short, seed 22 | 47.2 s | 7.8 s | 7.0 s | -87% to -83% | -18% to -3% |
| Memory short, seed 31 | 20.8 s | 7.0 s | 7.4 s | -69% to -60% | -12% to +33% |
| Memory short, seed 12 | 40.8 s | 7.8 s | 6.5 s | -87% to -79% | -22% to -11% |
| Memory short in bursts, seed 14 | 8.7 s | 8.2 s | 7.4 s | -32% to +5% | -18% to -1% |
| Memory short in bursts, seed 32 | 8.3 s | 8.8 s | 7.6 s | -20% to +9% | -23% to +1% |
| Everything fits, seed 11 \* | 3.1 s | 6.1 s | 5.3 s | +60% to +86% | -18% to -8% |
| Everything fits, seed 33 | 3.0 s | 6.3 s | 5.6 s | +73% to +98% | -19% to -3% |
| Fits, outside load, seed 13 \* | 3.0 s | 7.6 s | 6.3 s | +89% to +137% | -22% to -11% |
| Fits, outside load, seed 34 | 3.0 s | 7.0 s | 6.5 s | +103% to +132% | -13% to -1% |

\* An earlier build, with the overload hold at 30 seconds. The later runs have it off, as in the defaults. The final code was measured in one run, the second one of seed 12. That run was added after seed 31 had proved nothing, to see whether the first result of seed 12 repeats. The code between the builds changed how nested jobs share a slot, which these scenarios do not use.

The scenarios:

- **Memory short**: jobs of 650 MiB, 7.6 GiB in all. Without a limiter the machine swaps.
- **Memory short in bursts**: jobs of 480 MiB, and something outside `heavy` holds 2 GiB for half of the run. That is 7.6 GiB at the peak and less before and after it.
- **Everything fits**: jobs of 80 MiB and little CPU. All twelve fit, so every wait in a queue is a loss.
- **Fits, outside load**: the same jobs, while something outside `heavy` holds 3.5 GiB for half of the run. It still fits.

What to read from it:

- **Memory short:** in two of three workloads the work ended 22% to 53% sooner (the ends of the intervals of seed 12, which ran twice, and seed 22). The third workload, seed 31, proves no difference in total time. Most of the gain comes from having a limit at all: the fixed version saved 13% to 47% in the same runs. In all four runs, the slowest jobs took far less time: p95 fell by 60% or more.
- **Memory short in bursts:** no proven gain in total time, and the average job took longer.
- **Everything fits:** `heavy` is slower, by 9% to 46% in total time, and the average job takes about three times as long. It cannot know that a job will stay small before it starts.
- **Against the fixed version:** the average job took less time in nine of ten runs. For the total time, the whole interval is below zero in five of ten, once by less than half a percent. Three of the five are the earlier build. With the shipped defaults it is two of seven, so count on shorter waits against the fixed version and not on a shorter day.

So use `heavy` when your jobs can exhaust memory, which is where agents running test suites and builds end up. On a machine that is mostly idle, do not expect a gain. If your jobs are small, raise `slots`.

Limits of this experiment:

- The runs are scaled down to 1.5% of the real job lengths, and the waits inside `heavy` are not. Its fixed delays, such as the 2 seconds before a second extra job, therefore weigh far more here than in daily use.
- The machine has 4 CPUs. Machines with many cores, GPU work and disk-bound jobs were not measured.
- The first attempt at the burst scenario asked for 10.2 GiB, more than memory and swap together. The system killed the benchmark, so it gave no result, and the sizes were lowered.

## The cost of heavy itself

Measured on a busy 18-core Mac, 100 runs each, medians.

| | Python version | heavy |
| --- | ---: | ---: |
| start a job when a slot is free | 73.7 ms | 12.1 ms |
| start a nested job | 124.8 ms | 15.1 ms |
| from the end of a job to the start of the next | 1009 ms | 51 ms |
| memory of 100 waiting processes | 1479 MiB | 192 MiB |
| CPU time of 100 waiting processes in 30 s | 0.6 s | 1.2 s |

The last row is worse: the next job in line looks 20 times a second, which is what makes the hand-off fast. It adds up to 4% of one core for 100 waiters.

## Repeat it

[harness/README.md](../harness/README.md) explains every option. This is the first scenario, without the fixed version:

```sh
python3 harness/bench.py --scenario mix --force --arm heavy=target/release/heavy --agents 12 --jobs 12 --blocks 10 --scale 0.015 --timeout 900 --cpu-share 0.6 --mib 650 --seed 12
python3 harness/cost.py --arm heavy=target/release/heavy
```

The other scenarios change these options:

| Scenario | Options |
| --- | --- |
| Memory short in bursts | `--cpu-share 0.6 --mib 480 --pressure-mib 2000` |
| Everything fits | `--cpu-share 0.13 --mib 80` |
| Fits, outside load | `--cpu-share 0.13 --mib 80 --pressure-mib 3500` |

Run them in a virtual machine that you can lose. Without a limiter the first one uses more memory than the machine has.
