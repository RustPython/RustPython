mod instructions;

extern crate alloc;

use alloc::fmt;
use core::{mem::ManuallyDrop, ptr::NonNull};
use cranelift::prelude::*;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, ModuleError};
use instructions::FunctionCompiler;
use rustpython_compiler_core::bytecode;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JitCompileError {
    #[error("function can't be jitted")]
    NotSupported,
    #[error("bad bytecode")]
    BadBytecode,
    #[error("error while compiling to machine code: {0}")]
    CraneliftError(Box<ModuleError>),
}

impl From<ModuleError> for JitCompileError {
    fn from(err: ModuleError) -> Self {
        Self::CraneliftError(Box::new(err))
    }
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
#[non_exhaustive]
pub enum JitArgumentError {
    #[error("argument is of wrong type")]
    ArgumentTypeMismatch,
    #[error("wrong number of arguments")]
    WrongNumberOfArguments,
}

/// Which Python object a number in compiled code is.
///
/// Compiled code works with plain numbers, but Python code can tell apart two
/// objects that hold the same number. So each number has an id: the address of its
/// object or, if compiled code has just computed the number and there is no object
/// yet, an odd number that is used only once per call. `ObjectId::is_object` tells
/// them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct ObjectId(i64);

impl ObjectId {
    /// The id of an existing object. Compiled code never accesses the object, and
    /// doesn't keep it alive.
    ///
    /// Used by the caller of compiled code, for arguments and `KnownObjects`.
    #[must_use]
    pub fn of_object<T>(object: NonNull<T>) -> Self {
        let id = Self(object.as_ptr().expose_provenance() as i64);
        assert!(id.is_object(), "objects must have even addresses");
        id
    }

    /// Whether this is the id of an existing object, and so its address. Those are
    /// even, because objects are aligned to more than one byte. The ids of numbers
    /// without an object are odd, see `CallContext`.
    ///
    /// Everything that creates or reads an id relies on this rule.
    const fn is_object(self) -> bool {
        self.0 % 2 == 0
    }

    /// The object with this id, or `None` if it doesn't exist yet.
    ///
    /// Used by the caller of compiled code, to find out which object the result is.
    #[must_use]
    pub fn object<T>(self) -> Option<NonNull<T>> {
        if !self.is_object() {
            return None;
        }
        NonNull::new(core::ptr::with_exposed_provenance_mut(self.0 as usize))
    }
}

/// The objects that compiled code can refer to without getting them as arguments.
/// The caller passes them to [`compile`].
pub struct KnownObjects<'a, C> {
    /// Returns the id of an int or float constant of the function, or `None` if it is
    /// an instance of a subclass. Such a constant can't be compiled, because the
    /// subclass can define its own operators.
    pub constant_id: &'a dyn Fn(&C) -> Option<ObjectId>,
    /// The ids of the ints that exist only once, in order. Compiled code reads from
    /// this list.
    pub small_ints: &'static [ObjectId],
    /// The value of the first one.
    pub min_small_int: i64,
}

impl<C> KnownObjects<'_, C> {
    /// The id of `value`, if it is one of the small ints. Used for values that are
    /// known at compile time.
    fn small_int(&self, value: i64) -> Option<ObjectId> {
        let index = value.checked_sub(self.min_small_int)?;
        self.small_ints.get(usize::try_from(index).ok()?).copied()
    }
}

/// What all compiled functions in one call from Rust share. Each passes the pointer
/// to it on to the functions it calls.
#[repr(C)]
struct CallContext {
    /// The id for the next number that is computed.
    next_id: i64,
}

impl CallContext {
    const NEXT_ID: i32 = core::mem::offset_of!(Self, next_id) as i32;
    const FIRST_ID: i64 = 1;
    const ID_STEP: i64 = 2;

    /// The context for a new call from Rust. Used by both `invoke` methods.
    const fn new() -> Self {
        Self {
            next_id: Self::FIRST_ID,
        }
    }
}

// No id from the counter may look like an object.
const _: () = assert!(
    !ObjectId(CallContext::FIRST_ID).is_object()
        && !ObjectId(CallContext::FIRST_ID + CallContext::ID_STEP).is_object()
);

struct Jit {
    builder_context: FunctionBuilderContext,
    ctx: codegen::Context,
    module: JITModule,
}

