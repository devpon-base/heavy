//! Turns the text of `config.toml` and the env into one validated `Config`, without reading either itself.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use regex_lite::Regex;

use crate::model::{Lane, ResourceName, SlotIndex};

pub const FILE_NAME: &str = "config.toml";
pub const DEFAULT_DIRECTORY: &str = ".agents/heavy";

/// Which slots exist. The last base slot is kept for the short lane, and extra slots open with headroom.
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

/// What `policy::decide` needs of the configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub layout: Layout,
    /// One entry per extra slot: the limits the machine must meet for one more extra job to start. The rank of
    /// a start is one more than the extras in use, so the entries can ask for more room as more extras run.
    pub ranks: Vec<Thresholds>,
    /// New starts are held while the load is at or over `max_load` or free memory is under `min_free_percent`.
    pub overload: Thresholds,
    /// How long a free slot stays closed on an overloaded machine. Zero turns the hold off.
    pub hold_seconds: f64,
    /// The hold applies only while at least this many slots are busy.
    pub hold_floor: u16,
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
    sources: BTreeMap<&'static str, Source>,
}

const DEFAULT_WRAPPERS: [&str; 4] = ["env", "nice", "timeout", "gtimeout"];
const DEFAULT_NEVER_RESTART_ENV: &str = "(DSN|DATABASE_URL|INTEGRATION)$";
const DEFAULT_RESTARTABLE: [(&str, &str); 6] = [
    (r"go (-C \S+ )?(vet|build|test)\b", r"\s-(test\.)?fuzz\b"),
    (r"(go tool )?golangci-lint run\b", r"\s--fix\b"),
    (r"cargo (check|clippy|nextest run|test)\b", r"\s--fix\b"),
    (r"(npx |bunx |pnpm (-C \S+ )?exec )?(tsc|vitest run|biome (ci|check|lint))\b", r"\s(--write|--fix|-u|--update)\b"),
    (r"(python3? -m )?(pytest|ruff check|mypy)\b", r"\s--fix\b"),
    (r"swift (build|test)\b", ""),
];

/// What the file may set. Every field is optional, and one wrong value rejects the whole file.
#[derive(Default)]
struct FileValues {
    slots: Option<u16>,
    extra: Option<u16>,
    short_seconds: Option<f64>,
    wrappers: Option<Vec<String>>,
    never_restart_env: Option<Regex>,
    headroom_load_per_core: Option<f64>,
    headroom_min_free_percent: Option<f64>,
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
        Some(Ok(values)) => (values, true),
        Some(Err(found)) => {
            problems.extend(found.into_iter().map(|problem| format!("{FILE_NAME}: {problem}")));
            problems.push(format!("{FILE_NAME} is not used until it is fixed"));
            (FileValues::default(), false)
        }
    };
    let mut from_env = |name: &'static str, key: &'static str, at_least: f64| -> Option<f64> {
        let text = env(name).filter(|text| !text.is_empty())?;
        match text.trim().parse::<f64>() {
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
    let env_slots = from_env("HEAVY_SLOTS", "slots", 1.0).map(|number| number.min(f64::from(MAX_SLOTS)) as u16);
    let env_short_seconds = from_env("HEAVY_SHORT_SECONDS", "short_seconds", 0.001);
    let env_max_load = from_env("HEAVY_MAX_LOAD", "headroom.load", 0.0);
    let env_min_free = from_env("HEAVY_MIN_FREE", "headroom.min_free_percent", 0.0);

    let mut from_file = |key: &'static str, is_set: bool| {
        if is_set {
            sources.entry(key).or_insert(Source::File);
        }
    };
    from_file("slots", values.slots.is_some());
    from_file("extra", values.extra.is_some());
    from_file("short_seconds", values.short_seconds.is_some());
    from_file("wrappers", values.wrappers.is_some());
    from_file("never_restart_env", values.never_restart_env.is_some());
    from_file("headroom.load", values.headroom_load_per_core.is_some());
    from_file("headroom.min_free_percent", values.headroom_min_free_percent.is_some());
    from_file("overload.load", values.overload_load_per_core.is_some());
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
    let extra = values.extra.unwrap_or(1);
    let headroom = Thresholds {
        max_load: env_max_load.unwrap_or(values.headroom_load_per_core.unwrap_or(2.0) * cores),
        min_free_percent: env_min_free.or(values.headroom_min_free_percent).unwrap_or(30.0),
    };
    let config = Config {
        policy: Policy {
            layout: Layout { slots: env_slots.or(values.slots).unwrap_or(4), extra },
            ranks: vec![headroom; usize::from(extra)],
            overload: Thresholds {
                max_load: values.overload_load_per_core.unwrap_or(4.0) * cores,
                min_free_percent: values.overload_min_free_percent.unwrap_or(10.0),
            },
            hold_seconds: values.hold_seconds.unwrap_or(30.0),
            hold_floor: values.hold_floor.unwrap_or(2),
        },
        short_seconds: env_short_seconds.or(values.short_seconds).unwrap_or(120.0),
        wrappers: values.wrappers.unwrap_or_else(|| DEFAULT_WRAPPERS.map(str::to_owned).to_vec()),
        never_restart_env: values
            .never_restart_env
            .unwrap_or_else(|| Regex::new(DEFAULT_NEVER_RESTART_ENV).expect("a valid default pattern")),
        resources,
        restartable,
    };
    Loaded { config, problems, file_is_valid, sources }
}

