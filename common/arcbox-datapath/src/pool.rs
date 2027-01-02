//! Lazy zero-page packet buffer pool with configurable slot sizing.
//!
//! Buffers live in a single contiguous zero-initialized slab obtained via
//! [`std::alloc::alloc_zeroed`] using pointer-sized layout alignment so the
//! system allocator delegates directly to OS lazy zero pages (`calloc` /
//! kernel zero-fill VM) instead of touching every page in userspace. Slot
//! headers are initialized lazily on first checkout, keeping untouched slots
//! at zero dirty physical footprint.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::{Error, Result};

use super::ring::MpmcRing;
use super::{
    CACHE_LINE_SIZE, COMPACT_SMALL_POOL_CAPACITY, DEFAULT_POOL_CAPACITY, MAX_PACKET_SIZE,
    SMALL_PACKET_SIZE,
};
pub use crate::tiered::TieredPacketPool;

/// Rounds `n` up to a multiple of [`CACHE_LINE_SIZE`] (64 bytes).
#[inline]
const fn align_up_cache_line(n: usize) -> usize {
    (n + (CACHE_LINE_SIZE - 1)) & !(CACHE_LINE_SIZE - 1)
}

/// A single packet buffer slot header (64 bytes) followed in the pool slab by
/// its cache-line-aligned payload bytes (`2 KiB` or `64 KiB` tier).
#[repr(C, align(64))]
pub struct PacketBuffer {
    /// Pointer to this slot's payload region within the owning pool slab.
    data_ptr: *mut u8,
    /// Payload capacity in bytes (`SMALL_PACKET_SIZE` ..= `MAX_PACKET_SIZE`).
    cap: u32,
    /// Current data length.
    len: u32,
    /// Buffer index in the pool.
    index: u32,
    /// Reference count.
    refcount: AtomicU32,
}

// SAFETY: An allocated `PacketBuffer` has exclusive ownership of its disjoint
// payload region within the pool's slab for the duration of its checkout.
unsafe impl Send for PacketBuffer {}
// SAFETY: Shared references only read immutable metadata and payload bytes;
// reference count mutations use atomic operations.
unsafe impl Sync for PacketBuffer {}

impl PacketBuffer {
    /// Returns the buffer index.
    #[inline]
    #[must_use]
    pub const fn index(&self) -> u32 {
        self.index
    }

