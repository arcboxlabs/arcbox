use std::path::PathBuf;

use arcbox_hypervisor::VmConfig;

/// Shared directory configuration for `VirtioFS`.
#[derive(Debug, Clone)]
pub struct SharedDirConfig {
    /// Host path to share.
    pub host_path: PathBuf,
    /// Tag for mounting in guest.
    pub tag: String,
    /// Whether the share is read-only.
    pub read_only: bool,
    /// Opt-in VirtioFS DAX window (`shm_region`, `HvDaxMapper`, and
    /// `FUSE_MAP_ALIGNMENT`) on the HV backend. Must remain `false` for host
    /// data directories that may contain host-executed Mach-O binaries.
    pub dax: bool,
}

/// Block device configuration for `VirtIO` block devices.
#[derive(Debug, Clone)]
pub struct BlockDeviceConfig {
    /// Path to the disk image file on the host.
    pub path: PathBuf,
    /// Whether the block device is read-only.
    pub read_only: bool,
}

/// VMM-specific configuration.
#[derive(Debug, Clone)]
pub struct VmmConfig {
    /// Number of virtual CPUs.
    pub vcpu_count: u32,
    /// Memory size in bytes.
    pub memory_size: u64,
    /// Path to the kernel image.
    pub kernel_path: PathBuf,
    /// Kernel command line arguments.
    pub kernel_cmdline: String,
    /// Path to initial ramdisk (optional).
    pub initrd_path: Option<PathBuf>,
    /// Enable Rosetta 2 translation (macOS ARM only).
    pub enable_rosetta: bool,
    /// Let the guest run its own hypervisor (VZ backend only).
    ///
    /// Only the System VM, which hosts sandboxes, needs it; see
    /// [`arcbox_hypervisor::VmConfig::nested_virt`] for why a plain
    /// machine must not ask.
    pub nested_virt: bool,
    /// Enable serial console.
    pub serial_console: bool,
    /// Enable virtio-console.
    pub virtio_console: bool,
    /// Shared directories for `VirtioFS`.
    pub shared_dirs: Vec<SharedDirConfig>,
    /// Enable networking.
    pub networking: bool,
    /// Enable vsock.
    pub vsock: bool,
    /// Guest CID for vsock connections (Linux).
    pub guest_cid: Option<u32>,
    /// Enable memory balloon device.
    ///
    /// The balloon device allows dynamic memory management by inflating
    /// (reclaiming memory from guest) or deflating (returning memory).
    /// This helps achieve low idle memory usage.
    pub balloon: bool,
    /// Block devices to attach to the VM.
    pub block_devices: Vec<BlockDeviceConfig>,
    /// Optional MAC address for the bridge NAT NIC on macOS.
    pub bridge_nic_mac: Option<String>,
    /// VM backend selection (macOS only).
    ///
    /// Controls whether to use Hypervisor.framework (custom VMM with TSO
    /// support) or Virtualization.framework (managed execution). Requires
    /// macOS 15+ for HV backend. See [`VmBackend`] for details.
    pub backend: VmBackend,
    /// Path for an interactive debug-console Unix socket (HV backend only).
    ///
    /// When set, the virtio-console is wired to a bidirectional socket backend
    /// and a `console_rx_worker` injects operator input into the guest RX
    /// queue, giving a serial shell reachable via `socat - UNIX-CONNECT:<path>`
    /// — usable even when early boot hangs before networking. Debug aid; left
    /// `None` in production.
    pub debug_console_socket: Option<PathBuf>,
    /// Where the QEMU backend finds its binary and run files. Required for
    /// [`VmBackend::Qemu`], ignored by every other backend.
    pub qemu: Option<QemuHost>,
}

/// The host side of the QEMU backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuHost {
    /// The `qemu-system-aarch64` to run.
    pub binary: PathBuf,
    /// Directory each running QEMU keeps its pidfile in; a daemon that
    /// restarts after a crash stops what it finds there
    /// ([`crate::vmm::reap_orphaned_qemu`]).
    pub run_dir: PathBuf,
}

