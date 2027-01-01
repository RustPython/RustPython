use crate::{
    AsObject, Py, PyObject, PyObjectRef, PyResult, TryFromObject, VirtualMachine,
    builtins::{
        PyBaseExceptionRef, PyCode, PyDict, PyDictRef, PyFunction, PyStrInterned, bool_, float, int,
    },
    bytecode::CodeFlags,
    common::atomic::{Ordering::Relaxed, Radium},
    convert::ToPyObject,
    function::FuncArgs,
};
use num_traits::ToPrimitive;
use rustpython_jit::{
    AbiValue, Args, Bailout, CompiledCode, JitArgumentError, JitType, Outcome, Resumed, StackValue,
};

#[derive(Debug, thiserror::Error)]
pub(super) enum ArgsError {
    #[error("wrong number of arguments passed")]
    WrongNumberOfArgs,
    #[error("argument passed multiple times")]
    ArgPassedMultipleTimes,
    #[error("not a keyword argument")]
    NotAKeywordArg,
    #[error("not all arguments passed")]
    NotAllArgsPassed,
    #[error("integer can't fit into a machine integer")]
    IntOverflow,
    #[error("type can't be used in a jit function")]
    NonJitType,
    #[error("{0}")]
    JitError(#[from] JitArgumentError),
}

impl ToPyObject for AbiValue {
    fn to_pyobject(self, vm: &VirtualMachine) -> PyObjectRef {
        match self {
            Self::Int(i) => i.to_pyobject(vm),
            Self::Float(f) => f.to_pyobject(vm),
            Self::Bool(b) => b.to_pyobject(vm),
            _ => unimplemented!(),
        }
    }
}

pub(super) fn new_jit_error(msg: String, vm: &VirtualMachine) -> PyBaseExceptionRef {
    let jit_error = vm.ctx.exceptions.jit_error.to_owned();
    vm.new_exception_msg(jit_error, msg.into())
}

fn get_jit_arg_type(dict: &Py<PyDict>, name: &str, vm: &VirtualMachine) -> PyResult<JitType> {
    if let Some(value) = dict.get_item_opt(name, vm)? {
        if value.is(vm.ctx.types.int_type) {
            Ok(JitType::Int)
        } else if value.is(vm.ctx.types.float_type) {
            Ok(JitType::Float)
        } else if value.is(vm.ctx.types.bool_type) {
            Ok(JitType::Bool)
        } else {
            Err(new_jit_error(
                "Jit requires argument to be either int, float or bool".to_owned(),
                vm,
            ))
        }
    } else {
        Err(new_jit_error(
            format!("argument {name} needs annotation"),
            vm,
        ))
    }
}

pub(super) fn get_jit_arg_types(
    func: &Py<PyFunction>,
    vm: &VirtualMachine,
) -> PyResult<Vec<JitType>> {
    let code: &Py<PyCode> = &func.code;
    let arg_names = code.arg_names();

    if code
        .flags
        .intersects(CodeFlags::VARARGS | CodeFlags::VARKEYWORDS)
    {
        return Err(new_jit_error(
            "Can't jit functions with variable number of arguments".to_owned(),
            vm,
        ));
    }

    if arg_names.args.is_empty() && arg_names.kwonlyargs.is_empty() {
        return Ok(Vec::new());
    }

    let func_obj: PyObjectRef = func.as_ref().to_owned();
    let annotations = func_obj.get_attr("__annotations__", vm)?;
    if vm.is_none(&annotations) {
        Err(new_jit_error(
            "Jitting function requires arguments to have annotations".to_owned(),
            vm,
        ))
    } else if let Ok(dict) = PyDictRef::try_from_object(vm, annotations) {
        let mut arg_types = Vec::new();

        for arg in arg_names.args {
            arg_types.push(get_jit_arg_type(&dict, arg.as_str(), vm)?);
        }

        for arg in arg_names.kwonlyargs {
            arg_types.push(get_jit_arg_type(&dict, arg.as_str(), vm)?);
        }

        Ok(arg_types)
    } else {
        Err(vm.new_type_error("Function annotations aren't a dict"))
    }
}

pub(super) fn jit_ret_type(
    func: &Py<PyFunction>,
    vm: &VirtualMachine,
) -> PyResult<Option<JitType>> {
    let func_obj: PyObjectRef = func.as_ref().to_owned();
    let annotations = func_obj.get_attr("__annotations__", vm)?;
    if vm.is_none(&annotations) {
        Err(new_jit_error(
            "Jitting function requires return type to have annotations".to_owned(),
            vm,
        ))
    } else if let Ok(dict) = PyDictRef::try_from_object(vm, annotations) {
        if dict.contains_key("return", vm) {
            get_jit_arg_type(&dict, "return", vm).map_or(Ok(None), |t| Ok(Some(t)))
        } else {
            Ok(None)
        }
    } else {
        Err(vm.new_type_error("Function annotations aren't a dict"))
    }
}

fn get_jit_value(vm: &VirtualMachine, obj: &PyObject) -> Result<AbiValue, ArgsError> {
    // This does exact type checks as subclasses of int/float can't be passed to jitted functions
    let cls = obj.class();
    if cls.is(vm.ctx.types.int_type) {
        int::get_value(obj)
            .to_i64()
            .map(AbiValue::Int)
            .ok_or(ArgsError::IntOverflow)
    } else if cls.is(vm.ctx.types.float_type) {
        Ok(AbiValue::Float(
            obj.downcast_ref::<float::PyFloat>().unwrap().to_f64(),
        ))
    } else if cls.is(vm.ctx.types.bool_type) {
        Ok(AbiValue::Bool(bool_::get_value(obj)))
    } else {
        Err(ArgsError::NonJitType)
    }
}

/// Like `fill_locals_from_args` but to populate arguments for calling a jit function.
/// This also doesn't do full error handling but instead return None if anything is wrong. In
/// that case it falls back to the executing the bytecode version which will call
/// `fill_locals_from_args` which will raise the actual exception if needed.
///
/// `code` is the bytecode that `jitted_code` was compiled from. The function's
/// code can already be another one, if a different thread has replaced it.
#[cfg(feature = "jit")]
pub(crate) fn get_jit_args<'a>(
    func: &Py<PyFunction>,
    code: &Py<PyCode>,
    func_args: &FuncArgs,
    jitted_code: &'a CompiledCode,
    vm: &VirtualMachine,
) -> Result<Args<'a>, ArgsError> {
    let mut jit_args = jitted_code.args_builder();

    let arg_names = code.arg_names();
    let arg_count = code.arg_count;
    let posonlyarg_count = code.posonlyarg_count;

    let nargs = func_args.args.len();
    if nargs > arg_count as usize || nargs < posonlyarg_count as usize {
        return Err(ArgsError::WrongNumberOfArgs);
    }

    // Add positional arguments
    for (i, args) in func_args.args.iter().enumerate() {
        jit_args.set(i, get_jit_value(vm, args)?)?;
    }

    // Handle keyword arguments
    for (name, value) in &func_args.kwargs {
        let arg_pos =
            |args: &[&PyStrInterned], name: &str| args.iter().position(|arg| arg.as_str() == name);
        // Parameter names are plain identifiers, so a non-UTF-8 (surrogate) key
        // can never match one.
        let name = name.as_str().map_err(|_| ArgsError::NotAKeywordArg)?;
        if let Some(arg_idx) = arg_pos(arg_names.args, name) {
            if jit_args.is_set(arg_idx) {
                return Err(ArgsError::ArgPassedMultipleTimes);
            }
            jit_args.set(arg_idx, get_jit_value(vm, value)?)?;
        } else if let Some(kwarg_idx) = arg_pos(arg_names.kwonlyargs, name) {
            let arg_idx = kwarg_idx + arg_count as usize;
            if jit_args.is_set(arg_idx) {
                return Err(ArgsError::ArgPassedMultipleTimes);
            }
            jit_args.set(arg_idx, get_jit_value(vm, value)?)?;
        } else {
            return Err(ArgsError::NotAKeywordArg);
        }
    }

    let (defaults, kwdefaults) = func.defaults_and_kwdefaults.lock().clone();

    // fill in positional defaults
    if let Some(defaults) = defaults {
        for (i, default) in defaults.as_slice().iter().enumerate() {
            let arg_idx = i + arg_count as usize - defaults.as_slice().len();
            if !jit_args.is_set(arg_idx) {
                jit_args.set(arg_idx, get_jit_value(vm, default)?)?;
            }
        }
    }

    // fill in keyword only defaults
    if let Some(kw_only_defaults) = kwdefaults {
        for (i, name) in arg_names.kwonlyargs.iter().enumerate() {
            let arg_idx = i + arg_count as usize;
            if !jit_args.is_set(arg_idx) {
                let default = kw_only_defaults
                    .get_item(&**name, vm)
                    .map_err(|_| ArgsError::NotAllArgsPassed)
                    .and_then(|obj| get_jit_value(vm, &obj))?;
                jit_args.set(arg_idx, default)?;
            }
        }
    }

    jit_args.into_args().ok_or(ArgsError::NotAllArgsPassed)
}

