//! Zero-allocation TX batching (`sendmsg_x` via `BatchDgram`) for `VirtioNet`.

use std::os::unix::io::RawFd;

use arcbox_virtio_core::GuestMemWriter;

use crate::header::VirtioNetHeader;

/// Maximum Ethernet frames coalesced into one `BatchDgram::send_batch` call.
pub(super) const TX_BATCH_CAP: usize = 64;

/// Pre-allocated arena size (256 KiB) for packets requiring checksum mutation,
/// multi-descriptor concatenation, or GSO segmentation.
const TX_ARENA_CAPACITY: usize = 256 * 1024;

const ETH_HDR_LEN: usize = 14;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_IPV6: u16 = 0x86DD;
const IPV6_HDR_LEN: usize = 40;
const IPPROTO_TCP: u8 = 6;
const TCP_FLAG_FIN: u8 = 0x01;
const TCP_FLAG_PSH: u8 = 0x08;
const TCP_FLAG_CWR: u8 = 0x80;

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
    pub super_frame: Vec<u8>,
    pub frames: Vec<FrameRef>,
    pub completions: Vec<(u16, u32)>,
}

impl TxBatchScratch {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            batch_dgram: arcbox_xnu_net::BatchDgram::new(),
            arena: Vec::with_capacity(TX_ARENA_CAPACITY),
            super_frame: Vec::with_capacity(65_600),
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

