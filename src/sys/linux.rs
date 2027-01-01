//! Process and memory readings on Linux, from `/proc`.

use std::fs;

use super::{Counters, Process};
use crate::model::Pid;

/// `ru_maxrss` is in kilobytes here.
pub const MAXRSS_UNITS_PER_MB: f64 = 1024.0;

/// From `asm-generic/siginfo.h`: the kernel sent the signal, and no process did.
const SI_KERNEL: i32 = 0x80;

/// What the kernel says of `pid`, or `None` when it is gone, hidden, or ended and not waited for yet.
pub fn process(pid: Pid) -> Option<Process> {
    // The kernel cuts the command name at 15 bytes, which can split a character.
    let stat = String::from_utf8_lossy(&fs::read(format!("/proc/{pid}/stat")).ok()?).into_owned();
    // The command name sits in parentheses and can hold spaces and parentheses itself.
    let mut fields = stat.get(stat.rfind(')')? + 2..)?.split(' ');
    let state = fields.next()?;
    if state == "Z" || state == "X" {
        return None;
    }
    Some(Process {
        parent: fields.next()?.parse().ok()?,
        group: fields.next()?.parse().ok()?,
        is_suspended: state == "T",
    })
}

/// Every pid this process can see.
pub fn all_pids() -> Vec<Pid> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries.flatten().filter_map(|entry| entry.file_name().to_str()?.parse().ok()).collect()
}

/// Memory that a new job can use without swapping, as a percentage of all memory.
pub fn free_memory_percent() -> Option<f64> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let kilobytes = |key: &str| -> Option<f64> {
        meminfo.lines().find_map(|line| line.strip_prefix(key)?.trim().strip_suffix("kB")?.trim().parse().ok())
    };
    let total = kilobytes("MemTotal:")?;
    (total > 0.0).then_some(100.0 * kilobytes("MemAvailable:")? / total)
}

/// Whether the terminal sent this signal, as for Ctrl+C. A job in the same group has it already, and many tools take a second interrupt as an order to stop without cleaning up.
pub fn came_from_the_terminal(info: &libc::siginfo_t) -> bool {
    info.si_code == SI_KERNEL
}

pub fn counters() -> Option<Counters> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    // The first line sums the cores: user, nice, system, idle, iowait, irq, softirq, steal, then guest time
    // that user and nice already hold.
    let ticks: Vec<u64> =
        stat.lines().next()?.strip_prefix("cpu ")?.split(' ').filter_map(|ticks| ticks.parse().ok()).collect();
    let vmstat = fs::read_to_string("/proc/vmstat").ok()?;
    let swap_ins: u64 = vmstat.lines().find_map(|line| line.strip_prefix("pswpin ")?.parse().ok())?;
    // SAFETY: `sysconf` takes a plain number.
    let page_bytes = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    Some(Counters {
        // Time spent waiting for a disk is not room for one more job.
        idle_ticks: *ticks.get(3)?,
        all_ticks: ticks.iter().take(8).sum(),
        swap_in_bytes: swap_ins * page_bytes,
    })
}
