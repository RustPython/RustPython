//! Utilities to define a new Python class

use crate::{
    AsObject, PyPayload,
    builtins::{PyBaseObject, PyType, PyTypeRef, descriptor::PyWrapper},
    function::{ItemDoc, PyMethodDef, plain_doc},
    object::Py,
    types::{PyTypeFlags, PyTypeSlots, SLOT_DEFS, fn_addr, hash_not_implemented},
    vm::{Context, VirtualMachine},
};
use rustpython_common::static_cell;

/// Immutable recipes captured before slot inheritance. Replaying a native
/// namespace must not install wrappers for slots inherited later.
#[derive(Clone, Default)]
pub struct NativeOperators {
    wrappers: Vec<NativeOperator>,
    unhashable: bool,
    install_new: bool,
}

#[derive(Clone)]
struct NativeOperator {
    name: &'static str,
    wrapped: crate::builtins::descriptor::SlotFunc,
    doc: &'static str,
    plain_off: u32,
    plain_len: u32,
}

impl NativeOperators {
    fn capture<T: PyClassImpl>(ctx: &Context, class: &'static Py<PyType>) -> Self {
        let unhashable =
            class.slots().hash.load().is_some_and(|h| {
                fn_addr(h) == fn_addr(hash_not_implemented as crate::types::HashFunc)
            });
        let install_new = if T::INHERITS_NEW
            || class
                .slots()
                .flags
                .has_feature(PyTypeFlags::DISALLOW_INSTANTIATION)
        {
            false
        } else if let Some(slot_new) = class.slots().new.load() {
            let object_new = ctx.types.object_type.slots().new.load();
            let is_object_itself = core::ptr::eq(class, ctx.types.object_type);
            let is_inherited_from_object = !is_object_itself
                && object_new.is_some_and(|obj_new| fn_addr(slot_new) == fn_addr(obj_new));
            !is_inherited_from_object
        } else {
            false
        };
        let wrappers = SLOT_DEFS
            .iter()
            .filter_map(|def| {
                // __getattr__ is not an alias for the __getattribute__ wrapper.
                if matches!(def.name, "__new__" | "__getattr__")
                    || (def.name == "__hash__" && unhashable)
                {
                    return None;
                }
                let wrapped = def.accessor.get_slot_func_with_op(class.slots(), def.op)?;
                #[cfg(feature = "doc")]
                let (plain_off, plain_len) = match attr_doc(T::ATTR_DOCS, def.name) {
                    Some((offset, len)) if len != 0 => (offset, len),
                    _ => (0, 0),
                };
                #[cfg(not(feature = "doc"))]
                let (plain_off, plain_len) =
                    (0, u32::from(attr_name_present(T::ATTR_DOCS, def.name)));
                let explicit_doc = if matches!(def.name, "__str__" | "__repr__") {
                    T::explicit_string_slot_internal_doc(def.name)
                } else {
                    None
                };
                let (doc, plain_off, plain_len) =
                    explicit_doc.map_or((def.doc, plain_off, plain_len), |doc| (doc, 0, 0));
                Some(NativeOperator {
                    name: def.name,
                    wrapped,
                    doc,
                    plain_off,
                    plain_len,
                })
            })
            .collect();
        Self {
            wrappers,
            unhashable,
            install_new,
        }
    }

    fn populate(&self, ctx: &'static Context, class: &'static Py<PyType>) {
        if self.install_new {
            let bound_new = ctx
                .slot_new_wrapper
                .build_bound_function(ctx, class.to_owned().into());
            class.set_attr(ctx.names.__new__, bound_new.into());
        }
        if self.unhashable {
            class.set_attr(ctx.names.__hash__, ctx.none.clone().into());
        }
        for def in &self.wrappers {
            let name = ctx.intern_str(def.name);
            if class_namespace_contains(class, name) {
                continue;
            }
            let wrapper = PyWrapper {
                typ: class,
                name,
                wrapped: def.wrapped,
                doc: Some(def.doc),
                plain_off: def.plain_off,
                plain_len: def.plain_len,
            };
            class.set_attr(name, wrapper.into_ref(ctx).into());
        }
    }
}

fn class_namespace_contains(
    class: &Py<PyType>,
    name: &'static crate::builtins::PyStrInterned,
) -> bool {
    crate::vm::thread::try_with_current_vm(|vm| class.namespace(vm).contains(name))
        .unwrap_or_else(|| class.attributes().contains(name))
}

