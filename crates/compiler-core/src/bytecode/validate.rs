//! Static control-flow stack-depth validation for untrusted bytecode.

use super::{CodeUnit, Opcode, StackEffect, decode_exception_table};
use alloc::{vec, vec::Vec};
use core::fmt;

/// Error returned when a code object's bytecode, exception table, or
/// `co_stacksize` fails static stack-depth validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BytecodeValidationError {
    InvalidStackSize,
    InvalidOpcode(usize),
    TruncatedExtendedArg(usize),
    TooManyExtendedArgs(usize),
    OpargOutOfRange(usize),
    TruncatedCache(usize),
    InvalidJumpTarget(usize),
    InvalidExceptionHandler(usize),
    StackUnderflow(usize),
    StackOverflow(usize),
    InconsistentStackDepth(usize),
    FallthroughPastEnd(usize),
}

impl fmt::Display for BytecodeValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStackSize => f.write_str("co_stacksize out of range"),
            Self::InvalidOpcode(pc) => write!(f, "invalid or non-base opcode at offset {pc}"),
            Self::TruncatedExtendedArg(pc) => {
                write!(
                    f,
                    "EXTENDED_ARG at offset {pc} has no following instruction"
                )
            }
            Self::TooManyExtendedArgs(pc) => {
                write!(f, "too many EXTENDED_ARG prefixes at offset {pc}")
            }
            Self::OpargOutOfRange(pc) => write!(f, "oparg out of range at offset {pc}"),
            Self::TruncatedCache(pc) => write!(f, "truncated inline cache at offset {pc}"),
            Self::InvalidJumpTarget(pc) => write!(f, "invalid jump target at offset {pc}"),
            Self::InvalidExceptionHandler(pc) => {
                write!(f, "invalid exception handler for offset {pc}")
            }
            Self::StackUnderflow(pc) => write!(f, "stack underflow at offset {pc}"),
            Self::StackOverflow(pc) => write!(f, "stack overflow at offset {pc}"),
            Self::InconsistentStackDepth(pc) => {
                write!(f, "inconsistent stack depth at offset {pc}")
            }
            Self::FallthroughPastEnd(pc) => {
                write!(f, "execution falls off end of bytecode after offset {pc}")
            }
        }
    }
}

impl core::error::Error for BytecodeValidationError {}

const MAX_EXTENDED_ARGS: usize = 3;
// Keep `stack_effect_info`'s internal `i32` arithmetic (e.g. `oparg * 2`,
// `5 + (oparg - 1)`) well clear of overflow.
const MAX_SAFE_OPARG: u32 = (i32::MAX as u32) / 4;

fn requires_nonzero_oparg(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Copy
            | Opcode::Swap
            | Opcode::ListAppend
            | Opcode::ListExtend
            | Opcode::SetAdd
            | Opcode::SetUpdate
            | Opcode::DictUpdate
            | Opcode::DictMerge
            | Opcode::MapAdd
    )
}

fn popped_before_raise(op: Opcode, effect: StackEffect) -> u32 {
    match op {
        Opcode::CleanupThrow
        | Opcode::Copy
        | Opcode::ForIter
        | Opcode::GetAnext
        | Opcode::GetLen
        | Opcode::ImportFrom
        | Opcode::MatchKeys
        | Opcode::MatchMapping
        | Opcode::MatchSequence
        | Opcode::PushExcInfo
        | Opcode::Swap
        | Opcode::WithExceptStart
        // `yield_value_event` runs before popping, and `gen.throw()` pushes
        // `None` back onto the stack before calling `unwind_blocks`.
        | Opcode::YieldValue => 0,
        Opcode::CheckExcMatch
        | Opcode::DictMerge
        | Opcode::DictUpdate
        | Opcode::ListAppend
        | Opcode::ListExtend
        | Opcode::Reraise
        | Opcode::Send
        | Opcode::SetAdd
        | Opcode::SetUpdate => 1,
        Opcode::MapAdd => 2,
        _ => effect.popped(),
    }
}

