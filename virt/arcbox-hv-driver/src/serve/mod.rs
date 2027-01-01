//! The `arcbox-hv-vmm` process: one Hypervisor.framework VM, served to the
//! driver over a Unix socket.
//!
//! The process starts with no VM and waits for `Boot` or `Restore`; that
//! split is the driver's `Prepare`. The VM itself is
//! [`HvMachineDriver`]'s, in this process, and every request maps onto one
//! of its handle's capabilities. When the guest exits, every watcher gets
//! [`Event::Exited`] and the process exits with the guest's code. The
//! driver stops a VM by killing the process: there is nothing in it worth a
//! cleanup that the kernel does not do.
//!
//! Connections are served one thread each; the VM's async calls run on the
//! process's Tokio runtime through its handle.

use std::fs::Permissions;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use arcbox_vm_driver::{
    AfterCheckpoint, CheckpointKind, CheckpointOptions, ConsoleSpec, Error, PortForward, Result,
    ShutdownMode, VmDriver, VmEvent, VmHandle, VmId,
};
use arcbox_vmm::hv_driver::HvMachineDriver;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::driver::ensure_private_runtime_dir;
use crate::egress::EgressPolicy;
use crate::proto::{BootRequest, Booted, Event, Request, Response, RestoreRequest, WireError};
use crate::wire;

pub mod console;

/// What the process was started with.
pub struct Args {
    /// The control socket to bind.
    pub socket: PathBuf,
    /// The VM's id; a spec for another id is refused.
    pub id: VmId,
    /// Tunnel guest egress through the host's configured proxy.
    pub detect_proxy: bool,
    /// Default outbound isolation policy for this sandbox VMM process.
    pub default_egress_policy: EgressPolicy,
}

struct Server {
    id: VmId,
    /// The directory the socket is in: the VM's runtime dir.
    dir: PathBuf,
    driver: HvMachineDriver,
    default_egress_policy: EgressPolicy,
    active_egress_policy: Mutex<EgressPolicy>,
    runtime: Handle,
    /// Set by the first `Boot` or `Restore`, cleared if it fails.
    claimed: AtomicBool,
    /// The VM's console, which its checkpoints record.
    console: Mutex<ConsoleSpec>,
    vm: Mutex<Option<Vm>>,
    watchers: Mutex<Vec<UnixStream>>,
    /// Signals [`run`] to stop accepting connections and exit cleanly with
    /// the guest's exit code after the [`VmHandle`] has been stopped and dropped.
    exit_tx: watch::Sender<Option<i32>>,
}

struct Vm {
    handle: Arc<dyn VmHandle>,
    booted: Booted,
    forward: Option<Arc<tokio::sync::Mutex<Box<dyn PortForward>>>>,
}

/// Restores the process `umask` on drop.
struct UmaskGuard(libc::mode_t);

impl UmaskGuard {
    fn restrict_to_owner() -> Self {
        // SAFETY: `umask` is an unconditional POSIX syscall taking and returning `mode_t`.
        let prev = unsafe { libc::umask(0o177) };
        Self(prev)
    }
}

impl Drop for UmaskGuard {
    fn drop(&mut self) {
        // SAFETY: restoring the previous process umask captured in `restrict_to_owner`.
        unsafe {
            libc::umask(self.0);
        }
    }
}

