use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use crate::device::DeviceManager;
use crate::error::{Result, VmmError};

use super::*;

impl HvMachine {
    /// Spawns the interactive debug-console RX worker when a debug-console
    /// socket was configured (`VmmConfig::debug_console_socket`). The worker
    /// sleeps at 0 Hz in `kqueue` until a client connects, types keystrokes,
    /// the guest posts RX buffers, or the VM stops.
    pub(super) fn spawn_console_rx_worker(
        &mut self,
        device_manager: &Arc<DeviceManager>,
    ) -> Result<()> {
        if self.hv_console_worker.is_some() {
            return Ok(());
        }
        let Some(socket) = device_manager.debug_console_socket().cloned() else {
            return Ok(());
        };

        let mut pipe_fds: [libc::c_int; 2] = [0; 2];
        // SAFETY: `pipe_fds` is a valid 2-element array filled on success.
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            return Err(VmmError::Device(format!(
                "console doorbell pipe failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: fresh file descriptors returned by `pipe`.
        let doorbell_rd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
        // SAFETY: fresh file descriptor returned by `pipe`.
        let doorbell_wr = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };

        for fd in [doorbell_rd.as_raw_fd(), doorbell_wr.as_raw_fd()] {
            // SAFETY: `fd` is owned by the `OwnedFd`s above.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            // SAFETY: setting `O_NONBLOCK` on our newly created pipe end.
            if flags == -1
                || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
            {
                return Err(VmmError::Device(format!(
                    "console doorbell O_NONBLOCK failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            // SAFETY: reading fd flags on our pipe end.
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if fd_flags != -1 {
                // SAFETY: setting `FD_CLOEXEC` on our pipe end.
                let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) };
            }
        }

        device_manager.set_console_doorbell(Arc::new(move || {
            let byte = [1u8];
            // SAFETY: `doorbell_wr` stays open for the closure's lifetime; non-blocking.
            let _ = unsafe {
                libc::write(
                    doorbell_wr.as_raw_fd(),
                    byte.as_ptr().cast::<libc::c_void>(),
                    1,
                )
            };
        }));

        let ctx = crate::console_rx_worker::ConsoleRxWorkerContext {
            device_manager: Arc::clone(device_manager),
            socket,
            doorbell_rd,
            running: self.io_running.clone(),
        };
        let handle = std::thread::Builder::new()
            .name("console-io".to_string())
            .spawn(move || crate::console_rx_worker::console_rx_worker_loop(ctx))
            .map_err(|e| VmmError::Device(format!("spawn console-io worker: {e}")))?;
        self.hv_console_worker = Some(handle);
        Ok(())
    }
}
