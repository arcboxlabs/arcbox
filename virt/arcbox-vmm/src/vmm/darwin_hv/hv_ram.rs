//! `vm-memory` adapter for [`arcbox_hv::HvRamAllocation`].
//!
//! Cold-booted Apple Silicon HV VMs back guest RAM with independent `2 MiB`
//! `hv_vm_allocate` chunks ([`HvRamAllocation`]) wrapped in an `owned: false`
//! `vm_memory::MmapRegion`, eliminating XNU Stage-1 + Stage-2 `2.00x`
//! `phys_footprint` accounting while keeping [`super::page_release::Stage2Refresh`]
//! 100% reclaimable. Checkpoint-restored VMs (`MAP_PRIVATE` `mem.bin`) use
//! [`HvGuestMem::from_mmap`] with no `HvRamAllocation`.

use std::ops::Deref;

use arcbox_hv::HvRamAllocation;
use vm_memory::{GuestAddress, GuestMemoryMmap, GuestRegionMmap, MmapRegion};

use crate::error::{Result, VmmError};

use super::RAM_BASE_IPA;

/// Guest RAM backing owned by [`super::HvMachine`].
///
/// Field order is load-bearing: `mem` drops before `allocation`. For
/// `hv_vm_allocate`-backed VMs, `mem` wraps an `owned: false` `MmapRegion`
/// so `allocation`'s `Drop` is the sole unmapper; for checkpoint restores
/// (`MAP_PRIVATE` `mem.bin`), `allocation` is `None` and `mem` owns its own
/// `munmap`.
pub(super) struct HvGuestMem {
    mem: GuestMemoryMmap,
    allocation: Option<HvRamAllocation>,
}

impl Deref for HvGuestMem {
    type Target = GuestMemoryMmap;

    fn deref(&self) -> &Self::Target {
        &self.mem
    }
}

impl HvGuestMem {
    /// Wraps an existing `GuestMemoryMmap` (e.g. checkpoint `MAP_PRIVATE`
    /// `mem.bin` restore).
    pub(super) const fn from_mmap(mem: GuestMemoryMmap) -> Self {
        Self {
            mem,
            allocation: None,
        }
    }

    /// Allocates `ram_size` bytes of guest RAM backed by independent `2 MiB`
    /// `hv_vm_allocate` chunks mapped contiguously into one host VA range.
    pub(super) fn allocate_hv(ram_size: usize) -> Result<Self> {
        let allocation = HvRamAllocation::allocate(ram_size)
            .map_err(|e| VmmError::Memory(format!("allocating {ram_size} bytes of HV RAM: {e}")))?;

        // Wrap the externally owned reservation in `vm-memory` (`owned: false`).
        // SAFETY: `allocation.as_ptr()..+ram_size` is page-aligned, RW-mapped,
        // and outlives `mem` because `allocation` is declared after `mem`.
        let region = unsafe {
            MmapRegion::build_raw(
                allocation.as_ptr(),
                allocation.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            )
        }
        .map_err(|e| VmmError::Memory(format!("wrapping HV guest RAM in MmapRegion: {e}")))?;
        let guest_region = GuestRegionMmap::new(region, GuestAddress(RAM_BASE_IPA))
            .ok_or_else(|| VmmError::Memory("HV guest RAM region overflows GPA space".into()))?;
        let mem = GuestMemoryMmap::from_regions(vec![guest_region])
            .map_err(|e| VmmError::Memory(format!("building GuestMemoryMmap: {e}")))?;

        Ok(Self {
            mem,
            allocation: Some(allocation),
        })
    }

    /// Returns `(ram_base, full_2m_end)` when backed by `2 MiB`
    /// `hv_vm_allocate` chunks, or `None` for plain `mmap` / checkpoint restore.
    pub(super) fn hv_chunk_bounds(&self) -> Option<(usize, usize)> {
        self.allocation
            .as_ref()
            .map(|a| (a.as_ptr() as usize, a.full_2m_end()))
    }
}
