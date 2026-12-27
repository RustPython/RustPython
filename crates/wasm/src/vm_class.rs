use crate::{
    browser_module,
    convert::{self, PyResultExt},
    js_module, wasm_builtins,
};
use alloc::rc::{Rc, Weak};
use core::{
    cell::{Cell, RefCell},
    ops::Deref,
};
use js_sys::{Object, TypeError};
use ruff_text_size::Ranged;
use rustpython_vm::{
    Interpreter, Py, PyObjectRef, PyRef, PyResult, Settings, VirtualMachine,
    builtins::{PyStr, PyWeak},
    bytecode::CodeFlags,
    common::rc::PyRc,
    compiler::{self, Mode},
    function::ArgMapping,
    scope::Scope,
    vm::VmCompileError,
};
use std::collections::HashMap;
use wasm_bindgen::prelude::*;

pub(crate) struct StoredVirtualMachine {
    pub interp: Interpreter,
    pub scope: Scope,
    /// you can put a Rc in here, keep it as a Weak, and it'll be held only for
    /// as long as the StoredVM is alive
    held_objects: RefCell<Vec<PyObjectRef>>,
    future_features: RefCell<CodeFlags>,
    /// Whether `VMStore::destroy` took it out of the store.
    destroyed: Cell<bool>,
}

fn compile_err_to_js(vm: &VirtualMachine, err: VmCompileError) -> JsValue {
    match err {
        VmCompileError::Compile(err) => convert::syntax_err(err).into(),
        err => convert::py_err_to_js_err(vm, &err.into_pyexception(vm, None)),
    }
}

fn statement_chunks(source: &str, future_features: CodeFlags) -> Option<Vec<&str>> {
    let parser_options = compiler::parser::ParseOptions::from(compiler::parser::Mode::Module);
    let prepared = compiler::prepare_barry_as_flufl_source(
        source,
        parser_options.clone(),
        future_features.contains(CodeFlags::FUTURE_BARRY_AS_BDFL),
    );
    let module = compiler::parser::parse(prepared.source(), parser_options)
        .ok()?
        .into_syntax()
        .expect_module();
    module
        .body
        .iter()
        .map(|stmt| {
            let range = stmt.range();
            source.get(range.start().to_usize()..range.end().to_usize())
        })
        .collect()
}

#[pymodule]
mod _window {
    use super::{js_module, wasm_builtins};
    use rustpython_vm::{Py, PyPayload, PyResult, VirtualMachine, builtins::PyModule};

    #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
    pub(crate) fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        __module_exec(vm, module);
        extend_module!(vm, module, {
            "window" => js_module::PyJsValue::new(wasm_builtins::window()).into_ref(&vm.ctx),
        });
        Ok(())
    }
}

impl StoredVirtualMachine {
    fn new(id: String, inject_browser_module: bool) -> Self {
        let mut settings = Settings::default();
        settings.allow_external_library = false;

        let mut builder = Interpreter::builder(settings);

        #[cfg(feature = "freeze-stdlib")]
        {
            let defs = rustpython_stdlib::stdlib_module_defs(&builder.ctx);
            builder = builder
                .add_native_modules(&defs)
                .add_frozen_modules_with_resources(
                    rustpython_pylib::FROZEN_STDLIB,
                    rustpython_pylib::FROZEN_STDLIB_RESOURCES,
                )
                .expect("validated embedded standard-library resources");
        }

        // Browser rustls `_ssl` overrides the rustls-free stdlib `_ssl`.
        // `_socket` is rustpython-stdlib's wasm shim (`socket_wasm.rs`).
        let js_def = js_module::module_def(&builder.ctx);
        builder = builder.add_native_module(js_def);

        #[cfg(all(target_arch = "wasm32", not(target_os = "wasi")))]
        {
            install_browser_tls_provider();
            let ssl_def = crate::ssl::module_def(&builder.ctx);
            builder = builder.add_native_module(ssl_def);
        }

        if inject_browser_module {
            let window_def = _window::module_def(&builder.ctx);
            let browser_def = browser_module::module_def(&builder.ctx);
            builder = builder
                .add_native_modules(&[window_def, browser_def])
                .add_frozen_modules(rustpython_vm::py_freeze!(dir = "../Lib"));
        }

        let interp = builder
            .init_hook(move |vm| {
                vm.wasm_id = Some(id);
            })
            .build();

        let scope = interp.enter(|vm| vm.new_scope_with_builtins());

        Self {
            interp,
            scope,
            held_objects: RefCell::new(Vec::new()),
            future_features: RefCell::new(CodeFlags::empty()),
            destroyed: Cell::new(false),
        }
    }

