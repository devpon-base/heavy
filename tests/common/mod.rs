//! Starts the built `heavy` in a directory of its own, watches what its jobs do, and leaves no process behind.

// Each test file links this module and uses its own part of it.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const HEAVY: &str = env!("CARGO_BIN_EXE_heavy");

/// The script of a job that runs until its test releases it.
pub const HOLD: &str = "echo running; cat";

/// One extra slot, and no start held back: the load of the machine that runs the tests must not delay a job.
pub const CONFIG: &str = "extra = 1\noverload = { hold_seconds = 0 }\n";

/// Only a job that hangs gets here: the machine that runs the tests can be very busy.
const DEADLINE: Duration = Duration::from_secs(60);
const LOOK_AGAIN: Duration = Duration::from_millis(30);
/// A waiter that is not next in turn looks once a second, so a wrong start shows within this time.
const TWO_LOOKS: Duration = Duration::from_millis(2200);

// It gives up after a while, because nothing else ends it when the test process itself was killed.
const WAIT_FOR: &str = r#"#!/bin/sh
tries=0
until [ -e "$ROOT/$1" ]; do
    tries=$((tries + 1))
    [ "$tries" -le 1200 ] || exit 1
    sleep 0.05
done
"#;

pub fn since_epoch() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
}

/// A script that adds `word` to the trace.
pub fn says(word: &str) -> String {
    format!(r#"echo {word} >> "$TRACE""#)
}

#[track_caller]
pub fn wait_until(what: &str, mut is_so: impl FnMut() -> bool) {
    let began = Instant::now();
    while !is_so() {
        assert!(began.elapsed() < DEADLINE, "waited {DEADLINE:?} for {what}");
        thread::sleep(LOOK_AGAIN);
    }
}

/// The result of a read that can block for good, or a failed test at the deadline.
#[track_caller]
pub fn within_deadline<T: Send + 'static>(what: &str, read: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, result) = mpsc::channel();
    thread::spawn(move || sender.send(read()));
    match result.recv_timeout(DEADLINE) {
        Ok(value) => value,
        Err(_) => panic!("waited {DEADLINE:?} for {what}"),
    }
}

/// One `HEAVY_DIR` with its settings. Its jobs run in `root`, see it as `$ROOT`, and write to `$TRACE`.
pub struct Limiter {
    pub root: PathBuf,
    settings: Vec<(&'static str, String)>,
    launches: AtomicU32,
}

impl Limiter {
    /// A machine with `slots` base slots and no headroom for the extra one.
    pub fn new(slots: u16) -> Self {
        static CREATED: AtomicU32 = AtomicU32::new(0);
        let number = CREATED.fetch_add(1, Ordering::Relaxed);
        let name = format!("heavy-test-{}-{number}-{}", std::process::id(), since_epoch().as_nanos());
        // The real path, because a sandbox rule does not follow links.
        let root = fs::canonicalize(std::env::temp_dir()).unwrap().join(name);
        let settings = vec![
            ("HEAVY_SLOTS", slots.to_string()),
            ("HEAVY_MAX_LOAD", "0".to_owned()),
            ("HEAVY_MIN_FREE", "0".to_owned()),
        ];
        let limiter = Self { root, settings, launches: AtomicU32::new(0) };
        for directory in [limiter.root.clone(), limiter.directory(), limiter.root.join("bin")] {
            fs::create_dir(directory).unwrap();
        }
        limiter.tool("wait-for", WAIT_FOR);
        limiter.configured(CONFIG)
    }

    /// The machine has room for the extra slot, whatever its load is.
    pub fn with_headroom(self) -> Self {
        self.set("HEAVY_MAX_LOAD", "1e9")
    }

    pub fn short_limit(self, seconds: &str) -> Self {
        self.set("HEAVY_SHORT_SECONDS", seconds)
    }

    pub fn set(self, name: &'static str, value: &str) -> Self {
        let mut limiter = self.unset(name);
        limiter.settings.push((name, value.to_owned()));
        limiter
    }

    /// Leaves the value to `config.toml`, which a variable of the env outranks.
    pub fn unset(mut self, name: &'static str) -> Self {
        self.settings.retain(|(set, _)| *set != name);
        self
    }

    /// Replaces the whole `config.toml`.
    pub fn configured(self, config: &str) -> Self {
        fs::write(self.directory().join("config.toml"), config).unwrap();
        self
    }

