//! VirtioFS DAX (Direct Access) mapper implementation.
//!
//! Maps host file pages into the guest's DAX window IPA region using
//! Hypervisor.framework's `hv_vm_map` / `hv_vm_unmap` global APIs.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Computes DAX window base IPA — placed immediately after guest RAM.
/// Must be above RAM so `devm_memremap_pages` can register it as ZONE_DEVICE.
pub fn dax_window_base(ram_base: u64, ram_size: u64) -> u64 {
    // Page-align to 2MB boundary (huge page) for optimal TLB usage.
    let after_ram = ram_base + ram_size;
    (after_ram + 0x1F_FFFF) & !0x1F_FFFF
}

/// DAX window size per VirtioFS share (128 MB each).
pub const DAX_WINDOW_PER_SHARE: u64 = 128 * 1024 * 1024;

/// Total DAX window size for a given number of DAX-enabled VirtioFS shares.
/// Returns `0` when no share has DAX enabled.
#[must_use]
pub const fn dax_window_total(num_shares: usize) -> u64 {
    num_shares as u64 * DAX_WINDOW_PER_SHARE
}

/// Bytes probed at file offset 0 to detect thin Mach-O and Universal Fat headers
/// (`fat_header` = 8 bytes + first `fat_arch` entry = 20 bytes).
const MACHO_HEADER_PROBE_LEN: usize = 28;

const MH_MAGIC_BE: u32 = 0xFEED_FACE;
const MH_MAGIC_LE: u32 = 0xCEFA_EDFE;
const MH_MAGIC_64_BE: u32 = 0xFEED_FACF;
const MH_MAGIC_64_LE: u32 = 0xCFFA_EDFE;
const FAT_MAGIC_BE: u32 = 0xCAFE_BABE;
const FAT_MAGIC_LE: u32 = 0xBEBA_FECA;
const FAT_MAGIC_64_BE: u32 = 0xCAFE_BABF;
const FAT_MAGIC_64_LE: u32 = 0xBFBA_FECA;

/// Minimum Java `.class` major version (Java 1.0.2 = 45).
///
/// A `0xCAFEBABE` file with big-endian `header[4..8]` in `1..45` cannot be a
/// Java class file (`minor_version` is `0` for normal releases, giving
/// `header[4..8] == major_version >= 45`, or `0xFFFF` for preview classes,
/// giving `>= 0xFFFF_0000`).
const JAVA_CLASS_MIN_MAJOR: u32 = 45;

/// Upper bound on `nfat_arch` for structural validation of high-arch Fat32 headers.
const MAX_FAT_ARCH_STRUCTURAL: u32 = 1024;

/// Returns `true` when `cputype` matches a Mach-O `CPU_TYPE_*` value from
/// `<mach/machine.h>`.
///
/// Every known Mach-O `CPU_TYPE_*` has `0x00` in bytes 1 and 2 of its big-endian
/// wire representation (`header[9] == 0 && header[10] == 0`), which is
/// mathematically disjoint from Java `.class` files (where `header[8..10]` is
/// `constant_pool_count >= 1` and `header[10]` is `cp_info[0].tag >= 1` whenever
/// the constant pool is non-empty, or `header[9] == 0x01` when it is empty).
const fn is_known_macho_cputype(cputype: u32) -> bool {
    let arch_abi = cputype & 0xFF00_0000;
    let base_cpu = cputype & 0x00FF_FFFF;
    matches!(arch_abi, 0x0000_0000 | 0x0100_0000 | 0x0200_0000)
        && matches!(base_cpu, 1 | 6 | 7 | 8 | 10 | 11 | 12 | 13 | 14 | 15 | 18)
}

