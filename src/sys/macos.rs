//! Process and memory readings on macOS, from libproc and the Mach host.

use std::sync::OnceLock;

use super::{Counters, Memory, Pressure, Process};
use crate::model::Pid;

/// `ru_maxrss` is in bytes here.
pub const MAXRSS_UNITS_PER_MB: f64 = 1_048_576.0;

// Unlike the full `proc_bsdinfo`, the short one is readable for root's processes too.
const PROC_PIDT_SHORTBSDINFO: i32 = 13;
const SSTOP: u32 = 4;
const HOST_CPU_LOAD_INFO: i32 = 3;
const PROCESSOR_CPU_LOAD_INFO: i32 = 2;
const RUSAGE_INFO_V0: i32 = 0;
/// Where `ri_resident_size` and `ri_phys_footprint` sit in `struct rusage_info_v0`, in 64-bit words.
const RESIDENT_WORD: usize = 8;
const FOOTPRINT_WORD: usize = 9;
const PRESSURE_WARN: u64 = 2;
const PRESSURE_CRITICAL: u64 = 4;
/// Where the counts of purgeable, speculative and file pages sit in `struct vm_statistics64`, in 32-bit words.
const PURGEABLE_WORD: usize = 22;
const SPECULATIVE_WORD: usize = 23;
const FILE_PAGES_WORD: usize = 34;
const HOST_VM_INFO64: i32 = 4;
const HOST_VM_INFO64_COUNT: u32 = 38;
/// Where `swapins`, a 64-bit count of pages, starts in `struct vm_statistics64`, in 32-bit words.
const SWAPINS_WORD: usize = 28;

unsafe extern "C" {
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut libc::c_void, size: i32) -> i32;
    fn proc_listallpids(buffer: *mut libc::c_void, size: i32) -> i32;
    fn mach_host_self() -> u32;
    fn host_statistics(host: u32, flavor: i32, info: *mut u32, count: *mut u32) -> i32;
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn host_processor_info(host: u32, flavor: i32, cores: *mut u32, info: *mut *mut u32, count: *mut u32) -> i32;
    fn host_statistics64(host: u32, flavor: i32, info: *mut u32, count: *mut u32) -> i32;
}

/// The host port is asked for once, because each call adds a reference to it.
fn host() -> u32 {
    static HOST: OnceLock<u32> = OnceLock::new();
    // SAFETY: the call takes no arguments and returns a port name.
    *HOST.get_or_init(|| unsafe { mach_host_self() })
}

/// `struct vm_statistics64` as 32-bit words.
fn vm_statistics() -> Option<[u32; 64]> {
    let mut words = [0u32; 64];
    let mut count = HOST_VM_INFO64_COUNT;
    // SAFETY: the buffer is larger than the `count` words the kernel may write.
    (unsafe { host_statistics64(host(), HOST_VM_INFO64, words.as_mut_ptr(), &mut count) } == 0).then_some(words)
}

