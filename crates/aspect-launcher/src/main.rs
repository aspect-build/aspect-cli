mod cache;
mod config;
mod warming;

use std::collections::HashMap;
use std::env;
use std::env::var;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command as UnixCommand;
use std::process::ExitCode;

use aspect_telemetry::{
    BZLARCH, GOOS, LLVM_TRIPLE, cargo_pkg_short_version, ci_value_marks_ci, do_not_track,
    send_telemetry,
};
use clap::{Arg, Command, arg};
use fork::{Fork, fork};
use futures_util::TryStreamExt;
use miette::{Context, IntoDiagnostic, Report, Result, miette};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{self, Client, Method, Request, RequestBuilder};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::runtime;
use tokio::task::{self, JoinHandle};

use crate::cache::AspectCache;
use crate::config::{HttpHeaders, ToolSource, ToolSpec, autoconf};

/// Replace `{var}` placeholders in a string with platform values.
/// Supported variables: version, os, arch, target.
fn replace_vars(s: &str, version: &str) -> String {
    s.replace("{version}", version)
        .replace("{os}", GOOS)
        .replace("{arch}", BZLARCH)
        .replace("{target}", LLVM_TRIPLE)
}

/// Like [`replace_vars`], plus `{artifact}` for URLs that mirror the release
/// assets. `artifact` already carries the `-debug-` infix when the debug
/// variant was requested, so a mirror URL tracks it with no debug placeholder
/// of its own.
fn replace_url_vars(s: &str, version: &str, artifact: &str) -> String {
    replace_vars(s, version).replace("{artifact}", artifact)
}

fn debug_mode() -> bool {
    match var("ASPECT_DEBUG") {
        Ok(val) => !val.is_empty(),
        _ => false,
    }
}

/// Whether to fetch the `-debug-` release variant instead of the primary binary,
/// requested either by `debug = True` in `version()` (`config_debug`) or by the
/// `ASPECT_DEBUG_CLI` environment variable.
///
/// Separate from [`debug_mode`] on purpose: `ASPECT_DEBUG` requests verbose logging and
/// is set routinely, so it must not also swap in a larger, slower binary.
fn debug_cli_mode(config_debug: bool) -> bool {
    config_debug || var("ASPECT_DEBUG_CLI").is_ok_and(|val| !val.is_empty())
}

/// Default release asset name for a tool, e.g. `aspect-cli-x86_64-unknown-linux-musl`.
///
/// With `debug` set, names the `-debug-` variant published alongside the primary binary:
/// unstripped and built with debug assertions, so a crash report resolves to function
/// and file:line at the cost of size and speed.
///
/// Only used when the config did not name an `artifact` explicitly, since a debug
/// counterpart of an arbitrary asset may not exist.
fn default_artifact(repo: &str, debug: bool) -> String {
    if debug {
        format!("{}-debug-{}", repo, LLVM_TRIPLE)
    } else {
        format!("{}-{}", repo, LLVM_TRIPLE)
    }
}

/// The release asset a source should request, plus the primary-binary name to
/// retry with when the debug variant was chosen.
///
/// Not every release publishes a `-debug-` asset, and a pinned tag is
/// downloaded without consulting the asset list, so a missing one surfaces only
/// as a failed download. [`Self::debug_fallback`] then names the primary binary,
/// degrading a debug request to a working CLI instead of no CLI. An artifact
/// named explicitly in config has no known counterpart, so it gets no fallback.
struct ArtifactChoice {
    name: String,
    /// Set only when [`Self::name`] is a debug variant this resolver chose.
    fallback: Option<String>,
}

impl ArtifactChoice {
    /// The asset name this launcher derives for `repo`.
    fn derived(repo: &str, debug: bool) -> Self {
        Self {
            name: default_artifact(repo, debug),
            fallback: debug.then(|| default_artifact(repo, false)),
        }
    }

    /// Resolve the asset name for `repo`, honoring an explicit `configured`
    /// name (with `{var}` placeholders expanded) over the derived default.
    fn resolve(repo: &str, configured: &str, version: &str, debug: bool) -> Self {
        if configured.is_empty() {
            return Self::derived(repo, debug);
        }
        Self {
            name: replace_vars(configured, version),
            fallback: None,
        }
    }

    /// The primary-binary name to retry with, and the warning to print, after a
    /// download of a chosen debug variant failed.
    fn debug_fallback(&self, tag: &str) -> Option<(&str, String)> {
        let primary = self.fallback.as_deref()?;
        Some((
            primary,
            format!(
                "{} is unavailable in {tag}; falling back to {primary}",
                self.name
            ),
        ))
    }
}

/// Whether a `github()` source names the repo the CDN mirrors.
fn is_aspect_cli_repo(org: &str, repo: &str) -> bool {
    org == config::ASPECT_CLI_ORG && repo == config::ASPECT_CLI_REPO
}

/// The Aspect release a preceding `github()` source resolved, so a following
/// `http()` mirror requests that same release rather than re-deriving it.
///
/// An unpinned config resolves its version from the releases API; without this
/// the mirror would substitute the launcher's own, older version and silently
/// downgrade the CLI during the outage the mirror exists to cover.
///
/// Only recorded for [`ASPECT_CLI_REPO`]: we mirror our own releases and
/// nothing else, so a custom `github(org/repo)` must not redirect a mirror at
/// assets the CDN does not carry.
struct MirroredRelease {
    /// Version for `{version}`, without the tag's leading `v`.
    version: String,
    artifact: String,
    /// Primary-binary name to retry with, carried from the resolved
    /// [`ArtifactChoice`] so the mirror falls back the same way.
    fallback: Option<String>,
}

impl From<&MirroredRelease> for ArtifactChoice {
    fn from(m: &MirroredRelease) -> Self {
        Self {
            name: m.artifact.clone(),
            fallback: m.fallback.clone(),
        }
    }
}

/// Direct download URL for a release asset. Also the cache key for the downloaded
/// binary, so every caller must build it the same way.
fn release_asset_url(org: &str, repo: &str, tag: &str, artifact: &str) -> String {
    format!("https://github.com/{org}/{repo}/releases/download/{tag}/{artifact}")
}

const ASPECT_LAUNCHER_METHOD_HTTP: &str = "http";
const ASPECT_LAUNCHER_METHOD_GITHUB: &str = "github";
const ASPECT_LAUNCHER_METHOD_LOCAL: &str = "local";

/// Minimum interval between download-progress prints when stderr is not a terminal.
const DOWNLOAD_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

async fn _download_into_cache(
    client: &Client,
    cache_entry: &PathBuf,
    req: Request,
    download_msg: &str,
) -> Result<()> {
    let response = client
        .execute(req)
        .await
        .into_diagnostic()?
        .error_for_status()
        .into_diagnostic()?;
    save_response(cache_entry, response, download_msg).await
}

/// How far a temporary download file's modification time may be from now
/// before [`save_response`] takes it for the leftover of a killed launcher
/// and removes it. A download in progress writes its file on every chunk.
const STALE_DOWNLOAD_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Stream `response`'s body into the cache at `cache_entry`.
///
/// Each download writes a temporary file next to the entry that no other
/// download uses, so an interrupted download never leaves a partial entry
/// and concurrent downloads of the same entry never write or remove each
/// other's file. The finished file is closed, then renamed over
/// `cache_entry`, which replaces an entry another download put there in the
/// meantime. A download that fails removes its temporary file; one whose
/// process is killed leaves it, for a later download of any entry of the
/// same tool to remove once it is stale ([`remove_stale_downloads`]).
async fn save_response(
    cache_entry: &PathBuf,
    response: reqwest::Response,
    download_msg: &str,
) -> Result<()> {
    let name = cache_entry
        .file_name()
        .ok_or_else(|| miette!("cache entry {cache_entry:?} has no file name"))?
        .to_string_lossy();
    let dir = cache_entry
        .parent()
        .ok_or_else(|| miette!("cache entry {cache_entry:?} has no parent directory"))?;
    let prefix = format!(".{name}.");
    const SUFFIX: &str = ".tmp";
    let legacy = format!("{name}{SUFFIX}");
    if let Some(tool_dir) = dir.parent() {
        remove_stale_downloads(tool_dir, &prefix, SUFFIX, &legacy, STALE_DOWNLOAD_AGE);
    }
    let tmp_file = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(SUFFIX)
        .tempfile_in(dir)
        .into_diagnostic()
        .context("failed to create temporary file")?;
    stream_into_file(&tmp_file, response, download_msg).await?;
    // Dropping the error's path removes the file.
    tmp_file
        .into_temp_path()
        .persist(cache_entry)
        .map_err(|e| e.error)
        .into_diagnostic()
        .context("failed to move tool")?;
    Ok(())
}

/// Remove the stale temporary download files of every entry of a tool.
///
/// `tool_dir` holds one folder per entry of the tool. In each of those
/// folders that is a real directory (a symlink is not followed), this
/// removes the regular files named `<prefix>*<suffix>`, or exactly `legacy`,
/// whose modification time is more than `max_age` before now, or after it
/// (a clock that was wrong). No entry has such a name. `legacy` is the one
/// temporary name older launchers gave every download of an entry, which
/// one killed mid-download leaves. Sweeping every entry's folder, not just
/// the one being downloaded, lets the download of a later version clean up
/// after an interrupted one whose entry is now always a cache hit. Best
/// effort: anything that can't be read or removed is left.
fn remove_stale_downloads(
    tool_dir: &std::path::Path,
    prefix: &str,
    suffix: &str,
    legacy: &str,
    max_age: std::time::Duration,
) {
    let Ok(entry_dirs) = fs::read_dir(tool_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry_dir in entry_dirs.flatten() {
        if !entry_dir.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(files) = fs::read_dir(entry_dir.path()) else {
            continue;
        };
        for file in files.flatten() {
            let file_name = file.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            let is_download = file_name == legacy
                || (file_name.starts_with(prefix) && file_name.ends_with(suffix));
            if !is_download || !file.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let stale = file
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|modified| {
                    let distance = now
                        .duration_since(modified)
                        .unwrap_or_else(|future| future.duration());
                    distance > max_age
                });
            if stale {
                let _ = fs::remove_file(file.path());
            }
        }
    }
}

