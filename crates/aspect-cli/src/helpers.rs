use std::path::{Path, PathBuf};

use axl_runtime::module::{AXL_CONFIG_EXTENSION, AXL_SCRIPT_EXTENSION, AXL_VERSION_EXTENSION};
use axl_runtime::project_root::DOT_ASPECT_FOLDER;
use tokio::fs;
use tracing::instrument;

/// User-global config file: `<home_dir>/.aspect/config.axl`, if it exists.
///
/// Callers append this after all project config.axl files so per-user
/// overrides are applied last among configs (explicit CLI flags still win
/// over any config value).
#[instrument]
pub async fn find_user_config(home_dir: Option<&Path>) -> Option<PathBuf> {
    let path = home_dir?.join(DOT_ASPECT_FOLDER).join(AXL_CONFIG_EXTENSION);
    match fs::metadata(&path).await {
        Ok(meta) if meta.is_file() => Some(path),
        _ => None,
    }
}

/// Returns a list of axl search paths by constructing paths from the
/// `aspect_root_dir` up to `current_work_dir`, appending `.aspect` to each.
/// If the relative path from `aspect_root_dir` to `current_work_dir` includes
/// a `.aspect` component, the search stops at the parent directory of that
/// `.aspect`, excluding `.aspect` and any subdirectories from the results.
#[instrument]
pub fn get_default_axl_search_paths(
    current_work_dir: &PathBuf,
    aspect_root_dir: &PathBuf,
) -> Vec<PathBuf> {
    if let Ok(rel_path) = current_work_dir.strip_prefix(aspect_root_dir) {
        let mut paths = vec![aspect_root_dir.join(DOT_ASPECT_FOLDER)];
        let mut current = aspect_root_dir.clone();
        for component in rel_path.components() {
            if component.as_os_str() == DOT_ASPECT_FOLDER {
                break;
            }
            current = current.join(component);
            paths.push(current.join(DOT_ASPECT_FOLDER));
        }
        paths
    } else {
        vec![]
    }
}

