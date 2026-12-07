//! REST API service for the commerce orchestrator.

pub mod app;
pub mod auth;
pub mod catalog_page;
pub mod config;
pub mod dto;
pub mod error;
pub mod mcp_transport;
pub mod mpp;
pub mod observability;
pub mod openapi;
pub mod outbound;
pub mod routes;
pub mod signing;
pub mod state;
pub mod ucp_negotiation;

pub use app::{app, serve, signed_router};
pub use auth::{AuthContextExtractor, OptionalAuthContext, StaticTokenAuthnResolver};
pub use config::{
    default_config_path, ComponentsConfig, EnvProfile, HttpClientConfig, ProductionConfig,
    ResolvedComponents, ServerConfig,
};
pub use error::ApiError;
pub use mpp::MppSettings;
pub use state::AppState;

pub mod web_bot_auth;
