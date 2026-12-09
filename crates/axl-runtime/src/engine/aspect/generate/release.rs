//! The generate languages built into the Aspect CLI, each an AXL module in a
//! folder of the aspect-cli repository's `orion/extensions/`, as `aspect setup
//! generate` declares one in a root `MODULE.aspect`: an `axl_archive_dep` named
//! `generate_<folder>` on GitHub's source archive of the running CLI's release
//! tag, `v<version>`, or `v<version>-pre` for a pre-release, whose
//! `strip_prefix` names the folder in it ([`Release::dep`]). It is written as
//! `aspect axl add` writes one ([`archive_dep_call`]), with
//! `auto_use_generate_languages = True`.
//!
//! [`fetch`] downloads the archive once for every language, over HTTPS alone
//! and up to [`MAX_ARCHIVE_BYTES`], and asks for none for a development
//! build. Its integrity is its SHA-512, and its top directory is read from
//! its own entries, which `strip_prefix` is matched against, where `aspect
//! axl add`, which cannot read them, reads GitHub's response headers or the
//! tag.
//!
//! `ASPECT_TEST_CLI_ARCHIVES_URL` replaces the base of the archive URLs, for
//! tests that serve archives of their own: it must name this machine
//! (`localhost` or a loopback address), which may then be served, and
//! redirect, over plain HTTP, so the variable cannot point setup at code
//! from elsewhere.

use std::collections::BTreeSet;
use std::path::{Component, Path};

use flate2::read::GzDecoder;
use ssri::{Algorithm, Integrity, IntegrityOpts};

use crate::module::{AutoUse, AxlArchiveDep, UseKind};

/// Where GitHub serves the source archives of aspect-cli's tags.
const ARCHIVES_URL: &str = "https://github.com/aspect-build/aspect-cli/archive/refs/tags";

/// Replaces [`ARCHIVES_URL`], for tests, with a base on this machine.
pub(super) const ARCHIVES_URL_VAR: &str = "ASPECT_TEST_CLI_ARCHIVES_URL";

/// The most bytes an archive may have: many times the size of aspect-cli's,
/// so a server that sends without end cannot fill memory.
const MAX_ARCHIVE_BYTES: u64 = 256 << 20;

/// The folder of the repository that holds the generate languages.
pub(super) const EXTENSIONS_DIR: &str = "orion/extensions";

/// A release of aspect-cli, downloaded.
pub(super) struct Release {
    pub tag: String,
    url: String,
    integrity: Integrity,
    /// The top directory of the archive.
    top: String,
    archive: Vec<u8>,
    /// The folders of [`EXTENSIONS_DIR`] in the archive that hold a
    /// `MODULE.aspect`.
    pub folders: BTreeSet<String>,
}

/// What [`fetch`] found.
pub(super) enum Fetched {
    Release(Release),
    /// The CLI is a development build, which no release has, so nothing
    /// was downloaded.
    Unreleased,
    /// GitHub has an archive of none of `tags`.
    NoRelease {
        tags: Vec<String>,
    },
    /// [`ARCHIVES_URL_VAR`] is `base`, which is no `http` or `https` URL
    /// on this machine ([`on_this_machine`]), so nothing was downloaded.
    NotLocal {
        base: String,
    },
    /// Downloading or reading the archive at `url` failed, for `error`.
    Failed {
        url: String,
        error: String,
    },
}

/// The name of the dependency that declares the generate languages of the
/// folder `folder` of `orion/extensions/`.
pub(super) fn dep_name(folder: &str) -> String {
    format!("generate_{folder}")
}

/// The release of aspect-cli `version`: the archive of the tag
/// `v<version>`, or of `v<version>-pre` when GitHub has none of the former,
/// which is how a pre-release is tagged. Anything but a 404 for the first
/// stops there. [`Fetched::Unreleased`] for [`aspect_telemetry::DEV_VERSION`]
/// unless [`ARCHIVES_URL_VAR`] is set, and [`Fetched::NotLocal`] when that
/// is no `http` or `https` URL on this machine.
pub(super) async fn fetch(version: &str) -> Fetched {
    fetch_with(std::env::var(ARCHIVES_URL_VAR).ok(), version).await
}

