//! Plain data shared by every module, with the parsers and formatters of the names and texts kept on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;

pub type Pid = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotIndex(pub u16);

impl fmt::Display for SlotIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// When a job started, in nanoseconds since the epoch: a short job that starts again keeps its pid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StartId(pub u64);

/// The CRC-32 of the last component of a working directory, which is how the queue tells directories apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DirKey(pub u32);

impl DirKey {
    /// ```
    /// assert_eq!(heavy::model::DirKey::of(b"heavy").to_string(), "7a317a5f");
    /// ```
    pub fn of(directory_name: &[u8]) -> Self {
        Self(crc32fast::hash(directory_name))
    }
}

impl fmt::Display for DirKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08x}", self.0)
    }
}

/// Names a command in the log without giving an argument away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandKey(pub [u8; 4]);

impl fmt::Display for CommandKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// Tells the runs of one program in one directory of a repository from all others, the same in every worktree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GroupKey(pub u32);

impl fmt::Display for GroupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08x}", self.0)
    }
}

/// What a job is expected to take of the machine, as far as runs of its group tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forecast {
    pub memory_mib: u32,
    /// Hundredths of a core.
    pub centicores: u32,
}

impl Forecast {
    pub fn cores(&self) -> f64 {
        f64::from(self.centicores) / 100.0
    }
}

/// What a job says about its needs in the text of its slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Demand {
    /// `None` when its working directory cannot be read, so nothing can be told from copies of it.
    pub group: Option<GroupKey>,
    /// `None` when no run was known when it came.
    pub forecast: Option<Forecast>,
    /// Whether the job used the memory of its forecast and is done with it. Only its own `heavy` can tell: others know
    /// neither how long the machine slept nor how much slower it ran this time.
    pub is_past_peak: bool,
}

impl Demand {
    /// ```
    /// use heavy::model::{Demand, Forecast, GroupKey};
    /// let forecast = Forecast { memory_mib: 640, centicores: 150 };
    /// let known = Demand { group: Some(GroupKey(7)), forecast: Some(forecast), is_past_peak: false };
    /// assert_eq!(known.to_string(), "needs 640 150 00000007 before");
    /// assert_eq!(Demand::parse(&known.to_string()), Some(known));
    /// assert_eq!(Demand::parse("needs 640 150 00000007 passed"), Some(Demand { is_past_peak: true, ..known }));
    /// assert_eq!(Demand::parse("needs - - - before"), Some(Demand::default()));
    /// ```
    pub fn parse(line: &str) -> Option<Self> {
        let mut words = line.strip_prefix("needs ")?.split(' ');
        let forecast = match (words.next()?, words.next()?) {
            ("-", "-") => None,
            (memory, cores) => Some(Forecast { memory_mib: memory.parse().ok()?, centicores: cores.parse().ok()? }),
        };
        let group = match words.next()? {
            "-" => None,
            group => Some(GroupKey(u32::from_str_radix(group, 16).ok()?)),
        };
        Some(Self { group, forecast, is_past_peak: words.next()? == "passed" })
    }
}

impl fmt::Display for Demand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.forecast {
            Some(Forecast { memory_mib, centicores }) => write!(f, "needs {memory_mib} {centicores} ")?,
            None => f.write_str("needs - - ")?,
        }
        match self.group {
            Some(group) => group.fmt(f)?,
            None => f.write_str("-")?,
        }
        // Words of one length, so the second can be written over the first while others read.
        f.write_str(if self.is_past_peak { " passed" } else { " before" })
    }
}

/// A named thing only one job may use at a time, such as one licensed editor or one simulator.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceName(String);

