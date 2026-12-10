use std::collections::VecDeque;
use std::time::{Duration, Instant};

const SEND_WINDOW: usize = 8;

#[derive(Default)]
pub(super) struct KeyQueue<T> {
    keys: VecDeque<(u64, T)>,
    sequence: u64,
    sent: usize,
    deadline: Option<Instant>,
    hard_deadline: Option<Instant>,
    focus_epoch: u64,
    overdue_batches: usize,
}

impl<T: Copy> KeyQueue<T> {
    pub fn new() -> Self {
        Self {
            keys: VecDeque::new(),
            sequence: 0,
            sent: 0,
            deadline: None,
            hard_deadline: None,
            focus_epoch: 0,
            overdue_batches: 0,
        }
    }

    pub fn push(&mut self, key: T) -> bool {
        self.keys.push_back((self.focus_epoch, key));
        self.keys.len() <= 1024
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn snapshot(&self) -> Vec<T> {
        self.keys.iter().map(|(_, key)| *key).collect()
    }

    pub fn discard_front(&mut self, count: usize) {
        for _ in 0..count.min(self.keys.len()) {
            self.keys.pop_front();
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn focus_epoch(&self) -> u64 {
        self.focus_epoch
    }

    pub fn timed_out(&mut self, now: Instant, backlog: bool) -> bool {
        if !self.deadline.is_some_and(|until| now >= until) {
            return false;
        }
        // A backlog may defer the ordinary deadline for a few batches, but not
        // past the hard deadline. This keeps a stream of preedit updates from
        // extending the decision forever.
        if self.hard_deadline.is_some_and(|until| now >= until) {
            return true;
        }
        if backlog && self.overdue_batches < 3 {
            self.overdue_batches += 1;
            return false;
        }
        true
    }

    pub fn start(&mut self, now: Instant, limit: Duration) -> Option<(u64, T)> {
        if self.sent == SEND_WINDOW {
            return None;
        }
        let key = self.keys.get(self.sent)?.1;
        if self.sent == 0 {
            self.arm(now, limit);
        }
        self.sent += 1;
        Some((self.sequence.wrapping_add(self.sent as u64), key))
    }

    fn arm(&mut self, now: Instant, limit: Duration) {
        self.deadline = Some(now + limit);
        self.hard_deadline = Some(now + limit.saturating_mul(2));
        self.overdue_batches = 0;
    }

    /// Extend one in-flight key while the helper waits for XIM's forwarded
    /// event or a bounded server-liveness answer. The deadline remains finite;
    /// this is not an indefinite grace period.
    pub fn await_server(&mut self, sequence: u64, now: Instant, limit: Duration) -> bool {
        if self.inflight(sequence).is_err() {
            return false;
        }
        self.deadline = Some(now + limit);
        self.hard_deadline = Some(now + limit);
        self.overdue_batches = 0;
        true
    }

    pub fn inflight(&self, sequence: u64) -> Result<Option<T>, ()> {
        if self.sent == 0 || self.sequence.wrapping_add(1) != sequence {
            return Err(());
        }
        let &(epoch, key) = self.keys.front().ok_or(())?;
        Ok((epoch == self.focus_epoch).then_some(key))
    }

    pub fn reply(&mut self, sequence: u64, now: Instant, limit: Duration) -> Result<Option<T>, ()> {
        let key = self.inflight(sequence)?;
        self.keys.pop_front();
        self.sequence = sequence;
        self.sent -= 1;
        if self.sent == 0 {
            self.deadline = None;
            self.hard_deadline = None;
        } else {
            self.arm(now, limit);
        }
        Ok(key)
    }

    pub fn lose_focus(&mut self) {
        self.focus_epoch = self.focus_epoch.wrapping_add(1);
        self.keys.truncate(self.sent);
    }

    pub fn drain(&mut self) -> VecDeque<T> {
        self.sent = 0;
        self.deadline = None;
        self.hard_deadline = None;
        self.keys
            .drain(..)
            .filter_map(|(epoch, key)| (epoch == self.focus_epoch).then_some(key))
            .collect()
    }
}
