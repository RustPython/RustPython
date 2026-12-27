#[cfg(any(unix, target_os = "wasi"))]
use alloc::ffi::CString;
use core::time::Duration;
use std::time::{SystemTime, SystemTimeError, UNIX_EPOCH};

#[cfg(any(target_env = "msvc", target_os = "wasi"))]
use alloc::string::String;

pub const SEC_TO_MS: i64 = 1000;
pub const MS_TO_US: i64 = 1000;
pub const SEC_TO_US: i64 = SEC_TO_MS * MS_TO_US;
pub const US_TO_NS: i64 = 1000;
pub const MS_TO_NS: i64 = MS_TO_US * US_TO_NS;
pub const SEC_TO_NS: i64 = SEC_TO_MS * MS_TO_NS;
pub const NS_TO_MS: i64 = 1000 * 1000;
pub const NS_TO_US: i64 = 1000;

/// Access to the C runtime's `tzset` / `timezone` / `altzone` / `daylight` / `tzname`
/// globals used by Python's `time` module.
///
/// Not available under MSVC (which exposes these only via the
/// `_get_tzname`-style helpers) or on `wasm32` (no libc tz state).
#[cfg(all(not(target_env = "msvc"), not(target_arch = "wasm32")))]
pub mod tz {
    use alloc::string::String;

    unsafe extern "C" {
        #[link_name = "tzset"]
        fn c_tzset();
    }

    pub fn tzset() {
        unsafe { c_tzset() }
    }

    /// Timezone values shared by `time` module initialization and `time.tzset()`.
    #[derive(Clone, Debug)]
    pub struct TzInfo {
        pub timezone: core::ffi::c_long,
        pub altzone: core::ffi::c_long,
        pub daylight: core::ffi::c_int,
        pub tzname: (String, String),
    }

    /// Derive the timezone values from the January and July `localtime`
    /// results, as CPython's `init_timezone()` does where `struct tm` has
    /// `tm_zone`. The C globals cannot describe a DST shift that is not exactly
    /// one hour (e.g. `Australia/Lord_Howe`) where libc has no `altzone`.
    #[cfg(all(
        unix,
        not(any(target_os = "solaris", target_os = "illumos", target_os = "aix"))
    ))]
    #[must_use]
    pub fn tz_info() -> TzInfo {
        const YEAR: super::TimeT = (365 * 24 + 6) * 3600;

        fn offset_and_name(when: super::TimeT) -> Option<(core::ffi::c_long, String)> {
            let tm = super::localtime_from_timestamp(when)?;
            let name = if tm.tm_zone.is_null() {
                String::from("   ")
            } else {
                unsafe { core::ffi::CStr::from_ptr(tm.tm_zone) }
                    .to_string_lossy()
                    .into_owned()
            };
            Some((-(tm.tm_gmtoff as core::ffi::c_long), name))
        }

        let year_start = (super::current_time_t() / YEAR) * YEAR;
        let (jan_zone, jan_name) =
            offset_and_name(year_start).unwrap_or_else(|| (0, String::from("UTC")));
        // With a 32-bit `time_t` this July can overflow; the previous one then
        // still shows the other season.
        let july = year_start
            .checked_add(YEAR / 2)
            .unwrap_or_else(|| year_start - YEAR / 2);
        let (july_zone, july_name) =
            offset_and_name(july).unwrap_or_else(|| (jan_zone, jan_name.clone()));

        let daylight = core::ffi::c_int::from(jan_zone != july_zone);
        if jan_zone < july_zone {
            // DST is reversed in the southern hemisphere.
            TzInfo {
                timezone: july_zone,
                altzone: jan_zone,
                daylight,
                tzname: (july_name, jan_name),
            }
        } else {
            TzInfo {
                timezone: jan_zone,
                altzone: july_zone,
                daylight,
                tzname: (jan_name, july_name),
            }
        }
    }

    /// Read the timezone values from the C globals, for the targets whose
    /// `struct tm` has no `tm_zone`.
    #[cfg(not(all(
        unix,
        not(any(target_os = "solaris", target_os = "illumos", target_os = "aix"))
    )))]
    #[must_use]
    pub fn tz_info() -> TzInfo {
        unsafe extern "C" {
            #[link_name = "daylight"]
            static c_daylight: core::ffi::c_int;
            #[link_name = "timezone"]
            static c_timezone: core::ffi::c_long;
            // Set by `build.rs` when `time.h` exposes `altzone` (CPython `HAVE_ALTZONE`).
            #[cfg(has_altzone)]
            #[link_name = "altzone"]
            static c_altzone: core::ffi::c_long;
            #[link_name = "tzname"]
            static c_tzname: [*const core::ffi::c_char; 2];
        }

        unsafe fn to_str(s: *const core::ffi::c_char) -> String {
            unsafe { core::ffi::CStr::from_ptr(s) }
                .to_string_lossy()
                .into_owned()
        }

        let timezone = unsafe { c_timezone };
        #[cfg(has_altzone)]
        let altzone = unsafe { c_altzone };
        // Same fallback as CPython without `HAVE_ALTZONE`.
        #[cfg(not(has_altzone))]
        let altzone = timezone - 3600;

        TzInfo {
            timezone,
            altzone,
            daylight: unsafe { c_daylight },
            tzname: unsafe { (to_str(c_tzname[0]), to_str(c_tzname[1])) },
        }
    }
}

