//! The query kinds: `regex` and `raw`.
//!
//! - `regex(pattern)` returns every non-overlapping match, in order, each a
//!   record with `text` (the whole match), `groups` (each numbered group's
//!   text, or None where it did not take part) and `named` (a dict of the
//!   named groups that took part). The pattern is Rust `regex` syntax, with
//!   `^` and `$` matching at line boundaries; content need not be UTF-8, and
//!   matched text is decoded lossily.
//! - `raw()` returns the whole content as a string, decoded lossily.

use std::sync::Arc;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.regex`.
pub struct RegexKind;

struct RegexRun(regex::bytes::Regex);

impl Kind for RegexKind {
    fn id(&self) -> &'static str {
        "regex"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        1
    }

    fn compile(&self, args: &[String]) -> Result<Arc<dyn Run>, String> {
        let re = regex::bytes::RegexBuilder::new(&args[0])
            .multi_line(true)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(RegexRun(re)))
    }
}

fn text(b: &[u8]) -> Value {
    Value::String(String::from_utf8_lossy(b).into_owned())
}

impl Run for RegexRun {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let content = source.content();
        let names: Vec<Option<&str>> = self.0.capture_names().collect();
        let matches = self
            .0
            .captures_iter(content)
            .map(|caps| {
                let groups = (1..caps.len())
                    .map(|i| caps.get(i).map_or(Value::None, |m| text(m.as_bytes())))
                    .collect();
                let named = names
                    .iter()
                    .enumerate()
                    .filter_map(|(i, n)| Some(((*n)?.to_owned(), text(caps.get(i)?.as_bytes()))))
                    .collect();
                Value::record([
                    ("text", text(&caps[0])),
                    ("groups", Value::List(groups)),
                    ("named", Value::Map(named)),
                ])
            })
            .collect();
        Ok(Value::List(matches))
    }
}

/// `generate.extract.raw`.
pub struct RawKind;

struct RawRun;

impl Kind for RawKind {
    fn id(&self) -> &'static str {
        "raw"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(RawRun))
    }
}

impl Run for RawRun {
    fn run(&self, source: &Source) -> Result<Value, String> {
        Ok(text(source.content()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_returns_each_match_with_its_groups() {
        let run = RegexKind
            .compile(&["^// ex: (?P<word>\\w+)( !)?$".to_owned()])
            .unwrap();
        let got = run
            .run(&Source::new(b"// ex: one !\nx\n// ex: two\n\xff"))
            .unwrap();
        let Value::List(ms) = got else { panic!() };
        assert_eq!(ms.len(), 2);
        assert_eq!(ms[0].get("text").unwrap().as_str(), Some("// ex: one !"));
        assert_eq!(
            ms[0].get("groups"),
            Some(&Value::List(vec![
                Value::String("one".into()),
                Value::String(" !".into())
            ]))
        );
        assert_eq!(
            ms[1].get("groups"),
            Some(&Value::List(vec![Value::String("two".into()), Value::None]))
        );
        assert_eq!(
            ms[1].get("named"),
            Some(&Value::Map(vec![(
                "word".into(),
                Value::String("two".into())
            )]))
        );
    }

    #[test]
    fn raw_decodes_lossily() {
        let run = RawKind.compile(&[]).unwrap();
        assert_eq!(
            run.run(&Source::new(b"a\xffb")).unwrap(),
            Value::String("a\u{fffd}b".into())
        );
    }
}
