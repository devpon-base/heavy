//! What `heavy --status` prints: each slot, then each queue and each resource in use.

use std::fmt::Write as _;

use crate::config::Config;
use crate::model::Lane;
use crate::policy::{gate, turn};
use crate::store::{LockState, Observer, Store};

/// One line per slot, as every version prints it. The lines after them say whose turn it is, from the same
/// rules the waiters follow.
pub fn status(store: &Store, config: &Config) -> String {
    let layout = config.policy.layout;
    let mut out = String::new();
    for slot in layout.all() {
        let state = match store.lock_state(&store.slot_path(slot)) {
            LockState::Free => "free".to_owned(),
            LockState::Held(text) => {
                format!("busy {}", text.map(|text| text.line).unwrap_or_default()).trim_end().to_owned()
            }
            LockState::Denied => "cannot be read".to_owned(),
        };
        let _ = writeln!(out, "slot {slot}: {state}");
    }
    let (resources, _) = store.resource_names(config.resources.keys().cloned());
    let view = Observer::new(store, &config.policy, false).whole_view(&resources);
    for lane in Lane::BOTH.into_iter().filter(|lane| layout.queue_of(*lane) == *lane) {
        let tickets = view.lanes[lane as usize].tickets();
        let goes_by_use = lane == Lane::Normal && layout.slots > 1;
        let next = if goes_by_use {
            turn::pick(tickets, view.usage.as_ref(), view.now_epoch)
        } else {
            tickets.first().map(|ticket| &ticket.name)
        };
        if let Some(next) = next {
            let open: Vec<String> =
                gate::open_slots(&view, lane, &config.policy).iter().map(ToString::to_string).collect();
            let _ = writeln!(
                out,
                "{}: {} waiting, next {next}, may use slots {}{}",
                lane.name(),
                tickets.len(),
                open.join(" "),
                if config.policy.by_room { ", and an extra one when it fits" } else { "" }
            );
        }
    }
    for (name, resource) in &view.resources {
        let waiting = resource.queue.tickets().len();
        let holder = match store.lock_state(&store.resource_path(name)) {
            LockState::Held(Some(text)) => format!("held by pid {}", text.pid),
            LockState::Held(None) => "held".to_owned(),
            LockState::Free | LockState::Denied => "not held".to_owned(),
        };
        if resource.held || waiting > 0 {
            let _ = writeln!(out, "{name}: {holder}, {waiting} waiting");
        }
    }
    out
}
