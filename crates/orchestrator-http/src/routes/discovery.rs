//! UCP-style discovery endpoint: GET /.well-known/ucp returns capability manifest and REST base URL.

use axum::{
    extract::{Query, State},
    http::header,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;

use crate::state::AppState;

/// UCP requires profiles to be publicly cacheable for at least 60 seconds;
/// five minutes keeps key rotation and capability changes prompt.
const PROFILE_CACHE_CONTROL: [(header::HeaderName, &str); 1] =
    [(header::CACHE_CONTROL, "public, max-age=300")];
use orchestrator_api::{
    build_acp_discovery_document, build_well_known_manifest_with_version, AdvertisedCapabilities,
};

/// GET /.well-known/ucp — returns JSON manifest with version, services, capabilities, and rest_endpoint.
/// No auth required; used by agents and clients for capability discovery.
pub async fn well_known_ucp(
    State(state): State<AppState>,
    Query(params): Query<DiscoveryQuery>,
) -> impl IntoResponse {
    let advertised = AdvertisedCapabilities {
        signing_keys: state
            .signing
            .as_ref()
            .map(|keyring| keyring.public_jwks())
            .unwrap_or_default(),
        identity_linking: state.facade.supports_identity_linking(),
        embedded_checkout: state.embedded_checkout().is_some(),
        payment_handlers: state.payment_handlers.clone(),
    };
    let manifest = build_well_known_manifest_with_version(
        &state.discovery_base_url,
        params.ucp_version.as_deref(),
        &advertised,
    );
    let selected = manifest.ucp.version.replace('-', "_");
    orchestrator_observability::incr(&format!(
        "ucp_discovery_version_selected_{}_total",
        selected
    ));
    if params
        .ucp_version
        .as_deref()
        .is_some_and(|v| v != manifest.ucp.version)
    {
        orchestrator_observability::incr("ucp_discovery_version_fallback_total");
    }
    (PROFILE_CACHE_CONTROL, Json(manifest))
}

/// GET /.well-known/acp.json — ACP discovery document (protocol version, REST base URL,
/// transports, and supported services/extensions). No auth required.
/// Shared with the A2A Agent Card, which UCP and A2A both require to be cacheable.
pub(crate) const DISCOVERY_CACHE_CONTROL: [(header::HeaderName, &str); 1] = PROFILE_CACHE_CONTROL;

pub async fn well_known_acp(State(state): State<AppState>) -> impl IntoResponse {
    let mut document = build_acp_discovery_document(
        &state.discovery_base_url,
        state.facade.supports_payment_delegation(),
    );
    // This crate serves ACP's MCP binding (`/api/v1/acp/mcp`) on every deployment.
    document
        .transports
        .push(super::acp_mcp::ACP_MCP_TRANSPORT.to_string());
    orchestrator_observability::incr("acp_discovery_document_total");
    (PROFILE_CACHE_CONTROL, Json(document))
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/.well-known/ucp", axum::routing::get(well_known_ucp))
        .route("/.well-known/acp.json", axum::routing::get(well_known_acp))
        .route(
            "/.well-known/agent-card.json",
            axum::routing::get(super::a2a::agent_card),
        )
}

#[derive(Debug, Deserialize)]
pub struct DiscoveryQuery {
    pub ucp_version: Option<String>,
}
