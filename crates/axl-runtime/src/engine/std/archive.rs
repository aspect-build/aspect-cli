//! `std.archive`: unpacking an archive, such as a downloaded tool release,
//! into a folder.
//!
//! The format comes from the archive's file name, or from `format` when the
//! name says nothing (a download saved under a name of its own). Every entry
//! must land inside the output folder: an absolute name, a `..` in a name, a
//! hard link to a name like that or to a symbolic link, or a symbolic link
//! whose target leaves the folder fails the whole extraction, and a folder an
//! earlier entry made cannot be used to write outside it. A file's permission
//! bits are kept, so an executable stays executable, except setuid and the
//! like and write access for group and others ([`MODE_MASK`]), since what is
//! unpacked may be run later without being checked again. A zip file entry
//! with no mode gets [`FILE_MODE`], and every folder made, the output's
//! included, gets [`DIR_MODE`], whatever the archive says, so a read-only
//! one can still be filled, and later removed, and no other user can swap a
//! file in it. Both are less the umask.
//!
//! Input a decoder or the tar reader rejects is `invalid_data`, whatever kind
//! the library gave it (`invalid_input`, `unexpected_eof`, `other`), so
//! `invalid_data` means a bad archive and `invalid_input` a format not known.
//!
//! A symbolic link's target may climb (`..`) only before it descends, and no
//! higher than the folder holding the link: `a/..` is refused, since `a` may
//! be a link itself (made before or after) and resolve somewhere `..` from
//! which is outside. With every link built that way, a target only ever
//! climbs from a real folder inside the output and then descends through
//! names that, links or not, resolve inside, so no chain of links leaves it.

use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Component, Path, PathBuf};

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::{NoSerialize, ProvidesStaticType, StarlarkValue, starlark_value};
use starlark::{starlark_module, starlark_simple_value, values};

use crate::engine::error::IoError;

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.Archive>")]
pub struct Archive;

starlark_simple_value!(Archive);

#[starlark_value(type = "std.Archive")]
impl<'v> StarlarkValue<'v> for Archive {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("archive_methods", archive_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn archive_methods(registry: &mut MethodsBuilder) {
    /// Unpacks the archive at `archive` into the folder `output`, which is
    /// made when missing; entries already there are overwritten.
    ///
    /// The format is read from `archive`'s name: `.tar.gz` or `.tgz`,
    /// `.tar.xz` or `.txz`, `.tar.zst` or `.tzst`, `.tar`, or `.zip`. Pass
    /// `format` (one of those, without the dot) for a file whose name does
    /// not say. An `.xz` archive is decompressed in memory.
    ///
    /// Every entry must land inside `output`: an absolute name, a `..` in a
    /// name, a link (hard or symbolic) whose target leaves `output`, a hard
    /// link to a symbolic link, or a symbolic link whose target has a `..`
    /// after a name (`a/..`) fails the extraction with `kind`
    /// `"invalid_data"`, and the entries before it stay unpacked, so unpack
    /// into a fresh folder and drop it on failure.
    /// A file's permission bits are kept, so an executable stays executable,
    /// except setuid, setgid, sticky and write access for group and others.
    /// A zip file entry with no mode gets `0o644`, and a folder `0o755`,
    /// less the umask.
    ///
    /// Raises `std.io.Error`: `"invalid_input"` for a format it cannot tell
    /// or does not know, `"invalid_data"` for a corrupt or unsafe archive,
    /// and the operating system's kind for a failed read or write.
    fn extract<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] archive: &str,
        #[starlark(require = named)] output: &str,
        #[starlark(require = named, default = NoneOr::None)] format: NoneOr<&str>,
    ) -> anyhow::Result<NoneType> {
        let format = match format.into_option() {
            Some(name) => Format::parse(name).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown archive format {name:?}; {SUPPORTED}"),
                )
            }),
            None => Format::from_file_name(archive).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "cannot tell the archive format of {archive}; pass `format`. {SUPPORTED}"
                    ),
                )
            }),
        };
        format
            .and_then(|format| extract(Path::new(archive), Path::new(output), format))
            .map_err(|err| anyhow::Error::from(IoError::from(err)))?;
        Ok(NoneType)
    }
}

/// The permission bits a file entry's mode keeps: no setuid, setgid or
/// sticky bit, and write access for its owner alone.
const MODE_MASK: u32 = 0o755;

/// The mode of a zip file entry that has none, before the umask.
const FILE_MODE: u32 = 0o644;

/// The mode of every folder `extract` makes, before the umask.
const DIR_MODE: u32 = 0o755;

const SUPPORTED: &str = "Supported: tar.gz (tgz), tar.xz (txz), tar.zst (tzst), tar, zip.";