/// Returns `true` if the leading file bytes match a thin Mach-O, Fat64, or
/// Universal Fat32 Mach-O binary while avoiding false positives on Java `.class`
/// files (which share the `0xCAFEBABE` magic).
///
/// Used as a defense-in-depth guard before `mmap`/`hv_vm_map`: on Apple Silicon
/// macOS with SPTM, mapping a host-executed Mach-O physical page
/// (`XNU_USER_EXEC`) into a guest Stage-2 page table triggers an immediate host
/// kernel panic (`VIOLATION_ILLEGAL_MAPPING_TYPE`).
#[must_use]
pub(crate) fn is_macho_header(header: &[u8]) -> bool {
    if header.len() < 4 {
        return false;
    }
    let magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    match magic {
        MH_MAGIC_BE | MH_MAGIC_LE | MH_MAGIC_64_BE | MH_MAGIC_64_LE | FAT_MAGIC_LE
        | FAT_MAGIC_64_BE | FAT_MAGIC_64_LE => true,
        FAT_MAGIC_BE => {
            if header.len() < 8 {
                return false;
            }
            let nfat_arch = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
            if nfat_arch == 0 {
                return false;
            }
            if nfat_arch < JAVA_CLASS_MIN_MAJOR {
                return true;
            }
            if nfat_arch > MAX_FAT_ARCH_STRUCTURAL || header.len() < MACHO_HEADER_PROBE_LEN {
                return false;
            }
            let cputype = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
            let offset = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
            let size = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
            let align = u32::from_be_bytes([header[24], header[25], header[26], header[27]]);
            let min_offset = 8u64 + 20u64 * u64::from(nfat_arch);
            is_known_macho_cputype(cputype)
                && u64::from(offset) >= min_offset
                && size >= 28
                && align <= 30
        }
        _ => false,
    }
}

/// Inspects file offset `0` of `host_fd` via `pread(2)` (without modifying the
/// descriptor's seek position) and reports whether it carries a Mach-O / Fat
/// Mach-O header. Fails closed on I/O errors.
fn fd_is_macho(host_fd: i32) -> Result<bool, i32> {
    let mut buf = [0u8; MACHO_HEADER_PROBE_LEN];
    let mut filled = 0usize;
    while filled < buf.len() {
        // SAFETY: `buf` is a live stack array; `filled < buf.len()`, so
        // `buf.as_mut_ptr().add(filled)` is valid for `buf.len() - filled` bytes.
        // `pread` does not alter `host_fd`'s current file offset.
        let n = unsafe {
            libc::pread(
                host_fd,
                buf.as_mut_ptr().add(filled).cast(),
                buf.len() - filled,
                #[allow(clippy::cast_possible_wrap)]
                {
                    filled as libc::off_t
                },
            )
        };
        if n < 0 {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if errno == libc::EINTR {
                continue;
            }
            return Err(errno);
        }
        if n == 0 {
            break;
        }
        #[allow(clippy::cast_sign_loss)]
        {
            filled += n as usize;
        }
    }
    Ok(is_macho_header(&buf[..filled]))
}

/// Selects the `mmap(2)` sharing flags for a DAX mapping.
///
/// Writable shares use `MAP_SHARED` so guest writes propagate to the host
/// file. Read-only shares use `MAP_PRIVATE` (COW) — `hv_vm_map` still
/// requires a writable host VA on Apple Silicon, and COW ensures that any
/// speculative writes never reach the underlying file.
/// `MAP_ANON` is not set here; the fd-backed path is always used for DAX.
fn mmap_flags_for(writable: bool) -> i32 {
    if writable {
        libc::MAP_SHARED
    } else {
        libc::MAP_PRIVATE
    }
}

/// A single active DAX mapping.
struct DaxMapping {
    host_ptr: *mut u8,
    guest_ipa: u64,
    length: usize,
}

// SAFETY: host_ptr is from mmap, valid for mapping lifetime.
unsafe impl Send for DaxMapping {}

/// Observability counters for DAX activity.
///
/// Updated from the hot path (setup_mapping / remove_mapping) with
/// atomic-relaxed writes — suitable for assertions in integration
/// tests and for lightweight telemetry.
#[derive(Debug, Default, Clone, Copy)]
pub struct DaxStats {
    /// Total successful `setup_mapping` calls since mapper creation.
    pub setup_count: u64,
    /// Sum of `length` across all successful `setup_mapping` calls (bytes).
    pub setup_bytes: u64,
    /// Total successful `remove_mapping` calls since mapper creation.
    pub remove_count: u64,
}

