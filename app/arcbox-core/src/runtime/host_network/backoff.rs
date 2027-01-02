//! Per-binding exponential retry backoff and transition-only log deduplication
//! for container host port binds.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::time::Instant;

/// Initial retry delay after a container host port bind fails.
pub const INITIAL_BIND_BACKOFF: Duration = Duration::from_secs(2);

/// Upper bound on exponential bind retry delay (matches steady-state reconcile interval).
pub const MAX_BIND_BACKOFF: Duration = Duration::from_secs(30);

/// Protocol-neutral transport key for bind backoff tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BindProtocol {
    Tcp,
    Udp,
}

#[cfg(target_os = "macos")]
impl From<arcbox_net::darwin::inbound_relay::InboundProtocol> for BindProtocol {
    fn from(protocol: arcbox_net::darwin::inbound_relay::InboundProtocol) -> Self {
        match protocol {
            arcbox_net::darwin::inbound_relay::InboundProtocol::Tcp => Self::Tcp,
            arcbox_net::darwin::inbound_relay::InboundProtocol::Udp => Self::Udp,
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl From<arcbox_net::port_forward::Protocol> for BindProtocol {
    fn from(protocol: arcbox_net::port_forward::Protocol) -> Self {
        match protocol {
            arcbox_net::port_forward::Protocol::Tcp => Self::Tcp,
            arcbox_net::port_forward::Protocol::Udp => Self::Udp,
        }
    }
}

/// Identifies one requested host-to-container port binding for retry/backoff tracking.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BindKey {
    pub container_id: String,
    pub host_ip: Ipv4Addr,
    pub host_port: u16,
    pub container_port: u16,
    pub protocol: BindProtocol,
}

/// Outcome of recording a failed bind attempt, used to pace logging and retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureTransition {
    pub should_warn: bool,
    pub next_delay: Duration,
    pub attempts: u32,
}

#[derive(Debug, Clone)]
struct BackoffEntry {
    attempts: u32,
    next_attempt_at: Instant,
    last_error_kind: ErrorKind,
    last_error_message: String,
}

/// Exponential retry delay (`2s -> 4s -> 8s -> 16s -> 30s`) for 1-indexed failure counts.
pub fn backoff_for_attempt(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(4);
    INITIAL_BIND_BACKOFF
        .saturating_mul(1u32 << shift)
        .min(MAX_BIND_BACKOFF)
}

/// Tracks per-binding host port bind failures under `CommitState`.
#[derive(Debug, Default)]
pub struct BindBackoffTracker {
    entries: HashMap<BindKey, BackoffEntry>,
}

impl BindBackoffTracker {
    /// Returns the retry deadline if `key` is still cooling down at `now`.
    pub fn deferred_until(&self, key: &BindKey, now: Instant) -> Option<Instant> {
        self.entries
            .get(key)
            .filter(|e| e.next_attempt_at > now)
            .map(|e| e.next_attempt_at)
    }

    /// Records a failed bind attempt and returns transition metadata.
    pub fn record_failure(
        &mut self,
        key: BindKey,
        error: &std::io::Error,
        now: Instant,
    ) -> FailureTransition {
        let (error_kind, error_message) = (error.kind(), error.to_string());
        if let Some(entry) = self.entries.get_mut(&key) {
            let should_warn =
                entry.last_error_kind != error_kind || entry.last_error_message != error_message;
            entry.attempts = entry.attempts.saturating_add(1);
            let next_delay = backoff_for_attempt(entry.attempts);
            entry.next_attempt_at = now + next_delay;
            entry.last_error_kind = error_kind;
            entry.last_error_message = error_message;
            return FailureTransition {
                should_warn,
                next_delay,
                attempts: entry.attempts,
            };
        }
        let next_delay = backoff_for_attempt(1);
        self.entries.insert(
            key,
            BackoffEntry {
                attempts: 1,
                next_attempt_at: now + next_delay,
                last_error_kind: error_kind,
                last_error_message: error_message,
            },
        );
        FailureTransition {
            should_warn: true,
            next_delay,
            attempts: 1,
        }
    }