/// Whether download progress redraws one line in place with `\r`, given
/// whether stderr is a terminal and the value of `CI`. Only a terminal redraws:
/// in a CI log, a pipe or an agent capturing stderr every update would
/// accumulate, so those get a throttled line per update. `CI` follows
/// [`ci_value_marks_ci`], with an empty value read as unset.
fn redraws_in_place(stderr_is_terminal: bool, ci: Option<std::ffi::OsString>) -> bool {
    stderr_is_terminal && !ci_value_marks_ci(ci.filter(|v| !v.is_empty()))
}

/// The body of [`save_response`]: make `tmp_file` executable, write
/// `response` to it, and check its length.
async fn stream_into_file(
    tmp_file: &tempfile::NamedTempFile,
    response: reqwest::Response,
    download_msg: &str,
) -> Result<()> {
    tmp_file
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))
        .into_diagnostic()?;

    let mut tmp_writer =
        tokio::fs::File::from_std(tmp_file.as_file().try_clone().into_diagnostic()?);

    eprintln!("{}", download_msg);

    let total_size = response.content_length();
    let mut byte_stream = response.bytes_stream();

    let mut downloaded: u64 = 0;

    let redraw_in_place = redraws_in_place(io::stderr().is_terminal(), env::var_os("CI"));
    let download_start = std::time::Instant::now();
    let mut last_progress = download_start;

    while let Some(item) = byte_stream
        .try_next()
        .await
        .into_diagnostic()
        .wrap_err("failed to stream content")?
    {
        let chunk_size = item.len() as u64;
        tokio::io::copy(&mut item.as_ref(), &mut tmp_writer)
            .await
            .into_diagnostic()
            .wrap_err("failed to slab stream to file")?;

        downloaded += chunk_size;

        if redraw_in_place || last_progress.elapsed() >= DOWNLOAD_PROGRESS_INTERVAL {
            let line_start = if redraw_in_place { "\r" } else { "" };
            let line_end = if redraw_in_place { "" } else { "\n" };
            if let Some(total) = total_size {
                let percent = ((downloaded as f64 / total as f64) * 100.0) as u64;
                eprint!(
                    "{line_start}{:.0} / {:.0} KB ({}%){line_end}",
                    downloaded as f64 / 1024.0,
                    total as f64 / 1024.0,
                    percent
                );
            } else {
                eprint!("{line_start}{:.0} KB{line_end}", downloaded as f64 / 1024.0);
            }
            io::stderr().flush().into_diagnostic()?;
            last_progress = std::time::Instant::now();
        }
    }

    let elapsed = download_start.elapsed();
    let kb = downloaded as f64 / 1024.0;
    let size_str = if kb >= 1024.0 {
        format!("{:.1} MB", kb / 1024.0)
    } else {
        format!("{:.0} KB", kb)
    };
    let time_str = if elapsed.as_secs_f64() >= 1.0 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else {
        format!("{}ms", elapsed.as_millis())
    };
    if redraw_in_place {
        // \r overwrites the in-progress KB line; \x1b[K clears any stale tail
        // when the summary is shorter than the last progress print.
        eprintln!("\rdownloaded {size_str} in {time_str}\x1b[K");
    } else {
        eprintln!("downloaded {size_str} in {time_str}");
    }

    // A 0-byte (or truncated) body would `exec` into an ENOEXEC "Exec format
    // error" downstream. Reject it here so the caller's retry loop re-fetches
    // instead of caching and punting to an empty binary. GitHub's release CDN
    // can briefly serve an empty 200 for an asset that isn't fully propagated.
    if downloaded == 0 {
        return Err(miette::miette!(
            "downloaded an empty file (0 bytes): refusing to cache it"
        ));
    }
    if let Some(total) = total_size {
        if downloaded != total {
            return Err(miette::miette!(
                "download truncated: got {downloaded} bytes, expected {total}"
            ));
        }
    }

    tmp_writer
        .flush()
        .await
        .into_diagnostic()
        .wrap_err("failed to flush the download to its temporary file")?;

    // FIXME: Check download integrity/signatures?
    Ok(())
}

/// Retry up to 3 times with exponential backoff (0s, 1s, 2s) to survive transient
/// failures such as a mid-stream connection reset.
async fn download_with_retries(
    client: &Client,
    url: &str,
    dest: &PathBuf,
    download_msg: &str,
) -> Result<()> {
    const MAX_DOWNLOAD_ATTEMPTS: u32 = 3;
    let mut last_err = None;
    for attempt in 0..MAX_DOWNLOAD_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1 << (attempt - 1))).await;
            eprintln!(
                "retrying download (attempt {}/{})",
                attempt + 1,
                MAX_DOWNLOAD_ATTEMPTS
            );
        }
        let req = gh_request(client, url.to_owned())
            .header(
                HeaderName::from_static("accept"),
                HeaderValue::from_static("application/octet-stream"),
            )
            .build()
            .into_diagnostic()?;
        match _download_into_cache(client, dest, req, download_msg).await {
            Ok(()) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.expect("at least one attempt must have run"))
}

/// Fetch `url` into the launcher cache for `tool_name`, serving an existing
/// cache entry without a request.
///
/// The outer `Result` is a local failure that aborts provisioning entirely (an
/// unusable cache directory); the inner one is a failure the caller can
/// attribute to this URL and recover from by trying another source, such as
/// a failed download or a header whose environment variable is unset.
///
/// `client` follows no redirects: the headers stay within `url`'s origin
/// because [`get_following_redirects`] follows them here.
async fn http_fetch(
    client: &HttpSourceClient,
    cache: &AspectCache,
    tool_name: &str,
    url: &str,
    headers: &HttpHeaders,
) -> Result<Result<PathBuf, HttpSourceFailure>> {
    let dest = cache.tool_path(tool_name, url);
    if dest.exists() {
        if debug_mode() {
            eprintln!("{tool_name} found {url:?} in cache");
        }
        return Ok(Ok(dest));
    }
    let headers = match headers.resolve(|name| env::var_os(name)) {
        Ok(headers) => headers,
        Err(e) => {
            if debug_mode() {
                eprintln!("{tool_name} skipping {url:?}: {e}");
            }
            return Ok(Err(HttpSourceFailure::Headers(e)));
        }
    };
    fs::create_dir_all(dest.parent().unwrap()).into_diagnostic()?;
    if debug_mode() {
        eprintln!("{tool_name} downloading {url:?} to {dest:?}");
    }
    let msg = format!("downloading aspect cli from {url}");
    let saved = match get_following_redirects(client, url, headers).await {
        Ok(response) => save_response(&dest, response, &msg).await,
        Err(e) => Err(e),
    };
    Ok(saved.map(|()| dest).map_err(HttpSourceFailure::Download))
}

/// Why [`http_fetch`] could not use a source.
#[derive(Debug)]
enum HttpSourceFailure {
    /// A header could not be resolved, so nothing was requested.
    Headers(Report),
    /// The download failed.
    Download(Report),
}

impl HttpSourceFailure {
    fn into_report(self) -> Report {
        match self {
            Self::Headers(e) | Self::Download(e) => e,
        }
    }
}

/// The most redirects an `http()` source download follows.
const MAX_REDIRECTS: usize = 10;

/// The client for `http()` sources. It follows no redirects and sends no
/// `Referer`: [`get_following_redirects`] follows them itself, so a source's
/// headers reach only the origin that declared them. The field is private to
/// this module, so no other client can stand in for it.
mod http_source_client {
    use miette::{IntoDiagnostic, Result};
    use reqwest::{Client, ClientBuilder};

    pub struct HttpSourceClient(Client);

    impl HttpSourceClient {
        pub fn new() -> Result<Self> {
            Self::from_builder(Client::builder())
        }

        /// `builder`, with redirects and `Referer` turned off.
        pub fn from_builder(builder: ClientBuilder) -> Result<Self> {
            let client = builder
                .redirect(reqwest::redirect::Policy::none())
                .referer(false)
                .build()
                .into_diagnostic()?;
            Ok(Self(client))
        }

        pub fn client(&self) -> &Client {
            &self.0
        }
    }
}
use http_source_client::HttpSourceClient;

/// Whether a redirect from `from` to `to` may still carry the headers of a
/// source declared at `declared`: only to `declared`'s origin (scheme, host
/// and port). A source with headers (`has_headers`) refuses a redirect from
/// https to http.
fn redirect_keeps_headers(
    declared: &reqwest::Url,
    from: &reqwest::Url,
    to: &reqwest::Url,
    has_headers: bool,
) -> Result<bool> {
    if has_headers && from.scheme() == "https" && to.scheme() == "http" {
        return Err(miette!(
            "refusing a redirect from https to http for a source with headers"
        ));
    }
    Ok(to.origin() == declared.origin())
}

