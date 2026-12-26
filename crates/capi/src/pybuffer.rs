use crate::PyObject;
use crate::pystate::with_vm;
use crate::util::FfiPtrExt;
use alloc::borrow::Cow;
use alloc::ffi::CString;
use core::ffi::{c_char, c_int, c_void};
use core::ptr::{self, NonNull};
use rustpython_vm::protocol::{BufferFlags, PyBuffer};

#[repr(C)]
#[derive(Default)]
pub struct Py_buffer {
    pub buf: *mut c_void,
    pub obj: *mut PyObject,
    pub len: isize,
    pub itemsize: isize,
    pub readonly: c_int,
    pub ndim: c_int,
    pub format: *mut c_char,
    pub shape: *mut isize,
    pub strides: *mut isize,
    pub suboffsets: *mut isize,
    pub internal: *mut c_void,
}

impl Py_buffer {
    fn is_contiguous_for_order(&self, order: u8) -> bool {
        let desc = unsafe { &(&*self.internal.cast::<BufferInternal>()).buffer.desc };
        if desc.len == 0 || desc.ndim() <= 1 {
            return true;
        }

        if desc.has_suboffsets() {
            return false;
        }

        match order {
            b'C' => desc.is_contiguous(),
            b'F' => desc.is_fortran_contiguous(),
            b'A' => desc.is_contiguous() || desc.is_fortran_contiguous(),
            _ => false,
        }
    }
}

