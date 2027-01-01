//! The format 2 manifest: zstd-compressed JSON.

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::Metadata;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::archive::SLICE_COUNT;
use crate::layout::relative;
use crate::{Error, Result};

pub const FORMAT: u32 = 2;

/// The most the restore reads of a compressed manifest, of the JSON it
/// decompresses to, and of the paths in it. A parsed path costs dozens of
/// bytes beyond its text, so the JSON cap alone would allow far more memory.
pub const MAX_MANIFEST_BYTES: u64 = 256 << 20;
pub const MAX_MANIFEST_JSON: u64 = 512 << 20;
pub const MAX_MANIFEST_PATHS: u64 = 8 << 20;

thread_local! {
    /// The paths the manifest being decoded on this thread may still hold.
    static PATHS_LEFT: Cell<u64> = const { Cell::new(u64::MAX) };
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub image_id: Option<String>,
    /// The warming paths that existed when the archive was written.
    pub paths: Vec<ArchivePath>,
    /// Parents before children. Includes the ancestors of every warming path.
    pub directories: Vec<Directory>,
    pub duplicates: Vec<Duplicate>,
    pub slices: Vec<Slice>,
    pub totals: Totals,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Directory {
    pub path: ArchivePath,
    pub mode: u32,
    pub mtime: Mtime,
}

/// A regular file whose content is stored once, at `source`, in a slice.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Duplicate {
    pub source: ArchivePath,
    pub path: ArchivePath,
    /// Further hard links to `path`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<ArchivePath>,
    pub size: u64,
    pub mode: u32,
    pub mtime: Mtime,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Slice {
    /// The object name within the archive prefix.
    pub name: String,
    /// SHA-256 of the compressed object, lowercase hex.
    pub sha256: String,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub entries: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    /// Regular files stored in slices, not counting their extra hard links.
    pub files: u64,
    pub symlinks: u64,
    /// Extra paths of a regular file with more than one link.
    pub hard_links: u64,
    pub directories: u64,
    /// Bytes of regular file content stored in slices.
    pub stored_bytes: u64,
    pub duplicate_files: u64,
    pub duplicate_bytes: u64,
    /// Files and directories that could not be read, as `tar
    /// --ignore-failed-read` skips them.
    pub skipped_unreadable: u64,
    /// Sockets, FIFOs and device nodes.
    pub skipped_special: u64,
    /// Files that shrank between the walk and the read. A file that grew is
    /// archived at its walk-time size and not counted.
    pub changed_while_reading: u64,
}

impl Manifest {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(self).map_err(|e| Error::Invalid(e.to_string()))?;
        let invalid = |e: std::io::Error| Error::Invalid(e.to_string());
        // The frame checksum is the manifest's only integrity check.
        let mut encoder = zstd::Encoder::new(Vec::new(), 10).map_err(invalid)?;
        encoder.include_checksum(true).map_err(invalid)?;
        std::io::Write::write_all(&mut encoder, &json).map_err(invalid)?;
        encoder.finish().map_err(invalid)
    }

    /// Decodes a manifest and checks everything in it the restore relies on,
    /// so that a bad one is rejected before the warming paths are cleared.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Self::decode_at_most(bytes, MAX_MANIFEST_JSON, MAX_MANIFEST_PATHS)
    }

    fn decode_at_most(bytes: &[u8], limit: u64, paths: u64) -> Result<Self> {
        let not_zstd = |e: std::io::Error| Error::Invalid(format!("manifest is not zstd: {e}"));
        let mut json = Vec::new();
        zstd::stream::read::Decoder::new(bytes)
            .map_err(not_zstd)?
            .take(limit + 1)
            .read_to_end(&mut json)
            .map_err(not_zstd)?;
        if json.len() as u64 > limit {
            return Err(Error::Invalid(format!(
                "manifest decompresses to more than {limit} bytes"
            )));
        }
        PATHS_LEFT.with(|left| left.set(paths));
        let parsed = serde_json::from_slice::<Manifest>(&json);
        PATHS_LEFT.with(|left| left.set(u64::MAX));
        drop(json);
        let manifest = parsed.map_err(|e| Error::Invalid(format!("manifest is not valid: {e}")))?;
        if manifest.format != FORMAT {
            return Err(Error::Invalid(format!(
                "manifest format {} is not {FORMAT}",
                manifest.format
            )));
        }
        manifest.check_slices()?;
        let every_path = manifest.paths.iter();
        let every_path = every_path.chain(manifest.directories.iter().map(|d| &d.path));
        let every_path = every_path.chain(
            manifest
                .duplicates
                .iter()
                .flat_map(|d| [&d.source, &d.path].into_iter().chain(d.links.iter())),
        );
        for path in every_path {
            relative(path.as_path())?;
        }
        let times = manifest.directories.iter().map(|d| (&d.path, d.mtime));
        let times = times.chain(manifest.duplicates.iter().map(|d| (&d.path, d.mtime)));
        for (path, mtime) in times {
            if mtime.to_system_time().is_none() {
                return Err(Error::Invalid(format!(
                    "manifest mtime {}.{} of {:?} is out of range",
                    mtime.secs, mtime.nanos, path.0
                )));
            }
        }
        Ok(manifest)
    }

    /// At most [`SLICE_COUNT`] slices, each named `NN.tar.zst` once and with
    /// a SHA-256.
    fn check_slices(&self) -> Result<()> {
        if self.slices.len() > SLICE_COUNT {
            return Err(Error::Invalid(format!(
                "manifest lists {} slices, more than {SLICE_COUNT}",
                self.slices.len()
            )));
        }
        let mut names = HashSet::new();
        for slice in &self.slices {
            let name = slice.name.as_bytes();
            let well_formed = name.len() == 10
                && name[..2].iter().all(u8::is_ascii_digit)
                && &name[2..] == b".tar.zst";
            if !well_formed || !names.insert(name) {
                return Err(Error::Invalid(format!(
                    "manifest slice name {:?} is malformed or repeated",
                    slice.name
                )));
            }
            let digest = slice.sha256.as_bytes();
            if digest.len() != 64
                || !digest
                    .iter()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(Error::Invalid(format!(
                    "manifest slice {} has no SHA-256",
                    slice.name
                )));
            }
        }
        Ok(())
    }
}

