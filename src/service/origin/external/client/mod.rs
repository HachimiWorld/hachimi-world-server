pub mod commons;
pub mod crosslink;
pub mod musicbrainz;
pub mod vocadb;
pub mod wikidata;

use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Simple in-process minimum-interval rate pacer for polite upstream API requests.
pub struct RatePacer {
    min_interval: Duration,
    last_call: Mutex<Option<Instant>>,
}

impl RatePacer {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_call: Mutex::new(None),
        }
    }

    pub async fn wait(&self) {
        if self.min_interval.is_zero() {
            return;
        }
        let mut guard = self.last_call.lock().await;
        if let Some(prev) = *guard {
            let elapsed = prev.elapsed();
            if elapsed < self.min_interval {
                tokio::time::sleep(self.min_interval - elapsed).await;
            }
        }
        *guard = Some(Instant::now());
    }
}
