#![cfg(test)]
#![cfg(all(feature = "compiler", feature = "gc"))]

//! Untrusted bytecode supplied via `CodeType(...)`, `code.replace(...)`, or
//! `marshal.loads(...)` must be validated for stack bounds when constructed so
//! the eval loop can keep its hot-path `debug_assert!`s (issue #10014).

use rustpython_vm::{Interpreter, bytecode::Opcode};

fn run_snippet(vm: &Interpreter, source: &str) {
    vm.enter(|vm| {
        let scope = vm.new_scope_with_builtins();
        let code = vm
            .compile(
                source,
                rustpython_vm::compiler::Mode::Exec,
                "<stack-bounds>",
            )
            .map_err(|error| error.into_pyexception(vm, Some(source)))
            .expect("the snippet itself must compile");
        if let Err(err) = vm.run_code_obj(code, scope) {
            let mut msg = String::new();
            let _ = vm.write_exception(&mut msg, &err);
            panic!("snippet failed:\n{msg}");
        }
    });
}

fn patch_replace_fixture(opcode: Opcode, oparg: u8) -> String {
    format!(
        r#"
def f():
    return None

raw = bytearray(f.__code__.co_code)
# RESUME; <load none>; RETURN_VALUE -> RESUME; <opcode>; RETURN_VALUE.
raw[-4] = {opcode}
raw[-3] = {oparg}
try:
    f.__code__.replace(co_code=bytes(raw))
except ValueError:
    pass
else:
    raise AssertionError("expected ValueError for invalid bytecode")
"#,
        opcode = opcode.as_u8(),
        oparg = oparg,
    )
}

#[test]
fn invalid_stack_operands_are_rejected_on_replace() {
    let interpreter = Interpreter::without_stdlib(Default::default());
    for (op, arg) in [
        (Opcode::Copy, 100),
        (Opcode::Copy, 0),
        (Opcode::Swap, 200),
        (Opcode::Swap, 0),
        (Opcode::Call, 200),
    ] {
        run_snippet(&interpreter, &patch_replace_fixture(op, arg));
    }
}

#[test]
fn code_new_replace_and_marshal_validate_stack_bounds() {
    let interpreter = Interpreter::without_stdlib(Default::default());
    let copy_op = Opcode::Copy.as_u8();
    let source = format!(
        r#"
import marshal

def f():
    return None

co = f.__code__
raw = bytearray(co.co_code)
raw[-4] = {copy_op}
raw[-3] = 100
bad = bytes(raw)

# code.__new__
try:
    type(co)(
        co.co_argcount,
        co.co_posonlyargcount,
        co.co_kwonlyargcount,
        co.co_nlocals,
        co.co_stacksize,
        co.co_flags,
        bad,
        co.co_consts,
        co.co_names,
        co.co_varnames,
        co.co_filename,
        co.co_name,
        co.co_qualname,
        co.co_firstlineno,
        co.co_linetable,
        co.co_exceptiontable,
        co.co_freevars,
        co.co_cellvars,
    )
except ValueError:
    pass
else:
    raise AssertionError("CodeType() accepted invalid COPY operand")

# At least one slot is always reserved, so co_stacksize=0 is enough for code
# that pushes a single value
def one_slot():
    return 7
one = one_slot.__code__.replace(co_stacksize=0)
assert one.co_stacksize == 1, one.co_stacksize
assert type(one_slot)(one, globals())() == 7

# co_stacksize below what the code pushes
def two_slots(a, b):
    return a + b
assert two_slots.__code__.co_stacksize >= 2
try:
    two_slots.__code__.replace(co_stacksize=1)
except ValueError:
    pass
else:
    raise AssertionError("replace(co_stacksize=1) accepted code needing 2 slots")

# marshal.loads with forged code bytes
dumped = marshal.dumps(co)
idx = dumped.index(co.co_code)
forged = dumped[:idx] + bad + dumped[idx + len(bad):]
try:
    marshal.loads(forged)
except ValueError:
    pass
else:
    raise AssertionError("marshal.loads() accepted invalid COPY operand")

# valid mutations continue to work
assert co.replace(co_name="renamed").co_name == "renamed"
assert co.replace(co_code=co.co_code).co_code == co.co_code
def g():
    try:
        return 1
    except Exception:
        return 2
assert g.__code__.replace(co_exceptiontable=b"").co_exceptiontable == b""
"#
    );
    run_snippet(&interpreter, &source);
}

