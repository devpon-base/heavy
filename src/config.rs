//! Turns the text of `config.toml` and the env into one validated `Config`, without reading either itself.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use regex_lite::Regex;

use crate::model::{Lane, ResourceName, SlotIndex};

pub const FILE_NAME: &str = "config.toml";
pub const DEFAULT_DIRECTORY: &str = ".agents/heavy";

/// Which slots exist. The last base slot is kept for the short lane, and extra slots open while the machine
/// has room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub slots: u16,
    pub extra: u16,
}

impl Layout {
    pub fn normal(self) -> impl Iterator<Item = SlotIndex> {
        (0..(self.slots - 1).max(1)).map(SlotIndex)
    }

    pub fn short(self) -> SlotIndex {
        SlotIndex(self.slots - 1)
    }

    pub fn extra(self) -> impl Iterator<Item = SlotIndex> {
        (self.slots..self.slots + self.extra).map(SlotIndex)
    }

    pub fn all(self) -> impl Iterator<Item = SlotIndex> {
        (0..self.slots + self.extra).map(SlotIndex)
    }

    pub fn of(self, lane: Lane) -> Vec<SlotIndex> {
        match lane {
            Lane::Normal => self.normal().collect(),
            Lane::Short => vec![self.short()],
        }
    }

    /// With a single slot there is none to keep, so both lanes share it and its queue.
    pub fn queue_of(self, lane: Lane) -> Lane {
        if self.slots == 1 { Lane::Normal } else { lane }
    }
}

/// A 1-minute load and a free memory percentage that a rule compares the machine to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thresholds {
    pub max_load: f64,
    pub min_free_percent: f64,
}

/// The room the machine must have for one more extra job to start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rank {
    /// The 1-minute load must be under this.
    pub max_load: f64,
    pub min_free_percent: f64,
    /// The share of all cores that must be idle. Zero asks for none, so it needs no reading.
    pub min_idle_share: f64,
    /// Bytes read back from swap per second must be under this. Infinity asks for nothing.
    pub max_swap_in_bytes: f64,
}

/// What a job that just started is counted as using before it uses it: the amounts fall in a straight line
/// from full at its start to zero after `seconds`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ramp {
    pub seconds: f64,
    pub idle_share: f64,
    pub free_percent: f64,
}

/// What `policy::decide` needs of the configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub layout: Layout,
    /// One entry per extra slot, or none when they open by room. The rank of a start is one more than the extras in use, whatever their
    /// index, so the entries can ask for more room as more extras run.
    pub ranks: Vec<Rank>,
    /// Whether an extra slot opens by what the jobs need and the machine has left, and not by `ranks`: so it is until the
    /// user sets a limit of a rank, the settle time or the ramp.
    pub by_room: bool,
    /// The least time between a start at rank 2 or higher and the last start of any extra: the readings
    /// need that long to show what the last start costs.
    pub settle_seconds: f64,
    pub ramp: Ramp,
    /// New starts are held while the load is at or over `max_load` or free memory is under `min_free_percent`.
    pub overload: Thresholds,
    /// How long a free slot stays closed on an overloaded machine. Zero, the default, turns the hold off.
    pub hold_seconds: f64,
    /// The hold applies only while at least this many slots are busy.
    pub hold_floor: u16,
}

impl Policy {
    /// Whether a rule has a limit on a rate, which a waiter measures between two of its looks.
    pub fn asks_for_rates(&self) -> bool {
        self.by_room || self.ranks.iter().any(|rank| rank.min_idle_share > 0.0 || rank.max_swap_in_bytes.is_finite())
    }
}