impl ResourceName {
    /// ```
    /// use heavy::model::ResourceName;
    /// assert!(ResourceName::parse("ios-simulator").is_ok());
    /// assert!(ResourceName::parse("Unity").is_err());
    /// ```
    pub fn parse(text: &str) -> Result<Self, String> {
        let bytes = text.as_bytes();
        let is_word = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let well_formed =
            (1..=32).contains(&bytes.len()) && is_word(&bytes[0]) && bytes.iter().all(|b| is_word(b) || *b == b'-');
        // `queue-short` and `slot-<i>.lock` already mean something else in the directory.
        if !well_formed || text == "short" || text.starts_with("slot-") {
            return Err(format!(
                "resource name {text:?}: use 1 to 32 of a-z, 0-9 and '-', starting with a letter or digit, and not \"short\" or \"slot-...\""
            ));
        }
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ResourceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Lane {
    Normal,
    Short,
}

impl Lane {
    pub const BOTH: [Lane; 2] = [Lane::Normal, Lane::Short];

    pub fn name(self) -> &'static str {
        match self {
            Lane::Normal => "normal",
            Lane::Short => "short",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QueueId {
    Lane(Lane),
    Resource(ResourceName),
}

/// A running job: the slot it runs in, the `heavy` that holds the lock, and when it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JobId {
    pub slot: SlotIndex,
    pub pid: Pid,
    /// `None` when a version that wrote no start time holds the slot.
    pub start: Option<StartId>,
}

impl JobId {
    /// Reads the text a borrower's ticket carries, where `None` means it borrows from nobody.
    ///
    /// ```
    /// use heavy::model::JobId;
    /// let job = JobId::parse("2 4242 1700000000000000000").unwrap();
    /// assert_eq!(job.to_string(), "2 4242 1700000000000000000");
    /// assert_eq!(JobId::parse("None"), None);
    /// ```
    pub fn parse(text: &str) -> Option<Self> {
        let mut words = text.split(' ');
        let slot = SlotIndex(words.next()?.parse().ok()?);
        let pid = words.next()?.parse().ok()?;
        let start = match words.next() {
            Some(word) => Some(StartId(word.parse().ok()?)),
            None => None,
        };
        words.next().is_none().then_some(Self { slot, pid, start })
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.slot, self.pid)?;
        match self.start {
            Some(start) => write!(f, " {}", start.0),
            None => Ok(()),
        }
    }
}

/// The file name of a waiter's ticket. Names sort in arrival order, and no process uses one twice.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TicketName {
    pub arrived_ns: u64,
    /// `None` for a ticket that goes by arrival only: a nested job, a resource line, an older version.
    pub dir: Option<DirKey>,
    pub pid: Pid,
}

impl TicketName {
    /// ```
    /// use heavy::model::TicketName;
    /// let name = TicketName::parse("01700000000000000000-7a317a5f-4242").unwrap();
    /// assert_eq!(name.to_string(), "01700000000000000000-7a317a5f-4242");
    /// assert!(TicketName::parse(".01700000000000000000-4242").is_none());
    /// ```
    pub fn parse(name: &str) -> Option<Self> {
        let words: Vec<&str> = name.split('-').collect();
        let is_decimal = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
        let (dir, pid) = match words[..] {
            [_, pid] => (None, pid),
            [_, dir, pid] if dir.len() == 8 => (Some(DirKey(u32::from_str_radix(dir, 16).ok()?)), pid),
            _ => return None,
        };
        if !is_decimal(words[0]) || !is_decimal(pid) {
            return None;
        }
        Some(Self { arrived_ns: words[0].parse().ok()?, dir, pid: pid.parse().ok()? })
    }

    pub fn waited_seconds(&self, now_epoch: f64) -> f64 {
        now_epoch - self.arrived_ns as f64 / 1e9
    }
}

impl fmt::Display for TicketName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:020}", self.arrived_ns)?;
        if let Some(dir) = self.dir {
            write!(f, "-{dir}")?;
        }
        write!(f, "-{}", self.pid)
    }
}

impl Ord for TicketName {
    // Every version sorts the names as text, so two tickets of one nanosecond must order the same way here.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.arrived_ns.cmp(&other.arrived_ns).then_with(|| self.to_string().cmp(&other.to_string()))
    }
}

impl PartialOrd for TicketName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// What the holder of a slot, a loan or a resource writes into its lock file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderText {
    pub pid: Pid,
    pub start: Option<StartId>,
    /// The first line, as `--status` and the waiting message show it.
    pub line: String,
    pub demand: Option<Demand>,
}

