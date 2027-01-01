//! Dedicated vsock-io worker thread for VirtIO-vsock RX injection.
//!
//! Decouples host→guest vsock delivery from the BSP vCPU run loop. The BSP
//! previously drove `poll_vsock_rx` only when it took a VM exit; with an
//! idle guest parked inside `hv_vcpu_run`, exits are ~100 ms apart, so every
//! host→guest leg (OP_REQUEST, request data, credit grants) stalled for that
//! long. Three sequential connects per proxied Docker request turned into a
//! 0.5–1.5 s command stall.
//!
//! The worker blocks in `kevent` on two wakeup sources:
//! - the doorbell pipe, rung by `VsockConnectionManager` when producer paths
//!   enqueue RX work (new connection, handshake completion, credit grants);
//! - readability of every connected socketpair fd (daemon→guest data).
//!
//! On wakeup it runs the existing injection path (`poll_vsock_rx`), which
//! drains every queued stream as far as credit and RX descriptors allow,
//! then raises `INT_VRING` once. Asserting the SPI is the whole wake: with
//! the in-kernel GIC the hypervisor wakes a vCPU sleeping in WFI and
//! injects into a running one on its own (measured 2026-09-30 — a
//! `hv_vcpus_exit` kick on top only added ~0.5 ms to every RPC).

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::device::{DeviceManager, DeviceType};

/// Backoff when fds are readable but injection made no progress (guest RX
/// descriptors exhausted or peer credit depleted). Level-triggered kevent
/// would otherwise return immediately and spin until the guest catches up.
const NO_PROGRESS_BACKOFF: Duration = Duration::from_millis(1);

/// VirtIO MMIO interrupt status bit for "used ring updated".
const INT_VRING: u32 = 1;

/// Resources for the vsock-io worker thread.
pub struct VsockRxWorkerContext {
    /// Device manager owning the vsock device and connection manager.
    pub device_manager: Arc<DeviceManager>,
    /// Non-blocking read end of the doorbell pipe.
    pub doorbell_rd: OwnedFd,
    /// VM shutdown flag.
    pub running: Arc<AtomicBool>,
}

