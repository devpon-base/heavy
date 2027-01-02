//! What the kernel says about processes, locks, signals and the machine. The only module with `unsafe`.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};

use crate::model::Pid;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("heavy runs on Linux and macOS");

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;

pub use os::{all_pids, free_memory_percent, memory, pressure, process};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Process {
    pub parent: Pid,
    pub group: Pid,
    /// Stopped, as after Ctrl+Z.
    pub is_suspended: bool,
}

const STOP_SIGNALS: [i32; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];
/// Signals that ask the job for something and would end `heavy` under it.
const REQUEST_SIGNALS: [i32; 2] = [libc::SIGUSR1, libc::SIGUSR2];
pub const SIGTERM: i32 = libc::SIGTERM;
pub const SIGKILL: i32 = libc::SIGKILL;

pub fn own_pid() -> Pid {
    std::process::id()
}

pub fn parent_pid() -> Pid {
    std::os::unix::process::parent_id()
}

/// The process group of this process, which its job shares.
pub fn own_group() -> Pid {
    // SAFETY: `getpgrp` takes nothing and cannot fail.
    unsafe { libc::getpgrp() as Pid }
}

pub fn is_suspended(pid: Pid) -> bool {
    process(pid).is_some_and(|process| process.is_suspended)
}

/// Whether `pid` exists. A process of another user exists too.
pub fn is_alive(pid: Pid) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

pub fn send_signal(pid: Pid, signal: i32) -> io::Result<()> {
    let pid = libc::pid_t::try_from(pid).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: `kill` takes plain numbers.
    if unsafe { libc::kill(pid, signal) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// The 1-minute load, or `None` where a sandbox denies it.
pub fn load1() -> Option<f64> {
    let mut loads = [0f64; 1];
    // SAFETY: the buffer holds the one value asked for.
    (unsafe { libc::getloadavg(loads.as_mut_ptr(), 1) } == 1).then_some(loads[0])
}

/// Totals since boot that only grow. Two readings some time apart give the idle share of the cores and the
/// rate of swap-ins over that time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Counters {
    pub idle_ticks: u64,
    pub all_ticks: u64,
    pub swap_in_bytes: u64,
}

/// The counters now, or `None` where a sandbox denies them.
pub fn counters() -> Option<Counters> {
    os::counters()
}

/// The memory that only one process, or one job, uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    /// With what was swapped out or compressed.
    pub all_bytes: u64,
    /// What it holds of the machine's memory now.
    pub resident_bytes: u64,
}

/// What decides whether one more job fits. Two readings some time apart give rates.
#[derive(Clone, Debug, PartialEq)]
pub struct Pressure {
    /// Memory that a container lets this process use, or all of it.
    pub memory_bytes: u64,
    /// What jobs can still take before the machine has to swap or a container limit is met.
    pub headroom_bytes: u64,
    /// The cores this process may use.
    pub cores: f64,
    /// Core seconds of the machine that stayed unused since boot.
    pub idle_core_seconds: f64,
    /// The cores of each quota around this process, and the core seconds used of it so far.
    pub quotas: Vec<(f64, f64)>,
    pub swap_in_bytes: u64,
    /// Seconds in which some process stood still for lack of memory. Zero where the kernel does not say.
    pub stalled_seconds: f64,
    /// The kernel says that memory is short, and its count of swap-ins can be a second old.
    pub is_tight: bool,
    /// The kernel says that memory is nearly gone.
    pub is_critical: bool,
}

/// The memory of each of `roots` with everything it started. A root that a sandbox hides is left out.
pub fn tree_memory(roots: &[Pid]) -> HashMap<Pid, Memory> {
    let parents: HashMap<Pid, Pid> =
        all_pids().into_iter().filter_map(|pid| Some((pid, process(pid)?.parent))).collect();
    let mut found: HashMap<Pid, Memory> = HashMap::new();
    for &pid in parents.keys() {
        let (mut at, mut steps) = (pid, 0);
        // A pid that was given out again in between could close a circle.
        while let Some(&parent) = parents.get(&at).filter(|_| steps < parents.len()) {
            if roots.contains(&at) {
                let (sum, own) = (found.entry(at).or_default(), memory(pid).unwrap_or_default());
                sum.all_bytes += own.all_bytes;
                sum.resident_bytes += own.resident_bytes;
                break;
            }
            (at, steps) = (parent, steps + 1);
        }
    }
    found
}

