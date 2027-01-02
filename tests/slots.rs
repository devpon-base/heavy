//! Who gets a free slot: the order of the queue, the extra slot, and the turns directories take.

mod common;

use std::fs::{File, Permissions};
use std::os::unix::fs::PermissionsExt;

use common::{HOLD, Job, Limiter, says, since_epoch};
use heavy::model::{DirKey, TicketName};

/// Queues one job per directory behind a busy slot, in the order given, and gives the order they ran in.
#[track_caller]
fn order_of(limiter: &Limiter, directories: &[&str]) -> Vec<String> {
    let mut holder = limiter.sh(HOLD).in_directory("holder").hold();
    let wait_in = |name: &&str| limiter.queue("normal", limiter.sh(&says(name)).in_directory(name));
    let jobs: Vec<Job> = directories.iter().map(wait_in).collect();
    holder.release();
    jobs.iter().for_each(|job| job.expect_exit(0));
    limiter.trace()
}

/// Starts `jobs` jobs that keep their slot, and checks that `at_once` of them run and the others wait.
#[track_caller]
fn assert_running_at_once(limiter: &Limiter, flags: &[&str], lane: &str, jobs: usize, at_once: usize) {
    let script = format!("{}; cat", says("x"));
    let launch = || limiter.heavy(&[flags, &["sh", "-c", &script]].concat()).until_released().start();
    let _started: Vec<Job> = (0..jobs).map(|_| launch()).collect();
    limiter.wait_for_waiting(lane, jobs - at_once);
    limiter.wait_for_trace(&vec!["x"; at_once]);
    limiter.assert_trace_stays(&vec!["x"; at_once]);
}

fn now_ns() -> u64 {
    since_epoch().as_nanos() as u64
}

/// A ticket of this process, which waits until the result is dropped and never takes a slot.
fn wait_in_line(limiter: &Limiter, queue: &str, arrived_ns: u64, directory: Option<&str>) -> File {
    let dir = directory.map(|name| DirKey::of(name.as_bytes()));
    let ticket = TicketName { arrived_ns, dir, pid: std::process::id() };
    limiter.lock_file(&format!("{queue}/{ticket}"), "None")
}

#[test]
fn a_job_waits_while_every_slot_is_busy() {
    let limiter = Limiter::new(1);
    let mut holder = limiter.sh(&format!("{HOLD}; {}", says("first"))).hold();
    let second = limiter.queue("normal", limiter.sh(&says("second")));
    holder.release();
    second.expect_exit(0);
    assert_eq!(limiter.trace(), ["first", "second"]);
    assert!(second.stderr().contains("all 1 slots busy"), "{}", second.stderr());
}

#[test]
fn a_server_that_a_job_leaves_running_does_not_keep_the_slot() {
    let limiter = Limiter::new(1);
    let job = limiter.sh("sleep 120 & echo $!").expect_exit(0);
    limiter.heavy(&["true"]).expect_exit(0);
    limiter.command(&["sh", "-c", &format!("kill -0 {}", job.stdout().trim())]).expect_exit(0);
}

#[test]
fn jobs_get_a_slot_in_arrival_order() {
    let limiter = Limiter::new(1);
    let mut holder = limiter.hold();
    let names = ["a", "b", "c", "d"];
    let jobs = names.map(|name| limiter.queue("normal", limiter.sh(&says(name))));
    holder.release();
    jobs.iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), names);
}

#[test]
fn both_lanes_share_one_queue_when_there_is_one_slot() {
    let limiter = Limiter::new(1);
    let mut holder = limiter.hold();
    let normal = limiter.queue("normal", limiter.sh(&says("normal")));
    let short = limiter.queue("normal", limiter.short(&says("short")));
    holder.release();
    [normal, short].iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["normal", "short"]);
}

#[test]
fn a_killed_waiter_does_not_hold_up_the_queue() {
    let limiter = Limiter::new(1);
    let mut holder = limiter.hold();
    let killed = limiter.queue("normal", limiter.heavy(&["true"]));
    killed.signal(libc::SIGKILL);
    killed.expect_exit(128 + libc::SIGKILL);
    holder.release();
    limiter.heavy(&["true"]).expect_exit(0);
}

#[test]
fn a_suspended_waiter_lets_the_next_one_go_and_still_gets_its_turn() {
    let limiter = Limiter::new(1);
    let mut holder = limiter.hold();
    let suspended = limiter.queue("normal", limiter.sh(&says("suspended")));
    suspended.signal(libc::SIGSTOP);
    let next = limiter.queue("normal", limiter.sh(&says("next")));
    holder.release();
    next.expect_exit(0);
    suspended.signal(libc::SIGCONT);
    suspended.expect_exit(0);
    assert_eq!(limiter.trace(), ["next", "suspended"]);
}

#[test]
fn a_machine_with_headroom_runs_one_more_job() {
    assert_running_at_once(&Limiter::new(2).with_headroom(), &[], "normal", 4, 2);
    assert_running_at_once(&Limiter::new(2).with_headroom(), &["--short"], "short", 5, 3);
}

