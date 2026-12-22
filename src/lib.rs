#[cfg(feature = "embed")]
pub mod embed;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use reqwest::{multipart, redirect, Client, Method, Request, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::time::sleep;

/// Paginated list response.
#[derive(Debug, Deserialize, Serialize)]
pub struct PagedList {
    pub results: Vec<Value>,
    pub count: i64,
    pub next: Option<String>,
    pub previous: Option<String>,
}

/// A file to upload with [`BappApiClient::upload`].
///
/// The content type sent with the file is the one set with
/// [`with_content_type`](Self::with_content_type); without it, it is guessed
/// from the file name (`photo.png` gives `image/png`) and falls back to
/// `application/octet-stream`.
#[derive(Clone)]
pub struct UploadFile {
    source: UploadSource,
    file_name: Option<String>,
    content_type: Option<String>,
}

#[derive(Clone)]
enum UploadSource {
    Path(PathBuf),
    Bytes(Vec<u8>),
}

impl UploadFile {
    /// A file on disk, read when the request is sent. It is sent under the last
    /// component of `path` as its file name.
    pub fn from_path(path: impl AsRef<Path>) -> Self {
        Self {
            source: UploadSource::Path(path.as_ref().to_path_buf()),
            file_name: None,
            content_type: None,
        }
    }

    /// In-memory bytes, sent under `file_name`.
    pub fn from_bytes(file_name: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            source: UploadSource::Bytes(bytes.into()),
            file_name: Some(file_name.into()),
            content_type: None,
        }
    }

    /// Send the file under another name.
    pub fn with_file_name(mut self, file_name: impl Into<String>) -> Self {
        self.file_name = Some(file_name.into());
        self
    }

    /// Set the content type (MIME type) instead of guessing it from the file name.
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// The file name sent to the server.
    pub fn file_name(&self) -> String {
        if let Some(name) = &self.file_name {
            return name.clone();
        }
        match &self.source {
            UploadSource::Path(path) => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            UploadSource::Bytes(_) => String::new(),
        }
    }

    /// The content type sent to the server.
    pub fn content_type(&self) -> String {
        if let Some(content_type) = &self.content_type {
            return content_type.clone();
        }
        mime_guess::from_path(self.file_name())
            .first_raw()
            .unwrap_or("application/octet-stream")
            .to_string()
    }

    async fn to_part(&self) -> Result<multipart::Part, UploadError> {
        let bytes = match &self.source {
            UploadSource::Path(path) => fs::read(path).await.map_err(|source| UploadError::Io {
                path: path.clone(),
                source,
            })?,
            UploadSource::Bytes(bytes) => bytes.clone(),
        };
        let content_type = self.content_type();
        multipart::Part::bytes(bytes)
            .file_name(self.file_name())
            .mime_str(&content_type)
            .map_err(|source| UploadError::InvalidContentType { content_type, source })
    }
}

impl fmt::Debug for UploadFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("UploadFile");
        match &self.source {
            UploadSource::Path(path) => d.field("path", path),
            UploadSource::Bytes(bytes) => d.field("bytes", &bytes.len()),
        };
        d.field("file_name", &self.file_name())
            .field("content_type", &self.content_type())
            .finish()
    }
}

/// Error returned by [`BappApiClient::upload`].
#[derive(Debug)]
#[non_exhaustive]
pub enum UploadError {
    /// A file to upload could not be read. Nothing was sent.
    Io {
        /// The file that could not be read.
        path: PathBuf,
        /// Why it could not be read.
        source: std::io::Error,
    },
    /// The content type set for a file is not a valid MIME type. Nothing was sent.
    InvalidContentType {
        /// The content type as given.
        content_type: String,
        /// Why it was refused.
        source: reqwest::Error,
    },
    /// The request failed: connection, timeout, an error status or a response
    /// that is not JSON.
    Http(reqwest::Error),
}

