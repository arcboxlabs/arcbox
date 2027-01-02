//! Async block I/O worker for the HV (Hypervisor.framework) backend.
//!
//! Decouples VirtIO block I/O from the vCPU thread with a doorbell model:
//! on QUEUE_NOTIFY the vCPU only rings the owning worker's doorbell. The
//! per-queue worker consumes the avail ring, parses descriptor chains,
//! performs the pread/pwrite, publishes completions to the used ring, and
//! triggers the IRQ — a single thread owns the whole queue (the
//! libkrun/virtio-queue model).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use crate::device::{IoCompletion, VirtioMmioState};

mod handle;
pub use handle::{BlkQueueWorker, BlkWorkerHandle, FlushBarrier, GuestMemWriter};

/// A single block I/O request parsed from a VirtIO descriptor chain.
pub struct BlkWorkItem {
    /// Descriptor head index — used as the ID in the used ring completion.
    pub head_idx: u16,
    /// Request type.
    pub request_type: BlkRequestType,
    /// Starting sector for read/write.
    pub sector: u64,
    /// Data buffers: (GPA, length, is_write_only) with the trailing 1-byte
    /// status stripped.
    /// For reads: write-only buffers to fill with disk data.
    /// For writes: read-only buffers containing data to write to disk.
    pub buffers: Vec<(u64, u32, bool)>,
    /// GPA of the status byte (last byte of last writable descriptor), or
    /// `None` if the guest omitted a writable status descriptor.
    pub status_gpa: Option<u64>,
    /// Total byte length across all data descriptors (excluding header/status).
    pub total_data_len: u32,
}

/// Block request types matching VirtIO spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlkRequestType {
    Read,
    Write,
    Flush,
    GetId,
    Unsupported,
    /// DISCARD — deallocate (hole-punch) the listed ranges from the backing
    /// image. The range list travels in the read-only data descriptors.
    Discard,
    /// WRITE_ZEROES — make the listed ranges read back as zeros. Same range-list
    /// layout as DISCARD, but the device must guarantee the zero read.
    WriteZeroes,
}

/// Shared context for the block I/O worker thread.
pub struct BlkWorkerContext {
    /// Guest memory (VM-lifetime pointer). GPA translation is handled
    /// internally by `GuestMemWriter::gpa_to_offset`.
    pub guest_mem: GuestMemWriter,
    /// Raw fd for pread/pwrite (owned by VirtioBlock's File handle).
    pub raw_fd: i32,
    /// Block size (typically 512).
    pub blk_size: u32,
    /// Device capacity in `blk_size` sectors. I/O and range requests past
    /// this bound are rejected instead of growing the backing file.
    pub capacity_sectors: u64,
    /// Whether the device is read-only.
    pub read_only: bool,
    /// Device ID string for GetId requests.
    pub device_id: String,
    /// MMIO state for setting interrupt_status.
    pub mmio_state: Arc<RwLock<VirtioMmioState>>,
    /// Completes requests: sets INT_VRING, then asserts the device's SPI.
    pub completion: IoCompletion,
    /// VM shutdown flag.
    pub running: Arc<AtomicBool>,
    /// Shared flush barrier for multi-queue flush synchronization.
    pub flush_barrier: Arc<FlushBarrier>,
    /// Index of the virtqueue this worker owns. The worker reads the queue's
    /// live config from `mmio_state[queue_idx]` each drain.
    pub queue_idx: u16,
}

// SAFETY: All fields are either Send+Sync or raw pointers wrapped in
// GuestMemWriter which is Send+Sync.
unsafe impl Send for BlkWorkerContext {}

/// Main loop for the block I/O worker thread.
///
/// Receives work items from the vCPU thread, performs pread/pwrite,
/// writes completions to the used ring, and triggers IRQs.
pub fn blk_io_worker_loop(ctx: BlkWorkerContext, doorbell: std::sync::mpsc::Receiver<()>) {
    tracing::info!(
        "blk-io worker started (fd={}, q={})",
        ctx.raw_fd,
        ctx.queue_idx
    );

    // This worker is the SOLE owner of its queue — it consumes avail, performs
    // I/O, publishes used, and raises the IRQ, all in one thread (the
    // libkrun/virtio-queue model). The vCPU only rings the doorbell on
    // QUEUE_NOTIFY; it no longer touches the ring.
    while doorbell.recv().is_ok() {
        if !ctx.running.load(Ordering::Relaxed) {
            break;
        }
        // Coalesce kicks that piled up while we were busy: one drain handles
        // them all, and a spurious extra wake just finds the ring empty.
        while doorbell.try_recv().is_ok() {}
        drain_queue(&ctx);
    }

    tracing::info!("blk-io worker exiting (q={})", ctx.queue_idx);
}

