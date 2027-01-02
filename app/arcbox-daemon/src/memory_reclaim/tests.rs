use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::*;

#[derive(Clone)]
struct FakeReclaimer {
    hv: Arc<AtomicBool>,
    active_ops: Arc<AtomicUsize>,
    generation: Arc<AtomicU64>,
    calls: Arc<Mutex<Vec<Mode>>>,
    outcomes: Arc<Mutex<VecDeque<arcbox_core::Result<ReclaimMemoryResponse>>>>,
}

impl FakeReclaimer {
    fn new(hv: bool) -> Self {
        Self {
            hv: Arc::new(AtomicBool::new(hv)),
            active_ops: Arc::new(AtomicUsize::new(0)),
            generation: Arc::new(AtomicU64::new(1)),
            calls: Arc::new(Mutex::new(Vec::new())),
            outcomes: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn push_status(&self, status: Status, reclaimed_bytes: u64) {
        self.outcomes
            .lock()
            .unwrap()
            .push_back(Ok(ReclaimMemoryResponse {
                status: status.into(),
                reclaimed_bytes,
                ..Default::default()
            }));
    }

    fn push_err(&self, msg: &str) {
        self.outcomes.lock().unwrap().push_back(Err(CoreError::from(
            arcbox_engine::EngineError::Machine(msg.into()),
        )));
    }

    fn modes(&self) -> Vec<Mode> {
        self.calls.lock().unwrap().clone()
    }
}

#[allow(
    unknown_lints,
    clippy::unused_async_trait_impl,
    reason = "Fake test MemoryReclaimer implementation is synchronous"
)]
impl MemoryReclaimer for FakeReclaimer {
    fn is_hv_backend(&self) -> bool {
        self.hv.load(Ordering::SeqCst)
    }

    fn active_ops(&self) -> usize {
        self.active_ops.load(Ordering::SeqCst)
    }

    fn restart_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    async fn reclaim(
        &self,
        req: ReclaimMemoryRequest,
    ) -> arcbox_core::Result<ReclaimMemoryResponse> {
        self.calls
            .lock()
            .unwrap()
            .push(req.mode.as_known().unwrap_or(Mode::Gentle));
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Ok(ReclaimMemoryResponse {
                    status: Status::NothingToReclaim.into(),
                    ..Default::default()
                })
            })
    }
}

async fn settle(elapsed: Duration) {
    tokio::time::sleep(elapsed).await;
    tokio::task::yield_now().await;
}

#[tokio::test(start_paused = true)]
async fn hv_gating_live_switch_and_active_ops_skip() {
    let fake = FakeReclaimer::new(false);
    let (tx, rx) = watch::channel(VmLifecycleState::Running);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(reclaim_loop(fake.clone(), rx, shutdown.clone()));

    settle(Duration::from_secs(600)).await;
    assert_eq!(fake.modes(), Vec::<Mode>::new());

    // Live switch VZ -> HV stops the VM, bumps generation, and restarts.
    tx.send_replace(VmLifecycleState::NotExist);
    settle(Duration::ZERO).await;
    fake.hv.store(true, Ordering::SeqCst);
    fake.generation.fetch_add(1, Ordering::SeqCst);
    fake.active_ops.store(1, Ordering::SeqCst);
    tx.send_replace(VmLifecycleState::Running);
    settle(RUNNING_INITIAL_INTERVAL).await;
    assert_eq!(fake.modes(), Vec::<Mode>::new());

    fake.active_ops.store(0, Ordering::SeqCst);
    settle(RUNNING_INITIAL_INTERVAL).await;
    assert_eq!(fake.modes(), vec![Mode::Gentle]);

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_settle_cancel_zero_hz_park_and_min_interval() {
    let fake = FakeReclaimer::new(true);
    let (tx, rx) = watch::channel(VmLifecycleState::Running);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(reclaim_loop(fake.clone(), rx, shutdown.clone()));

    // Entering Idle and leaving before 10s settle aborts the idle pass.
    tx.send_replace(VmLifecycleState::Idle);
    settle(Duration::from_secs(5)).await;
    tx.send_replace(VmLifecycleState::Running);
    settle(Duration::from_secs(10)).await;
    assert_eq!(fake.modes(), Vec::<Mode>::new());

    // Settling past 10s runs one Idle pass then parks at 0 Hz forever.
    tx.send_replace(VmLifecycleState::Idle);
    settle(IDLE_SETTLE_DELAY).await;
    assert_eq!(fake.modes(), vec![Mode::Idle]);
    settle(Duration::from_secs(3600)).await;
    assert_eq!(fake.modes(), vec![Mode::Idle]);

    // After leaving Idle past IDLE_MIN_INTERVAL, next Idle runs once;
    // immediate flapping inside the 5-minute floor does not run again.
    tx.send_replace(VmLifecycleState::Running);
    settle(Duration::ZERO).await;
    tx.send_replace(VmLifecycleState::Idle);
    settle(IDLE_SETTLE_DELAY).await;
    assert_eq!(fake.modes(), vec![Mode::Idle, Mode::Idle]);
    tx.send_replace(VmLifecycleState::Running);
    settle(Duration::from_secs(30)).await;
    tx.send_replace(VmLifecycleState::Idle);
    settle(IDLE_SETTLE_DELAY).await;
    assert_eq!(fake.modes(), vec![Mode::Idle, Mode::Idle]);

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn running_backoff_reset_and_eof_or_unsupported_parking() {
    assert!(!is_eof_or_unsupported_error(&CoreError::from(
        arcbox_engine::EngineError::Machine("ReclaimMemoryRequest timed out".into())
    )));
    let fake = FakeReclaimer::new(true);
    fake.push_status(Status::NothingToReclaim, 0);
    fake.push_status(Status::Reclaimed, 128 * 1024 * 1024);
    fake.push_err("ReclaimMemoryRequest response receive failed: unexpected end of file");
    fake.push_err("ReclaimMemoryRequest response receive failed: peer closed");
    fake.push_status(Status::Unsupported, 0);
    let (tx, rx) = watch::channel(VmLifecycleState::Running);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(reclaim_loop(fake.clone(), rx, shutdown.clone()));

    settle(Duration::from_secs(120)).await;
    assert_eq!(fake.modes().len(), 1);
    settle(Duration::from_secs(120)).await;
    assert_eq!(fake.modes().len(), 1);
    settle(Duration::from_secs(120)).await;
    assert_eq!(fake.modes().len(), 2);

    settle(Duration::from_secs(120)).await;
    assert_eq!(fake.modes().len(), 3);
    settle(Duration::from_secs(240)).await;
    assert_eq!(fake.modes().len(), 4);
    settle(Duration::from_secs(3600)).await;
    assert_eq!(fake.modes().len(), 4);

    // VM restart unparks; Status::Unsupported immediately parks the new incarnation.
    tx.send_replace(VmLifecycleState::NotExist);
    settle(Duration::ZERO).await;
    fake.generation.fetch_add(1, Ordering::SeqCst);
    tx.send_replace(VmLifecycleState::Running);
    settle(RUNNING_INITIAL_INTERVAL).await;
    assert_eq!(fake.modes().len(), 5);
    settle(Duration::from_secs(3600)).await;
    assert_eq!(fake.modes().len(), 5);

    shutdown.cancel();
    task.await.unwrap();
}
