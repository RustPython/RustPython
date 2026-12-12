use crate::PyObject;
use crate::pystate::with_vm;
use crate::util::{CStrExt, FfiPtrExt};
use core::ffi::{c_char, c_int, c_uint, c_void};
pub use pytype::*;
use rustpython_vm::builtins::{PyStr, object_generic_set_dict, object_get_dict};
use rustpython_vm::bytecode::ComparisonOperator;
use rustpython_vm::function::PySetterValue;
use rustpython_vm::types::{PyComparisonOp, hash_not_implemented};
use rustpython_vm::{AsObject, PyResult, VirtualMachine};

mod pytype;

#[inline]
fn get_constant(vm: &VirtualMachine, constant_id: c_uint) -> PyResult<&PyObject> {
    let ctx = &vm.ctx;
    match constant_id {
        // Values
        0 => Ok(ctx.none.as_object()),
        1 => Ok(ctx.false_value.as_object()),
        2 => Ok(ctx.true_value.as_object()),
        3 => Ok(ctx.ellipsis.as_object()),
        4 => Ok(ctx.not_implemented.as_object()),

        // Exceptions
        10 => Ok(ctx.exceptions.arithmetic_error.as_object()),
        11 => Ok(ctx.exceptions.assertion_error.as_object()),
        12 => Ok(ctx.exceptions.attribute_error.as_object()),
        13 => Ok(ctx.exceptions.base_exception_type.as_object()),
        14 => Ok(ctx.exceptions.base_exception_group.as_object()),
        15 => Ok(ctx.exceptions.blocking_io_error.as_object()),
        16 => Ok(ctx.exceptions.broken_pipe_error.as_object()),
        17 => Ok(ctx.exceptions.buffer_error.as_object()),
        18 => Ok(ctx.exceptions.bytes_warning.as_object()),
        19 => Ok(ctx.exceptions.child_process_error.as_object()),
        20 => Ok(ctx.exceptions.connection_aborted_error.as_object()),
        21 => Ok(ctx.exceptions.connection_error.as_object()),
        22 => Ok(ctx.exceptions.connection_refused_error.as_object()),
        23 => Ok(ctx.exceptions.connection_reset_error.as_object()),
        24 => Ok(ctx.exceptions.deprecation_warning.as_object()),
        25 => Ok(ctx.exceptions.eof_error.as_object()),
        26 => Ok(ctx.exceptions.encoding_warning.as_object()),
        27 => Ok(ctx.exceptions.exception_type.as_object()),
        28 => Ok(ctx.exceptions.file_exists_error.as_object()),
        29 => Ok(ctx.exceptions.file_not_found_error.as_object()),
        30 => Ok(ctx.exceptions.floating_point_error.as_object()),
        31 => Ok(ctx.exceptions.future_warning.as_object()),
        32 => Ok(ctx.exceptions.generator_exit.as_object()),
        33 => Ok(ctx.exceptions.import_error.as_object()),
        34 => Ok(ctx.exceptions.import_warning.as_object()),
        35 => Ok(ctx.exceptions.indentation_error.as_object()),
        36 => Ok(ctx.exceptions.index_error.as_object()),
        37 => Ok(ctx.exceptions.interrupted_error.as_object()),
        38 => Ok(ctx.exceptions.is_a_directory_error.as_object()),
        39 => Ok(ctx.exceptions.key_error.as_object()),
        40 => Ok(ctx.exceptions.keyboard_interrupt.as_object()),
        41 => Ok(ctx.exceptions.lookup_error.as_object()),
        42 => Ok(ctx.exceptions.memory_error.as_object()),
        43 => Ok(ctx.exceptions.module_not_found_error.as_object()),
        44 => Ok(ctx.exceptions.name_error.as_object()),
        45 => Ok(ctx.exceptions.not_a_directory_error.as_object()),
        46 => Ok(ctx.exceptions.not_implemented_error.as_object()),
        47 => Ok(ctx.exceptions.os_error.as_object()),
        48 => Ok(ctx.exceptions.overflow_error.as_object()),
        49 => Ok(ctx.exceptions.pending_deprecation_warning.as_object()),
        50 => Ok(ctx.exceptions.permission_error.as_object()),
        51 => Ok(ctx.exceptions.process_lookup_error.as_object()),
        52 => Ok(ctx.exceptions.recursion_error.as_object()),
        53 => Ok(ctx.exceptions.reference_error.as_object()),
        54 => Ok(ctx.exceptions.resource_warning.as_object()),
        55 => Ok(ctx.exceptions.runtime_error.as_object()),
        56 => Ok(ctx.exceptions.runtime_warning.as_object()),
        57 => Ok(ctx.exceptions.stop_async_iteration.as_object()),
        58 => Ok(ctx.exceptions.stop_iteration.as_object()),
        59 => Ok(ctx.exceptions.syntax_error.as_object()),
        60 => Ok(ctx.exceptions.syntax_warning.as_object()),
        61 => Ok(ctx.exceptions.system_error.as_object()),
        62 => Ok(ctx.exceptions.system_exit.as_object()),
        63 => Ok(ctx.exceptions.tab_error.as_object()),
        64 => Ok(ctx.exceptions.timeout_error.as_object()),
        65 => Ok(ctx.exceptions.type_error.as_object()),
        66 => Ok(ctx.exceptions.unbound_local_error.as_object()),
        67 => Ok(ctx.exceptions.unicode_decode_error.as_object()),
        68 => Ok(ctx.exceptions.unicode_encode_error.as_object()),
        69 => Ok(ctx.exceptions.unicode_error.as_object()),
        70 => Ok(ctx.exceptions.unicode_translate_error.as_object()),
        71 => Ok(ctx.exceptions.unicode_warning.as_object()),
        72 => Ok(ctx.exceptions.user_warning.as_object()),
        73 => Ok(ctx.exceptions.value_error.as_object()),
        74 => Ok(ctx.exceptions.warning.as_object()),
        75 => Ok(ctx.exceptions.zero_division_error.as_object()),

        // Types
        76 => Ok(ctx.types.object_type.as_object()),
        77 => Ok(ctx.types.bool_type.as_object()),
        78 => Ok(ctx.types.bytearray_type.as_object()),
        79 => Ok(ctx.types.bytes_type.as_object()),
        80 => Ok(ctx.types.builtin_function_or_method_type.as_object()),
        81 => Ok(ctx.types.capsule_type.as_object()),
        82 => Ok(ctx.types.classmethod_descriptor_type.as_object()),
        83 => Ok(ctx.types.complex_type.as_object()),
        84 => Ok(ctx.types.mappingproxy_type.as_object()),
        85 => Ok(ctx.types.dict_type.as_object()),
        86 => Ok(ctx.types.ellipsis_type.as_object()),
        87 => Ok(ctx.types.enumerate_type.as_object()),
        88 => Ok(ctx.types.filter_type.as_object()),
        89 => Ok(ctx.types.float_type.as_object()),
        90 => Ok(ctx.types.frozenset_type.as_object()),
        91 => Ok(ctx.types.getset_type.as_object()),
        92 => Ok(ctx.types.list_type.as_object()),
        93 => Ok(ctx.types.int_type.as_object()),
        94 => Ok(ctx.types.map_type.as_object()),
        95 => Ok(ctx.types.member_descriptor_type.as_object()),
        96 => Ok(ctx.types.memoryview_type.as_object()),
        97 => Ok(ctx.types.method_descriptor_type.as_object()),
        98 => Ok(ctx.types.module_type.as_object()),
        99 => Ok(ctx.types.property_type.as_object()),
        100 => Ok(ctx.types.range_type.as_object()),
        101 => Ok(ctx.types.reverse_iter_type.as_object()),
        102 => Ok(ctx.types.set_type.as_object()),
        103 => Ok(ctx.types.slice_type.as_object()),
        104 => Ok(ctx.types.super_type.as_object()),
        105 => Ok(ctx.types.traceback_type.as_object()),
        106 => Ok(ctx.types.tuple_type.as_object()),
        107 => Ok(ctx.types.type_type.as_object()),
        108 => Ok(ctx.types.str_type.as_object()),
        109 => Ok(ctx.types.wrapper_descriptor_type.as_object()),
        110 => Ok(ctx.types.zip_type.as_object()),
        111 => Ok(ctx.types.generic_alias_type.as_object()),
        112 => Ok(ctx.types.builtin_method_type.as_object()),
        113 => Ok(ctx.types.frozendict_type.as_object()),

        _ => Err(vm.new_system_error("Invalid constant ID passed to Py_GetConstantBorrowed")),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn Py_GetConstantBorrowed(constant_id: c_uint) -> *mut PyObject {
    with_vm(|vm| get_constant(vm, constant_id).map(PyObject::as_raw))
}

#[unsafe(no_mangle)]
pub extern "C" fn Py_GetConstant(constant_id: c_uint) -> *mut PyObject {
    with_vm(|vm| get_constant(vm, constant_id).map(ToOwned::to_owned))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetAttr(
    obj: *mut PyObject,
    name: *mut PyObject,
) -> *mut PyObject {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { name.assume_borrowed_and_cast::<PyStr>(vm) }?;
        obj.get_attr(name, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetAttrString(
    obj: *mut PyObject,
    attr_name: *const c_char,
) -> *mut PyObject {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { attr_name.try_as_str(vm) }?;
        obj.get_attr(name, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_ASCII(obj: *mut PyObject) -> *mut PyObject {
    with_vm(|vm| unsafe { obj.assume_borrowed() }.ascii(vm))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Bytes(obj: *mut PyObject) -> *mut PyObject {
    with_vm(|vm| unsafe { obj.assume_borrowed() }.to_owned().bytes(vm))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetOptionalAttr(
    obj: *mut PyObject,
    name: *mut PyObject,
    result: *mut *mut PyObject,
) -> c_int {
    with_vm(|vm| {
        unsafe {
            *result = core::ptr::null_mut();
        }
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { name.assume_borrowed_and_cast::<PyStr>(vm) }?;
        if let Some(attr) = vm.get_attribute_opt(obj, name)? {
            unsafe {
                *result = attr.into_raw().as_ptr();
            }
            Ok(true)
        } else {
            Ok(false)
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetOptionalAttrString(
    obj: *mut PyObject,
    attr_name: *const c_char,
    result: *mut *mut PyObject,
) -> c_int {
    with_vm(|vm| {
        unsafe {
            *result = core::ptr::null_mut();
        }
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { attr_name.try_as_str(vm) }?;
        if let Some(attr) = vm.get_attribute_opt(obj, name)? {
            unsafe {
                *result = attr.into_raw().as_ptr();
            }
            Ok(true)
        } else {
            Ok(false)
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_SetAttrString(
    obj: *mut PyObject,
    attr_name: *const c_char,
    value: *mut PyObject,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { attr_name.try_as_str(vm) }?;
        let value = unsafe { value.assume_borrowed() }.to_owned();
        obj.set_attr(name, value, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_SetAttr(
    obj: *mut PyObject,
    name: *mut PyObject,
    value: *mut PyObject,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { name.assume_borrowed_and_cast::<PyStr>(vm) }?;
        let value = unsafe { value.assume_borrowed() }.to_owned();
        obj.set_attr(name, value, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_DelAttr(obj: *mut PyObject, name: *mut PyObject) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { name.assume_borrowed_and_cast::<PyStr>(vm) }?;
        obj.del_attr(name, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_DelAttrString(
    obj: *mut PyObject,
    attr_name: *const c_char,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { attr_name.try_as_str(vm) }?;
        obj.del_attr(name, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericSetAttr(
    obj: *mut PyObject,
    name: *mut PyObject,
    value: *mut PyObject,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { name.assume_borrowed_and_cast::<PyStr>(vm) }?;
        let value = match unsafe { value.assume_borrowed_or_opt() } {
            Some(value) => PySetterValue::Assign(value.to_owned()),
            None => PySetterValue::Delete,
        };
        obj.generic_setattr(name, value, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HasAttrWithError(
    obj: *mut PyObject,
    attr_name: *mut PyObject,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { attr_name.assume_borrowed_and_cast::<PyStr>(vm) }?;
        obj.has_attr(name, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HasAttr(obj: *mut PyObject, attr_name: *mut PyObject) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = match unsafe { attr_name.assume_borrowed_and_cast::<PyStr>(vm) } {
            Ok(name) => name,
            Err(err) => {
                vm.run_unraisable(err, None, obj.to_owned());
                return false;
            }
        };

        match obj.has_attr(name, vm) {
            Ok(has_attr) => has_attr,
            Err(err) => {
                vm.run_unraisable(err, None, obj.to_owned());
                false
            }
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HasAttrString(
    obj: *mut PyObject,
    attr_name: *const c_char,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let Ok(name) = (unsafe { attr_name.try_as_str(vm) }) else {
            return false;
        };

        match obj.has_attr(name, vm) {
            Ok(has_attr) => has_attr,
            Err(err) => {
                vm.run_unraisable(err, None, obj.to_owned());
                false
            }
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HasAttrStringWithError(
    obj: *mut PyObject,
    attr_name: *const c_char,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { attr_name.try_as_str(vm) }?;
        obj.has_attr(name, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericGetAttr(
    obj: *mut PyObject,
    name: *mut PyObject,
) -> *mut PyObject {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let name = unsafe { name.assume_borrowed_and_cast::<PyStr>(vm) }?;
        obj.generic_getattr(name, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Repr(obj: *mut PyObject) -> *mut PyObject {
    with_vm(|vm| {
        unsafe { obj.assume_borrowed_or_opt() }
            .map_or_else(|| Ok(vm.ctx.new_str("<NULL>")), |obj| obj.repr(vm))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Str(obj: *mut PyObject) -> *mut PyObject {
    with_vm(|vm| {
        unsafe { obj.assume_borrowed_or_opt() }
            .map_or_else(|| Ok(vm.ctx.new_str("<NULL>")), |obj| obj.str(vm))
    })
}

#[inline]
fn parse_richcompare_op(vm: &VirtualMachine, op: c_int) -> PyResult<PyComparisonOp> {
    match op {
        0 => Ok(ComparisonOperator::Less),
        1 => Ok(ComparisonOperator::LessOrEqual),
        2 => Ok(ComparisonOperator::Equal),
        3 => Ok(ComparisonOperator::NotEqual),
        4 => Ok(ComparisonOperator::Greater),
        5 => Ok(ComparisonOperator::GreaterOrEqual),
        _ => Err(vm.new_system_error("invalid comparison operator")),
    }
    .map(Into::into)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_RichCompare(
    left: *mut PyObject,
    right: *mut PyObject,
    op: c_int,
) -> *mut PyObject {
    with_vm(|vm| {
        let left = unsafe { left.assume_borrowed() };
        let right = unsafe { right.assume_borrowed() };
        left.to_owned()
            .rich_compare(right.to_owned(), parse_richcompare_op(vm, op)?, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_RichCompareBool(
    left: *mut PyObject,
    right: *mut PyObject,
    op: c_int,
) -> c_int {
    with_vm(|vm| {
        let left = unsafe { left.assume_borrowed() };
        let right = unsafe { right.assume_borrowed() };
        left.rich_compare_bool(right, parse_richcompare_op(vm, op)?, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCallable_Check(obj: *mut PyObject) -> c_int {
    with_vm(|_vm| unsafe { obj.assume_borrowed_or_opt() }.is_some_and(PyObject::is_callable))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_ClearWeakRefs(obj: *mut PyObject) {
    with_vm(|_vm| unsafe { obj.assume_borrowed() }.clear_weak_refs())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Dir(obj: *mut PyObject) -> *mut PyObject {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed_or_opt() }.map(ToOwned::to_owned);
        vm.dir(obj)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_IsTrue(obj: *mut PyObject) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        obj.to_owned().is_true(vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Not(obj: *mut PyObject) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        obj.to_owned().not(vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Hash(obj: *mut PyObject) -> isize {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        obj.hash(vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HashNotImplemented(obj: *mut PyObject) -> isize {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        hash_not_implemented(obj, vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_SelfIter(obj: *mut PyObject) -> *mut PyObject {
    with_vm(|_vm| unsafe { obj.assume_borrowed() }.to_owned())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_Is(x: *mut PyObject, y: *mut PyObject) -> c_int {
    (x == y) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_IsNone(x: *mut PyObject) -> c_int {
    with_vm(|vm| vm.is_none(unsafe { x.assume_borrowed() }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_ReprEnter(obj: *mut PyObject) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let id = obj.get_id();
        let mut guards = vm.repr_guards.borrow_mut();
        if guards.contains(&id) {
            true
        } else {
            guards.insert(id);
            false
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_ReprLeave(obj: *mut PyObject) {
    with_vm(|vm| {
        vm.repr_guards
            .borrow_mut()
            .remove(&unsafe { obj.assume_borrowed() }.get_id());
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericGetDict(
    obj: *mut PyObject,
    _context: *mut c_void,
) -> *mut PyObject {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        object_get_dict(obj.to_owned(), vm)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericSetDict(
    obj: *mut PyObject,
    value: *mut PyObject,
    _context: *mut c_void,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let value = match unsafe { value.assume_borrowed_or_opt() } {
            Some(value) => PySetterValue::Assign(value.to_owned()),
            None => PySetterValue::Delete,
        };
        object_generic_set_dict(obj.to_owned(), value, vm)
    })
}

#[cfg(test)]
mod tests {
    use pyo3::class::basic::CompareOp;
    use pyo3::prelude::*;
    use pyo3::types::{PyBool, PyDict, PyInt};

    #[test]
    fn is_truthy() {
        Python::attach(|py| {
            assert!(!py.None().is_truthy(py).unwrap());
        })
    }

    #[test]
    fn is_none() {
        Python::attach(|py| {
            assert!(py.None().is_none(py));
        })
    }

    #[test]
    fn bool() {
        Python::attach(|py| {
            assert!(PyBool::new(py, true).is_truthy().unwrap());
            assert!(!PyBool::new(py, false).is_truthy().unwrap());
        })
    }

    #[test]
    fn repr() {
        Python::attach(|py| {
            let module = py.import("sys").unwrap();
            assert_eq!(module.repr().unwrap(), "<module 'sys' (built-in)>");
        })
    }

    #[test]
    fn obj_to_str() {
        Python::attach(|py| {
            let number = PyInt::new(py, 42);
            assert_eq!(number.str().unwrap(), "42");
        })
    }

    #[test]
    fn get_attr() {
        Python::attach(|py| {
            let sys = py.import("sys").unwrap();
            let implementation = sys
                .getattr("implementation")
                .unwrap()
                .getattr("name")
                .unwrap()
                .str()
                .unwrap();

            assert_eq!(implementation, "rustpython");
        })
    }

    #[test]
    fn callable_check() {
        Python::attach(|py| {
            let int_type = py.get_type::<PyInt>();
            assert!(int_type.is_callable());
            assert!(!PyInt::new(py, 42).is_callable());
        })
    }

    #[test]
    fn object_dir() {
        Python::attach(|py| {
            assert!(PyInt::new(py, 42).dir().unwrap().len() > 0);
        })
    }

    #[test]
    fn get_optional_attr() {
        Python::attach(|py| {
            let number = PyInt::new(py, 42);
            assert!(number.getattr_opt("real").unwrap().is_some());
            assert!(
                number
                    .getattr_opt("attribute_that_should_not_exist")
                    .unwrap()
                    .is_none()
            );
        })
    }

    #[test]
    fn rich_compare() {
        Python::attach(|py| {
            let lower = PyInt::new(py, 1);
            let upper = PyInt::new(py, 2);
            assert!(
                lower
                    .rich_compare(upper, CompareOp::Lt)
                    .unwrap()
                    .is_truthy()
                    .unwrap()
            );
        })
    }

    #[test]
    fn generic_get_dict() {
        Python::attach(|py| {
            let globals = PyDict::new(py);
            py.run(c"class MyClass: ...", None, Some(&globals)).unwrap();
            let my_class = globals.get_item("MyClass").unwrap().unwrap();
            let instance = my_class.call0().unwrap();
            instance.setattr("foo", 42).unwrap();
            let dict = unsafe {
                Bound::from_owned_ptr_or_err(
                    py,
                    pyo3::ffi::PyObject_GenericGetDict(instance.as_ptr(), core::ptr::null_mut()),
                )
            }
            .unwrap();
            assert!(dict.get_item("foo").is_ok());
        })
    }

    #[test]
    fn hasattr() {
        Python::attach(|py| {
            let x = 5i32.into_pyobject(py).unwrap();
            assert!(x.is_instance_of::<PyInt>());

            // spell-checker:ignore bbbbbbytes
            assert!(x.hasattr("to_bytes").unwrap());
            assert!(!x.hasattr("bbbbbbytes").unwrap());
        })
    }
}