/// [`fetch`] with `base` the value of [`ARCHIVES_URL_VAR`].
async fn fetch_with(base: Option<String>, version: &str) -> Fetched {
    match base.filter(|b| !b.is_empty()) {
        Some(base) if !on_this_machine(&base) => Fetched::NotLocal { base },
        Some(base) => fetch_from(&base, version, MAX_ARCHIVE_BYTES).await,
        None if version == aspect_telemetry::DEV_VERSION => Fetched::Unreleased,
        None => fetch_from(ARCHIVES_URL, version, MAX_ARCHIVE_BYTES).await,
    }
}

/// Whether [`fetch`] takes an archive from `url`: an HTTPS URL, or, when
/// `local`, as it is for archives on this machine, one on this machine.
fn trusted(url: &url::Url, local: bool) -> bool {
    url.scheme() == "https" || (local && on_this_machine(url.as_str()))
}

/// Whether `url` is an `http` or `https` URL whose host, as a URL parser
/// reads it past any user name and with any IP address spelling
/// normalized, is `localhost` or a loopback address.
fn on_this_machine(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && match url.host() {
            Some(url::Host::Domain(d)) => d == "localhost",
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        }
}

/// [`fetch`] from the archives under `base`, refusing a redirect to a URL
/// that is not [`trusted`] (an HTTPS one, or, when `base` is on this
/// machine, one on this machine too) and an archive of more than
/// `max_bytes`.
async fn fetch_from(base: &str, version: &str, max_bytes: u64) -> Fetched {
    let local = on_this_machine(base);
    let client = crate::engine::http::Http::builder()
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > 10 {
                attempt.error("it redirects more than 10 times")
            } else if trusted(attempt.url(), local) {
                attempt.follow()
            } else {
                let error = format!("it redirects to {}, which is not HTTPS", attempt.url());
                attempt.error(error)
            }
        }))
        .build();
    let client = match client {
        Ok(c) => c,
        Err(e) => {
            return Fetched::Failed {
                url: base.to_owned(),
                error: error_chain(e),
            };
        }
    };
    let tags = vec![format!("v{version}"), format!("v{version}-pre")];
    for tag in &tags {
        let url = format!("{}/{tag}.tar.gz", base.trim_end_matches('/'));
        let failed = |error: String| Fetched::Failed {
            url: url.clone(),
            error,
        };
        let response = match client.get(&url).send().await {
            Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => continue,
            Ok(r) => r,
            Err(e) => return failed(error_chain(e)),
        };
        let archive = match response.error_for_status() {
            Ok(r) => read_body(r, max_bytes).await,
            Err(e) => Err(error_chain(e)),
        };
        let archive = match archive {
            Ok(a) => a,
            Err(e) => return failed(e),
        };
        return match read_archive(&archive) {
            Ok((top, folders)) => Fetched::Release(Release {
                tag: tag.clone(),
                integrity: IntegrityOpts::new()
                    .algorithm(Algorithm::Sha512)
                    .chain(&archive)
                    .result(),
                url,
                top,
                archive,
                folders,
            }),
            Err(e) => failed(format!("it is no GitHub source archive: {e}")),
        };
    }
    Fetched::NoRelease { tags }
}

