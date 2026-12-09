//! The app's log: `%LOCALAPPDATA%\rogerroger\logs\app-YYYY-MM-DD.log` (UTC
//! dates), one `<UTC time> <text>` line per service line, state change, warning, error,
//! microphone open or fallback, model load, start, stop, settings save and panic. Never
//! transcripts, prompts, replies or spoken text: those are in the history. Files older than
//! [`KEEP_DAYS`] days are deleted when the log starts.
//!
//! [`write`] never blocks and never fails: lines go through a bounded queue to a writer thread,
//! and are dropped when the queue is full, the log isn't started or the file can't be written.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, SystemTime};

use crate::{paths, util};

/// Days of log files kept, today included.
pub const KEEP_DAYS: u64 = 7;
/// Lines waiting for the writer thread; more are dropped.
const QUEUE: usize = 512;
/// How long a panic waits for its line to reach the file.
const PANIC_FLUSH: Duration = Duration::from_millis(500);

enum Msg {
    Line(String),
    /// Answered once every line queued before it is written.
    Flush(SyncSender<()>),
}

static QUEUE_TX: OnceLock<SyncSender<Msg>> = OnceLock::new();

/// Starts the log in [`paths::logs_dir`]: the writer thread (which first deletes old files) and
/// a panic hook. Later calls do nothing; until the first, [`write`] does nothing.
pub fn start() {
    QUEUE_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let dir = paths::logs_dir();
        // A failed spawn drops `rx`: every line is then dropped.
        let _ = std::thread::Builder::new()
            .name("log".into())
            .spawn(move || writer(&dir, rx));
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            write(&panic_line(info));
            flush(PANIC_FLUSH);
            previous(info);
        }));
        tx
    });
}

/// Queues `text` (one line; line breaks become spaces) with the current time. Returns at once.
/// Callers never pass transcripts, prompts, replies or spoken text.
pub fn write(text: &str) {
    if let Some(tx) = QUEUE_TX.get() {
        let _ = tx.try_send(Msg::Line(stamped(&util::utc_iso(), text)));
    }
}

/// Waits up to `max` until every line written so far is in the file (app exit, panics).
pub fn flush(max: Duration) {
    let Some(tx) = QUEUE_TX.get() else { return };
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    if tx.try_send(Msg::Flush(done_tx)).is_ok() {
        let _ = done_rx.recv_timeout(max);
    }
}

/// `panic in thread 'engine' at src\pipeline.rs:10:5`, plus the message when it is a string
/// literal. A formatted message is left out: it can quote any text (a slicing panic quotes the
/// string it cut).
fn panic_line(info: &std::panic::PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let mut line = format!("panic in thread '{}'", thread.name().unwrap_or("unnamed"));
    if let Some(at) = info.location() {
        line.push_str(&format!(" at {at}"));
    }
    if let Some(literal) = info.payload().downcast_ref::<&'static str>() {
        line.push_str(&format!(": {literal}"));
    }
    line
}

/// `<time> <text>`, with `text` on one line.
fn stamped(time: &str, text: &str) -> String {
    format!("{time} {}", text.replace(['\r', '\n'], " "))
}

fn file_name(date: &str) -> String {
    format!("app-{date}.log")
}

/// The writer thread: deletes old files, then appends every queued line to its day's file.
fn writer(dir: &Path, rx: Receiver<Msg>) {
    let keep_from = util::utc_date(SystemTime::now() - Duration::from_secs((KEEP_DAYS - 1) * 86_400));
    prune_in(dir, &keep_from);
    let mut open = None;
    for msg in rx {
        match msg {
            Msg::Line(line) => append(dir, &mut open, &line),
            Msg::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Appends `line` (starting with its ISO date) to `dir\app-<date>.log`, keeping the file open
/// until the date changes. A failure drops the line and reopens the file for the next one.
fn append(dir: &Path, open: &mut Option<(String, File)>, line: &str) {
    let date = line.get(..10).unwrap_or_default();
    if open.as_ref().is_none_or(|(d, _)| d != date) {
        *open = std::fs::create_dir_all(dir)
            .and_then(|()| OpenOptions::new().create(true).append(true).open(dir.join(file_name(date))))
            .ok()
            .map(|f| (date.to_string(), f));
    }
    if let Some((_, file)) = open
        && writeln!(file, "{line}").is_err()
    {
        *open = None;
    }
}

/// Deletes the `app-YYYY-MM-DD.log` files in `dir` dated before `keep_from` (`YYYY-MM-DD`).
/// Other files are left alone; errors are ignored. Returns how many were deleted.
fn prune_in(dir: &Path, keep_from: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut deleted = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(date) = name.to_str().and_then(|n| n.strip_prefix("app-")?.strip_suffix(".log")) else {
            continue;
        };
        if is_date(date) && date < keep_from && std::fs::remove_file(entry.path()).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

/// Exactly `YYYY-MM-DD` (digits and dashes).
fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b.iter()
            .enumerate()
            .all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("roger-test-applog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut left: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        left
    }

    #[test]
    fn prune_keeps_seven_days_and_other_files() {
        let dir = temp_dir("prune");
        for name in [
            "app-2026-11-03.log",
            "app-2026-11-04.log",
            "app-2026-11-10.log",
            "app-2025-12-31.log",
            "app.log",
            "app-2026-1-01.log",
            "app-2026-11-01.log.tmp",
            "notes.txt",
        ] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        // Today 2026-11-10: seven days are 11-04 to 11-10.
        let keep_from = util::utc_date(
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_794_268_800 - (KEEP_DAYS - 1) * 86_400),
        );
        assert_eq!(keep_from, "2026-11-04");
        assert_eq!(prune_in(&dir, &keep_from), 2);
        assert_eq!(
            names(&dir),
            ["app-2026-1-01.log", "app-2026-11-01.log.tmp", "app-2026-11-04.log", "app-2026-11-10.log", "app.log", "notes.txt"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
        // No logs folder yet: nothing to do.
        assert_eq!(prune_in(&dir, &keep_from), 0);
    }

    #[test]
    fn lines_go_to_their_day_file_on_one_line_each() {
        let dir = temp_dir("append").join("logs");
        let mut open = None;
        append(&dir, &mut open, &stamped("2026-11-09T23:59:59.900Z", "state: listening"));
        append(&dir, &mut open, &stamped("2026-11-10T00:00:00.100Z", "warning: two\nlines"));
        append(&dir, &mut open, &stamped("2026-11-10T00:00:01.000Z", "state: capturing"));
        assert_eq!(names(&dir), ["app-2026-11-09.log", "app-2026-11-10.log"]);
        let day = std::fs::read_to_string(dir.join("app-2026-11-10.log")).unwrap();
        assert_eq!(
            day,
            "2026-11-10T00:00:00.100Z warning: two lines\n2026-11-10T00:00:01.000Z state: capturing\n"
        );
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn dates_are_exact() {
        assert!(is_date("2026-11-10"));
        assert!(!is_date("2026-1-10"));
        assert!(!is_date("2026/11/10"));
        assert!(!is_date("2026-11-1x"));
    }
}
