//! Creating exact `str` objects, whose text lies right behind the object.

use super::{PyStr, PyTypeRef, PyUtf8Str};
use crate::{Context, PyRef, PyRefExact, anystr::AnyStrContainer, object::ObjectBuilder};
use alloc::borrow::Cow;
use ascii::{AsciiChar, AsciiStr, AsciiString};
use core::{fmt, ptr::NonNull};
use rustpython_common::{
    str::{DeduceStrKind, StrData, StrKind},
    wtf8::{CodePoint, Wtf8, Wtf8Buf},
};

/// The `Wtf8` at `data`, for a payload to point at.
///
/// The pointer is only formed, not read.
#[inline(always)]
pub(super) fn text_at(data: NonNull<u8>, len: usize) -> NonNull<Wtf8> {
    let bytes = NonNull::slice_from_raw_parts(data, len);
    // SAFETY: `Wtf8` is a transparent wrapper of `[u8]`, so the pointers have
    // the same address and metadata.
    unsafe { NonNull::new_unchecked(bytes.as_ptr() as *mut Wtf8) }
}

/// The latin-1 character that `s` consists of, if it does.
#[inline]
fn single_latin1(s: &[u8]) -> Option<u8> {
    match *s {
        [ch] => Some(ch),
        [lead @ (0xc2 | 0xc3), trail] => Some((lead << 6) | (trail & 0x3f)),
        _ => None,
    }
}

/// The one object that every string with this text is, if there is one, as
/// `unicode_get_empty()` and `get_latin1_char()` return it.
#[inline]
pub(crate) fn singleton(s: &[u8], ctx: &Context) -> Option<PyRef<PyStr>> {
    if s.is_empty() {
        Some(ctx.empty_str.to_owned())
    } else {
        single_latin1(s).map(|ch| ctx.latin1_char(ch))
    }
}

/// Writes the text of a new exact `str` into the memory of the object.
///
/// This is `_PyUnicodeWriter`: nothing is copied when the text is complete, and
/// only the end of the memory that turned out to be too large is given back.
pub struct StrWriter {
    object: ObjectBuilder<PyStr>,
    kind: StrKind,
}

