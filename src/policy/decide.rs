//! One waiter's next step, from one look.

use std::time::Duration;

use super::{Decision, QueueView, SlotState, TicketStep, Turn, View, Waiter, gate, turn};
use crate::config::Policy;
use crate::model::{Lane, SlotIndex, SlotNeed, TicketName};

/// After a slot stayed free this long, the turn goes by arrival, which every waiter sees alike. Waiters can
/// disagree about use, as when a sandbox denies one of them the log.
pub const LEFT_FREE: Duration = Duration::from_millis(4500);
/// After this long anyone may take the slot: the oldest waiter can be unable to, as with a smaller slot count.
pub const ANYONES: Duration = Duration::from_millis(8500);

/// How long the next in turn pauses between two looks.
const SHORTEST_PAUSE: Duration = Duration::from_millis(50);
pub const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// The pause of a waiter with `ahead` others before it: the nearer its turn, the sooner it looks again. A long queue
/// costs little that way, and a waiter that becomes the next one finds out soon.
pub fn pause_behind(ahead: usize) -> Duration {
    let places = u32::try_from(ahead).unwrap_or(u32::MAX).saturating_add(1);
    SHORTEST_PAUSE.saturating_mul(places).min(LONGEST_PAUSE)
}

/// From this place on, every pause is the longest one.
const PLACES: usize = (LONGEST_PAUSE.as_millis() / SHORTEST_PAUSE.as_millis()) as usize;

/// What a waiter may do about a slot of its own.
struct LaneTurn {
    slots: Vec<SlotIndex>,
    turn: Turn,
    pause: Duration,
}

fn is_mine(head: Option<&TicketName>, queue: &QueueView, me: &Waiter) -> bool {
    // A newcomer without a ticket has the turn only when nobody waits.
    matches!(queue, QueueView::Listed(_)) && head == me.lane_ticket.as_ref()
}

fn lane_turn(view: &View, me: &Waiter, policy: &Policy) -> LaneTurn {
    let layout = policy.layout;
    let queue = &view.lanes[layout.queue_of(me.lane) as usize];
    // Free, and not held closed by an overloaded machine, with how long it has been so.
    let candidates: Vec<(SlotIndex, Duration)> = gate::open_slots(view, me.lane, policy)
        .into_iter()
        .filter(|slot| view.slots.get(usize::from(slot.0)) == Some(&SlotState::Free))
        .filter_map(|slot| Some((slot, view.now - me.seen.get(&slot)?.open_since?)))
        .collect();
    let left_free = candidates.iter().any(|(_, open_for)| *open_for > LEFT_FREE);
    let goes_by_use = me.lane == Lane::Normal && layout.slots > 1 && !left_free;
    let order: Vec<&TicketName> = if goes_by_use {
        turn::in_order(queue.tickets(), view.usage.as_ref(), view.now_epoch).take(PLACES).collect()
    } else {
        queue.tickets().iter().map(|ticket| &ticket.name).take(PLACES).collect()
    };
    if is_mine(order.first().copied(), queue, me) {
        let turn = match me.lane_ticket {
            None => Turn::Newcomer,
            Some(_) if goes_by_use => Turn::LeastUsed,
            Some(_) => Turn::Arrival,
        };
        return LaneTurn { slots: candidates.iter().map(|(slot, _)| *slot).collect(), turn, pause: SHORTEST_PAUSE };
    }
    // Only the pause goes by this place. A view without this waiter's ticket says nothing about it.
    let ahead = match &me.lane_ticket {
        Some(mine) => order.iter().position(|name| *name == mine),
        None => matches!(queue, QueueView::Listed(_)).then_some(order.len()),
    };
    let anyones = candidates.iter().filter(|(_, open_for)| *open_for > ANYONES).map(|(slot, _)| *slot).collect();
    LaneTurn { slots: anyones, turn: Turn::Anyone, pause: ahead.map_or(LONGEST_PAUSE, pause_behind) }
}

