use rustpython_vm as vm;
use std::process::ExitCode;

fn main() -> ExitCode {
    let exit_code = vm::Interpreter::without_stdlib(Default::default()).run(|vm| {
        let scope = vm.new_scope_with_builtins();
        let source = r#"print("Hello World!")"#;
        let code_obj = vm
            .compile(source, vm::compiler::Mode::Exec, "<embedded>")
            .map_err(|err| err.into_pyexception(vm, Some(source)))?;

        vm.run_code_obj(code_obj, scope)?;

        Ok(())
    });
    vm::host_env::os::exit_code(exit_code)
}
