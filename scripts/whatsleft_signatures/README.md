# Signature parity census

Run the scanner manually with **CPython 3.15.2** and an existing
RustPython executable. This does not add or enable a CI job.

```sh
python -I scripts/whats_left.py --signature --json-output whats-left.json \
    --rustpython target/release/rustpython
python scripts/check_whatsleft_signatures.py whats-left.json --require-parity
python -I scripts/check_faulthandler_keywords.py target/release/rustpython
```

The JSON preserves the full scan and runtime context. The optional
`--require-parity` check fails on comparable raw `__text_signature__` or
`inspect.signature` mismatches. The separate `faulthandler` keyword probe
runs in child processes without raising signals and covers examples where
CPython exposes a raw signature that `inspect.signature` cannot parse.

For two module-bound native callables, changing only the first hidden
receiver between `$self` and `$module` is equivalent. Raw spellings remain
in the JSON, and inspected signatures are checked independently.

A green census means zero mismatches in the comparable set, not complete
coverage. Review missing imports, uncomparable bindings, inherited APIs,
and other coverage gaps before enabling any future CI enforcement. Do not
treat disappearing observations as fixes. The historical 3.15.0 baselines
are not inputs to the example above.
