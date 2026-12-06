//! Background persistence for the files the UI writes regularly.
//!
//! `atomic_write` calls `sync_all`; on a slow or failing home directory that
//! call can park the UI thread forever. Layout, history and settings must not
//! decide whether the window still answers. They are serialized by the caller
//! (which is cheap and keeps secrets on the UI side) and written here by one
//! thread.
//!
//! The queue is bounded and coalesces by path: a drag that marks settings dirty
//! repeatedly only leaves the newest snapshot behind. Enqueue never blocks the
//! UI. If the queue is full the oldest pending snapshot is dropped; the next
//! save of that path replaces it, and the failure is reported through the log.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How many distinct files may wait at once. There are only a handful in
/// practice (config, sessions, layout, history); the rest is headroom.
const MAX_PENDING: usize = 64;

/// The on-disk state a checked write is allowed to replace.
#[derive(Debug, Clone)]
pub enum Expected {
    Unknown,
    Missing,
    Bytes(Vec<u8>),
}

#[derive(Debug)]
struct Job {
    path: PathBuf,
    bytes: Vec<u8>,
    label: &'static str,
    expected: Expected,
}

#[derive(Debug, Default)]
struct State {
    queue: VecDeque<Job>,
    active: Option<PathBuf>,
    /// Every failed or dropped snapshot, not just the last one. One entry
    /// per path: a disk that keeps failing on `history.toml` must not push a
    /// different file's error out of the list.
    errors: VecDeque<(PathBuf, String)>,
    /// Paths whose transition is in progress. Submissions for these paths are
    /// refused rather than queued: the bytes were produced for the old format
    /// and writing them after the transition would roll it back.
    held: HashMap<PathBuf, usize>,
    /// The source generation this writer knows for a path. An external
    /// replacement is refused instead of overwritten; a direct write records
    /// itself so the next queued snapshot does not mistake it for one.
    known: HashMap<PathBuf, Expected>,
    /// Paths whose checked write was refused because the file changed.
    conflicts: Vec<PathBuf>,
}

struct Writer {
    state: Mutex<State>,
    wake: Condvar,
}

static WRITER: OnceLock<&'static Writer> = OnceLock::new();

fn writer() -> &'static Writer {
    WRITER.get_or_init(|| {
        let writer: &'static Writer = Box::leak(Box::new(Writer {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
        }));
        std::thread::Builder::new()
            .name("myterm-persist".into())
            .spawn(move || run(writer))
            .expect("starting the persistence thread");
        writer
    })
}

/// Queue a file for the writer. Never blocks on disk I/O.
///
/// Returns false when the path is inside a [`Hold`]. The caller must keep its
/// dirty flag set; this snapshot belongs to the old format and must not land.
pub fn submit(path: PathBuf, bytes: Vec<u8>, label: &'static str) -> bool {
    submit_checked(path, bytes, label, Expected::Unknown)
}

/// Queue a checked snapshot. `expected` is only used on the first write for a
/// path; after this writer has written the file, its own last known bytes are
/// the expected source (a queued newer snapshot replaces those, not the
/// Store's older baseline).
pub fn submit_checked(
    path: PathBuf,
    bytes: Vec<u8>,
    label: &'static str,
    expected: Expected,
) -> bool {
    let writer = writer();
    let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
    if state.held.get(&path).is_some_and(|count| *count > 0) {
        return false;
    }
    if let Some(job) = state.queue.iter_mut().find(|job| job.path == path) {
        // A newer snapshot wins. The writer has not started this one yet, so
        // replacing both fields is safe. Keep the original expected source:
        // the writer's own `known` bytes take over after a successful write.
        job.bytes = bytes;
        job.label = label;
        writer.wake.notify_one();
        return true;
    }
    if state.queue.len() >= MAX_PENDING {
        if let Some(dropped) = state.queue.pop_front() {
            log::warn!(
                "persistence queue full; dropping the oldest snapshot for {}",
                dropped.path.display()
            );
            record_error(
                &mut state.errors,
                dropped.path,
                "persistence queue was full; the oldest snapshot was dropped".into(),
            );
        }
    }
    state.queue.push_back(Job {
        path,
        bytes,
        label,
        expected,
    });
    writer.wake.notify_one();
    true
}

/// Record bytes written directly (not by this writer), so a later queued
/// snapshot has the correct source generation.
pub fn note_written(path: PathBuf, bytes: Vec<u8>) {
    let writer = writer();
    writer
        .state
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .known
        .insert(path, Expected::Bytes(bytes));
}