impl Jit {
    fn new() -> Self {
        let builder = JITBuilder::new(cranelift_module::default_libcall_names())
            .expect("Failed to build JITBuilder");
        let module = JITModule::new(builder);
        Self {
            builder_context: FunctionBuilderContext::new(),
            ctx: module.make_context(),
            module,
        }
    }

    fn build_function<C: bytecode::Constant>(
        &mut self,
        bytecode: &bytecode::CodeObject<C>,
        args: &[JitType],
        ret: Option<JitType>,
        known_objects: &KnownObjects<'_, C>,
    ) -> Result<(FuncId, JitSig), JitCompileError> {
        let ptr_ty = self.module.target_config().pointer_type();
        let signature = &mut self.ctx.func.signature;
        for arg in args {
            if *arg == JitType::None {
                return Err(JitCompileError::NotSupported);
            }
            let params = arg.part_types().into_iter().flatten();
            signature.params.extend(params.map(AbiParam::new));
        }
        // The `CallContext`, after the arguments.
        signature.params.push(AbiParam::new(ptr_ty));

        if let Some(ret) = &ret {
            let returns = ret.part_types().into_iter().flatten();
            signature.returns.extend(returns.map(AbiParam::new));
        }

        let id = self.module.declare_function(
            &format!("jit_{}", bytecode.obj_name.as_ref()),
            Linkage::Local,
            &self.ctx.func.signature,
        )?;

        let func_ref = self.module.declare_func_in_func(id, &mut self.ctx.func);

        let mut builder = FunctionBuilder::new(&mut self.ctx.func, &mut self.builder_context);
        let entry_block = builder.create_block();
        builder.append_block_params_for_function_params(entry_block);
        builder.switch_to_block(entry_block);

        let sig = {
            let mut compiler = FunctionCompiler::new(
                &mut builder,
                known_objects,
                bytecode.varnames.len(),
                args,
                ret,
                entry_block,
            );

            compiler.compile(func_ref, bytecode)?;

            compiler.sig
        };

        builder.seal_all_blocks();
        builder.finalize(self.module.target_config());

        // Copy the final jitted function signature including
        // any inferred return type.
        let body_sig = self.ctx.func.signature.clone();

        self.module.define_function(id, &mut self.ctx)?;

        self.module.clear_context(&mut self.ctx);

        let entry = self.build_entry(bytecode.obj_name.as_ref(), id, &body_sig, &sig)?;

        Ok((entry, sig))
    }

    /// Builds the function Rust calls, `entry(args, out, context)`: it loads each
    /// argument from its `Slots` in `args`, calls the body with its native
    /// signature, and stores the result in `out`. `context` is passed on to the
    /// body.
    fn build_entry(
        &mut self,
        name: &str,
        body: FuncId,
        body_sig: &Signature,
        sig: &JitSig,
    ) -> Result<FuncId, JitCompileError> {
        let ptr_ty = self.module.target_config().pointer_type();
        let mut entry_sig = self.module.make_signature();
        // The three parameters of `JitEntry`: `args`, `out` and `context`. All are pointers.
        for _ in 0..3 {
            entry_sig.params.push(AbiParam::new(ptr_ty));
        }

        let id = self.module.declare_function(
            &format!("jit_{name}_entry"),
            Linkage::Export,
            &entry_sig,
        )?;

        self.ctx.func.signature = entry_sig;
        let body_ref = self.module.declare_func_in_func(body, &mut self.ctx.func);

        let mut builder = FunctionBuilder::new(&mut self.ctx.func, &mut self.builder_context);
        let block = builder.create_block();
        builder.append_block_params_for_function_params(block);
        builder.switch_to_block(block);
        let (args_ptr, out_ptr, context) = match *builder.block_params(block) {
            [args_ptr, out_ptr, context] => (args_ptr, out_ptr, context),
            _ => unreachable!("the entry signature must have three parameters"),
        };

        let mut args = Vec::with_capacity(body_sig.params.len());
        for (i, ty) in sig.args.iter().enumerate() {
            let types = ty.part_types().ok_or(JitCompileError::NotSupported)?;
            let start = Slots::offset(i)?;
            args.extend(types.zip(Slots::OFFSETS).map(|(ty, offset)| {
                let flags = MemFlagsData::trusted();
                builder.ins().load(ty, flags, args_ptr, start + offset)
            }));
        }
        args.push(context);

        let body_sig_ref = builder.import_signature(body_sig.clone());
        let callee = builder.ins().func_addr(ptr_ty, body_ref);
        let call = builder.ins().call_indirect(body_sig_ref, callee, &args);

        let mut results = builder.inst_results(call).iter().copied();
        let types = sig.ret.as_ref().and_then(JitType::part_types);
        if let Some(result) = types.and_then(|types| types.take_from(&mut results)) {
            for (value, offset) in result.zip(Slots::OFFSETS) {
                let flags = MemFlagsData::trusted();
                builder.ins().store(flags, value, out_ptr, offset);
            }
        }
        builder.ins().return_(&[]);

        builder.seal_all_blocks();
        builder.finalize(self.module.target_config());

        self.module.define_function(id, &mut self.ctx)?;
        self.module.clear_context(&mut self.ctx);

        Ok(id)
    }
}

