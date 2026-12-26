//! An owned exception that may not have been built yet.

use crate::{
    AsObject, Py, PyObject, PyObjectRef, PyRef, VirtualMachine,
    builtins::{PyBaseException, PyType},
    common::{
        lock::OnceCell,
        wtf8::{Wtf8, Wtf8Buf},
    },
    convert::{ToPyObject, TryFromObject},
    object::{FromSubclassRef, PyThreadingConstraint, Traverse, TraverseFn},
    vm::thread::with_current_vm,
};
use alloc::{boxed::Box, string::String};
use core::{borrow::Borrow, cell::UnsafeCell, fmt, mem::ManuallyDrop, ops::Deref, ptr::NonNull};

/// The error of a [`PyResult`](crate::PyResult): one pointer to an exception,
/// or to a recipe that builds the exception when something looks at it.
///
/// It is used like the `PyRef<PyBaseException>` that it stands for. Dropping it
/// and asking for its type never build anything. Everything else goes through
/// `Deref` or a conversion, which build the exception once and keep it.
pub struct PyBaseExceptionRef(NonNull<PyObject>);

const LAZY: usize = 1;
const _: () = assert!(align_of::<Head>() > LAZY && align_of::<PyObject>() > LAZY);
const _: () = assert!(size_of::<crate::PyResult<()>>() == size_of::<usize>());

#[repr(C)]
struct Head {
    typ: &'static Py<PyType>,
    built: OnceCell<PyRef<PyBaseException>>,
    vtable: &'static VTable,
}

struct VTable {
    /// Builds the exception of a recipe that others can still see.
    build: unsafe fn(NonNull<Head>, &VirtualMachine) -> PyRef<PyBaseException>,
    /// Frees an unbuilt recipe and builds its exception.
    consume: unsafe fn(NonNull<Head>, &VirtualMachine) -> PyRef<PyBaseException>,
    free: unsafe fn(NonNull<Head>),
}

impl<F: FnOnce(&VirtualMachine) -> PyRef<PyBaseException>> Recipe<F> {
    const VTABLE: VTable = VTable {
        build: Self::build,
        consume: Self::consume,
        free: Self::free,
    };

    unsafe fn build(head: NonNull<Head>, vm: &VirtualMachine) -> PyRef<PyBaseException> {
        // SAFETY: `head` is the first field of a `Recipe<F>`, whose pointer this is.
        let make = unsafe { &raw const (*head.cast::<Self>().as_ptr()).make };
        // SAFETY: `Head::built` lets one caller in at a time, and only once.
        let make = unsafe { (*UnsafeCell::raw_get(make)).take() };
        make.expect("a recipe is used once")(vm)
    }

    unsafe fn consume(head: NonNull<Head>, vm: &VirtualMachine) -> PyRef<PyBaseException> {
        let recipe = head.cast::<Self>();
        // SAFETY: the caller owns the recipe, and `built` holds nothing to drop.
        let make = unsafe { (&raw const (*recipe.as_ptr()).make).read() };
        // SAFETY: `lazy` took this memory, and nothing in it is left to drop.
        unsafe { recipe_memory::give_back(recipe) };
        make.into_inner().expect("a recipe is used once")(vm)
    }

    unsafe fn free(head: NonNull<Head>) {
        let recipe = head.cast::<Self>();
        // Dropping what the recipe holds can run Python code, which can make
        // another recipe, so this memory is given back only afterwards.
        // SAFETY: the caller owns the recipe, whose memory `lazy` took.
        unsafe {
            recipe.drop_in_place();
            recipe_memory::give_back(recipe);
        }
    }
}

#[repr(C)]
struct Recipe<F> {
    head: Head,
    /// Taken by the one call of `build`, which `Head::built` guards.
    make: UnsafeCell<Option<F>>,
}

/// Each thread keeps the memory of the last recipe it freed for its next one.
/// Recipes rarely outlive the call that made them, so one block is enough to
/// leave the allocator out of nearly every error.
mod recipe_memory {
    use alloc::alloc::{alloc, dealloc, handle_alloc_error};
    use core::{alloc::Layout, cell::Cell, ptr::NonNull};

