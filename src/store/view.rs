//! Builds the `View` of one look, reading no more of the directory than the waiter's next decision needs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{Depth, LockState, Store};
use crate::config::Policy;
use crate::journal::{ForecastLog, UsageLog};
use crate::model::{Lane, Pid, QueueId, ResourceName, SlotIndex, SlotNeed};
use crate::policy::gate;
use crate::policy::room::{self, Room};
use crate::policy::usage::{Span, seconds_per_directory};
use crate::policy::{Machine, QueueView, ResourceView, SlotState, View, Waiter};
use crate::sys;

/// Tick counters are coarse, so a rate is measured over at least this long.
const SHORTEST_RATE_TIME: Duration = Duration::from_secs(1);
/// What the room rule measures over: a newcomer gets its first rates soon, and later ones are steadier.
const FIRST_RATE_TIME: Duration = Duration::from_millis(100);
const HALF_RATE_TIME: Duration = Duration::from_millis(500);
/// Counts that can be a second old show what happens now after more than that.
const SURE_RATE_TIME: Duration = Duration::from_millis(1100);
/// After a longer gap, as of a laptop that slept, a rate says nothing about now.
const LONGEST_RATE_TIME: Duration = Duration::from_secs(5);
/// Looking at every process costs more than the rest of a look.
const FOOTPRINTS_LAST: Duration = Duration::from_millis(250);

pub struct Observer<'a> {
    store: &'a Store,
    policy: &'a Policy,
    started: Instant,
    log: UsageLog,
    forecasts: ForecastLog,
    /// Slots whose lock file this process cannot open for writing: it never tries them again.
    pub denied: BTreeSet<SlotIndex>,
    /// `None` for a process that no rule asks a rate of.
    rates: Option<Rates>,
    meter: Meter,
    /// The memory of each running job by the pid of its `heavy`, and when it was read.
    footprints: Option<(Instant, HashMap<Pid, sys::Memory>)>,
    /// A start time of an extra job that is after now, and when this process first saw it.
    moved_start: Option<(f64, f64)>,
}

/// The idle share of the cores and the swap-in rate between two looks of this process.
#[derive(Default)]
struct Rates {
    measured_from: Option<(Instant, sys::Counters)>,
    idle_share: Option<f64>,
    swap_in_bytes: Option<f64>,
}

impl Rates {
    fn update(&mut self) {
        let now = Instant::now();
        if self.measured_from.is_some_and(|(at, _)| now.duration_since(at) < SHORTEST_RATE_TIME) {
            return;
        }
        let counters = sys::counters();
        (self.idle_share, self.swap_in_bytes) = match (self.measured_from, counters) {
            (Some((at, before)), Some(after)) => {
                let all = after.all_ticks.checked_sub(before.all_ticks);
                let idle = after.idle_ticks.checked_sub(before.idle_ticks);
                let swapped_in = after.swap_in_bytes.checked_sub(before.swap_in_bytes);
                // A counter that wrapped or went back gives no rate until the next look.
                let idle_share = idle
                    .zip(all)
                    .filter(|(idle, all)| *all > 0 && idle <= all)
                    .map(|(idle, all)| idle as f64 / all as f64);
                (idle_share, swapped_in.map(|bytes| bytes as f64 / now.duration_since(at).as_secs_f64()))
            }
            _ => (None, None),
        };
        self.measured_from = counters.map(|counters| (now, counters));
    }
}

/// Readings for the room rule. The older of two kept ones is what the next is compared to, so the time between them
/// stays from half a second to a second once a waiter is that old, and a little over that while memory is tight.
#[derive(Default)]
struct Meter {
    older: Option<(Instant, sys::Pressure)>,
    newer: Option<(Instant, sys::Pressure)>,
    short_at: Option<Instant>,
}

