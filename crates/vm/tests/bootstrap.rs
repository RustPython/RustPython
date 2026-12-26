#![cfg(test)]
#![cfg(not(target_os = "wasi"))]

use rustpython_vm::Interpreter;

// The main ID is claimed once. Run in a separate process from other VM tests.
#[test]
fn retry_after_panicking_init_hook() {
    let failed = std::panic::catch_unwind(|| {
        Interpreter::with_init(Default::default(), |_| panic!("abort startup"))
    });
    assert!(failed.is_err());

    let retry = Interpreter::builder(Default::default())
        .init_hook(|vm| {
            let interps = vm.import("_interpreters", 0).unwrap();
            assert!(vm.call_method(&interps, "get_main", ()).is_err());

            #[cfg(feature = "threading")]
            {
                use rustpython_vm::AsObject;
                let thread = vm.import("_thread", 0).unwrap();
                let worker = thread.get_attr("get_ident", vm).unwrap();
                let args = (worker.clone(), vm.ctx.empty_tuple.clone());
                for result in [
                    vm.call_method(&thread, "start_new_thread", args),
                    vm.call_method(&thread, "start_joinable_thread", (worker,)),
                ] {
                    let err = result.unwrap_err();
                    assert!(err.fast_isinstance(vm.ctx.exceptions.runtime_error));
                }
            }
        })
        .build();
    assert!(retry.is_process_main());
}
