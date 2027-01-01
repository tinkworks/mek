//! Exponential backoff with a cap and ± jitter, runtime-agnostic.
//!
//! The executor takes a [`Sleeper`], so production code passes a tokio-backed one
//! (`mek_client::TokioSleeper`) and tests pass [`Instant`], which records delays without waiting.

use crate::random::{Pcg32, Random};
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

/// The [span](crate::span) of the wait between two attempts.
pub const WAIT: &str = "retry.wait";

/// Waits for a duration.
pub trait Sleeper: Send + Sync {
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + Send;
}

/// Records each requested delay and returns immediately.
#[derive(Debug, Default)]
pub struct Instant {
    pub delays: Mutex<Vec<Duration>>,
}

impl Instant {
    pub fn recorded(&self) -> Vec<Duration> {
        crate::clock::lock(&self.delays).clone()
    }
}

impl Sleeper for Instant {
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + Send {
        crate::clock::lock(&self.delays).push(d);
        std::future::ready(())
    }
}

/// Backoff policy.
#[derive(Clone, Debug)]
pub struct Policy {
    /// Total attempts including the first (1 = no retries).
    pub max_attempts: u32,
    pub initial: Duration,
    pub max_delay: Duration,
    pub multiplier: f64,
    /// Fraction of each delay to randomize by, in `[0, 1]`: 0.2 means ±20%.
    pub jitter: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Policy { max_attempts: 4, initial: Duration::from_millis(100), max_delay: Duration::from_secs(5), multiplier: 2.0, jitter: 0.2 }
    }
}

impl Policy {
    /// The delay before retry number `retry` (0-based), before jitter. Never panics and never
    /// exceeds `max_delay`: the product is capped in float space, and a non-finite or negative
    /// multiplier is treated as the cap.
    pub fn base_delay(&self, retry: u32) -> Duration {
        let factor = self.multiplier.powf(f64::from(retry));
        scale_capped(self.initial, factor, self.max_delay)
    }
}

/// `base * factor`, at most `cap`. A factor that is NaN, infinite or overflows gives `cap`; a
/// negative product gives zero. `Duration::mul_f64` panics on all of those instead.
pub fn scale_capped(base: Duration, factor: f64, cap: Duration) -> Duration {
    let secs = base.as_secs_f64() * factor;
    if secs.is_nan() {
        return cap;
    }
    Duration::try_from_secs_f64(secs.max(0.0)).map_or(cap, |d| d.min(cap))
}

/// Outcome classification for an attempt's error.
pub enum Verdict {
    Retry,
    Stop,
}

/// Runs an operation under a [`Policy`].
pub struct Executor<S> {
    policy: Policy,
    sleeper: S,
    rng: Mutex<Pcg32>,
}

impl<S: Sleeper> Executor<S> {
    pub fn new(policy: Policy, sleeper: S) -> Self {
        Executor { policy, sleeper, rng: Mutex::new(Pcg32::from_entropy()) }
    }