/// Whether this waiter is the first live one in the line of every resource it waits for, and each is free.
/// A nested job stands in no line.
fn resources_are_ready(view: &View, me: &Waiter) -> (bool, bool) {
    let mut heads_every_line = true;
    let mut all_free = true;
    for name in &me.wait_for {
        let Some(resource) = view.resources.get(name) else {
            return (false, false);
        };
        all_free &= !resource.held;
        if me.slot != SlotNeed::Own {
            continue;
        }
        let head = resource.queue.tickets().first().map(|ticket| &ticket.name);
        heads_every_line &=
            matches!(resource.queue, QueueView::Listed(_)) && head.is_some() && head == me.resource_ticket.as_ref();
    }
    (heads_every_line, all_free)
}

/// Decides what one waiter does after one look. It holds nothing while it waits: it takes every lock it
/// needs in one look or none, so no set of waiters can block each other.
pub fn decide(view: &View, me: &Waiter, policy: &Policy) -> Decision {
    let (heads_every_line, all_free) = resources_are_ready(view, me);
    if !(heads_every_line && all_free) {
        let pause = if heads_every_line { SHORTEST_PAUSE } else { LONGEST_PAUSE };
        let lane_ticket = if me.lane_ticket.is_some() { TicketStep::Withdraw } else { TicketStep::Keep };
        return Decision::Wait { pause, lane_ticket };
    }
    let lender = match me.slot {
        SlotNeed::Shared => {
            return Decision::Try { loan: false, slots: Vec::new(), turn: Turn::Shared };
        }
        SlotNeed::Own => None,
        SlotNeed::OwnOrLoan(lender) => Some(lender),
    };
    let queues = Lane::BOTH.iter().take(if policy.layout.slots == 1 { 1 } else { 2 });
    let loan = lender.is_some_and(|lender| {
        let first = turn::first_borrower(queues.map(|lane| view.lanes[*lane as usize].tickets()), lender);
        first == me.lane_ticket.as_ref()
    });
    let lane = lane_turn(view, me, policy);
    if loan || !lane.slots.is_empty() {
        return Decision::Try { loan, slots: lane.slots, turn: lane.turn };
    }
    Decision::Wait {
        pause: lane.pause,
        lane_ticket: if me.lane_ticket.is_some() { TicketStep::Keep } else { TicketStep::Publish },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    use super::*;
    use crate::config::{Layout, Ramp, Rank, Thresholds};
    use crate::model::{DirKey, JobId, ResourceName, StartId};
    use crate::policy::{Machine, ResourceView, TicketView};

    const NOW: f64 = 2_000_000_000.0;
    const T: Duration = Duration::from_secs(100);

    fn policy(slots: u16) -> Policy {
        Policy {
            layout: Layout { slots, extra: 1 },
            ranks: vec![Rank {
                max_load: 8.0,
                min_free_percent: 30.0,
                min_idle_share: 0.0,
                max_swap_in_bytes: f64::INFINITY,
            }],
            by_room: false,
            settle_seconds: 2.0,
            ramp: Ramp { seconds: 10.0, idle_share: 0.1, free_percent: 2.0 },
            overload: Thresholds { max_load: 16.0, min_free_percent: 10.0 },
            hold_seconds: 30.0,
            hold_floor: 2,
        }
    }

    fn ticket(waited: f64, dir: Option<&str>, pid: u32) -> TicketView {
        let name = TicketName {
            arrived_ns: ((NOW - waited) * 1e9) as u64,
            dir: dir.map(|dir| DirKey::of(dir.as_bytes())),
            pid,
        };
        TicketView { name, lender: None }
    }

    fn busy() -> SlotState {
        SlotState::Busy { job: None, dir: None, demand: None }
    }

    /// Slots as given, both queues empty, a loaded machine: no headroom, no overload.
    fn view(slots: Vec<SlotState>) -> View {
        View {
            now_epoch: NOW,
            now: T,
            slots,
            lanes: [QueueView::Listed(Vec::new()), QueueView::Listed(Vec::new())],
            resources: BTreeMap::new(),
            usage: Some(HashMap::new()),
            machine: Machine { load1: Some(10.0), free_percent: Some(50.0), ..Machine::default() },
            room: None,
            last_extra_start: None,
        }
    }

    fn waiter(lane: Lane, lane_ticket: Option<&TicketView>) -> Waiter {
        Waiter {
            pid: lane_ticket.map_or(999, |ticket| ticket.name.pid),
            lane,
            slot: SlotNeed::Own,
            wait_for: BTreeSet::new(),
            resource_ticket: None,
            lane_ticket: lane_ticket.map(|ticket| ticket.name.clone()),
            seen: BTreeMap::new(),
            demand: crate::model::Demand::default(),
            measures_room: true,
        }
    }

    /// Looks once, as the waiting loop does: note what is free, then decide.
    fn look(view: &View, me: &mut Waiter, policy: &Policy) -> Decision {
        gate::observe(&mut me.seen, view, me.lane, policy);
        decide(view, me, policy)
    }

    fn slots(indexes: &[u16]) -> Vec<SlotIndex> {
        indexes.iter().map(|index| SlotIndex(*index)).collect()
    }

    fn wait(ahead: usize, lane_ticket: TicketStep) -> Decision {
        Decision::Wait { pause: pause_behind(ahead), lane_ticket }
    }

    #[test]
    fn a_newcomer_takes_a_free_slot_when_nobody_waits() {
        let view = view(vec![busy(), SlotState::Free, SlotState::Free, SlotState::Free, SlotState::Free]);
        let decision = look(&view, &mut waiter(Lane::Normal, None), &policy(4));
        assert_eq!(decision, Decision::Try { loan: false, slots: slots(&[1, 2]), turn: Turn::Newcomer });
    }

    #[test]
    fn a_newcomer_queues_behind_a_waiter_or_a_full_lane() {
        let mut behind = view(vec![SlotState::Free, busy(), busy(), busy(), busy()]);
        behind.lanes[0] = QueueView::Listed(vec![ticket(5.0, Some("a"), 1)]);
        assert_eq!(look(&behind, &mut waiter(Lane::Normal, None), &policy(4)), wait(1, TicketStep::Publish));
        let full = view(vec![busy(), busy(), busy(), SlotState::Free, SlotState::Free]);
        // Nobody waits, so it is the next in turn.
        assert_eq!(look(&full, &mut waiter(Lane::Normal, None), &policy(4)), wait(0, TicketStep::Publish));
    }

    #[test]
    fn the_further_back_a_waiter_stands_the_longer_it_pauses() {
        let tickets: Vec<TicketView> = (0..40).map(|i| ticket(100.0 - f64::from(i), Some("a"), i + 1)).collect();
        for lane in Lane::BOTH {
            let mut view = view(vec![busy(); 5]);
            view.lanes = [QueueView::Listed(tickets.clone()), QueueView::Listed(tickets.clone())];
            let mut pause = |place: usize| match look(&view, &mut waiter(lane, Some(&tickets[place])), &policy(4)) {
                Decision::Wait { pause, .. } => pause.as_millis(),
                other => panic!("{other:?}"),
            };
            assert_eq!([0, 1, 9, 19, 39].map(&mut pause), [50, 100, 500, 1000, 1000], "{lane:?}");
        }
    }

    #[test]
    fn a_normal_slot_goes_to_the_least_used_directory_and_the_others_keep_waiting() {
        let (big, small) = (ticket(30.0, Some("big"), 1), ticket(20.0, Some("small"), 2));
        let mut view = view(vec![SlotState::Free, busy(), busy(), busy(), busy()]);
        view.lanes[0] = QueueView::Listed(vec![big.clone(), small.clone()]);
        view.usage = Some(HashMap::from([(DirKey::of(b"big"), 900.0)]));
        let policy = policy(4);
        assert_eq!(
            look(&view, &mut waiter(Lane::Normal, Some(&small)), &policy),
            Decision::Try { loan: false, slots: slots(&[0]), turn: Turn::LeastUsed }
        );
        assert_eq!(look(&view, &mut waiter(Lane::Normal, Some(&big)), &policy), wait(1, TicketStep::Keep));
    }

    #[test]
    fn a_short_waiter_passes_one_that_leaves_the_slot_free() {
        let (stuck, later) = (ticket(30.0, Some("a"), 1), ticket(20.0, Some("a"), 2));
        let mut view = view(vec![busy(), busy(), busy(), SlotState::Free, busy()]);
        view.lanes[1] = QueueView::Listed(vec![stuck, later.clone()]);
        let (policy, mut me) = (policy(4), waiter(Lane::Short, Some(&later)));
        assert_eq!(look(&view, &mut me, &policy), wait(1, TicketStep::Keep));
        view.now = T + Duration::from_secs(9);
        assert_eq!(
            look(&view, &mut me, &policy),
            Decision::Try { loan: false, slots: slots(&[3]), turn: Turn::Anyone }
        );
    }

    #[test]
    fn a_slot_left_free_goes_by_arrival_and_then_to_anyone() {
        let (big, small, third) =
            (ticket(30.0, Some("big"), 1), ticket(20.0, Some("small"), 2), ticket(10.0, Some("big"), 3));
        let mut view = view(vec![SlotState::Free, busy(), busy(), busy(), busy()]);
        view.lanes[0] = QueueView::Listed(vec![big.clone(), small, third.clone()]);
        view.usage = Some(HashMap::from([(DirKey::of(b"big"), 900.0)]));
        let policy = policy(4);
        let (mut oldest, mut last) = (waiter(Lane::Normal, Some(&big)), waiter(Lane::Normal, Some(&third)));
        assert_eq!(look(&view, &mut oldest, &policy), wait(1, TicketStep::Keep));
        view.now = T + Duration::from_secs(4);
        assert_eq!(look(&view, &mut oldest, &policy), wait(1, TicketStep::Keep));
        view.now = T + Duration::from_secs(5);
        assert_eq!(
            look(&view, &mut oldest, &policy),
            Decision::Try { loan: false, slots: slots(&[0]), turn: Turn::Arrival }
        );
        assert_eq!(look(&view, &mut last, &policy), wait(2, TicketStep::Keep));
        view.now = T + Duration::from_secs(14);
        assert_eq!(
            look(&view, &mut last, &policy),
            Decision::Try { loan: false, slots: slots(&[0]), turn: Turn::Anyone }
        );
    }

    #[test]
    fn a_slot_seen_busy_again_starts_its_clock_anew() {
        let (big, small) = (ticket(30.0, Some("big"), 1), ticket(20.0, Some("small"), 2));
        let mut view = view(vec![SlotState::Free, busy(), busy(), busy(), busy()]);
        view.lanes[0] = QueueView::Listed(vec![big.clone(), small]);
        view.usage = Some(HashMap::from([(DirKey::of(b"big"), 900.0)]));
        let policy = policy(4);
        let mut oldest = waiter(Lane::Normal, Some(&big));
        look(&view, &mut oldest, &policy);
        view.now = T + Duration::from_secs(3);
        view.slots[0] = busy();
        look(&view, &mut oldest, &policy);
        view.now = T + Duration::from_secs(6);
        view.slots[0] = SlotState::Free;
        assert_eq!(look(&view, &mut oldest, &policy), wait(1, TicketStep::Keep));
    }

    #[test]
    fn the_next_in_turn_looks_fast_while_every_slot_is_busy() {
        let (big, small) = (ticket(30.0, Some("big"), 1), ticket(20.0, Some("small"), 2));
        let mut view = view(vec![busy(), busy(), busy(), busy(), busy()]);
        view.lanes[0] = QueueView::Listed(vec![big.clone(), small.clone()]);
        view.lanes[1] = QueueView::Listed(vec![big.clone(), small.clone()]);
        view.usage = Some(HashMap::from([(DirKey::of(b"big"), 900.0)]));
        let policy = policy(4);
        assert_eq!(look(&view, &mut waiter(Lane::Normal, Some(&small)), &policy), wait(0, TicketStep::Keep));
        assert_eq!(look(&view, &mut waiter(Lane::Normal, Some(&big)), &policy), wait(1, TicketStep::Keep));
        assert_eq!(look(&view, &mut waiter(Lane::Short, Some(&big)), &policy), wait(0, TicketStep::Keep));
        assert_eq!(look(&view, &mut waiter(Lane::Short, Some(&small)), &policy), wait(1, TicketStep::Keep));
    }

    #[test]
    fn the_short_lane_goes_by_arrival_and_spills_into_normal_slots_nobody_waits_for() {
        let (first, second) = (ticket(30.0, Some("big"), 1), ticket(20.0, Some("small"), 2));
        let mut view = view(vec![SlotState::Free, busy(), SlotState::Free, busy(), busy()]);
        view.lanes[1] = QueueView::Listed(vec![first.clone(), second.clone()]);
        let policy = policy(4);
        assert_eq!(
            look(&view, &mut waiter(Lane::Short, Some(&first)), &policy),
            Decision::Try { loan: false, slots: slots(&[0, 2]), turn: Turn::Arrival }
        );
        assert_eq!(look(&view, &mut waiter(Lane::Short, Some(&second)), &policy), wait(1, TicketStep::Keep));
        view.lanes[0] = QueueView::Listed(vec![ticket(1.0, Some("n"), 3)]);
        assert_eq!(look(&view, &mut waiter(Lane::Short, Some(&first)), &policy), wait(0, TicketStep::Keep));
        view.lanes[0] = QueueView::Denied;
        assert_eq!(look(&view, &mut waiter(Lane::Short, Some(&first)), &policy), wait(0, TicketStep::Keep));
    }

    #[test]
    fn the_extra_slot_opens_with_headroom_to_a_short_job_before_a_normal_one() {
        let (normal, short) = (ticket(30.0, Some("a"), 1), ticket(20.0, Some("b"), 2));
        let mut view = view(vec![busy(), busy(), busy(), busy(), SlotState::Free]);
        view.lanes = [QueueView::Listed(vec![normal.clone()]), QueueView::Listed(vec![short.clone()])];
        let policy = policy(4);
        assert_eq!(look(&view, &mut waiter(Lane::Short, Some(&short)), &policy), wait(0, TicketStep::Keep));
        view.machine.load1 = Some(7.9);
        assert_eq!(
            look(&view, &mut waiter(Lane::Short, Some(&short)), &policy),
            Decision::Try { loan: false, slots: slots(&[4]), turn: Turn::Arrival }
        );
        assert_eq!(look(&view, &mut waiter(Lane::Normal, Some(&normal)), &policy), wait(0, TicketStep::Keep));
        view.lanes[1] = QueueView::Listed(Vec::new());
        assert_eq!(
            look(&view, &mut waiter(Lane::Normal, Some(&normal)), &policy),
            Decision::Try { loan: false, slots: slots(&[4]), turn: Turn::LeastUsed }
        );
        for machine in [
            Machine { load1: Some(1.0), free_percent: Some(29.0), ..Machine::default() },
            Machine { load1: None, free_percent: Some(90.0), ..Machine::default() },
        ] {
            view.machine = machine;
            assert_eq!(look(&view, &mut waiter(Lane::Normal, Some(&normal)), &policy), wait(0, TicketStep::Keep));
        }
    }

    #[test]
    fn with_one_slot_both_lanes_share_a_queue_by_arrival() {
        let (first, second) = (ticket(30.0, Some("big"), 1), ticket(20.0, Some("small"), 2));
        let mut view = view(vec![SlotState::Free, busy()]);
        view.lanes = [
            QueueView::Listed(vec![first.clone(), second.clone()]),
            QueueView::Listed(vec![first.clone(), second.clone()]),
        ];
        view.usage = Some(HashMap::from([(DirKey::of(b"big"), 900.0)]));
        let policy = policy(1);
        assert_eq!(
            look(&view, &mut waiter(Lane::Normal, Some(&first)), &policy),
            Decision::Try { loan: false, slots: slots(&[0]), turn: Turn::Arrival }
        );
        assert_eq!(look(&view, &mut waiter(Lane::Short, Some(&second)), &policy), wait(1, TicketStep::Keep));
    }

    #[test]
    fn an_overloaded_machine_holds_a_free_slot_for_a_bounded_time() {
        let mine = ticket(30.0, Some("a"), 1);
        let mut view = view(vec![SlotState::Free, busy(), busy(), busy(), busy()]);
        view.lanes[0] = QueueView::Listed(vec![mine.clone()]);
        view.machine.load1 = Some(16.0);
        let policy = policy(4);
        let mut me = waiter(Lane::Normal, Some(&mine));
        assert_eq!(look(&view, &mut me, &policy), wait(0, TicketStep::Keep));
        view.now = T + Duration::from_secs(29);
        assert_eq!(look(&view, &mut me, &policy), wait(0, TicketStep::Keep));
        view.now = T + Duration::from_secs(30);
        assert_eq!(
            look(&view, &mut me, &policy),
            Decision::Try { loan: false, slots: slots(&[0]), turn: Turn::LeastUsed }
        );
    }

    #[test]
    fn the_hold_ends_when_the_overload_does_and_never_applies_under_the_floor_or_when_off() {
        let mine = ticket(30.0, Some("a"), 1);
        let mut view = view(vec![SlotState::Free, busy(), busy(), busy(), busy()]);
        view.lanes[0] = QueueView::Listed(vec![mine.clone()]);
        view.machine.free_percent = Some(9.0);
        let take = Decision::Try { loan: false, slots: slots(&[0]), turn: Turn::LeastUsed };
        let mut me = waiter(Lane::Normal, Some(&mine));
        assert_eq!(look(&view, &mut me, &policy(4)), wait(0, TicketStep::Keep));
        view.machine.free_percent = Some(10.0);
        assert_eq!(look(&view, &mut me, &policy(4)), take);

        view.machine = Machine { load1: Some(99.0), free_percent: None, ..Machine::default() };
        let off = Policy { hold_seconds: 0.0, ..policy(4) };
        assert_eq!(look(&view, &mut waiter(Lane::Normal, Some(&mine)), &off), take);
        view.slots = vec![SlotState::Free, busy(), SlotState::Free, SlotState::Free, SlotState::Free];
        let under_the_floor = Decision::Try { loan: false, slots: slots(&[0, 2]), turn: Turn::LeastUsed };
        assert_eq!(look(&view, &mut waiter(Lane::Normal, Some(&mine)), &policy(4)), under_the_floor);
    }

    #[test]
    fn a_held_slot_still_goes_to_the_job_whose_turn_it_is() {
        let (big, small) = (ticket(30.0, Some("big"), 1), ticket(20.0, Some("small"), 2));
        let mut view = view(vec![SlotState::Free, busy(), busy(), busy(), busy()]);
        view.lanes[0] = QueueView::Listed(vec![big.clone(), small.clone()]);
        view.usage = Some(HashMap::from([(DirKey::of(b"big"), 900.0)]));
        view.machine.load1 = Some(50.0);
        let policy = policy(4);
        let (mut oldest, mut least_used) = (waiter(Lane::Normal, Some(&big)), waiter(Lane::Normal, Some(&small)));
        look(&view, &mut oldest, &policy);
        look(&view, &mut least_used, &policy);
        view.now = T + Duration::from_secs(31);
        // The 4.5 s clock starts when the hold ends, so the oldest does not pass the least used one.
        assert_eq!(look(&view, &mut oldest, &policy), wait(1, TicketStep::Keep));
        assert_eq!(
            look(&view, &mut least_used, &policy),
            Decision::Try { loan: false, slots: slots(&[0]), turn: Turn::LeastUsed }
        );
    }

    fn resource(name: &str) -> ResourceName {
        ResourceName::parse(name).unwrap()
    }

    fn resource_waiter(mine: &TicketView, lane_ticket: Option<&TicketView>) -> Waiter {
        Waiter {
            wait_for: BTreeSet::from([resource("unity")]),
            resource_ticket: Some(mine.name.clone()),
            ..waiter(Lane::Normal, lane_ticket)
        }
    }

    #[test]
    fn a_waiter_blocked_on_a_resource_stays_out_of_its_lane() {
        let (mine, other) = (ticket(30.0, None, 1), ticket(40.0, None, 2));
        let mut view = view(vec![SlotState::Free, busy(), busy(), busy(), busy()]);
        let line = |tickets: &[&TicketView], held: bool| ResourceView {
            denied: false,
            held,
            queue: QueueView::Listed(tickets.iter().map(|ticket| (*ticket).clone()).collect()),
        };
        let policy = policy(4);
        view.resources.insert(resource("unity"), line(&[&other, &mine], false));
        assert_eq!(look(&view, &mut resource_waiter(&mine, None), &policy), wait(usize::MAX, TicketStep::Keep));
        assert_eq!(
            look(&view, &mut resource_waiter(&mine, Some(&mine)), &policy),
            wait(usize::MAX, TicketStep::Withdraw)
        );
        view.resources.insert(resource("unity"), line(&[&mine], true));
        assert_eq!(look(&view, &mut resource_waiter(&mine, Some(&mine)), &policy), wait(0, TicketStep::Withdraw));
        view.resources.insert(resource("unity"), line(&[&mine], false));
        assert_eq!(
            look(&view, &mut resource_waiter(&mine, None), &policy),
            Decision::Try { loan: false, slots: slots(&[0]), turn: Turn::Newcomer }
        );
        view.slots[0] = busy();
        assert_eq!(look(&view, &mut resource_waiter(&mine, None), &policy), wait(0, TicketStep::Publish));
        view.resources.clear();
        assert_eq!(
            look(&view, &mut resource_waiter(&mine, Some(&mine)), &policy),
            wait(usize::MAX, TicketStep::Withdraw)
        );
    }

    #[test]
    fn a_nested_job_that_shares_a_slot_waits_for_its_resource_only() {
        let mine = ticket(30.0, None, 1);
        let mut view = view(vec![busy(), busy(), busy(), busy(), busy()]);
        view.resources.insert(
            resource("unity"),
            ResourceView { held: false, denied: false, queue: QueueView::Listed(vec![mine.clone()]) },
        );
        let mut me = Waiter { slot: SlotNeed::Shared, ..resource_waiter(&mine, None) };
        assert_eq!(
            look(&view, &mut me, &policy(4)),
            Decision::Try { loan: false, slots: Vec::new(), turn: Turn::Shared }
        );
    }

    #[test]
    fn nested_jobs_borrow_in_arrival_order_and_may_take_a_slot_of_their_own() {
        let lender = JobId { slot: SlotIndex(0), pid: 50, start: Some(StartId(7)) };
        let borrower = |waited: f64, pid: u32| TicketView { lender: Some(lender), ..ticket(waited, None, pid) };
        let (older, newer) = (borrower(30.0, 1), borrower(20.0, 2));
        let mut view = view(vec![busy(), busy(), busy(), busy(), busy()]);
        let policy = policy(4);
        let me = |lane_ticket: Option<&TicketView>| Waiter {
            slot: SlotNeed::OwnOrLoan(lender),
            ..waiter(Lane::Normal, lane_ticket)
        };
        assert_eq!(
            look(&view, &mut me(None), &policy),
            Decision::Try { loan: true, slots: Vec::new(), turn: Turn::Newcomer }
        );
        view.lanes[1] = QueueView::Listed(vec![older.clone()]);
        view.lanes[0] = QueueView::Listed(vec![newer.clone()]);
        assert_eq!(look(&view, &mut me(None), &policy), wait(1, TicketStep::Publish));
        assert_eq!(look(&view, &mut me(Some(&newer)), &policy), wait(0, TicketStep::Keep));
        view.lanes[1] = QueueView::Listed(Vec::new());
        assert_eq!(
            look(&view, &mut me(Some(&newer)), &policy),
            Decision::Try { loan: true, slots: Vec::new(), turn: Turn::LeastUsed }
        );
        view.slots[1] = SlotState::Free;
        assert_eq!(
            look(&view, &mut me(Some(&newer)), &policy),
            Decision::Try { loan: true, slots: slots(&[1]), turn: Turn::LeastUsed }
        );
    }
}