/// The cores of the machine, not the share of them a container may use: the load is the machine's too.
pub fn cores() -> u32 {
    // SAFETY: `sysconf` takes a plain number.
    u32::try_from(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }).unwrap_or(1).max(1)
}

/// Opens a file of this user with `options`, creating it when it is not there.
pub fn open_own(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    let options = options.create(true).mode(0o600);
    match options.open(path) {
        // A creator with a strict umask left the file read-only, which locks out even itself.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| error)?;
            options.open(path)
        }
        Ok(file) => {
            // A strict umask would close the file to every later process of this user.
            if file.metadata()?.permissions().mode() & 0o600 != 0o600 {
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            Ok(file)
        }
        other => other,
    }
}

/// Takes the exclusive BSD lock of `file` when nobody holds it. Closing the file is the only way it is released.
pub fn try_lock(file: &File) -> io::Result<bool> {
    flock(file, libc::LOCK_EX | libc::LOCK_NB)
}

/// Whether nobody holds the lock of `file` exclusively. The look takes a shared lock, so two looks at once
/// do not take each other for a holder.
pub fn is_unlocked(file: &File) -> io::Result<bool> {
    flock(file, libc::LOCK_SH | libc::LOCK_NB)
}

/// Waits for the exclusive lock of a file no other process has reason to hold for long.
pub fn lock(file: &File) -> io::Result<()> {
    flock(file, libc::LOCK_EX).map(|_| ())
}

fn flock(file: &File, operation: i32) -> io::Result<bool> {
    loop {
        // SAFETY: the descriptor is open for as long as `file` is borrowed.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(false),
            Some(libc::EINTR) => {}
            _ => return Err(error),
        }
    }
}

/// Gives a closed standard stream to `/dev/null`: a lock file must not get its number and the job's output.
pub fn open_standard_streams() {
    for fd in 0..3 {
        // SAFETY: `fcntl` and `open` take a number and a constant path; the new descriptor is kept for good.
        unsafe {
            if libc::fcntl(fd, libc::F_GETFD) == -1 {
                libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            }
        }
    }
}

/// A caller can leave `SIGCHLD` ignored, and the kernel then throws the exit code of the job away.
pub fn hear_of_ended_children() {
    // SAFETY: `signal` takes plain numbers.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
}

/// Whether stdin is a pipe, socket or file, which a second start of the job would find already read.
pub fn stdin_reads_once() -> bool {
    // SAFETY: `fstat` fills the zeroed buffer it is given.
    unsafe {
        let mut status: libc::stat = std::mem::zeroed();
        libc::fstat(0, &mut status) == 0 && status.st_mode & libc::S_IFMT != libc::S_IFCHR
    }
}

/// The local time of day as `HH:MM:SS`.
pub fn clock_text() -> String {
    // SAFETY: `localtime_r` fills the zeroed buffer it is given from a valid time.
    let local = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut local: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut local);
        local
    };
    format!("{:02}:{:02}:{:02}", local.tm_hour, local.tm_min, local.tm_sec)
}

static CHILD: AtomicI32 = AtomicI32::new(0);
static FIRST_STOP: AtomicI32 = AtomicI32::new(0);
/// A signal that came before the job had a pid.
static PENDING: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward(signal: libc::c_int, info: *mut libc::siginfo_t, _context: *mut libc::c_void) {
    if STOP_SIGNALS.contains(&signal) {
        let _ = FIRST_STOP.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
    }
    let child = CHILD.load(Ordering::SeqCst);
    if child <= 0 {
        // Nobody to send it to yet. Whoever empties this, here or in `forward_to`, sends it, so it goes out once.
        if STOP_SIGNALS.contains(&signal) {
            PENDING.store(signal, Ordering::SeqCst);
        } else {
            let _ = PENDING.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
        }
        send_pending();
        return;
    }
    // SAFETY: the kernel passes a valid `info` to a handler installed with SA_SIGINFO, and the calls are safe here.
    unsafe {
        // `timeout` moves itself to a group of its own, and a hang-up can go to the leader of the session only.
        let has_it_already = [libc::SIGINT, libc::SIGQUIT].contains(&signal)
            && os::came_from_the_terminal(&*info)
            && libc::getpgid(child) == libc::getpgrp();
        // The job can have ended since the first look, and its pid is free then.
        if !has_it_already && CHILD.load(Ordering::SeqCst) == child {
            libc::kill(child, signal);
        }
    }
}

