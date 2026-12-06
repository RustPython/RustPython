// spell-checker:ignore typevarobject funcobj

pub use typevar::*;

#[pymodule(sub, name = "_typing")]
pub(crate) mod typevar {
    use crate::{
        AsObject, Context, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult, VirtualMachine,
        builtins::{PyStr, PyTuple, PyTupleRef, PyType, PyTypeRef, make_union},
        common::{lock::PyMutex, wtf8::Wtf8Buf},
        function::{FromArgs, FuncArgs, OptionalArg, PosArgs, PyComparisonValue},
        object::{Traverse, TraverseFn},
        protocol::PyNumberMethods,
        stdlib::_typing::{call_typing_func_object, decl::const_evaluator_alloc},
        types::{AsNumber, Comparable, Constructor, Iterable, PyComparisonOp},
    };

    // Bind raw objects first: Clinic rejects the complete argument layout before
    // checking the name or invoking any variance flag's __bool__ method.
    // Keep unused raw fields alive in slot_new through __module__ setup too.
    #[derive(FromArgs)]
    struct TypeParameterArgs<Constraints: FromArgs = ()> {
        #[pyarg(any)]
        name: PyObjectRef,
        #[pyarg(flatten)]
        constraints: Constraints,
        #[pyarg(named, optional)]
        bound: OptionalArg,
        #[pyarg(named, optional)]
        default: OptionalArg,
        #[pyarg(named, optional)]
        covariant: OptionalArg,
        #[pyarg(named, optional)]
        contravariant: OptionalArg,
        #[pyarg(named, optional)]
        infer_variance: OptionalArg,
    }

    type TypeVarArgs = TypeParameterArgs<PosArgs>;

    struct Variance {
        covariant: bool,
        contravariant: bool,
        infer_variance: bool,
    }

    impl<Constraints: FromArgs> TypeParameterArgs<Constraints> {
        fn variance(&self, constructor: &str, vm: &VirtualMachine) -> PyResult<Variance> {
            if !self.name.downcastable::<PyStr>() {
                return Err(vm.new_type_error(format!(
                    "{constructor}() argument 'name' must be str, not {}",
                    self.name.class().name()
                )));
            }

            // Borrow the raw flags so their finalizers cannot run between the
            // conversions or before the constructor has finished using them.
            let truth = |value: &OptionalArg| match value {
                OptionalArg::Present(value) => value.try_to_bool(vm),
                OptionalArg::Missing => Ok(false),
            };
            let covariant = truth(&self.covariant)?;
            let contravariant = truth(&self.contravariant)?;
            let infer_variance = truth(&self.infer_variance)?;
            if covariant && contravariant {
                return Err(vm.new_value_error("Bivariant types are not supported."));
            }
            if infer_variance && (covariant || contravariant) {
                return Err(vm.new_value_error("Variance cannot be specified with infer_variance."));
            }
            Ok(Variance {
                covariant,
                contravariant,
                infer_variance,
            })
        }
    }

    fn type_check(arg: PyObjectRef, msg: &str, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        // Calling typing.py here leads to bootstrapping problems
        if vm.is_none(&arg) {
            return Ok(arg.class().to_owned().into());
        }
        let message_str: PyObjectRef = vm.ctx.new_str(msg).into();
        call_typing_func_object(vm, "_type_check", (arg, message_str))
    }

    fn variance_repr(
        name: &str,
        infer_variance: bool,
        covariant: bool,
        contravariant: bool,
    ) -> String {
        if infer_variance {
            return name.to_owned();
        }
        let prefix = if covariant {
            '+'
        } else if contravariant {
            '-'
        } else {
            '~'
        };
        format!("{prefix}{name}")
    }

    /// Get the module of the caller frame, similar to CPython's caller() function.
    /// Returns the module name or None if not found.
    ///
    /// Note: CPython's implementation (in typevarobject.c) gets the module from the
    /// frame's function object using PyFunction_GetModule(f->f_funcobj). However,
    /// RustPython's FrameObject doesn't store a reference to the function object, so we
    /// get the module name from the frame's globals dictionary instead.
    fn caller(vm: &VirtualMachine) -> Option<PyObjectRef> {
        let globals = crate::frame::current_globals()?;
        globals.get_item("__name__", vm).ok()
    }

