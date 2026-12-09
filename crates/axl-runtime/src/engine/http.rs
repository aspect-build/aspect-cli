use allocative::Allocative;
use derive_more::Display;
use futures::FutureExt;
use futures::TryStreamExt;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::Client as HyperClient;
use hyperlocal::{UnixClientExt, Uri as UnixUri};
use reqwest::redirect::Policy;
use ssri::{Integrity, IntegrityChecker};
use starlark::StarlarkResultExt;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::values::AllocValue;
use starlark::values::dict::UnpackDictEntries;
use starlark::values::none::NoneOr;
use starlark::values::{Heap, NoSerialize, ProvidesStaticType, ValueLike};
use starlark::values::{StarlarkValue, starlark_value};
use starlark::{starlark_module, starlark_simple_value, values};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use tokio::fs::OpenOptions;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::engine::std::stream::Readable as StdReadable;

/// How to build the request body — determined synchronously before entering the async block.
enum BodyKind {
    String(String),
    File(Arc<Mutex<std::fs::File>>),
    SyncReadable(StdReadable),
    Empty,
}

use super::r#async::future::FutureAlloc;
use super::r#async::future::FutureOf;

#[derive(Clone, Debug, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("<Http>")]
pub struct Http {
    #[allocative(skip)]
    client: reqwest::Client,
}

/// Maximum gap between successive reads on a single response. Resets
/// every time bytes arrive, so a slow-but-progressing transfer (a
/// large artifact upload on a 1 Mbps CI link) is fine — only stalls
/// (hung peer, dropped connection without TCP RST, half-closed
/// socket) trip the limit. AXL feature handlers run synchronously,
/// so a stuck request would otherwise pin the whole task.
///
/// We deliberately do NOT set a total `timeout(...)`: that would cap
/// every transfer regardless of whether bytes are flowing and would
/// regress legitimate long uploads/downloads on slow CI links.
const DEFAULT_HTTP_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// TCP/TLS handshake ceiling. Connection setup should never take
/// long; DNS or handshake stalls fail fast instead of waiting for
/// the read window to expire.
const DEFAULT_HTTP_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The `QUERY` method (RFC 10008). Neither `http::Method` nor `reqwest::Method`
/// carries a constant for it yet, so it is spelled out here.
const QUERY_METHOD: &str = "QUERY";

impl Http {
    /// The client behind `ctx.http()`, as [`Http::builder`] sets it up.
    pub fn new() -> Self {
        Self {
            client: Self::builder()
                .build()
                .expect("failed to build the http client"),
        }
    }

    /// A builder of the client behind `ctx.http()`, for requests made from
    /// Rust: it follows up to 10 redirects and has the read and connect
    /// timeouts above. It honours the proxy environment variables, except
    /// in this crate's tests, whose requests go to local servers whatever
    /// proxy the host sets.
    pub(crate) fn builder() -> reqwest::ClientBuilder {
        let builder = reqwest::Client::builder()
            .user_agent("AXL-Runtime")
            // This is the default but lets be explicit.
            .redirect(Policy::limited(10))
            .read_timeout(DEFAULT_HTTP_READ_TIMEOUT)
            .connect_timeout(DEFAULT_HTTP_CONNECT_TIMEOUT);
        #[cfg(test)]
        let builder = builder.no_proxy();
        builder
    }
}

#[starlark_value(type = "Http")]
impl<'v> StarlarkValue<'v> for Http {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("http_methods", http_methods);
        Some(RES.methods())
    }
}

starlark_simple_value!(Http);

/// Converts a hex-encoded SHA-256 hash to an SRI Integrity object.
fn sha256_hex_to_integrity(hex: &str) -> Result<Integrity, String> {
    // Decode hex to bytes
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|e| format!("invalid hex in sha256: {}", e))?;

    if bytes.len() != 32 {
        return Err(format!(
            "sha256 must be 64 hex characters (32 bytes), got {} characters",
            hex.len()
        ));
    }

    // Base64 encode and create SRI string
    use base64::{Engine, engine::general_purpose::STANDARD};
    let b64 = STANDARD.encode(&bytes);
    let sri_string = format!("sha256-{}", b64);

    Integrity::from_str(&sri_string).map_err(|e| format!("failed to create integrity: {}", e))
}