/// An archive format `extract` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Tar,
    TarGz,
    TarXz,
    TarZst,
    Zip,
}

impl Format {
    /// The format `name` spells, with or without a leading dot.
    pub(crate) fn parse(name: &str) -> Option<Format> {
        match name.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "tar" => Some(Format::Tar),
            "tar.gz" | "tgz" => Some(Format::TarGz),
            "tar.xz" | "txz" => Some(Format::TarXz),
            "tar.zst" | "tzst" => Some(Format::TarZst),
            "zip" => Some(Format::Zip),
            _ => None,
        }
    }

    /// The format a file named `name` (or a path ending in it) is in, by its
    /// extension.
    pub(crate) fn from_file_name(name: &str) -> Option<Format> {
        let name = name.to_ascii_lowercase();
        [
            (".tar.gz", Format::TarGz),
            (".tgz", Format::TarGz),
            (".tar.xz", Format::TarXz),
            (".txz", Format::TarXz),
            (".tar.zst", Format::TarZst),
            (".tzst", Format::TarZst),
            (".tar", Format::Tar),
            (".zip", Format::Zip),
        ]
        .into_iter()
        .find(|(ext, _)| name.ends_with(ext))
        .map(|(_, format)| format)
    }
}

/// Unpack `archive`, in `format`, into `output`; see the module docs for what
/// is refused.
pub(crate) fn extract(archive: &Path, output: &Path, format: Format) -> io::Result<()> {
    let at = |err: io::Error| with_context(err, &archive.display());
    let file = fs::File::open(archive).map_err(at)?;
    create_dirs(output).map_err(at)?;
    let root = output.canonicalize().map_err(at)?;
    unpack(file, &root, format).map_err(at)
}

fn unpack(file: fs::File, root: &Path, format: Format) -> io::Result<()> {
    match format {
        Format::Tar => extract_tar(file, root),
        Format::TarGz => extract_tar(Decoded(flate2::read::MultiGzDecoder::new(file)), root),
        Format::TarZst => extract_tar(Decoded(zstd::stream::read::Decoder::new(file)?), root),
        Format::TarXz => {
            let mut tar = Vec::new();
            lzma_rs::xz_decompress(&mut BufReader::new(file), &mut tar)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
            extract_tar(io::Cursor::new(tar), root)
        }
        Format::Zip => extract_zip(file, root),
    }
}

/// A decompressing reader whose errors are [`corrupt`]'s.
struct Decoded<R>(R);

impl<R: Read> Read for Decoded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(corrupt)
    }
}

/// `err`, raised reading an archive, as `invalid_data` unless the operating
/// system raised it: what a decoder or parser does not accept is a bad
/// archive, whatever kind the library chose.
fn corrupt(err: io::Error) -> io::Error {
    if err.raw_os_error().is_some() || err.kind() == io::ErrorKind::InvalidData {
        err
    } else {
        io::Error::new(io::ErrorKind::InvalidData, err)
    }
}

/// Unpack a tar read from `reader` into `root`. An entry named for `root`
/// itself (`.` or `./`), of any type, is skipped, as the tar crate does:
/// there is nothing to make.
fn extract_tar(reader: impl Read, root: &Path) -> io::Result<()> {
    use tar::EntryType;
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(false);
    archive.set_mask(0o777 & !MODE_MASK);
    archive.set_overwrite(true);
    for entry in archive.entries().map_err(corrupt)? {
        let mut entry = entry.map_err(corrupt)?;
        let name = entry.path().map_err(corrupt)?.into_owned();
        let at = |err: io::Error| with_context(err, &name.display());
        let kind = entry.header().entry_type();
        if matches!(
            kind,
            EntryType::XGlobalHeader
                | EntryType::XHeader
                | EntryType::GNULongName
                | EntryType::GNULongLink
        ) {
            continue;
        }
        let rel = enclosed(&name).map_err(at)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        if is_folder(&entry) {
            make_dir(root, &rel).map_err(at)?;
            continue;
        }
        match kind {
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                make_parent(root, &root.join(&rel)).map_err(at)?;
            }
            EntryType::Symlink | EntryType::Link => {
                let target = entry
                    .link_name()
                    .map_err(corrupt)?
                    .ok_or_else(|| unsafe_entry("a link without a target"))
                    .map_err(at)?
                    .into_owned();
                if kind == EntryType::Symlink {
                    symlink_target_inside(root, &rel, &target).map_err(at)?;
                } else {
                    hard_link_target_inside(root, &target).map_err(at)?;
                    let dest = root.join(&rel);
                    make_parent(root, &dest).map_err(at)?;
                    remove_existing(&dest).map_err(at)?;
                }
            }
            other => {
                return Err(at(unsafe_entry(&format!(
                    "unsupported entry type {other:?}"
                ))));
            }
        }
        if !entry.unpack_in(root).map_err(at)? {
            return Err(at(unsafe_entry("it would land outside the output folder")));
        }
    }
    Ok(())
}

