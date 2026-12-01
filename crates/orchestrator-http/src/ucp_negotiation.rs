//! UCP platform profile negotiation (UCP `2026-08-25` overview, "Negotiation
//! Protocol", "Intersection Algorithm", "Profile Requirements" and "Request-Time
//! Validation").
//!
//! A platform names its profile on every request: the `UCP-Agent` header
//! (`profile="https://..."`, an RFC 8941 dictionary) on REST, and
//! `meta["ucp-agent"].profile` on MCP. The business fetches that profile (or
//! reuses a cached copy), checks the platform's protocol version, and computes
//! the capability intersection; responses then list only negotiated
//! capabilities. Both bindings share one [`UcpNegotiator`].
//!
//! Enforcement is configured with [`NegotiationMode`]: `off` keeps the
//! pre-negotiation behaviour, `lenient` negotiates when it can and never
//! refuses a request, `strict` refuses as the specification requires.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::auth::AuthContextExtractor;
use crate::outbound::{self, FetchError, FetchLimits};
use crate::state::AppState;

/// Profiles are reused for at least this long whatever their `Cache-Control`
/// says ("SHOULD cache profiles with a minimum TTL floor of 60 seconds").
pub const PROFILE_TTL_FLOOR_SECS: u64 = 60;
/// Upper bound on how long a profile is reused, so a changed profile is seen
/// within the hour.
pub const PROFILE_TTL_CAP_SECS: u64 = 3600;
/// A profile that could not be fetched or parsed is not fetched again for this
/// long, so a dead profile URL cannot turn every request into a fetch.
pub const PROFILE_FAILURE_TTL_SECS: u64 = 15;
/// Largest profile accepted (the specification asks for no less than 128 KiB).
pub const PROFILE_MAX_BYTES: usize = 256 * 1024;
/// Distinct profile URLs kept in the cache.
pub const PROFILE_CACHE_CAPACITY: usize = 256;

/// How strictly negotiation is enforced (`UCP_PROFILE_NEGOTIATION`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NegotiationMode {
    /// No profile is fetched; responses list every capability, as before
    /// negotiation existed. The MCP binding still requires a profile URL.
    #[default]
    Off,
    /// Profiles are fetched and the intersection applied when that works; a
    /// missing, unreachable, malformed or incompatible profile is counted and
    /// the request proceeds without negotiation.
    Lenient,
    /// The specification's behaviour: every failure refuses the request.
    Strict,
}

impl NegotiationMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "off" => Ok(Self::Off),
            "lenient" => Ok(Self::Lenient),
            "strict" => Ok(Self::Strict),
            other => Err(format!(
                "UCP_PROFILE_NEGOTIATION: {other:?} is not one of off, lenient, strict"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Lenient => "lenient",
            Self::Strict => "strict",
        }
    }
}

/// Why a platform profile could not be negotiated. Each maps to the code,
/// REST status and MCP error the specification gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NegotiationError {
    /// No profile, or a profile URL that is malformed, not HTTPS, or resolves to
    /// a prohibited address.
    InvalidProfileUrl(String),
    /// The profile could not be fetched (DNS, connect, timeout, non-200).
    ProfileUnreachable(String),
    /// The profile is not a valid UCP platform profile.
    ProfileMalformed(String),
    /// The platform's protocol version is neither ours nor one we support.
    VersionUnsupported { requested: String },
}

impl NegotiationError {
    /// The UCP error code, also the metrics label.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidProfileUrl(_) => "invalid_profile_url",
            Self::ProfileUnreachable(_) => "profile_unreachable",
            Self::ProfileMalformed(_) => "profile_malformed",
            Self::VersionUnsupported { .. } => "version_unsupported",
        }
    }

    /// REST status: `400`, `424`, `422`, `422`.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::InvalidProfileUrl(_) => StatusCode::BAD_REQUEST,
            Self::ProfileUnreachable(_) => StatusCode::FAILED_DEPENDENCY,
            Self::ProfileMalformed(_) | Self::VersionUnsupported { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
        }
    }

    /// Human-readable description, safe to return to the caller.
    pub fn content(&self) -> String {
        match self {
            Self::InvalidProfileUrl(detail)
            | Self::ProfileUnreachable(detail)
            | Self::ProfileMalformed(detail) => detail.clone(),
            Self::VersionUnsupported { requested } => format!(
                "Protocol version {requested} is not supported. This business supports versions {}.",
                orchestrator_core::UCP_SUPPORTED_VERSIONS.join(", ")
            ),
        }
    }
}

/// One capability as a profile declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityEntry {
    pub version: String,
    pub extends: Vec<String>,
}

/// Capability registry: name → declared versions.
pub type Capabilities = BTreeMap<String, Vec<CapabilityEntry>>;

/// What a platform profile contributes to negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformProfile {
    pub version: String,
    pub capabilities: Capabilities,
}

/// The outcome of a successful negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiated {
    /// The platform's protocol version, which this business supports.
    pub version: String,
    /// Negotiated capability name → selected version.
    pub capabilities: BTreeMap<String, String>,
}

