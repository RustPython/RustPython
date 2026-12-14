//! Checks for the vendored pyperformance suite in `benches/pyperformance/`:
//! the Criterion target there has `harness = false`, so its support code is
//! tested from here.

// cspell:ignore pyperformance nqueens

#![allow(clippy::tests_outside_test_module)]

#[path = "../benches/pyperformance/support.rs"]
mod support;

use std::fs;
use std::path::Path;
use support::{BENCHMARKS_DIR, Bench, discover, interpreter_for, run_once};

fn all() -> Vec<Bench> {
    discover(Path::new(BENCHMARKS_DIR))
}

fn find(name: &str) -> Bench {
    all()
        .into_iter()
        .find(|b| b.name == name)
        .unwrap_or_else(|| panic!("no vendored benchmark named {name}"))
}

#[test]
fn pickle_directory_yields_base_and_variants() {
    let pickle_dir = Path::new(BENCHMARKS_DIR).join("bm_pickle");
    let names: Vec<String> = all()
        .into_iter()
        .filter(|b| b.dir == pickle_dir)
        .map(|b| b.name)
        .collect();
    assert_eq!(
        names,
        [
            "pickle",
            "pickle_dict",
            "pickle_list",
            "pickle_pure_python",
            "unpickle",
            "unpickle_list",
            "unpickle_pure_python",
        ]
    );
    assert_eq!(find("pickle").extra_opts, ["pickle"]);
    assert_eq!(find("unpickle_list").extra_opts, ["unpickle_list"]);
}

/// The shim, `sys.path`, `sys.argv` and `__file__` wiring end to end: a plain
/// benchmark and a variant that only exists through `extra_opts`.
#[test]
fn vendored_benchmarks_run_once() {
    for name in ["nqueens", "pickle_dict"] {
        let bench = find(name);
        let source = fs::read_to_string(bench.script()).unwrap();
        interpreter_for(&bench).enter(|vm| run_once(vm, &bench, &source));
    }
}
