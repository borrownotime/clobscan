//! Deterministic request pacing — one token bucket per endpoint family.
//!
//! The upstream limits are now *known*: Polymarket documents per-endpoint
//! rates (data-api general 1,000/10 s, `/trades` 200/10 s, `/positions`
//! 150/10 s, CLOB `/prices-history` 1,000/10 s), and the measured behavior
//! recorded in `api.rs` matches a token bucket — a burst allowance served at
//! any rate, then a sustained refill. A client that *knows*
//! the budget should spend it deterministically instead of discovering it
//! by oscillating around 429s, which is what the old adaptive global
//! governor did — and worse, a 429 on the throttled `/trades` lane shrank
//! the budget of the never-throttled `/activity` lane next to it.
//!
//! Each [`Pacer`] is configured at `min(documented, measured)` and models
//! the burst explicitly: a small wallet's whole pull fits inside the burst
//! and never waits; a large one settles at exactly the sustained rate
//! instead of buying refusals. A 429 still means the model is wrong
//! *for that lane*: the bucket empties and the rate drops a quarter,
//! debounced — every request in flight comes back refused at once, and
//! that is one event, not thirty.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::time::Instant;

/// Refusals inside this window are one throttling event, not several:
/// when the server starts refusing, everything already in flight comes
/// back 429 together.
const CUT_DEBOUNCE: Duration = Duration::from_secs(1);
/// Floor on how far repeated 429s can drag the rate, as a divisor of the
/// configured rate. The limit being enforced is a refill rate; the right
/// response to overshooting it is to sit slightly under it, not to crawl.
const RATE_FLOOR_DIV: f64 = 4.0;

struct State {
    /// Whole request-tokens currently available, ≤ `burst`.
    tokens: f64,
    /// Current refill rate in requests/second (≤ the configured rate;
    /// lowered by throttling, never raised back within a run).
    rate: f64,
    last_refill: Instant,
    last_cut: Option<Instant>,
}

/// A token bucket: `burst` requests on demand, refilled at `rate`/s.
pub struct Pacer {
    state: Mutex<State>,
    base_rate: f64,
    burst: f64,
    /// Rate cuts taken (throttling events after debounce), for reporting.
    cuts: AtomicU64,
}

impl Pacer {
    /// `rate` in requests/second, `burst` in requests. Both must be > 0.
    pub fn new(rate: f64, burst: f64) -> Pacer {
        debug_assert!(rate > 0.0 && burst >= 1.0);
        Pacer {
            state: Mutex::new(State {
                tokens: burst,
                rate,
                last_refill: Instant::now(),
                last_cut: None,
            }),
            base_rate: rate,
            burst,
            cuts: AtomicU64::new(0),
        }
    }

    /// Take one request-token, waiting for the refill when the bucket is
    /// dry. Waiters race for freshly refilled tokens rather than queueing
    /// fairly; at CLI concurrency (≤ 128 per lane) the unfairness is
    /// bounded and irrelevant, and it keeps the hot path to one mutex.
    pub async fn admit(&self) {
        loop {
            let wait = {
                #[allow(clippy::unwrap_used)] // poisoned only if a holder panicked
                let mut st = self.state.lock().unwrap();
                let now = Instant::now();
                let elapsed = now.duration_since(st.last_refill).as_secs_f64();
                st.tokens = (st.tokens + elapsed * st.rate).min(self.burst);
                st.last_refill = now;
                if st.tokens >= 1.0 {
                    st.tokens -= 1.0;
                    return;
                }
                Duration::from_secs_f64((1.0 - st.tokens) / st.rate)
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// The server answered 429 on this lane: the burst is spent and the
    /// modeled rate is too high. Empty the bucket and cut the rate a
    /// quarter (floored), once per debounce window.
    pub fn throttle(&self) {
        #[allow(clippy::unwrap_used)]
        let mut st = self.state.lock().unwrap();
        let now = Instant::now();
        if st
            .last_cut
            .is_some_and(|t| now.duration_since(t) < CUT_DEBOUNCE)
        {
            return;
        }
        st.last_cut = Some(now);
        st.tokens = 0.0;
        st.rate = (st.rate * 0.75).max(self.base_rate / RATE_FLOOR_DIV);
        self.cuts.fetch_add(1, Ordering::Relaxed);
    }

    /// Throttling events taken so far (for the trace line).
    pub fn cuts(&self) -> u64 {
        self.cuts.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate_of(p: &Pacer) -> f64 {
        p.state.lock().unwrap().rate
    }

    #[tokio::test(start_paused = true)]
    async fn burst_is_free_then_rate_binds() {
        let p = Pacer::new(10.0, 3.0);
        let start = Instant::now();
        for _ in 0..3 {
            p.admit().await;
        }
        assert_eq!(start.elapsed(), Duration::ZERO, "burst must not wait");
        p.admit().await;
        // The fourth token needs 1/rate = 100 ms of refill.
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_millis(99) && waited < Duration::from_millis(140),
            "fourth admit waited {waited:?}, want ~100ms"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_rate_is_exact() {
        let p = Pacer::new(50.0, 1.0);
        let start = Instant::now();
        for _ in 0..26 {
            p.admit().await;
        }
        // 1 free + 25 paced at 20 ms each.
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_millis(499) && waited <= Duration::from_millis(560),
            "26 admits took {waited:?}, want ~500ms"
        );
    }

    #[allow(clippy::float_cmp)] // rate arithmetic here is exact powers of 0.75
    #[tokio::test(start_paused = true)]
    async fn throttle_cuts_once_per_window_and_floors() {
        let p = Pacer::new(100.0, 50.0);
        p.throttle();
        assert_eq!(rate_of(&p), 75.0);
        p.throttle(); // same window: debounced
        assert_eq!(rate_of(&p), 75.0);
        assert_eq!(p.cuts(), 1);
        for _ in 0..40 {
            tokio::time::advance(Duration::from_secs(2)).await;
            p.throttle();
        }
        assert_eq!(rate_of(&p), 25.0, "rate must floor at base/4");
    }

    #[tokio::test(start_paused = true)]
    async fn throttle_empties_the_bucket() {
        let p = Pacer::new(1000.0, 5.0);
        p.throttle();
        let start = Instant::now();
        p.admit().await;
        assert!(
            start.elapsed() >= Duration::from_micros(900),
            "post-throttle admit must wait for refill"
        );
    }
}