/// A modification time with nanoseconds. `nanos` is below one second and
/// counts forward from `secs`, also for times before 1970.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mtime {
    pub secs: i64,
    pub nanos: u32,
}

impl Mtime {
    pub fn of(metadata: &Metadata) -> Self {
        Self {
            secs: metadata.mtime(),
            nanos: metadata.mtime_nsec() as u32,
        }
    }

    /// `None` when `nanos` is not below a second or the time is outside what
    /// `SystemTime` holds.
    pub fn to_system_time(self) -> Option<SystemTime> {
        if self.nanos >= 1_000_000_000 {
            return None;
        }
        let base = if self.secs >= 0 {
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(self.secs as u64))?
        } else {
            SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(self.secs.unsigned_abs()))?
        };
        base.checked_add(Duration::from_nanos(self.nanos.into()))
    }

    /// Whether a tar header's whole, non-negative seconds lose information.
    pub(crate) fn needs_pax(self) -> bool {
        self.nanos != 0 || self.secs < 0
    }

    /// The PAX `mtime` record value: exact decimal seconds.
    pub(crate) fn to_pax(self) -> String {
        let total = i128::from(self.secs) * 1_000_000_000 + i128::from(self.nanos);
        let sign = if total < 0 { "-" } else { "" };
        let abs = total.unsigned_abs();
        format!("{sign}{}.{:09}", abs / 1_000_000_000, abs % 1_000_000_000)
    }

    pub(crate) fn parse_pax(value: &str) -> Option<Self> {
        let (negative, digits) = match value.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, value),
        };
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut nanos_text = fraction.chars().take(9).collect::<String>();
        while nanos_text.len() < 9 {
            nanos_text.push('0');
        }
        let total = whole
            .parse::<i128>()
            .ok()?
            .checked_mul(1_000_000_000)?
            .checked_add(nanos_text.parse::<i128>().ok()?)?;
        let total = if negative { -total } else { total };
        Some(Self {
            secs: i64::try_from(total.div_euclid(1_000_000_000)).ok()?,
            nanos: total.rem_euclid(1_000_000_000) as u32,
        })
    }
}

