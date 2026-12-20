//! Exponential backoff with uniform jitter for resilient worker reconnections.

use rusty_grid_core::GridError;
use std::io;
use std::time::Duration;

/// Configuration parameters for exponential backoff calculations.
#[derive(Debug, Clone)]
pub struct BackoffConfig {
    /// Initial backoff delay for the first retry attempt (default: 500ms).
    pub initial: Duration,
    /// Maximum capped backoff delay (default: 10.0s).
    pub max: Duration,
    /// Exponential growth multiplier (default: 2.0).
    pub factor: f64,
    /// Uniform random jitter ratio (default: 0.20, representing +/-20%).
    pub jitter_ratio: f64,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(500),
            max: Duration::from_secs(10),
            factor: 2.0,
            jitter_ratio: 0.20,
        }
    }
}

impl BackoffConfig {
    pub fn new(initial: Duration, max: Duration, factor: f64, jitter_ratio: f64) -> Self {
        Self {
            initial,
            max,
            factor,
            jitter_ratio,
        }
    }

    pub fn with_initial(mut self, initial: Duration) -> Self {
        self.initial = initial;
        self
    }

    pub fn with_max(mut self, max: Duration) -> Self {
        self.max = max;
        self
    }

    pub fn with_factor(mut self, factor: f64) -> Self {
        self.factor = factor;
        self
    }

    pub fn with_jitter_ratio(mut self, jitter_ratio: f64) -> Self {
        self.jitter_ratio = jitter_ratio;
        self
    }
}

/// State machine calculating exponential backoff sleep intervals with uniform jitter.
#[derive(Debug, Clone)]
pub struct ExponentialBackoff {
    config: BackoffConfig,
    attempt: u32,
}

impl ExponentialBackoff {
    /// Initializes a new ExponentialBackoff calculator with the specified configuration.
    pub fn new(config: BackoffConfig) -> Self {
        Self { config, attempt: 0 }
    }

    /// Increments the attempt counter and returns the next sleep duration.
    pub fn next_delay(&mut self) -> Duration {
        self.attempt = self.attempt.saturating_add(1);

        let exponent = i32::try_from(self.attempt - 1).unwrap_or(i32::MAX);
        let factor = if self.config.factor.is_nan() || self.config.factor < 1.0 {
            1.0
        } else {
            self.config.factor
        };
        let max_ns = self.config.max.as_nanos() as f64;
        let capped_ns = if self.config.initial.is_zero() || self.config.max.is_zero() {
            0.0
        } else {
            let base_ns = (self.config.initial.as_nanos() as f64) * factor.powi(exponent);
            if base_ns.is_finite() {
                base_ns.min(max_ns).max(0.0)
            } else {
                max_ns
            }
        };

        let jitter = Self::random_jitter_fraction(self.config.jitter_ratio);
        let delay_ns = capped_ns * (1.0 + jitter);
        let bounded_ns = if delay_ns.is_finite() && delay_ns >= 0.0 {
            delay_ns
        } else {
            capped_ns
        };

        Self::duration_from_f64_nanos(bounded_ns)
    }

    fn duration_from_f64_nanos(nanos: f64) -> Duration {
        if !nanos.is_finite() || nanos <= 0.0 {
            return Duration::ZERO;
        }
        let rounded = nanos.round();
        if rounded <= u64::MAX as f64 {
            Duration::from_nanos(rounded as u64)
        } else {
            Duration::try_from_secs_f64(rounded / 1_000_000_000.0).unwrap_or(Duration::MAX)
        }
    }

    /// Resets the attempt counter back to 0 (called upon successful handshake).
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// Returns the current attempt count.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Determines whether a connection or protocol failure is transient and retryable.
    ///
    /// Identifies `BrokenPipe`, `ConnectionRefused`, `ConnectionReset`, `ConnectionAborted`,
    /// `TimedOut`, `UnexpectedEof`, and EOF disconnects as retryable errors.
    pub fn is_retryable_error(err: &GridError) -> bool {
        match err {
            GridError::ConnectionClosed => true,
            GridError::ConnectionFailed(_) => true,
            GridError::Timeout { .. } => true,
            GridError::RegistrationRejected(_) => true,
            GridError::Io(io_err) => Self::is_retryable_io_error(io_err),
            _ => false,
        }
    }

