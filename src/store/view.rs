//! Builds the `View` of one look, reading no more of the directory than the waiter's next decision needs.

use std::collections::{BTreeSet, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::{Depth, LockState, Store};
use crate::journal::UsageLog;
use crate::model::{Lane, QueueId, ResourceName, SlotIndex, SlotNeed};
use crate::policy::usage::{Span, seconds_per_directory};
use crate::policy::{Machine, QueueView, ResourceView, SlotState, View, Waiter};
use crate::sys;

pub struct Observer<'a> {
    store: &'a Store,
    started: Instant,
    log: UsageLog,
    /// Slots whose lock file this process cannot open for writing: it never tries them again.
    pub denied: BTreeSet<SlotIndex>,
}

pub fn epoch_seconds() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |since| since.as_secs_f64())
}

impl<'a> Observer<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store, started: Instant::now(), log: UsageLog::new(store.log_path()), denied: BTreeSet::new() }
    }

    /// One look for `me`. Every ticket's owner is checked only while a slot is free, which is when a turn is
    /// decided: with a hundred waiters, checking each ticket at each look would cost more than all else.
    pub fn view(&mut self, me: &Waiter) -> View {
        let slots = self.slots();
        let layout = self.store.layout;
        let depths = match me.slot {
            SlotNeed::Shared => None,
            SlotNeed::OwnOrLoan(_) => Some([Depth::Live; 2]),
            SlotNeed::Own => {
                let goes_by_use = me.lane == Lane::Normal && layout.slots > 1;
                let mine = match (goes_by_use, slots.contains(&SlotState::Free)) {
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
        self.view_of(slots, depths, matches!(me.slot, SlotNeed::OwnOrLoan(_)), &me.wait_for)
    }

    /// One look at everything, as `--status` shows it.
    pub fn whole_view(&mut self, resources: &BTreeSet<ResourceName>) -> View {
        let slots = self.slots();
        self.view_of(slots, Some([Depth::Live; 2]), false, resources)
    }

    fn slots(&self) -> Vec<SlotState> {
        let state = |slot: SlotIndex| {
            if self.denied.contains(&slot) { SlotState::Denied } else { self.store.slot_state(slot) }
        };
        self.store.layout.all().map(state).collect()
    }

    fn view_of(
        &mut self,
        slots: Vec<SlotState>,
        depths: Option<[Depth; 2]>,
        read_lenders: bool,
        resources: &BTreeSet<ResourceName>,
    ) -> View {
        let layout = self.store.layout;
        let lanes = match depths {
            None => [QueueView::Listed(Vec::new()), QueueView::Listed(Vec::new())],
            Some([normal, short]) => {
                let normal = self.store.queue_view(&QueueId::Lane(Lane::Normal), normal, read_lenders);
                let short = match layout.queue_of(Lane::Short) {
                    Lane::Normal => normal.clone(),
                    Lane::Short => self.store.queue_view(&QueueId::Lane(Lane::Short), short, read_lenders),
                };
                [normal, short]
            }
        };
        let resources = resources
            .iter()
            .map(|name| {
                let held = self.store.lock_state(&self.store.resource_path(name)) != LockState::Free;
                let queue = self.store.queue_view(&QueueId::Resource(name.clone()), Depth::Head, false);
                (name.clone(), ResourceView { held, queue })
            })
            .collect();
        let now_epoch = epoch_seconds();
        // With one directory in the queue, use cannot change whose turn it is, so the log stays unread.
        let directories: HashSet<_> = lanes[0].tickets().iter().filter_map(|ticket| ticket.name.dir).collect();
        let usage = (directories.len() > 1).then(|| {
            let running = layout.normal().filter_map(|slot| match slots.get(usize::from(slot.0))? {
                SlotState::Busy { job: Some(job), dir: Some(dir) } => {
                    Some(Span { start: job.start?.0 as f64 / 1e9, end: now_epoch, dir: *dir, slot: i64::from(slot.0) })
                }
                _ => None,
            });
            seconds_per_directory(self.log.spans().iter().copied().chain(running).collect(), now_epoch)
        });
        View {
            now_epoch,
            now: self.started.elapsed(),
            slots,
            lanes,
            resources,
            usage,
            machine: Machine { load1: sys::load1(), free_percent: sys::free_memory_percent() },
        }
    }
}
