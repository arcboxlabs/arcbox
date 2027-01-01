//! Recover the published private identity and report HTTPS trust independently of VM startup.

use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use arcbox_connect::v1::{
    LocalHttpsStatus,
    local_https_status::{CertificateState, TrustState},
};
use arcbox_constants::paths::guest::{TLS, TLS_CA_CERT};
use arcbox_core::local_https::Status;
use arcbox_local_ca::{KeychainAuthority, PublicAuthority, Publication};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::context::DaemonContext;

const STATUS_INTERVAL: Duration = Duration::from_secs(5);
const DISABLED_MESSAGE: &str = "Local HTTPS is disabled by configuration ([tls] enabled = false).";

mod retry;
mod rotation;

/// Publishes an explicit disabled status when `[tls] enabled = false`.
pub fn mark_disabled(ctx: &DaemonContext) {
    record_disabled(&ctx.setup_state);
}

fn record_disabled(state: &arcbox_api::SetupState) {
    state.set_local_https(LocalHttpsStatus {
        trust_state: TrustState::Unavailable.into(),
        message: DISABLED_MESSAGE.into(),
        ..Default::default()
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollLog {
    None,
    Warn { retry_secs: u64 },
    Debug { retry_secs: u64 },
    Recovered,
}

fn classify_poll_status(
    retry: &mut retry::RetryState,
    status: &LocalHttpsStatus,
) -> (Duration, PollLog) {
    if status.trust_state == TrustState::Error {
        let decision = retry.record_failure(&status.message);
        let retry_secs = decision.delay.as_secs();
        let log = if decision.should_warn {
            PollLog::Warn { retry_secs }
        } else {
            PollLog::Debug { retry_secs }
        };
        (decision.delay, log)
    } else if status.certificate_state == CertificateState::Missing {
        // Reached when another process holds `operation.lock` (`OperationInProgress`)
        // before any CA exists in Keychain: recheck after the standard interval without
        // logging false recovery or clearing duplicate-warning suppression.
        (STATUS_INTERVAL, PollLog::None)
    } else if retry.record_success() {
        (STATUS_INTERVAL, PollLog::Recovered)
    } else {
        (STATUS_INTERVAL, PollLog::None)
    }
}

fn observe_poll_status(retry: &mut retry::RetryState, status: &LocalHttpsStatus) -> Duration {
    let (delay, log) = classify_poll_status(retry, status);
    match log {
        PollLog::Warn { retry_secs } => {
            tracing::warn!(
                message = %status.message,
                retry_secs,
                "Local HTTPS setup unavailable; backing off"
            );
        }
        PollLog::Debug { retry_secs } => {
            tracing::debug!(
                message = %status.message,
                retry_secs,
                "Local HTTPS setup still unavailable"
            );
        }
        PollLog::Recovered => {
            tracing::info!(
                message = %status.message,
                "Local HTTPS setup recovered"
            );
        }
        PollLog::None => {}
    }
    delay
}

/// Keeps CA failures visible without preventing ordinary container startup.
pub fn prepare(ctx: &DaemonContext) {
    let data_dir = ctx.layout.data_dir.clone();
    let dir = data_dir.join(TLS);
    let state = Arc::clone(&ctx.setup_state);
    let authority = ctx.local_ca.clone();
    let shutdown = ctx.shutdown.clone();
    let commands = state
        .local_ca
        .register()
        .expect("TLS worker is registered once during runtime initialization");
    state.set_local_https(LocalHttpsStatus {
        message: "Preparing the local HTTPS certificate.".into(),
        ..Default::default()
    });
    tokio::spawn(async move {
        monitor_with_delay(
            &shutdown,
            commands,
            retry::RetryState::new(),
            |mut retry, command| {
                let data_dir = data_dir.clone();
                let dir = dir.clone();
                let authority = authority.clone();
                let state = Arc::clone(&state);
                async move {
                    if let Some(command) = command {
                        rotation::execute(&data_dir, &dir, &authority, &state, command).await;
                        retry.reset();
                        (retry, STATUS_INTERVAL)
                    } else {
                        let status = refresh(&data_dir, &dir, &authority).await;
                        let next_delay = observe_poll_status(&mut retry, &status);
                        if *state.current().local_https != status {
                            state.set_local_https(status);
                        }
                        (retry, next_delay)
                    }
                }
            },
        )
        .await;
    });
}

pub(super) fn sync_system_tls_share(data_dir: &Path) -> Result<()> {
    let share_tls_dir = arcbox_constants::paths::share_system_dir(data_dir).join(TLS);
    if share_tls_dir.try_exists()? {
        arcbox_local_ca::remove_shared_private_key(&share_tls_dir)?;
    }
    arcbox_engine::machine::prepare_guest_shares(
        data_dir,
        arcbox_engine::GuestShareRole::SystemVm,
    )?;
    Ok(())
}

async fn refresh(
    data_dir: &Path,
    dir: &Path,
    authority: &watch::Sender<Option<Arc<KeychainAuthority>>>,
) -> LocalHttpsStatus {
    let mut active = authority.borrow().clone();
    let prepared = tokio::task::spawn_blocking({
        let data_dir = data_dir.to_owned();
        let dir = dir.to_owned();
        move || {
            let operation = match arcbox_local_ca::lock_profile(&dir) {
                Ok(operation) => operation,
                Err(error) => return (active, Err(error.into()), None),
            };
            let prepared = (|| -> Result<_> {
                std::fs::create_dir_all(&dir)?;
                arcbox_local_ca::remove_shared_private_key(&dir)?;
                if let Some(existing) = active.as_ref()
                    && can_reuse_active(&data_dir, &dir, existing)?
                {
                    return Ok((Arc::clone(existing), Publication::Published));
                }
                let authority = KeychainAuthority::open(&dir)?;
                let publication = authority.publish(&dir)?;
                sync_system_tls_share(&data_dir)?;
                Ok((Arc::new(authority), publication))
            })();
            let result = reconcile(&mut active, prepared, |authority| {
                is_published(&dir, authority)
            });
            (active, result, Some(operation))
        }
    })
    .await
    .context("CA preparation task failed");
    let (result, _operation) = match prepared {
        Ok((active, result, operation)) => {
            authority.send_replace(active);
            (result, operation)
        }
        Err(error) => {
            authority.send_replace(None);
            (Err(error), None)
        }
    };
    if let Err(error) = result {
        if matches!(
            error.downcast_ref::<arcbox_local_ca::Error>(),
            Some(arcbox_local_ca::Error::OperationInProgress)
        ) {
            return inspect(dir).await;
        }
        return failed(format!("{error:#}"));
    }
    inspect(dir).await
}

fn can_reuse_active(data_dir: &Path, dir: &Path, existing: &KeychainAuthority) -> Result<bool> {
    if !KeychainAuthority::default_keychain_is_unlocked()? {
        return Err(arcbox_local_ca::Error::KeychainLocked.into());
    }
    let share_tls_dir = arcbox_constants::paths::share_system_dir(data_dir).join(TLS);
    if !is_published(dir, existing)? || !is_published(&share_tls_dir, existing)? {
        return Ok(false);
    }
    Ok(KeychainAuthority::existing_certificate(dir)?.as_deref() == Some(existing.public().der()))
}

fn is_published(dir: &Path, authority: &KeychainAuthority) -> Result<bool> {
    match std::fs::read(dir.join(TLS_CA_CERT)) {
        Ok(pem) => Ok(PublicAuthority::from_pem(&pem)?.der() == authority.public().der()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn reconcile<A>(
    active: &mut Option<Arc<A>>,
    prepared: Result<(Arc<A>, Publication)>,
    is_published: impl Fn(&A) -> Result<bool>,
) -> Result<()> {
    // Preserve the Arc for the same root so in-flight signatures remain current.
    if let Some(previous) = active.take()
        && is_published(&previous)?
    {
        *active = Some(previous);
    }
    let (candidate, publication) = prepared?;
    if active.is_none() && publication == Publication::Published {
        ensure!(
            is_published(&candidate)?,
            "the published local CA changed during preparation"
        );
        *active = Some(candidate);
    }
    Ok(())
}

fn failed(error: String) -> LocalHttpsStatus {
    LocalHttpsStatus {
        trust_state: TrustState::Error.into(),
        message: format!("Local HTTPS is unavailable: {error}"),
        ..Default::default()
    }
}

async fn inspect(dir: &Path) -> LocalHttpsStatus {
    match Status::inspect(dir).await {
        Ok(status) => status.into(),
        Err(error) => failed(error.to_string()),
    }
}

#[cfg(test)]
async fn monitor<C, F: Future<Output = ()>>(
    shutdown: &CancellationToken,
    commands: mpsc::Receiver<C>,
    mut apply: impl FnMut(Option<C>) -> F,
) {
    monitor_with_delay(shutdown, commands, (), |(), command| {
        let future = apply(command);
        async move {
            future.await;
            ((), STATUS_INTERVAL)
        }
    })
    .await;
}

async fn monitor_with_delay<C, S, F: Future<Output = (S, Duration)>>(
    shutdown: &CancellationToken,
    mut commands: mpsc::Receiver<C>,
    mut state: S,
    mut apply: impl FnMut(S, Option<C>) -> F,
) {
    let mut next_delay = Duration::ZERO;
    loop {
        let sleep = tokio::time::sleep(next_delay);
        tokio::pin!(sleep);
        let command = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            Some(command) = commands.recv() => Some(command),
            () = &mut sleep => None,
        };
        // Finish accepted work before shutdown so blocking mutations retain their lock and result.
        (state, next_delay) = apply(state, command).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcbox_api::{SetupPhase, SetupState};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn preparation_recovers_and_preserves_only_the_published_authority() {
        let mut active = None::<Arc<u8>>;
        assert!(
            reconcile(
                &mut active,
                Err(anyhow::anyhow!("Keychain locked")),
                |_| Ok(false)
            )
            .is_err()
        );
        assert!(active.is_none());

        let original = Arc::new(1);
        reconcile(
            &mut active,
            Ok((Arc::clone(&original), Publication::Published)),
            |authority| Ok(*authority == 1),
        )
        .unwrap();
        assert!(Arc::ptr_eq(active.as_ref().unwrap(), &original));
        reconcile(
            &mut active,
            Ok((Arc::new(1), Publication::Published)),
            |authority| Ok(*authority == 1),
        )
        .unwrap();
        assert!(Arc::ptr_eq(active.as_ref().unwrap(), &original));

        assert!(
            reconcile(
                &mut active,
                Err(anyhow::anyhow!("Keychain locked")),
                |authority| { Ok(*authority == 1) }
            )
            .is_err()
        );
        assert!(Arc::ptr_eq(active.as_ref().unwrap(), &original));
        assert!(
            reconcile(
                &mut active,
                Err(anyhow::anyhow!("Keychain locked")),
                |_| Ok(false)
            )
            .is_err()
        );
        assert!(active.is_none());
    }

    #[test]
    fn unpublished_replacements_never_become_active() {
        let original = Arc::new(1_u8);
        let mut active = Some(Arc::clone(&original));
        reconcile(
            &mut active,
            Ok((Arc::new(2), Publication::AwaitingRevocation)),
            |authority| Ok(*authority == 1),
        )
        .unwrap();
        assert!(Arc::ptr_eq(active.as_ref().unwrap(), &original));

        reconcile(
            &mut active,
            Ok((Arc::new(2), Publication::AwaitingRevocation)),
            |authority| Ok(*authority == 2),
        )
        .unwrap();
        assert!(active.is_none());
        assert!(
            reconcile(
                &mut active,
                Ok((Arc::new(2), Publication::Published)),
                |_| Ok(false),
            )
            .is_err()
        );
        assert!(active.is_none());
        reconcile(
            &mut active,
            Ok((Arc::new(2), Publication::Published)),
            |authority| Ok(*authority == 2),
        )
        .unwrap();
        assert_eq!(active.as_deref(), Some(&2));
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_and_trust_errors_recover_without_changing_docker_readiness() {
        for vm_running in [false, true] {
            let state = Arc::new(SetupState::new());
            state.set_phase(SetupPhase::Ready, "Daemon ready");
            state.set_vm_running(vm_running);
            let shutdown = CancellationToken::new();
            let inspections = Arc::new(AtomicUsize::new(0));
            let (_sender, commands) = mpsc::channel::<()>(1);
            let task = tokio::spawn({
                let state = Arc::clone(&state);
                let shutdown = shutdown.clone();
                let inspections = Arc::clone(&inspections);
                async move {
                    monitor(&shutdown, commands, |_| {
                        let status = match inspections.fetch_add(1, Ordering::SeqCst) {
                            0 => failed("Keychain locked".into()),
                            1 => LocalHttpsStatus {
                                trust_state: TrustState::Untrusted.into(),
                                ..Default::default()
                            },
                            2 => failed("helper disconnected".into()),
                            _ => LocalHttpsStatus {
                                trust_state: TrustState::Trusted.into(),
                                ..Default::default()
                            },
                        };
                        state.set_local_https(status);
                        std::future::ready(())
                    })
                    .await;
                }
            });
            for expected in [
                TrustState::Error,
                TrustState::Untrusted,
                TrustState::Error,
                TrustState::Trusted,
            ] {
                tokio::task::yield_now().await;
                let current = state.current();
                assert_eq!(current.local_https.trust_state, expected);
                assert_eq!(current.phase, SetupPhase::Ready);
                assert_eq!(current.vm_running, vm_running);
                tokio::time::advance(STATUS_INTERVAL).await;
            }
            shutdown.cancel();
            task.await.unwrap();
            let stopped_at = inspections.load(Ordering::SeqCst);
            tokio::time::advance(STATUS_INTERVAL).await;
            assert_eq!(inspections.load(Ordering::SeqCst), stopped_at);
            let current = state.current();
            assert_eq!(current.phase, SetupPhase::Ready);
            assert_eq!(current.vm_running, vm_running);
        }
    }

    #[tokio::test]
    async fn shutdown_waits_for_an_accepted_mutation() {
        let shutdown = CancellationToken::new();
        let (sender, commands) = mpsc::channel(1);
        let (started, entered) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel();
        let (reply, response) = tokio::sync::oneshot::channel();
        sender.send((started, finished, reply)).await.unwrap();
        let task = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                monitor(&shutdown, commands, |command| async move {
                    if let Some((started, finished, reply)) = command {
                        started.send(()).unwrap();
                        finished.await.unwrap();
                        reply.send(()).unwrap();
                    }
                })
                .await;
            }
        });
        entered.await.unwrap();
        shutdown.cancel();
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        finish.send(()).unwrap();
        response.await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn consecutive_failures_back_off_and_commands_reset_the_schedule() {
        let shutdown = CancellationToken::new();
        let (sender, commands) = mpsc::channel::<()>(1);
        let polls = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn({
            let shutdown = shutdown.clone();
            let polls = Arc::clone(&polls);
            async move {
                monitor_with_delay(
                    &shutdown,
                    commands,
                    retry::RetryState::new(),
                    |mut retry, command| {
                        let delay = if command.is_some() {
                            retry.reset();
                            STATUS_INTERVAL
                        } else {
                            polls.fetch_add(1, Ordering::SeqCst);
                            retry.record_failure("Keychain locked").delay
                        };
                        std::future::ready((retry, delay))
                    },
                )
                .await;
            }
        });

        tokio::task::yield_now().await;
        assert_eq!(polls.load(Ordering::SeqCst), 1);

        for (expected_polls, step_secs) in [(2, 5), (3, 10), (4, 20), (5, 40), (6, 60)] {
            tokio::time::advance(Duration::from_secs(step_secs - 1)).await;
            tokio::task::yield_now().await;
            assert_eq!(polls.load(Ordering::SeqCst), expected_polls - 1);

            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            assert_eq!(polls.load(Ordering::SeqCst), expected_polls);
        }

        // An explicit command runs immediately and resets the next poll back to 5s.
        sender.send(()).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(polls.load(Ordering::SeqCst), 6);

        tokio::time::advance(STATUS_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(polls.load(Ordering::SeqCst), 7);

        shutdown.cancel();
        task.await.unwrap();
    }

    #[test]
    fn disabled_tls_reports_unavailable_status_without_registering_ca_worker() {
        let state = SetupState::new();
        record_disabled(&state);
        let current = state.current();
        assert_eq!(current.local_https.trust_state, TrustState::Unavailable);
        assert_eq!(current.local_https.message, DISABLED_MESSAGE);
        // Because the worker was never registered, rotation control stays unregistered.
        assert!(state.local_ca.register().is_ok());
    }

    #[test]
    fn missing_certificate_during_operation_in_progress_does_not_falsely_recover_or_rewarn() {
        let mut retry = retry::RetryState::new();
        let locked = failed("default macOS Keychain is locked".into());
        let in_progress_missing = LocalHttpsStatus {
            trust_state: TrustState::Untrusted.into(),
            certificate_state: CertificateState::Missing.into(),
            message: "Start ArcBox once to create the local HTTPS certificate.".into(),
            ..Default::default()
        };
        let ready = LocalHttpsStatus {
            trust_state: TrustState::Untrusted.into(),
            certificate_state: CertificateState::Valid.into(),
            message: "Local HTTPS needs macOS authorization. Containers can run without it.".into(),
            ..Default::default()
        };

        assert_eq!(
            classify_poll_status(&mut retry, &locked),
            (Duration::from_secs(5), PollLog::Warn { retry_secs: 5 })
        );
        // Transient `OperationInProgress` with no CA yet must not log recovery or reset `last_warned_error`.
        assert_eq!(
            classify_poll_status(&mut retry, &in_progress_missing),
            (STATUS_INTERVAL, PollLog::None)
        );
        // When the lock clears and Keychain is still locked, it continues backing off at DEBUG.
        assert_eq!(
            classify_poll_status(&mut retry, &locked),
            (Duration::from_secs(10), PollLog::Debug { retry_secs: 10 })
        );
        // Actual CA creation logs recovery once and resets the retry schedule.
        assert_eq!(
            classify_poll_status(&mut retry, &ready),
            (STATUS_INTERVAL, PollLog::Recovered)
        );
        assert_eq!(
            classify_poll_status(&mut retry, &ready),
            (STATUS_INTERVAL, PollLog::None)
        );
    }

    #[test]
    fn sync_system_tls_share_stages_public_ca_and_strips_private_keys() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path();
        let host_tls = data_dir.join(TLS);
        let share_tls = arcbox_constants::paths::share_system_dir(data_dir).join(TLS);
        std::fs::create_dir_all(&host_tls).unwrap();
        std::fs::create_dir_all(&share_tls).unwrap();

        let host_ca = host_tls.join(TLS_CA_CERT);
        let share_ca = share_tls.join(TLS_CA_CERT);
        let share_key = share_tls.join(arcbox_constants::paths::guest::TLS_CA_KEY);
        std::fs::write(&host_ca, b"pem-v1").unwrap();
        std::fs::write(&share_key, b"leaked-private-key").unwrap();

        sync_system_tls_share(data_dir).unwrap();
        assert_eq!(std::fs::read(&share_ca).unwrap(), b"pem-v1");
        assert!(!share_key.exists());

        std::fs::write(&host_ca, b"pem-v2").unwrap();
        sync_system_tls_share(data_dir).unwrap();
        assert_eq!(std::fs::read(&share_ca).unwrap(), b"pem-v2");

        std::fs::remove_file(&host_ca).unwrap();
        sync_system_tls_share(data_dir).unwrap();
        assert!(!share_ca.exists());
    }
}