impl Meter {
    /// Keeps the reading when it is time for a new one, and compares it to an older one.
    fn add(&mut self, now: Instant, pressure: &sys::Pressure) -> Option<room::Rates> {
        let since = |at: Instant| now.duration_since(at);
        let is_too_old = |kept: &Option<(Instant, sys::Pressure)>| {
            kept.as_ref().is_some_and(|(at, _)| since(*at) > LONGEST_RATE_TIME)
        };
        if is_too_old(&self.newer) || is_too_old(&self.older) {
            (self.older, self.newer) = (None, None);
        }
        let least = if pressure.is_tight { SURE_RATE_TIME } else { FIRST_RATE_TIME };
        let kept = [&self.older, &self.newer].into_iter().flatten().find(|(at, _)| since(*at) >= least);
        let rates = kept.and_then(|(at, before)| rates_between(before, pressure, since(*at).as_secs_f64()));
        if pressure.is_critical || rates.is_some_and(|rates| rates.show_short_memory()) {
            self.short_at = Some(now);
        }
        if self.newer.as_ref().is_none_or(|(at, _)| since(*at) >= HALF_RATE_TIME.max(least)) {
            let now = Some((now, pressure.clone()));
            self.older = std::mem::replace(&mut self.newer, now);
        }
        rates
    }
}

/// `None` when a counter went back or the quotas changed, as after a move to another container.
fn rates_between(before: &sys::Pressure, after: &sys::Pressure, seconds: f64) -> Option<room::Rates> {
    let rate = |before: f64, after: f64| (after >= before).then_some((after - before) / seconds);
    let mut idle_cores = rate(before.idle_core_seconds, after.idle_core_seconds)?.min(after.cores);
    if before.quotas.len() != after.quotas.len() {
        return None;
    }
    for ((_, before), (cores, after)) in before.quotas.iter().zip(&after.quotas) {
        idle_cores = idle_cores.min(cores - rate(*before, *after)?);
    }
    Some(room::Rates {
        over_seconds: seconds,
        idle_cores,
        swap_in_bytes: rate(before.swap_in_bytes as f64, after.swap_in_bytes as f64)?,
        stalled_share: rate(before.stalled_seconds, after.stalled_seconds)?,
    })
}

pub fn epoch_seconds() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |since| since.as_secs_f64())
}

impl<'a> Observer<'a> {
    pub fn new(store: &'a Store, policy: &'a Policy, measures_rates: bool) -> Self {
        Self {
            store,
            policy,
            started: Instant::now(),
            log: UsageLog::new(store.log_path()),
            forecasts: ForecastLog::new(store.log_path()),
            denied: BTreeSet::new(),
            rates: (measures_rates && !policy.by_room).then(Rates::default),
            meter: Meter::default(),
            footprints: None,
            moved_start: None,
        }
    }

    /// The time the settle rule counts from. A time after now is of a clock that moved: it counts as the
    /// moment this process first saw it, so it delays a start once and never blocks one.
    fn last_extra_start(&mut self, now_epoch: f64) -> Option<f64> {
        let start = self.store.last_extra_start()?;
        if start <= now_epoch {
            return Some(start);
        }
        match self.moved_start {
            Some((moved, seen_at)) if moved == start => Some(seen_at.min(now_epoch)),
            _ => {
                self.moved_start = Some((start, now_epoch));
                Some(now_epoch)
            }
        }
    }

