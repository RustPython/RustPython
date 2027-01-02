#!/usr/bin/env -S python3 -I
# /// script
# requires-python = ">=3.15.0"
# ///

# This script generates Lib/snippets/whats_left_data.py with these variables defined:
# expected_methods - a dictionary mapping builtin objects to their methods
# cpymods - a dictionary mapping module names to their contents, including
#           the members of native classes as "Class.member"
# libdir - the location of RustPython's Lib/ directory.

#
# TODO: include this:
# which finds all modules it has available and
# creates a Python dictionary mapping module names to their contents, which is
# in turn used to generate a second Python script that also finds which modules
# it has available and compares that against the first dictionary we generated.
# We then run this second generated script with RustPython.

import argparse
import inspect
import json
import os
import platform
import re
import subprocess
import sys
import types
import warnings
from pydoc import ModuleScanner

if not sys.flags.isolated:
    print("running without -I option.")
    print("python -I scripts/whats_left.py")
    exit(1)

GENERATED_FILE = "extra_tests/not_impl.py"

implementation = platform.python_implementation()
if implementation != "CPython":
    sys.exit(f"whats_left.py must be run under CPython, got {implementation} instead")
if sys.version_info[:2] < (3, 15):
    sys.exit(
        f"whats_left.py must be run under CPython 3.15 or newer, got {implementation} {sys.version} instead. If you have uv, try `uv run python -I scripts/whats_left.py` to select a proper Python interpreter easier."
    )


def parse_args():
    parser = argparse.ArgumentParser(description="Process some integers.")
    parser.add_argument(
        "--signature",
        action="store_true",
        help="print functions whose signatures don't match CPython's",
    )
    parser.add_argument(
        "--doc",
        action="store_true",
        help="print elements whose __doc__ don't match CPython's",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="print output as JSON (instead of line by line)",
    )
    parser.add_argument(
        "--json-output",
        metavar="PATH",
        help="also write the complete comparison as JSON to PATH",
    )
    parser.add_argument(
        "--no-default-features",
        action="store_true",
        help="disable default features when building RustPython",
    )
    parser.add_argument(
        "--features",
        action="append",
        help="which features to enable when building RustPython (default: [])",
        default=[],
    )
    parser.add_argument(
        "--rustpython",
        help="use this RustPython executable instead of building one with cargo",
    )

    args = parser.parse_args()
    return args


args = parse_args()

# CPython specific modules (mostly consisting of templates/tests)
CPYTHON_SPECIFIC_MODS = {
    "xxmodule",
    "xxsubtype",
    "xxlimited",
    "_xxtestfuzz",
    "_testbuffer",
    "_testcapi",
    "_testimportmultiple",
    "_testinternalcapi",
    "_testmultiphase",
    "_testlimitedcapi",
}

IGNORED_MODULES = {"this", "antigravity"} | CPYTHON_SPECIFIC_MODS

# This records only the top-level names returned by the existing scanner.
# A truncated manifest is explicitly incomplete and must not certify coverage.
reference_discovery = {
    "names": [],
    "ignored": [],
    "scanner_errors": [],
    "truncated": False,
}
_discovery_type, _discovery_str, _discovery_len = type, str, len
_discovery_chars = [0]
_MAX_DISCOVERY_RECORDS = 16384
_MAX_DISCOVERY_CHARS = 1048576


def record_reference_discovery(group, name):
    if _discovery_type(name) is not _discovery_str:
        reference_discovery["truncated"] = True
        return
    size = _discovery_len(name)
    count = (
        _discovery_len(reference_discovery["names"])
        + _discovery_len(reference_discovery["ignored"])
        + _discovery_len(reference_discovery["scanner_errors"])
    )
    if (
        size > 4096
        or count >= _MAX_DISCOVERY_RECORDS
        or _discovery_chars[0] + size > _MAX_DISCOVERY_CHARS
    ):
        reference_discovery["truncated"] = True
        return
    _discovery_chars[0] += size
    reference_discovery[group].append(name)


sys.path = [
    path
    for path in sys.path
    if ("site-packages" not in path and "dist-packages" not in path)
]


def attr_is_not_inherited(type_, attr):
    """
    returns True if type_'s attr is not inherited from any of its base classes
    """
    return attr in type_.__dict__


