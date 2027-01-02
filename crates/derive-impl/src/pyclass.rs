use super::Diagnostic;
use crate::item::ItemLike;
use crate::metadata::{AttributeDoc, NestedMeta, PunctuatedNestedMeta, nested_meta};
use crate::util::{
    ALL_ALLOWED_NAMES, ClassItemMeta, ContentItem, ContentItemInner, ErrorVec, ExceptionItemMeta,
    ItemMeta, ItemMetaInner, ItemNursery, SimpleItemMeta, internal_doc_tokens, item_attr_name,
    pyclass_ident_and_attrs, pyexception_ident_and_attrs,
};
use core::str::FromStr;
use indexmap::IndexMap;
use proc_macro2::{Delimiter, Group, Span, TokenStream, TokenTree};
use quote::{ToTokens, quote, quote_spanned};
use std::collections::{HashMap, HashSet};
use syn::Meta;
use syn::{Attribute, Ident, Item, Result, parse_quote, spanned::Spanned};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum AttrName {
    Method,
    ClassMethod,
    StaticMethod,
    GetSet,
    Slot,
    Attr,
    ExtendClass,
    Member,
}

impl core::fmt::Display for AttrName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = match self {
            Self::Method => "pymethod",
            Self::ClassMethod => "pyclassmethod",
            Self::StaticMethod => "pystaticmethod",
            Self::GetSet => "pygetset",
            Self::Slot => "pyslot",
            Self::Attr => "pyattr",
            Self::ExtendClass => "extend_class",
            Self::Member => "pymember",
        };
        s.fmt(f)
    }
}

impl FromStr for AttrName {
    type Err = String;

    fn from_str(s: &str) -> core::result::Result<Self, Self::Err> {
        Ok(match s {
            "pymethod" => Self::Method,
            "pyclassmethod" => Self::ClassMethod,
            "pystaticmethod" => Self::StaticMethod,
            "pygetset" => Self::GetSet,
            "pyslot" => Self::Slot,
            "pyattr" => Self::Attr,
            "extend_class" => Self::ExtendClass,
            "pymember" => Self::Member,
            s => {
                return Err(s.to_owned());
            }
        })
    }
}

#[derive(Default)]
struct ImplContext {
    is_trait: bool,
    typed_init_payload: Option<Ident>,
    init_signatures: Vec<TokenStream>,
    attribute_items: ItemNursery,
    method_items: MethodNursery,
    getset_items: GetSetNursery,
    extend_slots_items: ItemNursery,
    string_slot_docs: Vec<TokenStream>,
    class_extensions: Vec<TokenStream>,
    errors: Vec<syn::Error>,
    /// Set when the impl has no generic parameters, so `Self` in argument
    /// types can be replaced before it appears in a nested const.
    self_ty_subst: Option<syn::Type>,
    /// Set when `self` in this impl is the payload rather than the object:
    /// an impl for `T` rather than `Py<T>` or `PyRef<T>`, or a trait.
    self_is_payload: bool,
}

