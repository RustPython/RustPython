pub(crate) use _js::{PyJsValue, PyPromise};

#[pymodule]
mod _js {
    use crate::{
        convert,
        vm_class::{WASMVirtualMachine, stored_vm_from_wasm},
        weak_vm,
    };
    use core::{cell, fmt, future};
    use js_sys::{Array, Object, Promise, Reflect};
    use rustpython_vm::{
        Py, PyObjectRef, PyPayload, PyRef, PyResult, TryFromObject, VirtualMachine,
        builtins::{PyBaseExceptionRef, PyFloat, PyStrRef, PyType, PyTypeRef},
        convert::{IntoObject, ToPyObject},
        function::{ArgCallable, OptionalArg, PosArgs},
        protocol::PyIterReturn,
        types::{IterNext, SelfIter},
    };
    use wasm_bindgen::{JsCast, closure::Closure, prelude::*};
    use wasm_bindgen_futures::{JsFuture, future_to_promise};

    #[wasm_bindgen(inline_js = "
    export function has_prop(target, prop) { return prop in Object(target); }
    export function get_prop(target, prop) { return target[prop]; }
    export function set_prop(target, prop, value) { target[prop] = value; }
    export function type_of(a) { return typeof a; }
    export function instance_of(lhs, rhs) { return lhs instanceof rhs; }
    export function call_func(func, args) { return func(...args); }
    export function call_method(obj, method, args) { return obj[method](...args) }
    export function wrap_closure(closure) {
        return function pyfunction(...args) {
            closure(this, args)
        }
    }
    ")]
    extern "C" {
        #[wasm_bindgen(catch)]
        fn has_prop(target: &JsValue, prop: &JsValue) -> Result<bool, JsValue>;

        #[wasm_bindgen(catch)]
        fn get_prop(target: &JsValue, prop: &JsValue) -> Result<JsValue, JsValue>;

        #[wasm_bindgen(catch)]
        fn set_prop(target: &JsValue, prop: &JsValue, value: &JsValue) -> Result<(), JsValue>;

        #[wasm_bindgen]
        fn type_of(a: &JsValue) -> String;

        #[wasm_bindgen(catch)]
        fn instance_of(lhs: &JsValue, rhs: &JsValue) -> Result<bool, JsValue>;

        #[wasm_bindgen(catch)]
        fn call_func(func: &JsValue, args: &Array) -> Result<JsValue, JsValue>;

        #[wasm_bindgen(catch)]
        fn call_method(obj: &JsValue, method: &JsValue, args: &Array) -> Result<JsValue, JsValue>;

        #[wasm_bindgen]
        fn wrap_closure(closure: &JsValue) -> JsValue;
    }

    #[pyattr]
    #[pyclass(module = "_js", name = "JSValue")]
    #[derive(Debug, PyPayload)]
    pub(crate) struct PyJsValue {
        pub(crate) value: JsValue,
    }

    type PyJsValueRef = PyRef<PyJsValue>;

    impl AsRef<JsValue> for PyJsValue {
        fn as_ref(&self) -> &JsValue {
            &self.value
        }
    }

    enum JsProperty {
        Str(PyStrRef),
        Js(PyJsValueRef),
    }