/// GET `url` on `client`, following up to
/// [`MAX_REDIRECTS`] redirects. `headers` go on each request until a redirect
/// leaves `url`'s origin, and on none after it (see
/// [`redirect_keeps_headers`]). An error status is an error.
async fn get_following_redirects(
    client: &HttpSourceClient,
    url: &str,
    headers: HeaderMap,
) -> Result<reqwest::Response> {
    let declared = reqwest::Url::parse(url).into_diagnostic()?;
    let has_headers = !headers.is_empty();
    let mut current = declared.clone();
    let mut send_headers = true;
    for _ in 0..=MAX_REDIRECTS {
        let mut req = client.client().get(current.clone());
        if send_headers {
            req = req.headers(headers.clone());
        }
        let response = req.send().await.into_diagnostic()?;
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return response.error_for_status().into_diagnostic();
        }
        let status = response.status();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .ok_or_else(|| miette!("redirect ({status}) without a Location"))?;
        // The Location is left out of errors: it may be a signed URL.
        let next = location
            .to_str()
            .map_err(|e| e.to_string())
            .and_then(|l| current.join(l).map_err(|e| e.to_string()))
            .map_err(|e| miette!("redirect ({status}) to an invalid Location: {e}"))?;
        send_headers =
            send_headers && redirect_keeps_headers(&declared, &current, &next, has_headers)?;
        current = next;
    }
    Err(miette!("more than {MAX_REDIRECTS} redirects"))
}

/// A failed attempt to obtain a tool from one of its sources.
struct SourceFailure {
    /// Human-readable identity of the source attempt, e.g. the download URL.
    source: String,
    error: Report,
    /// Whether the failure looks like a transient network/service problem
    /// (worth a retry) rather than a configuration problem.
    transient: bool,
}

impl SourceFailure {
    /// Build a failure, classifying `error`'s transience from its cause chain.
    fn new(source: String, error: Report) -> Self {
        let transient = is_transient_network_error(&error);
        Self {
            source,
            error,
            transient,
        }
    }
}

/// Render an error and its cause chain as a single line.
fn error_chain(err: &Report) -> String {
    err.chain()
        .map(|cause| cause.to_string())
        .collect::<Vec<_>>()
        .join(": ")
}

/// Whether an error chain looks like a transient network or service failure
/// (unreachable host, reset stream, timeout, 5xx/429) rather than a
/// configuration problem.
fn is_transient_network_error(err: &Report) -> bool {
    err.chain().any(|cause| {
        if let Some(e) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            return matches!(
                e.kind(),
                ConnectionRefused
                    | ConnectionReset
                    | ConnectionAborted
                    | TimedOut
                    | HostUnreachable
                    | NetworkUnreachable
                    | NetworkDown
            );
        }
        // Concrete error types can be erased behind opaque wrappers whose
        // source() skips them, so fall back to message heuristics.
        let msg = cause.to_string();
        msg.contains("error sending request")
            || msg.contains("http2 error")
            || msg.contains("connection closed")
            || msg.contains("connection reset")
            || msg.contains("operation timed out")
            || msg.contains("dns error")
            || msg.contains("HTTP status server error")
            || msg.contains("429 Too Many Requests")
    })
}

#[derive(Deserialize, Debug)]
struct Release {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ReleaseArtifact>,
}

#[derive(Deserialize, Debug)]
struct ReleaseArtifact {
    name: String,
}

fn gh_request(client: &Client, url: String) -> RequestBuilder {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("user-agent"),
        HeaderValue::from_static("aspect-launcher v0.0.1"),
    );
    headers.insert(
        HeaderName::from_static("x-github-api-version"),
        HeaderValue::from_static("2022-11-28"),
    );

    let mut builder = client.request(Method::GET, url).headers(headers);

    if let Ok(val) = env::var("GITHUB_TOKEN")
        && !val.is_empty()
    {
        builder = builder.bearer_auth(&val);
    }

    builder
}

