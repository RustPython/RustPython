//! GC debug output under native host_io. GC state is process-wide and any
//! interpreter's finalization collects every tracked cycle, so these tests
//! live in their own test binary, away from other interpreters.
#![cfg(all(feature = "host_io", feature = "compiler", not(target_arch = "wasm32")))]

#[cfg(test)]
#[cfg(native_host_io)]
mod gc_debug {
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

    // The two tests share process-wide GC debug flags, so they must not overlap.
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
}
