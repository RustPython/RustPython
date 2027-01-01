mod bailout;
mod instructions;

extern crate alloc;

use alloc::fmt;
use bailout::{BailContext, BailTable};
use core::mem::ManuallyDrop;
use cranelift::prelude::*;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, ModuleError};
use instructions::FunctionCompiler;
use rustpython_compiler_core::bytecode;

pub use bailout::{Bailout, Outcome, Resumed, StackValue};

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

/// The name compiled code calls [`bailout::resume_callee`] by.
const RESUME_CALLEE: &str = "rustpython_jit_resume_callee";

struct Jit {
    builder_context: FunctionBuilderContext,
    ctx: codegen::Context,
    module: JITModule,
}

impl Jit {
    fn new() -> Self {
        let mut builder = JITBuilder::new(cranelift_module::default_libcall_names())
            .expect("Failed to build JITBuilder");
        builder.symbol(RESUME_CALLEE, bailout::resume_callee as *const u8);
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
    ) -> Result<(FuncId, JitSig, BailTable), JitCompileError> {
        let ptr_ty = self.module.target_config().pointer_type();
        for arg in args {
            let arg = arg.to_cranelift().ok_or(JitCompileError::NotSupported)?;
            self.ctx.func.signature.params.push(AbiParam::new(arg));
        }
        // The `BailContext`, after the arguments.
        self.ctx.func.signature.params.push(AbiParam::new(ptr_ty));

        if let Some(ret) = ret.as_ref().and_then(JitType::to_cranelift) {
            self.ctx.func.signature.returns.push(AbiParam::new(ret));
        }

        let id = self.module.declare_function(
            &format!("jit_{}", bytecode.obj_name.as_ref()),
            Linkage::Local,
            &self.ctx.func.signature,
        )?;

        let func_ref = self.module.declare_func_in_func(id, &mut self.ctx.func);

        let mut resume_sig = self.module.make_signature();
        resume_sig.params.push(AbiParam::new(ptr_ty));
        resume_sig.returns.push(AbiParam::new(types::I8));
        let resume_id =
            self.module
                .declare_function(RESUME_CALLEE, Linkage::Import, &resume_sig)?;
        let resume_ref = self
            .module
            .declare_func_in_func(resume_id, &mut self.ctx.func);

        let mut builder = FunctionBuilder::new(&mut self.ctx.func, &mut self.builder_context);
        let entry_block = builder.create_block();
        builder.append_block_params_for_function_params(entry_block);
        builder.switch_to_block(entry_block);

        let (sig, bails) = {
            let mut compiler = FunctionCompiler::new(
                &mut builder,
                bytecode.varnames.len(),
                args,
                ret,
                entry_block,
                resume_ref,
            );

            compiler.compile(func_ref, bytecode)?;

            (compiler.sig, compiler.bails)
        };

        builder.seal_all_blocks();
        builder.finalize(self.module.target_config());

        // Copy the final jitted function signature including
        // any inferred return type.
        let body_sig = self.ctx.func.signature.clone();

        self.module.define_function(id, &mut self.ctx)?;

        self.module.clear_context(&mut self.ctx);

        let entry = self.build_entry(bytecode.obj_name.as_ref(), id, &body_sig, &sig)?;

        Ok((entry, sig, bails))
    }

