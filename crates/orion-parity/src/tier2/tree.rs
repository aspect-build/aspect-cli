//! The BUILD files of a tree: what a tier-2 case's expectation covers and what
//! its run is compared on; and the state of every entry of a tree, which
//! tells whether a run wrote to it.

use std::collections::{BTreeMap, BTreeSet};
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

/// The paths whose [`Stat`] differs between the [`stat`]s `before` and
/// `after`, created and removed entries included, in path order.
pub fn changed(before: &BTreeMap<String, Stat>, after: &BTreeMap<String, Stat>) -> Vec<String> {
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    paths
        .into_iter()
        .filter(|p| before.get(*p) != after.get(*p))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[test]
    fn stat_changes_with_every_write_and_not_through_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("d")).unwrap();
        fs::write(root.join("d/b"), "b").unwrap();
        fs::write(root.join("a"), "a").unwrap();
        std::os::unix::fs::symlink("d", root.join("l")).unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1);
        for f in ["a", "d", "d/b"] {
            fs::File::open(root.join(f))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let before = stat(root).unwrap();
        assert_eq!(
            before
                .iter()
                .map(|(p, s)| (p.as_str(), s.0))
                .collect::<Vec<_>>(),
            [("a", 'f'), ("d", 'd'), ("d/b", 'f'), ("l", 'l')]
        );
        assert_eq!(stat(root).unwrap(), before);

        fs::write(root.join("a"), "a").unwrap();
        fs::write(root.join("c"), "").unwrap();
        fs::remove_file(root.join("d/b")).unwrap();
        assert_eq!(
            changed(&before, &stat(root).unwrap()),
            ["a", "c", "d", "d/b"]
        );
    }
}
