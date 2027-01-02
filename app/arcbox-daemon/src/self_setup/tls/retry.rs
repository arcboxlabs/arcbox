//! Capped exponential backoff and duplicate-warning suppression for local CA polling.

use std::time::Duration;

pub(super) const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(5);
pub(super) const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Outcome of recording a retryable CA preparation or status failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RetryDecision {
    /// Whether this failure is a new or changed condition that should log at `WARN`.
    pub should_warn: bool,
    /// Delay before the next poll attempt.
    pub delay: Duration,
}

/// Tracks consecutive CA setup/status failures so steady-state unavailability
/// (such as a locked headless login Keychain or an absent privileged helper)
/// warns once on transition and backs off up to [`MAX_RETRY_DELAY`].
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

    /// Records a failed CA refresh and returns whether to log `WARN` and how long to wait.
    pub(super) fn record_failure(&mut self, error: &str) -> RetryDecision {
        let should_warn = self.last_warned_error.as_deref() != Some(error);
        if should_warn {
            self.last_warned_error = Some(error.to_owned());
            self.next_delay = INITIAL_RETRY_DELAY;
        }
        let delay = self.next_delay;
        self.next_delay = self.next_delay.saturating_mul(2).min(MAX_RETRY_DELAY);
        RetryDecision { should_warn, delay }
    }

    /// Marks the poll as healthy, resetting backoff and warning suppression.
    ///
    /// Returns `true` when recovering from a previously warned failure.
    pub(super) fn record_success(&mut self) -> bool {
        self.next_delay = INITIAL_RETRY_DELAY;
        self.last_warned_error.take().is_some()
    }

    /// Resets backoff and warning suppression after an explicit rotation command.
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
    fn identical_failures_warn_once_and_back_off_to_sixty_seconds() {
        let mut retry = RetryState::new();
        let err = "Local HTTPS is unavailable: default macOS Keychain is locked";

        assert_eq!(retry.record_failure(err), decision(true, 5));
        for secs in [10, 20, 40, 60, 60] {
            assert_eq!(retry.record_failure(err), decision(false, secs));
        }
    }

    #[test]
    fn changed_error_warns_and_resets_backoff() {
        let mut retry = RetryState::new();
        let locked = "Local HTTPS is unavailable: default macOS Keychain is locked";
        let helper = "Local HTTPS is unavailable: helper not reachable";

        assert_eq!(retry.record_failure(locked), decision(true, 5));
        assert_eq!(retry.record_failure(locked), decision(false, 10));
        assert_eq!(retry.record_failure(helper), decision(true, 5));
        assert_eq!(retry.record_failure(helper), decision(false, 10));
    }

    #[test]
    fn success_and_reset_restore_initial_delay() {
        let mut retry = RetryState::new();
        assert!(!retry.record_success());

        let err = "Local HTTPS is unavailable: default macOS Keychain is locked";
        let _ = retry.record_failure(err);
        let _ = retry.record_failure(err);
        assert!(retry.record_success());
        assert!(!retry.record_success());
        assert_eq!(retry.record_failure(err), decision(true, 5));

        let _ = retry.record_failure(err);
        retry.reset();
        assert!(!retry.record_success());
        assert_eq!(retry.record_failure(err), decision(true, 5));
    }
}