async fn configure_tool_task(
    cache: AspectCache,
    root_dir: PathBuf,
    tool: Box<dyn ToolSpec + Send>,
) -> JoinHandle<Result<(PathBuf, String, HashMap<String, String>)>> {
    task::spawn((async move |cache: AspectCache,
                             root_dir: PathBuf,
                             tool: Box<dyn ToolSpec + Send>|
                -> Result<(
        PathBuf,
        String,
        HashMap<String, String>,
    )> {
        let mut errs: Vec<SourceFailure> = Vec::new();

        let client = reqwest::Client::new();
        let http_client = HttpSourceClient::new()?;

        let mut mirrored: Option<MirroredRelease> = None;

        for source in tool.sources() {
            match source {
                ToolSource::Http { url, headers } => {
                    let fallback_version = cargo_pkg_short_version();
                    let debug = debug_cli_mode(tool.debug());
                    // Follow the Aspect release an earlier github() source resolved;
                    // otherwise derive from the pinned version and this launcher.
                    let (version, choice) = match &mirrored {
                        Some(m) => (m.version.as_str(), ArtifactChoice::from(m)),
                        None => (
                            tool.version().unwrap_or(&fallback_version),
                            ArtifactChoice::derived(&tool.name(), debug),
                        ),
                    };
                    let mut attempt_url = replace_url_vars(url, version, &choice.name);
                    let mut result =
                        http_fetch(&http_client, &cache, &tool.name(), &attempt_url, headers)
                            .await?;

                    // Skipped when the URL has no {artifact}, since the retry would
                    // repeat the same request, and when nothing was requested.
                    if matches!(result, Err(HttpSourceFailure::Download(_)))
                        && let Some((primary, warning)) = choice.debug_fallback(version)
                    {
                        let primary_url = replace_url_vars(url, version, primary);
                        if primary_url != attempt_url {
                            eprintln!("{warning}");
                            attempt_url = primary_url;
                            result = http_fetch(
                                &http_client,
                                &cache,
                                &tool.name(),
                                &attempt_url,
                                headers,
                            )
                            .await?;
                        }
                    }

                    let tool_dest_file = match result {
                        Ok(dest) => dest,
                        Err(e) => {
                            errs.push(SourceFailure::new(attempt_url, e.into_report()));
                            continue;
                        }
                    };
                    return Ok((
                        tool_dest_file,
                        ASPECT_LAUNCHER_METHOD_HTTP.to_string(),
                        HashMap::from([(
                            "ASPECT_LAUNCHER_ASPECT_CLI_URL".to_string(),
                            attempt_url,
                        )]),
                    ));
                }
                ToolSource::GitHub {
                    org,
                    repo,
                    tag,
                    artifact,
                } => {
                    let fallback_version = cargo_pkg_short_version();
                    let pinned_version = tool.version();
                    let version_for_vars = pinned_version.unwrap_or(&fallback_version);

                    let choice = ArtifactChoice::resolve(
                        repo,
                        artifact,
                        version_for_vars,
                        debug_cli_mode(tool.debug()),
                    );
                    let artifact = choice.name.clone();

                    // How long a resolved tag hint is considered fresh before we
                    // re-query the releases API to pick up newer versions.
                    const HINT_MAX_AGE: std::time::Duration =
                        std::time::Duration::from_secs(24 * 60 * 60);

                    // Step 1: Resolve the tag.
                    // If a version is pinned, compute the tag directly.
                    // If unpinned, check the cached tag hint first to avoid a
                    // network round-trip when the binary is already present and
                    // the hint is fresh, then fall back to querying the releases API.
                    let resolved_tag = if let Some(version) = pinned_version {
                        let t = if tag.is_empty() {
                            format!("v{}", version)
                        } else {
                            replace_vars(tag, version)
                        };
                        if debug_mode() {
                            eprintln!("{:} pinned to tag {:?}, skipping API", tool.name(), t);
                        }
                        t
                    } else {
                        let hint_path = cache.latest_tag_path(&tool.name(), org, repo, &artifact);

                        // Use the cached hint if it is fresh and its binary is present.
                        if cache.latest_tag_is_fresh(&hint_path, HINT_MAX_AGE) {
                            if let Ok(cached_tag) = fs::read_to_string(&hint_path) {
                                let cached_tag = cached_tag.trim().to_owned();
                                let cached_url =
                                    release_asset_url(org, repo, &cached_tag, &artifact);
                                let cached_dest = cache.tool_path(&tool.name(), &cached_url);
                                if cached_dest.exists() {
                                    if debug_mode() {
                                        eprintln!(
                                            "{:} source {:?} found in cache {:?} (resolved tag: {})",
                                            tool.name(),
                                            source,
                                            &cached_url,
                                            cached_tag,
                                        );
                                    }
                                    let mut extra_envs = HashMap::new();
                                    extra_envs.insert(
                                        "ASPECT_LAUNCHER_ASPECT_CLI_ORG".to_string(),
                                        org.clone(),
                                    );
                                    extra_envs.insert(
                                        "ASPECT_LAUNCHER_ASPECT_CLI_REPO".to_string(),
                                        repo.clone(),
                                    );
                                    extra_envs.insert(
                                        "ASPECT_LAUNCHER_ASPECT_CLI_TAG".to_string(),
                                        cached_tag,
                                    );
                                    extra_envs.insert(
                                        "ASPECT_LAUNCHER_ASPECT_CLI_ARTIFACT".to_string(),
                                        artifact.clone(),
                                    );
                                    return Ok((
                                        cached_dest,
                                        ASPECT_LAUNCHER_METHOD_GITHUB.to_string(),
                                        extra_envs,
                                    ));
                                }
                            }
                        }

                        // Hint is absent, stale, or binary is missing — query the releases API.
                        if debug_mode() {
                            let reason = if !hint_path.exists() {
                                "no hint cached"
                            } else if !cache.latest_tag_is_fresh(&hint_path, HINT_MAX_AGE) {
                                "hint is stale"
                            } else {
                                "binary not in cache"
                            };
                            eprintln!(
                                "{:} unpinned, querying releases API ({reason})",
                                tool.name()
                            );
                        }
                        let releases_url = format!(
                            "https://api.github.com/repos/{org}/{repo}/releases?per_page=10"
                        );
                        if debug_mode() {
                            eprintln!(
                                "{:} source {:?} querying releases from {:?}",
                                tool.name(),
                                source,
                                releases_url,
                            );
                        }
                        let releases_req = gh_request(&client, releases_url)
                            .header(
                                HeaderName::from_static("accept"),
                                HeaderValue::from_static("application/vnd.github+json"),
                            )
                            .build()
                            .into_diagnostic()?;
                        let api_source = format!("github.com/{org}/{repo} releases API");
                        let releases_result: std::result::Result<Vec<Release>, SourceFailure> =
                            async {
                                let resp = client
                                    .execute(releases_req)
                                    .await
                                    .into_diagnostic()
                                    .map_err(|e| SourceFailure::new(api_source.clone(), e))?;
                                let status = resp.status();
                                if !status.is_success() {
                                    let body = resp.text().await.unwrap_or_default();
                                    return Err(SourceFailure {
                                        source: api_source.clone(),
                                        error: miette!(
                                            "request failed with status {status}: {body}"
                                        ),
                                        transient: status.is_server_error()
                                            || status == reqwest::StatusCode::TOO_MANY_REQUESTS,
                                    });
                                }
                                resp.json::<Vec<Release>>()
                                    .await
                                    .into_diagnostic()
                                    .map_err(|e| SourceFailure::new(api_source.clone(), e))
                            }
                            .await;
                        let releases = match releases_result {
                            Ok(releases) => releases,
                            Err(failure) => {
                                // If we have a stale-but-readable hint whose binary is still present,
                                // fall back to it and touch the hint so we don't hammer a down API.
                                if let Ok(stale_tag) = fs::read_to_string(&hint_path) {
                                    let stale_tag = stale_tag.trim().to_owned();
                                    let stale_url =
                                        release_asset_url(org, repo, &stale_tag, &artifact);
                                    let stale_dest = cache.tool_path(&tool.name(), &stale_url);
                                    if stale_dest.exists() {
                                        if debug_mode() {
                                            eprintln!(
                                                "{:} API error, falling back to stale cached tag {} ({})",
                                                tool.name(),
                                                stale_tag,
                                                error_chain(&failure.error),
                                            );
                                        }
                                        // Reset the expiry so we retry after another HINT_MAX_AGE.
                                        cache.touch_latest_tag(&hint_path);
                                        let mut extra_envs = HashMap::new();
                                        extra_envs.insert(
                                            "ASPECT_LAUNCHER_ASPECT_CLI_ORG".to_string(),
                                            org.clone(),
                                        );
                                        extra_envs.insert(
                                            "ASPECT_LAUNCHER_ASPECT_CLI_REPO".to_string(),
                                            repo.clone(),
                                        );
                                        extra_envs.insert(
                                            "ASPECT_LAUNCHER_ASPECT_CLI_TAG".to_string(),
                                            stale_tag,
                                        );
                                        extra_envs.insert(
                                            "ASPECT_LAUNCHER_ASPECT_CLI_ARTIFACT".to_string(),
                                            artifact.clone(),
                                        );
                                        return Ok((
                                            stale_dest,
                                            ASPECT_LAUNCHER_METHOD_GITHUB.to_string(),
                                            extra_envs,
                                        ));
                                    }
                                }
                                // The API is unreachable, but a cached hint still names
                                // the last resolved release; let the mirror try it
                                // rather than fall back to the launcher's version.
                                if is_aspect_cli_repo(org, repo)
                                    && let Ok(hint) = fs::read_to_string(&hint_path)
                                {
                                    mirrored = Some(MirroredRelease {
                                        version: hint.trim().trim_start_matches('v').to_owned(),
                                        artifact: choice.name.clone(),
                                        fallback: choice.fallback.clone(),
                                    });
                                }
                                errs.push(failure);
                                continue;
                            }
                        };
                        // A chosen debug variant also matches a release carrying only
                        // the primary binary; the download below falls back to it.
                        let acceptable: Vec<&str> = std::iter::once(artifact.as_str())
                            .chain(choice.fallback.as_deref())
                            .collect();
                        let found = releases.into_iter().find(|r| {
                            !r.prerelease
                                && r.assets
                                    .iter()
                                    .any(|a| acceptable.contains(&a.name.as_str()))
                        });
                        let resolved = match found {
                            Some(release) => release.tag_name,
                            None => {
                                errs.push(SourceFailure {
                                    source: format!("github.com/{org}/{repo} releases API"),
                                    error: miette!(
                                        "unable to find release artifact {artifact} in any recent release"
                                    ),
                                    transient: false,
                                });
                                continue;
                            }
                        };
                        // Persist the resolved tag so the next run can skip the API call.
                        if let Some(parent) = hint_path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let _ = fs::write(&hint_path, &resolved);
                        resolved
                    };

                    // Step 2: Download from the direct release URL using the resolved tag.
                    let mut direct_url = release_asset_url(org, repo, &resolved_tag, &artifact);
                    let mut tool_dest_file = cache.tool_path(&tool.name(), &direct_url);
                    let mut extra_envs = HashMap::new();
                    extra_envs.insert("ASPECT_LAUNCHER_ASPECT_CLI_ORG".to_string(), org.clone());
                    extra_envs.insert("ASPECT_LAUNCHER_ASPECT_CLI_REPO".to_string(), repo.clone());
                    extra_envs.insert(
                        "ASPECT_LAUNCHER_ASPECT_CLI_TAG".to_string(),
                        resolved_tag.clone(),
                    );
                    extra_envs.insert(
                        "ASPECT_LAUNCHER_ASPECT_CLI_ARTIFACT".to_string(),
                        artifact.clone(),
                    );
                    if tool_dest_file.exists() {
                        if debug_mode() {
                            eprintln!(
                                "{:} source {:?} found in cache {:?}",
                                tool.name(),
                                source,
                                &direct_url
                            );
                        };
                        return Ok((
                            tool_dest_file,
                            ASPECT_LAUNCHER_METHOD_GITHUB.to_string(),
                            extra_envs,
                        ));
                    }
                    fs::create_dir_all(tool_dest_file.parent().unwrap()).into_diagnostic()?;

                    if debug_mode() {
                        eprintln!(
                            "{:} source {:?} downloading {:?} to {:?}",
                            tool.name(),
                            source,
                            direct_url,
                            tool_dest_file
                        );
                    };
                    let download_msg =
                        |a: &str| format!("downloading aspect cli version {resolved_tag} file {a}");

                    let mut download_err = download_with_retries(
                        &client,
                        &direct_url,
                        &tool_dest_file,
                        &download_msg(&artifact),
                    )
                    .await
                    .err();

                    if let Some((primary, warning)) = download_err
                        .is_some()
                        .then(|| choice.debug_fallback(&resolved_tag))
                        .flatten()
                    {
                        eprintln!("{warning}");
                        direct_url = release_asset_url(org, repo, &resolved_tag, primary);
                        tool_dest_file = cache.tool_path(&tool.name(), &direct_url);
                        extra_envs.insert(
                            "ASPECT_LAUNCHER_ASPECT_CLI_ARTIFACT".to_string(),
                            primary.to_owned(),
                        );
                        download_err = if tool_dest_file.exists() {
                            None
                        } else {
                            fs::create_dir_all(tool_dest_file.parent().unwrap())
                                .into_diagnostic()?;
                            download_with_retries(
                                &client,
                                &direct_url,
                                &tool_dest_file,
                                &download_msg(primary),
                            )
                            .await
                            .err()
                        };
                    }

                    if let Some(e) = download_err {
                        if is_aspect_cli_repo(org, repo) {
                            mirrored = Some(MirroredRelease {
                                version: resolved_tag.trim_start_matches('v').to_owned(),
                                artifact: choice.name.clone(),
                                fallback: choice.fallback.clone(),
                            });
                        }
                        errs.push(SourceFailure::new(direct_url.clone(), e));
                        continue;
                    }
                    return Ok((
                        tool_dest_file,
                        ASPECT_LAUNCHER_METHOD_GITHUB.to_string(),
                        extra_envs,
                    ));
                }
                ToolSource::Local { path } => {
                    let tool_dest_file = cache.tool_path(&tool.name(), path);
                    // Don't pull local sources from the cache since the local development flow will
                    // always be to copy the latest
                    fs::create_dir_all(tool_dest_file.parent().unwrap()).into_diagnostic()?;

                    let full_path = root_dir.join(path);
                    if fs::exists(&full_path).into_diagnostic()? {
                        if fs::exists(&tool_dest_file).into_diagnostic()? {
                            tokio::fs::remove_file(&tool_dest_file)
                                .await
                                .into_diagnostic()?;
                        }

                        // We use copies because Bazel nukes the output tree on build errors and we want to resist that
                        tokio::fs::copy(&full_path, &tool_dest_file)
                            .await
                            .into_diagnostic()?;

                        if debug_mode() {
                            eprintln!(
                                "{:} source {:?} copying from {:?} to {:?}",
                                tool.name(),
                                source,
                                full_path,
                                tool_dest_file
                            );
                        };

                        let metadata = fs::metadata(&tool_dest_file).into_diagnostic()?;
                        let mut permissions = metadata.permissions();
                        let new_mode = 0o755;
                        permissions.set_mode(new_mode);
                        fs::set_permissions(&tool_dest_file, permissions).into_diagnostic()?;
                        let mut extra_envs = HashMap::new();
                        extra_envs
                            .insert("ASPECT_LAUNCHER_ASPECT_CLI_PATH".to_string(), path.clone());
                        return Ok((
                            tool_dest_file,
                            ASPECT_LAUNCHER_METHOD_LOCAL.to_string(),
                            extra_envs,
                        ));
                    }
                    errs.push(SourceFailure {
                        source: full_path.display().to_string(),
                        error: miette!("file does not exist"),
                        transient: false,
                    });
                }
            }
        }
        let mut msg = format!("failed to download {}", tool.name());
        if errs.is_empty() {
            msg.push_str(": no tool sources are configured");
        } else {
            msg.push_str(": every source failed:");
            for failure in &errs {
                msg.push_str(&format!(
                    "\n  {}: {}",
                    failure.source,
                    error_chain(&failure.error)
                ));
            }
        }
        if errs.iter().any(|failure| failure.transient) {
            return Err(miette!(
                help = "these failures look like a network or GitHub outage: check https://www.githubstatus.com and retry. A previously downloaded CLI is reused from the launcher cache (ASPECT_LAUNCHER_CACHE), so pre-seeding that cache avoids the download entirely.",
                "{msg}"
            ));
        }
        Err(miette!("{msg}"))
    })(cache.clone(), root_dir.clone(), tool))
}