/// Processor for streaming checksum verification.
enum ChecksumProcessor {
    /// Verify against a known integrity value.
    Check(IntegrityChecker),
    /// No checksum processing.
    None,
}

impl ChecksumProcessor {
    fn new_check(integrity: Integrity) -> Self {
        ChecksumProcessor::Check(IntegrityChecker::new(integrity))
    }

    fn update<B: AsRef<[u8]>>(&mut self, data: B) {
        match self {
            ChecksumProcessor::Check(checker) => checker.input(data),
            ChecksumProcessor::None => {}
        }
    }

    fn finalize(self) -> Result<(), String> {
        match self {
            ChecksumProcessor::Check(checker) => checker
                .result()
                .map(|_| ())
                .map_err(|e| format!("checksum mismatch: {}", e)),
            ChecksumProcessor::None => Ok(()),
        }
    }
}

#[starlark_module]
pub(crate) fn http_methods(registry: &mut MethodsBuilder) {
    /// Downloads a file from a URL to a local path. A file already at
    /// `output` is truncated before the body is written, and keeps its
    /// permissions: `mode` applies only to a file the download creates.
    ///
    /// If both `integrity` and `sha256` are specified, `integrity` takes precedence.
    /// The checksum is verified in a streaming fashion during download.
    fn download<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] url: values::StringValue,
        #[starlark(require = named)] output: String,
        #[starlark(require = named)] mode: u32,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        headers: UnpackDictEntries<values::StringValue, values::StringValue>,
        #[starlark(require = named)] integrity: Option<String>,
        #[starlark(require = named)] sha256: Option<String>,
    ) -> anyhow::Result<FutureOf<'v, HttpResponse>> {
        let client = &this.downcast_ref_err::<Http>().into_anyhow_result()?.client;
        let mut req = client.get(url.as_str().to_string());
        for (key, value) in headers.entries {
            req = req.header(key.as_str(), value.as_str());
        }

        // Parse the integrity value from either the SRI string or hex sha256
        let expected_integrity: Option<Integrity> = if let Some(ref sri) = integrity {
            Some(
                Integrity::from_str(sri)
                    .map_err(|e| anyhow::anyhow!("invalid integrity string: {}", e))?,
            )
        } else if let Some(ref hex) = sha256 {
            Some(sha256_hex_to_integrity(hex).map_err(|e| anyhow::anyhow!("{}", e))?)
        } else {
            None
        };

        let fut = async move {
            let res = req.send().await?.error_for_status()?;
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(mode)
                .open(&output)
                .await?;
            let response = HttpResponse::from(&res);
            let mut stream = res.bytes_stream();

            // Create processor based on whether we have an expected integrity
            let mut processor = match expected_integrity {
                Some(integrity) => ChecksumProcessor::new_check(integrity),
                None => ChecksumProcessor::None,
            };

            while let Some(bytes) = stream.try_next().await? {
                processor.update(&bytes);
                file.write_all(&bytes).await?;
            }

            // Verify checksum after download completes
            processor
                .finalize()
                .map_err(|e| anyhow::anyhow!("{}: {}", output, e))?;

            // Ensure the fd is synchronously closed before returning.
            // tokio::fs::File::drop is non-async: it sends the underlying
            // std::fs::File to a blocking thread for closure. If the caller
            // renames this file and exec()s it before that thread runs, the
            // kernel sees an open write fd on the inode and returns ETXTBSY
            // (errno 26). into_std().await completes all pending blocking
            // ops and returns a std::fs::File whose drop is synchronous,
            // guaranteeing the write fd is gone before we return.
            drop(file.into_std().await);

            Ok(response)
        };

        Ok(FutureOf::from_future(fut))
    }

    fn get<'v>(
        this: values::Value<'v>,
        #[starlark(require = named)] url: values::StringValue,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        headers: UnpackDictEntries<values::StringValue, values::StringValue>,
        #[starlark(require = named, default = NoneOr::None)] unix_socket: NoneOr<String>,
    ) -> anyhow::Result<FutureOf<'v, HttpResponse>> {
        let url_str = url.as_str().to_string();
        let headers_vec: Vec<(String, String)> = headers
            .entries
            .into_iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();

        match unix_socket.into_option() {
            Some(socket) => {
                let fut = async move {
                    let client = HyperClient::unix();
                    let parsed = url::Url::parse(&url_str)
                        .map_err(|e| anyhow::anyhow!("invalid url: {}", e))?;
                    let path_and_query = match parsed.query() {
                        Some(q) => format!("{}?{}", parsed.path(), q),
                        None => parsed.path().to_owned(),
                    };
                    let uri: hyper::Uri = UnixUri::new(&socket, &path_and_query).into();

                    let mut req = hyper::Request::builder().method("GET").uri(uri);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    let req = req
                        .body(Empty::<Bytes>::new())
                        .map_err(|e| anyhow::anyhow!("failed to build request: {}", e))?;

                    let res = client
                        .request(req)
                        .await
                        .map_err(|e| anyhow::anyhow!("request failed: {}", e))?;

                    let status = res.status().as_u16();
                    let resp_headers = header_pairs(res.headers());
                    let body: Bytes = res
                        .into_body()
                        .collect()
                        .await
                        .map_err(|e| anyhow::anyhow!("failed to read body: {}", e))?
                        .to_bytes();
                    let body = String::from_utf8_lossy(&body).to_string();

                    Ok(HttpResponse {
                        status,
                        headers: resp_headers,
                        body,
                    })
                };
                Ok(FutureOf::from_future(fut.boxed()))
            }
            None => {
                let client = this
                    .downcast_ref_err::<Http>()
                    .into_anyhow_result()?
                    .client
                    .clone();
                let fut = async move {
                    let mut req = client.get(&url_str);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    let res = req.send().await?;
                    let response = HttpResponse::from_response(res).await?;
                    Ok(response)
                };
                Ok(FutureOf::from_future(fut.boxed()))
            }
        }
    }

    fn delete<'v>(
        this: values::Value<'v>,
        #[starlark(require = named)] url: values::StringValue,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        headers: UnpackDictEntries<values::StringValue, values::StringValue>,
        #[starlark(require = named, default = NoneOr::None)] data: NoneOr<values::Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] unix_socket: NoneOr<String>,
    ) -> anyhow::Result<FutureOf<'v, HttpResponse>> {
        let url_str = url.as_str().to_string();
        let headers_vec: Vec<(String, String)> = headers
            .entries
            .into_iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();

        let body_kind = build_body_kind(data)?;

        match unix_socket.into_option() {
            Some(socket) => {
                let fut = async move {
                    let client = HyperClient::unix();
                    let parsed = url::Url::parse(&url_str)
                        .map_err(|e| anyhow::anyhow!("invalid url: {}", e))?;
                    let path_and_query = match parsed.query() {
                        Some(q) => format!("{}?{}", parsed.path(), q),
                        None => parsed.path().to_owned(),
                    };
                    let uri: hyper::Uri = UnixUri::new(&socket, &path_and_query).into();

                    let body_bytes = body_kind_to_bytes(body_kind).await?;

                    let mut req = hyper::Request::builder().method("DELETE").uri(uri);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    let req = req
                        .body(Full::new(Bytes::from(body_bytes)))
                        .map_err(|e| anyhow::anyhow!("failed to build request: {}", e))?;

                    let res = client
                        .request(req)
                        .await
                        .map_err(|e| anyhow::anyhow!("request failed: {}", e))?;

                    let status = res.status().as_u16();
                    let resp_headers = header_pairs(res.headers());
                    let body: Bytes = res
                        .into_body()
                        .collect()
                        .await
                        .map_err(|e| anyhow::anyhow!("failed to read body: {}", e))?
                        .to_bytes();
                    let body = String::from_utf8_lossy(&body).to_string();

                    Ok(HttpResponse {
                        status,
                        headers: resp_headers,
                        body,
                    })
                };
                Ok(FutureOf::from_future(fut.boxed()))
            }
            None => {
                let client = this
                    .downcast_ref_err::<Http>()
                    .into_anyhow_result()?
                    .client
                    .clone();
                let fut = async move {
                    let mut req = client.delete(&url_str);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    req = apply_body_kind(req, body_kind).await?;
                    let res = req.send().await?;
                    let response = HttpResponse::from_response(res).await?;
                    Ok(response)
                };
                Ok(FutureOf::from_future(fut.boxed()))
            }
        }
    }

    fn post<'v>(
        this: values::Value<'v>,
        #[starlark(require = named)] url: values::StringValue,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        headers: UnpackDictEntries<values::StringValue, values::StringValue>,
        #[starlark(require = named, default = NoneOr::None)] data: NoneOr<values::Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] unix_socket: NoneOr<String>,
    ) -> anyhow::Result<FutureOf<'v, HttpResponse>> {
        let url_str = url.as_str().to_string();
        let headers_vec: Vec<(String, String)> = headers
            .entries
            .into_iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();

        let body_kind = build_body_kind(data)?;

        match unix_socket.into_option() {
            Some(socket) => {
                let fut = async move {
                    let client = HyperClient::unix();
                    let parsed = url::Url::parse(&url_str)
                        .map_err(|e| anyhow::anyhow!("invalid url: {}", e))?;
                    let path_and_query = match parsed.query() {
                        Some(q) => format!("{}?{}", parsed.path(), q),
                        None => parsed.path().to_owned(),
                    };
                    let uri: hyper::Uri = UnixUri::new(&socket, &path_and_query).into();

                    let body_bytes = body_kind_to_bytes(body_kind).await?;

                    let mut req = hyper::Request::builder().method("POST").uri(uri);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    let req = req
                        .body(Full::new(Bytes::from(body_bytes)))
                        .map_err(|e| anyhow::anyhow!("failed to build request: {}", e))?;

                    let res = client
                        .request(req)
                        .await
                        .map_err(|e| anyhow::anyhow!("request failed: {}", e))?;

                    let status = res.status().as_u16();
                    let resp_headers = header_pairs(res.headers());
                    let body: Bytes = res
                        .into_body()
                        .collect()
                        .await
                        .map_err(|e| anyhow::anyhow!("failed to read body: {}", e))?
                        .to_bytes();
                    let body = String::from_utf8_lossy(&body).to_string();

                    Ok(HttpResponse {
                        status,
                        headers: resp_headers,
                        body,
                    })
                };
                Ok(FutureOf::from_future(fut))
            }
            None => {
                let client = this
                    .downcast_ref_err::<Http>()
                    .into_anyhow_result()?
                    .client
                    .clone();
                let fut = async move {
                    let mut req = client.post(&url_str);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    req = apply_body_kind(req, body_kind).await?;
                    let res = req.send().await?;
                    let response = HttpResponse::from_response(res).await?;
                    Ok(response)
                };
                Ok(FutureOf::from_future(fut))
            }
        }
    }

    fn put<'v>(
        this: values::Value<'v>,
        #[starlark(require = named)] url: values::StringValue,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        headers: UnpackDictEntries<values::StringValue, values::StringValue>,
        #[starlark(require = named, default = NoneOr::None)] data: NoneOr<values::Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] unix_socket: NoneOr<String>,
    ) -> anyhow::Result<FutureOf<'v, HttpResponse>> {
        let url_str = url.as_str().to_string();
        let headers_vec: Vec<(String, String)> = headers
            .entries
            .into_iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();

        let body_kind = build_body_kind(data)?;

        match unix_socket.into_option() {
            Some(socket) => {
                let fut = async move {
                    let client = HyperClient::unix();
                    let parsed = url::Url::parse(&url_str)
                        .map_err(|e| anyhow::anyhow!("invalid url: {}", e))?;
                    let path_and_query = match parsed.query() {
                        Some(q) => format!("{}?{}", parsed.path(), q),
                        None => parsed.path().to_owned(),
                    };
                    let uri: hyper::Uri = UnixUri::new(&socket, &path_and_query).into();

                    let body_bytes = body_kind_to_bytes(body_kind).await?;

                    let mut req = hyper::Request::builder().method("PUT").uri(uri);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    let req = req
                        .body(Full::new(Bytes::from(body_bytes)))
                        .map_err(|e| anyhow::anyhow!("failed to build request: {}", e))?;

                    let res = client
                        .request(req)
                        .await
                        .map_err(|e| anyhow::anyhow!("request failed: {}", e))?;

                    let status = res.status().as_u16();
                    let resp_headers = header_pairs(res.headers());
                    let body: Bytes = res
                        .into_body()
                        .collect()
                        .await
                        .map_err(|e| anyhow::anyhow!("failed to read body: {}", e))?
                        .to_bytes();
                    let body = String::from_utf8_lossy(&body).to_string();

                    Ok(HttpResponse {
                        status,
                        headers: resp_headers,
                        body,
                    })
                };
                Ok(FutureOf::from_future(fut))
            }
            None => {
                let client = this
                    .downcast_ref_err::<Http>()
                    .into_anyhow_result()?
                    .client
                    .clone();
                let fut = async move {
                    let mut req = client.put(&url_str);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    req = apply_body_kind(req, body_kind).await?;
                    let res = req.send().await?;
                    let response = HttpResponse::from_response(res).await?;
                    Ok(response)
                };
                Ok(FutureOf::from_future(fut))
            }
        }
    }

    fn patch<'v>(
        this: values::Value<'v>,
        #[starlark(require = named)] url: values::StringValue,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        headers: UnpackDictEntries<values::StringValue, values::StringValue>,
        #[starlark(require = named, default = NoneOr::None)] data: NoneOr<values::Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] unix_socket: NoneOr<String>,
    ) -> anyhow::Result<FutureOf<'v, HttpResponse>> {
        let url_str = url.as_str().to_string();
        let headers_vec: Vec<(String, String)> = headers
            .entries
            .into_iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();

        let body_kind = build_body_kind(data)?;

        match unix_socket.into_option() {
            Some(socket) => {
                let fut = async move {
                    let client = HyperClient::unix();
                    let parsed = url::Url::parse(&url_str)
                        .map_err(|e| anyhow::anyhow!("invalid url: {}", e))?;
                    let path_and_query = match parsed.query() {
                        Some(q) => format!("{}?{}", parsed.path(), q),
                        None => parsed.path().to_owned(),
                    };
                    let uri: hyper::Uri = UnixUri::new(&socket, &path_and_query).into();

                    let body_bytes = body_kind_to_bytes(body_kind).await?;

                    let mut req = hyper::Request::builder().method("PATCH").uri(uri);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    let req = req
                        .body(Full::new(Bytes::from(body_bytes)))
                        .map_err(|e| anyhow::anyhow!("failed to build request: {}", e))?;

                    let res = client
                        .request(req)
                        .await
                        .map_err(|e| anyhow::anyhow!("request failed: {}", e))?;

                    let status = res.status().as_u16();
                    let resp_headers = header_pairs(res.headers());
                    let body: Bytes = res
                        .into_body()
                        .collect()
                        .await
                        .map_err(|e| anyhow::anyhow!("failed to read body: {}", e))?
                        .to_bytes();
                    let body = String::from_utf8_lossy(&body).to_string();

                    Ok(HttpResponse {
                        status,
                        headers: resp_headers,
                        body,
                    })
                };
                Ok(FutureOf::from_future(fut))
            }
            None => {
                let client = this
                    .downcast_ref_err::<Http>()
                    .into_anyhow_result()?
                    .client
                    .clone();
                let fut = async move {
                    let mut req = client.patch(&url_str);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    req = apply_body_kind(req, body_kind).await?;
                    let res = req.send().await?;
                    let response = HttpResponse::from_response(res).await?;
                    Ok(response)
                };
                Ok(FutureOf::from_future(fut))
            }
        }
    }

    /// `QUERY` (RFC 10008): a safe, idempotent read whose parameters travel in
    /// the request body rather than the URI — for reads whose input is too
    /// large or too structured for a query string.
    fn query<'v>(
        this: values::Value<'v>,
        #[starlark(require = named)] url: values::StringValue,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        headers: UnpackDictEntries<values::StringValue, values::StringValue>,
        #[starlark(require = named, default = NoneOr::None)] data: NoneOr<values::Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] unix_socket: NoneOr<String>,
    ) -> anyhow::Result<FutureOf<'v, HttpResponse>> {
        let url_str = url.as_str().to_string();
        let headers_vec: Vec<(String, String)> = headers
            .entries
            .into_iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();

        // reqwest has no `Client::query` builder (its `RequestBuilder::query`
        // sets URI parameters), so the method is constructed explicitly.
        let method = reqwest::Method::from_str(QUERY_METHOD)
            .map_err(|e| anyhow::anyhow!("invalid http method: {}", e))?;

        let body_kind = build_body_kind(data)?;

        match unix_socket.into_option() {
            Some(socket) => {
                let fut = async move {
                    let client = HyperClient::unix();
                    let parsed = url::Url::parse(&url_str)
                        .map_err(|e| anyhow::anyhow!("invalid url: {}", e))?;
                    let path_and_query = match parsed.query() {
                        Some(q) => format!("{}?{}", parsed.path(), q),
                        None => parsed.path().to_owned(),
                    };
                    let uri: hyper::Uri = UnixUri::new(&socket, &path_and_query).into();

                    let body_bytes = body_kind_to_bytes(body_kind).await?;

                    let mut req = hyper::Request::builder().method(QUERY_METHOD).uri(uri);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    let req = req
                        .body(Full::new(Bytes::from(body_bytes)))
                        .map_err(|e| anyhow::anyhow!("failed to build request: {}", e))?;

                    let res = client
                        .request(req)
                        .await
                        .map_err(|e| anyhow::anyhow!("request failed: {}", e))?;

                    let status = res.status().as_u16();
                    let resp_headers = header_pairs(res.headers());
                    let body: Bytes = res
                        .into_body()
                        .collect()
                        .await
                        .map_err(|e| anyhow::anyhow!("failed to read body: {}", e))?
                        .to_bytes();
                    let body = String::from_utf8_lossy(&body).to_string();

                    Ok(HttpResponse {
                        status,
                        headers: resp_headers,
                        body,
                    })
                };
                Ok(FutureOf::from_future(fut))
            }
            None => {
                let client = this
                    .downcast_ref_err::<Http>()
                    .into_anyhow_result()?
                    .client
                    .clone();
                let fut = async move {
                    let mut req = client.request(method, &url_str);
                    for (key, value) in &headers_vec {
                        req = req.header(key.as_str(), value.as_str());
                    }
                    req = apply_body_kind(req, body_kind).await?;
                    let res = req.send().await?;
                    let response = HttpResponse::from_response(res).await?;
                    Ok(response)
                };
                Ok(FutureOf::from_future(fut))
            }
        }
    }
}

