//! The native warming archiver, `aspect __warming_archive`.
//!
//! `aspect ci warming` (`warming.axl`) runs it through the CLI's own
//! executable, in place of the runner's `warming_archive` script, on a runner
//! that publishes the environment it reads ([`vars`]). It
//! archives the warming paths in format 2 as `archives/warming-<unix
//! seconds>/` and publishes them as the bucket's current generation
//! (`aspect_warming::archive::generation`), then publishes the archive
//! metrics to the runner's collector, best effort. The archive also holds this
//! CLI's executable ([`aspect_warming::stored_cli`]), best effort, so runners
//! restore it with the CLI that wrote it. Runners run it only with its
//! release's signature, which the archiver fetches from the GitHub release or
//! pre-release, else the Aspect CDN mirror of releases, and stores beside it;
//! a CLI without one is not stored.
//!
//! The runner's `warming_archive` script runs the deployment's bundled CLI
//! this way, for CLIs that archive through that script and for warming jobs
//! that call it directly.
//!
//! Hidden: `main` intercepts it before the async runtime and workspace
//! discovery, like the credential helper. It reads only the runner
//! environment ([`Config::from_env`]) and the bucket through the instance's
//! own credentials, never a CI job's.
//!
//! Exits 1 when the archive or its publication fails, 0 otherwise; a metrics
//! or stored CLI failure only warns. A failure is also sent to syslog as the
//! `[CRITICAL]` line the runner alarms on.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aspect_warming::WarmingLayout;
use aspect_warming::archive::ArchiveOptions;
use aspect_warming::archive::generation::{Generation, archive_generation, check_unused};
use aspect_warming::archive::metrics;
use aspect_warming::layout::archive_prefix;
use aspect_warming::runner_env::{self as vars, RunnerEnv};
use aspect_warming::store::{CloudStore, LifecycleStore, Store};
use aspect_warming::stored_cli::{self, StoredCli};
use axl_runtime::{errln, outln};

/// `argv[1]` that selects the archiver.
pub const COMMAND: &str = "__warming_archive";

const ARCHIVES: &str = "archives/";
/// The syslog tag and context of the `[CRITICAL]` line, which a log metric
/// filter on the runners turns into an alarm.
const LOG_TAG: &str = "workflows";
const LOG_CONTEXT: &str = "WARMING ARCHIVE";
const GITHUB_RELEASES: &str = "https://github.com/aspect-build/aspect-cli/releases/download";
const CDN_RELEASES: &str =
    "https://cdn.aspect.build/github.com/aspect-build/aspect-cli/releases/download";
/// Bounds each signature download.
const SIGNATURE_TIMEOUT: Duration = Duration::from_secs(5);

pub fn is_invocation() -> bool {
    std::env::args_os().nth(1).is_some_and(|arg| arg == COMMAND)
}

pub fn run() -> ExitCode {
    let env = RunnerEnv::process();
    let result = Config::from_env(&env).and_then(|config| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("building the archive runtime: {e}"))?;
        runtime.block_on(archive(&config))
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            errln!("[WARMING ARCHIVE] {message}");
            log_critical(
                &env.value(vars::CI_HOST).unwrap_or_default(),
                &env.value(vars::GROUP_NAME).unwrap_or_default(),
                1,
            );
            ExitCode::FAILURE
        }
    }
}

/// The runner environment the archiver reads; see [`vars`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct Config {
    bucket_url: String,
    region: Option<String>,
    storage_path: String,
    standard_paths: String,
    additional_paths: String,
    image_id: Option<String>,
    warming_set: Option<String>,
    instance: Option<String>,
    otlp_metrics_url: Option<String>,
}

impl Config {
    fn from_env<F: Fn(&str) -> Option<String>>(env: &RunnerEnv<F>) -> Result<Self, String> {
        let bucket_url = env.required(vars::BUCKET_URL)?;
        Ok(Self {
            region: env.value(vars::REGION),
            storage_path: env.required(vars::STORAGE_PATH)?,
            standard_paths: env.required(vars::STANDARD_PATHS)?,
            additional_paths: env.value(vars::ADDITIONAL_PATHS).unwrap_or_default(),
            image_id: env.value(vars::IMAGE_ID),
            warming_set: env.value(vars::SET),
            instance: env.instance(&bucket_url),
            otlp_metrics_url: env.value(vars::OTLP_METRICS_URL),
            bucket_url,
        })
    }

