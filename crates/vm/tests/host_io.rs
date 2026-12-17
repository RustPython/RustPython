//! Embedding feature coverage, separate from the Python test_io behavior suite.
#![cfg(all(feature = "host_io", feature = "compiler", not(target_arch = "wasm32")))]

#[cfg(test)]
mod tests {
    use rustpython_vm::Interpreter;
    #[cfg(unix)]
    use std::{
        io::Write,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };

    #[cfg(unix)]
    fn pipe() -> (OwnedFd, std::fs::File) {
        let mut fds = [-1; 2];
        // SAFETY: pipe writes two descriptors to the supplied array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: a successful pipe call transfers ownership of both descriptors.
        unsafe {
            (
                OwnedFd::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        }
    }

    #[test]
    #[cfg(unix)]
    fn fileio_available_without_other_host_modules() {
        let (reader, mut writer) = pipe();
        writer.write_all(b"host pipe").unwrap();
        drop(writer);
        let builder = Interpreter::builder(Default::default());
        #[cfg(native_host_io)]
        let builder = {
            let mut table = rustpython_wasi_host::Table::default();
            table
                .lend_stdio(
                    rustpython_wasi_host::Stdio::In,
                    std::fs::File::from(reader.try_clone().unwrap()),
                )
                .unwrap();
            builder.host_io(table)
        };
        builder.build().enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            scope
                .globals
                .set_item(
                    "read_fd",
                    vm.ctx
                        .new_int(if cfg!(native_host_io) {
                            0
                        } else {
                            reader.as_raw_fd()
                        })
                        .into(),
                    vm,
                )
                .unwrap();
            scope
                .globals
                .set_item(
                    "full_host",
                    vm.ctx.new_bool(cfg!(feature = "host_env")).into(),
                    vm,
                )
                .unwrap();
            let source = r#"
import _io, sys
if not full_host:
    assert 'posix' not in sys.builtin_module_names
    assert '_ctypes' not in sys.builtin_module_names
with _io.FileIO(read_fd, 'rb', closefd=False) as raw:
    assert not raw.seekable()
    with _io.BufferedReader(raw) as buffered:
        data = bytearray(9)
        assert buffered.readinto(data) == 9
        assert data == b'host pipe'
        assert buffered.read() == b''
assert raw.closed
"#;
            if let Err(error) = vm.run_block_expr(scope, source) {
                let mut message = String::new();
                vm.write_exception(&mut message, &error).unwrap();
                panic!("{message}");
            }
        });
        // The embedding host still owns the descriptor after Python closes its wrapper.
        assert!(unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFD) } >= 0);
    }

    #[test]
    #[cfg(unix)]
    fn fileio_preserves_nonblocking_descriptor_result() {
        let (reader, _writer) = pipe();
        // SAFETY: reader owns a valid descriptor; F_SETFL takes integer flags.
        assert_eq!(
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        let builder = Interpreter::builder(Default::default());
        #[cfg(native_host_io)]
        let builder = {
            let mut table = rustpython_wasi_host::Table::default();
            table
                .lend_stdio(
                    rustpython_wasi_host::Stdio::In,
                    std::fs::File::from(reader.try_clone().unwrap()),
                )
                .unwrap();
            builder.host_io(table)
        };
        builder.build().enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            scope
                .globals
                .set_item(
                    "read_fd",
                    vm.ctx
                        .new_int(if cfg!(native_host_io) {
                            0
                        } else {
                            reader.as_raw_fd()
                        })
                        .into(),
                    vm,
                )
                .unwrap();
            if let Err(error) = vm.run_block_expr(
                scope,
                r#"
import _io
with _io.FileIO(read_fd, 'rb', closefd=False) as raw:
    assert raw.read(1) is None
    assert raw.readinto(bytearray(1)) is None
"#,
            ) {
                let mut message = String::new();
                vm.write_exception(&mut message, &error).unwrap();
                panic!("{message}");
            }
        });
    }

    #[test]
    fn fileio_path_open_truncate_and_filename_error() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = rustpython_host_env::os::temp_dir().join(format!(
            "rustpython-host-io-{}-{unique}",
            rustpython_host_env::os::process_id()
        ));
        rustpython_host_env::fs::create_dir_all(&directory).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let filename = directory.join("data.bin");
        let missing = directory.join("missing.bin");
        let builder = Interpreter::builder(Default::default());
        #[cfg(native_host_io)]
        let builder = builder.host_io(
            rustpython_wasi_host::Table::with_preopens([
                rustpython_wasi_host::Preopen {
                    host: directory.clone(),
                    guest: b"/".to_vec(),
                    write: false,
                },
                rustpython_wasi_host::Preopen {
                    host: directory,
                    guest: b"hostio".to_vec(),
                    write: true,
                },
            ])
            .unwrap(),
        );
        builder.build().enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            scope
                .globals
                .set_item(
                    "filename",
                    vm.ctx
                        .new_str(if cfg!(native_host_io) {
                            "/hostio/data.bin"
                        } else {
                            filename.to_str().unwrap()
                        })
                        .into(),
                    vm,
                )
                .unwrap();
            scope
                .globals
                .set_item(
                    "missing",
                    vm.ctx
                        .new_str(if cfg!(native_host_io) {
                            "/hostio/missing.bin"
                        } else {
                            missing.to_str().unwrap()
                        })
                        .into(),
                    vm,
                )
                .unwrap();
            if let Err(error) = vm.run_block_expr(
                scope,
                r#"
import _io
with _io.FileIO(filename, 'w+b') as file:
    assert file.write(b'abcdef') == 6
    assert file.tell() == 6
    assert file.truncate(3) == 3
    assert file.seek(0) == 0
    assert file.read() == b'abc'
try:
    _io.FileIO(missing, 'rb')
except FileNotFoundError as error:
    assert error.filename == missing
else:
    raise AssertionError('missing file unexpectedly opened')
try:
    _io.FileIO('', 'rb')
except FileNotFoundError as error:
    assert error.filename == ''
else:
    raise AssertionError('empty filename unexpectedly opened')
"#,
            ) {
                let mut message = String::new();
                vm.write_exception(&mut message, &error).unwrap();
                panic!("{message}");
            }
        });
        assert_eq!(rustpython_host_env::fs::read(filename).unwrap(), b"abc");
    }
}

