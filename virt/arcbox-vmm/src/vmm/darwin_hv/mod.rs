//! macOS custom VMM using Hypervisor.framework (manual execution).
//!
//! This is the **alternative** to the VZ framework managed-execution path in
//! `darwin.rs`. It uses `arcbox-hv` directly, giving us full control over
//! VirtIO device emulation — critically, the ability to negotiate TSO with
//! the guest and handle VirtIO-net headers in userspace.
//!
//! The design mirrors `linux.rs` (KVM manual execution):
//! - Guest RAM is allocated on the host and mapped into guest IPA.
//! - VirtIO devices are registered with `DeviceManager` and exposed via
//!   MMIO transport. The guest discovers them through the FDT.
//! - vCPU threads call `HvVcpu::run()` in a loop, dispatching MMIO traps
//!   to the device manager.
//! - GICv3 is provided by Hypervisor.framework's hardware emulation
//!   (macOS 15+); device interrupts are injected via `Gic::set_spi()`.

use std::sync::{Arc, Mutex};

use vm_memory::GuestMemoryMmap;

#[cfg(test)]
use crate::boot::arm64;
#[cfg(test)]
use crate::device::DeviceTreeEntry;
#[cfg(test)]
use crate::error::Result;
use crate::error::VmmError;

use super::*;

#[cfg(feature = "gic")]
mod checkpoint;
mod console;
#[cfg(test)]
mod guest_ram;
mod hvc_blk;
mod inline_sink;
mod lifecycle;
mod machine;
mod network;
mod page_release;
pub(super) mod pl011;
pub(super) mod pl031;
mod psci;
mod setup;
mod vcpu_loop;
mod vsock;

pub(super) use hvc_blk::HvcBlkTable;
pub use machine::HvMachine;
pub(super) use pl011::Pl011;
#[cfg(test)]
use pl011::{PL011_BASE, PL011_DR, PL011_FR, PL011_SIZE};
pub(super) use pl031::Pl031;
pub use psci::CpuPower;
pub use vsock::PendingVsockConnect;

/// Shared registry of vCPU thread handles.
///
/// `pause` parks every vCPU thread and `resume` iterates this list to
/// unpark them. Device interrupts never park a vCPU thread: with the
/// in-kernel GIC an idle vCPU sleeps inside `hv_vcpu_run` and `set_spi`
/// wakes it there.
pub(super) type VcpuThreadHandles = Arc<Mutex<Vec<std::thread::Thread>>>;

/// Shared registry of Hypervisor.framework vCPU IDs (opaque `hv_vcpu_t`
/// handles).
///
/// Used by `stop_darwin_hv` / `pause_darwin_hv` to target `hv_vcpus_exit`
/// correctly. On arm64, `hv_vcpus_exit(NULL, 0)` is a **no-op** — the
/// framework expects a concrete list of vCPU IDs. See ABX-367.
pub(super) type HvVcpuIds = Arc<Mutex<Vec<u64>>>;

/// Page size on ARM64.
#[cfg(test)]
const PAGE_SIZE: usize = 4096;

/// Base address for VirtIO MMIO device region.
/// Starts at 0x0C00_0000 to avoid the GIC redistributor region
/// (GICR ends at 0x080A_0000 + 32 MB = 0x0A0A_0000) and PL011 UART (0x0B00_0000).
const VIRTIO_MMIO_BASE: u64 = 0x0C00_0000;

/// Size of each VirtIO MMIO device region.
#[cfg(test)]
const VIRTIO_MMIO_SIZE: u64 = 0x200;

/// Maximum number of VirtIO MMIO devices.
const VIRTIO_MMIO_MAX_DEVICES: u64 = 32;

/// The PL031 alarm SPI must stay past a fully populated VirtIO device
/// table: the allocator hands out INTIDs 32.. (FDT SPI 0..), one per
/// device, so any SPI below the device cap can alias a live device line.
const _: () = assert!(
    pl031::PL031_FDT_SPI as u64 >= VIRTIO_MMIO_MAX_DEVICES,
    "PL031 alarm SPI aliases the VirtIO IRQ range"
);

/// First SPI interrupt number for VirtIO devices (GIC SPI numbering).
#[cfg(test)]
const VIRTIO_IRQ_BASE: u32 = 48;

/// Guest RAM is mapped starting at IPA 0.
/// Guest RAM is mapped at 1 GiB to leave the lower address space for
/// GIC (0x0800_0000), PL011 (0x0B00_0000) and VirtIO MMIO (0x0C00_0000).
const RAM_BASE_IPA: u64 = 0x4000_0000;

