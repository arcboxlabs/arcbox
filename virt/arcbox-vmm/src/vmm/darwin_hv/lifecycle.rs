use std::sync::{Arc, mpsc};

use crate::error::{Result, VmmError};

use super::pl011::Pl011;
use super::pl031::Pl031;
use super::psci::{CpuOnRequest, CpuPower, CpuPowerRegistry};
use super::vcpu_loop::{CreationOrder, VcpuBoot, VcpuContext, vcpu_run_loop};
use super::*;

impl HvMachine {
    /// Starts the custom HV VMM by spawning vCPU threads.
    ///
    /// The BSP (vCPU 0) runs immediately. Secondary vCPUs (1..N) are spawned
    /// in a "parked" state and wait on a channel for a PSCI CPU_ON request
    /// from the BSP before entering their run loop.
    pub(in crate::vmm) fn start_darwin_hv(&mut self) -> Result<()> {
        let (poweroff_tx, poweroff_rx) = crossbeam_channel::unbounded();
        self.hv_poweroff_rx = Some(poweroff_rx);
        self.hv_poweroff_observed = false;
        let kernel_entry = self
            .hv_kernel_entry
            .ok_or_else(|| VmmError::config("HV kernel entry not set".to_string()))?;
        let fdt_addr = self
            .hv_fdt_addr
            .ok_or_else(|| VmmError::config("HV FDT address not set".to_string()))?;

        // Both registries are created during initialize_darwin_hv. Callers
        // must not invoke start before initialize — guard against that here.
        if self.hv_vcpu_ids.is_none() {
            return Err(VmmError::invalid_state(
                "hv_vcpu_ids not initialized; call initialize() first".to_string(),
            ));
        }
        if self.hv_vcpu_thread_handles.is_none() {
            return Err(VmmError::invalid_state(
                "hv_vcpu_thread_handles not initialized; call initialize() first".to_string(),
            ));
        }

        // `running` gates every thread spawned below (vsock-io worker, vCPU
        // loops, blk/net workers). The generic `Vmm::start` only stores it
        // after this function returns, which is too late: a freshly spawned
        // thread that checks the flag before then exits immediately.
        self.running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.io_running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let mut device_manager = Arc::new(
            self.device_manager
                .take()
                .ok_or_else(|| VmmError::config("device manager not initialized".to_string()))?,
        );

        // A checkpoint being resumed: its device state goes in before any
        // worker or vCPU starts.
        #[cfg(feature = "gic")]
        let restore = self.hv_restore.clone();
        #[cfg(feature = "gic")]
        if let Some(ref r) = restore {
            r.apply_devices(&device_manager)?;
        }

        // Spawn async block I/O worker threads (one per block device).
        // Uses device info captured during initialize_darwin_hv.
        // Must happen before Arc is cloned to other threads.
        {
            let dm = Arc::get_mut(&mut device_manager).expect("single Arc ref");
            let (guest_ptr, guest_len, guest_gpa_base) = if let (Some(base), size, gpa) = (
                dm.guest_ram_base_ptr(),
                dm.guest_ram_size(),
                dm.guest_ram_gpa(),
            ) {
                (base, size, gpa as usize)
            } else {
                (std::ptr::null_mut(), 0, 0)
            };

            // Collect IRQ info for each block device before spawning workers.
            let blk_infos = std::mem::take(&mut self.hv_blk_devices)
                .into_iter()
                .filter_map(
                    |(
                        dev_id,
                        raw_fd,
                        blk_size,
                        capacity_sectors,
                        read_only,
                        dev_id_str,
                        num_queues,
                    )| {
                        let dev = dm.get_registered_device(dev_id)?;
                        let irq = dev.info.irq?;
                        let mmio_state = dev.mmio_state.as_ref()?.clone();
                        Some((
                            dev_id,
                            raw_fd,
                            blk_size,
                            capacity_sectors,
                            read_only,
                            dev_id_str,
                            num_queues,
                            irq,
                            mmio_state,
                        ))
                    },
                )
                .collect::<Vec<_>>();

            for (
                dev_id,
                raw_fd,
                blk_size,
                capacity_sectors,
                read_only,
                dev_id_str,
                num_queues,
                irq,
                mmio_state,
            ) in blk_infos
            {
                let irq_cb = dm.irq_callback_clone().unwrap_or_else(|| {
                    Arc::new(|_: crate::irq::Irq, _: bool| -> crate::error::Result<()> { Ok(()) })
                });
                let flush_barrier = Arc::new(crate::blk_worker::FlushBarrier::new());
                let mut queue_workers = Vec::with_capacity(num_queues as usize);

                for qi in 0..num_queues {
                    // Doorbell channel: the vCPU rings `()` on QUEUE_NOTIFY; the
                    // worker owns avail-consume + I/O + completion + IRQ.
                    let (tx, rx) = std::sync::mpsc::channel::<()>();

                    let worker_ctx = crate::blk_worker::BlkWorkerContext {
                        queue_idx: qi,
                        // SAFETY: `guest_ptr` is the host mapping returned by
                        // Virtualization.framework, valid for `guest_len` bytes
                        // for the lifetime of the VM.
                        guest_mem: unsafe {
                            crate::blk_worker::GuestMemWriter::new(
                                guest_ptr,
                                guest_len,
                                guest_gpa_base,
                            )
                        },
                        raw_fd,
                        blk_size,
                        capacity_sectors,
                        read_only,
                        device_id: dev_id_str.clone(),
                        mmio_state: mmio_state.clone(),
                        completion: crate::device::IoCompletion::new(
                            mmio_state.clone(),
                            irq,
                            irq_cb.clone(),
                        ),
                        running: self.io_running.clone(),
                        flush_barrier: flush_barrier.clone(),
                    };

                    let thread_name = format!("blk-io-{}-q{}", dev_id_str, qi);
                    match std::thread::Builder::new()
                        .name(thread_name.clone())
                        .spawn(move || {
                            crate::blk_worker::blk_io_worker_loop(worker_ctx, rx);
                        }) {
                        Ok(t) => {
                            self.hv_blk_worker_threads.push(t);
                            queue_workers.push(crate::blk_worker::BlkQueueWorker { doorbell: tx });
                        }
                        Err(e) => {
                            tracing::warn!("Failed to spawn {}: {}", thread_name, e);
                        }
                    }
                }

                if !queue_workers.is_empty() {
                    dm.set_blk_worker(
                        dev_id,
                        crate::blk_worker::BlkWorkerHandle {
                            queues: queue_workers,
                        },
                    );
                    tracing::info!(
                        "Spawned {} async block I/O workers for {}",
                        num_queues,
                        dev_id_str,
                    );
                }
            }

            // Spawn async VirtioFS worker threads (one per shared directory) so
            // FUSE operations never execute synchronously on a vCPU thread.
            if let Some(guest_mem) = dm.guest_memory() {
                let irq_cb = dm.irq_callback_clone().unwrap_or_else(|| {
                    Arc::new(|_: crate::irq::Irq, _: bool| -> crate::error::Result<()> { Ok(()) })
                });
                let fs_infos = std::mem::take(&mut self.hv_fs_devices)
                    .into_iter()
                    .filter_map(|(dev_id, tag, fs_arc)| {
                        let dev = dm.get_registered_device(dev_id)?;
                        let irq = dev.info.irq?;
                        let mmio_state = dev.mmio_state.as_ref()?.clone();
                        Some((dev_id, tag, fs_arc, irq, mmio_state))
                    })
                    .collect::<Vec<_>>();

                for (dev_id, tag, fs_arc, irq, mmio_state) in fs_infos {
                    let completion =
                        crate::device::IoCompletion::new(mmio_state.clone(), irq, irq_cb.clone());
                    match crate::device::fs_worker::spawn_fs_worker(
                        tag.clone(),
                        fs_arc,
                        mmio_state,
                        Arc::clone(&guest_mem),
                        completion,
                        self.io_running.clone(),
                    ) {
                        Ok((handle, join)) => {
                            dm.set_fs_worker(dev_id, handle);
                            self.hv_fs_worker_threads.push(join);
                        }
                        Err(e) => {
                            tracing::warn!("Failed to spawn hv-virtiofs-{tag}: {e}");
                        }
                    }
                }

                // Spawn background Stage-2 page-release worker for VirtioBalloon
                // so `hv_vm_unmap` + `mmap(MAP_FIXED)` + `hv_vm_map` never stalls vCPUs.
                if let (Some(dev_id), Some(balloon_arc)) =
                    (self.hv_balloon_device_id, self.hv_balloon.clone())
                    && let Some(dev) = dm.get_registered_device(dev_id)
                    && let (Some(irq), Some(mmio_state)) = (dev.info.irq, dev.mmio_state.clone())
                {
                    let completion =
                        crate::device::IoCompletion::new(mmio_state.clone(), irq, irq_cb);
                    match super::page_release::spawn_balloon_worker(
                        balloon_arc,
                        mmio_state,
                        guest_mem,
                        completion,
                        self.io_running.clone(),
                    ) {
                        Ok((doorbell, join)) => {
                            dm.set_balloon_worker(dev_id, doorbell);
                            self.hv_balloon_worker = Some(join);
                        }
                        Err(e) => {
                            tracing::warn!("Failed to spawn hv-balloon worker: {e}");
                        }
                    }
                }
            }
        }

        // Wire net-io worker hooks before the Arc is shared.
        // The net-io thread will be spawned later at DRIVER_OK time.
        {
            let dm = Arc::get_mut(&mut device_manager).expect("single Arc ref for net-rx hooks");

            // Build IRQ callback for the net-io thread: assert the SPI on the
            // GIC, nothing more (see the GIC callback in `setup.rs`).
            #[cfg(feature = "gic")]
            if let Some(ref gic_ref) = self.hv_gic {
                let gic_clone = Arc::clone(gic_ref);
                let net_irq_cb: crate::device::DeviceIrqCallback =
                    Arc::new(move |gsi: crate::irq::Gsi, level: bool| {
                        gic_clone.set_spi(gsi, level).map_err(|e| {
                            VmmError::Irq(format!("GIC set_spi({gsi}, {level}) failed: {e}"))
                        })
                    });
                dm.set_net_rx_hooks(net_irq_cb);
            }

            dm.set_running(self.io_running.clone());
        }

        // Store a shared reference for connect_vsock_hv to use after start.
        self.hv_device_manager = Some(Arc::clone(&device_manager));

        // A resumed guest's NIC is already live, and its vsock connections
        // ended with the checkpointed process. The vsock event raises its
        // line again once the vCPUs restore the GIC.
        #[cfg(feature = "gic")]
        if restore.is_some() {
            device_manager.resume_net_rx_worker();
            if !device_manager.reset_vsock_transport() && device_manager.vsock().is_some() {
                tracing::warn!("restore: no vsock event buffer for TRANSPORT_RESET");
            }
        }

        // --- vsock-io worker: event-driven host→guest injection ---
        // Without it, packets enqueued by the daemon wait for the BSP's
        // next natural VM exit (~100 ms on an idle guest). The doorbell
        // pipe is rung by the connection manager on new RX work; the
        // worker also watches every connected socketpair fd for data.
        self.spawn_vsock_rx_worker(&device_manager)?;
        self.spawn_console_rx_worker(&device_manager)?;

        let running = self.running.clone();
        let paused = self.hv_paused.clone();
        let reset_requested = self.hv_reset_requested.clone();
        // Ensure a fresh start always begins unpaused, even if a prior
        // session was stopped while paused.
        paused.store(false, std::sync::atomic::Ordering::SeqCst);
        let vcpu_count = self.config.vcpu_count;
        let pl011 = Arc::new(std::sync::Mutex::new(Pl011::new()));
        #[cfg(feature = "gic")]
        let rtc = restore.as_ref().map_or_else(Pl031::new, |r| r.pl031());
        #[cfg(not(feature = "gic"))]
        let rtc = Pl031::new();
        let pl031 = Arc::new(std::sync::Mutex::new(rtc));
        self.hv_pl031 = Some(Arc::clone(&pl031));
        let creation = CreationOrder::new(vcpu_count);

        let vcpu_thread_handles = self
            .hv_vcpu_thread_handles
            .clone()
            .expect("hv_vcpu_thread_handles asserted Some above");
        let hv_vcpu_ids = self
            .hv_vcpu_ids
            .clone()
            .expect("hv_vcpu_ids asserted Some above");

        // Per-vCPU exit counters, kept on the Vmm for debug snapshots.
        let vcpu_stats: Vec<Arc<crate::vcpu_stats::VcpuStats>> = (0..vcpu_count)
            .map(|_| Arc::new(crate::vcpu_stats::VcpuStats::default()))
            .collect();
        self.hv_vcpu_stats.clone_from(&vcpu_stats);

        // --- Set up the PSCI power registry for secondary vCPUs ---
        // The registry is shared with *every* vCPU thread — the BSP and each
        // secondary — so a CPU_ON issued from any CPU can reach any target.
        // Linux may bring a secondary online from a CPU other than the BSP
        // (CPU hotplug, some resume paths); handing the secondaries `None`
        // here made every such call return NOT_SUPPORTED.
        let cpu_power: Option<CpuPower> = if vcpu_count > 1 {
            let mut senders: Vec<Option<mpsc::Sender<CpuOnRequest>>> =
                Vec::with_capacity(vcpu_count as usize);
            senders.push(None); // Slot 0 = BSP
            let mut receivers = Vec::with_capacity(vcpu_count as usize - 1);
            for _ in 1..vcpu_count {
                let (tx, rx) = mpsc::channel::<CpuOnRequest>();
                senders.push(Some(tx));
                receivers.push(rx);
            }
            let registry = CpuPowerRegistry::from_senders(senders);
            #[cfg(feature = "gic")]
            if let Some(ref r) = restore {
                registry.set_states(r.cpu_on());
            }

            for (i, rx) in (1..vcpu_count).zip(receivers) {
                let r = running.clone();
                let p = paused.clone();
                let rr = reset_requested.clone();
                let poweroff = poweroff_tx.clone();
                let dm = device_manager.clone();
                let th = vcpu_thread_handles.clone();
                let ids = hv_vcpu_ids.clone();
                let uart = pl011.clone();
                let rtc = pl031.clone();
                let hvc_fds_clone = self.hvc_blk_fds.clone();
                let stats = vcpu_stats[i as usize].clone();
                let registry_for_thread = registry.clone();
                let creation = creation.clone();
                #[cfg(feature = "gic")]
                let checkpoint = self.hv_checkpoint.clone();
                #[cfg(feature = "gic")]
                let boot = match restore {
                    Some(ref plan) => VcpuBoot::Restore {
                        plan: Arc::clone(plan),
                        cpu_on: Some(rx),
                    },
                    None => VcpuBoot::AwaitCpuOn(rx),
                };
                #[cfg(not(feature = "gic"))]
                let boot = VcpuBoot::AwaitCpuOn(rx);

                // The thread creates its HvVcpu once, parks on its receiver
                // until CPU_ON, and — when the guest offlines it via
                // CPU_OFF — parks again for the next CPU_ON without
                // destroying the vCPU (see vcpu_run_loop). It exits when
                // the registry is closed (stop) or the VM shuts down.
                let t = std::thread::Builder::new()
                    .name(format!("hv-vcpu-{i}"))
                    .spawn(move || {
                        vcpu_run_loop(
                            i,
                            boot,
                            VcpuContext {
                                device_manager: dm,
                                running: r,
                                reset_requested: rr,
                                poweroff,
                                paused: p,
                                pl011: uart,
                                pl031: rtc,
                                cpu_power: Some(registry_for_thread),
                                vcpu_thread_handles: th,
                                hv_vcpu_ids: ids,
                                hvc_blk_fds: hvc_fds_clone,
                                stats,
                                creation,
                                #[cfg(feature = "gic")]
                                checkpoint,
                            },
                        );
                    })
                    .map_err(|e| VmmError::Vcpu(format!("spawn vcpu-{i}: {e}")))?;
                self.hv_vcpu_threads.push(t);
            }

            self.hv_cpu_power = Some(registry.clone());
            Some(registry)
        } else {
            None
        };

        // --- Spawn BSP (vCPU 0) ---
        let hvc_blk_fds = self.hvc_blk_fds.clone();
        let bsp_hv_vcpu_ids = hv_vcpu_ids;
        let bsp_stats = vcpu_stats[0].clone();
        #[cfg(feature = "gic")]
        let bsp_checkpoint = self.hv_checkpoint.clone();
        let bsp_boot = VcpuBoot::Immediate {
            entry: kernel_entry,
            x0: fdt_addr,
        };
        #[cfg(feature = "gic")]
        let bsp_boot = match restore {
            Some(plan) => VcpuBoot::Restore { plan, cpu_on: None },
            None => bsp_boot,
        };
        {
            let t = std::thread::Builder::new()
                .name("hv-vcpu-0".to_string())
                .spawn(move || {
                    vcpu_run_loop(
                        0,
                        bsp_boot,
                        VcpuContext {
                            device_manager,
                            running,
                            reset_requested,
                            poweroff: poweroff_tx,
                            paused,
                            pl011,
                            pl031,
                            cpu_power,
                            vcpu_thread_handles,
                            hv_vcpu_ids: bsp_hv_vcpu_ids,
                            hvc_blk_fds,
                            stats: bsp_stats,
                            creation,
                            #[cfg(feature = "gic")]
                            checkpoint: bsp_checkpoint,
                        },
                    );
                })
                .map_err(|e| VmmError::Vcpu(format!("spawn vcpu-0: {e}")))?;
            self.hv_vcpu_threads.push(t);
        }

        tracing::info!(
            "Custom HV VMM started: {} vCPU(s) (BSP running, {} secondary parked)",
            vcpu_count,
            vcpu_count.saturating_sub(1)
        );
        Ok(())
    }

