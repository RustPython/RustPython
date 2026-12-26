#[cfg(feature = "threading")]
use super::StopTheWorldState;
use super::{
    Context, PyConfig, PyGlobalState, VirtualMachine,
    runtime::{self, InterpreterWhence},
    setting::{Paths, Settings},
    thread,
};
use crate::{
    PyResult, builtins,
    common::rc::PyRc,
    frozen::FrozenModule,
    frozen_resources::{
        FrozenModuleRegistry, FrozenRegistration, FrozenResourceBundle, ResourceError,
    },
    getpath, py_freeze,
    stdlib::atexit,
    vm::PyBaseExceptionRef,
};
use alloc::collections::BTreeMap;
use core::sync::atomic::Ordering;

type SettingsHook = Box<dyn FnOnce(&mut Settings)>;
type PathsHook = Box<dyn FnOnce(&Settings, &mut Paths)>;
type InitFunc = Box<dyn FnOnce(&VirtualMachine)>;

#[derive(Default)]
struct Bootstrap {
    settings_hooks: Vec<SettingsHook>,
    path_hooks: Vec<PathsHook>,
    init_hooks: Vec<InitFunc>,
    signal_rx: Option<crate::signal::UserSignalReceiver>,
    wasm_id: Option<String>,
}

/// Exit code used when stdout/stderr flush fails during interpreter shutdown.
/// Matches CPython's behavior (see cpython/Python/pylifecycle.c).
const EXITCODE_FLUSH_FAILURE: u32 = 120;

/// Configuration builder for constructing an Interpreter.
///
/// This is the preferred way to configure and create an interpreter with custom modules.
/// Modules must be registered before the interpreter is built,
/// similar to CPython's `PyImport_AppendInittab` which must be called before `Py_Initialize`.
///
/// # Example
/// ```
/// use rustpython_vm::Interpreter;
///
/// let builder = Interpreter::builder(Default::default());
/// // In practice, add stdlib: builder.add_native_modules(&stdlib_module_defs(&builder.ctx))
/// let interp = builder.build();
/// ```
pub struct InterpreterBuilder {
    settings: Settings,
    pub ctx: PyRc<Context>,
    module_defs: Vec<&'static builtins::PyModuleDef>,
    frozen_modules: Vec<FrozenRegistration>,
    bootstrap: Bootstrap,
    #[cfg(native_host_io)]
    host_io: crate::native_host_io::HostIo,
}

/// Options for constructing a main or sub-interpreter VM.
struct InitializeVmOpts<'a> {
    settings: Settings,
    ctx: PyRc<Context>,
    module_defs: Vec<&'static builtins::PyModuleDef>,
    frozen_modules: Vec<FrozenRegistration>,
    bootstrap: Bootstrap,
    #[cfg(native_host_io)]
    host_io: crate::native_host_io::HostIo,
    is_main: bool,
    whence: InterpreterWhence,
    /// When `Some`, reuse parent module_defs/frozen/config seeds for a subinterpreter.
    parent_state: Option<&'a PyGlobalState>,
    interp_config: runtime::InterpreterConfig,
}

/// Allocate the Python objects one interpreter's state holds. Its VM must be
/// current, so that the interpreter owns them.
fn init_state_objects(vm: &VirtualMachine) {
    use crate::builtins::type_::CommonTypeDescriptors;

    let state = &vm.state;
    // A collection could run finalizers that read what is not allocated yet.
    state.gc.disable();
    state.gc.init(&vm.ctx);
    state.codec_registry.init(&vm.ctx);
    state.lazy_imports.init(&vm.ctx);
    state
        .warnings
        .get_or_init(|| crate::warn::WarningsState::init_state(&vm.ctx));
    state
        .common_type_descriptors
        .get_or_init(|| CommonTypeDescriptors::new(&vm.ctx));
    vm.init_core_modules();
    state.gc.enable();
}

/// Shared constructor for main and sub-interpreters.
fn initialize_vm<F>(
    opts: InitializeVmOpts<'_>,
    init: F,
) -> (Box<VirtualMachine>, PyRc<PyGlobalState>)
where
    F: FnOnce(&VirtualMachine),
{
    let InitializeVmOpts {
        settings,
        ctx,
        module_defs,
        frozen_modules,
        bootstrap,
        #[cfg(native_host_io)]
        host_io,
        is_main,
        whence,
        parent_state,
        interp_config,
    } = opts;
    use crate::codecs::CodecsRegistry;
    use crate::common::lock::PyMutex;
    #[cfg(feature = "rustpython-compiler")]
    use core::sync::atomic::AtomicUsize;
    use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64};
    use crossbeam_utils::atomic::AtomicCell;

    // Before any lock this interpreter's threads can contend on exists.
    #[cfg(feature = "threading")]
    thread::install_blocking_wait_hook();

    let (config, all_module_defs, frozen, int_max_str_digits) = if let Some(parent) = parent_state {
        // Subinterpreter: clone config and module tables from parent, fresh runtime state.
        let int_max_str_digits = AtomicCell::new(parent.int_max_str_digits.load());
        let mut config = parent.config.clone();
        // The executable startup snapshot applies only to its initial interpreter.
        config.settings.closed_stdio = [false; 3];
        config.settings.inspect = parent.inspect.load(Ordering::Relaxed);
        (
            config,
            parent.module_defs.clone(),
            parent.frozen.clone(),
            int_max_str_digits,
        )
    } else {
        let mut settings = settings;
        for hook in bootstrap.settings_hooks {
            hook(&mut settings);
        }
        // First top-level interpreter wins. Later seeds are ignored.
        super::init_hash_secret(settings.hash_seed);
        let mut paths = getpath::init_path_config(&settings);
        for hook in bootstrap.path_hooks {
            hook(&settings, &mut paths);
        }
        let config = PyConfig::new(settings, paths);

        // Build module_defs map from builtin modules + additional modules
        let mut all_module_defs: BTreeMap<&'static str, &'static builtins::PyModuleDef> =
            crate::stdlib::builtin_module_defs(&ctx)
                .into_iter()
                .chain(module_defs)
                .map(|def| (def.name.as_str(), def))
                .collect();

        // Register sysconfigdata under platform-specific name as well
        if let Some(&sysconfigdata_def) = all_module_defs.get("_sysconfigdata") {
            use std::sync::OnceLock;
            static SYSCONFIGDATA_NAME: OnceLock<&'static str> = OnceLock::new();
            let leaked_name = *SYSCONFIGDATA_NAME.get_or_init(|| {
                let name = crate::stdlib::sys::sysconfigdata_name();
                Box::leak(name.into_boxed_str())
            });
            all_module_defs.insert(leaked_name, sysconfigdata_def);
        }

        let int_max_str_digits = AtomicCell::new(match config.settings.int_max_str_digits {
            -1 => 4300,
            other => other,
        } as usize);

        let mut frozen: FrozenModuleRegistry = core_frozen_inits().collect();
        for registration in frozen_modules {
            frozen.apply_registration(registration);
        }

        (config, all_module_defs, frozen, int_max_str_digits)
    };

    // Per-interpreter ephemeral state (must not be shared across interpreters).
    // The Python objects in it are allocated once the new VM is current.
    let codec_registry = CodecsRegistry::new();
    let lazy_imports = crate::lazy_import::LazyImportsState::new();

    let interpreter_id = runtime::alloc_interpreter_id();
    let runtime_root_id = parent_state.map_or(interpreter_id, |parent| parent.runtime_root_id);

    // Process main OS thread identity is process-global; subinterpreters inherit
    // it from the parent so `is_main_thread()` stays correct when running on the
    // main OS thread under a subinterpreter.
    #[cfg(feature = "threading")]
    let main_thread_ident = AtomicCell::new(parent_state.map_or(0, |p| p.main_thread_ident.load()));

    let feature_flags = interp_config.feature_flags();
    let own_gil = interp_config.own_gil();

    // Create PyGlobalState (≈ PyInterpreterState)
    let global_state = PyRc::new(PyGlobalState {
        #[cfg(native_host_io)]
        host_io,
        gc: crate::gc_state::GcInterpreterState::new(),
        interpreter_id,
        runtime_root_id,
        whence,
        is_main,
        inspect: AtomicBool::new(config.settings.inspect),
        #[cfg(feature = "rustpython-compiler")]
        interactive_src_count: AtomicUsize::new(0),
        config,
        modules: Default::default(),
        builtins_copy: Default::default(),
        sysdict_copy: Default::default(),
        module_defs: all_module_defs,
        frozen,
        stacksize: AtomicCell::new(0),
        thread_count: AtomicCell::new(0),
        atexit_funcs: PyMutex::default(),
        audit_hooks: PyMutex::default(),
        signal_handlers: Default::default(),
        codec_registry,
        filesystem_codec_ready: AtomicBool::new(false),
        unicode_names_loaded: AtomicBool::new(false),
        import_time_header: AtomicBool::new(false),
        lazy_imports,
        struct_format_cache: crate::buffer::FormatSpecCache::default(),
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
        ctypes_buffer_views: Default::default(),
        functools_placeholder: Default::default(),
        cells: Default::default(),
        pycodecs: Default::default(),
        finalizing: AtomicBool::new(false),
        #[cfg(feature = "threading")]
        finalizing_thread_ident: AtomicCell::new(0),
        warnings: Default::default(),
        override_frozen_modules: AtomicCell::new(0),
        before_forkers: PyMutex::default(),
        after_forkers_child: PyMutex::default(),
        after_forkers_parent: PyMutex::default(),
        int_max_str_digits,
        switch_interval: AtomicCell::new(0.005),
        global_trace_func: PyMutex::default(),
        global_profile_func: PyMutex::default(),
        type_mutex: PyMutex::default(),
        common_type_descriptors: Default::default(),
        #[cfg(feature = "threading")]
        main_thread_ident,
        #[cfg(feature = "threading")]
        thread_frames: parking_lot::Mutex::new(std::collections::HashMap::new()),
        #[cfg(feature = "threading")]
        thread_handles: parking_lot::Mutex::new(Vec::new()),
        #[cfg(feature = "threading")]
        shutdown_handles: parking_lot::Mutex::new(Vec::new()),
        monitoring: PyMutex::default(),
        monitoring_events: AtomicCell::new(0),
        instrumentation_version: AtomicU64::new(0),
        #[cfg(feature = "threading")]
        stop_the_world: StopTheWorldState::new(),
        feature_flags,
        own_gil,
        running_main: AtomicCell::new(None),
        ready: AtomicBool::new(false),
        id_refcount: AtomicI64::new(0),
        require_idref: AtomicBool::new(false),
        types: Default::default(),
    });

    // VM_STACK borrows the VM, not the movable Interpreter handle.
    let mut vm = Box::new(VirtualMachine::new(ctx, global_state));
    vm.wasm_id = bootstrap.wasm_id;
    vm.signal_rx = bootstrap.signal_rx;

    thread::enter_vm(&vm, || {
        // Establish GC ownership before allocating interpreter-local roots.
        init_state_objects(&vm);
        // A fork on another thread must be able to stop us before Python runs.
        runtime::register_interpreter(&vm.state);
        crate::builtins::PyType::init_static_types_for_interpreter(&vm);
    });
    if whence != InterpreterWhence::Unknown {
        if let Err(error) = vm.initialize() {
            vm.startup_error = Some(error);
        } else {
            thread::enter_vm(&vm, || {
                for hook in bootstrap.init_hooks {
                    hook(&vm);
                }
                init(&vm);
            });
            #[cfg(feature = "threading")]
            {
                let factory = alloc::sync::Arc::new(thread::InterpreterThreadFactory::new(&vm));
                vm.thread_factory = Some(factory.clone());
                runtime::publish_thread_factory(vm.state.interpreter_id, &factory);
            }
            // Publish readiness only after arbitrary-ID thread creation is available.
            runtime::mark_interpreter_ready(&vm.state);
        }
    }

    let global_state = vm.state.clone();
    (vm, global_state)
}

/// Bootstrap a subinterpreter from an already-entered parent VM.
fn create_subinterpreter_from_parent(
    parent: &VirtualMachine,
    config: runtime::InterpreterConfig,
    whence: InterpreterWhence,
) -> Result<Interpreter, &'static str> {
    config.check()?;
    // Suspend the caller's current VM attachment (if any) for the duration
    // of subinterpreter initialization. Nested bootstrap would otherwise
    // swap `CURRENT_THREAD_SLOT` to the new interpreter while leaving the
    // outer interpreter's attach state inconsistent. Always restore, even
    // if initialization panics.
    #[cfg(feature = "threading")]
    let _restore_parent = {
        let saved = thread::current_vm_is_set().then(thread::save_current_thread);
        scopeguard::guard(saved, |saved| {
            if let Some(saved) = saved {
                thread::restore_current_thread(saved);
            }
        })
    };

    let (vm, global_state) = initialize_vm(
        InitializeVmOpts {
            // settings unused when parent_state is Some
            settings: Settings::default(),
            ctx: parent.ctx.clone(),
            module_defs: Vec::new(),
            frozen_modules: Vec::new(),
            bootstrap: Bootstrap::default(),
            #[cfg(native_host_io)]
            host_io: Default::default(),
            is_main: false,
            whence,
            parent_state: Some(&parent.state),
            interp_config: config,
        },
        |_| {},
    );
    let interp = Interpreter { global_state, vm };
    if interp.vm.startup_error.is_some() {
        return Err("subinterpreter initialization failed");
    }
    // Every interpreter has a `__main__` module once it is initialized.
    if whence != InterpreterWhence::Unknown {
        interp.enter(|vm| {
            let _ = vm.ensure_main_module();
            vm.apply_startup_lazy_imports();
        });
    }
    Ok(interp)
}

