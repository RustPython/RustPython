use alloc::borrow::Cow;
use core::ops::{Deref, Range};
use core::sync::atomic::Ordering;
use std::collections::HashMap;

use rustpython_common::{
    ascii,
    borrow::BorrowedValue,
    encodings::{
        CodecContext, DecodeContext, DecodeErrorHandler, EncodeContext, EncodeErrorHandler,
        EncodeReplace, StrBuffer, StrSize, errors,
    },
    lock::{OnceCell, PyRwLock},
    str::StrKind,
    wtf8::{CodePoint, Wtf8, Wtf8Buf},
};

use crate::{
    AsObject, Context, Py, PyObject, PyObjectRef, PyPayload, PyResult, TryFromObject,
    VirtualMachine,
    builtins::{
        PyBaseExceptionRef, PyByteArray, PyBytes, PyBytesRef, PyMemoryView, PyStr, PyStrRef,
        PyTuple, PyTupleRef, PyUtf8Str, PyUtf8StrRef, str_writer,
    },
    convert::ToPyObject,
    function::{ArgBytesLike, ArgNulFreeStr, OptionalArg, PyMethodDef},
    protocol::{BufferFlags, PyBuffer},
    types::AsBuffer,
};

pub struct CodecsRegistry {
    inner: PyRwLock<RegistryInner>,
}

struct RegistryInner {
    search_path: Vec<PyObjectRef>,
    search_cache: HashMap<String, PyCodec>,
    errors: HashMap<String, PyObjectRef>,
}

pub(crate) const DEFAULT_ENCODING: &str = "utf-8";

/// The two optional Clinic string arguments shared by the public codec APIs.
/// Omitting either argument selects its default; passing None is not allowed.
#[derive(FromArgs)]
pub(crate) struct TextCodecArgs {
    #[pyarg(any, optional, py_default = "'utf-8'")]
    encoding: OptionalArg<ArgNulFreeStr>,
    #[pyarg(any, optional, py_default = "'strict'")]
    errors: OptionalArg<ArgNulFreeStr>,
}

impl TextCodecArgs {
    #[inline]
    pub(crate) fn into_parts(self) -> (Option<PyUtf8StrRef>, Option<PyUtf8StrRef>) {
        (
            self.encoding
                .into_option()
                .map(ArgNulFreeStr::into_utf8_ref),
            self.errors.into_option().map(ArgNulFreeStr::into_utf8_ref),
        )
    }
}

#[derive(Clone)]
#[repr(transparent)]
pub struct PyCodec(PyTupleRef);

impl PyCodec {
    #[inline]
    pub fn from_tuple(tuple: PyTupleRef) -> Result<Self, PyTupleRef> {
        if tuple.as_slice().len() == 4 {
            Ok(Self(tuple))
        } else {
            Err(tuple)
        }
    }

    #[inline]
    pub fn into_tuple(self) -> PyTupleRef {
        self.0
    }

    #[inline]
    pub fn as_tuple(&self) -> &Py<PyTuple> {
        &self.0
    }

    #[inline]
    pub fn get_encode_func(&self) -> &PyObject {
        &self.0.as_slice()[0]
    }

    #[inline]
    pub fn get_decode_func(&self) -> &PyObject {
        &self.0.as_slice()[1]
    }

    pub fn is_text_codec(&self, vm: &VirtualMachine) -> PyResult<bool> {
        let is_text = vm.get_attribute_opt(self.0.as_object(), "_is_text_encoding")?;
        is_text.map_or(Ok(true), |is_text| is_text.try_to_bool(vm))
    }

    pub fn encode(
        &self,
        obj: PyObjectRef,
        errors: Option<PyUtf8StrRef>,
        vm: &VirtualMachine,
    ) -> PyResult {
        let args = match errors {
            Some(errors) => vec![obj, errors.into_wtf8().into()],
            None => vec![obj],
        };
        let res = self.get_encode_func().call(args, vm)?;
        let res = res
            .downcast::<PyTuple>()
            .ok()
            .filter(|tuple| tuple.as_slice().len() == 2)
            .ok_or_else(|| vm.new_type_error("encoder must return a tuple (object, integer)"))?;
        // we don't actually care about the integer
        Ok(res.as_slice()[0].clone())
    }

    pub fn decode(
        &self,
        obj: PyObjectRef,
        errors: Option<PyUtf8StrRef>,
        vm: &VirtualMachine,
    ) -> PyResult {
        let args = match errors {
            Some(errors) => vec![obj, errors.into_wtf8().into()],
            None => vec![obj],
        };
        let res = self.get_decode_func().call(args, vm)?;
        let res = res
            .downcast::<PyTuple>()
            .ok()
            .filter(|tuple| tuple.as_slice().len() == 2)
            .ok_or_else(|| vm.new_type_error("decoder must return a tuple (object,integer)"))?;
        // we don't actually care about the integer
        Ok(res.as_slice()[0].clone())
    }

    pub fn get_incremental_encoder(
        &self,
        errors: Option<PyStrRef>,
        vm: &VirtualMachine,
    ) -> PyResult {
        let args = errors.map_or_else(Vec::new, |e| vec![e.into()]);
        vm.call_method(self.0.as_object(), "incrementalencoder", args)
    }

    pub fn get_incremental_decoder(
        &self,
        errors: Option<PyStrRef>,
        vm: &VirtualMachine,
    ) -> PyResult {
        let args = errors.map_or_else(Vec::new, |e| vec![e.into()]);
        vm.call_method(self.0.as_object(), "incrementaldecoder", args)
    }
}

impl TryFromObject for PyCodec {
    fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
        obj.downcast::<PyTuple>()
            .ok()
            .and_then(|tuple| Self::from_tuple(tuple).ok())
            .ok_or_else(|| vm.new_type_error("codec search functions must return 4-tuples"))
    }
}

impl ToPyObject for PyCodec {
    #[inline]
    fn to_pyobject(self, _vm: &VirtualMachine) -> PyObjectRef {
        self.0.into()
    }
}

impl CodecsRegistry {
    /// Reset the inner RwLock to unlocked state after fork().
    ///
    /// # Safety
    /// Must only be called after fork() in the child process when no other
    /// threads exist.
    #[cfg(all(unix, feature = "threading", feature = "host_env"))]
    pub(crate) unsafe fn reinit_after_fork(&self) {
        unsafe { crate::common::lock::reinit_rwlock_after_fork(&self.inner) };
    }

    pub(crate) fn new() -> Self {
        Self {
            inner: PyRwLock::new(RegistryInner {
                search_path: Vec::new(),
                search_cache: HashMap::new(),
                errors: HashMap::new(),
            }),
        }
    }

    /// Register the builtin error handlers. Runs once the interpreter that owns
    /// this registry is current, so that it owns the handlers too.
    pub(crate) fn init(&self, ctx: &Context) {
        ::rustpython_vm::common::static_cell! {
            static METHODS: Box<[PyMethodDef]>;
        }

        let methods = METHODS.get_or_init(|| {
            macro_rules! error_handler {
                ($name:literal, $func:ident) => {{
                    #[cfg(feature = "doc")]
                    const DOC: crate::function::ItemDoc =
                        crate::function::ItemDoc::db(concat!("codecs.", $name));
                    crate::function::PyMethodDef {
                        name: $name,
                        func: crate::function::static_func($func),
                        flags: crate::function::PyMethodFlags::O,
                        #[cfg(feature = "doc")]
                        doc_off: DOC.offset,
                        #[cfg(feature = "doc")]
                        doc_len: DOC.len,
                        #[cfg(feature = "doc")]
                        doc_body_pending: false,
                        doc: Some(concat!($name, "($self, object, /)\n--\n\n")),
                    }
                }};
            }
            vec![
                error_handler!("strict_errors", strict_errors),
                error_handler!("ignore_errors", ignore_errors),
                error_handler!("replace_errors", replace_errors),
                error_handler!("xmlcharrefreplace_errors", xmlcharrefreplace_errors),
                error_handler!("backslashreplace_errors", backslashreplace_errors),
                error_handler!("namereplace_errors", namereplace_errors),
                error_handler!("surrogatepass_errors", surrogatepass_errors),
                error_handler!("surrogateescape_errors", surrogateescape_errors),
            ]
            .into_boxed_slice()
        });

        let errors = [
            ("strict", methods[0].build_function(ctx)),
            ("ignore", methods[1].build_function(ctx)),
            ("replace", methods[2].build_function(ctx)),
            ("xmlcharrefreplace", methods[3].build_function(ctx)),
            ("backslashreplace", methods[4].build_function(ctx)),
            ("namereplace", methods[5].build_function(ctx)),
            ("surrogatepass", methods[6].build_function(ctx)),
            ("surrogateescape", methods[7].build_function(ctx)),
        ]
        .into_iter()
        .map(|(name, f)| (name.to_owned(), f.into()))
        .collect();

        self.inner.write().errors = errors;
    }

