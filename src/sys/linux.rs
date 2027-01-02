//! Process and memory readings on Linux, from `/proc`.

use std::fs;
use std::path::{Path, PathBuf};

use super::{Counters, Pressure, Process};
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

/// Memory that only `pid` uses, swapped out or not. Files it mapped can be dropped, so they do not count.
pub fn footprint(pid: Pid) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let bytes = |key: &str| kilobytes(&status, key).unwrap_or(0) * 1024;
    Some(bytes("RssAnon:") + bytes("VmSwap:"))
}

fn kilobytes(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| line.strip_prefix(key)?.trim().strip_suffix("kB")?.trim().parse().ok())
}

/// The tightest limits of the control groups around a process.
#[derive(Debug, Default, PartialEq)]
struct Limits {
    memory_bytes: Option<u64>,
    headroom_bytes: Option<u64>,
    /// The cores of the tightest quota, and the core seconds its group used.
    quota: Option<(f64, f64)>,
}

fn limits_around(root: &Path, group: &str) -> Limits {
    let mut found = Limits::default();
    let mut directory: PathBuf = root.join(group.trim_start_matches('/'));
    while directory.starts_with(root) {
        let read = |name: &str| fs::read_to_string(directory.join(name)).unwrap_or_default();
        let number = |name: &str| read(name).trim().parse::<u64>().ok();
        if let Some(max) = number("memory.max") {
            // Files that were read once can be dropped when memory is short.
            let droppable = field(&read("memory.stat"), "inactive_file ").unwrap_or(0);
            let used = number("memory.current").unwrap_or(0).saturating_sub(droppable);
            found.memory_bytes = Some(found.memory_bytes.map_or(max, |least| least.min(max)));
            let headroom = max.saturating_sub(used);
            found.headroom_bytes = Some(found.headroom_bytes.map_or(headroom, |least| least.min(headroom)));
        }
        let quota = read("cpu.max");
        let mut words = quota.split_whitespace().map(str::parse::<f64>);
        if let (Some(Ok(time)), Some(Ok(period))) = (words.next(), words.next())
            && found.quota.is_none_or(|(least, _)| time / period < least)
        {
            let used = field(&read("cpu.stat"), "usage_usec ").unwrap_or(0);
            found.quota = Some((time / period, used as f64 / 1e6));
        }
        if !directory.pop() {
            break;
        }
    }
    found
}

fn field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| line.strip_prefix(key)?.trim().parse().ok())
}

pub fn pressure() -> Option<Pressure> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let counters = counters()?;
    // SAFETY: `sysconf` takes a plain number.
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let group = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let limits = group
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map_or(Limits::default(), |group| limits_around(Path::new("/sys/fs/cgroup"), group));
    let memory = kilobytes(&meminfo, "MemTotal:")? * 1024;
    let headroom = kilobytes(&meminfo, "MemAvailable:")? * 1024;
    let cores = std::thread::available_parallelism().map_or(1.0, |cores| cores.get() as f64);
    let idle = counters.idle_ticks as f64 / ticks_per_second;
    let stall = fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
    let stalled =
        stall.lines().find_map(|line| line.strip_prefix("some ")?.rsplit_once("total=")?.1.parse::<f64>().ok());
    Some(Pressure {
        memory_bytes: limits.memory_bytes.map_or(memory, |limit| limit.min(memory)),
        headroom_bytes: limits.headroom_bytes.map_or(headroom, |left| left.min(headroom)),
        cores,
        idle_core_seconds: idle,
        quota_used: limits.quota,
        swap_in_bytes: counters.swap_in_bytes,
        stalled_seconds: stalled.unwrap_or(0.0) / 1e6,
        is_critical: false,
    })
}
