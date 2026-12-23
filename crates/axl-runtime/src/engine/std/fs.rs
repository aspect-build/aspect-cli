use crate::outln;
use allocative::Allocative;
use derive_more::Display;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::values::ValueOfUnchecked;
use starlark::values::list::UnpackList;
use starlark::values::none::{NoneOr, NoneType};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use crate::engine::error::IoError;

use super::stream;
use super::watch;

use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::StringValue;
use starlark::values::Trace;
use starlark::values::starlark_value;

#[derive(Debug, Clone, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<fs.DirEntry path:{path} is_dir:{is_dir} is_file:{is_file} is_symlink:{is_symlink}>")]
pub struct DirEntry<'v> {
    path: StringValue<'v>,
    is_file: values::Value<'v>,
    is_dir: values::Value<'v>,
    is_symlink: values::Value<'v>,
}

#[starlark_value(type = "fs.DirEntry")]
impl<'v> values::StarlarkValue<'v> for DirEntry<'v> {
    fn get_attr(&self, attr: &str, _: Heap<'v>) -> Option<values::Value<'v>> {
        match attr {
            "path" => Some(self.path.to_value()),
            "is_file" => Some(self.is_file),
            "is_dir" => Some(self.is_dir),
            "is_symlink" => Some(self.is_symlink),
            _ => None,
        }
    }
    fn dir_attr(&self) -> Vec<String> {
        vec![
            "path".into(),
            "is_file".into(),
            "is_dir".into(),
            "is_symlink".into(),
        ]
    }
}

impl<'v> values::AllocValue<'v> for DirEntry<'v> {
    fn alloc_value(self, heap: values::Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex(self)
    }
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<fs.DirEntry>")]
pub struct FrozenDirEntry {
    path: values::FrozenValue,
    is_file: values::FrozenValue,
    is_dir: values::FrozenValue,
    is_symlink: values::FrozenValue,
}

#[starlark_value(type = "fs.DirEntry")]
impl<'v> values::StarlarkValue<'v> for FrozenDirEntry {
    type Canonical = DirEntry<'v>;
}

impl<'v> values::Freeze for DirEntry<'v> {
    type Frozen = FrozenDirEntry;
    fn freeze(self, freezer: &values::Freezer) -> values::FreezeResult<Self::Frozen> {
        Ok(FrozenDirEntry {
            path: freezer.freeze(self.path.to_value())?,
            is_dir: freezer.freeze(self.is_dir)?,
            is_file: freezer.freeze(self.is_file)?,
            is_symlink: freezer.freeze(self.is_symlink)?,
        })
    }
}

starlark_simple_value!(FrozenDirEntry);

#[derive(Debug, Clone, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display(
    "<fs.Metadata is_dir:{is_dir} is_file:{is_file} is_symlink:{is_symlink} executable:{executable} size:{size}>"
)]
/// A file's metadata. `dev` and `ino` (None off Unix) say which file it is:
/// two paths with the same pair are one file, whatever their spelling (case,
/// Unicode normalization, a hard link). `mode` is its permission bits, such
/// as `0o644` (None off Unix), what `set_permissions` takes. `uid` is its
/// owner's user ID (None off Unix), to compare with `std.env.uid()`.
pub struct Metadata<'v> {
    is_dir: values::Value<'v>,
    is_file: values::Value<'v>,
    is_symlink: values::Value<'v>,
    executable: values::Value<'v>,
    size: values::Value<'v>,
    modified: values::Value<'v>,
    accessed: values::Value<'v>,
    created: values::Value<'v>,
    readonly: values::Value<'v>,
    dev: values::Value<'v>,
    ino: values::Value<'v>,
    mode: values::Value<'v>,
    uid: values::Value<'v>,
}

#[starlark_value(type = "fs.Metadata")]
impl<'v> values::StarlarkValue<'v> for Metadata<'v> {
    fn get_attr(&self, attr: &str, _: Heap<'v>) -> Option<values::Value<'v>> {
        match attr {
            "is_dir" => Some(self.is_dir),
            "is_file" => Some(self.is_file),
            "is_symlink" => Some(self.is_symlink),
            "executable" => Some(self.executable),
            "size" => Some(self.size),
            "modified" => Some(self.modified),
            "accessed" => Some(self.accessed),
            "created" => Some(self.created),
            "readonly" => Some(self.readonly),
            "dev" => Some(self.dev),
            "ino" => Some(self.ino),
            "mode" => Some(self.mode),
            "uid" => Some(self.uid),
            _ => None,
        }
    }
    fn dir_attr(&self) -> Vec<String> {
        vec![
            "is_dir".into(),
            "is_file".into(),
            "is_symlink".into(),
            "executable".into(),
            "size".into(),
            "modified".into(),
            "accessed".into(),
            "created".into(),
            "readonly".into(),
            "dev".into(),
            "ino".into(),
            "mode".into(),
            "uid".into(),
        ]
    }
}

impl<'v> values::AllocValue<'v> for Metadata<'v> {
    fn alloc_value(self, heap: values::Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex(self)
    }
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<fs.Metadata>")]
pub struct FrozenMetadata {
    is_dir: values::FrozenValue,
    is_file: values::FrozenValue,
    is_symlink: values::FrozenValue,
    executable: values::FrozenValue,
    size: values::FrozenValue,
    modified: values::FrozenValue,
    accessed: values::FrozenValue,
    created: values::FrozenValue,
    readonly: values::FrozenValue,
    dev: values::FrozenValue,
    ino: values::FrozenValue,
    mode: values::FrozenValue,
    uid: values::FrozenValue,
}

#[starlark_value(type = "fs.Metadata")]
impl<'v> values::StarlarkValue<'v> for FrozenMetadata {
    type Canonical = Metadata<'v>;
}

impl<'v> values::Freeze for Metadata<'v> {
    type Frozen = FrozenMetadata;
    fn freeze(self, freezer: &values::Freezer) -> values::FreezeResult<Self::Frozen> {
        Ok(FrozenMetadata {
            is_dir: freezer.freeze(self.is_dir)?,
            is_file: freezer.freeze(self.is_file)?,
            is_symlink: freezer.freeze(self.is_symlink)?,
            executable: freezer.freeze(self.executable)?,
            size: freezer.freeze(self.size)?,
            modified: freezer.freeze(self.modified)?,
            accessed: freezer.freeze(self.accessed)?,
            created: freezer.freeze(self.created)?,
            readonly: freezer.freeze(self.readonly)?,
            dev: freezer.freeze(self.dev)?,
            ino: freezer.freeze(self.ino)?,
            mode: freezer.freeze(self.mode)?,
            uid: freezer.freeze(self.uid)?,
        })
    }
}

starlark_simple_value!(FrozenMetadata);

/// `std.fs`. A method that fails on the filesystem raises `std.io.Error`, so
/// a task can catch that failure by type and not a bug in its own code.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.Filesystem>")]
pub struct Filesystem {}

impl Filesystem {
    pub fn new() -> Self {
        Self {}
    }
}

#[starlark_value(type = "std.Filesystem")]
impl<'v> values::StarlarkValue<'v> for Filesystem {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("filesystem_methods", filesystem_methods);
        Some(RES.methods())
    }
}

starlark_simple_value!(Filesystem);

/// `result` with its I/O error raised as `std.io.Error`.
fn io<T>(result: std::io::Result<T>) -> anyhow::Result<T> {
    result.map_err(|err| IoError::from(err).into())
}