fn class_namespace_get(
    class: &Py<PyType>,
    name: &'static crate::builtins::PyStrInterned,
) -> Option<crate::PyObjectRef> {
    crate::vm::thread::try_with_current_vm(|vm| class.namespace(vm).get(name))
        .unwrap_or_else(|| class.attributes().get(name))
}

pub trait StaticType {
    // Ideally, saving PyType is better than PyTypeRef
    fn static_cell() -> &'static static_cell::StaticCell<PyTypeRef>;

    #[inline]
    #[must_use]
    fn static_metaclass() -> &'static Py<PyType> {
        PyType::static_type()
    }

    #[inline]
    #[must_use]
    fn static_baseclass() -> &'static Py<PyType> {
        PyBaseObject::static_type()
    }

    #[inline]
    #[must_use]
    fn static_type() -> &'static Py<PyType> {
        #[cold]
        fn fail() -> ! {
            panic!(
                "static type has not been initialized. e.g. the native types defined in different module may be used before importing library."
            );
        }
        Self::static_cell().get().unwrap_or_else(|| fail())
    }

    #[must_use]
    fn init_manually(typ: PyTypeRef) -> &'static Py<PyType> {
        let cell = Self::static_cell();
        cell.set(typ)
            .unwrap_or_else(|_| panic!("double initialization from init_manually"));
        let typ = cell.get().unwrap();
        typ.as_object().make_immortal();
        typ
    }

    #[must_use]
    fn init_builtin_type() -> &'static Py<PyType>
    where
        Self: PyClassImpl,
    {
        let typ = Self::create_static_type();
        let cell = Self::static_cell();
        cell.set(typ)
            .unwrap_or_else(|_| panic!("double initialization of {}", Self::NAME));
        let typ = cell.get().unwrap();
        typ.as_object().make_immortal();
        typ
    }

    #[must_use]
    fn create_static_type() -> PyTypeRef
    where
        Self: PyClassImpl,
    {
        // inherit_special COPYVAL(tp_itemsize): the direct base, and only when
        // this type left the slot at 0. The base type object already exists.
        let mut slots = Self::make_slots();
        if slots.itemsize == 0 {
            slots.itemsize = Self::static_baseclass().slots.itemsize;
        }
        PyType::new_static(
            Self::static_baseclass().to_owned(),
            Default::default(),
            slots,
            Self::static_metaclass().to_owned(),
        )
        .unwrap()
    }
}

pub trait PyClassDef {
    const NAME: &'static str;
    const MODULE_NAME: Option<&'static str>;
    const TP_NAME: &'static str;
    const DOC: ItemDoc = ItemDoc::NONE;
    /// Attribute name → database span, sorted by name.
    /// `(u32::MAX, 0)` is an explicit empty doc.
    #[cfg(feature = "doc")]
    const ATTR_DOCS: &'static [(&'static str, u32, u32)] = &[];
    /// Names that have a database doc, sorted. The text is not in this build.
    #[cfg(not(feature = "doc"))]
    const ATTR_DOCS: &'static [&'static str] = &[];
    const BASICSIZE: usize;
    const ITEMSIZE: usize = 0;
    const UNHASHABLE: bool = false;
    const MEMBERS: &'static [crate::builtins::descriptor::PyMemberSpec] = &[];

    fn assert_member_layout() {}

    // due to restriction of rust trait system, object.__base__ is None
    // but PyBaseObject::Base will be PyBaseObject.
    type Base: PyClassDef;
}

const fn cmp_str(left: &str, right: &str) -> i8 {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let n = if left.len() < right.len() {
        left.len()
    } else {
        right.len()
    };
    let mut i = 0;
    while i < n {
        if left[i] != right[i] {
            return if left[i] < right[i] { -1 } else { 1 };
        }
        i += 1;
    }
    if left.len() == right.len() {
        0
    } else if left.len() < right.len() {
        -1
    } else {
        1
    }
}