    /// Returns the maximum payload capacity of this buffer in bytes.
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.cap as usize
    }

    /// Returns the current data length.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Returns true if the buffer is empty.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Sets the data length, clamped to this buffer's capacity.
    #[inline]
    pub fn set_len(&mut self, len: usize) {
        self.len = len.min(self.cap as usize) as u32;
    }

    /// Returns the buffer data as a slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: Every allocated slot initializes `data_ptr` to `cap` valid
        // slab bytes, and `set_len` / `copy_from_slice` maintain `len <= cap`.
        unsafe { std::slice::from_raw_parts(self.data_ptr.cast_const(), self.len as usize) }
    }

    /// Returns the buffer data as a mutable slice.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` guarantees exclusive access to this slot's
        // payload region, and `len <= cap`.
        unsafe { std::slice::from_raw_parts_mut(self.data_ptr, self.len as usize) }
    }

    /// Returns the full buffer capacity.
    #[inline]
    #[must_use]
    pub fn as_full_slice(&self) -> &[u8] {
        // SAFETY: `data_ptr` points to `cap` valid bytes in the pool slab.
        unsafe { std::slice::from_raw_parts(self.data_ptr.cast_const(), self.cap as usize) }
    }

    /// Returns the full buffer as mutable.
    #[inline]
    #[must_use]
    pub fn as_full_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` guarantees exclusive access to `cap` slab bytes.
        unsafe { std::slice::from_raw_parts_mut(self.data_ptr, self.cap as usize) }
    }

    /// Returns a pointer to the buffer data.
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.data_ptr.cast_const()
    }

    /// Returns a mutable pointer to the buffer data.
    #[inline]
    #[must_use]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.data_ptr
    }

    /// Increments the reference count.
    #[inline]
    pub fn add_ref(&self) {
        self.refcount.fetch_add(1, Ordering::AcqRel);
    }

    /// Decrements the reference count and returns true if it reached zero.
    #[inline]
    pub fn release(&self) -> bool {
        self.refcount.fetch_sub(1, Ordering::AcqRel) == 1
    }

    /// Returns the current reference count.
    #[inline]
    #[must_use]
    pub fn refcount(&self) -> u32 {
        self.refcount.load(Ordering::Acquire)
    }

    /// Resets the buffer for reuse.
    #[inline]
    pub fn reset(&mut self) {
        self.len = 0;
        self.refcount.store(0, Ordering::Release);
    }

    /// Copies data into the buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the data exceeds this buffer's capacity.
    pub fn copy_from_slice(&mut self, data: &[u8]) -> Result<()> {
        let cap = self.cap as usize;
        if data.len() > cap {
            return Err(Error::PacketPool(format!(
                "data too large: {} > {}",
                data.len(),
                cap
            )));
        }
        self.as_full_mut_slice()[..data.len()].copy_from_slice(data);
        self.len = data.len() as u32;
        Ok(())
    }
}

#[allow(clippy::missing_fields_in_debug)] // data_ptr omitted intentionally (hot-path buffer)
impl std::fmt::Debug for PacketBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PacketBuffer")
            .field("cap", &self.cap)
            .field("len", &self.len)
            .field("index", &self.index)
            .field("refcount", &self.refcount.load(Ordering::Relaxed))
            .finish()
    }
}

/// Owned handle to a [`PacketBuffer`] allocated from a [`PacketPool`].
///
/// Provides `Deref`/`DerefMut` access to the underlying buffer and
/// automatically returns it to the pool on drop. Use [`into_index`](Self::into_index)
/// when the buffer must be handed off by index (e.g. to a ring buffer)
/// without triggering the auto-free.
pub struct PacketRef<'pool> {
    pool: &'pool PacketPool,
    idx: u32,
}

impl PacketRef<'_> {
    /// Returns the buffer's index in the pool.
    #[inline]
    #[must_use]
    pub fn index(&self) -> u32 {
        self.idx
    }

    /// Consumes the handle and returns the raw buffer index **without**
    /// freeing the buffer back to the pool.
    ///
    /// The caller is responsible for eventually freeing the buffer
    /// (e.g. via [`PacketPool::free_by_index`]).
    #[inline]
    #[must_use]
    pub fn into_index(self) -> u32 {
        let md = ManuallyDrop::new(self);
        md.idx
    }
}

impl Deref for PacketRef<'_> {
    type Target = PacketBuffer;

    #[inline]
    fn deref(&self) -> &PacketBuffer {
        // SAFETY: Dequeuing `self.idx` removed it from the free-list and
        // initialized its header; only one `PacketRef` exists per index.
        unsafe { &*self.pool.slot_ptr(self.idx) }
    }
}

impl DerefMut for PacketRef<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut PacketBuffer {
        // SAFETY: `&mut self` guarantees sole access to this `PacketRef`, and
        // `self.idx` is not on the free-list.
        unsafe { &mut *self.pool.slot_ptr(self.idx) }
    }
}

impl Drop for PacketRef<'_> {
    fn drop(&mut self) {
        // SAFETY: The buffer at `self.idx` belongs to `self.pool` and is
        // not on the free-list (guaranteed by the allocation protocol).
        unsafe { self.pool.free_by_index(self.idx) };
    }
}

impl std::fmt::Debug for PacketRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PacketRef")
            .field("idx", &self.idx)
            .field("buffer", &**self)
            .finish()
    }
}

/// Pre-allocated packet buffer pool backed by OS lazy zero pages.
///
/// Uses an [`MpmcRing`] of free indices for lock-free allocation and
/// deallocation. The backing slab is allocated once via [`alloc_zeroed`]
/// without writing to any slot upfront, so untouched buffers stay mapped to
/// the kernel zero page (`0 B` dirty physical memory).
pub struct PacketPool {
    /// Raw allocation base returned by `alloc_zeroed` (passed to `dealloc`).
    raw_ptr: NonNull<u8>,
    /// 64-byte-aligned start of slot 0 within `raw_ptr`.
    aligned_ptr: NonNull<u8>,
    /// Exact layout used to allocate `raw_ptr`.
    layout: Layout,
    /// Byte stride between consecutive slots (`64 + align_up_64(buffer_size)`).
    slot_stride: usize,
    /// Payload capacity per buffer in bytes.
    buffer_size: usize,
    /// Lock-free queue of free buffer indices (ABA-safe via Vyukov seq numbers).
    free_indices: MpmcRing<u32>,
    /// Total number of slots.
    capacity: usize,
}

impl PacketPool {
    /// Creates a new 64 KiB (`65,600 B` slot) packet pool with the specified capacity.
    ///
    /// # Errors
    ///
    /// Returns an error if virtual memory allocation fails or overflows.
    pub fn new(capacity: usize) -> Result<Self> {
        Self::with_buffer_size(capacity, MAX_PACKET_SIZE)
    }

    /// Creates a new 2 KiB (`SMALL_PACKET_SIZE`) standard-MTU packet pool.
    ///
    /// # Errors
    ///
    /// Returns an error if virtual memory allocation fails or overflows.
    pub fn new_small(capacity: usize) -> Result<Self> {
        Self::with_buffer_size(capacity, SMALL_PACKET_SIZE)
    }

    /// Creates a new 64 KiB (`MAX_PACKET_SIZE`, `65,600 B` slot) TSO/jumbo packet pool.
    ///
    /// # Errors
    ///
    /// Returns an error if virtual memory allocation fails or overflows.
    pub fn new_jumbo(capacity: usize) -> Result<Self> {
        Self::with_buffer_size(capacity, MAX_PACKET_SIZE)
    }

    /// Creates a compact 2 KiB packet pool sized for Sandbox processes.
    ///
    /// # Errors
    ///
    /// Returns an error if virtual memory allocation fails.
    pub fn compact() -> Result<Self> {
        Self::new_small(COMPACT_SMALL_POOL_CAPACITY)
    }

    /// Creates a new packet pool with explicit slot count and per-buffer payload size.
    ///
    /// `buffer_size` is clamped into `64..=MAX_PACKET_SIZE`.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested capacity overflows `u32` / `usize` or
    /// the OS allocator fails.
    pub fn with_buffer_size(capacity: usize, buffer_size: usize) -> Result<Self> {
        const _: () = assert!(std::mem::size_of::<PacketBuffer>() == CACHE_LINE_SIZE);
        const _: () = assert!(std::mem::align_of::<PacketBuffer>() == CACHE_LINE_SIZE);

        let capacity = capacity.max(1);
        if capacity > u32::MAX as usize {
            return Err(Error::PacketPool("pool capacity exceeds u32::MAX".into()));
        }
        let buffer_size = buffer_size.clamp(CACHE_LINE_SIZE, MAX_PACKET_SIZE);
        let slot_stride = CACHE_LINE_SIZE
            .checked_add(align_up_cache_line(buffer_size))
            .ok_or_else(|| Error::PacketPool("slot stride overflow".into()))?;
        let slab_bytes = capacity
            .checked_mul(slot_stride)
            .ok_or_else(|| Error::PacketPool("pool slab size overflow".into()))?;
        // Use pointer-sized layout alignment (`<= MIN_ALIGN` on all targets)
        // plus one cache line of padding so `System::alloc_zeroed` takes the
        // `calloc` OS lazy zero-page path instead of `posix_memalign` + memset.
        let alloc_bytes = slab_bytes
            .checked_add(CACHE_LINE_SIZE)
            .ok_or_else(|| Error::PacketPool("pool allocation size overflow".into()))?;
        let layout = Layout::from_size_align(alloc_bytes, std::mem::align_of::<usize>())
            .map_err(|e| Error::PacketPool(format!("invalid pool layout: {e}")))?;

        // SAFETY: `alloc_bytes > 0` because `capacity >= 1` and `slot_stride >= 128`.
        let raw = unsafe { alloc_zeroed(layout) };
        let raw_ptr =
            NonNull::new(raw).ok_or_else(|| Error::PacketPool("pool allocation failed".into()))?;
        let align_offset = raw_ptr.as_ptr().align_offset(CACHE_LINE_SIZE);
        if align_offset >= CACHE_LINE_SIZE {
            // SAFETY: `raw_ptr` was just allocated with `layout`.
            unsafe { dealloc(raw_ptr.as_ptr(), layout) };
            return Err(Error::PacketPool("failed to align pool slab".into()));
        }
        // SAFETY: `align_offset < CACHE_LINE_SIZE` and `alloc_bytes == slab_bytes + CACHE_LINE_SIZE`,
        // so `raw_ptr.add(align_offset)` is in-bounds and non-null with `slab_bytes` trailing room.
        let aligned_ptr = unsafe { NonNull::new_unchecked(raw_ptr.as_ptr().add(align_offset)) };

        let free_indices = MpmcRing::new(capacity);
        for i in 0..capacity {
            let _ = free_indices.enqueue(i as u32);
        }

        Ok(Self {
            raw_ptr,
            aligned_ptr,
            layout,
            slot_stride,
            buffer_size,
            free_indices,
            capacity,
        })
    }

    /// Creates a new pool with the default capacity.
    ///
    /// # Errors
    ///
    /// Returns an error if allocation fails.
    pub fn with_default_capacity() -> Result<Self> {
        Self::new(DEFAULT_POOL_CAPACITY)
    }

    /// Returns the pool capacity (slot count).
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the payload capacity of each buffer in bytes.
    #[inline]
    #[must_use]
    pub const fn buffer_size(&self) -> usize {
        self.buffer_size
    }

    /// Returns the total byte stride per slot (header + aligned payload).
    #[inline]
    #[must_use]
    pub const fn slot_stride(&self) -> usize {
        self.slot_stride
    }

    /// Returns the number of free buffers.
    #[inline]
    #[must_use]
    pub fn free_count(&self) -> usize {
        self.free_indices.len()
    }

    /// Returns the number of allocated buffers.
    #[inline]
    #[must_use]
    pub fn allocated_count(&self) -> usize {
        self.capacity - self.free_indices.len()
    }

    #[inline]
    #[allow(clippy::cast_ptr_alignment)] // `aligned_ptr` and `slot_stride` are both multiples of 64 bytes (`align_of::<PacketBuffer>()`).
    fn slot_ptr(&self, idx: u32) -> *mut PacketBuffer {
        debug_assert!((idx as usize) < self.capacity);
        // SAFETY: `idx < self.capacity` is required by all callers, and
        // `aligned_ptr` is 64-byte aligned with `capacity * slot_stride` valid bytes.
        unsafe {
            self.aligned_ptr
                .as_ptr()
                .add((idx as usize) * self.slot_stride)
                .cast::<PacketBuffer>()
        }
    }

    #[inline]
    unsafe fn claim_slot(&self, idx: u32) {
        let hdr = self.slot_ptr(idx);
        // SAFETY: Caller just dequeued `idx` from `free_indices`, guaranteeing
        // exclusive ownership of this slot. Lazy initialization touches only
        // slots that are actually checked out.
        unsafe {
            if (*hdr).data_ptr.is_null() {
                (*hdr).data_ptr = hdr.cast::<u8>().add(CACHE_LINE_SIZE);
                (*hdr).cap = self.buffer_size as u32;
                (*hdr).index = idx;
            }
            (*hdr).len = 0;
            (*hdr).refcount.store(1, Ordering::Release);
        }
    }

    /// Allocates a buffer from the pool.
    ///
    /// Returns `None` if the pool is empty. The returned [`PacketRef`]
    /// auto-frees the buffer on drop; use [`PacketRef::into_index`] to
    /// transfer ownership by index without auto-freeing.
    pub fn alloc(&self) -> Option<PacketRef<'_>> {
        let idx = self.free_indices.dequeue()?;
        // SAFETY: `idx` was dequeued from the free list, so no other thread owns it.
        unsafe { self.claim_slot(idx) };
        Some(PacketRef { pool: self, idx })
    }

    /// Allocates a buffer and returns its index.
    ///
    /// Returns `None` if the pool is empty.
    pub fn alloc_index(&self) -> Option<u32> {
        let idx = self.free_indices.dequeue()?;
        // SAFETY: `idx` was dequeued from the free list, so no other thread owns it.
        unsafe { self.claim_slot(idx) };
        Some(idx)
    }

    /// Allocates a buffer and initializes it with data.
    ///
    /// # Errors
    ///
    /// Returns an error if the pool is empty or data is too large.
    pub fn alloc_with_data(&self, data: &[u8]) -> Result<PacketRef<'_>> {
        let mut pkt = self
            .alloc()
            .ok_or_else(|| Error::PacketPool("pool exhausted".to_string()))?;
        pkt.copy_from_slice(data)?;
        Ok(pkt)
    }

    /// Returns a buffer to the pool.
    ///
    /// Prefer dropping a [`PacketRef`] or calling [`free_by_index`](Self::free_by_index)
    /// instead of using this method directly.
    ///
    /// # Safety
    ///
    /// The buffer must belong to this pool and not be in use elsewhere
    /// (no live [`PacketRef`] or `&mut PacketBuffer` for the same index).
    pub(crate) unsafe fn free(&self, buffer: &mut PacketBuffer) {
        let idx = buffer.index;
        debug_assert!((idx as usize) < self.capacity);
        buffer.reset();
        while self.free_indices.enqueue(idx).is_err() {
            std::hint::spin_loop();
        }
    }

    /// Returns a buffer to the pool by index.
    ///
    /// # Safety
    ///
    /// The buffer at this index must not be in use elsewhere.
    pub unsafe fn free_by_index(&self, idx: u32) {
        debug_assert!((idx as usize) < self.capacity);
        // SAFETY: Caller guarantees exclusive ownership of `idx`.
        let buffer = unsafe { &mut *self.slot_ptr(idx) };
        // SAFETY: Same precondition forwarded from caller.
        unsafe { self.free(buffer) };
    }

    /// Gets a buffer by index.
    ///
    /// # Safety
    ///
    /// The caller must ensure the buffer is allocated.
    #[must_use]
    pub unsafe fn get(&self, idx: u32) -> &PacketBuffer {
        let ptr = self.slot_ptr(idx);
        // SAFETY: Caller guarantees `idx` is currently allocated.
        unsafe {
            debug_assert!(!(*ptr).data_ptr.is_null(), "slot {idx} was never allocated");
            &*ptr
        }
    }

    /// Gets a mutable buffer by index.
    ///
    /// # Safety
    ///
    /// The caller must ensure the buffer is allocated, has exclusive access,
    /// **and no [`PacketRef`] exists for the same index**. Violating this
    /// creates aliasing `&mut` references, which is instant UB.
    #[must_use]
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get_mut(&self, idx: u32) -> &mut PacketBuffer {
        let ptr = self.slot_ptr(idx);
        // SAFETY: Caller guarantees exclusive ownership of allocated slot `idx`.
        unsafe {
            debug_assert!(!(*ptr).data_ptr.is_null(), "slot {idx} was never allocated");
            &mut *ptr
        }
    }

    /// Allocates multiple buffer indices at once.
    ///
    /// Returns the number of indices actually allocated.
    pub fn alloc_batch_indices(&self, out: &mut [u32]) -> usize {
        let mut count = 0;
        for slot in out.iter_mut() {
            if let Some(idx) = self.alloc_index() {
                *slot = idx;
                count += 1;
            } else {
                break;
            }
        }
        count
    }
}

impl Drop for PacketPool {
    fn drop(&mut self) {
        // SAFETY: `self.raw_ptr` was allocated via `alloc_zeroed` with
        // `self.layout`, and `&mut self` proves no `PacketRef<'_>` borrows
        // remain live.
        unsafe {
            dealloc(self.raw_ptr.as_ptr(), self.layout);
        }
    }
}