/// A background read whose completion callers poll for. `state` is `None`
/// while a reader is still working on it; `Some(result)` once it finished
/// (`result` is `None` on any I/O error or short read, `Some(content)` on
/// success, non-UTF-8 bytes replaced).
struct ReadProbe {
    state: Mutex<Option<Option<String>>>,
    done: Condvar,
}

impl ReadProbe {
    fn complete(&self, result: Option<String>) {
        *self.state.lock().unwrap() = Some(result);
        self.done.notify_all();
    }
}

/// In-flight [`ReadProbe`]s keyed by path. Entries are removed when a poll
/// consumes a completed probe; a probe whose read never returns (e.g. a FUSE
/// request the filesystem daemon never answers) leaves its entry — and the
/// reader it pins — in place for the life of the process, which is what
/// bounds the leak to one reader per distinct stuck path.
static READ_PROBES: OnceLock<Mutex<HashMap<String, Arc<ReadProbe>>>> = OnceLock::new();

struct ReadJob {
    path: String,
    expected_len: Option<u64>,
    probe: Arc<ReadProbe>,
}

impl ReadJob {
    fn run(self) {
        let result = read_complete_lossy(&self.path, self.expected_len);
        self.probe.complete(result);
    }
}

#[derive(Default)]
struct PoolState {
    queue: VecDeque<ReadJob>,
    /// Reader threads started so far. They never exit.
    workers: usize,
    /// Readers currently inside a read, possibly one that never returns.
    busy: usize,
}

/// The reader threads behind [`poll_read`]. A reader lives for the rest of the
/// process, and a new one starts only when a job is queued with no reader free
/// to take it, so a lint over hundreds of thousands of outputs runs on a
/// handful of threads rather than creating and exiting one per read. A reader
/// stuck in a read that never returns
/// stays busy, so it never counts as free and later reads get a new reader
/// instead of queueing behind it.
struct ReaderPool {
    state: Mutex<PoolState>,
    work: Condvar,
}

static READER_POOL: OnceLock<Arc<ReaderPool>> = OnceLock::new();

impl ReaderPool {
    fn get() -> Arc<ReaderPool> {
        READER_POOL
            .get_or_init(|| {
                Arc::new(ReaderPool {
                    state: Mutex::new(PoolState::default()),
                    work: Condvar::new(),
                })
            })
            .clone()
    }

    /// Queue `job`, starting a reader when every existing one is busy. Keeping
    /// queued jobs at or below the free readers is what guarantees a queued
    /// job never waits behind a stuck read.
    fn submit(self: &Arc<Self>, job: ReadJob) {
        let mut st = self.state.lock().unwrap();
        st.queue.push_back(job);
        if st.queue.len() > st.workers - st.busy {
            let pool = self.clone();
            let spawned = std::thread::Builder::new()
                .name("fs-read-probe".to_string())
                .spawn(move || pool.serve());
            match spawned {
                Ok(_) => st.workers += 1,
                // No reader could be started. Unless one is free to take the
                // job, fail it rather than leave its poller waiting forever.
                Err(_) if st.workers == st.busy => {
                    if let Some(job) = st.queue.pop_back() {
                        job.probe.complete(None);
                    }
                    return;
                }
                Err(_) => {}
            }
        }
        drop(st);
        self.work.notify_one();
    }

    fn serve(self: Arc<Self>) {
        let mut st = self.state.lock().unwrap();
        loop {
            while st.queue.is_empty() {
                st = self.work.wait(st).unwrap();
            }
            let job = st.queue.pop_front().expect("queue checked non-empty");
            st.busy += 1;
            drop(st);
            job.run();
            st = self.state.lock().unwrap();
            st.busy -= 1;
        }
    }

    #[cfg(test)]
    fn workers(&self) -> usize {
        self.state.lock().unwrap().workers
    }
}

