//! Runs one job under its locks: starts it, forwards stop signals, keeps a short job to its limit, logs the run.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crate::acquire::{Acquired, Held, Want, acquire, now_ns};
use crate::classify::{self, Files};
use crate::config::Config;
use crate::journal::{self, PastRun, Row};
use crate::message::say;
use crate::model::{
    Demand, DirKey, HeldBy, HolderText, JobId, Lane, Nesting, Pid, Place, Plan, Request, ResourceName, SlotNeed,
    StartId,
};
use crate::place::{self, HELD_ENV, Inherited, LENDER_ENV, RESOURCES_ENV};
use crate::policy::SlotState;
use crate::store::{Store, epoch_seconds, rewrite_holder, write_holder};
use crate::sys::{self, Exit};

const STOP_GRACE: Duration = Duration::from_secs(10);
const STOP_LOOK: Duration = Duration::from_millis(50);
pub const NOT_FOUND: i32 = 127;
pub const CANNOT_EXECUTE: i32 = 126;
pub const CANNOT_QUEUE: i32 = 125;
pub const CUT_FOR_GOOD: i32 = 124;
/// A stopped check costs the whole limit, so one long run among the last few keeps a command out of the short lane.
const RUNS_TO_JUDGE_BY: usize = 5;
/// When the memory of a job is read after its start, and then once in every last step: many jobs peak early.
const MEASURE_AFTER: [Duration; 3] = [Duration::from_millis(50), Duration::from_millis(250), Duration::from_secs(1)];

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
    /// A job around this one ended while it waited, with a resource this one relied on. So it looks where it is again.
    Uncovered,
}

/// Runs the job and gives the exit code of `heavy`.
pub fn run(context: &Context, request: &Request) -> i32 {
    let configured = || context.config.resources.keys().cloned();
    let mut nesting = place::locate(context.store, &context.inherited, &request.needs, configured());
    let mut lane = request.lane;
    let key =
        context.directory.map(|directory| classify::command_key(directory, &request.argv, context.files).to_string());
    let group = context.directory.map(|directory| classify::group_key(directory, &request.program, context.files));
    let mut known = None;
    let mut first = true;
    loop {
        let (slot, wait_for, may_wait) = match Plan::of(&request.needs, &nesting) {
            Plan::Exec => return exec(context, request, &nesting),
            Plan::Supervise { slot, wait_for, may_wait } => (slot, wait_for, may_wait),
        };
        if first
            && context.config.auto_short
            && lane == Lane::Normal
            && slot != SlotNeed::Shared
            && is_known_short(context, request, key.as_deref(), &nesting)
        {
            say("its last runs were short, so it goes to the short lane");
            lane = Lane::Short;
        }
        first = false;
        let (demand, grows_for) = *known.get_or_insert_with(|| {
            let log = context.store.log_path();
            let known = group.and_then(|group| journal::forecast(&log, group, journal::HISTORY_LOG_BYTES));
            let (forecast, grows_for) = known.unzip();
            (Demand { group, forecast, is_past_peak: false }, grows_for)
        });
        let job = Job {
            context,
            request,
            lane,
            key: key.as_deref().unwrap_or(""),
            demand,
            grows_for,
            nesting: &nesting,
            slot,
            wait_for: &wait_for,
            may_wait,
        };
        match job.run_once() {
            Outcome::Done(code) => return code,
            Outcome::Again => lane = Lane::Normal,
            Outcome::Uncovered => {}
        }
        nesting = place::locate(context.store, &context.inherited, &request.needs, configured());
    }
}

/// Replaces this process with the command: it runs in the slot of the job around it.
fn exec(context: &Context, request: &Request, nesting: &Nesting) -> i32 {
    let mut command = Command::new(&request.argv[0]);
    name_shared_slot(&mut command, context, nesting.place);
    name_resources(&mut command, &nesting.ancestors_hold.held);
    let error = command.args(&request.argv[1..]).exec();
    cannot_start(request, &error)
}

/// Tells a job in the slot of another which job that is. Its caller may have cleared the env.
fn name_shared_slot(command: &mut Command, context: &Context, place: Place) {
    let Place::Shares(slot) = place else { return };
    if let Some((held, lender)) = place::shared_slot_env(context.store, slot) {
        command.env(HELD_ENV, held).env(LENDER_ENV, lender);
    }
}