    /// Builds the function Rust calls, `entry(args, out, bail_ctx)`: it loads each
    /// argument from its slot in `args`, calls the body with its native
    /// signature, and stores each result in its slot in `out`. `bail_ctx` is passed
    /// on to the body.
    fn build_entry(
        &mut self,
        name: &str,
        body: FuncId,
        body_sig: &Signature,
        sig: &JitSig,
    ) -> Result<FuncId, JitCompileError> {
        let ptr_ty = self.module.target_config().pointer_type();
        let mut entry_sig = self.module.make_signature();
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
        let (args_ptr, out_ptr, bail_ctx) = match *builder.block_params(block) {
            [args_ptr, out_ptr, bail_ctx] => (args_ptr, out_ptr, bail_ctx),
            _ => unreachable!("the entry signature must have three parameters"),
        };

        let mut args = Vec::with_capacity(sig.args.len() + 1);
        for (i, ty) in sig.args.iter().enumerate() {
            let ty = ty.to_cranelift().ok_or(JitCompileError::NotSupported)?;
            let offset = slot_offset(i)?;
            args.push(
                builder
                    .ins()
                    .load(ty, MemFlagsData::trusted(), args_ptr, offset),
            );
        }

        args.push(bail_ctx);

        let body_sig_ref = builder.import_signature(body_sig.clone());
        let callee = builder.ins().func_addr(ptr_ty, body_ref);
        let call = builder.ins().call_indirect(body_sig_ref, callee, &args);

        let results = builder.inst_results(call).to_vec();
        for (j, result) in results.into_iter().enumerate() {
            let offset = slot_offset(j)?;
            builder
                .ins()
                .store(MemFlagsData::trusted(), result, out_ptr, offset);
        }
        builder.ins().return_(&[]);

        builder.seal_all_blocks();
        builder.finalize(self.module.target_config());

        self.module.define_function(id, &mut self.ctx)?;
        self.module.clear_context(&mut self.ctx);

        Ok(id)
    }
}

/// The byte offset of slot `idx` in an argument or result array.
fn slot_offset(idx: usize) -> Result<i32, JitCompileError> {
    i32::try_from(idx)
        .ok()
        .and_then(|idx| idx.checked_mul(SLOT_SIZE))
        .ok_or(JitCompileError::NotSupported)
}

pub fn compile<C: bytecode::Constant>(
    bytecode: &bytecode::CodeObject<C>,
    args: &[JitType],
    ret: Option<JitType>,
) -> Result<CompiledCode, JitCompileError> {
    let mut jit = Jit::new();

    let (id, sig, bails) = jit.build_function(bytecode, args, ret)?;

    jit.module.finalize_definitions()?;

    let code = jit.module.get_finalized_function(id);
    Ok(CompiledCode {
        sig,
        bails,
        code,
        module: ManuallyDrop::new(jit.module),
    })
}

/// How compiled code is entered: `args` points at one slot per argument, in
/// order, and `out` at one slot per result. If the function bails out, `bail_ctx`
/// says so and `out` holds no result.
type JitEntry = unsafe extern "C" fn(
    args: *const UnTypedAbiValue,
    out: *mut UnTypedAbiValue,
    bail_ctx: *mut BailContext<'_>,
);

/// The size of one argument or result slot, a `UnTypedAbiValue`.
const SLOT_SIZE: i32 = 8;
const _: () = assert!(core::mem::size_of::<UnTypedAbiValue>() == SLOT_SIZE as usize);

pub struct CompiledCode {
    sig: JitSig,
    bails: BailTable,
    /// The entry wrapper, a `JitEntry`.
    code: *const u8,
    module: ManuallyDrop<JITModule>,
}