/// Align the writer's source generation with a file a Store just read.
pub fn note_source(path: PathBuf, bytes: Option<Vec<u8>>) {
    let writer = writer();
    let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
    state.known.insert(
        path,
        match bytes {
            Some(bytes) => Expected::Bytes(bytes),
            None => Expected::Missing,
        },
    );
}

/// Last known source generation for `path`.
pub fn last_written(path: &Path) -> Option<Expected> {
    writer()
        .state
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .known
        .get(path)
        .cloned()
}

/// Whether `path` still matches the writer's known generation. `None` means
/// this process has no baseline; an I/O error means it could not be checked
/// and must not be turned into a permanent conflict.
pub fn matches_known(path: &Path) -> Option<std::io::Result<bool>> {
    let expected = last_written(path)?;
    Some(match expected {
        Expected::Bytes(expected) => match std::fs::read(path) {
            Ok(actual) => Ok(actual == expected),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        },
        Expected::Missing => match std::fs::symlink_metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Ok(_) => Ok(false),
            Err(err) => Err(err),
        },
        Expected::Unknown => Ok(true),
    })
}

enum SourceCheck {
    Match,
    Changed,
    Unreadable,
}

fn check_source(path: &Path, expected: &Expected) -> SourceCheck {
    match expected {
        Expected::Unknown => SourceCheck::Match,
        Expected::Missing => match std::fs::symlink_metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => SourceCheck::Match,
            Ok(_) => SourceCheck::Changed,
            Err(_) => SourceCheck::Unreadable,
        },
        Expected::Bytes(expected) => match std::fs::read(path) {
            Ok(actual) if &actual == expected => SourceCheck::Match,
            Ok(_) => SourceCheck::Changed,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => SourceCheck::Changed,
            Err(_) => SourceCheck::Unreadable,
        },
    }
}

/// Record a conflict detected by a direct writer (for example history
/// rotation). The UI turns it into a frozen Store on its next frame.
pub fn report_conflict(path: PathBuf) {
    let writer = writer();
    writer
        .state
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .conflicts
        .push(path);
}

/// Paths whose checked write was refused. The UI turns these into a frozen
/// Store instead of retrying the same overwrite.
pub fn take_conflicts() -> Vec<PathBuf> {
    let writer = writer();
    let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
    let mut out = Vec::new();
    for path in state.conflicts.drain(..) {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Keep submissions for `paths` out of the writer until the guard is dropped.
///
/// A vault transition uses this to separate the last old-format write from
/// the new file. The guard must be taken before the prepare thread flushes:
/// anything submitted after the flush would otherwise be able to land after
/// the encrypted replacement.
pub struct Hold {
    paths: Vec<PathBuf>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let writer = writer();
        let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
        for path in &self.paths {
            if let Some(count) = state.held.get_mut(path) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.held.remove(path);
                }
            }
        }
    }
}

pub fn hold(paths: Vec<PathBuf>) -> Hold {
    let writer = writer();
    let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
    for path in &paths {
        *state.held.entry(path.clone()).or_default() += 1;
    }
    Hold { paths }
}

fn record_error(
    errors: &mut VecDeque<(PathBuf, String)>,
    path: PathBuf,
    message: String,
) {
    if let Some(existing) = errors.iter_mut().find(|(known, _)| *known == path) {
        existing.1 = message;
        return;
    }
    errors.push_back((path, message));
    if errors.len() > 16 {
        errors.pop_front();
    }
}

