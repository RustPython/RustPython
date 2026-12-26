//! Lazy loading of the Unicode name database used by the codecs.
// spell-checker:ignore ucnhash

use core::sync::atomic::Ordering;

use crate::{PyRef, PyResult, VirtualMachine, builtins::PyCapsule};

const CAPSULE_NAME: &core::ffi::CStr = c"unicodedata._ucnhash_CAPI";

// The capsule pointer identifies the bundled name database and is never
// dereferenced.
static NAME_DATABASE: u8 = 0;

impl VirtualMachine {
    /// Create the native module's private Unicode-name capsule.
    pub fn new_unicode_name_capsule(&self) -> PyRef<PyCapsule> {
        self.ctx.new_capsule(
            core::ptr::from_ref(&NAME_DATABASE).cast_mut().cast(),
            Some(CAPSULE_NAME),
            None,
        )
    }

    pub(crate) fn load_unicode_names(&self) -> PyResult<()> {
        if self.state.unicode_names_loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        // Do not hold an initialization lock across import: import can reenter
        // the interpreter. Failed imports must not poison the successful cache.
        let module = self.import("unicodedata", 0).map_err(|_| {
            self.new_exception_msg(
                self.ctx.exceptions.import_error.to_owned(),
                "PyCapsule_Import could not import module \"unicodedata\"".into(),
            )
        })?;
        let object = module.get_attr("_ucnhash_CAPI", self)?;
        let valid = object
            .downcast_ref_if_exact::<PyCapsule>(self)
            .is_some_and(|capsule| {
                capsule.name() == Some(CAPSULE_NAME)
                    && core::ptr::eq(
                        capsule.pointer(),
                        core::ptr::from_ref(&NAME_DATABASE).cast_mut().cast(),
                    )
            });
        if !valid {
            return Err(self.new_attribute_error(
                "PyCapsule_Import \"unicodedata._ucnhash_CAPI\" is not valid",
            ));
        }
        self.state
            .unicode_names_loaded
            .store(true, Ordering::Release);
        Ok(())
    }
}

#[cfg(feature = "parser")]
mod parser {
    use super::VirtualMachine;
    use core::{cell::OnceCell, fmt};
    use ruff_python_ast::AnyStringFlags;
    use ruff_python_parser::{
        ParseError, ParseRuntime, UnicodeNameProvider, UnicodeNameProviderUnavailable,
    };
    use ruff_text_size::TextRange;

    #[cfg(feature = "rustpython-compiler")]
    use crate::{Py, PyObject, builtins::PyStr, vm::VmCompileError};
    #[cfg(feature = "rustpython-compiler")]
    use core::cell::{Cell, RefCell};
    #[cfg(feature = "rustpython-compiler")]
    use ruff_python_parser::ParseErrorType;

    #[cfg(feature = "rustpython-compiler")]
    struct LiteralEscapeWarnings<'a> {
        source: &'a str,
        filename: &'a str,
        original_filename: Option<&'a Py<PyStr>>,
        module: Option<&'a PyObject>,
        implicit_final_newline: bool,
        emitted: RefCell<alloc::collections::BTreeSet<usize>>,
        escalated: &'a Cell<Option<VmCompileError>>,
    }

    pub(crate) struct ParserUnicodeNames<'a> {
        vm: &'a VirtualMachine,
        loaded: OnceCell<Result<(), UnicodeNameProviderUnavailable>>,
        #[cfg(feature = "rustpython-compiler")]
        escape_warnings: Option<LiteralEscapeWarnings<'a>>,
    }

    impl<'a> ParserUnicodeNames<'a> {
        pub(crate) const fn new(vm: &'a VirtualMachine) -> Self {
            Self {
                vm,
                loaded: OnceCell::new(),
                #[cfg(feature = "rustpython-compiler")]
                escape_warnings: None,
            }
        }

        #[cfg(feature = "rustpython-compiler")]
        pub(crate) fn with_escape_warnings(
            mut self,
            source: &'a str,
            filename: &'a str,
            original_filename: Option<&'a Py<PyStr>>,
            module: Option<&'a PyObject>,
            implicit_final_newline: bool,
            escalated: &'a Cell<Option<VmCompileError>>,
        ) -> Self {
            self.escape_warnings = Some(LiteralEscapeWarnings {
                source,
                filename,
                original_filename,
                module,
                implicit_final_newline,
                emitted: RefCell::new(alloc::collections::BTreeSet::new()),
                escalated,
            });
            self
        }
    }

    impl fmt::Debug for ParserUnicodeNames<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("ParserUnicodeNames").finish_non_exhaustive()
        }
    }

    impl UnicodeNameProvider for ParserUnicodeNames<'_> {
        fn prepare(&self) -> Result<(), UnicodeNameProviderUnavailable> {
            *self.loaded.get_or_init(|| {
                self.vm
                    .load_unicode_names()
                    .map_err(|_| UnicodeNameProviderUnavailable)
            })
        }

        fn lookup(&self, name: &[u8]) -> Option<u32> {
            rustpython_unicode::lookup_character(core::str::from_utf8(name).ok()?).map(u32::from)
        }
    }

    impl ParseRuntime for ParserUnicodeNames<'_> {
        fn literal_decoded(
            &self,
            _source: &str,
            flags: AnyStringFlags,
            range: TextRange,
        ) -> Result<(), ParseError> {
            #[cfg(feature = "rustpython-compiler")]
            if let Some(ctx) = &self.escape_warnings {
                return match self.vm.warn_decoded_string_literal(
                    ctx.source,
                    flags,
                    range,
                    ctx.filename,
                    ctx.original_filename,
                    ctx.module,
                    ctx.implicit_final_newline,
                    &ctx.emitted,
                ) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        ctx.escalated.set(Some(error));
                        Err(ParseError {
                            error: ParseErrorType::OtherError(String::new()),
                            location: range,
                        })
                    }
                };
            }
            #[cfg(not(feature = "rustpython-compiler"))]
            let _ = (flags, range);
            Ok(())
        }
    }
}