/// The file's contents if it reads as exactly `expected_len` bytes (any length
/// when `None`), non-UTF-8 bytes replaced: the length is what says the file is
/// whole, and a byte that isn't UTF-8 must not make it look unfinished.
fn read_complete_lossy(path: &str, expected_len: Option<u64>) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    if expected_len.is_some_and(|want| bytes.len() as u64 != want) {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Poll a coalesced background read of `path` (see `poll_read_to_string` for
/// the contract). Only the call that queues the read blocks (up to
/// `timeout`); later polls for the same path return its state immediately.
///
/// `expected_len`, when `Some`, is the authoritative byte length the file must
/// have to count as fully materialized. A read returning fewer bytes is a
/// partial read — a network-backed filesystem can expose a blob before it has
/// finished fetching it — and is reported as "not readable yet" so the caller
/// retries rather than consuming a truncated file.
fn poll_read(path: &str, timeout: Duration, expected_len: Option<u64>) -> Option<String> {
    let registry = READ_PROBES.get_or_init(Default::default);
    let (probe, queued_here) = {
        let mut reg = registry.lock().unwrap();
        match reg.get(path) {
            Some(probe) => (probe.clone(), false),
            None => {
                let probe = Arc::new(ReadProbe {
                    state: Mutex::new(None),
                    done: Condvar::new(),
                });
                reg.insert(path.to_string(), probe.clone());
                ReaderPool::get().submit(ReadJob {
                    path: path.to_string(),
                    expected_len,
                    probe: probe.clone(),
                });
                (probe, true)
            }
        }
    };

    let mut state = probe.state.lock().unwrap();
    if queued_here && state.is_none() {
        state = probe
            .done
            .wait_timeout_while(state, timeout, |s| s.is_none())
            .unwrap()
            .0;
    }
    let result = state.clone();
    drop(state);
    match result {
        Some(result) => {
            registry.lock().unwrap().remove(path);
            result
        }
        None => None,
    }
}

/// A new directory under `base`, named `prefix` and a fresh UUID, readable by
/// this user alone.
pub(crate) fn create_temp_dir(
    base: &std::path::Path,
    prefix: &str,
) -> std::io::Result<std::path::PathBuf> {
    fs::create_dir_all(base)?;
    for _ in 0..100 {
        let dir = base.join(format!("{}{}", prefix, uuid::Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique temporary directory",
    ))
}

/// `bytes`, the start of a file, as text: a byte that is not UTF-8 is
/// replaced (`\u{FFFD}`) and the text after it kept, but a multi-byte
/// character the cut split at the end is dropped.
fn lossy_prefix(bytes: &[u8]) -> String {
    let mut end = bytes.len();
    // A lead byte in the last three, with fewer bytes after it than it needs.
    for back in 1..=3.min(bytes.len()) {
        let b = bytes[bytes.len() - back];
        let needs = match b {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            0x80..=0xbf => continue,
            _ => break,
        };
        if back < needs {
            end = bytes.len() - back;
        }
        break;
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[starlark_module]
pub(crate) fn filesystem_methods(registry: &mut MethodsBuilder) {
    /// Copies the contents of one file to another. This function will also copy the permission bits of the original file to the destination file.
    ///
    /// This function will overwrite the contents of to.
    /// Note that if from and to both point to the same file, then the file will likely get truncated by this operation.
    /// On success, the total number of bytes copied is returned and it is equal to the length of the to file as reported by metadata.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - from is neither a regular file nor a symlink to a regular file.
    /// - from does not exist.
    /// - The current process does not have the permission rights to read from or write to.
    /// - The parent directory of to doesn’t exist.
    fn copy<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] from: values::StringValue,
        #[starlark(require = pos)] to: values::StringValue,
    ) -> anyhow::Result<u64> {
        let copied = io(fs::copy(from.as_str(), to.as_str()))?;
        crate::config_json::forget(std::path::Path::new(to.as_str()));
        Ok(copied)
    }

    /// The path to read `from` at, redacted of the run's secrets as the
    /// CLI's own output is: `to`, a copy made redacted, when `from` holds
    /// one of them, else `from` itself. `from` is read to look (not at all
    /// when the run has no secrets), and a second time to copy it only if a
    /// secret is found. With `xml`, for an XML file, a secret is also found
    /// where character references spell it (`&amp;`, `&#39;`, ...), and is
    /// replaced by `(REDACTED)`, well formed where `<REDACTED>` is not. A
    /// byte that is not UTF-8 is kept, unless a secret is found in its line:
    /// there it becomes U+FFFD. Other encodings of a secret (JSON, URL) are
    /// not found. `to` must not exist; its missing parents are made, and the
    /// copy is readable by its owner only.
    fn redacted_path<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] from: values::StringValue<'v>,
        #[starlark(require = pos)] to: values::StringValue<'v>,
        #[starlark(require = named, default = false)] xml: bool,
    ) -> anyhow::Result<values::StringValue<'v>> {
        let copied = io(crate::out::copy_redacted(
            std::path::Path::new(from.as_str()),
            std::path::Path::new(to.as_str()),
            xml,
        ))?;
        Ok(if copied { to } else { from })
    }

    /// Creates a new, empty directory at the provided path.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - User lacks permissions to create directory at path.
    /// - A parent of the given path doesn’t exist. (To create a directory and all its missing parents at the same time, use the create_dir_all function.)
    /// - path already exists.
    ///
    /// NOTE: If a parent of the given path doesn’t exist, this function will return an error. To create a directory and all its missing parents at the same time, use the create_dir_all function.
    fn create_dir<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<NoneType> {
        io(fs::create_dir(path.as_str()))?;
        Ok(NoneType)
    }

    /// Recursively create a directory and all of its parent components if they are missing.
    ///
    /// This function is not atomic. If it returns an error, any parent components it was able to create will remain.
    /// If the empty path is passed to this function, it always succeeds without creating any directories.
    ///
    /// The function will return an error if any directory specified in path does not exist and could not be created. There may be other error conditions; see create_dir for specifics.
    fn create_dir_all<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<NoneType> {
        io(fs::create_dir_all(path.as_str()))?;
        Ok(NoneType)
    }

    /// Creates a new temporary directory with a unique name and returns its path.
    ///
    /// The directory is created inside `parent` (defaults to the system temp dir).
    /// The caller is responsible for removing it when done.
    fn mkdtemp<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = "")] prefix: &str,
        #[starlark(require = named, default = "")] parent: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<values::StringValue<'v>> {
        let base = if parent.is_empty() {
            std::env::temp_dir()
        } else {
            std::path::PathBuf::from(parent)
        };
        let prefix = if prefix.is_empty() { "axl-" } else { prefix };
        let dir = io(create_temp_dir(&base, prefix))?;
        let path = dir
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("temp dir path is non-UTF-8"))?;
        Ok(heap.alloc_str(path))
    }

    /// Creates a new hard link on the filesystem.
    ///
    /// The link path will be a link pointing to the original path. Note that systems often require these two paths to both be located on the same filesystem.
    ///
    /// If original names a symbolic link, it is platform-specific whether the symbolic link is followed. On platforms where it’s possible to not follow it, it is not followed, and the created hard link points to the symbolic link itself.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - The original path is not a file or doesn’t exist.
    /// - The ‘link’ path already exists.
    fn hard_link<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] original: values::StringValue,
        #[starlark(require = pos)] link: values::StringValue,
    ) -> anyhow::Result<NoneType> {
        io(fs::hard_link(original.as_str(), link.as_str()))?;
        crate::config_json::forget(std::path::Path::new(link.as_str()));
        Ok(NoneType)
    }

    /// Returns `true` if the path points at an existing entity.
    ///
    /// This function will traverse symbolic links to query information about the
    /// destination file. In case of broken symbolic links this will return `false`.
    ///
    /// Note that while this avoids some pitfalls of the `exists()` method, it still can not
    /// prevent time-of-check to time-of-use (TOCTOU) bugs. You should only use it in scenarios
    /// where those bugs are not an issue.
    fn exists<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<bool> {
        Ok(io(fs::exists(path.as_str()))?)
    }

    /// Returns true if this path is for a directory.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - The user lacks permissions to perform metadata call on path.
    /// - path does not exist.
    fn is_dir<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<bool> {
        let metadata = io(fs::metadata(path.as_str()))?;
        Ok(metadata.is_dir())
    }

    /// Returns true if this path is for a regular file.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - The user lacks permissions to perform metadata call on path.
    /// - path does not exist.
    fn is_file<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<bool> {
        outln!(
            r#"Deprecated: is_file is deprecated and will be removed in a future version of AXL.
            Use `fs.metadata().is_file` instead."#
        );
        let metadata = io(fs::metadata(path.as_str()))?;
        Ok(metadata.is_file())
    }

    /// Returns the metadata about the given file or directory.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - The user lacks permissions to perform metadata call on path.
    /// - path does not exist.
    ///
    /// The modified, accessed, created fields of the Metadata result might not be available on all platforms, and will
    /// be set to None on platforms where they is not available.
    /// The executable field reflects the Unix execute bit; it is always false on non-Unix platforms.
    fn metadata<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<Metadata<'v>> {
        let m = io(fs::metadata(path.as_str()))?;
        Ok(marshal_metadata(&m, heap))
    }

    /// Returns the entries within a directory.
    ///
    /// An entry that goes away while the directory is read is left out, as
    /// is one whose name is not UTF-8, which no path given back could open.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - The provided path doesn’t exist.
    /// - The process lacks permissions to view the contents.
    /// - The path points at a non-directory file.
    fn read_dir<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<ValueOfUnchecked<'v, UnpackList<DirEntry<'v>>>> {
        let entries = io(fs::read_dir(path.as_str()))?;
        let mut result = Vec::new();
        for (name, file_type) in readable_entries(entries)? {
            result.push(DirEntry {
                path: heap.alloc_str(&name),
                is_dir: heap.alloc(file_type.is_dir()),
                is_file: heap.alloc(file_type.is_file()),
                is_symlink: heap.alloc(file_type.is_symlink()),
            });
        }
        Ok(heap
            .alloc_typed_unchecked(values::list::AllocList(result))
            .cast())
    }

    /// Returns the entries within a directory, or an empty list when the
    /// directory disappears. Other I/O errors are raised as `std.io.Error`.
    fn try_read_dir<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<ValueOfUnchecked<'v, UnpackList<DirEntry<'v>>>> {
        let entries = match fs::read_dir(path.as_str()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(heap
                    .alloc_typed_unchecked(values::list::AllocList(Vec::<DirEntry<'v>>::new()))
                    .cast());
            }
            Err(err) => return Err(IoError::from(err).into()),
        };
        let mut result = Vec::new();
        for (name, file_type) in readable_entries(entries)? {
            result.push(DirEntry {
                path: heap.alloc_str(&name),
                is_dir: heap.alloc(file_type.is_dir()),
                is_file: heap.alloc(file_type.is_file()),
                is_symlink: heap.alloc(file_type.is_symlink()),
            });
        }
        Ok(heap
            .alloc_typed_unchecked(values::list::AllocList(result))
            .cast())
    }

    /// Returns metadata without following symlinks, or None when the path
    /// disappears. Other I/O errors are raised as `std.io.Error`.
    fn try_metadata<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<NoneOr<Metadata<'v>>> {
        Ok(match fs::symlink_metadata(path.as_str()) {
            Ok(metadata) => NoneOr::Other(marshal_metadata(&metadata, heap)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => NoneOr::None,
            Err(err) => return Err(IoError::from(err).into()),
        })
    }

    /// Reads a symbolic link, returning the file that the link points to.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - path is not a symbolic link.
    /// - path does not exist.
    fn read_link<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<values::StringValue<'v>> {
        let r = io(fs::read_link(path.as_str()))
            .map(|f| heap.alloc_str(&f.as_os_str().to_string_lossy().to_string()))?;
        Ok(r)
    }

    /// Returns the canonical, absolute form of `path`, with every symbolic
    /// link followed and `.` and `..` resolved, or None when `path` or a
    /// link along it leads nowhere. Any other failure raises `std.io.Error`:
    /// a link loop, a file used as a directory, a directory that cannot be
    /// searched.
    ///
    /// Two paths name the same file exactly when their canonical forms are
    /// equal, which a string comparison cannot tell where a directory is
    /// reached through a symlink (`/var` is `/private/var` on macOS).
    fn try_canonicalize<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<NoneOr<values::StringValue<'v>>> {
        Ok(match fs::canonicalize(path.as_str()) {
            Ok(p) => NoneOr::Other(heap.alloc_str(&p.to_string_lossy())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => NoneOr::None,
            Err(err) => return Err(IoError::from(err).into()),
        })
    }

    /// Reads the entire contents of a file into a string.
    ///
    /// This function will return an error under a number of different circumstances. Some of these error conditions are:
    /// - The specified file does not exist.
    /// - The user lacks permission to get the specified access rights for the file.
    /// - The user lacks permission to open one of the directory components of the specified path.
    fn read_to_string<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<values::StringValue<'v>> {
        let r = io(fs::read_to_string(path.as_str())).map(|f| heap.alloc_str(f.as_str()))?;
        Ok(r)
    }

    /// Removes an empty directory.
    ///
    /// If you want to remove a directory that is not empty, as well as all
    /// of its contents recursively, consider using remove_dir_all instead.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - path doesn’t exist.
    /// - path isn’t a directory.
    /// - The user lacks permissions to remove the directory at the provided path.
    /// - The directory isn’t empty.
    fn remove_dir<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<NoneType> {
        io(fs::remove_dir(path.as_str()))?;
        Ok(NoneType)
    }

    /// Removes a directory at this path, after removing all its contents. Use carefully!
    ///
    /// This function does not follow symbolic links and it will simply remove the symbolic link itself.
    ///
    /// See remove_file and remove_dir for possible errors.
    fn remove_dir_all<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<NoneType> {
        io(fs::remove_dir_all(path.as_str()))?;
        crate::config_json::forget(std::path::Path::new(path.as_str()));
        Ok(NoneType)
    }

    /// Removes a file from the filesystem.
    ///
    /// Note that there is no guarantee that the file is immediately deleted
    /// (e.g., depending on platform, other open file descriptors may prevent immediate removal).
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - path points to a directory.
    /// - The file doesn’t exist.
    /// - The user lacks permissions to remove the file.
    fn remove_file<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<NoneType> {
        io(fs::remove_file(path.as_str()))?;
        crate::config_json::forget(std::path::Path::new(path.as_str()));
        Ok(NoneType)
    }

    /// Renames a file or directory to a new name, replacing the original file if to already exists.
    ///
    /// This will not work if the new name is on a different mount point.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - from does not exist.
    /// - The user lacks permissions to view contents.
    /// - from and to are on separate filesystems.
    fn rename<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] from: values::StringValue,
        #[starlark(require = pos)] to: values::StringValue,
    ) -> anyhow::Result<NoneType> {
        io(fs::rename(from.as_str(), to.as_str()))?;
        for path in [from.as_str(), to.as_str()] {
            crate::config_json::forget(std::path::Path::new(path));
        }
        Ok(NoneType)
    }

    /// Sets the Unix permission bits of a file to `mode` (e.g. `0o755`).
    ///
    /// On non-Unix platforms this is a no-op. Useful when writing a file with
    /// `fs.write` (which uses the default umask) but the result must be
    /// executable, e.g. a generated shell script or tool wrapper.
    ///
    /// Returns an error if `path` does not exist or the user lacks permission to
    /// change its mode (not an exhaustive list).
    fn set_permissions<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        #[starlark(require = pos)] mode: u32,
    ) -> anyhow::Result<NoneType> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            io(fs::set_permissions(
                path.as_str(),
                fs::Permissions::from_mode(mode),
            ))?;
        }
        #[cfg(not(unix))]
        {
            let _ = (path, mode);
        }
        Ok(NoneType)
    }

    // NB: Don't add deprecated soft_link (https://doc.rust-lang.org/std/fs/fn.soft_link.html);
    // instead add std.os.unix.fs.symlink to follow Rust's convention of not adding
    // os specific function to non-os specific std lib location.

    /// Queries the metadata about a file without following symlinks.
    ///
    /// This function will return an error in the following situations, but is not limited to just these cases:
    /// - The user lacks permissions to perform metadata call on path.
    /// - path does not exist.
    ///
    /// The modified, accessed, created fields of the Metadata result might not be available on all platforms, and will
    /// be set to None on platforms where they is not available.
    /// The executable field reflects the Unix execute bit; it is always false on non-Unix platforms.
    fn symlink_metadata<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<Metadata<'v>> {
        let m = io(fs::symlink_metadata(path.as_str()))?;
        Ok(marshal_metadata(&m, heap))
    }

    /// Writes a string as the entire contents of a file.
    ///
    /// This function will create a file if it does not exist, and will entirely replace its contents if it does.
    /// Depending on the platform, this function may fail if the full directory path does not exist.
    /// This is a convenience function for using fs.create and [write_all] with fewer imports.
    fn write<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        #[starlark(require = pos)] content: values::StringValue,
    ) -> anyhow::Result<NoneType> {
        io(fs::write(path.as_str(), content.as_str()))?;
        // A `config.json` this run has read is read again: the run sees
        // its own writes (`crate::config_json`).
        crate::config_json::forget(std::path::Path::new(path.as_str()));
        Ok(NoneType)
    }

    /// Appends a string to the end of a file, creating it if it does not exist.
    ///
    /// Opens the file with `OpenOptions::append(true)` so concurrent writers
    /// see their bytes interleaved at record boundaries rather than racing.
    /// POSIX `O_APPEND` is atomic for writes ≤ `PIPE_BUF`, which covers the
    /// short single-line records this is designed for (the
    /// `runner_job_history` lines fit comfortably). The parent directory
    /// must exist; this function will not create intermediate directories.
    ///
    /// Returns `True` on success and `False` on any I/O error (parent
    /// directory missing, permissions denied, target is a directory, etc.).
    /// Errors are swallowed because the primary caller is the runner job
    /// history hook, where a write failure must never fail the task.
    fn try_append<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        #[starlark(require = pos)] content: values::StringValue,
    ) -> anyhow::Result<bool> {
        let result = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path.as_str())
            .and_then(|mut f| f.write_all(content.as_str().as_bytes()));
        crate::config_json::forget(std::path::Path::new(path.as_str()));
        Ok(result.is_ok())
    }

    /// Reads the entire contents of a file into a string, or returns `""`
    /// on any I/O error (missing file, permission denied, non-UTF-8 content,
    /// transient read failure). Companion to `try_append`: the silent
    /// fall-through lets callers handle never-fail invariants without
    /// try/except — e.g. the runner job history dedup read, where a
    /// failed read must degrade to "assume empty file" rather than fail
    /// the task.
    fn try_read_to_string<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        heap: Heap<'v>,
    ) -> anyhow::Result<values::StringValue<'v>> {
        let s = fs::read_to_string(path.as_str()).unwrap_or_default();
        Ok(heap.alloc_str(s.as_str()))
    }

    /// Reads a file only if it is exactly `expected_len` bytes, else `None`.
    ///
    /// For local reads of a file that another process may still be writing or
    /// downloading. Comparing the bytes actually read against the
    /// authoritative length is the only reliable completeness test: a `stat`
    /// taken before the read can be stale by the time the read runs, and one
    /// taken after can have caught up with a writer that finished mid-read, so
    /// either would accept a prefix. `None` means "not complete yet": poll
    /// again. A negative `expected_len` disables the check and accepts
    /// whatever the read returns. Non-UTF-8 bytes are replaced, never a reason
    /// for `None`.
    ///
    /// This is the non-blocking counterpart to `poll_read_to_string`, which
    /// applies the same length gate to reads that can block indefinitely.
    fn read_to_string_if_complete<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        #[starlark(require = named, default = -1)] expected_len: i64,
        heap: Heap<'v>,
    ) -> anyhow::Result<NoneOr<values::StringValue<'v>>> {
        let expected_len = (expected_len >= 0).then_some(expected_len as u64);
        Ok(match read_complete_lossy(path.as_str(), expected_len) {
            Some(s) => NoneOr::Other(heap.alloc_str(s.as_str())),
            None => NoneOr::None,
        })
    }

    /// Reads the entire contents of a file into a string without ever
    /// blocking the caller for more than `timeout_ms`, or returns `None`
    /// when the contents aren't available yet.
    ///
    /// Built for polling files on network-backed filesystems (e.g. a
    /// bb_clientd FUSE mount materializing remote-cache blobs), where a read
    /// can block indefinitely, and a plain `read_to_string` would wedge the
    /// task. The read runs on a background thread; the first call for a path
    /// waits up to `timeout_ms` for it, and while that read is still in
    /// flight, subsequent calls for the same path return `None` immediately
    /// rather than starting another read. Whenever the read eventually
    /// completes, the next call returns its result: the file contents
    /// (non-UTF-8 bytes replaced), or `None` on any I/O error (including a
    /// missing file).
    ///
    /// Callers are expected to poll until content or a caller-side deadline:
    /// `None` always means "not readable yet", never "empty file" (an empty
    /// readable file returns `""`).
    ///
    /// Pass `expected_len` (bytes) when the caller knows the file's
    /// authoritative size, e.g. `File.length` from a build event. A read
    /// returning fewer bytes means the blob is still materializing, and is
    /// reported as `None` so the caller retries instead of consuming a
    /// truncated file. Omit it (or pass a negative value) to accept whatever
    /// the read returns.
    fn poll_read_to_string<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        #[starlark(require = pos)] timeout_ms: i32,
        #[starlark(require = named, default = -1)] expected_len: i64,
        heap: Heap<'v>,
    ) -> anyhow::Result<NoneOr<values::StringValue<'v>>> {
        let timeout = Duration::from_millis(timeout_ms.max(0) as u64);
        let expected_len = (expected_len >= 0).then_some(expected_len as u64);
        Ok(match poll_read(path.as_str(), timeout, expected_len) {
            Some(content) => NoneOr::Other(heap.alloc_str(content.as_str())),
            None => NoneOr::None,
        })
    }

    /// Lines `first` (from 1) to `first + count - 1` of a text file, as
    /// `(lines, more)`, `more` whether the file goes on past them, or None on
    /// any I/O error. A window, for a screen showing where a file is
    /// pointed at: only as far as its last line is read, and no further
    /// than `max_bytes` in (a file whose window lies past that gives no
    /// lines); each line is cut at 4096 characters.
    fn try_read_lines<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        #[starlark(require = pos)] first: u32,
        #[starlark(require = pos)] count: u32,
        #[starlark(require = named, default = 16 * 1024 * 1024)] max_bytes: u32,
    ) -> anyhow::Result<NoneOr<(Vec<String>, bool)>> {
        Ok(
            match read_lines(
                std::path::Path::new(path.as_str()),
                first.max(1),
                count,
                max_bytes as u64,
            ) {
                Ok(got) => NoneOr::Other(got),
                Err(_) => NoneOr::None,
            },
        )
    }

    /// The last `max_bytes` bytes of a file as `(text, cut)`, or None on any
    /// I/O error (a missing file among them). `cut` is how many bytes before
    /// `text` were left out, 0 for a whole file; a cut text starts at a line's
    /// start, or, when no whole line fits (one long last line), at a
    /// character's: never mid-character. Only the tail is read, so a
    /// failing test's multi-GB log costs `max_bytes`; the end of a log is
    /// where its failure usually is. Non-UTF-8 bytes are replaced (lossy).
    fn try_read_tail<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        #[starlark(require = pos)] max_bytes: i32,
    ) -> anyhow::Result<NoneOr<(String, i64)>> {
        Ok(
            match read_tail(std::path::Path::new(path.as_str()), max_bytes.max(0) as u64) {
                Ok((text, cut)) => NoneOr::Other((text, cut as i64)),
                Err(_) => NoneOr::None,
            },
        )
    }

    /// Reads at most `max_bytes` bytes from the start of a file into a string,
    /// or returns `""` on any I/O error (missing file, permission denied,
    /// transient failure). Like `try_read_to_string`, the silent fall-through
    /// lets callers degrade rather than fail the task.
    ///
    /// Only the capped prefix is read into memory — never the whole file — so a
    /// multi-MB log can be summarized without spiking the heap. Non-UTF-8 bytes
    /// are replaced (lossy), and the prefix may split a multi-byte sequence at
    /// the cap; that final partial char is dropped rather than emitted as `\u{FFFD}`.
    fn try_read_to_string_capped<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
        #[starlark(require = pos)] max_bytes: i32,
        heap: Heap<'v>,
    ) -> anyhow::Result<values::StringValue<'v>> {
        use std::io::Read;
        if max_bytes <= 0 {
            return Ok(heap.alloc_str(""));
        }
        let cap = max_bytes as u64;
        let s = match fs::File::open(path.as_str()) {
            Ok(f) => {
                let mut buf = Vec::new();
                if f.take(cap).read_to_end(&mut buf).is_ok() {
                    lossy_prefix(&buf)
                } else {
                    String::new()
                }
            }
            Err(_) => String::new(),
        };
        Ok(heap.alloc_str(s.as_str()))
    }

    /// Opens a file for reading and returns it as a readable stream.
    ///
    /// The returned stream can be passed directly as the `data` argument to
    /// `ctx.http().post()` or `ctx.http().put()` for streaming uploads, or
    /// iterated over / read directly.
    fn open<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<stream::Readable> {
        let file = io(fs::File::open(path.as_str()))?;
        Ok(stream::Readable::File(Arc::new(Mutex::new(file))))
    }

    /// Creates (or truncates) a file for writing and returns it as a writable stream.
    ///
    /// Mirrors `std::fs::File::create`: the file is opened write-only and
    /// truncated to zero length, or created if it does not exist.
    fn create<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue,
    ) -> anyhow::Result<stream::Writable> {
        let file = io(fs::File::create(path.as_str()))?;
        crate::config_json::forget(std::path::Path::new(path.as_str()));
        Ok(stream::Writable::from(file))
    }

    /// Starts a recursive file watch over `root` (an absolute path) and
    /// returns a `fs.Watch`.
    ///
    /// Poll it with `try_pop()`, which returns None until pending changes have
    /// settled for `debounce_ms` (capped at `max_delay_ms` under sustained
    /// churn), then a batch with `events` (a list) and `rescan` (True when the
    /// watcher lost track of state and anything may have changed). Each event
    /// is a `fs.watch.CreatedEvent`, `fs.watch.ModifiedEvent`, or
    /// `fs.watch.RemovedEvent`, each carrying `path` relative to `root`.
    /// Discriminate them with `isinstance(event,
    /// std.fs.watch.CreatedEvent)`, etc. Events under any of the `ignore` path
    /// prefixes (absolute) are dropped — pass the bazel convenience-symlink
    /// paths (bazel-bin, bazel-out, …) there. Use `drain()` to discard pending
    /// changes caused by our own writes.
    ///
    /// The backend is chosen automatically: watchman when `root` contains a
    /// `.watchmanconfig` file, otherwise an in-process OS watcher.
    fn watch<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] root: String,
        #[starlark(require = named, default = UnpackList::default())] ignore: UnpackList<String>,
        #[starlark(require = named, default = 100)] debounce_ms: i32,
        #[starlark(require = named, default = 2000)] max_delay_ms: i32,
    ) -> anyhow::Result<watch::Watch> {
        watch::Watch::new(
            root,
            ignore.items,
            watch::duration_ms(debounce_ms, "debounce_ms")?,
            watch::duration_ms(max_delay_ms, "max_delay_ms")?,
        )
    }
}

