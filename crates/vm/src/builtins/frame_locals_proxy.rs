//! The `FrameLocalsProxy` type returned by `frame.f_locals` for optimized
//! (function) frames and for unoptimized frames that currently have PEP 709
//! hidden comprehension locals. Implements PEP 667 write-through semantics on
//! top of the frame's fast-local slots and an extra-locals side dict.

use super::{PyDict, PyDictRef, PyType};
use crate::{
    AsObject, Context, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult, VirtualMachine,
    atomic_func,
    class::{PyClassDef, PyClassImpl},
    frame::FrameObjectRef,
    function::{Either, FuncArgs, OptionalArg, PyArithmeticValue, PyComparisonValue},
    object::{Traverse, TraverseFn},
    protocol::{PyIterReturn, PyMappingMethods, PyNumberMethods, PySequenceMethods},
    recursion::ReprGuard,
    types::{AsMapping, AsNumber, AsSequence, Comparable, Constructor, Iterable, PyComparisonOp},
};
use rustpython_common::lock::LazyLock;
use rustpython_common::wtf8::Wtf8Buf;

/// FrameLocalsProxy($frame)
/// --
///
/// Create a write-through view of the locals dictionary for a frame.
///
///   frame
///     the frame object to wrap.
#[pyclass(
    module = false,
    name = "FrameLocalsProxy",
    unhashable = true,
    traverse = "manual"
)]
#[derive(Debug)]
pub struct FrameLocalsProxy {
    frame: FrameObjectRef,
}

unsafe impl Traverse for FrameLocalsProxy {
    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        self.frame.traverse(tracer_fn);
    }
}

impl PyPayload for FrameLocalsProxy {
    #[inline]
    fn class(ctx: &Context) -> &'static Py<PyType> {
        ctx.types.frame_locals_proxy_type
    }
}

impl FrameLocalsProxy {
    pub(crate) fn new(frame: FrameObjectRef) -> Self {
        Self { frame }
    }

    fn snapshot(&self, vm: &VirtualMachine) -> PyResult<PyDictRef> {
        self.frame.framelocalsproxy_snapshot(vm)
    }

    fn items_vec(&self, vm: &VirtualMachine) -> PyResult<Vec<(PyObjectRef, PyObjectRef)>> {
        self.frame.framelocalsproxy_items(vm)
    }

    fn keys_vec(&self, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        Ok(self
            .items_vec(vm)?
            .into_iter()
            .map(|(key, _)| key)
            .collect())
    }
}

impl Constructor for FrameLocalsProxy {
    type Args = FuncArgs;

    fn py_new(_cls: &Py<PyType>, args: Self::Args, vm: &VirtualMachine) -> PyResult<Self> {
        if args.args.len() != 1 {
            return Err(vm.new_arity_type_error(Self::NAME, 1..=1, args.args.len()));
        }
        if !args.kwargs.is_empty() {
            return Err(vm.new_type_error("FrameLocalsProxy() takes no keyword arguments"));
        }
        let mut args = args.args;
        let frame: FrameObjectRef = args
            .pop()
            .unwrap()
            .downcast()
            .map_err(|_| vm.new_type_error("FrameLocalsProxy expected a frame"))?;
        Ok(Self::new(frame))
    }
}

impl FrameLocalsProxy {
    fn __getitem__(&self, key: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        self.frame.framelocalsproxy_getitem(key, vm)
    }

    fn __setitem__(
        &self,
        key: PyObjectRef,
        value: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        self.frame.framelocalsproxy_setitem(&key, value, vm)
    }

    fn __delitem__(&self, key: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        self.frame.framelocalsproxy_delitem(key, vm)
    }

    fn __contains__(&self, key: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
        self.frame.framelocalsproxy_contains(&key, vm)
    }

    fn __len__(&self, vm: &VirtualMachine) -> PyResult<usize> {
        Ok(self.items_vec(vm)?.len())
    }

    fn update_from(&self, other: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
        if other.downcast_ref::<PyDict>().is_none() && other.downcast_ref::<Self>().is_none() {
            return Err(
                vm.new_type_error("update() argument must be dict or another FrameLocalsProxy")
            );
        }
        let set = |key: &PyObject| {
            let value = other.get_item(key, vm)?;
            self.frame.framelocalsproxy_setitem(key, value, vm)
        };
        // PyMapping_Keys returns a snapshot of the keys of an exact dict.
        // Keep those keys alive until all lookups and frame writes finish.
        if let Some(dict) = other.downcast_ref_if_exact::<PyDict>(vm) {
            let keys = dict.keys_vec();
            for key in &keys {
                set(key)?;
            }
            return Ok(());
        }
        // Materialize a subclass's keys() output before fetching values.
        // The generic mapping helper retains an exact list as-is.
        let keys = other.mapping_unchecked().keys(vm)?.get_iter(vm)?;
        while let PyIterReturn::Return(key) = keys.next(vm)? {
            set(&key)?;
        }
        Ok(())
    }