    /// `_PyCodec_Fini`: drop every search function, codec and error handler.
    /// Later lookups fail as they do for an unknown name.
    pub(crate) fn clear(&self) {
        let old = {
            let mut inner = self.inner.write();
            (
                core::mem::take(&mut inner.search_path),
                core::mem::take(&mut inner.search_cache),
                core::mem::take(&mut inner.errors),
            )
        };
        // Finalizers may use the registry, so its lock is released by now.
        drop(old);
    }

    fn check_text_encoding_errors(
        &self,
        encoding: &str,
        errors: Option<&Py<PyUtf8Str>>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        if !vm.state.config.settings.dev_mode {
            return Ok(());
        }
        let check_encoding = !matches!(encoding, "utf-8" | "utf8" | "ascii");
        let check_errors = errors.filter(|errors| {
            !matches!(
                errors.as_str(),
                "strict" | "ignore" | "replace" | "surrogateescape" | "surrogatepass"
            )
        });
        // Builtin shortcuts require neither a registry lookup nor its lock.
        if (!check_encoding && check_errors.is_none())
            || vm.state.finalizing.load(Ordering::Acquire)
            || !vm.state.filesystem_codec_ready.load(Ordering::Acquire)
        {
            return Ok(());
        }
        // Match CPython's unicode_check_encoding_errors before text fast paths.
        // Codec lookup may call search functions, but does not encode/decode;
        // error-handler lookup validates the name without invoking the handler.
        if check_encoding {
            self.lookup(encoding, vm)?;
        }
        if let Some(errors) = check_errors {
            self.lookup_error(errors.as_str(), vm)?;
        }
        Ok(())
    }

    pub fn register(&self, search_function: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        if !search_function.is_callable() {
            return Err(vm.new_type_error("argument must be callable"));
        }

        self.inner.write().search_path.push(search_function);
        Ok(())
    }

    pub fn unregister(&self, search_function: &PyObject) {
        let mut inner = self.inner.write();
        // Do nothing if search_path is not created yet or was cleared.
        if inner.search_path.is_empty() {
            return;
        }

        if let Some(i) = inner
            .search_path
            .iter()
            .position(|item| item.get_id() == search_function.get_id())
        {
            let cache = core::mem::take(&mut inner.search_cache);
            let function = inner.search_path.remove(i);
            drop(inner);
            drop((cache, function));
        }
    }

    pub(crate) fn register_manual(&self, name: &str, codec: PyCodec) {
        let name = normalize_registry_name(name);
        let _previous = self
            .inner
            .write()
            .search_cache
            .insert(name.into_owned(), codec);
    }

    pub fn lookup(&self, encoding: &str, vm: &VirtualMachine) -> PyResult<PyCodec> {
        let original_encoding = encoding;
        let encoding = normalize_registry_name(encoding);
        let search_path = {
            let inner = self.inner.read();
            if let Some(codec) = inner.search_cache.get(encoding.as_ref()) {
                // hit cache
                return Ok(codec.clone());
            }
            inner.search_path.clone()
        };

        let encoding: PyUtf8StrRef = vm.ctx.new_utf8_str(encoding.as_ref());
        for func in search_path {
            let res = func.call((encoding.clone(),), vm)?;
            let res: Option<PyCodec> = res.try_into_value(vm)?;
            if let Some(codec) = res {
                let cached = {
                    let mut inner = self.inner.write();
                    // someone might have raced us to this, so use theirs
                    // Keep our tuple alive until the registry lock is released.
                    inner
                        .search_cache
                        .entry(encoding.as_str().to_owned())
                        .or_insert_with(|| codec.clone())
                        .clone()
                };
                return Ok(cached);
            }
        }

        Err(vm.new_lookup_error(format!("unknown encoding: {original_encoding}")))
    }

    fn _lookup_text_encoding(
        &self,
        encoding: &str,
        generic_func: &str,
        vm: &VirtualMachine,
    ) -> PyResult<PyCodec> {
        let codec = self.lookup(encoding, vm)?;

        if codec.is_text_codec(vm)? {
            Ok(codec)
        } else {
            Err(vm.new_lookup_error(format!(
                "'{encoding}' is not a text encoding; use {generic_func} to handle arbitrary codecs"
            )))
        }
    }

    pub fn forget(&self, encoding: &str) -> Option<PyCodec> {
        let encoding = normalize_registry_name(encoding);
        self.inner.write().search_cache.remove(encoding.as_ref())
    }

    pub fn encode(
        &self,
        obj: PyObjectRef,
        encoding: &str,
        errors: Option<PyUtf8StrRef>,
        vm: &VirtualMachine,
    ) -> PyResult {
        let codec = self.lookup(encoding, vm)?;
        codec.encode(obj, errors, vm).inspect_err(|exc| {
            Self::add_codec_note(exc, "encoding", encoding, vm);
        })
    }

    pub fn decode(
        &self,
        obj: PyObjectRef,
        encoding: &str,
        errors: Option<PyUtf8StrRef>,
        vm: &VirtualMachine,
    ) -> PyResult {
        let codec = self.lookup(encoding, vm)?;
        codec.decode(obj, errors, vm).inspect_err(|exc| {
            Self::add_codec_note(exc, "decoding", encoding, vm);
        })
    }

    pub fn encode_text(
        &self,
        obj: PyStrRef,
        encoding: &str,
        errors: Option<PyUtf8StrRef>,
        vm: &VirtualMachine,
    ) -> PyResult<PyBytesRef> {
        self.check_text_encoding_errors(encoding, errors.as_deref(), vm)?;
        if let Some(b) = Self::encode_fast(&obj, encoding, errors.as_deref(), vm)? {
            return Ok(b);
        }
        let codec = self._lookup_text_encoding(encoding, "codecs.encode()", vm)?;
        let encoded = codec.encode(obj.into(), errors, vm).inspect_err(|exc| {
            Self::add_codec_note(exc, "encoding", encoding, vm);
        })?;
        match encoded.downcast::<PyBytes>() {
            Ok(bytes) => Ok(bytes),
            Err(obj) => {
                if let Some(bytes) = obj.downcast_ref::<PyByteArray>() {
                    crate::stdlib::_warnings::warn(
                        vm.ctx.exceptions.runtime_warning,
                        format!(
                            "encoder {encoding} returned bytearray instead of bytes; use codecs.encode() to encode to arbitrary types"
                        ),
                        1,
                        vm,
                    )?;
                    return Ok(vm.ctx.new_bytes(bytes.borrow_buf().to_vec()));
                }
                Err(vm.new_type_error(format!(
                    "'{}' encoder returned '{}' instead of 'bytes'; use codecs.encode() to \
                     encode to arbitrary types",
                    encoding,
                    obj.class().name(),
                )))
            }
        }
    }

