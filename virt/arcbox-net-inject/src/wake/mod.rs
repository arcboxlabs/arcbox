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
                    &[FdWatch { fd, enabled: true }],
                    Some(Duration::from_secs(1))
                )
                .unwrap()
        );

        // Unread bytes remain in `reader`, so disabling the watch must block.
        waiter.arm_park();
        let start = Instant::now();
        let fired = waiter
            .wait(
                &[FdWatch { fd, enabled: false }],
                Some(Duration::from_millis(20)),
            )
            .unwrap();
        assert!(!fired);
        assert!(start.elapsed() >= Duration::from_millis(15));
    }
}