impl fmt::Display for UploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UploadError::Io { path, source } => {
                write!(f, "failed to read file {}: {}", path.display(), source)
            }
            UploadError::InvalidContentType { content_type, .. } => {
                write!(f, "invalid content type {:?}", content_type)
            }
            UploadError::Http(source) => write!(f, "{}", source),
        }
    }
}

impl std::error::Error for UploadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            UploadError::Io { source, .. } => Some(source),
            UploadError::InvalidContentType { source, .. } => Some(source),
            UploadError::Http(source) => Some(source),
        }
    }
}

impl From<reqwest::Error> for UploadError {
    fn from(source: reqwest::Error) -> Self {
        UploadError::Http(source)
    }
}

/// How many redirects the client built by the SDK follows for one request.
const MAX_REDIRECTS: usize = 5;

/// Whether a redirect may be followed: to the same scheme, host and port, or
/// from http on port 80 to https on port 443 of the same host. `Url` has the
/// host in lower case.
fn redirect_allowed(from: &Url, to: &Url) -> bool {
    let is = |url: &Url, scheme: &str, port: u16| {
        url.scheme() == scheme && url.port_or_known_default() == Some(port)
    };
    let upgrade = is(from, "http", 80) && is(to, "https", 443) && from.host_str() == to.host_str();
    from.origin() == to.origin() || upgrade
}

/// The HTTP client built by the SDK. Its policy refuses the redirects that are
/// not allowed and hands the others back to [`BappApiClient::send`], because
/// reqwest removes `Authorization` when http becomes https. With `last` it
/// refuses every redirect: the limit is reached.
fn sdk_client(last: bool) -> Result<Client, reqwest::Error> {
    let policy = redirect::Policy::custom(move |attempt| {
        let from = attempt.previous().last();
        if !from.is_some_and(|from| redirect_allowed(from, attempt.url())) {
            let target = attempt.url().origin().ascii_serialization();
            attempt.error(format!(
                "refused a redirect to {target}: only redirects to the same scheme, host and port, \
                 or from http to https on the same host, are followed"
            ))
        } else if last {
            attempt.error(format!("more than {MAX_REDIRECTS} redirects"))
        } else {
            attempt.stop()
        }
    });
    Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(policy)
        .referer(false)
        .build()
}

/// Where an answer redirects to, if it is a redirect that may be followed.
fn redirect_target(response: &Response) -> Option<Url> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = response.headers().get(LOCATION)?.to_str().ok()?;
    let target = response.url().join(location).ok()?;
    redirect_allowed(response.url(), &target).then_some(target)
}

/// How long to wait before the retry after `attempt`: exponential, with jitter,
/// at most 10 seconds.
fn backoff(attempt: usize) -> Duration {
    let seconds = 2f64.powi(attempt as i32) + rand::random::<f64>();
    Duration::from_secs_f64(seconds.min(10.0))
}

/// BAPP Auto API client.
///
/// A clone is cheap and shares the connection pool of the original, also when
/// it is then given another bearer, tenant or app:
///
/// ```
/// # use bapp_api_client::BappApiClient;
/// let client = BappApiClient::new().with_bearer("token-a").with_tenant("1");
/// let other = client.clone().with_bearer("token-b").with_tenant("2");
/// ```
///
/// # Retries
///
/// Connection errors, 429 and 5xx answers are retried up to 3 times (see
/// [`with_max_retries`](Self::with_max_retries)), whatever the HTTP method:
/// GET, OPTIONS, POST, PUT, PATCH and DELETE. A POST whose answer was lost may
/// therefore run twice on the server; `with_max_retries(0)` turns retries off.
/// [`upload`](Self::upload), [`request_multipart`](Self::request_multipart),
/// [`get_document_content`](Self::get_document_content) and
/// [`download_document`](Self::download_document) are sent once.
///
/// # Redirects
///
/// Redirects are followed only to the same scheme, host and port, or from
/// `http` (port 80) to `https` (port 443) on the same host, at most 5 for one
/// request. Any other redirect is an error ([`reqwest::Error::is_redirect`],
/// with the reason in its source), is not retried, and nothing is sent to the
/// other host. A client given with [`with_http_client`](Self::with_http_client)
/// keeps its own policy.
#[derive(Clone)]
pub struct BappApiClient {
    pub host: String,
    pub tenant: Option<String>,
    pub app: String,
    auth_header: Option<String>,
    user_agent: Option<String>,
    max_retries: usize,
    /// Set on every request; `None` leaves the timeout of `client`.
    timeout: Option<Duration>,
    client: Client,
    /// Whether `client` is the one built by the SDK, see [`sdk_client`].
    own_client: bool,
}

