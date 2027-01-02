//! macOS QEMU TCG backend: the System VM in a `qemu-system-aarch64` child,
//! for Apple silicon Macs without hardware virtualization.
//!
//! QEMU owns the vCPUs, guest RAM and the virtio transport; the daemon keeps
//! what it owns on every backend. NIC1 and the bridge NIC are the same
//! frame socketpairs VZ attaches (`darwin_net`), the bridge NIC's relayed to
//! a vmnet interface the daemon runs, so QEMU needs no vmnet entitlement;
//! `hvc0` and `hvc1` are `virtconsole` ports whose socketpairs feed the
//! engine's serial drain; QMP drives the lifecycle.
//! Every descriptor QEMU needs is inherited at spawn (`process`), so it
//! opens no socket of its own.
//!
//! virtio-fs and vsock come from vhost-user back-ends in the daemon, one per
//! shared directory and one for vsock, each serving one end of a socketpair
//! whose other end QEMU inherits. QEMU blocks in device realize until a
//! back-end answers, so each one starts in [`QemuMachine::initialize`],
//! before QEMU, and stops with it.

mod args;
mod process;
mod qmp;

use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arcbox_vhost_user::fs::{FsBackend, FsShare};
use arcbox_virtio::vsock::vhost_user::VhostUserVsock;

use super::darwin_net;
use crate::error::{Result, VmmError};
use crate::vmm::{QemuHost, VmmConfig};

pub use process::reap_orphaned_qemu;

/// A QEMU machine: the command line it was given, the process once
/// started, and the host ends of every channel into it.
pub struct QemuMachine {
    config: VmmConfig,
    host: QemuHost,
    /// The owner's run flag; cleared when the guest goes down.
    running: Arc<AtomicBool>,
    reset_requested: Arc<AtomicBool>,
    shared_dns: Option<arcbox_net::dns::SharedDns>,
    proxy_env: Option<arcbox_fakeip::proxy_detect::ProxyEnvironment>,
    compact_network_pool: bool,
    egress_policy: arcbox_net::darwin::guest_nat::EgressPolicy,
    /// This run's pidfile, under [`QemuHost::run_dir`].
    pidfile: PathBuf,
    /// Built by `initialize`, spent by `start`.
    launch: Option<Launch>,
    /// The host ends of `hvc0` and `hvc1`.
    consoles: Option<[OwnedFd; 2]>,
    net_cancel: Option<tokio_util::sync::CancellationToken>,
    /// The vmnet interface behind the bridge NIC, while it runs.
    #[cfg(feature = "vmnet")]
    vmnet_bridge: Option<darwin_net::VmnetBridge>,
    inbound_listener_manager: Option<arcbox_net::darwin::inbound_relay::InboundListenerManager>,
    /// The virtio-fs back-ends, one per shared directory.
    shares: Vec<FsBackend>,
    /// The vsock back-end every host connection into the guest goes through.
    vsock: Option<VhostUserVsock>,
    process: Option<process::QemuProcess>,
    qmp: Option<qmp::Qmp>,
    /// Completed by the guest's power-off; see [`Self::wait_for_poweroff`].
    poweroff_rx: Option<crossbeam_channel::Receiver<()>>,
    poweroff_observed: bool,
}

/// What `start` hands QEMU.
struct Launch {
    argv: Vec<std::ffi::OsString>,
    /// QEMU's ends, inherited at spawn and closed here right after.
    inherited: Vec<OwnedFd>,
    qmp: UnixStream,
}

impl QemuMachine {
    /// Creates an unstarted machine for `config`.
    ///
    /// # Errors
    ///
    /// Returns an error when the config names no QEMU binary.
    pub fn new(config: VmmConfig, running: Arc<AtomicBool>) -> Result<Self> {
        let host = config.qemu.clone().ok_or_else(|| {
            VmmError::config("the QEMU backend needs a QEMU binary, and none is configured")
        })?;
        let pidfile = host
            .run_dir
            .join(format!("{}.pid", uuid::Uuid::new_v4().simple()));
        Ok(Self {
            config,
            host,
            running,
            reset_requested: Arc::new(AtomicBool::new(false)),
            shared_dns: None,
            proxy_env: None,
            compact_network_pool: false,
            egress_policy: arcbox_net::darwin::guest_nat::EgressPolicy::Permissive,
            pidfile,
            launch: None,
            consoles: None,
            net_cancel: None,
            #[cfg(feature = "vmnet")]
            vmnet_bridge: None,
            inbound_listener_manager: None,
            shares: Vec::new(),
            vsock: None,
            process: None,
            qmp: None,
            poweroff_rx: None,
            poweroff_observed: false,
        })
    }