def make_native_raw_observer():
    # Capture trusted primitives before the module scan can mutate builtins.
    type_fn, vars_fn, str_type, tuple_type, exception_type = (
        type,
        vars,
        str,
        tuple,
        Exception,
    )
    module_type = type_fn(sys)
    fromkeys = dict.__dict__.get("fromkeys")
    text_getset = type.__dict__.get("__text_signature__")
    member = type.__dict__.get("__basicsize__")
    type_mro = type.__dict__.get("__mro__")
    families = (
        (type(len), "native_callable"),
        (type([].append), "native_callable"),
        (type(str.join), "method_descriptor"),
        (type(object.__str__), "wrapper_descriptor"),
        (type((1).__str__), "method_wrapper"),
        (type(fromkeys) if fromkeys is not None else None, "classmethod_descriptor"),
    )
    getset_type = type(text_getset) if text_getset is not None else None
    member_type = type(member) if member is not None else None

    name_getset = type_fn.__dict__.get("__name__")

    def observe(obj):
        # Exact module bindings can be identified without invoking module hooks.
        # Other non-None bindings remain unrepresentative of an unbound callable.
        cls = type_fn(obj)
        kind = "type_document" if cls is type_fn else None
        for candidate, label in families:
            if cls is candidate:
                if kind is not None and kind != label:
                    kind = None
                    break
                kind = label
        if kind is None or type_fn(cls) is not type_fn:
            return {
                "status": "unsafe_or_unrepresentative",
                "kind": None,
                "binding": None,
                "value": None,
                "error_type": None,
                "representative": None,
            }

        if (
            type_mro is None
            or type_fn(type_mro) not in (getset_type, member_type)
            or type_mro.__objclass__ is not type_fn
        ):
            return {
                "status": "unsafe_or_unrepresentative",
                "kind": kind,
                "binding": None,
                "value": None,
                "error_type": None,
                "representative": False if kind == "type_document" else None,
            }
        try:
            class_mro = type_mro.__get__(cls, type_fn)
        except exception_type:
            class_mro = None
        if type_fn(class_mro) is not tuple_type:
            return {
                "status": "unsafe_or_unrepresentative",
                "kind": kind,
                "binding": None,
                "value": None,
                "error_type": None,
                "representative": False if kind == "type_document" else None,
            }

        def read_native(name, allow_member=False):
            for owner in class_mro:
                if type_fn(owner) is not type_fn:
                    return "unsafe_descriptor", None, None
                descriptor = vars_fn(owner).get(name)
                if descriptor is None:
                    continue
                if type_fn(descriptor) is not getset_type and not (
                    allow_member and type_fn(descriptor) is member_type
                ):
                    return "unsafe_descriptor", None, None
                if descriptor.__objclass__ is not owner:
                    return "unsafe_descriptor", None, None
                try:
                    return "ok", descriptor.__get__(obj, cls), None
                except exception_type as exc:
                    if (
                        name_getset is not None
                        and type_fn(name_getset) is getset_type
                        and name_getset.__objclass__ is type_fn
                    ):
                        try:
                            return (
                                "getter_error",
                                None,
                                name_getset.__get__(type_fn(exc), type_fn),
                            )
                        except exception_type:
                            pass
                    return "getter_error", None, None
            return "absent", None, None

        binding = "unbound"
        if kind == "type_document":
            binding = "type_document"
        elif kind == "method_wrapper":
            binding = "bound"
        elif kind == "native_callable":
            status, bound, _ = read_native("__self__", True)
            if status != "ok":
                binding = "unknown"
            elif bound is None:
                binding = "unbound"
            elif type_fn(bound) is module_type:
                binding = "bound_module"
            else:
                binding = "bound_non_none"

        status, value, error_type = read_native("__text_signature__")
        if status == "ok":
            if value is None:
                status = "none"
            elif type_fn(value) is str_type:
                status = "present"
            else:
                status, value = "invalid_return", None
        return {
            "status": status,
            "kind": kind,
            "binding": binding,
            "value": value,
            "error_type": error_type,
            "representative": False if kind == "type_document" else None,
        }

    return observe


native_raw_text_signature = make_native_raw_observer()
_safe_type, _safe_str, _safe_frozenset = type, str, frozenset


def observe_raw_safely(
    obj, _raw_observer=native_raw_text_signature, _raw_exception=Exception
):
    try:
        return _raw_observer(obj)
    except _raw_exception:
        return {
            "status": "collector_error",
            "kind": None,
            "binding": None,
            "value": None,
            "error_type": None,
            "representative": None,
        }


def observe_real_type(obj, _type=type, _issubclass=issubclass, _exception=Exception):
    # This checks the real metaclass without reading a spoofable __class__.
    try:
        return "real_type" if _issubclass(_type(obj), _type) else "not_real_type"
    except _exception:
        return "classification_failed"


def observe_real_exception(
    obj, _type=type, _issubclass=issubclass, _exception=Exception
):
    # Classify the returned object without asking it for __class__.
    try:
        return (
            "returned_exception"
            if _issubclass(_type(obj), _exception)
            else "returned_nonexception"
        )
    except _exception:
        return "classification_failed"


def extra_info(obj, _observe_raw=observe_raw_safely):
    import sys

    def with_raw(info):
        info["raw_text_signature"] = _observe_raw(obj)
        return info

    class _OrderedSet:
        """Set repr with sorted elements, so hash order does not change it."""

        def __init__(self, items, braces):
            self.items = items
            self.braces = braces

        def __repr__(self):
            if not self.items:
                return "set()" if self.braces else "frozenset()"
            body = ", ".join(sorted(repr(item) for item in self.items))
            if self.braces:
                return "{" + body + "}"
            return "frozenset({" + body + "})"

    def canon_default(param):
        default = param.default
        # The interpreter path, version tuple, and install scheme differ per process.
        if isinstance(default, str) and default == sys.executable:
            return "<sys.executable>"
        if default is sys.version_info:
            return "<sys.version_info>"
        if param.name == "scheme" and isinstance(default, str):
            import sysconfig

            if default == sysconfig.get_default_scheme():
                return "<sysconfig.get_default_scheme()>"
        if isinstance(default, frozenset):
            return _OrderedSet(default, False)
        if isinstance(default, set):
            return _OrderedSet(default, True)
        return default

    def stable_signature(target):
        sig = inspect.signature(target)
        params = []
        changed = False
        for param in sig.parameters.values():
            if param.default is not inspect.Parameter.empty:
                default = canon_default(param)
                if default is not param.default:
                    param = param.replace(default=default)
                    changed = True
            params.append(param)
        if changed:
            sig = sig.replace(parameters=params)
        # remove function memory addresses
        return re.sub(r" at 0x[0-9A-Fa-f]+", " at 0xdeadbeef", str(sig))

    if callable(obj):
        doc = inspect.getdoc(obj)
        try:
            return with_raw(
                {
                    "sig": stable_signature(obj),
                    "sig_error": False,
                    "doc": doc,
                }
            )
        except Exception as e:
            exception = repr(e)
            # CPython uses ' RustPython uses "
            if exception.replace('"', "'").startswith("ValueError('no signature found"):
                return with_raw(
                    {
                        "sig": "ValueError('no signature found')",
                        "sig_error": True,
                        "doc": doc,
                    }
                )

            return with_raw(
                {
                    "sig": exception,
                    "sig_error": True,
                    "doc": doc,
                }
            )

    return {
        "sig": None,
        "sig_error": False,
        "doc": None,
        "raw_text_signature": {
            "status": "not_callable",
            "kind": None,
            "binding": None,
            "value": None,
            "error_type": None,
            "representative": None,
        },
    }


