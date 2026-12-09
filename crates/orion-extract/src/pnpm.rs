//! `pnpm_lock`: the dependencies of each project of a `pnpm-lock.yaml`, as
//! aspect-gazelle's JS language reads them (`language/js/pnpm/parser*.go`).
//!
//! The lockfile version comes from the first line that is not `---`, which
//! must match `^\s*lockfileVersion: '?(\d+\.\d+)'?`; a file with no such line
//! has no projects. The YAML after that line is decoded by major version:
//!
//! - 5: the first document; each dependency maps a name to its version;
//! - 6: the first document; each dependency is a map with `version`;
//! - 9: every document, as version 6, later documents adding to earlier ones.
//!
//! A project's dependencies are its `dependencies`, `devDependencies`,
//! `peerDependencies` and `optionalDependencies` merged in that order, later
//! ones winning. Projects are the `importers`, or `.` alone for a lockfile
//! without them. The YAML is read as `yaml_document` reads it, scalars as
//! their text as YAML decodes them into Go strings, a null as `""`.
//!
//! The result, schema version 2, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `projects` | a dict of project directory (as the lockfile writes it, relative to its directory) to a dict of package name to version |
//! | `error` | why the lockfile cannot be read, or `""`; `projects` is then empty |

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.pnpm_lock`.
pub struct PnpmLock;

impl Kind for PnpmLock {
    fn id(&self) -> &'static str {
        "pnpm_lock"
    }

    fn version(&self) -> u32 {
        2
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(PnpmLock))
    }
}

type Projects = BTreeMap<String, BTreeMap<String, String>>;

impl Run for PnpmLock {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let content = source.content();
        let (projects, error) = match parse(&String::from_utf8_lossy(content)) {
            Ok(p) => (p, String::new()),
            Err(e) => (Projects::new(), e),
        };
        let projects = projects
            .into_iter()
            .map(|(p, deps)| {
                (
                    p,
                    Value::Map(
                        deps.into_iter()
                            .map(|(k, v)| (k, Value::String(v)))
                            .collect(),
                    ),
                )
            })
            .collect();
        Ok(Value::record([
            ("projects", Value::Map(projects)),
            ("error", Value::String(error)),
        ]))
    }
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*lockfileVersion: '?(\d+\.\d+)'?").expect("the version pattern compiles")
    })
}

/// The lockfile's projects, or why it cannot be read.
pub fn parse(content: &str) -> Result<Projects, String> {
    let mut rest = content;
    let version = loop {
        if rest.is_empty() {
            return Ok(Projects::new());
        }
        let (line, tail) = rest.split_once('\n').unwrap_or((rest, ""));
        rest = tail;
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim() == "---" {
            continue;
        }
        match version_re().captures(line) {
            Some(c) => break c[1].to_owned(),
            None => return Err(format!("failed to find lockfile version in: {line:?}")),
        }
    };
    let major: u64 = version
        .split('.')
        .next()
        .and_then(|m| m.parse().ok())
        .ok_or_else(|| format!("failed to parse semver {version:?}"))?;
    let docs = crate::yaml::documents(rest, major == 9).map_err(|e| format!("parse error: {e}"))?;
    if !matches!(major, 5 | 6 | 9) {
        return Err(format!("unsupported version: {version}"));
    }
    let mut out = Projects::new();
    for doc in &docs {
        add_document(&mut out, doc, major == 5)?;
    }
    Ok(out)
}

/// A scalar's text, as YAML decodes it into a Go string: `""` for a null.
fn scalar(v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::None => Ok(String::new()),
        _ => Err("parse error: cannot decode a collection into a string".to_owned()),
    }
}

/// The entries of a mapping, or none for null.
fn entries(v: &Value) -> Result<&[(String, Value)], String> {
    match v {
        Value::Map(m) => Ok(m),
        Value::None => Ok(&[]),
        _ => Err("parse error: cannot decode a scalar or sequence into a map".to_owned()),
    }
}

fn field<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key).unwrap_or(&Value::None)
}

/// A project's four dependency maps merged, later ones winning.
fn dependencies(project: &Value, v5: bool) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for key in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        for (name, dep) in entries(field(project, key))? {
            let version = if v5 {
                scalar(dep)?
            } else {
                entries(dep)?;
                scalar(field(dep, "version"))?
            };
            out.insert(name.clone(), version);
        }
    }
    Ok(out)
}

fn add_document(out: &mut Projects, doc: &Value, v5: bool) -> Result<(), String> {
    if matches!(doc, Value::None) {
        return Ok(());
    }
    entries(doc)?;
    let importers = field(doc, "importers");
    if matches!(importers, Value::None) {
        out.entry(".".to_owned())
            .or_default()
            .extend(dependencies(doc, v5)?);
        return Ok(());
    }
    for (project, deps) in entries(importers)? {
        out.entry(project.clone())
            .or_default()
            .extend(dependencies(deps, v5)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_version() {
        let v5 = "lockfileVersion: 5.4\nspecifiers:\n  a: ^1\ndependencies:\n  a: 1.0.0\ndevDependencies:\n  b: 2.0.0\n";
        let p = parse(v5).unwrap();
        assert_eq!(p["."]["a"], "1.0.0");
        assert_eq!(p["."]["b"], "2.0.0");
        let v6 = "lockfileVersion: '6.0'\nimporters:\n  .:\n    dependencies:\n      a:\n        specifier: ^1\n        version: 1.0.0\n  pkg/x:\n    devDependencies:\n      b:\n        specifier: link:../y\n        version: link:../y\n";
        let p = parse(v6).unwrap();
        assert_eq!(p["."]["a"], "1.0.0");
        assert_eq!(p["pkg/x"]["b"], "link:../y");
        let v9 = "---\nlockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      a:\n        version: 1.0.0\n---\nlockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      b:\n        version: 2.0.0\n";
        let p = parse(v9).unwrap();
        assert_eq!(p["."].len(), 2);
    }

    #[test]
    fn bad_lockfiles_are_errors() {
        assert!(
            parse("lockfileVersion: '7.0'\n")
                .unwrap_err()
                .contains("unsupported version")
        );
        assert!(
            parse("hello: world\n")
                .unwrap_err()
                .contains("failed to find lockfile version")
        );
        assert!(parse("").unwrap().is_empty());
    }
}
