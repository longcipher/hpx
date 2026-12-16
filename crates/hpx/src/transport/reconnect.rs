//! Jittered exponential backoff for reconnect loops.

use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};

use super::error::TransportConfigError;

/// Shared reconnect/backoff configuration used by stream transports.
#[derive(Clone, Copy, Debug)]
pub struct BackoffConfig {
    /// Delay before the first retry.
    pub initial_delay: Duration,
    /// Maximum delay between retries.
    pub max_delay: Duration,
    /// Exponential growth factor (>= 1.0).
    pub factor: f64,
    /// Random extra fraction added to each delay (0.0..=1.0).
    pub jitter: f64,
}

impl BackoffConfig {
    /// Validate the backoff configuration.
    ///
    /// # Errors
    ///
    /// Returns [`TransportConfigError`] when a delay, factor, or jitter value
    /// is unusable.
    pub fn validate(&self) -> Result<(), TransportConfigError> {
        if self.initial_delay.is_zero() {
            return Err(TransportConfigError::ZeroInitialDelay);
        }
        if self.max_delay.is_zero() {
            return Err(TransportConfigError::ZeroMaxDelay);
        }
        if self.max_delay < self.initial_delay {
            return Err(TransportConfigError::InvertedBackoffRange);
        }
        if self.factor < 1.0 || !self.factor.is_finite() {
            return Err(TransportConfigError::InvalidFactor);
        }
        if !(0.0..=1.0).contains(&self.jitter) || !self.jitter.is_finite() {
            return Err(TransportConfigError::InvalidJitter);
        }
        Ok(())
    }

    /// Build a stateful [`Backoff`] iterator from this configuration.
    ///
    /// The returned iterator yields successive reconnect delays with exponential
    /// growth capped at `max_delay`. When `jitter > 0`, each delay is increased
    /// by a random amount in `[0, delay * jitter]`: the configured factor is the
    /// jitter magnitude, so `0.1` means "up to 10% extra" and `1.0` means "up to
    /// 100% extra". Jitter is applied after the exponential cap, so a jittered
    /// sleep can exceed `max_delay` by at most `jitter` of it.
    ///
    /// `backon`'s own `with_jitter()` is deliberately not used: it always adds
    /// `[0, delay]` regardless of the configured factor, which made every
    /// non-zero jitter behave like `1.0`.
    ///
    /// The iterator is unbounded; callers own the `max_attempts` accounting and
    /// should rebuild the iterator whenever the connection succeeds to reset the
    /// delay sequence.
    pub fn build(self) -> Backoff {
        let inner = ExponentialBuilder::default()
            .with_min_delay(self.initial_delay)
            .with_max_delay(self.max_delay)
            .with_factor(self.factor as f32)
            .without_max_times()
            .build();
        Backoff {
            inner,
            jitter: self.jitter,
        }
    }
}

/// Jittered exponential reconnect sequence produced by [`BackoffConfig::build`].
#[derive(Debug)]
pub struct Backoff {
    inner: ExponentialBackoff,
    jitter: f64,
}

impl Iterator for Backoff {
    type Item = Duration;

