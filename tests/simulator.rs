//! Many waiters decide on stale looks at an in-memory directory, with random kills and stops.
//!
//! Some actors follow the rules of this version, through `policy::decide`. The others follow the rules of the
//! first version of heavy, which can share a directory with this one: it counts looks instead of time, looks
//! once a second, never holds a start, takes a resource only in the normal lane, and knows one extra slot.
//! Every schedule must end with each live job run, no slot may stay free for long while a job that can use it
//! waits, and no extra job of this version may start beside another within the settle time of the last one.
//!
//! `HEAVY_SIM_SCHEDULES` sets how many schedules run (default 300).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use heavy::config::{Layout, Policy, Ramp, Rank, Thresholds};
use heavy::model::{DirKey, JobId, Lane, ResourceName, SlotIndex, SlotNeed, StartId, TicketName};
use heavy::policy::usage::{Span, seconds_per_directory};
use heavy::policy::{
    Decision, Machine, QueueView, ResourceView, SlotState, TicketStep, TicketView, View, Waiter, decide, gate, room,
    turn,
};

const TICK: Duration = Duration::from_millis(50);
const SLOW_LOOK: Duration = Duration::from_secs(1);
const EPOCH: f64 = 2_000_000_000.0;
const HOLD_SECONDS: f64 = 3.0;
const SETTLE_SECONDS: f64 = 2.0;
const EXTRAS: u16 = 4;
/// A waiter that is not next looks once a second, sees the slot free for 8.5 s, then takes it at its next
/// look. An overloaded machine adds its hold, which can begin up to the hold's length after the slot came free.
const LONGEST_IDLE: Duration = Duration::from_millis(10_500 + 2 * (HOLD_SECONDS * 1000.0) as u64);
const UNUSED_LOOKS: u32 = 4;
const ANYONES_LOOKS: u32 = 8;

/// splitmix64: small, seeded, and the same on every machine.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Rules {
    This,
    First,
}

#[derive(Debug)]
enum State {
    NotHere,
    Waiting,
    Running { until: Duration, slot: SlotIndex, since: Duration },
    Done,
    Killed,
}

struct Actor {
    rules: Rules,
    directory: DirKey,
    arrives: Duration,
    runs_for: Duration,
    state: State,
    is_stopped: bool,
    next_look: Duration,
    me: Waiter,
    published: u64,
    /// Per free slot, how many looks in a row an actor of the first version saw it free.
    free_looks: BTreeMap<SlotIndex, u32>,
}

impl Actor {
    fn arrived_ns(&self) -> u64 {
        ((EPOCH + self.arrives.as_secs_f64()) * 1e9) as u64 + u64::from(self.me.pid)
    }

    fn is_waiting(&self) -> bool {
        matches!(self.state, State::Waiting)
    }
}

struct World {
    policy: Policy,
    now: Duration,
    slots: Vec<Option<usize>>,
    free_since: Vec<Duration>,
    resources: BTreeMap<ResourceName, Option<usize>>,
    lanes: [BTreeMap<TicketName, usize>; 2],
    lines: BTreeMap<ResourceName, BTreeMap<TicketName, usize>>,
    finished: Vec<Span>,
    machine: Machine,
    actors: Vec<Actor>,
    /// What a job of this version wrote when it last started in an extra slot.
    last_extra_start: Option<f64>,
}

/// What an actor does after a look. It is applied after every actor of the tick has looked, so looks are stale.
enum Step {
    Take { slots: Vec<SlotIndex> },
    Publish,
    Withdraw,
    Nothing,
}

impl World {
    fn tickets(&self, queue: &BTreeMap<TicketName, usize>) -> QueueView {
        let live =
            queue.iter().filter(|(_, owner)| self.actors[**owner].is_waiting() && !self.actors[**owner].is_stopped);
        QueueView::Listed(live.map(|(name, _)| TicketView { name: name.clone(), lender: None }).collect())
    }

