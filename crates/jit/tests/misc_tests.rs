#[cfg(test)]
mod tests {
    use rustpython_jit::{AbiValue, JitArgumentError};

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
            func.invoke(&[AbiValue::Int(1)]),
            Err(JitArgumentError::WrongNumberOfArguments)
        );
        assert_eq!(
            func.invoke(&[AbiValue::Int(1), AbiValue::Float(2.0), AbiValue::Int(0)]),
            Err(JitArgumentError::WrongNumberOfArguments)
        );
        assert_eq!(
            func.invoke(&[AbiValue::Int(1), AbiValue::Int(1)]),
            Err(JitArgumentError::ArgumentTypeMismatch)
        );
        assert_eq!(
            func.invoke(&[AbiValue::Int(1), AbiValue::Float(2.0)]),
            Ok(Some(AbiValue::Int(1)))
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
        assert_eq!(args.unwrap().invoke(), Some(AbiValue::Int(1)));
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
}
