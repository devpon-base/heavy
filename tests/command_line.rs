//! What a user gives `heavy` and gets back: arguments, streams, exit codes, the env and the configuration file.

mod common;

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::process::Stdio;

use common::{HEAVY, HOLD, Limiter, says, within_deadline};

#[test]
fn heavy_ends_with_the_exit_code_of_its_job() {
    let limiter = Limiter::new(2);
    limiter.sh("exit 7").expect_exit(7);
    limiter.heavy(&["true"]).expect_exit(0);
    limiter.heavy(&["/no/such/program"]).expect_exit(127);
    limiter.heavy(&["/"]).expect_exit(126);
}

#[test]
fn a_signal_the_caller_ignores_stays_ignored_in_the_job() {
    let limiter = Limiter::new(1);
    let hang_up_own = r#"trap '' HUP; exec "$@""#;
    let job = ["sh", "-c", hang_up_own, "sh", HEAVY, "sh", "-c", "kill -HUP $$; exit 7"];
    limiter.command(&job).expect_exit(7);
}

#[test]
fn a_signal_that_asks_the_job_for_something_reaches_it_and_keeps_heavy() {
    let limiter = Limiter::new(1);
    let script = format!("trap '{}; exit 7' USR1; {}; while :; do sleep 0.05; done", says("asked"), says("ready"));
    let job = limiter.sh(&script).start();
    limiter.wait_for_trace(&["ready"]);
    job.signal(libc::SIGUSR1);
    job.expect_exit(7);
    assert_eq!(limiter.trace(), ["ready", "asked"]);
}

/// A shell goes on with its loop after a command that handled the interrupt and exited.
#[test]
fn an_interrupt_ends_heavy_by_the_signal_that_ended_its_job() {
    let limiter = Limiter::new(1);
    let job = limiter.sh("echo running; exec cat").hold();
    job.signal(libc::SIGINT);
    assert_eq!(job.ended_by(), Some(libc::SIGINT));
}

#[test]
fn heavy_ends_by_whichever_signal_ended_its_job() {
    let limiter = Limiter::new(1);
    let job = limiter.sh("echo running; exec cat").hold();
    job.signal(libc::SIGUSR1);
    assert_eq!(job.ended_by(), Some(libc::SIGUSR1));
    assert_eq!(limiter.sh("kill -TERM $$").start().ended_by(), Some(libc::SIGTERM));
}

#[test]
fn a_caller_that_ignores_its_children_still_gets_the_exit_code() {
    let limiter = Limiter::new(1);
    // SAFETY: `signal` takes plain numbers.
    let ignore_children = || unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) != libc::SIG_ERR };
    limiter.sh("exit 7").after(ignore_children).expect_exit(7);
}

#[test]
fn a_waiting_job_does_not_print_the_arguments_of_another() {
    let limiter = Limiter::new(1);
    let mut holder = limiter.sh(&format!("{HOLD}; : secret-argument")).hold();
    let waiter = limiter.queue("normal", limiter.sh("true"));
    common::wait_until("the waiter to say so", || waiter.stderr().contains("slots busy"));
    assert!(!waiter.stderr().contains("secret-argument"), "{}", waiter.stderr());
    holder.release();
    waiter.expect_exit(0);
}

#[test]
fn a_slot_that_can_never_be_taken_ends_the_wait() {
    let limiter = Limiter::new(1);
    std::fs::create_dir(limiter.directory().join("slot-0.lock")).unwrap();
    limiter.sh("true").expect_exit(125);
}

#[test]
fn a_job_with_a_strict_umask_leaves_its_slot_open_to_the_next_one() {
    let limiter = Limiter::new(1);
    for _ in 0..2 {
        limiter.command(&["sh", "-c", "umask 0777; exec heavy true"]).expect_exit(0);
    }
    limiter.sh("exit 7").expect_exit(7);
}

#[test]
fn a_relative_state_directory_is_refused() {
    let limiter = Limiter::new(1).set("HEAVY_DIR", "state");
    let job = limiter.heavy(&["true"]).expect_exit(125);
    assert!(job.stderr().contains("HEAVY_DIR must be an absolute path"), "{}", job.stderr());
}