    /// Fits the recipes of all errors that only have a type and a message.
    const BLOCK: Layout = match Layout::from_size_align(96, 8) {
        Ok(layout) => layout,
        Err(_) => unreachable!(),
    };

    struct Spare(Cell<Option<NonNull<u8>>>);

    impl Drop for Spare {
        fn drop(&mut self) {
            if let Some(block) = self.0.take() {
                // SAFETY: only `give_back` fills the slot, with a `BLOCK`.
                unsafe { dealloc(block.as_ptr(), BLOCK) }
            }
        }
    }

    std::thread_local! {
        static SPARE: Spare = const { Spare(Cell::new(None)) };
    }

    const fn layout<T>() -> Layout {
        let layout = Layout::new::<T>();
        if layout.size() <= BLOCK.size() && layout.align() <= BLOCK.align() {
            BLOCK
        } else {
            layout
        }
    }

    const fn fits<T>() -> bool {
        size_of::<T>() <= BLOCK.size() && align_of::<T>() <= BLOCK.align()
    }

    #[inline]
    pub(super) fn take<T>() -> NonNull<T> {
        const { assert!(size_of::<T>() != 0) };
        if fits::<T>()
            && let Ok(Some(block)) = SPARE.try_with(|spare| spare.0.take())
        {
            return block.cast();
        }
        let layout = layout::<T>();
        // SAFETY: the size is not zero.
        NonNull::new(unsafe { alloc(layout) })
            .unwrap_or_else(|| handle_alloc_error(layout))
            .cast()
    }

    /// # Safety
    /// `memory` came from `take::<T>`, and nothing in it is used again.
    #[inline]
    pub(super) unsafe fn give_back<T>(memory: NonNull<T>) {
        let memory = memory.cast::<u8>();
        let kept = fits::<T>()
            && SPARE
                .try_with(|spare| {
                    let empty = spare.0.get().is_none();
                    if empty {
                        spare.0.set(Some(memory));
                    }
                    empty
                })
                .unwrap_or(false);
        if !kept {
            // SAFETY: `take` allocated it with this layout.
            unsafe { dealloc(memory.as_ptr(), layout::<T>()) }
        }
    }
}

// SAFETY: a recipe holds what an exception could hold: object references and
// plain data (see the bounds of `PyBaseExceptionRef::lazy`). `make` is only
// touched by whoever initializes `built`, or by the owner that frees it.
cfg_select! {
    feature = "threading" => {
        unsafe impl Send for PyBaseExceptionRef {}
        unsafe impl Sync for PyBaseExceptionRef {}
    }
    _ => {}
}

impl PyBaseExceptionRef {
    #[inline]
    #[must_use]
    pub fn new(exc: PyRef<PyBaseException>) -> Self {
        Self(exc.into_object().into_raw())
    }