def name_sort_key(name):
    if name == "builtins":
        return ""
    if name[0] == "_":
        return name[1:] + "1"
    return name + "2"


BUILTIN_TYPES = [
    bool,
    bytearray,
    bytes,
    complex,
    dict,
    enumerate,
    filter,
    float,
    frozenset,
    int,
    list,
    map,
    memoryview,
    range,
    set,
    slice,
    str,
    super,
    tuple,
    object,
    zip,
    classmethod,
    staticmethod,
    property,
    Exception,
    BaseException,
]


# CPython's per-class annotations cache and its vectorcall C API offset
CPYTHON_INTERNAL_ATTRS = {"__annotations_cache__", "__vectorcalloffset__"}


def own_attrs(typ):
    attrs = []
    for attr in dir(typ):
        if attr in CPYTHON_INTERNAL_ATTRS:
            continue
        # Skip attributes in dir() but not actually accessible (e.g., descriptor that raises)
        if not hasattr(typ, attr):
            continue
        if attr_is_not_inherited(typ, attr):
            attrs.append((attr, extra_info(getattr(typ, attr))))
    return attrs


def is_native_class(obj):
    # A class statement records __firstlineno__. A class made by calling
    # type(), like a namedtuple, still has Python functions.
    if not isinstance(obj, type) or "__firstlineno__" in obj.__dict__:
        return False
    for value in obj.__dict__.values():
        if isinstance(value, (classmethod, staticmethod)):
            value = value.__func__
        if isinstance(value, property):
            value = value.fget
        if isinstance(value, types.FunctionType):
            return False
    return True


# These observations qualify the reference inventory. They do not change the
# legacy flattened report; a gate must reject incomplete or ambiguous evidence.
reference_inventory_diagnostics = {"issues": [], "truncated": False}
reference_expanded_classes = {}
reference_class_selection = {}
actual_parent_scans = {}
_reference_type = type
_reference_str = str
_reference_len = len
_reference_set = set
_reference_sum = sum
_reference_any = any
_MAX_REFERENCE_ISSUES = 1024
_MAX_REFERENCE_FIELD_CHARS = 4096
_MAX_REFERENCE_TOTAL_CHARS = 32768
_reference_chars_used = [0]


def record_reference_issue(kind, scope, name):
    issues = reference_inventory_diagnostics["issues"]
    scope = scope if _reference_type(scope) is _reference_str else None
    name = name if _reference_type(name) is _reference_str else None
    size = _reference_sum(
        _reference_len(value) for value in (scope, name) if value is not None
    )
    if (
        _reference_len(issues) >= _MAX_REFERENCE_ISSUES
        or _reference_any(
            _reference_len(value) > _MAX_REFERENCE_FIELD_CHARS
            for value in (scope, name)
            if value is not None
        )
        or _reference_chars_used[0] + size > _MAX_REFERENCE_TOTAL_CHARS
    ):
        reference_inventory_diagnostics["truncated"] = True
        return
    _reference_chars_used[0] += size
    issues.append((kind, scope, name))


def ensure_reference_class_scope(scope):
    if _reference_type(scope) is _reference_str:
        reference_class_selection.setdefault(scope, {})
    else:
        record_reference_issue("non_exact_module_name", None, None)


def record_reference_class_selection(scope, name, status):
    if (
        _reference_type(scope) is not _reference_str
        or _reference_type(name) is not _reference_str
    ):
        record_reference_issue("non_exact_class_selection", scope, None)
        return
    reference_class_selection.setdefault(scope, {})[name] = status


def record_reference_expanded_class(scope, name):
    if (
        _reference_type(scope) is not _reference_str
        or _reference_type(name) is not _reference_str
    ):
        record_reference_issue("non_exact_expanded_class", scope, None)
        return
    reference_expanded_classes.setdefault(scope, []).append(name)


def reference_direct_names(result, module_name):
    seen = _reference_set()
    if _reference_type(module_name) is not _reference_str:
        record_reference_issue("non_exact_module_name", None, None)
    for name in result:
        if _reference_type(name) is not _reference_str:
            record_reference_issue("non_exact_module_attribute", module_name, None)
            continue
        seen.add(name)
        if "." in name:
            record_reference_issue("dotted_module_attribute", module_name, name)
    return seen


def check_reference_class_member(seen, module_name, attr, name):
    if _reference_type(attr) is not _reference_str:
        record_reference_issue("non_exact_class_attribute", module_name, None)
    elif "." in attr:
        record_reference_issue("dotted_class_attribute", module_name, name)
    if _reference_type(name) is not _reference_str:
        record_reference_issue("non_exact_flattened_name", module_name, None)
        return
    if name in seen:
        record_reference_issue("flattened_name_collision", module_name, name)
    seen.add(name)


