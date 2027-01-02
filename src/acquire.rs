//! The waiting loop: look, decide, act, pause, until this job holds everything it runs under.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Policy;
use crate::message::say;
use crate::model::{Demand, DirKey, JobId, Lane, QueueId, ResourceName, SlotIndex, SlotNeed, TicketName};
use crate::policy::{
    Decision, LONGEST_PAUSE, Machine, QueueView, ResourceView, SlotState, TicketStep, Turn, View, Waiter, decide, gate,
    pause_behind,
};
use crate::store::{LockState, Observer, Store, Ticket, clear_holder, write_extra_start};
use crate::sys;

/// A nested job that waited this long while no slot changed hands may be waiting for a job that waits for it.
const STALLED_LOAN: Duration = Duration::from_secs(600);

/// How long an error may last that is not a sandbox's answer, such as a full file table.
const PASSING_TROUBLE: Duration = Duration::from_secs(30);

/// A slot of this job's own, or the loan of the slot of the job around it.
pub struct Grant {
    pub slot: SlotIndex,
    pub lock: File,
    pub lender: Option<JobId>,
    /// For an extra slot, how many extra jobs ran when this one started, itself included.
    pub rank: Option<usize>,
    /// The lock that lets one extra job start at a time. Whoever names the job in its slot drops this after, so
    /// the next one to start counts this job's demand.
    pub starting: Option<File>,
}

/// Every lock a job runs under. Dropping it clears each file's text, then closes it, which frees the lock.
pub struct Held {
    /// `None` for a job that runs in the slot of the job around it.
    pub grant: Option<Grant>,
    pub resources: Vec<(ResourceName, File)>,
}

impl Drop for Held {
    fn drop(&mut self) {
        for lock in self.resources.iter().map(|(_, lock)| lock).chain(self.grant.iter().map(|grant| &grant.lock)) {
            clear_holder(lock);
        }
    }
}

pub struct Acquired {
    pub held: Held,
    /// For the user of a job that waited. To be told once no lock is held that others need soon: stderr can block.
    pub news: Option<String>,
    pub turn: Turn,
    /// Seconds an overloaded machine kept a free slot closed to this job.
    pub held_seconds: f64,
    /// What the machine read at the look that let this job start.
    pub machine: Machine,
}

/// What this process waits for, and how it names itself in the queues.
pub struct Want<'a> {
    pub lane: Lane,
    pub slot: SlotNeed,
    pub wait_for: &'a BTreeSet<ResourceName>,
    /// False when waiting for a resource could deadlock with a job that waits for one a job around this one holds.
    pub may_wait_for_resources: bool,
    pub directory: DirKey,
    pub tree_hidden: bool,
    pub demand: Demand,
}

pub fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_nanos() as u64)
}