/// Ensures the parent runtime directory has `0o700` permissions and binds
/// `socket` with `0o600` permissions (`V-04`).
pub(crate) fn bind_control_socket(socket: &Path) -> std::io::Result<UnixListener> {
    if let Some(parent) = socket.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_runtime_dir(parent)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(socket) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("control socket path {} is a directory", socket.display()),
            ));
        }
        std::fs::remove_file(socket)?;
    }
    let listener = {
        let _umask = UmaskGuard::restrict_to_owner();
        UnixListener::bind(socket)?
    };
    std::fs::set_permissions(socket, Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serves `args.socket` until the VM exits, returning the guest's exit code
/// after tearing down the live [`VmHandle`] and draining active connections.
pub fn run(args: Args, runtime: &tokio::runtime::Runtime) -> std::io::Result<i32> {
    let std_listener = bind_control_socket(&args.socket)?;
    std_listener.set_nonblocking(true)?;
    let proxy = args
        .detect_proxy
        .then(arcbox_fakeip::proxy_detect::ProxyEnvironment::detect);
    let (exit_tx, mut exit_rx) = watch::channel(None);
    let default_policy = args.default_egress_policy;
    let server = Arc::new(Server {
        id: args.id,
        dir: args.socket.parent().map_or_default(PathBuf::from),
        driver: HvMachineDriver::new(None, proxy)
            .with_default_egress_policy((&default_policy).into()),
        active_egress_policy: Mutex::new(default_policy.clone()),
        default_egress_policy: default_policy,
        runtime: runtime.handle().clone(),
        claimed: AtomicBool::new(false),
        console: Mutex::new(ConsoleSpec::Off),
        vm: Mutex::new(None),
        watchers: Mutex::new(Vec::new()),
        exit_tx,
    });
    tracing::info!(
        vm = %server.id,
        socket = %args.socket.display(),
        egress = ?server.effective_egress_policy(),
        "arcbox-hv-vmm ready"
    );

    runtime.block_on(async move {
        let listener = tokio::net::UnixListener::from_std(std_listener)?;
        let mut connections = JoinSet::new();
        let exit_code = loop {
            while connections.try_join_next().is_some() {}
            tokio::select! {
                biased;
                changed = exit_rx.wait_for(Option::is_some) => {
                    break changed.ok().and_then(|code| *code).unwrap_or(1);
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((conn, _)) => {
                            let std_conn = conn.into_std()?;
                            std_conn.set_nonblocking(false)?;
                            let srv = Arc::clone(&server);
                            connections.spawn_blocking(move || srv.serve(std_conn));
                        }
                        Err(e) => {
                            tracing::warn!("accept failed: {e}");
                        }
                    }
                }
            }
        };

        drop(listener);
        while connections.join_next().await.is_some() {}
        server.teardown_vm().await;
        drop(server);
        Ok(exit_code)
    })
}

/// Maximum time [`Server::serve`] keeps a transferred descriptor open while
/// waiting for the client to finish receiving it and close the one-shot
/// control connection.
const FD_HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);

impl Server {
    fn serve(self: &Arc<Self>, conn: UnixStream) {
        let request = match wire::recv::<Request>(&conn) {
            Ok((request, _)) => request,
            Err(e) => {
                tracing::debug!("unreadable request: {e}");
                return;
            }
        };
        if matches!(request, Request::Watch) {
            lock(&self.watchers).push(conn);
            return;
        }
        let (response, fd) = match self.handle(request) {
            Ok(answer) => answer,
            Err(e) => (Response::Error(WireError::from(&e)), None),
        };
        if let Err(e) = wire::send(&conn, &response, fd.as_ref().map(AsFd::as_fd)) {
            tracing::debug!("reply failed: {e}");
            return;
        }
        if fd.is_some() {
            wait_for_fd_handoff(&conn, FD_HANDOFF_TIMEOUT);
        }
        drop(fd);
    }

