//! Interactive debug-console RX worker thread (0 Hz event-driven via `kqueue`).
//!
//! Blocks in `kevent` with an infinite timeout on:
//! - the console doorbell pipe (shutdown + guest RX Queue 0 refill notifications),
//! - the listening Unix socket fd (`EVFILT_READ` wakes on incoming client connect),
//! - the connected operator client fd (`EVFILT_READ` wakes on keystrokes / EOF).
//!
//! Idle CPU cost is 0 Hz when no operator is typing or connecting.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use arcbox_virtio::console::{ConsoleIo, SocketConsole};

use crate::device::{DeviceManager, DeviceType};

/// VirtIO MMIO interrupt status bit for "used ring updated".
const INT_VRING: u32 = 1;

/// Resources for the debug-console RX worker thread.
pub struct ConsoleRxWorkerContext {
    /// Device manager owning the console device.
    pub device_manager: Arc<DeviceManager>,
    /// The debug-console socket backend (operator input source). Shares the
    /// same `Arc` set as the console device's output `io`.
    pub socket: Arc<Mutex<SocketConsole>>,
    /// Non-blocking read end of the console doorbell pipe.
    pub doorbell_rd: OwnedFd,
    /// VM shutdown flag.
    pub running: Arc<AtomicBool>,
}

/// Main loop for the debug-console RX worker thread.
pub fn console_rx_worker_loop(ctx: ConsoleRxWorkerContext) {
    // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        tracing::error!(
            "console-io: kqueue creation failed: {}",
            std::io::Error::last_os_error()
        );
        return;
    }

    tracing::info!("debug-console RX worker started (0 Hz kqueue)");
    let doorbell_fd = ctx.doorbell_rd.as_raw_fd();
    let mut changes: Vec<libc::kevent> = Vec::with_capacity(4);
    let mut events: Vec<libc::kevent> = Vec::with_capacity(8);
    let mut buf = [0u8; 1024];

    loop {
        if !ctx.running.load(Ordering::Acquire) {
            break;
        }

        changes.clear();
        changes.push(read_event(doorbell_fd));
        if let Ok(sock) = ctx.socket.lock() {
            if let Some(lfd) = sock.listener_raw_fd() {
                changes.push(read_event(lfd));
            }
            if let Some(cfd) = sock.client_raw_fd() {
                changes.push(read_event(cfd));
            }
        }

        events.clear();
        let nchanges = libc::c_int::try_from(changes.len()).expect("bounded console fd count");
        let nevents = libc::c_int::try_from(events.capacity()).expect("bounded console event cap");
        // SAFETY: `changes` and `events` are valid buffers; null timeout sleeps indefinitely (0 Hz).
        let nev = unsafe {
            libc::kevent(
                kq,
                changes.as_ptr(),
                nchanges,
                events.as_mut_ptr(),
                nevents,
                std::ptr::null(),
            )
        };
        if nev < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            tracing::error!("console-io: kevent wait failed: {err}");
            break;
        }
        if !ctx.running.load(Ordering::Acquire) {
            break;
        }
        if nev == 0 {
            continue;
        }
        // SAFETY: `kevent` initialized `nev` entries in `events`.
        unsafe { events.set_len(nev as usize) };

        let mut had_valid_event = false;
        for ev in &events {
            if ev.flags & libc::EV_ERROR != 0 {
                continue;
            }
            had_valid_event = true;
            if ev.ident == doorbell_fd as usize {
                drain_doorbell(doorbell_fd);
            }
        }
        if !had_valid_event {
            continue;
        }

        // Accept pending client connection and drain available operator bytes.
        let mut injected_any = false;
        loop {
            let (n, connected) = match ctx.socket.lock() {
                Ok(mut s) => {
                    let n = s.read(&mut buf).unwrap_or(0);
                    (n, s.is_connected())
                }
                Err(_) => (0, false),
            };
            let injected = ctx.device_manager.console_inject_input(&buf[..n]);
            if n > 0 {
                tracing::debug!(
                    bytes = n,
                    connected,
                    injected,
                    "debug-console: operator input"
                );
            }
            injected_any |= injected;
            if n == 0 {
                break;
            }
        }
        if injected_any {
            ctx.device_manager
                .raise_interrupt_for(DeviceType::VirtioConsole, INT_VRING);
        }
    }

    // SAFETY: `kq` is owned exclusively by this worker thread.
    unsafe { libc::close(kq) };
    tracing::info!("debug-console RX worker stopped");
}

