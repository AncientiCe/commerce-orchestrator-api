//! Axum application builder.

use axum::middleware;
use axum::Router;
use std::net::SocketAddr;

use crate::routes;
use crate::state::AppState;

/// Build the application router (state is injected when calling serve).
pub fn app() -> Router<AppState> {
    routes::router()
}

/// Wrap a router in the UCP request layers: platform profile negotiation
/// (innermost, so responses are narrowed before they are signed), Web Bot Auth,
/// request signature verification and response signing.
///
/// Every layer is a no-op unless the state configures it, so this is applied
/// unconditionally and the deployment's configuration decides what runs.
pub fn signed_router(router: Router<AppState>, state: AppState) -> Router<AppState> {
    router
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::ucp_negotiation::negotiate_rest,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::web_bot_auth::verify_request,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::signing::verify_request_signature,
        ))
        .layer(middleware::from_fn_with_state(
            state,
            crate::signing::sign_response,
        ))
}

/// Run the server on the given address. Injects state into the router for request handling.
pub async fn serve(
    router: Router<AppState>,
    state: AppState,
    addr: SocketAddr,
) -> Result<(), std::io::Error> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("orchestrator API listening on {}", addr);
    let router = signed_router(router, state.clone());
    axum::serve(listener, router.with_state(state)).await
}
