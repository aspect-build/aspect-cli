//! [`LifecycleStore`] for S3 and GCS.
//!
//! object_store cannot tag an existing S3 object, so [`S3Tagging`] sends
//! `PutObjectTagging` itself: signed by object_store's own SigV4
//! [`AwsAuthorizer`] with the credentials of the store (the instance
//! profile), through an HTTP client built from the store's
//! [`ClientOptions`]. Marking on GCS is object_store's rename, a copy and a
//! delete.

use std::time::Duration;

use base64::Engine;
use futures_util::TryStreamExt;
use md5::{Digest, Md5};
use object_store::aws::{AmazonS3, AwsAuthorizer, AwsCredentialProvider};
use object_store::client::{
    HttpClient, HttpConnector, HttpRequest, HttpRequestBody, ReqwestConnector,
};
use object_store::{ClientOptions, ObjectStoreExt};
use reqwest::Method;
use reqwest::header::{CONTENT_TYPE, HeaderName, HeaderValue};

use super::CloudStore;
use crate::store::ObjectInfo;
use crate::store::lifecycle::{
    DELETE_MARK_SUFFIX, DELETE_MARK_TAG, LifecycleStore, MarkStyle, ModifiedObject,
};
use crate::{Error, Result};

const TAGGING_ATTEMPTS: u32 = 3;
/// A tagging request is small, and the store's own client has no timeout.
const TAGGING_TIMEOUT: Duration = Duration::from_secs(60);
const CONTENT_MD5: HeaderName = HeaderName::from_static("content-md5");

/// Sends `PutObjectTagging` for one S3 bucket.
#[derive(Debug)]
pub(super) struct S3Tagging {
    credentials: AwsCredentialProvider,
    region: String,
    /// object_store's default path-style endpoint for the bucket.
    endpoint: String,
    client: HttpClient,
}

impl S3Tagging {
    pub(super) fn new(
        store: &AmazonS3,
        bucket: &str,
        region: &str,
        options: &ClientOptions,
    ) -> Result<Self> {
        let client = ReqwestConnector::default()
            .connect(&options.clone().with_timeout(TAGGING_TIMEOUT))
            .map_err(|e| Error::storage(bucket, e))?;
        Ok(Self::with_client(
            store.credentials().clone(),
            bucket,
            region,
            client,
        ))
    }

    fn with_client(
        credentials: AwsCredentialProvider,
        bucket: &str,
        region: &str,
        client: HttpClient,
    ) -> Self {
        Self {
            credentials,
            region: region.to_string(),
            endpoint: format!("https://s3.{region}.amazonaws.com/{bucket}"),
            client,
        }
    }

    /// Replaces the object's tags with `DeleteMark=1`, retrying transport
    /// errors, throttling and server errors.
    async fn tag(&self, object: &str, key: &str) -> Result<()> {
        let mut last_error = String::new();
        for attempt in 0..TAGGING_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200 << attempt)).await;
            }
            let credential = self
                .credentials
                .get_credential()
                .await
                .map_err(|e| Error::storage(key, e))?;
            let mut request = tagging_request(&self.endpoint, object)?;
            AwsAuthorizer::new(&credential, "s3", &self.region).authorize(&mut request, None);
            match self.client.execute(request).await {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) => {
                    let status = response.status();
                    let body = response.into_body().bytes().await.unwrap_or_default();
                    let body = String::from_utf8_lossy(&body);
                    last_error = format!("PutObjectTagging: HTTP {status}: {}", body.trim());
                    if !(status.is_server_error() || status.as_u16() == 429) {
                        break;
                    }
                }
                Err(e) => last_error = format!("PutObjectTagging: {e}"),
            }
        }
        Err(Error::storage(key, last_error))
    }
}

