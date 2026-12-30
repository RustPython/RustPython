from io import StringIO

from testutils import assert_raises


def test_01():
    """
    Test that the constructor and getvalue
    method return expected values
    """
    string = "Test String 1"
    f = StringIO()
    f.write(string)

    assert f.tell() == len(string)
    assert f.getvalue() == string


def test_02():
    """
    Test that the read method (no arg)
    results the expected value
    """
    string = "Test String 2"
    f = StringIO(string)

    assert f.read() == string
    assert f.read() == ""


def test_03():
    """
    Tests that the read method (integer arg)
    returns the expected value
    """
    string = "Test String 3"
    f = StringIO(string)

    assert f.read(1) == "T"
    assert f.read(1) == "e"
    assert f.read(1) == "s"
    assert f.read(1) == "t"


def test_04():
    """
    Tests that the read method increments the
    cursor position and the seek method moves
    the cursor to the appropriate position
    """
    string = "Test String 4"
    f = StringIO(string)

    assert f.read(4) == "Test"
    assert f.tell() == 4
    assert f.seek(0) == 0
    assert f.read(4) == "Test"


def test_05():
    """
    Tests readline
    """
    string = "Test String 6\nnew line is here\nfinished"

    f = StringIO(string)

    assert f.readline() == "Test String 6\n"
    assert f.readline() == "new line is here\n"
    assert f.readline() == "finished"
    assert f.readline() == ""


def test_06():
    f = StringIO(newline=None)
    f.write("\r")
    f.__init__("x\n", newline=None)
    assert f.newlines == "\n"

    f.close()
    try:
        f.newlines
    except ValueError:
        pass
    else:
        assert False


def test_07():
    """
    Test that newline is validated before initial_value
    """
    assert_raises(ValueError, StringIO, True, "7")
    with assert_raises(TypeError) as cm:
        StringIO(True)
    assert str(cm.exception) == "initial_value must be str or None, not bool"
    assert StringIO(None, "\r").getvalue() == ""


def test_uninitialized_stringio():
    f = StringIO.__new__(StringIO)
    with assert_raises(ValueError) as cm:
        f.getvalue()
    assert str(cm.exception) == "I/O operation on uninitialized object"
    assert_raises(ValueError, getattr, f, "closed")
    assert_raises(ValueError, getattr, f, "line_buffering")

    assert f.flush() is None
    f.close()
    assert f.flush() is None
    assert_raises(ValueError, getattr, f, "closed")
    with assert_raises(ValueError) as cm:
        f.write(b"not text")
    assert str(cm.exception) == "I/O operation on uninitialized object"
    f.__init__("hi")
    assert f.getvalue() == "hi"
    assert f.line_buffering is False
    with assert_raises(TypeError) as cm:
        f.write(None)
    assert str(cm.exception) == "string argument expected, got 'NoneType'"
    f.close()
    assert f.closed
    with assert_raises(TypeError) as cm:
        f.write(b"not text")
    assert str(cm.exception) == "string argument expected, got 'bytes'"
    assert_raises(ValueError, f.write, "")
    assert f.flush() is None
    assert_raises(ValueError, getattr, f, "line_buffering")

    raw = StringIO.__new__(StringIO)
    raw.__setstate__(("saved", None, 2, None))
    assert raw.getvalue() == "saved"
    assert raw.tell() == 2


if __name__ == "__main__":
    test_01()
    test_02()
    test_03()
    test_04()
    test_05()
    test_06()
    test_07()
    test_uninitialized_stringio()
