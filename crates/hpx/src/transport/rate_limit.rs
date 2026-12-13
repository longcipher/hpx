//! Generic GCRA admission control.
//!
//! Rate limiting is backed by the [`governor`] crate (Generic Cell Rate
//! Algorithm). [`RateLimiter`] wraps a governor direct limiter and mirrors the
//! token count in a lightweight tracker so [`RateLimiter::available`] can be
//! inspected without governor exposing its internal state.
//!
//! [`RateLimitManager`] keeps one limiter per [`RateLimitClass`], which is
//! useful for any API that has independent read, write and stream budgets.
//! The exchange layer uses [`RateLimitClass::AuthenticatedRead`] and
//! [`RateLimitClass::Write`] to model public/private/trading buckets.
//!
//! A fixed minimum interval between two requests is expressible as a
//! zero-burst bucket: `RateLimiter::new(1, 1.0 / interval_secs)`.

use std::{
    collections::HashMap,
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, Instant},
};

use governor::{DefaultDirectRateLimiter, Quota, clock::Clock};
use parking_lot::{Mutex, RwLock};
use scc::HashMap as SccHashMap;
use tokio::time::sleep;

/// Generic rate-limit class for an API operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateLimitClass {
    /// Unauthenticated read.
    Read,
    /// Authenticated read.
    AuthenticatedRead,
    /// Mutating write.
    Write,
    /// Long-lived stream such as WebSocket or SSE.
    Stream,
    /// Caller-defined class.
    Custom(&'static str),
}

impl std::fmt::Display for RateLimitClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read => write!(f, "read"),
            Self::AuthenticatedRead => write!(f, "authenticated-read"),
            Self::Write => write!(f, "write"),
            Self::Stream => write!(f, "stream"),
            Self::Custom(name) => write!(f, "{name}"),
        }
    }
}

/// Best-effort mirror of the governor limiter's token count.
///
/// `governor` does not expose its internal token balance, so we maintain a
/// parallel tracker that is updated whenever [`RateLimiter::acquire`] or
/// [`RateLimiter::try_acquire`] succeeds. Refill is computed lazily on read
/// using the same `capacity` / `refill_rate` parameters handed to governor.
#[derive(Debug)]
struct TokenTracker {
    tokens: f64,
    last_update: Instant,
}

impl TokenTracker {
    fn new(capacity: u64) -> Self {
        Self {
            tokens: capacity as f64,
            last_update: Instant::now(),
        }
    }

    fn refill(&mut self, refill_rate: f64, capacity: u64) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_update).as_secs_f64();
        self.tokens = (elapsed.mul_add(refill_rate, self.tokens)).min(capacity as f64);
        self.last_update = now;
    }

    fn deduct(&mut self, weight: f64) {
        self.tokens -= weight;
    }

    fn reset(&mut self, capacity: u64) {
        self.tokens = capacity as f64;
        self.last_update = Instant::now();
    }
}

/// Owned outcome of one governor probe.
///
/// Nothing borrows the limiter's lock, so the guard always drops before any
/// `.await`; keeping the verdict as a plain value is what makes the admission
/// loops cancel-safe.
#[derive(Debug, Clone, Copy)]
enum Probe {
    /// The weighted check succeeded; tokens must be deducted.
    Pass,
    /// Rejected until the carried instant passes.
    Wait(Duration),
    /// The weight can never be admitted (exceeds burst capacity).
    OverCapacity,
}

/// Token bucket rate limiter backed by [`governor`].
///
/// Provides rate limiting with configurable capacity and refill rate.
/// Thread-safe and async-compatible. Clones share the same bucket.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    inner: Arc<RwLock<DefaultDirectRateLimiter>>,
    capacity: u64,
    refill_rate: f64,
    tracker: Arc<Mutex<TokenTracker>>,
}