/// Tells a job which resources it and the jobs around it hold. With none, the env stays as it is.
fn name_resources(command: &mut Command, held: &BTreeMap<ResourceName, HeldBy>) {
    if !held.is_empty() {
        command.env(RESOURCES_ENV, place::resources_env(held));
    }
}

/// Says why the command did not start, and gives the exit code a shell would.
fn cannot_start(request: &Request, error: &std::io::Error) -> i32 {
    say(&format!("{}: {error}", request.argv[0].to_string_lossy()));
    if error.kind() == ErrorKind::NotFound { NOT_FOUND } else { CANNOT_EXECUTE }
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
    if !can_start_again {
        return false;
    }
    // Half the limit leaves room for a busier machine than at the runs before.
    let was_short = |run: &PastRun| !run.cut && run.ran <= context.config.short_seconds / 2.0;
    let runs = journal::past_runs(&context.store.log_path(), key, RUNS_TO_JUDGE_BY);
    runs.first().is_some_and(|last| last.exit == 0) && runs.iter().all(was_short)
}

struct Job<'a> {
    context: &'a Context<'a>,
    request: &'a Request,
    lane: Lane,
    key: &'a str,
    demand: Demand,
    /// The age by which each of the last runs was done with much memory.
    grows_for: Option<Duration>,
    nesting: &'a Nesting,
    slot: SlotNeed,
    wait_for: &'a BTreeSet<ResourceName>,
    may_wait: bool,
}

