//! Embed token verification and signed flow webhooks (feature `embed`).
//!
//! [`verify_embed_token`] checks a `bapp-embed+jwt` page token (ES256) against
//! the JWKS published at `{issuer}/.well-known/jwks.json`. [`sign_flow_webhook`]
//! and [`send_flow_webhook`] sign and send a flow webhook with an HMAC-SHA256
//! shared secret.
//!
//! ```no_run
//! use bapp_api_client::embed::{verify_embed_token, Tenants, VerifyOptions};
//!
//! # async fn example(token: &str) {
//! let mut opts = VerifyOptions::new("https://editor.exemplu.ro", Tenants::List(vec!["42".into()]));
//! opts.issuer = Some("https://exemplu.ro/api"); // the API address of the platform that signed it
//! match verify_embed_token(token, &opts).await {
//!     Ok(claims) => println!("tenant {}", claims.tenant),
//!     Err(err) => println!("refused: {}", err.code),
//! }
//! # }
//! ```

use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::DecodePaddingMode;
use base64::Engine;
use hmac::{Hmac, Mac};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::{EncodedPoint, FieldBytes};
use rand::Rng;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::{redirect, Client, Response, StatusCode};
use serde_json::{Map, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The issuer used when [`VerifyOptions::issuer`] is `None`.
pub const DEFAULT_ISSUER: &str = "https://panel.bapp.ro/api";
/// The `typ` header of an embed token.
pub const EMBED_TOKEN_TYP: &str = "bapp-embed+jwt";
/// Appended to the issuer to fetch its public keys.
pub const JWKS_PATH: &str = "/.well-known/jwks.json";

const JWKS_TTL: i64 = 300;
const JWKS_REFETCH_INTERVAL: i64 = 60;
const JWKS_TIMEOUT: Duration = Duration::from_secs(10);
const JWKS_MAX_BYTES: usize = 1 << 20;
const DEFAULT_LEEWAY: i64 = 60;
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);
const WEBHOOK_MAX_BODY_BYTES: usize = 10 << 20;

/// base64url without padding; trailing bits are tolerated like the other SDKs do.
const B64URL: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::RequireNone)
        .with_decode_allow_trailing_bits(true),
);

/// The tenants whose tokens are accepted.
#[derive(Debug, Clone, PartialEq)]
pub enum Tenants {
    /// A token of any tenant.
    Any,
    /// Only these tenant ids. A list containing `"*"` accepts any tenant; an
    /// empty list accepts none.
    List(Vec<String>),
}

impl Tenants {
    fn accepts(&self, tenant: &str) -> bool {
        match self {
            Tenants::Any => true,
            Tenants::List(list) => list.iter().any(|t| t == "*" || t == tenant),
        }
    }
}

/// A refused token. `code` is one of: `malformed`, `unsupported_alg`, `bad_typ`,
/// `unknown_kid`, `bad_signature`, `expired`, `not_yet_valid`, `bad_issuer`,
/// `bad_audience`, `bad_tenant`, `replayed`, `jwks_unavailable`.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbedError {
    pub code: &'static str,
}

impl fmt::Display for EmbedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code)
    }
}

impl std::error::Error for EmbedError {}

fn embed_err(code: &'static str) -> EmbedError {
    EmbedError { code }
}

/// The verified contents of an embed token.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbedClaims {
    pub tenant: String,
    pub sub: Option<String>,
    pub email: Option<String>,
    pub email_verified: bool,
    pub data: Option<Value>,
    pub jti: String,
    pub exp: i64,
}

// ---------------------------------------------------------------------------
// JWKS cache
// ---------------------------------------------------------------------------

/// Loads the JWKS document at the given URL.
pub type JwksFetcher =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> + Send + Sync>;

struct JwksEntry {
    fetched_at: i64,
    keys: Arc<Vec<Value>>,
}

/// Keeps the JWKS of each issuer: entries live 300 s and an unknown `kid`
/// refetches at most once every 60 s. Safe to share between tasks.
pub struct JwksCache {
    fetch: JwksFetcher,
    entries: Mutex<HashMap<String, JwksEntry>>,
}