    /// An exception of type `typ` that `make` builds if it is needed.
    ///
    /// `make` runs at most once, on the thread that first looks at the
    /// exception and before any Python code can see it.
    pub fn lazy<F>(typ: &'static Py<PyType>, make: F) -> Self
    where
        F: FnOnce(&VirtualMachine) -> PyRef<PyBaseException> + PyThreadingConstraint + 'static,
    {
        let recipe = Recipe {
            head: Head {
                typ,
                built: OnceCell::new(),
                vtable: &Recipe::<F>::VTABLE,
            },
            make: UnsafeCell::new(Some(make)),
        };
        let memory = recipe_memory::take::<Recipe<F>>();
        // SAFETY: `take` returned memory for one `Recipe<F>`.
        unsafe { memory.write(recipe) };
        Self(memory.cast::<PyObject>().map_addr(|addr| addr | LAZY))
    }

    #[inline(always)]
    fn head(&self) -> Option<NonNull<Head>> {
        let addr = self.0.addr().get();
        (addr & LAZY != 0).then(|| {
            // SAFETY: a tagged pointer came from `lazy`.
            unsafe { NonNull::new_unchecked(self.0.as_ptr().map_addr(|addr| addr & !LAZY).cast()) }
        })
    }

    /// Whether the exception still has to be built.
    #[must_use]
    pub fn is_unbuilt(&self) -> bool {
        // SAFETY: the recipe lives as long as `self`.
        self.head()
            .is_some_and(|head| unsafe { head.as_ref() }.built.get().is_none())
    }

    /// # Safety
    /// The recipe must stay alive for `'a`.
    #[cold]
    unsafe fn built<'a>(recipe: NonNull<Head>) -> &'a PyRef<PyBaseException> {
        // SAFETY: the caller keeps the recipe alive.
        let head = unsafe { recipe.as_ref() };
        head.built.get_or_init(|| {
            // SAFETY: called by the one initializer of `built`.
            with_current_vm(|vm| unsafe { (head.vtable.build)(recipe, vm) })
        })
    }

    /// The exception itself.
    #[inline]
    #[must_use]
    pub fn into_exact(self) -> PyRef<PyBaseException> {
        if self.is_unbuilt() {
            with_current_vm(|vm| self.into_built(vm))
        } else {
            self.unwrap_built()
        }
    }

    /// [`into_exact`](Self::into_exact) for whoever has a `vm` at hand. Nothing
    /// else can see the recipe here, so this takes no lock.
    #[inline]
    #[must_use]
    pub fn into_built(self, vm: &VirtualMachine) -> PyRef<PyBaseException> {
        if self.is_unbuilt()
            && let Some(head) = self.head()
        {
            // SAFETY: the recipe is alive until `consume` takes it.
            let consume = unsafe { head.as_ref() }.vtable.consume;
            let _this = ManuallyDrop::new(self);
            // SAFETY: `self` owned the recipe, and nothing has built it.
            unsafe { consume(head, vm) }
        } else {
            self.unwrap_built()
        }
    }

    #[inline]
    fn unwrap_built(self) -> PyRef<PyBaseException> {
        match self.head() {
            // SAFETY: `self` owns the recipe, and nothing else points to it.
            Some(mut head) => unsafe { head.as_mut() }
                .built
                .take()
                .expect("the exception is built"),
            None => {
                let ptr = ManuallyDrop::new(self).0;
                // SAFETY: an untagged pointer is an owned exception.
                unsafe { PyObjectRef::from_raw(ptr).downcast_unchecked() }
            }
        }
    }

    #[must_use]
    pub fn into_object(self) -> PyObjectRef {
        self.into_exact().into_object()
    }

    /// The type. Never builds the exception.
    #[inline]
    #[must_use]
    pub fn class(&self) -> &Py<PyType> {
        match self.head() {
            Some(head) => {
                // SAFETY: the recipe lives as long as `self`.
                let head = unsafe { head.as_ref() };
                head.built.get().map_or(head.typ, |exc| exc.class())
            }
            None => (**self).class(),
        }
    }

    /// Never builds the exception.
    #[inline]
    #[must_use]
    pub fn fast_isinstance(&self, cls: &Py<PyType>) -> bool {
        self.class().fast_issubclass(cls)
    }
}

impl Drop for PyBaseExceptionRef {
    #[inline]
    fn drop(&mut self) {
        match self.head() {
            // SAFETY: `self` owns the recipe.
            Some(head) => unsafe { (head.as_ref().vtable.free)(head) },
            // SAFETY: an untagged pointer is an owned exception.
            None => drop(unsafe { PyObjectRef::from_raw(self.0) }),
        }
    }
}

impl Deref for PyBaseExceptionRef {
    type Target = Py<PyBaseException>;
    #[inline]
    fn deref(&self) -> &Self::Target {
        match self.head() {
            // SAFETY: the recipe lives as long as `self`.
            Some(head) => unsafe { Self::built(head) },
            // SAFETY: an untagged pointer is an owned exception.
            None => unsafe { self.0.cast().as_ref() },
        }
    }
}

impl Clone for PyBaseExceptionRef {
    fn clone(&self) -> Self {
        Self::new((**self).to_owned())
    }
}

impl fmt::Debug for PyBaseExceptionRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_unbuilt() {
            write!(f, "<unbuilt {}>", self.class().slot_name())
        } else {
            self.as_object().fmt(f)
        }
    }
}