    /// The `HEAVY_DIR`.
    pub fn directory(&self) -> PathBuf {
        self.root.join("heavy")
    }

    /// Puts an executable script on the path of every job.
    pub fn tool(&self, name: &str, script: &str) {
        let path = self.root.join("bin").join(name);
        // Written by a child: a process that another test forks now would keep the file open, and Linux runs no such file.
        let write =
            [OsStr::new("sh"), OsStr::new("-c"), OsStr::new(r#"cat > "$0" && chmod +x "$0""#), path.as_os_str()];
        self.command(&write).with_input(script).expect_exit(0);
    }

    pub fn command(&self, words: &[impl AsRef<OsStr>]) -> Launch {
        let number = self.launches.fetch_add(1, Ordering::Relaxed);
        let output = |stream: &str| self.root.join(format!("{number}.{stream}"));
        let (stdout, stderr) = (output("stdout"), output("stderr"));
        let outer_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
        let built = Path::new(HEAVY).parent().unwrap().display();
        let mut command = Command::new(&words[0]);
        command
            .args(&words[1..])
            // The test run can itself be a job of a limiter, and its env must not reach these jobs.
            .env_clear()
            .env("PATH", format!("{}:{built}:{outer_path}", self.root.join("bin").display()))
            .env("HOME", &self.root)
            // Without it the `sh` of macOS asks for the user's shell, and aborts where a sandbox hides processes.
            .env("SHELL", "/bin/sh")
            .env("ROOT", &self.root)
            .env("TRACE", self.root.join("trace"))
            .env("HEAVY_DIR", self.directory())
            .envs(self.settings.iter().map(|(name, value)| (name, value)))
            .current_dir(&self.root)
            .process_group(0)
            .stdout(File::create(&stdout).unwrap())
            .stderr(File::create(&stderr).unwrap());
        Launch { command, input: Input::Nothing, root: self.root.clone(), stdout, stderr }
    }

    pub fn heavy(&self, words: &[&str]) -> Launch {
        self.command(&[&[HEAVY], words].concat())
    }

    /// A normal job that runs `script`.
    pub fn sh(&self, script: &str) -> Launch {
        self.heavy(&["sh", "-c", script])
    }

    /// A short job that runs `script`.
    pub fn short(&self, script: &str) -> Launch {
        self.heavy(&["--short", "sh", "-c", script])
    }

    /// `heavy` inside a sandbox that allows everything but what `rules` deny.
    #[cfg(target_os = "macos")]
    pub fn sandboxed(&self, rules: &str, words: &[&str]) -> Launch {
        self.command(&[&["sandbox-exec", "-p", &sandbox_profile(rules), HEAVY], words].concat())
    }

    /// Takes a normal slot until the job is released.
    pub fn hold(&self) -> Job {
        self.sh(HOLD).hold()
    }

    /// Starts a job and waits until it is one more in the line of `normal`, `short` or a resource.
    #[track_caller]
    pub fn queue(&self, line: &str, launch: Launch) -> Job {
        let before = self.tickets(line).len();
        let job = launch.start();
        self.wait_for_waiting(line, before + 1);
        job
    }

    /// The tickets in a line, oldest first. `--status` would not do: it deletes the ticket of a killed job itself.
    pub fn tickets(&self, line: &str) -> Vec<String> {
        let queue = if line == "normal" { "queue".to_owned() } else { format!("queue-{line}") };
        let entries = fs::read_dir(self.directory().join(queue)).into_iter().flatten();
        let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        let mut tickets: Vec<String> = names.filter(|name| !name.starts_with('.')).collect();
        tickets.sort();
        tickets
    }

    #[track_caller]
    pub fn wait_for_waiting(&self, line: &str, count: usize) {
        wait_until(&format!("{count} jobs in the line of {line}"), || self.tickets(line).len() == count);
    }

    #[track_caller]
    pub fn status(&self) -> String {
        self.heavy(&["--status"]).expect_exit(0).stdout()
    }

    /// Makes the file that a `wait-for` in a script waits for.
    pub fn touch(&self, name: &str) {
        File::create(self.root.join(name)).unwrap();
    }

    #[track_caller]
    pub fn wait_for_file(&self, name: &str) {
        wait_until(name, || self.root.join(name).exists());
    }

    /// The words the jobs wrote, in order.
    pub fn trace(&self) -> Vec<String> {
        let trace = fs::read_to_string(self.root.join("trace")).unwrap_or_default();
        trace.split_whitespace().map(str::to_owned).collect()
    }

    #[track_caller]
    pub fn wait_for_trace(&self, expected: &[&str]) {
        wait_until(&format!("the trace {expected:?}"), || self.trace().len() >= expected.len());
        assert_eq!(self.trace(), expected);
    }

    /// Checks that no other job starts while every waiter looks twice.
    #[track_caller]
    pub fn assert_trace_stays(&self, expected: &[&str]) {
        let began = Instant::now();
        while began.elapsed() < TWO_LOOKS {
            assert_eq!(self.trace(), expected);
            thread::sleep(LOOK_AGAIN);
        }
    }

    /// The values of `keys` in each line of the job log, oldest first.
    #[track_caller]
    pub fn log<const N: usize>(&self, keys: [&str; N]) -> Vec<[String; N]> {
        let log = fs::read_to_string(self.directory().join("log.jsonl")).unwrap_or_default();
        log.lines().map(|row| keys.map(|key| value_in(row, key).to_owned())).collect()
    }

    pub fn log_line(&self, line: &str) {
        let mut log = File::options().append(true).create(true).open(self.directory().join("log.jsonl")).unwrap();
        writeln!(log, "{line}").unwrap();
    }

    /// Logs a job that ran for `ran` seconds in `directory` and ended `ended_ago` seconds ago, as the first version did.
    pub fn log_job(&self, lane: &str, directory: &str, ran: f64, ended_ago: f64) {
        let at = since_epoch().as_secs_f64() - ended_ago;
        self.log_line(&format!(
            r#"{{"at": {at}, "lane": "{lane}", "job": "x", "dir": "{directory}", "waited": 0, "ran": {ran}, "exit": 0, "cut": false, "slot": 0, "beside": 0}}"#
        ));
    }

    /// A file of the `HEAVY_DIR` that this process keeps locked until the result is dropped.
    pub fn lock_file(&self, name: &str, text: &str) -> File {
        // Locked before it has its name: a waiter deletes a ticket it finds unlocked.
        let draft = self.root.join("draft");
        let mut file = File::create(&draft).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        // SAFETY: the descriptor is open for as long as `file` lives.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        fs::rename(draft, self.directory().join(name)).unwrap();
        file
    }
}

impl Drop for Limiter {
    fn drop(&mut self) {
        // A test may have closed the directory to its own user.
        let _ = fs::set_permissions(self.directory(), Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[cfg(target_os = "macos")]
pub fn sandbox_profile(rules: &str) -> String {
    format!("(version 1)(allow default){rules}")
}

/// The value of `key` in a line of the log, which is one flat object, without its quotes.
#[track_caller]
fn value_in<'a>(row: &'a str, key: &str) -> &'a str {
    let Some((_, rest)) = row.split_once(&format!("\"{key}\":")) else { panic!("no {key} in {row}") };
    rest[..rest.find([',', '}']).unwrap()].trim_matches('"')
}

enum Input {
    Nothing,
    Text(String),
    UntilReleased,
}

/// A command that is ready to start in its own process group.
pub struct Launch {
    command: Command,
    input: Input,
    root: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Launch {
    pub fn arg(mut self, word: impl AsRef<OsStr>) -> Self {
        self.command.arg(word);
        self
    }

    pub fn env(mut self, name: &str, value: impl AsRef<OsStr>) -> Self {
        self.command.env(name, value);
        self
    }

    /// Runs in `$ROOT/<name>`, which is made when it is not there.
    pub fn in_directory(mut self, name: &str) -> Self {
        let directory = self.root.join(name);
        fs::create_dir_all(&directory).unwrap();
        self.command.current_dir(directory);
        self
    }

    /// Gives the command a pipe that holds `text` and then ends.
    pub fn with_input(mut self, text: &str) -> Self {
        self.input = Input::Text(text.to_owned());
        self
    }

    /// Keeps the command's stdin open until the job is released, or the test process is gone.
    pub fn until_released(mut self) -> Self {
        self.input = Input::UntilReleased;
        self
    }

    pub fn with_stderr(mut self, stderr: impl Into<Stdio>) -> Self {
        self.command.stderr(stderr);
        self
    }

    /// Lets `wait_until_none_is_left` see every process that the job starts.
    pub fn with_piped_stdout(mut self) -> Self {
        self.command.stdout(Stdio::piped());
        self
    }

    /// Makes one system call in the new process before the command starts. It says whether the call worked.
    pub fn after(mut self, call: fn() -> bool) -> Self {
        // SAFETY: the callers pass a plain system call, which a child may make before its exec.
        unsafe { self.command.pre_exec(move || if call() { Ok(()) } else { Err(io::Error::last_os_error()) }) };
        self
    }

    pub fn start(mut self) -> Job {
        self.command.stdin(if matches!(self.input, Input::Nothing) { Stdio::null() } else { Stdio::piped() });
        let child = self.command.spawn().unwrap();
        let mut job = Job { child, stdout: self.stdout, stderr: self.stderr };
        if let Input::Text(text) = self.input {
            job.child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        }
        job
    }

    /// Starts a job whose script begins with `HOLD`, and waits until it runs.
    #[track_caller]
    pub fn hold(self) -> Job {
        let job = self.until_released().start();
        wait_until("a job to take its slot", || job.stdout().contains("running"));
        job
    }

    /// Runs the command to its end, which must be `code`.
    #[track_caller]
    pub fn expect_exit(self, code: i32) -> Job {
        let job = self.start();
        job.expect_exit(code);
        job
    }
}

/// A started command. Dropping it ends its whole process group, so a failed test leaves nothing running.
pub struct Job {
    child: Child,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Job {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Ends the stdin of a job that reads it to know how long to run.
    pub fn release(&mut self) {
        self.child.stdin = None;
    }

    /// Sends `signal` to the first process of the group alone.
    pub fn signal(&self, signal: i32) {
        // SAFETY: `kill` takes plain numbers, and the unreaped child keeps its pid.
        assert_eq!(unsafe { libc::kill(self.pid() as i32, signal) }, 0);
    }

    pub fn kill_group(&self) {
        // SAFETY: as in `signal`. The group has the pid of its first process.
        assert_eq!(unsafe { libc::killpg(self.pid() as i32, libc::SIGKILL) }, 0);
    }

    /// The exit code once the command ended, or 128 plus the signal that ended it.
    fn end(&self) -> Option<i32> {
        self.end_as_seen().map(|(code, status)| if code == libc::CLD_EXITED { status } else { 128 + status })
    }

    /// How the command ended, as the system tells its parent: the kind of end, then the exit code or the signal.
    fn end_as_seen(&self) -> Option<(i32, i32)> {
        // WNOWAIT leaves the child unreaped, so no other process group can get its number before the drop.
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // SAFETY: `waitid` fills the zeroed buffer it is given, for a child of this process.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            assert_eq!(libc::waitid(libc::P_PID, self.pid(), &mut info, flags), 0, "{}", io::Error::last_os_error());
            (info.si_pid() != 0).then(|| (info.si_code, info.si_status()))
        }
    }

    /// The signal that ended the command, or `None` when it exited.
    pub fn ended_by(&self) -> Option<i32> {
        wait_until("a command to end", || !self.is_running());
        self.end_as_seen().filter(|(code, _)| *code != libc::CLD_EXITED).map(|(_, signal)| signal)
    }

    pub fn is_running(&self) -> bool {
        self.end().is_none()
    }

    /// Waits for the end of the command, and gives its exit code or 128 plus the signal that ended it.
    #[track_caller]
    pub fn exit_code(&self) -> i32 {
        wait_until("a command to end", || !self.is_running());
        self.end().unwrap()
    }

    #[track_caller]
    pub fn expect_exit(&self, code: i32) {
        assert_eq!(self.exit_code(), code, "{}", self.stderr());
    }

    pub fn stdout_bytes(&self) -> Vec<u8> {
        fs::read(&self.stdout).unwrap()
    }

    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout_bytes()).into_owned()
    }

    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.stderr).unwrap()).into_owned()
    }

    pub fn take_stderr(&mut self) -> ChildStderr {
        self.child.stderr.take().unwrap()
    }

    /// Waits until every process that got the job's piped stdout ended, whoever its parent is by then.
    #[track_caller]
    pub fn wait_until_none_is_left(&mut self) {
        let mut stdout = self.child.stdout.take().unwrap();
        within_deadline("what the job started to end", move || io::copy(&mut stdout, &mut io::sink()).unwrap());
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: `killpg` takes plain numbers. It fails when nothing is left, which is as good.
        unsafe { libc::killpg(self.pid() as i32, libc::SIGKILL) };
        let _ = self.child.wait();
    }
}
