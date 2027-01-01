//! Dedicated OS thread for RX frame injection.
//!
//! Supports two input paths:
//!   1. **Channel frames** (`rx`): pre-constructed Ethernet frames from the
//!      classifier / DHCP / DNS / ARP / handshake synthesizer.
//!   2. **Inline connections** (`conn_rx`): promoted fast-path TCP sockets that
//!      read directly into guest descriptor buffers (zero intermediate copies).
//!
//! All virtqueue access goes through the unified [`SplitQueue`]: the thread
//! owns one queue instance for the VM's lifetime, and the RX invariant
//! `last_avail_idx == used.idx` (one used entry per consumed avail entry)
//! holds across both input paths.

use std::io::{IoSliceMut, Read};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arcbox_virtio_core::{GuestMemWriter, QueueConfig, SplitQueue};
use crossbeam_channel::{Receiver, RecvTimeoutError, TryRecvError};

use crate::coalesce::{BATCH_SIZE, CoalescePolicy};
use crate::inline_conn::{self, InlineConn};
use crate::queue;
use crate::stats::InjectStats;
use crate::wake::{FdWatch, InjectWaiter};

/// Backoff duration when RX descriptors are exhausted.
const DESCRIPTOR_BACKOFF: Duration = Duration::from_micros(100);

/// Safety backstop timeout while parked idle with no backpressured sockets.
const IDLE_SAFETY_TIMEOUT: Duration = Duration::from_secs(5);

/// Initial backoff (microseconds) when an inline socket has buffered bytes
/// gated on guest TCP window or RX descriptor availability.
const BACKPRESSURE_MIN_US: u32 = 100;

/// Maximum backoff (microseconds) under sustained inline backpressure.
const BACKPRESSURE_MAX_US: u32 = 20_000;

enum ParkOutcome {
    /// Woke from [`InjectWaiter::wait_ready`], which already harvested `ready_fds`.
    WokePolled,
    /// Short-circuited on pre-park channel checks without polling socket readiness.
    WokeUnpolled,
    Shutdown,
    Disconnected,
}

/// Inline connection paired with per-socket readiness state and a monotonic
/// registration token.
///
/// `readable` starts `true` on initial promotion so any bytes buffered during
/// handshake handoff are drained immediately. Once `readv` (or `MSG_PEEK`)
/// observes `WouldBlock`, `readable` clears to `false` and the socket is
/// skipped by [`RxInjectThread::poll_inline_conns`] until the OS multiplexer
/// (`kqueue` / `poll`) reports read readiness, EOF, or an error on its fd.
struct TrackedConn {
    conn: InlineConn,
    token: u64,
    readable: bool,
}

impl TrackedConn {
    const fn new(conn: InlineConn, token: u64) -> Self {
        Self {
            conn,
            token,
            readable: true,
        }
    }
}

impl Deref for TrackedConn {
    type Target = InlineConn;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl DerefMut for TrackedConn {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}

fn prune_inline_conns(inline_conns: &mut Vec<TrackedConn>, waiter: &mut InjectWaiter) {
    inline_conns.retain(|tc| {
        let keep = !tc.host_eof && !tc.dead.load(Ordering::Acquire);
        if !keep {
            waiter.unregister_fd(tc.stream.as_raw_fd());
        }
        keep
    });
}

fn allocate_tracked_conn(conn: InlineConn, next_conn_token: &mut u64) -> TrackedConn {
    let token = *next_conn_token;
    *next_conn_token = next_conn_token.wrapping_add(1).max(1);
    TrackedConn::new(conn, token)
}

fn mark_ready_conns(inline_conns: &mut [TrackedConn], ready_fds: &mut Vec<RawFd>) {
    if ready_fds.is_empty() {
        return;
    }
    ready_fds.sort_unstable();
    ready_fds.dedup();
    for tc in inline_conns.iter_mut() {
        let fd = tc.stream.as_raw_fd();
        if ready_fds.binary_search(&fd).is_ok() {
            tc.readable = true;
        }
    }
}

fn refresh_inline_readiness(
    waiter: &mut InjectWaiter,
    inline_conns: &mut [TrackedConn],
    watches: &mut Vec<FdWatch>,
    ready_fds: &mut Vec<RawFd>,
) {
    watches.clear();
    watches.reserve(inline_conns.len());
    for tc in inline_conns.iter() {
        watches.push(FdWatch {
            fd: tc.stream.as_raw_fd(),
            token: tc.token,
            enabled: !tc.readable,
        });
    }
    match waiter.poll_ready(watches, ready_fds) {
        Ok(_) => mark_ready_conns(inline_conns, ready_fds),
        Err(e) => {
            tracing::warn!("rx-inject active readiness poll failed: {e}");
            for tc in inline_conns.iter_mut() {
                tc.readable = true;
            }
        }
    }
}

/// Arguments for [`RxInjectThread::finish_batch`].
struct FinishBatch<'a> {
    queue: &'a SplitQueue,
    /// Used entries published this gather. This is the descriptor budget
    /// (`BATCH_SIZE`, `inline_cap`) and what the guest sees in the used ring.
    batch: u16,
    /// Frames delivered this gather. Diverges from `batch` on the inline
    /// path, where one `readv` publishes up to `MAX_MERGE` used entries for a
    /// single GSO frame — so this, not `batch`, is what a *rate* is computed
    /// from.
    packets: u16,
    fire: bool,
    window_budget_us: u32,
    filled_early: bool,
    allow_adapt: bool,
    policy: &'a mut CoalescePolicy,
    stats: &'a mut InjectStats,
}

/// Context for the RX injection thread.
pub struct RxInjectThread {
    /// Channel receiving raw Ethernet frames from the producer.
    pub rx: Receiver<Vec<u8>>,
    /// Channel for receiving promoted fast-path connections.
    pub conn_rx: Receiver<InlineConn>,
    /// Guest memory (Send + Sync, VM-lifetime pointer). Backs the
    /// thread-owned [`SplitQueue`] built in [`Self::run`].
    pub guest_mem: Arc<GuestMemWriter>,
    /// RX queue layout (queue index 0 of primary VirtioNet), captured at
    /// DRIVER_OK time.
    pub queue: QueueConfig,
    /// Completes a batch: sets `interrupt_status |= INT_VRING`, then
    /// asserts the device's GIC SPI. One call, so the two steps cannot be
    /// reordered or split. Asserting the SPI is the whole wake.
    pub complete_io: Arc<dyn Fn() + Send + Sync>,
    /// VM shutdown flag.
    pub running: Arc<AtomicBool>,
    /// Whether `VIRTIO_F_EVENT_IDX` was negotiated with the guest. When
    /// true, the used-ring pushes consult the guest's `used_event`
    /// before requesting the IRQ and skip the GIC SPI / vCPU exit /
    /// pthread wakeup chain when the driver isn't waiting. Profiling
    /// showed this path dominating rx-inject CPU under multi-flow load.
    pub event_idx_enabled: bool,
    /// Event-driven idle park waiter woken by channel senders, inline TCP
    /// socket readiness, or VM shutdown.
    pub waiter: InjectWaiter,
    /// Whether channel frames > 1500 bytes carry partial pseudo-header TCP
    /// checksums that require `NEEDS_CSUM | GSO_TCPV4` virtio-net headers
    /// (`true` on `primary_net`, `false` on `bridge_net` for finalized `vmnet` frames).
    pub stamp_gso: bool,
}