    fn handle(self: &Arc<Self>, request: Request) -> Result<(Response, Option<OwnedFd>)> {
        let plain = |r| Ok((r, None));
        match request {
            Request::Hello => plain(Response::Hello {
                pid: std::process::id(),
                id: self.id.clone(),
                vm: lock(&self.vm).as_ref().map(|vm| Booted {
                    state: vm.handle.state(),
                    ..vm.booted
                }),
            }),
            Request::Boot(req) => plain(Response::Booted(self.boot(*req)?)),
            Request::Restore(req) => {
                let RestoreRequest {
                    image,
                    spec,
                    egress_policy,
                } = *req;
                self.claim(&spec.id)?;
                self.record_egress_policy(egress_policy);
                let console = read_console(&image.dir);
                let handle = self.open_console(&console).and_then(|()| {
                    self.runtime
                        .block_on(self.driver.restore(&image, spec, &self.dir))
                });
                plain(Response::Booted(self.install(handle, console)?))
            }
            Request::Watch => unreachable!("served by `serve`"),
            Request::Dial(port) => {
                let handle = self.vm()?;
                let vsock = handle.vsock().ok_or_else(|| absent("vsock"))?;
                let conn = self.runtime.block_on(vsock.dial(port))?;
                Ok((Response::Fd, Some(conn.fd)))
            }
            Request::Checkpoint { dir, hold } => {
                let handle = self.vm()?;
                let checkpoint = handle.checkpoint().ok_or_else(|| absent("checkpoint"))?;
                let opts = CheckpointOptions {
                    after: if hold {
                        AfterCheckpoint::HoldQuiesced
                    } else {
                        AfterCheckpoint::Resume
                    },
                    kind: CheckpointKind::Full,
                };
                let image = self.runtime.block_on(checkpoint.checkpoint(&dir, opts))?;
                write_console(&dir, &lock(&self.console))?;
                plain(Response::Image(image))
            }
            Request::BalloonTarget(bytes) => {
                let handle = self.vm()?;
                let balloon = handle.balloon().ok_or_else(|| absent("balloon"))?;
                self.runtime.block_on(balloon.set_target(bytes))?;
                plain(Response::Ok)
            }
            Request::BalloonStats => {
                let handle = self.vm()?;
                let balloon = handle.balloon().ok_or_else(|| absent("balloon"))?;
                let stats = self.runtime.block_on(balloon.stats())?;
                plain(Response::Balloon {
                    target: stats.target_bytes,
                    current: stats.current_bytes,
                })
            }
            Request::Debug => {
                let handle = self.vm()?;
                let debug = handle.debug().ok_or_else(|| absent("debug"))?;
                plain(Response::Debug(debug.snapshot()))
            }
            Request::Console => {
                let reader = console::reader().ok_or_else(|| absent("console"))?;
                Ok((Response::Fd, Some(reader.try_clone_to_owned()?)))
            }
            Request::ForwardAdd(rule) => {
                let forward = self.forward()?;
                let port = self
                    .runtime
                    .block_on(async { forward.lock().await.add(rule.into()).await })?;
                plain(Response::Port(port))
            }
            Request::ForwardRemove(rule) => {
                let forward = self.forward()?;
                self.runtime
                    .block_on(async { forward.lock().await.remove(rule.into()).await });
                plain(Response::Ok)
            }
            Request::ForwardClear => {
                let forward = self.forward()?;
                self.runtime
                    .block_on(async { forward.lock().await.clear().await });
                plain(Response::Ok)
            }
        }
    }

    /// Boots `req.spec`. Its console is this process's: the machine itself
    /// boots without one.
    fn boot(self: &Arc<Self>, req: BootRequest) -> Result<Booted> {
        let BootRequest {
            mut spec,
            egress_policy,
        } = req;
        self.claim(&spec.id)?;
        self.record_egress_policy(egress_policy);
        let console = std::mem::take(&mut spec.console);
        let handle = self
            .open_console(&console)
            .and_then(|()| self.runtime.block_on(self.driver.boot(spec, &self.dir)));
        self.install(handle, console)
    }

    fn record_egress_policy(&self, policy: Option<EgressPolicy>) {
        let resolved = policy.unwrap_or_else(|| self.default_egress_policy.clone());
        self.driver.set_egress_policy((&resolved).into());
        *lock(&self.active_egress_policy) = resolved;
    }

    /// Returns the effective [`EgressPolicy`] for the booted or pending VM.
    #[must_use]
    pub fn effective_egress_policy(&self) -> EgressPolicy {
        lock(&self.active_egress_policy).clone()
    }

