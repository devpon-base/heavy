//! Which slots are open to a waiter: its lane's own, the ones it may spill into, and what the machine's state allows.

use std::collections::BTreeMap;

use super::{Machine, Seen, SlotState, View};
use crate::config::{Policy, Thresholds};
use crate::model::{Lane, SlotIndex};

/// Whether the machine has the room that one more extra job needs: the rank of that job is one more than the
/// extras in use now, whatever their index, and each rank has limits of its own.
pub fn has_headroom(view: &View, policy: &Policy) -> bool {
    let in_use = policy
        .layout
        .extra()
        .filter(|slot| matches!(view.slots.get(usize::from(slot.0)), Some(SlotState::Busy { .. })));
    policy.ranks.get(in_use.count()).is_some_and(|rank| meets(view.machine, *rank))
}

/// A reading a sandbox denies counts as no room: an extra job on a machine nobody can measure is a risk.
fn meets(machine: Machine, headroom: Thresholds) -> bool {
    machine.load1.is_some_and(|load| load < headroom.max_load)
        && machine.free_percent.is_some_and(|free| free >= headroom.min_free_percent)
}

/// A reading a sandbox denies counts as not overloaded: a hold nobody can measure would never end.
pub fn is_overloaded(machine: Machine, overload: Thresholds) -> bool {
    machine.load1.is_some_and(|load| load >= overload.max_load)
        || machine.free_percent.is_some_and(|free| free < overload.min_free_percent)
}

/// The slots of `lane`, for a short job also the normal ones that no normal job waits for, and the extra ones
/// while the machine has headroom. A normal job gets an extra slot only when no short job waits.
pub fn open_slots(view: &View, lane: Lane, policy: &Policy) -> Vec<SlotIndex> {
    let layout = policy.layout;
    let is_waited_for = |lane: Lane| view.lanes[layout.queue_of(lane) as usize].is_waited_for();
    let mut slots = layout.of(lane);
    if lane == Lane::Short && !is_waited_for(Lane::Normal) {
        slots.extend(layout.normal().filter(|slot| *slot != layout.short()));
    }
    let extra_is_mine = layout.queue_of(lane) == layout.queue_of(Lane::Short) || !is_waited_for(Lane::Short);
    if has_headroom(view, policy) && extra_is_mine {
        slots.extend(layout.extra());
    }
    slots
}

/// Whether an overloaded machine holds new starts now. It never holds the first `hold_floor` jobs.
pub fn is_holding(view: &View, policy: &Policy) -> bool {
    let busy = view.slots.iter().filter(|slot| matches!(slot, SlotState::Busy { .. })).count();
    policy.hold_seconds > 0.0 && is_overloaded(view.machine, policy.overload) && busy >= usize::from(policy.hold_floor)
}

/// Updates what a waiter has seen of the slots open to it, and says whether a free one is held closed.
///
/// A held slot opens to a waiter once that waiter has seen it free for `hold_seconds` in a row, so load from
/// outside delays each start by a bounded time and cannot stop the queue.
pub fn observe(seen: &mut BTreeMap<SlotIndex, Seen>, view: &View, lane: Lane, policy: &Policy) -> bool {
    let open = open_slots(view, lane, policy);
    let is_free = |slot: &SlotIndex| view.slots.get(usize::from(slot.0)) == Some(&SlotState::Free);
    seen.retain(|slot, _| open.contains(slot) && is_free(slot));
    let holding = is_holding(view, policy);
    let mut any_held = false;
    for slot in open.into_iter().filter(is_free) {
        let entry = seen.entry(slot).or_insert(Seen { free_since: view.now, open_since: None });
        if holding && (view.now - entry.free_since).as_secs_f64() < policy.hold_seconds {
            entry.open_since = None;
            any_held = true;
        } else if entry.open_since.is_none() {
            entry.open_since = Some(view.now);
        }
    }
    any_held
}
