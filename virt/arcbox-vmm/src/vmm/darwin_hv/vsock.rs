use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::{Result, VmmError};

use super::*;

/// Maximum time a host-initiated HV vsock connect waits for the guest to
/// answer `OP_REQUEST` with `OP_RESPONSE` or `OP_RST` (matching VZ's 10 s
/// dial timeout).
pub const VSOCK_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// An in-flight host-initiated HV vsock connection awaiting the guest's
/// `OP_RESPONSE` or `OP_RST` handshake reply.
///
/// Splitting allocation ([`HvMachine::start_connect_vsock_hv`]) from waiting
/// ([`Self::wait`]) allows callers such as `HvHandle::dial` to release the
/// outer `Vmm` mutex before blocking on the guest, so concurrent dials never
/// serialize behind one another and VM stop/teardown never deadlocks.
pub struct PendingVsockConnect {
    conns: Arc<Mutex<crate::vsock_manager::VsockConnectionManager>>,
    conn_id: crate::vsock_manager::VsockConnectionId,
    host_fd: OwnedFd,
    connect_rx: std::sync::mpsc::Receiver<crate::vsock_manager::ConnectResult>,
    port: u32,
}

impl PendingVsockConnect {
    /// Waits up to [`VSOCK_CONNECT_TIMEOUT`] for the guest handshake.
    pub(crate) fn wait_default(self) -> Result<OwnedFd> {
        self.wait(VSOCK_CONNECT_TIMEOUT)
    }

    /// Waits up to `timeout` for the guest to accept (`OP_RESPONSE`) or
    /// refuse (`OP_RST`) the connection.
    pub(crate) fn wait(self, timeout: Duration) -> Result<OwnedFd> {
        use std::io::ErrorKind;
        use std::sync::mpsc::RecvTimeoutError;

        use crate::vsock_manager::ConnectResult;

        let io_err = |kind, msg: String| VmmError::from(std::io::Error::new(kind, msg));
        let refused = || {
            io_err(
                ErrorKind::ConnectionRefused,
                format!("vsock port {} refused by guest", self.port),
            )
        };

        match self.connect_rx.recv_timeout(timeout) {
            Ok(ConnectResult::Connected) => Ok(self.host_fd),
            Ok(ConnectResult::Refused) => Err(refused()),
            Ok(ConnectResult::Closed) | Err(RecvTimeoutError::Disconnected) => Err(io_err(
                ErrorKind::ConnectionAborted,
                format!("vsock port {} closed during handshake", self.port),
            )),
            Err(RecvTimeoutError::Timeout) => {
                // Re-check under the manager lock so a handshake that raced
                // the timer expiry is not lost, and otherwise remove the
                // pending entry so its internal fd does not leak.
                if let Ok(mut mgr) = self.conns.lock() {
                    match self.connect_rx.try_recv() {
                        Ok(ConnectResult::Connected) => return Ok(self.host_fd),
                        Ok(ConnectResult::Refused) => return Err(refused()),
                        _ => mgr.remove(&self.conn_id),
                    }
                }
                Err(io_err(
                    ErrorKind::TimedOut,
                    format!(
                        "vsock connect to port {} timed out after {:?}",
                        self.port, timeout
                    ),
                ))
            }
        }
    }
}

impl HvMachine {
    /// Moves a daemon-facing socketpair fd out of the low descriptor range,
    /// starting at a position that rotates with the connection's host port,
    /// so a retry does not reuse the kqueue registration of the connection
    /// it replaces; see [`crate::vsock_manager::relocate_daemon_end`].
    pub(super) fn duplicate_client_vsock_fd(fd: OwnedFd, host_port: u32) -> Result<OwnedFd> {
        crate::vsock_manager::relocate_daemon_end(fd, host_port)
            .map_err(|e| VmmError::Device(format!("vsock client fd dup failed: {e}")))
    }

