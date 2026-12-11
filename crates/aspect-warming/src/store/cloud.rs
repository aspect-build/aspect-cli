//! S3 and GCS through object_store, authenticated by the instance only.
//!
//! The builders are configured explicitly rather than from the environment,
//! so a CI job's own cloud credentials never reach the warming bucket: on
//! AWS the only provider left is the EC2 instance profile through IMDSv2, and
//! on GCP [`GceMetadataToken`] reads the VM's service account token. Requests
//! follow `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY` from the environment.

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use object_store::aws::AmazonS3Builder;
use object_store::buffered::BufWriter;
use object_store::gcp::{GcpCredential, GoogleCloudStorageBuilder};
use object_store::path::Path as ObjectPath;
use object_store::{ClientOptions, CredentialProvider, ObjectStore, ObjectStoreExt};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, mpsc};

use super::{ByteStream, ObjectInfo, Store};
use crate::{Error, Result};

/// Bounds a stalled transfer. object_store's 30 second default covers a whole
/// request, which a multi-gigabyte slice download outlasts.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug)]
pub struct CloudStore {
    inner: Arc<dyn ObjectStore>,
    prefix: String,
}

impl CloudStore {
    /// Opens `s3://bucket[/prefix]` or `gs://bucket[/prefix]`. An S3 bucket's
    /// region is looked up from the bucket when `region` is `None`.
    pub async fn from_url(url: &str, region: Option<&str>) -> Result<Self> {
        let invalid = || Error::Invalid(format!("unsupported bucket URL {url:?}"));
        let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        if bucket.is_empty() {
            return Err(invalid());
        }
        let options = ClientOptions::new().with_timeout(REQUEST_TIMEOUT);
        let inner: Arc<dyn ObjectStore> = match scheme {
            "s3" => {
                let region = match region {
                    Some(region) => region.to_string(),
                    None => object_store::aws::resolve_bucket_region(bucket, &options)
                        .await
                        .map_err(|e| Error::storage(url, e))?,
                };
                Arc::new(
                    AmazonS3Builder::new()
                        .with_bucket_name(bucket)
                        .with_region(region)
                        .with_client_options(options)
                        .build()
                        .map_err(|e| Error::storage(url, e))?,
                )
            }
            "gs" => Arc::new(
                GoogleCloudStorageBuilder::new()
                    .with_bucket_name(bucket)
                    .with_credentials(Arc::new(GceMetadataToken::new()?))
                    .with_client_options(options)
                    .build()
                    .map_err(|e| Error::storage(url, e))?,
            ),
            _ => return Err(invalid()),
        };
        let prefix = prefix.trim_matches('/');
        Ok(Self {
            inner,
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
        })
    }

    fn path(&self, key: &str) -> ObjectPath {
        ObjectPath::from(format!("{}{key}", self.prefix))
    }
}

impl Store for CloudStore {
    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        match self.inner.get(&self.path(key)).await {
            Ok(result) => Ok(Some(
                result.bytes().await.map_err(|e| Error::storage(key, e))?,
            )),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(Error::storage(key, e)),
        }
    }

    async fn get_stream(&self, key: &str) -> Result<ByteStream> {
        let result = match self.inner.get(&self.path(key)).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => {
                return Err(Error::NotFound {
                    key: key.to_string(),
                });
            }
            Err(e) => return Err(Error::storage(key, e)),
        };
        let key = key.to_string();
        Ok(Box::pin(result.into_stream().map(move |chunk| {
            chunk.map_err(|e| Error::storage(&key, e))
        })))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        let full = self.path(prefix);
        let objects: Vec<_> = self
            .inner
            .list(Some(&full))
            .try_collect()
            .await
            .map_err(|e| Error::storage(prefix, e))?;
        let mut out: Vec<ObjectInfo> = objects
            .into_iter()
            .filter_map(|meta| {
                let key = meta
                    .location
                    .as_ref()
                    .strip_prefix(&self.prefix)?
                    .to_string();
                key.starts_with(prefix).then_some(ObjectInfo {
                    key,
                    size: meta.size,
                })
            })
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        self.inner
            .put(&self.path(key), data.into())
            .await
            .map(|_| ())
            .map_err(|e| Error::storage(key, e))
    }

    async fn put_stream(
        &self,
        key: &str,
        mut chunks: mpsc::Receiver<io::Result<Bytes>>,
    ) -> Result<()> {
        let mut writer = BufWriter::new(Arc::clone(&self.inner), self.path(key));
        while let Some(chunk) = chunks.recv().await {
            let written = match chunk {
                Ok(chunk) => writer.write_all(&chunk).await,
                Err(e) => Err(e),
            };
            if let Err(e) = written {
                let _ = writer.abort().await;
                return Err(Error::storage(key, e));
            }
        }
        writer.shutdown().await.map_err(|e| Error::storage(key, e))
    }
}

