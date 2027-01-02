//! Whether one more job fits beside the running ones: what each is expected to need, against what the machine has left.

use std::collections::HashMap;

use super::{SlotState, View};
use crate::model::{Demand, Forecast, GroupKey};
use crate::sys::Memory;

const MIB: u64 = 1 << 20;
/// What a job takes that no run is known of: about the largest one in a hundred, or a quarter of a small machine.
const UNKNOWN_MEMORY: u64 = 4096 * MIB;
/// Memory kept free for jobs that need more than they did before, as a share of all and at least this much.
const MARGIN_SHARE: f64 = 0.08;
const LEAST_MARGIN: u64 = 1024 * MIB;
/// How long a job can take to get going. Until then, its cores are still to come.
const SPIN_UP_SECONDS: f64 = 0.5;
/// Less and less is expected of a running job that no run is known of. After this long it counts as what it uses.
const UNKNOWN_SECONDS: f64 = 60.0;
const CLOCK_CORRECTION: f64 = 60.0;
/// A job is past its peak once it is a quarter older than any recent run was when it last used much memory.
const PAST_PEAK_FACTOR: f64 = 1.25;
const PAST_PEAK_SECONDS: f64 = 5.0;
/// Some jobs of many cores take a while to use them, and until then the cores look idle. So all jobs together are
/// expected to use at most this many times the cores there are.
const MOST_CORES_EXPECTED: f64 = 2.0;
/// 100 pages of 16 KiB a second: under it two more jobs slowed the others by 2%, over it by 60% to 90%.
const MOST_SWAP_IN_BYTES: f64 = 1_638_400.0;
/// The share of time in which some process may stand still for lack of memory.
const MOST_STALLED_SHARE: f64 = 0.05;