fn send_pending() {
    let child = CHILD.load(Ordering::SeqCst);
    if child <= 0 {
        return;
    }
    let signal = PENDING.swap(0, Ordering::SeqCst);
    if signal != 0 {
        // SAFETY: `kill` is safe to call from a signal handler.
        unsafe { libc::kill(child, signal) };
    }
}

fn handle_stop_signals(handler: libc::sighandler_t) {
    for signal in STOP_SIGNALS.into_iter().chain(REQUEST_SIGNALS) {
        // SAFETY: the handler only touches atomics and makes calls that a handler may make. SA_RESTART keeps a
        // wait from failing.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            // `nohup` ignores SIGHUP for the job too, and a signal with a handler is reset to end it.
            libc::sigaction(signal, std::ptr::null(), &mut action);
            if action.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            action.sa_sigaction = handler;
            action.sa_flags = libc::SA_RESTART | libc::SA_SIGINFO;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// From now on no signal that can be caught and has a use ends `heavy`: they go to the job, once it is named.
pub fn forward_stop_signals() {
    FIRST_STOP.store(0, Ordering::SeqCst);
    CHILD.store(0, Ordering::SeqCst);
    PENDING.store(0, Ordering::SeqCst);
    handle_stop_signals(forward as *const () as libc::sighandler_t);
}

/// Names the job that gets the stop signals, and sends it the one that came before it had a name.
pub fn forward_to(child: Pid) {
    CHILD.store(child as i32, Ordering::SeqCst);
    send_pending();
}

/// Lets a stop signal end `heavy` again, and gives the first one that came while the job ran.
pub fn stop_forwarding() -> Option<i32> {
    handle_stop_signals(libc::SIG_DFL);
    // Read last: a stop can arrive up to here.
    Some(FIRST_STOP.load(Ordering::SeqCst)).filter(|signal| *signal != 0)
}

/// Whether the job `pid` ended, also while the thread that waits for it has not said so yet.
pub fn has_ended(pid: Pid) -> bool {
    // SAFETY: `waitid` fills the zeroed buffer it is given. WNOWAIT leaves the child to the thread that waits.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // An error says that the child is gone already.
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) == -1 || info.si_pid() != 0
    }
}

/// Ends this process by the signal that ended its job, so a loop in a shell stops as it does without `heavy`.
/// It returns only for a signal that would leave a core file or that does not end a process.
pub fn end_by(signal: i32) {
    if [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGUSR1, libc::SIGUSR2].contains(&signal) {
        // SAFETY: `raise` takes a plain number.
        unsafe { libc::raise(signal) };
    }
}

/// The first stop signal that came since `forward_stop_signals`.
pub fn first_stop() -> Option<i32> {
    Some(FIRST_STOP.load(Ordering::SeqCst)).filter(|signal| *signal != 0)
}

/// How a job ended and what it used, children included.
#[derive(Clone, Copy, Debug)]
pub struct Exit {
    /// The job's exit code, or 128 plus the signal that ended it.
    pub code: i32,
    /// Whether a signal ended it. A job can also catch one and exit with the same code.
    pub by_signal: bool,
    pub cpu_seconds: f64,
    pub peak_rss_mb: f64,
}

/// Waits until the child `pid` ends. Stop signals are no longer forwarded once it has: its pid can be reused.
pub fn wait_for_exit(pid: Pid) -> io::Result<Exit> {
    let raw = pid as libc::pid_t;
    // SAFETY: both calls fill the zeroed buffers they are given, for a child of this process.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        // WNOWAIT leaves the child unreaped, so its pid stays its own until the forwarding has stopped.
        while libc::waitid(libc::P_PID, raw as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) == -1 {
            if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return Err(io::Error::last_os_error());
            }
        }
        let _ = CHILD.compare_exchange(raw, 0, Ordering::SeqCst, Ordering::SeqCst);
        let mut status = 0;
        let mut usage: libc::rusage = std::mem::zeroed();
        while libc::wait4(raw, &mut status, 0, &mut usage) == -1 {
            if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return Err(io::Error::last_os_error());
            }
        }
        let code = if libc::WIFSIGNALED(status) { 128 + libc::WTERMSIG(status) } else { libc::WEXITSTATUS(status) };
        let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
        Ok(Exit {
            code,
            by_signal: libc::WIFSIGNALED(status),
            cpu_seconds: seconds(usage.ru_utime) + seconds(usage.ru_stime),
            peak_rss_mb: usage.ru_maxrss as f64 / os::MAXRSS_UNITS_PER_MB,
        })
    }
}