/// Waits until the job may run. An error means it cannot queue at all, as on a full disk.
pub fn acquire(store: &Store, policy: &Policy, want: &Want) -> io::Result<Acquired> {
    let arrived_ns = now_ns();
    let waited_since = Instant::now();
    let mut me = Waiter {
        pid: sys::own_pid(),
        lane: want.lane,
        slot: want.slot,
        wait_for: want.wait_for.clone(),
        resource_ticket: None,
        lane_ticket: None,
        seen: Default::default(),
        demand: want.demand,
        measures_room: true,
    };
    // One arrival time in every line, so all lines order two waiters the same way. Kept until the job may run.
    let mut resource_tickets = Vec::new();
    // A nested job keeps the slot of the job around it busy while it waits, so it stands in no line: it must not
    // wait for a job ahead of it that needs that slot, and a job behind it must not wait for it in turn.
    if !want.wait_for.is_empty() && want.slot == SlotNeed::Own {
        let name = TicketName { arrived_ns, dir: None, pid: me.pid };
        for resource in want.wait_for {
            resource_tickets.push(store.publish(&QueueId::Resource(resource.clone()), name.clone(), None)?);
        }
        me.resource_ticket = Some(name);
    }
    let lender = match want.slot {
        SlotNeed::OwnOrLoan(lender) => Some(lender),
        SlotNeed::Own | SlotNeed::Shared => None,
    };
    let mut lane_ticket: Option<Ticket> = None;
    let mut published = 0;
    let mut publish = |me: &mut Waiter, lane_ticket: &mut Option<Ticket>| -> io::Result<()> {
        // A new name each time: a waiter slow to judge the last ticket would delete this one.
        let name = TicketName {
            arrived_ns: arrived_ns + published,
            // Without the directory a ticket goes by arrival. Nested jobs do: a later one can wait for what
            // an earlier one writes.
            dir: lender.is_none().then_some(want.directory),
            pid: me.pid,
        };
        published += 1;
        *lane_ticket = Some(store.publish(&QueueId::Lane(want.lane), name.clone(), lender)?);
        me.lane_ticket = Some(name);
        Ok(())
    };

    let mut observer = Observer::new(store, policy, want.slot != SlotNeed::Shared && policy.asks_for_rates());
    let mut told = false;
    let mut held_seconds = 0.0;
    let mut last_look = Instant::now();
    let mut last_slots: Vec<SlotState> = Vec::new();
    let mut slots_changed = Instant::now();
    let mut warned_of_stall = false;
    let mut trouble = Trouble::default();
    loop {
        trouble.start_look();
        let view = observer.view(&me);
        let cannot_be_read = |resource: &ResourceView| {
            resource.denied || (want.slot == SlotNeed::Own && resource.queue == QueueView::Denied)
        };
        if view.resources.values().any(cannot_be_read) {
            trouble.note(io::Error::new(ErrorKind::PermissionDenied, "the files of a resource cannot be read"))?;
        }
        let can_never_start = |slot: &SlotIndex| view.slots[usize::from(slot.0)] == SlotState::Denied;
        // A short job may use the normal slots too.
        let mut usable = policy.layout.of(Lane::Normal);
        usable.extend((me.lane == Lane::Short).then(|| policy.layout.short()));
        if want.slot == SlotNeed::Own && usable.iter().all(can_never_start) {
            trouble.note(io::Error::new(ErrorKind::PermissionDenied, "no slot that this job may use can be locked"))?;
        }
        let is_held = want.slot != SlotNeed::Shared && gate::observe(&mut me.seen, &view, me.lane, policy);
        if is_held {
            held_seconds += last_look.elapsed().as_secs_f64();
        }
        last_look = Instant::now();
        let pause = match decide(&view, &me, policy) {
            Decision::Try { loan, slots, turn } => {
                let taken = take(store, policy, &me, &mut observer, lender.filter(|_| loan), &slots, turn);
                if let Some((held, turn)) = taken.or_else(|error| trouble.note(error).map(|()| None))? {
                    let news = told.then(|| got_message(&held, waited_since.elapsed()));
                    let turn = match &held.grant {
                        Some(grant)
                            if me
                                .seen
                                .get(&grant.slot)
                                .is_some_and(|seen| seen.open_since != Some(seen.free_since)) =>
                        {
                            Turn::AfterHold
                        }
                        _ => turn,
                    };
                    return Ok(Acquired { held, news, turn, held_seconds, machine: view.machine });
                }
                if want.slot != SlotNeed::Shared && lane_ticket.is_none() {
                    publish(&mut me, &mut lane_ticket).or_else(|error| trouble.note(error))?;
                }
                // Another process was faster, and may have left the next free slot to this one.
                pause_behind(0)
            }
            Decision::Wait { lane_ticket: TicketStep::Keep | TicketStep::Withdraw, .. }
                if !want.may_wait_for_resources && !resources_are_free(&view) =>
            {
                return Err(io::Error::new(ErrorKind::WouldBlock, busy_message(want)));
            }
            Decision::Wait { pause, lane_ticket: step } => {
                match step {
                    TicketStep::Keep => {}
                    TicketStep::Publish => {
                        publish(&mut me, &mut lane_ticket).or_else(|error| trouble.note(error))?;
                    }
                    TicketStep::Withdraw => {
                        lane_ticket = None;
                        me.lane_ticket = None;
                    }
                }
                pause
            }
        };
        if !told {
            told = true;
            if lender.is_none() && want.tree_hidden {
                say(
                    "this sandbox hides the process tree: a heavy job that starts this one with a cleared env and waits for it can wait forever",
                );
            }
            say(&waiting_message(store, policy, want, &view, is_held));
        }
        if view.slots != last_slots {
            last_slots = view.slots;
            slots_changed = Instant::now();
        }
        if lender.is_some() && !warned_of_stall && slots_changed.elapsed() > STALLED_LOAN {
            warned_of_stall = true;
            say(
                "waited 10 minutes for the slot of the job around this one while no slot changed hands: if that job waits for this one, neither can go on",
            );
        }
        me.measures_room = pause < LONGEST_PAUSE;
        std::thread::sleep(pause);
    }
}

