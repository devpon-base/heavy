//! Runs one job under its locks: starts it, forwards stop signals, keeps a short job to its limit, logs the run.

use std::collections::{BTreeSet, HashMap};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crate::acquire::{Acquired, Held, Want, acquire, now_ns};
use crate::classify::{self, Files};
use crate::config::Config;
use crate::journal::{self, Row};
use crate::message::say;
use crate::model::{
    DirKey, HolderText, JobId, Lane, Nesting, Pid, Place, Plan, Request, ResourceName, SlotNeed, StartId,
};
use crate::place::{self, HELD_ENV, Inherited, LENDER_ENV, RESOURCES_ENV};
use crate::policy::SlotState;
use crate::store::{Store, epoch_seconds, write_holder};
use crate::sys::{self, Exit};

const STOP_GRACE: Duration = Duration::from_secs(10);
pub const CANNOT_START: i32 = 127;
pub const CANNOT_QUEUE: i32 = 125;
pub const CUT_FOR_GOOD: i32 = 124;

pub struct Context<'a> {
    pub config: &'a Config,
    pub store: &'a Store,
    pub files: &'a dyn Files,
    pub inherited: Inherited,
    /// The working directory at the start, when it can be read.
    pub directory: Option<&'a Path>,
}

enum Outcome {
    Done(i32),
    /// A short job ran over its limit and was stopped for certain, so it starts again as a normal one.
    Again,
}

/// Runs the job and gives the exit code of `heavy`.
pub fn run(context: &Context, request: &Request) -> i32 {
    let configured = || context.config.resources.keys().cloned();
    let mut nesting = place::locate(context.store, &context.inherited, &request.needs, configured());
    let mut lane = request.lane;
    let key =
        context.directory.map(|directory| classify::command_key(directory, &request.argv, context.files).to_string());
    let mut first = true;
    loop {
        let (slot, wait_for, skipped) = match Plan::of(&request.needs, &nesting) {
            Plan::Exec { skipped } => {
                warn_of_skipped(&skipped, &nesting);
                return exec(request);
            }
            Plan::Supervise { slot, wait_for, skipped } => (slot, wait_for, skipped),
        };
        if first {
            warn_of_skipped(&skipped, &nesting);
            if lane == Lane::Normal
                && slot != SlotNeed::Shared
                && is_known_short(context, request, key.as_deref(), &nesting)
            {
                say("its last run was short, so it goes to the short lane");
                lane = Lane::Short;
            }
        }
        first = false;
        let job = Job {
            context,
            request,
            lane,
            key: key.as_deref().unwrap_or(""),
            nesting: &nesting,
            slot,
            wait_for: &wait_for,
            skipped: &skipped,
        };
        match job.run_once() {
            Outcome::Done(code) => return code,
            Outcome::Again => {
                lane = Lane::Normal;
                nesting = place::locate(context.store, &context.inherited, &request.needs, configured());
            }
        }
    }
}

fn warn_of_skipped(skipped: &BTreeSet<ResourceName>, nesting: &Nesting) {
    if skipped.is_empty() {
        return;
    }
    let names = names(skipped).join(" and ");
    let why = match nesting.place {
        Place::Top => "a sandbox hides the jobs around it, and one of them may hold it",
        Place::Shares { .. } | Place::Borrows { .. } => "it is inside another heavy job, where waiting could deadlock",
    };
    say(&format!("not waiting for {names}: {why}"));
}

/// Replaces this process with the command: it runs in the slot of the job around it.
fn exec(request: &Request) -> i32 {
    let error = Command::new(&request.argv[0]).args(&request.argv[1..]).exec();
    say(&format!("{}: {error}", request.argv[0].to_string_lossy()));
    CANNOT_START
}

/// Whether a job can go to the short lane unasked, where past the limit it is stopped and starts again.
fn is_known_short(context: &Context, request: &Request, key: Option<&str>, nesting: &Nesting) -> bool {
    let Some(key) = key else { return false };
    let env_names: Vec<String> = std::env::vars_os().map(|(name, _)| name.to_string_lossy().into_owned()).collect();
    let can_start_again =
        classify::is_restartable(&request.argv, env_names.iter().map(String::as_str), context.config, context.files)
            && !sys::stdin_reads_once()
            && !nesting.tree_hidden
            && !sys::all_pids().is_empty();
    // Half the limit leaves room for a busier machine than at the last run.
    can_start_again
        && journal::last_run(&context.store.log_path(), key)
            .is_some_and(|last| last.exit == 0 && !last.cut && last.ran <= context.config.short_seconds / 2.0)
}

