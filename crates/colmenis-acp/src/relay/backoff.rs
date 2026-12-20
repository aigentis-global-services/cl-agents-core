//! Reconnect backoff policy for the relay client.
//!
//! The relay connection is retried forever: capped exponential backoff with
//! full jitter. Only a Shutdown command (or a terminal configuration error at
//! startup) ends the loop. The cap bounds both the wait between attempts and
//! how often a long outage is logged.
use std::time::Duration;

/// Ceiling of the first retry; doubled after every consecutive failure.
pub(crate) const RECONNECT_BASE_DELAY: Duration = Duration::from_secs(1);
/// Default cap on the delay between reconnect attempts.
pub(crate) const RECONNECT_MAX_DELAY_DEFAULT: Duration = Duration::from_secs(60);
/// Environment variable overriding the cap, in whole seconds (minimum 1).
pub(crate) const RECONNECT_MAX_DELAY_ENV: &str = "COLMENIS_ACP_RECONNECT_MAX_DELAY_SECS";
/// Floor applied after jitter so a sample near zero cannot drive a tight
/// reconnect loop against a relay that is down.
pub(crate) const MIN_RECONNECT_DELAY: Duration = Duration::from_millis(100);
/// Consecutive failed attempts between WARN-level reports of an ongoing outage.
pub(crate) const RECONNECT_WARN_EVERY: u32 = 10;

/// Capped exponential backoff with full jitter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReconnectPolicy {
    pub(crate) base: Duration,
    pub(crate) max_delay: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base: RECONNECT_BASE_DELAY,
            max_delay: RECONNECT_MAX_DELAY_DEFAULT,
        }
    }
}

impl ReconnectPolicy {
    /// Policy with the cap read from [`RECONNECT_MAX_DELAY_ENV`].
    pub(crate) fn from_env() -> Self {
        Self::from_max_delay_var(std::env::var(RECONNECT_MAX_DELAY_ENV).ok().as_deref())
    }

    /// Policy for a raw environment value: a whole number of seconds (at least
    /// 1); anything unparsable keeps the default cap.
    pub(crate) fn from_max_delay_var(raw: Option<&str>) -> Self {
        let max_delay = raw
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|secs| Duration::from_secs(secs.max(1)))
            .unwrap_or(RECONNECT_MAX_DELAY_DEFAULT);
        Self {
            base: RECONNECT_BASE_DELAY,
            max_delay,
        }
    }

    /// Upper bound of the wait after `failures` consecutive failed attempts:
    /// `base * 2^(failures - 1)`, never above the cap.
    pub(crate) fn ceiling(&self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(31);
        self.base
            .checked_mul(1u32 << doublings)
            .unwrap_or(self.max_delay)
            .min(self.max_delay)
    }

    /// Wait before the next attempt: a uniform share (`sample` in `[0, 1]`) of
    /// the ceiling ("full jitter"), floored at [`MIN_RECONNECT_DELAY`] and
    /// never above the cap. `sample` is injected so the policy is testable
    /// without randomness.
    pub(crate) fn delay(&self, failures: u32, sample: f64) -> Duration {
        let sample = if sample.is_finite() {
            sample.clamp(0.0, 1.0)
        } else {
            0.5
        };
        self.ceiling(failures)
            .mul_f64(sample)
            .max(MIN_RECONNECT_DELAY)
            .min(self.max_delay)
    }
}

/// Whether the report for this attempt of one outage is a WARN: the 10th
/// consecutive failure and every 10th after it. Every other attempt is INFO.
pub(crate) fn warn_on_attempt(attempt: u32) -> bool {
    attempt >= RECONNECT_WARN_EVERY && attempt.is_multiple_of(RECONNECT_WARN_EVERY)
}
