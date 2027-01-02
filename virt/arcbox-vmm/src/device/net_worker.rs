//! Network RX worker lifecycle management.
//!
//! `NetRxWorkerSlot` collects the resources needed to spawn the net-io
//! worker thread (IRQ callback, vCPU exit handle, channels, host fd) and
//! spawns it exactly once when the primary VirtioNet device reaches
//! DRIVER_OK. This isolates the worker lifecycle from `DeviceManager`,
//! which only needs to hold a single `NetRxWorkerSlot` field.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};

use crate::device::IoCompletion;
use crate::device::mmio_state::VirtioMmioState;
use crate::irq::Irq;

/// IRQ callback type matching the DeviceManager convention.
type IrqCallback = Arc<dyn Fn(Irq, bool) -> crate::error::Result<()> + Send + Sync>;

/// Collects resources for the net-io worker thread and manages its lifecycle.
///
/// Resources are deposited one-by-one via `set_*` methods (order does not
/// matter) and consumed exactly once by [`try_spawn`] at DRIVER_OK time.
/// The thread handle is stored internally and can be taken for join on
/// shutdown.
pub struct NetRxWorkerSlot {
    /// Thread handle. Spawned once; taken on shutdown for join.
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// IRQ callback for the net-io worker thread.
    irq_callback: Option<IrqCallback>,
    /// VM-wide running flag shared with worker threads.
    running: Option<Arc<AtomicBool>>,
    /// Primary NIC host fd for legacy (kqueue) fallback path.
    host_fd: Mutex<Option<i32>>,
    /// Channel receiving frames from the datapath loop for direct guest
    /// memory injection. Taken once to construct the `RxInjectThread`.
    rx_inject_channel: Mutex<Option<crossbeam_channel::Receiver<Vec<u8>>>>,
    /// Channel for promoted inline (vhost-style) TCP connections.
    inline_conn_channel:
        Mutex<Option<crossbeam_channel::Receiver<arcbox_net_inject::inline_conn::InlineConn>>>,
    /// Waker rung on shutdown/checkpoint before joining `rx-inject`.
    inject_waker: Mutex<Option<arcbox_net_inject::wake::InjectWaker>>,
    /// Idle event waiter handed to `RxInjectThread` at spawn time.
    inject_waiter: Mutex<Option<arcbox_net_inject::wake::InjectWaiter>>,
    /// Whether incoming >1500-byte TCPv4 frames carry partial checksums and
    /// require virtio-net GSO headers (`true` on `primary_net`, `false` on `bridge_net`).
    stamp_gso: bool,
}

impl NetRxWorkerSlot {
    pub fn new(stamp_gso: bool) -> Self {
        Self {
            handle: Mutex::new(None),
            irq_callback: None,
            running: None,
            host_fd: Mutex::new(None),
            rx_inject_channel: Mutex::new(None),
            inline_conn_channel: Mutex::new(None),
            inject_waker: Mutex::new(None),
            inject_waiter: Mutex::new(None),
            stamp_gso,
        }
    }

    /// Stores the IRQ callback.
    pub fn set_hooks(&mut self, irq_callback: IrqCallback) {
        self.irq_callback = Some(irq_callback);
    }

    /// Stores the VM-wide `running` flag.
    pub fn set_running(&mut self, running: Arc<AtomicBool>) {
        self.running = Some(running);
    }

