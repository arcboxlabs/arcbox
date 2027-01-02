//! Contiguous guest RAM backed by independent `2 MiB` `hv_vm_allocate` chunks.
//!
//! Plain `mmap(MAP_PRIVATE | MAP_ANON)` causes XNU dual-`pmap` `2.00x`
//! `phys_footprint` accounting when host I/O workers and guest vCPUs touch the
//! same physical page. `hv_vm_allocate` eliminates the double charge (`1.00x`),
//! but its Mach object only releases `phys_footprint` when every page of that
//! object is unmapped. [`HvRamAllocation`] reserves one contiguous VA span via
//! `mmap(PROT_NONE)` and populates it in `2 MiB` chunks via `hv_vm_allocate`,
//! `mach_vm_remap(VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE)`, and
//! `mach_vm_deallocate(tmp)` so whole chunks can later be replaced in place.

use std::ops::Range;

use crate::error::HvError;
use crate::memory::{vm_allocate, vm_deallocate};

/// Granularity of independent `hv_vm_allocate` backing chunks (`2 MiB`),
/// matching Linux ARM64 `pageblock_order = 9` (`page_reporting_order = 9`).
pub const HV_RAM_CHUNK_SIZE: usize = 2 * 1024 * 1024;

const VM_FLAGS_FIXED: libc::c_int = 0x0000_0000;
const VM_FLAGS_OVERWRITE: libc::c_int = 0x0000_4000;
const VM_PROT_RW: libc::vm_prot_t = 0x01 | 0x02;
const VM_INHERIT_DEFAULT: libc::vm_inherit_t = 1;

unsafe extern "C" {
    static mach_task_self_: libc::vm_map_t;

    fn mach_vm_remap(
        target_task: libc::vm_map_t,
        target_address: *mut libc::mach_vm_address_t,
        size: libc::mach_vm_size_t,
        mask: libc::mach_vm_offset_t,
        flags: libc::c_int,
        src_task: libc::vm_map_t,
        src_address: libc::mach_vm_address_t,
        copy: libc::boolean_t,
        cur_protection: *mut libc::vm_prot_t,
        max_protection: *mut libc::vm_prot_t,
        inheritance: libc::vm_inherit_t,
    ) -> libc::kern_return_t;

    fn mach_vm_deallocate(
        target: libc::vm_map_t,
        address: libc::mach_vm_address_t,
        size: libc::mach_vm_size_t,
    ) -> libc::kern_return_t;
}

#[inline]
fn current_mach_task() -> libc::vm_map_t {
    // SAFETY: `mach_task_self_` is initialized by libSystem before `main`.
    unsafe { mach_task_self_ }
}

/// Owned contiguous host VA reservation populated with `hv_vm_allocate` chunks.
///
/// Must drop AFTER `HvVm` (`hv_vm_destroy`) and any host workers or views.
pub struct HvRamAllocation {
    base: *mut u8,
    total_size: usize,
    full_2m_end: usize,
}

// SAFETY: `HvRamAllocation` owns a process-wide Mach VM reservation whose
// lifetime is tied to the VMM (matching `vm_memory::MmapRegion`).
unsafe impl Send for HvRamAllocation {}
// SAFETY: See Send impl above.
unsafe impl Sync for HvRamAllocation {}

impl HvRamAllocation {
    /// Allocates `size` bytes backed by independent `2 MiB` `hv_vm_allocate`
    /// chunks mapped contiguously into a single host VA reservation.
    pub fn allocate(size: usize) -> std::io::Result<Self> {
        let (full_2m_end, tail_len) = chunk_plan(size, host_page_size())?;

        // SAFETY: anonymous `PROT_NONE` reservation with validated non-zero `size`.
        let raw_base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw_base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }

        // Guard ensures any partial-init failure deallocates the entire VA span.
        let alloc = Self {
            base: raw_base.cast::<u8>(),
            total_size: size,
            full_2m_end,
        };

        for offset in (0..full_2m_end).step_by(HV_RAM_CHUNK_SIZE) {
            // SAFETY: `offset + HV_RAM_CHUNK_SIZE <= full_2m_end <= size`;
            // no VM or worker holds a reference during construction.
            unsafe { replace_hv_chunk(alloc.base.add(offset), HV_RAM_CHUNK_SIZE) }?;
        }
        if tail_len > 0 {
            // SAFETY: `full_2m_end + tail_len == size`; no active mappings yet.
            unsafe { replace_hv_chunk(alloc.base.add(full_2m_end), tail_len) }?;
        }