    /// The text an encoded object holds. An object holding nothing decodes to
    /// the empty string without the encoding ever being looked up.
    /// = PyUnicode_FromEncodedObject
    pub fn decode_text_object(
        &self,
        obj: PyObjectRef,
        encoding: &str,
        errors: Option<PyUtf8StrRef>,
        vm: &VirtualMachine,
    ) -> PyResult<PyStrRef> {
        if let Some(bytes) = obj.downcast_ref::<PyBytes>() {
            if bytes.as_bytes().is_empty() {
                self.check_text_encoding_errors(encoding, errors.as_deref(), vm)?;
                return Ok(vm.ctx.empty_str.to_owned());
            }
            return self.decode_text(obj, encoding, errors, vm);
        }
        if obj.fast_isinstance(vm.ctx.types.str_type) {
            return Err(vm.new_type_error("decoding str is not supported"));
        }
        // Keep input exported across codec search callbacks, as
        // PyUnicode_FromEncodedObject does. Do not hold a data borrow here:
        // callbacks may overwrite bytes, but must not resize the exporter.
        let buffer = PyBuffer::from_object(vm, &obj, BufferFlags::SIMPLE).map_err(|_| {
            vm.new_type_error(format!(
                "decoding to str: need a bytes-like object, {} found",
                obj.class().name()
            ))
        })?;
        if buffer.desc.len == 0 {
            // CPython releases an empty export before validating codec names.
            drop(buffer);
            self.check_text_encoding_errors(encoding, errors.as_deref(), vm)?;
            return Ok(vm.ctx.empty_str.to_owned());
        }
        self.check_text_encoding_errors(encoding, errors.as_deref(), vm)?;
        if obj.class().is(vm.ctx.types.bytearray_type) {
            return self.decode_text_impl(
                obj,
                encoding,
                errors,
                FastCodec::classify_text(encoding),
                vm,
            );
        }
        // Preserve the original acquisition without re-running __buffer__ or
        // copying before codec callbacks have had a chance to inspect it.
        let view = PyMemoryView::from_buffer(buffer, vm)?.into_ref(&vm.ctx);
        self.decode_text_impl(
            view.into(),
            encoding,
            errors,
            FastCodec::classify_text(encoding),
            vm,
        )
    }

    pub fn decode_text(
        &self,
        obj: PyObjectRef,
        encoding: &str,
        errors: Option<PyUtf8StrRef>,
        vm: &VirtualMachine,
    ) -> PyResult<PyStrRef> {
        self.check_text_encoding_errors(encoding, errors.as_deref(), vm)?;
        self.decode_text_impl(
            obj,
            encoding,
            errors,
            FastCodec::classify_text(encoding),
            vm,
        )
    }

    fn decode_text_impl(
        &self,
        obj: PyObjectRef,
        encoding: &str,
        errors: Option<PyUtf8StrRef>,
        fast: Option<FastCodec>,
        vm: &VirtualMachine,
    ) -> PyResult<PyStrRef> {
        if let Some(s) = Self::decode_fast(&obj, fast, errors.as_deref(), vm)? {
            return Ok(s);
        }
        let codec = self._lookup_text_encoding(encoding, "codecs.decode()", vm)?;
        Self::decode_text_with_codec(codec, obj, encoding, errors, vm)
    }

    fn decode_text_with_codec(
        codec: PyCodec,
        obj: PyObjectRef,
        encoding: &str,
        errors: Option<PyUtf8StrRef>,
        vm: &VirtualMachine,
    ) -> PyResult<PyStrRef> {
        // PyUnicode_Decode passes an anonymous, readonly memoryview to codecs,
        // not the input's concrete bytes/bytearray type.
        let buffer = if let Some(bytes) = obj.downcast_ref::<PyBytes>() {
            PyBytes::as_buffer(bytes, vm)?
        } else {
            PyBuffer::from_object(vm, &obj, BufferFlags::SIMPLE)?
        };
        let view = PyMemoryView::from_anonymous_buffer(buffer, vm)?.into_ref(&vm.ctx);
        codec
            .decode(view.into(), errors, vm)
            .inspect_err(|exc| {
                Self::add_codec_note(exc, "decoding", encoding, vm);
            })?
            .downcast::<PyStr>()
            .map(|text| {
                // _PyUnicode_Result canonicalizes only empty/Latin-1 singletons.
                str_writer::singleton(text.as_bytes(), &vm.ctx).unwrap_or(text)
            })
            .map_err(|obj| {
                vm.new_type_error(format!(
                    "'{}' decoder returned '{}' instead of 'str'; use codecs.decode() to \
                 decode to arbitrary types",
                    encoding,
                    obj.class().name(),
                ))
            })
    }

    /// Native Unicode, ASCII and Latin-1 decoding shortcuts, used by `bytes.decode()` /
    /// `str(bytes, encoding)`.
    ///
    /// CPython's `PyUnicode_Decode` special-cases a handful of built-in
    /// encoding names -- these among them -- and decodes them directly in C
    /// without ever consulting the codec registry, so a `codecs.register()`
    /// override does not affect `str(b"...", "utf-8")` there either. This
    /// mirrors that behavior, skipping the registry lookup, the
    /// `_is_text_encoding` attribute probe, and the round trip through the
    /// pure-Python `encodings.*.decode` wrapper and its 2-tuple result.
    fn decode_fast(
        obj: &PyObject,
        fast: Option<FastCodec>,
        errors: Option<&Py<PyUtf8Str>>,
        vm: &VirtualMachine,
    ) -> PyResult<Option<PyStrRef>> {
        let Some(fast) = fast else {
            return Ok(None);
        };
        let encoding = match fast {
            FastCodec::Utf8 => DEFAULT_ENCODING,
            FastCodec::Utf16 => crate::common::encodings::utf16::ENCODING_NAME,
            FastCodec::Utf32 => crate::common::encodings::utf32::ENCODING_NAME,
            FastCodec::Ascii => crate::common::encodings::ascii::ENCODING_NAME,
            FastCodec::Latin1 => crate::common::encodings::latin_1::ENCODING_NAME,
        };
        let data;
        let ctx = if let Some(bytes) = obj.downcast_ref::<PyBytes>() {
            // PyUnicode_FromEncodedObject uses a bytes subclass's native
            // payload, ignoring any Python __buffer__ override.
            PyDecodeContext {
                vm,
                encoding,
                data: PyDecodeData::Original(bytes.as_bytes().into()),
                pos: 0,
                exception: OnceCell::new(),
            }
        } else {
            let Ok(buffer) = ArgBytesLike::try_from_object(vm, obj.to_owned()) else {
                return Ok(None);
            };
            data = buffer;
            PyDecodeContext::new(encoding, &data, vm)
        };
        // Text without errors is ASCII or UTF-8 already, and is copied right
        // into the object. A lone surrogate is not valid UTF-8.
        if matches!(fast, FastCodec::Utf8 | FastCodec::Ascii)
            && let Ok(text) = core::str::from_utf8(&ctx.data)
            && (fast == FastCodec::Utf8 || text.is_ascii())
        {
            return Ok(Some(vm.ctx.new_str(text)));
        }
        let errors_handler = ErrorsHandler::new(errors, vm);
        let (decoded, _consumed) = match fast {
            FastCodec::Utf8 => crate::common::encodings::utf8::decode(ctx, &errors_handler, true)?,
            FastCodec::Utf16 => {
                let (text, consumed, _) = crate::common::encodings::utf16::decode(
                    ctx,
                    &errors_handler,
                    crate::common::encodings::utf16::ByteOrder::Native,
                    true,
                )?;
                (text, consumed)
            }
            FastCodec::Utf32 => {
                let (text, consumed, _) = crate::common::encodings::utf32::decode(
                    ctx,
                    &errors_handler,
                    crate::common::encodings::utf32::ByteOrder::Native,
                    true,
                )?;
                (text, consumed)
            }
            FastCodec::Ascii => crate::common::encodings::ascii::decode(ctx, &errors_handler)?,
            FastCodec::Latin1 => crate::common::encodings::latin_1::decode(ctx, &errors_handler)?,
        };
        Ok(Some(vm.ctx.new_str(decoded)))
    }

