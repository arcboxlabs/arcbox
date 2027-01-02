//! Refreshes the guest index and withdraws it before a cancelled request can outlive the service.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use arcbox_core::Runtime;
use arcbox_engine::{agent_client::AgentClient, vm::VmIncarnation, vm_lifecycle::VmLifecycleState};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::context::DaemonContext;

/// Fast initial convergence interval (before the built-in index route settles)
/// and per-RPC deadline.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Low-frequency steady-state keepalive cadence once the built-in apex route
/// has settled on the current VM incarnation (`P-05`).
const STEADY_POLL_INTERVAL: Duration = Duration::from_secs(60);

pub async fn start(ctx: &DaemonContext, runtime: &Arc<Runtime>) {
    ctx.web_index_service
        .start(run(
            RuntimeSource::new(Arc::clone(runtime)),
            runtime.subscribe_system_vm_state(),
            runtime.network_manager().subscribe_dns_registry(),
            ctx.shutdown.clone(),
        ))
        .await;
}

/// Exponential backoff for `web_index` keepalive polling.
///
/// Consecutive unsettled (`Ok(false)`) and settled (`Ok(true)`) polls both back
/// off toward [`STEADY_POLL_INTERVAL`]; real state transitions (settled→unsettled,
/// VM restart, authority change, error, or cancel) reset to [`POLL_INTERVAL`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PollBackoff {
    delay: Duration,
    last_settled: Option<bool>,
}

impl PollBackoff {
    const fn new() -> Self {
        Self {
            delay: POLL_INTERVAL,
            last_settled: None,
        }
    }

    const fn delay(&self) -> Duration {
        self.delay
    }

    fn reset(&mut self) {
        self.delay = POLL_INTERVAL;
        self.last_settled = None;
    }

    fn record(&mut self, settled: bool) -> Duration {
        self.delay = match (self.last_settled, settled) {
            (None | Some(true), false) => POLL_INTERVAL,
            (Some(false), false) | (Some(true), true) => (self.delay * 2).min(STEADY_POLL_INTERVAL),
            (None | Some(false), true) => (POLL_INTERVAL * 2).min(STEADY_POLL_INTERVAL),
        };
        self.last_settled = Some(settled);
        self.delay
    }
}

trait IndexSource: Send + Sync {
    fn refresh(&self, cancelled: &CancellationToken) -> impl Future<Output = Result<bool>> + Send;
    fn withdraw(&self) -> impl Future<Output = ()> + Send;
    fn disconnect(&self);
    fn authority_revision(&self) -> u64;
}

struct RuntimeSource {
    runtime: Arc<Runtime>,
    agent: std::sync::Mutex<Option<(VmIncarnation, AgentClient)>>,
}

impl RuntimeSource {
    fn new(runtime: Arc<Runtime>) -> Self {
        Self {
            runtime,
            agent: std::sync::Mutex::new(None),
        }
    }
}

impl IndexSource for RuntimeSource {
    async fn refresh(&self, cancelled: &CancellationToken) -> Result<bool> {
        let cached = self
            .agent
            .lock()
            .expect("web_index agent cache lock poisoned")
            .take();
        let (incarnation, agent, settled) = self
            .runtime
            .refresh_web_index_keepalive(cached, cancelled)
            .await?;
        *self
            .agent
            .lock()
            .expect("web_index agent cache lock poisoned") = Some((incarnation, agent));
        Ok(settled)
    }

    async fn withdraw(&self) {
        self.runtime.withdraw_web_index().await;
    }

    fn disconnect(&self) {
        *self
            .agent
            .lock()
            .expect("web_index agent cache lock poisoned") = None;
    }

    fn authority_revision(&self) -> u64 {
        self.runtime
            .network_manager()
            .dns_registry()
            .read()
            .expect("DNS registry lock poisoned")
            .instance_authorities()
            .0
    }
}

async fn refresh(source: &impl IndexSource, cancelled: &CancellationToken) -> Result<bool> {
    anyhow::ensure!(!cancelled.is_cancelled(), "index refresh cancelled");
    source.refresh(cancelled).await
}

