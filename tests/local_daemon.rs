#![cfg(unix)]

//! The local session daemon is the only place a shell outlives the window.
//! These tests use a private socket and a private daemon thread, so they do
//! not touch the user's real `mytermd` or spawn a process per fixture.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use myterm::daemon::{self, DaemonHandle};
use myterm::ssh::client::{TermEvent, TermSink};

fn wait_until(mut check: impl FnMut() -> bool, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check()
}

fn next_event(rx: &mpsc::Receiver<TermEvent>, limit: Duration) -> Option<TermEvent> {
    rx.recv_timeout(limit).ok()
}

fn replay(rx: &mpsc::Receiver<TermEvent>, limit: Duration) -> Vec<u8> {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        match next_event(rx, until.saturating_duration_since(Instant::now())) {
            Some(TermEvent::Replay { data, .. }) => return data,
            Some(_) => continue,
            None => break,
        }
    }
    panic!("the daemon did not send a replay");
}

fn wait_for_text(rx: &mpsc::Receiver<TermEvent>, needle: &str, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    let mut seen = String::new();
    while Instant::now() < until {
        match next_event(rx, until.saturating_duration_since(Instant::now())) {
            Some(TermEvent::Data(bytes))
            | Some(TermEvent::Replay { data: bytes, .. })
            | Some(TermEvent::ReplayData(bytes)) => {
                seen.push_str(&String::from_utf8_lossy(&bytes));
                if seen.contains(needle) {
                    return true;
                }
            }
            Some(TermEvent::Closed { .. }) => break,
            None => break,
        }
    }
    false
}

fn wait_for_close(rx: &mpsc::Receiver<TermEvent>, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        match next_event(rx, until.saturating_duration_since(Instant::now())) {
            Some(TermEvent::Closed { .. }) => return true,
            Some(_) => continue,
            None => break,
        }
    }
    false
}

/// A view that stops reading must slow the shell down, not be mistaken for an
/// exited shell. The old daemon dropped the subscriber when its queue filled;
/// the UI then showed "shell exited" while the shell was still alive.
#[test]
fn a_slow_view_applies_backpressure_instead_of_closing() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let stop = Arc::new(AtomicBool::new(false));
    let server = {
        let socket = socket.clone();
        let stop = stop.clone();
        std::thread::spawn(move || daemon::serve_at(&socket, stop, None))
    };
    assert!(wait_until(
        || std::os::unix::net::UnixStream::connect(&socket).is_ok(),
        Duration::from_secs(5)
    ));

    let (sink, mut rx) = TermSink::bounded(1);
    let handle =
        DaemonHandle::attach_at(&socket, "slow-view", "/bin/sh", 80, 24, sink).expect("attach");
    handle.send(b"head -c 2000000 /dev/zero | tr '\\0' x; echo BACK\"PRESSURE-DONE\"\n".to_vec());

    // Let the shell fill the socket and the daemon's bounded queue while this
    // view deliberately does not drain.
    std::thread::sleep(Duration::from_millis(500));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut seen = String::new();
    let mut closed = false;
    while Instant::now() < deadline {
        match rx.try_recv() {
            Ok(TermEvent::Data(bytes))
            | Ok(TermEvent::Replay { data: bytes, .. })
            | Ok(TermEvent::ReplayData(bytes)) => {
                seen.push_str(&String::from_utf8_lossy(&bytes));
                if seen.contains("BACKPRESSURE-DONE") {
                    break;
                }
            }
            Ok(TermEvent::Closed { .. }) => {
                closed = true;
                break;
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                break;
            }
        }
    }
    assert!(!closed, "backpressure must not close the view");
    assert!(
        seen.len() > 1_000_000,
        "the test did not produce enough output to fill the queue"
    );
    assert!(
        seen.contains("BACKPRESSURE-DONE"),
        "the shell never resumed after the view drained"
    );

    handle.close();
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap().unwrap();
}