impl JwksCache {
    /// A cache that loads JWKS documents with an HTTP GET (10 s timeout, status 200 required).
    pub fn new() -> Self {
        let client = Client::builder()
            .timeout(JWKS_TIMEOUT)
            .build()
            .expect("failed to build HTTP client");
        Self::with_fetcher(Arc::new(move |url: String| {
            let client = client.clone();
            Box::pin(async move {
                let response = client
                    .get(&url)
                    .header(ACCEPT, "application/json")
                    .send()
                    .await
                    .map_err(|err| err.to_string())?;
                if response.status() != StatusCode::OK {
                    return Err(format!("JWKS answered HTTP {}", response.status().as_u16()));
                }
                let raw = read_limited(response, JWKS_MAX_BYTES)
                    .await
                    .ok_or_else(|| "JWKS could not be read".to_string())?;
                serde_json::from_slice(&raw).map_err(|err| err.to_string())
            })
        }))
    }

    /// A cache that loads JWKS documents with `fetch`.
    pub fn with_fetcher(fetch: JwksFetcher) -> Self {
        JwksCache { fetch, entries: Mutex::new(HashMap::new()) }
    }

    /// The JWK for `kid` from `{issuer}/.well-known/jwks.json`. Errors have the
    /// code `unknown_kid` or `jwks_unavailable`.
    pub async fn key_for(&self, issuer: &str, kid: &str, now: i64) -> Result<Value, EmbedError> {
        let url = format!("{}{}", issuer.trim_end_matches('/'), JWKS_PATH);
        let cached = {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries.get(&url).map(|entry| (entry.fetched_at, entry.keys.clone()))
        };
        let (fetched_at, keys) = match cached {
            Some((fetched_at, keys)) if now - fetched_at < JWKS_TTL => (fetched_at, keys),
            _ => (now, self.load(&url, now).await?),
        };
        if let Some(jwk) = find_key(&keys, kid) {
            return Ok(jwk.clone());
        }
        if now - fetched_at >= JWKS_REFETCH_INTERVAL {
            let keys = self.load(&url, now).await?;
            if let Some(jwk) = find_key(&keys, kid) {
                return Ok(jwk.clone());
            }
        }
        Err(embed_err("unknown_kid"))
    }

    /// Fetches the JWKS; the lock is not held while fetching, and a failed
    /// fetch leaves the existing entry alone.
    async fn load(&self, url: &str, now: i64) -> Result<Arc<Vec<Value>>, EmbedError> {
        let document = (self.fetch)(url.to_string())
            .await
            .map_err(|_| embed_err("jwks_unavailable"))?;
        let keys = match document.get("keys") {
            Some(Value::Array(keys)) => Arc::new(keys.clone()),
            _ => return Err(embed_err("jwks_unavailable")),
        };
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(url.to_string(), JwksEntry { fetched_at: now, keys: keys.clone() });
        Ok(keys)
    }
}

impl Default for JwksCache {
    fn default() -> Self {
        Self::new()
    }
}

fn default_cache() -> &'static JwksCache {
    static CACHE: OnceLock<JwksCache> = OnceLock::new();
    CACHE.get_or_init(JwksCache::new)
}

fn is_segment(value: &str) -> bool {
    !value.is_empty() && is_b64url(value)
}

fn is_b64url(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A base64url coordinate of exactly 32 bytes.
fn coordinate(jwk: &Map<String, Value>, name: &str) -> Option<Vec<u8>> {
    let value = jwk.get(name)?.as_str()?;
    if !is_segment(value) {
        return None;
    }
    let decoded = B64URL.decode(value).ok()?;
    (decoded.len() == 32).then_some(decoded)
}

fn usable_key<'a>(item: &'a Value, kid: &str) -> Option<&'a Value> {
    let jwk = item.as_object()?;
    if jwk.get("kid")?.as_str()? != kid
        || jwk.get("kty").and_then(Value::as_str) != Some("EC")
        || jwk.get("crv").and_then(Value::as_str) != Some("P-256")
    {
        return None;
    }
    if jwk.get("alg").is_some_and(|alg| alg != "ES256") || jwk.get("use").is_some_and(|u| u != "sig") {
        return None;
    }
    coordinate(jwk, "x")?;
    coordinate(jwk, "y")?;
    Some(item)
}

