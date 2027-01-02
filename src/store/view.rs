//! Builds the `View` of one look, reading no more of the directory than the waiter's next decision needs.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{Depth, LockState, Store};
use crate::config::Policy;
use crate::journal::UsageLog;
use crate::model::{Lane, QueueId, ResourceName, SlotIndex, SlotNeed};
use crate::policy::gate;
use crate::policy::usage::{Span, seconds_per_directory};
use crate::policy::{Machine, QueueView, ResourceView, SlotState, View, Waiter};
use crate::sys;

/// Tick counters are coarse, so a rate is measured over at least this long.
const SHORTEST_RATE_TIME: Duration = Duration::from_secs(1);

pub struct Observer<'a> {
    store: &'a Store,
    policy: &'a Policy,
    started: Instant,
    log: UsageLog,
    /// Slots whose lock file this process cannot open for writing: it never tries them again.
    pub denied: BTreeSet<SlotIndex>,
    /// `None` for a process that no rule asks a rate of.
    rates: Option<Rates>,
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
            denied: BTreeSet::new(),
            rates: measures_rates.then(Rates::default),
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
        let layout = self.store.layout;
        let depths = match me.slot {
            SlotNeed::Shared => None,
            SlotNeed::OwnOrLoan(_) => Some([Depth::Live; 2]),
            SlotNeed::Own => {
                let goes_by_use = me.lane == Lane::Normal && layout.slots > 1;
                let is_free = |slot: SlotIndex| view.slots[usize::from(slot.0)] == SlotState::Free;
                let may_start = layout.of(me.lane).into_iter().any(is_free)
                    || (layout.extra().any(is_free) && gate::has_room(&view, self.policy));
                let mine = match (goes_by_use, may_start) {
                    (true, true) => Depth::Live,
                    (true, false) => Depth::Names,
                    (false, _) => Depth::Head,
                };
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
                SlotState::Busy { job: Some(job), dir: Some(dir) } => {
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