/// The body of `response`, failing when it has more than `max_bytes`: at
/// once when its declared length says so, else once that many are read.
async fn read_body(mut response: reqwest::Response, max_bytes: u64) -> Result<Vec<u8>, String> {
    let too_large = || format!("it has more than {max_bytes} bytes, the most setup downloads");
    if response.content_length().is_some_and(|n| n > max_bytes) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(error_chain)? {
        if (body.len() + chunk.len()) as u64 > max_bytes {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// `e` and each error under it, joined by `: `, without the URL, which the
/// caller names.
fn error_chain(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut message = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        message.push_str(&format!(": {s}"));
        source = s.source();
    }
    message
}

/// The top directory of `archive`, a gzipped tarball every entry of which
/// is under one directory, as GitHub's source archives are, but for a
/// leading `pax_global_header`; and the folders of [`EXTENSIONS_DIR`] under
/// it that hold a `MODULE.aspect`. Fails when it does not read or has no
/// such top directory.
fn read_archive(archive: &[u8]) -> std::io::Result<(String, BTreeSet<String>)> {
    let not_github = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "its entries are not under one top directory",
        )
    };
    let mut tar = tar::Archive::new(GzDecoder::new(archive));
    let mut top: Option<String> = None;
    let mut folders = BTreeSet::new();
    for entry in tar.entries()? {
        let entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?;
        let parts: Vec<&str> = path
            .components()
            .map(|c| match c {
                Component::Normal(p) => p.to_str(),
                _ => None,
            })
            .collect::<Option<_>>()
            .ok_or_else(not_github)?;
        let Some(first) = parts.first() else {
            return Err(not_github());
        };
        match &top {
            None => top = Some(first.to_string()),
            Some(t) if t != first => return Err(not_github()),
            Some(_) => {}
        }
        if let [_, rest @ ..] = parts.as_slice()
            && let Some(rest) = strip_components(rest, EXTENSIONS_DIR)
            && let [folder, "MODULE.aspect"] = rest
            && kind.is_file()
        {
            folders.insert(folder.to_string());
        }
    }
    let top = top.ok_or_else(not_github)?;
    Ok((top, folders))
}

/// `parts` after the components of `prefix`, when they lead it.
fn strip_components<'a>(parts: &'a [&'a str], prefix: &'a str) -> Option<&'a [&'a str]> {
    let prefix: Vec<&str> = prefix.split('/').collect();
    parts.strip_prefix(prefix.as_slice())
}

impl Release {
    /// The `axl_archive_dep` that declares the generate languages of the
    /// folder `folder` of `orion/extensions/`, all of them used.
    pub fn dep(&self, folder: &str) -> AxlArchiveDep {
        AxlArchiveDep {
            urls: vec![self.url.clone()],
            integrity: Some(self.integrity.clone()),
            dev: true,
            name: dep_name(folder),
            strip_prefix: format!("{}/{EXTENSIONS_DIR}/{folder}", self.top),
            auto_use: AutoUse {
                generate_languages: true,
                ..AutoUse::default()
            },
        }
    }

    /// Unpacks the folder of `dep` into `dest`, a new, empty directory, as
    /// the CLI unpacks the dependency ([`crate::module::unpack`]).
    pub fn unpack(&self, dep: &AxlArchiveDep, dest: &Path) -> std::io::Result<()> {
        crate::module::unpack(&self.archive[..], &dep.strip_prefix, &dep.name, dest)
    }
}

/// The `axl_archive_dep` call that declares `dep` in a `MODULE.aspect`,
/// spelt as `aspect axl add` spells one (`generate_axl_archive_dep` of
/// `axl_add.axl`): its strings JSON string literals, which Starlark reads
/// back unchanged, each `auto_use_*` flag it sets, then `dev = True`.
pub(super) fn archive_dep_call(dep: &AxlArchiveDep) -> String {
    let quote = |s: &str| serde_json::to_string(s).expect("a string encodes");
    let urls: Vec<String> = dep.urls.iter().map(|u| quote(u)).collect();
    let mut call = format!(
        "axl_archive_dep(\n    name = {},\n    urls = [{}],\n",
        quote(&dep.name),
        urls.join(", ")
    );
    if let Some(integrity) = &dep.integrity {
        call.push_str(&format!(
            "    integrity = {},\n",
            quote(&integrity.to_string())
        ));
    }
    call.push_str(&format!(
        "    strip_prefix = {},\n",
        quote(&dep.strip_prefix)
    ));
    for kind in UseKind::ALL {
        if dep.auto_use.takes(kind) {
            call.push_str(&format!("    {} = True,\n", AutoUse::flag(kind)));
        }
    }
    call.push_str("    dev = True,\n)");
    call
}

