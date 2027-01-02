//! Async VirtioFS queue worker for the custom VMM (HV backend).
//!
//! Moves FUSE request processing off the vCPU thread so slow host filesystem
//! calls (including macOS TCC prompts or cold metadata walks) never stall
//! guest vCPU execution. On `QUEUE_NOTIFY`, the vCPU sets a bit in a 64-queue
//! doorbell mask and signals a `Condvar`; the worker drains the notified
//! queues and raises the device's GIC SPI via [`IoCompletion`].

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::thread::JoinHandle;

use arcbox_virtio::QueueConfig;

use super::{IoCompletion, MAX_VIRTQUEUES, VirtioMmioState};

#[derive(Default)]
struct SignalState {
    pending_mask: u64,
    shutdown: bool,
}

pub struct QueueDoorbell {
    state: Mutex<SignalState>,
    cvar: Condvar,
}

impl QueueDoorbell {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SignalState::default()),
            cvar: Condvar::new(),
        }
    }

    pub fn ring(&self, queue_idx: u16) {
        if usize::from(queue_idx) >= MAX_VIRTQUEUES {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.pending_mask |= 1u64 << queue_idx;
        self.cvar.notify_one();
    }

    pub fn shutdown(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.shutdown = true;
        self.cvar.notify_all();
    }

    /// Blocks until at least one queue bit is set or shutdown is requested.
    /// Returns `None` when the caller should exit its worker loop.
    pub fn wait_pending(&self, running: &AtomicBool) -> Option<u64> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while running.load(Ordering::Acquire) && !st.shutdown && st.pending_mask == 0 {
            st = self.cvar.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        if !running.load(Ordering::Acquire) || st.shutdown {
            return None;
        }
        Some(std::mem::take(&mut st.pending_mask))
    }
}

/// Handle held by `DeviceManager` to notify and stop a per-share VirtioFS worker.
pub struct FsWorkerHandle {
    signal: Arc<QueueDoorbell>,
}

impl FsWorkerHandle {
    /// Signals that `queue_idx` was notified by the guest.
    pub fn ring(&self, queue_idx: u16) {
        self.signal.ring(queue_idx);
    }

    /// Signals the worker thread to exit promptly.
    pub fn shutdown(&self) {
        self.signal.shutdown();
    }
}

/// Spawns a dedicated VirtioFS worker thread for one shared directory.
pub fn spawn_fs_worker(
    tag: String,
    fs_device: Arc<Mutex<arcbox_virtio::fs::VirtioFs>>,
    mmio_state: Arc<RwLock<VirtioMmioState>>,
    guest_mem: Arc<arcbox_virtio::GuestMemWriter>,
    completion: IoCompletion,
    running: Arc<AtomicBool>,
) -> std::io::Result<(FsWorkerHandle, JoinHandle<()>)> {
    let signal = Arc::new(QueueDoorbell::new());
    let worker_signal = Arc::clone(&signal);
    let thread_name = format!("hv-virtiofs-{tag}");
    let join = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            fs_worker_loop(
                &tag,
                &worker_signal,
                &fs_device,
                &mmio_state,
                &guest_mem,
                &completion,
                &running,
            );
        })?;
    Ok((FsWorkerHandle { signal }, join))
}

fn fs_worker_loop(
    tag: &str,
    signal: &QueueDoorbell,
    fs_device: &Arc<Mutex<arcbox_virtio::fs::VirtioFs>>,
    mmio_state: &Arc<RwLock<VirtioMmioState>>,
    guest_mem: &Arc<arcbox_virtio::GuestMemWriter>,
    completion: &IoCompletion,
    running: &AtomicBool,
) {
    while let Some(mut mask) = signal.wait_pending(running) {
        let mut should_interrupt = false;
        while mask != 0 {
            let qi = mask.trailing_zeros() as usize;
            mask &= mask - 1;

            let qcfg = {
                let Ok(s) = mmio_state.read() else {
                    continue;
                };
                if qi >= MAX_VIRTQUEUES || !s.queue_ready[qi] || s.queue_num[qi] == 0 {
                    continue;
                }
                QueueConfig {
                    desc_addr: s.queue_desc[qi],
                    avail_addr: s.queue_driver[qi],
                    used_addr: s.queue_device[qi],
                    size: s.queue_num[qi],
                    ready: true,
                    gpa_base: guest_mem.gpa_base() as u64,
                }
            };

            let result = fs_device
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .process_split_queue(qi as u16, guest_mem, &qcfg);
            match result {
                Ok((completions, notify)) if !completions.is_empty() && notify => {
                    should_interrupt = true;
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("VirtioFS '{tag}' queue {qi} error: {e}");
                }
            }
        }

        if should_interrupt {
            completion.complete();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use arcbox_virtio::DeviceStatus;
    use arcbox_virtio::fs::{FsConfig, VirtioFs};

    use super::*;

    #[test]
    fn fs_worker_drains_notified_queue_off_caller_thread_and_shuts_down() {
        let mut ram = vec![0u8; 0x8000];
        let fs = Arc::new(Mutex::new(VirtioFs::new(FsConfig {
            shared_dir: "/tmp".into(),
            ..Default::default()
        })));
        let mmio = Arc::new(RwLock::new(VirtioMmioState::new(26, 0)));
        {
            let mut s = mmio.write().unwrap();
            s.status = DeviceStatus::DRIVER_OK;
            s.queue_desc[0] = 0x100;
            s.queue_driver[0] = 0x300;
            s.queue_device[0] = 0x500;
            s.queue_num[0] = 4;
            s.queue_ready[0] = true;
        }
        // Queue 0 (VQ_HIPRIO) 48-byte FORGET descriptor at 0x1000.
        ram[0x1000..0x1004].copy_from_slice(&48u32.to_le_bytes());
        ram[0x1004..0x1008].copy_from_slice(&2u32.to_le_bytes());
        ram[0x100..0x108].copy_from_slice(&0x1000u64.to_le_bytes());
        ram[0x108..0x10c].copy_from_slice(&48u32.to_le_bytes());
        ram[0x302..0x304].copy_from_slice(&1u16.to_le_bytes());

        let irqs = Arc::new(AtomicUsize::new(0));
        let irqs_cb = Arc::clone(&irqs);
        let (irq_tx, irq_rx) = std::sync::mpsc::channel();
        let completion = IoCompletion::new(
            Arc::clone(&mmio),
            36,
            Arc::new(move |_, level| {
                if level {
                    irqs_cb.fetch_add(1, Ordering::SeqCst);
                    let _ = irq_tx.send(());
                }
                Ok(())
            }),
        );
        // SAFETY: `ram` outlives the joined worker below.
        let guest_mem =
            Arc::new(unsafe { arcbox_virtio::GuestMemWriter::new(ram.as_mut_ptr(), ram.len(), 0) });
        let running = Arc::new(AtomicBool::new(true));
        let (handle, join) =
            spawn_fs_worker("test".into(), fs, mmio, guest_mem, completion, running).unwrap();

        handle.ring(0);
        irq_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        handle.shutdown();
        join.join().unwrap();

        assert_eq!(u16::from_le_bytes([ram[0x502], ram[0x503]]), 1);
        assert_eq!(irqs.load(Ordering::SeqCst), 1);
    }
}
