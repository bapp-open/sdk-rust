# Changelog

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