#[cfg(test)]
#[cfg(native_host_io)]
mod capabilities {
    use rustpython_vm::Interpreter;
    fn run(interp: &Interpreter, source: &str) {
        interp.enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            if let Err(error) = vm.run_block_expr(scope, source) {
                let mut text = String::new();
                vm.write_exception(&mut text, &error).unwrap();
                panic!("{text}");
            }
        });
    }
    #[test]
    fn empty_table_denies_ambient_access() {
        run(
            &Interpreter::without_stdlib(Default::default()),
            r#"
import _io, sys
assert sys.stdin is None and sys.stdout is None and sys.stderr is None
assert not hasattr(sys, '_baserepl')
for fd in (0, 1, 2, 3, 100):
    for closefd in (True, False):
        try:
            _io.FileIO(fd, 'rb', closefd=closefd)
        except OSError as e:
            assert e.errno == 9
        else:
            raise AssertionError('ambient descriptor accepted')
try:
    _io.FileIO('/denied/input', 'rb')
except FileNotFoundError:
    pass
else:
    raise AssertionError('ambient path accepted')
try:
    _io.FileIO('ignored', 'rb', opener=lambda path, flags: 0)
except OSError as e:
    assert e.errno == 9
else:
    raise AssertionError('opener escaped table')
del sys.stderr
sys.__excepthook__(RuntimeError, RuntimeError('must not reach ambient stderr'), None)
"#,
        );
    }
    #[test]
    fn input_uses_guest_streams() {
        run(
            &Interpreter::without_stdlib(Default::default()),
            r#"
import sys
class Stream:
    encoding = 'utf-8'
    errors = 'strict'
    def __init__(self, fd): self.fd = fd
    def fileno(self): return self.fd
    def write(self, value): return len(value)
    def flush(self): pass
    def readline(self): return 'guest input\n'
sys.stdin = Stream(0)
sys.stdout = Stream(1)
sys.stderr = Stream(2)
assert input() == 'guest input'
"#,
        );
    }
    #[test]
    fn grants_reentry_and_interpreter_isolation() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = rustpython_host_env::os::temp_dir().join(format!("native-host-io-{unique}"));
        rustpython_host_env::fs::create_dir_all(&path).unwrap();
        {
            use std::io::Write;
            rustpython_host_env::fs::create(path.join("input"))
                .unwrap()
                .write_all(b"capability")
                .unwrap();
        }
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        let diagnostics = path.join("diagnostics");
        let mut table =
            rustpython_wasi_host::Table::with_preopens([rustpython_wasi_host::Preopen {
                host: path,
                guest: b"/allowed".to_vec(),
                write: true,
            }])
            .unwrap();
        table
            .lend_stdio(
                rustpython_wasi_host::Stdio::Err,
                rustpython_host_env::fs::create(&diagnostics).unwrap(),
            )
            .unwrap();
        let interp = Interpreter::builder(Default::default())
            .host_io(table)
            .build();
        run(
            &interp,
            r#"
import _io
invalid = _io.FileIO.__new__(_io.FileIO)
try: invalid.__init__(4, 'rb')
except OSError as e: assert e.errno == 9
else: raise AssertionError('invalid table ID accepted')
assert invalid.closed
f = _io.FileIO('/allowed/input', 'rb')
invalid.close()
assert f.read(1) == b'c'
f.seek(0)

alias = _io.FileIO(f.fileno(), 'rb', closefd=False)
alias.close()
assert f.read(1) == b'c'
readonly = _io.FileIO(f.fileno(), 'wb', closefd=False)
try:
    readonly.write(b'x')
except PermissionError:
    pass
else:
    raise AssertionError('rights escalated')
readonly.close()
f.close()
writer = _io.FileIO('/allowed/truncate', 'w+b')
calls = []
class Length:
    def __index__(self):
        calls.append(1)
        return 3
assert writer.truncate(Length()) == 3
assert calls == [1]
calls.clear()
from errno import EINVAL
try:
    writer.seek(Length(), 3)
except OSError as e:
    assert e.errno == EINVAL
else:
    raise AssertionError('invalid whence accepted')
assert calls == [1]
writer.close()
calls.clear()
for operation in (writer.seek, writer.truncate):
    try:
        operation(Length())
    except ValueError:
        pass
    else:
        raise AssertionError('closed file accepted offset')
assert calls == []
obj = _io.FileIO.__new__(_io.FileIO)
keep = _io.FileIO('/allowed/input', 'rb')
seen = []
class Reentrant:
    def __index__(self):
        obj.__init__('/allowed/input', 'rb')
        seen.append(obj.fileno())
        return keep.fileno()
obj.__init__(Reentrant(), 'rb', closefd=False)
assert obj.read(1) == b'c'
try:
    _io.FileIO(seen[0], 'rb')
except OSError as e:
    assert e.errno == 9
else:
    raise AssertionError('old owned binding leaked')
obj.close()
assert keep.read(1) == b'a'
keep.close()
source = _io.FileIO('/allowed/input', 'rb')
same = _io.FileIO.__new__(_io.FileIO)
def same_opener(path, flags):
    same.__init__(source.fileno(), 'rb')
    return source.fileno()
same.__init__('ignored', 'rb', opener=same_opener)
assert same.read(1) == b'c'
same.close()
try: source.close()
except OSError as e: assert e.errno == 9
replacement = _io.FileIO('/allowed/input', 'rb')
displaced = _io.FileIO('/allowed/input', 'rb')
rebound = _io.FileIO.__new__(_io.FileIO)
def closed_opener(path, flags):
    rebound.__init__(displaced.fileno(), 'rb')
    displaced.close()
    return replacement.fileno()
rebound.__init__('ignored', 'rb', opener=closed_opener)
assert rebound.read(1) == b'c'
rebound.close()
try: replacement.close()
except OSError as e: assert e.errno == 9
import sys
del sys.stderr
sys.__excepthook__(RuntimeError, RuntimeError('explicit diagnostic grant'), None)
"#,
        );
        let diagnostic_output = rustpython_host_env::fs::read_to_string(diagnostics).unwrap();
        assert!(diagnostic_output.contains("explicit diagnostic grant"));
        assert!(diagnostic_output.contains("lost sys.stderr"));
        let child = interp.create_subinterpreter();
        for separate in [&child, &Interpreter::without_stdlib(Default::default())] {
            run(
                separate,
                r#"
import _io
try: _io.FileIO('/allowed/input', 'rb')
except FileNotFoundError: pass
else: raise AssertionError('interpreter inherited grants')
"#,
            );
        }
    }
    #[test]
    #[cfg(all(unix, feature = "threading"))]
    fn blocked_read_releases_table_lock() {
        use std::{io::Write, os::fd::FromRawFd, sync::mpsc, time::Duration};
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: the successful pipe transfers ownership of both descriptors.
        let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let mut writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let output = rustpython_host_env::fs::create("/dev/null").unwrap();
        let mut table = rustpython_wasi_host::Table::default();
        table
            .lend_stdio(rustpython_wasi_host::Stdio::In, reader)
            .unwrap();
        table
            .lend_stdio(rustpython_wasi_host::Stdio::Out, output)
            .unwrap();
        let interp = Interpreter::builder(Default::default())
            .host_io(table)
            .build();
        let reader_vm = interp.new_thread();
        let writer_vm = interp.new_thread();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let read = std::thread::spawn(move || {
            reader_vm.run(|vm| {
                ready_tx.send(()).unwrap();
                let scope = vm.new_scope_with_builtins();
                assert!(
                    vm.run_block_expr(
                        scope,
                        "import _io; assert _io.FileIO(0, 'rb', closefd=False).read(1) == b'x'"
                    )
                    .is_ok()
                );
            })
        });
        ready_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let write = std::thread::spawn(move || {
            writer_vm.run(|vm| {
                let scope = vm.new_scope_with_builtins();
                let ok = vm
                    .run_block_expr(
                        scope,
                        "import _io; assert _io.FileIO(1, 'wb', closefd=False).write(b'y') == 1",
                    )
                    .is_ok();
                done_tx.send(ok).unwrap();
            })
        });
        let completed = done_rx.recv_timeout(Duration::from_secs(2));
        // Release the read even if the lock assertion fails, so the test cannot hang.
        writer.write_all(b"x").unwrap();
        drop(writer);
        read.join().unwrap();
        write.join().unwrap();
        assert!(completed.unwrap());
    }

    // GC state and debug flags are process-wide, so GC tests must not overlap.
    static GC_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const GC_DEBUG_SOURCE: &str = r#"
