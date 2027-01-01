# Configuration

`heavy` works with no configuration. To change a value, write `config.toml` in the state directory, which is `~/.agents/heavy` unless `HEAVY_DIR` names another. Print the values in force, and where each one comes from, with:

```sh
heavy --config
```

It exits with status 2 when something in the file is wrong, an unknown key included. A wrong file never stops a job. `heavy` prints what is wrong before each job, uses every value that is right, and takes the default for the others. A wrong `extra` table opens no extra slot. A file that is not valid TOML is not used at all.

All waiters on a machine must read the same values. Give every user of one queue the same `HEAVY_DIR`, and change limits in the file instead of in the environment of one shell.

## Every key

The values below are the defaults.

```toml
# Base slots. The last one is kept for short jobs.
slots = 4

# A short job that runs longer than this is stopped and starts again as a normal job.
short_seconds = 120

# Send a check that may start twice to the short lane when its last run was short.
auto_short = true

# Programs that start another program. heavy looks behind them for the real command.
wrappers = ["env", "nice", "timeout", "gtimeout"]

# With a variable of such a name set, a check never goes to the short lane unasked:
# a stopped test could leave data in a database that outlives it.
never_restart_env = '(DSN|DATABASE_URL|INTEGRATION)$'

# The least time between two starts in the second and later extra slots.
settle_seconds = 2

# A job that just started is counted as if it used this much already. The amounts
# fall in a straight line to zero over `seconds`.
[ramp]
seconds = 10
cores = 1
memory_percent = 2

# While the machine is overloaded, a free slot can stay closed for up to `hold_seconds`.
# The hold applies only while at least `floor` slots are busy. Zero, the default, turns it off.
[overload]
load_per_core = 4.0
min_free_percent = 10
hold_seconds = 0
floor = 2

# One entry per extra slot. An extra job starts only when the machine meets the limits
# of its own entry and of every entry above it.
[[extra]]
load_per_core = 2.0
min_free_percent = 30

[[extra]]
load_per_core = 1.67
min_free_percent = 45
min_idle_share = 0.28
max_swap_in_kib_per_second = 1600

[[extra]]
load_per_core = 1.33
min_free_percent = 50
min_idle_share = 0.33
max_swap_in_kib_per_second = 1600

[[extra]]
load_per_core = 1.0
min_free_percent = 55
min_idle_share = 0.39
max_swap_in_kib_per_second = 1600
```

An entry without `min_idle_share` or `max_swap_in_kib_per_second` has no such limit, so set both on every entry after the first. `extra` can also be a number from 0 to 4. It keeps that many entries of the built-in table, so `extra = 0` leaves only the base slots.

## Resources

A resource is something only one job may use at a time, such as a license, a device or a fixed port. Name it on the command line:

```sh
heavy --resource staging-db ./e2e.sh
```

Or let `heavy` recognize the jobs that need it. The strings are compared without regard to case with the whole command line, and with the text of a script that the command runs:

```toml
[resource.ios-simulator]
match = ["xcodebuild test", "simctl boot"]
```

`heavy` reads the first 256 KiB of a script that the command names, seen from the current directory. A script can also name what it needs in a comment:

```sh
# heavy: resource=staging-db
```

A name has lowercase letters, digits and hyphens. One resource, `unity`, is built in and matches `-batchmode`, because two Unity editors in batch mode can exhaust the memory of a workstation. To turn it off, write `[resource.unity]` with `match = []`.

A job holds all its resources for its whole run. A job inside it that needs a second resource waits for it only when the name sorts after the ones already held, so that no two jobs can wait for each other. Otherwise it takes the resource if it is free, and exits with status 125 if it is not. To avoid that, name every resource on the outermost `heavy`.

 When only one step needs a resource, name it at that step, from inside the job. The step then gives it back when it ends:

```sh
heavy ./ui-tests.sh

# in ui-tests.sh
heavy --resource simulator-boot xcrun simctl bootstatus "$device" -b
xcodebuild test ...
```

Name a resource at the same level in every job that uses it. A step inside a job does not wait in line, so it goes before a job that names the same resource on the outermost `heavy`.

## Checks that may start twice

The short lane stops a job that runs too long and starts it again. `heavy` sends a job there without `--short` only when its last run passed in half the limit and the command matches a restartable pattern. Common Go, Rust, TypeScript, Python and Swift checks are built in. Add your own:

```toml
[[restartable]]
run = 'make lint\b'
unless = '\s--fix\b'
```

`run` must match whole words at the start of the command, after any wrapper. The entry does not apply when `unless` matches. List only commands that write nothing but caches and build output.

A check that passed in under a minute and then needs more than two is stopped and starts again. If your tests leave data behind when they are stopped, set `auto_short = false`. Then only `--short` uses the short lane.

## Environment variables

These win over the file.

| Variable | Meaning |
| --- | --- |
| `HEAVY_DIR` | the state directory, as an absolute path |
| `HEAVY_SLOTS` | `slots` |
| `HEAVY_SHORT_SECONDS` | `short_seconds` |
| `HEAVY_MAX_LOAD` | the absolute 1-minute load below which the first extra slot opens. 0 closes every extra slot |
| `HEAVY_MIN_FREE` | the free memory percentage from which the first extra slot opens |

`heavy` sets `HEAVY_HELD`, `HEAVY_LENDER` and `HEAVY_RESOURCES` for the jobs it runs. They tell a nested `heavy` which job it is part of. Do not set them yourself.