    /// Stops the HV backend by signaling vCPU threads and cleaning up resources.
    #[allow(clippy::unnecessary_wraps)]
    pub(in crate::vmm) fn stop_darwin_hv(&mut self) -> Result<()> {
        // Signal all vCPU and I/O worker threads to exit.
        self.running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.io_running
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // Close the PSCI power registry. Secondary vCPU threads park on
        // `rx.recv()` while off (never CPU_ON'd, or offlined via CPU_OFF);
        // closing drops every sender under the registry lock so their
        // `recv()` returns `Err(RecvError)` and the threads exit. See
        // ABX-364 — before this the secondary vCPU join could take 20+
        // seconds. `close()` (not just dropping our handle) is required
        // because every vCPU thread holds its own registry Arc, which
        // keeps the senders alive.
        if let Some(registry) = self.hv_cpu_power.take() {
            registry.close();
        }

        // Drop block-I/O worker senders so `rx.recv()` in
        // `blk_io_worker_loop` returns `Err(RecvError)` and the workers
        // exit cleanly. The senders live on the `DeviceManager` via
        // `BlkWorkerHandle`; clearing the map releases our last
        // reference. ABX-364.
        if let Some(ref dm) = self.hv_device_manager {
            dm.clear_blk_workers();
            dm.clear_fs_workers();
            dm.clear_balloon_workers();
            dm.vsock_connections()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .close();
            dm.wake_vsock_rx();
            dm.wake_console_rx();
        }

        // Drive every vCPU thread to exit. `hv_vcpus_exit` needs a concrete
        // list of vCPU IDs on arm64 (see ABX-367); we snapshot the ID
        // registry once up front because all vCPUs have been created by the
        // time stop runs. A single well-formed cancel is normally enough,
        // but we loop until threads self-exit or a deadline trips, since a
        // vCPU observed outside `vcpu.run()` will pick up the cancel on its
        // next re-entry.
        let vcpu_ids_snapshot: Vec<u64> = self
            .hv_vcpu_ids
            .as_ref()
            .map(|ids| {
                ids.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .unwrap_or_default();

        // Warn if the snapshot is empty while threads are still alive: this
        // means vCPU threads were spawned before they registered their IDs,
        // so `hv_vcpus_exit` will be a no-op and the loop may spin until the
        // deadline. See ABX-367 regression class.
        if vcpu_ids_snapshot.is_empty() && self.hv_vcpu_threads.iter().any(|t| !t.is_finished()) {
            tracing::warn!(
                "stop_darwin_hv: vCPU ID registry empty; threads may not exit cleanly (ABX-367 regression class)"
            );
        }

        let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut iterations: u32 = 0;
        loop {
            if self
                .hv_vcpu_threads
                .iter()
                .all(std::thread::JoinHandle::is_finished)
            {
                tracing::debug!(
                    "stop_darwin_hv: all vCPU threads finished after {iterations} cancel iterations"
                );
                break;
            }
            if std::time::Instant::now() >= stop_deadline {
                let alive = self
                    .hv_vcpu_threads
                    .iter()
                    .filter(|t| !t.is_finished())
                    .count();
                tracing::warn!(
                    "stop_darwin_hv: {alive} vCPU thread(s) did not exit within 5s after {iterations} cancel iterations, proceeding to join (may block)"
                );
                break;
            }

            iterations += 1;
            if let Some(ref vm) = self.hv_vm {
                if let Err(e) = vm.exit_vcpus(&vcpu_ids_snapshot) {
                    tracing::warn!("hv_vcpus_exit failed (iter {iterations}): {e}");
                }
            }
            if let Some(ref handles) = self.hv_vcpu_thread_handles {
                let guard = handles
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for t in guard.iter() {
                    t.unpark();
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // Join all vCPU threads — the loop above has either confirmed they
        // are `is_finished()` (join is instant) or we timed out and accept a
        // possible block.
        for t in self.hv_vcpu_threads.drain(..) {
            if let Err(e) = t.join() {
                tracing::warn!("vCPU thread join failed: {e:?}");
            }
        }

        // Join all block I/O worker threads before dropping guest memory.
        // Workers hold GuestMemWriter which references the guest RAM mapping;
        // dropping guest memory first would create a use-after-free.
        for t in self.hv_blk_worker_threads.drain(..) {
            if let Err(e) = t.join() {
                tracing::warn!("blk worker thread join failed: {e:?}");
            }
        }

        for t in self.hv_fs_worker_threads.drain(..) {
            if let Err(e) = t.join() {
                tracing::warn!("virtiofs worker thread join failed: {e:?}");
            }
        }

        if let Some(t) = self.hv_balloon_worker.take() {
            if let Err(e) = t.join() {
                tracing::warn!("balloon worker thread join failed: {e:?}");
            }
        }

        // Join the net RX worker (rx-inject or legacy net-io) for the same
        // reason: it also holds GuestMemWriter. `take_net_rx_worker_handle`
        // wakes a parked `rx-inject` thread immediately (and legacy `net-io`
        // polls `running` every 1 ms), so it observes `io_running = false` and
        // exits promptly before guest memory is unmapped.
        if let Some(ref dm) = self.hv_device_manager {
            if let Some(t) = dm.take_net_rx_worker_handle() {
                if let Err(e) = t.join() {
                    tracing::warn!("net rx worker thread join failed: {e:?}");
                }
            }
            if let Some(t) = dm.take_bridge_rx_worker_handle() {
                if let Err(e) = t.join() {
                    tracing::warn!("bridge rx worker thread join failed: {e:?}");
                }
            }
        }

        // Join the vsock-io worker for the same reason: it injects into
        // guest memory via the DeviceManager. It observes `running=false`
        // within its kevent backstop timeout (10 ms).
        if let Some(t) = self.hv_vsock_worker.take() {
            if let Err(e) = t.join() {
                tracing::warn!("vsock-io worker thread join failed: {e:?}");
            }
        }

        // Debug-console RX worker: polls on a 10 ms tick and observes
        // `running=false` promptly. Present only when the debug console was
        // configured.
        if let Some(t) = self.hv_console_worker.take() {
            if let Err(e) = t.join() {
                tracing::warn!("console-io worker thread join failed: {e:?}");
            }
        }

        // Atomically clear guest RAM pointers/GuestMemWriter on DeviceManager
        // now that all vCPU and I/O worker threads have exited and BEFORE guest
        // RAM is unmapped below, so post-stop calls (e.g. `virtio_debug()`)
        // safely observe `None` instead of dereferencing unmapped memory.
        if let Some(ref dm) = self.hv_device_manager {
            dm.clear_guest_memory();
        }
        if let Some(ref dm) = self.device_manager {
            dm.clear_guest_memory();
        }

        // Cleanup in correct order: DAX → GIC → VM → guest memory.
        //
        // DAX mappers must be drained first because `hv_vm_unmap` must be
        // called while the VM is still alive. `drain_all` calls `hv_vm_unmap`
        // + `munmap` for every active mapping and marks the mapper drained so
        // its `Drop` impl becomes a no-op. After this point it is safe to
        // call `hv_vm_destroy` (via `hv_vm.take()`).
        for mapper in self.hv_dax_mappers.iter().flatten() {
            mapper.drain_all();
        }
        self.hv_dax_mappers.clear();

        #[cfg(feature = "gic")]
        {
            self.hv_gic.take();
        }
        self.hv_vm.take();

        // Guest memory must outlive hv_vm so the mapped pages remain valid
        // until hv_vm_destroy completes (taken above).
        self.hv_guest_mem.take();

        tracing::info!("Custom VMM stopped");
        Ok(())
    }

    /// Cooperatively pauses every vCPU thread in the HV backend.
    ///
    /// Sets `hv_paused` and calls `hv_vcpus_exit` to kick all vCPUs out of
    /// their in-progress `vcpu.run()` calls. Each vCPU observes the flag on
    /// its next loop iteration and parks itself. Block, net, and vsock
    /// worker threads are left running — their virtqueue state lives in
    /// guest memory and naturally quiesces once no vCPU is executing.
    ///
    /// Returns immediately after the exit kick; parking is best-effort and
    /// there is no explicit "all vCPUs parked" acknowledgement. Callers
    /// needing synchronous pause semantics must rely on the fact that the
    /// guest cannot observe any externally-visible change once all vCPU
    /// threads are parked.
    #[allow(clippy::unnecessary_wraps)]
    pub(in crate::vmm) fn pause_darwin_hv(&self) -> Result<()> {
        self.hv_paused
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // Snapshot the registered vCPU IDs and issue a targeted
        // `hv_vcpus_exit`. On arm64 the NULL/0 form is a no-op, so without
        // an explicit list no vCPU actually leaves `vcpu.run()` and pause
        // becomes best-effort in the worst sense — observable pause latency
        // matches the time to the guest's next natural exit (timer tick,
        // MMIO, …). See ABX-367.
        let ids: Vec<u64> = self
            .hv_vcpu_ids
            .as_ref()
            .map(|ids| {
                ids.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .unwrap_or_default();
        if let Some(ref vm) = self.hv_vm {
            if let Err(e) = vm.exit_vcpus(&ids) {
                tracing::warn!("hv_vcpus_exit during pause failed: {e}");
            }
        }

        tracing::info!("HV VMM paused");
        Ok(())
    }

    /// Resumes every vCPU thread paused by `pause_darwin_hv`.
    ///
    /// Clears `hv_paused` and unparks every registered vCPU thread via
    /// `hv_vcpu_thread_handles`. Each thread wakes from `park()`, re-checks
    /// the flag, and re-enters the run loop.
    #[allow(clippy::unnecessary_wraps)]
    pub(in crate::vmm) fn resume_darwin_hv(&self) -> Result<()> {
        self.hv_paused
            .store(false, std::sync::atomic::Ordering::SeqCst);

        if let Some(ref handles) = self.hv_vcpu_thread_handles {
            let guard = handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for t in guard.iter() {
                t.unpark();
            }
        }

        tracing::info!("HV VMM resumed");
        Ok(())
    }
}