/// A check that writes only caches and build output, so a stopped one can start again.
#[derive(Clone, Debug)]
pub struct Restartable {
    pub run: Regex,
    pub unless: Option<Regex>,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub policy: Policy,
    pub short_seconds: f64,
    /// Whether a restartable check whose last runs were short goes to the short lane unasked.
    pub auto_short: bool,
    pub wrappers: Vec<String>,
    /// With a variable of such a name set, a test can write to a database that outlives it.
    pub never_restart_env: Regex,
    /// Per resource, the strings that mark a command as needing it, in lower case.
    pub resources: BTreeMap<ResourceName, Vec<String>>,
    pub restartable: Vec<Restartable>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Default,
    File,
    Env(&'static str),
}

pub struct Loaded {
    pub config: Config,
    /// What was wrong with the file or the env. The job still runs, on the values that were right.
    pub problems: Vec<String>,
    pub file_is_valid: bool,
    cores: f64,
    sources: BTreeMap<&'static str, Source>,
}

const DEFAULT_WRAPPERS: [&str; 4] = ["env", "nice", "timeout", "gtimeout"];
const DEFAULT_NEVER_RESTART_ENV: &str = "(DSN|DATABASE_URL|INTEGRATION)$";
const DEFAULT_RESTARTABLE: [(&str, &str); 6] = [
    (r"go (-C \S+ )?(vet|build|test)\b", r"\s--?(test\.)?fuzz\b"),
    (r"(go tool )?golangci-lint run\b", r"\s--fix\b"),
    (r"cargo (check|clippy|nextest run|test)\b", r"\s--fix\b"),
    (r"(npx |bunx |pnpm (-C \S+ )?exec )?(tsc|vitest run|biome (ci|check|lint))\b", r"\s(--write|--fix|-u|--update)\b"),
    (r"(python3? -m )?(pytest|ruff check|mypy)\b", r"\s--(fix|add-noqa)\b"),
    (r"swift (build|test)\b", ""),
];

/// One rank as the file or the built-in table gives it: the load is per core there.
#[derive(Clone, Copy)]
struct FileRank {
    load_per_core: f64,
    min_free_percent: f64,
    min_idle_share: f64,
    max_swap_in_kib: f64,
}

/// 100 pages of 16 KiB a second: under it two more jobs slowed the others by 2%, over it by 60% to 90%.
const SWAP_IN_KIB: f64 = 1600.0;
const DEFAULT_RANKS: [FileRank; 4] = [
    FileRank { load_per_core: 2.0, min_free_percent: 30.0, min_idle_share: 0.0, max_swap_in_kib: f64::INFINITY },
    FileRank { load_per_core: 1.67, min_free_percent: 45.0, min_idle_share: 0.28, max_swap_in_kib: SWAP_IN_KIB },
    FileRank { load_per_core: 1.33, min_free_percent: 50.0, min_idle_share: 0.33, max_swap_in_kib: SWAP_IN_KIB },
    FileRank { load_per_core: 1.0, min_free_percent: 55.0, min_idle_share: 0.39, max_swap_in_kib: SWAP_IN_KIB },
];

/// The extra slots as the file gives them: how many, or each with limits of its own.
enum FileExtra {
    Count(usize),
    Ranks(Vec<FileRank>),
}

/// What the file may set. Every field is optional.
#[derive(Default)]
struct FileValues {
    slots: Option<u16>,
    extra: Option<FileExtra>,
    settle_seconds: Option<f64>,
    ramp_seconds: Option<f64>,
    ramp_cores: Option<f64>,
    ramp_memory_percent: Option<f64>,
    short_seconds: Option<f64>,
    auto_short: Option<bool>,
    wrappers: Option<Vec<String>>,
    never_restart_env: Option<Regex>,
    overload_load_per_core: Option<f64>,
    overload_min_free_percent: Option<f64>,
    hold_seconds: Option<f64>,
    hold_floor: Option<u16>,
    resources: BTreeMap<ResourceName, Vec<String>>,
    restartable: Vec<Restartable>,
}

/// Builds the configuration from the file's text, when there is a file, and the env, which wins.
///
/// ```
/// let loaded = heavy::config::load(Some("slots = 6\n"), |name| (name == "HEAVY_SLOTS").then(|| "2".into()), 8);
/// assert_eq!(loaded.config.policy.layout.slots, 2);
/// assert!(loaded.problems.is_empty());
/// ```
pub fn load(file: Option<&str>, env: impl Fn(&str) -> Option<String>, cores: u32) -> Loaded {
    let mut problems = Vec::new();
    let mut sources = BTreeMap::new();
    let (values, file_is_valid) = match file.map(parse_file) {
        None => (FileValues::default(), true),
        Some((values, found)) => {
            let is_valid = found.is_empty();
            problems.extend(found.into_iter().map(|problem| format!("{FILE_NAME}: {problem}")));
            (values, is_valid)
        }
    };
    let mut from_env = |name: &'static str, key: &'static str, at_least: f64| -> Option<f64> {
        let text = env(name).filter(|text| !text.is_empty())?;
        match text.trim().parse::<f64>() {
            Ok(number) if key == "slots" && (number.fract() != 0.0 || number > f64::from(MAX_SLOTS)) => {
                problems
                    .push(format!("{name}={text:?} is not a whole number from 1 to {MAX_SLOTS}, so it is not used"));
                None
            }
            Ok(number) if number.is_finite() && number >= at_least => {
                sources.insert(key, Source::Env(name));
                Some(number)
            }
            _ => {
                problems.push(format!("{name}={text:?} is not a number of at least {at_least}, so it is not used"));
                None
            }
        }
    };
    let env_slots = from_env("HEAVY_SLOTS", "slots", 1.0).map(|number| number as u16);
    let env_short_seconds = from_env("HEAVY_SHORT_SECONDS", "short_seconds", 0.001);
    let env_max_load = from_env("HEAVY_MAX_LOAD", "extra.1.load", 0.0);
    let env_min_free = from_env("HEAVY_MIN_FREE", "extra.1.min_free_percent", 0.0);

    let mut from_file = |key: &'static str, is_set: bool| {
        if is_set {
            sources.entry(key).or_insert(Source::File);
        }
    };
    from_file("slots", values.slots.is_some());
    from_file("extra", values.extra.is_some());
    from_file("settle_seconds", values.settle_seconds.is_some());
    from_file("ramp.seconds", values.ramp_seconds.is_some());
    from_file("ramp.cores", values.ramp_cores.is_some());
    from_file("ramp.memory_percent", values.ramp_memory_percent.is_some());
    from_file("short_seconds", values.short_seconds.is_some());
    from_file("auto_short", values.auto_short.is_some());
    from_file("wrappers", values.wrappers.is_some());
    from_file("never_restart_env", values.never_restart_env.is_some());
    from_file("overload.load_per_core", values.overload_load_per_core.is_some());
    from_file("overload.min_free_percent", values.overload_min_free_percent.is_some());
    from_file("overload.hold_seconds", values.hold_seconds.is_some());
    from_file("overload.floor", values.hold_floor.is_some());
    from_file("resource", !values.resources.is_empty());
    from_file("restartable", !values.restartable.is_empty());