/// Build a fresh governor limiter for `capacity`/`refill_rate`.
///
/// Single construction site shared by [`RateLimiter::new`] and
/// [`RateLimiter::reset`] so both always agree on quota semantics.
///
/// Rounding (no behaviour change, documented for audit): `capacity` is
/// truncated toward zero into a `u32` cell count and clamped to at least 1
/// (values above `u32::MAX` saturate); the refill period `1.0 / refill_rate`
/// is built with `Duration::from_secs_f64` and falls back to
/// `Quota::per_second` when the period is not representable (extreme
/// refill rates).
fn build_inner(capacity: u64, refill_rate: f64) -> DefaultDirectRateLimiter {
    let refill_rate = if refill_rate.is_finite() && refill_rate > 0.0 {
        refill_rate
    } else {
        1.0
    };

    // governor works in whole cells; clamp to a representable NonZeroU32.
    let cap_nz =
        NonZeroU32::new(u32::try_from(capacity).unwrap_or(u32::MAX)).unwrap_or(NonZeroU32::MIN);

    // Governor's GCRA period is the time per cell. For a refill rate of
    // `r` tokens/sec, one cell is replenished every `1/r` seconds.
    // `Duration::from_secs_f64` *panics* for a non-finite or out-of-range
    // period (e.g. `r = 1e-30` gives `1/r = 1e30` seconds), so the old
    // `map_or_else` fallback was unreachable. `try_from_secs_f64` makes the
    // documented fallback real for both extremes.
    let quota = Duration::try_from_secs_f64(1.0 / refill_rate)
        .ok()
        .and_then(Quota::with_period)
        .map_or_else(|| Quota::per_second(cap_nz), |q| q.allow_burst(cap_nz));

    DefaultDirectRateLimiter::direct(quota)
}

impl RateLimiter {
    /// Create a new rate limiter.
    ///
    /// # Arguments
    /// * `capacity` - Maximum number of tokens (burst capacity)
    /// * `refill_rate` - Tokens added per second
    #[must_use]
    pub fn new(capacity: u64, refill_rate: f64) -> Self {
        let sanitized = if refill_rate.is_finite() && refill_rate > 0.0 {
            refill_rate
        } else {
            1.0
        };
        Self {
            inner: Arc::new(RwLock::new(build_inner(capacity, sanitized))),
            capacity,
            refill_rate: sanitized,
            tracker: Arc::new(Mutex::new(TokenTracker::new(capacity))),
        }
    }

    /// Create a rate limiter for requests per minute.
    #[must_use]
    pub fn per_minute(requests: u64) -> Self {
        Self::new(requests, requests as f64 / 60.0)
    }

    /// Create a rate limiter for requests per second.
    #[must_use]
    pub fn per_second(requests: u64) -> Self {
        Self::new(requests, requests as f64)
    }

    /// Create a limiter enforcing at least `interval` between two admissions.
    ///
    /// Expressed as a single-cell bucket that refills once per interval, which
    /// is exactly a minimum-interval gate (no burst capacity).
    #[must_use]
    pub fn min_interval(interval: Duration) -> Self {
        let secs = interval.as_secs_f64();
        Self::new(1, if secs > 0.0 { 1.0 / secs } else { 1.0 })
    }

    /// Acquire tokens, waiting if necessary.
    ///
    /// # Arguments
    /// * `weight` - Number of tokens to acquire (request weight)
    ///
    /// # Returns
    /// Duration waited before acquiring tokens
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub async fn acquire(&self, weight: u64) -> Duration {
        let start = Instant::now();

        // governor's `check_n` requires a non-zero cell count.
        if weight == 0 {
            return Duration::ZERO;
        }

        let weight_nz =
            NonZeroU32::new(u32::try_from(weight).unwrap_or(u32::MAX)).unwrap_or(NonZeroU32::MIN);
        let weight_f64 = f64::from(weight_nz.get());

        loop {
            let verdict = {
                let inner = self.inner.read();
                match inner.check_n(weight_nz) {
                    Ok(Ok(())) => Probe::Pass,
                    Ok(Err(not_until)) => {
                        Probe::Wait(not_until.wait_time_from(inner.clock().now()))
                    }
                    Err(_) => Probe::OverCapacity,
                }
            };
            match verdict {
                Probe::Pass => {
                    let mut tracker = self.tracker.lock();
                    tracker.refill(self.refill_rate, self.capacity);
                    tracker.deduct(weight_f64);
                    return start.elapsed();
                }
                Probe::Wait(wait) => {
                    sleep(wait.max(Duration::from_millis(1))).await;
                }
                Probe::OverCapacity => {
                    // Weight exceeds burst capacity — can never succeed.
                    // Match the original behavior of returning without
                    // deducting tokens.
                    return start.elapsed();
                }
            }
        }
    }

