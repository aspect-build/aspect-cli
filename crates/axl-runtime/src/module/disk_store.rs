use crate::errln;
use std::{
    io,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Component, Path, PathBuf},
    str::FromStr,
};

use anyhow::anyhow;
use dirs::cache_dir;
use flate2::read::GzDecoder;
use futures_util::TryStreamExt;
use rand::prelude::*;
use reqwest::{self, Client, Method, Request, Url};
use ssri::{Algorithm, Integrity, IntegrityChecker, IntegrityOpts};
use thiserror::Error;
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;

use super::module::Mod;
use super::{AutoUse, AxlArchiveDep, AxlLocalDep, Dep};

pub struct DiskStore {
    cache_root: PathBuf,
    root_sha: String,
    /// Builds the HTTP client for fetching deps, on the first fetch.
    new_client: fn() -> Client,
}

#[derive(Error, Debug)]
pub enum StoreError {
    #[error(transparent)]
    IoError(#[from] std::io::Error),
    #[error(transparent)]
    FetchError(#[from] reqwest::Error),
    #[error(transparent)]
    ChecksumError(#[from] ssri::Error),
    #[error("failed to unpack: {0}")]
    UnpackError(std::io::Error),
    #[error("failed to link: {0}")]
    LinkError(std::io::Error),
    #[error("missing integrity for module @{0}, set integrity = \"{1}\"")]
    MissingIntegrity(String, Integrity),
}

enum Processor {
    Check(IntegrityChecker),
    Hash(IntegrityOpts),
}

impl Processor {
    fn new_check(integrity: Integrity) -> Self {
        Processor::Check(IntegrityChecker::new(integrity))
    }

    fn new_hash() -> Self {
        Processor::Hash(IntegrityOpts::new().algorithm(Algorithm::Sha512))
    }

    fn update<B: AsRef<[u8]>>(&mut self, data: B) {
        match self {
            Processor::Check(checker) => checker.input(data),
            Processor::Hash(opts) => opts.input(data),
        }
    }

    fn finalize(self) -> Result<Option<Integrity>, ssri::Error> {
        match self {
            Processor::Check(checker) => checker.result().map(|_| None),
            Processor::Hash(opts) => Ok(Some(opts.result())),
        }
    }
}

impl DiskStore {
    /// The store for `repo_root` under the CLI cache:
    /// `${ASPECT_CLI_CACHE}/axl` when that is set and non-empty — CI runners
    /// point it at a mount the warming archive includes, so the deps survive
    /// runner reboots — else `${cache_dir()}/aspect/axl`.
    pub fn new(repo_root: PathBuf) -> Self {
        let cache_root = match std::env::var("ASPECT_CLI_CACHE") {
            Ok(val) if !val.is_empty() => PathBuf::from(val).join("axl"),
            _ => cache_dir()
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join("aspect")
                .join("axl"),
        };
        Self::with_cache_root(repo_root, cache_root)
    }

    /// The store for `repo_root` under `cache_root`.
    pub(crate) fn with_cache_root(repo_root: PathBuf, cache_root: PathBuf) -> Self {
        Self {
            root_sha: sha256::digest(repo_root.as_os_str().as_bytes()),
            cache_root,
            new_client: Client::new,
        }
    }

    fn root(&self) -> PathBuf {
        self.cache_root.clone()
    }

    pub fn deps_path(&self) -> PathBuf {
        self.root().join("deps").join(&self.root_sha)
    }

    fn dep_path(&self, dep: &str) -> PathBuf {
        self.deps_path().join(dep)
    }

    fn dep_marker_path(&self, dep: &Dep) -> PathBuf {
        self.deps_path().join(format!("{}@marker", dep.name()))
    }

    fn cas_path_for_integrity(&self, integrity: &Integrity) -> PathBuf {
        let hex = integrity.to_hex();
        self.root().join("cas").join(hex.0.to_string()).join(hex.1)
    }

    /// A path beside `path` that no other process will pick, for staging a
    /// file, symlink or directory that is then renamed onto `path`.
    fn staging_path(path: &PathBuf) -> PathBuf {
        #[allow(deprecated)]
        let mut rng = rand::thread_rng();
        let suffix: u64 = rng.r#gen();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        path.with_file_name(format!(".{name}.{suffix:016x}.tmp"))
    }

    fn download_tmp_file(&self) -> PathBuf {
        #[allow(deprecated)]
        let mut rng = rand::thread_rng();
        let mut bytes = [0u8; 32];
        rng.fill_bytes(&mut bytes);
        let hex_string: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
        self.root()
            .join("dl")
            .join(hex_string)
            .with_extension("tmp")
    }

    async fn fetch_dep(
        &self,
        client: &Client,
        dep: &AxlArchiveDep,
        url: &String,
    ) -> Result<Option<Integrity>, StoreError> {
        let compute_integrity = dep.integrity.is_none();

        let tmp_file = self.download_tmp_file();
        let mut tmp = File::create(&tmp_file).await?;

        let req = Request::new(
            Method::GET,
            Url::from_str(url.as_str()).expect("url should have been validated in axl_archive_dep"),
        );

        let mut byte_stream = client
            .execute(req)
            .await?
            .error_for_status()?
            .bytes_stream();

        let mut processor = if compute_integrity {
            Processor::new_hash()
        } else {
            Processor::new_check(dep.integrity.clone().unwrap())
        };

        while let Some(item) = byte_stream.try_next().await? {
            processor.update(&item);
            tmp.write_all(&item).await?;
        }

        let result = match processor.finalize() {
            Ok(res) => res,
            Err(err) => {
                let _ = fs::remove_file(&tmp_file).await;
                return Err(StoreError::ChecksumError(err));
            }
        };

        if compute_integrity {
            let _ = fs::remove_file(&tmp_file).await;
            Ok(result)
        } else {
            let integrity = dep.integrity.as_ref().unwrap();
            let cas_path = self.cas_path_for_integrity(integrity);
            tokio::fs::rename(&tmp_file, &cas_path).await?;
            Ok(None)
        }
    }

    /// Unpack the archive of `dep` from the CAS into `dep_path`, a new,
    /// empty directory, as [`unpack`] does.
    async fn expand_dep(&self, dep: &AxlArchiveDep, dep_path: &PathBuf) -> Result<(), io::Error> {
        let integrity = dep.integrity.as_ref().expect("integrity must be set");
        let raw = File::open(self.cas_path_for_integrity(integrity)).await?;
        unpack(raw.into_std().await, &dep.strip_prefix, &dep.name, dep_path)
    }

    /// Point the dep's symlink at `dep.path`. The link is made under a staging
    /// name and renamed over the old one, which replaces it atomically, so a
    /// concurrent process loading from it never finds the path missing.
    async fn link_dep(&self, dep: &AxlLocalDep) -> Result<(), io::Error> {
        let dep_path = self.dep_path(&dep.name);
        let staged = Self::staging_path(&dep_path);
        fs::symlink(&dep.path, &staged).await?;
        if let Err(err) = fs::rename(&staged, &dep_path).await {
            let _ = fs::remove_file(&staged).await;
            return Err(err);
        }
        Ok(())
    }

    /// Write `contents` to `path` by renaming a staged copy over it, so a
    /// reader sees the old contents or the new, never a truncated file.
    async fn write_atomic(path: &PathBuf, contents: &str) -> Result<(), io::Error> {
        let staged = Self::staging_path(path);
        fs::write(&staged, contents).await?;
        if let Err(err) = fs::rename(&staged, path).await {
            let _ = fs::remove_file(&staged).await;
            return Err(err);
        }
        Ok(())
    }

    pub fn builtins_path(&self) -> PathBuf {
        self.root().join("builtins")
    }

    /// Bring every dep under `deps/` up to date with `store` and `builtins`,
    /// and return each one's name, path under `deps/` and [`AutoUse`]: the
    /// builtins first, in the order given, then every declared dependency
    /// in declaration order. A builtin takes everything its `MODULE.aspect`
    /// declares. `aspect-cli` evaluates the modules in this order (see
    /// `MultiPhaseEval::eval`), so a dependency's tasks and features always
    /// follow the builtins', whatever it is called.
    ///
    /// Runs at every CLI start, so concurrent invocations run it side by side
    /// against the same directory. Each dep's state therefore only ever moves
    /// by atomic renames (its marker, its symlink, its unpacked tree) and is
    /// left alone when it is already current, so one process never removes a
    /// dep that another is loading from.
    pub async fn expand_store(
        &self,
        store: &Mod,
        builtins: Vec<(String, PathBuf)>,
    ) -> Result<Vec<(String, PathBuf, AutoUse)>, StoreError> {
        let root = self.root();
        fs::create_dir_all(&root).await?;
        fs::create_dir_all(self.deps_path()).await?;
        fs::create_dir_all(&root.join("cas")).await?;
        fs::create_dir_all(&root.join("dl")).await?;

        // Built on first fetch: it loads the platform's root certificates,
        // which costs more than the rest of this function when every dep is
        // already current.
        let mut client: Option<Client> = None;

        let builtin_deps: Vec<Dep> = builtins
            .into_iter()
            .map(|(name, path)| {
                Dep::Local(AxlLocalDep {
                    name,
                    path,
                    auto_use: AutoUse::ALL,
                })
            })
            .collect();

        let mut module_roots = vec![];

        for dep in builtin_deps.iter().chain(store.deps.iter()) {
            let dep_marker_path = self.dep_marker_path(&dep);
            let dep_path = self.dep_path(dep.name());

            module_roots.push((dep.name().clone(), dep_path.clone(), dep.auto_use()));

            let current_hash = match dep {
                Dep::Local(dep) => sha256::digest(dep.path.to_str().unwrap()),
                Dep::Remote(dep) => {
                    if let Some(integrity) = &dep.integrity {
                        sha256::digest(format!("{}{}", integrity, dep.strip_prefix))
                    } else {
                        "".to_string()
                    }
                }
            };

            // A missing marker, or one recording another source, means the dep
            // path cannot be trusted. A local dep's symlink is simply replaced;
            // anything else there is removed and expanded again.
            let prev_hash = fs::read_to_string(&dep_marker_path).await.ok();
            let current =
                prev_hash.as_deref() == Some(current_hash.as_str()) && !current_hash.is_empty();
            let metadata = fs::symlink_metadata(&dep_path).await.ok();
            let linked_here = match (dep, &metadata) {
                (Dep::Local(local), Some(meta)) if meta.is_symlink() => {
                    fs::read_link(&dep_path).await.ok().as_ref() == Some(&local.path)
                }
                _ => false,
            };
            if !current && !linked_here {
                if let Some(meta) = &metadata {
                    if meta.is_dir() {
                        fs::remove_dir_all(&dep_path).await?;
                    } else if !matches!(dep, Dep::Local(_)) {
                        fs::remove_file(&dep_path).await?;
                    }
                }
            }

            let needs_link = matches!(dep, Dep::Local(_)) && !linked_here;
            if needs_link || fs::symlink_metadata(&dep_path).await.is_err() {
                match dep {
                    Dep::Local(local) => {
                        self.link_dep(local)
                            .await
                            .map_err(|err| StoreError::LinkError(err))?;
                    }
                    Dep::Remote(dep) => {
                        let cas_path = dep
                            .integrity
                            .as_ref()
                            .map(|integrity| self.cas_path_for_integrity(integrity));

                        let need_fetch = match &cas_path {
                            Some(cas_path) => !tokio::fs::try_exists(cas_path).await?,
                            None => true,
                        };

                        if need_fetch {
                            if let Some(parent) = cas_path.as_ref().and_then(|p| p.parent()) {
                                fs::create_dir_all(parent).await?;
                            }

                            let mut last_err: Option<StoreError> = None;
                            let mut fetched = false;

                            for (i, url) in dep.urls.iter().enumerate() {
                                match self
                                    .fetch_dep(client.get_or_insert_with(self.new_client), dep, url)
                                    .await
                                {
                                    Ok(Some(computed)) => {
                                        return Err(StoreError::MissingIntegrity(
                                            dep.name.clone(),
                                            computed,
                                        ));
                                    }
                                    Ok(None) => {
                                        fetched = true;
                                        break;
                                    }
                                    Err(err) => {
                                        if dep.urls.len() > 1 && i != dep.urls.len() - 1 {
                                            errln!("failed to fetch `{url}`: {err}");
                                        }
                                        last_err = Some(err);
                                        if i == dep.urls.len() - 1 {
                                            return Err(last_err.unwrap());
                                        }
                                    }
                                }
                            }

                            if !fetched {
                                return Err(last_err.unwrap());
                            }
                        }

                        // Unpacked beside the dep and renamed into place, so the
                        // dep path holds a whole tree or none. A process that
                        // loses the race to rename keeps the winner's tree.
                        let staged = Self::staging_path(&dep_path);
                        fs::create_dir_all(&staged).await?;
                        if let Err(err) = self.expand_dep(dep, &staged).await {
                            let _ = fs::remove_dir_all(&staged).await;
                            return Err(StoreError::UnpackError(err));
                        }
                        if fs::rename(&staged, &dep_path).await.is_err() {
                            let _ = fs::remove_dir_all(&staged).await;
                            if fs::symlink_metadata(&dep_path).await.is_err() {
                                return Err(StoreError::UnpackError(io::Error::new(
                                    io::ErrorKind::Other,
                                    format!("could not move {} into place", dep_path.display()),
                                )));
                            }
                        }
                    }
                }
            }

            // Written once the dep is in place, and only when it changed: every
            // CLI start passes through here, and rewriting an unchanged marker
            // is what let a concurrent reader catch it empty.
            if !current_hash.is_empty() && prev_hash.as_deref() != Some(current_hash.as_str()) {
                Self::write_atomic(&dep_marker_path, &current_hash).await?;
            }
        }

        Ok(module_roots)
    }
}

/// Unpack `archive`, the gzipped tarball of the dependency `name`, into
/// `dest`, a new, empty directory, dropping the leading `strip_prefix` from
/// each entry and skipping the entries outside it. `strip_prefix` is matched
/// by whole path components, so it may name a folder nested in the archive,
/// such as `<top>/a/b`, and never matches `<top>/a/bc`. Symlinks and hard
/// links are skipped, so every directory under `dest` is a real one. An
/// entry whose path, once stripped, has a `..`, root or prefix component
/// would land outside `dest` and fails the unpack: an integrity pins the
/// archive's bytes, not where they go. Each directory keeps its mode plus
/// `u+rwx`, so later entries can go in it and the tree can be removed,
/// after a failed unpack or when the dep changes. Fails too when
/// `strip_prefix` is set and matches no entry.
pub(crate) fn unpack(
    archive: impl io::Read,
    strip_prefix: &str,
    name: &str,
    dest: &Path,
) -> Result<(), io::Error> {
    let mut archive = tar::Archive::new(GzDecoder::new(archive));
    let mut found_matching_entries = false;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            continue;
        }
        let path = entry.path()?.into_owned();

        if !strip_prefix.is_empty() && !path.starts_with(strip_prefix) {
            continue;
        }
        found_matching_entries = true;

        let stripped = path
            .strip_prefix(strip_prefix)
            .expect("entry must have had strip_prefix. please file a bug");
        let Some(relative) = confined_entry_path(stripped) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "archive entry `{}` of @{name} would unpack outside the dependency's directory",
                    path.display(),
                ),
            ));
        };
        if relative.as_os_str().is_empty() {
            continue;
        }

        let dst = dest.join(relative);
        if !matches!(entry.unpack(&dst)?, tar::Unpacked::File(_)) && dst.is_dir() {
            let mode = std::fs::metadata(&dst)?.permissions().mode();
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(mode | 0o700))?;
        }
    }

    if !strip_prefix.is_empty() && !found_matching_entries {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            anyhow!("strip_prefix {strip_prefix} was provided but it does not match any entries."),
        ));
    }

    Ok(())
}