    fn layout(&self) -> Result<WarmingLayout, String> {
        WarmingLayout::new(
            &self.storage_path,
            &self.standard_paths,
            &self.additional_paths,
        )
        .map_err(|e| e.to_string())
    }
}

async fn archive(config: &Config) -> Result<(), String> {
    let layout = config.layout()?;
    let store = CloudStore::from_url(&config.bucket_url, config.region.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    let version = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs()
        .to_string();
    archive_with(
        &Arc::new(store),
        &layout,
        &version,
        config,
        this_cli().as_ref(),
    )
    .await
}

/// This CLI's executable, version and release target, when it runs on a
/// target runners use.
struct ThisCli {
    exe: PathBuf,
    version: String,
    target: String,
    /// Where its release's signature is looked for, in order.
    signature_sources: Vec<SignatureSource>,
    /// The keys its release's signature must verify against.
    release_keys: Vec<[u8; 32]>,
}

/// Where releases publish `v<version>/aspect-cli-<target>.sig`.
struct SignatureSource {
    releases_url: String,
    /// Whether it also hosts pre-releases' signatures, under `v<version>-pre/`.
    has_pre_releases: bool,
}

impl SignatureSource {
    fn with_pre_releases(url: &str) -> Self {
        Self {
            releases_url: url.to_owned(),
            has_pre_releases: true,
        }
    }

    fn releases_only(url: &str) -> Self {
        Self {
            releases_url: url.to_owned(),
            has_pre_releases: false,
        }
    }
}

fn this_cli() -> Option<ThisCli> {
    Some(ThisCli {
        exe: std::env::current_exe().ok()?,
        version: aspect_telemetry::cargo_pkg_short_version(),
        target: stored_cli::runner_target()?,
        signature_sources: vec![
            SignatureSource::with_pre_releases(GITHUB_RELEASES),
            SignatureSource::releases_only(CDN_RELEASES),
        ],
        release_keys: stored_cli::release_keys(),
    })
}

/// Stores `cli` in archive `version` with its release's signature and returns
/// the signature's URL; runners never run an unsigned CLI, so one without a
/// signature is not stored.
async fn store_cli<S: Store>(store: &S, version: &str, cli: &ThisCli) -> Result<String, String> {
    let data = tokio::fs::read(&cli.exe)
        .await
        .map_err(|e| format!("reading {}: {e}", cli.exe.display()))?;
    let (signed, url) = release_signature(&StoredCli::of(&data, &cli.version, &cli.target), cli)
        .await
        .map_err(|why| format!("no release signature: {why}"))?;
    stored_cli::store(store, version, &signed, data)
        .await
        .map_err(|e| e.to_string())?;
    Ok(url)
}

/// `cli` with the first signature from `this.signature_sources` that
/// verifies, and its URL. A source's pre-release is tried only after its
/// release answered 404 or did not verify; a pre-release's binaries report
/// its version without `-pre`.
async fn release_signature(cli: &StoredCli, this: &ThisCli) -> Result<(StoredCli, String), String> {
    if cli.version.is_empty() || !cli.version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err(format!("{:?} is not a release version", cli.version));
    }
    let client = reqwest::Client::builder().timeout(SIGNATURE_TIMEOUT);
    // Tests serve signatures on loopback, which a host's proxy would intercept.
    #[cfg(test)]
    let client = client.no_proxy();
    let client = client.build().map_err(|e| e.to_string())?;
    let mut failures = Vec::new();
    for source in &this.signature_sources {
        let suffixes: &[&str] = if source.has_pre_releases {
            &["", "-pre"]
        } else {
            &[""]
        };
        for suffix in suffixes {
            let url = format!(
                "{}/v{}{suffix}/aspect-cli-{}.sig",
                source.releases_url.trim_end_matches('/'),
                cli.version,
                cli.target
            );
            let signed = match download(&client, &url).await {
                Ok(Some(signature)) => cli.clone().with_signature(&signature),
                Ok(None) => {
                    failures.push(format!("{url} answered 404 Not Found"));
                    continue;
                }
                Err(e) => {
                    failures.push(e);
                    break;
                }
            };
            match signed.verify(&this.release_keys) {
                Ok(()) => return Ok((signed, url)),
                Err(e) => failures.push(format!("{url}: {e}")),
            }
        }
    }
    if failures.is_empty() {
        failures.push("no source to fetch it from".into());
    }
    Err(failures.join("; "))
}

