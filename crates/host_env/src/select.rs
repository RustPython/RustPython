use core::mem::MaybeUninit;
use core::time::Duration;
use std::io;
use std::time::Instant;

#[cfg(unix)]
pub use libc::{
    EINTR, FD_SETSIZE, PIPE_BUF, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, POLLPRI, POLLRDBAND,
    POLLRDNORM, POLLWRBAND, POLLWRNORM,
};

#[cfg(any(target_os = "linux", target_os = "android", target_os = "redox"))]
pub use libc::{
    EPOLL_CLOEXEC, EPOLLERR, EPOLLET, EPOLLEXCLUSIVE, EPOLLHUP, EPOLLIN, EPOLLMSG, EPOLLONESHOT,
    EPOLLOUT, EPOLLPRI, EPOLLRDBAND, EPOLLRDHUP, EPOLLRDNORM, EPOLLWAKEUP, EPOLLWRBAND,
    EPOLLWRNORM,
};

#[cfg(unix)]
pub mod platform {
    pub use libc::pollfd;
    pub use libc::{FD_ISSET, FD_SET, FD_SETSIZE, FD_ZERO, fd_set, select, timeval};
    use std::io;
    pub use std::os::unix::io::RawFd;

    #[must_use]
    pub const fn check_err(x: i32) -> bool {
        x < 0
    }

    pub fn last_select_error() -> io::Error {
        io::Error::last_os_error()
    }
}

#[allow(non_snake_case)]
#[cfg(windows)]
pub mod platform {
    pub use WinSock::{SOCKET as RawFd, TIMEVAL as timeval};
    use std::io;
    use windows_sys::Win32::Networking::WinSock;

    // Match CPython's Windows capacity. WinSock uses fd_count to determine
    // the array length; the windows-sys declaration has the SDK default of 64.
    pub const FD_SETSIZE: u32 = 512;

    #[allow(non_camel_case_types)]
    #[repr(C)]
    pub struct fd_set {
        fd_count: u32,
        fd_array: [RawFd; FD_SETSIZE as usize],
    }

    const _: () = {
        assert!(core::mem::align_of::<fd_set>() == core::mem::align_of::<WinSock::FD_SET>());
        assert!(
            core::mem::offset_of!(fd_set, fd_count)
                == core::mem::offset_of!(WinSock::FD_SET, fd_count)
        );
        assert!(
            core::mem::offset_of!(fd_set, fd_array)
                == core::mem::offset_of!(WinSock::FD_SET, fd_array)
        );
        assert!(
            core::mem::size_of::<fd_set>()
                == core::mem::offset_of!(fd_set, fd_array)
                    + FD_SETSIZE as usize * core::mem::size_of::<RawFd>()
        );
    };

    /// # Safety
    ///
    /// Every non-null set must point to an initialized fd_set, and timeout
    /// must be null or point to an initialized timeval.
    pub unsafe fn select(
        nfds: i32,
        readfds: *mut fd_set,
        writefds: *mut fd_set,
        errorfds: *mut fd_set,
        timeout: *const timeval,
    ) -> i32 {
        // fd_set is a count followed by a caller-sized SOCKET array. Both
        // layouts have the same alignment and offset of the array.
        unsafe {
            WinSock::select(
                nfds,
                readfds.cast(),
                writefds.cast(),
                errorfds.cast(),
                timeout,
            )
        }
    }

    /// # Safety
    ///
    /// `set` must be a valid mutable pointer to an initialized WinSock fd_set.
    pub unsafe fn FD_SET(fd: RawFd, set: *mut fd_set) {
        let mut slot = unsafe { (&raw mut (*set).fd_array).cast::<RawFd>() };
        let fd_count = unsafe { (*set).fd_count };
        for _ in 0..fd_count {
            if unsafe { *slot } == fd {
                return;
            }
            slot = unsafe { slot.add(1) };
        }
        if fd_count < FD_SETSIZE {
            unsafe {
                *slot = fd as RawFd;
                (*set).fd_count += 1;
            }
        }
    }

    /// # Safety
    ///
    /// `set` must be a valid mutable pointer to a WinSock fd_set.
    pub unsafe fn FD_ZERO(set: *mut fd_set) {
        unsafe { (*set).fd_count = 0 };
    }

