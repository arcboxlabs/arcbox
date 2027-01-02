//! Guest physical memory permission flags and Hypervisor-accounted allocation.

use std::ffi::c_void;
use std::ptr;

use crate::error::{self, HvResult};
use crate::ffi;

/// Allocates `size` bytes of anonymous memory via `hv_vm_allocate`.
///
/// On Apple Silicon (macOS 12.1+), memory allocated through `hv_vm_allocate`
/// avoids XNU Stage-1 + Stage-2 `phys_footprint` double accounting when both
/// host workers and guest vCPUs touch the same pages.
///
/// `size` must be a non-zero multiple of the host page size. The caller owns
/// the returned mapping and must release it with [`vm_deallocate`] (or
/// `mach_vm_deallocate` after remapping).
pub fn vm_allocate(size: usize) -> HvResult<*mut u8> {
    let mut ptr: *mut c_void = ptr::null_mut();
    // SAFETY: `ptr` is a valid aligned out-pointer for `hv_vm_allocate`.
    error::check(unsafe { ffi::hv_vm_allocate(&raw mut ptr, size, ffi::HV_ALLOCATE_DEFAULT) })?;
    if ptr.is_null() {
        return Err(crate::error::HvError::NoResources);
    }
    Ok(ptr.cast())
}

/// Deallocates memory previously returned by [`vm_allocate`].
///
/// # Safety
///
/// `ptr..ptr+size` must be a live allocation from [`vm_allocate`] that is no
/// longer mapped into any VM (`hv_vm_unmap` / `hv_vm_destroy` must have run
/// first) and has no outstanding host references.
pub unsafe fn vm_deallocate(ptr: *mut u8, size: usize) -> HvResult<()> {
    // SAFETY: caller upholds ownership, unmapped state, and matching size.
    error::check(unsafe { ffi::hv_vm_deallocate(ptr.cast(), size) })
}

/// Permission flags for guest physical address (IPA) memory mappings.
///
/// These map directly to `HV_MEMORY_READ`, `HV_MEMORY_WRITE`, and
/// `HV_MEMORY_EXEC` from Hypervisor.framework.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryPermission(u64);

impl MemoryPermission {
    /// Allow guest reads.
    pub const READ: Self = Self(1 << 0);
    /// Allow guest writes.
    pub const WRITE: Self = Self(1 << 1);
    /// Allow guest instruction fetches.
    pub const EXEC: Self = Self(1 << 2);
    /// Read + Write (no execute).
    pub const READ_WRITE: Self = Self(Self::READ.0 | Self::WRITE.0);
    /// Read + Write + Execute.
    pub const ALL: Self = Self(Self::READ.0 | Self::WRITE.0 | Self::EXEC.0);

    /// Return the raw bitmask for passing to FFI.
    #[inline]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Returns `true` if `self` contains all bits in `other`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl std::ops::BitOr for MemoryPermission {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitAnd for MemoryPermission {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_write_is_union() {
        let rw = MemoryPermission::READ | MemoryPermission::WRITE;
        assert_eq!(rw, MemoryPermission::READ_WRITE);
    }

    #[test]
    fn all_contains_individual_flags() {
        assert!(MemoryPermission::ALL.contains(MemoryPermission::READ));
        assert!(MemoryPermission::ALL.contains(MemoryPermission::WRITE));
        assert!(MemoryPermission::ALL.contains(MemoryPermission::EXEC));
    }

    #[test]
    fn bits_match_framework_constants() {
        assert_eq!(MemoryPermission::READ.bits(), 1);
        assert_eq!(MemoryPermission::WRITE.bits(), 2);
        assert_eq!(MemoryPermission::EXEC.bits(), 4);
    }

    #[test]
    fn read_does_not_contain_write() {
        assert!(!MemoryPermission::READ.contains(MemoryPermission::WRITE));
    }
}
