//! Import of abi3t extension modules through their `PyModExport_<name>` entry point.

use crate::methodobject::PyMethodDef;
use crate::slots::{PySlot, PySlotKind, PySlotModule};
use crate::util::CStrExt;
use core::ffi::{CStr, c_int};
use core::sync::atomic::{AtomicBool, Ordering};
use rustpython_vm::builtins::{PyCapsule, PyModule};
use rustpython_vm::{AsObject, PyObject, PyPayload, PyResult, VirtualMachine};

type ExecSlot = unsafe extern "C" fn(*mut PyObject) -> c_int;

const PENDING_EXEC_NAME: &CStr = c"rustpython.pending_exec";

/// The exec slots of a created module, waiting for `_imp.exec_dynamic` to run them once
/// importlib has set the module attributes and added the module to `sys.modules` (PEP 489).
///
/// A capsule in the native state of the module owns them, out of reach of Python code.
struct PendingExec {
    execs: Vec<ExecSlot>,
    done: AtomicBool,
}

unsafe extern "C" fn drop_pending_exec(capsule: *mut PyObject) {
    // Safety: called by the capsule destructor, with the capsule created in `load_extension_module`.
    let capsule = unsafe { &*capsule };
    if let Some(capsule) = capsule.downcast_ref::<PyCapsule>() {
        drop(unsafe { Box::from_raw(capsule.pointer().cast::<PendingExec>()) });
    }
}

/// Make `_imp.create_dynamic` able to load extension modules built for the stable ABI.
///
/// importlib reads the extension suffixes while the interpreter is built, so code that
/// builds the interpreter itself must call this before `Interpreter::builder`.
pub fn register_extension_loader() {
    rustpython_vm::stdlib::set_extension_module_loader(
        load_extension_module,
        exec_extension_module,
    );
}

fn load_extension_module(vm: &VirtualMachine, name: &str, export_fn: usize) -> PyResult {
    type ExportFn = unsafe extern "C" fn() -> *const PySlot;
    // Safety: the address comes from a successful lookup of `PyModExport_<name>`.
    let export: ExportFn = unsafe { core::mem::transmute(export_fn as *const ()) };
    let slots = unsafe { export() };
    if slots.is_null() {
        return Err(vm.take_raised_exception().unwrap_or_else(|| {
            vm.new_system_error(format!(
                "PyModExport_{name} returned NULL without an exception"
            ))
        }));
    }

    let mut doc = None;
    let mut methods: Vec<*const PyMethodDef> = Vec::new();
    let mut execs: Vec<ExecSlot> = Vec::new();
    let mut has_abi = false;
    let mut multiple_interpreters_supported = true;

    for slot in PySlot::iter(slots) {
        match slot.as_kind(vm)? {
            PySlotKind::Module(PySlotModule::Abi(info)) => {
                info.is_supported(vm, Some(name))?;
                has_abi = true;
            }
            PySlotKind::Module(PySlotModule::Doc(text)) => doc = Some(text),
            PySlotKind::Module(PySlotModule::Methods(defs)) => methods.push(defs),
            PySlotKind::Module(PySlotModule::Exec(exec)) => execs.push(exec),
            PySlotKind::Module(PySlotModule::Create(_)) => {
                return Err(
                    vm.new_import_error("Py_mod_create is not supported yet", vm.ctx.new_str(name))
                );
            }
            PySlotKind::Module(PySlotModule::MultipleInterpreters(value)) => {
                // Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED is NULL.
                multiple_interpreters_supported = !value.is_null();
            }
            // The name comes from the import spec. `Py_mod_gil`, type slots and unknown
            // optional slots are ignored; `as_kind` rejects unsupported required slots.
            _ => {}
        }
    }

    if !has_abi {
        return Err(vm.new_import_error(
            "module does not define Py_mod_abi, which is mandatory for modules defined from slots",
            vm.ctx.new_str(name),
        ));
    }

    if !multiple_interpreters_supported
        && !vm.state.is_main_interpreter()
        && vm.state.feature_flags.check_multi_interp_extensions
    {
        return Err(vm.new_import_error(
            format!("module {name} does not support loading in subinterpreters"),
            vm.ctx.new_str(name),
        ));
    }

    let module = vm.new_module(
        name,
        vm.ctx.new_dict(),
        doc.map(|text| vm.ctx.new_str(text)),
    );
    let module_name = vm.ctx.new_str(name);
    for defs in methods {
        for def in PyMethodDef::iter(defs) {
            let function = def
                .build_method_def(vm)?
                .build_function(vm, Some(module.clone().into()));
            function
                .as_object()
                .set_attr("__module__", module_name.clone(), vm)?;
            let function_name = unsafe { def.ml_name.try_as_str(vm) }?;
            module.dict().set_item(function_name, function.into(), vm)?;
        }
    }

    if !execs.is_empty() {
        let state = Box::new(PendingExec {
            execs,
            done: AtomicBool::new(false),
        });
        let capsule = PyCapsule::new(
            Box::into_raw(state).cast(),
            Some(PENDING_EXEC_NAME),
            Some(drop_pending_exec),
        );
        module.set_native_state(capsule.into_ref(&vm.ctx).into());
    }
    Ok(module.into())
}

