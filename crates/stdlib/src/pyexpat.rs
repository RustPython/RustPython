//! Pyexpat builtin module
//!
//! ## Incremental parsing / threading protocol
//!
//! `xml.etree.ElementTree`, `xml.sax`, and similar callers feed a document to
//! `Parse()`/`ParseFile()` in many small chunks (e.g. 64KB at a time) rather
//! than all at once, and expect the parser to retain state across those
//! calls the way libexpat's `XML_Parse` does. `xml-rs`'s `EventReader` has no
//! API to pause and resume across separate `Read` sources, so two backends
//! are provided (`Backend::Threaded`/`Backend::Sync`), selected per-parser
//! the first time it is fed (`PyExpatLikeXmlParser::feed_inner`):
//!
//! - `Backend::Threaded` (`ParserStream`, used wherever an OS thread can be
//!   spawned) drives one `EventReader` to completion on a dedicated
//!   background thread, fed through a `Read` implementation (`FeedReader`)
//!   backed by a shared byte queue (`FeedBuffer`). This keeps the
//!   per-`Parse()` cost proportional to the size of that call's chunk,
//!   rather than to the whole document seen so far. See the protocol notes
//!   below.
//! - `Backend::Sync` (`SyncParser`) is used on targets that cannot spawn
//!   threads (currently `wasm32`), or if spawning fails at runtime. It
//!   appends every chunk to a persistent buffer and re-parses the buffer
//!   from scratch on each `Parse()`/`ParseFile()` call, replaying only the
//!   events at or beyond the count already dispatched by previous calls.
//!   This is correct across chunk boundaries but costs O(total bytes fed so
//!   far) per call, so it is only used where the threaded backend is
//!   unavailable.
//!
//! Both backends share `LineTracker` to convert `xml-rs`'s row/column
//! `TextPosition` into `CurrentLineNumber`/`CurrentColumnNumber`/
//! `CurrentByteIndex`, so the two backends report identical positions and
//! identical handler/error semantics.
//!
//! `Backend::Threaded` protocol, implemented by
//! `ParserStream`/`FeedBuffer`/`run_parser_thread`:
//! - `ParserCreate()` does not spawn a thread; one is spawned lazily by the
//!   first `Parse()`/`ParseFile()` call, so a parser created and dropped
//!   without being fed leaks nothing.
//! - `Parse(data, isfinal)` pushes `data` into the `FeedBuffer` (closing it
//!   if `isfinal`), wakes the parser thread via a `Condvar`, then drains
//!   (`pump`) the message channel the parser thread reports events through,
//!   dispatching each to its handler *on the calling thread* -- the parser
//!   thread itself never touches the VM or calls into Python.
//! - When the parser thread's `Read::read` finds the buffer empty and not
//!   yet closed, it sends `ParserMsg::NeedMore` and blocks on the `Condvar`.
//!   Seeing `NeedMore` is how the calling thread knows the parser thread has
//!   consumed everything fed so far and it is safe to return control to
//!   Python; `ParserMsg::Finished`/`Error` mean the thread has exited.
//! - If a handler raises, `pump` stops dispatching and propagates the error
//!   immediately, clears registered handlers, and stops the backend. Like
//!   libexpat's non-resumable callback abort, later `Parse()` calls report
//!   that parsing has finished.
//! - Calling `Parse()`/`ParseFile()` reentrantly (e.g. from within a
//!   handler) would deadlock waiting on a channel that same call is meant to
//!   drain, so it is rejected with a `RuntimeError` via a `busy` flag
//!   instead (shared with `Backend::Sync`).
//! - Dropping the parser (`ParserStream::drop`) always stops (`FeedBuffer`
//!   is marked stopped, waking any blocked `read()`) and joins the thread,
//!   so no thread is ever leaked, whether or not the parser was ever fed to
//!   completion.
//! - If spawning the background thread fails at runtime (e.g. the platform
//!   claims thread support but is out of resources), `Backend::new` falls
//!   back to `Backend::Sync` for that parser instead of panicking.
//!
//! ## Fork safety
//!
//! `fork()` only ever keeps the calling thread; every other OS thread the
//! parent had simply vanishes from the child's point of view, without
//! running its destructors or releasing whatever it held. Two hazards
//! follow for `Backend::Threaded`, both observed to crash the child (not
//! just theoretical UB) when exercised (e.g. `platform.mac_ver()`, which
//! parses a plist through `plistlib`/`pyexpat`, called once before
//! `os.fork()` and again in the child):
//! - A `ParserStream` inherited from before the fork (kept alive past the
//!   fork by a reference cycle, e.g. plistlib's parser/handler cycle, until
//!   GC runs) may have its background thread gone but its `FeedBuffer`
//!   mutex/condvar and channel still exist. If that thread was holding one
//!   of those locks (or blocked in `Condvar::wait`, which reacquires the
//!   mutex internally) at the instant of `fork()`, the lock looks "held"
//!   forever in the child, and even *destroying* a POSIX mutex that looks
//!   held is undefined behavior, not just locking it.
//! - Spawning a *brand new* parser thread from the child -- the common case,
//!   e.g. a fresh `ParserCreate()` used for the first time after `fork()`
//!   -- was empirically found to reliably crash the process during the new
//!   thread's startup, even with no inherited `ParserStream` involved at
//!   all (confirmed by bisecting away every other explanation: a plain
//!   Python-level `threading.Thread` survives the same fork fine, since it
//!   goes through this VM's own thread bookkeeping, which
//!   `stop_the_world`/`reinit_after_fork` (see `crates/vm/src/vm/mod.rs`,
//!   `crates/vm/src/stdlib/posix.rs`) already make fork-safe; a raw
//!   `std::thread::spawn` bypasses all of that).
//!
//! Both are handled the same way: a `pthread_atfork` child hook (registered
//! once, lazily, the first time a parser thread is spawned) sets a
//! process-wide, permanently-sticky flag the instant this process is ever
//! the child of a `fork()`. Once set:
//! - `ParserStream::try_spawn` refuses to spawn a new thread at all (falls
//!   back to `Backend::Sync`, exactly as on targets that cannot spawn
//!   threads in the first place), which is what actually avoids the second
//!   hazard above -- a *fresh* parser created in the child still works,
//!   just via the slower backend.
//! - Feeding an inherited `Backend::Threaded` raises a clear `ExpatError`
//!   instead of touching its `FeedBuffer`/channel, and dropping it (from
//!   GC, in `ParserStream::drop`) leaks its `JoinHandle`/buffer/channel
//!   rather than joining or destroying them -- one abandoned parser thread
//!   per fork-with-a-parser-mid-flight is a bounded, one-time cost, not a
//!   live hazard, and is exactly the `mem::forget`-the-handle approach
//!   `Backend::Sync` never needs because it never owns a thread.
//!
//! The parent process is never affected: the `pthread_atfork` *child* hook
//! only ever runs inside the child, so the flag (and therefore this whole
//! code path) stays off for the parent's own parsers.

// spell-checker: ignore libexpat

pub(crate) use _pyexpat::module_def;

macro_rules! create_property {
    ($ctx: expr, $name: expr, $class: expr, $element: ident) => {
        let attr = $ctx.new_static_getset(
            $name,
            $class,
            move |this: &Py<PyExpatLikeXmlParser>| this.$element.read().clone(),
            move |this: &Py<PyExpatLikeXmlParser>, func: PyObjectRef| *this.$element.write() = func,
        );

        $class.set_attr($ctx.intern_str($name), attr.into());
    };
}

macro_rules! create_readonly_int_property {
    ($ctx: expr, $name: expr, $class: expr, $element: ident) => {
        let getset = crate::vm::builtins::PyGetSet::new($name, $class, $ctx).with_get(
            move |this: &Py<PyExpatLikeXmlParser>, vm: &VirtualMachine| -> PyObjectRef {
                vm.ctx.new_int(*this.$element.read()).into()
            },
        );
        let attr = crate::vm::PyPayload::into_ref(getset, $ctx);

        $class.set_attr($ctx.intern_str($name), attr.into());
    };
}

macro_rules! create_bool_property {
    ($ctx: expr, $name: expr, $class: expr, $element: ident) => {
        let attr = $ctx.new_static_getset(
            $name,
            $class,
            move |this: &Py<PyExpatLikeXmlParser>| this.$element.read().clone(),
            move |this: &Py<PyExpatLikeXmlParser>,
                  value: PyObjectRef,
                  vm: &VirtualMachine|
                  -> PyResult<()> {
                let bool_value = value.is_true(vm)?;
                *this.$element.write() = vm.ctx.new_bool(bool_value).into();
                Ok(())
            },
        );

        $class.set_attr($ctx.intern_str($name), attr.into());
    };
}

#[pymodule(name = "pyexpat")]
mod _pyexpat {
    use crate::vm::{
        AsObject, Context, Py, PyObjectRef, PyPayload, PyRef, PyResult, TryFromObject,
        VirtualMachine,
        builtins::{
            PyByteArray, PyBytes, PyException, PyInt, PyModule, PyStr, PyStrRef, PyType,
            PyUtf8StrRef,
        },
        extend_module,
        function::{
            ArgIndex, ArgIntoBool, ArgStrOrBytesLike, IntoFuncArgs, OptionalArg, OptionalOption,
            PySetterValue,
        },
        types::Constructor,
    };
    use alloc::borrow::Cow;
    use alloc::collections::VecDeque;
    use alloc::rc::Rc;
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
    use rustpython_common::lock::PyRwLock;
    use std::io::Read;
    use xml::common::Position;
    use xml::reader::XmlEvent;

    pub(crate) fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        __module_exec(vm, module);

        // Add submodules
        let model = super::_model::module_def(&vm.ctx).create_module(vm)?;
        let errors_def = super::_errors::module_def(&vm.ctx);
        let errors = errors_def.create_module(vm)?;
        errors_def.exec_module(vm, &errors)?;
        vm.sys_module.get_attr("modules", vm)?.set_item(
            "pyexpat.errors",
            errors.clone().into(),
            vm,
        )?;

        extend_module!(vm, module, {
            "model" => model,
            "errors" => errors,
        });

