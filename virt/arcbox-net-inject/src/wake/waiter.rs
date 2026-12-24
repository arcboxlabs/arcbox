//! Platform event multiplexer (`kqueue` on macOS, `poll` on Linux) for
//! [`InjectWaiter`].

use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::FromRawFd;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::WakerInner;

/// Socket descriptor entry supplied to [`InjectWaiter::wait`].
#[derive(Debug, Clone, Copy)]
pub struct FdWatch {
    /// Raw socket descriptor owned by the inject thread.
    pub fd: RawFd,
    /// Whether readability or EOF on `fd` should wake this wait call.
    pub enabled: bool,
}

/// Thread-owned OS multiplexer blocking on the wakeup pipe and active inline
/// TCP sockets when `rx-inject` is idle.
pub struct InjectWaiter {
    inner: Arc<WakerInner>,
    pipe_rd: OwnedFd,
    #[cfg(target_os = "macos")]
    kq: OwnedFd,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<InjectWaiter>();
};

impl InjectWaiter {
    pub(super) fn new(inner: Arc<WakerInner>, pipe_rd: OwnedFd) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let kq = create_kqueue(pipe_rd.as_raw_fd())?;
        Ok(Self {
            inner,
            pipe_rd,
            #[cfg(target_os = "macos")]
            kq,
        })
    }

    /// Publishes `parked = true` with a `SeqCst` barrier before final queue checks.
    pub fn arm_park(&self) {
        self.inner.parked.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Clears `parked` and drains any pending bytes from the wakeup pipe.
    pub fn disarm_and_drain(&self) {
        self.inner.parked.store(false, Ordering::SeqCst);
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `pipe_rd` is a valid non-blocking OwnedFd and `buf` is live.
            let n = unsafe {
                libc::read(
                    self.pipe_rd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    /// Blocks until the wakeup pipe fires, an enabled socket in `watches`
    /// becomes readable/EOF/errored, or `timeout` elapses.
    pub fn wait(&mut self, watches: &[FdWatch], timeout: Option<Duration>) -> io::Result<bool> {
        self.inner.park_count.fetch_add(1, Ordering::Release);
        let res = self.wait_os(watches, timeout);
        self.disarm_and_drain();
        res
    }

    #[cfg(target_os = "macos")]
    fn wait_os(&self, watches: &[FdWatch], timeout: Option<Duration>) -> io::Result<bool> {
        let changes: Vec<libc::kevent> = watches.iter().copied().map(to_kevent).collect();
        let mut events = [to_kevent(FdWatch {
            fd: 0,
            enabled: false,
        }); 16];
        let ts = timeout.map(|d| libc::timespec {
            tv_sec: libc::time_t::try_from(d.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(d.subsec_nanos()),
        });
        let ts_ptr = ts.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
        let nchanges = libc::c_int::try_from(changes.len()).unwrap_or(libc::c_int::MAX);
        let nevents = libc::c_int::try_from(events.len()).unwrap_or(libc::c_int::MAX);

        // SAFETY: `kq` is a live kqueue fd, `changes` and `events` are valid
        // slices matching `nchanges`/`nevents`, and `ts` outlives the syscall.
        let nev = unsafe {
            libc::kevent(
                self.kq.as_raw_fd(),
                changes.as_ptr(),
                nchanges,
                events.as_mut_ptr(),
                nevents,
                ts_ptr,
            )
        };
        if nev < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        if nev == 0 {
            return Ok(false);
        }
        Ok(events[..nev as usize]
            .iter()
            .any(|ev| ev.flags & libc::EV_ERROR == 0))
    }

    #[cfg(not(target_os = "macos"))]
    fn wait_os(&self, watches: &[FdWatch], timeout: Option<Duration>) -> io::Result<bool> {
        let mut pfds = Vec::with_capacity(1 + watches.len());
        pfds.push(to_pollfd(self.pipe_rd.as_raw_fd()));
        pfds.extend(
            watches
                .iter()
                .filter(|w| w.enabled)
                .map(|w| to_pollfd(w.fd)),
        );

        let timeout_ms = match timeout {
            Some(d) if !d.is_zero() && d.as_millis() == 0 => 1,
            Some(d) => libc::c_int::try_from(d.as_millis()).unwrap_or(libc::c_int::MAX),
            None => -1,
        };
        let nfds = pfds.len() as libc::nfds_t;
        // SAFETY: `pfds` holds `nfds` initialized entries during the call.
        let ready = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        Ok(ready > 0)
    }
}

#[cfg(not(target_os = "macos"))]
fn to_pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

#[cfg(target_os = "macos")]
fn to_kevent(w: FdWatch) -> libc::kevent {
    let flags = if w.enabled {
        libc::EV_ADD | libc::EV_ENABLE
    } else {
        libc::EV_ADD | libc::EV_DISABLE
    };
    libc::kevent {
        ident: w.fd as usize,
        filter: libc::EVFILT_READ,
        flags,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

#[cfg(target_os = "macos")]
fn create_kqueue(pipe_rd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: `kqueue` takes no arguments and returns a new fd or -1.
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh kqueue descriptor with sole ownership.
    let kq = unsafe { OwnedFd::from_raw_fd(raw) };
    super::set_cloexec(kq.as_raw_fd())?;
    let ev = to_kevent(FdWatch {
        fd: pipe_rd,
        enabled: true,
    });
    // SAFETY: `kq` and `pipe_rd` are valid descriptors; `ev` is initialized.
    let ret = unsafe {
        libc::kevent(
            kq.as_raw_fd(),
            &raw const ev,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(kq)
}
