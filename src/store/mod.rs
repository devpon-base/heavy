//! The files of `HEAVY_DIR`: slot, loan and resource locks, and the tickets of waiters. Nothing else touches them.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::config::Layout;
use crate::model::{DirKey, HolderText, JobId, Lane, QueueId, ResourceName, SlotIndex};
use crate::policy::SlotState;
use crate::sys;

mod queue;
mod view;

pub use queue::{Depth, Ticket};
pub use view::{Observer, epoch_seconds};

pub const LOG_NAME: &str = "log.jsonl";

pub struct Store {
    directory: PathBuf,
    pub layout: Layout,
}

/// What one look at a lock file shows, without taking the lock for longer than the look.
#[derive(Debug, PartialEq, Eq)]
pub enum LockState {
    Free,
    /// The text is `None` while the holder has written none, as a holder of an older version never does
    /// for a resource.
    Held(Option<HolderText>),
    Denied,
}

impl Store {
    pub fn new(directory: PathBuf, layout: Layout) -> Self {
        Self { directory, layout }
    }

    /// Makes the directory and the queue of each lane, for this user only.
    pub fn prepare(&self) -> io::Result<()> {
        make_private_directory(&self.directory)?;
        Lane::BOTH.iter().try_for_each(|lane| make_private_directory(&self.queue_path(&QueueId::Lane(*lane))))
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn slot_path(&self, slot: SlotIndex) -> PathBuf {
        self.directory.join(format!("slot-{slot}.lock"))
    }

    /// The lock of the nested job that borrows the slot from its holder.
    pub fn loan_path(&self, slot: SlotIndex) -> PathBuf {
        self.directory.join(format!("slot-{slot}.lock.loan"))
    }

    /// The file whose lock lets one extra job start at a time, and whose text says when the last one did.
    /// No resource can have this name.
    pub fn extras_path(&self) -> PathBuf {
        self.directory.join("slot-extra.lock")
    }

    /// When the last job in an extra slot started, in seconds since the epoch.
    pub fn last_extra_start(&self) -> Option<f64> {
        let text = fs::read_to_string(self.extras_path()).ok()?;
        Some(text.trim().parse::<u64>().ok()? as f64 / 1e9)
    }

    pub fn resource_path(&self, name: &ResourceName) -> PathBuf {
        self.directory.join(format!("{name}.lock"))
    }

    pub fn queue_path(&self, queue: &QueueId) -> PathBuf {
        self.directory.join(match queue {
            QueueId::Lane(lane) => match self.layout.queue_of(*lane) {
                Lane::Normal => "queue".to_owned(),
                Lane::Short => "queue-short".to_owned(),
            },
            QueueId::Resource(name) => format!("queue-{name}"),
        })
    }

    pub fn log_path(&self) -> PathBuf {
        self.directory.join(LOG_NAME)
    }

    /// Looks at a lock without creating its file. A missing file is a free lock.
    pub fn lock_state(&self, path: &Path) -> LockState {
        // Not blocking: opening a named pipe for reading would wait for a writer.
        let mut file = match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return LockState::Free,
            Err(_) => return LockState::Denied,
        };
        match sys::is_unlocked(&file) {
            Ok(true) => LockState::Free,
            Ok(false) => {
                let mut text = Vec::new();
                let _ = file.read_to_end(&mut text);
                LockState::Held(HolderText::parse(&text))
            }
            Err(_) => LockState::Denied,
        }
    }

    /// The job whose `heavy` holds the lock at `path`, a slot's own or its loan. Text alone proves nothing:
    /// a killed holder leaves its text behind.
    pub fn job_at(&self, slot: SlotIndex, path: &Path) -> Option<JobId> {
        match self.lock_state(path) {
            LockState::Held(Some(text)) if sys::is_alive(text.pid) => {
                Some(JobId { slot, pid: text.pid, start: text.start })
            }
            _ => None,
        }
    }

    pub fn slot_state(&self, slot: SlotIndex) -> SlotState {
        match self.lock_state(&self.slot_path(slot)) {
            LockState::Free => SlotState::Free,
            LockState::Denied => SlotState::Denied,
            LockState::Held(text) => {
                let text = text.filter(|text| sys::is_alive(text.pid));
                SlotState::Busy {
                    job: text.as_ref().map(|text| JobId { slot, pid: text.pid, start: text.start }),
                    dir: text.as_ref().and_then(HolderText::directory).map(|name| DirKey::of(name.as_bytes())),
                    demand: text.as_ref().and_then(|text| text.demand),
                }
            }
        }
    }