/// The body at `url`, or `None` when it answers 404.
async fn download(client: &reqwest::Client, url: &str) -> Result<Option<Vec<u8>>, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("fetching {url}: {}", describe(e)))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!("{url} answered {}", response.status()));
    }
    let mut response = response;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("reading {url}: {}", describe(e)))?
    {
        if body.len() + chunk.len() > MAX_SIGNATURE_BYTES {
            return Err(format!("{url} is larger than {MAX_SIGNATURE_BYTES} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

/// `e` without its URL, then its causes, which reqwest's own text leaves out:
/// a timeout and a refused connection would otherwise read alike.
fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    std::iter::successors(Some(&e as &dyn std::error::Error), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// An Ed25519 signature is 64 bytes; anything much larger is not one.
const MAX_SIGNATURE_BYTES: usize = 4 << 10;

/// Archives `layout` to `store` as `version` and publishes it and its
/// metrics, printing progress.
async fn archive_with<S: LifecycleStore>(
    store: &Arc<S>,
    layout: &WarmingLayout,
    version: &str,
    config: &Config,
    cli: Option<&ThisCli>,
) -> Result<(), String> {
    report_paths(layout);
    let bucket_dir = format!(
        "{}/{}",
        config.bucket_url.trim_end_matches('/'),
        archive_prefix(version)
    );
    outln!("Archive to {bucket_dir}");
    if config.image_id.is_none() {
        errln!("[WARMING] No image ID available; archive will not be image-pinned");
    }
    // Storing the CLI must not replace another generation's.
    check_unused(store.as_ref(), version)
        .await
        .map_err(|e| e.to_string())?;
    // Before the pointer can name the archive; a failed archive is marked
    // for deletion with everything under its prefix.
    if let Some(cli) = cli {
        match store_cli(store.as_ref(), version, cli).await {
            Ok(url) => outln!(
                "Stored aspect-cli {} in the archive, with the signature from {url}",
                cli.version
            ),
            Err(e) => errln!(
                "[WARMING ARCHIVE] not storing aspect-cli {} in the archive ({e}); runners restore it with their deployment's CLI",
                cli.version
            ),
        }
    }
    let options = ArchiveOptions {
        image_id: config.image_id.clone(),
        ..ArchiveOptions::default()
    };
    let generation = archive_generation(store, layout, version, &options, &|line| outln!("{line}"))
        .await
        .map_err(|e| e.to_string())?;
    report_archive(&generation);

    if let Err(reason) = publish_metrics(store.as_ref(), &generation, version, config).await {
        errln!(
            "[WARMING ARCHIVE] could not publish the archive metrics ({reason}); the cleanup alert is blind until the next successful run"
        );
    }
    Ok(())
}

fn report_paths(layout: &WarmingLayout) {
    for (paths, kind) in [
        (layout.standard_paths(), ""),
        (layout.additional_paths(), "additional "),
    ] {
        for path in paths {
            let exists = layout.root().join(path).symlink_metadata().is_ok();
            let path = path.display();
            if exists {
                outln!("Archiving {kind}warming path /{path}");
            } else {
                outln!("Skipping non-existent {kind}warming path /{path}");
            }
        }
    }
}

fn report_archive(generation: &Generation) {
    let report = &generation.report;
    let totals = &report.totals;
    outln!(
        "Archived {} files and {} symlinks ({} bytes, {} uploaded) in {:.1}s; {} duplicate files ({} bytes) stored once",
        totals.files,
        totals.symlinks,
        report.uncompressed_bytes,
        report.slices.bytes,
        report.total.seconds,
        totals.duplicate_files,
        totals.duplicate_bytes,
    );
    let skipped = totals.skipped_unreadable + totals.skipped_special;
    if skipped > 0 {
        outln!(
            "Skipped {} unreadable and {} special files",
            totals.skipped_unreadable,
            totals.skipped_special
        );
    }
}

/// Lists the bucket's archives, prints the new archive's objects and sends
/// the archive metrics.
async fn publish_metrics<S: LifecycleStore>(
    store: &S,
    generation: &Generation,
    version: &str,
    config: &Config,
) -> Result<(), String> {
    let listing = store
        .list_modified(ARCHIVES)
        .await
        .map_err(|e| e.to_string())?;
    let prefix = archive_prefix(version);
    for object in listing.iter().filter(|o| o.info.key.starts_with(&prefix)) {
        outln!("{:>14}  {}", object.info.size, object.info.key);
    }
    let now = SystemTime::now();
    let measured = metrics::measure(
        &listing,
        store.mark_style(),
        version,
        generation.rotation.outgoing.as_deref(),
        generation.rotation.retired.as_deref(),
        now,
    )
    .ok_or("the bucket lists no archives")?;
    let url = config
        .otlp_metrics_url
        .as_deref()
        .ok_or_else(|| format!("{} is not set", vars::OTLP_METRICS_URL))?;
    // Without it every runner would publish the same series, and Prometheus
    // rejects duplicate samples for the whole remote-write batch.
    let instance = config.instance.as_deref().ok_or("no instance identifier")?;
    let warming_set = config
        .warming_set
        .as_deref()
        .ok_or_else(|| format!("{} is not set", vars::SET))?;
    let payload = metrics::otlp_payload(&measured, warming_set, instance, now);
    metrics::publish(url, &payload).await
}

/// The `[CRITICAL]` line `log 2` in the runner library writes for a failed
/// runner script.
fn critical_line(ci_host: &str, runner_group: &str, code: u8) -> String {
    format!(
        "[CRITICAL][{}][{}][{LOG_CONTEXT}] Exited with code {code}. See logs for further details.",
        ci_host.to_uppercase(),
        runner_group.to_uppercase()
    )
}

/// Sends [`critical_line`] to syslog as the runner library's `log` does,
/// through `logger`, which also copies it to stderr. Without `logger` it
/// goes to stderr alone.
fn log_critical(ci_host: &str, runner_group: &str, code: u8) {
    let line = critical_line(ci_host, runner_group, code);
    let logged = std::process::Command::new("logger")
        .arg("--stderr")
        .arg(format!("--id={}", std::process::id()))
        .args(["--tag", LOG_TAG, "--priority", "local1.2", "--"])
        .arg(&line)
        .status()
        .is_ok_and(|status| status.success());
    if !logged {
        errln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;

    use aspect_warming::layout::{CACHE_POINTER, CACHE_POINTER_PREV};
    use aspect_warming::store::LocalStore;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> RunnerEnv<impl Fn(&str) -> Option<String>> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        RunnerEnv::new(move |name: &str| map.get(name).cloned())
    }

    const AWS: &[(&str, &str)] = &[
        ("ASPECT_WORKFLOWS_RUNNER_WARMING_SET", "default"),
        (
            "ASPECT_WORKFLOWS_RUNNER_WARMING_BUCKET_URL",
            "s3://warming-bucket",
        ),
        (
            "ASPECT_WORKFLOWS_RUNNER_WARMING_ADDITIONAL_PATHS",
            "/opt/a, /opt/b",
        ),
        ("ASPECT_WORKFLOWS_RUNNER_REGION", "us-west-2"),
        ("ASPECT_WORKFLOWS_RUNNER_IMAGE_ID", "ami-123"),
        ("ASPECT_WORKFLOWS_RUNNER_STORAGE_PATH", "/mnt/ephemeral"),
        (
            "ASPECT_WORKFLOWS_RUNNER_WARMING_PATHS",
            "/mnt/ephemeral/bazel,/mnt/ephemeral/output",
        ),
        (
            "ASPECT_WORKFLOWS_RUNNER_OTLP_METRICS_URL",
            "http://localhost:4318/v1/metrics",
        ),
        ("ASPECT_WORKFLOWS_RUNNER_INSTANCE_ID", "i-0abc"),
        ("ASPECT_WORKFLOWS_RUNNER_INSTANCE_NAME", "runner-name"),
    ];

    #[test]
    fn reads_the_runner_environment() {
        assert_eq!(
            Config::from_env(&env(AWS)).unwrap(),
            Config {
                bucket_url: "s3://warming-bucket".into(),
                region: Some("us-west-2".into()),
                storage_path: "/mnt/ephemeral".into(),
                standard_paths: "/mnt/ephemeral/bazel,/mnt/ephemeral/output".into(),
                additional_paths: "/opt/a, /opt/b".into(),
                image_id: Some("ami-123".into()),
                warming_set: Some("default".into()),
                instance: Some("i-0abc".into()),
                otlp_metrics_url: Some("http://localhost:4318/v1/metrics".into()),
            }
        );
    }

    #[test]
    fn gcp_identifies_the_instance_by_name_and_empty_values_are_unset() {
        let mut vars = AWS.to_vec();
        vars.retain(|(k, _)| {
            !k.ends_with("BUCKET_URL")
                && !k.ends_with("IMAGE_ID")
                && !k.ends_with("REGION")
                && !k.ends_with("OTLP_METRICS_URL")
        });
        vars.push((
            "ASPECT_WORKFLOWS_RUNNER_WARMING_BUCKET_URL",
            "gs://warming-bucket",
        ));
        vars.push(("ASPECT_WORKFLOWS_RUNNER_IMAGE_ID", " "));
        vars.push(("ASPECT_WORKFLOWS_RUNNER_REGION", ""));
        let config = Config::from_env(&env(&vars)).unwrap();
        assert_eq!(config.instance.as_deref(), Some("runner-name"));
        assert_eq!(config.image_id, None);
        assert_eq!(config.region, None);
        assert_eq!(config.otlp_metrics_url, None);
    }

    #[test]
    fn a_missing_bucket_or_path_is_an_error() {
        for missing in [
            "ASPECT_WORKFLOWS_RUNNER_WARMING_BUCKET_URL",
            "ASPECT_WORKFLOWS_RUNNER_STORAGE_PATH",
            "ASPECT_WORKFLOWS_RUNNER_WARMING_PATHS",
        ] {
            let vars: Vec<_> = AWS.iter().copied().filter(|(k, _)| *k != missing).collect();
            let error = Config::from_env(&env(&vars)).unwrap_err();
            assert!(error.contains(missing), "{error}");
        }
    }

    #[test]
    fn the_critical_line_matches_the_runner_library() {
        assert_eq!(
            critical_line("bk", "default", 1),
            "[CRITICAL][BK][DEFAULT][WARMING ARCHIVE] Exited with code 1. See logs for further details."
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn never_stores_its_cli_into_an_existing_generation() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        let bucket = scratch.path().join("bucket");
        fs::create_dir_all(root.join("mnt/ephemeral/bazel")).unwrap();
        let config = Config::from_env(&env(AWS)).unwrap();
        let layout = config.layout().unwrap().with_root(&root);
        let store = Arc::new(LocalStore::new(&bucket));
        let existing = bucket.join("archives/warming-300/00.tar.zst");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, b"slice").unwrap();

        // A CLI that would be stored, so only the existing generation stops it.
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let public: [u8; 32] = key.public_key().as_ref().try_into().unwrap();
        let message =
            StoredCli::of(b"cli", "2026.1.2", "x86_64-unknown-linux-musl").signed_message();
        let (releases, _) = serve(vec![(
            "200 OK",
            key.sign(message.as_bytes()).as_ref().to_vec(),
        )]);
        let exe = scratch.path().join("aspect-cli");
        fs::write(&exe, b"cli").unwrap();
        let cli = test_cli(
            exe,
            vec![SignatureSource::with_pre_releases(&releases)],
            vec![public],
        );
        let err = archive_with(&store, &layout, "300", &config, Some(&cli))
            .await
            .unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert!(!bucket.join("archives/warming-300/aspect-cli").exists());
        assert_eq!(fs::read(&existing).unwrap(), b"slice");
    }

    /// Two runs against a local bucket: each publishes its generation, and
    /// a collector that cannot be reached fails neither.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn archives_and_advances_the_pointer_without_a_collector() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("root");
        let bucket = scratch.path().join("bucket");
        fs::create_dir_all(root.join("mnt/ephemeral/bazel/install")).unwrap();
        fs::write(root.join("mnt/ephemeral/bazel/install/a"), b"a").unwrap();
        fs::create_dir_all(root.join("opt/a")).unwrap();
        fs::write(root.join("opt/a/b"), b"b").unwrap();
        let mut config = Config::from_env(&env(AWS)).unwrap();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        config.otlp_metrics_url = Some(format!(
            "http://{}/v1/metrics",
            closed.local_addr().unwrap()
        ));
        drop(closed);
        let layout = config.layout().unwrap().with_root(&root);
        let store = Arc::new(LocalStore::new(&bucket));

        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let public: [u8; 32] = key.public_key().as_ref().try_into().unwrap();
        let message =
            StoredCli::of(b"cli", "2026.1.2", "x86_64-unknown-linux-musl").signed_message();
        let (releases, _) = serve(vec![(
            "200 OK",
            key.sign(message.as_bytes()).as_ref().to_vec(),
        )]);
        let exe = scratch.path().join("aspect-cli");
        fs::write(&exe, b"cli").unwrap();
        let cli = test_cli(
            exe,
            vec![SignatureSource::with_pre_releases(&releases)],
            vec![public],
        );
        archive_with(&store, &layout, "100", &config, None)
            .await
            .unwrap();
        // Storing the CLI first must not make the archive's own checks
        // see its prefix as taken.
        archive_with(&store, &layout, "200", &config, Some(&cli))
            .await
            .unwrap();

        let read = |key: &str| fs::read_to_string(bucket.join(key)).unwrap();
        assert_eq!(read(CACHE_POINTER), "200\n");
        assert_eq!(read(CACHE_POINTER_PREV), "100\n");
        assert!(
            bucket
                .join(archive_prefix("200"))
                .join("manifest.json.zst")
                .exists()
        );
        assert_eq!(
            stored_cli::stored(store.as_ref(), "100").await.unwrap(),
            None
        );
        let stored = stored_cli::stored(store.as_ref(), "200")
            .await
            .unwrap()
            .unwrap();
        stored.verify(&[public]).unwrap();
        assert_eq!(
            fs::read(bucket.join(archive_prefix("200")).join(stored_cli::BINARY)).unwrap(),
            b"cli"
        );
    }

    #[tokio::test]
    async fn a_failed_fetch_names_its_cause() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x.sig", closed.local_addr().unwrap());
        drop(closed);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = download(&client, &url).await.unwrap_err();
        assert!(err.to_lowercase().contains("refused"), "{err}");
        assert_eq!(err.matches(&url).count(), 1, "{err}");
    }

    #[tokio::test]
    async fn refuses_a_signature_body_larger_than_a_signature() {
        let (url, _) = serve(vec![("200 OK", vec![0; MAX_SIGNATURE_BYTES + 1])]);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = download(&client, &format!("{url}/x.sig"))
            .await
            .unwrap_err();
        assert!(err.contains("larger than"), "{err}");
    }

    fn test_cli(
        exe: PathBuf,
        signature_sources: Vec<SignatureSource>,
        release_keys: Vec<[u8; 32]>,
    ) -> ThisCli {
        ThisCli {
            exe,
            version: "2026.1.2".into(),
            target: "x86_64-unknown-linux-musl".into(),
            signature_sources,
            release_keys,
        }
    }

    /// Answers each connection with the next `(status, body)`, recording each
    /// request's path.
    fn serve(
        responses: Vec<(&'static str, Vec<u8>)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = paths.clone();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                seen.lock()
                    .unwrap()
                    .push(line.split(' ').nth(1).unwrap_or_default().to_string());
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        (url, paths)
    }

    #[tokio::test]
    async fn stores_the_first_release_signature_that_verifies() {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let public: [u8; 32] = key.public_key().as_ref().try_into().unwrap();

        let scratch = tempfile::tempdir().unwrap();
        let exe = scratch.path().join("aspect-cli");
        fs::write(&exe, b"cli").unwrap();
        let message =
            StoredCli::of(b"cli", "2026.1.2", "x86_64-unknown-linux-musl").signed_message();
        let signature = key.sign(message.as_bytes()).as_ref().to_vec();

        const RELEASE: &str = "/v2026.1.2/aspect-cli-x86_64-unknown-linux-musl.sig";
        const PRE_RELEASE: &str = "/v2026.1.2-pre/aspect-cli-x86_64-unknown-linux-musl.sig";

        // GitHub is down, which skips its pre-release; then it serves a bad
        // signature and no pre-release. The mirror answers both times.
        let (primary, primary_paths) = serve(vec![
            ("503 Service Unavailable", vec![]),
            ("200 OK", b"<html>rate limited</html>".to_vec()),
            ("404 Not Found", b"Not Found".to_vec()),
        ]);
        let (mirror, mirror_paths) = serve(vec![
            ("200 OK", signature.clone()),
            ("200 OK", signature.clone()),
        ]);
        let cli = test_cli(
            exe.clone(),
            vec![
                SignatureSource::with_pre_releases(&primary),
                SignatureSource::releases_only(&mirror),
            ],
            vec![public],
        );
        for version in ["100", "200"] {
            let store = LocalStore::new(scratch.path().join(version));
            let url = store_cli(&store, version, &cli).await.unwrap();
            assert_eq!(url, format!("{mirror}{RELEASE}"));
            let stored = stored_cli::stored(&store, version).await.unwrap().unwrap();
            stored.verify(&[public]).unwrap();
        }
        assert_eq!(
            *primary_paths.lock().unwrap(),
            [RELEASE, RELEASE, PRE_RELEASE]
        );
        assert_eq!(*mirror_paths.lock().unwrap(), [RELEASE, RELEASE]);

        // Before its release exists, a pre-release's signature is stored.
        let (pre, pre_paths) = serve(vec![
            ("404 Not Found", b"Not Found".to_vec()),
            ("200 OK", signature.clone()),
        ]);
        let store = LocalStore::new(scratch.path().join("pre"));
        let url = store_cli(
            &store,
            "150",
            &test_cli(
                exe.clone(),
                vec![SignatureSource::with_pre_releases(&pre)],
                vec![public],
            ),
        )
        .await
        .unwrap();
        assert_eq!(url, format!("{pre}{PRE_RELEASE}"));
        let stored = stored_cli::stored(&store, "150").await.unwrap().unwrap();
        stored.verify(&[public]).unwrap();
        assert_eq!(*pre_paths.lock().unwrap(), [RELEASE, PRE_RELEASE]);

        // A release of the same version signs another binary, so the
        // pre-release's signature is the one stored.
        let other = key
            .sign(
                StoredCli::of(b"other", "2026.1.2", "x86_64-unknown-linux-musl")
                    .signed_message()
                    .as_bytes(),
            )
            .as_ref()
            .to_vec();
        let (both, both_paths) = serve(vec![("200 OK", other), ("200 OK", signature.clone())]);
        let store = LocalStore::new(scratch.path().join("both"));
        let url = store_cli(
            &store,
            "160",
            &test_cli(
                exe.clone(),
                vec![SignatureSource::with_pre_releases(&both)],
                vec![public],
            ),
        )
        .await
        .unwrap();
        assert_eq!(url, format!("{both}{PRE_RELEASE}"));
        let stored = stored_cli::stored(&store, "160").await.unwrap().unwrap();
        stored.verify(&[public]).unwrap();
        assert_eq!(*both_paths.lock().unwrap(), [RELEASE, PRE_RELEASE]);

        // Without a signature that verifies, the CLI is not stored. A 404
        // leads to the pre-release, but not on a source without them.
        let not_found = || {
            serve(vec![
                ("404 Not Found", b"Not Found".to_vec()),
                ("404 Not Found", b"Not Found".to_vec()),
            ])
        };
        let (github, github_paths) = not_found();
        let (cdn, cdn_paths) = not_found();
        let store = LocalStore::new(scratch.path().join("300"));
        let why = store_cli(
            &store,
            "300",
            &test_cli(
                exe.clone(),
                vec![
                    SignatureSource::with_pre_releases(&github),
                    SignatureSource::releases_only(&cdn),
                ],
                vec![public],
            ),
        )
        .await
        .unwrap_err();
        assert!(why.contains("answered 404"), "{why}");
        assert_eq!(*github_paths.lock().unwrap(), [RELEASE, PRE_RELEASE]);
        assert_eq!(*cdn_paths.lock().unwrap(), [RELEASE]);
        assert_eq!(stored_cli::stored(&store, "300").await.unwrap(), None);
        assert!(
            !scratch
                .path()
                .join("300")
                .join(archive_prefix("300"))
                .exists()
        );

        let mut dev = test_cli(
            exe,
            vec![SignatureSource::with_pre_releases("http://127.0.0.1:1")],
            vec![public],
        );
        dev.version = "0.0.0-dev".into();
        let why = store_cli(&LocalStore::new(scratch.path().join("400")), "400", &dev)
            .await
            .unwrap_err();
        assert!(why.contains("is not a release version"), "{why}");
    }
}