impl StrWriter {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            object: ObjectBuilder::new(),
            kind: StrKind::Ascii,
        }
    }

    #[inline]
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            object: ObjectBuilder::with_capacity(capacity),
            kind: StrKind::Ascii,
        }
    }

    /// `None` if there is no memory for `capacity`.
    #[inline]
    pub(crate) fn try_with_capacity(capacity: usize) -> Option<Self> {
        Some(Self {
            object: ObjectBuilder::try_with_capacity(capacity)?,
            kind: StrKind::Ascii,
        })
    }

    /// Make room for `additional` more bytes. `None` if there is no memory.
    #[inline]
    pub(crate) fn try_reserve(&mut self, additional: usize) -> Option<()> {
        self.object.try_reserve(additional)
    }

    /// Append `text`, whose kind the caller knows.
    ///
    /// # Safety
    /// `text` must be valid data for `kind`. It may be a part of a string that
    /// is cut within a code point if the rest follows.
    #[inline(always)]
    pub(crate) unsafe fn push_bytes_unchecked(&mut self, text: &[u8], kind: StrKind) {
        self.object.push(text);
        if kind > self.kind {
            self.kind = kind;
        }
    }

    #[inline]
    pub(crate) fn push_wtf8(&mut self, text: &Wtf8) {
        // SAFETY: the kind is the kind of `text`.
        unsafe { self.push_bytes_unchecked(text.as_bytes(), text.str_kind()) };
    }

    #[inline]
    pub(crate) fn push_pystr(&mut self, text: &PyStr) {
        // SAFETY: the kind is the kind of `text`.
        unsafe { self.push_bytes_unchecked(text.as_bytes(), text.kind()) };
    }

    /// Append `part`, a part of `whole`. If `whole` is ASCII, there is no need to
    /// look at it.
    #[inline]
    pub(crate) fn push_part(&mut self, whole: &PyStr, part: &Wtf8) {
        if whole.kind().is_ascii() {
            // Every kind includes ASCII.
            self.object.push(part.as_bytes());
        } else {
            self.push_wtf8(part);
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, ch: CodePoint) {
        if ch.is_ascii() {
            // Every kind includes ASCII.
            return self.object.push_byte(ch.to_u32() as u8);
        }
        let mut buf = [0; 4];
        let (text, kind) = encode(ch, &mut buf);
        // SAFETY: the kind is the kind of `ch`.
        unsafe { self.push_bytes_unchecked(text.as_bytes(), kind) };
    }

    /// Append `ch` `n` times.
    pub(crate) fn push_n(&mut self, ch: CodePoint, n: usize) {
        if n == 0 {
            return;
        }
        let mut buf = [0; 4];
        let (text, kind) = encode(ch, &mut buf);
        self.object.push_repeated(text.as_bytes(), n);
        self.kind = self.kind | kind;
    }

    /// Append `text` `n` times.
    pub(crate) fn push_pystr_n(&mut self, text: &PyStr, n: usize) {
        if n == 0 {
            return;
        }
        self.object.push_repeated(text.as_bytes(), n);
        self.kind = self.kind | text.kind();
    }

    /// The text, to change it in place.
    ///
    /// # Safety
    /// The text must be of the same kind afterwards.
    #[inline]
    pub(crate) unsafe fn as_mut_bytes(&mut self) -> &mut [u8] {
        self.object.as_mut_slice()
    }

    /// The finished string.
    #[inline]
    pub(crate) fn finish(self, ctx: &Context) -> PyRef<PyStr> {
        self.finish_with(None, ctx)
    }

    /// The finished string, which has `char_len` code points.
    ///
    /// # Safety
    /// `char_len` must be accurate.
    #[inline]
    pub(crate) unsafe fn finish_with_char_len(
        self,
        char_len: usize,
        ctx: &Context,
    ) -> PyRef<PyStr> {
        self.finish_with(Some(char_len), ctx)
    }

    #[inline]
    fn finish_with(self, char_len: Option<usize>, ctx: &Context) -> PyRef<PyStr> {
        if let Some(s) = singleton(self.object.as_slice(), ctx) {
            return s;
        }
        // SAFETY: it is the str type.
        unsafe { self.finish_object(char_len, ctx.types.str_type.to_owned()) }
    }

    /// The finished string as a new object, even if there is a shared one.
    ///
    /// # Safety
    /// `str_type` must be the str type.
    #[inline]
    unsafe fn finish_object(self, char_len: Option<usize>, str_type: PyTypeRef) -> PyRef<PyStr> {
        let Self { object, kind } = self;
        let len = object.len();
        // SAFETY: `str` is a static type with a payload of `PyStr`, the text is
        // valid for `kind`, and it stays where it is until the object dies.
        unsafe {
            object.finish(str_type, |data| {
                StrData::new_compact(text_at(data, len), kind, char_len).into()
            })
        }
    }
}

/// The text of `ch` and its kind.
#[inline]
fn encode(ch: CodePoint, buf: &mut [u8; 4]) -> (&Wtf8, StrKind) {
    let kind = match ch.to_char() {
        Some(ch) if ch.is_ascii() => StrKind::Ascii,
        Some(_) => StrKind::Utf8,
        None => StrKind::Wtf8,
    };
    (ch.encode_wtf8(buf), kind)
}

impl fmt::Write for StrWriter {
    #[inline]
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // SAFETY: the kind is the kind of `s`.
        unsafe { self.push_bytes_unchecked(s.as_bytes(), s.str_kind()) };
        Ok(())
    }

    #[inline]
    fn write_char(&mut self, ch: char) -> fmt::Result {
        self.push(ch.into());
        Ok(())
    }
}

impl Extend<CodePoint> for StrWriter {
    #[inline]
    fn extend<T: IntoIterator<Item = CodePoint>>(&mut self, iter: T) {
        iter.into_iter().for_each(|ch| self.push(ch));
    }
}

impl AnyStrContainer<Wtf8> for StrWriter {
    fn new() -> Self {
        Self::new()
    }

    fn with_capacity(capacity: usize) -> Self {
        Self::with_capacity(capacity)
    }

