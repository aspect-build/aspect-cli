//! The BUILD files of a tree: what a tier-2 case's expectation covers and what
//! its run is compared on.

use std::fs;
use std::path::Path;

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
