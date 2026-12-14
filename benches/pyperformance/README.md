# pyperformance benchmarks

<!-- cspell:ignore pyperformance pyperf -->

The `bm_*` directories are copied **unmodified** from
[python/pyperformance 1.14.0](https://github.com/python/pyperformance/tree/1.14.0/pyperformance/data-files/benchmarks)
by `scripts/vendor-pyperformance.py`, and `COPYING` is the upstream license. Do
not edit them: change the script's `BENCHMARKS` list and re-run it. CI fails
when they differ from the release.

`pyperf/` stands in for the `pyperf` package the benchmarks import: it calls
each benchmark body once and does no timing. `benches/pyperformance.rs` runs
every `run_benchmark.py` as `__main__` in its own interpreter, with the
variant's `extra_opts` (from `pyproject.toml` or a `bm_<variant>.toml`) in
`sys.argv`. Criterion measures the whole script, including compilation,
argument parsing and the workload's own setup and cleanup; only imports stay
cached across iterations. The timings track RustPython across revisions and
are not comparable with native pyperf runs.

```shell
cargo bench --bench pyperformance -- --test       # run each once
cargo bench --bench pyperformance -- pickle_dict  # measure one
```

## Which benchmarks are included

A benchmark is vendored when it needs only the standard library, passes under
RustPython, and one iteration takes under 10 seconds. That is 43 of the 73
upstream directories, 65 benchmarks counting variants. The rest:

| Benchmark | Reason |
|---|---|
| `asyncio_websockets`, `chameleon`, `coverage`, `crypto_pyaes`, `dask`, `django_template`, `docutils`, `dulwich_log`, `fastapi`, `genshi`, `html5lib`, `mako`, `networkx`, `sphinx`, `sqlalchemy_declarative`, `sqlalchemy_imperative`, `sqlglot_v2`, `sympy`, `tomli_loads`, `tornado_http`, `xdsl`, `yaml` | Need a third-party package. |
| `2to3`, `hg_startup`, `python_startup` | Measure process start-up; not meaningful in-process. |
| `concurrent_imap` | `multiprocessing.Pool` needs `sys.executable` and a real `__main__` module. |
| `sqlite_synth` | No `_sqlite3` in the default build. |
| `decimal_factorial` | `MemoryError` under RustPython. |
| `decimal_pi`, `bpe_tokeniser`, `asyncio_tcp_ssl` | 24 s, 13 s and 46 s per iteration. |