    fn view_for(&self, actor: &Actor) -> View {
        let now_epoch = EPOCH + self.now.as_secs_f64();
        let is_normal = |slot: SlotIndex| self.policy.layout.normal().any(|normal| normal == slot);
        let running = self.actors.iter().filter_map(|other| match other.state {
            State::Running { slot, since, .. } if is_normal(slot) => Some(Span {
                start: EPOCH + since.as_secs_f64(),
                end: now_epoch,
                dir: other.directory,
                slot: i64::from(slot.0),
            }),
            _ => None,
        });
        let slot_state = |(index, holder): (usize, &Option<usize>)| match holder {
            None => SlotState::Free,
            Some(holder) => SlotState::Busy {
                job: Some(JobId {
                    slot: SlotIndex(index as u16),
                    pid: self.actors[*holder].me.pid,
                    start: self.start_of(*holder),
                }),
                dir: Some(self.actors[*holder].directory),
                demand: None,
            },
        };
        // A waiter measures rates between two looks at least a second apart, so a newcomer has none.
        let has_rates = self.now.saturating_sub(actor.arrives) >= SLOW_LOOK;
        let rates = if has_rates { (self.machine.idle_share, self.machine.swap_in_bytes) } else { (None, None) };
        let line = |name: &ResourceName| {
            (
                name.clone(),
                ResourceView {
                    held: self.resources[name].is_some(),
                    denied: false,
                    queue: self.tickets(&self.lines[name]),
                },
            )
        };
        View {
            now_epoch,
            now: self.now,
            slots: self.slots.iter().enumerate().map(slot_state).collect(),
            lanes: [self.tickets(&self.lanes[0]), self.tickets(&self.lanes[1])],
            resources: actor.me.wait_for.iter().map(line).collect(),
            usage: Some(seconds_per_directory(self.finished.iter().copied().chain(running).collect(), now_epoch)),
            machine: Machine { idle_share: rates.0, swap_in_bytes: rates.1, ..self.machine },
            room: None,
            last_extra_start: self.last_extra_start,
        }
    }

    fn start_of(&self, holder: usize) -> Option<StartId> {
        match self.actors[holder].state {
            State::Running { since, .. } => Some(StartId(((EPOCH + since.as_secs_f64()) * 1e9) as u64)),
            _ => None,
        }
    }

    /// The slots the first version counts as open: it knows one extra slot, and only the limits of the first
    /// rank, whatever else runs.
    fn open_to_the_first_version(&self, view: &View, lane: Lane) -> Vec<SlotIndex> {
        let layout = self.policy.layout;
        let only_base = Policy { layout: Layout { extra: 0, ..layout }, ranks: Vec::new(), ..self.policy.clone() };
        let mut open = gate::open_slots(view, lane, &only_base);
        let first = self.policy.ranks[0];
        let has_room = view.machine.load1.is_some_and(|load| load < first.max_load)
            && view.machine.free_percent.is_some_and(|free| free >= first.min_free_percent);
        let short_waits = view.lanes[layout.queue_of(Lane::Short) as usize].is_waited_for();
        if has_room && (layout.queue_of(lane) == layout.queue_of(Lane::Short) || !short_waits) {
            open.push(SlotIndex(layout.slots));
        }
        open
    }

    /// The rules of this version: the decision is `policy::decide`, and this mirrors the loop around it.
    fn look_with_these_rules(&mut self, index: usize) -> Step {
        let view = self.view_for(&self.actors[index]);
        let actor = &mut self.actors[index];
        gate::observe(&mut actor.me.seen, &view, actor.me.lane, &self.policy);
        match decide(&view, &actor.me, &self.policy) {
            Decision::Try { slots, .. } => {
                actor.next_look = view.now + TICK;
                Step::Take { slots }
            }
            Decision::Wait { pause, lane_ticket } => {
                actor.next_look = view.now + pause;
                match lane_ticket {
                    TicketStep::Keep => Step::Nothing,
                    TicketStep::Publish => Step::Publish,
                    TicketStep::Withdraw => Step::Withdraw,
                }
            }
        }
    }