    fn open_console(&self, console: &ConsoleSpec) -> Result<()> {
        let opened = match console {
            ConsoleSpec::Off => Ok(()),
            ConsoleSpec::File(path) => console::to_file(path),
            ConsoleSpec::Pipe => console::to_pipe(),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "only Off, File and Pipe consoles are available",
            )),
        };
        opened.map_err(|e| Error::InvalidSpec(format!("hv: console: {e}")))
    }

    /// Refuses a spec for another VM, and a second VM in this process.
    fn claim(&self, id: &VmId) -> Result<()> {
        if *id != self.id {
            return Err(Error::InvalidSpec(format!("this process runs {}", self.id)));
        }
        if self.claimed.swap(true, Ordering::SeqCst) {
            return Err(Error::InvalidSpec(
                "this process already runs its VM".into(),
            ));
        }
        Ok(())
    }

    /// Keeps a booted VM, or releases the claim of a boot that failed.
    fn install(
        self: &Arc<Self>,
        handle: Result<Box<dyn VmHandle>>,
        console: ConsoleSpec,
    ) -> Result<Booted> {
        let handle: Arc<dyn VmHandle> = match handle {
            Ok(handle) => Arc::from(handle),
            Err(e) => {
                self.claimed.store(false, Ordering::SeqCst);
                return Err(e);
            }
        };
        let forward = handle
            .take_port_forward()
            .map(|f| Arc::new(tokio::sync::Mutex::new(f)));
        let booted = Booted {
            state: handle.state(),
            vsock: handle.vsock().is_some(),
            balloon: handle.balloon().is_some(),
            console: console == ConsoleSpec::Pipe,
            port_forward: forward.is_some(),
        };
        *lock(&self.console) = console;
        let events = handle.events();
        *lock(&self.vm) = Some(Vm {
            handle,
            booted,
            forward,
        });
        let server = Arc::clone(self);
        self.runtime.spawn(server.relay(events));
        Ok(booted)
    }

    /// Stops and drops the live [`VmHandle`] (if still installed) so guest
    /// RAM mappings and worker threads tear down deterministically before the
    /// process exits (`V-06`).
    async fn teardown_vm(&self) {
        let taken = lock(&self.vm).take();
        if let Some(vm) = taken {
            if let Some(forward) = vm.forward {
                forward.lock().await.clear().await;
                drop(forward);
            }
            if let Err(e) = vm.handle.shutdown(ShutdownMode::Kill).await {
                tracing::debug!(vm = %self.id, "shutdown during teardown: {e}");
            }
            drop(vm.handle);
        }
    }

    /// Forwards the VM's events to every watcher, tears down the [`VmHandle`]
    /// deterministically once the guest has exited, and signals [`run`] to exit.
    async fn relay(self: Arc<Self>, mut events: tokio::sync::broadcast::Receiver<VmEvent>) {
        loop {
            let event = match events.recv().await {
                Ok(VmEvent::ResetRequested) => Event::ResetRequested,
                Ok(VmEvent::Exited(status)) => Event::Exited(status),
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            if let Event::Exited(status) = event {
                self.teardown_vm().await;
                let watchers = std::mem::take(&mut *lock(&self.watchers));
                for watcher in &watchers {
                    let _ = wire::send(watcher, &event, None);
                }
                drop(watchers);
                let code = status.code.unwrap_or(1);
                tracing::info!(vm = %self.id, %status, "guest exited; arcbox-hv-vmm shutting down");
                let _ = self.exit_tx.send(Some(code));
                return;
            }
            lock(&self.watchers).retain(|w| wire::send(w, &event, None).is_ok());
        }
    }

    fn vm(&self) -> Result<Arc<dyn VmHandle>> {
        lock(&self.vm)
            .as_ref()
            .map(|vm| Arc::clone(&vm.handle))
            .ok_or_else(|| failed("no VM has booted in this process"))
    }

    fn forward(&self) -> Result<Arc<tokio::sync::Mutex<Box<dyn PortForward>>>> {
        lock(&self.vm)
            .as_ref()
            .and_then(|vm| vm.forward.clone())
            .ok_or_else(|| absent("port forwarding"))
    }
}

