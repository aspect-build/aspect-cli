//! `proto_file`: what Gazelle's proto language reads from a `.proto` file,
//! a port of its `ProtoFileInfo` (`language/proto/fileinfo.go`).
//!
//! One regular expression scans the content, its alternatives tried in order
//! at each position, leftmost match first: an `import`, a `package`, an
//! `option` whose value is a string literal, a `service`, `message` or
//! `enum` header up to its `{`, and a `//` comment, which consumes the rest
//! of its line so nothing inside it matches. Block comments are not
//! recognised, so statements inside them count, as in Gazelle. String
//! literals are unquoted as Gazelle unquotes them: inner double quotes are
//! escaped, single quotes become double quotes, and the result goes through
//! Go's `strconv.Unquote`, whose failure is this extractor's error (Gazelle
//! panics there).
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `package` | the first `package` statement's name, or `""` |
//! | `imports` | every import, sorted |
//! | `options` | each string option as a record with `key` and `value`, in file order |
//! | `has_services` | whether a `service` was found |
//! | `services`, `messages`, `enums` | the names declared, in file order |

use std::sync::{Arc, OnceLock};

use regex::bytes::Regex;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.proto_file`.
pub struct ProtoFile;

impl Kind for ProtoFile {
    fn id(&self) -> &'static str {
        "proto_file"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(ProtoFile))
    }
}

impl Run for ProtoFile {
    fn run(&self, source: &Source) -> Result<Value, String> {
        file_info(source.content()).map(|i| i.to_value())
    }
}

/// What [`file_info`] reads from a `.proto` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileInfo {
    pub package: String,
    pub imports: Vec<String>,
    pub options: Vec<(String, String)>,
    pub has_services: bool,
    pub services: Vec<String>,
    pub messages: Vec<String>,
    pub enums: Vec<String>,
}

impl FileInfo {
    fn to_value(&self) -> Value {
        Value::record([
            ("package", Value::String(self.package.clone())),
            ("imports", Value::strings(self.imports.iter().cloned())),
            (
                "options",
                Value::List(
                    self.options
                        .iter()
                        .map(|(k, v)| {
                            Value::record([
                                ("key", Value::String(k.clone())),
                                ("value", Value::String(v.clone())),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("has_services", Value::Bool(self.has_services)),
            ("services", Value::strings(self.services.iter().cloned())),
            ("messages", Value::strings(self.messages.iter().cloned())),
            ("enums", Value::strings(self.enums.iter().cloned())),
        ])
    }
}

/// Gazelle's proto regular expression, built from the proto3 grammar as
/// Gazelle builds it, including its `[0-9a-fA-f]` hex class. `\s` is spelled
/// out as Go's RE2 defines it, without `\v`, and matching is on bytes.
fn proto_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let s = r"[\t\n\f\r ]";
        let hex_escape = r"\\[xX][0-9a-fA-f]{2}";
        let oct_escape = r"\\[0-7]{3}";
        let char_escape = r#"\\[abfnrtv'"\\]"#;
        let char_value = [hex_escape, oct_escape, char_escape, r#"[^\x00'"\\]"#].join("|");
        let str_lit = format!(r#"'(?:{char_value}|")*'|"(?:{char_value}|')*""#);
        let ident = "[A-Za-z][A-Za-z0-9_]*";
        let full_ident = format!(r"{ident}(?:\.{ident})*");
        let import = format!(r"\bimport{s}*(?:public|weak)?{s}*(?P<import>{str_lit}){s}*;");
        let package = format!(r"\bpackage{s}*(?P<package>{full_ident}){s}*;");
        let option =
            format!(r"\boption{s}*(?P<optkey>{full_ident}){s}*={s}*(?P<optval>{str_lit}){s}*;");
        let service = format!(r"(?P<service>service{s}+{ident}{s}*\{{)");
        let message = format!(r"(?P<message>message{s}+{ident}{s}*\{{)");
        let enm = format!(r"(?P<enum>enum{s}+{ident}{s}*\{{)");
        let comment = r"//[^\n]*";
        let src = [
            import,
            package,
            option,
            service,
            message,
            enm,
            comment.to_owned(),
        ]
        .join("|");
        Regex::new(&format!("(?-u){src}")).expect("the proto regular expression compiles")
    })
}

/// Reads `content` as Gazelle's `ProtoFileInfo` does.
pub fn file_info(content: &[u8]) -> Result<FileInfo, String> {
    let mut info = FileInfo::default();
    for caps in proto_re().captures_iter(content) {
        let text = |name: &str| caps.name(name).map(|m| m.as_bytes());
        if let Some(q) = text("import") {
            info.imports.push(unquote_proto_string(q)?);
        } else if let Some(p) = text("package") {
            if info.package.is_empty() {
                info.package = String::from_utf8_lossy(p).into_owned();
            }
        } else if let Some(k) = text("optkey") {
            let v = unquote_proto_string(text("optval").expect("an option has a value"))?;
            info.options
                .push((String::from_utf8_lossy(k).into_owned(), v));
        } else if let Some(m) = text("service") {
            info.has_services = true;
            info.services.extend(object_name(m));
        } else if let Some(m) = text("message") {
            info.messages.extend(object_name(m));
        } else if let Some(m) = text("enum") {
            info.enums.extend(object_name(m));
        }
    }
    info.imports.sort();
    Ok(info)
}

/// The declared name in a header such as `service Name {`: the second
/// whitespace-separated field, without a trailing `{`.
fn object_name(header: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(header);
    let name = text.split_whitespace().nth(1)?;
    Some(name.strip_suffix('{').unwrap_or(name).to_owned())
}

/// A proto string literal's value, as Gazelle's `unquoteProtoString`: inner
/// double quotes not already escaped get a backslash, a single-quoted
/// literal becomes double-quoted, and the result is unquoted as Go's
/// `strconv.Unquote` does.
fn unquote_proto_string(q: &[u8]) -> Result<String, String> {
    let inner = &q[1..q.len() - 1];
    let mut pieces: Vec<Vec<u8>> = inner.split(|&b| b == b'"').map(<[u8]>::to_vec).collect();
    let mut quoted = q.to_vec();
    if pieces.len() != 1 {
        let last = pieces.len() - 1;
        for p in &mut pieces[..last] {
            if p.last() != Some(&b'\\') {
                p.push(b'\\');
            }
        }
        quoted = vec![b'"'];
        quoted.extend(pieces.join(&b'"'));
        quoted.push(b'"');
    }
    if quoted[0] == b'\'' {
        quoted[0] = b'"';
        let n = quoted.len();
        quoted[n - 1] = b'"';
    }
    let bytes = go_unquote(&quoted).ok_or_else(|| {
        format!(
            "unquoting string literal {} from proto: invalid syntax",
            String::from_utf8_lossy(&quoted)
        )
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Go's `strconv.Unquote` of a double-quoted literal, on bytes.
pub(crate) fn go_unquote(s: &[u8]) -> Option<Vec<u8>> {
    if s.len() < 2 || s[0] != b'"' {
        return None;
    }
    let end = s[1..].iter().position(|&b| b == b'"')? + 2;
    let head = &s[..end];
    if !head.contains(&b'\\') && !head.contains(&b'\n') {
        let body = &s[1..end - 1];
        return (end == s.len() && std::str::from_utf8(body).is_ok()).then(|| body.to_vec());
    }
    let mut rest = &s[1..];
    let mut out = Vec::new();
    while let Some(&c) = rest.first() {
        if c == b'"' {
            break;
        }
        if c == b'\n' {
            return None;
        }
        rest = unquote_char(rest, &mut out)?;
    }
    (rest == b"\"").then_some(out)
}

/// Go's `strconv.UnquoteChar` inside a double-quoted literal: appends the
/// first character's value to `out` and returns the rest.
fn unquote_char<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Option<&'a [u8]> {
    let c = *s.first()?;
    if c >= 0x80 {
        let (ch, size) = decode_rune(s);
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        return Some(&s[size..]);
    }
    if c != b'\\' {
        out.push(c);
        return Some(&s[1..]);
    }
    let e = *s.get(1)?;
    let s = &s[2..];
    let simple = match e {
        b'a' => Some(0x07),
        b'b' => Some(0x08),
        b'f' => Some(0x0c),
        b'n' => Some(b'\n'),
        b'r' => Some(b'\r'),
        b't' => Some(b'\t'),
        b'v' => Some(0x0b),
        b'\\' => Some(b'\\'),
        b'"' => Some(b'"'),
        _ => None,
    };
    if let Some(b) = simple {
        out.push(b);
        return Some(s);
    }
    match e {
        b'x' | b'u' | b'U' => {
            let n = match e {
                b'x' => 2,
                b'u' => 4,
                _ => 8,
            };
            let digits = s.get(..n)?;
            let mut v: u32 = 0;
            for &d in digits {
                v = v << 4 | (d as char).to_digit(16)?;
            }
            if e == b'x' {
                out.push(v as u8);
            } else {
                let ch = char::from_u32(v)?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            Some(&s[n..])
        }
        b'0'..=b'7' => {
            let digits = s.get(..2)?;
            let mut v = u32::from(e - b'0');
            for &d in digits {
                if !(b'0'..=b'7').contains(&d) {
                    return None;
                }
                v = v << 3 | u32::from(d - b'0');
            }
            if v > 255 {
                return None;
            }
            out.push(v as u8);
            Some(&s[2..])
        }
        _ => None,
    }
}

/// Go's `utf8.DecodeRune`: the first character and its length, or U+FFFD
/// and 1 for an invalid byte.
fn decode_rune(s: &[u8]) -> (char, usize) {
    for len in 1..=4.min(s.len()) {
        if let Ok(t) = std::str::from_utf8(&s[..len])
            && let Some(c) = t.chars().next()
        {
            return (c, len);
        }
    }
    ('\u{fffd}', 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(src: &str) -> FileInfo {
        file_info(src.as_bytes()).unwrap()
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// Gazelle's `TestProtoFileInfo` cases.
    #[test]
    fn gazelle_file_info_cases() {
        assert_eq!(info(""), FileInfo::default());
        assert_eq!(info("package foo;").package, "foo");
        assert_eq!(info("package foo.bar.baz;").package, "foo.bar.baz");
        assert_eq!(
            info("import 'single.proto';\nimport \"double.proto\";").imports,
            strs(&["double.proto", "single.proto"])
        );
        assert_eq!(
            info("import '\"\"\\\".proto\"';\nimport \"'.proto\";").imports,
            strs(&["\"\"\".proto\"", "'.proto"])
        );
        assert_eq!(
            info("import '\\n\\012\\x0a.proto';").imports,
            strs(&["\n\n\n.proto"])
        );
        assert_eq!(
            info("import \"first.proto\";\nimport \"second.proto\";").imports,
            strs(&["first.proto", "second.proto"])
        );
        assert_eq!(
            info("option go_package = \"github.com/example/project;projectpb\";").options,
            vec![(
                "go_package".to_owned(),
                "github.com/example/project;projectpb".to_owned()
            )]
        );
        for src in [
            "service ChatService {}",
            "service      ChatService   {}",
            "service      ChatService{}",
        ] {
            let i = info(src);
            assert!(i.has_services);
            assert_eq!(i.services, strs(&["ChatService"]));
        }
        assert!(!info("serviceChatService {}").has_services);
        let i = info("message serviceAccount { string service = 1; }");
        assert!(!i.has_services);
        assert_eq!(i.messages, strs(&["serviceAccount"]));
        let i = info(
            "service ServiceA { string service = 1; }\n\n\t\t\tservice    ServiceB    { string service = 1; }\n\n\t\t\tservice ServiceC{ string service = 1; }\n\n\t\t\tserviceServiceD { string service = 1; }\n\n\t\t\tservice message { string service = 1; }\n\n\t\t\tservice enum { string service = 1; }\n",
        );
        assert_eq!(
            i.services,
            strs(&["ServiceA", "ServiceB", "ServiceC", "message", "enum"])
        );
        let i = info(
            "message MessageA { string message = 1; }\nmessage    MessageB    { }\nmessage MessageC{ }\nmessageMessageD { }\nmessage service { }\nmessage enum { }\n",
        );
        assert_eq!(
            i.messages,
            strs(&["MessageA", "MessageB", "MessageC", "service", "enum"])
        );
        assert!(i.services.is_empty());
        let i = info(
            "enum EnumA {\n A = 1;\n}\nenum    EnumB    {}\nenum EnumC{}\nenumEnumD {}\nenum service {}\nenum message {}\n",
        );
        assert_eq!(
            i.enums,
            strs(&["EnumA", "EnumB", "EnumC", "service", "message"])
        );
    }

    #[test]
    fn comments_hide_statements_and_the_first_package_wins() {
        let i = info(
            "// import \"hidden.proto\";\npackage a; package b;\nimport public \"x.proto\";\n/* import \"block.proto\"; */\n",
        );
        assert_eq!(i.package, "a");
        assert_eq!(i.imports, strs(&["block.proto", "x.proto"]));
    }

    #[test]
    fn unquoting_follows_go() {
        assert_eq!(go_unquote(b"\"a\\u00e9\\101\"").unwrap(), "aéA".as_bytes());
        assert_eq!(go_unquote(b"\"\\xff\"").unwrap(), vec![0xff]);
        assert!(go_unquote(b"\"a\\'b\"").is_none());
        assert!(go_unquote(b"\"a\nb\\n\"").is_none());
        assert!(go_unquote(b"\"\\400\"").is_none());
        assert!(go_unquote(b"\"\xff\"").is_none());
        assert_eq!(go_unquote(b"\"\\n\xff\"").unwrap(), "\n\u{fffd}".as_bytes());
        assert!(file_info(b"import \"a\\'b\";").is_err());
    }

    #[test]
    fn the_result_is_a_versioned_record() {
        let v = ProtoFile.run(&Source::new(b"syntax = \"proto3\";\npackage p;\noption go_package = \"x\";\nimport \"b.proto\";\nimport \"a.proto\";\nservice S {}\n")).unwrap();
        assert_eq!(v.get("package").unwrap().as_str(), Some("p"));
        assert_eq!(
            v.get("imports"),
            Some(&Value::strings(["a.proto", "b.proto"]))
        );
        assert_eq!(v.get("has_services"), Some(&Value::Bool(true)));
        let Some(Value::List(opts)) = v.get("options") else {
            panic!()
        };
        assert_eq!(opts[0].get("key").unwrap().as_str(), Some("go_package"));
        assert_eq!(ProtoFile.version(), 1);
    }
}