/// Run the compiled code of `func`, and finish in the interpreter what it can't
/// handle. `code` is the bytecode it was compiled from.
pub(super) fn invoke(
    func: &Py<PyFunction>,
    code: &Py<PyCode>,
    jitted_code: &CompiledCode,
    args: &Args<'_>,
    vm: &VirtualMachine,
) -> PyResult {
    // The outcome of a recursive call that its compiled caller couldn't take.
    // That caller bails out next, so there is never more than one.
    let mut pending = None;
    let outcome = args.invoke(&mut |bailout| {
        let result = resume(func, code, bailout, pending.take(), vm);
        // The callee can have changed what the next recursive call has to run, or
        // have started to trace calls. Compiled code always calls itself, without
        // any events, so its callers can't continue then.
        if calls_itself(func, code, vm)
            && !is_observed(vm)
            && let Ok(value) = &result
            && let Some(value) = get_jit_result(vm, value)
            && jitted_code.returns(value.as_ref())
        {
            return Resumed::Value(value);
        }
        pending = Some(result);
        Resumed::MustBail
    });
    match outcome {
        Outcome::Returned(value) => Ok(value.to_pyobject(vm)),
        Outcome::Bailed(bailout) => resume(func, code, bailout, pending, vm),
    }
}

/// Whether Python code is notified of calls or other events, by `sys.settrace`,
/// `sys.setprofile` or `sys.monitoring`. Compiled code doesn't send events, and after
/// a bailout only those of the rest of the function would be sent.
///
/// Used before compiled code is run, and by `invoke` before it is continued.
pub(super) fn is_observed(vm: &VirtualMachine) -> bool {
    vm.use_tracing.get() || vm.state.monitoring_events.load() != 0
}

