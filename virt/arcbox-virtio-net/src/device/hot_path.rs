use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use arcbox_virtio_core::QueueConfig;

use crate::header::VirtioNetHeader;

use super::VirtioNet;
use super::tx_segment::{FrameRef, TX_BATCH_CAP};

impl VirtioNet {
    /// Drains the TX virtqueue using zero-allocation `ChainIter` traversal and
    /// batched `BatchDgram::send_batch` (`sendmsg_x` on macOS).
    ///
    /// Contiguous guest-RAM frames that require neither checksum offload nor L2
    /// GSO segmentation are submitted zero-copy straight from guest memory;
    /// multi-descriptor, checksum-offloaded, or GSO-segmented frames use a
    /// pre-allocated reusable scratch arena.
    #[allow(clippy::too_many_lines)]
    pub fn drain_tx_queue<F>(&self, qcfg: &QueueConfig, finalize: F) -> bool
    where
        F: Fn(&mut [u8]),
    {
        let Some(port) = self.port.get() else {
            return false;
        };
        let Some(ctx) = self.ctx.as_ref() else {
            return false;
        };
        if !qcfg.ready || qcfg.size == 0 {
            return false;
        }
        let host_fd = port.host_fd;
        let event_idx = (self.acked_features & arcbox_virtio_core::queue::VIRTIO_F_EVENT_IDX) != 0;

        let mut queue = arcbox_virtio_core::SplitQueue::from_borrowed(&ctx.mem, 1, qcfg, event_idx);
        queue.set_last_avail_idx(queue.used_idx());

        let mut scratch = self.tx_batch.lock().unwrap_or_else(PoisonError::into_inner);
        let scratch = &mut *scratch;
        let mut notify = false;

        loop {
            scratch.completions.clear();
            scratch.frames.clear();
            scratch.arena.clear();

            while let Some(head_idx) = queue.next_avail_head() {
                if scratch.frames.len() >= TX_BATCH_CAP {
                    scratch.flush(host_fd, queue.mem());
                }

                // Pass 1: zero-alloc chain inspection — validate total read-only
                // byte count, read the 12-byte VirtioNetHeader, and detect
                // single-slice contiguous Ethernet payloads for zero-copy TX.
                let mut total_bytes = 0usize;
                let mut hdr_bytes = [0u8; VirtioNetHeader::SIZE];
                let mut hdr_filled = 0usize;
                let mut single_frame: Option<(usize, usize)> = None;
                let mut multi_frame_slices = false;
                let mut invalid = false;

                for desc in queue.chain_iter(head_idx) {
                    if desc.is_write() || desc.len == 0 {
                        continue;
                    }
                    let dlen = desc.len as usize;
                    let Ok(dgpa) = usize::try_from(desc.addr) else {
                        invalid = true;
                        break;
                    };
                    let Some(next_total) = total_bytes.checked_add(dlen) else {
                        invalid = true;
                        break;
                    };
                    if next_total > Self::MAX_TX_CHAIN_BYTES {
                        invalid = true;
                        break;
                    }
                    let Some(slice) = queue.mem().slice(dgpa, dlen) else {
                        invalid = true;
                        break;
                    };
                    total_bytes = next_total;

                    let consumed = if hdr_filled < VirtioNetHeader::SIZE {
                        let take = (VirtioNetHeader::SIZE - hdr_filled).min(dlen);
                        hdr_bytes[hdr_filled..hdr_filled + take].copy_from_slice(&slice[..take]);
                        hdr_filled += take;
                        take
                    } else {
                        0
                    };
                    let rem = dlen - consumed;
                    if rem > 0 {
                        if single_frame.is_none() && !multi_frame_slices {
                            single_frame = Some((dgpa + consumed, rem));
                        } else {
                            single_frame = None;
                            multi_frame_slices = true;
                        }
                    }
                }

                if invalid {
                    tracing::warn!(
                        "VirtioNet TX: chain {} invalid or exceeds {} bytes, dropping",
                        head_idx,
                        Self::MAX_TX_CHAIN_BYTES,
                    );
                    scratch.completions.push((head_idx, 0));
                    continue;
                }

                if total_bytes <= VirtioNetHeader::SIZE {
                    scratch.completions.push((head_idx, total_bytes as u32));
                    continue;
                }

                let hdr = VirtioNetHeader::from_bytes(&hdr_bytes).unwrap_or_default();
                let frame_len = total_bytes - VirtioNetHeader::SIZE;
                let needs_csum = (hdr.flags & VirtioNetHeader::FLAG_NEEDS_CSUM) != 0;
                let gso_kind = hdr.gso_type & !VirtioNetHeader::GSO_ECN;
                let needs_gso_split = self.tx_gso_segment_mtu.is_some_and(|mtu| {
                    (gso_kind == VirtioNetHeader::GSO_TCPV4
                        || gso_kind == VirtioNetHeader::GSO_TCPV6)
                        && hdr.gso_size > 0
                        && frame_len > 14 + usize::from(mtu)
                });

                if !needs_csum
                    && !needs_gso_split
                    && let Some((gpa, len)) = single_frame
                {
                    scratch.frames.push(FrameRef::Guest { gpa, len });
                    scratch.completions.push((head_idx, total_bytes as u32));
                    continue;
                }

                if needs_gso_split {
                    scratch.super_frame.clear();
                    for desc in queue.chain_iter(head_idx) {
                        if !desc.is_write()
                            && desc.len > 0
                            && let Some(s) =
                                queue.mem().slice(desc.addr as usize, desc.len as usize)
                        {
                            scratch.super_frame.extend_from_slice(s);
                        }
                    }
                    let mtu = self.tx_gso_segment_mtu.unwrap_or(1500);
                    if !scratch.segment_super_frame(host_fd, queue.mem(), &hdr, mtu)
                        && scratch.super_frame.len() > VirtioNetHeader::SIZE
                    {
                        if needs_csum {
                            finalize(&mut scratch.super_frame);
                        }
                        let raw_len = scratch.super_frame.len() - VirtioNetHeader::SIZE;
                        scratch.ensure_arena_room(host_fd, queue.mem(), raw_len);
                        let off = scratch.arena.len();
                        scratch
                            .arena
                            .extend_from_slice(&scratch.super_frame[VirtioNetHeader::SIZE..]);
                        scratch.frames.push(FrameRef::Arena {
                            offset: off,
                            len: raw_len,
                        });
                    }
                    scratch.completions.push((head_idx, total_bytes as u32));
                    continue;
                }

                // Staged path: checksum offload or multi-descriptor frame.
                scratch.ensure_arena_room(host_fd, queue.mem(), total_bytes);
                let pkt_start = scratch.arena.len();
                for desc in queue.chain_iter(head_idx) {
                    if !desc.is_write()
                        && desc.len > 0
                        && let Some(s) = queue.mem().slice(desc.addr as usize, desc.len as usize)
                    {
                        scratch.arena.extend_from_slice(s);
                    }
                }
                let pkt_end = scratch.arena.len();
                if needs_csum {
                    finalize(&mut scratch.arena[pkt_start..pkt_end]);
                }
                scratch.frames.push(FrameRef::Arena {
                    offset: pkt_start + VirtioNetHeader::SIZE,
                    len: (pkt_end - pkt_start) - VirtioNetHeader::SIZE,
                });
                scratch.completions.push((head_idx, total_bytes as u32));
            }

            scratch.flush(host_fd, queue.mem());

            if !scratch.completions.is_empty() {
                notify = true;
            }
            queue.push_used_batch(&scratch.completions);

            if event_idx {
                queue.write_avail_event();
            }

            std::sync::atomic::fence(Ordering::SeqCst);
            if !queue.has_avail() {
                break;
            }
        }

        notify
    }