/// The `.axl` scripts and the `config.axl` files directly in each of `search_paths` that
/// exists as a directory, `version.axl` left out.
///
/// A directory that exists but cannot be listed, such as a `.aspect` without read
/// permission, fails with an error naming it, and so does a `.axl` entry whose type cannot
/// be read, such as one in a `.aspect` without search permission (the first such entry by
/// path): either would otherwise leave its tasks and config out of the run without a word.
/// A `.axl` link that cannot be followed is left out, as is any entry that is not a file.
///
/// Both lists follow `search_paths` order. Within one directory the scripts are sorted by
/// path, so the order they load in does not depend on the filesystem, and neither does
/// which of two clashing tasks is the later definition.
#[instrument]
pub async fn search_sources(
    search_paths: &Vec<PathBuf>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), anyhow::Error> {
    let unreadable =
        |path: &Path, e: std::io::Error| anyhow::anyhow!("failed to read {}: {e}", path.display());
    let mut found: Vec<PathBuf> = vec![];
    let mut configs: Vec<PathBuf> = vec![];

    for dir in search_paths {
        let dir_metadata = fs::metadata(&dir).await;

        if dir_metadata.map_or_else(|_| false, |meta| meta.is_dir()) {
            let mut entries = fs::read_dir(&dir).await.map_err(|e| unreadable(dir, e))?;
            let mut candidates = vec![];
            while let Some(entry) = entries.next_entry().await.map_err(|e| unreadable(dir, e))? {
                let path = entry.path();
                if path.ends_with(AXL_CONFIG_EXTENSION)
                    || (!path.ends_with(AXL_VERSION_EXTENSION)
                        && path.extension().is_some_and(|e| e == AXL_SCRIPT_EXTENSION))
                {
                    candidates.push(path);
                }
            }
            candidates.sort();
            for path in candidates {
                let meta = match fs::symlink_metadata(&path).await {
                    Ok(meta) => meta,
                    // Removed since the listing.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(unreadable(&path, e)),
                };
                let is_file = if meta.is_symlink() {
                    // A link that cannot be followed, to nothing or in a loop, is left
                    // out like any other entry that is not a file.
                    fs::metadata(&path).await.is_ok_and(|meta| meta.is_file())
                } else {
                    meta.is_file()
                };
                if !is_file {
                    continue;
                }
                if path.ends_with(AXL_CONFIG_EXTENSION) {
                    configs.push(path);
                } else {
                    found.push(path);
                }
            }
        }
    }

    Ok((found, configs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{TempDir, tempdir};
    use tokio::fs as tokio_fs;

    /// Set up a temp directory with the given markers. Each entry is a
    /// path relative to the temp root; empty content is written. Returns
    /// the temp handle (kept alive for the test) and the root path.
    async fn setup(layout: &[&str]) -> (TempDir, PathBuf) {
        let tmp = tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        for rel in layout {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                tokio_fs::create_dir_all(parent).await.unwrap();
            }
            tokio_fs::write(&p, "").await.unwrap();
        }
        (tmp, root)
    }

    /// `~/.aspect/config.axl` is found when present.
    #[tokio::test]
    async fn user_config_found_when_present() {
        let (_tmp, home) = setup(&[".aspect/config.axl"]).await;

        assert_eq!(
            find_user_config(Some(&home)).await,
            Some(home.join(".aspect/config.axl"))
        );
    }

    /// Missing file, missing home dir, and a `config.axl` directory all
    /// resolve to no user config.
    #[tokio::test]
    async fn user_config_absent_cases() {
        let (_tmp, home) = setup(&[]).await;
        assert_eq!(find_user_config(Some(&home)).await, None);
        assert_eq!(find_user_config(None).await, None);

        tokio_fs::create_dir_all(home.join(".aspect/config.axl"))
            .await
            .unwrap();
        assert_eq!(find_user_config(Some(&home)).await, None);
    }

    /// A directory's scripts come back sorted by path, after those of the
    /// directories searched before it, whatever order `read_dir` gives:
    /// the files are created out of order, neither sorted nor reversed.
    #[tokio::test]
    async fn scripts_come_back_sorted_within_each_directory() {
        let (_tmp, root) = setup(&[
            "b/mid.axl",
            "b/zeta.axl",
            "b/alpha.axl",
            "a/mid.axl",
            "a/config.axl",
            "a/early.axl",
            "a/late.axl",
        ])
        .await;
        let (scripts, configs) = search_sources(&vec![root.join("b"), root.join("a")])
            .await
            .unwrap();
        assert_eq!(
            scripts,
            [
                "b/alpha.axl",
                "b/mid.axl",
                "b/zeta.axl",
                "a/early.axl",
                "a/late.axl",
                "a/mid.axl",
            ]
            .map(|p| root.join(p))
        );
        assert_eq!(configs, [root.join("a/config.axl")]);
    }

    /// The error a search of `dir`, chmod-ed to `mode`, ends with. `None` when it
    /// succeeds. The mode is restored before returning, so the temp dir can be removed.
    #[cfg(unix)]
    async fn search_error_with_mode(dir: &Path, mode: u32) -> Option<String> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        let result = search_sources(&vec![dir.to_path_buf()]).await;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        result.err().map(|e| e.to_string())
    }

    /// Whether this process ignores file permissions, as root does, so the
    /// permission tests have nothing to check.
    #[cfg(unix)]
    fn permissions_ignored(dir: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(dir).is_ok();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        readable
    }

    /// A `.aspect` that exists but cannot be listed fails the search with an
    /// error naming it, not a bare "Permission denied".
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unlistable_directory_is_named() {
        let (_tmp, root) = setup(&[".aspect/config.axl", ".aspect/task.axl"]).await;
        let dir = root.join(".aspect");
        if permissions_ignored(&dir) {
            return;
        }
        let err = search_error_with_mode(&dir, 0o000).await.expect("an error");
        assert_eq!(
            err,
            format!(
                "failed to read {}: Permission denied (os error 13)",
                dir.display()
            )
        );
    }

    /// A `.aspect` that can be listed but not searched fails on its first
    /// `.axl` entry by path, naming it, rather than leaving every task and
    /// config out. The entries are created out of order.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unsearchable_directory_names_its_entry() {
        let (_tmp, root) = setup(&[
            ".aspect/task.axl",
            ".aspect/config.axl",
            ".aspect/build.axl",
            ".aspect/lint.axl",
        ])
        .await;
        let dir = root.join(".aspect");
        if permissions_ignored(&dir) {
            return;
        }
        let err = search_error_with_mode(&dir, 0o444).await.expect("an error");
        assert_eq!(
            err,
            format!(
                "failed to read {}: Permission denied (os error 13)",
                dir.join("build.axl").display()
            )
        );
    }

    /// Entries that are not `.axl` sources are never checked, so an
    /// unsearchable directory holding none still searches cleanly.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unsearchable_directory_without_sources_is_empty() {
        let (_tmp, root) = setup(&[".aspect/version.axl", ".aspect/config.json"]).await;
        let dir = root.join(".aspect");
        if permissions_ignored(&dir) {
            return;
        }
        assert_eq!(search_error_with_mode(&dir, 0o444).await, None);
    }

    /// `.axl` links that cannot be followed (to nothing, through a file, or in a
    /// loop) and `.axl` directories are left out without an error; a link to a
    /// file is a source like the file itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn axl_entries_that_are_not_files_are_left_out() {
        use std::os::unix::fs::symlink;
        let (_tmp, root) = setup(&[".aspect/real.axl", ".aspect/plain"]).await;
        let dir = root.join(".aspect");
        symlink("missing.axl", dir.join("dangling.axl")).unwrap();
        symlink("plain/x.axl", dir.join("through_file.axl")).unwrap();
        symlink("loop.axl", dir.join("loop.axl")).unwrap();
        symlink("real.axl", dir.join("linked.axl")).unwrap();
        tokio_fs::create_dir(dir.join("folder.axl")).await.unwrap();
        tokio_fs::create_dir(dir.join("config.axl")).await.unwrap();
        let (scripts, configs) = search_sources(&vec![dir.clone()]).await.unwrap();
        assert_eq!(scripts, [dir.join("linked.axl"), dir.join("real.axl")]);
        assert!(configs.is_empty());
    }
}