const MAX_SLOTS: u16 = 64;
const MAX_EXTRA: u16 = 16;

fn parse_file(text: &str) -> Result<FileValues, Vec<String>> {
    let mut table =
        text.parse::<toml::Table>().map_err(|error| vec![error.to_string().trim_end().replace('\n', " | ")])?;
    let mut problems = Vec::new();
    let mut values = FileValues::default();
    {
        let mut top = Reader { table: &mut table, path: "", problems: &mut problems };
        values.slots = top.integer("slots", 1, MAX_SLOTS);
        values.extra = top.integer("extra", 0, MAX_EXTRA);
        values.short_seconds = top.number("short_seconds", 0.001);
        values.wrappers = top.strings("wrappers");
        values.never_restart_env = top.pattern("never_restart_env");
    }
    if let Some(mut headroom) = take_table(&mut table, "headroom", &mut problems) {
        let mut reader = Reader { table: &mut headroom, path: "headroom.", problems: &mut problems };
        values.headroom_load_per_core = reader.number("load_per_core", 0.0);
        values.headroom_min_free_percent = reader.number("min_free_percent", 0.0);
        reader.finish();
    }
    if let Some(mut overload) = take_table(&mut table, "overload", &mut problems) {
        let mut reader = Reader { table: &mut overload, path: "overload.", problems: &mut problems };
        values.overload_load_per_core = reader.number("load_per_core", 0.0);
        values.overload_min_free_percent = reader.number("min_free_percent", 0.0);
        values.hold_seconds = reader.number("hold_seconds", 0.0);
        values.hold_floor = reader.integer("floor", 0, MAX_SLOTS + MAX_EXTRA);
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
            let matches = reader.strings("match").unwrap_or_default();
            reader.finish();
            if matches.iter().any(String::is_empty) {
                problems.push(format!("{path}match holds an empty string, which would match every command"));
            }
            values.resources.insert(name, matches.iter().map(|text| text.to_lowercase()).collect());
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
                let mut reader = Reader { table: &mut entry, path: &path, problems: &mut problems };
                let run = reader.pattern("run");
                let unless = reader.pattern("unless");
                reader.finish();
                match run {
                    Some(run) => values.restartable.push(Restartable { run, unless }),
                    None => problems.push(format!("{path}run is missing")),
                }
            }
        }
        Some(_) => problems.push("restartable must be written as [[restartable]] entries".to_owned()),
    }
    Reader { table: &mut table, path: "", problems: &mut problems }.finish();
    if problems.is_empty() { Ok(values) } else { Err(problems) }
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
        let mut line = |key: &'static str, value: String, source: Source| {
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
        line("extra", policy.layout.extra.to_string(), source("extra"));
        line("short_seconds", config.short_seconds.to_string(), source("short_seconds"));
        line("wrappers", format!("{:?}", config.wrappers), source("wrappers"));
        line("never_restart_env", format!("{:?}", config.never_restart_env.as_str()), source("never_restart_env"));
        let headroom = policy.ranks.first().copied().unwrap_or(Thresholds { max_load: 0.0, min_free_percent: 0.0 });
        line("headroom.load", headroom.max_load.to_string(), source("headroom.load"));
        line("headroom.min_free_percent", headroom.min_free_percent.to_string(), source("headroom.min_free_percent"));
        line("overload.load", policy.overload.max_load.to_string(), source("overload.load"));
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
        assert_eq!(policy.layout, Layout { slots: 4, extra: 1 });
        assert_eq!(policy.ranks, [Thresholds { max_load: 36.0, min_free_percent: 30.0 }]);
        assert_eq!(policy.overload, Thresholds { max_load: 72.0, min_free_percent: 10.0 });
        assert_eq!((policy.hold_seconds, policy.hold_floor, loaded.config.short_seconds), (30.0, 2, 120.0));
        assert_eq!(loaded.config.resources.len(), 1);
        assert!(loaded.problems.is_empty() && loaded.file_is_valid);
    }

    #[test]
    fn the_env_wins_over_the_file_and_the_load_limit_of_the_env_is_absolute() {
        let file = "slots = 6\nshort_seconds = 60\nheadroom = { load_per_core = 1.5, min_free_percent = 20 }\n";
        let env = |name: &str| match name {
            "HEAVY_SLOTS" => Some("2".to_owned()),
            "HEAVY_MAX_LOAD" => Some("1e9".to_owned()),
            "HEAVY_MIN_FREE" => Some("101".to_owned()),
            _ => None,
        };
        let loaded = load(Some(file), env, 4);
        assert_eq!(loaded.config.policy.layout.slots, 2);
        assert_eq!(loaded.config.policy.ranks, [Thresholds { max_load: 1e9, min_free_percent: 101.0 }]);
        assert_eq!(loaded.config.short_seconds, 60.0);
        let text = loaded.describe("/tmp/h", Source::Env("HEAVY_DIR"));
        assert!(
            text.contains("slots = 2  (HEAVY_SLOTS)") && text.contains("short_seconds = 60  (config.toml)"),
            "{text}"
        );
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
        assert_eq!(loaded.config.policy.ranks[0].max_load, 4.0);
        assert_eq!(loaded.problems.len(), 2, "{:?}", loaded.problems);
    }

    #[test]
    fn a_file_adds_resources_and_restartable_checks_to_the_built_in_ones() {
        let file = r#"
            extra = 2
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
        assert_eq!(config.policy.overload, Thresholds { max_load: 30.0, min_free_percent: 15.0 });
        assert_eq!((config.policy.hold_seconds, config.policy.hold_floor), (0.0, 1));
        let matches: Vec<_> = config.resources.iter().map(|(name, matches)| (name.as_str(), matches.clone())).collect();
        assert_eq!(matches, [("ios-simulator", vec!["simctl".to_owned(), "xcodebuild".to_owned()]), ("unity", vec![])]);
        assert_eq!(config.restartable.len(), DEFAULT_RESTARTABLE.len() + 1);
    }

    #[test]
    fn one_wrong_value_rejects_the_whole_file_and_names_every_problem() {
        let file = "slots = 0\nshrot_seconds = 5\nextra = 3\n[resource.Bad_Name]\nmatch = 1\n[headroom]\nload = 1\n";
        let loaded = load(Some(file), no_env, 4);
        assert!(!loaded.file_is_valid);
        assert_eq!(loaded.config.policy.layout, Layout { slots: 4, extra: 1 });
        let problems = loaded.problems.join("\n");
        for part in
            ["slots must be", "shrot_seconds is not a known key", "Bad_Name", "headroom.load is not a known key"]
        {
            assert!(problems.contains(part), "{part}: {problems}");
        }
    }

    #[test]
    fn text_that_is_not_toml_is_one_problem() {
        let loaded = load(Some("slots = = 4"), no_env, 4);
        assert!(!loaded.file_is_valid);
        assert_eq!(loaded.problems.len(), 2, "{:?}", loaded.problems);
    }

    #[test]
    fn a_wrong_pattern_is_reported() {
        let loaded = load(Some("never_restart_env = '('\n[[restartable]]\nunless = 'x'\n"), no_env, 4);
        let problems = loaded.problems.join("\n");
        assert!(problems.contains("never_restart_env must be a regular expression"), "{problems}");
        assert!(problems.contains("restartable[0].run is missing"), "{problems}");
    }
}
