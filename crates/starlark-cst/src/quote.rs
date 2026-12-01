//! Python-style string literals: decoding, re-encoding and escape checks, as in
//! buildtools' `build/quote.go`.
//!
//! Decoded values are Rust strings. An escape that decodes to bytes that are not
//! UTF-8 (such as `"\377"`) yields U+FFFD for those bytes, so such a value only
//! round-trips through the literal's original token.

/// The byte an escape `\c` stands for, or 0 if `c` is not a one-letter escape.
fn unesc(c: u8) -> u8 {
    match c {
        b'a' => 0x07,
        b'b' => 0x08,
        b'f' => 0x0c,
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        b'v' => 0x0b,
        b'\\' => b'\\',
        b'\'' => b'\'',
        b'"' => b'"',
        _ => 0,
    }
}

/// The letter that follows `\` to escape `c`, or 0 if `c` has no one-letter escape.
fn esc(c: u8) -> u8 {
    match c {
        0x07 => b'a',
        0x08 => b'b',
        0x0c => b'f',
        b'\n' => b'n',
        b'\r' => b'r',
        b'\t' => b't',
        0x0b => b'v',
        b'\\' => b'\\',
        b'\'' => b'\'',
        b'"' => b'"',
        _ => 0,
    }
}

/// Reports whether `c` may follow an unescaped backslash in a string literal.
fn escapable(c: char) -> bool {
    matches!(
        c,
        '\n' | 'a' | 'b' | 'f' | 'n' | 'r' | 't' | 'u' | 'U' | 'v' | 'x' | '\'' | '\\' | '"' | '0'
            ..='9'
    )
}

fn hex_value(digits: &[u8]) -> Option<u32> {
    let s = std::str::from_utf8(digits).ok()?;
    i64::from_str_radix(s, 16)
        .ok()
        .and_then(|n| u32::try_from(n).ok())
}

/// The result of [`unquote`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unquoted {
    pub value: String,
    pub triple: bool,
    /// The first problem found, if the literal is malformed. `value` and `triple`
    /// are still filled in as far as decoding got.
    pub error: Option<String>,
}

/// Decodes a quoted string literal (with an optional `r` prefix), reporting whether
/// it was triple-quoted.
pub fn unquote(quoted: &str) -> Unquoted {
    let mut q = quoted.as_bytes();
    let mut error = None;
    let mut triple = false;
    let raw = q.first() == Some(&b'r');
    if raw {
        q = &q[1..];
    }
    let fail = |msg: String, triple: bool| Unquoted {
        value: String::new(),
        triple,
        error: Some(msg),
    };
    if q.len() < 2 {
        return fail("string literal too short".to_string(), false);
    }
    if (q[0] != b'"' && q[0] != b'\'') || q[0] != q[q.len() - 1] {
        error = Some("string literal has invalid quotes".to_string());
    }
    let quote = q[0];
    if q.len() >= 6 && q[1] == quote && q[2] == quote && q[..3] == q[q.len() - 3..] {
        triple = true;
        q = &q[3..q.len() - 3];
    } else {
        q = &q[1..q.len() - 1];
    }

    if raw || !q.contains(&b'\\') {
        return Unquoted {
            value: String::from_utf8_lossy(q).into_owned(),
            triple,
            error,
        };
    }

    let mut buf: Vec<u8> = Vec::with_capacity(q.len());
    loop {
        let i = q.iter().position(|&b| b == b'\\').unwrap_or(q.len());
        buf.extend_from_slice(&q[..i]);
        q = &q[i..];
        if q.is_empty() {
            break;
        }
        if q.len() == 1 {
            return fail("truncated escape sequence \\".to_string(), triple);
        }
        match q[1] {
            b'\n' => q = &q[2..],
            b'a' | b'b' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\' | b'\'' | b'"' => {
                buf.push(unesc(q[1]));
                q = &q[2..];
            }
            b'0'..=b'7' => {
                let mut n = (q[1] - b'0') as u32;
                q = &q[2..];
                for _ in 1..3 {
                    if q.is_empty() || q[0] < b'0' || b'7' < q[0] {
                        break;
                    }
                    n = n * 8 + (q[0] - b'0') as u32;
                    q = &q[1..];
                }
                if n >= 256 {
                    return fail(format!("invalid escape sequence \\{n:03o}"), triple);
                }
                buf.push(n as u8);
            }
            b'u' | b'U' => {
                let width = if q[1] == b'u' { 6 } else { 10 };
                let text = String::from_utf8_lossy(q).into_owned();
                if q.len() < width {
                    return fail(format!("truncated escape sequence {text}"), triple);
                }
                let shown = String::from_utf8_lossy(&q[..width]).into_owned();
                let Some(n) = hex_value(&q[2..width]) else {
                    return fail(format!("invalid escape sequence {shown}"), triple);
                };
                if (0xD800..=0xDFFF).contains(&n) {
                    return fail(format!("invalid dangling surrogate {shown}"), triple);
                }
                if width == 10 && n > 0x10FFFF {
                    return fail(format!("Unicode value out of range {shown}"), triple);
                }
                let c = char::from_u32(n).unwrap_or('\u{FFFD}');
                let mut tmp = [0u8; 4];
                buf.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
                q = &q[width..];
            }
            b'x' => {
                if q.len() < 4 {
                    let text = String::from_utf8_lossy(q).into_owned();
                    return fail(format!("truncated escape sequence {text}"), triple);
                }
                let Some(n) = hex_value(&q[2..4]) else {
                    let shown = String::from_utf8_lossy(&q[..4]).into_owned();
                    return fail(format!("invalid escape sequence {shown}"), triple);
                };
                buf.push(n as u8);
                q = &q[4..];
            }
            _ => {
                buf.extend_from_slice(&q[..2]);
                q = &q[2..];
            }
        }
    }
    Unquoted {
        value: String::from_utf8_lossy(&buf).into_owned(),
        triple,
        error,
    }
}

