// spell-checker: disable
use super::{CallContext, JitCompileError, JitSig, JitType, JitValueParts, KnownObjects, ObjectId};
use alloc::collections::BTreeSet;
use cranelift::codegen::ir::{BlockArg, FuncRef};
use cranelift::prelude::*;
use num_traits::cast::ToPrimitive;
use rustpython_compiler_core::bytecode::{
    self, BinaryOperator, BorrowedConstant, CodeObject, ComparisonOperator, Instruction,
    IntrinsicFunction1, Label, OpArg, OpArgState, oparg,
};
use std::collections::{HashMap, hash_map::Entry};

#[repr(u16)]
enum CustomTrapCode {
    /// Raised when shifting by a negative number
    NegativeShiftCount = 1,
}

#[derive(Clone)]
struct Local {
    vars: JitValueParts<Variable>,
    ty: JitType,
}

/// What the compiler knows about an entry of the Python stack.
#[derive(Debug, Clone)]
enum JitValue {
    /// A Python value that the generated code holds in machine values: the parts
    /// that `JitType::part_types` lists for its type. Created by `from_parts`.
    ///
    /// For a number, these are its content and its id. The content is taken out of
    /// the object, so the code can calculate with it directly.
    Lowered {
        ty: JitType,
        parts: JitValueParts<Value>,
    },
    // No generated code holds the following, only the compiler knows about them.
    /// Python's `None`.
    None,
    /// The empty entry that Python puts on the stack before the arguments of a call.
    Null,
    /// A tuple that is only taken apart again. Its items can be `Lowered`.
    Tuple(Vec<Self>),
    /// The function being compiled, for calling itself.
    FuncRef(FuncRef),
}

impl JitValue {
    /// A value of type `ty` from the parts that `to_parts` returns.
    ///
    /// Used for values that come from elsewhere: locals, the parameters of blocks
    /// and, through `take_from`, arguments and results of calls.
    fn from_parts(ty: &JitType, parts: Option<JitValueParts<Value>>) -> Option<Self> {
        debug_assert!(
            parts.is_none_or(|parts| ty
                .part_types()
                .is_some_and(|types| types.object_id.is_some() == parts.object_id.is_some())),
            "{parts:?} aren't the parts of a value of type {ty:?}"
        );
        match ty {
            JitType::None => Some(Self::None),
            _ => parts.map(|parts| Self::Lowered {
                ty: ty.clone(),
                parts,
            }),
        }
    }

    /// A value of type `ty` whose parts are the next ones in `values`.
    ///
    /// Used for the parameters of the function and the results of calls.
    fn take_from(ty: &JitType, values: &mut impl Iterator<Item = Value>) -> Option<Self> {
        let parts = ty.part_types().and_then(|types| types.take_from(values));
        Self::from_parts(ty, parts)
    }

    fn to_jit_type(&self) -> Option<JitType> {
        match self {
            Self::Lowered { ty, .. } => Some(ty.clone()),
            Self::None => Some(JitType::None),
            Self::Null | Self::Tuple(_) | Self::FuncRef(_) => None,
        }
    }

    /// The parts to pass on for this value, of the types that
    /// `JitType::part_types` returns. `None` if everything about it is known at
    /// compile time.
    ///
    /// Used wherever a value leaves the current code: to store a local, jump to a
    /// block, call a function or return.
    fn to_parts(&self) -> Option<JitValueParts<Value>> {
        match *self {
            Self::Lowered { parts, .. } => Some(parts),
            Self::None | Self::Null | Self::Tuple(_) | Self::FuncRef(_) => None,
        }
    }

    /// The type and the value without its id. `None` if there is no such value.
    ///
    /// Used by the operators and comparisons, which don't depend on the object.
    fn to_type_and_value(&self) -> Option<(JitType, Value)> {
        Some((self.to_jit_type()?, self.to_parts()?.value))
    }
}

/// A block that starts at a label, entered by jumps or by falling through.
struct LabeledBlock {
    block: Block,
    /// The full value stack at the start of `block`.
    entry_stack: Vec<JitValue>,
}

#[derive(Clone)]
struct DDValue {
    hi: Value,
    lo: Value,
}

pub(crate) struct FunctionCompiler<'a, 'b, C: bytecode::Constant> {
    builder: &'a mut FunctionBuilder<'b>,
    known_objects: &'a KnownObjects<'a, C>,
    /// Points at the `CallContext`, the function's last parameter.
    context: Value,
    stack: Vec<JitValue>,
    variables: Box<[Option<Local>]>,
    labeled_blocks: HashMap<Label, LabeledBlock>,
    pub(crate) sig: JitSig,
}

impl<'a, 'b, C: bytecode::Constant> FunctionCompiler<'a, 'b, C> {
    pub(crate) fn new(
        builder: &'a mut FunctionBuilder<'b>,
        known_objects: &'a KnownObjects<'a, C>,
        num_variables: usize,
        arg_types: &[JitType],
        ret_type: Option<JitType>,
        entry_block: Block,
    ) -> Self {
        let params = builder.func.dfg.block_params(entry_block).to_vec();
        let (&context, params) = params
            .split_last()
            .expect("the last parameter is the call context");
        let mut compiler = Self {
            builder,
            known_objects,
            context,
            stack: Vec::new(),
            variables: vec![None; num_variables].into_boxed_slice(),
            labeled_blocks: HashMap::new(),
            sig: JitSig {
                args: arg_types.to_vec(),
                ret: ret_type,
            },
        };
        let mut params = params.iter().copied();
        for (i, ty) in arg_types.iter().enumerate() {
            let val = JitValue::take_from(ty, &mut params)
                .expect("the parameters match the argument types");
            compiler.store_variable((i as u32).into(), val).unwrap();
        }
        compiler
    }

    fn pop_multiple(&mut self, count: usize) -> Vec<JitValue> {
        let stack_len = self.stack.len();
        self.stack.drain(stack_len - count..).collect()
    }

    fn store_variable(&mut self, idx: oparg::VarNum, val: JitValue) -> Result<(), JitCompileError> {
        #[expect(clippy::mut_mut, reason = "This seems like a false positive")]
        let builder = &mut self.builder;
        let ty = val.to_jit_type().ok_or(JitCompileError::NotSupported)?;
        let types = ty.part_types().ok_or(JitCompileError::NotSupported)?;
        let parts = val.to_parts().ok_or(JitCompileError::NotSupported)?;
        let local = self.variables[idx].get_or_insert_with(|| Local {
            vars: types.map(|ty| builder.declare_var(ty)),
            ty: ty.clone(),
        });
        if ty != local.ty {
            Err(JitCompileError::NotSupported)
        } else {
            for (var, val) in local.vars.zip(parts) {
                self.builder.def_var(var, val);
            }
            Ok(())
        }
    }

    /// The value of a local. Used by the instructions that load one.
    fn load_variable(&mut self, idx: oparg::VarNum) -> Result<JitValue, JitCompileError> {
        let local = self.variables[idx]
            .as_ref()
            .ok_or(JitCompileError::BadBytecode)?;
        let parts = local.vars.map(|var| self.builder.use_var(var));
        JitValue::from_parts(&local.ty, Some(parts)).ok_or(JitCompileError::BadBytecode)
    }

    /// A value that is known at compile time. `id` is the object it belongs to, or
    /// `None` for types that need no id.
    ///
    /// Used for constants of the function, small ints, `True` and `False`.
    fn known_value(
        &mut self,
        ty: JitType,
        value: Value,
        id: Option<ObjectId>,
    ) -> Result<JitValue, JitCompileError> {
        let object_id = id.map(|id| self.builder.ins().iconst(types::I64, id.0));
        JitValue::from_parts(&ty, Some(JitValueParts { value, object_id }))
            .ok_or(JitCompileError::NotSupported)
    }

    /// A small int that is known at compile time. There is only one object for it.
    ///
    /// Used by the instructions that load one without a constant of the function.
    fn small_int(&mut self, value: i64) -> Result<JitValue, JitCompileError> {
        let id = self
            .known_objects
            .small_int(value)
            .ok_or(JitCompileError::NotSupported)?;
        let val = self.builder.ins().iconst(types::I64, value);
        self.known_value(JitType::Int, val, Some(id))
    }

    /// An id for a number that was just computed, and for which there is no
    /// Python object yet. Takes the next one from the `CallContext`.
    ///
    /// Used by `new_value` and `new_int_id`.
    fn new_id(&mut self) -> Value {
        let flags = MemFlagsData::trusted();
        let id = self
            .builder
            .ins()
            .load(types::I64, flags, self.context, CallContext::NEXT_ID);
        let next = self.builder.ins().iadd_imm_s(id, CallContext::ID_STEP);
        self.builder
            .ins()
            .store(flags, next, self.context, CallContext::NEXT_ID);
        id
    }

