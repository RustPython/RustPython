#![cfg(test)]
#![cfg(not(target_os = "wasi"))]

use core::{panic::AssertUnwindSafe, sync::atomic::Ordering};
use rustpython_vm::Interpreter;
use std::panic::catch_unwind;

// Other tests in the same process could register the main interpreter first.
#[test]
fn retry_after_panicking_init_hook() {
    // Keep the failed state alive as a worker started by the hook would.
    let mut retained = None;
    let failed = catch_unwind(AssertUnwindSafe(|| {
        Interpreter::with_init(Default::default(), |vm| {
            retained = Some(vm.state.clone());
            panic!("abort startup");
        })
    }));
    assert!(failed.is_err() && retained.is_some());

    let retry = Interpreter::builder(Default::default())
        .init_hook(|vm| {
            let _nested = Interpreter::without_stdlib(Default::default());
            let interps = vm.import("_interpreters", 0).unwrap();
            let main = vm.call_method(&interps, "get_main", ()).unwrap();
            let current = vm.call_method(&interps, "get_current", ()).unwrap();
            assert!(vm.bool_eq(&main, &current).unwrap());
            assert!(vm.state.ready.load(Ordering::Acquire));

            #[cfg(feature = "threading")]
            {
                let thread = vm.import("_thread", 0).unwrap();
                let worker = thread.get_attr("get_ident", vm).unwrap();
                let handle = vm
                    .call_method(&thread, "start_joinable_thread", (worker,))
                    .unwrap();
                vm.call_method(&handle, "join", ()).unwrap();
            }
        })
        .build();
    let _sub = retry.create_subinterpreter();
    assert!(retry.is_process_main());
}
