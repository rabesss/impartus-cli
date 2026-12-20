//! Request pacing and bounded retries for the HTTP client.

use std::time::Duration;

use reqwest::header::{HeaderMap, RETRY_AFTER};
use tokio::sync::Mutex;
use tokio::time::Instant;

const FIRST_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_JITTER: Duration = Duration::from_millis(250);

/// Spaces requests at most `rate` per second. Each caller reserves its slot
/// under the lock and sleeps after releasing it.
pub(crate) struct Pacer {
    interval: Duration,
    next: Mutex<Option<Instant>>,
}

impl Pacer {
    pub(crate) fn per_second(rate: f64) -> Self {
        let interval = if rate.is_finite() && rate > 0.0 {
            Duration::from_secs_f64(1.0 / rate)
        } else {
            Duration::ZERO
        };
        Self {
            interval,
            next: Mutex::new(None),
        }
    }

    pub(crate) async fn wait(&self, jitter: bool) {
        let extra = if jitter {
            random_below(MAX_JITTER)
        } else {
            Duration::ZERO
        };
        let slot = {
            let mut next = self.next.lock().await;
            let now = Instant::now();
            let slot = next.filter(|t| *t > now).unwrap_or(now) + extra;
            *next = Some(slot + self.interval);
            slot
        };
        tokio::time::sleep_until(slot).await;
    }
}

pub(crate) fn retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..=599).contains(&status)
}

pub(crate) fn transient_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body()
}

/// Exponential backoff whose waits together never exceed `budget`.
pub(crate) struct Backoff {
    budget: Duration,
    spent: Duration,
    attempt: u32,
    jitter: bool,
}

impl Backoff {
    pub(crate) fn new(budget: Duration, jitter: bool) -> Self {
        Self {
            budget,
            spent: Duration::ZERO,
            attempt: 0,
            jitter,
        }
    }

    pub(crate) fn next_delay(&mut self, retry_after: Option<Duration>) -> Option<Duration> {
        let remaining = self.budget.saturating_sub(self.spent);
        if remaining.is_zero() {
            return None;
        }
        let base = FIRST_BACKOFF
            .saturating_mul(1 << self.attempt.min(6))
            .min(MAX_BACKOFF);
        let mut delay = if self.jitter {
            base / 2 + random_below(base / 2)
        } else {
            base
        };
        if let Some(asked) = retry_after {
            delay = delay.max(asked);
        }
        let delay = delay.min(remaining);
        self.spent += delay;
        self.attempt += 1;
        Some(delay)
    }
}

pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let secs: u64 = headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs))
}

fn random_below(max: Duration) -> Duration {
    let nanos = max.as_nanos() as u64;
    if nanos == 0 {
        return Duration::ZERO;
    }
    Duration::from_nanos(uuid::Uuid::new_v4().as_u128() as u64 % nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_waits_never_exceed_the_budget() {
        let mut backoff = Backoff::new(Duration::from_secs(2), false);
        let mut total = Duration::ZERO;
        while let Some(delay) = backoff.next_delay(None) {
            total += delay;
        }
        assert_eq!(total, Duration::from_secs(2));
        assert!(
            Backoff::new(Duration::ZERO, true)
                .next_delay(None)
                .is_none()
        );
    }

    #[test]
    fn backoff_honours_retry_after_within_the_budget() {
        let mut backoff = Backoff::new(Duration::from_secs(10), true);
        assert_eq!(
            backoff.next_delay(Some(Duration::from_secs(4))),
            Some(Duration::from_secs(4))
        );
        let mut capped = Backoff::new(Duration::from_secs(1), true);
        assert_eq!(
            capped.next_delay(Some(Duration::from_secs(60))),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn only_transient_statuses_are_retried() {
        for status in [408, 429, 500, 502, 503, 516] {
            assert!(retryable_status(status), "{status}");
        }
        for status in [200, 301, 400, 401, 403, 404] {
            assert!(!retryable_status(status), "{status}");
        }
    }

    #[tokio::test]
    async fn pacer_spaces_requests_by_the_rate() {
        let pacer = Pacer::per_second(20.0);
        let start = Instant::now();
        for _ in 0..3 {
            pacer.wait(false).await;
        }
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(100), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }
}
