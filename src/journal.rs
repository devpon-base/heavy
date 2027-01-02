//! The job log: one JSON line per run, appended once and never rewritten.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::model::{Forecast, GroupKey, HolderText, ResourceName, SlotIndex};
use crate::policy::usage::{Span, WINDOW_SECONDS};
use crate::sys;

/// What usage reads first: over an hour of log at about 1,500 jobs an hour. A busier hour takes more.
const USAGE_LOG_BYTES: u64 = 1 << 19;
/// How far back any look goes: about ten days of a busy machine.
pub const HISTORY_LOG_BYTES: u64 = 16 << 20;
/// Ten runs hold the largest one often enough: one run in twelve goes over a forecast of 1.25 times that.
const RUNS_TO_FORECAST_BY: usize = 10;
pub const FORECAST_FACTOR: f64 = 1.25;
const LEAST_FORECAST_MIB: f64 = 128.0;
const LEAST_FORECAST_CENTICORES: f64 = 25.0;
const NAME_BYTES: usize = 32;
pub const VERSION: u64 = 1;

/// One finished run. It names the program only: arguments can hold a password.
#[derive(Clone, Debug, Default)]
pub struct Row<'a> {
    pub lane: &'a str,
    /// The base name of the first word, which can be a wrapper such as `timeout`.
    pub job: &'a str,
    pub program: &'a str,
    pub key: &'a str,
    /// Empty when the working directory cannot be read.
    pub group: &'a str,
    pub directory: &'a str,
    pub started: f64,
    pub waited: f64,
    pub ran: f64,
    pub exit: i32,
    pub cut: bool,
    pub slot: u16,
    /// How many other slots were busy when it started.
    pub beside: usize,
    pub load: (Option<f64>, Option<f64>),
    pub free_percent: (Option<f64>, Option<f64>),
    pub resources: Vec<&'a str>,
    pub cpu_seconds: f64,
    /// The largest single process, as the kernel counts it.
    pub peak_rss_mb: f64,
    /// The most memory all processes of the job were seen to use together.
    pub peak_tree_mb: f64,
    /// The age in seconds at which the job last used nearly that much.
    pub grew_for: f64,
    pub held_seconds: f64,
    pub turn: &'a str,
    /// For a job in an extra slot: how many extra jobs ran when it started, itself included.
    pub rank: Option<usize>,
    /// The idle share of the cores and the bytes swapped in per second at the look that let it start.
    pub idle_share: Option<f64>,
    pub swap_in_bytes: Option<f64>,
}

fn tenths(number: f64) -> f64 {
    (number * 10.0).round() / 10.0
}