impl ImplContext {
    // A slot without an explicit comment still shadows a prior trait's slot.
    // Keep that distinct from a trait which does not provide the slot at all.
    fn add_string_slot_doc(&mut self, name: &str, attrs: &[Attribute], cfgs: &[Attribute]) {
        let doc = attrs.doc().filter(|doc| !doc.is_empty());
        let doc = match doc {
            Some(doc) => quote!(Some(concat!(#name, "($self, /)\n--\n\n", #doc))),
            None => quote!(None),
        };
        self.string_slot_docs.push(quote! {
            #(#cfgs)* #name => Some(#doc),
        });
    }
}

fn extract_items_into_context<'a, Item>(
    context: &mut ImplContext,
    items: impl Iterator<Item = &'a mut Item>,
) where
    Item: ItemLike + ToTokens + 'a,
{
    for item in items {
        let r = item.try_split_attr_mut(|attrs, item| {
            let (py_items, cfgs) = attrs_to_content_items(attrs, impl_item_new::<Item>)?;
            for py_item in py_items.iter().rev() {
                let r = py_item.gen_impl_item(ImplItemArgs::<Item> {
                    item,
                    attrs,
                    context,
                    cfgs: cfgs.as_slice(),
                });
                context.errors.ok_or_push(r);
            }
            Ok(())
        });
        context.errors.ok_or_push(r);
    }
    context.errors.ok_or_push(context.method_items.validate());
    context.errors.ok_or_push(context.getset_items.validate());
}

pub(crate) fn impl_pyclass_impl(attr: PunctuatedNestedMeta, item: Item) -> Result<TokenStream> {
    let mut context = ImplContext::default();
    let mut tokens = match item {
        Item::Impl(mut imp) => {
            if imp.generics.params.is_empty() {
                context.self_ty_subst = Some((*imp.self_ty).clone());
                context.getset_items.class_ty = context.self_ty_subst.clone();
            }
            context.self_is_payload = !matches!(
                imp.self_ty.as_ref(),
                syn::Type::Path(syn::TypePath { path, .. })
                    if path.segments.last().is_some_and(|segment| {
                        segment.ident == "Py" || segment.ident == "PyRef"
                    })
            );

            let attr_nonempty = !attr.is_empty();
            let (impl_ty, payload_guess, wrapped) = match imp.self_ty.as_ref() {
                syn::Type::Path(syn::TypePath {
                    path: syn::Path { segments, .. },
                    ..
                }) if segments.len() == 1 => {
                    let segment = &segments[0];
                    let payload_ty = if segment.ident == "Py" || segment.ident == "PyRef" {
                        match &segment.arguments {
                            syn::PathArguments::AngleBracketed(
                                syn::AngleBracketedGenericArguments { args, .. },
                            ) if args.len() == 1 => {
                                let arg = &args[0];
                                match arg {
                                    syn::GenericArgument::Type(syn::Type::Path(
                                        syn::TypePath {
                                            path: syn::Path { segments, .. },
                                            ..
                                        },
                                    )) if segments.len() == 1 => segments[0].ident.clone(),
                                    _ => {
                                        return Err(syn::Error::new_spanned(
                                            segment,
                                            "Py{Ref}<T> is expected but Py{Ref}<?> is found",
                                        ));
                                    }
                                }
                            }
                            _ => {
                                return Err(syn::Error::new_spanned(
                                    segment,
                                    "Py{Ref}<T> is expected but Py{Ref}? is found",
                                ));
                            }
                        }
                    } else {
                        if !matches!(segment.arguments, syn::PathArguments::None) {
                            return Err(syn::Error::new_spanned(
                                segment,
                                "PyImpl can only be implemented for Py{Ref}<T> or T",
                            ));
                        }
                        segment.ident.clone()
                    };
                    let wrapped = segment.ident == "Py" || segment.ident == "PyRef";
                    (segment.ident.clone(), payload_ty, wrapped)
                }
                _ => {
                    return Err(syn::Error::new_spanned(
                        imp.self_ty,
                        "PyImpl can only be implemented for Py{Ref}<T> or T",
                    ));
                }
            };

            let ExtractedImplAttrs {
                payload: attr_payload,
                flags,
                with_impl,
                with_method_defs,
                with_slots,
                with_string_slot_docs,
                itemsize,
                sig_constructor,
                sig_structseq,
                instance_text_signature,
            } = extract_impl_attrs(attr, &impl_ty)?;
            let payload_ty = attr_payload.unwrap_or(payload_guess);
            // A bare wrapped impl contributes methods, not class metadata.
            let is_main_impl = !wrapped || attr_nonempty;
            if is_main_impl && imp.generics.params.is_empty() && impl_ty != "PyRef" {
                context.typed_init_payload = Some(payload_ty.clone());
            }
            if instance_text_signature {
                imp.items.push(instance_signature_getset(&payload_ty));
            }
            extract_items_into_context(&mut context, imp.items.iter_mut());
            let init_signatures = &context.init_signatures;
            if !init_signatures.is_empty() {
                imp.items.push(parse_quote! {
                    const __INIT_SIGNATURE: (Option<&'static [::rustpython_vm::function::Param]>, Option<&'static str>) = {
                        let signatures: &[(Option<&[::rustpython_vm::function::Param]>, Option<&str>)] =
                            &[#(#init_signatures)*];
                        match signatures {
                            [] => (None, None),
                            [signature] => *signature,
                            _ => panic!("more than one direct __init__ signature is enabled"),
                        }
                    };
                });
            }
            let method_def = &context.method_items;
            let getset_impl = &context.getset_items;
            let extend_impl = context.attribute_items.validate()?;
            let slots_impl = context.extend_slots_items.validate()?;
            let class_extensions = &context.class_extensions;
            let string_slot_docs = &context.string_slot_docs;
            let has_user_extend_slots = imp
                .items
                .iter()
                .any(|item| matches!(item, syn::ImplItem::Fn(f) if f.sig.ident == "extend_slots"));
            let call_user_extend_slots = if has_user_extend_slots {
                quote! {
                    Self::extend_slots(slots);
                }
            } else {
                quote! {}
            };

            let extra_methods = [
                parse_quote! {
                    fn __string_slot_doc(name: &str) -> Option<Option<&'static str>> {
                        match name {
                            #(#string_slot_docs)*
                            _ => None,
                        }
                    }
                },
                parse_quote! {
                    const __OWN_METHOD_DEFS: &'static [::rustpython_vm::function::PyMethodDef] = &#method_def;
                },
                parse_quote! {
                    fn __extend_py_class(
                        ctx: &'static ::rustpython_vm::Context,
                        class: &'static ::rustpython_vm::Py<::rustpython_vm::builtins::PyType>,
                    ) {
                        #getset_impl
                        #extend_impl
                        #(#class_extensions)*
                    }
                },
                {
                    let itemsize_impl = itemsize.as_ref().map(|size| {
                        quote! {
                            slots.itemsize = #size;
                        }
                    });
                    parse_quote! {
                        fn __extend_slots(slots: &mut ::rustpython_vm::types::PyTypeSlots) {
                            #itemsize_impl
                            #slots_impl
                            #call_user_extend_slots
                        }
                    }
                },
            ];
            imp.items.extend(extra_methods);
            // `#[pyclass(...)] impl Py<T>` with attributes is the class impl.
            // A bare `#[pyclass] impl Py<T>` stays a method extension pulled in
            // by `with(Py)` on the payload impl.
            let holder = if wrapped {
                quote!(#impl_ty::<#payload_ty>)
            } else {
                quote!(#impl_ty)
            };
            if is_main_impl {
                let method_defs = if with_method_defs.is_empty() {
                    quote!(#holder::__OWN_METHOD_DEFS)
                } else {
                    quote!(::rustpython_vm::__cfg_doc!({
                        ::rustpython_vm::function::PyMethodDef::concat_with_attr_docs::<
                            { #holder::__OWN_METHOD_DEFS.len() #(+ #with_method_defs.len())* },
                        >(
                            &[#holder::__OWN_METHOD_DEFS, #(#with_method_defs,)*],
                            <#payload_ty as ::rustpython_vm::class::PyClassDef>::ATTR_DOCS,
                        )
                    } else {
                        ::rustpython_vm::function::PyMethodDef::__const_concat_arrays::<
                            { #holder::__OWN_METHOD_DEFS.len() #(+ #with_method_defs.len())* },
                        >(&[#holder::__OWN_METHOD_DEFS, #(#with_method_defs,)*])
                    }))
                };
                let internal_doc = class_internal_doc(
                    &payload_ty,
                    (!init_signatures.is_empty()).then(|| quote!(#holder::__INIT_SIGNATURE)),
                    sig_constructor,
                    sig_structseq,
                );
                // The table names `Self`, so it has to be an associated const on the
                // payload, not a `static` item inside `extend_slots`.
                let static_c_slots_impl = if sig_constructor {
                    quote! {
                        impl ::rustpython_vm::types::HasStaticCSlots for #payload_ty {
                            const TABLE: ::rustpython_vm::types::StaticCSlots =
                                ::rustpython_vm::types::StaticCSlots {
                                    new: Some(::rustpython_vm::types::CSlotPair {
                                        rust: <#payload_ty as ::rustpython_vm::types::Constructor>::slot_new as _,
                                        c: ::rustpython_vm::types::c_new_for::<
                                            ::rustpython_vm::types::ViaConstructor<#payload_ty>,
                                        > as _,
                                    }),
                                };
                        }
                    }
                } else {
                    quote! {}
                };
                quote! {
                    #imp
                    #static_c_slots_impl
                    impl ::rustpython_vm::class::PyClassImpl for #payload_ty {
                        const TP_FLAGS: ::rustpython_vm::types::PyTypeFlags = #flags;

                        const INTERNAL_DOC: ::rustpython_vm::function::ItemDoc = #internal_doc;

                        fn impl_extend_class(
                            ctx: &'static ::rustpython_vm::Context,
                            class: &'static ::rustpython_vm::Py<::rustpython_vm::builtins::PyType>,
                        ) {
                            #holder::__extend_py_class(ctx, class);
                            #with_impl
                        }

                        const METHOD_DEFS: &'static [::rustpython_vm::function::PyMethodDef] = &#method_defs;

                        fn explicit_string_slot_internal_doc(name: &str) -> Option<&'static str> {
                            #holder::__string_slot_doc(name)
                                #(.or_else(|| #with_string_slot_docs(name)))*
                                .flatten()
                        }

                        fn extend_slots(slots: &mut ::rustpython_vm::types::PyTypeSlots) {
                            #with_slots
                            #holder::__extend_slots(slots);
                        }
                    }
                }
            } else {
                imp.into_token_stream()
            }
        }
        Item::Trait(mut trai) => {
            context.is_trait = true;
            context.self_is_payload = true;
            let mut has_extend_slots = false;
            for item in &trai.items {
                let has = match item {
                    syn::TraitItem::Fn(item) => item.sig.ident == "extend_slots",
                    _ => false,
                };
                if has {
                    has_extend_slots = has;
                    break;
                }
            }
            extract_items_into_context(&mut context, trai.items.iter_mut());

            let ExtractedImplAttrs {
                with_impl,
                with_slots,
                with_string_slot_docs,
                instance_text_signature,
                ..
            } = extract_impl_attrs(attr, &trai.ident)?;
            if instance_text_signature {
                bail_span!(
                    trai.ident,
                    "instance_text_signature requires a concrete class impl"
                )
            }

            let method_def = &context.method_items;
            let getset_impl = &context.getset_items;
            let extend_impl = &context.attribute_items.validate()?;
            let slots_impl = &context.extend_slots_items.validate()?;
            let class_extensions = &context.class_extensions;
            let string_slot_docs = &context.string_slot_docs;
            let trai_ident = &trai.ident;
            let call_extend_slots = if has_extend_slots {
                quote! {
                    <Self as #trai_ident>::extend_slots(slots);
                }
            } else {
                quote! {}
            };
            let extra_methods = [
                parse_quote! {
                    fn __string_slot_doc(name: &str) -> Option<Option<&'static str>> {
                        match name {
                            #(#string_slot_docs)*
                            _ => None #(.or_else(|| #with_string_slot_docs(name)))*,
                        }
                    }
                },
                parse_quote! {
                    const __OWN_METHOD_DEFS: &'static [::rustpython_vm::function::PyMethodDef] = &#method_def;
                },
                parse_quote! {
                    fn __extend_py_class(
                        ctx: &'static ::rustpython_vm::Context,
                        class: &'static ::rustpython_vm::Py<::rustpython_vm::builtins::PyType>,
                    ) {
                        #getset_impl
                        #extend_impl
                        #with_impl
                        #(#class_extensions)*
                    }
                },
                parse_quote! {
                    fn __extend_slots(slots: &mut ::rustpython_vm::types::PyTypeSlots) {
                        #with_slots
                        #slots_impl
                        #call_extend_slots
                    }
                },
            ];
            trai.items.extend(extra_methods);

            trai.into_token_stream()
        }
        item => item.into_token_stream(),
    };
    if let Some(error) = context.errors.into_error() {
        let error = Diagnostic::from(error);
        tokens = quote! {
            #tokens
            #error
        }
    }
    Ok(tokens)
}

/// Validates that when a base class is specified, the struct has the base type as its first
/// *declared* field.  Returns a token naming that field (e.g. `_base` or `0` for tuple structs)
/// so the caller can emit compile-time layout assertions.
fn validate_base_field(item: &Item, base_path: &syn::Path) -> Result<TokenStream> {
    let Item::Struct(item_struct) = item else {
        bail_span!(item, "#[pyclass] with base requires a struct");
    };

    // Get the base type name for error messages
    let base_name = base_path
        .segments
        .last()
        .map_or_else(|| quote!(#base_path).to_string(), |s| s.ident.to_string());

    match &item_struct.fields {
        syn::Fields::Named(fields) => {
            let Some(first_field) = fields.named.first() else {
                bail_span!(
                    item_struct,
                    "#[pyclass] with base = {base_name} requires the first field to be of type {base_name}, but the struct has no fields"
                );
            };
            if !type_matches_path(&first_field.ty, base_path) {
                bail_span!(
                    first_field,
                    "#[pyclass] with base = {base_name} requires the first field to be of type {base_name}"
                );
            }
            let ident = first_field
                .ident
                .as_ref()
                .expect("named fields always have identifiers");
            Ok(quote! { #ident })
        }
        syn::Fields::Unnamed(fields) => {
            let Some(first_field) = fields.unnamed.first() else {
                bail_span!(
                    item_struct,
                    "#[pyclass] with base = {base_name} requires the first field to be of type {base_name}, but the struct has no fields"
                );
            };
            if !type_matches_path(&first_field.ty, base_path) {
                bail_span!(
                    first_field,
                    "#[pyclass] with base = {base_name} requires the first field to be of type {base_name}"
                );
            }
            Ok(quote! { 0 })
        }
        syn::Fields::Unit => {
            bail_span!(
                item_struct,
                "#[pyclass] with base = {base_name} requires the first field to be of type {base_name}, but the struct is a unit struct"
            );
        }
    }
}

/// Adds `#[repr(C)]` to a derived pyclass struct when no explicit `#[repr(…)]` is present.
///
/// The inherited getter dispatcher reinterprets the derived object pointer as `*Base`, which
/// is only valid when the base field is at offset 0.  Under `#[repr(Rust)]` the compiler may
/// reorder fields to minimise padding, silently displacing the base field.  `#[repr(C)]`
/// preserves declaration order, guaranteeing offset 0 for the first field.
fn ensure_repr_c(mut item: Item) -> Item {
    let Item::Struct(ref mut s) = item else {
        return item;
    };
    let has_repr = s.attrs.iter().any(|attr| attr.path().is_ident("repr"));
    if !has_repr {
        s.attrs.push(parse_quote!(#[repr(C)]));
    }
    item
}

/// Check if a type matches a given path (handles simple cases like `Foo` or `path::to::Foo`)
fn class_def_ty(self_ty: Option<&syn::Type>) -> Option<TokenStream> {
    let ty = self_ty?;
    if let syn::Type::Path(type_path) = ty
        && let Some(segment) = type_path.path.segments.last()
        && (segment.ident == "Py" || segment.ident == "PyRef")
        && let syn::PathArguments::AngleBracketed(args) = &segment.arguments
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        return Some(quote!(#inner));
    }
    Some(quote!(#ty))
}

/// Const `ItemDoc`. A non-empty Rust doc is the docstring.
/// The attribute table is used only when there is no Rust doc. Generic impls
/// cannot name `Self` from a nested const, so without a Rust doc they store none.
fn attr_doc_expr(self_ty: Option<&syn::Type>, attr: &str, rust_doc: Option<String>) -> TokenStream {
    if let Some(doc) = rust_doc.filter(|doc| !doc.is_empty()) {
        return quote!(::rustpython_vm::function::ItemDoc::static_text(#doc));
    }
    let Some(ty) = class_def_ty(self_ty) else {
        return quote!(::rustpython_vm::function::ItemDoc::NONE);
    };
    quote! {
        ::rustpython_vm::__cfg_doc!({
            {
                const FOUND: Option<(u32, u32)> = ::rustpython_vm::class::attr_doc(
                    <#ty as ::rustpython_vm::class::PyClassDef>::ATTR_DOCS,
                    #attr,
                );
                if let Some((offset, len)) = FOUND {
                    if len != 0 {
                        ::rustpython_vm::function::ItemDoc {
                            text: None,
                            offset,
                            len,
                        }
                    } else if offset == u32::MAX {
                        ::rustpython_vm::function::ItemDoc::EMPTY
                    } else {
                        ::rustpython_vm::function::ItemDoc::NONE
                    }
                } else {
                    ::rustpython_vm::function::ItemDoc::NONE
                }
            }
        } else {
            ::rustpython_vm::function::ItemDoc::NONE
        })
    }
}

/// True when the method body is still taken from the owning class's table.
/// A non-empty Rust doc is the body. Otherwise the span is resolved here when
/// the impl can name its class; a missing class or a missing span stays pending.
fn doc_body_pending_expr(
    self_ty: Option<&syn::Type>,
    attr: &str,
    rust_doc: Option<String>,
) -> TokenStream {
    if rust_doc.as_ref().is_some_and(|doc| !doc.is_empty()) {
        return quote!(false);
    }
    let Some(ty) = class_def_ty(self_ty) else {
        return quote!(true);
    };
    quote! {
        {
            const FOUND: Option<(u32, u32)> = ::rustpython_vm::class::attr_doc(
                <#ty as ::rustpython_vm::class::PyClassDef>::ATTR_DOCS,
                #attr,
            );
            match FOUND {
                Some((_, len)) if len != 0 => false,
                _ => true,
            }
        }
    }
}

fn type_matches_path(ty: &syn::Type, path: &syn::Path) -> bool {
    // Compare by converting both to string representation for macro hygiene
    let ty_str = quote!(#ty).to_string().replace(' ', "");
    let path_str = quote!(#path).to_string().replace(' ', "");

    // Check if both are the same or if the type ends with the path's last segment
    if ty_str == path_str {
        return true;
    }

    // Also match if just the last segment matches (e.g., foo::Bar matches Bar)
    let syn::Type::Path(type_path) = ty else {
        return false;
    };
    let Some(type_last) = type_path.path.segments.last() else {
        return false;
    };
    let Some(path_last) = path.segments.last() else {
        return false;
    };
    type_last.ident == path_last.ident
}

struct MemberTableTokens<'a> {
    members: &'a TokenStream,
    parts: &'a TokenStream,
    checks: &'a TokenStream,
}

struct ClassDefExtras<'a> {
    attrs: &'a [Attribute],
    member_table: MemberTableTokens<'a>,
}

fn generate_class_def(
    ident: &Ident,
    name: &str,
    module_name: Option<&str>,
    base: Option<syn::Path>,
    metaclass: Option<String>,
    unhashable: bool,
    extras: ClassDefExtras<'_>,
) -> Result<TokenStream> {
    let attrs = extras.attrs;
    let module_key = module_name.unwrap_or("builtins");
    let (attr_docs, attr_names) = crate::class_docs::attr_docs_tokens(module_name, name);
    let rust_doc = attrs.doc().filter(|doc| !doc.is_empty());
    let db_doc = if rust_doc.is_some() {
        None
    } else {
        rustpython_doc::get_qualified(module_key, name, None, true)
    };
    let doc = crate::class_docs::item_doc_tokens(db_doc, rust_doc);
    let module_class_name = if let Some(module_name) = module_name {
        format!("{module_name}.{name}")
    } else {
        name.to_owned()
    };
    let module_name = match module_name {
        Some(v) => quote!(Some(#v) ),
        None => quote!(None),
    };
    let unhashable = if unhashable {
        quote!(true)
    } else {
        quote!(false)
    };
    let is_pystruct = attrs.iter().any(|attr| {
        attr.path().is_ident("derive")
            && if let Meta::List(l) = &attr.meta
                && let Ok(nested) = nested_meta(l)
            {
                nested
                    .into_iter()
                    .any(|n| n.get_ident().is_some_and(|p| p == "PyStructSequence"))
            } else {
                false
            }
    });
    // Check if the type has #[repr(transparent)] - only then we can safely
    // generate PySubclass impl (requires same memory layout as base type)
    let is_repr_transparent = attrs.iter().any(|attr| {
        attr.path().is_ident("repr")
            && if let Meta::List(l) = &attr.meta
                && let Ok(nested) = nested_meta(l)
            {
                nested
                    .into_iter()
                    .any(|n| n.get_ident().is_some_and(|p| p == "transparent"))
            } else {
                false
            }
    });
    // If repr(transparent) with a base, the type has the same memory layout as base,
    // so basicsize stays 0 and type creation copies the base's full tp_basicsize.
    // Otherwise, include any alignment padding between the header and payload.
    let basicsize = if is_repr_transparent && base.is_some() {
        quote!(0)
    } else {
        quote!(
            ::rustpython_vm::object::payload_offset::<#ident>() + ::core::mem::size_of::<#ident>()
        )
    };
    if base.is_some() && is_pystruct {
        bail_span!(ident, "PyStructSequence cannot have `base` class attr",);
    }
    let base_class = if is_pystruct {
        Some(quote! { rustpython_vm::builtins::PyTuple })
    } else {
        base.as_ref().map(|typ| {
            quote_spanned! { ident.span() => #typ }
        })
    }
    .map(|typ| {
        quote! {
            fn static_baseclass() -> &'static ::rustpython_vm::Py<::rustpython_vm::builtins::PyType> {
                use rustpython_vm::class::StaticType;
                #typ::static_type()
            }
        }
    });

    let meta_class = metaclass.map(|typ| {
        let typ = Ident::new(&typ, ident.span());
        quote! {
            fn static_metaclass() -> &'static ::rustpython_vm::Py<::rustpython_vm::builtins::PyType> {
                use rustpython_vm::class::StaticType;
                #typ::static_type()
            }
        }
    });

    let base_or_object = if let Some(ref base) = base {
        quote! { #base }
    } else {
        quote! { ::rustpython_vm::builtins::PyBaseObject }
    };

    // Generate PySubclass impl for #[repr(transparent)] types with base class
    // (tuple struct assumed, so &self.0 works)
    let subclass_impl = if !is_pystruct && is_repr_transparent {
        base.as_ref().map(|typ| {
            quote! {
                // SAFETY: the transparent base field has the same layout as Self;
                // pyclass also checks the object payload offsets and alignment.
                unsafe impl ::rustpython_vm::class::PySubclass for #ident {
                    type Base = #typ;

                    #[inline]
                    fn as_base(&self) -> &Self::Base {
                        &self.0
                    }
                }
            }
        })
    } else {
        None
    };

    let MemberTableTokens {
        members,
        parts: member_parts_impl,
        checks: member_checks,
    } = extras.member_table;

    let tokens = quote! {
        impl ::rustpython_vm::class::PyClassDef for #ident {
            const NAME: &'static str = #name;
            const MODULE_NAME: Option<&'static str> = #module_name;
            const TP_NAME: &'static str = #module_class_name;
            const DOC: ::rustpython_vm::function::ItemDoc = #doc;
            ::rustpython_vm::__cfg_doc! {{
                const ATTR_DOCS: &'static [(&'static str, u32, u32)] = #attr_docs;
            } else {
                const ATTR_DOCS: &'static [&'static str] = #attr_names;
            }}
            const BASICSIZE: usize = #basicsize;
            const UNHASHABLE: bool = #unhashable;
            const MEMBERS: &'static [::rustpython_vm::builtins::descriptor::PyMemberSpec] = #members;

            type Base = #base_or_object;

            fn assert_member_layout() {
                #member_checks
            }
        }

        #member_parts_impl

        impl ::rustpython_vm::class::StaticType for #ident {
            fn static_cell() -> &'static ::rustpython_vm::common::static_cell::StaticCell<::rustpython_vm::builtins::PyTypeRef> {
                ::rustpython_vm::common::static_cell! {
                    static CELL: ::rustpython_vm::builtins::PyTypeRef;
                }
                &CELL
            }

            #meta_class

            #base_class
        }

        #subclass_impl
    };
    Ok(tokens)
}

pub(crate) fn impl_pyclass(attr: PunctuatedNestedMeta, item: Item) -> Result<TokenStream> {
    if matches!(item, syn::Item::Use(_)) {
        return Ok(quote!(#item));
    }

    let fake_ident = Ident::new("pyclass", item.span());
    let (class_meta, class_name, module_name, base, metaclass, unhashable) = {
        let (ident, _) = pyclass_ident_and_attrs(&item)?;
        let class_meta = ClassItemMeta::from_nested(ident.clone(), fake_ident, attr.into_iter())?;
        let class_name = class_meta.class_name()?;
        let module_name = class_meta.module()?;
        let base = class_meta.base()?;
        let metaclass = class_meta.metaclass()?;
        let unhashable = class_meta.unhashable()?;
        (
            class_meta,
            class_name,
            module_name,
            base,
            metaclass,
            unhashable,
        )
    };

    // When a base is specified:
    //   1. Validate that the first *declared* field has the base type.
    //   2. Auto-insert #[repr(C)] so the compiler preserves declaration order,
    //      keeping the base field at offset 0 as the inherited getter dispatcher requires.
    //   3. Emit a compile-time offset_of! assertion as a safety net for structs that
    //      already carry an explicit repr that does not guarantee offset 0.
    //   4. Require the payload to start at the same offset in Py<Base> and Py<Derived>.
    //   5. Require Py<Derived> to meet Py<Base>'s alignment, including packed payloads.
    let base_field_token = if let Some(ref base_path) = base {
        Some(validate_base_field(&item, base_path)?)
    } else {
        None
    };

    let mut item = if base.is_some() {
        ensure_repr_c(item)
    } else {
        item
    };
    let (members, member_parts, member_checks) = extract_py_members(&mut item)?;

    let (ident, attrs) = pyclass_ident_and_attrs(&item)?;

    let offset_assert = match (&base, &base_field_token) {
        (Some(base_type), Some(field)) => quote! {
            const _: () = ::core::assert!(
                ::core::mem::offset_of!(#ident, #field) == 0,
                concat!(
                    "The base field of `", stringify!(#ident), "` is not at offset 0. \
                     Add `#[repr(C)]` (or `#[repr(transparent)]`) to the struct so the \
                     compiler preserves declaration order and inherited getter dispatch \
                     reads the correct memory."
                )
            );
            const _: () = ::core::assert!(
                ::rustpython_vm::object::payload_offset::<#ident>()
                    == ::rustpython_vm::object::payload_offset::<#base_type>(),
                concat!(
                    "The payload offsets of `", stringify!(#ident), "` and its base `",
                    stringify!(#base_type), "` differ inside `Py<T>`. \
                     Adjust the payload alignment so inherited methods read the same address. \
                     A base field at offset 0 alone is not sufficient."
                )
            );
            const _: () = ::core::assert!(
                ::core::mem::align_of::<::rustpython_vm::Py<#ident>>()
                    >= ::core::mem::align_of::<::rustpython_vm::Py<#base_type>>(),
                concat!(
                    "The object alignment of `", stringify!(#ident), "` is smaller than its base `",
                    stringify!(#base_type), "`. Packed payloads must not weaken the base object's alignment."
                )
            );
        },
        _ => quote! {},
    };

    let class_def = generate_class_def(
        ident,
        &class_name,
        module_name.as_deref(),
        base.clone(),
        metaclass,
        unhashable,
        ClassDefExtras {
            attrs,
            member_table: MemberTableTokens {
                members: &members,
                parts: &member_parts,
                checks: &member_checks,
            },
        },
    )?;

    const ALLOWED_TRAVERSE_OPTS: &[&str] = &["manual"];
    // Generate MaybeTraverse impl with both traverse and clear support
    //
    // For traverse:
    // 1. no `traverse` at all: HAS_TRAVERSE = false, try_traverse does nothing
    // 2. `traverse = "manual"`: HAS_TRAVERSE = true, but no #[derive(Traverse)]
    // 3. `traverse`: HAS_TRAVERSE = true, and #[derive(Traverse)]
    //
    // For clear (tp_clear):
    // 1. no `clear`: HAS_CLEAR = HAS_TRAVERSE (default: same as traverse)
    // 2. `clear` or `clear = true`: HAS_CLEAR = true, try_clear calls Traverse::clear
    // 3. `clear = false`: HAS_CLEAR = false (rare: traverse without clear)
    let has_traverse = class_meta.inner().contains_key("traverse");
    let has_clear = if class_meta.inner().contains_key("clear") {
        // If clear attribute is present, use its value
        class_meta.inner()._bool("clear")?
    } else {
        // If clear attribute is absent, default to same as traverse
        has_traverse
    };

    let derive_trace = if has_traverse {
        // _optional_str returns Err when key exists without value (e.g., `traverse` vs `traverse = "manual"`)
        // We want to derive Traverse in that case, so we handle Err as Ok(None)
        let value = class_meta.inner()._optional_str("traverse").ok().flatten();
        if let Some(s) = value {
            if !ALLOWED_TRAVERSE_OPTS.contains(&s.as_str()) {
                bail_span!(
                    item,
                    "traverse attribute only accept {ALLOWED_TRAVERSE_OPTS:?} as value or no value at all",
                );
            }
            assert_eq!(s, "manual");
            quote! {}
        } else {
            quote! {#[derive(Traverse)]}
        }
    } else {
        quote! {}
    };

    let maybe_traverse_code = {
        let try_traverse_body = if has_traverse {
            quote! {
                ::rustpython_vm::object::Traverse::traverse(self, tracer_fn);
            }
        } else {
            quote! {
                // do nothing
            }
        };

        let try_clear_body = if has_clear {
            quote! {
                ::rustpython_vm::object::Traverse::clear(self, out);
            }
        } else {
            quote! {
                // do nothing
            }
        };

        quote! {
            impl ::rustpython_vm::object::MaybeTraverse for #ident {
                const HAS_TRAVERSE: bool = #has_traverse;
                const HAS_CLEAR: bool = #has_clear;

                fn try_traverse(&self, tracer_fn: &mut ::rustpython_vm::object::TraverseFn) {
                    #try_traverse_body
                }

                fn try_clear(&mut self, out: &mut ::std::vec::Vec<::rustpython_vm::PyObjectRef>) {
                    #try_clear_body
                }
            }
        }
    };

    // Generate PyPayload impl based on whether base exists
    #[allow(clippy::collapsible_else_if)]
    let impl_payload = if class_meta.manual_payload()? {
        quote! {}
    } else if let Some(base_type) = &base {
        let class_fn = if let Some(ctx_type_name) = class_meta.ctx_name()? {
            let ctx_type_ident = Ident::new(&ctx_type_name, ident.span());
            quote! { ctx.types.#ctx_type_ident }
        } else {
            quote! { <Self as ::rustpython_vm::class::StaticType>::static_type() }
        };

        quote! {
            // static_assertions::const_assert!(std::mem::size_of::<#base_type>() <= std::mem::size_of::<#ident>());
            impl ::rustpython_vm::PyPayload for #ident {
                const PAYLOAD_TYPE_ID: ::core::any::TypeId = <#base_type as ::rustpython_vm::PyPayload>::PAYLOAD_TYPE_ID;
                const CLEAR_ON_DEALLOC: bool = <#base_type as ::rustpython_vm::PyPayload>::CLEAR_ON_DEALLOC;

                #[inline]
                unsafe fn validate_downcastable_from(obj: &::rustpython_vm::PyObject) -> bool {
                    <Self as ::rustpython_vm::class::PyClassDef>::BASICSIZE <= obj.class().payload().slots.basicsize && obj.class().fast_issubclass(<Self as ::rustpython_vm::class::StaticType>::static_type())
                }

                fn class(ctx: &::rustpython_vm::vm::Context) -> &'static ::rustpython_vm::Py<::rustpython_vm::builtins::PyType> {
                    #class_fn
                }
            }
        }
    } else {
        if let Some(ctx_type_name) = class_meta.ctx_name()? {
            let ctx_type_ident = Ident::new(&ctx_type_name, ident.span());
            quote! {
                impl ::rustpython_vm::PyPayload for #ident {
                    fn class(ctx: &::rustpython_vm::vm::Context) -> &'static ::rustpython_vm::Py<::rustpython_vm::builtins::PyType> {
                        ctx.types.#ctx_type_ident
                    }
                }
            }
        } else {
            quote! {}
        }
    };

    let empty_impl = if let Some(attrs) = class_meta.impl_attrs()? {
        let attrs: Meta = parse_quote! (#attrs);
        quote! {
            #[pyclass(#attrs)]
            impl #ident {}
        }
    } else {
        quote! {}
    };

    let ret = quote! {
        #derive_trace
        #item
        #offset_assert
        #maybe_traverse_code
        #class_def
        #impl_payload
        #empty_impl
    };
    Ok(ret)
}

/// Special macro to create exception types.
///
/// Why do we need it and why can't we just use `pyclass` macro instead?
/// We generate exception types with a `macro_rules`,
/// similar to how CPython does it.
/// But, inside `macro_rules` we don't have an opportunity
/// to add non-literal attributes to `pyclass`.
/// That's why we have to use this proxy.
pub(crate) fn impl_pyexception(attr: PunctuatedNestedMeta, item: &Item) -> Result<TokenStream> {
    let (ident, _attrs) = pyexception_ident_and_attrs(item)?;
    let fake_ident = Ident::new("pyclass", item.span());
    let class_meta = ExceptionItemMeta::from_nested(ident.clone(), fake_ident, attr.into_iter())?;
    let class_name = class_meta.class_name()?;

    let base_class_name = class_meta.base()?;
    let impl_pyclass = if class_meta.has_impl()? {
        quote! {
            #[pyexception]
            impl #ident {}
        }
    } else {
        quote! {}
    };

    // Forward a `traverse` option to the generated `#[pyclass]` so exception
    // payloads with a manual `Traverse` impl are GC-tracked and traversed.
    // Owned one-field wrappers must expose the base's references when allocated
    // with their own vtable, rather than through the base's allocation slot.
    let is_wrapper = matches!(item, Item::Struct(item) if matches!(&item.fields,
        syn::Fields::Unnamed(fields) if fields.unnamed.len() == 1));
    // One-field wrappers implement owned construction. Other shapes keep the
    // trait default, which leaves allocation on slot_new.
    let owned_constructor_impl = if is_wrapper {
        quote! {
            impl ::rustpython_vm::exceptions::PyExceptionOwnedConstructor for #ident {
                /// Wraps the owned payload returned by the base constructor.
                fn __pyexception_new<F>(
                    new_base: F,
                ) -> ::rustpython_vm::PyResult<Self>
                where
                    F: ::core::ops::FnOnce() -> ::rustpython_vm::PyResult<
                        <Self as ::rustpython_vm::class::PyClassDef>::Base,
                    >,
                {
                    Ok(Self(new_base()?))
                }
            }
        }
    } else {
        quote! {
            impl ::rustpython_vm::exceptions::PyExceptionOwnedConstructor for #ident {}
        }
    };
    let (traverse_attr, traverse_impl) = match class_meta
        .inner()
        ._optional_str("traverse")
        .ok()
        .flatten()
    {
        Some(value) => (quote! { , traverse = #value }, quote! {}),
        None if is_wrapper => (
            quote! { , traverse = "manual" },
            quote! {
                // SAFETY: The sole field owns all payload references. Forward
                // to its traversal once without cloning any references.
                unsafe impl ::rustpython_vm::object::Traverse for #ident {
                    /// Visits the sole field's Python references without cloning them.
                    fn traverse(&self, tracer_fn: &mut ::rustpython_vm::object::TraverseFn<'_>) {
                        ::rustpython_vm::object::MaybeTraverse::try_traverse(&self.0, tracer_fn);
                    }

                    /// Forwards cycle breaking to the sole field's clear implementation.
                    fn clear(&mut self, out: &mut ::std::vec::Vec<::rustpython_vm::PyObjectRef>) {
                        ::rustpython_vm::object::MaybeTraverse::try_clear(&mut self.0, out);
                    }
                }
            },
        ),
        None => (quote! {}, quote! {}),
    };

    let payload_attr = match class_meta.inner()._optional_str("payload")? {
        Some(value) => quote! { , payload = #value },
        None => quote! {},
    };

    let module_attr = match class_meta.optional_module()? {
        Some(module) => quote! { module = #module, },
        None => quote! { module = false, },
    };

    let ret = quote! {
        #[pyclass(#module_attr name = #class_name, base = #base_class_name #traverse_attr #payload_attr)]
        #item
        #owned_constructor_impl
        #traverse_impl
        #impl_pyclass
    };
    Ok(ret)
}

/// Expands exception methods while preserving custom constructors and base allocation slots.
///
/// Unless `with(Constructor)` supplies a custom implementation, owned construction
/// uses the struct-generated helper and Python allocation delegates to the base.
pub(crate) fn impl_pyexception_impl(attr: PunctuatedNestedMeta, item: Item) -> TokenStream {
    let Item::Impl(imp) = item else {
        return item.into_token_stream();
    };

    // Check if with(Constructor) is specified. If Constructor trait is used, don't generate slot_new
    let mut extra_attrs = Vec::new();
    let mut with_items = vec![];
    for nested in &attr {
        if let NestedMeta::Meta(Meta::List(list)) = nested {
            let path = &list.path;
            let nested = match nested_meta(list) {
                Ok(nested) => nested,
                Err(error) => return error.into_compile_error(),
            };
            // If we already found the constructor trait, no need to keep looking for it
            if path.is_ident("with") {
                for meta in nested {
                    with_items.push(meta.get_ident().expect("with() has non-ident item").clone());
                }
                continue;
            }
            extra_attrs.push(NestedMeta::Meta(Meta::List(list.clone())));
        }
    }

    let with_contains = |with_items: &[Ident], s: &str| {
        // Check if Constructor is in the list
        with_items.iter().any(|ident| ident == s)
    };

    let syn::ItemImpl {
        generics,
        self_ty,
        items,
        ..
    } = &imp;

    let slot_new = if with_contains(&with_items, "Constructor") {
        quote!()
    } else {
        with_items.push(Ident::new("Constructor", Span::call_site()));
        quote! {
            impl ::rustpython_vm::types::Constructor for #self_ty {
                type Args = ::rustpython_vm::function::FuncArgs;

                fn slot_new(
                    cls: ::rustpython_vm::builtins::PyTypeRef,
                    args: ::rustpython_vm::function::FuncArgs,
                    vm: &::rustpython_vm::VirtualMachine,
                ) -> ::rustpython_vm::PyResult {
                    <Self as ::rustpython_vm::class::PyClassDef>::Base::slot_new(cls, args, vm)
                }
                /// Constructs an owned wrapper through its base payload constructor.
                fn py_new(
                    cls: &::rustpython_vm::Py<::rustpython_vm::builtins::PyType>,
                    args: Self::Args,
                    vm: &::rustpython_vm::VirtualMachine
                ) -> ::rustpython_vm::PyResult<Self> {
                    <Self as ::rustpython_vm::exceptions::PyExceptionOwnedConstructor>::__pyexception_new(|| {
                        <<Self as ::rustpython_vm::class::PyClassDef>::Base as ::rustpython_vm::types::Constructor>::py_new(cls, args, vm)
                    })
                }
            }
        }
    };

    // SimpleExtendsException: inherits BaseException_init from the base class via MRO.
    // Exceptions that define #[pyslot] fn slot_init in this impl get their own
    // __init__ in __dict__.

    let extra_attrs_tokens = quote!(#(#extra_attrs),*);

    quote! {
        #[pyclass(flags(BASETYPE, HAS_DICT), with(#(#with_items),*), #extra_attrs_tokens)]
        impl #generics #self_ty {
            #(#items)*
        }

        #slot_new
    }
}

macro_rules! define_content_item {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident
    ) => {
        $(#[$meta])*
        $vis struct $name {
            inner: ContentItemInner<AttrName>,
        }

        impl ContentItem for $name {
            type AttrName = AttrName;

            fn inner(&self) -> &ContentItemInner<AttrName> {
                &self.inner
            }
        }
    };
}

define_content_item!(
    /// #[pymethod] and #[pyclassmethod]
    struct MethodItem
);

define_content_item!(
    /// #[pygetset]
    struct GetSetItem
);

define_content_item!(
    /// #[pyslot]
    struct SlotItem
);

define_content_item!(
    /// #[pyattr]
    struct AttributeItem
);

define_content_item!(
    /// #[extend_class]
    struct ExtendClassItem
);

define_content_item!(
    /// #[pymember]
    struct MemberItem
);

/// Rejects a `self` receiver where `self` is the payload: Python methods and
/// getset descriptors receive the object, as `&Py<Self>` or `PyRef<Self>`.
fn check_object_receiver(sig: &syn::Signature, context: &ImplContext, attr: &str) -> Result<()> {
    if !context.self_is_payload {
        return Ok(());
    }
    match sig.receiver() {
        Some(receiver) => Err(syn::Error::new_spanned(
            receiver,
            format!(
                "#[{attr}] must receive the object, not the payload. \
                 Take `zelf: &Py<Self>` or `zelf: PyRef<Self>` instead of `self`, \
                 or define it in `impl Py<T>`."
            ),
        )),
        None => Ok(()),
    }
}

fn one_type_argument<'a>(ty: &'a syn::Type, name: &str) -> Option<&'a syn::Type> {
    let syn::Type::Path(ty) = ty else {
        return None;
    };
    let segment = ty.path.segments.last()?;
    if segment.ident != name {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    if args.args.len() != 1 {
        return None;
    }
    match args.args.first()? {
        syn::GenericArgument::Type(arg) => Some(arg),
        _ => None,
    }
}

fn is_native_slot_named_type(ty: &syn::Type, name: &str) -> bool {
    matches!(ty, syn::Type::Path(ty)
    if ty.path.segments.last().is_some_and(|segment| {
        segment.ident == name && segment.arguments.is_none()
    }))
}

fn is_string_slot_ref(ty: &syn::Type) -> bool {
    is_native_slot_named_type(ty, "PyStrRef")
        || one_type_argument(ty, "PyRef").is_some_and(|ty| is_native_slot_named_type(ty, "PyStr"))
}

fn has_native_slot_signature(
    sig: &syn::Signature,
    return_matches: impl FnOnce(&syn::Type) -> bool,
) -> bool {
    let mut args = sig.inputs.iter();
    let borrowed = |arg: Option<&syn::FnArg>, name| {
        matches!(arg, Some(syn::FnArg::Typed(arg)) if matches!(&*arg.ty,
            syn::Type::Reference(reference) if reference.mutability.is_none()
                && is_native_slot_named_type(&reference.elem, name)))
    };
    borrowed(args.next(), "PyObject")
        && borrowed(args.next(), "VirtualMachine")
        && args.next().is_none()
        && matches!(&sig.output, syn::ReturnType::Type(_, ty)
            if one_type_argument(ty, "PyResult").is_some_and(return_matches))
}

fn has_typed_destructor_signature(sig: &syn::Signature) -> bool {
    let mut args = sig.inputs.iter();
    let borrowed_receiver = match args.next() {
        Some(syn::FnArg::Receiver(receiver)) => {
            matches!(&receiver.kind, syn::ReceiverKind::Reference(_, _, None))
        }
        Some(syn::FnArg::Typed(arg)) => matches!(arg.ty.as_ref(),
            syn::Type::Reference(reference) if reference.mutability.is_none()
                && !is_native_slot_named_type(&reference.elem, "PyObject")),
        _ => false,
    };
    borrowed_receiver
        && matches!(args.next(), Some(syn::FnArg::Typed(arg)) if matches!(arg.ty.as_ref(),
            syn::Type::Reference(reference) if reference.mutability.is_none()
                && is_native_slot_named_type(&reference.elem, "VirtualMachine")))
        && args.next().is_none()
        && matches!(&sig.output, syn::ReturnType::Type(_, ty)
            if one_type_argument(ty, "PyResult").is_some_and(|ty|
                matches!(ty, syn::Type::Tuple(tuple) if tuple.elems.is_empty())))
}

fn typed_initializer_arg(sig: &syn::Signature) -> Option<&syn::Type> {
    let mut args = sig.inputs.iter();
    let borrowed = |ty: &syn::Type| {
        matches!(ty, syn::Type::Reference(reference)
            if reference.mutability.is_none()
                && !is_native_slot_named_type(&reference.elem, "PyObject"))
    };
    let borrowed_receiver = match args.next()? {
        syn::FnArg::Receiver(receiver) => match &receiver.kind {
            syn::ReceiverKind::Reference(_, _, None) => true,
            syn::ReceiverKind::Typed(_, ty) => borrowed(ty),
            _ => false,
        },
        syn::FnArg::Typed(arg) => borrowed(&arg.ty),
    };
    let syn::FnArg::Typed(arg) = args.next()? else {
        return None;
    };
    let syn::FnArg::Typed(vm) = args.next()? else {
        return None;
    };
    if !borrowed_receiver
        || matches!(arg.ty.as_ref(), syn::Type::Reference(_))
        || is_native_slot_named_type(&arg.ty, "FuncArgs")
        || !matches!(vm.ty.as_ref(), syn::Type::Reference(reference)
            if reference.mutability.is_none()
                && is_native_slot_named_type(&reference.elem, "VirtualMachine"))
        || args.next().is_some()
        || !matches!(&sig.output, syn::ReturnType::Type(_, ty)
            if matches!(ty.as_ref(), syn::Type::Path(result)
                if result.path.segments.last().is_some_and(|segment|
                    segment.ident == "PyResult"
                        && matches!(&segment.arguments, syn::PathArguments::AngleBracketed(generic)
                            if generic.args.len() == 1
                                && matches!(generic.args.first(),
                                    Some(syn::GenericArgument::Type(syn::Type::Tuple(tuple)))
                                        if tuple.elems.is_empty())))))
    {
        return None;
    }
    Some(&arg.ty)
}

struct ImplItemArgs<'a, Item: ItemLike> {
    item: &'a Item,
    attrs: &'a mut Vec<Attribute>,
    context: &'a mut ImplContext,
    cfgs: &'a [Attribute],
}

trait ImplItem<Item>: ContentItem
where
    Item: ItemLike + ToTokens,
{
    fn gen_impl_item(&self, args: ImplItemArgs<'_, Item>) -> Result<()>;
}

impl<Item> ImplItem<Item> for MethodItem
where
    Item: ItemLike + ToTokens,
{
    fn gen_impl_item(&self, args: ImplItemArgs<'_, Item>) -> Result<()> {
        let func = args
            .item
            .function_or_method()
            .map_err(|_| self.new_syn_error(args.item.span(), "can only be on a method"))?;
        let ident = &func.sig().ident;

        let item_attr = args.attrs.remove(self.index());
        let item_meta = MethodItemMeta::from_attr(ident.clone(), &item_attr)?;

        let py_name = item_meta.method_name()?;
        let coexist = item_meta.coexist()?;
        let drop_kwargs_when_new_overridden = item_meta.drop_kwargs_when_new_overridden()?;
        let uses_drop_kwargs_when_new_overridden = item_meta
            .inner()
            .contains_key("drop_kwargs_when_new_overridden");

        if py_name == "__init__"
            && !coexist
            && self.inner.attr_name == AttrName::Method
            && !item_meta.raw()?
            && let Some(payload) = &args.context.typed_init_payload
            && let Some(arg_ty) = typed_initializer_arg(func.sig())
        {
            let cfgs = args.cfgs;
            args.context
                .init_signatures
                .push(init_signature(arg_ty, cfgs));
            args.context.extend_slots_items.add_item(
                ident.clone(),
                vec!["(slot init)".to_owned()],
                cfgs.to_vec(),
                quote_spanned! { ident.span() =>
                    slots.init.store(Some(|obj, args, vm| {
                        ::rustpython_vm::types::invoke_typed_initializer::<#payload, #arg_ty, #drop_kwargs_when_new_overridden>(
                            obj, args, vm, Self::#ident,
                        )
                    }));
                },
                2,
            );
            return Ok(());
        }

        if uses_drop_kwargs_when_new_overridden {
            return Err(syn::Error::new(
                ident.span(),
                "`drop_kwargs_when_new_overridden` is only valid on a typed `#[pymethod] __init__`",
            ));
        }

        if py_name == "__del__"
            && !coexist
            && self.inner.attr_name == AttrName::Method
            && !item_meta.raw()?
            && let Some(payload) = &args.context.typed_init_payload
            && has_typed_destructor_signature(func.sig())
        {
            args.context.extend_slots_items.add_item(
                ident.clone(),
                vec!["(slot del)".to_owned()],
                args.cfgs.to_vec(),
                quote_spanned! { ident.span() =>
                    slots.del.store(Some(|obj, vm| {
                        ::rustpython_vm::types::invoke_typed_destructor::<#payload>(
                            obj, vm, Self::#ident,
                        )
                    }));
                },
                2,
            );
            return Ok(());
        }

        // An exact native signature is sugar for #[pyslot]: register the
        // function itself. Do not change the meaning of ordinary methods.
        let string_slot = matches!(py_name.as_str(), "__str__" | "__repr__");
        let native_slot = if string_slot {
            has_native_slot_signature(func.sig(), is_string_slot_ref)
        } else if py_name == "__hash__" {
            has_native_slot_signature(func.sig(), |ty| is_native_slot_named_type(ty, "PyHash"))
        } else if py_name == "__del__" {
            has_native_slot_signature(
                func.sig(),
                |ty| matches!(ty, syn::Type::Tuple(tuple) if tuple.elems.is_empty()),
            )
        } else {
            false
        };
        if native_slot
            && self.inner.attr_name == AttrName::Method
            && !coexist
            && !item_meta.raw()?
        {
            let slot = py_name.trim_matches('_');
            let slot_ident = Ident::new(slot, ident.span());
            if string_slot {
                args.context
                    .add_string_slot_doc(&py_name, args.attrs, args.cfgs);
            }
            args.context.extend_slots_items.add_item(
                ident.clone(),
                vec![format!("(slot {slot})")],
                args.cfgs.to_vec(),
                quote_spanned! { ident.span() => slots.#slot_ident.store(Some(Self::#ident as _)); },
                2,
            );
            return Ok(());
        }

        // Disallow slot methods - they should be defined via trait implementations
        // These are exposed as wrapper_descriptor via NativeOperators from SLOT_DEFS
        // unless the method is METH_COEXIST.
        if !args.context.is_trait && !coexist {
            if py_name == "__repr__" {
                return Err(syn::Error::new(
                    ident.span(),
                    "`#[pymethod] __repr__` requires `fn(&PyObject, &VirtualMachine) -> PyResult<PyStrRef>` to register the repr slot directly.",
                ));
            }
            if py_name == "__init__" {
                return Err(syn::Error::new(
                    ident.span(),
                    "`#[pymethod] __init__` requires a borrowed receiver, owned FromArgs input, &VirtualMachine, and PyResult<()> to register the init slot directly.",
                ));
            }
            if py_name == "__del__" {
                return Err(syn::Error::new(
                    ident.span(),
                    "`#[pymethod] __del__` requires a borrowed object receiver, &VirtualMachine, and PyResult<()> to register the del slot directly.",
                ));
            }
            const FORBIDDEN_SLOT_METHODS: &[(&str, &str)] = &[
                ("__new__", "Constructor"),
                // ("__str__", "???"), // allow __str__
                // Hashable trait
                ("__hash__", "Hashable"),
                // Callable trait
                ("__call__", "Callable"),
                // GetAttr/SetAttr traits
                // NOTE: __getattribute__, __setattr__, __delattr__ are intentionally NOT forbidden
                // because they need pymethod for subclass override mechanism to work properly.
                // GetDescriptor/SetDescriptor traits
                ("__get__", "GetDescriptor"),
                ("__set__", "SetDescriptor"),
                ("__delete__", "SetDescriptor"),
                // AsNumber trait
                ("__add__", "AsNumber"),
                ("__radd__", "AsNumber"),
                ("__iadd__", "AsNumber"),
                ("__sub__", "AsNumber"),
                ("__rsub__", "AsNumber"),
                ("__isub__", "AsNumber"),
                ("__mul__", "AsNumber"),
                ("__rmul__", "AsNumber"),
                ("__imul__", "AsNumber"),
                ("__truediv__", "AsNumber"),
                ("__rtruediv__", "AsNumber"),
                ("__itruediv__", "AsNumber"),
                ("__floordiv__", "AsNumber"),
                ("__rfloordiv__", "AsNumber"),
                ("__ifloordiv__", "AsNumber"),
                ("__mod__", "AsNumber"),
                ("__rmod__", "AsNumber"),
                ("__imod__", "AsNumber"),
                ("__pow__", "AsNumber"),
                ("__rpow__", "AsNumber"),
                ("__ipow__", "AsNumber"),
                ("__divmod__", "AsNumber"),
                ("__rdivmod__", "AsNumber"),
                ("__matmul__", "AsNumber"),
                ("__rmatmul__", "AsNumber"),
                ("__imatmul__", "AsNumber"),
                ("__lshift__", "AsNumber"),
                ("__rlshift__", "AsNumber"),
                ("__ilshift__", "AsNumber"),
                ("__rshift__", "AsNumber"),
                ("__rrshift__", "AsNumber"),
                ("__irshift__", "AsNumber"),
                ("__and__", "AsNumber"),
                ("__rand__", "AsNumber"),
                ("__iand__", "AsNumber"),
                ("__or__", "AsNumber"),
                ("__ror__", "AsNumber"),
                ("__ior__", "AsNumber"),
                ("__xor__", "AsNumber"),
                ("__rxor__", "AsNumber"),
                ("__ixor__", "AsNumber"),
                ("__neg__", "AsNumber"),
                ("__pos__", "AsNumber"),
                ("__abs__", "AsNumber"),
                ("__invert__", "AsNumber"),
                ("__int__", "AsNumber"),
                ("__float__", "AsNumber"),
                ("__index__", "AsNumber"),
                ("__bool__", "AsNumber"),
                // AsSequence trait
                ("__len__", "AsSequence (or AsMapping)"),
                ("__contains__", "AsSequence"),
                // AsMapping trait
                ("__getitem__", "AsMapping (or AsSequence)"),
                ("__setitem__", "AsMapping (or AsSequence)"),
                ("__delitem__", "AsMapping (or AsSequence)"),
                // Iterable/IterNext traits
                ("__iter__", "Iterable"),
                ("__next__", "IterNext"),
                // Comparable trait
                ("__eq__", "Comparable"),
                ("__ne__", "Comparable"),
                ("__lt__", "Comparable"),
                ("__le__", "Comparable"),
                ("__gt__", "Comparable"),
                ("__ge__", "Comparable"),
            ];

            if let Some((_, trait_name)) = FORBIDDEN_SLOT_METHODS
                .iter()
                .find(|(method, _)| *method == py_name.as_str())
            {
                return Err(syn::Error::new(
                    ident.span(),
                    format!(
                        "#[pymethod] cannot define '{py_name}'. Use `impl {trait_name} for ...` instead. \
                         Slot methods are exposed as wrapper_descriptor automatically.",
                    ),
                ));
            }
        }

        if matches!(self.inner.attr_name, AttrName::Method) {
            check_object_receiver(func.sig(), args.context, "pymethod")?;
        }

        let raw = item_meta.raw()?;
        let has_receiver = func
            .sig()
            .inputs
            .iter()
            .any(|arg| matches!(arg, syn::FnArg::Receiver(_)));
        // Without a `&self` receiver the first argument is the one the call
        // binds to, and CPython names it $self for a method and $type for a
        // classmethod.
        let implicit_self = if has_receiver || raw {
            None
        } else {
            match self.inner.attr_name {
                AttrName::Method => Some("$self"),
                AttrName::ClassMethod => Some("$type"),
                _ => None,
            }
        };
        // Add #[allow(non_snake_case)] for setter methods like set___name__
        let method_name = ident.to_string();
        if method_name.starts_with("set_") && method_name.contains("__") {
            let allow_attr: Attribute = parse_quote!(#[allow(non_snake_case)]);
            args.attrs.push(allow_attr);
        }

        let rust_doc = args.attrs.doc();
        let doc = internal_doc_tokens(
            func.sig(),
            &py_name,
            implicit_self,
            attr_doc_expr(
                args.context.self_ty_subst.as_ref(),
                &py_name,
                rust_doc.clone(),
            ),
            args.context.self_ty_subst.as_ref(),
            None,
            item_meta
                .text_signature(match self.inner.attr_name {
                    AttrName::Method => Some("$self"),
                    AttrName::ClassMethod => Some("$type"),
                    _ => None,
                })?
                .as_ref(),
        );
        let doc_body_pending =
            doc_body_pending_expr(args.context.self_ty_subst.as_ref(), &py_name, rust_doc);
        args.context.method_items.add_item(MethodNurseryItem {
            py_name,
            cfgs: args.cfgs.to_vec(),
            ident: ident.to_owned(),
            doc,
            doc_body_pending,
            raw,
            coexist,
            attr_name: self.inner.attr_name,
        });

        Ok(())
    }
}

impl<Item> ImplItem<Item> for GetSetItem
where
    Item: ItemLike + ToTokens,
{
    fn gen_impl_item(&self, args: ImplItemArgs<'_, Item>) -> Result<()> {
        let func = args
            .item
            .function_or_method()
            .map_err(|_| self.new_syn_error(args.item.span(), "can only be on a method"))?;
        let ident = &func.sig().ident;

        let item_attr = args.attrs.remove(self.index());
        let item_meta = GetSetItemMeta::from_attr(ident.clone(), &item_attr)?;

        let (py_name, kind) = item_meta.getset_name()?;
        check_object_receiver(func.sig(), args.context, "pygetset")?;

        // Add #[allow(non_snake_case)] for setter methods
        if matches!(kind, GetSetItemKind::Set) {
            let allow_attr: Attribute = parse_quote!(#[allow(non_snake_case)]);
            args.attrs.push(allow_attr);
        }

        let doc = args.attrs.doc();
        args.context.getset_items.add_item(
            &py_name,
            args.cfgs.to_vec(),
            kind,
            ident.clone(),
            doc,
        )?;
        Ok(())
    }
}

impl<Item> ImplItem<Item> for SlotItem
where
    Item: ItemLike + ToTokens,
{
    fn gen_impl_item(&self, args: ImplItemArgs<'_, Item>) -> Result<()> {
        let (ident, span) = if let Ok(c) = args.item.constant() {
            (c.ident(), c.span())
        } else if let Ok(f) = args.item.function_or_method() {
            (&f.sig().ident, f.span())
        } else {
            return Err(self.new_syn_error(
                args.item.span(),
                "can only be on a method or const function pointer",
            ));
        };

        let item_attr = args.attrs.remove(self.index());
        let item_meta = SlotItemMeta::from_attr(ident.clone(), &item_attr)?;

        let slot_ident = item_meta.slot_name()?;
        let slot_ident = Ident::new(&slot_ident.to_string().to_lowercase(), slot_ident.span());
        let slot_name = slot_ident.to_string();
        let tokens = {
            const POINTER_SLOTS: &[&str] = &["as_sequence", "as_mapping"];
            const STATIC_GEN_SLOTS: &[&str] = &["as_number"];

            if slot_name == "as_buffer" {
                // bf_releasebuffer is not a separate function in RustPython; the
                // exporter's BufferMethods already release. Only its presence is
                // observable, and AsBuffer declares that.
                quote_spanned! { span =>
                    slots.#slot_ident.store(Some(Self::#ident as _));
                    slots.has_release_buffer.store(Self::RELEASE_BUFFER);
                }
            } else if slot_name == "vectorcall" {
                quote_spanned! { span =>
                    slots.#slot_ident.store(Some(Self::#ident as _));
                    slots.flags.insert(::rustpython_vm::types::PyTypeFlags::HAVE_VECTORCALL);
                }
            } else if POINTER_SLOTS.contains(&slot_name.as_str()) {
                quote_spanned! { span =>
                    slots.#slot_ident.store(Some(PointerSlot::from(Self::#ident())));
                }
            } else if STATIC_GEN_SLOTS.contains(&slot_name.as_str()) {
                quote_spanned! { span =>
                    slots.#slot_ident = Self::#ident().into();
                }
            } else {
                quote_spanned! { span =>
                    slots.#slot_ident.store(Some(Self::#ident as _));
                }
            }
        };

        if matches!(slot_name.as_str(), "str" | "repr") {
            args.context
                .add_string_slot_doc(&format!("__{slot_name}__"), args.attrs, args.cfgs);
        }
        let pyname = format!("(slot {slot_name})");
        args.context.extend_slots_items.add_item(
            ident.clone(),
            vec![pyname],
            args.cfgs.to_vec(),
            tokens,
            2,
        );

        Ok(())
    }
}

impl<Item> ImplItem<Item> for AttributeItem
where
    Item: ItemLike + ToTokens,
{
    fn gen_impl_item(&self, args: ImplItemArgs<'_, Item>) -> Result<()> {
        let cfgs = args.cfgs.to_vec();
        let attr = args.attrs.remove(self.index());

        let get_py_name = |attr: &Attribute, ident: &Ident| -> Result<_> {
            let item_meta = SimpleItemMeta::from_attr(ident.clone(), attr)?;
            let py_name = item_meta.simple_name()?;
            Ok(py_name)
        };
        let (ident, py_name, tokens) =
            if args.item.function_or_method().is_ok() || args.item.constant().is_ok() {
                let ident = args.item.get_ident().unwrap();
                let py_name = get_py_name(&attr, ident)?;

                let value = if args.item.constant().is_ok() {
                    // TODO: ctx.new_value
                    quote_spanned!(ident.span() => ctx.new_int(Self::#ident).into())
                } else {
                    quote_spanned!(ident.span() => Self::#ident(ctx))
                };
                (
                    ident,
                    py_name.clone(),
                    quote! {
                        class.set_str_attr(#py_name, #value, ctx);
                    },
                )
            } else {
                return Err(self.new_syn_error(
                    args.item.span(),
                    "can only be on a const or an associated method without argument",
                ));
            };

        args.context
            .attribute_items
            .add_item(ident.clone(), vec![py_name], cfgs, tokens, 1);

        Ok(())
    }
}

impl<Item> ImplItem<Item> for ExtendClassItem
where
    Item: ItemLike + ToTokens,
{
    fn gen_impl_item(&self, args: ImplItemArgs<'_, Item>) -> Result<()> {
        args.attrs.remove(self.index());

        let ident = &args
            .item
            .function_or_method()
            .map_err(|_| self.new_syn_error(args.item.span(), "can only be on a method"))?
            .sig()
            .ident;

        args.context.class_extensions.push(quote! {
            Self::#ident(ctx, class);
        });

        Ok(())
    }
}

impl<Item> ImplItem<Item> for MemberItem
where
    Item: ItemLike + ToTokens,
{
    fn gen_impl_item(&self, args: ImplItemArgs<'_, Item>) -> Result<()> {
        Err(self.new_syn_error(
            args.item.span(),
            "belongs on a payload field, not in an impl. Put #[pymember(...)] on the struct field",
        ))
    }
}

#[derive(Default)]
struct MethodNursery {
    items: Vec<MethodNurseryItem>,
}

struct MethodNurseryItem {
    py_name: String,
    cfgs: Vec<Attribute>,
    ident: Ident,
    raw: bool,
    coexist: bool,
    doc: TokenStream,
    doc_body_pending: TokenStream,
    attr_name: AttrName,
}

impl MethodNursery {
    fn add_item(&mut self, item: MethodNurseryItem) {
        self.items.push(item);
    }

    fn validate(&mut self) -> Result<()> {
        let mut name_set = HashSet::new();
        for item in &self.items {
            if !name_set.insert((&item.py_name, &item.cfgs)) {
                bail_span!(item.ident, "duplicate method name `{}`", item.py_name);
            }
        }
        Ok(())
    }
}

impl ToTokens for MethodNursery {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let mut inner_tokens = TokenStream::new();
        for item in &self.items {
            let py_name = &item.py_name;
            let ident = &item.ident;
            let cfgs = &item.cfgs;
            let doc = &item.doc;
            let doc_body_pending = &item.doc_body_pending;
            let binding_flags = match &item.attr_name {
                AttrName::Method => {
                    quote! { rustpython_vm::function::PyMethodFlags::METHOD }
                }
                AttrName::ClassMethod => {
                    quote! { rustpython_vm::function::PyMethodFlags::CLASS }
                }
                AttrName::StaticMethod => {
                    quote! { rustpython_vm::function::PyMethodFlags::STATIC }
                }
                _ => unreachable!(),
            };
            let coexist_flags = if item.coexist {
                quote! { | rustpython_vm::function::PyMethodFlags::COEXIST.bits() }
            } else {
                quote! {}
            };
            let flags = quote! {
                rustpython_vm::function::PyMethodFlags::from_bits_retain(
                    (#binding_flags).bits() #coexist_flags
                )
            };
            // TODO: intern
            // let py_name = if py_name.starts_with("__") && py_name.ends_with("__") {
            //     let name_ident = Ident::new(&py_name, ident.span());
            //     quote_spanned! { ident.span() => ctx.names.#name_ident }
            // } else {
            //     quote_spanned! { ident.span() => #py_name }
            // };
            let method_new = if item.raw {
                quote!(new_raw_const)
            } else {
                quote!(new_const)
            };
            let function = if !item.raw && !matches!(item.attr_name, AttrName::StaticMethod) {
                quote!(rustpython_vm::function::ReceiverFunction(Self::#ident))
            } else {
                quote!(Self::#ident)
            };
            inner_tokens.extend(quote! [
                #(#cfgs)*
                {
                    let mut def = rustpython_vm::function::PyMethodDef::#method_new(
                        #py_name,
                        #function,
                        #flags,
                        #doc,
                    );
                    ::rustpython_vm::__cfg_doc!({
                        def.doc_body_pending = #doc_body_pending;
                    } else {});
                    def
                },
            ]);
        }
        let array: TokenTree = Group::new(Delimiter::Bracket, inner_tokens).into();
        tokens.extend([array]);
    }
}

#[derive(Default)]
struct GetSetEntry {
    getter: Option<Ident>,
    setter: Option<Ident>,
    doc: Option<String>,
}

#[derive(Default)]
struct GetSetNursery {
    // Keeps source order, which becomes the order of the class namespace.
    map: IndexMap<(String, Vec<Attribute>), GetSetEntry>,
    validated: bool,
    class_ty: Option<syn::Type>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum GetSetItemKind {
    Get,
    Set,
}

impl GetSetNursery {
    fn add_item(
        &mut self,
        name: &str,
        cfgs: Vec<Attribute>,
        kind: GetSetItemKind,
        item_ident: Ident,
        doc: Option<String>,
    ) -> Result<()> {
        assert!(!self.validated, "new item is not allowed after validation");
        // Note: Both getter and setter can have #[cfg], but they must have matching cfgs
        // since the map key is (name, cfgs). This ensures getter and setter are paired correctly.
        let entry = self.map.entry((name.to_string(), cfgs)).or_default();
        let func = match kind {
            GetSetItemKind::Get => &mut entry.getter,
            GetSetItemKind::Set => &mut entry.setter,
        };
        if func.is_some() {
            bail_span!(
                item_ident,
                "Multiple property accessors with name '{}'",
                name
            );
        }
        *func = Some(item_ident);
        if matches!(kind, GetSetItemKind::Get)
            && let Some(doc) = doc
        {
            entry.doc = Some(doc);
        }
        Ok(())
    }

    fn validate(&mut self) -> Result<()> {
        let mut errors = Vec::new();

        for ((name, _cfgs), entry) in &self.map {
            if entry.getter.is_none() {
                errors.push(err_span!(
                    entry.setter.as_ref().unwrap(),
                    "GetSet '{}' is missing a getter",
                    name
                ));
            };
        }

        errors.into_result()?;
        self.validated = true;
        Ok(())
    }
}

impl ToTokens for GetSetNursery {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        assert!(self.validated, "Call `validate()` before token generation");
        let properties = self.map.iter().map(|((name, cfgs), entry)| {
            let getter = entry.getter.as_ref().unwrap();
            let setter = match &entry.setter {
                Some(setter) => quote_spanned! { setter.span() => .with_set(Self::#setter)},
                None => quote! {},
            };
            let doc = attr_doc_expr(self.class_ty.as_ref(), name, entry.doc.clone());
            quote_spanned! { getter.span() =>
                #( #cfgs )*
                {
                    const DOC: ::rustpython_vm::function::ItemDoc = #doc;
                    let mut getset = ::rustpython_vm::builtins::PyGetSet::new(#name, class, ctx)
                        .with_get(Self::#getter)
                        #setter;
                    if DOC.text.is_some() || DOC.len != 0 {
                        getset = getset.with_doc(DOC);
                    }
                    class.set_str_attr(
                        #name,
                        ::rustpython_vm::PyPayload::into_ref(getset, ctx),
                        ctx,
                    );
                }
            }
        });
        tokens.extend(properties);
    }
}

struct MethodItemMeta(ItemMetaInner);

impl ItemMeta for MethodItemMeta {
    const ALLOWED_NAMES: &'static [&'static str] = &[
        "name",
        "raw",
        "coexist",
        "text_signature",
        "drop_kwargs_when_new_overridden",
    ];

    fn from_inner(inner: ItemMetaInner) -> Self {
        Self(inner)
    }

    fn inner(&self) -> &ItemMetaInner {
        &self.0
    }
}

impl MethodItemMeta {
    fn raw(&self) -> Result<bool> {
        self.inner()._bool("raw")
    }

    fn coexist(&self) -> Result<bool> {
        self.inner()._bool("coexist")
    }

    fn drop_kwargs_when_new_overridden(&self) -> Result<bool> {
        self.inner()._bool("drop_kwargs_when_new_overridden")
    }

    fn method_name(&self) -> Result<String> {
        let inner = self.inner();
        let name = inner._optional_str("name")?;
        Ok(if let Some(name) = name {
            name
        } else {
            inner.item_name()
        })
    }
}

struct GetSetItemMeta(ItemMetaInner);

impl ItemMeta for GetSetItemMeta {
    const ALLOWED_NAMES: &'static [&'static str] = &["name", "setter"];

    fn from_inner(inner: ItemMetaInner) -> Self {
        Self(inner)
    }

    fn inner(&self) -> &ItemMetaInner {
        &self.0
    }
}

impl GetSetItemMeta {
    fn getset_name(&self) -> Result<(String, GetSetItemKind)> {
        let inner = self.inner();
        let kind = if inner._bool("setter")? {
            GetSetItemKind::Set
        } else {
            GetSetItemKind::Get
        };
        let name = inner._optional_str("name")?;
        let py_name = if let Some(name) = name {
            name
        } else {
            let sig_name = inner.item_name();
            let extract_prefix_name = |prefix, item_typ| {
                if let Some(name) = sig_name.strip_prefix(prefix) {
                    if name.is_empty() {
                        Err(err_span!(
                            inner.meta_ident,
                            r#"A #[{}({typ})] fn with a {prefix}* name must \
                             have something after "{prefix}""#,
                            inner.meta_name(),
                            typ = item_typ,
                            prefix = prefix
                        ))
                    } else {
                        Ok(name.to_owned())
                    }
                } else {
                    Err(err_span!(
                        inner.meta_ident,
                        r#"A #[{}(setter)] fn must either have a `name` \
                         parameter or a fn name along the lines of "set_*""#,
                        inner.meta_name()
                    ))
                }
            };
            match kind {
                GetSetItemKind::Get => sig_name,
                GetSetItemKind::Set => extract_prefix_name("set_", "setter")?,
            }
        };
        Ok((py_name, kind))
    }
}

struct SlotItemMeta(ItemMetaInner);

impl ItemMeta for SlotItemMeta {
    const ALLOWED_NAMES: &'static [&'static str] = &[]; // not used

    fn from_nested<I>(item_ident: Ident, meta_ident: Ident, mut nested: I) -> Result<Self>
    where
        I: core::iter::Iterator<Item = NestedMeta>,
    {
        let meta_map = if let Some(nested_meta) = nested.next() {
            if let NestedMeta::Meta(meta) = nested_meta {
                Some(
                    core::iter::once(&("name".to_owned(), (0, meta)))
                        .cloned()
                        .collect(),
                )
            } else {
                None
            }
        } else {
            Some(HashMap::default())
        };
        let (Some(meta_map), None) = (meta_map, nested.next()) else {
            bail_span!(
                meta_ident,
                "#[pyslot] must be of the form #[pyslot] or #[pyslot(slot_name)]"
            )
        };
        Ok(Self::from_inner(ItemMetaInner {
            item_ident,
            meta_ident,
            meta_map,
        }))
    }

    fn from_inner(inner: ItemMetaInner) -> Self {
        Self(inner)
    }

    fn inner(&self) -> &ItemMetaInner {
        &self.0
    }
}

impl SlotItemMeta {
    fn slot_name(&self) -> Result<Ident> {
        let inner = self.inner();
        let method_name = if let Some((_, meta)) = inner.meta_map.get("name") {
            match meta {
                Meta::Path(path) => path.get_ident().cloned(),
                _ => None,
            }
        } else {
            let ident_str = self.inner().item_name();
            // Convert to lowercase to handle both SLOT_NEW and slot_new
            let ident_lower = ident_str.to_lowercase();
            let name = if let Some(stripped) = ident_lower.strip_prefix("slot_") {
                proc_macro2::Ident::new(stripped, inner.item_ident.span())
            } else {
                inner.item_ident.clone()
            };
            Some(name)
        };
        let method_name = method_name.ok_or_else(|| {
            err_span!(
                inner.meta_ident,
                "#[pyslot] must be of the form #[pyslot] or #[pyslot(slot_name)]",
            )
        })?;

        // Strip double underscores from slot names like __init__ -> init
        let method_name_str = method_name.to_string();
        let slot_name = if method_name_str.starts_with("__")
            && method_name_str.ends_with("__")
            && method_name_str.len() > 4
        {
            &method_name_str[2..method_name_str.len() - 2]
        } else {
            &method_name_str
        };

        Ok(proc_macro2::Ident::new(slot_name, slot_name.span()))
    }
}

struct MemberItemMeta(ItemMetaInner);

impl ItemMeta for MemberItemMeta {
    const ALLOWED_NAMES: &'static [&'static str] = &[
        "type",
        "writable",
        "audit_read",
        "name",
        "path",
        "transparent",
        "doc",
        "offset",
    ];

    fn from_inner(inner: ItemMetaInner) -> Self {
        Self(inner)
    }

    fn inner(&self) -> &ItemMetaInner {
        &self.0
    }
}

impl MemberItemMeta {
    fn explicit_name(&self) -> Result<Option<String>> {
        self.inner()._optional_str("name")
    }

    fn member_kind(&self) -> Result<Option<String>> {
        let kind = self.inner()._optional_str("type")?;
        if let Some(value) = &kind {
            let span = self
                .inner()
                .meta_map
                .get("type")
                .map_or_else(|| self.inner().meta_ident.span(), |(_, meta)| meta.span());
            match value.as_str() {
                "object_ex" => {}
                "object" | "bool" | "double" | "int" | "uint" | "py_ssize_t" => {
                    return Err(syn::Error::new(
                        span,
                        format!(
                            "member kind is inferred from the field type; remove `type = \"{value}\"`"
                        ),
                    ));
                }
                other => {
                    return Err(syn::Error::new(
                        span,
                        format!("unknown member type '{other}'"),
                    ));
                }
            }
        }
        Ok(kind)
    }

    fn path_tokens(&self) -> Result<Option<TokenStream>> {
        let inner = self.inner();
        let Some(value) = inner._optional_str("path")? else {
            return Ok(None);
        };
        let span = inner
            .meta_map
            .get("path")
            .map_or_else(|| inner.meta_ident.span(), |(_, meta)| meta.span());
        parse_member_subpath(&value, span).map(Some)
    }

    fn writable(&self) -> Result<bool> {
        self.inner()._bool("writable")
    }

    fn transparent(&self) -> Result<bool> {
        self.inner()._bool("transparent")
    }

    fn audit_read(&self) -> Result<bool> {
        self.inner()._bool("audit_read")
    }

    fn offset_tokens(&self) -> Result<Option<TokenStream>> {
        let Some((_, meta)) = self.inner().meta_map.get("offset") else {
            return Ok(None);
        };
        let Meta::NameValue(name_value) = meta else {
            return Err(syn::Error::new(
                meta.span(),
                "#[pymember(offset = ...)] must be an expression",
            ));
        };
        Ok(Some(name_value.value.to_token_stream()))
    }

    /// `doc = false` suppresses the stored docstring. The member docstring is
    /// the field's `///` comment (or the `///` lines immediately above a
    /// struct-level `#[pymember]`). A string `doc` is rejected.
    fn suppress_doc(&self) -> Result<bool> {
        let Some((_, meta)) = self.inner().meta_map.get("doc") else {
            return Ok(false);
        };
        match meta {
            Meta::NameValue(syn::MetaNameValue {
                value:
                    syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Bool(lit),
                        ..
                    }),
                ..
            }) if !lit.value => Ok(true),
            _ => Err(syn::Error::new(
                meta.span(),
                "#[pymember] docstring is the `///` comment; only `doc = false` is accepted",
            )),
        }
    }
}

fn parse_member_subpath(value: &str, span: Span) -> Result<TokenStream> {
    if value.is_empty() {
        return Err(syn::Error::new(
            span,
            "#[pymember(path = ...)] must name a subfield",
        ));
    }
    let stream: TokenStream = value.parse().map_err(|err| syn::Error::new(span, err))?;
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    if trees.is_empty() {
        return Err(syn::Error::new(
            span,
            "#[pymember(path = ...)] must name a subfield",
        ));
    }
    let mut expect_ident = true;
    for tree in &trees {
        match tree {
            TokenTree::Ident(_) if expect_ident => expect_ident = false,
            TokenTree::Punct(punct) if !expect_ident && punct.as_char() == '.' => {
                expect_ident = true;
            }
            _ => {
                return Err(syn::Error::new(
                    span,
                    "#[pymember(path = ...)] must be a field path",
                ));
            }
        }
    }
    if expect_ident {
        return Err(syn::Error::new(
            span,
            "#[pymember(path = ...)] must be a field path",
        ));
    }
    Ok(trees.into_iter().collect())
}

struct BuiltMember {
    name: String,
    cfgs: Vec<Attribute>,
    kind: TokenStream,
    offset: TokenStream,
    flags: TokenStream,
    doc: TokenStream,
    check: TokenStream,
    span: Span,
}

fn is_doc_attr(attr: &Attribute) -> bool {
    attr.path().is_ident("doc")
}

fn doc_attr_line(attr: &Attribute) -> Option<String> {
    let syn::Meta::NameValue(name_value) = &attr.meta else {
        return None;
    };
    let syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(lit),
        ..
    }) = &name_value.value
    else {
        return None;
    };
    Some(lit.value().trim().to_owned())
}

/// `#[pymember]` on a struct has no field. `///` lines placed immediately
/// above that attribute (after any other attribute) are its docstring and are
/// removed so they are not also the class docstring. Several struct-level
/// members each take the `///` lines directly above them.
fn split_struct_pymembers(attrs: &mut Vec<Attribute>) -> Vec<(Attribute, Option<String>)> {
    let mut kept = Vec::with_capacity(attrs.len());
    let mut members = Vec::new();
    let mut pending_docs = Vec::new();
    let mut pending_doc_attrs = Vec::new();
    for attr in attrs.drain(..) {
        if is_doc_attr(&attr)
            && let Some(text) = doc_attr_line(&attr)
        {
            pending_docs.push(text);
            pending_doc_attrs.push(attr);
            continue;
        }
        if attr.path().is_ident("pymember") {
            let doc = if pending_docs.is_empty() {
                None
            } else {
                Some(pending_docs.join("\n")).filter(|doc| !doc.is_empty())
            };
            pending_docs.clear();
            pending_doc_attrs.clear();
            members.push((attr, doc));
            continue;
        }
        kept.append(&mut pending_doc_attrs);
        pending_docs.clear();
        kept.push(attr);
    }
    kept.append(&mut pending_doc_attrs);
    *attrs = kept;
    members
}

fn split_pymember_attrs(attrs: &mut Vec<Attribute>) -> Vec<Attribute> {
    let mut kept = Vec::with_capacity(attrs.len());
    let mut members = Vec::new();
    for attr in attrs.drain(..) {
        if attr.path().is_ident("pymember") {
            members.push(attr);
        } else {
            kept.push(attr);
        }
    }
    *attrs = kept;
    members
}

fn field_cfg_attrs(attrs: &[Attribute]) -> Result<Vec<Attribute>> {
    let mut cfgs = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("cfg") {
            if !matches!(attr.meta, syn::Meta::List(_)) {
                return Err(syn::Error::new(
                    attr.span(),
                    "#[cfg] on a #[pymember] field must have a predicate",
                ));
            }
            cfgs.push(attr.clone());
        }
    }
    Ok(cfgs)
}

fn cfg_not_all(cfgs: &[Attribute]) -> TokenStream {
    let preds = cfgs.iter().map(|attr| match &attr.meta {
        syn::Meta::List(list) => list.tokens.clone(),
        _ => quote!(all()),
    });
    quote!(#[cfg(not(all(#(#preds),*)))] )
}

fn member_kind_tokens(
    kind: Option<&str>,
    field_tokens: Option<&TokenStream>,
    span: Span,
) -> Result<TokenStream> {
    let Some(field_tokens) = field_tokens else {
        let name = match kind {
            None => "Object",
            Some("object_ex") => "ObjectEx",
            Some(other) => {
                return Err(syn::Error::new(
                    span,
                    format!("unknown member type '{other}'"),
                ));
            }
        };
        let ident = Ident::new(name, span);
        return Ok(quote!(::rustpython_vm::builtins::descriptor::MemberKind::#ident));
    };
    let inferred = quote_spanned! { span =>
        ::rustpython_vm::builtins::descriptor::member_kind_of(
            |payload: &Self| &payload.#field_tokens,
        )
    };
    let kind = match kind {
        None => inferred,
        Some("object_ex") => quote_spanned! { span =>
            {
                let inferred = #inferred;
                ::core::assert!(
                    matches!(
                        inferred,
                        ::rustpython_vm::builtins::descriptor::MemberKind::Object
                    ),
                    "`type = \"object_ex\"` requires an object field",
                );
                ::rustpython_vm::builtins::descriptor::MemberKind::ObjectEx
            }
        },
        Some(other) => {
            return Err(syn::Error::new(
                span,
                format!("unknown member type '{other}'"),
            ));
        }
    };
    Ok(kind)
}

fn member_layout_tokens(readonly: bool) -> TokenStream {
    let name = if readonly {
        "MemberLayout"
    } else {
        "MemberCell"
    };
    let ident = Ident::new(name, Span::call_site());
    quote!(::rustpython_vm::builtins::descriptor::#ident)
}

fn member_flag_tokens(readonly: bool, audit_read: bool) -> TokenStream {
    match (readonly, audit_read) {
        (false, false) => {
            quote!(::rustpython_vm::builtins::descriptor::PyMemberFlags::empty())
        }
        (true, false) => {
            quote!(::rustpython_vm::builtins::descriptor::PyMemberFlags::READONLY)
        }
        (false, true) => {
            quote!(::rustpython_vm::builtins::descriptor::PyMemberFlags::AUDIT_READ)
        }
        (true, true) => quote!(
            ::rustpython_vm::builtins::descriptor::PyMemberFlags::READONLY
                .union(::rustpython_vm::builtins::descriptor::PyMemberFlags::AUDIT_READ)
        ),
    }
}

fn member_atomic_flag(field_tokens: &TokenStream) -> TokenStream {
    quote! {
        if ::rustpython_vm::builtins::descriptor::member_atomic_of(
            |payload: &Self| &payload.#field_tokens,
        ) {
            ::rustpython_vm::builtins::descriptor::PyMemberFlags::ATOMIC
        } else {
            ::rustpython_vm::builtins::descriptor::PyMemberFlags::empty()
        }
    }
}

fn build_member(
    attr: &Attribute,
    field: Option<(&syn::Field, usize)>,
    cfgs: &[Attribute],
    class_ty: &syn::Type,
    rust_doc: Option<String>,
    seen: &mut Vec<(String, Vec<Attribute>)>,
) -> Result<BuiltMember> {
    let fallback_ident = field
        .and_then(|(field, _)| field.ident.clone())
        .unwrap_or_else(|| Ident::new("member", attr.span()));
    let meta = MemberItemMeta::from_attr(fallback_ident, attr)?;
    let explicit_name = meta.explicit_name()?;
    let name = if let Some(name) = explicit_name {
        name
    } else if let Some((field, _)) = field {
        field
            .ident
            .as_ref()
            .map(|ident| ident.to_string())
            .ok_or_else(|| {
                syn::Error::new(
                    attr.span(),
                    "#[pymember] on an unnamed field requires `name`",
                )
            })?
    } else {
        return Err(syn::Error::new(
            attr.span(),
            "#[pymember] on a struct requires `name`",
        ));
    };
    if seen
        .iter()
        .any(|(seen_name, seen_cfgs)| seen_name == &name && seen_cfgs == cfgs)
    {
        return Err(syn::Error::new(
            attr.span(),
            format!("Multiple members with name '{name}'"),
        ));
    }
    seen.push((name.clone(), cfgs.to_vec()));

    let kind = meta.member_kind()?;
    let path = meta.path_tokens()?;
    let readonly = !meta.writable()?;
    let audit_read = meta.audit_read()?;
    let offset_expr = meta.offset_tokens()?;
    if field.is_some() && offset_expr.is_some() {
        return Err(syn::Error::new(
            attr.span(),
            "#[pymember(offset = ...)] is only valid on a struct, not on a field",
        ));
    }
    if field.is_none() && path.is_some() {
        return Err(syn::Error::new(
            attr.span(),
            "#[pymember(path = ...)] is only valid on a field",
        ));
    }
    let transparent = meta.transparent()?;
    if transparent && path.is_none() {
        return Err(syn::Error::new(
            attr.span(),
            "#[pymember(transparent)] is only valid with `path`",
        ));
    }
    let (offset, check, kind_tokens, atomic_flag) = if let Some((field, index)) = field {
        let index_tokens = match &field.ident {
            Some(ident) => ident.to_token_stream(),
            None => syn::Index::from(index).into_token_stream(),
        };
        let field_tokens = if let Some(path) = &path {
            quote!(#index_tokens.#path)
        } else {
            index_tokens.clone()
        };
        // `offset_of!` and `addr_of!` do not look through `Deref`, so the
        // subfields of a transparent wrapper are named on the wrapped type.
        let (field_offset, field_ptr) = if transparent {
            let field_ty = &field.ty;
            let inner_ty =
                quote!(<#field_ty as ::rustpython_vm::builtins::descriptor::MemberWrapper>::Inner);
            (
                quote! {
                    (::core::mem::offset_of!(Self, #index_tokens)
                        + ::core::mem::offset_of!(#inner_ty, #path))
                },
                quote! {
                    core::ptr::addr_of!(
                        (*core::ptr::addr_of!((*payload).#index_tokens).cast::<#inner_ty>()).#path
                    )
                },
            )
        } else {
            (
                quote!(::core::mem::offset_of!(Self, #field_tokens)),
                quote!(core::ptr::addr_of!((*payload).#field_tokens)),
            )
        };
        let offset = quote_spanned! { attr.span() =>
            ::rustpython_vm::object::payload_offset::<Self>() as isize
                + #field_offset as isize
        };
        let layout = member_layout_tokens(readonly);
        let atomic_flag = member_atomic_flag(&field_tokens);
        // Writable fields must implement `MemberCell`, which only atomic
        // storage does. That bound is the check.
        let check = quote_spanned! { attr.span() =>
            let _ = |payload: *const Self| {
                fn assert_member_field<T: #layout>(_: *const T) {}
                // SAFETY: `payload` is not dereferenced. `addr_of`
                // only names the field so its type can be checked.
                let field = unsafe { #field_ptr };
                assert_member_field(field);
            };
        };
        let kind_tokens = member_kind_tokens(kind.as_deref(), Some(&field_tokens), attr.span())?;
        (offset, check, kind_tokens, atomic_flag)
    } else {
        let Some(offset_expr) = offset_expr else {
            return Err(syn::Error::new(
                attr.span(),
                "#[pymember] on a struct requires `offset`",
            ));
        };
        let kind_tokens = member_kind_tokens(kind.as_deref(), None, attr.span())?;
        (
            offset_expr,
            quote!(),
            kind_tokens,
            quote!(::rustpython_vm::builtins::descriptor::PyMemberFlags::empty()),
        )
    };
    let doc = if meta.suppress_doc()? {
        quote!(::rustpython_vm::function::ItemDoc::NONE)
    } else {
        attr_doc_expr(Some(class_ty), &name, rust_doc)
    };
    let base_flags = member_flag_tokens(readonly, audit_read);
    Ok(BuiltMember {
        name,
        cfgs: cfgs.to_vec(),
        kind: kind_tokens,
        offset,
        flags: quote!(#base_flags.union(#atomic_flag)),
        doc,
        check,
        span: attr.span(),
    })
}

fn emit_member_table(
    ident: &Ident,
    members: &[BuiltMember],
) -> (TokenStream, TokenStream, TokenStream) {
    if members.is_empty() {
        return (quote!(&[]), quote!(), quote!());
    }
    let mut parts = TokenStream::new();
    let mut checks = TokenStream::new();
    let mut names = Vec::new();
    for (index, member) in members.iter().enumerate() {
        let const_name = Ident::new(&format!("__PYMEMBER_{index}"), member.span);
        let cfgs = &member.cfgs;
        let not_cfg = cfg_not_all(cfgs);
        let kind = &member.kind;
        let offset = &member.offset;
        let flags = &member.flags;
        let doc = &member.doc;
        let name = &member.name;
        let check = &member.check;
        parts.extend(quote_spanned! { member.span =>
            #(#cfgs)*
            const #const_name: &'static [::rustpython_vm::builtins::descriptor::PyMemberSpec] = &[
                ::rustpython_vm::builtins::descriptor::PyMemberSpec {
                    name: #name,
                    kind: #kind,
                    offset: #offset,
                    flags: #flags,
                    doc: #doc,
                },
            ];
            #not_cfg
            const #const_name: &'static [::rustpython_vm::builtins::descriptor::PyMemberSpec] = &[];
        });
        if !check.is_empty() {
            checks.extend(quote_spanned! { member.span =>
                #(#cfgs)*
                #check
            });
        }
        names.push(const_name);
    }
    let len_terms = names.iter().map(|name| quote!(#ident::#name.len()));
    let members_expr = quote! {
        &::rustpython_vm::builtins::descriptor::PyMemberSpec::concat::<{ #(#len_terms)+* }>(
            &[#(#ident::#names),*],
        )
    };
    let parts_impl = quote! {
        impl #ident {
            #parts
        }
    };
    (members_expr, parts_impl, checks)
}

fn extract_py_members(item: &mut Item) -> Result<(TokenStream, TokenStream, TokenStream)> {
    let Item::Struct(item_struct) = item else {
        return Ok((quote!(&[]), quote!(), quote!()));
    };
    let struct_ident = item_struct.ident.clone();
    let class_ty: syn::Type = syn::parse_quote!(#struct_ident);
    let mut seen = Vec::new();
    let mut built = Vec::new();
    for (attr, rust_doc) in split_struct_pymembers(&mut item_struct.attrs) {
        built.push(build_member(
            &attr,
            None,
            &[],
            &class_ty,
            rust_doc,
            &mut seen,
        )?);
    }
    let field_count = match &item_struct.fields {
        syn::Fields::Named(fields) => fields.named.len(),
        syn::Fields::Unnamed(fields) => fields.unnamed.len(),
        syn::Fields::Unit => 0,
    };
    for index in 0..field_count {
        let field = match &mut item_struct.fields {
            syn::Fields::Named(fields) => &mut fields.named[index],
            syn::Fields::Unnamed(fields) => &mut fields.unnamed[index],
            syn::Fields::Unit => unreachable!(),
        };
        let cfgs = field_cfg_attrs(&field.attrs)?;
        // Every #[pymember] on the field shares that field's `///` comment.
        let rust_doc = field.attrs.doc().filter(|doc| !doc.is_empty());
        let attrs = split_pymember_attrs(&mut field.attrs);
        for attr in &attrs {
            built.push(build_member(
                attr,
                Some((field, index)),
                &cfgs,
                &class_ty,
                rust_doc.clone(),
                &mut seen,
            )?);
        }
    }
    Ok(emit_member_table(&struct_ident, &built))
}

struct ExtractedImplAttrs {
    payload: Option<Ident>,
    flags: TokenStream,
    with_impl: TokenStream,
    with_method_defs: Vec<TokenStream>,
    with_slots: TokenStream,
    with_string_slot_docs: Vec<TokenStream>,
    itemsize: Option<syn::Expr>,
    sig_constructor: bool,
    sig_structseq: bool,
    instance_text_signature: bool,
}

fn extract_impl_attrs(attr: PunctuatedNestedMeta, item: &Ident) -> Result<ExtractedImplAttrs> {
    let mut withs = Vec::new();
    let mut with_method_defs = Vec::new();
    let mut with_slots = Vec::new();
    let mut with_string_slot_docs = Vec::new();
    let mut flag_elems = Vec::new();
    let mut payload = None;
    let mut itemsize = None;
    let mut has_constructor = false;
    let mut has_structseq = false;
    let mut has_callable = false;
    let mut instance_text_signature = false;

    for attr in attr {
        match attr {
            NestedMeta::Meta(Meta::List(list)) => {
                let nested = nested_meta(&list)?;
                let path = &list.path;
                if path.is_ident("with") {
                    for meta in nested {
                        let NestedMeta::Meta(Meta::Path(path)) = &meta else {
                            bail_span!(meta, "#[pyclass(with(...))] arguments must be paths")
                        };
                        let (extend_class, method_defs, extend_slots, string_slot_doc) = if path
                            .is_ident("PyRef")
                            || path.is_ident("Py")
                        {
                            // special handling for PyRef
                            (
                                quote!(#path::<Self>::__extend_py_class),
                                quote!(#path::<Self>::__OWN_METHOD_DEFS),
                                quote!(#path::<Self>::__extend_slots),
                                quote!(#path::<Self>::__string_slot_doc),
                            )
                        } else {
                            if path.is_ident("DefaultConstructor") {
                                bail_span!(
                                    meta,
                                    "Try `#[pyclass(with(Constructor, ...))]` instead of `#[pyclass(with(DefaultConstructor, ...))]`. DefaultConstructor implicitly implements Constructor."
                                )
                            }
                            if path.is_ident("Initializer") {
                                bail_span!(
                                    meta,
                                    "`with(Initializer)` is no longer supported. Define `#[pymethod] fn __init__(zelf: &Py<Self>, args: Args, vm: &VirtualMachine) -> PyResult<()>` for typed arguments, or `#[pyslot] fn slot_init(zelf: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult<()>` for raw FuncArgs."
                                )
                            }
                            if path.is_ident("Destructor") {
                                bail_span!(
                                    meta,
                                    "`with(Destructor)` is no longer supported. Define `#[pymethod] fn __del__(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<()>` or use `#[pyslot] fn slot_del(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()>`."
                                )
                            }
                            (
                                quote!(<Self as #path>::__extend_py_class),
                                quote!(<Self as #path>::__OWN_METHOD_DEFS),
                                quote!(<Self as #path>::__extend_slots),
                                quote!(<Self as #path>::__string_slot_doc),
                            )
                        };
                        if path.is_ident("Callable") {
                            has_callable = true;
                        }
                        if path.is_ident("Constructor") {
                            has_constructor = true;
                        } else if path.is_ident("PyStructSequence") {
                            has_structseq = true;
                        }
                        let item_span = item.span().resolved_at(Span::call_site());
                        withs.push(quote_spanned! { path.span() =>
                            #extend_class(ctx, class);
                        });
                        with_method_defs.push(method_defs);
                        // For Constructor, directly set the slot instead of calling
                        // __extend_slots. This ensures that the trait impl's override
                        // (e.g., slot_new in impl Constructor) is used, not the trait's
                        // default implementation.
                        let slot_code = if path.is_ident("Constructor") {
                            quote_spanned! { item_span =>
                                slots.new.store(Some(<Self as ::rustpython_vm::types::Constructor>::slot_new as _));
                                slots.static_c_slots.store(Some(
                                    &<Self as ::rustpython_vm::types::HasStaticCSlots>::TABLE,
                                ));
                            }
                        } else {
                            quote_spanned! { item_span =>
                                #extend_slots(slots);
                            }
                        };
                        with_slots.push(slot_code);
                        if !path.is_ident("Constructor") {
                            with_string_slot_docs.push(string_slot_doc);
                        }
                    }
                } else if path.is_ident("flags") {
                    for meta in nested {
                        let NestedMeta::Meta(Meta::Path(path)) = meta else {
                            bail_span!(meta, "#[pyclass(flags(...))] arguments should be ident")
                        };
                        let ident = path.get_ident().ok_or_else(|| {
                            err_span!(path, "#[pyclass(flags(...))] arguments should be ident")
                        })?;
                        flag_elems.push(quote_spanned! { ident.span() =>
                            ::rustpython_vm::types::PyTypeFlags::#ident
                        });
                    }
                    flag_elems.push(quote! {
                        ::rustpython_vm::types::PyTypeFlags::IMMUTABLETYPE
                    });
                } else {
                    bail_span!(path, "Unknown pyimpl attribute")
                }
            }
            NestedMeta::Meta(Meta::NameValue(syn::MetaNameValue { path, value, .. })) => {
                if path.is_ident("payload") {
                    if let syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(lit),
                        ..
                    }) = value
                    {
                        payload = Some(Ident::new(&lit.value(), lit.span()));
                    } else {
                        bail_span!(value, "payload must be a string literal")
                    }
                } else if path.is_ident("itemsize") {
                    itemsize = Some(value);
                } else {
                    bail_span!(path, "Unknown pyimpl attribute")
                }
            }
            NestedMeta::Meta(Meta::Path(path)) if path.is_ident("instance_text_signature") => {
                if instance_text_signature {
                    bail_span!(path, "duplicate instance_text_signature")
                }
                instance_text_signature = true;
            }
            attr => bail_span!(attr, "Unknown pyimpl attribute"),
        }
    }

    if instance_text_signature && !has_callable {
        bail_span!(item, "instance_text_signature requires with(Callable)")
    }
    Ok(ExtractedImplAttrs {
        payload,
        flags: quote! {
            ::rustpython_vm::types::PyTypeFlags::from_slice(&[
                #[cfg(debug_assertions)]
                ::rustpython_vm::types::PyTypeFlags::_CREATED_WITH_FLAGS,
                #(#flag_elems),*
            ])
        },
        with_impl: quote! {
            #(#withs)*
        },
        with_method_defs,
        with_slots: quote! {
            #(#with_slots)*
        },
        with_string_slot_docs: with_string_slot_docs.into_iter().rev().collect(),
        itemsize,
        sig_constructor: has_constructor,
        sig_structseq: has_structseq,
        instance_text_signature,
    })
}

// Render in the concrete payload context: stable Rust cannot size this array
// from a generic Callable default. Callable metadata excludes its receiver.
fn instance_signature_getset(payload: &Ident) -> syn::ImplItem {
    parse_quote! {
        #[pygetset]
        fn __text_signature__(_zelf: &::rustpython_vm::Py<#payload>) -> &'static str {
            const PARAMS: Option<&'static [::rustpython_vm::function::Param]> =
                <<#payload as ::rustpython_vm::types::Callable>::Args as ::rustpython_vm::function::FromArgs>::PARAMS;
            const ARGS: &[::rustpython_vm::function::SigArg] = &[
                ::rustpython_vm::function::SigArg {
                    name: "",
                    params: PARAMS,
                    binding_params: PARAMS,
                    force_unpack_keywords: false,
                },
            ];
            const N: usize = {
                assert!(PARAMS.is_some(), "instance_text_signature requires known Callable arguments");
                ::rustpython_vm::function::signature_prefix_len("", ARGS)
            };
            const BYTES: [u8; N] = ::rustpython_vm::function::signature_prefix_bytes::<N>("", ARGS);
            const PREFIX: &str = match ::core::str::from_utf8(&BYTES) {
                Ok(text) => text,
                Err(_) => panic!(),
            };
            // The existing renderer appends the five-byte internal-doc separator.
            &PREFIX[..N - 5]
        }
    }
}

fn init_signature(ty: &impl ToTokens, cfgs: &[Attribute]) -> TokenStream {
    quote_spanned! { ty.span() =>
        #(#cfgs)*
        (
            ::rustpython_vm::function::real_signature(
                <#ty as ::rustpython_vm::function::FromArgs>::PARAMS,
            ),
            <#ty as ::rustpython_vm::function::FromArgs>::TEXT_SIGNATURE,
        ),
    }
}

fn class_internal_doc(
    payload: &Ident,
    init_signature: Option<TokenStream>,
    has_constructor: bool,
    has_structseq: bool,
) -> TokenStream {
    let metadata = |args: TokenStream| {
        quote! {
            (
                ::rustpython_vm::function::real_signature(
                    <#args as ::rustpython_vm::function::FromArgs>::PARAMS,
                ),
                <#args as ::rustpython_vm::function::FromArgs>::TEXT_SIGNATURE,
            )
        }
    };
    let init = if let Some(signature) = init_signature {
        signature
    } else {
        quote!((None, None))
    };
    let ctor = if has_constructor {
        metadata(quote!(<#payload as ::rustpython_vm::types::Constructor>::Args))
    } else {
        quote!((None, None))
    };
    let fallback = if has_structseq {
        quote!(::rustpython_vm::types::STRUCT_SEQUENCE_PARAMS)
    } else {
        quote!(None)
    };
    crate::util::doc_from_signature_args(
        &quote!(NAME),
        quote! {
            if CHOSEN.is_none() && OVERRIDE.is_none() {
                ::rustpython_vm::function::ItemDoc::NONE
            } else {
                <#payload as ::rustpython_vm::class::PyClassDef>::DOC
            }
        },
        quote! {
            const NAME: &str = <#payload as ::rustpython_vm::class::PyClassDef>::NAME;
            const INIT: (Option<&[::rustpython_vm::function::Param]>, Option<&str>) = #init;
            const CTOR: (Option<&[::rustpython_vm::function::Param]>, Option<&str>) = #ctor;
            const SELECTED: (Option<&[::rustpython_vm::function::Param]>, Option<&str>) =
                if INIT.0.is_some() || INIT.1.is_some() { INIT } else { CTOR };
            const CHOSEN: Option<&[::rustpython_vm::function::Param]> = match SELECTED.0 {
                Some(params) => Some(params), None => #fallback,
            };
            const ARGS: &[::rustpython_vm::function::SigArg] = &[
                ::rustpython_vm::function::SigArg {
                    name: "", params: CHOSEN, binding_params: CHOSEN, force_unpack_keywords: false,
                },
            ];
            const OVERRIDE: Option<(&str, Option<&str>)> = match SELECTED.1 {
                Some(text) => Some((text, None)), None => None,
            };
        },
    )
}

fn impl_item_new<Item>(
    index: usize,
    attr_name: AttrName,
) -> Box<dyn ImplItem<Item, AttrName = AttrName>>
where
    Item: ItemLike + ToTokens,
{
    match attr_name {
        attr_name @ (AttrName::Method | AttrName::ClassMethod | AttrName::StaticMethod) => {
            Box::new(MethodItem {
                inner: ContentItemInner { index, attr_name },
            })
        }
        AttrName::GetSet => Box::new(GetSetItem {
            inner: ContentItemInner { index, attr_name },
        }),
        AttrName::Slot => Box::new(SlotItem {
            inner: ContentItemInner { index, attr_name },
        }),
        AttrName::Attr => Box::new(AttributeItem {
            inner: ContentItemInner { index, attr_name },
        }),
        AttrName::ExtendClass => Box::new(ExtendClassItem {
            inner: ContentItemInner { index, attr_name },
        }),
        AttrName::Member => Box::new(MemberItem {
            inner: ContentItemInner { index, attr_name },
        }),
    }
}

fn attrs_to_content_items<F, R>(
    attrs: &[Attribute],
    item_new: F,
) -> Result<(Vec<R>, Vec<Attribute>)>
where
    F: Fn(usize, AttrName) -> R,
{
    let mut cfgs: Vec<Attribute> = Vec::new();
    let mut result = Vec::new();

    let mut iter = attrs.iter().enumerate().peekable();
    while let Some((_, attr)) = iter.peek() {
        // take all cfgs but no py items
        let attr = *attr;
        if let Some(attr_name) = item_attr_name(attr)? {
            if attr_name == "cfg" {
                cfgs.push(attr.clone());
            } else if ALL_ALLOWED_NAMES.contains(&attr_name.as_str()) {
                break;
            }
        }
        iter.next();
    }

    for (i, attr) in iter {
        // take py items but no cfgs
        let Some(attr_name) = item_attr_name(attr)? else {
            continue;
        };
        if attr_name == "cfg" {
            bail_span!(attr, "#[py*] items must be placed under `cfgs`",);
        }
        let attr_name = match AttrName::from_str(attr_name.as_str()) {
            Ok(name) => name,
            Err(wrong_name) => {
                if ALL_ALLOWED_NAMES.contains(&attr_name.as_str()) {
                    bail_span!(attr, "#[pyclass] doesn't accept #[{}]", wrong_name)
                }
                continue;
            }
        };

        result.push(item_new(i, attr_name));
    }
    Ok((result, cfgs))
}

#[allow(dead_code)]
fn parse_vec_ident(
    attr: &[NestedMeta],
    item: &Item,
    index: usize,
    message: &str,
) -> Result<String> {
    Ok(attr
        .get(index)
        .ok_or_else(|| err_span!(item, "We require {} argument to be set", message))?
        .get_ident()
        .ok_or_else(|| {
            err_span!(
                item,
                "We require {} argument to be ident or string",
                message
            )
        })?
        .to_string())
}

#[cfg(test)]
mod text_signature_tests {
    use super::*;
    use quote::quote;

    #[test]
    fn class_doc_reuses_argument_overrides_and_central_docs() {
        for (init, ctor) in [(true, false), (false, true), (true, true)] {
            let init_signature = init.then(|| {
                quote!((
                    ::rustpython_vm::function::real_signature(
                        <ExampleArgs as ::rustpython_vm::function::FromArgs>::PARAMS,
                    ),
                    <ExampleArgs as ::rustpython_vm::function::FromArgs>::TEXT_SIGNATURE,
                ))
            });
            let tokens =
                class_internal_doc(&parse_quote!(Example), init_signature, ctor, false).to_string();
            assert!(tokens.contains("FromArgs > :: TEXT_SIGNATURE"));
            assert!(tokens.contains("PyClassDef > :: DOC"));
            assert!(tokens.contains("offset : BASE . offset"));
            assert!(tokens.contains("text_signature_doc_bytes"));
            assert!(!tokens.contains("SigArg :: implicit"));
        }
    }
}

#[cfg(test)]
mod instance_signature_tests {
    use super::*;
    use syn::parse::Parser;

    fn expand(attrs: &str, item: &str) -> Result<TokenStream> {
        impl_pyclass_impl(
            PunctuatedNestedMeta::parse_terminated.parse_str(attrs)?,
            syn::parse_str(item)?,
        )
    }

    #[test]
    fn instance_signature_is_explicit_and_concrete() {
        let ordinary = expand("with(Callable)", "impl Py<Example> {}").unwrap();
        assert!(!ordinary.to_string().contains("__text_signature__"));
        for item in ["impl Example {}", "impl Py<Example> {}"] {
            let generated = expand("with(Callable), instance_text_signature", item).unwrap();
            syn::parse2::<syn::File>(generated.clone()).unwrap();
            let generated = generated.to_string();
            assert!(!generated.contains("compile_error"), "{generated}");
            assert!(generated.contains("__text_signature__"));
            assert!(generated.contains("< Example as :: rustpython_vm :: types :: Callable >"));
            assert!(generated.contains("signature_prefix_bytes"));
        }
    }

    #[test]
    fn instance_signature_rejects_invalid_optins() {
        for attrs in [
            "instance_text_signature",
            "with(Callable), instance_text_signature, instance_text_signature",
        ] {
            assert!(expand(attrs, "impl Example {}").is_err());
        }
        assert!(
            expand(
                "with(Callable), instance_text_signature",
                "trait Example {}"
            )
            .is_err()
        );
        assert!(expand(
            "with(Callable), instance_text_signature",
            "impl Example { #[pygetset] fn __text_signature__(_zelf: &Py<Self>) -> &'static str { \"()\" } }"
        ).unwrap().to_string().contains("compile_error"));
    }
}

#[cfg(test)]
mod native_slot_tests {
    use super::*;

    #[test]
    fn raw_funcargs_init_is_rejected() {
        let tokens = impl_pyclass_impl(
            parse_quote!(),
            parse_quote! {
                impl Py<Example> {
                    #[pymethod]
                    fn __init__(
                        obj: &PyObject,
                        args: FuncArgs,
                        vm: &VirtualMachine,
                    ) -> PyResult<()> {
                        todo!()
                    }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(tokens.contains("compile_error"));
        assert!(tokens.contains("to register the init slot directly"));
        assert!(!tokens.contains("slots . init . store"));
        assert!(!tokens.contains("invoke_typed_initializer"));
    }

    #[test]
    fn typed_init_installs_slot_and_supplies_class_signature() {
        let items = parse_quote! {
            impl Py<Example> {
                #[pymethod]
                fn __init__(
                    &self,
                    args: ExampleArgs,
                    vm: &VirtualMachine,
                ) -> PyResult<()> {
                    todo!()
                }
            }
        };
        let tokens = impl_pyclass_impl(parse_quote!(flags(BASETYPE)), items)
            .unwrap()
            .to_string();
        assert!(tokens.contains("slots . init . store"));
        assert!(tokens.contains("invoke_typed_initializer :: < Example , ExampleArgs , false >"));
        assert!(tokens.contains("FromArgs > :: PARAMS"));
        assert!(tokens.contains("FromArgs > :: TEXT_SIGNATURE"));
        assert!(tokens.contains("Py :: < Example > :: __INIT_SIGNATURE"));
        assert!(!tokens.contains("IntoPyNativeFn"));
        assert!(!tokens.contains("PyMethodDef :: new_const"));
    }

    #[test]
    fn typed_init_drop_kwargs_when_new_overridden_selects_const() {
        let tokens = impl_pyclass_impl(
            parse_quote!(flags(BASETYPE)),
            parse_quote! {
                impl Py<Example> {
                    #[pymethod(drop_kwargs_when_new_overridden)]
                    fn __init__(
                        &self,
                        args: ExampleArgs,
                        vm: &VirtualMachine,
                    ) -> PyResult<()> {
                        todo!()
                    }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(tokens.contains("invoke_typed_initializer :: < Example , ExampleArgs , true >"));
        assert!(!tokens.contains("invoke_typed_initializer :: < Example , ExampleArgs , false >"));
        assert!(tokens.contains("slots . init . store"));
        assert!(tokens.contains("Py :: < Example > :: __INIT_SIGNATURE"));
    }

    #[test]
    fn drop_kwargs_when_new_overridden_rejects_non_init() {
        let tokens = impl_pyclass_impl(
            parse_quote!(),
            parse_quote! {
                impl Py<Example> {
                    #[pymethod(drop_kwargs_when_new_overridden)]
                    fn append(&self, object: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
                        todo!()
                    }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(tokens.contains("compile_error"));
        assert!(tokens.contains("only valid on a typed"));
        assert!(!tokens.contains("slots . init . store"));
    }

    #[test]
    fn with_initializer_is_rejected() {
        let items = parse_quote! {
            impl Py<Example> {}
        };
        let error = impl_pyclass_impl(parse_quote!(with(Initializer)), items).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("with(Initializer)"));
        assert!(message.contains("#[pymethod] fn __init__"));
        assert!(message.contains("#[pyslot] fn slot_init"));
    }

    #[test]
    fn invalid_init_signatures_are_rejected() {
        let methods: [syn::ImplItemFn; 3] = [
            parse_quote! {
                fn __init__(&self) -> PyResult<()> { todo!() }
            },
            parse_quote! {
                fn __init__(
                    obj: &PyObject,
                    args: &FuncArgs,
                    vm: &VirtualMachine,
                ) -> PyResult<()> { todo!() }
            },
            parse_quote! {
                fn __init__(
                    obj: &PyObject,
                    args: FuncArgs,
                    vm: &VirtualMachine,
                ) -> PyResult<PyObjectRef> { todo!() }
            },
        ];
        for method in methods {
            let tokens = impl_pyclass_impl(
                parse_quote!(),
                parse_quote! {
                    impl Py<Example> {
                        #[pymethod]
                        #method
                    }
                },
            )
            .unwrap()
            .to_string();
            assert!(tokens.contains("compile_error"));
            assert!(tokens.contains("to register the init slot directly"));
            assert!(!tokens.contains("slots . init . store"));
        }
    }

    #[test]
    fn destructor_slot_signatures_use_native_registration() {
        let raw = impl_pyclass_impl(
            parse_quote!(flags(BASETYPE)),
            parse_quote! {
                impl Example {
                    #[pymethod]
                    fn __del__(obj: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
                        todo!()
                    }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(raw.contains("slots . del . store (Some (Self :: __del__ as _))"));
        assert!(!raw.contains("PyMethodDef :: new_const"));
        let typed = impl_pyclass_impl(
            parse_quote!(flags(BASETYPE)),
            parse_quote! {
                impl Py<Example> {
                    #[pymethod]
                    fn __del__(&self, vm: &VirtualMachine) -> PyResult<()> {
                        todo!()
                    }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(typed.contains("slots . del . store"));
        assert!(typed.contains("invoke_typed_destructor :: < Example >"));
        assert!(!typed.contains("PyMethodDef :: new_const"));
    }

    #[test]
    fn invalid_destructor_signature_and_legacy_trait_are_rejected() {
        let tokens = impl_pyclass_impl(
            parse_quote!(),
            parse_quote! {
                impl Example {
                    #[pymethod]
                    fn __del__(&self, arg: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
                        todo!()
                    }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(tokens.contains("compile_error"));
        assert!(tokens.contains("to register the del slot directly"));
        assert!(!tokens.contains("slots . del . store"));
        let error = impl_pyclass_impl(
            parse_quote!(with(Destructor)),
            parse_quote! { impl Example {} },
        )
        .unwrap_err();
        assert!(error.to_string().contains("with(Destructor)"));
    }

    #[test]
    fn exact_native_signature_installs_slot_directly() {
        let tokens = impl_pyclass_impl(
            parse_quote!(),
            parse_quote! {
                impl Py<Example> {
                    /// Explicit representation documentation.
                    #[pymethod(name = "__repr__")]
                    fn display(obj: &PyObject, vm: &VirtualMachine) -> PyResult<PyStrRef> {
                        todo!()
                    }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(tokens.contains("slots . repr . store (Some (Self :: display as _))"));
        assert!(tokens.contains("Explicit representation documentation."));
        assert!(!tokens.contains("IntoPyNativeFn"));
        assert!(!tokens.contains("PyMethodDef :: new_const"));

        let tokens = impl_pyclass_impl(
            parse_quote!(),
            parse_quote! {
                impl Py<Example> {
                    #[pymethod]
                    fn __str__(&self) -> String { String::new() }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(!tokens.contains("slots . str . store"));
        assert!(tokens.contains("PyMethodDef :: new_const"));
    }
}

#[cfg(test)]
mod item_attr_path_tests {
    use super::*;

    fn expand(item: Item) -> String {
        impl_pyclass_impl(parse_quote!(), item).unwrap().to_string()
    }

    #[test]
    fn qualified_item_attr_is_rejected() {
        for item in [
            parse_quote! {
                impl Example {
                    #[vm::pymethod]
                    fn value(zelf: &Py<Self>) -> i64 { 0 }
                }
            },
            parse_quote! {
                impl Example {
                    #[cfg(unix)]
                    #[vm::pymethod(name = "other")]
                    fn value(zelf: &Py<Self>) -> i64 { 0 }
                }
            },
            // After an accepted item attribute.
            parse_quote! {
                impl Example {
                    #[pymethod]
                    #[vm::pymethod]
                    fn value(zelf: &Py<Self>) -> i64 { 0 }
                }
            },
            parse_quote! {
                trait Example {
                    #[vm::pymethod]
                    fn value(zelf: &Py<Self>) -> i64 { 0 }
                }
            },
        ] {
            let tokens = expand(item);
            assert!(tokens.contains("compile_error"), "{tokens}");
            assert!(
                tokens.contains("use #[pymethod] instead of #[vm::pymethod]"),
                "{tokens}"
            );
        }
    }

    #[test]
    fn unrelated_attr_path_is_skipped() {
        for item in [
            parse_quote! {
                impl Example {
                    #[rustfmt::skip]
                    #[cfg(unix)]
                    #[pymethod]
                    fn value(zelf: &Py<Self>) -> i64 { 0 }
                }
            },
            parse_quote! {
                impl Example {
                    #[cfg(unix)]
                    #[pymethod]
                    #[rustfmt::skip]
                    fn value(zelf: &Py<Self>) -> i64 { 0 }
                }
            },
        ] {
            let tokens = expand(item);
            assert!(!tokens.contains("compile_error"), "{tokens}");
            assert!(tokens.contains("PyMethodDef :: new_const"), "{tokens}");
            assert!(tokens.contains("rustfmt :: skip"), "{tokens}");
        }
    }
}