    /// A value that was just computed, with an id if its type needs one.
    ///
    /// Used for the results of all operators and comparisons.
    fn new_value(&mut self, ty: JitType, value: Value) -> Result<JitValue, JitCompileError> {
        let types = ty.part_types().ok_or(JitCompileError::NotSupported)?;
        let object_id = types.object_id.map(|_| match ty {
            JitType::Int => self.new_int_id(value),
            _ => self.new_id(),
        });
        JitValue::from_parts(&ty, Some(JitValueParts { value, object_id }))
            .ok_or(JitCompileError::NotSupported)
    }

    /// The id for an int that was just computed: a new one, or the one of the
    /// existing object if it is a small int.
    ///
    /// Used by `new_value`. The int is only known when the code runs, so the code
    /// looks up a small one in `KnownObjects::small_ints`.
    fn new_int_id(&mut self, val: Value) -> Value {
        let new_id = self.new_id();
        let small_ints = self.known_objects.small_ints;
        let index = self
            .builder
            .ins()
            .iadd_imm_s(val, self.known_objects.min_small_int.wrapping_neg());
        let is_small =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::UnsignedLessThan, index, small_ints.len() as i64);

        let small_block = self.builder.create_block();
        let done_block = self.builder.create_block();
        let id = self.builder.append_block_param(done_block, types::I64);
        self.builder
            .ins()
            .brif(is_small, small_block, &[], done_block, &[new_id.into()]);

