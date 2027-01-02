//! Process and memory readings on Linux, from `/proc`.

use std::fs;
use std::path::Path;

use super::{Counters, Memory, Pressure, Process};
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

/// Files that `pid` mapped can be dropped, so they do not count.
pub fn memory(pid: Pid) -> Option<Memory> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let bytes = |key: &str| kilobytes(&status, key).unwrap_or(0) * 1024;
    let resident_bytes = bytes("RssAnon:");
    Some(Memory { all_bytes: resident_bytes + bytes("VmSwap:"), resident_bytes })
}

fn kilobytes(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| line.strip_prefix(key)?.trim().strip_suffix("kB")?.trim().parse().ok())
}

fn field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| line.strip_prefix(key)?.trim().parse().ok())
}

/// The limits of the control groups around a process.
#[derive(Debug, PartialEq)]
struct Limits {
    /// The least of them, or the most there is where none is set.
    memory_bytes: u64,
    headroom_bytes: u64,
    /// The cores of each quota, and the core seconds its group used.
    quotas: Vec<(f64, f64)>,
}

/// `None` when a group has a limit and does not say how much of it is used.
fn limits_around(root: &Path, group: &str) -> Option<Limits> {
    let mut found = Limits { memory_bytes: u64::MAX, headroom_bytes: u64::MAX, quotas: Vec::new() };
    for directory in root.join(group.trim_start_matches('/')).ancestors().take_while(|path| path.starts_with(root)) {
        let read = |name: &str| fs::read_to_string(directory.join(name)).ok();
        if let Some(max) = read("memory.max").and_then(|max| max.trim().parse::<u64>().ok()) {
            // Files that were read once can be dropped when memory is short.
            let droppable = field(&read("memory.stat")?, "inactive_file ").unwrap_or(0);
            let used: u64 = read("memory.current")?.trim().parse().ok()?;
            found.memory_bytes = found.memory_bytes.min(max);
            found.headroom_bytes = found.headroom_bytes.min(max.saturating_sub(used.saturating_sub(droppable)));
        }
        let quota = read("cpu.max").unwrap_or_default();
        let mut words = quota.split_whitespace().map(str::parse::<f64>);
        if let (Some(Ok(time)), Some(Ok(period))) = (words.next(), words.next()) {
            found.quotas.push((time / period, field(&read("cpu.stat")?, "usage_usec ")? as f64 / 1e6));
        }
    }
    Some(found)
}

/// How many cores a list such as `0-3,8` allows, and their idle ticks by the lines of `/proc/stat`.
fn allowed_cores(list: &str, stat: &str) -> Option<(f64, u64)> {
    let (mut cores, mut idle) = (0.0, 0);
    for range in list.trim().split(',') {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        for core in first.parse::<u32>().ok()?..=last.parse().ok()? {
            // A core that is not online has no line.
            let Some(ticks) = stat.lines().find_map(|line| line.strip_prefix(&format!("cpu{core} "))) else { continue };
            idle += ticks.split(' ').nth(3)?.parse::<u64>().ok()?;
            cores += 1.0;
        }
    }
    (cores > 0.0).then_some((cores, idle))
}

pub fn pressure() -> Option<Pressure> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let allowed = status.lines().find_map(|line| line.strip_prefix("Cpus_allowed_list:"))?;
    let (cores, idle_ticks) = allowed_cores(allowed, &stat)?;
    let group = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let group = group.lines().find_map(|line| line.strip_prefix("0::")).unwrap_or("/");
    let limits = limits_around(Path::new("/sys/fs/cgroup"), group)?;
    let stall = fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
    let stalled =
        stall.lines().find_map(|line| line.strip_prefix("some ")?.rsplit_once("total=")?.1.parse::<f64>().ok());
    // SAFETY: `sysconf` takes a plain number.
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    Some(Pressure {
        memory_bytes: limits.memory_bytes.min(kilobytes(&meminfo, "MemTotal:")? * 1024),
        headroom_bytes: limits.headroom_bytes.min(kilobytes(&meminfo, "MemAvailable:")? * 1024),
        cores,
        idle_core_seconds: idle_ticks as f64 / ticks_per_second,
        quotas: limits.quotas,
        swap_in_bytes: counters()?.swap_in_bytes,
        stalled_seconds: stalled.unwrap_or(0.0) / 1e6,
        is_tight: false,
        is_critical: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn the_tightest_limit_of_the_groups_around_a_process_counts() {
        let root = std::env::temp_dir().join(format!("heavy-cgroup-{}", std::process::id()));
        let inner = root.join("outer/inner");
        fs::create_dir_all(&inner).unwrap();
        let write = |path: &str, text: &str| fs::write(root.join(path), text).unwrap();
        write("outer/memory.max", &(4096 * MIB).to_string());
        write("outer/memory.current", &(3840 * MIB).to_string());
        write("outer/memory.stat", &format!("anon 1\ninactive_file {}\n", 128 * MIB));
        write("outer/cpu.max", "400000 100000\n");
        write("outer/cpu.stat", "usage_usec 7000000\nuser_usec 1\n");
        write("outer/inner/memory.max", "max\n");
        write("outer/inner/cpu.max", "max 100000\n");
        let limits = || limits_around(&root, "/outer/inner");
        let expected = Limits { memory_bytes: 4096 * MIB, headroom_bytes: 384 * MIB, quotas: vec![(4.0, 7.0)] };
        assert_eq!(limits(), Some(expected));
        fs::remove_file(root.join("outer/memory.current")).unwrap();
        assert_eq!(limits(), None, "a limit that does not say what is used is not room");
        fs::remove_dir_all(&root).unwrap();
        let none = Limits { memory_bytes: u64::MAX, headroom_bytes: u64::MAX, quotas: Vec::new() };
        assert_eq!(limits(), Some(none));
    }

    #[test]
    fn only_the_cores_this_process_may_use_count_as_idle() {
        let stat = "cpu  4 0 4 60 0\ncpu0 1 0 1 10 0\ncpu1 1 0 1 20 0\ncpu2 2 0 2 30 0\n";
        assert_eq!(allowed_cores("\t0-1\n", stat), Some((2.0, 30)));
        assert_eq!(allowed_cores("0,2", stat), Some((2.0, 40)));
        assert_eq!(allowed_cores("0-1,3-7", stat), Some((2.0, 30)), "some are not online");
        assert_eq!(allowed_cores("3", stat), None);
    }
}
