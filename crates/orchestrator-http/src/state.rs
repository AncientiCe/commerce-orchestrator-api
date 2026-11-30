//! Application state for the HTTP server.

use orchestrator_api::{AuthnResolver, OrchestratorFacade, SigningKeyring, VerifyingKeyring};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Shared state for all request handlers.
#[derive(Clone)]
pub struct AppState {
    pub facade: OrchestratorFacade,
    pub web_bot_auth: Option<Arc<crate::web_bot_auth::WebBotAuth>>,
    pub authn: Option<Arc<dyn AuthnResolver>>,
    /// When true, allow unauthenticated dev context when authn is None. When false (production), require authn and reject missing/invalid tokens.
    pub allow_dev_auth: bool,
    /// Set to true when shutdown signal received; readiness returns 503 when true.
    pub shutdown_flag: Arc<AtomicBool>,
    /// Base URL for this service (used in /.well-known/ucp discovery manifest). Defaults to http://127.0.0.1:port from bind.
    pub discovery_base_url: String,
    /// UCP signing material. `None` means this deployment does not sign or verify
    /// UCP messages, and discovery says so instead of advertising a key it lacks.
    pub signing: Option<SigningKeyring>,
    /// Public keys of agents whose signatures we require and verify. `None` means
    /// inbound signatures are not required.
    pub inbound_keys: Option<VerifyingKeyring>,
    /// Merchant-hosted page that completes an embedded checkout. `None` means the
    /// UCP embedded transport is neither advertised nor served.
    pub embedded_checkout_url: Option<String>,
    /// UCP payment handler registry published in discovery, keyed by the
    /// handler's reverse-DNS name. The handlers belong to the operator's payment
    /// providers, so they are configured rather than invented here.
    pub payment_handlers: serde_json::Map<String, serde_json::Value>,
    /// MPP `Payment` challenges on checkout. `None` means MPP checkouts are not
    /// challenged and their `token_or_reference` goes to the provider as sent.
    pub mpp: Option<crate::mpp::MppSettings>,
    /// Merchant for UCP carts and checkouts whose body names none
    /// (`UCP_DEFAULT_MERCHANT_ID`). UCP has no merchant field; a body
    /// `merchant_id` still wins.
    pub default_merchant_id: Option<String>,
    /// Currency UCP catalog prices are given in when the request's
    /// `context.currency` is absent (`UCP_CATALOG_CURRENCY`).
    pub catalog_currency: Option<String>,
    /// UCP platform profile negotiation (`UCP_PROFILE_NEGOTIATION`), shared by
    /// the REST and MCP bindings. `None` behaves like mode `off`.
    pub ucp_negotiation: Option<Arc<crate::ucp_negotiation::UcpNegotiator>>,
    /// Replies to recent UCP A2A messages, so a retried `messageId` is
    /// answered again instead of applied twice.
    pub(crate) a2a_replay: Arc<crate::routes::ReplayCache>,
    /// Browser origins allowed to call the MCP endpoints
    /// (`MCP_ALLOWED_ORIGINS`). Requests without an `Origin` header are not
    /// affected.
    pub mcp_allowed_origins: crate::mcp_transport::AllowedOrigins,
}

impl AppState {
    pub fn with_web_bot_auth(mut self, auth: Arc<crate::web_bot_auth::WebBotAuth>) -> Self {
        self.web_bot_auth = Some(auth);
        self
    }

    pub fn new(facade: OrchestratorFacade) -> Self {
        Self {
            facade,
            web_bot_auth: None,
            authn: None,
            allow_dev_auth: true,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            discovery_base_url: "http://127.0.0.1:8080".to_string(),
            signing: None,
            inbound_keys: None,
            embedded_checkout_url: None,
            payment_handlers: serde_json::Map::new(),
            mpp: None,
            default_merchant_id: None,
            catalog_currency: None,
            ucp_negotiation: None,
            a2a_replay: Arc::default(),
            mcp_allowed_origins: crate::mcp_transport::AllowedOrigins::default(),
        }
    }

    /// Merchant used for UCP carts and checkouts that name none.
    pub fn with_default_merchant_id(mut self, merchant_id: String) -> Self {
        self.default_merchant_id = Some(merchant_id);
        self
    }