/// What the kernel says of `pid`, or `None` when it is gone, ended and not waited for yet, or hidden by a sandbox.
pub fn process(pid: Pid) -> Option<Process> {
    // struct proc_bsdshortinfo: pid, parent pid, group, status, then names and ids this does not read.
    let mut info = [0u32; 16];
    let size = size_of_val(&info) as i32;
    // SAFETY: the kernel writes at most `size` bytes into the buffer.
    let written = unsafe { proc_pidinfo(pid as i32, PROC_PIDT_SHORTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
    (written == size).then_some(Process { parent: info[1], group: info[2], is_suspended: info[3] == SSTOP })
}

/// Never known here: a signal from the terminal looks like one from `kill`. Forwarding one twice is better than
/// losing one.
pub fn came_from_the_terminal(_info: &libc::siginfo_t) -> bool {
    false
}

/// Every pid, or none in a sandbox that denies the list.
pub fn all_pids() -> Vec<Pid> {
    // SAFETY: a null buffer asks for the count, and the second call gets room for twice that many.
    unsafe {
        let count = proc_listallpids(std::ptr::null_mut(), 0).max(0) as usize;
        let mut pids = vec![0i32; 2 * count];
        let found = proc_listallpids(pids.as_mut_ptr().cast(), size_of_val(pids.as_slice()) as i32).max(0) as usize;
        pids.truncate(found);
        pids.into_iter().filter(|pid| *pid > 0).map(|pid| pid as Pid).collect()
    }
}

/// Free, active and inactive pages as a percentage of memory: what `kern.memorystatus_level` reports, read
/// from the counters behind it, because some sandboxes deny that sysctl.
pub fn free_memory_percent() -> Option<f64> {
    // The structure starts with the free, active and inactive page counts.
    let available: u64 = vm_statistics()?[..3].iter().map(|pages| u64::from(*pages)).sum();
    // SAFETY: `sysconf` takes a plain number.
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    (pages > 0).then_some(100.0 * available as f64 / pages as f64)
}

pub fn counters() -> Option<Counters> {
    // User, system, idle and nice ticks, summed over the cores.
    let mut ticks = [0u32; 4];
    let mut count = ticks.len() as u32;
    // SAFETY: the buffer holds the `count` words the kernel may write.
    if unsafe { host_statistics(host(), HOST_CPU_LOAD_INFO, ticks.as_mut_ptr(), &mut count) } != 0 {
        return None;
    }
    let vm = vm_statistics()?;
    let swap_ins = u64::from(vm[SWAPINS_WORD]) | (u64::from(vm[SWAPINS_WORD + 1]) << 32);
    // SAFETY: `sysconf` takes a plain number.
    let page_bytes = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    Some(Counters {
        idle_ticks: u64::from(ticks[2]),
        all_ticks: ticks.iter().map(|ticks| u64::from(*ticks)).sum(),
        swap_in_bytes: swap_ins * page_bytes,
    })
}

/// The footprint is what Activity Monitor shows. It leaves out the files `pid` mapped, which can be dropped.
pub fn memory(pid: Pid) -> Option<Memory> {
    let mut usage = [0u64; 32];
    // SAFETY: the buffer is larger than `struct rusage_info_v0`.
    (unsafe { proc_pid_rusage(pid as i32, RUSAGE_INFO_V0, usage.as_mut_ptr()) } == 0).then(|| Memory {
        all_bytes: usage[FOOTPRINT_WORD],
        resident_bytes: usage[FOOTPRINT_WORD].min(usage[RESIDENT_WORD]),
    })
}

fn sysctl(name: &std::ffi::CStr) -> Option<u64> {
    let mut value = 0u64;
    let mut size = size_of_val(&value);
    // SAFETY: the kernel writes at most `size` bytes. A 32-bit value fills the low half on these machines.
    let result =
        unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut value).cast(), &mut size, std::ptr::null_mut(), 0) };
    (result == 0).then_some(value)
}

/// Idle ticks summed over the cores. `host_statistics` gives the same sum up to a second late.
fn idle_ticks() -> Option<u64> {
    let (mut cores, mut info, mut count) = (0u32, std::ptr::null_mut::<u32>(), 0u32);
    // SAFETY: on success the kernel maps `count` words at `info`, which are read and given back once.
    unsafe {
        if host_processor_info(host(), PROCESSOR_CPU_LOAD_INFO, &mut cores, &mut info, &mut count) != 0 {
            return None;
        }
        let idle = std::slice::from_raw_parts(info, count as usize).chunks(4).map(|ticks| u64::from(ticks[2])).sum();
        #[allow(deprecated, reason = "the replacement is another crate for one port name")]
        libc::vm_deallocate(libc::mach_task_self(), info as usize, count as usize * size_of::<u32>());
        Some(idle)
    }
}

/// Pages that a job can get without anything being compressed or written out. The file pages hold the speculative ones.
fn available_pages() -> Option<u64> {
    let now = || {
        let free = sysctl(c"vm.page_free_count")?;
        Some(free + sysctl(c"vm.page_purgeable_count")? + sysctl(c"vm.page_pageable_external_count")?)
    };
    // A sandbox can deny the exact counts. These are up to a second old.
    now().or_else(|| {
        let vm = vm_statistics()?;
        let count = |word: usize| u64::from(vm[word]);
        // Here the free pages hold the speculative ones too.
        Some((count(0) + count(PURGEABLE_WORD) + count(FILE_PAGES_WORD)).saturating_sub(count(SPECULATIVE_WORD)))
    })
}

pub fn pressure() -> Option<Pressure> {
    // SAFETY: `sysconf` takes plain numbers.
    let [page_bytes, pages, ticks_per_second] =
        [libc::_SC_PAGESIZE, libc::_SC_PHYS_PAGES, libc::_SC_CLK_TCK].map(|name| unsafe { libc::sysconf(name) } as u64);
    let counters = counters()?;
    let level = sysctl(c"kern.memorystatus_vm_pressure_level");
    Some(Pressure {
        memory_bytes: pages * page_bytes,
        headroom_bytes: available_pages()? * page_bytes,
        cores: f64::from(super::cores()),
        idle_core_seconds: idle_ticks().unwrap_or(counters.idle_ticks) as f64 / ticks_per_second as f64,
        quotas: Vec::new(),
        swap_in_bytes: counters.swap_in_bytes,
        stalled_seconds: 0.0,
        is_tight: level.is_none_or(|level| level >= PRESSURE_WARN),
        is_critical: level.is_some_and(|level| level >= PRESSURE_CRITICAL),
    })
}