fn cut_name(name: &str) -> &str {
    let mut end = name.len().min(NAME_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

impl Row<'_> {
    /// The line for the log, ended at `now`. Keys are only ever added, because older versions read the same log.
    pub fn encode(&self, now: f64) -> String {
        let mut row = Map::new();
        let mut put = |key: &str, value: Value| row.insert(key.to_owned(), value);
        put("at", json!(now.round() as i64));
        put("lane", json!(self.lane));
        put("job", json!(cut_name(self.job)));
        put("key", json!(self.key));
        put("dir", json!(self.directory));
        put("waited", json!(tenths(self.waited)));
        put("ran", json!(tenths(self.ran)));
        put("exit", json!(self.exit));
        put("cut", json!(self.cut));
        put("slot", json!(self.slot));
        put("beside", json!(self.beside));
        put("st", json!((self.started * 1000.0).round() / 1000.0));
        put("l0", json!(self.load.0.map(tenths)));
        put("l1", json!(self.load.1.map(tenths)));
        put("f0", json!(self.free_percent.0.map(tenths)));
        put("f1", json!(self.free_percent.1.map(tenths)));
        put("prog", json!(cut_name(self.program)));
        put("cpu", json!(tenths(self.cpu_seconds)));
        put("rss", json!(self.peak_rss_mb.round() as i64));
        put("group", json!(self.group));
        put("peak", json!(self.peak_tree_mb.round() as i64));
        put("grew", json!(tenths(self.grew_for)));
        put("turn", json!(self.turn));
        put("v", json!(VERSION));
        if !self.resources.is_empty() {
            put("res", json!(self.resources));
        }
        if self.held_seconds > 0.0 {
            put("hold", json!(tenths(self.held_seconds)));
        }
        if let Some(rank) = self.rank {
            put("rank", json!(rank));
        }
        if let Some(idle_share) = self.idle_share {
            put("idle", json!((idle_share * 100.0).round() / 100.0));
        }
        if let Some(swap_in_bytes) = self.swap_in_bytes {
            put("swapin", json!(swap_in_bytes.round() as i64));
        }
        Value::Object(row).to_string()
    }
}

/// The line for a job whose `heavy` was killed before it could log: the next holder of the slot found its text.
pub fn lost_row(left: &HolderText, slot: SlotIndex, now: f64) -> String {
    json!({
        "at": now.round() as i64,
        "lane": "lost",
        "job": cut_name(left.program().unwrap_or("")),
        "dir": left.directory().unwrap_or(""),
        "slot": slot.0,
        "pid": left.pid,
        "st": left.start.map(|start| (start.0 as f64 / 1e6).round() / 1000.0),
        "v": VERSION,
    })
    .to_string()
}

/// Appends one line with one write, so lines of jobs that end together do not mix. A log that cannot be
/// written must not lose the job's exit code, so the error is the caller's to report or drop.
pub fn append(path: &Path, line: &str) -> io::Result<()> {
    let mut log = sys::open_own(OpenOptions::new().append(true), path)?;
    log.write_all(format!("{line}\n").as_bytes())
}

fn tail(path: &Path, bytes: u64) -> io::Result<Vec<u8>> {
    let mut log = File::open(path)?;
    let size = log.metadata()?.len();
    log.seek(SeekFrom::Start(size.saturating_sub(bytes)))?;
    let mut text = Vec::new();
    log.read_to_end(&mut text)?;
    Ok(text)
}

/// The tail of the log that holds every job that ended at `since` or later.
fn tail_since(path: &Path, since: f64) -> io::Result<Vec<u8>> {
    let mut bytes = USAGE_LOG_BYTES;
    loop {
        let text = tail(path, bytes)?;
        let is_all = (text.len() as u64) < bytes;
        // The first line can be half a line.
        let oldest = text.split(|byte| *byte == b'\n').skip(1).find_map(ended_at);
        if is_all || bytes >= HISTORY_LOG_BYTES || oldest.is_some_and(|at| at < since) {
            return Ok(text);
        }
        bytes *= 4;
    }
}

fn ended_at(line: &[u8]) -> Option<f64> {
    serde_json::from_slice::<Value>(line).ok()?.get("at")?.as_f64()
}

/// The spans of finished normal jobs in the last hour of the log, read again only when the log has grown.
pub struct UsageLog {
    path: PathBuf,
    read_at: Option<(u64, u64)>,
    spans: Vec<Span>,
}

impl UsageLog {
    pub fn new(path: PathBuf) -> Self {
        Self { path, read_at: None, spans: Vec::new() }
    }

    /// A log that is missing or denied gives no spans: the waiter then goes by what it can see.
    pub fn spans(&mut self, now: f64) -> &[Span] {
        let identity = identity(&self.path);
        if identity.is_none() || identity != self.read_at {
            let text = tail_since(&self.path, now - WINDOW_SECONDS).unwrap_or_default();
            // The first line can be half a line, which then does not parse.
            self.spans = text.split(|byte| *byte == b'\n').filter_map(Span::from_log_line).collect();
            self.read_at = identity;
        }
        &self.spans
    }
}

/// Changes whenever a job is logged or the log is replaced.
fn identity(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|log| (log.ino(), log.len()))
}

/// How one logged run of a command went.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PastRun {
    pub exit: i64,
    pub cut: bool,
    pub ran: f64,
}

