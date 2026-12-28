//! Per-origin politeness: request spacing, server-requested back-off and
//! in-flight caps.
//!
//! Every origin (`scheme://host:port`) gets its own schedule. A request first
//! takes one of the origin's in-flight permits, then reserves the next free time
//! slot, so concurrent workers can never burst against the same server:
//!
//! * slots are spaced by the origin's *interval* — the configured
//!   `--delay-ms` / `--requests-per-sec`, raised to the robots.txt `Crawl-delay`
//!   when that is larger;
//! * a `Retry-After` (or a 429/503 back-off) [`defer`](HostLimiter::defer)s the
//!   whole origin, so other workers respect it too;
//! * every wait is cancellable, so shutdown never hangs on a long delay.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::lock;

/// Returned when a wait is interrupted by shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("cancelled by shutdown")]
pub struct Cancelled;

/// Per-origin request scheduler.
#[derive(Debug)]
pub struct HostLimiter {
    base_interval: Duration,
    max_in_flight: usize,
    origins: Mutex<HashMap<String, Arc<OriginState>>>,
    /// Cap on requests in flight across every origin (`crawl.concurrency`).
    total: Arc<Semaphore>,
}

#[derive(Debug)]
struct OriginState {
    schedule: Mutex<Schedule>,
    permits: Arc<Semaphore>,
}

#[derive(Debug)]
struct Schedule {
    interval: Duration,
    /// Earliest instant the next request may start; `None` before the first request.
    next_slot: Option<Instant>,
}

impl HostLimiter {
    /// `base_interval` is the minimum spacing between request starts to one
    /// origin; `max_in_flight` caps concurrent requests to one origin and
    /// `max_total_in_flight` caps them across all origins.
    pub fn new(base_interval: Duration, max_in_flight: usize, max_total_in_flight: usize) -> Self {
        Self {
            base_interval,
            max_in_flight: max_in_flight.max(1),
            origins: Mutex::new(HashMap::new()),
            total: Arc::new(Semaphore::new(max_total_in_flight.max(1))),
        }
    }

    fn origin(&self, origin: &str) -> Arc<OriginState> {
        let mut origins = lock(&self.origins);
        let state = origins.entry(origin.to_owned()).or_insert_with(|| {
            Arc::new(OriginState {
                schedule: Mutex::new(Schedule {
                    interval: self.base_interval,
                    next_slot: None,
                }),
                permits: Arc::new(Semaphore::new(self.max_in_flight)),
            })
        });
        Arc::clone(state)
    }

    /// Current spacing for `origin`.
    pub fn interval(&self, origin: &str) -> Duration {
        lock(&self.origin(origin).schedule).interval
    }

    /// Raises the spacing for `origin` (e.g. to a robots.txt `Crawl-delay`).
    /// The interval never drops below the configured base. Returns whether it changed.
    pub fn raise_interval(&self, origin: &str, interval: Duration) -> bool {
        let state = self.origin(origin);
        let mut schedule = lock(&state.schedule);
        if interval > schedule.interval {
            schedule.interval = interval;
            true
        } else {
            false
        }
    }

    /// Reserves the next request slot for `origin` and returns when it starts.
    pub fn reserve(&self, origin: &str) -> Instant {
        let state = self.origin(origin);
        let mut schedule = lock(&state.schedule);
        let now = Instant::now();
        let slot = schedule.next_slot.map_or(now, |next| next.max(now));
        schedule.next_slot = Some(slot + schedule.interval);
        slot
    }

    /// Pushes the origin's next slot back to at least `until` (server back-off).
    pub fn defer(&self, origin: &str, until: Instant) {
        let state = self.origin(origin);
        let mut schedule = lock(&state.schedule);
        schedule.next_slot = Some(schedule.next_slot.map_or(until, |next| next.max(until)));
    }

    /// Waits for this caller's turn to send a request to `origin`.
    pub async fn wait_turn(
        &self,
        origin: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Cancelled> {
        let slot = self.reserve(origin);
        sleep_until(slot, cancel).await
    }

    /// Takes one of the global in-flight permits; released on drop. A worker
    /// that must wait for one origin takes this only after that origin's permit,
    /// so a busy origin never holds a global slot that another origin needs.
    pub async fn acquire_total(
        &self,
        cancel: &CancellationToken,
    ) -> Result<OwnedSemaphorePermit, Cancelled> {
        let total = Arc::clone(&self.total);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Cancelled),
            permit = total.acquire_owned() => permit.map_err(|_| Cancelled),
        }
    }

    /// Takes one of the origin's in-flight permits; released on drop.
    pub async fn acquire(
        &self,
        origin: &str,
        cancel: &CancellationToken,
    ) -> Result<OwnedSemaphorePermit, Cancelled> {
        let permits = Arc::clone(&self.origin(origin).permits);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Cancelled),
            permit = permits.acquire_owned() => permit.map_err(|_| Cancelled),
        }
    }
}

/// Sleeps until `deadline` unless shutdown is requested first.
pub async fn sleep_until(deadline: Instant, cancel: &CancellationToken) -> Result<(), Cancelled> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Cancelled),
        _ = tokio::time::sleep_until(deadline) => Ok(()),
    }
}