#[allow(clippy::missing_fields_in_debug)] // slab pointers omitted intentionally
impl std::fmt::Debug for PacketPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PacketPool")
            .field("capacity", &self.capacity)
            .field("buffer_size", &self.buffer_size)
            .field("slot_stride", &self.slot_stride)
            .field("free_count", &self.free_count())
            .field("allocated_count", &self.allocated_count())
            .finish()
    }
}

// SAFETY: `PacketPool` synchronizes slot ownership through the lock-free
// `MpmcRing` and per-slot atomics, and frees the backing slab only on `Drop`.
unsafe impl Send for PacketPool {}
// SAFETY: Concurrent `alloc` / `free_by_index` calls touch disjoint slots
// arbitrated by `MpmcRing`.
unsafe impl Sync for PacketPool {}

// Compile-time assertion: PacketRef must be Send (buffers are handed off
// between threads via ring buffers) and need not be Sync (no shared access).
#[allow(dead_code)]
const _ASSERT_PACKET_REF_SEND: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<PacketRef<'_>>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_buffer_size() {
        // Buffer header should be cache-line sized and aligned.
        assert_eq!(std::mem::align_of::<PacketBuffer>(), 64);
        assert_eq!(std::mem::size_of::<PacketBuffer>(), 64);
    }

    #[test]
    fn test_lazy_zero_page_tiers_and_compact_preset() {
        let small = PacketPool::compact().unwrap();
        assert_eq!(small.capacity(), COMPACT_SMALL_POOL_CAPACITY);
        assert_eq!(small.buffer_size(), SMALL_PACKET_SIZE);
        assert_eq!(small.slot_stride(), 2112);

        let jumbo = PacketPool::new_jumbo(4096).unwrap();
        assert_eq!(jumbo.buffer_size(), MAX_PACKET_SIZE);
        assert_eq!(jumbo.slot_stride(), 65_600);
        let pkt = jumbo.alloc().unwrap();
        assert!(pkt.as_full_slice().iter().all(|&b| b == 0));
    }

    #[test]
    fn test_pool_creation() {
        let pool = PacketPool::new(100).unwrap();
        assert_eq!(pool.capacity(), 100);
        assert_eq!(pool.free_count(), 100);
        assert_eq!(pool.allocated_count(), 0);
    }

    #[test]
    fn test_pool_alloc_drop() {
        let pool = PacketPool::new(10).unwrap();

        // Allocate a buffer.
        let buf = pool.alloc().unwrap();
        assert_eq!(buf.refcount(), 1);
        assert_eq!(pool.free_count(), 9);
        assert_eq!(pool.allocated_count(), 1);

        // Drop auto-frees the buffer back to the pool.
        drop(buf);
        assert_eq!(pool.free_count(), 10);
        assert_eq!(pool.allocated_count(), 0);

        // The buffer should be reusable (FIFO — not necessarily the same index).
        let buf2 = pool.alloc().unwrap();
        assert!(buf2.index() < 10);
    }

    #[test]
    fn test_packet_ref_into_index() {
        let pool = PacketPool::new(4).unwrap();

        let buf = pool.alloc().unwrap();
        let idx = buf.index();

        // into_index consumes the ref without freeing.
        let extracted = buf.into_index();
        assert_eq!(extracted, idx);
        // Buffer is still allocated (not returned to pool).
        assert_eq!(pool.free_count(), 3);

        // Manual free via index.
        unsafe { pool.free_by_index(extracted) };
        assert_eq!(pool.free_count(), 4);
    }

    #[test]
    fn test_pool_exhaustion() {
        let pool = PacketPool::new(2).unwrap();

        let _buf1 = pool.alloc().unwrap();
        let _buf2 = pool.alloc().unwrap();

        // Pool should be exhausted
        assert!(pool.alloc().is_none());
        assert_eq!(pool.free_count(), 0);
    }

    #[test]
    fn test_buffer_copy() {
        let pool = PacketPool::new(1).unwrap();
        let mut buf = pool.alloc().unwrap();

        let data = [1u8, 2, 3, 4, 5];
        buf.copy_from_slice(&data).unwrap();

        assert_eq!(buf.len(), 5);
        assert_eq!(buf.as_slice(), &data);
    }

    #[test]
    fn test_alloc_with_data() {
        let pool = PacketPool::new(1).unwrap();
        let data = [0xAB; 100];

        let buf = pool.alloc_with_data(&data).unwrap();
        assert_eq!(buf.len(), 100);
        assert_eq!(buf.as_slice(), &data);
    }

    #[test]
    fn test_batch_alloc_indices() {
        let pool = PacketPool::new(5).unwrap();
        let mut indices = [0u32; 10];

        let count = pool.alloc_batch_indices(&mut indices);
        assert_eq!(count, 5);
        assert_eq!(pool.free_count(), 0);

        // First 5 should be valid indices (0-4)
        for idx in &indices[..5] {
            assert!(*idx < 5);
        }
    }

    #[test]
    fn test_concurrent_alloc_drop() {
        use std::sync::Arc;

        let pool = Arc::new(PacketPool::new(64).unwrap());
        let iterations = 1000;
        let threads = 4;

        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    for _ in 0..iterations {
                        // Allocate a buffer, write to it, then drop (auto-free).
                        if let Some(mut pkt) = pool.alloc() {
                            pkt.set_len(4);
                            pkt.as_full_mut_slice()[..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
                            assert_eq!(pkt.as_slice(), &[0xDE, 0xAD, 0xBE, 0xEF]);
                            // pkt dropped here — returned to pool
                        }
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        // All buffers should be returned to the pool.
        assert_eq!(pool.free_count(), 64);
        assert_eq!(pool.allocated_count(), 0);
    }

    #[test]
    fn test_concurrent_alloc_into_index_free() {
        use std::sync::Arc;

        let pool = Arc::new(PacketPool::new(32).unwrap());
        let iterations = 500;
        let threads = 4;

        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    for _ in 0..iterations {
                        if let Some(pkt) = pool.alloc() {
                            // Simulate ring buffer handoff: into_index, then manual free.
                            let idx = pkt.into_index();
                            assert!(idx < 32);
                            unsafe { pool.free_by_index(idx) };
                        }
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(pool.free_count(), 32);
    }
}
