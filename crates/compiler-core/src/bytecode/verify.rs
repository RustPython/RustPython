//! Stack-depth and jump-target checks for unverified bytecode.

use super::{Constant, ExceptionTableEntry, Instruction, Opcode, UnverifiedCodeObject};
use alloc::{format, string::String, vec, vec::Vec};
use core::fmt;

/// Why bytecode was rejected by [`super::UnverifiedCodeObject::verify`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeVerifyError {
    /// An instruction would pop more values than the stack holds.
    StackUnderflow {
        op: Opcode,
        offset: usize,
        needed: u32,
        have: i64,
    },
    /// Stack depth would exceed `max_stackdepth`.
    StackOverflow { offset: usize, depth: i64, max: u32 },
    /// Two control-flow paths reach the same offset with different depths.
    InconsistentDepth {
        offset: usize,
        first: i64,
        second: i64,
    },
    /// A jump lands outside the instruction stream or not on an instruction start.
    InvalidJumpTarget { offset: usize, target: usize },
    /// An exception-table handler is not an instruction start.
    InvalidExceptionTarget { target: u32 },
    /// The exception table is truncated or has leftover bytes.
    InvalidExceptionTable,
    /// `COPY`/`SWAP` (and similar) oparg is not a legal stack index.
    InvalidOparg {
        op: Opcode,
        offset: usize,
        oparg: u32,
    },
    /// The instruction stream is empty.
    EmptyCode,
    /// `EXTENDED_ARG` at the end of the stream with no opcode.
    TrailingExtendedArg,
    /// Inline cache entries run past the end of the stream.
    CachePastEnd { offset: usize },
    /// A non-terminating instruction would fall through past the last unit.
    FallOffEnd { offset: usize },
    /// An oparg is too large to compute a stack effect.
    OpargTooLarge { offset: usize, oparg: u32 },
}

impl fmt::Display for CodeVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StackUnderflow {
                op,
                offset,
                needed,
                have,
            } => write!(
                f,
                "invalid bytecode: {} at offset {offset} needs {needed} stack items, has {have}",
                opcode_name(*op),
            ),
            Self::StackOverflow { offset, depth, max } => write!(
                f,
                "invalid bytecode: stack depth {depth} at offset {offset} exceeds max {max}",
            ),
            Self::InconsistentDepth {
                offset,
                first,
                second,
            } => write!(
                f,
                "invalid bytecode: inconsistent stack depth at offset {offset}: {first} vs {second}",
            ),
            Self::InvalidJumpTarget { offset, target } => write!(
                f,
                "invalid bytecode: jump at offset {offset} targets {target}",
            ),
            Self::InvalidExceptionTarget { target } => {
                write!(f, "invalid bytecode: exception handler target {target}")
            }
            Self::InvalidExceptionTable => f.write_str("invalid bytecode: invalid exception table"),
            Self::InvalidOparg { op, offset, oparg } => write!(
                f,
                "invalid bytecode: {} at offset {offset} has invalid argument {oparg}",
                opcode_name(*op),
            ),
            Self::EmptyCode => f.write_str("invalid bytecode: empty instruction stream"),
            Self::TrailingExtendedArg => {
                f.write_str("invalid bytecode: EXTENDED_ARG without an instruction")
            }
            Self::CachePastEnd { offset } => {
                write!(
                    f,
                    "invalid bytecode: cache entries past end at offset {offset}"
                )
            }
            Self::FallOffEnd { offset } => write!(
                f,
                "invalid bytecode: execution would fall off the end at offset {offset}",
            ),
            Self::OpargTooLarge { offset, oparg } => write!(
                f,
                "invalid bytecode: oparg {oparg} too large at offset {offset}",
            ),
        }
    }
}

fn opcode_name(op: Opcode) -> String {
    let dbg = format!("{op:?}");
    let mut out = String::new();
    for (i, c) in dbg.chars().enumerate() {
        if i > 0 && c.is_uppercase() {
            out.push('_');
        }
        out.extend(c.to_uppercase());
    }
    out
}

fn byte_offset(unit: usize) -> usize {
    unit.saturating_mul(2)
}

struct Instr {
    start: usize,
    op_index: usize,
    op: Instruction,
    oparg: u32,
    next: usize,
}

