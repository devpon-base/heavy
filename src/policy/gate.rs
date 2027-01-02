//! Which slots are open to a waiter: its lane's own, the ones it may spill into, and what the machine's state allows.

use std::collections::BTreeMap;

use super::{Machine, Seen, SlotState, View, room};
use crate::config::{Policy, Rank, Thresholds};
use crate::model::{JobId, Lane, SlotIndex};

/// The rank that the next extra job starts at: one more than the extras in use now, whatever their index.
pub fn next_rank(view: &View, policy: &Policy) -> usize {
    // A slot that cannot be read may be in use.
    let may_be_busy =
        |slot: &SlotIndex| view.slots.get(usize::from(slot.0)).is_some_and(|slot| *slot != SlotState::Free);
    1 + policy.layout.extra().filter(may_be_busy).count()
}

/// The load per core under which the first extra job may share busy cores. Other programs can keep every core busy for
/// hours, and short jobs still get past long ones that way.
const MOST_SHARED_LOAD: f64 = 2.0;

pub fn shares_cores(view: &View, policy: &Policy, cores: f64) -> bool {
    next_rank(view, policy) == 1 && view.machine.load1.is_some_and(|load| load < MOST_SHARED_LOAD * cores)
}

/// Whether one more extra job may start now.
///
/// By default that goes by what the jobs need and the machine has left. With limits of the user's own, the first
/// rank is the one extra slot of the first version of heavy, and only its own limits count. A start
/// at a higher rank must meet the limits of every rank up to its own, with the jobs that just started counted
/// as if they used their share already, and must come `settle_seconds` after the last start of an extra.
pub fn has_room(view: &View, policy: &Policy) -> bool {
    let rank = next_rank(view, policy);
    if policy.by_room {
        return rank <= usize::from(policy.layout.extra)
            && view.room.as_ref().is_some_and(|room| room::fits(view, room));
    }
    let Some(ranks) = policy.ranks.get(..rank) else {
        return false;
    };
    if rank == 1 {
        return meets(view.machine, &ranks[0]);
    }
    let settled = view.last_extra_start.is_none_or(|last| view.now_epoch - last >= policy.settle_seconds);
    let machine = after_ramp(view, policy);
    settled && ranks.iter().all(|rank| meets(machine, rank))
}

/// A reading that is missing fails the limit that needs it: an extra job on a machine nobody can measure is
/// a risk. A sandbox can deny one, and a newcomer has no rates yet.
fn meets(machine: Machine, rank: &Rank) -> bool {
    let idle_is_enough =
        rank.min_idle_share <= 0.0 || machine.idle_share.is_some_and(|idle| idle >= rank.min_idle_share);
    let swap_is_calm =
        rank.max_swap_in_bytes.is_infinite() || machine.swap_in_bytes.is_some_and(|rate| rate < rank.max_swap_in_bytes);
    machine.load1.is_some_and(|load| load < rank.max_load)
        && machine.free_percent.is_some_and(|free| free >= rank.min_free_percent)
        && idle_is_enough
        && swap_is_calm
}

/// The readings less what the jobs that just started will take: a new job has not claimed its cores and
/// memory yet, so the machine looks roomier than it is.
fn after_ramp(view: &View, policy: &Policy) -> Machine {
    let ramp = policy.ramp;
    if ramp.seconds <= 0.0 {
        return view.machine;
    }
    let share_left = |slot: &SlotState| match slot {
        SlotState::Busy { job: Some(JobId { start: Some(start), .. }), .. } => {
            let age = view.now_epoch - start.0 as f64 / 1e9;
            // A start after now is of a clock that moved. Counting it as new would last until the clock catches up.
            if age < 0.0 { 0.0 } else { (1.0 - age / ramp.seconds).max(0.0) }
        }
        _ => 0.0,
    };
    let starting: f64 = view.slots.iter().map(share_left).sum();
    Machine {
        free_percent: view.machine.free_percent.map(|free| free - starting * ramp.free_percent),
        idle_share: view.machine.idle_share.map(|idle| idle - starting * ramp.idle_share),
        ..view.machine
    }
}

/// A reading a sandbox denies counts as not overloaded: a hold nobody can measure would never end.
pub fn is_overloaded(machine: Machine, overload: Thresholds) -> bool {
    machine.load1.is_some_and(|load| load >= overload.max_load)
        || machine.free_percent.is_some_and(|free| free < overload.min_free_percent)
}

