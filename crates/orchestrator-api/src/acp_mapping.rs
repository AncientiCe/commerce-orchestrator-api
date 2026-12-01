//! ACP (Agentic Commerce Protocol) mapping shared by the HTTP bindings: version
//! negotiation, identifiers, cart commands, delegate payment and discovery. The
//! `2026-04-17` checkout session and cart bodies are built and validated in the
//! HTTP crate against the vendored ACP JSON Schemas.

use orchestrator_core::contract::{
    CancelCartPayload, CartCommand, CartId, GetCartPayload, StartCheckoutPayload,
};
use provider_contracts::DelegatedPayment;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use uuid::Uuid;

pub const ACP_API_VERSION: &str = "2026-04-17";
pub const ACP_SUPPORTED_VERSIONS: &[&str] = &[ACP_API_VERSION];

pub fn negotiate_acp_version(requested: Option<&str>) -> Result<&'static str, AcpVersionError> {
    match requested.map(str::trim).filter(|v| !v.is_empty()) {
        None => Err(AcpVersionError::Missing),
        Some(v) if ACP_SUPPORTED_VERSIONS.contains(&v) => Ok(ACP_API_VERSION),
        Some(v) => Err(AcpVersionError::Unsupported(v.to_string())),
    }
}

#[derive(Debug, Clone)]
pub enum AcpVersionError {
    Missing,
    Unsupported(String),
}

impl AcpVersionError {
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Missing => serde_json::json!({
                "type": "invalid_request",
                "code": "missing_api_version",
                "message": "API-Version header is required",
                "supported_versions": ACP_SUPPORTED_VERSIONS,
            }),
            Self::Unsupported(v) => serde_json::json!({
                "type": "invalid_request",
                "code": "unsupported_api_version",
                "message": format!("API version '{v}' is not supported"),
                "supported_versions": ACP_SUPPORTED_VERSIONS,
            }),
        }
    }

    pub fn message(&self) -> String {
        self.to_json()
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("ACP version error")
            .to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpDelegatePaymentRequest {
    pub tenant_id: String,
    pub payment_method: AcpDelegatedPaymentMethod,
    #[serde(default)]
    pub risk_signals: Vec<serde_json::Value>,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpDelegatedPaymentMethod {
    #[serde(default, rename = "type")]
    pub method_type: Option<String>,
    pub token: String,
    #[serde(default)]
    pub amount_minor: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpDelegatePaymentResponse {
    pub id: String,
    pub status: String,
    pub token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub api_version: String,
}

pub fn cart_id_to_acp_session_id(cart_id: CartId) -> String {
    format!("cs_{}", cart_id.0)
}

pub fn parse_acp_session_id(id: &str) -> Result<CartId, String> {
    let raw = id.strip_prefix("cs_").unwrap_or(id);
    Uuid::from_str(raw)
        .map(CartId)
        .map_err(|e| format!("invalid checkout session id: {e}"))
}

/// ACP Cart Capability (added `2026-04-17`): pre-checkout basket state decoupled from the
/// checkout session, with estimated pricing. Reuses the checkout-session cart plumbing since
/// both are backed by the same orchestrator-native `CartProjection`.
pub const ACP_CART_ID_PREFIX: &str = "cart_";

pub fn cart_id_to_acp_cart_id(cart_id: CartId) -> String {
    format!("{ACP_CART_ID_PREFIX}{}", cart_id.0)
}

pub fn parse_acp_cart_id(id: &str) -> Result<CartId, String> {
    let raw = id.strip_prefix(ACP_CART_ID_PREFIX).unwrap_or(id);
    Uuid::from_str(raw)
        .map(CartId)
        .map_err(|e| format!("invalid cart id: {e}"))
}

pub fn get_cart_command(cart_id: CartId) -> CartCommand {
    CartCommand::GetCart(GetCartPayload { cart_id })
}

pub fn cancel_cart_command(cart_id: CartId) -> CartCommand {
    CartCommand::CancelCart(CancelCartPayload { cart_id })
}

pub fn start_checkout_command(cart_id: CartId, cart_version: u64) -> CartCommand {
    CartCommand::StartCheckout(StartCheckoutPayload {
        cart_id,
        cart_version,
    })
}

/// ACP discovery document (`GET /.well-known/acp.json`, added `2026-04-17`): advertises the
/// seller's protocol version, REST base URL, transports, and supported services/extensions.
/// See `rfcs/rfc.discovery.md` in the ACP spec repo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpDiscoveryProtocol {
    pub name: String,
    pub version: String,
    pub supported_versions: Vec<String>,
    pub documentation_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpDiscoveryExtension {
    pub name: String,
    pub spec: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpDiscoveryCapabilities {
    pub services: Vec<String>,
    pub extensions: Vec<AcpDiscoveryExtension>,
    /// Interventions the seller can run, e.g. `3ds`. Omitted when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intervention_types: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpDiscoveryDocument {
    pub protocol: AcpDiscoveryProtocol,
    pub api_base_url: String,
    pub transports: Vec<String>,
    pub capabilities: AcpDiscoveryCapabilities,
}

/// `payment_delegation` reflects whether a PSP delegation adapter is wired in;
/// the service is only advertised when the endpoint can actually do something.
pub fn build_acp_discovery_document(
    base_url: &str,
    payment_delegation: bool,
) -> AcpDiscoveryDocument {
    let base = base_url.trim_end_matches('/');
    let mut services = vec!["checkout".to_string(), "carts".to_string()];
    if payment_delegation {
        services.push("delegate_payment".to_string());
    }
    AcpDiscoveryDocument {
        protocol: AcpDiscoveryProtocol {
            name: "acp".to_string(),
            version: ACP_API_VERSION.to_string(),
            supported_versions: ACP_SUPPORTED_VERSIONS
                .iter()
                .map(|v| v.to_string())
                .collect(),
            documentation_url:
                "https://github.com/agentic-commerce-protocol/agentic-commerce-protocol".to_string(),
        },
        api_base_url: format!("{base}/api/v1/acp"),
        transports: vec!["rest".to_string()],
        capabilities: AcpDiscoveryCapabilities {
            services,
            extensions: vec![],
            intervention_types: vec![],
        },
    }
}

impl AcpDiscoveryDocument {
    /// Advertise the `3ds` intervention, for a payment provider that can run
    /// 3DS2 step-up and so honour delegate authentication results.
    pub fn with_three_ds(mut self, supported: bool) -> Self {
        if supported
            && !self
                .capabilities
                .intervention_types
                .iter()
                .any(|t| t == "3ds")
        {
            self.capabilities.intervention_types.push("3ds".to_string());
        }
        self
    }
}

/// Map the PSP's delegated credential onto the ACP response shape. The token is
/// the PSP's, never the caller's own — echoing that back would delegate nothing.
pub fn delegate_payment_response(delegated: &DelegatedPayment) -> AcpDelegatePaymentResponse {
    AcpDelegatePaymentResponse {
        id: delegated.id.clone(),
        status: delegated.status.clone(),
        token: delegated.token.clone(),
        expires_at: delegated.expires_at.clone(),
        api_version: ACP_API_VERSION.to_string(),
    }
}