    /// # Safety
    ///
    /// `set` must be a valid mutable pointer to an initialized WinSock fd_set.
    pub unsafe fn FD_ISSET(fd: RawFd, set: *mut fd_set) -> bool {
        let set = unsafe { &*set };
        set.fd_array[..set.fd_count as usize].contains(&fd)
    }

    #[must_use]
    pub fn check_err(x: i32) -> bool {
        x == WinSock::SOCKET_ERROR
    }

    pub fn last_select_error() -> io::Error {
        io::Error::from_raw_os_error(unsafe { WinSock::WSAGetLastError() })
    }
}

#[cfg(target_os = "wasi")]
pub mod platform {
    pub use libc::{FD_SETSIZE, timeval};
    use std::io;
    pub use std::os::fd::RawFd;

    pub const fn check_err(x: i32) -> bool {
        x < 0
    }

    #[repr(C)]
    pub struct fd_set {
        __nfds: usize,
        __fds: [libc::c_int; FD_SETSIZE],
    }

    #[allow(non_snake_case)]
    /// # Safety
    ///
    /// `set` must be a valid pointer to an initialized fd_set.
    pub unsafe fn FD_ISSET(fd: RawFd, set: *const fd_set) -> bool {
        let set = unsafe { &*set };
        for p in &set.__fds[..set.__nfds] {
            if *p == fd {
                return true;
            }
        }
        false
    }

    #[allow(non_snake_case)]
    /// # Safety
    ///
    /// `set` must be a valid mutable pointer to an initialized fd_set.
    pub unsafe fn FD_SET(fd: RawFd, set: *mut fd_set) {
        let set = unsafe { &mut *set };
        for p in &set.__fds[..set.__nfds] {
            if *p == fd {
                return;
            }
        }
        let n = set.__nfds;
        if n < FD_SETSIZE {
            set.__fds[n] = fd;
            set.__nfds = n + 1;
        }
    }

    #[allow(non_snake_case)]
    /// # Safety
    ///
    /// `set` must be a valid mutable pointer to an fd_set.
    pub unsafe fn FD_ZERO(set: *mut fd_set) {
        unsafe { (*set).__nfds = 0 };
    }

    unsafe extern "C" {
        pub fn select(
            nfds: libc::c_int,
            readfds: *mut fd_set,
            writefds: *mut fd_set,
            errorfds: *mut fd_set,
            timeout: *const timeval,
        ) -> libc::c_int;
    }

    pub fn last_select_error() -> io::Error {
        io::Error::last_os_error()
    }
}

pub use platform::{RawFd, timeval};

#[cfg(unix)]
pub type PollFd = platform::pollfd;

#[repr(transparent)]
pub struct FdSet(MaybeUninit<platform::fd_set>);

impl FdSet {
    pub fn new() -> Self {
        let mut fdset = MaybeUninit::zeroed();
        unsafe { platform::FD_ZERO(fdset.as_mut_ptr()) };
        Self(fdset)
    }

    pub fn insert(&mut self, fd: RawFd) {
        unsafe { platform::FD_SET(fd, self.0.as_mut_ptr()) };
    }

    pub fn contains(&mut self, fd: RawFd) -> bool {
        unsafe { platform::FD_ISSET(fd, self.0.as_mut_ptr()) }
    }

    pub fn clear(&mut self) {
        unsafe { platform::FD_ZERO(self.0.as_mut_ptr()) };
    }

    pub fn highest(&mut self) -> Option<RawFd> {
        (0..platform::FD_SETSIZE as RawFd)
            .rev()
            .find(|&fd| self.contains(fd))
    }
}

impl Default for FdSet {
    fn default() -> Self {
        Self::new()
    }
}

pub fn select(
    nfds: libc::c_int,
    readfds: &mut FdSet,
    writefds: &mut FdSet,
    errfds: &mut FdSet,
    timeout: Option<&mut timeval>,
) -> io::Result<i32> {
    let timeout = match timeout {
        Some(tv) => tv as *mut timeval,
        None => core::ptr::null_mut(),
    };
    let ret = unsafe {
        platform::select(
            nfds,
            readfds.0.as_mut_ptr(),
            writefds.0.as_mut_ptr(),
            errfds.0.as_mut_ptr(),
            timeout,
        )
    };
    if platform::check_err(ret) {
        Err(platform::last_select_error())
    } else {
        Ok(ret)
    }
}

