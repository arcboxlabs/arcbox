//! In-memory host `VmDriver` and `GuestAgentFactory` test doubles recording
//! live [`HostNetwork`] and [`HvDriver`] egress policies at VM boot and restore.

#![allow(
    dead_code,
    reason = "shared test harness consumed by sibling egress lifecycle tests"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcbox_computer_runtime::agent::{
    ClockSync, DirWatch, ExecInput, FileReader, FileWriter, GuestAgent, GuestAgentFactory,
    GuestFiles, OutputChunk, PortWait, ProbeGate, Readiness, ReadyGate, StartCommand,
};
use arcbox_computer_runtime::boot_proto::NetReconfigCommand;
use arcbox_computer_runtime::file_proto::FileStatDto;
use arcbox_host_net::{EgressPolicy as HostNetEgressPolicy, HostNetwork};
use arcbox_hv_driver::{EgressPolicy as HvEgressPolicy, HvDriver};
use arcbox_vm_driver::net::NetworkIdentity;
use arcbox_vm_driver::{
    Adopt, AfterCheckpoint, Checkpoint, CheckpointFormat, CheckpointImage, CheckpointOptions,
    DriverCapabilities, Error, ExitStatus, IsolationSpec, MacAddr, NicAttachment, NicSpec, Prepare,
    PreparedVm, RestoreSpec, ShutdownMode, VmDriver, VmEvent, VmHandle, VmId, VmRecord, VmSpec,
    VmState,
};
use async_trait::async_trait;
use tokio::sync::{broadcast, mpsc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ObservedLaunch {
    pub id: String,
    pub is_restore: bool,
    pub net_policy: HostNetEgressPolicy,
    pub hv_policy: Option<HvEgressPolicy>,
    pub vz_datapath_active: bool,
    pub nics: Vec<NicSpec>,
}

const SAVED_NICS_FILE: &str = "nics.txt";

#[derive(Debug, Clone, PartialEq, Eq)]
struct SavedNic {
    id: String,
    mac: MacAddr,
    attachment_kind: String,
}

fn attachment_kind(attachment: &NicAttachment) -> &'static str {
    match attachment {
        NicAttachment::FileHandle { .. } => "file_handle",
        NicAttachment::UserNat => "user_nat",
        NicAttachment::HostNat => "host_nat",
        NicAttachment::Tap { .. } => "tap",
        _ => "other",
    }
}

fn write_saved_nics(dir: &Path, nics: &[NicSpec]) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let text = nics.iter().fold(String::new(), |mut acc, n| {
        let _ = writeln!(
            acc,
            "{}\t{}\t{}",
            n.id,
            n.mac,
            attachment_kind(&n.attachment)
        );
        acc
    });
    std::fs::write(dir.join(SAVED_NICS_FILE), text)
}

fn read_saved_nics(dir: &Path) -> std::io::Result<Vec<SavedNic>> {
    std::fs::read_to_string(dir.join(SAVED_NICS_FILE))?
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let parts: Vec<&str> = line.split('\t').collect();
            let [id, mac, attachment_kind] = parts.as_slice() else {
                return Err(std::io::Error::other(format!("malformed nic line: {line}")));
            };
            let mac = mac
                .parse::<MacAddr>()
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            Ok(SavedNic {
                id: (*id).to_owned(),
                mac,
                attachment_kind: (*attachment_kind).to_owned(),
            })
        })
        .collect()
}

/// Validates restored NICs with the same contract the real host drivers enforce:
/// - `vz` mirrors `arcbox_vz_driver::checkpoint::Manifest::restore_spec`:
///   same NIC count and exact MAC equality per NIC.
/// - `hv` mirrors `arcbox_vmm::hv_driver::render::restored_spec`:
///   same attachment kind in bus order.
fn validate_restore_nics(
    driver_name: &str,
    image: &CheckpointImage,
    nics: &[NicSpec],
) -> arcbox_vm_driver::Result<()> {
    let saved = read_saved_nics(&image.dir)?;
    if saved.len() != nics.len() {
        return Err(Error::InvalidSpec(format!(
            "{driver_name}: the checkpoint has {} NICs, the restore names {}",
            saved.len(),
            nics.len()
        )));
    }
    for (old, new) in saved.iter().zip(nics) {
        if driver_name == "vz" && old.mac != new.mac {
            return Err(Error::InvalidSpec(format!(
                "{driver_name}: NIC `{}` must keep the MAC {} it was checkpointed with, not {}",
                old.id, old.mac, new.mac
            )));
        }
        if driver_name == "hv" && old.attachment_kind != attachment_kind(&new.attachment) {
            return Err(Error::InvalidSpec(format!(
                "{driver_name}: a restore's NICs must have the checkpoint's attachments in its order"
            )));
        }
    }
    Ok(())
}

