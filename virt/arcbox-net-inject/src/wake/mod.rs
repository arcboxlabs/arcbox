//! Event-driven idle wakeup and socket readiness waiter for `rx-inject`.
//!
//! Producers wake the parked inject thread via [`InjectWaker`] (wrapped in
//! [`WakeSender`]). A Dekker-style `SeqCst` handshake around `parked` keeps the
//! active hot path syscall-free: producers write one byte to the pipe only on
//! `parked: true -> false`, while the consumer re-checks queues after setting
//! `parked = true`.

mod waiter;

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crossbeam_channel::{Receiver, Sender, TrySendError};

pub use waiter::{FdWatch, InjectWaiter};

pub(super) struct WakerInner {
    pub(super) parked: AtomicBool,
    pub(super) park_count: AtomicU64,
    #[cfg(test)]
    pub(crate) readv_count: AtomicU64,
    pipe_wr: OwnedFd,
}

/// Cloneable handle used by channel senders and shutdown paths to wake a
/// parked [`InjectWaiter`].
#[derive(Clone)]
pub struct InjectWaker {
    inner: Arc<WakerInner>,
}

impl InjectWaker {
    /// Wakes the paired [`InjectWaiter`] if it is currently armed or parked.
    pub fn wake(&self) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.inner.parked.swap(false, Ordering::SeqCst) {
            let byte = [1u8];
            // SAFETY: `pipe_wr` is a valid non-blocking OwnedFd live for the
            // lifetime of `WakerInner`, and `byte` is a 1-byte stack buffer.
            let _ = unsafe {
                libc::write(
                    self.inner.pipe_wr.as_raw_fd(),
                    byte.as_ptr().cast::<libc::c_void>(),
                    1,
                )
            };
        }
    }

    /// Returns `true` if the inject thread currently has its idle park armed.
    #[must_use]
    pub fn is_parked(&self) -> bool {
        self.inner.parked.load(Ordering::Acquire)
    }

    /// Number of OS wait calls entered by the paired [`InjectWaiter`].
    #[must_use]
    pub fn park_count(&self) -> u64 {
        self.inner.park_count.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn readv_count(&self) -> u64 {
        self.inner.readv_count.load(Ordering::Acquire)
    }
}

/// Crossbeam [`Sender`] paired with an [`InjectWaker`].
///
/// Wakes the inject thread when an item is sent and when dropped (dropping the
/// inner [`Sender`] first so the receiver observes `Disconnected`).
pub struct WakeSender<T> {
    tx: Option<Sender<T>>,
    waker: InjectWaker,
}

impl<T> WakeSender<T> {
    /// Wraps an existing [`Sender`] with `waker`.
    #[must_use]
    pub fn new(tx: Sender<T>, waker: InjectWaker) -> Self {
        Self {
            tx: Some(tx),
            waker,
        }
    }

    /// Creates a bounded channel whose sender automatically rings `waker`.
    #[must_use]
    pub fn bounded(cap: usize, waker: InjectWaker) -> (Self, Receiver<T>) {
        let (tx, rx) = crossbeam_channel::bounded(cap);
        (Self::new(tx, waker), rx)
    }

    /// Creates an unbounded channel whose sender automatically rings `waker`.
    #[must_use]
    pub fn unbounded(waker: InjectWaker) -> (Self, Receiver<T>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (Self::new(tx, waker), rx)
    }

    /// Attempts a non-blocking send and wakes the consumer on acceptance.
    pub fn try_send(&self, msg: T) -> Result<(), TrySendError<T>> {
        let res = self.tx.as_ref().expect("live sender").try_send(msg);
        if res.is_ok() {
            self.waker.wake();
        }
        res
    }
}

impl<T> Clone for WakeSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            waker: self.waker.clone(),
        }
    }
}

impl<T> Drop for WakeSender<T> {
    fn drop(&mut self) {
        drop(self.tx.take());
        self.waker.wake();
    }
}