impl InterpreterBuilder {
    /// Create a new interpreter configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            settings: Settings::default(),
            ctx: Context::genesis().clone(),
            module_defs: Vec::new(),
            frozen_modules: Vec::new(),
            bootstrap: Bootstrap::default(),
            #[cfg(native_host_io)]
            host_io: Default::default(),
        }
    }

    /// Supply explicitly granted I/O capabilities for this interpreter.
    #[must_use]
    #[cfg(native_host_io)]
    pub fn host_io(mut self, table: rustpython_wasi_host::Table) -> Self {
        self.host_io = table.into();
        self
    }

    /// Set custom settings for the interpreter.
    ///
    /// If called multiple times, only the last settings will be used.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Update the final settings at build time, before computing paths.
    #[must_use]
    pub fn configure_settings(mut self, hook: impl FnOnce(&mut Settings) + 'static) -> Self {
        self.bootstrap.settings_hooks.push(Box::new(hook));
        self
    }

    /// Adjust the computed search paths before the interpreter is registered.
    #[must_use]
    pub fn configure_paths(mut self, hook: impl FnOnce(&Settings, &mut Paths) + 'static) -> Self {
        self.bootstrap.path_hooks.push(Box::new(hook));
        self
    }

    /// Set the main thread's custom signal receiver before startup.
    #[must_use]
    pub fn user_signal_channel(mut self, receiver: crate::signal::UserSignalReceiver) -> Self {
        self.bootstrap.signal_rx = Some(receiver);
        self
    }

    /// Identify this VM in the WebAssembly store during startup.
    #[must_use]
    pub fn wasm_id(mut self, id: String) -> Self {
        self.bootstrap.wasm_id = Some(id);
        self
    }

    /// Add a single native module definition.
    ///
    /// # Example
    /// ```
    /// use rustpython_vm::{Interpreter, builtins::PyModuleDef};
    ///
    /// let builder = Interpreter::builder(Default::default());
    /// // Note: In practice, use module_def from your #[pymodule]
    /// // let def = mymodule::module_def(&builder.ctx);
    /// // let interp = builder.add_native_module(def).build();
    /// let interp = builder.build();
    /// ```
    #[must_use]
    pub fn add_native_module(self, def: &'static builtins::PyModuleDef) -> Self {
        self.add_native_modules(&[def])
    }

    /// Add multiple native module definitions.
    ///
    /// # Example
    /// ```
    /// use rustpython_vm::Interpreter;
    ///
    /// let builder = Interpreter::builder(Default::default());
    /// // In practice, use module_defs from rustpython_stdlib:
    /// // let defs = rustpython_stdlib::stdlib_module_defs(&builder.ctx);
    /// // let interp = builder.add_native_modules(&defs).build();
    /// let interp = builder.build();
    /// ```
    #[must_use]
    pub fn add_native_modules(mut self, defs: &[&'static builtins::PyModuleDef]) -> Self {
        self.module_defs.extend_from_slice(defs);
        self
    }

    /// Add a custom initialization hook.
    ///
    /// Hooks run in order on the attached thread after successful core
    /// initialization, before the interpreter is marked ready. Python threads
    /// can only be started once all hooks have returned. Use
    /// [Self::configure_paths] for configuration needed during startup.
    ///
    /// # Example
    /// ```
    /// use rustpython_vm::Interpreter;
    ///
    /// let interp = Interpreter::builder(Default::default())
    ///     .init_hook(|vm| {
    ///         // Custom initialization
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn init_hook<F>(mut self, init: F) -> Self
    where
        F: FnOnce(&VirtualMachine) + 'static,
    {
        self.bootstrap.init_hooks.push(Box::new(init));
        self
    }

    /// Add frozen modules to the interpreter.
    ///
    /// Frozen modules are Python modules compiled into the binary.
    /// This method accepts any iterator of (name, FrozenModule) pairs.
    /// It registers code only. To include embedded package data, use
    /// [`Self::add_frozen_modules_with_resources`] with the matching resource bundle.
    ///
    /// # Example
    /// ```
    /// use rustpython_vm::Interpreter;
    ///
    /// let interp = Interpreter::builder(Default::default())
    ///     // In practice: .add_frozen_modules(rustpython_pylib::FROZEN_STDLIB)
    ///     .build();
    /// ```
    #[must_use]
    pub fn add_frozen_modules<I>(mut self, frozen: I) -> Self
    where
        I: IntoIterator<Item = (&'static str, FrozenModule)>,
    {
        self.frozen_modules
            .push(FrozenRegistration::code_only(frozen));
        self
    }

    /// Add frozen code and resources as one ownership-preserving registration.
    ///
    /// Every resource owner must be a package in this registration. Replacing a
    /// package or module in a later registration never inherits its old resources,
    /// even if the replacement contains identical bytecode.
    pub fn add_frozen_modules_with_resources<I>(
        mut self,
        frozen: I,
        resources: &'static [FrozenResourceBundle],
    ) -> Result<Self, ResourceError>
    where
        I: IntoIterator<Item = (&'static str, FrozenModule)>,
    {
        self.frozen_modules
            .push(FrozenRegistration::with_resources(frozen, resources)?);
        Ok(self)
    }

    /// Build the interpreter.
    ///
    /// This consumes the configuration and initializes an interpreter.
    /// Use `VirtualMachine::check_initialization` before executing Python code
    /// to handle a startup configuration or codec error without panicking.
    #[must_use]
    pub fn build(self) -> Interpreter {
        self.build_with_init(|_| {})
    }

    fn build_with_init(self, init: impl FnOnce(&VirtualMachine)) -> Interpreter {
        let (vm, global_state) = initialize_vm(
            InitializeVmOpts {
                settings: self.settings,
                ctx: self.ctx,
                module_defs: self.module_defs,
                frozen_modules: self.frozen_modules,
                bootstrap: self.bootstrap,
                #[cfg(native_host_io)]
                host_io: self.host_io,
                is_main: true,
                whence: InterpreterWhence::Runtime,
                parent_state: None,
                interp_config: runtime::InterpreterConfig::MAIN,
            },
            init,
        );
        Interpreter { global_state, vm }
    }

    /// Alias for `build()` for compatibility with the `interpreter()` pattern.
    #[must_use]
    pub fn interpreter(self) -> Interpreter {
        self.build()
    }
}

impl Default for InterpreterBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// One isolated Python interpreter in the process (≈ CPython `PyInterpreterState` + main tstate).
///
/// Historically RustPython exposed a single process-level `Interpreter`. For PEP 734
/// (multiple interpreters / subinterpreters) this type is now the owned handle for
/// **one** interpreter. Use [`Interpreter::create_subinterpreter`] to create additional
/// isolated interpreters that share the process-wide type context but not modules or
/// `PyGlobalState`.
///
/// # Examples
/// Runs a simple embedded hello world program.
/// ```
/// use rustpython_vm::Interpreter;
/// use rustpython_vm::compiler::Mode;
/// Interpreter::without_stdlib(Default::default()).enter(|vm| {
///     let scope = vm.new_scope_with_builtins();
///     let source = r#"print("Hello World!")"#;
///     let code_obj = vm.compile(
///             source,
///             Mode::Exec,
///             "<embedded>",
///     ).map_err(|err| err.into_pyexception(vm, Some(source))).unwrap();
///     vm.run_code_obj(code_obj, scope).unwrap();
/// });
/// ```
pub struct Interpreter {
    pub global_state: PyRc<PyGlobalState>,
    vm: Box<VirtualMachine>,
}

impl Drop for Interpreter {
    fn drop(&mut self) {
        thread::clear_async_exception_on_owner_drop(&self.vm);
    }
}

impl Interpreter {
    /// Create a new interpreter configuration builder.
    ///
    /// # Example
    /// ```
    /// use rustpython_vm::Interpreter;
    ///
    /// let builder = Interpreter::builder(Default::default());
    /// // In practice, add stdlib: builder.add_native_modules(&stdlib_module_defs(&builder.ctx))
    /// let interp = builder.build();
    /// ```
    #[must_use]
    pub fn builder(settings: Settings) -> InterpreterBuilder {
        InterpreterBuilder::new().settings(settings)
    }

    /// This is a bare unit to build up an interpreter without the standard library.
    /// To create an interpreter with the standard library with the `rustpython` crate, use `rustpython::InterpreterBuilder`.
    /// To create an interpreter without the `rustpython` crate, but only with `rustpython-vm`,
    /// try to build one from the source code of `InterpreterBuilder`. It will not be a one-liner but it also will not be too hard.
    #[must_use]
    pub fn without_stdlib(settings: Settings) -> Self {
        Self::with_init(settings, |_| {})
    }

    /// Run a hook on the attached VM after successful core initialization.
    ///
    /// Note: This is a legacy API. To add stdlib, use `Interpreter::builder()` instead.
    pub fn with_init<F>(settings: Settings, init: F) -> Self
    where
        F: FnOnce(&VirtualMachine),
    {
        Self::builder(settings).build_with_init(init)
    }

    /// Process-global interpreter id. See [`Self::is_process_main`] for the main role.
    #[inline]
    #[must_use]
    pub fn id(&self) -> i64 {
        self.global_state.interpreter_id
    }

    /// Where this interpreter was created.
    #[inline]
    #[must_use]
    pub fn whence(&self) -> InterpreterWhence {
        self.global_state.whence
    }

    /// Whether this is a top-level interpreter rather than a subinterpreter.
    ///
    /// Every top-level interpreter answers `true`; for *the* process main, use
    /// [`Interpreter::is_process_main`].
    #[inline]
    #[must_use]
    pub fn is_main(&self) -> bool {
        self.global_state.is_main
    }

    /// Whether this is the PEP 734 process main interpreter (`get_main()`).
    ///
    /// Unlike [`Interpreter::is_main`], which is set for every top-level
    /// interpreter, this is true only for the first one to finish startup.
    #[inline]
    #[must_use]
    pub fn is_process_main(&self) -> bool {
        runtime::main_interpreter_id() == Some(self.id())
    }

    /// Create a subinterpreter and hand ownership to the runtime, returning its
    /// id. The runtime keeps it alive until [`runtime::take_owned_interpreter`].
    ///
    /// This is the shape `_interpreters.create()` uses: Python receives an
    /// id, not an owned handle.
    #[cfg(feature = "threading")]
    #[must_use]
    pub fn create_owned_subinterpreter(&self) -> i64 {
        self.create_owned_subinterpreter_with_config(runtime::InterpreterConfig::ISOLATED)
            .expect("the isolated config is always valid")
    }

    /// Create a runtime-owned subinterpreter with the given PEP 734 config.
    #[cfg(feature = "threading")]
    pub fn create_owned_subinterpreter_with_config(
        &self,
        config: runtime::InterpreterConfig,
    ) -> Result<i64, &'static str> {
        Ok(runtime::store_owned_interpreter(
            self.create_subinterpreter_with_config(config)?,
        ))
    }

    /// Create an isolated subinterpreter sharing this interpreter's type context
    /// (`Context`) and module definitions, but with its own `sys.modules`,
    /// builtins module instance, thread registry, and stop-the-world state.
    ///
    /// May be called while the parent is entered (matching CPython, where
    /// `_interpreters.create()` runs under the main interpreter). When the
    /// calling thread is currently attached to a VM, that attachment is
    /// temporarily saved so the subinterpreter can bootstrap as an outermost
    /// enter (correct thread-slot / stop-the-world state).
    #[must_use]
    pub fn create_subinterpreter(&self) -> Self {
        self.create_subinterpreter_with_config(runtime::InterpreterConfig::ISOLATED)
            .expect("the isolated config is always valid")
    }

    /// Create a subinterpreter from a parent VM (the currently entered one).
    pub fn create_subinterpreter_from_vm(
        parent: &VirtualMachine,
        config: runtime::InterpreterConfig,
    ) -> Result<Self, &'static str> {
        create_subinterpreter_from_parent(parent, config, InterpreterWhence::Stdlib)
    }

    #[cfg(feature = "threading")]
    pub(crate) fn create_subinterpreter_from_vm_with_whence(
        parent: &VirtualMachine,
        config: runtime::InterpreterConfig,
        whence: InterpreterWhence,
    ) -> Result<Self, &'static str> {
        create_subinterpreter_from_parent(parent, config, whence)
    }

    /// Create a subinterpreter with an explicit PEP 734 / `PyInterpreterConfig`.
    pub fn create_subinterpreter_with_config(
        &self,
        config: runtime::InterpreterConfig,
    ) -> Result<Self, &'static str> {
        create_subinterpreter_from_parent(&self.vm, config, InterpreterWhence::Stdlib)
    }

    /// Spawn a new OS-thread VM that shares this interpreter's `sys` / builtins.
    #[cfg(feature = "threading")]
    pub fn new_thread(&self) -> thread::ThreadedVirtualMachine {
        self.vm.new_thread()
    }

    /// Move the main execution context into a separate owner, leaving this
    /// handle available to create worker VMs for the same interpreter.
    ///
    /// The returned interpreter must run and finalize on the original thread.
    /// This handle should only create worker VMs and must not be finalized.
    /// Unlike `new_thread()`, this preserves the main VM's signal handlers and
    /// all of its other thread-local state.
    #[cfg(feature = "threading")]
    #[must_use]
    pub fn take_main_thread(&mut self) -> Self {
        let replacement = self.vm.new_thread_vm();
        let vm = core::mem::replace(&mut self.vm, replacement);
        Self {
            global_state: self.global_state.clone(),
            vm,
        }
    }

    /// Run a function with the main virtual machine and return a PyResult of the result.
    ///
    /// To enter vm context multiple times or to avoid buffer/exception management, this function is preferred.
    /// `enter` is lightweight and it returns a python object in PyResult.
    /// You can stop or continue the execution multiple times by calling `enter`.
    ///
    /// To finalize the vm once all desired `enter`s are called, calling `finalize` will be helpful.
    ///
    /// See also [`Interpreter::run`] for managed way to run the interpreter.
    pub fn enter<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&VirtualMachine) -> R,
    {
        thread::enter_vm(&self.vm, || f(&self.vm))
    }

    /// Run [`Interpreter::enter`] and call [`VirtualMachine::expect_pyresult`] for the result.
    ///
    /// This function is useful when you want to expect a result from the function,
    /// but also print useful panic information when exception raised.
    ///
    /// See also [`Interpreter::enter`] and [`VirtualMachine::expect_pyresult`] for more information.
    pub fn enter_and_expect<F, R>(&self, f: F, msg: &str) -> R
    where
        F: FnOnce(&VirtualMachine) -> PyResult<R>,
    {
        self.enter(|vm| {
            let result = f(vm);
            vm.expect_pyresult(result, msg)
        })
    }

    /// Run a function with the main virtual machine and return exit code.
    ///
    /// To enter vm context only once and safely terminate the vm, this function is preferred.
    /// Unlike [`Interpreter::enter`], `run` calls finalize and returns exit code.
    /// You will not be able to obtain Python exception in this way.
    ///
    /// See [`Interpreter::finalize`] for the finalization steps.
    /// See also [`Interpreter::enter`] for pure function call to obtain Python exception.
    pub fn run<F>(self, f: F) -> u32
    where
        F: FnOnce(&VirtualMachine) -> PyResult<()>,
    {
        let res = self.enter(|vm| f(vm));
        self.finalize(res.err())
    }

    /// Py_RunMain
    ///
    /// Run a function that reports its own errors and returns the exit code,
    /// then finalize with that exit code. An unhandled `KeyboardInterrupt`
    /// exits through the default SIGINT handler instead.
    pub fn run_main<F>(self, f: F) -> u32
    where
        F: FnOnce(&VirtualMachine) -> u32,
    {
        crate::signal::clear_unhandled_keyboard_interrupt();
        let exit_code = self.enter(f);
        let exit_code = self.finalize_with_exit_code(exit_code);
        if crate::signal::unhandled_keyboard_interrupt() {
            crate::signal::exit_sigint()
        } else {
            exit_code
        }
    }

    /// Finalize vm and turns an exception to exit code.
    ///
    /// Finalization steps (matching Py_FinalizeEx):
    /// 1. Handle exit exception and turn it to exit code.
    /// 1. Call threading._shutdown() to join non-daemon threads.
    /// 1. Run atexit exit functions.
    /// 1. Set finalizing flag and hang remaining daemon threads.
    /// 1. Flush stdout and stderr.
    /// 1. Forced GC collection pass (collect cycles while builtins are available).
    /// 1. Module finalization (finalize_modules).
    /// 1. Clear interpreter-owned cross-interpreter data.
    /// 1. Final stdout/stderr flush.
    /// 1. Drop the import machinery and the Python objects the interpreter state holds.
    /// 1. Last forced GC collection pass.
    /// 1. Clear the warnings state, sys, builtins and the static types.
    ///
    /// Note that calling `finalize` is not necessary by purpose though.
    #[expect(clippy::must_use_candidate, reason = "The exit code is optional")]
    pub fn finalize(self, exc: Option<PyBaseExceptionRef>) -> u32 {
        self.finalize_inner(|vm| exc.map_or(0, |exc| vm.handle_exit_exception(exc)))
    }

    /// Finalize vm with an exit code the caller has already determined.
    ///
    /// See [`Interpreter::finalize`] for the finalization steps.
    #[expect(clippy::must_use_candidate, reason = "The exit code is optional")]
    pub fn finalize_with_exit_code(self, exit_code: u32) -> u32 {
        self.finalize_inner(|_| exit_code)
    }

    fn finalize_inner(mut self, exit_code: impl FnOnce(&VirtualMachine) -> u32) -> u32 {
        // A PyInterpreterState_New-style state has never run Python and has
        // no modules, streams or shutdown callbacks to finalize.
        let exit_code = if self.whence() == InterpreterWhence::Unknown {
            exit_code(&self.vm)
        } else {
            self.enter(|vm| {
                // See if any exception leaked out:
                let exit_code = exit_code(vm);

                // A failed shutdown flush overrides even an explicit nonzero exit code.
                if vm.finalize_ex() < 0 {
                    EXITCODE_FLUSH_FAILURE
                } else {
                    exit_code
                }
            })
        };
        let import_core = self.vm.take_import_core();
        self.enter(|vm| {
            drop(import_core);
            vm.clear_interpreter_state();
        });
        exit_code
    }
}

