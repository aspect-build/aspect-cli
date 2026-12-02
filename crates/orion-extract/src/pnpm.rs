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
//! without them. Scalars are read as their text, as YAML decodes them into Go
//! strings.
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `projects` | a dict of project directory (as the lockfile writes it, relative to its directory) to a dict of package name to version |
//! | `error` | why the lockfile cannot be read, or `""`; `projects` is then empty |

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use yaml_rust::{Yaml, YamlLoader};

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `orion.extract.pnpm_lock`.
pub struct PnpmLock;

impl Kind for PnpmLock {
    fn id(&self) -> &'static str {
        "pnpm_lock"
    }

    fn version(&self) -> u32 {
        1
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
            .map(|(p, deps)| (p, Value::Map(deps.into_iter().map(|(k, v)| (k, Value::String(v))).collect())))
            .collect();
        Ok(Value::record([("projects", Value::Map(projects)), ("error", Value::String(error))]))
    }
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*lockfileVersion: '?(\d+\.\d+)'?").expect("the version pattern compiles"))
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
    let docs = YamlLoader::load_from_str(rest).map_err(|e| format!("parse error: {e}"))?;
    let mut out = Projects::new();
    match major {
        5 | 6 => {
            if let Some(doc) = docs.first() {
                add_document(&mut out, doc, major == 5)?;
            }
        }
        9 => {
            for doc in &docs {
                add_document(&mut out, doc, false)?;
            }
        }
        _ => return Err(format!("unsupported version: {version}")),
    }
    Ok(out)
}

/// A scalar's text, as YAML decodes it into a Go string.
fn scalar(y: &Yaml) -> Result<String, String> {
    match y {
        Yaml::String(s) | Yaml::Real(s) => Ok(s.clone()),
        Yaml::Integer(i) => Ok(i.to_string()),
        Yaml::Boolean(b) => Ok(b.to_string()),
        Yaml::Null => Ok(String::new()),
        other => Err(format!("parse error: cannot decode {other:?} into a string")),
    }
}

/// The entries of a mapping, or none for null.
fn entries(y: &Yaml) -> Result<Vec<(&Yaml, &Yaml)>, String> {
    match y {
        Yaml::Hash(h) => Ok(h.iter().collect()),
        Yaml::Null | Yaml::BadValue => Ok(Vec::new()),
        other => Err(format!("parse error: cannot decode {other:?} into a map")),
    }
}

fn field<'a>(y: &'a Yaml, key: &str) -> &'a Yaml {
    &y[key]
}

/// A project's four dependency maps merged, later ones winning.
fn dependencies(project: &Yaml, v5: bool) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for key in ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"] {
        for (name, dep) in entries(field(project, key))? {
            let version = if v5 {
                scalar(dep)?
            } else {
                let mut version = String::new();
                for (k, v) in entries(dep)? {
                    if scalar(k)? == "version" {
                        version = scalar(v)?;
                    }
                }
                version
            };
            out.insert(scalar(name)?, version);
        }
    }
    Ok(out)
}

fn add_document(out: &mut Projects, doc: &Yaml, v5: bool) -> Result<(), String> {
    if matches!(doc, Yaml::Null) {
        return Ok(());
    }
    entries(doc)?;
    let importers = field(doc, "importers");
    if matches!(importers, Yaml::BadValue | Yaml::Null) {
        out.entry(".".to_owned()).or_default().extend(dependencies(doc, v5)?);
        return Ok(());
    }
    for (project, deps) in entries(importers)? {
        out.entry(scalar(project)?).or_default().extend(dependencies(deps, v5)?);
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
        assert!(parse("lockfileVersion: '7.0'\n").unwrap_err().contains("unsupported version"));
        assert!(parse("hello: world\n").unwrap_err().contains("failed to find lockfile version"));
        assert!(parse("").unwrap().is_empty());
    }
}