/// A path relative to the archive root. Serialized as a string when it is
/// UTF-8 and as `{"bytes": [...]}` otherwise, since Unix paths are bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArchivePath(pub PathBuf);

impl ArchivePath {
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl From<PathBuf> for ArchivePath {
    fn from(path: PathBuf) -> Self {
        Self(path)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum PathRepr {
    Text(String),
    Bytes { bytes: Vec<u8> },
}

impl Serialize for ArchivePath {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let bytes = self.0.as_os_str().as_bytes();
        match std::str::from_utf8(bytes) {
            Ok(text) => PathRepr::Text(text.to_string()),
            Err(_) => PathRepr::Bytes {
                bytes: bytes.to_vec(),
            },
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ArchivePath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let left = PATHS_LEFT.with(Cell::get);
        if left == 0 {
            return Err(serde::de::Error::custom("too many paths"));
        }
        PATHS_LEFT.with(|cell| cell.set(left - 1));
        let bytes = match PathRepr::deserialize(deserializer)? {
            PathRepr::Text(text) => text.into_bytes(),
            PathRepr::Bytes { bytes } => bytes,
        };
        Ok(Self(PathBuf::from(OsStr::from_bytes(&bytes))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_mtime_round_trips() {
        for (secs, nanos, text) in [
            (0, 0, "0.000000000"),
            (1_700_000_000, 5, "1700000000.000000005"),
            (-1, 250_000_000, "-0.750000000"),
            (-5, 0, "-5.000000000"),
            (i64::MAX, 999_999_999, "9223372036854775807.999999999"),
        ] {
            let mtime = Mtime { secs, nanos };
            assert_eq!(mtime.to_pax(), text);
            assert_eq!(Mtime::parse_pax(text), Some(mtime));
        }
        assert_eq!(
            Mtime::parse_pax("12.5"),
            Some(Mtime {
                secs: 12,
                nanos: 500_000_000
            })
        );
        assert_eq!(Mtime::parse_pax("12"), Some(Mtime { secs: 12, nanos: 0 }));
        assert_eq!(Mtime::parse_pax(""), None);
        assert_eq!(Mtime::parse_pax("1e3"), None);
        assert_eq!(Mtime::parse_pax(&"9".repeat(38)), None);
    }

    fn empty() -> Manifest {
        Manifest {
            format: FORMAT,
            image_id: None,
            paths: vec![],
            directories: vec![],
            duplicates: vec![],
            slices: vec![],
            totals: Totals::default(),
        }
    }

    #[test]
    fn rejects_times_a_system_time_cannot_hold() {
        for mtime in [
            Mtime {
                secs: i64::MAX,
                nanos: 1_000_000_000,
            },
            Mtime {
                secs: -1,
                nanos: u32::MAX,
            },
            Mtime {
                secs: 0,
                nanos: 1_000_000_000,
            },
        ] {
            assert_eq!(mtime.to_system_time(), None, "{mtime:?}");
            let directory = Directory {
                path: ArchivePath(PathBuf::from("d")),
                mode: 0o755,
                mtime,
            };
            let duplicate = Duplicate {
                source: ArchivePath(PathBuf::from("a")),
                path: ArchivePath(PathBuf::from("b")),
                links: vec![],
                size: 0,
                mode: 0o644,
                mtime,
            };
            for manifest in [
                Manifest {
                    directories: vec![directory],
                    ..empty()
                },
                Manifest {
                    duplicates: vec![duplicate],
                    ..empty()
                },
            ] {
                let err = Manifest::decode(&manifest.encode().unwrap()).unwrap_err();
                assert!(err.to_string().contains("out of range"), "{err}");
            }
        }
        for (secs, nanos) in [(i64::MAX, 999_999_999), (i64::MIN, 0), (1_700_000_000, 5)] {
            assert!(Mtime { secs, nanos }.to_system_time().is_some());
        }
    }

    #[test]
    fn rejects_a_manifest_that_decompresses_past_the_limit() {
        let bytes = empty().encode().unwrap();
        let json = serde_json::to_vec(&empty()).unwrap().len() as u64;
        assert!(Manifest::decode_at_most(&bytes, json, 0).is_ok());
        let err = Manifest::decode_at_most(&bytes, json - 1, 0).unwrap_err();
        assert!(err.to_string().contains("more than"), "{err}");
    }

    fn path(text: &str) -> ArchivePath {
        ArchivePath(PathBuf::from(text))
    }

    #[test]
    fn rejects_a_manifest_with_more_paths_than_the_limit() {
        let manifest = Manifest {
            paths: vec![path("a")],
            directories: vec![Directory {
                path: path("a/b"),
                mode: 0o755,
                mtime: Mtime::default(),
            }],
            ..empty()
        };
        let bytes = manifest.encode().unwrap();
        assert!(Manifest::decode_at_most(&bytes, MAX_MANIFEST_JSON, 2).is_ok());
        let err = Manifest::decode_at_most(&bytes, MAX_MANIFEST_JSON, 1).unwrap_err();
        assert!(err.to_string().contains("too many paths"), "{err}");
        // Other decoding on the thread is not limited afterwards.
        assert!(Manifest::decode(&bytes).is_ok());
    }

    #[test]
    fn rejects_a_path_that_climbs_out() {
        for bad in ["a/../../etc", ".."] {
            let duplicate = Duplicate {
                source: path("a/x"),
                path: path("a/y"),
                links: vec![path(bad)],
                size: 0,
                mode: 0o644,
                mtime: Mtime::default(),
            };
            let manifest = Manifest {
                duplicates: vec![duplicate],
                ..empty()
            };
            let err = Manifest::decode(&manifest.encode().unwrap()).unwrap_err();
            assert!(err.to_string().contains(".."), "{err}");
        }
    }

    #[test]
    fn rejects_a_malformed_slice_list() {
        let slice = |name: &str, sha256: &str| Slice {
            name: name.into(),
            sha256: sha256.into(),
            compressed_size: 1,
            uncompressed_size: 1,
            entries: 1,
        };
        let digest = "a".repeat(64);
        let good = Manifest {
            slices: vec![slice("00.tar.zst", &digest), slice("01.tar.zst", &digest)],
            ..empty()
        };
        assert!(Manifest::decode(&good.encode().unwrap()).is_ok());
        let too_many = (0..=SLICE_COUNT)
            .map(|i| slice(&format!("{i:02}.tar.zst"), &digest))
            .collect();
        for slices in [
            too_many,
            vec![slice("00.tar.zst", &digest), slice("00.tar.zst", &digest)],
            vec![slice("../00.tar.zst", &digest)],
            vec![slice("0a.tar.zst", &digest)],
            vec![slice("00.tar.zst", "A".repeat(64).as_str())],
            vec![slice("00.tar.zst", "")],
        ] {
            let manifest = Manifest { slices, ..empty() };
            assert!(Manifest::decode(&manifest.encode().unwrap()).is_err());
        }
    }

    #[test]
    fn non_utf8_paths_round_trip() {
        let paths = vec![
            ArchivePath(PathBuf::from("plain/path")),
            ArchivePath(PathBuf::from(OsStr::from_bytes(b"bad/\xff\xfe"))),
        ];
        let json = serde_json::to_string(&paths).unwrap();
        assert_eq!(json, r#"["plain/path",{"bytes":[98,97,100,47,255,254]}]"#);
        let back: Vec<ArchivePath> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, paths);
    }

    #[test]
    fn rejects_other_formats() {
        let manifest = Manifest {
            format: 3,
            image_id: None,
            paths: vec![],
            directories: vec![],
            duplicates: vec![],
            slices: vec![],
            totals: Totals::default(),
        };
        let err = Manifest::decode(&manifest.encode().unwrap()).unwrap_err();
        assert!(err.to_string().contains("format 3"), "{err}");
    }

    #[test]
    fn encodes_a_checksummed_frame() {
        let manifest = Manifest {
            format: FORMAT,
            image_id: Some("ami-1".into()),
            paths: vec![],
            directories: vec![],
            duplicates: vec![],
            slices: vec![],
            totals: Totals::default(),
        };
        let bytes = manifest.encode().unwrap();
        // Frame_Header_Descriptor follows the 4-byte magic; bit 2 is Content_Checksum_flag.
        assert_ne!(bytes[4] & 0b100, 0);
        assert_eq!(
            Manifest::decode(&bytes).unwrap().image_id.as_deref(),
            Some("ami-1")
        );
    }
}