impl VirtualMachine {
    /// Py_Exit
    ///
    /// Finalize the interpreter and exit the process with `status`.
    pub fn exit_process(&self, status: u32) -> ! {
        if self.state.thread_is_running_main() {
            self.state.set_not_running_main();
        }
        let status = if self.finalize_ex() < 0 {
            EXITCODE_FLUSH_FAILURE
        } else {
            status
        };
        // The import machinery stays, since this VM is only borrowed.
        self.clear_interpreter_state();
        crate::host_env::os::exit(status as i32)
    }

    /// The steps of Py_FinalizeEx up to and including module finalization.
    /// Return a negative value if any flush failed.
    fn finalize_ex(&self) -> i32 {
        let vm = self;
        // Wait for thread shutdown - call threading._shutdown() if available.
        // This waits for all non-daemon threads to complete.
        // A program that never imported threading has no such threads, and
        // importing it here would run Python code the program did not ask for.
        #[cfg(feature = "threading")]
        let shutdown_called = core::cell::Cell::new(false);
        #[cfg(feature = "threading")]
        let threading_shutdown = || {
            // A second call would rerun the threading atexit callbacks in a
            // subinterpreter.
            if !shutdown_called.get()
                && let Ok(threading) = vm.sys_modules().get_item("threading", vm)
                // Another thread may still be running the module's first import,
                // and `_shutdown` is defined only once that finishes.
                && crate::import::import_ensure_initialized(
                    &threading,
                    vm.ctx.intern_str("threading"),
                    vm,
                )
                .is_ok()
                && let Ok(shutdown) = threading.get_attr("_shutdown", vm)
            {
                shutdown_called.set(true);
                if let Err(e) = shutdown.call((), vm) {
                    vm.run_unraisable(
                        e,
                        Some("Exception ignored in threading shutdown".to_owned()),
                        threading,
                    );
                }
            }
        };
        #[cfg(feature = "threading")]
        threading_shutdown();

        // Exit callbacks and subinterpreter cleanup can start non-daemon
        // threads. Recheck after stopping all interpreters so new work cannot
        // race the transition to finalization.
        #[cfg(feature = "threading")]
        loop {
            atexit::_run_exitfuncs(vm);
            finalize_subinterpreters(vm);
            // An exit callback may have imported threading for the first time.
            // Its main thread handle has to be marked done before the threads
            // that join it are waited for.
            threading_shutdown();
            crate::stdlib::_thread::_thread::_shutdown(vm);

            let mut stopped = super::stop_the_world::StopTheWorldGroup::new();
            let has_callbacks = !vm.state.atexit_funcs.lock().is_empty();
            let has_subinterpreters = vm.state.is_main
                && !runtime::owned_interpreter_ids_for(vm.state.runtime_root_id).is_empty();
            let has_threads = crate::stdlib::_thread::_thread::has_pending_shutdown_threads(vm);
            if has_callbacks || has_subinterpreters || has_threads {
                stopped.restart();
                continue;
            }

            // Remaining daemon threads hang when they next attach or reach a
            // safepoint. Publish finalization while the world is still stopped.
            vm.state
                .finalizing_thread_ident
                .store(crate::stdlib::_thread::get_ident());
            vm.state.finalizing.store(true, Ordering::Release);
            thread::set_other_threads_shutting_down(&vm.state);
            stopped.restart();
            break;
        }

        // The bit routes running daemon threads to the eval-breaker slow path,
        // where they see `finalizing`. The span ends with this function: the
        // word is shared by every interpreter in the process, and one left set
        // costs every interpreter that outlives this one the per-instruction
        // slow path.
        #[cfg(feature = "threading")]
        crate::signal::begin_finalize_request();
        #[cfg(feature = "threading")]
        scopeguard::defer! { crate::signal::end_finalize_request(); }

        #[cfg(not(feature = "threading"))]
        {
            atexit::_run_exitfuncs(vm);
            vm.state.finalizing.store(true, Ordering::Release);
        }

        // Exit callbacks have finished, but modules and the user unraisable
        // hook are still available to report a failed stream flush.
        let mut flush_status = vm.flush_std();

        #[cfg(all(feature = "host_env", any(unix, windows, target_os = "wasi")))]
        crate::stdlib::_signal::_signal::finalize_signal_handlers(vm);

        #[cfg(feature = "threading")]
        vm.state.gc.release_buffers();

        // GC pass - collect cycles before module cleanup
        vm.state.gc.collect_force(2);

        // Module finalization: remove modules from sys.modules, GC collect
        // (while builtins is still available for __del__), then clear module dicts.
        vm.finalize_modules();

        // CPython clears low-level cross-interpreter container data from
        // _PyAtExit_Fini(), after Python atexit callbacks and module
        // finalization.  In particular, values sent by an atexit callback
        // must also become unbound when this interpreter goes away.
        let interpreter_id = vm.state.interpreter_id;
        crate::stdlib::_interpchannels::clear_interpreter(interpreter_id);
        crate::stdlib::_interpqueues::clear_interpreter(interpreter_id);

        if vm.flush_std() < 0 && flush_status == 0 {
            flush_status = -1;
        }

        // Daemon threads may still exist, so use the safe `process()`,
        // not `drain_all()`.
        #[cfg(feature = "threading")]
        crate::object::qsbr::QSBR.process();

        flush_status
    }

    /// `_PyImport_ClearCore`: detach the import machinery, for the caller to
    /// drop while this VM is current. The VMs of other threads keep their own
    /// references.
    fn take_import_core(&mut self) -> impl Sized + use<> {
        let none = self.ctx.none();
        (
            core::mem::replace(&mut self.importlib, none.clone()),
            core::mem::replace(&mut self.import_func, none),
            self.startup_error.take(),
            #[cfg(feature = "threading")]
            self.thread_factory.take(),
        )
    }

    /// `finalize_interp_clear`: drop the Python objects this thread and the
    /// interpreter state hold, collect the cycles that leaves behind, and clear
    /// what the finalizers run until then still needed.
    ///
    /// Daemon threads may read any of this until they hang, so every cell that
    /// is set for the life of the interpreter stays set; the objects inside are
    /// emptied instead.
    fn clear_interpreter_state(&self) {
        /// Drop the old value once the lock is released: a finalizer may take
        /// the same lock.
        fn clear<T: Default>(cell: &crate::common::lock::PyMutex<T>) {
            let old = core::mem::take(&mut *cell.lock());
            drop(old);
        }

        let vm = self;
        let state = &vm.state;

        // A second span like the one in `finalize_ex`.
        #[cfg(feature = "threading")]
        crate::signal::begin_finalize_request();
        #[cfg(feature = "threading")]
        scopeguard::defer! { crate::signal::end_finalize_request(); }

        // `PyThreadState_Clear`. Drop outside the `RefCell` borrows so a
        // finalizer can use contextvars and the hooks again.
        vm.clear_async_exception();
        drop(vm.context_stack.take());
        crate::stdlib::sys::clear_tracing(vm);
        for hook in [
            &vm.async_gen_firstiter,
            &vm.async_gen_finalizer,
            &vm.asyncio_running_loop,
            &vm.asyncio_running_task,
        ] {
            drop(hook.take());
        }

        // `interpreter_clear`
        clear(&state.audit_hooks);
        clear(&state.global_trace_func);
        clear(&state.global_profile_func);
        crate::stdlib::sys::monitoring::clear(vm);
        state.codec_registry.clear();
        state.lazy_imports.clear();
        for dict in [&state.modules, &state.sysdict_copy, &state.builtins_copy] {
            if let Some(dict) = dict.get() {
                dict.clear();
            }
        }
        clear(&state.before_forkers);
        clear(&state.after_forkers_parent);
        clear(&state.after_forkers_child);
        clear(&state.atexit_funcs);
        #[cfg(feature = "threading")]
        state.gc.finish_releases();
        state.gc.clear_garbage_and_callbacks();

        // Last garbage collection on this interpreter. It calls no
        // `gc.callbacks`, but can save objects in `gc.garbage`.
        state.gc.collect_force(2);
        // Python code can set attributes on some static types, such as a
        // property on an AST node. What those reach was not collectable yet.
        // The types every finalizer relies on are immutable and keep theirs.
        state.types.clear_mutable_attributes(vm);
        state.gc.collect_force(2);
        state.gc.clear_garbage_and_callbacks();

        // After the last collection, so that any finalizer can issue warnings.
        state.warnings().clear();
        // The filters can have held the last reference to a warning class, and
        // a class is only freed by a collection. This one also collects module
        // state, which goes as late for the exceptions that finalizers raise.
        state.gc.collect_last(&state.cells);
        state.gc.clear_garbage_and_callbacks();
        // Clearing everything above can run Python code that requires these.
        vm.sys_module.dict().clear();
        vm.builtins.dict().clear();
        if let Some(dict) = vm.pycodecs_dict() {
            dict.clear();
        }

        // `PyInterpreterState_Clear` drops the trace and profile hooks of every
        // thread state. A hook left in a thread slot is dropped by a TLS
        // destructor, where deallocation panics.
        let none = vm.ctx.none();
        let _ = crate::stdlib::sys::sys::_settraceallthreads(none.clone(), vm);
        let _ = crate::stdlib::sys::sys::_setprofileallthreads(none, vm);
        // What the last collection left, since finalizers could run until now.
        state.cells.clear();

        // `_PyStaticType_FiniBuiltin` / `_PyTypes_FiniTypes`: after objects
        // that can run `__del__` are gone, since a `__del__` may still look up
        // attributes on static types.
        state.types.clear_subclasses();
        state.types.cache.clear();
        state.types.clear_attributes();
        state.types.clear_weakrefs();
    }
}

/// `finalize_subinterpreters`: destroy the subinterpreters the program left
/// behind, after telling the user they are still around.
#[cfg(feature = "threading")]
fn finalize_subinterpreters(vm: &VirtualMachine) {
    if !vm.state.is_main {
        return;
    }
    let root_id = vm.state.runtime_root_id;
    // Bail out if there are no subinterpreters left.
    if runtime::owned_interpreter_ids_for(root_id).is_empty() {
        return;
    }
    // Warn the user if they forgot to clean up subinterpreters.
    let message = vm
        .ctx
        .new_str("remaining subinterpreters; close them with Interpreter.close()");
    let _ = crate::warn::warn(
        message.into(),
        Some(vm.ctx.exceptions.runtime_warning.to_owned()),
        0,
        None,
        vm,
    );
    // A subinterpreter's finalizers may create another subinterpreter, so
    // re-read the owner table after each destruction like CPython does.
    while let Some(id) = runtime::owned_interpreter_ids_for(root_id)
        .into_iter()
        .next()
    {
        let _ = runtime::destroy_owned_interpreter(id);
    }
}