/// What one waiter's look says about the room for its job.
#[derive(Clone, Debug, PartialEq)]
pub struct Room {
    pub mine: Demand,
    /// Forecasts for groups whose first run ended after this waiter or a holder came.
    pub learned: HashMap<GroupKey, Forecast>,
    pub memory_bytes: u64,
    pub headroom_bytes: u64,
    pub cores: f64,
    /// Whether the job may start although no core is idle.
    pub shares_cores: bool,
    /// `None` until this waiter has two readings some time apart.
    pub rates: Option<Rates>,
    /// Since when memory was last seen to be short, in seconds. `None` when it was not.
    pub calm_seconds: Option<f64>,
    /// Per slot, the memory its job's processes use now. Nothing where the processes cannot be seen.
    pub footprints: Vec<Memory>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rates {
    /// The time they were measured over, up to now.
    pub over_seconds: f64,
    pub idle_cores: f64,
    pub swap_in_bytes: f64,
    pub stalled_share: f64,
}

impl Rates {
    pub fn show_short_memory(&self) -> bool {
        self.swap_in_bytes > MOST_SWAP_IN_BYTES || self.stalled_share > MOST_STALLED_SHARE
    }
}

/// How long after the last sign of short memory no extra job starts.
pub const CALM_SECONDS: f64 = 3.0;

impl Room {
    fn forecast(&self, demand: Demand, age: f64) -> Forecast {
        let learned = || self.learned.get(&demand.group?).copied();
        demand.forecast.or_else(learned).unwrap_or_else(|| {
            let still_to_come = (1.0 - age / UNKNOWN_SECONDS).max(0.0);
            let bytes = UNKNOWN_MEMORY.min(self.memory_bytes / 4) as f64 * still_to_come;
            Forecast { memory_mib: (bytes / MIB as f64) as u32, centicores: 100, grows_seconds: u32::MAX }
        })
    }
}

fn margin(room: &Room) -> u64 {
    LEAST_MARGIN.max((room.memory_bytes as f64 * MARGIN_SHARE) as u64)
}

/// Whether the job would fit if the running ones took nothing more.
pub fn fits_alone(room: &Room) -> bool {
    let Some(rates) = room.rates else { return false };
    if rates.show_short_memory() || room.calm_seconds.is_some_and(|seconds| seconds < CALM_SECONDS) {
        return false;
    }
    let mine = room.forecast(room.mine, 0.0);
    (room.shares_cores || rates.idle_cores >= mine.cores().min(1.0))
        && u64::from(mine.memory_mib) * MIB + margin(room) <= room.headroom_bytes
}

pub fn fits(view: &View, room: &Room) -> bool {
    let Some(rates) = room.rates.filter(|_| fits_alone(room)) else { return false };
    let mine = room.forecast(room.mine, 0.0);
    let busy: Vec<Running> =
        view.slots.iter().enumerate().filter_map(|(slot, state)| running(view, room, slot, state)).collect();
    // The part of a job's cores that the idle time does not show, because the job is younger than the measurement.
    let unseen = |job: &Running| (1.0 - (job.age - SPIN_UP_SECONDS) / rates.over_seconds).clamp(0.0, 1.0);
    let claimed_cores: f64 = busy.iter().map(|job| unseen(job) * job.forecast.cores()).sum();
    let expected_cores = mine.cores() + busy.iter().map(|job| job.forecast.cores()).sum::<f64>();
    let cores_are_taken =
        rates.idle_cores - claimed_cores < mine.cores().min(1.0) || expected_cores > room.cores * MOST_CORES_EXPECTED;
    if cores_are_taken && !room.shares_cores {
        return false;
    }
    // Copies of one command often grow alike, so what one has reached counts for all of them.
    let need = |group: Option<GroupKey>, forecast: Forecast| {
        let reached = busy.iter().filter(|job| group.is_some() && job.group == group);
        let most = reached.map(|job| job.footprint.all_bytes).max().unwrap_or(0);
        (u64::from(forecast.memory_mib) * MIB).max(most + most / 4)
    };
    let still_to_come = |job: &Running| {
        let is_past_peak = job.age > f64::from(job.forecast.grows_seconds) * PAST_PEAK_FACTOR + PAST_PEAK_SECONDS;
        let most = if is_past_peak { job.footprint.all_bytes } else { need(job.group, job.forecast) };
        most.saturating_sub(job.footprint.resident_bytes)
    };
    let promised: u64 = busy.iter().map(still_to_come).sum();
    need(room.mine.group, mine) + promised + margin(room) <= room.headroom_bytes
}

struct Running {
    group: Option<GroupKey>,
    forecast: Forecast,
    footprint: Memory,
    age: f64,
}

fn running(view: &View, room: &Room, slot: usize, state: &SlotState) -> Option<Running> {
    let age = match state {
        SlotState::Free => return None,
        // It may be busy, and a holder that wrote nothing yet has just started.
        SlotState::Denied | SlotState::Busy { job: None, .. } => 0.0,
        SlotState::Busy { job: Some(job), .. } => job.start.map_or(f64::INFINITY, |start| {
            let age = view.now_epoch - start.0 as f64 / 1e9;
            // A start long after now is of a clock that was set back.
            if age < -CLOCK_CORRECTION { f64::INFINITY } else { age.max(0.0) }
        }),
    };
    let demand = match state {
        SlotState::Busy { demand: Some(demand), .. } => *demand,
        _ => Demand::default(),
    };
    let forecast = room.forecast(demand, age);
    Some(Running {
        group: demand.group,
        forecast,
        footprint: room.footprints.get(slot).copied().unwrap_or_default(),
        age,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use super::*;
    use crate::model::{GroupKey, JobId, SlotIndex, StartId};
    use crate::policy::{Machine, QueueView};

    const NOW: f64 = 2_000_000_000.0;
    const GUEST: u64 = 6144 * MIB;

    fn demand(memory_mib: u32, centicores: u32, group: u32) -> Demand {
        Demand { group: Some(GroupKey(group)), forecast: Some(Forecast { memory_mib, centicores, grows_seconds: 600 }) }
    }

    fn busy(age: f64, demand: Option<Demand>) -> SlotState {
        let start = Some(StartId(((NOW - age) * 1e9) as u64));
        SlotState::Busy { job: Some(JobId { slot: SlotIndex(0), pid: 1, start }), dir: None, demand }
    }

    /// Whether `mine` fits in `headroom_mib` beside jobs given as age, demand and footprint in MiB.
    fn with(mine: Demand, headroom_mib: u64, idle_cores: f64, jobs: &[(f64, Option<Demand>, u64)]) -> bool {
        let (view, room) = look(mine, headroom_mib, idle_cores, jobs);
        fits(&view, &room)
    }

    fn look(mine: Demand, headroom_mib: u64, idle_cores: f64, jobs: &[(f64, Option<Demand>, u64)]) -> (View, Room) {
        let view = View {
            now_epoch: NOW,
            now: Duration::ZERO,
            slots: jobs.iter().map(|(age, demand, _)| busy(*age, *demand)).collect(),
            lanes: [QueueView::Listed(Vec::new()), QueueView::Listed(Vec::new())],
            resources: BTreeMap::new(),
            usage: None,
            machine: Machine::default(),
            room: None,
            last_extra_start: None,
        };
        let room = Room {
            mine,
            learned: HashMap::new(),
            memory_bytes: GUEST,
            headroom_bytes: headroom_mib * MIB,
            cores: 4.0,
            shares_cores: false,
            rates: Some(Rates { over_seconds: 1.0, idle_cores, swap_in_bytes: 0.0, stalled_share: 0.0 }),
            calm_seconds: None,
            footprints: jobs
                .iter()
                .map(|(_, _, footprint)| {
                    let bytes = footprint * MIB;
                    Memory { all_bytes: bytes, resident_bytes: bytes }
                })
                .collect(),
        };
        (view, room)
    }

    #[test]
    fn small_jobs_start_beside_a_program_that_holds_most_of_the_memory() {
        let small = demand(128, 25, 1);
        let grown = (10.0, Some(small), 94);
        assert!(with(small, 1938, 2.0, &[grown; 4]), "a fixed share of free memory would keep this job waiting");
    }

    #[test]
    fn memory_that_running_jobs_will_still_take_is_not_room() {
        let large = demand(830, 25, 1);
        let young = (10.0, Some(large), 50);
        assert!(!with(large, 3400, 4.0, &[young; 5]), "five jobs still need 3900 MiB of the 3400");
        let grown = (10.0, Some(large), 664);
        assert!(with(large, 3400, 4.0, &[grown; 5]), "they take 830 MiB more, and 830 and the margin fit beside that");
    }

    #[test]
    fn memory_that_was_swapped_out_comes_back_as_need() {
        let large = demand(830, 25, 1);
        let (view, mut room) = look(large, 2300, 4.0, &[(10.0, Some(large), 830)]);
        assert!(fits(&view, &room));
        room.footprints[0].resident_bytes = 100 * MIB;
        assert!(!fits(&view, &room));
    }

    #[test]
    fn a_job_that_grew_past_its_forecast_raises_that_of_its_copies() {
        let small = demand(128, 25, 1);
        let other = demand(128, 25, 2);
        let jobs = [(10.0, Some(small), 800), (10.0, Some(small), 80)];
        assert!(!with(small, 3000, 4.0, &jobs), "two more copies may take 920 and 1000 MiB");
        assert!(with(other, 3000, 4.0, &jobs));
    }

    #[test]
    fn a_new_job_keeps_its_cores_until_the_idle_time_shows_them() {
        let job = demand(128, 100, 1);
        assert!(!with(job, 4000, 1.5, &[(0.5, Some(job), 50)]));
        assert!(!with(job, 4000, 1.5, &[(0.9, Some(job), 50)]), "0.6 of its core is still to come");
        assert!(with(job, 4000, 1.5, &[(1.0, Some(job), 50)]));
        assert!(with(job, 4000, 1.0, &[(1.5, Some(job), 50)]), "the measurement holds all of it");
        assert!(with(demand(128, 800, 2), 4000, 1.0, &[]), "a wide job needs one idle core to start");
        assert!(!with(demand(128, 25, 2), 4000, 0.2, &[]));
    }

    #[test]
    fn a_job_without_a_known_run_counts_as_a_large_one_that_shrinks_over_a_minute() {
        let small = demand(128, 25, 1);
        assert!(!with(small, 2600, 4.0, &[(0.0, None, 0)]), "1536 MiB may come");
        assert!(!with(small, 1900, 4.0, &[(30.0, None, 0)]), "768 MiB may still come");
        assert!(with(small, 1930, 4.0, &[(30.0, None, 0)]));
        assert!(with(small, 2600, 4.0, &[(60.0, None, 0)]));
        assert!(!with(small, 2600, 4.0, &[(-1.0, None, 0)]), "the clock was corrected by a second");
        assert!(with(small, 2600, 4.0, &[(-3600.0, None, 0)]), "an hour ahead would count as new for an hour");
        let (mut view, room) = look(small, 2600, 4.0, &[(60.0, None, 0)]);
        for state in [SlotState::Denied, SlotState::Busy { job: None, dir: None, demand: None }] {
            view.slots = vec![state];
            assert!(!fits(&view, &room), "nobody knows what it will take");
        }
    }

    #[test]
    fn the_first_run_that_ends_tells_about_all_copies() {
        let new = Demand { group: Some(GroupKey(3)), forecast: None };
        let (view, mut room) = look(new, 2600, 4.0, &[(5.0, Some(new), 80); 4]);
        assert!(!fits(&view, &room), "five unknown jobs could take 7680 MiB");
        room.learned.insert(GroupKey(3), Forecast { memory_mib: 128, centicores: 25, grows_seconds: 600 });
        assert!(fits(&view, &room));
    }

    #[test]
    fn a_job_past_its_peak_gives_back_what_it_no_longer_needs() {
        let forecast = Some(Forecast { memory_mib: 4000, centicores: 25, grows_seconds: 60 });
        let build = Demand { group: None, forecast };
        let small = demand(128, 25, 1);
        assert!(!with(small, 4000, 4.0, &[(79.0, Some(build), 300)]), "3700 MiB may still come");
        assert!(with(small, 4000, 4.0, &[(81.0, Some(build), 300)]));
    }

    #[test]
    fn wide_jobs_that_do_not_work_yet_still_count() {
        let wide = demand(128, 300, 1);
        assert!(with(wide, 5000, 4.0, &[(30.0, Some(wide), 128)]));
        assert!(!with(wide, 5000, 4.0, &[(30.0, Some(wide), 128); 2]), "nine cores of work on four");
    }

    #[test]
    fn a_job_that_may_share_busy_cores_still_needs_memory() {
        let (view, mut room) = look(demand(1000, 100, 1), 2100, 0.0, &[]);
        assert!(!fits(&view, &room));
        room.shares_cores = true;
        assert!(fits(&view, &room));
        room.headroom_bytes = 2000 * MIB;
        assert!(!fits(&view, &room));
    }

    #[test]
    fn signs_of_short_memory_close_the_extras_for_a_while() {
        let (view, mut room) = look(demand(128, 25, 1), 5000, 4.0, &[]);
        assert!(fits(&view, &room));
        room.calm_seconds = Some(2.9);
        assert!(!fits(&view, &room));
        room.calm_seconds = Some(3.0);
        assert!(fits(&view, &room));
        for (swap_in_bytes, stalled_share) in [(2e6, 0.0), (0.0, 0.06)] {
            room.rates = Some(Rates { over_seconds: 1.0, idle_cores: 4.0, swap_in_bytes, stalled_share });
            assert!(!fits(&view, &room));
        }
        room.rates = None;
        assert!(!fits(&view, &room), "without a reading nobody knows");
    }
}