    /// Acquire tokens, giving up when the required wait exceeds `max_wait`.
    ///
    /// Same admission rule as [`Self::acquire`], but a caller that would have
    /// to queue longer than `max_wait` is rejected instead of sleeping: the
    /// venue was never called, so the caller may retry later. This is the
    /// bounded-wait form used by order-submission paths, which must not stall
    /// a lane indefinitely behind a cancel storm.
    ///
    /// # Errors
    /// Returns the still-required wait when it exceeds `max_wait`. No token is
    /// consumed on rejection.
    pub async fn acquire_timeout(
        &self,
        weight: u64,
        max_wait: Duration,
    ) -> Result<Duration, Duration> {
        let start = Instant::now();

        if weight == 0 {
            return Ok(Duration::ZERO);
        }

        let weight_nz =
            NonZeroU32::new(u32::try_from(weight).unwrap_or(u32::MAX)).unwrap_or(NonZeroU32::MIN);
        let weight_f64 = f64::from(weight_nz.get());

        loop {
            let verdict = {
                let inner = self.inner.read();
                match inner.check_n(weight_nz) {
                    Ok(Ok(())) => Probe::Pass,
                    Ok(Err(not_until)) => {
                        Probe::Wait(not_until.wait_time_from(inner.clock().now()))
                    }
                    Err(_) => Probe::OverCapacity,
                }
            };
            match verdict {
                Probe::Pass => {
                    let mut tracker = self.tracker.lock();
                    tracker.refill(self.refill_rate, self.capacity);
                    tracker.deduct(weight_f64);
                    return Ok(start.elapsed());
                }
                Probe::Wait(wait) => {
                    if wait > max_wait {
                        return Err(wait);
                    }
                    sleep(wait.max(Duration::from_millis(1))).await;
                }
                // Weight exceeds burst capacity — can never succeed, and the
                // unlimited-style contract keeps it non-blocking.
                Probe::OverCapacity => return Ok(start.elapsed()),
            }
        }
    }

    /// Try to acquire tokens without waiting.
    ///
    /// # Returns
    /// `true` if tokens were acquired, `false` if not enough tokens
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn try_acquire(&self, weight: u64) -> bool {
        if weight == 0 {
            return true;
        }
        let weight_nz = match NonZeroU32::new(u32::try_from(weight).unwrap_or(u32::MAX)) {
            Some(n) => n,
            None => return true,
        };
        let weight_f64 = f64::from(weight_nz.get());

        match self.inner.read().check_n(weight_nz) {
            Ok(Ok(())) => {
                let mut tracker = self.tracker.lock();
                tracker.refill(self.refill_rate, self.capacity);
                tracker.deduct(weight_f64);
                true
            }
            _ => false,
        }
    }

    /// Get current available tokens.
    ///
    /// Approximate shadow-mirror of the governor balance, NOT an admission
    /// signal: the mirror is refilled lazily on read and races concurrent
    /// admissions, so two back-to-back reads can disagree and a positive value
    /// does not guarantee the next [`Self::try_acquire`] succeeds. Do not use
    /// this for admission control; use [`Self::try_acquire`] instead.
    #[must_use]
    #[deprecated(
        since = "0.1.0",
        note = "approximate shadow counter; use try_acquire for admission decisions"
    )]
    pub fn available(&self) -> u64 {
        let mut tracker = self.tracker.lock();
        tracker.refill(self.refill_rate, self.capacity);
        tracker.tokens as u64
    }

    /// Get maximum capacity.
    #[must_use]
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Get refill rate (tokens per second).
    #[must_use]
    pub fn refill_rate(&self) -> f64 {
        self.refill_rate
    }

    /// Reset the rate limiter to full capacity.
    ///
    /// Replaces the governor GCRA state with a fresh limiter *and* resets the
    /// local token mirror, so [`available`](Self::available),
    /// [`acquire`](Self::acquire), and [`try_acquire`](Self::try_acquire) all
    /// agree immediately. Clones share the bucket, so a reset is visible to
    /// every handle.
    pub fn reset(&self) {
        *self.inner.write() = build_inner(self.capacity, self.refill_rate);
        self.tracker.lock().reset(self.capacity);
    }
}