/// Whether the tar crate would unpack `entry` as a folder: a folder entry,
/// or, in a pre-POSIX header, a file entry whose name ends in `/`. Every
/// folder is made by [`make_dir`] instead, with the default permissions.
fn is_folder<R: Read>(entry: &tar::Entry<R>) -> bool {
    use tar::EntryType;
    let header = entry.header();
    match header.entry_type() {
        EntryType::Directory => true,
        EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
            header.as_ustar().is_none() && entry.path_bytes().ends_with(b"/")
        }
        _ => false,
    }
}

fn extract_zip(file: fs::File, root: &Path) -> io::Result<()> {
    let mut zip = zip::ZipArchive::new(file).map_err(zip_error)?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(zip_error)?;
        let name = PathBuf::from(entry.name().map_err(zip_error)?.as_ref());
        let at = |err: io::Error| with_context(err, &name.display());
        let rel = enclosed(&name).map_err(at)?;
        let dest = root.join(&rel);
        if entry.is_dir() {
            make_dir(root, &rel).map_err(at)?;
            continue;
        }
        make_parent(root, &dest).map_err(at)?;
        if entry.is_symlink() {
            let mut target = String::new();
            entry
                .read_to_string(&mut target)
                .map_err(corrupt)
                .map_err(at)?;
            symlink_target_inside(root, &rel, Path::new(&target)).map_err(at)?;
            remove_existing(&dest).map_err(at)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dest).map_err(at)?;
            #[cfg(not(unix))]
            return Err(at(unsafe_entry("symbolic links need a Unix host")));
            continue;
        }
        remove_existing(&dest).map_err(at)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, FILE_MODE);
        let mut out = options.open(&dest).map_err(at)?;
        io::copy(&mut entry, &mut out)
            .map_err(corrupt)
            .map_err(at)?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            out.set_permissions(fs::Permissions::from_mode(mode & MODE_MASK))
                .map_err(at)?;
        }
    }
    Ok(())
}