    /// The rules of the first version, which counted looks: after 4 in a row that leave a slot free the turn
    /// goes by arrival, and after 8 anyone may take it.
    fn look_with_the_first_rules(&mut self, index: usize) -> Step {
        let view = self.view_for(&self.actors[index]);
        let layout = self.policy.layout;
        let open = self.open_to_the_first_version(&view, self.actors[index].me.lane);
        let actor = &mut self.actors[index];
        actor.next_look = view.now + SLOW_LOOK;
        let is_free = |slot: &SlotIndex| view.slots[usize::from(slot.0)] == SlotState::Free;
        let line_is_mine = actor.me.wait_for.iter().all(|name| {
            let resource = &view.resources[name];
            !resource.held
                && resource.queue.tickets().first().map(|ticket| &ticket.name) == actor.me.resource_ticket.as_ref()
        });
        if !line_is_mine {
            return if actor.me.lane_ticket.is_some() { Step::Withdraw } else { Step::Nothing };
        }
        let tickets = view.lanes[layout.queue_of(actor.me.lane) as usize].tickets();
        let head = tickets.first().map(|ticket| &ticket.name);
        let mine = actor.me.lane_ticket.as_ref();
        let may_take: Vec<SlotIndex> = if actor.me.lane == Lane::Short || layout.slots == 1 {
            if head == mine { open } else { Vec::new() }
        } else {
            let looks = |slot: &SlotIndex| actor.free_looks.get(slot).unwrap_or(&0) + 1;
            let free_looks: BTreeMap<SlotIndex, u32> =
                open.iter().filter(|slot| is_free(slot)).map(|slot| (*slot, looks(slot))).collect();
            actor.free_looks = free_looks;
            let left_free = actor.free_looks.values().any(|looks| *looks > UNUSED_LOOKS);
            let whose = if left_free { head } else { turn::pick(tickets, view.usage.as_ref(), view.now_epoch) };
            if actor.free_looks.is_empty() {
                Vec::new()
            } else if whose == mine {
                open
            } else {
                actor.free_looks.iter().filter(|(_, looks)| **looks > ANYONES_LOOKS).map(|(slot, _)| *slot).collect()
            }
        };
        if may_take.iter().any(is_free) {
            Step::Take { slots: may_take }
        } else if mine.is_none() {
            Step::Publish
        } else {
            Step::Nothing
        }
    }

    fn apply(&mut self, index: usize, step: Step) {
        if !self.actors[index].is_waiting() {
            return;
        }
        match step {
            Step::Nothing => {}
            Step::Withdraw => self.withdraw(index),
            Step::Publish => self.publish(index),
            Step::Take { slots } => {
                let resources_are_free =
                    self.actors[index].me.wait_for.iter().all(|name| self.resources[name].is_none());
                let free_slot = slots.into_iter().find(|slot| self.slots[usize::from(slot.0)].is_none());
                match free_slot.filter(|slot| resources_are_free && self.may_still_take(index, *slot)) {
                    Some(slot) => self.start(index, slot),
                    // All or nothing: a waiter never keeps a lock it does not run under.
                    None if self.actors[index].me.lane_ticket.is_none() => self.publish(index),
                    None => {}
                }
            }
        }
    }

    /// What `acquire` does under the lock of the extra slots: a waiter of this version looks again before it
    /// takes one, then notes the time. The first version takes its one extra slot as it takes any other.
    fn may_still_take(&mut self, index: usize, slot: SlotIndex) -> bool {
        let is_extra = slot.0 >= self.policy.layout.slots;
        if !is_extra || self.actors[index].rules == Rules::First {
            return true;
        }
        let view = self.view_for(&self.actors[index]);
        if !gate::open_slots(&view, self.actors[index].me.lane, &self.policy).contains(&slot) {
            return false;
        }
        let since_last = self.last_extra_start.map(|last| view.now_epoch - last);
        let beside_another = gate::next_rank(&view, &self.policy) > 1;
        assert!(
            !beside_another || since_last.is_none_or(|seconds| seconds >= SETTLE_SECONDS),
            "an extra job started {since_last:?} s after the last one, beside another"
        );
        self.last_extra_start = Some(view.now_epoch);
        true
    }

    fn queue_of(&self, index: usize) -> usize {
        self.policy.layout.queue_of(self.actors[index].me.lane) as usize
    }

    fn publish(&mut self, index: usize) {
        let queue = self.queue_of(index);
        let actor = &mut self.actors[index];
        let name = TicketName {
            arrived_ns: actor.arrived_ns() + actor.published,
            dir: Some(actor.directory),
            pid: actor.me.pid,
        };
        actor.published += 1;
        actor.me.lane_ticket = Some(name.clone());
        self.lanes[queue].insert(name, index);
    }

    fn withdraw(&mut self, index: usize) {
        let queue = self.queue_of(index);
        if let Some(name) = self.actors[index].me.lane_ticket.take() {
            self.lanes[queue].remove(&name);
        }
    }

    fn start(&mut self, index: usize, slot: SlotIndex) {
        assert!(self.slots[usize::from(slot.0)].is_none(), "two jobs in slot {slot}");
        self.slots[usize::from(slot.0)] = Some(index);
        for name in self.actors[index].me.wait_for.clone() {
            assert!(self.resources[&name].is_none(), "two jobs hold {name}");
            self.resources.insert(name, Some(index));
        }
        self.leave_queues(index);
        let actor = &mut self.actors[index];
        actor.state = State::Running { until: self.now + actor.runs_for, slot, since: self.now };
    }