#[test]
fn a_loaded_machine_or_one_short_of_memory_keeps_to_the_base_slots() {
    assert_running_at_once(&Limiter::new(2), &[], "normal", 3, 1);
    let short_of_memory = Limiter::new(2).with_headroom().set("HEAVY_MIN_FREE", "101");
    assert_running_at_once(&short_of_memory, &[], "normal", 3, 1);
}

#[test]
fn the_extra_slot_goes_to_a_short_job_before_an_older_normal_one() {
    let limiter = Limiter::new(2).with_headroom();
    let _normal_slot = limiter.hold();
    let _short_slot = limiter.short(HOLD).hold();
    let mut extra_slot = limiter.hold();
    let normal = limiter.queue("normal", limiter.sh(&says("normal")));
    // This process stands in for a short job that is slow to take the free slot.
    let slow_short_job = wait_in_line(&limiter, "queue-short", now_ns(), None);
    let short = limiter.queue("short", limiter.short(&says("short")));
    extra_slot.release();
    extra_slot.expect_exit(0);
    limiter.assert_trace_stays(&[]);
    drop(slow_short_job);
    [normal, short].iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["short", "normal"]);
}

#[test]
fn an_overloaded_machine_holds_a_start_for_a_bounded_time() {
    let always = "extra = 1\noverload = { load_per_core = 0, hold_seconds = 1, floor = 0 }\n";
    let limiter = Limiter::new(2).configured(always);
    let job = limiter.heavy(&["true"]).expect_exit(0);
    assert!(job.stderr().contains("the machine is overloaded"), "{}", job.stderr());
    let [[held, turn]] = &limiter.log(["hold", "turn"])[..] else { panic!("one job is logged") };
    assert!(held.parse::<f64>().unwrap() >= 0.9, "held for {held}s");
    assert_eq!(turn, "after-hold");
}

#[test]
fn a_slot_goes_to_the_directory_that_used_the_slots_least_in_the_last_hour() {
    let limiter = Limiter::new(2);
    limiter.log_job("normal", "big", 2000.0, 0.0);
    limiter.log_job("normal", "small", 1000.0, 0.0);
    limiter.log_job("normal", "before", 9000.0, 3700.0);
    limiter.log_job("short", "quick", 2000.0, 0.0);
    // The holder's directory used what the holder ran, which is more than nothing and far under 1000 seconds.
    let order = order_of(&limiter, &["big", "holder", "small", "before", "quick"]);
    assert_eq!(order, ["before", "quick", "holder", "small", "big"]);
}

#[test]
fn a_directory_runs_its_jobs_in_arrival_order_and_takes_turns_with_others() {
    let limiter = Limiter::new(2);
    let mut holder = limiter.sh(HOLD).in_directory("holder").hold();
    let jobs = [("a", "a1"), ("a", "a2"), ("a", "a3"), ("b", "b1")].map(|(directory, name)| {
        // The log counts tenths of a second, and a run must count for its directory.
        let launch = limiter.sh(&format!("{}; sleep 0.3", says(name)));
        limiter.queue("normal", launch.in_directory(directory))
    });
    holder.release();
    jobs.iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["a1", "b1", "a2", "a3"]);
}

#[test]
fn a_running_job_counts_against_its_directory() {
    let limiter = Limiter::new(3);
    let _running = limiter.sh(HOLD).in_directory("big").hold();
    assert_eq!(order_of(&limiter, &["big", "small"]), ["small", "big"]);
}

#[test]
fn a_busy_hour_does_not_hide_a_long_job_from_the_count() {
    let limiter = Limiter::new(2);
    limiter.log_job("normal", "big", 1800.0, 1800.0);
    limiter.log_job("normal", "small", 60.0, 1700.0);
    let filler = "x".repeat(200);
    for _ in 0..3000 {
        limiter.log_job("short", &filler, 1.0, 600.0);
    }
    assert_eq!(order_of(&limiter, &["big", "small"]), ["small", "big"]);
}

#[test]
fn the_time_of_a_nested_job_counts_once() {
    let limiter = Limiter::new(2);
    limiter.log_job("normal", "nests", 500.0, 0.0);
    limiter.log_job("normal", "nests", 490.0, 1.0);
    limiter.log_job("normal", "plain", 700.0, 0.0);
    assert_eq!(order_of(&limiter, &["plain", "nests"]), ["nests", "plain"]);
}

#[test]
fn a_command_that_could_not_start_does_not_count_against_its_directory() {
    let limiter = Limiter::new(2);
    limiter.heavy(&["/no/such/program"]).in_directory("a").expect_exit(127);
    limiter.log_job("normal", "b", 0.1, 0.0);
    assert_eq!(order_of(&limiter, &["b", "a"]), ["a", "b"]);
}

#[test]
fn a_job_that_waited_four_hours_goes_before_a_directory_that_used_less() {
    let limiter = Limiter::new(2);
    limiter.log_job("normal", "big", 900.0, 0.0);
    let mut holder = limiter.hold();
    let small = limiter.queue("normal", limiter.sh(&says("small")).in_directory("small"));
    let old_waiter = wait_in_line(&limiter, "queue", now_ns() - 14_500 * 1_000_000_000, Some("big"));
    holder.release();
    holder.expect_exit(0);
    limiter.assert_trace_stays(&[]);
    drop(old_waiter);
    small.expect_exit(0);
}