fn decode_stream(units: &[super::CodeUnit]) -> Result<Vec<Instr>, CodeVerifyError> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < units.len() {
        let start = i;
        let mut oparg: u32 = 0;
        while i < units.len() && matches!(units[i].op, Instruction::ExtendedArg) {
            oparg = shift_oparg(oparg, u8::from(units[i].arg), start)?;
            i += 1;
        }
        if i >= units.len() {
            return Err(CodeVerifyError::TrailingExtendedArg);
        }
        let op = units[i].op;
        oparg = shift_oparg(oparg, u8::from(units[i].arg), start)?;
        let op_index = i;
        let caches = op.cache_entries();
        let Some(after_op) = i.checked_add(1) else {
            return Err(CodeVerifyError::CachePastEnd {
                offset: byte_offset(op_index),
            });
        };
        let Some(next) = after_op.checked_add(caches) else {
            return Err(CodeVerifyError::CachePastEnd {
                offset: byte_offset(op_index),
            });
        };
        if next > units.len() {
            return Err(CodeVerifyError::CachePastEnd {
                offset: byte_offset(op_index),
            });
        }
        i = next;
        out.push(Instr {
            start,
            op_index,
            op,
            oparg,
            next,
        });
    }
    Ok(out)
}

fn shift_oparg(oparg: u32, byte: u8, start: usize) -> Result<u32, CodeVerifyError> {
    oparg
        .checked_shl(8)
        .and_then(|v| v.checked_add(u32::from(byte)))
        .ok_or_else(|| CodeVerifyError::OpargTooLarge {
            offset: byte_offset(start),
            oparg,
        })
}

fn is_backward_jump(op: Instruction) -> bool {
    matches!(
        op,
        Instruction::JumpBackward { .. }
            | Instruction::JumpBackwardNoInterrupt { .. }
            | Instruction::JumpBackwardJit
            | Instruction::JumpBackwardNoJit
            | Instruction::InstrumentedJumpBackward
    )
}

fn has_fallthrough(op: Instruction) -> bool {
    if op.is_no_fallthrough() {
        return false;
    }
    !matches!(
        op,
        Instruction::JumpBackwardJit
            | Instruction::JumpBackwardNoJit
            | Instruction::InstrumentedJumpForward
            | Instruction::InstrumentedJumpBackward
    )
}

fn jump_target(instr: &Instr) -> Result<Option<usize>, CodeVerifyError> {
    if !instr.op.has_jump() {
        return Ok(None);
    }
    if matches!(
        instr.op,
        Instruction::EndAsyncFor | Instruction::InstrumentedEndAsyncFor
    ) {
        return Ok(None);
    }
    let delta = instr.oparg as usize;
    let target = if is_backward_jump(instr.op) {
        instr.next.checked_sub(delta)
    } else {
        instr.next.checked_add(delta)
    };
    let Some(target) = target else {
        return Err(CodeVerifyError::InvalidJumpTarget {
            offset: byte_offset(instr.op_index),
            target: usize::MAX,
        });
    };
    Ok(Some(target))
}

fn stack_info(instr: &Instr) -> Result<(u32, u32), CodeVerifyError> {
    let op = instr.op.as_opcode();
    let offset = byte_offset(instr.op_index);
    let min_oparg = match op {
        Opcode::Copy => Some(1),
        Opcode::Swap => Some(2),
        _ => None,
    };
    if let Some(min) = min_oparg
        && instr.oparg < min
    {
        return Err(CodeVerifyError::InvalidOparg {
            op,
            offset,
            oparg: instr.oparg,
        });
    }
    if !i32::try_from(instr.oparg).is_ok_and(|v| v <= i32::MAX / 4) {
        return Err(CodeVerifyError::OpargTooLarge {
            offset,
            oparg: instr.oparg,
        });
    }
    let info = instr.op.stack_effect_info(instr.oparg);
    Ok((info.popped(), info.pushed()))
}

fn read_complete_exc_varint(
    data: &[u8],
    pos: &mut usize,
    with_start: bool,
) -> Result<u32, CodeVerifyError> {
    if *pos >= data.len() {
        return Err(CodeVerifyError::InvalidExceptionTable);
    }
    let first = data[*pos];
    if with_start && first & 0x80 == 0 {
        return Err(CodeVerifyError::InvalidExceptionTable);
    }
    *pos += 1;
    let mut val = (first & 0x3f) as u32;
    let mut cont = first & 0x40 != 0;
    while cont {
        if *pos >= data.len() {
            return Err(CodeVerifyError::InvalidExceptionTable);
        }
        let b = data[*pos];
        *pos += 1;
        val = (val << 6) | (b & 0x3f) as u32;
        cont = b & 0x40 != 0;
    }
    Ok(val)
}

fn decode_complete_exception_table(
    table: &[u8],
) -> Result<Vec<ExceptionTableEntry>, CodeVerifyError> {
    let mut entries = Vec::new();
    let mut pos = 0;
    while pos < table.len() {
        let start = read_complete_exc_varint(table, &mut pos, true)?;
        let size = read_complete_exc_varint(table, &mut pos, false)?;
        let target = read_complete_exc_varint(table, &mut pos, false)?;
        let depth_lasti = read_complete_exc_varint(table, &mut pos, false)?;
        let end = start
            .checked_add(size)
            .ok_or(CodeVerifyError::InvalidExceptionTable)?;
        entries.push(ExceptionTableEntry {
            start,
            end,
            target,
            depth: (depth_lasti >> 1) as u16,
            push_lasti: (depth_lasti & 1) != 0,
        });
    }
    Ok(entries)
}