pub fn duration_since_system_now() -> Result<Duration, SystemTimeError> {
    SystemTime::now().duration_since(UNIX_EPOCH)
}

#[cfg(any(unix, target_os = "wasi"))]
#[cfg_attr(target_env = "musl", allow(deprecated))]
pub type TimeT = libc::time_t;

#[cfg(windows)]
pub type TimeT = libc::time64_t;

#[cfg(any(unix, target_os = "wasi"))]
#[derive(Clone, Copy, Debug)]
pub struct ProcessTimes {
    pub user: f64,
    pub system: f64,
    pub children_user: f64,
    pub children_system: f64,
    pub elapsed: f64,
}

#[cfg(any(unix, target_os = "wasi"))]
#[cfg_attr(target_env = "musl", allow(deprecated))]
pub fn current_time_t() -> TimeT {
    unsafe { libc::time(core::ptr::null_mut()) }
}

#[cfg(any(unix, target_os = "wasi"))]
fn tm_output_buffer() -> core::mem::MaybeUninit<libc::tm> {
    // WASI libc's calendar conversions need not write the non-POSIX __tm_nsec.
    #[cfg(target_os = "wasi")]
    let out = core::mem::MaybeUninit::zeroed();
    #[cfg(not(target_os = "wasi"))]
    let out = core::mem::MaybeUninit::uninit();
    out
}

#[cfg(any(unix, target_os = "wasi"))]
#[cfg_attr(target_env = "musl", allow(deprecated))]
pub fn gmtime_from_timestamp(when: TimeT) -> Option<libc::tm> {
    let mut out = tm_output_buffer();
    let ret = unsafe { libc::gmtime_r(&when, out.as_mut_ptr()) };
    (!ret.is_null()).then(|| unsafe { out.assume_init() })
}

#[cfg(target_os = "wasi")]
pub fn wasi_gmtime_from_timestamp(when: TimeT) -> std::io::Result<libc::tm> {
    crate::os::clear_errno();
    gmtime_from_timestamp(when).ok_or_else(|| {
        let errno = crate::os::get_errno();
        std::io::Error::from_raw_os_error(if errno == 0 { libc::EINVAL } else { errno })
    })
}

#[cfg(any(unix, target_os = "wasi"))]
#[cfg_attr(target_env = "musl", allow(deprecated))]
pub fn localtime_from_timestamp(when: TimeT) -> Option<libc::tm> {
    let mut out = tm_output_buffer();
    let ret = unsafe { libc::localtime_r(&when, out.as_mut_ptr()) };
    (!ret.is_null()).then(|| unsafe { out.assume_init() })
}

#[cfg(target_os = "wasi")]
pub fn wasi_localtime_from_timestamp(when: TimeT) -> std::io::Result<libc::tm> {
    crate::os::clear_errno();
    localtime_from_timestamp(when).ok_or_else(|| {
        let errno = crate::os::get_errno();
        std::io::Error::from_raw_os_error(if errno == 0 { libc::EINVAL } else { errno })
    })
}

#[cfg(target_os = "wasi")]
pub struct WasiTimeZoneInfo {
    pub timezone: i32,
    pub altzone: i32,
    pub daylight: i32,
    pub tzname: (String, String),
}

/// CPython's `init_timezone` fallback for platforms without `tzname`.
#[cfg(target_os = "wasi")]
pub fn wasi_timezone_info() -> Option<WasiTimeZoneInfo> {
    const YEAR: TimeT = (365 * 24 + 6) * 3600;
    const MAX_TIMEZONE: i32 = 48 * 3600;

    fn sample(when: TimeT) -> Option<(i32, String)> {
        let tm = localtime_from_timestamp(when)?;
        // tm_gmtoff counts seconds east of UTC; the module attributes count west.
        let offset = tm.__tm_gmtoff.checked_neg()?;
        if !(-MAX_TIMEZONE..=MAX_TIMEZONE).contains(&offset) {
            return None;
        }
        let zone = if tm.__tm_zone.is_null() {
            b"   ".as_slice()
        } else {
            // localtime_r returns a pointer to a NUL-terminated libc zone name.
            unsafe { core::ffi::CStr::from_ptr(tm.__tm_zone) }.to_bytes()
        };
        let zone = String::from_utf8(zone[..zone.len().min(9)].to_vec()).ok()?;
        Some((offset, zone))
    }

    let start = (current_time_t() / YEAR) * YEAR;
    let jan = sample(start)?;
    let july = sample(start + YEAR / 2)?;
    let (standard, alternate) = if jan.0 < july.0 {
        (july, jan)
    } else {
        (jan, july)
    };
    Some(WasiTimeZoneInfo {
        timezone: standard.0,
        altzone: alternate.0,
        daylight: i32::from(standard.0 != alternate.0),
        tzname: (standard.1, alternate.1),
    })
}

