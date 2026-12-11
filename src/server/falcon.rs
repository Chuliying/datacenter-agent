//! Falcon permissions client and bounded cache.
//!
//! The integration guide documents the permissions endpoint's Bearer transport and successful
//! response shape, but not its error codes — the live endpoint nonetheless returns an
//! `error_code` in the 401 body, confirmed by probe. This module therefore reads that code to
//! separate a refreshable 401 from a terminal one, using a whitelist so an unknown or renamed
//! code stays terminal. The upstream code is an internal input only: it is never forwarded to
//! consumers, who see this service's own stable `code` instead.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::StatusCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// Default upper bound for the combined positive and negative permission cache.
pub const DEFAULT_CACHE_CAPACITY: usize = 1024;

/// A permission returned by Falcon's documented permissions array.
///
/// Unknown fields are **accepted**. Adding a field to a JSON payload is a routine,
/// backward-compatible upstream change — and this endpoint has already shipped behavior the
/// integration guide never documented, so it will happen. Rejecting unknown fields would turn
/// one additive field into a parse failure, a negative-cached `Unavailable`, and a `503` for
/// every user on both prompt routes until a code change ships. Fail-closed means an unknown
/// *401 code* is terminal, not that an unknown *200 field* is an outage.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PermissionItem {
    pub code: String,
    pub name: String,
    pub category: String,
    #[serde(default)]
    pub page_path: Option<String>,
    pub can_read: bool,
    pub can_write: bool,
}

/// A role returned by Falcon's documented roles array.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FalconRole {
    pub id: i64,
    pub code: String,
    pub name: String,
    #[serde(default)]
    pub default_pages: Vec<String>,
}

/// The exact successful permissions response shape documented by Falcon.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FalconPermissionsResponse {
    pub user_id: i64,
    #[serde(default)]
    pub roles: Vec<FalconRole>,
    pub permissions: Vec<PermissionItem>,
}

/// The reduced permission set used by the runtime after parsing Falcon's response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permissions {
    pub user_id: i64,
    pub codes: std::collections::HashSet<String>,
}

impl FalconPermissionsResponse {
    pub fn into_permissions(self) -> Permissions {
        Permissions {
            user_id: self.user_id,
            codes: self
                .permissions
                .into_iter()
                .filter(|permission| permission.can_read)
                .map(|permission| permission.code)
                .collect(),
        }
    }
}

/// Failures the runtime distinguishes when a permissions lookup does not succeed.
///
/// The 401 split is the load-bearing part. The live endpoint returns an `error_code` in the
/// body, and only one of its values can be fixed by refreshing the token; the rest describe
/// states a new token will not change (revoked, deactivated, unknown user, wrong platform).
/// Consumers branch on this, so collapsing the two would let a deactivated account drive an
/// endless refresh loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionsFailure {
    /// A 401 whose `error_code` says a token refresh may resolve it.
    UnauthorizedRefreshable,
    /// A 401 that refreshing cannot resolve. Also the default for an unrecognised or
    /// absent `error_code`, because the codes are not covered by the integration guide.
    UnauthorizedTerminal,
    /// A 401 carrying `auth.invalid_platform` — terminal for the caller, but also the
    /// platform-allowlist **canary**: this design forwards browser-issued tokens on the
    /// strength of one ops confirmation, so this code appearing in production means that
    /// allowlist changed and must page someone, not blend into ordinary 401 noise.
    UnauthorizedPlatformCanary,
    /// A 400 carrying `auth.conflicting_credentials`. The runtime only ever sends a Bearer
    /// header, so this is a runtime request-construction bug, never a property of the
    /// token — it is answered 500, alarmed, and deliberately **not** negative-cached.
    UpstreamConflict,
    /// The endpoint could not provide a usable permissions response.
    Unavailable,
}

pub type PermissionsResult = std::result::Result<Permissions, PermissionsFailure>;

/// Provider seam used by the identity middleware and by in-process tests.
#[async_trait]
pub trait PermissionsProvider: Send + Sync {
    async fn permissions(&self, token: &str) -> PermissionsResult;
}

/// Parse the documented successful response. This is intentionally a separate seam so the wire
/// shape can be tested without making a network request.
pub fn parse_permissions_response(value: serde_json::Value) -> Result<Permissions> {
    let response: FalconPermissionsResponse = serde_json::from_value(value)?;
    Ok(response.into_permissions())
}

/// Classify a non-200 status. A 401 needs its body too, so callers route it through
/// [`classify_unauthorized`]; every other status is simply unusable.
pub fn classify_status(status: StatusCode) -> PermissionsFailure {
    if status == StatusCode::UNAUTHORIZED {
        PermissionsFailure::UnauthorizedTerminal
    } else {
        PermissionsFailure::Unavailable
    }
}

/// The one `error_code` a token refresh can resolve.
///
/// Verified live on the dev endpoint alongside `auth.missing_token`; the remaining values
/// were relayed by the backend team. They appear in **no** version of the integration guide,
/// so this is deliberately a whitelist rather than a list of terminal codes: an unknown or
/// renamed code stays terminal, and the worst case is one unnecessary re-login instead of a
/// refresh loop.
const REFRESHABLE_ERROR_CODE: &str = "auth.token_invalid";