/// Converts a Starlark `data` parameter value into a `BodyKind` synchronously.
fn build_body_kind(data: NoneOr<values::Value<'_>>) -> anyhow::Result<BodyKind> {
    match data.into_option() {
        None => Ok(BodyKind::Empty),
        Some(val) => {
            if let Some(s) = val.unpack_str() {
                Ok(BodyKind::String(s.to_owned()))
            } else if let Ok(readable) = val.downcast_ref_err::<StdReadable>() {
                match &*readable {
                    StdReadable::File(arc) => Ok(BodyKind::File(arc.clone())),
                    r => Ok(BodyKind::SyncReadable(r.clone())),
                }
            } else {
                Err(anyhow::anyhow!(
                    "data: expected str or Readable, got {}",
                    val.get_type()
                ))
            }
        }
    }
}

/// Converts a `BodyKind` into raw bytes (used for the unix-socket / hyper path).
async fn body_kind_to_bytes(body_kind: BodyKind) -> anyhow::Result<Vec<u8>> {
    match body_kind {
        BodyKind::Empty => Ok(Vec::new()),
        BodyKind::String(s) => Ok(s.into_bytes()),
        BodyKind::File(arc) => {
            let std_file = arc.lock().unwrap().try_clone()?;
            let mut tokio_file = tokio::fs::File::from_std(std_file);
            let mut buf = Vec::new();
            tokio_file.read_to_end(&mut buf).await?;
            Ok(buf)
        }
        BodyKind::SyncReadable(readable) => {
            let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                use std::io::Read;
                let mut buf = Vec::new();
                match &readable {
                    StdReadable::Stdin(s) => {
                        (&**s).read_to_end(&mut buf)?;
                    }
                    StdReadable::ChildStdout(s, _) => {
                        s.lock().unwrap().read_to_end(&mut buf)?;
                    }
                    StdReadable::ChildStderr(s, _) => {
                        s.lock().unwrap().read_to_end(&mut buf)?;
                    }
                    StdReadable::Bridge(s) => {
                        s.lock().unwrap().read_to_end(&mut buf)?;
                    }
                    StdReadable::File(_) => unreachable!(),
                }
                Ok(buf)
            })
            .await
            .map_err(|e| anyhow::anyhow!("spawn_blocking error: {}", e))??;
            Ok(bytes)
        }
    }
}

