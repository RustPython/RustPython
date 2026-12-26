# Architecture

This document contains a high-level architectural overview of RustPython, thus it's very well-suited to get to know [the codebase][1].

RustPython is an Open Source (MIT-licensed) Python 3 interpreter written in Rust, available as both a library and a shell environment. Using Rust to implement the Python interpreter enables Python to be used as a programming language for Rust applications. Moreover, it allows Python to be immediately compiled in the browser using WebAssembly, meaning that anyone could easily run their Python code in the browser. For a more detailed introduction to RustPython, have a look at [this blog post][2].

RustPython consists of several components which are described in the section below. Take a look at [this video][3] for a brief walk-through of the components of RustPython. For a more elaborate introduction to one of these components, the parser, see [this blog post][4] for more information.

Have a look at these websites for a demo of RustPython running in the browser using WebAssembly:

- [The demo page.][5]
- [The RustPython Notebook, a toy notebook inspired by the Iodide project.][6]

If, after reading this, you want to contribute to RustPython, take a look at these sources to get to know how and where to start:

- [RustPython Development Guide and Tips][7]
- [How to contribute to RustPython using CPython's unit tests][8]

## Bird's eye view

A high-level overview of the workings of RustPython is visible in the figure below, showing how Python source files are interpreted.

```mermaid
flowchart TB
  SourceCode["🐍 Source code"]

  subgraph Interpreter["RustPython Interpreter"]
    direction TB

    subgraph Parser["Parser"]
        ParserBox["• Tokenize source code<br/>• Validate tokens<br/>• Create AST"]
    end

    AST[["AST"]]

    subgraph Compiler["Compiler"]
        CompilerBox["• Converts AST to bytecode"]
    end

    Bytecode[["Bytecode"]]

    subgraph VM["VM"]
        VMBox["• Executes bytecode given input"]
    end

    Parser --> AST
    AST --> Compiler
    Compiler --> Bytecode
    Bytecode --> VM
  end

  SourceCode -------> Interpreter

  Input[["Input"]]
  Output["Code gets executed"]

  Input --> VM
  VM --> Output
```

Main architecture of RustPython.

The RustPython interpreter can be decoupled into three distinct components: the parser, compiler and VM.

1. The parser is responsible for converting the source code into tokens, and deriving an Abstract Syntax Tree (AST) from it.
2. The compiler converts the generated AST to bytecode.
3. The VM then executes the bytecode given user supplied input parameters and returns its result.

## Entry points

The main entry point of RustPython is located in `src/main.rs` and simply forwards a call to `run`, located in [`src/lib.rs`][9]. This method will call the compiler, which in turn will call the parser, and pass the compiled bytecode to the VM.

For each of the three components, the entry point is as follows:

- Parser: The Parser is located in a separate project, [ruff_python_parser][10]. See the documentation there for more information.
- Compiler: `compile`, located in [`crates/vm/src/vm/compile.rs`][11], this eventually forwards a call to [`compiler::compile`][12].
- VM: `run_code_obj`, located in [`crates/vm/src/vm/mod.rs`][13]. This creates a new frame in which the bytecode is executed.

## Embedded file I/O

The `rustpython-vm` feature `host_io` enables `_io.FileIO` and file-descriptor
and path conversion without the `os`, signal, subprocess or ctypes modules.
`host_env` includes `host_io`.

On native targets, `host_env` keeps direct host file descriptors and paths.
With `host_io` but without `host_env`, each interpreter instead owns a
`rustpython-wasi-host::Table`. The default table is empty: paths and numeric
file descriptors, including 0, 1 and 2, provide no ambient access. Configure
explicit preopens with `Table::with_preopens`, optionally lend owned or duplicated
stdio files with `Table::lend_stdio`, then pass the table to
`Interpreter::builder(settings).host_io(table).build()`. The `stdio` feature
initializes Python standard streams only for explicitly lent descriptors.
Subinterpreters start with empty tables rather than inheriting their parent's
grants.

Native file objects retain their table owner, including across reinitialization
and finalization. Numeric arguments and custom opener results refer to that
table, not process descriptors. Operations pin a resource before releasing the
table lock, so blocking I/O does not lock unrelated files. Closing a table entry
revokes subsequent lookups, even if the slot is reused; an operation that
already pinned its resource can finish.

Virtual native paths are matched by normalized components against the longest
matching preopen. Parent components are rejected rather than resolved across
symlinks, and an empty filename is not a mount lookup.

This mode shares WASI UTF-8 path and capability semantics, not every native
filesystem behavior: non-UTF-8 paths are rejected, `isatty()` is false, and lent
stdin/stdout/stderr grant read/write rights rather than unrestricted descriptor
rights. WASI errors are translated to native symbolic errors, with capability
denial represented by `EACCES`. Python I/O fallback diagnostics use the explicitly
lent stderr, and are discarded if none was lent; GC debug diagnostics follow the
same lent-stderr rule. This is an I/O authority boundary, not whole-process
isolation from CPU/memory exhaustion, trusted native extensions, host Rust APIs,
or host panic/logging hooks.

On `wasm32-unknown-unknown`,
`host_io` makes the guest import a subset of WASI preview1
(`wasi_snapshot_preview1`: fd read/write/seek/close/sync/filestat_set_size/fdstat_get,
prestat, path_open). Paths resolve through host preopens and the host decides
access. `wasm32-wasip1` builds use the standard WASI libc path instead. This
does not provide stdio, `os`, or a `-m test` runner on wasm32-unknown.

## Components

Here we give a brief overview of each component and its function. For more details for the separate crates please take a look at their respective READMEs.

### Compiler

This component, implemented as the `rustpython-compiler` package, is responsible for translating a Python source file into its equivalent bytecode representation. As an example, the following Python file:

```python
def f(x):
    return x + 1
```

Is compiled to the following bytecode:

```python
  2           0 LoadFast             (0, x)
              1 LoadConst            (1)
              2 BinaryOperation      (Add)
              3 ReturnValue
```

Note that bytecode is subject to change, and is _not_ a stable interface.

#### Parser

The Parser is the main sub-component of the compiler. All the functionality required for parsing Python sourcecode to an abstract syntax tree (AST) is implemented here:generator.

1. Lexical Analysis
2. Parsing

The functionality for parsing resides in the ruff_python_parser project in the astral-sh/ruff repository. See the documentation there for more information.

### VM

The Virtual Machine (VM) is responsible for executing the bytecode generated by the compiler. It is implemented in the `rustpython-vm` package. The VM is currently implemented as a stack machine, meaning that it uses a stack to store intermediate results. In the `rustpython-vm` package, additional sub-components are present, for example:

- builtins: the built in objects of Python, such as `int` and `str`.
- stdlib: parts of the standard library that contains built-in modules needed for the VM to function, such as `sys`.

## Additional packages

### common

The `rustpython-common` package contains functionality that is not directly coupled to one of the other RustPython packages. For example, the [`float_ops.rs`][14] file contains operations on floating point numbers
which could be used by other projects if needed.

### derive and derive-impl

Rust language extensions and macros specific to RustPython. Here we can find the definition of `PyModule` and `PyClass` along with useful macros like `py_compile!`.

### jit

This folder contains a _very_ experimental JIT implementation.

### stdlib

Part of the Python standard library that's implemented in Rust. The modules that live here are ones that aren't needed for the VM to function, but are useful for the user. For example, the `random` module is implemented here.

### Lib

Python side of the standard library, copied over (with care) from CPython sourcecode.

#### Lib/test

CPython test suite, which can be used to compare with CPython in terms of conformance.
Many of these files have been modified to fit with the current state of RustPython (when they were added), in one of three ways:

- The test has been commented out completely if the parser could not create a valid code object. If a file is unable to be parsed
  the test suite would not be able to run at all.
- A test has been marked as `unittest.skip("TODO: RustPython <reason>")` if it led to a crash of RustPython. Adding a reason
  is useful to know why the test was skipped but not mandatory.
- A test has been marked as `unittest.expectedFailure` with a `TODO: RustPython <reason>` comment left on top of the decorator. This decorator is used if the test can run but the result differs from what is expected.

Note: This is a recommended route to starting with contributing. To get started please take a look [this blog post][15].

### src

The RustPython executable/REPL (Read-Eval-Print-Loop) is implemented here, which is the interface through which users come in contact with library.
Some things to note:

- The CLI is defined in the [`run` function of `src/lib.rs`][16].
- The interface and helper for the REPL are defined in this package, but the actual REPL can be found in `crates/vm/src/readline.rs`

### WASM

Crate for WebAssembly build, which compiles the RustPython package to a format that can be run on any modern browser.

### extra_tests

Integration and snippets that test for additional edge-cases, implementation specific functionality and bug report snippets.

[1]: https://github.com/RustPython/RustPython
[2]: https://web.archive.org/web/20240723122357/https://2021.desosa.nl/projects/rustpython/posts/vision/
[3]: https://www.youtube.com/watch?v=nJDY9ASuiLc&t=213s
[4]: https://rustpython.github.io/2020/04/02/thing-explainer-parser.html
[5]: https://rustpython.github.io/demo/
[6]: https://rustpython.github.io/demo/notebook/
[7]: https://github.com/RustPython/RustPython/blob/main/DEVELOPMENT.md
[8]: https://rustpython.github.io/guideline/2020/04/04/how-to-contribute-by-cpython-unittest.html
[9]: https://github.com/RustPython/RustPython/blob/d36a2cffdef2218f3264cef9145a1f781d474ea3/src/lib.rs#L72
[10]: https://github.com/astral-sh/ruff/tree/2bffef59665ce7d2630dfd72ee99846663660db8/crates/ruff_python_parser
[11]: https://github.com/RustPython/RustPython/blob/d36a2cffdef2218f3264cef9145a1f781d474ea3/crates/vm/src/vm/compile.rs#L10
[12]: https://github.com/RustPython/RustPython/blob/d36a2cffdef2218f3264cef9145a1f781d474ea3/crates/vm/src/vm/compile.rs#L26
[13]: https://github.com/RustPython/RustPython/blob/d36a2cffdef2218f3264cef9145a1f781d474ea3/crates/vm/src/vm/mod.rs#L433
[14]: https://github.com/RustPython/RustPython/blob/d36a2cffdef2218f3264cef9145a1f781d474ea3/crates/common/src/float_ops.rs
[15]: https://rustpython.github.io/guideline/2020/04/04/how-to-contribute-by-cpython-unittest.html
[16]: https://github.com/RustPython/RustPython/blob/d36a2cffdef2218f3264cef9145a1f781d474ea3/src/lib.rs#L72