    /// Native Unicode, ASCII and Latin-1 encoding shortcuts, used by `str.encode()` /
    /// `bytes(s, encoding)`. See [`Self::decode_fast`] for the rationale.
    fn encode_fast(
        obj: &Py<PyStr>,
        encoding: &str,
        errors: Option<&Py<PyUtf8Str>>,
        vm: &VirtualMachine,
    ) -> PyResult<Option<PyBytesRef>> {
        let Some(fast) = FastCodec::classify_text(encoding) else {
            return Ok(None);
        };
        if fast == FastCodec::Utf8 && obj.is_utf8() {
            // No surrogates in the string, so encoding is just its existing
            // (already UTF-8) bytes, whatever the error handler is: it can
            // never be reached since there's nothing to fail to encode.
            return Ok(Some(vm.ctx.new_bytes(obj.as_bytes().to_vec())));
        }
        let errors_handler = ErrorsHandler::new(errors, vm);
        let encoded = match fast {
            FastCodec::Utf8 => {
                let ctx = PyEncodeContext::new(DEFAULT_ENCODING, obj, vm);
                crate::common::encodings::utf8::encode(ctx, &errors_handler)?
            }
            FastCodec::Utf16 => {
                let ctx =
                    PyEncodeContext::new(crate::common::encodings::utf16::ENCODING_NAME, obj, vm);
                crate::common::encodings::utf16::encode(
                    ctx,
                    &errors_handler,
                    crate::common::encodings::utf16::ByteOrder::Native,
                    true,
                )?
            }
            FastCodec::Utf32 => {
                let ctx =
                    PyEncodeContext::new(crate::common::encodings::utf32::ENCODING_NAME, obj, vm);
                crate::common::encodings::utf32::encode(
                    ctx,
                    &errors_handler,
                    crate::common::encodings::utf32::ByteOrder::Native,
                    true,
                )?
            }
            FastCodec::Ascii => {
                let ctx =
                    PyEncodeContext::new(crate::common::encodings::ascii::ENCODING_NAME, obj, vm);
                crate::common::encodings::ascii::encode(ctx, &errors_handler)?
            }
            FastCodec::Latin1 => {
                let ctx =
                    PyEncodeContext::new(crate::common::encodings::latin_1::ENCODING_NAME, obj, vm);
                crate::common::encodings::latin_1::encode(ctx, &errors_handler)?
            }
        };
        Ok(Some(vm.ctx.new_bytes(encoded)))
    }

    fn add_codec_note(
        exc: &crate::builtins::PyBaseExceptionRef,
        operation: &str,
        encoding: &str,
        vm: &VirtualMachine,
    ) {
        let note = format!("{operation} with '{encoding}' codec failed");
        let _ = vm.call_method(exc.as_object(), "add_note", (vm.ctx.new_str(note),));
    }

    pub fn register_error(&self, name: String, handler: PyObjectRef) -> Option<PyObjectRef> {
        self.inner.write().errors.insert(name, handler)
    }

    pub fn unregister_error(&self, name: &str, vm: &VirtualMachine) -> PyResult<bool> {
        const BUILTIN_ERROR_HANDLERS: &[&str] = &[
            "strict",
            "ignore",
            "replace",
            "xmlcharrefreplace",
            "backslashreplace",
            "namereplace",
            "surrogatepass",
            "surrogateescape",
        ];
        if BUILTIN_ERROR_HANDLERS.contains(&name) {
            return Err(vm.new_value_error(format!(
                "cannot un-register built-in error handler '{name}'"
            )));
        }
        let handler = self.inner.write().errors.remove(name);
        Ok(handler.is_some())
    }

    pub fn lookup_error_opt(&self, name: &str) -> Option<PyObjectRef> {
        self.inner.read().errors.get(name).cloned()
    }

    pub fn lookup_error(&self, name: &str, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        self.lookup_error_opt(name)
            .ok_or_else(|| vm.new_lookup_error(format!("unknown error handler name '{name}'")))
    }
}

/// Encodings recognized by [`CodecsRegistry::decode_fast`] and
/// [`CodecsRegistry::encode_fast`], covering the built-in encodings whose
/// native (de)coders are cheap to call directly, bypassing the codec
/// registry round trip. Matches the alias sets in `Lib/encodings/aliases.py`.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum FastCodec {
    Utf8,
    Utf16,
    Utf32,
    Ascii,
    Latin1,
}

impl FastCodec {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16 => "utf-16",
            Self::Utf32 => "utf-32",
            Self::Ascii => "ascii",
            Self::Latin1 => "iso8859-1",
        }
    }

    // PyUnicode_Decode/PyUnicode_AsEncodedString only bypass the registry for
    // these normalized spellings, not every alias that encodings recognizes.
    fn classify_text(encoding: &str) -> Option<Self> {
        match encoding {
            "utf-8" | "utf8" | "UTF-8" => return Some(Self::Utf8),
            "ascii" => return Some(Self::Ascii),
            "latin-1" | "latin1" | "iso-8859-1" => return Some(Self::Latin1),
            _ => {}
        }
        match normalize_encoding_name(encoding).as_ref() {
            "utf_8" | "utf8" => Some(Self::Utf8),
            "utf_16" | "utf16" => Some(Self::Utf16),
            "utf_32" | "utf32" => Some(Self::Utf32),
            "ascii" | "us_ascii" => Some(Self::Ascii),
            "latin1" | "latin_1" | "iso_8859_1" | "iso8859_1" => Some(Self::Latin1),
            _ => None,
        }
    }

    pub(crate) fn classify(encoding: &str) -> Option<Self> {
        const UTF8_ALIASES: &[&str] = &[
            "utf_8",
            "utf8",
            "u8",
            "utf",
            "utf8_ucs2",
            "utf8_ucs4",
            "cp65001",
        ];
        const ASCII_ALIASES: &[&str] = &[
            "ascii",
            "646",
            "ansi_x3.4_1968",
            "ansi_x3_4_1968",
            "ansi_x3.4_1986",
            "cp367",
            "csascii",
            "ibm367",
            "iso646_us",
            "iso_646.irv_1991",
            "iso_ir_6",
            "us",
            "us_ascii",
        ];
        const LATIN1_ALIASES: &[&str] = &[
            "latin_1",
            "8859",
            "cp819",
            "csisolatin1",
            "ibm819",
            "iso8859",
            "iso8859_1",
            "iso_8859_1",
            "iso_8859_1_1987",
            "iso_ir_100",
            "l1",
            "latin",
            "latin1",
        ];
        // The spellings used most often, matched before normalizing allocates.
        match encoding {
            "utf-8" | "utf8" | "UTF-8" => return Some(Self::Utf8),
            "ascii" => return Some(Self::Ascii),
            "latin-1" | "latin1" | "iso-8859-1" => return Some(Self::Latin1),
            _ => {}
        }
        let normalized = normalize_encoding_name(encoding);
        let normalized = normalized.as_ref();
        if UTF8_ALIASES.contains(&normalized) {
            Some(Self::Utf8)
        } else if ASCII_ALIASES.contains(&normalized) {
            Some(Self::Ascii)
        } else if LATIN1_ALIASES.contains(&normalized) {
            Some(Self::Latin1)
        } else {
            None
        }
    }
}