/// The `PutObjectTagging` request that sets `DeleteMark=1` on `object` (the
/// full key in the bucket), before signing. S3 requires an integrity header
/// on this request, hence `Content-MD5`.
fn tagging_request(endpoint: &str, object: &str) -> Result<HttpRequest> {
    let (tag, value) = DELETE_MARK_TAG;
    let body = format!(
        r#"<Tagging xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><TagSet><Tag><Key>{tag}</Key><Value>{value}</Value></Tag></TagSet></Tagging>"#
    );
    let md5 = base64::engine::general_purpose::STANDARD.encode(Md5::digest(body.as_bytes()));
    let url = format!("{endpoint}/{}?tagging", encode_key(object));
    let mut request = HttpRequest::new(HttpRequestBody::from(body));
    *request.method_mut() = Method::PUT;
    *request.uri_mut() = url
        .parse()
        .map_err(|e| Error::Invalid(format!("tagging URL {url}: {e}")))?;
    let headers = request.headers_mut();
    headers.insert(
        CONTENT_MD5,
        HeaderValue::from_str(&md5).expect("base64 is a valid header value"),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/xml"));
    Ok(request)
}

/// URI-encodes a key as SigV4 canonicalizes an S3 path: every byte but the
/// unreserved characters and `/`.
fn encode_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl LifecycleStore for CloudStore {
    fn mark_style(&self) -> MarkStyle {
        if self.s3.is_some() {
            MarkStyle::Tag
        } else {
            MarkStyle::Rename
        }
    }

    async fn list_modified(&self, prefix: &str) -> Result<Vec<ModifiedObject>> {
        let objects: Vec<_> = super::bounded(prefix, super::REQUEST_TIMEOUT, async {
            self.inner
                .list(Some(&self.path(prefix)))
                .try_collect()
                .await
                .map_err(|e| Error::storage(prefix, e))
        })
        .await?;
        let mut out: Vec<ModifiedObject> = objects
            .into_iter()
            .filter_map(|meta| {
                let key = meta
                    .location
                    .as_ref()
                    .strip_prefix(&self.prefix)?
                    .to_string();
                key.starts_with(prefix).then(|| ModifiedObject {
                    info: ObjectInfo {
                        key,
                        size: meta.size,
                    },
                    last_modified: meta.last_modified.into(),
                })
            })
            .collect();
        out.sort_by(|a, b| a.info.key.cmp(&b.info.key));
        Ok(out)
    }

    async fn mark_for_deletion(&self, key: &str) -> Result<()> {
        let from = self.path(key);
        match &self.s3 {
            Some(s3) => s3.tag(from.as_ref(), key).await,
            None => {
                super::bounded(key, super::REQUEST_TIMEOUT, async {
                    self.inner
                        .rename(&from, &self.path(&format!("{key}{DELETE_MARK_SUFFIX}")))
                        .await
                        .map_err(|e| Error::storage(key, e))
                })
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use bytes::Bytes;
    use object_store::StaticCredentialProvider;
    use object_store::aws::AwsCredential;
    use object_store::client::{HttpError, HttpResponse, HttpResponseBody, HttpService};
    use object_store::gcp::{GcpCredential, GoogleCloudStorageBuilder};
    use sha2::Sha256;

    use super::*;

    const KEY_ID: &str = "AKIDEXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
    const TOKEN: &str = "session-token";
    const REGION: &str = "us-west-2";
    const OBJECT: &str = "runners/archives/warming-1700000000/00.tar.zst";

    #[derive(Debug, Clone)]
    struct Sent {
        method: String,
        uri: String,
        headers: Vec<(String, String)>,
    }

    impl Sent {
        fn header(&self, name: &str) -> &str {
            self.headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
                .unwrap_or_else(|| panic!("no {name} header in {self:?}"))
        }
    }

    /// Records each request and answers with the next status (200 once the
    /// list runs out).
    #[derive(Debug, Clone, Default)]
    struct FakeHttp {
        sent: Arc<Mutex<Vec<Sent>>>,
        statuses: Arc<Mutex<Vec<u16>>>,
    }

    #[async_trait]
    impl HttpService for FakeHttp {
        async fn call(&self, request: HttpRequest) -> std::result::Result<HttpResponse, HttpError> {
            self.sent.lock().unwrap().push(Sent {
                method: request.method().to_string(),
                uri: request.uri().to_string(),
                headers: request
                    .headers()
                    .iter()
                    .map(|(n, v)| (n.to_string(), v.to_str().unwrap().to_string()))
                    .collect(),
            });
            let mut statuses = self.statuses.lock().unwrap();
            let status = if statuses.is_empty() {
                200
            } else {
                statuses.remove(0)
            };
            let mut response = HttpResponse::new(HttpResponseBody::from(Bytes::new()));
            *response.status_mut() = status.try_into().unwrap();
            Ok(response)
        }
    }

    impl HttpConnector for FakeHttp {
        fn connect(&self, _: &ClientOptions) -> object_store::Result<HttpClient> {
            Ok(HttpClient::new(self.clone()))
        }
    }

    fn s3_store(http: &FakeHttp) -> CloudStore {
        let credentials: AwsCredentialProvider =
            Arc::new(StaticCredentialProvider::new(AwsCredential {
                key_id: KEY_ID.into(),
                secret_key: SECRET.into(),
                token: Some(TOKEN.into()),
            }));
        let tagging =
            S3Tagging::with_client(credentials, "bucket", REGION, HttpClient::new(http.clone()));
        CloudStore {
            inner: Arc::new(object_store::memory::InMemory::new()),
            prefix: "runners/".into(),
            s3: Some(Arc::new(tagging)),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sha256_hex(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }

    fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
        let mut block = [0u8; 64];
        if key.len() > 64 {
            block[..32].copy_from_slice(&Sha256::digest(key));
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let pad = |byte: u8| block.iter().map(|b| b ^ byte).collect::<Vec<u8>>();
        let inner = Sha256::new()
            .chain_update(pad(0x36))
            .chain_update(data)
            .finalize();
        Sha256::new()
            .chain_update(pad(0x5c))
            .chain_update(inner)
            .finalize()
            .to_vec()
    }

    /// SigV4 from the AWS documentation, written out independently of
    /// object_store, for a request whose canonical form is given whole.
    fn sigv4(secret: &str, amz_date: &str, region: &str, canonical_request: &str) -> String {
        let day = &amz_date[..8];
        let scope = format!("{day}/{region}/s3/aws4_request");
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );
        let mut key = hmac_sha256(format!("AWS4{secret}").as_bytes(), day.as_bytes());
        for part in [region, "s3", "aws4_request"] {
            key = hmac_sha256(&key, part.as_bytes());
        }
        hex(&hmac_sha256(&key, to_sign.as_bytes()))
    }

    /// The reference signer against the GET Object example in the S3 SigV4
    /// documentation, so a mistake in it cannot vouch for a wrong request.
    #[test]
    fn reference_signer_matches_the_aws_example() {
        let canonical = "GET\n/test.txt\n\nhost:examplebucket.s3.amazonaws.com\nrange:bytes=0-9\nx-amz-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\nx-amz-date:20130524T000000Z\n\nhost;range;x-amz-content-sha256;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(
            sigv4(
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "20130524T000000Z",
                "us-east-1",
                canonical
            ),
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[tokio::test]
    async fn s3_marking_sends_a_signed_put_object_tagging() {
        let http = FakeHttp::default();
        let store = s3_store(&http);
        assert_eq!(store.mark_style(), MarkStyle::Tag);
        store
            .mark_for_deletion("archives/warming-1700000000/00.tar.zst")
            .await
            .unwrap();

        let sent = http.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        let request = &sent[0];
        assert_eq!(request.method, "PUT");
        assert_eq!(
            request.uri,
            format!("https://s3.{REGION}.amazonaws.com/bucket/{OBJECT}?tagging")
        );
        let body = r#"<Tagging xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><TagSet><Tag><Key>DeleteMark</Key><Value>1</Value></Tag></TagSet></Tagging>"#;
        assert_eq!(
            request.header("content-md5"),
            base64::engine::general_purpose::STANDARD.encode(Md5::digest(body))
        );
        assert_eq!(
            request.header("x-amz-content-sha256"),
            sha256_hex(body.as_bytes())
        );
        assert_eq!(request.header("x-amz-security-token"), TOKEN);

        let amz_date = request.header("x-amz-date");
        assert_eq!(amz_date.len(), 16, "{amz_date}");
        let signed =
            "content-md5;content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token";
        let canonical = format!(
            "PUT\n/bucket/{OBJECT}\ntagging=\n\
             content-md5:{}\ncontent-type:application/xml\nhost:s3.{REGION}.amazonaws.com\n\
             x-amz-content-sha256:{}\nx-amz-date:{amz_date}\nx-amz-security-token:{TOKEN}\n\n\
             {signed}\n{}",
            request.header("content-md5"),
            sha256_hex(body.as_bytes()),
            sha256_hex(body.as_bytes()),
        );
        assert_eq!(
            request.header("authorization"),
            format!(
                "AWS4-HMAC-SHA256 Credential={KEY_ID}/{}/{REGION}/s3/aws4_request, \
                 SignedHeaders={signed}, Signature={}",
                &amz_date[..8],
                sigv4(SECRET, amz_date, REGION, &canonical)
            )
        );
    }

    #[tokio::test]
    async fn s3_marking_retries_server_errors_but_not_refusals() {
        let http = FakeHttp::default();
        *http.statuses.lock().unwrap() = vec![503, 200];
        let store = s3_store(&http);
        store.mark_for_deletion("archives/a").await.unwrap();
        assert_eq!(http.sent.lock().unwrap().len(), 2);

        let http = FakeHttp::default();
        *http.statuses.lock().unwrap() = vec![403, 200];
        let store = s3_store(&http);
        let error = store.mark_for_deletion("archives/a").await.unwrap_err();
        assert!(error.to_string().contains("HTTP 403"), "{error}");
        assert_eq!(http.sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn keys_are_encoded_as_sigv4_canonicalizes_them() {
        assert_eq!(
            encode_key("archives/warming-1/00.tar.zst"),
            "archives/warming-1/00.tar.zst"
        );
        assert_eq!(encode_key("a b/c+d~e"), "a%20b/c%2Bd~e");
    }

    #[tokio::test]
    async fn gcs_marking_copies_to_the_suffixed_name_then_deletes() {
        let http = FakeHttp::default();
        let inner = GoogleCloudStorageBuilder::new()
            .with_bucket_name("bucket")
            .with_credentials(Arc::new(StaticCredentialProvider::new(GcpCredential {
                bearer: "token".into(),
            })))
            .with_http_connector(http.clone())
            .build()
            .unwrap();
        let store = CloudStore {
            inner: Arc::new(inner),
            prefix: String::new(),
            s3: None,
        };
        assert_eq!(store.mark_style(), MarkStyle::Rename);
        store
            .mark_for_deletion("archives/warming-1/00.tar.zst")
            .await
            .unwrap();

        let sent = http.sent.lock().unwrap().clone();
        let calls: Vec<(&str, &str)> = sent
            .iter()
            .map(|s| (s.method.as_str(), s.uri.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                (
                    "PUT",
                    "https://storage.googleapis.com/bucket/archives%2Fwarming%2D1%2F00%2Etar%2Ezst%2DDeleteMark"
                ),
                (
                    "DELETE",
                    "https://storage.googleapis.com/bucket/archives%2Fwarming%2D1%2F00%2Etar%2Ezst"
                ),
            ]
        );
        assert_eq!(
            sent[0].header("x-goog-copy-source"),
            "bucket/archives%2Fwarming%2D1%2F00%2Etar%2Ezst"
        );
    }
}