/// DAX mapper backed by Hypervisor.framework global hv_vm_map/unmap.
pub struct HvDaxMapper {
    mappings: Mutex<BTreeMap<u64, DaxMapping>>,
    /// Base IPA of the DAX window (computed from RAM layout).
    base_ipa: u64,
    /// Total DAX window size — mappings must stay within [0, window_size).
    window_size: u64,
    /// Host page size in bytes, queried once at construction.
    ///
    /// Used as the alignment mask for `setup_mapping`. Matches the
    /// `sysconf(_SC_PAGESIZE)` call in `arcbox-fs/src/dispatcher.rs` —
    /// both sides must agree on granularity or alignment checks diverge.
    page_size: u64,
    /// Set to `true` by `drain_all` so `Drop` skips the FFI calls.
    drained: AtomicBool,
    /// Successful setup count (observability).
    setup_count: AtomicU64,
    /// Successful setup bytes (observability).
    setup_bytes: AtomicU64,
    /// Successful remove count (observability).
    remove_count: AtomicU64,
}

impl HvDaxMapper {
    pub fn new(base_ipa: u64, window_size: u64) -> Self {
        // Query the host page size so alignment checks stay in sync with the
        // dispatcher (arcbox-fs/src/dispatcher.rs uses the same sysconf call).
        let page_size = {
            // SAFETY: `_SC_PAGESIZE` is a valid sysconf key; negative return
            // means unsupported, which we treat as the safe 4 KiB fallback.
            let r = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if r > 0 { r as u64 } else { 4096 }
        };
        Self {
            mappings: Mutex::new(BTreeMap::new()),
            base_ipa,
            window_size,
            page_size,
            drained: AtomicBool::new(false),
            setup_count: AtomicU64::new(0),
            setup_bytes: AtomicU64::new(0),
            remove_count: AtomicU64::new(0),
        }
    }

    /// Returns a snapshot of the observability counters. Cheap — reads
    /// three atomic-relaxed loads, allocates nothing.
    pub fn stats(&self) -> DaxStats {
        DaxStats {
            setup_count: self.setup_count.load(Ordering::Relaxed),
            setup_bytes: self.setup_bytes.load(Ordering::Relaxed),
            remove_count: self.remove_count.load(Ordering::Relaxed),
        }
    }

    /// Drains all active DAX mappings, calling `hv_vm_unmap` + `munmap` on
    /// each entry, then clears the internal map.
    ///
    /// Must be called **before** `hv_vm_destroy` so every `hv_vm_unmap` runs
    /// against a live VM. After `drain_all`, `Drop` becomes a no-op —
    /// idempotent and safe to call twice.
    pub fn drain_all(&self) {
        let mut mappings = self
            .mappings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for mapping in mappings.values() {
            // SAFETY: `mapping.guest_ipa` and `mapping.length` come from a
            // prior successful `hv_vm_map` call, and `hv_vm_destroy` has not
            // yet been called at this point (drain_all is invoked before that).
            let ret = unsafe { arcbox_hv::ffi::hv_vm_unmap(mapping.guest_ipa, mapping.length) };
            if ret != 0 {
                tracing::warn!(
                    "DAX drain_all: hv_vm_unmap ipa={:#x} len={} failed: ret={ret}",
                    mapping.guest_ipa,
                    mapping.length,
                );
            }
            // SAFETY: `mapping.host_ptr` is the address returned by the
            // original `mmap` call for this entry; `mapping.length` is the
            // same length passed to that `mmap`. The mapping is still live —
            // nothing else has called `munmap` on this range.
            let munmap_ret = unsafe { libc::munmap(mapping.host_ptr.cast(), mapping.length) };
            if munmap_ret != 0 {
                let errno = std::io::Error::last_os_error();
                tracing::warn!(
                    "DAX drain_all: munmap failed for ipa={:#x} len={}: {errno}",
                    mapping.guest_ipa,
                    mapping.length,
                );
            }
        }
        mappings.clear();

        // Mark drained only after the cleanup loop and `mappings.clear()`
        // both complete. Setting it earlier is unsafe: if a panic unwinds
        // through the loop, `Drop` would see `drained=true` and skip the
        // still-live entries in the map, leaking their host VA ranges.
        // Individual `hv_vm_unmap` / `munmap` failures inside the loop are
        // logged but not retried — `drained=true` after the loop means
        // "cleanup was attempted for every entry," not "every entry was
        // successfully freed." Release-stored; the matching `Acquire` load
        // in `Drop` establishes happens-before with the cleanup above.
        self.drained.store(true, Ordering::Release);
    }
}

