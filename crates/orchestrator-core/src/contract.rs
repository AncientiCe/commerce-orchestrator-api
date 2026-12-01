//! Cart and transaction request/response contracts.

use crate::fulfillment::{FulfillmentDestination, FulfillmentMethodType, FulfillmentState};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Cart command kinds for the full AI journey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CartCommand {
    CreateCart(CreateCartPayload),
    AddItem(AddItemPayload),
    UpdateItemQty(UpdateItemQtyPayload),
    RemoveItem(RemoveItemPayload),
    ApplyAdjustment(ApplyAdjustmentPayload),
    GetCart(GetCartPayload),
    StartCheckout(StartCheckoutPayload),
    CancelCart(CancelCartPayload),
    SetFulfillmentSelection(Box<SetFulfillmentSelectionPayload>),
}

impl CartCommand {
    /// Attach the caller's authenticated tenant to a cart creation.
    ///
    /// Tenancy comes from the transport's auth context, never from the request
    /// body, so protocol shims call this instead of trusting a wire field.
    pub fn with_tenant(mut self, tenant_id: &str) -> Self {
        if let CartCommand::CreateCart(payload) = &mut self {
            payload.tenant_id = Some(tenant_id.to_string());
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCartPayload {
    pub merchant_id: String,
    pub currency: String,
    /// Owning tenant, taken from the caller's authenticated context rather than
    /// from the wire, so that policy checks during repricing know whose cart this is.
    #[serde(default)]
    pub tenant_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddItemPayload {
    pub item_id: String,
    pub quantity: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateItemQtyPayload {
    pub line_id: String,
    pub quantity: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveItemPayload {
    pub line_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyAdjustmentPayload {
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetCartPayload {
    pub cart_id: CartId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartCheckoutPayload {
    pub cart_id: CartId,
    pub cart_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelCartPayload {
    pub cart_id: CartId,
}

/// Select a shipping/pickup destination and (optionally) a quoted fulfillment option for a set
/// of line items. Part of the UCP fulfillment extension (`dev.ucp.shopping.fulfillment`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetFulfillmentSelectionPayload {
    pub method_type: FulfillmentMethodType,
    /// Line items this selection covers; empty means all current cart lines.
    #[serde(default)]
    pub line_item_ids: Vec<String>,
    pub destination: FulfillmentDestination,
    /// Option id to select immediately; `None` returns quotes without selecting one.
    #[serde(default)]
    pub selected_option_id: Option<String>,
}

/// Cart/checkout identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CartId(pub Uuid);

impl CartId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for CartId {
    fn default() -> Self {
        Self::new()
    }
}

/// Checkout request: merchant context, cart id/version, customer/location, payment, idempotency.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckoutRequest {
    pub tenant_id: String,
    pub merchant_id: String,
    pub cart_id: CartId,
    pub cart_version: u64,
    pub currency: String,
    pub customer: Option<CustomerHint>,
    pub location: Option<LocationHint>,
    pub payment_intent: PaymentIntent,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomerHint {
    pub email: Option<String>,
    pub full_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocationHint {
    pub country_code: Option<String>,
    pub region: Option<String>,
    pub postal_code: Option<String>,
    #[serde(default)]
    pub intent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentIntent {
    pub amount_minor: i64,
    pub token_or_reference: String,
    pub ap2_consent_proof: Option<String>,
    pub payment_handler_id: Option<String>,
    #[serde(default)]
    pub payment_method_type: Option<PaymentMethodType>,
    #[serde(default)]
    pub mpp_method: Option<String>,
    #[serde(default)]
    pub mpp_intent: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentMethodType {
    Ap2,
    Mpp,
}

/// Cart projection returned from GetCart / after mutations: lines, totals, tax/geo flags.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CartProjection {
    pub cart_id: CartId,
    pub version: u64,
    pub currency: String,
    /// Merchant the cart was created for; needed by providers on every reprice.
    #[serde(default)]
    pub merchant_id: String,
    /// Owning tenant, when the cart was created by an authenticated caller.
    #[serde(default)]
    pub tenant_id: Option<String>,
    pub lines: Vec<CartLineProjection>,
    pub subtotal_minor: i64,
    pub tax_minor: i64,
    pub total_minor: i64,
    pub geo_ok: bool,
    pub status: CartStatus,
    /// UCP fulfillment extension state (shipping/pickup methods, destinations, options).
    #[serde(default)]
    pub fulfillment: Option<FulfillmentState>,
    /// Amount of the currently selected fulfillment option, included in `total_minor`.
    #[serde(default)]
    pub fulfillment_minor: i64,
    /// Adjustment codes the buyer has applied, re-evaluated on every reprice.
    #[serde(default)]
    pub adjustment_codes: Vec<String>,
    /// Discounts the pricing provider granted for those codes.
    #[serde(default)]
    pub discounts: Vec<crate::discount::AppliedDiscount>,
    /// Total discount deducted from `total_minor`, in minor units.
    #[serde(default)]
    pub discount_minor: i64,
    /// The order a completed checkout of this cart placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
}

impl CartProjection {
    /// Where this cart is being fulfilled, if it has a selected destination.
    ///
    /// This is the only location a cart knows about, and it is what geo policy has
    /// to judge on a reprice: there is no checkout request to borrow a location from
    /// until the buyer actually checks out. A pickup location counts too — a retail
    /// destination without an address simply yields nothing to check.
    pub fn location_hint(&self) -> Option<LocationHint> {
        let state = self.fulfillment.as_ref()?;
        state.methods.iter().find_map(|method| {
            let selected = method.selected_destination_id.as_deref();
            let destination = method
                .destinations
                .iter()
                .find(|d| Some(d.id()) == selected)
                .or_else(|| method.destinations.first())?;
            let address = match destination {
                crate::fulfillment::FulfillmentDestination::Shipping { address, .. } => {
                    Some(address)
                }
                crate::fulfillment::FulfillmentDestination::Retail { address, .. } => {
                    address.as_ref()
                }
            }?;
            if address.address_country.is_none()
                && address.address_region.is_none()
                && address.postal_code.is_none()
            {
                return None;
            }
            Some(LocationHint {
                country_code: address.address_country.clone(),
                region: address.address_region.clone(),
                postal_code: address.postal_code.clone(),
                intent: None,
            })
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CartLineProjection {
    pub line_id: String,
    pub item_id: String,
    pub title: String,
    pub quantity: u32,
    pub unit_price_minor: i64,
    pub total_minor: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CartStatus {
    Draft,
    CheckoutReady,
    Cancelled,
    /// Paid: the checkout placed an order. Final, like `Cancelled`.
    Completed,
}

/// Transaction terminal output after checkout execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionResult {
    pub transaction_id: String,
    pub status: TransactionStatus,
    pub totals_breakdown: TotalsBreakdown,
    pub payment_reference: Option<String>,
    pub receipt_payload: Option<String>,
    pub correlation_id: Uuid,
    pub audit_trail_id: Option<String>,
    pub payment_state: PaymentState,
    pub order_id: Option<String>,
    /// Present while `status` is [`TransactionStatus::AuthenticationRequired`]:
    /// the 3DS2 step-up the buyer must finish before the payment can be authorized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authentication: Option<Box<PaymentAuthentication>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum TransactionStatus {
    Completed,
    Rejected,
    AuthFailed,
    CommitFailed,
    TimedOut,
    /// Paused, not terminal: the payment provider asked for 3DS2 authentication
    /// and the checkout resumes once the result arrives.
    AuthenticationRequired,
}

/// A 3DS2 step-up the payment provider requires before it will authorize.
///
/// The URLs are the provider's own hosted surfaces (an invisible device data
/// collection page and the buyer-facing challenge page). Raw EMV 3DS payloads
/// (CReq/CRes, AReq/ARes) stay between the provider and the buyer's browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentAuthentication {
    /// Provider id for this authentication, used to fetch or submit its result.
    pub authentication_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_data_collection_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenge_url: Option<String>,
    /// Acquirer data an agent's authentication provider needs (ACP `authentication_metadata`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquirer_details: Option<AcquirerDetails>,
    /// Card network directory server: `visa`, `mastercard` or `american_express`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory_server: Option<String>,
    /// Set by the orchestrator, not the provider: the protocol-level payment
    /// instrument the token came from, which UCP actions point back at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_instrument_id: Option<String>,
    /// Set by the orchestrator, not the provider: the checkout's payment handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_handler_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquirerDetails {
    pub acquirer_bin: String,
    pub acquirer_country: String,
    pub acquirer_merchant_id: String,
    pub merchant_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requestor_id: Option<String>,
}

/// Outcome of a 3DS2 authentication, in ACP's vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthenticationOutcome {
    Authenticated,
    AttemptAcknowledged,
    Informational,
    Denied,
    Rejected,
    Abandoned,
    Canceled,
    NotSupported,
    ProcessingError,
    InternalError,
}

impl AuthenticationOutcome {
    /// Only a fully authenticated or an attempt-acknowledged result lets the
    /// payment proceed; everything else fails closed.
    pub fn permits_authorization(self) -> bool {
        matches!(self, Self::Authenticated | Self::AttemptAcknowledged)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Authenticated => "authenticated",
            Self::AttemptAcknowledged => "attempt_acknowledged",
            Self::Informational => "informational",
            Self::Denied => "denied",
            Self::Rejected => "rejected",
            Self::Abandoned => "abandoned",
            Self::Canceled => "canceled",
            Self::NotSupported => "not_supported",
            Self::ProcessingError => "processing_error",
            Self::InternalError => "internal_error",
        }
    }
}

/// Result of a 3DS2 authentication, handed to the provider to authorize with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthenticationResult {
    pub outcome: AuthenticationOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub electronic_commerce_indicator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub three_ds_cryptogram: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PaymentState {
    Authorized,
    Captured,
    Voided,
    RefundPending,
    Refunded,
    Reconciled,
    Failed,
    /// Nothing authorized yet: waiting on 3DS2 authentication.
    AuthenticationPending,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentLifecycleRequest {
    pub tenant_id: String,
    pub merchant_id: String,
    pub transaction_id: String,
    pub amount_minor: i64,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRecord {
    pub order_id: String,
    pub tenant_id: String,
    pub transaction_id: String,
    pub checkout_id: CartId,
    pub status: OrderStatus,
    #[serde(default = "default_order_currency")]
    pub currency: String,
    #[serde(default)]
    pub permalink_url: String,
    #[serde(default)]
    pub line_items: Vec<CartLineProjection>,
    #[serde(default)]
    pub totals: TotalsBreakdown,
    pub events: Vec<OrderEvent>,
    pub adjustments: Vec<OrderAdjustment>,
    pub created_at: jiff::Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum OrderStatus {
    Created,
    FulfillmentPending,
    Fulfilled,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderEvent {
    pub id: String,
    pub event_type: String,
    pub description: String,
    pub occurred_at: jiff::Timestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderAdjustment {
    pub id: String,
    pub adjustment_type: String,
    pub amount_minor: i64,
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TotalsBreakdown {
    pub subtotal_minor: i64,
    pub tax_minor: i64,
    pub discount_minor: i64,
    #[serde(default)]
    pub fulfillment_minor: i64,
    pub total_minor: i64,
}

fn default_order_currency() -> String {
    "USD".to_string()
}