pub(super) struct MockHostDriver {
    pub name: &'static str,
    pub has_prepare: bool,
    pub network: Arc<HostNetwork>,
    pub hv_driver: Option<Arc<HvDriver>>,
    pub launches: Arc<Mutex<Vec<ObservedLaunch>>>,
}

impl MockHostDriver {
    fn snapshot_launch(&self, id: &VmId, is_restore: bool, nics: Vec<NicSpec>) {
        self.launches.lock().unwrap().push(ObservedLaunch {
            id: id.as_str().to_owned(),
            is_restore,
            net_policy: self.network.vm_egress_policy(id),
            hv_policy: self.hv_driver.as_ref().map(|hv| hv.vm_egress_policy(id)),
            vz_datapath_active: self.network.datapath_control(id).is_some(),
            nics,
        });
    }
}

#[async_trait]
impl VmDriver for MockHostDriver {
    fn name(&self) -> &'static str {
        self.name
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            vsock: true,
            checkpoint: true,
            prepare: self.has_prepare,
            port_forward: self.has_prepare,
            balloon: true,
            debug: true,
            ..DriverCapabilities::default()
        }
    }

    async fn boot(
        &self,
        spec: VmSpec,
        runtime_dir: &Path,
    ) -> arcbox_vm_driver::Result<Box<dyn VmHandle>> {
        self.snapshot_launch(&spec.id, false, spec.nics.clone());
        Ok(Box::new(MockVmHandle::new(
            spec.id,
            self.name,
            runtime_dir,
            spec.nics,
        )))
    }

    async fn restore(
        &self,
        image: &CheckpointImage,
        spec: RestoreSpec,
        runtime_dir: &Path,
    ) -> arcbox_vm_driver::Result<Box<dyn VmHandle>> {
        validate_restore_nics(self.name, image, &spec.nics)?;
        self.snapshot_launch(&spec.id, true, spec.nics.clone());
        Ok(Box::new(MockVmHandle::new(
            spec.id,
            self.name,
            runtime_dir,
            spec.nics,
        )))
    }

    fn adopt(&self) -> Option<&dyn Adopt> {
        None
    }

    fn prepare(&self) -> Option<&dyn Prepare> {
        self.has_prepare.then_some(self)
    }
}

#[async_trait]
impl Prepare for MockHostDriver {
    async fn prepare(
        &self,
        id: &VmId,
        _isolation: &IsolationSpec,
        runtime_dir: &Path,
    ) -> arcbox_vm_driver::Result<Box<dyn PreparedVm>> {
        Ok(Box::new(MockPreparedVm {
            id: id.clone(),
            driver_name: self.name,
            runtime_dir: runtime_dir.to_path_buf(),
            network: Arc::clone(&self.network),
            hv_driver: self.hv_driver.clone(),
            launches: Arc::clone(&self.launches),
        }))
    }
}

struct MockPreparedVm {
    id: VmId,
    driver_name: &'static str,
    runtime_dir: PathBuf,
    network: Arc<HostNetwork>,
    hv_driver: Option<Arc<HvDriver>>,
    launches: Arc<Mutex<Vec<ObservedLaunch>>>,
}

impl MockPreparedVm {
    fn record_launch(&self, id: &VmId, is_restore: bool, nics: Vec<NicSpec>) {
        self.launches.lock().unwrap().push(ObservedLaunch {
            id: id.as_str().to_owned(),
            is_restore,
            net_policy: self.network.vm_egress_policy(id),
            hv_policy: self.hv_driver.as_ref().map(|hv| hv.vm_egress_policy(id)),
            vz_datapath_active: self.network.datapath_control(id).is_some(),
            nics,
        });
    }
}