impl Job<'_> {
    fn run_once(&self) -> Outcome {
        let (store, config, request) = (self.context.store, self.context.config, self.request);
        let asked = Instant::now();
        let want = Want {
            lane: self.lane,
            slot: self.slot,
            wait_for: self.wait_for,
            may_wait_for_resources: self.may_wait,
            directory: DirKey::of(request.directory_name.as_bytes()),
            tree_hidden: self.nesting.tree_hidden,
            demand: self.demand,
        };
        let Acquired { mut held, news, turn, held_seconds, machine } = match acquire(store, &config.policy, &want) {
            Ok(acquired) => acquired,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                say(&error.to_string());
                return Outcome::Done(CANNOT_QUEUE);
            }
            Err(error) => {
                say(&format!("cannot queue in {}: {error}", store.directory().display()));
                return Outcome::Done(CANNOT_QUEUE);
            }
        };
        if !place::still_covers(store, &request.needs, &self.nesting.ancestors_hold) {
            return Outcome::Uncovered;
        }
        let waited = asked.elapsed();
        let (started, started_epoch, start_ns) = (Instant::now(), epoch_seconds(), now_ns());
        let me = sys::own_pid();
        let directory = request.directory_name.to_string_lossy();
        let (clock, words) = (sys::clock_text(), classify::lossy_words(&request.argv).join(" "));
        let text_with = |demand| HolderText::format(me, &clock, &directory, &words, start_ns, Some(demand));
        let text = text_with(self.demand);
        self.name_the_holder(&held, &text, started_epoch);
        if let Some(grant) = &mut held.grant {
            grant.starting = None;
        }
        if let Some(news) = news {
            say(&news);
        }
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
        } else {
            name_shared_slot(&mut command, self.context, self.nesting.place);
        }
        let this_heavy = HeldBy { pid: me, start: Some(StartId(start_ns)) };
        let mut resources = self.nesting.ancestors_hold.held.clone();
        resources.extend(self.wait_for.iter().map(|name| (name.clone(), this_heavy)));
        name_resources(&mut command, &resources);
        let limit = (self.lane == Lane::Short && self.slot != SlotNeed::Shared)
            .then(|| Duration::try_from_secs_f64(config.short_seconds).unwrap_or(Duration::MAX));
        sys::forward_stop_signals();
        // The locks are close-on-exec, so a server the job leaves running cannot hold the slot after the job ends.
        let child = match command.spawn() {
            Ok(child) => child.id(),
            Err(error) => {
                sys::stop_forwarding();
                return Outcome::Done(cannot_start(request, &error));
            }
        };
        sys::forward_to(child);
        let (sender, exits) = mpsc::channel();
        let watcher = std::thread::Builder::new().spawn({
            let sender = sender.clone();
            move || sender.send(sys::wait_for_exit(child))
        });
        if watcher.is_err() {
            // No thread to spare: the job goes on under its locks, without a limit.
            let _ = sender.send(sys::wait_for_exit(child));
        }
        // A job can end just after the limit passed, and then it must not start again.
        let mut may_peak = held.grant.is_some();
        let (in_time, memory) = measure_until(&exits, child, started, limit, |memory, age| {
            if may_peak && self.is_past_peak(memory, age) {
                may_peak = false;
                let text = text_with(Demand { is_past_peak: true, ..self.demand });
                held.grant.iter().for_each(|grant| rewrite_holder(&grant.lock, &text));
            }
        });
        let (exit, cut, stopped_whole_tree) = match in_time.or_else(|| exits.try_recv().ok()) {
            Some(exit) => (ended(Some(exit)), false, true),
            None => stop_tree(child, &exits),
        };
        let ran = started.elapsed();
        let slot = match (&held.grant, self.nesting.place) {
            (Some(grant), _) => grant.slot.0,
            (None, Place::Shares(slot)) => slot.index.0,
            (None, _) => 0,
        };
        let rank = held.grant.as_ref().and_then(|grant| grant.rank);
        drop(held);
        let words = classify::lossy_words(&request.argv);
        let group = self.demand.group.map_or(String::new(), |group| group.to_string());
        let row = Row {
            lane: if self.slot == SlotNeed::Shared { "nested" } else { self.lane.name() },
            job: words[0].rsplit('/').next().unwrap_or(""),
            program: &request.program,
            key: self.key,
            group: &group,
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
            cpu_seconds: exit.cpu_seconds,
            peak_rss_mb: exit.peak_rss_mb,
            peak_tree_mb: exit.peak_rss_mb.max(memory.peak_bytes as f64 / 1_048_576.0),
            grew_for: memory.grew_for.as_secs_f64(),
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
        let stopped_by = sys::stop_forwarding();
        if exit.by_signal && !(cut && stopped_by.is_none()) {
            sys::end_by(exit.code - 128);
        }
        match (stopped_by, cut) {
            (Some(signal), true) => Outcome::Done(128 + signal),
            (None, true) => Outcome::Again,
            (_, false) => Outcome::Done(exit.code),
        }
    }

    /// Whether the job used nearly what its largest recent run did, and is so old that it will not do so again.
    fn is_past_peak(&self, memory: &MemoryUse, age: Duration) -> bool {
        let (Some(forecast), Some(grows_for)) = (self.demand.forecast, self.grows_for) else { return false };
        let largest_mib = f64::from(forecast.memory_mib) / journal::FORECAST_FACTOR;
        let peak_mib = memory.peak_bytes as f64 / 1_048_576.0;
        peak_mib >= largest_mib * NEAR_PEAK && age > grows_for.saturating_mul(PAST_PEAK_FACTOR)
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

/// A reading of at least this share of the peak counts as nearly the peak.
const NEAR_PEAK: f64 = 0.8;
/// How many times longer than before a job may take to its last peak: the running jobs may expect twice the cores.
const PAST_PEAK_FACTOR: u32 = 2;

#[derive(Default)]
struct MemoryUse {
    peak_bytes: u64,
    /// The age of the job at the last reading that was nearly its peak.
    grew_for: Duration,
}

impl MemoryUse {
    fn add(&mut self, bytes: u64, age: Duration) {
        self.peak_bytes = self.peak_bytes.max(bytes);
        if bytes as f64 >= self.peak_bytes as f64 * NEAR_PEAK {
            self.grew_for = age;
        }
    }
}

/// Waits for the job to end, or for its limit to pass, and reads the memory of the whole job now and then. The kernel
/// keeps the peak of each process only, and a build is many.
fn measure_until(
    exits: &Receiver<std::io::Result<Exit>>,
    child: Pid,
    started: Instant,
    limit: Option<Duration>,
    mut on_look: impl FnMut(&MemoryUse, Duration),
) -> (Option<std::io::Result<Exit>>, MemoryUse) {
    let mut memory = MemoryUse::default();
    let mut looks = MEASURE_AFTER.into_iter();
    let mut next = looks.next().unwrap_or_default();
    loop {
        let until = limit.map_or(next, |limit| limit.min(next));
        match exits.recv_timeout(until.saturating_sub(started.elapsed())) {
            Ok(exit) => return (Some(exit), memory),
            Err(_) if limit.is_some_and(|limit| started.elapsed() >= limit) => return (None, memory),
            Err(_) => {}
        }
        memory.add(sys::tree_memory(&[child]).values().map(|tree| tree.all_bytes).sum(), started.elapsed());
        on_look(&memory, started.elapsed());
        next = looks.next().unwrap_or(started.elapsed() + MEASURE_AFTER[2]);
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
            Exit { code: 1, by_signal: false, cpu_seconds: 0.0, peak_rss_mb: 0.0 }
        }
    }
}