/// Written by hand so that the credential is never printed. `client` is left
/// out: one given by the caller may have credentials in its default headers.
impl fmt::Debug for BappApiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BappApiClient")
            .field("host", &self.host)
            .field("tenant", &self.tenant)
            .field("app", &self.app)
            .field("auth_header", &self.auth_header.as_ref().map(|_| "<redacted>"))
            .field("user_agent", &self.user_agent)
            .field("max_retries", &self.max_retries)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl BappApiClient {
    /// Create a new client with the default host.
    pub fn new() -> Self {
        Self {
            host: "https://panel.bapp.ro/api".to_string(),
            tenant: None,
            app: "account".to_string(),
            auth_header: None,
            user_agent: None,
            max_retries: 3,
            timeout: None,
            client: sdk_client(false).expect("failed to build HTTP client"),
            own_client: true,
        }
    }

    /// Create a new client pointing at `host`.
    pub fn with_host(mut self, host: &str) -> Self {
        self.host = host.trim_end_matches('/').to_string();
        self
    }

    /// Set Bearer token authentication.
    pub fn with_bearer(mut self, token: &str) -> Self {
        self.auth_header = Some(format!("Bearer {}", token));
        self
    }

    /// Set Token-based authentication.
    pub fn with_token(mut self, token: &str) -> Self {
        self.auth_header = Some(format!("Token {}", token));
        self
    }

    /// Set the default tenant ID.
    pub fn with_tenant(mut self, tenant: &str) -> Self {
        self.tenant = Some(tenant.to_string());
        self
    }

    /// Set the default app slug.
    pub fn with_app(mut self, app: &str) -> Self {
        self.app = app.to_string();
        self
    }

    /// Set a custom User-Agent header.
    pub fn with_user_agent(mut self, ua: &str) -> Self {
        self.user_agent = Some(ua.to_string());
        self
    }

    /// Set the timeout of each request (30 seconds by default).
    ///
    /// The HTTP client and its connections are kept. It also takes the place of
    /// the timeout of a client given with [`with_http_client`](Self::with_http_client).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Send the requests with `client` instead of the one built by the SDK, for
    /// a proxy, certificates, or a connection pool shared with other code.
    ///
    /// The client is used as it is. Its timeout applies unless
    /// [`with_timeout`](Self::with_timeout) is called (a `reqwest::Client` has
    /// none by default), and so does its redirect policy: the default policy of
    /// reqwest follows redirects to other hosts and sends them the tenant and
    /// app headers and, on 307 and 308, the body. Configure it with
    /// `reqwest::redirect::Policy` if the server may redirect.
    pub fn with_http_client(mut self, client: Client) -> Self {
        self.client = client;
        self.own_client = false;
        self
    }

    /// Set the maximum number of retries on connection errors, 429 and 5xx
    /// answers (3 by default). It applies to every HTTP method, POST included;
    /// 0 turns retries off.
    pub fn with_max_retries(mut self, n: usize) -> Self {
        self.max_retries = n;
        self
    }

    fn build_request(
        &self,
        method: Method,
        path: &str,
        params: Option<&[(&str, &str)]>,
        extra_headers: Option<&[(&str, &str)]>,
    ) -> RequestBuilder {
        let url = format!("{}{}", self.host, path);
        let mut req = self.client.request(method, &url);
        if let Some(p) = params {
            req = req.query(p);
        }
        if let Some(timeout) = self.timeout {
            req = req.timeout(timeout);
        }

        let mut headers: Vec<(&str, &str)> = Vec::new();
        if let Some(ua) = &self.user_agent {
            headers.push(("User-Agent", ua));
        }
        if let Some(auth) = &self.auth_header {
            headers.push(("Authorization", auth));
        }
        if let Some(t) = &self.tenant {
            headers.push(("x-tenant-id", t));
        }
        headers.push(("x-app-slug", &self.app));
        headers.extend_from_slice(extra_headers.unwrap_or_default());

        // `insert` replaces: a header of this request takes the place of the default.
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            match (HeaderName::try_from(name), HeaderValue::try_from(value)) {
                (Ok(name), Ok(value)) => {
                    map.insert(name, value);
                }
                // Not a valid header: the builder keeps the error and `send` returns it.
                _ => req = req.header(name, value),
            }
        }
        req.headers(map)
    }

    /// Send a request once. With the client built by the SDK, follow the
    /// redirects that are allowed, with the same headers; 303, and 301 and 302
    /// for a POST, become a GET without a body.
    async fn send(&self, request: RequestBuilder) -> Result<Response, reqwest::Error> {
        if !self.own_client {
            return request.send().await;
        }
        let (mut client, request) = request.build_split();
        let mut request = request?;
        let mut redirects = 0;
        loop {
            let repeat = request.try_clone();
            let (method, headers) = (request.method().clone(), request.headers().clone());
            let timeout = request.timeout().copied();

            let response = client.execute(request).await?;
            let Some(target) = redirect_target(&response) else {
                return Ok(response);
            };
            let without_body = match response.status().as_u16() {
                303 => true,
                301 | 302 => method == Method::POST,
                _ => false,
            };
            request = if without_body {
                let method = if method == Method::HEAD { method } else { Method::GET };
                let mut next = Request::new(method, target);
                *next.headers_mut() = headers;
                next.headers_mut().remove(CONTENT_TYPE);
                next.headers_mut().remove(CONTENT_LENGTH);
                *next.timeout_mut() = timeout;
                next
            } else if let Some(mut next) = repeat {
                *next.url_mut() = target;
                next
            } else {
                // A multipart body cannot be sent again.
                return Ok(response);
            };
            redirects += 1;
            if redirects == MAX_REDIRECTS {
                client = sdk_client(true)?;
            }
        }
    }

    /// Send a request, with retries, and decode the JSON answer. `None` for 204.
    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        params: Option<&[(&str, &str)]>,
        body: Option<&Value>,
        extra_headers: Option<&[(&str, &str)]>,
    ) -> Result<Option<T>, reqwest::Error> {
        let mut attempt = 0;
        loop {
            let mut req = self.build_request(method.clone(), path, params, extra_headers);
            if let Some(b) = body {
                req = req.json(b);
            }

            match self.send(req).await {
                Ok(resp) => {
                    let status = resp.status();
                    let transient =
                        status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
                    if !transient || attempt >= self.max_retries {
                        let resp = resp.error_for_status()?;
                        if resp.status() == StatusCode::NO_CONTENT {
                            return Ok(None);
                        }
                        return resp.json::<T>().await.map(Some);
                    }
                }
                // A refused redirect would be refused again.
                Err(e) if e.is_redirect() || attempt >= self.max_retries => return Err(e),
                Err(_) => {}
            }
            sleep(backoff(attempt)).await;
            attempt += 1;
        }
    }

    /// GET a document URL: no credential, tenant or app header, sent once.
    async fn fetch_document(&self, url: &str) -> Result<Response, reqwest::Error> {
        let mut req = self.client.get(url);
        if let Some(timeout) = self.timeout {
            req = req.timeout(timeout);
        }
        self.send(req).await?.error_for_status()
    }

    /// Send a multipart/form-data request. Use for file uploads.
    ///
    /// `fields` are plain text fields, `files` are `(field_name, file)` pairs;
    /// a field name may repeat to send several files under it. Every file is
    /// sent with a content type (see [`UploadFile`]). The request is sent once:
    /// it is not retried, and it is not repeated after a 307 or 308 redirect,
    /// also on the same host: that answer is decoded like any other, which
    /// normally gives a decode error.
    ///
    /// A file that cannot be read gives [`UploadError::Io`] and nothing is sent.
    pub async fn upload(
        &self,
        method: Method,
        path: &str,
        fields: &[(&str, &str)],
        files: &[(&str, UploadFile)],
    ) -> Result<Option<Value>, UploadError> {
        let mut form = multipart::Form::new();
        for (k, v) in fields {
            form = form.text(k.to_string(), v.to_string());
        }
        for (field, file) in files {
            form = form.part(field.to_string(), file.to_part().await?);
        }
        let req = self.build_request(method, path, None, None);
        let resp = self.send(req.multipart(form)).await?.error_for_status()?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let data = resp.json::<Value>().await?;
        Ok(Some(data))
    }

    /// Send a multipart/form-data request with files read from disk.
    /// `fields` are plain text fields, `files` are `(field_name, file_path)` pairs.
    ///
    /// Same as [`upload`](Self::upload) with [`UploadFile::from_path`] for every
    /// file; prefer `upload`, which also takes in-memory bytes and an explicit
    /// content type, and returns an error for a file that cannot be read.
    ///
    /// # Panics
    ///
    /// Panics when a file cannot be read: this method returns `reqwest::Error`,
    /// which cannot carry that failure.
    pub async fn request_multipart(
        &self,
        method: Method,
        path: &str,
        fields: &[(&str, &str)],
        files: &[(&str, &str)],
    ) -> Result<Option<Value>, reqwest::Error> {
        let files: Vec<(&str, UploadFile)> = files
            .iter()
            .map(|(field, file_path)| (*field, UploadFile::from_path(file_path)))
            .collect();
        match self.upload(method, path, fields, &files).await {
            Ok(data) => Ok(data),
            Err(UploadError::Http(err)) => Err(err),
            Err(err) => panic!("{}", err),
        }
    }

    // -- user ---------------------------------------------------------------

    /// Get current user profile.
    ///
    /// A GET, retried (see [Retries](Self#retries)).
    pub async fn me(&self) -> Result<Option<Value>, reqwest::Error> {
        self.request(
            Method::GET,
            "/tasks/bapp_framework.me",
            None, None,
            Some(&[("x-app-slug", "")]),
        ).await
    }

    // -- app ----------------------------------------------------------------

    /// Get app configuration by slug.
    ///
    /// A GET, retried (see [Retries](Self#retries)).
    pub async fn get_app(&self, app_slug: &str) -> Result<Option<Value>, reqwest::Error> {
        self.request(
            Method::GET,
            "/tasks/bapp_framework.getapp",
            None, None,
            Some(&[("x-app-slug", app_slug)]),
        ).await
    }

    // -- entity introspect --------------------------------------------------

    /// Get entity list introspect for a content type.
    ///
    /// A GET, retried (see [Retries](Self#retries)).
    pub async fn list_introspect(&self, content_type: &str) -> Result<Option<Value>, reqwest::Error> {
        self.request(
            Method::GET,
            "/tasks/bapp_framework.listintrospect",
            Some(&[("ct", content_type)]),
            None, None,
        ).await
    }

    /// Get entity detail introspect for a content type.
    ///
    /// A GET, retried (see [Retries](Self#retries)).
    pub async fn detail_introspect(
        &self, content_type: &str, pk: Option<&str>,
    ) -> Result<Option<Value>, reqwest::Error> {
        let mut params = vec![("ct", content_type)];
        if let Some(pk) = pk {
            params.push(("pk", pk));
        }
        self.request(
            Method::GET,
            "/tasks/bapp_framework.detailintrospect",
            Some(&params), None, None,
        ).await
    }

    // -- entity CRUD --------------------------------------------------------

    /// List entities of a content type. Returns a [PagedList].
    ///
    /// A GET, retried like the others (see [Retries](Self#retries)).
    ///
    /// The error is not `Send`; to return it from a spawned task, turn it into
    /// one that is, in the task: `.map_err(|e| e.to_string())`.
    pub async fn list(
        &self, content_type: &str, filters: Option<&[(&str, &str)]>,
    ) -> Result<PagedList, Box<dyn std::error::Error>> {
        let path = format!("/content-type/{}/", content_type);
        let page = self.request(Method::GET, &path, filters, None, None).await?;
        page.ok_or_else(|| "the server answered without a page of results (HTTP 204)".into())
    }

    /// Get a single entity by content type and ID.
    ///
    /// A GET, retried (see [Retries](Self#retries)).
    pub async fn get(
        &self, content_type: &str, id: &str,
    ) -> Result<Option<Value>, reqwest::Error> {
        let path = format!("/content-type/{}/{}/", content_type, id);
        self.request(Method::GET, &path, None, None, None).await
    }

    /// Create a new entity.
    ///
    /// A POST, retried (see [Retries](Self#retries)). A lost
    /// answer may therefore create the entity twice; `with_max_retries(0)` turns
    /// retries off.
    pub async fn create(
        &self, content_type: &str, data: Option<&Value>,
    ) -> Result<Option<Value>, reqwest::Error> {
        let path = format!("/content-type/{}/", content_type);
        self.request(Method::POST, &path, None, data, None).await
    }

    /// Full update of an entity.
    ///
    /// A PUT, retried (see [Retries](Self#retries)).
    pub async fn update(
        &self, content_type: &str, id: &str, data: Option<&Value>,
    ) -> Result<Option<Value>, reqwest::Error> {
        let path = format!("/content-type/{}/{}/", content_type, id);
        self.request(Method::PUT, &path, None, data, None).await
    }

    /// Partial update of an entity.
    ///
    /// A PATCH, retried (see [Retries](Self#retries)).
    pub async fn patch(
        &self, content_type: &str, id: &str, data: Option<&Value>,
    ) -> Result<Option<Value>, reqwest::Error> {
        let path = format!("/content-type/{}/{}/", content_type, id);
        self.request(Method::PATCH, &path, None, data, None).await
    }

    /// Delete an entity.
    ///
    /// A DELETE, retried (see [Retries](Self#retries)).
    pub async fn delete(
        &self, content_type: &str, id: &str,
    ) -> Result<Option<Value>, reqwest::Error> {
        let path = format!("/content-type/{}/{}/", content_type, id);
        self.request(Method::DELETE, &path, None, None, None).await
    }

    // -- document views -----------------------------------------------------

    /// Extract available document views from a record.
    ///
    /// Works with both `public_view` (new) and `view_token` (legacy) formats.
    /// Returns a Vec of JSON objects with keys: `label`, `token`, `type`,
    /// `variations`, and `default_variation`.
    pub fn get_document_views(record: &Value) -> Vec<Value> {
        let mut views = Vec::new();

        if let Some(public_views) = record.get("public_view").and_then(|v| v.as_array()) {
            for entry in public_views {
                views.push(serde_json::json!({
                    "label": entry.get("label").and_then(|v| v.as_str()).unwrap_or(""),
                    "token": entry.get("view_token").and_then(|v| v.as_str()).unwrap_or(""),
                    "type": "public_view",
                    "variations": entry.get("variations").cloned().unwrap_or(Value::Null),
                    "default_variation": entry.get("default_variation").cloned().unwrap_or(Value::Null),
                }));
            }
        }

        if let Some(view_tokens) = record.get("view_token").and_then(|v| v.as_array()) {
            for entry in view_tokens {
                views.push(serde_json::json!({
                    "label": entry.get("label").and_then(|v| v.as_str()).unwrap_or(""),
                    "token": entry.get("view_token").and_then(|v| v.as_str()).unwrap_or(""),
                    "type": "view_token",
                    "variations": null,
                    "default_variation": null,
                }));
            }
        }

        views
    }

    /// Build a document render/download URL from a record.
    ///
    /// Works with both `public_view` and `view_token` formats.
    /// Prefers `public_view` when both are present on a record.
    ///
    /// - `output`: `"html"`, `"pdf"`, `"jpg"`, or `"context"`.
    /// - `label`: select a specific view by label (`None` = first available).
    /// - `variation`: variation code for `public_view` entries (e.g. `"v4"`).
    pub fn get_document_url(
        &self,
        record: &Value,
        output: &str,
        label: Option<&str>,
        variation: Option<&str>,
        download: bool,
    ) -> Option<String> {
        let views = Self::get_document_views(record);
        if views.is_empty() {
            return None;
        }

        let view = if let Some(label) = label {
            views.iter()
                .find(|v| v.get("label").and_then(|l| l.as_str()) == Some(label))
                .unwrap_or(&views[0])
        } else {
            &views[0]
        };

        let token = view.get("token").and_then(|v| v.as_str()).unwrap_or("");
        if token.is_empty() {
            return None;
        }

        let view_type = view.get("type").and_then(|v| v.as_str()).unwrap_or("");

        if view_type == "public_view" {
            let base = format!("{}/render/{}", self.host, token);
            let mut u = Url::parse(&base).ok()?;
            u.query_pairs_mut().append_pair("output", output);
            let effective_variation = variation
                .map(|s| s.to_string())
                .or_else(|| {
                    view.get("default_variation")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                });
            if let Some(v) = effective_variation {
                u.query_pairs_mut().append_pair("variation", &v);
            }
            if download {
                u.query_pairs_mut().append_pair("download", "true");
            }
            return Some(u.to_string());
        }

        // Legacy view_token
        let action = match (output, download) {
            ("pdf", true) => "pdf.download",
            ("pdf", false) => "pdf.view",
            ("context", _) => "pdf.context",
            _ => "pdf.preview",
        };
        let base = format!("{}/documents/{}", self.host, action);
        let mut u = Url::parse(&base).ok()?;
        u.query_pairs_mut().append_pair("token", token);
        Some(u.to_string())
    }

    /// Fetch document content (PDF, HTML, JPG, etc.) as bytes.
    ///
    /// Builds the URL via [`get_document_url`](Self::get_document_url) and performs a plain GET request.
    /// Returns `Ok(None)` when the record has no view tokens.
    ///
    /// Sent once, not retried. The error is not `Send`, see [`list`](Self::list).
    pub async fn get_document_content(
        &self,
        record: &Value,
        output: &str,
        label: Option<&str>,
        variation: Option<&str>,
        download: bool,
    ) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error>> {
        let url = match self.get_document_url(record, output, label, variation, download) {
            Some(u) => u,
            None => return Ok(None),
        };
        let resp = self.fetch_document(&url).await?;
        let bytes = resp.bytes().await?;
        Ok(Some(bytes.to_vec()))
    }

    /// Stream document content directly to a file.
    ///
    /// Like [`get_document_content`](Self::get_document_content) but streams to `dest` without buffering
    /// the entire document in memory.
    ///
    /// Sent once, not retried. The error is not `Send`, see [`list`](Self::list).
    pub async fn download_document(
        &self,
        record: &Value,
        dest: &str,
        output: &str,
        label: Option<&str>,
        variation: Option<&str>,
        download: bool,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let url = match self.get_document_url(record, output, label, variation, download) {
            Some(u) => u,
            None => return Ok(false),
        };
        let resp = self.fetch_document(&url).await?;
        let mut file = tokio::fs::File::create(dest).await?;
        let bytes = resp.bytes().await?;
        file.write_all(&bytes).await?;
        Ok(true)
    }

    // -- tasks --------------------------------------------------------------

    /// List all available task codes.
    ///
    /// A GET, retried (see [Retries](Self#retries)).
    pub async fn list_tasks(&self) -> Result<Option<Value>, reqwest::Error> {
        self.request(Method::GET, "/tasks", None, None, None).await
    }

    /// Get task configuration by code.
    ///
    /// An OPTIONS, retried (see [Retries](Self#retries)).
    pub async fn detail_task(&self, code: &str) -> Result<Option<Value>, reqwest::Error> {
        let path = format!("/tasks/{}", code);
        self.request(Method::OPTIONS, &path, None, None, None).await
    }

    /// Run a task. Uses GET when no payload, POST otherwise.
    ///
    /// Both are retried (see [Retries](Self#retries)). A lost answer may
    /// therefore run the task twice; `with_max_retries(0)` turns retries off.
    pub async fn run_task(
        &self, code: &str, payload: Option<&Value>,
    ) -> Result<Option<Value>, reqwest::Error> {
        let path = format!("/tasks/{}", code);
        let method = if payload.is_some() { Method::POST } else { Method::GET };
        self.request(method, &path, None, payload, None).await
    }

    /// Run a long-running task and poll until finished.
    /// Returns the final task data which includes "file" when the task produces a download.
    ///
    /// Starting the task (GET or POST) and the polling GETs are retried, as in
    /// [`run_task`](Self::run_task). The error is not `Send`, see [`list`](Self::list).
    pub async fn run_task_async(
        &self,
        code: &str,
        payload: Option<&Value>,
        poll_interval: Option<Duration>,
        timeout: Option<Duration>,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let poll = poll_interval.unwrap_or(Duration::from_secs(1));
        let tout = timeout.unwrap_or(Duration::from_secs(300));

        let result = self.run_task(code, payload).await?;
        let task_id = result
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let task_id = match task_id {
            Some(id) => id,
            None => return Ok(result.unwrap_or(Value::Null)),
        };

        let deadline = tokio::time::Instant::now() + tout;
        loop {
            sleep(poll).await;
            if tokio::time::Instant::now() > deadline {
                return Err(format!("Task {} ({}) did not finish within {:?}", code, task_id, tout).into());
            }
            let page = self.list("bapp_framework.taskdata", Some(&[("id", &task_id)])).await?;
            if page.results.is_empty() {
                continue;
            }
            let data = &page.results[0];
            if data.get("failed").and_then(|v| v.as_bool()).unwrap_or(false) {
                let msg = data.get("message").and_then(|v| v.as_str()).unwrap_or("");
                return Err(format!("Task {} failed: {}", code, msg).into());
            }
            if data.get("finished").and_then(|v| v.as_bool()).unwrap_or(false) {
                return Ok(data.clone());
            }
        }
    }
}

