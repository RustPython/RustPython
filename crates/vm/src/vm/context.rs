use crate::{
    AsObject, PyObject,
    builtins::{
        PyByteArray, PyBytes, PyCapsule, PyComplex, PyDict, PyDictRef, PyEllipsis, PyFloat,
        PyFrozenSet, PyInt, PyIntRef, PyList, PyListRef, PyNone, PyNotImplemented, PyStr,
        PyStrInterned, PyTuple, PyTupleRef, PyType, PyTypeRef, PyUtf8Str,
        bool_::PyBool,
        descriptor::{
            MemberAccess, MemberKind, PyDescriptorOwned, PyMemberDef, PyMemberDescriptor,
            PyMemberFlags,
        },
        getset::PyGetSet,
        object, pystr,
        type_::PyAttributes,
    },
    class::StaticType,
    common::rc::PyRc,
    exceptions,
    function::{
        HeapMethodDef, IntoPyGetterFunc, IntoPyNativeFn, IntoPySetterFunc, ItemDoc, PyMethodDef,
        PyMethodFlags, plain_doc,
    },
    intern::{InternableString, MaybeInternedString, StringPool},
    object::{Py, PyObjectPayload, PyObjectRef, PyPayload, PyRef, PyRefExact, StaticObject},
    types::{PyTypeFlags, PyTypeSlots, TypeZoo},
};
use core::{
    ffi::{CStr, c_void},
    mem::MaybeUninit,
};
use num_complex::Complex64;
use num_traits::ToPrimitive;
use rustpython_bigint::BigInt;
use rustpython_common::lock::PyRwLock;

#[derive(Debug)]
pub struct Context {
    pub true_value: PyRef<PyBool>,
    pub false_value: PyRef<PyBool>,
    pub none: PyRef<PyNone>,
    pub empty_tuple: PyTupleRef,
    pub empty_frozenset: PyRef<PyFrozenSet>,
    pub empty_str: &'static PyStrInterned,
    pub empty_bytes: PyRef<PyBytes>,
    pub ellipsis: PyRef<PyEllipsis>,
    pub not_implemented: PyRef<PyNotImplemented>,

    pub typing_no_default: PyRef<crate::stdlib::_typing::NoDefault>,

    pub types: TypeZoo,
    pub exceptions: exceptions::ExceptionZoo,
    pub int_cache_pool: Vec<PyIntRef>,
    latin1_chars: &'static [PyStrInterned; 256],
    // there should only be exact objects of str in here, no non-str objects and no subclasses
    pub(crate) string_pool: StringPool,
    pub(crate) slot_new_wrapper: PyMethodDef,
    pub names: ConstName,
    // GC module state (callbacks and garbage lists)
}

/// The strings that every [`Context`] has, as CPython's `_Py_global_strings`
/// has them: whole `str` objects in static memory.
struct StaticStrings {
    empty: StaticObject<PyStr>,
    latin1: [StaticObject<PyStr>; 256],
    names: StaticNames,
}

impl StaticStrings {
    const fn new() -> Self {
        Self {
            empty: static_str(""),
            latin1: {
                let mut chars = [const { MaybeUninit::uninit() }; 256];
                let mut i = 0;
                while i < chars.len() {
                    chars[i] = MaybeUninit::new(static_str(latin1_text(i as u8)));
                    i += 1;
                }
                // SAFETY: the loop has written every element.
                unsafe { core::mem::transmute::<[MaybeUninit<_>; 256], [_; 256]>(chars) }
            },
            names: StaticNames::new(),
        }
    }

    /// The strings for the `Context` that is being created.
    fn get() -> &'static Self {
        cfg_select! {
            feature = "threading" => {
                static STRINGS: StaticStrings = StaticStrings::new();
                &STRINGS
            }
            // Each thread has a `Context` and objects of its own, and
            // `static_cell` leaks them on the heap.
            _ => Box::leak(Box::new(const { Self::new() })),
        }
    }
}

const fn static_str(s: &'static str) -> StaticObject<PyStr> {
    // SAFETY: a `StaticObject` never drops its payload.
    StaticObject::new(unsafe { PyStr::new_static(s) })
}

