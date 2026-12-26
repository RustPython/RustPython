//cspell:ignore cfmt
//! The python `time` module.

// See also:
// https://docs.python.org/3/library/time.html

pub use decl::time;
pub mod pytime;

pub(crate) use decl::module_def;
pub(crate) use decl::perf_counter_ns as profiler_time;

#[pymodule(name = "time", with(#[cfg(any(unix, windows))] platform))]
mod decl {
    #![allow(unreachable_pub)]

    #[cfg(any(unix, windows, target_os = "wasi"))]
    use crate::convert::{ToPyException, ToPyObject};
    use crate::{
        AsObject, Py, PyObjectRef, PyResult, TryFromObject, VirtualMachine,
        builtins::{PyStr, PyStrRef, PyTuple, PyTypeRef},
        class::{PyClassDef, StaticType},
        common::wtf8::Wtf8Buf,
        function::{FuncArgs, OptionalArg, OptionalOption},
        types::{PyStructSequence, PyStructSequenceData, struct_sequence_new},
    };
    #[cfg(target_os = "wasi")]
    use crate::{
        PyRef,
        builtins::{PyNamespace, PyUtf8StrRef},
        convert::IntoPyException,
    };
    use core::time::Duration;
    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    use jiff::{Timestamp, ZonedDateTime, civil::DateTime, tz::TimeZone};
    #[cfg(target_os = "wasi")]
    use rustpython_host_env::time::ClockId;
    #[cfg(any(unix, windows, target_os = "wasi"))]
    use rustpython_host_env::time::asctime_from_tm;
    use rustpython_host_env::time::{self as host_time};

    #[allow(dead_code)]
    pub(super) const SEC_TO_MS: i64 = host_time::SEC_TO_MS;
    #[allow(dead_code)]
    pub(super) const MS_TO_US: i64 = host_time::MS_TO_US;
    #[allow(dead_code)]
    pub(super) const SEC_TO_US: i64 = host_time::SEC_TO_US;
    #[allow(dead_code)]
    pub(super) const US_TO_NS: i64 = host_time::US_TO_NS;
    #[allow(dead_code)]
    pub(super) const MS_TO_NS: i64 = host_time::MS_TO_NS;
    #[allow(dead_code)]
    pub(super) const SEC_TO_NS: i64 = host_time::SEC_TO_NS;
    #[allow(dead_code)]
    pub(super) const NS_TO_MS: i64 = host_time::NS_TO_MS;
    #[allow(dead_code)]
    pub(super) const NS_TO_US: i64 = host_time::NS_TO_US;