    fn finalize(self) {
        let Self {
            interp,
            scope,
            held_objects,
            ..
        } = self;
        interp.enter(|_| {
            drop(held_objects);
            drop(scope);
        });
        interp.finalize(None);
    }
}

/// A use of a stored VM. The VM can be destroyed in the meantime, for example by
/// a function that Python code calls. The last use then finalizes it.
pub(crate) struct StoredVmRef(Option<Rc<StoredVirtualMachine>>);

impl Deref for StoredVmRef {
    type Target = StoredVirtualMachine;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("only taken on drop")
    }
}

impl Drop for StoredVmRef {
    fn drop(&mut self) {
        // The store has a reference too, until the VM is destroyed.
        if let Some(stored_vm) = self.0.take().and_then(Rc::into_inner) {
            stored_vm.finalize();
        }
    }
}

/// How something that JS calls later refers to a VM.
#[derive(Clone)]
pub(crate) struct WeakVm(Weak<StoredVirtualMachine>);

impl WeakVm {
    /// Fails once the VM is destroyed.
    pub(crate) fn upgrade(&self) -> Result<StoredVmRef, JsValue> {
        self.0
            .upgrade()
            .map(|stored_vm| StoredVmRef(Some(stored_vm)))
            .filter(|stored_vm| !stored_vm.destroyed.get())
            .ok_or_else(destroyed_vm_error)
    }
}

/// A Python object that a JS function uses. The VM keeps it alive.
pub(crate) struct HeldObject {
    vm: WeakVm,
    obj: PyRef<PyWeak>,
}

impl HeldObject {
    pub(crate) fn new(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
        let weak_vm = weak_vm(vm)?;
        let weak = obj.downgrade(None, vm)?;
        if let Ok(stored_vm) = weak_vm.upgrade() {
            stored_vm.held_objects.borrow_mut().push(obj);
        }
        Ok(Self {
            vm: weak_vm,
            obj: weak,
        })
    }

    /// Call `f` in the VM. Fails once the VM is destroyed.
    pub(crate) fn enter<R>(
        &self,
        f: impl FnOnce(PyObjectRef, &VirtualMachine) -> Result<R, JsValue>,
    ) -> Result<R, JsValue> {
        let stored_vm = self.vm.upgrade()?;
        stored_vm.interp.enter(|vm| {
            let obj = self.obj.upgrade().expect("the VM holds it");
            f(obj, vm)
        })
    }
}

pub(crate) fn destroyed_vm_error() -> JsValue {
    TypeError::new(
        "Invalid VirtualMachine, this VM was destroyed while this reference was still held",
    )
    .into()
}

#[cfg(all(target_arch = "wasm32", not(target_os = "wasi")))]
fn install_browser_tls_provider() {
    use rustls::Error;
    use rustpython_host_env::ssl::providers::CryptoExt;
    use std::sync::Arc;

    fn no_ticketer() -> Result<Arc<dyn rustls::server::ProducesTickets>, Error> {
        Err(Error::General("TLS session tickets are unavailable".into()))
    }

    let ext = CryptoExt {
        all_cipher_suites: None,
        default_cipher_suites: None,
        all_kx_groups: None,
        any_supported_key: Some(rustls_rustcrypto::sign::any_supported_type),
        ticketer: no_ticketer,
    };
    let _ = CryptoExt::set_provider(rustls_rustcrypto::provider(), ext);
}