/// Wait until the writer has finished a particular path.
///
/// Tests share one writer, so waiting for the whole queue let an unrelated
/// test's snapshot decide whether this one timed out.
pub fn flush_path(path: &Path, limit: Duration) -> bool {
    let writer = writer();
    let deadline = Instant::now() + limit;
    let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
    loop {
        let pending = state.active.as_deref() == Some(path)
            || state.queue.iter().any(|job| job.path == path);
        if !pending {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let (next, _) = writer
            .wake
            .wait_timeout(state, deadline.saturating_duration_since(now))
            .unwrap_or_else(|err| err.into_inner());
        state = next;
    }
}

/// Wait until every queued write has finished, or `limit` expires.
///
/// Used on exit and by tests. Returns false on timeout; the caller can then
/// exit anyway rather than let a bad disk hold the window open.
pub fn flush(limit: Duration) -> bool {
    let writer = writer();
    let deadline = Instant::now() + limit;
    let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
    loop {
        if state.queue.is_empty() && state.active.is_none() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let (next, _) = writer
            .wake
            .wait_timeout(state, deadline.saturating_duration_since(now))
            .unwrap_or_else(|err| err.into_inner());
        state = next;
    }
}

/// Take the last write error, if any, and clear it.
///
/// The UI polls this on its normal frame path; a failure to persist settings
/// must be visible instead of only appearing in the journal.
pub fn take_errors() -> Vec<(PathBuf, String)> {
    writer()
        .state
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .errors
        .drain(..)
        .collect()
}

/// The oldest error, for callers that only need one (mostly tests).
///
/// Pops exactly one entry. Draining the whole list returned the first item
/// while silently discarding the others.
pub fn take_error() -> Option<(PathBuf, String)> {
    writer()
        .state
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .errors
        .pop_front()
}

fn run(writer: &'static Writer) {
    loop {
        let job = {
            let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
            loop {
                if let Some(job) = state.queue.pop_front() {
                    state.active = Some(job.path.clone());
                    break job;
                }
                state = writer
                    .wake
                    .wait(state)
                    .unwrap_or_else(|err| err.into_inner());
            }
        };
        let expected = {
            let state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
            state
                .known
                .get(&job.path)
                .cloned()
                .unwrap_or_else(|| job.expected.clone())
        };
        let check = check_source(&job.path, &expected);
        if matches!(check, SourceCheck::Unreadable) {
            let message =
                format!("{}: could not verify the file before saving", job.path.display());
            log::warn!("{message}");
            let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
            record_error(&mut state.errors, job.path.clone(), message);
        } else if matches!(check, SourceCheck::Changed) {
            log::warn!("refusing to overwrite {} because it changed on disk", job.path.display());
            let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
            state.conflicts.push(job.path.clone());
            record_error(
                &mut state.errors,
                job.path.clone(),
                format!("{}: file changed on disk", job.path.display()),
            );
        } else if let Err(err) = crate::config::atomic_write(&job.path, &job.bytes) {
            let message = format!("{}: {err}", job.path.display());
            log::warn!("saving {}: {err}", job.label);
            let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
            record_error(&mut state.errors, job.path.clone(), message);
        } else {
            let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
            state
                .known
                .insert(job.path.clone(), Expected::Bytes(job.bytes.clone()));
        }
        {
            let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
            state.active = None;
        }
        writer.wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_snapshot_for_a_path_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one");
        submit(path.clone(), b"old".to_vec(), "test");
        submit(path.clone(), b"new".to_vec(), "test");
        assert!(flush(Duration::from_secs(10)));
        assert_eq!(std::fs::read(path).unwrap(), b"new");
    }

    #[test]
    fn write_failures_are_reported_once_per_path() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first-is-a-directory");
        let second = dir.path().join("second-is-a-directory");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        // Repeat one path enough to have evicted the other under the old
        // 16-event ring.
        for _ in 0..20 {
            submit(first.clone(), b"one".to_vec(), "test");
            assert!(flush(Duration::from_secs(10)));
        }
        submit(second.clone(), b"two".to_vec(), "test");
        assert!(flush(Duration::from_secs(10)));
        let errors = take_errors();
        assert!(errors.iter().any(|(path, _)| *path == first));
        assert!(errors.iter().any(|(path, _)| *path == second));
        assert!(take_error().is_none(), "an error was reported twice");
    }

    #[test]
    fn a_held_path_refuses_a_stale_snapshot_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held");
        let hold = hold(vec![path.clone()]);
        assert!(!submit(path.clone(), b"old".to_vec(), "test"));
        drop(hold);
        assert!(submit(path.clone(), b"new".to_vec(), "test"));
        assert!(flush(Duration::from_secs(10)));
        assert_eq!(std::fs::read(path).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_expectation_does_not_replace_a_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("link");
        std::os::unix::fs::symlink("missing-target", &path).unwrap();
        note_source(path.clone(), None);
        assert!(submit(path.clone(), b"data".to_vec(), "test"));
        assert!(flush(Duration::from_secs(10)));
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!dir.path().join("missing-target").exists());
        let conflicts = take_conflicts();
        assert!(conflicts.iter().any(|conflict| conflict == &path));
    }

    #[test]
    fn flush_waits_for_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two");
        submit(path.clone(), b"value".to_vec(), "test");
        assert!(flush(Duration::from_secs(10)));
        assert_eq!(std::fs::read(path).unwrap(), b"value");
    }
}