/// Remove the file or link at `dest`, if any, so that an entry replaces it:
/// a read-only file is not opened for writing, a link is not written
/// through, and a hard link does not fail on a name already taken.
fn remove_existing(dest: &Path) -> io::Result<()> {
    match fs::remove_file(dest) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// `name`, an entry's name, as a path relative to the output folder; an error
/// for an absolute name or one with a `..` in it.
fn enclosed(name: &Path) -> io::Result<PathBuf> {
    let mut rel = PathBuf::new();
    for part in name.components() {
        match part {
            Component::Normal(p) => rel.push(p),
            Component::CurDir => {}
            Component::ParentDir => return Err(unsafe_entry("its name has a `..` in it")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(unsafe_entry("its name is absolute"));
            }
        }
    }
    Ok(rel)
}

/// An error unless a symbolic link at `rel` (relative to `root`, the
/// resolved output folder) pointing at `target` stays inside the folder,
/// by the rule in the module docs. The link's folder is made and resolved
/// first, so an earlier entry's link (`a -> .`, then `a/x -> ../out`) can't
/// move where `..` starts from.
fn symlink_target_inside(root: &Path, rel: &Path, target: &Path) -> io::Result<()> {
    let dest = root.join(rel);
    make_parent(root, &dest)?;
    let parent = dest.parent().unwrap_or(root).canonicalize()?;
    let mut at: Vec<_> = parent
        .strip_prefix(root)
        .map_err(|_| unsafe_entry("it would land outside the output folder"))?
        .components()
        .collect();
    let mut descended = false;
    for part in target.components() {
        match part {
            Component::Normal(_) => {
                at.push(part);
                descended = true;
            }
            Component::CurDir => {}
            Component::ParentDir if descended => {
                return Err(unsafe_entry(&format!(
                    "its link to {} climbs after it descends",
                    target.display()
                )));
            }
            Component::ParentDir => {
                if at.pop().is_none() {
                    return Err(unsafe_entry(&format!(
                        "its link to {} leaves the output folder",
                        target.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(unsafe_entry(&format!(
                    "its link to {} is absolute",
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

/// An error unless a hard link to `target`, an entry's link name, names a
/// path inside `root` that is not a symbolic link: a hard link to one is a
/// second link with the same target in another folder, where it could reach
/// further.
fn hard_link_target_inside(root: &Path, target: &Path) -> io::Result<()> {
    let rel = enclosed(target)?;
    match fs::symlink_metadata(root.join(rel)) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(unsafe_entry("it is a hard link to a symbolic link"))
        }
        _ => Ok(()),
    }
}

/// Make the folder `rel` (relative to `root`; empty for `root` itself), and
/// refuse it when an earlier entry's link took it outside `root`.
fn make_dir(root: &Path, rel: &Path) -> io::Result<()> {
    if rel.as_os_str().is_empty() {
        return Ok(());
    }
    let dest = root.join(rel);
    make_parent(root, &dest)?;
    create_dirs(&dest)?;
    inside(root, &dest)
}

/// Make `dest`'s folder, and refuse it when an earlier entry's link took it
/// outside `root`.
fn make_parent(root: &Path, dest: &Path) -> io::Result<()> {
    let parent = dest.parent().unwrap_or(root);
    create_dirs(parent)?;
    inside(root, parent)
}

/// Make the folder `path` and those above it that are missing, each
/// [`DIR_MODE`] less the umask.
fn create_dirs(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, DIR_MODE);
    builder.create(path)
}

/// An error unless `path`, resolved, is under `root` (itself resolved).
fn inside(root: &Path, path: &Path) -> io::Result<()> {
    if path.canonicalize()?.starts_with(root) {
        Ok(())
    } else {
        Err(unsafe_entry("it would land outside the output folder"))
    }
}

fn unsafe_entry(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("refused: {why}"))
}

fn zip_error(err: zip::result::ZipError) -> io::Error {
    match err {
        zip::result::ZipError::Io(err) => err,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

fn with_context(err: io::Error, what: &dyn std::fmt::Display) -> io::Error {
    io::Error::new(err.kind(), format!("{what}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// A tar holding `bin/tool` (mode 0755, "#!/bin/sh"), `doc/README`
    /// (0644) and the symlink `bin/alias -> tool`.
    fn sample_tar() -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut add = |name: &str, mode: u32, body: &[u8]| {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(mode);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, name, body).unwrap();
        };
        add("bin/tool", 0o755, b"#!/bin/sh\n");
        add("doc/README", 0o644, b"read me\n");
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        b.append_link(&mut h, "bin/alias", "tool").unwrap();
        b.into_inner().unwrap()
    }

    /// A tar of pre-POSIX headers, each a regular entry `(name, mode, body)`
    /// whose raw header name is `name`, bypassing the builder's own refusal
    /// of `..` and absolute names and its dropping of a trailing `/`.
    fn old_tar(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, mode, body) in entries {
            let mut h = tar::Header::new_old();
            h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            h.set_size(body.len() as u64);
            h.set_mode(*mode);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            out.extend_from_slice(h.as_bytes());
            out.extend_from_slice(body);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
        out.extend_from_slice(&[0; 1024]);
        out
    }

    /// A tar with one file, holding "x", whose raw header name is `name`.
    fn tar_named(name: &str) -> Vec<u8> {
        old_tar(&[(name, 0o644, b"x")])
    }

    fn tar_symlink(name: &str, target: &str) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        b.append_link(&mut h, name, target).unwrap();
        b.into_inner().unwrap()
    }

    /// An uncompressed tar of the symlinks `(name, target)`, in order.
    fn tar_links(links: &[(&str, &str)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, target) in links {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            tar.append_link(&mut header, name, target).unwrap();
        }
        tar.into_inner().unwrap()
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn xz_compress(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        lzma_rs::xz_compress(&mut io::Cursor::new(data), &mut out).unwrap();
        out
    }

    fn zstd_compress(data: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(io::Cursor::new(data), 0).unwrap()
    }

    /// A zip holding `bin/tool` (0755), `doc/README` (0644) and the symlink
    /// `bin/alias -> tool`, deflated.
    fn sample_zip() -> Vec<u8> {
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        w.start_file("bin/tool", opts.unix_permissions(0o755))
            .unwrap();
        w.write_all(b"#!/bin/sh\n").unwrap();
        w.start_file("doc/README", opts.unix_permissions(0o644))
            .unwrap();
        w.write_all(b"read me\n").unwrap();
        w.add_symlink("bin/alias", "tool", opts).unwrap();
        w.finish().unwrap().into_inner()
    }

    fn zip_with(name: &str, symlink_to: Option<&str>) -> Vec<u8> {
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default();
        match symlink_to {
            Some(target) => w.add_symlink(name, target, opts).unwrap(),
            None => {
                w.start_file(name, opts).unwrap();
                w.write_all(b"x").unwrap();
            }
        }
        w.finish().unwrap().into_inner()
    }

    /// Unpack `bytes`, saved as `file_name`, into a fresh `out` folder.
    fn unpack(file_name: &str, bytes: &[u8]) -> (tempfile::TempDir, io::Result<()>) {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join(file_name);
        fs::write(&archive, bytes).unwrap();
        let format = Format::from_file_name(file_name).expect("a known extension");
        let result = extract(&archive, &dir.path().join("out"), format);
        (dir, result)
    }

    fn assert_sample(out: &Path) {
        assert_eq!(
            fs::read_to_string(out.join("bin/tool")).unwrap(),
            "#!/bin/sh\n"
        );
        assert_eq!(
            fs::read_to_string(out.join("doc/README")).unwrap(),
            "read me\n"
        );
        #[cfg(unix)]
        {
            let mode = |p: &str| fs::metadata(out.join(p)).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode("bin/tool") & 0o111,
                0o111,
                "bin/tool lost its exec bits"
            );
            assert_eq!(
                mode("doc/README") & 0o111,
                0,
                "doc/README became executable"
            );
            assert_eq!(
                fs::read_link(out.join("bin/alias")).unwrap(),
                Path::new("tool")
            );
        }
    }

    #[test]
    fn each_format_unpacks_with_its_exec_bits_and_links() {
        let tar = sample_tar();
        for (name, bytes) in [
            ("t.tar", tar.clone()),
            ("t.tar.gz", gzip(&tar)),
            ("t.tgz", gzip(&tar)),
            ("t.tar.xz", xz_compress(&tar)),
            ("t.tar.zst", zstd_compress(&tar)),
            ("t.zip", sample_zip()),
        ] {
            let (dir, result) = unpack(name, &bytes);
            result.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_sample(&dir.path().join("out"));
        }
    }

    #[test]
    fn the_format_comes_from_the_name_or_is_named() {
        assert_eq!(
            Format::from_file_name("/x/ruff-x.TAR.GZ"),
            Some(Format::TarGz)
        );
        assert_eq!(
            Format::from_file_name("shellcheck.tar.xz"),
            Some(Format::TarXz)
        );
        assert_eq!(Format::from_file_name("a.tar"), Some(Format::Tar));
        assert_eq!(Format::from_file_name("ruff.zip"), Some(Format::Zip));
        assert_eq!(Format::from_file_name("shfmt_v3_linux_amd64"), None);
        assert_eq!(Format::parse(".tgz"), Some(Format::TarGz));
        assert_eq!(Format::parse("tar.zst"), Some(Format::TarZst));
        assert_eq!(Format::parse("rar"), None);
    }

    #[test]
    fn a_tar_entry_that_escapes_is_refused() {
        for (name, bytes) in [
            ("parent", tar_named("../evil")),
            ("nested parent", tar_named("a/../../evil")),
            ("absolute", tar_named("/tmp/evil")),
            ("absolute symlink", tar_symlink("link", "/etc")),
            ("symlink out", tar_symlink("a/link", "../../evil")),
            (
                "symlink out through a link",
                tar_links(&[("a", "."), ("a/x", "../evil")]),
            ),
        ] {
            let (dir, result) = unpack("t.tar", &bytes);
            let err = result.expect_err(name);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{name}: {err}");
            assert!(err.to_string().contains("refused"), "{name}: {err}");
            assert!(!dir.path().join("evil").exists(), "{name} wrote outside");
        }
    }

    /// A zip of `(name, symlink target or None)`, in order: None makes a
    /// folder of a name ending in `/`, else a file holding "x".
    fn zip_entries(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default();
        for (name, symlink_to) in entries {
            match symlink_to {
                Some(target) => w.add_symlink(*name, *target, opts).unwrap(),
                None if name.ends_with('/') => w.add_directory(*name, opts).unwrap(),
                None => {
                    w.start_file(*name, opts).unwrap();
                    w.write_all(b"x").unwrap();
                }
            }
        }
        w.finish().unwrap().into_inner()
    }

    /// A link whose target climbs back up after going down through another
    /// link (`a -> .`, then `b -> a/..`) resolves above the folder although
    /// its target, read as text, does not; so does one whose climb comes
    /// through a link made after it.
    #[test]
    fn a_link_that_climbs_through_another_link_is_refused() {
        let cases: [(&str, Vec<u8>, &str); 4] = [
            (
                "zip, a folder made through it",
                zip_entries(&[("a", Some(".")), ("c", Some("a/..")), ("c/evil/", None)]),
                "t.zip",
            ),
            (
                "tar, link first",
                tar_links(&[("a", "."), ("b", "a/..")]),
                "t.tar",
            ),
            (
                "tar, nested",
                tar_links(&[("d/a", ".."), ("d/c", "a/..")]),
                "t.tar",
            ),
            (
                "tar, link after",
                tar_links(&[("b", "a/.."), ("a", ".")]),
                "t.tar",
            ),
        ];
        for (label, bytes, file_name) in cases {
            let (dir, result) = unpack(file_name, &bytes);
            let err = result.expect_err(label);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{label}: {err}");
            assert!(!dir.path().join("evil").exists(), "{label} wrote outside");
        }
    }

    /// A hard link to a symbolic link is a second link with the same target
    /// in another folder, where a climbing target (`d/s -> ..`) reaches
    /// further; it is refused.
    #[test]
    fn a_hard_link_to_a_symlink_is_refused() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        tar.append_link(&mut header, "d/s", "..").unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        tar.append_link(&mut header, "t", "d/s").unwrap();
        let (dir, result) = unpack("t.tar", &tar.into_inner().unwrap());
        let err = result.expect_err("a hard link to a symlink");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(fs::symlink_metadata(dir.path().join("out/t")).is_err());
    }

    /// Devices and FIFOs are refused; a backslash or a drive letter in a
    /// name is, on Unix, part of a file name and stays inside.
    #[cfg(unix)]
    #[test]
    fn special_entries_are_refused_and_odd_names_stay_inside() {
        for kind in [
            tar::EntryType::Fifo,
            tar::EntryType::Char,
            tar::EntryType::Block,
        ] {
            let mut tar = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(0);
            tar.append_data(&mut header, "dev", io::empty()).unwrap();
            let (dir, result) = unpack("t.tar", &tar.into_inner().unwrap());
            let err = result.expect_err("a special entry");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{kind:?}: {err}");
            assert!(!dir.path().join("out/dev").exists(), "{kind:?}");
        }
        for (file_name, bytes) in [
            ("t.zip", zip_with("..\\evil", None)),
            ("t.tar", tar_named("C:\\evil")),
        ] {
            let (dir, result) = unpack(file_name, &bytes);
            result.unwrap_or_else(|e| panic!("{file_name}: {e}"));
            let names: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(names.len(), 2, "{file_name}: {names:?}");
            assert_eq!(fs::read_dir(dir.path().join("out")).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_symlink_that_stays_inside_is_kept() {
        let (dir, result) = unpack("t.tar", &tar_symlink("a/b/link", "../c"));
        result.unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(dir.path().join("out/a/b/link")).unwrap(),
            Path::new("../c")
        );
    }

    /// A `./` folder entry names the output folder itself, as a tar's
    /// does, and unpacks.
    #[test]
    fn a_zip_folder_entry_for_the_output_itself_unpacks() {
        let (dir, result) = unpack(
            "t.zip",
            &zip_entries(&[("./", None), ("./bin/", None), ("./bin/tool", None)]),
        );
        result.unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("out/bin/tool")).unwrap(),
            "x"
        );
    }

    #[test]
    fn a_zip_entry_that_escapes_is_refused() {
        for (label, bytes) in [
            ("parent", zip_with("../evil", None)),
            ("absolute", zip_with("/tmp/evil", None)),
            ("absolute symlink", zip_with("link", Some("/etc"))),
            ("symlink out", zip_with("a/link", Some("../../evil"))),
        ] {
            let (dir, result) = unpack("t.zip", &bytes);
            let err = result.expect_err(label);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{label}: {err}");
            assert!(!dir.path().join("evil").exists(), "{label} wrote outside");
        }
    }

    /// A zip holding one symbolic link whose target is deflated (as some
    /// zip tools store it) and whose compressed data starts with a reserved
    /// block type, which the inflater rejects as `invalid_input`.
    fn zip_with_bad_deflated_link() -> Vec<u8> {
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .external_attributes(0o120777 << 16);
        w.start_file("link", opts).unwrap();
        w.write_all(b"tool").unwrap();
        let mut zip = w.finish().unwrap().into_inner();
        let header = zip.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
        let field = |at: usize| u16::from_le_bytes([zip[at], zip[at + 1]]) as usize;
        let data = header + 30 + field(header + 26) + field(header + 28);
        zip[data] = 0xff;
        zip
    }

    /// A bad archive is `invalid_data` in every format, however it is bad,
    /// leaving `invalid_input` to mean a format not known.
    #[test]
    fn corrupt_archives_are_invalid_data() {
        let tar = sample_tar();
        let gz = gzip(&tar);
        let zst = zstd_compress(&tar);
        let zip = sample_zip();
        let mut flipped_zip = zip.clone();
        let body = flipped_zip
            .windows(4)
            .position(|w| w == b"PK\x03\x04")
            .unwrap()
            + 40;
        flipped_zip[body] ^= 0xff;
        for (label, name, bytes) in [
            ("damaged zip link", "t.zip", zip_with_bad_deflated_link()),
            ("not gzip", "t.tar.gz", b"not gzip at all".to_vec()),
            ("truncated gzip", "t.tar.gz", gz[..gz.len() / 2].to_vec()),
            ("not a tar", "t.tar", vec![7u8; 1024]),
            ("truncated tar", "t.tar", tar[..600].to_vec()),
            ("not zstd", "t.tar.zst", b"not zstd at all".to_vec()),
            ("truncated zstd", "t.tar.zst", zst[..zst.len() / 2].to_vec()),
            ("not xz", "t.tar.xz", b"not xz".to_vec()),
            ("not a zip", "t.zip", b"not a zip".to_vec()),
            ("damaged zip data", "t.zip", flipped_zip),
        ] {
            let (_dir, result) = unpack(name, &bytes);
            let err = result.expect_err(label);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{label}: {err}");
        }
    }

    /// Unpacking again over the same folder replaces what is there, in
    /// every format: a read-only file, a link where the archive now has a
    /// file, which is replaced rather than written through, and a file where
    /// a tar has a hard link.
    #[cfg(unix)]
    #[test]
    fn unpacking_again_replaces_read_only_files_and_links() {
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default();
        w.start_file("ro", opts.unix_permissions(0o444)).unwrap();
        w.write_all(b"new").unwrap();
        w.start_file("link", opts).unwrap();
        w.write_all(b"file").unwrap();
        let zip = w.finish().unwrap().into_inner();
        let mut tar = tar::Builder::new(Vec::new());
        for (name, body) in [("ro", &b"new"[..]), ("link", &b"file"[..])] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(body.len() as u64);
            header.set_mode(if name == "ro" { 0o444 } else { 0o644 });
            tar.append_data(&mut header, name, body).unwrap();
        }
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        tar.append_link(&mut header, "hard", "link").unwrap();
        for (file_name, bytes) in [("t.zip", zip), ("t.tar", tar.into_inner().unwrap())] {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("out");
            fs::create_dir(&out).unwrap();
            fs::write(out.join("ro"), "old").unwrap();
            fs::set_permissions(out.join("ro"), fs::Permissions::from_mode(0o444)).unwrap();
            fs::write(out.join("target"), "kept").unwrap();
            std::os::unix::fs::symlink("target", out.join("link")).unwrap();
            fs::write(out.join("hard"), "old").unwrap();
            let archive = dir.path().join(file_name);
            fs::write(&archive, bytes).unwrap();
            let format = Format::from_file_name(file_name).unwrap();
            extract(&archive, &out, format).unwrap_or_else(|e| panic!("{file_name}: {e}"));
            assert_eq!(
                fs::read_to_string(out.join("ro")).unwrap(),
                "new",
                "{file_name}"
            );
            assert!(
                !fs::symlink_metadata(out.join("link")).unwrap().is_symlink(),
                "{file_name}: the link was written through"
            );
            assert_eq!(fs::read_to_string(out.join("link")).unwrap(), "file");
            assert_eq!(fs::read_to_string(out.join("target")).unwrap(), "kept");
            if file_name == "t.tar" {
                assert_eq!(fs::read_to_string(out.join("hard")).unwrap(), "file");
            }
        }
    }

    /// A file packed writable by everyone unpacks writable by its owner
    /// alone, in every format: what is unpacked is run later on trust.
    #[cfg(unix)]
    #[test]
    fn group_and_other_write_bits_are_dropped() {
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        w.start_file("tool", SimpleFileOptions::default().unix_permissions(0o777))
            .unwrap();
        w.write_all(b"x").unwrap();
        let zip = w.finish().unwrap().into_inner();
        let tar = old_tar(&[("tool", 0o777, b"x")]);
        for (file_name, bytes) in [("t.zip", zip), ("t.tar", tar)] {
            let (dir, result) = unpack(file_name, &bytes);
            result.unwrap_or_else(|e| panic!("{file_name}: {e}"));
            let mode = fs::metadata(dir.path().join("out/tool"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755, "{file_name}: {mode:o}");
        }
    }

    /// Under a umask of 0, every folder made, the output's included, and a
    /// zip file entry with no mode unpack writable by their owner alone: a
    /// group or other user who could write a folder could swap the file in
    /// it. The umask is the process's, so the checks run in a copy of this
    /// test binary that runs this test alone.
    #[cfg(unix)]
    #[test]
    fn folders_and_modeless_files_are_not_writable_by_others() {
        const CHILD: &str = "AXL_ARCHIVE_TEST_UMASK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "engine::std::archive::tests::folders_and_modeless_files_are_not_writable_by_others",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{log}");
            assert!(log.contains("1 passed"), "the child ran no test: {log}");
            return;
        }
        nix::sys::stat::umask(nix::sys::stat::Mode::empty());
        use zip::write::SimpleFileOptions;
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        w.start_file(
            "pkg/lib/data",
            SimpleFileOptions::default().external_attributes(0),
        )
        .unwrap();
        w.write_all(b"x").unwrap();
        let zip = w.finish().unwrap().into_inner();
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o777);
        tar.append_data(&mut header, "pkg/", io::empty()).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(1);
        header.set_mode(0o755);
        tar.append_data(&mut header, "pkg/lib/tool", &b"x"[..])
            .unwrap();
        let tar = tar.into_inner().unwrap();
        for (file_name, bytes, file) in [
            ("t.zip", zip, "pkg/lib/data"),
            ("t.tar", tar, "pkg/lib/tool"),
        ] {
            let (dir, result) = unpack(file_name, &bytes);
            result.unwrap_or_else(|e| panic!("{file_name}: {e}"));
            let out = dir.path().join("out");
            for path in [
                &out,
                &out.join("pkg"),
                &out.join("pkg/lib"),
                &out.join(file),
            ] {
                let mode = fs::metadata(path).unwrap().permissions().mode();
                assert_eq!(
                    mode & 0o022,
                    0,
                    "{file_name}: {} is {mode:o}",
                    path.display()
                );
            }
        }
    }

    /// A read-only folder entry ahead of its files (a tree packed from a
    /// read-only checkout) still unpacks, and leaves a folder that can be
    /// removed: a folder entry, or, in a pre-POSIX header, a file entry
    /// whose name ends in `/`, which tar reads as a folder.
    #[cfg(unix)]
    #[test]
    fn a_read_only_folder_entry_still_unpacks() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o555);
        tar.append_data(&mut header, "bin/", io::empty()).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(1);
        header.set_mode(0o755);
        tar.append_data(&mut header, "bin/tool", &b"x"[..]).unwrap();
        let old = old_tar(&[("bin/", 0o555, b""), ("bin/tool", 0o755, b"x")]);
        for (label, bytes) in [("folder entry", tar.into_inner().unwrap()), ("old", old)] {
            let (dir, result) = unpack("t.tar", &bytes);
            let bin = dir.path().join("out/bin");
            let mode = fs::metadata(&bin).unwrap().permissions().mode();
            // Writable again, so the temp folder goes whatever the outcome.
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
            result.unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_ne!(mode & 0o200, 0, "{label}: bin/ was left read-only");
            assert_eq!(
                fs::read_to_string(bin.join("tool")).unwrap(),
                "x",
                "{label}"
            );
        }
    }

    /// A file entry named for the output folder itself, `.` in a pre-POSIX
    /// header or `./` in a ustar one (where a trailing `/` does not make a
    /// folder), is skipped, and the entries after it unpack.
    #[test]
    fn a_file_entry_naming_the_output_itself_is_skipped() {
        let mut ustar = tar::Header::new_ustar();
        ustar.as_ustar_mut().unwrap().name[..2].copy_from_slice(b"./");
        ustar.set_size(0);
        ustar.set_mode(0o644);
        ustar.set_entry_type(tar::EntryType::Regular);
        ustar.set_cksum();
        let mut ustar = ustar.as_bytes().to_vec();
        ustar.extend(old_tar(&[("x", 0o644, b"x")]));
        for (label, bytes) in [
            (
                "pre-POSIX",
                old_tar(&[(".", 0o644, b""), ("x", 0o644, b"x")]),
            ),
            ("ustar", ustar),
        ] {
            let (dir, result) = unpack("t.tar", &bytes);
            result.unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(
                fs::read_to_string(dir.path().join("out/x")).unwrap(),
                "x",
                "{label}"
            );
        }
    }

    /// The AXL surface: `ctx.std.archive.extract` unpacks by name, takes
    /// `format` for a name that does not say, and raises `std.io.Error`.
    #[test]
    fn extract_is_reachable_from_axl() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("t.tgz"), gzip(&sample_tar())).unwrap();
        fs::write(dir.path().join("download"), gzip(&sample_tar())).unwrap();
        let at = |p: &str| serde_json::to_string(dir.path().join(p).to_str().unwrap()).unwrap();
        let exit = crate::test::eval(&format!(
            r##"
def _impl(ctx):
    ctx.std.archive.extract(archive = {tgz}, output = {a})
    if ctx.std.fs.read_to_string({a} + "/bin/tool") != "#!/bin/sh\n":
        fail("by name")
    ctx.std.archive.extract(archive = {download}, output = {b}, format = "tar.gz")
    if not ctx.std.fs.metadata({b} + "/bin/tool").executable:
        fail("by format")
    err, _ = catch(ctx.std.archive.extract, archive = {download}, output = {c}, types = [std.io.Error])
    if err == None or err.kind != "invalid_input":
        fail("no format: got %r" % err)
    return 0

Test = task(implementation = _impl)
"##,
            tgz = at("t.tgz"),
            download = at("download"),
            a = at("a"),
            b = at("b"),
            c = at("c"),
        ))
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }
}