    /// Set __module__ attribute for an object based on the caller's module.
    /// This follows CPython's behavior for TypeVar and similar objects.
    fn set_module_from_caller(obj: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
        // Note: CPython gets module from frame->f_funcobj, but RustPython's FrameObject
        // architecture is different - we use globals['__name__'] instead
        let module_value: PyObjectRef = if let Some(module_name) = caller(vm) {
            // Special handling for certain module names
            if let Ok(name_str) = module_name.str(vm)
                && let Some(name) = name_str.to_str()
                && (name == "builtins" || name.starts_with('<'))
            {
                return Ok(());
            }
            module_name
        } else {
            vm.ctx.none()
        };
        obj.set_attr("__module__", module_value, vm)?;
        Ok(())
    }

    #[pyattr]
    #[pyclass(name = "TypeVar", module = "typing", traverse = "manual")]
    #[derive(Debug)]
    pub struct TypeVar {
        #[pymember(name = "__name__")]
        name: PyObjectRef, // TODO PyStrRef?
        bound: PyMutex<PyObjectRef>,
        evaluate_bound: PyObjectRef,
        constraints: PyMutex<PyObjectRef>,
        evaluate_constraints: PyObjectRef,
        default_value: PyMutex<PyObjectRef>,
        evaluate_default: PyMutex<PyObjectRef>,
        #[pymember(name = "__covariant__")]
        covariant: bool,
        #[pymember(name = "__contravariant__")]
        contravariant: bool,
        #[pymember(name = "__infer_variance__")]
        infer_variance: bool,
    }

    impl PyPayload for TypeVar {
        // Preserve field destruction order; only cyclic GC needs selective clearing.
        const CLEAR_ON_DEALLOC: bool = false;