/// Classify a 401 from its `error_code`, defaulting to terminal.
pub fn classify_unauthorized(error_code: Option<&str>) -> PermissionsFailure {
    match error_code {
        Some(REFRESHABLE_ERROR_CODE) => PermissionsFailure::UnauthorizedRefreshable,
        Some("auth.invalid_platform") => PermissionsFailure::UnauthorizedPlatformCanary,
        _ => PermissionsFailure::UnauthorizedTerminal,
    }
}

/// Read `error_code` out of the endpoint's error body, e.g.
/// `{"detail": "未登入", "error_code": "auth.missing_token"}`.
pub fn error_code_of(body: &serde_json::Value) -> Option<String> {
    body.get("error_code")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

#[derive(Debug, Clone)]
enum CacheValue {
    Positive(Permissions),
    Negative(PermissionsFailure),
}

#[derive(Debug, Clone)]
struct CacheEntry {
    value: CacheValue,
    expires_at: Instant,
}

#[derive(Debug)]
struct PermissionCache {
    entries: HashMap<String, CacheEntry>,
    lru: VecDeque<String>,
    capacity: usize,
}

impl PermissionCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            lru: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    fn get(&mut self, key: &str, now: Instant) -> Option<CacheValue> {
        let entry = self.entries.get(key)?;
        if entry.expires_at <= now {
            self.entries.remove(key);
            self.remove_lru(key);
            return None;
        }
        let value = entry.value.clone();
        self.touch(key);
        Some(value)
    }

    fn insert(&mut self, key: String, value: CacheValue, expires_at: Instant) {
        self.entries
            .insert(key.clone(), CacheEntry { value, expires_at });
        self.touch(&key);
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.lru.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn touch(&mut self, key: &str) {
        self.remove_lru(key);
        self.lru.push_back(key.to_string());
    }

    fn remove_lru(&mut self, key: &str) {
        self.lru.retain(|candidate| candidate != key);
    }
}

/// The HTTP client the identity path uses to reach Falcon.
///
/// Separate from `from_config` so a test can exercise the same transport policy the binary
/// ships with, rather than a `reqwest::Client::new()` that happens to differ.
pub fn build_http_client(timeout: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        // The end user's Falcon bearer goes to exactly one URL. reqwest's default policy would
        // follow up to ten redirects, and a same-origin hop keeps the `Authorization` header —
        // so anything in front of Falcon answering 302 could redirect a user's token onto a URL
        // this runtime never intended to call. A 3xx therefore falls through to `classify_status`
        // as an unavailable upstream.
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

/// HTTP implementation of the permissions provider with positive and negative caching.
pub struct FalconPermissionsClient {
    client: reqwest::Client,
    endpoint: String,
    positive_ttl: Duration,
    negative_ttl: Duration,
    cache: Arc<Mutex<PermissionCache>>,
}

impl FalconPermissionsClient {
    /// Build the client for the resolved **default** Falcon host.
    pub fn from_config(config: &crate::config::ResolvedIdentityConfig) -> Result<Self> {
        Self::from_config_for_host(config, &config.base_url)
    }

    /// Build a client for one specific Falcon host, sharing the `[identity]` TTL / timeout
    /// policy. One client per host keeps the bounded cache per host too: the same token string
    /// verified against two Falcons is two different facts.
    pub fn from_config_for_host(
        config: &crate::config::ResolvedIdentityConfig,
        base_url: &str,
    ) -> Result<Self> {
        let client = build_http_client(Duration::from_millis(config.request_timeout_ms.get()))?;
        Ok(Self::new_with_client(
            client,
            base_url,
            Duration::from_millis(config.positive_ttl_ms.get()),
            Duration::from_millis(config.negative_ttl_ms.get()),
            DEFAULT_CACHE_CAPACITY,
        ))
    }

    pub fn new_with_client(
        client: reqwest::Client,
        base_url: &str,
        positive_ttl: Duration,
        negative_ttl: Duration,
        capacity: usize,
    ) -> Self {
        Self {
            client,
            endpoint: format!("{}/api/auth/me/permissions", base_url.trim_end_matches('/')),
            positive_ttl,
            negative_ttl,
            cache: Arc::new(Mutex::new(PermissionCache::new(capacity))),
        }
    }

    /// SHA-256 cache key. The clear-text token is never used as a key or value.
    pub fn cache_key(token: &str) -> String {
        format!("{:x}", Sha256::digest(token.as_bytes()))
    }

    /// Which cache entry, if any, a completed lookup earns — and for how long.
    ///
    /// A method rather than a free function taking two `Duration`s on purpose: the positive and
    /// negative TTLs are the same type and mean opposite things, so an argument list is a place
    /// where they can be silently transposed. Reading them off `self` removes that hazard and
    /// leaves a seam that can be tested without a socket.
    fn cache_plan(&self, result: &PermissionsResult) -> Option<(CacheValue, Duration)> {
        match result {
            Ok(permissions) => Some((CacheValue::Positive(permissions.clone()), self.positive_ttl)),
            // A conflict is a runtime request-construction bug, not a property of this token:
            // caching it would replay a stale bug verdict after the fix ships.
            Err(PermissionsFailure::UpstreamConflict) => None,
            Err(failure) => Some((CacheValue::Negative(*failure), self.negative_ttl)),
        }
    }

    #[cfg(test)]
    fn cache_len(&self) -> usize {
        self.cache
            .lock()
            .expect("cache lock poisoned")
            .entries
            .len()
    }
}

#[async_trait]
impl PermissionsProvider for FalconPermissionsClient {
    async fn permissions(&self, token: &str) -> PermissionsResult {
        let key = Self::cache_key(token);
        if let Some(value) = self
            .cache
            .lock()
            .expect("cache lock poisoned")
            .get(&key, Instant::now())
        {
            return match value {
                CacheValue::Positive(permissions) => Ok(permissions),
                CacheValue::Negative(failure) => Err(failure),
            };
        }

        let result = match self
            .client
            .get(&self.endpoint)
            .bearer_auth(token)
            .send()
            .await
        {
            Err(_) => Err(PermissionsFailure::Unavailable),
            Ok(response) if response.status() == StatusCode::UNAUTHORIZED => {
                // A 401 carries the discriminating `error_code`; an unreadable body simply
                // yields no code, which the whitelist already treats as terminal.
                let code = response
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|body| error_code_of(&body));
                Err(classify_unauthorized(code.as_deref()))
            }
            Ok(response) if response.status() == StatusCode::BAD_REQUEST => {
                // A 400 is only special when it names conflicting credentials.
                let code = response
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|body| error_code_of(&body));
                if code.as_deref() == Some("auth.conflicting_credentials") {
                    Err(PermissionsFailure::UpstreamConflict)
                } else {
                    Err(PermissionsFailure::Unavailable)
                }
            }
            Ok(response) if response.status() != StatusCode::OK => {
                Err(classify_status(response.status()))
            }
            Ok(response) => match response.json::<FalconPermissionsResponse>().await {
                Ok(body) => Ok(body.into_permissions()),
                // A malformed 200 is an unavailable permissions response. Keep it in the same
                // result path as transport/status failures so the negative TTL protects Falcon
                // from repeated calls for a broken upstream payload.
                Err(_) => Err(PermissionsFailure::Unavailable),
            },
        };

        if let Some((value, ttl)) = self.cache_plan(&result) {
            self.cache.lock().expect("cache lock poisoned").insert(
                key,
                value,
                Instant::now() + ttl,
            );
        }
        result
    }
}

