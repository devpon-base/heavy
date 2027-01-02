//! Whose turn a free slot is.

use std::collections::HashMap;

use super::TicketView;
use crate::model::{DirKey, JobId, TicketName};

pub const LONGEST_WAIT_SECONDS: f64 = 4.0 * 3600.0;

/// The tickets in the order the free normal slots go to them. Next is always the oldest one of the directory that
/// used the normal slots least in the last hour, unless the oldest ticket of all waited four hours or goes by
/// arrival only. Directories that used them equally take turns.
pub fn in_order<'a>(
    tickets: &'a [TicketView],
    usage: Option<&HashMap<DirKey, f64>>,
    now_epoch: f64,
) -> impl Iterator<Item = &'a TicketName> {
    let mut left: Vec<&TicketName> = tickets.iter().map(|ticket| &ticket.name).collect();
    let mut served: HashMap<DirKey, u32> = HashMap::new();
    std::iter::from_fn(move || {
        let oldest = *left.first()?;
        let mut next = 0;
        if oldest.dir.is_some() && oldest.waited_seconds(now_epoch) <= LONGEST_WAIT_SECONDS {
            let used = |dir: &DirKey| {
                let seconds = usage.and_then(|usage| usage.get(dir)).copied().unwrap_or(0.0);
                (seconds, served.get(dir).copied().unwrap_or(0))
            };
            let mut least = used(oldest.dir.as_ref()?);
            for (index, name) in left.iter().enumerate() {
                // Strictly less: among equals the oldest keeps the turn.
                if let Some(uses) = name.dir.as_ref().map(used).filter(|uses| *uses < least) {
                    (next, least) = (index, uses);
                }
            }
        }
        let name = left.remove(next);
        if let Some(dir) = name.dir {
            *served.entry(dir).or_default() += 1;
        }
        Some(name)
    })
}

/// The ticket whose turn a free normal slot is.
pub fn pick<'a>(
    tickets: &'a [TicketView],
    usage: Option<&HashMap<DirKey, f64>>,
    now_epoch: f64,
) -> Option<&'a TicketName> {
    in_order(tickets, usage, now_epoch).next()
}

/// The oldest ticket, in any lane, of the jobs that may borrow the slot of `lender`.
pub fn first_borrower<'a>(queues: impl Iterator<Item = &'a [TicketView]>, lender: JobId) -> Option<&'a TicketName> {
    queues.flatten().filter(|ticket| ticket.lender == Some(lender)).map(|ticket| &ticket.name).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 2_000_000_000.0;

    fn ticket(waited: f64, dir: Option<&str>, pid: u32) -> TicketView {
        let name = TicketName {
            arrived_ns: ((NOW - waited) * 1e9) as u64,
            dir: dir.map(|dir| DirKey::of(dir.as_bytes())),
            pid,
        };
        TicketView { name, lender: None }
    }

    fn usage(pairs: &[(&str, f64)]) -> HashMap<DirKey, f64> {
        pairs.iter().map(|(dir, seconds)| (DirKey::of(dir.as_bytes()), *seconds)).collect()
    }

    fn picked(tickets: &[TicketView], usage: Option<&HashMap<DirKey, f64>>) -> u32 {
        pick(tickets, usage, NOW).unwrap().pid
    }

    #[test]
    fn the_directory_that_used_the_slots_least_goes_first() {
        let tickets = [ticket(30.0, Some("big"), 1), ticket(20.0, Some("small"), 2), ticket(10.0, Some("new"), 3)];
        assert_eq!(picked(&tickets, Some(&usage(&[("big", 900.0), ("small", 30.0)]))), 3);
        assert_eq!(picked(&tickets, Some(&usage(&[("big", 900.0), ("small", 30.0), ("new", 31.0)]))), 2);
    }

    #[test]
    fn equally_used_directories_take_turns_and_a_less_used_one_goes_first() {
        let tickets = [
            ticket(50.0, Some("a"), 1),
            ticket(40.0, Some("a"), 2),
            ticket(30.0, Some("b"), 3),
            ticket(20.0, None, 4),
            ticket(10.0, Some("new"), 5),
        ];
        let usage = usage(&[("a", 5.0), ("b", 5.0)]);
        let order: Vec<u32> = in_order(&tickets, Some(&usage), NOW).map(|name| name.pid).collect();
        assert_eq!(order, [5, 1, 3, 2, 4]);
    }

    #[test]
    fn jobs_of_one_directory_and_equals_go_by_arrival() {
        let tickets = [ticket(30.0, Some("a"), 1), ticket(20.0, Some("a"), 2), ticket(10.0, Some("b"), 3)];
        assert_eq!(picked(&tickets, Some(&usage(&[("a", 5.0), ("b", 5.0)]))), 1);
        assert_eq!(picked(&tickets, None), 1);
    }

    #[test]
    fn a_job_that_waited_four_hours_goes_first() {
        let tickets = [ticket(14_500.0, Some("big"), 1), ticket(10.0, Some("small"), 2)];
        assert_eq!(picked(&tickets, Some(&usage(&[("big", 900.0)]))), 1);
        let younger = [ticket(14_300.0, Some("big"), 1), ticket(10.0, Some("small"), 2)];
        assert_eq!(picked(&younger, Some(&usage(&[("big", 900.0)]))), 2);
    }

    #[test]
    fn a_ticket_without_a_directory_has_the_turn_only_when_it_is_the_oldest() {
        let oldest = [ticket(30.0, None, 1), ticket(20.0, Some("small"), 2)];
        assert_eq!(picked(&oldest, Some(&usage(&[]))), 1);
        let passed_over = [ticket(30.0, Some("big"), 1), ticket(20.0, None, 2), ticket(10.0, Some("small"), 3)];
        assert_eq!(picked(&passed_over, Some(&usage(&[("big", 900.0)]))), 3);
        assert_eq!(pick(&[], None, NOW), None);
    }

    #[test]
    fn the_first_borrower_is_the_oldest_ticket_of_its_lender_in_any_lane() {
        let lender = JobId::parse("0 50 7").unwrap();
        let other = JobId::parse("0 50 8").unwrap();
        let with = |mut ticket: TicketView, lender: JobId| {
            ticket.lender = Some(lender);
            ticket
        };
        let normal =
            [ticket(40.0, Some("a"), 1), with(ticket(20.0, None, 2), lender), with(ticket(35.0, None, 3), other)];
        let short = [with(ticket(30.0, None, 4), lender)];
        assert_eq!(first_borrower([&normal[..], &short[..]].into_iter(), lender).unwrap().pid, 4);
        assert_eq!(first_borrower([&normal[..1]].into_iter(), lender), None);
    }
}