impl Default for VmmConfig {
    fn default() -> Self {
        Self {
            vcpu_count: arcbox_hypervisor::default_vm_cpu_count(),
            memory_size: arcbox_hypervisor::default_vm_memory_size(),
            kernel_path: PathBuf::new(),
            kernel_cmdline: String::new(),
            initrd_path: None,
            enable_rosetta: false,
            nested_virt: false,
            serial_console: true,
            virtio_console: true,
            shared_dirs: Vec::new(),
            networking: true,
            vsock: true,
            guest_cid: None,
            balloon: true, // Enable balloon by default for memory optimization
            block_devices: Vec::new(),
            bridge_nic_mac: None,
            backend: VmBackend::default(),
            debug_console_socket: None,
            qemu: None,
        }
    }
}

impl VmmConfig {
    /// Creates a `VmConfig` for the hypervisor from this VMM config.
    pub(super) fn to_vm_config(&self) -> VmConfig {
        let mut builder = VmConfig::builder()
            .vcpu_count(self.vcpu_count)
            .memory_size(self.memory_size)
            .kernel_path(self.kernel_path.to_string_lossy())
            .kernel_cmdline(&self.kernel_cmdline)
            .enable_rosetta(self.enable_rosetta)
            .nested_virt(self.nested_virt);

        if let Some(initrd_path) = &self.initrd_path {
            builder = builder.initrd_path(initrd_path.to_string_lossy());
        }

        builder.build()
    }
}

/// [`VmBackend::startup_timeout_factor`] for QEMU.
///
/// On an idle M4 Pro, TCG boots the kernel to `/init` in 1.5 s and dockerd
/// from exec to its API in 1.3–2 s, well inside the hardware budgets. The
/// factor leaves room for a loaded host and for the syscall- and fork-heavy
/// work TCG runs 13–55 times slower than native; measurements in
/// `docs/logs/2026-11-02-qemu-tcg-host-backend.md`.
const QEMU_STARTUP_TIMEOUT_FACTOR: u32 = 2;

/// VM backend selection for macOS.
///
/// Selects whether the VMM uses Apple's Virtualization.framework (managed
/// execution), Hypervisor.framework (a custom VMM with manual vCPU
/// execution), or QEMU's TCG software emulation, which needs no hardware
/// virtualization. They are parallel, directly-chosen backends — the choice is
/// not inferred from workload "intent" — except that an Apple silicon Mac
/// without hardware virtualization boots QEMU whatever was chosen
/// ([`Self::on_host`]). Every
/// backend can host amd64 workloads; the in-guest x86_64 translator follows
/// the backend (VZ → Apple Rosetta, HV and QEMU → FEX) and is configured
/// separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum VmBackend {
    /// Hypervisor.framework (custom VMM with manual vCPU execution).
    /// Requires macOS 15+.
    Hv = 0,
    /// Virtualization.framework (managed execution by Apple's runtime).
    /// The default: Apple-managed and stable.
    #[default]
    Vz = 1,
    /// QEMU TCG in a child process, for Apple silicon Macs without hardware
    /// virtualization. Plain computation runs near native speed; syscalls,
    /// `fork` and memory copies run 13–70 times slower.
    Qemu = 2,
}

