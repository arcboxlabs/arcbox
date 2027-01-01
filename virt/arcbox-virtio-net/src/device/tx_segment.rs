//! Zero-allocation TX batching (`sendmsg_x` via `BatchDgram`) for `VirtioNet`.

use std::os::unix::io::RawFd;

use arcbox_virtio_core::GuestMemWriter;

/// Maximum Ethernet frames coalesced into one `BatchDgram::send_batch` call.
pub(super) const TX_BATCH_CAP: usize = 64;

/// Pre-allocated arena size (256 KiB) for packets requiring checksum mutation
/// or multi-descriptor concatenation.
const TX_ARENA_CAPACITY: usize = 256 * 1024;

/// Reference to a ready-to-send Ethernet frame (without `VirtioNetHeader`).
#[derive(Clone, Copy)]
pub(super) enum FrameRef {
    /// Zero-copy slice directly inside guest RAM.
    Guest { gpa: usize, len: usize },
    /// Staged slice inside [`TxBatchScratch::arena`].
    Arena { offset: usize, len: usize },
}

/// Reusable per-device TX scratch and batching state.
pub(super) struct TxBatchScratch {
    #[cfg(target_os = "macos")]
    batch_dgram: arcbox_xnu_net::BatchDgram,
    pub arena: Vec<u8>,
    pub frames: Vec<FrameRef>,
    pub completions: Vec<(u16, u32)>,
}

impl TxBatchScratch {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            batch_dgram: arcbox_xnu_net::BatchDgram::new(),
            arena: Vec::with_capacity(TX_ARENA_CAPACITY),
            frames: Vec::with_capacity(TX_BATCH_CAP),
            completions: Vec::with_capacity(256),
        }
    }

    /// Reserves `needed` bytes in `arena` without reallocating, flushing the
    /// current batch first if `arena` does not have enough remaining room.
    pub fn ensure_arena_room(&mut self, host_fd: RawFd, mem: &GuestMemWriter, needed: usize) {
        if self.frames.len() >= TX_BATCH_CAP
            || self.arena.len().saturating_add(needed) > self.arena.capacity()
        {
            self.flush(host_fd, mem);
        }
    }

    /// Flushes all queued [`FrameRef`]s to `host_fd` via `BatchDgram::send_batch`
    /// (`sendmsg_x` on macOS) and resets `frames` and `arena`.
    pub fn flush(&mut self, host_fd: RawFd, mem: &GuestMemWriter) {
        if self.frames.is_empty() {
            self.arena.clear();
            return;
        }

        let mut slices: [&[u8]; TX_BATCH_CAP] = [&[]; TX_BATCH_CAP];
        let mut count = 0usize;
        for &fref in self.frames.iter().take(TX_BATCH_CAP) {
            let slice_opt = match fref {
                FrameRef::Guest { gpa, len } => mem.slice(gpa, len),
                FrameRef::Arena { offset, len } => self.arena.get(offset..offset + len),
            };
            if let Some(s) = slice_opt
                && !s.is_empty()
            {
                slices[count] = s;
                count += 1;
            }
        }

        if count > 0 && host_fd >= 0 {
            #[cfg(target_os = "macos")]
            send_slices(&mut self.batch_dgram, host_fd, &slices[..count]);
            #[cfg(not(target_os = "macos"))]
            send_slices(host_fd, &slices[..count]);
        }

        self.frames.clear();
        self.arena.clear();
    }
}

#[cfg(target_os = "macos")]
fn send_slices(batch_dgram: &mut arcbox_xnu_net::BatchDgram, host_fd: RawFd, slices: &[&[u8]]) {
    let cap = arcbox_xnu_net::BatchDgram::send_capacity().clamp(1, TX_BATCH_CAP);
    let mut sent = 0usize;
    let mut retries = 0u32;
    while sent < slices.len() {
        let end = (sent + cap).min(slices.len());
        match batch_dgram.send_batch(host_fd, &slices[sent..end]) {
            Ok(0) => break,
            Ok(n) => {
                sent += n;
                retries = 0;
            }
            Err(err) => match err.raw_os_error() {
                Some(libc::EAGAIN | libc::ENOBUFS) if retries < 64 => {
                    std::thread::yield_now();
                    retries += 1;
                }
                Some(libc::EAGAIN | libc::ENOBUFS) => break,
                _ => {
                    tracing::warn!("VirtioNet TX send_batch failed: {err}");
                    break;
                }
            },
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn send_slices(host_fd: RawFd, slices: &[&[u8]]) {
    for frame in slices {
        let mut retries = 0u32;
        loop {
            // SAFETY: `host_fd` is valid and `frame` is live for the call.
            let n =
                unsafe { libc::write(host_fd, frame.as_ptr().cast::<libc::c_void>(), frame.len()) };
            if n >= 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN | libc::ENOBUFS) if retries < 64 => {
                    std::thread::yield_now();
                    retries += 1;
                }
                Some(libc::EAGAIN | libc::ENOBUFS) => break,
                _ => {
                    tracing::warn!("VirtioNet TX write failed: {err}");
                    break;
                }
            }
        }
    }
}