impl HolderText {
    pub const COMMAND_BYTES: usize = 120;

    /// ```
    /// use heavy::model::HolderText;
    /// let text = HolderText::format(7, "10:00:00", "app", "go test ./...", 1_700_000_000_000_000_000, None);
    /// let read = HolderText::parse(text.as_bytes()).unwrap();
    /// assert_eq!((read.pid, read.directory()), (7, Some("app")));
    /// ```
    pub fn format(
        pid: Pid,
        clock: &str,
        directory: &str,
        command: &str,
        start_ns: u64,
        demand: Option<Demand>,
    ) -> String {
        let mut end = command.len().min(Self::COMMAND_BYTES);
        while !command.is_char_boundary(end) {
            end -= 1;
        }
        let one_line = |text: &str| text.replace('\n', " ");
        // Older versions read the first line and the last one.
        let demand = demand.map_or(String::new(), |demand| format!("{demand}\n"));
        format!(
            "pid {pid} since {clock} in {}: {}\n{demand}{start_ns}\n",
            one_line(directory),
            one_line(&command[..end])
        )
    }

    /// `None` for an empty file and for text that names no pid. An older version wrote no start time.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim();
        let mut words = text.split(' ');
        if words.next() != Some("pid") {
            return None;
        }
        let pid = words.next()?.lines().next()?.parse().ok()?;
        let last = text.rsplit('\n').next().unwrap_or("");
        let start = (text.contains('\n') && !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
            .then(|| last.parse().ok().map(StartId))
            .flatten();
        let demand = text.lines().nth(1).and_then(Demand::parse);
        Some(Self { pid, start, line: text.lines().next().unwrap_or("").to_owned(), demand })
    }

    /// The directory the job runs in, when the writer named one.
    pub fn directory(&self) -> Option<&str> {
        let after_clock = self.line.split_once(" since ")?.1.split_once(' ')?.1;
        Some(after_clock.strip_prefix("in ")?.split_once(": ")?.0)
    }

    /// The program alone, for the log: the rest of the command can hold a password.
    pub fn program(&self) -> Option<&str> {
        let command = self.line.split_once(": ")?.1;
        command.split(' ').next()?.rsplit('/').next()
    }
}

/// Where this process is among the running jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Top,
    /// Inside a job whose slot it may use at once.
    Shares(SharedSlot),
    /// Inside a job that cleared its env: its nested jobs use the slot one at a time.
    Borrows {
        lender: JobId,
    },
}

/// A slot that this process may use, and the running jobs around it that use it too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedSlot {
    pub index: SlotIndex,
    /// The job that holds the slot. `None` when that one ended and the job that borrowed from it still runs.
    pub lender: Option<JobId>,
    /// The nested job that borrowed the slot, when this process is inside that one.
    pub borrower: Option<JobId>,
}

/// The `heavy` that holds a resource. The start tells the second start of a short job, with the same pid, from the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldBy {
    pub pid: Pid,
    pub start: Option<StartId>,
}

impl HeldBy {
    /// ```
    /// use heavy::model::{HeldBy, StartId};
    /// let held = HeldBy { pid: 7, start: Some(StartId(9)) };
    /// assert_eq!(HeldBy::parse(&held.to_string()), Some(held));
    /// assert_eq!(HeldBy::parse("7"), Some(HeldBy { pid: 7, start: None }));
    /// ```
    pub fn parse(text: &str) -> Option<Self> {
        let (pid, start) = match text.split_once(':') {
            Some((pid, start)) => (pid, Some(StartId(start.parse().ok()?))),
            None => (text, None),
        };
        Some(Self { pid: pid.parse().ok()?, start })
    }
}

impl fmt::Display for HeldBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.pid)?;
        self.start.map_or(Ok(()), |start| write!(f, ":{}", start.0))
    }
}