/// Multi-class rate limiter manager.
///
/// Manages one [`RateLimiter`] per [`RateLimitClass`], backed by
/// `scc::HashMap` for lock-free concurrent access. Clone to share one budget
/// across every handle that talks to the same account or tenant.
#[derive(Debug, Clone)]
pub struct RateLimitManager {
    limiters: Arc<SccHashMap<RateLimitClass, RateLimiter>>,
}

impl RateLimitManager {
    /// Create a manager that enforces no budget.
    ///
    /// This is the transport default on purpose: real limits differ by orders
    /// of magnitude, so a shared hardcoded number would silently throttle one
    /// account and under-protect another. Every class reports as unlimited
    /// until the caller declares real budgets through
    /// [`set_limiter`](Self::set_limiter) or [`with_limits`](Self::with_limits).
    #[must_use]
    pub fn unlimited() -> Self {
        Self {
            limiters: Arc::new(SccHashMap::new()),
        }
    }

    /// Whether every class is unlimited (no budget configured).
    #[must_use]
    pub fn is_unlimited(&self) -> bool {
        self.limiters.is_empty()
    }

    /// Create with custom limits.
    #[must_use]
    pub fn with_limits(limits: HashMap<RateLimitClass, RateLimiter>) -> Self {
        let limiters = Arc::new(SccHashMap::new());
        for (class, limiter) in limits {
            let _ = limiters.insert_sync(class, limiter);
        }
        Self { limiters }
    }

    /// Replace the limiter for `class`.
    ///
    /// Lets a venue tighten a single class (e.g. a stricter trading budget)
    /// while leaving the other defaults in place.
    pub fn set_limiter(&self, class: RateLimitClass, limiter: RateLimiter) {
        // `insert_sync` refuses to clobber an existing key, so an upsert is
        // required for a replacement to actually take effect.
        let _ = self.limiters.upsert_sync(class, limiter);
    }

    /// Acquire tokens from a specific class.
    ///
    /// If the class is not configured, the call succeeds immediately
    /// (unknown classes are treated as unlimited).
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub async fn acquire(&self, class: RateLimitClass, weight: u64) -> Duration {
        let cloned = self.limiters.read_sync(&class, |_, v| v.clone());
        match cloned {
            Some(limiter) => limiter.acquire(weight).await,
            None => Duration::ZERO,
        }
    }

    /// Acquire tokens from a specific class, bounded by `max_wait`.
    ///
    /// Unlimited (undeclared) classes succeed immediately. Configured
    /// classes behave like [`RateLimiter::acquire_timeout`].
    ///
    /// # Errors
    /// Returns the still-required wait when it exceeds `max_wait`.
    pub async fn acquire_timeout(
        &self,
        class: RateLimitClass,
        weight: u64,
        max_wait: Duration,
    ) -> Result<Duration, Duration> {
        let cloned = self.limiters.read_sync(&class, |_, v| v.clone());
        match cloned {
            Some(limiter) => limiter.acquire_timeout(weight, max_wait).await,
            None => Ok(Duration::ZERO),
        }
    }

    /// Try to acquire tokens without waiting.
    ///
    /// Unknown classes are treated as unlimited (returns `true`).
    #[must_use]
    pub fn try_acquire(&self, class: RateLimitClass, weight: u64) -> bool {
        self.limiters
            .read_sync(&class, |_, limiter| limiter.try_acquire(weight))
            .unwrap_or(true)
    }

    /// Get available tokens for a class.
    ///
    /// Approximate shadow-mirror (see [`RateLimiter::available`]): unknown
    /// classes report `u64::MAX` (unlimited). Do not use this for admission
    /// control; use [`Self::try_acquire`] instead.
    #[must_use]
    #[expect(deprecated)]
    #[deprecated(
        since = "0.1.0",
        note = "approximate shadow counter; use try_acquire for admission decisions"
    )]
    pub fn available(&self, class: RateLimitClass) -> u64 {
        self.limiters
            .read_sync(&class, |_, limiter| limiter.available())
            .unwrap_or(u64::MAX)
    }
}

