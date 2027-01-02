//! The full-screen interface leaves the pointer, the selection and the clipboard to the terminal.
//!
//! This is a rule about what must *not* be in the code, so it is checked against the source text
//! rather than against behaviour: a mouse handler is invisible to a test until the day one comes
//! back, and the day it comes back is the day the terminal stops owning its own selection, its own
//! right-click menu and its own copy — which is the bug this file exists to keep away. The names
//! below are the identifiers the layer was made of, not prose, so a comment may still explain the
//! choice.
//!
//! It lives here rather than in `tui`'s own tests because a guard written in the file it scans
//! would find itself: the words it forbids are the words it carries.

/// Mouse reporting and the clipboard layer, by the names only code would use for them. Prose is
/// deliberately not matched: the files below explain the choice, and an explanation of the thing
/// forbidden is not the thing.
const FORBIDDEN: [&str; 13] = [
    "EnableMouseCapture",
    "DisableMouseCapture",
    "PushMouseReport",
    "PopMouseReport",
    "MouseEvent",
    "MouseButton",
    "MouseEventKind",
    "clipboard::",
    "clipboard_path",
    "osc52",
    "wl-copy",
    "xclip",
    "xsel",
];

#[test]
fn the_interface_never_asks_for_the_pointer_or_touches_a_clipboard() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tui");
    // `#2363`: every `.rs` file in the directory, not a list of three — a fourth submodule (input,
    // events, clipboard) is exactly where this layer would come back, and a hardcoded list would
    // never look at it.
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|why| panic!("could not list {}: {why}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    files.sort();
    assert!(
        !files.is_empty(),
        "no Rust sources under {}: the directory moved, or this guard reads nothing",
        dir.display()
    );
    for path in files {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|why| panic!("could not read {}: {why}", path.display()));
        // `#2664`: the scan reads the source *without its comments*. This file's own `//!` and the
        // doc comment on `FORBIDDEN` promise that prose explaining the choice is not the thing
        // forbidden — and a `//` comment naming `osc52` to say why it is not used is that promise
        // being kept, not broken. Matching raw text made both doc comments false.
        let code = without_comments(&text);
        for forbidden in FORBIDDEN {
            assert!(
                !code.contains(forbidden),
                "{} still mentions {forbidden:?}: the terminal owns the selection, its own menu \
                 and its own clipboard, and asking for any of them takes them back",
                path.display()
            );
        }
    }
}

