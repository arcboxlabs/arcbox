//! VirtIO traditional memory balloon device (virtio-balloon).
//!
//! Implements the traditional-balloon subset of VirtIO 1.2 §5.5:
//!
//! - Two virtqueues: `inflateq` (0) and `deflateq` (1).
//! - Feature bit `VIRTIO_BALLOON_F_DEFLATE_ON_OOM` (bit 2) — the guest may
//!   reclaim balloon pages on OOM without host permission. Safe for us
//!   because releasing never removes the guest-visible mapping (see
//!   [`release`]); a reclaimed page re-faults, zero-filled or with its old
//!   contents, matching the balloon contract either way.
//! - Two config-space fields: `num_pages` (host → guest target, read-only
//!   from the guest) and `actual` (guest → host current, written by the
//!   guest as pages are inflated/deflated).
//! - Free page reporting (`VIRTIO_BALLOON_F_REPORTING`, bit 5) — the guest
//!   kernel periodically hands batches of currently-free pages to the host
//!   on `reporting_vq` (transport index computed from the negotiated
//!   feature set — see [`reporting_queue_index`]); the host releases the
//!   ranges and completes the buffers. Combined with `DEFLATE_ON_OOM` this
//!   lets the guest kernel self-manage: idle memory drains back to the host
//!   continuously with no balloon-target policy at all. The ranges arrive
//!   at `page_reporting_order` granularity — the pageblock order, 2 MiB
//!   for a 4 KiB-page arm64 guest with THP — so they cover whole host
//!   pages.
//!
//! Not implemented (all optional per spec):
//! - Stats virtqueue (`VIRTIO_BALLOON_F_STATS_VQ`)
//! - Free-page hinting (`VIRTIO_BALLOON_F_FREE_PAGE_HINT` — the migration
//!   aid, distinct from reporting)
//! - Page poisoning
//!
//! ## Releasing pages
//!
//! Both paths hand host-page-aligned ranges to a [`PageReleaser`]
//! ([`release`] has the alignment rules). The default,
//! [`MadviseReleaser`], is `madvise(MADV_DONTNEED)`: real reclaim on Linux
//! hosts, inert on Darwin, where a VMM that maps guest RAM through a
//! stage-2 table must release through that table instead and installs its
//! own releaser with [`VirtioBalloon::with_releaser`].
//!
//! ## Inflate semantics
//!
//! When the guest inflates the balloon, it writes a descriptor chain
//! containing `u32` PFNs (4 KiB granularity) into the inflate queue. The
//! PFNs are coalesced into runs and every whole host page inside a run is
//! released. Guest pages that do not fill a host page stay billed: the
//! guest allocates balloon pages one at a time, so on a 16 KiB-page host
//! inflation reclaims only the runs that happen to be contiguous —
//! reporting, not inflation, is the path that returns memory in bulk.
//!
//! ## Deflate semantics
//!
//! Deflate requests are no-ops on our side: the mapping was never removed,
//! so the pages re-fault on guest access. We still consume the descriptors
//! and write the used ring so the guest's queue does not stall.

mod release;

pub use release::{GuestRam, MadviseReleaser, PageReleaser};

use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};

use arcbox_virtio_core::{QueueConfig, VirtioDevice, VirtioDeviceId, virtio_bindings};

/// VIRTIO balloon feature: guest may deflate on its own OOM.
const VIRTIO_BALLOON_F_DEFLATE_ON_OOM: u64 = 1 << 2;

/// VIRTIO balloon feature: free page reporting virtqueue.
const VIRTIO_BALLOON_F_REPORTING: u64 = 1 << 5;

/// Inflate queue index.
const QUEUE_INFLATE: u16 = 0;
/// Deflate queue index.
const QUEUE_DEFLATE: u16 = 1;
/// Stats virtqueue feature bit — not advertised, but its bit position
/// participates in [`reporting_queue_index`].
const VIRTIO_BALLOON_F_STATS_VQ: u64 = 1 << 1;
/// Free-page-hinting feature bit — not advertised; see above.
const VIRTIO_BALLOON_F_FREE_PAGE_HINT: u64 = 1 << 3;