        Ok(())
    }

    #[pyfunction(name = "ErrorString")]
    fn error_string(code: ArgIndex, vm: &VirtualMachine) -> PyResult<Option<&'static str>> {
        let code = code
            .into_int_ref()
            .try_to_primitive::<core::ffi::c_long>(vm)?;
        // CPython converts a C long to int before calling XML_ErrorString.
        let index = (code as core::ffi::c_int).wrapping_sub(1) as usize;
        Ok(super::_errors::ERRORS
            .get(index)
            .map(|(_, message)| *message))
    }

    type MutableObject = PyRwLock<PyObjectRef>;

    // Do not use Encoding::from_str here: xml-rs also accepts name prefixes.
    fn native_encoding(name: &str) -> Option<xml::Encoding> {
        match name.to_ascii_uppercase().as_str() {
            "UTF-8" => Some(xml::Encoding::Utf8),
            "UTF-16" => Some(xml::Encoding::Utf16),
            "UTF-16LE" => Some(xml::Encoding::Utf16Le),
            "UTF-16BE" => Some(xml::Encoding::Utf16Be),
            "ISO-8859-1" => Some(xml::Encoding::Latin1),
            "US-ASCII" => Some(xml::Encoding::Ascii),
            _ => None,
        }
    }

    /// xml-rs emits StartDocument even without a declaration and fills in
    /// omitted values. Retain only the initial declaration to recover that
    /// information; the backend still validates it before any callback.
    #[derive(Debug, Default)]
    struct DeclarationPrefix {
        bytes: Vec<u8>,
        complete: bool,
    }

    impl DeclarationPrefix {
        fn text(&self) -> String {
            PreambleLayout::detect(&self.bytes).decode(&self.bytes)
        }

        fn record(&mut self, chunk: &[u8]) {
            if self.complete {
                return;
            }
            for &byte in chunk {
                self.bytes.push(byte);
                if self.bytes.len() >= 2
                    && self.bytes.len() <= 16
                    && !PreambleLayout::UTF8_BOM.starts_with(&self.bytes)
                {
                    let text = self.text();
                    if (!"<?xml".starts_with(&text) && !text.starts_with("<?xml"))
                        || text.strip_prefix("<?xml").is_some_and(|tail| {
                            !tail.is_empty() && !tail.starts_with([' ', '\t', '\r', '\n'])
                        })
                    {
                        self.bytes.clear();
                        self.complete = true;
                        break;
                    }
                }
                if self.bytes.ends_with(b"?>")
                    || (self.bytes.len().is_multiple_of(2)
                        && (self.bytes.ends_with(&[b'?', 0, b'>', 0])
                            || self.bytes.ends_with(&[0, b'?', 0, b'>'])))
                {
                    self.complete = true;
                    break;
                }
            }
        }

        fn take(&mut self) -> Option<String> {
            let text = self.text();
            self.bytes.clear();
            self.complete = true;
            text.strip_prefix("<?xml")
                .filter(|tail| tail.starts_with([' ', '\t', '\r', '\n']))
                .map(str::to_owned)
        }
    }

    // Extract an attribute; validate declaration grammar before callbacks or codec lookup.
    fn declaration_value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        let (_, value) = text.split_once(name)?;
        let value = value.trim_start().strip_prefix('=')?.trim_start();
        let quote = value.chars().next()?;
        value.get(1..)?.split(quote).next()
    }

    #[pyattr(name = "version_info")]
    pub(super) const VERSION_INFO: (u32, u32, u32) = (2, 7, 1);

    #[pyattr]
    const XML_PARAM_ENTITY_PARSING_NEVER: i32 = 0;
    #[pyattr]
    const XML_PARAM_ENTITY_PARSING_UNLESS_STANDALONE: i32 = 1;
    #[pyattr]
    const XML_PARAM_ENTITY_PARSING_ALWAYS: i32 = 2;

    #[pyattr]
    #[pyattr(name = "XMLParserType")]
    #[pyclass(name = "xmlparser", traverse)]
    #[derive(Debug, PyPayload)]
    pub(super) struct PyExpatLikeXmlParser {
        #[pytraverse(skip)]
        namespace_separator: Option<String>,
        #[pytraverse(skip)]
        encoding: Option<String>,
        #[pytraverse(skip)]
        declaration: PyRwLock<DeclarationPrefix>,
        #[pytraverse(skip)]
        initial_bytes: PyRwLock<Vec<u8>>,
        #[pytraverse(skip)]
        input_unicode: PyRwLock<Option<bool>>,
        #[pytraverse(skip)]
        base: PyRwLock<Option<String>>,
        // Position of the last event produced, exposed as CurrentLineNumber /
        // CurrentColumnNumber / CurrentByteIndex (mirrors libexpat's
        // XML_GetCurrent* family). Updated before each handler invocation.
        #[pytraverse(skip)]
        current_line: PyRwLock<i64>,
        #[pytraverse(skip)]
        current_column: PyRwLock<i64>,
        #[pytraverse(skip)]
        current_byte_index: PyRwLock<i64>,
        // Incremental-parsing state: Parse()/ParseFile() may be called
        // multiple times with successive chunks of the same document (e.g.
        // xml.etree.ElementTree and genshi both feed input in ~64KB chunks).
        // See the module-level `//!` doc comment for the full
        // threaded/sync-backend protocol; `backend` is `None` until the
        // first `Parse()`/`ParseFile()` call, so a parser that is created
        // and dropped without ever being fed never spawns a thread or
        // allocates a buffer.
        #[pytraverse(skip)]
        backend: PyRwLock<Option<Backend>>,
        // Guards against Parse()/ParseFile() being invoked reentrantly (e.g.
        // a handler calling Parse() on its own parser), which would
        // otherwise deadlock waiting on a channel this same call is meant to
        // drain.
        #[pytraverse(skip)]
        busy: AtomicBool,
        // Prevent creating another backend after finalization or fork failure.
        #[pytraverse(skip)]
        finished: AtomicBool,
        // Zero while active; otherwise the error returned on another Parse call.
        // Successful completion and callback aborts use XML_ERROR_FINISHED.
        #[pytraverse(skip)]
        terminal_error_code: AtomicI32,
        #[pytraverse(skip)]
        namespace_stack: PyRwLock<Vec<(xml::namespace::Namespace, Vec<String>)>>,
        #[pytraverse(skip)]
        element_depth: AtomicUsize,
        #[pytraverse(skip)]
        document_element_closed: AtomicBool,
        #[pytraverse(skip)]
        reparse_deferral_enabled: AtomicBool,
        #[pytraverse(skip)]
        parameter_entity_parsing: AtomicI32,
        #[pytraverse(skip)]
        use_foreign_dtd: AtomicBool,
        #[pytraverse(skip)]
        standalone: AtomicBool,
        #[pytraverse(skip)]
        external_subset_handled: AtomicBool,
        /// General entities declared external and parsed in the internal
        /// subset (name -> (system_id, public_id)), armed when the Doctype
        /// event dispatches so external-entity markers in later events can
        /// be recognized and resolved.
        #[pytraverse(skip)]
        external_entities: PyRwLock<ExternalEntityMap>,
        #[pytraverse(skip)]
        started: AtomicBool,
        #[pytraverse(skip)]
        external_entity: Option<ExternalEntity>,
        parent: Option<PyExpatLikeXmlParserRef>,
        start_element: MutableObject,
        end_element: MutableObject,
        character_data: MutableObject,
        entity_decl: MutableObject,
        #[pytraverse(skip)]
        character_buffer: PyRwLock<CharacterBuffer>,
        namespace_prefixes: MutableObject,
        ordered_attributes: MutableObject,
        specified_attributes: MutableObject,
        #[pymember]
        intern: PyObjectRef,
        // Additional handlers (stubs for compatibility)
        processing_instruction: MutableObject,
        unparsed_entity_decl: MutableObject,
        notation_decl: MutableObject,
        start_namespace_decl: MutableObject,
        end_namespace_decl: MutableObject,
        comment: MutableObject,
        start_cdata_section: MutableObject,
        end_cdata_section: MutableObject,
        default: MutableObject,
        default_expand: MutableObject,
        not_standalone: MutableObject,
        external_entity_ref: MutableObject,
        start_doctype_decl: MutableObject,
        end_doctype_decl: MutableObject,
        xml_decl: MutableObject,
        element_decl: MutableObject,
        attlist_decl: MutableObject,
        skipped_entity: MutableObject,
    }
    #[derive(Debug)]
    struct CharacterBuffer {
        size: usize,
        data: Option<String>,
    }

    fn new_character_buffer(size: usize, vm: &VirtualMachine) -> PyResult<String> {
        let mut data = String::new();
        data.try_reserve_exact(size)
            .map_err(|_| vm.new_memory_error(""))?;
        Ok(data)
    }

    type PyExpatLikeXmlParserRef = PyRef<PyExpatLikeXmlParser>;

    #[inline]
    fn invoke_handler<T>(vm: &VirtualMachine, handler: &MutableObject, args: T) -> PyResult<()>
    where
        T: IntoFuncArgs,
    {
        // Clone the handler while holding the read lock, then release the lock
        let handler = handler.read().clone();
        if vm.is_none(&handler) {
            return Ok(());
        }
        // Mirrors libexpat/CPython: an exception raised from a handler aborts
        // parsing and propagates out of Parse()/ParseFile(), instead of being
        // silently discarded.
        handler.call(args, vm)?;
        Ok(())
    }

    #[derive(Debug)]
    struct ExternalEntity {
        context: Option<String>,
        encoding: Option<String>,
    }

    struct Doctype {
        name: String,
        system_id: Option<String>,
        public_id: Option<String>,
        has_internal_subset: bool,
        /// Whether the internal subset contains parameter-entity references
        /// (blanked out for xml-rs by the input filter); they may pull in
        /// declarations from the unparsed external subset.
        has_parameter_entity_reference: bool,
        /// Position of the closing `>` of the DOCTYPE declaration, where
        /// libexpat reports `EndDoctypeDeclHandler` (line, column, byte
        /// index). `-1` until filled in from the input filter's record.
        end_line: i64,
        end_column: i64,
        end_byte_index: i64,
    }

    impl Doctype {
        fn from_reader<R: Read>(parser: &xml::EventReader<R>, event: &XmlEvent) -> Option<Self> {
            let XmlEvent::Doctype { syntax } = event else {
                return None;
            };
            let ids = parser.doctype_ids()?;
            let mut quote = None;
            let has_internal_subset = syntax.chars().any(|character| {
                if let Some(delimiter) = quote {
                    if character == delimiter {
                        quote = None;
                    }
                } else if matches!(character, '\'' | '"') {
                    quote = Some(character);
                } else if character == '[' {
                    return true;
                }
                false
            });
            Some(Self {
                name: ids.name().to_owned(),
                system_id: ids.system_id().map(str::to_owned),
                public_id: ids.public_id().map(str::to_owned),
                has_internal_subset,
                has_parameter_entity_reference: false,
                end_line: -1,
                end_column: -1,
                end_byte_index: -1,
            })
        }
    }

    type ExternalEntityIds = (Option<String>, Option<String>);
    type ExternalEntityMap = alloc::collections::BTreeMap<String, ExternalEntityIds>;

    /// A general entity declared external and parsed (no value, no NDATA
    /// notation): references to it are reported through
    /// `ExternalEntityRefHandler` instead of being expanded by xml-rs.
    fn is_external_parsed_entity(
        parameter: bool,
        value: Option<&String>,
        notation: Option<&String>,
        system_id: Option<&String>,
    ) -> bool {
        !parameter && value.is_none() && notation.is_none() && system_id.is_some()
    }

    /// A declaration collected from an internal DTD subset, to be replayed
    /// as libexpat declaration callbacks when the `Doctype` event is
    /// dispatched. xml-rs consumes the internal subset without exposing any
    /// of it, so the declarations are recovered from the `Doctype` event's
    /// full `syntax` text.
    #[derive(Debug)]
    enum DtdDeclaration {
        Comment(String),
        ProcessingInstruction(String, String),
        Element(String, String),
        Attlist(String, String, String, Option<String>, bool),
        Notation(String, Option<String>, Option<String>),
        Entity {
            name: String,
            parameter: bool,
            value: Option<String>,
            system_id: Option<String>,
            public_id: Option<String>,
            notation: Option<String>,
        },
    }

    fn normalize_public_id(value: &str) -> String {
        let mut normalized = String::with_capacity(value.len());
        let mut pending_space = false;
        for character in value.chars() {
            if matches!(character, ' ' | '\t' | '\r' | '\n') {
                pending_space = !normalized.is_empty();
            } else {
                if pending_space {
                    normalized.push(' ');
                    pending_space = false;
                }
                normalized.push(character);
            }
        }
        normalized
    }

    /// Resolve character references inside a declared entity value for the
    /// `EntityDeclHandler` callback (xml-rs expands them at reference time,
    /// but the declaration callback must already report the resolved text).
    fn decode_xml_entity_value(value: &str) -> String {
        let mut output = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(start) = rest.find("&#") {
            output.push_str(&rest[..start]);
            let after_start = &rest[start + 2..];
            let Some(end) = after_start.find(';') else {
                output.push_str(&rest[start..]);
                return output;
            };
            let number = &after_start[..end];
            let decoded = if let Some(digits) = number
                .strip_prefix('x')
                .or_else(|| number.strip_prefix('X'))
            {
                u32::from_str_radix(digits, 16).ok()
            } else {
                number.parse().ok()
            }
            .and_then(char::from_u32);
            if let Some(character) = decoded {
                output.push(character);
            } else {
                output.push_str(&rest[start..=(start + 2 + end)]);
            }
            rest = &after_start[end + 1..];
        }
        output.push_str(rest);
        output
    }

    fn normalize_attlist_default(value: &str, kind: &str) -> String {
        let decoded = decode_xml_entity_value(value);
        let replaced = decoded.replace(['\t', '\r', '\n'], " ");
        if kind == "CDATA" {
            replaced
        } else {
            replaced.split_whitespace().collect::<Vec<_>>().join(" ")
        }
    }

    /// Tokenize every `<!...>` declaration of an internal DTD subset in
    /// document order. Comments and processing instructions are reported as
    /// declarations too, mirroring libexpat's callback order.
    fn dtd_declarations(syntax: &str) -> Vec<DtdDeclaration> {
        let Some((subset_start, subset_end)) = internal_subset_bounds(syntax) else {
            return Vec::new();
        };
        let subset = &syntax[subset_start + 1..subset_end];
        let mut declarations = Vec::new();
        let mut offset = 0;
        while let Some(relative) = subset[offset..].find('<') {
            let start = offset + relative;
            if subset[start..].starts_with("<!--") {
                let Some(end) = subset[start + 4..].find("-->") else {
                    break;
                };
                declarations.push(DtdDeclaration::Comment(
                    subset[start + 4..start + 4 + end].to_owned(),
                ));
                offset = start + 4 + end + 3;
                continue;
            }
            if subset[start..].starts_with("<?") {
                let Some(end) = subset[start + 2..].find("?>") else {
                    break;
                };
                let content = subset[start + 2..start + 2 + end].trim_start();
                let split = content.find(char::is_whitespace).unwrap_or(content.len());
                declarations.push(DtdDeclaration::ProcessingInstruction(
                    content[..split].to_owned(),
                    content[split..].to_owned(),
                ));
                offset = start + 2 + end + 2;
                continue;
            }
            if !subset[start..].starts_with("<!") {
                offset = start + 1;
                continue;
            }
            let rest = &subset[start + 2..];
            let mut quote = None;
            let Some(end) = rest.char_indices().find_map(|(index, character)| {
                if let Some(delimiter) = quote {
                    if character == delimiter {
                        quote = None;
                    }
                } else if matches!(character, '\'' | '"') {
                    quote = Some(character);
                } else if character == '>' {
                    return Some(index);
                }
                None
            }) else {
                break;
            };
            let declaration = rest[..end].trim();
            let mut tokens = Vec::new();
            let mut quoted_tokens = Vec::new();
            let mut token = String::new();
            let mut token_quote = None;
            let mut group_depth = 0;
            for character in declaration.chars() {
                if let Some(delimiter) = token_quote {
                    if character == delimiter {
                        token_quote = None;
                        tokens.push(core::mem::take(&mut token));
                        quoted_tokens.push(true);
                    } else {
                        token.push(character);
                    }
                } else if matches!(character, '\'' | '"') {
                    if !token.is_empty() {
                        tokens.push(core::mem::take(&mut token));
                        quoted_tokens.push(false);
                    }
                    token_quote = Some(character);
                } else if character == '(' {
                    token.push(character);
                    group_depth += 1;
                } else if character == ')' && group_depth > 0 {
                    group_depth -= 1;
                    token.push(character);
                } else if character.is_whitespace() {
                    if group_depth == 0 && !token.is_empty() {
                        tokens.push(core::mem::take(&mut token));
                        quoted_tokens.push(false);
                    }
                } else {
                    token.push(character);
                }
            }
            if !token.is_empty() {
                tokens.push(token);
                quoted_tokens.push(false);
            }
            match tokens.first().map(String::as_str) {
                Some("ELEMENT") if tokens.len() >= 3 => {
                    declarations.push(DtdDeclaration::Element(
                        tokens[1].clone(),
                        tokens[2].clone(),
                    ));
                }
                Some("ATTLIST") if tokens.len() >= 5 => {
                    let element = tokens[1].clone();
                    let mut index = 2;
                    while index + 2 < tokens.len() {
                        let name = tokens[index].clone();
                        let mut kind = tokens[index + 1].clone();
                        let mut default_index = index + 2;
                        if kind.starts_with('(') && !kind.ends_with(')') {
                            while default_index < tokens.len() {
                                kind.push_str(&tokens[default_index]);
                                default_index += 1;
                                if kind.ends_with(')') {
                                    break;
                                }
                            }
                        } else if kind == "NOTATION"
                            && tokens
                                .get(default_index)
                                .is_some_and(|value| value.starts_with('('))
                        {
                            kind.push_str(&tokens[default_index]);
                            default_index += 1;
                            while default_index < tokens.len() && !kind.ends_with(')') {
                                kind.push_str(&tokens[default_index]);
                                default_index += 1;
                            }
                        }
                        let Some(default_kind) = tokens.get(default_index) else {
                            break;
                        };
                        let default_is_quoted = quoted_tokens.get(default_index) == Some(&true);
                        let (default, required, next) = match default_kind.as_str() {
                            "#REQUIRED" if !default_is_quoted => (None, true, default_index + 1),
                            "#IMPLIED" if !default_is_quoted => (None, false, default_index + 1),
                            "#FIXED" if !default_is_quoted && default_index + 1 < tokens.len() => (
                                Some(tokens[default_index + 1].clone()),
                                true,
                                default_index + 2,
                            ),
                            value => (Some(value.to_owned()), false, default_index + 1),
                        };
                        declarations.push(DtdDeclaration::Attlist(
                            element.clone(),
                            name,
                            kind,
                            default,
                            required,
                        ));
                        index = next;
                    }
                }
                Some("NOTATION") if tokens.len() >= 4 => {
                    let name = tokens[1].clone();
                    let (public_id, system_id) = match tokens[2].as_str() {
                        "SYSTEM" => (None, Some(tokens[3].clone())),
                        "PUBLIC" => (
                            Some(normalize_public_id(&tokens[3])),
                            tokens
                                .get(4)
                                .filter(|_| quoted_tokens.get(4) == Some(&true))
                                .cloned(),
                        ),
                        _ => (None, None),
                    };
                    declarations.push(DtdDeclaration::Notation(name, public_id, system_id));
                }
                Some("ENTITY") if tokens.len() >= 3 => {
                    let parameter = tokens.get(1).is_some_and(|value| value == "%");
                    let name_index = if parameter { 2 } else { 1 };
                    let Some(name) = tokens.get(name_index).cloned() else {
                        break;
                    };
                    let value_index = name_index + 1;
                    if let Some(value) = tokens.get(value_index)
                        && (quoted_tokens.get(value_index) == Some(&true)
                            || !matches!(value.as_str(), "SYSTEM" | "PUBLIC"))
                    {
                        declarations.push(DtdDeclaration::Entity {
                            name,
                            parameter,
                            value: Some(value.clone()),
                            system_id: None,
                            public_id: None,
                            notation: None,
                        });
                    } else {
                        let find_notation = |skip: usize| {
                            tokens
                                .iter()
                                .enumerate()
                                .skip(skip)
                                .find(|(position, token)| {
                                    token.as_str() == "NDATA"
                                        && quoted_tokens.get(*position) != Some(&true)
                                })
                                .and_then(|(position, _)| tokens.get(position + 1).cloned())
                        };
                        let (public_id, system_id, notation) =
                            match tokens.get(value_index).map(String::as_str) {
                                Some("SYSTEM") => (
                                    None,
                                    tokens.get(value_index + 1).cloned(),
                                    find_notation(value_index + 2),
                                ),
                                Some("PUBLIC") => (
                                    tokens
                                        .get(value_index + 1)
                                        .map(|value| normalize_public_id(value)),
                                    tokens.get(value_index + 2).cloned(),
                                    find_notation(value_index + 3),
                                ),
                                _ => (None, None, None),
                            };
                        declarations.push(DtdDeclaration::Entity {
                            name,
                            parameter,
                            value: None,
                            system_id,
                            public_id,
                            notation,
                        });
                    }
                }
                _ => {}
            }
            offset = start + 2 + end + 1;
        }
        declarations
    }

    /// Byte bounds of the internal subset `[...]` of a `<!DOCTYPE...>`
    /// string, skipping quoted strings, comments and processing
    /// instructions.
    fn internal_subset_bounds(syntax: &str) -> Option<(usize, usize)> {
        let bytes = syntax.as_bytes();
        let mut index = 0;
        let mut quote: Option<u8> = None;
        let mut start: Option<usize> = None;
        while index < bytes.len() {
            let byte = bytes[index];
            if let Some(delimiter) = quote {
                if byte == delimiter {
                    quote = None;
                }
                index += 1;
            } else if matches!(byte, b'\'' | b'"') {
                quote = Some(byte);
                index += 1;
            } else if syntax[index..].starts_with("<!--") {
                let end = syntax[index..].find("-->")? + 3;
                index += end;
            } else if syntax[index..].starts_with("<?") {
                let end = syntax[index..].find("?>")? + 2;
                index += end;
            } else {
                if byte == b'[' && start.is_none() {
                    start = Some(index);
                } else if byte == b']' && start.is_some() {
                    return Some((start.unwrap(), index));
                }
                index += 1;
            }
        }
        None
    }

    /// Whether the `<!DOCTYPE...>` header before any internal subset
    /// declares an external subset id (`SYSTEM`/`PUBLIC`). When it does,
    /// general entities may be declared there, so references to entities
    /// missing from the internal subset are *skipped*, not errors.
    fn external_subset_declared(header: &str) -> bool {
        let mut quote = None;
        let mut token = String::new();
        for character in header.chars() {
            if let Some(delimiter) = quote {
                if character == delimiter {
                    quote = None;
                }
            } else if matches!(character, '\'' | '"') {
                quote = Some(character);
            } else if character.is_whitespace() {
                if matches!(token.as_str(), "SYSTEM" | "PUBLIC") {
                    return true;
                }
                token.clear();
            } else {
                token.push(character);
            }
        }
        matches!(token.as_str(), "SYSTEM" | "PUBLIC")
    }

    /// Sentinel characters delimiting synthetic entity markers injected in
    /// place of entity references xml-rs cannot expand itself (external
    /// parsed entities and references that may be declared in an unparsed
    /// external subset). Both are valid XML characters but can never occur
    /// in an XML name, so `marker.kind` + `marker.name` round-trip through
    /// `Characters` events and attribute values unambiguously.
    mod marker {
        pub(super) const OPEN: char = '\u{E000}';
        pub(super) const CLOSE: char = '\u{E001}';
        /// External parsed entity: dispatch through `ExternalEntityRefHandler`.
        pub(super) const EXTERNAL: char = 'E';
        /// Entity possibly declared in the external subset: dispatch through
        /// `SkippedEntityHandler`.
        pub(super) const SKIPPED: char = 'S';
    }

    fn entity_marker(kind: char, name: &str) -> String {
        format!("{}{kind}{name}{}", marker::OPEN, marker::CLOSE)
    }

    /// Drop skipped-entity markers from a string, approximating libexpat's
    /// empty expansion of skipped entities (used for attribute values, where
    /// no callback is issued).
    fn remove_skipped_entity_markers(value: &str) -> String {
        let mut output = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(start) = rest.find(marker::OPEN) {
            output.push_str(&rest[..start]);
            let after = &rest[start + marker::OPEN.len_utf8()..];
            match after.find(marker::CLOSE) {
                Some(end) => rest = &after[end + marker::CLOSE.len_utf8()..],
                None => {
                    output.push_str(&rest[start..]);
                    return output;
                }
            }
        }
        output.push_str(rest);
        output
    }

    /// Collect `&name;` general entity references inside a declaration
    /// value or attribute default, so entities referenced *from*
    /// declarations are also covered by the marker registration.
    fn named_entity_references(value: &str) -> Vec<String> {
        let mut references = Vec::new();
        let mut rest = value;
        while let Some(start) = rest.find('&') {
            let after = &rest[start + 1..];
            let Some(end) = after.find(';') else {
                break;
            };
            let name = &after[..end];
            let is_name = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'));
            if is_name && !name.starts_with('#') {
                references.push(name.to_owned());
            }
            rest = &after[end + 1..];
        }
        references
    }

    /// Build the `extra_entities` registrations for xml-rs: external parsed
    /// general entities expand to an external-entity marker (their content
    /// is not available to xml-rs), and references to entities that may be
    /// declared in an unparsed external subset expand to a skipped-entity
    /// marker instead of raising `UnexpectedEntity`. xml-rs consults these
    /// replacements before its own DTD-declared entities and never
    /// revalidates replacement text, so the markers surface verbatim in
    /// `Characters` events and attribute values.
    fn dtd_entity_replacements(syntax: &str, references: &[String]) -> Vec<(String, String)> {
        let Some((subset_start, _)) = internal_subset_bounds(syntax) else {
            return Vec::new();
        };
        let mut replacements = Vec::new();
        let mut harvested: Vec<String> = references.to_vec();
        let mut declared_general: Vec<String> = Vec::new();
        for declaration in dtd_declarations(syntax) {
            match declaration {
                DtdDeclaration::Entity {
                    name,
                    parameter,
                    value,
                    system_id,
                    public_id: _,
                    notation,
                } => {
                    if !parameter {
                        declared_general.push(name.clone());
                        if is_external_parsed_entity(
                            parameter,
                            value.as_ref(),
                            notation.as_ref(),
                            system_id.as_ref(),
                        ) {
                            let replacement_marker = entity_marker(marker::EXTERNAL, &name);
                            replacements.push((name, replacement_marker));
                        }
                    }
                    if let Some(value) = value {
                        harvested.extend(named_entity_references(&value));
                    }
                }
                DtdDeclaration::Attlist(_, _, kind, default, _) => {
                    harvested.extend(named_entity_references(&kind));
                    if let Some(default) = default {
                        harvested.extend(named_entity_references(&default));
                    }
                }
                _ => {}
            }
        }
        let header = &syntax[..subset_start];
        let external_subset = external_subset_declared(header);
        if external_subset {
            let predefined = ["amp", "lt", "gt", "apos", "quot"];
            for name in harvested {
                if name.starts_with('#')
                    || predefined.contains(&name.as_str())
                    || declared_general.contains(&name)
                    || replacements
                        .iter()
                        .any(|(registered, _)| *registered == name)
                {
                    continue;
                }
                let replacement_marker = entity_marker(marker::SKIPPED, &name);
                replacements.push((name, replacement_marker));
            }
        }
        replacements
    }

    #[derive(Debug)]
    struct ContentModel {
        kind: i32,
        quantifier: i32,
        name: Option<String>,
        children: Vec<Self>,
    }

    /// Parse an `<!ELEMENT ...>` content model into libexpat's nested tuple
    /// representation (`(type, quantifier, name, children)`).
    fn element_content_model(source: &str) -> Option<ContentModel> {
        struct Parser<'a> {
            source: &'a [u8],
            index: usize,
        }
        impl Parser<'_> {
            fn whitespace(&mut self) {
                while self
                    .source
                    .get(self.index)
                    .is_some_and(u8::is_ascii_whitespace)
                {
                    self.index += 1;
                }
            }

            fn model(&mut self, depth: usize) -> Option<ContentModel> {
                if depth > 128 {
                    return None;
                }
                self.whitespace();
                if self.source.get(self.index) == Some(&b'(') {
                    self.index += 1;
                    self.whitespace();
                    let mixed =
                        self.source.get(self.index..self.index + 7) == Some(b"#PCDATA" as &[u8]);
                    let mut children = Vec::new();
                    let mut separator = None;
                    loop {
                        self.whitespace();
                        if self.source.get(self.index) == Some(&b')') {
                            self.index += 1;
                            break;
                        }
                        let is_pcdata = mixed
                            && self.source.get(self.index..self.index + 7)
                                == Some(b"#PCDATA" as &[u8]);
                        if is_pcdata {
                            self.index += 7;
                        } else {
                            children.push(self.model(depth + 1)?);
                        }
                        self.whitespace();
                        let delimiter = *self.source.get(self.index)?;
                        if delimiter == b')' {
                            self.index += 1;
                            break;
                        }
                        if !matches!(delimiter, b',' | b'|')
                            || separator.is_some_and(|old| old != delimiter)
                        {
                            return None;
                        }
                        separator = Some(delimiter);
                        self.index += 1;
                    }
                    let quantifier = self.quantifier();
                    Some(ContentModel {
                        kind: if mixed {
                            3
                        } else if separator == Some(b'|') {
                            5
                        } else {
                            6
                        },
                        quantifier,
                        name: None,
                        children,
                    })
                } else {
                    let start = self.index;
                    while self.source.get(self.index).is_some_and(|byte| {
                        !byte.is_ascii_whitespace()
                            && !matches!(byte, b',' | b'|' | b')' | b'?' | b'*' | b'+')
                    }) {
                        self.index += 1;
                    }
                    if start == self.index {
                        return None;
                    }
                    let name = core::str::from_utf8(&self.source[start..self.index])
                        .ok()?
                        .to_owned();
                    Some(ContentModel {
                        kind: 4,
                        quantifier: self.quantifier(),
                        name: Some(name),
                        children: Vec::new(),
                    })
                }
            }

            fn quantifier(&mut self) -> i32 {
                let quantifier = match self.source.get(self.index) {
                    Some(b'?') => 1,
                    Some(b'*') => 2,
                    Some(b'+') => 3,
                    _ => 0,
                };
                if quantifier != 0 {
                    self.index += 1;
                }
                quantifier
            }
        }
        let mut parser = Parser {
            source: source.as_bytes(),
            index: 0,
        };
        let model = parser.model(0)?;
        parser.whitespace();
        (parser.index == parser.source.len()).then_some(model)
    }

    fn content_model_exceeds_depth(source: &str) -> bool {
        let mut depth = 0usize;
        for byte in source.bytes() {
            match byte {
                b'(' => {
                    depth += 1;
                    if depth > 128 {
                        return true;
                    }
                }
                b')' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        false
    }

    fn content_model_object(model: ContentModel, vm: &VirtualMachine) -> PyObjectRef {
        let children = model
            .children
            .into_iter()
            .map(|child| content_model_object(child, vm))
            .collect();
        vm.ctx
            .new_tuple(vec![
                vm.ctx.new_int(model.kind).into(),
                vm.ctx.new_int(model.quantifier).into(),
                model
                    .name
                    .map_or_else(|| vm.ctx.none(), |name| vm.ctx.new_str(name).into()),
                vm.ctx.new_tuple(children).into(),
            ])
            .into()
    }

    fn is_incomplete(error: &xml::reader::Error) -> bool {
        match error.kind() {
            xml::reader::ErrorKind::UnexpectedEof => true,
            xml::reader::ErrorKind::Syntax(message) => {
                message.starts_with("Unexpected end of stream")
                    || message.starts_with("Unclosed <![CDATA[")
            }
            _ => false,
        }
    }

    /// Tracks byte offsets of line starts as bytes are handed to the parser
    /// thread, so that `TextPosition` (row/column, in characters) can be
    /// translated into an approximation of libexpat's `CurrentByteIndex`
    /// without retaining the whole document. Only the as-yet-unscanned tail
    /// of the line currently being read is kept (bounded by how far
    /// `BufReader` has read ahead of the last queried column, not by
    /// document or even line length: already-converted bytes are dropped
    /// from the front as soon as a query passes them, and `line_scanned_*`
    /// remembers how far conversion has gotten so each query only rescans
    /// new characters instead of the whole line from its start -- essential
    /// for documents with very long or even single-line content, otherwise
    /// converting column N would cost O(N) *every* time and the total cost
    /// across a whole line would be quadratic again). Older, already-passed
    /// lines are represented by their starting offset only, so a position
    /// that lags behind falls back to treating the column as a byte count.
    /// This is exact for ASCII documents where the queried position is on
    /// the line most recently read (which covers all callers that rely on
    /// it, e.g. genshi) and only approximate otherwise -- the same guarantee
    /// the previous whole-buffer implementation made.
    #[derive(Default)]
    struct LineTracker {
        single_byte: bool,
        previous_cr: bool,
        prefix_remaining: usize,
        prefix_positions: Vec<Vec<usize>>,
        bom_column: bool,
        total_read: usize,
        line_starts: Vec<usize>,
        /// Unscanned tail of the current line (bytes at or after
        /// `line_scanned_bytes`).
        current_line: VecDeque<u8>,
        /// How many bytes/chars of the current line have already been
        /// converted and dropped from the front of `current_line`.
        line_scanned_bytes: usize,
        line_scanned_chars: usize,
    }

    impl LineTracker {
        fn new() -> Self {
            Self {
                single_byte: false,
                previous_cr: false,
                prefix_remaining: 0,
                prefix_positions: Vec::new(),
                bom_column: false,
                total_read: 0,
                line_starts: vec![0],
                current_line: VecDeque::new(),
                line_scanned_bytes: 0,
                line_scanned_chars: 0,
            }
        }

        fn set_encoding(&mut self, mapping: Option<&SingleByteEncoding>) {
            if let Some(mapping) = mapping {
                self.single_byte = true;
                self.bom_column = mapping.bom_column;
                self.prefix_remaining = mapping.raw_preamble_len;
                self.prefix_positions.clone_from(&mapping.prefix_positions);
                if let Some(last) = self.prefix_positions.last() {
                    self.total_read = mapping.raw_preamble_len;
                    self.line_starts = self.prefix_positions.iter().map(|row| row[0]).collect();
                    // Beyond the header, every decoded character occupies one raw byte.
                    *self.line_starts.last_mut().unwrap() =
                        mapping.raw_preamble_len - (last.len() - 1);
                    self.line_scanned_bytes = last.len() - 1;
                    self.line_scanned_chars = last.len() - 1;
                }
            }
        }

        fn record(&mut self, bytes: &[u8]) {
            let skip = self.prefix_remaining.min(bytes.len());
            self.prefix_remaining -= skip;
            let bytes = &bytes[skip..];
            if self.single_byte {
                for &byte in bytes {
                    self.total_read += 1;
                    if byte == b'\r' || byte == b'\n' {
                        if byte == b'\n' && self.previous_cr {
                            *self.line_starts.last_mut().unwrap() = self.total_read;
                        } else {
                            self.line_starts.push(self.total_read);
                        }
                        self.current_line.clear();
                        self.line_scanned_bytes = 0;
                        self.line_scanned_chars = 0;
                    } else {
                        self.current_line.push_back(byte);
                    }
                    self.previous_cr = byte == b'\r';
                }
                return;
            }
            // Everything before the last newline in this chunk belongs to
            // lines that are already finished, so only their start offsets
            // are worth keeping; the tail after it is what a later position
            // query can still be asked about.
            let mut rest = bytes;
            while let Some(nl) = rest.iter().position(|&b| b == b'\n') {
                self.total_read += nl + 1;
                self.line_starts.push(self.total_read);
                self.current_line.clear();
                self.line_scanned_bytes = 0;
                self.line_scanned_chars = 0;
                rest = &rest[nl + 1..];
            }
            self.current_line.extend(rest.iter().copied());
            self.total_read += rest.len();
        }

        /// Walk at most `take` UTF-8 characters from the front of `slice`,
        /// returning how many bytes and characters that covered. Stops early
        /// on a byte that cannot start a character or on a character the
        /// slice does not hold in full.
        fn advance_chars(slice: &[u8], take: usize) -> (usize, usize) {
            let mut bytes = 0usize;
            let mut chars = 0usize;
            while chars < take && bytes < slice.len() {
                let lead = slice[bytes];
                let width = if lead < 0x80 {
                    1
                } else if lead >> 5 == 0b110 {
                    2
                } else if lead >> 4 == 0b1110 {
                    3
                } else if lead >> 3 == 0b11110 {
                    4
                } else {
                    break;
                };
                if bytes + width > slice.len() {
                    break;
                }
                bytes += width;
                chars += 1;
            }
            (bytes, chars)
        }

        fn column_for(&self, pos: xml::common::TextPosition) -> i64 {
            pos.column() as i64 + i64::from(self.bom_column && pos.row() == 0)
        }

        fn byte_index_for(&mut self, pos: xml::common::TextPosition) -> i64 {
            let row = pos.row() as usize;
            if let Some(offset) = self
                .prefix_positions
                .get(row)
                .and_then(|positions| positions.get(pos.column() as usize))
            {
                return *offset as i64;
            }
            let line_start = self
                .line_starts
                .get(row)
                .copied()
                .unwrap_or(self.total_read);
            if self.single_byte && row + 1 == self.line_starts.len() {
                let column = pos.column() as usize;
                let consumed = column
                    .saturating_sub(self.line_scanned_bytes)
                    .min(self.current_line.len());
                self.current_line.drain(..consumed);
                self.line_scanned_bytes += consumed;
                return (line_start + column) as i64;
            }
            if row + 1 != self.line_starts.len() {
                // The line's bytes have already been discarded; approximate
                // assuming one byte per character (see doc comment above).
                return (line_start + pos.column() as usize) as i64;
            }
            // The position is on the line currently being read: extend the
            // exact character-to-byte conversion only up to the new column,
            // reusing what a previous query on this line already converted.
            let target_chars = pos.column() as usize;
            if target_chars > self.line_scanned_chars {
                let take = target_chars - self.line_scanned_chars;
                // Walk only as far as the requested column, over the deque's
                // two halves in place. Decoding (or even merely validating)
                // the whole buffered tail here made every query cost the
                // length of the read-ahead, which on a document that is one
                // long line -- the shape `xml.etree` writes -- turned a
                // per-event position lookup into quadratic work.
                let (front, back) = self.current_line.as_slices();
                let (mut consumed_bytes, mut consumed_chars) = Self::advance_chars(front, take);
                if consumed_chars < take && consumed_bytes == front.len() {
                    let (b, c) = Self::advance_chars(back, take - consumed_chars);
                    consumed_bytes += b;
                    consumed_chars += c;
                }
                self.current_line.drain(..consumed_bytes);
                self.line_scanned_bytes += consumed_bytes;
                self.line_scanned_chars += consumed_chars;
            }
            (line_start + self.line_scanned_bytes) as i64
        }
    }

    /// Shared feed buffer between the calling (Python) thread and the parser
    /// thread. See the module-level doc comment for the full protocol.
    #[cfg(not(target_arch = "wasm32"))]
    struct FeedInner {
        data: VecDeque<u8>,
        /// Set once `Parse(..., isfinal=True)` has been fed: no more bytes
        /// will ever be pushed, so `read()` should report EOF once drained.
        closed: bool,
        /// Set by the calling thread to force the parser thread to stop
        /// (used when the parser object is dropped, or after a handler
        /// raised, so the background thread doesn't linger uselessly -- it
        /// remains parked otherwise, since `stopped` is only ever cleared by
        /// constructing a brand new `FeedBuffer`).
        stopped: bool,
        /// Number of `push` calls so far. Stamped onto every `NeedMore` so
        /// the calling thread can tell a "waiting for the chunk you just
        /// gave me" report from one the parser thread produced *before*
        /// that chunk landed. See `pump`.
        pushes: u64,
    }

    #[cfg(not(target_arch = "wasm32"))]
    struct FeedBuffer {
        inner: std::sync::Mutex<FeedInner>,
        cv: std::sync::Condvar,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl FeedBuffer {
        fn new() -> Self {
            Self {
                inner: std::sync::Mutex::new(FeedInner {
                    data: VecDeque::new(),
                    closed: false,
                    stopped: false,
                    pushes: 0,
                }),
                cv: std::sync::Condvar::new(),
            }
        }

        /// Hand `chunk` to the parser thread, returning the push count this
        /// chunk was given so `pump` can recognise reports about it.
        fn push(&self, chunk: &[u8], isfinal: bool) -> u64 {
            let mut inner = self.inner.lock().unwrap();
            inner.data.extend(chunk.iter().copied());
            if isfinal {
                inner.closed = true;
            }
            inner.pushes += 1;
            let pushes = inner.pushes;
            self.cv.notify_all();
            pushes
        }

        fn stop(&self) {
            let mut inner = self.inner.lock().unwrap();
            inner.stopped = true;
            self.cv.notify_all();
        }
    }

    /// `std::io::Read` implementation that pulls bytes fed via `FeedBuffer`,
    /// blocking (via condvar) when the buffer is drained and neither closed
    /// nor stopped. Runs entirely on the parser thread.
    #[cfg(not(target_arch = "wasm32"))]
    struct FeedReader {
        buf: alloc::sync::Arc<FeedBuffer>,
        tracker: Rc<RefCell<LineTracker>>,
        events_tx: std::sync::mpsc::Sender<ParserMsg>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl Read for FeedReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let mut inner = self.buf.inner.lock().unwrap();
            loop {
                if inner.stopped {
                    return Ok(0);
                }
                if !inner.data.is_empty() {
                    let n = out.len().min(inner.data.len());
                    for slot in &mut out[..n] {
                        *slot = inner.data.pop_front().unwrap();
                    }
                    self.tracker.borrow_mut().record(&out[..n]);
                    return Ok(n);
                }
                if inner.closed {
                    return Ok(0);
                }
                // The buffer is drained but more data may still arrive:
                // tell the calling thread we're about to block, so it
                // regains control instead of waiting on us indefinitely.
                let _ = self.events_tx.send(ParserMsg::NeedMore(inner.pushes));
                inner = self.buf.cv.wait(inner).unwrap();
            }
        }
    }

    /// One parser event, prepared on the parser thread (position captured
    /// there, since only that thread drives the `EventReader`) and handed to
    /// the calling thread for dispatch.
    #[cfg(not(target_arch = "wasm32"))]
    struct PreparedEvent {
        event: XmlEvent,
        doctype: Option<Doctype>,
        line: i64,
        column: i64,
        byte_index: i64,
    }

    /// Byte-level pre-processor in the xml-rs reader chain. xml-rs consumes
    /// the internal DTD subset without exposing it and raises
    /// `UnexpectedEntity` on parameter-entity references it cannot expand,
    /// so the whole `<!DOCTYPE...>` region is held back until it is
    /// complete; at that point undeclared (or, with parameter-entity parsing
    /// disabled, all) `%name;` references inside the subset are blanked out
    /// -- replaced with spaces, preserving `\n`/`\r` so line positions
    /// survive -- and the bytes read past the DOCTYPE are recorded for the
    /// body-reference scan that arms skipped-entity markers. Never touches
    /// the VM; runs on the parser thread (or the sync backend's calling
    /// thread). UTF-16 input cannot be filtered at the byte level and is
    /// passed through untouched.
    struct DoctypeFilterState {
        /// `XML_PARAM_ENTITY_PARSING_*` mode, frozen at backend creation
        /// (`XML_SetParamEntityParsing` refuses mid-parse).
        parameter_entity_parsing: i32,
        phase: FilterPhase,
        /// Bytes held back: a potential partial `<!DOCTYPE` prefix in the
        /// preamble phase, then the whole accumulating DOCTYPE region.
        hold: Vec<u8>,
        /// Match position within `<!DOCTYPE` while in the preamble phase.
        match_index: usize,
        /// DOCTYPE-close scan progress: byte index into `hold` of the next
        /// byte to inspect, plus the quote/subset scanner state at that
        /// point, so each incoming chunk is only scanned once.
        scan_cursor: usize,
        scan_quote: Option<u8>,
        scan_in_subset: bool,
        external_subset: bool,
        has_parameter_entity_reference: bool,
        /// Bytes read past the DOCTYPE, for the skipped-entity reference
        /// scan. Capped: the scan only arms markers for references xml-rs
        /// has not reached yet, so unbounded growth is pointless.
        reference_content: Vec<u8>,
        /// First bytes, kept until UTF-16 can be ruled out.
        first: Vec<u8>,
        /// Whether the UTF-16 sniffing window has closed; `first` is only
        /// filled for the first four bytes of the stream, never again.
        sniffed: bool,
        /// Where the DOCTYPE declaration ended, needed to report the
        /// `EndDoctypeDeclHandler` position like libexpat (at the closing
        /// `>`): length of the `<!DOCTYPE...>` region, number of newlines
        /// inside it, and the closing `>`'s offset from its line start.
        doctype_end: Option<(usize, usize, usize)>,
        overflow: alloc::collections::VecDeque<u8>,
    }

    #[derive(Debug)]
    enum FilterPhase {
        /// Scanning for `<!DOCTYPE`.
        Preamble,
        /// Accumulating the DOCTYPE region.
        Doctype,
        /// Past the DOCTYPE: pass bytes through and record them.
        Body,
        /// UTF-16 input: pass everything through untouched.
        Passthrough,
    }

    const FILTER_REFERENCE_CAP: usize = 1024 * 1024;

    impl DoctypeFilterState {
        fn new(parameter_entity_parsing: i32) -> Self {
            Self {
                parameter_entity_parsing,
                phase: FilterPhase::Preamble,
                hold: Vec::new(),
                match_index: 0,
                scan_cursor: 0,
                scan_quote: None,
                scan_in_subset: false,
                external_subset: false,
                has_parameter_entity_reference: false,
                reference_content: Vec::new(),
                first: Vec::new(),
                sniffed: false,
                doctype_end: None,
                overflow: alloc::collections::VecDeque::new(),
            }
        }

        /// Names of general entity references (`&name;`) in the bytes read
        /// past the DOCTYPE, in both content and attribute values.
        /// Comments, processing instructions and CDATA sections are skipped,
        /// since references there are plain text.
        fn reference_scan(&self) -> Vec<String> {
            const PREDEFINED: [&str; 5] = ["amp", "lt", "gt", "apos", "quot"];
            enum Scan {
                Text,
                Tag,
                Comment,
                Pi,
                Cdata,
            }
            let bytes = &self.reference_content;
            let mut references = Vec::new();
            let mut index = 0;
            let mut tag_quote: Option<u8> = None;
            let mut state = Scan::Text;
            while index < bytes.len() {
                match state {
                    Scan::Text => {
                        if bytes[index..].starts_with(b"<!--") {
                            state = Scan::Comment;
                            index += 4;
                        } else if bytes[index..].starts_with(b"<?") {
                            state = Scan::Pi;
                            index += 2;
                        } else if bytes[index..].starts_with(b"<![CDATA[") {
                            state = Scan::Cdata;
                            index += 9;
                        } else if bytes[index] == b'<' {
                            state = Scan::Tag;
                            tag_quote = None;
                            index += 1;
                        } else if bytes[index] == b'&' {
                            let rest = &bytes[index + 1..];
                            let Some(end) = rest.iter().position(|byte| {
                                !byte.is_ascii_alphanumeric()
                                    && !matches!(byte, b'_' | b'-' | b'.' | b':' | b'#')
                            }) else {
                                break;
                            };
                            if rest[end] == b';'
                                && end > 0
                                && let Ok(name) = core::str::from_utf8(&rest[..end])
                                && !name.starts_with('#')
                                && !PREDEFINED.contains(&name)
                            {
                                references.push(name.to_owned());
                            }
                            index += end + 2;
                        } else {
                            index += 1;
                        }
                    }
                    Scan::Tag => {
                        if let Some(delimiter) = tag_quote {
                            if bytes[index] == delimiter {
                                tag_quote = None;
                            }
                        } else if matches!(bytes[index], b'\'' | b'"') {
                            tag_quote = Some(bytes[index]);
                        } else if bytes[index] == b'>' {
                            state = Scan::Text;
                        }
                        index += 1;
                    }
                    Scan::Comment => {
                        match bytes[index..]
                            .windows(3)
                            .position(|window| window == b"-->")
                        {
                            Some(end) => {
                                index += end + 3;
                                state = Scan::Text;
                            }
                            None => break,
                        }
                    }
                    Scan::Pi => {
                        match bytes[index..].windows(2).position(|window| window == b"?>") {
                            Some(end) => {
                                index += end + 2;
                                state = Scan::Text;
                            }
                            None => break,
                        }
                    }
                    Scan::Cdata => {
                        match bytes[index..]
                            .windows(3)
                            .position(|window| window == b"]]>")
                        {
                            Some(end) => {
                                index += end + 3;
                                state = Scan::Text;
                            }
                            None => break,
                        }
                    }
                }
            }
            references
        }

        /// Blank `%name;` references at the top level of the internal
        /// subset -- every reference when parameter-entity parsing is
        /// disabled (xml-rs cannot expand any of them), otherwise only the
        /// ones not declared as parameter entities. Operates on bytes,
        /// replacing each reference byte with a space (newlines preserved),
        /// so the subset structure and line layout survive for xml-rs.
        /// Returns whether any top-level reference was seen.
        fn blank_parameter_references(
            bytes: &mut [u8],
            blank_all: bool,
            declared_params: &[String],
        ) -> bool {
            let bounds = core::str::from_utf8(bytes)
                .ok()
                .and_then(internal_subset_bounds);
            let Some((subset_start, subset_end)) = bounds else {
                return false;
            };
            let mut index = subset_start + 1;
            let mut quote: Option<u8> = None;
            let mut seen_reference = false;
            while index < subset_end {
                let byte = bytes[index];
                if let Some(delimiter) = quote {
                    if byte == delimiter {
                        quote = None;
                    }
                    index += 1;
                    continue;
                }
                if matches!(byte, b'\'' | b'"') {
                    quote = Some(byte);
                    index += 1;
                    continue;
                }
                if bytes[index..].starts_with(b"<!--") {
                    index += bytes[index..subset_end]
                        .windows(3)
                        .position(|window| window == b"-->")
                        .map_or(subset_end - index, |position| position + 3);
                    continue;
                }
                if bytes[index..].starts_with(b"<?") {
                    index += bytes[index..subset_end]
                        .windows(2)
                        .position(|window| window == b"?>")
                        .map_or(subset_end - index, |position| position + 2);
                    continue;
                }
                if byte == b'<' {
                    // Skip the whole declaration region: a `%name;` inside a
                    // declaration (e.g. an entity value) is not a top-level
                    // reference.
                    let mut decl_quote: Option<u8> = None;
                    let decl_end = loop {
                        if index >= subset_end {
                            break subset_end - 1;
                        }
                        let current = bytes[index];
                        if let Some(delimiter) = decl_quote {
                            if current == delimiter {
                                decl_quote = None;
                            }
                        } else if matches!(current, b'\'' | b'"') {
                            decl_quote = Some(current);
                        } else if current == b'>' {
                            break index;
                        }
                        index += 1;
                    };
                    index = decl_end + 1;
                    continue;
                }
                if byte == b'%' {
                    let rest = &bytes[index + 1..subset_end];
                    let name_len = rest
                        .iter()
                        .position(|current| {
                            !current.is_ascii_alphanumeric()
                                && !matches!(current, b'_' | b'-' | b'.' | b':')
                        })
                        .unwrap_or(rest.len());
                    if name_len > 0 && rest.get(name_len) == Some(&b';') {
                        seen_reference = true;
                        let declared = core::str::from_utf8(&rest[..name_len])
                            .is_ok_and(|name| declared_params.iter().any(|item| item == name));
                        if blank_all || !declared {
                            for slot in &mut bytes[index..=index + name_len + 1] {
                                if !matches!(slot, b'\n' | b'\r') {
                                    *slot = b' ';
                                }
                            }
                        }
                        index += name_len + 2;
                        continue;
                    }
                }
                index += 1;
            }
            seen_reference
        }

        /// Consume one incoming chunk, appending output bytes to `overflow`.
        fn process(&mut self, mut input: &[u8]) {
            // Until UTF-16 can be ruled out (needs the first bytes of the
            // stream), buffer the preamble without emitting.
            if !self.sniffed {
                let take = (4 - self.first.len()).min(input.len());
                self.first.extend_from_slice(&input[..take]);
                input = &input[take..];
                if self.first.len() >= 4 {
                    self.sniffed = true;
                    if PreambleLayout::detect(&self.first).utf16.is_some() {
                        self.phase = FilterPhase::Passthrough;
                    }
                    self.overflow.extend(core::mem::take(&mut self.first));
                }
                if input.is_empty() {
                    return;
                }
            }
            let mut rest = input;
            loop {
                match self.phase {
                    FilterPhase::Preamble => {
                        let Some(position) = rest.iter().position(|_| true) else {
                            return;
                        };
                        // Process one byte at a time while matching the
                        // `<!DOCTYPE` literal.
                        let byte = rest[position];
                        rest = &rest[position + 1..];
                        const TARGET: &[u8] = b"<!DOCTYPE";
                        if byte == TARGET[self.match_index] {
                            self.hold.push(byte);
                            self.match_index += 1;
                            if self.match_index == TARGET.len() {
                                self.phase = FilterPhase::Doctype;
                            }
                        } else {
                            // The held prefix is ordinary text (a proper
                            // prefix of `<!DOCTYPE` contains no other `<`).
                            let held = core::mem::take(&mut self.hold);
                            self.overflow.extend(held);
                            self.match_index = 0;
                            if byte == b'<' {
                                self.hold.push(byte);
                                self.match_index = 1;
                            } else {
                                self.overflow.push_back(byte);
                            }
                        }
                    }
                    FilterPhase::Doctype => {
                        self.hold.extend_from_slice(rest);
                        self.doctype_scan();
                        return;
                    }
                    FilterPhase::Body | FilterPhase::Passthrough => {
                        if self.phase_is_body()
                            && self.reference_content.len() < FILTER_REFERENCE_CAP
                        {
                            self.reference_content.extend_from_slice(rest);
                        }
                        self.overflow.extend(rest.iter().copied());
                        return;
                    }
                }
            }
        }

        fn phase_is_body(&self) -> bool {
            matches!(self.phase, FilterPhase::Body)
        }

        /// Scan the accumulating DOCTYPE region (from `scan_cursor`, keeping
        /// quote/subset scanner state across chunks) for the closing `>`
        /// outside quotes, comments, processing instructions and the
        /// internal subset. On completion: blank parameter references,
        /// release the region, and route any bytes already read past the
        /// closing `>` to the body phase.
        fn doctype_scan(&mut self) {
            let mut close_index = None;
            let mut index = self.scan_cursor;
            let mut quote = self.scan_quote;
            let mut in_subset = self.scan_in_subset;
            {
                let bytes = self.hold.as_slice();
                while index < bytes.len() {
                    let byte = bytes[index];
                    if let Some(delimiter) = quote {
                        if byte == delimiter {
                            quote = None;
                        }
                    } else if matches!(byte, b'\'' | b'"') {
                        quote = Some(byte);
                    } else if bytes[index..].starts_with(b"<!--") {
                        match bytes[index..]
                            .windows(3)
                            .position(|window| window == b"-->")
                        {
                            Some(end) => index += end + 2,
                            None => break,
                        }
                    } else if bytes[index..].starts_with(b"<?") {
                        match bytes[index..].windows(2).position(|window| window == b"?>") {
                            Some(end) => index += end + 1,
                            None => break,
                        }
                    } else if byte == b'[' && !in_subset {
                        in_subset = true;
                    } else if byte == b']' && in_subset {
                        in_subset = false;
                    } else if byte == b'>' && !in_subset {
                        close_index = Some(index);
                        break;
                    }
                    index += 1;
                }
            }
            let Some(close_index) = close_index else {
                self.scan_cursor = index.min(self.hold.len());
                self.scan_quote = quote;
                self.scan_in_subset = in_subset;
                return;
            };
            let newlines = self.hold[..=close_index]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count();
            let column_offset = match self.hold[..close_index]
                .iter()
                .rposition(|byte| *byte == b'\n')
            {
                Some(last_newline) => close_index - last_newline - 1,
                None => close_index,
            };
            self.doctype_end = Some((close_index + 1, newlines, column_offset));
            let mut region = self.hold.split_off(close_index + 1);
            self.scan_cursor = 0;
            let syntax = match core::str::from_utf8(&self.hold) {
                Ok(syntax) => syntax.to_owned(),
                Err(_) => {
                    // Not decodable (unexpected: the filter runs on
                    // UTF-8-mapped input); release as-is.
                    self.overflow.extend(core::mem::take(&mut self.hold));
                    self.overflow.extend(core::mem::take(&mut region));
                    self.phase = FilterPhase::Body;
                    return;
                }
            };
            let (subset_start, _) =
                internal_subset_bounds(&syntax).unwrap_or((syntax.len(), syntax.len()));
            self.external_subset = external_subset_declared(&syntax[..subset_start]);
            let blank_all = self.parameter_entity_parsing == XML_PARAM_ENTITY_PARSING_NEVER;
            let declared_params = if blank_all {
                Vec::new()
            } else {
                dtd_declarations(&syntax)
                    .into_iter()
                    .filter_map(|declaration| match declaration {
                        DtdDeclaration::Entity {
                            name, parameter, ..
                        } if parameter => Some(name),
                        _ => None,
                    })
                    .collect()
            };
            let mut bytes = syntax.into_bytes();
            if Self::blank_parameter_references(&mut bytes, blank_all, &declared_params) {
                self.has_parameter_entity_reference = true;
            }
            self.overflow.extend(bytes);
            self.phase = FilterPhase::Body;
            if !region.is_empty() {
                if self.reference_content.len() < FILTER_REFERENCE_CAP {
                    self.reference_content.extend_from_slice(&region);
                }
                self.overflow.extend(region);
            }
        }

        /// Release held bytes at end of input. An unterminated DOCTYPE is
        /// released as-is so xml-rs reports the syntax error, matching
        /// libexpat's unclosed-token behaviour.
        fn flush(&mut self) {
            self.sniffed = true;
            self.overflow.extend(core::mem::take(&mut self.first));
            self.overflow.extend(core::mem::take(&mut self.hold));
        }
    }

    /// `std::io::Read` wrapper driving `DoctypeFilterState` over any inner
    /// reader.
    struct DoctypeFilterReader<R> {
        inner: R,
        state: Rc<RefCell<DoctypeFilterState>>,
        eof_flushed: bool,
    }

    impl<R: Read> DoctypeFilterReader<R> {
        fn new(inner: R, state: Rc<RefCell<DoctypeFilterState>>) -> Self {
            Self {
                inner,
                state,
                eof_flushed: false,
            }
        }
    }

    impl<R: Read> Read for DoctypeFilterReader<R> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if out.is_empty() {
                return Ok(0);
            }
            let mut state = self.state.borrow_mut();
            if !state.overflow.is_empty() {
                let n = out.len().min(state.overflow.len());
                for slot in &mut out[..n] {
                    *slot = state.overflow.pop_front().unwrap();
                }
                return Ok(n);
            }
            loop {
                match state.phase {
                    FilterPhase::Passthrough | FilterPhase::Body => {
                        return self.inner.read(out);
                    }
                    FilterPhase::Preamble | FilterPhase::Doctype => {}
                }
                let mut chunk = [0u8; 4096];
                let n = self.inner.read(&mut chunk)?;
                if n == 0 {
                    if !self.eof_flushed {
                        self.eof_flushed = true;
                        state.flush();
                        if !state.overflow.is_empty() {
                            let n = out.len().min(state.overflow.len());
                            for slot in &mut out[..n] {
                                *slot = state.overflow.pop_front().unwrap();
                            }
                            return Ok(n);
                        }
                    }
                    return Ok(0);
                }
                state.process(&chunk[..n]);
                if !state.overflow.is_empty() {
                    let n = out.len().min(state.overflow.len());
                    for slot in &mut out[..n] {
                        *slot = state.overflow.pop_front().unwrap();
                    }
                    return Ok(n);
                }
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    enum ParserMsg {
        /// The parser thread's `Read` call is blocked waiting for more
        /// input: everything fed so far has been turned into events (or
        /// `NeedMore`/`Event` messages already sent), so the calling thread
        /// can safely return control to Python. Carries the `FeedBuffer`
        /// push count observed when the buffer was found empty.
        NeedMore(u64),
        Event(Box<PreparedEvent>),
        /// `EndDocument` was reached; the parser thread has exited.
        Finished,
        /// xml-rs reported a parse error, to be raised on the calling thread.
        Error(xml::reader::Error),
    }

    /// Set, once and permanently, by a `pthread_atfork` child hook the
    /// instant this process is ever the child of a `fork()`. See the "Fork
    /// safety" section of the module doc comment for why both a fresh
    /// thread spawn and touching an inherited `ParserStream` are unsafe
    /// once this is set, and why the fix is the same for both: never
    /// spawn/touch a `Backend::Threaded` thread again for the rest of the
    /// process.
    #[cfg(not(target_arch = "wasm32"))]
    static POST_FORK_CHILD: AtomicBool = AtomicBool::new(false);

    /// libc child-side `pthread_atfork` callback. Must be async-fork-safe:
    /// a single relaxed-ish store is as simple as it gets.
    #[cfg(all(not(target_arch = "wasm32"), unix))]
    extern "C" fn mark_post_fork_child() {
        POST_FORK_CHILD.store(true, Ordering::SeqCst);
    }

    /// Register `mark_post_fork_child` exactly once. Called from
    /// `ParserStream::try_spawn`, i.e. lazily, the first time this process
    /// spawns a parser thread -- so a process that never uses the threaded
    /// backend never touches `pthread_atfork` either.
    #[cfg(all(not(target_arch = "wasm32"), unix))]
    fn ensure_atfork_hook_registered() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| unsafe {
            libc::pthread_atfork(None, None, Some(mark_post_fork_child));
        });
    }

    #[cfg(all(not(target_arch = "wasm32"), not(unix)))]
    fn ensure_atfork_hook_registered() {
        // No `fork()` (hence no `pthread_atfork`) on non-unix targets that
        // still support threads (e.g. Windows); `POST_FORK_CHILD` simply
        // never gets set there, which is correct.
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn post_fork_child() -> bool {
        POST_FORK_CHILD.load(Ordering::SeqCst)
    }

    /// A live parser thread plus the channel it reports through. Dropping
    /// this stops the thread (via `FeedBuffer::stop`, which makes its
    /// blocked or future `read()` calls return EOF) and joins it, so a
    /// parser can never leak a thread, whether or not it was ever fully fed
    /// -- *unless* `post_fork_child()`, in which case see `Drop`.
    #[cfg(not(target_arch = "wasm32"))]
    struct ParserStream {
        // `ManuallyDrop` so `Drop` can leak these (instead of destroying a
        // mutex/condvar/channel that may look held by a thread that no
        // longer exists) when this stream predates a fork. See the module
        // doc comment.
        buf: core::mem::ManuallyDrop<alloc::sync::Arc<FeedBuffer>>,
        rx: core::mem::ManuallyDrop<std::sync::Mutex<std::sync::mpsc::Receiver<ParserMsg>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl core::fmt::Debug for ParserStream {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("ParserStream").finish_non_exhaustive()
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl ParserStream {
        /// Try to spawn the background parser thread. Returns `None` (rather
        /// than panicking) if the platform claims thread support but
        /// spawning fails at runtime, so the caller can fall back to
        /// `Backend::Sync` for that parser instead of crashing -- and also
        /// returns `None`, unconditionally, once this process is known to be
        /// the child of a `fork()` (see the module doc comment): spawning a
        /// brand new parser thread there has been observed to reliably
        /// crash the process, so `Backend::new` falls back to `Backend::Sync`
        /// in that case too, exactly as if threads were unavailable.
        fn try_spawn(
            config: xml::ParserConfig,
            mapping: Option<alloc::sync::Arc<SingleByteEncoding>>,
            parameter_entity_parsing: i32,
        ) -> Option<Self> {
            ensure_atfork_hook_registered();
            if post_fork_child() {
                return None;
            }
            let buf = alloc::sync::Arc::new(FeedBuffer::new());
            let (tx, rx) = std::sync::mpsc::channel();
            let thread_buf = alloc::sync::Arc::clone(&buf);
            let thread = std::thread::Builder::new()
                .name("pyexpat-parser".into())
                .spawn(move || {
                    run_parser_thread(config, mapping, parameter_entity_parsing, thread_buf, tx)
                })
                .ok()?;
            Some(Self {
                buf: core::mem::ManuallyDrop::new(buf),
                rx: core::mem::ManuallyDrop::new(std::sync::Mutex::new(rx)),
                thread: Some(thread),
            })
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl Drop for ParserStream {
        fn drop(&mut self) {
            if post_fork_child() {
                // This stream (and the parser thread it names) predates a
                // fork this process has since undergone. `fork()` only ever
                // keeps the calling thread, so `self.thread` no longer
                // refers to a live thread, and `self.buf`/`self.rx`'s
                // internal mutex/condvar may have been held (or, for the
                // condvar, be mid-`wait`, which reacquires the mutex
                // internally) by that vanished thread at the instant of
                // `fork()`. Locking, notifying, joining, or even just
                // *destroying* a POSIX mutex/condvar that looks held is
                // undefined behavior, so touch none of it: forget the
                // thread handle (skips the implicit detach a `JoinHandle`
                // would otherwise perform) and leak the buffer/channel
                // instead of running their destructors. One abandoned
                // parser thread/buffer per fork-with-a-parser-mid-flight is
                // a bounded, one-time leak, not a live hazard.
                if let Some(handle) = self.thread.take() {
                    core::mem::forget(handle);
                }
                return;
            }
            self.buf.stop();
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            // Safety: not reached on the post-fork leak path above, and
            // `drop` runs at most once, so these are never touched again.
            unsafe {
                core::mem::ManuallyDrop::drop(&mut self.rx);
                core::mem::ManuallyDrop::drop(&mut self.buf);
            }
        }
    }

    /// Body of the parser thread: drives a single long-lived `EventReader`
    /// over the `FeedBuffer`-backed `Read`, sending every event (and
    /// position/EOF/error notifications) back over `tx`. Never touches the
    /// VM or calls into Python -- handlers are dispatched by the calling
    /// thread from the messages sent here, exactly as the module doc
    /// comment requires.
    #[cfg(not(target_arch = "wasm32"))]
    fn run_parser_thread(
        config: xml::ParserConfig,
        mapping: Option<alloc::sync::Arc<SingleByteEncoding>>,
        parameter_entity_parsing: i32,
        buf: alloc::sync::Arc<FeedBuffer>,
        tx: std::sync::mpsc::Sender<ParserMsg>,
    ) {
        let mut positions = LineTracker::new();
        positions.set_encoding(mapping.as_deref());
        let tracker = Rc::new(RefCell::new(positions));
        let filter = Rc::new(RefCell::new(DoctypeFilterState::new(
            parameter_entity_parsing,
        )));
        let reader = FeedReader {
            buf,
            tracker: Rc::clone(&tracker),
            events_tx: tx.clone(),
        };
        let mut parser = config.create_reader(std::io::BufReader::new(DoctypeFilterReader::new(
            MappedReader::new(reader, mapping),
            Rc::clone(&filter),
        )));
        loop {
            match parser.next() {
                Ok(XmlEvent::EndDocument) => {
                    let _ = tx.send(ParserMsg::Finished);
                    break;
                }
                Ok(event) => {
                    // Arm the marker replacements as soon as the DOCTYPE is
                    // consumed: later references to external parsed entities
                    // and to entities that may live in the unparsed external
                    // subset must expand to markers instead of raising
                    // `UnexpectedEntity` (or silently expanding to nothing).
                    if let XmlEvent::Doctype { syntax } = &event {
                        let (has_parameter_entity_reference, references) = {
                            let state = filter.borrow();
                            (state.has_parameter_entity_reference, state.reference_scan())
                        };
                        let replacements = dtd_entity_replacements(syntax, &references);
                        let _ = parser.add_entities(replacements);
                        let pos = parser.position();
                        let byte_index = tracker.borrow_mut().byte_index_for(pos);
                        let line = pos.row() as i64 + 1;
                        let column = tracker.borrow().column_for(pos);
                        let doctype = Doctype::from_reader(&parser, &event).map(|mut doctype| {
                            doctype.has_parameter_entity_reference = has_parameter_entity_reference;
                            if let Some((region_len, newlines, column_offset)) =
                                filter.borrow().doctype_end
                            {
                                doctype.end_line = line + newlines as i64;
                                doctype.end_column = if newlines > 0 {
                                    column_offset as i64
                                } else {
                                    column + column_offset as i64
                                };
                                doctype.end_byte_index = byte_index + region_len as i64 - 1;
                            } else {
                                doctype.end_line = line;
                                doctype.end_column = column;
                                doctype.end_byte_index = byte_index;
                            }
                            doctype
                        });
                        let msg = ParserMsg::Event(Box::new(PreparedEvent {
                            event,
                            doctype,
                            line,
                            column,
                            byte_index,
                        }));
                        if tx.send(msg).is_err() {
                            break;
                        }
                        continue;
                    }
                    let pos = parser.position();
                    let byte_index = tracker.borrow_mut().byte_index_for(pos);
                    let doctype = Doctype::from_reader(&parser, &event);
                    let msg = ParserMsg::Event(Box::new(PreparedEvent {
                        event,
                        doctype,
                        line: pos.row() as i64 + 1,
                        column: tracker.borrow().column_for(pos),
                        byte_index,
                    }));
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = tx.send(ParserMsg::Error(error));
                    break;
                }
            }
        }
    }

    /// `std::io::Read` wrapper that records every byte pulled through it
    /// into a `LineTracker`, so `Backend::Sync` can compute
    /// `CurrentLineNumber`/`CurrentColumnNumber`/`CurrentByteIndex` the same
    /// way `FeedReader` does for `Backend::Threaded` (see that struct and
    /// the module doc comment). Used single-threaded, so a plain
    /// `Rc<RefCell<_>>` (rather than `FeedReader`'s thread-safe handle) is
    /// enough to let the tracker be read back after the reader has been
    /// moved into the `EventReader`.
    struct TrackingReader<R> {
        inner: R,
        tracker: Rc<RefCell<LineTracker>>,
    }

    impl<R: Read> Read for TrackingReader<R> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(out)?;
            self.tracker.borrow_mut().record(&out[..n]);
            Ok(n)
        }
    }

    #[derive(Clone, Copy)]
    enum Utf16Order {
        Little,
        Big,
    }

    #[derive(Clone, Copy)]
    struct PreambleLayout {
        bom_len: usize,
        utf16: Option<Utf16Order>,
    }

    impl PreambleLayout {
        const UTF8_BOM: [u8; 3] = [0xef, 0xbb, 0xbf];

        fn detect(raw: &[u8]) -> Self {
            let (bom_len, utf16) = match raw {
                [0xff, 0xfe, ..] => (2, Some(Utf16Order::Little)),
                [0xfe, 0xff, ..] => (2, Some(Utf16Order::Big)),
                [b'<', 0, ..] => (0, Some(Utf16Order::Little)),
                [0, b'<', ..] => (0, Some(Utf16Order::Big)),
                _ if raw.starts_with(&Self::UTF8_BOM) => (Self::UTF8_BOM.len(), None),
                _ => (0, None),
            };
            Self { bom_len, utf16 }
        }

        fn decode(self, bytes: &[u8]) -> String {
            let bytes = &bytes[self.bom_len..];
            let Some(order) = self.utf16 else {
                return String::from_utf8_lossy(bytes).into_owned();
            };
            let units = bytes.as_chunks::<2>().0.iter().map(|&pair| match order {
                Utf16Order::Little => u16::from_le_bytes(pair),
                Utf16Order::Big => u16::from_be_bytes(pair),
            });
            char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        }

        fn byte_index(self, text: &str) -> usize {
            self.bom_len
                + if self.utf16.is_some() {
                    text.encode_utf16().count() * 2
                } else {
                    text.len()
                }
        }
    }

    #[derive(Debug)]
    struct SingleByteEncoding {
        map: [u32; 256],
        preamble: Vec<u8>,
        raw_preamble_len: usize,
        prefix_positions: Vec<Vec<usize>>,
        bom_column: bool,
    }

    impl SingleByteEncoding {
        fn set_preamble(&mut self, raw_len: usize, text: &str, layout: PreambleLayout) {
            self.raw_preamble_len = raw_len;
            self.bom_column = layout.bom_len > 0;
            self.preamble = text.as_bytes().to_vec();
            let mut offset = layout.bom_len;
            self.prefix_positions.push(vec![offset]);
            let mut previous_cr = false;
            for ch in text.chars() {
                offset += if layout.utf16.is_some() {
                    ch.len_utf16() * 2
                } else {
                    ch.len_utf8()
                };
                if ch == '\n' && previous_cr {
                    self.prefix_positions.last_mut().unwrap()[0] = offset;
                } else if ch == '\n' || ch == '\r' {
                    self.prefix_positions.push(vec![offset]);
                } else {
                    self.prefix_positions.last_mut().unwrap().push(offset);
                }
                previous_cr = ch == '\r';
            }
        }
    }

    #[derive(Debug)]
    struct InvalidEncodingByte {
        byte: usize,
        line: usize,
        column: usize,
    }

    impl core::fmt::Display for InvalidEncodingByte {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("invalid single-byte XML character")
        }
    }

    impl core::error::Error for InvalidEncodingByte {}

    /// Decode only as the XML reader requests input. Invalid bytes raise an I/O
    /// error immediately, including when a nonfinal input chunk ends at that byte.
    /// The underlying reader tracks original bytes, not the expanded UTF-8 stream.
    struct MappedReader<R> {
        inner: R,
        mapping: Option<alloc::sync::Arc<SingleByteEncoding>>,
        prefix_remaining: usize,
        prefix_output: usize,
        byte_position: usize,
        line: usize,
        column: usize,
        previous_cr: bool,
        pending: [u8; 4],
        offset: usize,
        length: usize,
    }

    impl<R> MappedReader<R> {
        fn new(inner: R, mapping: Option<alloc::sync::Arc<SingleByteEncoding>>) -> Self {
            Self {
                inner,
                prefix_remaining: mapping.as_ref().map_or(0, |m| m.raw_preamble_len),
                prefix_output: 0,
                byte_position: mapping.as_ref().map_or(0, |m| m.raw_preamble_len),
                line: mapping
                    .as_ref()
                    .map_or(0, |m| m.prefix_positions.len().saturating_sub(1)),
                column: mapping.as_ref().map_or(0, |m| {
                    m.prefix_positions.last().map_or(0, |row| row.len() - 1)
                        + usize::from(m.bom_column && m.prefix_positions.len() == 1)
                }),
                previous_cr: false,
                mapping,
                pending: [0; 4],
                offset: 0,
                length: 0,
            }
        }
    }

    impl<R: Read> Read for MappedReader<R> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let Some(mapping) = &self.mapping else {
                return self.inner.read(out);
            };
            if out.is_empty() {
                return Ok(0);
            }
            if self.prefix_remaining > 0 {
                let mut discard = [0; 256];
                while self.prefix_remaining > 0 {
                    let count = self.prefix_remaining.min(discard.len());
                    let n = self.inner.read(&mut discard[..count])?;
                    if n == 0 {
                        return Ok(0);
                    }
                    self.prefix_remaining -= n;
                }
            }
            if self.prefix_output < mapping.preamble.len() {
                let n = out.len().min(mapping.preamble.len() - self.prefix_output);
                out[..n]
                    .copy_from_slice(&mapping.preamble[self.prefix_output..self.prefix_output + n]);
                self.prefix_output += n;
                return Ok(n);
            }
            if self.offset == self.length {
                let mut byte = [0];
                if self.inner.read(&mut byte)? == 0 {
                    return Ok(0);
                }
                let point = mapping.map[byte[0] as usize];
                self.length = match char::from_u32(point)
                    .filter(|_| matches!(point, 9 | 10 | 13 | 0x20..=0xd7ff | 0xe000..=0xfffd))
                {
                    Some(c) => c.encode_utf8(&mut self.pending).len(),
                    None => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            InvalidEncodingByte {
                                byte: self.byte_position,
                                line: self.line,
                                column: self.column,
                            },
                        ));
                    }
                };
                self.byte_position += 1;
                if point == 13 || (point == 10 && !self.previous_cr) {
                    self.line += 1;
                    self.column = 0;
                } else if point != 10 {
                    self.column += 1;
                }
                self.previous_cr = point == 13;
                self.offset = 0;
            }
            let n = out.len().min(self.length - self.offset);
            out[..n].copy_from_slice(&self.pending[self.offset..self.offset + n]);
            self.offset += n;
            Ok(n)
        }
    }

    /// Single-threaded fallback backend, used on targets that cannot spawn
    /// an OS thread (e.g. `wasm32`) or if doing so failed at runtime. See
    /// the module doc comment for the accumulate-and-reparse strategy and
    /// its O(total bytes fed so far) per-`Parse()` cost.
    #[derive(Debug)]
    struct SyncParser {
        config: xml::ParserConfig,
        mapping: Option<alloc::sync::Arc<SingleByteEncoding>>,
        buffer: Vec<u8>,
        /// Number of events (including the trailing `EndDocument`, once
        /// reached) already dispatched by a previous call, so a re-parse of
        /// the grown buffer only dispatches events at or beyond this index.
        dispatched_events: usize,
    }

    impl SyncParser {
        fn new(
            config: xml::ParserConfig,
            mapping: Option<alloc::sync::Arc<SingleByteEncoding>>,
        ) -> Self {
            Self {
                config,
                mapping,
                buffer: Vec::new(),
                dispatched_events: 0,
            }
        }
    }

    /// The two ways a parser can drive `xml-rs`: a background thread when
    /// one can be spawned (`Threaded`), or an in-place accumulate-and-reparse
    /// fallback when it can't (`Sync`). See the module doc comment.
    #[derive(Debug)]
    enum Backend {
        #[cfg(not(target_arch = "wasm32"))]
        Threaded(ParserStream),
        Sync(SyncParser),
    }

    impl Backend {
        /// Prefer a background thread wherever the target supports one;
        /// fall back to the synchronous backend on targets that can't spawn
        /// threads (`wasm32`) or if spawning fails at runtime, so `Parse()`
        /// never panics for lack of threads.
        fn new(
            config: xml::ParserConfig,
            mapping: Option<alloc::sync::Arc<SingleByteEncoding>>,
            parameter_entity_parsing: i32,
        ) -> Self {
            #[cfg(not(target_arch = "wasm32"))]
            {
                if let Some(stream) = ParserStream::try_spawn(
                    config.clone(),
                    mapping.clone(),
                    parameter_entity_parsing,
                ) {
                    return Self::Threaded(stream);
                }
            }
            Self::Sync(SyncParser::new(config, mapping))
        }
    }

    #[pyclass]
    impl PyExpatLikeXmlParser {
        fn new(
            encoding: Option<String>,
            namespace_separator: Option<String>,
            intern: OptionalOption<PyObjectRef>,
            parent: Option<PyExpatLikeXmlParserRef>,
            external_entity: Option<ExternalEntity>,
            vm: &VirtualMachine,
        ) -> PyExpatLikeXmlParserRef {
            let intern_dict = match intern {
                OptionalArg::Missing => vm.ctx.new_dict().into(),
                OptionalArg::Present(Some(obj)) => obj,
                OptionalArg::Present(None) => vm.ctx.none(),
            };
            Self {
                encoding,
                declaration: PyRwLock::new(DeclarationPrefix::default()),
                initial_bytes: PyRwLock::new(Vec::new()),
                input_unicode: PyRwLock::new(None),
                namespace_separator,
                base: PyRwLock::new(None),
                current_line: PyRwLock::new(1),
                current_column: PyRwLock::new(0),
                current_byte_index: PyRwLock::new(-1),
                backend: PyRwLock::new(None),
                busy: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                terminal_error_code: AtomicI32::new(0),
                namespace_stack: PyRwLock::new(Vec::new()),
                element_depth: AtomicUsize::new(0),
                document_element_closed: AtomicBool::new(false),
                reparse_deferral_enabled: AtomicBool::new(true),
                parameter_entity_parsing: AtomicI32::new(XML_PARAM_ENTITY_PARSING_NEVER),
                use_foreign_dtd: AtomicBool::new(false),
                standalone: AtomicBool::new(false),
                external_subset_handled: AtomicBool::new(false),
                external_entities: PyRwLock::new(ExternalEntityMap::new()),
                started: AtomicBool::new(false),
                external_entity,
                parent,
                start_element: MutableObject::new(vm.ctx.none()),
                end_element: MutableObject::new(vm.ctx.none()),
                character_data: MutableObject::new(vm.ctx.none()),
                entity_decl: MutableObject::new(vm.ctx.none()),
                character_buffer: PyRwLock::new(CharacterBuffer {
                    size: 8192,
                    data: None,
                }),
                namespace_prefixes: MutableObject::new(vm.ctx.new_bool(false).into()),
                ordered_attributes: MutableObject::new(vm.ctx.new_bool(false).into()),
                specified_attributes: MutableObject::new(vm.ctx.new_bool(false).into()),
                intern: intern_dict,
                // Additional handlers (stubs for compatibility)
                processing_instruction: MutableObject::new(vm.ctx.none()),
                unparsed_entity_decl: MutableObject::new(vm.ctx.none()),
                notation_decl: MutableObject::new(vm.ctx.none()),
                start_namespace_decl: MutableObject::new(vm.ctx.none()),
                end_namespace_decl: MutableObject::new(vm.ctx.none()),
                comment: MutableObject::new(vm.ctx.none()),
                start_cdata_section: MutableObject::new(vm.ctx.none()),
                end_cdata_section: MutableObject::new(vm.ctx.none()),
                default: MutableObject::new(vm.ctx.none()),
                default_expand: MutableObject::new(vm.ctx.none()),
                not_standalone: MutableObject::new(vm.ctx.none()),
                external_entity_ref: MutableObject::new(vm.ctx.none()),
                start_doctype_decl: MutableObject::new(vm.ctx.none()),
                end_doctype_decl: MutableObject::new(vm.ctx.none()),
                xml_decl: MutableObject::new(vm.ctx.none()),
                element_decl: MutableObject::new(vm.ctx.none()),
                attlist_decl: MutableObject::new(vm.ctx.none()),
                skipped_entity: MutableObject::new(vm.ctx.none()),
            }
            .into_ref(&vm.ctx)
        }

        #[extend_class]
        fn extend_class_with_fields(ctx: &Context, class: &'static Py<PyType>) {
            create_property!(ctx, "StartElementHandler", class, start_element);
            create_property!(ctx, "EndElementHandler", class, end_element);
            let attr = ctx.new_static_getset(
                "CharacterDataHandler",
                class,
                |this: &Py<Self>| this.character_data.read().clone(),
                |this: &Py<Self>, value: PySetterValue<PyObjectRef>, vm: &VirtualMachine| {
                    let PySetterValue::Assign(value) = value else {
                        return Err(vm.new_runtime_error("Cannot delete attribute"));
                    };
                    this.flush_character_buffer(vm)?;
                    let _old_handler = core::mem::replace(&mut *this.character_data.write(), value);
                    Ok(())
                },
            );
            class.set_attr(ctx.intern_str("CharacterDataHandler"), attr.into());
            create_property!(ctx, "EntityDeclHandler", class, entity_decl);
            create_bool_property!(ctx, "namespace_prefixes", class, namespace_prefixes);
            create_bool_property!(ctx, "ordered_attributes", class, ordered_attributes);
            create_bool_property!(ctx, "specified_attributes", class, specified_attributes);
            for name in ["CurrentLineNumber", "ErrorLineNumber"] {
                create_readonly_int_property!(ctx, name, class, current_line);
            }
            for name in ["CurrentColumnNumber", "ErrorColumnNumber"] {
                create_readonly_int_property!(ctx, name, class, current_column);
            }
            for name in ["CurrentByteIndex", "ErrorByteIndex"] {
                create_readonly_int_property!(ctx, name, class, current_byte_index);
            }
            // Additional handlers (stubs for compatibility)
            create_property!(
                ctx,
                "ProcessingInstructionHandler",
                class,
                processing_instruction
            );
            create_property!(
                ctx,
                "UnparsedEntityDeclHandler",
                class,
                unparsed_entity_decl
            );
            create_property!(ctx, "NotationDeclHandler", class, notation_decl);
            create_property!(
                ctx,
                "StartNamespaceDeclHandler",
                class,
                start_namespace_decl
            );
            create_property!(ctx, "EndNamespaceDeclHandler", class, end_namespace_decl);
            create_property!(ctx, "CommentHandler", class, comment);
            create_property!(ctx, "StartCdataSectionHandler", class, start_cdata_section);
            create_property!(ctx, "EndCdataSectionHandler", class, end_cdata_section);
            create_property!(ctx, "DefaultHandler", class, default);
            create_property!(ctx, "DefaultHandlerExpand", class, default_expand);
            create_property!(ctx, "NotStandaloneHandler", class, not_standalone);
            create_property!(ctx, "ExternalEntityRefHandler", class, external_entity_ref);
            create_property!(ctx, "StartDoctypeDeclHandler", class, start_doctype_decl);
            create_property!(ctx, "EndDoctypeDeclHandler", class, end_doctype_decl);
            create_property!(ctx, "XmlDeclHandler", class, xml_decl);
            create_property!(ctx, "ElementDeclHandler", class, element_decl);
            create_property!(ctx, "AttlistDeclHandler", class, attlist_decl);
            create_property!(ctx, "SkippedEntityHandler", class, skipped_entity);
        }

        fn encoding_map(
            &self,
            encoding: &str,
            vm: &VirtualMachine,
        ) -> PyResult<alloc::sync::Arc<SingleByteEncoding>> {
            let template: Vec<u8> = (0..=u8::MAX).collect();
            let decoded = vm.state.codec_registry.decode_text(
                vm.ctx.new_bytes(template).into(),
                encoding,
                Some(vm.ctx.new_utf8_str("replace")),
                vm,
            )?;
            let points: Vec<_> = decoded
                .as_wtf8()
                .code_points()
                .map(|c| c.to_u32())
                .collect();
            let Ok(mut map) = <[u32; 256]>::try_from(points) else {
                return Err(vm.new_value_error("multi-byte encodings are not supported"));
            };
            // Expat reserves XML syntax characters, but permits remapping other
            // ASCII and invalid XML characters (the latter fail only when read).
            let required = |c: u32| {
                matches!(c, 9 | 10 | 13 | 0x20..=0x7e)
                    && !matches!(c, 0x24 | 0x40 | 0x5c | 0x5e | 0x60 | 0x7b | 0x7d | 0x7e)
            };
            for (byte, point) in map.iter_mut().enumerate() {
                if *point == 0xfffd {
                    *point = u32::MAX;
                }
                if (*point != u32::MAX && *point > 0xffff)
                    || ((required(byte as u32) || required(*point)) && *point != byte as u32)
                {
                    return Err(self.handler_error(vm, 18, "unknown encoding")?);
                }
            }
            Ok(alloc::sync::Arc::new(SingleByteEncoding {
                map,
                preamble: Vec::new(),
                raw_preamble_len: 0,
                prefix_positions: Vec::new(),
                bom_column: false,
            }))
        }

        fn create_config(
            &self,
            unicode_input: bool,
            sniffed: Option<xml::Encoding>,
        ) -> xml::ParserConfig {
            let encoding = if unicode_input {
                Some(xml::Encoding::Utf8)
            } else {
                self.encoding
                    .as_deref()
                    .and_then(native_encoding)
                    .or(sniffed)
            };
            xml::ParserConfig::new()
                .override_encoding(encoding)
                .ignore_invalid_encoding_declarations(
                    unicode_input || self.encoding.as_deref().and_then(native_encoding).is_some(),
                )
                .allow_multiple_root_elements(false)
                .cdata_to_characters(false)
                .coalesce_characters(false)
                .ignore_comments(false)
                .whitespace_to_characters(true)
        }

        #[pymethod(name = "GetReparseDeferralEnabled")]
        fn get_reparse_deferral_enabled(zelf: &Py<Self>) -> bool {
            zelf.reparse_deferral_enabled.load(Ordering::Relaxed)
        }

        #[pymethod(name = "SetReparseDeferralEnabled")]
        fn set_reparse_deferral_enabled(zelf: &Py<Self>, enabled: bool) {
            // The streaming backend resumes a suspended parser rather than
            // reparsing an unfinished token, so it needs no deferral to avoid
            // quadratic work. Preserve the setting used by callers that
            // temporarily disable it to flush already supplied input.
            zelf.reparse_deferral_enabled
                .store(enabled, Ordering::Relaxed);
        }

        #[pymethod(name = "SetParamEntityParsing")]
        fn set_param_entity_parsing(zelf: &Py<Self>, flag: i32) -> i32 {
            if zelf.started.load(Ordering::Relaxed) && !zelf.finished.load(Ordering::Relaxed) {
                return 0;
            }
            zelf.parameter_entity_parsing.store(flag, Ordering::Relaxed);
            1
        }

        #[pymethod(name = "UseForeignDTD")]
        fn use_foreign_dtd(
            zelf: &Py<Self>,
            UseForeignDtdArgs { flag }: UseForeignDtdArgs,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            if zelf.started.load(Ordering::Relaxed) && !zelf.finished.load(Ordering::Relaxed) {
                return Err(zelf.handler_error(
                    vm,
                    26,
                    "cannot change setting once parsing has begun",
                )?);
            }
            zelf.use_foreign_dtd
                .store(flag.into_bool(), Ordering::Relaxed);
            Ok(())
        }

        #[pymethod(name = "ExternalEntityParserCreate")]
        fn external_entity_parser_create(
            zelf: PyRef<Self>,
            context: Option<PyUtf8StrRef>,
            encoding: OptionalArg<PyUtf8StrRef>,
            vm: &VirtualMachine,
        ) -> PyResult<PyExpatLikeXmlParserRef> {
            let context = context.map(|s| s.as_str().to_owned());
            let encoding = encoding.into_option().map(|s| s.as_str().to_owned());
            if context.as_ref().is_some_and(|s| s.contains('\0'))
                || encoding.as_ref().is_some_and(|s| s.contains('\0'))
            {
                return Err(vm.new_value_error("embedded null character"));
            }
            let child = Self::new(
                encoding.clone(),
                zelf.namespace_separator.clone(),
                OptionalArg::Present(Some(zelf.intern.clone())),
                Some(zelf.clone()),
                Some(ExternalEntity { context, encoding }),
                vm,
            );
            child.reparse_deferral_enabled.store(
                zelf.reparse_deferral_enabled.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            child.parameter_entity_parsing.store(
                zelf.parameter_entity_parsing.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            {
                let parent = zelf.character_buffer.read();
                *child.character_buffer.write() = CharacterBuffer {
                    size: parent.size,
                    data: parent
                        .data
                        .as_ref()
                        .map(|_| new_character_buffer(parent.size, vm))
                        .transpose()?,
                };
            }
            *child.external_entities.write() = zelf.external_entities.read().clone();
            for (source, target) in [
                (&zelf.namespace_prefixes, &child.namespace_prefixes),
                (&zelf.ordered_attributes, &child.ordered_attributes),
                (&zelf.specified_attributes, &child.specified_attributes),
                (&zelf.start_element, &child.start_element),
                (&zelf.end_element, &child.end_element),
                (&zelf.character_data, &child.character_data),
                (&zelf.entity_decl, &child.entity_decl),
                (&zelf.processing_instruction, &child.processing_instruction),
                (&zelf.unparsed_entity_decl, &child.unparsed_entity_decl),
                (&zelf.notation_decl, &child.notation_decl),
                (&zelf.start_namespace_decl, &child.start_namespace_decl),
                (&zelf.end_namespace_decl, &child.end_namespace_decl),
                (&zelf.comment, &child.comment),
                (&zelf.start_cdata_section, &child.start_cdata_section),
                (&zelf.end_cdata_section, &child.end_cdata_section),
                (&zelf.default, &child.default),
                (&zelf.default_expand, &child.default_expand),
                (&zelf.not_standalone, &child.not_standalone),
                (&zelf.external_entity_ref, &child.external_entity_ref),
                (&zelf.start_doctype_decl, &child.start_doctype_decl),
                (&zelf.end_doctype_decl, &child.end_doctype_decl),
                (&zelf.xml_decl, &child.xml_decl),
                (&zelf.element_decl, &child.element_decl),
                (&zelf.attlist_decl, &child.attlist_decl),
                (&zelf.skipped_entity, &child.skipped_entity),
            ] {
                *target.write() = source.read().clone();
            }
            Ok(child)
        }

        #[pymethod(name = "SetBase")]
        fn set_base(zelf: &Py<Self>, base: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<()> {
            if base.as_str().contains('\0') {
                return Err(vm.new_value_error("embedded null character"));
            }
            // Store-only compatibility state for xml.sax locator APIs. The
            // xml-rs backend still does not perform Expat-style base URI
            // resolution for external entities.
            *zelf.base.write() = Some(base.as_str().to_owned());
            Ok(())
        }

        #[pymethod(name = "GetBase")]
        fn get_base(zelf: &Py<Self>, vm: &VirtualMachine) -> PyObjectRef {
            zelf.base.read().as_ref().map_or_else(
                || vm.ctx.none(),
                |base| vm.ctx.new_str(base.as_str()).into(),
            )
        }

        #[pygetset]
        fn buffer_text(zelf: &Py<Self>) -> bool {
            zelf.character_buffer.read().data.is_some()
        }

        #[pygetset(setter)]
        fn set_buffer_text(
            zelf: &Py<Self>,
            value: PySetterValue<PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let PySetterValue::Assign(value) = value else {
                return Err(vm.new_runtime_error("Cannot delete attribute"));
            };
            if value.is_true(vm)? {
                let mut buffer = zelf.character_buffer.write();
                if buffer.data.is_none() {
                    buffer.data = Some(new_character_buffer(buffer.size, vm)?);
                }
            } else if zelf.character_buffer.read().data.is_some() {
                zelf.flush_character_buffer(vm)?;
                zelf.character_buffer.write().data = None;
            }
            Ok(())
        }

        #[pygetset]
        fn buffer_size(zelf: &Py<Self>) -> usize {
            zelf.character_buffer.read().size
        }

        #[pygetset(setter)]
        fn set_buffer_size(
            zelf: &Py<Self>,
            value: PySetterValue<PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let PySetterValue::Assign(value) = value else {
                return Err(vm.new_runtime_error("Cannot delete attribute"));
            };
            if !value.fast_isinstance(PyInt::class(&vm.ctx)) {
                return Err(vm.new_type_error("buffer_size must be an integer"));
            }
            let size = core::ffi::c_long::try_from_object(vm, value)?;
            if size <= 0 {
                return Err(vm.new_value_error("buffer_size must be greater than zero"));
            }
            if size as usize == zelf.character_buffer.read().size {
                return Ok(());
            }
            if size > i32::MAX as core::ffi::c_long {
                return Err(vm.new_value_error(format!(
                    "buffer_size must not be greater than {}",
                    i32::MAX
                )));
            }
            zelf.flush_character_buffer(vm)?;
            {
                // Match CPython's release-before-allocation ordering: failure
                // disables buffering while retaining the previous size.
                let _old_data = zelf.character_buffer.write().data.take();
            }
            let data = new_character_buffer(size as usize, vm)?;
            *zelf.character_buffer.write() = CharacterBuffer {
                size: size as usize,
                data: Some(data),
            };
            Ok(())
        }

        #[pygetset]
        fn buffer_used(zelf: &Py<Self>) -> usize {
            zelf.character_buffer
                .read()
                .data
                .as_ref()
                .map_or(0, String::len)
        }

        fn after_callback<T>(&self, result: PyResult<T>, vm: &VirtualMachine) -> PyResult<T> {
            if result.is_err() {
                // CPython call_with_frame/flag_error stops Expat without
                // allowing resumption and clears every handler, not just the one
                // which raised. Do not retain queued callbacks after failure.
                self.terminal_error_code.store(36, Ordering::SeqCst);
                self.finished.store(true, Ordering::SeqCst);
                self.teardown_backend();
                for handler in [
                    &self.start_element,
                    &self.end_element,
                    &self.character_data,
                    &self.entity_decl,
                    &self.processing_instruction,
                    &self.unparsed_entity_decl,
                    &self.notation_decl,
                    &self.start_namespace_decl,
                    &self.end_namespace_decl,
                    &self.comment,
                    &self.start_cdata_section,
                    &self.end_cdata_section,
                    &self.default,
                    &self.default_expand,
                    &self.not_standalone,
                    &self.external_entity_ref,
                    &self.start_doctype_decl,
                    &self.end_doctype_decl,
                    &self.xml_decl,
                    &self.element_decl,
                    &self.attlist_decl,
                    &self.skipped_entity,
                ] {
                    // Releasing a callable may execute Python; the table lock
                    // must be gone before that callable is released.
                    let _old_handler = core::mem::replace(&mut *handler.write(), vm.ctx.none());
                }
            }
            result
        }

        fn flush_character_buffer(&self, vm: &VirtualMachine) -> PyResult<()> {
            let text = {
                let mut buffer = self.character_buffer.write();
                let Some(data) = buffer.data.as_mut().filter(|data| !data.is_empty()) else {
                    return Ok(());
                };
                let text = data.clone();
                data.clear();
                text
            };
            // Clear used data before invoking Python: the callback can resize,
            // disable buffering, or replace itself without flushing recursively.
            self.after_callback(
                invoke_handler(vm, &self.character_data, (vm.ctx.new_str(text),)),
                vm,
            )
        }

        /// Split synthetic entity markers out of a `Characters` event and
        /// dispatch them as `ExternalEntityRefHandler`/`SkippedEntityHandler`
        /// callbacks; the text between markers goes through the regular
        /// (buffered) character-data path, so callback ordering matches the
        /// document order of the references.
        fn dispatch_character_data(&self, vm: &VirtualMachine, text: String) -> PyResult<()> {
            let mut rest = text.as_str();
            while let Some(start) = rest.find(marker::OPEN) {
                if start != 0 {
                    self.character_data(vm, rest[..start].to_owned())?;
                }
                let after_open = &rest[start + marker::OPEN.len_utf8()..];
                let Some(end) = after_open.find(marker::CLOSE) else {
                    // Unterminated marker: not produced by our own filter;
                    // pass the rest through as-is.
                    return self.character_data(vm, rest.to_owned());
                };
                let mut chars = after_open[..end].chars();
                let kind = chars.next();
                let name: String = chars.collect();
                let recognized = match kind {
                    Some(marker_kind) if marker_kind == marker::EXTERNAL => {
                        self.external_entities.read().contains_key(&name)
                    }
                    Some(marker_kind) if marker_kind == marker::SKIPPED => {
                        self.external_subset_handled.load(Ordering::Relaxed) && !name.is_empty()
                    }
                    _ => false,
                };
                if !recognized {
                    // Should not happen for markers we injected; surface the
                    // raw text rather than silently dropping content.
                    self.character_data(vm, after_open[..=end].to_owned())?;
                } else if kind == Some(marker::SKIPPED) && self.standalone.load(Ordering::Relaxed) {
                    return Err(self.handler_error(vm, 11, "undefined entity")?);
                } else if kind == Some(marker::EXTERNAL) {
                    let ids = self.external_entities.read().get(&name).cloned();
                    if let Some((system_id, public_id)) = ids {
                        let base = self
                            .base
                            .read()
                            .as_ref()
                            .map(|base| vm.ctx.new_str(base.clone()));
                        let context = vm.ctx.new_str(self.external_entity_context(&name));
                        let system_id = system_id.map(|value| vm.ctx.new_str(value));
                        let public_id = public_id.map(|value| vm.ctx.new_str(value));
                        if self.invoke_buffered_int_handler(
                            vm,
                            &self.external_entity_ref,
                            "ExternalEntityRef",
                            (context, base, system_id, public_id),
                        )? == Some(0)
                        {
                            return Err(self.handler_error(
                                vm,
                                21,
                                "error in processing external entity reference",
                            )?);
                        }
                    }
                } else if !vm.is_none(&self.skipped_entity.read()) {
                    let name = vm.ctx.new_str(name);
                    self.invoke_buffered_handler(vm, &self.skipped_entity, (name, 0))?;
                }
                rest = &after_open[end + marker::CLOSE.len_utf8()..];
            }
            if !rest.is_empty() {
                self.character_data(vm, rest.to_owned())?;
            }
            Ok(())
        }

        /// Reconstruct libexpat's open-internal-entities context string for
        /// `ExternalEntityRefHandler`: the namespace bindings in effect,
        /// then the entity name, joined with `'\x0c'`.
        fn external_entity_context(&self, name: &str) -> String {
            let mut bindings = Vec::new();
            if self.namespace_separator.is_some() {
                if let Some((namespace, _)) = self.namespace_stack.read().last() {
                    for (prefix, uri) in namespace {
                        if prefix == "xmlns" && uri == xml::namespace::NS_XMLNS_URI {
                            continue;
                        }
                        bindings.push(format!("{prefix}={uri}"));
                    }
                }
                if !bindings.iter().any(|binding| binding.starts_with("xml=")) {
                    bindings.push(format!("xml={}", xml::namespace::NS_XML_URI));
                }
            }
            bindings.push(name.to_owned());
            bindings.join("\x0c")
        }

        fn character_data(&self, vm: &VirtualMachine, text: String) -> PyResult<()> {
            if vm.is_none(&self.character_data.read()) {
                return Ok(());
            }
            let needs_flush = {
                let buffer = self.character_buffer.read();
                buffer
                    .data
                    .as_ref()
                    .is_some_and(|data| text.len() > buffer.size - data.len())
            };
            if needs_flush {
                self.flush_character_buffer(vm)?;
                if vm.is_none(&self.character_data.read()) {
                    return Ok(());
                }
            }
            {
                let mut buffer = self.character_buffer.write();
                let size = buffer.size;
                if let Some(data) = buffer.data.as_mut()
                    && text.len() <= size - data.len()
                {
                    data.push_str(&text);
                    return Ok(());
                }
            }
            // An oversized backend event is delivered whole, not split into
            // artificial chunks to imitate Expat's internal input conversion.
            self.after_callback(
                invoke_handler(vm, &self.character_data, (vm.ctx.new_str(text),)),
                vm,
            )
        }

        fn invoke_buffered_handler<T: IntoFuncArgs>(
            &self,
            vm: &VirtualMachine,
            handler: &MutableObject,
            args: T,
        ) -> PyResult<()> {
            if !vm.is_none(&handler.read()) {
                self.flush_character_buffer(vm)?;
            }
            self.after_callback(invoke_handler(vm, handler, args), vm)
        }

        fn invoke_buffered_int_handler<T: IntoFuncArgs>(
            &self,
            vm: &VirtualMachine,
            handler: &MutableObject,
            name: &str,
            args: T,
        ) -> PyResult<Option<i32>> {
            if !vm.is_none(&handler.read()) {
                self.flush_character_buffer(vm)?;
            }
            let handler = handler.read().clone();
            if vm.is_none(&handler) {
                return Ok(None);
            }
            let result = self.after_callback(handler.call(args, vm), vm)?;
            core::ffi::c_long::try_from_object(vm, result)
                .map(|value| {
                    // Expat callbacks convert C long to int. These types have the
                    // same width on Windows, but differ on 64-bit Unix targets.
                    #[allow(clippy::unnecessary_cast)]
                    let value = value as i32;
                    Some(value)
                })
                .inspect_err(|error| {
                    let _ = error.add_note_str(
                        vm.ctx
                            .new_str(format!("invalid '{name}' event handler return value")),
                        vm,
                    );
                })
        }

        /// Construct element name with namespace if separator is set
        fn make_name(&self, name: &xml::name::OwnedName, vm: &VirtualMachine) -> String {
            match (&self.namespace_separator, &name.namespace) {
                (Some(sep), Some(ns)) if !ns.is_empty() => {
                    let mut expanded = format!("{}{}{}", ns, sep, name.local_name);
                    if self.namespace_prefixes.read().is(&vm.ctx.true_value)
                        && let Some(prefix) = &name.prefix
                    {
                        expanded.push_str(sep);
                        expanded.push_str(prefix);
                    }
                    expanded
                }
                (None, _) => match &name.prefix {
                    Some(prefix) => format!("{prefix}:{}", name.local_name),
                    None => name.local_name.clone(),
                },
                _ => name.local_name.clone(),
            }
        }

        /// Build a `PyStr` for an element or attribute *name*, memoizing it in
        /// `self.intern` (a plain dict, mirroring libexpat's `intern`
        /// behavior: `PyDict_SetDefault(self->intern, name, name)`) so that a
        /// name repeated across many events -- e.g. the same tag or attribute
        /// key appearing on hundreds of sibling elements -- reuses the same
        /// `PyStr` object instead of allocating and re-hashing a fresh one
        /// each time. Falls back to a plain, non-memoized `PyStr` if
        /// `self.intern` has been replaced with something other than a dict.
        /// Attribute *values* are intentionally left out of this cache, same
        /// as libexpat: they vary far more than names and rarely repeat.
        fn intern_name(&self, vm: &VirtualMachine, name: String) -> PyStrRef {
            let intern_obj = self.intern.clone();
            if let Ok(dict) = intern_obj.downcast::<crate::vm::builtins::PyDict>() {
                if let Ok(Some(existing)) = dict.get_item_opt(name.as_str(), vm)
                    && let Ok(existing) = existing.downcast::<PyStr>()
                {
                    return existing;
                }
                let interned = vm.ctx.new_str(name);
                let _ = dict.set_item(AsRef::<str>::as_ref(&interned), interned.clone().into(), vm);
                interned
            } else {
                PyStr::from(name).into_ref(&vm.ctx)
            }
        }

        /// Dispatch a single parser event to the registered handlers. Runs on
        /// the calling thread only -- see the module doc comment.
        fn dispatch(
            &self,
            vm: &VirtualMachine,
            event: XmlEvent,
            doctype: Option<Doctype>,
        ) -> PyResult<()> {
            match event {
                XmlEvent::StartDocument { standalone, .. } => {
                    self.standalone
                        .store(standalone == Some(true), Ordering::Relaxed);
                    let declaration = self.declaration.write().take();
                    if let Some(declaration) = declaration {
                        self.invoke_buffered_handler(
                            vm,
                            &self.xml_decl,
                            (
                                declaration_value(&declaration, "version"),
                                declaration_value(&declaration, "encoding"),
                                standalone.map_or(-1, i32::from),
                            ),
                        )?;
                    }
                    Ok(())
                }
                XmlEvent::Doctype { syntax } => {
                    if let Some(doctype) = doctype {
                        self.external_subset_handled.store(true, Ordering::Relaxed);
                        let parse_entities = self.parse_parameter_entities();
                        if doctype.system_id.is_some()
                            && !parse_entities
                            && !self.standalone.load(Ordering::Relaxed)
                            && self.invoke_buffered_int_handler(
                                vm,
                                &self.not_standalone,
                                "NotStandalone",
                                (),
                            )? == Some(0)
                        {
                            return Err(self.handler_error(
                                vm,
                                22,
                                "document is not standalone",
                            )?);
                        }
                        let name = self.intern_name(vm, doctype.name);
                        let system_id = doctype.system_id.map(|s| vm.ctx.new_str(s));
                        let public_id = doctype.public_id.map(|s| vm.ctx.new_str(s));
                        self.invoke_buffered_handler(
                            vm,
                            &self.start_doctype_decl,
                            (
                                name,
                                system_id.clone(),
                                public_id.clone(),
                                i32::from(doctype.has_internal_subset),
                            ),
                        )?;
                        // Replay the internal subset as libexpat declaration
                        // callbacks, in document order. xml-rs consumed the
                        // subset without exposing it; the declarations are
                        // recovered from the Doctype event's `syntax` text.
                        let mut seen_entity_declarations = std::collections::HashSet::new();
                        for declaration in dtd_declarations(&syntax) {
                            match declaration {
                                DtdDeclaration::Comment(text) => {
                                    let comment = PyStr::from(text).into_ref(&vm.ctx);
                                    self.invoke_buffered_handler(vm, &self.comment, (comment,))?;
                                }
                                DtdDeclaration::ProcessingInstruction(target, data) => {
                                    let target = PyStr::from(target).into_ref(&vm.ctx);
                                    let data = PyStr::from(
                                        data.trim_start_matches([' ', '\t', '\r', '\n']),
                                    )
                                    .into_ref(&vm.ctx);
                                    self.invoke_buffered_handler(
                                        vm,
                                        &self.processing_instruction,
                                        (target, data),
                                    )?;
                                }
                                DtdDeclaration::Element(name, content_model) => {
                                    let model = match content_model.as_str() {
                                        "EMPTY" => content_model_object(
                                            ContentModel {
                                                kind: 1,
                                                quantifier: 0,
                                                name: None,
                                                children: Vec::new(),
                                            },
                                            vm,
                                        ),
                                        "ANY" => content_model_object(
                                            ContentModel {
                                                kind: 2,
                                                quantifier: 0,
                                                name: None,
                                                children: Vec::new(),
                                            },
                                            vm,
                                        ),
                                        _ => {
                                            let Some(model) = element_content_model(&content_model)
                                            else {
                                                if content_model_exceeds_depth(&content_model) {
                                                    return Err(vm.new_recursion_error(
                                                        "content model is nested too deeply",
                                                    ));
                                                }
                                                return Err(self.handler_error(
                                                    vm,
                                                    2,
                                                    "syntax error",
                                                )?);
                                            };
                                            content_model_object(model, vm)
                                        }
                                    };
                                    let name = vm.ctx.new_str(name);
                                    self.invoke_buffered_handler(
                                        vm,
                                        &self.element_decl,
                                        (name, model),
                                    )?;
                                }
                                DtdDeclaration::Attlist(element, name, kind, default, required) => {
                                    let default = default
                                        .map(|value| normalize_attlist_default(&value, &kind));
                                    let element = vm.ctx.new_str(element);
                                    let name = vm.ctx.new_str(name);
                                    let kind = vm.ctx.new_str(kind);
                                    let default = default.map(|value| vm.ctx.new_str(value));
                                    self.invoke_buffered_handler(
                                        vm,
                                        &self.attlist_decl,
                                        (element, name, kind, default, i32::from(required)),
                                    )?;
                                }
                                DtdDeclaration::Notation(name, public_id, system_id) => {
                                    let base = self
                                        .base
                                        .read()
                                        .as_ref()
                                        .map(|base| vm.ctx.new_str(base.clone()));
                                    let name = vm.ctx.new_str(name);
                                    let system_id = system_id.map(|value| vm.ctx.new_str(value));
                                    let public_id = public_id.map(|value| vm.ctx.new_str(value));
                                    self.invoke_buffered_handler(
                                        vm,
                                        &self.notation_decl,
                                        (name, base, system_id, public_id),
                                    )?;
                                }
                                DtdDeclaration::Entity {
                                    name,
                                    parameter,
                                    value,
                                    system_id,
                                    public_id,
                                    notation,
                                } => {
                                    if !seen_entity_declarations.insert((parameter, name.clone())) {
                                        // libexpat keeps the first declaration
                                        // of an entity and ignores redeclarations.
                                        continue;
                                    }
                                    if is_external_parsed_entity(
                                        parameter,
                                        value.as_ref(),
                                        notation.as_ref(),
                                        system_id.as_ref(),
                                    ) {
                                        self.external_entities
                                            .write()
                                            .entry(name.clone())
                                            .or_insert_with(|| {
                                                (system_id.clone(), public_id.clone())
                                            });
                                    }
                                    let base = self
                                        .base
                                        .read()
                                        .as_ref()
                                        .map(|base| vm.ctx.new_str(base.clone()));
                                    if let Some(notation) = notation {
                                        let name = vm.ctx.new_str(name);
                                        let system_id =
                                            system_id.map(|value| vm.ctx.new_str(value));
                                        let public_id =
                                            public_id.map(|value| vm.ctx.new_str(value));
                                        let notation = vm.ctx.new_str(notation);
                                        self.invoke_buffered_handler(
                                            vm,
                                            &self.unparsed_entity_decl,
                                            (name, base, system_id, public_id, notation),
                                        )?;
                                    } else {
                                        let args = vec![
                                            vm.ctx.new_str(name).into(),
                                            vm.ctx.new_int(i32::from(parameter)).into(),
                                            value
                                                .map(|value| {
                                                    vm.ctx.new_str(decode_xml_entity_value(&value))
                                                })
                                                .map_or_else(|| vm.ctx.none(), Into::into),
                                            base.map_or_else(|| vm.ctx.none(), |base| base.into()),
                                            system_id
                                                .map(|value| vm.ctx.new_str(value))
                                                .map_or_else(|| vm.ctx.none(), Into::into),
                                            public_id
                                                .map(|value| vm.ctx.new_str(value))
                                                .map_or_else(|| vm.ctx.none(), Into::into),
                                            vm.ctx.none(),
                                        ];
                                        self.invoke_buffered_handler(vm, &self.entity_decl, args)?;
                                    }
                                }
                            }
                        }
                        // An internal subset with parameter-entity
                        // references (blanked out for xml-rs by the input
                        // filter) may pull in declarations from the unparsed
                        // external subset, so the document cannot be
                        // standalone.
                        if doctype.has_parameter_entity_reference
                            && !parse_entities
                            && !self.standalone.load(Ordering::Relaxed)
                            && self.invoke_buffered_int_handler(
                                vm,
                                &self.not_standalone,
                                "NotStandalone",
                                (),
                            )? == Some(0)
                        {
                            return Err(self.handler_error(
                                vm,
                                22,
                                "document is not standalone",
                            )?);
                        }
                        if parse_entities
                            && (system_id.is_some() || self.use_foreign_dtd.load(Ordering::Relaxed))
                        {
                            self.handle_external_subset(vm, system_id, public_id)?;
                        }
                        if doctype.end_byte_index >= 0 {
                            *self.current_line.write() = doctype.end_line;
                            *self.current_column.write() = doctype.end_column;
                            *self.current_byte_index.write() = doctype.end_byte_index;
                        }
                        self.invoke_buffered_handler(vm, &self.end_doctype_decl, ())?;
                    }
                    Ok(())
                }
                XmlEvent::StartElement {
                    name,
                    mut attributes,
                    namespace,
                } => {
                    // libexpat refuses to expand external entity references
                    // inside attribute values, and silently expands skipped
                    // ones to nothing (or errors in a standalone document,
                    // where skipped entities are not allowed).
                    {
                        let external_entities = self.external_entities.read();
                        if attributes.iter().any(|attribute| {
                            external_entities.keys().any(|entity| {
                                attribute
                                    .value
                                    .contains(&entity_marker(marker::EXTERNAL, entity))
                            })
                        }) {
                            return Err(self.handler_error(
                                vm,
                                16,
                                "reference to external entity in attribute",
                            )?);
                        }
                    }
                    for attribute in &mut attributes {
                        if self.standalone.load(Ordering::Relaxed)
                            && attribute.value.contains(marker::OPEN)
                        {
                            return Err(self.handler_error(vm, 11, "undefined entity")?);
                        }
                        attribute.value = remove_skipped_entity_markers(&attribute.value);
                    }
                    self.element_depth.fetch_add(1, Ordering::Relaxed);
                    if !self.external_subset_handled.swap(true, Ordering::Relaxed)
                        && self.parent.is_none()
                        && self.use_foreign_dtd.load(Ordering::Relaxed)
                        && self.parse_parameter_entities()
                    {
                        self.handle_external_subset(vm, None, None)?;
                    }
                    if self.namespace_separator.is_some() {
                        let declarations = {
                            let mut stack = self.namespace_stack.write();
                            let previous = stack.last().map(|(namespace, _)| namespace);
                            let declarations: Vec<_> = namespace
                                .iter()
                                .filter(|(prefix, uri)| {
                                    previous.map_or(
                                        {
                                            !matches!(
                                                (*prefix, *uri),
                                                ("", "")
                                                    | ("xml", xml::namespace::NS_XML_URI)
                                                    | ("xmlns", xml::namespace::NS_XMLNS_URI)
                                            )
                                        },
                                        |previous| previous.get(prefix) != Some(*uri),
                                    )
                                })
                                .map(|(prefix, uri)| (prefix.to_owned(), uri.to_owned()))
                                .collect();
                            stack.push((
                                namespace,
                                declarations
                                    .iter()
                                    .map(|(prefix, _)| prefix.clone())
                                    .collect(),
                            ));
                            declarations
                        };
                        for (prefix, uri) in declarations {
                            let prefix = (!prefix.is_empty()).then(|| vm.ctx.new_str(prefix));
                            let uri = (!uri.is_empty()).then(|| vm.ctx.new_str(uri));
                            self.invoke_buffered_handler(
                                vm,
                                &self.start_namespace_decl,
                                (prefix, uri),
                            )?;
                        }
                    }
                    let ordered = self.ordered_attributes.read().is(&vm.ctx.true_value);
                    // Build the container.
                    let attrs: PyObjectRef = if ordered {
                        let mut items = Vec::with_capacity(attributes.len() * 2);
                        for attribute in attributes {
                            let key = self.intern_name(vm, self.make_name(&attribute.name, vm));
                            items.push(key.into());
                            items.push(vm.ctx.new_str(attribute.value).into());
                        }
                        vm.ctx.new_list(items).into()
                    } else {
                        let dict = vm.ctx.new_dict();
                        for attribute in attributes {
                            let key = self.intern_name(vm, self.make_name(&attribute.name, vm));
                            dict.set_item(
                                AsRef::<str>::as_ref(&key),
                                vm.ctx.new_str(attribute.value).into(),
                                vm,
                            )
                            .unwrap();
                        }
                        dict.into()
                    };

                    let name_str = self.intern_name(vm, self.make_name(&name, vm));
                    self.invoke_buffered_handler(vm, &self.start_element, (name_str, attrs))
                }
                XmlEvent::EndElement { name, .. } => {
                    if self.element_depth.fetch_sub(1, Ordering::Relaxed) == 1 {
                        self.document_element_closed.store(true, Ordering::Relaxed);
                    }
                    let name_str = self.intern_name(vm, self.make_name(&name, vm));
                    self.invoke_buffered_handler(vm, &self.end_element, (name_str,))?;
                    let declarations = self.namespace_stack.write().pop();
                    if let Some((_, prefixes)) = declarations {
                        for prefix in prefixes.into_iter().rev() {
                            let prefix = (!prefix.is_empty()).then(|| vm.ctx.new_str(prefix));
                            self.invoke_buffered_handler(vm, &self.end_namespace_decl, (prefix,))?;
                        }
                    }
                    Ok(())
                }
                XmlEvent::Characters(chars) => self.dispatch_character_data(vm, chars),
                XmlEvent::ProcessingInstruction { name, data } => {
                    let name = PyStr::from(name).into_ref(&vm.ctx);
                    let data = data.unwrap_or_default();
                    // Expat skips XML S between the target and data, not trailing whitespace.
                    let data = PyStr::from(data.trim_start_matches([' ', '\t', '\r', '\n']))
                        .into_ref(&vm.ctx);
                    self.invoke_buffered_handler(vm, &self.processing_instruction, (name, data))
                }
                XmlEvent::Comment(comment) => {
                    let comment = PyStr::from(comment).into_ref(&vm.ctx);
                    self.invoke_buffered_handler(vm, &self.comment, (comment,))
                }
                XmlEvent::CData(chars) => {
                    self.invoke_buffered_handler(vm, &self.start_cdata_section, ())?;
                    self.character_data(vm, chars)?;
                    self.invoke_buffered_handler(vm, &self.end_cdata_section, ())
                }
                _ => Ok(()),
            }
        }

        /// Tear down the current backend (if any). For `Backend::Threaded`
        /// this stops and joins the parser thread; for `Backend::Sync` it
        /// simply drops the accumulated buffer. Called once the document is
        /// finished, or (for the threaded backend) a handler raised and we
        /// choose not to keep the stream around (see `pump`).
        fn teardown_backend(&self) {
            let mut guard = self.backend.write();
            *guard = None;
        }

        fn parse_parameter_entities(&self) -> bool {
            let mode = self.parameter_entity_parsing.load(Ordering::Relaxed);
            mode == XML_PARAM_ENTITY_PARSING_ALWAYS
                || (mode == XML_PARAM_ENTITY_PARSING_UNLESS_STANDALONE
                    && !self.standalone.load(Ordering::Relaxed))
        }

        fn handle_external_subset(
            &self,
            vm: &VirtualMachine,
            system_id: Option<PyStrRef>,
            public_id: Option<PyStrRef>,
        ) -> PyResult<()> {
            let base = self.base.read().as_ref().map(|s| vm.ctx.new_str(s.clone()));
            let result = self.invoke_buffered_int_handler(
                vm,
                &self.external_entity_ref,
                "ExternalEntityRef",
                (vm.ctx.none(), base, system_id, public_id),
            )?;
            if result == Some(0) {
                return Err(self.handler_error(
                    vm,
                    21,
                    "error in processing external entity reference",
                )?);
            }
            Ok(())
        }

        fn handler_error(
            &self,
            vm: &VirtualMachine,
            code: i32,
            description: &str,
        ) -> PyResult<crate::vm::builtins::PyBaseExceptionRef> {
            let line = *self.current_line.read();
            let column = *self.current_column.read();
            let error = vm.new_exception_msg(
                PyExpatError::class(&vm.ctx).to_owned(),
                format!("{description}: line {line}, column {column}").into(),
            );
            error
                .as_object()
                .set_attr("code", vm.ctx.new_int(code), vm)?;
            error
                .as_object()
                .set_attr("lineno", vm.ctx.new_int(line), vm)?;
            error
                .as_object()
                .set_attr("offset", vm.ctx.new_int(column), vm)?;
            Ok(error)
        }

        fn parse_error(
            &self,
            vm: &VirtualMachine,
            error: xml::reader::Error,
        ) -> PyResult<crate::vm::builtins::PyBaseExceptionRef> {
            let position = error.position();
            let mapped_error = if let xml::reader::ErrorKind::Io(error) = error.kind() {
                error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<InvalidEncodingByte>())
            } else {
                None
            };
            let (line, column) = if let Some(error) = mapped_error {
                *self.current_byte_index.write() = error.byte as i64;
                (error.line as i64 + 1, error.column as i64)
            } else {
                (position.row() as i64 + 1, position.column() as i64)
            };
            *self.current_line.write() = line;
            *self.current_column.write() = column;
            let (code, description) = match error.kind() {
                xml::reader::ErrorKind::UnexpectedEof => (5, "unclosed token"),
                xml::reader::ErrorKind::Syntax(message) => {
                    if let Some(encoding) = message.strip_prefix("Unsupported encoding: ") {
                        // CPython's PyUnknownEncodingHandler probes all bytes using
                        // the text codec with replacement before libexpat validates
                        // the resulting single-byte map. Preserve codec exceptions
                        // instead of flattening them into an XML syntax error.
                        self.terminal_error_code.store(18, Ordering::SeqCst);
                        let template: Vec<u8> = (0..=u8::MAX).collect();
                        let decoded = match vm.state.codec_registry.decode_text(
                            vm.ctx.new_bytes(template).into(),
                            encoding,
                            Some(vm.ctx.new_utf8_str("replace")),
                            vm,
                        ) {
                            Ok(decoded) => decoded,
                            Err(error) => return Ok(error),
                        };
                        if decoded.as_wtf8().code_points().count() != 256 {
                            return Ok(vm.new_value_error("multi-byte encodings are not supported"));
                        }
                        // xml-rs still cannot consume custom single-byte maps.
                        (18, "unknown encoding")
                    } else if self.document_element_closed.load(Ordering::Relaxed)
                        && (message.starts_with("Unexpected characters outside the root element:")
                            || message.as_ref() == "Unexpected token: <")
                    {
                        (9, "junk after document element")
                    } else if message.starts_with("Unexpected end of stream:") {
                        (3, "no element found")
                    } else if message.starts_with("Unexpected end of stream") {
                        (5, "unclosed token")
                    } else if message.starts_with("Unexpected closing tag:") {
                        (7, "mismatched tag")
                    } else if message.starts_with("Attribute ")
                        && message.ends_with(" is redefined")
                    {
                        (8, "duplicate attribute")
                    } else if message.starts_with("Undefined entity:") {
                        (11, "undefined entity")
                    } else if message.starts_with("Unclosed <![CDATA[") {
                        (20, "unclosed CDATA section")
                    } else if message.ends_with("prefix is unbound") {
                        (27, "unbound prefix")
                    } else {
                        (2, "syntax error")
                    }
                }
                xml::reader::ErrorKind::Io(error)
                    if error.kind() == std::io::ErrorKind::InvalidData =>
                {
                    (4, "not well-formed (invalid token)")
                }
                xml::reader::ErrorKind::Utf8(_) => (4, "not well-formed (invalid token)"),
                _ => (2, "syntax error"),
            };
            self.terminal_error_code.store(code, Ordering::SeqCst);
            let message = format!("{description}: line {line}, column {column}");
            let error =
                vm.new_exception_msg(PyExpatError::class(&vm.ctx).to_owned(), message.into());
            error
                .as_object()
                .set_attr("code", vm.ctx.new_int(code), vm)?;
            error
                .as_object()
                .set_attr("lineno", vm.ctx.new_int(line), vm)?;
            error
                .as_object()
                .set_attr("offset", vm.ctx.new_int(column), vm)?;
            Ok(error)
        }

        /// Drain events already produced by the parser thread (and any
        /// produced while draining), dispatching each to its handler, until
        /// the parser thread reports it is blocked waiting for more input
        /// (`NeedMore`), has finished (`Finished`), or hit a parse error
        /// (`Error`, raised as `ExpatError`). If a handler raises, dispatching stops and
        /// the error propagates after clearing handlers and stopping the
        /// backend, matching libexpat's non-resumable callback abort. Only used by
        /// `Backend::Threaded`.
        #[cfg(not(target_arch = "wasm32"))]
        fn pump(&self, vm: &VirtualMachine, min_pushes: u64) -> PyResult<()> {
            loop {
                let msg = {
                    let guard = self.backend.read();
                    let Some(Backend::Threaded(stream)) = guard.as_ref() else {
                        return Ok(());
                    };
                    let received = stream.rx.lock().unwrap().recv();
                    match received {
                        Ok(msg) => msg,
                        // The parser thread is gone (e.g. it panicked);
                        // nothing more to dispatch.
                        Err(_) => return Ok(()),
                    }
                };
                match msg {
                    ParserMsg::NeedMore(seen) => {
                        if seen >= min_pushes {
                            return Ok(());
                        }
                        // Stale: the parser thread found the buffer empty
                        // and parked *before* the chunk this call just
                        // pushed was visible to it, so it has not consumed
                        // that chunk yet. Returning here would hand control
                        // back to Python having dispatched nothing. The
                        // push already notified the condvar (under the same
                        // mutex the report was sent from, so the wakeup
                        // cannot be lost), so keep draining until the
                        // thread reports on the new data.
                        continue;
                    }
                    ParserMsg::Finished => {
                        self.terminal_error_code.store(36, Ordering::SeqCst);
                        self.finished.store(true, Ordering::SeqCst);
                        self.teardown_backend();
                        return Ok(());
                    }
                    ParserMsg::Error(error) => {
                        self.teardown_backend();
                        return Err(self.parse_error(vm, error)?);
                    }
                    ParserMsg::Event(ev) => {
                        *self.current_line.write() = ev.line;
                        *self.current_column.write() = ev.column;
                        *self.current_byte_index.write() = ev.byte_index;
                        self.dispatch(vm, ev.event, ev.doctype)?;
                    }
                }
            }
        }

        /// `Backend::Sync` counterpart of `pump`: grow the accumulated
        /// buffer with `chunk`, re-parse it from scratch, and dispatch only
        /// the events at or beyond `dispatched_events`. See the module doc
        /// comment for why this is O(total bytes fed so far) per call and
        /// only used where `Backend::Threaded` is unavailable.
        ///
        /// Note `EndDocument` reached while re-parsing an as-yet-incomplete
        /// buffer is *not* proof the document is over: a byte slice reader
        /// reports EOF the instant the currently accumulated bytes happen
        /// to form a well-formed document (e.g. right after a root
        /// element's closing tag), even though XML still permits epilog
        /// content (comments, PIs, whitespace) afterwards, and a later
        /// `Parse()` call may append exactly that. So only `isfinal` --
        /// the caller's actual "no more data is coming" signal -- marks the
        /// parser finished here, mirroring `Backend::Threaded` (whose
        /// blocking `Read` only reports EOF once the caller closes the feed
        /// buffer via `isfinal`, so it never reaches `EndDocument`
        /// prematurely).
        fn feed_sync(&self, vm: &VirtualMachine, chunk: &[u8], isfinal: bool) -> PyResult<()> {
            let (config, mapping, buffer, skip) = {
                let mut guard = self.backend.write();
                let Some(Backend::Sync(sync)) = guard.as_mut() else {
                    // feed_inner only calls feed_sync once the backend has
                    // been initialized to Backend::Sync.
                    return Ok(());
                };
                sync.buffer.extend_from_slice(chunk);
                (
                    sync.config.clone(),
                    sync.mapping.clone(),
                    sync.buffer.clone(),
                    sync.dispatched_events,
                )
            };

            let mut positions = LineTracker::new();
            positions.set_encoding(mapping.as_deref());
            let tracker = Rc::new(RefCell::new(positions));
            let filter = Rc::new(RefCell::new(DoctypeFilterState::new(
                self.parameter_entity_parsing.load(Ordering::Relaxed),
            )));
            let reader = TrackingReader {
                inner: buffer.as_slice(),
                tracker: Rc::clone(&tracker),
            };
            let mut parser = config.create_reader(DoctypeFilterReader::new(
                MappedReader::new(reader, mapping),
                Rc::clone(&filter),
            ));

            let mut index = 0usize;
            let result = loop {
                match parser.next() {
                    // Deliberately *not* counted towards `index`: on a
                    // buffer that is not yet the whole document, a byte
                    // slice `Read` reports EOF (hence `EndDocument`) the
                    // instant the bytes seen so far happen to form a
                    // well-formed document, e.g. right after a root
                    // element's closing tag -- even though XML still
                    // permits epilog content (comments, PIs, whitespace)
                    // afterwards, and a later `Parse()` call may append
                    // exactly that. If this slot were counted, a later call
                    // that reparses a longer buffer would find a *real*
                    // event at this same index (the epilog content) and
                    // wrongly skip it as already dispatched. Real events
                    // never move to an earlier index across reparses (the
                    // bytes producing them are unchanged), so leaving
                    // `EndDocument` uncounted is always safe.
                    Ok(XmlEvent::EndDocument) => break Ok(()),
                    Ok(event) => {
                        // Arm the marker replacements on every reparse, even
                        // when this Doctype event itself is already
                        // dispatched: later references in the grown buffer
                        // still need them.
                        let mut doctype = if let XmlEvent::Doctype { syntax } = &event {
                            let (has_parameter_entity_reference, references) = {
                                let state = filter.borrow();
                                (state.has_parameter_entity_reference, state.reference_scan())
                            };
                            let _ =
                                parser.add_entities(dtd_entity_replacements(syntax, &references));
                            Doctype::from_reader(&parser, &event).map(|mut doctype| {
                                doctype.has_parameter_entity_reference =
                                    has_parameter_entity_reference;
                                doctype
                            })
                        } else {
                            Doctype::from_reader(&parser, &event)
                        };
                        let this_index = index;
                        index += 1;
                        let pos = parser.position();
                        let byte_index = tracker.borrow_mut().byte_index_for(pos);
                        let line = pos.row() as i64 + 1;
                        let column = tracker.borrow().column_for(pos);
                        if let Some(doctype) = &mut doctype {
                            if let Some((region_len, newlines, column_offset)) =
                                filter.borrow().doctype_end
                            {
                                doctype.end_line = line + newlines as i64;
                                doctype.end_column = if newlines > 0 {
                                    column_offset as i64
                                } else {
                                    column + column_offset as i64
                                };
                                doctype.end_byte_index = byte_index + region_len as i64 - 1;
                            } else {
                                doctype.end_line = line;
                                doctype.end_column = column;
                                doctype.end_byte_index = byte_index;
                            }
                        }
                        *self.current_line.write() = line;
                        *self.current_column.write() = column;
                        *self.current_byte_index.write() = byte_index;
                        if this_index < skip {
                            continue;
                        }
                        if let Err(e) = self.dispatch(vm, event, doctype) {
                            // The handler for `this_index` was invoked (it
                            // raised, but it ran), so don't replay it next
                            // call -- mirrors `Backend::Threaded`, where an
                            // event already popped off the channel is gone
                            // for good.
                            index = this_index + 1;
                            break Err(e);
                        }
                    }
                    // A non-final buffer can end in the middle of a token;
                    // defer only that incomplete-input error until more data
                    // arrives. Malformed complete input must still fail.
                    Err(error) if !isfinal && is_incomplete(&error) => break Ok(()),
                    Err(error) => break Err(self.parse_error(vm, error)?),
                }
            };

            {
                let mut guard = self.backend.write();
                if let Some(Backend::Sync(sync)) = guard.as_mut() {
                    sync.dispatched_events = index.max(skip);
                }
            }
            if isfinal {
                // Remember successful completion separately from errors;
                // both close this backend, but only success means the parser
                // should report XML_ERROR_FINISHED on a later call.
                if result.is_ok() {
                    self.terminal_error_code.store(36, Ordering::SeqCst);
                }
                self.finished.store(true, Ordering::SeqCst);
                self.teardown_backend();
            }
            result
        }

        fn check_parse_state(&self, vm: &VirtualMachine) -> PyResult<()> {
            let code = self.terminal_error_code.load(Ordering::SeqCst);
            if code != 0 {
                let (_, description) = super::_errors::ERRORS[code as usize - 1];
                return Err(self.handler_error(vm, code, description)?);
            }
            Ok(())
        }

        /// Feed another chunk of the document to the (possibly newly
        /// created) backend and dispatch whatever events that unblocks.
        /// `Parse()` and `ParseFile()` may each be called several times
        /// with successive chunks of one logical document (e.g.
        /// `xml.etree.ElementTree` reads and feeds a file 64KB at a time);
        /// see the module doc comment for how each backend stays consistent
        /// across those calls.
        fn feed(
            &self,
            vm: &VirtualMachine,
            chunk: &[u8],
            isfinal: bool,
            unicode_input: bool,
        ) -> PyResult<()> {
            if self.busy.swap(true, Ordering::SeqCst) {
                // Reentrant call, e.g. a handler calling Parse() on the same
                // parser. Draining our own channel (Threaded) or re-entering
                // feed_sync (Sync) from within itself would deadlock or
                // corrupt state, so reject it instead, mirroring CPython.
                return Err(vm.new_runtime_error("Parse() called before Parse() returned"));
            }
            let result = self
                .feed_inner(vm, chunk, isfinal, unicode_input)
                .and_then(|()| self.flush_character_buffer(vm));
            self.busy.store(false, Ordering::SeqCst);
            result
        }

        /// Resolve the encoding before starting xml-rs. Non-native encodings
        /// need a byte map because xml-rs has no unknown-encoding callback.
        fn resolve_input_encoding(
            &self,
            vm: &VirtualMachine,
            unicode_input: bool,
        ) -> PyResult<Option<alloc::sync::Arc<SingleByteEncoding>>> {
            if unicode_input {
                return Ok(None);
            }

            let mut preamble = None;
            let encoding = if let Some(encoding) = &self.encoding {
                encoding.clone()
            } else {
                let declaration = self.declaration.read();
                let layout = PreambleLayout::detect(&declaration.bytes);
                let header = layout.decode(&declaration.bytes);
                let Some(encoding) = header
                    .strip_prefix("<?xml")
                    .and_then(|text| declaration_value(text, "encoding"))
                else {
                    return Ok(None);
                };
                let name_offset = encoding.as_ptr() as usize - header.as_ptr() as usize;
                let encoding = encoding.to_owned();
                preamble = Some((declaration.bytes.len(), header, layout, name_offset));
                encoding
            };
            if native_encoding(&encoding).is_some() {
                return Ok(None);
            }

            if let Some((_, header, layout, name_offset)) = &preamble {
                // A malformed declaration must fail before codec lookup.
                // This reader validates only the already complete header.
                if !encoding
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphabetic)
                    || !encoding
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
                {
                    self.terminal_error_code.store(30, Ordering::SeqCst);
                    return Err(self.handler_error(vm, 30, "XML declaration not well-formed")?);
                }
                let mut validation = xml::ParserConfig::new()
                    .override_encoding(Some(xml::Encoding::Utf8))
                    .ignore_invalid_encoding_declarations(true)
                    .create_reader(header.as_bytes());
                let event = match validation.next() {
                    Ok(event) => event,
                    Err(error) => return Err(self.parse_error(vm, error)?),
                };
                *self.current_byte_index.write() = layout.bom_len as i64;
                *self.current_line.write() = 1;
                *self.current_column.write() = i64::from(layout.bom_len > 0);
                if let Err(error) = self.dispatch(vm, event, None) {
                    self.terminal_error_code.store(18, Ordering::SeqCst);
                    return Err(error);
                }
                let prefix = &header[..*name_offset];
                *self.current_byte_index.write() = layout.byte_index(prefix) as i64;
                let (mut line, mut column, mut previous_cr) =
                    (1, i64::from(layout.bom_len > 0), false);
                for character in prefix.chars() {
                    if character == '\r' || (character == '\n' && !previous_cr) {
                        line += 1;
                        column = 0;
                    } else if character != '\n' {
                        column += 1;
                    }
                    previous_cr = character == '\r';
                }
                *self.current_line.write() = line;
                *self.current_column.write() = column;
            }
            match self.encoding_map(&encoding, vm) {
                Ok(mut map) => {
                    if let Some((raw_len, header, layout, _)) = preamble {
                        alloc::sync::Arc::get_mut(&mut map)
                            .unwrap()
                            .set_preamble(raw_len, &header, layout);
                    }
                    Ok(Some(map))
                }
                Err(error) => {
                    self.terminal_error_code.store(18, Ordering::SeqCst);
                    Err(error)
                }
            }
        }

        fn feed_inner(
            &self,
            vm: &VirtualMachine,
            chunk: &[u8],
            isfinal: bool,
            unicode_input: bool,
        ) -> PyResult<()> {
            if let Some(entity) = &self.external_entity {
                // xml-rs only parses complete documents. In particular, an
                // external DTD is not a document, and a general external
                // entity can contain multiple top-level nodes and uses the
                // namespace/entity context supplied by the parent. Keep
                // construction and inherited configuration available, but
                // never silently treat those inputs as ordinary documents.
                let kind = if entity.context.is_none() {
                    "external DTD"
                } else {
                    "external entity fragment"
                };
                let encoding = if entity.encoding.is_some() {
                    " with an explicit encoding"
                } else {
                    ""
                };
                return Err(vm.new_not_implemented_error(format!(
                    "{kind} parsing{encoding} is not supported by the xml-rs backend"
                )));
            }
            self.started.store(true, Ordering::Relaxed);
            self.check_parse_state(vm)?;
            self.declaration.write().record(chunk);
            if self.finished.load(Ordering::SeqCst) {
                return Ok(());
            }
            let mut input = Cow::Borrowed(chunk);
            if self.backend.read().is_none() {
                let unicode_input = *self.input_unicode.write().get_or_insert(unicode_input);
                // Retain a split declaration until its encoding can be resolved.
                // For documents without a declaration, the prefix detector stops
                // after enough bytes to distinguish it (including UTF-16).
                let mut initial = self.initial_bytes.write();
                if !initial.is_empty() {
                    initial.extend_from_slice(chunk);
                    input = Cow::Owned(core::mem::take(&mut *initial));
                }
                if !unicode_input
                    && self.encoding.is_none()
                    && !self.declaration.read().complete
                    && !isfinal
                {
                    initial.extend_from_slice(&input);
                    return Ok(());
                }
                // Drop every parser lock before invoking a user-registered codec.
                drop(initial);
                let mapping = self.resolve_input_encoding(vm, unicode_input)?;
                let sniffed = match input.as_ref() {
                    [0, _, ..] => Some(xml::Encoding::Utf16Be),
                    [_, 0, ..] => Some(xml::Encoding::Utf16Le),
                    _ => None,
                };
                let config = self.create_config(unicode_input, sniffed);
                let config = if mapping.is_some() {
                    config
                        .override_encoding(Some(xml::Encoding::Utf8))
                        .ignore_invalid_encoding_declarations(true)
                } else {
                    config
                };
                *self.backend.write() = Some(Backend::new(
                    config,
                    mapping,
                    self.parameter_entity_parsing.load(Ordering::Relaxed),
                ));
            }
            let chunk = input.as_ref();
            #[cfg(not(target_arch = "wasm32"))]
            {
                let is_threaded = matches!(*self.backend.read(), Some(Backend::Threaded(_)));
                if is_threaded {
                    if post_fork_child() {
                        // This parser's `Backend::Threaded` was created
                        // before a fork this process has since undergone
                        // (a brand new parser created *after* the fork
                        // would have gone through `Backend::new` ->
                        // `ParserStream::try_spawn`, which itself refuses
                        // to spawn once `post_fork_child()` and falls back
                        // to `Backend::Sync` instead of ever reaching this
                        // branch). See the module doc comment: its
                        // `FeedBuffer` mutex/condvar may look held by a
                        // thread that no longer exists in this process, so
                        // touching it (even just to push more data) is
                        // unsafe. Tear it down the same safe way `Drop`
                        // does (see `ParserStream::drop`) and fail this
                        // call clearly instead, mirroring how libexpat
                        // itself has no notion of surviving a fork
                        // mid-parse.
                        self.teardown_backend();
                        self.finished.store(true, Ordering::SeqCst);
                        return Err(vm.new_exception_msg(
                            PyExpatError::class(&vm.ctx).to_owned(),
                            "cannot continue parsing across a fork()".to_owned().into(),
                        ));
                    }
                    let pushes = {
                        let guard = self.backend.read();
                        match guard.as_ref() {
                            Some(Backend::Threaded(stream)) => stream.buf.push(chunk, isfinal),
                            _ => return Ok(()),
                        }
                    };
                    return self.pump(vm, pushes);
                }
            }
            self.feed_sync(vm, chunk, isfinal)
        }

        #[pymethod(name = "Parse")]
        fn parse(
            zelf: &Py<Self>,
            ParseArgs { data, isfinal }: ParseArgs,
            vm: &VirtualMachine,
        ) -> PyResult<i32> {
            // Clinic evaluates isfinal before the implementation acquires the buffer.
            let data = ArgStrOrBytesLike::try_from_object(vm, data)?;
            let bytes = data.borrow_bytes().to_vec();
            zelf.feed(
                vm,
                &bytes,
                isfinal.into_bool(),
                matches!(data, ArgStrOrBytesLike::Str(_)),
            )?;
            Ok(1)
        }

        #[pymethod(name = "ParseFile")]
        fn parse_file(zelf: &Py<Self>, file: PyObjectRef, vm: &VirtualMachine) -> PyResult<i32> {
            let read = vm
                .get_attribute_opt(&file, "read")?
                .ok_or_else(|| vm.new_type_error("argument must have 'read' attribute"))?;
            // CPython's ParseFile reads fixed-size blocks until an empty read.
            const READ_SIZE: usize = 2048;
            let size = vm.ctx.new_int(READ_SIZE);
            let mut buffer = [0; READ_SIZE];
            loop {
                zelf.check_parse_state(vm)?;
                let len = {
                    let result = read.call((size.clone(),), vm)?;
                    let borrowed;
                    let bytes = if let Some(bytes) = result.downcast_ref::<PyBytes>() {
                        bytes.as_bytes()
                    } else if let Some(array) = result.downcast_ref::<PyByteArray>() {
                        borrowed = array.borrow_buf();
                        &borrowed
                    } else {
                        return Err(vm.new_type_error(format!(
                            "read() did not return a bytes object (type={})",
                            result.class().name()
                        )));
                    };
                    let len = bytes.len();
                    let chunk = buffer.get_mut(..len).ok_or_else(|| {
                        vm.new_value_error(format!(
                            "read() returned too much data: {READ_SIZE} bytes requested, {len} returned"
                        ))
                    })?;
                    chunk.copy_from_slice(bytes);
                    len
                };
                // Release the file result and any bytearray borrow before callbacks.
                let eof = len == 0;
                zelf.feed(vm, &buffer[..len], eof, false)?;
                if eof {
                    return Ok(1);
                }
            }
        }
    }

    #[derive(FromArgs)]
    struct UseForeignDtdArgs {
        #[pyarg(positional, default = ArgIntoBool::TRUE)]
        flag: ArgIntoBool,
    }

    #[derive(FromArgs)]
    struct ParseArgs {
        #[pyarg(positional)]
        data: PyObjectRef,
        #[pyarg(positional, default = ArgIntoBool::FALSE)]
        isfinal: ArgIntoBool,
    }

    #[derive(FromArgs)]
    struct ParserCreateArgs {
        #[pyarg(any, optional)]
        encoding: Option<PyObjectRef>,
        #[pyarg(any, optional)]
        namespace_separator: Option<PyObjectRef>,
        #[pyarg(any, optional)]
        intern: OptionalOption<PyObjectRef>,
    }

    fn parser_create_string_arg(
        value: Option<PyObjectRef>,
        name: &str,
        vm: &VirtualMachine,
    ) -> PyResult<Option<PyUtf8StrRef>> {
        let Some(value) = value else {
            return Ok(None);
        };
        let text = value.downcast::<PyStr>().map_err(|value| {
            let actual = {
                let actual = value.class().slot_name();
                let mut end = actual.len().min(50);
                while !actual.is_char_boundary(end) {
                    end -= 1;
                }
                actual[..end].to_owned()
            };
            vm.new_type_error(format!(
                "ParserCreate() argument '{name}' must be str or None, not {actual}"
            ))
        })?;
        let text = text.try_into_utf8(vm)?;
        if text.as_str().contains('\0') {
            return Err(vm.new_value_error("embedded null character"));
        }
        Ok(Some(text))
    }

    #[pyfunction(name = "ParserCreate")]
    fn parser_create(
        args: ParserCreateArgs,
        vm: &VirtualMachine,
    ) -> PyResult<PyExpatLikeXmlParserRef> {
        // Clinic converts both strings before the implementation validates
        // the separator and the intern dictionary.
        let encoding = parser_create_string_arg(args.encoding, "encoding", vm)?;
        let ns_sep = parser_create_string_arg(args.namespace_separator, "namespace_separator", vm)?;
        if ns_sep.as_ref().is_some_and(|sep| sep.as_str().len() > 1) {
            return Err(vm.new_value_error(
                "namespace_separator must be at most one character, omitted, or None",
            ));
        }
        if let OptionalArg::Present(Some(ref intern)) = args.intern
            && intern
                .downcast_ref::<crate::vm::builtins::PyDict>()
                .is_none()
        {
            return Err(vm.new_type_error("intern must be a dictionary"));
        }

        Ok(PyExpatLikeXmlParser::new(
            encoding.map(|encoding| encoding.as_str().to_owned()),
            ns_sep.map(|sep| sep.as_str().to_owned()),
            args.intern,
            None,
            None,
            vm,
        ))
    }

    // TODO: Tie this exception to the module's state.
    #[pyattr]
    #[pyattr(name = "error")]
    #[pyexception(name = "ExpatError", module = "xml.parsers.expat", base = PyException)]
    #[derive(Debug)]
    #[repr(transparent)]
    pub(super) struct PyExpatError(PyException);

    #[pyexception]
    impl PyExpatError {}
}

