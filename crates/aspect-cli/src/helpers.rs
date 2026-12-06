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
/// exists as a directory, `version.axl` left out, or the error of a filesystem operation
/// that failed.
///
/// Both lists follow `search_paths` order. Within one directory the scripts are sorted by
/// path, so the order they load in does not depend on the filesystem, and neither does
/// which of two clashing tasks is the later definition.
#[instrument]
pub async fn search_sources(
    search_paths: &Vec<PathBuf>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), std::io::Error> {
    let mut found: Vec<PathBuf> = vec![];
    let mut configs: Vec<PathBuf> = vec![];

    for dir in search_paths {
        let dir_metadata = fs::metadata(&dir).await;

        if dir_metadata.map_or_else(|_| false, |meta| meta.is_dir()) {
            let mut entries = fs::read_dir(&dir).await?;
            let mut scripts = vec![];
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                if path.ends_with(AXL_VERSION_EXTENSION) {
                    // version.axl files are not evaluated
                } else if path.ends_with(AXL_CONFIG_EXTENSION) {
                    configs.push(path);
                } else if path
                    .extension()
                    .map_or(false, |e| e == AXL_SCRIPT_EXTENSION)
                {
                    scripts.push(path);
                }
            }
            scripts.sort();
            found.extend(scripts);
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
}