    #[cfg(not(all(
        target_arch = "wasm32",
        feature = "wasmbind",
        not(any(target_os = "emscripten", target_os = "wasi"))
    )))]
    fn duration_since_system_now(vm: &VirtualMachine) -> PyResult<Duration> {
        host_time::duration_since_system_now()
            .map_err(|e| vm.new_value_error(format!("Time error: {e:?}")))
    }

    #[pyattr]
    pub const _STRUCT_TM_ITEMS: usize = 11;

    #[cfg(target_os = "wasi")]
    fn get_clock_time(id: ClockId, vm: &VirtualMachine) -> PyResult<Duration> {
        host_time::clock_gettime(id).map_err(|err| vm.new_os_error(err.to_string()))
    }

    #[cfg(target_os = "wasi")]
    fn get_monotonic_time(vm: &VirtualMachine) -> PyResult<Duration> {
        get_clock_time(ClockId::CLOCK_MONOTONIC, vm)
    }

    #[cfg(target_os = "wasi")]
    fn get_perf_time(vm: &VirtualMachine) -> PyResult<Duration> {
        get_clock_time(ClockId::CLOCK_MONOTONIC, vm)
    }

    #[cfg(target_os = "wasi")]
    fn clock_getres(id: ClockId, vm: &VirtualMachine) -> PyResult<f64> {
        host_time::clock_getres(id)
            .map(|d| d.as_secs_f64())
            .map_err(|err| vm.new_os_error(err.to_string()))
    }

    #[cfg(target_os = "wasi")]
    #[pyfunction]
    fn get_clock_info(name: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<PyRef<PyNamespace>> {
        let (adj, imp, mono, res) = match name.as_str() {
            "monotonic" | "perf_counter" => (
                false,
                "time.clock_gettime(CLOCK_MONOTONIC)",
                true,
                clock_getres(ClockId::CLOCK_MONOTONIC, vm)?,
            ),
            "time" => (
                true,
                "time.clock_gettime(CLOCK_REALTIME)",
                false,
                clock_getres(ClockId::CLOCK_REALTIME, vm)?,
            ),
            "process_time" => {
                get_process_time(vm)?;
                (false, "clock()", true, host_time::PROCESS_CLOCK_RESOLUTION)
            }
            _ => return Err(vm.new_value_error("unknown clock")),
        };

        Ok(py_namespace!(vm, {
            "implementation" => vm.new_pyobj(imp),
            "monotonic" => vm.ctx.new_bool(mono),
            "adjustable" => vm.ctx.new_bool(adj),
            "resolution" => vm.ctx.new_float(res),
        }))
    }

    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    fn get_monotonic_time(vm: &VirtualMachine) -> PyResult<Duration> {
        cfg_select! {
            all(
                target_arch = "wasm32",
                feature = "wasmbind",
                not(any(target_os = "emscripten", target_os = "wasi")),
            ) => {
                use wasm_bindgen::prelude::*;

                #[wasm_bindgen]
                extern "C" {
                    #[wasm_bindgen(catch, js_namespace = performance, js_name = now)]
                    fn performance_now() -> Result<f64, JsValue>;
                }

                let milliseconds = performance_now()
                    .map_err(|_| vm.new_runtime_error("performance.now() failed"))?;
                Duration::try_from_secs_f64(milliseconds / 1000.0)
                    .map_err(|_| vm.new_runtime_error("invalid performance.now() timestamp"))
            }
            _ => duration_since_system_now(vm),
        }
    }

    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    fn get_perf_time(vm: &VirtualMachine) -> PyResult<Duration> {
        get_monotonic_time(vm)
    }

    #[pyfunction(signature_from_flags)]
    fn sleep(object: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        vm.audit("time.sleep", || (object.clone(),))?;

        // _PyTime_ROUND_TIMEOUT rounds away from zero.
        let nanoseconds =
            super::pytime::from_seconds_object(&object, super::pytime::Round::Up, vm)?;
        if nanoseconds < 0 {
            return Err(vm.new_value_error("sleep length must be non-negative"));
        }
        let dur = Duration::from_nanos(nanoseconds as u64);

        #[cfg(unix)]
        {
            // Loop on nanosleep, recomputing the
            // remaining timeout after each EINTR so that signals don't
            // shorten the requested sleep duration.
            use std::time::Instant;
            let deadline = Instant::now() + dur;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let sleep_result = vm.allow_threads(|| host_time::nanosleep(remaining));
                match sleep_result {
                    Ok(()) => break,
                    Err(err) if err.raw_os_error() == Some(libc::EINTR) => {}
                    Err(err) => {
                        let errno = err.raw_os_error().unwrap_or(0);
                        return Err(vm.new_os_error(format!(
                            "nanosleep: {}",
                            host_time::nix_errno_display(errno)
                        )));
                    }
                }
                // EINTR: run signal handlers, then retry with remaining time
                vm.check_signals()?;
            }
        }

        #[cfg(not(unix))]
        {
            vm.allow_threads(|| std::thread::sleep(dur));
        }

        Ok(())
    }

    #[cfg(not(all(
        target_arch = "wasm32",
        feature = "wasmbind",
        not(any(target_os = "emscripten", target_os = "wasi"))
    )))]
    #[pyfunction(signature_from_flags)]
    fn time_ns(vm: &VirtualMachine) -> PyResult<u64> {
        Ok(duration_since_system_now(vm)?.as_nanos() as u64)
    }

    #[cfg(all(
        target_arch = "wasm32",
        feature = "wasmbind",
        not(any(target_os = "emscripten", target_os = "wasi"))
    ))]
    #[pyfunction(signature_from_flags)]
    fn time_ns() -> i128 {
        // Date.now() supplies whole milliseconds. Scale the integer to
        // nanoseconds without losing bits to float rounding.
        i128::from(browser_wall_time_millis() as i64) * 1_000_000
    }

    #[pyfunction(signature_from_flags)]
    pub fn time(vm: &VirtualMachine) -> PyResult<f64> {
        _time(vm)
    }

    #[cfg(not(all(
        target_arch = "wasm32",
        not(any(target_os = "emscripten", target_os = "wasi")),
    )))]
    fn _time(vm: &VirtualMachine) -> PyResult<f64> {
        Ok(duration_since_system_now(vm)?.as_secs_f64())
    }

    #[cfg(all(
        target_arch = "wasm32",
        feature = "wasmbind",
        not(any(target_os = "emscripten", target_os = "wasi"))
    ))]
    fn browser_wall_time_millis() -> f64 {
        use wasm_bindgen::prelude::*;
        #[wasm_bindgen]
        extern "C" {
            type Date;
            #[wasm_bindgen(static_method_of = Date)]
            fn now() -> f64;
        }
        Date::now()
    }

    #[cfg(all(
        target_arch = "wasm32",
        feature = "wasmbind",
        not(any(target_os = "emscripten", target_os = "wasi"))
    ))]
    fn _time(_vm: &VirtualMachine) -> PyResult<f64> {
        Ok(browser_wall_time_millis() / 1000.0)
    }

    #[cfg(all(
        target_arch = "wasm32",
        not(feature = "wasmbind"),
        not(any(target_os = "emscripten", target_os = "wasi"))
    ))]
    fn _time(vm: &VirtualMachine) -> PyResult<f64> {
        Err(vm.new_not_implemented_error("time.time"))
    }

    #[pyfunction(signature_from_flags)]
    fn monotonic(vm: &VirtualMachine) -> PyResult<f64> {
        Ok(get_monotonic_time(vm)?.as_secs_f64())
    }

    #[pyfunction(signature_from_flags)]
    fn monotonic_ns(vm: &VirtualMachine) -> PyResult<u128> {
        Ok(get_monotonic_time(vm)?.as_nanos())
    }

    #[pyfunction(signature_from_flags)]
    fn perf_counter(vm: &VirtualMachine) -> PyResult<f64> {
        Ok(get_perf_time(vm)?.as_secs_f64())
    }

    #[pyfunction(signature_from_flags)]
    pub(crate) fn perf_counter_ns(vm: &VirtualMachine) -> PyResult<u128> {
        Ok(get_perf_time(vm)?.as_nanos())
    }

    #[cfg(windows)]
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn get_tz_info() -> host_time::WindowsTimeZoneInfo {
        host_time::get_tz_info()
    }

    #[cfg(unix)]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyfunction]
    fn tzset(vm: &VirtualMachine) -> PyResult<()> {
        use crate::builtins::tuple::IntoPyTuple;
        // Import first so a failing importer leaves the libc timezone state untouched.
        let module = crate::import::import_module(vm, vm.ctx.intern_str("time"))?;
        // Like `PyModule_AddObjectRef`, write straight to the module dict so a
        // module subclass cannot intercept the update through `__setattr__`.
        let module = module
            .downcast::<crate::builtins::PyModule>()
            .map_err(|_| {
                vm.new_type_error("PyModule_AddObjectRef() first argument must be a module")
            })?;
        crate::host_env::time::tz::tzset();
        let info = crate::host_env::time::tz::tz_info();
        let dict = module.dict();
        dict.set_item("timezone", vm.ctx.new_int(info.timezone).into(), vm)?;
        dict.set_item("altzone", vm.ctx.new_int(info.altzone).into(), vm)?;
        dict.set_item("daylight", vm.ctx.new_int(info.daylight).into(), vm)?;
        // Same snapshot as the offsets: replacing the values above can run `__del__`.
        dict.set_item("tzname", info.tzname.into_pytuple(vm).into(), vm)?;
        Ok(())
    }

    #[cfg(not(target_env = "msvc"))]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyattr]
    fn altzone(_vm: &VirtualMachine) -> core::ffi::c_long {
        crate::host_env::time::tz::tz_info().altzone
    }

    #[cfg(target_env = "msvc")]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyattr]
    fn altzone(_vm: &VirtualMachine) -> i32 {
        let info = get_tz_info();
        // https://users.rust-lang.org/t/accessing-tzname-and-similar-constants-in-windows/125771/3
        (info.bias + info.standard_bias) * 60 - 3600
    }

    #[cfg(not(target_env = "msvc"))]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyattr]
    fn timezone(_vm: &VirtualMachine) -> core::ffi::c_long {
        crate::host_env::time::tz::tz_info().timezone
    }

    #[cfg(target_env = "msvc")]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyattr]
    fn timezone(_vm: &VirtualMachine) -> i32 {
        let info = get_tz_info();
        // https://users.rust-lang.org/t/accessing-tzname-and-similar-constants-in-windows/125771/3
        (info.bias + info.standard_bias) * 60
    }

    #[cfg(not(target_env = "msvc"))]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyattr]
    fn daylight(_vm: &VirtualMachine) -> core::ffi::c_int {
        crate::host_env::time::tz::tz_info().daylight
    }

    #[cfg(target_env = "msvc")]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyattr]
    fn daylight(_vm: &VirtualMachine) -> i32 {
        let info = get_tz_info();
        // https://users.rust-lang.org/t/accessing-tzname-and-similar-constants-in-windows/125771/3
        (info.standard_bias != info.daylight_bias) as i32
    }

    #[cfg(not(target_env = "msvc"))]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyattr]
    fn tzname(vm: &VirtualMachine) -> crate::builtins::PyTupleRef {
        use crate::builtins::tuple::IntoPyTuple;
        crate::host_env::time::tz::tz_info().tzname.into_pytuple(vm)
    }

    #[cfg(target_env = "msvc")]
    #[cfg(not(target_arch = "wasm32"))]
    #[pyattr]
    fn tzname(vm: &VirtualMachine) -> crate::builtins::PyTupleRef {
        use crate::builtins::tuple::IntoPyTuple;
        let info = get_tz_info();
        let tz_name = (&*info.standard_name, &*info.daylight_name);
        tz_name.into_pytuple(vm)
    }

    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    fn pyobj_to_timestamp(value: PyObjectRef, vm: &VirtualMachine) -> PyResult<Timestamp> {
        let secs = super::pytime::object_to_time_t(&value, super::pytime::Round::Floor, vm)?;
        Timestamp::from_second(secs)
            .map_err(|_| vm.new_overflow_error("timestamp out of range for platform time_t"))
    }

    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    fn naive_or_local(secs: Option<PyObjectRef>, vm: &VirtualMachine) -> PyResult<ZonedDateTime> {
        Ok(match secs {
            Some(secs) => pyobj_to_timestamp(secs, vm)?.to_zoned_datetime(TimeZone::system()),
            None => ZonedDateTime::now(),
        })
    }

    #[cfg(any(unix, windows, target_os = "wasi"))]
    fn checked_tm_from_struct_time(
        t: &StructTimeData,
        vm: &VirtualMachine,
    ) -> PyResult<host_time::CheckedTm> {
        let mut tm = tm_from_struct_time(t, vm)?;
        host_time::check_tm(&mut tm.tm).map_err(|err| err.to_pyexception(vm))?;
        Ok(tm)
    }

    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    impl OptionalArg<StructTimeData> {
        fn naive_or_local(self, vm: &VirtualMachine) -> PyResult<DateTime> {
            Ok(match self {
                Self::Present(t) => t.to_date_time(vm)?,
                Self::Missing => ZonedDateTime::now().datetime(),
            })
        }
    }

    #[cfg(any(unix, target_os = "wasi"))]
    pub(super) fn struct_time_from_native_tm(vm: &VirtualMachine, tm: libc::tm) -> StructTimeData {
        #[cfg(unix)]
        let (zone, offset): (*const core::ffi::c_char, _) = (tm.tm_zone, tm.tm_gmtoff);
        #[cfg(target_os = "wasi")]
        let (zone, offset) = (tm.__tm_zone, tm.__tm_gmtoff);
        let zone = unsafe {
            if zone.is_null() {
                String::new()
            } else {
                core::ffi::CStr::from_ptr(zone)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        StructTimeData {
            tm_year: vm.ctx.new_int(tm.tm_year.wrapping_add(1900)).into(),
            tm_mon: vm.ctx.new_int(tm.tm_mon + 1).into(),
            tm_mday: vm.ctx.new_int(tm.tm_mday).into(),
            tm_hour: vm.ctx.new_int(tm.tm_hour).into(),
            tm_min: vm.ctx.new_int(tm.tm_min).into(),
            tm_sec: vm.ctx.new_int(tm.tm_sec).into(),
            tm_wday: vm.ctx.new_int((tm.tm_wday + 6) % 7).into(),
            tm_yday: vm.ctx.new_int(tm.tm_yday + 1).into(),
            tm_isdst: vm.ctx.new_int(tm.tm_isdst).into(),
            tm_zone: vm.ctx.new_str(zone).into(),
            tm_gmtoff: vm.ctx.new_int(offset).into(),
        }
    }

    // https://docs.python.org/3/library/time.html?highlight=gmtime#time.gmtime
    #[pyfunction]
    fn gmtime(secs: OptionalOption<PyObjectRef>, vm: &VirtualMachine) -> PyResult<StructTimeData> {
        // `[seconds]` has no text signature; None is the same as missing.
        let secs = secs.flatten();
        cfg_select! {
            any(unix, windows) => {
                let ts = match secs {
                    Some(value) => pyobj_to_time_t(value, vm)?,
                    None => current_time_t(),
                };
                gmtime_from_timestamp(ts, vm)
            }
            target_os = "wasi" => {
                use crate::convert::IntoPyException;

                let ts = match secs {
                    Some(value) => pyobj_to_time_t(value, vm)?,
                    None => host_time::current_time_t(),
                };
                let tm = host_time::wasi_gmtime_from_timestamp(ts)
                    .map_err(|error| error.into_pyexception(vm))?;
                Ok(struct_time_from_native_tm(vm, tm))
            }
            _ => {
                let instant = match secs {
                    Some(secs) => pyobj_to_timestamp(secs, vm)?.to_zoned_datetime(TimeZone::UTC),
                    None => ZonedDateTime::now().with_time_zone(TimeZone::UTC),
                };
                Ok(StructTimeData::new_utc(vm, instant))
            }
        }
    }

    #[pyfunction]
    fn localtime(
        secs: OptionalOption<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<StructTimeData> {
        // `[seconds]` has no text signature; None is the same as missing.
        let secs = secs.flatten();
        cfg_select! {
            any(unix, windows) => {
                let ts = match secs {
                    Some(value) => pyobj_to_time_t(value, vm)?,
                    None => current_time_t(),
                };
                localtime_from_timestamp(ts, vm)
            }
            target_os = "wasi" => {
                let ts = match secs {
                    Some(value) => pyobj_to_time_t(value, vm)?,
                    None => host_time::current_time_t(),
                };
                let tm = host_time::wasi_localtime_from_timestamp(ts)
                    .map_err(|error| error.into_pyexception(vm))?;
                Ok(struct_time_from_native_tm(vm, tm))
            }
            _ => {
                let instant = naive_or_local(secs, vm)?;
                StructTimeData::new_local(vm, instant.into(), 0)
            }
        }
    }

    #[pyfunction(signature_from_flags)]
    fn mktime(object: StructTimeData, vm: &VirtualMachine) -> PyResult<f64> {
        #[cfg(any(unix, windows, target_os = "wasi"))]
        {
            let mut checked = tm_from_struct_time(&object, vm)?;
            let tm = &mut checked.tm;
            tm.tm_wday = -1;
            let timestamp = host_time::mktime(tm);
            // -1 is also a valid timestamp; only failure leaves the weekday unchanged.
            if timestamp == -1 && tm.tm_wday == -1 {
                return Err(vm.new_overflow_error("mktime argument out of range"));
            }
            Ok(timestamp as f64)
        }

        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        {
            let datetime = object.to_date_time(vm)?;
            // mktime interprets struct_time as local time
            let local_dt = datetime
                .to_zoned_datetime(TimeZone::system())
                .map_err(|_| vm.new_overflow_error("mktime argument out of range"))?;
            let seconds_since_epoch = local_dt.timestamp().as_second() as f64;
            Ok(seconds_since_epoch)
        }
    }

    #[cfg(not(any(unix, windows, target_os = "wasi")))]
    const CFMT: &str = "%a %b %e %H:%M:%S %Y";

    #[pyfunction]
    fn asctime(t: OptionalArg<StructTimeData>, vm: &VirtualMachine) -> PyResult {
        #[cfg(any(unix, windows, target_os = "wasi"))]
        {
            let tm = match t {
                OptionalArg::Present(value) => checked_tm_from_struct_time(&value, vm)?.tm,
                OptionalArg::Missing => {
                    #[cfg(any(unix, windows))]
                    {
                        let now = current_time_t();
                        let local = localtime_from_timestamp(now, vm)?;
                        checked_tm_from_struct_time(&local, vm)?.tm
                    }
                    #[cfg(target_os = "wasi")]
                    {
                        // Like CPython, format the native local tm directly
                        // when no tuple was provided.
                        host_time::wasi_localtime_from_timestamp(host_time::current_time_t())
                            .map_err(|error| error.into_pyexception(vm))?
                    }
                }
            };
            Ok(vm.ctx.new_str(asctime_from_tm(&tm)).into())
        }

        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        {
            let instant = t.naive_or_local(vm)?;
            let formatted_time = instant.strftime(CFMT).to_string();
            Ok(vm.ctx.new_str(formatted_time).into())
        }
    }

    #[pyfunction]
    fn ctime(secs: OptionalOption<PyObjectRef>, vm: &VirtualMachine) -> PyResult<String> {
        // `[seconds]` has no text signature; None is the same as missing.
        let secs = secs.flatten();
        #[cfg(any(unix, windows))]
        {
            let ts = match secs {
                Some(value) => pyobj_to_time_t(value, vm)?,
                None => current_time_t(),
            };
            let local = localtime_from_timestamp(ts, vm)?;
            let tm = checked_tm_from_struct_time(&local, vm)?.tm;
            Ok(asctime_from_tm(&tm))
        }

        #[cfg(target_os = "wasi")]
        {
            let ts = match secs {
                Some(value) => pyobj_to_time_t(value, vm)?,
                None => host_time::current_time_t(),
            };
            let tm = host_time::wasi_localtime_from_timestamp(ts)
                .map_err(|error| error.into_pyexception(vm))?;
            Ok(asctime_from_tm(&tm))
        }

        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        {
            let instant = naive_or_local(secs, vm)?;
            Ok(instant.strftime(CFMT).to_string())
        }
    }

    #[cfg(any(unix, windows, target_os = "wasi"))]
    fn strftime_crt(
        format: &Py<PyStr>,
        checked_tm: host_time::CheckedTm,
        vm: &VirtualMachine,
    ) -> PyResult {
        // MSVC strftime requires year in [1; 9999]
        #[cfg(windows)]
        {
            let year = checked_tm.year();
            if !(1..=9999).contains(&year) {
                return Err(vm.new_value_error("strftime() requires year in [1; 9999]"));
            }
        }

        let mut out = Wtf8Buf::new();
        let mut ascii = String::new();
        let mut buffer = host_time::StrftimeBuffer::default();
        let mut literal = false;

        for codepoint in format.as_wtf8().code_points() {
            // After NUL or non-ASCII text, CPython copies everything up to
            // the next directive, including any ordinary ASCII literals.
            if literal && codepoint.to_u32() != u32::from('%') {
                out.push(codepoint);
                continue;
            }
            if let Some(ch) = codepoint.to_char()
                && ch.is_ascii()
                && ch != '\0'
            {
                literal = false;
                ascii.push(ch);
                continue;
            }

            if !ascii.is_empty() {
                let part = buffer
                    .format_ascii(&ascii, &checked_tm)
                    .map_err(|e| e.to_pyexception(vm))?;
                out.extend(part.chars());
                ascii.clear();
            }
            literal = true;
            out.push(codepoint);
        }
        if !ascii.is_empty() {
            let part = buffer
                .format_ascii(&ascii, &checked_tm)
                .map_err(|e| e.to_pyexception(vm))?;
            out.extend(part.chars());
        }
        Ok(out.to_pyobject(vm))
    }

    #[pyfunction]
    #[cfg_attr(
        not(any(unix, windows, target_os = "wasi")),
        expect(clippy::unnecessary_wraps,)
    )]
    fn strftime(format: PyStrRef, t: OptionalArg<StructTimeData>, vm: &VirtualMachine) -> PyResult {
        #[cfg(any(unix, windows, target_os = "wasi"))]
        {
            let checked_tm = match t {
                OptionalArg::Present(value) => checked_tm_from_struct_time(&value, vm)?,
                OptionalArg::Missing => {
                    #[cfg(any(unix, windows))]
                    {
                        let now = current_time_t();
                        let local = localtime_from_timestamp(now, vm)?;
                        checked_tm_from_struct_time(&local, vm)?
                    }
                    #[cfg(target_os = "wasi")]
                    {
                        let now = host_time::current_time_t();
                        host_time::CheckedTm::from_local_timestamp(now)
                            .map_err(|error| error.into_pyexception(vm))?
                    }
                }
            };
            strftime_crt(&format, checked_tm, vm)
        }

        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        {
            use core::fmt::Write;

            let fmt_lossy = format.to_string_lossy();

            // If the struct_time can't be represented as NaiveDateTime
            // (e.g. month=0), return the format string as-is, matching
            // the fallback behavior for unsupported chrono formats.
            let instant = match t.naive_or_local(vm) {
                Ok(dt) => dt,
                Err(_) => return Ok(vm.ctx.new_str(fmt_lossy.into_owned()).into()),
            };

            let mut formatted_time = String::new();
            write!(&mut formatted_time, "{}", instant.strftime(&*fmt_lossy))
                .unwrap_or_else(|_| formatted_time = format.to_string());
            Ok(vm.ctx.new_str(formatted_time).into())
        }
    }

    #[pyfunction]
    fn strptime(string: PyStrRef, format: OptionalArg<PyStrRef>, vm: &VirtualMachine) -> PyResult {
        // Call _strptime._strptime_time like CPython does
        let strptime_module = vm.import("_strptime", 0)?;
        let strptime_func = strptime_module.get_attr("_strptime_time", vm)?;

        // Call with positional arguments
        match format.into_option() {
            Some(fmt) => strptime_func.call((string, fmt), vm),
            None => strptime_func.call((string,), vm),
        }
    }

    #[cfg(not(any(
        windows,
        target_vendor = "apple",
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "fuchsia",
        target_os = "emscripten",
        target_os = "wasi",
    )))]
    fn get_thread_time(vm: &VirtualMachine) -> PyResult<Duration> {
        Err(vm.new_not_implemented_error("thread time unsupported in this system"))
    }

    #[cfg(not(target_os = "wasi"))]
    #[pyfunction(signature_from_flags)]
    fn thread_time(vm: &VirtualMachine) -> PyResult<f64> {
        Ok(get_thread_time(vm)?.as_secs_f64())
    }

    #[cfg(not(target_os = "wasi"))]
    #[pyfunction(signature_from_flags)]
    fn thread_time_ns(vm: &VirtualMachine) -> PyResult<u64> {
        Ok(get_thread_time(vm)?.as_nanos() as u64)
    }

    #[cfg(any(windows, all(target_arch = "wasm32", target_os = "emscripten")))]
    pub(super) fn time_muldiv(ticks: i64, mul: i64, div: i64) -> u64 {
        let int_part = ticks / div;
        let ticks = ticks % div;
        let remaining = (ticks * mul) / div;
        (int_part * mul + remaining) as u64
    }

    #[cfg(all(target_arch = "wasm32", target_os = "emscripten"))]
    fn get_process_time(vm: &VirtualMachine) -> PyResult<Duration> {
        let times =
            host_time::process_times().map_err(|_| vm.new_os_error("Failed to get clock time"))?;
        Ok(Duration::from_secs_f64(times.user + times.system))
    }

    #[cfg(target_os = "wasi")]
    fn get_process_time(vm: &VirtualMachine) -> PyResult<Duration> {
        host_time::process_clock().ok_or_else(|| {
            vm.new_runtime_error(
                "the processor time used is not available or its value cannot be represented",
            )
        })
    }

    #[cfg(not(any(
        windows,
        target_os = "macos",
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
        target_os = "redox",
        target_os = "wasi",
        all(target_arch = "wasm32", target_os = "emscripten")
    )))]
    fn get_process_time(vm: &VirtualMachine) -> PyResult<Duration> {
        Err(vm.new_not_implemented_error("process time unsupported in this system"))
    }

    #[pyfunction(signature_from_flags)]
    fn process_time(vm: &VirtualMachine) -> PyResult<f64> {
        Ok(get_process_time(vm)?.as_secs_f64())
    }

    #[pyfunction(signature_from_flags)]
    fn process_time_ns(vm: &VirtualMachine) -> PyResult<u64> {
        Ok(get_process_time(vm)?.as_nanos() as u64)
    }

    /// Data struct for struct_time
    #[pystruct_sequence_data]
    pub struct StructTimeData {
        pub tm_year: PyObjectRef,
        pub tm_mon: PyObjectRef,
        pub tm_mday: PyObjectRef,
        pub tm_hour: PyObjectRef,
        pub tm_min: PyObjectRef,
        pub tm_sec: PyObjectRef,
        pub tm_wday: PyObjectRef,
        pub tm_yday: PyObjectRef,
        pub tm_isdst: PyObjectRef,
        #[pystruct_sequence(skip)]
        pub tm_zone: PyObjectRef,
        #[pystruct_sequence(skip)]
        pub tm_gmtoff: PyObjectRef,
    }

    impl core::fmt::Debug for StructTimeData {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(f, "struct_time()")
        }
    }

    impl StructTimeData {
        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        fn new_inner(vm: &VirtualMachine, tm: ZonedDateTime, isdst: i32) -> Self {
            Self {
                tm_year: vm.ctx.new_int(tm.year()).into(),
                tm_mon: vm.ctx.new_int(tm.month()).into(),
                tm_mday: vm.ctx.new_int(tm.day()).into(),
                tm_hour: vm.ctx.new_int(tm.hour()).into(),
                tm_min: vm.ctx.new_int(tm.minute()).into(),
                tm_sec: vm.ctx.new_int(tm.second()).into(),
                tm_wday: vm.ctx.new_int(tm.weekday().to_monday_zero_offset()).into(),
                tm_yday: vm.ctx.new_int(tm.day_of_year()).into(),
                tm_isdst: vm.ctx.new_int(isdst).into(),
                tm_zone: vm.ctx.new_str(tm.strftime("%Z").to_string()).into(),
                tm_gmtoff: vm.ctx.new_int(tm.offset().seconds()).into(),
            }
        }

        /// Create struct_time for UTC (gmtime)
        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        fn new_utc(vm: &VirtualMachine, tm: ZonedDateTime) -> Self {
            Self::new_inner(vm, tm, 0)
        }

        /// Create struct_time for local timezone (localtime)
        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        fn new_local(vm: &VirtualMachine, tm: DateTime, isdst: i32) -> PyResult<Self> {
            tm.to_zoned_datetime(TimeZone::system())
                .map(|tm| Self::new_inner(vm, tm, isdst))
                .map_err(|_| {
                    vm.new_overflow_error("timestamp is ambiguous for the system timezone")
                })
        }

        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        fn to_date_time(&self, vm: &VirtualMachine) -> PyResult<DateTime> {
            macro_rules! field {
                ($field:ident) => {
                    self.$field.clone().try_into_value(vm)?
                };
            }
            DateTime::new(
                field!(tm_year),
                field!(tm_mon),
                field!(tm_mday),
                field!(tm_hour),
                field!(tm_min),
                field!(tm_sec),
                0,
            )
            .map_err(|_| vm.new_overflow_error("mktime argument out of range"))
        }
    }

    #[pyattr]
    #[pystruct_sequence(name = "struct_time", module = "time", data = "StructTimeData")]
    pub struct PyStructTime;

    #[pyclass(with(PyStructSequence))]
    impl PyStructTime {
        #[pyslot]
        fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            struct_sequence_new(
                cls,
                args.bind_for(vm, Self::NAME)?,
                StructTimeData::OPTIONAL_FIELD_NAMES,
                vm,
            )
        }
    }

    impl TryFromObject for StructTimeData {
        fn try_from_object(vm: &VirtualMachine, object: PyObjectRef) -> PyResult<Self> {
            let tuple = object
                .downcast_ref::<PyTuple>()
                .ok_or_else(|| vm.new_type_error("Tuple or struct_time argument required"))?;
            let fields = tuple.as_slice();
            let is_struct_time = object.class().is(PyStructTime::static_type());
            let expected = if is_struct_time { _STRUCT_TM_ITEMS } else { 9 };
            if fields.len() != expected {
                return Err(vm.new_type_error("illegal time tuple argument"));
            }
            // Read tuple storage directly, without invoking subclass iteration.
            // The two hidden fields are only meaningful for time.struct_time.
            Ok(Self {
                tm_year: fields[0].clone(),
                tm_mon: fields[1].clone(),
                tm_mday: fields[2].clone(),
                tm_hour: fields[3].clone(),
                tm_min: fields[4].clone(),
                tm_sec: fields[5].clone(),
                tm_wday: fields[6].clone(),
                tm_yday: fields[7].clone(),
                tm_isdst: fields[8].clone(),
                tm_zone: if is_struct_time {
                    fields[9].clone()
                } else {
                    vm.ctx.none()
                },
                tm_gmtoff: if is_struct_time {
                    fields[10].clone()
                } else {
                    vm.ctx.none()
                },
            })
        }
    }

    // Match CPython: convert all nine fields in tuple order, then check the
    // adjusted year, then read the optional timezone fields. Do not replace
    // exceptions raised by user-defined __index__ implementations.
    #[cfg(any(unix, windows, target_os = "wasi"))]
    pub(super) fn tm_from_struct_time(
        t: &StructTimeData,
        vm: &VirtualMachine,
    ) -> PyResult<host_time::CheckedTm> {
        let year: i32 = t.tm_year.try_to_value(vm)?;
        let tm_mon: i32 = t.tm_mon.try_to_value(vm)?;
        let tm_mday = t.tm_mday.try_to_value(vm)?;
        let tm_hour = t.tm_hour.try_to_value(vm)?;
        let tm_min = t.tm_min.try_to_value(vm)?;
        let tm_sec = t.tm_sec.try_to_value(vm)?;
        let tm_wday: i32 = t.tm_wday.try_to_value(vm)?;
        let tm_yday: i32 = t.tm_yday.try_to_value(vm)?;
        let tm_isdst = t.tm_isdst.try_to_value(vm)?;
        if year < i32::MIN + 1900 {
            return Err(vm.new_overflow_error("year out of range"));
        }
        #[cfg(any(unix, target_os = "wasi"))]
        let zone = if vm.is_none(&t.tm_zone) {
            None
        } else {
            let zone: crate::builtins::PyUtf8StrRef = t.tm_zone.clone().try_into_value(vm)?;
            Some(zone.as_str().to_owned())
        };
        #[cfg(any(unix, target_os = "wasi"))]
        #[allow(clippy::unnecessary_cast)] // c_long is 32-bit on some Unix targets.
        let gmtoff = if vm.is_none(&t.tm_gmtoff) {
            None
        } else {
            Some(t.tm_gmtoff.try_to_value::<libc::c_long>(vm)? as i64)
        };
        host_time::tm_from_parts(host_time::CheckedTmParts {
            year: year.into(),
            tm_mon: tm_mon.wrapping_sub(1),
            tm_mday,
            tm_hour,
            tm_min,
            tm_sec,
            tm_wday: tm_wday.wrapping_add(1) % 7,
            tm_yday: tm_yday.wrapping_sub(1),
            tm_isdst,
            #[cfg(any(unix, target_os = "wasi"))]
            zone,
            #[cfg(any(unix, target_os = "wasi"))]
            gmtoff,
        })
        .map_err(|err| err.to_pyexception(vm))
    }

    #[cfg(any(unix, windows, target_os = "wasi"))]
    #[cfg_attr(target_env = "musl", allow(deprecated))]
    fn pyobj_to_time_t(value: PyObjectRef, vm: &VirtualMachine) -> PyResult<host_time::TimeT> {
        super::pytime::object_to_time_t(&value, super::pytime::Round::Floor, vm)
            .map(|seconds| seconds as host_time::TimeT)
    }

    #[cfg(any(unix, windows))]
    #[allow(unused_imports)]
    use super::platform::*;

    #[cfg_attr(
        not(target_os = "wasi"),
        expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")
    )]
    pub(crate) fn module_exec(
        vm: &VirtualMachine,
        module: &Py<crate::builtins::PyModule>,
    ) -> PyResult<()> {
        #[cfg(not(target_env = "msvc"))]
        #[cfg(not(target_arch = "wasm32"))]
        crate::host_env::time::tz::tzset();

        __module_exec(vm, module);
        #[cfg(target_os = "wasi")]
        {
            use crate::builtins::tuple::IntoPyTuple;
            let info = host_time::wasi_timezone_info()
                .ok_or_else(|| vm.new_runtime_error("invalid WASI timezone"))?;
            module.set_attr("timezone", vm.ctx.new_int(info.timezone), vm)?;
            module.set_attr("altzone", vm.ctx.new_int(info.altzone), vm)?;
            module.set_attr("daylight", vm.ctx.new_int(info.daylight), vm)?;
            let (standard, alternate) = info.tzname;
            let tzname = (standard.as_str(), alternate.as_str()).into_pytuple(vm);
            module.set_attr("tzname", tzname, vm)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
#[pymodule(sub, name = "time")]
mod platform {
    #[allow(unused_imports)]
    use super::decl::{SEC_TO_NS, StructTimeData, US_TO_NS, struct_time_from_native_tm};
    #[cfg_attr(target_os = "macos", allow(unused_imports))]
    use crate::{
        PyObject, PyRef, PyResult, TryFromBorrowedObject, VirtualMachine,
        builtins::{PyNamespace, PyUtf8StrRef},
        convert::IntoPyException,
    };
    use core::time::Duration;
    #[cfg(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "solaris",
    ))]
    use rustpython_host_env::resource as host_resource;
    use rustpython_host_env::time::{self as host_time, ClockId};

    #[cfg(target_os = "solaris")]
    #[pyattr]
    use host_time::CLOCK_HIGHRES;
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[pyattr]
    use host_time::CLOCK_MONOTONIC_RAW;
    #[cfg(not(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
        target_os = "wasi",
    )))]
    #[pyattr]
    use host_time::CLOCK_PROCESS_CPUTIME_ID;
    #[cfg(not(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
        target_os = "redox",
    )))]
    #[pyattr]
    use host_time::CLOCK_THREAD_CPUTIME_ID;
    #[cfg(target_os = "linux")]
    #[pyattr]
    use host_time::{CLOCK_BOOTTIME, CLOCK_TAI};
    #[pyattr]
    use host_time::{CLOCK_MONOTONIC, CLOCK_REALTIME};
    #[cfg(target_vendor = "apple")]
    #[pyattr]
    use host_time::{CLOCK_MONOTONIC_RAW_APPROX, CLOCK_UPTIME_RAW, CLOCK_UPTIME_RAW_APPROX};
    #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "dragonfly"))]
    #[pyattr]
    use host_time::{CLOCK_PROF, CLOCK_UPTIME};

    impl<'a> TryFromBorrowedObject<'a> for ClockId {
        fn try_from_borrowed_object(vm: &VirtualMachine, obj: &'a PyObject) -> PyResult<Self> {
            obj.try_to_value(vm).map(Self::from_raw)
        }
    }

    pub(super) fn current_time_t() -> host_time::TimeT {
        host_time::current_time_t()
    }

    pub(super) fn gmtime_from_timestamp(
        when: host_time::TimeT,
        vm: &VirtualMachine,
    ) -> PyResult<StructTimeData> {
        let Some(tm) = host_time::gmtime_from_timestamp(when) else {
            return Err(vm.new_overflow_error("timestamp out of range for platform time_t"));
        };
        Ok(struct_time_from_native_tm(vm, tm))
    }

    pub(super) fn localtime_from_timestamp(
        when: host_time::TimeT,
        vm: &VirtualMachine,
    ) -> PyResult<StructTimeData> {
        let Some(tm) = host_time::localtime_from_timestamp(when) else {
            return Err(vm.new_overflow_error("timestamp out of range for platform time_t"));
        };
        Ok(struct_time_from_native_tm(vm, tm))
    }

    fn get_clock_time(clk_id: ClockId, vm: &VirtualMachine) -> PyResult<Duration> {
        rustpython_host_env::time::clock_gettime(clk_id).map_err(|e| e.into_pyexception(vm))
    }

    // On Apple platforms, `CLOCK_MONOTONIC` keeps advancing while the system is
    // asleep, unlike CPython's `time.monotonic()`/`time.perf_counter()`, which are
    // backed by `mach_absolute_time()` (equivalent to `CLOCK_UPTIME_RAW`) and stop
    // during sleep. Use `CLOCK_UPTIME_RAW` there to match CPython's behavior.
    #[cfg(target_vendor = "apple")]
    fn monotonic_clock_id() -> ClockId {
        ClockId::CLOCK_UPTIME_RAW
    }

    #[cfg(not(target_vendor = "apple"))]
    fn monotonic_clock_id() -> ClockId {
        ClockId::CLOCK_MONOTONIC
    }

    #[pyfunction]
    fn clock_gettime(clk_id: ClockId, vm: &VirtualMachine) -> PyResult<f64> {
        get_clock_time(clk_id, vm).map(|d| d.as_secs_f64())
    }

    #[pyfunction]
    fn clock_gettime_ns(clk_id: ClockId, vm: &VirtualMachine) -> PyResult<u128> {
        get_clock_time(clk_id, vm).map(|d| d.as_nanos())
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn clock_getres(clk_id: ClockId, vm: &VirtualMachine) -> PyResult<f64> {
        rustpython_host_env::time::clock_getres(clk_id)
            .map(|d| d.as_secs_f64())
            .map_err(|e| e.into_pyexception(vm))
    }

    #[cfg(not(target_os = "redox"))]
    #[cfg(any(not(target_vendor = "apple"), target_os = "macos"))]
    #[pyfunction]
    fn clock_settime(clk_id: ClockId, time: Duration, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::time::clock_settime(clk_id, time).map_err(|e| e.into_pyexception(vm))
    }

    #[cfg(not(target_os = "redox"))]
    #[cfg(any(not(target_vendor = "apple"), target_os = "macos"))]
    #[cfg_attr(target_env = "musl", allow(deprecated))]
    #[pyfunction]
    fn clock_settime_ns(clk_id: ClockId, time: libc::time_t, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::time::clock_settime(clk_id, Duration::from_nanos(time as _))
            .map_err(|e| e.into_pyexception(vm))
    }

    // Requires all CLOCK constants available and clock_getres
    #[cfg(any(
        target_os = "macos",
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "emscripten",
        target_os = "linux",
    ))]
    #[pyfunction]
    fn get_clock_info(name: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<PyRef<PyNamespace>> {
        let (adj, imp, mono, res) = match name.as_str() {
            #[cfg(target_vendor = "apple")]
            "monotonic" | "perf_counter" => (
                false,
                "mach_absolute_time()",
                true,
                clock_getres(monotonic_clock_id(), vm)?,
            ),
            #[cfg(not(target_vendor = "apple"))]
            "monotonic" | "perf_counter" => (
                false,
                "time.clock_gettime(CLOCK_MONOTONIC)",
                true,
                clock_getres(monotonic_clock_id(), vm)?,
            ),
            "process_time" => (
                false,
                "time.clock_gettime(CLOCK_PROCESS_CPUTIME_ID)",
                true,
                clock_getres(ClockId::CLOCK_PROCESS_CPUTIME_ID, vm)?,
            ),
            "thread_time" => (
                false,
                "time.clock_gettime(CLOCK_THREAD_CPUTIME_ID)",
                true,
                clock_getres(ClockId::CLOCK_THREAD_CPUTIME_ID, vm)?,
            ),
            "time" => (
                true,
                "time.clock_gettime(CLOCK_REALTIME)",
                false,
                clock_getres(ClockId::CLOCK_REALTIME, vm)?,
            ),
            _ => return Err(vm.new_value_error("unknown clock")),
        };

        Ok(py_namespace!(vm, {
            "implementation" => vm.new_pyobj(imp),
            "monotonic" => vm.ctx.new_bool(mono),
            "adjustable" => vm.ctx.new_bool(adj),
            "resolution" => vm.ctx.new_float(res),
        }))
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "emscripten",
        target_os = "linux",
    )))]
    #[pyfunction]
    fn get_clock_info(_name: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<PyRef<PyNamespace>> {
        Err(vm.new_not_implemented_error("get_clock_info unsupported on this system"))
    }

    pub(super) fn get_monotonic_time(vm: &VirtualMachine) -> PyResult<Duration> {
        get_clock_time(monotonic_clock_id(), vm)
    }

    pub(super) fn get_perf_time(vm: &VirtualMachine) -> PyResult<Duration> {
        get_clock_time(monotonic_clock_id(), vm)
    }

    #[cfg(not(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "redox"
    )))]
    pub(super) fn get_thread_time(vm: &VirtualMachine) -> PyResult<Duration> {
        get_clock_time(ClockId::CLOCK_THREAD_CPUTIME_ID, vm)
    }

    #[cfg(target_os = "solaris")]
    pub(super) fn get_thread_time(vm: &VirtualMachine) -> PyResult<Duration> {
        let _ = vm;
        Ok(host_time::gethrvtime_duration())
    }

    #[cfg(not(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
    )))]
    pub(super) fn get_process_time(vm: &VirtualMachine) -> PyResult<Duration> {
        get_clock_time(ClockId::CLOCK_PROCESS_CPUTIME_ID, vm)
    }

    #[cfg(any(
        target_os = "illumos",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "openbsd",
    ))]
    pub(super) fn get_process_time(vm: &VirtualMachine) -> PyResult<Duration> {
        let ru = host_resource::getrusage(host_resource::RUSAGE_SELF)
            .map_err(|e| e.into_pyexception(vm))?;
        ru.total_cpu_duration()
            .ok_or_else(|| vm.new_overflow_error("timestamp too large to convert to i64"))
    }
}

