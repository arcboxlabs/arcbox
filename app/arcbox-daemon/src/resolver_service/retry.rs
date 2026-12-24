//! Capped exponential backoff and duplicate-warning suppression for resolver retry loops.

use std::time::Duration;

pub(super) const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(2);
pub(super) const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Outcome of recording a retryable failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RetryDecision {
    /// Whether this failure represents a new or changed condition that should
    /// be logged at `WARN` rather than `DEBUG`.
    pub should_warn: bool,
    /// Delay before the next connection attempt.
    pub delay: Duration,
}

/// Tracks consecutive retry failures so steady-state unavailability (such as an
/// absent privileged helper socket) warns once on transition instead of
/// emitting `WARN` on every retry tick.
#[derive(Debug)]
pub(super) struct RetryState {
    next_delay: Duration,
    last_warned_error: Option<String>,
}

impl Default for RetryState {
    fn default() -> Self {
        Self::new()
    }
}

impl RetryState {
    pub(super) const fn new() -> Self {
        Self {
            next_delay: INITIAL_RETRY_DELAY,
            last_warned_error: None,
        }
    }

    /// Records a connection or session failure and returns whether to emit a
    /// `WARN` log and how long to wait before retrying.
    ///
    /// Emits `should_warn = true` on the first failure after startup or after a
    /// healthy session, and whenever the error message changes (resetting the
    /// backoff to [`INITIAL_RETRY_DELAY`] for the new failure mode). Consecutive
    /// identical failures emit `should_warn = false` and back off exponentially
    /// up to [`MAX_RETRY_DELAY`].
    pub(super) fn record_failure(&mut self, error: &impl std::fmt::Display) -> RetryDecision {
        let message = error.to_string();
        let should_warn = self.last_warned_error.as_deref() != Some(message.as_str());
        if should_warn {
            self.last_warned_error = Some(message);
            self.next_delay = INITIAL_RETRY_DELAY;
        }
        let delay = self.next_delay;
        self.next_delay = self.next_delay.saturating_mul(2).min(MAX_RETRY_DELAY);
        RetryDecision { should_warn, delay }
    }

    /// Marks the session as healthy, resetting backoff and warning suppression.
    ///
    /// Returns `true` if this recovers from a previously warned failure so the
    /// caller can log recovery once.
    pub(super) fn record_success(&mut self) -> bool {
        self.next_delay = INITIAL_RETRY_DELAY;
        self.last_warned_error.take().is_some()
    }

    /// Resets backoff and warning suppression without reporting a recovery
    /// transition (for example when the target VM stops cleanly).
    pub(super) fn reset(&mut self) {
        self.next_delay = INITIAL_RETRY_DELAY;
        self.last_warned_error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(should_warn: bool, secs: u64) -> RetryDecision {
        RetryDecision {
            should_warn,
            delay: Duration::from_secs(secs),
        }
    }

    #[test]
    fn identical_failures_warn_once_and_back_off_to_cap() {
        let mut retry = RetryState::new();
        let err = "helper not reachable: No such file or directory (os error 2)";

        assert_eq!(retry.record_failure(&err), decision(true, 2));
        for secs in [4, 8, 16, 30, 30] {
            assert_eq!(retry.record_failure(&err), decision(false, secs));
        }
    }

    #[test]
    fn changed_error_warns_and_resets_backoff() {
        let mut retry = RetryState::new();
        let missing = "helper not reachable: No such file or directory (os error 2)";
        let incompatible = "helper arcbox-helper 1.0.0 is incompatible; required 1.2.0";

        assert_eq!(retry.record_failure(&missing), decision(true, 2));
        assert_eq!(retry.record_failure(&missing), decision(false, 4));
        assert_eq!(retry.record_failure(&incompatible), decision(true, 2));
        assert_eq!(retry.record_failure(&incompatible), decision(false, 4));
    }

    #[test]
    fn success_reports_recovery_only_after_failure_and_rearms_warning() {
        let mut retry = RetryState::new();
        assert!(!retry.record_success());

        let err = "helper not reachable: Connection refused (os error 61)";
        let _ = retry.record_failure(&err);
        let _ = retry.record_failure(&err);

        assert!(retry.record_success());
        assert!(!retry.record_success());
        assert_eq!(retry.record_failure(&err), decision(true, 2));
    }

    #[test]
    fn reset_clears_state_silently() {
        let mut retry = RetryState::new();
        let err = "guest authority coordinator failed";
        let _ = retry.record_failure(&err);
        let _ = retry.record_failure(&err);

        retry.reset();
        assert!(!retry.record_success());
        assert_eq!(retry.record_failure(&err), decision(true, 2));
    }
}