#[cfg(any(unix, target_os = "wasi"))]
pub fn mktime(tm: &mut libc::tm) -> TimeT {
    unsafe { libc::mktime(tm) }
}

#[cfg(windows)]
unsafe extern "C" {
    fn _gmtime64_s(tm: *mut libc::tm, time: *const TimeT) -> libc::c_int;
    fn _localtime64_s(tm: *mut libc::tm, time: *const TimeT) -> libc::c_int;
    #[link_name = "_mktime64"]
    fn c_mktime(tm: *mut libc::tm) -> TimeT;
    #[link_name = "_time64"]
    fn c_time(time: *mut TimeT) -> TimeT;
}

#[cfg(windows)]
#[cfg_attr(target_env = "musl", allow(deprecated))]
pub fn current_time_t() -> TimeT {
    unsafe { c_time(core::ptr::null_mut()) }
}

#[cfg(windows)]
#[derive(Debug)]
pub enum TimestampError {
    FiletimeOutOfRange,
    Os(std::io::Error),
}

#[cfg(windows)]
fn windows_filetime(when: TimeT, local: bool) -> Result<libc::tm, TimestampError> {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };

    const SECS_BETWEEN_EPOCHS: i64 = 11_644_473_600;
    if when < -SECS_BETWEEN_EPOCHS {
        return Err(TimestampError::FiletimeOutOfRange);
    }
    // Only negative timestamps reach this fallback, so the FILETIME cannot overflow.
    debug_assert!(when < 0);
    let ticks = ((when + SECS_BETWEEN_EPOCHS) as u64) * 10_000_000;
    let filetime = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    if unsafe { FileTimeToSystemTime(&filetime, &mut utc) } == 0 {
        return Err(TimestampError::Os(std::io::Error::last_os_error()));
    }
    let time = if local {
        let mut result = SYSTEMTIME::default();
        // Unlike FileTimeToLocalFileTime, this applies DST rules for the timestamp.
        if unsafe { SystemTimeToTzSpecificLocalTime(core::ptr::null(), &utc, &mut result) } == 0 {
            return Err(TimestampError::Os(std::io::Error::last_os_error()));
        }
        result
    } else {
        utc
    };
    const DAYS_BEFORE_MONTH: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let year = i32::from(time.wYear);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let yday = DAYS_BEFORE_MONTH[usize::from(time.wMonth - 1)] + i32::from(time.wDay) - 1
        + i32::from(time.wMonth > 2 && leap);
    Ok(libc::tm {
        tm_year: year - 1900,
        tm_mon: i32::from(time.wMonth) - 1,
        tm_mday: i32::from(time.wDay),
        tm_hour: i32::from(time.wHour),
        tm_min: i32::from(time.wMinute),
        tm_sec: i32::from(time.wSecond),
        tm_wday: i32::from(time.wDayOfWeek),
        tm_yday: yday,
        tm_isdst: if local { -1 } else { 0 },
    })
}

#[cfg(windows)]
pub fn gmtime_from_timestamp(when: TimeT) -> Result<libc::tm, TimestampError> {
    if when < 0 {
        return windows_filetime(when, false);
    }
    let mut out = core::mem::MaybeUninit::<libc::tm>::uninit();
    let err = unsafe { _gmtime64_s(out.as_mut_ptr(), &when) };
    if err != 0 {
        return Err(TimestampError::Os(crate::os::io_error_from_errno(err)));
    }
    Ok(unsafe { out.assume_init() })
}

#[cfg(windows)]
pub fn localtime_from_timestamp(when: TimeT) -> Result<libc::tm, TimestampError> {
    if when < 0 {
        return windows_filetime(when, true);
    }
    let mut out = core::mem::MaybeUninit::<libc::tm>::uninit();
    let err = unsafe { _localtime64_s(out.as_mut_ptr(), &when) };
    if err != 0 {
        return Err(TimestampError::Os(crate::os::io_error_from_errno(err)));
    }
    Ok(unsafe { out.assume_init() })
}

#[cfg(windows)]
pub fn mktime(tm: &mut libc::tm) -> TimeT {
    unsafe { crate::suppress_iph!(c_mktime(tm)) }
}

#[cfg(any(unix, windows, target_os = "wasi"))]
pub fn strerror(errno: i32) -> String {
    unsafe { core::ffi::CStr::from_ptr(libc::strerror(errno)) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(unix)]
pub fn nix_errno_display(errno: i32) -> String {
    nix::errno::Errno::from_raw(errno).to_string()
}

#[cfg(all(unix, not(any(target_os = "redox", target_os = "android"))))]
pub fn getloadavg() -> std::io::Result<[f64; 3]> {
    let mut loadavg = [0f64; 3];
    let ok = unsafe { libc::getloadavg(loadavg.as_mut_ptr(), 3) };
    if ok != 3 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(loadavg)
    }
}

