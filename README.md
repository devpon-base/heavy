<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/hero-dark.svg">
  <img src="assets/hero-light.svg" alt="heavy: Porter the walrus lets one waiting command through at a time" width="720">
</picture>

**Run many coding agents on one machine without them running it into the ground.**

[![CI](https://github.com/devpon-base/heavy/actions/workflows/ci.yml/badge.svg)](https://github.com/devpon-base/heavy/actions/workflows/ci.yml)
[![License: MIT or Apache-2.0](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue)](#license)
[![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-orange)](Cargo.toml)
![macOS and Linux](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey)

[Install](#install) · [Use](#use) · [Tell your agents](#tell-your-agents) · [Does it help?](#does-it-help) · [Docs](#documentation)

</div>

Put `heavy` in front of a test suite or a build. It waits for a free slot on the machine, runs the command, and returns the command's own exit code.

```console
$ heavy pnpm build
heavy: all 3 slots busy, waiting (pid 42804 since 11:08:43 in api; ...)
heavy: got slot 1 after 6s
```

One small binary. No daemon, no server, nothing to set up.

## Why

Every coding agent starts test suites as if it had the machine to itself. With ten or twenty agents, the suites overlap, memory runs out and the machine swaps. Tests then fail on timeouts, and the agents run them again.

`heavy` is one queue for all of them:

```mermaid
flowchart LR
  A[agent in api] --> Q
  B[agent in web] --> Q
  C[agent in ios] --> Q
  D[agent in docs] --> Q
  Q{{heavy}} --> N[3 slots for any job]
  Q --> S[1 slot kept for short checks]
  Q -. while the machine has room .-> E[up to 4 extra slots]
```

| What you get | How |
| --- | --- |
| **A few slots for the whole machine** | Four by default, across every project and agent |
| **More when there is room** | Up to four extra, gated on load, memory, idle cores and swapping |
| **Short checks stay quick** | One slot is kept for them, so a typecheck does not wait behind a long suite |
| **Fair between projects** | The next slot goes to the directory that used the slots least in the last hour |
| **One at a time where it matters** | A simulator, a license or a staging database goes to one job only |
| **Crash-proof** | The kernel holds the locks. Kill a job with its `heavy`, and the slot is free again |

## Install

```sh
cargo install --git https://github.com/devpon-base/heavy
```

Needs Rust 1.85 or newer, on macOS or Linux.

## Use

```sh
heavy go test ./...                          # wait for a slot, then run
heavy --short tsc --noEmit                   # at most two minutes, and safe to start twice
heavy --resource staging-db ./e2e.sh         # also wait until no other job uses staging-db
```

See what is going on:

```console
$ heavy --status
slot 0: busy pid 42804 since 11:08:43 in api: go test ./...
slot 1: busy pid 42847 since 11:08:43 in web: pnpm test:e2e
slot 2: busy pid 42952 since 11:08:43 in ios: swift test
slot 3: busy pid 42969 since 11:08:43 in docs: tsc --noEmit
slot 4: free
...
normal: 3 waiting, next 01798862924566531000-932e7e53-42989, may use slots 0 1 2
```

| Command | Shows |
| --- | --- |
| `heavy --status` | who runs in each slot, and who is next |
| `heavy --report [days]` | how long jobs waited and ran |
| `heavy --config` | the limits in force, and where each comes from |
| `heavy --help` | everything else |

<details>
<summary><b>Good to know</b></summary>

- **Scripts can nest.** A `heavy` inside a `heavy` job shares the slot of the job around it, so wrapping a command twice does no harm.
- **A short job that runs over its two minutes** is stopped and runs again as a normal job. When a second start is not safe, it exits with 124.
- **Common checks find the short lane by themselves.** `go test`, `cargo test` and the like go there when their last run was short. Set `auto_short = false` to turn that off.

</details>

## Tell your agents

An agent uses `heavy` when its instructions say so. Add this to your `AGENTS.md` or `CLAUDE.md`:

```markdown
Other agents share this machine. Run every test suite, end-to-end run and
build through `heavy`, as in `heavy go test ./...`. Use `heavy --short` for a
run of at most two minutes that is safe to start twice, such as one test file
or a typecheck. The command may wait for a slot, so start it in the background
when you have other work. Give each command its own `heavy`.
```

> [!TIP]
> If your agent supports hooks that run before a command, deny a bare `go test` or `cargo build` there and name `heavy` in the message. Agents follow a refusal more reliably than an instruction.

## Does it help?

**When the jobs together need more memory than the machine has, yes. When everything fits, it costs time.**

Twelve simulated agents on a virtual machine with 4 CPUs and 6 GiB of memory, `heavy` against no limiter, 98% intervals:

| Your jobs together | Time until all work is done | 95% of the jobs end within |
| --- | ---: | ---: |
| **Need more memory than there is**, 3 workloads | 22% to 53% less in two, no proven difference in one | 60% to 91% less |
| **Need more for a while**, 2 runs | no proven difference, and the average job takes 13% to 80% longer | no proven difference |
| **Fit easily**, 4 runs | 9% to 46% more | 60% to 137% more |

`heavy` adds about 12 ms to the start of a job. When a job ends, the next one starts about 50 ms later. [Benchmarks](docs/benchmarks.md) has every run, the method and the limits.

## Documentation

| Page | What is in it |
| --- | --- |
| [Configuration](docs/configuration.md) | every limit, resources, environment variables |
| [Design](docs/design.md) | how it decides, known limits, alternatives considered |
| [Benchmarks](docs/benchmarks.md) | method, results, how to repeat them |
| [Contributing](CONTRIBUTING.md) | build, test, propose a change |
| [Brand](assets/brand.md) | Porter the walrus, the logo, colours, files to use |
| [Security](SECURITY.md) | report a vulnerability |

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your option. Contributions are accepted under the same terms.