    fn __ior__(zelf: PyRef<Self>, other: &PyObject, vm: &VirtualMachine) -> PyResult {
        if other.downcast_ref::<PyDict>().is_none() && other.downcast_ref::<Self>().is_none() {
            return Ok(vm.ctx.not_implemented());
        }
        zelf.update_from(other, vm)?;
        Ok(zelf.into())
    }

    fn __or__(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        if other.downcast_ref::<PyDict>().is_none() && other.downcast_ref::<Self>().is_none() {
            return Ok(vm.ctx.not_implemented());
        }
        let result = self.snapshot(vm)?;
        if let Some(dict) = other.downcast_ref::<PyDict>() {
            // PyDict_Update reads a dict subclass's stored entries directly;
            // it does not dispatch to overridden mapping methods.
            result.merge_dict(dict, true, vm)?;
        } else {
            result.merge_object(other, vm)?;
        }
        Ok(result.into())
    }

    fn __ror__(&self, other: &PyObject, vm: &VirtualMachine) -> PyResult {
        let Some(other) = other.downcast_ref::<PyDict>() else {
            return Ok(vm.ctx.not_implemented());
        };
        let result = other.copy().into_ref(&vm.ctx);
        result.merge_object(self.snapshot(vm)?.into(), vm)?;
        Ok(result.into())
    }
}

impl Comparable for FrameLocalsProxy {
    fn slot_richcompare(
        zelf: &PyObject,
        other: &PyObject,
        op: PyComparisonOp,
        vm: &VirtualMachine,
    ) -> PyResult<Either<PyObjectRef, PyComparisonValue>> {
        let zelf = zelf.downcast_ref::<Self>().ok_or_else(|| {
            vm.new_type_error(format!(
                "unexpected payload for {}",
                op.method_name(&vm.ctx).as_str()
            ))
        })?;
        if let Some(other) = other.downcast_ref::<Self>() {
            return op
                .eq_only(|| Ok(PyComparisonValue::Implemented(zelf.frame.is(&other.frame))))
                .map(Either::B);
        }
        if other.downcastable::<PyDict>() {
            // CPython compares a fresh dict to the other operand using the
            // original operation, preserving any reflected result as-is.
            let snapshot: PyObjectRef = zelf.snapshot(vm)?.into();
            return snapshot
                .rich_compare(other.to_owned(), op, vm)
                .map(Either::A);
        }
        Ok(Either::B(PyComparisonValue::NotImplemented))
    }

    fn cmp(
        zelf: &Py<Self>,
        other: &PyObject,
        op: PyComparisonOp,
        vm: &VirtualMachine,
    ) -> PyResult<PyComparisonValue> {
        match Self::slot_richcompare(zelf.as_object(), other, op, vm)? {
            Either::A(value) => PyArithmeticValue::from_object(vm, value)
                .map(|value| value.try_to_bool(vm))
                .transpose(),
            Either::B(value) => Ok(value),
        }
    }
}

#[pyclass(
    with(Constructor, AsMapping, AsSequence, AsNumber, Comparable, Iterable),
    flags(IMMUTABLETYPE)
)]
impl Py<FrameLocalsProxy> {
    #[pymethod]
    #[inline]
    fn __repr__(
        zelf: &::rustpython_vm::PyObject,
        vm: &::rustpython_vm::VirtualMachine,
    ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
        let zelf = zelf
            .downcast_ref::<FrameLocalsProxy>()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
        Ok(vm.ctx.new_str(FrameLocalsProxy::repr_wtf8(zelf, vm)?))
    }

    #[pymethod]
    fn keys(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        Ok(vm.ctx.new_list(self.keys_vec(vm)?).into())
    }

    #[pymethod]
    fn values(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        let values = self
            .items_vec(vm)?
            .into_iter()
            .map(|(_, value)| value)
            .collect();
        Ok(vm.ctx.new_list(values).into())
    }

    #[pymethod]
    fn items(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        let items = self
            .items_vec(vm)?
            .into_iter()
            .map(|(k, v)| vm.ctx.new_tuple(vec![k, v]).into())
            .collect();
        Ok(vm.ctx.new_list(items).into())
    }

    #[pymethod]
    fn get(&self, key: PyObjectRef, default: OptionalArg, vm: &VirtualMachine) -> PyResult {
        match self.frame.framelocalsproxy_getitem(key, vm) {
            Ok(value) => Ok(value),
            Err(e) if e.fast_isinstance(vm.ctx.exceptions.key_error) => {
                Ok(default.unwrap_or_none(vm))
            }
            Err(e) => Err(e),
        }
    }