def gen_methods():
    objects = [t.__name__ for t in BUILTIN_TYPES]
    objects.append("type(None)")

    iters = [
        "type(bytearray().__iter__())",
        "type(bytes().__iter__())",
        "type(dict().__iter__())",
        "type(dict().values().__iter__())",
        "type(dict().items().__iter__())",
        "type(dict().values())",
        "type(dict().items())",
        "type(set().__iter__())",
        "type(list().__iter__())",
        "type(range(0).__iter__())",
        "type(str().__iter__())",
        "type(tuple().__iter__())",
        "type(memoryview(bytearray(b'0')).__iter__())",
    ]

    methods = {}
    for typ_code in objects + iters:
        typ = eval(typ_code)
        before = _reference_len(methods)
        native_type = _reference_type(typ) is _reference_type
        # Keep the original single assignment: callbacks during the RHS can
        # modify the caller's locals before Python evaluates this target.
        methods[typ.__name__] = (typ_code, extra_info(typ), own_attrs(typ))
        if not native_type or _reference_type(typ) is not _reference_type:
            record_reference_issue("non_native_builtin_type", "builtins", None)
        if _reference_len(methods) == before:
            record_reference_issue("duplicate_builtin_type", "builtins", None)

    seen_flat = _reference_set()
    for name, (_, _, attrs) in methods.items():
        if _reference_type(name) is not _reference_str:
            record_reference_issue("non_exact_builtin_type", "builtins", None)
            continue
        if "." in name:
            record_reference_issue("dotted_builtin_type", "builtins", name)
        if name in seen_flat:
            record_reference_issue("flattened_name_collision", "builtins", name)
        seen_flat.add(name)
        for attr, _ in attrs:
            if _reference_type(attr) is not _reference_str:
                record_reference_issue("non_exact_class_attribute", "builtins", None)
                continue
            if "." in attr:
                record_reference_issue("dotted_class_attribute", "builtins", attr)
            key = f"{name}.{attr}"
            if _reference_type(key) is not _reference_str:
                record_reference_issue("non_exact_flattened_name", "builtins", None)
                continue
            if key in seen_flat:
                record_reference_issue("flattened_name_collision", "builtins", key)
            seen_flat.add(key)

    output = "expected_methods = {\n"
    for name in sorted(methods.keys(), key=name_sort_key):
        typ_code, extra, attrs = methods[name]
        output += f" '{name}': ({typ_code}, {extra!r}, [\n"
        for attr, attr_extra in attrs:
            output += f"    ({attr!r}, {attr_extra!r}),\n"
        output += " ]),\n"
        if typ_code != objects[-1]:
            output += "\n"
    output += "}\n\n"
    return output


def scan_modules():
    """taken from the source code of help('modules')

    https://github.com/python/cpython/blob/63298930fb531ba2bb4f23bc3b915dbf1e17e9e1/Lib/pydoc.py#L2178"""
    modules = {}

    def callback(path, modname, desc, modules=modules):
        if modname and modname[-9:] == ".__init__":
            modname = modname[:-9] + " (package)"
        if modname.find(".") < 0:
            modules[modname] = 1

    def onerror(modname):
        record_reference_discovery("scanner_errors", modname)
        callback(None, modname, None)

    with warnings.catch_warnings():
        # ignore warnings from importing deprecated modules
        warnings.simplefilter("ignore")
        ModuleScanner().run(callback, onerror=onerror)
    return list(modules.keys())


def import_module(module_name):
    import io
    from contextlib import redirect_stdout

    # Importing modules causes ('Constant String', 2, None, 4) and
    # "Hello world!" to be printed to stdout.
    f = io.StringIO()
    with warnings.catch_warnings(), redirect_stdout(f):
        # ignore warnings caused by importing deprecated modules
        warnings.filterwarnings("ignore", category=DeprecationWarning)
        try:
            module = __import__(module_name)
        except Exception as e:
            return e
    return module


def is_child(module, item):
    import inspect

    item_mod = inspect.getmodule(item)
    return item_mod is module


def dir_of_mod_or_error(module_name, keep_other=True):
    module = import_module(module_name)
    if isinstance(module, Exception):
        return module
    selected_parents = ()
    if keep_other is True and _safe_type(module_name) is _safe_str:
        selected_parents = _safe_frozenset(
            reference_expanded_classes.get(module_name, ())
        )
    item_names = sorted(set(dir(module)))
    result = {}
    for item_name in item_names:
        # eval() adds __builtins__ to its globals, and inspect.signature() evals
        # defaults in the module's namespace, so whether it exists depends on
        # what was inspected before.
        if item_name == "__builtins__":
            continue
        if item_name == "__doc__":
            # extra_info() reports a docstring for a callable only, and a module
            # is not one. getdoc() matches how a callable's is normalized.
            result[item_name] = {
                "sig": None,
                "sig_error": False,
                "doc": inspect.getdoc(module),
                "raw_text_signature": {
                    "status": "not_callable",
                    "kind": None,
                    "binding": None,
                    "value": None,
                    "error_type": None,
                    "representative": None,
                },
            }
            continue
        item = getattr(module, item_name)
        # don't repeat items imported from other modules
        if keep_other or is_child(module, item) or inspect.getmodule(item) is None:
            result[item_name] = extra_info(item)
            # Observe the item local after inspection, without another getattr.
            # This is not atomic with either the inspection or later lookups.
            if (
                keep_other is True
                and _safe_type(module_name) is _safe_str
                and _safe_type(item_name) is _safe_str
                and item_name in selected_parents
            ):
                actual_parent_scans.setdefault(module_name, {})[item_name] = (
                    observe_real_type(item)
                )
    return result


def _is_decimal_fallback_item(item):
    """Items that belong to the pure decimal module, not an imported helper."""
    if inspect.ismodule(item):
        return False
    declared = getattr(item, "__module__", None)
    if declared in {"decimal", "_pydecimal"}:
        return True
    return declared is None and inspect.getmodule(item) is None


