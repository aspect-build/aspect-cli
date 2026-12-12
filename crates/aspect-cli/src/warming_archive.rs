//! The native warming archiver, `aspect __warming_archive`.
//!
//! `aspect ci warming` (`warming.axl`) runs it through the CLI's own
//! executable, in place of the runner's `archive.sh`, on a runner whose
//! bootstrap exports `ASPECT_WORKFLOWS_RUNNER_WARMING_ARCHIVE_FORMAT=2`. It
//! archives the warming paths in format 2 as `archives/warming-<unix
//! seconds>/` and publishes them as the bucket's current generation
//! (`aspect_warming::archive::generation`), then publishes the archive
//! metrics to the runner's collector, best effort, as `archive.sh` does.
//!
//! Hidden: `main` intercepts it before the async runtime and workspace
//! discovery, like the credential helper. It reads only the runner
//! environment ([`Config::from_env`]) and the bucket through the instance's
//! own credentials, never a CI job's.
//!
//! Exits 1 when the archive or its publication fails, 0 otherwise; a metrics
//! failure only warns. A failure is also sent to syslog as the `[CRITICAL]`
//! line the runner alarms on, which `archive.sh`'s exit trap writes.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aspect_warming::WarmingLayout;
use aspect_warming::archive::ArchiveOptions;
use aspect_warming::archive::generation::{Generation, archive_generation};
use aspect_warming::archive::metrics::{self, DEFAULT_OTLP_METRICS_URL};
use aspect_warming::layout::archive_prefix;
use aspect_warming::store::{CloudStore, LifecycleStore};
use axl_runtime::{errln, outln};

/// `argv[1]` that selects the archiver.
pub const COMMAND: &str = "__warming_archive";

const ARCHIVES: &str = "archives/";
/// The syslog tag and context of `archive.sh`'s `[CRITICAL]` line, which a
/// log metric filter on the runners turns into an alarm.
const LOG_TAG: &str = "workflows";
const LOG_CONTEXT: &str = "WARMING ARCHIVE";

pub fn is_invocation() -> bool {
    std::env::args().nth(1).as_deref() == Some(COMMAND)
}

pub fn run() -> ExitCode {
    let var = |name: &str| std::env::var(name).ok();
    let result = Config::from_env(var).and_then(|config| {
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
                &var("ASPECT_WORKFLOWS_RUNNER_CI_HOST").unwrap_or_default(),
                &var("ASPECT_WORKFLOWS_RUNNER_GROUP_NAME").unwrap_or_default(),
                1,
            );
            ExitCode::FAILURE
        }
    }
}

/// The runner environment the archiver reads.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Config {
    /// `ASPECT_WORKFLOWS_RUNNER_WARMING_BUCKET_URL`: `s3://NAME` or `gs://NAME`.
    bucket_url: String,
    /// `ASPECT_WORKFLOWS_RUNNER_REGION`, for S3; looked up from the bucket
    /// when unset.
    region: Option<String>,
    /// `ASPECT_WORKFLOWS_RUNNER_STORAGE_PATH`.
    storage_path: String,
    /// `ASPECT_WORKFLOWS_RUNNER_WARMING_ADDITIONAL_PATHS`, comma-separated.
    additional_paths: String,
    /// `ASPECT_WORKFLOWS_RUNNER_IMAGE_ID`, which pins the archive to the image.
    image_id: Option<String>,
    /// `ASPECT_WORKFLOWS_RUNNER_WARMING_SET`, the metrics' `warming_set`.
    warming_set: String,
    /// The metrics' `service.instance.id`: the instance id on AWS, the
    /// instance name on GCP, as `get_workflows_instance_identifier`.
    instance: String,
    /// `ASPECT__WORKFLOWS_OTLP_METRICS_URL`, else the runner's collector.
    otlp_metrics_url: String,
}

