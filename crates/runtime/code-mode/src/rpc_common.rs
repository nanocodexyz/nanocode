use nanocode_platform::Instant;
use std::sync::atomic::{AtomicU64, Ordering};

pub struct KeepaliveState {
    origin: Instant,
    last_seen_us: AtomicU64,
    probe_sent_us: AtomicU64,
}

impl KeepaliveState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: nanocode_platform::now(),
            last_seen_us: AtomicU64::new(0),
            probe_sent_us: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn elapsed_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    pub fn mark_seen(&self) {
        self.last_seen_us
            .store(self.elapsed_us(), Ordering::Relaxed);
    }

    pub fn mark_probe_sent(&self, at_us: u64) {
        if self.probe_sent_us.load(Ordering::Relaxed) <= self.last_seen_us.load(Ordering::Relaxed) {
            self.probe_sent_us.store(at_us, Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn is_probe_overdue(&self, timeout_us: u64) -> bool {
        let probe = self.probe_sent_us.load(Ordering::Relaxed);
        let last = self.last_seen_us.load(Ordering::Relaxed);
        probe > last && self.elapsed_us().saturating_sub(probe) >= timeout_us
    }

    #[must_use]
    pub fn is_idle(&self, timeout_us: u64) -> bool {
        let last = self.last_seen_us.load(Ordering::Relaxed);
        self.elapsed_us().saturating_sub(last) >= timeout_us
    }
}

impl Default for KeepaliveState {
    fn default() -> Self {
        Self::new()
    }
}
