use super::*;
use crate::{
    OneIndexed, SourceLocation,
    bytecode::{Arg, ConstantData, Instruction, encode_exception_table, find_exception_handler},
    varint::{write_varint_be, write_varint_with_start},
};
use BytecodeValidationError as Error;
use alloc::string::{String, ToString};

fn unit(op: Instruction, arg: u8) -> CodeUnit {
    CodeUnit {
        op,
        arg: arg.into(),
    }
}

/// An instruction with its inline caches.
fn instr(op: Opcode, arg: u8) -> Vec<CodeUnit> {
    let mut units = vec![unit(op.as_instruction(), arg)];
    units.resize(1 + op.cache_entries(), unit(Instruction::Cache, 0));
    units
}

fn assemble(instrs: &[(Opcode, u8)]) -> Vec<CodeUnit> {
    instrs
        .iter()
        .flat_map(|&(op, arg)| instr(op, arg))
        .collect()
}

/// A generator with 4 locals `a`, `b` (a cell), `c` and `d`, the cell `e` and
/// the free variable `f`. It takes no arguments.
fn code_object(
    instructions: &[CodeUnit],
    exceptiontable: &[u8],
    stacksize: u32,
) -> UnverifiedCodeObject {
    let names = |names: &[&str]| {
        names
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    };
    let location = SourceLocation {
        line: OneIndexed::MIN,
        character_offset: OneIndexed::MIN,
    };
    UnverifiedCodeObject {
        instructions: instructions.iter().copied().collect(),
        locations: vec![(location, location); instructions.len()].into(),
        flags: CodeFlags::GENERATOR,
        posonlyarg_count: 0,
        arg_count: 0,
        kwonlyarg_count: 0,
        source_path: String::new(),
        first_line_number: None,
        max_stackdepth: stacksize,
        obj_name: String::new(),
        qualname: String::new(),
        constants: [ConstantData::None, ConstantData::None]
            .into_iter()
            .collect(),
        names: names(&["x", "y"]).into_iter().collect(),
        varnames: names(&["a", "b", "c", "d"]).into(),
        cellvars: names(&["b", "e"]).into(),
        freevars: names(&["f"]).into(),
        localspluskinds: Box::new([
            CO_FAST_LOCAL,
            CO_FAST_LOCAL | CO_FAST_CELL,
            CO_FAST_LOCAL,
            CO_FAST_LOCAL,
            CO_FAST_CELL,
            CO_FAST_FREE,
        ]),
        linetable: Box::new([]),
        exceptiontable: exceptiontable.into(),
    }
}

fn verify_units(instructions: &[CodeUnit], exceptiontable: &[u8], stacksize: u32) -> Result<()> {
    verify(&code_object(instructions, exceptiontable, stacksize))
}

fn verify_instrs(instrs: &[(Opcode, u8)]) -> Result<()> {
    verify_units(&assemble(instrs), &[], 10)
}

#[test]
fn rejects_empty_and_accepts_simple_return() {
    assert_eq!(
        verify_units(&[], &[], 0),
        Err(BytecodeValidationError::EmptyBytecode)
    );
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
    assert_eq!(verify_units(&code, &[], 1), Ok(()));
    assert_eq!(
        verify_units(&code, &[], 0),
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
        verify_units(&copy_oob, &[], 4),
        Err(BytecodeValidationError::StackUnderflow(0))
    );

    let copy_zero = [
        unit(Instruction::Copy { i: Arg::marker() }, 0),
        unit(Instruction::ReturnValue, 0),
    ];
    assert_eq!(
        verify_units(&copy_zero, &[], 4),
        Err(BytecodeValidationError::OpargOutOfRange(0))
    );

    let swap_zero = [
        unit(Instruction::Swap { i: Arg::marker() }, 0),
        unit(Instruction::ReturnValue, 0),
    ];
    assert_eq!(
        verify_units(&swap_zero, &[], 4),
        Err(BytecodeValidationError::OpargOutOfRange(0))
    );

    let swap_oob = [
        unit(Instruction::Swap { i: Arg::marker() }, 2),
        unit(Instruction::ReturnValue, 0),
    ];
    assert_eq!(
        verify_units(&swap_oob, &[], 4),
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
        verify_units(&call_oob, &[], 4),
        Err(BytecodeValidationError::StackUnderflow(1))
    );
}