    let cores = f64::from(cores.max(1));
    let mut resources =
        BTreeMap::from([(ResourceName::parse("unity").expect("a valid name"), vec!["-batchmode".to_owned()])]);
    resources.extend(values.resources);
    let mut restartable: Vec<Restartable> = DEFAULT_RESTARTABLE
        .iter()
        .map(|(run, unless)| Restartable {
            run: Regex::new(run).expect("a valid default pattern"),
            unless: (!unless.is_empty()).then(|| Regex::new(unless).expect("a valid default pattern")),
        })
        .collect();
    restartable.extend(values.restartable);
    let sets_a_limit = matches!(values.extra, Some(FileExtra::Ranks(_)))
        || env_max_load.or(env_min_free).or(values.settle_seconds).is_some()
        || values.ramp_seconds.or(values.ramp_cores).or(values.ramp_memory_percent).is_some();
    let (extra, ranks) = match values.extra {
        Some(FileExtra::Ranks(ranks)) => (ranks.len(), ranks),
        Some(FileExtra::Count(count)) if sets_a_limit => {
            let most = DEFAULT_RANKS.len();
            if count > most {
                problems.push(format!("extra = {count} gives {most} slots, because a limit that is set here turns on the built-in limits, and there are {most} of them"));
            }
            let ranks: Vec<FileRank> = DEFAULT_RANKS.into_iter().take(count).collect();
            (ranks.len(), ranks)
        }
        None if sets_a_limit => (DEFAULT_RANKS.len(), DEFAULT_RANKS.to_vec()),
        count => (if let Some(FileExtra::Count(count)) = count { count } else { MAX_EXTRA }, Vec::new()),
    };
    let mut ranks: Vec<Rank> = ranks
        .into_iter()
        .map(|rank| Rank {
            max_load: rank.load_per_core * cores,
            min_free_percent: rank.min_free_percent,
            min_idle_share: rank.min_idle_share,
            max_swap_in_bytes: rank.max_swap_in_kib * 1024.0,
        })
        .collect();
    // The env sets the first rank only, and a start at a higher rank must meet the lower ranks too, so a
    // first rank that nothing can meet closes every extra slot.
    if let Some(first) = ranks.first_mut() {
        first.max_load = env_max_load.unwrap_or(first.max_load);
        first.min_free_percent = env_min_free.unwrap_or(first.min_free_percent);
    }
    let config = Config {
        policy: Policy {
            layout: Layout { slots: env_slots.or(values.slots).unwrap_or(4), extra: extra as u16 },
            ranks,
            by_room: !sets_a_limit,
            settle_seconds: values.settle_seconds.unwrap_or(2.0),
            ramp: Ramp {
                seconds: values.ramp_seconds.unwrap_or(10.0),
                idle_share: values.ramp_cores.unwrap_or(1.0) / cores,
                free_percent: values.ramp_memory_percent.unwrap_or(2.0),
            },
            overload: Thresholds {
                max_load: values.overload_load_per_core.unwrap_or(4.0) * cores,
                min_free_percent: values.overload_min_free_percent.unwrap_or(10.0),
            },
            hold_seconds: values.hold_seconds.unwrap_or(0.0),
            hold_floor: values.hold_floor.unwrap_or(2),
        },
        short_seconds: env_short_seconds.or(values.short_seconds).unwrap_or(120.0),
        auto_short: values.auto_short.unwrap_or(true),
        wrappers: values.wrappers.unwrap_or_else(|| DEFAULT_WRAPPERS.map(str::to_owned).to_vec()),
        never_restart_env: values
            .never_restart_env
            .unwrap_or_else(|| Regex::new(DEFAULT_NEVER_RESTART_ENV).expect("a valid default pattern")),
        resources,
        restartable,
    };
    Loaded { config, problems, file_is_valid, cores, sources }
}

