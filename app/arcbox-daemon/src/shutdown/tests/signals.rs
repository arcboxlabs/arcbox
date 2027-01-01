//! Verify persistent signal handoff across startup and shutdown.

use std::future::pending;
use std::pin::pin;
use std::task::Poll;

use tokio::sync::watch;

use super::*;

#[tokio::test]
async fn signal_during_synchronous_startup_survives_handoff_and_preserves_second_signal() {
    let (tx, rx) = watch::channel(0u64);
    let mut signals = ShutdownSignals::from_receiver(rx);

    // Mirror the real `start_runtime_services` + `mark_ready` race: startup
    // yields once, then completes synchronously while a signal arrives during
    // that final poll, causing `select!` to return startup and drop the
    // startup signal-wait future.
    let startup_completed = {
        let startup = async {
            tokio::task::yield_now().await;
            tx.send_modify(|count| *count += 1);
            "ready"
        };
        tokio::select! {
            biased;
            () = signals.wait_for_next() => None,
            ready = startup => Some(ready),
        }
    };
    assert_eq!(startup_completed, Some("ready"));

    // Handing the same watcher into `shutdown::run()` must observe the
    // already-delivered first signal immediately without hanging.
    tokio::time::timeout(Duration::from_secs(1), signals.wait_for_next())
        .await
        .expect("signal delivered during final startup poll must not be dropped");

    // The first signal was consumed to start graceful shutdown, so
    // `stop_runtime` must wait for a second signal before forcing shutdown.
    let mut stopping = pin!(stop_runtime_with(
        pending(),
        async { Ok(()) },
        signals.wait_for_next(),
        None,
    ));
    assert!(matches!(futures::poll!(&mut stopping), Poll::Pending));

    tx.send_modify(|count| *count += 1);
    let stopped = tokio::time::timeout(Duration::from_secs(1), stopping)
        .await
        .expect("second signal must force-stop the runtime");
    assert!(matches!(stopped, RuntimeStop::Forced(Ok(()))));
}

#[tokio::test]
async fn signal_in_startup_to_shutdown_gap_is_not_dropped() {
    let (tx, rx) = watch::channel(0u64);
    let mut signals = ShutdownSignals::from_receiver(rx);

    let ready = tokio::select! {
        biased;
        () = signals.wait_for_next() => false,
        () = async {} => true,
    };
    assert!(ready);

    // Signal arrives after `select!` drops the startup wait and before
    // `shutdown::run()` enters its own wait.
    tx.send_modify(|count| *count += 1);

    tokio::time::timeout(Duration::from_secs(1), signals.wait_for_next())
        .await
        .expect("signal arriving between startup and shutdown::run must be observed");
}

#[tokio::test]
async fn install_registers_persistent_watcher_and_stops_on_drop() {
    let signals = ShutdownSignals::install().unwrap();
    drop(signals);
    // Let the background signal forwarding task observe `tx.closed()` and exit.
    tokio::task::yield_now().await;
}
