//! Mock payment provider.
//!
//! Every token authorizes, except the 3DS2 test tokens, which ask for
//! authentication first:
//!
//! | Token | Step-up | Result when the orchestrator asks the provider |
//! |---|---|---|
//! | `tok_3ds_challenge` | challenge | `authenticated` |
//! | `tok_3ds_device_data` | device data collection | `authenticated` |
//! | `tok_3ds_pending` | challenge | still pending |
//! | `tok_3ds_denied` | challenge | `denied` |
//!
//! The mock is stateless: the scenario is carried in the authentication id.

use orchestrator_core::contract::{
    AcquirerDetails, AuthenticationOutcome, AuthenticationResult, CheckoutRequest,
    PaymentAuthentication, PaymentLifecycleRequest,
};
use provider_contracts::{
    AuthResult, AuthenticationStatus, AuthorizeOutcome, PaymentError, PaymentOperationResult,
    PaymentProvider,
};

/// Token that makes the mock ask for a 3DS2 challenge which then authenticates.
pub const MOCK_3DS_CHALLENGE_TOKEN: &str = "tok_3ds_challenge";
/// Token that makes the mock ask for 3DS2 device data collection which then authenticates.
pub const MOCK_3DS_DEVICE_DATA_TOKEN: &str = "tok_3ds_device_data";
/// Token whose 3DS2 challenge never finishes.
pub const MOCK_3DS_PENDING_TOKEN: &str = "tok_3ds_pending";
/// Token whose 3DS2 challenge ends `denied`.
pub const MOCK_3DS_DENIED_TOKEN: &str = "tok_3ds_denied";

const CHALLENGE_SURFACE: &str = "https://3ds.mock-psp.example/challenge";
const DEVICE_DATA_SURFACE: &str = "https://3ds.mock-psp.example/device-data";

#[derive(Default)]
pub struct MockPaymentProvider;

fn scenario(token: &str) -> Option<&'static str> {
    match token {
        MOCK_3DS_CHALLENGE_TOKEN => Some("challenge"),
        MOCK_3DS_DEVICE_DATA_TOKEN => Some("device_data"),
        MOCK_3DS_PENDING_TOKEN => Some("pending"),
        MOCK_3DS_DENIED_TOKEN => Some("denied"),
        _ => None,
    }
}

#[async_trait::async_trait]
impl PaymentProvider for MockPaymentProvider {
    async fn authorize(&self, request: &CheckoutRequest) -> Result<AuthResult, PaymentError> {
        Ok(AuthResult {
            authorized: true,
            reference: format!("mock_{}", request.idempotency_key),
        })
    }

    async fn capture(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        Ok(PaymentOperationResult {
            success: true,
            reference: format!("captured_{}", request.transaction_id),
        })
    }

    async fn void(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        Ok(PaymentOperationResult {
            success: true,
            reference: format!("voided_{}", request.transaction_id),
        })
    }

    async fn refund(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError> {
        Ok(PaymentOperationResult {
            success: true,
            reference: format!("refunded_{}", request.transaction_id),
        })
    }

    fn supports_authentication(&self) -> bool {
        true
    }

    async fn authorize_with_authentication(
        &self,
        request: &CheckoutRequest,
    ) -> Result<AuthorizeOutcome, PaymentError> {
        let Some(kind) = scenario(&request.payment_intent.token_or_reference) else {
            return self
                .authorize(request)
                .await
                .map(AuthorizeOutcome::Completed);
        };
        let authentication_id = format!("3ds_{kind}_{}", request.idempotency_key);
        let (device_data_collection_url, challenge_url) = if kind == "device_data" {
            (
                Some(format!("{DEVICE_DATA_SURFACE}/{authentication_id}")),
                None,
            )
        } else {
            (
                None,
                Some(format!("{CHALLENGE_SURFACE}/{authentication_id}")),
            )
        };
        Ok(AuthorizeOutcome::AuthenticationRequired(Box::new(
            PaymentAuthentication {
                authentication_id,
                device_data_collection_url,
                challenge_url,
                acquirer_details: Some(AcquirerDetails {
                    acquirer_bin: "411111".to_string(),
                    acquirer_country: "US".to_string(),
                    acquirer_merchant_id: format!("mock_{}", request.merchant_id),
                    merchant_name: "Mock Merchant".to_string(),
                    requestor_id: None,
                }),
                directory_server: Some("visa".to_string()),
                payment_instrument_id: None,
                payment_handler_id: None,
            },
        )))
    }

    async fn authentication_status(
        &self,
        authentication_id: &str,
    ) -> Result<AuthenticationStatus, PaymentError> {
        let outcome = if authentication_id.starts_with("3ds_pending_") {
            return Ok(AuthenticationStatus::Pending);
        } else if authentication_id.starts_with("3ds_denied_") {
            AuthenticationOutcome::Denied
        } else if authentication_id.starts_with("3ds_") {
            AuthenticationOutcome::Authenticated
        } else {
            return Err(PaymentError::AuthFailed(format!(
                "unknown authentication {authentication_id}"
            )));
        };
        let authenticated = outcome == AuthenticationOutcome::Authenticated;
        Ok(AuthenticationStatus::Completed(AuthenticationResult {
            outcome,
            electronic_commerce_indicator: authenticated.then(|| "05".to_string()),
            three_ds_cryptogram: authenticated.then(|| "mock_cavv".to_string()),
            transaction_id: Some(authentication_id.to_string()),
            version: Some("2.2.0".to_string()),
        }))
    }

    async fn authorize_authenticated(
        &self,
        request: &CheckoutRequest,
        authentication_id: &str,
        result: &AuthenticationResult,
    ) -> Result<AuthResult, PaymentError> {
        Ok(AuthResult {
            authorized: result.outcome.permits_authorization(),
            reference: format!("mock_{}_{authentication_id}", request.idempotency_key),
        })
    }
}
