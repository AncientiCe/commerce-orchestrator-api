//! Deterministic cart and checkout state machines.

use crate::contract::TransactionStatus;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CartState {
    CartCreated,
    ItemsMutated,
    Repriced,
    Retaxed,
    GeoChecked,
    CheckoutReady,
    Cancelled,
    /// A checkout of the cart placed an order. Final.
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CartEvent {
    ItemChanged,
    PricingResolved,
    TaxResolved,
    GeoValidated,
    MarkCheckoutReady,
    Cancel,
    /// The checkout was paid and the order placed.
    CompleteCheckout,
}

pub fn next_cart_state(current: CartState, event: CartEvent) -> Option<CartState> {
    use CartEvent as E;
    use CartState as S;
    match (current, event) {
        (S::CartCreated, E::ItemChanged) => Some(S::ItemsMutated),
        (S::ItemsMutated, E::ItemChanged) => Some(S::ItemsMutated),
        (S::ItemsMutated, E::PricingResolved) => Some(S::Repriced),
        (S::Repriced, E::TaxResolved) => Some(S::Retaxed),
        (S::Retaxed, E::GeoValidated) => Some(S::GeoChecked),
        (S::CartCreated, E::MarkCheckoutReady)
        | (S::ItemsMutated, E::MarkCheckoutReady)
        | (S::Repriced, E::MarkCheckoutReady)
        | (S::Retaxed, E::MarkCheckoutReady) => Some(S::CheckoutReady),
        (S::GeoChecked, E::MarkCheckoutReady) => Some(S::CheckoutReady),
        (S::GeoChecked, E::ItemChanged) | (S::CheckoutReady, E::ItemChanged) => {
            Some(S::ItemsMutated)
        }
        (S::CartCreated, E::Cancel)
        | (S::ItemsMutated, E::Cancel)
        | (S::Repriced, E::Cancel)
        | (S::Retaxed, E::Cancel)
        | (S::GeoChecked, E::Cancel)
        | (S::CheckoutReady, E::Cancel) => Some(S::Cancelled),
        // Checkout does not require an explicit start, so any open cart can complete.
        (S::CartCreated, E::CompleteCheckout)
        | (S::ItemsMutated, E::CompleteCheckout)
        | (S::Repriced, E::CompleteCheckout)
        | (S::Retaxed, E::CompleteCheckout)
        | (S::GeoChecked, E::CompleteCheckout)
        | (S::CheckoutReady, E::CompleteCheckout) => Some(S::Completed),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CheckoutState {
    Received,
    Validated,
    Priced,
    Taxed,
    GeoChecked,
    /// Paused: the payment provider asked for 3DS2 authentication.
    AuthenticationPending,
    PaymentAuthorized,
    Committed,
    ReceiptGenerated,
    Completed,
    Rejected,
    AuthFailed,
    CommitFailed,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CheckoutEvent {
    ValidatePassed,
    PriceResolved,
    TaxResolved,
    GeoValidated,
    AuthenticationRequired,
    PaymentAuthorized,
    Committed,
    ReceiptGenerated,
    Complete,
    Reject,
    PaymentFailed,
    CommitFailed,
    Timeout,
}

pub fn next_checkout_state(current: CheckoutState, event: CheckoutEvent) -> Option<CheckoutState> {
    use CheckoutEvent as E;
    use CheckoutState as S;
    match (current, event) {
        (S::Received, E::ValidatePassed) => Some(S::Validated),
        (S::Validated, E::PriceResolved) => Some(S::Priced),
        (S::Priced, E::TaxResolved) => Some(S::Taxed),
        (S::Taxed, E::GeoValidated) => Some(S::GeoChecked),
        (S::GeoChecked, E::PaymentAuthorized) => Some(S::PaymentAuthorized),
        (S::GeoChecked, E::AuthenticationRequired) => Some(S::AuthenticationPending),
        (S::AuthenticationPending, E::PaymentAuthorized) => Some(S::PaymentAuthorized),
        (S::AuthenticationPending, E::PaymentFailed) => Some(S::AuthFailed),
        (S::PaymentAuthorized, E::Committed) => Some(S::Committed),
        (S::Committed, E::ReceiptGenerated) => Some(S::ReceiptGenerated),
        (S::ReceiptGenerated, E::Complete) => Some(S::Completed),
        (S::Received, E::Reject) | (S::Validated, E::Reject) | (S::Priced, E::Reject) => {
            Some(S::Rejected)
        }
        (S::GeoChecked, E::PaymentFailed) => Some(S::AuthFailed),
        (S::PaymentAuthorized, E::CommitFailed) => Some(S::CommitFailed),
        (_, E::Timeout) => Some(S::TimedOut),
        _ => None,
    }
}

pub fn terminal_status(state: CheckoutState) -> Option<TransactionStatus> {
    match state {
        CheckoutState::Completed => Some(TransactionStatus::Completed),
        CheckoutState::Rejected => Some(TransactionStatus::Rejected),
        CheckoutState::AuthFailed => Some(TransactionStatus::AuthFailed),
        CheckoutState::CommitFailed => Some(TransactionStatus::CommitFailed),
        CheckoutState::TimedOut => Some(TransactionStatus::TimedOut),
        _ => None,
    }
}

/// Status reported for a checkout that stopped without reaching a terminal
/// state: only the 3DS2 pause qualifies.
pub fn paused_status(state: CheckoutState) -> Option<TransactionStatus> {
    match state {
        CheckoutState::AuthenticationPending => Some(TransactionStatus::AuthenticationRequired),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cart_happy_path_transitions_are_deterministic() {
        let mut state = CartState::CartCreated;
        state = next_cart_state(state, CartEvent::ItemChanged).expect("item changed");
        state = next_cart_state(state, CartEvent::PricingResolved).expect("priced");
        state = next_cart_state(state, CartEvent::TaxResolved).expect("taxed");
        state = next_cart_state(state, CartEvent::GeoValidated).expect("geo");
        state = next_cart_state(state, CartEvent::MarkCheckoutReady).expect("ready");
        assert_eq!(state, CartState::CheckoutReady);
    }

    #[test]
    fn a_completed_cart_is_final() {
        assert_eq!(
            next_cart_state(CartState::CheckoutReady, CartEvent::CompleteCheckout),
            Some(CartState::Completed)
        );
        for event in [
            CartEvent::ItemChanged,
            CartEvent::MarkCheckoutReady,
            CartEvent::Cancel,
            CartEvent::CompleteCheckout,
        ] {
            assert_eq!(next_cart_state(CartState::Completed, event), None);
        }
        assert_eq!(
            next_cart_state(CartState::Cancelled, CartEvent::CompleteCheckout),
            None
        );
    }

    #[test]
    fn checkout_terminal_status_maps_correctly() {
        assert_eq!(
            terminal_status(CheckoutState::Completed),
            Some(TransactionStatus::Completed)
        );
        assert_eq!(
            terminal_status(CheckoutState::AuthFailed),
            Some(TransactionStatus::AuthFailed)
        );
        assert_eq!(terminal_status(CheckoutState::Validated), None);
    }

    #[test]
    fn authentication_pauses_checkout_and_resumes_to_authorization_or_failure() {
        let paused = next_checkout_state(
            CheckoutState::GeoChecked,
            CheckoutEvent::AuthenticationRequired,
        )
        .expect("pause");
        assert_eq!(paused, CheckoutState::AuthenticationPending);
        assert_eq!(terminal_status(paused), None);
        assert_eq!(
            paused_status(paused),
            Some(TransactionStatus::AuthenticationRequired)
        );
        assert_eq!(
            next_checkout_state(paused, CheckoutEvent::PaymentAuthorized),
            Some(CheckoutState::PaymentAuthorized)
        );
        assert_eq!(
            next_checkout_state(paused, CheckoutEvent::PaymentFailed),
            Some(CheckoutState::AuthFailed)
        );
        assert_eq!(
            next_checkout_state(paused, CheckoutEvent::Timeout),
            Some(CheckoutState::TimedOut)
        );
        assert_eq!(
            next_checkout_state(
                CheckoutState::Validated,
                CheckoutEvent::AuthenticationRequired
            ),
            None
        );
    }
}