pub fn sec_to_timeval(sec: f64) -> timeval {
    timeval {
        tv_sec: sec.trunc() as _,
        tv_usec: (sec.fract() * 1e6) as _,
    }
}

pub fn duration_to_timeval(d: Duration) -> timeval {
    let mut tv = timeval {
        tv_sec: 0 as _,
        tv_usec: d.subsec_micros() as _,
    };
    tv.tv_sec = saturate_secs(d.as_secs(), tv.tv_sec);
    tv
}

pub fn duration_to_timeval_ceiling(duration: Duration) -> Option<timeval> {
    let micros = i64::try_from(duration.as_nanos().div_ceil(1000)).ok()?;
    timeval_from_microseconds(micros)
}

#[allow(clippy::useless_conversion, reason = "timeval fields can be 32-bit")]
pub fn timeval_from_microseconds(micros: i64) -> Option<timeval> {
    Some(timeval {
        tv_sec: micros.div_euclid(1_000_000).try_into().ok()?,
        tv_usec: micros.rem_euclid(1_000_000).try_into().ok()?,
    })
}

fn saturate_secs<T>(secs: u64, _sample: T) -> T
where
    T: TryFrom<u64> + TryFrom<i32>,
{
    T::try_from(secs).unwrap_or_else(|_| {
        T::try_from(i32::MAX).unwrap_or_else(|_| {
            T::try_from(0u64).unwrap_or_else(|_| unreachable!("tv_sec holds 0"))
        })
    })
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WaitKind {
    Read,
    Write,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WaitFd {
    Ready,
    Timeout,
}

#[derive(Debug)]
pub enum WaitFdError {
    Interrupted,
    Io(io::Error),
}

#[cfg(windows)]
type WaitFdArg = std::os::windows::io::RawSocket;
#[cfg(not(windows))]
type WaitFdArg = RawFd;

pub fn wait_fd(
    fd: WaitFdArg,
    kind: WaitKind,
    deadline: Option<Instant>,
) -> Result<WaitFd, WaitFdError> {
    #[cfg(unix)]
    {
        wait_fd_poll(fd, kind, deadline)
    }
    #[cfg(windows)]
    {
        wait_fd_select(fd as RawFd, kind, deadline)
    }
    #[cfg(not(any(unix, windows)))]
    {
        wait_fd_select(fd, kind, deadline)
    }
}

#[cfg(unix)]
fn wait_fd_poll(
    fd: RawFd,
    kind: WaitKind,
    deadline: Option<Instant>,
) -> Result<WaitFd, WaitFdError> {
    let events = match kind {
        WaitKind::Read => POLLIN | POLLPRI,
        WaitKind::Write => POLLOUT,
    };
    let mut fds = [PollFd {
        fd,
        events,
        revents: 0,
    }];
    loop {
        let (timeout, is_capped) = match deadline {
            None => (-1, false),
            Some(deadline) => {
                match deadline.checked_duration_since(Instant::now()) {
                    // Deadline already passed: still poll once with 0 so a
                    // readable/writable socket is not reported as timed out
                    // after scheduling delay between starting the timer and
                    // entering poll.
                    None => (0, false),
                    Some(remaining) => match duration_as_millis_ceiling(remaining) {
                        Some(ms) => (ms, false),
                        None => (i32::MAX, true),
                    },
                }
            }
        };
        match poll_fds(&mut fds, timeout) {
            Ok(0) if is_capped => {}
            Ok(0) => return Ok(WaitFd::Timeout),
            Ok(_) if fds[0].revents & POLLNVAL != 0 => {
                return Err(WaitFdError::Io(io::Error::from_raw_os_error(libc::EBADF)));
            }
            Ok(_) => return Ok(WaitFd::Ready),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                return Err(WaitFdError::Interrupted);
            }
            Err(err) => return Err(WaitFdError::Io(err)),
        }
    }
}

#[cfg(not(unix))]
fn wait_fd_select(
    fd: RawFd,
    kind: WaitKind,
    deadline: Option<Instant>,
) -> Result<WaitFd, WaitFdError> {
    let mut reads = FdSet::new();
    let mut writes = FdSet::new();
    let mut errs = FdSet::new();
    match kind {
        WaitKind::Read => {
            reads.insert(fd);
            errs.insert(fd);
        }
        WaitKind::Write => {
            writes.insert(fd);
            errs.insert(fd);
        }
    }
    let mut timeout = match deadline {
        None => None,
        Some(deadline) => {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO);
            Some(duration_to_timeval(remaining))
        }
    };
    let nfds = cfg_select! {
        windows => 0,
        _ => fd.saturating_add(1) as libc::c_int,
    };
    match select(nfds, &mut reads, &mut writes, &mut errs, timeout.as_mut()) {
        Ok(0) => Ok(WaitFd::Timeout),
        Ok(_) => Ok(WaitFd::Ready),
        Err(err) if err.kind() == io::ErrorKind::Interrupted => Err(WaitFdError::Interrupted),
        Err(err) => Err(WaitFdError::Io(err)),
    }
}

