//! Returning guest RAM to the host on the HV backend.
//!
//! Guest RAM is an anonymous private mapping in the daemon, exposed to the
//! guest through a Hypervisor.framework stage-2 mapping (`hv_vm_map`).
//! Once the guest has dirtied a page through that stage-2 mapping, no
//! `madvise` from the host side changes what the host is billed for
//! (measured 2026-09-25, macOS 26.4, `stage2_matrix` probe: `MADV_DONTNEED`
//! and `MADV_FREE_REUSABLE` both left `phys_footprint` untouched on
//! guest-written pages, even after `hv_vm_unmap`). The stage-2 pages are
//! pinned by the hypervisor; only the mapping's owner can let go of them.
//!
//! What does work is replacing the backing: unmap the range from stage-2,
//! install a fresh backing object over the same host addresses, and map it
//! into stage-2 again. Cold-booted HV VMs allocate guest RAM in independent
//! `2 MiB` `hv_vm_allocate` chunks (eliminating XNU's `2.00x` Stage-1 +
//! Stage-2 dual-`pmap` `phys_footprint` accounting), so [`Stage2Refresh`]
//! replaces whole `2 MiB` chunks via `hv_vm_allocate` +
//! `mach_vm_remap(VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE)` +
//! `mach_vm_deallocate(tmp)` (measured ~55 µs per 2 MiB chunk). Checkpoint
//! restores (`MAP_PRIVATE` `mem.bin`) use `mmap(MAP_FIXED)` instead (~40 µs
//! per 2 MiB). In both modes, the old pages are freed with the old mapping
//! (footprint *and* resident size drop at once), the range reads back as
//! zeros, and a later guest write faults a fresh page in and bills it
//! honestly. `hv_vm_unmap` and `hv_vm_map` accept any 16 KiB-aligned
//! sub-range of a live mapping when it is mapped back at the *same* host
//! address, which is all this does; the DAX window's no-overlap trouble
//! (`setup.rs`) is about mapping a *different* host range into a previously
//! mapped IPA.
//!
//! The guest promises not to touch a page while it is being released
//! (balloon §5.5.1; reporting completes the buffer only afterwards), so
//! the window in which the range has no stage-2 mapping is never
//! observed. A guest that breaks that promise takes a stage-2 fault into
//! the vCPU loop's unknown-MMIO path and reads zero — the same thing it
//! would read after a correct release.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::JoinHandle;

use arcbox_hv::{HV_RAM_CHUNK_SIZE, MemoryPermission, aligned_2m_chunks, replace_hv_chunk};
use arcbox_virtio::balloon::{PageReleaser, VirtioBalloon};
use arcbox_virtio::{GuestMemWriter, QueueConfig, VirtioDevice};

use super::hv_ram::HvGuestMem;
use crate::device::fs_worker::QueueDoorbell;
use crate::device::{IoCompletion, MAX_VIRTQUEUES, VirtioMmioState};

/// How [`Stage2Refresh`] replaces backing pages between `hv_vm_unmap` and
/// `hv_vm_map`.
#[derive(Debug, Clone, Copy)]
enum RefreshMode {
    /// Guest RAM is backed by contiguous `2 MiB` `hv_vm_allocate` chunks
    /// starting at `ram_base` through `ram_base + full_2m_end`. Only whole
    /// `2 MiB` chunks relative to `ram_base` are replaced (allocating via
    /// `hv_vm_allocate`, remapping with `VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE`,
    /// and releasing the temporary alias with `mach_vm_deallocate`),
    /// preserving `1.00x` `phys_footprint` accounting and avoiding
    /// partial-object leaks.
    HvAllocated { ram_base: usize, full_2m_end: usize },
    /// Legacy `mmap(MAP_FIXED)` replacement for `MAP_PRIVATE` file-backed
    /// checkpoint restores (`mem.bin`) and test mappings.
    MmapFixed,
}

/// Releases guest pages by refreshing their stage-2 and host mappings.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stage2Refresh {
    mode: RefreshMode,
}