fn find_key<'a>(keys: &'a [Value], kid: &str) -> Option<&'a Value> {
    keys.iter().find_map(|item| usable_key(item, kid))
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

/// Options of [`verify_embed_token`]; build them with [`VerifyOptions::new`].
pub struct VerifyOptions<'a> {
    /// The origin of the external page (the token's `aud`).
    pub audience: &'a str,
    /// The accepted tenants, or [`Tenants::Any`].
    pub tenants: Tenants,
    /// The API address of the platform that signed the token; the keys come
    /// only from `{issuer}/.well-known/jwks.json`. `None` = [`DEFAULT_ISSUER`].
    pub issuer: Option<&'a str>,
    /// A JWKS document to use instead of fetching one (no network).
    pub jwks: Option<&'a Value>,
    /// The JWKS cache; `None` = one shared per process.
    pub cache: Option<&'a JwksCache>,
    /// The current Unix time in seconds; `None` = the system clock.
    pub now: Option<i64>,
    /// The clock tolerance for `exp` / `nbf`, in seconds (60).
    pub leeway: i64,
    /// Called last with the token id and expiry; `false` refuses the token as `replayed`.
    pub on_jti: Option<&'a (dyn Fn(&str, i64) -> bool + Sync)>,
}

impl<'a> VerifyOptions<'a> {
    pub fn new(audience: &'a str, tenants: Tenants) -> Self {
        VerifyOptions {
            audience,
            tenants,
            issuer: None,
            jwks: None,
            cache: None,
            now: None,
            leeway: DEFAULT_LEEWAY,
            on_jti: None,
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn decode_object(segment: &str) -> Option<Map<String, Value>> {
    let raw = B64URL.decode(segment).ok()?;
    match serde_json::from_slice::<Value>(&raw).ok()? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

/// A member that is absent or `null` is treated as absent.
fn member<'v>(object: &'v Map<String, Value>, name: &str) -> Option<&'v Value> {
    object.get(name).filter(|value| !value.is_null())
}

/// An optional string member: absent = `None`, another type = `malformed`.
fn optional_string(object: &Map<String, Value>, name: &str) -> Result<Option<String>, EmbedError> {
    match member(object, name) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(embed_err("malformed")),
    }
}

/// Verifies a `bapp-embed+jwt` token and returns its claims.
pub async fn verify_embed_token(
    token: &str,
    opts: &VerifyOptions<'_>,
) -> Result<EmbedClaims, EmbedError> {
    let issuer = opts.issuer.unwrap_or(DEFAULT_ISSUER).trim_end_matches('/');
    let now = opts.now.unwrap_or_else(unix_now);

    // Token format.
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(embed_err("malformed"));
    }
    let (header_b64, payload_b64, signature_b64) = (parts[0], parts[1], parts[2]);
    if !is_segment(header_b64) || !is_segment(payload_b64) || !is_b64url(signature_b64) {
        return Err(embed_err("malformed"));
    }
    let header = decode_object(header_b64).ok_or(embed_err("malformed"))?;
    let payload = decode_object(payload_b64).ok_or(embed_err("malformed"))?;
    let signature = B64URL.decode(signature_b64).map_err(|_| embed_err("malformed"))?;