/// Convert a duration to a `poll(2)` millisecond timeout, rounding toward +∞.
#[cfg(unix)]
pub fn duration_as_millis_ceiling(d: Duration) -> Option<i32> {
    let mut ms = d.as_millis();
    if Duration::from_millis(ms.min(u128::from(u64::MAX)) as u64) < d {
        ms = ms.saturating_add(1);
    }
    i32::try_from(ms).ok()
}

#[cfg(unix)]
#[inline]
pub fn search_poll_fd(fds: &[PollFd], fd: i32) -> Result<usize, usize> {
    fds.binary_search_by_key(&fd, |pfd| pfd.fd)
}

#[cfg(unix)]
pub fn insert_poll_fd(fds: &mut Vec<PollFd>, fd: i32, events: i16) {
    match search_poll_fd(fds, fd) {
        Ok(i) => fds[i].events = events,
        Err(i) => fds.insert(
            i,
            PollFd {
                fd,
                events,
                revents: 0,
            },
        ),
    }
}

#[cfg(unix)]
pub fn get_poll_fd_mut(fds: &mut [PollFd], fd: i32) -> Option<&mut PollFd> {
    search_poll_fd(fds, fd).ok().map(move |i| &mut fds[i])
}

#[cfg(unix)]
pub fn remove_poll_fd(fds: &mut Vec<PollFd>, fd: i32) -> Option<PollFd> {
    search_poll_fd(fds, fd).ok().map(|i| fds.remove(i))
}

#[cfg(unix)]
pub fn poll_fds(fds: &mut [PollFd], timeout: i32) -> std::io::Result<i32> {
    let res = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
    if res < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(res)
    }
}

// ppoll preserves Python's nanosecond timeout on platforms with a supported
// binding. Other poll backends continue to use rounded signed milliseconds.
#[cfg(unix)]
pub struct PollTimeout {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    timespec: Option<libc::timespec>,
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    milliseconds: i32,
}

#[cfg(unix)]
impl PollTimeout {
    #[allow(clippy::useless_conversion, reason = "time_t can be 32-bit")]
    pub fn from_nanoseconds(timeout: Option<i64>) -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(nanoseconds) = timeout {
            // CPython validates timespec even for negative (infinite) waits.
            // Floor division matches the normalized signed timespec seconds.
            crate::time::TimeT::try_from(nanoseconds.div_euclid(1_000_000_000)).ok()?;
        }
        Self::from_duration(
            timeout
                .filter(|&ns| ns >= 0)
                .map(|ns| Duration::from_nanos(ns as u64)),
        )
    }

    pub fn from_duration(timeout: Option<Duration>) -> Option<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let timespec = match timeout {
                Some(duration) => Some(libc::timespec {
                    tv_sec: duration.as_secs().try_into().ok()?,
                    tv_nsec: duration.subsec_nanos() as _,
                }),
                None => None,
            };
            Some(Self { timespec })
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let milliseconds = match timeout {
                Some(duration) => duration_as_millis_ceiling(duration)?,
                None => -1,
            };
            Some(Self { milliseconds })
        }
    }
}