/// Waits until the peer closes the one-shot control connection (EOF) or
/// `timeout` elapses, keeping any descriptor sent in the reply open in this
/// process throughout.
///
/// On macOS XNU, closing the sender's last open descriptor for an `AF_UNIX`
/// socket while it is still in flight in an `SCM_RIGHTS` control message
/// leaves `fg_count == fg_msgcount == 1`. If `unp_gc()` runs during the
/// window between `soreceive()` dequeueing the mbuf and `unp_externalize()`
/// installing the descriptor in the receiver's table (triggered by closing
/// the control socket or any concurrent `AF_UNIX` close on the host), XNU
/// treats the socket as an unreachable cycle and flushes/disconnects its
/// receive side (`SS_CANTRCVMORE`, clearing `SS_ISCONNECTED`), so the
/// receiver immediately reads EOF (`0`) and `shutdown()` returns `ENOTCONN`
/// while the peer end stays open.
///
/// Because [`crate::control::Control::call_blocking`] closes its control
/// socket immediately after `wire::recv` returns (after `unp_externalize()`
/// completes), waiting for EOF here preserves `fg_count > fg_msgcount` across
/// the entire handoff without changing the wire protocol.
fn wait_for_fd_handoff(conn: &UnixStream, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut byte = [0u8; 1];
    let mut peer = conn;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_micros(1) {
            tracing::debug!("timed out waiting for peer to close control socket after fd handoff");
            return;
        }
        if conn.set_read_timeout(Some(remaining)).is_err() {
            return;
        }
        match peer.read(&mut byte) {
            Ok(0) => return,
            Ok(_) => {
                // Unexpected trailing byte on a one-shot request connection;
                // keep waiting for EOF up to `deadline`.
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                tracing::debug!("control socket fd handoff wait ended: {e}");
                return;
            }
        }
    }
}

/// The console a checkpoint's VM had, which the machine's own image does
/// not hold: the machine boots without one.
const CONSOLE_FILE: &str = "console.json";

fn write_console(dir: &Path, console: &ConsoleSpec) -> Result<()> {
    let json = serde_json::to_vec(console).map_err(std::io::Error::other)?;
    std::fs::write(dir.join(CONSOLE_FILE), json)?;
    Ok(())
}

/// An image without the record restores without a console.
fn read_console(dir: &Path) -> ConsoleSpec {
    std::fs::read(dir.join(CONSOLE_FILE))
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .unwrap_or_default()
}

/// A capability the VM was not built with; the driver's accessors do not
/// offer it, so only a confused client asks.
fn absent(what: &str) -> Error {
    failed(&format!("this VM has no {what}"))
}

