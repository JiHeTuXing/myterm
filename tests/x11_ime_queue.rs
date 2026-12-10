#![cfg(target_os = "linux")]

#[path = "../vendor/winit/src/platform_impl/linux/x11/ime_queue.rs"]
mod ime_queue;

use ime_queue::KeyQueue;
use std::time::{Duration, Instant};

#[test]
fn bounded_send_window_with_one_deadline_and_ordered_failure() {
    let mut queue = KeyQueue::new();
    let start = Instant::now();
    let limit = Duration::from_millis(200);
    for key in 0..400 {
        assert!(queue.push(key));
    }
    let (first, _) = queue.start(start, limit).unwrap();
    for key in 1..8 {
        let at = start + Duration::from_millis(key as u64 * 10);
        assert_eq!(queue.start(at, limit), Some((first + key, key)));
    }
    assert_eq!(queue.start(start + Duration::from_secs(1), limit), None);
    assert_eq!(queue.deadline(), Some(start + limit));
    let later = start + limit + limit;
    assert!(queue.reply(first + 1, later, limit).is_err());
    assert_eq!(queue.reply(first, later, limit), Ok(Some(0)));
    assert_eq!(queue.deadline(), Some(later + limit));
    assert_eq!(queue.start(later, limit), Some((first + 8, 8)));
    assert!(queue.reply(first, later, limit).is_err());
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
    assert_eq!(
        queue.reply(sequence, Instant::now(), Duration::from_secs(1)),
        Ok(None)
    );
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
    let (old_second, _) = queue.start(now, limit).unwrap();
    let epoch = queue.focus_epoch();
    queue.lose_focus();
    queue.push(3);
    queue.lose_focus();
    queue.push(4);
    assert_ne!(epoch, queue.focus_epoch());
    let (new, key) = queue.start(now, limit).unwrap();
    assert_eq!(key, 4);
    assert_eq!(queue.reply(old, now, limit), Ok(None));
    assert!(queue.reply(new, now, limit).is_err());
    assert_eq!(queue.reply(old_second, now, limit), Ok(None));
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
    assert!(queue.reply(seq, now, Duration::from_millis(200)).is_ok());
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
    assert_eq!(
        queue.reply(messages.flatten().next().unwrap(), now, limit),
        Ok(Some(1))
    );
    queue.push(2);
    let later = now + limit;
    queue.start(later, limit);
    let at = later + limit;
    assert!((0..4).any(|_| queue.timed_out(at, true)));
    assert!(queue.drain().into_iter().eq([2]));
}