import gc
gc.disable()
gc.set_debug(gc.DEBUG_STATS | gc.DEBUG_COLLECTABLE)
class GcHostIoProbe:
    pass
left = GcHostIoProbe()
right = GcHostIoProbe()
left.peer = right
right.peer = left
del left, right
assert gc.collect() >= 2
gc.set_debug(0)
"#;

    #[test]
    fn gc_debug_writes_to_granted_stderr() {
        let _gc = GC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            rustpython_host_env::os::temp_dir().join(format!("native-host-io-gc-stderr-{unique}"));
        rustpython_host_env::fs::create_dir_all(&path).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        let diagnostics = path.join("diagnostics");
        let mut table = rustpython_wasi_host::Table::default();
        table
            .lend_stdio(
                rustpython_wasi_host::Stdio::Err,
                rustpython_host_env::fs::create(&diagnostics).unwrap(),
            )
            .unwrap();
        let interp = Interpreter::builder(Default::default())
            .host_io(table)
            .build();
        run(&interp, GC_DEBUG_SOURCE);
        let diagnostic_output = rustpython_host_env::fs::read_to_string(diagnostics).unwrap();
        assert!(
            diagnostic_output.contains("gc: collecting"),
            "{diagnostic_output}"
        );
        assert!(
            diagnostic_output.contains("gc: collectable <GcHostIoProbe"),
            "{diagnostic_output}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn gc_debug_without_stderr_grant_skips_process_stderr() {
        let _gc = GC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::io::{Read, Write};
        use std::os::fd::FromRawFd;

        let mut fds = [-1; 2];
        // SAFETY: pipe writes two descriptors to the supplied array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: STDERR_FILENO is a live descriptor in this process.
        let old = unsafe { libc::dup(libc::STDERR_FILENO) };
        assert!(old >= 0);
        assert_eq!(
            // SAFETY: fds[1] is the pipe write end; STDERR_FILENO is replaced for this test.
            unsafe { libc::dup2(fds[1], libc::STDERR_FILENO) },
            libc::STDERR_FILENO
        );
        unsafe { libc::close(fds[1]) };
        struct Restore(i32);
        impl Drop for Restore {
            fn drop(&mut self) {
                // SAFETY: self.0 is the descriptor dup'd from stderr at install.
                unsafe {
                    libc::dup2(self.0, libc::STDERR_FILENO);
                    libc::close(self.0);
                }
            }
        }
        // SAFETY: a successful pipe call transfers ownership of the read end.
        let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let restore = Restore(old);
        run(
            &Interpreter::without_stdlib(Default::default()),
            GC_DEBUG_SOURCE,
        );
        let _ = std::io::stderr().flush();
        drop(restore);
        let mut captured = Vec::new();
        reader.read_to_end(&mut captured).unwrap();
        let captured = String::from_utf8_lossy(&captured);
        assert!(
            !captured.contains("gc:"),
            "gc debug reached process stderr: {captured}"
        );
        assert!(
            !captured.contains("GcHostIoProbe"),
            "gc debug reached process stderr: {captured}"
        );
    }

    #[test]
    fn fileio_cannot_drop_preopen_directory() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let host =
            rustpython_host_env::os::temp_dir().join(format!("native-host-io-preopen-{unique}"));
        let safe = host.join("safe");
        rustpython_host_env::fs::create_dir_all(&safe).unwrap();
        let protected = safe.join("file");
        {
            use std::io::Write;
            rustpython_host_env::fs::create(&protected)
                .unwrap()
                .write_all(b"keep")
                .unwrap();
        }
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(host.clone());
        let table = rustpython_wasi_host::Table::with_preopens([
            rustpython_wasi_host::Preopen {
                host,
                guest: b"/".to_vec(),
                write: true,
            },
            rustpython_wasi_host::Preopen {
                host: safe,
                guest: b"/safe".to_vec(),
                write: false,
            },
        ])
        .unwrap();
        let interp = Interpreter::builder(Default::default())
            .host_io(table)
            .build();
        run(
            &interp,
            r#"
import _io
f = _io.FileIO.__new__(_io.FileIO)
try:
    f.__init__('ignored', 'rb', opener=lambda *_: 4)
except IsADirectoryError:
    pass
else:
    raise AssertionError('opener preopen directory accepted')
f.close()
direct = _io.FileIO.__new__(_io.FileIO)
try:
    direct.__init__(4, 'rb')
except IsADirectoryError:
    pass
else:
    raise AssertionError('FileIO preopen directory accepted')
direct.close()
try:
    _io.FileIO('/safe/file', 'wb')
except PermissionError:
    pass
else:
    raise AssertionError('read-only preopen lost')
with _io.FileIO('/safe/file', 'rb') as reader:
    assert reader.read() == b'keep'
"#,
        );
        assert_eq!(rustpython_host_env::fs::read(protected).unwrap(), b"keep");
    }
}
