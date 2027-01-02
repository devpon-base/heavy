//! Turns the arguments into a `Command`.

use std::ffi::OsString;

use crate::model::{Lane, ResourceName};

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Run { lane: Lane, resources: Vec<ResourceName>, argv: Vec<OsString> },
    Status,
    Report { days: u32 },
    Config,
    Version,
    Help,
}

pub const USAGE: &str = "\
Usage: heavy [--short] [--resource NAME]... [--] <command> [args...]
       heavy --status
       heavy --report [days]
       heavy --config
       heavy --version | --help";

pub const HELP: &str = "\
Run a test suite, e2e pack or build in one of a few machine-wide slots.

Every job on the machine that starts through heavy waits for a free slot, then runs with its own
exit code. The suites that run, run at full speed, instead of all of them thrashing at once.

Options:
  --short           For a job of at most 2 minutes that is safe to start twice, such as one test
                    file or a typecheck. One slot is kept for such jobs. Past the limit the job is
                    stopped, then queues and runs again as a normal job. It exits 124 instead when
                    a second start is not safe: its stdin is a pipe or file it may have read, or a
                    sandbox keeps heavy from stopping all of it.
  --resource NAME   Run while no other job uses NAME, in either lane. Repeat it for more than one.
                    A command or script that holds a configured match string needs no flag, and
                    neither does a script with a line `heavy: resource=NAME`.
  --status          The state of each slot, then each queue and each resource in use.
  --report [days]   Waits and run times per lane, and waits per resource (default 7 days).
  --config          The values in force and where each comes from. Exits 2 when the file is invalid.

Queue:
  A normal slot goes to the directory that used the normal slots least in the last hour, unless a
  job waited for 4 hours. Short jobs run in arrival order.
  Up to 16 more jobs run in extra slots, short jobs first, while the next one fits: its last runs
  say what memory it needs, and that must be left beside what the running jobs will still take,
  with a core idle and little swapping. No running job is stopped when the room goes away.
  Limits of your own in config.toml replace this rule.
  A check that is safe to start twice goes to the short lane without --short when its last run
  passed and none of its last five took more than half the limit.

Nesting:
  A heavy started inside a heavy job shares that job's slot. When the job cleared HEAVY_HELD from
  its env, its nested jobs borrow the slot one at a time, in arrival order. Keep HEAVY_LENDER
  and HEAVY_RESOURCES in a sandbox that hides the process tree: without them, a nested job can wait
  behind the job it is part of.

Files:
  $HEAVY_DIR/config.toml    slots, limits, resources and restartable checks
  $HEAVY_DIR/log.jsonl      one line per job: times, lane, slot, load, memory, no arguments

Environment:
  HEAVY_DIR             where the locks, queues, log and configuration live (default ~/.agents/heavy)
  HEAVY_SLOTS           base slots, of which the last is kept for short jobs (default 4)
  HEAVY_SHORT_SECONDS   the limit of a short job (default 120)
  HEAVY_MAX_LOAD        the 1-minute load below which the first extra slot opens (default 2 per
                        core). 0 closes every extra slot
  HEAVY_MIN_FREE        the free memory percentage from which it opens (default 30)

Exit codes:
  the command's own, or 128 plus the signal that ended it
  127  the command was not found
  126  the command cannot be executed
  125  the job cannot queue, as on a full disk, or waiting for its resource could deadlock
  124  a short job ran over its limit and cannot start again
  2    wrong usage, or an invalid configuration file with --config";

fn text_of(word: &OsString) -> Option<&str> {
    word.to_str()
}

