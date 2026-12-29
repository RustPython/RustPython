import pytest

RUN_CODE_TEMPLATE = """
var output = "";
save_output = function(text) {{
	output += text
}};
var vm = window.rp.vmStore.init('test_vm');
vm.setStdout(save_output);
vm.exec('{}');
vm.destroy();
return output;
"""


@pytest.mark.parametrize(
    "script, output", [("print(5)", "5"), ("a=5;b=4;print(a+b)", "9")]
)
def test_demo(wdriver, script, output):
    script = RUN_CODE_TEMPLATE.format(script)
    script_output = wdriver.execute_script(script)
    assert script_output.strip() == output


@pytest.mark.parametrize("stream", ["stdout", "stderr"])
def test_stdstream_write(wdriver, stream):
    script = r"""
const stream = arguments[0];
const chunks = [];
const vm = window.rp.vmStore.init("test_stdstream");
try {
    vm[stream === "stdout" ? "setStdout" : "setStderr"](text => chunks.push(text));
    vm.exec("import sys\n"
        + "stream = sys." + stream + "\n"
        + "assert stream.write('a\\U0001f40d\\u0301') == 3\n"
        + "assert stream.write('') == 0\n"
        + "assert stream.write('\\ud800') == 1");
    const surrogate = chunks.pop();
    return [chunks, surrogate.length, surrogate.charCodeAt(0)];
} finally {
    vm.destroy();
}
"""
    assert wdriver.execute_script(script, stream) == [
        ["a\U0001f40d\u0301", ""],
        1,
        0xD800,
    ]


@pytest.mark.parametrize("stream", ["stdout", "stderr"])
def test_stdstream_replacement(wdriver, stream):
    script = r"""
const stream = arguments[0];
const other = stream === "stdout" ? "stderr" : "stdout";
const setter = name => name === "stdout" ? "setStdout" : "setStderr";
const first = [], last = [], separate = [];
const vm = window.rp.vmStore.init("test_stdstream_replacement");
try {
    vm[setter(other)](text => separate.push(text));
    vm[setter(stream)](text => first.push(text));
    vm.exec("import sys\nold_stream = sys." + stream);
    for (let i = 0; i < 8; i++) {
        const retired = [];
        vm[setter(stream)](text => retired.push(text));
        vm.exec("assert type(sys." + stream + ") is type(old_stream)");
        if (retired.length) {
            throw new Error("unexpected output while replacing stream");
        }
    }
    vm[setter(stream)](text => last.push(text));
    vm.exec("assert old_stream.write('old') == 3\n"
        + "assert sys." + stream + ".write('new') == 3\n"
        + "assert sys." + other + ".write('other') == 5");
    vm[setter(stream)](null);
    vm.exec("assert sys." + stream + ".write('disabled') == 8\n"
        + "assert sys." + stream + ".flush() is None");
    vm[setter(stream)](() => { throw new Error("broken collector"); });
    vm.exec("try:\n"
        + "    sys." + stream + ".write('failure')\n"
        + "except TypeError as exc:\n"
        + "    assert 'broken collector' in str(exc)\n"
        + "else:\n"
        + "    raise AssertionError('callback failure was lost')");
    return [first, last, separate];
} finally {
    vm.destroy();
}
"""
    assert wdriver.execute_script(script, stream) == [["old"], ["new"], ["other"]]