def _expand_class_members(dir_result, module):
    seen = reference_direct_names(dir_result, "decimal")
    ensure_reference_class_scope("decimal")
    for item_name in list(dir_result):
        if "." in item_name:
            record_reference_class_selection("decimal", item_name, "skipped_dotted")
            continue
        item = getattr(module, item_name)
        if (
            isinstance(item, type)
            and item not in BUILTIN_TYPES
            and getattr(item, "__name__", None) == item_name
        ):
            record_reference_expanded_class("decimal", item_name)
            record_reference_class_selection("decimal", item_name, "selected")
            for attr, info in own_attrs(item):
                if (
                    _reference_type(item_name) is not _reference_str
                    or _reference_type(attr) is not _reference_str
                ):
                    record_reference_issue(
                        "non_exact_class_name_or_attribute", "decimal", None
                    )
                    dir_result[f"{item_name}.{attr}"] = info
                else:
                    name = f"{item_name}.{attr}"
                    check_reference_class_member(seen, "decimal", attr, name)
                    dir_result[name] = info
        else:
            record_reference_class_selection("decimal", item_name, "not_selected")


def _pure_decimal_baseline(wrapper):
    """Signatures and docs from `_pydecimal`, with the wrapper module docstring."""
    import _pydecimal

    result = {}
    for item_name in sorted(set(dir(_pydecimal))):
        if item_name == "__builtins__":
            continue
        if item_name == "__doc__":
            result[item_name] = {
                "sig": None,
                "sig_error": False,
                "doc": inspect.getdoc(wrapper),
                "raw_text_signature": {
                    "status": "not_callable",
                    "kind": None,
                    "binding": None,
                    "value": None,
                    "error_type": None,
                    "representative": None,
                },
            }
            continue
        item = getattr(_pydecimal, item_name)
        if not _is_decimal_fallback_item(item):
            continue
        result[item_name] = extra_info(item)
    _expand_class_members(result, _pydecimal)
    return result


def native_class_exports(module, names):
    """Choose one public binding per native type, preferring its real name."""
    selected = {}
    for name in names:
        item = getattr(module, name)
        if not is_native_class(item) or item in BUILTIN_TYPES:
            continue
        # Keep the object alive while using its identity as the grouping key.
        # A type may only be reachable as an alias (e.g. pyexpat.XMLParserType).
        key = id(item)
        if item.__name__ == name or (
            key not in selected
            and _reference_type(name) is _reference_str
            and "." not in name
        ):
            selected[key] = (name, item)
    return dict(selected.values())


def gen_modules():
    # check name because modules listed have side effects on import,
    # e.g. printing something or opening a webpage
    modules = {}
    failed = {}
    for mod_name in sorted(scan_modules(), key=name_sort_key):
        record_reference_discovery("names", mod_name)
        if mod_name in IGNORED_MODULES:
            record_reference_discovery("ignored", mod_name)
            continue
        # decimal's accelerated types are not the implementation under test.
        if mod_name == "decimal":
            module = import_module(mod_name)
            if isinstance(module, Exception):
                failed[mod_name] = f"{type(module).__name__}: {str(module)}"
                print(
                    f"!!! {mod_name} skipped because {failed[mod_name]}",
                    file=sys.stderr,
                )
                continue
            modules[mod_name] = _pure_decimal_baseline(module)
            continue
        # when generating CPython list, ignore items defined by other modules
        dir_result = dir_of_mod_or_error(mod_name, keep_other=False)
        if isinstance(dir_result, Exception):
            failed[mod_name] = f"{type(dir_result).__name__}: {str(dir_result)}"
            print(f"!!! {mod_name} skipped because {failed[mod_name]}", file=sys.stderr)
            continue
        module = import_module(mod_name)
        seen = reference_direct_names(dir_result, mod_name)
        ensure_reference_class_scope(mod_name)
        selected = native_class_exports(module, dir_result)
        for item_name in list(dir_result):
            if item_name in selected:
                item = selected[item_name]
                record_reference_expanded_class(mod_name, item_name)
                record_reference_class_selection(mod_name, item_name, "selected")
                for attr, info in own_attrs(item):
                    if (
                        _reference_type(item_name) is not _reference_str
                        or _reference_type(attr) is not _reference_str
                    ):
                        record_reference_issue(
                            "non_exact_class_name_or_attribute", mod_name, None
                        )
                        dir_result[f"{item_name}.{attr}"] = info
                    else:
                        name = f"{item_name}.{attr}"
                        check_reference_class_member(seen, mod_name, attr, name)
                        dir_result[name] = info
            else:
                record_reference_class_selection(mod_name, item_name, "not_selected")
        modules[mod_name] = dir_result
    return modules, failed


output = """\
# WARNING: THIS IS AN AUTOMATICALLY GENERATED FILE
# EDIT extra_tests/not_impl_gen.sh, NOT THIS FILE.
# RESULTS OF THIS TEST DEPEND ON THE CPYTHON
# VERSION AND PYTHON ENVIRONMENT USED
# TO RUN not_impl_mods_gen.py

import sys

"""

output += gen_methods()
cpymods, cpython_failed_imports = gen_modules()
output += f"""
cpymods = {cpymods!r}
cpython_failed_imports = {cpython_failed_imports!r}
reference_inventory_diagnostics = {reference_inventory_diagnostics!r}
reference_expanded_classes = {reference_expanded_classes!r}
reference_class_selection = {reference_class_selection!r}
actual_parent_scans = {{}}
reference_discovery = {reference_discovery!r}
libdir = {os.path.abspath("Lib/").encode("utf8")!r}

"""