/// GIC distributor base address.
const GIC_DIST_ADDR: u64 = 0x0800_0000;
/// GIC distributor region size (64 KB from hv_gic_get_distributor_size).
const GIC_DIST_SIZE: u64 = 0x1_0000;
/// GIC redistributor base address.
const GIC_REDIST_ADDR: u64 = 0x080A_0000;
/// GIC redistributor region size (32 MB, enough for max vCPUs).
const GIC_REDIST_SIZE: u64 = 0x200_0000;

/// Type alias for the guest memory backing used by [`HvMachine`]
/// (HV backend). Now backed by `vm-memory`'s mmap abstraction.
pub(super) type HvGuestMem = GuestMemoryMmap;

#[cfg(test)]
use guest_ram::GuestRam;

/// Device slot tracking for MMIO address and IRQ assignment.
/// Superseded by DeviceManager::register_virtio_device(); retained for tests.
#[cfg(test)]
struct DeviceSlot {
    /// MMIO base address in guest IPA.
    mmio_base: u64,
    /// MMIO region size.
    mmio_size: u64,
    /// Assigned SPI interrupt number.
    irq: u32,
    /// Device name for diagnostics.
    name: String,
}

#[cfg(test)]
fn build_device_tree_entries(slots: &[DeviceSlot]) -> Vec<DeviceTreeEntry> {
    slots
        .iter()
        .map(|s| DeviceTreeEntry {
            compatible: "virtio,mmio".to_string(),
            reg_base: s.mmio_base,
            reg_size: s.mmio_size,
            irq: s.irq,
        })
        .collect()
}

#[cfg(test)]
fn allocate_device_slot(index: u64, name: impl Into<String>) -> Result<DeviceSlot> {
    if index >= VIRTIO_MMIO_MAX_DEVICES {
        return Err(VmmError::Device("too many VirtIO MMIO devices".to_string()));
    }
    Ok(DeviceSlot {
        mmio_base: VIRTIO_MMIO_BASE + index * VIRTIO_MMIO_SIZE,
        mmio_size: VIRTIO_MMIO_SIZE,
        irq: VIRTIO_IRQ_BASE + index as u32,
        name: name.into(),
    })
}

/// Convert a `vm_fdt::Error` into our `VmmError`.
fn fdt_err(e: vm_fdt::Error) -> VmmError {
    VmmError::Memory(format!("FDT error: {e}"))
}

#[cfg(test)]
fn choose_fdt_addr_hv(memory_size: u64, fdt_size: usize) -> Result<u64> {
    let fdt_size = fdt_size as u64;
    let gib: u64 = 1024 * 1024 * 1024;
    let preferred = if memory_size >= gib {
        arm64::FDT_LOAD_ADDR
    } else {
        0x0800_0000
    };

    if fdt_size > memory_size {
        return Err(VmmError::Memory("FDT exceeds guest memory".into()));
    }
    if preferred + fdt_size > memory_size {
        return Err(VmmError::Memory("FDT does not fit at load address".into()));
    }

    Ok(preferred)
}

#[cfg(test)]
mod tests {
    use std::os::unix::io::RawFd;

    use super::*;
    use std::os::fd::FromRawFd;

    #[test]
    fn test_allocate_device_slot() {
        let slot = allocate_device_slot(0, "test").unwrap();
        assert_eq!(slot.mmio_base, VIRTIO_MMIO_BASE);
        assert_eq!(slot.mmio_size, VIRTIO_MMIO_SIZE);
        assert_eq!(slot.irq, VIRTIO_IRQ_BASE);
        assert_eq!(slot.name, "test");
    }

    #[test]
    fn test_allocate_device_slot_second() {
        let slot = allocate_device_slot(1, "net").unwrap();
        assert_eq!(slot.mmio_base, VIRTIO_MMIO_BASE + VIRTIO_MMIO_SIZE);
        assert_eq!(slot.irq, VIRTIO_IRQ_BASE + 1);
    }

    #[test]
    fn test_allocate_device_slot_overflow() {
        let result = allocate_device_slot(VIRTIO_MMIO_MAX_DEVICES, "overflow");
        assert!(result.is_err());
    }