/// Transport-level index of the reporting queue for a negotiated feature
/// set.
///
/// The driver-side `VIRTIO_BALLOON_VQ_*` enum is only an array position:
/// the MMIO transport numbers queues *densely* over the virtqueues that
/// actually exist (`vm_find_vqs` skips NULL-named entries without
/// consuming an index). With neither stats nor free-page hinting
/// negotiated, reporting is queue 2, right after inflate/deflate.
const fn reporting_queue_index(features: u64) -> u16 {
    let mut idx = 2;
    if features & VIRTIO_BALLOON_F_STATS_VQ != 0 {
        idx += 1;
    }
    if features & VIRTIO_BALLOON_F_FREE_PAGE_HINT != 0 {
        idx += 1;
    }
    idx
}

/// Traditional-balloon page size — fixed 4 KiB per spec §5.5.6.
const BALLOON_PFN_SHIFT: u32 = 12;
const BALLOON_PAGE_SIZE: u64 = 1 << BALLOON_PFN_SHIFT;

/// Traditional VirtIO memory balloon device.
///
/// Host-side knobs live in atomics so callers outside the vCPU thread
/// (e.g. the daemon's idle monitor) can adjust `num_pages` without
/// taking a lock. The queue processing itself runs on the vCPU thread
/// via [`VirtioDevice::process_queue`].
pub struct VirtioBalloon {
    /// How released ranges reach the host.
    releaser: Box<dyn PageReleaser>,
    /// Negotiated features. Starts as advertised features; narrowed by
    /// `ack_features`.
    features: u64,
    /// Whether the guest driver has signalled `DRIVER_OK`.
    active: bool,
    /// Host-requested target in 4 KiB pages. Set by
    /// [`Self::set_num_pages`]; read by guest via config space.
    num_pages: AtomicU32,
    /// Guest-reported current inflated count in 4 KiB pages. Written by
    /// the guest via config-space writes at offset 4..8.
    actual: AtomicU32,
    /// Advisory counter of total 4 KiB guest pages released to the host
    /// since the device was created. Purely observational.
    inflated_total: AtomicU32,
    /// Lightweight bump counter to flag config-space updates to the
    /// MMIO transport. The transport queries this to know when to
    /// increment `VIRTIO_MMIO_CONFIG_GENERATION`.
    config_generation: AtomicU16,
}

impl VirtioBalloon {
    /// VirtIO 1.0 feature — required.
    pub const FEATURE_VERSION_1: u64 = 1 << virtio_bindings::virtio_config::VIRTIO_F_VERSION_1;
    /// Maximum per-chain PFN payload size (`1 MiB`, 262,144 PFNs = 1 GiB per chain).
    /// Bounds host allocation on inflate/deflate descriptor chains.
    pub const MAX_PFN_CHAIN_BYTES: usize = 1024 * 1024;

    /// Creates a new balloon device in the reset state, releasing pages
    /// with [`MadviseReleaser`].
    ///
    /// Advertises `VIRTIO_F_VERSION_1`, `VIRTIO_BALLOON_F_DEFLATE_ON_OOM`
    /// and `VIRTIO_BALLOON_F_REPORTING`.
    pub fn new() -> Self {
        Self::with_releaser(Box::new(MadviseReleaser))
    }

    /// Creates a new balloon device in the reset state that returns pages
    /// to the host through `releaser`.
    pub fn with_releaser(releaser: Box<dyn PageReleaser>) -> Self {
        Self {
            releaser,
            features: Self::FEATURE_VERSION_1
                | VIRTIO_BALLOON_F_DEFLATE_ON_OOM
                | VIRTIO_BALLOON_F_REPORTING,
            active: false,
            num_pages: AtomicU32::new(0),
            actual: AtomicU32::new(0),
            inflated_total: AtomicU32::new(0),
            config_generation: AtomicU16::new(0),
        }
    }