        Ok(alloc)
    }

    /// Base host virtual address of the contiguous reservation.
    #[inline]
    #[must_use]
    pub const fn as_ptr(&self) -> *mut u8 {
        self.base
    }
    /// Total allocation size in bytes.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.total_size
    }
    /// Returns `true` if the allocation is empty.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.total_size == 0
    }
    /// Byte offset (relative to [`Self::as_ptr`]) of the full `2 MiB` prefix end.
    #[inline]
    #[must_use]
    pub const fn full_2m_end(&self) -> usize {
        self.full_2m_end
    }
}

impl Drop for HvRamAllocation {
    fn drop(&mut self) {
        // SAFETY: `base..base+total_size` was reserved by `mmap(PROT_NONE)` and
        // populated exclusively by this allocation; callers drop `HvVm` first.
        let kr = unsafe {
            mach_vm_deallocate(
                current_mach_task(),
                self.base as libc::mach_vm_address_t,
                self.total_size as libc::mach_vm_size_t,
            )
        };
        if kr != libc::KERN_SUCCESS {
            tracing::warn!(
                base = ?self.base,
                size = self.total_size,
                kern_return = kr,
                "mach_vm_deallocate failed on HV guest RAM teardown"
            );
        }
    }
}

/// Installs a fresh `hv_vm_allocate` object of `len` bytes at `dst_va`.
///
/// Allocates via `hv_vm_allocate`, remaps onto `dst_va` with
/// `VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE`, and drops the temporary VA alias via
/// `mach_vm_deallocate`. If allocation or remap fails, `dst_va` retains its
/// prior backing; on success, any previous Mach object mapped solely at
/// `dst_va` releases its `phys_footprint` immediately.
///
/// # Safety
///
/// `dst_va..dst_va+len` must lie inside a live [`HvRamAllocation`], match the
/// exact bounds of one chunk (never partially splitting an `hv_vm_allocate`
/// object), and have no active stage-2 mapping or concurrent readers/writers.
pub unsafe fn replace_hv_chunk(dst_va: *mut u8, len: usize) -> std::io::Result<()> {
    let tmp = vm_allocate(len)
        .map_err(|e: HvError| std::io::Error::other(format!("hv_vm_allocate({len:#x}): {e}")))?;

    let mut target = dst_va as libc::mach_vm_address_t;
    let mut cur_prot: libc::vm_prot_t = 0;
    let mut max_prot: libc::vm_prot_t = 0;
    let task = current_mach_task();
    // SAFETY: `tmp..tmp+len` is a fresh `hv_vm_allocate` object and
    // `target..target+len` is an owned unmapped chunk slot; `copy = 0` shares
    // the fresh Mach object so dropping `tmp` leaves `target` as sole owner.
    let kr = unsafe {
        mach_vm_remap(
            task,
            &raw mut target,
            len as libc::mach_vm_size_t,
            0,
            VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE,
            task,
            tmp as libc::mach_vm_address_t,
            0,
            &raw mut cur_prot,
            &raw mut max_prot,
            VM_INHERIT_DEFAULT,
        )
    };

    if kr != libc::KERN_SUCCESS {
        // SAFETY: remap failed, so `tmp` is the sole mapping of the new object.
        if let Err(e) = unsafe { vm_deallocate(tmp, len) } {
            tracing::warn!(tmp = ?tmp, len, error = %e, "hv_vm_deallocate cleanup failed");
        }
        return Err(std::io::Error::other(format!(
            "mach_vm_remap({dst_va:p}, {len:#x}) failed with kern_return={kr}"
        )));
    }

    // Release only the temporary VA alias via `mach_vm_deallocate` (NOT
    // `hv_vm_deallocate`, which tears down the remapped object and causes
    // subsequent `hv_vm_map` calls on `dst_va` to fail with `HV_ERROR`).
    // SAFETY: `tmp..tmp+len` is the temporary VA alias returned by `vm_allocate`.
    let dealloc_kr = unsafe {
        mach_vm_deallocate(
            task,
            tmp as libc::mach_vm_address_t,
            len as libc::mach_vm_size_t,
        )
    };
    if dealloc_kr != libc::KERN_SUCCESS {
        tracing::warn!(
            tmp = ?tmp,
            len,
            kern_return = dealloc_kr,
            "mach_vm_deallocate of temporary hv_vm_allocate alias failed"
        );
    }

    if (cur_prot & VM_PROT_RW) != VM_PROT_RW {
        return Err(std::io::Error::other(format!(
            "mach_vm_remap returned insufficient protection {cur_prot:#x} (expected RW)"
        )));
    }
    Ok(())
}

