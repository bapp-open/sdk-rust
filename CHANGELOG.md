# Changelog

## 0.6.3

- Rust: the TLS backend is a feature. `default-tls` is on by default and builds
  what 0.6.2 built; `default-features = false, features = ["rustls-tls"]` leaves
  `native-tls` and OpenSSL out. With `default-features = false` alone the crate
  now has no TLS and `https` requests fail. Needs `reqwest` 0.12.16 or newer.
- The other SDKs have no change in behaviour.

## 0.6.2

- Redirects: every SDK now follows a redirect only to the same scheme, host and
  port, or from `http` (port 80) to `https` (port 443) on the same host, where
  the request keeps its credential, tenant and app headers. A redirect to
  another host used to be followed with the tenant and app headers and, on 307
  and 308, with the request body (in Dart only the headers); now it is an error,
  it is not retried and nothing is sent to the other host. This includes the
  redirects of document downloads. The error is a
  `requests.exceptions.RequestException` in Python, a
  `GuzzleHttp\Exception\RequestException` in PHP, an `http.ClientException` in
  Dart, an `HttpRequestException` in C#, a `reqwest::Error` with `is_redirect()`
  in Rust and a plain `error` in Go.
- Two cases are not followed even on the same host, as before: in Dart a write,
  unless it is a POST answered with 303; in Rust an upload answered with 307 or
  308, which gives a decode error (also when the redirect is to another host,
  where nothing is sent).
- A client supplied by the caller keeps its own redirect policy in Rust
  (`with_http_client`) and C# (`HttpClient`); in Dart (`httpClient`) the rule
  above applies to it too.
- Rust: printing a client with `{:?}` no longer shows the credential. The same
  for `var_dump` and `print_r` in PHP and for the `fmt` verbs in Go. In PHP
  `var_export` still shows it.
- Go: a retry carries the headers and the body of the first attempt. After a
  dropped connection it used to go out without the credential, the tenant and
  the body.
- Rust: the futures of all public async methods are `Send`, so they can be
  spawned on a multi-thread runtime. `list`, `run_task_async`,
  `get_document_content` and `download_document` still return
  `Box<dyn std::error::Error>`, which is not `Send`: convert the error inside the
  spawned task (`.map_err(|e| e.to_string())`).
- Rust: the client is `Clone`; a clone shares the connections of the original,
  also when it is given another bearer, tenant or app. New `with_http_client` to
  supply a `reqwest::Client`.
- Rust: `with_timeout` applies to each request and keeps the HTTP client and its
  connections.
- Rust: `me` and `get_app` send the `x-app-slug` header once instead of twice.
- Rust: `list` is retried like the other calls (it used to be sent once), and so
  are the polls of `run_task_async`. The documentation says which calls are
  retried; POST still is, and `with_max_retries(0)` turns retries off.
- Rust: at most 5 redirects are followed for one request (it used to be 10) and
  no `Referer` header is sent.
- C#: the credential is sent again after a redirect that is followed.
- Dart: requests go through `Client.send`; a mock of `httpClient` that answers
  only `get` or `post` has to answer `send`.

## 0.6.1

- File uploads: every SDK now sends a content type with each uploaded file,
  guessed from the file name (`photo.png` gives `image/png`) and falling back to
  `application/octet-stream`, so servers that accept files by type (`image/*`)
  no longer refuse them. A content type given by the caller is kept.
- Python, Go, Dart, C# and PHP carry the same extension table; Rust guesses
  with the `mime_guess` crate. The extensions png, jpg, jpeg, gif, webp, svg,
  heic, pdf, xlsx, csv and zip give the same type in all six.
- A content type with a line break in it is refused and nothing is sent: an
  error in Go, `ValueError` in Python, `InvalidArgumentException` in PHP.
- Rust: new `upload` method with `UploadFile` (a file path or in-memory bytes,
  an optional file name and content type) and `UploadError`; a file that cannot
  be read is returned as `UploadError::Io` and nothing is sent.
  `request_multipart` now sends the content type too, but it still panics on a
  file that cannot be read: use `upload` to get an error instead.
- Python: file objects, byte strings and `(filename, file)` tuples get the
  guessed content type; a content type given in the tuple is kept. Extensions
  outside the SDK's table are looked up with `mimetypes`.
- Go: new `File.ContentType` field to set the content type. Unkeyed
  `bapp.File{...}` literals no longer compile: name the fields
  (`bapp.File{Name: ..., Reader: ...}`). Extensions outside the SDK's table are
  looked up with `mime.TypeByExtension`.
- Dart: new `BappFile` (`BappFile.fromPath`, `BappFile.fromBytes`) for a file
  name and a content type; a bare `List<int>` is now sent as a file named after
  its field instead of a text field. New dependency `http_parser`.
- C#: `BappFile` guesses the content type when none is given (it used to send
  `application/octet-stream`).
- PHP: the MIME type of a `CURLFile` is sent; the SDK sets the content type of
  every file itself, from its own table, and asks `guzzlehttp/psr7` only about
  other extensions; a file or stream without a file name (`php://memory`,
  `data:`) is sent as a file named after its field instead of a text field; a
  file that cannot be opened throws a `RuntimeException` instead of sending an
  empty field; a folder is refused with a clear message; a file name or a
  field name with a line break in it throws an `InvalidArgumentException` and
  nothing is sent.

## 0.6.0

- Embed token verification (`verify_embed_token` / `VerifyEmbedToken` /
  `verifyEmbedToken` / `VerifyEmbedTokenAsync`, by language) checks a signed embed page token
  (`bapp-embed+jwt`, ES256) against the configured issuer, audience and
  allowed tenants, with the JWKS fetched only from
  `{issuer}/.well-known/jwks.json` and cached in memory.
- Flow webhook: sign and send helpers producing the `X-Bapp-Timestamp`,
  `X-Bapp-Idempotency-Key` and `X-Bapp-Signature` headers, with retries that
  keep the same idempotency key.
- Available in all six SDKs:
  - Python: optional extra `embed` (`cryptography`).
  - Rust: optional feature `embed`.
  - Dart: new dependencies `pointycastle` and `crypto`; Dart SDK 3.2 or newer.
  - PHP: requires `ext-openssl` and `ext-json`.
  - Go: standard library only.
  - C#: token verification on `net8.0` only.

## 0.5.0

- Configurable HTTP timeout (default 30 seconds).
- Retry with exponential backoff and jitter on 5xx, 429 and connection errors
  (default 3 retries).
- URL encoding of all document render query parameters.
- Streaming document downloads to a file or writer instead of buffering the
  whole response in memory.
- New C# / .NET SDK.

## 0.4.4

- Go: JSON tags on the `PagedList` struct.

## 0.4.3

- Configurable User-Agent header option.

## 0.4.2

- `download` parameter for document URLs and content.
- `pdf.view` support for inline PDF documents.

## 0.4.1

- Document views: list the available views, build a document URL and fetch
  its content.

## 0.4.0

- Dart: pub.dev publish workflow.

## 0.3.0

- `readme` field in the package manifests.

## 0.2.0

- Repository URLs and keywords in all package manifests.
- Dart: pub.dev score fixes.

## 0.1.0

- Initial release.
- Authentication: Bearer (JWT/OAuth) and Token (API key).
- Entity CRUD: list, get, create, update, patch, delete.
- Paginated list responses with metadata (count, next, previous).
- Entity introspection: list_introspect, detail_introspect.
- Tasks: list, detail, run (sync and async with polling).
- Long-running task support via run_task_async with automatic polling.
- File uploads: automatic multipart/form-data detection.
