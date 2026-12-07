use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Bounded in-memory ring buffer for recent supervisor and child log lines.
#[derive(Debug, Clone)]
pub struct LogRing {
    inner: Arc<Mutex<VecDeque<String>>>,
    capacity: usize,
}

impl LogRing {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(cap))),
            capacity: cap,
        }
    }

    pub fn push(&self, line: impl Into<String>) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(line.into());
    }

    pub fn snapshot(&self, limit: usize) -> Vec<String> {
        let Ok(guard) = self.inner.lock() else {
            return Vec::new();
        };
        let skip = guard.len().saturating_sub(limit);
        guard.iter().skip(skip).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_evicts_oldest_entries_at_capacity() {
        let ring = LogRing::new(3);
        ring.push("a");
        ring.push("b");
        ring.push("c");
        ring.push("d");
        assert_eq!(ring.snapshot(10), vec!["b", "c", "d"]);
        assert_eq!(ring.snapshot(2), vec!["c", "d"]);
    }
}