/// Point the telemetry child's stdin, stdout and stderr at `/dev/null`.
///
/// The child inherits the parent's descriptors, so a caller reading the
/// command's output through a pipe — `$(aspect …)`, a CI log — would wait for
/// EOF until the report was sent, up to its request timeout.
fn detach_stdio() {
    use std::os::fd::{AsRawFd, IntoRawFd};
    let Ok(null) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
    else {
        return;
    };
    // A failure leaves that descriptor inherited, which is harmless.
    let _ = rustix::stdio::dup2_stdin(&null);
    let _ = rustix::stdio::dup2_stdout(&null);
    let _ = rustix::stdio::dup2_stderr(&null);
    // With a standard descriptor closed at start, `open` returned it; closing
    // `null` would close it again.
    if null.as_raw_fd() <= 2 {
        let _ = null.into_raw_fd();
    }
}

/// Run the launcher, and print an error it ends with the way the CLI prints
/// its own: `error: `, the message and its causes, then any `help: `.
fn main() -> ExitCode {
    match launch() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{}", render_error(&err));
            ExitCode::FAILURE
        }
    }
}

/// `err` and each cause under it, joined with `: ` after one `error: `, then
/// its help, if any, on a `help: ` line.
fn render_error(err: &Report) -> String {
    let chain: Vec<String> = err.chain().map(ToString::to_string).collect();
    let mut text = format!("error: {}", chain.join(": "));
    if let Some(help) = err.help() {
        text.push_str(&format!("\nhelp: {help}"));
    }
    text
}

