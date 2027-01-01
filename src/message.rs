//! Messages to the user on stderr. A message must never lose or hold up a job.

use std::io::Write;
use std::sync::mpsc;
use std::time::Duration;

const MESSAGE_WAIT: Duration = Duration::from_millis(500);

/// Tells the user, unless nobody reads stderr.
pub fn say(message: &str) {
    let line = format!("heavy: {message}\n").into_bytes();
    let (done, finished) = mpsc::channel();
    // A write to a full pipe blocks, so it gets a thread, which ends with this process.
    let writer = std::thread::Builder::new().spawn(move || {
        let _ = std::io::stderr().write_all(&line);
        let _ = done.send(());
    });
    if writer.is_ok() {
        let _ = finished.recv_timeout(MESSAGE_WAIT);
    }
}

/// Prints what a command was asked for. A reader that left, as `head` does, is no error.
pub fn show(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}
