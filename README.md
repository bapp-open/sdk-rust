# BAPP Auto API Client — Rust

Official Rust client for the [BAPP Auto API](https://www.bapp.ro). Provides a
simple, consistent interface for authentication, entity CRUD, and task execution.

## Getting Started

### 1. Install

Add to `Cargo.toml`:

```toml
[dependencies]
bapp-api-client = "0.6.3"
```

The TLS backend is a feature. `default-tls` (on by default) uses the TLS of the
platform (OpenSSL on Linux). `rustls-tls` uses rustls with the bundled webpki
root certificates, not the certificates of the system:

```toml
[dependencies]
bapp-api-client = { version = "0.6.3", default-features = false, features = ["rustls-tls"] }
```

### 2. Create a client

```rust
use bapp_api_client::BappApiClient;

let client = BappApiClient::new().with_token("your-api-key");
```

### 3. Make your first request

```rust
// List with filters
let countries = client.list("core.country", Some(&[("page", "1")])).await?;

// Get by ID
let country = client.get("core.country", "42").await?;

// Create
let data = serde_json::json!({"name": "Romania", "code": "RO"});
let created = client.create("core.country", Some(&data)).await?;

// Patch (partial update)
let patch = serde_json::json!({"code": "RO"});
client.patch("core.country", "42", Some(&patch)).await?;

// Delete
client.delete("core.country", "42").await?;
```

## Authentication

The client supports **Token** (API key) and **Bearer** (JWT / OAuth) authentication.
Token auth already includes a tenant binding, so you don't need to specify `tenant` separately.

```rust
// Static API token (tenant is included in the token)
let client = BappApiClient::new().with_token("your-api-key");

// Bearer (JWT / OAuth)
let client = BappApiClient::new().with_bearer("eyJhbG...").with_tenant("1");
```

## Configuration

`tenant` and `app` can be changed at any time after construction:

```rust
client.tenant = Some("2".to_string());
client.app = "wms".to_string();
```

`with_http_client` sends the requests with your own `reqwest::Client` (a proxy,
certificates, a shared connection pool). It keeps its own timeout and its own
redirect policy; the rule under Redirects is not applied to it.

```rust
let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build()?;
let client = BappApiClient::new().with_token("your-api-key").with_http_client(http);
```

### Redirects

A redirect is followed only to the same scheme, host and port, or from `http` to
`https` on the same host (ports 80 and 443). Any other redirect is an error and
nothing is sent to the other host: set `host` to the final address of the API.

## API Reference

### Client options

| Option | Description | Default |
|--------|-------------|---------|
| `token` | Static API token (`Token <value>`) — includes tenant | — |
| `bearer` | Bearer / JWT token | — |
| `host` | API base URL | `https://panel.bapp.ro/api` |
| `tenant` | Tenant ID (`x-tenant-id` header) | `None` |
| `app` | App slug (`x-app-slug` header) | `"account"` |
| `timeout` | HTTP request timeout (seconds) | `30` |
| `max_retries` | Max retries on transient errors (5xx, 429, connection) | `3` |

### Methods

| Method | Description |
|--------|-------------|
| `me()` | Get current user profile |
| `get_app(app_slug)` | Get app configuration by slug |
| `list(content_type, **filters)` | List entities (paginated) |
| `get(content_type, id)` | Get a single entity |
| `create(content_type, data)` | Create an entity |
| `update(content_type, id, data)` | Full update (PUT) |
| `patch(content_type, id, data)` | Partial update (PATCH) |
| `delete(content_type, id)` | Delete an entity |
| `list_introspect(content_type)` | Get list view metadata |
| `detail_introspect(content_type)` | Get detail view metadata |
| `get_document_views(record)` | Extract available views from a record |
| `get_document_url(record, output?, label?, variation?)` | Build a render/download URL |
| `get_document_content(record, output?, label?, variation?)` | Fetch document bytes (PDF, HTML, JPG) |
| `download_document(record, dest, output?, label?, variation?)` | Stream document to file (memory-efficient) |
| `list_tasks()` | List available task codes |
| `detail_task(code)` | Get task configuration |
| `run_task(code, payload?)` | Execute a task |
| `run_task_async(code, payload?)` | Run a long-running task and poll until done |

### Paginated responses

`list()` returns the results directly as a list/array. Pagination metadata is
available as extra attributes:

- `count` — total number of items across all pages
- `next` — URL of the next page (or `null`)
- `previous` — URL of the previous page (or `null`)

## File Uploads

When data contains file objects, the client automatically switches from JSON to
`multipart/form-data`. Mix regular fields and files in the same call:

```rust
use bapp_api_client::UploadFile;
use reqwest::Method;

// Use upload for file uploads: text fields and files in one request. The
// content type of a file is guessed from its name (report.pdf gives
// application/pdf; application/octet-stream when the name says nothing).
client.upload(
    Method::POST,
    "/content-type/myapp.document/",
    &[("name", "Report")],                              // text fields
    &[("file", UploadFile::from_path("report.pdf"))],   // (field_name, file)
).await?;

// In-memory bytes, an explicit content type, several files under one field
client.upload(
    Method::POST,
    "/content-type/myapp.message/",
    &[],
    &[
        ("files", UploadFile::from_bytes("shot.png", png_bytes)),
        ("files", UploadFile::from_path("scan.bin").with_content_type("image/png")),
    ],
).await?;
```

A file that cannot be read makes `upload` return `UploadError::Io` and nothing
is sent. `request_multipart(method, path, fields, &[("file", "report.pdf")])`
is still there for file paths; it sends the same content type but panics on a
file that cannot be read.

## Document Views

Records may include `public_view` and/or `view_token` fields with JWT tokens
for rendering documents (invoices, orders, reports, etc.) as HTML, PDF, or images.

The SDK normalises both formats and builds the correct URL automatically:

```rust
let order = client.get("company_order.order", "42").await?.unwrap();

// Get a PDF download URL (auto-detects public_view vs view_token)
let url = client.get_document_url(&order, "pdf", None, None);

// Pick a specific view by label
let url = client.get_document_url(&order, "html", Some("Comanda interna"), None);

// Use a variation
let url = client.get_document_url(&order, "pdf", None, Some("v4"));

// Fetch the actual content as bytes
if let Some(pdf_bytes) = client.get_document_content(&order, "pdf", None, None).await? {
    tokio::fs::write("order.pdf", &pdf_bytes).await?;
}

// Enumerate all available views
let views = BappApiClient::get_document_views(&order);
for v in &views {
    println!("{} {}", v["label"], v["type"]);
}
```

`get_document_views()` returns a list of normalised view entries with `label`,
`token`, `type` (`"public_view"` or `"view_token"`), `variations`, and
`default_variation`. Use it to enumerate available views (e.g. for a dropdown).

## Tasks

Tasks are server-side actions identified by a dotted code (e.g. `myapp.export_report`).

```rust
let tasks = client.list_tasks().await?;

let cfg = client.detail_task("myapp.export_report").await?;

// Run without payload (GET)
let result = client.run_task("myapp.export_report", None).await?;

// Run with payload (POST)
let payload = serde_json::json!({"format": "csv"});
let result = client.run_task("myapp.export_report", Some(&payload)).await?;
```

### Long-running tasks

Some tasks run asynchronously on the server. When triggered, they return an `id`
that can be polled via `bapp_framework.taskdata`. Use `run_task_async()` to
handle this automatically — it polls until `finished` is `true` and returns the
final task data (which includes a `file` URL when the task produces a download).

## Signed embeds and flow webhooks

BAPP can open a page of your platform in a dialog (an iframe) and hand it a
short-lived signed token: a JWT with `typ` `bapp-embed+jwt`, signed with ES256,
valid for at most 5 minutes. Verify it **on your server only**; the page in the
browser just passes the token on to your server.

- `issuer` defaults to `https://panel.bapp.ro/api`;
  give it explicitly as the API address of the project you serve.
- The keys come only from `{issuer}/.well-known/jwks.json` (cached in memory for
  5 minutes; an unknown `kid` refetches at most once a minute). The `jku`, `x5u`,
  `jwk` and `x5c` headers of the token are ignored, and so is its `iss` as a key
  address.
- `audience` is your origin and must match exactly: write it as the browser's
  `location.origin` gives it (lowercase scheme and host, the port only when it is
  not the default one, no path); a trailing slash is not needed.
- `tenants` is required: the tenant ids (strings) you accept, or the "any tenant"
  constant, said explicitly. An empty list accepts none.
- A verified token gives `tenant`, `sub`, `email`, `email_verified`, `data`,
  `jti` and `exp`. A token that fails is refused with one of these error codes:
  `malformed`, `unsupported_alg`, `bad_typ`, `unknown_kid`, `bad_signature`,
  `expired`, `not_yet_valid`, `bad_issuer`, `bad_audience`, `bad_tenant`,
  `replayed`, `jwks_unavailable`.

Rules:

1. `data` is what a flow of company `tenant` said, nothing more.
2. Identify people by (the issuer you configured, `tenant`, `sub`), never by email. An email with `email_verified: false` proves nothing.
3. Exchange the token at once for your own session; do not store or reuse it.
   Use the `jti` hook of the verification (shown in the example below) to refuse
   a second use of the same token.

Turn on the `embed` feature:

```toml
[dependencies]
bapp-api-client = { version = "0.6.3", features = ["embed"] }
```

```rust
use bapp_api_client::embed::{
    send_flow_webhook, verify_embed_token, Tenants, VerifyOptions, WebhookOptions,
};

let mut opts = VerifyOptions::new(
    "https://editor.exemplu.ro",           // your origin
    Tenants::List(vec!["42".to_string()]), // or Tenants::Any, said explicitly
);
opts.issuer = Some("https://exemplu.ro/api"); // the API address of the project you serve
opts.on_jti = Some(&remember_once);           // Fn(&str, i64) -> bool; false when already used
match verify_embed_token(&token, &opts).await {
    Ok(claims) => {
        // claims.tenant, claims.sub, claims.email, claims.email_verified,
        // claims.data, claims.jti, claims.exp
    }
    Err(err) => { /* refuse the request; err.code says why */ }
}

// Start a flow: the body is posted exactly as signed
let result = send_flow_webhook(
    "https://exemplu.ro/api/flow-hook/<tenant>/<flow>/",
    &secret,
    body.into_bytes(),
    WebhookOptions::default(),
).await?;
// result.status, result.body (decoded JSON or None), result.idempotency_key
```

### Flow webhooks

A BAPP flow can start from a webhook. The address and the secret come from BAPP
(the flow action "Arată secretul webhook", "Show webhook secret"). The body is
signed byte for byte (HMAC-SHA256 with the `X-Bapp-Timestamp`,
`X-Bapp-Idempotency-Key` and `X-Bapp-Signature` headers) and exactly those bytes
are posted.

- No API credentials are sent (no `Authorization`, no cookies, no tenant or app
  headers) with the default client: the signature is the only authentication. A
  client or session you pass in keeps its own settings, so it must carry no
  credentials.
- Retries (transport errors, 429, 500, 502, 503, 504) keep the same idempotency
  key, so the flow runs once; pass your own key to retry the same event later.
- A request repeated with an idempotency key that was already received is answered
  `200` with `{"status": "duplicate"}` and no `run_id`.
- Leave the key unset to get a generated one. An explicitly empty key (`""`) is
  sent as given, except in Go, where an empty `IdempotencyKey` counts as unset and
  a key is generated. With an empty key BAPP deduplicates only on the timestamp
  and the body; each retry is signed again with the current time, so retries are
  in practice not deduplicated.
- The send helper does not check the address. Before sending to an address
  received through `data`, check that its host is the host of the issuer you
  configured, so that a flow author cannot point your server at another host.

## License

MIT