        #[inline]
        fn class(_ctx: &Context) -> &'static Py<PyType> {
            <Self as crate::class::StaticType>::static_type()
        }
    }

    // SAFETY: visit each owned reference once without cloning it.
    unsafe impl Traverse for TypeVar {
        fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
            self.name.traverse(tracer_fn);
            self.bound.traverse(tracer_fn);
            self.evaluate_bound.traverse(tracer_fn);
            self.constraints.traverse(tracer_fn);
            self.evaluate_constraints.traverse(tracer_fn);
            self.default_value.traverse(tracer_fn);
            self.evaluate_default.traverse(tracer_fn);
        }

        fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
            // Lazy evaluation can cache the parameter itself.
            for value in [
                &mut self.bound,
                &mut self.constraints,
                &mut self.default_value,
            ] {
                out.push(core::mem::replace(
                    value.get_mut(),
                    Context::genesis().none(),
                ));
            }
        }
    }

    #[pyclass(flags(HAS_DICT, HAS_WEAKREF), with(AsNumber, Constructor))]
    impl Py<TypeVar> {
        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<TypeVar>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(TypeVar::repr_str(zelf, vm)?))
        }

        #[pymethod]
        fn __mro_entries__(&self, _object: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("Cannot subclass an instance of TypeVar"))
        }

        #[pygetset]
        fn __constraints__(&self, vm: &VirtualMachine) -> PyResult {
            let mut constraints = self.constraints.lock();
            if !vm.is_none(&constraints) {
                return Ok(constraints.clone());
            }
            let r = if !vm.is_none(&self.evaluate_constraints) {
                *constraints = self.evaluate_constraints.call((1i32,), vm)?;
                constraints.clone()
            } else {
                vm.ctx.empty_tuple.clone().into()
            };
            Ok(r)
        }

        #[pygetset]
        fn __bound__(&self, vm: &VirtualMachine) -> PyResult {
            let mut bound = self.bound.lock();
            if !vm.is_none(&bound) {
                return Ok(bound.clone());
            }
            let r = if !vm.is_none(&self.evaluate_bound) {
                *bound = self.evaluate_bound.call((1i32,), vm)?;
                bound.clone()
            } else {
                vm.ctx.none()
            };
            Ok(r)
        }

        #[pygetset]
        fn __default__(&self, vm: &VirtualMachine) -> PyResult {
            {
                let default_value = self.default_value.lock();
                if !default_value.is(&vm.ctx.typing_no_default) {
                    return Ok(default_value.clone());
                }
            }
            let evaluator = self.evaluate_default.lock().clone();
            if !vm.is_none(&evaluator) {
                let result = evaluator.call((1i32,), vm)?;
                *self.default_value.lock() = result.clone();
                Ok(result)
            } else {
                Ok(vm.ctx.typing_no_default.clone().into())
            }
        }

        #[pygetset]
        fn evaluate_bound(&self, vm: &VirtualMachine) -> PyObjectRef {
            if !vm.is_none(&self.evaluate_bound) {
                return self.evaluate_bound.clone();
            }

            let bound = self.bound.lock();
            if !vm.is_none(&bound) {
                return const_evaluator_alloc(bound.clone(), vm);
            }

            vm.ctx.none()
        }

        #[pygetset]
        fn evaluate_constraints(&self, vm: &VirtualMachine) -> PyObjectRef {
            if !vm.is_none(&self.evaluate_constraints) {
                return self.evaluate_constraints.clone();
            }

            let constraints = self.constraints.lock();
            if !vm.is_none(&constraints) {
                return const_evaluator_alloc(constraints.clone(), vm);
            }

            vm.ctx.none()
        }

        #[pygetset]
        fn evaluate_default(&self, vm: &VirtualMachine) -> PyObjectRef {
            let evaluator = self.evaluate_default.lock().clone();
            if !vm.is_none(&evaluator) {
                return evaluator;
            }

            let default_value = self.default_value.lock().clone();
            if !default_value.is(&vm.ctx.typing_no_default) {
                return const_evaluator_alloc(default_value, vm);
            }

            vm.ctx.none()
        }

        #[pymethod]
        fn __typing_subst__(
            zelf: crate::PyRef<TypeVar>,
            arg: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult {
            let self_obj: PyObjectRef = zelf.into();
            call_typing_func_object(vm, "_typevar_subst", (self_obj, arg))
        }

        #[pymethod]
        fn __reduce__(&self) -> PyObjectRef {
            self.name.clone()
        }

        #[pymethod]
        fn has_default(&self, vm: &VirtualMachine) -> bool {
            if !vm.is_none(&self.evaluate_default.lock()) {
                return true;
            }
            let default_value = self.default_value.lock();
            // Check if default_value is not NoDefault
            !default_value.is(&vm.ctx.typing_no_default)
        }

        #[pymethod]
        fn __typing_prepare_subst__(
            zelf: crate::PyRef<TypeVar>,
            alias: PyObjectRef,
            args: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult {
            // Convert args to tuple if needed
            let args_tuple =
                if let Ok(tuple) = args.try_to_ref::<rustpython_vm::builtins::PyTuple>(vm) {
                    tuple
                } else {
                    return Ok(args);
                };

            // Get alias.__parameters__
            let parameters = alias.get_attr(identifier!(vm, __parameters__), vm)?;
            let params_tuple: PyTupleRef = parameters.try_into_value(vm)?;

            // Find our index in parameters
            let self_obj: PyObjectRef = zelf.to_owned().into();
            let param_index = params_tuple.as_slice().iter().position(|p| p.is(&self_obj));

            if let Some(index) = param_index {
                // Check if we have enough arguments
                if args_tuple.as_slice().len() <= index && zelf.has_default(vm) {
                    // Need to add default value
                    let mut new_args = args_tuple.as_slice().to_vec();

                    // Add default value at the correct position
                    while new_args.len() <= index {
                        // For the current parameter, add its default
                        if new_args.len() == index {
                            let default_val = zelf.__default__(vm)?;
                            new_args.push(default_val);
                        } else {
                            // This shouldn't happen in well-formed code
                            break;
                        }
                    }

                    return Ok(rustpython_vm::builtins::PyTuple::new_ref(new_args, &vm.ctx).into());
                }
            }

            // No changes needed
            Ok(args)
        }
    }

    impl TypeVar {
        #[inline(always)]
        fn repr_str(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<String> {
            let name = zelf.name.str_utf8(vm)?;
            Ok(variance_repr(
                name.as_str(),
                zelf.infer_variance,
                zelf.covariant,
                zelf.contravariant,
            ))
        }
    }

    impl AsNumber for TypeVar {
        fn as_number() -> &'static PyNumberMethods {
            static AS_NUMBER: PyNumberMethods = PyNumberMethods {
                or: Some(|a, b, vm| {
                    let args = PyTuple::new_ref(vec![a.to_owned(), b.to_owned()], &vm.ctx);
                    make_union(&args, vm)
                }),
                ..PyNumberMethods::NOT_IMPLEMENTED
            };
            &AS_NUMBER
        }
    }

    impl Constructor for TypeVar {
        type Args = FuncArgs;

        fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            let parameter: TypeVarArgs = args.bind_for(vm, "typevar")?;
            let Variance {
                covariant,
                contravariant,
                infer_variance,
            } = parameter.variance("typevar", vm)?;
            let constraints = parameter.constraints;

            // An explicit None is the same as an omitted bound. Check a real
            // bound before reporting constraint count or bound conflicts.
            let bound = match &parameter.bound {
                OptionalArg::Present(bound) if !vm.is_none(bound) => {
                    Some(type_check(bound.clone(), "Bound must be a type.", vm)?)
                }
                _ => None,
            };
            let constraints = match constraints.as_ref().len() {
                0 => vm.ctx.none(),
                1 => return Err(vm.new_type_error("A single constraint is not allowed")),
                _ if bound.is_some() => {
                    return Err(vm.new_type_error("Constraints cannot be combined with bound=..."));
                }
                _ => vm.ctx.new_tuple(constraints.into_vec()).into(),
            };
            let default_value = parameter
                .default
                .unwrap_or_else(|| vm.ctx.typing_no_default.clone().into());

            let typevar = Self {
                name: parameter.name,
                bound: PyMutex::new(bound.unwrap_or_else(|| vm.ctx.none())),
                evaluate_bound: vm.ctx.none(),
                constraints: PyMutex::new(constraints),
                evaluate_constraints: vm.ctx.none(),
                default_value: PyMutex::new(default_value),
                evaluate_default: PyMutex::new(vm.ctx.none()),
                covariant,
                contravariant,
                infer_variance,
            };

            let obj = typevar.into_ref_with_type(vm, cls)?;
            let obj_ref: PyObjectRef = obj.into();
            set_module_from_caller(&obj_ref, vm)?;
            Ok(obj_ref)
        }

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            unimplemented!("use slot_new")
        }
    }

    impl TypeVar {
        pub fn new(
            vm: &VirtualMachine,
            name: PyObjectRef,
            evaluate_bound: PyObjectRef,
            evaluate_constraints: PyObjectRef,
        ) -> Self {
            Self {
                name,
                bound: PyMutex::new(vm.ctx.none()),
                evaluate_bound,
                constraints: PyMutex::new(vm.ctx.none()),
                evaluate_constraints,
                default_value: PyMutex::new(vm.ctx.typing_no_default.clone().into()),
                evaluate_default: PyMutex::new(vm.ctx.none()),
                covariant: false,
                contravariant: false,
                infer_variance: true,
            }
        }
    }

    #[pyattr]
    #[pyclass(name = "ParamSpec", module = "typing", traverse = "manual")]
    #[derive(Debug)]
    pub struct ParamSpec {
        #[pymember(name = "__name__")]
        name: PyObjectRef,
        #[pymember(name = "__bound__")]
        bound: Option<PyObjectRef>,
        default_value: PyMutex<PyObjectRef>,
        evaluate_default: PyMutex<PyObjectRef>,
        #[pymember(name = "__covariant__")]
        covariant: bool,
        #[pymember(name = "__contravariant__")]
        contravariant: bool,
        #[pymember(name = "__infer_variance__")]
        infer_variance: bool,
    }

    impl PyPayload for ParamSpec {
        // Preserve field destruction order; only cyclic GC needs selective clearing.
        const CLEAR_ON_DEALLOC: bool = false;

        #[inline]
        fn class(_ctx: &Context) -> &'static Py<PyType> {
            <Self as crate::class::StaticType>::static_type()
        }
    }

    // SAFETY: visit each owned reference once without cloning it.
    unsafe impl Traverse for ParamSpec {
        fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
            self.name.traverse(tracer_fn);
            self.bound.traverse(tracer_fn);
            self.default_value.traverse(tracer_fn);
            self.evaluate_default.traverse(tracer_fn);
        }

        fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
            out.push(core::mem::replace(
                self.default_value.get_mut(),
                Context::genesis().none(),
            ));
        }
    }

    #[pyclass(flags(HAS_DICT, HAS_WEAKREF), with(AsNumber, Constructor))]
    impl Py<ParamSpec> {
        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<ParamSpec>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(ParamSpec::repr_str(zelf, vm)?))
        }

        #[pymethod]
        fn __mro_entries__(&self, _object: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("Cannot subclass an instance of ParamSpec"))
        }

        #[pygetset]
        fn args(zelf: crate::PyRef<ParamSpec>, vm: &VirtualMachine) -> PyObjectRef {
            let self_obj: PyObjectRef = zelf.into();
            let psa = ParamSpecArgs {
                __origin__: self_obj,
            };
            psa.into_ref(&vm.ctx).into()
        }

        #[pygetset]
        fn kwargs(zelf: crate::PyRef<ParamSpec>, vm: &VirtualMachine) -> PyObjectRef {
            let self_obj: PyObjectRef = zelf.into();
            let psk = ParamSpecKwargs {
                __origin__: self_obj,
            };
            psk.into_ref(&vm.ctx).into()
        }

        #[pygetset]
        fn __default__(&self, vm: &VirtualMachine) -> PyResult {
            {
                let default_value = self.default_value.lock();
                if !default_value.is(&vm.ctx.typing_no_default) {
                    return Ok(default_value.clone());
                }
            }
            let evaluator = self.evaluate_default.lock().clone();
            if !vm.is_none(&evaluator) {
                let result = evaluator.call((1i32,), vm)?;
                *self.default_value.lock() = result.clone();
                Ok(result)
            } else {
                Ok(vm.ctx.typing_no_default.clone().into())
            }
        }

        #[pygetset]
        fn evaluate_default(&self, vm: &VirtualMachine) -> PyObjectRef {
            let evaluator = self.evaluate_default.lock().clone();
            if !vm.is_none(&evaluator) {
                return evaluator;
            }

            let default_value = self.default_value.lock().clone();
            if !default_value.is(&vm.ctx.typing_no_default) {
                return const_evaluator_alloc(default_value, vm);
            }

            vm.ctx.none()
        }

        #[pymethod]
        fn __reduce__(&self) -> PyObjectRef {
            self.name.clone()
        }

        #[pymethod]
        fn has_default(&self, vm: &VirtualMachine) -> bool {
            if !vm.is_none(&self.evaluate_default.lock()) {
                return true;
            }
            !self.default_value.lock().is(&vm.ctx.typing_no_default)
        }

        #[pymethod]
        fn __typing_subst__(
            zelf: crate::PyRef<ParamSpec>,
            arg: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult {
            let self_obj: PyObjectRef = zelf.into();
            call_typing_func_object(vm, "_paramspec_subst", (self_obj, arg))
        }

        #[pymethod]
        fn __typing_prepare_subst__(
            zelf: crate::PyRef<ParamSpec>,
            alias: PyObjectRef,
            args: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult {
            let self_obj: PyObjectRef = zelf.into();
            call_typing_func_object(vm, "_paramspec_prepare_subst", (self_obj, alias, args))
        }
    }

    impl AsNumber for ParamSpec {
        fn as_number() -> &'static PyNumberMethods {
            static AS_NUMBER: PyNumberMethods = PyNumberMethods {
                or: Some(|a, b, vm| {
                    let args = PyTuple::new_ref(vec![a.to_owned(), b.to_owned()], &vm.ctx);
                    make_union(&args, vm)
                }),
                ..PyNumberMethods::NOT_IMPLEMENTED
            };
            &AS_NUMBER
        }
    }

    impl Constructor for ParamSpec {
        type Args = FuncArgs;

        fn slot_new(cls: PyTypeRef, args: Self::Args, vm: &VirtualMachine) -> PyResult {
            let args: TypeParameterArgs = args.bind_for(vm, "paramspec")?;
            let Variance {
                covariant,
                contravariant,
                infer_variance,
            } = args.variance("paramspec", vm)?;
            let default_value = args
                .default
                .unwrap_or_else(|| vm.ctx.typing_no_default.clone().into());

            let paramspec = Self {
                name: args.name,
                bound: args.bound.into_option(),
                default_value: PyMutex::new(default_value),
                evaluate_default: PyMutex::new(vm.ctx.none()),
                covariant,
                contravariant,
                infer_variance,
            };

            let obj = paramspec.into_ref_with_type(vm, cls)?;
            let obj_ref: PyObjectRef = obj.into();
            set_module_from_caller(&obj_ref, vm)?;
            Ok(obj_ref)
        }

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            unimplemented!("use slot_new")
        }
    }

    impl ParamSpec {
        #[inline(always)]
        fn repr_str(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<String> {
            let name = zelf.name.str_utf8(vm)?;
            Ok(variance_repr(
                name.as_str(),
                zelf.infer_variance,
                zelf.covariant,
                zelf.contravariant,
            ))
        }
    }

    impl ParamSpec {
        pub fn new(name: PyObjectRef, vm: &VirtualMachine) -> Self {
            Self {
                name,
                bound: None,
                default_value: PyMutex::new(vm.ctx.typing_no_default.clone().into()),
                evaluate_default: PyMutex::new(vm.ctx.none()),
                covariant: false,
                contravariant: false,
                infer_variance: true,
            }
        }
    }

    #[pyattr]
    #[pyclass(name = "TypeVarTuple", module = "typing", traverse = "manual")]
    #[derive(Debug)]
    pub struct TypeVarTuple {
        #[pymember(name = "__name__")]
        name: PyObjectRef,
        #[pymember(name = "__bound__")]
        bound: Option<PyObjectRef>,
        default_value: PyMutex<PyObjectRef>,
        evaluate_default: PyMutex<PyObjectRef>,
        #[pymember(name = "__covariant__")]
        covariant: bool,
        #[pymember(name = "__contravariant__")]
        contravariant: bool,
        #[pymember(name = "__infer_variance__")]
        infer_variance: bool,
    }

    impl PyPayload for TypeVarTuple {
        // Preserve field destruction order; only cyclic GC needs selective clearing.
        const CLEAR_ON_DEALLOC: bool = false;

        #[inline]
        fn class(_ctx: &Context) -> &'static Py<PyType> {
            <Self as crate::class::StaticType>::static_type()
        }
    }

    // SAFETY: visit each owned reference once without cloning it.
    unsafe impl Traverse for TypeVarTuple {
        fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
            self.name.traverse(tracer_fn);
            self.bound.traverse(tracer_fn);
            self.default_value.traverse(tracer_fn);
            self.evaluate_default.traverse(tracer_fn);
        }

        fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
            out.push(core::mem::replace(
                self.default_value.get_mut(),
                Context::genesis().none(),
            ));
        }
    }

    #[pyclass(flags(HAS_DICT, HAS_WEAKREF), with(Constructor, Iterable))]
    impl Py<TypeVarTuple> {
        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<TypeVarTuple>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(TypeVarTuple::repr_wtf8(zelf, vm)?))
        }

        #[pygetset]
        fn __default__(&self, vm: &VirtualMachine) -> PyResult {
            {
                let default_value = self.default_value.lock();
                if !default_value.is(&vm.ctx.typing_no_default) {
                    return Ok(default_value.clone());
                }
            }
            let evaluator = self.evaluate_default.lock().clone();
            if !vm.is_none(&evaluator) {
                let result = evaluator.call((1i32,), vm)?;
                *self.default_value.lock() = result.clone();
                Ok(result)
            } else {
                Ok(vm.ctx.typing_no_default.clone().into())
            }
        }

        #[pygetset]
        fn evaluate_default(&self, vm: &VirtualMachine) -> PyObjectRef {
            let evaluator = self.evaluate_default.lock().clone();
            if !vm.is_none(&evaluator) {
                return evaluator;
            }

            let default_value = self.default_value.lock().clone();
            if !default_value.is(&vm.ctx.typing_no_default) {
                return const_evaluator_alloc(default_value, vm);
            }

            vm.ctx.none()
        }

        #[pymethod]
        fn has_default(&self, vm: &VirtualMachine) -> bool {
            if !vm.is_none(&self.evaluate_default.lock()) {
                return true;
            }
            let default_value = self.default_value.lock();
            !default_value.is(&vm.ctx.typing_no_default)
        }

        #[pymethod]
        fn __reduce__(&self) -> PyObjectRef {
            self.name.clone()
        }

        #[pymethod]
        fn __mro_entries__(&self, _object: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("Cannot subclass an instance of TypeVarTuple"))
        }

        #[pymethod]
        fn __typing_subst__(&self, _arg: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("Substitution of bare TypeVarTuple is not supported"))
        }

        #[pymethod]
        fn __typing_prepare_subst__(
            zelf: crate::PyRef<TypeVarTuple>,
            alias: PyObjectRef,
            args: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult {
            let self_obj: PyObjectRef = zelf.into();
            call_typing_func_object(vm, "_typevartuple_prepare_subst", (self_obj, alias, args))
        }
    }

    impl Iterable for TypeVarTuple {
        fn iter(zelf: PyRef<Self>, vm: &VirtualMachine) -> PyResult {
            // When unpacking TypeVarTuple with *, return [Unpack[self]]
            // This is how CPython handles Generic[*Ts]
            let typing = vm.import("typing", 0)?;
            let unpack = typing.get_attr("Unpack", vm)?;
            let zelf_obj: PyObjectRef = zelf.into();
            let unpacked = vm.call_method(&unpack, "__getitem__", (zelf_obj,))?;
            let list = vm.ctx.new_list(vec![unpacked]);
            let list_obj: PyObjectRef = list.into();
            vm.call_method(&list_obj, "__iter__", ())
        }
    }

    impl Constructor for TypeVarTuple {
        type Args = FuncArgs;

        fn slot_new(cls: PyTypeRef, args: Self::Args, vm: &VirtualMachine) -> PyResult {
            let args: TypeParameterArgs = args.bind_for(vm, "typevartuple")?;
            let Variance {
                covariant,
                contravariant,
                infer_variance,
            } = args.variance("typevartuple", vm)?;
            let default_value = args
                .default
                .unwrap_or_else(|| vm.ctx.typing_no_default.clone().into());

            let typevartuple = Self {
                name: args.name,
                bound: args.bound.into_option(),
                default_value: PyMutex::new(default_value),
                evaluate_default: PyMutex::new(vm.ctx.none()),
                covariant,
                contravariant,
                infer_variance,
            };

            let obj = typevartuple.into_ref_with_type(vm, cls)?;
            let obj_ref: PyObjectRef = obj.into();
            set_module_from_caller(&obj_ref, vm)?;
            Ok(obj_ref)
        }

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            unimplemented!("use slot_new")
        }
    }

    impl TypeVarTuple {
        #[inline(always)]
        fn repr_wtf8(zelf: &crate::Py<Self>, _vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
            let name = zelf
                .name
                .downcast_ref::<crate::builtins::PyStr>()
                .expect("TypeVarTuple name must be a string");
            let prefix = if zelf.infer_variance {
                ""
            } else if zelf.covariant {
                "+"
            } else if zelf.contravariant {
                "-"
            } else {
                "~"
            };
            let mut result = Wtf8Buf::from(prefix);
            result.push_wtf8(name.as_wtf8());
            Ok(result)
        }
    }

    impl TypeVarTuple {
        pub fn new(name: PyObjectRef, vm: &VirtualMachine) -> Self {
            Self {
                name,
                bound: None,
                default_value: PyMutex::new(vm.ctx.typing_no_default.clone().into()),
                evaluate_default: PyMutex::new(vm.ctx.none()),
                covariant: false,
                contravariant: false,
                infer_variance: true,
            }
        }
    }

    #[pyattr]
    #[pyclass(name = "ParamSpecArgs", module = "typing", unhashable = true, traverse)]
    #[derive(Debug, PyPayload)]
    pub struct ParamSpecArgs {
        #[pymember]
        __origin__: PyObjectRef,
    }

    #[pyclass(with(Constructor, Comparable), flags(HAS_WEAKREF))]
    impl Py<ParamSpecArgs> {
        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<ParamSpecArgs>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(ParamSpecArgs::repr_str(zelf, vm)?))
        }

        #[pymethod]
        fn __mro_entries__(&self, _object: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("Cannot subclass an instance of ParamSpecArgs"))
        }
    }

    impl Constructor for ParamSpecArgs {
        type Args = (PyObjectRef,);

        fn py_new(_cls: &Py<PyType>, args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            let origin = args.0;
            Ok(Self { __origin__: origin })
        }
    }

    impl ParamSpecArgs {
        #[inline(always)]
        fn repr_str(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<String> {
            // A ParamSpec origin is named; anything else is shown by its repr,
            // which carries the recursion guard a Rust `{:?}` walk does not.
            if let Some(param_spec) = zelf.__origin__.downcast_ref::<ParamSpec>() {
                return Ok(format!("{}.args", param_spec.name.str_utf8(vm)?));
            }
            Ok(format!("{}.args", zelf.__origin__.repr(vm)?))
        }
    }

    impl Comparable for ParamSpecArgs {
        fn cmp(
            zelf: &crate::Py<Self>,
            other: &PyObject,
            op: PyComparisonOp,
            vm: &VirtualMachine,
        ) -> PyResult<PyComparisonValue> {
            op.eq_only(|| {
                if other.class().is(zelf.class())
                    && let Some(other_args) = other.downcast_ref::<Self>()
                {
                    let eq = zelf.__origin__.rich_compare_bool(
                        &other_args.__origin__,
                        PyComparisonOp::Eq,
                        vm,
                    )?;
                    return Ok(PyComparisonValue::Implemented(eq));
                }
                Ok(PyComparisonValue::NotImplemented)
            })
        }
    }

    #[pyattr]
    #[pyclass(
        name = "ParamSpecKwargs",
        module = "typing",
        unhashable = true,
        traverse
    )]
    #[derive(Debug, PyPayload)]
    pub struct ParamSpecKwargs {
        #[pymember]
        __origin__: PyObjectRef,
    }

    #[pyclass(with(Constructor, Comparable), flags(HAS_WEAKREF))]
    impl Py<ParamSpecKwargs> {
        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<ParamSpecKwargs>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(ParamSpecKwargs::repr_str(zelf, vm)?))
        }

        #[pymethod]
        fn __mro_entries__(&self, _object: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("Cannot subclass an instance of ParamSpecKwargs"))
        }
    }

    impl Constructor for ParamSpecKwargs {
        type Args = (PyObjectRef,);

        fn py_new(_cls: &Py<PyType>, args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            let origin = args.0;
            Ok(Self { __origin__: origin })
        }
    }

    impl ParamSpecKwargs {
        #[inline(always)]
        fn repr_str(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<String> {
            // A ParamSpec origin is named; anything else is shown by its repr,
            // which carries the recursion guard a Rust `{:?}` walk does not.
            if let Some(param_spec) = zelf.__origin__.downcast_ref::<ParamSpec>() {
                return Ok(format!("{}.kwargs", param_spec.name.str_utf8(vm)?));
            }
            Ok(format!("{}.kwargs", zelf.__origin__.repr(vm)?))
        }
    }

    impl Comparable for ParamSpecKwargs {
        fn cmp(
            zelf: &crate::Py<Self>,
            other: &PyObject,
            op: PyComparisonOp,
            vm: &VirtualMachine,
        ) -> PyResult<PyComparisonValue> {
            op.eq_only(|| {
                if other.class().is(zelf.class())
                    && let Some(other_kwargs) = other.downcast_ref::<Self>()
                {
                    let eq = zelf.__origin__.rich_compare_bool(
                        &other_kwargs.__origin__,
                        PyComparisonOp::Eq,
                        vm,
                    )?;
                    return Ok(PyComparisonValue::Implemented(eq));
                }
                Ok(PyComparisonValue::NotImplemented)
            })
        }
    }

    /// Helper function to call typing module functions with cls as first argument
    /// Similar to CPython's call_typing_args_kwargs
    fn call_typing_args_kwargs(
        name: &'static str,
        cls: PyTypeRef,
        args: FuncArgs,
        vm: &VirtualMachine,
    ) -> PyResult {
        let typing = vm.import("typing", 0)?;
        let func = typing.get_attr(name, vm)?;

        // Prepare arguments: (cls, *args)
        let mut call_args = vec![cls.into()];
        call_args.extend(args.args);

        // Call with prepared args and original kwargs
        let func_args = FuncArgs {
            args: call_args,
            kwargs: args.kwargs,
        };

        func.call(func_args, vm)
    }

    #[pyattr]
    #[pyclass(name = "Generic", module = "typing")]
    #[derive(Debug, PyPayload)]
    pub struct Generic;

    #[pyclass(flags(BASETYPE, HEAPTYPE))]
    impl Generic {
        #[pyattr]
        fn __slots__(ctx: &Context) -> PyTupleRef {
            ctx.empty_tuple.clone()
        }

        #[pyclassmethod]
        fn __class_getitem__(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            call_typing_args_kwargs("_generic_class_getitem", cls, args, vm)
        }

        #[pyclassmethod]
        fn __init_subclass__(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            call_typing_args_kwargs("_generic_init_subclass", cls, args, vm)
        }
    }

    /// Sets the default value for a type parameter, equivalent to CPython's _Py_set_typeparam_default
    /// This is used by the CALL_INTRINSIC_2 SetTypeparamDefault instruction
    pub fn set_typeparam_default(
        type_param: PyObjectRef,
        evaluate_default: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult {
        // Inner function to handle common pattern of setting evaluate_default
        fn try_set_default<T>(
            obj: &PyObject,
            evaluate_default: &PyObject,
            get_field: impl FnOnce(&T) -> &PyMutex<PyObjectRef>,
        ) -> bool
        where
            T: PyPayload,
        {
            if let Some(typed_obj) = obj.downcast_ref::<T>() {
                *get_field(typed_obj).lock() = evaluate_default.to_owned();
                true
            } else {
                false
            }
        }

        // Try each type parameter type
        if try_set_default::<TypeVar>(&type_param, &evaluate_default, |tv| &tv.evaluate_default)
            || try_set_default::<ParamSpec>(&type_param, &evaluate_default, |ps| {
                &ps.evaluate_default
            })
            || try_set_default::<TypeVarTuple>(&type_param, &evaluate_default, |tvt| {
                &tvt.evaluate_default
            })
        {
            Ok(type_param)
        } else {
            Err(vm.new_type_error(format!(
                "Expected a type param, got {}",
                type_param.class().name()
            )))
        }
    }
}