#[pymodule(name = "model")]
mod _model {}

#[pymodule(name = "pyexpat.errors")]
mod _errors {
    use crate::vm::{Py, PyResult, VirtualMachine, builtins::PyModule, extend_module};

    // CPython 3.15 Modules/pyexpat.c error_info_of; code zero has no message.
    pub(super) const ERRORS: &[(&str, &str)] = &[
        ("XML_ERROR_NO_MEMORY", "out of memory"),
        ("XML_ERROR_SYNTAX", "syntax error"),
        ("XML_ERROR_NO_ELEMENTS", "no element found"),
        ("XML_ERROR_INVALID_TOKEN", "not well-formed (invalid token)"),
        ("XML_ERROR_UNCLOSED_TOKEN", "unclosed token"),
        ("XML_ERROR_PARTIAL_CHAR", "partial character"),
        ("XML_ERROR_TAG_MISMATCH", "mismatched tag"),
        ("XML_ERROR_DUPLICATE_ATTRIBUTE", "duplicate attribute"),
        (
            "XML_ERROR_JUNK_AFTER_DOC_ELEMENT",
            "junk after document element",
        ),
        (
            "XML_ERROR_PARAM_ENTITY_REF",
            "illegal parameter entity reference",
        ),
        ("XML_ERROR_UNDEFINED_ENTITY", "undefined entity"),
        (
            "XML_ERROR_RECURSIVE_ENTITY_REF",
            "recursive entity reference",
        ),
        ("XML_ERROR_ASYNC_ENTITY", "asynchronous entity"),
        (
            "XML_ERROR_BAD_CHAR_REF",
            "reference to invalid character number",
        ),
        ("XML_ERROR_BINARY_ENTITY_REF", "reference to binary entity"),
        (
            "XML_ERROR_ATTRIBUTE_EXTERNAL_ENTITY_REF",
            "reference to external entity in attribute",
        ),
        (
            "XML_ERROR_MISPLACED_XML_PI",
            "XML or text declaration not at start of entity",
        ),
        ("XML_ERROR_UNKNOWN_ENCODING", "unknown encoding"),
        (
            "XML_ERROR_INCORRECT_ENCODING",
            "encoding specified in XML declaration is incorrect",
        ),
        ("XML_ERROR_UNCLOSED_CDATA_SECTION", "unclosed CDATA section"),
        (
            "XML_ERROR_EXTERNAL_ENTITY_HANDLING",
            "error in processing external entity reference",
        ),
        ("XML_ERROR_NOT_STANDALONE", "document is not standalone"),
        (
            "XML_ERROR_UNEXPECTED_STATE",
            "unexpected parser state - please send a bug report",
        ),
        (
            "XML_ERROR_ENTITY_DECLARED_IN_PE",
            "entity declared in parameter entity",
        ),
        (
            "XML_ERROR_FEATURE_REQUIRES_XML_DTD",
            "requested feature requires XML_DTD support in Expat",
        ),
        (
            "XML_ERROR_CANT_CHANGE_FEATURE_ONCE_PARSING",
            "cannot change setting once parsing has begun",
        ),
        ("XML_ERROR_UNBOUND_PREFIX", "unbound prefix"),
        ("XML_ERROR_UNDECLARING_PREFIX", "must not undeclare prefix"),
        (
            "XML_ERROR_INCOMPLETE_PE",
            "incomplete markup in parameter entity",
        ),
        ("XML_ERROR_XML_DECL", "XML declaration not well-formed"),
        ("XML_ERROR_TEXT_DECL", "text declaration not well-formed"),
        ("XML_ERROR_PUBLICID", "illegal character(s) in public id"),
        ("XML_ERROR_SUSPENDED", "parser suspended"),
        ("XML_ERROR_NOT_SUSPENDED", "parser not suspended"),
        ("XML_ERROR_ABORTED", "parsing aborted"),
        ("XML_ERROR_FINISHED", "parsing finished"),
        (
            "XML_ERROR_SUSPEND_PE",
            "cannot suspend in external parameter entity",
        ),
        (
            "XML_ERROR_RESERVED_PREFIX_XML",
            "reserved prefix (xml) must not be undeclared or bound to another namespace name",
        ),
        (
            "XML_ERROR_RESERVED_PREFIX_XMLNS",
            "reserved prefix (xmlns) must not be declared or undeclared",
        ),
        (
            "XML_ERROR_RESERVED_NAMESPACE_URI",
            "prefix must not be bound to one of the reserved namespace names",
        ),
        ("XML_ERROR_INVALID_ARGUMENT", "invalid argument"),
        (
            "XML_ERROR_NO_BUFFER",
            "a successful prior call to function XML_GetBuffer is required",
        ),
        (
            "XML_ERROR_AMPLIFICATION_LIMIT_BREACH",
            "limit on input amplification factor (from DTD and entities) breached",
        ),
        ("XML_ERROR_NOT_STARTED", "parser not started"),
    ];

    pub(crate) fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        __module_exec(vm, module);
        let codes = vm.ctx.new_dict();
        let messages = vm.ctx.new_dict();
        for (index, &(name, message)) in ERRORS.iter().enumerate() {
            let code = vm.ctx.new_int(index + 1);
            module.set_attr(name, vm.ctx.new_str(message), vm)?;
            codes.set_item(message, code.into(), vm)?;
            messages.set_item(&(index + 1), vm.ctx.new_str(message).into(), vm)?;
        }
        extend_module!(vm, module, {
            "__doc__" => vm.ctx.new_str("Constants used to describe error conditions."),
            "codes" => codes,
            "messages" => messages,
        });
        Ok(())
    }
}