#[test]
fn invalid_join_jump_and_exception_table_are_rejected() {
    let interpreter = Interpreter::without_stdlib(Default::default());
    let load_const = Opcode::LoadConst.as_u8();
    let pop_jump_false = Opcode::PopJumpIfFalse.as_u8();
    let jump_fwd = Opcode::JumpForward.as_u8();
    let ret = Opcode::ReturnValue.as_u8();
    let resume = Opcode::Resume.as_u8();
    let cache = Opcode::Cache.as_u8();
    let copy_op = Opcode::Copy.as_u8();
    let source = format!(
        r#"
def f():
    return None

co = f.__code__

# Inconsistent stack depth at join
join_bad = bytes([
    {resume}, 0,
    {cache}, 0,
    {load_const}, 0,
    {pop_jump_false}, 1,
    {cache}, 0,
    {load_const}, 0,
    {ret}, 0,
])
try:
    co.replace(co_code=join_bad, co_stacksize=4)
except ValueError:
    pass
else:
    raise AssertionError("accepted inconsistent join stack depth")

# Jump past end of bytecode
jump_oob = bytes([
    {resume}, 0,
    {cache}, 0,
    {jump_fwd}, 50,
    {ret}, 0,
])
try:
    co.replace(co_code=jump_oob, co_stacksize=2)
except ValueError:
    pass
else:
    raise AssertionError("accepted out-of-bounds jump target")

# Exception handler targeting past end (start=0, size=1, target=99, depth=0)
bad_exc = bytes([0x80, 1, 0x41, 0x23, 0])
try:
    co.replace(co_exceptiontable=bad_exc)
except ValueError:
    pass
else:
    raise AssertionError("accepted invalid exception handler target")

# Exception handler claiming depth=10 over a depth=0 instruction whose handler
# reads 10 items (start=0, size=1, target=4, depth=10, push_lasti=False).
exc_underflow_code = bytes([
    {resume}, 0,
    {cache}, 0,
    {load_const}, 0,
    {ret}, 0,
    {copy_op}, 10,
    {ret}, 0,
])
underflow_exc = bytes([0x80, 1, 4, 20])
try:
    co.replace(co_code=exc_underflow_code, co_stacksize=12, co_exceptiontable=underflow_exc)
except ValueError:
    pass
else:
    raise AssertionError("accepted underflowing exception handler depth")
"#
    );
    run_snippet(&interpreter, &source);
}

#[test]
fn unproved_operands_are_rejected() {
    let interpreter = Interpreter::without_stdlib(Default::default());
    let source = format!(
        r#"
def f(x):
    return x

def reject(*instrs):
    raw = bytes(byte for instr in instrs for byte in instr)
    try:
        f.__code__.replace(co_code=raw, co_stacksize=8, co_consts=(1,))
    except ValueError:
        return
    raise AssertionError("accepted %r" % (instrs,))

ONE = ({load_const}, 0)
END = ({ret}, 0)

# NULL operand
reject(({push_null}, 0), END)
# A list, set or dict that is not proved to be one
reject(ONE, ONE, ({list_append}, 1), END)
reject(ONE, ONE, ({set_update}, 1), END)
reject(ONE, ONE, ONE, ({map_add}, 1), END)
# A local released while the stack borrows from it
reject(({load_borrow}, 0), ONE, ({store}, 0), END)
# Indices out of range
reject(({load_const}, 1), END)
reject(({load_fast}, 1), END)
# A plain function cannot yield
reject(ONE, ({yield_value}, 0), END)
"#,
        load_const = Opcode::LoadConst.as_u8(),
        ret = Opcode::ReturnValue.as_u8(),
        push_null = Opcode::PushNull.as_u8(),
        list_append = Opcode::ListAppend.as_u8(),
        set_update = Opcode::SetUpdate.as_u8(),
        map_add = Opcode::MapAdd.as_u8(),
        load_borrow = Opcode::LoadFastBorrow.as_u8(),
        load_fast = Opcode::LoadFast.as_u8(),
        store = Opcode::StoreFast.as_u8(),
        yield_value = Opcode::YieldValue.as_u8(),
    );
    run_snippet(&interpreter, &source);
}

#[test]
fn unexpected_operand_types_raise() {
    let interpreter = Interpreter::without_stdlib(Default::default());
    let source = format!(
        r#"
def f(x):
    return x

def fail(*instrs):
    raw = bytes(byte for instr in instrs for byte in instr)
    code = f.__code__.replace(co_code=raw, co_stacksize=8, co_consts=(1, (1,)))
    try:
        type(f)(code, globals())(2)
    except SystemError:
        return
    raise AssertionError("no SystemError for %r" % (instrs,))

ONE = ({load_const}, 0)
TUPLE = ({load_const}, 1)
NULL = ({push_null}, 0)
END = ({ret}, 0)

fail(ONE, ({make_function}, 0), END)
fail(ONE, ({build_string}, 1), END)
fail(ONE, ONE, ({dict_update}, 1), END)
fail(ONE, ONE, ({format_with_spec}, 0), END)
fail(ONE, ONE, ONE, ({match_class}, 0), END)
fail(({load_deref}, 0), END)
fail(ONE, NULL, ONE, ({call_kw}, 0), *[({cache}, 0)] * 3, END)
fail(ONE, NULL, TUPLE, ({call_kw}, 0), *[({cache}, 0)] * 3, END)
"#,
        load_const = Opcode::LoadConst.as_u8(),
        push_null = Opcode::PushNull.as_u8(),
        ret = Opcode::ReturnValue.as_u8(),
        make_function = Opcode::MakeFunction.as_u8(),
        build_string = Opcode::BuildString.as_u8(),
        dict_update = Opcode::DictUpdate.as_u8(),
        format_with_spec = Opcode::FormatWithSpec.as_u8(),
        match_class = Opcode::MatchClass.as_u8(),
        load_deref = Opcode::LoadDeref.as_u8(),
        call_kw = Opcode::CallKw.as_u8(),
        cache = Opcode::Cache.as_u8(),
    );
    run_snippet(&interpreter, &source);
}