#[cfg(unix)]
pub fn poll_fds_with_timeout(fds: &mut [PollFd], timeout: &PollTimeout) -> io::Result<i32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let timespec = timeout.timespec.as_ref().map_or(core::ptr::null(), |ts| ts);
        // A null mask preserves the calling thread's signal mask. libc owns
        // any platform-specific copying needed by the ppoll syscall.
        let result = unsafe {
            libc::ppoll(
                fds.as_mut_ptr(),
                fds.len() as _,
                timespec,
                core::ptr::null(),
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result)
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        poll_fds(fds, timeout.milliseconds)
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "redox"))]
pub mod epoll {
    use std::os::fd::{IntoRawFd, RawFd};

    // Keep the native event layout inside host_env while allowing the syscall
    // to initialize a Vec of these transparent wrappers directly.
    #[repr(transparent)]
    pub struct Event(libc::epoll_event);

    impl Event {
        pub fn data(&self) -> u64 {
            self.0.u64
        }

        pub fn flags(&self) -> u32 {
            self.0.events
        }
    }
    pub use rustix::event::epoll::EventFlags;

    // Python exposes descriptor integers and permits aliases via fromfd(). The
    // descriptor may therefore already be closed when this wrapper is dropped.
    #[derive(Debug)]
    pub struct EpollFd(RawFd);

    impl EpollFd {
        pub fn from_raw(fd: RawFd) -> Self {
            Self(fd)
        }

        pub fn as_raw(&self) -> RawFd {
            self.0
        }
    }

    impl Drop for EpollFd {
        fn drop(&mut self) {
            if self.0 != -1 {
                let _ = nix::unistd::close(self.0);
            }
        }
    }

    #[derive(Debug)]
    pub enum WaitError {
        Interrupted,
        Io(std::io::Error),
    }

    pub fn create() -> std::io::Result<EpollFd> {
        rustix::event::epoll::create(rustix::event::epoll::CreateFlags::CLOEXEC)
            .map(|fd| EpollFd(fd.into_raw_fd()))
            .map_err(Into::into)
    }

    pub fn close(mut fd: EpollFd) -> nix::Result<()> {
        let raw = core::mem::replace(&mut fd.0, -1);
        nix::unistd::close(raw)
    }

    fn control(epoll: &EpollFd, op: i32, fd: RawFd, data: u64, events: u32) -> std::io::Result<()> {
        let mut event = libc::epoll_event {
            events,
            u64: data,
            #[cfg(target_os = "redox")]
            _pad: 0,
        };
        // Both descriptors come from Python and may be invalid. The syscall
        // reports that as an error without asserting Rust descriptor ownership.
        let result = unsafe { libc::epoll_ctl(epoll.0, op, fd, &mut event) };
        if result < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn add(epoll: &EpollFd, fd: RawFd, data: u64, events: u32) -> std::io::Result<()> {
        control(epoll, libc::EPOLL_CTL_ADD, fd, data, events)
    }

    pub fn modify(epoll: &EpollFd, fd: RawFd, data: u64, events: u32) -> std::io::Result<()> {
        control(epoll, libc::EPOLL_CTL_MOD, fd, data, events)
    }

    pub fn delete(epoll: &EpollFd, fd: RawFd) -> std::io::Result<()> {
        control(epoll, libc::EPOLL_CTL_DEL, fd, 0, 0)
    }

    pub fn wait(
        epoll: &EpollFd,
        events: &mut Vec<Event>,
        timeout: i32,
    ) -> Result<usize, WaitError> {
        events.clear();
        // Event is transparent over libc's native event layout, and capacity
        // is bounded by Python's i32 maxevents. epoll_wait initializes each
        // returned element, so the cast and subsequent set_len are valid.
        let result = unsafe {
            libc::epoll_wait(
                epoll.0,
                events.as_mut_ptr().cast::<libc::epoll_event>(),
                events.capacity().min(i32::MAX as usize) as i32,
                timeout,
            )
        };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            return if error.kind() == std::io::ErrorKind::Interrupted {
                Err(WaitError::Interrupted)
            } else {
                Err(WaitError::Io(error))
            };
        }
        let count = result as usize;
        unsafe { events.set_len(count) };
        Ok(count)
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
))]
pub mod kqueue {
    use alloc::sync::{Arc, Weak};
    use core::sync::atomic::{AtomicI32, Ordering};
    use core::time::Duration;
    use parking_lot::Mutex;
    use std::io;
    use std::os::fd::BorrowedFd;