#[cfg(unix)]
pub fn waitstatus_to_exitcode(status: libc::c_int) -> Result<i32, WaitStatusError> {
    if libc::WIFEXITED(status) {
        let exitcode = libc::WEXITSTATUS(status);
        if exitcode < 0 {
            Err(WaitStatusError::InvalidExitStatus(exitcode))
        } else {
            Ok(exitcode)
        }
    } else if libc::WIFSIGNALED(status) {
        let signal = libc::WTERMSIG(status);
        if signal <= 0 {
            Err(WaitStatusError::InvalidTermSignal(signal))
        } else {
            Ok(-signal)
        }
    } else if libc::WIFSTOPPED(status) {
        Err(WaitStatusError::Stopped(libc::WSTOPSIG(status)))
    } else {
        Err(WaitStatusError::InvalidStatus(status))
    }
}

#[cfg(unix)]
#[derive(Debug)]
pub enum WaitStatusError {
    InvalidExitStatus(i32),
    InvalidTermSignal(i32),
    Stopped(i32),
    InvalidStatus(i32),
}

#[cfg(target_os = "wasi")]
pub const PROCESS_CLOCK_RESOLUTION: f64 = 1.0 / SEC_TO_NS as f64;

#[cfg(target_os = "wasi")]
pub fn process_clock() -> Option<Duration> {
    // WASI's process-clock emulation uses monotonic elapsed time, and its
    // CLOCKS_PER_SEC is 1_000_000_000. Keep the tick count integral.
    let ticks = unsafe { libc::clock() };
    u64::try_from(ticks).ok().map(Duration::from_nanos)
}

#[cfg(any(unix, target_os = "wasi"))]
pub fn process_times() -> std::io::Result<ProcessTimes> {
    let mut t = libc::tms {
        tms_utime: 0,
        tms_stime: 0,
        tms_cutime: 0,
        tms_cstime: 0,
    };

    let tick_for_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if tick_for_second <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    let tick_for_second = tick_for_second as f64;
    // CPython also calls wasi-libc's emulated times() and divides by _SC_CLK_TCK.
    // WASI uses a monotonic clock here, not native per-process CPU accounting.
    let c = unsafe { libc::times(&mut t as *mut _) };
    if c == (-1i8) as libc::clock_t {
        return Err(std::io::Error::last_os_error());
    }

    Ok(ProcessTimes {
        user: t.tms_utime as f64 / tick_for_second,
        system: t.tms_stime as f64 / tick_for_second,
        children_user: t.tms_cutime as f64 / tick_for_second,
        children_system: t.tms_cstime as f64 / tick_for_second,
        elapsed: c as f64 / tick_for_second,
    })
}

#[cfg(any(unix, target_os = "wasi"))]
#[derive(Copy, Clone, Debug)]
// WASI libc represents clockid_t as an opaque pointer type without Eq or PartialEq.
#[cfg_attr(unix, derive(Eq, PartialEq))]
pub struct ClockId(libc::clockid_t);

#[cfg(any(unix, target_os = "wasi"))]
impl ClockId {
    pub const fn from_raw(raw: libc::clockid_t) -> Self {
        Self(raw)
    }

    pub const fn as_raw(self) -> libc::clockid_t {
        self.0
    }

    pub const CLOCK_MONOTONIC: Self = Self(libc::CLOCK_MONOTONIC);
    pub const CLOCK_REALTIME: Self = Self(libc::CLOCK_REALTIME);

    #[cfg(not(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
        target_os = "wasi",
    )))]
    pub const CLOCK_PROCESS_CPUTIME_ID: Self = Self(libc::CLOCK_PROCESS_CPUTIME_ID);

    #[cfg(not(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
        target_os = "redox",
        target_os = "wasi",
    )))]
    pub const CLOCK_THREAD_CPUTIME_ID: Self = Self(libc::CLOCK_THREAD_CPUTIME_ID);

    #[cfg(target_vendor = "apple")]
    pub const CLOCK_UPTIME_RAW: Self = Self(libc::CLOCK_UPTIME_RAW);
}

#[cfg(unix)]
pub use libc::{CLOCK_MONOTONIC, CLOCK_REALTIME};

#[cfg(target_os = "solaris")]
pub use libc::CLOCK_HIGHRES;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub use libc::CLOCK_MONOTONIC_RAW;

#[cfg(all(
    unix,
    not(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
    ))
))]
pub use libc::CLOCK_PROCESS_CPUTIME_ID;

#[cfg(all(
    unix,
    not(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
        target_os = "redox",
    ))
))]
pub use libc::CLOCK_THREAD_CPUTIME_ID;

#[cfg(target_os = "linux")]
pub use libc::{CLOCK_BOOTTIME, CLOCK_TAI};

#[cfg(target_vendor = "apple")]
pub use libc::{CLOCK_MONOTONIC_RAW_APPROX, CLOCK_UPTIME_RAW, CLOCK_UPTIME_RAW_APPROX};

#[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "dragonfly"))]
pub use libc::{CLOCK_PROF, CLOCK_UPTIME};

#[cfg(unix)]
fn nix_clock_id(id: ClockId) -> nix::time::ClockId {
    nix::time::ClockId::from_raw(id.as_raw())
}