/// The source with every comment removed, so the scan reads code and nothing else (`#2664`).
///
/// Line comments run to the end of the line. Block comments nest in Rust, and an unbalanced `/*`
/// would otherwise eat the rest of the file and make the guard pass by accident, so the depth is
/// counted, and an opener that never closes is literal text rather than the rest of the file.
/// String, raw-string and char literals are copied whole — a name inside one is still the name
/// (`#2857`).
fn without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // A literal is copied whole, so a `//` or `/*` inside one is its own text and not the
        // start of a comment (`#2857`). Every `https://…` in this tree is a literal like that.
        if let Some(len) = literal_len(&text[i..]) {
            out.push_str(&text[i..i + len]);
            i += len;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                // A line comment: drop to the newline, keep the newline itself.
                let end = text[i..]
                    .find('\n')
                    .map(|at| i + at + 1)
                    .unwrap_or(bytes.len());
                i = end;
                continue;
            }
            if bytes[i + 1] == b'*' {
                if let Some(len) = block_comment_len(&text[i..]) {
                    i += len;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().expect("a char boundary, i is one");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The byte length of the string, raw-string or char literal at the head of `s`, when there is
/// one (`#2857`).
fn literal_len(s: &str) -> Option<usize> {
    // A raw string — `r"…"`, `r#"…"#`, and the `b`/`c` forms, which differ only by their prefix.
    for prefix in ["br", "cr", "r"] {
        if let Some(after) = s.strip_prefix(prefix) {
            let hashes = after.bytes().take_while(|&b| b == b'#').count();
            if after.as_bytes().get(hashes) == Some(&b'"') {
                let closer = format!("\"{}", "#".repeat(hashes));
                let body = hashes + 1;
                let end = after[body..].find(&closer)?;
                return Some(prefix.len() + body + end + closer.len());
            }
        }
    }
    if let Some(len) = quoted_len(s, b'"') {
        return Some(len);
    }
    // A char literal, which is not the same thing as the `'` of a lifetime: `'a` is not a literal,
    // and its quote is an ordinary character.
    char_literal_len(s)
}

/// The byte length of a `"`-delimited (or `'`-delimited) literal at the head of `s`, escapes and
/// all, or `None` when the quote never closes (`#2857`).
fn quoted_len(s: &str, quote: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&quote) {
        return None;
    }
    let mut i = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == quote => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// The byte length of a char literal at the head of `s` — `'a'`, `'\n'`, `'\''`, `'\x1b'`,
/// `'\u{1f}'` — or `None` for anything else that starts with an apostrophe, a lifetime in
/// particular (`#2857`, `#3218`).
fn char_literal_len(s: &str) -> Option<usize> {
    let rest = s.strip_prefix('\'')?;
    let body = if let Some(after) = rest.strip_prefix('\\') {
        // The escape itself: `\u{…}` is a braced run, `\xNN` is two hex digits, and every other
        // escape is one char.
        if let Some(hex) = after.strip_prefix("u{") {
            3 + hex.find('}')? + 1
        } else if let Some(hex) = after.strip_prefix('x') {
            let bytes = hex.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_hexdigit() && bytes[1].is_ascii_hexdigit() {
                1 + 1 + 2
            } else {
                return None;
            }
        } else {
            1 + after.chars().next()?.len_utf8()
        }
    } else {
        rest.chars().next()?.len_utf8()
    };
    rest[body..].starts_with('\'').then_some(1 + body + 1)
}

/// The byte length of the block comment at the head of `s`, nesting counted, or `None` when it
/// never closes — with no `None`, an unbalanced opener would swallow the rest of the file and the
/// guard would pass by accident (`#2857`).
fn block_comment_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// `#2857`: the doc promised string literals were left alone and the scan had no literal tracking
/// at all, so the `//` in `"https://…"` — a literal this tree is full of — read as the start of a
/// line comment and the rest of that line vanished from what the guard reads. This is the
/// assertion the defect breaks: the code after such a literal has to still be seen.
#[test]
fn a_double_slash_inside_a_string_literal_does_not_hide_the_code_after_it() {
    let src = "let url = \"https://example.invalid/v1\"; let _ = clipboard::copy(url);\n";
    let code = without_comments(src);
    assert!(
        code.contains("clipboard::"),
        "the code after a literal with `//` in it was dropped: {code:?}"
    );
    // The literal itself is left alone, which is the doc's other promise.
    assert!(code.contains("https://example.invalid/v1"), "{code:?}");

    // The same for `/*` inside a literal: it opens no block comment, so what follows survives.
    let src = "let glob = \"src/**/*.rs\"; let _ = xclip(glob);\n";
    let code = without_comments(src);
    assert!(
        code.contains("xclip"),
        "the code after a literal with `/*` in it was dropped: {code:?}"
    );

    // A raw string counts too, hashes and all.
    let src = "let s = r#\"a \"// b\"#; let _ = osc52(s);\n";
    let code = without_comments(src);
    assert!(code.contains("osc52"), "{code:?}");

    // And a real comment is still removed: that is the guard's whole job.
    let src = "let a = 1; // clipboard::copy is not used here\nlet b = 2;\n";
    let code = without_comments(src);
    assert!(code.contains("let b = 2;"), "{code:?}");
    assert!(
        !code.contains("clipboard::"),
        "a real comment survived: {code:?}"
    );
}

#[test]
fn hex_escape_char_literals_are_consumed_as_one_literal() {
    // `#3218`: `'\x1b'` and `'\x27'` used to return `None` from `char_literal_len`, causing
    // `without_comments` to scan inside the literal (and treat a `'` after `'\x27'` as opening
    // another literal).
    assert_eq!(char_literal_len(r"'\x1b'"), Some(6));
    assert_eq!(char_literal_len(r"'\x27'"), Some(6));
    assert_eq!(char_literal_len(r"'\xZZ'"), None);

    let src = "let esc = '\\x1b'; let q = '\\x27'; // clipboard::copy\nlet _ = xclip();\n";
    let code = without_comments(src);
    assert!(code.contains("xclip()"), "{code:?}");
    assert!(!code.contains("clipboard::"), "{code:?}");
}

/// `#2857`: the doc claimed counting depth stopped an *unbalanced* `/*` from eating the rest of
/// the file, and the scan still ran to the last byte whenever the depth never came back to zero —
/// so one stray opener hid every forbidden name below it. An opener that never closes is literal
/// text now.
#[test]
fn an_unbalanced_block_comment_opener_does_not_eat_the_rest_of_the_file() {
    let src = "let a = 1; /* this comment never ends\nlet _ = xsel(1);\n";
    let code = without_comments(src);
    assert!(
        code.contains("xsel"),
        "an unbalanced `/*` ate the rest of the file: {code:?}"
    );

    // A comment that does close is still removed, and nesting is honoured: the name inside the
    // outer comment is gone, the code after it is not.
    let src = "/* outer /* inner */ wl-copy(x) */ let _ = 1;\n";
    let code = without_comments(src);
    assert!(!code.contains("wl-copy"), "{code:?}");
    assert!(code.contains("let _ = 1;"), "{code:?}");
}