const MAX_SLOTS: u16 = 64;
const MAX_EXTRA: usize = 16;

/// The values that are right, and what is wrong with the others. A wrong value must not take the limits that are
/// right with it, or one typing mistake would let more jobs run.
fn parse_file(text: &str) -> (FileValues, Vec<String>) {
    let mut table = match text.parse::<toml::Table>() {
        Ok(table) => table,
        Err(error) => {
            let problem = error.to_string().trim_end().replace('\n', " | ");
            return (FileValues::default(), vec![format!("{problem}, so nothing in the file is used")]);
        }
    };
    let mut problems = Vec::new();
    let mut values = FileValues::default();
    {
        let mut top = Reader { table: &mut table, path: "", problems: &mut problems };
        values.slots = top.integer("slots", 1, MAX_SLOTS);
        values.settle_seconds = top.number("settle_seconds", 0.0);
        values.short_seconds = top.number("short_seconds", 0.001);
        // A wrong value must not start a job twice that the user wants to protect.
        let names_auto_short = top.table.contains_key("auto_short");
        values.auto_short = top.boolean("auto_short").or(names_auto_short.then_some(false));
        values.wrappers = top.strings("wrappers");
        values.never_restart_env = top.pattern("never_restart_env");
    }
    // A table of ranks that is wrong opens no extra slot, because what is left of it could ask for less room.
    values.extra = table.remove("extra").map(|extra| parse_ranks(extra, &mut problems).unwrap_or(FileExtra::Count(0)));
    if let Some(mut ramp) = take_table(&mut table, "ramp", &mut problems) {
        let mut reader = Reader { table: &mut ramp, path: "ramp.", problems: &mut problems };
        values.ramp_seconds = reader.number("seconds", 0.0);
        values.ramp_cores = reader.number("cores", 0.0);
        values.ramp_memory_percent = reader.number("memory_percent", 0.0);
        reader.finish();
    }
    if let Some(mut overload) = take_table(&mut table, "overload", &mut problems) {
        let mut reader = Reader { table: &mut overload, path: "overload.", problems: &mut problems };
        values.overload_load_per_core = reader.number("load_per_core", 0.0);
        values.overload_min_free_percent = reader.number("min_free_percent", 0.0);
        values.hold_seconds = reader.number("hold_seconds", 0.0);
        values.hold_floor = reader.integer("floor", 0, MAX_SLOTS + MAX_EXTRA as u16);
        reader.finish();
    }
    if let Some(resources) = take_table(&mut table, "resource", &mut problems) {
        for (name, value) in resources {
            let path = format!("resource.{name}.");
            let (name, mut entry) = match (ResourceName::parse(&name), value) {
                (Ok(name), toml::Value::Table(entry)) => (name, entry),
                (Err(problem), _) => {
                    problems.push(problem);
                    continue;
                }
                (Ok(name), _) => {
                    problems.push(format!("resource.{name} must be a table"));
                    continue;
                }
            };
            let mut reader = Reader { table: &mut entry, path: &path, problems: &mut problems };
            let problems_before = reader.problems.len();
            let names_match = reader.table.contains_key("match");
            let matches = reader.strings("match").unwrap_or_default();
            reader.finish();
            if !names_match {
                problems.push(format!("{path}match is missing"));
            }
            if matches.iter().any(String::is_empty) {
                problems.push(format!("{path}match holds an empty string, which would match every command"));
            }
            if problems.len() > problems_before {
                continue;
            }
            values.resources.insert(name, matches.iter().map(|text| text.to_ascii_lowercase()).collect());
        }
    }
    match table.remove("restartable") {
        None => {}
        Some(toml::Value::Array(entries)) => {
            for (index, entry) in entries.into_iter().enumerate() {
                let path = format!("restartable[{index}].");
                let toml::Value::Table(mut entry) = entry else {
                    problems.push(format!("restartable[{index}] must be a table"));
                    continue;
                };
                let problems_before = problems.len();
                let mut reader = Reader { table: &mut entry, path: &path, problems: &mut problems };
                let run = reader.pattern("run");
                let unless = reader.pattern("unless");
                reader.finish();
                match run {
                    Some(run) if problems.len() == problems_before => {
                        values.restartable.push(Restartable { run, unless });
                    }
                    Some(_) => {}
                    None => problems.push(format!("{path}run is missing")),
                }
            }
        }
        Some(_) => problems.push("restartable must be written as [[restartable]] entries".to_owned()),
    }
    Reader { table: &mut table, path: "", problems: &mut problems }.finish();
    (values, problems)
}

