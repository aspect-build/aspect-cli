//! Where warming paths live on disk and where archives live in the bucket.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::{Error, Result};

pub const CACHE_POINTER: &str = "cache-pointer";
pub const CACHE_POINTER_PREV: &str = "cache-pointer.prev";
pub const MANIFEST: &str = "manifest.json.zst";

/// The bucket prefix of one archive, ending in `/`.
pub fn archive_prefix(version: &str) -> String {
    format!("archives/warming-{version}/")
}

/// Reads a cache pointer object: a version is unix seconds, so anything but
/// ASCII digits (after trimming whitespace) is not one.
pub fn parse_version(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.to_string())
}

/// The paths a warming archive covers, relative to [`WarmingLayout::root`].
///
/// The runner names its standard paths; their contents are cleared before a
/// restore and they are owned by the runner user. Additional
/// paths are customer-configured, emptied (a directory) or removed (anything
/// else) before a restore, and keep the restoring user's ownership.
#[derive(Clone, Debug)]
pub struct WarmingLayout {
    root: PathBuf,
    standard: Vec<PathBuf>,
    additional: Vec<PathBuf>,
}

impl WarmingLayout {
    /// `storage_path` is the runner storage path, `standard_paths` the
    /// comma-separated standard warming paths and `additional_paths` the
    /// comma-separated additional ones, all read as absolute paths under `/`.
    /// Empty list entries are ignored; at least one standard path is required.
    pub fn new(
        storage_path: impl AsRef<Path>,
        standard_paths: &str,
        additional_paths: &str,
    ) -> Result<Self> {
        let storage = relative(storage_path.as_ref())?;
        let standard = parse_list(standard_paths)?;
        if standard.is_empty() {
            return Err(Error::Invalid("no standard warming paths".into()));
        }
        let additional = parse_list(additional_paths)?;
        // Clearing such a path would wipe the whole storage volume, including
        // what backs /tmp and the CI workdir, which the archive cannot restore.
        let (kind, path) = standard
            .iter()
            .map(|p| ("standard", p))
            .chain(additional.iter().map(|p| ("additional", p)))
            .find(|(_, p)| storage.starts_with(p))
            .unzip();
        if let (Some(kind), Some(path)) = (kind, path) {
            return Err(Error::Invalid(format!(
                "{kind} path /{} contains the storage path /{}",
                path.display(),
                storage.display()
            )));
        }
        Ok(Self {
            root: PathBuf::from("/"),
            standard,
            additional,
        })
    }

    /// Reads and writes every path under `root` instead of `/`.
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = root.into();
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Fails when a standard path is a symlink, which a restore refuses to
    /// clear: emptying it would empty its target.
    pub fn check_host(&self) -> Result<()> {
        for path in &self.standard {
            let abs = self.root.join(path);
            if fs::symlink_metadata(&abs).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(Error::Invalid(format!(
                    "standard warming path {} is a symlink",
                    abs.display()
                )));
            }
        }
        Ok(())
    }

    pub fn standard_paths(&self) -> &[PathBuf] {
        &self.standard
    }

    pub fn additional_paths(&self) -> &[PathBuf] {
        &self.additional
    }

    /// Standard paths, then additional paths.
    pub fn warming_paths(&self) -> impl Iterator<Item = &Path> {
        self.standard
            .iter()
            .chain(self.additional.iter())
            .map(PathBuf::as_path)
    }
}

/// Parses a comma-separated path list, skipping empty entries.
fn parse_list(paths: &str) -> Result<Vec<PathBuf>> {
    paths
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| relative(Path::new(p)))
        .collect()
}

/// Makes an absolute or relative path relative to the root, refusing `..`.
pub(crate) fn relative(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) if part.as_encoded_bytes().contains(&0) => {
                return Err(Error::Invalid(format!(
                    "path {} contains a NUL byte",
                    path.display()
                )));
            }
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(Error::Invalid(format!(
                    "path {} must not contain '..'",
                    path.display()
                )));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(Error::Invalid(format!(
            "path {} names the root",
            path.display()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STANDARD: &str = "/mnt/ephemeral/caches/repository,/mnt/ephemeral/bazel";

    #[test]
    fn relative_rejects_climbing_out_and_nul_bytes() {
        assert_eq!(relative(Path::new("/a/./b")).unwrap(), PathBuf::from("a/b"));
        for path in ["a/../b", "/", "a/b\0c"] {
            assert!(relative(Path::new(path)).is_err(), "{path:?}");
        }
    }

    #[test]
    fn rejects_a_path_containing_the_storage_path() {
        for paths in ["/mnt", "/mnt/ephemeral", "/opt/x, /mnt/"] {
            let err = WarmingLayout::new("/mnt/ephemeral", STANDARD, paths).unwrap_err();
            assert!(
                err.to_string().starts_with("additional path"),
                "{paths}: {err}"
            );
            let err = WarmingLayout::new("/mnt/ephemeral", paths, "").unwrap_err();
            assert!(
                err.to_string().starts_with("standard path"),
                "{paths}: {err}"
            );
        }
        let layout = WarmingLayout::new(
            "/mnt/ephemeral",
            STANDARD,
            "/mnt/ephemeral/caches/pnpm-store, /mnt2",
        )
        .unwrap();
        assert_eq!(layout.additional_paths().len(), 2);
    }

    #[test]
    fn requires_a_standard_path() {
        for paths in ["", " , ,"] {
            let err = WarmingLayout::new("/mnt/ephemeral", paths, "/opt/a").unwrap_err();
            assert!(
                err.to_string().contains("no standard warming paths"),
                "{err}"
            );
        }
    }

    #[test]
    fn parses_path_lists() {
        let layout = WarmingLayout::new(
            "/mnt/ephemeral",
            " /mnt/ephemeral/bazel ,, mnt/ephemeral/output/ ,",
            " /opt/a ,, opt/b/ ,",
        )
        .unwrap();
        assert_eq!(
            layout.standard_paths(),
            ["mnt/ephemeral/bazel", "mnt/ephemeral/output"].map(PathBuf::from)
        );
        assert_eq!(
            layout.additional_paths(),
            ["opt/a", "opt/b"].map(PathBuf::from)
        );
        assert!(WarmingLayout::new("/mnt/ephemeral", STANDARD, "/opt/../etc").is_err());
        assert!(WarmingLayout::new("/mnt/ephemeral", "/mnt/../etc", "").is_err());
        assert!(WarmingLayout::new("/", STANDARD, "").is_err());
    }

    #[test]
    fn parses_versions() {
        assert_eq!(
            parse_version(b"1796328420\n").as_deref(),
            Some("1796328420")
        );
        assert_eq!(parse_version(b" 12 ").as_deref(), Some("12"));
        assert_eq!(parse_version(b""), None);
        assert_eq!(parse_version(b"-1"), None);
        assert_eq!(parse_version(b"12/../x"), None);
    }
}
