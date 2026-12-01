//! Keeps `docs/providers/openapi.yaml` honest.
//!
//! The spec documents the downstream APIs the orchestrator calls. These tests
//! drive every adapter against a mock server that answers with the spec's own
//! response examples, then check what the adapters actually sent:
//!
//! - every request the adapters make hits an operation the spec documents,
//! - every request body validates against that operation's request schema
//!   (request schemas forbid unknown fields, so a new wire field fails here),
//! - every header the spec marks required was sent,
//! - every response example validates against its own schema and is accepted
//!   by the adapter,
//! - every operation in the spec is exercised by some adapter call.

use std::collections::{BTreeMap, BTreeSet};

use integration_adapters::{
    CatalogHttpAdapter, ClientConfig, FulfillmentHttpAdapter, GeoHttpAdapter,
    IdentityLinkHttpAdapter, PaymentDelegationHttpAdapter, PaymentHttpAdapter, PricingHttpAdapter,
    ReceiptHttpAdapter, TaxHttpAdapter,
};
use orchestrator_core::contract::{
    AuthenticationOutcome, AuthenticationResult, CartId, CartLineProjection, CartProjection,
    CartStatus, CheckoutRequest, CustomerHint, LocationHint, PaymentIntent,
    PaymentLifecycleRequest, PaymentMethodType, PaymentState, TotalsBreakdown, TransactionResult,
    TransactionStatus,
};
use orchestrator_core::discount::AppliedDiscount;
use orchestrator_core::fulfillment::{
    FulfillmentDestination, FulfillmentGroup, FulfillmentMethod, FulfillmentMethodType,
    FulfillmentOption, FulfillmentState, PostalAddress,
};
use provider_contracts::{
    AuthenticationStatus, CatalogProvider, FulfillmentProvider, FulfillmentQuoteRequest,
    GeoProvider, IdentityLinkProvider, IdentityLinkRequest, PaymentDelegationProvider,
    PaymentDelegationRequest, PaymentProvider, PricingProvider, ReceiptProvider, TaxProvider,
};
use serde_json::Value;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HTTP_METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

/// The parsed spec, plus lookups over its operations.
struct Spec {
    doc: Value,
}

/// One documented operation: `(method, path template)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct OperationKey {
    method: String,
    template: String,
}