    /// Creates the vsock doorbell pipe, installs the ring callback into the
    /// connection manager, and spawns the vsock-io worker thread.
    ///
    /// The worker owns host→guest vsock injection from here on; the vCPU
    /// loop no longer polls vsock. Joined in `stop_darwin_hv` before guest
    /// memory is released.
    pub(super) fn spawn_vsock_rx_worker(
        &mut self,
        device_manager: &Arc<DeviceManager>,
    ) -> Result<()> {
        // Spawn once per VMM lifecycle; `stop_darwin_hv` joins and clears.
        if self.hv_vsock_worker.is_some() {
            return Ok(());
        }

        let mut pipe_fds: [libc::c_int; 2] = [0; 2];
        // SAFETY: `pipe_fds` is a valid 2-element array; pipe writes two
        // fds into it on success.
        let ret = unsafe { libc::pipe(pipe_fds.as_mut_ptr()) };
        if ret != 0 {
            return Err(VmmError::Device(format!(
                "vsock doorbell pipe failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: both fds are fresh from pipe above with sole ownership.
        let doorbell_rd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
        // SAFETY: same as above for the write end.
        let doorbell_wr = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };

        // Both ends non-blocking + cloexec. The write end must never block
        // a producer (a full pipe already guarantees a pending wakeup); the
        // worker drains the read end with a non-blocking loop.
        for fd in [doorbell_rd.as_raw_fd(), doorbell_wr.as_raw_fd()] {
            // SAFETY: `fd` is a live fd owned by the OwnedFds above.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            // SAFETY: same fd; setting O_NONBLOCK is side-effect-only.
            if flags == -1
                || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
            {
                return Err(VmmError::Device(format!(
                    "vsock doorbell O_NONBLOCK failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            // SAFETY: same fd; FD_CLOEXEC is side-effect-only.
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if fd_flags != -1 {
                // SAFETY: same fd as above.
                let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) };
            }
        }

        let doorbell: crate::vsock_manager::VsockDoorbell = Arc::new(move || {
            let byte = [1u8];
            // SAFETY: the write end is owned by this closure and stays open
            // for its lifetime. EAGAIN on a full pipe is fine — a wakeup is
            // already pending.
            let _ = unsafe {
                libc::write(
                    doorbell_wr.as_raw_fd(),
                    byte.as_ptr().cast::<libc::c_void>(),
                    1,
                )
            };
        });
        device_manager
            .vsock_connections()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_doorbell(doorbell);

        let ctx = crate::vsock_rx_worker::VsockRxWorkerContext {
            device_manager: Arc::clone(device_manager),
            doorbell_rd,
            running: self.io_running.clone(),
        };
        let handle = std::thread::Builder::new()
            .name("vsock-io".to_string())
            .spawn(move || crate::vsock_rx_worker::vsock_rx_worker_loop(ctx))
            .map_err(|e| VmmError::Device(format!("spawn vsock-io worker: {e}")))?;
        self.hv_vsock_worker = Some(handle);
        Ok(())
    }

    /// Allocates a host-initiated HV vsock connection and enqueues
    /// `OP_REQUEST`, returning a [`PendingVsockConnect`] whose [`wait`] method
    /// blocks until the guest answers with `OP_RESPONSE` or `OP_RST`.
    pub(in crate::vmm) fn start_connect_vsock_hv(&self, port: u32) -> Result<PendingVsockConnect> {
        // fds[0] = returned to caller (daemon agent client)
        // fds[1] = internal, owned by VsockConnectionManager
        let (host_fd, internal_fd) = crate::vsock_manager::host_socketpair()
            .map_err(|e| VmmError::Device(format!("vsock socketpair failed: {e}")))?;

        let dm = self
            .hv_device_manager
            .as_ref()
            .ok_or_else(|| VmmError::Device("DeviceManager not initialized".to_string()))?;

        let guest_cid = self.config.guest_cid.unwrap_or(3) as u64;

        let conns = dm.vsock_connections();
        let (conn_id, connect_rx) = {
            let mut mgr = conns
                .lock()
                .map_err(|e| VmmError::Device(format!("vsock manager lock failed: {e}")))?;
            if mgr.is_closed() {
                return Err(VmmError::from(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "vsock connection manager closed",
                )));
            }
            mgr.allocate(port, guest_cid, internal_fd)
        };

        let host_fd =
            Self::duplicate_client_vsock_fd(host_fd, conn_id.host_port).inspect_err(|_| {
                if let Ok(mut mgr) = conns.lock() {
                    mgr.remove(&conn_id);
                }
            })?;

        tracing::debug!(
            "HV vsock connect queued: guest_port={}, host_port={}, host_fd={}",
            port,
            conn_id.host_port,
            host_fd.as_raw_fd(),
        );

        Ok(PendingVsockConnect {
            conns,
            conn_id,
            host_fd,
            connect_rx,
            port,
        })
    }

    /// Connects to a vsock port on the guest VM (HV backend).
    ///
    /// Creates a Unix `SOCK_STREAM` socketpair, registers the internal end
    /// with `VsockConnectionManager`, rings the vsock-io doorbell to inject
    /// `OP_REQUEST`, and waits for the guest handshake:
    /// - `OP_RESPONSE` -> `Ok(host_fd)`
    /// - `OP_RST` -> `Err(VmmError::Common(CommonError::Io(ConnectionRefused)))`
    /// - timeout -> cleans up the pending entry and returns `TimedOut`.
    pub(in crate::vmm) fn connect_vsock_hv(&self, port: u32) -> Result<std::os::unix::io::RawFd> {
        self.start_connect_vsock_hv(port)?
            .wait_default()
            .map(IntoRawFd::into_raw_fd)
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use arcbox_error::CommonError;
    use arcbox_virtio::vsock::VsockHostConnections;

    use crate::vsock_manager::{VsockConnectionId, VsockConnectionManager, host_socketpair};

    use super::*;

    fn start_pending(
        conns: &Arc<Mutex<VsockConnectionManager>>,
        port: u32,
    ) -> (VsockConnectionId, PendingVsockConnect) {
        let (host_fd, internal_fd) = host_socketpair().unwrap();
        let (conn_id, connect_rx) = conns.lock().unwrap().allocate(port, 3, internal_fd);
        (
            conn_id,
            PendingVsockConnect {
                conns: Arc::clone(conns),
                conn_id,
                host_fd,
                connect_rx,
                port,
            },
        )
    }

    fn assert_io_kind(err: VmmError, expected: ErrorKind) {
        match err {
            VmmError::Common(CommonError::Io(io)) => assert_eq!(io.kind(), expected),
            other => panic!("expected Io({expected:?}), got {other:?}"),
        }
    }

    #[test]
    fn handshake_op_response_returns_connected_fd() {
        let conns = Arc::new(Mutex::new(VsockConnectionManager::new()));
        let (id, pending) = start_pending(&conns, 52);

        let conns_bg = Arc::clone(&conns);
        let responder = std::thread::spawn(move || {
            conns_bg
                .lock()
                .unwrap()
                .mark_connected(id.guest_port, id.host_port);
        });

        let fd = pending.wait(Duration::from_secs(1)).unwrap();
        responder.join().unwrap();
        assert!(fd.as_raw_fd() >= 0);
        assert!(conns.lock().unwrap().get(&id).unwrap().connect);
    }

    #[test]
    fn handshake_op_rst_returns_connection_refused() {
        let conns = Arc::new(Mutex::new(VsockConnectionManager::new()));
        let (id, pending) = start_pending(&conns, 52);

        let conns_bg = Arc::clone(&conns);
        let responder = std::thread::spawn(move || {
            conns_bg
                .lock()
                .unwrap()
                .remove_connection(id.guest_port, id.host_port);
        });

        assert_io_kind(
            pending.wait(Duration::from_secs(1)).unwrap_err(),
            ErrorKind::ConnectionRefused,
        );
        responder.join().unwrap();
        assert!(conns.lock().unwrap().is_empty());
    }

    #[test]
    fn handshake_manager_close_unblocks_with_connection_aborted() {
        let conns = Arc::new(Mutex::new(VsockConnectionManager::new()));
        let (_id, pending) = start_pending(&conns, 52);

        let conns_bg = Arc::clone(&conns);
        let closer = std::thread::spawn(move || {
            conns_bg.lock().unwrap().close();
        });

        assert_io_kind(
            pending.wait(Duration::from_secs(1)).unwrap_err(),
            ErrorKind::ConnectionAborted,
        );
        closer.join().unwrap();
    }

    #[test]
    fn handshake_timeout_cleans_up_pending_connection() {
        let conns = Arc::new(Mutex::new(VsockConnectionManager::new()));
        let (_id, pending) = start_pending(&conns, 52);

        assert_io_kind(
            pending.wait(Duration::from_millis(10)).unwrap_err(),
            ErrorKind::TimedOut,
        );
        assert!(
            conns.lock().unwrap().is_empty(),
            "timed-out connection must be removed to avoid fd leaks"
        );
    }
}