// It's fine that it's thread local, since WASM doesn't even have threads yet. thread_local!
// probably gets compiled down to a normal-ish static variable, like Atomic* types do:
// https://rustwasm.github.io/2018/10/24/multithreading-rust-and-wasm.html#atomic-instructions
thread_local! {
    static STORED_VMS: RefCell<HashMap<String, Rc<StoredVirtualMachine>>> = RefCell::default();
}

pub fn get_vm_id(vm: &VirtualMachine) -> &str {
    vm.wasm_id
        .as_ref()
        .expect("VirtualMachine inside of WASM crate should have wasm_id set")
}

/// Fails once the VM is destroyed. It can still run Python code then, until its
/// last use ends and while it is finalized.
pub(crate) fn weak_vm(vm: &VirtualMachine) -> PyResult<WeakVm> {
    let id = get_vm_id(vm);
    STORED_VMS
        .with_borrow(|vms| {
            // A new VM can have the id of a destroyed one.
            vms.get(id)
                .filter(|stored_vm| PyRc::ptr_eq(&stored_vm.interp.global_state, &vm.state))
                .map(|stored_vm| WeakVm(Rc::downgrade(stored_vm)))
        })
        .ok_or_else(|| vm.new_runtime_error("this VirtualMachine was destroyed"))
}

#[derive(Clone, Copy)]
#[wasm_bindgen(js_name = vmStore)]
pub struct VMStore;

#[wasm_bindgen(js_class = vmStore)]
impl VMStore {
    #[must_use]
    pub fn init(id: String, inject_browser_module: Option<bool>) -> WASMVirtualMachine {
        STORED_VMS.with_borrow_mut(|vms| {
            if !vms.contains_key(&id) {
                let stored_vm =
                    StoredVirtualMachine::new(id.clone(), inject_browser_module.unwrap_or(true));
                vms.insert(id.clone(), Rc::new(stored_vm));
            }
        });
        WASMVirtualMachine { id }
    }

    pub(crate) fn _get(id: String) -> Option<WASMVirtualMachine> {
        STORED_VMS.with_borrow(|vms| vms.contains_key(&id).then_some(WASMVirtualMachine { id }))
    }

    #[must_use]
    pub fn get(id: String) -> JsValue {
        match Self::_get(id) {
            Some(wasm_vm) => wasm_vm.into(),
            None => JsValue::UNDEFINED,
        }
    }

    pub fn destroy(id: String) {
        // Finalizing runs Python code, which can use the store.
        let stored_vm = STORED_VMS.with_borrow_mut(|vms| vms.remove(&id));
        if let Some(stored_vm) = stored_vm {
            stored_vm.destroyed.set(true);
            drop(StoredVmRef(Some(stored_vm)));
        }
    }

    #[must_use]
    pub fn ids() -> Vec<JsValue> {
        STORED_VMS.with_borrow(|vms| vms.keys().map(|k| k.into()).collect())
    }
}

#[wasm_bindgen(js_name = VirtualMachine)]
#[derive(Clone)]
pub struct WASMVirtualMachine {
    pub(crate) id: String,
}