impl Default for BappApiClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_rule() {
        for (from, to, allowed) in [
            ("http://a.ro/x", "http://a.ro/y", true),
            ("https://a.ro:8443/x", "https://a.ro:8443/y", true),
            ("http://a.ro/x", "https://a.ro/x", true),
            ("http://a.ro:80/x", "https://a.ro:443/x", true),
            ("http://a.ro:80/x", "http://a.ro/y", true),
            ("https://a.ro/x", "https://a.ro:443/y", true),
            ("http://A.ro/x", "https://a.RO/x", true),
            ("https://a.ro/x", "http://a.ro/x", false),
            ("http://a.ro:8080/x", "https://a.ro:8443/x", false),
            ("http://a.ro:8080/x", "https://a.ro/x", false),
            ("http://a.ro/x", "https://a.ro:8443/x", false),
            ("http://a.ro/x", "http://a.ro:8080/x", false),
            ("https://a.ro/x", "https://b.ro/x", false),
            ("http://a.ro/x", "https://b.ro/x", false),
            ("http://a.ro/x", "https://sub.a.ro/x", false),
        ] {
            let urls = (Url::parse(from).unwrap(), Url::parse(to).unwrap());
            assert_eq!(redirect_allowed(&urls.0, &urls.1), allowed, "{from} -> {to}");
        }
    }
}