impl Negotiated {
    pub fn includes(&self, capability: &str) -> bool {
        self.capabilities.contains_key(capability)
    }

    /// Keep only negotiated capabilities in a response's `ucp.capabilities`,
    /// each at its negotiated version. Payment Authentication actions are
    /// withheld unless that extension was negotiated.
    pub fn restrict(&self, body: &mut Value) {
        if !self.includes(crate::dto::UCP_PAYMENT_AUTHENTICATION_EXTENSION) {
            withhold_payment_actions(body);
        }
        let Some(capabilities) = body
            .get_mut("ucp")
            .and_then(|ucp| ucp.get_mut("capabilities"))
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        capabilities.retain(|name, _| self.capabilities.contains_key(name));
        for (name, entries) in capabilities.iter_mut() {
            if let Some(entries) = entries.as_array_mut() {
                for entry in entries.iter_mut() {
                    entry["version"] = Value::String(self.capabilities[name].clone());
                }
            }
        }
    }
}

/// A business must not emit Payment Authentication actions unless the
/// platform negotiated `dev.ucp.common.payment.authentication`. Without it a
/// checkout paused for 3DS2 cannot be finished by this platform, so it is shown
/// at its cart status with a recoverable `payment_failed` error instead: the
/// platform can complete again with another instrument.
pub fn withhold_payment_actions(body: &mut Value) {
    let Some(checkout) = body.as_object_mut() else {
        return;
    };
    let carries_payment_actions = checkout
        .get("actions")
        .and_then(Value::as_object)
        .is_some_and(|actions| {
            actions
                .keys()
                .any(|kind| kind.starts_with("dev.ucp.common.payment."))
        });
    if !carries_payment_actions {
        return;
    }
    checkout.remove("actions");
    checkout.remove("payment");
    if checkout.get("status").and_then(Value::as_str) == Some("complete_in_progress") {
        checkout.insert(
            "status".to_string(),
            Value::String("ready_for_complete".to_string()),
        );
    }
    if let Some(capabilities) = checkout
        .get_mut("ucp")
        .and_then(|ucp| ucp.get_mut("capabilities"))
        .and_then(Value::as_object_mut)
    {
        capabilities.remove(crate::dto::UCP_PAYMENT_AUTHENTICATION_EXTENSION);
    }
    let message = serde_json::json!({
        "type": "error",
        "code": "payment_failed",
        "content": "The payment needs 3DS2 authentication, which requires the dev.ucp.common.payment.authentication extension; use another payment instrument",
        "severity": "recoverable",
    });
    match checkout.get_mut("messages").and_then(Value::as_array_mut) {
        Some(messages) => messages.push(message),
        None => {
            checkout.insert("messages".to_string(), Value::Array(vec![message]));
        }
    }
    orchestrator_observability::incr("ucp_negotiation_payment_actions_withheld_total");
}

/// The UCP-native error response for `capabilities_incompatible`: the
/// operation's capability is not in the intersection. Returned with `200` on
/// REST and as a result on MCP.
pub fn capabilities_incompatible(capability: &str) -> Value {
    orchestrator_observability::incr("ucp_negotiation_capabilities_incompatible_total");
    serde_json::json!({
        "ucp": {
            "version": orchestrator_core::UCP_LATEST_VERSION,
            "status": "error",
            "capabilities": {},
        },
        "messages": [{
            "type": "error",
            "code": "capabilities_incompatible",
            "content": format!("{capability} is not in the negotiated capability intersection"),
            "severity": "unrecoverable",
        }],
    })
}

/// The `profile` member of a `UCP-Agent` header: an RFC 8941 dictionary whose
/// `profile` value is a string. Other members and parameters are ignored.
pub fn profile_from_header(header: &str) -> Result<String, NegotiationError> {
    let invalid = |why: &str| NegotiationError::InvalidProfileUrl(format!("UCP-Agent: {why}"));
    let mut rest = header.trim_start_matches([' ', '\t']);
    let mut profile = None;
    while !rest.is_empty() {
        let key_len = rest
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || "_-.*".contains(c)))
            .unwrap_or(rest.len());
        if key_len == 0 || !rest.starts_with(|c: char| c.is_ascii_lowercase() || c == '*') {
            return Err(invalid("not a structured-field dictionary"));
        }
        let key = &rest[..key_len];
        rest = &rest[key_len..];
        let value = if let Some(after) = rest.strip_prefix('=') {
            let (item, after) =
                bare_item(after).ok_or_else(|| invalid("malformed member value"))?;
            rest = after;
            item
        } else {
            BareItem::Other
        };
        rest = skip_parameters(rest).ok_or_else(|| invalid("malformed parameters"))?;
        // Later duplicates win (RFC 8941 §4.2.2).
        if key == "profile" {
            profile = Some(value);
        }
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            break;
        }
        rest = rest
            .strip_prefix(',')
            .ok_or_else(|| invalid("members must be separated by commas"))?
            .trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return Err(invalid("trailing comma"));
        }
    }
    match profile {
        Some(BareItem::String(url)) => Ok(url),
        Some(BareItem::Other) => Err(invalid("profile must be a string")),
        None => Err(invalid("profile member is required")),
    }
}