    fn try_with_capacity(capacity: usize) -> Option<Self> {
        Self::try_with_capacity(capacity)
    }

    fn push_str(&mut self, other: &Wtf8) {
        self.push_wtf8(other);
    }

    fn push_n(&mut self, ch: CodePoint, n: usize) {
        self.push_n(ch, n);
    }
}

/// A new exact `str` of `text`, or the shared one.
///
/// # Safety
/// `text` must be valid data for `kind`, and `char_len`, if given, must be its
/// number of code points.
#[inline]
pub(super) unsafe fn new_str_object(
    text: &Wtf8,
    kind: StrKind,
    char_len: Option<usize>,
    ctx: &Context,
) -> PyRef<PyStr> {
    if let Some(s) = singleton(text.as_bytes(), ctx) {
        return s;
    }
    let mut writer = StrWriter::with_capacity(text.len());
    // SAFETY: forwarded from the caller, and it is the str type.
    unsafe {
        writer.push_bytes_unchecked(text.as_bytes(), kind);
        writer.finish_object(char_len, ctx.types.str_type.to_owned())
    }
}

/// A new exact `str` of `text` for the string pool, which also makes the shared
/// ones.
///
/// # Safety
/// `str_type` must be the str type.
pub(crate) unsafe fn new_exact_str<T>(text: &T, str_type: PyTypeRef) -> PyRefExact<PyStr>
where
    T: DeduceStrKind + AsRef<Wtf8> + ?Sized,
{
    let kind = text.str_kind();
    let text: &Wtf8 = text.as_ref();
    let mut writer = StrWriter::with_capacity(text.len());
    // SAFETY: the kind is the kind of `text`, and the rest is forwarded from the
    // caller.
    unsafe {
        writer.push_bytes_unchecked(text.as_bytes(), kind);
        PyRefExact::new_unchecked(writer.finish_object(None, str_type))
    }
}

/// What [`Context::new_str`] makes an exact `str` from. The text is copied
/// behind the new object, so a borrowed one is as good as an owned one.
pub trait IntoStrObject {
    fn into_str_object(self, ctx: &Context) -> PyRef<PyStr>;
}

/// An [`IntoStrObject`] whose text has no surrogates.
///
/// # Safety
/// The object must be valid UTF-8.
pub unsafe trait IntoUtf8StrObject: IntoStrObject {}

