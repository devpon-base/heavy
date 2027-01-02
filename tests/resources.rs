//! Named resources: one job at a time may use each, in either lane.

mod common;

use common::{CONFIG, HOLD, Launch, Limiter, says};

fn needs(limiter: &Limiter, resource: &str, script: &str) -> Launch {
    limiter.heavy(&["--resource", resource, "sh", "-c", script])
}

/// A job that needs the resource `license`.
fn licensed(limiter: &Limiter, script: &str) -> Launch {
    needs(limiter, "license", script)
}

fn short_and_licensed(limiter: &Limiter, script: &str) -> Launch {
    limiter.heavy(&["--short", "--resource", "license", "sh", "-c", script])
}

#[test]
fn one_job_at_a_time_uses_a_resource_and_its_waiters_do_not_hold_up_the_queue() {
    let config = format!("{CONFIG}[resource.license]\nmatch = [\"-license-server\"]\n");
    let limiter = Limiter::new(4).configured(&config);
    let script = |name: &str| format!("{}; {}", says(&format!("{name}+")), says(&format!("{name}-")));
    let mut a = licensed(&limiter, &format!("{}; {HOLD}; {}", says("a+"), says("a-"))).hold();
    // A flag that the configuration names marks a job as well as the option does, in any case.
    let b = limiter.queue("license", limiter.sh(&script("b")).arg("editor").arg("-License-Server"));
    limiter.tool("build", &format!("#!/bin/sh\n# heavy: resource=license\n{}\n", script("c")));
    let c = limiter.queue("license", limiter.heavy(&["build"]));
    limiter.sh(&says("other")).expect_exit(0);
    a.release();
    [a, b, c].iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["a+", "other", "a-", "b+", "b-", "c+", "c-"]);
}

#[test]
fn a_job_that_waited_for_a_resource_keeps_its_place_among_the_normal_jobs() {
    let limiter = Limiter::new(2);
    let mut holder = licensed(&limiter, HOLD).hold();
    let keeps_its_slot = |name: &str| format!("{}; cat", says(name));
    let mut waited = limiter.queue("license", licensed(&limiter, &keeps_its_slot("waited")).until_released());
    let mut later = ["first", "second", "third"]
        .map(|name| limiter.queue("normal", limiter.sh(&keeps_its_slot(name)).until_released()));
    holder.release();
    common::wait_until("the next job", || !limiter.trace().is_empty());
    // The first of the others can take the slot before the older job has seen that the resource is free.
    if limiter.trace() == ["first"] {
        limiter.wait_for_waiting("normal", 3);
        later[0].release();
        limiter.wait_for_trace(&["first", "waited"]);
    }
    assert_eq!(limiter.trace().last().unwrap(), "waited");
    waited.release();
    later.iter_mut().for_each(|job| job.release());
    later.iter().for_each(|job| job.expect_exit(0));
}

#[test]
fn a_killed_user_of_a_resource_or_a_killed_waiter_gives_its_turn_up() {
    let limiter = Limiter::new(4);
    let holder = licensed(&limiter, HOLD).hold();
    let waiter = limiter.queue("license", licensed(&limiter, "true"));
    for job in [&waiter, &holder] {
        job.signal(libc::SIGKILL);
        job.expect_exit(128 + libc::SIGKILL);
    }
    licensed(&limiter, "exit 7").expect_exit(7);
}

#[test]
fn a_nested_job_runs_with_the_resource_of_the_job_around_it() {
    for nested in ["heavy", "env -u HEAVY_HELD -u HEAVY_LENDER heavy"] {
        let limiter = Limiter::new(4);
        let script = format!("{nested} --resource license sh -c 'exit 7'; exit $?");
        licensed(&limiter, &script).expect_exit(7);
    }
}

#[test]
fn a_nested_job_goes_before_an_older_one_that_waits_for_the_slot_around_it() {
    let limiter = Limiter::new(1);
    let nested = format!("heavy --resource gpu sh -c '{}; exit 7'; exit $?", says("nested"));
    let mut outer = limiter.sh(&format!("{HOLD}; {nested}")).hold();
    let older = limiter.queue("gpu", needs(&limiter, "gpu", &says("older")));
    limiter.wait_for_waiting("normal", 1);
    outer.release();
    outer.expect_exit(7);
    older.expect_exit(0);
    assert_eq!(limiter.trace(), ["nested", "older"]);
}

#[test]
fn a_nested_job_waits_for_a_second_resource_whose_name_sorts_after_the_first() {
    let limiter = Limiter::new(4);
    let mut holder = needs(&limiter, "b", &format!("{HOLD}; {}", says("holder"))).hold();
    let script = format!("heavy --resource b sh -c '{}; exit 7'; exit $?", says("nested"));
    let job = needs(&limiter, "a", &script).start();
    common::wait_until("the nested job to wait", || job.stderr().contains("one job at a time may use b"));
    assert!(limiter.trace().is_empty());
    holder.release();
    job.expect_exit(7);
    assert_eq!(limiter.trace(), ["holder", "nested"]);
}

