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