enum BareItem {
    String(String),
    Other,
}

/// One bare item: a string is decoded, anything else (token, number, boolean,
/// byte sequence, inner list) is skipped.
fn bare_item(input: &str) -> Option<(BareItem, &str)> {
    if let Some(body) = input.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = body.char_indices();
        while let Some((index, c)) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some((_, escaped @ ('"' | '\\'))) => value.push(escaped),
                    _ => return None,
                },
                '"' => return Some((BareItem::String(value), &body[index + 1..])),
                ' '..='~' => value.push(c),
                _ => return None,
            }
        }
        return None;
    }
    if let Some(body) = input.strip_prefix('(') {
        let end = body.find(')')?;
        return Some((BareItem::Other, &body[end + 1..]));
    }
    let end = input.find([',', ';', ' ', '\t']).unwrap_or(input.len());
    (end > 0).then(|| (BareItem::Other, &input[end..]))
}

fn skip_parameters(mut input: &str) -> Option<&str> {
    while let Some(after) = input.strip_prefix(';') {
        let after = after.trim_start_matches(' ');
        let key_len = after
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || "_-.*".contains(c)))
            .unwrap_or(after.len());
        if key_len == 0 {
            return None;
        }
        input = &after[key_len..];
        if let Some(value) = input.strip_prefix('=') {
            input = bare_item(value)?.1;
        }
    }
    Some(input)
}

fn is_version(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        })
}

/// A capability registry as profiles publish it (`ucp.capabilities`).
pub fn parse_capabilities(registry: &Value) -> Result<Capabilities, String> {
    let Some(registry) = registry.as_object() else {
        return Err("ucp.capabilities must be an object".to_string());
    };
    let mut capabilities = Capabilities::new();
    for (name, entries) in registry {
        let entries = entries
            .as_array()
            .ok_or_else(|| format!("ucp.capabilities[{name:?}] must be an array"))?;
        let mut parsed = Vec::with_capacity(entries.len());
        for entry in entries {
            let version = entry["version"]
                .as_str()
                .filter(|v| is_version(v))
                .ok_or_else(|| format!("ucp.capabilities[{name:?}] needs YYYY-MM-DD versions"))?;
            let extends = match &entry["extends"] {
                Value::Null => Vec::new(),
                Value::String(parent) => vec![parent.clone()],
                Value::Array(parents) if !parents.is_empty() => parents
                    .iter()
                    .map(|p| p.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        format!("ucp.capabilities[{name:?}].extends must name capabilities")
                    })?,
                _ => {
                    return Err(format!(
                        "ucp.capabilities[{name:?}].extends must be a name or a non-empty array"
                    ))
                }
            };
            parsed.push(CapabilityEntry {
                version: version.to_string(),
                extends,
            });
        }
        capabilities.insert(name.clone(), parsed);
    }
    Ok(capabilities)
}

/// A platform profile document: `ucp.version`, `ucp.services` and
/// `ucp.payment_handlers` are required, `ucp.capabilities` optional.
pub fn parse_platform_profile(body: &[u8]) -> Result<PlatformProfile, NegotiationError> {
    let malformed =
        |why: String| NegotiationError::ProfileMalformed(format!("platform profile: {why}"));
    let document: Value =
        serde_json::from_slice(body).map_err(|_| malformed("not JSON".to_string()))?;
    let ucp = document
        .get("ucp")
        .filter(|ucp| ucp.is_object())
        .ok_or_else(|| malformed("a ucp object is required".to_string()))?;
    let version = ucp["version"]
        .as_str()
        .filter(|v| is_version(v))
        .ok_or_else(|| malformed("ucp.version must be YYYY-MM-DD".to_string()))?;
    for registry in ["services", "payment_handlers"] {
        if !ucp[registry].is_object() {
            return Err(malformed(format!("ucp.{registry} must be an object")));
        }
    }
    let capabilities = match ucp.get("capabilities") {
        None => Capabilities::new(),
        Some(registry) => parse_capabilities(registry).map_err(malformed)?,
    };
    Ok(PlatformProfile {
        version: version.to_string(),
        capabilities,
    })
}

/// The Intersection Algorithm: capabilities both sides declare, each at the
/// highest version both list, then extensions whose parents all fell out are
/// pruned until nothing changes.
pub fn intersect(business: &Capabilities, platform: &Capabilities) -> BTreeMap<String, String> {
    let mut selected: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    for (name, ours) in business {
        let Some(theirs) = platform.get(name) else {
            continue;
        };
        let theirs: BTreeSet<&str> = theirs.iter().map(|e| e.version.as_str()).collect();
        if let Some(entry) = ours
            .iter()
            .filter(|e| theirs.contains(e.version.as_str()))
            .max_by(|a, b| a.version.cmp(&b.version))
        {
            selected.insert(name.clone(), (entry.version.clone(), entry.extends.clone()));
        }
    }
    loop {
        let orphans: Vec<String> = selected
            .iter()
            .filter(|(_, (_, extends))| {
                !extends.is_empty() && !extends.iter().any(|p| selected.contains_key(p))
            })
            .map(|(name, _)| name.clone())
            .collect();
        if orphans.is_empty() {
            break;
        }
        for name in orphans {
            selected.remove(&name);
        }
    }
    selected
        .into_iter()
        .map(|(name, (version, _))| (name, version))
        .collect()
}