/// The entries of `entries` with their types, past one that went away while
/// it was read and one whose name is not UTF-8; another error is raised.
fn readable_entries(entries: fs::ReadDir) -> anyhow::Result<Vec<(String, fs::FileType)>> {
    let mut result = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(IoError::from(err).into()),
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(IoError::from(err).into()),
        };
        if let Ok(name) = entry.file_name().into_string() {
            result.push((name, file_type));
        }
    }
    Ok(result)
}

fn marshal_metadata<'v>(m: &fs::Metadata, heap: Heap<'v>) -> Metadata<'v> {
    let file_type = m.file_type();
    let modified = match m.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => heap.alloc(d.as_micros() as u64),
            Err(_) => heap.alloc(NoneType),
        },
        Err(_) => heap.alloc(NoneType),
    };
    let accessed = match m.accessed() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => heap.alloc(d.as_micros() as u64),
            Err(_) => heap.alloc(NoneType),
        },
        Err(_) => heap.alloc(NoneType),
    };
    let created = match m.created() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => heap.alloc(d.as_micros() as u64),
            Err(_) => heap.alloc(NoneType),
        },
        Err(_) => heap.alloc(NoneType),
    };
    let permissions = m.permissions();
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        heap.alloc(permissions.mode() & 0o111 != 0)
    };
    #[cfg(not(unix))]
    let executable = heap.alloc(false);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        heap.alloc(permissions.mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let mode = heap.alloc(NoneType);
    #[cfg(unix)]
    let (dev, ino, uid) = {
        use std::os::unix::fs::MetadataExt;
        (
            heap.alloc(m.dev()),
            heap.alloc(m.ino()),
            heap.alloc(m.uid()),
        )
    };
    #[cfg(not(unix))]
    let (dev, ino, uid) = (
        heap.alloc(NoneType),
        heap.alloc(NoneType),
        heap.alloc(NoneType),
    );
    Metadata {
        is_dir: heap.alloc(file_type.is_dir()),
        is_file: heap.alloc(file_type.is_file()),
        is_symlink: heap.alloc(file_type.is_symlink()),
        executable,
        size: heap.alloc(m.len()),
        modified,
        accessed,
        created,
        readonly: heap.alloc(permissions.readonly()),
        dev,
        ino,
        mode,
        uid,
    }
}

