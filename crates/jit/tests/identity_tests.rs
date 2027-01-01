#[cfg(test)]
mod tests {
    use crate::common::small_ints;
    use core::ptr::NonNull;
    use rustpython_jit::{AbiValue, CompiledCode, ObjectId};

    /// The result of calling `code` with objects, each given by its value and its id.
    /// Used by the tests that check which object is returned.
    fn call(code: &CompiledCode, args: &[(AbiValue, ObjectId)]) -> (AbiValue, Option<ObjectId>) {
        let mut builder = code.args_builder();
        for (i, (value, id)) in args.iter().enumerate() {
            builder.set(i, value.clone(), *id).unwrap();
        }
        builder.into_args().unwrap().invoke().unwrap()
    }

    /// Whether the result of a call is an object that doesn't exist yet. Used on the
    /// results of `call`.
    fn is_new(result: &(AbiValue, Option<ObjectId>)) -> bool {
        result.1.unwrap().object::<u64>().is_none()
    }

    #[test]
    fn returns_argument() {
        let swap = jit_function! { swap => r##"
        def swap(a: float, b: float, n: int) -> float:
            while n > 0:
                a, b = b, a
                n = n - 1
            return a
    "## };
        let objects = [0_u64; 3];
        let [a, b, n] = objects
            .each_ref()
            .map(|o| ObjectId::of_object(NonNull::from(o)));

        for (count, expected) in [(0, a), (1, b), (2, a)] {
            let args = [
                (AbiValue::Float(1.0), a),
                (AbiValue::Float(1.0), b),
                (AbiValue::Int(count), n),
            ];
            assert_eq!(call(&swap, &args), (AbiValue::Float(1.0), Some(expected)));
        }
    }

    #[test]
    fn returns_new_object() {
        let add = jit_function! { add => r##"
        def add(a: int, b: int) -> int:
            return a + b
    "## };
        let object = 0_u64;
        let id = ObjectId::of_object(NonNull::from(&object));

        let result = call(&add, &[(AbiValue::Int(1000), id), (AbiValue::Int(0), id)]);
        assert_eq!(result.0, AbiValue::Int(1000));
        assert!(is_new(&result));
    }

    #[test]
    fn returns_small_int() {
        let add = jit_function! { add => r##"
        def add(a: int, b: int) -> int:
            return a + b
    "## };
        let object = 0_u64;
        let id = ObjectId::of_object(NonNull::from(&object));
        let add = |a, b| call(&add, &[(AbiValue::Int(a), id), (AbiValue::Int(b), id)]);

        assert_eq!(add(-3, -2).1, Some(small_ints()[0]));
        assert_eq!(add(1, 2).1, Some(small_ints()[8]));
        assert_eq!(add(200, 56).1, small_ints().last().copied());
        for (a, b) in [(-3, -3), (200, 57), (i64::MAX, 0), (i64::MIN, 0)] {
            assert!(is_new(&add(a, b)), "{a} + {b}");
        }
    }

    #[test]
    fn is_operator() {
        let same = jit_function! { same(a: f64, b: f64, n: i64) -> bool => r##"
        def same(a: float, b: float, n: int) -> bool:
            c = a if n == 0 else b
            return c is a
    "## };

        assert_eq!(same(1.0, 1.0, 0), Ok(true));
        assert_eq!(same(1.0, 1.0, 1), Ok(false));
    }
}