/// Fetches a platform profile document.
#[async_trait::async_trait]
pub trait ProfileFetcher: Send + Sync {
    /// The document body and how many seconds its origin allows it to be cached.
    async fn fetch(&self, url: &url::Url) -> Result<(Vec<u8>, u64), FetchError>;
}

/// Production fetcher: [`outbound::fetch`] with the profile limits.
pub struct HttpsProfileFetcher;

#[async_trait::async_trait]
impl ProfileFetcher for HttpsProfileFetcher {
    async fn fetch(&self, url: &url::Url) -> Result<(Vec<u8>, u64), FetchError> {
        let fetched = outbound::fetch(
            url,
            "application/json",
            &[],
            FetchLimits {
                max_bytes: PROFILE_MAX_BYTES,
                default_max_age: PROFILE_TTL_FLOOR_SECS,
                max_max_age: PROFILE_TTL_CAP_SECS,
            },
        )
        .await?;
        Ok((fetched.body, fetched.max_age_seconds))
    }
}

type CacheEntry = (Instant, Result<PlatformProfile, NegotiationError>);

/// Shared by the REST and MCP bindings.
pub struct UcpNegotiator {
    mode: NegotiationMode,
    fetcher: Arc<dyn ProfileFetcher>,
    cache: Mutex<HashMap<String, CacheEntry>>,
}