    /// Browser origins allowed to call the MCP endpoints.
    pub fn with_mcp_allowed_origins(
        mut self,
        origins: crate::mcp_transport::AllowedOrigins,
    ) -> Self {
        self.mcp_allowed_origins = origins;
        self
    }

    /// Currency for UCP catalog prices when the request carries none.
    pub fn with_catalog_currency(mut self, currency: String) -> Self {
        self.catalog_currency = Some(currency);
        self
    }

    /// Negotiate UCP requests against the platform's profile.
    pub fn with_ucp_negotiation(
        mut self,
        negotiator: Arc<crate::ucp_negotiation::UcpNegotiator>,
    ) -> Self {
        self.ucp_negotiation = Some(negotiator);
        self
    }

    /// What this deployment can do, as discovery advertises it.
    pub fn advertised_capabilities(&self) -> orchestrator_api::AdvertisedCapabilities {
        orchestrator_api::AdvertisedCapabilities {
            signing_keys: self
                .signing
                .as_ref()
                .map(|keyring| keyring.public_jwks())
                .unwrap_or_default(),
            identity_linking: self.facade.supports_identity_linking(),
            embedded_checkout: self.embedded_checkout().is_some(),
            payment_handlers: self.payment_handlers.clone(),
            payment_authentication: self.facade.supports_payment_authentication(),
        }
    }

    /// The capability registry of the current business profile, the business
    /// side of UCP negotiation.
    pub fn ucp_business_capabilities(&self) -> crate::ucp_negotiation::Capabilities {
        let profile = orchestrator_api::build_well_known_manifest(
            &self.discovery_base_url,
            &self.advertised_capabilities(),
        );
        profile
            .ucp
            .capabilities
            .unwrap_or_default()
            .into_iter()
            .map(|(name, entries)| {
                let entries = entries
                    .into_iter()
                    .map(|entry| crate::ucp_negotiation::CapabilityEntry {
                        version: entry.version,
                        extends: entry.extends.unwrap_or_default(),
                    })
                    .collect();
                (name, entries)
            })
            .collect()
    }

    /// Attach UCP signing material so responses are signed with the active key.
    pub fn with_signing(mut self, signing: SigningKeyring) -> Self {
        self.signing = Some(signing);
        self
    }

    /// Require and verify inbound agent signatures against these public keys.
    pub fn with_inbound_verification(mut self, keys: VerifyingKeyring) -> Self {
        self.inbound_keys = Some(keys);
        self
    }

    /// Challenge MPP checkouts with the `Payment` HTTP authentication scheme.
    pub fn with_mpp(mut self, settings: crate::mpp::MppSettings) -> Self {
        self.mpp = Some(settings);
        self
    }

    /// Point embedded checkout handoff links at the merchant's hosted checkout page.
    pub fn with_embedded_checkout_url(mut self, url: String) -> Self {
        self.embedded_checkout_url = Some(url);
        self
    }

    /// Publish this payment handler registry (a JSON object) in discovery.
    /// Anything other than an object publishes an empty registry.
    pub fn with_payment_handlers(mut self, handlers: serde_json::Value) -> Self {
        self.payment_handlers = match handlers {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        self
    }

    /// Both halves an embedded handoff link needs: somewhere to go and a key to sign with.
    pub fn embedded_checkout(&self) -> Option<(&str, &SigningKeyring)> {
        Some((
            self.embedded_checkout_url.as_deref()?,
            self.signing.as_ref()?,
        ))
    }

    /// Set the base URL used in the discovery manifest (/.well-known/ucp). Call when deploying behind a known public URL.
    pub fn with_discovery_base_url(mut self, url: String) -> Self {
        self.discovery_base_url = url;
        self
    }

    /// Returns true if the server is shutting down (readiness should fail).
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown_flag.load(Ordering::SeqCst)
    }

    pub fn with_authn(mut self, authn: Arc<dyn AuthnResolver>) -> Self {
        self.authn = Some(authn);
        self
    }

    /// Set production mode: require auth resolver; no dev fallback.
    pub fn production_mode(mut self, production: bool) -> Self {
        self.allow_dev_auth = !production;
        self
    }
}