    /// Writes a raw Ethernet frame (without virtio-net header) directly to
    /// the bound host fd. Intended for out-of-band injection paths; no-op
    /// if the port is unbound.
    pub fn write_tx_frame(&self, frame: &[u8]) {
        let Some(port) = self.port.get() else {
            return;
        };
        // SAFETY: `port.host_fd` is live for as long as `self.port` holds
        // the `NetPort`; `frame` is a caller-provided valid slice.
        let n = unsafe {
            libc::write(
                port.host_fd,
                frame.as_ptr().cast::<libc::c_void>(),
                frame.len(),
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EAGAIN) {
                tracing::warn!("VirtioNet::write_tx_frame failed: {err}");
            }
        }
    }

    /// Polls the bound host fd for inbound Ethernet frames and injects up
    /// to 64 of them into the RX virtqueue described by `rx_qcfg`. Prepends
    /// a 12-byte virtio-net header to each frame (`num_buffers` = 1 as
    /// VERSION_1 requires without MRG_RXBUF; every other field zero — no
    /// offloads on this path). Frames are delivered whole or not at all: a
    /// chain that can't hold header + frame completes at zero length and
    /// the frame is dropped. Returns `true` if the used ring advanced, so
    /// the caller can fire the used-ring IRQ.
    ///
    /// The caller is responsible for building `rx_qcfg` from the device's
    /// MMIO state and gating on DRIVER_OK.
    #[allow(clippy::too_many_lines)]
    pub fn poll_rx(&self, rx_qcfg: &QueueConfig) -> bool {
        let Some(port) = self.port.get() else {
            return false;
        };
        let Some(ctx) = self.ctx.as_ref() else {
            return false;
        };
        if !rx_qcfg.ready || rx_qcfg.size == 0 {
            return false;
        }
        let host_fd = port.host_fd;
        let event_idx = (self.acked_features & arcbox_virtio_core::queue::VIRTIO_F_EVENT_IDX) != 0;

        // RX consumes one avail entry per injected frame, tracked by the guest's
        // used.idx (which SplitQueue seeds); the queue is the sole accessor here.
        let mut queue = arcbox_virtio_core::SplitQueue::new(ctx.mem.clone(), 0, rx_qcfg, event_idx);
        let used0 = queue.mem().read_u16(rx_qcfg.used_addr as usize + 2);
        queue.set_last_avail_idx(used0);

        // "Published" = we advanced the used ring and the guest must be
        // interrupted so it reclaims the descriptors — true both for a real
        // frame injection and for a zero-length completion of an unusable
        // chain. Returning only on injection would leak the interrupt for a
        // chain we consumed but couldn't fill, stalling RX.
        let mut published = false;
        let hdr_len = VirtioNetHeader::SIZE;
        // Injected header: num_buffers = 1 (VERSION_1 headers carry the field
        // even without MRG_RXBUF, and the spec pins it to 1 then); every other
        // field zero — this path performs no offloads.
        let mut hdr = [0u8; VirtioNetHeader::SIZE];
        hdr[10..12].copy_from_slice(&1u16.to_le_bytes());
        for _ in 0..64 {
            // Stop when the guest has no RX buffer posted.
            if !queue.has_avail() {
                break;
            }

            // Non-blocking read from the bound fd.
            let mut buf = [0u8; 9216]; // MAX_FRAME_SIZE
            // SAFETY: `host_fd` is owned by the bound `NetPort`; `buf` is a valid
            // mutable stack slice; MSG_DONTWAIT keeps it non-blocking.
            let n = unsafe {
                libc::recv(
                    host_fd,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n <= 0 {
                break;
            }
            let frame = &buf[..n as usize];
            // The injected buffer is the header followed by the frame,
            // scattered across the chain's write-only descriptors.
            let total = hdr_len + frame.len();

            let Some(chain) = queue.pop_avail() else {
                break;
            };
            let mut written = 0usize;
            let mut refused = false;
            for desc in &chain.descriptors {
                if !desc.is_write() {
                    continue;
                }
                if written >= total {
                    break;
                }
                let to_write = (total - written).min(desc.len as usize);
                if to_write == 0 {
                    continue;
                }
                // SAFETY: write-only descriptor buffers are device-owned.
                if let Some(out) = unsafe { queue.mem().slice_mut(desc.addr as usize, to_write) } {
                    for (k, slot) in out.iter_mut().enumerate() {
                        let pos = written + k;
                        *slot = if pos < hdr_len {
                            hdr[pos]
                        } else {
                            frame[pos - hdr_len]
                        };
                    }
                    written += to_write;
                } else {
                    // Descriptor outside guest RAM. Skipping it and filling
                    // later descriptors could still reach `total` while the
                    // frame's middle is a hole — poison the chain instead.
                    refused = true;
                    break;
                }
            }

            // Deliver whole frames only. A partial fit — an undersized chain,
            // or a descriptor pointing outside guest RAM (`refused`) —
            // completes at zero length: the guest reclaims the popped chain
            // (leaving it off the used ring would drain the RX ring dry) and
            // the frame is dropped whole; TCP retransmits. Truncated delivery
            // would hand the guest a corrupt frame it parses as complete.
            // This device never offers MRG_RXBUF (it serves the vmnet bridge
            // NIC), so spanning chains is never a legal alternative and a
            // conformant guest posts full-frame buffers — the drop fires only
            // for undersized or hostile rings. The used ring advances either
            // way, so the guest still needs the interrupt below.
            let used_len = if !refused && written == total {
                written as u32
            } else {
                0
            };
            queue.push_used(chain.head_idx, used_len);
            published = true;
        }

        // Publish avail_event for an EVENT_IDX guest (gated: the field sits past
        // the used ring when EVENT_IDX is not negotiated). RX publishes the
        // current avail.idx (not the consumed cursor): the host polls for frames
        // so it only wants a kick for RX buffers posted beyond what it has seen.
        if published && event_idx {
            let avail_idx_now = queue.mem().read_u16(rx_qcfg.avail_addr as usize + 2);
            let avail_event_off = rx_qcfg.used_addr as usize + 4 + rx_qcfg.size as usize * 8;
            queue.mem().write_u16(avail_event_off, avail_idx_now);
        }

        published
    }
}