/// What an exception can take as its message.
///
/// Text builds the exception at once. A closure makes the text only if the
/// exception turns out to be needed. That costs a raise a little, so use it
/// where native code drops nearly all of the errors, such as a check whether an
/// object supports a protocol.
///
/// ```ignore
/// vm.new_type_error("expected a number")
/// vm.new_type_error(format!("expected {n} arguments"))
/// vm.new_type_error(move || format!("{} is not a sequence", cls.slot_name()))
/// ```
pub trait ExceptionMessage {
    /// An exception of type `typ` that `build` makes from the message.
    #[doc(hidden)]
    fn into_exception<B>(
        self,
        typ: &'static Py<PyType>,
        vm: &VirtualMachine,
        build: B,
    ) -> PyBaseExceptionRef
    where
        B: FnOnce(Wtf8Buf, &VirtualMachine) -> PyRef<PyBaseException>
            + PyThreadingConstraint
            + 'static;
}

impl<F, R> ExceptionMessage for F
where
    F: FnOnce() -> R + PyThreadingConstraint + 'static,
    R: Into<Wtf8Buf>,
{
    #[inline]
    fn into_exception<B>(
        self,
        typ: &'static Py<PyType>,
        _vm: &VirtualMachine,
        build: B,
    ) -> PyBaseExceptionRef
    where
        B: FnOnce(Wtf8Buf, &VirtualMachine) -> PyRef<PyBaseException>
            + PyThreadingConstraint
            + 'static,
    {
        PyBaseExceptionRef::lazy(typ, move |vm| build(self().into(), vm))
    }
}

macro_rules! text_message {
    ($($t:ty),*) => {$(
        impl ExceptionMessage for $t {
            #[inline]
            fn into_exception<B>(
                self,
                _typ: &'static Py<PyType>,
                vm: &VirtualMachine,
                build: B,
            ) -> PyBaseExceptionRef
            where
                B: FnOnce(Wtf8Buf, &VirtualMachine) -> PyRef<PyBaseException>
                    + PyThreadingConstraint
                    + 'static,
            {
                PyBaseExceptionRef::new(build(self.into(), vm))
            }
        }
    )*};
}
text_message!(&str, String, Box<Wtf8>, Wtf8Buf, ascii::AsciiString);

// There is no `From<PyRef<PyBaseException>>`: a second `From` for the error of
// `PyResult` would leave the error type of `(|| { f()?; Ok(()) })()?` open.
impl<T: crate::PyPayload + crate::class::PyClassDef> FromSubclassRef<T> for PyBaseExceptionRef {
    #[inline]
    fn from_subclass_ref(exc: PyRef<T>) -> Self {
        Self::new(PyRef::from_subclass_ref(exc))
    }
}
impl From<PyBaseExceptionRef> for PyRef<PyBaseException> {
    fn from(exc: PyBaseExceptionRef) -> Self {
        exc.into_exact()
    }
}
impl From<PyBaseExceptionRef> for PyObjectRef {
    fn from(exc: PyBaseExceptionRef) -> Self {
        exc.into_object()
    }
}
impl Borrow<PyObject> for PyBaseExceptionRef {
    fn borrow(&self) -> &PyObject {
        (**self).as_object()
    }
}
impl AsRef<PyObject> for PyBaseExceptionRef {
    fn as_ref(&self) -> &PyObject {
        (**self).as_object()
    }
}
impl AsRef<Py<PyBaseException>> for PyBaseExceptionRef {
    fn as_ref(&self) -> &Py<PyBaseException> {
        self
    }
}
impl ToPyObject for PyBaseExceptionRef {
    fn to_pyobject(self, _vm: &VirtualMachine) -> PyObjectRef {
        self.into_object()
    }
}
impl TryFromObject for PyBaseExceptionRef {
    fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> crate::PyResult<Self> {
        PyRef::<PyBaseException>::try_from_object(vm, obj).map(Self::new)
    }
}
// SAFETY: visits the exception that this owns, once it is built.
unsafe impl Traverse for PyBaseExceptionRef {
    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        if !self.is_unbuilt() {
            tracer_fn(self.as_object());
        }
    }
}