#[async_trait]
impl PreparedVm for MockPreparedVm {
    fn id(&self) -> &VmId {
        &self.id
    }

    fn record(&self) -> VmRecord {
        VmRecord {
            id: self.id.clone(),
            driver: self.driver_name.to_owned(),
            runtime_dir: self.runtime_dir.clone(),
            process: None,
        }
    }

    fn alive(&self) -> bool {
        true
    }

    async fn boot(&self, spec: VmSpec) -> arcbox_vm_driver::Result<Box<dyn VmHandle>> {
        self.record_launch(&spec.id, false, spec.nics.clone());
        Ok(Box::new(MockVmHandle::new(
            spec.id,
            self.driver_name,
            &self.runtime_dir,
            spec.nics,
        )))
    }

    async fn restore(
        &self,
        image: &CheckpointImage,
        spec: RestoreSpec,
    ) -> arcbox_vm_driver::Result<Box<dyn VmHandle>> {
        validate_restore_nics(self.driver_name, image, &spec.nics)?;
        self.record_launch(&spec.id, true, spec.nics.clone());
        Ok(Box::new(MockVmHandle::new(
            spec.id,
            self.driver_name,
            &self.runtime_dir,
            spec.nics,
        )))
    }

    async fn discard(&self) -> arcbox_vm_driver::Result<ExitStatus> {
        Ok(ExitStatus::signaled(libc::SIGKILL))
    }
}

struct MockVmHandle {
    id: VmId,
    driver_name: &'static str,
    runtime_dir: PathBuf,
    nics: Vec<NicSpec>,
    state: Mutex<VmState>,
    events: broadcast::Sender<VmEvent>,
}

impl MockVmHandle {
    fn new(id: VmId, driver_name: &'static str, runtime_dir: &Path, nics: Vec<NicSpec>) -> Self {
        let (events, _) = broadcast::channel(4);
        Self {
            id,
            driver_name,
            runtime_dir: runtime_dir.to_path_buf(),
            nics,
            state: Mutex::new(VmState::Running),
            events,
        }
    }
}

#[async_trait]
impl VmHandle for MockVmHandle {
    fn id(&self) -> &VmId {
        &self.id
    }

    fn record(&self) -> VmRecord {
        VmRecord {
            id: self.id.clone(),
            driver: self.driver_name.to_owned(),
            runtime_dir: self.runtime_dir.clone(),
            process: None,
        }
    }

    fn state(&self) -> VmState {
        *self.state.lock().unwrap()
    }

    fn events(&self) -> broadcast::Receiver<VmEvent> {
        self.events.subscribe()
    }

    async fn shutdown(&self, _mode: ShutdownMode) -> arcbox_vm_driver::Result<ExitStatus> {
        let status = ExitStatus::exited(0);
        *self.state.lock().unwrap() = VmState::Exited(status);
        let _ = self.events.send(VmEvent::Exited(status));
        Ok(status)
    }

    fn checkpoint(&self) -> Option<&dyn Checkpoint> {
        Some(self)
    }
}

#[async_trait]
impl Checkpoint for MockVmHandle {
    async fn checkpoint(
        &self,
        dst: &Path,
        opts: CheckpointOptions,
    ) -> arcbox_vm_driver::Result<CheckpointImage> {
        std::fs::create_dir_all(dst)?;
        std::fs::write(dst.join("vmstate"), b"mock-vmstate")?;
        std::fs::write(dst.join("mem"), b"mock-mem")?;
        write_saved_nics(dst, &self.nics)?;
        *self.state.lock().unwrap() = match opts.after {
            AfterCheckpoint::Resume => VmState::Running,
            AfterCheckpoint::HoldQuiesced => VmState::Quiesced,
        };
        Ok(CheckpointImage {
            dir: dst.to_path_buf(),
            format: CheckpointFormat::new(format!("{}/v1", self.driver_name)),
            kind: opts.kind,
        })
    }
}

#[derive(Default)]
pub(super) struct MockAgentFactory {
    entropy_reseeds: Arc<AtomicUsize>,
}