/// Locks every resource in name order, then the loan, then the first free slot: all of it in one look, or
/// nothing. A waiter never sleeps while it holds a lock it does not run under.
fn take(
    store: &Store,
    policy: &Policy,
    me: &Waiter,
    observer: &mut Observer,
    loan_of: Option<JobId>,
    slots: &[SlotIndex],
    turn: Turn,
) -> io::Result<Option<(Held, Turn)>> {
    let mut resources = Vec::new();
    for name in &me.wait_for {
        match store.take(&store.resource_path(name))? {
            Some(lock) => resources.push((name.clone(), lock)),
            None => return Ok(None),
        }
    }
    if me.slot == SlotNeed::Shared {
        return Ok(Some((Held { grant: None, resources }, Turn::Shared)));
    }
    if let Some((lender, lock)) = loan_of.and_then(|lender| Some((lender, store.borrow(lender)?))) {
        return Ok(Some((
            Held {
                grant: Some(Grant { slot: lender.slot, lock, lender: Some(lender), rank: None, starting: None }),
                resources,
            },
            Turn::Loan,
        )));
    }
    let mut failed = None;
    for slot in slots {
        let is_extra = store.layout.extra().any(|extra| extra == *slot);
        let taken = if is_extra {
            take_extra(store, policy, me, observer, *slot)
        } else {
            let grant = |lock| Grant { slot: *slot, lock, lender: None, rank: None, starting: None };
            store.take(&store.slot_path(*slot)).map(|lock| lock.map(grant))
        };
        match taken {
            Ok(Some(grant)) => {
                store.renew_loan(*slot);
                return Ok(Some((Held { grant: Some(grant), resources }, turn)));
            }
            // No room, or another extra job starts now: that holds for every other extra slot too.
            Ok(None) if is_extra => break,
            Ok(None) => {}
            // A sandbox can deny a slot that no job used yet. The others are still there.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem | ErrorKind::IsADirectory
                ) =>
            {
                observer.denied.insert(*slot);
            }
            Err(error) => failed = Some(error),
        }
    }
    failed.map_or(Ok(None), Err)
}

/// An error that can pass. It ends the wait once every look for a while has met one.
#[derive(Default)]
struct Trouble {
    since: Option<Instant>,
    in_this_look: bool,
}

impl Trouble {
    fn start_look(&mut self) {
        if !std::mem::take(&mut self.in_this_look) {
            self.since = None;
        }
    }

    fn note(&mut self, error: io::Error) -> io::Result<()> {
        self.in_this_look = true;
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() > PASSING_TROUBLE { Err(error) } else { Ok(()) }
    }
}

/// Extra jobs start one at a time. Under one lock this looks again at how many run, when the last one started
/// and what the machine reads, so two waiters that saw the same room cannot both take it.
fn take_extra(
    store: &Store,
    policy: &Policy,
    me: &Waiter,
    observer: &mut Observer,
    slot: SlotIndex,
) -> io::Result<Option<Grant>> {
    // Its holder keeps it until it has named its job, so a waiter that finds it taken looks again soon.
    let Some(extras) = store.take(&store.extras_path())? else {
        return Ok(None);
    };
    observer.read_memory_again();
    let view = observer.view(me);
    if !gate::open_slots(&view, me.lane, policy).contains(&slot) {
        return Ok(None);
    }
    let Some(lock) = store.take(&store.slot_path(slot))? else {
        return Ok(None);
    };
    write_extra_start(&extras, now_ns());
    let rank = Some(gate::next_rank(&view, policy));
    Ok(Some(Grant { slot, lock, lender: None, rank, starting: Some(extras) }))
}

fn resources_are_free(view: &View) -> bool {
    view.resources.values().all(|resource| !resource.held)
}

fn busy_message(want: &Want) -> String {
    let names = want.wait_for.iter().map(ResourceName::as_str).collect::<Vec<_>>().join(" and ");
    format!(
        "{names} is in use, and waiting for it here could deadlock, because a job around this one holds another resource or may hold this one. Name every resource on the outermost heavy"
    )
}

fn got_message(held: &Held, waited: Duration) -> String {
    let what = match &held.grant {
        Some(grant) => format!("slot {}", grant.slot),
        None => held.resources.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(" and "),
    };
    format!("got {what} after {:.0}s", waited.as_secs_f64())
}

fn waiting_message(store: &Store, policy: &Policy, want: &Want, view: &View, is_held: bool) -> String {
    let resources = want.wait_for.iter().map(ResourceName::as_str).collect::<Vec<_>>().join(" and ");
    if want.slot == SlotNeed::Shared {
        return format!("waiting: one job at a time may use {resources}");
    }
    if !resources.is_empty() {
        return format!("waiting: one job at a time may use {resources}, and it needs a free slot");
    }
    if is_held {
        let reading = |value: Option<f64>| value.map_or("unknown".to_owned(), |value| format!("{value:.0}"));
        return format!(
            "waiting: the machine is overloaded (load {}, {}% of memory free), so a free slot opens after {:.0}s",
            reading(view.machine.load1),
            reading(view.machine.free_percent),
            policy.hold_seconds
        );
    }
    let slots = policy.layout.of(want.lane);
    let busy: Vec<String> = slots
        .iter()
        .filter_map(|slot| match store.lock_state(&store.slot_path(*slot)) {
            // Without the command: this line lands in the output of an unrelated job.
            LockState::Held(Some(text)) => Some(text.line.split(": ").next().unwrap_or_default().to_owned()),
            _ => None,
        })
        .collect();
    if busy.is_empty() {
        return "waiting: another job is first in line for the free slot".to_owned();
    }
    format!("all {} slots busy, waiting ({})", slots.len(), busy.join("; "))
}