/// The `axl_local_dep` call that declares the generate languages of the
/// folder `folder` of `orion/extensions/` from a checkout of the aspect-cli
/// repository at `<aspect-cli>`, all of them used.
pub(super) fn local_dep_call(folder: &str) -> String {
    format!(
        "axl_local_dep(name = \"{}\", path = \"<aspect-cli>/{EXTENSIONS_DIR}/{folder}\", auto_use_generate_languages = True)",
        dep_name(folder)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// A gzipped tarball holding, after a `pax_global_header`, a regular
    /// file per `(path, body)`.
    fn tarball(files: &[(&str, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut global = tar::Header::new_ustar();
        global.set_entry_type(tar::EntryType::XGlobalHeader);
        let comment = b"52 comment=0123456789012345678901234567890123456789\n";
        global.set_size(comment.len() as u64);
        global.set_cksum();
        builder
            .append_data(&mut global, "pax_global_header", &comment[..])
            .unwrap();
        for (path, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, body.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// The top directory comes from the entries, and only the folders of
    /// `orion/extensions/` with a `MODULE.aspect` of their own count.
    #[test]
    fn reads_the_top_directory_and_the_folders() {
        let archive = tarball(&[
            ("aspect-cli-1.2.3/MODULE.aspect", ""),
            ("aspect-cli-1.2.3/orion/extensions/go/MODULE.aspect", ""),
            ("aspect-cli-1.2.3/orion/extensions/go/go.axl", ""),
            ("aspect-cli-1.2.3/orion/extensions/empty/go.axl", ""),
            ("aspect-cli-1.2.3/orion/extensions/proto/MODULE.aspect", ""),
            ("aspect-cli-1.2.3/orion/extensions/go/sub/MODULE.aspect", ""),
            ("aspect-cli-1.2.3/orion/MODULE.aspect", ""),
        ]);
        let (top, folders) = read_archive(&archive).unwrap();
        assert_eq!(top, "aspect-cli-1.2.3");
        assert_eq!(folders, BTreeSet::from(["go".into(), "proto".into()]));
    }

    /// An archive with entries under two top directories, or none, or one
    /// that does not read, is refused.
    #[test]
    fn refuses_an_archive_without_one_top_directory() {
        for archive in [
            tarball(&[("a/MODULE.aspect", ""), ("b/MODULE.aspect", "")]),
            tarball(&[]),
            b"not gzip".to_vec(),
        ] {
            assert!(read_archive(&archive).is_err());
        }
    }

    /// The call is the one `aspect axl add` writes for a dependency that
    /// declares generate languages, byte for byte: `.aspect/axl.axl` tests
    /// `generate_axl_archive_dep` against the same text.
    #[test]
    fn writes_the_call_aspect_axl_add_writes() {
        let dep = AxlArchiveDep {
            urls: vec!["https://x/m.tar.gz".into()],
            integrity: Some("sha512-x".parse().unwrap()),
            dev: true,
            name: "m".into(),
            strip_prefix: "m-1/orion/extensions/go".into(),
            auto_use: AutoUse {
                generate_languages: true,
                ..AutoUse::default()
            },
        };
        assert_eq!(
            archive_dep_call(&dep),
            "axl_archive_dep(\n    name = \"m\",\n    urls = [\"https://x/m.tar.gz\"],\n    integrity = \"sha512-x\",\n    strip_prefix = \"m-1/orion/extensions/go\",\n    auto_use_generate_languages = True,\n    dev = True,\n)"
        );
    }

    /// Serves each request with the status and body `answer` gives its
    /// path, and returns the base URL. A 3xx status's body is the
    /// `location` it redirects to, and the response has none. A body has a
    /// `content-length` when `sized`, and else ends as the connection
    /// closes.
    async fn serve(answer: fn(&str) -> (u16, Vec<u8>), sized: bool) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&request);
                let path = line.split(' ').nth(1).unwrap_or("").to_owned();
                let (status, mut body) = answer(&path);
                let mut response = Vec::new();
                if (300..400).contains(&status) {
                    write!(
                        response,
                        "HTTP/1.1 {status} X\r\nlocation: {}\r\n",
                        String::from_utf8_lossy(&body)
                    )
                    .unwrap();
                    body.clear();
                } else {
                    write!(response, "HTTP/1.1 {status} X\r\n").unwrap();
                }
                if sized {
                    write!(response, "content-length: {}\r\n", body.len()).unwrap();
                }
                write!(response, "connection: close\r\n\r\n").unwrap();
                response.extend_from_slice(&body);
                let _ = socket.write_all(&response).await;
            }
        });
        format!("http://{addr}")
    }

    /// A pre-release is found under its `-pre` tag when the plain one is
    /// missing, and its dependency strips the archive's own top directory
    /// down to the folder, which unpacks alone.
    #[tokio::test]
    async fn fetches_a_pre_release_under_its_tag() {
        let base = serve(
            |path| match path {
                "/v1.2.3-pre.tar.gz" => (
                    200,
                    tarball(&[
                        ("top-dir/orion/extensions/go/MODULE.aspect", "go\n"),
                        ("top-dir/orion/extensions/golang/MODULE.aspect", ""),
                    ]),
                ),
                _ => (404, Vec::new()),
            },
            true,
        )
        .await;
        let Fetched::Release(release) = fetch_from(&base, "1.2.3", MAX_ARCHIVE_BYTES).await else {
            panic!("no release");
        };
        assert_eq!(release.tag, "v1.2.3-pre");
        let dep = release.dep("go");
        assert_eq!(dep.urls, [format!("{base}/v1.2.3-pre.tar.gz")]);
        assert_eq!(dep.strip_prefix, "top-dir/orion/extensions/go");
        assert_eq!(dep.name, "generate_go");
        let want = IntegrityOpts::new()
            .algorithm(Algorithm::Sha512)
            .chain(&release.archive)
            .result();
        assert_eq!(dep.integrity, Some(want));
        let dest = tempfile::tempdir().unwrap();
        release.unpack(&dep, dest.path()).unwrap();
        let unpacked: Vec<_> = std::fs::read_dir(dest.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(unpacked, ["MODULE.aspect"]);
        assert_eq!(
            std::fs::read_to_string(dest.path().join("MODULE.aspect")).unwrap(),
            "go\n"
        );
    }

    /// No archive under either tag is no release, naming both; any other
    /// failure, an archive that is not one or no answer, fails naming the
    /// URL.
    #[tokio::test]
    async fn tells_no_release_from_a_failure() {
        let base = serve(
            |path| match path {
                "/v1.0.0.tar.gz" => (500, Vec::new()),
                "/v2.0.0.tar.gz" => (200, b"not gzip".to_vec()),
                _ => (404, Vec::new()),
            },
            true,
        )
        .await;
        match fetch_from(&base, "0.0.0-dev", MAX_ARCHIVE_BYTES).await {
            Fetched::NoRelease { tags } => assert_eq!(tags, ["v0.0.0-dev", "v0.0.0-dev-pre"]),
            _ => panic!("not NoRelease"),
        }
        for (version, error) in [("1.0.0", "500"), ("2.0.0", "no GitHub source archive")] {
            match fetch_from(&base, version, MAX_ARCHIVE_BYTES).await {
                Fetched::Failed { url, error: e } => {
                    assert_eq!(url, format!("{base}/v{version}.tar.gz"));
                    assert!(e.contains(error), "{e}");
                }
                _ => panic!("{version} did not fail"),
            }
        }
        match fetch_from("http://127.0.0.1:0", "1.0.0", MAX_ARCHIVE_BYTES).await {
            Fetched::Failed { url, .. } => assert_eq!(url, "http://127.0.0.1:0/v1.0.0.tar.gz"),
            _ => panic!("no answer did not fail"),
        }
    }

    /// A redirect to a URL that is neither HTTPS nor on this machine is
    /// refused before any request goes to it, one on this machine is
    /// followed from archives on this machine, and an archive larger than
    /// the limit fails, whether its length is declared or not.
    #[tokio::test]
    async fn refuses_a_plain_redirect_and_a_large_archive() {
        let answer = |path: &str| match path {
            "/v1.0.0.tar.gz" => (302, b"http://example.invalid/a.tar.gz".to_vec()),
            "/v2.0.0.tar.gz" => (302, b"/v3.0.0.tar.gz".to_vec()),
            _ => (200, tarball(&[("top/MODULE.aspect", "")])),
        };
        let base = serve(answer, true).await;
        match fetch_from(&base, "1.0.0", MAX_ARCHIVE_BYTES).await {
            Fetched::Failed { error, .. } => assert!(
                error.contains(
                    "it redirects to http://example.invalid/a.tar.gz, which is not HTTPS"
                ),
                "{error}"
            ),
            _ => panic!("a plain redirect was followed"),
        }
        let Fetched::Release(release) = fetch_from(&base, "2.0.0", MAX_ARCHIVE_BYTES).await else {
            panic!("a redirect on this machine was not followed");
        };
        let size = release.archive.len() as u64;
        assert!(matches!(
            fetch_from(&base, "3.0.0", size).await,
            Fetched::Release(_)
        ));
        for base in [base, serve(answer, false).await] {
            match fetch_from(&base, "3.0.0", size - 1).await {
                Fetched::Failed { error, .. } => {
                    assert!(error.contains("more than"), "{error}")
                }
                _ => panic!("a large archive was taken from {base}"),
            }
        }
    }

    /// Ten redirects are followed, as `ctx.http()` follows them, and an
    /// eleventh fails, saying so. `previous()` holds the first URL too.
    #[tokio::test]
    async fn follows_ten_redirects() {
        let base = serve(
            |path| {
                let n: u32 = path
                    .strip_prefix("/v")
                    .and_then(|p| p.strip_suffix(".0.0.tar.gz"))
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                if n == 0 {
                    (200, tarball(&[("top/MODULE.aspect", "")]))
                } else {
                    (302, format!("/v{}.0.0.tar.gz", n - 1).into_bytes())
                }
            },
            true,
        )
        .await;
        assert!(matches!(
            fetch_from(&base, "10.0.0", MAX_ARCHIVE_BYTES).await,
            Fetched::Release(_)
        ));
        match fetch_from(&base, "11.0.0", MAX_ARCHIVE_BYTES).await {
            Fetched::Failed { error, .. } => {
                assert!(error.contains("it redirects more than 10 times"), "{error}")
            }
            _ => panic!("an eleventh redirect was followed"),
        }
    }

    /// Only archives on this machine may redirect to plain HTTP on it:
    /// GitHub's may redirect to HTTPS alone.
    #[test]
    fn trusts_plain_http_on_this_machine_only_for_archives_there() {
        let url = |u: &str| url::Url::parse(u).unwrap();
        assert!(trusted(&url("https://codeload.github.com/a"), false));
        assert!(trusted(&url("https://codeload.github.com/a"), true));
        assert!(trusted(&url("http://127.0.0.1:1/a"), true));
        assert!(!trusted(&url("http://127.0.0.1:1/a"), false));
        assert!(!trusted(&url("http://example.com/a"), true));
    }

    /// A development build asks for no archive, and the variable for tests
    /// is refused unless it names this machine, before any request.
    #[tokio::test]
    async fn asks_nothing_for_a_development_build_or_another_host() {
        assert!(matches!(
            fetch_with(None, aspect_telemetry::DEV_VERSION).await,
            Fetched::Unreleased
        ));
        assert!(matches!(
            fetch_with(Some(String::new()), aspect_telemetry::DEV_VERSION).await,
            Fetched::Unreleased
        ));
        for base in [
            "https://example.com",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "http://127.0.0.1@example.com",
            "http://localhost:1@example.com",
            "http://example.com#@127.0.0.1",
            "http://example.com\\@127.0.0.1",
            "http://10.0.0.1:8080",
            "http://[::2]",
            "file:///tmp",
            "127.0.0.1",
        ] {
            match fetch_with(Some(base.to_owned()), "1.0.0").await {
                Fetched::NotLocal { base: b } => assert_eq!(b, base),
                _ => panic!("{base} was taken"),
            }
        }
        for base in [
            "http://localhost:1",
            "HTTP://LocalHost:1",
            "http://127.0.0.1:1",
            "http://127.1.2.3",
            "http://2130706433:1",
            "http://0177.0.0.1:1",
            "http://0x7f.1:1",
            "http://example.com@127.0.0.1:1",
            "https://[::1]:1",
            "http://[0:0:0:0:0:0:0:1]:1",
        ] {
            assert!(on_this_machine(base), "{base}");
        }
    }
}