fn read_event(fd: RawFd) -> libc::kevent {
    libc::kevent {
        ident: fd as usize,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_ENABLE,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

fn drain_doorbell(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `fd` is the worker-owned non-blocking doorbell read end.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::FromRawFd;
    use std::os::unix::net::UnixStream;

    use arcbox_virtio::console::{ConsoleConfig, VirtioConsole};

    use crate::irq::IrqChip;
    use crate::memory::MemoryManager;

    use super::*;

    #[test]
    fn console_worker_delivers_client_keystrokes_via_kqueue_and_stops_on_doorbell() {
        let mut fds = [0; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe`.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: fresh descriptors from `pipe`.
        let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: fresh descriptor from `pipe`.
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [rd.as_raw_fd(), wr.as_raw_fd()] {
            // SAFETY: setting O_NONBLOCK on our test pipe ends.
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("console.sock");
        let sock = Arc::new(Mutex::new(SocketConsole::new(&sock_path).unwrap()));

        let mut mm = MemoryManager::new();
        mm.initialize(64 * 1024 * 1024).unwrap();
        let irq_chip = IrqChip::new().unwrap();
        let mut ram = vec![0u8; 0x2000];
        let mut dm = DeviceManager::new();
        // SAFETY: `ram` outlives the joined worker below.
        unsafe { dm.set_guest_memory(ram.as_mut_ptr(), ram.len(), 0) };

        let (irq_tx, irq_rx) = std::sync::mpsc::channel();
        dm.set_irq_callback(Arc::new(move |_, level| {
            if level {
                let _ = irq_tx.send(());
            }
            Ok(())
        }));
        let (cid, console_arc) = dm
            .register_virtio_device(
                DeviceType::VirtioConsole,
                "console",
                VirtioConsole::new(ConsoleConfig::default()),
                &mut mm,
                &irq_chip,
            )
            .unwrap();
        dm.set_console(console_arc);
        {
            let mmio = dm
                .get_registered_device(cid)
                .unwrap()
                .mmio_state
                .as_ref()
                .unwrap();
            let mut s = mmio.write().unwrap();
            s.status = arcbox_virtio::DeviceStatus::DRIVER_OK;
            s.queue_desc[0] = 0x100;
            s.queue_driver[0] = 0x200;
            s.queue_device[0] = 0x300;
            s.queue_num[0] = 4;
            s.queue_ready[0] = true;
        }
        // Post one 16-byte writable RX buffer at 0x400.
        ram[0x100..0x108].copy_from_slice(&0x400u64.to_le_bytes());
        ram[0x108..0x10c].copy_from_slice(&16u32.to_le_bytes());
        ram[0x10c..0x10e].copy_from_slice(&2u16.to_le_bytes());
        ram[0x202..0x204].copy_from_slice(&1u16.to_le_bytes());

        let dm = Arc::new(dm);
        dm.set_console_doorbell(Arc::new(move || {
            let b = [1u8];
            // SAFETY: `wr` stays open for the closure's lifetime.
            let _ = unsafe { libc::write(wr.as_raw_fd(), b.as_ptr().cast(), 1) };
        }));

        let running = Arc::new(AtomicBool::new(true));
        let handle = std::thread::spawn({
            let dm = Arc::clone(&dm);
            let running = Arc::clone(&running);
            move || {
                console_rx_worker_loop(ConsoleRxWorkerContext {
                    device_manager: dm,
                    socket: sock,
                    doorbell_rd: rd,
                    running,
                });
            }
        });

        let mut client = UnixStream::connect(&sock_path).unwrap();
        client.write_all(b"hi!").unwrap();
        irq_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();

        running.store(false, Ordering::SeqCst);
        dm.wake_console_rx();
        handle.join().unwrap();
        assert_eq!(&ram[0x400..0x403], b"hi!");
    }
}