    /// Sets the shared DNS policy. Must be called before [`Self::initialize`].
    pub fn set_shared_dns(&mut self, dns: arcbox_net::dns::SharedDns) {
        self.shared_dns = Some(dns);
    }

    /// Sets the egress proxy. Must be called before [`Self::initialize`].
    pub fn set_proxy_env(&mut self, env: arcbox_fakeip::proxy_detect::ProxyEnvironment) {
        self.proxy_env = Some(env);
    }

    /// Selects the compact per-VM NAT packet pool. Must be called before [`Self::initialize`].
    pub fn set_compact_network_pool(&mut self, compact: bool) {
        self.compact_network_pool = compact;
    }

    /// Returns whether the compact per-VM NAT packet pool is enabled.
    #[allow(dead_code)]
    #[must_use]
    pub const fn compact_network_pool(&self) -> bool {
        self.compact_network_pool
    }

    /// Sets the outbound egress policy. Must be called before [`Self::initialize`].
    pub fn set_egress_policy(&mut self, policy: arcbox_net::darwin::guest_nat::EgressPolicy) {
        self.egress_policy = policy;
    }

    /// Returns the outbound egress policy.
    #[allow(dead_code)]
    #[must_use]
    pub const fn egress_policy(&self) -> &arcbox_net::darwin::guest_nat::EgressPolicy {
        &self.egress_policy
    }

    /// Creates every channel into the guest and renders the command line.
    pub fn initialize(&mut self) -> Result<()> {
        if !self.host.binary.is_file() {
            return Err(VmmError::config(format!(
                "QEMU binary not found at {}",
                self.host.binary.display()
            )));
        }
        check_cpu(&self.host.binary)?;
        std::fs::create_dir_all(&self.host.run_dir)?;
        let mut inherited = Vec::new();

        let (qmp, qmp_theirs) = stream_pair()?;
        let qmp_fd = qmp_theirs.as_raw_fd();
        inherited.push(qmp_theirs);

        let mut console_fds = [0; 2];
        let mut consoles = Vec::with_capacity(2);
        for fd in &mut console_fds {
            let (ours, theirs) = stream_pair()?;
            // The serial drain watches these with a non-blocking reactor.
            set_nonblocking(ours.as_raw_fd())?;
            *fd = theirs.as_raw_fd();
            inherited.push(theirs);
            consoles.push(OwnedFd::from(ours));
        }

        let net_fd = if self.config.networking {
            // Untagged frames at the default MTU; QEMU's dgram netdev
            // carries no virtio-net header, as VZ's file handle does not.
            let nic = darwin_net::GuestNic::new(
                1500,
                self.shared_dns.as_ref(),
                self.proxy_env.clone(),
                arcbox_net::darwin::guest_nat::GuestNatOptions {
                    egress_policy: self.egress_policy.clone(),
                    compact_pool: self.compact_network_pool,
                },
            )?;
            self.net_cancel = Some(nic.cancel);
            self.inbound_listener_manager = Some(nic.inbound);
            let fd = nic.guest_fd.as_raw_fd();
            inherited.push(nic.guest_fd);
            Some(fd)
        } else {
            None
        };

        // Each back-end serves before QEMU starts, which blocks in device
        // realize until it answers. Read-only shares enforce EROFS in the host
        // FUSE dispatcher, matching HV.
        let mut shares = Vec::with_capacity(self.config.shared_dirs.len());
        for dir in &self.config.shared_dirs {
            let (ours, theirs) = stream_pair()?;
            let backend = qemu_fs_share(dir)
                .spawn(ours)
                .map_err(|e| VmmError::Device(format!("virtio-fs share {}: {e}", dir.tag)))?;
            self.shares.push(backend);
            shares.push(args::FsShare {
                tag: dir.tag.clone(),
                chardev_fd: theirs.as_raw_fd(),
            });
            inherited.push(theirs);
        }
        let vsock_fd = if self.config.vsock {
            let (ours, theirs) = stream_pair()?;
            let cid = u64::from(self.config.guest_cid.unwrap_or(3));
            self.vsock = Some(VhostUserVsock::spawn(cid, ours)?);
            let fd = theirs.as_raw_fd();
            inherited.push(theirs);
            Some(fd)
        } else {
            None
        };

        #[cfg(feature = "vmnet")]
        let bridge_net = self.bridge_nic().map(|nic| {
            let fd = nic.guest_fd.as_raw_fd();
            inherited.push(nic.guest_fd);
            self.vmnet_bridge = Some(nic.vmnet);
            (fd, nic.mac)
        });
        #[cfg(not(feature = "vmnet"))]
        let bridge_net: Option<(RawFd, String)> = None;

        let argv = args::qemu_args(&args::QemuArgs {
            kernel: &self.config.kernel_path,
            initrd: self.config.initrd_path.as_deref(),
            cmdline: &self.config.kernel_cmdline,
            vcpus: self.config.vcpu_count,
            memory_mib: self.config.memory_size / (1024 * 1024),
            pidfile: &self.pidfile,
            qmp_fd,
            console_fds,
            net_fd,
            bridge_net: bridge_net
                .as_ref()
                .map(|(fd, mac)| args::BridgeNet { fd: *fd, mac }),
            disks: &self.config.block_devices,
            vsock_fd,
            shares: &shares,
        })
        .map_err(VmmError::config)?;

        let [console, agent_log] = <[OwnedFd; 2]>::try_from(consoles)
            .map_err(|_| VmmError::Device("expected two console channels".into()))?;
        self.consoles = Some([console, agent_log]);
        self.launch = Some(Launch {
            argv,
            inherited,
            qmp,
        });
        Ok(())
    }