/// Compiles a function with arguments of the types `args`. The result must not be
/// called after one of the `known_objects` was freed.
pub fn compile<C: bytecode::Constant>(
    bytecode: &bytecode::CodeObject<C>,
    args: &[JitType],
    ret: Option<JitType>,
    known_objects: &KnownObjects<'_, C>,
) -> Result<CompiledCode, JitCompileError> {
    let mut jit = Jit::new();

    let (id, sig) = jit.build_function(bytecode, args, ret, known_objects)?;

    jit.module.finalize_definitions()?;

    let code = jit.module.get_finalized_function(id);
    Ok(CompiledCode {
        sig,
        code,
        module: ManuallyDrop::new(jit.module),
    })
}

/// How compiled code is entered: `args` points at the arguments, in order, and
/// `out` at the place for the result.
type JitEntry =
    unsafe extern "C" fn(args: *const Slots, out: *mut Slots, context: *mut CallContext);

/// An argument or result in memory, where Rust and the entry wrapper pass it to
/// each other.
#[derive(Copy, Clone)]
#[repr(C)]
struct Slots {
    value: UnTypedAbiValue,
    /// Not used by compiled code for types that need no id.
    object_id: i64,
}

impl Slots {
    /// Where each part is, in bytes. Used by the entry wrapper.
    const OFFSETS: JitValueParts<i32> = JitValueParts {
        value: core::mem::offset_of!(Self, value) as i32,
        object_id: Some(core::mem::offset_of!(Self, object_id) as i32),
    };

    /// The byte offset of argument `idx` in the array of arguments. Used to build
    /// the entry wrapper.
    fn offset(idx: usize) -> Result<i32, JitCompileError> {
        let size = core::mem::size_of::<Self>();
        // The end has to fit as well, because the offset of a part is added.
        let end = idx.checked_add(1).and_then(|n| n.checked_mul(size));
        end.and_then(|end| i32::try_from(end).ok())
            .map(|end| end - size as i32)
            .ok_or(JitCompileError::NotSupported)
    }
}

pub struct CompiledCode {
    sig: JitSig,
    /// The entry wrapper, a `JitEntry`.
    code: *const u8,
    module: ManuallyDrop<JITModule>,
}

impl CompiledCode {
    pub fn args_builder(&self) -> ArgsBuilder<'_> {
        ArgsBuilder::new(self)
    }

    /// Runs the compiled code with arguments that are all different objects, and
    /// returns only the value of the result. [`Args::invoke`] also handles objects.
    pub fn invoke(&self, args: &[AbiValue]) -> Result<Option<AbiValue>, JitArgumentError> {
        if self.sig.args.len() != args.len() {
            return Err(JitArgumentError::WrongNumberOfArguments);
        }

        let mut context = CallContext::new();
        let mut builder = self.args_builder();
        for (i, arg) in args.iter().enumerate() {
            builder.set(i, arg.clone(), ObjectId(context.next_id))?;
            context.next_id += CallContext::ID_STEP;
        }
        let args = builder.into_args().expect("all arguments are set");
        // SAFETY: `ArgsBuilder::set` has checked the arguments.
        Ok(unsafe { self.invoke_raw(&args.values, context) }.map(|(value, _)| value))
    }

    /// Runs the entry wrapper. Used by both `invoke` methods.
    ///
    /// # Safety
    ///
    /// `args` must hold one value per argument, each of the argument's type.
    unsafe fn invoke_raw(
        &self,
        args: &[(AbiValue, ObjectId)],
        mut context: CallContext,
    ) -> Option<(AbiValue, Option<ObjectId>)> {
        debug_assert_eq!(args.len(), self.sig.args.len());
        let args: Vec<_> = args
            .iter()
            .map(|(value, id)| Slots {
                value: UnTypedAbiValue::from_typed(value),
                object_id: id.0,
            })
            .collect();
        // SAFETY: `code` is the entry wrapper `build_entry` generated, which has
        // the `JitEntry` signature.
        let entry = unsafe { core::mem::transmute::<*const u8, JitEntry>(self.code) };
        let mut out = Slots {
            value: UnTypedAbiValue { int: 0 },
            object_id: 0,
        };
        // SAFETY: the entry reads the slots of each argument, which were filled
        // above, and writes at most one result, for which `out` has room.
        unsafe { entry(args.as_ptr(), &raw mut out, &raw mut context) };
        let ty = self.sig.ret.as_ref()?;
        let types = ty.part_types()?;
        // SAFETY: the entry stored a value of the return type.
        let value = unsafe { out.value.to_typed(ty) };
        // The entry stored an id if the type has one.
        Some((value, types.object_id.map(|_| ObjectId(out.object_id))))
    }
}

