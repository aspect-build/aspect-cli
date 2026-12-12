//! Where warming paths live on disk and where archives live in the bucket.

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
/// The standard paths sit under the runner storage path; their contents are
/// cleared before a restore and they are owned by the runner user. Additional
/// paths are customer-configured, emptied (a directory) or removed (anything
/// else) before a restore, and keep the restoring user's ownership.
#[derive(Clone, Debug)]
pub struct WarmingLayout {
    root: PathBuf,
    standard: Vec<PathBuf>,
    additional: Vec<PathBuf>,
}

impl WarmingLayout {
    /// `storage_path` is the runner storage path (for example
    /// `/mnt/ephemeral`) and `additional_paths` the comma-separated list of
    /// additional warming paths, both read as absolute paths under `/`.
    pub fn new(storage_path: impl AsRef<Path>, additional_paths: &str) -> Result<Self> {
        let storage = relative(storage_path.as_ref())?;
        let standard = [
            "caches/repository",
            "bazel",
            "output",
            "caches/aspect-launcher",
            "caches/aspect-cli",
        ]
        .iter()
        .map(|p| storage.join(p))
        .collect();
        let additional = additional_paths
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| relative(Path::new(p)))
            .collect::<Result<Vec<_>>>()?;
        // Clearing such a path would wipe the whole storage volume, including
        // what backs /tmp and the CI workdir, which the archive cannot restore.
        if let Some(path) = additional.iter().find(|p| storage.starts_with(p)) {
            return Err(Error::Invalid(format!(
                "additional path /{} contains the storage path /{}",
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

/// Makes an absolute or relative path relative to the root, refusing `..`.
pub(crate) fn relative(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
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

    #[test]
    fn rejects_an_additional_path_containing_the_storage_path() {
        for paths in ["/mnt", "/mnt/ephemeral", "/opt/x, /mnt/"] {
            let err = WarmingLayout::new("/mnt/ephemeral", paths).unwrap_err();
            assert!(
                err.to_string().contains("contains the storage path"),
                "{paths}: {err}"
            );
        }
        let layout =
            WarmingLayout::new("/mnt/ephemeral", "/mnt/ephemeral/caches/pnpm-store, /mnt2")
                .unwrap();
        assert_eq!(layout.additional_paths().len(), 2);
    }

    #[test]
    fn parses_paths_like_archive_sh() {
        let layout = WarmingLayout::new("/mnt/ephemeral", " /opt/a ,, opt/b/ ,").unwrap();
        assert_eq!(
            layout.standard_paths(),
            [
                "mnt/ephemeral/caches/repository",
                "mnt/ephemeral/bazel",
                "mnt/ephemeral/output",
                "mnt/ephemeral/caches/aspect-launcher",
                "mnt/ephemeral/caches/aspect-cli",
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            layout.additional_paths(),
            ["opt/a", "opt/b"].map(PathBuf::from)
        );
        assert!(WarmingLayout::new("/mnt/ephemeral", "/opt/../etc").is_err());
        assert!(WarmingLayout::new("/", "").is_err());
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