#[cfg(windows)]
#[pymodule(sub, name = "time")]
mod platform {
    use super::decl::{MS_TO_NS, SEC_TO_NS, StructTimeData, get_tz_info, time_muldiv};
    use crate::{
        PyRef, PyResult, VirtualMachine,
        builtins::{PyNamespace, PyUtf8StrRef},
        convert::ToPyException,
    };
    use core::time::Duration;
    use rustpython_host_env::time as host_time;

    fn struct_time_from_tm(
        vm: &VirtualMachine,
        tm: libc::tm,
        zone: &str,
        gmtoff: i32,
    ) -> StructTimeData {
        StructTimeData {
            tm_year: vm.ctx.new_int(tm.tm_year + 1900).into(),
            tm_mon: vm.ctx.new_int(tm.tm_mon + 1).into(),
            tm_mday: vm.ctx.new_int(tm.tm_mday).into(),
            tm_hour: vm.ctx.new_int(tm.tm_hour).into(),
            tm_min: vm.ctx.new_int(tm.tm_min).into(),
            tm_sec: vm.ctx.new_int(tm.tm_sec).into(),
            tm_wday: vm.ctx.new_int((tm.tm_wday + 6) % 7).into(),
            tm_yday: vm.ctx.new_int(tm.tm_yday + 1).into(),
            tm_isdst: vm.ctx.new_int(tm.tm_isdst).into(),
            tm_zone: vm.ctx.new_str(zone).into(),
            tm_gmtoff: vm.ctx.new_int(gmtoff).into(),
        }
    }