/// Applies a `BodyKind` to a reqwest `RequestBuilder`.
/// For `File`, streams the content; for others, buffers into memory.
async fn apply_body_kind(
    mut req: reqwest::RequestBuilder,
    body_kind: BodyKind,
) -> anyhow::Result<reqwest::RequestBuilder> {
    match body_kind {
        BodyKind::Empty => {}
        BodyKind::String(s) => {
            req = req.body(s);
        }
        BodyKind::File(arc) => {
            let std_file = arc.lock().unwrap().try_clone()?;
            let tokio_file = tokio::fs::File::from_std(std_file);
            req = req.body(reqwest::Body::wrap_stream(ReaderStream::new(tokio_file)));
        }
        BodyKind::SyncReadable(readable) => {
            let bytes = body_kind_to_bytes(BodyKind::SyncReadable(readable)).await?;
            req = req.body(bytes);
        }
    }
    Ok(req)
}

/// A response's headers as the `(name, value)` pairs `HttpResponse.headers`
/// holds. A header value is bytes, and one that is not UTF-8 is decoded
/// lossily, each invalid sequence becoming U+FFFD, so an odd header from a
/// server neither fails the request nor goes missing.
fn header_pairs(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

#[derive(Clone, Debug, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("<HttpResponse {status}>")]
pub struct HttpResponse {
    status: u16,
    body: String,
    headers: Vec<(String, String)>,
}

impl HttpResponse {
    /// Creates an HttpResponse from a reqwest::Response, consuming the response
    /// and reading the body.
    pub async fn from_response(response: reqwest::Response) -> Result<Self, reqwest::Error> {
        let status = response.status().as_u16();
        let headers = header_pairs(response.headers());
        let body = response.text().await?;

        Ok(Self {
            status,
            headers,
            body,
        })
    }
}

impl From<&reqwest::Response> for HttpResponse {
    fn from(value: &reqwest::Response) -> Self {
        Self {
            status: value.status().as_u16(),
            headers: header_pairs(value.headers()),
            body: String::new(),
        }
    }
}

#[starlark_value(type = "HttpResponse")]
impl<'v> values::StarlarkValue<'v> for HttpResponse {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("http_response_methods", http_response_methods);
        Some(RES.methods())
    }
}