/// `path`, an archive entry's path relative to the dep directory, with its
/// `.` components dropped: empty for the directory itself, and `None` when a
/// `..`, root or prefix component would take it outside the directory.
fn confined_entry_path(path: &Path) -> Option<PathBuf> {
    let mut confined = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => confined.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(confined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    /// A store under `dir` whose client ignores the developer's proxy
    /// settings, so fetches reach the local test server.
    fn store(dir: &tempfile::TempDir) -> DiskStore {
        DiskStore {
            new_client: || Client::builder().no_proxy().build().unwrap(),
            ..DiskStore::with_cache_root(dir.path().join("repo"), dir.path().join("cache"))
        }
    }

    fn root_mod(dir: &tempfile::TempDir) -> Mod {
        let root = dir.path().join("repo");
        Mod::new(root.clone(), "_root".to_string(), root)
    }

    /// `store` for a later start, which must not build a client: every dep
    /// is current, so nothing is fetched.
    fn offline(store: DiskStore) -> DiskStore {
        DiskStore {
            new_client: || panic!("a start with every dep current built an HTTP client"),
            ..store
        }
    }

    /// A gzipped tarball holding `files` under `prefix/`.
    fn tarball(prefix: &str, files: &[(&str, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (name, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("{prefix}/{name}"), body.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// A gzipped tarball holding one regular file per `(path, body)`.
    fn raw_tarball(files: &[(&str, &str)]) -> Vec<u8> {
        let entries: Vec<_> = files
            .iter()
            .map(|&(path, body)| (path, tar::EntryType::Regular, body))
            .collect();
        raw_tarball_of(&entries)
    }

    /// A gzipped tarball holding one entry per `(path, kind, data)`, where
    /// `data` is the body of a regular file or a pax global header, or a
    /// link's target. Each path and target is written into the header as
    /// is, since `tar::Builder` refuses a `..` or absolute path, which is
    /// what a hostile archive holds. One longer than the header's field
    /// goes in a GNU long-name or long-link entry before it. A directory is
    /// read-only (0o555), any other entry 0o644.
    fn raw_tarball_of(entries: &[(&str, tar::EntryType, &str)]) -> Vec<u8> {
        type Gz = flate2::write::GzEncoder<Vec<u8>>;
        fn set(
            builder: &mut tar::Builder<Gz>,
            field: &mut [u8],
            value: &str,
            kind: tar::EntryType,
        ) {
            if value.len() > field.len() {
                let mut long = tar::Header::new_gnu();
                long.as_gnu_mut().unwrap().name[..13].copy_from_slice(b"././@LongLink");
                long.set_entry_type(kind);
                long.set_size(value.len() as u64 + 1);
                long.set_cksum();
                builder
                    .append(&long, format!("{value}\0").as_bytes())
                    .unwrap();
            }
            let short = &value.as_bytes()[..value.len().min(field.len())];
            field[..short.len()].copy_from_slice(short);
        }
        let mut builder = tar::Builder::new(Gz::new(Vec::new(), flate2::Compression::fast()));
        for &(path, kind, data) in entries {
            let mut header = tar::Header::new_gnu();
            let gnu = header.as_gnu_mut().unwrap();
            set(
                &mut builder,
                &mut gnu.name,
                path,
                tar::EntryType::GNULongName,
            );
            let body = if matches!(
                kind,
                tar::EntryType::Regular | tar::EntryType::XGlobalHeader
            ) {
                data.as_bytes()
            } else {
                set(
                    &mut builder,
                    &mut gnu.linkname,
                    data,
                    tar::EntryType::GNULongLink,
                );
                b""
            };
            header.set_entry_type(kind);
            header.set_mode(if kind == tar::EntryType::Directory {
                0o555
            } else {
                0o644
            });
            header.set_size(body.len() as u64);
            header.set_cksum();
            builder.append(&header, body).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// Expand a store under `dir` whose one dep, `@dep`, is `archive` with
    /// `strip_prefix`, served from a local port, and return the store and
    /// the result.
    async fn expand_archive(
        dir: &tempfile::TempDir,
        archive: Vec<u8>,
        strip_prefix: &str,
    ) -> (
        DiskStore,
        Result<Vec<(String, PathBuf, AutoUse)>, StoreError>,
    ) {
        let integrity = IntegrityOpts::new()
            .algorithm(Algorithm::Sha256)
            .chain(&archive)
            .result();
        let url = serve(archive, 1).await;
        let mut root = root_mod(dir);
        root.add_dep(Dep::Remote(AxlArchiveDep {
            urls: vec![url],
            integrity: Some(integrity),
            dev: true,
            name: "dep".to_string(),
            strip_prefix: strip_prefix.to_string(),
            auto_use: AutoUse::ALL,
        }));
        let store = store(dir);
        let result = store.expand_store(&root, vec![]).await;
        (store, result)
    }

    /// The names under the store's `deps/` directory.
    fn deps_entries(store: &DiskStore) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(store.deps_path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect()
    }

    /// Serve `body` to `requests` HTTP requests on a local port and return
    /// the URL.
    async fn serve(body: Vec<u8>, requests: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..requests {
                let (mut socket, _) = listener.accept().await.unwrap();
                // Read the whole request: closing with unread input resets
                // the connection, which can lose the response.
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let mut response = Vec::new();
                write!(
                    response,
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                response.extend_from_slice(&body);
                socket.write_all(&response).await.unwrap();
            }
        });
        format!("http://{addr}/dep.tar.gz")
    }

    /// A builtin is linked, not copied, and a second start finds it current
    /// without building a client.
    #[tokio::test]
    async fn links_a_local_dep_and_keeps_it_on_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("builtin");
        std::fs::create_dir_all(&source).unwrap();
        let builtins = || vec![("aspect".to_string(), source.clone())];

        for store in [store(&dir), offline(store(&dir))] {
            let roots = store
                .expand_store(&root_mod(&dir), builtins())
                .await
                .unwrap();
            assert_eq!(
                roots,
                vec![("aspect".to_string(), store.dep_path("aspect"), AutoUse::ALL)]
            );
            assert_eq!(
                std::fs::read_link(store.dep_path("aspect")).unwrap(),
                source
            );
        }
    }

    /// The builtins come first, in the order given, and the dependencies
    /// after them in declaration order, even one whose name sorts before a
    /// builtin's.
    #[tokio::test]
    async fn returns_the_builtins_before_the_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let mut root = root_mod(&dir);
        for name in ["zed", "abc", "lib", "acme"] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            root.add_dep(Dep::Local(AxlLocalDep {
                name: name.to_string(),
                path,
                auto_use: AutoUse::ALL,
            }));
        }
        let builtins: Vec<(String, PathBuf)> = ["zz", "aspect"]
            .iter()
            .map(|name| {
                let path = dir.path().join(format!("builtin-{name}"));
                std::fs::create_dir_all(&path).unwrap();
                (name.to_string(), path)
            })
            .collect();
        let store = store(&dir);
        let roots = store.expand_store(&root, builtins).await.unwrap();
        let names: Vec<&str> = roots.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(names, ["zz", "aspect", "zed", "abc", "lib", "acme"]);
    }

    /// Every dep comes back, in declaration order, with what its declaration
    /// auto-uses, including one that auto-uses nothing: it is still a module
    /// to load from.
    #[tokio::test]
    async fn returns_every_dep_with_what_it_auto_uses() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            ("both", AutoUse::ALL),
            (
                "features",
                AutoUse {
                    features: true,
                    ..AutoUse::default()
                },
            ),
            (
                "languages",
                AutoUse {
                    generate_languages: true,
                    ..AutoUse::default()
                },
            ),
            ("none", AutoUse::default()),
            (
                "tasks",
                AutoUse {
                    tasks: true,
                    ..AutoUse::default()
                },
            ),
        ];
        let mut root = root_mod(&dir);
        for (name, auto_use) in cases {
            let path = dir.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            root.add_dep(Dep::Local(AxlLocalDep {
                name: name.to_string(),
                path,
                auto_use,
            }));
        }
        let store = store(&dir);
        let roots = store.expand_store(&root, vec![]).await.unwrap();
        let want: Vec<_> = cases
            .iter()
            .map(|(name, auto_use)| (name.to_string(), store.dep_path(name), *auto_use))
            .collect();
        assert_eq!(roots, want);
    }

    /// A remote dep is downloaded, checked and unpacked once; the next start
    /// uses it without building a client or making a request (the server
    /// answers only one).
    #[tokio::test]
    async fn fetches_a_remote_dep_once() {
        let dir = tempfile::tempdir().unwrap();
        let archive = tarball(
            "dep-1.0",
            &[("MODULE.aspect", ""), ("tasks.axl", "x = 1\n")],
        );
        let integrity = IntegrityOpts::new()
            .algorithm(Algorithm::Sha256)
            .chain(&archive)
            .result();
        let url = serve(archive, 1).await;

        let mut root = root_mod(&dir);
        root.add_dep(Dep::Remote(AxlArchiveDep {
            urls: vec![url],
            integrity: Some(integrity),
            dev: false,
            name: "dep".to_string(),
            strip_prefix: "dep-1.0".to_string(),
            auto_use: AutoUse::ALL,
        }));
        for store in [store(&dir), offline(store(&dir))] {
            let roots = store.expand_store(&root, vec![]).await.unwrap();
            assert_eq!(
                roots,
                vec![("dep".to_string(), store.dep_path("dep"), AutoUse::ALL)]
            );
            let tasks = store.dep_path("dep").join("tasks.axl");
            assert_eq!(std::fs::read_to_string(tasks).unwrap(), "x = 1\n");
        }
    }

    /// A dep without `integrity` fails with the integrity to pin.
    #[tokio::test]
    async fn reports_the_integrity_of_an_unpinned_dep() {
        let dir = tempfile::tempdir().unwrap();
        let archive = tarball("dep", &[("a.axl", "")]);
        let expected = IntegrityOpts::new()
            .algorithm(Algorithm::Sha512)
            .chain(&archive)
            .result();
        let url = serve(archive, 1).await;

        let mut root = root_mod(&dir);
        root.add_dep(Dep::Remote(AxlArchiveDep {
            urls: vec![url],
            integrity: None,
            dev: false,
            name: "dep".to_string(),
            strip_prefix: String::new(),
            auto_use: AutoUse::default(),
        }));
        match store(&dir).expand_store(&root, vec![]).await {
            Err(StoreError::MissingIntegrity(name, integrity)) => {
                assert_eq!(name, "dep");
                assert_eq!(integrity, expected);
            }
            other => panic!("expected MissingIntegrity, got {other:?}"),
        }
    }

    /// An archive entry that would land outside the dep's directory, by a
    /// `..` after the `strip_prefix` or without one, by an absolute path, or
    /// by a `..` in a GNU long name, fails the unpack with an error naming
    /// it, and nothing is written outside the dep or left behind. Unchecked,
    /// the first case would land in `cache/deps/<sha>/` and the others at
    /// `outside.axl` beside `cache`.
    #[tokio::test]
    async fn refuses_an_archive_entry_outside_the_dep() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.axl");
        let absolute = outside.to_str().unwrap().to_string();
        let long = format!("{}../../../../outside.axl", "./".repeat(60));
        for (strip_prefix, entry) in [
            ("dep", "dep/../escape.axl"),
            ("dep", "dep/../../../../outside.axl"),
            ("", "../../../../outside.axl"),
            ("", absolute.as_str()),
            ("", long.as_str()),
        ] {
            let module = Path::new(strip_prefix).join("MODULE.aspect");
            let archive = raw_tarball(&[(module.to_str().unwrap(), ""), (entry, "x = 1\n")]);
            let (store, result) = expand_archive(&dir, archive, strip_prefix).await;
            let err = result.expect_err(&format!("{entry} is refused"));
            assert!(
                err.to_string().contains(&format!(
                    "archive entry `{entry}` of @dep would unpack outside the dependency's directory"
                )),
                "{entry}: {err}"
            );
            let deps = deps_entries(&store);
            assert!(deps.is_empty(), "{entry}: left {deps:?}");
            assert!(!outside.exists(), "{entry}: wrote {}", outside.display());
        }
    }

    /// A `strip_prefix` naming a folder nested in the archive, as a GitHub
    /// source archive's `<top>/orion/extensions/<lang>`, unpacks that folder
    /// alone: not a sibling whose name it starts with, nor the archive's
    /// `pax_global_header`. A `..` under it is refused as at the top.
    #[tokio::test]
    async fn unpacks_a_folder_nested_in_the_archive() {
        use tar::EntryType::{Directory, Regular, XGlobalHeader};
        let dir = tempfile::tempdir().unwrap();
        let prefix = "aspect-cli-1.2.3/orion/extensions/go";
        let entries = [
            ("pax_global_header", XGlobalHeader, "52 comment=0123\n"),
            ("aspect-cli-1.2.3/", Directory, ""),
            ("aspect-cli-1.2.3/MODULE.aspect", Regular, "top\n"),
            ("aspect-cli-1.2.3/orion/extensions/go/", Directory, ""),
            (
                "aspect-cli-1.2.3/orion/extensions/go/MODULE.aspect",
                Regular,
                "go\n",
            ),
            ("aspect-cli-1.2.3/orion/extensions/go/sub/", Directory, ""),
            (
                "aspect-cli-1.2.3/orion/extensions/go/sub/x.axl",
                Regular,
                "x\n",
            ),
            (
                "aspect-cli-1.2.3/orion/extensions/golang/MODULE.aspect",
                Regular,
                "golang\n",
            ),
            (
                "aspect-cli-1.2.3/orion/extensions/proto/MODULE.aspect",
                Regular,
                "proto\n",
            ),
        ];
        let (store, result) = expand_archive(&dir, raw_tarball_of(&entries), prefix).await;
        result.unwrap();
        let dep = store.dep_path("dep");
        let mut unpacked: Vec<_> = std::fs::read_dir(&dep)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        unpacked.sort();
        assert_eq!(unpacked, vec!["MODULE.aspect", "sub"]);
        assert_eq!(
            std::fs::read_to_string(dep.join("MODULE.aspect")).unwrap(),
            "go\n"
        );
        assert_eq!(
            std::fs::read_to_string(dep.join("sub/x.axl")).unwrap(),
            "x\n"
        );

        let escape = format!("{prefix}/../../../../outside.axl");
        let archive = raw_tarball(&[(&format!("{prefix}/MODULE.aspect"), ""), (&escape, "")]);
        let (store, result) = expand_archive(&dir, archive, prefix).await;
        let err = result.expect_err("a `..` under the nested prefix is refused");
        assert!(
            err.to_string()
                .contains("would unpack outside the dependency's directory"),
            "{err}"
        );
        assert_eq!(deps_entries(&store), vec!["dep@marker"]);
        assert!(!dir.path().join("outside.axl").exists());
    }

    /// Symlinks and hard links are skipped, whatever they point at, so a
    /// later entry cannot be written through one: a file under a skipped
    /// symlink fails the unpack, as its directory does not exist, and
    /// nothing outside the dep is touched.
    #[tokio::test]
    async fn skips_links_in_an_archive() {
        use tar::EntryType::{Directory, Link, Regular, Symlink};
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let victim = outside.join("victim.axl");
        std::fs::write(&victim, "safe\n").unwrap();
        let outside_dir = outside.to_str().unwrap();
        let victim_path = victim.to_str().unwrap();

        let archive = raw_tarball_of(&[
            ("dep/", Directory, ""),
            ("dep/MODULE.aspect", Regular, ""),
            ("dep/out", Symlink, outside_dir),
            ("dep/hard.axl", Link, victim_path),
            ("dep/up", Symlink, ".."),
        ]);
        let (store, result) = expand_archive(&dir, archive, "dep").await;
        result.unwrap();
        let mut unpacked: Vec<_> = std::fs::read_dir(store.dep_path("dep"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        unpacked.sort();
        assert_eq!(unpacked, vec!["MODULE.aspect"]);
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "safe\n");

        let through = tempfile::tempdir().unwrap();
        let target = through.path().join("outside");
        std::fs::create_dir(&target).unwrap();
        let archive = raw_tarball_of(&[
            ("dep/MODULE.aspect", Regular, ""),
            ("dep/out", Symlink, target.to_str().unwrap()),
            ("dep/out/victim.axl", Regular, "x = 1\n"),
        ]);
        let (store, result) = expand_archive(&through, archive, "dep").await;
        assert!(
            matches!(result, Err(StoreError::UnpackError(_))),
            "{result:?}"
        );
        assert!(deps_entries(&store).is_empty());
        assert!(!target.join("victim.axl").exists());
    }

    /// A directory the archive makes read-only unpacks writable by its
    /// owner, so the entries under it unpack, and the tree is removed both
    /// when the dep changes and after a failed unpack, leaving no staging
    /// directory behind.
    #[tokio::test]
    async fn unpacks_and_removes_read_only_directories() {
        use tar::EntryType::{Directory, Regular};
        let dir = tempfile::tempdir().unwrap();
        let entries = [
            ("dep/MODULE.aspect", Regular, ""),
            ("dep/ro/", Directory, ""),
            ("dep/ro/a.axl", Regular, "a = 1\n"),
        ];
        let (store, result) = expand_archive(&dir, raw_tarball_of(&entries), "dep").await;
        result.unwrap();
        let unpacked = store.dep_path("dep").join("ro").join("a.axl");
        assert_eq!(std::fs::read_to_string(unpacked).unwrap(), "a = 1\n");

        let mut failing = entries.to_vec();
        failing.push(("dep/ro/../../escape.axl", Regular, ""));
        let (store, result) = expand_archive(&dir, raw_tarball_of(&failing), "dep").await;
        assert!(
            matches!(result, Err(StoreError::UnpackError(_))),
            "{result:?}"
        );
        assert_eq!(deps_entries(&store), vec!["dep@marker"]);
    }

    /// `.` components and the archive's own top directory are allowed.
    #[test]
    fn confines_entry_paths_to_the_dep() {
        for (path, want) in [
            ("", Some("")),
            (".", Some("")),
            ("./a/./b.axl", Some("a/b.axl")),
            ("a/b.axl", Some("a/b.axl")),
            ("..", None),
            ("a/../b.axl", None),
            ("/a.axl", None),
        ] {
            assert_eq!(
                confined_entry_path(Path::new(path)),
                want.map(PathBuf::from),
                "{path}"
            );
        }
    }
}