impl arcbox_fs::DaxMapper for HvDaxMapper {
    fn setup_mapping(
        &self,
        host_fd: i32,
        file_offset: u64,
        window_offset: u64,
        length: u64,
        writable: bool,
    ) -> Result<(), i32> {
        let page_mask = self.page_size - 1;
        if (file_offset | window_offset | length) & page_mask != 0 {
            return Err(libc::EINVAL);
        }
        if length == 0 {
            return Err(libc::EINVAL);
        }

        // Bounds check: mapping must fit within the DAX window.
        let end = window_offset.checked_add(length).ok_or(libc::EINVAL)?;
        if end > self.window_size {
            tracing::warn!(
                "DAX setup_mapping out of bounds: offset={:#x} len={:#x} window_size={:#x}",
                window_offset,
                length,
                self.window_size,
            );
            return Err(libc::EINVAL);
        }

        // Defense-in-depth SPTM guard: inspect offset 0 of `host_fd` (never the
        // requested `file_offset`) and refuse Mach-O / Universal Fat binaries
        // before calling `mmap` or `hv_vm_map`. On Apple Silicon macOS with
        // SPTM, faulting a host-executed `XNU_USER_EXEC` page into a Stage-2
        // page table triggers an immediate host kernel panic.
        match fd_is_macho(host_fd) {
            Ok(true) => {
                tracing::warn!(
                    host_fd,
                    file_offset,
                    window_offset,
                    length,
                    "DAX setup_mapping refused Mach-O binary (SPTM XNU_USER_EXEC guard)"
                );
                return Err(libc::EOPNOTSUPP);
            }
            Ok(false) => {}
            Err(errno) => {
                tracing::warn!(
                    host_fd,
                    errno,
                    file_offset,
                    window_offset,
                    length,
                    "DAX setup_mapping header probe failed; refusing mapping"
                );
                return Err(errno);
            }
        }

        // Hold the lock across overlap check, mmap, hv_vm_map, and insertion
        // to prevent TOCTOU races between concurrent setup_mapping calls.
        // mmap and hv_vm_map are sub-microsecond, so holding the mutex is fine.
        let mut mappings = self
            .mappings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Overlap check: no existing mapping may intersect [window_offset, end).
        for (&existing_offset, existing) in &*mappings {
            let existing_end = existing_offset + existing.length as u64;
            if window_offset < existing_end && end > existing_offset {
                tracing::warn!(
                    "DAX setup_mapping overlap: new [{:#x}..{:#x}) vs existing [{:#x}..{:#x})",
                    window_offset,
                    end,
                    existing_offset,
                    existing_end,
                );
                return Err(libc::EEXIST);
            }
        }

        // Apple Silicon's `hv_vm_map` requires the host virtual address
        // backing to be writable even when the stage-2 mapping is installed
        // read-only. We always open the host mmap with PROT_READ|PROT_WRITE
        // so the kernel accepts the mapping, and then use `MAP_PRIVATE` to
        // ensure writes from the guest (if any) stay local as
        // copy-on-write and never hit the host file. The flags we pass to
        // `hv_vm_map` still reflect the requested guest permissions.
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let mmap_flags = mmap_flags_for(writable);

        // SAFETY: `host_fd` is a valid open fd passed in by the FUSE dispatcher.
        // `length` is non-zero and page-aligned (checked above). `MAP_PRIVATE` +
        // `PROT_WRITE` is valid on an `O_RDONLY` fd (COW semantics). The return
        // value is validated against `MAP_FAILED` immediately below.
        let host_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length as usize,
                prot,
                mmap_flags,
                host_fd,
                #[allow(clippy::cast_possible_wrap)]
                {
                    file_offset as libc::off_t
                },
            )
        };
        if host_ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }

        let guest_ipa = self.base_ipa + window_offset;
        // The FUSE SETUPMAPPING protocol only carries READ / WRITE flags,
        // not EXECUTE. But the guest kernel routinely exec's binaries
        // directly out of DAX (that is the whole point of the fast path),
        // so every readable DAX mapping must be installed as stage-2
        // executable too — otherwise the first instruction fetch through
        // the mapping faults with a stage-2 InstructionAbort and the guest
        // process dies before it can run. This matches how qemu-virtiofsd
        // grants `PROT_EXEC` alongside `PROT_READ` on the guest VA.
        let perm = if writable {
            arcbox_hv::MemoryPermission::READ
                | arcbox_hv::MemoryPermission::WRITE
                | arcbox_hv::MemoryPermission::EXEC
        } else {
            arcbox_hv::MemoryPermission::READ | arcbox_hv::MemoryPermission::EXEC
        };

        // Map the host file region into the guest IPA. The DAX window is
        // reserved but not pre-mapped, so `hv_vm_map` installs a fresh
        // stage-2 mapping. If a previous SETUPMAPPING occupied this slot
        // without a matching REMOVEMAPPING, the call will fail — that is a
        // guest-side bug we surface as EEXIST.
        let ret = unsafe {
            arcbox_hv::ffi::hv_vm_map(host_ptr.cast(), guest_ipa, length as usize, perm.bits())
        };
        if ret != 0 {
            tracing::warn!(
                "DAX hv_vm_map failed: ret={:#x} host_ptr={host_ptr:p} ipa={guest_ipa:#x} len={length:#x} perm={:#x}",
                ret as u32,
                perm.bits(),
            );
            // SAFETY: `host_ptr` was just returned by the `mmap` call above
            // and has not yet been registered anywhere, so this is the only
            // reference to it.
            unsafe { libc::munmap(host_ptr, length as usize) };
            // EIO is the correct errno for a framework-level failure here.
            // EFAULT would imply the *caller* passed a bad pointer, which is
            // misleading — the address was valid from our mmap; the framework
            // rejected the mapping for its own reasons (e.g. HV_NO_RESOURCES).
            return Err(libc::EIO);
        }

        mappings.insert(
            window_offset,
            DaxMapping {
                host_ptr: host_ptr.cast(),
                guest_ipa,
                length: length as usize,
            },
        );

        self.setup_count.fetch_add(1, Ordering::Relaxed);
        self.setup_bytes.fetch_add(length, Ordering::Relaxed);

        tracing::debug!(
            "DAX setup: window_offset={:#x} len={:#x} ipa={:#x}",
            window_offset,
            length,
            guest_ipa,
        );
        Ok(())
    }

    fn remove_mapping(&self, window_offset: u64, length: u64) -> Result<(), i32> {
        let mut mappings = self
            .mappings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mapping) = mappings.remove(&window_offset) else {
            return Err(libc::ENOENT);
        };

        // Validate that the requested length matches the stored mapping.
        // Partial unmaps are not supported — return EINVAL and restore.
        if length as usize != mapping.length {
            tracing::warn!(
                "DAX remove_mapping length mismatch: requested={:#x} stored={:#x}",
                length,
                mapping.length,
            );
            mappings.insert(window_offset, mapping);
            return Err(libc::EINVAL);
        }

        // Unmap from guest IPA. If this fails the VM is in a bad state, so
        // return an error rather than silently proceeding to munmap — a
        // dangling stage-2 mapping is worse than a leaked host VA.
        // SAFETY: `mapping.guest_ipa` and `mapping.length` come from a prior
        // successful `hv_vm_map`; the VM is alive during normal operation.
        let ret = unsafe { arcbox_hv::ffi::hv_vm_unmap(mapping.guest_ipa, mapping.length) };
        if ret != 0 {
            tracing::warn!(
                "DAX hv_vm_unmap failed: ret={ret} ipa={:#x} len={}; aborting remove",
                mapping.guest_ipa,
                mapping.length,
            );
            // Restore the entry so the guest can retry.
            mappings.insert(window_offset, mapping);
            return Err(libc::EIO);
        }

        // SAFETY: `mapping.host_ptr` was returned by a prior `mmap` for this
        // entry and is still live — `hv_vm_unmap` just removed the stage-2
        // reference. `mapping.length` matches the original mmap length.
        let munmap_ret = unsafe { libc::munmap(mapping.host_ptr.cast(), mapping.length) };
        if munmap_ret != 0 {
            // munmap failure after a successful hv_vm_unmap is an accounting
            // concern only — the stage-2 mapping is already gone. Log and
            // continue rather than returning an error to the guest.
            let errno = std::io::Error::last_os_error();
            tracing::warn!(
                "DAX munmap failed for ipa={:#x} len={}: {errno}",
                mapping.guest_ipa,
                mapping.length,
            );
        }

        self.remove_count.fetch_add(1, Ordering::Relaxed);

        tracing::debug!(
            "DAX remove: window_offset={:#x} len={:#x}",
            window_offset,
            length,
        );
        Ok(())
    }
}

