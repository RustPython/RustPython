#[cfg(test)]
mod tests {
    use crate::common::no_resume;
    use rustpython_compiler_core::bytecode::Instruction;
    use rustpython_jit::{
        AbiValue, Bailout, CompiledCode, JitArgumentError, JitCompileError, Outcome, Resumed,
        StackValue,
    };

    #[test]
    fn no_return_value() {
        let func = jit_function! { func() => r##"
            def func():
                pass
        "## };

        assert_eq!(func(), Ok(()));
    }

    #[test]
    fn invoke() {
        let func = jit_function! { func => r##"
        def func(a: int, b: float):
            return 1
    "## };

        assert_eq!(
            func.invoke(&[AbiValue::Int(1)], &mut no_resume),
            Err(JitArgumentError::WrongNumberOfArguments)
        );
        assert_eq!(
            func.invoke(
                &[AbiValue::Int(1), AbiValue::Float(2.0), AbiValue::Int(0)],
                &mut no_resume
            ),
            Err(JitArgumentError::WrongNumberOfArguments)
        );
        assert_eq!(
            func.invoke(&[AbiValue::Int(1), AbiValue::Int(1)], &mut no_resume),
            Err(JitArgumentError::ArgumentTypeMismatch)
        );
        assert_eq!(
            func.invoke(&[AbiValue::Int(1), AbiValue::Float(2.0)], &mut no_resume),
            Ok(Outcome::Returned(Some(AbiValue::Int(1))))
        );
    }

    #[test]
    fn args_builder() {
        let func = jit_function! { func=> r##"
        def func(a: int, b: float):
            return 1
    "## };

        let mut args_builder = func.args_builder();
        assert_eq!(args_builder.set(0, AbiValue::Int(1)), Ok(()));
        assert!(args_builder.is_set(0));
        assert!(!args_builder.is_set(1));
        assert_eq!(
            args_builder.set(1, AbiValue::Int(1)),
            Err(JitArgumentError::ArgumentTypeMismatch)
        );
        assert!(args_builder.is_set(0));
        assert!(!args_builder.is_set(1));
        assert!(args_builder.into_args().is_none());

        let mut args_builder = func.args_builder();
        assert_eq!(args_builder.set(0, AbiValue::Int(1)), Ok(()));
        assert_eq!(args_builder.set(1, AbiValue::Float(1.0)), Ok(()));
        assert!(args_builder.is_set(0));
        assert!(args_builder.is_set(1));

        let args = args_builder.into_args();
        assert!(args.is_some());
        assert_eq!(
            args.unwrap().invoke(&mut no_resume),
            Outcome::Returned(Some(AbiValue::Int(1)))
        );
    }

    #[test]
    fn basic_if_else() {
        let if_else = jit_function! { if_else(a:i64) -> i64 => r##"
        def if_else(a: int):
            if a:
                return 42
            else:
                return 0

            # Prevent type failure from implicit `return None`
            return 0
    "## };

        assert_eq!(if_else(0), Ok(0));
        assert_eq!(if_else(1), Ok(42));
        assert_eq!(if_else(-1), Ok(42));
        assert_eq!(if_else(100), Ok(42));
    }

    #[test]
    fn basic_while_loop() {
        let while_loop = jit_function! { while_loop(a:i64) -> i64 => r##"
        def while_loop(a: int):
            b = 0
            while a > 0:
                b += 1
                a -= 1
            return b
    "## };
        assert_eq!(while_loop(0), Ok(0));
        assert_eq!(while_loop(-1), Ok(0));
        assert_eq!(while_loop(1), Ok(1));
        assert_eq!(while_loop(10), Ok(10));
    }

    #[test]
    fn basic_unpack_tuple() {
        let unpack_tuple = jit_function! { unpack_tuple(a:i64, b:i64) -> i64 => r##"
        def unpack_tuple(a: int, b: int):
            a, b = b, a
            return a
    "## };

        assert_eq!(unpack_tuple(0, 1), Ok(1));
        assert_eq!(unpack_tuple(1, 2), Ok(2));
    }

    #[test]
    fn unpack_to_same_name_twice() {
        let unpack = jit_function! { unpack(a: i64, b: i64, c: i64) -> i64 => r##"
        def unpack(a: int, b: int, c: int):
            x, y, x = a, b, c
            return x * 10 + y
    "## };

        assert_eq!(unpack(1, 2, 3), Ok(32));
    }

    #[test]
    fn recursive_fib() {
        let fib = jit_function! { fib(n: i64) -> i64 => r##"
        def fib(n: int) -> int:
          if n == 0 or n == 1:
            return 1
          return fib(n-1) + fib(n-2)
    "## };

        assert_eq!(fib(10), Ok(89));
    }

    #[test]
    fn recursive_call_argument_order() {
        let order = jit_function! { order(a: i64, b: i64) -> i64 => r##"
        def order(a: int, b: int) -> int:
            if a + b <= 0:
                return a * 10 + b
            return order(a - 1, b - 2)
    "## };

        assert_eq!(order(2, 3), Ok(-1));
        assert_eq!(order(3, 2), Ok(8));
    }

    #[test]
    fn recursive_call_mixed_argument_types() {
        let scale = jit_function! { scale(n: i64, x: f64) -> f64 => r##"
        def scale(n: int, x: float) -> float:
            if n <= 0:
                return x
            return scale(n - 1, x * 2.0)
    "## };

        assert_eq!(scale(3, 1.5), Ok(12.0));
    }

    // The conditional tests have a long body after the conditional, because the
    // bytecode compiler duplicates a short one into both branches. There would
    // be no jump with a value on the stack then.

    #[test]
    fn conditional_const_or_local() {
        let conditional_const_or_local = jit_function! { conditional_const_or_local(c: i64, a: i64, b: i64) -> i64 => r##"
        def conditional_const_or_local(c: int, a: int, b: int):
            x = 1 if c else a
            y = x * 2
            z = y * 3
            if z > 7:
                y = z * 5
            while y > 100:
                y = y - 7
            return y * x + z
    "## };

        assert_eq!(conditional_const_or_local(1, 5, 7), Ok(8));
        assert_eq!(conditional_const_or_local(0, 5, 7), Ok(500));
    }

    #[test]
    fn conditional_consts() {
        let conditional_consts = jit_function! { conditional_consts(c: i64, a: i64, b: i64) -> i64 => r##"
        def conditional_consts(c: int, a: int, b: int):
            x = 1 if c else 2
            y = x * 2
            z = y * 3
            if z > 7:
                y = z * 5
            while y > 100:
                y = y - 7
            return y * x + z
    "## };

        assert_eq!(conditional_consts(1, 5, 7), Ok(8));
        assert_eq!(conditional_consts(0, 5, 7), Ok(132));
    }

    #[test]
    fn conditional_above_other_value() {
        let conditional_above_other_value = jit_function! { conditional_above_other_value(c: i64, a: i64, b: i64) -> i64 => r##"
        def conditional_above_other_value(c: int, a: int, b: int):
            x = b + (1 if c else a)
            y = x * 2
            z = y * 3
            if z > 7:
                y = z * 5
            while y > 100:
                y = y - 7
            return y * x + z
    "## };

        assert_eq!(conditional_above_other_value(1, 5, 7), Ok(848));
        assert_eq!(conditional_above_other_value(0, 5, 7), Ok(1200));
    }

    #[test]
    fn conditional_nested() {
        let conditional_nested = jit_function! { conditional_nested(c: i64, a: i64, b: i64) -> i64 => r##"
        def conditional_nested(c: int, a: int, b: int):
            x = b - (a * (1 if c else (2 if a > 5 else 3)))
            y = x * 2
            z = y * 3
            if z > 7:
                y = z * 5
            while y > 100:
                y = y - 7
            return y * x + z
    "## };

        assert_eq!(conditional_nested(1, 5, 7), Ok(132));
        assert_eq!(conditional_nested(0, 5, 7), Ok(80));
        assert_eq!(conditional_nested(0, 6, 7), Ok(20));
    }

    #[test]
    fn conditional_in_loop() {
        let conditional_in_loop = jit_function! { conditional_in_loop(c: i64, a: i64, b: i64) -> i64 => r##"
        def conditional_in_loop(c: int, a: int, b: int):
            x = 0
            while x < b:
                x = x + (1 if x < c else a)
            y = x * 2
            z = y * 3
            if z > 7:
                y = z * 5
            while y > 100:
                y = y - 7
            return y * x + z
    "## };

        assert_eq!(conditional_in_loop(3, 5, 7), Ok(848));
        assert_eq!(conditional_in_loop(0, 5, 7), Ok(1030));
    }

    #[test]
    fn conditional_float() {
        let conditional_float = jit_function! { conditional_float(c: i64, a: f64) -> f64 => r##"
        def conditional_float(c: int, a: float):
            x = 1.5 if c else a
            y = x * 2.0
            z = y * 3.0
            if z > 7.0:
                y = z * 5.0
            while y > 100.0:
                y = y - 7.0
            return y * x + z
    "## };

        assert_eq!(conditional_float(1, 5.0), Ok(76.5));
        assert_eq!(conditional_float(0, 5.0), Ok(500.0));
    }

    #[test]
    fn conditional_bool() {
        let conditional_bool = jit_function! { conditional_bool(c: i64, a: bool) -> i64 => r##"
        def conditional_bool(c: int, a: bool):
            x = True if c else a
            y = 0
            while y < 10:
                y = y + 3
            if x:
                y = y * 2
            return y
    "## };

        assert_eq!(conditional_bool(1, false), Ok(24));
        assert_eq!(conditional_bool(0, false), Ok(12));
        assert_eq!(conditional_bool(0, true), Ok(24));
    }

    #[test]
    fn conditional_as_recursive_call_argument() {
        let count = jit_function! { count(n: i64, step: i64) -> i64 => r##"
        def count(n: int, step: int) -> int:
            if n <= 0:
                return n
            x = count(n - (1 if n < step else step), step)
            y = x * 2
            while y > 100:
                y = y - 7
            return y + n
    "## };

        assert_eq!(count(7, 3), Ok(19));
        assert_eq!(count(2, 3), Ok(4));
    }

    #[test]
    fn conditional_with_different_types() {
        let func = py_function! { func => r##"
        def func(c: int, a: int):
            x = 1.5 if c else a
            y = x * 2.0
            while y > 100.0:
                y = y - 7.0
            return y
    "## };

        assert!(matches!(
            func.try_compile(),
            Err(JitCompileError::NotSupported)
        ));
    }

    #[test]
    fn identity_test_after_bailout() {
        let func = py_function! { func => r##"
        def func(a: int, b: int):
            c = a
            x = 1.0
            try:
                x = a / b
            except:
                return c is a
            return x
    "## };

        assert!(matches!(
            func.try_compile(),
            Err(JitCompileError::NotSupported)
        ));
    }

    /// An int on the value stack, to compare with [`Bailout::stack_values`].
    fn int(value: i64) -> StackValue {
        StackValue::Value(AbiValue::Int(value))
    }

    /// Calls `func` with int arguments, and returns the state it bails out with.
    fn bailout(func: &CompiledCode, args: &[i64]) -> Bailout {
        let args: Vec<_> = args.iter().copied().map(AbiValue::Int).collect();
        match func.invoke(&args, &mut no_resume).unwrap() {
            Outcome::Bailed(bailout) => bailout,
            outcome => panic!("expected a bailout, got {outcome:?}"),
        }
    }

    /// Used with `instruction_index` to find the operator that should bail out.
    fn is_binary_op(instruction: Instruction) -> bool {
        matches!(instruction, Instruction::BinaryOp { .. })
    }

    #[test]
    fn bailout_state() {
        let func = py_function! { bailout_state => r##"
        def bailout_state(a: int, b: int):
            x = b - 1
            return x - (a + b)
    "## };
        let add = func.instruction_index(1, is_binary_op);
        let func = func.compile();

        // The operands are still on the stack, above the `x` that was already
        // loaded, and `lasti` is the addition: the interpreter runs it again.
        assert_eq!(
            bailout(&func, &[i64::MAX, 5]),
            Bailout {
                lasti: add,
                locals: vec![
                    (0, AbiValue::Int(i64::MAX)),
                    (1, AbiValue::Int(5)),
                    (2, AbiValue::Int(4)),
                ],
                stack_values: vec![int(4), int(i64::MAX), int(5)],
            }
        );
        // A bailout leaves nothing behind that affects later calls.
        assert_eq!(
            func.invoke(&[AbiValue::Int(2), AbiValue::Int(3)], &mut no_resume),
            Ok(Outcome::Returned(Some(AbiValue::Int(-3))))
        );
    }

    #[test]
    fn bailout_operators() {
        let sub = jit_function! { sub => "def sub(a: int, b: int): return a - b" };
        assert_eq!(
            bailout(&sub, &[i64::MIN, 1]).stack_values,
            [int(i64::MIN), int(1)]
        );

        let mul = jit_function! { mul => "def mul(a: int, b: int): return a * b" };
        assert_eq!(
            bailout(&mul, &[i64::MAX, 2]).stack_values,
            [int(i64::MAX), int(2)]
        );
        assert_eq!(
            mul.invoke(
                &[AbiValue::Int(i64::MAX), AbiValue::Int(-1)],
                &mut no_resume
            ),
            Ok(Outcome::Returned(Some(AbiValue::Int(-i64::MAX))))
        );

        let div = jit_function! { div => "def div(a: int, b: int): return a / b" };
        assert_eq!(bailout(&div, &[1, 0]).stack_values, [int(1), int(0)]);

        let shift = jit_function! { shift => "def shift(a: int, b: int): return a >> b" };
        assert_eq!(bailout(&shift, &[1, -1]).stack_values, [int(1), int(-1)]);

        let neg = jit_function! { neg => "def neg(a: int): return -a" };
        assert_eq!(bailout(&neg, &[i64::MIN]).stack_values, [int(i64::MIN)]);
    }

    #[test]
    fn bailout_unassigned_local() {
        // `late` is first stored after the addition, so it is only assigned
        // there from the second iteration on.
        let func = jit_function! { bailout_unassigned_local => r##"
        def bailout_unassigned_local(a: int, step: int):
            i = 0
            while i < 3:
                a = a + step
                late = i
                i = i + 1
            return a
    "## };

        let locals = |a, step, i| {
            vec![
                (0, AbiValue::Int(a)),
                (1, AbiValue::Int(step)),
                (2, AbiValue::Int(i)),
            ]
        };
        assert_eq!(
            bailout(&func, &[i64::MAX, 1]).locals,
            locals(i64::MAX, 1, 0)
        );

        let mut second = locals(i64::MAX, 1, 1);
        second.push((3, AbiValue::Int(0)));
        assert_eq!(bailout(&func, &[i64::MAX - 1, 1]).locals, second);
    }

    #[test]
    fn bailout_after_conditional() {
        let func = jit_function! { bailout_after_conditional => r##"
        def bailout_after_conditional(c: int, a: int, b: int):
            x = b + (1 if c else a)
            y = x * 2
            z = y * 3
            if z > 7:
                y = z * 5
            while y > 100:
                y = y - 7
            return y * x + z
    "## };

        assert_eq!(
            bailout(&func, &[1, 5, i64::MAX]).stack_values,
            [int(i64::MAX), int(1)]
        );
        assert_eq!(
            bailout(&func, &[0, 5, i64::MAX]).stack_values,
            [int(i64::MAX), int(5)]
        );
    }

    #[test]
    fn bailout_in_callee() {
        let func = py_function! { bailout_in_callee => r##"
        def bailout_in_callee(n: int, a: int) -> int:
            if n == 0:
                return a + 1
            return n * 100 + bailout_in_callee(n - 1, a)
    "## };
        let add = func.instruction_index(0, is_binary_op);
        let add_result = func.instruction_index(3, is_binary_op);
        let func = func.compile();
        let args = [AbiValue::Int(2), AbiValue::Int(i64::MAX)];
        let locals = |n| vec![(0, AbiValue::Int(n)), (1, AbiValue::Int(i64::MAX))];

        // Only the innermost call has to be finished, its callers take the
        // result and return as usual.
        let mut bailouts = Vec::new();
        let outcome = func.invoke(&args, &mut |bailout| {
            bailouts.push(bailout);
            Resumed::Value(Some(AbiValue::Int(7)))
        });
        assert_eq!(outcome, Ok(Outcome::Returned(Some(AbiValue::Int(307)))));
        let inner = Bailout {
            lasti: add,
            locals: locals(0),
            stack_values: vec![int(i64::MAX), int(1)],
        };
        assert_eq!(bailouts, core::slice::from_ref(&inner));

        // Without a result, each caller stops right after its call.
        let mut bailouts = Vec::new();
        let outcome = func.invoke(&args, &mut |bailout| {
            bailouts.push(bailout);
            Resumed::MustBail
        });
        let caller = |n| Bailout {
            lasti: add_result,
            locals: locals(n),
            stack_values: vec![int(n * 100)],
        };
        assert_eq!(bailouts, [inner, caller(1)]);
        assert_eq!(outcome, Ok(Outcome::Bailed(caller(2))));
    }

    #[test]
    fn bailout_in_nested_callee() {
        // The function and a null are on the stack during the inner call.
        let func = jit_function! { bailout_in_nested_callee => r##"
        def bailout_in_nested_callee(n: int) -> int:
            if n < 0:
                return n - 9223372036854775807
            return bailout_in_nested_callee(bailout_in_nested_callee(n - 5))
    "## };

        let outcome = func.invoke(&[AbiValue::Int(1)], &mut |_| Resumed::MustBail);
        match outcome {
            Ok(Outcome::Bailed(bailout)) => {
                assert_eq!(
                    bailout.stack_values,
                    [StackValue::Function, StackValue::Null]
                );
            }
            outcome => panic!("expected a bailout, got {outcome:?}"),
        }
    }
}