/// Whether a recursive call in `code` still runs `code`: the function's name has to
/// refer to `func`, and `func` has to have that code.
///
/// Used by `invoke` after the interpreter ran Python code, which can change both.
fn calls_itself(func: &Py<PyFunction>, code: &Py<PyCode>, vm: &VirtualMachine) -> bool {
    // Compiled code only calls the global with the name of its code. If the lookup
    // fails, the interpreter repeats it and raises the exception.
    let global = func.globals.get_item_opt(code.obj_name, vm);
    matches!(global, Ok(Some(global)) if global.is(func)) && func.code.is(code)
}

/// Continue in the interpreter where the compiled code of `func` stopped.
/// `callee_result` is the outcome of the call it stopped after, if any.
///
/// Used by `invoke` for the outermost call and for recursive ones.
fn resume(
    func: &Py<PyFunction>,
    code: &Py<PyCode>,
    bailout: Bailout,
    callee_result: Option<PyResult>,
    vm: &VirtualMachine,
) -> PyResult {
    info!(
        "jit: function `{}` continues in the interpreter at instruction {}",
        code.obj_name, bailout.lasti
    );
    func.run_in_new_frame(code, None, vm, |iframe| {
        let fastlocals = iframe.localsplus.fastlocals_mut();
        for (idx, value) in bailout.locals {
            fastlocals[idx] = Some(value.to_pyobject(vm));
        }
        for value in bailout.stack_values {
            match value {
                StackValue::Null => iframe.localsplus.push_null(),
                value => iframe
                    .localsplus
                    .push_stack(stack_value_to_pyobject(func, value, vm)),
            }
        }
        Radium::store(&iframe.lasti, bailout.lasti, Relaxed);
        vm.resume_frame_fast(iframe, callee_result)
    })
}

/// The Python object for an entry of the value stack that compiled code stored.
/// `func` is the function it belongs to, which can be on its own stack.
///
/// Used by `resume` to fill the stack of the new frame. It handles `Null`
/// itself, because that isn't an object.
fn stack_value_to_pyobject(
    func: &Py<PyFunction>,
    value: StackValue,
    vm: &VirtualMachine,
) -> PyObjectRef {
    match value {
        StackValue::Value(value) => value.to_pyobject(vm),
        StackValue::None => vm.ctx.none(),
        StackValue::Function => func.to_owned().into(),
        StackValue::Tuple(elements) => vm
            .ctx
            .new_tuple(
                elements
                    .into_iter()
                    .map(|element| stack_value_to_pyobject(func, element, vm))
                    .collect(),
            )
            .into(),
        value => unreachable!("{value:?} is not an object"),
    }
}

/// `obj` as a result of compiled code, or `None` if it can't be one.
///
/// Used by `invoke` to hand the result of a callee that the interpreter finished
/// back to its compiled caller.
fn get_jit_result(vm: &VirtualMachine, obj: &PyObject) -> Option<Option<AbiValue>> {
    if vm.is_none(obj) {
        Some(None)
    } else {
        get_jit_value(vm, obj).ok().map(Some)
    }
}