impl RxInjectThread {
    /// Runs the injection loop until `running` is set to false or
    /// the channel is disconnected.
    pub fn run(mut self) {
        tracing::info!(
            "rx-inject thread started (queue_size={}, event_idx={})",
            self.queue.size,
            self.event_idx_enabled,
        );

        let mut queue = SplitQueue::new(
            Arc::clone(&self.guest_mem),
            0,
            &self.queue,
            self.event_idx_enabled,
        );
        // RX consumes one avail entry per used entry published, so the avail
        // cursor resumes from the guest-visible used.idx (0 on a fresh ring).
        queue.set_last_avail_idx(self.guest_mem.read_u16(self.queue.used_addr as usize + 2));

        let mut inline_conns: Vec<TrackedConn> = Vec::new();
        let mut next_conn_token: u64 = 1;
        let mut watches: Vec<FdWatch> = Vec::new();
        let mut ready_fds: Vec<RawFd> = Vec::new();
        let mut pending_frame: Option<Vec<u8>> = None;
        let mut backpressure_backoff_us = BACKPRESSURE_MIN_US;
        let mut woke_from_park = false;
        // Whether any push since the last flush requested an interrupt.
        let mut fire = false;
        let mut policy = CoalescePolicy::new();
        let mut stats = InjectStats::default();
        // After descriptor exhaustion, skip adapt on the next empty gather so
        // a storm does not immediately shrink the window (more IRQs).
        let mut skip_idle_adapt = false;

        loop {
            if !self.running.load(Ordering::Acquire) {
                break;
            }

            prune_inline_conns(&mut inline_conns, &mut self.waiter);

            // Phase 1: Accept new inline connections (non-blocking).
            while let Ok(conn) = self.conn_rx.try_recv() {
                tracing::debug!(
                    "inline conn added: {}:{} -> {}:{}",
                    conn.remote_ip,
                    conn.remote_port,
                    conn.guest_ip,
                    conn.guest_port,
                );
                inline_conns.push(allocate_tracked_conn(conn, &mut next_conn_token));
            }

            // When continuing active gather rounds without entering `park_idle`,
            // harvest newly readable idle sockets via one non-blocking OS poll
            // instead of scanning every idle socket with `readv -> EAGAIN`.
            if !woke_from_park && inline_conns.iter().any(|tc| !tc.readable) {
                refresh_inline_readiness(
                    &mut self.waiter,
                    &mut inline_conns,
                    &mut watches,
                    &mut ready_fds,
                );
            }
            woke_from_park = false;

            let mut batch = 0u16;
            let mut packets = 0u16;
            let loop_start = Instant::now();
            let window_budget_us = policy.window_us();
            let window = Duration::from_micros(u64::from(window_budget_us));

            // Phase 2: Poll readable inline connections (direct socket -> guest buffer).
            if !inline_conns.is_empty() {
                self.poll_inline_conns(
                    &mut queue,
                    &mut inline_conns,
                    &mut batch,
                    &mut packets,
                    &mut fire,
                );
            }

            // Phase 3: Drain channel frames (classifier / DHCP / DNS / ARP).
            // Recompute remaining each iteration so the window is a real deadline.
            while (batch as usize) < BATCH_SIZE {
                let recv = match pending_frame.take() {
                    Some(f) => Ok(f),
                    None => self
                        .rx
                        .recv_timeout(window.saturating_sub(loop_start.elapsed())),
                };
                let frame = match recv {
                    Ok(f) => f,
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => {
                        tracing::info!("rx-inject: channel disconnected, shutting down");
                        let filled_early = (batch as usize) >= BATCH_SIZE;
                        self.finish_batch(FinishBatch {
                            queue: &queue,
                            batch,
                            packets,
                            fire,
                            window_budget_us,
                            filled_early,
                            allow_adapt: true,
                            policy: &mut policy,
                            stats: &mut stats,
                        });
                        tracing::info!(
                            frames = stats.frames_injected(),
                            flushes = stats.flushes(),
                            irqs_fired = stats.irqs_fired(),
                            window_us_max = stats.window_us_max(),
                            "rx-inject thread stopped (channel disconnected, {} inline conns)",
                            inline_conns.len(),
                        );
                        return;
                    }
                };

                if let Some(notify) = queue::inject_one_frame(&mut queue, &frame, self.stamp_gso) {
                    fire |= notify;
                    batch += 1;
                    packets += 1;
                } else {
                    // Descriptor exhaustion: flush so guest can repost, then
                    // backoff. Do not adapt the window (storms neither expand
                    // nor shrink latency budget).
                    if batch > 0 {
                        self.finish_batch(FinishBatch {
                            queue: &queue,
                            batch,
                            packets,
                            fire,
                            window_budget_us,
                            filled_early: false,
                            allow_adapt: false,
                            policy: &mut policy,
                            stats: &mut stats,
                        });
                        fire = false;
                        batch = 0;
                        packets = 0;
                        skip_idle_adapt = true;
                    }
                    std::thread::sleep(DESCRIPTOR_BACKOFF);

                    // Retry this frame once.
                    if let Some(notify) =
                        queue::inject_one_frame(&mut queue, &frame, self.stamp_gso)
                    {
                        fire |= notify;
                        batch += 1;
                        packets += 1;
                    }
                    // If still fails, frame is lost (TCP retransmit recovers).
                }
            }

            // Normal end of gather: timeout or BATCH full. Empty idle still
            // observes so the window can decay after load — except right after
            // descriptor exhaustion (skip_idle_adapt).
            let filled_early = (batch as usize) >= BATCH_SIZE;
            let allow_adapt = if batch == 0 && skip_idle_adapt {
                skip_idle_adapt = false;
                false
            } else {
                if batch > 0 {
                    skip_idle_adapt = false;
                }
                true
            };
            self.finish_batch(FinishBatch {
                queue: &queue,
                batch,
                packets,
                fire,
                window_budget_us,
                filled_early,
                allow_adapt,
                policy: &mut policy,
                stats: &mut stats,
            });
            fire = false;

            if batch > 0 || packets > 0 {
                backpressure_backoff_us = BACKPRESSURE_MIN_US;
                continue;
            }

            // Entire gather round produced no work: block in the OS event
            // multiplexer until a channel frame, new inline conn, readable
            // inline socket, or shutdown event arrives.
            let park_start = Instant::now();
            match park_idle(
                &self.rx,
                &self.conn_rx,
                &self.running,
                &mut self.waiter,
                &mut inline_conns,
                &mut next_conn_token,
                &mut watches,
                &mut ready_fds,
                &mut pending_frame,
                &mut backpressure_backoff_us,
            ) {
                ParkOutcome::WokePolled => {
                    woke_from_park = true;
                    policy.observe_idle_sleep(park_start.elapsed());
                    stats.sync_from_policy(&policy, policy.window_us());
                }
                ParkOutcome::WokeUnpolled => {
                    policy.observe_idle_sleep(park_start.elapsed());
                    stats.sync_from_policy(&policy, policy.window_us());
                }
                ParkOutcome::Shutdown => break,
                ParkOutcome::Disconnected => {
                    tracing::info!("rx-inject: channel disconnected, shutting down");
                    tracing::info!(
                        frames = stats.frames_injected(),
                        flushes = stats.flushes(),
                        irqs_fired = stats.irqs_fired(),
                        window_us_max = stats.window_us_max(),
                        "rx-inject thread stopped (channel disconnected, {} inline conns)",
                        inline_conns.len(),
                    );
                    return;
                }
            }
        }

        // Every loop iteration ends in finish_batch (which flushes when
        // batch > 0), so no trailing flush is needed on exit.

        tracing::info!(
            frames = stats.frames_injected(),
            flushes = stats.flushes(),
            irqs_fired = stats.irqs_fired(),
            window_us_max = stats.window_us_max(),
            "rx-inject thread stopped ({} inline conns remaining)",
            inline_conns.len(),
        );
    }

    /// Flush (if any work), update coalesce policy, and emit interval stats.
    ///
    /// Used for normal timeout/BATCH completion, descriptor exhaustion,
    /// channel disconnect, and empty idle ticks (`batch == 0`).
    fn finish_batch(&self, f: FinishBatch<'_>) {
        if f.batch > 0 {
            self.flush_interrupt(f.queue, f.fire);
            f.stats
                .on_flush(f.batch, f.packets, f.fire, f.window_budget_us);
        }
        // Always observe (incl. batch == 0 idle) so the window can decay.
        // Rate comes from `packets`, not `batch`: an inline GSO frame spans up
        // to MAX_MERGE used entries, and feeding those to the classifier reads
        // one packet as a multi-flow burst.
        f.policy
            .observe(f.packets, f.window_budget_us, f.filled_early, f.allow_adapt);
        f.stats.sync_from_policy(f.policy, f.window_budget_us);
        f.stats.maybe_log();
    }

