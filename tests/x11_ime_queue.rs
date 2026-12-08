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
    for key in 0..400 { assert!(queue.push(key)); }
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