fn core_frozen_inits() -> impl Iterator<Item = (&'static str, FrozenModule)> {
    let iter = core::iter::empty();
    macro_rules! ext_modules {
        ($iter:ident, $($t:tt)*) => {
            let $iter = $iter.chain(py_freeze!($($t)*));
        };
    }

    // Python modules that the vm calls into, but are not actually part of the stdlib. They could
    // in theory be implemented in Rust, but are easiest to do in Python for one reason or another.
    // Includes _importlib_bootstrap and _importlib_bootstrap_external
    ext_modules!(
        iter,
        dir = "../../Lib/python_builtins",
        crate_name = "rustpython_compiler_core"
    );

    // core stdlib Python modules that the vm calls into, but are still used in Python
    // application code, e.g. copyreg
    // FIXME: Initializing core_modules here results duplicated frozen module generation for core_modules.
    // We need a way to initialize this modules for both `Interpreter::without_stdlib()` and `InterpreterBuilder::new().init_stdlib().interpreter()`
    // #[cfg(not(feature = "freeze-stdlib"))]
    ext_modules!(
        iter,
        dir = "../../Lib/core_modules",
        crate_name = "rustpython_compiler_core"
    );

    // Open the package directory directly so py_freeze can handle Git
    // checkouts that materialize the directory symlink as a plain file.
    ext_modules!(
        iter,
        dir = "../../Lib/python_packages/__phello__",
        module_name = "__phello__",
        crate_name = "rustpython_compiler_core"
    );

    // Collect frozen module entries
    let mut entries: Vec<_> = iter.collect();

    // Add test module aliases
    if let Some(hello_code) = entries
        .iter()
        .find(|(n, _)| *n == "__hello__")
        .map(|(_, m)| m.code)
    {
        entries.push((
            "__hello_alias__",
            FrozenModule {
                code: hello_code,
                package: false,
            },
        ));
        entries.push((
            "__phello_alias__",
            FrozenModule {
                code: hello_code,
                package: true,
            },
        ));
        entries.push((
            "__phello_alias__.spam",
            FrozenModule {
                code: hello_code,
                package: false,
            },
        ));
        entries.push((
            "__hello_only__",
            FrozenModule {
                code: hello_code,
                package: false,
            },
        ));
    }
    if let Some(code) = entries
        .iter()
        .find(|(n, _)| *n == "__phello__")
        .map(|(_, m)| m.code)
    {
        entries.push((
            "__phello__.__init__",
            FrozenModule {
                code,
                package: false,
            },
        ));
    }
    if let Some(code) = entries
        .iter()
        .find(|(n, _)| *n == "__phello__.ham")
        .map(|(_, m)| m.code)
    {
        entries.push((
            "__phello__.ham.__init__",
            FrozenModule {
                code,
                package: false,
            },
        ));
    }
    entries.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AsObject, PyObjectRef,
        builtins::{PyStr, int},
        vm::{MAIN_INTERPRETER_ID, runtime},
    };
    use rustpython_bigint::ToBigInt;

    #[test]
    fn add_py_integers() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let a: PyObjectRef = vm.ctx.new_int(33_i32).into();
            let b: PyObjectRef = vm.ctx.new_int(12_i32).into();
            let res = vm._add(&a, &b).unwrap();
            let value = int::get_value(&res);
            assert_eq!(*value, 45_i32.to_bigint().unwrap());
        })
    }

    #[test]
    fn multiply_str() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let a = vm.new_pyobj(crate::common::ascii!("Hello "));
            let b = vm.new_pyobj(4_i32);
            let res = vm._mul(&a, &b).unwrap();
            let value = res.downcast_ref::<PyStr>().unwrap();
            assert_eq!(value.as_wtf8(), "Hello Hello Hello Hello ")
        })
    }

    #[cfg(feature = "threading")]
    #[test]
    fn bootstrap_vm_survives_main_thread_transfer() {
        let (send, receive) = std::sync::mpsc::channel();
        let mut interp = Interpreter::builder(Default::default())
            .init_hook(move |vm| {
                assert!(vm.initialized);
                thread::with_current_vm(|current| assert!(core::ptr::eq(vm, current)));
                send.send(core::ptr::from_ref(vm)).unwrap();
            })
            .build();
        let address = receive.try_recv().unwrap();
        let main = interp.take_main_thread();
        main.enter(|vm| assert!(core::ptr::eq(vm, address)));
        interp.enter(|vm| assert!(!core::ptr::eq(vm, address)));
    }

    #[test]
    fn uninitialized_interpreter_preserves_exit_code() {
        let parent = Interpreter::without_stdlib(Default::default());
        let raw = create_subinterpreter_from_parent(
            &parent.vm,
            runtime::InterpreterConfig::ISOLATED,
            InterpreterWhence::Unknown,
        )
        .unwrap();
        assert!(!raw.vm.initialized);
        assert_eq!(raw.finalize_with_exit_code(23), 23);
    }

    /// Main interpreter is marked main with Runtime whence and is registered.
    #[test]
    fn main_interpreter_identity() {
        let main = Interpreter::without_stdlib(Default::default());
        assert!(main.is_main());
        assert_eq!(main.whence(), InterpreterWhence::Runtime);
        assert!(
            runtime::list_interpreters()
                .iter()
                .any(|info| info.id == main.id() && info.whence == InterpreterWhence::Runtime)
        );
        // When this is the sole sequential main in a quiet process, id is 0;
        // under parallel tests the id is still unique and registered.
        assert!(main.id() >= MAIN_INTERPRETER_ID);
    }

    /// Subinterpreters get distinct ids, Stdlib whence, and appear in the registry.
    #[test]
    fn create_subinterpreter_registers_distinct_ids() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub1 = main.create_subinterpreter();
        let sub2 = main.create_subinterpreter();

        assert!(main.is_main());
        assert!(!sub1.is_main());
        assert!(!sub2.is_main());
        assert_eq!(sub1.whence(), InterpreterWhence::Stdlib);
        assert_eq!(sub2.whence(), InterpreterWhence::Stdlib);
        assert_ne!(main.id(), sub1.id());
        assert_ne!(main.id(), sub2.id());
        assert_ne!(sub1.id(), sub2.id());

        let ids: Vec<i64> = runtime::list_interpreters()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert!(ids.contains(&main.id()));
        assert!(ids.contains(&sub1.id()));
        assert!(ids.contains(&sub2.id()));
    }

    /// An interpreter stays looked-up-able until nothing holds its state.
    ///
    /// Dropping the handle is not the end of its life: `new_thread()` workers
    /// hold their own reference, and a fork or a finalization in progress holds
    /// one for every live interpreter while the world is stopped. So the
    /// registry entry goes away eventually rather than at the drop.
    fn wait_until_unregistered(id: i64) {
        use core::time::Duration;
        use std::time::Instant;

        let deadline = Instant::now() + Duration::from_secs(30);
        while runtime::lookup_interpreter(id).is_some() {
            assert!(
                Instant::now() < deadline,
                "interpreter {id} still registered long after its last reference"
            );
            std::thread::yield_now();
        }
    }

    /// A stop of every interpreter snapshots the registry. An interpreter that
    /// registered before the restart would be missing from the snapshot, so
    /// nothing would stop it and its bootstrap would run through the fork;
    /// registration therefore waits for the stop to end.
    #[cfg(feature = "threading")]
    #[test]
    fn registering_waits_for_an_in_flight_stop() {
        use core::time::Duration;
        use std::sync::mpsc;

        // Stands in for a fork between its snapshot and its restart.
        let admission = runtime::lock_admission_for_stop();

        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let interp = Interpreter::without_stdlib(Default::default());
            tx.send(interp.id()).expect("receiver is alive");
            interp
        });

        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(200)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "an interpreter registered while a stop-the-world was in flight"
        );

        drop(admission);
        let id = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("registration proceeds once the world restarts");
        assert!(runtime::lookup_interpreter(id).is_some());
        drop(worker.join().expect("worker did not panic"));
        wait_until_unregistered(id);
    }

    /// Dropping a subinterpreter releases it; main remains.
    #[test]
    fn drop_subinterpreter_unregisters() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub_id = {
            let sub = main.create_subinterpreter();
            let id = sub.id();
            assert!(runtime::lookup_interpreter(id).is_some());
            id
        };
        wait_until_unregistered(sub_id);
        assert!(runtime::lookup_interpreter(main.id()).is_some());
    }

    /// Each interpreter has its own `sys.modules` / builtins module instance.
    #[test]
    fn subinterpreters_isolate_modules() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();

        let (main_sys_ptr, main_builtins_ptr, main_ctx_ptr, main_state_ptr) = main.enter(|vm| {
            (
                vm.sys_module.as_object() as *const _,
                vm.builtins.as_object() as *const _,
                PyRc::as_ptr(&vm.ctx),
                PyRc::as_ptr(&vm.state),
            )
        });
        let (sub_sys_ptr, sub_builtins_ptr, sub_ctx_ptr, sub_state_ptr) = sub.enter(|vm| {
            (
                vm.sys_module.as_object() as *const _,
                vm.builtins.as_object() as *const _,
                PyRc::as_ptr(&vm.ctx),
                PyRc::as_ptr(&vm.state),
            )
        });

        assert_ne!(main_sys_ptr, sub_sys_ptr);
        assert_ne!(main_builtins_ptr, sub_builtins_ptr);
        // Distinct per-interpreter state.
        assert_ne!(main_state_ptr, sub_state_ptr);
        // Shared process-wide type context (immortal / builtin types).
        assert_eq!(main_ctx_ptr, sub_ctx_ptr);
    }

    /// Mutations to interpreter-owned modules must not leak between interpreters.
    #[test]
    fn subinterpreters_behaviorally_isolate_builtins_and_sys_modules() {
        const PROBE: &str = "__rustpython_subinterpreter_isolation_probe__";

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();

        main.enter(|vm| {
            vm.builtins
                .set_attr(PROBE, vm.ctx.new_int(11_i32), vm)
                .unwrap();
            vm.sys_module
                .get_attr("modules", vm)
                .unwrap()
                .set_item(PROBE, vm.ctx.new_int(12_i32).into(), vm)
                .unwrap();
        });

        sub.enter(|vm| {
            assert!(vm.builtins.get_attr(PROBE, vm).is_err());
            let modules = vm.sys_module.get_attr("modules", vm).unwrap();
            assert!(modules.get_item(PROBE, vm).is_err());

            vm.builtins
                .set_attr(PROBE, vm.ctx.new_int(21_i32), vm)
                .unwrap();
            modules
                .set_item(PROBE, vm.ctx.new_int(22_i32).into(), vm)
                .unwrap();
        });

        main.enter(|vm| {
            let builtin_probe = vm.builtins.get_attr(PROBE, vm).unwrap();
            assert_eq!(*int::get_value(&builtin_probe), 11_i32.to_bigint().unwrap());

            let module_probe = vm
                .sys_module
                .get_attr("modules", vm)
                .unwrap()
                .get_item(PROBE, vm)
                .unwrap();
            assert_eq!(*int::get_value(&module_probe), 12_i32.to_bigint().unwrap());
        });
    }

    /// Creating a subinterpreter while the parent is entered must not corrupt
    /// the parent's current-VM / thread-slot state.
    #[test]
    fn create_subinterpreter_while_parent_entered() {
        let main = Interpreter::without_stdlib(Default::default());
        main.enter(|vm| {
            let before = vm.state.interpreter_id;
            let sub = main.create_subinterpreter();
            assert_ne!(sub.id(), before);
            // Still the parent after create returns.
            assert_eq!(vm.state.interpreter_id, before);
            // Can still use the parent VM.
            let n: PyObjectRef = vm.ctx.new_int(7_i32).into();
            assert_eq!(int::get_value(&n), &7_i32.to_bigint().unwrap());
            // And the sub is independently usable after parent section.
            drop(sub);
        });
    }

    /// Sequential enter of main then sub on the same OS thread is safe.
    #[test]
    fn sequential_enter_main_and_sub() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();

        main.enter(|vm| {
            assert!(vm.state.is_main_interpreter());
            let a: PyObjectRef = vm.ctx.new_int(1_i32).into();
            let b: PyObjectRef = vm.ctx.new_int(2_i32).into();
            let res = vm._add(&a, &b).unwrap();
            assert_eq!(*int::get_value(&res), 3_i32.to_bigint().unwrap());
        });
        sub.enter(|vm| {
            assert!(!vm.state.is_main_interpreter());
            let a: PyObjectRef = vm.ctx.new_int(10_i32).into();
            let b: PyObjectRef = vm.ctx.new_int(5_i32).into();
            let res = vm._mul(&a, &b).unwrap();
            assert_eq!(*int::get_value(&res), 50_i32.to_bigint().unwrap());
        });
        // Re-enter main after sub.
        main.enter(|vm| {
            assert!(vm.state.is_main_interpreter());
        });
    }

    /// Concurrent use of main + subinterpreter on different OS threads.
    #[cfg(feature = "threading")]
    #[test]
    fn concurrent_main_and_subinterpreter_threads() {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicUsize, Ordering};

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let counter = Arc::new(AtomicUsize::new(0));

        let c1 = Arc::clone(&counter);
        let h_main = main.enter(|vm| {
            let thread_vm = vm.new_thread();
            let c = Arc::clone(&c1);
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    for _ in 0..100 {
                        let a: PyObjectRef = vm.ctx.new_int(1_i32).into();
                        let b: PyObjectRef = vm.ctx.new_int(1_i32).into();
                        let _ = vm._add(&a, &b).unwrap();
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                    assert!(vm.state.is_main_interpreter());
                });
            })
        });

        let c2 = Arc::clone(&counter);
        let h_sub = sub.enter(|vm| {
            let thread_vm = vm.new_thread();
            let c = Arc::clone(&c2);
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    for _ in 0..100 {
                        let a: PyObjectRef = vm.ctx.new_int(2_i32).into();
                        let b: PyObjectRef = vm.ctx.new_int(3_i32).into();
                        let _ = vm._mul(&a, &b).unwrap();
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                    assert!(!vm.state.is_main_interpreter());
                });
            })
        });

        h_main.join().expect("main worker panicked");
        h_sub.join().expect("sub worker panicked");
        assert_eq!(counter.load(Ordering::Relaxed), 200);
    }

    /// Entering one interpreter must not serialize entry into another interpreter.
    #[cfg(feature = "threading")]
    #[test]
    fn main_and_subinterpreter_run_sections_overlap() {
        use alloc::sync::Arc;
        use core::time::Duration;
        use std::{
            sync::{Condvar, Mutex},
            time::Instant,
        };

        #[derive(Default)]
        struct OverlapState {
            entered: usize,
            release: bool,
        }

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let state = Arc::new((Mutex::new(OverlapState::default()), Condvar::new()));

        let spawn_worker = |interpreter: &Interpreter| {
            let state = Arc::clone(&state);
            interpreter.enter(|vm| {
                let thread_vm = vm.new_thread();
                std::thread::spawn(move || {
                    thread_vm.run(|vm| {
                        let a: PyObjectRef = vm.ctx.new_int(20_i32).into();
                        let b: PyObjectRef = vm.ctx.new_int(22_i32).into();
                        assert_eq!(
                            *int::get_value(&vm._add(&a, &b).unwrap()),
                            42_i32.to_bigint().unwrap()
                        );

                        let (lock, ready) = &*state;
                        {
                            let mut state = lock.lock().unwrap();
                            state.entered += 1;
                            ready.notify_all();
                        }
                        // Wait attached, but keep passing safepoints: a thread
                        // that blocks outright while attached never suspends,
                        // so a concurrent stop-the-world could not finish and
                        // the other worker could never attach.
                        loop {
                            vm.check_signals().unwrap();
                            let state = lock.lock().unwrap();
                            if state.release {
                                break;
                            }
                            let _ = ready.wait_timeout(state, Duration::from_millis(1)).unwrap();
                        }
                    });
                })
            })
        };

        let main_worker = spawn_worker(&main);
        let sub_worker = spawn_worker(&sub);

        let (lock, ready) = &*state;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut state_guard = lock.lock().unwrap();
        while state_guard.entered < 2 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = ready.wait_timeout(state_guard, deadline - now).unwrap();
            state_guard = next;
        }
        let overlapped = state_guard.entered == 2;
        state_guard.release = true;
        ready.notify_all();
        drop(state_guard);

        main_worker.join().expect("main worker panicked");
        sub_worker.join().expect("subinterpreter worker panicked");
        assert!(
            overlapped,
            "main and subinterpreter run sections were serialized"
        );
    }

    /// A busy interpreter must not prevent another interpreter from making progress.
    #[cfg(feature = "threading")]
    #[test]
    fn busy_main_interpreter_does_not_block_subinterpreter() {
        use alloc::sync::Arc;
        use core::{
            sync::atomic::{AtomicBool, Ordering},
            time::Duration,
        };
        use std::time::Instant;

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let main_started = Arc::new(AtomicBool::new(false));
        let sub_finished = Arc::new(AtomicBool::new(false));

        let main_started_worker = Arc::clone(&main_started);
        let sub_finished_worker = Arc::clone(&sub_finished);
        let main_worker = main.enter(|vm| {
            let thread_vm = vm.new_thread();
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    let mut operations = 0;
                    while !sub_finished_worker.load(Ordering::Acquire) && Instant::now() < deadline
                    {
                        let a: PyObjectRef = vm.ctx.new_int(20_i32).into();
                        let b: PyObjectRef = vm.ctx.new_int(22_i32).into();
                        let result = vm._add(&a, &b).unwrap();
                        assert_eq!(*int::get_value(&result), 42_i32.to_bigint().unwrap());
                        operations += 1;
                        if operations == 1 {
                            // Publish readiness only after actual progress. Otherwise
                            // the sub can finish before this loop's first iteration.
                            main_started_worker.store(true, Ordering::Release);
                        }
                        // The protocol calls above never reach a safepoint on
                        // their own; a bytecode loop would. Without this, a
                        // concurrent stop-the-world could not finish while this
                        // thread stays attached.
                        vm.check_signals().unwrap();
                        std::thread::yield_now();
                    }
                    (sub_finished_worker.load(Ordering::Acquire), operations)
                })
            })
        });

        let main_started_worker = Arc::clone(&main_started);
        let sub_finished_worker = Arc::clone(&sub_finished);
        let sub_worker = sub.enter(|vm| {
            let thread_vm = vm.new_thread();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                while !main_started_worker.load(Ordering::Acquire) {
                    assert!(
                        Instant::now() < deadline,
                        "main interpreter made no progress before the readiness deadline"
                    );
                    std::thread::yield_now();
                }
                thread_vm.run(|vm| {
                    let a: PyObjectRef = vm.ctx.new_int(6_i32).into();
                    let b: PyObjectRef = vm.ctx.new_int(7_i32).into();
                    let result = vm._mul(&a, &b).unwrap();
                    assert_eq!(*int::get_value(&result), 42_i32.to_bigint().unwrap());
                    sub_finished_worker.store(true, Ordering::Release);
                });
            })
        });

        let (sub_progressed_while_main_was_busy, main_operations) =
            main_worker.join().expect("main worker panicked");
        sub_worker.join().expect("subinterpreter worker panicked");

        assert!(main_operations > 0);
        assert!(
            sub_progressed_while_main_was_busy,
            "subinterpreter made no progress until the busy main interpreter exited"
        );
    }

    /// `new_thread` on a subinterpreter shares that subinterpreter's state, not main's.
    #[cfg(feature = "threading")]
    #[test]
    fn subinterpreter_new_thread_shares_sub_state() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let sub_id = sub.id();

        let handle = sub.enter(|vm| {
            let thread_vm = vm.new_thread();
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    assert_eq!(vm.state.interpreter_id, sub_id);
                    assert!(!vm.state.is_main_interpreter());
                });
            })
        });
        handle.join().expect("thread panicked");
    }

    /// Multiple subinterpreters can each run bytecode via compile+exec.
    #[cfg(feature = "rustpython-compiler")]
    #[test]
    fn subinterpreter_runs_python_code() {
        use crate::compiler::Mode;

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();

        sub.enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            let source = "x = 40 + 2\n";
            let code = vm
                .compile(source, Mode::Exec, "<sub>")
                .map_err(|err| err.into_pyexception(vm, Some(source)))
                .unwrap();
            vm.run_code_obj(code, scope.clone()).unwrap();
            let x = scope.globals.get_item("x", vm).unwrap();
            assert_eq!(*int::get_value(&x), 42_i32.to_bigint().unwrap());
        });
    }

    fn run(vm: &VirtualMachine, scope: &crate::scope::Scope, source: &str) {
        let code = vm
            .compile(source, crate::compiler::Mode::Exec, "<test>")
            .map_err(|err| err.into_pyexception(vm, Some(source)))
            .unwrap();
        vm.run_code_obj(code, scope.clone()).unwrap();
    }

    /// Heap subclasses of a static type appear only in the creating
    /// interpreter's subclass list. The shared `PyType.subclasses` field of a
    /// static type stays empty.
    #[test]
    fn subinterpreter_subclasses_are_scoped_to_their_interpreter() {
        use crate::scope::Scope;

        fn lists_subclass(vm: &VirtualMachine, scope: &Scope, name: &str) -> bool {
            run(
                vm,
                scope,
                &format!("found = any(c.__name__ == {name:?} for c in int.__subclasses__())\n"),
            );
            let found = scope.globals.get_item("found", vm).unwrap();
            found.try_to_bool(vm).unwrap()
        }

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();

        // The scopes are what keep the classes alive; a subclass list holds
        // only weak references, so both must outlive every assertion below.
        let main_scope = main.enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            run(vm, &scope, "class MainOnly(int): pass\n");
            scope
        });
        let sub_scope = sub.enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            run(vm, &scope, "class SubOnly(int): pass\n");
            scope
        });

        main.enter(|vm| {
            assert!(vm.ctx.types.int_type.subclasses.read().is_empty());
            assert!(lists_subclass(vm, &main_scope, "MainOnly"));
            assert!(!lists_subclass(vm, &main_scope, "SubOnly"));
            // Static-to-static links are recreated for every interpreter.
            assert!(lists_subclass(vm, &main_scope, "bool"));
        });
        sub.enter(|vm| {
            assert!(vm.ctx.types.int_type.subclasses.read().is_empty());
            assert!(lists_subclass(vm, &sub_scope, "SubOnly"));
            assert!(!lists_subclass(vm, &sub_scope, "MainOnly"));
            assert!(lists_subclass(vm, &sub_scope, "bool"));
        });

        main.enter(|_| drop(main_scope));
        sub.enter(|_| drop(sub_scope));
    }

    /// A cycle allocated in one interpreter is not the parent's to collect.
    #[test]
    fn collections_only_reach_the_collecting_interpreter() {
        const CYCLE: &str = "class Node:\n    pass\n\
                             a = Node()\n\
                             b = Node()\n\
                             a.other = b\n\
                             b.other = a\n\
                             del a\n\
                             del b\n";

        fn live_nodes(vm: &VirtualMachine) -> usize {
            vm.state
                .gc
                .get_objects(None)
                .iter()
                .filter(|obj| &*obj.class().name() == "Node")
                .count()
        }

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();

        let sub_scope = sub.enter(|vm| {
            vm.state.gc.disable();
            let scope = vm.new_scope_with_builtins();
            run(vm, &scope, CYCLE);
            assert_eq!(live_nodes(vm), 2);
            scope
        });

        // A collection in the parent walks its own tracked objects and leaves
        // the sub's cycle where it is. Collections running in other
        // interpreters do not make this one a no-op.
        assert!(main.enter(|vm| vm.state.gc.collect_force(2).candidates > 0));
        sub.enter(|vm| assert_eq!(live_nodes(vm), 2));

        sub.enter(|_| drop(sub_scope));
    }

    /// Run `check`, the body of the test `name`, in a child process, where no
    /// other test creates interpreters.
    #[allow(
        clippy::disallowed_methods,
        reason = "the child is this test binary, not something Python launches"
    )]
    fn run_alone(name: &str, check: fn()) {
        const CHILD: &str = "RUSTPYTHON_TEST_RUN_ALONE_CHILD";

        if std::env::var_os(CHILD).is_some() {
            check();
            return;
        }
        let name = format!("vm::interpreter::tests::{name}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Every tracked object has an owner, and no static type is tracked, even
    /// one a subinterpreter was the first to create.
    ///
    /// Runs alone, because which interpreter is first to import a module depends
    /// on the other tests.
    #[test]
    fn tracked_objects_have_an_owner() {
        run_alone("tracked_objects_have_an_owner", check_tracked_objects);
    }

    fn check_tracked_objects() {
        use crate::builtins::PyType;
        use alloc::collections::BTreeMap;

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        for interpreter in [&sub, &main] {
            interpreter.enter(|vm| {
                for name in ["_collections", "_functools", "_io", "_sre", "itertools"] {
                    if let Err(err) = vm.import(name, 0) {
                        panic!("importing {name}: {}", err.class().name());
                    }
                }
            });
        }

        let mut unowned = BTreeMap::<String, usize>::new();
        for interpreter in [&sub, &main] {
            interpreter.global_state.gc.for_each_tracked(|obj, owned| {
                if !owned {
                    *unowned.entry(obj.class().name().to_string()).or_default() += 1;
                }
            });
        }
        let mut shared = BTreeMap::<String, usize>::new();
        PyType::for_each_managed_static(|typ| {
            if typ.as_object().is_gc_tracked() {
                *shared.entry(format!("type {}", typ.name())).or_default() += 1;
            }
            if let Some(dict) = typ.attributes.as_dict()
                && dict.as_object().is_gc_tracked()
            {
                *shared
                    .entry(format!("{}.__dict__", typ.name()))
                    .or_default() += 1;
            }
            if typ.bases.read().as_untyped().as_object().is_gc_tracked() {
                *shared
                    .entry(format!("{}.__bases__", typ.name()))
                    .or_default() += 1;
            }
        });
        assert!(
            unowned.is_empty() && shared.is_empty(),
            "tracked objects not tagged with their owner, by type: {unowned:#?}\n\
             tracked objects every interpreter shares: {shared:#?}"
        );
    }

    /// And it is not the parent's to enumerate either.
    #[test]
    fn get_objects_only_reports_the_calling_interpreter() {
        fn tracks_class(vm: &VirtualMachine, name: &str) -> bool {
            vm.state
                .gc
                .get_objects(None)
                .iter()
                .any(|obj| &*obj.class().name() == name)
        }

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();

        let main_scope = main.enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            run(vm, &scope, "class MainNode:\n    pass\nkeep = MainNode()\n");
            scope
        });
        let sub_scope = sub.enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            run(vm, &scope, "class SubNode:\n    pass\nkeep = SubNode()\n");
            scope
        });

        main.enter(|vm| {
            assert!(tracks_class(vm, "MainNode"));
            assert!(!tracks_class(vm, "SubNode"));
        });
        sub.enter(|vm| {
            assert!(tracks_class(vm, "SubNode"));
            assert!(!tracks_class(vm, "MainNode"));
        });

        main.enter(|_| drop(main_scope));
        sub.enter(|_| drop(sub_scope));
    }

    /// Counts, freezing and unfreezing stay within the calling interpreter.
    #[test]
    fn counts_and_freezing_are_per_interpreter() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        sub.enter(|vm| vm.state.gc.disable());

        let sub_count = sub.enter(|vm| vm.state.gc.get_count());
        let sub_objects = sub.enter(|vm| vm.state.gc.get_objects(None).len());
        assert!(sub_objects > 0);

        let (kept, frozen) = main.enter(|vm| {
            vm.state.gc.disable();
            let before = vm.state.gc.get_count().0;
            let kept: Vec<_> = (0..5000).map(|_| vm.ctx.new_list(Vec::new())).collect();
            assert!(vm.state.gc.get_count().0 >= before + kept.len());

            vm.state.gc.freeze();
            let frozen = vm.state.gc.get_freeze_count();
            assert!(frozen >= kept.len());
            assert_eq!(vm.state.gc.get_count(), (0, 0, 0));
            (kept, frozen)
        });

        sub.enter(|vm| {
            let gc = &vm.state.gc;
            assert_eq!(gc.get_count(), sub_count);
            assert_eq!(gc.get_objects(None).len(), sub_objects);
            assert_eq!(gc.get_freeze_count(), 0);
            // Nothing here is frozen, so this must not thaw the parent.
            gc.unfreeze();
            assert_eq!(gc.get_count(), sub_count);
            gc.freeze();
            assert_eq!(gc.get_freeze_count(), sub_objects);
        });

        main.enter(|vm| {
            let gc = &vm.state.gc;
            assert_eq!(gc.get_freeze_count(), frozen);
            gc.unfreeze();
            assert_eq!(gc.get_freeze_count(), 0);
            assert_eq!(gc.get_count(), (0, 0, frozen));
            drop(kept);
        });
        sub.enter(|vm| assert_eq!(vm.state.gc.get_freeze_count(), sub_objects));
    }

    /// Objects that outlive their interpreter can be freed, resurrected, and
    /// tracked by another interpreter, whether or not a new interpreter has
    /// taken over the lists they were on.
    #[test]
    fn objects_outlive_their_interpreter() {
        run_alone(
            "objects_outlive_their_interpreter",
            check_objects_outlive_their_interpreter,
        );
    }

    fn check_objects_outlive_their_interpreter() {
        use crate::object::GC_UNTRACKED;
        use core::ptr::NonNull;

        const SOURCE: &str = "class Node:\n    pass\n\
                              class Phoenix:\n    \
                                  def __del__(self):\n        \
                                      revived.append(self)\n\
                              revived = []\n\
                              node = Node()\n\
                              phoenix = Phoenix()\n\
                              cycle = []\n\
                              cycle.append(cycle)\n";

        let main = Interpreter::without_stdlib(Default::default());
        for reuse_lists in [false, true] {
            let sub = main.create_subinterpreter();
            let [node, phoenix, cycle, revived] = sub.enter(|vm| {
                let scope = vm.new_scope_with_builtins();
                run(vm, &scope, SOURCE);
                ["node", "phoenix", "cycle", "revived"].map(|name| {
                    let obj = scope.globals.get_item(name, vm).unwrap();
                    scope.globals.del_item(name, vm).unwrap();
                    if name == "revived" {
                        scope.globals.set_item(name, obj.clone(), vm).unwrap();
                    }
                    assert!(obj.is_gc_tracked(), "{name}");
                    obj
                })
            });
            let owner = node.gc_owner();
            drop(sub);
            for obj in [&node, &phoenix, &cycle, &revived] {
                assert!(!obj.is_gc_tracked());
                assert_eq!(obj.gc_generation(), GC_UNTRACKED);
            }

            let next = reuse_lists.then(|| {
                let next = main.create_subinterpreter();
                next.enter(|vm| {
                    assert_eq!(vm.ctx.new_list(Vec::new()).as_object().gc_owner(), owner)
                });
                next
            });
            let next_objects = |next: &Interpreter| next.global_state.gc.get_objects(None).len();
            let before = next.as_ref().map(next_objects);

            drop(node);
            main.enter(|vm| {
                drop(phoenix);
                assert_eq!(revived.length(vm).unwrap(), 1);
                let phoenix = revived.get_item(&0, vm).unwrap();
                assert!(!phoenix.is_gc_tracked());
                vm.call_method(&revived, "clear", ()).unwrap();
                assert_eq!(phoenix.strong_count(), 1);
                drop(phoenix);
                assert_eq!(revived.length(vm).unwrap(), 0);

                // Nothing collects the cycle until an interpreter tracks it.
                vm.state.gc.disable();
                vm.state.gc.collect_force(2);
                unsafe { crate::gc_state::track_object(NonNull::from(cycle.as_object())) };
                assert!(cycle.is_gc_tracked());
                drop(cycle);
                assert_eq!(vm.state.gc.collect_force(2).collected, 1);
            });

            assert_eq!(next.as_ref().map(next_objects), before);
            if let Some(next) = next {
                next.enter(|vm| assert!(vm.state.gc.collect_force(2).candidates > 0));
            }
        }
    }

    /// Finalizing drops every object the interpreter state, the thread and the
    /// import machinery hold, and collects the cycles among them.
    #[test]
    fn finalized_interpreters_leave_no_cycles() {
        run_alone(
            "finalized_interpreters_leave_no_cycles",
            check_finalized_interpreters_leave_no_cycles,
        );
    }

    fn check_finalized_interpreters_leave_no_cycles() {
        // Each probe is reachable only from the root it is named after. A class
        // is a cycle, so its instance needs a collection after that root is gone.
        const SOURCE: &str = "\
import sys, gc, _ast, _codecs, _warnings
def probe():
    class Probe:
        pass
    probe = Probe()
    Probe.instance = probe
    def hook(*args):
        probe
    return probe, hook
def register():
    probes['codecs'], hook = probe()
    _codecs.register(hook)
    probes['codec errors'], hook = probe()
    _codecs.register_error('probe', hook)
    probes['importlib'], sys.modules.pop('_frozen_importlib').probe = probe()
    probes['audit'], hook = probe()
    sys.addaudithook(hook)
    probes['monitoring'], hook = probe()
    sys.monitoring.use_tool_id(0, 'probe')
    sys.monitoring.register_callback(0, sys.monitoring.events.LINE, hook)
    probes['lazy imports'], hook = probe()
    sys.set_lazy_imports_filter(hook)
    probes['async generators'], hook = probe()
    sys.set_asyncgen_hooks(hook, hook)
    probes['gc callbacks'], hook = probe()
    gc.callbacks.append(hook)
    probes['gc garbage'], hook = probe()
    gc.garbage.append(hook)
    probes['static type'], _ast.Tuple.probe = probe()
    probes['warning filter'], hook = probe()
    category = type('Category', (Warning,), {'hook': hook})
    _warnings.filters.append(('ignore', None, category, None, 0))
    probes['profile'], hook = probe()
    sys.setprofile(hook)
probes = {}
register()
";

        let main = Interpreter::without_stdlib(Default::default());
        let mut found = Vec::new();
        for _ in 0..3 {
            let sub = main.create_subinterpreter();
            let probes = sub.enter(|vm| {
                let scope = vm.new_scope_with_builtins();
                run(vm, &scope, SOURCE);
                let probes = scope.globals.get_item("probes", vm).unwrap();
                let probes = probes.downcast::<crate::builtins::PyDict>().unwrap();
                let weakrefs: Vec<_> = (&probes)
                    .into_iter()
                    .map(|(root, probe)| {
                        let root = root.downcast_ref::<PyStr>().unwrap().to_string();
                        (root, probe.downgrade(None, vm).unwrap())
                    })
                    .collect();
                probes.clear();
                vm.state.gc.collect_force(2);
                for (root, weakref) in &weakrefs {
                    assert!(
                        weakref.upgrade().is_some(),
                        "{root} does not hold its probe"
                    );
                }
                weakrefs
            });
            let state = sub.global_state.clone();
            sub.finalize(None);

            let alive: Vec<_> = probes
                .iter()
                .filter(|(_, weakref)| weakref.upgrade().is_some())
                .map(|(root, _)| root)
                .collect();
            assert!(alive.is_empty(), "still alive: {alive:?}");
            drop(probes);

            // What the state itself holds until it is freed, such as the empty
            // namespaces of static types, is still tracked. Without the state,
            // only a cycle keeps any of it alive.
            let mut left = state.gc.get_objects(None);
            found.push(left.len());
            drop(state);
            loop {
                let before = left.len();
                left.retain(|obj| obj.strong_count() > 1);
                if left.len() == before {
                    break;
                }
            }
            let left: Vec<_> = left.iter().map(|obj| obj.class().name()).collect();
            assert!(left.is_empty(), "leaked: {left:?}");
        }
        assert!(
            found.iter().all(|&count| count == found[0]),
            "objects still tracked, by round: {found:?}"
        );
    }

    /// The last collections run finalizers while attributes of built-in types
    /// and the warnings state are still there.
    #[test]
    fn last_collection_runs_finalizers() {
        // Only the codec registry holds the first object, and only a static type
        // the second, so no earlier collection frees them. By then the builtins
        // are gone, so they bring what they use.
        const SOURCE: &str = "\
import sys, _ast, _codecs, _warnings
class Late:
    def __del__(self, warn=_warnings.warn, str=str, dict=dict, repr=repr, log=log, sys=sys,
                Exception=Exception, AttributeError=AttributeError):
        log.append(str.upper(self.name))
        log.append(dict(late=1).get('late'))
        log.append('x'.join(['a', 'b']))
        warn('late warning')
        log.append('warned')
        try:
            repr(sys)
        except Exception:
            pass
        try:
            self.missing
        except AttributeError:
            log.append('caught')
def late(name):
    late = Late()
    late.name = name
    late.hook = lambda name: late
    return late
_codecs.register(late('codec').hook)
_ast.Tuple.late = late('type')
";
        let main = Interpreter::without_stdlib(Default::default());
        let log = main.enter(|vm| vm.ctx.new_list(Vec::new()));
        let sub = main.create_subinterpreter();
        sub.enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            scope
                .globals
                .set_item("log", log.clone().into(), vm)
                .unwrap();
            run(vm, &scope, SOURCE);
            vm.state.gc.collect_force(2);
            vm.finalize_modules();
            assert!(log.borrow_vec().is_empty());
        });
        sub.finalize(None);
        main.enter(|vm| {
            let log = log.as_object().repr(vm).unwrap();
            assert_eq!(
                log.as_wtf8(),
                "['CODEC', 1, 'axb', 'warned', 'caught', \
                 'TYPE', 1, 'axb', 'warned', 'caught']"
            );
        });
    }

    /// The number of interpreters alive at once bounds how many lists exist, not
    /// the number ever created.
    #[test]
    fn gc_lists_are_reused_by_later_interpreters() {
        run_alone("gc_lists_are_reused_by_later_interpreters", || {
            let main = Interpreter::without_stdlib(Default::default());
            let mut owners = std::collections::HashSet::new();
            for _ in 0..200 {
                let sub = main.create_subinterpreter();
                owners.insert(sub.enter(|vm| vm.ctx.new_list(Vec::new()).as_object().gc_owner()));
            }
            assert_eq!(owners.len(), 1);
        });
    }

    /// Two interpreters can be collecting at the same time: neither makes the
    /// other's collection a no-op, and both get to stop the world.
    #[cfg(feature = "threading")]
    #[test]
    fn interpreters_collect_concurrently() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let workers = [&main, &sub].map(|interpreter| {
            let thread_vm = interpreter.enter(|vm| {
                vm.state.gc.disable();
                vm.new_thread()
            });
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    vm.state.gc.collect_force(2);
                    for _ in 0..200 {
                        let cycle = vm.ctx.new_list(Vec::new());
                        cycle.borrow_vec_mut().push(cycle.clone().into());
                        drop(cycle);
                        assert_eq!(vm.state.gc.collect_force(2).collected, 1);
                    }
                });
            })
        });
        for worker in workers {
            worker.join().expect("collecting worker panicked");
        }
    }

    /// Each interpreter has its own exception types, collects them, and finds
    /// none of what another one stores on its own.
    #[test]
    fn interpreter_cells_hold_a_type_per_interpreter() {
        let types = |vm: &VirtualMachine| {
            [
                crate::buffer::struct_error_type(vm),
                crate::exception_group::exception_group(vm),
            ]
        };
        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let main_types = main.enter(types);
        let refs = sub.enter(|vm| {
            types(vm)
                .into_iter()
                .zip(types(vm))
                .zip(&main_types)
                .map(|((typ, again), main_type)| {
                    assert!(typ.is(&again));
                    assert!(!typ.is(main_type));
                    // This changes the `bool` slot of the type.
                    let value: PyObjectRef = vm.ctx.new_int(0).into();
                    typ.as_object().set_attr("__bool__", value, vm).unwrap();
                    typ.as_object().downgrade(None, vm).unwrap()
                })
                .collect::<Vec<_>>()
        });
        main.enter(|vm| {
            for typ in &main_types {
                assert!(typ.as_object().get_attr("__bool__", vm).is_err());
                assert!(typ.slots().as_number.boolean.load().is_none());
            }
        });
        assert!(refs.iter().all(|typ| !typ.is_dead()));
        sub.finalize(None);
        assert!(refs.iter().all(|typ| typ.is_dead()));
    }

    /// A type that only its cell and its own attributes refer to is freed with
    /// its interpreter.
    #[test]
    fn interpreter_cell_type_with_getset_is_freed() {
        use crate::builtins::{PyBaseExceptionRef, PyType, PyTypeRef};
        use crate::vm::InterpreterCell;

        static CELL: InterpreterCell<PyTypeRef> = InterpreterCell::new();

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let typ = sub.enter(|vm| {
            let typ = CELL.get_or_init(vm, || {
                let ctx = &vm.ctx;
                let typ = PyType::new_simple_heap("E", ctx.exceptions.exception_type, ctx).unwrap();
                let getter = |exc: PyBaseExceptionRef| exc.get_arg(0);
                let value = ctx.new_readonly_getset("value", &typ, getter);
                typ.set_attr(ctx.intern_str("value"), value.into());
                typ
            });
            typ.as_object().downgrade(None, vm).unwrap()
        });
        assert!(!typ.is_dead());
        sub.finalize(None);
        assert!(typ.is_dead());
    }

    /// An assignment to a static type takes its version away in every
    /// interpreter, but reaches only the subclasses in the assigning one.
    #[test]
    fn assignment_to_static_type_invalidates_own_subclasses() {
        use crate::builtins::{PyType, PyTypeRef};

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let node = |vm: &VirtualMachine| -> PyTypeRef {
            let module = vm.import("_ast", 0).unwrap();
            module.get_attr("AST", vm).unwrap().downcast().unwrap()
        };
        let main_node = main.enter(node);
        let sub_node = sub.enter(node);
        assert!(main_node.is(&sub_node));

        let assign = |interpreter: &Interpreter, value: i32| {
            interpreter.enter(|vm| {
                let value: PyObjectRef = vm.ctx.new_int(value).into();
                main_node.as_object().set_attr("probe", value, vm).unwrap();
            });
        };
        let main_type =
            main.enter(|vm| PyType::new_simple_heap("Main", &main_node, &vm.ctx).unwrap());
        let inherited = || {
            main.enter(|vm| {
                let value = main_type.as_object().get_attr("probe", vm).unwrap();
                value.try_to_value::<i32>(vm).unwrap()
            })
        };
        assign(&main, 1);
        assert_eq!(inherited(), 1);
        assign(&sub, 2);
        assert_eq!(inherited(), 1);
        assign(&main, 3);
        assert_eq!(inherited(), 3);
    }

    /// A native thread that is attached to `interpreter` and reaches no
    /// safepoint until the returned sender is dropped.
    #[cfg(feature = "threading")]
    fn attach_without_safepoint(
        interpreter: &Interpreter,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (release, released) = std::sync::mpsc::channel();
        let (attached, is_attached) = std::sync::mpsc::channel();
        let thread_vm = interpreter.enter(VirtualMachine::new_thread);
        let worker = std::thread::spawn(move || {
            thread_vm.run(|_| {
                attached.send(()).unwrap();
                let _: Result<(), _> = released.recv();
            });
        });
        is_attached.recv().unwrap();
        (release, worker)
    }

    /// Longer than any wait that ends, for one whose failure is not ending.
    #[cfg(feature = "threading")]
    const HANG: core::time::Duration = core::time::Duration::from_secs(60);

    /// A collection waits for the threads of its own interpreter only.
    #[cfg(feature = "threading")]
    #[test]
    fn collection_does_not_wait_for_another_interpreter() {
        run_alone("collection_does_not_wait_for_another_interpreter", || {
            let main = Interpreter::without_stdlib(Default::default());
            let sub = main.create_subinterpreter();
            let (release, busy) = attach_without_safepoint(&sub);

            let (done, is_done) = std::sync::mpsc::channel();
            let thread_vm = main.enter(VirtualMachine::new_thread);
            let collector = std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    vm.state.gc.disable();
                    vm.state.gc.collect_force(2);
                    let cycle = vm.ctx.new_list(Vec::new());
                    cycle.borrow_vec_mut().push(cycle.clone().into());
                    drop(cycle);
                    // Both stops of a collection that finds garbage.
                    done.send(vm.state.gc.collect_force(2).collected).unwrap();
                });
            });
            let collected = is_done.recv_timeout(HANG);
            drop(release);
            busy.join().unwrap();
            collector.join().unwrap();
            assert_eq!(collected, Ok(1), "the collection waited");
        });
    }

    /// Only a stop of every interpreter holds back new ones.
    #[cfg(feature = "threading")]
    #[test]
    fn interpreters_are_created_while_one_is_stopped() {
        use crate::vm::stop_the_world::StopTheWorldGroup;

        run_alone("interpreters_are_created_while_one_is_stopped", || {
            let main = Interpreter::without_stdlib(Default::default());
            let (created, is_created) = std::sync::mpsc::channel();
            let result = main.enter(|vm| {
                let mut stopped = StopTheWorldGroup::one(vm.state.clone());
                let creator = std::thread::spawn(move || {
                    let other = Interpreter::without_stdlib(Default::default());
                    created.send(other.id()).unwrap();
                });
                let result = is_created.recv_timeout(HANG);
                stopped.restart();
                creator.join().unwrap();
                result
            });
            assert!(result.is_ok(), "creating an interpreter waited");
        });
    }

    #[cfg(feature = "threading")]
    #[test]
    fn two_interpreters_are_stopped_at_the_same_time() {
        use crate::vm::stop_the_world::StopTheWorldGroup;

        run_alone("two_interpreters_are_stopped_at_the_same_time", || {
            let main = Interpreter::without_stdlib(Default::default());
            let sub = main.create_subinterpreter();
            let (to_sub, from_main) = std::sync::mpsc::channel();
            let (to_main, from_sub) = std::sync::mpsc::channel();
            let workers = [(&main, to_sub, from_sub), (&sub, to_main, from_main)].map(
                |(interpreter, stopped, other_stopped)| {
                    let thread_vm = interpreter.enter(VirtualMachine::new_thread);
                    std::thread::spawn(move || {
                        thread_vm.run(|vm| {
                            let mut group = StopTheWorldGroup::one(vm.state.clone());
                            stopped.send(()).unwrap();
                            let result = other_stopped.recv_timeout(HANG);
                            group.restart();
                            result
                        })
                    })
                },
            );
            for worker in workers {
                assert_eq!(worker.join().unwrap(), Ok(()));
            }
        });
    }

    /// A stop of every interpreter waits for one of a single interpreter to end,
    /// and the reverse.
    #[cfg(feature = "threading")]
    #[test]
    fn stops_wait_for_the_stop_in_progress() {
        run_alone(
            "stops_wait_for_the_stop_in_progress",
            check_stops_wait_for_the_stop_in_progress,
        );
    }

    #[cfg(feature = "threading")]
    fn check_stops_wait_for_the_stop_in_progress() {
        use crate::vm::{
            StopTheWorldPermit,
            stop_the_world::StopTheWorldGroup,
            thread::{ThreadState, current_thread_slot},
        };
        use alloc::sync::Arc;
        use core::sync::atomic::AtomicBool;

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let main_state = &main.global_state;
        for (first_all, second_all) in [(false, true), (true, false), (true, true)] {
            let restarted = Arc::new(AtomicBool::new(false));
            let acquired = Arc::new(AtomicBool::new(false));
            let (send_slot, slot) = std::sync::mpsc::channel();
            let (go, start) = std::sync::mpsc::channel();
            let thread_vm = sub.enter(VirtualMachine::new_thread);
            let waiter = std::thread::spawn({
                let restarted = restarted.clone();
                let acquired = acquired.clone();
                move || {
                    thread_vm.run(|vm| {
                        send_slot.send(current_thread_slot().unwrap()).unwrap();
                        start.recv().unwrap();
                        let mut second = if second_all {
                            StopTheWorldGroup::new()
                        } else {
                            StopTheWorldGroup::one(vm.state.clone())
                        };
                        let waited = restarted.load(Ordering::Acquire);
                        acquired.store(true, Ordering::Release);
                        second.restart();
                        waited
                    })
                }
            });
            let slot = slot.recv().unwrap();

            // Only the locks of a stop of all: the waiter has to stay attached
            // until it requests its own stop.
            let first = first_all.then(StopTheWorldPermit::acquire_all);
            if !first_all {
                main_state.stop_the_world.stop_the_world(main_state);
            }
            go.send(()).unwrap();
            // It detaches to wait.
            while slot.state.load(Ordering::Acquire) == ThreadState::Attached as i32
                && !acquired.load(Ordering::Acquire)
            {
                std::thread::yield_now();
            }
            restarted.store(true, Ordering::Release);
            drop(first);
            if !first_all {
                main_state.stop_the_world.start_the_world(main_state);
            }
            assert!(
                waiter.join().unwrap(),
                "first stops all: {first_all}, second stops all: {second_all}"
            );
        }
    }

    /// The count another interpreter's collection keeps in the header of one of
    /// its objects is none of this interpreter's business.
    #[test]
    fn collection_leaves_the_counts_of_another_interpreter_alone() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let foreign = sub.enter(|vm| {
            vm.state.gc.disable();
            vm.ctx.new_list(Vec::new())
        });
        main.enter(|vm| {
            let holder = vm.ctx.new_list(vec![foreign.clone().into()]);
            // As if `sub` were in the middle of a collection.
            let obj = foreign.as_object();
            obj.start_gc_refs(obj.strong_count());
            let before = obj.gc_refs();
            vm.state.gc.collect_force(2);
            let after = obj.gc_refs();
            let is_collecting = obj.is_gc_collecting();
            obj.end_gc_refs();
            assert_eq!((after, is_collecting), (before, true));
            assert_eq!(holder.borrow_vec().len(), 1);
        });
    }

    /// Two interpreters collect at the same time while an object of one holds the
    /// only references to objects of the other. Neither takes the other's count
    /// for its own, so nothing alive is cleared, and both find their garbage.
    #[cfg(feature = "threading")]
    #[test]
    fn concurrent_collections_keep_objects_another_interpreter_holds() {
        use alloc::sync::Arc;
        use core::sync::atomic::AtomicBool;

        fn cycle(vm: &VirtualMachine) -> PyObjectRef {
            let list = vm.ctx.new_list(Vec::new());
            list.borrow_vec_mut().push(list.clone().into());
            list.into()
        }

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        // Each is a cycle, so only its reference count tells it is alive.
        let foreign: Vec<_> = sub.enter(|vm| (0..1000).map(|_| cycle(vm)).collect());
        // Scanning the rest of the heap keeps `main` between counting what its
        // objects reference and finding which are reachable, while `sub`
        // finishes whole collections.
        let (holder, _ballast) = main.enter(|vm| {
            let ballast = || (0..50_000).map(|_| cycle(vm)).collect::<Vec<_>>();
            let before = ballast();
            let holder = vm.ctx.new_list(foreign);
            (holder, (before, ballast()))
        });
        let done = Arc::new(AtomicBool::new(false));

        let workers = [&main, &sub].map(|interpreter| {
            let thread_vm = interpreter.enter(|vm| {
                vm.state.gc.disable();
                vm.state.gc.collect_force(2);
                vm.new_thread()
            });
            let done = done.clone();
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    let is_main = vm.state.is_main;
                    let _done = scopeguard::guard((), |()| {
                        if is_main {
                            done.store(true, Ordering::Release);
                        }
                    });
                    let mut rounds = 0;
                    while if is_main {
                        rounds < 20
                    } else {
                        !done.load(Ordering::Acquire)
                    } {
                        rounds += 1;
                        drop(cycle(vm));
                        assert_eq!(vm.state.gc.collect_force(2).collected, 1);
                    }
                });
            })
        });
        for worker in workers {
            worker.join().expect("collecting worker panicked");
        }
        for item in holder.borrow_vec().iter() {
            let list = item.downcast_ref::<crate::builtins::PyList>().unwrap();
            assert_eq!(list.borrow_vec().len(), 1);
            assert_eq!(item.strong_count(), 2);
        }
    }

    /// The runtime can own a subinterpreter by id and hand it back on destroy.
    #[cfg(feature = "threading")]
    #[test]
    fn runtime_owned_interpreter_lifecycle() {
        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let id = sub.id();

        assert_eq!(runtime::store_owned_interpreter(sub), id);
        assert!(runtime::is_owned_interpreter(id));
        assert!(runtime::lookup_interpreter(id).is_some());
        // The owned table is process-global and other tests store into it in
        // parallel, so only this entry's own membership is deterministic.
        assert!(runtime::owned_interpreter_count() >= 1);

        // Reclaiming removes ownership but keeps the interpreter alive while the
        // returned handle is held.
        let reclaimed = runtime::take_owned_interpreter(id).expect("owned by runtime");
        assert_eq!(reclaimed.id(), id);
        assert!(!runtime::is_owned_interpreter(id));
        assert!(runtime::lookup_interpreter(id).is_some());
        assert!(runtime::take_owned_interpreter(id).is_none());

        // Dropping the reclaimed handle releases it.
        drop(reclaimed);
        wait_until_unregistered(id);
    }

    /// `create_owned_subinterpreter` stores the sub and returns only its id.
    #[cfg(feature = "threading")]
    #[test]
    fn create_owned_subinterpreter_returns_id() {
        let main = Interpreter::without_stdlib(Default::default());
        let id = main.create_owned_subinterpreter();
        assert!(runtime::is_owned_interpreter(id));
        assert_ne!(id, main.id());

        let sub = runtime::take_owned_interpreter(id).expect("owned by runtime");
        assert_eq!(sub.id(), id);
        assert!(!sub.is_main());
    }

    /// Finalizing one embedded runtime must leave another runtime's owned
    /// subinterpreters alone.
    #[cfg(feature = "threading")]
    #[test]
    fn owned_subinterpreter_cleanup_is_scoped_to_its_runtime() {
        let main1 = Interpreter::without_stdlib(Default::default());
        let main2 = Interpreter::without_stdlib(Default::default());
        let sub1 = main1.create_owned_subinterpreter();
        let sub2 = main2.create_owned_subinterpreter();

        main1.enter(finalize_subinterpreters);

        assert!(!runtime::is_owned_interpreter(sub1));
        assert!(runtime::is_owned_interpreter(sub2));

        let sub2 = runtime::take_owned_interpreter(sub2).expect("owned by second runtime");
        let _ = sub2.finalize(None);
    }

    /// A collection does not stop other interpreters, and is safe while one of
    /// them keeps allocating and collecting.
    #[cfg(all(feature = "threading", feature = "rustpython-compiler"))]
    #[test]
    fn gc_collect_is_safe_while_another_interpreter_runs() {
        use crate::compiler::Mode;
        use alloc::sync::Arc;
        use core::{
            sync::atomic::{AtomicBool, Ordering},
            time::Duration,
        };
        use std::time::Instant;

        // Each interpreter churns reference cycles so both have tracked objects.
        const CHURN: &str = "\
for _ in range(40):
    a = {}
    b = {'peer': a}
    a['peer'] = b
";

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let stop = Arc::new(AtomicBool::new(false));

        let run_source = |vm: &VirtualMachine, source: &str| {
            let scope = vm.new_scope_with_builtins();
            let code = vm
                .compile(source, Mode::Exec, "<churn>")
                .map_err(|err| err.into_pyexception(vm, Some(source)))
                .unwrap();
            vm.run_code_obj(code, scope).unwrap();
        };

        // Subinterpreter thread: allocate cycles continuously.
        let stop_worker = Arc::clone(&stop);
        let churner = sub.enter(|vm| {
            let thread_vm = vm.new_thread();
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    while !stop_worker.load(Ordering::Acquire) {
                        run_source(vm, CHURN);
                    }
                });
            })
        });

        // Main interpreter: force collections while the sub keeps mutating.
        main.enter(|vm| {
            run_source(vm, CHURN);
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut collections = 0;
            while Instant::now() < deadline && collections < 20 {
                vm.state.gc.collect_force(2);
                collections += 1;
            }
            assert!(collections > 0);
        });

        stop.store(true, Ordering::Release);
        churner.join().expect("churn worker panicked");
    }

    /// A thread entered in one interpreter can park another interpreter's
    /// threads, which fork and finalization rely on.
    #[cfg(all(feature = "threading", feature = "rustpython-compiler"))]
    #[test]
    fn stop_the_world_parks_threads_of_another_interpreter() {
        use crate::compiler::Mode;
        use alloc::sync::Arc;
        use core::{
            sync::atomic::{AtomicBool, AtomicU64, Ordering},
            time::Duration,
        };

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let sub_state = sub.enter(|vm| vm.state.clone());

        let progress = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        // Sub-interpreter worker: runs bytecode (so it reaches safepoints) and
        // reports progress every iteration.
        let progress_worker = Arc::clone(&progress);
        let stop_worker = Arc::clone(&stop);
        let worker = sub.enter(|vm| {
            let thread_vm = vm.new_thread();
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    let source = "x = 1 + 1\n";
                    let code = vm
                        .compile(source, Mode::Exec, "<spin>")
                        .map_err(|err| err.into_pyexception(vm, Some(source)))
                        .unwrap();
                    while !stop_worker.load(Ordering::Acquire) {
                        let scope = vm.new_scope_with_builtins();
                        vm.run_code_obj(code.clone(), scope).unwrap();
                        progress_worker.fetch_add(1, Ordering::Release);
                    }
                });
            })
        });

        // Wait until the worker is actually running.
        while progress.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }

        main.enter(|_vm| {
            // Stop the *subinterpreter* from a thread whose current interpreter
            // is main — the cross-interpreter stop a fork performs.
            sub_state.stop_the_world.stop_the_world(&sub_state);

            let parked_at = progress.load(Ordering::Acquire);
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(
                progress.load(Ordering::Acquire),
                parked_at,
                "subinterpreter thread kept running while its world was stopped"
            );

            sub_state.stop_the_world.start_the_world(&sub_state);
        });

        // After restart the worker makes progress again.
        let resumed_from = progress.load(Ordering::Acquire);
        while progress.load(Ordering::Acquire) == resumed_from {
            std::thread::yield_now();
        }

        stop.store(true, Ordering::Release);
        worker.join().expect("worker panicked");
    }

    /// `STOP_BIT` is process-wide and `start_the_world` in any interpreter
    /// clears it. A worker must still park from its own `stop_requested`.
    #[cfg(all(feature = "threading", feature = "rustpython-compiler"))]
    #[test]
    fn stop_the_world_parks_when_global_stop_bit_is_cleared() {
        use crate::compiler::Mode;
        use alloc::sync::Arc;
        use core::{
            sync::atomic::{AtomicBool, AtomicU64, Ordering},
            time::Duration,
        };

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let sub_state = sub.enter(|vm| vm.state.clone());

        let progress = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let flip = Arc::new(AtomicBool::new(true));

        let progress_worker = Arc::clone(&progress);
        let stop_worker = Arc::clone(&stop);
        let worker = sub.enter(|vm| {
            let thread_vm = vm.new_thread();
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    let source = "x = 1 + 1\n";
                    let code = vm
                        .compile(source, Mode::Exec, "<spin>")
                        .map_err(|err| err.into_pyexception(vm, Some(source)))
                        .unwrap();
                    while !stop_worker.load(Ordering::Acquire) {
                        let scope = vm.new_scope_with_builtins();
                        vm.run_code_obj(code.clone(), scope).unwrap();
                        progress_worker.fetch_add(1, Ordering::Release);
                    }
                });
            })
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while progress.load(Ordering::Acquire) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "worker never started making progress"
            );
            std::thread::yield_now();
        }

        let flip_flag = Arc::clone(&flip);
        let flicker_cycles = Arc::new(AtomicU64::new(0));
        let flicker_cycles_thread = Arc::clone(&flicker_cycles);
        let flicker = std::thread::spawn(move || {
            while flip_flag.load(Ordering::Acquire) {
                crate::signal::set_stop_bit();
                crate::signal::clear_stop_bit();
                flicker_cycles_thread.fetch_add(1, Ordering::Release);
            }
        });

        while flicker_cycles.load(Ordering::Acquire) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "STOP_BIT flicker never ran"
            );
            std::thread::yield_now();
        }

        // Stop from a thread of its own so a hang fails the test instead of
        // stalling the suite. Keep flickering until after the stop completes.
        let (tx, rx) = std::sync::mpsc::channel();
        let stopper = std::thread::spawn(move || {
            sub_state.stop_the_world.stop_the_world(&sub_state);
            let stopped = tx.send(());
            (sub_state, stopped)
        });

        let stopped = rx.recv_timeout(Duration::from_secs(10));

        let parked_at = progress.load(Ordering::Acquire);
        std::thread::sleep(Duration::from_millis(50));
        let parked_after = progress.load(Ordering::Acquire);

        // Release before joining: if the stop hung, stopping the worker lets
        // its slot go away so the stopper can finish.
        flip.store(false, Ordering::Release);
        if stopped.is_err() {
            stop.store(true, Ordering::Release);
        }
        flicker.join().expect("stop-bit flicker panicked");
        let (stop_state, sent) = stopper.join().expect("stopper panicked");
        if stopped.is_ok() {
            stop_state.stop_the_world.start_the_world(&stop_state);
        }
        sent.expect("send");
        assert!(
            stopped.is_ok(),
            "stop-the-world hung while STOP_BIT was flickering"
        );
        assert_eq!(
            parked_after, parked_at,
            "subinterpreter thread kept running after STOP_BIT was cleared"
        );

        let resumed_from = progress.load(Ordering::Acquire);
        let resume_deadline = std::time::Instant::now() + Duration::from_secs(10);
        while progress.load(Ordering::Acquire) == resumed_from {
            assert!(
                std::time::Instant::now() < resume_deadline,
                "worker never resumed after start_the_world"
            );
            std::thread::yield_now();
        }

        stop.store(true, Ordering::Release);
        worker.join().expect("worker panicked");
    }

    /// Per-thread `stop_requested` must trip the eval breaker on its own.
    /// Do not touch or assert the process-wide eval-breaker word: other tests
    /// in this process may be flickering `STOP_BIT` at the same time.
    #[cfg(feature = "threading")]
    #[test]
    fn eval_breaker_tripped_when_stop_requested() {
        let interp = Interpreter::without_stdlib(Default::default());
        interp.enter(|vm| {
            crate::signal::clear_eval_breaker_for_test();
            assert!(
                crate::vm::thread::set_stop_requested_for_current_thread(true),
                "current thread has no stop_requested flag"
            );
            let tripped = vm.eval_breaker_tripped();
            crate::vm::thread::set_stop_requested_for_current_thread(false);
            assert!(tripped);
        });
    }

    /// Entering a subinterpreter from inside the parent's `enter` must attach
    /// the subinterpreter's thread slot (and detach the parent's). Otherwise the
    /// thread runs the sub's bytecode with a DETACHED slot, and a collector
    /// stopping that interpreter force-parks the slot and wrongly concludes the
    /// world is stopped while this thread keeps mutating objects.
    #[cfg(all(feature = "threading", feature = "rustpython-compiler"))]
    #[test]
    fn nested_enter_of_subinterpreter_is_stoppable() {
        use crate::compiler::Mode;
        use alloc::sync::Arc;
        use core::{
            sync::atomic::{AtomicBool, AtomicU64, Ordering},
            time::Duration,
        };

        let main = Interpreter::without_stdlib(Default::default());
        let sub = main.create_subinterpreter();
        let sub_state = sub.enter(|vm| vm.state.clone());

        let progress = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        // Worker runs the SUB nested inside an active MAIN section.
        let progress_worker = Arc::clone(&progress);
        let stop_worker = Arc::clone(&stop);
        let main_vm = main.enter(|vm| vm.new_thread());
        let sub_vm = sub.enter(|vm| vm.new_thread());
        let worker = std::thread::spawn(move || {
            main_vm.run(|_main| {
                sub_vm.run(|vm| {
                    let source = "x = 1 + 1\n";
                    let code = vm
                        .compile(source, Mode::Exec, "<nested>")
                        .map_err(|err| err.into_pyexception(vm, Some(source)))
                        .unwrap();
                    while !stop_worker.load(Ordering::Acquire) {
                        let scope = vm.new_scope_with_builtins();
                        vm.run_code_obj(code.clone(), scope).unwrap();
                        progress_worker.fetch_add(1, Ordering::Release);
                    }
                });
            });
        });

        while progress.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }

        sub_state.stop_the_world.stop_the_world(&sub_state);
        let parked_at = progress.load(Ordering::Acquire);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            progress.load(Ordering::Acquire),
            parked_at,
            "nested subinterpreter thread kept running while the sub's world was stopped"
        );
        sub_state.stop_the_world.start_the_world(&sub_state);

        let resumed_from = progress.load(Ordering::Acquire);
        while progress.load(Ordering::Acquire) == resumed_from {
            std::thread::yield_now();
        }

        stop.store(true, Ordering::Release);
        worker.join().expect("nested worker panicked");
    }

    #[cfg(feature = "threading")]
    #[test]
    fn nested_enter_restores_detached_state() {
        use super::super::thread::{ThreadState, current_thread_slot};
        use alloc::sync::Arc;
        use core::panic::AssertUnwindSafe;
        use std::panic::{catch_unwind, resume_unwind};

        let main = Interpreter::without_stdlib(Default::default());
        main.enter(|vm| {
            let parent_slot = current_thread_slot().unwrap();
            let sub = vm.allow_threads(|| {
                let sub = main.create_subinterpreter();
                assert_ne!(
                    parent_slot.state.load(Ordering::Acquire),
                    ThreadState::Attached as i32,
                );
                sub
            });
            for nested in [&main, &sub] {
                for unwind in [false, true] {
                    vm.allow_threads(|| {
                        let result = catch_unwind(AssertUnwindSafe(|| {
                            nested.enter(|_| {
                                assert_eq!(
                                    current_thread_slot().unwrap().state.load(Ordering::Acquire),
                                    ThreadState::Attached as i32,
                                );
                                if unwind {
                                    resume_unwind(Box::new(()));
                                }
                            });
                        }));
                        assert_eq!(result.is_err(), unwind);
                        assert!(Arc::ptr_eq(&current_thread_slot().unwrap(), &parent_slot));
                        // A concurrent collector may have suspended the detached slot.
                        assert_ne!(
                            parent_slot.state.load(Ordering::Acquire),
                            ThreadState::Attached as i32,
                        );
                    });
                    assert_eq!(
                        parent_slot.state.load(Ordering::Acquire),
                        ThreadState::Attached as i32,
                    );
                }
            }
        });
    }

    /// A thread blocked on a detaching lock must not stall stop-the-world.
    ///
    /// Blocking on a lock reaches no safepoint, so an interpreter thread that
    /// waits while attached is a thread the world can never stop — and the
    /// lock it waits for is routinely one a stopped thread holds, which is the
    /// deadlock. The waiter therefore leaves its interpreter for the wait.
    #[cfg(feature = "threading")]
    #[test]
    fn a_thread_blocked_on_a_lock_does_not_stall_stop_the_world() {
        use super::super::thread::ThreadState;
        use crate::common::lock::PyDetachingRwLock;
        use alloc::sync::Arc;
        use core::{
            sync::atomic::{AtomicU64, Ordering},
            time::Duration,
        };

        let interp = Interpreter::without_stdlib(Default::default());
        let state = interp.enter(|vm| vm.state.clone());

        let lock: Arc<PyDetachingRwLock<()>> = Arc::new(PyDetachingRwLock::new(()));
        // The worker's thread id, published from inside the interpreter. No
        // thread has id 0, so it doubles as "not registered yet".
        let worker_ident = Arc::new(AtomicU64::new(0));

        // Held for the whole test, so the worker below blocks and stays blocked.
        let held = lock.write();

        let worker_lock = Arc::clone(&lock);
        let published_ident = Arc::clone(&worker_ident);
        let worker = interp.enter(|vm| {
            let thread_vm = vm.new_thread();
            std::thread::spawn(move || {
                thread_vm.run(|_vm| {
                    published_ident.store(crate::stdlib::_thread::get_ident(), Ordering::Release);
                    let _read = worker_lock.read();
                });
            })
        });

        // Wait for the worker to have blocked, not merely to have been scheduled
        // to. It publishes its id while attached, so that slot reaching DETACHED
        // is the contended acquire leaving the interpreter — the state this test
        // is about. A sleep here would let the stop below complete with no
        // blocked waiter at all, and pass without testing anything.
        //
        // Bounded, so an acquire that never detaches fails the test instead of
        // hanging it, as the timeout on the stop below does.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let blocked_detached = |ident| {
            state.thread_frames.lock().get(&ident).is_some_and(|slot| {
                slot.state.load(Ordering::Acquire) == ThreadState::Detached as i32
            })
        };
        loop {
            match worker_ident.load(Ordering::Acquire) {
                ident if ident != 0 && blocked_detached(ident) => break,
                _ => assert!(
                    std::time::Instant::now() < deadline,
                    "the worker never detached for the contended acquire"
                ),
            }
            std::thread::yield_now();
        }

        // Stop from a thread of its own so that a stop that never completes
        // fails the test instead of hanging it.
        let (tx, rx) = std::sync::mpsc::channel();
        let stop_state = state;
        let stopper = std::thread::spawn(move || {
            stop_state.stop_the_world.stop_the_world(&stop_state);
            let stopped = tx.send(());
            stop_state.stop_the_world.start_the_world(&stop_state);
            stopped
        });

        let stopped = rx.recv_timeout(Duration::from_secs(10));

        // Release before any assertion: the worker has to finish for the
        // stopper to be joinable, and for the test to end at all.
        drop(held);
        assert!(
            stopped.is_ok(),
            "stop-the-world did not complete while a thread was blocked on a lock"
        );
        stopper.join().expect("stopper panicked").expect("send");
        worker.join().expect("worker panicked");
    }

    /// A callback reaching Python from inside a detached call waits for the
    /// world to start again.
    ///
    /// Detaching for a blocking call is what lets stop-the-world count this
    /// thread as parked. A callback that runs Python from in there — an SSL
    /// handshake reaching a Python `sni_callback`, say — would run on a thread
    /// the requester believes is stopped, so it has to attach first, and
    /// attaching while the world is stopped means waiting.
    #[cfg(feature = "threading")]
    #[test]
    fn a_callback_inside_a_detached_call_waits_for_the_world() {
        use alloc::sync::Arc;
        use core::{
            sync::atomic::{AtomicBool, Ordering},
            time::Duration,
        };

        let interp = Interpreter::without_stdlib(Default::default());
        let state = interp.enter(|vm| vm.state.clone());

        let detached = Arc::new(AtomicBool::new(false));
        let ran = Arc::new(AtomicBool::new(false));
        let go = Arc::new(AtomicBool::new(false));

        let worker_detached = Arc::clone(&detached);
        let worker_ran = Arc::clone(&ran);
        let worker_go = Arc::clone(&go);
        let worker = interp.enter(|vm| {
            let thread_vm = vm.new_thread();
            std::thread::spawn(move || {
                thread_vm.run(|vm| {
                    vm.allow_threads(|| {
                        worker_detached.store(true, Ordering::Release);
                        // Spinning here is spinning *detached*, which is what a
                        // blocking call looks like to the requester: it marks
                        // this thread SUSPENDED and the stop completes.
                        while !worker_go.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                        vm.attach_for_callback(|| worker_ran.store(true, Ordering::Release));
                    });
                });
            })
        });

        while !detached.load(Ordering::Acquire) {
            std::thread::yield_now();
        }

        // Stop from a thread of its own so that a stop that never completes
        // fails the test instead of hanging it.
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let stop_state = state;
        let stopper = std::thread::spawn(move || {
            stop_state.stop_the_world.stop_the_world(&stop_state);
            stopped_tx.send(()).expect("send");
            release_rx.recv().expect("recv");
            stop_state.stop_the_world.start_the_world(&stop_state);
        });

        stopped_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("stop-the-world did not complete");

        // The world is stopped; turn the worker loose at its callback. It has
        // to park instead of running it, so the flag stays clear — give it the
        // time it needs to get there and fail to run.
        go.store(true, Ordering::Release);
        std::thread::sleep(Duration::from_millis(200));
        let ran_while_stopped = ran.load(Ordering::Acquire);

        // Release before asserting: the worker has to finish for the stopper to
        // be joinable, and for the test to end at all.
        release_tx.send(()).expect("send");
        stopper.join().expect("stopper panicked");
        worker.join().expect("worker panicked");

        assert!(
            !ran_while_stopped,
            "a callback ran Python while the world was stopped"
        );
        assert!(
            ran.load(Ordering::Acquire),
            "the callback never ran once the world started again"
        );
    }

    /// The process main id is recorded once and is stable across later creates.
    #[test]
    fn process_main_id_recorded_and_stable() {
        // At least one main exists by now (this one, if not an earlier test), so
        // `get_main()` is populated.
        let main = Interpreter::without_stdlib(Default::default());
        let recorded = runtime::main_interpreter_id().expect("a process main exists");

        // Recording is once-only: further interpreters do not displace it.
        let _sub = main.create_subinterpreter();
        let _main2 = Interpreter::without_stdlib(Default::default());
        assert_eq!(runtime::main_interpreter_id(), Some(recorded));
    }

    /// A second top-level interpreter must keep the first interpreter's hash
    /// secret. Interned strings cache that hash for the whole process.
    #[test]
    fn second_interpreter_reuses_process_hash_secret() {
        let settings = Settings {
            hash_seed: Some(7),
            ..Settings::default()
        };
        let first = Interpreter::without_stdlib(settings);
        first.enter(|vm| {
            vm.ctx
                .intern_str("zz_hash_seed_regression")
                .to_object()
                .hash(vm)
                .unwrap();
        });

        let settings = Settings {
            hash_seed: Some(8),
            ..Settings::default()
        };
        let second = Interpreter::without_stdlib(settings);
        second.enter(|vm| {
            let interned = vm.ctx.intern_str("zz_hash_seed_regression").to_object();
            let dict = vm.ctx.new_dict();
            dict.set_item(&*interned, vm.ctx.new_int(1).into(), vm)
                .unwrap();

            let scope = vm.new_scope_with_builtins();
            scope.globals.set_item("d", dict.into(), vm).unwrap();
            run(
                vm,
                &scope,
                "k = 'zz_hash_seed_' + 'regression'\nresult = k in d\n",
            );
            let result = scope.globals.get_item("result", vm).unwrap();
            assert!(result.try_to_bool(vm).unwrap());
        });
    }

    /// Set and `for` literals become frozenset constants. Materializing them
    /// needs the VM so element hashing can run.
    #[cfg(feature = "compiler")]
    #[test]
    fn new_code_materializes_frozenset_constants() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let source = "\
a = 2 in {1, 2, 3}
n = 0
for e in {1, 2, 3}:
    n += e
";
            let code = crate::compiler::compile(
                source,
                crate::compiler::Mode::Exec,
                "<test>",
                vm.compile_opts(),
            )
            .unwrap();
            let code = vm.new_code(code);
            let scope = vm.new_scope_with_builtins();
            vm.run_code_obj(code, scope.clone()).unwrap();

            let a = scope.globals.get_item("a", vm).unwrap();
            assert!(a.is(&vm.ctx.true_value));
            let n = scope.globals.get_item("n", vm).unwrap();
            assert_eq!(*int::get_value(&n), 6_i32.to_bigint().unwrap());
        })
    }
}