impl CompiledCode {
    pub fn args_builder(&self) -> ArgsBuilder<'_> {
        ArgsBuilder::new(self)
    }

    /// Whether `value` is of the type this function returns, so that
    /// [`Resumed::Value`] can take it.
    #[must_use]
    pub fn returns(&self, value: Option<&AbiValue>) -> bool {
        self.sig.returns(value)
    }

    /// Runs the compiled code. If a recursive call inside it bails out,
    /// `resume` has to finish that call. If the outermost call bails out, the
    /// outcome is the state to continue from.
    ///
    /// `resume` must not panic, and may only return a [`Resumed::Value`] that
    /// [`CompiledCode::returns`] accepts. It is called from compiled code, which
    /// can't be unwound, so either mistake aborts the process.
    pub fn invoke(
        &self,
        args: &[AbiValue],
        resume: &mut dyn FnMut(Bailout) -> Resumed,
    ) -> Result<Outcome, JitArgumentError> {
        if self.sig.args.len() != args.len() {
            return Err(JitArgumentError::WrongNumberOfArguments);
        }

        let slots = self
            .sig
            .args
            .iter()
            .zip(args.iter())
            .map(|(ty, val)| type_check(ty, val).map(|_| UnTypedAbiValue::from_typed(val)))
            .collect::<Result<Vec<_>, _>>()?;
        // SAFETY: the number and types of the arguments were checked above.
        Ok(unsafe { self.invoke_raw(slots, resume) })
    }

    /// Runs the entry wrapper with a new `BailContext`, and turns what it leaves
    /// there or in its result slot into an `Outcome`.
    ///
    /// Used by `CompiledCode::invoke` and `Args::invoke`, which check the
    /// arguments and convert them to slots.
    ///
    /// # Safety
    ///
    /// `args` must hold one slot per argument, each of the argument's type.
    unsafe fn invoke_raw(
        &self,
        mut args: Vec<UnTypedAbiValue>,
        resume: &mut dyn FnMut(Bailout) -> Resumed,
    ) -> Outcome {
        debug_assert_eq!(args.len(), self.sig.args.len());
        // The bail buffer follows the arguments, to allocate only once.
        let nargs = args.len();
        args.resize(nargs + self.bails.slot_count, UnTypedAbiValue { int: 0 });
        let (args, bail_slots) = args.split_at_mut(nargs);
        let mut bail_ctx = BailContext::new(bail_slots, &self.bails, &self.sig, resume);
        // SAFETY: `code` is the entry wrapper `build_entry` generated, which has
        // the `JitEntry` signature.
        let entry = unsafe { core::mem::transmute::<*const u8, JitEntry>(self.code) };
        let mut out = [UnTypedAbiValue { int: 0 }];
        // SAFETY: the entry reads one slot per argument, which the caller
        // provides, and writes at most one result, for which `out` has room.
        // `bail_ctx` was made for this code.
        unsafe { entry(args.as_ptr(), out.as_mut_ptr(), &raw mut bail_ctx) };
        // SAFETY: only this code ran with `bail_ctx`.
        if let Some(bailout) = unsafe { bail_ctx.take_bailout() } {
            return Outcome::Bailed(bailout);
        }
        Outcome::Returned(match self.sig.ret.as_ref() {
            Some(JitType::None) | None => None,
            // SAFETY: the entry stored a value of the return type in `out[0]`.
            Some(ty) => Some(unsafe { out[0].to_typed(ty) }),
        })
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
    fn to_cranelift(&self) -> Option<types::Type> {
        match self {
            Self::Int => Some(types::I64),
            Self::Float => Some(types::F64),
            Self::Bool => Some(types::I8),
            Self::None => None,
        }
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

/// One argument or result slot. A `bool` occupies byte 0 of its slot, which is
/// where compiled code loads and stores it as an `i8`.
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
    values: Vec<Option<AbiValue>>,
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

    pub fn set(&mut self, idx: usize, value: AbiValue) -> Result<(), JitArgumentError> {
        type_check(&self.code.sig.args[idx], &value).map(|_| {
            self.values[idx] = Some(value);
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
    values: Vec<AbiValue>,
    code: &'a CompiledCode,
}

impl Args<'_> {
    /// Runs the compiled code with these arguments, which are checked already.
    /// For `resume` and the outcome, see [`CompiledCode::invoke`].
    #[must_use]
    pub fn invoke(&self, resume: &mut dyn FnMut(Bailout) -> Resumed) -> Outcome {
        let slots = self
            .values
            .iter()
            .map(UnTypedAbiValue::from_typed)
            .collect();
        // SAFETY: `ArgsBuilder::set` checked every value against its argument's
        // type, and `into_args` that all of them are set.
        unsafe { self.code.invoke_raw(slots, resume) }
    }
}
