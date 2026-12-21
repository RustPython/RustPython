//! Static control-flow stack-depth validation for untrusted bytecode.

use super::{CodeUnit, Opcode, decode_exception_table};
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
    let mut depths = vec![-1i32; len];
    let mut worklist = Vec::new();

    let push_state = |target: usize,
                      depth: u32,
                      depths: &mut [i32],
                      worklist: &mut Vec<usize>|
     -> Result<(), BytecodeValidationError> {
        if target >= len || !is_instr_start[target] {
            return Err(BytecodeValidationError::InvalidJumpTarget(target));
        }
        if depth > stacksize {
            return Err(BytecodeValidationError::StackOverflow(target));
        }
        let existing = depths[target];
        let depth_i32 = depth as i32;
        if existing < 0 {
            depths[target] = depth_i32;
            worklist.push(target);
            Ok(())
        } else if existing == depth_i32 {
            Ok(())
        } else {
            Err(BytecodeValidationError::InconsistentStackDepth(target))
        }
    };

    push_state(0, 0, &mut depths, &mut worklist)?;

    while let Some(start_pc) = worklist.pop() {
        let depth = depths[start_pc] as u32;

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

        if oparg > MAX_SAFE_OPARG || (requires_nonzero_oparg(op) && oparg == 0) {
            return Err(BytecodeValidationError::OpargOutOfRange(final_pc));
        }

        // First covering exception handler matches `find_exception_handler`.
        //
        // Unwinding pops down to `entry.depth` before pushing the exception, so
        // a depth below the recorded one is harmless: `while stack_len > depth`
        // simply does not run. Only the handler entry state has to fit.
        let final_pc_u32 = u32::try_from(final_pc).unwrap_or(u32::MAX);
        if let Some(entry) = handlers
            .iter()
            .find(|entry| final_pc_u32 >= entry.start && final_pc_u32 < entry.end)
        {
            let unwind_depth = u32::from(entry.depth);
            let handler_depth = unwind_depth
                .checked_add(u32::from(entry.push_lasti))
                .and_then(|d| d.checked_add(1))
                .ok_or(BytecodeValidationError::InvalidExceptionHandler(final_pc))?;
            let target = entry.target as usize;
            if target >= len || !is_instr_start[target] {
                return Err(BytecodeValidationError::InvalidExceptionHandler(final_pc));
            }
            if handler_depth > stacksize {
                return Err(BytecodeValidationError::StackOverflow(target));
            }
            push_state(target, handler_depth, &mut depths, &mut worklist)?;
        }

        let effect = op.stack_effect_info(oparg);
        if depth < effect.popped() {
            return Err(BytecodeValidationError::StackUnderflow(final_pc));
        }
        let new_depth = (depth - effect.popped())
            .checked_add(effect.pushed())
            .ok_or(BytecodeValidationError::StackOverflow(final_pc))?;
        if new_depth > stacksize {
            return Err(BytecodeValidationError::StackOverflow(final_pc));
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
                push_state(adjusted, depth, &mut depths, &mut worklist)?;
            } else {
                let jump_depth = i64::from(depth) + i64::from(op.stack_effect_jump(oparg));
                if jump_depth < 0 {
                    return Err(BytecodeValidationError::StackUnderflow(final_pc));
                }
                if jump_depth > i64::from(stacksize) {
                    return Err(BytecodeValidationError::StackOverflow(final_pc));
                }
                push_state(target, jump_depth as u32, &mut depths, &mut worklist)?;
            }
        }

        if !op.is_no_fallthrough() && !matches!(op, Opcode::InterpreterExit) {
            if next_pc >= len {
                return Err(BytecodeValidationError::FallthroughPastEnd(final_pc));
            }
            push_state(next_pc, new_depth, &mut depths, &mut worklist)?;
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
}