struct Job<'a> {
    context: &'a Context<'a>,
    request: &'a Request,
    lane: Lane,
    key: &'a str,
    nesting: &'a Nesting,
    slot: SlotNeed,
    wait_for: &'a BTreeSet<ResourceName>,
    skipped: &'a BTreeSet<ResourceName>,
}

impl Job<'_> {
    fn run_once(&self) -> Outcome {
        let (store, config, request) = (self.context.store, self.context.config, self.request);
        let asked = Instant::now();
        let want = Want {
            lane: self.lane,
            slot: self.slot,
            wait_for: self.wait_for,
            directory: DirKey::of(request.directory_name.as_bytes()),
            tree_hidden: self.nesting.tree_hidden,
        };
        let Acquired { held, turn, held_seconds, machine } = match acquire(store, &config.policy, &want) {
            Ok(acquired) => acquired,
            Err(error) => {
                say(&format!("cannot queue in {}: {error}", store.directory().display()));
                return Outcome::Done(CANNOT_QUEUE);
            }
        };
        let waited = asked.elapsed();
        let (started, started_epoch, start_ns) = (Instant::now(), epoch_seconds(), now_ns());
        let me = sys::own_pid();
        let directory = request.directory_name.to_string_lossy();
        let text = HolderText::format(
            me,
            &sys::clock_text(),
            &directory,
            &classify::lossy_words(&request.argv).join(" "),
            start_ns,
        );
        self.name_the_holder(&held, &text, started_epoch);
        let beside = store
            .layout
            .all()
            .filter(|slot| matches!(store.slot_state(*slot), SlotState::Busy { .. }))
            .count()
            .saturating_sub(1);
        let readings_at_start = (sys::load1(), sys::free_memory_percent());

        let mut command = Command::new(&request.argv[0]);
        command.args(&request.argv[1..]);
        if let Some(grant) = &held.grant {
            let this_job = JobId { slot: grant.slot, pid: me, start: Some(StartId(start_ns)) };
            let (holder_pid, lender) = match grant.lender {
                Some(lender) => (lender.pid, format!("{lender} {me}")),
                None => (me, this_job.to_string()),
            };
            command.env(HELD_ENV, format!("{} {holder_pid}", grant.slot)).env(LENDER_ENV, lender);
        }
        if !self.wait_for.is_empty() {
            command.env(RESOURCES_ENV, place::resources_env(&self.nesting.ancestors_hold, self.wait_for));
        }
        sys::forward_stop_signals();
        // The locks are close-on-exec, so a server the job leaves running cannot hold the slot after the job ends.
        let child = match command.spawn() {
            Ok(child) => child.id(),
            Err(error) => {
                sys::stop_forwarding();
                say(&format!("{}: {error}", request.argv[0].to_string_lossy()));
                return Outcome::Done(CANNOT_START);
            }
        };
        sys::forward_to(child);
        let (sender, exits) = mpsc::channel();
        std::thread::spawn(move || sender.send(sys::wait_for_exit(child)));
        let limit = (self.lane == Lane::Short && self.slot != SlotNeed::Shared)
            .then(|| Duration::try_from_secs_f64(config.short_seconds).unwrap_or(Duration::MAX));
        let (exit, cut, stopped_whole_tree) = match limit.map(|limit| exits.recv_timeout(limit)) {
            None => (ended(exits.recv().ok()), false, true),
            Some(Ok(exit)) => (ended(Some(exit)), false, true),
            Some(Err(_)) => {
                let (exit, stopped_whole_tree) = stop_tree(child, &exits);
                (exit, true, stopped_whole_tree)
            }
        };
        let ran = started.elapsed();
        let slot = match (&held.grant, self.nesting.place) {
            (Some(grant), _) => grant.slot.0,
            (None, Place::Shares { holder }) => holder.slot.0,
            (None, _) => 0,
        };
        let rank = held.grant.as_ref().and_then(|grant| grant.rank);
        drop(held);
        let words = classify::lossy_words(&request.argv);
        let row = Row {
            lane: if self.slot == SlotNeed::Shared { "nested" } else { self.lane.name() },
            job: words[0].rsplit('/').next().unwrap_or(""),
            program: &request.program,
            key: self.key,
            directory: &directory,
            started: started_epoch,
            waited: waited.as_secs_f64(),
            ran: ran.as_secs_f64(),
            exit: exit.code,
            cut,
            slot,
            beside,
            load: (readings_at_start.0, sys::load1()),
            free_percent: (readings_at_start.1, sys::free_memory_percent()),
            resources: names(self.wait_for),
            skipped: names(self.skipped),
            cpu_seconds: exit.cpu_seconds,
            peak_rss_mb: exit.peak_rss_mb,
            held_seconds,
            turn: turn.name(),
            rank,
            idle_share: machine.idle_share,
            swap_in_bytes: machine.swap_in_bytes,
        };
        // A log that cannot be written must not cost the job its exit code.
        let _ = journal::append(&store.log_path(), &row.encode(epoch_seconds()));

        let limit_text = format!("over {:.0}s, so not a short job", config.short_seconds);
        let stopped_by_signal = sys::first_stop().is_some();
        if cut && !stopped_by_signal && sys::stdin_reads_once() {
            say(&format!("{limit_text}, and its stdin may be used up: run it again without --short"));
            return Outcome::Done(CUT_FOR_GOOD);
        }
        if cut && !stopped_by_signal && !stopped_whole_tree {
            say(&format!(
                "{limit_text}, and a sandbox keeps heavy from stopping all of it: run it again without --short"
            ));
            return Outcome::Done(CUT_FOR_GOOD);
        }
        if cut && !stopped_by_signal {
            say(&format!("{limit_text}: starting it again as a normal one"));
        }
        match (sys::stop_forwarding(), cut) {
            (Some(signal), true) => Outcome::Done(128 + signal),
            (None, true) => Outcome::Again,
            (_, false) => Outcome::Done(exit.code),
        }
    }

    /// Writes this job's text into each lock it holds. Text left in the slot is of a job whose `heavy` was
    /// killed before it could log, so that job gets its log line here.
    fn name_the_holder(&self, held: &Held, text: &str, now: f64) {
        let store = self.context.store;
        for (_, lock) in &held.resources {
            let _ = write_holder(lock, text);
        }
        if let Some(grant) = &held.grant {
            match write_holder(&grant.lock, text) {
                Ok(Some(left)) => {
                    let _ = journal::append(&store.log_path(), &journal::lost_row(&left, grant.slot, now));
                }
                Ok(None) => {}
                Err(error) => say(&format!(
                    "cannot name the holder of slot {}, so jobs nested in this one will queue: {error}",
                    grant.slot
                )),
            }
        }
    }
}

