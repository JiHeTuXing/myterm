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

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How many distinct files may wait at once. There are only a handful in
/// practice (config, sessions, layout, history); the rest is headroom.
const MAX_PENDING: usize = 64;

#[derive(Debug)]
struct Job {
    path: PathBuf,
    bytes: Vec<u8>,
    label: &'static str,
}

#[derive(Debug, Default)]
struct State {
    queue: VecDeque<Job>,
    active: Option<PathBuf>,
    error: Option<(PathBuf, String)>,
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
pub fn submit(path: PathBuf, bytes: Vec<u8>, label: &'static str) {
    let writer = writer();
    let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(job) = state.queue.iter_mut().find(|job| job.path == path) {
        // A newer snapshot wins. The writer has not started this one yet, so
        // replacing both fields is safe.
        job.bytes = bytes;
        job.label = label;
        writer.wake.notify_one();
        return;
    }
    if state.queue.len() >= MAX_PENDING {
        if let Some(dropped) = state.queue.pop_front() {
            log::warn!(
                "persistence queue full; dropping the oldest snapshot for {}",
                dropped.path.display()
            );
        }
    }
    state.queue.push_back(Job { path, bytes, label });
    writer.wake.notify_one();
}

/// Wait until the writer has finished a particular path.
///
/// Tests share one writer, so waiting for the whole queue let an unrelated
/// test's snapshot decide whether this one timed out.
pub fn flush_path(path: &std::path::Path, limit: Duration) -> bool {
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
pub fn take_error() -> Option<(PathBuf, String)> {
    writer()
        .state
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .error
        .take()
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
        if let Err(err) = crate::config::atomic_write(&job.path, &job.bytes) {
            let message = format!("{}: {err}", job.path.display());
            log::warn!("saving {}: {err}", job.label);
            let mut state = writer.state.lock().unwrap_or_else(|err| err.into_inner());
            state.error = Some((job.path.clone(), message));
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
        assert!(flush(Duration::from_secs(2)));
        assert_eq!(std::fs::read(path).unwrap(), b"new");
    }

    #[test]
    fn a_failed_write_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("is-a-directory");
        std::fs::create_dir(&path).unwrap();
        submit(path, b"value".to_vec(), "test");
        assert!(flush(Duration::from_secs(2)));
        assert!(take_error().is_some(), "the write failure was not reported");
        assert!(take_error().is_none(), "the error was reported twice");
    }

    #[test]
    fn flush_waits_for_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two");
        submit(path.clone(), b"value".to_vec(), "test");
        assert!(flush(Duration::from_secs(2)));
        assert_eq!(std::fs::read(path).unwrap(), b"value");
    }
}