impl Default for RateLimitManager {
    /// Same as [`RateLimitManager::unlimited`]: there is no venue-neutral
    /// budget, so the default enforces nothing.
    fn default() -> Self {
        Self::unlimited()
    }
}

#[cfg(test)]
mod tests {
    #![expect(deprecated)]
    use super::*;

    #[test]
    fn extreme_refill_rates_fall_back_instead_of_panicking() {
        // `Duration::from_secs_f64(1/r)` panicked for r so small that 1/r
        // exceeds Duration's range (f64::MIN_POSITIVE, 1e-300), making the
        // documented `map_or_else` fallback unreachable.
        let tiny = RateLimiter::new(10, f64::MIN_POSITIVE);
        assert_eq!(tiny.capacity(), 10);
        let huge = RateLimiter::new(10, f64::MAX);
        assert_eq!(huge.capacity(), 10);
        let invalid = RateLimiter::new(10, f64::NAN);
        assert_eq!(invalid.capacity(), 10);
    }

    #[tokio::test]
    async fn test_rate_limiter_basic() {
        let limiter = RateLimiter::new(10, 10.0);

        assert_eq!(limiter.capacity(), 10);
        assert_eq!(limiter.available(), 10);

        // Acquire some tokens
        let waited = limiter.acquire(3).await;
        assert!(waited < Duration::from_millis(10));
        assert_eq!(limiter.available(), 7);
    }

    #[tokio::test]
    async fn test_rate_limiter_try_acquire() {
        let limiter = RateLimiter::new(5, 1.0);

        assert!(limiter.try_acquire(3));
        assert_eq!(limiter.available(), 2);

        assert!(!limiter.try_acquire(5));
        assert_eq!(limiter.available(), 2);
    }

    #[tokio::test]
    async fn test_rate_limiter_refill() {
        let limiter = RateLimiter::new(10, 100.0); // 100 tokens/sec

        // Use all tokens
        limiter.acquire(10).await;
        assert_eq!(limiter.available(), 0);

        // Wait for refill
        sleep(Duration::from_millis(50)).await;
        limiter.acquire(1).await; // Triggers refill

        // Should have refilled some tokens
        assert!(limiter.available() > 0 || limiter.try_acquire(1));
    }

    #[tokio::test]
    async fn test_rate_limit_manager() {
        let manager = RateLimitManager::with_limits(HashMap::from([
            (RateLimitClass::Read, RateLimiter::per_minute(1200)),
            (
                RateLimitClass::AuthenticatedRead,
                RateLimiter::per_minute(600),
            ),
            (RateLimitClass::Write, RateLimiter::per_minute(300)),
        ]));

        // Should be able to acquire from different classes
        manager.acquire(RateLimitClass::Read, 1).await;
        manager.acquire(RateLimitClass::AuthenticatedRead, 1).await;
        manager.acquire(RateLimitClass::Write, 1).await;
    }

    #[test]
    fn test_rate_limiter_non_positive_refill_rate_is_sanitized() {
        let limiter = RateLimiter::new(10, 0.0);
        assert!(limiter.refill_rate().is_finite());
        assert!(limiter.refill_rate() > 0.0);
    }

    #[tokio::test]
    async fn test_reset_restores_governor_state() {
        let limiter = RateLimiter::new(2, 0.1);
        assert!(limiter.try_acquire(2));
        assert!(!limiter.try_acquire(1));
        limiter.reset();
        // Both the mirror and governor must agree immediately after reset.
        assert_eq!(limiter.available(), 2);
        assert!(limiter.try_acquire(2));
    }

    #[test]
    fn test_rate_limit_class_display() {
        assert_eq!(RateLimitClass::Read.to_string(), "read");
        assert_eq!(RateLimitClass::Write.to_string(), "write");
        assert_eq!(RateLimitClass::Custom("orders").to_string(), "orders");
    }

    #[tokio::test]
    async fn test_min_interval_gate_admits_one_then_waits() {
        // A minimum-interval gate must not allow a burst: the second call has
        // to wait for the single cell to refill.
        let limiter = RateLimiter::min_interval(Duration::from_millis(80));
        assert!(
            limiter.try_acquire(1),
            "first admission must pass immediately"
        );
        assert!(!limiter.try_acquire(1), "second admission must be gated");
        let waited = limiter.acquire(1).await;
        assert!(waited >= Duration::from_millis(50), "waited {waited:?}");
    }

