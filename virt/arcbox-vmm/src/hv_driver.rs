//! [`HvMachineDriver`]: the `arcbox-vm-driver` port over this crate's
//! Hypervisor.framework machine, in the calling process.
//!
//! Hypervisor.framework allows one VM per process, and the daemon's process
//! holds the System VM, so nothing in the daemon boots through this driver.
//! It is the engine of `arcbox-hv-driver`'s per-VM process
//! (`arcbox-hv-vmm`), which serves the same port to the daemon over a
//! socket (ADR 0011).
//!
//! - `render` — [`VmSpec`] → [`VmmConfig`](crate::VmmConfig), and a
//!   checkpoint's spec with a [`RestoreSpec`] applied; pure and tested.
//! - `handle` — the port's `VmHandle` over a running [`Vmm`]: exit and reset
//!   events from a watcher thread, shutdown, checkpoint, and the vsock,
//!   balloon, debug and port-forward capabilities.
//! - `port_forward` — `PortForward` over the NAT datapath's inbound
//!   listener manager.
//!
//! A checkpoint is the machine's own (`Vmm::hv_checkpoint`) plus the spec
//! it was built from, `vm.json`, which a restore needs to build the same
//! machine; the format is [`FORMAT`]. A restore names the disks the
//! checkpoint referenced at their new paths, cloned from the image's
//! `disk<N>.img` copies (the N-th disk of the spec). The guest console
//! stays inside the machine, so there is no `Console`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

use arcbox_fakeip::proxy_detect::ProxyEnvironment;
pub use arcbox_net::darwin::guest_nat::EgressPolicy;
use arcbox_net::dns::SharedDns;
use arcbox_vm_driver::{
    Adopt, CheckpointFormat, CheckpointImage, CheckpointKind, DriverCapabilities, Error,
    NestedVirt, RestoreSpec, Result, VmDriver, VmHandle, VmRecord, VmSpec,
};
use async_trait::async_trait;

use crate::vmm::Vmm;

mod handle;
mod port_forward;
pub mod render;

use handle::HvHandle;

/// The driver's name, as `VmDriver::name` and `VmRecord::driver` report it.
pub const NAME: &str = "hv";

/// The checkpoint format this driver writes and restores.
pub const FORMAT: &str = "arcbox-hv/1";

/// The spec a checkpoint was taken from, inside the image directory.
const SPEC_FILE: &str = "vm.json";

/// Default sandbox egress policy (`SandboxRestricted` with host/LAN blocked).
const SANDBOX_RESTRICTED: EgressPolicy = EgressPolicy::SandboxRestricted {
    allow_host: false,
    allow_host_ports: BTreeSet::new(),
    allow_local_network: false,
};

/// What every machine the driver builds shares with the host.
#[derive(Clone)]
pub(crate) struct Env {
    dns: Option<SharedDns>,
    proxy: Option<ProxyEnvironment>,
    egress_policy: EgressPolicy,
}

impl Default for Env {
    fn default() -> Self {
        Self {
            dns: None,
            proxy: None,
            egress_policy: SANDBOX_RESTRICTED,
        }
    }
}

/// Boots specs into Hypervisor.framework machines in this process.
pub struct HvMachineDriver {
    dns: Option<SharedDns>,
    proxy: Option<ProxyEnvironment>,
    egress_policy: Mutex<EgressPolicy>,
    last_egress_policy: Mutex<Option<EgressPolicy>>,
}

impl HvMachineDriver {
    /// A driver whose `UserNat` datapaths share `dns` with the host DNS
    /// service, tunnel guest egress through `proxy`, and default outbound
    /// egress to [`EgressPolicy::SandboxRestricted`].
    pub const fn new(dns: Option<SharedDns>, proxy: Option<ProxyEnvironment>) -> Self {
        Self {
            dns,
            proxy,
            egress_policy: Mutex::new(SANDBOX_RESTRICTED),
            last_egress_policy: Mutex::new(None),
        }
    }

    /// Overrides the driver's outbound [`EgressPolicy`].
    #[must_use]
    pub fn with_default_egress_policy(self, policy: EgressPolicy) -> Self {
        self.set_egress_policy(policy);
        self
    }