    // Algorithm and type.
    if header.get("alg").and_then(Value::as_str) != Some("ES256") {
        return Err(embed_err("unsupported_alg"));
    }
    if header.get("typ").and_then(Value::as_str) != Some(EMBED_TOKEN_TYP) {
        return Err(embed_err("bad_typ"));
    }
    // Key headers: jku, x5u, jwk, x5c are never read; the key is looked up by kid only.
    let kid = header.get("kid").and_then(Value::as_str).ok_or(embed_err("unknown_kid"))?;
    // Signature length.
    if signature.len() != 64 {
        return Err(embed_err("bad_signature"));
    }
    // Key lookup by kid.
    let jwk = match opts.jwks {
        Some(jwks) => {
            let keys = jwks.get("keys").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
            find_key(keys, kid).cloned().ok_or(embed_err("unknown_kid"))?
        }
        None => {
            let cache = opts.cache.unwrap_or_else(|| default_cache());
            cache.key_for(issuer, kid, now).await?
        }
    };
    // Signature.
    let signing_input = format!("{header_b64}.{payload_b64}");
    if !verify_es256(&jwk, signing_input.as_bytes(), &signature) {
        return Err(embed_err("bad_signature"));
    }
    // Issuer.
    if payload.get("iss").and_then(Value::as_str) != Some(issuer) {
        return Err(embed_err("bad_issuer"));
    }
    // Audience.
    if payload.get("aud").and_then(Value::as_str) != Some(opts.audience.trim_end_matches('/')) {
        return Err(embed_err("bad_audience"));
    }
    // Expiry and not-before.
    let exp_value = match payload.get("exp") {
        Some(Value::Number(exp)) => exp,
        _ => return Err(embed_err("malformed")),
    };
    let exp_seconds = exp_value.as_f64().ok_or(embed_err("malformed"))?;
    if !(-9.2e18..9.2e18).contains(&exp_seconds) {
        return Err(embed_err("malformed"));
    }
    let (now_seconds, leeway) = (now as f64, opts.leeway as f64);
    if now_seconds > exp_seconds + leeway {
        return Err(embed_err("expired"));
    }
    match member(&payload, "nbf") {
        None => {}
        Some(Value::Number(nbf)) => {
            let nbf_seconds = nbf.as_f64().ok_or(embed_err("malformed"))?;
            if now_seconds < nbf_seconds - leeway {
                return Err(embed_err("not_yet_valid"));
            }
        }
        Some(_) => return Err(embed_err("malformed")),
    }
    // Tenant.
    let tenant = payload.get("tenant").and_then(Value::as_str).ok_or(embed_err("malformed"))?;
    if !opts.tenants.accepts(tenant) {
        return Err(embed_err("bad_tenant"));
    }
    // Claims.
    let jti = payload.get("jti").and_then(Value::as_str).ok_or(embed_err("malformed"))?;
    let sub = optional_string(&payload, "sub")?;
    let email = optional_string(&payload, "email")?;
    let email_verified = match member(&payload, "email_verified") {
        None => false,
        Some(Value::Bool(verified)) => *verified,
        Some(_) => return Err(embed_err("malformed")),
    };
    let data = match member(&payload, "data") {
        None => None,
        Some(object @ Value::Object(_)) => Some(object.clone()),
        Some(_) => return Err(embed_err("malformed")),
    };
    let exp = exp_value.as_i64().unwrap_or(exp_seconds.trunc() as i64);
    // Replay hook.
    if let Some(on_jti) = opts.on_jti {
        if !on_jti(jti, exp) {
            return Err(embed_err("replayed"));
        }
    }
    Ok(EmbedClaims {
        tenant: tenant.to_string(),
        sub,
        email,
        email_verified,
        data,
        jti: jti.to_string(),
        exp,
    })
}

/// Checks an r‖s ECDSA P-256 SHA-256 signature with a JWK already checked by
/// `usable_key`. High-S signatures are accepted (no normalization).
fn verify_es256(jwk: &Value, signing_input: &[u8], signature: &[u8]) -> bool {
    let Some(jwk) = jwk.as_object() else { return false };
    let as_field = |name: &str| -> Option<FieldBytes> {
        let bytes: [u8; 32] = coordinate(jwk, name)?.try_into().ok()?;
        Some(bytes.into())
    };
    let (Some(x), Some(y)) = (as_field("x"), as_field("y")) else {
        return false;
    };
    let point = EncodedPoint::from_affine_coordinates(&x, &y, false);
    // from_encoded_point rejects a point that is not on the curve.
    let Ok(key) = VerifyingKey::from_encoded_point(&point) else { return false };
    let Ok(signature) = Signature::from_slice(signature) else { return false };
    key.verify(signing_input, &signature).is_ok()
}

// ---------------------------------------------------------------------------
// Flow webhooks
// ---------------------------------------------------------------------------

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// A random 32-character lowercase hex key.
pub fn new_idempotency_key() -> String {
    let mut buf = [0u8; 16];
    rand::rng().fill(&mut buf[..]);
    to_hex(&buf)
}