#[test]
fn a_nested_job_is_refused_a_second_resource_whose_name_sorts_before_the_first() {
    let limiter = Limiter::new(4);
    let holder = needs(&limiter, "a", HOLD).hold();
    // The job that holds `a` may itself wait for `b`.
    let job = needs(&limiter, "b", &format!("heavy --resource a sh -c '{}'; exit $?", says("nested"))).expect_exit(125);
    assert!(holder.is_running());
    assert!(job.stderr().contains("could deadlock"), "{}", job.stderr());
    assert!(limiter.trace().is_empty());
}

/// `b` is free, but the older waiter in its line cannot go on before the outer job gives `a` back.
#[test]
fn a_nested_job_takes_a_free_resource_past_a_waiter_that_needs_the_resource_around_it() {
    let limiter = Limiter::new(4);
    let nested = format!("heavy --resource b sh -c '{}; exit 7'; exit $?", says("nested"));
    let mut outer = needs(&limiter, "a", &format!("{HOLD}; {nested}")).hold();
    let both = ["--resource", "a", "--resource", "b", "sh", "-c", &says("both")];
    let older = limiter.queue("b", limiter.heavy(&both));
    outer.release();
    outer.expect_exit(7);
    older.expect_exit(0);
    assert_eq!(limiter.trace(), ["nested", "both"]);
}

/// The second nested job waits for the slot that the first one borrows, and the first one needs the resource.
#[test]
fn a_step_of_a_borrower_takes_a_resource_that_the_next_borrower_waits_for() {
    let limiter = Limiter::new(1);
    let cleared = "env -u HEAVY_HELD -u HEAVY_LENDER -u HEAVY_RESOURCES heavy";
    let step = format!("{}; wait-for go; heavy --resource gpu sh -c \"{}\"", says("first"), says("step"));
    let first = format!("{cleared} sh -c '{step}' &");
    let second = format!("wait-for second; {cleared} --resource gpu sh -c '{}' & wait", says("second"));
    let outer = limiter.sh(&format!("{first} {second}")).start();
    limiter.wait_for_trace(&["first"]);
    limiter.touch("second");
    limiter.wait_for_waiting("normal", 1);
    limiter.touch("go");
    outer.expect_exit(0);
    assert_eq!(limiter.trace(), ["first", "step", "second"]);
}

/// The step has the env of its job and no longer its process tree, like one in a terminal multiplexer.
#[test]
fn a_step_that_lost_its_parent_runs_with_the_resource_of_its_job() {
    let limiter = Limiter::new(2);
    let step = format!("sleep 0.5; heavy --resource license sh -c '{}'", says("step"));
    let job = licensed(&limiter, &format!("(({step}) &); wait-for end")).start();
    limiter.wait_for_trace(&["step"]);
    assert!(job.is_running());
    limiter.touch("end");
}

/// The borrower waits for the resource of the step, so the step must not wait for the borrower.
#[test]
fn a_job_in_a_step_with_a_resource_does_not_wait_for_the_borrowed_slot() {
    let limiter = Limiter::new(1);
    let cleared = "env -u HEAVY_HELD -u HEAVY_LENDER -u HEAVY_RESOURCES heavy";
    let inner = format!("test -n \"$HEAVY_HELD\" && {}", says("inner"));
    limiter.tool("step", &format!("#!/bin/sh\n{}\nwait-for go\n{cleared} sh -c '{inner}'\n", says("step")));
    limiter
        .tool("borrower", &format!("#!/bin/sh\n{}\nheavy --resource r sh -c '{}'\n", says("borrower"), says("last")));
    let script = format!("heavy --resource r step & wait-for second; {cleared} borrower & wait");
    let outer = limiter.sh(&script).start();
    limiter.wait_for_trace(&["step"]);
    limiter.touch("second");
    limiter.wait_for_trace(&["step", "borrower"]);
    limiter.touch("go");
    outer.expect_exit(0);
    assert_eq!(limiter.trace(), ["step", "borrower", "inner", "last"]);
}

/// A short job that starts again has the same pid, and a process of its first start can still carry the env of that one.
#[test]
fn a_saved_env_gives_no_share_in_a_resource_that_was_taken_again() {
    let limiter = Limiter::new(4);
    // Not this process: a holder that runs around a job shares with it, whatever the env says.
    let other_job = limiter.sh("sleep 100").start();
    let pid = other_job.pid();
    let holder = limiter.lock_file("r.lock", &format!("pid {pid} since 10:00:00 in app: go test\n200\n"));
    let with_env = |start: u32| {
        needs(&limiter, "r", &says(&format!("from-{start}"))).env("HEAVY_RESOURCES", format!("r:{pid}:{start}"))
    };
    with_env(200).expect_exit(0);
    let stale = limiter.queue("r", with_env(100));
    limiter.assert_trace_stays(&["from-200"]);
    drop(holder);
    stale.expect_exit(0);
}