    /// The bridge NIC (NIC2), for host→container routing, when networking
    /// is on and vmnet starts. Without it the guest boots all the same and
    /// only the container addresses are unreachable from the host, so a
    /// failure is reported once here and not retried.
    #[cfg(feature = "vmnet")]
    fn bridge_nic(&self) -> Option<darwin_net::BridgeNic> {
        if !self.config.networking {
            return None;
        }
        darwin_net::BridgeNic::new(self.config.bridge_nic_mac.as_deref())
            .inspect_err(|e| {
                tracing::warn!(
                    error = %e,
                    "no bridge NIC: the host cannot reach container IPs on this run"
                );
            })
            .ok()
    }

    /// The bridge NIC's vmnet interface, while it runs.
    #[cfg(feature = "vmnet")]
    pub fn vmnet_interface_info(&self) -> Option<arcbox_vmnet::VmnetInterfaceInfo> {
        self.vmnet_bridge
            .as_ref()
            .and_then(darwin_net::VmnetBridge::interface_info)
    }

    /// Spawns QEMU and negotiates QMP.
    ///
    /// # Errors
    ///
    /// Returns an error, with QEMU's stderr, when it cannot be spawned or
    /// exits before QMP answers.
    pub fn start(&mut self) -> Result<()> {
        let launch = self
            .launch
            .take()
            .ok_or_else(|| VmmError::invalid_state("QEMU machine is not initialized"))?;
        let (poweroff_tx, poweroff_rx) = crossbeam_channel::unbounded();
        self.poweroff_rx = Some(poweroff_rx);
        self.poweroff_observed = false;
        self.running.store(true, Ordering::SeqCst);
        let fds: Vec<RawFd> = launch.inherited.iter().map(AsRawFd::as_raw_fd).collect();
        tracing::info!(argv = ?launch.argv, "starting QEMU");
        let running = Arc::clone(&self.running);
        let process =
            process::QemuProcess::spawn(&self.host.binary, &launch.argv, &fds, move || {
                // Exiting without a SHUTDOWN event (a crash) stops the VM too.
                running.store(false, Ordering::SeqCst);
            });
        // QEMU holds its own copies now.
        drop(launch.inherited);
        let process = process.inspect_err(|_| self.running.store(false, Ordering::SeqCst))?;

        let events = qmp::GuestEvents {
            running: Arc::clone(&self.running),
            reset_requested: Arc::clone(&self.reset_requested),
            poweroff: poweroff_tx,
        };
        match qmp::Qmp::connect(launch.qmp, events) {
            Ok(qmp) => {
                self.qmp = Some(qmp);
                self.process = Some(process);
                Ok(())
            }
            Err(e) => {
                let stderr = match process.terminate(|| {}) {
                    Ok(stderr) => stderr,
                    Err(process) => {
                        // `stop` tries again; until it succeeds the run
                        // keeps its pidfile.
                        self.process = Some(process);
                        "QEMU survived SIGKILL".to_string()
                    }
                };
                self.running.store(false, Ordering::SeqCst);
                Err(VmmError::Device(format!(
                    "QEMU failed to start ({e}): {stderr}"
                )))
            }
        }
    }