/// The newest `count` runs of the command `key`, newest first. A row that is not complete is no run.
pub fn past_runs(path: &Path, key: &str, count: usize) -> Vec<PastRun> {
    let run = |row: &Value| {
        Some(PastRun { exit: row["exit"].as_i64()?, cut: row["cut"].as_bool()?, ran: row["ran"].as_f64()? })
    };
    newest_rows(path, "key", key, count, HISTORY_LOG_BYTES, run)
}

/// Forecasts for groups that had no run yet, read again whenever a job ended.
pub struct ForecastLog {
    path: PathBuf,
    read_at: Option<(u64, u64)>,
    known: HashMap<GroupKey, Option<Forecast>>,
}

impl ForecastLog {
    pub fn new(path: PathBuf) -> Self {
        Self { path, read_at: None, known: HashMap::new() }
    }

    pub fn of(&mut self, groups: impl Iterator<Item = GroupKey>) -> HashMap<GroupKey, Forecast> {
        let identity = identity(&self.path);
        if identity != self.read_at {
            self.known.retain(|_, forecast| forecast.is_some());
            self.read_at = identity;
        }
        let known = |group| {
            // Whoever came with such a job searched the whole log, so only the end can hold something new.
            let read = || Some(forecast(&self.path, group, USAGE_LOG_BYTES)?.0);
            let forecast = self.known.entry(group).or_insert_with(read);
            Some((group, (*forecast)?))
        };
        groups.filter_map(known).collect()
    }
}

/// What the next run of the group is expected to take, from its last ten, and the age by which each of them was
/// done with much memory. `None` until one of them ended well.
pub fn forecast(path: &Path, group: GroupKey, most_bytes: u64) -> Option<(Forecast, Duration)> {
    let runs = newest_rows(path, "group", &group.to_string(), RUNS_TO_FORECAST_BY, most_bytes, |row| {
        let (peak, ran) = (row["peak"].as_f64()?, row["ran"].as_f64()?);
        let ended_well = row["exit"].as_i64()? == 0 && !row["cut"].as_bool()?;
        let cores = (ran > 0.0).then(|| row["cpu"].as_f64().unwrap_or(0.0) / ran);
        Some((peak, cores, ended_well, row["grew"].as_f64().unwrap_or(ran)))
    });
    if !runs.iter().any(|(_, _, ended_well, _)| *ended_well) {
        return None;
    }
    let peak = runs.iter().map(|(peak, ..)| *peak).fold(0.0, f64::max);
    let mut cores: Vec<f64> = runs.iter().filter_map(|(_, cores, ..)| *cores).collect();
    cores.sort_by(f64::total_cmp);
    let cores = if cores.is_empty() { 1.0 } else { median(&cores) };
    let grew_for = runs.iter().map(|(.., grew_for)| *grew_for).fold(0.0, f64::max);
    let forecast = Forecast {
        memory_mib: (peak * FORECAST_FACTOR).ceil().max(LEAST_FORECAST_MIB) as u32,
        centicores: (cores * 100.0).ceil().max(LEAST_FORECAST_CENTICORES) as u32,
    };
    Some((forecast, Duration::try_from_secs_f64(grew_for).unwrap_or(Duration::MAX)))
}

/// The newest `count` complete rows whose `field` is `value`, newest first, as far as `read` accepts them.
fn newest_rows<T>(
    path: &Path,
    field: &str,
    value: &str,
    count: usize,
    most_bytes: u64,
    read: impl Fn(&Value) -> Option<T>,
) -> Vec<T> {
    if value.is_empty() {
        return Vec::new();
    }
    let mut bytes = USAGE_LOG_BYTES;
    loop {
        let text = tail(path, bytes).unwrap_or_default();
        let is_all = (text.len() as u64) < bytes || bytes >= most_bytes;
        let found = newest_rows_in(&String::from_utf8_lossy(&text), field, value, count, &read);
        // The newest rows are near the end of the log, so most looks stop here.
        if is_all || found.len() >= count {
            return found;
        }
        bytes = (bytes * 8).min(most_bytes);
    }
}