/// [`try_read_lines`](filesystem_methods)'s window of `path`.
fn read_lines(
    path: &std::path::Path,
    first: u32,
    count: u32,
    max_bytes: u64,
) -> std::io::Result<(Vec<String>, bool)> {
    use std::io::{BufRead, Read};
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?.take(max_bytes));
    let mut lines = Vec::new();
    let mut buf = Vec::new();
    let mut n = 0u32;
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            return Ok((lines, false));
        }
        n += 1;
        if n < first {
            continue;
        }
        if n >= first + count {
            return Ok((lines, true));
        }
        let text = String::from_utf8_lossy(&buf);
        let text = text.trim_end_matches(['\n', '\r']);
        lines.push(text.chars().take(4096).collect());
    }
}

#[cfg(test)]
mod tests {

    /// A window of a file's lines, whether it goes on, and nothing past the
    /// bytes it may read.
    #[test]
    fn a_window_of_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(
            &path,
            (1..=10).map(|i| format!("l{i}\n")).collect::<String>(),
        )
        .unwrap();
        assert_eq!(
            super::read_lines(&path, 3, 2, 1 << 20).unwrap(),
            (vec!["l3".into(), "l4".into()], true)
        );
        assert_eq!(
            super::read_lines(&path, 9, 5, 1 << 20).unwrap(),
            (vec!["l9".into(), "l10".into()], false)
        );
        assert_eq!(
            super::read_lines(&path, 9, 5, 8).unwrap().0,
            Vec::<String>::new(),
            "past max_bytes"
        );
        assert!(super::read_lines(&dir.path().join("gone"), 1, 1, 1 << 20).is_err());
    }

    /// `read_dir` lists every entry with a UTF-8 name.
    #[test]
    fn readable_entries_lists_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), "").unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        let mut got: Vec<(String, bool)> =
            super::readable_entries(std::fs::read_dir(dir.path()).unwrap())
                .unwrap()
                .into_iter()
                .map(|(name, t)| (name, t.is_dir()))
                .collect();
        got.sort();
        assert_eq!(got, [("d".to_string(), true), ("f".to_string(), false)]);
    }

    /// A name that is not UTF-8 (which Linux allows and macOS does not) is
    /// left out rather than failing the read.
    #[cfg(target_os = "linux")]
    #[test]
    fn readable_entries_leaves_out_a_name_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok"), "").unwrap();
        std::fs::write(dir.path().join(std::ffi::OsStr::from_bytes(b"bad\xff")), "").unwrap();
        let got: Vec<String> = super::readable_entries(std::fs::read_dir(dir.path()).unwrap())
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(got, ["ok"]);
    }

    #[test]
    fn a_capped_prefix_keeps_the_text_after_a_bad_byte() {
        assert_eq!(
            super::lossy_prefix(b"start\n\xff latin1\nError: real failure\n"),
            "start\n\u{FFFD} latin1\nError: real failure\n"
        );
        assert_eq!(super::lossy_prefix("ab\u{e9}".as_bytes()), "ab\u{e9}");
        assert_eq!(
            super::lossy_prefix(&"ab\u{e9}".as_bytes()[..3]),
            "ab",
            "a split character is dropped"
        );
        assert_eq!(super::lossy_prefix(&"a\u{1F600}".as_bytes()[..4]), "a");
        assert_eq!(
            super::lossy_prefix(b"ab\xff"),
            "ab\u{FFFD}",
            "a bad last byte is not a split one"
        );
        assert_eq!(
            super::lossy_prefix(b"ab\xc0"),
            "ab\u{FFFD}",
            "never a lead byte"
        );
        assert_eq!(super::lossy_prefix(b""), "");
    }

    use super::*;

    #[test]
    fn temporary_directories_are_unique() {
        let parent = tempfile::tempdir().unwrap();
        let first = create_temp_dir(parent.path(), "secure-").unwrap();
        let second = create_temp_dir(parent.path(), "secure-").unwrap();
        assert_ne!(first, second);
        assert!(first.is_dir());
        assert!(second.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn temporary_directories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let parent = tempfile::tempdir().unwrap();
        let path = create_temp_dir(parent.path(), "secure-").unwrap();
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn try_inspection_only_swallows_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "content").unwrap();
        let file = serde_json::to_string(file.to_str().unwrap()).unwrap();
        let missing = serde_json::to_string(dir.path().join("missing").to_str().unwrap()).unwrap();
        let exit = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    err, metadata = catch(ctx.std.fs.try_metadata, {file} + "/child", types = [std.io.Error])
    if err == None or metadata != None:
        fail("metadata I/O error was swallowed")
    err, entries = catch(ctx.std.fs.try_read_dir, {file}, types = [std.io.Error])
    if err == None or entries != None:
        fail("read_dir I/O error was swallowed")
    if ctx.std.fs.try_metadata({missing}) != None:
        fail("missing metadata was not None")
    if ctx.std.fs.try_read_dir({missing}) != []:
        fail("missing directory was not empty")
    return 0

Test = task(implementation = _impl)
"#,
        ))
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// `try_canonicalize` follows a symlink to its target and reads a path
    /// that leads nowhere, a dangling link included, as None.
    #[cfg(unix)]
    #[test]
    fn try_canonicalize_follows_links_and_reads_dangling_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(dir.path()).unwrap().join("real");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("gone"), dir.path().join("dangling")).unwrap();
        let quote = |p: &std::path::Path| serde_json::to_string(p.to_str().unwrap()).unwrap();
        let exit = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    got = ctx.std.fs.try_canonicalize({link})
    if got != {real}:
        fail("link: got %r" % got)
    if ctx.std.fs.try_canonicalize({real} + "/../real") != {real}:
        fail("dot-dot was not resolved")
    if ctx.std.fs.try_canonicalize({dangling}) != None:
        fail("dangling link was not None")
    if ctx.std.fs.try_canonicalize({missing}) != None:
        fail("missing path was not None")
    return 0

