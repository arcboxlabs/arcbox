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

use std::collections::HashSet;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::device::{DeviceManager, DeviceType};

/// Backoff when fds are readable but injection made no progress (guest RX
/// descriptors exhausted or peer credit depleted). Level-triggered kevent
/// would otherwise return immediately and spin until the guest catches up.
const NO_PROGRESS_BACKOFF: Duration = Duration::from_millis(1);

/// Short `kevent` timeout used ONLY while a post-restore `TRANSPORT_RESET`
/// is awaiting guest acknowledgement on the event queue (which may refill
/// `avail.idx` without ringing a kick under `EVENT_IDX`). Once cleared, the
/// worker returns to an infinite (`null`) 0 Hz wait.
static PENDING_RESET_POLL: libc::timespec = libc::timespec {
    tv_sec: 0,
    tv_nsec: 1_000_000,
};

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
    // wakeups never reallocate `Vec<kevent>` on every iteration. Track watched
    // fds so half-closed connections (which stay open for guest→host drain after
    // leaving `connected_fds()`) are removed via `EV_DELETE` rather than spinning
    // on level-triggered `EV_EOF`.
    let mut changes: Vec<libc::kevent> = Vec::with_capacity(16);
    let mut events: Vec<libc::kevent> = Vec::with_capacity(24);
    let mut watched_fds: HashSet<RawFd> = HashSet::new();
    let mut next_fds: HashSet<RawFd> = HashSet::new();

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
        next_fds.clear();
        {
            let snapshot = conns
                .lock()
                .map(|mgr| mgr.connected_fds())
                .unwrap_or_default();
            for (_, fd) in snapshot {
                next_fds.insert(fd);
                changes.push(read_event(fd));
            }
        }
        for &old_fd in &watched_fds {
            if !next_fds.contains(&old_fd) {
                changes.push(delete_read_event(old_fd));
            }
        }
        std::mem::swap(&mut watched_fds, &mut next_fds);

        events.clear();
        let min_events = changes.len() + 8;
        if events.capacity() < min_events {
            events.reserve(min_events - events.capacity());
        }
        let nchanges =
            libc::c_int::try_from(changes.len()).expect("change list bounded by open fd count");
        let nevents =
            libc::c_int::try_from(events.capacity()).expect("event list bounded by open fd count");
        let pending_reset = ctx.device_manager.vsock_has_pending_reset();
        let timeout_ptr = if pending_reset {
            &raw const PENDING_RESET_POLL
        } else {
            std::ptr::null()
        };
        // SAFETY: `changes` and `events` are live Vecs; lengths match their
        // initialized length / capacity; `timeout_ptr` is either null (0 Hz
        // idle wait) or points to a `'static` timespec during post-restore
        // `TRANSPORT_RESET` acknowledgement.
        let nev = unsafe {
            libc::kevent(
                kq,
                changes.as_ptr(),
                nchanges,
                events.as_mut_ptr(),
                nevents,
                timeout_ptr,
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
        let mut had_doorbell = false;
        let mut had_fd_data = false;
        if nev == 0 {
            if !pending_reset {
                // No events fired and no post-restore reset pending — stay idle.
                continue;
            }
        } else {
            // SAFETY: kevent wrote `nev` initialized entries into `events`.
            unsafe { events.set_len(nev as usize) };

            // Classify events: drain the doorbell, note real fd readability.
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

/// Builds an `EV_DELETE` read-filter removal for `fd`.
fn delete_read_event(fd: RawFd) -> libc::kevent {
    libc::kevent {
        ident: fd as usize,
        filter: libc::EVFILT_READ,
        flags: libc::EV_DELETE,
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

    #[test]
    fn pending_reset_wakes_worker_without_doorbell_and_injects_after_guest_refill() {
        use std::sync::Mutex;

        use arcbox_virtio::vsock::{VirtioVsock, VsockConfig};
        use arcbox_virtio::{DeviceCtx, DeviceStatus, GuestMemWriter, QueueConfig};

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

        // Guest RAM with RX queue 0 (1 writable buffer) and event queue 2 (1 buffer).
        let mut guest = vec![0u8; 0x2000];
        let (rx_desc, rx_avail, rx_used) = (0x000, 0x100, 0x200);
        let (ev_desc, ev_avail, ev_used) = (0x800, 0x900, 0xa00);
        // RX descriptor 0 -> 0x400 (256B writable)
        guest[rx_desc..rx_desc + 8].copy_from_slice(&0x400u64.to_le_bytes());
        guest[rx_desc + 8..rx_desc + 12].copy_from_slice(&256u32.to_le_bytes());
        guest[rx_desc + 12..rx_desc + 14].copy_from_slice(&2u16.to_le_bytes());
        guest[rx_avail + 2..rx_avail + 4].copy_from_slice(&1u16.to_le_bytes());
        // Event descriptor 0 -> 0xc00 (4B writable)
        guest[ev_desc..ev_desc + 8].copy_from_slice(&0xc00u64.to_le_bytes());
        guest[ev_desc + 8..ev_desc + 12].copy_from_slice(&4u32.to_le_bytes());
        guest[ev_desc + 12..ev_desc + 14].copy_from_slice(&2u16.to_le_bytes());
        guest[ev_avail + 2..ev_avail + 4].copy_from_slice(&1u16.to_le_bytes());

        let mut mem_mgr = crate::memory::MemoryManager::new();
        let irq_chip = crate::irq::IrqChip::new().unwrap();
        let mut dm = DeviceManager::new();
        // SAFETY: `guest` outlives `dm` and stays pinned at its heap address.
        let writer = unsafe { GuestMemWriter::new(guest.as_mut_ptr(), guest.len(), 0) };
        let vsock_arc = Arc::new(Mutex::new(VirtioVsock::new(VsockConfig { guest_cid: 3 })));
        let (dev_id, _) = dm
            .register_virtio_device(
                DeviceType::VirtioVsock,
                "virtio-vsock",
                VirtioVsock::new(VsockConfig { guest_cid: 3 }),
                &mut mem_mgr,
                &irq_chip,
            )
            .unwrap();
        let mmio = dm.get_mmio_state(dev_id).unwrap();
        {
            let mut s = mmio.write().unwrap();
            s.status = DeviceStatus::DRIVER_OK;
            s.queue_desc[0] = rx_desc as u64;
            s.queue_driver[0] = rx_avail as u64;
            s.queue_device[0] = rx_used as u64;
            s.queue_num[0] = 4;
            s.queue_ready[0] = true;
            s.queue_desc[2] = ev_desc as u64;
            s.queue_driver[2] = ev_avail as u64;
            s.queue_device[2] = ev_used as u64;
            s.queue_num[2] = 4;
            s.queue_ready[2] = true;
        }
        let writer = Arc::new(writer);
        {
            let mut v = vsock_arc.lock().unwrap();
            v.bind_ctx(DeviceCtx {
                mem: Arc::clone(&writer),
                raise_irq: Arc::new(|_| {}),
            });
            v.bind_connection_manager(dm.vsock_connections());
            let ev_qcfg = QueueConfig {
                desc_addr: ev_desc as u64,
                avail_addr: ev_avail as u64,
                used_addr: ev_used as u64,
                size: 4,
                ready: true,
                gpa_base: 0,
            };
            assert!(v.post_transport_reset(&ev_qcfg));
        }
        dm.set_vsock(dev_id, Arc::clone(&vsock_arc));
        let dm = Arc::new(dm);
        dm.vsock_connections()
            .lock()
            .unwrap()
            .set_doorbell(Arc::new(move || {
                let b = [1u8];
                // SAFETY: `wr` stays open for the doorbell closure's lifetime.
                let _ = unsafe { libc::write(wr.as_raw_fd(), b.as_ptr().cast(), 1) };
            }));

        // Queue a host connect while TRANSPORT_RESET is still pending.
        let mut sp = [0; 2];
        // SAFETY: creating a local test socketpair.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sp.as_mut_ptr()) },
            0
        );
        // SAFETY: `sp[0]` and `sp[1]` are fresh owned descriptors.
        let _host_end = unsafe { OwnedFd::from_raw_fd(sp[0]) };
        let internal_end = unsafe { OwnedFd::from_raw_fd(sp[1]) };
        let (_id, connect_rx) =
            dm.vsock_connections()
                .lock()
                .unwrap()
                .allocate(52, 3, internal_end);

        let running = Arc::new(AtomicBool::new(true));
        let ctx = VsockRxWorkerContext {
            device_manager: Arc::clone(&dm),
            doorbell_rd: rd,
            running: Arc::clone(&running),
        };
        let handle = std::thread::spawn(move || vsock_rx_worker_loop(ctx));

        // Initial doorbell drains nothing because TRANSPORT_RESET is still pending.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(writer.read_u16(rx_used + 2), 0);
        assert!(dm.vsock_has_pending_reset());
        assert!(connect_rx.try_recv().is_err());

        // Guest refills event queue 2 avail.idx WITHOUT ringing the doorbell.
        writer.write_u16(ev_avail + 2, 2);

        // Worker wakes on the bounded pending-reset timeout, clears the reset,
        // and injects OP_REQUEST into RX queue 0.
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while writer.read_u16(rx_used + 2) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            writer.read_u16(rx_used + 2),
            1,
            "worker must clear pending_reset and inject OP_REQUEST without doorbell"
        );
        assert!(!dm.vsock_has_pending_reset());
        // Handshake receiver remains pending until OP_RESPONSE / OP_RST arrives.
        assert!(connect_rx.try_recv().is_err());

        running.store(false, Ordering::SeqCst);
        dm.wake_vsock_rx();
        handle.join().unwrap();
    }
}