/// Canonical form of a Falcon base URL, used both for the boot-time allowlist and for the
/// per-request `X-Falcon-Api-Base-Url` header, so a caller can never slip past the allowlist
/// with a spelling difference (`HTTPS://Host/` vs `https://host`).
///
/// Rules: must parse as an absolute `http`/`https` URL with a host; no query, fragment or
/// userinfo; the path is trimmed of trailing slashes (a base URL is a prefix the runtime appends
/// `/api/auth/me/permissions` to). Scheme and host come back lowercased from the URL parser; the
/// path is case-preserved, so a path-bearing base URL must be spelled with the same case on both
/// sides. The value must be visible ASCII (an IDNA host goes in as punycode).
/// A normalized Falcon base URL without its scheme (`https://rt.hdre-eomc.com` →
/// `rt.hdre-eomc.com`): how logs and audit name an environment. Audit and logs never carry a URL
/// (see `fault_taint`), and the host alone identifies the environment.
pub fn host_label(base_url: &str) -> &str {
    base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest)
}

pub fn normalize_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Falcon base URL is empty");
    }
    let url = reqwest::Url::parse(trimmed).context("Falcon base URL is not an absolute URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        anyhow::bail!("Falcon base URL must use http or https");
    }
    if url.host_str().is_none() {
        anyhow::bail!("Falcon base URL has no host");
    }
    if url.query().is_some() || url.fragment().is_some() {
        anyhow::bail!("Falcon base URL must not carry a query or fragment");
    }
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("Falcon base URL must not carry credentials");
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Why a per-request Falcon host selection was refused. Both answer `401
/// identity.falcon_host_unknown`; they are separate so the audit trail can tell a misconfigured
/// consumer (unknown but well-formed host) from garbage in the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostSelectionError {
    /// The header value is not a well-formed base URL.
    Malformed,
    /// A well-formed base URL that is not in the boot-time allowlist.
    Unknown(String),
}

impl HostSelectionError {
    /// Stable audit `kind` for the refusal.
    pub fn audit_kind(&self) -> &'static str {
        match self {
            HostSelectionError::Malformed => "host_malformed",
            HostSelectionError::Unknown(_) => "host_unknown",
        }
    }
}

/// The set of Falcon hosts this runtime may verify end-user tokens against, each with its own
/// permissions provider (and therefore its own cache).
///
/// One runtime deployment serves several Falcon environments (dev / stage / rt / prod front-ends all
/// call the same agent), and a token is only meaningful to the Falcon that issued it. The BFF
/// names the issuer per request in `X-Falcon-Api-Base-Url`; this table is the **allowlist** that
/// header is checked against, so a consumer can only ever route a token to a Falcon the operator
/// configured — never to an arbitrary host that would say "yes" to anything. A request without
/// the header uses the default host, which keeps a consumer that predates the header working.
pub struct FalconHosts {
    default_host: String,
    providers: HashMap<String, Arc<dyn PermissionsProvider>>,
}