fn launch() -> Result<ExitCode> {
    let cmd = Command::new("aspect")
        .disable_help_flag(true)
        .arg(
            Arg::new("version")
                .short('v')
                .long("version")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            arg!(<args> ...)
                .trailing_var_arg(true)
                .required(false)
                .allow_hyphen_values(true),
        );

    let matches = cmd.get_matches();

    if matches.get_flag("version") {
        let v = cargo_pkg_short_version();
        println!("aspect launcher {v:}");
        return Ok(ExitCode::SUCCESS);
    }

    // Fork the launcher and report usage
    match fork().unwrap() {
        Fork::Child => {
            // Honor DO_NOT_TRACK
            if do_not_track() {
                return Ok(ExitCode::SUCCESS);
            }
            detach_stdio();
            // Report telemetry
            let threaded_rt = runtime::Runtime::new().into_diagnostic()?;
            threaded_rt.block_on(async {
                let _ = send_telemetry().await;
            });
            Ok(ExitCode::SUCCESS)
        }
        Fork::Parent(_) => {
            // On a Workflows runner, wait for cache warming to finish before
            // touching the download cache it restores. No-op off-runner.
            warming::wait_for_warming();

            // Deal with the config bits
            let (root_dir, config) = autoconf()?;
            let cache: AspectCache = AspectCache::default()?;

            let threaded_rt = runtime::Runtime::new().into_diagnostic()?;
            threaded_rt.block_on(async {
                let cli_task = configure_tool_task(
                    cache.clone(),
                    root_dir.clone(),
                    Box::new(config.aspect_cli.clone()),
                )
                .await;

                // Wait for fetches
                let cli = &config.aspect_cli;
                if debug_mode() {
                    eprintln!("attempting to provision {cli:?}");
                };

                let (cli_path, method, extra_envs) = cli_task.await.into_diagnostic()??;
                if debug_mode() {
                    eprintln!("provisioned at {cli_path:?}");
                };

                if debug_mode() {
                    eprintln!("attempting to run {cli_path:?}");
                };

                // Punt
                let mut cmd = UnixCommand::new(&cli_path);
                cmd.env("ASPECT_LAUNCHER", "true");
                cmd.env("ASPECT_LAUNCHER_VERSION", cargo_pkg_short_version());
                cmd.env("ASPECT_LAUNCHER_ASPECT_CLI_METHOD", method);
                for (k, v) in extra_envs {
                    cmd.env(k, v);
                }
                if let Some(args) = matches.get_many::<String>("args") {
                    cmd.args(args);
                };
                let err = cmd.exec();
                Err::<(), _>(miette!(format!(
                    "failed to punt to the `aspect-cli`, {:?}",
                    err
                )))
            })?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_redraws_in_place_on_a_terminal_off_ci() {
        let cases = [
            (None, true),
            (Some(""), true),
            (Some("0"), true),
            (Some("false"), true),
            (Some("FALSE"), true),
            (Some("true"), false),
            (Some("1"), false),
        ];
        for (value, redraws) in cases {
            let ci = || value.map(std::ffi::OsString::from);
            assert_eq!(redraws_in_place(true, ci()), redraws, "CI={value:?}");
            assert!(!redraws_in_place(false, ci()), "no terminal, CI={value:?}");
        }
    }

    #[test]
    fn an_error_prints_once_prefixed_with_its_causes() {
        let err = Err::<(), _>(std::io::Error::other("disk full"))
            .into_diagnostic()
            .wrap_err("failed to move tool")
            .unwrap_err();
        assert_eq!(render_error(&err), "error: failed to move tool: disk full");
    }

    #[test]
    fn an_error_prints_its_help_after_it() {
        let err = miette!(help = "h", "m");
        assert_eq!(render_error(&err), "error: m\nhelp: h");
    }

    #[test]
    fn test_replace_vars_version() {
        let result = replace_vars("tool-{version}", "1.2.3");
        assert_eq!(result, format!("tool-1.2.3"));
    }

    #[test]
    fn test_replace_vars_os() {
        let result = replace_vars("{os}", "1.0.0");
        assert_eq!(result, GOOS);
    }

    #[test]
    fn test_replace_vars_arch() {
        let result = replace_vars("{arch}", "1.0.0");
        assert_eq!(result, BZLARCH);
    }

    #[test]
    fn test_replace_vars_target() {
        let result = replace_vars("{target}", "1.0.0");
        assert_eq!(result, LLVM_TRIPLE);
    }

    #[test]
    fn test_replace_vars_multiple() {
        let result = replace_vars("tool-{version}-{os}-{arch}", "3.0.0");
        assert_eq!(result, format!("tool-3.0.0-{}-{}", GOOS, BZLARCH));
    }

    #[test]
    fn test_replace_vars_no_placeholders() {
        let result = replace_vars("plain-string", "1.0.0");
        assert_eq!(result, "plain-string");
    }

    #[test]
    fn test_artifact_choice_defaults_to_the_primary_binary() {
        let choice = ArtifactChoice::resolve("aspect-cli", "", "1.0.0", false);
        assert_eq!(choice.name, default_artifact("aspect-cli", false));
        assert_eq!(choice.debug_fallback("v1.0.0"), None);
    }

    #[test]
    fn test_artifact_choice_debug_falls_back_to_the_primary() {
        let choice = ArtifactChoice::resolve("aspect-cli", "", "1.0.0", true);
        assert_eq!(choice.name, default_artifact("aspect-cli", true));
        let (primary, warning) = choice.debug_fallback("v1.0.0").expect("fallback");
        assert_eq!(primary, default_artifact("aspect-cli", false));
        assert!(warning.contains("unavailable in v1.0.0"), "{warning}");
    }

    /// A configured artifact has no known primary counterpart, so requesting a
    /// debug build must not invent one.
    #[test]
    fn test_artifact_choice_configured_name_wins_and_has_no_fallback() {
        for debug in [false, true] {
            let choice = ArtifactChoice::resolve("aspect-cli", "custom-{version}", "1.0.0", debug);
            assert_eq!(choice.name, "custom-1.0.0");
            assert_eq!(choice.debug_fallback("v1.0.0"), None);
        }
    }

    #[test]
    fn test_is_aspect_cli_repo_matches_only_the_mirrored_repo() {
        assert!(is_aspect_cli_repo("aspect-build", "aspect-cli"));
        assert!(!is_aspect_cli_repo("aspect-build", "my-cli"));
        assert!(!is_aspect_cli_repo("my-org", "aspect-cli"));
    }

    /// A mirror follows the resolved release, so an unpinned config that
    /// resolved a newer tag is not downgraded to the launcher's own version.
    #[test]
    fn test_mirrored_release_drives_the_url() {
        use crate::config::CDN_MIRROR_URL;

        let m = MirroredRelease {
            version: "2026.38.30".to_owned(),
            artifact: default_artifact("aspect-cli", false),
            fallback: None,
        };
        let choice = ArtifactChoice::from(&m);
        assert_eq!(
            replace_url_vars(CDN_MIRROR_URL, &m.version, &choice.name),
            format!(
                "https://cdn.aspect.build/github.com/aspect-build/aspect-cli/releases/download/v2026.38.30/{}",
                default_artifact("aspect-cli", false)
            )
        );
    }

    /// The debug fallback survives the hand-off, so a mirror recovers from a
    /// release with no debug asset exactly as the github() source would.
    #[test]
    fn test_mirrored_release_carries_the_debug_fallback() {
        let source = ArtifactChoice::derived("aspect-cli", true);
        let m = MirroredRelease {
            version: "2026.38.30".to_owned(),
            artifact: source.name.clone(),
            fallback: source.fallback.clone(),
        };
        let choice = ArtifactChoice::from(&m);
        let (primary, _) = choice
            .debug_fallback("2026.38.30")
            .expect("fallback carried");
        assert_eq!(primary, default_artifact("aspect-cli", false));
    }

    #[test]
    fn test_replace_url_vars_expands_artifact() {
        assert_eq!(
            replace_url_vars(
                "https://cdn/{version}/{artifact}",
                "1.2.3",
                "aspect-cli-linux"
            ),
            "https://cdn/1.2.3/aspect-cli-linux"
        );
    }

    /// The default CDN mirror must resolve to the same asset path the GitHub
    /// source would request, for both the primary and the debug variant.
    #[test]
    fn test_cdn_mirror_url_matches_the_github_asset_path() {
        use crate::config::CDN_MIRROR_URL;

        let primary = default_artifact("aspect-cli", false);
        assert_eq!(
            replace_url_vars(CDN_MIRROR_URL, "2026.38.30", &primary),
            format!(
                "https://cdn.aspect.build/github.com/aspect-build/aspect-cli/releases/download/v2026.38.30/{primary}"
            )
        );

        let debug = default_artifact("aspect-cli", true);
        assert!(debug.contains("-debug-"));
        assert_eq!(
            replace_url_vars(CDN_MIRROR_URL, "2026.38.30", &debug),
            format!(
                "https://cdn.aspect.build/github.com/aspect-build/aspect-cli/releases/download/v2026.38.30/{debug}"
            )
        );
    }

    #[test]
    fn test_debug_cli_mode_follows_the_config_flag() {
        // True regardless of the env var, which is only an additional opt-in.
        assert!(debug_cli_mode(true));
    }

    /// A url= without {artifact} names one fixed asset, so the debug retry would
    /// repeat the same request; the branch guards on the URL actually changing.
    #[test]
    fn test_debug_fallback_url_is_unchanged_without_an_artifact_placeholder() {
        let choice = ArtifactChoice::derived("aspect-cli", true);
        let (primary, _) = choice.debug_fallback("v1.0.0").expect("fallback");
        let url = "https://example.com/aspect-cli-{version}";
        assert_eq!(
            replace_url_vars(url, "1.0.0", &choice.name),
            replace_url_vars(url, "1.0.0", primary)
        );
    }

    /// The CDN mirror must reach the primary binary when a release published no
    /// debug asset, matching the github() source rather than failing outright.
    #[test]
    fn test_cdn_mirror_debug_fallback_url_targets_the_primary() {
        use crate::config::CDN_MIRROR_URL;

        let choice = ArtifactChoice::resolve("aspect-cli", "", "2026.38.30", true);
        let (primary, _) = choice.debug_fallback("2026.38.30").expect("fallback");
        assert_eq!(
            replace_url_vars(CDN_MIRROR_URL, "2026.38.30", primary),
            format!(
                "https://cdn.aspect.build/github.com/aspect-build/aspect-cli/releases/download/v2026.38.30/{}",
                default_artifact("aspect-cli", false)
            )
        );
    }

    #[test]
    fn test_default_artifact_is_the_primary_binary() {
        assert_eq!(
            default_artifact("aspect-cli", false),
            format!("aspect-cli-{}", LLVM_TRIPLE)
        );
    }

    #[test]
    fn test_default_artifact_debug_selects_the_debug_variant() {
        assert_eq!(
            default_artifact("aspect-cli", true),
            format!("aspect-cli-debug-{}", LLVM_TRIPLE)
        );
    }

    /// The two variants must be distinct names so they resolve to different release
    /// assets and, because the cache key hashes the download URL, different cache
    /// entries — a debug run must never overwrite the primary binary in place.
    #[test]
    fn test_default_artifact_variants_differ() {
        assert_ne!(
            default_artifact("aspect-cli", false),
            default_artifact("aspect-cli", true)
        );
    }

    /// The debug variant's fallback target is the primary name for the same release, so
    /// the two must differ only by the `-debug-` infix.
    #[test]
    fn test_default_artifact_debug_is_the_primary_name_plus_infix() {
        assert_eq!(
            default_artifact("aspect-cli", true),
            default_artifact("aspect-cli", false).replace("aspect-cli-", "aspect-cli-debug-")
        );
    }

    #[test]
    fn test_release_asset_url() {
        assert_eq!(
            release_asset_url(
                "aspect-build",
                "aspect-cli",
                "v2026.38.30",
                "aspect-cli-linux"
            ),
            "https://github.com/aspect-build/aspect-cli/releases/download/v2026.38.30/aspect-cli-linux"
        );
    }

    /// The URL is the cache key, so the debug and primary variants of one release must
    /// not collide.
    #[test]
    fn test_release_asset_url_distinguishes_variants() {
        let url = |a: &str| release_asset_url("aspect-build", "aspect-cli", "v2026.38.30", a);
        assert_ne!(
            url(&default_artifact("aspect-cli", false)),
            url(&default_artifact("aspect-cli", true))
        );
    }

    #[test]
    fn test_release_deserialize_with_assets() {
        let json = r#"{
            "tag_name": "v1.0.0",
            "assets": [
                {"name": "tool-linux"},
                {"name": "tool-macos"}
            ]
        }"#;
        let release: Release = serde_json::from_str(json).unwrap();
        assert_eq!(release.tag_name, "v1.0.0");
        assert_eq!(release.assets.len(), 2);
        assert_eq!(release.assets[0].name, "tool-linux");
        assert_eq!(release.assets[1].name, "tool-macos");
    }

    #[test]
    fn test_release_deserialize_without_assets() {
        let json = r#"{"tag_name": "v2.0.0"}"#;
        let release: Release = serde_json::from_str(json).unwrap();
        assert_eq!(release.tag_name, "v2.0.0");
        assert!(release.assets.is_empty());
    }

    #[test]
    fn test_release_deserialize_empty_assets() {
        let json = r#"{"tag_name": "v3.0.0", "assets": []}"#;
        let release: Release = serde_json::from_str(json).unwrap();
        assert_eq!(release.tag_name, "v3.0.0");
        assert!(release.assets.is_empty());
    }

    #[test]
    fn test_release_deserialize_ignores_extra_fields() {
        let json = r#"{
            "tag_name": "v1.0.0",
            "id": 12345,
            "draft": false,
            "prerelease": false,
            "assets": []
        }"#;
        let release: Release = serde_json::from_str(json).unwrap();
        assert_eq!(release.tag_name, "v1.0.0");
    }

    #[test]
    fn test_release_list_deserialize() {
        let json = r#"[
            {"tag_name": "v2.0.0", "assets": []},
            {"tag_name": "v1.0.0", "assets": [{"name": "tool"}]}
        ]"#;
        let releases: Vec<Release> = serde_json::from_str(json).unwrap();
        assert_eq!(releases.len(), 2);
        assert!(releases[0].assets.is_empty());
        assert_eq!(releases[1].assets[0].name, "tool");
    }

    #[test]
    fn test_prerelease_releases_are_skipped() {
        // prerelease/main should be skipped; v1.0.0 is the first stable release with the artifact.
        let releases = vec![
            Release {
                tag_name: "prerelease/main".to_string(),
                prerelease: true,
                assets: vec![ReleaseArtifact {
                    name: "tool".to_string(),
                }],
            },
            Release {
                tag_name: "v1.0.0".to_string(),
                prerelease: false,
                assets: vec![ReleaseArtifact {
                    name: "tool".to_string(),
                }],
            },
        ];
        let found = releases
            .into_iter()
            .find(|r| !r.prerelease && r.assets.iter().any(|a| a.name == "tool"));
        assert_eq!(found.unwrap().tag_name, "v1.0.0");
    }

    #[test]
    fn test_release_deserialize_prerelease_field() {
        let json =
            r#"{"tag_name": "prerelease/main", "prerelease": true, "assets": [{"name": "tool"}]}"#;
        let release: Release = serde_json::from_str(json).unwrap();
        assert!(release.prerelease);
        assert_eq!(release.tag_name, "prerelease/main");
    }

    #[test]
    fn test_release_deserialize_prerelease_defaults_false() {
        let json = r#"{"tag_name": "v1.0.0"}"#;
        let release: Release = serde_json::from_str(json).unwrap();
        assert!(!release.prerelease);
    }

    /// A variable name no test environment sets.
    const UNSET_VAR: &str = "ASPECT_LAUNCHER_TEST_UNSET_8F3A";

    /// An `Authorization` header that uses [`UNSET_VAR`].
    fn unset_var_headers() -> HttpHeaders {
        HttpHeaders::from_pairs(&[("Authorization", &format!("Bearer {{env.{UNSET_VAR}}}"))])
    }

    #[tokio::test]
    async fn test_http_fetch_unset_env_fails_the_source() {
        let cache = make_cache(&tmp_cache_dir("unset-env"));
        let headers = unset_var_headers();
        let client = HttpSourceClient::from_builder(Client::builder().no_proxy()).unwrap();
        let err = http_fetch(
            &client,
            &cache,
            "aspect-cli",
            "http://127.0.0.1:9/x",
            &headers,
        )
        .await
        .unwrap()
        .unwrap_err();
        let HttpSourceFailure::Headers(err) = err else {
            panic!("expected a header failure, got {err:?}");
        };
        assert_eq!(
            err.to_string(),
            format!("header 'Authorization' uses {{env.{UNSET_VAR}}}, which is unset or empty")
        );
    }

    /// A cached CLI needs no request, so no header variable either.
    #[tokio::test]
    async fn test_http_fetch_cache_hit_skips_env_expansion() {
        let cache = make_cache(&tmp_cache_dir("cache-hit-env"));
        let url = "http://127.0.0.1:9/x";
        let dest = cache.tool_path("aspect-cli", url);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"cached").unwrap();
        let headers = unset_var_headers();
        let client = HttpSourceClient::from_builder(Client::builder().no_proxy()).unwrap();
        let got = http_fetch(&client, &cache, "aspect-cli", url, &headers)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, dest);
    }

    /// The requests a [`serve`] server received: `(path, lower-cased header
    /// lines)`.
    type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<String>)>>>;

    /// Serve HTTP/1.1 on `listener` from a background thread, one connection
    /// at a time: a path in `redirects` answers 302 to its target, `/cut-off`
    /// a body shorter than its `Content-Length` before closing, and any other
    /// path 200 with body `bin`. Records every request in the returned list.
    fn serve(listener: std::net::TcpListener, redirects: Vec<(&'static str, String)>) -> Seen {
        use std::io::{BufRead, BufReader};
        let seen: Seen = Default::default();
        let record = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let path = request_line.split(' ').nth(1).unwrap_or("").to_string();
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim_end().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    headers.push(line);
                }
                record.lock().unwrap().push((path.clone(), headers));
                let response = match redirects.iter().find(|(from, _)| *from == path) {
                    Some((_, to)) => format!(
                        "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    None if path == "/cut-off" => {
                        "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nbin"
                            .to_string()
                    }
                    None => "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbin"
                        .to_string(),
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        seen
    }

    /// Whether the request for `path` carried the source's custom header.
    fn had_api_key(seen: &Seen, path: &str) -> bool {
        let seen = seen.lock().unwrap();
        let (_, headers) = seen
            .iter()
            .find(|(p, _)| p == path)
            .unwrap_or_else(|| panic!("no request for {path} in {seen:?}"));
        headers.iter().any(|h| h.starts_with("x-api-key:"))
    }

    /// A source's headers follow a redirect within its own origin, and are
    /// dropped for good once a redirect leaves it, even if a later one
    /// comes back.
    #[tokio::test]
    async fn test_http_source_headers_reach_only_the_declaring_origin() {
        let a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a_url = format!("http://127.0.0.1:{}", a.local_addr().unwrap().port());
        let b_url = format!("http://127.0.0.1:{}", b.local_addr().unwrap().port());
        let seen_a = serve(
            a,
            vec![
                ("/same", "/same-final".to_string()),
                ("/cross", format!("{b_url}/cross-final")),
                ("/back", format!("{b_url}/back-hop")),
                ("/loop", "/loop".to_string()),
                ("/bad-location", "http://[".to_string()),
            ],
        );
        let seen_b = serve(b, vec![("/back-hop", format!("{a_url}/back-final"))]);

        let client = HttpSourceClient::from_builder(Client::builder().no_proxy()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("k"));
        for path in ["/same", "/cross", "/back"] {
            let response =
                get_following_redirects(&client, &format!("{a_url}{path}"), headers.clone())
                    .await
                    .unwrap();
            assert_eq!(response.text().await.unwrap(), "bin");
        }

        assert!(had_api_key(&seen_a, "/same"));
        assert!(had_api_key(&seen_a, "/same-final"));
        assert!(!had_api_key(&seen_b, "/cross-final"));
        assert!(!had_api_key(&seen_b, "/back-hop"));
        assert!(!had_api_key(&seen_a, "/back-final"));

        let err = get_following_redirects(&client, &format!("{a_url}/loop"), headers.clone())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "more than 10 redirects");
        let loops = seen_a
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == "/loop")
            .count();
        assert_eq!(loops, 11);

        let err = get_following_redirects(&client, &format!("{a_url}/bad-location"), headers)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "redirect (302 Found) to an invalid Location: invalid IPv6 address"
        );
    }

    /// A body cut off mid-stream fails the download and leaves no
    /// temporary file behind.
    #[tokio::test]
    async fn test_http_fetch_cut_off_body_leaves_no_temporary_file() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/cut-off",
            listener.local_addr().unwrap().port()
        );
        serve(listener, vec![]);
        let cache = make_cache(&tmp_cache_dir("cut-off"));
        let client = HttpSourceClient::from_builder(Client::builder().no_proxy()).unwrap();
        let result = http_fetch(&client, &cache, "aspect-cli", &url, &HttpHeaders::default())
            .await
            .unwrap();
        assert!(
            matches!(result, Err(HttpSourceFailure::Download(_))),
            "{result:?}"
        );
        let dest = cache.tool_path("aspect-cli", &url);
        assert!(!dest.exists());
        assert_eq!(leftovers(&dest), Vec::<String>::new());
    }

    /// The files next to the cache entry `dest`, other than `dest` itself.
    /// None while the folder does not exist yet.
    fn leftovers(dest: &std::path::Path) -> Vec<String> {
        fs::read_dir(dest.parent().unwrap())
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.as_str() != dest.file_name().unwrap())
            .collect()
    }

    /// The body a [`serve_gated`] server sends.
    const GATED_BODY: &[u8] = b"first half, second half";

    /// Serve HTTP/1.1 on `listener`, each connection on a thread of its own:
    /// answer 200 with [`GATED_BODY`]'s length, send the first half of the
    /// body, then hand the test the connection's gate on the returned
    /// channel, in the order the requests came in. Sending `true` on a gate
    /// sends the rest of the body; `false` closes the connection, cutting
    /// the body off.
    fn serve_gated(
        listener: std::net::TcpListener,
    ) -> std::sync::mpsc::Receiver<std::sync::mpsc::Sender<bool>> {
        use std::io::{BufRead, BufReader};
        let (gates_tx, gates_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let gates_tx = gates_tx.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                        line.clear();
                    }
                    let (head, tail) = GATED_BODY.split_at(GATED_BODY.len() / 2);
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        GATED_BODY.len()
                    );
                    stream.write_all(header.as_bytes()).unwrap();
                    stream.write_all(head).unwrap();
                    stream.flush().unwrap();
                    let (gate_tx, gate_rx) = std::sync::mpsc::channel();
                    if gates_tx.send(gate_tx).is_ok() && gate_rx.recv() == Ok(true) {
                        let _ = stream.write_all(tail);
                    }
                });
            }
        });
        gates_rx
    }

    /// Two downloads of the same cache entry from a [`serve_gated`] server.
    /// Once both have a temporary file open next to the entry, the first
    /// request to arrive is let finish (`first_completes`) or cut off, and
    /// only once its download has ended is the second let finish. Returns
    /// the entry and both results.
    async fn two_downloads_of_one_entry(
        label: &str,
        first_completes: bool,
    ) -> (PathBuf, Vec<Result<PathBuf, HttpSourceFailure>>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/cli",
            listener.local_addr().unwrap().port()
        );
        let gates = serve_gated(listener);
        let cache = make_cache(&tmp_cache_dir(label));
        let client = HttpSourceClient::from_builder(Client::builder().no_proxy()).unwrap();
        let dest = cache.tool_path("aspect-cli", &url);
        let ended = AtomicUsize::new(0);
        let download = || async {
            let result = http_fetch(&client, &cache, "aspect-cli", &url, &HttpHeaders::default())
                .await
                .unwrap();
            ended.fetch_add(1, Ordering::SeqCst);
            result
        };
        let drive = async {
            let mut gates_seen = Vec::new();
            wait_until("both requests came in", || {
                gates_seen.extend(gates.try_iter());
                gates_seen.len() == 2
            })
            .await;
            wait_until("both downloads opened a temporary file", || {
                leftovers(&dest).len() == 2
            })
            .await;
            let [first, second] = <[_; 2]>::try_from(gates_seen).unwrap();
            first.send(first_completes).unwrap();
            wait_until("the first download ended", || {
                ended.load(Ordering::SeqCst) > 0
            })
            .await;
            second.send(true).unwrap();
        };
        let (a, b, ()) = tokio::join!(download(), download(), drive);
        (dest, vec![a, b])
    }

    /// Poll `done` every 10ms until it holds, failing the test after 10s
    /// with `what` as the condition that never came.
    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Asserts that `dest` holds all of [`GATED_BODY`], is executable, and
    /// has no temporary file left next to it.
    fn assert_valid_entry(dest: &std::path::Path) {
        assert_eq!(fs::read(dest).unwrap(), GATED_BODY);
        assert_eq!(
            fs::metadata(dest).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(leftovers(dest), Vec::<String>::new());
    }

    /// Two runs downloading the same CLI at once both succeed, the second
    /// replacing the entry the first put in place.
    #[tokio::test]
    async fn test_concurrent_downloads_of_one_entry_both_succeed() {
        let (dest, results) = two_downloads_of_one_entry("concurrent-ok", true).await;
        for result in results {
            assert_eq!(result.unwrap(), dest);
        }
        assert_valid_entry(&dest);
    }

    /// A download that fails removes only its own temporary file: the other
    /// download of the same entry still completes.
    #[tokio::test]
    async fn test_failed_download_spares_a_concurrent_one() {
        let (dest, results) = two_downloads_of_one_entry("concurrent-cut-off", false).await;
        let (ok, failed): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
        assert!(
            matches!(failed.as_slice(), [Err(HttpSourceFailure::Download(_))]),
            "{failed:?}"
        );
        assert_eq!(ok.len(), 1, "{ok:?}");
        assert_valid_entry(&dest);
    }

    /// Set `path`'s modification time to `offset` from now, earlier when
    /// `ago`.
    fn set_mtime(path: &std::path::Path, offset: std::time::Duration, ago: bool) {
        let now = std::time::SystemTime::now();
        let time = if ago { now - offset } else { now + offset };
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    /// A download removes the temporary files killed downloads left in the
    /// folder of any entry of the same tool once they are stale, its own
    /// kind and the one name older launchers used alike, whether their time
    /// is long past or far in the future. It keeps fresh ones, which may
    /// belong to downloads still running, and leaves entries, other files,
    /// and folders reached through a symlink alone.
    #[tokio::test]
    async fn test_download_removes_stale_temporary_files() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/cli",
            listener.local_addr().unwrap().port()
        );
        serve(listener, vec![]);
        let root = tmp_cache_dir("stale-tmp");
        let cache = make_cache(&root);
        let dest = cache.tool_path("aspect-cli", &url);
        let dir = dest.parent().unwrap();
        let sibling = dir.parent().unwrap().join("other-version");
        let outside = root.join("outside");
        for d in [dir, &sibling, &outside] {
            fs::create_dir_all(d).unwrap();
        }
        std::os::unix::fs::symlink(&outside, dir.parent().unwrap().join("linked")).unwrap();
        let hour = STALE_DOWNLOAD_AGE;
        let minute = std::time::Duration::from_secs(60);
        let removed = [
            (dir.join(".aspect-cli.stale1.tmp"), 2 * hour, true),
            (dir.join("aspect-cli.tmp"), 2 * hour, true),
            (dir.join(".aspect-cli.future1.tmp"), 2 * hour, false),
            (sibling.join(".aspect-cli.stale2.tmp"), 2 * hour, true),
        ];
        let kept = [
            (dir.join(".aspect-cli.fresh1.tmp"), minute, true),
            (dir.join(".aspect-cli.soon1.tmp"), minute, false),
            (dir.join(".other.stale3.tmp"), 2 * hour, true),
            (sibling.join("aspect-cli.tmp"), minute, true),
            (sibling.join("aspect-cli"), 2 * hour, true),
            (outside.join(".aspect-cli.stale4.tmp"), 2 * hour, true),
        ];
        for (path, offset, ago) in removed.iter().chain(&kept) {
            fs::write(path, b"partial").unwrap();
            set_mtime(path, *offset, *ago);
        }
        let client = HttpSourceClient::from_builder(Client::builder().no_proxy()).unwrap();
        let got = http_fetch(&client, &cache, "aspect-cli", &url, &HttpHeaders::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fs::read(&got).unwrap(), b"bin");
        for (path, ..) in &removed {
            assert!(!path.exists(), "{} was kept", path.display());
        }
        for (path, ..) in &kept {
            assert!(path.exists(), "{} was removed", path.display());
        }
    }

    #[test]
    fn test_redirect_keeps_headers() {
        let url = |s: &str| reqwest::Url::parse(s).unwrap();
        let declared = url("https://mirror.example.com/x");
        let keeps = |to: &str, has_headers| {
            redirect_keeps_headers(&declared, &declared, &url(to), has_headers)
                .map_err(|e| e.to_string())
        };
        assert_eq!(keeps("https://mirror.example.com/y", true), Ok(true));
        assert_eq!(keeps("https://mirror.example.com:8443/y", true), Ok(false));
        assert_eq!(keeps("https://s3.example.com/y", true), Ok(false));
        assert_eq!(
            keeps("http://mirror.example.com/y", true),
            Err("refusing a redirect from https to http for a source with headers".to_string())
        );
        assert_eq!(keeps("http://mirror.example.com/y", false), Ok(false));
    }

    // Helpers that mirror the production code's URL/path construction so the
    // tests below exercise exactly the same logic.
    fn make_cache(root: &std::path::Path) -> AspectCache {
        AspectCache::from(root.to_path_buf())
    }

    fn binary_cache_path(
        cache: &AspectCache,
        org: &str,
        repo: &str,
        tag: &str,
        artifact: &str,
    ) -> PathBuf {
        cache.tool_path(
            &"aspect-cli".to_string(),
            &release_asset_url(org, repo, tag, artifact),
        )
    }

    /// Create a temp dir scoped to this test process so parallel test runs don't collide.
    fn tmp_cache_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aspect-launcher-test-{}-{}",
            std::process::id(),
            label
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_cache_hint_fresh_and_binary_present_skips_api() {
        let tmp = tmp_cache_dir("hint-hit");
        let cache = make_cache(&tmp);

        let org = "aspect-build";
        let repo = "aspect-cli";
        let artifact = "aspect-cli-aarch64-apple-darwin";
        let tag = "v2026.38.30";

        // Write the tag hint (as the production code does after a successful API call).
        let hint = cache.latest_tag_path("aspect-cli", org, repo, artifact);
        std::fs::create_dir_all(hint.parent().unwrap()).unwrap();
        std::fs::write(&hint, tag).unwrap();

        // Hint must be fresh for the production code to use it.
        assert!(cache.latest_tag_is_fresh(&hint, std::time::Duration::from_secs(86400)));

        // Reconstruct the binary path from the hint — mirrors the production check.
        let cached_tag = std::fs::read_to_string(&hint).unwrap();
        let cached_tag = cached_tag.trim();
        let dest = binary_cache_path(&cache, org, repo, cached_tag, artifact);

        // Binary not present yet — hint alone is not enough.
        assert!(!dest.exists());

        // Simulate a previously downloaded binary.
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"fake binary").unwrap();

        // Fresh hint + binary present: production code returns early, no API call.
        assert!(dest.exists());
        assert_eq!(cached_tag, tag);

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn test_stale_hint_with_binary_falls_back_on_api_failure() {
        let tmp = tmp_cache_dir("hint-stale");
        let cache = make_cache(&tmp);

        let org = "aspect-build";
        let repo = "aspect-cli";
        let artifact = "aspect-cli-aarch64-apple-darwin";
        let tag = "v2026.38.30";

        // Write a hint that is immediately stale (zero max-age).
        let hint = cache.latest_tag_path("aspect-cli", org, repo, artifact);
        std::fs::create_dir_all(hint.parent().unwrap()).unwrap();
        std::fs::write(&hint, tag).unwrap();
        assert!(!cache.latest_tag_is_fresh(&hint, std::time::Duration::ZERO));

        // Write a binary for the stale tag.
        let dest = binary_cache_path(&cache, org, repo, tag, artifact);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"fake binary").unwrap();

        // The stale hint + existing binary should be usable as a fallback when the
        // API fails. After using it, touch_latest_tag resets the expiry.
        cache.touch_latest_tag(&hint);
        assert!(cache.latest_tag_is_fresh(&hint, std::time::Duration::from_secs(86400)));
        assert!(dest.exists());

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// When the releases API is down, the cached hint names the release the last
    /// successful run resolved. The mirror must reuse that version rather than
    /// the launcher's own, which would silently downgrade an unpinned config.
    #[test]
    fn test_stale_hint_version_feeds_the_mirror_url() {
        use crate::config::CDN_MIRROR_URL;

        let tmp = tmp_cache_dir("hint-mirror");
        let cache = make_cache(&tmp);

        let hint = cache.latest_tag_path(
            "aspect-cli",
            "aspect-build",
            "aspect-cli",
            "aspect-cli-aarch64-apple-darwin",
        );
        std::fs::create_dir_all(hint.parent().unwrap()).unwrap();
        std::fs::write(&hint, "v2026.38.30").unwrap();

        // The hand-off the http() branch performs: hint tag -> mirrored version.
        let recorded = std::fs::read_to_string(&hint).unwrap();
        let choice = ArtifactChoice::derived("aspect-cli", false);
        let m = MirroredRelease {
            version: recorded.trim().trim_start_matches('v').to_owned(),
            artifact: choice.name.clone(),
            fallback: choice.fallback.clone(),
        };
        assert_eq!(m.version, "2026.38.30");
        assert_ne!(m.version, cargo_pkg_short_version());
        assert_eq!(
            replace_url_vars(CDN_MIRROR_URL, &m.version, &ArtifactChoice::from(&m).name),
            format!(
                "https://cdn.aspect.build/github.com/aspect-build/aspect-cli/releases/download/v2026.38.30/{}",
                default_artifact("aspect-cli", false)
            )
        );

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn test_cache_hint_present_but_binary_missing_falls_through_to_api() {
        let tmp = tmp_cache_dir("hint-miss");
        let cache = make_cache(&tmp);

        let org = "aspect-build";
        let repo = "aspect-cli";
        let artifact = "aspect-cli-aarch64-apple-darwin";
        let tag = "v2026.38.30";

        // Write the tag hint but do NOT create the binary.
        let hint = cache.latest_tag_path("aspect-cli", org, repo, artifact);
        std::fs::create_dir_all(hint.parent().unwrap()).unwrap();
        std::fs::write(&hint, tag).unwrap();

        let cached_tag = std::fs::read_to_string(&hint).unwrap();
        let dest = binary_cache_path(&cache, org, repo, cached_tag.trim(), artifact);

        // Binary missing → production code must fall through to the API.
        assert!(!dest.exists());

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn test_no_cache_hint_falls_through_to_api() {
        let tmp = tmp_cache_dir("no-hint");
        let cache = make_cache(&tmp);

        let hint = cache.latest_tag_path(
            "aspect-cli",
            "aspect-build",
            "aspect-cli",
            "aspect-cli-aarch64-apple-darwin",
        );

        // No hint written → production code must query the API.
        assert!(!hint.exists());

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn test_cache_hint_is_overwritten_on_new_resolution() {
        let tmp = tmp_cache_dir("hint-update");
        let cache = make_cache(&tmp);

        let hint = cache.latest_tag_path("aspect-cli", "aspect-build", "aspect-cli", "artifact");
        std::fs::create_dir_all(hint.parent().unwrap()).unwrap();

        std::fs::write(&hint, "v2026.14.0").unwrap();
        assert_eq!(std::fs::read_to_string(&hint).unwrap().trim(), "v2026.14.0");

        // Simulate a newer resolution overwriting the old hint.
        std::fs::write(&hint, "v2026.38.30").unwrap();
        assert_eq!(
            std::fs::read_to_string(&hint).unwrap().trim(),
            "v2026.38.30"
        );

        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
