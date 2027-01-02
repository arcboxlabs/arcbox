//! Guest memory writer, queue handles, and flush barrier for `blk_worker`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};

/// Safe wrapper around a raw guest memory pointer for the worker thread.
///
/// The pointer is valid for the lifetime of the VM. The worker only writes
/// to device-owned descriptor buffers and the used ring — regions that the
/// VirtIO spec guarantees the guest will not touch until completion.
///
/// All public methods accept guest physical addresses (GPAs) and translate
/// them to slice offsets by subtracting `gpa_base`.
pub struct GuestMemWriter {
    ptr: *mut u8,
    len: usize,
    /// GPA of the start of guest RAM. Subtracted from every GPA argument
    /// to obtain the host pointer offset within `ptr..ptr+len`.
    gpa_base: usize,
}

// SAFETY: The pointer originates from a VM-lifetime mmap. The worker
// thread writes only to descriptor buffers (device-owned) and the used
// ring (with Release fences). No concurrent mutation from the guest is
// possible for device-owned buffers per the VirtIO spec.
unsafe impl Send for GuestMemWriter {}
unsafe impl Sync for GuestMemWriter {}

impl GuestMemWriter {
    /// Creates a new writer from the DeviceManager's guest memory.
    ///
    /// `ptr` must point to the host mapping of guest RAM, which starts
    /// at GPA `gpa_base`. `len` is the size of that mapping in bytes.
    ///
    /// # Safety
    /// `ptr` must be valid for `len` bytes for the lifetime of the VM.
    pub unsafe fn new(ptr: *mut u8, len: usize, gpa_base: usize) -> Self {
        Self { ptr, len, gpa_base }
    }

    /// Translates a GPA to a host pointer offset, returning `None` if the
    /// GPA falls below `gpa_base` (invalid) or the range exceeds the
    /// mapped region.
    pub(super) fn gpa_to_offset(&self, gpa: usize, access_len: usize) -> Option<usize> {
        let off = gpa.checked_sub(self.gpa_base)?;
        let end = off.checked_add(access_len)?;
        if end > self.len {
            return None;
        }
        Some(off)
    }

    /// Returns a mutable slice into guest memory at the given GPA range.
    ///
    /// # Safety
    /// Caller must ensure no other reference (mutable or shared) to the
    /// same GPA range exists for the lifetime of the returned slice.
    /// In practice, VirtIO descriptor ownership guarantees this — each
    /// descriptor buffer is exclusive to the device that owns it.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn slice_mut(&self, gpa: usize, len: usize) -> Option<&mut [u8]> {
        let off = self.gpa_to_offset(gpa, len)?;
        // SAFETY: `gpa_to_offset` validated bounds within the allocation.
        unsafe { Some(std::slice::from_raw_parts_mut(self.ptr.add(off), len)) }
    }

    pub fn slice(&self, gpa: usize, len: usize) -> Option<&[u8]> {
        let off = self.gpa_to_offset(gpa, len)?;
        // SAFETY: `gpa_to_offset` validated bounds within the allocation.
        unsafe { Some(std::slice::from_raw_parts(self.ptr.add(off), len)) }
    }

    pub(super) fn write_byte(&self, gpa: usize, val: u8) {
        let Some(off) = self.gpa_to_offset(gpa, 1) else {
            return;
        };
        // SAFETY: `gpa_to_offset` validated bounds within the allocation.
        unsafe { *self.ptr.add(off) = val };
    }

    /// Raw host pointer to the start of the guest RAM mapping.
    pub(crate) fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    /// Total length of the guest RAM mapping in bytes.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// GPA that maps to the start of the host mapping.
    pub(crate) fn gpa_base(&self) -> usize {
        self.gpa_base
    }
}

/// Per-queue I/O worker handle.
pub struct BlkQueueWorker {
    /// Doorbell: the vCPU rings this (sends `()`) on QUEUE_NOTIFY to wake the
    /// owning worker. The worker — not the vCPU — consumes the avail ring,
    /// performs the I/O, and publishes completions, so a single thread owns the
    /// whole queue (the libkrun/virtio-queue model).
    pub doorbell: std::sync::mpsc::Sender<()>,
}

/// Per-block-device async I/O state. Holds one worker per queue.
pub struct BlkWorkerHandle {
    /// Workers indexed by queue_idx.
    pub queues: Vec<BlkQueueWorker>,
}

impl BlkWorkerHandle {
    /// Returns the worker for a given queue index, or None.
    pub fn get_queue(&self, queue_idx: u16) -> Option<&BlkQueueWorker> {
        self.queues.get(queue_idx as usize)
    }

    /// Rings the doorbell for `queue_idx`, waking the owning worker to drain the
    /// queue. Called by the vCPU on a QUEUE_NOTIFY MMIO exit; the worker does
    /// all ring work (avail-consume, I/O, completion, IRQ), so this never
    /// touches guest memory.
    pub fn ring(&self, queue_idx: u16) {
        if let Some(worker) = self.get_queue(queue_idx) {
            // Unbounded channel: send never blocks. A closed receiver means the
            // worker exited during teardown — nothing to wake.
            let _ = worker.doorbell.send(());
        }
    }
}

/// Shared flush barrier across all queues of a device.
///
/// Implements `VIRTIO_BLK_T_FLUSH` synchronization across multi-queue workers:
/// normal I/O enters/exits lock-free when no flush is waiting, while a flush
/// sleeps on a `Condvar` until `in_flight` drains to zero.
pub struct FlushBarrier {
    pub in_flight: AtomicU32,
    waiters: AtomicU32,
    wait_lock: Mutex<()>,
    cvar: Condvar,
}

impl Default for FlushBarrier {
    fn default() -> Self {
        Self {
            in_flight: AtomicU32::new(0),
            waiters: AtomicU32::new(0),
            wait_lock: Mutex::new(()),
            cvar: Condvar::new(),
        }
    }
}

impl FlushBarrier {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an in-flight mutating or read I/O operation.
    #[inline]
    pub fn enter_io(&self) {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
    }

    /// Completes an in-flight I/O operation, waking any sleeping flush worker
    /// when `in_flight` transitions from `1` to `0`.
    #[inline]
    pub fn exit_io(&self) {
        if self.in_flight.fetch_sub(1, Ordering::SeqCst) == 1
            && self.waiters.load(Ordering::SeqCst) > 0
        {
            let _guard = self
                .wait_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.cvar.notify_all();
        }
    }

    /// Sleeps until all currently in-flight I/O operations across queues finish.
    pub fn wait_idle(&self) {
        if self.in_flight.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut guard = self
            .wait_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.waiters.fetch_add(1, Ordering::SeqCst);
        while self.in_flight.load(Ordering::SeqCst) > 0 {
            guard = self
                .cvar
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        self.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}