/// The slots of `lane`, for a short job also the normal ones that no normal job waits for, and the extra ones
/// while the machine has room for one more. A normal job gets an extra slot only when no short job waits.
pub fn open_slots(view: &View, lane: Lane, policy: &Policy) -> Vec<SlotIndex> {
    let layout = policy.layout;
    let is_waited_for = |lane: Lane| view.lanes[layout.queue_of(lane) as usize].is_waited_for();
    let mut slots = layout.of(lane);
    if lane == Lane::Short && !is_waited_for(Lane::Normal) {
        slots.extend(layout.normal().filter(|slot| *slot != layout.short()));
    }
    let extra_is_mine = layout.queue_of(lane) == layout.queue_of(Lane::Short) || !is_waited_for(Lane::Short);
    if extra_is_mine && has_room(view, policy) {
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::{Layout, Ramp};
    use crate::model::StartId;
    use crate::policy::QueueView;

    const NOW: f64 = 2_000_000_000.0;

    /// Two base slots and the built-in four ranks on a machine of ten cores.
    fn policy() -> Policy {
        let rank = |load_per_core: f64, min_free_percent, min_idle_share, max_swap_in_bytes| Rank {
            max_load: load_per_core * 10.0,
            min_free_percent,
            min_idle_share,
            max_swap_in_bytes,
        };
        Policy {
            layout: Layout { slots: 2, extra: 4 },
            ranks: vec![
                rank(2.0, 30.0, 0.0, f64::INFINITY),
                rank(1.67, 45.0, 0.28, 1_638_400.0),
                rank(1.33, 50.0, 0.33, 1_638_400.0),
                rank(1.0, 55.0, 0.39, 1_638_400.0),
            ],
            by_room: false,
            settle_seconds: 2.0,
            ramp: Ramp { seconds: 10.0, idle_share: 0.1, free_percent: 2.0 },
            overload: Thresholds { max_load: 40.0, min_free_percent: 10.0 },
            hold_seconds: 0.0,
            hold_floor: 2,
        }
    }

    fn started(seconds_ago: f64) -> SlotState {
        let start = StartId(((NOW - seconds_ago) * 1e9) as u64);
        SlotState::Busy { job: Some(JobId { slot: SlotIndex(0), pid: 1, start: Some(start) }), dir: None, demand: None }
    }

    /// Both base slots busy for a long time, then `extras` as given, on an idle machine.
    fn view(extras: &[SlotState]) -> View {
        let mut slots = vec![started(900.0), started(900.0)];
        slots.extend_from_slice(extras);
        slots.resize(6, SlotState::Free);
        View {
            now_epoch: NOW,
            now: Duration::from_secs(100),
            slots,
            lanes: [QueueView::Listed(Vec::new()), QueueView::Listed(Vec::new())],
            resources: BTreeMap::new(),
            usage: None,
            machine: Machine {
                load1: Some(1.0),
                free_percent: Some(90.0),
                idle_share: Some(0.9),
                swap_in_bytes: Some(0.0),
            },
            room: None,
            last_extra_start: None,
        }
    }

    #[test]
    fn the_first_rank_needs_no_rates_and_no_settled_machine() {
        let mut view = view(&[]);
        view.machine = Machine { load1: Some(19.9), free_percent: Some(30.0), idle_share: None, swap_in_bytes: None };
        view.last_extra_start = Some(NOW);
        assert_eq!(next_rank(&view, &policy()), 1);
        assert!(has_room(&view, &policy()));
        view.machine.load1 = Some(20.0);
        assert!(!has_room(&view, &policy()));
        view.machine = Machine { load1: None, free_percent: Some(90.0), ..view.machine };
        assert!(!has_room(&view, &policy()));
    }

    #[test]
    fn by_room_the_fit_and_the_count_of_extras_decide_and_no_rank_does() {
        let mut policy = Policy { by_room: true, ranks: Vec::new(), ..policy() };
        let mut view = view(&[started(0.0)]);
        view.machine = Machine::default();
        assert!(!has_room(&view, &policy), "nobody measured the room");
        let room = room::Room {
            mine: Default::default(),
            learned: Default::default(),
            cores: 8.0,
            shares_cores: false,
            memory_bytes: 1 << 33,
            headroom_bytes: 1 << 33,
            rates: Some(room::Rates { over_seconds: 1.0, idle_cores: 8.0, swap_in_bytes: 0.0, stalled_share: 0.0 }),
            calm_seconds: None,
            footprints: Vec::new(),
        };
        view.room = Some(room);
        assert!(has_room(&view, &policy));
        policy.layout.extra = 1;
        assert!(!has_room(&view, &policy), "the one extra slot is taken");
    }

    #[test]
    fn the_first_extra_job_may_share_busy_cores_up_to_a_load() {
        let mut view = view(&[SlotState::Free]);
        view.machine.load1 = Some(15.9);
        assert!(shares_cores(&view, &policy(), 8.0));
        view.machine.load1 = Some(16.0);
        assert!(!shares_cores(&view, &policy(), 8.0));
        let mut beside = self::view(&[started(900.0)]);
        beside.machine.load1 = Some(1.0);
        assert!(!shares_cores(&beside, &policy(), 8.0));
    }

    #[test]
    fn a_higher_rank_needs_each_reading_within_its_limits() {
        let view = view(&[started(900.0)]);
        assert_eq!(next_rank(&view, &policy()), 2);
        assert!(has_room(&view, &policy()));
        let with = |change: fn(&mut Machine)| {
            let mut view = view.clone();
            change(&mut view.machine);
            has_room(&view, &policy())
        };
        assert!(!with(|machine| machine.load1 = Some(16.7)));
        assert!(!with(|machine| machine.free_percent = Some(44.9)));
        assert!(!with(|machine| machine.idle_share = Some(0.27)));
        assert!(!with(|machine| machine.swap_in_bytes = Some(1_638_400.0)));
        assert!(!with(|machine| machine.idle_share = None), "a newcomer has no rates");
        assert!(!with(|machine| machine.swap_in_bytes = None));
    }

    #[test]
    fn the_rank_counts_the_extras_in_use_whatever_their_index() {
        let view = view(&[SlotState::Free, started(900.0), SlotState::Free, started(900.0)]);
        assert_eq!(next_rank(&view, &policy()), 3);
        let mut full = view.clone();
        full.slots = vec![started(900.0); 6];
        assert!(!has_room(&full, &policy()), "no rank past the table");
    }

    #[test]
    fn a_higher_rank_waits_for_the_last_extra_start_to_settle() {
        let mut view = view(&[started(900.0)]);
        view.last_extra_start = Some(NOW - 1.9);
        assert!(!has_room(&view, &policy()));
        view.last_extra_start = Some(NOW - 2.0);
        assert!(has_room(&view, &policy()));
    }

    #[test]
    fn a_job_that_just_started_counts_as_using_its_share_already() {
        let room = |seconds_ago: f64, idle: f64, free: f64| {
            let mut view = view(&[started(seconds_ago)]);
            view.machine.idle_share = Some(idle);
            view.machine.free_percent = Some(free);
            has_room(&view, &policy())
        };
        assert!(room(10.0, 0.28, 45.0), "after the ramp the readings count as they are");
        assert!(!room(5.0, 0.32, 90.0), "half a core of ten is 0.05, and 0.32 less that is under 0.28");
        assert!(room(5.0, 0.34, 90.0));
        assert!(!room(0.0, 0.9, 46.9), "2% of memory less is under 45%");
        assert!(room(0.0, 0.9, 47.0));
        assert!(room(-3600.0, 0.28, 45.0), "after the clock moved back, a running job is not new for an hour");
    }

    #[test]
    fn an_extra_slot_that_cannot_be_read_counts_as_in_use() {
        let mut view = view(&[]);
        assert_eq!(next_rank(&view, &policy()), 1);
        let first_extra = policy().layout.extra().next().unwrap();
        view.slots[usize::from(first_extra.0)] = SlotState::Denied;
        assert_eq!(next_rank(&view, &policy()), 2);
    }

    #[test]
    fn a_first_rank_that_nothing_meets_closes_every_extra() {
        let mut policy = policy();
        policy.ranks[0].max_load = 0.0;
        for in_use in 0..4 {
            assert!(!has_room(&view(&vec![started(900.0); in_use]), &policy), "{in_use} in use");
        }
    }

    #[test]
    fn more_room_never_closes_a_rank() {
        // A linear congruential generator: the cases are the same on every run.
        let mut state = 7u64;
        let mut random = move || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let mut opened = 0;
        for _ in 0..20_000 {
            let in_use = (random() * 5.0) as usize;
            let extras: Vec<SlotState> = (0..in_use.min(4)).map(|_| started(random() * 20.0)).collect();
            let mut tight = view(&extras);
            tight.last_extra_start = Some(NOW - random() * 4.0);
            tight.machine = Machine {
                load1: Some(random() * 25.0),
                free_percent: Some(random() * 100.0),
                idle_share: Some(random()),
                swap_in_bytes: Some(random() * 3e6),
            };
            let mut roomy = tight.clone();
            roomy.machine = Machine {
                load1: tight.machine.load1.map(|load| load * random()),
                free_percent: tight.machine.free_percent.map(|free| free + random() * (100.0 - free)),
                idle_share: tight.machine.idle_share.map(|idle| idle + random() * (1.0 - idle)),
                swap_in_bytes: tight.machine.swap_in_bytes.map(|rate| rate * random()),
            };
            if has_room(&tight, &policy()) {
                opened += 1;
                assert!(has_room(&roomy, &policy()), "{:?} is open, {:?} is not", tight.machine, roomy.machine);
            }
        }
        assert!(opened > 500, "only {opened} cases had room, so the property was hardly tested");
    }
}