impl Spec {
    fn load() -> Self {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/providers/openapi.yaml"
        );
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read provider spec at {path}: {e}"));
        let doc: Value = serde_norway::from_str(&text).expect("provider spec is valid YAML");
        Self { doc }
    }

    fn operations(&self) -> Vec<OperationKey> {
        let paths = self.doc["paths"].as_object().expect("spec has paths");
        let mut keys = Vec::new();
        for (template, item) in paths {
            for m in HTTP_METHODS {
                if item.get(m).is_some() {
                    keys.push(OperationKey {
                        method: m.to_string(),
                        template: template.clone(),
                    });
                }
            }
        }
        keys
    }

    fn operation(&self, key: &OperationKey) -> &Value {
        &self.doc["paths"][&key.template][&key.method]
    }

    /// The documented operation that an actual request lands on.
    fn find(&self, method: &str, path: &str) -> Option<OperationKey> {
        self.operations().into_iter().find(|key| {
            key.method.eq_ignore_ascii_case(method) && template_matches(&key.template, path)
        })
    }

    fn json_media<'a>(node: &'a Value, what: &str) -> &'a Value {
        node.get("content")
            .and_then(|c| c.get("application/json"))
            .unwrap_or_else(|| panic!("{what} has no application/json content"))
    }

    fn ok_response(&self, key: &OperationKey) -> &Value {
        let op = self.operation(key);
        let response = self.deref(&op["responses"]["200"]);
        assert!(
            response.is_object(),
            "{key:?} documents no 200 response in the provider spec"
        );
        Self::json_media(response, &format!("{key:?} 200 response"))
    }

    /// Validates `instance` against a schema node of this document, resolving
    /// `#/components/...` references against the whole spec.
    fn validate(&self, schema: &Value, instance: &Value, what: &str) {
        let mut root = self.doc.clone();
        let root_obj = root.as_object_mut().expect("spec root is an object");
        root_obj.insert(
            "$schema".to_string(),
            Value::String("https://json-schema.org/draft/2020-12/schema".to_string()),
        );
        root_obj.insert("allOf".to_string(), Value::Array(vec![schema.clone()]));
        let validator = jsonschema::validator_for(&root)
            .unwrap_or_else(|e| panic!("{what}: schema does not compile: {e}"));
        let errors: Vec<String> = validator
            .iter_errors(instance)
            .map(|e| format!("{} at {}", e, e.instance_path()))
            .collect();
        assert!(
            errors.is_empty(),
            "{what} does not match the provider spec:\n  {}\ninstance: {}",
            errors.join("\n  "),
            serde_json::to_string_pretty(instance).unwrap()
        );
    }

    /// Header names the spec marks as required for this operation.
    fn required_headers(&self, key: &OperationKey) -> Vec<String> {
        let mut names = Vec::new();
        let params = self.operation(key)["parameters"].as_array().cloned();
        for param in params.unwrap_or_default() {
            let param = self.deref(&param);
            if param["in"] == "header" && param["required"] == true {
                names.push(param["name"].as_str().unwrap().to_string());
            }
        }
        names
    }

    fn deref<'a>(&'a self, node: &'a Value) -> &'a Value {
        match node.get("$ref").and_then(Value::as_str) {
            Some(reference) => {
                let pointer = reference.trim_start_matches('#');
                self.doc
                    .pointer(pointer)
                    .unwrap_or_else(|| panic!("dangling $ref {reference}"))
            }
            None => node,
        }
    }
}

/// `/state/{transaction_id}` matches `/state/abc`.
fn template_matches(template: &str, path: &str) -> bool {
    let t: Vec<&str> = template.trim_matches('/').split('/').collect();
    let p: Vec<&str> = path.trim_matches('/').split('/').collect();
    t.len() == p.len()
        && t.iter()
            .zip(&p)
            .all(|(t, p)| (t.starts_with('{') && t.ends_with('}') && !p.is_empty()) || t == p)
}

fn template_regex(template: &str) -> String {
    let mut out = String::from("^");
    for segment in template.trim_matches('/').split('/') {
        out.push('/');
        if segment.starts_with('{') {
            out.push_str("[^/]+");
        } else {
            out.push_str(&segment.replace('.', "\\."));
        }
    }
    out.push('$');
    out
}

/// A mock provider that answers every documented operation with its example.
async fn mock_providers(spec: &Spec) -> MockServer {
    let server = MockServer::start().await;
    for key in spec.operations() {
        let example = spec.ok_response(&key)["example"].clone();
        assert!(
            !example.is_null(),
            "{key:?} 200 response has no example in the provider spec"
        );
        Mock::given(method(key.method.to_uppercase().as_str()))
            .and(path_regex(template_regex(&key.template)))
            .respond_with(ResponseTemplate::new(200).set_body_json(example))
            .mount(&server)
            .await;
    }
    server
}

fn address() -> PostalAddress {
    PostalAddress {
        extended_address: Some("Apt 4".to_string()),
        street_address: Some("1 Main St".to_string()),
        address_locality: Some("Springfield".to_string()),
        address_region: Some("IL".to_string()),
        address_country: Some("US".to_string()),
        postal_code: Some("62701".to_string()),
        first_name: Some("Sam".to_string()),
        last_name: Some("Buyer".to_string()),
        phone_number: Some("+15555550100".to_string()),
    }
}

fn option(id: &str) -> FulfillmentOption {
    FulfillmentOption {
        id: id.to_string(),
        title: "Standard".to_string(),
        description: Some("3-5 business days".to_string()),
        carrier: Some("UPS".to_string()),
        earliest_fulfillment_time: Some("2026-12-03T00:00:00Z".to_string()),
        latest_fulfillment_time: Some("2026-12-05T00:00:00Z".to_string()),
        amount_minor: 500,
    }
}

