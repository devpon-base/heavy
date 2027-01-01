# heavy

Run many coding agents on one machine without them running it into the ground.

`heavy` is a queue for test suites and builds. Put it in front of a command, and the command waits for a free slot on the machine, runs, and returns its own exit code.

```sh
heavy go test ./...
heavy --short cargo test parser
```

It is one small binary for macOS and Linux. There is no daemon, no server and nothing to set up.

## Why

Every coding agent starts test suites as if it had the machine to itself. With ten or twenty agents in a dozen checkouts, the suites overlap, memory runs out, the machine swaps, and everything slows down together. Tests then fail on timeouts, and the agents run them again.

`heavy` is the one place that sees all of it:

- **A few slots for the whole machine.** Four by default, across every project and agent.
- **More when there is room.** Up to four extra jobs start while load, memory, idle cores and swap activity all say that the machine can take them.
- **Short checks do not wait behind long suites.** One slot is kept for them.
- **Projects share fairly.** The next slot goes to the directory that used the slots least in the last hour.
- **One at a time where it matters.** A simulator, a license or a staging database can be held by one job only.
- **Crash-proof.** The kernel holds the locks. Kill any process at any moment and its slot is free again.

## Install

```sh
cargo install --git https://github.com/devpon-base/heavy
```

You need Rust 1.85 or newer.

## Use

| Command | Effect |
| --- | --- |
| `heavy <command>` | wait for a slot, run, return the command's exit code |
| `heavy --short <command>` | for a job of at most two minutes that is safe to start twice. Past the limit it is stopped and runs again as a normal job, or exits with 124 when a second start is not safe |
| `heavy --resource NAME <command>` | also wait until no other job uses NAME |
| `heavy --status` | who runs in each slot, who is next |
| `heavy --report [days]` | how long jobs waited and ran |
| `heavy --config` | the limits in force and where each comes from |

`heavy --help` explains the rest.

Scripts can nest. A `heavy` inside a `heavy` job shares the slot of the job around it, and its time limit, so wrapping a command twice does no harm.

Common test and lint commands, such as `go test` and `cargo test`, go to the short lane by themselves when their last run was short. To turn that off, set `auto_short = false`.

## Tell your agents

An agent uses `heavy` when its instructions say so. Add this to your `AGENTS.md` or `CLAUDE.md`:

```markdown
Other agents share this machine. Run every test suite, end-to-end run and build through `heavy`, as in
`heavy go test ./...`. Use `heavy --short` for a run of at most two minutes that is safe to start twice,
such as one test file or a typecheck. The command may wait for a slot, so start it in the background
when you have other work. Give each command its own `heavy`.
```

If your agent supports hooks that run before a command, deny a bare `go test` or `cargo build` there and point to `heavy` in the message. Agents follow a refusal more reliably than an instruction.

## Does it help?

When the jobs together need more memory than the machine has, yes. When everything fits, it costs time.

Twelve simulated agents on a virtual machine with 4 CPUs and 6 GiB of memory, 98% intervals, `heavy` against no limiter:

| | Time until all work is done | 95% of the jobs end within |
| --- | ---: | ---: |
| Memory short, 4 runs | 22% to 53% less in three runs, no proven difference in one | 60% to 91% less |
| Memory short in bursts, 2 runs | no proven difference, and the average job takes 13% to 80% longer | no proven difference |
| Everything fits, 4 runs | 9% to 46% more | 60% to 137% more |

`heavy` adds about 8 ms to the start of a job. When a job ends, the next one starts about 50 ms later. [Benchmarks](docs/benchmarks.md) has every run, the method and the limits.

## Documentation

- [Configuration](docs/configuration.md): every limit, resources, environment variables
- [Design](docs/design.md): how it decides, known limits, alternatives considered
- [Benchmarks](docs/benchmarks.md): method, results, how to repeat them
- [Contributing](CONTRIBUTING.md) and [security](SECURITY.md)

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. Contributions are accepted under the same terms.