#[wasm_bindgen(js_class = VirtualMachine)]
impl WASMVirtualMachine {
    pub(crate) fn with_unchecked<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&StoredVirtualMachine) -> R,
    {
        let stored_vm = STORED_VMS.with_borrow(|vms| vms.get(&self.id).unwrap().clone());
        f(&StoredVmRef(Some(stored_vm)))
    }

    pub(crate) fn with<F, R>(&self, f: F) -> Result<R, JsValue>
    where
        F: FnOnce(&StoredVirtualMachine) -> R,
    {
        self.assert_valid()?;
        Ok(self.with_unchecked(f))
    }

    pub(crate) fn with_vm<F, R>(&self, f: F) -> Result<R, JsValue>
    where
        F: FnOnce(&VirtualMachine, &StoredVirtualMachine) -> R,
    {
        self.with(|stored| stored.interp.enter(|vm| f(vm, stored)))
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        STORED_VMS.with_borrow(|vms| vms.contains_key(&self.id))
    }

    pub fn assert_valid(&self) -> Result<(), JsValue> {
        if self.valid() {
            Ok(())
        } else {
            Err(destroyed_vm_error())
        }
    }

    pub fn destroy(&self) -> Result<(), JsValue> {
        self.assert_valid()?;
        VMStore::destroy(self.id.clone());
        Ok(())
    }

    #[wasm_bindgen(js_name = addToScope)]
    pub fn add_to_scope(&self, name: String, value: JsValue) -> Result<(), JsValue> {
        self.with_vm(move |vm, StoredVirtualMachine { scope, .. }| {
            let value = convert::js_to_py(vm, value);
            scope.globals.set_item(&name, value, vm).into_js(vm)
        })?
    }

    #[wasm_bindgen(js_name = setStdout)]
    pub fn set_stdout(&self, stdout: JsValue) -> Result<(), JsValue> {
        self.set_stdstream(
            "stdout",
            "JSStdout",
            stdout,
            wasm_builtins::sys_stdout_write_console,
        )
    }

    #[wasm_bindgen(js_name = setStderr)]
    pub fn set_stderr(&self, stderr: JsValue) -> Result<(), JsValue> {
        self.set_stdstream(
            "stderr",
            "JSStderr",
            stderr,
            wasm_builtins::sys_stderr_write_console,
        )
    }

    fn set_stdstream(
        &self,
        attr: &'static str,
        class_name: &'static str,
        stream: JsValue,
        console_write: fn(&Py<PyStr>, &VirtualMachine) -> PyResult<()>,
    ) -> Result<(), JsValue> {
        self.with_vm(|vm, _| {
            fn error(attr: &str) -> JsValue {
                TypeError::new(&format!(
                    "Unknown {attr} option, please pass a function or 'console'"
                ))
                .into()
            }
            use wasm_builtins::make_stdstream_object;
            let stream: PyObjectRef = if let Some(s) = stream.as_string() {
                match s.as_str() {
                    "console" => make_stdstream_object(vm, class_name, console_write),
                    _ => return Err(error(attr)),
                }
            } else if stream.is_function() {
                let func = js_sys::Function::from(stream);
                make_stdstream_object(vm, class_name, move |data, vm| {
                    func.call1(&JsValue::UNDEFINED, &convert::py_str_to_js_string(data))
                        .map_err(|err| convert::js_py_typeerror(vm, err))?;
                    Ok(())
                })
            } else if stream.is_null() {
                make_stdstream_object(vm, class_name, |_, _| Ok(()))
            } else if stream.is_undefined() {
                make_stdstream_object(vm, class_name, console_write)
            } else {
                return Err(error(attr));
            };
            vm.sys_module.set_attr(attr, stream, vm).unwrap();
            Ok(())
        })?
    }

    #[wasm_bindgen(js_name = injectModule)]
    pub fn inject_module(
        &self,
        name: String,
        source: &str,
        imports: Option<Object>,
    ) -> Result<(), JsValue> {
        self.with_vm(|vm, _| {
            let code = vm
                .compile(source, Mode::Exec, name.as_str())
                .map_err(|err| compile_err_to_js(vm, err))?;
            let attrs = vm.ctx.new_dict();
            attrs
                .set_item("__name__", vm.new_pyobj(name.as_str()), vm)
                .into_js(vm)?;

            if let Some(imports) = imports {
                for entry in convert::object_entries(&imports) {
                    let (key, value) = entry?;
                    attrs
                        .set_item(
                            &*convert::js_string_to_wtf8(&key.into()),
                            convert::js_to_py(vm, value),
                            vm,
                        )
                        .into_js(vm)?;
                }
            }

            vm.run_code_obj(
                code,
                Scope::new(
                    Some(ArgMapping::from_dict_exact(attrs.clone())),
                    attrs.clone(),
                ),
            )
            .into_js(vm)?;

            let module = vm.try_new_module(&name, attrs, None).into_js(vm)?;

            let sys_modules = vm.sys_module.get_attr("modules", vm).into_js(vm)?;
            sys_modules.set_item(&name, module.into(), vm).into_js(vm)?;

            Ok(())
        })?
    }

    #[wasm_bindgen(js_name = injectJSModule)]
    pub fn inject_js_module(&self, name: String, module: Object) -> Result<(), JsValue> {
        self.with_vm(|vm, _| {
            let py_module = vm.new_module(&name, vm.ctx.new_dict(), None);
            for entry in convert::object_entries(&module) {
                let (key, value) = entry?;
                let key = vm.ctx.new_str(convert::js_string_to_wtf8(&key.into()));
                py_module
                    .set_attr(&key, convert::js_to_py(vm, value), vm)
                    .into_js(vm)?;
            }

            let sys_modules = vm.sys_module.get_attr("modules", vm).into_js(vm)?;
            sys_modules
                .set_item(&name, py_module.into(), vm)
                .into_js(vm)?;

            Ok(())
        })?
    }

    pub(crate) fn run(
        &self,
        source: &str,
        mode: Mode,
        source_path: Option<String>,
    ) -> Result<JsValue, JsValue> {
        self.with_vm(|vm, StoredVirtualMachine { scope, .. }| {
            let source_path = source_path.unwrap_or_else(|| "<wasm>".to_owned());
            let code = vm.compile(source, mode, source_path.as_str());
            let code = code.map_err(|err| compile_err_to_js(vm, err))?;
            let result = vm.run_code_obj(code, scope.clone());
            convert::pyresult_to_js_result(vm, result)
        })?
    }

    pub(crate) fn run_single(
        &self,
        source: &str,
        source_path: Option<String>,
    ) -> Result<JsValue, JsValue> {
        self.with_vm(|vm, stored| {
            let scope = &stored.scope;
            let source_path = source_path.unwrap_or_else(|| "<wasm>".to_owned());
            let compile = |source: &str, mode: Mode| -> Result<_, JsValue> {
                let future_features = *stored.future_features.borrow();
                let opts = compiler::CompileOpts {
                    future_features,
                    ..vm.compile_opts()
                };
                let code = vm
                    .compile_with_opts(source, mode, source_path.as_str(), opts)
                    .map_err(|err| compile_err_to_js(vm, err))?;
                *stored.future_features.borrow_mut() |= code.code.flags & CodeFlags::FUTURE_MASK;
                Ok(code)
            };
            let future_features = *stored.future_features.borrow();
            let Some(chunks) = statement_chunks(source, future_features) else {
                let code = compile(source, Mode::Single)?;
                let result = vm.run_code_obj(code, scope.clone());
                return convert::pyresult_to_js_result(vm, result);
            };

            if chunks.is_empty() {
                return Ok(convert::py_to_js(vm, vm.ctx.none()));
            }

            let displayhook = vm
                .sys_module
                .get_attr("displayhook", vm)
                .map_err(|_| TypeError::new("lost sys.displayhook"))?;
            let mut result = vm.ctx.none();
            for chunk in chunks {
                let code = compile(chunk, Mode::BlockExpr)?;
                result = vm.run_code_obj(code, scope.clone()).into_js(vm)?;
                displayhook.call((result.clone(),), vm).into_js(vm)?;
            }
            Ok(convert::py_to_js(vm, result))
        })?
    }

    pub fn exec(&self, source: &str, source_path: Option<String>) -> Result<JsValue, JsValue> {
        self.run(source, Mode::Exec, source_path)
    }

    pub fn eval(&self, source: &str, source_path: Option<String>) -> Result<JsValue, JsValue> {
        self.run(source, Mode::Eval, source_path)
    }

    #[wasm_bindgen(js_name = execSingle)]
    pub fn exec_single(
        &self,
        source: &str,
        source_path: Option<String>,
    ) -> Result<JsValue, JsValue> {
        self.run_single(source, source_path)
    }
}