/// The resources that the jobs around this one hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AncestorResources {
    pub held: BTreeMap<ResourceName, HeldBy>,
    /// Whether a job around this one may hold another: a holder of an older version writes no name.
    pub may_hold_more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nesting {
    pub place: Place,
    pub tree_hidden: bool,
    pub ancestors_hold: AncestorResources,
}

/// One job, as the command line, the working directory and the configuration describe it.
#[derive(Clone, Debug)]
pub struct Request {
    pub argv: Vec<OsString>,
    pub lane: Lane,
    /// The last component of the working directory, read at the start: the job may remove the directory.
    pub directory_name: OsString,
    pub needs: BTreeSet<ResourceName>,
    /// The first word that is not a wrapper such as `env` or `timeout`, without its directory.
    pub program: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotNeed {
    /// The job runs in the slot of the job around it, and waits only for resources.
    Shared,
    Own,
    /// A slot of its own, or the loan of the slot of the job around it, whichever comes first.
    OwnOrLoan(JobId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Shares the slot of the job around it and waits for nothing: this process becomes the job.
    Exec,
    Supervise {
        slot: SlotNeed,
        wait_for: BTreeSet<ResourceName>,
        /// False when a job around this one holds, or may hold, a resource that sorts after one of `wait_for`.
        /// Jobs that take resources in name order cannot wait for each other in a circle, and this one would not.
        may_wait: bool,
    },
}

impl Plan {
    /// Decides what a job waits for from where it is.
    pub fn of(needs: &BTreeSet<ResourceName>, nesting: &Nesting) -> Self {
        let around = &nesting.ancestors_hold;
        let wait_for: BTreeSet<ResourceName> =
            needs.iter().filter(|name| !around.held.contains_key(name)).cloned().collect();
        let in_order = around.held.keys().next_back().is_none_or(|last| wait_for.iter().all(|name| name > last));
        let may_wait = in_order && !around.may_hold_more;
        let slot = match nesting.place {
            Place::Shares(_) if wait_for.is_empty() => return Plan::Exec,
            Place::Shares(_) => SlotNeed::Shared,
            Place::Borrows { lender } => SlotNeed::OwnOrLoan(lender),
            Place::Top => SlotNeed::Own,
        };
        Plan::Supervise { slot, wait_for, may_wait }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> BTreeSet<ResourceName> {
        list.iter().map(|name| ResourceName::parse(name).unwrap()).collect()
    }

    fn held(list: &[&str]) -> AncestorResources {
        AncestorResources {
            held: names(list).into_iter().map(|name| (name, HeldBy { pid: 77, start: None })).collect(),
            may_hold_more: false,
        }
    }

    fn shared() -> Place {
        Place::Shares(SharedSlot { index: SlotIndex(0), lender: Some(job(0)), borrower: None })
    }

    fn job(slot: u16) -> JobId {
        JobId { slot: SlotIndex(slot), pid: 10, start: Some(StartId(5)) }
    }

    #[test]
    fn ticket_names_sort_like_their_text() {
        let mut tickets: Vec<TicketName> = [
            "00000000000000000002-9",
            "00000000000000000001-ffffffff-3",
            "00000000000000000001-10",
            "00000000000000000001-00000000-3",
        ]
        .iter()
        .map(|name| TicketName::parse(name).unwrap())
        .collect();
        let mut texts: Vec<String> = tickets.iter().map(ToString::to_string).collect();
        tickets.sort();
        texts.sort();
        assert_eq!(tickets.iter().map(ToString::to_string).collect::<Vec<_>>(), texts);
    }

    #[test]
    fn a_name_that_is_no_ticket_is_refused() {
        for name in ["", "abc", "1-2-3-4", "00000000000000000001-xyz-3", "00000000000000000001-0000000g-3", "-1", "1-"]
        {
            assert_eq!(TicketName::parse(name), None, "{name}");
        }
    }

    #[test]
    fn resource_names_are_checked() {
        for good in ["unity", "ios-simulator", "a", "9p"] {
            assert!(ResourceName::parse(good).is_ok(), "{good}");
        }
        for bad in ["", "-a", "A", "a_b", "short", "slot-1", "a.b", "a/b", &"a".repeat(33)] {
            assert!(ResourceName::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn holder_text_of_an_older_version_parses_without_a_start() {
        let old = HolderText::parse(b"pid 12 since 10:00:00: sh -c a\nb\n").unwrap();
        assert_eq!((old.pid, old.start, old.directory()), (12, None, None));
        let one_line = HolderText::parse(b"pid 12 since 10:00:00 in app: sleep 9").unwrap();
        assert_eq!((one_line.start, one_line.directory(), one_line.program()), (None, Some("app"), Some("sleep")));
        assert_eq!(HolderText::parse(b""), None);
        assert_eq!(HolderText::parse(b"pid x since"), None);
    }

    #[test]
    fn holder_text_keeps_one_line_and_cuts_a_long_command_at_a_character() {
        let command = format!("{}é tail", "x".repeat(119));
        let text = HolderText::format(1, "10:00:00", "a\nb", &command, 42, None);
        assert_eq!(text, format!("pid 1 since 10:00:00 in a b: {}\n42\n", "x".repeat(119)));
        let read = HolderText::parse(text.as_bytes()).unwrap();
        assert_eq!((read.start, read.program()), (Some(StartId(42)), Some("x".repeat(119).as_str())));
    }

    #[test]
    fn a_job_id_round_trips_with_and_without_a_start() {
        for text in ["0 1", "3 99 1700000000000000000"] {
            assert_eq!(JobId::parse(text).unwrap().to_string(), text);
        }
        for text in ["None", "", "0", "a b", "0 1 2 3", "0 1 x"] {
            assert_eq!(JobId::parse(text), None, "{text}");
        }
    }

    #[test]
    fn a_top_level_job_waits_for_everything_it_needs() {
        let nesting = Nesting { place: Place::Top, tree_hidden: false, ancestors_hold: held(&[]) };
        assert_eq!(
            Plan::of(&names(&["a", "b"]), &nesting),
            Plan::Supervise { slot: SlotNeed::Own, wait_for: names(&["a", "b"]), may_wait: true }
        );
    }

    #[test]
    fn a_nested_job_runs_at_once_unless_it_needs_a_resource_nobody_around_it_holds() {
        let shares = |list: &[&str]| Nesting { place: shared(), tree_hidden: false, ancestors_hold: held(list) };
        assert_eq!(Plan::of(&names(&[]), &shares(&[])), Plan::Exec);
        assert_eq!(Plan::of(&names(&["a"]), &shares(&["a"])), Plan::Exec);
        assert_eq!(
            Plan::of(&names(&["a"]), &shares(&[])),
            Plan::Supervise { slot: SlotNeed::Shared, wait_for: names(&["a"]), may_wait: true }
        );
    }

    #[test]
    fn a_nested_job_waits_for_a_second_resource_only_in_name_order() {
        let holds_b = Nesting { place: shared(), tree_hidden: false, ancestors_hold: held(&["b"]) };
        let waits = |needs: &[&str]| match Plan::of(&names(needs), &holds_b) {
            Plan::Supervise { wait_for, may_wait, .. } => (wait_for, may_wait),
            Plan::Exec => panic!("it needs a resource"),
        };
        assert_eq!(waits(&["b", "c"]), (names(&["c"]), true));
        // Another job can hold `a` and wait for `b`.
        assert_eq!(waits(&["a", "b"]), (names(&["a"]), false));
        assert_eq!(waits(&["a", "c"]), (names(&["a", "c"]), false));
    }

    #[test]
    fn a_nested_job_does_not_wait_when_the_job_around_it_may_hold_what_it_needs() {
        let ancestors_hold = AncestorResources { may_hold_more: true, ..AncestorResources::default() };
        let borrows = Nesting { place: Place::Borrows { lender: job(1) }, tree_hidden: false, ancestors_hold };
        assert_eq!(
            Plan::of(&names(&["a"]), &borrows),
            Plan::Supervise { slot: SlotNeed::OwnOrLoan(job(1)), wait_for: names(&["a"]), may_wait: false }
        );
    }
}