    /// Records a failed bind attempt, emitting `WARN` only on state transition.
    pub fn record_and_log_failure(&mut self, key: BindKey, error: &std::io::Error, now: Instant) {
        let (cid, ip, port, proto) = (
            key.container_id.clone(),
            key.host_ip,
            key.host_port,
            key.protocol,
        );
        let t = self.record_failure(key, error, now);
        if t.should_warn {
            tracing::warn!(
                container_id = %cid,
                retry_in_secs = t.next_delay.as_secs(),
                "Failed to bind inbound port {ip}:{port}:{proto:?}: {error}",
            );
        } else {
            tracing::debug!(
                container_id = %cid,
                attempts = t.attempts,
                retry_in_secs = t.next_delay.as_secs(),
                "Failed to bind inbound port {ip}:{port}:{proto:?}: {error}",
            );
        }
    }

    /// Clears a binding's failure state after it binds (or is confirmed live).
    pub fn record_success(&mut self, key: &BindKey) -> bool {
        self.entries.remove(key).is_some()
    }

    /// Clears failure state and logs `INFO` when recovering from a conflict.
    pub fn record_and_log_recovery(&mut self, key: &BindKey) {
        if self.record_success(key) {
            tracing::info!(
                container_id = %key.container_id,
                host_ip = %key.host_ip,
                host_port = key.host_port,
                protocol = ?key.protocol,
                "Recovered previously conflicting inbound port"
            );
        }
    }

    /// Removes all tracked failure entries belonging to `container_id`.
    pub fn clear_container(&mut self, container_id: &str) {
        self.entries
            .retain(|key, _| key.container_id != container_id);
    }

    /// Marks backed-off bindings on a freed `(host_port, protocol)` immediately eligible
    /// across all bind IPs while preserving last-seen error state for log dedup.
    pub fn reset_ports(&mut self, freed: &[(u16, BindProtocol)], now: Instant) {
        if freed.is_empty() {
            return;
        }
        for (key, entry) in &mut self.entries {
            if freed
                .iter()
                .any(|(port, proto)| *port == key.host_port && *proto == key.protocol)
            {
                entry.attempts = 0;
                entry.next_attempt_at = now;
            }
        }
    }

    /// Drops any tracked failure entries no longer in `desired`.
    pub fn retain_keys(&mut self, desired: &HashSet<BindKey>) {
        self.entries.retain(|key, _| desired.contains(key));
    }