/// Reads the arguments after the program's name. The error is what to tell the user.
///
/// ```
/// use heavy::cli::{Command, parse};
/// use heavy::model::Lane;
/// let command = parse(["--short", "go", "test"].map(Into::into).to_vec()).unwrap();
/// assert_eq!(command, Command::Run { lane: Lane::Short, resources: vec![], argv: vec!["go".into(), "test".into()] });
/// ```
pub fn parse(args: Vec<OsString>) -> Result<Command, String> {
    let alone = |command: Command, name: &str| match args.len() {
        1 => Ok(command),
        _ => Err(format!("{name} takes nothing after it")),
    };
    match args.first().and_then(text_of) {
        Some("--status") => return alone(Command::Status, "--status"),
        Some("--config") => return alone(Command::Config, "--config"),
        Some("--version" | "-V") => return Ok(Command::Version),
        Some("--help" | "-h") => return Ok(Command::Help),
        Some("--report") => {
            return match args.get(1..).unwrap_or_default() {
                [] => Ok(Command::Report { days: 7 }),
                [days] => match text_of(days)
                    .filter(|days| days.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|days| days.parse().ok())
                {
                    Some(days) => Ok(Command::Report { days }),
                    None => Err("--report takes a whole number of days".to_owned()),
                },
                _ => Err("--report takes one number of days".to_owned()),
            };
        }
        _ => {}
    }
    let mut lane = Lane::Normal;
    let mut resources = Vec::new();
    let mut rest = args.into_iter().peekable();
    let mut may_start_with_a_dash = false;
    while let Some(flag) = rest.peek().and_then(text_of) {
        if flag == "--short" {
            lane = Lane::Short;
        } else if flag == "--resource" {
            rest.next();
            let name = rest.peek().and_then(text_of).ok_or("--resource takes a name")?;
            resources.push(ResourceName::parse(name)?);
        } else if let Some(name) = flag.strip_prefix("--resource=") {
            resources.push(ResourceName::parse(name)?);
        } else if flag == "--" {
            may_start_with_a_dash = true;
            rest.next();
            break;
        } else {
            break;
        }
        rest.next();
    }
    let argv: Vec<OsString> = rest.collect();
    match argv.first() {
        None => Err("no command to run".to_owned()),
        Some(first) if !may_start_with_a_dash && first.as_encoded_bytes().starts_with(b"-") => {
            Err(format!("{} is not an option of heavy", first.to_string_lossy()))
        }
        Some(_) => Ok(Command::Run { lane, resources, argv }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(OsString::from).collect())
    }

    fn run(lane: Lane, resources: &[&str], argv: &[&str]) -> Result<Command, String> {
        Ok(Command::Run {
            lane,
            resources: resources.iter().map(|name| ResourceName::parse(name).unwrap()).collect(),
            argv: argv.iter().map(OsString::from).collect(),
        })
    }

    #[test]
    fn a_command_keeps_its_own_options() {
        assert_eq!(
            parsed(&["go", "test", "--short", "./..."]),
            run(Lane::Normal, &[], &["go", "test", "--short", "./..."])
        );
        assert_eq!(parsed(&["--short", "sh", "-c", "exit 7"]), run(Lane::Short, &[], &["sh", "-c", "exit 7"]));
    }

    #[test]
    fn resources_are_named_before_the_command() {
        assert_eq!(
            parsed(&["--resource", "unity", "--short", "--resource=ios-simulator", "make"]),
            run(Lane::Short, &["unity", "ios-simulator"], &["make"])
        );
        assert!(parsed(&["--resource"]).is_err());
        assert!(parsed(&["--resource", "Not A Name", "make"]).is_err());
    }

    #[test]
    fn two_dashes_end_the_options_of_heavy() {
        assert_eq!(parsed(&["--short", "--", "-odd-name", "x"]), run(Lane::Short, &[], &["-odd-name", "x"]));
        assert_eq!(parsed(&["--", "--status"]), run(Lane::Normal, &[], &["--status"]));
    }

    #[test]
    fn the_other_commands_are_read_from_the_first_word() {
        assert_eq!(parsed(&["--status"]), Ok(Command::Status));
        assert_eq!(parsed(&["--report"]), Ok(Command::Report { days: 7 }));
        assert_eq!(parsed(&["--report", "30"]), Ok(Command::Report { days: 30 }));
        assert_eq!(parsed(&["--config"]), Ok(Command::Config));
        assert_eq!(parsed(&["--version"]), Ok(Command::Version));
        assert_eq!(parsed(&["-h"]), Ok(Command::Help));
    }

    #[test]
    fn wrong_usage_is_an_error() {
        for args in [
            &[][..],
            &["--short"],
            &["--unknown", "x"],
            &["-x"],
            &["--report", "soon"],
            &["--report", "1", "2"],
            &["--report", "-1"],
            &["--status", "true"],
        ] {
            assert!(parsed(args).is_err(), "{args:?}");
        }
    }
}