    /// Pauses the vCPUs.
    pub fn pause(&self) -> Result<()> {
        self.command("stop").map(drop)
    }

    /// Resumes the vCPUs.
    pub fn resume(&self) -> Result<()> {
        self.command("cont").map(drop)
    }

    fn command(&self, command: &str) -> Result<serde_json::Value> {
        self.qmp
            .as_ref()
            .ok_or_else(|| VmmError::invalid_state("QEMU is not running"))?
            .execute(command)
    }

    /// Ends QEMU — `quit`, then SIGTERM, then SIGKILL — and releases every
    /// host resource of the run. A guest that already shut down leaves an
    /// exited process, which only needs reaping.
    ///
    /// # Errors
    ///
    /// Returns an error when QEMU outlives SIGKILL, stuck in host I/O. The
    /// machine then keeps the process, its QMP session and its pidfile, so
    /// a later stop tries again.
    pub fn stop(&mut self) -> Result<()> {
        let qmp = self.qmp.take();
        if let Some(process) = self.process.take() {
            let terminated = process.terminate(|| {
                if let Some(qmp) = &qmp {
                    let _ = qmp.execute("quit");
                }
            });
            if let Err(process) = terminated {
                self.process = Some(process);
                self.qmp = qmp;
                return Err(VmmError::Device("QEMU survived SIGKILL".into()));
            }
        }
        if let Some(qmp) = qmp {
            qmp.join();
        }
        self.stop_backends();
        self.running.store(false, Ordering::SeqCst);
        // QEMU removes its pidfile on a clean exit only.
        let _ = std::fs::remove_file(&self.pidfile);
        if let Some(cancel) = self.net_cancel.take() {
            cancel.cancel();
        }
        #[cfg(feature = "vmnet")]
        if let Some(bridge) = self.vmnet_bridge.take() {
            bridge.stop();
        }
        self.consoles = None;
        self.launch = None;
        Ok(())
    }