fn handler_lookup(entries: &[ExceptionTableEntry], n: usize) -> Vec<Option<ExceptionTableEntry>> {
    let mut at = vec![None; n];
    for entry in entries {
        let start = (entry.start as usize).min(n);
        let end = (entry.end as usize).min(n);
        if start >= end {
            continue;
        }
        for slot in &mut at[start..end] {
            if slot.is_none() {
                *slot = Some(*entry);
            }
        }
    }
    at
}

pub(super) fn verify_code<C: Constant>(
    code: &UnverifiedCodeObject<C>,
) -> Result<(), CodeVerifyError> {
    let units = &*code.instructions;
    if units.is_empty() {
        return Err(CodeVerifyError::EmptyCode);
    }
    let decoded = decode_stream(units)?;
    let n = units.len();
    let mut is_start = vec![false; n];
    let mut at: Vec<Option<usize>> = vec![None; n];
    for (idx, instr) in decoded.iter().enumerate() {
        is_start[instr.start] = true;
        at[instr.start] = Some(idx);
    }

    for instr in &decoded {
        if let Some(target) = jump_target(instr)?
            && (target >= n || !is_start[target])
        {
            return Err(CodeVerifyError::InvalidJumpTarget {
                offset: byte_offset(instr.op_index),
                target: byte_offset(target),
            });
        }
    }

    let entries = decode_complete_exception_table(&code.exceptiontable)?;
    for entry in &entries {
        let target = entry.target as usize;
        if target >= n || !is_start[target] {
            return Err(CodeVerifyError::InvalidExceptionTarget {
                target: entry.target,
            });
        }
    }
    let handler_at = handler_lookup(&entries, n);

    let max_stack = i64::from(code.max_stackdepth);
    let mut depth_at: Vec<Option<i64>> = vec![None; n];
    let mut work = vec![(0usize, 0i64)];
    while let Some((offset, depth)) = work.pop() {
        if offset >= n {
            return Err(CodeVerifyError::FallOffEnd {
                offset: byte_offset(offset.saturating_sub(1)),
            });
        }
        match depth_at[offset] {
            Some(first) if first == depth => continue,
            Some(first) => {
                return Err(CodeVerifyError::InconsistentDepth {
                    offset: byte_offset(offset),
                    first,
                    second: depth,
                });
            }
            None => depth_at[offset] = Some(depth),
        }
        let Some(idx) = at[offset] else {
            return Err(CodeVerifyError::InvalidJumpTarget {
                offset: byte_offset(offset),
                target: byte_offset(offset),
            });
        };
        let instr = &decoded[idx];
        if depth > max_stack {
            return Err(CodeVerifyError::StackOverflow {
                offset: byte_offset(instr.op_index),
                depth,
                max: code.max_stackdepth,
            });
        }
        let (popped, pushed) = stack_info(instr)?;
        if depth < i64::from(popped) {
            return Err(CodeVerifyError::StackUnderflow {
                op: instr.op.as_opcode(),
                offset: byte_offset(instr.op_index),
                needed: popped,
                have: depth,
            });
        }
        let new_depth = depth - i64::from(popped) + i64::from(pushed);
        if new_depth < 0 {
            return Err(CodeVerifyError::StackUnderflow {
                op: instr.op.as_opcode(),
                offset: byte_offset(instr.op_index),
                needed: popped,
                have: depth,
            });
        }
        if new_depth > max_stack {
            return Err(CodeVerifyError::StackOverflow {
                offset: byte_offset(instr.op_index),
                depth: new_depth,
                max: code.max_stackdepth,
            });
        }

        if let Some(entry) = handler_at[instr.op_index] {
            let handler_depth = i64::from(entry.depth) + i64::from(entry.push_lasti) + 1;
            if handler_depth > max_stack {
                return Err(CodeVerifyError::StackOverflow {
                    offset: byte_offset(entry.target as usize),
                    depth: handler_depth,
                    max: code.max_stackdepth,
                });
            }
            work.push((entry.target as usize, handler_depth));
        }

        if let Some(target) = jump_target(instr)? {
            let jump_net = i64::from(instr.op.stack_effect_jump(instr.oparg));
            let jump_depth = depth + jump_net;
            if jump_depth < 0 {
                return Err(CodeVerifyError::StackUnderflow {
                    op: instr.op.as_opcode(),
                    offset: byte_offset(instr.op_index),
                    needed: popped,
                    have: depth,
                });
            }
            if jump_depth > max_stack {
                return Err(CodeVerifyError::StackOverflow {
                    offset: byte_offset(instr.op_index),
                    depth: jump_depth,
                    max: code.max_stackdepth,
                });
            }
            work.push((target, jump_depth));
        }

        if has_fallthrough(instr.op) {
            if instr.next >= n {
                return Err(CodeVerifyError::FallOffEnd {
                    offset: byte_offset(instr.op_index),
                });
            }
            work.push((instr.next, new_depth));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::{
        CodeFlags, CodeUnit, CodeUnits, ConstantData, Constants, ExceptionTableEntry, Names,
        OpArgByte, UnverifiedCodeObject, encode_exception_table,
    };
    use crate::{OneIndexed, SourceLocation};
    use alloc::boxed::Box;

    fn test_code(units: Vec<CodeUnit>, max_stackdepth: u32) -> UnverifiedCodeObject {
        test_code_with_exceptiontable(units, max_stackdepth, Box::new([]))
    }

    fn test_code_with_exceptiontable(
        units: Vec<CodeUnit>,
        max_stackdepth: u32,
        exceptiontable: Box<[u8]>,
    ) -> UnverifiedCodeObject {
        let n = units.len();
        let loc = SourceLocation {
            line: OneIndexed::MIN,
            character_offset: OneIndexed::from_zero_indexed(0),
        };
        UnverifiedCodeObject {
            instructions: CodeUnits::from(units),
            locations: vec![(loc, loc); n].into_boxed_slice(),
            flags: CodeFlags::empty(),
            posonlyarg_count: 0,
            arg_count: 0,
            kwonlyarg_count: 0,
            source_path: String::from("<test>"),
            first_line_number: Some(OneIndexed::MIN),
            max_stackdepth,
            obj_name: String::from("<test>"),
            qualname: String::from("<test>"),
            constants: Constants::from_iter([ConstantData::None]),
            names: Names::from_iter(core::iter::empty::<String>()),
            varnames: Box::new([]),
            cellvars: Box::new([]),
            freevars: Box::new([]),
            localspluskinds: Box::new([]),
            linetable: Box::new([]),
            exceptiontable,
        }
    }

    fn unit(op: Opcode, arg: u8) -> CodeUnit {
        CodeUnit::new(op.as_instruction(), OpArgByte::new(arg))
    }

    #[test]
    fn copy_100_on_empty_stack_is_rejected() {
        let code = test_code(vec![unit(Opcode::Nop, 0), unit(Opcode::Copy, 100)], 1);
        let err = code.verify().expect_err("COPY 100 must be rejected");
        match err {
            CodeVerifyError::StackUnderflow {
                op: Opcode::Copy,
                offset: 2,
                needed: 100,
                have: 0,
            } => {}
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn swap_0_is_rejected() {
        let code = test_code(vec![unit(Opcode::Nop, 0), unit(Opcode::Swap, 0)], 1);
        let err = code.verify().expect_err("SWAP 0 must be rejected");
        match err {
            CodeVerifyError::InvalidOparg {
                op: Opcode::Swap,
                offset: 2,
                oparg: 0,
            } => {}
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn call_with_too_few_stack_items_is_rejected() {
        let mut units = vec![unit(Opcode::Nop, 0), unit(Opcode::Call, 5)];
        units.extend(core::iter::repeat_n(unit(Opcode::Cache, 0), 3));
        let code = test_code(units, 8);
        let err = code
            .verify()
            .expect_err("CALL with empty stack must be rejected");
        match err {
            CodeVerifyError::StackUnderflow {
                op: Opcode::Call,
                offset: 2,
                needed: 7,
                have: 0,
            } => {}
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn nop_load_const_return_is_accepted() {
        let code = test_code(
            vec![
                unit(Opcode::Nop, 0),
                unit(Opcode::LoadConst, 0),
                unit(Opcode::ReturnValue, 0),
            ],
            1,
        );
        code.verify().expect("valid bytecode");
    }

    #[test]
    fn truncated_exception_table_is_rejected() {
        let mut table =
            encode_exception_table(&[ExceptionTableEntry::new(0, 2, 2, 0, false)]).into_vec();
        assert!(
            table.pop().is_some(),
            "encoded exception table must be non-empty"
        );
        let code = test_code_with_exceptiontable(
            vec![unit(Opcode::Nop, 0), unit(Opcode::ReturnValue, 0)],
            1,
            table.into_boxed_slice(),
        );
        let err = code
            .verify()
            .expect_err("truncated exception table must be rejected");
        assert_eq!(err, CodeVerifyError::InvalidExceptionTable);
    }
}