/// A worker that created a session but lost its pane must not leave the shell
/// running for the detach grace - unless a newer view already attached, in
/// which case that view owns the shell and must keep it.
#[test]
fn a_stale_creator_closes_only_an_unused_session() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let stop = Arc::new(AtomicBool::new(false));
    let server = {
        let socket = socket.clone();
        let stop = stop.clone();
        std::thread::spawn(move || daemon::serve_at(&socket, stop, None))
    };
    assert!(wait_until(
        || std::os::unix::net::UnixStream::connect(&socket).is_ok(),
        Duration::from_secs(5)
    ));

    // Nobody else is attached: the session must be closed, not left idle.
    // Observe the shell process itself, not a fixed sleep: the discard frame
    // may be handled at any point after `discard` returns.
    let (sink, _rx) = TermSink::bounded(4);
    let creator =
        DaemonHandle::attach_at(&socket, "unused", "/bin/sh", 80, 24, sink).expect("attach");
    assert!(creator.created());
    let pid_file = dir.path().join("shell.pid");
    creator.send(format!("echo $$ > '{}'\n", pid_file.display()).into_bytes());
    assert!(
        wait_until(|| pid_file.exists(), Duration::from_secs(5)),
        "the shell did not report its pid"
    );
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("pid file")
        .trim()
        .parse()
        .expect("pid");
    creator.discard();
    drop(creator);
    let alive = || {
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    };
    assert!(
        wait_until(|| !alive(), Duration::from_secs(5)),
        "discarding an unused session left its shell alive"
    );

    let (sink, _rx) = TermSink::bounded(4);
    let fresh =
        DaemonHandle::attach_at(&socket, "unused", "/bin/sh", 80, 24, sink).expect("reattach");
    assert!(
        fresh.created(),
        "the shell that exited must not be reattached"
    );
    fresh.close();
    drop(fresh);
    std::thread::sleep(Duration::from_millis(150));

    // A newer view attached before the stale creator discarded: the shell is
    // in use and must survive.
    let (sink, _rx) = TermSink::bounded(16);
    let old = DaemonHandle::attach_at(&socket, "reused", "/bin/sh", 80, 24, sink).expect("attach");
    assert!(old.created());
    let (tx, rx) = mpsc::channel();
    let sink = TermSink::new(move |event| {
        let _ = tx.send(event);
    });
    let new =
        DaemonHandle::attach_at(&socket, "reused", "/bin/sh", 80, 24, sink).expect("reattach");
    assert!(!new.created());
    old.discard();
    drop(old);
    new.send(b"echo still-$((6*7))\n".to_vec());
    assert!(
        wait_for_text(&rx, "still-42", Duration::from_secs(5)),
        "the stale creator closed a session a newer view was using"
    );
    new.close();
    drop(new);

    stop.store(true, Ordering::SeqCst);
    server.join().unwrap().unwrap();
}

#[test]
fn a_local_shell_survives_detach_and_replays_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let stop = Arc::new(AtomicBool::new(false));
    let server = {
        let socket = socket.clone();
        let stop = stop.clone();
        std::thread::spawn(move || daemon::serve_at(&socket, stop, None))
    };
    assert!(
        wait_until(
            || std::os::unix::net::UnixStream::connect(&socket).is_ok(),
            Duration::from_secs(5)
        ),
        "the private daemon did not start"
    );

    let (tx, rx) = mpsc::channel();
    let sink = TermSink::new(move |event| {
        let _ = tx.send(event);
    });
    let handle =
        DaemonHandle::attach_at(&socket, "test-session", "/bin/sh", 80, 24, sink).expect("attach");
    assert!(handle.created(), "the first attach must create the shell");
    let first_replay = replay(&rx, Duration::from_secs(5));
    assert!(!first_replay.windows(4).any(|window| window == b"echo"));

    handle.send(b"echo daemon-$((6*7))\n".to_vec());
    assert!(
        wait_for_text(&rx, "daemon-42", Duration::from_secs(5)),
        "the shell output did not reach the first view"
    );

    // DETACH is not CLOSE: the shell must still be there for the next view.
    handle.detach();
    drop(handle);
    std::thread::sleep(Duration::from_millis(150));

    let (tx, rx) = mpsc::channel();
    let sink = TermSink::new(move |event| {
        let _ = tx.send(event);
    });
    let handle = DaemonHandle::attach_at(&socket, "test-session", "/bin/sh", 100, 30, sink)
        .expect("reattach");
    assert!(
        !handle.created(),
        "a detached shell must be reused, not restarted"
    );
    let replayed = replay(&rx, Duration::from_secs(5));
    assert!(
        String::from_utf8_lossy(&replayed).contains("daemon-42"),
        "the reattached view did not receive the old screen"
    );

    handle.send(b"exit\n".to_vec());
    assert!(
        wait_for_close(&rx, Duration::from_secs(5)),
        "the shell's exit did not reach the reattached view"
    );
    drop(handle);

    stop.store(true, Ordering::SeqCst);
    server.join().unwrap().unwrap();
}