    /// Waits for the guest's power-off. `running` is whether the owner
    /// considers the VM running; a completion already observed answers
    /// `true` regardless.
    pub fn wait_for_poweroff(&mut self, timeout: Duration, running: bool) -> Result<bool> {
        if self.poweroff_observed {
            return Ok(true);
        }
        if !running {
            return Ok(false);
        }
        let receiver = self
            .poweroff_rx
            .as_ref()
            .ok_or_else(|| VmmError::invalid_state("QEMU is not running"))?;
        match receiver.recv_timeout(timeout) {
            Ok(()) => {
                self.poweroff_observed = true;
                Ok(true)
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(false),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(VmmError::Vcpu(
                "QEMU exited without the guest powering off".into(),
            )),
        }
    }

    /// Whether the guest asked for a reset.
    pub fn reset_requested(&self) -> bool {
        self.reset_requested.load(Ordering::SeqCst)
    }

    /// Clears the reset request before a reboot.
    pub fn clear_reset_requested(&self) {
        self.reset_requested.store(false, Ordering::SeqCst);
    }

    /// Disconnects every vhost-user back-end and waits for it. QEMU has
    /// gone by then, so each one has usually finished already.
    fn stop_backends(&mut self) {
        for share in self.shares.drain(..) {
            let tag = share.tag().to_owned();
            if let Err(e) = share.stop() {
                tracing::warn!(tag, error = %e, "virtio-fs back-end ended with an error");
            }
        }
        if let Some(vsock) = self.vsock.take()
            && let Err(e) = vsock.stop()
        {
            tracing::warn!(error = %e, "vsock back-end ended with an error");
        }
    }

    /// Opens a host-initiated vsock connection to `port` in the guest and
    /// returns the host end, which the caller owns. As on HV, the call
    /// returns before the guest answers: a refused connection reads as EOF.
    ///
    /// # Errors
    ///
    /// Returns an error when the machine has no running vsock back-end.
    pub fn connect_vsock(&self, port: u32) -> Result<RawFd> {
        let vsock = self
            .vsock
            .as_ref()
            .ok_or_else(|| VmmError::invalid_state("QEMU vsock back-end is not running"))?;
        Ok(vsock.connect_vsock(port)?.into_raw_fd())
    }

    /// Duplicates the host ends of `hvc0` and `hvc1` for the serial drain.
    pub fn dup_serial_readers(&self) -> Result<arcbox_hypervisor::darwin::SerialReaders> {
        let [console, agent_log] = self
            .consoles
            .as_ref()
            .ok_or_else(|| VmmError::invalid_state("QEMU consoles are not open"))?;
        Ok(arcbox_hypervisor::darwin::SerialReaders {
            console: console.try_clone()?,
            agent_log: agent_log.try_clone()?,
        })
    }

    /// The port-forwarding listener manager, while the machine owns it.
    pub const fn inbound_listener_manager(
        &mut self,
    ) -> Option<&mut arcbox_net::darwin::inbound_relay::InboundListenerManager> {
        self.inbound_listener_manager.as_mut()
    }

    /// Takes the port-forwarding listener manager.
    pub const fn take_inbound_listener_manager(
        &mut self,
    ) -> Option<arcbox_net::darwin::inbound_relay::InboundListenerManager> {
        self.inbound_listener_manager.take()
    }
}

/// Refuses a QEMU that cannot create the guest CPU, before anything starts:
/// a build without ArcBox's patches has no `dic` property, and its guest
/// would run stale code from the `arcbox` share (see `args::CPU`). Takes a
/// QEMU start on an empty machine, about 20 ms.
fn check_cpu(binary: &std::path::Path) -> Result<()> {
    let (qmp, theirs) = stream_pair()?;
    // Queued for QMP to read after its greeting.
    std::io::Write::write_all(
        &mut &qmp,
        b"{\"execute\":\"qmp_capabilities\"}\n{\"execute\":\"quit\"}\n",
    )?;
    let fd = theirs.as_raw_fd();
    let result = process::run_to_exit(binary, &args::cpu_check_args(fd), &[fd])?;
    result.map_err(|stderr| {
        VmmError::config(format!(
            "QEMU at {} cannot create the System VM's CPU ({stderr}). The QEMU backend needs \
             ArcBox's QEMU build (arcboxlabs/qemu), whose `dic` CPU property keeps the guest \
             from running stale code from its virtio-fs shares: point [qemu] path at that \
             build, or leave it unset where this ArcBox release installs one",
            binary.display()
        ))
    })
}

/// A connected `SOCK_STREAM` pair, both ends close-on-exec.
fn stream_pair() -> Result<(UnixStream, OwnedFd)> {
    let (ours, theirs) = UnixStream::pair()?;
    // `UnixStream::pair` marks both ends close-on-exec on macOS too.
    Ok((ours, OwnedFd::from(theirs)))
}

/// Builds the vhost-user [`FsShare`] for a guest `VirtioFS` directory.
fn qemu_fs_share(dir: &crate::vmm::SharedDirConfig) -> FsShare {
    FsShare::new(&dir.tag, &dir.host_path).with_read_only(dir.read_only)
}

fn set_nonblocking(fd: RawFd) -> Result<()> {
    // SAFETY: F_GETFL/F_SETFL on a descriptor the caller owns.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags == -1 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmm::SharedDirConfig;

    #[test]
    fn shared_dir_read_only_propagates_to_qemu_fs_share() {
        let dir = tempfile::tempdir().unwrap();

        let rw_share = qemu_fs_share(&SharedDirConfig {
            host_path: dir.path().to_path_buf(),
            tag: "rw".into(),
            read_only: false,
            dax: false,
        });
        assert!(!rw_share.read_only);
        assert_eq!(rw_share.tag, "rw");
        assert_eq!(rw_share.source, dir.path());

        let ro_share = qemu_fs_share(&SharedDirConfig {
            host_path: dir.path().to_path_buf(),
            tag: "ro".into(),
            read_only: true,
            dax: false,
        });
        assert!(ro_share.read_only);
        assert_eq!(ro_share.tag, "ro");
        assert_eq!(ro_share.source, dir.path());
    }
}