fn newest_rows_in<T>(
    text: &str,
    field: &str,
    value: &str,
    count: usize,
    read: &impl Fn(&Value) -> Option<T>,
) -> Vec<T> {
    let mut end = text.len();
    let lines = std::iter::from_fn(|| {
        let at = text[..end].rfind(value)?;
        let start = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
        let stop = text[at..].find('\n').map_or(text.len(), |newline| at + newline);
        end = start;
        Some(&text[start..stop])
    });
    let row = |line: &str| serde_json::from_str::<Value>(line).ok().filter(|row| row[field] == value);
    lines.filter_map(row).filter_map(|row| read(&row)).take(count).collect()
}

fn median(sorted: &[f64]) -> f64 {
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 1 { sorted[middle] } else { (sorted[middle - 1] + sorted[middle]) / 2.0 }
}

fn of_lane<'a>(rows: &'a [Value], lane: &'a str) -> impl Iterator<Item = &'a Value> {
    rows.iter().filter(move |row| row.get("lane").and_then(Value::as_str) == Some(lane))
}

fn waits_line(name: &str, mut waits: Vec<f64>) -> String {
    waits.sort_by(f64::total_cmp);
    let p90 = waits[(waits.len() * 9).div_ceil(10) - 1];
    format!("{name}: {} jobs, median wait {:.0}s, p90 wait {p90:.0}s", waits.len(), median(&waits))
}