impl std::fmt::Debug for FalconHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut hosts: Vec<&str> = self.hosts().collect();
        hosts.sort_unstable();
        f.debug_struct("FalconHosts")
            .field("default_host", &self.default_host)
            .field("hosts", &hosts)
            .finish()
    }
}

impl FalconHosts {
    /// A table with exactly one host, which is also the default. The test seam.
    pub fn single(host: impl Into<String>, provider: Arc<dyn PermissionsProvider>) -> Self {
        let host = host.into();
        let mut providers: HashMap<String, Arc<dyn PermissionsProvider>> = HashMap::new();
        providers.insert(host.clone(), provider);
        Self {
            default_host: host,
            providers,
        }
    }

    /// Add another allowed host with its own provider (builder form, for tests and embedders).
    pub fn with_host(
        mut self,
        host: impl Into<String>,
        provider: Arc<dyn PermissionsProvider>,
    ) -> Self {
        self.providers.insert(host.into(), provider);
        self
    }

    /// Build one HTTP permissions client per allowed host from the resolved `[identity]` config.
    /// `config.allowed_base_urls` is already normalized and contains `config.base_url`.
    pub fn from_config(config: &crate::config::ResolvedIdentityConfig) -> Result<Self> {
        let mut providers: HashMap<String, Arc<dyn PermissionsProvider>> = HashMap::new();
        for host in &config.allowed_base_urls {
            let client = FalconPermissionsClient::from_config_for_host(config, host)
                .with_context(|| format!("build Falcon permissions provider for {host}"))?;
            providers.insert(host.clone(), Arc::new(client));
        }
        if !providers.contains_key(&config.base_url) {
            anyhow::bail!(
                "config_error: default Falcon base URL {} is not in allowed_base_urls",
                config.base_url
            );
        }
        Ok(Self {
            default_host: config.base_url.clone(),
            providers,
        })
    }

    /// The host used when a request names none.
    pub fn default_host(&self) -> &str {
        &self.default_host
    }

    /// Every allowed host, default included, in no particular order.
    pub fn hosts(&self) -> impl Iterator<Item = &str> {
        self.providers.keys().map(String::as_str)
    }