/// Creates a linked `(InjectWaker, InjectWaiter)` pair backed by a
/// non-blocking pipe and platform event multiplexer.
pub fn pair() -> io::Result<(InjectWaker, InjectWaiter)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array written by `libc::pipe` on 0.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fds[0]` and `fds[1]` are fresh file descriptors from `pipe`.
    let (pipe_rd, pipe_wr) =
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    set_cloexec_nonblock(pipe_rd.as_raw_fd())?;
    set_cloexec_nonblock(pipe_wr.as_raw_fd())?;

    let inner = Arc::new(WakerInner {
        parked: AtomicBool::new(false),
        park_count: AtomicU64::new(0),
        #[cfg(test)]
        readv_count: AtomicU64::new(0),
        pipe_wr,
    });
    let waiter = InjectWaiter::new(Arc::clone(&inner), pipe_rd)?;
    Ok((InjectWaker { inner }, waiter))
}

pub(super) fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a valid open descriptor owned by the caller.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_cloexec_nonblock(fd: RawFd) -> io::Result<()> {
    set_cloexec(fd)?;
    // SAFETY: `fd` is a valid open descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid open descriptor; setting `O_NONBLOCK` is safe.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn sender_drop_orders_disconnect_before_wake() {
        let (waker, mut waiter) = pair().unwrap();
        let (tx, rx) = WakeSender::<u8>::bounded(4, waker);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            drop(tx);
        });

        waiter.arm_park();
        assert_eq!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Empty));
        let fired = waiter.wait(&[], Some(Duration::from_secs(2))).unwrap();
        assert!(fired);
        assert_eq!(
            rx.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        );
        handle.join().unwrap();
    }

    #[test]
    fn disabled_watch_suppresses_level_triggered_spin() {
        let (_waker, mut waiter) = pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut writer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (reader, _) = listener.accept().unwrap();
        reader.set_nonblocking(true).unwrap();
        let fd = reader.as_raw_fd();

        writer.write_all(b"buffered").unwrap();
        writer.flush().unwrap();

        waiter.arm_park();
        assert!(
            waiter
                .wait(
                    &[FdWatch {
                        fd,
                        token: 1,
                        enabled: true,
                    }],
                    Some(Duration::from_secs(1))
                )
                .unwrap()
        );

        // Unread bytes remain in `reader`, so disabling the watch must block.
        waiter.arm_park();
        let start = Instant::now();
        let fired = waiter
            .wait(
                &[FdWatch {
                    fd,
                    token: 1,
                    enabled: false,
                }],
                Some(Duration::from_millis(20)),
            )
            .unwrap();
        assert!(!fired);
        assert!(start.elapsed() >= Duration::from_millis(15));
    }

    #[test]
    fn wait_ready_isolates_ready_sockets_and_handles_unregister_reuse() {
        let (waker, mut waiter) = pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let _idle_writer = TcpStream::connect(addr).unwrap();
        let (idle_reader, _) = listener.accept().unwrap();
        idle_reader.set_nonblocking(true).unwrap();
        let idle_fd = idle_reader.as_raw_fd();

        let mut active_writer = TcpStream::connect(addr).unwrap();
        let (active_reader, _) = listener.accept().unwrap();
        active_reader.set_nonblocking(true).unwrap();
        let active_fd = active_reader.as_raw_fd();

        let watches = [
            FdWatch {
                fd: idle_fd,
                token: 1,
                enabled: true,
            },
            FdWatch {
                fd: active_fd,
                token: 2,
                enabled: true,
            },
        ];

        // Pipe-only wake must report zero ready socket fds.
        waiter.arm_park();
        waker.wake();
        let mut ready = Vec::new();
        assert!(
            waiter
                .wait_ready(&watches, Some(Duration::from_secs(1)), &mut ready)
                .unwrap()
        );
        assert_eq!(
            ready,
            Vec::<RawFd>::new(),
            "pipe wakeup must not mark idle sockets"
        );

        // Writing to active_writer must report only active_fd.
        active_writer.write_all(b"ping").unwrap();
        active_writer.flush().unwrap();
        waiter.arm_park();
        assert!(
            waiter
                .wait_ready(&watches, Some(Duration::from_secs(1)), &mut ready)
                .unwrap()
        );
        assert_eq!(ready, vec![active_fd]);

        // Unregister and close active_reader, then open a replacement socket
        // and verify fresh registration still wakes even if fd numbers recycle.
        waiter.unregister_fd(active_fd);
        drop(active_reader);
        drop(active_writer);

        let mut replacement_writer = TcpStream::connect(addr).unwrap();
        let (replacement_reader, _) = listener.accept().unwrap();
        replacement_reader.set_nonblocking(true).unwrap();
        let replacement_fd = replacement_reader.as_raw_fd();
        replacement_writer.write_all(b"pong").unwrap();
        replacement_writer.flush().unwrap();
        let mut peek_buf = [0u8; 4];
        let deadline = Instant::now() + Duration::from_secs(1);
        while replacement_reader.peek(&mut peek_buf).ok() != Some(4) {
            assert!(
                Instant::now() < deadline,
                "loopback TCP payload never arrived"
            );
            std::thread::sleep(Duration::from_micros(200));
        }

        assert!(
            waiter
                .poll_ready(
                    &[
                        FdWatch {
                            fd: idle_fd,
                            token: 1,
                            enabled: true
                        },
                        FdWatch {
                            fd: replacement_fd,
                            token: 3,
                            enabled: true
                        },
                    ],
                    &mut ready,
                )
                .unwrap()
        );
        assert_eq!(ready, vec![replacement_fd]);
    }

    #[test]
    fn recycled_fd_number_with_new_token_re_registers_even_without_unregister() {
        let (_waker, mut waiter) = pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let _writer1 = TcpStream::connect(addr).unwrap();
        let (reader1, _) = listener.accept().unwrap();
        reader1.set_nonblocking(true).unwrap();
        let target_fd = reader1.as_raw_fd();

        // Install `target_fd` under token 10 in the OS multiplexer.
        let mut ready = Vec::new();
        assert!(
            !waiter
                .poll_ready(
                    &[FdWatch {
                        fd: target_fd,
                        token: 10,
                        enabled: true,
                    }],
                    &mut ready,
                )
                .unwrap()
        );

        // Create a second connection on a different fd, then atomically replace
        // `target_fd` via `dup2` (which closes the old descriptor in-kernel and
        // auto-deletes its knote without releasing `target_fd` to concurrent
        // test threads, while `waiter.registered` still caches `(10, true)`).
        let mut writer2 = TcpStream::connect(addr).unwrap();
        let (reader2, _) = listener.accept().unwrap();
        reader2.set_nonblocking(true).unwrap();
        assert_ne!(reader2.as_raw_fd(), target_fd);

        // SAFETY: `reader1` and `reader2` are live descriptors owned exclusively
        // by this test. `dup2` atomically closes `reader1`'s underlying
        // descriptor and installs `reader2` at `target_fd`; forgetting `reader1`
        // transfers sole ownership of `target_fd` to `reused_owner`.
        let reused_owner = unsafe {
            let rc = libc::dup2(reader2.as_raw_fd(), target_fd);
            assert_eq!(rc, target_fd, "dup2 onto target_fd must succeed");
            std::mem::forget(reader1);
            OwnedFd::from_raw_fd(target_fd)
        };
        drop(reader2);

        // Token 11 on `target_fd` must force a fresh `EV_ADD` and observe data.
        assert!(
            !waiter
                .poll_ready(
                    &[FdWatch {
                        fd: reused_owner.as_raw_fd(),
                        token: 11,
                        enabled: true,
                    }],
                    &mut ready,
                )
                .unwrap()
        );
        writer2.write_all(b"reused-fd").unwrap();
        writer2.flush().unwrap();

        waiter.arm_park();
        assert!(
            waiter
                .wait_ready(
                    &[FdWatch {
                        fd: reused_owner.as_raw_fd(),
                        token: 11,
                        enabled: true,
                    }],
                    Some(Duration::from_secs(1)),
                    &mut ready,
                )
                .unwrap()
        );
        assert_eq!(ready, vec![target_fd]);
    }

    #[test]
    fn poll_ready_ignores_and_drains_stale_wakeup_pipe_bytes_and_surfaces_bad_fd() {
        let (waker, mut waiter) = pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _writer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (reader, _) = listener.accept().unwrap();
        reader.set_nonblocking(true).unwrap();

        // Simulate the WokeUnpolled race where `wake()` wrote 1 byte to
        // `pipe_wr` after `parked` returned to `false`.
        waiter.arm_park();
        waker.wake();
        assert!(!waker.is_parked());

        let mut ready = Vec::new();
        let fired = waiter
            .poll_ready(
                &[FdWatch {
                    fd: reader.as_raw_fd(),
                    token: 1,
                    enabled: true,
                }],
                &mut ready,
            )
            .unwrap();
        assert!(
            !fired,
            "stale wakeup-pipe byte must not report socket readiness"
        );
        assert_eq!(ready, Vec::<RawFd>::new());

        // Subsequent idle park must block instead of immediately waking on a
        // leftover byte in `pipe_rd`.
        waiter.arm_park();
        let start = Instant::now();
        let woke = waiter
            .wait_ready(
                &[FdWatch {
                    fd: reader.as_raw_fd(),
                    token: 1,
                    enabled: true,
                }],
                Some(Duration::from_millis(20)),
                &mut ready,
            )
            .unwrap();
        assert!(!woke);
        assert!(start.elapsed() >= Duration::from_millis(15));

        // An invalid fd above RLIMIT_NOFILE (EV_ERROR / POLLNVAL) must surface
        // in `ready_fds` so the caller's read pass immediately reaps it instead
        // of spinning.
        let mut bogus_ready = Vec::new();
        let bad_fd: RawFd = RawFd::MAX;
        assert!(
            waiter
                .poll_ready(
                    &[FdWatch {
                        fd: bad_fd,
                        token: 99,
                        enabled: true,
                    }],
                    &mut bogus_ready,
                )
                .unwrap()
        );
        assert_eq!(bogus_ready, vec![bad_fd]);
    }
}