impl Stage2Refresh {
    /// Selects the refresh mode matching `guest_mem`'s backing allocation.
    pub(super) fn for_guest_mem(guest_mem: &HvGuestMem) -> Self {
        match guest_mem.hv_chunk_bounds() {
            Some((ram_base, full_2m_end)) => Self {
                mode: RefreshMode::HvAllocated {
                    ram_base,
                    full_2m_end,
                },
            },
            None => Self {
                mode: RefreshMode::MmapFixed,
            },
        }
    }

    fn release_hv_chunk(
        &self,
        chunk_host: *mut u8,
        chunk_gpa: u64,
        perms: MemoryPermission,
    ) -> std::io::Result<()> {
        // SAFETY: `chunk_gpa..chunk_gpa+HV_RAM_CHUNK_SIZE` is a live,
        // 2 MiB-chunk-aligned slice of the guest RAM stage-2 mapping.
        arcbox_hv::check(unsafe { arcbox_hv::ffi::hv_vm_unmap(chunk_gpa, HV_RAM_CHUNK_SIZE) })
            .map_err(|e| std::io::Error::other(format!("hv_vm_unmap: {e}")))?;

        // `replace_hv_chunk` allocates the replacement object before calling
        // `mach_vm_remap(VM_FLAGS_OVERWRITE)`, so if allocation fails the old
        // backing remains intact and the remap below leaves no IPA hole.
        // SAFETY: `chunk_host..+HV_RAM_CHUNK_SIZE` is one whole 2 MiB chunk of
        // the live `HvRamAllocation` whose stage-2 mapping was just unmapped.
        let replace_result = unsafe { replace_hv_chunk(chunk_host, HV_RAM_CHUNK_SIZE) };

        // SAFETY: `chunk_host` holds either the fresh or intact old 2 MiB
        // backing, and `chunk_gpa..+2 MiB` was unmapped above.
        let remap = arcbox_hv::check(unsafe {
            arcbox_hv::ffi::hv_vm_map(chunk_host, chunk_gpa, HV_RAM_CHUNK_SIZE, perms.bits())
        });
        if let Err(e) = remap {
            tracing::error!(
                gpa = format_args!("{chunk_gpa:#x}"),
                len = format_args!("{HV_RAM_CHUNK_SIZE:#x}"),
                error = %e,
                "hv_vm_map failed to restore a released guest RAM chunk"
            );
            return Err(std::io::Error::other(format!("hv_vm_map: {e}")));
        }
        replace_result
    }

