# Contributing

`heavy` and its tests are Rust, and you need version 1.85 or newer. The experiments in `harness/` are Python 3.9 on purpose: they check the binary from outside and share no code with it, and nothing in them ships. You need Python only to run those.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs the same commands on macOS and Linux.

## Before you change a rule

Scheduling rules live in `src/policy/` and are pure functions. Add a test there for the case you have in mind, and run `cargo test --test simulator`, which drives many waiters through random schedules.

A change that claims better performance needs a measurement from `harness/bench.py` against the previous version, with at least ten blocks. Report the scenarios that got worse too. [harness/README.md](harness/README.md) explains how to run it without harming the machine you work on.

## The files are an interface

Several versions of `heavy` can wait in one queue, because agents keep running while the binary is replaced. The names and the text of the files in `HEAVY_DIR` must stay readable to the previous release. Run the mixed-version check after any change to `src/store/`:

```sh
python3 harness/stress.py --bin ./target/release/heavy --peer ./previous-heavy --seconds 60
```

## Style

Keep comments for what the code cannot say. Write commit messages as `type(scope): change`.