    #[test]
    fn test_manager_set_limiter_replaces_budget() {
        let manager = RateLimitManager::unlimited();
        manager.set_limiter(RateLimitClass::Write, RateLimiter::new(2, 0.001));
        assert_eq!(manager.available(RateLimitClass::Write), 2);
        assert!(manager.try_acquire(RateLimitClass::Write, 2));
        assert!(!manager.try_acquire(RateLimitClass::Write, 1));
    }

    #[test]
    fn test_manager_clone_shares_budget() {
        let manager = RateLimitManager::unlimited();
        manager.set_limiter(RateLimitClass::Read, RateLimiter::new(1, 0.001));
        let clone = manager.clone();
        assert!(clone.try_acquire(RateLimitClass::Read, 1));
        assert!(!manager.try_acquire(RateLimitClass::Read, 1));
    }

    #[test]
    fn test_unlimited_manager_admits_everything() {
        let manager = RateLimitManager::unlimited();
        assert!(manager.is_unlimited());
        assert!(manager.try_acquire(RateLimitClass::Write, 1_000_000));
        assert!(manager.try_acquire(RateLimitClass::Read, 1_000_000));
        assert_eq!(
            manager.available(RateLimitClass::AuthenticatedRead),
            u64::MAX
        );
    }

    #[tokio::test]
    async fn test_unlimited_manager_never_waits() {
        let manager = RateLimitManager::unlimited();
        assert_eq!(
            manager.acquire(RateLimitClass::Write, 1_000_000).await,
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn test_acquire_timeout_rejects_when_wait_exceeds_budget() {
        let limiter = RateLimiter::min_interval(Duration::from_secs(10));
        assert!(
            limiter
                .acquire_timeout(1, Duration::from_secs(5))
                .await
                .is_ok()
        );
        // The single cell is spent, so the next admission needs ~10s — far
        // beyond the 5s budget — and must be rejected without consuming it.
        let retry_after = limiter
            .acquire_timeout(1, Duration::from_secs(5))
            .await
            .expect_err("second admission must exceed the wait budget");
        assert!(
            retry_after > Duration::from_secs(5),
            "retry_after {retry_after:?}"
        );
        // The rejection consumed nothing: the same call still reports the wait.
        assert!(
            limiter
                .acquire_timeout(1, Duration::from_secs(5))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_acquire_timeout_admits_within_budget() {
        let limiter = RateLimiter::min_interval(Duration::from_millis(30));
        assert!(
            limiter
                .acquire_timeout(1, Duration::from_secs(5))
                .await
                .is_ok()
        );
        let waited = limiter
            .acquire_timeout(1, Duration::from_secs(5))
            .await
            .expect("wait is inside the budget");
        assert!(waited >= Duration::from_millis(20), "waited {waited:?}");
    }

    #[tokio::test]
    async fn test_manager_acquire_timeout_respects_budget_and_unlimited_classes() {
        let manager = RateLimitManager::unlimited();
        manager.set_limiter(
            RateLimitClass::Write,
            RateLimiter::min_interval(Duration::from_secs(10)),
        );
        assert!(
            manager
                .acquire_timeout(RateLimitClass::Write, 1, Duration::from_secs(5))
                .await
                .is_ok()
        );
        assert!(
            manager
                .acquire_timeout(RateLimitClass::Write, 1, Duration::from_secs(5))
                .await
                .is_err()
        );
        // Undeclared classes stay unlimited regardless of the budget.
        assert_eq!(
            manager
                .acquire_timeout(RateLimitClass::Read, 1_000_000, Duration::from_millis(1))
                .await,
            Ok(Duration::ZERO)
        );
    }

    #[test]
    fn test_declared_budget_makes_manager_bounded() {
        let manager = RateLimitManager::unlimited();
        manager.set_limiter(RateLimitClass::Write, RateLimiter::new(2, 0.001));
        assert!(!manager.is_unlimited());
        assert!(manager.try_acquire(RateLimitClass::Write, 2));
        assert!(!manager.try_acquire(RateLimitClass::Write, 1));
        // Untouched classes stay unlimited.
        assert!(manager.try_acquire(RateLimitClass::Read, 1_000_000));
    }
}
