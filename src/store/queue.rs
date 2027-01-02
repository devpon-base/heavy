//! Tickets: one locked file per waiter and queue, named so that names sort in arrival order.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{Store, make_private_directory};
use crate::model::{JobId, QueueId, TicketName};
use crate::policy::{QueueView, TicketView};
use crate::sys;

/// A draft this old belongs to a process that died before it named its ticket. A live writer of any version
/// locks its draft at once, so a younger one is left alone.
const ABANDONED_DRAFT: Duration = Duration::from_secs(60);

/// A waiter's place in a queue. The owner holds the file's lock for as long as it waits, so a ticket whose
/// lock anyone can take belongs to a waiter that died.
pub struct Ticket {
    pub name: TicketName,
    path: PathBuf,
    _lock: File,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // Unlinked before the lock is released, so no other waiter sees a ticket without an owner.
        let _ = fs::remove_file(&self.path);
    }
}

/// How much of a queue a look needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    /// The first live ticket.
    Head,
    /// The first live ticket, then every later name without a check of its owner.
    Names,
    /// Every live ticket.
    Live,
}

impl Store {
    /// Puts a ticket into `queue`. It is locked before it gets its name, so no other waiter can mistake a new
    /// ticket for a dead one.
    pub fn publish(&self, queue: &QueueId, name: TicketName, lender: Option<JobId>) -> io::Result<Ticket> {
        let directory = self.queue_path(queue);
        make_private_directory(&directory)?;
        let draft = directory.join(format!(".{name}"));
        let path = directory.join(name.to_string());
        let mut lock = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&draft)?;
        // A strict umask would hide the ticket from its own owner, which would then never find itself first.
        lock.set_permissions(fs::Permissions::from_mode(0o600))?;
        let text = lender.map_or("None".to_owned(), |lender| lender.to_string());
        let published =
            sys::lock(&lock).and_then(|()| lock.write_all(text.as_bytes())).and_then(|()| fs::rename(&draft, &path));
        if let Err(error) = published {
            let _ = fs::remove_file(&draft);
            return Err(error);
        }
        Ok(Ticket { name, path, _lock: lock })
    }

    /// The tickets of live waiters that are not suspended, oldest first. Tickets of dead waiters are deleted
    /// on the way. A suspended waiter keeps its ticket, but the others do not wait for it.
    pub fn queue_view(&self, queue: &QueueId, depth: Depth, read_lenders: bool) -> QueueView {
        let directory = self.queue_path(queue);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return QueueView::Listed(Vec::new()),
            Err(_) => return QueueView::Denied,
        };
        let mut names = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { return QueueView::Denied };
            let file_name = entry.file_name();
            let Some(text) = file_name.to_str() else { continue };
            match TicketName::parse(text) {
                Some(name) => names.push(name),
                None if text.strip_prefix('.').and_then(TicketName::parse).is_some() => {
                    remove_abandoned_draft(&entry.path());
                }
                None => {}
            }
        }
        names.sort();
        let mut live = Vec::new();
        for (index, name) in names.iter().enumerate() {
            match check(&directory.join(name.to_string()), read_lenders) {
                Owner::Gone => continue,
                // What could be seen stands. With nothing seen, the first waiter may be the hidden one.
                Owner::Hidden if live.is_empty() => return QueueView::Denied,
                Owner::Hidden => break,
                Owner::Waits { .. } if sys::is_suspended(name.pid) => continue,
                Owner::Waits { lender } => live.push(TicketView { name: name.clone(), lender }),
            }
            match depth {
                Depth::Live => {}
                Depth::Head => break,
                Depth::Names => {
                    live.extend(names[index + 1..].iter().map(|name| TicketView { name: name.clone(), lender: None }));
                    break;
                }
            }
        }
        QueueView::Listed(live)
    }
}

enum Owner {
    Waits {
        lender: Option<JobId>,
    },
    /// Dead or withdrawn. Its ticket is deleted, if it was still there.
    Gone,
    /// A sandbox or the file's mode denies the look.
    Hidden,
}

fn check(path: &Path, read_lender: bool) -> Owner {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Owner::Gone,
        Err(_) => return Owner::Hidden,
    };
    match sys::try_lock(&file) {
        Ok(true) => {
            // No process publishes one name twice, so this cannot delete a newer ticket.
            let _ = fs::remove_file(path);
            Owner::Gone
        }
        Ok(false) => {
            let mut text = String::new();
            if read_lender {
                let _ = file.read_to_string(&mut text);
            }
            Owner::Waits { lender: JobId::parse(text.trim()) }
        }
        Err(_) => Owner::Hidden,
    }
}

fn remove_abandoned_draft(path: &Path) {
    let is_old = |file: &File| {
        let modified = file.metadata().and_then(|metadata| metadata.modified()).ok();
        modified
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > ABANDONED_DRAFT)
    };
    let Ok(file) = File::open(path) else { return };
    if is_old(&file) && matches!(sys::try_lock(&file), Ok(true)) {
        // Its owner may have named it between the listing and the lock, and then this path is gone or reused.
        let still_there = match (file.metadata(), fs::metadata(path)) {
            (Ok(locked), Ok(named)) => (locked.dev(), locked.ino()) == (named.dev(), named.ino()),
            _ => false,
        };
        if still_there {
            let _ = fs::remove_file(path);
        }
    }
}
