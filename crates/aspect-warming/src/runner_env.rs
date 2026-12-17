//! The runner environment the warming archive and restore read.
//!
//! The Workflows runner bootstrap publishes these variables before its warming
//! stage starts, so the restore it runs and the archives CI jobs run see the
//! same values. Nothing about a runner's paths, user or endpoints is built
//! into the CLI: an unset variable disables what needs it.

/// `s3://NAME` or `gs://NAME`.
pub const BUCKET_URL: &str = "ASPECT_WORKFLOWS_RUNNER_WARMING_BUCKET_URL";
/// The warming set name, the metrics' `warming_set`.
pub const SET: &str = "ASPECT_WORKFLOWS_RUNNER_WARMING_SET";
/// The runner storage path. No warming path may contain it.
pub const STORAGE_PATH: &str = "ASPECT_WORKFLOWS_RUNNER_STORAGE_PATH";
/// Comma-separated standard warming paths, which the restore clears and
/// hands to [`USERNAME`].
pub const STANDARD_PATHS: &str = "ASPECT_WORKFLOWS_RUNNER_WARMING_PATHS";
/// Comma-separated customer-configured warming paths; may be empty.
pub const ADDITIONAL_PATHS: &str = "ASPECT_WORKFLOWS_RUNNER_WARMING_ADDITIONAL_PATHS";
/// The user CI jobs run as, who owns the restored standard paths.
pub const USERNAME: &str = "ASPECT_WORKFLOWS_RUNNER_USERNAME";
/// The file the restore writes the restored version to.
pub const VERSION_FILE: &str = "ASPECT_WORKFLOWS_RUNNER_WARMING_CACHE_VERSION_FILE";
/// The machine image, which pins an archive to it.
pub const IMAGE_ID: &str = "ASPECT_WORKFLOWS_RUNNER_IMAGE_ID";
/// The AWS region, for S3; looked up from the bucket when unset.
pub const REGION: &str = "ASPECT_WORKFLOWS_RUNNER_REGION";
/// The metrics' `service.instance.id` on AWS.
pub const INSTANCE_ID: &str = "ASPECT_WORKFLOWS_RUNNER_INSTANCE_ID";
/// The metrics' `service.instance.id` on GCP.
pub const INSTANCE_NAME: &str = "ASPECT_WORKFLOWS_RUNNER_INSTANCE_NAME";
/// The runner collector's OTLP/HTTP metrics endpoint.
pub const OTLP_METRICS_URL: &str = "ASPECT_WORKFLOWS_RUNNER_OTLP_METRICS_URL";
/// The CI host and runner group, which name a failed archive's alarm line.
pub const CI_HOST: &str = "ASPECT_WORKFLOWS_RUNNER_CI_HOST";
pub const GROUP_NAME: &str = "ASPECT_WORKFLOWS_RUNNER_GROUP_NAME";

/// Reads the runner environment through `var`, so tests can supply their own.
pub struct RunnerEnv<F>(F);

impl<F: Fn(&str) -> Option<String>> RunnerEnv<F> {
    pub fn new(var: F) -> Self {
        Self(var)
    }

    /// `name`'s value, trimmed; unset and blank are both `None`.
    pub fn value(&self, name: &str) -> Option<String> {
        (self.0)(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    pub fn required(&self, name: &str) -> Result<String, String> {
        self.value(name).ok_or_else(|| format!("{name} is not set"))
    }

    /// The metrics' instance identifier for the cloud `bucket_url` names.
    pub fn instance(&self, bucket_url: &str) -> Option<String> {
        self.value(if bucket_url.starts_with("s3://") {
            INSTANCE_ID
        } else {
            INSTANCE_NAME
        })
    }
}

impl RunnerEnv<fn(&str) -> Option<String>> {
    /// This process's environment.
    pub fn process() -> Self {
        Self(|name| std::env::var(name).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_values_are_unset() {
        let env = RunnerEnv::new(|name: &str| match name {
            "A" => Some(" x ".into()),
            "B" => Some("  ".into()),
            _ => None,
        });
        assert_eq!(env.value("A").as_deref(), Some("x"));
        assert_eq!(env.value("B"), None);
        assert_eq!(env.required("B").unwrap_err(), "B is not set");
        assert_eq!(env.required("C").unwrap_err(), "C is not set");
    }

    #[test]
    fn instance_follows_the_cloud() {
        let env = RunnerEnv::new(|name: &str| Some(name.to_string()));
        assert_eq!(env.instance("s3://b").as_deref(), Some(INSTANCE_ID));
        assert_eq!(env.instance("gs://b").as_deref(), Some(INSTANCE_NAME));
    }
}