    pub(super) fn current_time_t() -> host_time::TimeT {
        host_time::current_time_t()
    }

    pub(super) fn gmtime_from_timestamp(
        when: host_time::TimeT,
        vm: &VirtualMachine,
    ) -> PyResult<StructTimeData> {
        let tm =
            host_time::gmtime_from_timestamp(when).map_err(|error| error.to_pyexception(vm))?;
        Ok(struct_time_from_tm(vm, tm, "UTC", 0))
    }

    pub(super) fn localtime_from_timestamp(
        when: host_time::TimeT,
        vm: &VirtualMachine,
    ) -> PyResult<StructTimeData> {
        let tm =
            host_time::localtime_from_timestamp(when).map_err(|error| error.to_pyexception(vm))?;

        // Get timezone info from Windows API
        let info = get_tz_info();
        let (bias, name) = if tm.tm_isdst > 0 {
            (info.daylight_bias, &info.daylight_name)
        } else {
            (info.standard_bias, &info.standard_name)
        };

        let gmtoff = if when < 0 {
            // FILETIME marks historical DST as unknown. Derive the offset from
            // the converted wall time rather than treating unknown as standard.
            let wall_time = jiff::civil::DateTime::new(
                (tm.tm_year + 1900) as i16,
                (tm.tm_mon + 1) as i8,
                tm.tm_mday as i8,
                tm.tm_hour as i8,
                tm.tm_min as i8,
                tm.tm_sec as i8,
                0,
            )
            .and_then(|dt| dt.to_zoned_datetime(jiff::tz::TimeZone::UTC))
            .map_err(|_| vm.new_overflow_error("timestamp out of range for Windows FILETIME"))?;
            i32::try_from(wall_time.timestamp().as_second() - when)
                .map_err(|_| vm.new_overflow_error("timezone offset out of range"))?
        } else {
            -(info.bias + bias) * 60
        };

        Ok(struct_time_from_tm(vm, tm, name, gmtoff))
    }