macro_rules! copy_into_object {
    ($text:ty: $($t:ty),* $(,)?) => {$(
        impl IntoStrObject for $t {
            #[inline]
            fn into_str_object(self, ctx: &Context) -> PyRef<PyStr> {
                let text: &$text = &self;
                // SAFETY: the kind is the kind of `text`.
                unsafe { new_str_object(Wtf8::new(text), text.str_kind(), None, ctx) }
            }
        }
    )*};
}
copy_into_object!(str: &str, String, &String, Box<str>, Cow<'_, str>);
copy_into_object!(Wtf8: &Wtf8, Wtf8Buf, &Wtf8Buf, Box<Wtf8>);

macro_rules! copy_ascii_into_object {
    ($($t:ty),* $(,)?) => {$(
        impl IntoStrObject for $t {
            #[inline]
            fn into_str_object(self, ctx: &Context) -> PyRef<PyStr> {
                // SAFETY: ASCII is ASCII.
                unsafe { new_str_object(self.as_str().as_ref(), StrKind::Ascii, None, ctx) }
            }
        }
    )*};
}
copy_ascii_into_object!(&AsciiStr, AsciiString, Box<AsciiStr>);

impl IntoStrObject for AsciiChar {
    #[inline]
    fn into_str_object(self, ctx: &Context) -> PyRef<PyStr> {
        ctx.latin1_char(self.as_byte())
    }
}

impl IntoStrObject for char {
    #[inline]
    fn into_str_object(self, ctx: &Context) -> PyRef<PyStr> {
        CodePoint::from(self).into_str_object(ctx)
    }
}

impl IntoStrObject for CodePoint {
    #[inline]
    fn into_str_object(self, ctx: &Context) -> PyRef<PyStr> {
        let mut buf = [0; 4];
        let (text, kind) = encode(self, &mut buf);
        // SAFETY: the kind is the kind of `text`, which is one code point.
        unsafe { new_str_object(text, kind, Some(1), ctx) }
    }
}

impl IntoStrObject for StrData {
    #[inline]
    fn into_str_object(self, ctx: &Context) -> PyRef<PyStr> {
        // SAFETY: what `self` says about its text is true.
        unsafe { new_str_object(self.as_wtf8(), self.kind(), self.known_char_len(), ctx) }
    }
}

impl IntoStrObject for PyStr {
    #[inline]
    fn into_str_object(self, ctx: &Context) -> PyRef<PyStr> {
        self.copy_to_exact(ctx)
    }
}

impl IntoStrObject for PyUtf8Str {
    #[inline]
    fn into_str_object(self, ctx: &Context) -> PyRef<PyStr> {
        self.into_pystr().into_str_object(ctx)
    }
}

macro_rules! utf8_object {
    ($($t:ty),* $(,)?) => {$(
        // SAFETY: the type promises valid UTF-8.
        unsafe impl IntoUtf8StrObject for $t {}
    )*};
}
utf8_object!(
    &str,
    String,
    &String,
    Box<str>,
    Cow<'_, str>,
    &AsciiStr,
    AsciiString,
    Box<AsciiStr>,
    AsciiChar,
    char,
    PyUtf8Str,
);

impl PyStr {
    /// A new exact `str` of `a` followed by `b`, as `PyUnicode_Concat()` makes
    /// it.
    pub(crate) fn concat(a: &Self, b: &Self, ctx: &Context) -> PyRef<Self> {
        let mut writer = StrWriter::with_capacity(a.byte_len() + b.byte_len());
        writer.push_pystr(a);
        writer.push_pystr(b);
        writer.finish(ctx)
    }

    /// A new exact `str` with the text of `self`, as `_PyUnicode_Copy()` makes
    /// it.
    pub(crate) fn copy_to_exact(&self, ctx: &Context) -> PyRef<Self> {
        let data = self.data();
        // SAFETY: what `data` says about its text is true.
        unsafe { new_str_object(data.as_wtf8(), data.kind(), data.known_char_len(), ctx) }
    }
}

/// Append `other` to `s`, as `PyUnicode_Append()` does: in the memory of `s`,
/// which the allocator may be able to extend, if nothing else can see it.
pub(super) fn append(s: &mut PyRef<PyStr>, other: &Wtf8, ctx: &Context) {
    if other.is_empty() {
        return;
    }
    let kind = other.str_kind();
    let len = s.byte_len() + other.len();
    // What is known about the text still holds for its part of the new one.
    let char_len = s.data().known_char_len().map(|len| {
        len + if kind.is_ascii() {
            other.len()
        } else {
            other.code_points().count()
        }
    });
    let kind = s.kind() | kind;
    // SAFETY: the text is `len` bytes long and valid for `kind`.
    let extended = unsafe {
        s.try_extend_trailing_data(other.as_bytes(), |data| {
            StrData::new_compact(text_at(data, len), kind, char_len).into()
        })
    };
    if !extended {
        let mut writer = StrWriter::with_capacity(len);
        // SAFETY: the kind is the kind of the whole text.
        unsafe {
            writer.push_bytes_unchecked(s.as_bytes(), kind);
            writer.push_bytes_unchecked(other.as_bytes(), kind);
        }
        *s = writer.finish_with(char_len, ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AsObject, Py, PyPayload};

    fn surrogate() -> Wtf8Buf {
        Wtf8Buf::from(CodePoint::from_u32(0xd800).unwrap())
    }

    /// The text is in the allocation of the object, right behind the payload.
    #[track_caller]
    fn assert_compact(s: &Py<PyStr>) {
        let end = core::ptr::from_ref(s).addr() + core::mem::size_of::<Py<PyStr>>();
        assert!(s.data().is_compact());
        assert_eq!(s.as_bytes().as_ptr().addr(), end);
    }

    #[track_caller]
    fn assert_text(s: &Py<PyStr>, expected: &Wtf8) {
        let fresh = StrData::from(Box::<Wtf8>::from(expected));
        assert_eq!(s.as_wtf8(), expected);
        assert_eq!(s.kind(), fresh.kind());
        assert_eq!(s.char_len(), fresh.char_len());
        for index in 0..=fresh.char_len() {
            assert_eq!(s.char_index_to_byte(index), fresh.char_index_to_byte(index));
        }
    }

    fn text_is_behind_the_object(ctx: &Context) {
        for text in ["ab", "a longer ascii text", "h\u{e9}llo", "\u{ac00}"] {
            let borrowed = ctx.new_str(text);
            let owned = ctx.new_str(text.to_owned());
            let payload = PyStr::from(text).into_ref(ctx);
            let mut writer = StrWriter::new();
            writer.extend(text.chars().map(CodePoint::from));
            for s in [borrowed, owned, payload, writer.finish(ctx)] {
                assert_compact(&s);
                assert_text(&s, text.as_ref());
            }
        }
        let s = ctx.new_str(surrogate());
        assert_compact(&s);
        assert_text(&s, &surrogate());
    }

    fn writer_returns_singletons(ctx: &Context) {
        assert!(StrWriter::new().finish(ctx).is(ctx.empty_str));
        assert!(StrWriter::with_capacity(9).finish(ctx).is(ctx.empty_str));
        for ch in ['a', '\0', '\u{7f}', '\u{80}', '\u{bf}', '\u{c0}', '\u{ff}'] {
            let mut writer = StrWriter::with_capacity(9);
            writer.push(ch.into());
            let s = writer.finish(ctx);
            assert_eq!(s.to_str(), Some(&*ch.to_string()));
            assert!(s.is(&ctx.latin1_char(ch as u8)));
            assert!(s.is(&ctx.new_str(ch.to_string())));
        }
        let s = ctx.new_str('\u{100}');
        assert_compact(&s);
        assert_text(&s, "\u{100}".as_ref());
    }

    fn append_keeps_what_is_known(ctx: &Context) {
        let surrogate = surrogate();
        let parts: [&Wtf8; 6] = [
            "ab".as_ref(),
            "".as_ref(),
            "\u{e9}".as_ref(),
            &surrogate,
            "z".as_ref(),
            "a text that is long enough to have to move somewhere else".as_ref(),
        ];
        for ask_length in [false, true] {
            for share in [false, true] {
                let mut s = ctx.empty_str.to_owned();
                let mut expected = Wtf8Buf::new();
                for part in parts {
                    if ask_length {
                        s.char_index_to_byte(1);
                    }
                    let before = share.then(|| (s.clone(), expected.clone()));
                    append(&mut s, part, ctx);
                    expected.push_wtf8(part);
                    assert_text(&s, &expected);
                    if let Some((shared, text)) = before {
                        assert_text(&shared, &text);
                    }
                }
                assert_compact(&s);
            }
        }
        assert!(ctx.empty_str.is_empty());
    }

    fn writer_repeats_and_grows(ctx: &Context) {
        for n in [0, 1, 2, 3, 11] {
            for text in ["-", "\u{ac00}", "ab\u{e9}"] {
                let mut writer = StrWriter::new();
                writer.push_wtf8("<".as_ref());
                writer.push_pystr_n(&PyStr::from(text), n);
                writer.push_n(CodePoint::from('\u{e9}'), n);
                writer.push_wtf8(">".as_ref());
                let expected = format!("<{}{}>", text.repeat(n), "\u{e9}".repeat(n));
                let s = writer.finish(ctx);
                assert_eq!(s.to_str(), Some(&*expected));
                assert_eq!(s.kind().is_ascii(), expected.is_ascii());
            }
        }
    }

    /// One test, because each thread without the `threading` feature makes a
    /// `Context` of its own, which takes Miri longer than all of this.
    #[test]
    fn miri_test_str_objects() {
        let ctx = Context::genesis();
        text_is_behind_the_object(ctx);
        writer_returns_singletons(ctx);
        append_keeps_what_is_known(ctx);
        writer_repeats_and_grows(ctx);
    }
}
