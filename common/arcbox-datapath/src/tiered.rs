//! Two-tier packet buffer pool (`2 KiB` standard MTU + `64 KiB` TSO/jumbo).
//!
//! Standard Ethernet frames (`<= 2048 B`) are served from the `2 KiB` tier,
//! while oversized GSO/TSO and jumbo frames (`> 2048 B`, up to `65,535 B` in a
//! `65,600 B` cache-aligned slot) are served from the `64 KiB` tier. Because
//! both tiers use OS lazy zero-page backing, standard-MTU workloads never fault
//! pages in the `64 KiB` tier.

use std::sync::Arc;

use crate::error::Result;
use crate::pool::PacketPool;
use crate::{
    COMPACT_LARGE_POOL_CAPACITY, COMPACT_SMALL_POOL_CAPACITY, DEFAULT_LARGE_POOL_CAPACITY,
    DEFAULT_POOL_CAPACITY,
};

/// Two-tier packet pool pairing a `2 KiB` standard-MTU pool with a `64 KiB`
/// (`65,600 B` slot) TSO/jumbo pool.
#[derive(Debug, Clone)]
pub struct TieredPacketPool {
    small: Arc<PacketPool>,
    large: Arc<PacketPool>,
}

impl TieredPacketPool {
    /// Creates a two-tier pool with explicit `2 KiB` and `64 KiB` capacities.
    ///
    /// # Errors
    ///
    /// Returns an error if either tier's slab allocation fails.
    pub fn new(small_capacity: usize, large_capacity: usize) -> Result<Self> {
        Ok(Self {
            small: Arc::new(PacketPool::new_small(small_capacity)?),
            large: Arc::new(PacketPool::new_jumbo(large_capacity)?),
        })
    }

    /// Creates a two-tier pool using default VM datapath capacities.
    ///
    /// # Errors
    ///
    /// Returns an error if slab allocation fails.
    pub fn with_default_capacity() -> Result<Self> {
        Self::new(DEFAULT_POOL_CAPACITY, DEFAULT_LARGE_POOL_CAPACITY)
    }

    /// Creates a compact two-tier pool preset for Sandbox processes
    /// (`256` × `2 KiB` + `32` × `64 KiB`).
    ///
    /// # Errors
    ///
    /// Returns an error if slab allocation fails.
    pub fn compact() -> Result<Self> {
        Self::new(COMPACT_SMALL_POOL_CAPACITY, COMPACT_LARGE_POOL_CAPACITY)
    }

    /// Returns the `2 KiB` standard-MTU pool tier.
    #[inline]
    #[must_use]
    pub fn small(&self) -> &Arc<PacketPool> {
        &self.small
    }

    /// Returns the `64 KiB` (`65,600 B` slot) TSO/jumbo pool tier.
    #[inline]
    #[must_use]
    pub fn large(&self) -> &Arc<PacketPool> {
        &self.large
    }

    /// Selects the pool tier whose slot payload capacity fits `frame_len`.
    #[inline]
    #[must_use]
    pub fn select_tier(&self, frame_len: usize) -> &Arc<PacketPool> {
        if frame_len <= self.small.buffer_size() {
            &self.small
        } else {
            &self.large
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameBuf, MAX_PACKET_SIZE, SMALL_PACKET_SIZE};

    #[test]
    fn tiered_pool_routes_standard_and_jumbo_frames_to_distinct_tiers() {
        let pool = TieredPacketPool::compact().unwrap();
        assert_eq!(pool.small().buffer_size(), SMALL_PACKET_SIZE);
        assert_eq!(pool.small().slot_stride(), 2112);
        assert_eq!(pool.large().buffer_size(), MAX_PACKET_SIZE);
        assert_eq!(pool.large().slot_stride(), 65_600);
        assert_eq!(pool.small().capacity(), COMPACT_SMALL_POOL_CAPACITY);
        assert_eq!(pool.large().capacity(), COMPACT_LARGE_POOL_CAPACITY);

        let small_frame = FrameBuf::from_tiered_pool(&pool, &[0x11; 1514]);
        assert!(small_frame.is_pooled());
        assert_eq!(
            pool.small().allocated_count(),
            1,
            "standard MTU frame uses 2 KiB tier"
        );
        assert_eq!(
            pool.large().allocated_count(),
            0,
            "64 KiB tier remains untouched"
        );

        let boundary_frame = FrameBuf::from_tiered_pool(&pool, &[0x22; SMALL_PACKET_SIZE]);
        assert_eq!(pool.small().allocated_count(), 2);
        assert_eq!(pool.large().allocated_count(), 0);

        let jumbo_frame = FrameBuf::from_tiered_pool(&pool, &[0x33; SMALL_PACKET_SIZE + 1]);
        assert!(jumbo_frame.is_pooled());
        assert_eq!(pool.small().allocated_count(), 2);
        assert_eq!(
            pool.large().allocated_count(),
            1,
            "> 2 KiB frame uses 64 KiB tier"
        );

        drop(small_frame);
        drop(boundary_frame);
        drop(jumbo_frame);
        assert_eq!(pool.small().allocated_count(), 0);
        assert_eq!(pool.large().allocated_count(), 0);
    }

    #[test]
    fn large_lazy_zero_page_pool_allocates_and_drops_cleanly() {
        // 4096 * 65,600 B (~256.25 MiB virtual): lazy zero-page allocation
        // returns untouched zero-filled slots without eager userspace writes.
        let pool = PacketPool::new_jumbo(4096).unwrap();
        assert_eq!(pool.slot_stride(), 65_600);
        let pkt = pool.alloc().unwrap();
        assert!(pkt.as_full_slice().iter().all(|&b| b == 0));
        drop(pkt);
        assert_eq!(pool.free_count(), 4096);
    }
}
