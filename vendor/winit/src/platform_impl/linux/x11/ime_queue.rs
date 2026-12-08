use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct KeyQueue<T> {
    keys: VecDeque<T>,
    sequence: u64,
    deadline: Option<Instant>,
    discard_front: bool,
}

impl<T: Copy> KeyQueue<T> {
    pub fn new() -> Self {
        Self { keys: VecDeque::new(), sequence: 0, deadline: None, discard_front: false }
    }

    pub fn push(&mut self, key: T) -> bool {
        self.keys.push_back(key);
        self.keys.len() <= 1024
    }

    pub fn is_empty(&self) -> bool { self.keys.is_empty() }

    pub fn deadline(&self) -> Option<Instant> { self.deadline }

    pub fn start(&mut self, now: Instant, limit: Duration) -> Option<(u64, T)> {
        let key = *self.keys.front()?;
        if self.deadline.is_some() { return None; }
        self.sequence = self.sequence.wrapping_add(1);
        self.deadline = Some(now + limit);
        Some((self.sequence, key))
    }

    pub fn reply(&mut self, sequence: u64) -> Result<Option<T>, ()> {
        if self.deadline.is_none() || self.sequence != sequence { return Err(()); }
        let key = self.keys.pop_front().ok_or(())?;
        self.deadline = None;
        Ok((!std::mem::take(&mut self.discard_front)).then_some(key))
    }

    pub fn lose_focus(&mut self) {
        self.discard_front = self.deadline.is_some();
        self.keys.truncate(usize::from(self.discard_front));
    }

    pub fn drain(&mut self) -> VecDeque<T> {
        self.deadline = None;
        if std::mem::take(&mut self.discard_front) { self.keys.pop_front(); }
        std::mem::take(&mut self.keys)
    }
}
