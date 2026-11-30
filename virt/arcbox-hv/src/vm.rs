//! Safe wrapper around Hypervisor.framework VM lifecycle.
//!
//! Only one VM may exist per process. Creating a second VM will return
//! [`HvError::Busy`].

use std::ptr;

use tracing::debug;

use crate::error::{self, HvResult};
use crate::ffi;
use crate::memory::MemoryPermission;

/// A stage-2 (IPA) translation granule: the page size Hypervisor.framework
/// uses to map guest physical memory onto host memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpaGranule {
    /// 4 KiB, matching guests that use 4 KiB pages.
    Size4KiB,
    /// 16 KiB, the host's own page size.
    Size16KiB,
}

impl IpaGranule {
    /// Returns the `hv_ipa_granule_t` value.
    const fn raw(self) -> u32 {
        match self {
            Self::Size4KiB => ffi::HV_IPA_GRANULE_4KB,
            Self::Size16KiB => ffi::HV_IPA_GRANULE_16KB,
        }
    }

    /// Returns the granule an `hv_ipa_granule_t` value names, if any.
    const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            ffi::HV_IPA_GRANULE_4KB => Some(Self::Size4KiB),
            ffi::HV_IPA_GRANULE_16KB => Some(Self::Size16KiB),
            _ => None,
        }
    }
}

/// Handle to a Hypervisor.framework VM instance.
///
/// Dropping this struct destroys the VM and releases all associated resources
/// (memory mappings, vCPUs, GIC state, etc.).
pub struct HvVm {
    _private: (),
}

impl HvVm {
    /// Creates a new VM with default configuration (36-bit IPA, ~64 GB).
    ///
    /// Only one VM may exist per process — calling this while a VM is already
    /// alive returns [`HvError::Busy`].
    pub fn new() -> HvResult<Self> {
        // SAFETY: `hv_vm_create(NULL)` creates a VM with default config.
        // The framework enforces single-VM-per-process internally.
        error::check(unsafe { ffi::hv_vm_create(ptr::null_mut()) })?;
        debug!("hypervisor VM created (default IPA size)");
        Ok(Self { _private: () })
    }

    /// Creates a new VM with a custom IPA (Intermediate Physical Address) size.
    ///
    /// The default IPA size is 36 bits (~64 GB). For VMs needing more guest
    /// physical address space (e.g. >32 GB RAM + MMIO), use 40 bits (~1 TB).
    ///
    /// Available since macOS 13.0.
    pub fn with_ipa_size(ipa_bits: u32) -> HvResult<Self> {
        Self::with_ipa_size_and_granule(ipa_bits, None).map(|(vm, _)| vm)
    }

    /// Creates a new VM with a custom IPA size and stage-2 translation
    /// granule.
    ///
    /// `granule` of `None` keeps the framework's default. Choosing a granule
    /// needs macOS 26; older systems ignore the request. Returns the VM and
    /// the granule it was created with, or `None` for the granule when the
    /// system cannot report it.
    pub fn with_ipa_size_and_granule(
        ipa_bits: u32,
        granule: Option<IpaGranule>,
    ) -> HvResult<(Self, Option<IpaGranule>)> {
        let config = unsafe { ffi::hv_vm_config_create() };
        if config.is_null() {
            return Err(crate::error::HvError::NoResources);
        }
        // Note: config is a framework-managed object; no explicit free needed.
        error::check(unsafe { ffi::hv_vm_config_set_ipa_size(config, ipa_bits) })?;
        let effective = match ffi::ipa_granule_fns() {
            Some((set, get)) => {
                if let Some(granule) = granule {
                    // SAFETY: `config` is a live configuration object.
                    error::check(unsafe { set(config, granule.raw()) })?;
                }
                let mut raw = u32::MAX;
                // SAFETY: as above; `raw` is written on success.
                error::check(unsafe { get(config, &raw mut raw) })?;
                IpaGranule::from_raw(raw)
            }
            None => None,
        };
        error::check(unsafe { ffi::hv_vm_create(config) })?;
        debug!(ipa_bits, granule = ?effective, "hypervisor VM created");
        Ok((Self { _private: () }, effective))
    }

    /// Maps a region of host memory into the guest physical address space.
    ///
    /// Both `host_addr` and `ipa` must be page-aligned (4 KiB on ARM64).
    /// `size` must also be a multiple of the page size.
    ///
    /// # Safety
    ///
    /// `host_addr` must point to a valid allocation of at least `size` bytes
    /// that will remain live for as long as the mapping exists.
    pub unsafe fn map_memory(
        &self,
        host_addr: *mut u8,
        ipa: u64,
        size: usize,
        perm: MemoryPermission,
    ) -> HvResult<()> {
        // SAFETY: Caller guarantees `host_addr` validity and alignment.
        // The framework validates IPA range and overlap.
        error::check(unsafe { ffi::hv_vm_map(host_addr, ipa, size, perm.bits()) })
    }

    /// Unmaps a previously mapped guest physical address region.
    ///
    /// `ipa` and `size` must exactly match a prior `map_memory` call.
    pub fn unmap_memory(&self, ipa: u64, size: usize) -> HvResult<()> {
        // SAFETY: The caller ensures the IPA region was previously mapped.
        error::check(unsafe { ffi::hv_vm_unmap(ipa, size) })
    }

    /// Changes the access permissions for a previously mapped IPA region.
    pub fn protect_memory(&self, ipa: u64, size: usize, perm: MemoryPermission) -> HvResult<()> {
        // SAFETY: The caller ensures the IPA region was previously mapped.
        error::check(unsafe { ffi::hv_vm_protect(ipa, size, perm.bits()) })
    }