# Copy the source code of functions we will reuse in the generated script
REUSED = [
    attr_is_not_inherited,
    make_native_raw_observer,
    observe_raw_safely,
    observe_real_type,
    observe_real_exception,
    extra_info,
    dir_of_mod_or_error,
    import_module,
    is_child,
    name_sort_key,
]
for fn in REUSED:
    output += "".join(inspect.getsourcelines(fn)[0]) + "\n\n"
    if fn is make_native_raw_observer:
        output += "native_raw_text_signature = make_native_raw_observer()\n_safe_type, _safe_str, _safe_frozenset = type, str, frozenset\n\n"

# Prevent missing variable linter errors from compare()
expected_methods = {}
cpymods = {}
reference_inventory_diagnostics = {}
reference_expanded_classes = {}
reference_class_selection = {}
actual_parent_scans = {}
reference_discovery = {}
cpython_failed_imports = {}
libdir = ""


# This function holds the source code that will be run under RustPython
def compare():
    import inspect
    import io
    import json
    import os
    import platform
    import re
    import warnings
    from contextlib import redirect_stdout

    def sig_mismatch(rustpy_sig, cpython_info):
        # A reference introspection failure cannot establish a mismatch.
        if cpython_info["sig"] is None or cpython_info["sig_error"]:
            return False
        return rustpy_sig != cpython_info["sig"]

    def info_equivalent(rustpy_info, cpython_info):
        # A failed reference signature cannot prove an inherited member differs.
        signatures_match = (
            cpython_info["sig_error"] or rustpy_info["sig"] == cpython_info["sig"]
        )
        return signatures_match and rustpy_info["doc"] == cpython_info["doc"]

    raw_text_signatures = {"builtins": {}, "modules": {}}

    def record_raw_text(module, item, reference, actual):
        ref = reference
        observed = (
            actual
            if actual is not None
            else {
                "status": "not_observed",
                "kind": None,
                "binding": None,
                "value": None,
                "error_type": None,
                "representative": None,
            }
        )
        valid = {"present", "none", "absent"}
        if ref["status"] == observed["status"] == "not_callable":
            comparison = "not_applicable"
        elif (
            ref["status"] not in valid
            or observed["status"] not in valid
            or ref["binding"] in {"unknown", "bound_non_none"}
            or observed["binding"] in {"unknown", "bound_non_none"}
        ):
            comparison = "unknown"
        elif ref["kind"] != observed["kind"] or ref["binding"] != observed["binding"]:
            comparison = "different_context"
        elif ref["status"] in {"none", "absent"} and observed["status"] == "present":
            comparison = "additional_signature"
        elif ref["status"] != observed["status"]:
            comparison = "different_text_state"
        elif ref["status"] != "present":
            comparison = "matching_nontext_state"
        elif ref["value"] == observed["value"]:
            comparison = "exact_raw_match"
        elif (
            ref["kind"] == "native_callable"
            and ref["binding"] == "bound_module"
            and (ref["value"].partition(",")[0], observed["value"].partition(",")[0])
            in {("($self", "($module"), ("($module", "($self")}
            and ref["value"].partition(",")[1:] == observed["value"].partition(",")[1:]
            and "," in ref["value"]
        ):
            comparison = "equivalent_module_receiver"
        else:
            comparison = "raw_difference"
        if ref["kind"] == observed["kind"] == "type_document":
            comparison = "type_document_" + comparison
        scope = (
            raw_text_signatures["builtins"]
            if module is None
            else raw_text_signatures["modules"].setdefault(module, {})
        )
        scope[item] = {
            "cpython": ref,
            "rustpython": observed,
            "comparison": comparison,
        }

    def method_incompatibility_reason(typ, method_name, real_method_value):
        has_method = hasattr(typ, method_name)
        if not has_method:
            return "", None

        is_inherited = not attr_is_not_inherited(typ, method_name)
        # Inheriting something that reads the same as CPython's own member
        # leaves nothing to implement.
        if is_inherited:
            value = extra_info(getattr(typ, method_name))
            if not info_equivalent(value, real_method_value):
                return "(inherited)", value

        return None, None

    not_implementeds = {}
    mismatched_methods = {}
    mismatched_method_docs = {}
    uncomparable = {}
    for name, (typ, real_value, methods) in expected_methods.items():
        record_raw_text(
            None, name, real_value["raw_text_signature"], observe_raw_safely(typ)
        )
        if real_value["sig_error"]:
            uncomparable.setdefault(name, []).append((name, real_value["sig"]))
        missing_methods = {}
        for method, real_method_value in methods:
            item = f"{name}.{method}"
            if real_method_value["sig_error"]:
                uncomparable.setdefault(name, []).append(
                    (item, real_method_value["sig"])
                )
            reason, inherited_value = method_incompatibility_reason(
                typ, method, real_method_value
            )
            if reason is not None:
                missing_methods[method] = reason
                record_raw_text(
                    None,
                    item,
                    real_method_value["raw_text_signature"],
                    inherited_value["raw_text_signature"]
                    if inherited_value is not None
                    else None,
                )
                continue
            # A method that exists but differs is a mismatch, not a missing one.
            value = extra_info(getattr(typ, method))
            record_raw_text(
                None,
                item,
                real_method_value["raw_text_signature"],
                value["raw_text_signature"],
            )
            if sig_mismatch(value["sig"], real_method_value):
                mismatched_methods.setdefault(name, []).append(
                    (item, value["sig"], real_method_value["sig"])
                )
            if value["doc"] != real_method_value["doc"]:
                mismatched_method_docs.setdefault(name, []).append(
                    (item, value["doc"], real_method_value["doc"])
                )
        if missing_methods:
            not_implementeds[name] = missing_methods

    if platform.python_implementation() == "CPython":
        if not_implementeds:
            sys.exit(
                f"ERROR: CPython should have all the methods but missing: {not_implementeds}"
            )

    mod_names = [
        name.decode()
        for name, ext in map(os.path.splitext, os.listdir(libdir))
        if ext == b".py" or os.path.isdir(os.path.join(libdir, name))
    ]
    mod_names += list(sys.builtin_module_names)
    # Remove easter egg modules
    # Match the reference scan's ordering for symbolic defaults that depend
    # on previously imported modules.
    mod_names = sorted(set(mod_names) - {"this", "antigravity"}, key=name_sort_key)

    rustpymods = {mod: dir_of_mod_or_error(mod) for mod in mod_names}
    for modname, classes in reference_expanded_classes.items():
        observations = actual_parent_scans.setdefault(modname, {})
        for class_name in classes:
            observations.setdefault(class_name, "not_observed")

    result = {
        "cpython_modules": {},
        "reference_inventory_diagnostics": reference_inventory_diagnostics,
        "reference_builtin_inventory": {
            name: [method for method, _ in methods]
            for name, (_, _, methods) in expected_methods.items()
        },
        "reference_expanded_classes": reference_expanded_classes,
        "reference_class_selection": reference_class_selection,
        "actual_scan_status": {},
        "actual_second_import_status": {},
        "actual_parent_scans": actual_parent_scans,
        "actual_parent_decisions": {},
        "reference_discovery": reference_discovery,
        "implemented": {},
        "not_implemented": {},
        "failed_to_import": {},
        "missing_items": {},
        # builtin types first, keyed by type name, then modules
        "mismatched_items": mismatched_methods,
        "uncomparable_signatures": uncomparable,
        "mismatched_doc_items": mismatched_method_docs,
        "raw_text_signatures": raw_text_signatures,
    }
    for modname, cpymod in cpymods.items():
        raw_text_signatures["modules"].setdefault(modname, {})
        for item, info in cpymod.items():
            record_raw_text(modname, item, info["raw_text_signature"], None)
        module_has_uncomparable = False
        for item, info in cpymod.items():
            if info["sig_error"]:
                module_has_uncomparable = True
                uncomparable.setdefault(modname, []).append(
                    (f"{modname}.{item}", info["sig"])
                )
        rustpymod = rustpymods.get(modname)
        result["actual_parent_decisions"][modname] = {}
        if rustpymod is None:
            result["actual_scan_status"][modname] = "not_discovered"
            result["actual_second_import_status"][modname] = "not_attempted"
            result["not_implemented"][modname] = None
        elif isinstance(rustpymod, Exception):
            result["actual_scan_status"][modname] = "scan_returned_exception"
            result["actual_second_import_status"][modname] = "not_attempted"
            result["failed_to_import"][modname] = (
                f"{rustpymod.__class__.__name__}: {rustpymod}"
            )
        else:
            result["actual_scan_status"][modname] = "scan_completed"
            module = import_module(modname)
            result["actual_second_import_status"][modname] = observe_real_exception(
                module
            )
            skipped = set()
            inherited = set()
            for item in cpymod:
                cls_name, dot, attr = item.partition(".")
                if not dot:
                    continue
                cls = getattr(module, cls_name, None)
                if not isinstance(cls, type):
                    result["actual_parent_decisions"][modname][item] = (
                        "isinstance_false"
                    )
                    # The class line already reports a missing class or one
                    # implemented as something else.
                    skipped.add(item)
                elif not hasattr(cls, attr):
                    result["actual_parent_decisions"][modname][item] = "isinstance_true"
                    continue
                elif attr_is_not_inherited(cls, attr):
                    result["actual_parent_decisions"][modname][item] = "isinstance_true"
                    rustpymod[item] = extra_info(getattr(cls, attr))
                else:
                    result["actual_parent_decisions"][modname][item] = "isinstance_true"
                    value = extra_info(getattr(cls, attr))
                    if info_equivalent(value, cpymod[item]):
                        rustpymod[item] = value
                    else:
                        record_raw_text(
                            modname,
                            item,
                            cpymod[item]["raw_text_signature"],
                            value["raw_text_signature"],
                        )
                        inherited.add(item)
            implemented_items = sorted(set(cpymod) & set(rustpymod))
            for item in implemented_items:
                record_raw_text(
                    modname,
                    item,
                    cpymod[item]["raw_text_signature"],
                    rustpymod[item]["raw_text_signature"],
                )
            mod_missing_items = set(cpymod) - set(rustpymod) - skipped
            mod_missing_items = sorted(
                f"{modname}.{item}" + (" (inherited)" if item in inherited else "")
                for item in mod_missing_items
            )
            mod_mismatched_items = [
                (f"{modname}.{item}", rustpymod[item]["sig"], cpymod[item]["sig"])
                for item in implemented_items
                if sig_mismatch(rustpymod[item]["sig"], cpymod[item])
            ]
            mod_mismatched_doc_items = [
                (f"{modname}.{item}", rustpymod[item]["doc"], cpymod[item]["doc"])
                for item in implemented_items
                if rustpymod[item]["doc"] != cpymod[item]["doc"]
            ]
            if mod_missing_items:
                result["missing_items"][modname] = mod_missing_items
            if mod_mismatched_items:
                result["mismatched_items"][modname] = mod_mismatched_items
            if mod_mismatched_doc_items:
                result["mismatched_doc_items"][modname] = mod_mismatched_doc_items
            if not (
                mod_missing_items or mod_mismatched_items or module_has_uncomparable
            ):
                result["implemented"][modname] = None

    result["cpython_modules"] = cpymods
    result["cpython_failed_imports"] = cpython_failed_imports
    result["cpython_builtin_signatures"] = {
        name: {
            "type": real_value["sig"],
            "methods": {method: info["sig"] for method, info in methods},
        }
        for name, (_, real_value, methods) in expected_methods.items()
    }
    result["not_implementeds"] = not_implementeds

    print(json.dumps(result))


