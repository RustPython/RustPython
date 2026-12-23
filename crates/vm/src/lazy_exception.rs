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
    build: unsafe fn(NonNull<Self>, &VirtualMachine) -> PyRef<PyBaseException>,
    free: unsafe fn(NonNull<Self>),
}

#[repr(C)]
struct Recipe<F> {
    head: Head,
    /// Taken by the one call of `build`, which `Head::built` guards.
    make: UnsafeCell<Option<F>>,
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
        unsafe fn build<F>(head: NonNull<Head>, vm: &VirtualMachine) -> PyRef<PyBaseException>
        where
            F: FnOnce(&VirtualMachine) -> PyRef<PyBaseException>,
        {
            // SAFETY: `head` is the first field of a `Recipe<F>`, whose pointer this is.
            let make = unsafe { &raw const (*head.cast::<Recipe<F>>().as_ptr()).make };
            // SAFETY: `Head::built` lets one caller in at a time, and only once.
            let make = unsafe { (*UnsafeCell::raw_get(make)).take() };
            let make = make.expect("a recipe is used once");
            make(vm)
        }
        unsafe fn free<F>(head: NonNull<Head>) {
            // SAFETY: `lazy` leaked this box, and the caller owns it.
            drop(unsafe { Box::from_raw(head.as_ptr().cast::<Recipe<F>>()) });
        }
        let recipe = Box::new(Recipe {
            head: Head {
                typ,
                built: OnceCell::new(),
                build: build::<F>,
                free: free::<F>,
            },
            make: UnsafeCell::new(Some(make)),
        });
        Self(
            NonNull::from(Box::leak(recipe))
                .cast::<PyObject>()
                .map_addr(|addr| addr | LAZY),
        )
    }

    #[inline(always)]
    fn head(&self) -> Option<NonNull<Head>> {
        let addr = self.0.addr().get();
        (addr & LAZY != 0).then(|| {
            // SAFETY: a tagged pointer came from a box in `lazy`.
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
            with_current_vm(|vm| unsafe { (head.build)(recipe, vm) })
        })
    }

    /// The exception itself.
    #[must_use]
    pub fn into_exact(self) -> PyRef<PyBaseException> {
        match self.head() {
            Some(mut head) => {
                // SAFETY: `self` owns the recipe, and nothing else points to it.
                let head = unsafe {
                    Self::built(head);
                    head.as_mut()
                };
                head.built.take().expect("just built")
            }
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
            Some(head) => unsafe { (head.as_ref().free)(head) },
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

/// What an exception can take as its message: text, or a closure that makes the
/// text if the exception turns out to be needed.
///
/// ```ignore
/// vm.new_type_error("expected a number")
/// vm.new_type_error(format!("expected {n} arguments"))
/// vm.new_type_error(move || format!("'{}' is not a sequence", cls.slot_name()))
/// ```
pub trait ExceptionMessage {
    type Message: LazyMessage;
    fn into_message(self) -> Self::Message;
}

pub trait LazyMessage: PyThreadingConstraint + 'static {
    fn build(self) -> Wtf8Buf;
}

impl LazyMessage for Wtf8Buf {
    fn build(self) -> Wtf8Buf {
        self
    }
}

impl<F: FnOnce() -> R + PyThreadingConstraint + 'static, R: Into<Wtf8Buf>> LazyMessage for F {
    fn build(self) -> Wtf8Buf {
        self().into()
    }
}

impl<F: FnOnce() -> R + PyThreadingConstraint + 'static, R: Into<Wtf8Buf>> ExceptionMessage for F {
    type Message = F;
    #[inline]
    fn into_message(self) -> F {
        self
    }
}

macro_rules! text_message {
    ($($t:ty),*) => {$(
        impl ExceptionMessage for $t {
            type Message = Wtf8Buf;
            #[inline]
            fn into_message(self) -> Wtf8Buf {
                self.into()
            }
        }
    )*};
}
text_message!(&str, String, Box<Wtf8>, Wtf8Buf, ascii::AsciiString);

// There is no `From<PyRef<PyBaseException>>`: a second `From` for the error of
// `PyResult` would leave the error type of `(|| { f()?; Ok(()) })()?` open.
impl<T: crate::PyPayload + crate::class::StaticType> FromSubclassRef<T> for PyBaseExceptionRef {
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
