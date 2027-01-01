//! Network datapath creation for the HV backend.
//!
//! Contains `create_hv_network_datapath` (primary NIC1 socketpair + frame
//! classifier datapath) and `create_hv_bridge_nic` (NIC2 vmnet bridge). Both are
//! `impl HvMachine` methods that set up socketpairs, configure socket options,
//! and spawn async tasks for frame forwarding.

use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

use super::HvMachine;
use super::inline_sink::{InjectFrameSink, InlineConnSinkAdapter};
use crate::error::{Result, VmmError};

impl HvMachine {
    /// Creates the network datapath for the HV backend.
    ///
    /// Sets up a SOCK_DGRAM socketpair. One end is registered with DeviceManager
    /// for VirtioNet TX/RX bridging. The other end feeds NetworkDatapath (the
    /// same stack used by VZ: DHCP, DNS, socket proxy, TCP bridge).
    pub(in crate::vmm) fn create_hv_network_datapath(
        &mut self,
        device_manager: &mut crate::device::DeviceManager,
        primary_net_id: crate::device::DeviceId,
    ) -> Result<()> {
        use arcbox_net::darwin::guest_nat::{self, GuestNat};

        // 1. Create a SOCK_DGRAM socketpair for L2 Ethernet frame exchange.
        let mut fds: [libc::c_int; 2] = [0; 2];
        // SAFETY: `fds` is a valid 2-element array; socketpair writes two
        // fds into it on success.
        let ret = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        if ret != 0 {
            return Err(VmmError::Device(format!(
                "net socketpair failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        // fds[0] = HV side (DeviceManager reads/writes raw ethernet frames)
        // fds[1] = datapath side (NetworkDatapath reads/writes)
        // SAFETY: Both fds are fresh from socketpair with sole ownership;
        // wrapping them in OwnedFd is the standard transfer pattern.
        let hv_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: Same as above for the peer fd.
        let host_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        // Set large socket buffers and non-blocking on HV side.
        // SAFETY: `hv_fd` is a live OwnedFd from the socketpair above.
        // `buf_size` lives on the stack for the whole block; setsockopt
        // copies out during the call. fcntl F_SETFL is side-effect-only.
        unsafe {
            let buf_size: libc::c_int = 8 * 1024 * 1024;
            if libc::setsockopt(
                hv_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const buf_size).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                tracing::warn!(
                    "setsockopt SO_SNDBUF failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            if libc::setsockopt(
                hv_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const buf_size).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                tracing::warn!(
                    "setsockopt SO_RCVBUF failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            let flags = libc::fcntl(hv_fd.as_raw_fd(), libc::F_GETFL, 0);
            if flags == -1 {
                return Err(VmmError::Device(format!(
                    "fcntl F_GETFL failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            if libc::fcntl(hv_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1 {
                return Err(VmmError::Device(format!(
                    "fcntl F_SETFL O_NONBLOCK failed: {}",
                    std::io::Error::last_os_error()
                )));
            }

            // For AF_UNIX SOCK_DGRAM the receive queue belongs to the
            // *peer*'s side: `write(hv_fd)` delivers into host_fd's
            // recv queue. Without sizing host_fd's SO_RCVBUF, guest→host
            // bulk TX (iperf3 -R, container-to-host flows) hits ENOBUFS
            // at the system default (≈8 KiB) and packets are dropped.
            if libc::setsockopt(
                host_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const buf_size).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                tracing::warn!(
                    "setsockopt host_fd SO_RCVBUF failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            if libc::setsockopt(
                host_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const buf_size).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                tracing::warn!(
                    "setsockopt host_fd SO_SNDBUF failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }

        // Register the HV-side fd with DeviceManager for TX/RX bridging.
        device_manager.set_net_host_fd(hv_fd.as_raw_fd(), primary_net_id);

        // The HV virtio-net NIC advertises the NetConfig default MTU (1500,
        // setup.rs constructs `NetConfig { .. Default::default() }`); the
        // datapath fragments guest-bound UDP datagrams to it (ABX-428).
        let net_mtu = arcbox_virtio::net::NetConfig::default().mtu as usize;

        let GuestNat {
            mut datapath,
            inbound,
            cancel,
        } = GuestNat::new(
            host_fd,
            net_mtu,
            self.shared_dns.as_ref(),
            self.proxy_env.clone(),
        );
        self.net_cancel = Some(cancel);
        self.net_control = Some(datapath.control());
        self.inbound_listener_manager = Some(inbound);

        // Create bounded waking channels for RX frame injection and promoted
        // inline TCP connections so `rx-inject` can sleep at 0% CPU when idle
        // and wake immediately when frames or sockets arrive.
        let (inject_waker, inject_waiter) = arcbox_net_inject::wake::pair()
            .map_err(|e| VmmError::Device(format!("rx-inject wake pipe failed: {e}")))?;
        let (frame_tx, frame_rx) =
            arcbox_net_inject::wake::WakeSender::bounded(4096, inject_waker.clone());
        let sink = std::sync::Arc::new(InjectFrameSink { tx: frame_tx });
        datapath.set_frame_sink(sink);

        // Store the receiving half and wake pair so DeviceManager can hand
        // them to the RxInjectThread at DRIVER_OK time.
        device_manager.set_rx_inject_channel(frame_rx);
        device_manager.set_rx_inject_wake(inject_waker.clone(), inject_waiter);

        let (conn_tx, conn_rx) = arcbox_net_inject::wake::WakeSender::bounded(256, inject_waker);

        let conn_sink: std::sync::Arc<dyn arcbox_net::direct_rx::ConnSink> =
            std::sync::Arc::new(InlineConnSinkAdapter { tx: conn_tx });
        datapath.set_conn_sink(conn_sink);

        device_manager.set_inline_conn_channel(conn_rx);

        let runtime = tokio::runtime::Handle::try_current().map_err(|e| {
            VmmError::Device(format!(
                "tokio runtime not available for network datapath: {e}"
            ))
        })?;

        runtime.spawn(async move {
            if let Err(e) = datapath.run().await {
                tracing::error!("HV network datapath exited with error: {}", e);
            }
        });

        // Keep the HV-side fd alive for VM lifetime.
        self.hv_net_fd = Some(hv_fd);

        tracing::info!(
            "HV network datapath: gateway={}, guest={}, MTU={}",
            guest_nat::GATEWAY_IP,
            guest_nat::GUEST_IP,
            net_mtu,
        );
        Ok(())
    }

    /// Creates the bridge NIC (NIC2) backed by vmnet.framework for container
    /// IP routing. The vmnet interface runs in Shared (NAT) mode, providing a
    /// macOS bridge interface (e.g., bridge101) that the host route reconciler
    /// can target with `route add 172.16.0.0/12 → bridge101`.
    ///
    /// Data path: vmnet <-> VmnetRelay (async) <-> socketpair <-> DeviceManager <-> Guest NIC2.
    #[cfg(feature = "vmnet")]
    pub(in crate::vmm) fn create_hv_bridge_nic(
        &mut self,
        device_manager: &mut crate::device::DeviceManager,
        memory_manager: &mut crate::memory::MemoryManager,
        irq_chip: &crate::irq::IrqChip,
    ) -> Result<()> {
        use arcbox_vmnet::{Vmnet, VmnetConfig, VmnetRelay};

        // Parse MAC from config (stable per VM for bridge FDB lookup). A
        // restored guest keeps using the MAC it booted with, so a checkpoint's
        // MAC stands in when none is configured, and must not contradict one.
        let configured = self
            .config
            .bridge_nic_mac
            .as_deref()
            .map(arcbox_net::darwin::parse_mac)
            .transpose()
            .map_err(|e| VmmError::Device(format!("invalid bridge NIC MAC: {e}")))?;
        #[cfg(feature = "gic")]
        let saved = self.hv_restore.as_ref().and_then(|r| r.bridge_mac());
        #[cfg(not(feature = "gic"))]
        let saved = None;
        let config = match (configured, saved) {
            (Some(c), Some(s)) if c != s => {
                return Err(VmmError::invalid_state(format!(
                    "bridge NIC MAC {} differs from the checkpoint's {}",
                    arcbox_net::darwin::format_mac(&c),
                    arcbox_net::darwin::format_mac(&s)
                )));
            }
            (Some(mac), _) | (None, Some(mac)) => VmnetConfig::shared().with_mac(mac),
            (None, None) => VmnetConfig::shared(),
        };

        let vmnet = std::sync::Arc::new(
            Vmnet::new(config).map_err(|e| VmmError::Device(format!("vmnet start failed: {e}")))?,
        );

        let info = vmnet
            .interface_info()
            .ok_or_else(|| VmmError::Device("vmnet interface_info unavailable".to_string()))?;

        let vmnet_mac = info.mac;
        tracing::info!(
            mac = arcbox_net::darwin::format_mac(&vmnet_mac),
            mtu = info.mtu,
            "HV bridge NIC: vmnet interface created"
        );

        // Create socketpair for the relay (same pattern as NIC1).
        let mut fds: [libc::c_int; 2] = [0; 2];
        // SAFETY: `fds` is a valid 2-element array; socketpair writes two
        // fds into it on success.
        let ret = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        if ret != 0 {
            return Err(VmmError::Device(format!(
                "socketpair for vmnet bridge failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        // fds[0] = HV side (DeviceManager reads/writes bridge frames)
        // fds[1] = relay side (VmnetRelay forwards to vmnet)
        // SAFETY: Both fds are fresh from socketpair with sole ownership.
        let hv_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: Same as above for the peer fd.
        let relay_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        // Set large buffers + non-blocking on HV side.
        // SAFETY: `hv_fd` is a live OwnedFd from the socketpair above.
        // `buf_size` lives on the stack for the whole block; setsockopt
        // copies out during the call. fcntl F_SETFL is side-effect-only.
        unsafe {
            let buf_size: libc::c_int = 8 * 1024 * 1024;
            if libc::setsockopt(
                hv_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const buf_size).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                tracing::warn!(
                    "bridge setsockopt SO_SNDBUF failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            if libc::setsockopt(
                hv_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const buf_size).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                tracing::warn!(
                    "bridge setsockopt SO_RCVBUF failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            let flags = libc::fcntl(hv_fd.as_raw_fd(), libc::F_GETFL, 0);
            if flags == -1 {
                return Err(VmmError::Device(format!(
                    "bridge fcntl F_GETFL failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            if libc::fcntl(hv_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1 {
                return Err(VmmError::Device(format!(
                    "bridge fcntl F_SETFL O_NONBLOCK failed: {}",
                    std::io::Error::last_os_error()
                )));
            }

            // AF_UNIX SOCK_DGRAM buffers live on the *peer*'s side: the
            // guest→host direction (DeviceManager write → relay_fd read)
            // needs relay_fd's SO_RCVBUF sized. Without this, bulk guest
            // TX on the bridge NIC hits ENOBUFS at the system default
            // (≈8 KiB) and drops packets.
            if libc::setsockopt(
                relay_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const buf_size).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                tracing::warn!(
                    "bridge setsockopt relay_fd SO_RCVBUF failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            if libc::setsockopt(
                relay_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const buf_size).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                tracing::warn!(
                    "bridge setsockopt relay_fd SO_SNDBUF failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }

        // Register the bridge VirtioNet device with the vmnet MAC, MTU, and TSO.
        // `vmnet.framework` transmits standard L2 frames without virtio-net GSO
        // headers, so `set_tx_gso_segment_mtu` software-segments guest TSO packets
        // into MTU-sized Ethernet frames before batch-submitting via `sendmsg_x`.
        let bridge_mtu = if info.mtu == 0 { 1500 } else { info.mtu };
        let net_config = arcbox_virtio::net::NetConfig {
            mac: vmnet_mac,
            mtu: bridge_mtu,
            ..Default::default()
        };
        let mut bridge_dev = arcbox_virtio::net::VirtioNet::new(net_config);
        bridge_dev.enable_tso_features();
        bridge_dev.set_tx_gso_segment_mtu(Some(bridge_mtu));
        let (bridge_device_id, bridge_arc) = device_manager.register_virtio_device(
            crate::device::DeviceType::VirtioNet,
            "virtio-net-bridge",
            bridge_dev,
            memory_manager,
            irq_chip,
        )?;
        // Hand DeviceManager the typed handle so hot-path methods can reach
        // the concrete VirtioNet without a HashMap lookup + dyn dispatch.
        device_manager.set_bridge_net(bridge_device_id, bridge_arc);

        // Wire the bridge fd to the DeviceManager for TX, and feed RX through an
        // event-driven AsyncFd task into `RxInjectThread` (`rx-inject-bridge`).
        device_manager.set_bridge_host_fd(hv_fd.as_raw_fd(), bridge_device_id);
        let bridge_rx_fd = dup_nonblock_cloexec(hv_fd.as_raw_fd())?;
        let (bridge_waker, bridge_waiter) = arcbox_net_inject::wake::pair()
            .map_err(|e| VmmError::Device(format!("bridge rx-inject wake pipe failed: {e}")))?;
        let (bridge_frame_tx, bridge_frame_rx) =
            arcbox_net_inject::wake::WakeSender::bounded(4096, bridge_waker.clone());
        device_manager.set_bridge_rx_inject_channel(bridge_frame_rx);
        device_manager.set_bridge_rx_inject_wake(bridge_waker, bridge_waiter);

        // Spawn vmnet relay and event-driven bridge RX pump tasks.
        let cancel = tokio_util::sync::CancellationToken::new();
        let rx_cancel = cancel.clone();
        let relay = VmnetRelay::new(std::sync::Arc::clone(&vmnet), cancel.clone());

        let runtime = tokio::runtime::Handle::try_current().map_err(|e| {
            VmmError::Device(format!("tokio runtime not available for vmnet relay: {e}"))
        })?;

        runtime.spawn(pump_bridge_rx_to_inject(
            bridge_rx_fd,
            bridge_frame_tx,
            rx_cancel,
        ));
        runtime.spawn(async move {
            if let Err(e) = relay.run(relay_fd).await {
                tracing::error!("HV vmnet relay exited with error: {e}");
            }
        });

        // Store state for cleanup (reuses the same Vmm fields as VZ path).
        self.vmnet_bridge = Some(vmnet);
        self.vmnet_relay_cancel = Some(cancel);
        self.hv_bridge_net_fd = Some(hv_fd);

        tracing::info!("HV bridge NIC (NIC2) ready: vmnet relay + rx-inject-bridge configured");
        Ok(())
    }
}

/// Duplicates `fd` with `FD_CLOEXEC` and `O_NONBLOCK` so async RX polling owns
/// an independent file descriptor alongside synchronous TX writes.
#[cfg(feature = "vmnet")]
fn dup_nonblock_cloexec(fd: libc::c_int) -> Result<OwnedFd> {
    // SAFETY: `fd` is a live file descriptor owned by the caller;
    // `F_DUPFD_CLOEXEC` returns a new descriptor >= 0 on success.
    let dup_raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_raw < 0 {
        return Err(VmmError::Device(format!(
            "bridge dup(F_DUPFD_CLOEXEC) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `dup_raw` is a fresh valid descriptor owned solely here.
    let dup_fd = unsafe { OwnedFd::from_raw_fd(dup_raw) };
    // SAFETY: `dup_fd` is valid; `F_GETFL` / `F_SETFL` only toggle status flags.
    unsafe {
        let flags = libc::fcntl(dup_fd.as_raw_fd(), libc::F_GETFL, 0);
        if flags == -1
            || libc::fcntl(dup_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1
        {
            return Err(VmmError::Device(format!(
                "bridge dup fcntl(O_NONBLOCK) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
    }
    Ok(dup_fd)
}

/// Event-driven bridge RX forwarder: parks on `AsyncFd::readable()` (0 Hz idle)
/// and drains incoming L2 Ethernet frames into `RxInjectThread` (`rx-inject-bridge`).
#[cfg(feature = "vmnet")]
async fn pump_bridge_rx_to_inject(
    bridge_rx_fd: OwnedFd,
    frame_tx: arcbox_net_inject::wake::WakeSender<Vec<u8>>,
    cancel: tokio_util::sync::CancellationToken,
) {
    // SAFETY: `bridge_rx_fd` is an `OwnedFd` owned exclusively by `async_fd`,
    // guaranteeing the descriptor remains open until `async_fd` is dropped.
    let async_fd = match unsafe { tokio::io::unix::AsyncFd::register(bridge_rx_fd) } {
        Ok(fd) => fd,
        Err(e) => {
            tracing::error!("HV bridge RX AsyncFd registration failed: {e}");
            return;
        }
    };
    let mut buf = vec![0u8; 9216];
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            ready = async_fd.readable() => {
                let Ok(mut guard) = ready else {
                    break;
                };
                let raw_fd = async_fd.get_ref().as_raw_fd();
                loop {
                    // SAFETY: `raw_fd` is live inside `async_fd`, and `buf` is a
                    // uniquely owned `9216`-byte buffer valid for writes.
                    let n = unsafe {
                        libc::recv(
                            raw_fd,
                            buf.as_mut_ptr().cast::<libc::c_void>(),
                            buf.len(),
                            libc::MSG_DONTWAIT,
                        )
                    };
                    match n.cmp(&0) {
                        std::cmp::Ordering::Greater => {
                            let len = n as usize;
                            if let Err(crossbeam_channel::TrySendError::Disconnected(_)) =
                                frame_tx.try_send(buf[..len].to_vec())
                            {
                                return;
                            }
                        }
                        std::cmp::Ordering::Equal => {}
                        std::cmp::Ordering::Less => {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == std::io::ErrorKind::WouldBlock {
                                guard.clear_ready();
                                break;
                            }
                            if err.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            tracing::debug!("HV bridge RX recv stopped: {err}");
                            return;
                        }
                    }
                }
            }
        }
    }
}
