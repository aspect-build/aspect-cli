//! `large_files_manifest.txt`: the largest entries of an archive's warming
//! paths by disk usage, for a person looking into what an archive holds.
//!
//! The content is the output of
//! `du --all --one-file-system --human-readable` run on each warming path
//! from `/`, the largest [`LARGE_FILES_LINES`] lines first. As in `du`, a
//! directory's size includes everything under it, a file with several hard
//! links counts once per warming path, and a directory on another
//! filesystem is left out. Lines of equal size are ordered by path.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::layout::WarmingLayout;

pub const LARGE_FILES_MANIFEST: &str = "large_files_manifest.txt";
pub const LARGE_FILES_LINES: usize = 250;

/// The manifest for `layout`'s warming paths; missing paths are skipped.
pub fn large_files_manifest(layout: &WarmingLayout) -> String {
    let mut entries: Vec<(u64, String)> = Vec::new();
    for path in layout.warming_paths() {
        let Ok(metadata) = fs::symlink_metadata(layout.root().join(path)) else {
            continue;
        };
        let mut usage = Usage {
            root: layout.root(),
            device: metadata.dev(),
            linked: HashSet::new(),
            entries: &mut entries,
        };
        usage.visit(&path.to_string_lossy(), &metadata);
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    entries
        .iter()
        .take(LARGE_FILES_LINES)
        .map(|(bytes, path)| format!("{}\t{path}\n", human_size(*bytes)))
        .collect()
}

struct Usage<'a> {
    root: &'a Path,
    device: u64,
    /// Inodes with several links already counted.
    linked: HashSet<(u64, u64)>,
    entries: &'a mut Vec<(u64, String)>,
}

impl Usage<'_> {
    /// Records `rel` and everything under it, returning its disk usage.
    fn visit(&mut self, rel: &str, metadata: &fs::Metadata) -> u64 {
        if !metadata.is_dir()
            && metadata.nlink() > 1
            && !self.linked.insert((metadata.dev(), metadata.ino()))
        {
            return 0;
        }
        let mut bytes = metadata.blocks() * 512;
        if metadata.is_dir()
            && let Ok(children) = fs::read_dir(self.root.join(rel))
        {
            for child in children.flatten() {
                let Ok(child_metadata) = child.metadata() else {
                    continue;
                };
                if child_metadata.is_dir() && child_metadata.dev() != self.device {
                    continue;
                }
                let name = child.file_name();
                bytes += self.visit(
                    &format!("{rel}/{}", name.to_string_lossy()),
                    &child_metadata,
                );
            }
        }
        self.entries.push((bytes, rel.to_string()));
        bytes
    }
}

/// `du --human-readable`'s rendering: whole bytes below 1 KiB, else powers of
/// 1024 rounded up, with one decimal below 10.
fn human_size(bytes: u64) -> String {
    const UNITS: [char; 6] = ['K', 'M', 'G', 'T', 'P', 'E'];
    if bytes < 1024 {
        return bytes.to_string();
    }
    let bytes = u128::from(bytes);
    let mut unit = 0;
    let mut scale: u128 = 1024;
    while bytes >= scale * 1024 && unit + 1 < UNITS.len() {
        scale *= 1024;
        unit += 1;
    }
    let tenths = (bytes * 10).div_ceil(scale);
    if tenths < 100 {
        return format!("{}.{}{}", tenths / 10, tenths % 10, UNITS[unit]);
    }
    let whole = bytes.div_ceil(scale);
    if whole == 1024 && unit + 1 < UNITS.len() {
        return format!("1.0{}", UNITS[unit + 1]);
    }
    format!("{whole}{}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_render_as_du_renders_them() {
        for (bytes, want) in [
            (0, "0"),
            (512, "512"),
            (1023, "1023"),
            (1024, "1.0K"),
            (1025, "1.1K"),
            (1536, "1.5K"),
            (4096, "4.0K"),
            (10189, "10K"),
            (10240, "10K"),
            (10241, "11K"),
            ((1 << 20) - 1, "1.0M"),
            (1 << 20, "1.0M"),
            (5 << 30, "5.0G"),
            (123 << 30, "123G"),
        ] {
            assert_eq!(human_size(bytes), want, "{bytes}");
        }
    }

    fn expected_usage(dir: &Path) -> u64 {
        let metadata = fs::symlink_metadata(dir).unwrap();
        let mut bytes = metadata.blocks() * 512;
        if metadata.is_dir() {
            for child in fs::read_dir(dir).unwrap() {
                let child = child.unwrap().path();
                if !child.ends_with("big-link") {
                    bytes += expected_usage(&child);
                }
            }
        }
        bytes
    }

    #[test]
    fn lists_files_and_directories_largest_first() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let output = root.join("mnt/ephemeral/output");
        fs::create_dir_all(output.join("sub")).unwrap();
        fs::write(output.join("sub/big"), vec![1u8; 256 << 10]).unwrap();
        fs::write(output.join("small"), vec![1u8; 8 << 10]).unwrap();
        fs::hard_link(output.join("sub/big"), output.join("big-link")).unwrap();
        std::os::unix::fs::symlink("sub/big", output.join("link")).unwrap();
        let layout = WarmingLayout::new(crate::tests::STORAGE, crate::tests::STANDARD, "")
            .unwrap()
            .with_root(root);

        let manifest = large_files_manifest(&layout);
        let lines: Vec<(&str, &str)> = manifest
            .lines()
            .map(|line| line.split_once('\t').unwrap())
            .collect();
        let paths: Vec<&str> = lines.iter().map(|(_, path)| *path).collect();
        assert_eq!(paths[0], "mnt/ephemeral/output");
        let big = [
            "mnt/ephemeral/output/big-link",
            "mnt/ephemeral/output/sub/big",
        ]
        .iter()
        .filter(|p| paths.contains(p))
        .count();
        assert_eq!(big, 1, "a hard-linked file counts once:\n{manifest}");
        assert!(paths.contains(&"mnt/ephemeral/output/small"), "{manifest}");
        assert!(paths.contains(&"mnt/ephemeral/output/link"), "{manifest}");
        assert_eq!(
            lines[0].0,
            human_size(expected_usage(&output)),
            "{manifest}"
        );
    }
}