/// Drains this worker's virtqueue end to end: pop each available chain, perform
/// its I/O, publish the completion, and interrupt the guest — wrapped in the
/// virtio-queue/libkrun `process → enable_notification(recheck) → loop` pattern.
///
/// Owning both halves of the queue in one thread (rather than splitting
/// avail-consume onto the vCPU and completion onto a separate worker) is what
/// closes the EVENT_IDX kick-suppression race that wedged guest page-in
/// (`folio_wait_bit_common`) on cold boot — ABX-386.
fn drain_queue(ctx: &BlkWorkerContext) {
    let qi = ctx.queue_idx as usize;
    let cfg = {
        let Ok(mmio) = ctx.mmio_state.read() else {
            return;
        };
        if qi >= mmio.queue_ready.len() || !mmio.queue_ready[qi] || mmio.queue_num[qi] == 0 {
            return;
        }
        arcbox_virtio::QueueConfig {
            desc_addr: mmio.queue_desc[qi],
            avail_addr: mmio.queue_driver[qi],
            used_addr: mmio.queue_device[qi],
            size: mmio.queue_num[qi],
            ready: true,
            gpa_base: ctx.guest_mem.gpa_base() as u64,
        }
    };

    // SAFETY: the VM-lifetime guest RAM mapping. This worker is the sole writer
    // of the queue's used ring and only touches device-owned descriptor buffers.
    let mem = unsafe {
        arcbox_virtio::GuestMemWriter::new(
            ctx.guest_mem.ptr(),
            ctx.guest_mem.len(),
            ctx.guest_mem.gpa_base(),
        )
    };
    let mut queue = arcbox_virtio::SplitQueue::from_borrowed(&mem, ctx.queue_idx, &cfg, true);
    // Every chain popped below is completed before this drain returns, so
    // between drains the avail cursor equals the used index, which lives in
    // guest memory. Deriving it here leaves the queue no host-side state: a
    // VM restored from a memory checkpoint resumes the queue where it was.
    queue.set_last_avail_idx(queue.used_idx());

    let mut should_notify = false;
    loop {
        while let Some(chain) = queue.pop_avail() {
            let (head, len) = match parse_chain(ctx, &chain) {
                Some(item) => process_item(ctx, &item),
                // Malformed chain: complete it (len 0) so the descriptor isn't
                // leaked, rather than wedging the ring.
                None => (chain.head_idx, 0),
            };
            should_notify |= queue.push_used(head, len);
        }
        // Re-arm notifications and re-check: loop if the guest added more (and
        // suppressed its kick) while we were draining.
        if !queue.enable_notification() {
            break;
        }
    }
    if should_notify {
        ctx.completion.complete();
    }
}

/// Parses a block request from an available descriptor chain. The first
/// descriptor is the 16-byte request header (type + sector); the remaining
/// descriptors are data buffers, with the last writable descriptor's final byte
/// reserved for the status code.
fn parse_chain(ctx: &BlkWorkerContext, chain: &arcbox_virtio::DescChain) -> Option<BlkWorkItem> {
    let header = chain.descriptors.first()?;
    let hdr_gpa = usize::try_from(header.addr).ok()?;
    let hdr = ctx.guest_mem.slice(hdr_gpa, 16)?;
    let req_type = u32::from_le_bytes(hdr[0..4].try_into().ok()?);
    let sector = u64::from_le_bytes(hdr[8..16].try_into().ok()?);
    let request_type = match req_type {
        0 => BlkRequestType::Read,
        1 => BlkRequestType::Write,
        4 => BlkRequestType::Flush,
        8 => BlkRequestType::GetId,
        11 => BlkRequestType::Discard,
        13 => BlkRequestType::WriteZeroes,
        _ => BlkRequestType::Unsupported,
    };

    let mut buffers: Vec<(u64, u32, bool)> = chain
        .descriptors
        .iter()
        .skip(1)
        .filter(|d| d.len > 0)
        .map(|d| (d.addr, d.len, d.is_write()))
        .collect();

    // Strip the trailing 1-byte status from the last non-empty writable
    // descriptor. When data and status share a single writable descriptor
    // (`len > 1`), this preserves the data slice's sector alignment.
    let status_gpa =
        if let Some((addr, len, _)) = buffers.iter_mut().rev().find(|(_, l, w)| *w && *l > 0) {
            let status_addr = (*addr).checked_add(u64::from(*len) - 1)?;
            *len -= 1;
            Some(status_addr)
        } else {
            None
        };
    buffers.retain(|&(_, len, _)| len > 0);

    let mut total_data_len = 0u32;
    for &(_, len, _) in &buffers {
        total_data_len = total_data_len.checked_add(len)?;
    }
    if status_gpa.is_some() {
        let _ = total_data_len.checked_add(1)?;
    }

    Some(BlkWorkItem {
        head_idx: chain.head_idx,
        request_type,
        sector,
        buffers,
        status_gpa,
        total_data_len,
    })
}

/// Processes a single block I/O work item, returning its `(head_idx, bytes)`
/// used-ring completion.
fn process_item(ctx: &BlkWorkerContext, item: &BlkWorkItem) -> (u16, u32) {
    let Some(status_gpa) = item.status_gpa else {
        tracing::warn!(
            "blk request missing writable status descriptor (head={})",
            item.head_idx
        );
        return (item.head_idx, 0);
    };

    // WRITE_ZEROES mutates data like a write, so a following Flush must wait for
    // it. DISCARD is advisory and excluded from the flush barrier.
    let is_io = matches!(
        item.request_type,
        BlkRequestType::Read | BlkRequestType::Write | BlkRequestType::WriteZeroes
    );

    if is_io {
        ctx.flush_barrier.enter_io();
    }

    let status = match item.request_type {
        BlkRequestType::Read => process_read(ctx, item),
        BlkRequestType::Write => process_write(ctx, item),
        BlkRequestType::Flush => {
            ctx.flush_barrier.wait_idle();
            process_flush(ctx)
        }
        BlkRequestType::GetId => process_get_id(ctx, item),
        BlkRequestType::Unsupported => 2, // VIRTIO_BLK_S_UNSUPP
        BlkRequestType::Discard => process_discard(ctx, item),
        BlkRequestType::WriteZeroes => process_write_zeroes(ctx, item),
    };

    if is_io {
        ctx.flush_barrier.exit_io();
    }

    // Write status byte only to the validated writable status GPA.
    if let Ok(gpa) = usize::try_from(status_gpa) {
        ctx.guest_mem.write_byte(gpa, status);
    }

    // Compute total bytes for the used ring entry; the worker loop publishes it.
    let total_bytes = if status == 0 {
        item.total_data_len.saturating_add(1) // data + status byte
    } else {
        1 // just status byte
    };
    (item.head_idx, total_bytes)
}

