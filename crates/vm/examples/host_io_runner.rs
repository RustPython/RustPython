//! Native capability-backend runner for the WASI FileIO contract tests.
//!
//! Built with `host_io` and without `host_env`, so FileIO uses the interpreter
//! table rather than ambient descriptors. CLI matches the wasm runtime's
//! `--dir` / `--ro-dir` / `-c` flags. The last expression's repr is printed to
//! stdout, matching the no-JS guest's `env.print` of `run_block_expr`.

use std::process::ExitCode;

// With host_env enabled (e.g. a workspace build), FileIO uses ambient
// descriptors and InterpreterBuilder has no capability table to configure.
#[cfg(native_host_io)]
mod native {
    use super::ExitCode;
    use rustpython_vm::{Interpreter, Settings};
    use rustpython_wasi_host::{Preopen, Table};
    use std::{
        ffi::{OsStr, OsString},
        path::PathBuf,
    };

    const USAGE: &str =
        "usage: host_io_runner [--dir HOST[::GUEST]]... [--ro-dir HOST[::GUEST]]... -c CODE";

    fn parse_dir_spec(value: OsString) -> (PathBuf, Vec<u8>) {
        let bytes = value.as_encoded_bytes();
        match bytes.windows(2).position(|pair| pair == b"::") {
            Some(index) => {
                // SAFETY: `::` is ASCII, so both sides remain valid os-encoded bytes.
                let host = unsafe { OsStr::from_encoded_bytes_unchecked(&bytes[..index]) };
                let guest = &bytes[index + 2..];
                let guest = if guest.is_empty() {
                    b"/".to_vec()
                } else {
                    guest.to_vec()
                };
                (PathBuf::from(host), guest)
            }
            None => (PathBuf::from(value), b"/".to_vec()),
        }
    }

    pub(super) fn run() -> Result<ExitCode, Box<dyn core::error::Error>> {
        let mut args = std::env::args_os().skip(1);
        let mut source_arg = args.next().ok_or(USAGE)?;
        let mut preopens = Vec::new();
        loop {
            let write = if source_arg == "--dir" {
                true
            } else if source_arg == "--ro-dir" {
                false
            } else {
                break;
            };
            let value = args.next().ok_or(USAGE)?;
            let (host, guest) = parse_dir_spec(value);
            preopens.push(Preopen { host, guest, write });
            source_arg = args.next().ok_or(USAGE)?;
        }
        let source = if source_arg == "-c" {
            args.next()
                .ok_or(USAGE)?
                .into_string()
                .map_err(|_| "-c source is not valid UTF-8")?
        } else {
            return Err(USAGE.into());
        };
        if args.next().is_some() {
            return Err(USAGE.into());
        }

        let table = Table::with_preopens(preopens)?;
        let interpreter = Interpreter::builder(Settings::default())
            .host_io(table)
            .build();
        Ok(interpreter.enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            match vm
                .run_block_expr(scope, &source)
                .and_then(|value| value.repr_utf8(vm))
            {
                Ok(value) => {
                    println!("{}", value.as_str());
                    ExitCode::SUCCESS
                }
                Err(exc) => {
                    let mut message = String::new();
                    let _ = vm.write_exception(&mut message, &exc);
                    print!("{message}");
                    ExitCode::from(1)
                }
            }
        }))
    }
}

#[cfg(native_host_io)]
fn main() -> ExitCode {
    match native::run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}

#[cfg(not(native_host_io))]
fn main() -> ExitCode {
    eprintln!("host_io_runner requires rustpython-vm with host_io and without host_env");
    ExitCode::from(2)
}
