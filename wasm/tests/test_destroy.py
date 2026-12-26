def run(wdriver, script):
    """Run `script`, which collects events in `log`, and return the log.

    A panic is an error in JS, which fails the test.
    """
    return wdriver.execute_script(
        """
const log = [];
const push = (event) => { log.push(event); };
const start = (code, id = "vm") => {
    const vm = rp.vmStore.init(id);
    vm.setStderr((text) => { log.push("stderr: " + text); });
    vm.addToScope("log", push);
    vm.exec(code);
    return vm;
};
"""
        + script
        + "\nreturn log;"
    )


def test_destroy_finalizes(wdriver):
    log = run(
        wdriver,
        """
const vm = start(`
import atexit

class Late:
    def __init__(self, name):
        self.name = name

    def __del__(self, log=log):
        log("del " + self.name)

class Cycle:
    late = Late("class")

late = Late("global")
atexit.register(log, "atexit")
`);
vm.destroy();
log.push("destroyed");
log.push(vm.valid());
log.push(rp.vmStore.ids().includes("vm"));
""",
    )
    assert log[-3:] == ["destroyed", False, False]
    assert sorted(log[:-3]) == ["atexit", "del class", "del global"]


def test_destroy_in_callback(wdriver):
    # The VM is finalized once the code that it runs has returned.
    log = run(
        wdriver,
        """
const vm = rp.vmStore.init("vm");
vm.addToScope("log", push);
vm.addToScope("destroy", () => { vm.destroy(); log.push("destroy returned"); });
vm.exec(`
import atexit
atexit.register(log, "atexit")
destroy()
log("still running")
`);
log.push("exec returned");
log.push(vm.valid());
""",
    )
    assert log == [
        "destroy returned",
        "still running",
        "atexit",
        "exec returned",
        False,
    ]


def test_destroy_in_nested_callback(wdriver):
    log = run(
        wdriver,
        """
const vm = rp.vmStore.init("vm");
vm.addToScope("log", push);
vm.addToScope("destroy", () => vm.destroy());
vm.addToScope("call", (f) => { f(); log.push("callback returned"); });
vm.exec(`
import atexit
atexit.register(log, "atexit")
def callback():
    destroy()
    log("callback")
call(callback)
log("still running")
`);
""",
    )
    assert log == ["callback", "callback returned", "still running", "atexit"]


def test_destroy_again_in_atexit(wdriver):
    log = run(
        wdriver,
        """
const vm = rp.vmStore.init("vm");
vm.addToScope("log", push);
vm.addToScope("destroy", () => {
    rp.vmStore.destroy("vm");
    try {
        vm.destroy();
    } catch (e) {
        log.push(e.name);
    }
    // The id is free, and the new VM is another one.
    const other = rp.vmStore.init("vm");
    log.push(other.eval("1 + 1"));
});
vm.exec(`
import atexit
atexit.register(destroy)
`);
rp.vmStore.destroy("vm");
log.push(vm.valid());
rp.vmStore.destroy("vm");
log.push(vm.valid());
""",
    )
    assert log == ["TypeError", 2, True, False]


def test_js_functions_of_destroyed_vm(wdriver):
    # What needs a stored VM raises an exception while the VM is finalized.
    log = run(
        wdriver,
        """
let kept;
const vm = rp.vmStore.init("vm");
vm.addToScope("log", push);
vm.addToScope("keep", (f) => { kept = f; });
vm.addToScope("call", (f) => f());
vm.exec(`
import atexit
import _browser
from _window import window

def attempt(name, f):
    try:
        f()
    except Exception as e:
        log(name + ": " + type(e).__name__)
    else:
        log(name + ": no exception")

js_promise = _browser.fetch("/")

class Late:
    def __del__(self, attempt=attempt, frame=_browser.request_animation_frame):
        attempt("del", lambda: frame(print))

late = Late()

@atexit.register
def last():
    attempt("then", lambda: js_promise.then(print))
    attempt("frame", lambda: _browser.request_animation_frame(print))
    attempt("load", lambda: _browser.load_module("m", "/"))
    attempt("closure", lambda: window.new_closure(print))
    attempt("call", lambda: call(lambda: None))

keep(lambda: None)
`);
kept();
vm.destroy();
try {
    kept();
} catch (e) {
    log.push(e.name + " " + e.message.startsWith("Invalid VirtualMachine"));
}
""",
    )
    assert log == [
        "then: RuntimeError",
        "frame: RuntimeError",
        "load: RuntimeError",
        "closure: RuntimeError",
        "call: TypeError",
        "del: RuntimeError",
        "TypeError true",
    ]


def test_pending_callbacks_of_destroyed_vm(wdriver):
    # A promise or a frame that was requested before does not keep the VM alive.
    log = wdriver.execute_async_script(
        """
const done = arguments[arguments.length - 1];
const log = [];
// This script has its own `Promise`, which the VM does not recognize.
const { promise: pending, resolve } = window.eval("Promise.withResolvers()");
const vm = rp.vmStore.init("vm");
vm.addToScope("log", (event) => { log.push(event); });
vm.addToScope("pending", pending);
vm.exec(`
import atexit
import _browser
atexit.register(log, "atexit")
`);
const chained = vm.eval('pending.then(lambda value: log("then"))');
// Let the promise be polled first.
setTimeout(() => {
    vm.exec('_browser.request_animation_frame(lambda t: log("frame"))');
    vm.destroy();
    log.push("destroyed");
    resolve(1);
    chained.then(
        () => log.push("resolved"),
        (e) => log.push("rejected " + e.name),
    ).then(() => requestAnimationFrame(() => requestAnimationFrame(() => {
        log.push(window.__RUSTPYTHON_ERROR_MSG || "no panic");
        done(log);
    })));
}, 50);
"""
    )
    assert log == ["atexit", "destroyed", "rejected TypeError", "no panic"]