impl Config {
    fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let value = |name: &str| {
            var(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let required = |name: &str| value(name).ok_or_else(|| format!("{name} is not set"));
        let bucket_url = required("ASPECT_WORKFLOWS_RUNNER_WARMING_BUCKET_URL")?;
        let instance_var = if bucket_url.starts_with("s3://") {
            "ASPECT_WORKFLOWS_RUNNER_INSTANCE_ID"
        } else {
            "ASPECT_WORKFLOWS_RUNNER_INSTANCE_NAME"
        };
        Ok(Self {
            region: value("ASPECT_WORKFLOWS_RUNNER_REGION"),
            storage_path: required("ASPECT_WORKFLOWS_RUNNER_STORAGE_PATH")?,
            additional_paths: value("ASPECT_WORKFLOWS_RUNNER_WARMING_ADDITIONAL_PATHS")
                .unwrap_or_default(),
            image_id: value("ASPECT_WORKFLOWS_RUNNER_IMAGE_ID"),
            warming_set: value("ASPECT_WORKFLOWS_RUNNER_WARMING_SET").unwrap_or_default(),
            instance: value(instance_var).unwrap_or_default(),
            otlp_metrics_url: value("ASPECT__WORKFLOWS_OTLP_METRICS_URL")
                .unwrap_or_else(|| DEFAULT_OTLP_METRICS_URL.to_string()),
            bucket_url,
        })
    }
}

async fn archive(config: &Config) -> Result<(), String> {
    let layout = WarmingLayout::new(&config.storage_path, &config.additional_paths)
        .map_err(|e| e.to_string())?;
    let store = CloudStore::from_url(&config.bucket_url, config.region.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    let version = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs()
        .to_string();
    archive_with(&Arc::new(store), &layout, &version, config).await
}

/// Archives `layout` to `store` as `version` and publishes it and its
/// metrics, printing progress.
async fn archive_with<S: LifecycleStore>(
    store: &Arc<S>,
    layout: &WarmingLayout,
    version: &str,
    config: &Config,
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
/// the metrics `archive.sh`'s `publish_archive_metrics` sends.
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
    .ok_or("the bucket listing gives no archive cadence to measure by")?;
    if config.instance.is_empty() {
        // Every runner would publish the same series, and Prometheus rejects
        // duplicate samples for the whole remote-write batch.
        return Err("no instance identifier".into());
    }
    if config.warming_set.is_empty() {
        return Err("ASPECT_WORKFLOWS_RUNNER_WARMING_SET is not set".into());
    }
    let payload = metrics::otlp_payload(&measured, &config.warming_set, &config.instance, now);
    metrics::publish(&config.otlp_metrics_url, &payload).await
}

/// `archive.sh`'s `[CRITICAL]` line: what `log 2` in the runner library
/// writes from its exit trap.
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

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    const AWS: &[(&str, &str)] = &[
        ("ASPECT_WORKFLOWS_RUNNER_WARMING_ARCHIVE_FORMAT", "2"),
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
        ("ASPECT_WORKFLOWS_RUNNER_INSTANCE_ID", "i-0abc"),
        ("ASPECT_WORKFLOWS_RUNNER_INSTANCE_NAME", "runner-name"),
    ];

    #[test]
    fn reads_the_runner_environment() {
        assert_eq!(
            Config::from_env(env(AWS)).unwrap(),
            Config {
                bucket_url: "s3://warming-bucket".into(),
                region: Some("us-west-2".into()),
                storage_path: "/mnt/ephemeral".into(),
                additional_paths: "/opt/a, /opt/b".into(),
                image_id: Some("ami-123".into()),
                warming_set: "default".into(),
                instance: "i-0abc".into(),
                otlp_metrics_url: DEFAULT_OTLP_METRICS_URL.into(),
            }
        );
    }

    #[test]
    fn gcp_identifies_the_instance_by_name_and_empty_values_are_unset() {
        let mut vars = AWS.to_vec();
        vars.retain(|(k, _)| {
            !k.ends_with("BUCKET_URL") && !k.ends_with("IMAGE_ID") && !k.ends_with("REGION")
        });
        vars.push((
            "ASPECT_WORKFLOWS_RUNNER_WARMING_BUCKET_URL",
            "gs://warming-bucket",
        ));
        vars.push(("ASPECT_WORKFLOWS_RUNNER_IMAGE_ID", " "));
        vars.push(("ASPECT_WORKFLOWS_RUNNER_REGION", ""));
        vars.push((
            "ASPECT__WORKFLOWS_OTLP_METRICS_URL",
            "http://collector:4318/v1/metrics",
        ));
        let config = Config::from_env(env(&vars)).unwrap();
        assert_eq!(config.instance, "runner-name");
        assert_eq!(config.image_id, None);
        assert_eq!(config.region, None);
        assert_eq!(config.otlp_metrics_url, "http://collector:4318/v1/metrics");
    }

    #[test]
    fn a_missing_bucket_or_storage_path_is_an_error() {
        for missing in [
            "ASPECT_WORKFLOWS_RUNNER_WARMING_BUCKET_URL",
            "ASPECT_WORKFLOWS_RUNNER_STORAGE_PATH",
        ] {
            let vars: Vec<_> = AWS.iter().copied().filter(|(k, _)| *k != missing).collect();
            let error = Config::from_env(env(&vars)).unwrap_err();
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
        let mut config = Config::from_env(env(AWS)).unwrap();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        config.otlp_metrics_url = format!("http://{}/v1/metrics", closed.local_addr().unwrap());
        drop(closed);
        let layout = WarmingLayout::new(&config.storage_path, &config.additional_paths)
            .unwrap()
            .with_root(&root);
        let store = Arc::new(LocalStore::new(&bucket));

        archive_with(&store, &layout, "100", &config).await.unwrap();
        archive_with(&store, &layout, "200", &config).await.unwrap();

        let read = |key: &str| fs::read_to_string(bucket.join(key)).unwrap();
        assert_eq!(read(CACHE_POINTER), "200\n");
        assert_eq!(read(CACHE_POINTER_PREV), "100\n");
        assert!(
            bucket
                .join(archive_prefix("200"))
                .join("manifest.json.zst")
                .exists()
        );
    }
}
