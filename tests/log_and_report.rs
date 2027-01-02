//! What the limiter tells about its jobs: the log, `--report` and `--status`.

mod common;

use std::time::Instant;

use common::{HOLD, Limiter, wait_until};

#[test]
fn the_log_times_a_job() {
    let limiter = Limiter::new(2);
    let began = Instant::now();
    limiter.sh("sleep 0.5; exit 3").expect_exit(3);
    let elapsed = began.elapsed().as_secs_f64();
    let [[lane, job, exit, waited, ran]] = &limiter.log(["lane", "job", "exit", "waited", "ran"])[..] else {
        panic!("one job is logged")
    };
    assert_eq!([lane, job, exit], ["normal", "sh", "3"]);
    let (waited, ran) = (waited.parse::<f64>().unwrap(), ran.parse::<f64>().unwrap());
    // Each of the two is rounded to a tenth.
    assert!(ran >= 0.5 && waited + ran <= elapsed + 0.1, "waited {waited}s and ran {ran}s in {elapsed}s");
}

#[test]
fn the_log_names_a_command_without_giving_an_argument_away() {
    let limiter = Limiter::new(2);
    limiter.heavy(&["true", "password=hunter2"]).expect_exit(0);
    let [[key]] = &limiter.log(["key"])[..] else { panic!("one job is logged") };
    assert!(key.len() == 8 && key.bytes().all(|byte| byte.is_ascii_hexdigit()), "{key}");
    let log = std::fs::read_to_string(limiter.directory().join("log.jsonl")).unwrap();
    assert!(!log.contains("hunter2"), "{log}");
}

#[test]
fn the_log_has_the_memory_of_all_processes_of_a_job_together() {
    let limiter = Limiter::new(2);
    // `tail` keeps the line it cannot find the end of, until the reader behind it takes it.
    let holds_40_mb = "head -c 40000000 /dev/zero | tr '\\0' x | tail -n 1 | (sleep 3.5; cat > /dev/null)";
    limiter.sh(&format!("{holds_40_mb} & {holds_40_mb} & {holds_40_mb} & wait")).expect_exit(0);
    let [[rss, peak]] = &limiter.log(["rss", "peak"])[..] else { panic!("one job is logged") };
    let (rss, peak) = (rss.parse::<f64>().unwrap(), peak.parse::<f64>().unwrap());
    assert!(peak > 110.0 && peak > 1.5 * rss, "the largest process used {rss} MB, and all of them {peak} MB");
}

#[test]
fn a_job_says_when_the_peak_of_its_memory_is_over() {
    let limiter = Limiter::new(1);
    let uses_memory = "head -c 200000000 /dev/zero | tr '\\0' x | tail -n 1 | (sleep 1.5; cat > /dev/null)";
    limiter.sh(uses_memory).expect_exit(0);
    let mut job = limiter.sh(&format!("{uses_memory}; touch used; {HOLD}")).until_released().start();
    let slot = || std::fs::read_to_string(limiter.directory().join("slot-0.lock")).unwrap();
    limiter.wait_for_file("used");
    assert!(slot().contains(" before\n"), "it is not older than the last run was at its peak: {}", slot());
    wait_until("the job says it", || slot().contains(" passed\n"));
    job.release();
    job.expect_exit(0);
    assert_eq!(slot(), "");
}

#[test]
fn the_log_says_how_many_jobs_ran_beside_each() {
    let limiter = Limiter::new(1).with_headroom();
    let mut holder = limiter.hold();
    limiter.heavy(&["true"]).expect_exit(0);
    holder.release();
    holder.expect_exit(0);
    assert_eq!(limiter.log(["job", "slot", "beside"]), [["true", "1", "1"], ["sh", "0", "0"]]);
}

#[test]
fn the_report_gives_the_wait_of_each_lane() {
    let limiter = Limiter::new(2);
    assert_eq!(limiter.heavy(&["--report"]).expect_exit(0).stdout(), "no jobs logged\n");
    limiter.heavy(&["true"]).expect_exit(0);
    limiter.heavy(&["--short", "true"]).expect_exit(0);
    let report = limiter.heavy(&["--report", "1"]).expect_exit(0).stdout();
    for lane in ["short", "normal"] {
        assert!(report.contains(&format!("{lane}: 1 jobs, median wait 0s")), "{report}");
    }
}

#[test]
fn a_report_on_a_log_it_cannot_read_says_so() {
    let limiter = Limiter::new(2);
    std::fs::create_dir(limiter.directory().join("log.jsonl")).unwrap();
    let report = limiter.heavy(&["--report"]).expect_exit(1);
    assert!(report.stderr().contains("log.jsonl"), "{}", report.stderr());
}

#[test]
fn a_look_at_the_queue_deletes_only_what_a_dead_job_left() {
    let limiter = Limiter::new(1);
    let queue = limiter.directory().join("queue");
    std::fs::create_dir_all(&queue).unwrap();
    let (foreign, draft) = (queue.join(".DS_Store"), queue.join(".00000000000000000001-00000000-999999999"));
    for path in [&foreign, &draft] {
        std::fs::File::create(path).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    }
    limiter.status();
    assert!(foreign.exists() && !draft.exists());
}

#[test]
fn the_status_has_a_line_for_each_slot() {
    let status = Limiter::new(3).status();
    assert_eq!(status, "slot 0: free\nslot 1: free\nslot 2: free\nslot 3: free\n");
}

#[test]
fn the_status_names_the_directory_of_a_job() {
    let limiter = Limiter::new(2);
    let job = limiter.sh(HOLD).in_directory("some place").hold();
    let status = limiter.status();
    assert!(status.starts_with(&format!("slot 0: busy pid {} since ", job.pid())), "{status}");
    assert!(status.contains(&format!(" in some place: sh -c {HOLD}\n")), "{status}");
}

#[test]
fn the_status_counts_every_job_that_waits_for_a_resource() {
    let limiter = Limiter::new(4);
    let licensed = |script: &str| limiter.heavy(&["--resource", "license", "sh", "-c", script]);
    let holder = licensed(HOLD).hold();
    let _waiters = [(); 2].map(|()| limiter.queue("license", licensed("true")));
    let status = limiter.status();
    assert!(status.contains(&format!("license: held by pid {}, 2 waiting\n", holder.pid())), "{status}");
}

#[test]
fn the_status_names_a_resource_that_was_never_used_but_is_waited_for() {
    let limiter = Limiter::new(2);
    let _holder = limiter.hold();
    let _waiter = limiter.queue("license", limiter.heavy(&["--resource", "license", "true"]));
    let status = limiter.status();
    assert!(status.contains("license: not held, 1 waiting\n"), "{status}");
}
