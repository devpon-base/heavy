//! The lane of short jobs: the slot kept for it, the limit, and which checks go there without being asked.

mod common;

use std::fs;

use common::{HOLD, Launch, Limiter, says};

/// A limiter whose jobs find a `go` on the path that runs `script` instead.
fn with_go(slots: u16, script: &str) -> Limiter {
    let limiter = Limiter::new(slots);
    limiter.tool("go", &format!("#!/bin/sh\n{script}\n"));
    limiter
}

fn lanes(limiter: &Limiter) -> Vec<String> {
    limiter.log(["lane"]).into_iter().map(|[lane]| lane).collect()
}

#[test]
fn a_known_short_check_stays_in_the_normal_lane_when_the_move_is_turned_off() {
    let config = "extra = 0\nauto_short = false\noverload = { hold_seconds = 0 }\n";
    let limiter = with_go(2, "exit 0").configured(config);
    for _ in 0..2 {
        limiter.heavy(&["go", "test"]).expect_exit(0);
    }
    assert_eq!(lanes(&limiter), ["normal", "normal"]);
}

#[test]
fn a_short_job_does_not_wait_behind_normal_jobs() {
    let limiter = Limiter::new(2);
    let mut holder = limiter.hold();
    let waiting = limiter.queue("normal", limiter.heavy(&["true"]));
    limiter.short("exit 7").expect_exit(7);
    assert!(waiting.is_running(), "a normal job took the slot kept for short ones");
    holder.release();
    waiting.expect_exit(0);
}

#[test]
fn a_short_job_does_not_take_a_slot_that_a_normal_job_waits_for() {
    let limiter = Limiter::new(2);
    let mut normal_slot = limiter.hold();
    let mut short_slot = limiter.short(HOLD).hold();
    let normal = limiter.sh(&format!("{}; cat", says("normal"))).until_released();
    let mut normal = limiter.queue("normal", normal);
    let short = limiter.queue("short", limiter.short(&says("short")));
    normal_slot.release();
    limiter.wait_for_trace(&["normal"]);
    short_slot.release();
    short.expect_exit(0);
    normal.release();
    normal.expect_exit(0);
    assert_eq!(limiter.trace(), ["normal", "short"]);
}

#[test]
fn a_short_job_over_its_limit_is_stopped_and_runs_again_as_a_normal_one() {
    let limiter = Limiter::new(2).short_limit("1");
    // The first start hangs behind a child of its own, as a package manager does with its runtime.
    let script = r#"echo start >> "$TRACE"; [ $(wc -l < "$TRACE") -gt 1 ] && exit 7; (sleep 120; true) & wait"#;
    let mut job = limiter.short(script).with_piped_stdout().start();
    job.expect_exit(7);
    assert!(job.stderr().contains("over 1s"), "{}", job.stderr());
    assert_eq!(limiter.log(["lane", "cut"]), [["short", "true"], ["normal", "false"]]);
    job.wait_until_none_is_left();
}

#[test]
fn a_short_job_over_its_limit_does_not_start_again_beside_a_worker_its_cleanup_started() {
    let limiter = Limiter::new(2).short_limit("1");
    let script = r#"
        [ -e "$ROOT/again" ] && exit 0
        touch "$ROOT/again"
        trap 'sleep 120 & exit 0' TERM
        sleep 120 & wait"#;
    let mut job = limiter.short(script).with_piped_stdout().start();
    match job.exit_code() {
        0 => job.wait_until_none_is_left(),
        // heavy could not tell whether all of the first start is gone, and says so.
        code => assert_eq!(code, 124, "{}", job.stderr()),
    }
}

/// `systemd --user` adopts orphans in place of process 1.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_that_a_supervisor_adopts_counts_as_left_over_too() {
    let limiter = Limiter::new(2).short_limit("1");
    let script = r#"
        [ -e "$ROOT/again" ] && exit 0
        touch "$ROOT/again"
        trap 'sleep 120 & exit 0' TERM
        sleep 120 & wait"#;
    // SAFETY: `prctl` takes plain numbers.
    let adopt_orphans = || unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) == 0 };
    let in_a_group_of_its_own = r#"setsid heavy --short sh -c "$1" & wait $!"#;
    let supervisor = limiter.command(&["sh", "-c", in_a_group_of_its_own, "sh", script]).after(adopt_orphans);
    let mut job = supervisor.with_piped_stdout().start();
    match job.exit_code() {
        0 => job.wait_until_none_is_left(),
        code => assert_eq!(code, 124, "{}", job.stderr()),
    }
}