    pub use libc::{
        EV_ADD, EV_CLEAR, EV_DELETE, EV_DISABLE, EV_ENABLE, EV_EOF, EV_ERROR, EV_FLAG1, EV_ONESHOT,
        EV_SYSFLAGS, EVFILT_AIO, EVFILT_PROC, EVFILT_READ, EVFILT_SIGNAL, EVFILT_TIMER,
        EVFILT_VNODE, EVFILT_WRITE, NOTE_ATTRIB, NOTE_CHILD, NOTE_DELETE, NOTE_EXEC, NOTE_EXIT,
        NOTE_EXTEND, NOTE_FORK, NOTE_LINK, NOTE_LOWAT, NOTE_PDATAMASK, NOTE_RENAME, NOTE_REVOKE,
        NOTE_TRACK, NOTE_TRACKERR, NOTE_WRITE,
    };

    #[cfg_attr(target_os = "freebsd", allow(deprecated))]
    pub const NOTE_PCTRLMASK: u32 = libc::NOTE_PCTRLMASK;

    // NetBSD widths differ from i16/u16; the cast is a no-op elsewhere.
    #[allow(clippy::unnecessary_cast)]
    pub const DEFAULT_FILTER: i16 = EVFILT_READ as i16;
    #[allow(clippy::unnecessary_cast)]
    pub const DEFAULT_FLAGS: u16 = EV_ADD as u16;

    #[derive(Copy, Clone, Debug)]
    pub struct Timespec {
        pub sec: i64,
        pub nsec: i64,
    }

    impl Timespec {
        pub fn from_secs(secs: f64) -> Option<Self> {
            if !secs.is_finite() || secs > i64::MAX as f64 {
                return None;
            }
            let mut sec = secs.trunc() as i64;
            let mut nsec = ((secs - sec as f64) * 1e9).round() as i64;
            if nsec >= 1_000_000_000 {
                sec = sec.saturating_add(1);
                nsec -= 1_000_000_000;
            }
            Some(Self { sec, nsec })
        }

        pub fn from_duration(d: Duration) -> Self {
            Self {
                sec: d.as_secs() as i64,
                nsec: i64::from(d.subsec_nanos()),
            }
        }

        pub fn to_duration(self) -> Option<Duration> {
            if self.sec < 0 || !(0..1_000_000_000).contains(&self.nsec) {
                return None;
            }
            Some(Duration::new(self.sec as u64, self.nsec as u32))
        }

        fn to_libc(self) -> libc::timespec {
            libc::timespec {
                tv_sec: self.sec,
                tv_nsec: self.nsec,
            }
        }
    }

    #[derive(Copy, Clone, Debug, Default)]
    pub struct Event {
        pub ident: usize,
        pub filter: i16,
        pub flags: u16,
        pub fflags: u32,
        pub data: isize,
        pub udata: usize,
    }

    impl Event {
        pub fn to_libc(self) -> libc::kevent {
            // Field widths and optional `ext` differ across BSDs; assign
            // rather than using a struct literal.
            let mut ev: libc::kevent = unsafe { core::mem::zeroed() };
            ev.ident = self.ident as _;
            ev.filter = self.filter as _;
            ev.flags = self.flags as _;
            ev.fflags = self.fflags as _;
            ev.data = self.data as _;
            ev.udata = self.udata as *mut libc::c_void;
            ev
        }

        #[allow(clippy::unnecessary_cast)]
        pub fn from_libc(e: libc::kevent) -> Self {
            Self {
                ident: e.ident as usize,
                filter: e.filter as i16,
                flags: e.flags as u16,
                fflags: e.fflags as u32,
                data: e.data as isize,
                udata: e.udata as usize,
            }
        }
    }

    static OPEN: Mutex<Vec<Weak<AtomicI32>>> = Mutex::new(Vec::new());

    fn register_open(cell: &Arc<AtomicI32>) {
        let mut open = OPEN.lock();
        open.retain(|w| w.strong_count() > 0);
        open.push(Arc::downgrade(cell));
    }