    /// Updates the outbound [`EgressPolicy`] applied to subsequent boots and restores.
    pub fn set_egress_policy(&self, policy: EgressPolicy) {
        *self
            .egress_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    /// Returns the currently configured outbound [`EgressPolicy`].
    #[must_use]
    pub fn egress_policy(&self) -> EgressPolicy {
        self.egress_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns the [`EgressPolicy`] applied to the most recent `Vmm` built by this driver.
    #[must_use]
    pub fn last_configured_egress_policy(&self) -> Option<EgressPolicy> {
        self.last_egress_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn snapshot_env(&self) -> Env {
        Env {
            dns: self.dns.clone(),
            proxy: self.proxy.clone(),
            egress_policy: self.egress_policy(),
        }
    }

    fn prepare_vmm(&self, spec: &VmSpec) -> Result<(Vmm, Env)> {
        let env = self.snapshot_env();
        let vmm = new_vmm(spec, &env)?;
        *self
            .last_egress_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(vmm.egress_policy().clone());
        Ok((vmm, env))
    }
}

#[async_trait]
impl VmDriver for HvMachineDriver {
    fn name(&self) -> &'static str {
        NAME
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            vsock: true,
            checkpoint: true,
            balloon: true,
            port_forward: true,
            debug: true,
            nested_virt: NestedVirt::unsupported(
                "Hypervisor.framework guests cannot run their own hypervisor",
            ),
            ..DriverCapabilities::default()
        }
    }

    async fn boot(&self, spec: VmSpec, runtime_dir: &Path) -> Result<Box<dyn VmHandle>> {
        let (mut vmm, env) = self.prepare_vmm(&spec)?;
        // Building guest memory, loading the kernel and spawning the vCPU
        // threads block; keep them off the async workers.
        let vmm = tokio::task::spawn_blocking(move || -> Result<Vmm> {
            vmm.start().map_err(|e| driver_error("boot", e))?;
            Ok(vmm)
        })
        .await
        .map_err(|e| driver_error("boot task", e))??;
        tracing::info!(vm = %spec.id, cpus = spec.cpus, memory_mib = spec.memory_mib, "HV VM running");
        let record = record(&spec, runtime_dir);
        Ok(Box::new(HvHandle::new(vmm, spec, env, record)))
    }

    async fn restore(
        &self,
        image: &CheckpointImage,
        restore: RestoreSpec,
        runtime_dir: &Path,
    ) -> Result<Box<dyn VmHandle>> {
        if image.format.as_str() != FORMAT || image.kind != CheckpointKind::Full {
            return Err(Error::ForeignCheckpoint(image.format.clone()));
        }
        let taken: VmSpec = serde_json::from_slice(&std::fs::read(image.dir.join(SPEC_FILE))?)
            .map_err(|e| driver_error(format!("{SPEC_FILE} in {}", image.dir.display()), e))?;
        let spec = render::restored_spec(taken, restore)?;
        let (mut vmm, env) = self.prepare_vmm(&spec)?;
        let dir = image.dir.clone();
        let vmm = tokio::task::spawn_blocking(move || -> Result<Vmm> {
            vmm.hv_restore(&dir)
                .map_err(|e| driver_error("restore", e))?;
            Ok(vmm)
        })
        .await
        .map_err(|e| driver_error("restore task", e))??;
        tracing::info!(vm = %spec.id, "HV VM restored");
        let record = record(&spec, runtime_dir);
        Ok(Box::new(HvHandle::new(vmm, spec, env, record)))
    }

    fn adopt(&self) -> Option<&dyn Adopt> {
        None
    }
}

/// An unstarted machine for `spec`.
fn new_vmm(spec: &VmSpec, env: &Env) -> Result<Vmm> {
    let mut vmm = Vmm::new(render::vmm_config(spec)?).map_err(|e| driver_error("create", e))?;
    vmm.set_compact_network_pool(true);
    vmm.set_egress_policy(env.egress_policy.clone());
    if let Some(dns) = &env.dns {
        vmm.set_shared_dns(dns.clone());
    }
    if let Some(proxy) = &env.proxy {
        vmm.set_proxy_env(proxy.clone());
    }
    Ok(vmm)
}

/// A machine for `spec`, started from the checkpoint in `dir`. Blocks.
fn restore_vmm(spec: &VmSpec, env: &Env, dir: &Path) -> Result<Vmm> {
    let mut vmm = new_vmm(spec, env)?;
    vmm.hv_restore(dir)
        .map_err(|e| driver_error("restore", e))?;
    Ok(vmm)
}

/// Records `spec` next to the machine's checkpoint in `dir`.
fn write_spec(dir: &Path, spec: &VmSpec) -> Result<()> {
    let json = serde_json::to_vec_pretty(spec).map_err(|e| driver_error(SPEC_FILE, e))?;
    std::fs::write(dir.join(SPEC_FILE), json)?;
    Ok(())
}

/// The image a checkpoint into `dir` wrote.
fn image(dir: &Path) -> CheckpointImage {
    CheckpointImage {
        dir: dir.to_path_buf(),
        format: CheckpointFormat::new(FORMAT),
        kind: CheckpointKind::Full,
    }
}

fn record(spec: &VmSpec, runtime_dir: &Path) -> VmRecord {
    VmRecord {
        id: spec.id.clone(),
        driver: NAME.to_owned(),
        runtime_dir: runtime_dir.to_path_buf(),
        process: None,
    }
}

/// Folds a failure inside the adapter into the port's error, keeping the
/// original as its source.
fn driver_error(
    message: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> Error {
    Error::Driver {
        driver: NAME,
        message: message.into(),
        source: Some(Box::new(source)),
    }
}

/// A spec this driver cannot run.
fn unsupported(what: &str) -> Error {
    Error::InvalidSpec(format!("{NAME}: {what}"))
}

#[cfg(test)]
mod tests {
    use arcbox_vm_driver::{BootSpec, ConsoleSpec, IsolationSpec, VmId};

    use super::*;

    #[test]
    fn hv_machine_driver_enables_compact_network_pool() {
        let kernel = tempfile::NamedTempFile::new().unwrap();
        let spec = VmSpec {
            id: VmId::new("hv-compact-pool").unwrap(),
            cpus: 2,
            memory_mib: 512,
            boot: BootSpec::Kernel {
                image: kernel.path().to_path_buf(),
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

        let vmm = new_vmm(&spec, &Env::default()).unwrap();
        assert!(vmm.compact_network_pool());
        assert_eq!(vmm.egress_policy(), &EgressPolicy::sandbox_restricted());

        let driver = HvMachineDriver::new(None, None);
        assert_eq!(driver.egress_policy(), SANDBOX_RESTRICTED);
        let (boot_def, env_def) = driver.prepare_vmm(&spec).unwrap();
        assert!(boot_def.compact_network_pool());
        assert_eq!(boot_def.egress_policy(), &SANDBOX_RESTRICTED);
        assert_eq!(env_def.egress_policy, SANDBOX_RESTRICTED);

        let custom = EgressPolicy::sandbox_restricted()
            .with_allow_host_ports([3000, 8080])
            .with_allow_local_network(true);
        driver.set_egress_policy(custom.clone());
        let (boot_ovr, env_ovr) = driver.prepare_vmm(&spec).unwrap();
        assert_eq!(
            (boot_ovr.egress_policy(), &env_ovr.egress_policy),
            (&custom, &custom)
        );

        let ckpt_dir = tempfile::tempdir().unwrap();
        write_spec(ckpt_dir.path(), &spec).unwrap();
        let restored = render::restored_spec(
            spec,
            RestoreSpec {
                id: VmId::new("hv-restored-egress").unwrap(),
                nics: Vec::new(),
                disks: Vec::new(),
                isolation: IsolationSpec::None,
            },
        )
        .unwrap();
        driver.set_egress_policy(EgressPolicy::Disabled);
        let (rst_off, rst_env) = driver.prepare_vmm(&restored).unwrap();
        assert_eq!(rst_off.egress_policy(), &EgressPolicy::Disabled);
        assert_eq!(rst_env.egress_policy, EgressPolicy::Disabled);
        assert_eq!(
            driver.last_configured_egress_policy(),
            Some(EgressPolicy::Disabled)
        );
    }
}
