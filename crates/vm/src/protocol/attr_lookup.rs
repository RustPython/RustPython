//! The result of an attribute lookup, which keeps a plain miss apart from an
//! exception.

use core::{mem::ManuallyDrop, ptr::NonNull};

use crate::{
    AsObject, Py, PyObject, PyObjectRef, PyResult, VirtualMachine,
    builtins::{PyBaseExceptionRef, PyStr},
};

/// Builds the exception for an attribute that a `getattro` slot did not find.
///
/// It takes the object and the name that the slot was called with. Both are
/// still at hand where the slot was called, so a miss does not have to own
/// them.
pub type MissingAttrFn = fn(&PyObject, &Py<PyStr>, &VirtualMachine) -> PyBaseExceptionRef;

/// The function of a miss, kept in a static so that its address is aligned.
#[repr(align(8))]
pub struct MissingAttr(pub MissingAttrFn);

/// Why a `getattro` slot returned no attribute.
///
/// - A miss: nothing was found, and no exception exists yet. Made by
///   [`AttrLookupError::missing`].
/// - An exception that code run by the lookup raised. This can be an
///   `AttributeError` too, for example from a property. Made by `?` or `From`.
///
/// A slot that hands the lookup to another object must not pass on that
/// object's miss, since its function would be called with the wrong object.
/// [`PyObject::get_attr`] raises it on the spot instead.
///
/// The two are told apart by the low bit of one pointer. An enum would be two
/// words, and [`AttrLookupResult`] would then be returned through memory, while
/// this keeps it in registers like [`PyResult`].
#[derive(Debug)]
pub struct AttrLookupError(NonNull<PyObject>);

enum Kind {
    Missing(&'static MissingAttr),
    Raised(PyBaseExceptionRef),
}

const TAG: usize = 1;
const _: () = assert!(align_of::<PyObject>() > TAG && align_of::<MissingAttr>() > TAG);

impl Drop for AttrLookupError {
    #[inline]
    fn drop(&mut self) {
        if self.0.addr().get() & TAG == 0 {
            // SAFETY: an untagged pointer is an owned exception reference.
            drop(unsafe { PyObjectRef::from_raw(self.0) });
        }
    }
}

/// What a `getattro` slot returns. It is the same size as [`PyResult`].
pub type AttrLookupResult = Result<PyObjectRef, AttrLookupError>;

const _: () = assert!(size_of::<AttrLookupResult>() == size_of::<PyResult>());

impl From<PyBaseExceptionRef> for AttrLookupError {
    #[inline]
    fn from(exc: PyBaseExceptionRef) -> Self {
        Self(exc.into_object().into_raw())
    }
}

impl AttrLookupError {
    /// A miss. `missing` builds the exception if the caller turns out to need it.
    #[inline]
    #[must_use]
    pub fn missing(missing: &'static MissingAttr) -> Self {
        Self(
            NonNull::from(missing)
                .cast::<PyObject>()
                .map_addr(|addr| addr | TAG),
        )
    }

    #[inline]
    fn into_kind(self) -> Kind {
        let ptr = ManuallyDrop::new(self).0;
        if ptr.addr().get() & TAG == 0 {
            // SAFETY: an untagged pointer is an owned exception reference.
            Kind::Raised(unsafe { PyObjectRef::from_raw(ptr).downcast_unchecked() })
        } else {
            let ptr = ptr
                .as_ptr()
                .map_addr(|addr| addr & !TAG)
                .cast::<MissingAttr>();
            // SAFETY: a tagged pointer came from a `&'static MissingAttr`.
            Kind::Missing(unsafe { &*ptr })
        }
    }

    /// `obj` and `name` are what the slot was called with.
    pub fn into_exception(
        self,
        obj: &PyObject,
        name: &Py<PyStr>,
        vm: &VirtualMachine,
    ) -> PyBaseExceptionRef {
        match self.into_kind() {
            Kind::Missing(missing) => (missing.0)(obj, name, vm),
            Kind::Raised(exc) => exc,
        }
    }

    /// Replaces the exception that a miss would build.
    #[must_use]
    pub fn or_missing(self, missing: &'static MissingAttr) -> Self {
        match self.into_kind() {
            Kind::Missing(_) => Self::missing(missing),
            Kind::Raised(exc) => exc.into(),
        }
    }
}

/// The two ways to read an [`AttrLookupResult`].
pub trait AttrLookup: Sized {
    /// A miss is an exception, as in `obj.name`.
    ///
    /// `obj` and `name` are what the slot was called with.
    fn or_raise(self, obj: &PyObject, name: &Py<PyStr>, vm: &VirtualMachine) -> PyResult;

    /// A miss is `None`, and so is a raised `AttributeError`, as in
    /// `hasattr(obj, name)`.
    fn optional(self, vm: &VirtualMachine) -> PyResult<Option<PyObjectRef>>;
}

impl AttrLookup for AttrLookupResult {
    #[inline]
    fn or_raise(self, obj: &PyObject, name: &Py<PyStr>, vm: &VirtualMachine) -> PyResult {
        self.map_err(|err| err.into_exception(obj, name, vm))
    }

    #[inline]
    fn optional(self, vm: &VirtualMachine) -> PyResult<Option<PyObjectRef>> {
        match self {
            Ok(attr) => Ok(Some(attr)),
            Err(err) => match err.into_kind() {
                Kind::Missing(_) => Ok(None),
                Kind::Raised(exc) if exc.fast_isinstance(vm.ctx.exceptions.attribute_error) => {
                    Ok(None)
                }
                Kind::Raised(exc) => Err(exc),
            },
        }
    }
}