/// `extra` is a count, or `[[extra]]` entries, one per rank, each with its own limits.
fn parse_ranks(extra: toml::Value, problems: &mut Vec<String>) -> Option<FileExtra> {
    let entries = match extra {
        toml::Value::Integer(count) => {
            let count = usize::try_from(count).ok().filter(|count| *count <= MAX_EXTRA);
            if count.is_none() {
                problems.push(format!("extra must be a whole number from 0 to {MAX_EXTRA}, or [[extra]] entries"));
            }
            return count.map(FileExtra::Count);
        }
        toml::Value::Array(entries) if entries.len() <= MAX_EXTRA => entries,
        _ => {
            problems.push(format!("extra must be a whole number or at most {MAX_EXTRA} [[extra]] entries"));
            return None;
        }
    };
    let mut ranks = Vec::new();
    let problems_before = problems.len();
    for (index, entry) in entries.into_iter().enumerate() {
        let path = format!("extra[{index}].");
        let toml::Value::Table(mut entry) = entry else {
            problems.push(format!("extra[{index}] must be a table"));
            continue;
        };
        let mut reader = Reader { table: &mut entry, path: &path, problems };
        let load_per_core = reader.number("load_per_core", 0.0);
        let min_free_percent = reader.number("min_free_percent", 0.0);
        let min_idle_share = reader.number("min_idle_share", 0.0).unwrap_or(0.0);
        let max_swap_in_kib = reader.number("max_swap_in_kib_per_second", 0.0).unwrap_or(f64::INFINITY);
        reader.finish();
        match (load_per_core, min_free_percent) {
            (Some(load_per_core), Some(min_free_percent)) => {
                ranks.push(FileRank { load_per_core, min_free_percent, min_idle_share, max_swap_in_kib });
            }
            _ => problems.push(format!("{path}load_per_core and {path}min_free_percent must both be set")),
        }
    }
    (problems.len() == problems_before).then_some(FileExtra::Ranks(ranks))
}

fn take_table(table: &mut toml::Table, key: &str, problems: &mut Vec<String>) -> Option<toml::Table> {
    match table.remove(key)? {
        toml::Value::Table(inner) => Some(inner),
        _ => {
            problems.push(format!("{key} must be a table"));
            None
        }
    }
}

/// Takes typed values out of one table, and names each value of the wrong type or range.
struct Reader<'a> {
    table: &'a mut toml::Table,
    path: &'a str,
    problems: &'a mut Vec<String>,
}

impl Reader<'_> {
    fn number(&mut self, key: &str, at_least: f64) -> Option<f64> {
        let value = self.table.remove(key)?;
        let number = value.as_float().or_else(|| value.as_integer().map(|integer| integer as f64));
        match number {
            Some(number) if number.is_finite() && number >= at_least => Some(number),
            _ => self.wrong(key, &format!("a number of at least {at_least}")),
        }
    }

    fn integer(&mut self, key: &str, at_least: u16, at_most: u16) -> Option<u16> {
        let value = self.table.remove(key)?;
        match value.as_integer().and_then(|integer| u16::try_from(integer).ok()) {
            Some(integer) if (at_least..=at_most).contains(&integer) => Some(integer),
            _ => self.wrong(key, &format!("a whole number from {at_least} to {at_most}")),
        }
    }

    fn boolean(&mut self, key: &str) -> Option<bool> {
        let value = self.table.remove(key)?;
        value.as_bool().or_else(|| self.wrong(key, "true or false"))
    }

    fn strings(&mut self, key: &str) -> Option<Vec<String>> {
        let value = self.table.remove(key)?;
        let strings =
            value.as_array().and_then(|items| items.iter().map(|item| item.as_str().map(str::to_owned)).collect());
        strings.or_else(|| self.wrong(key, "a list of strings"))
    }

    fn pattern(&mut self, key: &str) -> Option<Regex> {
        let value = self.table.remove(key)?;
        match value.as_str().map(Regex::new) {
            Some(Ok(pattern)) => Some(pattern),
            Some(Err(error)) => self.wrong(key, &format!("a regular expression ({error})")),
            None => self.wrong(key, "a regular expression in a string"),
        }
    }

    fn wrong<T>(&mut self, key: &str, expected: &str) -> Option<T> {
        self.problems.push(format!("{}{key} must be {expected}", self.path));
        None
    }

    fn finish(self) {
        for key in self.table.keys() {
            self.problems.push(format!("{}{key} is not a known key", self.path));
        }
    }
}