    #[test]
    fn test_build_device_tree_entries() {
        let slots = vec![
            DeviceSlot {
                mmio_base: 0x0900_0000,
                mmio_size: 0x200,
                irq: 48,
                name: "net".into(),
            },
            DeviceSlot {
                mmio_base: 0x0900_0200,
                mmio_size: 0x200,
                irq: 49,
                name: "blk".into(),
            },
        ];
        let entries = build_device_tree_entries(&slots);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].reg_base, 0x0900_0000);
        assert_eq!(entries[0].irq, 48);
        assert_eq!(entries[1].reg_base, 0x0900_0200);
        assert_eq!(entries[1].irq, 49);
    }

    #[test]
    fn test_choose_fdt_addr_large_ram() {
        let addr = choose_fdt_addr_hv(2 * 1024 * 1024 * 1024, 0x1000).unwrap();
        assert_eq!(addr, arm64::FDT_LOAD_ADDR);
    }

    #[test]
    fn test_choose_fdt_addr_small_ram() {
        let addr = choose_fdt_addr_hv(512 * 1024 * 1024, 0x1000).unwrap();
        assert_eq!(addr, 0x0800_0000);
    }

    #[test]
    fn test_choose_fdt_addr_too_big() {
        let result = choose_fdt_addr_hv(1024, 2048);
        assert!(result.is_err());
    }

    #[test]
    fn test_guest_ram_allocation() {
        let ram = GuestRam::new(4096).unwrap();
        assert!(!ram.as_ptr().is_null());
        assert_eq!(ram.size(), 4096);
    }

    #[test]
    fn test_guest_ram_write_read() {
        let mut ram = GuestRam::new(4096).unwrap();
        let slice = ram.as_mut_slice();
        slice[0] = 0xAB;
        slice[4095] = 0xCD;
        assert_eq!(slice[0], 0xAB);
        assert_eq!(slice[4095], 0xCD);
    }

    #[test]
    fn test_pl011_contains() {
        let uart = Pl011::new();
        assert!(uart.contains(PL011_BASE));
        assert!(uart.contains(PL011_BASE + PL011_DR));
        assert!(uart.contains(PL011_BASE + PL011_SIZE - 1));
        assert!(!uart.contains(PL011_BASE + PL011_SIZE));
        assert!(!uart.contains(VIRTIO_MMIO_BASE));
    }

    #[test]
    fn test_pl011_write_and_flush() {
        let mut uart = Pl011::new();
        // Write "Hi\n" byte by byte.
        uart.write(PL011_BASE + PL011_DR, 1, b'H' as u64);
        uart.write(PL011_BASE + PL011_DR, 1, b'i' as u64);
        assert_eq!(uart.output().len(), 2);
        // Newline flushes the buffer.
        uart.write(PL011_BASE + PL011_DR, 1, b'\n' as u64);
        assert_eq!(uart.output(), b"");
    }

    #[test]
    fn test_pl011_read_flags() {
        let uart = Pl011::new();
        // Idle flag register: RXFE (bit 4) and TXFE (bit 7) set, TXFF (bit 5)
        // clear — the line is empty and ready, with no phantom RX data.
        let fr = uart.read(PL011_BASE + PL011_FR, 4);
        assert_eq!(fr & (1 << 4), 1 << 4, "RXFE must be set");
        assert_eq!(fr & (1 << 7), 1 << 7, "TXFE must be set");
        assert_eq!(fr & (1 << 5), 0, "TXFF must be clear");
    }

    #[test]
    fn test_pl011_flush_partial() {
        let mut uart = Pl011::new();
        uart.write(PL011_BASE + PL011_DR, 1, b'X' as u64);
        assert_eq!(uart.output().len(), 1);
        uart.flush();
        assert_eq!(uart.output(), b"");
    }

    /// A socketpair whose first end went through `duplicate_client_vsock_fd`
    /// as the daemon end of a connection on `host_port`; returns
    /// `(daemon end, its number before the move, peer end)`.
    fn moved_vsock_pair(host_port: u32) -> (OwnedFd, RawFd, OwnedFd) {
        let mut fds = [0; 2];
        // SAFETY: `fds` is a 2-element array; socketpair fills it on success.
        let ret =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(
            ret,
            0,
            "socketpair failed: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: Both fds are fresh from socketpair with sole ownership.
        let host_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: Same as above for the peer fd.
        let peer_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let moved = HvMachine::duplicate_client_vsock_fd(host_fd, host_port).unwrap();
        (moved, fds[0], peer_fd)
    }

    // One test, not three: the steps place descriptors in the same range and
    // would disturb each other running in parallel. The last two fail on a
    // placement that confines connections to a window below the soft limit,
    // which is what any limit under ~50 000 did, the default 256 included.
    #[test]
    fn test_duplicate_client_vsock_fd_rotates_numbers_without_capping_connections() {
        let (moved, original, peer) = moved_vsock_pair(50_000);

        // SAFETY: fcntl F_GETFD is a pure query; EBADF is the expected result
        // since the original fd was consumed by `duplicate_client_vsock_fd`.
        let probe = unsafe { libc::fcntl(original, libc::F_GETFD) };
        assert_eq!(probe, -1, "original fd should be closed after duplication");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );

        let payload = b"ok";
        // SAFETY: `peer` is live; `payload` is a valid slice covering
        // `payload.len()` bytes for the duration of the write.
        let written = unsafe {
            libc::write(
                peer.as_raw_fd(),
                payload.as_ptr().cast::<libc::c_void>(),
                payload.len(),
            )
        };
        assert_eq!(written, isize::try_from(payload.len()).unwrap());
        let mut buf = [0u8; 2];
        // SAFETY: `moved` is live; `buf` is a valid mutable slice covering
        // `buf.len()` bytes for the duration of the read.
        let read = unsafe {
            libc::read(
                moved.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        assert_eq!(read, isize::try_from(buf.len()).unwrap());
        assert_eq!(&buf, payload);

        // The next connection must not get the number just closed.
        let closed = moved.as_raw_fd();
        drop((moved, peer));
        let (next, _, _) = moved_vsock_pair(50_001);
        assert_ne!(
            next.as_raw_fd(),
            closed,
            "a just-closed vsock fd number was handed out again"
        );

        // 64 concurrent connections was the old cap; hold well past it.
        let mut held = Vec::new();
        for port in 50_002..50_102 {
            held.push(moved_vsock_pair(port).0);
        }
        assert_eq!(held.len(), 100, "every connection is open at once");
    }

    #[test]
    fn test_mmio_regions_do_not_overlap() {
        // GIC redistributor ends at 0x080A_0000 + 0x200_0000 = 0x0A0A_0000.
        // VirtIO MMIO starts at VIRTIO_MMIO_BASE (0x0A00_0000) — may overlap
        // with GICR tail, but HV.framework handles GIC internally.
        // PL011 is at 0x0B00_0000, after both GIC and VirtIO regions.
        let gicr_end = GIC_REDIST_ADDR + GIC_REDIST_SIZE;
        assert!(PL011_BASE >= gicr_end, "PL011 must be outside GIC region");
        // Both operands are constants — evaluated at compile time.
        const {
            assert!(
                PL011_BASE + PL011_SIZE <= RAM_BASE_IPA,
                "PL011 must be below guest RAM"
            );
        };
        // PL011 and VirtIO MMIO must not overlap.
        let pl011_range = PL011_BASE..PL011_BASE + PL011_SIZE;
        let virtio_start = VIRTIO_MMIO_BASE;
        let virtio_end = VIRTIO_MMIO_BASE + VIRTIO_MMIO_MAX_DEVICES * 0x1000;
        assert!(
            !pl011_range.contains(&virtio_start) && PL011_BASE >= virtio_end
                || PL011_BASE + PL011_SIZE <= virtio_start,
            "PL011 and VirtIO MMIO regions overlap"
        );
        // PL031 sits in its own page between PL011 and the VirtIO region.
        const {
            assert!(
                pl031::PL031_BASE >= PL011_BASE + PL011_SIZE,
                "PL031 overlaps PL011"
            );
            assert!(
                pl031::PL031_BASE + pl031::PL031_SIZE <= VIRTIO_MMIO_BASE,
                "PL031 overlaps VirtIO MMIO region"
            );
            assert!(
                pl031::PL031_BASE + pl031::PL031_SIZE <= RAM_BASE_IPA,
                "PL031 must be below guest RAM"
            );
        };
    }

    #[test]
    fn hv_machine_drop_stops_and_joins_workers_before_unmapping_ram() {
        let running = Arc::new(AtomicBool::new(true));
        let mut hv = HvMachine::new(VmmConfig::default(), Arc::clone(&running));
        hv.io_running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let mut dm = DeviceManager::new();
        let mut ram = vec![0u8; 4096];
        // SAFETY: `ram` outlives `hv`; `HvMachine::drop` calls `clear_guest_memory()`.
        unsafe { dm.set_guest_memory(ram.as_mut_ptr(), ram.len(), RAM_BASE_IPA) };
        let dm = Arc::new(dm);
        hv.hv_device_manager = Some(Arc::clone(&dm));

        let io_running = Arc::clone(&hv.io_running);
        let worker_exited = Arc::new(AtomicBool::new(false));
        let worker_exited_clone = Arc::clone(&worker_exited);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        dm.set_blk_worker(
            crate::device::DeviceId::new(0),
            crate::blk_worker::BlkWorkerHandle {
                queues: vec![crate::blk_worker::BlkQueueWorker { doorbell: tx }],
            },
        );
        hv.hv_blk_worker_threads.push(std::thread::spawn(move || {
            let _ = rx.recv();
            assert!(!io_running.load(std::sync::atomic::Ordering::SeqCst));
            worker_exited_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        }));

        drop(hv);
        assert!(worker_exited.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!running.load(std::sync::atomic::Ordering::SeqCst));
        assert!(dm.guest_ram_base_ptr().is_none());
    }
}