impl MockAgentFactory {
    pub(super) fn entropy_reseeds(&self) -> usize {
        self.entropy_reseeds.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl GuestAgentFactory for MockAgentFactory {
    fn readiness(&self) -> Readiness {
        Readiness::Probe
    }

    async fn arm_readiness(
        &self,
        _prepared: &dyn PreparedVm,
    ) -> arcbox_computer_runtime::Result<Box<dyn ReadyGate>> {
        Ok(Box::new(ProbeGate))
    }

    fn connect(
        &self,
        _handle: Arc<dyn VmHandle>,
        _net: Option<&NetworkIdentity>,
    ) -> arcbox_computer_runtime::Result<Arc<dyn GuestAgent>> {
        Ok(Arc::new(MockAgent {
            entropy_reseeds: Arc::clone(&self.entropy_reseeds),
        }))
    }
}

struct MockAgent {
    entropy_reseeds: Arc<AtomicUsize>,
}

#[async_trait]
impl GuestAgent for MockAgent {
    async fn run(
        &self,
        _start: StartCommand,
    ) -> arcbox_computer_runtime::Result<mpsc::Receiver<arcbox_computer_runtime::Result<OutputChunk>>>
    {
        let (_tx, rx) = mpsc::channel(1);
        Ok(rx)
    }

    async fn exec(
        &self,
        _start: StartCommand,
    ) -> arcbox_computer_runtime::Result<(
        ExecInput,
        mpsc::Receiver<arcbox_computer_runtime::Result<OutputChunk>>,
    )> {
        let (in_tx, _in_rx) = mpsc::channel(1);
        let (_out_tx, out_rx) = mpsc::channel(1);
        Ok((in_tx, out_rx))
    }

    async fn sync_clock(&self) -> arcbox_computer_runtime::Result<ClockSync> {
        Ok(ClockSync::Synced)
    }

    async fn sync_clock_with_entropy(&self) -> arcbox_computer_runtime::Result<ClockSync> {
        self.entropy_reseeds.fetch_add(1, Ordering::SeqCst);
        Ok(ClockSync::Synced)
    }

    async fn reconfigure_network(
        &self,
        _cmd: &NetReconfigCommand,
    ) -> arcbox_computer_runtime::Result<()> {
        Ok(())
    }

    async fn wait_for_port(
        &self,
        _port: u16,
        _timeout: Duration,
    ) -> arcbox_computer_runtime::Result<PortWait> {
        Ok(PortWait::Listening)
    }

    fn files(&self) -> &dyn GuestFiles {
        self
    }
}

#[async_trait]
impl GuestFiles for MockAgent {
    async fn open_read(&self, _path: &str) -> arcbox_computer_runtime::Result<FileReader> {
        Err(arcbox_computer_runtime::ComputerError::Other(
            "unused".into(),
        ))
    }

    async fn open_write(
        &self,
        _path: &str,
        _mode: u32,
    ) -> arcbox_computer_runtime::Result<FileWriter> {
        Err(arcbox_computer_runtime::ComputerError::Other(
            "unused".into(),
        ))
    }

    async fn stat(&self, _path: &str) -> arcbox_computer_runtime::Result<FileStatDto> {
        Err(arcbox_computer_runtime::ComputerError::Other(
            "unused".into(),
        ))
    }

    async fn list(&self, _path: &str) -> arcbox_computer_runtime::Result<Vec<FileStatDto>> {
        Ok(Vec::new())
    }

    async fn make_dir(&self, _path: &str, _mode: u32) -> arcbox_computer_runtime::Result<()> {
        Ok(())
    }

    async fn remove(&self, _path: &str, _recursive: bool) -> arcbox_computer_runtime::Result<()> {
        Ok(())
    }

    async fn rename(&self, _from: &str, _to: &str) -> arcbox_computer_runtime::Result<()> {
        Ok(())
    }

    async fn watch(
        &self,
        _path: &str,
        _recursive: bool,
    ) -> arcbox_computer_runtime::Result<DirWatch> {
        Err(arcbox_computer_runtime::ComputerError::Other(
            "unused".into(),
        ))
    }
}