/// The headers that sign `body` for a flow webhook: `X-Bapp-Signature` is
/// `"sha256=" + hex HMAC-SHA256(secret, "{timestamp}.{key}." + body)`. The key is
/// used as given (use [`new_idempotency_key`] for a new event and the same key
/// again when retrying it).
pub fn sign_flow_webhook(
    secret: &str,
    body: &[u8],
    timestamp: i64,
    idempotency_key: &str,
) -> Vec<(String, String)> {
    let ts = timestamp.to_string();
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(format!("{ts}.{idempotency_key}.").as_bytes());
    mac.update(body);
    let signature = format!("sha256={}", to_hex(&mac.finalize().into_bytes()));
    vec![
        ("X-Bapp-Timestamp".to_string(), ts),
        ("X-Bapp-Idempotency-Key".to_string(), idempotency_key.to_string()),
        ("X-Bapp-Signature".to_string(), signature),
    ]
}

/// Options of [`send_flow_webhook`].
pub struct WebhookOptions {
    /// Identifies the event; `None` = [`new_idempotency_key`].
    pub idempotency_key: Option<String>,
    /// Retries after the first attempt (3); 0 = no retries.
    pub max_retries: usize,
    /// The first wait between attempts, doubled each time (500 ms).
    pub backoff: Duration,
    /// Sends the requests; `None` = a client with a 10 s timeout that follows no
    /// redirect. A client given here is used as it is: it must carry no default
    /// credential headers and should not follow redirects.
    pub client: Option<Client>,
}

impl Default for WebhookOptions {
    fn default() -> Self {
        WebhookOptions {
            idempotency_key: None,
            max_retries: 3,
            backoff: Duration::from_millis(500),
            client: None,
        }
    }
}

/// The answer to a flow webhook.
#[derive(Debug, Clone, PartialEq)]
pub struct WebhookResult {
    pub status: u16,
    /// The decoded JSON answer, or `None`.
    pub body: Option<Value>,
    pub idempotency_key: String,
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

/// Reads at most `limit` bytes of a response body; `None` when it is longer or unreadable.
async fn read_limited(mut response: Response, limit: usize) -> Option<Vec<u8>> {
    let mut raw = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if raw.len() + chunk.len() > limit {
            return None;
        }
        raw.extend_from_slice(&chunk);
    }
    Some(raw)
}

/// POSTs `body` (sent byte for byte as signed) to a flow webhook URL.
///
/// Transport errors and HTTP 429/500/502/503/504 are retried up to
/// `max_retries` times (waiting `backoff * 2^attempt`), with a fresh timestamp
/// and the same idempotency key. Any other status is returned at once. No
/// client credentials, cookies or URL user info are sent: the signature is the
/// only authentication.
pub async fn send_flow_webhook(
    url: &str,
    secret: &str,
    body: Vec<u8>,
    opts: WebhookOptions,
) -> Result<WebhookResult, reqwest::Error> {
    let key = opts.idempotency_key.unwrap_or_else(new_idempotency_key);
    let client = match opts.client {
        Some(client) => client,
        None => Client::builder()
            .timeout(WEBHOOK_TIMEOUT)
            .redirect(redirect::Policy::none())
            .build()?,
    };
    // reqwest turns URL user info into an Authorization header: drop it.
    let target = reqwest::Url::parse(url).ok().map(|mut parsed| {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed
    });

    let mut attempt: usize = 0;
    loop {
        let mut request = match &target {
            Some(parsed) => client.post(parsed.clone()),
            None => client.post(url),
        };
        for (name, value) in sign_flow_webhook(secret, &body, unix_now(), &key) {
            request = request.header(name, value);
        }
        request = request.header(CONTENT_TYPE, "application/json").body(body.clone());

        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                if !retryable_status(status) || attempt >= opts.max_retries {
                    let answer = read_limited(response, WEBHOOK_MAX_BODY_BYTES)
                        .await
                        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
                        .filter(|value| !value.is_null());
                    return Ok(WebhookResult { status, body: answer, idempotency_key: key });
                }
            }
            Err(err) => {
                if err.is_builder() || attempt >= opts.max_retries {
                    return Err(err);
                }
            }
        }

        let factor = 1u32 << attempt.min(20);
        tokio::time::sleep(opts.backoff.saturating_mul(factor)).await;
        attempt += 1;
    }
}