fn line() -> CartLineProjection {
    CartLineProjection {
        line_id: "L1".to_string(),
        item_id: "sku_1".to_string(),
        title: "Item".to_string(),
        quantity: 2,
        unit_price_minor: 1000,
        total_minor: 2000,
    }
}

/// A cart with every optional field left empty.
fn minimal_cart() -> CartProjection {
    CartProjection {
        cart_id: CartId::new(),
        version: 1,
        currency: "USD".to_string(),
        merchant_id: "merchant_1".to_string(),
        tenant_id: None,
        lines: vec![line()],
        subtotal_minor: 2000,
        tax_minor: 0,
        total_minor: 2000,
        geo_ok: false,
        status: CartStatus::Draft,
        fulfillment: None,
        fulfillment_minor: 0,
        adjustment_codes: Vec::new(),
        discounts: Vec::new(),
        discount_minor: 0,
        order_id: None,
    }
}

/// A cart with every optional field populated, both destination kinds included.
fn full_cart() -> CartProjection {
    CartProjection {
        tenant_id: Some("tenant_1".to_string()),
        status: CartStatus::CheckoutReady,
        geo_ok: true,
        fulfillment: Some(FulfillmentState {
            methods: vec![
                FulfillmentMethod {
                    id: "method_ship".to_string(),
                    method_type: FulfillmentMethodType::Shipping,
                    line_item_ids: vec!["L1".to_string()],
                    destinations: vec![FulfillmentDestination::Shipping {
                        id: "dest_home".to_string(),
                        address: address(),
                    }],
                    selected_destination_id: Some("dest_home".to_string()),
                    groups: vec![FulfillmentGroup {
                        id: "group_1".to_string(),
                        line_item_ids: vec!["L1".to_string()],
                        options: vec![option("standard")],
                        selected_option_id: Some("standard".to_string()),
                    }],
                },
                FulfillmentMethod {
                    id: "method_pickup".to_string(),
                    method_type: FulfillmentMethodType::Pickup,
                    line_item_ids: Vec::new(),
                    destinations: vec![FulfillmentDestination::Retail {
                        id: "store_1".to_string(),
                        name: "Downtown store".to_string(),
                        address: Some(address()),
                    }],
                    selected_destination_id: None,
                    groups: Vec::new(),
                },
            ],
        }),
        fulfillment_minor: 500,
        adjustment_codes: vec!["WELCOME10".to_string()],
        discounts: vec![AppliedDiscount {
            code: "WELCOME10".to_string(),
            description: Some("10% off".to_string()),
            amount_minor: 200,
            line_id: Some("L1".to_string()),
        }],
        discount_minor: 200,
        order_id: None,
        tax_minor: 160,
        total_minor: 2460,
        ..minimal_cart()
    }
}

fn checkout_request(cart: &CartProjection, full: bool) -> CheckoutRequest {
    CheckoutRequest {
        tenant_id: "tenant_1".to_string(),
        merchant_id: cart.merchant_id.clone(),
        cart_id: cart.cart_id,
        cart_version: cart.version,
        currency: cart.currency.clone(),
        customer: full.then(|| CustomerHint {
            email: Some("buyer@example.com".to_string()),
            full_name: Some("Sam Buyer".to_string()),
        }),
        location: full.then(|| LocationHint {
            country_code: Some("US".to_string()),
            region: Some("IL".to_string()),
            postal_code: Some("62701".to_string()),
            intent: Some("shipping".to_string()),
        }),
        payment_intent: PaymentIntent {
            amount_minor: cart.total_minor,
            token_or_reference: "tok_123".to_string(),
            ap2_consent_proof: full.then(|| "eyJhbGciOi...".to_string()),
            payment_handler_id: full.then(|| "com.example.pay".to_string()),
            payment_method_type: full.then_some(PaymentMethodType::Mpp),
            mpp_method: full.then(|| "tempo".to_string()),
            mpp_intent: full.then(|| "charge".to_string()),
        },
        idempotency_key: "idem_checkout_1".to_string(),
    }
}

