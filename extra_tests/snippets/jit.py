import sys


def foo():
    a = 5
    return 10 + a


def bar():
    a = 1e6
    return a / 5.0


def baz(a: int, b: int):
    return a + b + 12


def tests():
    assert foo() == 15
    assert bar() == 2e5
    assert baz(17, 20) == 49
    assert baz(17, 22.5) == 51.5


tests()

if hasattr(foo, "__jit__"):
    print("Has jit")
    foo.__jit__()
    bar.__jit__()
    baz.__jit__()
    tests()


# Compiled functions have to return and compare the same objects as interpreted
# ones, not only equal numbers. In these bodies, T is `int` or `float`, and C and D
# are constants of that type.
identity_bodies = [
    "return a",
    "c = a; return c",
    "c = a; a = b; return c",
    "a, b = b, a; return a",
    "c = a if k else b; return c",
    "return (b if k else a) if k != 1 else a",
    "return C",
    "return C if k else a",
    "return f(b, a, k - 1) if k > 0 else a",
    "return f(C, a, k - 1) if k > 0 else b",
    "c = f(a, b, k - 1) if k > 0 else a + b; return c",
    """
    while k > 0:
        a, b = b, a
        k = k - 1
    return a""",
    """
    c = a
    while k > 0:
        c = c + b
        k = k - 1
    return c""",
]
# The same, for functions that return a bool.
identity_checks = [
    "return a is b",
    "return a is not b",
    "return a is C",
    "c = C; d = C; return c is d",
    "c = C; d = D; return c is d",
    "c = a; return c is a",
    "c = a; a = b; return c is a",
    "c = a if k else b; return c is a",
    "c = a if k else b; d = a if k != 1 else b; return c is d",
    "c = a + b; d = c; return c is d",
    "c = a + b; d = a + b; return c is d",
    "c = a - b; d = a - b; return c is d",
    "c = a + b; d = c if k else a + b; return c is d",
    "return a is None",
    "return None is not a",
    "return a is True",
    "return (a > b) is (b < a)",
    "return (a > b) is (a < b)",
    "return a is k",
    """
    c = a + b
    d = c
    while k > 0:
        d = a + b
        k = k - 1
    return c is d""",
    """
    c = a + b
    d = c
    while k > 0:
        c, d = d, c
        k = k - 1
    return c is d""",
    """
    c = a
    d = b
    while k > 0:
        c = d
        d = a + b
        k = k - 1
    return c is d""",
    "return f(b, b, k - 1) if k > 0 else a is b",
    "return f(a + b, a + b, k - 1) if k > 0 else a is b",
]
# A call makes an object that its caller already has, or a new one.
identity_checks_of_calls = [
    "return f(a, b, k - 1) is a if k > 1 else a is b",
]
identity_operators = {
    "int": ["+", "-", "*", "//", "%", "**", "/", "<<", ">>", "&", "|", "^"],
    "float": ["+", "-", "*", "/", "**"],
}


# The function `f` with one of these bodies. T is `number`, and `result` is the name
# of the return type.
def identity_function(body, number, result=None):
    constants = {"int": ("1099511627777", "1099511627778"), "float": ("1.5", "2.5")}
    result = f" -> {result}" if result else ""
    source = f"def f(a: {number}, b: {number}, k: int){result}:\n    {body.strip()}"
    for name, value in zip("CD", constants[number]):
        source = source.replace(name, value)
    namespace = {}
    exec(source, namespace)
    return namespace["f"]


# Which object `func` returns for each of several calls. Used before and after
# compiling it, to compare both.
def returned_objects(func, number):
    make = {"int": int, "float": float}[number]
    texts = {
        "int": [("5", "3"), ("250", "6"), ("250", "7"), ("1099511627776",) * 2],
        "float": [("5", "3"), ("nan", "nan"), ("0", "-0")],
    }
    pairs = [(make(a), make(b)) for a, b in texts[number]]
    pairs += [(a, a) for a, _ in pairs]
    constants = [c for c in func.__code__.co_consts if type(c) is make]
    pairs += [(c, pairs[0][0]) for c in constants]
    results = []
    for a, b in pairs:
        for k in range(4):
            result = func(a, b, k)
            objects = [a, b, *constants]
            is_same = [result is obj for obj in objects]
            results.append((type(result), repr(result), is_same))
    return results


