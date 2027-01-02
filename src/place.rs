//! Finds where this process is among the running jobs, from the env, the process tree and the lock files.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use crate::model::{AncestorResources, HeldBy, JobId, Nesting, Pid, Place, ResourceName, SharedSlot, SlotIndex};
use crate::store::{LockState, Store};
use crate::sys;

const NAMING_LOOKS: u32 = 20;
const NAMING_PAUSE: Duration = Duration::from_millis(50);

pub const HELD_ENV: &str = "HEAVY_HELD";
pub const LENDER_ENV: &str = "HEAVY_LENDER";
pub const RESOURCES_ENV: &str = "HEAVY_RESOURCES";

/// What a job around this one left in the env. It can be a saved env, so the lock files decide what it means.
#[derive(Clone, Debug, Default)]
pub struct Inherited {
    /// `<slot> <pid>` of the `heavy` that holds the slot.
    pub held: String,
    /// `<slot> <pid> <start>` of that job, and the pid of the borrower in a borrowed slot.
    pub lender: String,
    /// `<name>:<pid>:<start>` of each resource a job around this one holds.
    pub resources: String,
}

impl Inherited {
    pub fn from_env() -> Self {
        let read = |name: &str| std::env::var(name).unwrap_or_default();
        Self { held: read(HELD_ENV), lender: read(LENDER_ENV), resources: read(RESOURCES_ENV) }
    }
}

/// A sandbox hides the process tree when this process cannot read its own parent.
pub fn tree_is_hidden() -> bool {
    sys::parent_pid() > 1 && sys::process(sys::parent_pid()).is_none()
}

fn ancestors() -> Vec<Pid> {
    let mut found = Vec::new();
    let mut pid = sys::parent_pid();
    while pid > 1 && !found.contains(&pid) {
        found.push(pid);
        pid = sys::process(pid).map_or(0, |process| process.parent);
    }
    found
}

fn slot_of(text: &str) -> Option<SlotIndex> {
    text.split(' ').next()?.parse().ok().map(SlotIndex)
}

/// Whether the env comes from inside the job `lender`, or from a job that borrowed its slot.
fn names_lender(env: &Inherited, lender: JobId) -> bool {
    format!("{} ", env.lender).starts_with(&format!("{lender} "))
}

/// The job that borrows the slot of `lender` now, when this process is inside it.
fn borrower_around(store: &Store, env: &Inherited, ancestors: &[Pid], lender: JobId) -> Option<JobId> {
    let borrower = store.job_at(lender.slot, &store.loan_path(lender.slot))?;
    (ancestors.contains(&borrower.pid) || env.lender == format!("{lender} {}", borrower.pid)).then_some(borrower)
}

/// A kept env names the slot's holder. The start time tells a short job's second start from its first,
/// whose env a process it left behind can still carry.
fn place_in_kept_env(store: &Store, env: &Inherited, ancestors: &[Pid]) -> Option<Place> {
    let (slot, pid) = env.held.split_once(' ')?;
    let (slot, pid): (SlotIndex, Pid) = (SlotIndex(slot.parse().ok()?), pid.parse().ok()?);
    let lender = store.job_at(slot, &store.slot_path(slot))?;
    let same_start = !env.lender.starts_with(&format!("{} ", env.held)) || names_lender(env, lender);
    (lender.pid == pid && same_start).then(|| {
        let borrower = borrower_around(store, env, ancestors, lender);
        Place::Shares(SharedSlot { index: slot, lender: Some(lender), borrower })
    })
}

/// A job can clear its env, but not its process tree.
fn place_in_tree(store: &Store, env: &Inherited, ancestors: &[Pid]) -> Option<Place> {
    let mut places: HashMap<Pid, Place> = HashMap::new();
    for index in store.layout.all() {
        let holder = store.job_at(index, &store.slot_path(index));
        if let Some(lender) = holder {
            places.insert(lender.pid, Place::Borrows { lender });
        }
        if let Some(borrower) = store.job_at(index, &store.loan_path(index)) {
            // Once the lender ended, the slot can be another job's while its borrower still runs.
            let lender = holder.filter(|job| ancestors.contains(&job.pid) || names_lender(env, *job));
            places.insert(borrower.pid, Place::Shares(SharedSlot { index, lender, borrower: Some(borrower) }));
        }
    }
    ancestors.iter().find_map(|pid| places.get(pid).copied())
}

/// Where a sandbox hides the tree, the lender's name in the env is what is left. A server that outlived its
/// job keeps that env too, so the name counts only while the lock files still show the same job.
fn place_in_lender_env(store: &Store, env: &Inherited, ancestors: &[Pid]) -> Option<Place> {
    let index = slot_of(&env.lender)?;
    let lender = store.job_at(index, &store.slot_path(index)).filter(|job| names_lender(env, *job))?;
    Some(match borrower_around(store, env, ancestors, lender) {
        borrower @ Some(_) => Place::Shares(SharedSlot { index, lender: Some(lender), borrower }),
        None => Place::Borrows { lender },
    })
}

fn named_in_env(env: &Inherited) -> impl Iterator<Item = (ResourceName, HeldBy)> + '_ {
    env.resources.split(' ').filter_map(|entry| {
        let (name, holder) = entry.split_once(':')?;
        Some((ResourceName::parse(name).ok()?, HeldBy::parse(holder)?))
    })
}