/// Waits until the host DNS instance-authority revision advances, ignoring
/// unrelated DNS registry churn (such as container starts/stops).
async fn wait_authority_change(
    changes: &mut watch::Receiver<u64>,
    source: &impl IndexSource,
    seen_authority: &mut u64,
) {
    loop {
        if changes.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        // Drop the watch borrow before acquiring the DNS registry lock.
        let _ = *changes.borrow_and_update();
        let current = source.authority_revision();
        if current != *seen_authority {
            *seen_authority = current;
            return;
        }
    }
}

async fn run(
    source: impl IndexSource,
    mut vm: watch::Receiver<VmLifecycleState>,
    mut dns_changes: watch::Receiver<u64>,
    shutdown: CancellationToken,
) -> Result<()> {
    let _ = *dns_changes.borrow_and_update();
    let mut seen_authority = source.authority_revision();
    let mut backoff = PollBackoff::new();
    while !shutdown.is_cancelled() {
        let ready = vm.borrow_and_update().is_ready();
        if !ready {
            backoff.reset();
            source.disconnect();
            source.withdraw().await;
        } else {
            let cancelled = shutdown.child_token();
            let operation = refresh(&source, &cancelled);
            tokio::pin!(operation);
            let mut vm_interrupted = false;
            let result = tokio::select! {
                biased;
                () = cancelled.cancelled() => None,
                _ = vm.changed() => {
                    vm_interrupted = true;
                    None
                }
                () = tokio::time::sleep(POLL_INTERVAL) => None,
                result = &mut operation => Some(result),
            };
            match result {
                Some(Ok(settled)) => {
                    backoff.record(settled);
                }
                Some(Err(error)) => {
                    backoff.reset();
                    source.disconnect();
                    source.withdraw().await;
                    tracing::debug!(%error, "guest index refresh failed");
                }
                None => {
                    backoff.reset();
                    source.disconnect();
                    cancelled.cancel();
                    // The request may hold the commit lock; poll its cleanup while withdrawing.
                    let (result, ()) = tokio::join!(operation, source.withdraw());
                    if let Err(error) = result {
                        tracing::debug!(%error, "guest index refresh cancelled");
                    }
                    if vm_interrupted && !shutdown.is_cancelled() && vm.borrow().is_ready() {
                        continue;
                    }
                }
            }
        }
        let active = vm.borrow().is_ready();
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            changed = vm.changed() => {
                if changed.is_err() {
                    break;
                }
                backoff.reset();
                source.disconnect();
            }
            () = wait_authority_change(&mut dns_changes, &source, &mut seen_authority), if active => {
                backoff.reset();
            }
            () = tokio::time::sleep(backoff.delay()), if active => {}
        }
    }
    source.disconnect();
    source.withdraw().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use tokio::sync::{Mutex, Notify};

    #[derive(Default)]
    struct Source {
        commit: Mutex<()>,
        started: Notify,
        cancelled: Notify,
        withdrawn: Notify,
        release: Notify,
        joined: AtomicBool,
        published: AtomicBool,
        settled: AtomicBool,
        authority_rev: AtomicU64,
        attempts: AtomicUsize,
        disconnects: AtomicUsize,
        fail: AtomicBool,
        pending: AtomicBool,
    }

    impl IndexSource for Arc<Source> {
        async fn refresh(&self, cancelled: &CancellationToken) -> Result<bool> {
            let _commit = self.commit.lock().await;
            self.attempts.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            if self.pending.load(Ordering::SeqCst) {
                cancelled.cancelled().await;
                self.cancelled.notify_one();
                self.release.notified().await;
                self.joined.store(true, Ordering::SeqCst);
                anyhow::bail!("cancelled");
            }
            anyhow::ensure!(!self.fail.load(Ordering::SeqCst), "source failed");
            self.published.store(true, Ordering::SeqCst);
            Ok(self.settled.load(Ordering::SeqCst))
        }

        async fn withdraw(&self) {
            let _commit = self.commit.lock().await;
            self.published.store(false, Ordering::SeqCst);
            self.withdrawn.notify_one();
        }

        fn disconnect(&self) {
            self.disconnects.fetch_add(1, Ordering::SeqCst);
        }

        fn authority_revision(&self) -> u64 {
            self.authority_rev.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn poll_backoff_schedule_and_resets() {
        let mut backoff = PollBackoff::new();
        assert_eq!(backoff.delay(), POLL_INTERVAL);
        let unsettled: Vec<u64> = (0..7).map(|_| backoff.record(false).as_secs()).collect();
        assert_eq!(unsettled, [2, 4, 8, 16, 32, 60, 60]);
        let settled: Vec<u64> = (0..6).map(|_| backoff.record(true).as_secs()).collect();
        assert_eq!(settled, [4, 8, 16, 32, 60, 60]);
        assert_eq!(backoff.record(false), POLL_INTERVAL);
        assert_eq!(backoff.record(false), Duration::from_secs(4));
        assert_eq!(backoff.record(false), Duration::from_secs(8));
        backoff.reset();
        assert_eq!(backoff.delay(), POLL_INTERVAL);
        assert_eq!(backoff.record(false), POLL_INTERVAL);
        assert_eq!(backoff.record(false), Duration::from_secs(4));
        backoff.reset();
        assert_eq!(backoff.record(true), Duration::from_secs(4));
    }

    #[tokio::test]
    async fn cancellation_before_the_first_poll_does_not_start_a_request() {
        let source = Arc::new(Source::default());
        let cancelled = CancellationToken::new();
        let operation = refresh(&source, &cancelled);
        cancelled.cancel();
        assert_eq!(
            operation.await.unwrap_err().to_string(),
            "index refresh cancelled"
        );
        assert_eq!(source.attempts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn source_failure_withdraws_and_the_next_snapshot_recovers() {
        let source = Arc::new(Source::default());
        source.published.store(true, Ordering::SeqCst);
        source.fail.store(true, Ordering::SeqCst);
        let (sender, vm) = watch::channel(VmLifecycleState::Stopped);
        let (_dns_tx, dns_rx) = watch::channel(0u64);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(run(source.clone(), vm, dns_rx, shutdown.clone()));
        source.withdrawn.notified().await;
        assert!(!source.published.load(Ordering::SeqCst));
        assert_eq!(source.attempts.load(Ordering::SeqCst), 0);
        sender.send_replace(VmLifecycleState::Running);
        source.started.notified().await;
        source.withdrawn.notified().await;
        assert!(!source.published.load(Ordering::SeqCst));
        source.fail.store(false, Ordering::SeqCst);
        tokio::time::advance(POLL_INTERVAL).await;
        source.started.notified().await;
        assert!(source.published.load(Ordering::SeqCst));
        sender.send_replace(VmLifecycleState::Stopped);
        source.withdrawn.notified().await;
        assert!(!source.published.load(Ordering::SeqCst));
        shutdown.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn interruptions_join_the_request_while_withdrawal_waits_for_its_lock() {
        for stop in ["shutdown", "vm", "timeout"] {
            let source = Arc::new(Source::default());
            source.pending.store(true, Ordering::SeqCst);
            source.published.store(true, Ordering::SeqCst);
            let (sender, vm) = watch::channel(VmLifecycleState::Running);
            let (_dns_tx, dns_rx) = watch::channel(0u64);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run(source.clone(), vm, dns_rx, shutdown.clone()));
            source.started.notified().await;
            match stop {
                "shutdown" => shutdown.cancel(),
                "vm" => {
                    sender.send_replace(VmLifecycleState::Stopped);
                }
                _ => tokio::time::advance(POLL_INTERVAL).await,
            }
            source.cancelled.notified().await;
            if stop == "timeout" {
                sender.send_replace(VmLifecycleState::Stopped);
            }
            assert!(!task.is_finished(), "{stop}");
            source.release.notify_one();
            source.withdrawn.notified().await;
            assert!(source.joined.load(Ordering::SeqCst), "{stop}");
            assert!(!source.published.load(Ordering::SeqCst), "{stop}");
            shutdown.cancel();
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fast_initial_convergence_backs_off_once_settled_and_resets_on_vm_change() {
        let source = Arc::new(Source::default());
        let (sender, vm) = watch::channel(VmLifecycleState::Stopped);
        let (_dns_tx, dns_rx) = watch::channel(0u64);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(run(source.clone(), vm, dns_rx, shutdown.clone()));
        source.withdrawn.notified().await;

        // Stopped VM sleeps at 0 Hz (0 attempts over 1 hour).
        tokio::time::sleep(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 0);

        // Initial unsettled poll sleeps 2s so a soon-ready guest converges quickly.
        sender.send_replace(VmLifecycleState::Running);
        source.started.notified().await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 1);

        // Once settled (`settled == true`), cadence backs off (4s -> 8s -> 16s -> 32s -> 60s).
        source.settled.store(true, Ordering::SeqCst);
        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 2);

        // 2s later: still parked because backoff is now 4s.
        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 2);

        // Another 2s (total 4s): attempt 3 fires and advances backoff to 8s.
        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 3);

        // Advance through steady-state (1 hour = 3600s): at 60s cap, <= ~65 polls total instead of 1800.
        tokio::time::sleep(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        let steady_attempts = source.attempts.load(Ordering::SeqCst);
        assert!(
            (60..=70).contains(&steady_attempts),
            "expected ~60s steady-state cadence, got {steady_attempts} attempts in 1h"
        );

        // VM state change immediately disconnects the cached client and resets cadence to 2s.
        let disconnects_before = source.disconnects.load(Ordering::SeqCst);
        source.settled.store(false, Ordering::SeqCst);
        sender.send_replace(VmLifecycleState::Running);
        source.started.notified().await;
        tokio::task::yield_now().await;
        assert!(source.disconnects.load(Ordering::SeqCst) > disconnects_before);
        let after_reset = source.attempts.load(Ordering::SeqCst);

        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), after_reset + 1);

        shutdown.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn unsettled_polls_back_off_and_wake_immediately_on_authority_change() {
        let source = Arc::new(Source::default());
        let (_vm_tx, vm) = watch::channel(VmLifecycleState::Running);
        let (dns_tx, dns_rx) = watch::channel(0u64);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(run(source.clone(), vm, dns_rx, shutdown.clone()));

        source.started.notified().await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 1);

        // 2s -> attempt 2; next delay is 4s so +2s stays parked, +4s fires attempt 3.
        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 2);
        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 2);
        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), 3);

        // 1 hour unsettled caps at 60s (~60 polls instead of 1800).
        tokio::time::sleep(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        let unsettled = source.attempts.load(Ordering::SeqCst);
        assert!((60..=70).contains(&unsettled), "got {unsettled} attempts");

        // Unrelated DNS churn must not wake; authority revision change wakes and resets to 2s.
        dns_tx.send_replace(1);
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), unsettled);

        source.authority_rev.store(1, Ordering::SeqCst);
        dns_tx.send_replace(2);
        source.started.notified().await;
        tokio::task::yield_now().await;
        let after_wake = source.attempts.load(Ordering::SeqCst);
        assert_eq!(after_wake, unsettled + 1);

        source.settled.store(true, Ordering::SeqCst);
        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), after_wake + 1);

        // Settled -> unsettled resets delay back to 2s.
        tokio::time::sleep(Duration::from_secs(300)).await;
        tokio::task::yield_now().await;
        source.settled.store(false, Ordering::SeqCst);
        tokio::time::sleep(STEADY_POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        let after_drop = source.attempts.load(Ordering::SeqCst);
        tokio::time::sleep(POLL_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(source.attempts.load(Ordering::SeqCst), after_drop + 1);

        shutdown.cancel();
        task.await.unwrap().unwrap();
    }
}
