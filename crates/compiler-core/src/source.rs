use alloc::{borrow::Cow, string::String};

/// Translate physical source line endings before tokenization, including those
/// inside literals, as CPython's `_PyTokenizer_translate_newlines` does.
#[must_use]
pub fn normalize_newlines(source: &str) -> Cow<'_, str> {
    let Some(first_cr) = source.find('\r') else {
        return Cow::Borrowed(source);
    };
    let mut normalized = String::with_capacity(source.len());
    normalized.push_str(&source[..first_cr]);
    let mut rest = &source[first_cr..];
    while let Some(cr) = rest.find('\r') {
        normalized.push_str(&rest[..cr]);
        normalized.push('\n');
        rest = &rest[cr + 1..];
        if let Some(after_lf) = rest.strip_prefix('\n') {
            rest = after_lf;
        }
    }
    normalized.push_str(rest);
    Cow::Owned(normalized)
}

/// Strip ASCII indentation from a tab-expanded compiler docstring.
///
/// Unlike `inspect.cleandoc`, `_PyCompile_CleanDoc` preserves blank lines
/// and only treats ASCII spaces as indentation.
#[must_use]
pub fn strip_docstring_indent(doc: &str) -> Cow<'_, str> {
    let mut lines = doc.split('\n');
    let first_line = lines.next().unwrap_or_default();

    // Find the minimum indentation among non-blank lines after the first.
    let margin = lines
        .clone()
        .filter_map(|line| {
            let indent = line.bytes().take_while(|&byte| byte == b' ').count();
            (indent < line.len()).then_some(indent)
        })
        .min()
        .unwrap_or(0);

    // CPython removes ASCII spaces here, not general Unicode whitespace.
    let first = first_line.trim_start_matches(' ');
    if first.len() == first_line.len() && margin == 0 {
        return Cow::Borrowed(doc);
    }
    let mut cleaned = String::with_capacity(doc.len());
    cleaned.push_str(first);

    // Copy subsequent lines with up to margin ASCII spaces removed.
    for line in lines {
        let skip = line
            .bytes()
            .take(margin)
            .take_while(|&byte| byte == b' ')
            .count();
        cleaned.push('\n');
        cleaned.push_str(&line[skip..]);
    }
    Cow::Owned(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrow_lf_source() {
        let source = "print('한글')\n";
        assert!(matches!(normalize_newlines(source), Cow::Borrowed(s) if s == source));
    }

    #[test]
    fn physical_line_endings() {
        assert_eq!(
            normalize_newlines("a\r\nb\rc\n\rd\r\r\n"),
            "a\nb\nc\n\nd\n\n"
        );
        assert_eq!(normalize_newlines("'\\r'\r"), "'\\r'\n");
    }
}
