import sys


def expect_cannot_fit_index_error(s, index, type_name="int"):
    try:
        s[index]
    except IndexError as error:
        assert str(error) == f"cannot fit '{type_name}' into an index-sized integer"
    else:
        assert False


MAX_INDEX = sys.maxsize + 1
MIN_INDEX = -(MAX_INDEX + 1)

test_str = "test"
expect_cannot_fit_index_error(test_str, MIN_INDEX)
expect_cannot_fit_index_error(test_str, MAX_INDEX)

test_list = [0, 1, 2, 3]
expect_cannot_fit_index_error(test_list, MIN_INDEX)
expect_cannot_fit_index_error(test_list, MAX_INDEX)


class LargeIndex:
    def __index__(self):
        return MAX_INDEX


class LargeInt(int):
    pass


# PyNumber_AsSsize_t reports the original operand, with tp_name limited to
# 200 UTF-8 bytes without cutting a character in half.
long_name = "x" + "é" * 150
long_index = type(long_name, (LargeIndex,), {})()
for sequence in ([1], (1,), b"a", bytearray(b"a"), "a"):
    expect_cannot_fit_index_error(sequence, LargeIndex(), "LargeIndex")
    expect_cannot_fit_index_error(sequence, LargeInt(MIN_INDEX), "LargeInt")
    expect_cannot_fit_index_error(sequence, long_index, "x" + "é" * 99)