fn transaction_result(full: bool) -> TransactionResult {
    TransactionResult {
        transaction_id: "txn_1".to_string(),
        status: TransactionStatus::Completed,
        totals_breakdown: TotalsBreakdown {
            subtotal_minor: 2000,
            tax_minor: 160,
            discount_minor: 200,
            fulfillment_minor: 500,
            total_minor: 2460,
        },
        payment_reference: full.then(|| "pay_ref_1".to_string()),
        receipt_payload: None,
        correlation_id: uuid::Uuid::new_v4(),
        audit_trail_id: full.then(|| "audit_1".to_string()),
        payment_state: PaymentState::Captured,
        order_id: full.then(|| "order_1".to_string()),
        authentication: None,
    }
}

fn authentication_result(full: bool) -> AuthenticationResult {
    AuthenticationResult {
        outcome: AuthenticationOutcome::Authenticated,
        electronic_commerce_indicator: full.then(|| "05".to_string()),
        three_ds_cryptogram: full.then(|| "cavv_1".to_string()),
        transaction_id: full.then(|| "ds_txn_1".to_string()),
        version: full.then(|| "2.2.0".to_string()),
    }
}

fn lifecycle() -> PaymentLifecycleRequest {
    PaymentLifecycleRequest {
        tenant_id: "tenant_1".to_string(),
        merchant_id: "merchant_1".to_string(),
        transaction_id: "txn_1".to_string(),
        amount_minor: 2460,
        idempotency_key: "idem_lifecycle_1".to_string(),
    }
}

/// Calls every adapter operation once, for one fixture variant.
async fn exercise_adapters(base: &str, full: bool) {
    let config = ClientConfig::default;
    let cart = if full { full_cart() } else { minimal_cart() };
    let request = checkout_request(&cart, full);

    let catalog = CatalogHttpAdapter::new(base, config()).unwrap();
    catalog.get_item("sku_1").await.expect("catalog get_item");
    catalog
        .lookup_items(&["sku_1".to_string()])
        .await
        .expect("catalog lookup_items");
    catalog
        .search_items(full.then_some("mug"))
        .await
        .expect("catalog search_items");

    let pricing = PricingHttpAdapter::new(base, config()).unwrap();
    pricing.resolve_prices(&cart).await.expect("resolve_prices");
    pricing
        .resolve_discounts(&cart, &["WELCOME10".to_string()])
        .await
        .expect("resolve_discounts");

    let tax = TaxHttpAdapter::new(base, config()).unwrap();
    tax.resolve_tax(&cart).await.expect("resolve_tax");

    let geo = GeoHttpAdapter::new(base, config()).unwrap();
    geo.check(&cart, &request).await.expect("geo check");

    let payment = PaymentHttpAdapter::new(base, config())
        .unwrap()
        .with_authentication(true);
    payment.authorize(&request).await.expect("authorize");
    payment
        .authorize_with_authentication(&request)
        .await
        .expect("authorize with authentication");
    assert!(
        matches!(
            payment
                .authentication_status("auth_1")
                .await
                .expect("authentication status"),
            AuthenticationStatus::Completed(_)
        ),
        "authentication status example is not a finished authentication"
    );
    payment
        .authorize_authenticated(&request, "auth_1", &authentication_result(full))
        .await
        .expect("authorize authenticated");
    payment.capture(&lifecycle()).await.expect("capture");
    payment.void(&lifecycle()).await.expect("void");
    payment.refund(&lifecycle()).await.expect("refund");
    assert!(
        payment.get_payment_state("txn_1").await.is_some(),
        "payment state example is not a state the adapter understands"
    );

    let receipt = ReceiptHttpAdapter::new(base, config()).unwrap();
    receipt
        .generate(&cart, &transaction_result(full))
        .await
        .expect("receipt generate");

    let fulfillment = FulfillmentHttpAdapter::new(base, config()).unwrap();
    let destination = if full {
        FulfillmentDestination::Retail {
            id: "store_1".to_string(),
            name: "Downtown store".to_string(),
            address: None,
        }
    } else {
        FulfillmentDestination::Shipping {
            id: "dest_home".to_string(),
            address: PostalAddress::default(),
        }
    };
    fulfillment
        .quote_options(
            &cart,
            &FulfillmentQuoteRequest {
                method_type: FulfillmentMethodType::Shipping,
                destination,
                line_item_ids: vec!["L1".to_string()],
            },
        )
        .await
        .expect("fulfillment quote");

    let delegation = PaymentDelegationHttpAdapter::new(base, config()).unwrap();
    let mut metadata = BTreeMap::new();
    if full {
        metadata.insert("checkout_id".to_string(), "chk_1".to_string());
    }
    delegation
        .delegate(&PaymentDelegationRequest {
            tenant_id: "tenant_1".to_string(),
            token: "caller_tok".to_string(),
            method_type: full.then(|| "card".to_string()),
            max_amount_minor: full.then_some(5000),
            idempotency_key: "idem_delegate_1".to_string(),
            metadata,
        })
        .await
        .expect("delegate_payment");

    let identity = IdentityLinkHttpAdapter::new(base, config()).unwrap();
    identity
        .link(&IdentityLinkRequest {
            tenant_id: "tenant_1".to_string(),
            merchant_id: "merchant_1".to_string(),
            agent_id: "agent_1".to_string(),
            link_token: "link_tok".to_string(),
        })
        .await
        .expect("identity link");
}