#[must_use]
pub const fn attr_name_present(table: &[&str], name: &str) -> bool {
    let mut lo = 0;
    let mut hi = table.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let ord = cmp_str(table[mid], name);
        if ord == 0 {
            return true;
        } else if ord < 0 {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    false
}

/// Database doc of attribute `name` of `T`.
#[must_use]
pub fn class_attr_item_doc<T: PyClassDef + ?Sized>(name: &str) -> ItemDoc {
    #[cfg(feature = "doc")]
    if let Some((offset, len)) = attr_doc(T::ATTR_DOCS, name) {
        if len != 0 {
            return ItemDoc {
                text: None,
                offset,
                len,
            };
        }
        if offset == u32::MAX {
            return ItemDoc::EMPTY;
        }
    }
    #[cfg(not(feature = "doc"))]
    let _ = name;
    ItemDoc::NONE
}

/// Set `doc` as `__doc__` of a native type that has none.
pub fn assign_missing_doc(vm: &VirtualMachine, class: &Py<PyType>, doc: ItemDoc) {
    let Some(text) = plain_doc(doc) else {
        return;
    };
    let doc_name = identifier!(vm, __doc__);
    let missing = class
        .namespace(vm)
        .get(doc_name)
        .is_none_or(|value| value.is(&vm.ctx.none));
    if missing {
        class.set_attr(doc_name, vm.ctx.new_str(text).into());
    }
}

/// Doc for `name` in a sorted attribute-doc table.
#[must_use]
#[inline(never)]
pub const fn attr_doc(table: &[(&str, u32, u32)], name: &str) -> Option<(u32, u32)> {
    let mut lo = 0;
    let mut hi = table.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let ord = cmp_str(table[mid].0, name);
        if ord == 0 {
            return Some((table[mid].1, table[mid].2));
        } else if ord < 0 {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

pub trait PyClassImpl: PyClassDef {
    const TP_FLAGS: PyTypeFlags = PyTypeFlags::empty();

    /// The type inherits `tp_new` from its base, so it has no `__new__` entry
    /// of its own. Its `new` slot is the base's constructor for this payload.
    const INHERITS_NEW: bool = false;

    /// Signature-bearing class doc. [`ItemDoc::NONE`] when the constructor has no signature.
    const INTERNAL_DOC: ItemDoc = ItemDoc::NONE;

    const METHOD_DEFS: &'static [PyMethodDef];

    fn impl_extend_class(ctx: &'static Context, class: &'static Py<PyType>);

    fn extend_slots(slots: &mut PyTypeSlots);

    #[doc(hidden)]
    #[must_use]
    fn explicit_string_slot_internal_doc(_name: &str) -> Option<&'static str> {
        None
    }

    /// Run-once slot inheritance and native-operator capture. Static types
    /// store the dict-fill recipe on the process-wide managed-static record.
    fn extend_class_slots(ctx: &'static Context, class: &'static Py<PyType>) -> NativeOperators
    where
        Self: Sized,
    {
        #[cfg(debug_assertions)]
        debug_assert!(
            class
                .slots()
                .flags
                .contains(&PyTypeFlags::_CREATED_WITH_FLAGS)
        );

        let _ = ctx.intern_str(Self::NAME); // intern type name

        let operators = NativeOperators::capture::<Self>(ctx, class);

        // Same walk as init_slots: a slot such as tp_init is copied only from
        // a base that defines it, so a static grandchild must see that base
        // in the MRO, not only its direct bases.
        let mro = {
            let guard = class.mro.read();
            guard[1..].to_vec()
        };
        for base in &mro {
            class.inherit_slots(base);
        }

        if class
            .static_type_index
            .load(core::sync::atomic::Ordering::Relaxed)
            != 0
        {
            PyType::store_static_dict_fill(class, Self::extend_class_dict, operators.clone());
        }

        operators
    }

    /// Per-interpreter namespace fill: members, `#[extend_class]` dict writes,
    /// `__doc__` / `__module__` / `__new__`, native wrappers, methods.
    fn extend_class_dict(
        ctx: &'static Context,
        class: &'static Py<PyType>,
        operators: &NativeOperators,
    ) where
        Self: Sized,
    {
        if Self::TP_FLAGS.contains(&PyTypeFlags::HAS_DICT)
            && !Self::MEMBERS.iter().any(|member| member.name == "__dict__")
        {
            let __dict__ = identifier!(ctx, __dict__);
            class.set_attr(
                __dict__,
                ctx.new_static_getset(
                    "__dict__",
                    class,
                    crate::builtins::object::object_get_dict,
                    crate::builtins::object::object_set_dict,
                )
                .into(),
            );
        }

        Self::assert_member_layout();
        for member in Self::MEMBERS {
            class.set_str_attr(
                member.name,
                ctx.new_member(
                    member.name,
                    member.kind,
                    member.offset,
                    member.flags,
                    class,
                    member.doc,
                ),
                ctx,
            );
        }

        Self::impl_extend_class(ctx, class);

        // Only set __doc__ if it doesn't already exist (e.g., as a member descriptor)
        // This matches CPython's behavior in type_dict_set_doc
        let doc_attr_name = identifier!(ctx, __doc__);
        if !class_namespace_contains(class, doc_attr_name) {
            let doc =
                plain_doc(Self::DOC).map_or_else(|| ctx.none(), |doc| ctx.new_str(doc).into());
            class.set_attr(doc_attr_name, doc);
        }

        if let Some(module_name) = Self::MODULE_NAME {
            let module_key = identifier!(ctx, __module__);
            // Don't overwrite a getset descriptor for __module__ (e.g. TypeAliasType
            // has an instance-level __module__ getset that should not be replaced)
            let has_getset = class_namespace_get(class, module_key)
                .is_some_and(|v| v.downcastable::<crate::builtins::PyGetSet>());
            if !has_getset {
                class.set_attr(module_key, ctx.new_str(module_name).into());
            }
        }

        operators.populate(ctx, class);

        class.extend_methods(class.slots().methods, ctx);
    }

    fn extend_class(ctx: &'static Context, class: &'static Py<PyType>)
    where
        Self: Sized,
    {
        let operators = Self::extend_class_slots(ctx, class);
        if class
            .static_type_index
            .load(core::sync::atomic::Ordering::Relaxed)
            == 0
        {
            Self::extend_class_dict(ctx, class, &operators);
        }
    }

    #[must_use]
    fn make_static_type() -> PyTypeRef
    where
        Self: StaticType + Sized,
    {
        let typ = Self::static_cell().get_or_init(|| {
            let typ = Self::create_static_type();
            Self::extend_class(Context::genesis(), unsafe {
                // typ will be saved in static_cell
                let r: &Py<PyType> = &typ;
                let r: &'static Py<PyType> = core::mem::transmute(r);
                r
            });
            typ
        });
        // A static type is held by its `static_cell` for the life of the
        // process, so nothing is kept alive that would have died: all this
        // buys is that every reference to a builtin type from here on is a
        // branch rather than an atomic read-modify-write.
        typ.as_object().make_immortal();
        crate::vm::thread::try_with_current_vm(|vm| {
            PyType::ensure_static_type_state(typ, vm);
        });
        (*typ).to_owned()
    }

    fn make_slots() -> PyTypeSlots {
        let mut slots = PyTypeSlots {
            flags: crate::types::AtomicPyTypeFlags::from_plain(Self::TP_FLAGS),
            name: Self::TP_NAME,
            basicsize: Self::BASICSIZE,
            itemsize: Self::ITEMSIZE,
            doc: {
                let internal = Self::INTERNAL_DOC;
                if internal.text.is_some() || internal.len != 0 {
                    internal
                } else {
                    Self::DOC
                }
            },
            methods: Self::METHOD_DEFS,
            inherits_new: Self::INHERITS_NEW,
            ..Default::default()
        };

        if Self::UNHASHABLE {
            slots.hash.store(Some(hash_not_implemented));
        }

        Self::extend_slots(&mut slots);
        slots
    }
}

/// Trait for Python subclasses that can provide a reference to their base type.
///
/// The `#[pyclass]` macro implements this trait for `#[repr(transparent)]`
/// subclasses with `base = SomeType`. Other native subclasses can implement
/// it manually when their base is a compatible physical prefix.
///
/// # Safety
///
/// Every valid `Self` must contain a valid `Base` at offset zero, returned by
/// `as_base`. Their payload offsets in `Py<Self>` and `Py<Base>` must match,
/// and `Py<Self>` must meet `Py<Base>`'s alignment requirement. The base must
/// remain valid for the lifetime of `Self`, independently of the object's
/// Python class or MRO. These guarantees allow safe borrowing and ownership
/// transfer of the same allocation as `Py<Base>`.
///
/// A manual implementation must explicitly acknowledge this contract:
///
/// ```compile_fail,E0200
/// use rustpython_vm::{builtins::PyInt, class::PySubclass, pyclass, PyPayload};
///
/// #[pyclass(module = false, name = "IntWrapper")]
/// #[derive(Debug, PyPayload)]
/// #[repr(transparent)]
/// struct IntWrapper(PyInt);
///
/// #[pyclass]
/// impl IntWrapper {}
///
/// impl PySubclass for IntWrapper {
///     type Base = PyInt;
///     fn as_base(&self) -> &PyInt { &self.0 }
/// }
/// ```
pub unsafe trait PySubclass: crate::PyPayload {
    type Base: crate::PyPayload;

    /// Returns a reference to the base type's payload.
    fn as_base(&self) -> &Self::Base;
}
