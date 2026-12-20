//! How long to wait before asking a device again.

use std::time::Duration;

use tokio::time::Instant;

pub(crate) const RETRY_MIN: Duration = Duration::from_secs(1);
pub(crate) const RETRY_MAX: Duration = Duration::from_secs(30);
/// A connection that lived this long resets the wait.
const STABLE: Duration = Duration::from_secs(30);

/// Waits longer after each failure in a row.
pub(crate) struct Retry {
    wait: Duration,
    started: Instant,
}

impl Retry {
    pub(crate) fn new() -> Self {
        Self { wait: RETRY_MIN, started: Instant::now() }
    }

    /// Before each attempt.
    pub(crate) fn start(&mut self) {
        self.started = Instant::now();
    }

    /// After an attempt that failed, or ended.
    pub(crate) async fn wait(&mut self) {
        if self.started.elapsed() > STABLE {
            self.wait = RETRY_MIN;
        }
        tokio::time::sleep(spread(self.wait)).await;
        self.wait = (self.wait * 2).min(RETRY_MAX);
    }

    /// When it is known how long the device may take.
    pub(crate) async fn wait_for(&mut self, wait: Duration) {
        tokio::time::sleep(spread(wait)).await;
        self.wait = RETRY_MIN;
    }
}

/// A wait made up to half longer, by chance: when a device comes back, every channel
/// that lost it would otherwise ask it at the same moment.
pub fn spread(wait: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    // New keys each time.
    let chance = std::collections::hash_map::RandomState::new().build_hasher().finish();
    wait + wait.mul_f64((chance % 1000) as f64 / 2000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spreads_waits() {
        let wait = Duration::from_secs(2);
        let all: Vec<_> = (0..50).map(|_| spread(wait)).collect();
        assert!(all.iter().all(|w| (wait..wait * 3 / 2).contains(w)));
        assert!(all.iter().any(|w| *w != all[0]), "by chance");
    }

    #[tokio::test(start_paused = true)]
    async fn waits_longer_each_time_until_it_holds() {
        let mut retry = Retry::new();
        let mut waited = async |up: Duration| {
            retry.start();
            tokio::time::sleep(up).await;
            let before = Instant::now();
            retry.wait().await;
            before.elapsed()
        };
        let around = |w: Duration, s: u64| {
            let s = Duration::from_secs(s);
            assert!((s..=s * 3 / 2 + Duration::from_millis(1)).contains(&w), "{w:?} for {s:?}");
        };
        for expected in [1, 2, 4, 8, 16, 30, 30] {
            around(waited(Duration::ZERO).await, expected);
        }
        around(waited(STABLE * 2).await, 1);
        around(waited(Duration::ZERO).await, 2);
    }
}