/// The resources held by jobs around this one.
fn ancestor_resources(
    store: &Store,
    env: &Inherited,
    known: BTreeSet<ResourceName>,
    place: Place,
    tree_hidden: bool,
    ancestors: &[Pid],
) -> AncestorResources {
    let (names, is_complete) = store.resource_names(known.into_iter().chain(named_in_env(env).map(|(name, _)| name)));
    let mut held: BTreeMap<ResourceName, HeldBy> = BTreeMap::new();
    let mut a_holder_is_unnamed = !is_complete;
    for name in names {
        match holder_of(store, &name, if place == Place::Top { 1 } else { NAMING_LOOKS }) {
            Holder::Named(holder) => {
                held.insert(name, holder);
            }
            Holder::Unnamed => a_holder_is_unnamed = true,
            Holder::None => {}
        }
    }
    let jobs_around = match place {
        Place::Top => [None, None],
        Place::Shares(SharedSlot { lender, borrower, .. }) => [lender, borrower],
        Place::Borrows { lender } => [Some(lender), None],
    };
    // The env also names them for a step that lost its parent, as one in a terminal multiplexer.
    let from_env: BTreeMap<ResourceName, HeldBy> = named_in_env(env).collect();
    held.retain(|name, holder| {
        from_env.get(name) == Some(holder)
            || (!tree_hidden && ancestors.contains(&holder.pid))
            || jobs_around.iter().flatten().any(|job| job.pid == holder.pid)
    });
    AncestorResources { held, may_hold_more: a_holder_is_unnamed && place != Place::Top }
}

enum Holder {
    None,
    Named(HeldBy),
    Unnamed,
}

/// Who holds a resource. A holder writes its name just after it takes the lock, so an unnamed one gets a moment.
fn holder_of(store: &Store, name: &ResourceName, looks: u32) -> Holder {
    let path = store.resource_path(name);
    for look in 0..looks {
        if look > 0 {
            std::thread::sleep(NAMING_PAUSE);
        }
        match store.lock_state(&path) {
            LockState::Held(Some(text)) if sys::is_alive(text.pid) => {
                return Holder::Named(HeldBy { pid: text.pid, start: text.start });
            }
            LockState::Held(_) => {}
            LockState::Free | LockState::Denied => return Holder::None,
        }
    }
    Holder::Unnamed
}

/// Whether the jobs around this one still hold what it relies on them for. A step can outlive its job while it
/// waits, and the resource is then another job's.
pub fn still_covers(store: &Store, needs: &BTreeSet<ResourceName>, around: &AncestorResources) -> bool {
    needs
        .iter()
        .filter_map(|name| Some((name, around.held.get(name)?)))
        .all(|(name, holder)| matches!(holder_of(store, name, 1), Holder::Named(now) if now == *holder))
}

/// The nearest running job this process is part of, and the resources the jobs around it hold.
///
/// `needs` and `configured` name the resources to look at. Only a job that needs one, or that
/// would wait for the slot of the job around it, pays for that look.
pub fn locate(
    store: &Store,
    env: &Inherited,
    needs: &BTreeSet<ResourceName>,
    configured: impl Iterator<Item = ResourceName>,
) -> Nesting {
    let tree_hidden = tree_is_hidden();
    let ancestors = ancestors();
    let place = place_in_kept_env(store, env, &ancestors)
        .or_else(|| place_in_tree(store, env, &ancestors))
        .or_else(|| place_in_lender_env(store, env, &ancestors))
        .unwrap_or(Place::Top);
    let ancestors_hold = if needs.is_empty() && !matches!(place, Place::Borrows { .. }) {
        AncestorResources::default()
    } else {
        let known = needs.iter().cloned().chain(configured).collect();
        ancestor_resources(store, env, known, place, tree_hidden, &ancestors)
    };
    let place = match place {
        // A step around this job holds a resource, and the job that borrows the slot can wait for that resource. So
        // this job runs beside the borrower, as part of the step.
        Place::Borrows { lender } if ancestors_hold.held.values().any(|holder| holder.pid != lender.pid) => {
            Place::Shares(SharedSlot { index: lender.slot, lender: Some(lender), borrower: None })
        }
        other => other,
    };
    Nesting { place, tree_hidden, ancestors_hold }
}

/// The value of `HEAVY_RESOURCES` for a job that runs while it or the jobs around it hold `held`.
pub fn resources_env(held: &BTreeMap<ResourceName, HeldBy>) -> String {
    held.iter().map(|(name, holder)| format!("{name}:{holder}")).collect::<Vec<_>>().join(" ")
}

/// The values of `HEAVY_HELD` and `HEAVY_LENDER` for a job that runs in `slot`.
/// `None` once the lender ended: the slot can be another job's by now.
pub fn shared_slot_env(store: &Store, slot: SharedSlot) -> Option<(String, String)> {
    let lender = slot.lender.filter(|job| store.job_at(slot.index, &store.slot_path(slot.index)) == Some(*job))?;
    let inside = slot.borrower.map_or(lender.to_string(), |borrower| format!("{lender} {}", borrower.pid));
    Some((format!("{} {}", slot.index, lender.pid), inside))
}