    fn next(&mut self) -> Option<Duration> {
        let base = self.inner.next()?;
        if self.jitter <= 0.0 {
            return Some(base);
        }
        // `rand::random_range(0.0..=1.0)` is finite and in range; the
        // multiplication cannot overflow because `jitter <= 1.0` (validated by
        // `BackoffConfig::validate`). Saturate instead of panicking so a
        // misconfigured caller can never take the reconnect loop down.
        let extra = base.mul_f64(rand::random_range(0.0..=1.0) * self.jitter);
        Some(base.saturating_add(extra))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Build a config under test. Every field is `pub(crate)` so the tests
    /// exercise `validate`/`build` exactly as the WS/SSE drivers do.
    fn backoff(
        initial_delay: Duration,
        max_delay: Duration,
        factor: f64,
        jitter: f64,
    ) -> BackoffConfig {
        BackoffConfig {
            initial_delay,
            max_delay,
            factor,
            jitter,
        }
    }

    /// A config that must always validate; individual tests perturb one field.
    const VALID_INITIAL: Duration = Duration::from_millis(100);
    const VALID_MAX: Duration = Duration::from_millis(1000);

    fn valid() -> BackoffConfig {
        backoff(VALID_INITIAL, VALID_MAX, 2.0, 0.0)
    }

    // -----------------------------------------------------------------
    // validate
    // -----------------------------------------------------------------

    /// A zero `initial_delay` would hammer the venue on every retry, so it is
    /// rejected rather than clamped.
    #[test]
    fn test_validate_rejects_zero_initial_delay() {
        let cfg = backoff(Duration::ZERO, VALID_MAX, 2.0, 0.0);
        assert_eq!(cfg.validate(), Err(TransportConfigError::ZeroInitialDelay));
    }

    /// A zero `max_delay` caps every delay at zero, which is the same
    /// hammering bug with a different shape; rejected before the ordering check
    /// can mask it.
    #[test]
    fn test_validate_rejects_zero_max_delay() {
        let cfg = backoff(VALID_INITIAL, Duration::ZERO, 2.0, 0.0);
        assert_eq!(cfg.validate(), Err(TransportConfigError::ZeroMaxDelay));

        // When both delays are zero the FIRST guard wins, so the caller is told
        // about `initial_delay` and not sent chasing a `max_delay` problem.
        let both_zero = backoff(Duration::ZERO, Duration::ZERO, 2.0, 0.0);
        assert_eq!(
            both_zero.validate(),
            Err(TransportConfigError::ZeroInitialDelay)
        );
    }

    /// An inverted range makes the exponential sequence start above its own
    /// ceiling, so `build` would emit `initial_delay` on the first tick and
    /// violate the documented cap.
    #[test]
    fn test_validate_rejects_max_delay_below_initial_delay() {
        let cfg = backoff(VALID_MAX, VALID_INITIAL, 2.0, 0.0);
        assert_eq!(
            cfg.validate(),
            Err(TransportConfigError::InvertedBackoffRange)
        );
    }

    /// `factor < 1.0` produces *decreasing* delays (an unbounded reconnect
    /// storm), and non-finite factors propagate NaN/inf straight into the
    /// duration maths. Both must be rejected by the same branch.
    #[test]
    fn test_validate_rejects_factor_below_one_and_non_finite() {
        for factor in [
            0.0,
            0.5,
            0.999,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let cfg = backoff(VALID_INITIAL, VALID_MAX, factor, 0.0);
            assert_eq!(
                cfg.validate(),
                Err(TransportConfigError::InvalidFactor),
                "factor = {factor}"
            );
        }
    }

    /// Jitter is a fraction of the current delay, so anything outside
    /// `0.0..=1.0` is either a no-op or a multiplier that can exceed the
    /// configured ceiling. NaN must be rejected explicitly because every
    /// comparison against NaN is false.
    #[test]
    fn test_validate_rejects_jitter_outside_unit_interval_and_non_finite() {
        for jitter in [
            -1.0,
            -0.1,
            -f64::EPSILON,
            1.1,
            2.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let cfg = backoff(VALID_INITIAL, VALID_MAX, 2.0, jitter);
            assert_eq!(
                cfg.validate(),
                Err(TransportConfigError::InvalidJitter),
                "jitter = {jitter}"
            );
        }
    }

    /// Boundary values are inclusive, not exclusive: a constant backoff
    /// (`factor == 1.0`), full jitter (`jitter == 1.0`), no jitter
    /// (`jitter == 0.0`) and a degenerate `max == initial` are all legal and
    /// must not be rejected by an off-by-one guard.
    #[test]
    fn test_validate_accepts_boundaries_and_ordinary_configs() {
        let cases = [
            backoff(VALID_INITIAL, VALID_INITIAL, 1.0, 0.0), // max == initial, no growth
            backoff(VALID_INITIAL, VALID_INITIAL, 1.0, 1.0), // + full jitter
            backoff(VALID_INITIAL, VALID_MAX, 1.0, 0.0),     // flat at initial_delay
            backoff(VALID_INITIAL, VALID_MAX, 1.0, 1.0),     // flat + full jitter
            backoff(VALID_INITIAL, VALID_MAX, 2.0, 0.0),     // plain exponential
            backoff(VALID_INITIAL, VALID_MAX, 2.0, 1.0),
            backoff(VALID_INITIAL, VALID_MAX, 3.5, 0.25),
            backoff(Duration::from_micros(1), Duration::from_hours(24), 2.0, 0.5),
        ];
        for cfg in cases {
            assert_eq!(cfg.validate(), Ok(()), "expected {cfg:?} to validate");
        }
    }

    /// Error precedence matters for actionable config diagnostics: the checks
    /// run zero-delay -> ordering -> factor -> jitter, so a config with several
    /// problems reports the earliest one.
    #[test]
    fn test_validate_reports_first_failure_in_order() {
        // Zero initial *and* bad factor: the initial-delay message wins.
        let cfg = backoff(Duration::ZERO, VALID_MAX, 0.5, 0.0);
        assert_eq!(cfg.validate(), Err(TransportConfigError::ZeroInitialDelay));
        // Inverted range *and* bad jitter: the ordering message wins.
        let cfg = backoff(VALID_MAX, VALID_INITIAL, 2.0, 5.0);
        assert_eq!(
            cfg.validate(),
            Err(TransportConfigError::InvertedBackoffRange)
        );
        // Bad factor *and* bad jitter: the factor check wins.
        let cfg = backoff(VALID_INITIAL, VALID_MAX, 0.5, 5.0);
        assert_eq!(cfg.validate(), Err(TransportConfigError::InvalidFactor));
    }

    // -----------------------------------------------------------------
    // build
    // -----------------------------------------------------------------

    /// `build()` is only deterministic when jitter is disabled, so the sequence
    /// shape is pinned with `jitter = 0.0`.
    ///
    /// The first delay is exactly `initial_delay`; later delays grow by `factor`
    /// and saturate at `max_delay`. The growing values are compared with a 1 ms
    /// tolerance because `backon` computes the product in `f32`, so the exact
    /// nanosecond count is representation-dependent (e.g. 2x100 ms comes back as
    /// 200.000003 ms).
    #[test]
    fn test_build_without_jitter_is_a_deterministic_exponential_sequence() {
        let cfg = backoff(
            Duration::from_millis(100),
            Duration::from_millis(1000),
            2.0,
            0.0,
        );
        let delays: Vec<Duration> = cfg.build().take(10).collect();

        // First tick is the configured floor, exactly.
        assert_eq!(delays[0], Duration::from_millis(100));
        // Growth phase. `backon` computes the product in `f32`, so the growth
        // steps are compared with a 1 ms tolerance instead of exact equality.
        let expected_growth = [
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(800),
        ];
        for i in 0..expected_growth.len() {
            let ideal = expected_growth[i];
            let got = delays[i + 1];
            assert!(
                got.abs_diff(ideal) < Duration::from_millis(1),
                "delay {i} = {got:?}, expected ~{ideal:?}"
            );
        }
        // Saturation phase: backoff caps at `max_delay` and then pins it there.
        for d in &delays[4..] {
            assert_eq!(
                *d,
                Duration::from_millis(1000),
                "saturated delay must equal max_delay"
            );
        }
    }

    /// The invariant every reconnect loop depends on: delays never shrink and
    /// never escape `[initial_delay, max_delay]`.
    ///
    /// A deterministic grid complements the generated invariants in
    /// `mod proptests` below: exact values here, exhaustive bounds there.
    #[test]
    fn test_build_sequence_is_monotonic_and_bounded() {
        let grid: [(Duration, Duration, f64); 10] = [
            (Duration::from_millis(1), Duration::from_millis(3), 2.0),
            (Duration::from_millis(1), Duration::from_millis(3), 1.0),
            (Duration::from_millis(7), Duration::from_millis(13), 1.25),
            (Duration::from_millis(100), Duration::from_millis(100), 2.0),
            (Duration::from_millis(100), Duration::from_millis(1000), 1.0),
            (Duration::from_millis(100), Duration::from_millis(1000), 1.5),
            (Duration::from_millis(100), Duration::from_millis(1000), 2.0),
            (
                Duration::from_millis(100),
                Duration::from_millis(1000),
                10.0,
            ),
            (Duration::from_millis(250), Duration::from_millis(250), 3.0),
            (Duration::from_secs(1), Duration::from_secs(60), 2.0),
        ];

        for (initial_delay, max_delay, factor) in grid {
            let cfg = backoff(initial_delay, max_delay, factor, 0.0);
            assert_eq!(cfg.validate(), Ok(()), "grid entry must be valid");

            let delays: Vec<Duration> = cfg.build().take(32).collect();
            assert_eq!(
                delays[0], initial_delay,
                "first delay must be exactly the floor"
            );
            assert!(
                delays.iter().all(|d| *d >= initial_delay),
                "{cfg:?} dipped below the floor"
            );
            assert!(
                delays.iter().all(|d| *d <= max_delay),
                "{cfg:?} exceeded the ceiling"
            );

            for pair in delays.windows(2) {
                assert!(
                    pair[1] >= pair[0],
                    "{cfg:?} produced a decreasing sequence: {pair:?} in {delays:?}"
                );
            }

            // With a strictly growing factor the sequence must reach the cap;
            // with `factor == 1.0` it is legitimately flat forever.
            if factor > 1.0 && max_delay > initial_delay {
                assert_eq!(
                    *delays.last().expect("grid sequences are non-empty"),
                    max_delay,
                    "{cfg:?} never saturated at max_delay: {delays:?}"
                );
            }
        }
    }

    /// `factor == 1.0` is a valid "constant delay" configuration: the sequence
    /// stays at the floor and never drifts upward.
    #[test]
    fn test_build_with_unit_factor_stays_flat() {
        let cfg = backoff(VALID_INITIAL, VALID_MAX, 1.0, 0.0);
        let delays: Vec<Duration> = cfg.build().take(5).collect();
        assert_eq!(delays[0], VALID_INITIAL);
        for d in &delays[1..] {
            // `f32` rounding can add a few nanoseconds, but never a step change.
            assert!(
                d.abs_diff(VALID_INITIAL) < Duration::from_millis(1),
                "{delays:?}"
            );
        }
    }

    /// `max_delay == initial_delay` degenerates into a constant sequence equal
    /// to the single legal value.
    #[test]
    fn test_build_with_max_equal_to_initial_is_constant() {
        let cfg = backoff(VALID_INITIAL, VALID_INITIAL, 2.0, 0.0);
        let delays: Vec<Duration> = cfg.build().take(5).collect();
        assert_eq!(delays, vec![VALID_INITIAL; 5]);
    }

    /// Jitter is additive and applied *after* the `max_delay` cap, so a
    /// jittered sleep can legitimately exceed `max_delay` (by up to ~2x).
    ///
    /// Drivers that assume `max_delay` is a hard ceiling would compute the wrong
    /// reconnect budget; this pins the real bound so nobody "fixes" it into a
    /// cap without also fixing the callers.
    #[test]
    fn test_build_with_jitter_may_exceed_max_delay() {
        let cfg = backoff(
            Duration::from_millis(100),
            Duration::from_millis(1000),
            2.0,
            0.5,
        );
        let mut exceeded_max = false;
        for _ in 0..64 {
            let delays: Vec<Duration> = cfg.build().take(12).collect();
            for d in &delays {
                assert!(
                    *d <= VALID_MAX * 2,
                    "jittered delay {d:?} escaped the 2x max_delay bound"
                );
                if *d > VALID_MAX {
                    exceeded_max = true;
                }
            }
        }
        assert!(
            exceeded_max,
            "jitter is expected to be able to overshoot max_delay"
        );
    }

    /// The configured factor is the jitter magnitude, not a boolean switch.
    ///
    /// `jitter = 0.1` must add at most 10% to any delay; the old
    /// `with_jitter()` wiring added up to 100% for every non-zero value, so
    /// `0.1` and `1.0` produced the same distribution.
    #[test]
    fn test_build_jitter_magnitude_follows_the_configured_factor() {
        let cfg = backoff(
            Duration::from_millis(100),
            Duration::from_millis(1000),
            2.0,
            0.1,
        );
        let ceiling = Duration::from_millis(1100);
        for _ in 0..64 {
            let delays: Vec<Duration> = cfg.build().take(12).collect();
            for d in &delays {
                assert!(
                    *d <= ceiling + Duration::from_millis(1),
                    "jitter 0.1 produced {d:?}, above the 1.1x ceiling {ceiling:?}"
                );
            }
        }

        // With a positive factor the sequence is no longer exactly the
        // deterministic one; at least one sample must differ, otherwise the
        // factor is being ignored again.
        let deterministic: Vec<Duration> = backoff(
            Duration::from_millis(100),
            Duration::from_millis(1000),
            2.0,
            0.0,
        )
        .build()
        .take(12)
        .collect();
        let jittered: Vec<Duration> = cfg.build().take(12).collect();
        assert_ne!(
            jittered, deterministic,
            "jitter 0.1 must perturb the sequence"
        );
    }

    /// `build()` never terminates on its own: `without_max_times()` is set so
    /// the caller owns attempt accounting. A stream that stops early would hang
    /// the reconnect loop forever.
    #[test]
    fn test_build_iterator_is_unbounded() {
        let delays: Vec<Duration> = valid().build().take(1_000).collect();
        assert_eq!(delays.len(), 1_000);
        assert_eq!(delays[999], VALID_MAX);
    }

    mod proptests {
        use proptest::prelude::*;

        use super::{
            BackoffConfig, Duration, TransportConfigError, VALID_INITIAL, VALID_MAX, backoff,
        };

        prop_compose! {
            /// A config guaranteed to sit inside `validate`'s accepted domain.
            fn config()(
                initial in 1u64..=1_000,
                max in 1u64..=60_000,
                factor in 1.0f64..=8.0,
                jitter in 0.0f64..=1.0,
            ) -> BackoffConfig {
                let (initial, max) = if initial <= max {
                    (initial, max)
                } else {
                    (max, initial)
                };
                backoff(
                    Duration::from_millis(initial),
                    Duration::from_millis(max),
                    factor,
                    jitter,
                )
            }
        }

        prop_compose! {
            /// The same domain with jitter disabled, so the base sequence is
            /// deterministic and can be checked for monotonicity.
            fn flat_config()(
                initial in 1u64..=1_000,
                max in 1u64..=60_000,
                factor in 1.0f64..=8.0,
            ) -> BackoffConfig {
                let (initial, max) = if initial <= max {
                    (initial, max)
                } else {
                    (max, initial)
                };
                backoff(Duration::from_millis(initial), Duration::from_millis(max), factor, 0.0)
            }
        }

        proptest! {
            /// With jitter disabled the sequence is exactly non-decreasing,
            /// starts at the floor, and never exceeds the ceiling.
            #[test]
            fn jitter_free_sequences_are_monotonic_and_bounded(config in flat_config()) {
                prop_assert_eq!(config.validate(), Ok(()));

                let delays: Vec<Duration> = config.build().take(32).collect();
                prop_assert_eq!(delays[0], config.initial_delay);
                prop_assert!(
                    delays
                        .iter()
                        .all(|d| *d >= config.initial_delay && *d <= config.max_delay),
                    "{:?} escaped [{:?}, {:?}]: {:?}",
                    config,
                    config.initial_delay,
                    config.max_delay,
                    delays
                );
                for pair in delays.windows(2) {
                    prop_assert!(
                        pair[1] >= pair[0],
                        "{:?} produced a decreasing step: {:?}",
                        config,
                        delays
                    );
                }
            }

            /// Jitter is applied after the `max_delay` cap, so every delay
            /// stays inside `[initial_delay, max_delay * (1 + jitter)]` but
            /// the per-tick values are no longer monotonic.
            #[test]
            fn jitter_stays_inside_the_configured_magnitude(config in config()) {
                prop_assert_eq!(config.validate(), Ok(()));

                let ceiling = config.max_delay.mul_f64(1.0 + config.jitter);
                let delays: Vec<Duration> = config.build().take(32).collect();
                prop_assert!(
                    delays
                        .iter()
                        .all(|d| *d >= config.initial_delay && *d <= ceiling),
                    "{:?} escaped [{:?}, {:?}]: {:?}",
                    config,
                    config.initial_delay,
                    ceiling,
                    delays
                );
            }

            /// `validate` accepts exactly the configs whose factor is finite
            /// and `>= 1.0` and whose jitter is finite and within `0.0..=1.0`,
            /// given otherwise-valid delays: every NaN/infinity combination is
            /// rejected.
            #[test]
            fn validate_classifies_non_finite_and_out_of_range_values(
                factor in any::<f64>(),
                jitter in any::<f64>(),
            ) {
                let cfg = backoff(VALID_INITIAL, VALID_MAX, factor, jitter);
                let factor_ok = factor >= 1.0 && factor.is_finite();
                let jitter_ok = (0.0..=1.0).contains(&jitter) && jitter.is_finite();

                prop_assert_eq!(
                    cfg.validate().is_ok(),
                    factor_ok && jitter_ok,
                    "{cfg:?}",
                    cfg = cfg
                );

                if !factor_ok {
                    prop_assert_eq!(cfg.validate(), Err(TransportConfigError::InvalidFactor));
                } else if !jitter_ok {
                    prop_assert_eq!(cfg.validate(), Err(TransportConfigError::InvalidJitter));
                }
            }
        }
    }
}
