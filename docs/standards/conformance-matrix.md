# Agentic Commerce Standards Conformance Matrix

This document records target protocol versions and the Commerce Orchestrator's conformance status. Conformance is verified by tests referenced in the Evidence column.

## Target Protocol Versions

| Protocol | Target Version | Spec / Reference |
|----------|----------------|------------------|
| UCP business profile | **2026-08-25** (with `2026-04-08`, `2026-01-23` and `2026-01-11` profiles linked from `supported_versions`) | [UCP spec](https://ucp.dev/2026-08-25/specification/overview/); profile validated against the official `profile.json#/$defs/business_schema`; UCP REST binding; RFC 9421 signatures |
| A2A (Agent-to-Agent) | **1.0** (patch **1.0.1**; `0.3` envelopes retained) | [A2A spec](https://a2a-protocol.org/latest/specification/); Agent Card, HTTP+JSON `SendMessage`; `A2A-Version` negotiation on the envelope routes |
| MCP (Model Context Protocol) | **Dual-era**: `2026-07-28` modern + `2025-11-25` / `2024-11-05` legacy | `server/discover` + per-request version meta; legacy `initialize` retained |
| AP2 (Agent Payments Protocol) | **0.2** | [AP2 spec](https://ap2-protocol.org/); closed + open (HNP) mandates, VDCs |
| ACP (Agentic Commerce Protocol) | **2026-04-17** | [ACP OpenAPI](https://github.com/agentic-commerce-protocol/agentic-commerce-protocol); merchant-hosted checkout sessions, Cart capability, delegate payment, mandatory `Idempotency-Key`, and `/.well-known/acp.json` discovery |
| MPP (Machine Payments Protocol) | **draft-httpauth-payment-01** (`charge` intent: draft-payment-intent-charge-00) | [MPP protocol](https://mpp.dev/protocol/), [Payment auth drafts](https://paymentauth.org/); HTTP 402 challenge/credential/receipt on REST checkout and method/intent metadata |

## Conformance Matrix

Status values: **required** (must pass for claimed alignment), **optional** (supported when implemented), **not_supported_yet** (planned or out of scope).

### Discovery (UCP)

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| Well-known discovery endpoint | required | Default `GET /.well-known/ucp` returns a `2026-08-25` business profile that **validates against the official UCP JSON Schema** (vendored in `crates/orchestrator-http/tests/fixtures/ucp/2026-08-25`), configured or not; it is served with `Cache-Control: public, max-age=300` | `ucp_profile_schema_test::an_unconfigured_deployment_publishes_a_valid_profile`, `ucp_profile_schema_test::a_fully_configured_deployment_publishes_a_valid_profile`, `ucp_profile_schema_test::the_profile_is_publicly_cacheable_for_at_least_a_minute` |
| Older protocol versions | required | `supported_versions` maps `2026-04-08`, `2026-01-23` and `2026-01-11` to `?ucp_version=` profile URIs; each linked profile declares that version and carries no `supported_versions` of its own. The `2026-04-08` profile keeps its previous shape (in-`ucp` `signing_keys`, handler list, `acp`/`mcp` transports) for platforms still on it | `ucp_profile_schema_test::older_versions_link_to_self_contained_profiles`, `authz_and_adapters::the_2026_04_08_profile_keeps_its_shape_for_platforms_still_on_it` |
| Version-match rule | required | Every `dev.ucp.*` service and capability entry declares the profile's own version | `ucp_profile_schema_test::every_ucp_entry_declares_the_profile_version` |
| Only implemented bindings listed | required | `dev.ucp.shopping` lists `rest`, `mcp` (UCP's MCP binding at `/api/v1/ucp/mcp`) and `embedded` (when configured) only. The orchestrator's native MCP server is not UCP's MCP binding and ACP is its own protocol, so their endpoints move to the top-level `orchestrator` member (`mcp_endpoint`, `mcp_supported_versions`, `acp_discovery`, `acp_api_version`, `a2a_profile_version`, `ap2_protocol_version`, `capability_flags`) — only UCP core may define members inside `ucp` | `ucp_profile_schema_test::only_bindings_we_implement_are_listed_as_ucp_transports` |
| Payment handler registry | required | `ucp.payment_handlers` is always present, as a reverse-DNS keyed registry; it is `{}` unless the operator publishes their providers' handlers via `UCP_PAYMENT_HANDLERS` (validated at startup). Payment handlers are not a capability | `ucp_profile_schema_test::payment_handlers_are_always_present_and_published_as_configured`, `ucp_profile_schema_test::payment_handlers_are_not_a_capability`, config tests |
| Capability IDs | required | Latest profile advertises checkout, cart, catalog.lookup/search, order, discount, and fulfillment, with `2026-08-25` spec URLs; identity_linking appears only when an identity provider is configured | Same; `honest_discovery_test::discovery_hides_identity_linking_until_a_provider_is_configured` |
| Multi-parent extensions | required | `dev.ucp.shopping.discount` extends both checkout and cart in the latest profile | discovery tests |
| Advertised capabilities map to implemented routes | required | Every latest advertised capability has a corresponding executable REST, A2A, or MCP operation | Conformance test: capability_route_parity |
| Signing keys advertisement | required | Discovery publishes the operator's real public JWKs (Ed25519 and/or P-256) as the top-level `keys[]` JWK Set beside `ucp` (`signing_keys` was removed in `2026-08-25`) and sets `dev.ucp.security.signatures` only when signing material is configured; an unsigned deployment advertises neither. Agent JWK Sets tolerate unknown key types | `ucp_profile_schema_test::signing_keys_are_a_top_level_jwk_set`, `ucp_signing::a_jwks_key_of_an_unknown_type_is_skipped_not_fatal`,  `discovery_test::discovery_advertises_acp_signing_and_payment_handlers`, `discovery_test::discovery_omits_signing_keys_when_no_keyring_is_configured`; `orchestrator_api::SigningKeyring` |
| Response signing | required | Every response carries RFC 9530 `Content-Digest` and RFC 9421 `Signature-Input`/`Signature` (label `sig1`) covering `@status`, `content-digest`, and `content-type`, verifiable with the advertised JWK | `ucp_signature_test::responses_are_signed_with_the_active_key`, `ucp_signature_test::rejections_are_signed_too_so_clients_can_trust_them` |
| Request signature verification | required | With agent keys configured (`UCP_AGENT_JWKS` / `UCP_AGENT_KEYS`), `/api/v1` requests must carry an RFC 9421 signature covering `@method`, `@authority`, `@path`, `@query` (when present), `content-digest` + `content-type` (with a body), and `idempotency-key`/`ucp-agent`/`signature-agent` (when present); the body must match `Content-Digest`; `created` within 300s and `expires` honoured; any one valid signature authenticates. Failures return UCP codes `signature_missing`/`signature_invalid`/`key_not_found` (401) or `digest_mismatch`/`algorithm_unsupported` (400) | `ucp_signature_test` suite; `ucp_signing` suite incl. `rfc_9421_ed25519_test_vector_signature_base_and_value` |
| Signature algorithms | required | ES256 (mandatory-to-verify baseline) and Ed25519 accepted for verification and usable for signing (`UCP_SIGNING_KEY_ALG`); algorithm derived from the key, `alg` parameter cross-checked | `ucp_signing::es256_signed_request_verifies`, `ucp_signature_test::an_es256_signed_request_is_accepted` |
| Key rotation by `kid` | required | Both signing and verification accept a retired and a current `kid` simultaneously (`UCP_SIGNING_PREVIOUS_KEYS`, multiple agent keys) so counterparties can switch without downtime | `ucp_signing::both_kids_verify_during_a_rotation`, `ucp_signature_test::both_kids_are_accepted_during_rotation` |
| Web Bot Auth signatures | optional | Opt-in `draft-ietf-webbotauth-httpsig-protocol-01`: HTTPS directory resolution, URL-bound caches, thumbprint key selection, required tag/timestamps, key validity and Ed25519/P-256 verification. Configure `WEB_BOT_AUTH_DIRECTORY_URLS` or `server.web_bot_auth_directory_urls`. This establishes operator identity, independent of account authorization. RSA, legacy bare-string headers, directory redistribution and Signed-Agent-Metadata policy are outside this profile | `webbot_components`, `webbot_identity`, `webbot_http` |
| Embedded transport | optional | When `EMBEDDED_CHECKOUT_URL` and signing keys are configured, shopping services advertise a `transport: embedded` binding and the `dev.ucp.shopping.checkout.embedded` flag, and `POST /api/v1/ucp/checkout/:id/embedded-link` returns a short-lived handoff URL on the merchant's hosted page whose `token` is an Ed25519 signature verifiable with the discovery JWK (404 for an unknown checkout). Unconfigured, neither is advertised and the endpoint returns `501 NOT_CONFIGURED` | discovery tests: `well_known_ucp_advertises_embedded_transport`, `embedded_transport_is_not_advertised_without_a_hosted_checkout_url`, `embedded_transport_is_not_advertised_without_signing_keys`, `ucp_checkout_embedded_link_points_at_the_hosted_page_with_a_verifiable_token`, `ucp_checkout_embedded_link_returns_501_when_not_configured`; `ucp_mapping::tests::embedded_checkout_token_cannot_be_moved_to_another_session` |

### UCP `2026-08-25` features not yet implemented

These are part of the current UCP release and are **not** advertised in discovery. Each is a real gap, not out of scope.

| Capability | Status | Notes |
|-------------|--------|-------|
| UCP A2A binding | not_supported_yet | The orchestrator speaks A2A 1.0 (Agent Card, `SendMessage`) with its own capability envelopes, not UCP's `shopping/checkout/a2a` message shapes, so no `a2a` transport is listed under `dev.ucp.shopping` |
| Platform profile negotiation (`UCP-Agent`) | not_supported_yet | Requests are not negotiated against the platform's profile (capability intersection, `version_unsupported`, `profile_unreachable`) |
| `actions[]` primitive, 3DS2 device-data / challenge | not_supported_yet | Requires payment-provider participation |
| `$requestConstraints`, PAN / network-token credential split | not_supported_yet | Checkout uses the orchestrator-native `payment_intent` |
| Split payments, payment terms (`dev.ucp.common.payment.*`) | not_supported_yet | Single instrument per checkout |
| `dev.ucp.common.payment.ap2_mandates` | not_supported_yet | AP2 mandates are verified via `payment_intent.ap2_consent_proof`, not the UCP extension |
| Location search / lookup (`dev.ucp.common.location.*`) | not_supported_yet | No store-location provider contract |
| Fractional quantities (`measure.json`, sale basis) | not_supported_yet | Quantities are integers |
| Buyer consent (`dev.ucp.consent.*`), loyalty, policies, attribution, permalink | not_supported_yet | |

### UCP MCP binding

UCP's MCP transport (`services/shopping/mcp.openrpc.json`, vendored in `crates/orchestrator-http/tests/fixtures/ucp/2026-08-25/services/shopping`) is served at `POST /api/v1/ucp/mcp`, apart from the orchestrator's native MCP server, because both define `create_cart`, `get_cart` and `get_order` with different arguments. See [MCP binding](../mcp-binding.md#ucps-mcp-binding).

| Capability | Status | Implementation | Tests |
|-------------|--------|----------------|-------|
| Discovery entry | required | `ucp.services["dev.ucp.shopping"]` lists `transport: mcp` with the profile version, the overview `spec`, the official OpenRPC `schema` and `endpoint` `{base}/api/v1/ucp/mcp`. The binding is always served, so it is always listed | `ucp_mcp_binding_test::discovery_lists_the_mcp_transport_under_dev_ucp_shopping`, `ucp_profile_schema_test::only_bindings_we_implement_are_listed_as_ucp_transports` |
| Tool definitions | required | `tools/list` is derived from the vendored OpenRPC: one tool per method, `inputSchema` = the method's params (with `meta` inlined), `outputSchema` = its result schema | `ucp_mcp_binding_test::tools_list_matches_the_openrpc_methods_and_param_schemas` |
| Checkout tools | required | `create_checkout`, `get_checkout`, `update_checkout`, `complete_checkout`, `cancel_checkout` run the same `run_ucp_*` code as the REST binding; `complete_checkout` pays with `checkout.payment.instruments[0]` and returns the checkout with `status: completed` and `order { id, permalink_url }` | `ucp_mcp_binding_test::checkout_lifecycle_returns_ucp_checkouts_and_an_order` |
| Cart and order tools | required | `create_cart`, `get_cart`, `update_cart`, `cancel_cart`, `get_order` | `ucp_mcp_binding_test::cart_lifecycle_returns_ucp_carts`, `ucp_mcp_binding_test::checkout_lifecycle_returns_ucp_checkouts_and_an_order` |
| Result shape | required | The UCP payload is in `structuredContent` and serialized in `content[0].text`; payloads validate against `shopping/{checkout,cart,order}.json` | every lifecycle test (`assert_valid`) |
| Request metadata | required | `meta["ucp-agent"].profile` must be an http(s) URL, else `-32001` with `data.code: invalid_profile_url` and HTTP `400` | `ucp_mcp_binding_test::a_missing_platform_profile_is_a_discovery_error` |
| Idempotency | required | `complete_checkout`, `cancel_checkout` and `cancel_cart` require a UUID `meta["idempotency-key"]` (`-32602` otherwise). A completed checkout replays its outcome for the same key; a key already spent on another checkout is `-32000` with HTTP `409`; cancelling twice returns the canceled resource | `ucp_mcp_binding_test::complete_checkout_needs_a_uuid_idempotency_key`, `ucp_mcp_binding_test::reusing_a_key_for_another_checkout_is_a_conflict`, `ucp_mcp_binding_test::cancel_checkout_is_idempotent_and_needs_a_key`, `ucp_mcp_binding_test::cart_lifecycle_returns_ucp_carts` |
| Business errors | required | Unknown checkout, cart or order: a result whose `structuredContent` is a UCP error response (`ucp.status: error`, `messages[]` with `code: not_found`, `severity: unrecoverable`); validation and payment failures likewise, `recoverable` | `ucp_mcp_binding_test::an_unknown_resource_is_a_ucp_error_response` |
| Protocol errors | required | 401/403/409 → `-32000`, server faults → `-32603`, each with the matching HTTP status and `data.code`; bad tool arguments or an unknown tool → `-32602`; unknown method → `-32601`; unsupported `MCP-Protocol-Version` → HTTP `400`, `-32022` | `ucp_mcp_binding_test::a_caller_without_credentials_gets_a_json_rpc_401`, `ucp_mcp_binding_test::arguments_that_break_the_binding_are_invalid_params`, `ucp_mcp_binding_test::initialize_ping_and_notifications_follow_mcp` |
| Tenant isolation | required | Another tenant's cart or checkout → HTTP `403`, `-32000`, `data.code: TENANT_MISMATCH`; another tenant's order → `403`, `-32000` | `ucp_mcp_binding_test::another_tenants_cart_checkout_and_order_are_refused` |
| MCP lifecycle | required | `initialize` (echoes a supported `protocolVersion`), `ping`, `server/discover`, `tools/list`, `tools/call`; notifications get HTTP `202` | `ucp_mcp_binding_test::initialize_ping_and_notifications_follow_mcp` |
| Metrics | required | Every tool call is counted and timed as `orchestrator_operation_calls_total` / `orchestrator_operation_latency_seconds` with `operation="ucp_mcp_<tool>"` and `status` = `success` or the error kind (`not_found`, `tenant_mismatch`, `invalid_params`, `invalid_profile_url`, ...) | `ucp_mcp_binding_test::tool_calls_are_counted_timed_and_errors_labelled_by_kind` |
| Native MCP server unchanged | required | `/api/v1/mcp/message` keeps its own tools | `ucp_mcp_binding_test::the_native_mcp_server_keeps_its_own_tools` |
| Catalog tools | required | `search_catalog`, `lookup_catalog` and `get_product` return UCP products (one variant per catalog item) that validate against `shopping/catalog_search.json` / `catalog_lookup.json`; lookup variants carry `inputs[]` and misses are `not_found` warnings; an unknown product is a `not_found` error response. Prices are in `context.currency`, else `UCP_CATALOG_CURRENCY`, else a `currency_required` error response | `ucp_mcp_binding_test::search_catalog_returns_ucp_products_priced_in_the_request_or_configured_currency`, `ucp_mcp_binding_test::lookup_catalog_correlates_inputs_and_reports_misses`, `ucp_mcp_binding_test::get_product_returns_one_product_or_not_found`, `config::tests::catalog_currency_is_an_upper_case_iso_code_or_unset` |
| Merchant for UCP carts and checkouts | required | UCP has no merchant field: the body's `merchant_id` wins, then `UCP_DEFAULT_MERCHANT_ID`; with neither, `merchant_required` (MCP error response) / `400 MERCHANT_REQUIRED` (REST) | `ucp_mcp_binding_test::a_default_merchant_lets_platforms_omit_merchant_id`, `v1::tests::a_body_merchant_wins_over_the_default`, `v1::tests::the_default_merchant_fills_in_when_the_body_has_none`, `v1::tests::without_either_the_error_names_the_setting` |
| Catalog search `filters` and `pagination` | not_supported_yet | Ignored; every match is returned. Variants, options, media and availability beyond one priced variant per item are not modelled by the catalog provider contract | |
| Streaming (SSE) responses | not_supported_yet | Every response is a single JSON body; no `text/event-stream` | |

### Fulfillment (UCP)

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| Fulfillment capability discovery | required | `dev.ucp.shopping.fulfillment` extends both `dev.ucp.shopping.checkout` and `dev.ucp.shopping.cart` in the latest profile, and is flagged in `orchestrator.capability_flags["dev.ucp.shopping.fulfillment"]` | `discovery_test::well_known_ucp_advertises_fulfillment_extension` |
| Fulfillment selection command | required | `SetFulfillmentSelection` cart command quotes shipping/pickup options for a destination and, when `selected_option_id` is provided, selects an option and adds its `amount_minor` into `total_minor` via `fulfillment_minor` | `orchestrator-core` fulfillment unit tests; `runner.rs` |
| REST fulfillment endpoint | required | `POST /api/v1/ucp/cart/:id/fulfillment` and `POST /api/v1/ucp/checkout/:id/fulfillment` accept a destination + optional `selected_option_id` and return the updated UCP cart envelope with a `fulfillment` object and `fulfillment_minor` | `api_integration_test::ucp_cart_fulfillment_quotes_and_selects_shipping_option` |
| Fulfillment wire shape | required | The `fulfillment` object on cart and checkout responses validates against UCP `2026-08-25` `shopping/types/fulfillment.json`: typed `destinations[]` (`shipping_address` / `business_location`), option `description` object and `totals[]` | `ucp_fulfillment_schema_test` suite |
| Unknown option rejected | required | Selecting an `selected_option_id` not present in the quoted options for the method type returns an error, not a silent no-op | `orchestrator-http` fulfillment tests |
| Fulfillment metrics | required | Fulfillment selection increments `cart_fulfillment_selection_total` and is recorded under the generic `cart_set_fulfillment` operation counter/latency histogram | `api_integration_test::ucp_cart_fulfillment_quotes_and_selects_shipping_option` (`/metrics` assertions) |

### Transport: REST

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| Cart commands | required | POST /api/v1/cart/commands accepts create_cart, add_item, update_item_qty, remove_item, apply_adjustment, get_cart, start_checkout | Integration tests, consumption-guide |
| UCP cart shim | required | POST/GET/PUT `/api/v1/ucp/cart` paths create, retrieve, update, and cancel carts with UCP envelopes | api_integration_test |
| UCP REST binding paths | required | Every operation in UCP `services/shopping/rest.openapi.json` is reachable relative to the advertised `/api/v1/ucp` endpoint: `/checkout-sessions` (+ `/{id}`, `/complete`, `/cancel`), `/carts` (+ `/{id}`, `/cancel`), `/catalog/{search,lookup,product}`, `/orders/{id}`. The older `/ucp/checkout` and `/ucp/cart` paths remain as aliases | `ucp_rest_binding_test` suite |
| UCP checkout lifecycle | required | Checkout sessions create/get/update/complete/cancel map to cart + checkout execute, and their envelopes name `dev.ucp.shopping.checkout` (not cart) as the root capability | `ucp_rest_binding_test::checkout_sessions_lifecycle_is_served_at_the_binding_paths` |
| Checkout execute | required | POST /api/v1/checkout/execute with cart_id, cart_version, payment_intent, idempotency_key returns transaction result | happy_path, authz tests |
| Payment lifecycle | required | POST /api/v1/payments/{capture,void,refund} with tenant_id, transaction_id, idempotency_key | API tests |
| Payment-handler registry | required | Discovery advertises handlers; `GET /api/v1/ucp/payment-handlers` lists/gets configured handlers | discovery tests |
| Auth and tenant isolation | required | Bearer auth in production; tenant_id and scope checks; cross-tenant idempotency isolation; carts are stamped with the caller's tenant at creation and cross-tenant read/mutate/cancel/checkout returns `403 TENANT_MISMATCH`; payment delegation and identity linking take the tenant from the auth context, not the body | authz_and_adapters, cross_tenant_idempotency, `cart_tenancy`, `honest_discovery_test::delegate_payment_refuses_a_tenant_the_caller_is_not` |
| UCP response bodies | required | Cart, checkout session and order bodies validate against UCP `2026-08-25` `shopping/{cart,checkout,order}.json`: line `item {id,title,price}` + `totals[]`, integer `totals[]` with one subtotal and one total, checkout `status` vocabulary + `links[]` + `ucp.payment_handlers`, order `checkout_id`, `fulfillment`, line `quantity` object and `status` | `ucp_response_schema_test` suite |

### Transport: A2A / MCP (adapter layer)

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| A2A envelope normalization | required | Incoming A2A envelope (capability + payload) normalizes to CheckoutRequest / CartCommand; same authz and idempotency rules apply | a2a_adapter tests |
| A2A-Version negotiation | required | Accept `A2A-Version` (`1.0`, `0.3`); reject unsupported with supported list | authz_and_adapters, discovery_test |
| Identity-linking envelope normalization | required | Incoming identity-linking envelope normalizes into identity-link request and rejects unsupported capabilities | `authz_and_adapters` |
| A2A order query envelope | required | `POST /api/v1/a2a/orders` accepts A2A envelope with `payload.order_id` and returns order details | api_integration_test |
| MCP dual-era tool server | required | Legacy `initialize` (`2024-11-05`/`2025-11-25`); modern `server/discover` + `MCP-Protocol-Version` / `_meta` for `2026-07-28` | orchestrator-mcp tests |
| MCP Streamable HTTP: Origin | required | `2026-07-28`: an `Origin` header not listed in `MCP_ALLOWED_ORIGINS` (default: none; `*` allows any) is refused with `403` and a JSON-RPC error without `id`, before authentication, on every MCP endpoint. Requests without `Origin` (server-side agents) are served | `mcp_transport_test::a_foreign_origin_is_refused_with_403_by_default`, `mcp_transport_test::a_listed_origin_is_served`, `mcp_transport_test::origin_is_checked_before_authentication`, `mcp_transport_test::a_request_without_origin_is_served`, `config::tests::mcp_allowed_origins_default_to_none_and_are_validated` |
| MCP Streamable HTTP: request headers | required | `2026-07-28`: `MCP-Protocol-Version` must be supported (`400`, `-32022` with `supported`/`requested`) and match `_meta` (`400`, `-32020`); `Mcp-Method` must equal `method` and `Mcp-Name` must equal `params.name` (`tools/call`, `prompts/get`) or `params.uri` (`resources/read`), Base64 sentinel form decoded; missing or different → `400`, `-32020` | `mcp_transport_test` suite |
| MCP Streamable HTTP: responses | required | `2026-07-28`: unknown method → `404`, `-32601`; notifications → `202`, no body; results carry `resultType`, list/discovery results `ttlMs` and `cacheScope`; `GET`/`DELETE` → `405`; no `Mcp-Session-Id` issued | `mcp_transport_test::a_modern_unknown_method_is_404_with_32601`, `mcp_transport_test::a_notification_is_accepted_with_202_and_no_body`, `mcp_transport_test::a_conforming_modern_request_is_served_as_a_complete_cacheable_result`, `mcp_transport_test::get_and_delete_are_405` |
| MCP Streamable HTTP: back-compat | required | `2025-11-25`, `2024-11-05` and version-less requests need no `Mcp-Method`/`Mcp-Name`, keep HTTP `200` for unknown methods and undecorated results; a client `Mcp-Session-Id` is ignored | `mcp_transport_test::legacy_clients_need_no_mcp_method_or_name`, `mcp_transport_test::a_legacy_unknown_method_keeps_its_200`, `mcp_transport_test::a_session_id_from_a_legacy_client_is_ignored` |
| MCP tool definitions | required | All facade operations exposed as MCP tools with JSON Schema input definitions, including `set_fulfillment_selection` (quote-only when `selected_option_id` is omitted). See [MCP binding](../mcp-binding.md) | `tools::tests::tools_list_includes_set_fulfillment_selection`, `tools::tests::set_fulfillment_selection_with_an_option_prices_the_cart` |
| MCP resource definitions | required | `order://{id}` and `cart://{id}` resources readable via `resources/read` | orchestrator-mcp tests |
| MCP endpoint in discovery | required | `/.well-known/ucp` → `orchestrator.mcp_endpoint` and `orchestrator.mcp_supported_versions` | discovery tests |
| A2A 1.0 Agent Card | required | `GET /.well-known/agent-card.json` carries every required AgentCard field, one `HTTP+JSON` interface at `/api/v1/a2a` with `protocolVersion: 1.0`, only the skills this deployment can run, and Bearer `securitySchemes`/`securityRequirements` when auth is required; linked from `/.well-known/ucp` as `orchestrator.a2a_agent_card` | `a2a_binding_test::the_agent_card_has_every_required_field`, `a2a_binding_test::the_agent_card_lists_only_skills_this_deployment_can_run`, `a2a_binding_test::the_agent_card_declares_bearer_auth_when_the_deployment_requires_it` |
| A2A 1.0 SendMessage (HTTP+JSON) | required | `POST /api/v1/a2a/message:send` requires `A2A-Version: 1.0`, takes a `ROLE_USER` message whose DataPart carries a capability envelope, runs it through the same normalizers and policy as `/a2a/*`, and replies `application/a2a+json` with a `ROLE_AGENT` message (contextId preserved). Errors are `google.rpc.Status` with `ErrorInfo` (`VERSION_NOT_SUPPORTED`, `INVALID_PARAMS`, `UNSUPPORTED_OPERATION`, `TASK_NOT_FOUND`) | `a2a_binding_test` suite |
| A2A task operations | required | The agent never creates tasks, so `GetTask` and `CancelTask` return `404 TASK_NOT_FOUND` | `a2a_binding_test::tasks_are_never_created_so_task_operations_report_not_found` |
| A2A streaming, push notifications, extended card, JSON-RPC/gRPC bindings, card signatures | not_supported_yet | Declared `false`/absent in the Agent Card | conformance review |
| Delegated capability in handoff | optional | A2AHandoffProfile carries protocol, selected profile version, delegated_capability, and supported profile versions | adapters.rs, authz_and_adapters |

### ACP (Agentic Commerce Protocol)

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| API-Version header | required | Require `API-Version: 2026-04-17`; mismatch/missing returns error with `supported_versions` | api_integration_test |
| Mandatory Idempotency-Key header | required | Every mutating ACP route (`checkout_sessions` create/update/complete/cancel, `delegate_payment`, `carts` create/update/cancel) requires a non-empty `Idempotency-Key` header; missing/blank returns `400` with `code: idempotency_key_required`; the key is echoed on success | `acp_rest_binding_test::headers_are_required_and_errors_are_acp_errors`, `api_integration_test::acp_delegate_payment_requires_an_idempotency_key` |
| Checkout session bodies (2026-04-17) | required | `POST /checkout_sessions` (`201`), `GET` and `POST /checkout_sessions/{id}` (update; `PUT` kept) take `CheckoutSessionCreateRequest` / `CheckoutSessionUpdateRequest` and return `CheckoutSession`, all validated against the vendored `2026-04-17` schema; items are `{ id }` units; tenant from authentication, merchant `UCP_DEFAULT_MERCHANT_ID`; earlier non-ACP fields are `invalid_payload` | `acp_rest_binding_test::create_returns_201_and_a_checkout_session`, `acp_rest_binding_test::get_and_update_return_checkout_sessions`, `acp_rest_binding_test::a_pre_2026_04_17_body_is_an_invalid_request`, `acp_rest_binding_test::without_a_default_merchant_a_session_is_refused`, `acp_rest_binding_test::the_tenant_comes_from_authentication` |
| Complete session | required | `POST .../complete` takes `CheckoutSessionCompleteRequest` (`payment_data.handler_id`, `instrument.credential.token`), pays the session total under the `Idempotency-Key`, and returns `CheckoutSessionWithOrder`; same key replays, a key spent on another session is `422 idempotency_conflict` | `acp_rest_binding_test::complete_returns_the_session_with_its_order_and_replays_by_key` |
| Cancel session | required | Optional `CancelSessionRequest` body; a canceled session is `405 session_not_cancelable` | `acp_rest_binding_test::cancel_takes_an_optional_body_and_refuses_a_second_cancel` |
| ACP errors | required | Checkout session and cart failures are ACP `Error` bodies (`type`, `code`, `message`, `param`) with the matching status (`404 session_not_found`, `403 forbidden`, `405`, `422`, ...) | `acp_rest_binding_test::headers_are_required_and_errors_are_acp_errors`, `acp_rest_binding_test::an_unknown_session_is_404_session_not_found` |
| ACP REST metrics | required | `orchestrator_operation_calls_total` / `_latency_seconds` with `operation="acp_rest_<operation>"`, `status` = `success` or the ACP error code, plus the `acp_checkout_session_*_total` / `acp_cart_*_total` counters | `acp_rest_binding_test::rest_calls_are_counted_timed_and_errors_labelled_by_code` |
| Delegate payment | optional | `POST /api/v1/acp/delegate_payment` calls the configured PSP delegation adapter and returns the PSP's delegated token (never the caller's own); returns `501` with `code: NOT_CONFIGURED` when `PAYMENT_DELEGATION_BASE_URL` is unset | `honest_discovery_test::delegate_payment_returns_the_psp_token_when_configured`, `honest_discovery_test::delegate_payment_returns_501_when_no_psp_delegation_is_configured` |
| Cart Capability | required | `POST/GET/PUT /api/v1/acp/carts` (+ `POST .../cancel`) take `CartCreateRequest` / `CartUpdateRequest` and return `Cart` (validated against the vendored `schema.cart.json`), `cart_`-prefixed ids, priced in `UCP_CATALOG_CURRENCY` (`400 currency_required` when unset); `PUT` replaces the contents; a canceled cart is `404 not_found` | `acp_rest_binding_test::cart_lifecycle_uses_the_acp_cart_shapes`, `acp_rest_binding_test::a_cart_needs_a_configured_currency` |
| Discovery document | required | `GET /.well-known/acp.json` returns `protocol` (name/version/supported_versions), `api_base_url`, `transports` (`rest`, `mcp`), and `capabilities.services` with `checkout` and `carts`; `delegate_payment` appears only when a delegation adapter is configured | `discovery_test::well_known_acp_returns_200_and_manifest`, `honest_discovery_test::acp_discovery_hides_delegate_payment_until_a_psp_is_configured` |
| Discovery advertisement (UCP) | required | `/.well-known/ucp` → `orchestrator.acp_discovery` points at `/.well-known/acp.json` (the `2026-04-08` profile still lists a `transport: acp` binding) | `discovery_test::discovery_advertises_acp_signing_and_payment_handlers` |
| ACP MCP transport binding: tools | required | `POST /api/v1/acp/mcp` serves exactly the five tools of the vendored `spec/2026-04-17/openrpc/openrpc.agentic_checkout.json`; `inputSchema` = the OpenRPC params with every `$ref` bundled into the tool's `$defs`, `outputSchema` = the result schema. Delegate payment stays REST-only, as the binding scopes it out | `acp_mcp_binding_test::tools_list_matches_the_openrpc_methods_with_bundled_schemas`, `acp_mcp_binding_test::the_input_schemas_accept_the_official_examples` |
| ACP MCP transport binding: lifecycle | required | create, get, update, complete and cancel run the shared `run_acp_*` code of the REST binding; results are the ACP `CheckoutSession` / `CheckoutSessionWithOrder` (validated against the vendored `2026-04-17` schema), also given as MCP `structuredContent` and `content[]`; sessions are readable over REST | `acp_mcp_binding_test::checkout_lifecycle_returns_acp_sessions_and_an_order`, `acp_mcp_binding_test::a_session_created_over_mcp_is_readable_over_rest`, `acp_mcp_binding_test::cancel_is_idempotent_and_takes_an_optional_payload` |
| ACP MCP transport binding: inputs | required | `meta.api_version` negotiated like `API-Version`; `payload` validated against the ACP request schema (`invalid_request` / `invalid_payload` with a JSONPath `param`); merchant from `meta.merchant_id`, else `UCP_DEFAULT_MERCHANT_ID`, else `merchant_required` | `acp_mcp_binding_test::a_payload_that_breaks_the_acp_schema_is_an_invalid_request`, `acp_mcp_binding_test::an_unsupported_api_version_lists_the_supported_ones`, `acp_mcp_binding_test::without_a_merchant_the_session_is_refused` |
| ACP MCP transport binding: idempotency | required | complete replays by `meta.idempotency_key`, or by session when absent; a key spent on another session is `idempotency_conflict`; cancel is idempotent | `acp_mcp_binding_test::completing_again_with_the_same_key_replays_the_order`, `acp_mcp_binding_test::completing_without_a_key_is_still_idempotent_per_session`, `acp_mcp_binding_test::a_key_spent_on_another_session_is_an_idempotency_conflict` |
| ACP MCP transport binding: errors and tenancy | required | ACP errors are JSON-RPC `-32000` with a schema-valid ACP `Error` in `data`; malformed calls `-32602`; another tenant's session `forbidden`; MCP server auth failures are HTTP `401` | `acp_mcp_binding_test::an_unknown_session_is_session_not_found`, `acp_mcp_binding_test::malformed_tool_calls_are_invalid_params`, `acp_mcp_binding_test::another_tenants_session_is_forbidden`, `acp_mcp_binding_test::a_caller_without_credentials_is_refused_at_the_mcp_server` |
| ACP MCP transport binding: discovery | required | `/.well-known/acp.json` lists `transports: ["rest", "mcp"]` and validates against the vendored `DiscoveryResponse` schema; the endpoint URL is out of band, as ACP specifies | `acp_mcp_binding_test::acp_discovery_lists_the_mcp_transport` |
| ACP MCP transport binding: metrics | required | `orchestrator_operation_calls_total` / `_latency_seconds` with `operation="acp_mcp_<tool>"`, `status` = `success` or the ACP error code | `acp_mcp_binding_test::tool_calls_are_counted_timed_and_errors_labelled_by_code` |
| Delegate payment body (2026-04-17) | not_supported_yet | `POST /api/v1/acp/delegate_payment` keeps its earlier token-exchange body. The `2026-04-17` `DelegatePaymentRequest` carries raw card data (`payment_method.number`) and an `allowance`, which is the PSP's vault API: a merchant-side orchestrator should not receive card numbers | conformance review |
| AP2 / MPP on ACP complete | not_supported_yet | `2026-04-17` `PaymentData` has no room for the earlier `payment_method_type`, `ap2_consent_proof` and `mpp_*` fields, so ACP completes pay by handler token only; AP2 and MPP stay on `/api/v1/checkout/execute` | conformance review |
| Idempotent replay of create/update/cancel | not_supported_yet | `Idempotency-Key` is required and echoed on every mutating route, but only complete replays a stored outcome (`Idempotent-Replayed` is never sent); a retried create makes a new session | conformance review |
| Feed API | not_supported_yet | Agent-hosted feed push is out of scope for merchant middleware | conformance review |
| Native Orders enrichment | not_supported_yet | ACP's order-enrichment fields (carrier tracking, fulfillment events pushed back into ACP orders) are not implemented; order data remains orchestrator-native via `/api/v1/orders` and `/api/v1/ucp/orders` | conformance review |
| Delegate Authentication (3DS2) | not_supported_yet | ACP delegate-authentication flow (step-up/3DS2 challenge delegation during `delegate_payment`) is not implemented; only token-based delegate payment is supported | conformance review |

### Decisions where the specs are silent

Choices made where MCP `2026-07-28` or ACP `2026-04-17` leave the behaviour open, each the conservative one (fail closed, keep existing clients working, advertise only what is served):

| Topic | Decision |
|---|---|
| MCP request without `Origin` | Served: server-side agents send none. A present `Origin` must be listed in `MCP_ALLOWED_ORIGINS` (default: none); same-origin is not trusted, as DNS rebinding controls `Host` |
| MCP request without `MCP-Protocol-Version` | Treated as a pre-`2025-06-18` client and served as before (the spec allows it), unless `_meta` names a version, which is `400`, `-32020` |
| MCP notification headers | Not defined by the revision: a notification is held only to the headers it sends |
| MCP cache hints | `ttlMs: 300000`, `cacheScope: "private"` on list/discover results (they depend on credentials); `ttlMs: 0` on `resources/read` |
| ACP merchant | ACP has no merchant field: `meta.merchant_id` (MCP only), else `UCP_DEFAULT_MERCHANT_ID`, else `merchant_required` |
| ACP cart currency | ACP lets the seller choose: `UCP_CATALOG_CURRENCY`, else `currency_required` |
| ACP canceled cart | ACP carts have no status, so a canceled cart is `404 not_found` |
| ACP MCP complete without `meta.idempotency_key` | The session id is the key (`acp-mcp-complete:{id}`), so a retry replays instead of paying twice |
| ACP MCP results | The `CheckoutSession` is the `result` (ACP) and is repeated as `structuredContent` and `content[]` (MCP) |
| ACP payload fields without a backend | `fulfillment_details`, `selected_fulfillment_options`, `discounts`, `intent_trace`, `buyer` on create/update are validated, then ignored; purchase-order payments are `unsupported_payment_method` |
| ACP payment declined | `402`, `processing_error` / `payment_declined` |
| ACP REST session update | `POST` as specified; the earlier `PUT` stays as an alias |

### Order Query API

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| Order retrieval by ID | required | `GET /api/v1/orders/:id` returns order with tenant isolation | api_integration_test |
| Tenant-scoped order listing | required | `GET /api/v1/orders` returns orders for the authenticated tenant, most recent first | api_integration_test |
| OrderStore list_by_tenant | required | All store implementations (InMemory, FileBacked, Postgres) support `list_by_tenant` | order.rs tests |

### Webhook Event Delivery

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| Webhook registration | required | `POST /api/v1/webhooks` registers a webhook with URL, secret, and optional event filter | api_integration_test |
| Webhook listing | required | `GET /api/v1/webhooks` returns tenant-scoped webhook registrations | api_integration_test |
| Webhook unregistration | required | `DELETE /api/v1/webhooks/:id` removes a webhook | api_integration_test |
| HMAC-SHA256 signing | required | WebhookDeliverer signs payloads with `X-Webhook-Signature` using the registration secret | webhooks.rs HMAC test |
| RFC 9421 signed webhooks (UCP) | required when signing keys are configured | With UCP signing keys configured, every delivery also carries `Content-Digest` and an RFC 9421 `Signature-Input`/`Signature` (`sig1`) by the active key, covering `@method`, `@authority`, `@path`, `@query` (when present), `content-digest` and `content-type`. It verifies against the discovery `keys[]` JWK. A delivery that cannot be signed is not sent and counts `webhook_signing_failure_total` | `signed_webhooks::webhooks_carry_signatures_verifiable_with_the_published_keys`, `ucp_signing::a_signed_webhook_verifies_under_the_published_keys`, `ucp_signing::a_signed_webhook_covers_the_query_when_the_url_has_one`, `webhook_delivery_metrics_test::a_configured_signer_adds_message_signatures_beside_the_hmac`, `webhook_delivery_metrics_test::a_delivery_that_cannot_be_signed_is_not_sent_unsigned` |
| Outbox delivery via webhooks | required | `WebhookDeliverer` implements `OutboxDeliverer` and delivers to matching registrations **of the tenant that owns the event**; the topic lookup is tenant-scoped in every store | `webhooks.rs::a_topic_lookup_never_crosses_tenants`, `webhook_delivery_metrics_test::another_tenants_endpoint_is_not_called` |

### Catalog

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| Catalog item lookup | required | `GET /api/v1/catalog/items/:id` and `POST /api/v1/ucp/catalog/product` return catalog item details | api_integration_test |
| Catalog batch lookup | required | `POST /api/v1/ucp/catalog/lookup` returns found products and UCP `messages` for misses | api_integration_test |
| Catalog search | required | `POST /api/v1/ucp/catalog/search` returns matching products through provider-backed search | api_integration_test, catalog_http_test |
| Discovery capability | required | Latest discovery advertises `dev.ucp.shopping.catalog.lookup` and `dev.ucp.shopping.catalog.search` | discovery_test |

### AP2 (Agent Payments Protocol)

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| Payment intent fields | required | CheckoutRequest.payment_intent accepts payment_handler_id and ap2_consent_proof; validation rejects empty handler_id when provided | contract.rs, validation.rs, authz_and_adapters |
| AP2 metadata extraction | required | extract_ap2_metadata(request) returns handler_id and consent_proof for logging/audit without PII | adapters.rs, pii.rs, authz_and_adapters |
| Mandate/credential verification (strict mode) | required when AP2 mode enabled | When AP2_STRICT=1: verify structured consent proof fields, signature presence, issuer trust policy, expiry, and payment_handler binding; reject on invalid or missing required artifacts | ap2_verification tests |
| AP2 0.2 HNP open/closed mandates | required | Open mandate (`mandate.checkout.open.1`) + closed payment mandate with amount/currency constraints; fail closed on constraint mismatch | authz_and_adapters |
| Replay protection for mandates | required | Mandate ID deduplication prevents AP2 consent proof replay until mandate expiry | `authz_and_adapters` replay test; runtime `MandateDedupeStore` |

### MPP (Machine Payments Protocol)

| Capability | Status | Acceptance Criteria | Evidence |
|-------------|--------|---------------------|----------|
| Payment intent MPP fields | required | `CheckoutRequest.payment_intent` accepts `payment_method_type="mpp"`, `mpp_method`, and `mpp_intent`; MPP credentials are supplied in `token_or_reference` | `contract.rs`, `validation.rs`, `authz_and_adapters` |
| MPP metadata extraction for audit | required | Adapter extraction provides method/intent metadata without exposing credential payloads in logs | `adapters.rs`, `authz_and_adapters` |
| MPP capability flag in discovery | required | Discovery capability flags include `dev.ucp.payments.mpp=true` for staged rollout signaling | `ucp_mapping.rs`, `discovery_test` |
| Downstream payment adapter forwarding hints | optional | HTTP payment adapter forwards MPP context to downstream payment services (`X-Payment-Method`, `X-Mpp-Method`, `X-Mpp-Intent`) when payment method is MPP | `integration-adapters/src/payment.rs`, `adapters_http_test` |
| Payment challenge binding primitives | optional | `MppChallenge` binds with HMAC-SHA256 over the published draft-httpauth-payment vectors; credentials and receipts encode/decode as base64url JCS | `orchestrator-api/src/mpp.rs`, `mpp_wire` |
| `402` Payment challenge on checkout | optional | With `MPP_CHALLENGE_SECRET` set, an MPP `POST /api/v1/checkout/execute` without a credential gets `402`, `Cache-Control: no-store`, an RFC 9457 `payment-required` problem, and `WWW-Authenticate: Payment`. The challenge is bound to realm, method, intent, a `charge` request (`amount` string, lowercase `currency`), `expires`, the body's RFC 9530 digest, `header="Payment-Authorization"` and a nonce in `opaque`. Unconfigured, MPP checkouts are not challenged | `mpp_checkout_test::an_mpp_checkout_without_a_credential_is_challenged`, `mpp_checkout_test::without_a_challenge_secret_mpp_checkout_is_not_challenged`, `mpp_checkout_test::other_payment_methods_are_not_challenged` |
| Credential verification and single use | optional | The credential is read only from `Payment-Authorization` (one header, else `400`). Its echoed challenge must match this request and verify under the secret; an unexpired, unused `id` is claimed once in the persisted replay store. Refusals are `402` with a fresh challenge: `malformed-credential`, `invalid-challenge` (edited, other body, reused), `payment-expired`, `verification-failed` (provider refused the proof) | `mpp_checkout_test::a_credential_is_accepted_only_once`, `…::a_credential_cannot_pay_for_a_different_request`, `…::an_edited_challenge_is_refused`, `…::an_expired_challenge_is_refused`, `…::a_malformed_credential_is_refused_with_a_fresh_challenge`, `…::a_declined_proof_is_refused_with_a_fresh_challenge` |
| `Payment-Receipt` | optional | A completed MPP checkout carries `Payment-Receipt` (`status: success`, `method`, RFC 3339 `timestamp`, `reference`, `challengeId`) and `Cache-Control: private`; errors never carry one. Metrics: `mpp_challenge_issued_total`, `mpp_receipt_issued_total`, `mpp_credential_rejected_<problem>_total`, `mpp_credential_check` operation latency | `mpp_checkout_test::a_valid_credential_completes_checkout_with_a_receipt`, `mpp_checkout_test::challenges_receipts_and_rejections_are_counted` |
| MPP on UCP/ACP complete, A2A and MCP | not_supported_yet | Those transports carry payment in their own models (UCP payment handlers, ACP delegate payment, A2A DataParts), not in an HTTP auth scheme; only REST checkout issues `Payment` challenges. The MCP transport draft (`_meta` credentials) is not implemented | conformance review |

## Acceptance Criteria (Summary)

1. **Discovery**: A client can GET `/.well-known/ucp` and learn UCP profile, ACP/MCP/A2A/AP2 version metadata, signing keys, and payment handlers; every advertised capability is implemented.
2. **REST / UCP / ACP**: Cart, checkout lifecycle, catalog, order, payment, and ACP session/cart endpoints behave as documented; auth and tenant checks enforced; ACP POST routes require `Idempotency-Key`; ACP discovery is published at `/.well-known/acp.json`.
3. **A2A/MCP**: Adapter layer converts A2A (and MCP dual-era) requests into domain types and executes via the same facade; policy and idempotency unchanged.
4. **AP2 0.2**: Payment intent carries AP2 fields; strict mode verifies closed and optional open (HNP) mandates with constraint binding.
5. **MPP**: Payment intent can carry MPP method metadata; discovery advertises MPP capability flag; with a challenge secret configured, REST checkout runs the `402` `Payment` challenge / credential / receipt flow.

## Machine-Readable Conformance (for CI)

Conformance is asserted by the following tests; CI runs them in the "Conformance (discovery, REST binding, signatures, A2A, AP2, MPP)" step:

- `cargo test -p orchestrator-http --test discovery_test` — discovery endpoint, advertised capabilities, capability-route parity, A2A/ACP routes
- `cargo test -p orchestrator-http --test ucp_profile_schema_test` — `/.well-known/ucp` validates against the official UCP `2026-08-25` business profile schema; profile rules the schema cannot express
- `cargo test -p orchestrator-http --test ucp_response_schema_test` — cart, checkout and order bodies validate against the official UCP schemas
- `cargo test -p orchestrator-http --test ucp_fulfillment_schema_test` — fulfillment objects validate against the official UCP fulfillment schema
- `cargo test -p orchestrator-http --test ucp_rest_binding_test` — every UCP REST binding operation is routed at its spec path
- `cargo test -p orchestrator-http --test ucp_mcp_binding_test` — UCP's MCP binding: tools match the official OpenRPC, results validate against the UCP schemas, idempotency, tenancy, error mapping, discovery, metrics
- `cargo test -p orchestrator-http --test ucp_signature_test` and `cargo test -p orchestrator-api --test ucp_signing` — RFC 9421 signatures, Content-Digest, ES256/Ed25519, UCP error codes, RFC 9421 test vector
- `cargo test -p orchestrator-api --test signed_webhooks` — webhook deliveries verify against the discovery JWKs
- `cargo test -p orchestrator-http --test a2a_binding_test` — A2A 1.0 Agent Card, `SendMessage`, task operations, error shape
- `cargo test -p orchestrator-api --test authz_and_adapters` — authz, AP2 0.2 HNP, A2A version negotiation, AP2 strict mode
- `cargo test -p orchestrator-http --test mpp_checkout_test` — MPP `402` challenge, credential binding and single use, receipts, problem types
- `cargo test -p orchestrator-mcp` — MCP dual-era discover / version errors / legacy initialize
- `cargo test -p orchestrator-http --test acp_rest_binding_test` — ACP REST checkout sessions and carts against the `2026-04-17` schemas: bodies, errors, idempotency, tenancy, metrics
- `cargo test -p orchestrator-http --test acp_mcp_binding_test` — ACP's MCP binding: tools match the official OpenRPC, results and errors validate against the ACP `2026-04-17` schemas, idempotency, tenancy, discovery, metrics
- `cargo test -p orchestrator-http --test mcp_transport_test` — MCP `2026-07-28` Streamable HTTP rules (Origin, `Mcp-Method`/`Mcp-Name`, status codes, back-compat) on every MCP endpoint

CI must pass these before claiming alignment in release notes.
