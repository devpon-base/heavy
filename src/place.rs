//! Finds where this process is among the running jobs, from the env, the process tree and the lock files.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use crate::model::{AncestorResources, HeldBy, JobId, Nesting, Pid, Place, ResourceName, SlotIndex, StartId};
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
    /// `<name>:<pid>` of each resource a job around this one holds.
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

/// A kept env names the slot's holder. The start time tells a short job's second start from its first,
/// whose env a process it left behind can still carry.
fn place_in_kept_env(store: &Store, env: &Inherited) -> Option<Place> {
    let (slot, pid) = env.held.split_once(' ')?;
    let (slot, pid): (SlotIndex, Pid) = (SlotIndex(slot.parse().ok()?), pid.parse().ok()?);
    let holder = store.job_at(slot, &store.slot_path(slot))?;
    let same_start = !env.lender.starts_with(&format!("{} ", env.held))
        || format!("{} ", env.lender).starts_with(&format!("{holder} "));
    (holder.pid == pid && same_start).then_some(Place::Shares { holder })
}

/// A job can clear its env, but not its process tree.
fn place_in_tree(store: &Store, ancestors: &[Pid]) -> Option<Place> {
    let mut places: HashMap<Pid, Place> = HashMap::new();
    for slot in store.layout.all() {
        if let Some(lender) = store.job_at(slot, &store.slot_path(slot)) {
            places.insert(lender.pid, Place::Borrows { lender });
        }
        if let Some(holder) = store.job_at(slot, &store.loan_path(slot)) {
            places.insert(holder.pid, Place::Shares { holder });
        }
    }
    ancestors.iter().find_map(|pid| places.get(pid).copied())
}

/// Where a sandbox hides the tree, the lender's name in the env is what is left. A server that outlived its
/// job keeps that env too, so the name counts only while the lock files still show the same job.
fn place_in_lender_env(store: &Store, env: &Inherited) -> Option<Place> {
    let slot = slot_of(&env.lender)?;
    let holder = store.job_at(slot, &store.slot_path(slot))?;
    if !format!("{} ", env.lender).starts_with(&format!("{holder} ")) {
        return None;
    }
    let borrower = store.job_at(slot, &store.loan_path(slot));
    let is_inside_borrower = borrower.is_some_and(|borrower| env.lender == format!("{holder} {}", borrower.pid));
    Some(if is_inside_borrower { Place::Shares { holder } } else { Place::Borrows { lender: holder } })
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
    let job_around = match place {
        Place::Top => None,
        Place::Shares { holder } | Place::Borrows { lender: holder } => Some(holder.pid),
    };
    // The env also names them for a step that lost its parent, as one in a terminal multiplexer.
    let from_env: BTreeMap<ResourceName, HeldBy> = named_in_env(env).collect();
    held.retain(|name, holder| {
        from_env.get(name) == Some(holder)
            || (!tree_hidden && ancestors.contains(&holder.pid))
            || job_around == Some(holder.pid)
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
    for _ in 0..looks {
        match store.lock_state(&path) {
            LockState::Held(Some(text)) if sys::is_alive(text.pid) => {
                return Holder::Named(HeldBy { pid: text.pid, start: text.start });
            }
            LockState::Held(_) => std::thread::sleep(NAMING_PAUSE),
            LockState::Free | LockState::Denied => return Holder::None,
        }
    }
    Holder::Unnamed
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
    let place = place_in_kept_env(store, env)
        .or_else(|| place_in_tree(store, &ancestors))
        .or_else(|| place_in_lender_env(store, env))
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
            Place::Shares { holder: lender }
        }
        other => other,
    };
    Nesting { place, tree_hidden, ancestors_hold }
}

/// The value of `HEAVY_RESOURCES` for a job that runs while this process holds `mine` since `start`.
pub fn resources_env(ancestors_hold: &AncestorResources, mine: &BTreeSet<ResourceName>, start: StartId) -> String {
    let own = HeldBy { pid: sys::own_pid(), start: Some(start) };
    let inherited = ancestors_hold.held.iter().map(|(name, holder)| format!("{name}:{holder}"));
    inherited.chain(mine.iter().map(|name| format!("{name}:{own}"))).collect::<Vec<_>>().join(" ")
}

/// The values of `HEAVY_HELD` and `HEAVY_LENDER` for a job that runs in the slot of `holder`, when `env` lost them.
/// An env that still names the slot can also name the borrower around it, so it stays as it is.
/// `None` too once `holder` ended: the slot can be another job's by now.
pub fn shared_slot_env(store: &Store, env: &Inherited, holder: JobId) -> Option<(String, String)> {
    if place_in_kept_env(store, env).is_some() {
        return None;
    }
    let slot = holder.slot;
    let lender = store.job_at(slot, &store.slot_path(slot))?;
    let inside = if lender == holder {
        lender.to_string()
    } else {
        let borrower = store.job_at(slot, &store.loan_path(slot)).filter(|borrower| *borrower == holder)?;
        format!("{lender} {}", borrower.pid)
    };
    Some((format!("{slot} {}", lender.pid), inside))
}