fn normalize_registry_name(encoding: &str) -> Cow<'_, str> {
    if !encoding
        .bytes()
        .any(|b| b.is_ascii_uppercase() || b == b' ')
    {
        return encoding.into();
    }
    encoding
        .chars()
        .map(|c| {
            if c == ' ' {
                '-'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect::<String>()
        .into()
}

fn normalize_encoding_name(encoding: &str) -> Cow<'_, str> {
    // _Py_normalize_encoding: collapse non-alphanumeric/non-dot chars into
    // single underscore, strip non-ASCII, lowercase ASCII letters.
    let needs_transform = encoding
        .bytes()
        .any(|b| b.is_ascii_uppercase() || !b.is_ascii_alphanumeric() && b != b'.');
    if !needs_transform {
        return encoding.into();
    }
    let mut out = String::with_capacity(encoding.len());
    let mut punct = false;
    for c in encoding.chars() {
        if c.is_ascii_alphanumeric() || c == '.' {
            if punct && !out.is_empty() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            punct = false;
        } else {
            punct = true;
        }
    }
    out.into()
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StandardEncoding {
    Utf8,
    Utf16Be,
    Utf16Le,
    Utf32Be,
    Utf32Le,
}

impl StandardEncoding {
    const UTF_16_NE: Self = cfg_select! {
        target_endian = "little" => Self::Utf16Le,
        target_endian = "big" => Self::Utf16Be,
    };

    const UTF_32_NE: Self = cfg_select! {
        target_endian = "little" => Self::Utf32Le,
        target_endian = "big" => Self::Utf32Be,
    };

    fn parse(encoding: &str) -> Option<Self> {
        if let Some(encoding) = encoding.to_lowercase().strip_prefix("utf") {
            let encoding = encoding
                .strip_prefix(|c| ['-', '_'].contains(&c))
                .unwrap_or(encoding);

            if encoding == "8" {
                Some(Self::Utf8)
            } else if let Some(encoding) = encoding.strip_prefix("16") {
                if encoding.is_empty() {
                    return Some(Self::UTF_16_NE);
                }

                let encoding = encoding.strip_prefix(['-', '_']).unwrap_or(encoding);
                match encoding {
                    "be" => Some(Self::Utf16Be),
                    "le" => Some(Self::Utf16Le),
                    _ => None,
                }
            } else if let Some(encoding) = encoding.strip_prefix("32") {
                if encoding.is_empty() {
                    return Some(Self::UTF_32_NE);
                }

                let encoding = encoding.strip_prefix(['-', '_']).unwrap_or(encoding);
                match encoding {
                    "be" => Some(Self::Utf32Be),
                    "le" => Some(Self::Utf32Le),
                    _ => None,
                }
            } else {
                None
            }
        } else if encoding == "cp65001" {
            Some(Self::Utf8)
        } else {
            None
        }
    }
}

struct SurrogatePass;

impl<'a> EncodeErrorHandler<PyEncodeContext<'a>> for SurrogatePass {
    fn handle_encode_error(
        &self,
        ctx: &mut PyEncodeContext<'a>,
        range: Range<StrSize>,
        reason: Option<&str>,
    ) -> PyResult<(EncodeReplace<PyEncodeContext<'a>>, StrSize)> {
        let standard_encoding = StandardEncoding::parse(ctx.encoding)
            .ok_or_else(|| ctx.error_encoding(range.clone(), reason))?;
        let err_str = &ctx.full_data()[range.start.bytes..range.end.bytes];
        let num_chars = range.end.chars - range.start.chars;
        let mut out: Vec<u8> = Vec::with_capacity(num_chars * 4);
        for ch in err_str.code_points() {
            let c = ch.to_u32();

            if !(0xd800..=0xdfff).contains(&c) {
                // Not a surrogate, fail with original exception
                return Err(ctx.error_encoding(range, reason));
            }

            match standard_encoding {
                StandardEncoding::Utf8 => out.extend(ch.encode_wtf8(&mut [0; 4]).as_bytes()),
                StandardEncoding::Utf16Le => out.extend((c as u16).to_le_bytes()),
                StandardEncoding::Utf16Be => out.extend((c as u16).to_be_bytes()),
                StandardEncoding::Utf32Le => out.extend(c.to_le_bytes()),
                StandardEncoding::Utf32Be => out.extend(c.to_be_bytes()),
            }
        }
        Ok((EncodeReplace::Bytes(ctx.bytes(out)), range.end))
    }
}

impl<'a> DecodeErrorHandler<PyDecodeContext<'a>> for SurrogatePass {
    fn handle_decode_error(
        &self,
        ctx: &mut PyDecodeContext<'a>,
        byte_range: Range<usize>,
        reason: Option<&str>,
    ) -> PyResult<(PyStrRef, usize)> {
        let standard_encoding = StandardEncoding::parse(ctx.encoding)
            .ok_or_else(|| ctx.error_decoding(byte_range.clone(), reason))?;

        let s = ctx.full_data();
        debug_assert!(byte_range.start <= s.len().saturating_sub(1));
        debug_assert!(byte_range.end >= 1.min(s.len()));
        debug_assert!(byte_range.end <= s.len());

        // Try decoding a single surrogate character. If there are more,
        // let the codec call us again.
        let p = &s[byte_range.start..];

        fn slice<const N: usize>(p: &[u8]) -> Option<[u8; N]> {
            p.first_chunk().copied()
        }

        let c = match standard_encoding {
            StandardEncoding::Utf8 => {
                // it's a three-byte code
                slice::<3>(p)
                    .filter(|&[a, b, c]| {
                        (u32::from(a) & 0xf0) == 0xe0
                            && (u32::from(b) & 0xc0) == 0x80
                            && (u32::from(c) & 0xc0) == 0x80
                    })
                    .map(|[a, b, c]| {
                        ((u32::from(a) & 0x0f) << 12)
                            + ((u32::from(b) & 0x3f) << 6)
                            + (u32::from(c) & 0x3f)
                    })
            }
            StandardEncoding::Utf16Le => slice(p).map(u16::from_le_bytes).map(u32::from),
            StandardEncoding::Utf16Be => slice(p).map(u16::from_be_bytes).map(u32::from),
            StandardEncoding::Utf32Le => slice(p).map(u32::from_le_bytes),
            StandardEncoding::Utf32Be => slice(p).map(u32::from_be_bytes),
        };
        let byte_length = match standard_encoding {
            StandardEncoding::Utf8 => 3,
            StandardEncoding::Utf16Be | StandardEncoding::Utf16Le => 2,
            StandardEncoding::Utf32Be | StandardEncoding::Utf32Le => 4,
        };

        // !Py_UNICODE_IS_SURROGATE
        let c = c
            .and_then(CodePoint::from_u32)
            .filter(|c| matches!(c.to_u32(), 0xd800..=0xdfff))
            .ok_or_else(|| ctx.error_decoding(byte_range.clone(), reason))?;

        Ok((ctx.string(c.into()), byte_range.start + byte_length))
    }
}

pub(crate) struct PyEncodeContext<'a> {
    vm: &'a VirtualMachine,
    encoding: &'a str,
    data: &'a Py<PyStr>,
    pos: StrSize,
    exception: OnceCell<PyBaseExceptionRef>,
}

impl<'a> PyEncodeContext<'a> {
    pub(crate) fn new(encoding: &'a str, data: &'a Py<PyStr>, vm: &'a VirtualMachine) -> Self {
        Self {
            vm,
            encoding,
            data,
            pos: StrSize::default(),
            exception: OnceCell::new(),
        }
    }
}

impl CodecContext for PyEncodeContext<'_> {
    type Error = PyBaseExceptionRef;

    type StrBuf = PyStrRef;

    type BytesBuf = PyBytesRef;

    fn string(&self, s: Wtf8Buf) -> Self::StrBuf {
        self.vm.ctx.new_str(s)
    }

    fn bytes(&self, b: Vec<u8>) -> Self::BytesBuf {
        self.vm.ctx.new_bytes(b)
    }
}