/// Computes `(full_2m_end, tail_len)` for `ram_size`, validating host-page alignment.
pub fn chunk_plan(ram_size: usize, host_page: usize) -> std::io::Result<(usize, usize)> {
    if host_page == 0 || !host_page.is_power_of_two() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid host page size: {host_page}"),
        ));
    }
    if ram_size == 0 || !ram_size.is_multiple_of(host_page) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("guest RAM size {ram_size:#x} must be a non-zero multiple of {host_page:#x}"),
        ));
    }
    let full_2m_end = ram_size - (ram_size % HV_RAM_CHUNK_SIZE);
    Ok((full_2m_end, ram_size - full_2m_end))
}

/// Aligns `[host, host + len)` inward to whole `2 MiB` chunk offsets relative
/// to `ram_base`, clamped to `full_2m_end`.
///
/// Chunk boundaries live at `ram_base + k * 2 MiB` (not raw `2 MiB`-aligned
/// host VAs, because `mmap(PROT_NONE)` is only 16 KiB host-page aligned).
#[must_use]
pub fn aligned_2m_chunks(
    ram_base: usize,
    full_2m_end: usize,
    host: usize,
    len: usize,
) -> Option<Range<usize>> {
    let rel_start = host.checked_sub(ram_base)?;
    let rel_end = rel_start.checked_add(len)?.min(full_2m_end);
    let start = rel_start.checked_next_multiple_of(HV_RAM_CHUNK_SIZE)?;
    let end = rel_end - (rel_end % HV_RAM_CHUNK_SIZE);
    (start < end).then_some(start..end)
}

fn host_page_size() -> usize {
    // SAFETY: `_SC_PAGESIZE` is a valid sysconf key.
    let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(raw)
        .ok()
        .filter(|&p| p > 0)
        .unwrap_or(16384)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;
    const TWO_MIB: usize = HV_RAM_CHUNK_SIZE;
    const HOST_16K: usize = 16 * 1024;

    #[test]
    fn chunk_plan_handles_exact_and_odd_mib_sizes() {
        assert_eq!(chunk_plan(4096 * MIB, HOST_16K).unwrap(), (4096 * MIB, 0));
        assert_eq!(chunk_plan(1025 * MIB, HOST_16K).unwrap(), (1024 * MIB, MIB));
        assert_eq!(chunk_plan(MIB, HOST_16K).unwrap(), (0, MIB));
        assert!(chunk_plan(0, HOST_16K).is_err());
        assert!(chunk_plan(MIB + 4096, HOST_16K).is_err());
    }

    #[test]
    fn aligned_2m_chunks_aligns_relative_to_unaligned_ram_base() {
        // Real mmap(PROT_NONE) bases on Apple Silicon are 16 KiB aligned, not 2 MiB.
        let base = 0x1_059e_8000usize;
        let end = 1024 * MIB;
        assert_eq!(
            aligned_2m_chunks(base, end, base + 2 * TWO_MIB, TWO_MIB),
            Some(2 * TWO_MIB..3 * TWO_MIB)
        );
        assert_eq!(
            aligned_2m_chunks(base, end, base + TWO_MIB, 2 * TWO_MIB),
            Some(TWO_MIB..3 * TWO_MIB)
        );
        assert_eq!(
            aligned_2m_chunks(base, end, base + MIB, 3 * MIB),
            Some(TWO_MIB..2 * TWO_MIB)
        );
        assert_eq!(
            aligned_2m_chunks(base, end, base + TWO_MIB, 64 * 1024),
            None
        );
        assert_eq!(aligned_2m_chunks(base, end, base + end, MIB), None);
        assert_eq!(
            aligned_2m_chunks(base, end, base + end - TWO_MIB, TWO_MIB + MIB),
            Some(end - TWO_MIB..end)
        );
        assert_eq!(aligned_2m_chunks(base, end, base - HOST_16K, TWO_MIB), None);
        assert_eq!(
            aligned_2m_chunks(base, end, usize::MAX - 0x1000, TWO_MIB),
            None
        );
    }
}