    /// Takes the lock at `path` when it is free, creating the file. `None` when another process holds it.
    pub fn take(&self, path: &Path) -> io::Result<Option<File>> {
        let file = sys::open_own(OpenOptions::new().read(true).write(true), path)?;
        Ok(sys::try_lock(&file)?.then_some(file))
    }

    /// The loan of the slot of `lender`, or `None` when its job ended or another nested job has the loan.
    pub fn borrow(&self, lender: JobId) -> Option<File> {
        let path = self.loan_path(lender.slot);
        let file = self.take(&path).ok()??;
        // The holder of a slot replaces the loan file, so the lock just taken can be of a file no longer there.
        let same_file = match (file.metadata(), fs::metadata(&path)) {
            (Ok(locked), Ok(named)) => (locked.dev(), locked.ino()) == (named.dev(), named.ino()),
            _ => false,
        };
        (same_file && self.job_at(lender.slot, &self.slot_path(lender.slot)) == Some(lender)).then_some(file)
    }

    /// A new loan file for a new holder of the slot: a process that a former borrower left running can hold
    /// the old one. The holder makes it, because a stricter sandbox around a borrower can deny new files, and
    /// by renaming, so where this sandbox denies them too the old file stays.
    pub fn renew_loan(&self, slot: SlotIndex) {
        let draft = self.directory.join(format!("slot-{slot}.lock.loan.draft"));
        if sys::open_own(OpenOptions::new().read(true).write(true), &draft).is_ok() {
            let _ = fs::rename(&draft, self.loan_path(slot));
        }
    }

    /// The resources that have a lock file or a queue here, and `known`. The flag is false where the directory cannot be
    /// listed, so others can exist.
    pub fn resource_names(&self, known: impl Iterator<Item = ResourceName>) -> (BTreeSet<ResourceName>, bool) {
        let mut names: BTreeSet<ResourceName> = known.collect();
        let entries = fs::read_dir(&self.directory);
        let is_complete = entries.is_ok();
        for entry in entries.into_iter().flatten().flatten() {
            let name = entry.file_name();
            names.extend(
                name.to_str()
                    .and_then(|name| name.strip_suffix(".lock").or_else(|| name.strip_prefix("queue-")))
                    .and_then(|name| ResourceName::parse(name).ok()),
            );
        }
        (names, is_complete)
    }
}

/// Replaces what the last holder wrote with `text`, and gives what it left: a holder that was killed never
/// cleared its text.
pub fn write_holder(lock: &File, text: &str) -> io::Result<Option<HolderText>> {
    let mut left = Vec::new();
    let mut at = 0;
    let mut buffer = [0u8; 1024];
    while let Ok(read @ 1..) = lock.read_at(&mut buffer, at) {
        left.extend_from_slice(&buffer[..read]);
        at += read as u64;
    }
    lock.set_len(0)?;
    lock.write_all_at(text.as_bytes(), 0)?;
    Ok(HolderText::parse(&left))
}

/// Writes over the holder's own text with one of the same length, so nobody finds the slot without a name meanwhile.
pub fn rewrite_holder(lock: &File, text: &str) {
    let _ = lock.write_all_at(text.as_bytes(), 0);
}

/// Notes the start of a job in an extra slot, under the lock of `extras_path`. The text has one length, so a
/// reader never sees part of an older, longer one.
pub fn write_extra_start(lock: &File, start_ns: u64) {
    let _ = lock.write_all_at(format!("{start_ns:020}\n").as_bytes(), 0);
}

/// Clears the holder's text, so the next holder does not take this job for a killed one.
pub fn clear_holder(lock: &File) {
    let _ = lock.set_len(0);
}

fn make_private_directory(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|parent| !parent.exists()) {
        fs::create_dir_all(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(path) {
        // A strict umask would leave the directory closed to its own user.
        Ok(()) => fs::set_permissions(path, fs::Permissions::from_mode(0o700)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}