/// The processes of one job, found again at each look: a process can start others while it is being stopped.
struct Tree {
    known: BTreeSet<Pid>,
    /// Every process at the first look. What came later in our group and lost its parent may be part of the job.
    before: BTreeSet<Pid>,
    /// Whether an orphan that may be part of the job turned up.
    may_have_lost_one: bool,
}

impl Tree {
    fn of(child: Pid) -> (Self, bool) {
        let processes = all_processes();
        let sees_child = processes.get(&child).is_some_and(|process| process.parent == sys::own_pid());
        let mut tree = Self {
            known: BTreeSet::from([child]),
            before: processes.keys().copied().collect(),
            may_have_lost_one: false,
        };
        tree.add_descendants(&processes);
        (tree, sees_child)
    }

    fn add_descendants(&mut self, processes: &HashMap<Pid, sys::Process>) {
        loop {
            let more: Vec<Pid> = processes
                .iter()
                .filter(|(pid, process)| self.known.contains(&process.parent) && !self.known.contains(pid))
                .map(|(pid, _)| *pid)
                .collect();
            if more.is_empty() {
                return;
            }
            self.known.extend(more);
        }
    }

    /// Adds what the job started since the last look and forgets what ended, whose pid another process can get.
    fn look_again(&mut self) {
        let processes = all_processes();
        self.add_descendants(&processes);
        self.known.retain(|pid| processes.contains_key(pid));
        self.may_have_lost_one |= processes.iter().any(|(pid, process)| {
            let is_adopted = processes.get(&process.parent).is_none_or(|parent| parent.group != sys::own_group());
            (process.parent == 1 || is_adopted)
                && process.group == sys::own_group()
                && !self.before.contains(pid)
                && !self.known.contains(pid)
        });
    }
}

fn all_processes() -> HashMap<Pid, sys::Process> {
    sys::all_pids().into_iter().filter_map(|pid| Some((pid, sys::process(pid)?))).collect()
}

/// Stops a short job and what it started: killing a package manager alone leaves its runtime running.
///
/// The job stays in the process group of `heavy`, so whatever kills that group ends the job too. The first flag is
/// false when the job ended by itself before the first signal. The second one is false when some of it may still
/// run, as when a sandbox hid or protected what the job started.
fn stop_tree(child: Pid, exits: &Receiver<std::io::Result<Exit>>) -> (Exit, bool, bool) {
    let (mut tree, mut stopped_all) = Tree::of(child);
    if sys::has_ended(child) {
        return (ended(exits.recv().ok()), false, true);
    }
    let mut exit = None;
    for signal in [sys::SIGTERM, sys::SIGKILL] {
        // The job's own pid is free for reuse once it was waited for. Until then it is known even where a sandbox hides
        // the processes.
        tree.known.remove(&child);
        tree.known.extend(exit.is_none().then_some(child));
        for pid in &tree.known {
            if sys::send_signal(*pid, signal).is_err_and(|error| error.kind() == ErrorKind::PermissionDenied) {
                stopped_all = false;
            }
        }
        let signaled = Instant::now();
        while signaled.elapsed() < STOP_GRACE {
            if exit.is_none() {
                exit = exits.recv_timeout(STOP_LOOK).ok();
            } else {
                std::thread::sleep(STOP_LOOK);
            }
            tree.look_again();
            let is_done = if signal == sys::SIGTERM { exit.is_some() } else { exit.is_some() && tree.known.is_empty() };
            if is_done || !stopped_all {
                break;
            }
        }
    }
    stopped_all &= tree.known.is_empty() && !tree.may_have_lost_one;
    // What no signal could stop yet still needs its slot.
    (ended(exit.or_else(|| exits.recv().ok())), true, stopped_all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_grows_until_it_last_used_nearly_its_peak() {
        let mut memory = MemoryUse::default();
        for (age, bytes) in [(1, 50), (2, 1000), (3, 820), (4, 300), (5, 300)] {
            memory.add(bytes, Duration::from_secs(age));
        }
        assert_eq!((memory.peak_bytes, memory.grew_for.as_secs()), (1000, 3));
    }
}