/// Reports whether a literal contains no backslash followed by a character that
/// cannot be escaped, such as `\z`.
pub fn is_correct_escaping(value: &str) -> bool {
    let mut escaped = false;
    for ch in value.chars() {
        if !escaped {
            if ch == '\\' {
                escaped = true;
            }
            continue;
        }
        if !escapable(ch) {
            return false;
        }
        escaped = false;
    }
    true
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Encodes `unquoted` as a double-quoted literal, triple-quoted if `triple`.
/// Control and non-ASCII bytes become octal escapes.
pub fn quote(unquoted: &str, triple: bool) -> String {
    let q: &[u8] = if triple { b"\"\"\"" } else { b"\"" };
    let s = unquoted.as_bytes();
    let mut buf: Vec<u8> = Vec::with_capacity(s.len() + 6);
    buf.extend_from_slice(q);
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == b'"'
            && triple
            && ((i + 1 < s.len() && s[i + 1] != b'"') || (i + 2 < s.len() && s[i + 2] != b'"'))
        {
            buf.push(c);
            if i + 1 < s.len() && s[i + 1] == b'"' {
                buf.push(c);
                i += 1;
            }
            i += 1;
            continue;
        }
        if (triple && c == b'\n') || c == b'\'' {
            buf.push(c);
        } else if c == b'\\' {
            buf.extend_from_slice(b"\\\\");
        } else if esc(c) != 0 {
            buf.push(b'\\');
            buf.push(esc(c));
        } else if !(0x20..0x80).contains(&c) {
            buf.push(b'\\');
            buf.push(HEX[(c >> 6) as usize]);
            buf.push(HEX[((c >> 3) & 7) as usize]);
            buf.push(HEX[(c & 7) as usize]);
        } else {
            buf.push(c);
        }
        i += 1;
    }
    buf.extend_from_slice(q);
    String::from_utf8(buf).expect("quoted output is ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unquote_basic() {
        assert_eq!(unquote(r#""a\nb""#).value, "a\nb");
        assert!(unquote(r#""""x""""#).triple);
        assert_eq!(unquote(r#"r"a\nb""#).value, r"a\nb");
        assert_eq!(unquote(r#""\101\x41A""#).value, "AAA");
        assert_eq!(unquote(r#""\z""#).value, r"\z");
        assert!(unquote("\"").error.is_some());
    }

    #[test]
    fn quote_round_trip() {
        assert_eq!(quote("a\"b\n", false), r#""a\"b\n""#);
        assert_eq!(quote("a\"b\n", true), "\"\"\"a\"b\n\"\"\"");
        assert_eq!(quote("é", false), r#""\303\251""#);
        assert_eq!(quote("x\\y", false), r#""x\\y""#);
    }

    #[test]
    fn escaping() {
        assert!(is_correct_escaping(r#""a\nb""#));
        assert!(!is_correct_escaping(r#""a\zb""#));
    }
}