    /// Clears all failure entries (on VM retirement or shutdown).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Returns `(failed_bindings, earliest_remaining_retry_delay)` across all active
    /// failure entries, including bindings that were deferred during the current pass.
    pub fn summary(&self, now: Instant) -> (usize, Option<Duration>) {
        let failed_bindings = self.entries.len();
        let next_retry_in = self
            .entries
            .values()
            .map(|entry| entry.next_attempt_at.saturating_duration_since(now))
            .min();
        (failed_bindings, next_retry_in)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(container_id: &str, ip: Ipv4Addr, port: u16, protocol: BindProtocol) -> BindKey {
        BindKey {
            container_id: container_id.to_owned(),
            host_ip: ip,
            host_port: port,
            container_port: port,
            protocol,
        }
    }

    fn in_use() -> std::io::Error {
        std::io::Error::new(ErrorKind::AddrInUse, "address already in use")
    }

    #[test]
    fn exponential_schedule_caps_at_thirty_seconds() {
        let expected = [2, 4, 8, 16, 30, 30, 30];
        for (idx, secs) in expected.into_iter().enumerate() {
            assert_eq!(
                backoff_for_attempt(u32::try_from(idx + 1).unwrap()),
                Duration::from_secs(secs)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn state_transition_warns_only_on_first_or_changed_error() {
        let mut tracker = BindBackoffTracker::default();
        let k = key("c1", Ipv4Addr::LOCALHOST, 5432, BindProtocol::Tcp);
        let t0 = Instant::now();

        let first = tracker.record_failure(k.clone(), &in_use(), t0);
        assert!(first.should_warn);
        assert_eq!(first.next_delay, Duration::from_secs(2));
        assert!(
            tracker
                .deferred_until(&k, t0 + Duration::from_secs(1))
                .is_some()
        );
        assert!(
            tracker
                .deferred_until(&k, t0 + Duration::from_secs(2))
                .is_none()
        );

        // Same error on retry demotes to DEBUG and doubles delay.
        let second = tracker.record_failure(k.clone(), &in_use(), t0 + Duration::from_secs(2));
        assert!(!second.should_warn);
        assert_eq!(second.next_delay, Duration::from_secs(4));

        // Different error kind warns again.
        let perm = std::io::Error::new(ErrorKind::PermissionDenied, "permission denied");
        let third = tracker.record_failure(k.clone(), &perm, t0 + Duration::from_secs(6));
        assert!(third.should_warn);
        assert_eq!(third.next_delay, Duration::from_secs(8));

        assert!(tracker.record_success(&k));
        assert!(!tracker.record_success(&k));
        assert_eq!(tracker.summary(t0 + Duration::from_secs(6)), (0, None));
    }

    #[tokio::test(start_paused = true)]
    async fn early_tick_summary_counts_deferred_bindings_and_picks_earliest_deadline() {
        let mut tracker = BindBackoffTracker::default();
        let a = key("a", Ipv4Addr::LOCALHOST, 5432, BindProtocol::Tcp);
        let b = key("b", Ipv4Addr::LOCALHOST, 5434, BindProtocol::Tcp);
        let t0 = Instant::now();

        // Advance A to a 16s backoff (attempt 4 at t0).
        for _ in 0..4 {
            tracker.record_failure(a.clone(), &in_use(), t0);
        }
        // Fail B once at t0 + 2s -> next_attempt_at = t0 + 4s (2s remaining).
        let t1 = t0 + Duration::from_secs(2);
        tracker.record_failure(b.clone(), &in_use(), t1);

        // At t1, A is deferred (14s left) and B has 2s left: summary counts BOTH.
        assert!(tracker.deferred_until(&a, t1).is_some());
        assert_eq!(tracker.summary(t1), (2, Some(Duration::from_secs(2))));

        // Once B succeeds at t0 + 4s, summary still tracks A's remaining 12s.
        let t2 = t0 + Duration::from_secs(4);
        assert!(tracker.record_success(&b));
        assert_eq!(tracker.summary(t2), (1, Some(Duration::from_secs(12))));
    }

    #[tokio::test(start_paused = true)]
    async fn reset_ports_makes_matching_port_protocol_immediately_eligible_across_ips() {
        let mut tracker = BindBackoffTracker::default();
        let tcp_any = key("c1", Ipv4Addr::UNSPECIFIED, 8080, BindProtocol::Tcp);
        let udp_same = key("c2", Ipv4Addr::LOCALHOST, 8080, BindProtocol::Udp);
        let t0 = Instant::now();

        for _ in 0..3 {
            tracker.record_failure(tcp_any.clone(), &in_use(), t0);
            tracker.record_failure(udp_same.clone(), &in_use(), t0);
        }
        let t1 = t0 + Duration::from_secs(1);
        assert!(tracker.deferred_until(&tcp_any, t1).is_some());
        assert!(tracker.deferred_until(&udp_same, t1).is_some());

        // Freeing TCP:8080 resets 0.0.0.0:8080/Tcp immediately, leaving UDP:8080 untouched.
        tracker.reset_ports(&[(8080, BindProtocol::Tcp)], t1);
        assert!(tracker.deferred_until(&tcp_any, t1).is_none());
        assert!(tracker.deferred_until(&udp_same, t1).is_some());

        // If an external process still occupies TCP:8080, retry restarts at 2s without re-WARNing.
        let retry = tracker.record_failure(tcp_any, &in_use(), t1);
        assert!(!retry.should_warn);
        assert_eq!(retry.next_delay, Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn retain_keys_and_clear_container_prune_obsolete_entries() {
        let mut tracker = BindBackoffTracker::default();
        let k1 = key("c1", Ipv4Addr::LOCALHOST, 5432, BindProtocol::Tcp);
        let k2 = key("c1", Ipv4Addr::LOCALHOST, 5433, BindProtocol::Tcp);
        let k3 = key("c2", Ipv4Addr::LOCALHOST, 5434, BindProtocol::Tcp);
        let t0 = Instant::now();

        for k in [&k1, &k2, &k3] {
            tracker.record_failure(k.clone(), &in_use(), t0);
        }
        tracker.retain_keys(&HashSet::from([k1, k3]));
        assert_eq!(tracker.summary(t0).0, 2);
        tracker.clear_container("c1");
        assert_eq!(tracker.summary(t0).0, 1);
        tracker.clear();
        assert_eq!(tracker.summary(t0), (0, None));
    }
}