#[test]
fn a_short_job_that_was_told_to_stop_does_not_start_again() {
    let limiter = Limiter::new(2);
    let job = limiter.short(&format!("{}; sleep 120", says("start"))).start();
    limiter.wait_for_trace(&["start"]);
    job.signal(libc::SIGTERM);
    job.expect_exit(128 + libc::SIGTERM);
    assert_eq!(limiter.trace(), ["start"]);
}

#[test]
fn a_short_job_told_to_stop_whose_cleanup_outlives_the_limit_does_not_start_again() {
    let limiter = Limiter::new(2).short_limit("2");
    // The cleanup lasts until heavy stops the whole tree at the limit, which ends its `wait-for`.
    let script = format!("trap 'trap : TERM; wait-for never; exit 143' TERM; {}; sleep 120 & wait", says("start"));
    let job = limiter.short(&script).start();
    limiter.wait_for_trace(&["start"]);
    job.signal(libc::SIGTERM);
    job.expect_exit(143);
    assert_eq!(limiter.trace(), ["start"]);
    assert_eq!(limiter.log(["lane", "cut"]), [["short", "true"]]);
}

#[test]
fn a_short_job_that_read_its_stdin_does_not_run_again_without_it() {
    let limiter = Limiter::new(2).short_limit("1");
    let script = format!("{}\nsleep 120\nexit 1\n", says("start"));
    let job = limiter.heavy(&["--short", "sh"]).with_input(&script).expect_exit(124);
    assert!(job.stderr().contains("without --short"), "{}", job.stderr());
    assert_eq!(limiter.trace(), ["start"]);
}

#[test]
fn killing_the_process_group_of_heavy_ends_its_job_too() {
    let limiter = Limiter::new(2);
    let mut job = limiter.short(&format!("{}; sleep 120; true", says("start"))).with_piped_stdout().start();
    limiter.wait_for_trace(&["start"]);
    job.kill_group();
    job.wait_until_none_is_left();
}

#[test]
fn what_a_short_job_left_from_its_first_start_has_no_share_in_its_second() {
    let limiter = Limiter::new(1).short_limit("1");
    let script = r#"
        if [ -e "$ROOT/saved" ]; then
            touch "$ROOT/again"; wait-for end; echo end >> "$TRACE"
        else
            env | grep ^HEAVY_ > "$ROOT/draft"; mv "$ROOT/draft" "$ROOT/saved"; sleep 120
        fi"#;
    let job = limiter.short(script).start();
    limiter.wait_for_file("again");
    let saved = fs::read_to_string(limiter.root.join("saved")).unwrap();
    let with_saved_env = |without: &str| {
        let names = saved.lines().filter_map(|line| line.split_once('=')).filter(|(name, _)| *name != without);
        names.fold(limiter.sh(&says("late")), |launch, (name, value)| launch.env(name, value))
    };
    let late = ["", "HEAVY_HELD"].map(|without| limiter.queue("normal", with_saved_env(without)));
    limiter.touch("end");
    job.expect_exit(0);
    late.iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["end", "late", "late"]);
}

#[test]
fn a_check_whose_last_run_was_short_goes_to_the_short_lane() {
    let limiter = with_go(2, "exit 0");
    limiter.heavy(&["go", "test", "./a"]).expect_exit(0);
    let mut holder = limiter.hold();
    let known = limiter.heavy(&["go", "test", "./a"]).expect_exit(0);
    assert!(known.stderr().contains("short lane"), "{}", known.stderr());
    holder.release();
    holder.expect_exit(0);
    limiter.heavy(&["go", "test", "./b"]).expect_exit(0);
    assert_eq!(lanes(&limiter), ["normal", "short", "normal", "normal"], "another command has a history of its own");
}