Test = task(implementation = _impl)
"#,
            link = quote(&dir.path().join("link")),
            real = quote(&real),
            dangling = quote(&dir.path().join("dangling")),
            missing = quote(&dir.path().join("missing")),
        ))
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// A failed filesystem call raises `std.io.Error`, caught by type with
    /// its `kind`.
    #[test]
    fn a_failed_call_raises_std_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let gone = serde_json::to_string(dir.path().join("gone").to_str().unwrap()).unwrap();
        let exit = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    fs = ctx.std.fs
    for call in (fs.copy, fs.rename):
        err, _ = catch(call, {gone}, {gone} + ".2", types = [std.io.Error])
        if err == None or err.kind != "not_found":
            fail("%r: got %r" % (call, err))
    err, _ = catch(fs.remove_file, {gone}, types = [std.io.Error])
    if err == None or err.kind != "not_found":
        fail("remove_file: got %r" % err)
    return 0

Test = task(implementation = _impl)
"#,
        ))
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// `dev` and `ino` name one file under each of its names (a hard link),
    /// and two files apart.
    #[cfg(unix)]
    #[test]
    fn metadata_names_a_file_by_dev_and_ino() {
        let dir = tempfile::tempdir().unwrap();
        let at =
            |name: &str| serde_json::to_string(dir.path().join(name).to_str().unwrap()).unwrap();
        fs::write(dir.path().join("a"), "x").unwrap();
        fs::write(dir.path().join("b"), "x").unwrap();
        fs::hard_link(dir.path().join("a"), dir.path().join("h")).unwrap();
        let exit = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    fs = ctx.std.fs
    a, b, h = fs.metadata({a}), fs.metadata({b}), fs.metadata({h})
    if (a.dev, a.ino) != (h.dev, h.ino):
        fail("a hard link is another file")
    if (a.dev, a.ino) == (b.dev, b.ino):
        fail("two files are one")
    fs.set_permissions({b}, 0o640)
    if fs.metadata({b}).mode != 0o640:
        fail("mode: got %o" % fs.metadata({b}).mode)
    return 0

Test = task(implementation = _impl)
"#,
            a = at("a"),
            b = at("b"),
            h = at("h"),
        ))
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn poll_read_returns_content_for_readable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ok.txt");
        fs::write(&path, "hello").unwrap();
        let got = poll_read(path.to_str().unwrap(), Duration::from_secs(5), None);
        assert_eq!(got.as_deref(), Some("hello"));
        // Consumed probes are removed so a later poll re-reads fresh content.
        fs::write(&path, "world").unwrap();
        let got = poll_read(path.to_str().unwrap(), Duration::from_secs(5), None);
        assert_eq!(got.as_deref(), Some("world"));
    }

    /// The direct-read gate compares the bytes actually read, so a prefix is
    /// rejected even if the file reaches its full length immediately after.
    #[test]
    fn read_to_string_if_complete_gates_on_bytes_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");

        fn read_if_complete(path: &std::path::Path, expected_len: i64) -> Option<String> {
            read_complete_lossy(
                path.to_str().unwrap(),
                (expected_len >= 0).then_some(expected_len as u64),
            )
        }

        fs::write(&path, "half").unwrap();
        assert_eq!(read_if_complete(&path, 8), None, "prefix is rejected");
        assert_eq!(read_if_complete(&path, 4).as_deref(), Some("half"));
        // Longer than declared is also wrong (stale or overwritten file).
        assert_eq!(read_if_complete(&path, 2), None, "over-long is rejected");
        // A negative length disables the check.
        assert_eq!(read_if_complete(&path, -1).as_deref(), Some("half"));
        // A genuinely empty file is content, not an error.
        let empty = dir.path().join("empty.txt");
        fs::write(&empty, "").unwrap();
        assert_eq!(read_if_complete(&empty, 0).as_deref(), Some(""));
        // A missing file is unreadable regardless of the expected length.
        assert_eq!(read_if_complete(&dir.path().join("nope"), -1), None);
        // Non-UTF-8 is whole at its byte length, replaced rather than refused.
        let latin1 = dir.path().join("latin1.patch");
        fs::write(&latin1, b"caf\xe9\n").unwrap();
        assert_eq!(
            read_if_complete(&latin1, 5).as_deref(),
            Some("caf\u{FFFD}\n")
        );
        assert_eq!(
            read_if_complete(&latin1, 7),
            None,
            "lossy length isn't the gate"
        );
        let got = poll_read(latin1.to_str().unwrap(), Duration::from_secs(5), Some(5));
        assert_eq!(got.as_deref(), Some("caf\u{FFFD}\n"));
    }

    /// A read shorter than the authoritative length is a partially-materialized
    /// blob: report "not readable yet" so the caller retries, and deliver the
    /// content once the file reaches its full size.
    #[test]
    fn poll_read_rejects_reads_shorter_than_expected_len() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.txt");
        fs::write(&path, "half").unwrap();
        let p = path.to_str().unwrap();

        assert_eq!(poll_read(p, Duration::from_secs(5), Some(8)), None);
        // Exact length is accepted.
        assert_eq!(
            poll_read(p, Duration::from_secs(5), Some(4)).as_deref(),
            Some("half")
        );
        // Once the rest lands, the full content is delivered.
        fs::write(&path, "halfhalf").unwrap();
        assert_eq!(
            poll_read(p, Duration::from_secs(5), Some(8)).as_deref(),
            Some("halfhalf")
        );
    }

    /// `expected_len` counts bytes, not characters — a multi-byte UTF-8 file
    /// must not be mistaken for a short read.
    #[test]
    fn poll_read_expected_len_is_bytes_not_chars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utf8.txt");
        let content = "héllo→"; // 6 chars, 9 bytes
        fs::write(&path, content).unwrap();
        let p = path.to_str().unwrap();
        assert_eq!(content.chars().count(), 6);
        assert_eq!(content.len(), 9);
        // The byte length is accepted; the character count would be rejected.
        assert_eq!(
            poll_read(p, Duration::from_secs(5), Some(9)).as_deref(),
            Some(content)
        );
        assert_eq!(poll_read(p, Duration::from_secs(5), Some(6)), None);
    }

    #[test]
    fn poll_read_distinguishes_empty_from_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.txt");
        fs::write(&empty, "").unwrap();
        assert_eq!(
            poll_read(empty.to_str().unwrap(), Duration::from_secs(5), None).as_deref(),
            Some("")
        );
        let missing = dir.path().join("missing.txt");
        assert_eq!(
            poll_read(missing.to_str().unwrap(), Duration::from_secs(5), None),
            None
        );
    }

    /// Readers are reused: sequential reads of many distinct files must not
    /// start a thread per read.
    #[test]
    fn poll_read_reuses_reader_threads() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..500 {
            let path = dir.path().join(format!("f{i}.txt"));
            fs::write(&path, i.to_string()).unwrap();
            let got = poll_read(path.to_str().unwrap(), Duration::from_secs(5), None);
            assert_eq!(got, Some(i.to_string()));
        }
        // Other tests share the pool and may have pinned readers on stuck
        // FIFOs, so bound rather than pin the count.
        let workers = ReaderPool::get().workers();
        assert!(
            workers <= 8,
            "500 sequential reads started {workers} readers"
        );
    }

    /// A read stuck forever pins its reader, but must not hold up reads of
    /// other paths.
    #[cfg(unix)]
    #[test]
    fn poll_read_is_not_blocked_by_another_paths_stuck_read() {
        let dir = tempfile::tempdir().unwrap();
        let stuck = dir.path().join("pinned.fifo");
        nix::unistd::mkfifo(&stuck, nix::sys::stat::Mode::from_bits(0o644).unwrap()).unwrap();
        assert_eq!(
            poll_read(stuck.to_str().unwrap(), Duration::from_millis(100), None),
            None
        );

        for i in 0..20 {
            let path = dir.path().join(format!("ok{i}.txt"));
            fs::write(&path, "ok").unwrap();
            assert_eq!(
                poll_read(path.to_str().unwrap(), Duration::from_secs(5), None).as_deref(),
                Some("ok"),
                "a read queued behind the stuck one",
            );
        }

        // Release the pinned reader so it returns to the pool.
        fs::OpenOptions::new().write(true).open(&stuck).unwrap();
    }

    /// A FIFO with no writer blocks `open()` indefinitely — the same shape as
    /// a FUSE read the daemon never answers. The first poll must give up at
    /// its timeout, later polls must return immediately while the probe is
    /// still stuck, and once the "blob" arrives (a writer opens the FIFO) a
    /// later poll must deliver the content.
    #[cfg(unix)]
    #[test]
    fn poll_read_never_blocks_on_a_stuck_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stuck.fifo");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::from_bits(0o644).unwrap()).unwrap();
        let p = path.to_str().unwrap();

        let started = std::time::Instant::now();
        assert_eq!(poll_read(p, Duration::from_millis(200), None), None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "first poll must return at its timeout"
        );

        // Probe is in flight: this must not block for another timeout.
        let started = std::time::Instant::now();
        assert_eq!(poll_read(p, Duration::from_secs(60), None), None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "in-flight poll must return immediately"
        );

        // The "download" lands: the stuck open() completes, EOF ends the read.
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut f| f.write_all(b"landed"))
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match poll_read(p, Duration::from_millis(100), None) {
                Some(content) => {
                    assert_eq!(content, "landed");
                    break;
                }
                None => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "probe never completed after the FIFO writer arrived"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}

