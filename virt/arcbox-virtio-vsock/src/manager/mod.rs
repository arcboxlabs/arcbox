//! Host-side vsock connection manager for the backends whose vsock device
//! runs in ArcBox's own process: HV (Hypervisor.framework) and vhost-user
//! (QEMU).
//!
//! Implements a connection state machine inspired by vhost-device-vsock's
//! `VsockConnection`. Each connection tracks:
//! - A bitmask-based RX priority queue (`RxOps`) for pending host→guest ops
//! - Credit flow control (`fwd_cnt`, `peer_buf_alloc`, `peer_fwd_cnt`, `rx_cnt`)
//! - Connection lifecycle (`connect` flag)
//!
//! The manager maintains a `backend_rxq` — a FIFO of connections with pending
//! RX operations. `VirtioVsock::poll_rx_injection` drains this queue, filling
//! guest RX descriptors from the highest-priority pending operation per
//! connection. [`host_socketpair`] and [`relocate_daemon_end`] build the
//! socketpair a host connect hands to [`VsockConnectionManager::allocate`].

mod connection;
mod host_connections;
mod host_socket;
mod ops;

#[cfg(test)]
mod tests;

pub use connection::{
    CREDIT_UPDATE_THRESHOLD, ConnectResult, TX_BUFFER_SIZE, VSOCK_SHUTDOWN_F_BOTH,
    VSOCK_SHUTDOWN_F_RECEIVE, VSOCK_SHUTDOWN_F_SEND, VsockConnection, VsockConnectionId,
};
pub use host_socket::{host_socketpair, relocate_daemon_end};
pub use ops::RxOps;

use std::collections::{HashMap, VecDeque};
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::protocol::VsockHeader;

/// Wakeup hook invoked when host→guest RX work appears from outside the
/// injection driver (new connection, handshake completion, credit grants).
///
/// The VMM installs a callback that wakes its vsock-io worker so injection
/// runs immediately instead of waiting for the next natural vCPU exit —
/// without it, an idle guest adds ~100 ms per host→guest leg.
pub type VsockDoorbell = Arc<dyn Fn() + Send + Sync>;

/// Manages all active host-initiated vsock connections for the HV backend.
///
/// Thread-safe: wrapped in `Arc<Mutex<>>` and shared between the daemon
/// threads (which call `allocate`) and vCPU threads (which call `poll`
/// methods via `VsockHostConnections` trait).
pub struct VsockConnectionManager {
    pub(super) connections: HashMap<VsockConnectionId, VsockConnection>,
    /// FIFO of connection IDs with pending RX operations.
    /// Consumed by `poll_vsock_rx` → `recv_pkt`.
    pub backend_rxq: VecDeque<VsockConnectionId>,
    /// Bounded FIFO of stateless host→guest control packets (such as `OP_RST`
    /// replies rejecting unhandled guest `OP_REQUEST`s or confirming a guest
    /// `OP_SHUTDOWN(F_BOTH)` teardown).
    pending_control: VecDeque<VsockHeader>,
    /// Monotonically increasing counter for ephemeral host port allocation.
    next_host_port: AtomicU32,
    /// Rung when RX work appears from producer paths (allocate, handshake
    /// completion, credit grants). NOT rung from the injection driver's own
    /// enqueues (`enqueue_rw`/`enqueue_shutdown_send`/`enqueue_reset` and
    /// in-loop re-pushes) — the driver is already awake there, and ringing
    /// on its re-pushes would spin it while the guest catches up.
    doorbell: Option<VsockDoorbell>,
    /// Set by [`Self::close`] once no device will serve the manager again.
    closed: bool,
}

impl VsockConnectionManager {
    /// Starting ephemeral port. Each connection gets the next value.
    const EPHEMERAL_PORT_BASE: u32 = 50_000;
    /// Upper bound on queued stateless control replies so a hostile guest
    /// flooding `OP_REQUEST` without posting RX descriptors cannot OOM the host.
    const MAX_PENDING_CONTROL_PACKETS: usize = 256;

    /// Creates a new empty connection manager.
    pub fn new() -> Self {
        Self {
            connections: HashMap::new(),
            backend_rxq: VecDeque::new(),
            pending_control: VecDeque::new(),
            next_host_port: AtomicU32::new(Self::EPHEMERAL_PORT_BASE),
            doorbell: None,
            closed: false,
        }
    }