/// Run the exec slots recorded by [`load_extension_module`], once.
fn exec_extension_module(vm: &VirtualMachine, module: &PyObject) -> PyResult<()> {
    let Some(module) = module.downcast_ref::<PyModule>() else {
        return Ok(());
    };
    let Some(native_state) = module.native_state() else {
        return Ok(());
    };
    let Some(capsule) = native_state
        .downcast_ref::<PyCapsule>()
        .filter(|capsule| capsule.name() == Some(PENDING_EXEC_NAME))
    else {
        return Ok(());
    };
    // Safety: a capsule with this name is only created by `load_extension_module`, which
    // stores a leaked `Box<PendingExec>` that lives until `drop_pending_exec`.
    let state = unsafe { &*capsule.pointer().cast::<PendingExec>() };
    if state.done.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let module_ptr = module.as_object().as_raw().cast_mut();
    for &exec in &state.execs {
        if unsafe { exec(module_ptr) } != 0 {
            return Err(vm.take_raised_exception().unwrap_or_else(|| {
                vm.new_system_error("exec slot of an extension module failed without an exception")
            }));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modsupport::PyABIInfo;
    use crate::slots::PySlotValue;
    use core::sync::atomic::AtomicUsize;
    use pyo3::Python;
    use rustpython_vm::vm::thread::with_current_vm;

    const PY_MOD_EXEC: u16 = 85;
    const PY_MOD_DOC: u16 = 101;
    const PY_MOD_ABI: u16 = 109;

    fn abi_slot() -> PySlot {
        let info = Box::leak(Box::new(PyABIInfo {
            abiinfo_major_version: 1,
            abiinfo_minor_version: 0,
            // PyABIInfo_STABLE | PyABIInfo_FREETHREADED
            flags: 0x0001 | 0x0004,
            build_version: 0,
            abi_version: 0,
        }));
        PySlot::new(PY_MOD_ABI, core::ptr::from_mut(info))
    }

    fn exec_slot(exec: ExecSlot) -> PySlot {
        PySlot::new(PY_MOD_EXEC, PySlotValue::from(exec as *mut ()))
    }

    fn slot_array<const N: usize>(slots: [PySlot; N]) -> *const PySlot {
        Box::leak(Box::new(slots)).as_ptr()
    }

    fn load(vm: &VirtualMachine, export: unsafe extern "C" fn() -> *const PySlot) -> PyResult {
        load_extension_module(vm, "slots", export as usize)
    }

    #[test]
    fn exec_slots_run_once_and_in_order() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        // Each call appends its digit, so that the value records the order.
        unsafe extern "C" fn first(_: *mut PyObject) -> c_int {
            CALLS.store(CALLS.load(Ordering::SeqCst) * 10 + 1, Ordering::SeqCst);
            0
        }
        unsafe extern "C" fn second(_: *mut PyObject) -> c_int {
            CALLS.store(CALLS.load(Ordering::SeqCst) * 10 + 2, Ordering::SeqCst);
            0
        }
        unsafe extern "C" fn export() -> *const PySlot {
            slot_array([
                abi_slot(),
                PySlot::new(PY_MOD_DOC, c"doc".as_ptr().cast_mut()),
                exec_slot(first),
                exec_slot(second),
                PySlot::SLOT_END,
            ])
        }

        Python::attach(|_py| {
            with_current_vm(|vm| {
                let module = load(vm, export).unwrap();
                let doc = module.get_attr("__doc__", vm).unwrap();
                assert_eq!(doc.str(vm).unwrap().to_string_lossy(), "doc");
                assert_eq!(CALLS.load(Ordering::SeqCst), 0);

                exec_extension_module(vm, &module).unwrap();
                assert_eq!(CALLS.load(Ordering::SeqCst), 12);
                exec_extension_module(vm, &module).unwrap();
                assert_eq!(CALLS.load(Ordering::SeqCst), 12);
            });
        });
    }

    #[test]
    fn failing_exec_slot_stops_execution() {
        static FAILURES: AtomicUsize = AtomicUsize::new(0);
        static LATER: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn fail(_: *mut PyObject) -> c_int {
            FAILURES.fetch_add(1, Ordering::SeqCst);
            -1
        }
        unsafe extern "C" fn later(_: *mut PyObject) -> c_int {
            LATER.fetch_add(1, Ordering::SeqCst);
            0
        }
        unsafe extern "C" fn export() -> *const PySlot {
            slot_array([
                abi_slot(),
                exec_slot(fail),
                exec_slot(later),
                PySlot::SLOT_END,
            ])
        }

        Python::attach(|_py| {
            with_current_vm(|vm| {
                let module = load(vm, export).unwrap();
                let error = exec_extension_module(vm, &module).unwrap_err();
                assert!(error.fast_isinstance(vm.ctx.exceptions.system_error));
                exec_extension_module(vm, &module).unwrap();
                assert_eq!(FAILURES.load(Ordering::SeqCst), 1);
                assert_eq!(LATER.load(Ordering::SeqCst), 0);
            });
        });
    }

    #[test]
    fn abi_slot_is_mandatory() {
        unsafe extern "C" fn export() -> *const PySlot {
            slot_array([PySlot::SLOT_END])
        }

        Python::attach(|_py| {
            with_current_vm(|vm| {
                let error = load(vm, export).unwrap_err();
                assert!(error.fast_isinstance(vm.ctx.exceptions.import_error));
            });
        });
    }
}