    fn win_perf_counter_frequency(vm: &VirtualMachine) -> PyResult<i64> {
        let frequency =
            host_time::query_performance_frequency().ok_or_else(|| vm.new_last_os_error())?;

        if frequency < 1 {
            Err(vm.new_runtime_error("invalid QueryPerformanceFrequency"))
        } else if frequency > i64::MAX / SEC_TO_NS {
            Err(vm.new_overflow_error("QueryPerformanceFrequency is too large"))
        } else {
            Ok(frequency)
        }
    }

    fn global_frequency(vm: &VirtualMachine) -> PyResult<i64> {
        rustpython_common::static_cell! {
            static FREQUENCY: PyResult<i64>;
        };
        FREQUENCY
            .get_or_init(|| win_perf_counter_frequency(vm))
            .clone()
    }

    pub(super) fn get_perf_time(vm: &VirtualMachine) -> PyResult<Duration> {
        let ticks = host_time::query_performance_counter();

        Ok(Duration::from_nanos(time_muldiv(
            ticks,
            SEC_TO_NS,
            global_frequency(vm)?,
        )))
    }

    fn get_system_time_adjustment(vm: &VirtualMachine) -> PyResult<u32> {
        host_time::get_system_time_adjustment().ok_or_else(|| vm.new_last_os_error())
    }