fn failed(message: &str) -> Error {
    Error::Driver {
        driver: crate::NAME,
        message: message.to_owned(),
        source: None,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcbox_vm_driver::{ExitStatus, ForwardRule, VmRecord, VmState};
    use tokio::sync::broadcast;

    #[test]
    fn bind_control_socket_enforces_0700_dir_0600_socket_and_rejects_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let runtime_dir = root.path().join("rt");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::set_permissions(&runtime_dir, Permissions::from_mode(0o755)).unwrap();

        let sock_path = runtime_dir.join("vmm.sock");
        let _listener = bind_control_socket(&sock_path).unwrap();

        let dir_mode = std::fs::symlink_metadata(&runtime_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let sock_mode = std::fs::symlink_metadata(&sock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "runtime dir must be 0o700");
        assert_eq!(sock_mode, 0o600, "vmm.sock must be 0o600");

        let link_dir = root.path().join("symlink-rt");
        std::os::unix::fs::symlink(&runtime_dir, &link_dir).unwrap();
        assert!(ensure_private_runtime_dir(&link_dir).is_err());
    }

    struct TrackingForward(Arc<AtomicBool>);

    #[async_trait::async_trait]
    impl PortForward for TrackingForward {
        async fn add(&mut self, _rule: ForwardRule) -> Result<u16> {
            Ok(0)
        }
        async fn remove(&mut self, _rule: ForwardRule) {}
        async fn clear(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct TrackingHandle {
        id: VmId,
        events: broadcast::Sender<VmEvent>,
        shutdown_called: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for TrackingHandle {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl VmHandle for TrackingHandle {
        fn id(&self) -> &VmId {
            &self.id
        }
        fn record(&self) -> VmRecord {
            VmRecord {
                id: self.id.clone(),
                driver: crate::NAME.into(),
                runtime_dir: PathBuf::new(),
                process: None,
            }
        }
        fn state(&self) -> VmState {
            VmState::Running
        }
        fn events(&self) -> broadcast::Receiver<VmEvent> {
            self.events.subscribe()
        }
        async fn shutdown(&self, _mode: ShutdownMode) -> Result<ExitStatus> {
            self.shutdown_called.store(true, Ordering::SeqCst);
            Ok(ExitStatus::exited(0))
        }
    }

    #[tokio::test]
    async fn relay_stops_and_drops_live_vm_handle_before_signaling_exit() {
        let id = VmId::new("hv-clean-exit").unwrap();
        let (events_tx, events_rx) = broadcast::channel(4);
        let (exit_tx, mut exit_rx) = watch::channel(None);
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let forward_cleared = Arc::new(AtomicBool::new(false));

        let handle: Arc<dyn VmHandle> = Arc::new(TrackingHandle {
            id: id.clone(),
            events: events_tx.clone(),
            shutdown_called: Arc::clone(&shutdown_called),
            dropped: Arc::clone(&dropped),
        });
        let forward: Box<dyn PortForward> = Box::new(TrackingForward(Arc::clone(&forward_cleared)));
        let (watcher_server, watcher_client) = UnixStream::pair().unwrap();

        let server = Arc::new(Server {
            id,
            dir: PathBuf::new(),
            driver: HvMachineDriver::new(None, None),
            default_egress_policy: EgressPolicy::sandbox_restricted(),
            active_egress_policy: Mutex::new(EgressPolicy::sandbox_restricted()),
            runtime: Handle::current(),
            claimed: AtomicBool::new(true),
            console: Mutex::new(ConsoleSpec::Off),
            vm: Mutex::new(Some(Vm {
                handle,
                booted: Booted {
                    state: VmState::Running,
                    vsock: false,
                    balloon: false,
                    console: false,
                    port_forward: true,
                },
                forward: Some(Arc::new(tokio::sync::Mutex::new(forward))),
            })),
            watchers: Mutex::new(vec![watcher_server]),
            exit_tx,
        });

        let relay_task = tokio::spawn(Arc::clone(&server).relay(events_rx));
        events_tx
            .send(VmEvent::Exited(ExitStatus::exited(7)))
            .unwrap();
        relay_task.await.unwrap();

        assert!(lock(&server.vm).is_none());
        assert!(forward_cleared.load(Ordering::SeqCst));
        assert!(shutdown_called.load(Ordering::SeqCst));
        assert!(
            dropped.load(Ordering::SeqCst),
            "VmHandle must be dropped before process exit"
        );
        assert_eq!(*exit_rx.borrow_and_update(), Some(7));

        let (event, _) = wire::recv::<Event>(&watcher_client).unwrap();
        assert_eq!(event, Event::Exited(ExitStatus::exited(7)));
    }

    #[test]
    fn server_threads_default_and_override_egress_policy_into_hv_driver_on_boot_and_restore() {
        use arcbox_vm_driver::{
            BootSpec, CheckpointFormat, CheckpointImage, IsolationSpec, RestoreSpec, VmSpec,
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), Permissions::from_mode(0o700)).unwrap();
        let kernel_path = temp.path().join("vmlinux");
        std::fs::write(&kernel_path, b"").unwrap();
        let id = VmId::new("hv-wire-egress").unwrap();
        let spec = VmSpec {
            id: id.clone(),
            cpus: 2,
            memory_mib: 256,
            boot: BootSpec::Kernel {
                image: kernel_path,
                cmdline: "console=hvc0".into(),
                initrd: None,
            },
            disks: Vec::new(),
            nics: Vec::new(),
            vsock: None,
            shares: Vec::new(),
            console: ConsoleSpec::Off,
            balloon: false,
            entropy: false,
            dirty_tracking: false,
            isolation: IsolationSpec::None,
            rosetta: false,
            nested_virt: false,
            debug_console: None,
        };
        let ckpt_dir = temp.path().join("ckpt");
        std::fs::create_dir_all(&ckpt_dir).unwrap();
        std::fs::set_permissions(&ckpt_dir, Permissions::from_mode(0o700)).unwrap();
        std::fs::write(ckpt_dir.join("vm.json"), serde_json::to_vec(&spec).unwrap()).unwrap();
        let image = CheckpointImage {
            dir: ckpt_dir,
            format: CheckpointFormat::new(arcbox_vmm::hv_driver::FORMAT),
            kind: CheckpointKind::Full,
        };
        let (exit_tx, _exit_rx) = watch::channel(None);
        let server = Arc::new(Server {
            id: id.clone(),
            dir: temp.path().to_path_buf(),
            driver: HvMachineDriver::new(None, None),
            default_egress_policy: EgressPolicy::sandbox_restricted(),
            active_egress_policy: Mutex::new(EgressPolicy::sandbox_restricted()),
            runtime: rt.handle().clone(),
            claimed: AtomicBool::new(false),
            console: Mutex::new(ConsoleSpec::Off),
            vm: Mutex::new(None),
            watchers: Mutex::new(Vec::new()),
            exit_tx,
        });
        let assert_round_trip = |req: Request, expected: &EgressPolicy| {
            let (srv_conn, cli_conn) = UnixStream::pair().unwrap();
            wire::send(&cli_conn, &req, None).unwrap();
            server.serve(srv_conn);
            let _ = wire::recv::<Response>(&cli_conn).unwrap();
            assert_eq!(&server.effective_egress_policy(), expected);
            assert_eq!(
                server.driver.last_configured_egress_policy(),
                Some(expected.into())
            );
        };

        let restricted = EgressPolicy::sandbox_restricted();
        let custom = EgressPolicy::sandbox_restricted()
            .with_allow_host_ports([8080])
            .with_allow_local_network(true);
        assert_round_trip(
            Request::Boot(Box::new(BootRequest {
                spec: spec.clone(),
                egress_policy: None,
            })),
            &restricted,
        );
        assert_round_trip(
            Request::Boot(Box::new(BootRequest {
                spec,
                egress_policy: Some(custom.clone()),
            })),
            &custom,
        );

        let restore_spec = RestoreSpec {
            id,
            nics: Vec::new(),
            disks: Vec::new(),
            isolation: IsolationSpec::None,
        };
        assert_round_trip(
            Request::Restore(Box::new(RestoreRequest {
                image: image.clone(),
                spec: restore_spec.clone(),
                egress_policy: None,
            })),
            &restricted,
        );
        assert_round_trip(
            Request::Restore(Box::new(RestoreRequest {
                image,
                spec: restore_spec,
                egress_policy: Some(EgressPolicy::Disabled),
            })),
            &EgressPolicy::Disabled,
        );
    }

    struct SocketpairHandle {
        id: VmId,
        events: broadcast::Sender<VmEvent>,
        peer_tx: Mutex<std::sync::mpsc::Sender<UnixStream>>,
    }

    #[async_trait::async_trait]
    impl VmHandle for SocketpairHandle {
        fn id(&self) -> &VmId {
            &self.id
        }
        fn record(&self) -> VmRecord {
            VmRecord {
                id: self.id.clone(),
                driver: crate::NAME.into(),
                runtime_dir: PathBuf::new(),
                process: None,
            }
        }
        fn state(&self) -> VmState {
            VmState::Running
        }
        fn events(&self) -> broadcast::Receiver<VmEvent> {
            self.events.subscribe()
        }
        async fn shutdown(&self, _mode: ShutdownMode) -> Result<ExitStatus> {
            Ok(ExitStatus::exited(0))
        }
        fn vsock(&self) -> Option<&dyn arcbox_vm_driver::Vsock> {
            Some(self)
        }
    }

    #[async_trait::async_trait]
    impl arcbox_vm_driver::Vsock for SocketpairHandle {
        async fn dial(&self, _port: u32) -> Result<arcbox_vm_driver::VsockConn> {
            let (host, internal) = UnixStream::pair()?;
            lock(&self.peer_tx).send(internal).unwrap();
            Ok(arcbox_vm_driver::VsockConn {
                fd: OwnedFd::from(host),
                mode: arcbox_vm_driver::IoMode::Blocking,
            })
        }
    }

    #[test]
    fn wait_for_fd_handoff_returns_immediately_on_peer_close() {
        let (srv, cli) = UnixStream::pair().unwrap();
        drop(cli);
        let started = Instant::now();
        wait_for_fd_handoff(&srv, Duration::from_secs(5));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "closed peer must release handoff immediately"
        );
    }

    #[test]
    fn wait_for_fd_handoff_respects_timeout_when_peer_stays_open() {
        let (srv, _cli) = UnixStream::pair().unwrap();
        let started = Instant::now();
        wait_for_fd_handoff(&srv, Duration::from_millis(50));
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(40) && elapsed < Duration::from_secs(1),
            "unexpected handoff timeout duration: {elapsed:?}"
        );
    }

    #[test]
    fn serve_keeps_transferred_fd_open_until_peer_closes_under_unp_gc_churn() {
        use std::io::Write as _;
        use std::net::Shutdown;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let id = VmId::new("hv-scm-handoff").unwrap();
        let (events_tx, _) = broadcast::channel(4);
        let (peer_tx, peer_rx) = std::sync::mpsc::channel();
        let (exit_tx, _exit_rx) = watch::channel(None);
        let handle: Arc<dyn VmHandle> = Arc::new(SocketpairHandle {
            id: id.clone(),
            events: events_tx,
            peer_tx: Mutex::new(peer_tx),
        });
        let server = Arc::new(Server {
            id,
            dir: PathBuf::new(),
            driver: HvMachineDriver::new(None, None),
            default_egress_policy: EgressPolicy::sandbox_restricted(),
            active_egress_policy: Mutex::new(EgressPolicy::sandbox_restricted()),
            runtime: rt.handle().clone(),
            claimed: AtomicBool::new(true),
            console: Mutex::new(ConsoleSpec::Off),
            vm: Mutex::new(Some(Vm {
                handle,
                booted: Booted {
                    state: VmState::Running,
                    vsock: true,
                    balloon: false,
                    console: false,
                    port_forward: false,
                },
                forward: None,
            })),
            watchers: Mutex::new(Vec::new()),
            exit_tx,
        });

        // Churn unrelated AF_UNIX sockets concurrently to trigger XNU
        // `unp_gc()` during the `SCM_RIGHTS` receive window.
        let stop_churn = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_churn);
        let churn = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                let _ = UnixStream::pair();
            }
        });

        for iter in 0..200 {
            let (srv_conn, cli_conn) = UnixStream::pair().unwrap();
            wire::send(&cli_conn, &Request::Dial(52), None).unwrap();
            let srv = Arc::clone(&server);
            let serve_thread = std::thread::spawn(move || srv.serve(srv_conn));

            let (resp, fd) = wire::recv::<Response>(&cli_conn).unwrap();
            // Closing the one-shot control connection mirrors
            // `Control::call_blocking` and signals the server to release its
            // copy of the transferred descriptor.
            drop(cli_conn);
            serve_thread.join().unwrap();

            assert!(matches!(resp, Response::Fd), "iter {iter}: {resp:?}");
            let mut rx = UnixStream::from(fd.expect("dial reply must carry fd"));
            let mut internal = peer_rx.recv().unwrap();

            rx.set_nonblocking(true).unwrap();
            let mut probe = [0u8; 1];
            match rx.read(&mut probe) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Ok(0) => {
                    panic!("iter {iter}: received socket read premature EOF (XNU unp_gc race)")
                }
                other => panic!("iter {iter}: unexpected probe read: {other:?}"),
            }

            rx.set_nonblocking(false).unwrap();
            rx.write_all(b"ping").unwrap();
            let mut got = [0u8; 4];
            internal.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"ping");
            internal.write_all(b"pong").unwrap();
            rx.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"pong");
            rx.shutdown(Shutdown::Both)
                .unwrap_or_else(|e| panic!("iter {iter}: shutdown failed (ENOTCONN?): {e}"));
        }

        stop_churn.store(true, Ordering::Relaxed);
        churn.join().unwrap();
    }
}