/// The last `max` bytes of the file at `path`, from a line's start, and how
/// many bytes before them were left out: `std.fs.try_read_tail`.
fn read_tail(path: &std::path::Path, max: u64) -> std::io::Result<(String, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max);
    // One byte before the cut too, to see whether it falls at a line's start.
    let from = start.saturating_sub(1);
    file.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::with_capacity((len - from) as usize);
    file.take(len - from).read_to_end(&mut buf)?;
    let skip = if start == 0 || buf.is_empty() {
        // Nothing cut, or the file shrank since its length was read.
        0
    } else if buf[0] == b'\n' {
        // The cut is at a line's start: that line is whole.
        1
    } else {
        // Mid-line: from the next line's start, or with none (one long line),
        // from the next character's.
        match buf.iter().position(|&b| b == b'\n') {
            // A newline ending the tail starts nothing after it: the last
            // line is longer than `max`, shown from a character's start.
            Some(i) if i + 1 < buf.len() => i + 1,
            _ => (1..buf.len())
                .find(|&i| buf[i] & 0xc0 != 0x80)
                .unwrap_or(buf.len()),
        }
    };
    Ok((
        String::from_utf8_lossy(&buf[skip..]).into_owned(),
        from + skip as u64,
    ))
}

#[cfg(test)]
mod read_tail_tests {
    use super::read_tail;