    #[must_use]
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.rng = Mutex::new(Pcg32::seeded(seed));
        self
    }

    pub fn sleeper(&self) -> &S {
        &self.sleeper
    }

    fn jittered(&self, base: Duration) -> Duration {
        if self.policy.jitter <= 0.0 {
            return base;
        }
        let u = crate::clock::lock(&self.rng).next_f64() * 2.0 - 1.0; // [-1, 1)
        // `jitter <= 0.0` above is false for NaN; treat it as no jitter.
        let jitter = if self.policy.jitter.is_nan() { 0.0 } else { self.policy.jitter.min(1.0) };
        // Jitter may push the delay past `max_delay` by up to `jitter`; cap at Duration::MAX.
        scale_capped(base, 1.0 + u * jitter, Duration::MAX)
    }

    /// Calls `op` until it succeeds, `classify` says stop, or attempts run out.
    pub async fn run<T, E, F, Fut>(&self, mut op: F, classify: impl Fn(&E) -> Verdict) -> Result<T, E>
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let mut attempt = 0;
        loop {
            match op(attempt).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    attempt += 1;
                    if attempt >= self.policy.max_attempts.max(1) || matches!(classify(&e), Verdict::Stop) {
                        return Err(e);
                    }
                    let wait = self.jittered(self.policy.base_delay(attempt - 1));
                    crate::span::traced(WAIT, async { self.sleeper.sleep(wait).await }).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::block_on;

    fn policy(jitter: f64) -> Policy {
        Policy { max_attempts: 5, initial: Duration::from_millis(100), max_delay: Duration::from_millis(500), multiplier: 2.0, jitter }
    }

    #[test]
    fn backs_off_exponentially_up_to_the_cap() {
        let ex = Executor::new(policy(0.0), Instant::default());
        let r: Result<(), &str> = block_on(ex.run(|_| async { Err("nope") }, |_| Verdict::Retry));
        assert_eq!(r, Err("nope"));
        let ms: Vec<u128> = ex.sleeper().recorded().iter().map(Duration::as_millis).collect();
        assert_eq!(ms, vec![100, 200, 400, 500]);
    }

    #[test]
    fn base_delay_never_panics_or_exceeds_the_cap() {
        let p = Policy {
            max_attempts: 40,
            initial: Duration::from_secs(1),
            max_delay: Duration::from_secs(3600),
            multiplier: 4.0,
            jitter: 0.2,
        };
        // The mek-jobs runner case: attempt 32 is 4^32 s, past Duration::MAX.
        assert_eq!(p.base_delay(32), p.max_delay);
        assert_eq!(p.base_delay(u32::MAX), p.max_delay);
        for multiplier in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -2.0, 0.0, 1e300, f64::MIN_POSITIVE] {
            let q = Policy { multiplier, ..p.clone() };
            for retry in [0, 1, 2, 31, 32, 1000, u32::MAX] {
                assert!(q.base_delay(retry) <= q.max_delay, "multiplier {multiplier} retry {retry}");
            }
        }
    }

    #[test]
    fn jitter_never_panics() {
        for jitter in [f64::NAN, f64::INFINITY, -1.0, 0.5, 1.0, 1e300] {
            let p = Policy { max_attempts: 3, initial: Duration::MAX, max_delay: Duration::MAX, multiplier: 2.0, jitter };
            let ex = Executor::new(p, Instant::default()).with_seed(7);
            let r: Result<(), &str> = block_on(ex.run(|_| async { Err("x") }, |_| Verdict::Retry));
            assert_eq!(r, Err("x"));
            assert_eq!(ex.sleeper().recorded().len(), 2);
        }
    }

    #[test]
    fn scale_capped_handles_edges() {
        let cap = Duration::from_secs(5);
        assert_eq!(scale_capped(Duration::from_secs(1), 2.0, cap), Duration::from_secs(2));
        assert_eq!(scale_capped(Duration::from_secs(1), f64::NAN, cap), cap);
        assert_eq!(scale_capped(Duration::from_secs(1), f64::INFINITY, cap), cap);
        assert_eq!(scale_capped(Duration::from_secs(1), -1.0, cap), Duration::ZERO);
        assert_eq!(scale_capped(Duration::MAX, 2.0, Duration::MAX), Duration::MAX);
    }

    #[test]
    fn stops_on_success_and_on_stop_verdict() {
        let ex = Executor::new(policy(0.0), Instant::default());
        let r: Result<u32, &str> = block_on(ex.run(|n| async move { if n < 2 { Err("x") } else { Ok(n) } }, |_| Verdict::Retry));
        assert_eq!(r, Ok(2));
        assert_eq!(ex.sleeper().recorded().len(), 2);

        let ex = Executor::new(policy(0.0), Instant::default());
        let r: Result<(), &str> = block_on(ex.run(|_| async { Err("fatal") }, |_| Verdict::Stop));
        assert_eq!(r, Err("fatal"));
        assert_eq!(ex.sleeper().recorded(), [] as [std::time::Duration; 0]);
    }

    #[test]
    fn jitter_stays_within_bounds() {
        let ex = Executor::new(policy(0.2), Instant::default()).with_seed(9);
        let _: Result<(), ()> = block_on(ex.run(|_| async { Err(()) }, |()| Verdict::Retry));
        for (i, d) in ex.sleeper().recorded().iter().enumerate() {
            let base = policy(0.0).base_delay(u32::try_from(i).expect("few retries")).as_secs_f64();
            assert!((d.as_secs_f64() - base).abs() <= base * 0.2 + 1e-9, "{d:?} vs {base}");
        }
    }

    /// Property (tear-pbt): for any policy and attempt, the delay never panics and never exceeds
    /// `max_delay` (the #94 class of bug: multiply-then-cap past `Duration`'s range).
    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        #[test]
        fn base_delay_is_total_and_capped() {
            let millis = gens::u64_range(0..=u64::MAX).map(Duration::from_millis);
            let multiplier = gens::one_of(vec![gens::f64(), gens::f64_range(0.0..=10.0)]);
            property(
                (millis.clone(), millis, multiplier, gens::u32_range(0..=u32::MAX)),
                |_cx, (initial, max_delay, multiplier, retry): (Duration, Duration, f64, u32)| {
                    let p = Policy { max_attempts: 3, initial, max_delay, multiplier, jitter: 0.2 };
                    prop_assert!(p.base_delay(retry) <= max_delay);
                },
            )
            .check();
        }
    }
}