    pub(super) fn get_monotonic_time(vm: &VirtualMachine) -> PyResult<Duration> {
        let ticks = host_time::tick_count64();

        Ok(Duration::from_nanos(
            (ticks as i64)
                .checked_mul(MS_TO_NS)
                .ok_or_else(|| vm.new_overflow_error("timestamp too large to convert to i64"))?
                as u64,
        ))
    }

    #[pyfunction]
    fn get_clock_info(name: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<PyRef<PyNamespace>> {
        let (adj, imp, mono, res) = match name.as_str() {
            "monotonic" => (
                false,
                "GetTickCount64()",
                true,
                get_system_time_adjustment(vm)? as f64 * 1e-7,
            ),
            "perf_counter" => (
                false,
                "QueryPerformanceCounter()",
                true,
                1.0 / (global_frequency(vm)? as f64),
            ),
            "process_time" => (false, "GetProcessTimes()", true, 1e-7),
            "thread_time" => (false, "GetThreadTimes()", true, 1e-7),
            "time" => (
                true,
                "GetSystemTimeAsFileTime()",
                false,
                get_system_time_adjustment(vm)? as f64 * 1e-7,
            ),
            _ => return Err(vm.new_value_error("unknown clock")),
        };

        Ok(py_namespace!(vm, {
            "implementation" => vm.new_pyobj(imp),
            "monotonic" => vm.ctx.new_bool(mono),
            "adjustable" => vm.ctx.new_bool(adj),
            "resolution" => vm.ctx.new_float(res),
        }))
    }

    pub(super) fn get_thread_time(vm: &VirtualMachine) -> PyResult<Duration> {
        let total = host_time::get_thread_time_100ns()
            .ok_or_else(|| vm.new_os_error("Failed to get clock time"))?;
        Ok(Duration::from_nanos(total * 100))
    }

    pub(super) fn get_process_time(vm: &VirtualMachine) -> PyResult<Duration> {
        let total = host_time::get_process_time_100ns()
            .ok_or_else(|| vm.new_os_error("Failed to get clock time"))?;
        Ok(Duration::from_nanos(total * 100))
    }
}