impl UcpNegotiator {
    pub fn new(mode: NegotiationMode, fetcher: Arc<dyn ProfileFetcher>) -> Self {
        Self {
            mode,
            fetcher,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn mode(&self) -> NegotiationMode {
        self.mode
    }

    /// Negotiate one request. `profile` is the URL the platform named, if any;
    /// `business` is this deployment's capability registry. `transport` labels
    /// the metrics (`rest`, `mcp`).
    ///
    /// `Ok(None)` means the request proceeds without negotiation: the mode is
    /// `off`, or `lenient` and negotiation failed.
    pub async fn negotiate(
        &self,
        transport: &str,
        profile: Option<&str>,
        business: &Capabilities,
    ) -> Result<Option<Negotiated>, NegotiationError> {
        let profile = profile.map(str::to_string).ok_or_else(|| {
            NegotiationError::InvalidProfileUrl("a platform profile URL is required".to_string())
        });
        self.negotiate_profile(transport, profile, business).await
    }

    /// [`negotiate`](Self::negotiate) for a REST request's `UCP-Agent` header.
    pub async fn negotiate_header(
        &self,
        header: Option<&str>,
        business: &Capabilities,
    ) -> Result<Option<Negotiated>, NegotiationError> {
        let profile = header.map(profile_from_header).unwrap_or_else(|| {
            Err(NegotiationError::InvalidProfileUrl(
                "the UCP-Agent header is required".to_string(),
            ))
        });
        self.negotiate_profile("rest", profile, business).await
    }

    /// Whether an operation on `capability` may run. A strict negotiator refuses
    /// one outside the intersection with the `capabilities_incompatible` UCP
    /// error response (the `Err` value); a lenient one runs it unnegotiated.
    pub fn admit(
        &self,
        negotiated: Option<Negotiated>,
        capability: Option<&str>,
    ) -> Result<Option<Negotiated>, Value> {
        match (negotiated, capability) {
            (Some(negotiated), Some(capability)) if !negotiated.includes(capability) => {
                if self.mode == NegotiationMode::Strict {
                    Err(capabilities_incompatible(capability))
                } else {
                    orchestrator_observability::incr("ucp_negotiation_lenient_bypass_total");
                    Ok(None)
                }
            }
            (negotiated, _) => Ok(negotiated),
        }
    }

    async fn negotiate_profile(
        &self,
        transport: &str,
        profile: Result<String, NegotiationError>,
        business: &Capabilities,
    ) -> Result<Option<Negotiated>, NegotiationError> {
        if self.mode == NegotiationMode::Off {
            return Ok(None);
        }
        let started = Instant::now();
        let outcome = match profile {
            Ok(profile) => self.try_negotiate(&profile, business).await,
            Err(error) => Err(error),
        };
        let label = match &outcome {
            Ok(_) => "negotiated",
            Err(error) => error.code(),
        };
        orchestrator_observability::incr("ucp_negotiation_total");
        orchestrator_observability::observe_operation(
            &format!("ucp_negotiation_{transport}"),
            label,
            started.elapsed().as_secs_f64(),
        );
        match outcome {
            Ok(negotiated) => Ok(Some(negotiated)),
            Err(error) if self.mode == NegotiationMode::Lenient => {
                orchestrator_observability::incr("ucp_negotiation_lenient_bypass_total");
                tracing::info!(
                    code = error.code(),
                    transport,
                    "UCP negotiation failed; proceeding (lenient)"
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn try_negotiate(
        &self,
        profile: &str,
        business: &Capabilities,
    ) -> Result<Negotiated, NegotiationError> {
        let url = outbound::https_url(profile).map_err(|_| {
            NegotiationError::InvalidProfileUrl(format!(
                "platform profile {profile} is not an https URL"
            ))
        })?;
        let platform = self.profile(&url).await?;
        if !orchestrator_core::UCP_SUPPORTED_VERSIONS.contains(&platform.version.as_str()) {
            return Err(NegotiationError::VersionUnsupported {
                requested: platform.version,
            });
        }
        Ok(Negotiated {
            capabilities: intersect(business, &platform.capabilities),
            version: platform.version,
        })
    }

    async fn profile(&self, url: &url::Url) -> Result<PlatformProfile, NegotiationError> {
        let key = url.to_string();
        {
            let mut cache = self.cache.lock().await;
            let now = Instant::now();
            cache.retain(|_, (until, _)| *until > now);
            if let Some((_, cached)) = cache.get(&key) {
                orchestrator_observability::incr("ucp_profile_cache_hit_total");
                return cached.clone();
            }
        }
        orchestrator_observability::incr("ucp_profile_cache_miss_total");
        let started = Instant::now();
        let fetched = self.fetcher.fetch(url).await;
        orchestrator_observability::observe_operation(
            "ucp_profile_fetch",
            match &fetched {
                Ok(_) => "success",
                Err(error) => error.kind(),
            },
            started.elapsed().as_secs_f64(),
        );
        let (result, ttl) = match fetched {
            Ok((body, max_age)) => (
                parse_platform_profile(&body),
                max_age.clamp(PROFILE_TTL_FLOOR_SECS, PROFILE_TTL_CAP_SECS),
            ),
            Err(error) => (Err(fetch_failure(url, error)), PROFILE_FAILURE_TTL_SECS),
        };
        let ttl = if result.is_ok() {
            ttl
        } else {
            PROFILE_FAILURE_TTL_SECS
        };
        let mut cache = self.cache.lock().await;
        if cache.len() >= PROFILE_CACHE_CAPACITY {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (until, _))| *until)
                .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            key,
            (Instant::now() + Duration::from_secs(ttl), result.clone()),
        );
        result
    }
}

/// The root capability a UCP REST path (relative to `/api/v1/ucp/`) operates
/// on. `None` for paths outside any capability (the payment handler registry).
fn rest_capability(path: &str) -> Option<&'static str> {
    let first = path.split('/').next().unwrap_or("");
    match first {
        "checkout-sessions" | "checkout" => Some("dev.ucp.shopping.checkout"),
        "carts" | "cart" => Some("dev.ucp.shopping.cart"),
        "orders" => Some("dev.ucp.shopping.order"),
        "catalog" if path == "catalog/search" => Some("dev.ucp.shopping.catalog.search"),
        "catalog" => Some("dev.ucp.shopping.catalog.lookup"),
        _ => None,
    }
}

/// The root capability a UCP MCP tool operates on.
pub fn tool_capability(tool: &str) -> Option<&'static str> {
    match tool {
        "search_catalog" => Some("dev.ucp.shopping.catalog.search"),
        "lookup_catalog" | "get_product" => Some("dev.ucp.shopping.catalog.lookup"),
        "get_order" => Some("dev.ucp.shopping.order"),
        tool if tool.ends_with("_checkout") => Some("dev.ucp.shopping.checkout"),
        tool if tool.ends_with("_cart") => Some("dev.ucp.shopping.cart"),
        _ => None,
    }
}

/// REST transport error for a failed negotiation: `{code, content}` with the
/// status the specification assigns to the code.
fn rest_error(error: &NegotiationError) -> Response {
    (
        error.status(),
        axum::Json(serde_json::json!({ "code": error.code(), "content": error.content() })),
    )
        .into_response()
}

/// Largest response body rewritten to drop non-negotiated capabilities.
const MAX_RESTRICTED_BODY: usize = 4 * 1024 * 1024;

/// Middleware for the UCP REST binding (`/api/v1/ucp/*`, the MCP endpoint
/// excepted, which negotiates per tool call). Unauthenticated requests pass
/// straight to the handler, which refuses them, so they never cause a fetch.
pub async fn negotiate_rest(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(negotiator) = state.ucp_negotiation.clone() else {
        return next.run(request).await;
    };
    let Some(path) = request.uri().path().strip_prefix("/api/v1/ucp/") else {
        return next.run(request).await;
    };
    if negotiator.mode() == NegotiationMode::Off || path == "mcp" {
        return next.run(request).await;
    }
    let capability = rest_capability(path);
    let (mut parts, body) = request.into_parts();
    if AuthContextExtractor::from_request_parts(&mut parts, &state)
        .await
        .is_err()
    {
        return next.run(Request::from_parts(parts, body)).await;
    }
    let header = match parts.headers.get("ucp-agent").map(|v| v.to_str()) {
        None => None,
        Some(Ok(value)) => Some(value.to_string()),
        Some(Err(_)) => Some(String::new()),
    };
    let negotiated = match negotiator
        .negotiate_header(header.as_deref(), &state.ucp_business_capabilities())
        .await
    {
        Ok(negotiated) => negotiated,
        Err(error) => return rest_error(&error),
    };
    let negotiated = match negotiator.admit(negotiated, capability) {
        Ok(negotiated) => negotiated,
        Err(incompatible) => return axum::Json(incompatible).into_response(),
    };
    let response = next.run(Request::from_parts(parts, body)).await;
    match negotiated {
        Some(negotiated) => rewrite_response(response, |body| negotiated.restrict(body)).await,
        // Negotiation is on but did not yield capabilities (a lenient
        // fallback): nothing negotiated the payment extension either.
        None => rewrite_response(response, withhold_payment_actions).await,
    }
}

async fn rewrite_response(response: Response, rewrite: impl FnOnce(&mut Value)) -> Response {
    let is_json = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if !is_json {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_RESTRICTED_BODY).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "response too large").into_response();
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    rewrite(&mut value);
    let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| bytes.to_vec());
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(bytes))
}