    /// One look for `me`. Every ticket's owner is checked only while a slot is free that `me` may use, which is
    /// when a turn is decided: with a hundred waiters, checking each ticket at each look would cost more than all else.
    pub fn view(&mut self, me: &Waiter) -> View {
        let mut view = self.machine_view();
        let extra_is_free = self.store.layout.extra().any(|slot| view.slots[usize::from(slot.0)] == SlotState::Free);
        // The many waiters far back leave it until they come nearer.
        if self.policy.by_room && me.slot != SlotNeed::Shared && me.measures_room && extra_is_free {
            view.room = self.room(me, &view);
            let rates = view.room.as_ref().and_then(|room| room.rates);
            view.machine.idle_share = rates.map(|rates| (rates.idle_cores / f64::from(sys::cores())).clamp(0.0, 1.0));
            view.machine.swap_in_bytes = rates.map(|rates| rates.swap_in_bytes);
        }
        let layout = self.store.layout;
        let depths = match me.slot {
            SlotNeed::Shared => None,
            SlotNeed::OwnOrLoan(_) => Some([Depth::Live; 2]),
            SlotNeed::Own => {
                let is_free = |slot: SlotIndex| view.slots[usize::from(slot.0)] == SlotState::Free;
                // A short job may spill into the normal slots.
                let base_is_free = layout.of(me.lane).into_iter().any(is_free)
                    || (me.lane == Lane::Short && layout.normal().any(is_free));
                let may_start = base_is_free || (layout.extra().any(is_free) && gate::has_room(&view, self.policy));
                let mine = if may_start { Depth::Live } else { Depth::Names };
                Some(Lane::BOTH.map(
                    |lane| {
                        if layout.queue_of(lane) == layout.queue_of(me.lane) { mine } else { Depth::Head }
                    },
                ))
            }
        };
        self.add_queues(&mut view, depths, matches!(me.slot, SlotNeed::OwnOrLoan(_)));
        view.resources = self.resources(&me.wait_for, Depth::Head);
        view
    }

    /// Forgets what the running jobs use, so the next look reads it again.
    pub fn read_memory_again(&mut self) {
        self.footprints = None;
    }

    fn room(&mut self, me: &Waiter, view: &View) -> Option<Room> {
        let slots = &view.slots;
        let pressure = sys::pressure()?;
        let rates = self.meter.add(Instant::now(), &pressure);
        let holder = |slot: &SlotState| match slot {
            SlotState::Busy { job: Some(job), .. } => Some(job.pid),
            _ => None,
        };
        let named = slots.iter().filter_map(|slot| match slot {
            SlotState::Busy { demand, .. } => *demand,
            _ => None,
        });
        let without = named.chain([me.demand]).filter(|demand| demand.forecast.is_none());
        let learned = self.forecasts.of(without.filter_map(|demand| demand.group));
        let mut room = Room {
            mine: me.demand,
            learned,
            memory_bytes: pressure.memory_bytes,
            headroom_bytes: pressure.headroom_bytes,
            cores: pressure.cores,
            shares_cores: gate::shares_cores(view, self.policy, pressure.cores),
            rates,
            calm_seconds: self.meter.short_at.map(|at| at.elapsed().as_secs_f64()),
            footprints: vec![sys::Memory::default(); slots.len()],
        };
        // Every process is looked at next, which is for nothing when the job would not even fit alone.
        if !room::fits_alone(&room) {
            return Some(room);
        }
        if self.footprints.as_ref().is_none_or(|(at, _)| at.elapsed() >= FOOTPRINTS_LAST) {
            let holders: Vec<Pid> = slots.iter().filter_map(holder).collect();
            self.footprints = Some((Instant::now(), sys::tree_memory(&holders)));
        }
        let footprint = |slot| Some(*self.footprints.as_ref()?.1.get(&holder(slot)?)?);
        room.footprints = slots.iter().map(|slot| footprint(slot).unwrap_or_default()).collect();
        Some(room)
    }

    /// One look at everything, as `--status` shows it.
    pub fn whole_view(&mut self, resources: &BTreeSet<ResourceName>) -> View {
        let mut view = self.machine_view();
        self.add_queues(&mut view, Some([Depth::Live; 2]), false);
        view.resources = self.resources(resources, Depth::Live);
        view
    }

    fn slots(&self) -> Vec<SlotState> {
        let state = |slot: SlotIndex| {
            if self.denied.contains(&slot) { SlotState::Denied } else { self.store.slot_state(slot) }
        };
        self.store.layout.all().map(state).collect()
    }