impl EncodeContext for PyEncodeContext<'_> {
    fn full_data(&self) -> &Wtf8 {
        self.data.as_wtf8()
    }

    fn data_len(&self) -> StrSize {
        StrSize {
            bytes: self.data.byte_len(),
            chars: self.data.char_len(),
        }
    }

    fn remaining_data(&self) -> &Wtf8 {
        &self.full_data()[self.pos.bytes..]
    }

    fn position(&self) -> StrSize {
        self.pos
    }

    fn restart_from(&mut self, pos: StrSize) -> Result<(), Self::Error> {
        if pos.chars > self.data.char_len() {
            return Err(self.vm.new_index_error(format!(
                "position {} from error handler out of bounds",
                pos.chars
            )));
        }
        assert!(
            self.data.as_wtf8().is_code_point_boundary(pos.bytes),
            "invalid pos {pos:?} for {:?}",
            self.data.as_wtf8()
        );
        self.pos = pos;
        Ok(())
    }

    fn error_encoding(&self, range: Range<StrSize>, reason: Option<&str>) -> Self::Error {
        let vm = self.vm;
        match self.exception.get() {
            Some(exc) => {
                match update_unicode_error_attrs(
                    exc.as_object(),
                    range.start.chars,
                    range.end.chars,
                    reason,
                    vm,
                ) {
                    Ok(()) => exc.clone(),
                    Err(e) => e,
                }
            }
            None => self
                .exception
                .get_or_init(|| {
                    let reason = reason.expect(
                        "should only ever pass reason: None if an exception is already set",
                    );
                    vm.new_unicode_encode_error(
                        vm.ctx.new_str(self.encoding),
                        self.data.to_owned(),
                        range.start.chars,
                        range.end.chars,
                        vm.ctx.new_str(reason),
                    )
                })
                .clone(),
        }
    }
}

pub(crate) struct PyDecodeContext<'a> {
    vm: &'a VirtualMachine,
    encoding: &'a str,
    data: PyDecodeData<'a>,
    pos: usize,
    exception: OnceCell<PyBaseExceptionRef>,
}

enum PyDecodeData<'a> {
    Original(BorrowedValue<'a, [u8]>),
    Modified(PyBytesRef),
}

impl Deref for PyDecodeData<'_> {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        match self {
            PyDecodeData::Original(data) => data,
            PyDecodeData::Modified(data) => data.as_bytes(),
        }
    }
}

impl<'a> PyDecodeContext<'a> {
    // Native wide codecs choose the diagnostic byte order once, on their
    // first error. This also gives surrogatepass the decoder's actual order.
    fn effective_encoding(&self) -> &'a str {
        match self.encoding {
            "utf-16" => {
                let big = self.data.starts_with(&[0xfe, 0xff])
                    || (cfg!(target_endian = "big") && !self.data.starts_with(&[0xff, 0xfe]));
                if big { "utf-16-be" } else { "utf-16-le" }
            }
            "utf-32" => {
                let big = self.data.starts_with(&[0x00, 0x00, 0xfe, 0xff])
                    || (cfg!(target_endian = "big")
                        && !self.data.starts_with(&[0xff, 0xfe, 0x00, 0x00]));
                if big { "utf-32-be" } else { "utf-32-le" }
            }
            encoding => encoding,
        }
    }

    pub(crate) fn new(encoding: &'a str, data: &'a ArgBytesLike, vm: &'a VirtualMachine) -> Self {
        Self {
            vm,
            encoding,
            data: PyDecodeData::Original(data.borrow_buf()),
            pos: 0,
            exception: OnceCell::new(),
        }
    }

    pub(crate) fn new_owned(encoding: &'a str, data: PyBytesRef, vm: &'a VirtualMachine) -> Self {
        Self {
            vm,
            encoding,
            data: PyDecodeData::Modified(data),
            pos: 0,
            exception: OnceCell::new(),
        }
    }
}

impl CodecContext for PyDecodeContext<'_> {
    type Error = PyBaseExceptionRef;

    type StrBuf = PyStrRef;

    type BytesBuf = PyBytesRef;

    fn string(&self, s: Wtf8Buf) -> Self::StrBuf {
        self.vm.ctx.new_str(s)
    }

    fn bytes(&self, b: Vec<u8>) -> Self::BytesBuf {
        self.vm.ctx.new_bytes(b)
    }
}

impl DecodeContext for PyDecodeContext<'_> {
    fn full_data(&self) -> &[u8] {
        &self.data
    }

    fn remaining_data(&self) -> &[u8] {
        &self.data[self.pos..]
    }

    fn position(&self) -> usize {
        self.pos
    }

    fn advance(&mut self, by: usize) {
        self.pos += by;
    }

    fn restart_from(&mut self, pos: usize) -> Result<(), Self::Error> {
        if pos > self.data.len() {
            return Err(self
                .vm
                .new_index_error(format!("position {pos} from error handler out of bounds",)));
        }
        self.pos = pos;
        Ok(())
    }

    fn load_unicode_names(&self) -> Result<(), Self::Error> {
        self.vm.load_unicode_names().map_err(|_| {
            self.vm.new_exception_msg(
                self.vm.ctx.exceptions.unicode_error.to_owned(),
                "\\N escapes not supported (can't load unicodedata module)".into(),
            )
        })
    }

    fn error_decoding(&self, byte_range: Range<usize>, reason: Option<&str>) -> Self::Error {
        let vm = self.vm;

        match self.exception.get() {
            Some(exc) => {
                match update_unicode_error_attrs(
                    exc.as_object(),
                    byte_range.start,
                    byte_range.end,
                    reason,
                    vm,
                ) {
                    Ok(()) => exc.clone(),
                    Err(e) => e,
                }
            }
            None => self
                .exception
                .get_or_init(|| {
                    let reason = reason.expect(
                        "should only ever pass reason: None if an exception is already set",
                    );
                    // PyUnicodeDecodeError_Create snapshots the input as exact
                    // bytes, including when the input is a bytes subclass.
                    let data = vm.ctx.new_bytes(self.data.to_vec());
                    vm.new_unicode_decode_error(
                        vm.ctx.new_str(self.encoding),
                        data,
                        byte_range.start,
                        byte_range.end,
                        vm.ctx.new_str(reason),
                    )
                })
                .clone(),
        }
    }
}

#[derive(strum_macros::EnumString)]
#[strum(serialize_all = "lowercase")]
enum StandardError {
    Strict,
    Ignore,
    Replace,
    XmlCharRefReplace,
    BackslashReplace,
    SurrogatePass,
    SurrogateEscape,
}

impl<'a> EncodeErrorHandler<PyEncodeContext<'a>> for StandardError {
    fn handle_encode_error(
        &self,
        ctx: &mut PyEncodeContext<'a>,
        range: Range<StrSize>,
        reason: Option<&str>,
    ) -> PyResult<(EncodeReplace<PyEncodeContext<'a>>, StrSize)> {
        match self {
            Self::Strict => errors::Strict.handle_encode_error(ctx, range, reason),
            Self::Ignore => errors::Ignore.handle_encode_error(ctx, range, reason),
            Self::Replace => errors::Replace.handle_encode_error(ctx, range, reason),
            Self::XmlCharRefReplace => {
                errors::XmlCharRefReplace.handle_encode_error(ctx, range, reason)
            }
            Self::BackslashReplace => {
                errors::BackslashReplace.handle_encode_error(ctx, range, reason)
            }
            Self::SurrogatePass => SurrogatePass.handle_encode_error(ctx, range, reason),
            Self::SurrogateEscape => {
                errors::SurrogateEscape.handle_encode_error(ctx, range, reason)
            }
        }
    }
}

impl<'a> DecodeErrorHandler<PyDecodeContext<'a>> for StandardError {
    fn handle_decode_error(
        &self,
        ctx: &mut PyDecodeContext<'a>,
        byte_range: Range<usize>,
        reason: Option<&str>,
    ) -> PyResult<(PyStrRef, usize)> {
        match self {
            Self::Strict => errors::Strict.handle_decode_error(ctx, byte_range, reason),
            Self::Ignore => errors::Ignore.handle_decode_error(ctx, byte_range, reason),
            Self::Replace => errors::Replace.handle_decode_error(ctx, byte_range, reason),
            Self::XmlCharRefReplace => Err(ctx
                .vm
                .new_type_error("don't know how to handle UnicodeDecodeError in error callback")),
            Self::BackslashReplace => {
                errors::BackslashReplace.handle_decode_error(ctx, byte_range, reason)
            }
            Self::SurrogatePass => self::SurrogatePass.handle_decode_error(ctx, byte_range, reason),
            Self::SurrogateEscape => {
                errors::SurrogateEscape.handle_decode_error(ctx, byte_range, reason)
            }
        }
    }
}

