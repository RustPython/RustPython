mod _abc;
#[cfg(feature = "ast")]
pub(crate) mod _ast;
mod _codecs;
mod _collections;
pub(crate) use _collections::ordered_dict::ordered_dict::PyOrderedDict;
mod _functools;
mod _imp;
pub use _imp::{ExtensionModuleExec, ExtensionModuleLoader, set_extension_module_loader};
pub mod _io;
mod _lsprof;
mod _operator;
mod _sre;
mod _stat;
mod _string;
#[cfg(feature = "compiler")]
mod _symtable;
mod _sysconfig;
mod _sysconfigdata;
pub(crate) mod _testinternalcapi;
mod _types;
pub mod _typing;
pub mod _warnings;
mod _weakref;
pub mod atexit;
pub mod builtins;
pub mod errno;
mod gc;
mod itertools;
mod marshal;
pub mod time;
mod typevar;

#[cfg(feature = "host_env")]
#[macro_use]
pub mod os;
#[cfg(all(feature = "host_env", windows))]
pub mod nt;
#[cfg(all(feature = "host_env", unix))]
pub mod posix;
#[cfg(all(feature = "host_env", not(any(unix, windows))))]
#[path = "posix_compat.rs"]
pub mod posix;
#[cfg(all(feature = "host_env", any(unix, target_os = "wasi")))]
pub mod posix_unix_like;

#[cfg(all(
    feature = "host_env",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    ),
    not(any(target_env = "musl", target_env = "sgx"))
))]
pub(crate) mod _ctypes;
#[cfg(all(feature = "host_env", windows))]
pub(crate) mod msvcrt;

#[cfg(all(
    feature = "host_env",
    unix,
    not(any(target_os = "ios", target_os = "wasi"))
))]
mod pwd;

pub(crate) mod _interpchannels;
pub(crate) mod _interpqueues;
pub(crate) mod _interpreters;
#[cfg(feature = "host_env")]
pub(crate) mod _signal;
#[cfg(feature = "threading")]
pub mod _thread;
#[cfg(all(feature = "host_env", windows))]
mod _wmi;
pub mod sys;
#[cfg(all(feature = "host_env", windows))]
#[path = "_winapi.rs"]
mod winapi;
#[cfg(all(feature = "host_env", windows))]
mod winreg;
#[cfg(all(feature = "host_env", windows))]
mod winsound;

use crate::{Context, builtins::PyModuleDef};

// Keep ctypes-specific alias detection available to memoryview on all targets.
pub(crate) fn is_borrowed_ctypes_buffer(_obj: &crate::PyObject) -> bool {
    #[cfg(all(
        feature = "host_env",
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        ),
        not(any(target_env = "musl", target_env = "sgx"))
    ))]
    {
        _ctypes::is_borrowed_buffer(_obj)
    }
    #[cfg(not(all(
        feature = "host_env",
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        ),
        not(any(target_env = "musl", target_env = "sgx"))
    )))]
    {
        false
    }
}

/// Returns module definitions for multi-phase init modules.
///
/// These modules use multi-phase initialization pattern:
/// 1. Create module from def and add to sys.modules
/// 2. Call exec slot (can safely import other modules without circular import issues)
pub fn builtin_module_defs(ctx: &Context) -> Vec<&'static PyModuleDef> {
    let before_interpreters = [
        _abc::module_def(ctx),
        _types::module_def(ctx),
        #[cfg(feature = "ast")]
        _ast::module_def(ctx),
        atexit::module_def(ctx),
        _codecs::module_def(ctx),
        _collections::module_def(ctx),
        #[cfg(all(
            feature = "host_env",
            any(
                target_os = "linux",
                target_os = "macos",
                target_os = "windows",
                target_os = "android"
            ),
            not(any(target_env = "musl", target_env = "sgx"))
        ))]
        _ctypes::module_def(ctx),
        errno::module_def(ctx),
        _functools::module_def(ctx),
        gc::module_def(ctx),
        _imp::module_def(ctx),
        _io::module_def(ctx),
        itertools::module_def(ctx),
        marshal::module_def(ctx),
        #[cfg(all(feature = "host_env", windows))]
        msvcrt::module_def(ctx),
        #[cfg(all(feature = "host_env", windows))]
        nt::module_def(ctx),
        _lsprof::module_def(ctx),
        _operator::module_def(ctx),
        #[cfg(all(feature = "host_env", any(unix, target_os = "wasi")))]
        posix::module_def(ctx),
        #[cfg(all(feature = "host_env", not(any(unix, windows, target_os = "wasi"))))]
        posix::module_def(ctx),
        #[cfg(all(
            feature = "host_env",
            unix,
            not(any(target_os = "ios", target_os = "wasi"))
        ))]
        pwd::module_def(ctx),
        #[cfg(feature = "host_env")]
        _signal::module_def(ctx),
        _sre::module_def(ctx),
        _stat::module_def(ctx),
        _string::module_def(ctx),
        _testinternalcapi::module_def(ctx),
        #[cfg(feature = "compiler")]
        _symtable::module_def(ctx),
        _sysconfigdata::module_def(ctx),
        _sysconfig::module_def(ctx),
        _sysconfig::_missing_stdlib_info::module_def(ctx),
        #[cfg(feature = "threading")]
        _thread::module_def(ctx),
    ];
    // CPython does not register these modules on WASI. In particular,
    // concurrent.futures uses importability to expose InterpreterPoolExecutor.
    // The VM still shares their internal types and helpers on this target.
    type ModuleDefFn = fn(&Context) -> &'static PyModuleDef;
    let interpreter_modules: &[ModuleDefFn] = if cfg!(target_os = "wasi") {
        &[]
    } else {
        &[
            _interpchannels::module_def,
            _interpqueues::module_def,
            _interpreters::module_def,
        ]
    };
    let after_interpreters: &[ModuleDefFn] = &[
        time::module_def,
        _typing::module_def,
        _warnings::module_def,
        _weakref::module_def,
        #[cfg(all(feature = "host_env", windows))]
        winapi::module_def,
        #[cfg(all(feature = "host_env", windows))]
        winreg::module_def,
        #[cfg(all(feature = "host_env", windows))]
        winsound::module_def,
        #[cfg(all(feature = "host_env", windows))]
        _wmi::module_def,
    ];
    let mut defs = Vec::with_capacity(
        before_interpreters.len() + interpreter_modules.len() + after_interpreters.len(),
    );
    defs.extend(before_interpreters);
    defs.extend(
        interpreter_modules
            .iter()
            .chain(after_interpreters)
            .copied()
            .map(|def| def(ctx)),
    );
    defs
}