#[allow(dead_code)]
struct BufferInternal {
    buffer: PyBuffer,
    format: Option<CString>,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_FillContiguousStrides(
    ndim: c_int,
    shape: *mut isize,
    strides: *mut isize,
    itemsize: c_int,
    order: c_char,
) {
    if ndim <= 0 {
        return;
    }
    let ndim = ndim as usize;
    let mut stride = itemsize as isize;

    if order == b'F' as c_char {
        for index in 0..ndim {
            unsafe { strides.add(index).write(stride) };
            let dimension = unsafe { shape.add(index).read() };
            stride = stride.wrapping_mul(dimension);
        }
    } else {
        for index in (0..ndim).rev() {
            unsafe { strides.add(index).write(stride) };
            let dimension = unsafe { shape.add(index).read() };
            stride = stride.wrapping_mul(dimension);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CheckBuffer(obj: *mut PyObject) -> c_int {
    with_vm(|_vm| c_int::from(unsafe { obj.assume_borrowed() }.check_buffer()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetBuffer(
    obj: *mut PyObject,
    view: *mut Py_buffer,
    flags: c_int,
) -> c_int {
    with_vm(|vm| {
        let obj = unsafe { obj.assume_borrowed() };
        let flags = BufferFlags::from_bits_retain(flags as u32);
        let buffer = PyBuffer::from_object(vm, obj, flags)?;

        if flags.contains(BufferFlags::WRITABLE) && buffer.desc.readonly {
            return Err(vm.new_buffer_error("Object is not writable"));
        }

        let format = flags
            .contains(BufferFlags::FORMAT)
            .then(|| {
                CString::new(&*buffer.desc.format)
                    .map_err(|_| vm.new_system_error("buffer format contains NUL"))
            })
            .transpose()?;

        let shape = if flags.contains(BufferFlags::ND) {
            buffer.desc.shape().as_ptr().cast_mut()
        } else {
            ptr::null_mut()
        };

        let strides = if flags.contains(BufferFlags::STRIDES) {
            buffer.desc.strides().as_ptr().cast_mut()
        } else {
            ptr::null_mut()
        };

        let suboffsets = if flags.contains(BufferFlags::INDIRECT) {
            buffer.desc.suboffsets().as_ptr().cast_mut()
        } else {
            ptr::null_mut()
        };

        let mut buffer_view = Py_buffer {
            len: buffer.desc.len as _,
            itemsize: buffer.desc.itemsize as _,
            readonly: buffer.desc.readonly.into(),
            ndim: buffer.desc.ndim() as _,
            format: format.as_ref().map_or_default(|s| s.as_ptr().cast_mut()),
            shape,
            strides,
            suboffsets,
            ..Default::default()
        };

        let c_contig = buffer.desc.is_contiguous();
        let f_contig = buffer.desc.is_fortran_contiguous();

        if flags.contains(BufferFlags::C_CONTIGUOUS) && !c_contig {
            return Err(vm.new_buffer_error("Object is not C-contiguous"));
        }
        if flags.contains(BufferFlags::F_CONTIGUOUS) && !f_contig {
            return Err(vm.new_buffer_error("Object is not Fortran-contiguous"));
        }
        if flags.contains(BufferFlags::ANY_CONTIGUOUS) && !(c_contig || f_contig) {
            return Err(vm.new_buffer_error("Object is not contiguous"));
        }

        buffer_view.obj = obj.as_raw().cast_mut();
        buffer_view.buf = unsafe {
            buffer
                .obj_bytes()
                .as_ptr()
                .cast_mut()
                .offset(buffer.desc.offset)
        }
        .cast();
        buffer_view.internal = Box::into_raw(Box::new(BufferInternal { buffer, format })).cast();

        unsafe {
            ptr::replace(view, buffer_view);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_Release(view: *mut Py_buffer) {
    let view = unsafe { &mut *view };
    let internal = unsafe {
        NonNull::new(view.internal.cast::<BufferInternal>()).map(|ptr| Box::from_non_null(ptr))
    };
    drop(internal);
    core::mem::take(view);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_IsContiguous(view: *const Py_buffer, fort: c_char) -> c_int {
    unsafe { &*view }
        .is_contiguous_for_order((fort as u8).to_ascii_uppercase())
        .into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_GetPointer(
    view: *const Py_buffer,
    indices: *const isize,
) -> *mut c_void {
    with_vm(|vm| {
        let view = unsafe { &*view };

        if view.strides.is_null() && view.shape.is_null() {
            let i0 = unsafe { *indices };
            let delta = i0
                .checked_mul(view.itemsize)
                .ok_or_else(|| vm.new_system_error("index * itemsize overflow"))?;
            return unsafe { Ok(view.buf.cast::<u8>().offset(delta).cast()) };
        }

        let ndim: usize = view
            .ndim
            .try_into()
            .map_err(|_| vm.new_system_error("view.ndim does not fit usize"))?;

        let idx = unsafe { core::slice::from_raw_parts(indices, ndim) };

        let strides: Cow<'_, _> = unsafe { view.strides.as_ref() }.map_or_else(
            || {
                let shape = unsafe { core::slice::from_raw_parts(view.shape, ndim) };
                let mut strides = vec![0; shape.len()];
                let mut stride = view.itemsize;
                for (ix, dim) in shape.iter().copied().enumerate().rev() {
                    strides[ix] = stride;
                    stride = stride
                        .checked_mul(dim)
                        .ok_or_else(|| vm.new_system_error("stride overflow"))?;
                }
                Ok(strides.into())
            },
            |strides| unsafe { Ok(core::slice::from_raw_parts(strides, ndim).into()) },
        )?;

        let suboffsets = unsafe {
            view.suboffsets
                .as_ref()
                .map(|suboffsets| core::slice::from_raw_parts(suboffsets, ndim))
        };

        let mut ptr_u8 = view.buf.cast::<u8>();
        for (dim, index) in idx.iter().enumerate() {
            let delta = index
                .checked_mul(strides[dim])
                .ok_or_else(|| vm.new_system_error("index * stride overflow"))?;
            ptr_u8 = unsafe { ptr_u8.offset(delta) };
            if let Some(suboffsets) = suboffsets {
                let suboffset = suboffsets[dim];
                if suboffset >= 0 {
                    let inner = unsafe { core::ptr::read_unaligned(ptr_u8.cast::<*mut u8>()) };
                    ptr_u8 = unsafe { inner.offset(suboffset) };
                }
            }
        }

        Ok(ptr_u8.cast())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_ToContiguous(
    buf: *mut c_void,
    view: *const Py_buffer,
    len: isize,
    order: c_char,
) -> c_int {
    with_vm(|vm| {
        let view = unsafe { &*view };

        if !view.is_contiguous_for_order((order as u8).to_ascii_uppercase()) {
            return Err(vm.new_buffer_error(
                "PyBuffer_ToContiguous only supports contiguous exported buffers",
            ));
        }

        if len != view.len {
            return Err(vm.new_buffer_error("len must match view->len"));
        }

        let len: usize = len
            .try_into()
            .map_err(|_| vm.new_system_error("buffer len does not fit usize"))?;

        let src = unsafe { core::slice::from_raw_parts(view.buf.cast::<u8>(), len) };
        let dst = unsafe { core::slice::from_raw_parts_mut(buf.cast::<u8>(), len) };

        dst.copy_from_slice(src);
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBuffer_FromContiguous(
    view: *const Py_buffer,
    buf: *const c_void,
    len: isize,
    order: c_char,
) -> c_int {
    with_vm(|vm| {
        let view = unsafe { &*view };

        if view.readonly != 0 {
            return Err(vm.new_buffer_error("cannot write into readonly buffer"));
        }

        if !view.is_contiguous_for_order((order as u8).to_ascii_uppercase()) {
            return Err(vm.new_buffer_error(
                "PyBuffer_FromContiguous only supports contiguous exported buffers",
            ));
        }

        let len: usize = len
            .min(view.len)
            .try_into()
            .map_err(|_| vm.new_system_error("len does not fit usize"))?;

        let src = unsafe { core::slice::from_raw_parts(buf.cast::<u8>(), len) };
        let dst = unsafe { core::slice::from_raw_parts_mut(view.buf.cast::<u8>(), len) };
        dst.copy_from_slice(src);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::{PyBuffer_FillContiguousStrides, PyObject_CheckBuffer};
    use pyo3::buffer::PyBuffer;
    use pyo3::prelude::*;
    use pyo3::types::{PyByteArray, PyBytes, PyMemoryView};
    use rustpython_vm::{AsObject, vm::thread::with_current_vm};

    #[test]
    fn object_check_buffer() {
        Python::attach(|py| {
            with_current_vm(|vm| {
                let bytes = vm.ctx.new_bytes(b"hello".to_vec());
                let bytearray = vm.ctx.new_bytearray(b"hello".to_vec());
                let list = vm.ctx.new_list(Vec::new());

                assert_eq!(
                    unsafe { PyObject_CheckBuffer(bytes.as_object().as_raw().cast_mut()) },
                    1
                );
                assert_eq!(
                    unsafe { PyObject_CheckBuffer(bytearray.as_object().as_raw().cast_mut()) },
                    1
                );
                assert_eq!(
                    unsafe { PyObject_CheckBuffer(list.as_object().as_raw().cast_mut()) },
                    0
                );
                assert_eq!(
                    unsafe { PyObject_CheckBuffer(vm.ctx.none.as_object().as_raw().cast_mut()) },
                    0
                );

                let source = PyBytes::new(py, b"released");
                let view = PyMemoryView::from(source.as_any()).unwrap();
                view.call_method0("release").unwrap();
                assert_eq!(unsafe { PyObject_CheckBuffer(view.as_ptr().cast()) }, 1);
            });
        });
    }

    #[test]
    fn fill_contiguous_strides() {
        let shape = [2isize, 3, 4];
        let mut strides = [0; 3];

        unsafe {
            PyBuffer_FillContiguousStrides(
                3,
                shape.as_ptr() as *mut _,
                strides.as_mut_ptr(),
                2,
                b'C' as _,
            );
        }
        assert_eq!(strides, [24, 8, 2]);

        unsafe {
            PyBuffer_FillContiguousStrides(
                3,
                shape.as_ptr() as *mut _,
                strides.as_mut_ptr(),
                2,
                b'F' as _,
            );
        }
        assert_eq!(strides, [2, 4, 12]);

        unsafe {
            PyBuffer_FillContiguousStrides(
                3,
                shape.as_ptr() as *mut _,
                strides.as_mut_ptr(),
                2,
                b'X' as _,
            );
        }
        assert_eq!(strides, [24, 8, 2]);

        let shape = [2isize, 0, 4];

        unsafe {
            PyBuffer_FillContiguousStrides(
                3,
                shape.as_ptr() as *mut _,
                strides.as_mut_ptr(),
                2,
                b'C' as _,
            );
        }
        assert_eq!(strides, [0, 8, 2]);

        unsafe {
            PyBuffer_FillContiguousStrides(
                3,
                shape.as_ptr() as *mut _,
                strides.as_mut_ptr(),
                2,
                b'F' as _,
            );
        }
        assert_eq!(strides, [2, 4, 0]);

        let mut overlapping = [2isize, 3, 4];
        unsafe {
            PyBuffer_FillContiguousStrides(
                3,
                overlapping.as_mut_ptr(),
                overlapping.as_mut_ptr(),
                2,
                b'C' as _,
            );
        }
        assert_eq!(overlapping, [16, 4, 2]);

        unsafe {
            PyBuffer_FillContiguousStrides(
                -1,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                2,
                b'C' as _,
            );
        }

        unsafe {
            PyBuffer_FillContiguousStrides(
                0,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                2,
                b'C' as _,
            );
        }
    }

    #[test]
    fn object_getbuffer_basic_and_release() {
        Python::attach(|py| {
            let bytes = PyBytes::new(py, b"hello");
            let buffer = PyBuffer::<u8>::get(&bytes).unwrap();
            assert_eq!(buffer.dimensions(), 1);
            assert_eq!(buffer.item_count(), 5);
            assert_eq!(buffer.to_vec(py).unwrap(), b"hello");
        });
    }

    #[test]
    fn contiguous_copy_roundtrip() {
        Python::attach(|py| {
            let src = PyBytes::new(py, b"abcde");
            let buffer = PyBuffer::<u8>::get(&src).unwrap();
            let mut out = [0u8; 5];
            buffer.copy_to_slice(py, &mut out).unwrap();
            assert_eq!(&out, b"abcde");
        });
    }

    #[test]
    fn is_contiguous_and_get_pointer() {
        Python::attach(|py| {
            let bytes = PyBytes::new(py, b"xyz");
            let buffer = PyBuffer::<u8>::get(&bytes).unwrap();
            assert!(buffer.is_c_contiguous());

            let p = buffer.get_ptr(&[1]);
            assert!(!p.is_null());
            unsafe { assert_eq!(*(p.cast::<u8>()), b'y') };
        });
    }

    #[test]
    fn writable_bytearray() {
        Python::attach(|py| {
            let bytearray = PyByteArray::new(py, b"hello");
            let buffer = PyBuffer::<u8>::get(&bytearray).unwrap();
            assert_eq!(buffer.dimensions(), 1);
            assert_eq!(buffer.item_count(), 5);
            // SAFETY: There are no other references to the buffer.
            unsafe { buffer.as_slice_ptr().unwrap().as_mut()[0] = b'H' };
            drop(buffer);
            assert_eq!(bytearray.to_vec(), b"Hello");
        });
    }
}