    /// The host port the next connection gets.
    #[must_use]
    pub fn next_host_port(&self) -> u32 {
        self.next_host_port.load(Ordering::Relaxed)
    }

    /// Continues host port allocation at `port`, where a checkpointed
    /// process left off. The restored guest still holds the connections
    /// that process had open, reset but not yet closed, and answers a new
    /// connection from one of their addresses with OP_RST.
    pub fn resume_host_ports_at(&mut self, port: u32) {
        self.next_host_port.store(port, Ordering::Relaxed);
    }

    /// Installs the doorbell rung when new host→guest RX work appears.
    pub fn set_doorbell(&mut self, doorbell: VsockDoorbell) {
        self.doorbell = Some(doorbell);
    }

    pub(super) fn ring_doorbell(&self) {
        if let Some(doorbell) = &self.doorbell {
            doorbell();
        }
    }

    /// Explicitly wakes the vsock-io worker (e.g. on guest RX queue refill or VMM shutdown).
    pub fn wake(&self) {
        self.ring_doorbell();
    }

    /// Allocates a new connection to `guest_port`, returning its ID and a
    /// handshake receiver that yields [`ConnectResult::Connected`] on guest
    /// `OP_RESPONSE`, [`ConnectResult::Refused`] on guest `OP_RST`, or
    /// [`ConnectResult::Closed`] if the VMM tears down the connection first.
    ///
    /// Ownership of `internal_fd` transfers to the manager and closes
    /// automatically when the connection is removed. Enqueues `RxOps::REQUEST`,
    /// pushes to `backend_rxq`, and rings the worker doorbell.
    pub fn allocate(
        &mut self,
        guest_port: u32,
        guest_cid: u64,
        internal_fd: OwnedFd,
    ) -> (VsockConnectionId, std::sync::mpsc::Receiver<ConnectResult>) {
        let host_port = self.next_host_port.fetch_add(1, Ordering::Relaxed);
        let id = VsockConnectionId {
            host_port,
            guest_port,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let conn = VsockConnection::new_local_init(id, guest_cid, internal_fd, tx);
        self.connections.insert(id, conn);
        // Signal that this connection has a pending RX op (OP_REQUEST).
        self.backend_rxq.push_back(id);
        self.ring_doorbell();
        tracing::debug!(
            "VsockConnectionManager: allocated connection guest_port={} host_port={} — \
             OP_REQUEST enqueued",
            guest_port,
            host_port,
        );
        (id, rx)
    }

    /// Returns a snapshot of all connected `(id, raw_fd)` pairs whose host
    /// send side is still open for polling.
    ///
    /// Once the host end reports EOF (`host_no_send`), the connection is
    /// omitted so neither Phase 1 nor the kqueue worker re-polls an fd that
    /// stays readable at EOF while guest→host data drains.
    pub fn connected_fds(&self) -> Vec<(VsockConnectionId, RawFd)> {
        self.connections
            .values()
            .filter(|c| c.connect && !c.host_no_send())
            .map(|c| (c.id, c.internal_fd.as_raw_fd()))
            .collect()
    }

    /// Returns a mutable reference to a connection.
    pub fn get_mut(&mut self, id: &VsockConnectionId) -> Option<&mut VsockConnection> {
        self.connections.get_mut(id)
    }

    /// Returns a reference to a connection.
    pub fn get(&self, id: &VsockConnectionId) -> Option<&VsockConnection> {
        self.connections.get(id)
    }

    /// Enqueues a data-available RX op for a connected stream.
    pub fn enqueue_rw(&mut self, id: VsockConnectionId) {
        if let Some(conn) = self.connections.get_mut(&id) {
            conn.rx_queue.enqueue(RxOps::RW);
            self.backend_rxq.push_back(id);
        }
    }

    /// Records host-side EOF (`SHUT_WR` or close) and enqueues
    /// `OP_SHUTDOWN(F_SEND)` so the guest observes EOF while reverse-direction
    /// guest→host data and FIN can still drain over `internal_fd`.
    ///
    /// If the guest already half-closed its send side (`peer_no_send`), also
    /// schedules `RxOps::RESET` (which runs after `SHUTDOWN_SEND` in `RxOps`
    /// priority order) to reap the connection cleanly.
    pub fn enqueue_shutdown_send(&mut self, id: VsockConnectionId) {
        if let Some(conn) = self.connections.get_mut(&id)
            && !conn.host_no_send()
        {
            conn.mark_host_no_send();
            conn.rx_queue.enqueue(RxOps::SHUTDOWN_SEND);
            if conn.peer_no_send() {
                conn.rx_queue.enqueue(RxOps::RESET);
            }
            self.backend_rxq.push_back(id);
        }
    }

    /// Enqueues a reset for a connection (e.g., when host stream closes).
    pub fn enqueue_reset(&mut self, id: VsockConnectionId) {
        if let Some(conn) = self.connections.get_mut(&id) {
            conn.rx_queue.enqueue(RxOps::RESET);
            self.backend_rxq.push_back(id);
        }
    }

    /// Enqueues a stateless control packet (such as an `OP_RST` reply) to be
    /// injected on the next RX round and wakes the injection worker.
    pub fn enqueue_control_packet(&mut self, hdr: VsockHeader) {
        if self.pending_control.len() >= Self::MAX_PENDING_CONTROL_PACKETS {
            tracing::warn!(
                "VsockConnectionManager: pending_control queue full ({}), dropping packet",
                Self::MAX_PENDING_CONTROL_PACKETS,
            );
            return;
        }
        self.pending_control.push_back(hdr);
        self.ring_doorbell();
    }

    /// Pops the next stateless control packet ready for RX injection.
    pub fn pop_control_packet(&mut self) -> Option<VsockHeader> {
        self.pending_control.pop_front()
    }

    /// Returns `true` if any host→guest packet is queued (either per-connection
    /// RX ops or stateless control replies).
    #[must_use]
    pub fn has_pending_rx(&self) -> bool {
        !self.backend_rxq.is_empty() || !self.pending_control.is_empty()
    }

    /// Removes a connection, closes its fd, and signals any pending handshake
    /// waiter with `result`.
    pub(super) fn remove_with_result(&mut self, id: VsockConnectionId, result: ConnectResult) {
        if let Some(mut conn) = self.connections.remove(&id) {
            if let Some(tx) = conn.connect_notify.take() {
                let _ = tx.send(result);
            }
            // OwnedFd dropped here, closing the socketpair.
            // Remove from backend_rxq too.
            self.backend_rxq.retain(|qid| *qid != id);
            self.ring_doorbell();
            tracing::debug!(
                "VsockConnectionManager: removed connection guest_port={} host_port={} — fd closed",
                id.guest_port,
                id.host_port,
            );
        }
    }

    /// Removes a connection and closes its fd (host-initiated teardown).
    pub fn remove(&mut self, id: &VsockConnectionId) {
        self.remove_with_result(*id, ConnectResult::Closed);
    }

    /// Removes every connection, closing each internal fd so the daemon side
    /// reads EOF. Host ports keep counting up.
    pub fn remove_all(&mut self) {
        let ids: Vec<_> = self.connections.keys().copied().collect();
        for id in ids {
            self.remove(&id);
        }
        self.pending_control.clear();
    }

    /// Removes every connection for good: the device behind the manager is
    /// gone. A caller that can race this checks [`Self::is_closed`] under the
    /// same lock before it allocates, so no connection outlives the device.
    pub fn close(&mut self) {
        self.closed = true;
        self.remove_all();
        self.ring_doorbell();
    }

    /// Whether [`Self::close`] has run.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns IDs of connections that have pending RX ops but are NOT
    /// already in the `backend_rxq`. Used after TX processing to pick up
    /// newly-enqueued ops (e.g., CreditUpdate after guest OP_CREDIT_REQUEST).
    pub fn connections_with_pending_rx(&self) -> Vec<VsockConnectionId> {
        let in_queue: std::collections::HashSet<_> = self.backend_rxq.iter().copied().collect();
        self.connections
            .values()
            .filter(|c| c.rx_queue.pending() && !in_queue.contains(&c.id))
            .map(|c| c.id)
            .collect()
    }

    /// Returns the number of active connections.
    pub fn len(&self) -> usize {
        self.connections.len()
    }

    /// Returns `true` if there are no active connections.
    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }
}

impl Default for VsockConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}
