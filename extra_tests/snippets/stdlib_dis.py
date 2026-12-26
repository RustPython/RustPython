import ast
import dis
import operator

dis.dis(compile("5 + x + 5 or 2", "", "eval"))
print("\n")
dis.dis(
    compile(
        """
def f(x):
    return 1
""",
        "",
        "exec",
    )
)
print("\n")
dis.dis(
    compile(
        """
if a:
    1 or 2
elif x == 'hello':
    3
else:
    4
""",
        "",
        "exec",
    )
)
print("\n")
dis.dis(compile("f(x=1, y=2)", "", "eval"))
print("\n")


def f():
    with g():  # noqa: F821
        try:
            for a in {1: 4, 2: 5}:
                yield [True and False or True, []]
        except Exception:
            raise not ValueError({1 for i in [1, 2, 3]})


dis.dis(f)


class A(object):
    def f():
        x += 1  # noqa: F821
        pass

    def g():
        for i in range(5):
            if i:
                continue
            else:
                break


print("A.f\n")
dis.dis(A.f)


# Constant frozensets can appear in an AST, even though they have no literal
# syntax. Fold their operators without changing the selected element types.
def check_frozenset_constant_operators():
    def members(value):
        return sorted((type(item).__name__, repr(item)) for item in value)

    for left, right in (
        (frozenset({1, 2, 3}), frozenset({2, 4})),
        (frozenset({True, 2}), frozenset({1.0, 3})),
        (frozenset({True}), frozenset({1.0, 2, 3})),
        (frozenset({-0.0}), frozenset({0})),
        (frozenset(), frozenset({1, "x"})),
        (frozenset({("x", True), ("y", 2)}), frozenset({("x", 1.0)})),
    ):
        for op, apply in (
            (ast.BitOr, operator.or_),
            (ast.BitAnd, operator.and_),
            (ast.BitXor, operator.xor),
            (ast.Sub, operator.sub),
        ):
            tree = ast.Expression(
                ast.BinOp(ast.Constant(left), op(), ast.Constant(right))
            )
            code = compile(ast.fix_missing_locations(tree), "<folded-set>", "eval")
            assert all(ins.opname != "BINARY_OP" for ins in dis.get_instructions(code))
            result = eval(code)
            assert type(result) is frozenset
            assert members(result) == members(apply(left, right))


check_frozenset_constant_operators()
