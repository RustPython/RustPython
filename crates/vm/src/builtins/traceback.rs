use super::{PyList, PyType};
use crate::{
    AsObject, Context, Py, PyPayload, PyRef, PyResult, VirtualMachine, class::PyClassImpl,
    frame::FrameObjectRef, function::PySetterValue, types::Constructor,
};
use rustpython_common::lock::PyMutex;
use rustpython_compiler_core::OneIndexed;

#[pyclass(module = false, name = "traceback", traverse)]
#[derive(Debug)]
pub struct PyTraceback {
    pub next: PyMutex<Option<PyTracebackRef>>,
    #[pymember(name = "tb_frame", audit_read)]
    pub frame: FrameObjectRef,
    #[pymember(name = "tb_lasti")]
    #[pytraverse(skip)]
    pub lasti: i32,
    #[pytraverse(skip)]
    pub lineno: OneIndexed,
}

pub(crate) type PyTracebackRef = PyRef<PyTraceback>;

impl PyPayload for PyTraceback {
    // The fields drop in the order that `clear` takes them out. Leave `clear` to
    // the cycle collector, so that an ordinary drop needs no `Vec`.
    const CLEAR_ON_DEALLOC: bool = false;

    #[inline]
    fn class(ctx: &Context) -> &'static Py<PyType> {
        ctx.types.traceback_type
    }
}

impl PyTraceback {
    #[must_use]
    pub const fn new(
        next: Option<PyRef<Self>>,
        frame: FrameObjectRef,
        lasti: i32,
        lineno: OneIndexed,
    ) -> Self {
        Self {
            next: PyMutex::new(next),
            frame,
            lasti,
            lineno,
        }
    }
}

#[pyclass(with(Constructor), flags(IMMUTABLETYPE))]
impl Py<PyTraceback> {
    #[pygetset]
    fn tb_lineno(&self) -> usize {
        self.lineno.get()
    }

    #[pygetset]
    fn tb_next(&self) -> Option<PyRef<PyTraceback>> {
        self.next.lock().as_ref().cloned()
    }

    #[pymethod]
    fn __dir__(&self, vm: &VirtualMachine) -> PyList {
        PyList::from(
            ["tb_frame", "tb_next", "tb_lasti", "tb_lineno"]
                .iter()
                .map(|&s| vm.ctx.new_str(s).into())
                .collect::<Vec<_>>(),
        )
    }

    #[pygetset(setter)]
    fn set_tb_next(
        zelf: &Self,
        value: PySetterValue<Option<PyRef<PyTraceback>>>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let value = match value {
            PySetterValue::Assign(v) => v,
            PySetterValue::Delete => {
                return Err(vm.new_type_error("can't delete tb_next attribute"));
            }
        };
        if let Some(ref new_next) = value {
            let mut cursor = new_next.clone();
            loop {
                if cursor.is(zelf) {
                    return Err(vm.new_value_error("traceback loop detected"));
                }
                let next = cursor.next.lock().clone();
                match next {
                    Some(n) => cursor = n,
                    None => break,
                }
            }
        }
        // Dropping the old chain can finalize a frame whose locals reenter
        // this traceback. Publish the replacement before releasing the lock.
        let _old = core::mem::replace(&mut *zelf.next.lock(), value);
        Ok(())
    }
}

#[derive(FromArgs)]
pub struct TracebackArgs {
    #[pyarg(any)]
    tb_next: Option<PyRef<PyTraceback>>,
    #[pyarg(any)]
    tb_frame: FrameObjectRef,
    #[pyarg(any)]
    tb_lasti: i32,
    #[pyarg(any)]
    tb_lineno: usize,
}

impl Constructor for PyTraceback {
    type Args = TracebackArgs;

    fn py_new(_cls: &Py<PyType>, args: Self::Args, vm: &VirtualMachine) -> PyResult<Self> {
        let lineno = OneIndexed::new(args.tb_lineno)
            .ok_or_else(|| vm.new_value_error("lineno must be positive"))?;
        Ok(Self::new(
            args.tb_next,
            args.tb_frame,
            args.tb_lasti,
            lineno,
        ))
    }
}

impl PyTracebackRef {
    pub fn iter(&self) -> impl Iterator<Item = Self> {
        core::iter::successors(Some(self.clone()), |tb| tb.next.lock().clone())
    }
}

pub(crate) fn init(context: &'static Context) {
    PyTraceback::extend_class(context, context.types.traceback_type);
}

#[cfg(feature = "serde")]
impl serde::Serialize for PyTraceback {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut struc = s.serialize_struct("PyTraceback", 3)?;
        struc.serialize_field("name", self.frame.iframe().code().obj_name.as_str())?;
        struc.serialize_field("lineno", &self.lineno.get())?;
        struc.serialize_field(
            "filename",
            &self.frame.iframe().code().source_path().to_string_lossy(),
        )?;
        struc.end()
    }
}