#[cfg(unix)]
pub fn clock_gettime(id: ClockId) -> std::io::Result<Duration> {
    nix::time::clock_gettime(nix_clock_id(id))
        .map(Duration::from)
        .map_err(std::io::Error::from)
}

#[cfg(target_os = "wasi")]
pub fn clock_gettime(id: ClockId) -> std::io::Result<Duration> {
    let mut ts = core::mem::MaybeUninit::<libc::timespec>::uninit();

    let ret = unsafe { libc::clock_gettime(id.as_raw(), ts.as_mut_ptr()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }

    let ts = unsafe { ts.assume_init() };

    Ok(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

#[cfg(all(unix, not(target_os = "redox")))]
pub fn clock_getres(id: ClockId) -> std::io::Result<Duration> {
    nix::time::clock_getres(nix_clock_id(id))
        .map(Duration::from)
        .map_err(std::io::Error::from)
}

#[cfg(target_os = "wasi")]
pub fn clock_getres(id: ClockId) -> std::io::Result<Duration> {
    let mut ts = core::mem::MaybeUninit::<libc::timespec>::uninit();
    let ret = unsafe { libc::clock_getres(id.as_raw(), ts.as_mut_ptr()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ts = unsafe { ts.assume_init() };
    Ok(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

#[cfg(all(unix, not(target_os = "redox"), not(target_vendor = "apple")))]
pub fn clock_settime(id: ClockId, time: Duration) -> std::io::Result<()> {
    let ts = nix::sys::time::TimeSpec::from(time);
    nix::time::clock_settime(nix_clock_id(id), ts)
        .map(drop)
        .map_err(std::io::Error::from)
}

#[cfg(all(unix, not(target_os = "redox"), target_os = "macos"))]
pub fn clock_settime(id: ClockId, time: Duration) -> std::io::Result<()> {
    let ts = nix::sys::time::TimeSpec::from(time);
    let ret = unsafe { libc::clock_settime(id.as_raw(), ts.as_ref()) };
    if ret != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
pub fn nanosleep(duration: Duration) -> std::io::Result<()> {
    let ts = nix::sys::time::TimeSpec::from(duration);
    let ret = unsafe { libc::nanosleep(ts.as_ref(), core::ptr::null_mut()) };
    if ret != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "solaris")]
pub fn gethrvtime_duration() -> Duration {
    Duration::from_nanos(unsafe { libc::gethrvtime() })
}

#[cfg(windows)]
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug)]
pub struct WindowsTimeZoneInfo {
    pub bias: i32,
    pub standard_bias: i32,
    pub daylight_bias: i32,
    pub standard_name: String,
    pub daylight_name: String,
}

#[cfg(windows)]
#[cfg(not(target_arch = "wasm32"))]
fn decode_tz_name(name: &[u16]) -> String {
    widestring::decode_utf16_lossy(name.iter().copied())
        .take_while(|&c| c != '\0')
        .collect()
}

#[cfg(windows)]
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn get_tz_info() -> WindowsTimeZoneInfo {
    let mut info = unsafe { core::mem::zeroed() };
    unsafe { windows_sys::Win32::System::Time::GetTimeZoneInformation(&mut info) };
    WindowsTimeZoneInfo {
        bias: info.Bias as i32,
        standard_bias: info.StandardBias as i32,
        daylight_bias: info.DaylightBias as i32,
        standard_name: decode_tz_name(&info.StandardName),
        daylight_name: decode_tz_name(&info.DaylightName),
    }
}

#[cfg(windows)]
fn u64_from_filetime(time: windows_sys::Win32::Foundation::FILETIME) -> u64 {
    u64::from(time.dwLowDateTime) | (u64::from(time.dwHighDateTime) << 32)
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
pub struct ProcessTimes100ns {
    pub user: u64,
    pub system: u64,
}

#[cfg(windows)]
pub fn query_performance_frequency() -> Option<i64> {
    let mut freq = core::mem::MaybeUninit::uninit();
    (unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceFrequency(freq.as_mut_ptr())
    } != 0)
        .then(|| unsafe { freq.assume_init() })
}

#[cfg(windows)]
pub fn query_performance_counter() -> i64 {
    let mut counter = core::mem::MaybeUninit::uninit();
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceCounter(counter.as_mut_ptr());
        counter.assume_init()
    }
}

#[cfg(windows)]
pub fn get_system_time_adjustment() -> Option<u32> {
    let mut time_adjustment = core::mem::MaybeUninit::uninit();
    let mut time_increment = core::mem::MaybeUninit::uninit();
    let mut is_time_adjustment_disabled = core::mem::MaybeUninit::uninit();
    (unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemTimeAdjustment(
            time_adjustment.as_mut_ptr(),
            time_increment.as_mut_ptr(),
            is_time_adjustment_disabled.as_mut_ptr(),
        )
    } != 0)
        .then(|| unsafe { time_increment.assume_init() })
}

#[cfg(windows)]
pub fn tick_count64() -> u64 {
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

#[cfg(windows)]
pub fn get_thread_time_100ns() -> Option<u64> {
    let mut creation_time = core::mem::MaybeUninit::uninit();
    let mut exit_time = core::mem::MaybeUninit::uninit();
    let mut kernel_time = core::mem::MaybeUninit::uninit();
    let mut user_time = core::mem::MaybeUninit::uninit();
    (unsafe {
        windows_sys::Win32::System::Threading::GetThreadTimes(
            windows_sys::Win32::System::Threading::GetCurrentThread(),
            creation_time.as_mut_ptr(),
            exit_time.as_mut_ptr(),
            kernel_time.as_mut_ptr(),
            user_time.as_mut_ptr(),
        )
    } != 0)
        .then(|| unsafe {
            u64_from_filetime(kernel_time.assume_init())
                + u64_from_filetime(user_time.assume_init())
        })
}

#[cfg(windows)]
pub fn get_process_time_100ns() -> Option<u64> {
    get_process_times_100ns().map(|times| times.user + times.system)
}

#[cfg(windows)]
pub fn get_process_times_100ns() -> Option<ProcessTimes100ns> {
    let mut creation_time = core::mem::MaybeUninit::uninit();
    let mut exit_time = core::mem::MaybeUninit::uninit();
    let mut kernel_time = core::mem::MaybeUninit::uninit();
    let mut user_time = core::mem::MaybeUninit::uninit();
    (unsafe {
        windows_sys::Win32::System::Threading::GetProcessTimes(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            creation_time.as_mut_ptr(),
            exit_time.as_mut_ptr(),
            kernel_time.as_mut_ptr(),
            user_time.as_mut_ptr(),
        )
    } != 0)
        .then(|| unsafe {
            ProcessTimes100ns {
                user: u64_from_filetime(user_time.assume_init()),
                system: u64_from_filetime(kernel_time.assume_init()),
            }
        })
}

#[cfg(any(unix, windows, target_os = "wasi"))]
pub fn asctime_from_tm(tm: &libc::tm) -> String {
    const WDAY_NAME: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MON_NAME: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {}{:>3} {:02}:{:02}:{:02} {}",
        WDAY_NAME[tm.tm_wday as usize],
        MON_NAME[tm.tm_mon as usize],
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        // Match CPython's signed C int calendar-year conversion.
        tm.tm_year.wrapping_add(1900)
    )
}

#[cfg(any(unix, windows, target_os = "wasi"))]
#[derive(Clone, Debug)]
pub struct CheckedTm {
    pub tm: libc::tm,
    #[cfg(any(unix, target_os = "wasi"))]
    zone: Option<CString>,
}

#[cfg(any(unix, windows, target_os = "wasi"))]
impl CheckedTm {
    #[cfg(windows)]
    pub fn year(&self) -> i32 {
        self.tm.tm_year + 1900
    }

    #[cfg(target_os = "wasi")]
    pub fn from_local_timestamp(when: TimeT) -> std::io::Result<Self> {
        let mut tm = wasi_localtime_from_timestamp(when)?;
        let zone = if tm.__tm_zone.is_null() {
            None
        } else {
            // SAFETY: localtime_r returns a libc timezone string, which
            // is also used by wasi_timezone_info. Keep our own copy.
            Some(unsafe { core::ffi::CStr::from_ptr(tm.__tm_zone) }.to_owned())
        };
        tm.__tm_zone = core::ptr::null();
        Ok(Self { tm, zone })
    }

    fn as_format_tm(&self) -> libc::tm {
        let mut tm = self.tm;
        tm.tm_isdst = tm.tm_isdst.clamp(-1, 1);
        // Attach the string only to this temporary copy. Neither the
        // stored calendar nor its clone contains a pointer to its owner.
        #[cfg(unix)]
        {
            tm.tm_zone = self
                .zone
                .as_deref()
                .map_or(core::ptr::null_mut(), |zone| zone.as_ptr().cast_mut());
        }
        #[cfg(target_os = "wasi")]
        {
            // wasi-libc expects a string even when the timezone is absent.
            tm.__tm_zone = self.zone.as_deref().unwrap_or(c"").as_ptr();
        }
        tm
    }
}

#[cfg(any(unix, windows, target_os = "wasi"))]
#[derive(Clone, Debug)]
pub struct CheckedTmParts {
    pub year: i64,
    pub tm_mon: i32,
    pub tm_mday: i32,
    pub tm_hour: i32,
    pub tm_min: i32,
    pub tm_sec: i32,
    pub tm_wday: i32,
    pub tm_yday: i32,
    pub tm_isdst: i32,
    #[cfg(any(unix, target_os = "wasi"))]
    pub zone: Option<String>,
    #[cfg(any(unix, target_os = "wasi"))]
    pub gmtoff: Option<i64>,
}

#[cfg(any(unix, windows, target_os = "wasi"))]
#[derive(Clone, Copy, Debug)]
pub struct MktimeTmParts {
    pub year: i32,
    pub tm_sec: i32,
    pub tm_min: i32,
    pub tm_hour: i32,
    pub tm_mday: i32,
    pub tm_mon: i32,
    pub tm_yday: i32,
    pub tm_isdst: i32,
}

#[cfg(any(unix, windows, target_os = "wasi"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckedTmError {
    YearOutOfRange,
    MonthOutOfRange,
    DayOfMonthOutOfRange,
    HourOutOfRange,
    MinuteOutOfRange,
    SecondsOutOfRange,
    DayOfWeekOutOfRange,
    DayOfYearOutOfRange,
    EmbeddedNul,
}

#[cfg(any(unix, windows, target_os = "wasi"))]
pub fn tm_from_parts(parts: CheckedTmParts) -> Result<CheckedTm, CheckedTmError> {
    if parts.year < i64::from(i32::MIN) + 1900 || parts.year > i64::from(i32::MAX) {
        return Err(CheckedTmError::YearOutOfRange);
    }

    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    tm.tm_year = parts.year as i32 - 1900;
    tm.tm_mon = parts.tm_mon;
    tm.tm_mday = parts.tm_mday;
    tm.tm_hour = parts.tm_hour;
    tm.tm_min = parts.tm_min;
    tm.tm_sec = parts.tm_sec;
    tm.tm_wday = parts.tm_wday;
    tm.tm_yday = parts.tm_yday;
    tm.tm_isdst = parts.tm_isdst;

    #[cfg(any(unix, target_os = "wasi"))]
    {
        // tm_zone is a C string: CPython accepts an embedded NUL in the
        // Python string and the calendar functions see only its prefix.
        let zone = parts.zone.map(|zone| {
            let bytes = zone.as_bytes();
            let end = bytes
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(bytes.len());
            CString::new(&bytes[..end]).expect("timezone prefix has no NUL")
        });
        if let Some(gmtoff) = parts.gmtoff {
            #[cfg(unix)]
            {
                tm.tm_gmtoff = gmtoff as _;
            }
            #[cfg(target_os = "wasi")]
            {
                tm.__tm_gmtoff = gmtoff as _;
            }
        }
        Ok(CheckedTm { tm, zone })
    }
    #[cfg(windows)]
    {
        Ok(CheckedTm { tm })
    }
}

#[cfg(any(unix, windows, target_os = "wasi"))]
pub fn check_tm(tm: &mut libc::tm) -> Result<(), CheckedTmError> {
    if tm.tm_mon == -1 {
        tm.tm_mon = 0;
    } else if !(0..=11).contains(&tm.tm_mon) {
        return Err(CheckedTmError::MonthOutOfRange);
    }
    if tm.tm_mday == 0 {
        tm.tm_mday = 1;
    } else if !(0..=31).contains(&tm.tm_mday) {
        return Err(CheckedTmError::DayOfMonthOutOfRange);
    }
    if !(0..=23).contains(&tm.tm_hour) {
        return Err(CheckedTmError::HourOutOfRange);
    }
    if !(0..=59).contains(&tm.tm_min) {
        return Err(CheckedTmError::MinuteOutOfRange);
    }
    if !(0..=61).contains(&tm.tm_sec) {
        return Err(CheckedTmError::SecondsOutOfRange);
    }
    if tm.tm_wday < 0 {
        return Err(CheckedTmError::DayOfWeekOutOfRange);
    }
    if tm.tm_yday == -1 {
        tm.tm_yday = 0;
    } else if !(0..=365).contains(&tm.tm_yday) {
        return Err(CheckedTmError::DayOfYearOutOfRange);
    }

    Ok(())
}

#[cfg(any(unix, windows, target_os = "wasi"))]
pub fn checked_tm_from_parts(parts: CheckedTmParts) -> Result<CheckedTm, CheckedTmError> {
    let mut checked = tm_from_parts(parts)?;
    check_tm(&mut checked.tm)?;
    Ok(checked)
}

#[cfg(any(unix, windows))]
pub fn mktime_tm_from_parts(parts: MktimeTmParts) -> Result<libc::tm, CheckedTmError> {
    tm_from_parts(CheckedTmParts {
        year: parts.year.into(),
        tm_mon: parts.tm_mon.wrapping_sub(1),
        tm_mday: parts.tm_mday,
        tm_hour: parts.tm_hour,
        tm_min: parts.tm_min,
        tm_sec: parts.tm_sec,
        tm_wday: -1,
        tm_yday: parts.tm_yday.wrapping_sub(1),
        tm_isdst: parts.tm_isdst,
        #[cfg(unix)]
        zone: None,
        #[cfg(unix)]
        gmtoff: None,
    })
    .map(|checked| checked.tm)
}

#[cfg(any(
    target_os = "wasi",
    all(unix, not(any(target_os = "linux", target_os = "macos")))
))]
type StrftimeChar = u8;