#[test]
fn wrong_usage_exits_2_and_shows_the_usage() {
    let limiter = Limiter::new(2);
    for words in [&[][..], &["--short"], &["--no-such-option", "true"]] {
        let job = limiter.heavy(words).expect_exit(2);
        assert!(job.stderr().contains("Usage: heavy"), "{}", job.stderr());
    }
}

#[test]
fn an_invalid_configuration_file_is_reported_and_loses_no_job() {
    let limiter = Limiter::new(2).configured("slots = 0\n");
    let job = limiter.sh("exit 7").expect_exit(7);
    assert!(job.stderr().contains("slots must be"), "{}", job.stderr());
    let config = limiter.heavy(&["--config"]).expect_exit(2);
    assert!(config.stdout().contains("slots = 2  (HEAVY_SLOTS)"), "{}", config.stdout());
    limiter.configured("slots = 3\n").heavy(&["--config"]).expect_exit(0);
}

#[test]
fn a_misspelled_key_does_not_take_the_limit_beside_it_away() {
    let config = "slots = 1\nshrot_seconds = 5\noverload = { hold_seconds = 0 }\n";
    let limiter = Limiter::new(4).unset("HEAVY_SLOTS").configured(config);
    let mut holder = limiter.hold();
    let second = limiter.queue("normal", limiter.heavy(&["true"]));
    assert!(second.stderr().contains("shrot_seconds is not a known key"), "{}", second.stderr());
    holder.release();
    second.expect_exit(0);
}

#[test]
fn an_argument_that_is_not_text_reaches_the_job() {
    let limiter = Limiter::new(1);
    let job = limiter.sh(r#"printf %s "$1""#).arg("sh").arg(OsStr::from_bytes(b"bad-\xff")).expect_exit(0);
    assert_eq!(job.stdout_bytes(), b"bad-\xff");
}

#[test]
fn heavy_needs_no_program_on_the_path() {
    let limiter = Limiter::new(2);
    let _holder = limiter.hold();
    let script = r#"unset HEAVY_HELD; "$HEAVY" /bin/sh -c 'exit 7'; exit $?"#;
    let launch = limiter.heavy(&["--short", "/bin/sh", "-c", script]);
    launch.env("PATH", "/no/such/directory").env("HEAVY", HEAVY).expect_exit(7);
}

#[test]
fn a_job_that_removes_its_directory_keeps_its_exit_code() {
    let limiter = Limiter::new(1);
    limiter.sh(r#"rmdir "$ROOT/gone"; exit 5"#).in_directory("gone").expect_exit(5);
    assert!(!limiter.root.join("gone").exists());
}

#[test]
fn a_waiting_job_runs_after_the_reader_of_its_stderr_is_gone() {
    let limiter = Limiter::new(1);
    let mut holder = limiter.hold();
    let mut job = limiter.sh("exit 7").with_stderr(Stdio::piped()).start();
    let mut stderr = BufReader::new(job.take_stderr());
    let (line, stderr) = within_deadline("the job to say that it waits", move || {
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        (line, stderr)
    });
    assert!(line.contains("waiting"), "{line}");
    drop(stderr);
    holder.release();
    job.expect_exit(7);
}

#[test]
fn a_waiting_job_runs_while_nobody_reads_its_full_stderr() {
    let limiter = Limiter::new(1);
    let mut holder = limiter.hold();
    let (_never_read, mut full) = UnixStream::pair().unwrap();
    full.set_nonblocking(true).unwrap();
    let error = loop {
        if let Err(error) = full.write(&[b'x'; 512]) {
            break error;
        }
    };
    assert_eq!(error.kind(), ErrorKind::WouldBlock);
    full.set_nonblocking(false).unwrap();
    let job = limiter.queue("normal", limiter.sh("exit 7").with_stderr(OwnedFd::from(full)));
    holder.release();
    job.expect_exit(7);
}