#[cfg(feature = "parser")]
pub(crate) use parser::ParserUnicodeNames;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Interpreter;

    #[test]
    fn missing_unicodedata_is_an_error() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let modules = vm.sys_module.get_attr("modules", vm).unwrap();
            modules.set_item("unicodedata", vm.ctx.none(), vm).unwrap();
            assert!(vm.load_unicode_names().is_err());
        });
    }

    #[test]
    fn foreign_pointer_is_rejected_and_not_cached() {
        static FOREIGN: u8 = 0;
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let modules = vm.sys_module.get_attr("modules", vm).unwrap();
            let dict = vm.ctx.new_dict();
            let capsule = vm.ctx.new_capsule(
                core::ptr::from_ref(&FOREIGN).cast_mut().cast(),
                Some(CAPSULE_NAME),
                None,
            );
            dict.set_item("_ucnhash_CAPI", capsule.into(), vm).unwrap();
            let module = vm.new_module("unicodedata", dict, None);
            modules.set_item("unicodedata", module.into(), vm).unwrap();
            assert!(vm.load_unicode_names().is_err());

            let dict = vm.ctx.new_dict();
            dict.set_item("_ucnhash_CAPI", vm.new_unicode_name_capsule().into(), vm)
                .unwrap();
            let module = vm.new_module("unicodedata", dict, None);
            modules.set_item("unicodedata", module.into(), vm).unwrap();
            assert!(vm.load_unicode_names().is_ok());
        });
    }

    #[test]
    fn successful_load_is_cached_after_module_removal() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let modules = vm.sys_module.get_attr("modules", vm).unwrap();
            let dict = vm.ctx.new_dict();
            dict.set_item("_ucnhash_CAPI", vm.new_unicode_name_capsule().into(), vm)
                .unwrap();
            let module = vm.new_module("unicodedata", dict, None);
            modules.set_item("unicodedata", module.into(), vm).unwrap();
            assert!(vm.load_unicode_names().is_ok());
            modules.del_item("unicodedata", vm).unwrap();
            assert!(vm.load_unicode_names().is_ok());
        });
    }

    #[test]
    fn cache_is_interpreter_local() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let modules = vm.sys_module.get_attr("modules", vm).unwrap();
            let dict = vm.ctx.new_dict();
            dict.set_item("_ucnhash_CAPI", vm.new_unicode_name_capsule().into(), vm)
                .unwrap();
            let module = vm.new_module("unicodedata", dict, None);
            modules.set_item("unicodedata", module.into(), vm).unwrap();
            assert!(vm.load_unicode_names().is_ok());
        });
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let modules = vm.sys_module.get_attr("modules", vm).unwrap();
            modules.set_item("unicodedata", vm.ctx.none(), vm).unwrap();
            assert!(vm.load_unicode_names().is_err());
        });
    }
}