impl Drop for HvDaxMapper {
    fn drop(&mut self) {
        // `drain_all` was called by stop_darwin_hv before hv_vm_destroy,
        // so all mappings are already gone. Skip FFI to avoid calling
        // hv_vm_unmap against a destroyed VM (UB per Apple's doc).
        if self.drained.load(Ordering::Acquire) {
            return;
        }

        // Panic path: the VM was not stopped cleanly. Attempt cleanup but
        // acknowledge the UB risk — hv_vm_destroy may have already run.
        tracing::warn!(
            "HvDaxMapper dropped without drain_all — attempting emergency \
             cleanup; hv_vm_unmap may be called on a destroyed VM (UB risk)"
        );
        let mappings = self
            .mappings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for mapping in mappings.values() {
            // SAFETY: We attempt cleanup on the panic path knowing that
            // `hv_vm_destroy` may have already run. The UB risk is
            // acknowledged above; this is best-effort to avoid leaked mmaps.
            unsafe {
                arcbox_hv::ffi::hv_vm_unmap(mapping.guest_ipa, mapping.length);
                libc::munmap(mapping.host_ptr.cast(), mapping.length);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_start_zero() {
        let m = HvDaxMapper::new(0x8000_0000, 128 * 1024 * 1024);
        let s = m.stats();
        assert_eq!(s.setup_count, 0);
        assert_eq!(s.setup_bytes, 0);
        assert_eq!(s.remove_count, 0);
    }

    #[test]
    fn stats_reflect_fetch_add() {
        let m = HvDaxMapper::new(0x8000_0000, 128 * 1024 * 1024);
        // Simulate what the hot path does on a successful setup.
        m.setup_count.fetch_add(3, Ordering::Relaxed);
        m.setup_bytes.fetch_add(4096 * 3, Ordering::Relaxed);
        m.remove_count.fetch_add(1, Ordering::Relaxed);
        let s = m.stats();
        assert_eq!(s.setup_count, 3);
        assert_eq!(s.setup_bytes, 4096 * 3);
        assert_eq!(s.remove_count, 1);
    }

    /// Verifies that `mmap_flags_for` selects the correct sharing semantics.
    /// MAP_SHARED for writable (writes must reach the host file),
    /// MAP_PRIVATE for read-only (COW keeps writes from touching the file).
    #[test]
    fn mmap_flags_writable_vs_readonly() {
        assert_eq!(
            mmap_flags_for(true),
            libc::MAP_SHARED,
            "writable mapping must use MAP_SHARED"
        );
        assert_eq!(
            mmap_flags_for(false),
            libc::MAP_PRIVATE,
            "read-only mapping must use MAP_PRIVATE (COW)"
        );
    }

    #[test]
    fn dax_window_total_is_zero_without_dax_shares() {
        assert_eq!(dax_window_total(0), 0);
        assert_eq!(dax_window_total(1), DAX_WINDOW_PER_SHARE);
        assert_eq!(dax_window_total(3), 3 * DAX_WINDOW_PER_SHARE);
    }

    fn make_fat32_header(
        nfat_arch: u32,
        cputype: u32,
        offset: u32,
        size: u32,
        align: u32,
    ) -> [u8; 28] {
        let mut buf = [0u8; 28];
        buf[0..4].copy_from_slice(&FAT_MAGIC_BE.to_be_bytes());
        buf[4..8].copy_from_slice(&nfat_arch.to_be_bytes());
        buf[8..12].copy_from_slice(&cputype.to_be_bytes());
        buf[12..16].copy_from_slice(&0u32.to_be_bytes());
        buf[16..20].copy_from_slice(&offset.to_be_bytes());
        buf[20..24].copy_from_slice(&size.to_be_bytes());
        buf[24..28].copy_from_slice(&align.to_be_bytes());
        buf
    }

    fn make_java_class_header(minor: u16, major: u16, cp_count: u16, first_tag: u8) -> [u8; 28] {
        let mut buf = [0u8; 28];
        buf[0..4].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        buf[4..6].copy_from_slice(&minor.to_be_bytes());
        buf[6..8].copy_from_slice(&major.to_be_bytes());
        buf[8..10].copy_from_slice(&cp_count.to_be_bytes());
        buf[10] = first_tag;
        buf[11..28].fill(0x41);
        buf
    }

    #[test]
    fn macho_header_detects_all_thin_and_fat_variants() {
        // Thin 32-bit and 64-bit Mach-O (both endiannesses).
        for magic in [MH_MAGIC_BE, MH_MAGIC_LE, MH_MAGIC_64_BE, MH_MAGIC_64_LE] {
            let bytes = magic.to_be_bytes();
            assert!(
                is_macho_header(&bytes),
                "thin Mach-O magic {magic:#010x} must be detected"
            );
        }

        // Fat64 (BE/LE) and byte-swapped Fat32.
        for magic in [FAT_MAGIC_64_BE, FAT_MAGIC_64_LE, FAT_MAGIC_LE] {
            let bytes = magic.to_be_bytes();
            assert!(
                is_macho_header(&bytes),
                "fat magic {magic:#010x} must be detected"
            );
        }

        // Standard Universal Fat32 binaries (1..44 architectures).
        for nfat_arch in [1u32, 2, 4, 44] {
            let hdr = make_fat32_header(nfat_arch, 0x0100_000C, 0x4000, 0x10000, 14);
            assert!(
                is_macho_header(&hdr),
                "Fat32 with nfat_arch={nfat_arch} must be detected"
            );
        }

        // Contrived high-arch Fat32 (>= 45 architectures) caught by structural check.
        let fat45 = make_fat32_header(45, 0x0100_000C, 0x4000, 0x10000, 14);
        assert!(is_macho_header(&fat45));
        let fat64_x86 = make_fat32_header(64, 0x0100_0007, 0x4000, 0x10000, 12);
        assert!(is_macho_header(&fat64_x86));
    }

    #[test]
    fn macho_header_allows_java_class_elf_scripts_and_short_files() {
        // Java 1.0..25 normal releases, preview classes, and empty constant pool.
        for (minor, major, cp_count, tag) in [
            (3, 45, 16, 10),      // Java 1.0.2
            (0, 45, 24, 1),       // Java 1.1
            (0, 52, 42, 7),       // Java 8
            (0, 61, 128, 10),     // Java 17
            (0, 65, 256, 1),      // Java 21 (cp_count = 0x0100, tag = 1 != 0)
            (0, 69, 50, 7),       // Java 25
            (0xFFFF, 65, 16, 10), // Java 21 preview
            (0, 52, 1, 0),        // Empty constant pool (cp_count = 1 -> buf[9] = 1)
        ] {
            let hdr = make_java_class_header(minor, major, cp_count, tag);
            assert!(
                !is_macho_header(&hdr),
                "Java .class (minor={minor}, major={major}) must not false-positive"
            );
        }

        // Invalid nfat_arch == 0 or truncated Fat32 header.
        assert!(!is_macho_header(&[0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 0]));
        assert!(!is_macho_header(&[0xCA, 0xFE, 0xBA, 0xBE]));

        // Linux ELF binaries, shell scripts, plain data, and short (< 4B) files.
        assert!(!is_macho_header(b"\x7fELF\x02\x01\x01\x00"));
        assert!(!is_macho_header(b"#!/bin/sh\necho hi\n"));
        assert!(!is_macho_header(b"plain text file"));
        assert!(!is_macho_header(b""));
        assert!(!is_macho_header(b"\xCF\xFA\xED"));
    }

    #[test]
    fn setup_mapping_rejects_macho_even_at_nonzero_file_offset_without_mapping() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::fd::AsRawFd;

        use arcbox_fs::DaxMapper;

        let dir = tempfile::tempdir().unwrap();
        let page_size = {
            // SAFETY: `_SC_PAGESIZE` is a valid sysconf key.
            let r = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if r > 0 { r as u64 } else { 4096 }
        };

        // Synthetic non-executed file whose offset 0 has arm64 little-endian Mach-O
        // magic and whose second page is all zeros. Requesting a mapping at
        // `file_offset = page_size` must still inspect offset 0 and reject with
        // EOPNOTSUPP before reaching `mmap` / `hv_vm_map`.
        let macho_path = dir.path().join("synthetic-macho.bin");
        let mut macho_data = vec![0u8; (page_size * 2) as usize];
        macho_data[0..4].copy_from_slice(&MH_MAGIC_64_LE.to_be_bytes());
        std::fs::write(&macho_path, &macho_data).unwrap();

        let mut file = std::fs::File::open(&macho_path).unwrap();
        file.seek(SeekFrom::Start(123)).unwrap();

        let mapper = HvDaxMapper::new(0x8000_0000, DAX_WINDOW_PER_SHARE);
        let err = mapper
            .setup_mapping(file.as_raw_fd(), page_size, 0, page_size, false)
            .expect_err("Mach-O at offset 0 must be rejected even when mapping page 1");
        assert_eq!(err, libc::EOPNOTSUPP);
        assert_eq!(mapper.stats().setup_count, 0);
        // `pread` must leave the file descriptor's seek offset untouched.
        assert_eq!(file.stream_position().unwrap(), 123);

        // Same check for a Universal Fat32 header (both read-only and writable).
        let fat_path = dir.path().join("synthetic-fat.bin");
        let mut fat_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&fat_path)
            .unwrap();
        let mut fat_data = vec![0u8; (page_size * 2) as usize];
        fat_data[0..28].copy_from_slice(&make_fat32_header(2, 0x0100_000C, 0x4000, 0x4000, 14));
        fat_file.write_all(&fat_data).unwrap();
        let err_rw = mapper
            .setup_mapping(fat_file.as_raw_fd(), page_size, 0, page_size, true)
            .expect_err("Fat Mach-O must be rejected on writable mapping too");
        assert_eq!(err_rw, libc::EOPNOTSUPP);
        assert_eq!(mapper.stats().setup_count, 0);

        // Closed/invalid fd fails closed (EBADF), never reaching mmap/hv_vm_map.
        let err_bad_fd = mapper
            .setup_mapping(-1, 0, 0, page_size, false)
            .expect_err("invalid fd must fail closed");
        assert_eq!(err_bad_fd, libc::EBADF);
        assert_eq!(mapper.stats().setup_count, 0);
    }
}