    /// Segments a staged TSO packet in `self.super_frame` (`VirtioNetHeader` +
    /// Ethernet/IP/TCP headers + payload) into MTU-sized Ethernet frames queued
    /// into `self.arena` / `self.frames`. Returns `false` if headers are
    /// malformed so the caller can fall back safely.
    pub fn segment_super_frame(
        &mut self,
        host_fd: RawFd,
        mem: &GuestMemWriter,
        hdr: &VirtioNetHeader,
        mtu: u16,
    ) -> bool {
        if self.super_frame.len() <= VirtioNetHeader::SIZE + ETH_HDR_LEN {
            return false;
        }
        let eth_start = VirtioNetHeader::SIZE;
        let frame_len = self.super_frame.len() - eth_start;
        let ethertype = u16::from_be_bytes([
            self.super_frame[eth_start + 12],
            self.super_frame[eth_start + 13],
        ]);
        let gso_kind = hdr.gso_type & !VirtioNetHeader::GSO_ECN;

        let (is_v6, ip_hdr_len) = match (gso_kind, ethertype) {
            (VirtioNetHeader::GSO_TCPV4, ETHERTYPE_IPV4) => {
                if frame_len < ETH_HDR_LEN + 20 {
                    return false;
                }
                let ihl = usize::from(self.super_frame[eth_start + ETH_HDR_LEN] & 0x0F) * 4;
                if ihl < 20
                    || frame_len < ETH_HDR_LEN + ihl + 20
                    || self.super_frame[eth_start + ETH_HDR_LEN + 9] != IPPROTO_TCP
                {
                    return false;
                }
                (false, ihl)
            }
            (VirtioNetHeader::GSO_TCPV6, ETHERTYPE_IPV6) => {
                if frame_len < ETH_HDR_LEN + IPV6_HDR_LEN + 20
                    || self.super_frame[eth_start + ETH_HDR_LEN + 6] != IPPROTO_TCP
                {
                    return false;
                }
                (true, IPV6_HDR_LEN)
            }
            _ => return false,
        };

        let tcp_off = eth_start + ETH_HDR_LEN + ip_hdr_len;
        let tcp_hdr_len = usize::from(self.super_frame[tcp_off + 12] >> 4) * 4;
        let all_hdr_len = ETH_HDR_LEN + ip_hdr_len + tcp_hdr_len;
        if tcp_hdr_len < 20 || frame_len <= all_hdr_len {
            return false;
        }

        let max_seg_payload = usize::from(mtu)
            .saturating_sub(ip_hdr_len + tcp_hdr_len)
            .min(usize::from(hdr.gso_size));
        if max_seg_payload == 0 {
            return false;
        }

        let payload_start = eth_start + all_hdr_len;
        let total_payload = self.super_frame.len() - payload_start;
        let base_seq = u32::from_be_bytes([
            self.super_frame[tcp_off + 4],
            self.super_frame[tcp_off + 5],
            self.super_frame[tcp_off + 6],
            self.super_frame[tcp_off + 7],
        ]);
        let orig_tcp_flags = self.super_frame[tcp_off + 13];
        let base_ip_id = if !is_v6 {
            u16::from_be_bytes([
                self.super_frame[eth_start + ETH_HDR_LEN + 4],
                self.super_frame[eth_start + ETH_HDR_LEN + 5],
            ])
        } else {
            0
        };

        let mut offset = 0usize;
        let mut seg_idx = 0u16;
        while offset < total_payload {
            let seg_len = (total_payload - offset).min(max_seg_payload);
            let is_first = seg_idx == 0;
            let is_last = offset + seg_len == total_payload;
            let seg_frame_len = all_hdr_len + seg_len;

            self.ensure_arena_room(host_fd, mem, seg_frame_len);
            let out_off = self.arena.len();
            self.arena
                .extend_from_slice(&self.super_frame[eth_start..eth_start + all_hdr_len]);
            self.arena.extend_from_slice(
                &self.super_frame[payload_start + offset..payload_start + offset + seg_len],
            );

            let seg = &mut self.arena[out_off..out_off + seg_frame_len];
            let ip_off = ETH_HDR_LEN;
            let seg_tcp_off = ETH_HDR_LEN + ip_hdr_len;

            if is_v6 {
                let plen = u16::try_from(tcp_hdr_len + seg_len).unwrap_or(u16::MAX);
                seg[ip_off + 4..ip_off + 6].copy_from_slice(&plen.to_be_bytes());
            } else {
                let tot_len = u16::try_from(ip_hdr_len + tcp_hdr_len + seg_len).unwrap_or(u16::MAX);
                seg[ip_off + 2..ip_off + 4].copy_from_slice(&tot_len.to_be_bytes());
                let ip_id = base_ip_id.wrapping_add(seg_idx);
                seg[ip_off + 4..ip_off + 6].copy_from_slice(&ip_id.to_be_bytes());
                seg[ip_off + 10..ip_off + 12].copy_from_slice(&[0, 0]);
                let ip_csum = ipv4_header_checksum(&seg[ip_off..ip_off + ip_hdr_len]);
                seg[ip_off + 10..ip_off + 12].copy_from_slice(&ip_csum.to_be_bytes());
            }

            let seq = base_seq.wrapping_add(offset as u32);
            seg[seg_tcp_off + 4..seg_tcp_off + 8].copy_from_slice(&seq.to_be_bytes());
            let mut flags = orig_tcp_flags;
            if !is_first {
                flags &= !TCP_FLAG_CWR;
            }
            if !is_last {
                flags &= !(TCP_FLAG_FIN | TCP_FLAG_PSH);
            }
            seg[seg_tcp_off + 13] = flags;
            seg[seg_tcp_off + 16..seg_tcp_off + 18].copy_from_slice(&[0, 0]);
            let tcp_csum = tcp_checksum(is_v6, &seg[ip_off..seg_tcp_off], &seg[seg_tcp_off..]);
            seg[seg_tcp_off + 16..seg_tcp_off + 18].copy_from_slice(&tcp_csum.to_be_bytes());

            self.frames.push(FrameRef::Arena {
                offset: out_off,
                len: seg_frame_len,
            });
            offset += seg_len;
            seg_idx = seg_idx.wrapping_add(1);
        }

        true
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

fn fold_ones_complement(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn sum_be_words(mut sum: u32, bytes: &[u8]) -> u32 {
    let (pairs, rem) = bytes.as_chunks::<2>();
    for pair in pairs {
        sum += u32::from(u16::from_be_bytes(*pair));
    }
    if let [last] = rem {
        sum += u32::from(*last) << 8;
    }
    sum
}

fn ipv4_header_checksum(ip_hdr: &[u8]) -> u16 {
    fold_ones_complement(sum_be_words(0, ip_hdr))
}

fn tcp_checksum(is_v6: bool, ip_hdr: &[u8], tcp_segment: &[u8]) -> u16 {
    let mut sum = 0u32;
    if is_v6 {
        sum = sum_be_words(sum, &ip_hdr[8..40]);
        let len = tcp_segment.len() as u32;
        sum += (len >> 16) + (len & 0xFFFF);
        sum += u32::from(IPPROTO_TCP);
    } else {
        sum = sum_be_words(sum, &ip_hdr[12..20]);
        sum += u32::from(IPPROTO_TCP);
        sum += tcp_segment.len() as u32;
    }
    sum = sum_be_words(sum, tcp_segment);
    fold_ones_complement(sum)
}