#[cfg(any(target_os = "linux", target_os = "macos"))]
type StrftimeChar = libc::wchar_t;

#[cfg(windows)]
type StrftimeChar = u16;

/// Scratch output retained across the chunks of one strftime call.
#[cfg(any(unix, windows, target_os = "wasi"))]
#[derive(Default)]
pub struct StrftimeBuffer {
    out: Vec<StrftimeChar>,
}

#[cfg(any(unix, windows, target_os = "wasi"))]
impl StrftimeBuffer {
    pub fn format_ascii(&mut self, fmt: &str, tm: &CheckedTm) -> Result<String, CheckedTmError> {
        self.format_ascii_raw(fmt, &tm.as_format_tm())
    }

    fn format_chunk(
        &mut self,
        fmt_len: usize,
        mut format: impl FnMut(&mut [StrftimeChar]) -> usize,
    ) -> &[StrftimeChar] {
        if self.out.is_empty() {
            self.out.resize(1024, 0);
        }
        let max_scale = 256usize.saturating_mul(fmt_len);
        loop {
            let written = format(&mut self.out);
            if written != 0 || self.out.len() >= max_scale {
                return &self.out[..written];
            }
            self.out.resize(self.out.len().saturating_mul(2), 0);
        }
    }

    #[cfg(any(
        target_os = "wasi",
        all(unix, not(any(target_os = "linux", target_os = "macos")))
    ))]
    fn format_ascii_raw(&mut self, fmt: &str, tm: &libc::tm) -> Result<String, CheckedTmError> {
        let fmt_c = CString::new(fmt).map_err(|_| CheckedTmError::EmbeddedNul)?;
        let out = self.format_chunk(fmt.len(), |out| unsafe {
            libc::strftime(out.as_mut_ptr().cast(), out.len(), fmt_c.as_ptr(), tm)
        });
        Ok(String::from_utf8_lossy(out).into_owned())
    }

    // These Unix platforms provide wcsftime, which returns locale text as
    // Unicode. Keep the narrow fallback on other targets, including OpenBSD
    // (%V is broken in its wcsftime implementation; CPython also uses strftime).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn format_ascii_raw(&mut self, fmt: &str, tm: &libc::tm) -> Result<String, CheckedTmError> {
        if fmt.contains('\0') {
            return Err(CheckedTmError::EmbeddedNul);
        }
        let fmt_wide: Vec<libc::wchar_t> = fmt
            .chars()
            .map(|ch| ch as libc::wchar_t)
            .chain([0])
            .collect();
        let out = self.format_chunk(fmt.len(), |out| unsafe {
            wcsftime(out.as_mut_ptr(), out.len(), fmt_wide.as_ptr(), tm)
        });
        Ok(out
            .iter()
            .map(|ch| char::from_u32(*ch as u32).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect())
    }

    #[cfg(windows)]
    fn format_ascii_raw(&mut self, fmt: &str, tm: &libc::tm) -> Result<String, CheckedTmError> {
        let fmt_wide = widestring::WideCString::from_str(fmt)
            .map_err(|_| CheckedTmError::EmbeddedNul)?
            .into_vec_with_nul();
        let out = self.format_chunk(fmt.len(), |out| unsafe {
            crate::suppress_iph!(wcsftime(out.as_mut_ptr(), out.len(), fmt_wide.as_ptr(), tm))
        });
        Ok(String::from_utf16_lossy(out))
    }
}

