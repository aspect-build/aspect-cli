//! The BUILD files of a tree: what a tier-2 case's expectation covers and what
//! its run is compared on; and the state of every entry of a tree, which
//! tells whether a run wrote to it.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result};

use super::patch::Files;
use crate::compare::is_build_file;

/// Every file under `root` named `BUILD` or `BUILD.<anything>`, by path relative
/// to `root`, with its bytes. `.git` and symlinked directories are not entered.
pub fn build_files(root: &Path) -> Result<Files> {
    let mut out = Files::new();
    collect(root, "", &mut out)?;
    Ok(out)
}

fn collect(root: &Path, rel: &str, out: &mut Files) -> Result<()> {
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let ty = entry.file_type()?;
        if ty.is_dir() {
            if !(rel.is_empty() && name == ".git") {
                collect(root, &path, out)?;
            }
        } else if ty.is_file() && is_build_file(&name) {
            let bytes = fs::read(entry.path()).with_context(|| format!("reading {path}"))?;
            out.insert(path, bytes);
        }
    }
    Ok(())
}

/// An entry's kind (`d`irectory, `l`ink or `f`ile), size and modification
/// time.
pub type Stat = (char, u64, Option<SystemTime>);

/// Every entry under `root`, by path relative to `root`, with its [`Stat`];
/// links are not followed. Writing a file, or creating or removing an entry,
/// changes it.
pub fn stat(root: &Path) -> Result<BTreeMap<String, Stat>> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![String::new()];
    while let Some(rel) = dirs.pop() {
        let dir = root.join(&rel);
        for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let meta = entry.metadata()?;
            let kind = if meta.is_dir() {
                dirs.push(path.clone());
                'd'
            } else if meta.is_symlink() {
                'l'
            } else {
                'f'
            };
            out.insert(path, (kind, meta.len(), meta.modified().ok()));
        }
    }
    Ok(out)
}