def remove_one_indent(s):
    indent = "    "
    return s[len(indent) :] if s.startswith(indent) else s


compare_src = inspect.getsourcelines(compare)[0][1:]
output += "".join(remove_one_indent(line) for line in compare_src)

with open(GENERATED_FILE, "w", encoding="utf-8") as f:
    f.write(output + "\n")


def resolve_rustpython(path):
    if os.path.isfile(path):
        return path
    if os.name == "nt" and not path.lower().endswith(".exe"):
        exe = path + ".exe"
        if os.path.isfile(exe):
            return exe
    sys.exit(f"RustPython executable not found: {path}")


if args.rustpython:
    rustpython_run_command = [resolve_rustpython(args.rustpython), GENERATED_FILE]
else:
    cargo_build_command = ["cargo", "build", "--release"]
    if args.no_default_features:
        cargo_build_command.append("--no-default-features")

    joined_features = ",".join(args.features)
    if args.features:
        cargo_build_command.extend(["--features", joined_features])

    subprocess.run(cargo_build_command, check=True)

    rustpython_run_command = ["cargo", "run", "--release"]
    if args.no_default_features:
        rustpython_run_command.append("--no-default-features")

    if args.features:
        rustpython_run_command.extend(["--features", joined_features])

    rustpython_run_command.extend(["-q", "--", GENERATED_FILE])