fn names(set: &BTreeSet<ResourceName>) -> Vec<&str> {
    set.iter().map(ResourceName::as_str).collect()
}

fn ended(exit: Option<std::io::Result<Exit>>) -> Exit {
    match exit {
        Some(Ok(exit)) => exit,
        failed => {
            let why = failed.and_then(Result::err).map_or("its watcher ended".to_owned(), |error| error.to_string());
            say(&format!("cannot tell how the job ended: {why}"));
            Exit { code: 1, cpu_seconds: 0.0, peak_rss_mb: 0.0 }
        }
    }
}

/// Stops a short job and what it started: killing a package manager alone leaves its runtime running.
///
/// The job stays in the process group of `heavy`, so whatever kills that group ends the job too. The flag is
/// false when a sandbox hid or protected what the job started, which may then still run.
fn stop_tree(child: Pid, exits: &Receiver<std::io::Result<Exit>>) -> (Exit, bool) {
    let parents: HashMap<Pid, Pid> =
        sys::all_pids().into_iter().filter_map(|pid| Some((pid, sys::process(pid)?.parent))).collect();
    let mut tree = vec![child];
    let mut next = 0;
    while let Some(&parent) = tree.get(next) {
        let children: Vec<Pid> = parents
            .iter()
            .filter(|(pid, its_parent)| **its_parent == parent && !tree.contains(pid))
            .map(|(pid, _)| *pid)
            .collect();
        tree.extend(children);
        next += 1;
    }
    let mut stopped_all = parents.get(&child) == Some(&sys::own_pid());
    let mut exit = None;
    for signal in [sys::SIGTERM, sys::SIGKILL] {
        // The job's own pid is free for reuse once it was waited for.
        for pid in tree.iter().filter(|pid| exit.is_none() || **pid != child) {
            if sys::send_signal(*pid, signal).is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied) {
                stopped_all = false;
            }
        }
        if exit.is_none() {
            exit = exits.recv_timeout(STOP_GRACE).ok();
        }
    }
    // What no signal could stop yet still needs its slot.
    (ended(exit.or_else(|| exits.recv().ok())), stopped_all)
}