def test_identity():
    functions = []
    for number in ("int", "float"):
        functions += [
            (body, number, identity_function(body, number, number))
            for body in identity_bodies
        ]
        functions += [
            (body, number, identity_function(body, number, "bool"))
            for body in identity_checks + identity_checks_of_calls
        ]
    for body, number, func in functions:
        expected = returned_objects(func, number)
        func.__jit__()
        assert returned_objects(func, number) == expected, (number, body)

    # Each result of an operator is a new object, unless it is a small int.
    for number, operators in identity_operators.items():
        for op in operators:
            for body in [
                f"return (a {op} b) is (a {op} b)",
                f"return (a {op} b) is a",
                f"c = a {op} b; d = c; return c is d",
            ]:
                func = identity_function(body, number, "bool")
                make = {"int": int, "float": float}[number]
                calls = [(make("1000"), make(b), 0) for b in ("1", "2", "4")]
                calls += [(make("3"), make("2"), 0)]
                expected = [func(*args) for args in calls]
                func.__jit__()
                assert [func(*args) for args in calls] == expected, (number, body)
    for body in ["return -a is -a", "return +a is a", "c = -a; d = c; return c is d"]:
        func = identity_function(body, "int", "bool")
        calls = [(int(a), 0, 0) for a in ("1000", "4", "-256", "-257")]
        expected = [func(*args) for args in calls]
        func.__jit__()
        assert [func(*args) for args in calls] == expected, body


def test_identity_of_defaults():
    big, number = int("1099511627776"), float("nan")

    def defaults(k: int, a: int = big, *, b: float = number, c: int = big):
        return a if k == 0 else c

    def kw_default(k: int, *, b: float = number):
        return b

    defaults.__jit__()
    kw_default.__jit__()
    assert defaults(0) is big
    assert defaults(1) is big
    assert kw_default(0) is number
    other = float("nan")
    assert kw_default(0, b=other) is other


# Two constants of a code object can be the same object.
def test_identity_of_constants():
    func = identity_function("c = C; d = D; return c is d", "float", "bool")
    number = float("nan")
    constants = [number if type(c) is float else c for c in func.__code__.co_consts]
    for constants, expected in [(constants, True), (func.__code__.co_consts, False)]:
        func.__code__ = func.__code__.replace(co_consts=tuple(constants))
        assert func(0.0, 0.0, 0) is expected
        func.__jit__()
        assert func(0.0, 0.0, 0) is expected


# A subclass can define its own operators, so functions with such a constant are
# not compiled.
def test_constants_of_subclasses():
    class Int(int):
        def __add__(self, other):
            return "Int.__add__"

    class Float(float):
        def __add__(self, other):
            return "Float.__add__"

    def positive():
        x = 1000
        return +x

    def add_int(a: int):
        x = 1000
        return x + a

    def add_float(a: float):
        x = 1.5
        return x + a

    cases = [
        (positive, Int(1000), (), 1000),
        (add_int, Int(1000), (1,), "Int.__add__"),
        (add_float, Float(1.5), (1.0,), "Float.__add__"),
    ]
    for func, number, args, expected in cases:
        constants = [number if c == number else c for c in func.__code__.co_consts]
        func.__code__ = func.__code__.replace(co_consts=tuple(constants))
        try:
            func.__jit__()
        except Exception as error:
            assert type(error).__name__ == "JitError"
        else:
            assert False, f"{func.__name__} was compiled"
        result = func(*args)
        assert result == expected
        assert type(result) is type(expected)


# Compiled code doesn't count references, so that is up to its caller.
def test_reference_counts():
    func = identity_function(identity_bodies[0], "float")
    func.__jit__()
    number = float("nan")
    before = sys.getrefcount(number)
    results = [func(number, 0.0, 0) for _ in range(100)]
    assert sys.getrefcount(number) == before + 100
    del results
    assert sys.getrefcount(number) == before


if hasattr(foo, "__jit__"):
    test_identity()
    test_identity_of_defaults()
    test_identity_of_constants()
    test_constants_of_subclasses()
    test_reference_counts()