struct JitSig {
    args: Vec<JitType>,
    ret: Option<JitType>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum JitType {
    Int,
    Float,
    Bool,
    None,
}

impl JitType {
    /// The parts that compiled code has for a value of this type, and their native
    /// types. None has no parts.
    ///
    /// This is the only place that says which types need an `ObjectId`. The
    /// signatures of compiled functions, the variables of locals, the parameters of
    /// blocks, the use of `Slots` and the ids of new values are derived from it.
    const fn part_types(&self) -> Option<JitValueParts<types::Type>> {
        let (value, object_id) = match self {
            Self::Int => (types::I64, Some(types::I64)),
            Self::Float => (types::F64, Some(types::I64)),
            Self::Bool => (types::I8, None),
            Self::None => return None,
        };
        Some(JitValueParts { value, object_id })
    }
}

/// What compiled code has for one Python value. `T` says what about each part: its
/// Cranelift type, the value itself, the variable that holds it or its place in
/// memory.
///
/// As an iterator, it gives the parts that exist. That is their order as parameters
/// and results of functions and blocks, and `take_from` reads them in the same
/// order.
#[derive(Debug, Clone, Copy)]
struct JitValueParts<T> {
    value: T,
    /// For the `ObjectId` of the value. Only for types where the value alone doesn't
    /// tell which object it is, because several objects can have the same one. The
    /// id goes wherever the value goes, so that two numbers have the same id exactly
    /// when they are the same Python object.
    object_id: Option<T>,
}

impl<T> JitValueParts<T> {
    /// The part that differs between any two objects of the same type: the id, or the
    /// value if it has none. Used for `is`.
    fn identity(self) -> T {
        self.object_id.unwrap_or(self.value)
    }

    /// Applies `f` to each part. Used to create a variable or a block parameter for
    /// each type.
    fn map<U>(self, mut f: impl FnMut(T) -> U) -> JitValueParts<U> {
        JitValueParts {
            value: f(self.value),
            object_id: self.object_id.map(f),
        }
    }

    /// Pairs each part with the same part of `other`, if both have it. Used to
    /// assign values to variables, and to find the parts in `Slots`.
    fn zip<U>(self, other: JitValueParts<U>) -> JitValueParts<(T, U)> {
        JitValueParts {
            value: (self.value, other.value),
            object_id: self.object_id.zip(other.object_id),
        }
    }

    /// Takes as many items from `items` as this has parts, the reverse of iterating.
    /// `None` if there are too few. Used to read parameters and results.
    fn take_from<U>(self, items: &mut impl Iterator<Item = U>) -> Option<JitValueParts<U>> {
        let value = items.next()?;
        let object_id = match self.object_id {
            Some(_) => Some(items.next()?),
            None => None,
        };
        Some(JitValueParts { value, object_id })
    }
}

impl<T> IntoIterator for JitValueParts<T> {
    type Item = T;
    type IntoIter = core::iter::Chain<core::iter::Once<T>, core::option::IntoIter<T>>;

    fn into_iter(self) -> Self::IntoIter {
        core::iter::once(self.value).chain(self.object_id)
    }
}

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum AbiValue {
    Float(f64),
    Int(i64),
    Bool(bool),
}

impl From<i64> for AbiValue {
    fn from(i: i64) -> Self {
        Self::Int(i)
    }
}

impl From<f64> for AbiValue {
    fn from(f: f64) -> Self {
        Self::Float(f)
    }
}

impl From<bool> for AbiValue {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

impl TryFrom<AbiValue> for i64 {
    type Error = ();

