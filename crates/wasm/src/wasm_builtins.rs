//! Builtin function specific to WASM build.
//!
//! This is required because some feature like I/O works differently in the browser comparing to
//! desktop.
//! Implements functions listed here: https://docs.python.org/3/library/builtins.html.

use crate::convert::py_str_to_js_string;
use rustpython_vm::{
    Py, PyObjectRef, PyRef, PyResult, VirtualMachine,
    builtins::{PyStr, PyStrRef},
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

pub fn make_stdstream_object(
    vm: &VirtualMachine,
    name: &'static str,
    write_f: impl Fn(&Py<PyStr>, &VirtualMachine) -> PyResult<()> + 'static,
) -> PyObjectRef {
    let ctx = &vm.ctx;
    // there's not really any point to storing this class so that there's a consistent type object,
    // we just want a half-decent repr() output
    let cls = PyRef::leak(py_class!(ctx, name, vm.ctx.types.object_type.to_owned(), {}));
    let write_method = vm.new_method(
        "write",
        cls,
        move |_self: PyObjectRef, data: PyStrRef, vm: &VirtualMachine| -> PyResult<usize> {
            write_f(&data, vm)?;
            Ok(data.char_len())
        },
    );
    let flush_method = vm.new_method("flush", cls, |_self: PyObjectRef| {});
    extend_class!(ctx, cls, {
        "write" => write_method,
        "flush" => flush_method,
    });
    ctx.new_base_object(cls.to_owned(), None)
}
