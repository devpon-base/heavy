//! What the kernel says about processes, locks, signals and the machine. The only module with `unsafe`.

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

pub use os::{all_pids, free_memory_percent, process};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Process {
    pub parent: Pid,
    pub group: Pid,
    /// Stopped, as after Ctrl+Z.
    pub is_suspended: bool,
}

pub const STOP_SIGNALS: [i32; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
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

/// Whether Ctrl+C in the terminal reaches this process, and with it the job, which is in the same group.
fn is_in_the_foreground() -> bool {
    // SAFETY: both calls take plain numbers and may run in a signal handler.
    (0..3).any(|fd| unsafe { libc::tcgetpgrp(fd) == libc::getpgrp() })
}

extern "C" fn forward(signal: libc::c_int) {
    let _ = FIRST_STOP.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
    // Many tools take a second interrupt as an order to stop without cleaning up.
    if signal == libc::SIGINT && is_in_the_foreground() {
        return;
    }
    let child = CHILD.load(Ordering::SeqCst);
    if child > 0 {
        // SAFETY: `kill` is safe to call from a signal handler.
        unsafe { libc::kill(child, signal) };
    }
}

fn handle_stop_signals(handler: libc::sighandler_t) {
    for signal in STOP_SIGNALS {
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
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// From now on SIGINT, SIGTERM and SIGHUP do not end `heavy`: they go to the job, once it is named.
pub fn forward_stop_signals() {
    FIRST_STOP.store(0, Ordering::SeqCst);
    CHILD.store(0, Ordering::SeqCst);
    handle_stop_signals(forward as extern "C" fn(libc::c_int) as libc::sighandler_t);
}

/// Names the job that gets the stop signals, and sends it the one that came before it had a name.
pub fn forward_to(child: Pid) {
    CHILD.store(child as i32, Ordering::SeqCst);
    let early = FIRST_STOP.load(Ordering::SeqCst);
    if early != 0 {
        let _ = send_signal(child, early);
    }
}

/// Lets a stop signal end `heavy` again, and gives the first one that came while the job ran.
pub fn stop_forwarding() -> Option<i32> {
    handle_stop_signals(libc::SIG_DFL);
    // Read last: a stop can arrive up to here.
    Some(FIRST_STOP.load(Ordering::SeqCst)).filter(|signal| *signal != 0)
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
            cpu_seconds: seconds(usage.ru_utime) + seconds(usage.ru_stime),
            peak_rss_mb: usage.ru_maxrss as f64 / os::MAXRSS_UNITS_PER_MB,
        })
    }
}