#[cfg(any(unix, windows, target_os = "wasi"))]
pub fn strftime_ascii(fmt: &str, tm: &CheckedTm) -> Result<String, CheckedTmError> {
    StrftimeBuffer::default().format_ascii(fmt, tm)
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
unsafe extern "C" {
    fn wcsftime(
        s: *mut libc::wchar_t,
        max: libc::size_t,
        format: *const libc::wchar_t,
        tm: *const libc::tm,
    ) -> libc::size_t;
}

#[cfg(test)]
#[cfg(any(unix, target_os = "wasi"))]
mod tests {
    use super::*;

    #[test]
    fn strftime_preserves_owned_zone() {
        let copy = {
            let calendar = checked_tm_from_parts(CheckedTmParts {
                year: 2026,
                tm_mon: 11,
                tm_mday: 25,
                tm_hour: 9,
                tm_min: 30,
                tm_sec: 0,
                tm_wday: 5,
                tm_yday: 358,
                tm_isdst: 0,
                zone: Some("TST".to_owned()),
                gmtoff: Some(3600),
            })
            .unwrap();
            let copy = calendar.clone();
            assert_ne!(
                calendar.zone.as_deref().unwrap().as_ptr(),
                copy.zone.as_deref().unwrap().as_ptr(),
            );
            copy
        };
        let zone = copy.zone.as_deref().unwrap();
        assert_eq!(zone, c"TST");
        let raw = copy.as_format_tm();
        // Check the supplied fields independently of libc's rendering rules.
        #[cfg(unix)]
        {
            assert!(core::ptr::eq(raw.tm_zone, zone.as_ptr()));
            assert_eq!(raw.tm_gmtoff, 3600);
        }
        #[cfg(target_os = "wasi")]
        {
            assert_eq!(raw.__tm_zone, zone.as_ptr());
            assert_eq!(raw.__tm_gmtoff, 3600);
        }
        #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "wasi"))]
        assert_eq!(
            strftime_ascii("%Y %H %Z %z", &copy).unwrap(),
            "2026 09 TST +0100"
        );
    }
}
