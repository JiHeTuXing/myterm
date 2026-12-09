#![cfg(target_os = "linux")]

#[path = "../vendor/winit/src/platform_impl/linux/x11/ime_queue.rs"]
mod ime_queue;

use ime_queue::KeyQueue;
use std::time::{Duration, Instant};

#[test]
fn one_deadline_per_sent_key_and_ordered_failure() {
    let mut queue = KeyQueue::new();
    let start = Instant::now();
    let limit = Duration::from_millis(200);
    for key in 0..400 {
        assert!(queue.push(key));
    }
    let (first, _) = queue.start(start, limit).unwrap();
    assert_eq!(queue.start(start, limit), None);
    assert_eq!(queue.deadline(), Some(start + limit));
    assert_eq!(queue.reply(first), Ok(Some(0)));
    let later = start + limit + limit;
    let (second, _) = queue.start(later, limit).unwrap();
    assert_eq!(queue.deadline(), Some(later + limit));
    assert!(queue.reply(first).is_err());
    assert_ne!(first, second);
    assert!(queue.drain().into_iter().eq(1..400));
    assert!(queue.is_empty());
}

#[test]
fn refocus_does_not_replay_the_previous_windows_keys() {
    let mut queue = KeyQueue::new();
    queue.push(1);
    queue.push(2);
    let (sequence, _) = queue.start(Instant::now(), Duration::from_secs(1)).unwrap();
    queue.lose_focus();
    queue.push(3);
    assert_eq!(queue.reply(sequence), Ok(None));
    assert!(queue.drain().into_iter().eq([3]));
}

#[test]
fn late_confirmation_after_two_focus_changes_does_not_consume_the_new_key() {
    let mut queue = KeyQueue::new();
    let now = Instant::now();
    let limit = Duration::from_millis(200);
    queue.push(1);
    let (old, _) = queue.start(now, limit).unwrap();
    assert_eq!(queue.inflight(old), Ok(Some(1)));
    queue.push(2);
    let epoch = queue.focus_epoch();
    queue.lose_focus();
    queue.push(3);
    queue.lose_focus();
    queue.push(4);
    assert_ne!(epoch, queue.focus_epoch());
    assert_eq!(queue.reply(old), Ok(None));
    assert_eq!(queue.start(now, limit).unwrap().1, 4);
    assert!(queue.drain().into_iter().eq([4]));
}

#[test]
fn await_server_extends_a_key_deadline_but_keeps_it_finite() {
    let mut queue = KeyQueue::new();
    let now = Instant::now();
    queue.push(1);
    let (seq, _) = queue.start(now, Duration::from_millis(200)).unwrap();
    assert!(queue.await_server(seq, now, Duration::from_millis(600)));
    assert_eq!(queue.deadline(), Some(now + Duration::from_millis(600)));
    assert!(!queue.timed_out(now + Duration::from_millis(599), false));
    assert!(queue.timed_out(now + Duration::from_millis(601), false));
    assert!(!queue.await_server(seq + 1, now, Duration::from_millis(600)));
    assert!(queue.reply(seq).is_ok());
}

#[test]
fn fallback_can_drop_the_queued_composition_prefix() {
    let mut queue = KeyQueue::new();
    queue.push(1);
    queue.push(2);
    queue.push(3);
    queue.discard_front(2);
    assert_eq!(queue.snapshot(), vec![3]);
    assert!(queue.drain().into_iter().eq([3]));
}

#[test]
fn backlog_can_delay_but_not_disable_a_reply_timeout() {
    let mut queue = KeyQueue::new();
    let now = Instant::now();
    let limit = Duration::from_millis(1);
    queue.push(1);
    let (seq, _) = queue.start(now, limit).unwrap();
    let mut messages = std::iter::repeat_n(None, 200).chain([Some(seq)]);
    for _ in messages.by_ref().take(128) {}
    assert!(!queue.timed_out(now, true));
    assert_eq!(queue.reply(messages.flatten().next().unwrap()), Ok(Some(1)));
    queue.push(2);
    let later = now + limit;
    queue.start(later, limit);
    let at = later + limit;
    assert!((0..4).any(|_| queue.timed_out(at, true)));
    assert!(queue.drain().into_iter().eq([2]));
}