impl Loaded {
    /// The values in force and where each came from, as `heavy --config` prints them.
    pub fn describe(&self, directory: &str, directory_source: Source) -> String {
        let config = &self.config;
        let policy = &config.policy;
        let mut out = String::new();
        let mut line = |key: &str, value: String, source: Source| {
            let source = match source {
                Source::Default => "default".to_owned(),
                Source::File => FILE_NAME.to_owned(),
                Source::Env(name) => name.to_owned(),
            };
            let _ = writeln!(out, "{key} = {value}  ({source})");
        };
        let source = |key: &str| self.sources.get(key).copied().unwrap_or(Source::Default);
        line("dir", directory.to_owned(), directory_source);
        line("slots", policy.layout.slots.to_string(), source("slots"));
        line("short_seconds", config.short_seconds.to_string(), source("short_seconds"));
        line("auto_short", config.auto_short.to_string(), source("auto_short"));
        line("wrappers", format!("{:?}", config.wrappers), source("wrappers"));
        line("never_restart_env", format!("{:?}", config.never_restart_env.as_str()), source("never_restart_env"));
        let most = policy.layout.extra;
        if policy.by_room || most == 0 {
            line(
                "extra",
                if most == 0 { "0".to_owned() } else { format!("{most}, while the next job fits") },
                source("extra"),
            );
        }
        for (index, rank) in policy.ranks.iter().enumerate() {
            let number = index + 1;
            let from_env = |key: &str| match self.sources.get(format!("extra.{number}.{key}").as_str()) {
                Some(Source::Env(name)) => format!(" ({name})"),
                _ => String::new(),
            };
            let mut limits = format!("load under {}{}", rank.max_load, from_env("load"));
            let _ = write!(limits, ", memory free at least {}%{}", rank.min_free_percent, from_env("min_free_percent"));
            if rank.min_idle_share > 0.0 {
                let _ = write!(limits, ", idle cores at least {}", rank.min_idle_share);
            }
            if rank.max_swap_in_bytes.is_finite() {
                let _ = write!(limits, ", swap-ins under {} KiB/s", rank.max_swap_in_bytes / 1024.0);
            }
            line(&format!("extra.{number}"), limits, source("extra"));
        }
        if !policy.by_room {
            line("settle_seconds", policy.settle_seconds.to_string(), source("settle_seconds"));
            line("ramp.seconds", policy.ramp.seconds.to_string(), source("ramp.seconds"));
            line("ramp.cores", (policy.ramp.idle_share * self.cores).to_string(), source("ramp.cores"));
            line("ramp.memory_percent", policy.ramp.free_percent.to_string(), source("ramp.memory_percent"));
        }
        let load_per_core = policy.overload.max_load / self.cores;
        line("overload.load_per_core", load_per_core.to_string(), source("overload.load_per_core"));
        line(
            "overload.min_free_percent",
            policy.overload.min_free_percent.to_string(),
            source("overload.min_free_percent"),
        );
        line("overload.hold_seconds", policy.hold_seconds.to_string(), source("overload.hold_seconds"));
        line("overload.floor", policy.hold_floor.to_string(), source("overload.floor"));
        for (name, matches) in &config.resources {
            let _ = writeln!(out, "resource.{name}.match = {matches:?}");
        }
        for entry in &config.restartable {
            let unless =
                entry.unless.as_ref().map(|unless| format!(", unless = {:?}", unless.as_str())).unwrap_or_default();
            let _ = writeln!(out, "restartable: run = {:?}{unless}", entry.run.as_str());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn slots(layout: Layout, lane: Lane) -> Vec<u16> {
        layout.of(lane).into_iter().map(|slot| slot.0).collect()
    }

    #[test]
    fn the_last_base_slot_is_kept_for_short_jobs() {
        let layout = Layout { slots: 4, extra: 1 };
        assert_eq!(slots(layout, Lane::Normal), [0, 1, 2]);
        assert_eq!(slots(layout, Lane::Short), [3]);
        assert_eq!(layout.extra().map(|slot| slot.0).collect::<Vec<_>>(), [4]);
        assert_eq!(layout.queue_of(Lane::Short), Lane::Short);
    }

    #[test]
    fn one_slot_is_shared_by_both_lanes() {
        let layout = Layout { slots: 1, extra: 1 };
        assert_eq!(slots(layout, Lane::Normal), [0]);
        assert_eq!(slots(layout, Lane::Short), [0]);
        assert_eq!(layout.queue_of(Lane::Short), Lane::Normal);
        assert_eq!(layout.all().count(), 2);
    }

    #[test]
    fn defaults_hold_without_a_file() {
        let loaded = load(None, no_env, 18);
        let policy = loaded.config.policy;
        assert_eq!(policy.layout, Layout { slots: 4, extra: 16 });
        assert!(policy.by_room && policy.ranks.is_empty());
        let policy = load(Some("settle_seconds = 2"), no_env, 18).config.policy;
        assert_eq!(policy.layout, Layout { slots: 4, extra: 4 });
        let first =
            Rank { max_load: 36.0, min_free_percent: 30.0, min_idle_share: 0.0, max_swap_in_bytes: f64::INFINITY };
        let last =
            Rank { max_load: 18.0, min_free_percent: 55.0, min_idle_share: 0.39, max_swap_in_bytes: 1_638_400.0 };
        assert_eq!((policy.ranks[0], policy.ranks[3]), (first, last));
        assert_eq!(policy.settle_seconds, 2.0);
        assert_eq!(policy.ramp, Ramp { seconds: 10.0, idle_share: 1.0 / 18.0, free_percent: 2.0 });
        assert_eq!(policy.overload, Thresholds { max_load: 72.0, min_free_percent: 10.0 });
        assert_eq!((policy.hold_seconds, policy.hold_floor, loaded.config.short_seconds), (0.0, 2, 120.0));
        assert_eq!(loaded.config.resources.len(), 1);
        assert!(loaded.problems.is_empty() && loaded.file_is_valid);
    }

    #[test]
    fn the_env_wins_over_the_file_and_the_load_limit_of_the_env_is_absolute() {
        let file = "slots = 6\nshort_seconds = 60\nextra = [{ load_per_core = 1.5, min_free_percent = 20 }]\n";
        let env = |name: &str| match name {
            "HEAVY_SLOTS" => Some("2".to_owned()),
            "HEAVY_MAX_LOAD" => Some("1e9".to_owned()),
            "HEAVY_MIN_FREE" => Some("101".to_owned()),
            _ => None,
        };
        let loaded = load(Some(file), env, 4);
        assert_eq!(loaded.config.policy.layout.slots, 2);
        let ranks = &loaded.config.policy.ranks;
        assert_eq!((ranks.len(), ranks[0].max_load, ranks[0].min_free_percent), (1, 1e9, 101.0));
        assert_eq!(loaded.config.short_seconds, 60.0);
        let text = loaded.describe("/tmp/h", Source::Env("HEAVY_DIR"));
        assert!(
            text.contains("slots = 2  (HEAVY_SLOTS)") && text.contains("short_seconds = 60  (config.toml)"),
            "{text}"
        );
        let rank = "extra.1 = load under 1000000000 (HEAVY_MAX_LOAD), memory free at least 101% (HEAVY_MIN_FREE)";
        assert!(text.contains(rank), "{text}");
        assert_eq!(load(Some(file), no_env, 4).config.policy.ranks[0].max_load, 6.0);
    }

    #[test]
    fn an_empty_or_wrong_env_value_is_reported_and_not_used() {
        let env = |name: &str| match name {
            "HEAVY_SLOTS" => Some("many".to_owned()),
            "HEAVY_SHORT_SECONDS" => Some(String::new()),
            "HEAVY_MAX_LOAD" => Some("-1".to_owned()),
            _ => None,
        };
        let loaded = load(None, env, 2);
        assert_eq!((loaded.config.policy.layout.slots, loaded.config.short_seconds), (4, 120.0));
        assert!(loaded.config.policy.by_room);
        assert_eq!(loaded.problems.len(), 2, "{:?}", loaded.problems);
    }

    #[test]
    fn extra_is_a_count_of_built_in_ranks_or_a_table_of_its_own() {
        let policy = |file: &str| load(Some(file), no_env, 10).config.policy;
        let ranks = |file: &str| policy(file).ranks;
        assert_eq!([0, 2, 16].map(|count| policy(&format!("extra = {count}")).layout.extra), [0, 2, 16]);
        assert_eq!(policy("extra = []").layout.extra, 0);
        assert_eq!(ranks("extra = 2\nsettle_seconds = 1"), ranks("settle_seconds = 1")[..2]);
        let too_many = load(Some("extra = 8\nsettle_seconds = 1"), no_env, 10);
        assert_eq!((too_many.config.policy.layout.extra, too_many.problems.len()), (4, 1));
        let own = ranks(
            "[[extra]]\nload_per_core = 1\nmin_free_percent = 40\n\
             [[extra]]\nload_per_core = 0.5\nmin_free_percent = 60\nmin_idle_share = 0.5\nmax_swap_in_kib_per_second = 8\n",
        );
        let first =
            Rank { max_load: 10.0, min_free_percent: 40.0, min_idle_share: 0.0, max_swap_in_bytes: f64::INFINITY };
        let second = Rank { max_load: 5.0, min_free_percent: 60.0, min_idle_share: 0.5, max_swap_in_bytes: 8192.0 };
        assert_eq!(own, [first, second]);
        for wrong in
            ["extra = 17", "extra = -1", "extra = 'two'", "[[extra]]\nload_per_core = 1\n", "[[extra]]\nlaod = 1\n"]
        {
            assert!(!load(Some(wrong), no_env, 10).file_is_valid, "{wrong}");
        }
    }

    #[test]
    fn any_limit_of_the_users_own_turns_the_room_rule_off() {
        let by_room = |file: &str| load(Some(file), no_env, 10).config.policy.by_room;
        assert!(by_room("") && by_room("extra = 2") && by_room("slots = 6"));
        for own in
            ["[[extra]]\nload_per_core = 1\nmin_free_percent = 40\n", "settle_seconds = 1", "ramp = { cores = 1 }"]
        {
            assert!(!by_room(own), "{own}");
        }
        let env = |name: &str| (name == "HEAVY_MAX_LOAD").then(|| "0".to_owned());
        assert!(!load(None, env, 10).config.policy.by_room);
    }

    #[test]
    fn the_env_sets_the_first_rank_only() {
        let env = |name: &str| (name == "HEAVY_MAX_LOAD").then(|| "0".to_owned());
        let ranks = load(None, env, 10).config.policy.ranks;
        assert_eq!((ranks[0].max_load, ranks[1].max_load), (0.0, 16.7));
    }

    #[test]
    fn a_file_adds_resources_and_restartable_checks_to_the_built_in_ones() {
        let file = r#"
            extra = 2
            settle_seconds = 5
            ramp = { seconds = 20, cores = 2, memory_percent = 3 }
            overload = { load_per_core = 3, min_free_percent = 15, hold_seconds = 0, floor = 1 }
            [resource.ios-simulator]
            match = ["simctl", "XCodeBuild"]
            [resource.unity]
            match = []
            [[restartable]]
            run = 'make (lint|unit)\b'
            unless = '\sFIX=1\b'
        "#;
        let loaded = load(Some(file), no_env, 10);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let config = loaded.config;
        assert_eq!((config.policy.layout.extra, config.policy.ranks.len()), (2, 2));
        assert_eq!(config.policy.settle_seconds, 5.0);
        assert_eq!(config.policy.ramp, Ramp { seconds: 20.0, idle_share: 0.2, free_percent: 3.0 });
        assert_eq!(config.policy.overload, Thresholds { max_load: 30.0, min_free_percent: 15.0 });
        assert_eq!((config.policy.hold_seconds, config.policy.hold_floor), (0.0, 1));
        let matches: Vec<_> = config.resources.iter().map(|(name, matches)| (name.as_str(), matches.clone())).collect();
        assert_eq!(matches, [("ios-simulator", vec!["simctl".to_owned(), "xcodebuild".to_owned()]), ("unity", vec![])]);
        assert_eq!(config.restartable.len(), DEFAULT_RESTARTABLE.len() + 1);
    }

    #[test]
    fn a_wrong_value_leaves_the_right_ones_in_force_and_every_problem_is_named() {
        let file = "slots = 0\nshrot_seconds = 5\nextra = 3\n[resource.Bad_Name]\nmatch = 1\n[ramp]\nload = 1\n";
        let loaded = load(Some(file), no_env, 4);
        assert!(!loaded.file_is_valid);
        assert_eq!(loaded.config.policy.layout, Layout { slots: 4, extra: 3 });
        let problems = loaded.problems.join("\n");
        for part in ["slots must be", "shrot_seconds is not a known key", "Bad_Name", "ramp.load is not a known key"] {
            assert!(problems.contains(part), "{part}: {problems}");
        }
    }

    #[test]
    fn text_that_is_not_toml_is_one_problem() {
        let loaded = load(Some("slots = = 4"), no_env, 4);
        assert!(!loaded.file_is_valid);
        assert_eq!(loaded.problems.len(), 1, "{:?}", loaded.problems);
    }

    #[test]
    fn a_wrong_limit_never_lets_more_jobs_run() {
        assert!(!load(Some("auto_short = \"false\"\n"), no_env, 4).config.auto_short);
        let unity = ResourceName::parse("unity").unwrap();
        assert_eq!(load(Some("[resource.unity]\nmatch = 2\n"), no_env, 4).config.resources[&unity], ["-batchmode"]);
        assert_eq!(load(Some("[resource.unity]\n"), no_env, 4).config.resources[&unity], ["-batchmode"]);
        for slots in ["2.9", "65", "400"] {
            let env = |name: &str| (name == "HEAVY_SLOTS").then(|| slots.to_owned());
            assert_eq!(load(Some("slots = 2\n"), env, 4).config.policy.layout.slots, 2, "HEAVY_SLOTS={slots}");
        }
        let wrong_rank = "[[extra]]\nload_per_core = 2\nmin_free_percent = 30\nmin_idle_share = 'half'\n";
        assert_eq!(load(Some(wrong_rank), no_env, 4).config.policy.layout.extra, 0);
        let wrong_unless = "[[restartable]]\nrun = 'make lint'\nunless = '('\n";
        let built_in = load(None, no_env, 4).config.restartable.len();
        assert_eq!(load(Some(wrong_unless), no_env, 4).config.restartable.len(), built_in);
    }

    #[test]
    fn a_wrong_pattern_is_reported() {
        let loaded = load(Some("never_restart_env = '('\n[[restartable]]\nunless = 'x'\n"), no_env, 4);
        let problems = loaded.problems.join("\n");
        assert!(problems.contains("never_restart_env must be a regular expression"), "{problems}");
        assert!(problems.contains("restartable[0].run is missing"), "{problems}");
    }
}