/// Main loop for the vsock-io worker thread.
pub fn vsock_rx_worker_loop(ctx: VsockRxWorkerContext) {
    // SAFETY: kqueue() takes no arguments and returns a new fd or -1.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        tracing::error!(
            "vsock-io: kqueue creation failed: {}",
            std::io::Error::last_os_error()
        );
        return;
    }

    tracing::info!(
        "vsock-io worker started (doorbell fd={})",
        ctx.doorbell_rd.as_raw_fd()
    );

    let doorbell_fd = ctx.doorbell_rd.as_raw_fd();
    let conns = ctx.device_manager.vsock_connections();

    // Pre-allocate registration and output buffers outside the loop so idle/active
    // wakeups never reallocate `Vec<kevent>` on every iteration.
    let mut changes: Vec<libc::kevent> = Vec::with_capacity(16);
    let mut events: Vec<libc::kevent> = Vec::with_capacity(24);

    // Perform one initial drain in case RX work was enqueued before the worker
    // entered its infinite `kevent` wait.
    if ctx.running.load(Ordering::Acquire) {
        let round = ctx.device_manager.poll_vsock_rx();
        if round.raise {
            ctx.device_manager
                .raise_interrupt_for(DeviceType::VirtioVsock, INT_VRING);
        }
    }

    loop {
        if !ctx.running.load(Ordering::Acquire) {
            break;
        }

        // Register the doorbell plus a snapshot of every connected fd.
        // EV_ADD is an idempotent upsert and closed fds auto-deregister, so
        // re-submitting the snapshot each iteration is self-healing against
        // connection churn (including fd-number reuse). Every active connection
        // set mutation and VMM shutdown rings `doorbell`, so an infinite
        // timeout (`null`) yields 0 Hz wakeups when idle.
        changes.clear();
        changes.push(read_event(doorbell_fd));
        {
            let snapshot = conns
                .lock()
                .map(|mgr| mgr.connected_fds())
                .unwrap_or_default();
            for (_, fd) in snapshot {
                changes.push(read_event(fd));
            }
        }

        events.clear();
        let min_events = changes.len() + 8;
        if events.capacity() < min_events {
            events.reserve(min_events - events.capacity());
        }
        let nchanges =
            libc::c_int::try_from(changes.len()).expect("change list bounded by open fd count");
        let nevents =
            libc::c_int::try_from(events.capacity()).expect("event list bounded by open fd count");
        // SAFETY: `changes` and `events` are live Vecs; lengths match their
        // initialized length / capacity; null timeout blocks until an event arrives.
        let nev = unsafe {
            libc::kevent(
                kq,
                changes.as_ptr(),
                nchanges,
                events.as_mut_ptr(),
                nevents,
                std::ptr::null(),
            )
        };
        if nev < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            tracing::error!("vsock-io: kevent wait failed: {err}");
            break;
        }
        if !ctx.running.load(Ordering::Acquire) {
            break;
        }
        if nev == 0 {
            // No events fired — do not scan virtqueue rings.
            continue;
        }
        // SAFETY: kevent wrote `nev` initialized entries into `events`.
        unsafe { events.set_len(nev as usize) };

        // Classify events: drain the doorbell, note real fd readability.
        let mut had_doorbell = false;
        let mut had_fd_data = false;
        for ev in &events {
            if ev.flags & libc::EV_ERROR != 0 {
                continue; // Stale fd from a racing close — snapshot heals.
            }
            if ev.ident == doorbell_fd as usize {
                drain_doorbell(doorbell_fd);
                had_doorbell = true;
            } else {
                had_fd_data = true;
            }
        }

        if !had_doorbell && !had_fd_data {
            continue;
        }

        let round = ctx.device_manager.poll_vsock_rx();
        if round.raise {
            ctx.device_manager
                .raise_interrupt_for(DeviceType::VirtioVsock, INT_VRING);
        }
        if !round.wrote && had_fd_data {
            // Data is buffered but the guest must free descriptors or grant
            // credit first; back off so level-triggered kevent doesn't spin.
            std::thread::sleep(NO_PROGRESS_BACKOFF);
        }
    }

    // SAFETY: `kq` is a live fd owned exclusively by this function.
    unsafe { libc::close(kq) };
    tracing::info!("vsock-io worker stopped");
}

/// Builds an `EV_ADD` read-filter registration for `fd`.
fn read_event(fd: RawFd) -> libc::kevent {
    libc::kevent {
        ident: fd as usize,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_ENABLE,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

/// Drains all pending doorbell bytes (non-blocking read until EAGAIN).
fn drain_doorbell(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `fd` is the worker-owned non-blocking doorbell read end;
        // `buf` is a valid mutable buffer of the stated length.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::FromRawFd;

    use super::*;

    #[test]
    fn idle_vsock_worker_parks_in_kevent_and_exits_on_doorbell_wake() {
        let mut fds = [0; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe`.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: fresh descriptors owned by `rd` and `wr`.
        let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: fresh descriptor owned by `wr`.
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [rd.as_raw_fd(), wr.as_raw_fd()] {
            // SAFETY: setting O_NONBLOCK on our test pipe ends.
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }

        let dm = Arc::new(DeviceManager::new());
        dm.vsock_connections()
            .lock()
            .unwrap()
            .set_doorbell(Arc::new(move || {
                let b = [1u8];
                // SAFETY: `wr` stays open for the doorbell closure's lifetime.
                let _ = unsafe { libc::write(wr.as_raw_fd(), b.as_ptr().cast(), 1) };
            }));

        let running = Arc::new(AtomicBool::new(true));
        let ctx = VsockRxWorkerContext {
            device_manager: Arc::clone(&dm),
            doorbell_rd: rd,
            running: Arc::clone(&running),
        };
        let handle = std::thread::spawn(move || vsock_rx_worker_loop(ctx));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!handle.is_finished(), "worker must stay parked at 0 Hz");

        running.store(false, Ordering::SeqCst);
        dm.wake_vsock_rx();
        handle.join().unwrap();
    }
}