    fn leave_queues(&mut self, index: usize) {
        self.withdraw(index);
        if let Some(name) = self.actors[index].me.resource_ticket.take() {
            for line in self.lines.values_mut() {
                line.remove(&name);
            }
        }
    }

    /// Ends a job, by its own end or by a kill, and frees what it held.
    fn end(&mut self, index: usize, state: State) {
        if let State::Running { slot, since, .. } = self.actors[index].state {
            self.slots[usize::from(slot.0)] = None;
            self.free_since[usize::from(slot.0)] = self.now;
            for holder in self.resources.values_mut().filter(|holder| **holder == Some(index)) {
                *holder = None;
            }
            if self.actors[index].me.lane == Lane::Normal {
                let (start, end) = (EPOCH + since.as_secs_f64(), EPOCH + self.now.as_secs_f64());
                self.finished.push(Span { start, end, dir: self.actors[index].directory, slot: i64::from(slot.0) });
            }
        }
        self.leave_queues(index);
        self.actors[index].state = state;
    }

    fn arrive(&mut self, index: usize) {
        let actor = &mut self.actors[index];
        actor.state = State::Waiting;
        actor.next_look = self.now;
        if !actor.me.wait_for.is_empty() {
            let name = TicketName { arrived_ns: actor.arrived_ns(), dir: None, pid: actor.me.pid };
            for resource in &actor.me.wait_for {
                self.lines.get_mut(resource).expect("a known resource").insert(name.clone(), index);
            }
            actor.me.resource_ticket = Some(name);
        }
    }

    /// Fails when a base slot stayed free too long while one waiter that could use it waited the whole time.
    fn check_idle_slots(&self, seed: u64) {
        for (index, holder) in self.slots.iter().enumerate() {
            let slot = SlotIndex(index as u16);
            let idle = self.now.saturating_sub(self.free_since[index]);
            if holder.is_some() || idle <= LONGEST_IDLE {
                continue;
            }
            let waited_throughout = |actor: &&Actor| {
                actor.is_waiting()
                    && actor.me.wait_for.is_empty()
                    && self.policy.layout.of(actor.me.lane).contains(&slot)
                    && actor.arrives <= self.free_since[index]
            };
            if let Some(waiter) = self.actors.iter().find(waited_throughout) {
                let (now, pid, rules) = (self.now, waiter.me.pid, waiter.rules);
                panic!("seed {seed}: slot {slot} idle for {idle:?} at {now:?} while pid {pid} ({rules:?}) waited");
            }
        }
    }
}

fn actor(random: &mut Random, number: u32, mixed: bool, arrivals_end: Duration, unity: &ResourceName) -> Actor {
    let rules = if mixed && random.chance(50) { Rules::First } else { Rules::This };
    let lane = if random.chance(40) { Lane::Short } else { Lane::Normal };
    // The first version takes a resource only in its normal lane.
    let needs_unity = random.chance(25) && (rules == Rules::This || lane == Lane::Normal);
    Actor {
        rules,
        directory: DirKey::of(&[b'a' + random.below(4) as u8]),
        arrives: TICK * random.below(arrivals_end.as_millis() as u64 / 50) as u32,
        runs_for: TICK * (2 + random.below(80)) as u32,
        state: State::NotHere,
        is_stopped: false,
        next_look: Duration::ZERO,
        me: Waiter {
            pid: 1000 + number,
            lane,
            slot: SlotNeed::Own,
            wait_for: if needs_unity { BTreeSet::from([unity.clone()]) } else { BTreeSet::new() },
            resource_ticket: None,
            lane_ticket: None,
            seen: BTreeMap::new(),
            demand: room::unknown(0),
            is_near: true,
        },
        published: 0,
        free_looks: BTreeMap::new(),
    }
}