    /// Sets the target balloon size, in 4 KiB pages. The guest observes
    /// this via config-space reads and asynchronously inflates or
    /// deflates toward it.
    pub fn set_num_pages(&self, pages: u32) {
        self.num_pages.store(pages, Ordering::Release);
        self.config_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Returns the host-requested target in pages.
    pub fn num_pages(&self) -> u32 {
        self.num_pages.load(Ordering::Acquire)
    }

    /// Returns the guest-reported current inflation in pages.
    pub fn actual(&self) -> u32 {
        self.actual.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of 4 KiB guest pages released to the
    /// host since this device was created.
    pub fn inflated_total(&self) -> u32 {
        self.inflated_total.load(Ordering::Acquire)
    }
}

impl Default for VirtioBalloon {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioDevice for VirtioBalloon {
    fn device_id(&self) -> VirtioDeviceId {
        VirtioDeviceId::Balloon
    }

    fn features(&self) -> u64 {
        self.features
    }

    fn ack_features(&mut self, features: u64) {
        self.features &= features;
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // Config layout per VirtIO 1.2 §5.5.4:
        //   offset 0..4   num_pages (u32 LE) — RO from guest
        //   offset 4..8   actual    (u32 LE) — written by guest
        let mut buf = [0u8; 8];
        buf[0..4].copy_from_slice(&self.num_pages.load(Ordering::Acquire).to_le_bytes());
        buf[4..8].copy_from_slice(&self.actual.load(Ordering::Acquire).to_le_bytes());
        let off = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            let idx = off + i;
            *b = if idx < buf.len() { buf[idx] } else { 0 };
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        // Only `actual` (offset 4..8) is writable by the guest.
        // Build the new 4-byte value atomically by merging the write
        // into the current stored bytes.
        let end = offset + data.len() as u64;
        if end <= 4 || offset >= 8 {
            return;
        }
        let mut bytes = self.actual.load(Ordering::Acquire).to_le_bytes();
        for (i, b) in data.iter().enumerate() {
            let abs = offset + i as u64;
            if (4..8).contains(&abs) {
                bytes[(abs - 4) as usize] = *b;
            }
        }
        self.actual
            .store(u32::from_le_bytes(bytes), Ordering::Release);
    }

    /// `num_pages` and `actual`: the target the host set and the inflation
    /// the guest reported, which the guest's balloon driver keeps working
    /// from.
    fn save_config(&self) -> Vec<u8> {
        let mut config = vec![0; 8];
        self.read_config(0, &mut config);
        config
    }

    fn load_config(&mut self, config: &[u8]) -> arcbox_virtio_core::Result<()> {
        if config.len() != 8 {
            return Err(arcbox_virtio_core::VirtioError::InvalidOperation(format!(
                "virtio-balloon configuration is 8 bytes, got {}",
                config.len()
            )));
        }
        let word =
            |i: usize| u32::from_le_bytes([config[i], config[i + 1], config[i + 2], config[i + 3]]);
        self.num_pages.store(word(0), Ordering::Release);
        self.actual.store(word(4), Ordering::Release);
        Ok(())
    }

    fn activate(&mut self) -> arcbox_virtio_core::Result<()> {
        self.active = true;
        tracing::info!("virtio-balloon activated");
        Ok(())
    }

    fn reset(&mut self) {
        self.active = false;
        self.num_pages.store(0, Ordering::Release);
        self.actual.store(0, Ordering::Release);
    }

    fn process_queue(
        &mut self,
        queue_idx: u16,
        memory: &arcbox_virtio_core::GuestMemWriter,
        queue_config: &QueueConfig,
    ) -> arcbox_virtio_core::Result<Vec<(u16, u32)>> {
        if !queue_config.ready || queue_config.size == 0 {
            return Ok(Vec::new());
        }
        let reporting_negotiated = self.features & VIRTIO_BALLOON_F_REPORTING != 0;
        let queue_reporting = reporting_queue_index(self.features);
        let known = queue_idx == QUEUE_INFLATE
            || queue_idx == QUEUE_DEFLATE
            || (queue_idx == queue_reporting && reporting_negotiated);
        if !known {
            return Ok(Vec::new());
        }

        let mut queue =
            arcbox_virtio_core::SplitQueue::from_borrowed(memory, queue_idx, queue_config, false);
        // Every chain taken below is returned before this call ends, so the
        // avail cursor is the guest's used.idx. Deriving it keeps the device
        // free of queue state a checkpoint would have to carry.
        queue.set_last_avail_idx(queue.used_idx());
        let ram = GuestRam {
            base: queue.mem().ptr(),
            len: queue.mem().len(),
            gpa_base: queue_config.gpa_base,
        };

        let mut completions = Vec::new();
        while let Some(chain) = queue.pop_avail() {
            if queue_idx == QUEUE_INFLATE || queue_idx == QUEUE_DEFLATE {
                let pfn_bytes_total = chain
                    .descriptors
                    .iter()
                    .filter(|d| !d.is_write())
                    .try_fold(0usize, |acc, d| acc.checked_add(d.len as usize));
                if pfn_bytes_total.is_none_or(|n| n > Self::MAX_PFN_CHAIN_BYTES) {
                    tracing::warn!(
                        "virtio-balloon: PFN chain {} exceeds max byte budget ({} bytes), skipping",
                        chain.head_idx,
                        Self::MAX_PFN_CHAIN_BYTES,
                    );
                    queue.push_used(chain.head_idx, 0);
                    completions.push((chain.head_idx, 0));
                    continue;
                }
            }

            let mut chain_pages_handled = 0u32;
            for desc in &chain.descriptors {
                match queue_idx {
                    // Each read-only descriptor carries a little-endian u32
                    // PFN array.
                    QUEUE_INFLATE if !desc.is_write() => {
                        // Copy the PFN bytes out before madvise so the
                        // immutable borrow on guest memory is released before
                        // we take the raw pointer.
                        let Some(buf) = queue.mem().slice(desc.addr as usize, desc.len as usize)
                        else {
                            continue;
                        };
                        let pfn_bytes = buf.to_vec();
                        chain_pages_handled += release_pfns(&*self.releaser, ram, &pfn_bytes);
                    }
                    // Reporting buffers ARE the free pages: each
                    // device-writable descriptor directly addresses a free
                    // range the guest promises not to touch until the chain
                    // completes. Release the backing and complete.
                    q if q == queue_reporting && desc.is_write() => {
                        chain_pages_handled +=
                            release_reported(&*self.releaser, ram, desc.addr, desc.len);
                    }
                    _ => {}
                }
            }
            // Balloon completions write 0 bytes (nothing is written into the
            // descriptor buffer). Deflate just completes the descriptor —
            // released pages re-fault naturally, so no explicit remap.
            queue.push_used(chain.head_idx, 0);
            completions.push((chain.head_idx, 0));
            if chain_pages_handled > 0 {
                self.inflated_total
                    .fetch_add(chain_pages_handled, Ordering::AcqRel);
            }
        }

        Ok(completions)
    }
}

/// Releases the guest pages named by a little-endian `u32` PFN array.
/// Returns the number of 4 KiB pages released. PFNs below the RAM base
/// are logged and skipped, runs that leave the mapping are refused by
/// [`release::release`] — a malicious or buggy guest cannot reach host
/// memory outside the guest RAM mapping.
fn release_pfns(releaser: &dyn PageReleaser, ram: GuestRam, buf: &[u8]) -> u32 {
    let mut released = 0u32;
    for run in release::pfn_runs(buf) {
        let Some(offset) = run.start.checked_sub(ram.gpa_base) else {
            tracing::warn!("virtio-balloon: PFN run {:#x} below ram base", run.start);
            continue;
        };
        let len = (run.end - run.start) as usize;
        released = released.saturating_add(release::release(releaser, ram, offset as usize, len));
    }
    released
}

/// Releases one guest-reported free range, returning the number of 4 KiB
/// pages released. The range is guest-controlled: it must be page-aligned,
/// non-empty, and fully inside the guest RAM mapping, or it is logged and
/// skipped.
fn release_reported(releaser: &dyn PageReleaser, ram: GuestRam, addr: u64, len: u32) -> u32 {
    let len = len as usize;
    let page_size = BALLOON_PAGE_SIZE as usize;
    if len == 0 || len % page_size != 0 || addr % BALLOON_PAGE_SIZE != 0 {
        tracing::warn!("virtio-balloon: misaligned reported range {addr:#x}+{len:#x}");
        return 0;
    }
    let Some(offset) = addr.checked_sub(ram.gpa_base) else {
        tracing::warn!("virtio-balloon: reported range {addr:#x} below ram base");
        return 0;
    };
    release::release(releaser, ram, offset as usize, len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_is_balloon() {
        assert_eq!(VirtioBalloon::new().device_id(), VirtioDeviceId::Balloon);
    }

    #[test]
    fn advertises_required_features() {
        let b = VirtioBalloon::new();
        assert!(b.features() & VirtioBalloon::FEATURE_VERSION_1 != 0);
        assert!(b.features() & VIRTIO_BALLOON_F_DEFLATE_ON_OOM != 0);
    }

    #[test]
    fn ack_features_narrows_advertised_set() {
        let mut b = VirtioBalloon::new();
        b.ack_features(VirtioBalloon::FEATURE_VERSION_1);
        assert_eq!(b.features(), VirtioBalloon::FEATURE_VERSION_1);
    }

    #[test]
    fn read_config_returns_num_pages_then_actual() {
        let b = VirtioBalloon::new();
        b.set_num_pages(0x1234);
        let mut out = [0u8; 8];
        b.read_config(0, &mut out);
        assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 0x1234);
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 0);
    }

    #[test]
    fn write_config_updates_only_actual_field() {
        let mut b = VirtioBalloon::new();
        b.set_num_pages(999);
        // Write 0x42 to offset 4 (lowest byte of `actual`).
        b.write_config(4, &[0x42, 0x00, 0x00, 0x00]);
        assert_eq!(b.actual(), 0x42);
        // num_pages must not be affected.
        assert_eq!(b.num_pages(), 999);
    }

    #[test]
    fn write_config_ignores_out_of_range_offset() {
        let mut b = VirtioBalloon::new();
        b.set_num_pages(5);
        b.write_config(0, &[0xAA; 4]);
        assert_eq!(b.num_pages(), 5);
        b.write_config(100, &[0xBB; 4]);
        assert_eq!(b.num_pages(), 5);
    }

    #[test]
    fn set_num_pages_bumps_config_generation() {
        let b = VirtioBalloon::new();
        let before = b.config_generation.load(Ordering::Acquire);
        b.set_num_pages(128);
        let after = b.config_generation.load(Ordering::Acquire);
        assert_eq!(after, before + 1);
    }

    #[test]
    fn reset_clears_state() {
        let mut b = VirtioBalloon::new();
        b.set_num_pages(42);
        b.write_config(4, &[7, 0, 0, 0]);
        b.activate().unwrap();
        b.reset();
        assert_eq!(b.num_pages(), 0);
        assert_eq!(b.actual(), 0);
        assert!(!b.active);
    }

    /// Page-aligned guest RAM for ring-level tests (madvise requires
    /// page alignment, which a plain `Vec` does not guarantee).
    struct TestRam {
        ptr: *mut u8,
        len: usize,
        gpa_base: u64,
    }

    // Ring layout within the test RAM (offsets from gpa_base). The rings
    // share the first 16 KiB so the data area starts on a host-page
    // boundary for any host page size up to 16 KiB.
    const DESC_OFF: u64 = 0x1000;
    const AVAIL_OFF: u64 = 0x2000;
    const USED_OFF: u64 = 0x3000;
    const DATA_OFF: u64 = 0x4000;
    const RING_SIZE: u16 = 8;

    impl TestRam {
        fn new(gpa_base: u64) -> Self {
            let len = 0x1_0000;
            // SAFETY: fresh anonymous private mapping owned by this struct.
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
            Self {
                ptr: ptr.cast(),
                len,
                gpa_base,
            }
        }

        fn slice(&mut self) -> &mut [u8] {
            // SAFETY: ptr/len describe the live private mapping above.
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }

        fn writer(&self) -> arcbox_virtio_core::GuestMemWriter {
            // SAFETY: ptr/len describe the live private mapping owned by TestRam.
            unsafe {
                arcbox_virtio_core::GuestMemWriter::new(self.ptr, self.len, self.gpa_base as usize)
            }
        }

        fn cfg(&self) -> QueueConfig {
            QueueConfig {
                desc_addr: self.gpa_base + DESC_OFF,
                avail_addr: self.gpa_base + AVAIL_OFF,
                used_addr: self.gpa_base + USED_OFF,
                size: RING_SIZE,
                ready: true,
                gpa_base: self.gpa_base,
            }
        }

        fn off(&self, gpa: u64) -> usize {
            (gpa - self.gpa_base) as usize
        }

        fn write_desc(&mut self, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
            let o = self.off(self.gpa_base + DESC_OFF) + usize::from(idx) * 16;
            let ram = self.slice();
            ram[o..o + 8].copy_from_slice(&addr.to_le_bytes());
            ram[o + 8..o + 12].copy_from_slice(&len.to_le_bytes());
            ram[o + 12..o + 14].copy_from_slice(&flags.to_le_bytes());
            ram[o + 14..o + 16].copy_from_slice(&next.to_le_bytes());
        }

        fn publish_avail(&mut self, pos: u16, head: u16) {
            let ao = self.off(self.gpa_base + AVAIL_OFF);
            let entry = ao + 4 + usize::from(pos % RING_SIZE) * 2;
            let ram = self.slice();
            ram[entry..entry + 2].copy_from_slice(&head.to_le_bytes());
            let idx = pos + 1;
            ram[ao + 2..ao + 4].copy_from_slice(&idx.to_le_bytes());
        }

        fn used_idx(&mut self) -> u16 {
            let uo = self.off(self.gpa_base + USED_OFF);
            let ram = self.slice();
            u16::from_le_bytes([ram[uo + 2], ram[uo + 3]])
        }
    }

    impl Drop for TestRam {
        fn drop(&mut self) {
            // SAFETY: mapping created in new() with this exact len.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }

    /// Device-writable descriptor flag (VIRTQ_DESC_F_WRITE).
    const F_WRITE: u16 = 2;

    const GPA_BASE: u64 = 0x4000_0000;

    fn reporting_device() -> VirtioBalloon {
        let mut b = VirtioBalloon::new();
        b.ack_features(b.features());
        b
    }

    /// The queue index the driver will use for reporting under this
    /// device's advertised feature set (no stats, no hinting → dense 2).
    const QUEUE_REPORTING: u16 = 2;

    #[test]
    fn reporting_queue_index_is_dense() {
        // Transport numbering skips queues whose features were not
        // negotiated (vm_find_vqs does not consume an index for them).
        assert_eq!(reporting_queue_index(VirtioBalloon::new().features()), 2);
        assert_eq!(
            reporting_queue_index(VIRTIO_BALLOON_F_REPORTING | VIRTIO_BALLOON_F_STATS_VQ),
            3
        );
        assert_eq!(
            reporting_queue_index(
                VIRTIO_BALLOON_F_REPORTING
                    | VIRTIO_BALLOON_F_STATS_VQ
                    | VIRTIO_BALLOON_F_FREE_PAGE_HINT
            ),
            4
        );
    }

    #[test]
    fn reporting_releases_valid_range_and_completes() {
        let mut ram = TestRam::new(GPA_BASE);
        let mut b = reporting_device();
        let cfg = ram.cfg();

        // One device-writable descriptor covering two whole host pages
        // (the data area starts host-page aligned; see TestRam).
        let host = release::host_page_size() as u32;
        ram.write_desc(0, GPA_BASE + DATA_OFF, 2 * host, F_WRITE, 0);
        ram.publish_avail(0, 0);

        let completions = b
            .process_queue(QUEUE_REPORTING, &ram.writer(), &cfg)
            .unwrap();
        assert_eq!(completions, vec![(0, 0)]);
        assert_eq!(ram.used_idx(), 1, "chain must be returned to the guest");
        assert_eq!(
            b.inflated_total(),
            2 * host / BALLOON_PAGE_SIZE as u32,
            "both host pages released"
        );
    }

    /// Records every `(gpa, len)` the device asks it to release.
    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<(u64, usize)>>);

    impl PageReleaser for std::sync::Arc<Recorder> {
        fn release(&self, _host: *mut u8, gpa: u64, len: usize) -> std::io::Result<()> {
            self.0.lock().unwrap().push((gpa, len));
            Ok(())
        }
    }

    #[test]
    fn reporting_hands_the_releaser_the_guest_address() {
        let mut ram = TestRam::new(GPA_BASE);
        let recorder = std::sync::Arc::new(Recorder::default());
        let mut b = VirtioBalloon::with_releaser(Box::new(std::sync::Arc::clone(&recorder)));
        b.ack_features(b.features());
        let cfg = ram.cfg();
        let host = release::host_page_size();
        ram.write_desc(0, GPA_BASE + DATA_OFF, host as u32, F_WRITE, 0);
        ram.publish_avail(0, 0);
        b.process_queue(QUEUE_REPORTING, &ram.writer(), &cfg)
            .unwrap();
        assert_eq!(
            *recorder.0.lock().unwrap(),
            vec![(GPA_BASE + DATA_OFF, host)]
        );
    }

    /// A device restored from a checkpoint is built fresh while the guest's
    /// rings carry on: it must start at the guest's used.idx, not replay
    /// the chains the checkpointed device already returned.
    #[test]
    fn a_fresh_device_resumes_at_the_guest_used_index() {
        let mut ram = TestRam::new(GPA_BASE);
        let cfg = ram.cfg();
        let host = release::host_page_size();
        let mut before = reporting_device();
        ram.write_desc(0, GPA_BASE + DATA_OFF, host as u32, F_WRITE, 0);
        ram.publish_avail(0, 0);
        before
            .process_queue(QUEUE_REPORTING, &ram.writer(), &cfg)
            .unwrap();

        let recorder = std::sync::Arc::new(Recorder::default());
        let mut after = VirtioBalloon::with_releaser(Box::new(std::sync::Arc::clone(&recorder)));
        after.ack_features(after.features());
        ram.write_desc(
            1,
            GPA_BASE + DATA_OFF + host as u64,
            host as u32,
            F_WRITE,
            0,
        );
        ram.publish_avail(1, 1);
        after
            .process_queue(QUEUE_REPORTING, &ram.writer(), &cfg)
            .unwrap();
        assert_eq!(
            *recorder.0.lock().unwrap(),
            vec![(GPA_BASE + DATA_OFF + host as u64, host)]
        );
        assert_eq!(ram.used_idx(), 2);
    }

    #[test]
    fn load_config_restores_target_and_inflation() {
        let mut saved = VirtioBalloon::new();
        saved.set_num_pages(0x1234);
        saved.write_config(4, &0x1200u32.to_le_bytes());

        let mut restored = VirtioBalloon::new();
        restored.load_config(&saved.save_config()).unwrap();
        assert_eq!((restored.num_pages(), restored.actual()), (0x1234, 0x1200));
        assert!(restored.load_config(&[0; 4]).is_err());
    }

    #[test]
    fn inflate_releases_coalesced_runs_and_completes() {
        let mut ram = TestRam::new(GPA_BASE);
        let mut b = reporting_device();
        let cfg = ram.cfg();

        // A PFN array naming every guest page of one host page, out of
        // order, plus a lone page beyond RAM that must be refused.
        let host = release::host_page_size() as u64;
        let first_pfn = (GPA_BASE + DATA_OFF) / BALLOON_PAGE_SIZE;
        let per_host = host / BALLOON_PAGE_SIZE;
        let mut pfns: Vec<u32> = (0..per_host)
            .rev()
            .map(|i| (first_pfn + i) as u32)
            .collect();
        pfns.push(((GPA_BASE + 0x10_0000) / BALLOON_PAGE_SIZE) as u32);
        let bytes: Vec<u8> = pfns.iter().flat_map(|p| p.to_le_bytes()).collect();
        let list_off = DATA_OFF + host; // keep the list out of the released page
        let o = ram.off(GPA_BASE + list_off);
        ram.slice()[o..o + bytes.len()].copy_from_slice(&bytes);
        ram.write_desc(0, GPA_BASE + list_off, bytes.len() as u32, 0, 0);
        ram.publish_avail(0, 0);

        let completions = b.process_queue(QUEUE_INFLATE, &ram.writer(), &cfg).unwrap();
        assert_eq!(completions, vec![(0, 0)]);
        assert_eq!(b.inflated_total() as u64, per_host, "exactly one host page");
    }

    #[test]
    fn reporting_rejects_hostile_ranges_but_completes_chains() {
        let mut ram = TestRam::new(GPA_BASE);
        let mut b = reporting_device();
        let cfg = ram.cfg();

        // Beyond RAM, misaligned, zero-length, address-overflow: all must be
        // skipped without touching host memory — and every chain must still
        // complete so the guest queue cannot wedge.
        ram.write_desc(
            0,
            GPA_BASE + 0x10_0000,
            BALLOON_PAGE_SIZE as u32,
            F_WRITE,
            0,
        );
        ram.write_desc(
            1,
            GPA_BASE + DATA_OFF + 3,
            BALLOON_PAGE_SIZE as u32,
            F_WRITE,
            0,
        );
        ram.write_desc(2, GPA_BASE + DATA_OFF, 0, F_WRITE, 0);
        ram.write_desc(3, u64::MAX - 0xFFF, BALLOON_PAGE_SIZE as u32, F_WRITE, 0);
        for (pos, head) in [(0u16, 0u16), (1, 1), (2, 2), (3, 3)] {
            ram.publish_avail(pos, head);
        }

        let completions = b
            .process_queue(QUEUE_REPORTING, &ram.writer(), &cfg)
            .unwrap();
        assert_eq!(completions.len(), 4, "all chains complete");
        assert_eq!(ram.used_idx(), 4);
        assert_eq!(b.inflated_total(), 0, "no hostile range may be released");
    }

    #[test]
    fn reporting_ignores_read_only_descriptors() {
        let mut ram = TestRam::new(GPA_BASE);
        let mut b = reporting_device();
        let cfg = ram.cfg();

        ram.write_desc(0, GPA_BASE + DATA_OFF, BALLOON_PAGE_SIZE as u32, 0, 0);
        ram.publish_avail(0, 0);

        let completions = b
            .process_queue(QUEUE_REPORTING, &ram.writer(), &cfg)
            .unwrap();
        assert_eq!(completions, vec![(0, 0)]);
        assert_eq!(b.inflated_total(), 0);
    }

    #[test]
    fn reporting_queue_inert_when_feature_not_negotiated() {
        let mut ram = TestRam::new(GPA_BASE);
        let mut b = VirtioBalloon::new();
        // Driver acks everything except reporting.
        b.ack_features(VirtioBalloon::FEATURE_VERSION_1 | VIRTIO_BALLOON_F_DEFLATE_ON_OOM);
        let cfg = ram.cfg();

        ram.write_desc(0, GPA_BASE + DATA_OFF, BALLOON_PAGE_SIZE as u32, F_WRITE, 0);
        ram.publish_avail(0, 0);

        let completions = b
            .process_queue(QUEUE_REPORTING, &ram.writer(), &cfg)
            .unwrap();
        assert!(completions.is_empty(), "unnegotiated queue must be inert");
        assert_eq!(ram.used_idx(), 0);
    }

    #[test]
    fn advertises_reporting_feature() {
        let b = VirtioBalloon::new();
        assert!(b.features() & VIRTIO_BALLOON_F_REPORTING != 0);
    }

    #[test]
    fn inflate_rejects_oversized_pfn_chain_while_completing_descriptor() {
        let mut ram = TestRam::new(GPA_BASE);
        let recorder = std::sync::Arc::new(Recorder::default());
        let mut b = VirtioBalloon::with_releaser(Box::new(std::sync::Arc::clone(&recorder)));
        b.ack_features(b.features());
        let cfg = ram.cfg();

        // Single read-only descriptor exceeding MAX_PFN_CHAIN_BYTES (1 MiB) and
        // a second chain overflowing usize/u32 addition across two descriptors.
        ram.write_desc(
            0,
            GPA_BASE + DATA_OFF,
            (VirtioBalloon::MAX_PFN_CHAIN_BYTES + 4) as u32,
            0,
            0,
        );
        ram.write_desc(1, GPA_BASE + DATA_OFF, u32::MAX, 1, 2); // F_NEXT = 1
        ram.write_desc(2, GPA_BASE + DATA_OFF, u32::MAX, 0, 0);
        ram.publish_avail(0, 0);
        ram.publish_avail(1, 1);

        let completions = b.process_queue(QUEUE_INFLATE, &ram.writer(), &cfg).unwrap();
        assert_eq!(completions, vec![(0, 0), (1, 0)]);
        assert_eq!(ram.used_idx(), 2);
        assert!(recorder.0.lock().unwrap().is_empty());
    }

    #[test]
    fn process_queue_returns_empty_when_queue_not_ready() {
        let mut b = VirtioBalloon::new();
        let mut ram = vec![0u8; 4096];
        // SAFETY: `ram` outlives `writer`.
        let writer =
            unsafe { arcbox_virtio_core::GuestMemWriter::new(ram.as_mut_ptr(), ram.len(), 0) };
        let qc = QueueConfig {
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            size: 0,
            ready: false,
            gpa_base: 0,
        };
        let c = b.process_queue(QUEUE_INFLATE, &writer, &qc).unwrap();
        assert_eq!(c, []);
    }

    #[test]
    fn process_queue_ignores_unknown_queue_index() {
        let mut b = VirtioBalloon::new();
        let mut ram = vec![0u8; 4096];
        // SAFETY: `ram` outlives `writer`.
        let writer =
            unsafe { arcbox_virtio_core::GuestMemWriter::new(ram.as_mut_ptr(), ram.len(), 0) };
        let qc = QueueConfig {
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            size: 8,
            ready: true,
            gpa_base: 0,
        };
        let c = b.process_queue(42, &writer, &qc).unwrap();
        assert_eq!(c, []);
    }
}
