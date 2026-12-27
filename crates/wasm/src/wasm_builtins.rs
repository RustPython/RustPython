//! Builtin function specific to WASM build.
//!
//! This is required because some feature like I/O works differently in the browser comparing to
//! desktop.
//! Implements functions listed here: https://docs.python.org/3/library/builtins.html.

use crate::convert::py_str_to_js_string;
use rustpython_vm::{
    Py, PyObjectRef, PyPayload, PyResult, VirtualMachine,
    builtins::{PyStr, PyStrRef},
    class::PyClassImpl,
};
use web_sys::{self, console};

pub(crate) fn window() -> web_sys::Window {
    web_sys::window().expect("Window to be available")
}

pub fn sys_stdout_write_console(data: &Py<PyStr>, _vm: &VirtualMachine) -> PyResult<()> {
    console::log_1(&py_str_to_js_string(data));
    Ok(())
}

pub fn sys_stderr_write_console(data: &Py<PyStr>, _vm: &VirtualMachine) -> PyResult<()> {
    console::error_1(&py_str_to_js_string(data));
    Ok(())
}

type StreamWriter = dyn Fn(&Py<PyStr>, &VirtualMachine) -> PyResult<()>;

macro_rules! stdstream_class {
    ($name:ident) => {
        #[pyclass(module = false, name)]
        #[derive(PyPayload)]
        struct $name {
            write: Box<StreamWriter>,
        }

        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }

        #[pyclass(flags(DISALLOW_INSTANTIATION))]
        impl $name {
            #[pymethod]
            fn write(zelf: &Py<Self>, data: PyStrRef, vm: &VirtualMachine) -> PyResult<usize> {
                (zelf.write)(&data, vm)?;
                Ok(data.char_len())
            }

            #[pymethod]
            fn flush(_zelf: &Py<Self>) {}
        }
    };
}

stdstream_class!(JSStdout);
stdstream_class!(JSStderr);

#[derive(Clone, Copy)]
pub(crate) enum StdStream {
    Stdout,
    Stderr,
}

impl StdStream {
    pub(crate) fn make_object(
        self,
        vm: &VirtualMachine,
        write: impl Fn(&Py<PyStr>, &VirtualMachine) -> PyResult<()> + 'static,
    ) -> PyObjectRef {
        // The class methods own no callback. A stream keeps its particular sink
        // alive only as long as Python still holds the stream.
        let write = Box::new(write);
        match self {
            Self::Stdout => {
                let _ = JSStdout::make_static_type();
                JSStdout { write }.into_ref(&vm.ctx).into()
            }
            Self::Stderr => {
                let _ = JSStderr::make_static_type();
                JSStderr { write }.into_ref(&vm.ctx).into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn stream_releases_writer_with_its_last_reference() {
        let interp = rustpython_vm::Interpreter::without_stdlib(Default::default());
        interp.enter(|vm| {
            for kind in [StdStream::Stdout, StdStream::Stderr] {
                let owner = Rc::new(());
                let weak = Rc::downgrade(&owner);
                let stream = kind.make_object(vm, move |_, _| {
                    let _ = &owner;
                    Ok(())
                });
                let saved = stream.clone();
                drop(stream);
                assert!(weak.upgrade().is_some());
                drop(saved);
                assert!(weak.upgrade().is_none());
            }
        });
    }
}
