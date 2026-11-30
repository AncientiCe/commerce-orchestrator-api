//! Payment provider contract.

use async_trait::async_trait;
use orchestrator_core::contract::{
    AuthenticationResult, CheckoutRequest, PaymentAuthentication, PaymentLifecycleRequest,
    PaymentState,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PaymentError {
    #[error("authorization failed: {0}")]
    AuthFailed(String),
    #[error("payment operation unsupported: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone)]
pub struct AuthResult {
    pub authorized: bool,
    pub reference: String,
}

#[derive(Debug, Clone)]
pub struct PaymentOperationResult {
    pub success: bool,
    pub reference: String,
}

/// What an authorize attempt came back with when 3DS2 step-up is possible.
#[derive(Debug, Clone)]
pub enum AuthorizeOutcome {
    /// Authorized or declined; no authentication involved.
    Completed(AuthResult),
    /// The issuer wants 3DS2 authentication before it will authorize.
    AuthenticationRequired(Box<PaymentAuthentication>),
}

/// Where a 3DS2 authentication stands at the provider.
#[derive(Debug, Clone)]
pub enum AuthenticationStatus {
    /// The buyer has not finished device data collection or the challenge yet.
    Pending,
    Completed(AuthenticationResult),
}

/// Authorize and optionally capture payment.
///
/// The 3DS2 methods are optional: a provider that never asks for step-up keeps
/// the defaults, and the orchestrator neither advertises nor attempts 3DS2 with it.
#[async_trait]
pub trait PaymentProvider: Send + Sync {
    async fn authorize(&self, request: &CheckoutRequest) -> Result<AuthResult, PaymentError>;
    async fn capture(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError>;
    async fn void(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError>;
    async fn refund(
        &self,
        request: &PaymentLifecycleRequest,
    ) -> Result<PaymentOperationResult, PaymentError>;

    /// Optional: return current payment state for reconciliation. Default is None.
    async fn get_payment_state(&self, _transaction_id: &str) -> Option<PaymentState> {
        None
    }

    /// Whether this provider can run 3DS2 step-up. Discovery advertises UCP
    /// payment authentication and ACP `3ds` interventions only when true.
    fn supports_authentication(&self) -> bool {
        false
    }

    /// Authorize, allowing the provider to ask for 3DS2 authentication first.
    /// The default never asks: it is [`Self::authorize`].
    async fn authorize_with_authentication(
        &self,
        request: &CheckoutRequest,
    ) -> Result<AuthorizeOutcome, PaymentError> {
        self.authorize(request)
            .await
            .map(AuthorizeOutcome::Completed)
    }

    /// Where the authentication `authentication_id` stands at the provider.
    async fn authentication_status(
        &self,
        _authentication_id: &str,
    ) -> Result<AuthenticationStatus, PaymentError> {
        Err(PaymentError::Unsupported(
            "3DS2 authentication is not supported by this provider".to_string(),
        ))
    }

    /// Authorize the checkout using a finished 3DS2 authentication.
    async fn authorize_authenticated(
        &self,
        _request: &CheckoutRequest,
        _authentication_id: &str,
        _result: &AuthenticationResult,
    ) -> Result<AuthResult, PaymentError> {
        Err(PaymentError::Unsupported(
            "3DS2 authentication is not supported by this provider".to_string(),
        ))
    }
}