fn fetch_failure(url: &url::Url, error: FetchError) -> NegotiationError {
    match error {
        FetchError::InvalidUrl | FetchError::ProhibitedAddress => {
            NegotiationError::InvalidProfileUrl(format!("platform profile {url}: {error}"))
        }
        FetchError::TooLarge | FetchError::MediaType => {
            NegotiationError::ProfileMalformed(format!("platform profile {url}: {error}"))
        }
        FetchError::Unreachable | FetchError::Status(_) => NegotiationError::ProfileUnreachable(
            format!("Unable to fetch platform profile {url}: {error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type Document = Result<(Vec<u8>, u64), FetchError>;

    fn caps(entries: &[(&str, &str, &[&str])]) -> Capabilities {
        let mut capabilities = Capabilities::new();
        for (name, version, extends) in entries {
            capabilities
                .entry((*name).to_string())
                .or_default()
                .push(CapabilityEntry {
                    version: (*version).to_string(),
                    extends: extends.iter().map(|e| (*e).to_string()).collect(),
                });
        }
        capabilities
    }

    const V: &str = "2026-08-25";
    const CHECKOUT: &str = "dev.ucp.shopping.checkout";
    const CART: &str = "dev.ucp.shopping.cart";
    const DISCOUNT: &str = "dev.ucp.shopping.discount";
    const FULFILLMENT: &str = "dev.ucp.shopping.fulfillment";

    #[test]
    fn the_profile_member_is_read_from_an_rfc_8941_dictionary() {
        let url = "https://agent.example/profiles/shopping-agent.json";
        assert_eq!(
            profile_from_header(&format!("profile=\"{url}\"")).unwrap(),
            url
        );
        assert_eq!(
            profile_from_header(&format!("version=1, profile=\"{url}\";a=?1, x=(a b)")).unwrap(),
            url
        );
        assert_eq!(
            profile_from_header(&format!("profile=\"https://old\", profile=\"{url}\"")).unwrap(),
            url,
            "the last duplicate wins"
        );
        assert_eq!(
            profile_from_header(r#"profile="https://a.example/p\"q""#).unwrap(),
            "https://a.example/p\"q"
        );
    }

    #[test]
    fn malformed_ucp_agent_headers_are_invalid_profile_urls() {
        for header in [
            "",
            "profile=https://agent.example/p",
            "agent=\"https://agent.example/p\"",
            "profile=\"https://agent.example/p",
            "profile=\"https://agent.example/p\",",
            "Profile=\"https://agent.example/p\"",
            "profile=\"https://agent.example/p\" junk",
            "https://agent.example/p",
        ] {
            let error = profile_from_header(header).unwrap_err();
            assert_eq!(error.code(), "invalid_profile_url", "{header:?}");
            assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn intersection_keeps_shared_capabilities_at_the_highest_mutual_version() {
        let business = caps(&[
            (CHECKOUT, "2026-04-08", &[]),
            (CHECKOUT, V, &[]),
            (CART, V, &[]),
            ("dev.ucp.shopping.order", V, &[]),
        ]);
        let platform = caps(&[
            (CHECKOUT, "2026-04-08", &[]),
            (CHECKOUT, V, &[]),
            (CART, "2026-04-08", &[]),
            ("com.example.loyalty", V, &[]),
        ]);
        let negotiated = intersect(&business, &platform);
        assert_eq!(
            negotiated,
            BTreeMap::from([(CHECKOUT.to_string(), V.to_string())]),
            "cart has no mutual version; order and loyalty are one-sided"
        );
    }

    #[test]
    fn orphaned_extensions_are_pruned_transitively() {
        let business = caps(&[
            (CHECKOUT, V, &[]),
            (CART, V, &[]),
            (DISCOUNT, V, &[CHECKOUT, CART]),
            ("com.example.coupon_stack", V, &[DISCOUNT]),
            (FULFILLMENT, V, &[CHECKOUT]),
        ]);
        // The platform declares the extensions but no root capability they extend.
        let platform = caps(&[
            (CART, "2026-04-08", &[]),
            (DISCOUNT, V, &[CHECKOUT, CART]),
            ("com.example.coupon_stack", V, &[DISCOUNT]),
            (FULFILLMENT, V, &[CHECKOUT]),
        ]);
        assert!(intersect(&business, &platform).is_empty());

        // A multi-parent extension survives while any one parent does.
        let platform = caps(&[
            (CART, V, &[]),
            (DISCOUNT, V, &[CHECKOUT, CART]),
            (FULFILLMENT, V, &[CHECKOUT]),
        ]);
        let negotiated = intersect(&business, &platform);
        assert_eq!(
            negotiated.keys().cloned().collect::<Vec<_>>(),
            vec![CART.to_string(), DISCOUNT.to_string()]
        );
    }

    fn profile_document(version: &str, capabilities: Value) -> Vec<u8> {
        json!({
            "ucp": {
                "version": version,
                "services": {},
                "payment_handlers": {},
                "capabilities": capabilities,
            }
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn platform_profiles_must_have_the_required_registries() {
        let ok = parse_platform_profile(&profile_document(
            V,
            json!({ CHECKOUT: [{ "version": V, "spec": "https://ucp.dev", "schema": "https://ucp.dev" }],
                    DISCOUNT: [{ "version": V, "extends": [CHECKOUT, CART] }] }),
        ))
        .unwrap();
        assert_eq!(ok.version, V);
        assert_eq!(ok.capabilities[DISCOUNT][0].extends, vec![CHECKOUT, CART]);

        for (body, why) in [
            (b"not json".to_vec(), "not JSON"),
            (json!({}).to_string().into_bytes(), "no ucp"),
            (
                json!({ "ucp": { "version": "draft", "services": {}, "payment_handlers": {} } })
                    .to_string()
                    .into_bytes(),
                "bad version",
            ),
            (
                json!({ "ucp": { "version": V, "payment_handlers": {} } })
                    .to_string()
                    .into_bytes(),
                "no services",
            ),
            (
                json!({ "ucp": { "version": V, "services": {} } })
                    .to_string()
                    .into_bytes(),
                "no payment_handlers",
            ),
            (profile_document(V, json!([])), "capabilities not a map"),
            (
                profile_document(V, json!({ CHECKOUT: [{ "version": 1 }] })),
                "bad capability version",
            ),
            (
                profile_document(V, json!({ DISCOUNT: [{ "version": V, "extends": [] }] })),
                "empty extends",
            ),
        ] {
            let error = parse_platform_profile(&body).unwrap_err();
            assert_eq!(error.code(), "profile_malformed", "{why}");
            assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    /// Serves fixed documents by URL and counts fetches.
    struct Stub {
        documents: HashMap<String, Document>,
        fetches: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ProfileFetcher for Stub {
        async fn fetch(&self, url: &url::Url) -> Document {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            self.documents
                .get(url.as_str())
                .cloned()
                .unwrap_or(Err(FetchError::Status(404)))
        }
    }

    fn stub(documents: &[(&str, Document)]) -> Arc<Stub> {
        Arc::new(Stub {
            documents: documents
                .iter()
                .map(|(url, doc)| ((*url).to_string(), doc.clone()))
                .collect(),
            fetches: AtomicUsize::new(0),
        })
    }

    const GOOD: &str = "https://agent.example/profile.json";

    fn business() -> Capabilities {
        caps(&[(CHECKOUT, V, &[]), (FULFILLMENT, V, &[CHECKOUT])])
    }

    #[tokio::test]
    async fn strict_negotiation_reports_each_failure_with_its_code() {
        let fetcher = stub(&[
            (
                GOOD,
                Ok((
                    profile_document(V, json!({ CHECKOUT: [{ "version": V }] })),
                    60,
                )),
            ),
            (
                "https://agent.example/old.json",
                Ok((profile_document("2025-01-01", json!({})), 60)),
            ),
            ("https://agent.example/bad.json", Ok((b"{}".to_vec(), 60))),
            (
                "https://agent.example/down.json",
                Err(FetchError::Unreachable),
            ),
            (
                "https://agent.example/private.json",
                Err(FetchError::ProhibitedAddress),
            ),
        ]);
        let negotiator = UcpNegotiator::new(NegotiationMode::Strict, fetcher);
        let ok = negotiator
            .negotiate("rest", Some(GOOD), &business())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ok.version, V);
        assert_eq!(
            ok.capabilities,
            BTreeMap::from([(CHECKOUT.to_string(), V.to_string())])
        );

        for (profile, code, status) in [
            (None, "invalid_profile_url", 400),
            (
                Some("http://agent.example/profile.json"),
                "invalid_profile_url",
                400,
            ),
            (
                Some("https://agent.example/private.json"),
                "invalid_profile_url",
                400,
            ),
            (
                Some("https://agent.example/down.json"),
                "profile_unreachable",
                424,
            ),
            (
                Some("https://agent.example/missing.json"),
                "profile_unreachable",
                424,
            ),
            (
                Some("https://agent.example/bad.json"),
                "profile_malformed",
                422,
            ),
            (
                Some("https://agent.example/old.json"),
                "version_unsupported",
                422,
            ),
        ] {
            let error = negotiator
                .negotiate("rest", profile, &business())
                .await
                .unwrap_err();
            assert_eq!(error.code(), code, "{profile:?}");
            assert_eq!(error.status().as_u16(), status, "{profile:?}");
        }
    }

    #[tokio::test]
    async fn every_supported_version_is_accepted() {
        for version in orchestrator_core::UCP_SUPPORTED_VERSIONS {
            let fetcher = stub(&[(GOOD, Ok((profile_document(version, json!({})), 60)))]);
            let negotiator = UcpNegotiator::new(NegotiationMode::Strict, fetcher);
            let negotiated = negotiator
                .negotiate("rest", Some(GOOD), &business())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(negotiated.version, *version);
        }
    }

    #[tokio::test]
    async fn lenient_negotiation_never_refuses_and_off_never_fetches() {
        let fetcher = stub(&[(
            "https://agent.example/down.json",
            Err(FetchError::Unreachable),
        )]);
        let lenient = UcpNegotiator::new(NegotiationMode::Lenient, fetcher.clone());
        for profile in [
            None,
            Some("not a url"),
            Some("https://agent.example/down.json"),
        ] {
            assert_eq!(
                lenient.negotiate("mcp", profile, &business()).await,
                Ok(None)
            );
        }
        let off = UcpNegotiator::new(NegotiationMode::Off, fetcher.clone());
        let before = fetcher.fetches.load(Ordering::SeqCst);
        assert_eq!(
            off.negotiate("rest", Some(GOOD), &business()).await,
            Ok(None)
        );
        assert_eq!(fetcher.fetches.load(Ordering::SeqCst), before);
    }

    #[tokio::test]
    async fn profiles_and_failures_are_cached_per_url() {
        let fetcher = stub(&[
            (GOOD, Ok((profile_document(V, json!({})), 0))),
            (
                "https://agent.example/down.json",
                Err(FetchError::Unreachable),
            ),
        ]);
        let negotiator = UcpNegotiator::new(NegotiationMode::Strict, fetcher.clone());
        let hits = orchestrator_observability::get_count("ucp_profile_cache_hit_total");
        for _ in 0..3 {
            negotiator
                .negotiate("rest", Some(GOOD), &business())
                .await
                .unwrap();
            negotiator
                .negotiate("rest", Some("https://agent.example/down.json"), &business())
                .await
                .unwrap_err();
        }
        // `max-age=0` still gets the 60 s floor; the failure is held 15 s.
        assert_eq!(fetcher.fetches.load(Ordering::SeqCst), 2);
        assert!(orchestrator_observability::get_count("ucp_profile_cache_hit_total") >= hits + 4);
        let cache = negotiator.cache.lock().await;
        let now = Instant::now();
        let good = cache[GOOD].0 - now;
        assert!(good > Duration::from_secs(55) && good <= Duration::from_secs(60));
        let down = cache["https://agent.example/down.json"].0 - now;
        assert!(down <= Duration::from_secs(PROFILE_FAILURE_TTL_SECS));
    }

    #[tokio::test]
    async fn the_cache_is_bounded() {
        let documents: Vec<(String, Document)> = (0..PROFILE_CACHE_CAPACITY + 10)
            .map(|i| {
                (
                    format!("https://agent{i}.example/p.json"),
                    Ok((profile_document(V, json!({})), 600)),
                )
            })
            .collect();
        let fetcher = Arc::new(Stub {
            documents: documents.into_iter().collect(),
            fetches: AtomicUsize::new(0),
        });
        let negotiator = UcpNegotiator::new(NegotiationMode::Strict, fetcher);
        for i in 0..PROFILE_CACHE_CAPACITY + 10 {
            let url = format!("https://agent{i}.example/p.json");
            negotiator
                .negotiate("rest", Some(&url), &business())
                .await
                .unwrap();
        }
        assert_eq!(negotiator.cache.lock().await.len(), PROFILE_CACHE_CAPACITY);
    }

    #[test]
    fn restrict_keeps_only_negotiated_capabilities_at_their_versions() {
        let negotiated = Negotiated {
            version: V.to_string(),
            capabilities: BTreeMap::from([(CHECKOUT.to_string(), V.to_string())]),
        };
        let mut body = json!({ "ucp": { "version": V, "capabilities": {
            CHECKOUT: [{ "version": V }],
            FULFILLMENT: [{ "version": V }],
        }}, "id": "x" });
        negotiated.restrict(&mut body);
        assert_eq!(
            body["ucp"]["capabilities"],
            json!({ CHECKOUT: [{ "version": V }] })
        );
        assert_eq!(body["id"], "x");
    }

    #[test]
    fn modes_parse_case_insensitively_and_default_to_off() {
        assert_eq!(NegotiationMode::default(), NegotiationMode::Off);
        assert_eq!(
            NegotiationMode::parse("STRICT").unwrap(),
            NegotiationMode::Strict
        );
        assert_eq!(
            NegotiationMode::parse(" lenient ").unwrap(),
            NegotiationMode::Lenient
        );
        assert_eq!(NegotiationMode::parse("").unwrap(), NegotiationMode::Off);
        assert!(NegotiationMode::parse("on").is_err());
    }
}