pub(crate) struct ErrorsHandler<'a> {
    errors: &'a Py<PyUtf8Str>,
    resolved: OnceCell<ResolvedError>,
    use_registry: bool,
}

enum ResolvedError {
    Standard(StandardError),
    Handler(PyObjectRef),
}

impl<'a> ErrorsHandler<'a> {
    #[inline]
    pub(crate) fn new(errors: Option<&'a Py<PyUtf8Str>>, vm: &VirtualMachine) -> Self {
        if let Some(errors) = errors {
            Self {
                errors,
                resolved: OnceCell::new(),
                use_registry: false,
            }
        } else {
            Self {
                errors: identifier_utf8!(vm, strict),
                resolved: OnceCell::from(ResolvedError::Standard(StandardError::Strict)),
                use_registry: false,
            }
        }
    }

    pub(crate) fn new_registered(errors: Option<&'a Py<PyUtf8Str>>, vm: &VirtualMachine) -> Self {
        Self {
            errors: errors.unwrap_or_else(|| identifier_utf8!(vm, strict)),
            resolved: OnceCell::new(),
            use_registry: true,
        }
    }

    #[inline]
    fn resolve(&self, vm: &VirtualMachine) -> PyResult<&ResolvedError> {
        if let Some(val) = self.resolved.get() {
            return Ok(val);
        }
        let errors_str = self.errors.as_str();
        let val = if !self.use_registry
            && let Ok(standard) = errors_str.parse()
        {
            ResolvedError::Standard(standard)
        } else {
            vm.state
                .codec_registry
                .lookup_error(errors_str, vm)
                .map(ResolvedError::Handler)?
        };
        let _ = self.resolved.set(val);
        Ok(self.resolved.get().unwrap())
    }
}

impl StrBuffer for PyStrRef {
    fn is_compatible_with(&self, kind: StrKind) -> bool {
        self.kind() <= kind
    }
}

impl<'a> EncodeErrorHandler<PyEncodeContext<'a>> for ErrorsHandler<'_> {
    fn handle_encode_error(
        &self,
        ctx: &mut PyEncodeContext<'a>,
        range: Range<StrSize>,
        reason: Option<&str>,
    ) -> PyResult<(EncodeReplace<PyEncodeContext<'a>>, StrSize)> {
        let vm = ctx.vm;
        let handler = match self.resolve(vm)? {
            ResolvedError::Standard(standard) => {
                return standard.handle_encode_error(ctx, range, reason);
            }
            ResolvedError::Handler(handler) => handler,
        };
        let encode_exc = ctx.error_encoding(range.clone(), reason);
        let res = handler.call((encode_exc,), vm)?;
        let tuple_err =
            || vm.new_type_error("encoding error handler must return (str/bytes, int) tuple");
        let (replace, restart) = match res.downcast_ref::<PyTuple>().map(|tup| tup.as_slice()) {
            Some([replace, restart]) => (replace.clone(), restart),
            _ => return Err(tuple_err()),
        };
        let restart = isize::try_from(restart.try_index(vm)?.as_bigint())
            .map_err(|_| vm.new_overflow_error("Python int too large to convert to C ssize_t"))?;
        let replace = match_class!(match replace {
            s @ PyStr => EncodeReplace::Str(s),
            b @ PyBytes => EncodeReplace::Bytes(b),
            _ => return Err(tuple_err()),
        });
        let restart = if restart < 0 {
            ctx.data.char_len() as isize + restart
        } else {
            restart
        };
        if restart < 0 || restart as usize > ctx.data.char_len() {
            return Err(vm.new_index_error(format!(
                "position {restart} from error handler out of bounds"
            )));
        }
        let restart = restart as usize;
        let restart = if restart == range.end.chars {
            range.end
        } else {
            StrSize {
                chars: restart,
                bytes: ctx
                    .data
                    .as_wtf8()
                    .code_point_indices()
                    .nth(restart)
                    .map_or_else(|| ctx.data.byte_len(), |(i, _)| i),
            }
        };
        Ok((replace, restart))
    }
}

impl<'a> DecodeErrorHandler<PyDecodeContext<'a>> for ErrorsHandler<'_> {
    fn handle_decode_error(
        &self,
        ctx: &mut PyDecodeContext<'a>,
        byte_range: Range<usize>,
        reason: Option<&str>,
    ) -> PyResult<(PyStrRef, usize)> {
        let vm = ctx.vm;
        ctx.encoding = ctx.effective_encoding();
        let handler = match self.resolve(vm)? {
            ResolvedError::Standard(standard) => {
                return standard.handle_decode_error(ctx, byte_range, reason);
            }
            ResolvedError::Handler(handler) => handler,
        };
        let decode_exc = ctx.error_decoding(byte_range, reason);
        if matches!(ctx.data, PyDecodeData::Original(_)) {
            // Release the original buffer's read guard before calling Python.
            // A retained exception may have been changed by a mapping callback;
            // only validate its object after the error handler can repair it.
            let data_bytes = decode_exc
                .as_object()
                .get_attr("object", vm)?
                .downcast::<PyBytes>()
                .map_err(|_| {
                    vm.new_type_error("UnicodeError 'object' attribute must be a bytes")
                })?;
            ctx.data = PyDecodeData::Modified(data_bytes);
        }
        let res = handler.call((decode_exc.clone(),), vm)?;
        let tuple_err = || vm.new_type_error("decoding error handler must return (str, int) tuple");
        let (replace, restart) = match res.downcast_ref::<PyTuple>().map(|tup| tup.as_slice()) {
            Some([replace, restart]) => {
                let replace = replace
                    .downcast_ref::<PyStr>()
                    .ok_or_else(tuple_err)?
                    .to_owned();
                let restart =
                    isize::try_from(restart.try_index(vm)?.as_bigint()).map_err(|_| {
                        vm.new_overflow_error("Python int too large to convert to C ssize_t")
                    })?;
                (replace, restart)
            }
            _ => return Err(tuple_err()),
        };
        // Result validation (including __index__) precedes re-reading object.
        let new_data = decode_exc
            .as_object()
            .get_attr("object", vm)?
            .downcast::<PyBytes>()
            .map_err(|_| vm.new_type_error("UnicodeError 'object' attribute must be a bytes"))?;
        ctx.data = PyDecodeData::Modified(new_data);
        let restart = if restart < 0 {
            ctx.data.len() as isize + restart
        } else {
            restart
        };
        if restart < 0 || restart as usize > ctx.data.len() {
            return Err(vm.new_index_error(format!(
                "position {restart} from error handler out of bounds"
            )));
        }
        Ok((replace, restart as usize))
    }
}

fn call_native_encode_error<E>(
    handler: E,
    err: PyObjectRef,
    vm: &VirtualMachine,
) -> PyResult<(PyObjectRef, usize)>
where
    for<'a> E: EncodeErrorHandler<PyEncodeContext<'a>>,
{
    // let err = err.
    let range = extract_unicode_error_range(&err, vm)?;
    let s = PyStrRef::try_from_object(vm, err.get_attr("object", vm)?)?;
    let s_encoding = PyUtf8StrRef::try_from_object(vm, err.get_attr("encoding", vm)?)?;
    let mut ctx = PyEncodeContext {
        vm,
        encoding: s_encoding.as_str(),
        data: &s,
        pos: StrSize::default(),
        exception: OnceCell::from(err.downcast().unwrap()),
    };
    let mut iter = s.as_wtf8().code_point_indices();
    let start = StrSize {
        chars: range.start,
        bytes: iter.nth(range.start).unwrap().0,
    };
    let end = StrSize {
        chars: range.end,
        bytes: if let Some(n) = range.len().checked_sub(1) {
            iter.nth(n).map_or_else(|| s.byte_len(), |(i, _)| i)
        } else {
            start.bytes
        },
    };
    let (replace, restart) = handler.handle_encode_error(&mut ctx, start..end, None)?;
    let replace = match replace {
        EncodeReplace::Str(s) => s.into(),
        EncodeReplace::Bytes(b) => b.into(),
    };
    Ok((replace, restart.chars))
}