#[test]
fn spec_is_openapi_3_1_with_examples_that_match_their_schemas() {
    let spec = Spec::load();
    let version = spec.doc["openapi"].as_str().unwrap_or_default();
    assert!(
        version.starts_with("3.1."),
        "expected OpenAPI 3.1, got {version:?}"
    );
    assert!(
        !spec.operations().is_empty(),
        "spec documents no operations"
    );

    for key in spec.operations() {
        let media = spec.ok_response(&key);
        spec.validate(
            &media["schema"],
            &media["example"],
            &format!("{key:?} 200 example"),
        );
        if let Some(body) = spec.operation(&key).get("requestBody") {
            let media = Spec::json_media(body, &format!("{key:?} request body"));
            assert!(
                media.get("schema").is_some(),
                "{key:?} request body has no schema"
            );
        }
    }
}

#[tokio::test]
async fn adapters_send_and_accept_exactly_what_the_spec_documents() {
    let spec = Spec::load();
    let server = mock_providers(&spec).await;

    exercise_adapters(&server.uri(), false).await;
    exercise_adapters(&server.uri(), true).await;

    let requests = server.received_requests().await.expect("recording enabled");
    let mut exercised = BTreeSet::new();
    for request in &requests {
        let method = request.method.as_str();
        let path = request.url.path();
        let key = spec.find(method, path).unwrap_or_else(|| {
            panic!("adapter called {method} {path}, which the provider spec does not document")
        });
        let what = format!("{method} {path}");

        for header in spec.required_headers(&key) {
            assert!(
                request.headers.contains_key(header.as_str()),
                "{what} is missing header {header}, which the spec marks required"
            );
        }

        match spec.operation(&key).get("requestBody") {
            Some(body) => {
                let media = Spec::json_media(body, &what);
                let sent: Value = serde_json::from_slice(&request.body)
                    .unwrap_or_else(|e| panic!("{what} body is not JSON: {e}"));
                spec.validate(&media["schema"], &sent, &format!("{what} request body"));
            }
            None => assert!(
                request.body.is_empty(),
                "{what} sends a body, but the spec documents none"
            ),
        }
        exercised.insert(key);
    }

    let documented: BTreeSet<OperationKey> = spec.operations().into_iter().collect();
    let unexercised: Vec<_> = documented.difference(&exercised).collect();
    assert!(
        unexercised.is_empty(),
        "the spec documents operations no adapter calls: {unexercised:?}"
    );
}