    /// The slots and the readings, with no queue looked at yet.
    fn machine_view(&mut self) -> View {
        let layout = self.store.layout;
        let slots = self.slots();
        let now_epoch = epoch_seconds();
        if let Some(rates) = &mut self.rates {
            rates.update();
        }
        let machine = Machine {
            load1: sys::load1(),
            free_percent: sys::free_memory_percent(),
            idle_share: self.rates.as_ref().and_then(|rates| rates.idle_share),
            swap_in_bytes: self.rates.as_ref().and_then(|rates| rates.swap_in_bytes),
        };
        // An older version leaves no note of its start, so the text of each extra job counts too.
        let starts: Vec<Option<f64>> = layout
            .extra()
            .filter_map(|slot| match &slots[usize::from(slot.0)] {
                SlotState::Busy { job, .. } => Some(job.and_then(|job| job.start).map(|start| start.0 as f64 / 1e9)),
                _ => None,
            })
            .collect();
        // Only a start beside another extra job looks at the time of the last one.
        let last_extra_start = if starts.is_empty() {
            None
        } else {
            let named = starts.into_iter().flatten().filter(|start| *start <= now_epoch);
            self.last_extra_start(now_epoch).into_iter().chain(named).max_by(f64::total_cmp)
        };
        View {
            now_epoch,
            now: self.started.elapsed(),
            slots,
            lanes: [QueueView::Listed(Vec::new()), QueueView::Listed(Vec::new())],
            resources: BTreeMap::new(),
            usage: None,
            machine,
            room: None,
            last_extra_start,
        }
    }

    fn add_queues(&mut self, view: &mut View, depths: Option<[Depth; 2]>, read_lenders: bool) {
        let Some([normal, short]) = depths else { return };
        let layout = self.store.layout;
        let normal = self.store.queue_view(&QueueId::Lane(Lane::Normal), normal, read_lenders);
        let short = match layout.queue_of(Lane::Short) {
            Lane::Normal => normal.clone(),
            Lane::Short => self.store.queue_view(&QueueId::Lane(Lane::Short), short, read_lenders),
        };
        // With one directory in the queue, use cannot change whose turn it is, so the log stays unread.
        let directories: HashSet<_> = normal.tickets().iter().filter_map(|ticket| ticket.name.dir).collect();
        view.lanes = [normal, short];
        let now_epoch = view.now_epoch;
        view.usage = (directories.len() > 1).then(|| {
            let running = layout.normal().filter_map(|slot| match view.slots.get(usize::from(slot.0))? {
                SlotState::Busy { job: Some(job), dir: Some(dir), .. } => {
                    Some(Span { start: job.start?.0 as f64 / 1e9, end: now_epoch, dir: *dir, slot: i64::from(slot.0) })
                }
                _ => None,
            });
            seconds_per_directory(self.log.spans(now_epoch).iter().copied().chain(running).collect(), now_epoch)
        });
    }

    fn resources(&self, names: &BTreeSet<ResourceName>, depth: Depth) -> BTreeMap<ResourceName, ResourceView> {
        names
            .iter()
            .map(|name| {
                let lock = self.store.lock_state(&self.store.resource_path(name));
                let queue = self.store.queue_view(&QueueId::Resource(name.clone()), depth, false);
                (name.clone(), ResourceView { held: lock != LockState::Free, denied: lock == LockState::Denied, queue })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn looks_with_rates(pause: Duration, is_tight: bool) -> usize {
        let (start, mut meter) = (Instant::now(), Meter::default());
        let look = |number: u32| {
            let age = pause * number;
            let pressure = sys::Pressure {
                memory_bytes: 1 << 33,
                headroom_bytes: 1 << 32,
                cores: 4.0,
                idle_core_seconds: age.as_secs_f64(),
                quotas: Vec::new(),
                swap_in_bytes: 0,
                stalled_seconds: 0.0,
                is_tight,
                is_critical: false,
            };
            let rates = meter.add(start + age, &pressure)?;
            assert!((rates.idle_cores - 1.0).abs() < 0.01, "{rates:?}");
            Some(rates)
        };
        (0..).take_while(|number| pause * *number < Duration::from_secs(10)).filter_map(look).count()
    }

    #[test]
    fn a_waiter_has_rates_at_every_look_but_the_first_ones() {
        assert_eq!(looks_with_rates(Duration::from_millis(50), false), 198);
        assert_eq!(looks_with_rates(Duration::from_millis(50), true), 178, "the first 1.1 s give none");
        assert_eq!(looks_with_rates(Duration::from_millis(950), true), 9);
    }
}