#[test]
fn rejects_opcode_the_eval_loop_does_not_execute() {
    let code = [
        unit(
            Instruction::LoadConst {
                consti: Arg::marker(),
            },
            0,
        ),
        unit(Instruction::InterpreterExit, 0),
    ];
    assert_eq!(
        verify_units(&code, &[], 1),
        Err(BytecodeValidationError::InvalidOpcode(1))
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
        verify_units(&join, &[], 2),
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
        verify_units(&into_cache, &[], 2),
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
    assert_eq!(verify_units(&code, &table, 4), Ok(()));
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
        verify_units(&code, &table, 4),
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
        verify_units(&code, &table, 4),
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
        verify_units(&code, &table, 4),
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
        verify_units(&binop_code, &binop_table, 4),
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
    assert_eq!(verify_units(&code, &table, 4), Ok(()));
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
    assert_eq!(verify_units(&code, &table, 4), Ok(()));
}

#[test]
fn rejects_opargs_outside_the_argument_type() {
    for (op, bad) in [
        (Opcode::BinaryOp, 99),
        (Opcode::BuildSlice, 0),
        (Opcode::BuildSlice, 1),
        (Opcode::CallIntrinsic1, 0),
        (Opcode::CallIntrinsic1, 99),
        (Opcode::CallIntrinsic2, 0),
        (Opcode::CallIntrinsic2, 99),
        (Opcode::CompareOp, 0xff),
        (Opcode::ContainsOp, 2),
        (Opcode::ConvertValue, 99),
        (Opcode::IsOp, 2),
        (Opcode::LoadCommonConstant, 99),
        (Opcode::LoadSpecial, 99),
        (Opcode::RaiseVarargs, 5),
        (Opcode::SetFunctionAttribute, 99),
    ] {
        let mut code = vec![unit(op.as_instruction(), bad)];
        code.resize(1 + op.cache_entries(), unit(Instruction::Cache, 0));
        code.push(unit(Instruction::ReturnValue, 0));
        assert_eq!(
            verify_units(&code, &[], 4),
            Err(BytecodeValidationError::OpargOutOfRange(0)),
            "{op:?} {bad}"
        );
    }
}

#[test]
fn rejects_malformed_exception_table() {
    let code = [
        unit(Opcode::LoadConst.as_instruction(), 0),
        unit(Instruction::ReturnValue, 0),
    ];
    let entry = |start, size, depth_lasti| {
        let mut table = Vec::new();
        write_varint_with_start(&mut table, start);
        for field in [size, 0, depth_lasti] {
            write_varint_be(&mut table, field);
        }
        table
    };

    // The entry after the overflowing one is still used at run time.
    let mut overflow = entry(1, u32::MAX, 0);
    overflow.extend(encode_exception_table(&[ExceptionTableEntry::new(
        0, 1, 99, 0, false,
    )]));
    let mut missing_field = entry(0, 1, 0);
    missing_field.pop();
    let mut cut_varint = entry(0, 1, 64);
    cut_varint.pop();
    let mut missing_start_marker = entry(0, 1, 0);
    missing_start_marker[0] &= 0x7f;
    let deep = entry(0, 1, (u32::from(u16::MAX) + 1) << 1);

    for table in [
        overflow,
        missing_field,
        cut_varint,
        missing_start_marker,
        deep,
    ] {
        assert_eq!(
            verify_units(&code, &table, 4),
            Err(BytecodeValidationError::InvalidExceptionTable),
            "{table:?}"
        );
    }
}

#[test]
fn first_covering_exception_entry_wins() {
    let entries = [
        ExceptionTableEntry::new(3, 5, 0, 0, false),
        ExceptionTableEntry::new(1, 7, 1, 0, false),
        ExceptionTableEntry::new(0, 4, 2, 0, false),
        ExceptionTableEntry::new(6, 40, 3, 0, false),
    ];
    let table = encode_exception_table(&entries);
    for (pc, entry) in handlers_by_unit(&entries, 10).into_iter().enumerate() {
        assert_eq!(entry.copied(), find_exception_handler(&table, pc as u32));
    }
}

#[test]
fn checks_handler_covering_only_a_cache_unit() {
    let code = [
        unit(Opcode::LoadConst.as_instruction(), 0),
        unit(Instruction::ToBool, 0),
        unit(Instruction::Cache, 0),
        unit(Instruction::Cache, 0),
        unit(Instruction::Cache, 0),
        unit(Instruction::ReturnValue, 0),
        unit(Opcode::Copy.as_instruction(), 2),
        unit(Instruction::ReturnValue, 0),
    ];
    // The operand is popped when the exception is raised, so the handler
    // finds only the exception on the stack.
    let table = encode_exception_table(&[ExceptionTableEntry::new(4, 5, 6, 1, false)]);
    assert_eq!(
        verify_units(&code, &table, 4),
        Err(BytecodeValidationError::StackUnderflow(6))
    );
}

#[test]
fn checks_handler_covering_only_an_extended_arg_prefix() {
    let code = [
        unit(Instruction::ExtendedArg, 0),
        unit(Opcode::LoadConst.as_instruction(), 0),
        unit(Instruction::ExtendedArg, 0),
        unit(Instruction::ReturnValue, 0),
        unit(Opcode::Copy.as_instruction(), 2),
        unit(Instruction::ReturnValue, 0),
    ];
    let validate = |covered| {
        let table =
            encode_exception_table(&[ExceptionTableEntry::new(covered, covered + 1, 4, 1, false)]);
        verify_units(&code, &table, 4)
    };
    // Nothing is on the stack at the first prefix.
    assert_eq!(validate(0), Err(BytecodeValidationError::StackUnderflow(4)));
    // `RETURN_VALUE` has not popped its operand at its prefix.
    assert_eq!(validate(2), Ok(()));
    assert_eq!(validate(3), Err(BytecodeValidationError::StackUnderflow(4)));
}

#[test]
fn messages_use_byte_offsets() {
    assert_eq!(
        BytecodeValidationError::StackUnderflow(3).to_string(),
        "stack underflow at offset 6"
    );
}

/// `LOAD_CONST` of a constant that exists.
const CONST: (Opcode, u8) = (Opcode::LoadConst, 0);
const RETURN: (Opcode, u8) = (Opcode::ReturnValue, 0);

#[track_caller]
fn assert_instrs(expected: Result<()>, instrs: &[(Opcode, u8)]) {
    assert_eq!(verify_instrs(instrs), expected, "{instrs:?}");
}

#[test]
fn checks_constant_name_and_local_indices() {
    for (setup, op, last, error) in [
        (0, Opcode::LoadConst, 1, Error::InvalidConstIndex(0)),
        (0, Opcode::LoadName, 1, Error::InvalidNameIndex(0)),
        (0, Opcode::LoadGlobal, 3, Error::InvalidNameIndex(0)),
        (1, Opcode::LoadAttr, 3, Error::InvalidNameIndex(1)),
        (3, Opcode::LoadSuperAttr, 7, Error::InvalidNameIndex(3)),
        (2, Opcode::ImportName, 7, Error::InvalidNameIndex(2)),
        (1, Opcode::ImportFrom, 1, Error::InvalidNameIndex(1)),
        (1, Opcode::StoreName, 1, Error::InvalidNameIndex(1)),
        (2, Opcode::StoreAttr, 1, Error::InvalidNameIndex(2)),
        (0, Opcode::DeleteGlobal, 1, Error::InvalidNameIndex(0)),
        (0, Opcode::LoadFast, 5, Error::InvalidLocalIndex(0)),
        (0, Opcode::LoadFastCheck, 5, Error::InvalidLocalIndex(0)),
        (0, Opcode::LoadFastBorrow, 5, Error::InvalidLocalIndex(0)),
        (0, Opcode::LoadFastAndClear, 5, Error::InvalidLocalIndex(0)),
        (1, Opcode::StoreFast, 5, Error::InvalidLocalIndex(1)),
        (0, Opcode::DeleteFast, 5, Error::InvalidLocalIndex(0)),
        (0, Opcode::MakeCell, 5, Error::InvalidLocalIndex(0)),
        (0, Opcode::LoadDeref, 5, Error::InvalidLocalIndex(0)),
        (1, Opcode::StoreDeref, 5, Error::InvalidLocalIndex(1)),
        (0, Opcode::DeleteDeref, 5, Error::InvalidLocalIndex(0)),
        (
            1,
            Opcode::LoadFromDictOrDeref,
            5,
            Error::InvalidLocalIndex(1),
        ),
    ] {
        let code = |arg| {
            let mut code = vec![CONST; setup];
            code.extend([(op, arg), CONST, RETURN]);
            code
        };
        assert_instrs(Ok(()), &code(last));
        assert_instrs(Err(error), &code(last + 1));
    }
}

#[test]
fn checks_both_locals_of_combined_instructions() {
    for (setup, op) in [
        (0, Opcode::LoadFastLoadFast),
        (0, Opcode::LoadFastBorrowLoadFastBorrow),
        (1, Opcode::StoreFastLoadFast),
        (2, Opcode::StoreFastStoreFast),
    ] {
        let code = |first: u8, second: u8| {
            let mut code = vec![CONST; setup];
            code.extend([(op, first << 4 | second), CONST, RETURN]);
            code
        };
        assert_instrs(Ok(()), &code(5, 5));
        assert_instrs(Err(Error::InvalidLocalIndex(setup)), &code(6, 0));
        assert_instrs(Err(Error::InvalidLocalIndex(setup)), &code(0, 6));
    }
}

#[test]
fn index_checks_cover_every_opcode_with_an_index() {
    for value in 0..=u8::MAX {
        let Ok(op) = Opcode::try_from_numeric(value) else {
            continue;
        };
        if op.deopt().is_some() || op.is_instrumented() {
            continue;
        }
        if op.has_local() || op.has_free() {
            assert!(local_operands(op, 0).is_some(), "{op:?}");
        }
        assert_eq!(name_operand(op, 0).is_some(), op.has_name(), "{op:?}");
    }
}

#[test]
fn checks_instructions_that_are_not_reachable() {
    assert_instrs(Ok(()), &[CONST, RETURN, (Opcode::Nop, 0)]);
    assert_instrs(
        Err(Error::InvalidConstIndex(2)),
        &[CONST, RETURN, (Opcode::LoadConst, 9)],
    );
    assert_instrs(
        Err(Error::InvalidOpcode(2)),
        &[CONST, RETURN, (Opcode::Reserved, 0)],
    );
}

#[test]
fn checks_small_int_range() {
    let code = |high, low| {
        [
            (Opcode::ExtendedArg, high),
            (Opcode::LoadSmallInt, low),
            RETURN,
        ]
    };
    assert_instrs(Ok(()), &code(1, 0));
    assert_instrs(Err(Error::OpargOutOfRange(1)), &code(1, 1));
}

#[test]
fn rejects_instructions_in_inline_caches() {
    let mut code = assemble(&[CONST, (Opcode::ToBool, 0), RETURN]);
    assert_eq!(verify_units(&code, &[], 1), Ok(()));
    code[3].arg = 7.into();
    assert_eq!(verify_units(&code, &[], 1), Ok(()));
    code[3].op = Instruction::ReturnValue;
    assert_eq!(verify_units(&code, &[], 1), Err(Error::InvalidCache(3)));
}

#[test]
fn rejects_targets_behind_an_extended_arg_prefix() {
    let code = |distance| {
        [
            (Opcode::JumpForward, distance),
            (Opcode::ExtendedArg, 0),
            CONST,
            RETURN,
        ]
    };
    assert_instrs(Ok(()), &code(0));
    assert_instrs(Err(Error::InvalidJumpTarget(0)), &code(1));

    let units = assemble(&[CONST, RETURN, (Opcode::ExtendedArg, 0), RETURN]);
    let handled_at = |target| {
        let table = encode_exception_table(&[ExceptionTableEntry::new(0, 1, target, 0, false)]);
        verify_units(&units, &table, 1)
    };
    assert_eq!(handled_at(2), Ok(()));
    assert_eq!(handled_at(3), Err(Error::InvalidExceptionHandler(0)));
}

#[test]
fn checks_the_send_named_by_end_async_for() {
    let code = |distance| [CONST, CONST, (Opcode::EndAsyncFor, distance), CONST, RETURN];
    assert_instrs(Ok(()), &code(3));
    assert_instrs(Err(Error::InvalidJumpTarget(2)), &code(4));
}

#[test]
fn checks_yield_flags() {
    let units = assemble(&[CONST, (Opcode::YieldValue, 0), RETURN]);
    let mut code = code_object(&units, &[], 1);
    for flags in [
        CodeFlags::GENERATOR,
        CodeFlags::COROUTINE,
        CodeFlags::ASYNC_GENERATOR,
    ] {
        code.flags = flags;
        assert_eq!(verify(&code), Ok(()));
    }
    for flags in [CodeFlags::OPTIMIZED, CodeFlags::ITERABLE_COROUTINE] {
        code.flags = flags;
        assert_eq!(verify(&code), Err(Error::YieldOutsideGenerator(1)));
    }
}

#[test]
fn checks_free_variable_count() {
    assert_instrs(Ok(()), &[(Opcode::CopyFreeVars, 1), CONST, RETURN]);
    assert_instrs(
        Err(Error::InvalidFreeVarCount(0)),
        &[(Opcode::CopyFreeVars, 2), CONST, RETURN],
    );
}

#[test]
fn checks_argument_counts() {
    let units = assemble(&[CONST, RETURN]);
    let check = |posonly, positional, kwonly, flags| {
        let mut code = code_object(&units, &[], 1);
        code.posonlyarg_count = posonly;
        code.arg_count = positional;
        code.kwonlyarg_count = kwonly;
        code.flags = flags;
        verify(&code)
    };
    let both = CodeFlags::VARARGS | CodeFlags::VARKEYWORDS;
    assert_eq!(check(1, 1, 1, both), Ok(()));
    assert_eq!(check(0, 4, 0, CodeFlags::empty()), Ok(()));
    for (posonly, positional, kwonly, flags) in [
        (2, 1, 0, CodeFlags::empty()),
        (0, 5, 0, CodeFlags::empty()),
        (0, 4, 0, CodeFlags::VARARGS),
        (0, 2, 1, both),
        (0, u32::MAX, u32::MAX, both),
    ] {
        assert_eq!(
            check(posonly, positional, kwonly, flags),
            Err(Error::InvalidArgumentCount)
        );
    }
}

#[test]
fn checks_local_kinds() {
    let units = assemble(&[CONST, RETURN]);
    let check = |kinds: &[u8]| {
        let mut code = code_object(&units, &[], 1);
        code.localspluskinds = kinds.into();
        verify(&code)
    };
    let (local, cell, free) = (CO_FAST_LOCAL, CO_FAST_CELL, CO_FAST_FREE);
    assert_eq!(
        check(&[local, local | cell, local, local, cell, free]),
        Ok(())
    );
    for kinds in [
        &[][..],
        &[local, local, local, local],
        &[local, local, local, free, cell, free],
        &[local, local, local, local, free, cell],
        &[local, local, local, local, local, free],
        &[local, local, local, local, cell, cell, cell, free],
        &[local, local, local, local, cell, cell | free],
    ] {
        assert_eq!(check(kinds), Err(Error::InvalidLocalKinds), "{kinds:?}");
    }
}

#[test]
fn needs_a_name_for_each_slot() {
    const LOCAL_CELL: u8 = CO_FAST_LOCAL | CO_FAST_CELL;

    let check = |varnames: &[&str], cellvars: &[&str], freevars: &[&str], kinds: &[u8]| {
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let mut code = code_object(
            &assemble(&[(Opcode::LoadConst, 0), (Opcode::ReturnValue, 0)]),
            &[],
            1,
        );
        code.varnames = names(varnames);
        code.cellvars = names(cellvars);
        code.freevars = names(freevars);
        code.localspluskinds = kinds.into();
        verify(&code)
    };

    for (varnames, cellvars, freevars, kinds) in [
        (&["a"][..], &["a"][..], &[][..], &[LOCAL_CELL][..]),
        (
            &["a"],
            &["b"],
            &["c"],
            &[CO_FAST_LOCAL, CO_FAST_CELL, CO_FAST_FREE],
        ),
        // Names may repeat where the slots stay apart.
        (&["a", "a"], &[], &[], &[CO_FAST_LOCAL; 2]),
        (&[], &["a", "a"], &[], &[CO_FAST_CELL; 2]),
        (&["a"], &[], &["a"], &[CO_FAST_LOCAL, CO_FAST_FREE]),
        (&[], &["a"], &["a"], &[CO_FAST_CELL, CO_FAST_FREE]),
    ] {
        assert_eq!(check(varnames, cellvars, freevars, kinds), Ok(()));
    }
    for (varnames, cellvars, kinds) in [
        // The cell shares the slot of the local.
        (&["a"][..], &["a"][..], &[CO_FAST_LOCAL, CO_FAST_CELL][..]),
        (&["a"], &["a", "a"], &[LOCAL_CELL, CO_FAST_CELL]),
        // The cell has no slot.
        (&["a"], &["b"], &[CO_FAST_LOCAL]),
    ] {
        assert_eq!(
            check(varnames, cellvars, &[], kinds),
            Err(BytecodeValidationError::InvalidLocalKinds)
        );
    }
}

#[test]
fn checks_frame_size() {
    let units = assemble(&[CONST, RETURN]);
    assert_eq!(verify_units(&units, &[], 1 << 20), Ok(()));
    assert_eq!(
        verify_units(&units, &[], 1 << 24),
        Err(Error::FrameTooLarge)
    );
    assert_eq!(
        verify_units(&units, &[], u32::MAX),
        Err(Error::InvalidStackSize)
    );
}

#[test]
fn needs_a_location_for_each_unit() {
    let mut code = code_object(&assemble(&[CONST, RETURN]), &[], 1);
    assert_eq!(verify(&code), Ok(()));
    let mut locations = code.locations.into_vec();
    locations.push(locations[0]);
    code.locations = locations.into();
    assert_eq!(verify(&code), Err(Error::InvalidLocations));
    code.locations = Box::new([]);
    assert_eq!(verify(&code), Err(Error::InvalidLocations));
}

#[test]
fn rejects_null_operands() {
    let null = (Opcode::PushNull, 0);
    assert_instrs(Err(Error::NullOperand(1)), &[null, RETURN]);
    assert_instrs(Ok(()), &[null, (Opcode::PopTop, 0), CONST, RETURN]);
    assert_instrs(Ok(()), &[null, (Opcode::StoreFast, 0), CONST, RETURN]);
    assert_instrs(
        Err(Error::NullOperand(2)),
        &[CONST, null, (Opcode::BuildTuple, 2), RETURN],
    );
    assert_instrs(
        Err(Error::NullOperand(3)),
        &[null, CONST, (Opcode::Copy, 2), RETURN],
    );
}

#[test]
fn tracks_nulls_through_copy_and_swap() {
    let null = (Opcode::PushNull, 0);
    let swapped = |last| [null, CONST, (Opcode::Swap, 2), last, RETURN];
    assert_instrs(Ok(()), &swapped((Opcode::PopTop, 0)));
    assert_instrs(Err(Error::NullOperand(3)), &swapped((Opcode::UnaryNot, 0)));
}

#[test]
fn calls_accept_null_only_as_receiver() {
    let null = (Opcode::PushNull, 0);
    let call = (Opcode::Call, 1);
    let call_kw = (Opcode::CallKw, 1);
    let call_ex = (Opcode::CallFunctionEx, 0);
    for code in [
        &[CONST, null, CONST, call, RETURN][..],
        &[CONST, CONST, CONST, call, RETURN],
        &[CONST, null, CONST, CONST, call_kw, RETURN],
        &[CONST, null, CONST, null, call_ex, RETURN],
        &[CONST, CONST, CONST, CONST, call_ex, RETURN],
    ] {
        assert_instrs(Ok(()), code);
    }
    for (at, code) in [
        (3, &[null, CONST, CONST, call, RETURN][..]),
        (3, &[CONST, CONST, null, call, RETURN]),
        (4, &[CONST, null, CONST, null, call_kw, RETURN]),
        (4, &[CONST, null, null, CONST, call_ex, RETURN]),
        (4, &[null, CONST, CONST, CONST, call_ex, RETURN]),
    ] {
        assert_instrs(Err(Error::NullOperand(at)), code);
    }
}

#[test]
fn tracks_nulls_pushed_by_loads() {
    let used = (Opcode::UnaryNot, 0);
    let ignored = (Opcode::PopTop, 0);
    for (setup, op, plain, with_null) in [
        (0, Opcode::LoadGlobal, 0, 1),
        (1, Opcode::LoadAttr, 0, 1),
        (3, Opcode::LoadSuperAttr, 0, 1),
    ] {
        let code = |arg, last| {
            let mut code = vec![CONST; setup];
            code.extend([(op, arg), last, CONST, RETURN]);
            code
        };
        let end = setup + 1 + op.cache_entries();
        assert_instrs(Ok(()), &code(plain, used));
        assert_instrs(Ok(()), &code(with_null, ignored));
        assert_instrs(Err(Error::NullOperand(end)), &code(with_null, used));
    }
    let special = |last| [CONST, (Opcode::LoadSpecial, 0), last, CONST, RETURN];
    assert_instrs(Ok(()), &special(ignored));
    assert_instrs(Err(Error::NullOperand(2)), &special(used));
}

#[test]
fn tracks_nulls_in_locals() {
    // The first operand is stored, the second one is loaded unchecked.
    let store_load = |stored: u8, loaded: u8| (Opcode::StoreFastLoadFast, stored << 4 | loaded);
    let store = |local| (Opcode::StoreFast, local);
    assert_instrs(Ok(()), &[CONST, store(1), CONST, store_load(0, 1), RETURN]);
    assert_instrs(Ok(()), &[CONST, store_load(0, 0), RETURN]);
    assert_instrs(
        Err(Error::NullOperand(2)),
        &[CONST, store_load(0, 1), RETURN],
    );
    assert_instrs(
        Err(Error::NullOperand(5)),
        &[
            CONST,
            store(1),
            (Opcode::DeleteFast, 1),
            CONST,
            store_load(0, 1),
            RETURN,
        ],
    );
    // What `LOAD_FAST_AND_CLEAR` pushes may only be stored back.
    let saved = (Opcode::LoadFastAndClear, 1);
    assert_instrs(Ok(()), &[saved, store(1), CONST, RETURN]);
    assert_instrs(Err(Error::NullOperand(1)), &[saved, RETURN]);
    assert_instrs(
        Err(Error::NullOperand(6)),
        &[
            CONST,
            store(1),
            saved,
            store(1),
            CONST,
            store_load(0, 1),
            RETURN,
        ],
    );
}

#[test]
fn arguments_are_bound() {
    let units = assemble(&[CONST, (Opcode::StoreFastLoadFast, 0x01), RETURN]);
    let mut code = code_object(&units, &[], 1);
    code.arg_count = 1;
    assert_eq!(verify(&code), Err(Error::NullOperand(2)));
    code.arg_count = 2;
    assert_eq!(verify(&code), Ok(()));
}

#[test]
fn joins_nullness_at_jump_targets() {
    let code = |pushed| {
        let mut code = assemble(&[CONST, (Opcode::PopJumpIfFalse, 2), CONST]);
        code.extend(assemble(&[(Opcode::JumpForward, 1), (pushed, 0), RETURN]));
        verify_units(&code, &[], 4)
    };
    assert_eq!(code(Opcode::LoadConst), Ok(()));
    assert_eq!(code(Opcode::PushNull), Err(Error::NullOperand(6)));
}

#[test]
fn iterators_must_not_be_null() {
    let null = (Opcode::PushNull, 0);
    let pop_iter = (Opcode::PopIter, 0);
    let get_iter = (Opcode::GetIter, 0);
    // The jump skips the `END_FOR`.
    let end = [(Opcode::EndFor, 0), pop_iter, CONST, RETURN];
    let code = |setup: [(Opcode, u8); 2]| {
        let mut code = setup.to_vec();
        code.extend([
            (Opcode::ForIter, 3),
            (Opcode::PopTop, 0),
            (Opcode::JumpBackward, 5),
        ]);
        code.extend(end);
        code
    };
    assert_instrs(Ok(()), &code([CONST, get_iter]));
    assert_instrs(Err(Error::NullOperand(2)), &code([null, null]));
    assert_instrs(
        Err(Error::NullOperand(2)),
        &[null, CONST, pop_iter, CONST, RETURN],
    );
}

#[test]
fn collections_are_updated_only_when_proved() {
    let list = (Opcode::BuildList, 0);
    let set = (Opcode::BuildSet, 0);
    let dict = (Opcode::BuildMap, 0);
    for (good, others, op, operands) in [
        (list, [set, dict, CONST], Opcode::ListAppend, 1),
        (list, [set, dict, CONST], Opcode::ListExtend, 1),
        (set, [list, dict, CONST], Opcode::SetUpdate, 1),
        (dict, [list, set, CONST], Opcode::MapAdd, 2),
    ] {
        let code = |collection| {
            let mut code = vec![collection];
            code.extend(vec![CONST; operands]);
            code.extend([(op, 1), RETURN]);
            code
        };
        assert_instrs(Ok(()), &code(good));
        for other in others {
            assert_instrs(Err(Error::WrongOperandKind(1 + operands)), &code(other));
        }
    }
    let merge = |callable, collection| {
        [
            callable,
            (Opcode::PushNull, 0),
            CONST,
            collection,
            CONST,
            (Opcode::DictMerge, 1),
            RETURN,
        ]
    };
    assert_instrs(Ok(()), &merge(CONST, dict));
    assert_instrs(Err(Error::WrongOperandKind(5)), &merge(CONST, list));
    assert_instrs(
        Err(Error::NullOperand(5)),
        &merge((Opcode::PushNull, 0), dict),
    );
}

#[test]
fn unpack_ex_pushes_a_list_between_values() {
    // One value before the list and one after it.
    let code = |depth| {
        [
            CONST,
            (Opcode::ExtendedArg, 1),
            (Opcode::UnpackEx, 1),
            CONST,
            (Opcode::ListAppend, depth),
            RETURN,
        ]
    };
    assert_instrs(Err(Error::WrongOperandKind(4)), &code(1));
    assert_instrs(Ok(()), &code(2));
    assert_instrs(Err(Error::WrongOperandKind(4)), &code(3));
}

#[test]
fn function_attributes_need_a_new_function() {
    let make = (Opcode::MakeFunction, 0);
    let set = (Opcode::SetFunctionAttribute, 1);
    assert_instrs(Ok(()), &[CONST, CONST, make, set, RETURN]);
    assert_instrs(Ok(()), &[CONST, CONST, CONST, make, set, set, RETURN]);
    assert_instrs(
        Err(Error::WrongOperandKind(2)),
        &[CONST, CONST, set, RETURN],
    );
    // A copy shares the function.
    assert_instrs(
        Err(Error::WrongOperandKind(4)),
        &[CONST, make, (Opcode::Copy, 1), CONST, set, RETURN],
    );
    let shared = [
        CONST,
        CONST,
        make,
        (Opcode::Copy, 1),
        (Opcode::StoreFast, 0),
        set,
        RETURN,
    ];
    assert_instrs(Err(Error::WrongOperandKind(5)), &shared);
}

#[test]
fn borrowed_entries_keep_their_local() {
    let borrow = (Opcode::LoadFastBorrow, 0);
    let release = [
        vec![CONST, (Opcode::StoreFast, 0)],
        vec![(Opcode::DeleteFast, 0)],
        vec![(Opcode::LoadFastAndClear, 0), (Opcode::PopTop, 0)],
        vec![(Opcode::MakeCell, 0)],
        vec![
            CONST,
            (Opcode::StoreFastLoadFast, 0x00),
            (Opcode::PopTop, 0),
        ],
        vec![CONST, CONST, (Opcode::StoreFastStoreFast, 0x10)],
        vec![CONST, CONST, (Opcode::StoreFastStoreFast, 0x01)],
    ];
    for release in release {
        let at = release
            .iter()
            .position(|&(op, _)| !matches!(op, Opcode::LoadConst))
            .unwrap();
        let code = |load| {
            let mut code = vec![load];
            code.extend(&release);
            code.push(RETURN);
            code
        };
        assert_instrs(Err(Error::BorrowedLocalReleased(1 + at)), &code(borrow));
        assert_instrs(Ok(()), &code((Opcode::LoadFastBorrow, 2)));
        assert_instrs(Ok(()), &code((Opcode::LoadFast, 0)));
    }
}

#[test]
fn free_variables_are_released_when_copied() {
    let code = |local| {
        [
            (Opcode::LoadFastBorrow, local),
            (Opcode::CopyFreeVars, 1),
            RETURN,
        ]
    };
    assert_instrs(Ok(()), &code(4));
    assert_instrs(Err(Error::BorrowedLocalReleased(1)), &code(5));
}

#[test]
fn borrows_end_or_go_on_as_in_the_interpreter() {
    let borrow = (Opcode::LoadFastBorrow, 0);
    let release = (Opcode::DeleteFast, 0);
    let pop = (Opcode::PopTop, 0);
    // The entry is gone, copied, or replaced by a new object.
    for code in [
        &[borrow, pop, release, CONST, RETURN][..],
        &[
            borrow,
            (Opcode::Copy, 1),
            (Opcode::Swap, 2),
            pop,
            release,
            RETURN,
        ],
        &[borrow, (Opcode::UnaryNot, 0), release, RETURN],
        // Everything on the stack is owned while suspended.
        &[borrow, CONST, (Opcode::YieldValue, 0), release, pop, RETURN],
    ] {
        assert_instrs(Ok(()), code);
    }
    // The entry stays, or moves to another place.
    for (at, code) in [
        (2, &[borrow, (Opcode::FormatSimple, 0), release, RETURN][..]),
        (5, &[borrow, (Opcode::ToBool, 0), release, RETURN]),
        (11, &[borrow, (Opcode::LoadAttr, 1), release, pop, RETURN]),
        (3, &[borrow, CONST, (Opcode::Swap, 2), release, pop, RETURN]),
        (2, &[borrow, (Opcode::GetLen, 0), release, pop, RETURN]),
    ] {
        assert_instrs(Err(Error::BorrowedLocalReleased(at)), code);
    }
    assert_instrs(
        Err(Error::BorrowedLocalReleased(1)),
        &[borrow, (Opcode::ReturnGenerator, 0), RETURN],
    );
}

#[test]
fn unwinding_keeps_borrows() {
    let units = assemble(&[
        (Opcode::LoadFastBorrow, 0),
        (Opcode::RaiseVarargs, 0),
        (Opcode::PopTop, 0),
        (Opcode::DeleteFast, 0),
        RETURN,
    ]);
    let handled = |depth| {
        let table = encode_exception_table(&[ExceptionTableEntry::new(1, 2, 2, depth, true)]);
        verify_units(&units, &table, 4)
    };
    assert_eq!(handled(0), Ok(()));
    assert_eq!(handled(1), Err(Error::BorrowedLocalReleased(3)));
}

#[test]
fn handlers_see_nulls_left_on_the_stack() {
    let units = assemble(&[
        (Opcode::PushNull, 0),
        CONST,
        (Opcode::RaiseVarargs, 0),
        (Opcode::PopTop, 0),
        RETURN,
    ]);
    let handled = |depth| {
        let table = encode_exception_table(&[ExceptionTableEntry::new(2, 3, 3, depth, false)]);
        verify_units(&units, &table, 4)
    };
    assert_eq!(handled(1), Err(Error::NullOperand(4)));
    assert_eq!(handled(2), Ok(()));
}

#[test]
fn unknown_positions_join_the_whole_stack() {
    // The handler records a depth of 3, but the stack has 2 entries, one of
    // which is NULL. Which one the handler finds below the exception is not
    // known.
    let table = encode_exception_table(&[ExceptionTableEntry::new(2, 3, 3, 3, false)]);
    let handled = |last| {
        let units = assemble(&[
            (Opcode::PushNull, 0),
            CONST,
            (Opcode::RaiseVarargs, 0),
            (Opcode::PopTop, 0),
            last,
            CONST,
            RETURN,
        ]);
        verify_units(&units, &table, 4)
    };
    assert_eq!(handled((Opcode::PopTop, 0)), Ok(()));
    assert_eq!(handled((Opcode::UnaryNot, 0)), Err(Error::NullOperand(4)));
}

#[test]
fn delegation_leaves_the_loop_from_the_yield() {
    // The `YIELD_VALUE` is reached with NULL below the received value, but
    // never through the `SEND`. The delegate may still return to its exit.
    let code = |receiver| {
        let mut code = assemble(&[
            (receiver, 0),
            CONST,
            CONST,
            (Opcode::JumpForward, 2),
            (Opcode::Send, 4),
            (Opcode::YieldValue, 1),
            (Opcode::Resume, 2),
        ]);
        code.extend(assemble(&[RETURN, (Opcode::EndSend, 0), RETURN]));
        verify_units(&code, &[], 4)
    };
    assert_eq!(code(Opcode::LoadConst), Ok(()));
    assert_eq!(code(Opcode::PushNull), Err(Error::NullOperand(10)));
}

#[test]
fn work_is_bounded() {
    // Each swap keeps a borrow deep in the stack, and each store looks for it.
    let depth = 6000;
    let mut instrs = vec![(Opcode::LoadFastBorrow, 0)];
    instrs.extend(vec![CONST; depth]);
    for _ in 0..depth {
        instrs.extend([CONST, (Opcode::StoreFast, 1)]);
    }
    instrs.push(RETURN);
    assert_eq!(
        verify_units(&assemble(&instrs), &[], depth as u32 + 2),
        Err(Error::TooComplex)
    );
    instrs[0] = CONST;
    assert_eq!(
        verify_units(&assemble(&instrs), &[], depth as u32 + 2),
        Ok(())
    );
}

#[test]
fn expected_stack_describes_a_target() {
    let units = assemble(&[
        (Opcode::PushNull, 0),
        (Opcode::BuildList, 0),
        CONST,
        (Opcode::ListAppend, 1),
        RETURN,
        RETURN,
    ]);
    let code = code_object(&units, &[], 4).verify().unwrap();
    let stack = code.expected_stack(&units, 3).unwrap();
    assert_eq!(stack.min_depth, 3);
    let slots = stack.slots.iter().map(|slot| (slot.non_null, slot.list));
    assert!(slots.eq([(false, false), (true, true), (true, false)]));
    // Not reachable, and past the end.
    assert!(code.expected_stack(&units, 5).is_none());
    assert!(code.expected_stack(&units, 6).is_none());
}
