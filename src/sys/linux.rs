//! Process and memory readings on Linux, from `/proc`.

use std::fs;

use super::Process;
use crate::model::Pid;

/// `ru_maxrss` is in kilobytes here.
pub const MAXRSS_UNITS_PER_MB: f64 = 1024.0;

/// What the kernel says of `pid`, or `None` when it is gone or hidden.
pub fn process(pid: Pid) -> Option<Process> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name sits in parentheses and can hold spaces and parentheses itself.
    let mut fields = stat.get(stat.rfind(')')? + 2..)?.split(' ');
    let state = fields.next()?;
    Some(Process { parent: fields.next()?.parse().ok()?, is_suspended: state == "T" })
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