fn schedule(seed: u64) {
    let mut random = Random(seed);
    let slots = [1, 2, 3, 4][random.below(4) as usize];
    let policy = Policy {
        layout: Layout { slots, extra: EXTRAS },
        ranks: (0..EXTRAS)
            .map(|rank| Rank {
                max_load: 8.0 - f64::from(rank),
                min_free_percent: 30.0,
                min_idle_share: if rank == 0 { 0.0 } else { 0.3 },
                max_swap_in_bytes: f64::INFINITY,
            })
            .collect(),
        by_room: false,
        settle_seconds: SETTLE_SECONDS,
        ramp: Ramp { seconds: 10.0, idle_share: 0.1, free_percent: 2.0 },
        overload: Thresholds { max_load: 16.0, min_free_percent: 10.0 },
        hold_seconds: HOLD_SECONDS,
        hold_floor: 2,
    };
    let unity = ResourceName::parse("unity").unwrap();
    let mixed = random.chance(50);
    let arrivals_end = Duration::from_secs(20 + random.below(40));
    let count = 6 + random.below(14) as u32;
    let mut world = World {
        policy,
        now: Duration::ZERO,
        slots: vec![None; usize::from(slots + EXTRAS)],
        free_since: vec![Duration::ZERO; usize::from(slots + EXTRAS)],
        resources: BTreeMap::from([(unity.clone(), None)]),
        lanes: [BTreeMap::new(), BTreeMap::new()],
        lines: BTreeMap::from([(unity.clone(), BTreeMap::new())]),
        finished: Vec::new(),
        machine: Machine {
            load1: Some(4.0),
            free_percent: Some(50.0),
            idle_share: Some(0.5),
            swap_in_bytes: Some(0.0),
        },
        last_extra_start: None,
        actors: (0..count).map(|number| actor(&mut random, number, mixed, arrivals_end, &unity)).collect(),
    };
    // A stopped waiter makes the idle check's "waited the whole time" false, so such schedules only check that
    // every job runs.
    let mut any_was_stopped = false;
    let deadline = arrivals_end + Duration::from_secs(600);
    while world.now < deadline {
        let arriving = world.now <= arrivals_end;
        if random.chance(2) {
            // Headroom, neither, or overload: each for a while.
            world.machine.load1 = Some([4.0, 12.0, 40.0][random.below(3) as usize]);
            world.machine.idle_share = Some([0.6, 0.35, 0.1][random.below(3) as usize]);
        }
        for index in 0..world.actors.len() {
            let now = world.now;
            let actor = &world.actors[index];
            match actor.state {
                State::NotHere if actor.arrives <= now => world.arrive(index),
                State::Running { until, .. } if until <= now => world.end(index, State::Done),
                // kill -9 of a waiter, or of a holder together with its job.
                State::Waiting | State::Running { .. } if arriving && random.below(4000) == 0 => {
                    world.end(index, State::Killed)
                }
                State::Waiting if arriving && !actor.is_stopped && random.below(2000) == 0 => {
                    world.actors[index].is_stopped = true;
                    any_was_stopped = true;
                }
                State::Waiting if actor.is_stopped && (!arriving || random.below(200) == 0) => {
                    world.actors[index].is_stopped = false;
                }
                _ => {}
            }
        }
        let due: Vec<usize> = (0..world.actors.len())
            .filter(|index| {
                let actor = &world.actors[*index];
                actor.is_waiting() && !actor.is_stopped && actor.next_look <= world.now
            })
            .collect();
        let mut steps: Vec<(u64, usize, Step)> = Vec::new();
        for index in due {
            let step = match world.actors[index].rules {
                Rules::This => world.look_with_these_rules(index),
                Rules::First => world.look_with_the_first_rules(index),
            };
            steps.push((random.next(), index, step));
        }
        steps.sort_by_key(|(order, _, _)| *order);
        for (_, index, step) in steps {
            world.apply(index, step);
        }
        if !any_was_stopped {
            world.check_idle_slots(seed);
        }
        if !arriving && world.actors.iter().all(|actor| matches!(actor.state, State::Done | State::Killed)) {
            return;
        }
        world.now += TICK;
    }
    let starved: Vec<String> = world
        .actors
        .iter()
        .filter(|actor| !matches!(actor.state, State::Done | State::Killed))
        .map(|actor| format!("pid {} {:?} {:?} {:?}", actor.me.pid, actor.rules, actor.me.lane, actor.state))
        .collect();
    panic!("seed {seed}: {} jobs never ran in 10 minutes after the last arrival: {starved:?}", starved.len());
}

#[test]
fn every_job_runs_and_no_slot_idles_while_a_job_that_can_use_it_waits() {
    let schedules = std::env::var("HEAVY_SIM_SCHEDULES").ok().and_then(|count| count.parse().ok()).unwrap_or(300);
    for seed in 1..=schedules {
        schedule(seed);
    }
}