    #[pymethod]
    fn pop(&self, key: PyObjectRef, default: OptionalArg, vm: &VirtualMachine) -> PyResult {
        self.frame
            .framelocalsproxy_pop(key, default.into_option(), vm)
    }

    #[pymethod]
    fn setdefault(&self, key: PyObjectRef, default: OptionalArg, vm: &VirtualMachine) -> PyResult {
        self.frame
            .framelocalsproxy_setdefault(&key, default.unwrap_or_none(vm), vm)
    }

    #[pymethod]
    fn copy(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        Ok(self.snapshot(vm)?.into())
    }

    #[pymethod]
    fn update(&self, args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
        if !args.kwargs.is_empty() {
            return Err(vm.new_type_error("FrameLocalsProxy.update() takes no keyword arguments"));
        }
        if args.args.len() != 1 {
            return Err(vm.new_type_error(format!(
                "FrameLocalsProxy.update() takes exactly one argument ({} given)",
                args.args.len()
            )));
        }
        self.update_from(&args.args[0], vm)
    }

    #[pymethod]
    fn __reversed__(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        let mut keys = self.keys_vec(vm)?;
        keys.reverse();
        Ok(vm.ctx.new_list(keys).into())
    }

    #[pymethod]
    fn __reduce__(&self, vm: &VirtualMachine) -> PyResult {
        Err(vm.new_type_error("cannot pickle 'FrameLocalsProxy' object"))
    }

    #[pymethod]
    fn __reduce_ex__(&self, _protocol: OptionalArg, vm: &VirtualMachine) -> PyResult {
        Err(vm.new_type_error("cannot pickle 'FrameLocalsProxy' object"))
    }
}

impl AsMapping for FrameLocalsProxy {
    fn as_mapping() -> &'static PyMappingMethods {
        static AS_MAPPING: LazyLock<PyMappingMethods> = LazyLock::new(|| PyMappingMethods {
            length: atomic_func!(
                |mapping, vm| FrameLocalsProxy::mapping_downcast(mapping).__len__(vm)
            ),
            subscript: atomic_func!(|mapping, needle, vm| {
                FrameLocalsProxy::mapping_downcast(mapping).__getitem__(needle.to_owned(), vm)
            }),
            ass_subscript: atomic_func!(|mapping, needle, value, vm| {
                let zelf = FrameLocalsProxy::mapping_downcast(mapping);
                match value {
                    Some(value) => zelf.__setitem__(needle.to_owned(), value, vm),
                    None => zelf.__delitem__(needle.to_owned(), vm),
                }
            }),
        });
        &AS_MAPPING
    }
}

impl AsSequence for FrameLocalsProxy {
    fn as_sequence() -> &'static PySequenceMethods {
        static AS_SEQUENCE: LazyLock<PySequenceMethods> = LazyLock::new(|| PySequenceMethods {
            contains: atomic_func!(|seq, target, vm| {
                FrameLocalsProxy::sequence_downcast(seq).__contains__(target.to_owned(), vm)
            }),
            ..PySequenceMethods::NOT_IMPLEMENTED
        });
        &AS_SEQUENCE
    }
}

impl AsNumber for FrameLocalsProxy {
    fn as_number() -> &'static PyNumberMethods {
        static AS_NUMBER: PyNumberMethods = PyNumberMethods {
            or: Some(|a, b, vm| {
                if let Some(proxy) = a.downcast_ref::<FrameLocalsProxy>() {
                    proxy.__or__(b.to_owned(), vm)
                } else if let Some(proxy) = b.downcast_ref::<FrameLocalsProxy>() {
                    proxy.__ror__(a, vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            inplace_or: Some(|a, b, vm| {
                let proxy = a
                    .to_owned()
                    .downcast::<FrameLocalsProxy>()
                    .map_err(|_| vm.new_type_error("expected FrameLocalsProxy"))?;
                FrameLocalsProxy::__ior__(proxy, b, vm)
            }),
            ..PyNumberMethods::NOT_IMPLEMENTED
        };
        &AS_NUMBER
    }
}

impl Iterable for FrameLocalsProxy {
    fn iter(zelf: PyRef<Self>, vm: &VirtualMachine) -> PyResult {
        let keys = vm.ctx.new_list(zelf.keys_vec(vm)?);
        keys.as_object().to_owned().get_iter(vm).map(Into::into)
    }
}

impl FrameLocalsProxy {
    fn repr_wtf8(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
        if let Some(_guard) = ReprGuard::enter(vm, zelf.as_object()) {
            let dict = zelf.snapshot(vm)?;
            Ok(dict.as_object().repr(vm)?.as_wtf8().to_owned())
        } else {
            Ok(Wtf8Buf::from("{...}"))
        }
    }
}

pub(crate) fn init(context: &'static Context) {
    FrameLocalsProxy::extend_class(context, context.types.frame_locals_proxy_type);
}