    fn try_from(value: AbiValue) -> Result<Self, Self::Error> {
        match value {
            AbiValue::Int(i) => Ok(i),
            _ => Err(()),
        }
    }
}

impl TryFrom<AbiValue> for f64 {
    type Error = ();

    fn try_from(value: AbiValue) -> Result<Self, Self::Error> {
        match value {
            AbiValue::Float(f) => Ok(f),
            _ => Err(()),
        }
    }
}

impl TryFrom<AbiValue> for bool {
    type Error = ();

    fn try_from(value: AbiValue) -> Result<Self, Self::Error> {
        match value {
            AbiValue::Bool(b) => Ok(b),
            _ => Err(()),
        }
    }
}

fn type_check(ty: &JitType, val: &AbiValue) -> Result<(), JitArgumentError> {
    match (ty, val) {
        (JitType::Int, AbiValue::Int(_))
        | (JitType::Float, AbiValue::Float(_))
        | (JitType::Bool, AbiValue::Bool(_)) => Ok(()),
        _ => Err(JitArgumentError::ArgumentTypeMismatch),
    }
}

/// The value of an argument or result in its `Slots`. A `bool` occupies byte 0,
/// which is where compiled code loads and stores it as an `i8`.
#[derive(Copy, Clone)]
#[repr(C)]
union UnTypedAbiValue {
    float: f64,
    int: i64,
    boolean: u8,
}

impl UnTypedAbiValue {
    fn from_typed(value: &AbiValue) -> Self {
        match *value {
            AbiValue::Int(int) => Self { int },
            AbiValue::Float(float) => Self { float },
            AbiValue::Bool(b) => Self {
                boolean: u8::from(b),
            },
        }
    }

    unsafe fn to_typed(self, ty: &JitType) -> AbiValue {
        unsafe {
            match ty {
                JitType::Int => AbiValue::Int(self.int),
                JitType::Float => AbiValue::Float(self.float),
                JitType::Bool => AbiValue::Bool(self.boolean != 0),
                JitType::None => unreachable!("None has no ABI value"),
            }
        }
    }
}

// we don't actually ever touch CompiledCode til we drop it, it should be safe.
// TODO: confirm with wasmtime ppl that it's not unsound?
unsafe impl Send for CompiledCode {}
unsafe impl Sync for CompiledCode {}

impl Drop for CompiledCode {
    fn drop(&mut self) {
        // SAFETY: The only pointer that this memory will also be dropped now
        unsafe { ManuallyDrop::take(&mut self.module).free_memory() }
    }
}

impl fmt::Debug for CompiledCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[compiled code]")
    }
}

pub struct ArgsBuilder<'a> {
    values: Vec<Option<(AbiValue, ObjectId)>>,
    code: &'a CompiledCode,
}

impl<'a> ArgsBuilder<'a> {
    #[must_use]
    fn new(code: &'a CompiledCode) -> Self {
        Self {
            values: vec![None; code.sig.args.len()],
            code,
        }
    }

    /// Sets an argument to `value`, which is the value of the object `id`.
    pub fn set(
        &mut self,
        idx: usize,
        value: AbiValue,
        id: ObjectId,
    ) -> Result<(), JitArgumentError> {
        type_check(&self.code.sig.args[idx], &value).map(|_| {
            self.values[idx] = Some((value, id));
        })
    }

    #[must_use]
    pub fn is_set(&self, idx: usize) -> bool {
        self.values[idx].is_some()
    }

    #[must_use]
    pub fn into_args(self) -> Option<Args<'a>> {
        // Ensure all values are set
        if self.values.iter().any(|v| v.is_none()) {
            return None;
        }
        Some(Args {
            values: self.values.into_iter().map(|v| v.unwrap()).collect(),
            code: self.code,
        })
    }
}

pub struct Args<'a> {
    values: Vec<(AbiValue, ObjectId)>,
    code: &'a CompiledCode,
}

impl Args<'_> {
    /// Runs the compiled code. Returns the result, and for numbers also which
    /// object it is.
    #[must_use]
    pub fn invoke(&self) -> Option<(AbiValue, Option<ObjectId>)> {
        // SAFETY: `ArgsBuilder::set` checked every value against its argument's
        // type, and `into_args` that all of them are set.
        unsafe { self.code.invoke_raw(&self.values, CallContext::new()) }
    }
}