#[test]
fn a_waiter_that_goes_by_arrival_only_leaves_no_slot_unused() {
    let limiter = Limiter::new(2);
    limiter.log_job("normal", "a", 900.0, 0.0);
    let mut holder = limiter.hold();
    let a = limiter.queue("normal", limiter.sh(&says("a")).in_directory("a"));
    // The first version of heavy named no directory in a ticket.
    let _by_arrival = wait_in_line(&limiter, "queue", now_ns(), None);
    let b = limiter.queue("normal", limiter.sh(&says("b")).in_directory("b"));
    holder.release();
    [a, b].iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["b", "a"]);
    // That waiter is the oldest now and never takes its turn.
    limiter.heavy(&["true"]).in_directory("b").expect_exit(0);
}

#[test]
fn a_first_waiter_that_cannot_use_the_free_slot_does_not_hold_up_the_rest() {
    let limiter = Limiter::new(3);
    let mut first_slot = limiter.hold();
    let mut second_slot = limiter.hold();
    // With 2 slots it may use the first one only.
    let first = limiter.queue("normal", limiter.heavy(&["true"]).in_directory("a").env("HEAVY_SLOTS", "2"));
    limiter.log_job("normal", "b", 900.0, 0.0);
    let second = limiter.queue("normal", limiter.heavy(&["true"]).in_directory("b"));
    second_slot.release();
    second.expect_exit(0);
    assert!(first.is_running());
    first_slot.release();
    first.expect_exit(0);
}

#[test]
fn an_odd_log_line_or_an_unreadable_ticket_loses_no_job() {
    let limiter = Limiter::new(2);
    for line in [
        r#"{"at": 4e9, "lane": "normal", "dir": null, "ran": 900, "slot": 0}"#,
        r#"{"at": 4e9, "lane": "normal", "dir": "a", "ran": 900, "slot": []}"#,
        r#"{"at": 4e9, "lane": "normal", "dir": "a", "ran": null, "slot": 0}"#,
        r#"{"lane": "normal", "at": 1e999, "ran": 1, "dir": "a", "slot": 0}"#,
        &format!("{}{}", "[".repeat(5000), "]".repeat(5000)),
        "half a line",
        "[]",
        "7",
    ] {
        limiter.log_line(line);
    }
    let mut holder = limiter.hold();
    let jobs = ["a", "b"].map(|name| limiter.queue("normal", limiter.heavy(&["true"]).in_directory(name)));
    let unreadable = wait_in_line(&limiter, "queue", now_ns(), None);
    unreadable.set_permissions(Permissions::from_mode(0o000)).unwrap();
    holder.release();
    jobs.iter().for_each(|job| job.expect_exit(0));
}

#[cfg(target_os = "macos")]
mod in_a_sandbox {
    use super::*;

    #[test]
    fn the_extra_slot_opens_where_the_memory_level_is_denied() {
        let limiter = Limiter::new(1).with_headroom().set("HEAVY_MIN_FREE", "1");
        let _holder = limiter.hold();
        let rules = r#"(deny sysctl-read (sysctl-name "kern.memorystatus_level"))"#;
        let job = limiter.sandboxed(rules, &["sh", "-c", r#"echo "$HEAVY_HELD""#]).expect_exit(0);
        assert!(job.stdout().starts_with("1 "), "{}", job.stdout());
    }

    #[test]
    fn a_job_runs_where_the_load_is_denied() {
        let limiter = Limiter::new(1).with_headroom();
        let rules = r#"(deny sysctl-read (sysctl-name "vm.loadavg"))"#;
        limiter.sandboxed(rules, &["sh", "-c", "exit 7"]).expect_exit(7);
    }

    #[test]
    fn a_job_waits_for_another_slot_where_an_unused_one_is_denied() {
        let limiter = Limiter::new(2).with_headroom();
        let mut holder = limiter.hold();
        let extra_slot = limiter.directory().join("slot-2.lock");
        let rules = format!(r#"(deny file-write* (literal "{}"))"#, extra_slot.display());
        let job = limiter.queue("normal", limiter.sandboxed(&rules, &["true"]));
        assert!(!extra_slot.exists());
        holder.release();
        job.expect_exit(0);
    }

    #[test]
    fn waiters_that_disagree_about_use_leave_no_slot_free() {
        let limiter = Limiter::new(2);
        limiter.log_job("normal", "a", 900.0, 0.0);
        let mut holder = limiter.hold();
        let first = limiter.queue("normal", limiter.heavy(&["true"]).in_directory("a"));
        // The first lets the second go, which cannot read the log and lets the first go.
        let log = limiter.directory().join("log.jsonl");
        let rules = format!(r#"(deny file-read* (literal "{}"))"#, log.display());
        let second = limiter.queue("normal", limiter.sandboxed(&rules, &["true"]).in_directory("b"));
        holder.release();
        [first, second].iter().for_each(|job| job.expect_exit(0));
    }
}