/// The text of the latin-1 character `ch`.
const fn latin1_text(ch: u8) -> &'static str {
    static UTF8: [[u8; 2]; 256] = {
        let mut utf8 = [[0; 2]; 256];
        let mut i = 0;
        while i < utf8.len() {
            char::from_u32(i as u32).unwrap().encode_utf8(&mut utf8[i]);
            i += 1;
        }
        utf8
    };
    let (text, _) = UTF8[ch as usize].split_at(if ch.is_ascii() { 1 } else { 2 });
    // SAFETY: this is the part that `encode_utf8` wrote.
    unsafe { core::str::from_utf8_unchecked(text) }
}

/// Complete a static string and make it the interned copy of its text.
///
/// # Safety
///
/// `typ` must be `str`, and each string is passed once, before any other string
/// of the same text is interned.
unsafe fn intern_static(
    s: &'static StaticObject<PyStr>,
    pool: &StringPool,
    typ: &Py<PyType>,
) -> &'static PyStrInterned {
    unsafe {
        let s = s.init(typ.to_owned());
        let interned = pool.intern(PyRefExact::new_unchecked(s.to_owned()), typ.to_owned());
        debug_assert!(core::ptr::eq::<Py<PyStr>>(&**interned, s));
        interned
    }
}

macro_rules! declare_const_name {
    ($($name:ident$(: $s:literal)?,)*) => {
        #[derive(Debug, Clone, Copy)]
        #[allow(non_snake_case)]
        pub struct ConstName {
            $(pub $name: &'static PyStrInterned,)*
        }

        /// The objects behind [`ConstName`].
        #[allow(non_snake_case)]
        struct StaticNames {
            $($name: StaticObject<PyStr>,)*
        }

        impl StaticNames {
            const fn new() -> Self {
                Self {
                    $($name: static_str(declare_const_name!(@string $name $($s)?)),)*
                }
            }
        }

        impl ConstName {
            /// # Safety
            ///
            /// As for [`intern_static`].
            unsafe fn new(
                names: &'static StaticNames,
                pool: &StringPool,
                typ: &Py<PyType>,
            ) -> Self {
                Self {
                    $($name: unsafe { intern_static(&names.$name, pool, typ) },)*
                }
            }
        }
    };
    (@string $name:ident) => { stringify!($name) };
    (@string $name:ident $string:literal) => { $string };
}

declare_const_name! {
    True,
    False,
    None,
    NotImplemented,
    Ellipsis,

    // magic methods
    __abs__,
    __abstractmethods__,
    __add__,
    __aenter__,
    __aexit__,
    __aiter__,
    __alloc__,
    __all__,
    __and__,
    __anext__,
    __annotate__,
    __annotate_func__,
    __annotations__,
    __annotations_cache__,
    __args__,
    __await__,
    __bases__,
    __bool__,
    __buffer__,
    __build_class__,
    __builtins__,
    __bytes__,
    __cached__,
    __call__,
    __ceil__,
    __cformat__,
    __class__,
    __class_getitem__,
    __classcell__,
    __classdictcell__,
    __complex__,
    __contains__,
    __copy__,
    __deepcopy__,
    __del__,
    __delattr__,
    __delete__,
    __delitem__,
    __dict__,
    __dir__,
    __div__,
    __divmod__,
    __doc__,
    __enter__,
    __eq__,
    __exit__,
    __file__,
    __firstlineno__,
    __float__,
    __floor__,
    __floordiv__,
    __format__,
    __fspath__,
    __ge__,
    __get__,
    __getattr__,
    __getattribute__,
    __getformat__,
    __getitem__,
    __getnewargs__,
    __getnewargs_ex__,
    __getstate__,
    __gt__,
    __hash__,
    __iadd__,
    __iand__,
    __idiv__,
    __ifloordiv__,
    __ilshift__,
    __imatmul__,
    __imod__,
    __import__,
    __imul__,
    __index__,
    __init__,
    __init_subclass__,
    __instancecheck__,
    __int__,
    __invert__,
    __ior__,
    __ipow__,
    __irshift__,
    __isub__,
    __iter__,
    __itruediv__,
    __ixor__,
    __jit__,  // RustPython dialect
    __le__,
    __len__,
    __length_hint__,
    __lshift__,
    __lt__,
    __main__,
    __match_args__,
    __matmul__,
    __missing__,
    __mod__,
    __module__,
    __mro_entries__,
    __mul__,
    __name__,
    __ne__,
    __neg__,
    __new__,
    __next__,
    __objclass__,
    __or__,
    __orig_bases__,
    __orig_class__,
    __origin__,
    __parameters__,
    __pos__,
    __pow__,
    __prepare__,
    __qualname__,
    __radd__,
    __rand__,
    __rdiv__,
    __rdivmod__,
    __reduce__,
    __reduce_ex__,
    __release_buffer__,
    __repr__,
    __reversed__,
    __rfloordiv__,
    __rlshift__,
    __rmatmul__,
    __rmod__,
    __rmul__,
    __ror__,
    __round__,
    __rpow__,
    __rrshift__,
    __rshift__,
    __rsub__,
    __rtruediv__,
    __rxor__,
    __set__,
    __setattr__,
    __setitem__,
    __setstate__,
    __set_name__,
    __slots__,
    __slotnames__,
    __str__,
    __sub__,
    __subclasscheck__,
    __subclasshook__,
    __subclasses__,
    __sizeof__,
    __truediv__,
    __trunc__,
    __type_params__,
    __typing_subst__,
    __typing_is_unpacked_typevartuple__,
    __typing_prepare_subst__,
    __typing_unpacked_tuple_args__,
    __weakref__,
    __xor__,

    // common names
    _attributes,
    _fields,
    _defaultaction,
    _onceregistry,
    _showwarnmsg,
    defaultaction,
    onceregistry,
    filters,
    backslashreplace,
    close,
    copy,
    decode,
    encode,
    flush,
    ignore,
    items,
    keys,
    modules,
    mro,
    n_fields,
    n_sequence_fields,
    n_unnamed_fields,
    namereplace,
    replace,
    strict,
    surrogateescape,
    surrogatepass,
    update,
    utf_8: "utf-8",
    values,
    version,
    WarningMessage,
    xmlcharrefreplace,
}

/// The signature of [`PyType::new_heap`] and [`PyType::new_shared_heap`].
type CreateHeapType = fn(
    &str,
    Vec<PyTypeRef>,
    PyAttributes,
    PyTypeSlots,
    PyTypeRef,
    &Context,
) -> Result<PyTypeRef, String>;

// Basic objects:
impl Context {
    pub const INT_CACHE_POOL_RANGE: core::ops::RangeInclusive<i32> = (-5)..=256;
    const INT_CACHE_POOL_MIN: i32 = *Self::INT_CACHE_POOL_RANGE.start();

    #[must_use]
    pub fn genesis() -> &'static PyRc<Self> {
        rustpython_common::static_cell! {
            static CONTEXT: PyRc<Context>;
        }
        CONTEXT.get_or_init(|| {
            let ctx = PyRc::new(Self::init_genesis());
            // SAFETY: ctx is heap-allocated via PyRc and will be stored in
            // the CONTEXT static cell, so the Context lives for 'static.
            let ctx_ref: &'static Self = unsafe { &*PyRc::as_ptr(&ctx) };
            crate::types::TypeZoo::extend(ctx_ref);
            crate::exceptions::ExceptionZoo::extend(ctx_ref);
            ctx
        })
    }

    fn init_genesis() -> Self {
        flame_guard!("init Context");
        let (types, empty_tuple) = TypeZoo::init();
        let exceptions = exceptions::ExceptionZoo::init();

        #[inline]
        fn create_object<T: PyObjectPayload>(payload: T, cls: &'static Py<PyType>) -> PyRef<T> {
            PyRef::new_ref(payload, cls.to_owned(), None)
        }

        let none = create_object(PyNone, PyNone::static_type());
        let ellipsis = create_object(PyEllipsis, PyEllipsis::static_type());
        let not_implemented = create_object(PyNotImplemented, PyNotImplemented::static_type());

        let typing_no_default = create_object(
            crate::stdlib::_typing::NoDefault,
            crate::stdlib::_typing::NoDefault::static_type(),
        );

        let int_cache_pool = Self::INT_CACHE_POOL_RANGE
            .map(|v| {
                PyRef::new_ref(
                    PyInt::from(BigInt::from(v)),
                    types.int_type.to_owned(),
                    None,
                )
            })
            .collect::<Vec<PyIntRef>>();

        let string_pool = StringPool::default();

        // SAFETY: the pool is still empty, and these texts are all different.
        let strings = StaticStrings::get();
        let empty_str = unsafe { intern_static(&strings.empty, &string_pool, types.str_type) };
        // The one-character latin-1 strings are interned, so that every route
        // to one of them lands on the same object.
        for s in &strings.latin1 {
            unsafe { intern_static(s, &string_pool, types.str_type) };
        }
        // SAFETY: both are transparent over `Py<PyStr>`, and the loop has
        // completed and interned every element.
        let latin1_chars = unsafe { &*(&raw const strings.latin1).cast::<[PyStrInterned; 256]>() };
        let names = unsafe { ConstName::new(&strings.names, &string_pool, types.str_type) };

        let true_value = create_object(PyBool(PyInt::from(1)), types.bool_type);
        let false_value = create_object(PyBool(PyInt::from(0)), types.bool_type);

        let empty_frozenset = PyRef::new_ref(
            PyFrozenSet::default(),
            types.frozenset_type.to_owned(),
            None,
        );

        let slot_new_wrapper = PyMethodDef::new_method_const(
            names.__new__.as_str(),
            PyType::__new__,
            PyMethodFlags::METHOD,
            ItemDoc::static_text(
                "__new__($type, *args, **kwargs)\n--\n\nCreate and return a new object.  See help(type) for accurate signature.",
            ),
        );
        let empty_bytes = create_object(PyBytes::from(Vec::new()), types.bytes_type);

        // Everything above is created once and kept by this `Context` for the
        // life of the process, so none of it can ever be deallocated. Saying
        // so in the refcount word turns every reference operation on a
        // singleton — the `True`/`False` a `TO_BOOL` pushes and a
        // `POP_JUMP_IF_*` pops, the `None` behind every bare `return`, the
        // small ints a `LOAD_CONST` hands out — from an atomic
        // read-modify-write into a branch.
        for obj in [
            none.as_object(),
            ellipsis.as_object(),
            not_implemented.as_object(),
            typing_no_default.as_object(),
            true_value.as_object(),
            false_value.as_object(),
            empty_tuple.as_object(),
            empty_frozenset.as_object(),
            empty_bytes.as_object(),
        ] {
            obj.make_immortal();
        }
        for int in &int_cache_pool {
            int.as_object().make_immortal();
        }

        // GC callbacks and garbage lists

        Self {
            true_value,
            false_value,
            none,
            empty_tuple,
            empty_frozenset,
            empty_str,
            empty_bytes,
            ellipsis,

            not_implemented,
            typing_no_default,

            types,
            exceptions,
            int_cache_pool,
            latin1_chars,
            string_pool,
            slot_new_wrapper,
            names,
        }
    }

    pub fn intern_str<S: InternableString>(&self, s: S) -> &'static PyStrInterned {
        unsafe { self.string_pool.intern(s, self.types.str_type.to_owned()) }
    }

    pub fn interned_str<S: MaybeInternedString + ?Sized>(
        &self,
        s: &S,
    ) -> Option<&'static PyStrInterned> {
        self.string_pool.interned(s)
    }

    #[inline(always)]
    pub fn none(&self) -> PyObjectRef {
        self.none.clone().into()
    }

    #[inline(always)]
    pub fn not_implemented(&self) -> PyObjectRef {
        self.not_implemented.clone().into()
    }

    #[inline]
    pub fn empty_tuple_typed<T>(&self) -> &Py<PyTuple<T>> {
        let py: &Py<PyTuple> = &self.empty_tuple;
        unsafe { core::mem::transmute(py) }
    }

    // universal pyref constructor
    pub fn new_pyref<T, P>(&self, value: T) -> PyRef<P>
    where
        T: Into<P>,
        P: PyPayload + core::fmt::Debug,
    {
        value.into().into_ref(self)
    }

    // shortcuts for common type

    #[inline]
    pub fn new_int<T: Into<BigInt> + ToPrimitive>(&self, i: T) -> PyIntRef {
        if let Some(i) = i.to_i32()
            && Self::INT_CACHE_POOL_RANGE.contains(&i)
        {
            let inner_idx = (i - Self::INT_CACHE_POOL_MIN) as usize;
            return self.int_cache_pool[inner_idx].clone();
        }
        PyRef::new_exact_ref(PyInt::from(i), self)
    }

    /// Borrow a cached small integer whose lifetime is tied to this context.
    #[inline(always)]
    pub(crate) fn cached_int(&self, i: i32) -> &Py<PyInt> {
        debug_assert!(Self::INT_CACHE_POOL_RANGE.contains(&i));
        let inner_idx = (i - Self::INT_CACHE_POOL_MIN) as usize;
        &self.int_cache_pool[inner_idx]
    }

    #[inline]
    pub fn new_bigint(&self, i: &BigInt) -> PyIntRef {
        if let Some(i) = i.to_i32()
            && Self::INT_CACHE_POOL_RANGE.contains(&i)
        {
            let inner_idx = (i - Self::INT_CACHE_POOL_MIN) as usize;
            return self.int_cache_pool[inner_idx].clone();
        }
        PyInt::from(i.clone()).into_ref(self)
    }

    #[inline]
    pub fn new_float(&self, value: f64) -> PyRef<PyFloat> {
        PyRef::new_exact_ref(PyFloat::from(value), self)
    }

    #[inline]
    pub fn new_complex(&self, value: Complex64) -> PyRef<PyComplex> {
        PyComplex::from(value).into_ref(self)
    }

    #[inline]
    pub fn latin1_char(&self, ch: u8) -> PyRef<PyStr> {
        self.latin1_chars[ch as usize].to_owned()
    }

    #[inline]
    pub(crate) fn latin1_singleton_index(s: &PyStr) -> Option<u8> {
        let mut cps = s.as_wtf8().code_points();
        let cp = cps.next()?;

        cps.next()
            .is_none()
            .then(|| u8::try_from(cp.to_u32()).ok())?
    }

    #[inline]
    pub fn new_str(&self, s: impl Into<pystr::PyStr>) -> PyRef<PyStr> {
        let s = s.into();
        if s.is_empty() {
            self.empty_str.to_owned()
        } else if let Some(ch) = Self::latin1_singleton_index(&s) {
            self.latin1_char(ch)
        } else {
            s.into_ref(self)
        }
    }

    #[inline]
    pub fn new_utf8_str(&self, s: impl Into<PyUtf8Str>) -> PyRef<PyUtf8Str> {
        s.into().into_ref(self)
    }

    pub fn interned_or_new_str<S, M>(&self, s: S) -> PyRef<PyStr>
    where
        S: Into<PyStr> + AsRef<M>,
        M: MaybeInternedString,
    {
        if let Some(s) = self.interned_str(s.as_ref()) {
            s.to_owned()
        } else {
            self.new_str(s)
        }
    }

    #[inline]
    pub fn new_bytes(&self, data: Vec<u8>) -> PyRef<PyBytes> {
        if data.is_empty() {
            self.empty_bytes.clone()
        } else {
            PyBytes::from(data).into_ref(self)
        }
    }

    #[inline]
    pub fn new_bytearray(&self, data: Vec<u8>) -> PyRef<PyByteArray> {
        PyByteArray::from(data).into_ref(self)
    }

    #[inline(always)]
    pub fn new_bool(&self, b: bool) -> PyRef<PyBool> {
        let value = if b {
            &self.true_value
        } else {
            &self.false_value
        };
        value.to_owned()
    }

    #[inline(always)]
    pub fn new_tuple(&self, elements: Vec<PyObjectRef>) -> PyTupleRef {
        PyTuple::new_ref(elements, self)
    }

    #[inline(always)]
    pub fn new_list(&self, elements: Vec<PyObjectRef>) -> PyListRef {
        PyList::from(elements).into_ref(self)
    }

    #[inline(always)]
    pub fn new_dict(&self) -> PyDictRef {
        PyDict::default().into_ref(self)
    }

    pub fn new_class(
        &self,
        module: Option<&str>,
        name: &str,
        base: PyTypeRef,
        slots: PyTypeSlots,
    ) -> PyTypeRef {
        let mut attrs = PyAttributes::default();
        if let Some(module) = module {
            attrs.insert(identifier!(self, __module__), self.new_str(module).into());
        };
        PyType::new_heap(
            name,
            vec![base],
            attrs,
            slots,
            self.types.type_type.to_owned(),
            self,
        )
        .unwrap()
    }

    /// Create an exception type that lives in a process-wide cell, such as the
    /// value of a `#[pyattr(once)]`. Every interpreter shares it, each with its
    /// own namespace; see [`PyType::new_shared_heap`]. Use
    /// [`new_heap_exception_type`](Self::new_heap_exception_type) for a type
    /// that belongs to one interpreter.
    pub fn new_exception_type(
        &self,
        module: &str,
        name: &str,
        bases: Option<Vec<PyTypeRef>>,
    ) -> PyTypeRef {
        self.new_exception_type_with_doc(module, name, bases, ItemDoc::NONE)
    }

    /// Like `new_exception_type`, with `doc` as the new type's `__doc__`.
    pub fn new_exception_type_with_doc(
        &self,
        module: &str,
        name: &str,
        bases: Option<Vec<PyTypeRef>>,
        doc: ItemDoc,
    ) -> PyTypeRef {
        self.create_exception_type(PyType::new_shared_heap, module, name, bases, doc)
    }

    /// Create an exception type owned by the interpreter running now, which
    /// collects it once it is unreachable.
    pub fn new_heap_exception_type(
        &self,
        module: &str,
        name: &str,
        bases: Option<Vec<PyTypeRef>>,
        doc: ItemDoc,
    ) -> PyTypeRef {
        self.create_exception_type(PyType::new_heap, module, name, bases, doc)
    }

    fn create_exception_type(
        &self,
        create: CreateHeapType,
        module: &str,
        name: &str,
        bases: Option<Vec<PyTypeRef>>,
        doc: ItemDoc,
    ) -> PyTypeRef {
        let bases = bases.unwrap_or_else(|| vec![self.exceptions.exception_type.to_owned()]);
        let mut attrs = PyAttributes::default();
        attrs.insert(identifier!(self, __module__), self.new_str(module).into());
        if let Some(text) = plain_doc(doc) {
            attrs.insert(identifier!(self, __doc__), self.new_str(text).into());
        }

        let interned_name = self.intern_str(name);
        let slots = PyTypeSlots {
            name: interned_name.as_str(),
            basicsize: 0,
            flags: crate::types::AtomicPyTypeFlags::from_plain(PyTypeFlags::HEAP_TYPE_WITH_DICT),
            ..PyTypeSlots::default()
        };
        create(
            name,
            bases,
            attrs,
            slots,
            self.types.type_type.to_owned(),
            self,
        )
        .unwrap()
    }

    pub fn new_method_def<F, FKind>(
        &self,
        name: &'static str,
        f: F,
        flags: PyMethodFlags,
        doc: ItemDoc,
    ) -> PyRef<HeapMethodDef>
    where
        F: IntoPyNativeFn<FKind>,
    {
        let payload = HeapMethodDef::with_owned_function(
            name,
            Box::new(f.into_func()),
            flags.with_call_convention(F::ARGS),
            doc,
        );
        PyRef::new_ref(payload, self.types.method_def.to_owned(), None)
    }

    pub fn new_raw_method_def(
        &self,
        name: &'static str,
        f: impl crate::function::PyNativeFn,
        flags: PyMethodFlags,
        doc: ItemDoc,
    ) -> PyRef<HeapMethodDef> {
        let payload = HeapMethodDef::with_owned_function(name, Box::new(f), flags, doc);
        PyRef::new_ref(payload, self.types.method_def.to_owned(), None)
    }

    #[inline]
    pub fn new_member(
        &self,
        name: &str,
        kind: MemberKind,
        offset: isize,
        flags: PyMemberFlags,
        class: &'static Py<PyType>,
        doc: ItemDoc,
    ) -> PyRef<PyMemberDescriptor> {
        let member_descriptor = PyMemberDescriptor {
            common: PyDescriptorOwned {
                typ: class.to_owned(),
                name: self.intern_str(name),
                qualname: PyRwLock::new(None),
            },
            member: PyMemberDef {
                name: name.to_owned(),
                kind,
                offset,
                flags,
                doc,
            },
            access: MemberAccess::Offset,
        };
        member_descriptor.into_ref(self)
    }

    pub fn new_readonly_tuple_member(
        &self,
        name: &str,
        class: &'static Py<PyType>,
        index: usize,
        doc: ItemDoc,
    ) -> PyRef<PyMemberDescriptor> {
        let member_descriptor = PyMemberDescriptor {
            common: PyDescriptorOwned {
                typ: class.to_owned(),
                name: self.intern_str(name),
                qualname: PyRwLock::new(None),
            },
            member: PyMemberDef {
                name: name.to_owned(),
                kind: MemberKind::Object,
                offset: index as isize,
                flags: PyMemberFlags::READONLY,
                doc,
            },
            access: MemberAccess::TupleItem,
        };
        member_descriptor.into_ref(self)
    }

    pub fn new_readonly_getset<F, T>(
        &self,
        name: &str,
        class: &'static Py<PyType>,
        f: F,
    ) -> PyRef<PyGetSet>
    where
        F: IntoPyGetterFunc<T>,
    {
        let getset = PyGetSet::new(name, class, self).with_get(f);
        PyRef::new_ref(getset, self.types.getset_type.to_owned(), None)
    }

    pub fn new_static_getset<G, S, T, U>(
        &self,
        name: &str,
        class: &'static Py<PyType>,
        g: G,
        s: S,
    ) -> PyRef<PyGetSet>
    where
        G: IntoPyGetterFunc<T>,
        S: IntoPySetterFunc<U>,
    {
        let getset = PyGetSet::new(name, class, self).with_get(g).with_set(s);
        PyRef::new_ref(getset, self.types.getset_type.to_owned(), None)
    }

    /// Creates a new [`PyGetSet`] with a heap type.
    pub fn new_getset<G, S, T, U>(
        &self,
        name: &str,
        class: &Py<PyType>,
        g: G,
        s: S,
    ) -> PyRef<PyGetSet>
    where
        G: IntoPyGetterFunc<T>,
        S: IntoPySetterFunc<U>,
    {
        let getset = PyGetSet::new(name, class, self).with_get(g).with_set(s);
        PyRef::new_ref(getset, self.types.getset_type.to_owned(), None)
    }

    pub fn new_base_object(&self, class: PyTypeRef, dict: Option<PyDictRef>) -> PyObjectRef {
        debug_assert_eq!(
            class.slots.flags.has_feature(PyTypeFlags::HAS_DICT),
            dict.is_some()
        );
        PyRef::new_ref(object::PyBaseObject, class, dict).into()
    }

    pub fn new_capsule(
        &self,
        ptr: *mut c_void,
        name: Option<&'static CStr>,
        destructor: Option<unsafe extern "C" fn(_: *mut PyObject)>,
    ) -> PyRef<PyCapsule> {
        PyCapsule::new(ptr, name, destructor).into_ref(self)
    }
}