result = subprocess.run(
    rustpython_run_command,
    env={**os.environ.copy(), "RUSTPYTHONPATH": "Lib"},
    text=True,
    capture_output=True,
)
# The last line should be json output, the rest of the lines can contain noise
# because importing certain modules can print stuff to stdout/stderr
print(result.stderr, file=sys.stderr)
result.check_returncode()
result = json.loads(result.stdout.splitlines()[-1])

if args.json_output:
    with open(args.json_output, "w", encoding="utf-8") as f:
        json.dump(result, f)
        f.write("\n")

if args.json:
    print(json.dumps(result))
    sys.exit()


# missing entire modules
print("# modules")
for modname in result["not_implemented"]:
    print(modname, "(entire module)")
for modname, exception in result["failed_to_import"].items():
    print(f"{modname} (exists but not importable: {exception})")

# missing from builtins
print("\n# builtin items")
for module, missing_methods in result["not_implementeds"].items():
    for method, reason in missing_methods.items():
        print(f"{module}.{method}" + (f" {reason}" if reason else ""))

# missing from modules
print("\n# stdlib items")
for modname, missing in result["missing_items"].items():
    for item in missing:
        print(item)

if args.signature:
    print("\n# mismatching signatures (warnings)")
    for modname, mismatched in result["mismatched_items"].items():
        for i, (item, rustpy_value, cpython_value) in enumerate(mismatched):
            if rustpy_value is None or rustpy_value.startswith("ValueError("):
                rustpy_value = f" {rustpy_value}"
            print(f"{item}{rustpy_value}")
            if cpython_value is None:
                cpython_value = f" {cpython_value}"
            print(f"{' ' * len(item)}{cpython_value}")
            if i < len(mismatched) - 1:
                print()


def signature_warnings(result):
    # Preserve the reference introspection diagnostics in JSON, but an allowed
    # additional RustPython signature is not a problem in the human report.
    raw = result["raw_text_signatures"]
    allowed = {
        name
        for name, pair in raw["builtins"].items()
        if pair["comparison"].removeprefix("type_document_") == "additional_signature"
    }
    allowed.update(
        f"{module}.{name}"
        for module, items in raw["modules"].items()
        for name, pair in items.items()
        if pair["comparison"].removeprefix("type_document_") == "additional_signature"
    )
    return {
        group: filtered
        for group, entries in result["uncomparable_signatures"].items()
        if (
            filtered := [
                (name, error) for name, error in entries if name not in allowed
            ]
        )
    }


if args.signature:
    print(
        "\n# uncomparable signature observations (CPython introspection errors; aliases may repeat)"
    )
    for entries in signature_warnings(result).values():
        for item, error in entries:
            print(f"{item}: {error}")


if args.doc:
    print("\n# mismatching `__doc__`s (warnings)")
    for modname, mismatched in result["mismatched_doc_items"].items():
        for item, rustpy_doc, cpython_doc in mismatched:
            print(f"{item} {repr(rustpy_doc)} != {repr(cpython_doc)}")


print()
print("# summary")
for error_type, modules in result.items():
    if error_type not in {
        "reference_discovery",
        "raw_text_signatures",
        "reference_inventory_diagnostics",
        "reference_builtin_inventory",
        "reference_expanded_classes",
        "reference_class_selection",
        "actual_scan_status",
        "actual_second_import_status",
        "actual_parent_scans",
        "actual_parent_decisions",
    }:
        if error_type == "uncomparable_signatures":
            modules = signature_warnings(result)
        print("# ", error_type, len(modules))
diagnostics = result["reference_inventory_diagnostics"]
if diagnostics["issues"] or diagnostics["truncated"]:
    print("# reference inventory issues", len(diagnostics["issues"]))
    if diagnostics["truncated"]:
        print("# reference inventory issue list truncated")
discovery = result["reference_discovery"]
print(
    "# reference discovery:",
    len(discovery["names"]),
    "names,",
    len(discovery["ignored"]),
    "ignored,",
    len(discovery["scanner_errors"]),
    "scanner errors",
)
if discovery["truncated"]:
    print("# reference discovery manifest truncated")