    pub fn create() -> io::Result<Arc<AtomicI32>> {
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        if let Err(err) = crate::posix::set_inheritable(borrowed, false) {
            let _ = unsafe { libc::close(fd) };
            return Err(err);
        }
        let cell = Arc::new(AtomicI32::new(fd));
        register_open(&cell);
        Ok(cell)
    }

    pub fn from_fd(fd: i32) -> Arc<AtomicI32> {
        let cell = Arc::new(AtomicI32::new(fd));
        register_open(&cell);
        cell
    }

    pub fn close(cell: &AtomicI32) -> io::Result<()> {
        let fd = cell.swap(-1, Ordering::SeqCst);
        if fd < 0 {
            return Ok(());
        }
        let ret = unsafe { libc::close(fd) };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn fd(cell: &AtomicI32) -> i32 {
        cell.load(Ordering::SeqCst)
    }

    pub fn kevent(
        kq: i32,
        changelist: &[Event],
        eventlist: &mut [Event],
        timeout: Option<&Timespec>,
    ) -> io::Result<usize> {
        let chl: Vec<libc::kevent> = changelist.iter().copied().map(Event::to_libc).collect();
        let mut evl = vec![unsafe { core::mem::zeroed() }; eventlist.len()];
        let timeout = timeout.map(|t| t.to_libc());
        let timeout = timeout.as_ref().map_or(core::ptr::null(), |t| t);
        let ret = unsafe {
            libc::kevent(
                kq,
                chl.as_ptr(),
                chl.len() as _,
                evl.as_mut_ptr(),
                evl.len() as _,
                timeout,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = ret as usize;
        for (dst, src) in eventlist.iter_mut().zip(evl.into_iter().take(n)) {
            *dst = Event::from_libc(src);
        }
        Ok(n)
    }

    pub fn mark_closed_after_fork() {
        // After fork only this thread exists. If the parent held OPEN,
        // the child's copy stays locked until it is released.
        if OPEN.try_lock().is_none() {
            unsafe { OPEN.force_unlock() };
        }
        let mut open = OPEN.lock();
        for weak in open.drain(..) {
            if let Some(cell) = weak.upgrade() {
                cell.store(-1, Ordering::SeqCst);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_to_timeval_uses_micros() {
        let tv = duration_to_timeval(Duration::from_micros(1_500_250));
        assert_eq!(tv.tv_sec as u64, 1);
        assert_eq!(tv.tv_usec as u32, 500_250);
    }

    #[cfg(unix)]
    #[test]
    fn wait_fd_sees_ready_socket_after_deadline() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (r, w): (i32, i32) = fds.into();
        let n = unsafe { libc::write(w, b"x".as_ptr().cast(), 1) };
        assert_eq!(n, 1);
        let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        let result = wait_fd(r, WaitKind::Read, Some(past));
        unsafe {
            libc::close(r);
            libc::close(w);
        }
        assert!(matches!(result, Ok(WaitFd::Ready)));
    }

    #[cfg(unix)]
    #[test]
    fn wait_fd_times_out_when_deadline_passed_and_not_ready() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (r, w): (i32, i32) = fds.into();
        let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        let result = wait_fd(r, WaitKind::Read, Some(past));
        unsafe {
            libc::close(r);
            libc::close(w);
        }
        assert!(matches!(result, Ok(WaitFd::Timeout)));
    }

    #[cfg(unix)]
    #[test]
    fn poll_timeout_rounds_fractional_millis_up() {
        assert_eq!(duration_as_millis_ceiling(Duration::ZERO), Some(0));
        assert_eq!(
            duration_as_millis_ceiling(Duration::from_micros(100)),
            Some(1)
        );
        assert_eq!(
            duration_as_millis_ceiling(Duration::from_millis(1)),
            Some(1)
        );
        assert_eq!(
            duration_as_millis_ceiling(Duration::from_micros(1100)),
            Some(2)
        );
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    ))]
    #[test]
    fn timespec_carries_nanosecond_overflow() {
        let ts = kqueue::Timespec::from_secs(0.999_999_999_9).unwrap();
        assert_eq!(ts.sec, 1);
        assert!(ts.nsec < 1_000_000_000);
        assert!(kqueue::Timespec::from_secs(f64::INFINITY).is_none());
        assert!(kqueue::Timespec::from_secs(f64::NAN).is_none());
    }
}
