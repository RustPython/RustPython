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