    /// Forces the given vCPUs to exit their run loops.
    ///
    /// Any blocked [`HvVcpu::run()`](crate::HvVcpu::run) call on one of the
    /// listed vCPUs will return `VcpuExit::Canceled`. For a vCPU that is
    /// not currently inside `hv_vcpu_run`, the next call to `hv_vcpu_run`
    /// for that vCPU returns immediately without entering the guest. Can
    /// be called from any thread and is the primary mechanism for clean
    /// shutdown.
    ///
    /// # Important — arm64 vs x86
    ///
    /// On **arm64**, Apple's `hv_vcpus_exit` requires a concrete list of
    /// vCPU IDs; passing `NULL, 0` is a no-op ("exit 0 vCPUs from an empty
    /// list"). Callers must thread through the real `HvVcpu::raw_handle()`
    /// values from every vCPU thread. The x86 convention of `NULL, 0`
    /// meaning "all vCPUs" does not apply. See ABX-367 for the regression
    /// this prevents.
    pub fn exit_vcpus(&self, vcpus: &[u64]) -> HvResult<()> {
        if vcpus.is_empty() {
            return Ok(());
        }
        // SAFETY: `vcpus` is a live slice of vCPU IDs; the framework reads
        // `vcpus.len()` u64 elements and does not retain the pointer.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "vcpu count cannot exceed u32::MAX"
        )]
        error::check(unsafe { ffi::hv_vcpus_exit(vcpus.as_ptr(), vcpus.len() as u32) })
    }
}

impl Drop for HvVm {
    fn drop(&mut self) {
        // SAFETY: Destroying the VM is always valid when one exists. We own
        // the sole VM handle so no other code can race this call.
        let ret = unsafe { ffi::hv_vm_destroy() };
        if let Err(e) = error::check(ret) {
            tracing::warn!("hv_vm_destroy failed: {e}");
        } else {
            debug!("hypervisor VM destroyed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Requires `com.apple.security.hypervisor` entitlement.
    /// Run with: `cargo test -p arcbox-hv -- --ignored`
    #[test]
    #[ignore = "requires com.apple.security.hypervisor entitlement"]
    fn create_and_destroy_vm() {
        let vm = HvVm::new().expect("hv_vm_create failed — is the entitlement set?");
        drop(vm);
    }

    #[test]
    fn ipa_granule_round_trips_through_its_raw_value() {
        for granule in [IpaGranule::Size4KiB, IpaGranule::Size16KiB] {
            assert_eq!(IpaGranule::from_raw(granule.raw()), Some(granule));
        }
        assert_eq!(IpaGranule::from_raw(2), None);
    }

    /// On macOS 26 and later the VM reports the granule it was asked for;
    /// earlier systems report none.
    #[test]
    #[ignore = "requires com.apple.security.hypervisor entitlement"]
    fn create_vm_with_4kib_granule() {
        let (vm, granule) = HvVm::with_ipa_size_and_granule(40, Some(IpaGranule::Size4KiB))
            .expect("VM create failed");
        if ffi::ipa_granule_fns().is_some() {
            assert_eq!(granule, Some(IpaGranule::Size4KiB));
        } else {
            assert_eq!(granule, None);
        }
        drop(vm);
    }

    #[test]
    #[ignore = "requires com.apple.security.hypervisor entitlement"]
    fn double_create_returns_busy() {
        let vm1 = HvVm::new().expect("first VM create failed");
        let result = HvVm::new();
        assert!(
            result.is_err(),
            "second VM create should fail with Busy or Error"
        );
        drop(vm1);
    }

    #[test]
    #[ignore = "requires com.apple.security.hypervisor entitlement"]
    fn exit_vcpus_empty_list_is_noop() {
        let vm = HvVm::new().expect("VM create failed");
        vm.exit_vcpus(&[])
            .expect("exit_vcpus with an empty list should succeed as a no-op");
    }

    /// Verifies that the `hv_vcpus_exit` FFI path is actually reached when a
    /// real vCPU handle is passed. The vCPU is not running, so the framework
    /// will arm a deferred-exit flag instead of interrupting a run loop — but
    /// the call must still succeed.
    #[test]
    #[ignore = "requires com.apple.security.hypervisor entitlement"]
    fn exit_vcpus_with_real_vcpu_succeeds() {
        let vm = HvVm::new().expect("VM create failed");
        let vcpu = crate::HvVcpu::new().expect("vCPU create failed");
        let handle = vcpu.raw_handle();

        // Calling exit_vcpus on an idle (not-running) vCPU must still return
        // Ok — the framework simply sets a flag so the next hv_vcpu_run
        // returns immediately rather than entering the guest.
        vm.exit_vcpus(&[handle])
            .expect("exit_vcpus with a valid idle vCPU should succeed");

        drop(vcpu);
        drop(vm);
    }

    #[test]
    #[ignore = "requires com.apple.security.hypervisor entitlement"]
    fn map_and_unmap_memory() {
        let vm = HvVm::new().expect("VM create failed");
        let size = 4096;
        let layout = std::alloc::Layout::from_size_align(size, 4096).unwrap();
        // SAFETY: Layout is valid and non-zero.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null());

        // SAFETY: ptr is a valid 4KB-aligned allocation.
        unsafe {
            vm.map_memory(ptr, 0x4000_0000, size, MemoryPermission::READ_WRITE)
                .expect("map failed");
        }
        vm.unmap_memory(0x4000_0000, size).expect("unmap failed");

        // SAFETY: ptr was allocated with layout.
        unsafe { std::alloc::dealloc(ptr, layout) };
    }
}