/// The GCE metadata server's token for the VM's default service account.
///
/// object_store's own provider is used only when no application default
/// credentials file exists under `$HOME`, which a CI job can create.
#[derive(Debug)]
struct GceMetadataToken {
    client: reqwest::Client,
    cached: Mutex<Option<(Arc<GcpCredential>, Instant)>>,
}

const GCE_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
/// Refresh this long before expiry, so a token never lapses mid-request.
const GCE_TOKEN_MIN_TTL: Duration = Duration::from_secs(5 * 60);
const GCE_ATTEMPTS: u32 = 5;

#[derive(Deserialize)]
struct GceToken {
    access_token: String,
    expires_in: u64,
}

impl GceMetadataToken {
    fn new() -> Result<Self> {
        // The metadata server is link-local and never reachable via a proxy.
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| Error::Invalid(format!("metadata client: {e}")))?;
        Ok(Self {
            client,
            cached: Mutex::new(None),
        })
    }

    async fn fetch(&self) -> std::result::Result<GceToken, String> {
        let response = self
            .client
            .get(GCE_TOKEN_URL)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.to_string())?;
        let body = response.bytes().await.map_err(|e| e.to_string())?;
        serde_json::from_slice(&body).map_err(|e| e.to_string())
    }
}

#[async_trait]
impl CredentialProvider for GceMetadataToken {
    type Credential = GcpCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<GcpCredential>> {
        let mut cached = self.cached.lock().await;
        if let Some((credential, expiry)) = cached.as_ref()
            && Instant::now() + GCE_TOKEN_MIN_TTL < *expiry
        {
            return Ok(Arc::clone(credential));
        }
        let mut last_error = String::new();
        for attempt in 0..GCE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200 << attempt)).await;
            }
            match self.fetch().await {
                Ok(token) => {
                    let credential = Arc::new(GcpCredential {
                        bearer: token.access_token,
                    });
                    let expiry = Instant::now() + Duration::from_secs(token.expires_in);
                    *cached = Some((Arc::clone(&credential), expiry));
                    return Ok(credential);
                }
                Err(e) => last_error = e,
            }
        }
        Err(object_store::Error::Generic {
            store: "GCS",
            source: format!("GCE metadata token after {GCE_ATTEMPTS} attempts: {last_error}")
                .into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parses_bucket_urls_without_network() {
        let s3 = CloudStore::from_url("s3://bucket/some/prefix/", Some("us-west-2"))
            .await
            .unwrap();
        assert_eq!(
            s3.path("cache-pointer").as_ref(),
            "some/prefix/cache-pointer"
        );
        let gs = CloudStore::from_url("gs://bucket", None).await.unwrap();
        assert_eq!(gs.path("cache-pointer").as_ref(), "cache-pointer");
        for url in ["bucket", "s3://", "http://bucket", "file:///tmp"] {
            assert!(
                CloudStore::from_url(url, Some("us-west-2")).await.is_err(),
                "{url}"
            );
        }
    }
}