/// Its slot went to another job meanwhile, and what it starts must not run in that one's slot.
#[test]
fn a_job_that_waited_for_a_resource_past_the_end_of_the_job_around_it_shares_no_slot() {
    let limiter = Limiter::new(1);
    let other_job = limiter.command(&["sleep", "100"]).start();
    let resource =
        limiter.lock_file("r.lock", &format!("pid {} since 10:00:00 in app: go test\n200\n", other_job.pid()));
    limiter.tool("step", &format!("#!/bin/sh\n{}\nheavy sh -c '{}'\n", says("step"), says("inner")));
    let outer = limiter.sh("heavy --resource r step & wait-for end").start();
    common::wait_until("the step to wait", || outer.stderr().contains("one job at a time may use r"));
    let next = limiter.sh(&format!("{}; cat; {}", says("start"), says("end"))).until_released();
    let mut next = limiter.queue("normal", next);
    limiter.touch("end");
    outer.expect_exit(0);
    limiter.wait_for_trace(&["start"]);
    drop(resource);
    limiter.wait_for_trace(&["start", "step"]);
    limiter.assert_trace_stays(&["start", "step"]);
    next.release();
    limiter.wait_for_trace(&["start", "step", "end", "inner"]);
}

/// The next holder of `db` gets it while the nested job still waits for `gpu`.
#[test]
fn a_job_that_waited_past_the_end_of_the_job_around_it_waits_for_that_ones_resource_too() {
    let limiter = Limiter::new(3);
    let mut gpu = needs(&limiter, "gpu", HOLD).hold();
    let nested = format!("heavy --resource db --resource gpu sh -c '{}' &", says("nested"));
    let outer = needs(&limiter, "db", &format!("{nested} wait-for end")).start();
    common::wait_until("the nested job", || outer.stderr().contains("may use gpu"));
    limiter.touch("end");
    outer.expect_exit(0);
    let mut next = needs(&limiter, "db", HOLD).hold();
    gpu.release();
    gpu.expect_exit(0);
    limiter.assert_trace_stays(&[]);
    next.release();
    next.expect_exit(0);
    limiter.wait_for_trace(&["nested"]);
}

#[test]
fn a_file_on_the_path_that_cannot_run_does_not_hide_the_script_that_does() {
    let limiter = Limiter::new(3);
    limiter.tool("build", &format!("#!/bin/sh\n# heavy: resource=license\n{}\n", says("build")));
    std::fs::create_dir(limiter.root.join("first")).unwrap();
    std::fs::write(limiter.root.join("first/build"), "no program").unwrap();
    let mut holder = licensed(&limiter, HOLD).hold();
    let path = format!("{}:{}:/usr/bin:/bin", limiter.root.join("first").display(), limiter.root.join("bin").display());
    let build = limiter.queue("license", limiter.heavy(&["build"]).env("PATH", &path));
    limiter.assert_trace_stays(&[]);
    holder.release();
    build.expect_exit(0);
    assert_eq!(limiter.trace(), ["build"]);
}

/// A holder of an older version writes no name, so it could be the job around this one.
#[test]
fn a_nested_job_is_refused_a_resource_whose_holder_has_no_name() {
    let limiter = Limiter::new(4);
    let _holder = limiter.lock_file("gpu.lock", "");
    let script = format!("heavy --resource gpu sh -c '{}'; exit $?", says("nested"));
    limiter.sh(&script).expect_exit(125);
    assert!(limiter.trace().is_empty());
}

#[test]
fn a_job_with_the_strictest_umask_gets_its_resource_in_an_empty_directory() {
    let limiter = Limiter::new(2);
    let empty = limiter.root.join("empty");
    std::fs::create_dir(&empty).unwrap();
    let script = "umask 0777; exec heavy --resource gpu sh -c 'exit 7'";
    limiter.command(&["sh", "-c", script]).env("HEAVY_DIR", empty).expect_exit(7);
}

#[test]
fn nested_jobs_that_boot_one_at_a_time_let_the_jobs_around_them_overlap() {
    let limiter = Limiter::new(3);
    let outer = |name: &str| {
        let boot = format!(
            "{}; wait-for {name}-may-go-on; {}",
            says(&format!("{name}-boots")),
            says(&format!("{name}-is-up"))
        );
        limiter.sh(&format!("heavy --resource sim-boot sh -c '{boot}'; wait-for end"))
    };
    let a = outer("a").start();
    limiter.wait_for_trace(&["a-boots"]);
    let b = outer("b").start();
    limiter.assert_trace_stays(&["a-boots"]);
    limiter.touch("a-may-go-on");
    limiter.wait_for_trace(&["a-boots", "a-is-up", "b-boots"]);
    assert!(a.is_running(), "the boot is over, and the job around it goes on beside the next boot");
    limiter.touch("b-may-go-on");
    limiter.touch("end");
    [a, b].iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["a-boots", "a-is-up", "b-boots", "b-is-up"]);
}