starlark_simple_value!(HttpResponse);

#[starlark_module]
pub(crate) fn http_response_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn status<'v>(this: values::Value<'v>) -> anyhow::Result<u32> {
        Ok(this
            .downcast_ref_err::<HttpResponse>()
            .into_anyhow_result()?
            .status as u32)
    }

    #[starlark(attribute)]
    fn body<'v>(this: values::Value<'v>) -> anyhow::Result<&'v str> {
        Ok(this
            .downcast_ref_err::<HttpResponse>()
            .into_anyhow_result()?
            .body
            .as_str())
    }

    /// The response's headers as `(name, value)` pairs in the order received,
    /// names in lower case. A value that is not valid UTF-8 is decoded
    /// lossily: each invalid byte sequence reads as U+FFFD.
    #[starlark(attribute)]
    fn headers<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<(String, String)>> {
        Ok(this
            .downcast_ref_err::<HttpResponse>()
            .into_anyhow_result()?
            .headers
            .clone())
    }
}

impl FutureAlloc for HttpResponse {
    fn alloc_value_fut<'v>(self: Box<Self>, heap: Heap<'v>) -> values::Value<'v> {
        self.alloc_value(heap)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn find_header_end(bytes: &[u8]) -> Option<usize> {
        bytes.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn read_request(mut stream: std::os::unix::net::UnixStream) -> String {
        let mut request = Vec::new();
        let mut content_len = None;

        loop {
            let mut chunk = [0_u8; 4096];
            let read = stream.read(&mut chunk).expect("read request");
            assert!(read > 0, "client closed before completing the request");
            request.extend_from_slice(&chunk[..read]);

            if let Some(header_end) = find_header_end(&request) {
                let body_start = header_end + 4;
                let expected = *content_len.get_or_insert_with(|| {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().expect("content-length"))
                        })
                        .unwrap_or(0)
                });
                if request.len() >= body_start + expected {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .expect("write response");
                    return String::from_utf8(request).expect("HTTP request is UTF-8");
                }
            }
        }
    }

    fn capture_unix_request(call: &str) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("http.sock");
        let listener = UnixListener::bind(&socket).expect("bind unix HTTP socket");
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept request");
            read_request(stream)
        });

        let code = format!(
            r#"
def _impl(ctx):
    response = ctx.http().{call}(
        url = "http://localhost/delivery",
        headers = {{"Content-Type": "application/json"}},
        data = "{{\"host\":\"gh\",\"digest\":\"abc\"}}",
        unix_socket = {socket:?},
    ).block()
    if response.status != 200 or response.body != "ok":
        fail("unexpected response: {{}} {{}}".format(response.status, response.body))
    return 0

t = task(implementation = _impl)
"#,
            socket = socket.to_string_lossy(),
        );
        crate::test::eval(&code)
            .run_task(0)
            .expect("AXL HTTP request succeeds");
        server.join().expect("server thread")
    }

    #[test]
    fn query_sends_body_over_unix_socket() {
        let request = capture_unix_request("query");
        assert!(
            request.starts_with("QUERY /delivery HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(
            request.ends_with("{\"host\":\"gh\",\"digest\":\"abc\"}"),
            "{request}"
        );
    }

    #[test]
    fn delete_sends_body_over_unix_socket() {
        let request = capture_unix_request("delete");
        assert!(
            request.starts_with("DELETE /delivery HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(
            request.ends_with("{\"host\":\"gh\",\"digest\":\"abc\"}"),
            "{request}"
        );
    }

    /// Answer one HTTP request on a local TCP port with `head` (the status
    /// line and headers, without the blank line) and `body`, and return the
    /// URL.
    fn serve_once(head: &'static [u8], body: &'static [u8]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local addr");
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = Vec::new();
            while find_header_end(&request).is_none() {
                let mut chunk = [0_u8; 4096];
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let mut response = head.to_vec();
            response.extend_from_slice(
                format!(
                    "\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            );
            response.extend_from_slice(body);
            stream.write_all(&response).expect("write response");
        });
        format!("http://{addr}/file")
    }

    /// A download over a longer file left at `output` replaces it whole,
    /// rather than leaving the old file's tail after the new body.
    #[test]
    fn download_replaces_a_longer_file_at_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("out");
        std::fs::write(&output, "an older and much longer file").expect("old file");
        let url = serve_once(b"HTTP/1.1 200 OK", b"new");
        let code = format!(
            r#"
def _impl(ctx):
    ctx.http().download(url = {url:?}, output = {output:?}, mode = 0o644).block()
    return 0

t = task(implementation = _impl)
"#,
            output = output.to_string_lossy(),
        );
        crate::test::eval(&code)
            .run_task(0)
            .expect("download succeeds");
        assert_eq!(std::fs::read_to_string(&output).expect("output"), "new");
    }

    /// A response header whose value is not UTF-8 reaches AXL decoded
    /// lossily, from `download` and `get` alike, rather than failing the
    /// request or the process.
    #[test]
    fn non_utf8_header_values_are_decoded_lossily() {
        let dir = tempfile::tempdir().expect("tempdir");
        for call in ["download", "get"] {
            let url = serve_once(b"HTTP/1.1 200 OK\r\nX-Name: caf\xe9", b"ok");
            let args = if call == "download" {
                format!(
                    "url = {url:?}, output = {:?}, mode = 0o644",
                    dir.path().join("out").to_string_lossy()
                )
            } else {
                format!("url = {url:?}")
            };
            let code = format!(
                r#"
def _impl(ctx):
    response = ctx.http().{call}({args}).block()
    name = [v for (k, v) in response.headers if k == "x-name"]
    if name != ["{want}"]:
        fail("x-name: %r" % name)
    return 0

t = task(implementation = _impl)
"#,
                want = "caf\u{fffd}",
            );
            crate::test::eval(&code)
                .run_task(0)
                .unwrap_or_else(|e| panic!("{call}: {e:?}"));
        }
    }
}