/// Sleeps for `duration` unless shutdown is requested first.
pub async fn sleep(duration: Duration, cancel: &CancellationToken) -> Result<(), Cancelled> {
    sleep_until(Instant::now() + duration, cancel).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "https://a.example";
    const B: &str = "https://b.example";

    #[tokio::test(start_paused = true)]
    async fn spaces_requests_per_origin() {
        let limiter = HostLimiter::new(Duration::from_millis(500), 4, 8);
        let cancel = CancellationToken::new();
        let start = Instant::now();
        for _ in 0..3 {
            limiter.wait_turn(A, &cancel).await.unwrap();
        }
        // Slots at 0 ms, 500 ms and 1000 ms.
        assert_eq!(start.elapsed(), Duration::from_millis(1000));

        // Another origin has its own schedule.
        let other = Instant::now();
        limiter.wait_turn(B, &cancel).await.unwrap();
        assert_eq!(other.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_waiters_get_distinct_slots() {
        let limiter = Arc::new(HostLimiter::new(Duration::from_millis(200), 8, 8));
        let start = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..5 {
            let limiter = Arc::clone(&limiter);
            handles.push(tokio::spawn(async move {
                limiter
                    .wait_turn(A, &CancellationToken::new())
                    .await
                    .unwrap();
                Instant::now()
            }));
        }
        let mut starts = Vec::new();
        for handle in handles {
            starts.push(handle.await.unwrap() - start);
        }
        starts.sort();
        let expected: Vec<_> = (0..5).map(|i| Duration::from_millis(200 * i)).collect();
        assert_eq!(starts, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn crawl_delay_raises_but_never_lowers_interval() {
        let limiter = HostLimiter::new(Duration::from_millis(100), 1, 8);
        assert!(limiter.raise_interval(A, Duration::from_secs(2)));
        assert!(!limiter.raise_interval(A, Duration::from_millis(50)));
        assert_eq!(limiter.interval(A), Duration::from_secs(2));
        assert_eq!(limiter.interval(B), Duration::from_millis(100));

        let cancel = CancellationToken::new();
        let start = Instant::now();
        limiter.wait_turn(A, &cancel).await.unwrap();
        limiter.wait_turn(A, &cancel).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn defer_pushes_back_the_whole_origin() {
        let limiter = HostLimiter::new(Duration::from_millis(100), 1, 8);
        let cancel = CancellationToken::new();
        let start = Instant::now();
        limiter.wait_turn(A, &cancel).await.unwrap();
        limiter.defer(A, start + Duration::from_secs(10));
        // An earlier defer never shortens an existing back-off.
        limiter.defer(A, start + Duration::from_secs(1));
        limiter.wait_turn(A, &cancel).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn waits_are_cancellable() {
        let limiter = HostLimiter::new(Duration::from_secs(60), 1, 8);
        let cancel = CancellationToken::new();
        limiter.wait_turn(A, &cancel).await.unwrap();

        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            trigger.cancel();
        });
        let start = Instant::now();
        assert_eq!(limiter.wait_turn(A, &cancel).await, Err(Cancelled));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn caps_in_flight_requests_per_origin() {
        let limiter = HostLimiter::new(Duration::ZERO, 2, 8);
        let cancel = CancellationToken::new();
        let first = limiter.acquire(A, &cancel).await.unwrap();
        let _second = limiter.acquire(A, &cancel).await.unwrap();

        let blocked =
            tokio::time::timeout(Duration::from_millis(50), limiter.acquire(A, &cancel)).await;
        assert!(blocked.is_err(), "a third permit must wait");
        // Other origins are unaffected.
        let _other = limiter.acquire(B, &cancel).await.unwrap();

        drop(first);
        let third = tokio::time::timeout(Duration::from_secs(1), limiter.acquire(A, &cancel)).await;
        assert!(third.is_ok());

        cancel.cancel();
        assert_eq!(limiter.acquire(A, &cancel).await.err(), Some(Cancelled));
    }

    #[tokio::test]
    async fn caps_total_in_flight_across_origins() {
        // Two permits per origin, three overall: the third concurrent request
        // waits even when it targets a free origin.
        let limiter = HostLimiter::new(Duration::ZERO, 2, 3);
        let cancel = CancellationToken::new();
        let _a1 = limiter.acquire(A, &cancel).await.unwrap();
        let _a2 = limiter.acquire(A, &cancel).await.unwrap();
        let _b1 = limiter.acquire(B, &cancel).await.unwrap();
        let _t1 = limiter.acquire_total(&cancel).await.unwrap();
        let _t2 = limiter.acquire_total(&cancel).await.unwrap();
        let _t3 = limiter.acquire_total(&cancel).await.unwrap();

        let blocked =
            tokio::time::timeout(Duration::from_millis(50), limiter.acquire_total(&cancel)).await;
        assert!(blocked.is_err(), "a fourth global slot must wait");

        drop(_t1);
        let freed =
            tokio::time::timeout(Duration::from_secs(1), limiter.acquire_total(&cancel)).await;
        assert!(freed.is_ok());

        cancel.cancel();
        assert_eq!(limiter.acquire_total(&cancel).await.err(), Some(Cancelled));
    }
}