    #[test]
    fn a_tail_starts_at_a_line_and_says_what_it_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.log");
        std::fs::write(&path, "first line\nsecond\nthird\n").unwrap();
        assert_eq!(
            read_tail(&path, 1000).unwrap(),
            ("first line\nsecond\nthird\n".to_string(), 0)
        );
        // 10 bytes from the end lands inside "second": the text starts at
        // "third", the 18 bytes before it left out.
        assert_eq!(read_tail(&path, 10).unwrap(), ("third\n".to_string(), 18));
        assert!(read_tail(&dir.path().join("gone"), 10).is_err());
        // A cut exactly at a line's start keeps that line.
        assert_eq!(read_tail(&path, 6).unwrap(), ("third\n".to_string(), 18));
        assert_eq!(
            read_tail(&path, 13).unwrap(),
            ("second\nthird\n".to_string(), 11)
        );
        // One long line: from a character's start, never empty.
        let long = dir.path().join("one-line.log");
        std::fs::write(&long, "aé bcdef").unwrap();
        assert_eq!(read_tail(&long, 5).unwrap(), ("bcdef".to_string(), 4));
        assert_eq!(
            read_tail(&long, 7).unwrap(),
            (" bcdef".to_string(), 3),
            "mid-character: from the next"
        );
        assert_eq!(read_tail(&long, 8).unwrap(), ("é bcdef".to_string(), 1));
        // A last line longer than the tail, its newline the tail's last byte.
        let ends = dir.path().join("long-last.log");
        std::fs::write(&ends, "start\nabcdefghij\n").unwrap();
        assert_eq!(read_tail(&ends, 5).unwrap(), ("ghij\n".to_string(), 12));
        // Nothing asked for, and an empty file.
        assert_eq!(read_tail(&path, 0).unwrap(), (String::new(), 24));
        let empty = dir.path().join("empty.log");
        std::fs::write(&empty, "").unwrap();
        assert_eq!(read_tail(&empty, 10).unwrap(), (String::new(), 0));
    }
}