/// What `heavy --report` prints: waits and run times per lane, then waits per resource, holds and lost jobs.
pub fn report(log: &[u8], since: f64) -> String {
    let rows: Vec<Value> = log
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|row| row.get("at").and_then(Value::as_f64).is_some_and(|at| at >= since))
        .collect();
    if rows.is_empty() {
        return "no jobs logged\n".to_owned();
    }
    let number = |row: &Value, key: &str| row.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let mut out = String::new();
    for lane in ["short", "normal"] {
        let jobs: Vec<&Value> = of_lane(&rows, lane).collect();
        if jobs.is_empty() {
            continue;
        }
        let mut runs: Vec<f64> = jobs.iter().map(|row| number(row, "ran")).collect();
        runs.sort_by(f64::total_cmp);
        let over = jobs.iter().filter(|row| row.get("cut").and_then(Value::as_bool) == Some(true)).count();
        let waits = waits_line(lane, jobs.iter().map(|row| number(row, "waited")).collect());
        out.push_str(&format!("{waits}, median run {:.0}s, {over} over the limit\n", median(&runs)));
    }
    let mut resources: Vec<ResourceName> = rows
        .iter()
        .filter_map(|row| row.get("res")?.as_array())
        .flatten()
        .filter_map(|name| ResourceName::parse(name.as_str()?).ok())
        .collect();
    resources.sort();
    resources.dedup();
    for name in resources {
        let needs = |row: &&Value| {
            row.get("res").and_then(Value::as_array).is_some_and(|all| all.iter().any(|one| one == name.as_str()))
        };
        let waits = rows.iter().filter(needs).map(|row| number(row, "waited")).collect();
        out.push_str(&format!("{}\n", waits_line(&format!("resource {name}"), waits)));
    }
    let holds: Vec<f64> = rows.iter().map(|row| number(row, "hold")).filter(|seconds| *seconds > 0.0).collect();
    if !holds.is_empty() {
        out.push_str(&format!("overload: {} starts held for {:.0}s in all\n", holds.len(), holds.iter().sum::<f64>()));
    }
    let lost = of_lane(&rows, "lost").count();
    if lost > 0 {
        out.push_str(&format!("lost: {lost} jobs whose heavy was killed before it could log them\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Row<'static> {
        Row {
            lane: "normal",
            job: "timeout",
            program: "go",
            key: "cc44126a",
            directory: "app",
            started: 1_700_000_000.123,
            waited: 12.34,
            ran: 56.78,
            slot: 2,
            beside: 3,
            load: (Some(3.06), None),
            free_percent: (Some(41.26), Some(40.0)),
            cpu_seconds: 80.55,
            peak_rss_mb: 512.4,
            turn: "least-used",
            ..Row::default()
        }
    }

    #[test]
    fn a_row_keeps_the_keys_and_types_every_version_reads() {
        let line = row().encode(1_700_000_056.9);
        let read: Value = serde_json::from_str(&line).unwrap();
        for (key, expected) in [
            ("at", json!(1_700_000_057i64)),
            ("lane", json!("normal")),
            ("job", json!("timeout")),
            ("key", json!("cc44126a")),
            ("dir", json!("app")),
            ("waited", json!(12.3)),
            ("ran", json!(56.8)),
            ("exit", json!(0)),
            ("cut", json!(false)),
            ("slot", json!(2)),
            ("beside", json!(3)),
            ("prog", json!("go")),
            ("l0", json!(3.1)),
            ("l1", Value::Null),
            ("f1", json!(40.0)),
            ("rss", json!(512)),
            ("v", json!(1)),
        ] {
            assert_eq!(read[key], expected, "{key} in {line}");
        }
        for absent in ["res", "hold", "rank", "idle", "swapin"] {
            assert!(read.get(absent).is_none(), "{absent} in {line}");
        }
        let span = Span::from_log_line(line.as_bytes()).unwrap();
        assert_eq!((span.end, span.slot), (1_700_000_057.0, 2));
    }

    #[test]
    fn a_row_stays_small_with_long_names_and_says_what_it_held() {
        let long = "n".repeat(300);
        let full = Row {
            job: &long,
            program: &long,
            resources: vec!["unity", "ios-simulator"],
            held_seconds: 30.04,
            rank: Some(2),
            idle_share: Some(0.456),
            swap_in_bytes: Some(1234.5),
            ..row()
        };
        let line = full.encode(1_700_000_056.9);
        assert!(line.len() < 440, "{} bytes: {line}", line.len());
        let read: Value = serde_json::from_str(&line).unwrap();
        assert_eq!((&read["rank"], &read["idle"], &read["swapin"]), (&json!(2), &json!(0.46), &json!(1235)));
        let read: Value = serde_json::from_str(&line).unwrap();
        assert_eq!((&read["res"], &read["hold"]), (&json!(["unity", "ios-simulator"]), &json!(30.0)));
    }

    #[test]
    fn a_lost_row_names_the_program_and_no_argument() {
        let left = HolderText::parse(
            b"pid 41 since 10:00:00 in app: /usr/bin/env password=hunter2 go test\n1700000000123456789\n",
        )
        .unwrap();
        let line = lost_row(&left, SlotIndex(1), 1_700_000_100.2);
        assert!(!line.contains("hunter2"), "{line}");
        let read: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            (&read["lane"], &read["job"], &read["dir"], &read["pid"], &read["st"]),
            (&json!("lost"), &json!("env"), &json!("app"), &json!(41), &json!(1_700_000_000.123))
        );
        assert_eq!(Span::from_log_line(line.as_bytes()), None);
    }

    fn log(rows: &[Value]) -> Vec<u8> {
        rows.iter().map(|row| format!("{row}\n")).collect::<String>().into_bytes()
    }

    #[test]
    fn the_report_gives_waits_per_lane_and_skips_what_it_cannot_read() {
        let mut text = log(&[
            json!({"at": 50, "lane": "normal", "waited": 999, "ran": 1, "cut": false}),
            json!({"at": 100, "lane": "normal", "waited": 0.4, "ran": 10, "cut": false}),
            json!({"at": 100, "lane": "normal", "waited": 3, "ran": 21, "cut": false, "res": ["unity"], "hold": 30.2}),
            json!({"at": 100, "lane": "short", "waited": 2.5, "ran": 1, "cut": true}),
            json!({"at": 100, "lane": "lost", "slot": 0}),
        ]);
        text.extend_from_slice(b"half a line\n[]\n");
        assert_eq!(
            report(&text, 100.0),
            "short: 1 jobs, median wait 2s, p90 wait 2s, median run 1s, 1 over the limit\n\
             normal: 2 jobs, median wait 2s, p90 wait 3s, median run 16s, 0 over the limit\n\
             resource unity: 1 jobs, median wait 3s, p90 wait 3s\n\
             overload: 1 starts held for 30s in all\n\
             lost: 1 jobs whose heavy was killed before it could log them\n"
        );
        assert_eq!(report(&text, 101.0), "no jobs logged\n");
    }

    #[test]
    fn a_forecast_is_the_largest_of_the_last_ten_runs_once_one_ended_well() {
        let directory = std::env::temp_dir().join(format!("heavy-forecast-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("log.jsonl");
        let (group, other) = (GroupKey(0xabcd), GroupKey(0xabce));
        let add = |group: GroupKey, peak: f64, cpu_seconds: f64, exit: i32| {
            let group = group.to_string();
            let row = Row { group: &group, peak_tree_mb: peak, cpu_seconds, ran: 10.0, exit, ..Row::default() };
            append(&path, &row.encode(0.0)).unwrap();
        };
        let forecast_now =
            || forecast(&path, group, HISTORY_LOG_BYTES).map(|(next, _)| (next.memory_mib, next.centicores));
        assert_eq!(forecast_now(), None);
        add(group, 800.0, 15.0, 1);
        assert_eq!(forecast_now(), None, "a run that failed can have stopped early");
        add(group, 200.0, 5.0, 0);
        add(other, 4000.0, 90.0, 0);
        assert_eq!(
            forecast_now(),
            Some((1000, 100)),
            "800 MiB and a quarter more, and the median of 0.5 and 1.5 cores"
        );
        (0..10).for_each(|_| add(group, 40.0, 0.1, 0));
        assert_eq!(forecast_now(), Some((128, 25)), "the large one is too long ago, and no job counts as nothing");
        let new = GroupKey(0xabcf);
        let row = |grew_for| Row { group: "0000abd0", peak_tree_mb: 9.0, ran: 90.0, grew_for, ..Row::default() };
        for grew_for in [12.5, 30.0, 4.0] {
            append(&path, &row(grew_for).encode(0.0)).unwrap();
        }
        assert_eq!(forecast(&path, GroupKey(0xabd0), HISTORY_LOG_BYTES).unwrap().1, Duration::from_secs(30));
        let mut log = ForecastLog::new(path.clone());
        assert_eq!(log.of([new].into_iter()).len(), 0);
        add(new, 400.0, 5.0, 0);
        assert_eq!(log.of([new].into_iter())[&new].memory_mib, 500, "a job that waits learns from one that ended");
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn the_past_runs_of_a_command_are_its_newest_complete_rows() {
        let directory = std::env::temp_dir().join(format!("heavy-journal-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("log.jsonl");
        assert_eq!(past_runs(&path, "aaaaaaaa", 5), []);
        for line in [
            r#"{"key": "aaaaaaaa", "exit": 1, "cut": false, "ran": 5}"#,
            r#"{"key": "bbbbbbbb", "exit": 0, "cut": true, "ran": 9, "dir": "aaaaaaaa"}"#,
            r#"{"key": "aaaaaaaa", "exit": 0, "cut": false, "ran": 7.5}"#,
            r#"{"key": "aaaaaaaa", "exit": 0, "cu"#,
        ] {
            append(&path, line).unwrap();
        }
        let (newest, oldest) = (PastRun { exit: 0, cut: false, ran: 7.5 }, PastRun { exit: 1, cut: false, ran: 5.0 });
        assert_eq!(past_runs(&path, "aaaaaaaa", 5), [newest, oldest]);
        assert_eq!(past_runs(&path, "aaaaaaaa", 1), [newest]);
        assert_eq!(past_runs(&path, "bbbbbbbb", 5), [PastRun { exit: 0, cut: true, ran: 9.0 }]);
        assert_eq!(past_runs(&path, "cccccccc", 5), []);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