    /// Checks whether an I/O error represents a transient network fault.
    pub fn is_retryable_io_error(io_err: &io::Error) -> bool {
        matches!(
            io_err.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::TimedOut
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::Interrupted
        )
    }

    /// Generates a uniform random float in `[-ratio, +ratio]` using `getrandom`.
    /// Non-finite or non-positive ratios disable jitter (`0.0`); ratios above `1.0` are clamped.
    fn random_jitter_fraction(ratio: f64) -> f64 {
        if !ratio.is_finite() || ratio <= 0.0 {
            return 0.0;
        }
        let ratio = ratio.min(1.0);
        let mut buf = [0u8; 4];
        if getrandom::fill(&mut buf).is_ok() {
            let val = u32::from_ne_bytes(buf);
            let unit = (val as f64) / (u32::MAX as f64); // normalized in [0.0, 1.0]
            -ratio + (2.0 * ratio * unit)
        } else {
            0.0 // deterministic fallback if random source fails
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exponential_backoff_progression() {
        let config = BackoffConfig {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(1000),
            factor: 2.0,
            jitter_ratio: 0.0, // Zero jitter for deterministic check
        };
        let mut backoff = ExponentialBackoff::new(config);

        assert_eq!(backoff.attempt(), 0);
        assert_eq!(backoff.next_delay(), Duration::from_millis(100)); // attempt 1
        assert_eq!(backoff.attempt(), 1);
        assert_eq!(backoff.next_delay(), Duration::from_millis(200)); // attempt 2
        assert_eq!(backoff.next_delay(), Duration::from_millis(400)); // attempt 3
        assert_eq!(backoff.next_delay(), Duration::from_millis(800)); // attempt 4
        assert_eq!(backoff.next_delay(), Duration::from_millis(1000)); // attempt 5 (capped)
        assert_eq!(backoff.next_delay(), Duration::from_millis(1000)); // attempt 6 (capped)

        backoff.reset();
        assert_eq!(backoff.attempt(), 0);
        assert_eq!(backoff.next_delay(), Duration::from_millis(100));
    }

    #[test]
    fn test_jitter_bounds() {
        let config = BackoffConfig {
            initial: Duration::from_millis(1000),
            max: Duration::from_secs(10),
            factor: 2.0,
            jitter_ratio: 0.20,
        };
        let mut backoff = ExponentialBackoff::new(config);

        for _ in 0..50 {
            let delay = backoff.next_delay();
            backoff.reset(); // Always check attempt 1 base = 1000ms
            let ms = delay.as_millis();
            assert!(ms >= 800, "delay {ms}ms must be >= 800ms (-20%)");
            assert!(ms <= 1200, "delay {ms}ms must be <= 1200ms (+20%)");
        }
    }

    #[test]
    fn test_retryable_error_classification() {
        assert!(ExponentialBackoff::is_retryable_error(
            &GridError::ConnectionClosed
        ));
        assert!(ExponentialBackoff::is_retryable_error(
            &GridError::Timeout {
                operation: "test".into(),
                duration_secs: 5,
            }
        ));
        assert!(ExponentialBackoff::is_retryable_error(&GridError::Io(
            io::Error::new(io::ErrorKind::ConnectionRefused, "refused")
        )));
        assert!(ExponentialBackoff::is_retryable_error(&GridError::Io(
            io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe")
        )));
        assert!(ExponentialBackoff::is_retryable_error(&GridError::Io(
            io::Error::new(io::ErrorKind::ConnectionReset, "connection reset")
        )));
    }

    #[test]
    fn test_high_attempt_exponent_saturates_instead_of_wrapping_to_zero() {
        let mut backoff = ExponentialBackoff::new(BackoffConfig {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(1000),
            factor: 2.0,
            jitter_ratio: 0.0,
        });
        backoff.attempt = i32::MAX as u32 + 1;
        assert_eq!(backoff.next_delay(), Duration::from_millis(1000));

        let mut zero_initial = ExponentialBackoff::new(BackoffConfig {
            initial: Duration::ZERO,
            max: Duration::from_millis(1000),
            factor: 2.0,
            jitter_ratio: 0.0,
        });
        zero_initial.attempt = 2000;
        assert_eq!(zero_initial.next_delay(), Duration::ZERO);
    }

    #[test]
    fn test_non_finite_or_out_of_range_factor_and_jitter_are_bounded() {
        // NaN jitter must not collapse backoff to 0ms (spin-loop).
        let mut nan_jitter = ExponentialBackoff::new(BackoffConfig {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(1000),
            factor: 2.0,
            jitter_ratio: f64::NAN,
        });
        assert_eq!(nan_jitter.next_delay(), Duration::from_millis(100));

        // Infinite or huge jitter must be clamped instead of overflowing to u64::MAX ms or 0ms.
        for bad_jitter in [f64::INFINITY, f64::NEG_INFINITY, 1e300, -0.5] {
            let mut b = ExponentialBackoff::new(BackoffConfig {
                initial: Duration::from_millis(100),
                max: Duration::from_millis(1000),
                factor: 2.0,
                jitter_ratio: bad_jitter,
            });
            for _ in 0..20 {
                let d = b.next_delay();
                assert!(
                    d <= Duration::from_millis(2000),
                    "delay {d:?} exceeded 2x max for jitter_ratio={bad_jitter}"
                );
                if bad_jitter <= 0.0 || !bad_jitter.is_finite() {
                    assert!(
                        d >= Duration::from_millis(100),
                        "non-finite/negative jitter {bad_jitter} must not collapse delay to {d:?}"
                    );
                }
            }
        }

        // Negative, NaN, or < 1.0 factor must not produce 0ms delays or shrink below initial.
        for bad_factor in [f64::NAN, f64::NEG_INFINITY, -2.0, 0.0, 0.5] {
            let mut b = ExponentialBackoff::new(BackoffConfig {
                initial: Duration::from_millis(100),
                max: Duration::from_millis(1000),
                factor: bad_factor,
                jitter_ratio: 0.0,
            });
            assert_eq!(
                b.next_delay(),
                Duration::from_millis(100),
                "attempt 1 for factor={bad_factor}"
            );
            assert_eq!(
                b.next_delay(),
                Duration::from_millis(100),
                "attempt 2 for factor={bad_factor}"
            );
        }
    }

    #[test]
    fn sub_millisecond_initial_and_max_do_not_collapse_to_zero() {
        let mut backoff = ExponentialBackoff::new(BackoffConfig {
            initial: Duration::from_micros(500),
            max: Duration::from_millis(5),
            factor: 2.0,
            jitter_ratio: 0.0,
        });
        assert_eq!(backoff.next_delay(), Duration::from_micros(500));
        assert_eq!(backoff.next_delay(), Duration::from_millis(1));
        assert_eq!(backoff.next_delay(), Duration::from_millis(2));
        assert_eq!(backoff.next_delay(), Duration::from_millis(4));
        assert_eq!(backoff.next_delay(), Duration::from_millis(5));

        let mut tiny_max = ExponentialBackoff::new(BackoffConfig {
            initial: Duration::from_millis(10),
            max: Duration::from_micros(250),
            factor: 2.0,
            jitter_ratio: 0.0,
        });
        assert_eq!(tiny_max.next_delay(), Duration::from_micros(250));

        let mut ns = ExponentialBackoff::new(BackoffConfig {
            initial: Duration::from_nanos(1),
            max: Duration::from_nanos(8),
            factor: 2.0,
            jitter_ratio: 0.0,
        });
        assert_eq!(ns.next_delay(), Duration::from_nanos(1));
        assert_eq!(ns.next_delay(), Duration::from_nanos(2));
        assert_eq!(ns.next_delay(), Duration::from_nanos(4));
        assert_eq!(ns.next_delay(), Duration::from_nanos(8));
        assert_eq!(ns.next_delay(), Duration::from_nanos(8));
    }

    #[test]
    fn extreme_max_duration_does_not_panic_or_zero() {
        let mut huge = ExponentialBackoff::new(BackoffConfig {
            initial: Duration::MAX,
            max: Duration::MAX,
            factor: 2.0,
            jitter_ratio: 0.0,
        });
        assert!(huge.next_delay() >= Duration::from_secs(1_000_000_000));
    }
}