#[test]
fn a_suspended_waiter_lets_the_next_user_go_and_still_gets_its_turn() {
    let limiter = Limiter::new(2);
    let mut holder = limiter.hold();
    let suspended = limiter.queue("license", licensed(&limiter, &says("suspended")));
    limiter.wait_for_waiting("normal", 1);
    suspended.signal(libc::SIGSTOP);
    let next = licensed(&limiter, &format!("{}; cat; {}", says("next"), says("ended"))).until_released();
    let mut next = limiter.queue("license", next);
    holder.release();
    limiter.wait_for_trace(&["next"]);
    suspended.signal(libc::SIGCONT);
    // It leaves the line of the slot while the resource is busy, so that it does not hold up this one.
    limiter.wait_for_waiting("normal", 0);
    let other = limiter.queue("normal", limiter.heavy(&["true"]));
    next.release();
    [next, suspended, other].iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["next", "ended", "suspended"]);
}

#[test]
fn a_waiter_gets_its_turn_after_another_one_deletes_the_ticket_it_gave_back() {
    let limiter = Limiter::new(2);
    let mut holder = limiter.hold();
    let older = limiter.queue("license", licensed(&limiter, "true"));
    limiter.wait_for_waiting("normal", 1);
    older.signal(libc::SIGSTOP);
    let waiter = limiter.queue("normal", licensed(&limiter, "exit 7"));
    let its_ticket =
        || limiter.tickets("normal").into_iter().find(|name| name.ends_with(&format!("-{}", waiter.pid())));
    let given_back = its_ticket().unwrap();
    older.signal(libc::SIGCONT);
    common::wait_until("the waiter to let the older one go", || its_ticket().is_none());
    older.signal(libc::SIGKILL);
    common::wait_until("the waiter to queue again", || its_ticket().is_some());
    // What a waiter that judged the old ticket before this, and was slow, does only now.
    let _ = std::fs::remove_file(limiter.directory().join("queue").join(given_back));
    holder.release();
    waiter.expect_exit(7);
}

#[test]
fn a_short_job_waits_for_a_resource_that_a_normal_job_uses() {
    let limiter = Limiter::new(4);
    let mut holder = licensed(&limiter, &format!("{HOLD}; {}", says("holder"))).hold();
    let short = limiter.queue("license", short_and_licensed(&limiter, &format!("{}; exit 7", says("short"))));
    holder.release();
    short.expect_exit(7);
    assert_eq!(limiter.trace(), ["holder", "short"]);
}

#[test]
fn a_short_job_over_its_limit_waits_for_its_resource_again() {
    let limiter = Limiter::new(4).short_limit("1");
    let mut holder = licensed(&limiter, HOLD).hold();
    let script = r#"echo short >> "$TRACE"; [ -e "$ROOT/again" ] || { touch "$ROOT/again"; sleep 120; }"#;
    let short = limiter.queue("license", short_and_licensed(&limiter, script));
    let normal = limiter.queue("license", licensed(&limiter, &says("normal")));
    holder.release();
    [short, normal].iter().for_each(|job| job.expect_exit(0));
    assert_eq!(limiter.trace(), ["short", "normal", "short"]);
}

#[cfg(target_os = "macos")]
mod in_a_sandbox {
    use super::*;

    const HIDE_THE_PROCESS_TREE: &str = "(deny process-info-pidinfo)";

    #[test]
    fn a_nested_job_runs_with_the_resource_around_it_where_the_process_tree_is_hidden() {
        let limiter = Limiter::new(4);
        let script = "env -u HEAVY_HELD -u HEAVY_LENDER heavy --resource license sh -c 'exit 7'; exit $?";
        let words = ["--resource", "license", "sh", "-c", script];
        limiter.sandboxed(HIDE_THE_PROCESS_TREE, &words).expect_exit(7);
    }

    #[test]
    fn a_job_in_a_sandbox_runs_with_the_resource_of_the_job_around_the_sandbox() {
        let limiter = Limiter::new(4);
        let script = r#"sandbox-exec -p "$PROFILE" heavy --resource license sh -c 'exit 7'; exit $?"#;
        let profile = common::sandbox_profile(HIDE_THE_PROCESS_TREE);
        licensed(&limiter, script).env("PROFILE", profile).expect_exit(7);
    }
}