impl VmBackend {
    /// Stable lowercase label (`"hv"` / `"vz"` / `"qemu"`), matching the
    /// serde form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hv => "hv",
            Self::Vz => "vz",
            Self::Qemu => "qemu",
        }
    }

    /// Parses a backend from its stable lowercase label.
    #[must_use]
    pub fn from_str_ascii(s: &str) -> Option<Self> {
        match s {
            "hv" => Some(Self::Hv),
            "vz" => Some(Self::Vz),
            "qemu" => Some(Self::Qemu),
            _ => None,
        }
    }

    /// Whether this backend needs the host's hardware virtualization.
    ///
    /// Off macOS every variant does: `Vmm::initialize` on Linux boots
    /// through KVM whatever this field says.
    #[must_use]
    pub const fn needs_hardware_virtualization(self) -> bool {
        #[cfg(target_os = "macos")]
        {
            match self {
                Self::Hv | Self::Vz => true,
                Self::Qemu => false,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    /// The backend a VM configured with `self` boots with on a host whose
    /// hardware virtualization is `available`.
    ///
    /// An Apple silicon Mac without it — a macOS virtual machine — emulates
    /// with QEMU instead. The fallback is the host's, not the user's:
    /// callers boot with it and never record it as the configured backend,
    /// and only an unavailable host triggers it, never a backend that
    /// failed to start. An Intel Mac, which QEMU cannot boot
    /// ([`Self::arch_unsupported`]), and a Linux host have no emulator to
    /// fall back to, so a host without hardware virtualization keeps
    /// `self` and the start is refused.
    #[must_use]
    pub const fn on_host(self, available: bool) -> Self {
        if !available && cfg!(target_os = "macos") && Self::Qemu.arch_unsupported().is_none() {
            Self::Qemu
        } else {
            self
        }
    }

    /// Why this backend cannot run on this Mac's architecture, whatever
    /// its hardware virtualization. QEMU emulates an aarch64 guest
    /// (`qemu-system-aarch64`, the only build ArcBox runs), and an Intel
    /// Mac boots x86_64 guest assets.
    #[must_use]
    pub const fn arch_unsupported(self) -> Option<&'static str> {
        match self {
            Self::Qemu if cfg!(all(target_os = "macos", not(target_arch = "aarch64"))) => Some(
                "the QEMU backend emulates an Apple silicon guest and cannot boot this Intel Mac's x86_64 guest",
            ),
            Self::Hv | Self::Vz | Self::Qemu => None,
        }
    }

    /// `Err` carrying why a host whose hardware virtualization is `host`
    /// cannot run this backend: the [`Self::arch_unsupported`] reason
    /// first, then the probe's when this backend needs what the host lacks.
    ///
    /// # Errors
    ///
    /// Returns the reason when the host cannot run this backend.
    pub const fn require_host(
        self,
        host: arcbox_hypervisor::HostVirtualization,
    ) -> Result<(), &'static str> {
        if let Some(reason) = self.arch_unsupported() {
            return Err(reason);
        }
        if self.needs_hardware_virtualization() {
            return host.require();
        }
        Ok(())
    }

    /// How many times longer than the hardware backends this one takes to
    /// boot a guest to a ready agent, which scales every startup timeout.
    #[must_use]
    pub const fn startup_timeout_factor(self) -> u32 {
        match self {
            Self::Hv | Self::Vz => 1,
            Self::Qemu => QEMU_STARTUP_TIMEOUT_FACTOR,
        }
    }

    /// Whether this backend can run a nested guest at all.
    ///
    /// A property of the backend, independent of the host: the custom HV
    /// VMM exposes no `/dev/kvm` to its guest, so nothing inside can boot
    /// a VM however capable the hardware is. Callers still have to check
    /// the hardware separately
    /// ([`arcbox_hypervisor::host_nested_virt`]) — this only rules a
    /// backend out.
    ///
    /// Only macOS backends make this distinction — `VmBackend` selects
    /// among the macOS backends, and `Vmm::initialize` on Linux
    /// (`vmm/linux.rs`) always boots through KVM regardless of this field,
    /// so it is not even that platform's backend selector. Off macOS every
    /// variant defers entirely to the hardware probe, matching what the
    /// field actually controls there: nothing.
    #[must_use]
    pub const fn supports_nested_virt(self) -> bool {
        #[cfg(target_os = "macos")]
        {
            match self {
                Self::Hv | Self::Qemu => false,
                Self::Vz => true,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }
}

impl TryFrom<u8> for VmBackend {
    type Error = u8;

    /// Decodes `backend as u8`, returning an unknown value as the error
    /// rather than reading it as some other backend.
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        const HV: u8 = VmBackend::Hv as u8;
        const VZ: u8 = VmBackend::Vz as u8;
        const QEMU: u8 = VmBackend::Qemu as u8;
        match value {
            HV => Ok(Self::Hv),
            VZ => Ok(Self::Vz),
            QEMU => Ok(Self::Qemu),
            unknown => Err(unknown),
        }
    }
}

/// VMM state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmmState {
    /// VMM created but not started.
    Created,
    /// VMM is initializing.
    Initializing,
    /// VMM is running.
    Running,
    /// VMM is paused.
    Paused,
    /// VMM is stopping.
    Stopping,
    /// VMM is stopped.
    Stopped,
    /// VMM encountered an error.
    Failed,
}