#[test]
fn a_check_that_failed_or_ran_long_stays_in_the_normal_lane() {
    let limiter = with_go(2, r#"[ "$2" = fails ] && exit 1; sleep 0.8"#).short_limit("1");
    for (name, code) in [("fails", 1), ("fails", 1), ("long", 0), ("long", 0)] {
        limiter.heavy(&["go", "test", name]).expect_exit(code);
    }
    assert_eq!(lanes(&limiter), ["normal"; 4]);
}

#[test]
fn a_check_that_ran_long_lately_stays_in_the_normal_lane() {
    let limiter = with_go(2, r#"[ -e "$ROOT/fast" ] || sleep 1.5; exit 0"#).short_limit("2");
    let check = || limiter.heavy(&["go", "test", "./a"]).expect_exit(0);
    check();
    limiter.touch("fast");
    (0..6).for_each(|_| drop(check()));
    assert_eq!(lanes(&limiter), ["normal", "normal", "normal", "normal", "normal", "normal", "short"]);
}

#[test]
fn only_a_check_that_is_safe_to_start_twice_goes_to_the_short_lane_unasked() {
    let limiter = with_go(2, "exit 0");
    let launches: [fn(&Limiter) -> Launch; 6] = [
        |limiter| limiter.heavy(&["true"]),
        |limiter| limiter.heavy(&["go", "run", "./seed"]),
        |limiter| limiter.heavy(&["go", "test", "-fuzz", "FuzzParse", "./a"]),
        |limiter| limiter.heavy(&["go", "test", "./db"]).env("APP_DSN", "x"),
        |limiter| limiter.heavy(&["env", "REQUIRE_INTEGRATION=1", "go", "test", "./db"]),
        |limiter| limiter.heavy(&["go", "test", "./piped"]).with_input(""),
    ];
    for launch in launches.iter().chain(&launches) {
        launch(&limiter).expect_exit(0);
    }
    assert_eq!(lanes(&limiter), ["normal"; 12]);
}

#[test]
fn a_known_short_check_that_runs_over_starts_again_in_the_normal_lane() {
    let limiter = with_go(2, r#"[ -e "$ROOT/slow" ] && sleep 2.5; exit 0"#).short_limit("2");
    let check = || limiter.heavy(&["go", "test", "./a"]).expect_exit(0);
    check();
    limiter.touch("slow");
    check();
    check();
    let expected = [["normal", "false"], ["short", "true"], ["normal", "false"], ["normal", "false"]];
    assert_eq!(limiter.log(["lane", "cut"]), expected);
}

#[test]
fn worktrees_of_one_repository_share_a_history() {
    let limiter = with_go(2, "exit 0");
    for directory in ["one/.git/worktrees/two", "one/svc", "two/svc", "other/.git", "other/svc"] {
        fs::create_dir_all(limiter.root.join(directory)).unwrap();
    }
    let git_directory = limiter.root.join("one/.git/worktrees/two");
    fs::write(limiter.root.join("two/.git"), format!("gitdir: {}\n", git_directory.display())).unwrap();
    for checkout in ["one", "two", "other"] {
        let module = limiter.root.join(checkout).join("svc");
        limiter.heavy(&["go", "-C", module.to_str().unwrap(), "test", "./..."]).expect_exit(0);
        limiter.heavy(&["go", "vet", "./..."]).in_directory(checkout).expect_exit(0);
    }
    assert_eq!(lanes(&limiter), ["normal", "normal", "short", "short", "normal", "normal"]);
}

#[cfg(target_os = "macos")]
mod in_a_sandbox {
    use super::*;

    /// Runs a short job over its limit whose child outlives it, and checks that it does not start again.
    fn assert_does_not_start_again(rules: &str) {
        let limiter = Limiter::new(2).short_limit("1");
        let script = format!("{}; sleep 120 & wait", says("start"));
        let job = limiter.sandboxed(rules, &["--short", "sh", "-c", &script]).expect_exit(124);
        assert!(job.stderr().contains("without --short"), "{}", job.stderr());
        assert_eq!(limiter.trace(), ["start"]);
    }

    #[test]
    fn a_short_job_whose_children_are_hidden_does_not_start_again() {
        assert_does_not_start_again("(deny process-info-pidinfo)");
    }

    #[test]
    fn a_short_job_does_not_start_again_where_the_process_list_is_denied() {
        assert_does_not_start_again("(deny process-info-listpids)");
    }

    #[test]
    fn a_short_job_over_its_limit_is_stopped_with_its_children_where_ps_is_denied() {
        let limiter = Limiter::new(2).short_limit("1");
        let launch = limiter.sandboxed(
            r#"(deny process-exec (literal "/bin/ps"))"#,
            &["--short", "sh", "-c", "(sleep 120; true) & wait"],
        );
        let mut job = launch.with_input("").with_piped_stdout().start();
        job.expect_exit(124);
        job.wait_until_none_is_left();
    }
}
