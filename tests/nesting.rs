//! A `heavy` started inside a heavy job: it shares that job's slot, or borrows it when the env was cleared.
//!
//! In the scripts, `env -u HEAVY_HELD heavy` is a nested job whose env was cleared, and `; exit $?` after it keeps
//! the shell from becoming that job, so the two are not parent and child.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use common::{HOLD, Limiter, says};

/// The first nested job has the loan until `go` is there. `$ROOT/borrowed` says that it runs.
const FIRST_BORROWER: &str = r#"env -u HEAVY_HELD heavy sh -c 'touch "$ROOT/borrowed"; wait-for go' &
    wait-for borrowed"#;

fn script_file(limiter: &Limiter, name: &str, text: &str) {
    fs::write(limiter.root.join(name), text).unwrap();
}

#[test]
fn a_nested_job_shares_the_slot_of_the_job_around_it() {
    let limiter = Limiter::new(1);
    let job = limiter.sh("heavy sh -c 'exit 7'; exit $?").expect_exit(7);
    assert!(!job.stderr().contains("waiting"), "{}", job.stderr());
}

#[test]
fn a_nested_job_shares_an_extra_slot_too() {
    let limiter = Limiter::new(1).with_headroom();
    let _holder = limiter.hold();
    let job = limiter.sh(r#"heavy sh -c 'echo "$HEAVY_HELD"; exit 7'; exit $?"#).expect_exit(7);
    assert!(job.stdout().starts_with("1 "), "{}", job.stdout());
}

#[test]
fn a_nested_job_shares_its_slot_under_a_lower_slot_count() {
    let limiter = Limiter::new(3);
    let _holder = limiter.hold();
    limiter.sh("HEAVY_SLOTS=1 heavy sh -c 'exit 7'; exit $?").expect_exit(7);
}

#[test]
fn a_nested_job_with_a_cleared_env_borrows_the_slot() {
    let limiter = Limiter::new(1);
    limiter.sh("env -u HEAVY_HELD heavy sh -c 'exit 7'; exit $?").expect_exit(7);
}

#[test]
fn a_job_inside_a_borrower_shares_the_borrowed_slot() {
    let limiter = Limiter::new(1);
    limiter.sh("env -u HEAVY_HELD heavy heavy sh -c 'exit 7'; exit $?").expect_exit(7);
}

#[test]
fn a_job_with_a_cleared_env_inside_a_borrower_shares_the_borrowed_slot() {
    let limiter = Limiter::new(1);
    limiter.sh("env -u HEAVY_HELD heavy env -u HEAVY_HELD heavy sh -c 'exit 7'; exit $?").expect_exit(7);
}

#[test]
fn jobs_with_a_cleared_env_inside_a_borrower_run_at_once() {
    let limiter = Limiter::new(1);
    // Each needs the other: a full pipe stops the first until the second reads.
    let pipe = r#"env -u HEAVY_HELD heavy head -c 300000 /dev/zero | env -u HEAVY_HELD heavy wc -c"#;
    let job = limiter.heavy(&["env", "-u", "HEAVY_HELD", common::HEAVY, "sh", "-c", pipe]).expect_exit(0);
    assert_eq!(job.stdout().trim(), "300000");
}

#[test]
fn a_borrowed_slot_runs_one_job_at_a_time() {
    let limiter = Limiter::new(1);
    let nested = r#"env -u HEAVY_HELD heavy sh -c 'echo start >> "$TRACE"; wait-for go; echo end >> "$TRACE"' &"#;
    let outer = limiter.sh(&format!("{nested}\n{nested}\nwait")).start();
    limiter.wait_for_waiting("normal", 1);
    limiter.wait_for_trace(&["start"]);
    limiter.touch("go");
    outer.expect_exit(0);
    assert_eq!(limiter.trace(), ["start", "end", "start", "end"]);
}

#[test]
fn a_newcomer_does_not_borrow_the_slot_before_an_older_nested_job() {
    let limiter = Limiter::new(1);
    // The newcomer asks as soon as the loan comes free, mostly before the older one looks again.
    let script = r#"
        env -u HEAVY_HELD heavy sh -c 'touch "$ROOT/borrowed"; wait-for go' &
        first=$!
        wait-for borrowed
        env -u HEAVY_HELD heavy sh -c 'echo older >> "$TRACE"' &
        wait $first
        env -u HEAVY_HELD heavy --short sh -c 'echo newer >> "$TRACE"'
        wait"#;
    let outer = limiter.sh(script).start();
    limiter.wait_for_waiting("normal", 1);
    limiter.touch("go");
    outer.expect_exit(0);
    assert_eq!(limiter.trace(), ["older", "newer"]);
}

#[test]
fn nested_jobs_keep_their_order_when_they_spell_the_directory_differently() {
    let limiter = Limiter::new(1);
    let script = r#"
        env -u HEAVY_HELD heavy sh -c 'echo older >> "$TRACE"' &
        wait-for second
        env -u HEAVY_HELD HEAVY_DIR="$HEAVY_DIR/." heavy sh -c 'echo newer >> "$TRACE"' &
        wait"#;
    let outer = limiter.sh(&format!("{FIRST_BORROWER}\n{script}")).start();
    limiter.wait_for_waiting("normal", 1);
    limiter.touch("second");
    limiter.wait_for_waiting("normal", 2);
    limiter.touch("go");
    outer.expect_exit(0);
    assert_eq!(limiter.trace(), ["older", "newer"]);
}

const CLEARS: [&str; 3] = ["", "env -u HEAVY_HELD ", "env -u HEAVY_HELD -u HEAVY_LENDER -u HEAVY_RESOURCES "];

/// Runs four jobs inside each other, where a job waits for good when it takes itself for a stranger to the ones
/// around it. `starts[i]` is what stands before the `heavy` of level `i + 1`.
fn run_chains(chains: impl Iterator<Item = [String; 3]>) {
    let chains: Vec<_> = chains.flat_map(|starts| [(starts.clone(), false), (starts, true)]).collect();
    let run = |(starts, with_resources): &([String; 3], bool)| {
        let limiter = Limiter::new(1);
        let heavy = |name: &str| if *with_resources { format!("heavy --resource {name}") } else { "heavy".into() };
        for (level, (start, name)) in starts.iter().zip(["b", "c", "d"]).enumerate() {
            limiter.tool(
                &format!("level{level}"),
                &format!("#!/bin/sh\n{start}{} level{}; exit $?\n", heavy(name), level + 1),
            );
        }
        limiter.tool("level3", "#!/bin/sh\nexit 7\n");
        let job = limiter.sh(&format!("{} level0; exit $?", heavy("a"))).start();
        assert_eq!(job.exit_code(), 7, "{starts:?}, resources: {with_resources}\n{}", job.stderr());
    };
    std::thread::scope(|scope| {
        for part in chains.chunks(chains.len().div_ceil(4)) {
            scope.spawn(move || part.iter().for_each(run));
        }
    });
}

#[test]
fn a_job_at_any_depth_runs_whatever_the_jobs_around_it_cleared() {
    run_chains((0..27).map(|n| [n / 9, n / 3 % 3, n % 3].map(|clear| CLEARS[clear].to_owned())));
}

#[test]
fn nested_jobs_get_slots_of_their_own_in_arrival_order() {
    let limiter = Limiter::new(3);
    let mut holder = limiter.sh(HOLD).in_directory("holder").hold();
    fs::create_dir(limiter.root.join("b")).unwrap();
    // The second runs in a directory that used less. It can wait for what the first writes, so it must not go first.
    let script = r#"
        env -u HEAVY_HELD heavy sh -c 'echo first >> "$TRACE"' &
        wait-for second
        cd ../b
        env -u HEAVY_HELD heavy sh -c 'echo second >> "$TRACE"' &
        wait"#;
    let outer = limiter.sh(&format!("{FIRST_BORROWER}\n{script}")).in_directory("a").start();
    limiter.wait_for_waiting("normal", 1);
    limiter.touch("second");
    limiter.wait_for_waiting("normal", 2);
    holder.release();
    limiter.wait_for_trace(&["first", "second"]);
    limiter.touch("go");
    outer.expect_exit(0);
}

#[test]
fn a_nested_job_queues_like_any_other_once_the_job_around_it_ended() {
    let limiter = Limiter::new(1);
    let script = r#"
        wait-for second
        env -u HEAVY_HELD heavy sh -c 'echo nested >> "$TRACE"' &
        wait-for end"#;
    let outer = limiter.sh(&format!("{FIRST_BORROWER}\n{script}")).start();
    limiter.wait_for_file("borrowed");
    let next = limiter.sh(&format!("{}; cat; {}", says("start"), says("end"))).until_released();
    let mut next = limiter.queue("normal", next);
    limiter.touch("second");
    limiter.wait_for_waiting("normal", 2);
    limiter.touch("end");
    outer.expect_exit(0);
    limiter.wait_for_trace(&["start"]);
    // Now the loan comes free too, but it was of a job that is gone.
    limiter.touch("go");
    limiter.assert_trace_stays(&["start"]);
    next.release();
    limiter.wait_for_trace(&["start", "end", "nested"]);
}

#[test]
fn a_process_that_a_borrower_left_running_does_not_block_the_next_borrower() {
    let limiter = Limiter::new(1);
    script_file(
        &limiter,
        "first.sh",
        "env -u HEAVY_HELD heavy sh -c 'touch \"$ROOT/up\"; wait-for go' &\nwait-for up\n",
    );
    script_file(
        &limiter,
        "second.sh",
        "env -u HEAVY_HELD heavy sh -c 'echo second >> \"$TRACE\"; touch \"$ROOT/go\"'\n",
    );
    let script = r#"
        env -u HEAVY_HELD heavy sh "$ROOT/first.sh"
        env -u HEAVY_HELD heavy sh "$ROOT/second.sh""#;
    limiter.sh(script).expect_exit(0);
    assert_eq!(limiter.trace(), ["second"]);
}

#[test]
fn a_job_with_a_saved_env_borrows_from_the_job_it_is_in() {
    let limiter = Limiter::new(1);
    let inner = "env -u HEAVY_HELD HEAVY_LENDER=\"$SAVED\" heavy sh -c 'exit 7'\nexit $?\n";
    script_file(&limiter, "borrower.sh", inner);
    let script = r#"export SAVED="$HEAVY_LENDER"; env -u HEAVY_HELD heavy sh "$ROOT/borrower.sh"; exit $?"#;
    limiter.sh(script).expect_exit(7);
}

#[test]
fn a_process_that_outlived_its_job_waits_like_any_other() {
    let limiter = Limiter::new(1);
    let ended = limiter.sh(r#"echo "$HEAVY_HELD""#).expect_exit(0);
    let held = ended.stdout().trim().to_owned();
    assert!(!held.is_empty(), "heavy names the slot of a job in its env");
    let mut holder = limiter.hold();
    let late = limiter.queue("normal", limiter.heavy(&["true"]).env("HEAVY_HELD", held));
    holder.release();
    late.expect_exit(0);
}

#[test]
fn nested_jobs_borrow_in_order_from_a_job_that_an_older_version_started() {
    // That version wrote no start time, and a command with line breaks as it was.
    for command in ["sleep 9", "sh -c a\nb"] {
        let limiter = Limiter::new(1);
        let text = format!("pid {} since 10:00:00: {command}\n", std::process::id());
        // This process is around every job of this test, so it can stand in for the older version.
        let _older_version = limiter.lock_file("slot-0.lock", &text);
        let mut first = limiter.hold();
        let jobs = ["second", "third"].map(|name| limiter.queue("normal", limiter.sh(&says(name))));
        first.release();
        jobs.iter().for_each(|job| job.expect_exit(0));
        assert_eq!(limiter.trace(), ["second", "third"]);
    }
}

#[test]
fn nested_jobs_share_the_slot_where_the_directory_cannot_be_listed() {
    let limiter = Limiter::new(1);
    for queue in ["queue", "queue-short"] {
        fs::create_dir(limiter.directory().join(queue)).unwrap();
    }
    fs::set_permissions(limiter.directory(), fs::Permissions::from_mode(0o300)).unwrap();
    for nested in ["heavy", "env -u HEAVY_HELD heavy"] {
        limiter.sh(&format!("{nested} sh -c '{nested} true; exit 7'; exit $?")).expect_exit(7);
    }
}

#[test]
fn a_waiter_with_a_strict_umask_does_not_hold_up_nested_jobs() {
    let limiter = Limiter::new(1);
    let outer = limiter.sh(&format!("{FIRST_BORROWER}\nenv -u HEAVY_HELD heavy true &\nwait")).start();
    limiter.wait_for_waiting("normal", 1);
    // It can make its ticket, but not open it for writing again.
    let other = limiter.queue("normal", limiter.command(&["sh", "-c", "umask 0222; exec heavy true"]));
    limiter.touch("go");
    outer.expect_exit(0);
    other.expect_exit(0);
}

#[test]
fn nested_jobs_with_closed_output_streams_queue_and_share_their_slot() {
    for closed in ["2>&-", ">&- 2>&-"] {
        let limiter = Limiter::new(1);
        script_file(&limiter, "inner.sh", "heavy sh -c 'echo inner >> \"$TRACE\"'\n");
        let nested = format!(r#"env -u HEAVY_HELD heavy sh "$ROOT/inner.sh" {closed} &"#);
        let outer = limiter.sh(&format!("{FIRST_BORROWER}\n{nested}\nwait")).start();
        limiter.wait_for_waiting("normal", 1);
        limiter.touch("go");
        outer.expect_exit(0);
        assert_eq!(limiter.trace(), ["inner"], "{closed}");
    }
}

#[test]
fn a_nested_job_is_ended_by_a_closed_pipe_like_any_other() {
    let limiter = Limiter::new(1);
    let job = limiter.heavy(&[common::HEAVY, "sh", "-c", "kill -PIPE $$; echo ignored"]);
    assert_eq!(job.expect_exit(128 + libc::SIGPIPE).stdout(), "");
}

#[cfg(target_os = "macos")]
mod in_a_sandbox {
    use super::*;
    use common::sandbox_profile;

    const DENY_NEW_LOAN_FILES: &str = r#"(deny file-write-create (regex #"[.]loan$"))"#;

    #[test]
    fn a_nested_job_borrows_where_the_process_tree_is_hidden() {
        let limiter = Limiter::new(1);
        let script = "env -u HEAVY_HELD heavy sh -c 'exit 7'; exit $?";
        limiter.sandboxed("(deny process-info-pidinfo)", &["sh", "-c", script]).expect_exit(7);
    }

    /// The `heavy` between them keeps its env, and with it the name of the borrower.
    #[test]
    fn a_job_deep_inside_a_borrower_runs_where_the_process_tree_is_hidden() {
        let limiter = Limiter::new(1);
        let hidden = r#"env -u HEAVY_HELD sandbox-exec -p "$PROFILE" heavy sh -c 'exit 7'"#;
        limiter.tool("step", &format!("#!/bin/sh\n{hidden}\n"));
        limiter.tool("borrower", "#!/bin/sh\nheavy step\n");
        limiter
            .sh("env -u HEAVY_HELD heavy borrower; exit $?")
            .env("PROFILE", sandbox_profile("(deny process-info-pidinfo)"))
            .expect_exit(7);
    }

    /// From one level on the process tree is hidden. The jobs clear no more than `HEAVY_HELD`, as `--help` asks.
    #[test]
    fn a_job_at_any_depth_runs_where_the_process_tree_is_hidden() {
        let sandbox = format!("sandbox-exec -p '{}' ", sandbox_profile("(deny process-info-pidinfo)"));
        run_chains((0..24).map(|n| {
            let mut starts = [n / 4 % 2, n / 2 % 2, n % 2].map(|clear| CLEARS[clear].to_owned());
            starts[n / 8].push_str(&sandbox);
            starts
        }));
    }

    #[test]
    fn a_nested_job_borrows_where_ps_is_denied() {
        let limiter = Limiter::new(1);
        let script = "env -u HEAVY_HELD heavy sh -c 'exit 7'; exit $?";
        limiter.sandboxed(r#"(deny process-exec (literal "/bin/ps"))"#, &["sh", "-c", script]).expect_exit(7);
    }

    #[test]
    fn a_nested_job_borrows_where_it_may_not_make_new_files() {
        let limiter = Limiter::new(1);
        let script = r#"env -u HEAVY_HELD sandbox-exec -p "$PROFILE" heavy sh -c 'exit 7'; exit $?"#;
        limiter.sh(script).env("PROFILE", sandbox_profile(DENY_NEW_LOAN_FILES)).expect_exit(7);
    }

    #[test]
    fn a_job_lends_its_slot_where_it_may_not_make_new_files() {
        let limiter = Limiter::new(1);
        limiter.heavy(&["true"]).expect_exit(0);
        let script = "env -u HEAVY_HELD heavy sh -c 'exit 7'; exit $?";
        limiter.sandboxed(DENY_NEW_LOAN_FILES, &["sh", "-c", script]).expect_exit(7);
    }
}
