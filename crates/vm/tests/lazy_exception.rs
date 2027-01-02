#![cfg(test)]

extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};
use rustpython_vm::{AsObject, Interpreter, builtins::PyBaseExceptionRef};

fn counted(vm: &rustpython_vm::VirtualMachine, built: &Arc<AtomicUsize>) -> PyBaseExceptionRef {
    let built = built.clone();
    vm.new_type_error(move || {
        built.fetch_add(1, Ordering::SeqCst);
        "message".to_owned()
    })
}

#[test]
fn type_checks_and_drops_build_nothing() {
    Interpreter::without_stdlib(Default::default()).enter(|vm| {
        let built = Arc::new(AtomicUsize::new(0));
        let exc = counted(vm, &built);
        assert!(exc.class().is(vm.ctx.exceptions.type_error));
        assert!(exc.fast_isinstance(vm.ctx.exceptions.exception_type));
        assert!(!exc.fast_isinstance(vm.ctx.exceptions.key_error));
        assert!(exc.is_unbuilt());
        drop(exc);
        assert_eq!(built.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn an_exception_is_built_once_and_keeps_its_identity() {
    Interpreter::without_stdlib(Default::default()).enter(|vm| {
        let built = Arc::new(AtomicUsize::new(0));
        let exc = counted(vm, &built);
        let clone = exc.clone();
        assert!(clone.as_object().is(exc.as_object()));
        let object = exc.into_object();
        assert!(clone.as_object().is(&object));
        assert_eq!(object.str(vm).unwrap().as_wtf8(), "message");
        assert_eq!(built.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn an_exception_can_be_built_after_the_vm_was_left() {
    let interp = Interpreter::without_stdlib(Default::default());
    let built = Arc::new(AtomicUsize::new(0));
    let exc = interp.enter(|vm| counted(vm, &built));
    assert!(exc.is_unbuilt());
    interp.enter(|vm| assert_eq!(exc.as_object().str(vm).unwrap().as_wtf8(), "message"));
    assert_eq!(built.load(Ordering::SeqCst), 1);
}

#[test]
fn an_owned_error_is_built_without_sharing_it() {
    Interpreter::without_stdlib(Default::default()).enter(|vm| {
        let built = Arc::new(AtomicUsize::new(0));
        let exc = counted(vm, &built).into_built(vm);
        assert_eq!(exc.as_object().str(vm).unwrap().as_wtf8(), "message");

        // Built through a borrow first: the same object comes out.
        let shared = counted(vm, &built);
        let object = shared.as_object().to_owned();
        assert!(shared.into_built(vm).as_object().is(&object));
        assert_eq!(built.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn a_built_exception_needs_no_vm_to_be_unwrapped() {
    let interp = Interpreter::without_stdlib(Default::default());
    let built = Arc::new(AtomicUsize::new(0));
    let exc = interp.enter(|vm| {
        let exc = counted(vm, &built);
        assert!(!exc.as_object().is(vm.ctx.none.as_object()));
        exc
    });
    assert!(!exc.is_unbuilt());
    let exc = exc.into_exact();
    interp.enter(|_| drop(exc));
    assert_eq!(built.load(Ordering::SeqCst), 1);
}

#[test]
fn errors_of_any_size_can_overlap() {
    Interpreter::without_stdlib(Default::default()).enter(|vm| {
        fn sized<const N: usize>(vm: &rustpython_vm::VirtualMachine) -> PyBaseExceptionRef {
            let text = [b'x'; N];
            vm.new_type_error(move || str::from_utf8(&text).unwrap().to_owned())
        }
        for _ in 0..3 {
            let errors = [
                sized::<1>(vm),
                sized::<1>(vm),
                sized::<40>(vm),
                sized::<400>(vm),
            ];
            let sizes = errors.map(|exc| {
                let exc = exc.into_built(vm);
                exc.as_object().str(vm).unwrap().as_wtf8().len()
            });
            assert_eq!(sizes, [1, 1, 40, 400]);
            // Freed without being built, large and small.
            drop([sized::<400>(vm), sized::<1>(vm), sized::<1>(vm)]);
        }
    });
}

#[cfg(feature = "threading")]
#[test]
fn an_unbuilt_error_can_be_dropped_on_another_thread() {
    Interpreter::without_stdlib(Default::default()).enter(|vm| {
        let built = Arc::new(AtomicUsize::new(0));
        let exc = counted(vm, &built);
        std::thread::scope(|s| {
            s.spawn(move || drop(exc)).join().unwrap();
        });
        assert_eq!(built.load(Ordering::SeqCst), 0);
        assert_eq!(Arc::strong_count(&built), 1);
    });
}

#[test]
fn a_text_message_builds_at_once() {
    Interpreter::without_stdlib(Default::default()).enter(|vm| {
        assert!(!vm.new_type_error("text").is_unbuilt());
        assert!(!vm.new_attribute_error("text").is_unbuilt());
        assert!(!vm.new_key_error(vm.ctx.none()).is_unbuilt());
        assert!(!vm.new_stop_iteration(None).is_unbuilt());
        assert!(vm.new_attribute_error(|| "text").is_unbuilt());
    });
}