impl AsRef<Self> for Context {
    fn as_ref(&self) -> &Self {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn miri_test_static_strings() {
        let ctx = Context::genesis();
        let names = &ctx.names;
        let mut strings = vec![
            (ctx.empty_str, String::new()),
            (names.__init__, "__init__".to_owned()),
            (names.utf_8, "utf-8".to_owned()),
        ];
        strings.extend(
            (0..=u8::MAX).map(|ch| (&ctx.latin1_chars[ch as usize], char::from(ch).to_string())),
        );

        for (s, text) in strings {
            assert_eq!(s.as_str(), text);
            assert_eq!(s.char_len(), text.chars().count());
            assert!(s.class().is(ctx.types.str_type));
            assert!(s.as_object().is_interned() && s.as_object().is_immortal());
            // Interning the same text leads back to the static object, and
            // releasing a reference to it frees nothing.
            assert_eq!(ctx.intern_str(text.clone()), s);
            drop(s.to_owned());
            assert_eq!(s.as_str(), text);

            #[cfg(feature = "threading")]
            {
                let all = core::ptr::from_ref(StaticStrings::get());
                let range = all.addr()..all.addr() + size_of::<StaticStrings>();
                assert!(range.contains(&core::ptr::from_ref(s).addr()));
            }
        }
    }
}
