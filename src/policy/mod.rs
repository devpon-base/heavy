//! The queue rules as pure functions: one look at the directory and the machine goes in, one decision comes out.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use crate::model::{Demand, DirKey, JobId, Lane, Pid, ResourceName, SlotIndex, SlotNeed, TicketName};

mod decide;
pub mod gate;
pub mod room;
pub mod turn;
pub mod usage;

pub use decide::{LONGEST_PAUSE, decide, pause_behind};

/// One look at the directory and the machine. It is stale the moment it is built.
#[derive(Clone, Debug)]
pub struct View {
    /// Wall clock, in seconds since the epoch: ticket names and log rows carry such times.
    pub now_epoch: f64,
    /// Time since this waiter started, which no clock change moves: the times in `Seen` are of this kind.
    pub now: Duration,
    /// Every slot, base and extra, by index.
    pub slots: Vec<SlotState>,
    /// The queue of each lane, in the order of `Lane::BOTH`. With one base slot the two are the same queue.
    pub lanes: [QueueView; 2],
    /// Only the resources this waiter waits for.
    pub resources: BTreeMap<ResourceName, ResourceView>,
    /// Seconds of normal slot per directory in the last hour. `None` when the log cannot be read.
    pub usage: Option<HashMap<DirKey, f64>>,
    pub machine: Machine,
    /// What the room for this waiter's job goes by. `None` when the machine cannot be read, or nobody asked.
    pub room: Option<room::Room>,
    /// When the last job in an extra slot started, in seconds since the epoch and never after `now_epoch`.
    pub last_extra_start: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SlotState {
    Free,
    /// `job` is `None` while the holder has written no text yet, or when the text is of a dead process.
    Busy {
        job: Option<JobId>,
        dir: Option<DirKey>,
        /// `None` for a holder of an older version.
        demand: Option<Demand>,
    },
    /// A sandbox denies the lock file, so this waiter can never take the slot.
    Denied,
}

/// The tickets of live waiters that are not suspended, oldest first.
///
/// The list is complete whenever a slot is free that the waiter may use. Otherwise it may stop after the first ticket, or
/// hold later tickets whose owners were not checked: it then only sets when the next look comes.
#[derive(Clone, Debug, PartialEq)]
pub enum QueueView {
    Listed(Vec<TicketView>),
    /// A sandbox denies the listing, so a waiter may be there.
    Denied,
}

impl QueueView {
    pub fn tickets(&self) -> &[TicketView] {
        match self {
            QueueView::Listed(tickets) => tickets,
            QueueView::Denied => &[],
        }
    }

    pub fn is_waited_for(&self) -> bool {
        match self {
            QueueView::Listed(tickets) => !tickets.is_empty(),
            QueueView::Denied => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TicketView {
    pub name: TicketName,
    /// The job whose slot this waiter may borrow. Read only for a waiter that borrows too.
    pub lender: Option<JobId>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResourceView {
    pub held: bool,
    /// Whether its lock cannot be read. It counts as held too.
    pub denied: bool,
    pub queue: QueueView,
}

/// A reading is `None` where a sandbox denies it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Machine {
    pub load1: Option<f64>,
    pub free_percent: Option<f64>,
    /// The share of all cores that was idle since this waiter's look before. A newcomer has none.
    pub idle_share: Option<f64>,
    /// Bytes read back from swap per second over the same time.
    pub swap_in_bytes: Option<f64>,
}

/// Since when this waiter has seen a slot free at every look, and since when the slot was open to it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seen {
    pub free_since: Duration,
    /// `None` while an overloaded machine keeps the slot closed.
    pub open_since: Option<Duration>,
}

/// What one waiting process knows about itself. No other process reads it.
#[derive(Clone, Debug)]
pub struct Waiter {
    pub pid: Pid,
    pub lane: Lane,
    pub slot: SlotNeed,
    pub wait_for: BTreeSet<ResourceName>,
    /// Its ticket in the line of each resource it waits for: one name, so every line orders two waiters alike.
    pub resource_ticket: Option<TicketName>,
    pub lane_ticket: Option<TicketName>,
    pub seen: BTreeMap<SlotIndex, Seen>,
    pub demand: Demand,
    /// Whether it asks for the room of an extra slot: all but the waiters far back in their lane do.
    pub measures_room: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Wait {
        /// How long until the next look.
        pause: Duration,
        lane_ticket: TicketStep,
    },
    /// Lock every resource waited for, then the loan, then the first of `slots` that is free, or nothing at all.
    Try { loan: bool, slots: Vec<SlotIndex>, turn: Turn },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketStep {
    Keep,
    /// Queue for a slot: everything else this waiter needs is free.
    Publish,
    /// Leave the lane's queue: a resource is busy, and the others must not wait for a ticket that cannot be used.
    Withdraw,
}

/// Why a job got its slot, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    /// Nobody waited, so it never took a ticket.
    Newcomer,
    LeastUsed,
    Arrival,
    /// The waiter whose turn it was left the slot free, so anyone could take it.
    Anyone,
    Loan,
    /// An overloaded machine held the slot closed first.
    AfterHold,
    /// It runs in the slot of the job around it and waited for a resource only.
    Shared,
}

impl Turn {
    pub fn name(self) -> &'static str {
        match self {
            Turn::Newcomer => "newcomer",
            Turn::LeastUsed => "least-used",
            Turn::Arrival => "arrival",
            Turn::Anyone => "anyone",
            Turn::Loan => "loan",
            Turn::AfterHold => "after-hold",
            Turn::Shared => "shared",
        }
    }
}