    fn release_mmap_fixed(
        &self,
        host: *mut u8,
        gpa: u64,
        len: usize,
        perms: MemoryPermission,
    ) -> std::io::Result<()> {
        // SAFETY: the caller guarantees `gpa..gpa+len` is a live,
        // host-page-aligned part of the guest RAM stage-2 mapping.
        arcbox_hv::check(unsafe { arcbox_hv::ffi::hv_vm_unmap(gpa, len) })
            .map_err(|e| std::io::Error::other(format!("hv_vm_unmap: {e}")))?;

        // Replace the backing. The old pages are freed with the old mapping.
        // SAFETY: `host..host+len` is inside the guest RAM mapping, which
        // outlives the VM; MAP_FIXED over our own mapping only swaps its
        // backing. Nothing reads the range while it is being replaced: the
        // guest has no stage-2 mapping for it and promised the pages are free.
        let fresh = unsafe {
            libc::mmap(
                host.cast(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        let mmap_result = if fresh == libc::MAP_FAILED {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        };

        // Restore the stage-2 mapping whether or not the refresh worked: a
        // range with no stage-2 mapping is a guest fault waiting to happen.
        // SAFETY: `host` is still a valid mapping of `len` bytes (a failed
        // MAP_FIXED leaves the old mapping in place), and `gpa..gpa+len`
        // was unmapped above.
        let remap =
            arcbox_hv::check(unsafe { arcbox_hv::ffi::hv_vm_map(host, gpa, len, perms.bits()) });
        if let Err(e) = remap {
            // The guest now has a hole in its RAM. Nothing here can mend
            // it; say so as loudly as possible and let the fault surface.
            tracing::error!(
                gpa = format_args!("{gpa:#x}"),
                len = format_args!("{len:#x}"),
                error = %e,
                "hv_vm_map failed to restore a released guest RAM range"
            );
            return Err(std::io::Error::other(format!("hv_vm_map: {e}")));
        }
        mmap_result
    }
}

impl PageReleaser for Stage2Refresh {
    fn release(&self, host: *mut u8, gpa: u64, len: usize) -> std::io::Result<()> {
        // Guest RAM is mapped with every permission (setup.rs); the
        // refreshed range must come back the same way.
        let perms = MemoryPermission::READ_WRITE | MemoryPermission::EXEC;

        match self.mode {
            RefreshMode::HvAllocated {
                ram_base,
                full_2m_end,
            } => {
                let host_addr = host as usize;
                let Some(chunks) = aligned_2m_chunks(ram_base, full_2m_end, host_addr, len) else {
                    // Sub-2 MiB or tail range: skip cleanly rather than
                    // splitting a 2 MiB `hv_vm_allocate` Mach object.
                    return Ok(());
                };
                let mut first_err = None;
                for rel_off in chunks.step_by(HV_RAM_CHUNK_SIZE) {
                    let delta = rel_off - (host_addr - ram_base);
                    // SAFETY: `rel_off..rel_off+2 MiB` is contained within
                    // `[host, host + len)` inside the live guest RAM reservation.
                    let chunk_host = unsafe { host.add(delta) };
                    let chunk_gpa = gpa + delta as u64;
                    if let Err(e) = self.release_hv_chunk(chunk_host, chunk_gpa, perms)
                        && first_err.is_none()
                    {
                        first_err = Some(e);
                    }
                }
                first_err.map_or(Ok(()), Err)
            }
            RefreshMode::MmapFixed => self.release_mmap_fixed(host, gpa, len, perms),
        }
    }
}

/// Spawns the dedicated `"hv-balloon"` background worker thread.
///
/// Offloads `Stage2Refresh` (`hv_vm_unmap` + `mmap(MAP_FIXED)` + `hv_vm_map`)
/// off vCPU MMIO exit threads while upholding VirtIO 1.2 §5.5.6.3: descriptors
/// are completed in the `used` ring only *after* `Stage2Refresh::release` has
/// finished refreshing the Stage-2 mapping on this background thread.
pub(super) fn spawn_balloon_worker(
    balloon: Arc<Mutex<VirtioBalloon>>,
    mmio_state: Arc<RwLock<VirtioMmioState>>,
    guest_mem: Arc<GuestMemWriter>,
    completion: IoCompletion,
    running: Arc<AtomicBool>,
) -> std::io::Result<(Arc<QueueDoorbell>, JoinHandle<()>)> {
    let doorbell = Arc::new(QueueDoorbell::new());
    let worker_doorbell = Arc::clone(&doorbell);
    let join = std::thread::Builder::new()
        .name("hv-balloon".to_string())
        .spawn(move || {
            balloon_worker_loop(
                &worker_doorbell,
                &balloon,
                &mmio_state,
                &guest_mem,
                &completion,
                &running,
            );
        })?;
    Ok((doorbell, join))
}

fn balloon_worker_loop(
    doorbell: &QueueDoorbell,
    balloon: &Arc<Mutex<VirtioBalloon>>,
    mmio_state: &Arc<RwLock<VirtioMmioState>>,
    guest_mem: &Arc<GuestMemWriter>,
    completion: &IoCompletion,
    running: &AtomicBool,
) {
    while let Some(mut mask) = doorbell.wait_pending(running) {
        let mut completed_any = false;
        while mask != 0 {
            let qi = mask.trailing_zeros() as usize;
            mask &= mask - 1;

            let qcfg = {
                let Ok(s) = mmio_state.read() else {
                    continue;
                };
                if qi >= MAX_VIRTQUEUES || !s.queue_ready[qi] || s.queue_num[qi] == 0 {
                    continue;
                }
                QueueConfig {
                    desc_addr: s.queue_desc[qi],
                    avail_addr: s.queue_driver[qi],
                    used_addr: s.queue_device[qi],
                    size: s.queue_num[qi],
                    ready: true,
                    gpa_base: guest_mem.gpa_base() as u64,
                }
            };

            let res = balloon
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .process_queue(qi as u16, guest_mem, &qcfg);
            match res {
                Ok(completions) if !completions.is_empty() => {
                    completed_any = true;
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("hv-balloon queue {qi} error: {e}");
                }
            }
        }
        if completed_any {
            completion.complete();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use arcbox_virtio::DeviceStatus;

    use super::*;

    struct ThreadCheckingReleaser {
        caller_id: std::thread::ThreadId,
        released: Arc<Mutex<Vec<(u64, usize)>>>,
    }

    impl PageReleaser for ThreadCheckingReleaser {
        fn release(&self, _host: *mut u8, gpa: u64, len: usize) -> std::io::Result<()> {
            assert_ne!(
                std::thread::current().id(),
                self.caller_id,
                "Stage-2 page release must run on background hv-balloon thread, not caller"
            );
            self.released.lock().unwrap().push((gpa, len));
            Ok(())
        }
    }

    #[test]
    fn balloon_worker_releases_reported_pages_off_vcpu_thread_and_joins_cleanly() {
        // SAFETY: sysconf has no preconditions.
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let len = host_page * 8;
        // SAFETY: anonymous private mapping owned for the duration of this test.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        let ptr = ptr.cast::<u8>();

        // SAFETY: exclusive test mapping.
        let ram = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        let released = Arc::new(Mutex::new(Vec::new()));
        let mut dev = VirtioBalloon::with_releaser(Box::new(ThreadCheckingReleaser {
            caller_id: std::thread::current().id(),
            released: Arc::clone(&released),
        }));
        dev.ack_features(dev.features());
        let balloon = Arc::new(Mutex::new(dev));

        // Reporting queue is index 2 when reporting is negotiated.
        let mmio = Arc::new(RwLock::new(VirtioMmioState::new(5, 0)));
        {
            let mut s = mmio.write().unwrap();
            s.status = DeviceStatus::DRIVER_OK;
            s.queue_desc[2] = 0x100;
            s.queue_driver[2] = 0x200;
            s.queue_device[2] = 0x300;
            s.queue_num[2] = 4;
            s.queue_ready[2] = true;
        }
        let target_off = host_page * 4;
        ram[0x100..0x108].copy_from_slice(&(target_off as u64).to_le_bytes());
        ram[0x108..0x10c].copy_from_slice(&(host_page as u32).to_le_bytes());
        ram[0x10c..0x10e].copy_from_slice(&2u16.to_le_bytes()); // VIRTQ_DESC_F_WRITE
        ram[0x202..0x204].copy_from_slice(&1u16.to_le_bytes()); // avail.idx = 1

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let completion = IoCompletion::new(
            Arc::clone(&mmio),
            40,
            Arc::new(move |_, level| {
                if level {
                    let _ = done_tx.send(());
                }
                Ok(())
            }),
        );
        // SAFETY: `ptr..ptr+len` remains mapped until after `join.join()` below.
        let guest_mem = Arc::new(unsafe { GuestMemWriter::new(ptr, len, 0) });
        let running = Arc::new(AtomicBool::new(true));
        let (doorbell, join) =
            spawn_balloon_worker(balloon, mmio, guest_mem, completion, Arc::clone(&running))
                .unwrap();

        doorbell.ring(2);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        running.store(false, Ordering::SeqCst);
        doorbell.shutdown();
        join.join().unwrap();

        assert_eq!(
            *released.lock().unwrap(),
            vec![(target_off as u64, host_page)]
        );
        assert_eq!(u16::from_le_bytes([ram[0x302], ram[0x303]]), 1);

        // SAFETY: matches mmap above after worker has joined.
        unsafe { libc::munmap(ptr.cast(), len) };
    }
}