/// Maximum `iovec` entries per `preadv` / `pwritev` syscall (`IOV_MAX` on
/// macOS, kernel `UIO_MAXIOV = 1024` on Linux).
#[cfg(target_os = "macos")]
const MAX_IOV_SEGMENTS: usize = libc::IOV_MAX as usize;
#[cfg(not(target_os = "macos"))]
const MAX_IOV_SEGMENTS: usize = 1024;

/// Executes `preadv` across `iovecs` in chunks of at most [`MAX_IOV_SEGMENTS`].
fn preadv_chunked(
    raw_fd: i32,
    iovecs: &[libc::iovec],
    start_offset: u64,
) -> std::io::Result<usize> {
    let chunk_limit = MAX_IOV_SEGMENTS.max(1);
    let mut total_read = 0usize;
    let mut cur_offset = start_offset;
    for chunk in iovecs.chunks(chunk_limit) {
        let chunk_expected = chunk
            .iter()
            .try_fold(0usize, |acc, iov| acc.checked_add(iov.iov_len))
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        let off = libc::off_t::try_from(cur_offset)
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
        let n = loop {
            // SAFETY: `raw_fd` is a valid open file descriptor and every `iov`
            // in `chunk` points to validated device-owned guest memory.
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            let rc = unsafe { libc::preadv(raw_fd, chunk.as_ptr(), chunk.len() as i32, off) };
            if rc >= 0 {
                break rc as usize;
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        };
        total_read += n;
        if n != chunk_expected {
            break;
        }
        cur_offset = cur_offset
            .checked_add(chunk_expected as u64)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
    }
    Ok(total_read)
}

/// Executes `pwritev` across `iovecs` in chunks of at most [`MAX_IOV_SEGMENTS`].
fn pwritev_chunked(
    raw_fd: i32,
    iovecs: &[libc::iovec],
    start_offset: u64,
) -> std::io::Result<usize> {
    let chunk_limit = MAX_IOV_SEGMENTS.max(1);
    let mut total_written = 0usize;
    let mut cur_offset = start_offset;
    for chunk in iovecs.chunks(chunk_limit) {
        let chunk_expected = chunk
            .iter()
            .try_fold(0usize, |acc, iov| acc.checked_add(iov.iov_len))
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        let off = libc::off_t::try_from(cur_offset)
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
        let n = loop {
            // SAFETY: `raw_fd` is a valid open file descriptor and every `iov`
            // in `chunk` points to validated guest memory.
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            let rc = unsafe { libc::pwritev(raw_fd, chunk.as_ptr(), chunk.len() as i32, off) };
            if rc >= 0 {
                break rc as usize;
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        };
        total_written += n;
        if n != chunk_expected {
            break;
        }
        cur_offset = cur_offset
            .checked_add(chunk_expected as u64)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
    }
    Ok(total_written)
}

/// Reads using preadv — chunked by `IOV_MAX` for large scatter-gather lists.
fn process_read(ctx: &BlkWorkerContext, item: &BlkWorkItem) -> u8 {
    let mut iovecs: Vec<libc::iovec> = Vec::new();
    let mut expected_len = 0usize;
    for &(gpa, len, is_write) in &item.buffers {
        if !is_write || len == 0 {
            continue;
        }
        let Ok(gpa_usize) = usize::try_from(gpa) else {
            return 1;
        };
        let Some(next_expected) = expected_len.checked_add(len as usize) else {
            return 1;
        };
        expected_len = next_expected;
        // SAFETY: VirtIO descriptor buffers are device-owned — no concurrent access
        // to the same GPA range from other workers or the guest.
        let buf = unsafe { ctx.guest_mem.slice_mut(gpa_usize, len as usize) };
        let Some(buf) = buf else {
            tracing::warn!("blk read: GPA {:#x} len {} out of bounds", gpa, len);
            return 1;
        };
        iovecs.push(libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        });
    }
    if iovecs.is_empty() {
        return 0;
    }
    let Ok((byte_offset, _)) = arcbox_virtio::blk::checked_io_byte_range(
        item.sector,
        expected_len,
        ctx.blk_size,
        ctx.capacity_sectors,
    ) else {
        tracing::warn!("blk read: range out of capacity at sector {}", item.sector);
        return 1;
    };
    match preadv_chunked(ctx.raw_fd, &iovecs, byte_offset) {
        Ok(n) if n == expected_len => 0,
        Ok(n) => {
            tracing::warn!(
                "blk preadv short read at sector {}: {} < {}",
                item.sector,
                n,
                expected_len
            );
            1
        }
        Err(err) => {
            tracing::warn!("blk preadv failed at sector {}: {}", item.sector, err);
            1
        }
    }
}

/// Writes using pwritev — chunked by `IOV_MAX` for large scatter-gather lists.
fn process_write(ctx: &BlkWorkerContext, item: &BlkWorkItem) -> u8 {
    if ctx.read_only {
        return 1;
    }
    let mut iovecs: Vec<libc::iovec> = Vec::new();
    let mut expected_len = 0usize;
    for &(gpa, len, is_write) in &item.buffers {
        if is_write || len == 0 {
            continue;
        }
        let Ok(gpa_usize) = usize::try_from(gpa) else {
            return 1;
        };
        let Some(next_expected) = expected_len.checked_add(len as usize) else {
            return 1;
        };
        expected_len = next_expected;
        let Some(buf) = ctx.guest_mem.slice(gpa_usize, len as usize) else {
            tracing::warn!("blk write: GPA {:#x} len {} out of bounds", gpa, len);
            return 1;
        };
        iovecs.push(libc::iovec {
            iov_base: buf.as_ptr().cast_mut().cast(),
            iov_len: buf.len(),
        });
    }
    if iovecs.is_empty() {
        return 0;
    }
    let Ok((byte_offset, _)) = arcbox_virtio::blk::checked_io_byte_range(
        item.sector,
        expected_len,
        ctx.blk_size,
        ctx.capacity_sectors,
    ) else {
        tracing::warn!("blk write: range out of capacity at sector {}", item.sector);
        return 1;
    };
    match pwritev_chunked(ctx.raw_fd, &iovecs, byte_offset) {
        Ok(n) if n == expected_len => 0,
        Ok(n) => {
            tracing::warn!(
                "blk pwritev short write at sector {}: {} < {}",
                item.sector,
                n,
                expected_len
            );
            1
        }
        Err(err) => {
            tracing::warn!("blk pwritev failed at sector {}: {}", item.sector, err);
            1
        }
    }
}

fn process_flush(ctx: &BlkWorkerContext) -> u8 {
    // SAFETY: `ctx.raw_fd` is a valid file descriptor owned by the block device.
    let ret = unsafe { libc::fsync(ctx.raw_fd) };
    if ret < 0 {
        tracing::warn!("blk fsync failed: {}", std::io::Error::last_os_error());
        1
    } else {
        0
    }
}

fn process_get_id(ctx: &BlkWorkerContext, item: &BlkWorkItem) -> u8 {
    let id_bytes = ctx.device_id.as_bytes();
    for &(gpa, len, is_write) in &item.buffers {
        if !is_write || len == 0 {
            continue;
        }
        let Ok(gpa_usize) = usize::try_from(gpa) else {
            return 1;
        };
        // SAFETY: VirtIO descriptor buffers are device-owned.
        let buf = unsafe { ctx.guest_mem.slice_mut(gpa_usize, len as usize) };
        if let Some(buf) = buf {
            let copy_len = id_bytes.len().min(buf.len());
            buf[..copy_len].copy_from_slice(&id_bytes[..copy_len]);
        }
        break;
    }
    0
}

/// DISCARD — punch holes for the listed ranges so the host reclaims disk for
/// blocks the guest freed via `fstrim` / `discard=async`. DISCARD is advisory
/// under the virtio-blk spec, so a read-only device or a punch failure is
/// reported as a successful no-op rather than an I/O error.
fn process_discard(ctx: &BlkWorkerContext, item: &BlkWorkItem) -> u8 {
    if !ctx.read_only {
        return punch_discard_ranges(
            &ctx.guest_mem,
            ctx.raw_fd,
            ctx.blk_size,
            ctx.capacity_sectors,
            &item.buffers,
        );
    }
    0 // VIRTIO_BLK_S_OK
}

/// WRITE_ZEROES — make the listed ranges read back as zeros. Same range-list
/// layout as DISCARD; unlike DISCARD it must be honored, so a read-only device
/// is an I/O error (and we don't advertise the feature for one).
fn process_write_zeroes(ctx: &BlkWorkerContext, item: &BlkWorkItem) -> u8 {
    if ctx.read_only {
        return 1; // VIRTIO_BLK_S_IOERR
    }
    zero_ranges(
        &ctx.guest_mem,
        ctx.raw_fd,
        ctx.blk_size,
        ctx.capacity_sectors,
        &item.buffers,
    )
}

/// Parses a DISCARD / WRITE_ZEROES request's read-only payload descriptors. The
/// device-writable 1-byte status descriptor is skipped. Payload descriptors are
/// concatenated before parsing so legal scatter-gather layouts with a 16-byte
/// range split across descriptors behave exactly like the generic path.
fn parse_ranges_from_buffers(
    guest_mem: &GuestMemWriter,
    buffers: &[(u64, u32, bool)],
    log_context: &str,
) -> Result<Vec<arcbox_virtio::blk::DiscardWriteZeroesRange>, ()> {
    let mut payload = Vec::new();
    for &(gpa, len, is_write) in buffers {
        if is_write {
            continue;
        }
        let Some(bytes) = guest_mem.slice(gpa as usize, len as usize) else {
            tracing::warn!("{log_context}: range payload GPA {gpa:#x} len {len} out of bounds");
            return Err(());
        };
        payload.extend_from_slice(bytes);
    }
    arcbox_virtio::blk::parse_range_list(&payload).map_err(|e| {
        tracing::warn!(error = %e, "{log_context}: malformed range list");
    })
}

fn checked_range_bytes(
    range: arcbox_virtio::blk::DiscardWriteZeroesRange,
    blk_size: u32,
    capacity_sectors: u64,
    max_sectors: u32,
    log_context: &str,
) -> Result<(u64, u64), ()> {
    if range.num_sectors > max_sectors {
        tracing::warn!(
            sector = range.sector,
            num_sectors = range.num_sectors,
            max_sectors,
            "{log_context}: range exceeds advertised maximum"
        );
        return Err(());
    }
    range
        .checked_byte_range(blk_size, capacity_sectors)
        .map_err(|e| {
            tracing::warn!(sector = range.sector, num_sectors = range.num_sectors, error = %e, "{log_context}: invalid range");
        })
}

fn validate_discard_flags(
    range: arcbox_virtio::blk::DiscardWriteZeroesRange,
    log_context: &str,
) -> Result<(), ()> {
    if range.flags != 0 {
        tracing::warn!(
            flags = range.flags,
            "{log_context}: discard reserved flags set"
        );
        return Err(());
    }
    Ok(())
}

fn validate_write_zeroes_flags(
    range: arcbox_virtio::blk::DiscardWriteZeroesRange,
    log_context: &str,
) -> Result<(), ()> {
    if range.flags & !arcbox_virtio::blk::WRITE_ZEROES_FLAG_UNMAP != 0 {
        tracing::warn!(
            flags = range.flags,
            "{log_context}: write_zeroes reserved flags set"
        );
        return Err(());
    }
    Ok(())
}

fn discard_byte_ranges(
    guest_mem: &GuestMemWriter,
    blk_size: u32,
    capacity_sectors: u64,
    buffers: &[(u64, u32, bool)],
) -> Result<Vec<(u64, u64)>, ()> {
    let ranges = parse_ranges_from_buffers(guest_mem, buffers, "discard")?;
    let mut byte_ranges = Vec::with_capacity(ranges.len());
    for range in ranges {
        validate_discard_flags(range, "discard")?;
        byte_ranges.push(checked_range_bytes(
            range,
            blk_size,
            capacity_sectors,
            arcbox_virtio::blk::VirtioBlock::MAX_DISCARD_SECTORS,
            "discard",
        )?);
    }
    Ok(byte_ranges)
}

fn write_zeroes_byte_ranges(
    guest_mem: &GuestMemWriter,
    blk_size: u32,
    capacity_sectors: u64,
    buffers: &[(u64, u32, bool)],
) -> Result<Vec<(u64, u64)>, ()> {
    let ranges = parse_ranges_from_buffers(guest_mem, buffers, "write_zeroes")?;
    let mut byte_ranges = Vec::with_capacity(ranges.len());
    for range in ranges {
        validate_write_zeroes_flags(range, "write_zeroes")?;
        byte_ranges.push(checked_range_bytes(
            range,
            blk_size,
            capacity_sectors,
            arcbox_virtio::blk::VirtioBlock::MAX_WRITE_ZEROES_SECTORS,
            "write_zeroes",
        )?);
    }
    Ok(byte_ranges)
}

/// Punches holes for every DISCARD range. Factored out so it can be tested
/// without a full `BlkWorkerContext`.
fn punch_discard_ranges(
    guest_mem: &GuestMemWriter,
    raw_fd: i32,
    blk_size: u32,
    capacity_sectors: u64,
    buffers: &[(u64, u32, bool)],
) -> u8 {
    use arcbox_virtio::blk::{aligned_punch_range, punch_hole};

    let Ok(ranges) = discard_byte_ranges(guest_mem, blk_size, capacity_sectors, buffers) else {
        return 1;
    };
    for (start, end) in ranges {
        if let Some((offset, hole_len)) = aligned_punch_range(start, end) {
            if let Err(e) = punch_hole(raw_fd, offset, hole_len) {
                tracing::warn!(
                    start,
                    end,
                    error = %e,
                    "discard hole-punch failed (HV worker); range left allocated"
                );
            }
        }
    }
    0
}

/// Zeroes every WRITE_ZEROES range via the shared sparse-aware primitive
/// (hole-punch the aligned interior, write zeros on the edges). Returns the
/// virtio status (0 = OK, 1 = an I/O error occurred on some range).
fn zero_ranges(
    guest_mem: &GuestMemWriter,
    raw_fd: i32,
    blk_size: u32,
    capacity_sectors: u64,
    buffers: &[(u64, u32, bool)],
) -> u8 {
    let mut status = 0u8;
    let Ok(ranges) = write_zeroes_byte_ranges(guest_mem, blk_size, capacity_sectors, buffers)
    else {
        return 1;
    };
    for (start, end) in ranges {
        if let Err(e) = arcbox_virtio::blk::zero_range(raw_fd, start, end) {
            tracing::warn!(start, end, error = %e, "write_zeroes failed (HV worker)");
            status = 1;
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_context(mem: &mut [u8], raw_fd: i32, capacity_sectors: u64) -> BlkWorkerContext {
        let mmio_state = Arc::new(RwLock::new(VirtioMmioState::new(2, 0)));
        BlkWorkerContext {
            // SAFETY: test memory outlives the returned context.
            guest_mem: unsafe { GuestMemWriter::new(mem.as_mut_ptr(), mem.len(), 0) },
            raw_fd,
            blk_size: 512,
            capacity_sectors,
            read_only: false,
            device_id: "test-blk".to_string(),
            mmio_state: mmio_state.clone(),
            completion: IoCompletion::new(mmio_state, 32, Arc::new(|_, _| Ok(()))),
            running: Arc::new(AtomicBool::new(true)),
            flush_barrier: Arc::new(FlushBarrier::new()),
            queue_idx: 0,
        }
    }

    fn work_item(
        request_type: BlkRequestType,
        sector: u64,
        buffers: Vec<(u64, u32, bool)>,
        status_gpa: Option<u64>,
    ) -> BlkWorkItem {
        let total_data_len = buffers.iter().map(|(_, len, _)| *len).sum();
        BlkWorkItem {
            head_idx: status_gpa.unwrap_or(0) as u16,
            request_type,
            sector,
            buffers,
            status_gpa,
            total_data_len,
        }
    }

    #[test]
    fn write_past_capacity_is_rejected() {
        use std::io::Write;
        use std::os::unix::io::AsRawFd;

        let mut temp = tempfile::NamedTempFile::new().unwrap();
        temp.write_all(&vec![0u8; 4096]).unwrap();
        temp.as_file().sync_all().unwrap();

        let mut mem = vec![0xCCu8; 4096];
        let ctx = test_context(&mut mem, temp.as_file().as_raw_fd(), 8);
        let item = work_item(BlkRequestType::Write, 7, vec![(0, 1024, false)], Some(1500));

        assert_eq!(process_write(&ctx, &item), 1);
        assert_eq!(std::fs::metadata(temp.path()).unwrap().len(), 4096);
    }

    #[test]
    fn unsupported_request_completes_unsupp() {
        let mut mem = vec![0u8; 4096];
        let ctx = test_context(&mut mem, -1, 8);
        let item = work_item(BlkRequestType::Unsupported, 0, Vec::new(), Some(1500));

        let (_, total_bytes) = process_item(&ctx, &item);

        assert_eq!(total_bytes, 1, "failed request completes with status only");
        assert_eq!(mem[1500], 2);
    }

    /// The HV worker's DISCARD path must actually reclaim host blocks — this is
    /// the path the macOS backend uses, where DISCARD previously fell through to
    /// a no-op `Read`.
    #[test]
    fn punch_discard_ranges_reclaims_blocks() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::AsRawFd;

        // Backing file with 1 MiB of real (non-zero) data.
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        temp.write_all(&vec![0xEEu8; 1024 * 1024]).unwrap();
        temp.as_file().sync_all().unwrap();
        let fd = temp.as_file().as_raw_fd();

        // Guest memory holding one 16-byte discard entry for sectors [0, 2048)
        // — the whole 1 MiB — followed by where the 1-byte status would live.
        let mut mem = vec![0u8; 4096];
        mem[0..8].copy_from_slice(&0u64.to_le_bytes()); // sector
        mem[8..12].copy_from_slice(&2048u32.to_le_bytes()); // num_sectors (1 MiB)
        mem[12..16].copy_from_slice(&0u32.to_le_bytes()); // flags
        // SAFETY: `mem` outlives `gm`; gpa_base 0 means gpa == buffer offset.
        let gm = unsafe { GuestMemWriter::new(mem.as_mut_ptr(), mem.len(), 0) };

        // Descriptors: the read-only range list, then the write-only status byte
        // (which must be skipped, not parsed as a range).
        let buffers = vec![(0u64, 16u32, false), (16u64, 1u32, true)];
        assert_eq!(punch_discard_ranges(&gm, fd, 512, 2048, &buffers), 0);
        temp.as_file().sync_all().unwrap();

        let after = std::fs::metadata(temp.path()).unwrap().blocks() * 512;
        assert!(
            after < 64 * 1024,
            "worker discard should have punched the backing file, still {after} allocated"
        );
    }

    /// The HV worker's WRITE_ZEROES path must actually zero the target sectors —
    /// previously it fell through to a no-op `Read` and silently left stale data.
    #[test]
    #[allow(clippy::cast_possible_wrap)] // pread-return comparison on a small test buffer
    fn zero_ranges_zeroes_backing_file() {
        use std::io::Write;
        use std::os::unix::io::AsRawFd;

        let mut temp = tempfile::NamedTempFile::new().unwrap();
        temp.write_all(&vec![0xCDu8; 16 * 1024]).unwrap();
        temp.as_file().sync_all().unwrap();
        let fd = temp.as_file().as_raw_fd();

        // One write-zeroes entry for sectors [0, 16) — the first 8 KiB.
        let mut mem = vec![0u8; 4096];
        mem[0..8].copy_from_slice(&0u64.to_le_bytes()); // sector
        mem[8..12].copy_from_slice(&16u32.to_le_bytes()); // num_sectors (8 KiB)
        mem[12..16].copy_from_slice(&0u32.to_le_bytes()); // flags
        // SAFETY: `mem` outlives `gm`; gpa_base 0 means gpa == buffer offset.
        let gm = unsafe { GuestMemWriter::new(mem.as_mut_ptr(), mem.len(), 0) };
        let buffers = vec![(0u64, 16u32, false), (16u64, 1u32, true)];

        assert_eq!(zero_ranges(&gm, fd, 512, 32, &buffers), 0);
        temp.as_file().sync_all().unwrap();

        // The first 8 KiB now reads back as zeros; the rest is untouched.
        let mut buf = vec![0xFFu8; 8 * 1024];
        // SAFETY: reading our own file into a sized buffer.
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        assert_eq!(n, buf.len() as isize);
        assert!(
            buf.iter().all(|&b| b == 0),
            "write_zeroes range must read as zeros"
        );

        let mut rest = [0xFFu8; 512];
        // SAFETY: reading our own file into a sized buffer.
        let n = unsafe { libc::pread(fd, rest.as_mut_ptr().cast(), rest.len(), 8 * 1024) };
        assert_eq!(n, 512);
        assert!(
            rest.iter().all(|&b| b == 0xCD),
            "data past the range is intact"
        );
    }

    #[test]
    fn range_parser_concatenates_split_payload_descriptors() {
        let mut mem = vec![0u8; 4096];
        mem[0..8].copy_from_slice(&8u64.to_le_bytes());
        mem[8..12].copy_from_slice(&8u32.to_le_bytes());
        mem[12..16].copy_from_slice(&0u32.to_le_bytes());
        // SAFETY: `mem` outlives `gm`; gpa_base 0 means gpa == buffer offset.
        let gm = unsafe { GuestMemWriter::new(mem.as_mut_ptr(), mem.len(), 0) };

        let buffers = vec![
            (0u64, 8u32, false),
            (8u64, 8u32, false),
            (16u64, 1u32, true),
        ];
        let ranges = discard_byte_ranges(&gm, 512, 32, &buffers).unwrap();

        assert_eq!(ranges, vec![(4096, 8192)]);
    }

    #[test]
    fn write_zeroes_rejects_trailing_payload_bytes() {
        let mut mem = vec![0u8; 4096];
        mem[0..8].copy_from_slice(&0u64.to_le_bytes());
        mem[8..12].copy_from_slice(&8u32.to_le_bytes());
        mem[12..16].copy_from_slice(&0u32.to_le_bytes());
        // SAFETY: `mem` outlives `gm`; gpa_base 0 means gpa == buffer offset.
        let gm = unsafe { GuestMemWriter::new(mem.as_mut_ptr(), mem.len(), 0) };

        let buffers = vec![(0u64, 17u32, false), (17u64, 1u32, true)];

        assert!(write_zeroes_byte_ranges(&gm, 512, 32, &buffers).is_err());
    }

    #[test]
    fn write_zeroes_rejects_ranges_past_capacity() {
        let mut mem = vec![0u8; 4096];
        mem[0..8].copy_from_slice(&31u64.to_le_bytes());
        mem[8..12].copy_from_slice(&2u32.to_le_bytes());
        mem[12..16].copy_from_slice(&0u32.to_le_bytes());
        // SAFETY: `mem` outlives `gm`; gpa_base 0 means gpa == buffer offset.
        let gm = unsafe { GuestMemWriter::new(mem.as_mut_ptr(), mem.len(), 0) };

        let buffers = vec![(0u64, 16u32, false), (16u64, 1u32, true)];

        assert!(write_zeroes_byte_ranges(&gm, 512, 32, &buffers).is_err());
    }

    #[test]
    fn missing_status_descriptor_never_clobbers_gpa_zero() {
        let mut mem = vec![0xAAu8; 4096];
        let ctx = test_context(&mut mem, -1, 8);
        let chain = arcbox_virtio::DescChain {
            head_idx: 3,
            descriptors: [
                arcbox_virtio::VirtqDesc {
                    addr: 0x100,
                    len: 16,
                    flags: 1,
                    next: 1,
                },
                arcbox_virtio::VirtqDesc {
                    addr: 0x200,
                    len: 512,
                    flags: 0, // read-only data, no writable status descriptor!
                    next: 0,
                },
            ]
            .into_iter()
            .collect(),
        };
        let item = parse_chain(&ctx, &chain).unwrap();
        assert_eq!(item.status_gpa, None);
        let (head, used_len) = process_item(&ctx, &item);
        assert_eq!((head, used_len), (3, 0));
        assert_eq!(mem[0], 0xAA, "GPA 0 must remain untouched");
    }

    #[test]
    fn merged_data_and_status_descriptor_preserves_sector_alignment_and_rejects_overflow() {
        use std::io::Write;
        use std::os::unix::io::AsRawFd;

        let mut temp = tempfile::NamedTempFile::new().unwrap();
        temp.write_all(&vec![0x5Au8; 4096]).unwrap();
        temp.as_file().sync_all().unwrap();

        let mut mem = vec![0u8; 4096];
        // Header at 0x100: type = Read (0), sector = 0.
        let ctx = test_context(&mut mem, temp.as_file().as_raw_fd(), 8);
        let chain = arcbox_virtio::DescChain {
            head_idx: 1,
            descriptors: [
                arcbox_virtio::VirtqDesc {
                    addr: 0x100,
                    len: 16,
                    flags: 1,
                    next: 1,
                },
                arcbox_virtio::VirtqDesc {
                    addr: 0x200,
                    len: 513, // 512B sector + 1B trailing status in one writable desc
                    flags: 2,
                    next: 0,
                },
            ]
            .into_iter()
            .collect(),
        };
        mem[0x200 + 512] = 0xFF;
        let item = parse_chain(&ctx, &chain).unwrap();
        assert_eq!(item.status_gpa, Some(0x200 + 512));
        assert_eq!(item.total_data_len, 512);
        let (_, used_len) = process_item(&ctx, &item);
        assert_eq!(used_len, 513);
        assert!(mem[0x200..0x200 + 512].iter().all(|&b| b == 0x5A));
        assert_eq!(mem[0x200 + 512], 0);

        // Overflowing total_data_len across descriptors is rejected safely.
        let overflow_chain = arcbox_virtio::DescChain {
            head_idx: 2,
            descriptors: [
                arcbox_virtio::VirtqDesc {
                    addr: 0x100,
                    len: 16,
                    flags: 1,
                    next: 1,
                },
                arcbox_virtio::VirtqDesc {
                    addr: 0x200,
                    len: u32::MAX,
                    flags: 1,
                    next: 2,
                },
                arcbox_virtio::VirtqDesc {
                    addr: 0x300,
                    len: 1,
                    flags: 2,
                    next: 0,
                },
            ]
            .into_iter()
            .collect(),
        };
        assert!(parse_chain(&ctx, &overflow_chain).is_none());
    }

    #[test]
    fn write_and_read_chunk_past_iov_max() {
        use std::os::unix::io::AsRawFd;

        let segs = MAX_IOV_SEGMENTS + 26;
        let total_bytes = segs * 512;
        let temp = tempfile::NamedTempFile::new().unwrap();
        temp.as_file().set_len(total_bytes as u64).unwrap();

        let mut mem = vec![0u8; total_bytes * 2 + 16];
        for i in 0..segs {
            let start = i * 512;
            mem[start..start + 512].fill((i & 0xFF) as u8);
        }
        let ctx = test_context(
            &mut mem,
            temp.as_file().as_raw_fd(),
            (total_bytes / 512) as u64,
        );

        let write_bufs: Vec<(u64, u32, bool)> =
            (0..segs).map(|i| ((i * 512) as u64, 512, false)).collect();
        let w_item = work_item(
            BlkRequestType::Write,
            0,
            write_bufs,
            Some((total_bytes * 2) as u64),
        );
        assert_eq!(process_write(&ctx, &w_item), 0);

        let read_base = total_bytes;
        let read_bufs: Vec<(u64, u32, bool)> = (0..segs)
            .map(|i| ((read_base + i * 512) as u64, 512, true))
            .collect();
        let r_item = work_item(
            BlkRequestType::Read,
            0,
            read_bufs,
            Some((total_bytes * 2) as u64),
        );
        assert_eq!(process_read(&ctx, &r_item), 0);
        assert_eq!(
            &mem[..total_bytes],
            &mem[read_base..read_base + total_bytes]
        );
    }

    #[test]
    fn drain_queue_coalesces_batch_interrupt_and_flush_barrier_wakes() {
        use std::sync::atomic::AtomicUsize;

        // 1. Batch SPI coalescing: 4 unsupported requests in one avail batch -> 1 SPI.
        let mut mem = vec![0u8; 0x4000];
        let irq_fires = Arc::new(AtomicUsize::new(0));
        let irq_fires_cb = Arc::clone(&irq_fires);
        let mmio_state = Arc::new(RwLock::new(VirtioMmioState::new(2, 0)));
        {
            let mut s = mmio_state.write().unwrap();
            s.status = arcbox_virtio::DeviceStatus::DRIVER_OK;
            s.queue_desc[0] = 0x100;
            s.queue_driver[0] = 0x400;
            s.queue_device[0] = 0x800;
            s.queue_num[0] = 16;
            s.queue_ready[0] = true;
        }
        for req in 0..4u16 {
            let hdr_addr = 0x1000usize + usize::from(req) * 32;
            let status_addr = hdr_addr + 16;
            mem[hdr_addr..hdr_addr + 4].copy_from_slice(&99u32.to_le_bytes()); // Unsupported
            let d0 = 0x100 + usize::from(req) * 32;
            let d1 = d0 + 16;
            mem[d0..d0 + 8].copy_from_slice(&(hdr_addr as u64).to_le_bytes());
            mem[d0 + 8..d0 + 12].copy_from_slice(&16u32.to_le_bytes());
            mem[d0 + 12..d0 + 14].copy_from_slice(&1u16.to_le_bytes()); // NEXT
            mem[d0 + 14..d0 + 16].copy_from_slice(&(req * 2 + 1).to_le_bytes());
            mem[d1..d1 + 8].copy_from_slice(&(status_addr as u64).to_le_bytes());
            mem[d1 + 8..d1 + 12].copy_from_slice(&1u32.to_le_bytes());
            mem[d1 + 12..d1 + 14].copy_from_slice(&2u16.to_le_bytes()); // WRITE
            let avail_slot = 0x400 + 4 + usize::from(req) * 2;
            mem[avail_slot..avail_slot + 2].copy_from_slice(&(req * 2).to_le_bytes());
        }
        mem[0x402..0x404].copy_from_slice(&4u16.to_le_bytes()); // avail.idx = 4
        // used_event at avail + 4 + 2 * 16 = 0x424 -> 0 (wants interrupt on batch).
        mem[0x424..0x426].copy_from_slice(&0u16.to_le_bytes());

        let ctx = BlkWorkerContext {
            // SAFETY: `mem` outlives `ctx` and is not mutated concurrently.
            guest_mem: unsafe { GuestMemWriter::new(mem.as_mut_ptr(), mem.len(), 0) },
            raw_fd: -1,
            blk_size: 512,
            capacity_sectors: 8,
            read_only: false,
            device_id: "test".to_string(),
            mmio_state: Arc::clone(&mmio_state),
            completion: IoCompletion::new(
                mmio_state,
                32,
                Arc::new(move |_, level| {
                    if level {
                        irq_fires_cb.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(())
                }),
            ),
            running: Arc::new(AtomicBool::new(true)),
            flush_barrier: Arc::new(FlushBarrier::new()),
            queue_idx: 0,
        };
        drain_queue(&ctx);
        assert_eq!(u16::from_le_bytes([mem[0x802], mem[0x803]]), 4);
        assert_eq!(
            irq_fires.load(Ordering::SeqCst),
            1,
            "4 completions in one batch must coalesce into 1 SPI assertion"
        );

        // 2. FlushBarrier Condvar wakeup.
        let barrier = Arc::new(FlushBarrier::new());
        barrier.enter_io();
        let barrier_waiter = Arc::clone(&barrier);
        let waiter = std::thread::spawn(move || {
            barrier_waiter.wait_idle();
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(!waiter.is_finished());
        barrier.exit_io();
        waiter.join().unwrap();
    }
}