    /// Polls readable inline connections, reading from host sockets directly
    /// into guest descriptor buffers. Connections that hit `WouldBlock` clear
    /// their `readable` flag and stay untouched until the OS multiplexer signals
    /// them again; connections that reach EOF or error are marked and pruned.
    ///
    /// Uses VIRTIO_NET_F_MRG_RXBUF to coalesce up to `MAX_MERGE` descriptors
    /// into a single logical Ethernet frame per `readv()` syscall. This
    /// amortizes per-frame header cost and IRQ delivery over a much larger
    /// payload (up to ~60 KB), letting one GSO_TCPV4 frame fan out into
    /// dozens of MSS-sized guest segments.
    ///
    /// Buffers are gathered speculatively with [`SplitQueue::next_avail_head`]
    /// and the avail cursor is rewound to `gather_start + consumed` after each
    /// `readv`, so a short read, `WouldBlock`, or EOF never strands an avail
    /// entry the guest still owns.
    fn poll_inline_conns(
        &mut self,
        queue: &mut SplitQueue,
        inline_conns: &mut Vec<TrackedConn>,
        batch: &mut u16,
        packets: &mut u16,
        fire: &mut bool,
    ) {
        prune_inline_conns(inline_conns, &mut self.waiter);

        if queue.size() == 0 || !inline_conns.iter().any(|tc| tc.readable) {
            return;
        }

        // Fair-share pass: each conn gets at most PER_CONN_READS `readv`
        // calls per outer iteration. Each call can span up to MAX_MERGE
        // descriptors, so a busy conn can still move ~PER_CONN_READS ×
        // (MAX_MERGE × per-desc) bytes between IRQ flushes, while leaving
        // budget for other conns.
        const PER_CONN_READS: u16 = 16;

        // Batch headroom reserved for the channel drain that follows this
        // pass: `guest_tx` carries the intercept's ACK frames and the
        // bridge's retransmissions for these very flows. One continuously
        // readable conn can otherwise consume the entire batch
        // (PER_CONN_READS × MAX_MERGE == BATCH_SIZE) every cycle and
        // starve a stalled sibling's recovery frames indefinitely.
        const CHANNEL_RESERVE: usize = 64;
        let inline_cap = BATCH_SIZE - CHANNEL_RESERVE;

        // Max descriptors per `readv` (upper bound on num_buffers stamped
        // into the first descriptor's virtio-net header).
        const MAX_MERGE: usize = 16;

        // Cap on total payload per frame so the IPv4 total_length field
        // (u16) doesn't overflow. 60000 = 60040 with Eth/IP/TCP headers,
        // leaving ~5 KB of headroom under the 65535 limit.
        const MAX_FRAME_PAYLOAD: usize = 60000;

        // Scratch buffers reused across iterations (stack-allocated).
        let mut head_indices: [u16; MAX_MERGE] = [0; MAX_MERGE];
        let mut desc_ptrs: [*mut u8; MAX_MERGE] = [std::ptr::null_mut(); MAX_MERGE];
        let mut desc_lens: [usize; MAX_MERGE] = [0; MAX_MERGE];
        let mut completions: [(u16, u32); MAX_MERGE] = [(0, 0); MAX_MERGE];

        for tc in inline_conns.iter_mut() {
            if !tc.readable {
                continue;
            }
            let conn = &mut tc.conn;
            let mut per_conn = 0u16;
            loop {
                if (*batch as usize) >= inline_cap {
                    break;
                }
                if per_conn >= PER_CONN_READS {
                    break;
                }

                // Never send beyond the guest's advertised receive window:
                // the budget bounds the burst toward the guest-internal
                // backlog and the shared retransmission ring alike. A
                // window-limited conn is revisited next pass, once the
                // guest's ACKs (via the datapath intercept) reopen it.
                let budget = conn.send_budget() as usize;
                if budget == 0 {
                    break;
                }

                // Gather up to MAX_MERGE buffers into the scratch arrays.
                // The pops advance the avail cursor speculatively; guest
                // memory stays untouched, and the cursor is rewound to
                // exactly what the readv consumed before publishing.
                let gather_start = queue.last_avail_idx();
                let mut count = 0usize;
                let mut total_iov_cap = 0usize;

                while count < MAX_MERGE {
                    let cursor_before = queue.last_avail_idx();
                    let Some(head_idx) = queue.next_avail_head() else {
                        break;
                    };

                    // Only the head descriptor of each avail entry is used:
                    // under MRG_RXBUF the frame spans whole entries, and the
                    // guest posts single-descriptor RX buffers.
                    let Some(desc) = queue.chain_iter(head_idx).next() else {
                        queue.set_last_avail_idx(cursor_before);
                        break;
                    };
                    let buf_len = desc.len as usize;
                    let min_len = if count == 0 {
                        inline_conn::TOTAL_HDR_LEN + 1
                    } else {
                        1
                    };
                    // Not device-writable or too small — we can't use this
                    // entry. Leave it for the guest; we'll revisit on the
                    // next pass once it reposts.
                    if !desc.is_write() || buf_len < min_len {
                        queue.set_last_avail_idx(cursor_before);
                        break;
                    }
                    let Some(off) = queue.mem().gpa_to_offset(desc.addr as usize, buf_len) else {
                        queue.set_last_avail_idx(cursor_before);
                        break;
                    };

                    let iov_cap = if count == 0 {
                        buf_len - inline_conn::TOTAL_HDR_LEN
                    } else {
                        buf_len
                    };
                    // Stop growing the frame if the next descriptor would
                    // push us past MAX_FRAME_PAYLOAD. Always admit the first
                    // descriptor so we can at least emit a 1-byte frame.
                    if count > 0 && total_iov_cap + iov_cap > MAX_FRAME_PAYLOAD {
                        queue.set_last_avail_idx(cursor_before);
                        break;
                    }

                    // SAFETY: gpa_to_offset validated bounds. Each descriptor
                    // buffer is exclusive to the device until the used ring
                    // is advanced past it.
                    let ptr = unsafe { queue.mem().ptr().add(off) };

                    head_indices[count] = head_idx;
                    desc_ptrs[count] = ptr;
                    desc_lens[count] = buf_len;
                    total_iov_cap += iov_cap;
                    count += 1;
                }

                if count == 0 {
                    if !queue.has_avail() {
                        // Ring fully drained — nothing for any conn.
                        return;
                    }
                    // Head entry unusable; try the next conn.
                    break;
                }

                // Build iovecs from raw pointers. We constructed each slice
                // from a distinct descriptor buffer region, so the slices
                // are non-overlapping even though the borrow checker can't
                // see that.
                let mut iovs: [IoSliceMut<'_>; MAX_MERGE] = std::array::from_fn(|_| {
                    // Placeholder — overwritten below for slots < count.
                    IoSliceMut::new(&mut [])
                });
                // Clamp iovec capacities to the window budget so a single
                // readv can never pull more than the guest may receive. The
                // clamped capacities also drive the per-descriptor byte
                // distribution below — readv fills iovs in order at exactly
                // these sizes.
                let mut iov_caps = [0usize; MAX_MERGE];
                let mut budget_left = budget;
                let mut iov_count = 0usize;
                for i in 0..count {
                    let (start, full_cap) = if i == 0 {
                        (
                            inline_conn::TOTAL_HDR_LEN,
                            desc_lens[i] - inline_conn::TOTAL_HDR_LEN,
                        )
                    } else {
                        (0, desc_lens[i])
                    };
                    let cap = full_cap.min(budget_left);
                    if cap == 0 {
                        break;
                    }
                    budget_left -= cap;
                    iov_caps[i] = cap;
                    // SAFETY: desc_ptrs[i] points into the VM-lifetime
                    // guest mmap (bounds checked by gpa_to_offset above).
                    // The buffer is device-owned until we advance used_idx,
                    // and each pointer addresses a distinct descriptor.
                    let slice =
                        unsafe { std::slice::from_raw_parts_mut(desc_ptrs[i].add(start), cap) };
                    iovs[i] = IoSliceMut::new(slice);
                    iov_count = i + 1;
                }

                #[cfg(test)]
                self.waiter.record_readv();
                let read_result = conn.stream.read_vectored(&mut iovs[..iov_count]);
                match read_result {
                    Ok(0) => {
                        tracing::debug!(
                            "inline {}:{}->{}:{} host EOF",
                            conn.remote_ip,
                            conn.remote_port,
                            conn.guest_ip,
                            conn.guest_port
                        );
                        conn.host_eof = true;
                        tc.readable = false;

                        // Consume only the first buffer for the FIN frame;
                        // the rest of the gather goes back to the guest.
                        queue.set_last_avail_idx(gather_start.wrapping_add(1));

                        // SAFETY: first descriptor buffer is exclusive to us.
                        let first_buf =
                            unsafe { std::slice::from_raw_parts_mut(desc_ptrs[0], desc_lens[0]) };
                        inline_conn::write_fin_headers(first_buf, conn);
                        // Record the FIN position so the bridge retransmits
                        // a lost FIN like any other in-flight byte.
                        conn.retx.lock().unwrap().2 = Some(conn.our_seq.load(Ordering::Relaxed));
                        conn.our_seq.fetch_add(1, Ordering::Relaxed);

                        *fire |=
                            queue.push_used(head_indices[0], inline_conn::TOTAL_HDR_LEN as u32);
                        *batch += 1;
                        *packets += 1;
                        break;
                    }
                    Ok(n) => {
                        // Distribute the n bytes across the iovecs. readv
                        // fills iov[0] to capacity before spilling into
                        // iov[1], etc.
                        let mut remaining = n;
                        let mut num_used = 0usize;
                        let mut per_desc_len = [0usize; MAX_MERGE];
                        for i in 0..iov_count {
                            if remaining == 0 {
                                break;
                            }
                            let filled = remaining.min(iov_caps[i]);
                            per_desc_len[i] = filled;
                            remaining -= filled;
                            num_used = i + 1;
                        }

                        // Stamp the first descriptor's header with
                        // num_buffers = num_used and payload_len = n.
                        // SAFETY: first descriptor is exclusive to us.
                        let first_buf =
                            unsafe { std::slice::from_raw_parts_mut(desc_ptrs[0], desc_lens[0]) };
                        inline_conn::write_inline_headers(first_buf, conn, n, num_used as u16);

                        // Advance the shared atomic so ACK frames emitted by
                        // the datapath carry the correct seq value.
                        conn.our_seq.fetch_add(n as u32, Ordering::Relaxed);

                        // Tee the sent bytes into the shared retransmission
                        // ring: the bridge drains it as the guest ACKs and
                        // re-emits from it on dup-ACK/RTO — the path beyond
                        // guest eth0 drops under burst, and without this a
                        // single lost frame wedged the flow forever. The tee
                        // comes AFTER the seq advance so the ring never runs
                        // ahead of SND.NXT: a bridge poll racing this window
                        // may retransmit short (repaired by the next RTO),
                        // never bytes the guest hasn't been sent.
                        {
                            let mut ring = conn.retx.lock().unwrap();
                            let mut copied = 0usize;
                            for i in 0..num_used {
                                let start = if i == 0 {
                                    inline_conn::TOTAL_HDR_LEN
                                } else {
                                    0
                                };
                                let take = per_desc_len[i].min(n - copied);
                                if take == 0 {
                                    break;
                                }
                                // SAFETY: same device-owned descriptor
                                // buffers readv just filled; still exclusive
                                // to us until the used publish below.
                                let payload = unsafe {
                                    std::slice::from_raw_parts(desc_ptrs[i].add(start), take)
                                };
                                ring.1.extend(payload);
                                copied += take;
                            }
                        }

                        // Return the gathered-but-unfilled buffers, then
                        // publish one used entry per consumed buffer. The
                        // first entry also accounts for the 66-byte header
                        // written in-place.
                        queue.set_last_avail_idx(gather_start.wrapping_add(num_used as u16));
                        for i in 0..num_used {
                            let entry_len = if i == 0 {
                                inline_conn::TOTAL_HDR_LEN + per_desc_len[0]
                            } else {
                                per_desc_len[i]
                            };
                            completions[i] = (head_indices[i], entry_len as u32);
                        }
                        *fire |= queue.push_used_batch(&completions[..num_used]);

                        *batch += num_used as u16;
                        // One frame, however many buffers it spanned.
                        *packets += 1;
                        per_conn += 1;
                        // Continue — try another readv on this conn.
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        queue.set_last_avail_idx(gather_start);
                        tc.readable = false;
                        break;
                    }
                    Err(e) => {
                        // Upstream died mid-stream — propagate as RST. Data
                        // may be lost, so a FIN would let the guest mistake
                        // the truncated stream for a complete one, and no
                        // frame at all leaves the guest ESTABLISHED forever
                        // (ABX-431). Mirrors the EOF branch above: consume
                        // only the first buffer, return the rest.
                        tracing::debug!(
                            "inline {}:{}->{}:{} error, RST to guest: {e}",
                            conn.remote_ip,
                            conn.remote_port,
                            conn.guest_ip,
                            conn.guest_port
                        );
                        conn.host_eof = true;
                        tc.readable = false;
                        // RST-terminated: the guest sends no further frames
                        // for this flow, so tell the bridge to reap its
                        // inline-owned entry (clean EOF leaves it alive for
                        // the guest's close handshake instead).
                        conn.dead.store(true, Ordering::Relaxed);
                        queue.set_last_avail_idx(gather_start.wrapping_add(1));

                        // SAFETY: first descriptor buffer is exclusive to us.
                        let first_buf =
                            unsafe { std::slice::from_raw_parts_mut(desc_ptrs[0], desc_lens[0]) };
                        inline_conn::write_rst_headers(first_buf, conn);

                        *fire |=
                            queue.push_used(head_indices[0], inline_conn::TOTAL_HDR_LEN as u32);
                        *batch += 1;
                        *packets += 1;
                        break;
                    }
                }
            }
        }
    }

    /// Fires the coalesced interrupt for a batch of injections.
    ///
    /// `fire` is the OR of the per-push suppression decisions from
    /// [`SplitQueue::push_used`] / [`SplitQueue::push_used_batch`] since the
    /// last flush — with EVENT_IDX negotiated the pushes consult the guest's
    /// `used_event` (skipping the `hv_vcpus_exit` + `hv_gic_set_spi` +
    /// `pthread_cond_signal` chain when the driver is already polling, which
    /// profiling showed dominating rx-inject CPU under multi-flow load);
    /// without it they honor `VRING_AVAIL_F_NO_INTERRUPT`.
    ///
    /// Also republishes `avail_event = the guest's current avail.idx`: this
    /// thread polls and never needs a guest kick, so the widest suppression
    /// window is correct — unlike drain-then-sleep consumers, which publish
    /// their consumed cursor via `write_avail_event`.
    fn flush_interrupt(&self, queue: &SplitQueue, fire: bool) {
        if self.event_idx_enabled {
            queue.write_avail_event_current();
        }

        if fire {
            (self.complete_io)();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn park_idle(
    rx: &Receiver<Vec<u8>>,
    conn_rx: &Receiver<InlineConn>,
    running: &AtomicBool,
    waiter: &mut InjectWaiter,
    inline_conns: &mut Vec<TrackedConn>,
    next_conn_token: &mut u64,
    watches: &mut Vec<FdWatch>,
    ready_fds: &mut Vec<RawFd>,
    pending_frame: &mut Option<Vec<u8>>,
    backpressure_backoff_us: &mut u32,
) -> ParkOutcome {
    loop {
        waiter.arm_park();

        if !running.load(Ordering::SeqCst) {
            waiter.disarm_and_drain();
            return ParkOutcome::Shutdown;
        }

        let mut got_conn = false;
        while let Ok(conn) = conn_rx.try_recv() {
            tracing::debug!(
                "inline conn added: {}:{} -> {}:{}",
                conn.remote_ip,
                conn.remote_port,
                conn.guest_ip,
                conn.guest_port,
            );
            inline_conns.push(allocate_tracked_conn(conn, next_conn_token));
            got_conn = true;
        }
        if got_conn {
            waiter.disarm_and_drain();
            return ParkOutcome::WokeUnpolled;
        }

        match rx.try_recv() {
            Ok(frame) => {
                *pending_frame = Some(frame);
                waiter.disarm_and_drain();
                return ParkOutcome::WokeUnpolled;
            }
            Err(TryRecvError::Disconnected) => {
                waiter.disarm_and_drain();
                return ParkOutcome::Disconnected;
            }
            Err(TryRecvError::Empty) => {}
        }

        prune_inline_conns(inline_conns, waiter);

        watches.clear();
        watches.reserve(inline_conns.len());
        let mut has_backpressure = false;
        for tc in inline_conns.iter_mut() {
            let enabled = if !tc.readable {
                true
            } else {
                let mut probe = [0u8; 1];
                if matches!(
                    tc.stream.peek(&mut probe),
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                ) {
                    tc.readable = false;
                    true
                } else {
                    false
                }
            };
            if !enabled {
                has_backpressure = true;
            }
            watches.push(FdWatch {
                fd: tc.stream.as_raw_fd(),
                token: tc.token,
                enabled,
            });
        }

        let timeout = if has_backpressure {
            let wait_us = *backpressure_backoff_us;
            *backpressure_backoff_us = (*backpressure_backoff_us)
                .saturating_mul(2)
                .min(BACKPRESSURE_MAX_US);
            Some(Duration::from_micros(u64::from(wait_us)))
        } else {
            *backpressure_backoff_us = BACKPRESSURE_MIN_US;
            Some(IDLE_SAFETY_TIMEOUT)
        };

        match waiter.wait_ready(watches, timeout, ready_fds) {
            Ok(true) => {
                mark_ready_conns(inline_conns, ready_fds);
                return ParkOutcome::WokePolled;
            }
            Ok(false) => {
                if has_backpressure {
                    return ParkOutcome::WokePolled;
                }
            }
            Err(e) => {
                tracing::warn!("rx-inject idle wait failed: {e}");
                for tc in inline_conns.iter_mut() {
                    tc.readable = true;
                }
                return ParkOutcome::WokePolled;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::sync::atomic::AtomicU32;

    use super::*;

    const RAM: usize = 0x4_0000; // 256 KiB
    const SIZE: u16 = 8;
    const DESC_OFF: usize = 0x1000;
    const AVAIL_OFF: usize = 0x2000;
    const USED_OFF: usize = 0x3000;
    const DATA_OFF: usize = 0x8000;

    struct TestRam {
        buf: Vec<u8>,
    }

    impl TestRam {
        fn new() -> Self {
            Self {
                buf: vec![0u8; RAM],
            }
        }

        fn cfg(&self) -> QueueConfig {
            QueueConfig {
                desc_addr: DESC_OFF as u64,
                avail_addr: AVAIL_OFF as u64,
                used_addr: USED_OFF as u64,
                size: SIZE,
                ready: true,
                gpa_base: 0,
            }
        }

        fn mem(&mut self) -> Arc<GuestMemWriter> {
            // SAFETY: buf outlives every queue/thread built in these tests;
            // access is single-threaded.
            unsafe {
                Arc::new(GuestMemWriter::new(
                    self.buf.as_mut_ptr(),
                    self.buf.len(),
                    0,
                ))
            }
        }

        /// Posts a writable single-descriptor RX buffer of `len` bytes at
        /// avail position `pos` using descriptor index `pos`.
        fn post_rx_buffer(&mut self, pos: u16, len: u32) {
            let data_gpa = (DATA_OFF + pos as usize * 0x1000) as u64;
            let base = DESC_OFF + pos as usize * 16;
            self.buf[base..base + 8].copy_from_slice(&data_gpa.to_le_bytes());
            self.buf[base + 8..base + 12].copy_from_slice(&len.to_le_bytes());
            self.buf[base + 12..base + 14].copy_from_slice(&2u16.to_le_bytes()); // WRITE
            self.buf[base + 14..base + 16].copy_from_slice(&0u16.to_le_bytes());
            let ring = AVAIL_OFF + 4 + pos as usize * 2;
            self.buf[ring..ring + 2].copy_from_slice(&pos.to_le_bytes());
        }

        fn set_avail_idx(&mut self, idx: u16) {
            self.buf[AVAIL_OFF + 2..AVAIL_OFF + 4].copy_from_slice(&idx.to_le_bytes());
        }

        fn used_idx(&self) -> u16 {
            u16::from_le_bytes([self.buf[USED_OFF + 2], self.buf[USED_OFF + 3]])
        }

        fn used_entry(&self, slot: usize) -> (u32, u32) {
            let base = USED_OFF + 4 + slot * 8;
            (
                u32::from_le_bytes(self.buf[base..base + 4].try_into().unwrap()),
                u32::from_le_bytes(self.buf[base + 4..base + 8].try_into().unwrap()),
            )
        }

        fn buffer(&self, pos: u16, len: usize) -> &[u8] {
            let off = DATA_OFF + pos as usize * 0x1000;
            &self.buf[off..off + len]
        }
    }

    /// Connected loopback TCP pair; the read side is non-blocking like a
    /// promoted fast-path socket.
    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let writer = TcpStream::connect(addr).unwrap();
        let (reader, _) = listener.accept().unwrap();
        reader.set_nonblocking(true).unwrap();
        (writer, reader)
    }

    fn inline_conn(reader: TcpStream) -> InlineConn {
        InlineConn {
            stream: reader,
            remote_ip: Ipv4Addr::new(93, 184, 216, 34),
            guest_ip: Ipv4Addr::new(192, 168, 66, 2),
            remote_port: 443,
            guest_port: 50000,
            our_seq: Arc::new(AtomicU32::new(1000)),
            last_ack: Arc::new(AtomicU32::new(2000)),
            guest_acked: Arc::new(AtomicU32::new(1000)),
            guest_window: Arc::new(AtomicU32::new(u32::MAX)),
            gw_mac: [0x02, 0, 0, 0, 0, 1],
            guest_mac: [0x02, 0, 0, 0, 0, 2],
            host_eof: false,
            dead: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            retx: Arc::new(std::sync::Mutex::new((
                1000,
                std::collections::VecDeque::new(),
                None,
            ))),
        }
    }

    fn inject_thread(ram: &mut TestRam, event_idx: bool) -> RxInjectThread {
        let (_frame_tx, frame_rx) = crossbeam_channel::unbounded();
        let (_conn_tx, conn_rx) = crossbeam_channel::unbounded();
        let (_waker, waiter) = crate::wake::pair().unwrap();
        RxInjectThread {
            rx: frame_rx,
            conn_rx,
            guest_mem: ram.mem(),
            queue: ram.cfg(),
            complete_io: Arc::new(|| {}),
            running: Arc::new(AtomicBool::new(true)),
            event_idx_enabled: event_idx,
            waiter,
            stamp_gso: true,
        }
    }

    /// Waits until the reader side has the full payload buffered so a single
    /// `readv` consumes it deterministically.
    fn wait_buffered(reader: &TcpStream, len: usize) {
        let mut probe = vec![0u8; len];
        for _ in 0..500 {
            if let Ok(n) = reader.peek(&mut probe) {
                if n >= len {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("payload never fully buffered on loopback");
    }

    #[test]
    fn inline_read_spans_buffers_and_publishes_batch() {
        let mut ram = TestRam::new();
        // Buffers: 100 (34 payload after the 66-byte header), 200, 300, and a
        // spare that must stay unconsumed.
        ram.post_rx_buffer(0, 100);
        ram.post_rx_buffer(1, 200);
        ram.post_rx_buffer(2, 300);
        ram.post_rx_buffer(3, 4096);
        ram.set_avail_idx(4);

        let mut thread = inject_thread(&mut ram, false);
        let mut queue = SplitQueue::new(
            Arc::clone(&thread.guest_mem),
            0,
            &thread.queue,
            thread.event_idx_enabled,
        );

        let (mut writer, reader) = tcp_pair();
        let payload: Vec<u8> = (0..500u16).map(|i| i as u8).collect();
        writer.write_all(&payload).unwrap();
        writer.flush().unwrap();
        wait_buffered(&reader, payload.len());

        let mut conns = vec![TrackedConn::new(inline_conn(reader), 1)];
        let (mut batch, mut packets_batch, mut fire) = (0u16, 0u16, false);
        thread.poll_inline_conns(
            &mut queue,
            &mut conns,
            &mut batch,
            &mut packets_batch,
            &mut fire,
        );

        // 500 bytes over caps [34, 200, 300] -> per-desc [34, 200, 266].
        assert_eq!(batch, 3);
        assert!(fire, "no EVENT_IDX: completed pushes request the IRQ");
        assert_eq!(ram.used_idx(), 3);
        assert_eq!(ram.used_entry(0), (0, 66 + 34));
        assert_eq!(ram.used_entry(1), (1, 200));
        assert_eq!(ram.used_entry(2), (2, 266));
        assert_eq!(queue.last_avail_idx(), 3, "spare buffer stays available");

        // First buffer: 66-byte header, then the first 34 payload bytes.
        let first = ram.buffer(0, 100);
        assert_eq!(
            u16::from_le_bytes([first[10], first[11]]),
            3,
            "num_buffers spans the merge"
        );
        assert_eq!(&first[66..100], &payload[..34]);
        assert_eq!(ram.buffer(1, 200), &payload[34..234]);
        assert_eq!(&ram.buffer(2, 300)[..266], &payload[234..500]);

        // seq advanced by the payload length.
        assert_eq!(
            conns[0].our_seq.load(Ordering::Relaxed),
            1000 + payload.len() as u32
        );

        // Every sent byte is teed into the shared retransmission ring, in
        // order across the descriptor spans, so the bridge can re-emit on
        // dup-ACK/RTO.
        {
            let ring = conns[0].retx.lock().unwrap();
            assert_eq!(ring.0, 1000, "ring base is the promoted seq");
            assert_eq!(
                ring.1.iter().copied().collect::<Vec<u8>>(),
                payload,
                "teed bytes match the sent payload"
            );
            assert_eq!(ring.2, None, "no FIN yet");
        }

        // Nothing more buffered: a second poll consumes nothing.
        let (mut batch2, mut packets_batch2, mut fire2) = (0u16, 0u16, false);
        thread.poll_inline_conns(
            &mut queue,
            &mut conns,
            &mut batch2,
            &mut packets_batch2,
            &mut fire2,
        );
        assert_eq!(batch2, 0);
        assert!(!fire2);
        assert_eq!(ram.used_idx(), 3);
        assert_eq!(queue.last_avail_idx(), 3);
    }

    #[test]
    fn eof_emits_fin_and_returns_extra_gathered_buffers() {
        let mut ram = TestRam::new();
        ram.post_rx_buffer(0, 4096);
        ram.post_rx_buffer(1, 4096);
        ram.set_avail_idx(2);

        let mut thread = inject_thread(&mut ram, false);
        let mut queue = SplitQueue::new(
            Arc::clone(&thread.guest_mem),
            0,
            &thread.queue,
            thread.event_idx_enabled,
        );

        let (writer, reader) = tcp_pair();
        drop(writer); // immediate EOF
        // Wait until the FIN is visible (peek returns Ok(0)) so the poll
        // below deterministically takes the EOF path.
        let mut probe = [0u8; 1];
        for _ in 0..500 {
            match reader.peek(&mut probe) {
                Ok(0) => break,
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }

        let mut conns = vec![TrackedConn::new(inline_conn(reader), 1)];
        let (mut batch, mut packets_batch, mut fire) = (0u16, 0u16, false);
        thread.poll_inline_conns(
            &mut queue,
            &mut conns,
            &mut batch,
            &mut packets_batch,
            &mut fire,
        );

        assert!(conns[0].host_eof);
        assert_eq!(batch, 1);
        assert_eq!(ram.used_idx(), 1, "only the FIN frame was published");
        assert_eq!(
            queue.last_avail_idx(),
            1,
            "the second gathered buffer went back to the guest"
        );
        assert_eq!(
            ram.used_entry(0),
            (0, inline_conn::TOTAL_HDR_LEN as u32),
            "FIN is a headers-only frame"
        );
        // FIN consumed one sequence number.
        assert_eq!(conns[0].our_seq.load(Ordering::Relaxed), 1001);
        // TCP flags byte in the injected frame: FIN | ACK.
        let first = ram.buffer(0, inline_conn::TOTAL_HDR_LEN);
        assert_eq!(first[12 + 14 + 20 + 13], 0x11);
        // The FIN position is recorded in the shared ring so the bridge can
        // retransmit a lost FIN.
        assert_eq!(conns[0].retx.lock().unwrap().2, Some(1000));

        // Clean EOF must NOT mark the flow dead: the bridge entry stays
        // alive so the guest's ACK/FIN and half-close writes still reach
        // try_fast_path_intercept (only the error path sets `dead`).
        let dead = Arc::clone(&conns[0].dead);
        let (mut batch2, mut packets_batch2, mut fire2) = (0u16, 0u16, false);
        thread.poll_inline_conns(
            &mut queue,
            &mut conns,
            &mut batch2,
            &mut packets_batch2,
            &mut fire2,
        );
        assert!(conns.is_empty(), "EOF conn is pruned from the inject set");
        assert!(!dead.load(Ordering::Relaxed), "clean EOF must not set dead");
    }

    /// Upstream mid-stream death must reach the guest as a RST (a FIN would
    /// present the truncated stream as complete; silence leaves the guest
    /// ESTABLISHED forever) and must mark the shared `dead` flag so the
    /// bridge reaps its inline-owned entry (ABX-431).
    #[test]
    fn read_error_emits_rst_and_marks_dead() {
        let mut ram = TestRam::new();
        ram.post_rx_buffer(0, 4096);
        ram.post_rx_buffer(1, 4096);
        ram.set_avail_idx(2);

        let mut thread = inject_thread(&mut ram, false);
        let mut queue = SplitQueue::new(
            Arc::clone(&thread.guest_mem),
            0,
            &thread.queue,
            thread.event_idx_enabled,
        );

        let (writer, reader) = tcp_pair();
        // Abortive close: SO_LINGER(0) turns the peer's close into a RST,
        // so the next read on `reader` fails with ECONNRESET, not EOF.
        socket2::SockRef::from(&writer)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(writer);
        // Wait until the reset is visible to a read probe.
        let mut probe = [0u8; 1];
        for _ in 0..500 {
            match reader.peek(&mut probe) {
                Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => break,
                Ok(0) => break,
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }

        let mut conns = vec![TrackedConn::new(inline_conn(reader), 1)];
        let dead = Arc::clone(&conns[0].dead);
        let (mut batch, mut packets_batch, mut fire) = (0u16, 0u16, false);
        thread.poll_inline_conns(
            &mut queue,
            &mut conns,
            &mut batch,
            &mut packets_batch,
            &mut fire,
        );

        assert!(conns[0].host_eof);
        assert_eq!(batch, 1);
        assert_eq!(ram.used_idx(), 1, "only the RST frame was published");
        assert_eq!(
            queue.last_avail_idx(),
            1,
            "the second gathered buffer went back to the guest"
        );
        assert_eq!(
            ram.used_entry(0),
            (0, inline_conn::TOTAL_HDR_LEN as u32),
            "RST is a headers-only frame"
        );
        let first = ram.buffer(0, inline_conn::TOTAL_HDR_LEN);
        assert_eq!(
            first[12 + 14 + 20 + 13],
            0x14,
            "TCP flags must be RST | ACK"
        );
        // RST consumes no sequence number.
        assert_eq!(conns[0].our_seq.load(Ordering::Relaxed), 1000);

        // The error branch marks the conn dead immediately (unlike clean
        // EOF, which keeps the bridge entry alive for the guest's close
        // handshake); the next poll's prune pass drops it.
        assert!(dead.load(Ordering::Relaxed), "bridge reap flag must be set");
        let (mut batch2, mut packets_batch2, mut fire2) = (0u16, 0u16, false);
        thread.poll_inline_conns(
            &mut queue,
            &mut conns,
            &mut batch2,
            &mut packets_batch2,
            &mut fire2,
        );
        assert!(conns.is_empty(), "errored conn must be pruned");
    }

    struct LiveHarness {
        mem: Arc<GuestMemWriter>,
        frame_tx: Option<crate::wake::WakeSender<Vec<u8>>>,
        conn_tx: crate::wake::WakeSender<InlineConn>,
        waker: crate::wake::InjectWaker,
        running: Arc<AtomicBool>,
        irq_rx: Receiver<()>,
        irqs_fired: Arc<AtomicU32>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl LiveHarness {
        fn spawn(ring_size: u16, buf_len: u32) -> Self {
            Self::spawn_with_gso(ring_size, buf_len, true)
        }

        fn spawn_with_gso(ring_size: u16, buf_len: u32, stamp_gso: bool) -> Self {
            let mut backing = vec![0u8; RAM].into_boxed_slice();
            for pos in 0..ring_size {
                let data_gpa = (DATA_OFF + pos as usize * 0x800) as u64;
                let base = DESC_OFF + pos as usize * 16;
                backing[base..base + 8].copy_from_slice(&data_gpa.to_le_bytes());
                backing[base + 8..base + 12].copy_from_slice(&buf_len.to_le_bytes());
                backing[base + 12..base + 14].copy_from_slice(&2u16.to_le_bytes());
                let slot = AVAIL_OFF + 4 + pos as usize * 2;
                backing[slot..slot + 2].copy_from_slice(&pos.to_le_bytes());
            }
            backing[AVAIL_OFF + 2..AVAIL_OFF + 4].copy_from_slice(&ring_size.to_le_bytes());

            let ptr = backing.as_mut_ptr();
            let len = backing.len();
            // SAFETY: `backing` is a heap allocation whose address and length
            // remain fixed until `GuestMemWriter` drops its `_owner`.
            let mem = unsafe { Arc::new(GuestMemWriter::with_owner(ptr, len, 0, backing)) };
            let (waker, waiter) = crate::wake::pair().unwrap();
            let (frame_tx, frame_rx) = crate::wake::WakeSender::bounded(256, waker.clone());
            let (conn_tx, conn_rx) = crate::wake::WakeSender::bounded(32, waker.clone());
            let (irq_tx, irq_rx) = crossbeam_channel::unbounded();
            let irqs_fired = Arc::new(AtomicU32::new(0));
            let irqs_cb = Arc::clone(&irqs_fired);
            let running = Arc::new(AtomicBool::new(true));

            let thread = RxInjectThread {
                rx: frame_rx,
                conn_rx,
                guest_mem: Arc::clone(&mem),
                queue: QueueConfig {
                    desc_addr: DESC_OFF as u64,
                    avail_addr: AVAIL_OFF as u64,
                    used_addr: USED_OFF as u64,
                    size: ring_size,
                    ready: true,
                    gpa_base: 0,
                },
                complete_io: Arc::new(move || {
                    irqs_cb.fetch_add(1, Ordering::SeqCst);
                    let _ = irq_tx.send(());
                }),
                running: Arc::clone(&running),
                event_idx_enabled: false,
                waiter,
                stamp_gso,
            };
            let handle = std::thread::spawn(move || thread.run());
            Self {
                mem,
                frame_tx: Some(frame_tx),
                conn_tx,
                waker,
                running,
                irq_rx,
                irqs_fired,
                handle: Some(handle),
            }
        }

        fn wait_parked(&self, min_count: u64) {
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if self.waker.is_parked() && self.waker.park_count() >= min_count {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("rx-inject did not enter idle park within 500ms");
        }

        fn used_idx(&self) -> u16 {
            self.mem.read_u16(USED_OFF + 2)
        }

        fn slot_bytes(&self, pos: u16, len: usize) -> Vec<u8> {
            let off = DATA_OFF + pos as usize * 0x800;
            self.mem.slice(off, len).unwrap().to_vec()
        }

        fn stop_and_join(&mut self) -> Duration {
            let start = Instant::now();
            self.running.store(false, Ordering::SeqCst);
            self.waker.wake();
            if let Some(h) = self.handle.take() {
                h.join().unwrap();
            }
            start.elapsed()
        }
    }

    impl Drop for LiveHarness {
        fn drop(&mut self) {
            self.running.store(false, Ordering::SeqCst);
            self.waker.wake();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn idle_park_without_inline_conns_wakes_on_frame_and_shutdown() {
        let mut h = LiveHarness::spawn(8, 2048);
        h.wait_parked(1);
        let parks_before = h.waker.park_count();

        // Remain completely idle for 40ms (400 old 100us poll intervals).
        std::thread::sleep(Duration::from_millis(40));
        assert!(h.waker.is_parked(), "must remain parked while idle");
        assert_eq!(h.waker.park_count(), parks_before, "zero idle wakeups");

        // Frame send wakes parked thread immediately.
        let send_at = Instant::now();
        h.frame_tx
            .as_ref()
            .unwrap()
            .try_send(vec![0x5Au8; 64])
            .unwrap();
        h.irq_rx.recv_timeout(Duration::from_millis(200)).unwrap();
        assert!(send_at.elapsed() < Duration::from_millis(100));
        assert_eq!(h.used_idx(), 1);
        assert_eq!(&h.slot_bytes(0, 12 + 64)[12..], &[0x5Au8; 64]);

        // Re-parks after quiet drain, then wakes immediately on shutdown.
        h.wait_parked(parks_before + 1);
        assert!(h.stop_and_join() < Duration::from_millis(100));

        // Channel disconnect while parked also wakes and exits immediately.
        let mut h2 = LiveHarness::spawn(8, 2048);
        h2.wait_parked(1);
        let drop_at = Instant::now();
        drop(h2.frame_tx.take());
        h2.handle.take().unwrap().join().unwrap();
        assert!(drop_at.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn idle_park_with_open_inline_sockets_does_not_spin_and_wakes_promptly() {
        let mut h = LiveHarness::spawn(16, 2048);
        let (mut writer1, reader1) = tcp_pair();
        let (writer2, reader2) = tcp_pair();
        h.conn_tx.try_send(inline_conn(reader1)).unwrap();
        h.conn_tx.try_send(inline_conn(reader2)).unwrap();

        h.wait_parked(1);
        // Settle once both promoted sockets have been accepted and parked.
        std::thread::sleep(Duration::from_millis(5));
        h.wait_parked(1);
        let parks_before = h.waker.park_count();

        // 50ms with two open idle TCP sockets must produce zero poll wakeups.
        std::thread::sleep(Duration::from_millis(50));
        assert!(h.waker.is_parked(), "open idle sockets must stay parked");
        assert_eq!(
            h.waker.park_count(),
            parks_before,
            "open idle inline TCP sockets must not cause 100us polling"
        );

        // Socket data wakes OS kqueue/poll directly without ringing `waker`.
        let write_at = Instant::now();
        writer1.write_all(b"hello-inline").unwrap();
        writer1.flush().unwrap();
        h.irq_rx.recv_timeout(Duration::from_millis(200)).unwrap();
        assert!(write_at.elapsed() < Duration::from_millis(100));
        assert_eq!(h.used_idx(), 1);
        assert_eq!(
            &h.slot_bytes(0, inline_conn::TOTAL_HDR_LEN + 12)[inline_conn::TOTAL_HDR_LEN..],
            b"hello-inline"
        );

        // Re-park with sockets still open, then wake via channel frame.
        let parks_after_sock = h.waker.park_count();
        h.wait_parked(parks_after_sock + 1);
        h.frame_tx
            .as_ref()
            .unwrap()
            .try_send(vec![0xCCu8; 60])
            .unwrap();
        h.irq_rx.recv_timeout(Duration::from_millis(200)).unwrap();
        assert_eq!(h.used_idx(), 2);
        assert_eq!(&h.slot_bytes(1, 12 + 60)[12..], &[0xCCu8; 60]);

        // Re-park, then close remote peer2 -> EOF wakes and injects FIN|ACK.
        let parks_after_chan = h.waker.park_count();
        h.wait_parked(parks_after_chan + 1);
        drop(writer2);
        h.irq_rx.recv_timeout(Duration::from_millis(200)).unwrap();
        assert_eq!(h.used_idx(), 3);
        assert_eq!(h.slot_bytes(2, inline_conn::TOTAL_HDR_LEN)[46 + 13], 0x11);

        assert!(h.stop_and_join() < Duration::from_millis(100));
    }

    #[test]
    fn coalesce_batching_remains_intact_under_burst_load() {
        let mut h = LiveHarness::spawn(64, 2048);
        h.wait_parked(1);

        let tx = h.frame_tx.as_ref().unwrap();
        for seq in 0..48u8 {
            tx.try_send(vec![seq; 64]).unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        while h.used_idx() < 48 && Instant::now() < deadline {
            let _ = h.irq_rx.recv_timeout(Duration::from_millis(10));
        }
        assert_eq!(h.used_idx(), 48, "all burst frames delivered");
        for seq in 0..48u16 {
            assert_eq!(h.slot_bytes(seq, 13)[12], seq as u8);
        }
        let irqs = h.irqs_fired.load(Ordering::SeqCst);
        assert!(
            (1..24).contains(&irqs),
            "expected coalesced batching across 48-frame burst, got {irqs} IRQs"
        );

        // Returns cleanly to event-driven idle park after burst drains.
        let parks_now = h.waker.park_count();
        h.wait_parked(parks_now);
        assert!(h.stop_and_join() < Duration::from_millis(100));
    }

    #[test]
    fn channel_frame_wakeups_do_not_readv_scan_idle_inline_sockets() {
        const IDLE_CONNS: usize = 17;
        const CHANNEL_WAKES: u16 = 40;

        let mut h = LiveHarness::spawn(128, 2048);
        let mut writers = Vec::with_capacity(IDLE_CONNS);
        for _ in 0..IDLE_CONNS {
            let (writer, reader) = tcp_pair();
            writers.push(writer);
            h.conn_tx.try_send(inline_conn(reader)).unwrap();
        }

        // Wait until all 17 promoted sockets have performed their initial
        // handoff drain (1 readv -> WouldBlock each) and parked in kqueue/poll.
        let deadline = Instant::now() + Duration::from_millis(500);
        while h.waker.readv_count() < IDLE_CONNS as u64 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        h.wait_parked(1);
        std::thread::sleep(Duration::from_millis(5));
        h.wait_parked(1);
        let baseline_readvs = h.waker.readv_count();
        assert_eq!(
            baseline_readvs, IDLE_CONNS as u64,
            "each promoted socket performs exactly one initial WouldBlock drain"
        );

        // Send 40 periodic channel frames waking `rx-inject` via pipe_rd;
        // none of the 17 idle TCP sockets may be polled with `readv`.
        let tx = h.frame_tx.as_ref().unwrap();
        for seq in 0..CHANNEL_WAKES {
            let parks = h.waker.park_count();
            tx.try_send(vec![(seq & 0xFF) as u8; 64]).unwrap();
            h.irq_rx.recv_timeout(Duration::from_millis(200)).unwrap();
            h.wait_parked(parks + 1);
        }
        assert_eq!(h.used_idx(), CHANNEL_WAKES);
        assert_eq!(
            h.waker.readv_count(),
            baseline_readvs,
            "channel-frame wakeups must issue zero readv calls against idle inline sockets"
        );

        // Now write data on a single socket (#9 of 17): only that socket is
        // read (1 payload readv + 1 trailing WouldBlock readv = +2 total).
        writers[9].write_all(b"targeted-wake").unwrap();
        writers[9].flush().unwrap();
        h.irq_rx.recv_timeout(Duration::from_millis(200)).unwrap();
        assert_eq!(h.used_idx(), CHANNEL_WAKES + 1);
        assert_eq!(
            &h.slot_bytes(CHANNEL_WAKES, inline_conn::TOTAL_HDR_LEN + 13)
                [inline_conn::TOTAL_HDR_LEN..],
            b"targeted-wake"
        );
        assert_eq!(
            h.waker.readv_count(),
            baseline_readvs + 2,
            "only the single ready socket should be drained with readv"
        );

        assert!(h.stop_and_join() < Duration::from_millis(100));
    }

    #[test]
    fn backpressured_zero_window_conn_does_not_spin_and_resumes_when_window_opens() {
        let mut h = LiveHarness::spawn(16, 2048);
        let (mut writer, reader) = tcp_pair();
        let mut conn = inline_conn(reader);
        let guest_window = Arc::new(AtomicU32::new(0));
        conn.guest_window = Arc::clone(&guest_window);

        writer.write_all(b"window-gated").unwrap();
        writer.flush().unwrap();
        wait_buffered(&conn.stream, b"window-gated".len());

        h.conn_tx.try_send(conn).unwrap();
        h.wait_parked(1);
        std::thread::sleep(Duration::from_millis(10));

        // While guest_window == 0, nothing is injected and no readv is issued.
        assert_eq!(h.used_idx(), 0);
        assert_eq!(h.waker.readv_count(), 0);

        // Reopen window and wake (as a guest ACK frame would): buffered bytes
        // are injected immediately.
        guest_window.store(65535, Ordering::Release);
        h.waker.wake();
        h.irq_rx.recv_timeout(Duration::from_millis(200)).unwrap();
        assert_eq!(h.used_idx(), 1);
        assert_eq!(
            &h.slot_bytes(0, inline_conn::TOTAL_HDR_LEN + 12)[inline_conn::TOTAL_HDR_LEN..],
            b"window-gated"
        );

        assert!(h.stop_and_join() < Duration::from_millis(100));
    }

    #[test]
    fn continuous_channel_traffic_still_discovers_newly_readable_inline_socket() {
        let mut h = LiveHarness::spawn(128, 1024);
        let (_idle_writer, idle_reader) = tcp_pair();
        let (mut active_writer, active_reader) = tcp_pair();
        h.conn_tx.try_send(inline_conn(idle_reader)).unwrap();
        h.conn_tx.try_send(inline_conn(active_reader)).unwrap();

        let deadline = Instant::now() + Duration::from_millis(500);
        while h.waker.readv_count() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        h.wait_parked(1);
        let baseline_readvs = h.waker.readv_count();
        assert_eq!(baseline_readvs, 2);

        // Keep channel frames flowing every 50us (inside the 100..200us gather
        // window so `rx-inject` stays in active rounds without sleeping in
        // `wait_ready`) and write to `active_writer` mid-stream.
        let tx = h.frame_tx.as_ref().unwrap();
        for seq in 0..30u8 {
            tx.try_send(vec![0xA0 | (seq & 0x0F); 60]).unwrap();
            if seq == 10 {
                active_writer.write_all(b"mid-burst-inline").unwrap();
                active_writer.flush().unwrap();
            }
            std::thread::sleep(Duration::from_micros(50));
        }

        let wait_until = Instant::now() + Duration::from_millis(500);
        while h.used_idx() < 31 && Instant::now() < wait_until {
            let _ = h.irq_rx.recv_timeout(Duration::from_millis(10));
        }
        assert_eq!(
            h.used_idx(),
            31,
            "30 channel frames + 1 mid-burst inline frame"
        );
        // Only the active socket was read (+2 readvs: payload + WouldBlock);
        // the idle sibling remained untouched throughout the 30-frame stream.
        assert_eq!(h.waker.readv_count(), baseline_readvs + 2);

        assert!(h.stop_and_join() < Duration::from_millis(100));
    }

    #[test]
    fn dead_conn_pruned_inside_poll_inline_conns_unregisters_before_fd_reuse() {
        let mut ram = TestRam::new();
        ram.post_rx_buffer(0, 4096);
        ram.post_rx_buffer(1, 4096);
        ram.set_avail_idx(2);

        let mut thread = inject_thread(&mut ram, false);
        let mut queue = SplitQueue::new(
            Arc::clone(&thread.guest_mem),
            0,
            &thread.queue,
            thread.event_idx_enabled,
        );
        let mut next_token = 1u64;
        let mut watches = Vec::new();
        let mut ready_fds = Vec::new();

        // Promote `conn1`, let its initial readv hit WouldBlock, and register
        // its descriptor in `thread.waiter`.
        let (_writer1, reader1) = tcp_pair();
        #[cfg(target_os = "macos")]
        let target_fd = reader1.as_raw_fd();
        let dead_flag = Arc::new(AtomicBool::new(false));
        let mut conn1 = inline_conn(reader1);
        conn1.dead = Arc::clone(&dead_flag);
        let mut conns = vec![allocate_tracked_conn(conn1, &mut next_token)];

        let (mut batch, mut packets, mut fire) = (0u16, 0u16, false);
        thread.poll_inline_conns(&mut queue, &mut conns, &mut batch, &mut packets, &mut fire);
        assert!(!conns[0].readable);
        refresh_inline_readiness(&mut thread.waiter, &mut conns, &mut watches, &mut ready_fds);
        #[cfg(target_os = "macos")]
        assert!(
            thread.waiter.is_registered(target_fd),
            "idle socket must be cached in InjectWaiter"
        );

        // Simulate `TcpBridge` marking `conn1.dead = true` after Phase 0
        // `prune_inline_conns` and verify `poll_inline_conns` unregisters
        // `target_fd` from `thread.waiter` before closing `conn1.stream`.
        dead_flag.store(true, Ordering::Release);
        thread.poll_inline_conns(&mut queue, &mut conns, &mut batch, &mut packets, &mut fire);
        assert!(conns.is_empty(), "dead conn must be pruned");
        #[cfg(target_os = "macos")]
        assert!(
            !thread.waiter.is_registered(target_fd),
            "poll_inline_conns must unregister dead socket before closing its fd"
        );

        let (mut writer2, reader2) = tcp_pair();
        let reader2_fd = reader2.as_raw_fd();
        conns.push(allocate_tracked_conn(inline_conn(reader2), &mut next_token));
        thread.poll_inline_conns(&mut queue, &mut conns, &mut batch, &mut packets, &mut fire);
        assert!(!conns[0].readable);

        watches.clear();
        watches.push(FdWatch {
            fd: reader2_fd,
            token: conns[0].token,
            enabled: true,
        });
        writer2.write_all(b"after-fd-reuse").unwrap();
        writer2.flush().unwrap();

        thread.waiter.arm_park();
        assert!(
            thread
                .waiter
                .wait_ready(&watches, Some(Duration::from_secs(1)), &mut ready_fds)
                .unwrap()
        );
        mark_ready_conns(&mut conns, &mut ready_fds);
        assert!(conns[0].readable);

        thread.poll_inline_conns(&mut queue, &mut conns, &mut batch, &mut packets, &mut fire);
        assert_eq!(batch, 1);
        assert_eq!(
            &ram.buffer(0, inline_conn::TOTAL_HDR_LEN + 14)[inline_conn::TOTAL_HDR_LEN..],
            b"after-fd-reuse"
        );
    }

    #[test]
    fn rx_inject_thread_gates_1514_byte_frame_gso_header_on_stamp_gso_flag() {
        let mut frame = vec![0x42u8; 1514];
        frame[12] = 0x08;
        frame[13] = 0x00;
        frame[14] = 0x45;
        frame[16..18].copy_from_slice(&1500u16.to_be_bytes());
        frame[23] = 6;

        let mut bridge = LiveHarness::spawn_with_gso(8, 2048, false);
        bridge
            .frame_tx
            .as_ref()
            .unwrap()
            .try_send(frame.clone())
            .unwrap();
        bridge
            .irq_rx
            .recv_timeout(Duration::from_millis(500))
            .unwrap();
        assert_eq!(bridge.used_idx(), 1);
        let bridge_slot = bridge.slot_bytes(0, 12 + 1514);
        assert_eq!(&bridge_slot[..10], &[0u8; 10]);
        assert_eq!(u16::from_le_bytes([bridge_slot[10], bridge_slot[11]]), 1);
        assert_eq!(&bridge_slot[12..], &frame[..]);
        let _ = bridge.stop_and_join();

        let mut primary = LiveHarness::spawn_with_gso(8, 2048, true);
        primary.frame_tx.as_ref().unwrap().try_send(frame).unwrap();
        primary
            .irq_rx
            .recv_timeout(Duration::from_millis(500))
            .unwrap();
        assert_eq!(primary.used_idx(), 1);
        let primary_slot = primary.slot_bytes(0, 12);
        assert_eq!(primary_slot[0], 1, "NEEDS_CSUM");
        assert_eq!(primary_slot[1], 1, "GSO_TCPV4");
        assert_eq!(u16::from_le_bytes([primary_slot[10], primary_slot[11]]), 1);
        let _ = primary.stop_and_join();
    }
}
