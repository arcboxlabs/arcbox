//! Guest memory accessor for direct virtqueue manipulation.
//!
//! Provides safe-ish wrappers around a raw pointer into the guest RAM
//! mmap. All methods accept guest physical addresses (GPAs) and
//! translate them to host offsets by subtracting `gpa_base`.

use std::sync::atomic::{AtomicU16, Ordering, fence};

/// Raw pointer wrapper for guest physical memory access.
///
/// Backed by the VM-lifetime mmap of guest RAM, or by a mapping the writer
/// owns (see [`Self::with_owner`]). Device-owned descriptor
/// buffers are exclusive to the device per the VirtIO spec — the
/// guest will not touch them until the used ring advances.
///
/// All public methods accept guest physical addresses (GPAs) and translate
/// them to slice offsets by subtracting `gpa_base`.
pub struct GuestMemWriter {
    ptr: *mut u8,
    len: usize,
    /// GPA of the start of guest RAM. Subtracted from every GPA argument
    /// to obtain the host pointer offset within `ptr..ptr+len`.
    gpa_base: usize,
    /// Keeps the mapping behind `ptr` alive for as long as the writer.
    _owner: Option<Box<dyn Send + Sync>>,
}

// SAFETY: The pointer originates from a VM-lifetime mmap or one `_owner`
// keeps alive. The worker thread writes only to descriptor buffers
// (device-owned) and the used ring (with Release fences). No concurrent
// mutation from the guest is possible for device-owned buffers per the
// VirtIO spec.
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
        Self {
            ptr,
            len,
            gpa_base,
            _owner: None,
        }
    }

    /// Creates a writer that owns its mapping: `owner` is dropped (and may
    /// unmap) only when the writer is, so no clone of an `Arc` around it can
    /// outlive the memory it points into.
    ///
    /// # Safety
    /// `ptr` must be valid for `len` bytes until `owner` is dropped.
    pub unsafe fn with_owner(
        ptr: *mut u8,
        len: usize,
        gpa_base: usize,
        owner: impl Send + Sync + 'static,
    ) -> Self {
        Self {
            ptr,
            len,
            gpa_base,
            _owner: Some(Box::new(owner)),
        }
    }

    /// Translates a GPA to a host pointer offset, returning `None` if the
    /// GPA falls below `gpa_base` (invalid) or the range exceeds the
    /// mapped region.
    pub fn gpa_to_offset(&self, gpa: usize, access_len: usize) -> Option<usize> {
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
    #[allow(clippy::mut_from_ref)] // intentional: unsafe fn documents the aliasing contract
    pub unsafe fn slice_mut(&self, gpa: usize, len: usize) -> Option<&mut [u8]> {
        let off = self.gpa_to_offset(gpa, len)?;
        // SAFETY: `gpa_to_offset` validated bounds within the allocation.
        unsafe { Some(std::slice::from_raw_parts_mut(self.ptr.add(off), len)) }
    }

    /// Returns an immutable slice into guest memory at the given GPA range.
    pub fn slice(&self, gpa: usize, len: usize) -> Option<&[u8]> {
        let off = self.gpa_to_offset(gpa, len)?;
        // SAFETY: `gpa_to_offset` validated bounds within the allocation.
        unsafe { Some(std::slice::from_raw_parts(self.ptr.add(off), len)) }
    }

    /// Atomically loads a little-endian `u16` from the given GPA using `order`.
    ///
    /// Returns `None` on out-of-bounds access. Uses [`AtomicU16`] when the
    /// translated host address is 2-byte aligned (always true for
    /// VirtIO-spec-compliant rings) and falls back to volatile byte reads
    /// otherwise to avoid unaligned-atomic UB on adversarial guest GPAs.
    pub fn load_u16(&self, gpa: usize, order: Ordering) -> Option<u16> {
        let off = self.gpa_to_offset(gpa, 2)?;
        // SAFETY: `gpa_to_offset` verified `[off, off + 2)` lies within the
        // live guest RAM allocation.
        let p = unsafe { self.ptr.add(off) };
        if p.align_offset(std::mem::align_of::<AtomicU16>()) == 0 {
            #[allow(clippy::cast_ptr_alignment)]
            let atomic_ptr = p.cast::<u16>();
            // SAFETY: `align_offset == 0` verified 2-byte alignment and
            // `gpa_to_offset` verified 2 readable bytes of guest RAM;
            // `AtomicU16` has the same size and alignment as `u16`.
            let raw = unsafe { AtomicU16::from_ptr(atomic_ptr).load(order) };
            Some(u16::from_le(raw))
        } else {
            // SAFETY: `gpa_to_offset` verified both byte offsets are in bounds.
            let b0 = unsafe { std::ptr::read_volatile(p) };
            // SAFETY: `off + 1 < self.len`.
            let b1 = unsafe { std::ptr::read_volatile(p.add(1)) };
            if order != Ordering::Relaxed {
                fence(order);
            }
            Some(u16::from_le_bytes([b0, b1]))
        }
    }

    /// Atomically stores a little-endian `u16` to the given GPA using `order`.
    ///
    /// No-op on out-of-bounds access. Uses [`AtomicU16`] when the translated
    /// host address is 2-byte aligned and falls back to volatile byte writes
    /// otherwise to avoid unaligned-atomic UB on adversarial guest GPAs.
    pub fn store_u16(&self, gpa: usize, val: u16, order: Ordering) {
        let Some(off) = self.gpa_to_offset(gpa, 2) else {
            return;
        };
        // SAFETY: `gpa_to_offset` verified `[off, off + 2)` lies within the
        // live guest RAM allocation.
        let p = unsafe { self.ptr.add(off) };
        if p.align_offset(std::mem::align_of::<AtomicU16>()) == 0 {
            #[allow(clippy::cast_ptr_alignment)]
            let atomic_ptr = p.cast::<u16>();
            // SAFETY: `align_offset == 0` verified 2-byte alignment and
            // `gpa_to_offset` verified 2 writable bytes of guest RAM;
            // `AtomicU16` has the same size and alignment as `u16`.
            unsafe { AtomicU16::from_ptr(atomic_ptr).store(val.to_le(), order) };
        } else {
            if order != Ordering::Relaxed {
                fence(order);
            }
            let bytes = val.to_le_bytes();
            // SAFETY: `gpa_to_offset` verified both byte offsets are in bounds.
            unsafe {
                std::ptr::write_volatile(p, bytes[0]);
                std::ptr::write_volatile(p.add(1), bytes[1]);
            }
        }
    }

    /// Atomically reads a little-endian `u16` from the given GPA with
    /// `Acquire` ordering. Returns 0 on out-of-bounds access.
    pub fn read_u16(&self, gpa: usize) -> u16 {
        self.load_u16(gpa, Ordering::Acquire).unwrap_or(0)
    }

    /// Reads a little-endian `u32` from the given GPA. Returns 0 on
    /// out-of-bounds access.
    pub fn read_u32(&self, gpa: usize) -> u32 {
        match self.slice(gpa, 4) {
            Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            None => 0,
        }
    }

    /// Reads a little-endian `u64` from the given GPA. Returns 0 on
    /// out-of-bounds access.
    pub fn read_u64(&self, gpa: usize) -> u64 {
        match self.slice(gpa, 8) {
            Some(b) => u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            None => 0,
        }
    }

    /// Atomically writes a little-endian `u16` to the given GPA with
    /// `Release` ordering. No-op on out-of-bounds access.
    pub fn write_u16(&self, gpa: usize, val: u16) {
        self.store_u16(gpa, val, Ordering::Release);
    }

    /// Writes a little-endian `u32` to the given GPA. No-op on
    /// out-of-bounds access.
    pub fn write_u32(&self, gpa: usize, val: u32) {
        let Some(off) = self.gpa_to_offset(gpa, 4) else {
            return;
        };
        let bytes = val.to_le_bytes();
        // SAFETY: `gpa_to_offset` validated bounds within the allocation.
        unsafe {
            let p = self.ptr.add(off);
            *p = bytes[0];
            *p.add(1) = bytes[1];
            *p.add(2) = bytes[2];
            *p.add(3) = bytes[3];
        }
    }

    /// Writes a single byte to the given GPA. No-op on out-of-bounds
    /// access.
    pub fn write_byte(&self, gpa: usize, val: u8) {
        let Some(off) = self.gpa_to_offset(gpa, 1) else {
            return;
        };
        // SAFETY: `gpa_to_offset` validated bounds within the allocation.
        unsafe { *self.ptr.add(off) = val };
    }

    /// Returns the raw pointer to the start of guest memory.
    pub fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    /// Returns the total length (in bytes) of the guest memory region.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the guest memory region has zero length.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the GPA base address of the guest memory region.
    pub fn gpa_base(&self) -> usize {
        self.gpa_base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_u16_aligned_unaligned_and_oob() {
        let mut buf = vec![0u8; 16];
        let base = 0x1000usize;
        // SAFETY: `buf` outlives `writer` in this single-threaded test.
        let writer = unsafe { GuestMemWriter::new(buf.as_mut_ptr(), buf.len(), base) };

        // Aligned atomic round-trip (little-endian wire representation).
        writer.write_u16(base + 2, 0x1234);
        assert_eq!(writer.read_u16(base + 2), 0x1234);
        assert_eq!(writer.load_u16(base + 2, Ordering::Acquire), Some(0x1234));
        assert_eq!(&buf[2..4], &[0x34, 0x12]);

        // Unaligned (odd offset) falls back to volatile byte access without UB.
        writer.store_u16(base + 5, 0xABCD, Ordering::Release);
        assert_eq!(writer.load_u16(base + 5, Ordering::Acquire), Some(0xABCD));
        assert_eq!(&buf[5..7], &[0xCD, 0xAB]);

        // Out-of-bounds and near-usize::MAX GPAs fail safely.
        assert_eq!(writer.load_u16(base - 2, Ordering::Acquire), None);
        assert_eq!(writer.load_u16(base + 15, Ordering::Acquire), None);
        assert_eq!(writer.load_u16(usize::MAX, Ordering::Acquire), None);
        assert_eq!(writer.read_u16(base + 15), 0);
        writer.write_u16(base + 15, 0xFFFF);
        assert_eq!(buf[15], 0);
    }
}
