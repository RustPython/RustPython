// cspell:ignore pyperformance pyperf

use rustpython::{InterpreterBuilder, InterpreterBuilderExt};
use rustpython_vm::{Interpreter, Settings, VirtualMachine, compiler::Mode};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const BENCHMARKS_DIR: &str = "benches/pyperformance";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bench {
    pub(crate) name: String,
    pub(crate) dir: PathBuf,
    pub(crate) extra_opts: Vec<String>,
}

impl Bench {
    pub(crate) fn script(&self) -> PathBuf {
        self.dir.join("run_benchmark.py")
    }
}

fn read_metadata(path: &Path, dir: &Path) -> Bench {
    let table: toml::Table = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .parse()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let tool = &table["tool"]["pyperformance"];
    Bench {
        name: tool["name"].as_str().unwrap().to_owned(),
        dir: dir.to_owned(),
        extra_opts: tool
            .get("extra_opts")
            .and_then(|opts| opts.as_array())
            .into_iter()
            .flatten()
            .map(|opt| opt.as_str().unwrap().to_owned())
            .collect(),
    }
}

fn sorted_entries(dir: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| keep(path))
        .collect();
    paths.sort();
    paths
}

fn has_bm_prefix(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("bm_"))
}

/// Every benchmark and variant under `root`, in the order they are measured.
///
/// Each `bm_<name>/` directory contributes the entry described by its
/// `pyproject.toml` and one entry per variant file `bm_<variant>.toml` beside
/// it (pyperformance's `<local:name>` manifest entries).
pub(crate) fn discover(root: &Path) -> Vec<Bench> {
    let mut benches = Vec::new();
    for dir in sorted_entries(root, |p| p.is_dir() && has_bm_prefix(p)) {
        benches.push(read_metadata(&dir.join("pyproject.toml"), &dir));
        let variants = sorted_entries(&dir, |p| {
            p.is_file() && p.extension().is_some_and(|ext| ext == "toml") && has_bm_prefix(p)
        });
        benches.extend(variants.iter().map(|path| read_metadata(path, &dir)));
    }
    benches
}

pub(crate) fn interpreter_for(bench: &Bench) -> Interpreter {
    let mut settings = Settings::default();
    settings.path_list = vec![
        bench.dir.clone().into_os_string(),
        BENCHMARKS_DIR.into(),
        "Lib".into(),
    ];
    settings.write_bytecode = false;
    settings.user_site_directory = false;
    settings.hash_seed = Some(0);
    settings.argv = core::iter::once(OsString::from("run_benchmark.py"))
        .chain(bench.extra_opts.iter().map(OsString::from))
        .collect();
    InterpreterBuilder::new()
        .settings(settings)
        .init_stdlib()
        .build()
}

pub(crate) fn run_once(vm: &VirtualMachine, bench: &Bench, source: &str) {
    let script = bench.script();
    let script_path = script.to_str().unwrap();
    let code = vm.compile(source, Mode::Exec, script_path).unwrap();
    let scope = vm.new_scope_with_builtins();
    scope
        .globals
        .set_item("__name__", vm.ctx.new_str("__main__").into(), vm)
        .unwrap();
    // Some benchmarks locate their `data/` directory from `__file__`.
    scope
        .globals
        .set_item("__file__", vm.ctx.new_str(script_path).into(), vm)
        .unwrap();
    let res = vm.run_code_obj(code, scope);
    vm.unwrap_pyresult(res);
}