/// Validate that every reachable instruction in `instructions` stays within
/// `0..=stacksize`, never underflows the value stack, lands only on valid
/// instruction boundaries, and arrives at join points with a consistent depth.
///
/// Exception-table handlers covering reachable instructions are checked with
/// the same entry depth calculation used by frame unwinding:
/// `entry.depth + usize::from(entry.push_lasti) + 1`.
pub fn validate_stack_bounds(
    instructions: &[CodeUnit],
    exceptiontable: &[u8],
    stacksize: u32,
) -> Result<(), BytecodeValidationError> {
    if instructions.is_empty() {
        return Ok(());
    }
    if stacksize > i32::MAX as u32 {
        return Err(BytecodeValidationError::InvalidStackSize);
    }

    let len = instructions.len();
    let mut is_instr_start = vec![false; len];
    let mut pc = 0;
    while pc < len {
        is_instr_start[pc] = true;
        let op = instructions[pc].op.as_opcode();
        let step = 1usize.saturating_add(op.cache_entries());
        match pc.checked_add(step) {
            Some(next) => pc = next,
            None => break,
        }
    }

    let handlers = decode_exception_table(exceptiontable);
    let mut nom_depths = vec![-1i32; len];
    let mut slacks = vec![0u32; len];
    let mut revisits = vec![0u8; len];
    let mut worklist = Vec::new();

    #[allow(clippy::too_many_arguments)]
    let push_state = |target: usize,
                      nom: u32,
                      mut slack: u32,
                      widen_cap: Option<u32>,
                      nom_depths: &mut [i32],
                      slacks: &mut [u32],
                      revisits: &mut [u8],
                      worklist: &mut Vec<usize>|
     -> Result<(), BytecodeValidationError> {
        if target >= len || !is_instr_start[target] {
            return Err(BytecodeValidationError::InvalidJumpTarget(target));
        }
        if nom > stacksize {
            return Err(BytecodeValidationError::StackOverflow(target));
        }
        let existing = nom_depths[target];
        let nom_i32 = nom as i32;
        if existing < 0 {
            nom_depths[target] = nom_i32;
            slacks[target] = slack;
            worklist.push(target);
            Ok(())
        } else if existing == nom_i32 {
            if slack > slacks[target] {
                revisits[target] = revisits[target].saturating_add(1);
                if revisits[target] >= 4 {
                    slack = slack.max(widen_cap.unwrap_or(nom));
                }
                if slack > slacks[target] {
                    slacks[target] = slack;
                    worklist.push(target);
                }
            }
            Ok(())
        } else {
            Err(BytecodeValidationError::InconsistentStackDepth(target))
        }
    };

    push_state(
        0,
        0,
        0,
        None,
        &mut nom_depths,
        &mut slacks,
        &mut revisits,
        &mut worklist,
    )?;

    while let Some(start_pc) = worklist.pop() {
        let nom = nom_depths[start_pc] as u32;
        let slack = slacks[start_pc];
        let min_depth = nom - slack;

        // Decode EXTENDED_ARG prefix chain.
        let mut oparg = 0u32;
        let mut ext_count = 0usize;
        let mut cur_pc = start_pc;
        let (final_pc, op) = loop {
            if cur_pc >= len || !is_instr_start[cur_pc] {
                return Err(BytecodeValidationError::TruncatedExtendedArg(start_pc));
            }
            let unit = &instructions[cur_pc];
            let op = unit.op.as_opcode();
            oparg = (oparg << 8) | u32::from(u8::from(unit.arg));
            if matches!(op, Opcode::ExtendedArg) {
                ext_count += 1;
                if ext_count > MAX_EXTENDED_ARGS {
                    return Err(BytecodeValidationError::TooManyExtendedArgs(start_pc));
                }
                cur_pc = cur_pc
                    .checked_add(1)
                    .ok_or(BytecodeValidationError::TruncatedExtendedArg(start_pc))?;
                if cur_pc >= len {
                    return Err(BytecodeValidationError::TruncatedExtendedArg(start_pc));
                }
                continue;
            }
            break (cur_pc, op);
        };

        if op.deopt().is_some()
            || op.is_instrumented()
            || matches!(
                op,
                Opcode::Cache | Opcode::Reserved | Opcode::EnterExecutor | Opcode::TraceRecord
            )
        {
            return Err(BytecodeValidationError::InvalidOpcode(final_pc));
        }

        let next_pc = final_pc
            .checked_add(1)
            .and_then(|v| v.checked_add(op.cache_entries()))
            .filter(|&v| v <= len)
            .ok_or(BytecodeValidationError::TruncatedCache(final_pc))?;

        if oparg > MAX_SAFE_OPARG
            || (requires_nonzero_oparg(op) && oparg == 0)
            || (matches!(op, Opcode::BuildSlice) && !matches!(oparg, 2 | 3))
            || (matches!(op, Opcode::RaiseVarargs) && oparg > 3)
        {
            return Err(BytecodeValidationError::OpargOutOfRange(final_pc));
        }

        let effect = op.stack_effect_info(oparg);
        if min_depth < effect.popped() {
            return Err(BytecodeValidationError::StackUnderflow(final_pc));
        }
        let new_nom = (nom - effect.popped())
            .checked_add(effect.pushed())
            .ok_or(BytecodeValidationError::StackOverflow(final_pc))?;
        if new_nom > stacksize {
            return Err(BytecodeValidationError::StackOverflow(final_pc));
        }

        // First covering exception handler matches `find_exception_handler`.
        // Track any shortfall between `entry.depth` and the minimum live depth
        // at raise time so handlers like `<genexpr>`'s `StopIterationError`
        // cleanup pass while handlers that pop below what unwinding left fail.
        let final_pc_u32 = u32::try_from(final_pc).unwrap_or(u32::MAX);
        if let Some(entry) = handlers
            .iter()
            .find(|entry| final_pc_u32 >= entry.start && final_pc_u32 < entry.end)
        {
            let unwind_depth = u32::from(entry.depth);
            let handler_nom = unwind_depth
                .checked_add(u32::from(entry.push_lasti))
                .and_then(|d| d.checked_add(1))
                .ok_or(BytecodeValidationError::InvalidExceptionHandler(final_pc))?;
            let target = entry.target as usize;
            if target >= len || !is_instr_start[target] {
                return Err(BytecodeValidationError::InvalidExceptionHandler(final_pc));
            }
            if handler_nom > stacksize {
                return Err(BytecodeValidationError::StackOverflow(target));
            }
            let min_at_raise = min_depth - popped_before_raise(op, effect);
            let handler_slack = unwind_depth.saturating_sub(min_at_raise);
            push_state(
                target,
                handler_nom,
                handler_slack,
                Some(unwind_depth),
                &mut nom_depths,
                &mut slacks,
                &mut revisits,
                &mut worklist,
            )?;
        }

        if op.has_jump() && !matches!(op, Opcode::EndAsyncFor) {
            let target = match op {
                Opcode::JumpBackward | Opcode::JumpBackwardNoInterrupt => next_pc
                    .checked_sub(oparg as usize)
                    .ok_or(BytecodeValidationError::InvalidJumpTarget(final_pc))?,
                _ => next_pc
                    .checked_add(oparg as usize)
                    .ok_or(BytecodeValidationError::InvalidJumpTarget(final_pc))?,
            };
            if target >= len || !is_instr_start[target] {
                return Err(BytecodeValidationError::InvalidJumpTarget(final_pc));
            }
            if matches!(op, Opcode::ForIter) {
                // `frame.rs::for_iter_jump_target` skips an END_FOR at target without pushing.
                let adjusted = if matches!(instructions[target].op.as_opcode(), Opcode::EndFor) {
                    target
                        .checked_add(1)
                        .filter(|&v| v < len && is_instr_start[v])
                        .ok_or(BytecodeValidationError::InvalidJumpTarget(final_pc))?
                } else {
                    target
                };
                push_state(
                    adjusted,
                    nom,
                    slack,
                    None,
                    &mut nom_depths,
                    &mut slacks,
                    &mut revisits,
                    &mut worklist,
                )?;
            } else {
                let jump_delta = i64::from(op.stack_effect_jump(oparg));
                if i64::from(min_depth) + jump_delta < 0 {
                    return Err(BytecodeValidationError::StackUnderflow(final_pc));
                }
                let jump_nom = i64::from(nom) + jump_delta;
                if jump_nom > i64::from(stacksize) {
                    return Err(BytecodeValidationError::StackOverflow(final_pc));
                }
                push_state(
                    target,
                    jump_nom as u32,
                    slack,
                    None,
                    &mut nom_depths,
                    &mut slacks,
                    &mut revisits,
                    &mut worklist,
                )?;
            }
        }

        if !op.is_no_fallthrough() && !matches!(op, Opcode::InterpreterExit) {
            if next_pc >= len {
                return Err(BytecodeValidationError::FallthroughPastEnd(final_pc));
            }
            push_state(
                next_pc,
                new_nom,
                slack,
                None,
                &mut nom_depths,
                &mut slacks,
                &mut revisits,
                &mut worklist,
            )?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::{Arg, ExceptionTableEntry, Instruction, encode_exception_table};

    fn unit(op: Instruction, arg: u8) -> CodeUnit {
        CodeUnit {
            op,
            arg: arg.into(),
        }
    }

    #[test]
    fn accepts_empty_and_simple_return() {
        assert_eq!(validate_stack_bounds(&[], &[], 0), Ok(()));
        let code = [
            unit(
                Instruction::Resume {
                    context: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::Cache, 0),
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::ReturnValue, 0),
        ];
        assert_eq!(validate_stack_bounds(&code, &[], 1), Ok(()));
        assert_eq!(
            validate_stack_bounds(&code, &[], 0),
            Err(BytecodeValidationError::StackOverflow(2))
        );
    }

    #[test]
    fn rejects_copy_swap_call_underflow_and_zero_oparg() {
        let copy_oob = [
            unit(Instruction::Copy { i: Arg::marker() }, 100),
            unit(Instruction::ReturnValue, 0),
        ];
        assert_eq!(
            validate_stack_bounds(&copy_oob, &[], 4),
            Err(BytecodeValidationError::StackUnderflow(0))
        );

        let copy_zero = [
            unit(Instruction::Copy { i: Arg::marker() }, 0),
            unit(Instruction::ReturnValue, 0),
        ];
        assert_eq!(
            validate_stack_bounds(&copy_zero, &[], 4),
            Err(BytecodeValidationError::OpargOutOfRange(0))
        );

        let swap_zero = [
            unit(Instruction::Swap { i: Arg::marker() }, 0),
            unit(Instruction::ReturnValue, 0),
        ];
        assert_eq!(
            validate_stack_bounds(&swap_zero, &[], 4),
            Err(BytecodeValidationError::OpargOutOfRange(0))
        );

        let swap_oob = [
            unit(Instruction::Swap { i: Arg::marker() }, 2),
            unit(Instruction::ReturnValue, 0),
        ];
        assert_eq!(
            validate_stack_bounds(&swap_oob, &[], 4),
            Err(BytecodeValidationError::StackUnderflow(0))
        );

        let call_oob = [
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(
                Instruction::Call {
                    argc: Arg::marker(),
                },
                2,
            ),
            unit(Instruction::Cache, 0),
            unit(Instruction::Cache, 0),
            unit(Instruction::Cache, 0),
            unit(Instruction::ReturnValue, 0),
        ];
        assert_eq!(
            validate_stack_bounds(&call_oob, &[], 4),
            Err(BytecodeValidationError::StackUnderflow(1))
        );
    }

    #[test]
    fn rejects_inconsistent_join_and_bad_jump_target() {
        let join = [
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(
                Instruction::PopJumpIfFalse {
                    delta: Arg::marker(),
                },
                1,
            ),
            unit(Instruction::Cache, 0),
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::ReturnValue, 0),
        ];
        assert_eq!(
            validate_stack_bounds(&join, &[], 2),
            Err(BytecodeValidationError::InconsistentStackDepth(4))
        );

        let into_cache = [
            unit(
                Instruction::JumpForward {
                    delta: Arg::marker(),
                },
                2,
            ),
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(
                Instruction::PopJumpIfFalse {
                    delta: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::Cache, 0),
            unit(Instruction::ReturnValue, 0),
        ];
        assert_eq!(
            validate_stack_bounds(&into_cache, &[], 2),
            Err(BytecodeValidationError::InvalidJumpTarget(0))
        );
    }

    #[test]
    fn accepts_exception_handler_depth_above_the_running_depth() {
        // Unwinding pops the stack down to the handler's recorded depth, so a
        // recorded depth above the depth reached at the covered instruction is
        // not an error: the pop loop just does not run. The compiler emits this
        // for `try` bodies, so rejecting it would refuse ordinary code.
        let code = [
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::ReturnValue, 0),
            unit(Instruction::ReturnValue, 0),
        ];
        let table = encode_exception_table(&[ExceptionTableEntry::new(0, 1, 2, 2, false)]);
        assert_eq!(validate_stack_bounds(&code, &table, 4), Ok(()));
    }

    #[test]
    fn rejects_exception_handler_target_past_the_bytecode() {
        let code = [
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::ReturnValue, 0),
        ];
        let table = encode_exception_table(&[ExceptionTableEntry::new(0, 1, 99, 0, false)]);
        assert_eq!(
            validate_stack_bounds(&code, &table, 4),
            Err(BytecodeValidationError::InvalidExceptionHandler(0))
        );
    }

    #[test]
    fn rejects_exception_handler_depth_past_the_declared_stack_size() {
        let code = [
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::ReturnValue, 0),
            unit(Instruction::ReturnValue, 0),
        ];
        let table = encode_exception_table(&[ExceptionTableEntry::new(0, 1, 2, 9, false)]);
        assert_eq!(
            validate_stack_bounds(&code, &table, 4),
            Err(BytecodeValidationError::StackOverflow(2))
        );
    }

    #[test]
    fn rejects_bad_exception_handler_depth() {
        let code = [
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::ReturnValue, 0),
            unit(Instruction::Copy { i: Arg::marker() }, 2),
            unit(Instruction::ReturnValue, 0),
        ];
        let table = encode_exception_table(&[ExceptionTableEntry::new(0, 1, 2, 2, false)]);
        assert_eq!(
            validate_stack_bounds(&code, &table, 4),
            Err(BytecodeValidationError::StackUnderflow(2))
        );

        let binop_code = [
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::BinaryOp { op: Arg::marker() }, 0),
            unit(Instruction::Cache, 0),
            unit(Instruction::Cache, 0),
            unit(Instruction::Cache, 0),
            unit(Instruction::Cache, 0),
            unit(Instruction::Cache, 0),
            unit(Instruction::ReturnValue, 0),
            unit(Instruction::Copy { i: Arg::marker() }, 3),
            unit(Instruction::ReturnValue, 0),
        ];
        let binop_table = encode_exception_table(&[ExceptionTableEntry::new(3, 4, 10, 2, false)]);
        assert_eq!(
            validate_stack_bounds(&binop_code, &binop_table, 4),
            Err(BytecodeValidationError::StackUnderflow(10))
        );
    }

    #[test]
    fn accepts_genexpr_stopiteration_handler_shortfall() {
        let code = [
            unit(
                Instruction::Resume {
                    context: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::Cache, 0),
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::ReturnValue, 0),
            unit(
                Instruction::CallIntrinsic1 {
                    func: Arg::marker(),
                },
                3,
            ),
            unit(
                Instruction::Reraise {
                    depth: Arg::marker(),
                },
                1,
            ),
        ];
        let table = encode_exception_table(&[ExceptionTableEntry::new(2, 3, 4, 2, true)]);
        assert_eq!(validate_stack_bounds(&code, &table, 4), Ok(()));
    }

    #[test]
    fn accepts_yield_value_cleanup_throw_handler() {
        let code = [
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(
                Instruction::LoadConst {
                    consti: Arg::marker(),
                },
                0,
            ),
            unit(Instruction::YieldValue { arg: Arg::marker() }, 1),
            unit(Instruction::ReturnValue, 0),
            unit(Instruction::CleanupThrow, 0),
            unit(Instruction::ReturnValue, 0),
        ];
        let table = encode_exception_table(&[ExceptionTableEntry::new(3, 4, 5, 3, false)]);
        assert_eq!(validate_stack_bounds(&code, &table, 4), Ok(()));
    }

    #[test]
    fn rejects_invalid_build_slice_oparg() {
        for bad in [0u8, 1u8] {
            let code = [
                unit(
                    Instruction::BuildSlice {
                        argc: Arg::marker(),
                    },
                    bad,
                ),
                unit(Instruction::ReturnValue, 0),
            ];
            assert_eq!(
                validate_stack_bounds(&code, &[], 4),
                Err(BytecodeValidationError::OpargOutOfRange(0))
            );
        }
    }
}