    impl TryFromObject for JsProperty {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            PyStrRef::try_from_object(vm, obj.clone())
                .map(Self::Str)
                .or_else(|_| PyJsValueRef::try_from_object(vm, obj).map(Self::Js))
        }
    }

    impl JsProperty {
        fn into_js_value(self) -> JsValue {
            match self {
                Self::Str(s) => s.expect_str().into(),
                Self::Js(value) => value.value.clone(),
            }
        }
    }

    #[pyclass]
    impl PyJsValue {
        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<PyJsValue>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(PyJsValue::repr_str(zelf, vm)?))
        }

        #[inline]
        pub(crate) fn new(value: impl Into<JsValue>) -> Self {
            let value = value.into();
            Self { value }
        }

        #[pymethod]
        fn null(_zelf: &Py<Self>) -> Self {
            Self::new(JsValue::NULL)
        }

        #[pymethod]
        fn undefined(_zelf: &Py<Self>) -> Self {
            Self::new(JsValue::UNDEFINED)
        }

        #[pymethod]
        fn new_from_str(_zelf: &Py<Self>, s: PyStrRef) -> Self {
            Self::new(s.expect_str())
        }

        #[pymethod]
        fn new_from_float(_zelf: &Py<Self>, n: PyRef<PyFloat>) -> Self {
            Self::new(n.to_f64())
        }

        #[pymethod]
        fn new_closure(
            _zelf: &Py<Self>,
            obj: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<JsClosure> {
            JsClosure::new(obj, false, vm)
        }

        #[pymethod]
        fn new_closure_once(
            _zelf: &Py<Self>,
            obj: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<JsClosure> {
            JsClosure::new(obj, true, vm)
        }

        #[pymethod]
        fn new_object(
            _zelf: &Py<Self>,
            opts: NewObjectOptions,
            vm: &VirtualMachine,
        ) -> PyResult<Self> {
            let value = if let Some(proto) = opts.prototype {
                if let Some(proto) = proto.value.dyn_ref::<Object>() {
                    Object::create(proto)
                } else if proto.value.is_null() {
                    Object::create(proto.value.unchecked_ref())
                } else {
                    return Err(vm.new_value_error("prototype must be an Object or null"));
                }
            } else {
                Object::new()
            };

            Ok(Self::new(value))
        }

        #[pymethod]
        fn has_prop(zelf: &Py<Self>, name: JsProperty, vm: &VirtualMachine) -> PyResult<bool> {
            has_prop(&zelf.value, &name.into_js_value()).map_err(|err| new_js_error(vm, err))
        }

        #[pymethod]
        fn get_prop(zelf: &Py<Self>, name: JsProperty, vm: &VirtualMachine) -> PyResult<Self> {
            let name = &name.into_js_value();
            if has_prop(&zelf.value, name).map_err(|err| new_js_error(vm, err))? {
                get_prop(&zelf.value, name)
                    .map(Self::new)
                    .map_err(|err| new_js_error(vm, err))
            } else {
                Err(vm.new_attribute_error(format!("No attribute {name:?} on JS value")))
            }
        }

        #[pymethod]
        fn set_prop(
            zelf: &Py<Self>,
            name: JsProperty,
            value: PyJsValueRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            set_prop(&zelf.value, &name.into_js_value(), &value.value)
                .map_err(|err| new_js_error(vm, err))
        }

        #[pymethod]
        fn call(
            zelf: &Py<Self>,
            args: PosArgs<PyJsValueRef>,
            opts: CallOptions,
            vm: &VirtualMachine,
        ) -> PyResult<Self> {
            let func = zelf
                .value
                .dyn_ref::<js_sys::Function>()
                .ok_or_else(|| vm.new_type_error("JS value is not callable"))?;
            let js_args = args.iter().map(|x| -> &Self { x }).collect::<Array>();
            let res = match opts.this {
                Some(this) => Reflect::apply(func, &this.value, &js_args),
                None => call_func(func, &js_args),
            };
            res.map(Self::new).map_err(|err| new_js_error(vm, err))
        }

        #[pymethod]
        fn call_method(
            zelf: &Py<Self>,
            name: JsProperty,
            args: PosArgs<PyJsValueRef>,
            vm: &VirtualMachine,
        ) -> PyResult<Self> {
            let js_args = args.iter().map(|x| -> &Self { x }).collect::<Array>();
            call_method(&zelf.value, &name.into_js_value(), &js_args)
                .map(Self::new)
                .map_err(|err| new_js_error(vm, err))
        }

        #[pymethod]
        fn construct(
            zelf: &Py<Self>,
            args: PosArgs<PyJsValueRef>,
            opts: NewObjectOptions,
            vm: &VirtualMachine,
        ) -> PyResult<Self> {
            let ctor = zelf
                .value
                .dyn_ref::<js_sys::Function>()
                .ok_or_else(|| vm.new_type_error("JS value is not callable"))?;
            let proto = opts
                .prototype
                .as_ref()
                .and_then(|proto| proto.value.dyn_ref::<js_sys::Function>());
            let js_args = args.iter().map(|x| -> &Self { x }).collect::<Array>();
            let constructed_result = if let Some(proto) = proto {
                Reflect::construct_with_new_target(ctor, &js_args, proto)
            } else {
                Reflect::construct(ctor, &js_args)
            };

            constructed_result
                .map(Self::new)
                .map_err(|err| new_js_error(vm, err))
        }

        #[pymethod]
        fn as_str(zelf: &Py<Self>) -> Option<String> {
            zelf.value.as_string()
        }

        #[pymethod]
        fn as_float(zelf: &Py<Self>) -> Option<f64> {
            zelf.value.as_f64()
        }

        #[pymethod]
        fn as_bool(zelf: &Py<Self>) -> Option<bool> {
            zelf.value.as_bool()
        }

        #[pymethod(name = "typeof")]
        fn type_of(zelf: &Py<Self>) -> String {
            type_of(&zelf.value)
        }

        // Checks that `typeof self == "object" && self !== null`. Use instead
        // of `value.typeof() == "object"`
        #[pymethod]
        fn is_object(zelf: &Py<Self>) -> bool {
            zelf.value.is_object()
        }

        #[pymethod]
        fn instanceof(zelf: &Py<Self>, rhs: PyJsValueRef, vm: &VirtualMachine) -> PyResult<bool> {
            instance_of(&zelf.value, &rhs.value).map_err(|err| new_js_error(vm, err))
        }
    }

    impl PyJsValue {
        #[inline]
        fn repr_str(zelf: &Py<Self>, _vm: &VirtualMachine) -> PyResult<String> {
            Ok(format!("{:?}", zelf.value))
        }
    }

    #[derive(FromArgs)]
    struct CallOptions {
        #[pyarg(named, default)]
        this: Option<PyJsValueRef>,
    }

    #[derive(FromArgs)]
    struct NewObjectOptions {
        #[pyarg(named, default)]
        prototype: Option<PyJsValueRef>,
    }

    type ClosureType = Closure<dyn FnMut(JsValue, Box<[JsValue]>) -> Result<JsValue, JsValue>>;

    #[pyattr]
    #[pyclass(module = "_js", name = "JSClosure")]
    #[derive(PyPayload)]
    struct JsClosure {
        closure: cell::RefCell<Option<(ClosureType, PyJsValueRef)>>,
        destroyed: cell::Cell<bool>,
        detached: cell::Cell<bool>,
    }

    impl fmt::Debug for JsClosure {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.pad("JsClosure")
        }
    }

    #[pyclass]
    impl JsClosure {
        fn new(obj: PyObjectRef, once: bool, vm: &VirtualMachine) -> PyResult<Self> {
            let wasm_vm = WASMVirtualMachine {
                id: vm.wasm_id.clone().unwrap(),
            };
            let weak_py_obj = wasm_vm.push_held_rc(obj).unwrap()?;
            let f = move |this: JsValue, args: Box<[JsValue]>| {
                let py_obj = match wasm_vm.assert_valid() {
                    Ok(_) => weak_py_obj
                        .upgrade()
                        .expect("weak_py_obj to be valid if VM is valid"),
                    Err(err) => {
                        return Err(err);
                    }
                };
                stored_vm_from_wasm(&wasm_vm).interp.enter(move |vm| {
                    let mut pyargs = vec![PyJsValue::new(this).into_pyobject(vm)];
                    pyargs.extend(
                        Vec::from(args)
                            .into_iter()
                            .map(|arg| PyJsValue::new(arg).into_pyobject(vm)),
                    );
                    let res = py_obj.call(pyargs, vm);
                    convert::pyresult_to_js_result(vm, res)
                })
            };
            let closure: ClosureType = if once {
                Closure::wrap(Box::new(f))
            } else {
                Closure::once(Box::new(f))
            };
            let wrapped = PyJsValue::new(wrap_closure(closure.as_ref())).into_ref(&vm.ctx);
            Ok(Self {
                closure: Some((closure, wrapped)).into(),
                destroyed: false.into(),
                detached: false.into(),
            })
        }

        #[pygetset]
        fn value(zelf: &Py<Self>) -> Option<PyJsValueRef> {
            zelf.closure
                .borrow()
                .as_ref()
                .map(|(_, js_val)| js_val.clone())
        }

        #[pygetset]
        fn destroyed(zelf: &Py<Self>) -> bool {
            zelf.destroyed.get()
        }

        #[pygetset]
        fn detached(zelf: &Py<Self>) -> bool {
            zelf.detached.get()
        }

        #[pymethod]
        fn destroy(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<()> {
            let (closure, _) = zelf.closure.replace(None).ok_or_else(|| {
                vm.new_value_error("can't destroy closure has already been destroyed or detached")
            })?;
            drop(closure);
            zelf.destroyed.set(true);
            Ok(())
        }

        #[pymethod]
        fn detach(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyJsValueRef> {
            let (closure, js_val) = zelf.closure.replace(None).ok_or_else(|| {
                vm.new_value_error("can't detach closure has already been detached or destroyed")
            })?;
            closure.forget();
            zelf.detached.set(true);
            Ok(js_val)
        }
    }

    #[pyattr]
    #[pyclass(module = "_js", name = "Promise")]
    #[derive(Debug, Clone, PyPayload)]
    pub(crate) struct PyPromise {
        value: PromiseKind,
    }

    #[derive(Debug, Clone)]
    enum PromiseKind {
        Js(Promise),
        PyProm { then: PyObjectRef },
        PyResolved(PyObjectRef),
        PyRejected(PyBaseExceptionRef),
    }

    #[derive(FromArgs)]
    struct ThenArgs {
        #[pyarg(positional, optional)]
        on_fulfill: Option<ArgCallable>,
        #[pyarg(positional, optional)]
        on_reject: Option<ArgCallable>,
    }

    #[derive(FromArgs)]
    struct CatchArgs {
        #[pyarg(positional, optional)]
        on_reject: Option<ArgCallable>,
    }

    #[pyclass]
    impl PyPromise {
        pub(crate) fn new(value: Promise) -> Self {
            Self {
                value: PromiseKind::Js(value),
            }
        }

        pub(crate) fn from_future<F>(future: F) -> Self
        where
            F: future::Future<Output = Result<JsValue, JsValue>> + 'static,
        {
            Self::new(future_to_promise(future))
        }

        pub(crate) fn as_js(&self, vm: &VirtualMachine) -> Promise {
            match &self.value {
                PromiseKind::Js(prom) => prom.clone(),
                PromiseKind::PyProm { then } => Promise::new(&mut |js_resolve, js_reject| {
                    let resolve = move |res: PyObjectRef, vm: &VirtualMachine| {
                        let _ = js_resolve.call1(&JsValue::UNDEFINED, &convert::py_to_js(vm, res));
                    };
                    let reject = move |err: PyBaseExceptionRef, vm: &VirtualMachine| {
                        let _ = js_reject
                            .call1(&JsValue::UNDEFINED, &convert::py_err_to_js_err(vm, &err));
                    };
                    let _ = then.call(
                        (
                            vm.new_function("resolve", resolve),
                            vm.new_function("reject", reject),
                        ),
                        vm,
                    );
                }),
                PromiseKind::PyResolved(obj) => {
                    Promise::resolve(&convert::py_to_js(vm, obj.clone()))
                }
                PromiseKind::PyRejected(err) => {
                    Promise::reject(&convert::py_err_to_js_err(vm, err))
                }
            }
        }

        fn cast(obj: PyObjectRef, vm: &VirtualMachine) -> PyResult<Self> {
            let then = vm.get_attribute_opt(&obj, "then")?;
            let value = if let Some(then) = then.filter(|obj| obj.is_callable()) {
                PromiseKind::PyProm { then }
            } else {
                PromiseKind::PyResolved(obj)
            };
            Ok(Self { value })
        }

        fn cast_result(res: PyResult, vm: &VirtualMachine) -> PyResult<Self> {
            match res {
                Ok(res) => Self::cast(res, vm),
                Err(e) => Ok(Self {
                    value: PromiseKind::PyRejected(e),
                }),
            }
        }

        #[pyclassmethod]
        fn resolve(cls: PyTypeRef, obj: PyObjectRef, vm: &VirtualMachine) -> PyResult<PyRef<Self>> {
            Self::cast(obj, vm)?.into_ref_with_type(vm, cls)
        }

        #[pyclassmethod]
        fn reject(
            cls: PyTypeRef,
            err: PyBaseExceptionRef,
            vm: &VirtualMachine,
        ) -> PyResult<PyRef<Self>> {
            Self {
                value: PromiseKind::PyRejected(err),
            }
            .into_ref_with_type(vm, cls)
        }

        #[pymethod]
        fn then(zelf: &Py<Self>, args: ThenArgs, vm: &VirtualMachine) -> PyResult<Self> {
            let ThenArgs {
                on_fulfill,
                on_reject,
            } = args;
            if on_fulfill.is_none() && on_reject.is_none() {
                return Ok(<Self as Clone>::clone(zelf));
            }
            match &zelf.value {
                PromiseKind::Js(prom) => {
                    let weak_vm = weak_vm(vm);
                    let prom = JsFuture::from(prom.clone());

                    let ret_future = async move {
                        let stored_vm = &weak_vm
                            .upgrade()
                            .expect("that the vm is valid when the promise resolves");
                        let res = prom.await;
                        match res {
                            Ok(val) => match on_fulfill {
                                Some(on_fulfill) => stored_vm.interp.enter(move |vm| {
                                    let val = convert::js_to_py(vm, val);
                                    let res = on_fulfill.invoke((val,), vm);
                                    convert::pyresult_to_js_result(vm, res)
                                }),
                                None => Ok(val),
                            },
                            Err(err) => match on_reject {
                                Some(on_reject) => stored_vm.interp.enter(move |vm| {
                                    let err = new_js_error(vm, err);
                                    let res = on_reject.invoke((err,), vm);
                                    convert::pyresult_to_js_result(vm, res)
                                }),
                                None => Err(err),
                            },
                        }
                    };

                    Ok(Self::from_future(ret_future))
                }
                PromiseKind::PyProm { then } => Self::cast_result(
                    then.call(
                        (
                            on_fulfill.map(IntoObject::into_object),
                            on_reject.map(IntoObject::into_object),
                        ),
                        vm,
                    ),
                    vm,
                ),
                PromiseKind::PyResolved(res) => match on_fulfill {
                    Some(resolve) => Self::cast_result(resolve.invoke((res.clone(),), vm), vm),
                    None => Ok(<Self as Clone>::clone(zelf)),
                },
                PromiseKind::PyRejected(err) => match on_reject {
                    Some(reject) => Self::cast_result(reject.invoke((err.clone(),), vm), vm),
                    None => Ok(<Self as Clone>::clone(zelf)),
                },
            }
        }

        #[pymethod]
        fn catch(zelf: &Py<Self>, args: CatchArgs, vm: &VirtualMachine) -> PyResult<Self> {
            Self::then(
                zelf,
                ThenArgs {
                    on_fulfill: None,
                    on_reject: args.on_reject,
                },
                vm,
            )
        }

        #[pymethod]
        fn __await__(zelf: PyRef<Self>) -> AwaitPromise {
            AwaitPromise {
                obj: Some(zelf.into()).into(),
            }
        }
    }

    #[pyclass(no_attr, module = "_js", name = "AwaitPromise")]
    #[derive(PyPayload)]
    struct AwaitPromise {
        obj: cell::Cell<Option<PyObjectRef>>,
    }

    impl fmt::Debug for AwaitPromise {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("AwaitPromise").finish()
        }
    }

    #[pyclass(with(IterNext))]
    impl AwaitPromise {
        #[pymethod]
        fn send(
            zelf: &Py<Self>,
            val: Option<PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyResult<PyIterReturn> {
            match zelf.obj.take() {
                Some(prom) => {
                    if val.is_some() {
                        Err(vm.new_type_error("can't send non-None value to an AwaitPromise"))
                    } else {
                        Ok(PyIterReturn::Return(prom))
                    }
                }
                None => Ok(PyIterReturn::StopIteration(val)),
            }
        }

        #[pymethod]
        fn throw(
            _zelf: &Py<Self>,
            exc_type: PyObjectRef,
            exc_val: OptionalArg,
            exc_tb: OptionalArg,
            vm: &VirtualMachine,
        ) -> PyResult {
            let err = vm.normalize_exception(
                exc_type,
                exc_val.unwrap_or_none(vm),
                exc_tb.unwrap_or_none(vm),
            )?;
            Err(err)
        }
    }

    impl SelfIter for AwaitPromise {}

    impl IterNext for AwaitPromise {
        fn next(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            Self::send(zelf, None, vm)
        }
    }

    fn new_js_error(vm: &VirtualMachine, err: JsValue) -> PyBaseExceptionRef {
        vm.new_exception(
            vm.class("_js", "JSError"),
            vec![PyJsValue::new(err).to_pyobject(vm)],
        )
    }

    #[pyattr(name = "JSError", once)]
    fn js_error(vm: &VirtualMachine) -> PyTypeRef {
        let ctx = &vm.ctx;
        let js_error = PyRef::leak(
            PyType::new_simple_heap("JSError", vm.ctx.exceptions.exception_type, ctx).unwrap(),
        );
        extend_class!(ctx, js_error, {
            "value" => ctx.new_readonly_getset("value", js_error, |exc: PyBaseExceptionRef| exc.get_arg(0)),
        });
        js_error.to_owned()
    }
}

pub(crate) use _js::module_def;