fn call_native_decode_error<E>(
    handler: E,
    err: PyObjectRef,
    vm: &VirtualMachine,
) -> PyResult<(PyObjectRef, usize)>
where
    for<'a> E: DecodeErrorHandler<PyDecodeContext<'a>>,
{
    let range = extract_unicode_error_range(&err, vm)?;
    let s = ArgBytesLike::try_from_object(vm, err.get_attr("object", vm)?)?;
    let s_encoding = PyUtf8StrRef::try_from_object(vm, err.get_attr("encoding", vm)?)?;
    let mut ctx = PyDecodeContext {
        vm,
        encoding: s_encoding.as_str(),
        data: PyDecodeData::Original(s.borrow_buf()),
        pos: 0,
        exception: OnceCell::from(err.downcast().unwrap()),
    };
    let (replace, restart) = handler.handle_decode_error(&mut ctx, range, None)?;
    Ok((replace.into(), restart))
}

// this is a hack, for now
fn call_native_translate_error<E>(
    handler: E,
    err: PyObjectRef,
    vm: &VirtualMachine,
) -> PyResult<(PyObjectRef, usize)>
where
    for<'a> E: EncodeErrorHandler<PyEncodeContext<'a>>,
{
    // let err = err.
    let range = extract_unicode_error_range(&err, vm)?;
    let s = PyStrRef::try_from_object(vm, err.get_attr("object", vm)?)?;
    let mut ctx = PyEncodeContext {
        vm,
        encoding: "",
        data: &s,
        pos: StrSize::default(),
        exception: OnceCell::from(err.downcast().unwrap()),
    };
    let mut iter = s.as_wtf8().code_point_indices();
    let start = StrSize {
        chars: range.start,
        bytes: iter.nth(range.start).unwrap().0,
    };
    let end = StrSize {
        chars: range.end,
        bytes: if let Some(n) = range.len().checked_sub(1) {
            iter.nth(n).map_or_else(|| s.byte_len(), |(i, _)| i)
        } else {
            start.bytes
        },
    };
    let (replace, restart) = handler.handle_encode_error(&mut ctx, start..end, None)?;
    let replace = match replace {
        EncodeReplace::Str(s) => s.into(),
        EncodeReplace::Bytes(b) => b.into(),
    };
    Ok((replace, restart.chars))
}

// TODO: exceptions with custom payloads
fn extract_unicode_error_range(err: &PyObject, vm: &VirtualMachine) -> PyResult<Range<usize>> {
    let start = err.get_attr("start", vm)?;
    let start = start.try_into_value(vm)?;

    let end = err.get_attr("end", vm)?;
    let end = end.try_into_value(vm)?;

    Ok(Range { start, end })
}

fn update_unicode_error_attrs(
    err: &PyObject,
    start: usize,
    end: usize,
    reason: Option<&str>,
    vm: &VirtualMachine,
) -> PyResult<()> {
    err.set_attr("start", start.to_pyobject(vm), vm)?;
    err.set_attr("end", end.to_pyobject(vm), vm)?;
    if let Some(reason) = reason {
        err.set_attr("reason", reason.to_pyobject(vm), vm)?;
    }
    Ok(())
}

#[inline]
fn is_encode_err(err: &PyObject, vm: &VirtualMachine) -> bool {
    err.fast_isinstance(vm.ctx.exceptions.unicode_encode_error)
}

#[inline]
fn is_decode_err(err: &PyObject, vm: &VirtualMachine) -> bool {
    err.fast_isinstance(vm.ctx.exceptions.unicode_decode_error)
}

#[inline]
fn is_translate_err(err: &PyObject, vm: &VirtualMachine) -> bool {
    err.fast_isinstance(vm.ctx.exceptions.unicode_translate_error)
}

fn bad_err_type(err: &PyObject, vm: &VirtualMachine) -> PyBaseExceptionRef {
    vm.new_type_error(format!(
        "don't know how to handle {} in error callback",
        err.class().name()
    ))
}

fn strict_errors(err: PyObjectRef, vm: &VirtualMachine) -> PyResult {
    Err(err
        .downcast()
        .unwrap_or_else(|_| vm.new_type_error("codec must pass exception instance")))
}

fn ignore_errors(err: PyObjectRef, vm: &VirtualMachine) -> PyResult<(PyObjectRef, usize)> {
    if is_encode_err(&err, vm) || is_decode_err(&err, vm) || is_translate_err(&err, vm) {
        let range = extract_unicode_error_range(&err, vm)?;
        Ok((vm.ctx.new_str(ascii!("")).into(), range.end))
    } else {
        Err(bad_err_type(&err, vm))
    }
}

fn replace_errors(err: PyObjectRef, vm: &VirtualMachine) -> PyResult<(PyObjectRef, usize)> {
    if is_encode_err(&err, vm) {
        call_native_encode_error(errors::Replace, err, vm)
    } else if is_decode_err(&err, vm) {
        call_native_decode_error(errors::Replace, err, vm)
    } else if is_translate_err(&err, vm) {
        // char::REPLACEMENT_CHARACTER as a str
        let replacement_char = "\u{FFFD}";
        let range = extract_unicode_error_range(&err, vm)?;
        let replace = replacement_char.repeat(range.end - range.start);
        Ok((replace.to_pyobject(vm), range.end))
    } else {
        Err(bad_err_type(&err, vm))
    }
}

fn xmlcharrefreplace_errors(
    err: PyObjectRef,
    vm: &VirtualMachine,
) -> PyResult<(PyObjectRef, usize)> {
    if is_encode_err(&err, vm) {
        call_native_encode_error(errors::XmlCharRefReplace, err, vm)
    } else {
        Err(bad_err_type(&err, vm))
    }
}

fn backslashreplace_errors(
    err: PyObjectRef,
    vm: &VirtualMachine,
) -> PyResult<(PyObjectRef, usize)> {
    if is_decode_err(&err, vm) {
        call_native_decode_error(errors::BackslashReplace, err, vm)
    } else if is_encode_err(&err, vm) {
        call_native_encode_error(errors::BackslashReplace, err, vm)
    } else if is_translate_err(&err, vm) {
        call_native_translate_error(errors::BackslashReplace, err, vm)
    } else {
        Err(bad_err_type(&err, vm))
    }
}

fn namereplace_errors(err: PyObjectRef, vm: &VirtualMachine) -> PyResult<(PyObjectRef, usize)> {
    if is_encode_err(&err, vm) {
        vm.load_unicode_names()?;
        call_native_encode_error(errors::NameReplace, err, vm)
    } else {
        Err(bad_err_type(&err, vm))
    }
}

fn surrogatepass_errors(err: PyObjectRef, vm: &VirtualMachine) -> PyResult<(PyObjectRef, usize)> {
    if is_encode_err(&err, vm) {
        call_native_encode_error(SurrogatePass, err, vm)
    } else if is_decode_err(&err, vm) {
        call_native_decode_error(SurrogatePass, err, vm)
    } else {
        Err(bad_err_type(&err, vm))
    }
}

fn surrogateescape_errors(err: PyObjectRef, vm: &VirtualMachine) -> PyResult<(PyObjectRef, usize)> {
    if is_encode_err(&err, vm) {
        call_native_encode_error(errors::SurrogateEscape, err, vm)
    } else if is_decode_err(&err, vm) {
        call_native_decode_error(errors::SurrogateEscape, err, vm)
    } else {
        Err(bad_err_type(&err, vm))
    }
}