        self.builder.switch_to_block(small_block);
        let ptr_ty = self.builder.func.dfg.value_type(self.context);
        let table = self
            .builder
            .ins()
            .iconst(ptr_ty, small_ints.as_ptr().addr() as i64);
        let offset = self
            .builder
            .ins()
            .imul_imm_s(index, core::mem::size_of::<ObjectId>() as i64);
        let address = self.builder.ins().iadd(table, offset);
        let small_id = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::trusted(), address, 0);
        self.builder.ins().jump(done_block, &[small_id.into()]);

        self.builder.switch_to_block(done_block);
        id
    }

    /// Python's `a is b`.
    ///
    /// Every `JitType` is exactly one Python type, so values of different types are
    /// never the same object. A type for any object couldn't be handled like that.
    ///
    /// Used for `is` and `is not`.
    fn compile_is(&mut self, a: JitValue, b: JitValue) -> Result<Value, JitCompileError> {
        let (Some(a_type), Some(b_type)) = (a.to_jit_type(), b.to_jit_type()) else {
            return Err(JitCompileError::NotSupported);
        };
        let same_type = a_type == b_type;
        Ok(match (a.to_parts(), b.to_parts()) {
            (Some(a), Some(b)) if same_type => {
                self.builder
                    .ins()
                    .icmp(IntCC::Equal, a.identity(), b.identity())
            }
            // Different types, or None twice.
            _ => self.builder.ins().iconst(types::I8, i64::from(same_type)),
        })
    }

    fn boolean_val(&mut self, val: JitValue) -> Result<Value, JitCompileError> {
        if matches!(val, JitValue::None) {
            return Ok(self.builder.ins().iconst(types::I8, 0));
        }
        match val.to_type_and_value() {
            Some((JitType::Float, val)) => {
                let zero = self.builder.ins().f64const(0.0);
                let val = self.builder.ins().fcmp(FloatCC::NotEqual, val, zero);
                Ok(val)
            }
            Some((JitType::Int, val)) => {
                let zero = self.builder.ins().iconst(types::I64, 0);
                let val = self.builder.ins().icmp(IntCC::NotEqual, val, zero);
                Ok(val)
            }
            Some((JitType::Bool, val)) => Ok(val),
            Some((JitType::None, _)) | None => Err(JitCompileError::NotSupported),
        }
    }

    /// Creates or gets the block for `label`, and the arguments for entering it from the
    /// current position, which pass on the values on the stack. All ways into a
    /// label must have the same number and types of values on the stack.
    fn labeled_block_and_args(
        &mut self,
        label: Label,
    ) -> Result<(Block, Vec<BlockArg>), JitCompileError> {
        let labeled = match self.labeled_blocks.entry(label) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let block = self.builder.create_block();
                let mut entry_stack = Vec::with_capacity(self.stack.len());
                for val in &self.stack {
                    entry_stack.push(match (val, val.to_jit_type()) {
                        (JitValue::Tuple(_), _) => return Err(JitCompileError::NotSupported),
                        (_, Some(ty)) => {
                            let params = ty.part_types().map(|types| {
                                types.map(|ty| self.builder.append_block_param(block, ty))
                            });
                            JitValue::from_parts(&ty, params)
                                .ok_or(JitCompileError::NotSupported)?
                        }
                        // Known at compile time, there is nothing to pass.
                        (_, None) => val.clone(),
                    });
                }
                entry.insert(LabeledBlock { block, entry_stack })
            }
        };

        let same_types = self.stack.len() == labeled.entry_stack.len()
            && self.stack.iter().zip(&labeled.entry_stack).all(|(a, b)| {
                core::mem::discriminant(a) == core::mem::discriminant(b)
                    && a.to_jit_type() == b.to_jit_type()
            });
        if !same_types {
            return Err(JitCompileError::NotSupported);
        }

        let args = self
            .stack
            .iter()
            .filter_map(JitValue::to_parts)
            .flatten()
            .map(BlockArg::from)
            .collect();
        Ok((labeled.block, args))
    }

    fn jump_target_forward(offset: u32, caches: u32, arg: OpArg) -> Result<Label, JitCompileError> {
        let after = offset
            .checked_add(1)
            .and_then(|i| i.checked_add(caches))
            .ok_or(JitCompileError::BadBytecode)?;
        let target = after
            .checked_add(u32::from(arg))
            .ok_or(JitCompileError::BadBytecode)?;
        Ok(Label::from_u32(target))
    }

    fn jump_target_backward(
        offset: u32,
        caches: u32,
        arg: OpArg,
    ) -> Result<Label, JitCompileError> {
        let after = offset
            .checked_add(1)
            .and_then(|i| i.checked_add(caches))
            .ok_or(JitCompileError::BadBytecode)?;
        let target = after
            .checked_sub(u32::from(arg))
            .ok_or(JitCompileError::BadBytecode)?;
        Ok(Label::from_u32(target))
    }

    fn instruction_target(
        offset: u32,
        instruction: Instruction,
        arg: OpArg,
    ) -> Result<Option<Label>, JitCompileError> {
        let caches = instruction.cache_entries() as u32;
        let target = match instruction {
            Instruction::JumpForward { .. } => {
                Some(Self::jump_target_forward(offset, caches, arg)?)
            }
            Instruction::JumpBackward { .. } | Instruction::JumpBackwardNoInterrupt { .. } => {
                Some(Self::jump_target_backward(offset, caches, arg)?)
            }
            Instruction::PopJumpIfFalse { .. }
            | Instruction::PopJumpIfTrue { .. }
            | Instruction::PopJumpIfNone { .. }
            | Instruction::PopJumpIfNotNone { .. }
            | Instruction::ForIter { .. }
            | Instruction::Send { .. } => Some(Self::jump_target_forward(offset, caches, arg)?),
            _ => None,
        };
        Ok(target)
    }

    pub(crate) fn compile(
        &mut self,
        func_ref: FuncRef,
        bytecode: &CodeObject<C>,
    ) -> Result<(), JitCompileError> {
        // JIT should consume a stable instruction stream: de-specialized opcodes
        // with zeroed CACHE entries, not runtime-mutated quickened code.
        let clean_instructions: bytecode::CodeUnits = bytecode
            .instructions
            .original_bytes()
            .as_slice()
            .try_into()
            .map_err(|_| JitCompileError::BadBytecode)?;

        let mut label_targets = BTreeSet::new();
        let mut target_arg_state = OpArgState::default();
        for (offset, &raw_instr) in clean_instructions.iter().enumerate() {
            let (instruction, arg) = target_arg_state.get(raw_instr);
            if let Some(target) = Self::instruction_target(offset as u32, instruction, arg)? {
                label_targets.insert(target);
            }
        }
        let mut arg_state = OpArgState::default();

        // Track whether we have "returned" in the current block
        let mut in_unreachable_code = false;

        for (offset, &raw_instr) in clean_instructions.iter().enumerate() {
            let label = Label::from_u32(offset as u32);
            let (instruction, arg) = arg_state.get(raw_instr);

            // If this is a label that some earlier jump can target,
            // treat it as the start of a new reachable block:
            if label_targets.contains(&label) {
                // If the current block isn't terminated, add a fallthrough jump
                if !in_unreachable_code {
                    // Cranelift requires an explicit jump to fall through to the next block.

                    // Create or get the block for this label:
                    let (target_block, args) = self.labeled_block_and_args(label)?;
                    self.builder.ins().jump(target_block, &args);
                } else if !self.labeled_blocks.contains_key(&label) {
                    // Only a later backward jump can lead here, so the stack
                    // isn't known yet.
                    return Err(JitCompileError::NotSupported);
                }

                let labeled = &self.labeled_blocks[&label];
                // Switch to the target block
                self.builder.switch_to_block(labeled.block);
                // Continue with the stack the block starts with, not the one left
                // over from the code before the label
                self.stack.clone_from(&labeled.entry_stack);

                // We are definitely reachable again at this label
                in_unreachable_code = false;
            }

            // If we're in unreachable code, skip this instruction unless the label re-entered above.
            if in_unreachable_code {
                continue;
            }

            // Actually compile this instruction:
            self.add_instruction(func_ref, bytecode, offset as u32, instruction, arg)?;

            // If that was an unconditional branch or return, mark future instructions unreachable
            match instruction {
                Instruction::ReturnValue
                | Instruction::JumpBackward { .. }
                | Instruction::JumpBackwardNoInterrupt { .. }
                | Instruction::JumpForward { .. } => {
                    in_unreachable_code = true;
                }
                _ => {}
            }
        }

        // After processing, if the current block is unterminated, insert a trap
        if let Some(cur) = self.builder.current_block() {
            let needs_terminator = match self.builder.func.layout.last_inst(cur) {
                None => true,
                Some(inst) => !self.builder.func.dfg.insts[inst].opcode().is_terminator(),
            };
            if needs_terminator {
                self.builder.ins().trap(TrapCode::user(0).unwrap());
            }
        }
        Ok(())
    }

    fn prepare_const(&mut self, constant: &C) -> Result<JitValue, JitCompileError> {
        let number_id =
            || (self.known_objects.constant_id)(constant).ok_or(JitCompileError::NotSupported);
        let value = match constant.borrow_constant() {
            BorrowedConstant::Integer { value } => {
                let val = self.builder.ins().iconst(
                    types::I64,
                    value.to_i64().ok_or(JitCompileError::NotSupported)?,
                );
                self.known_value(JitType::Int, val, Some(number_id()?))?
            }
            BorrowedConstant::Float { value } => {
                let val = self.builder.ins().f64const(value);
                self.known_value(JitType::Float, val, Some(number_id()?))?
            }
            BorrowedConstant::Boolean { value } => {
                let val = self.builder.ins().iconst(types::I8, value as i64);
                self.known_value(JitType::Bool, val, None)?
            }
            BorrowedConstant::None => JitValue::None,
            _ => return Err(JitCompileError::NotSupported),
        };
        Ok(value)
    }

    fn return_value(&mut self, val: JitValue) -> Result<(), JitCompileError> {
        let val_type = val.to_jit_type().ok_or(JitCompileError::NotSupported)?;
        if let Some(ref ret_type) = self.sig.ret {
            if ret_type != &val_type {
                return Err(JitCompileError::NotSupported);
            }
        } else {
            self.sig.ret = Some(val_type.clone());
            let returns = &mut self.builder.func.signature.returns;
            let types = val_type.part_types().into_iter().flatten();
            returns.extend(types.map(AbiParam::new));
        }

        let values: Vec<_> = val.to_parts().into_iter().flatten().collect();
        self.builder.ins().return_(&values);
        Ok(())
    }

    pub(crate) fn add_instruction(
        &mut self,
        func_ref: FuncRef,
        bytecode: &CodeObject<C>,
        offset: u32,
        instruction: Instruction,
        arg: OpArg,
    ) -> Result<(), JitCompileError> {
        match instruction {
            Instruction::BinaryOp { op } => {
                let op = op.get(arg);
                // the rhs is popped off first
                let b = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                let a = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;

                let (a_type, a) = a.to_type_and_value().ok_or(JitCompileError::NotSupported)?;
                let (b_type, b) = b.to_type_and_value().ok_or(JitCompileError::NotSupported)?;

                let (ty, val) = match (op, &a_type, &b_type) {
                    (
                        BinaryOperator::Add | BinaryOperator::InplaceAdd,
                        JitType::Int,
                        JitType::Int,
                    ) => {
                        let (out, carry) = self.builder.ins().sadd_overflow(a, b);
                        self.builder.ins().trapnz(carry, TrapCode::INTEGER_OVERFLOW);
                        (JitType::Int, out)
                    }
                    (
                        BinaryOperator::Subtract | BinaryOperator::InplaceSubtract,
                        JitType::Int,
                        JitType::Int,
                    ) => (JitType::Int, self.compile_sub(a, b)),
                    (
                        BinaryOperator::FloorDivide | BinaryOperator::InplaceFloorDivide,
                        JitType::Int,
                        JitType::Int,
                    ) => (JitType::Int, self.compile_floordiv(a, b)),
                    (
                        BinaryOperator::TrueDivide | BinaryOperator::InplaceTrueDivide,
                        JitType::Int,
                        JitType::Int,
                    ) => {
                        // Check if b == 0, If so trap with a division by zero error
                        self.builder
                            .ins()
                            .trapz(b, TrapCode::INTEGER_DIVISION_BY_ZERO);
                        // Else convert to float and divide
                        let a_float = self.builder.ins().fcvt_from_sint(types::F64, a);
                        let b_float = self.builder.ins().fcvt_from_sint(types::F64, b);
                        (JitType::Float, self.builder.ins().fdiv(a_float, b_float))
                    }
                    (
                        BinaryOperator::Multiply | BinaryOperator::InplaceMultiply,
                        JitType::Int,
                        JitType::Int,
                    ) => (JitType::Int, self.builder.ins().imul(a, b)),
                    (
                        BinaryOperator::Remainder | BinaryOperator::InplaceRemainder,
                        JitType::Int,
                        JitType::Int,
                    ) => (JitType::Int, self.compile_mod(a, b)),
                    (
                        BinaryOperator::Power | BinaryOperator::InplacePower,
                        JitType::Int,
                        JitType::Int,
                    ) => (JitType::Int, self.compile_ipow(a, b)),
                    (
                        BinaryOperator::Lshift | BinaryOperator::Rshift,
                        JitType::Int,
                        JitType::Int,
                    ) => {
                        // Shifts throw an exception if we have a negative shift count
                        // Remove all bits except the sign bit, and trap if its 1 (i.e. negative).
                        let sign = self.builder.ins().ushr_imm_u(b, 63);
                        self.builder.ins().trapnz(
                            sign,
                            TrapCode::user(CustomTrapCode::NegativeShiftCount as u8).unwrap(),
                        );

                        let out =
                            if matches!(op, BinaryOperator::Lshift | BinaryOperator::InplaceLshift)
                            {
                                self.builder.ins().ishl(a, b)
                            } else {
                                self.builder.ins().sshr(a, b)
                            };
                        (JitType::Int, out)
                    }
                    (
                        BinaryOperator::And | BinaryOperator::InplaceAnd,
                        JitType::Int,
                        JitType::Int,
                    ) => (JitType::Int, self.builder.ins().band(a, b)),
                    (
                        BinaryOperator::Or | BinaryOperator::InplaceOr,
                        JitType::Int,
                        JitType::Int,
                    ) => (JitType::Int, self.builder.ins().bor(a, b)),
                    (
                        BinaryOperator::Xor | BinaryOperator::InplaceXor,
                        JitType::Int,
                        JitType::Int,
                    ) => (JitType::Int, self.builder.ins().bxor(a, b)),

                    // Floats
                    (
                        BinaryOperator::Add | BinaryOperator::InplaceAdd,
                        JitType::Float,
                        JitType::Float,
                    ) => (JitType::Float, self.builder.ins().fadd(a, b)),
                    (
                        BinaryOperator::Subtract | BinaryOperator::InplaceSubtract,
                        JitType::Float,
                        JitType::Float,
                    ) => (JitType::Float, self.builder.ins().fsub(a, b)),
                    (
                        BinaryOperator::Multiply | BinaryOperator::InplaceMultiply,
                        JitType::Float,
                        JitType::Float,
                    ) => (JitType::Float, self.builder.ins().fmul(a, b)),
                    (
                        BinaryOperator::TrueDivide | BinaryOperator::InplaceTrueDivide,
                        JitType::Float,
                        JitType::Float,
                    ) => (JitType::Float, self.builder.ins().fdiv(a, b)),
                    (
                        BinaryOperator::Power | BinaryOperator::InplacePower,
                        JitType::Float,
                        JitType::Float,
                    ) => (JitType::Float, self.compile_fpow(a, b)),

                    // Floats and Integers
                    (_, JitType::Int, JitType::Float) | (_, JitType::Float, JitType::Int) => {
                        let operand_one = match a_type {
                            JitType::Int => self.builder.ins().fcvt_from_sint(types::F64, a),
                            _ => a,
                        };

                        let operand_two = match b_type {
                            JitType::Int => self.builder.ins().fcvt_from_sint(types::F64, b),
                            _ => b,
                        };

                        match op {
                            BinaryOperator::Add | BinaryOperator::InplaceAdd => (
                                JitType::Float,
                                self.builder.ins().fadd(operand_one, operand_two),
                            ),
                            BinaryOperator::Subtract | BinaryOperator::InplaceSubtract => (
                                JitType::Float,
                                self.builder.ins().fsub(operand_one, operand_two),
                            ),
                            BinaryOperator::Multiply | BinaryOperator::InplaceMultiply => (
                                JitType::Float,
                                self.builder.ins().fmul(operand_one, operand_two),
                            ),
                            BinaryOperator::TrueDivide | BinaryOperator::InplaceTrueDivide => (
                                JitType::Float,
                                self.builder.ins().fdiv(operand_one, operand_two),
                            ),
                            BinaryOperator::Power | BinaryOperator::InplacePower => {
                                (JitType::Float, self.compile_fpow(operand_one, operand_two))
                            }
                            _ => return Err(JitCompileError::NotSupported),
                        }
                    }
                    _ => return Err(JitCompileError::NotSupported),
                };
                let val = self.new_value(ty, val)?;
                self.stack.push(val);

                Ok(())
            }
            Instruction::BuildTuple { count } => {
                let elements = self.pop_multiple(count.get(arg) as usize);
                self.stack.push(JitValue::Tuple(elements));
                Ok(())
            }
            Instruction::Call { argc } => {
                let nargs = argc.get(arg);

                // The only callable function is this function itself. At the moment
                // we support calling the same / this function only with exactly the
                // same number and type of arguments.
                let nargs = nargs as usize;
                if self.stack.len() < nargs {
                    return Err(JitCompileError::BadBytecode);
                }
                if nargs != self.sig.args.len() {
                    return Err(JitCompileError::NotSupported);
                }

                // Verify given and expected argument types match.
                let mut args = Vec::with_capacity(nargs);
                for (arg, ty) in self.pop_multiple(nargs).into_iter().zip(&self.sig.args) {
                    if arg.to_jit_type().as_ref() != Some(ty) {
                        return Err(JitCompileError::NotSupported);
                    }
                    args.extend(arg.to_parts().into_iter().flatten());
                }
                args.push(self.context);

                // Pop self_or_null (should be Null for JIT-compiled recursive calls)
                let self_or_null = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                if !matches!(self_or_null, JitValue::Null) {
                    return Err(JitCompileError::NotSupported);
                }

                match self.stack.pop().ok_or(JitCompileError::BadBytecode)? {
                    JitValue::FuncRef(reference) => {
                        let call = self.builder.ins().call(reference, &args);
                        // The only callable reachable here is this function itself,
                        // so the result carries the declared return type - it is not
                        // always an Int. A function whose return type is still
                        // unknown has no return slot in the signature it was
                        // declared with, and there is nothing to type the result as.
                        let mut ret = self.builder.inst_results(call).iter().copied();
                        let val = self
                            .sig
                            .ret
                            .as_ref()
                            .and_then(|ty| JitValue::take_from(ty, &mut ret))
                            .ok_or(JitCompileError::NotSupported)?;
                        self.stack.push(val);

                        Ok(())
                    }
                    _ => Err(JitCompileError::BadBytecode),
                }
            }
            Instruction::PushNull => {
                self.stack.push(JitValue::Null);
                Ok(())
            }
            Instruction::CallIntrinsic1 { func } => {
                match func.get(arg) {
                    IntrinsicFunction1::UnaryPositive => {
                        match self.stack.pop().ok_or(JitCompileError::BadBytecode)? {
                            val @ JitValue::Lowered {
                                ty: JitType::Int, ..
                            } => {
                                // Nothing to do, the result is the same object.
                                self.stack.push(val);
                                Ok(())
                            }
                            _ => Err(JitCompileError::NotSupported),
                        }
                    }
                    _ => Err(JitCompileError::NotSupported),
                }
            }
            Instruction::CompareOp { opname } => {
                let op = opname.get(arg);
                // the rhs is popped off first
                let b = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                let a = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;

                let (a_type, a) = a.to_type_and_value().ok_or(JitCompileError::NotSupported)?;
                let (b_type, b) = b.to_type_and_value().ok_or(JitCompileError::NotSupported)?;

                match (&a_type, &b_type) {
                    (JitType::Int | JitType::Bool, JitType::Int | JitType::Bool) => {
                        let operand_one = match a_type {
                            JitType::Bool => self.builder.ins().uextend(types::I64, a),
                            _ => a,
                        };

                        let operand_two = match b_type {
                            JitType::Bool => self.builder.ins().uextend(types::I64, b),
                            _ => b,
                        };

                        let cond = match op {
                            ComparisonOperator::Equal => IntCC::Equal,
                            ComparisonOperator::NotEqual => IntCC::NotEqual,
                            ComparisonOperator::Less => IntCC::SignedLessThan,
                            ComparisonOperator::LessOrEqual => IntCC::SignedLessThanOrEqual,
                            ComparisonOperator::Greater => IntCC::SignedGreaterThan,
                            ComparisonOperator::GreaterOrEqual => IntCC::SignedGreaterThanOrEqual,
                        };

                        let val = self.builder.ins().icmp(cond, operand_one, operand_two);
                        let val = self.new_value(JitType::Bool, val)?;
                        self.stack.push(val);
                        Ok(())
                    }
                    (JitType::Float, JitType::Float) => {
                        let cond = match op {
                            ComparisonOperator::Equal => FloatCC::Equal,
                            ComparisonOperator::NotEqual => FloatCC::NotEqual,
                            ComparisonOperator::Less => FloatCC::LessThan,
                            ComparisonOperator::LessOrEqual => FloatCC::LessThanOrEqual,
                            ComparisonOperator::Greater => FloatCC::GreaterThan,
                            ComparisonOperator::GreaterOrEqual => FloatCC::GreaterThanOrEqual,
                        };

                        let val = self.builder.ins().fcmp(cond, a, b);
                        let val = self.new_value(JitType::Bool, val)?;
                        self.stack.push(val);
                        Ok(())
                    }
                    _ => Err(JitCompileError::NotSupported),
                }
            }
            Instruction::ExtendedArg
            | Instruction::Cache
            | Instruction::MakeCell { .. }
            | Instruction::CopyFreeVars { .. } => Ok(()),

            Instruction::IsOp { invert } => {
                let b = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                let a = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                let is = self.compile_is(a, b)?;
                let val = match invert.get(arg) {
                    oparg::Invert::No => is,
                    oparg::Invert::Yes => self.builder.ins().bxor_imm_u(is, 1),
                };
                let val = self.new_value(JitType::Bool, val)?;
                self.stack.push(val);
                Ok(())
            }
            Instruction::JumpBackward { .. }
            | Instruction::JumpBackwardNoInterrupt { .. }
            | Instruction::JumpForward { .. } => {
                let target = Self::instruction_target(offset, instruction, arg)?
                    .ok_or(JitCompileError::BadBytecode)?;
                let (target_block, args) = self.labeled_block_and_args(target)?;
                self.builder.ins().jump(target_block, &args);
                Ok(())
            }
            Instruction::LoadConst { consti } => {
                let val = self.prepare_const(&bytecode.constants[consti.get(arg)])?;
                self.stack.push(val);
                Ok(())
            }
            Instruction::LoadCommonConstant { idx } => {
                let val = match idx.get(arg) {
                    oparg::CommonConstant::None => JitValue::None,
                    oparg::CommonConstant::True | oparg::CommonConstant::False => {
                        let value = i64::from(idx.get(arg) == oparg::CommonConstant::True);
                        let value = self.builder.ins().iconst(types::I8, value);
                        self.known_value(JitType::Bool, value, None)?
                    }
                    oparg::CommonConstant::MinusOne => self.small_int(-1)?,
                    _ => return Err(JitCompileError::NotSupported),
                };
                self.stack.push(val);
                Ok(())
            }
            Instruction::LoadSmallInt { i } => {
                let val = self.small_int(i.get(arg) as i64)?;
                self.stack.push(val);
                Ok(())
            }
            Instruction::LoadFast { var_num } | Instruction::LoadFastBorrow { var_num } => {
                let val = self.load_variable(var_num.get(arg))?;
                self.stack.push(val);
                Ok(())
            }
            Instruction::LoadFastLoadFast { var_nums }
            | Instruction::LoadFastBorrowLoadFastBorrow { var_nums } => {
                let oparg = var_nums.get(arg);
                let (idx1, idx2) = oparg.indexes();

                #[expect(
                    clippy::tuple_array_conversions,
                    reason = "Seems like a false positive"
                )]
                for idx in [idx1, idx2] {
                    let val = self.load_variable(idx)?;
                    self.stack.push(val);
                }
                Ok(())
            }
            Instruction::LoadGlobal { namei } => {
                let oparg = namei.get(arg);
                let name = &bytecode.names[oparg.name_idx()];

                if name.as_ref() != bytecode.obj_name.as_ref() {
                    Err(JitCompileError::NotSupported)
                } else {
                    self.stack.push(JitValue::FuncRef(func_ref));
                    if oparg.push_null() {
                        self.stack.push(JitValue::Null);
                    }
                    Ok(())
                }
            }
            Instruction::Nop | Instruction::NotTaken => Ok(()),
            Instruction::PopJumpIfFalse { .. } => {
                let cond = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                let val = self.boolean_val(cond)?;
                let jump_label = Self::instruction_target(offset, instruction, arg)?
                    .ok_or(JitCompileError::BadBytecode)?;
                let (jump_block, jump_args) = self.labeled_block_and_args(jump_label)?;
                // Only entered from here, so it needs no parameters.
                let fallthrough_block = self.builder.create_block();

                self.builder
                    .ins()
                    .brif(val, fallthrough_block, &[], jump_block, &jump_args);
                self.builder.switch_to_block(fallthrough_block);

                Ok(())
            }
            Instruction::PopJumpIfTrue { .. } => {
                let cond = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                let val = self.boolean_val(cond)?;
                let jump_label = Self::instruction_target(offset, instruction, arg)?
                    .ok_or(JitCompileError::BadBytecode)?;
                let (jump_block, jump_args) = self.labeled_block_and_args(jump_label)?;
                // Only entered from here, so it needs no parameters.
                let fallthrough_block = self.builder.create_block();

                self.builder
                    .ins()
                    .brif(val, jump_block, &jump_args, fallthrough_block, &[]);
                self.builder.switch_to_block(fallthrough_block);

                Ok(())
            }
            Instruction::PopTop => {
                self.stack.pop();
                Ok(())
            }
            Instruction::Resume { .. } => {
                // TODO: Implement the resume instruction
                Ok(())
            }
            Instruction::ReturnValue => {
                let val = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                self.return_value(val)
            }
            Instruction::StoreFast { var_num } => {
                let val = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                self.store_variable(var_num.get(arg), val)
            }
            Instruction::StoreFastLoadFast { var_nums } => {
                let oparg = var_nums.get(arg);
                let (store_idx, load_idx) = oparg.indexes();
                let val = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                self.store_variable(store_idx, val)?;
                let val = self.load_variable(load_idx)?;
                self.stack.push(val);
                Ok(())
            }
            Instruction::StoreFastStoreFast { var_nums } => {
                let oparg = var_nums.get(arg);
                let (idx1, idx2) = oparg.indexes();
                let val1 = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                self.store_variable(idx1, val1)?;
                let val2 = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                self.store_variable(idx2, val2)
            }
            Instruction::Swap { i: index } => {
                // Swaps the top with the n-th entry, where the top is the first.
                let len = self.stack.len();
                let i = len - 1;
                let j = len - index.get(arg) as usize;
                self.stack.swap(i, j);
                Ok(())
            }
            Instruction::ToBool => {
                let a = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                let value = self.boolean_val(a)?;
                let value = self.new_value(JitType::Bool, value)?;
                self.stack.push(value);
                Ok(())
            }
            Instruction::UnaryNot => {
                let val = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                let boolean = match val.to_type_and_value() {
                    Some((JitType::Bool, val)) => val,
                    _ => return Err(JitCompileError::BadBytecode),
                };
                let not_boolean = self.builder.ins().bxor_imm_u(boolean, 1);
                let not_boolean = self.new_value(JitType::Bool, not_boolean)?;
                self.stack.push(not_boolean);
                Ok(())
            }
            Instruction::UnaryNegative => {
                let val = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;
                match val.to_type_and_value() {
                    Some((JitType::Int, val)) => {
                        // Compile minus as 0 - val.
                        let zero = self.builder.ins().iconst(types::I64, 0);
                        let out = self.compile_sub(zero, val);
                        let out = self.new_value(JitType::Int, out)?;
                        self.stack.push(out);
                        Ok(())
                    }
                    _ => Err(JitCompileError::NotSupported),
                }
            }
            Instruction::UnpackSequence { count } => {
                let val = self.stack.pop().ok_or(JitCompileError::BadBytecode)?;

                let elements = match val {
                    JitValue::Tuple(elements) => elements,
                    _ => return Err(JitCompileError::NotSupported),
                };

                if elements.len() != count.get(arg) as usize {
                    return Err(JitCompileError::NotSupported);
                }

                self.stack.extend(elements.into_iter().rev());
                Ok(())
            }
            _ => Err(JitCompileError::NotSupported),
        }
    }

    fn compile_sub(&mut self, a: Value, b: Value) -> Value {
        let (out, carry) = self.builder.ins().ssub_overflow(a, b);
        self.builder.ins().trapnz(carry, TrapCode::INTEGER_OVERFLOW);
        out
    }

    /// Used by `compile_floordiv` and `compile_mod`: Cranelift's `sdiv` and
    /// `srem` follow C semantics. While C rounds towards zero, Python rounds
    /// towards negative infinity. For `a // b` or `a % b`, the C result needs
    /// to be adjusted to match the Python result if 1) the remainder of
    /// `a / b` is non-zero and 2) `a` and `b` differ in sign. Note that the
    /// passed-in remainder `r` has the same sign as `a`.
    fn needs_floor_adjust(&mut self, r: Value, b: Value) -> Value {
        let nonzero = self.builder.ins().icmp_imm_s(IntCC::NotEqual, r, 0);

        // `r` has the sign of `a`, so this compares the signs of `a` and `b`.
        // (r ^ b) < 0 is a branch-free sign comparison. The top bit of an i64
        // is its sign bit, and XOR sets a bit when the two inputs differ
        // there. So the result's top bit is 1, which makes the value
        // negative, exactly when r and b have different signs.
        let signs = self.builder.ins().bxor(r, b);
        let signs_differ = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, signs, 0);

        // Both comparisons yield 0 or 1, so a bitwise AND acts as a logical
        // AND, without a branch.
        self.builder.ins().band(nonzero, signs_differ)
    }

    /// Python's `a // b`: `sdiv` rounds toward zero, so step down by one where
    /// the remainder shows the quotient was rounded up.
    fn compile_floordiv(&mut self, a: Value, b: Value) -> Value {
        let q = self.builder.ins().sdiv(a, b);
        // Derive the remainder from `q` rather than emitting `srem`, which
        // Cranelift would lower to a second division. `q * b` can't
        // overflow: `|q * b| <= |a|`, and `i64::MIN / -1` already trapped in
        // `sdiv`.
        let qb = self.builder.ins().imul(q, b);
        let r = self.builder.ins().isub(a, qb);
        let adjust = self.needs_floor_adjust(r, b);
        let adjust = self.builder.ins().uextend(types::I64, adjust);
        self.builder.ins().isub(q, adjust)
    }

    /// Python's `a % b`: the result takes the divisor's sign, where `srem`'s
    /// takes the dividend's.
    fn compile_mod(&mut self, a: Value, b: Value) -> Value {
        let r = self.builder.ins().srem(a, b);
        let adjust = self.needs_floor_adjust(r, b);
        let zero = self.builder.ins().iconst(types::I64, 0);
        let step = self.builder.ins().select(adjust, b, zero);
        self.builder.ins().iadd(r, step)
    }

    /// Creates a double–double (DDValue) from a regular f64 constant.
    /// The high part is set to x and the low part is set to 0.0.
    fn dd_from_f64(&mut self, x: f64) -> DDValue {
        DDValue {
            hi: self.builder.ins().f64const(x),
            lo: self.builder.ins().f64const(0.0),
        }
    }

    /// Creates a DDValue from a Value (assumed to represent an f64).
    /// This function initializes the high part with x and the low part to 0.0.
    fn dd_from_value(&mut self, x: Value) -> DDValue {
        DDValue {
            hi: x,
            lo: self.builder.ins().f64const(0.0),
        }
    }

    /// Creates a DDValue from two f64 parts.
    /// The 'hi' parameter sets the high part and 'lo' sets the low part.
    fn dd_from_parts(&mut self, hi: f64, lo: f64) -> DDValue {
        DDValue {
            hi: self.builder.ins().f64const(hi),
            lo: self.builder.ins().f64const(lo),
        }
    }

    /// Converts a DDValue back to a single f64 value by adding the high and low parts.
    fn dd_to_f64(&mut self, dd: DDValue) -> Value {
        self.builder.ins().fadd(dd.hi, dd.lo)
    }

    /// Computes the negation of a DDValue.
    /// It subtracts both the high and low parts from zero.
    fn dd_neg(&mut self, dd: DDValue) -> DDValue {
        let zero = self.builder.ins().f64const(0.0);
        DDValue {
            hi: self.builder.ins().fsub(zero, dd.hi),
            lo: self.builder.ins().fsub(zero, dd.lo),
        }
    }

    /// Adds two DDValue numbers using error-free transformations to maintain extra precision.
    /// It carefully adds the high parts, computes the rounding error, adds the low parts along with the error,
    /// and then normalizes the result.
    fn dd_add(&mut self, a: DDValue, b: DDValue) -> DDValue {
        // Compute the sum of the high parts.
        let s = self.builder.ins().fadd(a.hi, b.hi);
        // Compute t = s - a.hi to capture part of the rounding error.
        let t = self.builder.ins().fsub(s, a.hi);
        // Compute the error e from the high part additions.
        let s_minus_t = self.builder.ins().fsub(s, t);
        let part1 = self.builder.ins().fsub(a.hi, s_minus_t);
        let part2 = self.builder.ins().fsub(b.hi, t);
        let e = self.builder.ins().fadd(part1, part2);
        // Sum the low parts along with the error.
        let lo = self.builder.ins().fadd(a.lo, b.lo);
        let lo_sum = self.builder.ins().fadd(lo, e);
        // Renormalize: add the low sum to s and compute a new low component.
        let hi_new = self.builder.ins().fadd(s, lo_sum);
        let hi_new_minus_s = self.builder.ins().fsub(hi_new, s);
        let lo_new = self.builder.ins().fsub(lo_sum, hi_new_minus_s);
        DDValue {
            hi: hi_new,
            lo: lo_new,
        }
    }

    /// Subtracts DDValue b from DDValue a by negating b and then using the addition function.
    fn dd_sub(&mut self, a: DDValue, b: DDValue) -> DDValue {
        let neg_b = self.dd_neg(b);
        self.dd_add(a, neg_b)
    }

    /// Multiplies two DDValue numbers using double–double arithmetic.
    /// It calculates the high product, uses a fused multiply–add (FMA) to capture rounding error,
    /// computes the cross products, and then normalizes the result.
    fn dd_mul(&mut self, a: DDValue, b: DDValue) -> DDValue {
        // p = a.hi * b.hi (primary product)
        let p = self.builder.ins().fmul(a.hi, b.hi);
        // err = fma(a.hi, b.hi, -p) recovers the rounding error.
        let zero = self.builder.ins().f64const(0.0);
        let neg_p = self.builder.ins().fsub(zero, p);
        let err = self.builder.ins().fma(a.hi, b.hi, neg_p);
        // Compute cross terms: a.hi*b.lo + a.lo*b.hi.
        let a_hi_b_lo = self.builder.ins().fmul(a.hi, b.lo);
        let a_lo_b_hi = self.builder.ins().fmul(a.lo, b.hi);
        let cross = self.builder.ins().fadd(a_hi_b_lo, a_lo_b_hi);
        // Sum p and the cross terms.
        let s = self.builder.ins().fadd(p, cross);
        // Isolate rounding error from the addition.
        let t = self.builder.ins().fsub(s, p);
        let s_minus_t = self.builder.ins().fsub(s, t);
        let part1 = self.builder.ins().fsub(p, s_minus_t);
        let part2 = self.builder.ins().fsub(cross, t);
        let e = self.builder.ins().fadd(part1, part2);
        // Include the error from the low parts multiplication.
        let a_lo_b_lo = self.builder.ins().fmul(a.lo, b.lo);
        let err_plus_e = self.builder.ins().fadd(err, e);
        let lo_sum = self.builder.ins().fadd(err_plus_e, a_lo_b_lo);
        // Renormalize the sum.
        let hi_new = self.builder.ins().fadd(s, lo_sum);
        let hi_new_minus_s = self.builder.ins().fsub(hi_new, s);
        let lo_new = self.builder.ins().fsub(lo_sum, hi_new_minus_s);
        DDValue {
            hi: hi_new,
            lo: lo_new,
        }
    }

    /// Multiplies a DDValue by a regular f64 (Value) using similar techniques as dd_mul.
    /// It multiplies both the high and low parts by b, computes the rounding error,
    /// and then renormalizes the result.
    fn dd_mul_f64(&mut self, a: DDValue, b: Value) -> DDValue {
        // p = a.hi * b (primary product)
        let p = self.builder.ins().fmul(a.hi, b);
        // Compute the rounding error using fma.
        let zero = self.builder.ins().f64const(0.0);
        let neg_p = self.builder.ins().fsub(zero, p);
        let err = self.builder.ins().fma(a.hi, b, neg_p);
        // Multiply the low part.
        let cross = self.builder.ins().fmul(a.lo, b);
        // Sum the primary product and the low multiplication.
        let s = self.builder.ins().fadd(p, cross);
        // Capture rounding error from addition.
        let t = self.builder.ins().fsub(s, p);
        let s_minus_t = self.builder.ins().fsub(s, t);
        let part1 = self.builder.ins().fsub(p, s_minus_t);
        let part2 = self.builder.ins().fsub(cross, t);
        let e = self.builder.ins().fadd(part1, part2);
        // Combine the error components.
        let lo_sum = self.builder.ins().fadd(err, e);
        // Renormalize to form the final double–double number.
        let hi_new = self.builder.ins().fadd(s, lo_sum);
        let hi_new_minus_s = self.builder.ins().fsub(hi_new, s);
        let lo_new = self.builder.ins().fsub(lo_sum, hi_new_minus_s);
        DDValue {
            hi: hi_new,
            lo: lo_new,
        }
    }

    /// Scales a DDValue by multiplying both its high and low parts by the given factor.
    fn dd_scale(&mut self, dd: DDValue, factor: Value) -> DDValue {
        DDValue {
            hi: self.builder.ins().fmul(dd.hi, factor),
            lo: self.builder.ins().fmul(dd.lo, factor),
        }
    }

    /// Approximates ln(1+f) using its Taylor series expansion in double–double arithmetic.
    /// It computes the series ∑ (-1)^(i-1) * f^i / i from i = 1 to 1000 for high precision.
    fn dd_ln_1p_series(&mut self, f: Value) -> DDValue {
        // Convert f to a DDValue and initialize the sum and term.
        let f_dd = self.dd_from_value(f);
        let mut sum = f_dd.clone();
        let mut term = f_dd;
        // Alternating sign starts at -1 for the second term.
        let mut sign = -1.0_f64;
        let range = 1000;

        // Loop over terms from i = 2 to 1000.
        for i in 2..=range {
            // Compute f^i by multiplying the previous term by f.
            term = self.dd_mul_f64(term, f);
            // Divide the term by i.
            let inv_i = 1.0 / (i as f64);
            let c_inv_i = self.builder.ins().f64const(inv_i);
            let term_div = self.dd_mul_f64(term.clone(), c_inv_i);
            // Multiply by the alternating sign.
            let dd_sign = self.dd_from_f64(sign);
            let to_add = self.dd_mul(dd_sign, term_div);
            // Add the term to the cumulative sum.
            sum = self.dd_add(sum, to_add);
            // Flip the sign for the next term.
            sign = -sign;
        }
        sum
    }

    /// Computes the natural logarithm ln(x) in double–double arithmetic.
    /// It first checks for domain errors (x ≤ 0 or NaN), then extracts the exponent
    /// and mantissa from the bit-level representation of x. It computes ln(mantissa) using
    /// the ln(1+f) series and adds k*ln2 to obtain ln(x).
    fn dd_ln(&mut self, x: Value) -> DDValue {
        // (A) Prepare a DDValue representing NaN.
        let dd_nan = self.dd_from_f64(f64::NAN);

        // Build a zero constant for comparisons.
        let zero_f64 = self.builder.ins().f64const(0.0);

        // Check if x is less than or equal to 0 or is NaN.
        let cmp_le = self
            .builder
            .ins()
            .fcmp(FloatCC::LessThanOrEqual, x, zero_f64);
        let cmp_nan = self.builder.ins().fcmp(FloatCC::Unordered, x, x);
        let need_nan = self.builder.ins().bor(cmp_le, cmp_nan);

        // (B) Reinterpret the bits of x as an integer.
        let bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), x);

        // (C) Extract the exponent (top 11 bits) from the bit representation.
        let shift_52 = self.builder.ins().ushr_imm_u(bits, 52);
        let exponent_mask = self.builder.ins().iconst(types::I64, 0x7FF);
        let exponent = self.builder.ins().band(shift_52, exponent_mask);

        // k = exponent - 1023 (unbias the exponent).
        let bias = self.builder.ins().iconst(types::I64, 1023);
        let k_i64 = self.builder.ins().isub(exponent, bias);

        // (D) Extract the fraction (mantissa) from the lower 52 bits.
        let fraction_mask = self.builder.ins().iconst(types::I64, 0x000F_FFFF_FFFF_FFFF);
        let fraction_part = self.builder.ins().band(bits, fraction_mask);

        // (E) For normal numbers (exponent ≠ 0), add the implicit leading 1.
        let implicit_one = self.builder.ins().iconst(types::I64, 1 << 52);
        let zero_exp = self.builder.ins().icmp_imm_u(IntCC::Equal, exponent, 0);
        let frac_one_bor = self.builder.ins().bor(fraction_part, implicit_one);
        let fraction_with_leading_one = self.builder.ins().select(
            zero_exp,
            fraction_part, // For subnormals, do not add the implicit 1.
            frac_one_bor,
        );

        // (F) Force the exponent bits to 1023, yielding a mantissa m in [1, 2).
        let new_exp = self.builder.ins().iconst(types::I64, 0x3FF0_0000_0000_0000);
        let fraction_bits = self.builder.ins().bor(fraction_with_leading_one, new_exp);
        let m = self
            .builder
            .ins()
            .bitcast(types::F64, MemFlagsData::new(), fraction_bits);

        // (G) Compute ln(m) using the series ln(1+f) with f = m - 1.
        let one_f64 = self.builder.ins().f64const(1.0);
        let f_val = self.builder.ins().fsub(m, one_f64);
        let dd_ln_m = self.dd_ln_1p_series(f_val);

        // (H) Compute k*ln2 in double–double arithmetic.
        let ln2_dd = self.dd_from_parts(
            f64::from_bits(0x3fe62e42fefa39ef),
            f64::from_bits(0x3c7abc9e3b39803f),
        );
        let k_f64 = self.builder.ins().fcvt_from_sint(types::F64, k_i64);
        let dd_ln2_k = self.dd_mul_f64(ln2_dd, k_f64);

        // Add ln(m) and k*ln2 to get the final ln(x).
        let normal_result = self.dd_add(dd_ln_m, dd_ln2_k);

        // (I) If x was nonpositive or NaN, return NaN; otherwise, return the computed result.
        let final_hi = self
            .builder
            .ins()
            .select(need_nan, dd_nan.hi, normal_result.hi);
        let final_lo = self
            .builder
            .ins()
            .select(need_nan, dd_nan.lo, normal_result.lo);

        DDValue {
            hi: final_hi,
            lo: final_lo,
        }
    }

    /// Computes the exponential function exp(x) in double–double arithmetic.
    /// It uses range reduction to write x = k*ln2 + r, computes exp(r) via a Taylor series,
    /// scales the result by 2^k, and handles overflow by checking if k exceeds the maximum.
    fn dd_exp(&mut self, dd: DDValue) -> DDValue {
        // (A) Range reduction: Convert dd to a single f64 value.
        let x = self.dd_to_f64(dd.clone());
        let ln2_f64 = self
            .builder
            .ins()
            .f64const(f64::from_bits(0x3fe62e42fefa39ef));
        let div = self.builder.ins().fdiv(x, ln2_f64);
        let half = self.builder.ins().f64const(0.5);
        let div_plus_half = self.builder.ins().fadd(div, half);
        // Rounding: floor(div + 0.5) gives the nearest integer k.
        let k = self.builder.ins().fcvt_to_sint(types::I64, div_plus_half);

        // --- OVERFLOW CHECK ---
        // Check if k is greater than the maximum exponent for finite doubles (1023).
        let max_k = self.builder.ins().iconst(types::I64, 1023);
        let is_overflow = self.builder.ins().icmp(IntCC::SignedGreaterThan, k, max_k);

        // Define infinity and zero for the overflow case.
        let inf = self.builder.ins().f64const(f64::INFINITY);
        let zero = self.builder.ins().f64const(0.0);

        // (B) Compute exp(x) normally when not overflowing.
        // Compute k*ln2 in double–double arithmetic and subtract it from x.
        let ln2_dd = self.dd_from_parts(
            f64::from_bits(0x3fe62e42fefa39ef),
            f64::from_bits(0x3c7abc9e3b39803f),
        );
        let k_f64 = self.builder.ins().fcvt_from_sint(types::F64, k);
        let k_ln2 = self.dd_mul_f64(ln2_dd, k_f64);
        let r = self.dd_sub(dd, k_ln2);

        // Compute exp(r) using a Taylor series.
        let mut sum = self.dd_from_f64(1.0); // Initialize sum to 1.
        let mut term = self.dd_from_f64(1.0); // Initialize the first term to 1.
        let n_terms = 1000;
        for i in 1..=n_terms {
            term = self.dd_mul(term, r.clone());
            let inv = 1.0 / (i as f64);
            let inv_const = self.builder.ins().f64const(inv);
            term = self.dd_mul_f64(term, inv_const);
            sum = self.dd_add(sum, term.clone());
        }

        // Reconstruct the final result by scaling with 2^k.
        let bias = self.builder.ins().iconst(types::I64, 1023);
        let k_plus_bias = self.builder.ins().iadd(k, bias);
        let shift_count = self.builder.ins().iconst(types::I64, 52);
        let shifted = self.builder.ins().ishl(k_plus_bias, shift_count);
        let two_to_k = self
            .builder
            .ins()
            .bitcast(types::F64, MemFlagsData::new(), shifted);
        let result = self.dd_scale(sum, two_to_k);

        // (C) If overflow was detected, return infinity; otherwise, return the computed value.
        let final_hi = self.builder.ins().select(is_overflow, inf, result.hi);
        let final_lo = self.builder.ins().select(is_overflow, zero, result.lo);
        DDValue {
            hi: final_hi,
            lo: final_lo,
        }
    }

    /// Computes the power function a^b (f_pow) for f64 values using double–double arithmetic for high precision.
    /// It handles different cases for the base 'a':
    /// - For a > 0: Computes exp(b * ln(a)).
    /// - For a == 0: Handles special cases for 0^b, including returning 0, 1, or a domain error.
    /// - For a < 0: Allows only an integer exponent b and adjusts the sign if b is odd.
    fn compile_fpow(&mut self, a: Value, b: Value) -> Value {
        let f64_ty = types::F64;
        let i64_ty = types::I64;
        let zero_f = self.builder.ins().f64const(0.0);
        let one_f = self.builder.ins().f64const(1.0);
        let nan_f = self.builder.ins().f64const(f64::NAN);
        let inf_f = self.builder.ins().f64const(f64::INFINITY);
        let neg_inf_f = self.builder.ins().f64const(f64::NEG_INFINITY);

        // Merge block for final result.
        let merge_block = self.builder.create_block();
        self.builder.append_block_param(merge_block, f64_ty);

        // --- Edge Case 1: b == 0.0 → return 1.0
        let cmp_b_zero = self.builder.ins().fcmp(FloatCC::Equal, b, zero_f);
        let b_zero_block = self.builder.create_block();
        let continue_block = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_b_zero, b_zero_block, &[], continue_block, &[]);
        self.builder.switch_to_block(b_zero_block);
        self.builder.ins().jump(merge_block, &[one_f.into()]);
        self.builder.switch_to_block(continue_block);

        // --- Edge Case 2: b is NaN → return NaN
        let cmp_b_nan = self.builder.ins().fcmp(FloatCC::Unordered, b, b);
        let b_nan_block = self.builder.create_block();
        let continue_block2 = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_b_nan, b_nan_block, &[], continue_block2, &[]);
        self.builder.switch_to_block(b_nan_block);
        self.builder.ins().jump(merge_block, &[nan_f.into()]);
        self.builder.switch_to_block(continue_block2);

        // --- Edge Case 3: a == 0.0 → return 0.0
        let cmp_a_zero = self.builder.ins().fcmp(FloatCC::Equal, a, zero_f);
        let a_zero_block = self.builder.create_block();
        let continue_block3 = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_a_zero, a_zero_block, &[], continue_block3, &[]);
        self.builder.switch_to_block(a_zero_block);
        self.builder.ins().jump(merge_block, &[zero_f.into()]);
        self.builder.switch_to_block(continue_block3);

        // --- Edge Case 4: a is NaN → return NaN
        let cmp_a_nan = self.builder.ins().fcmp(FloatCC::Unordered, a, a);
        let a_nan_block = self.builder.create_block();
        let continue_block4 = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_a_nan, a_nan_block, &[], continue_block4, &[]);
        self.builder.switch_to_block(a_nan_block);
        self.builder.ins().jump(merge_block, &[nan_f.into()]);
        self.builder.switch_to_block(continue_block4);

        // --- Edge Case 5: b == +infinity → return +infinity
        let cmp_b_inf = self.builder.ins().fcmp(FloatCC::Equal, b, inf_f);
        let b_inf_block = self.builder.create_block();
        let continue_block5 = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_b_inf, b_inf_block, &[], continue_block5, &[]);
        self.builder.switch_to_block(b_inf_block);
        self.builder.ins().jump(merge_block, &[inf_f.into()]);
        self.builder.switch_to_block(continue_block5);

        // --- Edge Case 6: b == -infinity → return 0.0
        let cmp_b_neg_inf = self.builder.ins().fcmp(FloatCC::Equal, b, neg_inf_f);
        let b_neg_inf_block = self.builder.create_block();
        let continue_block6 = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_b_neg_inf, b_neg_inf_block, &[], continue_block6, &[]);
        self.builder.switch_to_block(b_neg_inf_block);
        self.builder.ins().jump(merge_block, &[zero_f.into()]);
        self.builder.switch_to_block(continue_block6);

        // --- Edge Case 7: a == +infinity → return +infinity
        let cmp_a_inf = self.builder.ins().fcmp(FloatCC::Equal, a, inf_f);
        let a_inf_block = self.builder.create_block();
        let continue_block7 = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_a_inf, a_inf_block, &[], continue_block7, &[]);
        self.builder.switch_to_block(a_inf_block);
        self.builder.ins().jump(merge_block, &[inf_f.into()]);
        self.builder.switch_to_block(continue_block7);

        // --- Edge Case 8: a == -infinity → check exponent parity
        let cmp_a_neg_inf = self.builder.ins().fcmp(FloatCC::Equal, a, neg_inf_f);
        let a_neg_inf_block = self.builder.create_block();
        let continue_block8 = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_a_neg_inf, a_neg_inf_block, &[], continue_block8, &[]);

        self.builder.switch_to_block(a_neg_inf_block);
        // a is -infinity here. First, ensure that b is an integer.
        let b_floor = self.builder.ins().floor(b);
        let cmp_int = self.builder.ins().fcmp(FloatCC::Equal, b_floor, b);
        let domain_error_blk = self.builder.create_block();
        let continue_neg_inf = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_int, continue_neg_inf, &[], domain_error_blk, &[]);

        self.builder.switch_to_block(domain_error_blk);
        self.builder.ins().jump(merge_block, &[nan_f.into()]);

        self.builder.switch_to_block(continue_neg_inf);
        // b is an integer here; convert b_floor to an i64.
        let b_i64 = self.builder.ins().fcvt_to_sint(i64_ty, b_floor);
        let one_i = self.builder.ins().iconst(i64_ty, 1);
        let remainder = self.builder.ins().band(b_i64, one_i);
        let zero_i = self.builder.ins().iconst(i64_ty, 0);
        let is_odd = self.builder.ins().icmp(IntCC::NotEqual, remainder, zero_i);

        // Create separate blocks for odd and even cases.
        let odd_block = self.builder.create_block();
        let even_block = self.builder.create_block();
        self.builder.append_block_param(odd_block, f64_ty);
        self.builder.append_block_param(even_block, f64_ty);
        self.builder.ins().brif(
            is_odd,
            odd_block,
            &[neg_inf_f.into()],
            even_block,
            &[inf_f.into()],
        );

        self.builder.switch_to_block(odd_block);
        let phi_neg_inf = self.builder.block_params(odd_block)[0];
        self.builder.ins().jump(merge_block, &[phi_neg_inf.into()]);

        self.builder.switch_to_block(even_block);
        let phi_inf = self.builder.block_params(even_block)[0];
        self.builder.ins().jump(merge_block, &[phi_inf.into()]);

        self.builder.switch_to_block(continue_block8);

        // --- Normal branch: neither a nor b hit the special cases.
        // Here we branch based on the sign of a.
        let cmp_lt = self.builder.ins().fcmp(FloatCC::LessThan, a, zero_f);
        let a_neg_block = self.builder.create_block();
        let a_pos_block = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_lt, a_neg_block, &[], a_pos_block, &[]);

        // ----- Case: a > 0: Compute a^b = exp(b * ln(a)) using double–double arithmetic.
        self.builder.switch_to_block(a_pos_block);
        let ln_a_dd = self.dd_ln(a);
        let b_dd = self.dd_from_value(b);
        let product_dd = self.dd_mul(ln_a_dd, b_dd);
        let exp_dd = self.dd_exp(product_dd);
        let pos_res = self.dd_to_f64(exp_dd);
        self.builder.ins().jump(merge_block, &[pos_res.into()]);

        // ----- Case: a < 0: Only allow an integral exponent.
        self.builder.switch_to_block(a_neg_block);
        let b_floor = self.builder.ins().floor(b);
        let cmp_int = self.builder.ins().fcmp(FloatCC::Equal, b_floor, b);
        let neg_int_block = self.builder.create_block();
        let domain_error_blk = self.builder.create_block();
        self.builder
            .ins()
            .brif(cmp_int, neg_int_block, &[], domain_error_blk, &[]);

        // Domain error: non-integer exponent for negative base
        self.builder.switch_to_block(domain_error_blk);
        self.builder.ins().jump(merge_block, &[nan_f.into()]);

        // For negative base with an integer exponent:
        self.builder.switch_to_block(neg_int_block);
        let abs_a = self.builder.ins().fabs(a);
        let ln_abs_dd = self.dd_ln(abs_a);
        let b_dd = self.dd_from_value(b);
        let product_dd = self.dd_mul(ln_abs_dd, b_dd);
        let exp_dd = self.dd_exp(product_dd);
        let mag_val = self.dd_to_f64(exp_dd);

        let b_i64 = self.builder.ins().fcvt_to_sint(i64_ty, b_floor);
        let one_i = self.builder.ins().iconst(i64_ty, 1);
        let remainder = self.builder.ins().band(b_i64, one_i);
        let zero_i = self.builder.ins().iconst(i64_ty, 0);
        let is_odd = self.builder.ins().icmp(IntCC::NotEqual, remainder, zero_i);

        let odd_block = self.builder.create_block();
        let even_block = self.builder.create_block();
        // Append block parameters for both branches:
        self.builder.append_block_param(odd_block, f64_ty);
        self.builder.append_block_param(even_block, f64_ty);
        // Pass mag_val to both branches:
        self.builder.ins().brif(
            is_odd,
            odd_block,
            &[mag_val.into()],
            even_block,
            &[mag_val.into()],
        );

        self.builder.switch_to_block(odd_block);
        let phi_mag_val = self.builder.block_params(odd_block)[0];
        let neg_val = self.builder.ins().fneg(phi_mag_val);
        self.builder.ins().jump(merge_block, &[neg_val.into()]);

        self.builder.switch_to_block(even_block);
        let phi_mag_val_even = self.builder.block_params(even_block)[0];
        self.builder
            .ins()
            .jump(merge_block, &[phi_mag_val_even.into()]);

        // ----- Merge: Return the final result.
        self.builder.switch_to_block(merge_block);
        self.builder.block_params(merge_block)[0]
    }

    fn compile_ipow(&mut self, a: Value, b: Value) -> Value {
        let zero = self.builder.ins().iconst(types::I64, 0);
        let one_i64 = self.builder.ins().iconst(types::I64, 1);

        // Create required blocks
        let check_negative = self.builder.create_block();
        let handle_negative = self.builder.create_block();
        let loop_block = self.builder.create_block();
        let continue_block = self.builder.create_block();
        let exit_block = self.builder.create_block();

        // Set up block parameters
        self.builder.append_block_param(check_negative, types::I64); // exponent
        self.builder.append_block_param(check_negative, types::I64); // base

        self.builder.append_block_param(handle_negative, types::I64); // abs(exponent)
        self.builder.append_block_param(handle_negative, types::I64); // base

        self.builder.append_block_param(loop_block, types::I64); // exponent
        self.builder.append_block_param(loop_block, types::I64); // result
        self.builder.append_block_param(loop_block, types::I64); // base

        self.builder.append_block_param(exit_block, types::I64); // final result

        // Set up parameters for continue_block
        self.builder.append_block_param(continue_block, types::I64); // exponent
        self.builder.append_block_param(continue_block, types::I64); // result
        self.builder.append_block_param(continue_block, types::I64); // base

        // Initial jump to check if exponent is negative
        self.builder
            .ins()
            .jump(check_negative, &[b.into(), a.into()]);

        // Check if exponent is negative
        self.builder.switch_to_block(check_negative);
        let params = self.builder.block_params(check_negative);
        let exp_check = params[0];
        let base_check = params[1];

        let is_negative = self
            .builder
            .ins()
            .icmp(IntCC::SignedLessThan, exp_check, zero);
        self.builder.ins().brif(
            is_negative,
            handle_negative,
            &[exp_check.into(), base_check.into()],
            loop_block,
            &[exp_check.into(), one_i64.into(), base_check.into()],
        );

        // Handle negative exponent (return 0 for integer exponentiation)
        self.builder.switch_to_block(handle_negative);
        self.builder.ins().jump(exit_block, &[zero.into()]); // Return 0 for negative exponents

        // Loop block logic (square-and-multiply algorithm)
        self.builder.switch_to_block(loop_block);
        let params = self.builder.block_params(loop_block);
        let exp_phi = params[0];
        let result_phi = params[1];
        let base_phi = params[2];

        // Check if exponent is zero
        let is_zero = self.builder.ins().icmp(IntCC::Equal, exp_phi, zero);
        self.builder.ins().brif(
            is_zero,
            exit_block,
            &[result_phi.into()],
            continue_block,
            &[exp_phi.into(), result_phi.into(), base_phi.into()],
        );

        // Continue block for non-zero case
        self.builder.switch_to_block(continue_block);
        let params = self.builder.block_params(continue_block);
        let exp_phi = params[0];
        let result_phi = params[1];
        let base_phi = params[2];

        // If exponent is odd, multiply result by base
        let is_odd = self.builder.ins().band_imm_u(exp_phi, 1);
        let is_odd = self.builder.ins().icmp_imm_u(IntCC::Equal, is_odd, 1);
        let mul_result = self.builder.ins().imul(result_phi, base_phi);
        let new_result = self.builder.ins().select(is_odd, mul_result, result_phi);

        // Square the base and divide exponent by 2
        let squared_base = self.builder.ins().imul(base_phi, base_phi);
        let new_exp = self.builder.ins().sshr_imm_u(exp_phi, 1);
        self.builder.ins().jump(
            loop_block,
            &[new_exp.into(), new_result.into(), squared_base.into()],
        );

        // Exit block
        self.builder.switch_to_block(exit_block);
        let res = self.builder.block_params(exit_block)[0];

        // Seal all blocks
        self.builder.seal_block(check_negative);
        self.builder.seal_block(handle_negative);
        self.builder.seal_block(loop_block);
        self.builder.seal_block(continue_block);
        self.builder.seal_block(exit_block);

        res
    }
}