    /// Stores the primary NIC host fd (for the legacy kqueue fallback).
    pub fn set_host_fd(&self, fd: i32) {
        *self
            .host_fd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fd);
    }

    /// Returns the stored host fd without removing it.
    ///
    /// Only the legacy kqueue fallback reads it back, so it exists only
    /// where that fallback does.
    #[cfg(target_os = "macos")]
    fn get_host_fd(&self) -> Option<i32> {
        *self
            .host_fd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Stores the RX inject channel.
    pub fn set_rx_inject_channel(&self, rx: crossbeam_channel::Receiver<Vec<u8>>) {
        *self
            .rx_inject_channel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rx);
    }

    /// Stores the `rx-inject` idle waker and waiter pair.
    pub fn set_rx_inject_wake(
        &self,
        waker: arcbox_net_inject::wake::InjectWaker,
        waiter: arcbox_net_inject::wake::InjectWaiter,
    ) {
        *self
            .inject_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
        *self
            .inject_waiter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waiter);
    }

    /// Stores the inline connection channel.
    pub fn set_inline_conn_channel(
        &self,
        rx: crossbeam_channel::Receiver<arcbox_net_inject::inline_conn::InlineConn>,
    ) {
        *self
            .inline_conn_channel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rx);
    }

    /// Wakes any parked `rx-inject` thread and takes the handle for join.
    pub fn take_handle(&self) -> Option<std::thread::JoinHandle<()>> {
        let waker = self
            .inject_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(waker) = waker {
            waker.wake();
        }
        self.handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Attempts to spawn the net-io worker thread.
    ///
    /// Called from the DRIVER_OK handler (which only has `&self`). Returns
    /// immediately if prerequisites are missing or the worker was already
    /// spawned. Prefers the `RxInjectThread` path (channel-based) when
    /// `rx_inject_channel` is set; on macOS falls back to the legacy
    /// `net_rx_worker` (kqueue on socketpair fd).
    pub fn try_spawn(
        &self,
        mmio_arc: &Arc<RwLock<VirtioMmioState>>,
        irq: Irq,
        guest_ram_base: *mut u8,
        guest_ram_size: usize,
        guest_ram_gpa: u64,
        thread_name: &str,
    ) {
        // Guard: only spawn once.
        {
            let guard = self
                .handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_some() {
                return;
            }
        }

        let Some(irq_callback) = self.irq_callback.clone() else {
            tracing::warn!("net-io: irq_callback not set");
            return;
        };
        let Some(running) = self.running.clone() else {
            tracing::warn!("net-io: running flag not set");
            return;
        };

        let mmio = match mmio_arc.read() {
            Ok(m) => m,
            Err(_) => return,
        };

        let qi = 0; // RX queue index.

        // RX queue layout, captured at DRIVER_OK time (shared by both worker
        // flavors below).
        let queue = arcbox_virtio::QueueConfig {
            desc_addr: mmio.queue_desc[qi],
            avail_addr: mmio.queue_driver[qi],
            used_addr: mmio.queue_device[qi],
            size: mmio.queue_num[qi],
            ready: true,
            gpa_base: guest_ram_gpa,
        };
        // Capture whether VIRTIO_F_EVENT_IDX was negotiated. This is
        // valid here because try_spawn runs from the DRIVER_OK path,
        // after feature negotiation has completed.
        let event_idx_enabled =
            (mmio.driver_features & arcbox_virtio::queue::VIRTIO_F_EVENT_IDX) != 0;
        drop(mmio);
        let completion = IoCompletion::new(Arc::clone(mmio_arc), irq, irq_callback);

        // SAFETY: `guest_ram_base` is the host mapping returned by
        // the hypervisor, valid for `guest_ram_size` bytes for the
        // lifetime of the VM.
        let guest_mem = unsafe {
            Arc::new(arcbox_virtio::GuestMemWriter::new(
                guest_ram_base,
                guest_ram_size,
                guest_ram_gpa as usize,
            ))
        };

        // Try the new RxInjectThread path (channel-based, HV backend).
        let rx_channel = self
            .rx_inject_channel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();

        if let Some(rx_channel) = rx_channel {
            let complete_io: Arc<dyn Fn() + Send + Sync> = Arc::new(move || completion.complete());

            // Take the inline connection channel if available; otherwise
            // create an unbounded channel with a dummy sender that is
            // immediately dropped (the receiver will never yield items).
            let conn_rx = self
                .inline_conn_channel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .unwrap_or_else(|| {
                    let (_tx, rx) = crossbeam_channel::unbounded();
                    rx
                });

            let stored_waiter = self
                .inject_waiter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let waiter = match stored_waiter {
                Some(waiter) => waiter,
                None => match arcbox_net_inject::wake::pair() {
                    Ok((waker, waiter)) => {
                        *self
                            .inject_waker
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker);
                        waiter
                    }
                    Err(e) => {
                        tracing::error!("Failed to create rx-inject wake pipe: {e}");
                        return;
                    }
                },
            };

            let inject_thread = arcbox_net_inject::inject::RxInjectThread {
                rx: rx_channel,
                conn_rx,
                guest_mem,
                queue,
                complete_io,
                running,
                event_idx_enabled,
                waiter,
                stamp_gso: self.stamp_gso,
            };

            match std::thread::Builder::new()
                .name(thread_name.to_string())
                .spawn(move || inject_thread.run())
            {
                Ok(handle) => {
                    *self
                        .handle
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
                    tracing::info!(
                        worker = thread_name,
                        "Spawned rx-inject thread for VirtioNet (channel-based)"
                    );
                }
                Err(e) => {
                    tracing::error!(
                        worker = thread_name,
                        "Failed to spawn rx-inject thread: {e}"
                    );
                }
            }
            return;
        }

        // Fallback: legacy net_rx_worker (kqueue on socketpair fd). kqueue
        // is a BSD interface, so this flavor exists only on macOS; every
        // other platform drives RX through the inject channel above.
        #[cfg(target_os = "macos")]
        {
            let Some(net_fd) = self.get_host_fd() else {
                tracing::warn!("net-io: no host fd available for primary VirtioNet");
                return;
            };

            let ctx = crate::net_rx_worker::NetRxWorkerContext {
                net_host_fd: net_fd,
                guest_mem,
                rx_queue: queue,
                event_idx: event_idx_enabled,
                completion,
                running,
                stamp_gso: self.stamp_gso,
            };

            let legacy_name = if thread_name == "rx-inject" {
                "net-io".to_string()
            } else {
                format!("{thread_name}-io")
            };
            match std::thread::Builder::new()
                .name(legacy_name.clone())
                .spawn(move || crate::net_rx_worker::net_rx_worker_loop(ctx))
            {
                Ok(handle) => {
                    *self
                        .handle
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
                    tracing::info!(
                        worker = %legacy_name,
                        "Spawned net-io worker thread for VirtioNet (legacy)"
                    );
                }
                Err(e) => {
                    tracing::error!(
                        worker = %legacy_name,
                        "Failed to spawn net-io worker thread: {e}"
                    );
                }
            }
        }

        #[cfg(not(target_os = "macos"))]
        tracing::warn!("net-io: rx_inject_channel unset and no legacy RX worker on this platform");
    }
}

impl Drop for NetRxWorkerSlot {
    fn drop(&mut self) {
        let waker = self
            .inject_waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}