    /// Pick the provider for a request. `None` (header absent) selects the default host; a
    /// present value must normalize to an allowed host exactly.
    pub fn select(
        &self,
        requested: Option<&str>,
    ) -> std::result::Result<(&str, &Arc<dyn PermissionsProvider>), HostSelectionError> {
        let Some(raw) = requested else {
            return self
                .providers
                .get_key_value(&self.default_host)
                .map(|(host, provider)| (host.as_str(), provider))
                .ok_or_else(|| HostSelectionError::Unknown(self.default_host.clone()));
        };
        let host = normalize_base_url(raw).map_err(|_| HostSelectionError::Malformed)?;
        match self.providers.get_key_value(&host) {
            Some((host, provider)) => Ok((host.as_str(), provider)),
            None => Err(HostSelectionError::Unknown(host)),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn normalize_base_url_canonicalizes_case_and_trailing_slash_and_rejects_junk() {
        assert_eq!(
            normalize_base_url(" HTTPS://Dev.HDRE-eomc.com/ ").expect("valid"),
            "https://dev.hdre-eomc.com"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8787///").expect("valid"),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            normalize_base_url("https://stage.hdre-eomc.com/falcon/").expect("valid"),
            "https://stage.hdre-eomc.com/falcon"
        );
        for junk in [
            "",
            "   ",
            "dev.hdre-eomc.com",
            "ftp://dev.hdre-eomc.com",
            "https://dev.hdre-eomc.com/?x=1",
            "https://dev.hdre-eomc.com/#frag",
            "https://user:pw@dev.hdre-eomc.com",
            "not a url",
        ] {
            assert!(
                normalize_base_url(junk).is_err(),
                "{junk:?} must be rejected"
            );
        }
    }

    #[test]
    fn hosts_table_selects_default_without_header_and_allowlisted_hosts_exactly() {
        let dev = crate::test_support::ScriptedPermissionsProvider::documented(1, &[]);
        let prod = crate::test_support::ScriptedPermissionsProvider::documented(2, &[]);
        let hosts = FalconHosts::single("https://hdre-eomc.com", prod.clone())
            .with_host("https://dev.hdre-eomc.com", dev.clone());

        let (host, _) = hosts.select(None).expect("default host");
        assert_eq!(host, "https://hdre-eomc.com");

        let (host, _) = hosts
            .select(Some("HTTPS://DEV.hdre-eomc.com/"))
            .expect("allowlisted host, any spelling");
        assert_eq!(host, "https://dev.hdre-eomc.com");

        assert_eq!(
            hosts.select(Some("https://evil.example")).map(|(h, _)| h),
            Err(HostSelectionError::Unknown(
                "https://evil.example".to_string()
            ))
        );
        assert_eq!(
            hosts.select(Some("not a url")).map(|(h, _)| h),
            Err(HostSelectionError::Malformed)
        );
        assert_eq!(
            hosts.select(Some("")).map(|(h, _)| h),
            Err(HostSelectionError::Malformed)
        );
        let mut listed: Vec<&str> = hosts.hosts().collect();
        listed.sort_unstable();
        assert_eq!(
            listed,
            ["https://dev.hdre-eomc.com", "https://hdre-eomc.com"]
        );
    }

    #[test]
    fn hosts_table_from_config_builds_one_provider_per_allowed_host() {
        let config = crate::config::ResolvedIdentityConfig {
            base_url: "https://hdre-eomc.com".to_string(),
            allowed_base_urls: vec![
                "https://hdre-eomc.com".to_string(),
                "https://dev.hdre-eomc.com".to_string(),
                "https://stage.hdre-eomc.com".to_string(),
            ],
            positive_ttl_ms: std::num::NonZeroU64::new(60_000).unwrap(),
            negative_ttl_ms: std::num::NonZeroU64::new(10_000).unwrap(),
            request_timeout_ms: std::num::NonZeroU64::new(5_000).unwrap(),
        };
        let hosts = FalconHosts::from_config(&config).expect("table should build");
        assert_eq!(hosts.default_host(), "https://hdre-eomc.com");
        assert_eq!(hosts.hosts().count(), 3);
        assert!(hosts.select(Some("https://stage.hdre-eomc.com/")).is_ok());

        let mut broken = config.clone();
        broken.allowed_base_urls = vec!["https://dev.hdre-eomc.com".to_string()];
        let err = FalconHosts::from_config(&broken).expect_err("default must be allowlisted");
        assert!(err.to_string().contains("allowed_base_urls"), "{err}");
    }

    /// Spawns a listener that answers the first request with a same-origin redirect, then
    /// reports whether anything followed it.
    ///
    /// The second accept is polled with a deadline rather than blocked on, so the passing case
    /// (nothing follows) finishes instead of hanging the suite.
    fn spawn_redirect_responder(
        location: &'static str,
    ) -> (String, Arc<Mutex<usize>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local listener");
        let address = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let follows = Arc::new(Mutex::new(0_usize));
        let counter = Arc::clone(&follows);
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept first request");
            let mut request = [0_u8; 8192];
            let _ = stream.read(&mut request).expect("read first request");
            let redirect = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(redirect.as_bytes())
                .expect("write redirect");

            listener
                .set_nonblocking(true)
                .expect("listener should go non-blocking");
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut followed, _)) => {
                        *counter.lock().expect("follow counter") += 1;
                        let mut request = [0_u8; 8192];
                        let _ = followed.read(&mut request);
                        let body = r#"{"user_id":1,"roles":[],"permissions":[]}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = followed.write_all(response.as_bytes());
                        break;
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept failed: {e}"),
                }
            }
        });
        (address, follows, handle)
    }

    /// The runtime must never carry the end user's Falcon token anywhere but the one endpoint
    /// it was asked to call.
    ///
    /// reqwest's default policy follows up to 10 redirects and, crucially, *keeps* the
    /// `Authorization` header when the hop stays on the same origin — so a 302 from anything
    /// in front of Falcon would hand a user's bearer token to a URL nobody reviewed. The PRD
    /// security section states outright that no such path exists; this pins it.
    #[tokio::test]
    async fn a_redirect_is_not_followed_and_the_user_token_goes_nowhere_else() {
        let (base_url, follows, server) = spawn_redirect_responder("/api/auth/me/somewhere-else");
        let client = FalconPermissionsClient::new_with_client(
            build_http_client(Duration::from_secs(5)).expect("client should build"),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        assert_eq!(
            client.permissions("user-token").await,
            Err(PermissionsFailure::Unavailable),
            "an unexpected 3xx is an unavailable upstream, not a hop to chase"
        );
        server.join().expect("redirect responder thread");
        assert_eq!(
            *follows.lock().expect("follow counter"),
            0,
            "the redirect must not be followed: the second hop would carry the user's bearer"
        );
    }

    /// The TTL routing seam. Positive and negative TTLs are both `Duration` and mean opposite
    /// things: 60 s of "this user may" versus 10 s of "Falcon said no / was down". Transposing
    /// them either makes a revocation take 6x longer to bite or locks a valid user out for a
    /// minute after one upstream blip, and no other test in this file would notice.
    #[test]
    fn cache_plan_routes_each_outcome_to_the_right_ttl() {
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            "http://falcon.invalid",
            Duration::from_secs(60),
            Duration::from_secs(10),
            4,
        );
        let granted = Permissions {
            user_id: 7,
            codes: ["hdrenewables:elecsvc:starcharger:finance".to_string()]
                .into_iter()
                .collect(),
        };

        let (value, ttl) = client
            .cache_plan(&Ok(granted.clone()))
            .expect("a successful lookup is cached");
        assert!(matches!(value, CacheValue::Positive(p) if p == granted));
        assert_eq!(
            ttl,
            Duration::from_secs(60),
            "success uses the positive TTL"
        );

        for failure in [
            PermissionsFailure::UnauthorizedRefreshable,
            PermissionsFailure::UnauthorizedTerminal,
            PermissionsFailure::UnauthorizedPlatformCanary,
            PermissionsFailure::Unavailable,
        ] {
            let (value, ttl) = client
                .cache_plan(&Err(failure))
                .unwrap_or_else(|| panic!("{failure:?} is negative-cached"));
            assert!(matches!(value, CacheValue::Negative(f) if f == failure));
            assert_eq!(
                ttl,
                Duration::from_secs(10),
                "{failure:?} must use the negative TTL"
            );
        }

        assert!(
            client
                .cache_plan(&Err(PermissionsFailure::UpstreamConflict))
                .is_none(),
            "a request-construction bug is never cached"
        );
    }

    /// The expiry branch of `PermissionCache::get`. Every other cache test finishes well inside
    /// a 10 s TTL, so this branch never ran: the positive TTL is the upper bound on how long a
    /// revoked permission keeps working, and nothing was pinning it.
    #[test]
    fn cache_entries_stop_being_served_once_their_ttl_passes() {
        let mut cache = PermissionCache::new(4);
        let now = Instant::now();
        let granted = Permissions {
            user_id: 7,
            codes: std::collections::HashSet::new(),
        };
        cache.insert(
            "positive".to_string(),
            CacheValue::Positive(granted),
            now + Duration::from_secs(60),
        );
        cache.insert(
            "negative".to_string(),
            CacheValue::Negative(PermissionsFailure::Unavailable),
            now + Duration::from_secs(10),
        );

        assert!(cache
            .get("positive", now + Duration::from_secs(59))
            .is_some());
        assert!(cache
            .get("negative", now + Duration::from_secs(9))
            .is_some());

        // The negative entry lapses first: Falcon gets re-probed while the granted user is
        // still being served from cache.
        assert!(cache
            .get("negative", now + Duration::from_secs(11))
            .is_none());
        assert!(cache
            .get("positive", now + Duration::from_secs(11))
            .is_some());

        // An expired entry is evicted, not merely hidden, so a stale key cannot occupy
        // capacity forever.
        assert_eq!(cache.entries.len(), 1);
        assert!(cache
            .get("positive", now + Duration::from_secs(61))
            .is_none());
        assert!(cache.entries.is_empty());
        assert!(
            cache.lru.is_empty(),
            "eviction must clear the LRU shadow too"
        );
    }

    /// Live evidence (2026-08-31, `https://dev.hdre-eomc.com/api/auth/me/permissions`,
    /// credential-free probes): the endpoint returns `401` with a body carrying an
    /// `error_code`, e.g. `{"detail": "未登入", "error_code": "auth.missing_token"}` and
    /// `{"detail": "Token 無效或已過期", "error_code": "auth.token_invalid"}`.
    ///
    /// Only `auth.token_invalid` is fixable by refreshing the token. Collapsing every 401
    /// into one bucket would leave the consumer unable to tell "refresh will help" from
    /// "refresh can never help", which is precisely how an infinite refresh loop is built
    /// against a deactivated account.
    #[test]
    fn only_token_invalid_is_classified_as_refreshable() {
        assert_eq!(
            classify_unauthorized(Some("auth.token_invalid")),
            PermissionsFailure::UnauthorizedRefreshable
        );

        for code in [
            "auth.missing_token",
            "auth.token_revoked",
            "auth.user_not_found",
            "auth.user_inactive",
        ] {
            assert_eq!(
                classify_unauthorized(Some(code)),
                PermissionsFailure::UnauthorizedTerminal,
                "`{code}` must not invite a refresh"
            );
        }

        // `auth.invalid_platform` is terminal for the caller too, but classifies to its own
        // variant so the middleware can raise the platform-allowlist canary alarm.
        assert_eq!(
            classify_unauthorized(Some("auth.invalid_platform")),
            PermissionsFailure::UnauthorizedPlatformCanary
        );
    }

    /// The `auth.*` codes are **not** documented in the integration guide (verified across
    /// every branch that carries it). They can therefore change without a contract update,
    /// so the mapping is a whitelist: anything unrecognised — a new code, a renamed one, or
    /// a body with no `error_code` at all — is terminal.
    ///
    /// The failure modes are asymmetric. Treating a refreshable failure as terminal costs
    /// one re-login; treating a terminal failure as refreshable costs an infinite loop.
    #[test]
    fn unknown_and_absent_error_codes_default_to_terminal() {
        assert_eq!(
            classify_unauthorized(Some("auth.some_future_code")),
            PermissionsFailure::UnauthorizedTerminal
        );
        assert_eq!(
            classify_unauthorized(None),
            PermissionsFailure::UnauthorizedTerminal
        );
    }

    /// A non-401 still classifies by status alone; only the 401 branch consults the body.
    #[test]
    fn non_401_statuses_remain_unavailable() {
        assert_eq!(
            classify_status(StatusCode::INTERNAL_SERVER_ERROR),
            PermissionsFailure::Unavailable
        );
        assert_eq!(
            classify_status(StatusCode::BAD_GATEWAY),
            PermissionsFailure::Unavailable
        );
    }

    /// The error body shape is the one the live endpoint returns.
    #[test]
    fn error_code_is_read_from_the_documented_body_shape() {
        let body = serde_json::json!({"detail": "未登入", "error_code": "auth.missing_token"});
        assert_eq!(error_code_of(&body).as_deref(), Some("auth.missing_token"));

        let no_code = serde_json::json!({"detail": "something else"});
        assert_eq!(error_code_of(&no_code), None);
    }
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn spawn_responder(
        status: &'static str,
        body: &'static str,
        requests: usize,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local listener");
        let address = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let handle = thread::spawn(move || {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().expect("accept request");
                let mut request = [0_u8; 8192];
                let _ = stream.read(&mut request).expect("read request");
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write response");
            }
        });
        (address, handle)
    }

    fn spawn_capturing_responder(
        status: &'static str,
        body: &'static str,
    ) -> (String, Arc<Mutex<Option<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local listener");
        let address = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let captured = Arc::new(Mutex::new(None));
        let thread_captured = captured.clone();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0_u8; 8192];
            let bytes_read = stream.read(&mut request).expect("read request");
            *thread_captured
                .lock()
                .expect("capture lock should not be poisoned") =
                Some(String::from_utf8_lossy(&request[..bytes_read]).into_owned());
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        });
        (address, captured, handle)
    }

    fn spawn_slow_responder(delay: Duration) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local listener");
        let address = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0_u8; 8192];
            let _ = stream.read(&mut request).expect("read request");
            thread::sleep(delay);
        });
        (address, handle)
    }

    #[test]
    /// S-RUNTIME-SEC-02 AC-001
    fn documented_response_parses_role_objects_and_filters_to_readable_permissions() {
        let response = serde_json::json!({
            "user_id": 123,
            "roles": [{
                "id": 10,
                "code": "viewer",
                "name": "檢視者",
                "default_pages": ["/dashboard/"]
            }],
            "permissions": [{
                "code": "admin:permissions",
                "name": "權限管理",
                "category": "admin",
                "page_path": "/admin/permissions",
                "can_read": true,
                "can_write": false
            }, {
                "code": "admin:write",
                "name": "寫入",
                "category": "admin",
                "page_path": null,
                "can_read": false,
                "can_write": true
            }]
        });

        let permissions = parse_permissions_response(response).expect("documented 200 must parse");
        assert_eq!(permissions.user_id, 123);
        assert_eq!(permissions.codes.len(), 1);
        assert!(permissions.codes.contains("admin:permissions"));
    }

    #[test]
    fn classify_status_defaults_a_401_to_terminal() {
        // Reached only for a 401 whose body could not be read; the client's own 401 arm
        // consults `error_code` first.
        assert_eq!(
            classify_status(StatusCode::UNAUTHORIZED),
            PermissionsFailure::UnauthorizedTerminal
        );
    }

    /// The refreshable path end to end over HTTP, not just through the pure classifier.
    ///
    /// This is the one 401 a consumer is allowed to spend its single refresh on. Without a
    /// wire-level test, a regression in reading the 401 body would silently collapse every
    /// refreshable 401 into terminal and the whole suite would stay green — the consumer
    /// would simply stop refreshing, which is invisible until someone's session dies.
    #[tokio::test]
    async fn wire_401_with_token_invalid_is_refreshable() {
        let (base_url, server) = spawn_responder(
            "401 Unauthorized",
            r#"{"detail":"Token 無效或已過期","error_code":"auth.token_invalid"}"#,
            1,
        );
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        assert_eq!(
            client.permissions("expired-token").await,
            Err(PermissionsFailure::UnauthorizedRefreshable)
        );
        server.join().expect("responder thread");
    }

    /// A 400 naming conflicting credentials is a runtime bug: surfaced as its own variant and
    /// deliberately **not** negative-cached, so the very next request re-probes the upstream
    /// instead of replaying a stale bug verdict for the cache window.
    #[tokio::test]
    async fn wire_400_conflict_is_not_cached_and_reprobes() {
        let (base_url, server) = spawn_responder(
            "400 Bad Request",
            r#"{"detail":"憑證衝突","error_code":"auth.conflicting_credentials"}"#,
            2,
        );
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            4,
        );

        assert_eq!(
            client.permissions("same-token").await,
            Err(PermissionsFailure::UpstreamConflict)
        );
        // Same token immediately again: the responder must be hit a second time.
        assert_eq!(
            client.permissions("same-token").await,
            Err(PermissionsFailure::UpstreamConflict)
        );
        server.join().expect("responder thread");
    }

    /// The mirror case: a real code that is not the whitelisted one stays terminal over the
    /// wire. Pins that the client reads the body and applies the whitelist, rather than
    /// happening to return terminal because it ignored the body entirely.
    #[tokio::test]
    /// S-RUNTIME-SEC-02 AC-025
    async fn wire_401_with_another_code_is_terminal() {
        let (base_url, server) = spawn_responder(
            "401 Unauthorized",
            r#"{"detail":"帳號已停用","error_code":"auth.user_inactive"}"#,
            1,
        );
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        assert_eq!(
            client.permissions("deactivated-user-token").await,
            Err(PermissionsFailure::UnauthorizedTerminal)
        );
        server.join().expect("responder thread");
    }

    /// An additive upstream field must not break the success path. Rejecting unknown fields
    /// would turn one routine backward-compatible change into a 503 for every user.
    #[test]
    fn unknown_fields_in_a_200_body_still_parse() {
        let response = serde_json::json!({
            "user_id": 123,
            "tenant": "hdre",
            "roles": [{"id": 10, "code": "viewer", "name": "檢視者", "extra": true}],
            "permissions": [{
                "code": "admin:permissions",
                "name": "權限管理",
                "category": "admin",
                "page_path": "/admin/permissions",
                "can_read": true,
                "can_write": false,
                "granted_at": "2026-08-31T00:00:00Z"
            }]
        });

        let permissions =
            parse_permissions_response(response).expect("additive fields must not break parsing");
        assert!(permissions.codes.contains("admin:permissions"));
    }

    #[tokio::test]
    /// S-RUNTIME-SEC-02 AC-001
    async fn http_client_uses_documented_permissions_path_and_bearer_transport() {
        let body = r#"{
            "user_id": 123,
            "roles": [],
            "permissions": []
        }"#;
        let (base_url, captured, server) = spawn_capturing_responder("200 OK", body);
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        client
            .permissions("documented-token")
            .await
            .expect("documented response should be accepted");
        server
            .join()
            .expect("capturing upstream request should finish");

        let request = captured
            .lock()
            .expect("capture lock should not be poisoned")
            .clone()
            .expect("upstream request should be captured")
            .to_ascii_lowercase();
        assert!(request.starts_with("get /api/auth/me/permissions http/1.1"));
        assert!(request
            .lines()
            .any(|line| line == "authorization: bearer documented-token"));
    }

    #[tokio::test]
    /// S-RUNTIME-SEC-02 AC-011
    async fn http_client_maps_request_timeout_to_unavailable() {
        let (base_url, server) = spawn_slow_responder(Duration::from_millis(100));
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(20))
            .build()
            .expect("short-timeout client should build");
        let client = FalconPermissionsClient::new_with_client(
            http,
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        assert_eq!(
            client.permissions("timeout-token").await,
            Err(PermissionsFailure::Unavailable)
        );
        server.join().expect("slow responder should finish");
    }

    #[tokio::test]
    /// S-RUNTIME-SEC-02 AC-003, AC-002（cache 半邊）
    async fn positive_cache_reuses_a_lookup_and_never_stores_the_clear_token() {
        let body = r#"{
            "user_id": 123,
            "roles": [],
            "permissions": [{
                "code": "finance:read",
                "name": "Finance",
                "category": "finance",
                "page_path": null,
                "can_read": true,
                "can_write": false
            }]
        }"#;
        let (base_url, server) = spawn_responder("200 OK", body, 1);
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        let first = client.permissions("secret-user-token").await;
        let second = client.permissions("secret-user-token").await;

        assert_eq!(first, second);
        assert_eq!(client.cache_len(), 1);
        let key = FalconPermissionsClient::cache_key("secret-user-token");
        assert!(!key.contains("secret-user-token"));
        server
            .join()
            .expect("single upstream request should finish");
    }

    #[tokio::test]
    /// S-RUNTIME-SEC-02 AC-020
    async fn unauthorized_cache_replays_the_same_failure_from_one_upstream_call() {
        let (base_url, server) =
            spawn_responder("401 Unauthorized", r#"{"detail":"do not parse"}"#, 1);
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        assert_eq!(
            client.permissions("expired-token").await,
            Err(PermissionsFailure::UnauthorizedTerminal)
        );
        assert_eq!(
            client.permissions("expired-token").await,
            Err(PermissionsFailure::UnauthorizedTerminal)
        );
        assert_eq!(client.cache_len(), 1);
        server
            .join()
            .expect("single upstream request should finish");
    }

    #[tokio::test]
    async fn malformed_success_is_negative_cached_as_unavailable() {
        let (base_url, server) = spawn_responder("200 OK", r#"{"not":"the documented shape"}"#, 1);
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        assert_eq!(
            client.permissions("malformed-token").await,
            Err(PermissionsFailure::Unavailable)
        );
        assert_eq!(
            client.permissions("malformed-token").await,
            Err(PermissionsFailure::Unavailable)
        );
        assert_eq!(client.cache_len(), 1);
        server
            .join()
            .expect("single upstream request should finish");
    }

    #[tokio::test]
    async fn transport_failure_is_negative_cached_as_unavailable() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local listener");
        let base_url = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        drop(listener);
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        assert_eq!(
            client.permissions("unavailable-token").await,
            Err(PermissionsFailure::Unavailable)
        );
        assert_eq!(
            client.permissions("unavailable-token").await,
            Err(PermissionsFailure::Unavailable)
        );
        assert_eq!(client.cache_len(), 1);
    }

    #[tokio::test]
    async fn cache_evicts_the_least_recently_used_entry_at_its_bound() {
        let body = r#"{
            "user_id": 123,
            "roles": [],
            "permissions": [{
                "code": "finance:read",
                "name": "Finance",
                "category": "finance",
                "page_path": null,
                "can_read": true,
                "can_write": false
            }]
        }"#;
        let (base_url, server) = spawn_responder("200 OK", body, 4);
        let client = FalconPermissionsClient::new_with_client(
            reqwest::Client::new(),
            &base_url,
            Duration::from_secs(60),
            Duration::from_secs(10),
            2,
        );

        client.permissions("token-a").await.expect("first lookup");
        client.permissions("token-b").await.expect("second lookup");
        client
            .permissions("token-a")
            .await
            .expect("touch first lookup");
        client
            .permissions("token-c")
            .await
            .expect("evict least recently used");
        assert_eq!(client.cache_len(), 2);
        client
            .permissions("token-b")
            .await
            .expect("token b was evicted");
        server
            .join()
            .expect("all expected upstream requests should finish");
    }
}
