# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.14.1] - 2026-12-23

UCP platforms can turn a cart into a checkout by `cart_id`. Create Checkout ignored it before, on every binding. Protocol targets are unchanged: UCP `2026-08-25`, A2A `1.0`, MCP `2026-07-28`, ACP `2026-04-17`, AP2 `0.2`.

### Upgrading

1. **From 0.14.0:** no migration, configuration or provider contract changes. Pull `ghcr.io/ancientice/commerce-orchestrator-api:0.14.1`.
2. **UCP clients that already send `cart_id`:** the checkout now has that cart's id and contents, not a new checkout built from the request's `line_items`.

### Changed

- **Dependencies refreshed.** `ecdsa`, `pin-project-lite`, `serde`, `serde_core` and `serde_derive` move off versions that were yanked from crates.io.

### Fixed

- **UCP Create Checkout honours `cart_id`.** It was ignored on every binding: a request with `cart_id` and empty `line_items`, the UCP specification's own example, got a new empty checkout, and one with `cart_id` alone was refused for a missing `currency`. The checkout is now the cart's, overlapping fields are ignored, and converting a cart again returns its existing checkout, over REST, MCP and A2A. New counters: `ucp_checkout_from_cart_total`, `ucp_checkout_from_cart_existing_total`.

## [0.14.0] - 2026-12-07

Retries are safe across replicas, and catalog search pages and filters. ACP REST answers a retried request with its first response, as ACP `2026-04-17` specifies, and UCP A2A replays a retried `messageId` from any replica; both use a new response replay store in memory, on disk or in Postgres. UCP catalog search applies `filters` and cursor `pagination`, an unknown catalog item is now "not found" instead of a server error, and a catalog outage is reported as one. Protocol targets are unchanged: UCP `2026-08-25`, A2A `1.0`, MCP `2026-07-28`, ACP `2026-04-17`, AP2 `0.2`.

### Upgrading

1. **PostgreSQL:** run the migration Job before rolling the new image. Migration `0014_response_replay` stores ACP REST responses for `Idempotency-Key` replay and UCP A2A replies by `messageId`.
2. **UCP catalog search clients:** search now returns 10 products per page unless you send `pagination.limit` (up to 100). Follow `pagination.cursor` while `has_next_page` is true to read every match.
3. **Catalog services:** answer `404` on `GET /items/{item_id}` for an unknown item. Any other failure is now reported to agents as `503 CATALOG_UNAVAILABLE` rather than "item not found". Items may carry an optional `categories` list for search filters.
4. **Images:** pull `ghcr.io/ancientice/commerce-orchestrator-api:0.14.0`.

### Added

- **UCP catalog search filters and pagination.** `POST /api/v1/ucp/catalog/search` and the `search_catalog` MCP tool now apply `filters.categories` (any listed category) and `filters.price` (`min`/`max`, inclusive), and return one page at a time: `pagination.limit` (default 10, at most 100), `has_next_page`, `total_count` and an opaque `cursor` for the next page, bound to the query and filters. A bad `limit` or cursor is `400 INVALID_LIMIT` / `INVALID_CURSOR` on REST and `-32602` over MCP. Products show their categories. New counters: `ucp_catalog_search_filtered_total`, `ucp_catalog_search_next_page_total`, `ucp_catalog_search_invalid_cursor_total`, `ucp_catalog_search_invalid_limit_total`.
- **Catalog items can carry `categories`.** The field is optional in the catalog provider contract (`CatalogItem.categories`) and in the provider API's item JSON, so existing catalog services keep working.
- **UCP A2A `messageId` replay across replicas.** Replies to mutating UCP A2A messages are kept 24 hours in the runner's response replay store (memory, `PERSISTENCE_PATH` or Postgres) instead of a per-process cache of the last 10,000 messages, so a retry that reaches another replica is answered with the first reply. A retry while the first copy still runs is `409` `IDEMPOTENCY_IN_FLIGHT` (new counter `a2a_ucp_in_flight_total`).
- **ACP REST idempotent replay.** Create, update, complete and cancel of checkout sessions and carts now run once per `Idempotency-Key`, scoped to the caller's tenant and the operation. A retry with the same request gets the stored response with `Idempotent-Replayed: true`; the same key with another request is `422 idempotency_conflict`; a retry while the first is still running is `409 idempotency_in_flight` with `Retry-After`. Failed requests do not spend their key. Responses are kept 24 hours in memory, in `PERSISTENCE_PATH` (`response_replay.json`) or in Postgres, so replicas share them. New counters: `acp_rest_idempotent_replay_total`, `acp_rest_idempotency_conflict_total`, `acp_rest_idempotency_in_flight_total`.

### Changed

- **UCP catalog search returns 10 products per page by default** instead of every match, as UCP requires a default page size. Send `pagination.limit` (up to 100) and follow `pagination.cursor` to read further.

### Fixed

- **An unknown catalog item is "not found", not a server error.** Adding or looking up an item the catalog does not have answered `500 RUNNER_ERROR` (A2A `-32603`) on every binding. It is now `404 ITEM_NOT_FOUND` on REST, a UCP `not_found` message over MCP and A2A, and ACP `400 invalid_request` / `not_found`.
- **A catalog outage is no longer reported as a missing item.** The catalog HTTP adapter mapped every failure (timeouts, an open circuit, error statuses, unreadable bodies) to "item not found". Only a `404` for the item means that now; anything else is `503 CATALOG_UNAVAILABLE` (ACP `service_unavailable`, A2A `-32000` with HTTP `503`). New counters `catalog_item_not_found_total` and `catalog_unavailable_total`.
- **A retried ACP create no longer makes a second checkout session or cart**, and a retried cancel answers with the canceled session instead of `405`.

### Security

- **serde_json 1.0.157** fixes RUSTSEC-2026-0649 (`RawValue` from a map skipped JSON validation) and RUSTSEC-2026-0650 (stack overflow parsing a `Value` from untrusted input), both published 2026-12-06.

## [0.13.0] - 2026-12-01

One checkout, every agent transport. UCP now runs over MCP and A2A as well as REST, ACP runs over MCP, A2A gains streaming and a JSON-RPC binding, and every MCP endpoint follows the `2026-07-28` Streamable HTTP rules. UCP platforms can be negotiated against their own profiles, checkouts can pause for 3DS2 step-up (UCP `actions[]` and ACP delegated authentication), and MPP payments work over MCP. The release also ships a multi-arch image on GHCR, a Helm chart, MCP Registry metadata and a documentation site at <https://ancientice.github.io/commerce-orchestrator-api/>. ACP REST moves to the exact `2026-04-17` bodies, which is breaking for ACP REST clients. Protocol targets are unchanged: UCP `2026-08-25`, A2A `1.0`, MCP `2026-07-28`, ACP `2026-04-17`, AP2 `0.2`.

### Upgrading

1. **ACP REST clients:** request and response bodies on `/api/v1/acp/checkout_sessions` and `/api/v1/acp/carts` change to ACP `2026-04-17`. The field-by-field list is under **Changed**.
2. **PostgreSQL:** run the migration Job before rolling the new image. Migration `0013_checkout_authentication` stores checkouts paused for 3DS2.
3. **Standard UCP and ACP agents** send no merchant or currency. Set `UCP_DEFAULT_MERCHANT_ID`, and `UCP_CATALOG_CURRENCY` for UCP catalog prices and ACP carts. A UCP REST request with neither a body `merchant_id` nor the default now answers `400 MERCHANT_REQUIRED` (was `BAD_REQUEST`).
4. **Browser-based MCP clients:** list their origins in `MCP_ALLOWED_ORIGINS`. A request carrying an `Origin` header that is not listed is refused; server-side agents send none and are unaffected.
5. **Optional:** `UCP_PROFILE_NEGOTIATION` (`off` by default, `lenient` or `strict`) and `PAYMENT_AUTHENTICATION_ENABLED` (when your payment service implements 3DS2 step-up).
6. **Images:** pull `ghcr.io/ancientice/commerce-orchestrator-api:0.13.0` instead of building your own, or install with the Helm chart in `deploy/helm/commerce-orchestrator`.

### Added

- **Demo catalog in development mode**: a local `orchestrator-server` started without `ENV=production` now serves three priced demo items (`demo-tee`, `demo-mug`, `demo-cap`), so the README quick start runs from catalog search to a completed order with plain `curl`. Previously the development catalog was empty and nothing could be added to a cart. A test runs the real binary through that flow, including the idempotent replay.
- **Documentation site** at <https://ancientice.github.io/commerce-orchestrator-api/>: the guides in `docs/` built as an mdBook with search and rendered Mermaid diagrams, published to GitHub Pages by `.github/workflows/pages.yml`. Every link and anchor is checked on each pull request that touches the docs.
- **New guides**: getting started (clone to a running server in about ten minutes), architecture (crates, request flow, cart and checkout state machines, idempotency, outbox and signing) and an FAQ.
- **Provider OpenAPI spec**: `docs/providers/openapi.yaml` describes, as OpenAPI 3.1, every endpoint the orchestrator calls on your catalog, pricing, tax, geo, payment and receipt services and the optional fulfillment, delegation and identity linking services. A test drives the real adapters against it, so the spec fails CI if it drifts from what is sent.
- **Published container image.** Each release tag now publishes `ghcr.io/ancientice/commerce-orchestrator-api` for `linux/amd64` and `linux/arm64`, tagged with the version and `latest`, with an SPDX SBOM and SLSA build provenance attached (`gh attestation verify oci://ghcr.io/ancientice/commerce-orchestrator-api:<version> --repo AncientiCe/commerce-orchestrator-api`). The workflow refuses a tag that does not match the `Cargo.toml` version. Try it with `docker run --rm -p 8080:8080 -e ENV=development -e PERSISTENCE_PATH=/tmp/data ghcr.io/ancientice/commerce-orchestrator-api:<version>`.
- **Helm chart** at `deploy/helm/commerce-orchestrator`, equivalent to the Kubernetes manifests: Deployment, Service, ConfigMap, a Secret or an `existingSecret`, HPA, PodDisruptionBudget, NetworkPolicy, an optional ServiceMonitor, and the migration Job as a `pre-upgrade` hook. In production it refuses to render without a database URL, an auth secret and a signing key. See [deployment](https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/deploy/README.md#helm).
- **MCP Registry metadata.** `server.json` describes the MCP endpoint for the [MCP Registry](https://registry.modelcontextprotocol.io) as `io.github.AncientiCe/commerce-orchestrator`: the OCI image, and a per-merchant remote at `https://{orchestrator_host}/api/v1/mcp/message`.
- **UCP MCP binding**: UCP platforms that speak MCP can drive checkout, cart, catalog and order through `POST /api/v1/ucp/mcp`, which implements UCP `2026-08-25` `services/shopping/mcp.openrpc.json` (`create_checkout`, `get_checkout`, `update_checkout`, `complete_checkout`, `cancel_checkout`, `create_cart`, `get_cart`, `update_cart`, `cancel_cart`, `get_order`, `search_catalog`, `lookup_catalog`, `get_product`). `/.well-known/ucp` lists it as the `mcp` transport of `dev.ucp.shopping`. Tool definitions come from the official OpenRPC file, results validate against the UCP schemas, and the tools share their code with the REST binding. The native MCP server at `/api/v1/mcp/message` is unchanged. See [MCP binding](https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/docs/mcp-binding.md#ucps-mcp-binding).
- **`UCP_DEFAULT_MERCHANT_ID`**: UCP carts and checkouts (REST and MCP) no longer need the non-UCP `merchant_id` field when this is set; a body `merchant_id` still wins. Without either, the error is now `400 MERCHANT_REQUIRED` (was `BAD_REQUEST`).
- **`UCP_CATALOG_CURRENCY`**: currency for UCP catalog prices when the request has no `context.currency`.
- **UCP platform profile negotiation** (`UCP_PROFILE_NEGOTIATION=off|lenient|strict`, default `off`): the UCP REST binding (`UCP-Agent` header) and MCP binding (`meta["ucp-agent"].profile`) fetch the platform's profile over hardened HTTPS (public addresses only, no redirects, timeouts, 256 KiB cap), cache it for its `max-age` (60 s to 1 h), check its `ucp.version`, and list only the negotiated capability intersection in each response's `ucp` envelope. `strict` refuses with UCP's `invalid_profile_url` (400), `profile_unreachable` (424), `profile_malformed` (422), `version_unsupported` (422) and `capabilities_incompatible`; `lenient` counts failures and proceeds. New metrics: `ucp_negotiation_rest` / `ucp_negotiation_mcp` / `ucp_profile_fetch` operations and profile cache hit/miss counters. See [negotiation](https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/docs/consumption-guide.md#platform-profile-negotiation-ucp-agent).
- **UCP A2A binding**: UCP platforms that speak A2A can run checkout through the A2A endpoints with UCP's `shopping/checkout/a2a` shapes: `add_to_checkout` and `complete_checkout` as the binding defines them, plus `create_checkout`, `get_checkout`, `update_checkout` and `cancel_checkout`, with the checkout returned under `a2a.ucp.checkout`. The `contextId` is the checkout id, so a checkout is the same resource over REST, MCP and A2A. A retried `messageId` replays the first reply. `/.well-known/ucp` lists the `a2a` transport under `dev.ucp.shopping`, and the Agent Card carries the UCP extension and a `ucp-checkout` skill. Replies validate against UCP's official `transports/a2a_message.json` and `shopping/checkout.json`.
- **A2A streaming**: `POST /api/v1/a2a/message:stream` answers with Server-Sent Events, and the Agent Card now says `capabilities.streaming: true`. Since the agent replies with a Message, the stream holds that one Message and closes, as A2A 1.0 requires. Open streams are tracked by the new `orchestrator_open_streams` gauge.
- **A2A JSON-RPC binding** at `POST /api/v1/a2a/jsonrpc`: the A2A 1.0 methods (`SendMessage`, `SendStreamingMessage`, task and push-config methods) with `A2A-Version: 1.0`, and the A2A 0.3 `message/send` / `message/stream` shapes for clients that send no version. The Agent Card lists both interfaces.
- **A2A task, push notification and extended card operations answer as the spec requires**: `ListTasks` is empty, `SubscribeToTask` (GET or POST) is `TASK_NOT_FOUND`, push notification configs are `PUSH_NOTIFICATION_NOT_SUPPORTED`, and `/extendedAgentCard` is `UNSUPPORTED_OPERATION`.
- **ACP MCP binding**: ACP agents that speak MCP can run checkout through `POST /api/v1/acp/mcp`, which implements ACP `2026-04-17` `openrpc.agentic_checkout.json` (`create_checkout_session`, `get_checkout_session`, `update_checkout_session`, `complete_checkout_session`, `cancel_checkout_session`). Tool definitions come from the official OpenRPC file with the ACP schemas bundled in, payloads are validated against the ACP schema, results are ACP `CheckoutSession` objects and errors carry the ACP `Error` in `-32000`. The tools share their code with the ACP REST binding; `/.well-known/acp.json` now lists `transports: ["rest", "mcp"]`. Sessions belong to `meta.merchant_id`, else `UCP_DEFAULT_MERCHANT_ID`. See [MCP binding](https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/docs/mcp-binding.md#acps-mcp-binding).
- **MCP `2026-07-28` Streamable HTTP rules on every MCP endpoint** (`/api/v1/mcp/message`, `/api/v1/ucp/mcp`, `/api/v1/acp/mcp`), from one shared check: an `Origin` header must be listed in the new `MCP_ALLOWED_ORIGINS` (DNS-rebinding protection; requests without `Origin`, as server-side agents send them, are unaffected), `2026-07-28` requests must carry `Mcp-Method` and, for `tools/call` and `resources/read`, `Mcp-Name` matching the body (`400`, `-32020` otherwise), unknown methods are `404`, and results carry `resultType`, `ttlMs` and `cacheScope`. `2025-11-25`, `2024-11-05` and version-less clients are served as before. Rejections are counted as `mcp_transport_rejected_<reason>_total`. See [MCP binding](https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/docs/mcp-binding.md#streamable-http-rules).
- **3DS2 step-up for checkout.** When the payment provider asks for authentication, checkout pauses in a new `AuthenticationPending` state instead of failing: nothing is charged, the idempotency key answers with the pending step-up, and the checkout resumes once the result is known. UCP platforms get `complete_in_progress` with Payment Authentication `actions` (`dev.ucp.common.payment.device_data_collection`, `dev.ucp.common.payment.three_ds_challenge`) on the REST, MCP and A2A bindings, and Get Checkout finishes the order. With `UCP_PROFILE_NEGOTIATION` on, the actions are only sent to platforms that negotiated `dev.ucp.common.payment.authentication`. ACP agents get `authentication_required` with `authentication_metadata` and a `requires_3ds` message, and complete again with `authentication_result` (delegate authentication), on the ACP REST and MCP bindings. Advertised (`dev.ucp.common.payment.authentication` in `/.well-known/ucp`, `intervention_types: ["3ds"]` in `/.well-known/acp.json`) only when the payment provider supports it. Expired, denied and cart-changed authentications fail closed. See the [consumption guide](https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/docs/consumption-guide.md#3ds2-step-up-ucp-actions-and-acp-delegate-authentication).
- **Payment provider contract: optional 3DS2 step-up.** `PaymentProvider` gains defaulted methods, so existing providers keep working. Over HTTP, `POST /authorize` may answer `authentication_required`, with new optional endpoints `GET /authentication/{id}` and `POST /authentication/{id}/authorize`, enabled by `PAYMENT_AUTHENTICATION_ENABLED=true` (Helm `providers.paymentAuthentication`). The mock provider triggers it with `tok_3ds_challenge`, `tok_3ds_device_data`, `tok_3ds_pending` and `tok_3ds_denied`.
- **Postgres migration `0013_checkout_authentication.sql`** stores checkouts paused for 3DS2. Run `orchestrator-server --migrate` (the Helm hook and Kubernetes Job do) before rolling out.
- **3DS2 metrics**: `payment_authentication_challenges_total`, `payment_authentication_outcome_<outcome>_total`, and time to authenticate as the `payment_authentication` operation latency.
- **MPP over MCP.** With `MPP_CHALLENGE_SECRET` set, the native MCP server's `execute_checkout` tool (`/api/v1/mcp/message`) is paid through the MPP MCP transport: an MPP checkout without a credential fails with JSON-RPC error `-32042` carrying the challenge in `data.challenges`, the agent retries with the credential object in `params._meta["org.paymentauth/credential"]`, and a completed checkout returns the receipt in `result._meta["org.paymentauth/receipt"]`. Challenges are bound to the JCS-canonical tool arguments, credentials are single-use as over HTTP, and a proof the payment provider refuses is `-32043`. Metrics: the shared `mpp_*` counters plus `mpp_mcp_challenge_issued_total`, `mpp_mcp_receipt_issued_total`, `mpp_mcp_credential_rejected_<problem>_total` and `mpp_mcp_credential_check` latency. UCP (REST, MCP, A2A), ACP (REST, MCP) and A2A checkouts still take no MPP credential, because none of those specifications defines an MPP payment handler, instrument or message part; the conformance matrix lists each one.

### Changed

- **A2A errors with no orchestrator status use the gRPC status A2A assigns**: `UNSUPPORTED_OPERATION` and `VERSION_NOT_SUPPORTED` now carry `status: FAILED_PRECONDITION` (was `INVALID_ARGUMENT`); the HTTP status is unchanged. `a2a_send_message` metrics label failures by error kind instead of `error`.
- **Breaking: ACP REST checkout sessions and carts use the ACP `2026-04-17` bodies.** `/api/v1/acp/checkout_sessions` and `/api/v1/acp/carts` now accept and return exactly the shapes of ACP `2026-04-17` (validated against the official schemas), through the same code as the ACP MCP binding, and answer errors with ACP `Error` bodies. Delegate payment is unchanged. See [ACP REST bodies](https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/docs/consumption-guide.md#acp-rest-bodies-2026-04-17).

  **Upgrading** ACP REST clients:
  - Create session: drop `merchant_id` (the deployment's `UCP_DEFAULT_MERCHANT_ID` is used); send `line_items` as `[{ "id": "<item>" }]`, one entry per unit, instead of `{ "item": { "id" }, "quantity" }`; send `capabilities` (`{}` is fine). The answer is `201`, not `200`.
  - Update session: `POST /checkout_sessions/{id}` (`PUT` still works) with an `Idempotency-Key`; `line_items` as above replace the items.
  - Complete session: drop `tenant_id` (taken from authentication), `merchant_id`, `idempotency_key` (use the `Idempotency-Key` header) and `payment_data.amount_minor` (the session total is charged); send `payment_data.handler_id` and `payment_data.instrument` `{ "type", "credential": { "type", "token" } }` instead of `payment_data.token` / `payment_handler_id`. `payment_method_type`, `ap2_consent_proof` and `mpp_*` are no longer accepted. The answer is the `CheckoutSessionWithOrder` (`status: completed`, `order`), not a transaction result.
  - Session responses: `api_version` becomes `protocol.version`; `totals` is an array of `{ type, display_text, amount }` (`subtotal_minor`, `tax_minor`, `discount_minor`, `total_minor` are gone); `line_items[]` carry `item.id` (was `item_id`) and `totals[]`; `capabilities`, `fulfillment_options`, `messages` and `links` are added; `status` `open` becomes `ready_for_payment` / `not_ready_for_payment`.
  - Cancel session: a second cancel is `405 session_not_cancelable`.
  - Carts: drop `merchant_id` and `currency` (carts are priced in `UCP_CATALOG_CURRENCY`); `line_items` as above; `PUT` needs an `Idempotency-Key`; create answers `201`; responses lose `status` and `api_version` and gain array `totals`; a canceled cart is `404`.
  - Errors: `{ "type", "code", "message", "param" }` instead of `{ "error", "code" }`; for example `NOT_FOUND` becomes `404 session_not_found`, `TENANT_MISMATCH` becomes `403 forbidden`, `IDEMPOTENCY_CONFLICT` becomes `422 idempotency_conflict`.
- **Install docs and manifests use the published image.** The Kubernetes Deployment and migration Job, `README.md`, `deploy/README.md` and the plug-and-deploy guide reference `ghcr.io/ancientice/commerce-orchestrator-api` instead of a placeholder registry. A test keeps every pinned tag, the chart's `appVersion` and `server.json` on the workspace version.
- **CI** builds and smoke-tests the image on both `amd64` and `arm64`, lints and renders the Helm chart, and runs `actionlint` over the workflows.
- **README rewritten** for first-time readers: what the orchestrator is for, an architecture diagram, a protocol support table with versions, and a quick start that runs end to end. The full endpoint list stays in the consumption guide; the repository layout moved to `CONTRIBUTING.md`.

### Fixed

- **Completed and canceled checkouts are final.** A completed checkout read back as `ready_for_complete` and still accepted updates (over the UCP A2A binding, `add_to_checkout` after completion changed a paid cart), and a second complete under a new key was not refused by the checkout itself. Completed checkouts now read back `completed` with their order (UCP REST, MCP and A2A; ACP REST and MCP), canceled ones `canceled`, and changes, adds and a second complete are refused: UCP REST `409 CHECKOUT_COMPLETED` / `409 CART_CANCELED`, UCP MCP and A2A an `unrecoverable` business error (`checkout_completed` / `cart_canceled`), ACP `409 checkout_session_completed` / `checkout_session_canceled` and `405 session_not_cancelable` for cancel after completion. The native cart API answers the same `409` codes.
- **MCP protocol-version errors use the MCP codes**: an unsupported `MCP-Protocol-Version` is HTTP `400` with `-32022` on both MCP endpoints (the UCP binding answered `-32600`, the native server HTTP `200`), and a header that disagrees with `_meta` is `400` with `-32020` (was `-32600`). Notifications to `/api/v1/mcp/message`, such as a legacy client's `notifications/initialized`, get `202` instead of `422`, and a body that is not JSON-RPC gets a JSON-RPC `-32700`/`-32600` error.
- **Cross-tenant cart access returns `TENANT_MISMATCH`**: the facade's tenant check answered `403 AUTHZ_ERROR`, while the docs promise `403 TENANT_MISMATCH` on every surface.
- **The server starts without a config file**: with no `config.yaml` and no `BIND_ADDR`, `orchestrator-server` failed at startup with `AddrParseError` instead of listening on the documented `0.0.0.0:8080`. Docker and the Kubernetes manifests set `BIND_ADDR`, so only local runs were affected.
- **`cargo run -p happy_path` completes again**: the example created its cart under one tenant and checked out under another, which tenant isolation rejects with `CartTenantMismatch`. A test now runs the example on every `cargo test`.
- **Quick-start commands**: the README and plug-and-deploy guide used `cargo run -p orchestrator-server`, which names a binary rather than a package. The command is `cargo run -p orchestrator-http --bin orchestrator-server`.
- **Local smoke test docs**: `plug-and-deploy.md` now says that development mode uses mock providers and ignores the `*_BASE_URL` settings; testing against your own providers needs `ENV=production`.
- **Docs links and diagrams**: plug-and-deploy linked the deployment guide with a path that did not exist and was missing the catalog lookup, catalog search and fulfillment quote endpoints, and the MPP challenge sequence diagram in the consumption guide never rendered because of a semicolon in a message.
- **License detection**: `LICENSE-APACHE` now holds the full Apache License 2.0 text instead of the short notice, so GitHub and license scanners recognise the dual license.

### Security

- **`curve25519-dalek` 5.1.0** ([RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620)): 5.0.0 could compute wrong scalar multiplications on its AVX-512 backend. It reaches the orchestrator through the Ed25519 signing stack.

## [0.12.0] - 2026-11-26

Machine payments at checkout, signed webhooks, and a current dependency stack. MPP checkouts can now run the full `Payment` HTTP authentication flow: a `402` challenge, a single-use credential, and a `Payment-Receipt`. Webhooks carry the RFC 9421 signatures UCP requires. Every dependency is on its current major version, and `chrono` is replaced by `jiff`. Protocol targets are unchanged: UCP `2026-08-25`, A2A `1.0`, MCP `2026-07-28`, ACP `2026-04-17`, AP2 `0.2`.

### Upgrading

1. **Rust embedders:** order and audit timestamps are `jiff::Timestamp`, and `JwtAuthnResolver::new_hs256` returns a `Result`. The minimum Rust version is 1.94.
2. **Custom container images:** install `ca-certificates`. Outbound TLS now trusts the operating system's store.
3. **JWT mode:** an empty `AUTH_JWT_HS256_SECRET` now fails at startup.
4. **Optional:** set `MPP_CHALLENGE_SECRET` to challenge MPP checkouts. Webhooks are signed automatically wherever UCP signing keys are configured.

### Added

- **MPP `Payment` challenges on checkout.** Set `MPP_CHALLENGE_SECRET` to turn this on. An MPP `POST /api/v1/checkout/execute` without a credential is answered with `402` and `WWW-Authenticate: Payment`. The challenge is HMAC-bound to the realm, method, intent, amount, expiry and the request body's digest. A credential sent in `Payment-Authorization` must answer a challenge for that exact body. It is used once, passed to the payment provider, and answered with a `Payment-Receipt`. Refusals are `402` with a fresh challenge and a draft problem type: `malformed-credential`, `invalid-challenge`, `payment-expired` or `verification-failed`. The other settings are `MPP_REALM` (default: the `PUBLIC_BASE_URL` host) and `MPP_CHALLENGE_TTL_SECS` (default 300). Unset, MPP checkouts behave as before. Metrics: `mpp_challenge_issued_total`, `mpp_receipt_issued_total`, `mpp_credential_rejected_<problem>_total` and `mpp_credential_check` latency.

- **RFC 9421 signed webhooks.** UCP requires business-to-platform webhooks to carry message signatures. With UCP signing keys configured, every webhook delivery now carries `Content-Digest`, `Signature-Input` and `Signature` by the active key, verifiable with the JWKs in `/.well-known/ucp` `keys[]`. `X-Webhook-Signature` (HMAC) stays. A delivery that cannot be signed is retried rather than sent unsigned, and is counted as `webhook_signing_failure_total`. Rust embedders can sign with any `WebhookSigner` through `OrchestratorFacade::with_signed_webhook_delivery`.

### Changed

- Refresh the lockfile (tokio 1.54, rustls-webpki 0.103.17, webpki-roots 1.0.12 and others) and drop dependencies nothing used. Removing the unused `utoipa-axum` also removes `paste` (RUSTSEC-2024-0436) and its audit exception. Member crates inherit the workspace `authors`, `license` and `repository`.
- **BREAKING for Rust embedders — timestamps are `jiff::Timestamp`.** `OrderRecord.created_at`, `OrderEvent.occurred_at` and `AuditEvent.occurred_at` were `chrono::DateTime<Utc>`. Orders stored by earlier releases (UTC `Z` or `+00:00`) still load. REST order `created_at` / `occurred_at` stay RFC 3339 but now write UTC as `Z` instead of `+00:00`.
- **BREAKING for Rust embedders — `JwtAuthnResolver::new_hs256` returns `Result<_, EmptyJwtSecret>`.** jsonwebtoken 12 refuses empty HMAC secrets, and the server now fails at startup with `jwt auth: …` instead of accepting tokens signed with an empty key.
- The HTTP server moves to axum 0.8, tower-http 0.7 and utoipa 6. Routes and responses are unchanged. The rest of the major dependencies move too: sqlx 0.9, jsonwebtoken 12, sha2 0.11 / hmac 0.13, serde_jcs 0.4, prometheus-client 0.26 and jiff 1.
- The workspace `rust-version` rises from 1.89 to 1.94, which sqlx 0.9 requires. The Docker builder stays on `rust:1.98`.
- Outbound HTTPS moves to reqwest 0.13, which verifies servers against the operating system's trust store instead of the bundled `webpki-roots` list. The shipped image already installs `ca-certificates`. Custom images need it too, and private CAs can now go in the OS store.

### Security

- Replace `chrono`, now unmaintained (RUSTSEC-2026-0543), with `jiff`. The shipped crates no longer depend on it. It remains only as a test dependency through `axum-test`, documented in `audit.toml`.

## [0.11.0] - 2026-11-04

### Added

- Opt-in Web Bot Auth agent identity with bounded HTTPS key discovery, thumbprint key selection, HTTP verification, configuration and metrics.

- RFC 9421 dictionary-member signature verification (`;key=`), a prerequisite for the current Web Bot Auth wire format. Key discovery and Web Bot Auth identity policy remain separate.

- MPP Payment challenge, credential and receipt primitives (`orchestrator_api::mpp`) with HMAC-SHA256 challenge binding checked against the published draft vectors and counted as `mpp_challenge_verify`. Checkout does not issue 402 challenges with them yet.

### Security

- Reject extreme signature timestamps without arithmetic overflow and reject duplicate signature parameters.

- Update crypto-bigint, ctutils, rustls-webpki, and webpki-roots to resolve RUSTSEC-2026-0387, RUSTSEC-2026-0385, RUSTSEC-2026-0382, and RUSTSEC-2026-0381.

## [0.10.0] - 2026-10-18

"Standards-Current": the orchestrator now speaks the current releases of the protocols it claims, and proves it. UCP moves to **`2026-08-25`**, with discovery, fulfillment, cart, checkout, and order bodies validated in tests against the official UCP JSON Schemas. UCP messages are signed with RFC 9421 HTTP Message Signatures. A2A **`1.0`** is spoken natively through an Agent Card and `SendMessage`. ACP `2026-04-17`, AP2 `0.2`, and MCP `2026-07-28` remain current.

### Upgrading

This release changes wire formats that clients read. Before you upgrade:

1. **Signatures.** Sign and verify with RFC 9421 `Signature-Input` / `Signature` and `Content-Digest` instead of `Signature` / `Timestamp`, and match the new lowercase error codes. Existing Ed25519 keys keep working. Prefer `UCP_SIGNING_KEY_ALG=ES256` if your counterparties are unknown.
2. **Discovery.** Read signing keys from the top-level `keys[]`, and read `mcp_endpoint`, `capability_flags`, and protocol versions from the top-level `orchestrator` member. Platforms that still need the old shape can request `/.well-known/ucp?ucp_version=2026-04-08`.
3. **Payment handlers.** Publish your providers' handlers with `UCP_PAYMENT_HANDLERS`. Without it, discovery advertises an empty registry instead of the built-in `card`/`mpp` list.
4. **Response bodies.** `totals[].amount` is an integer, fulfillment option `description` is an object (`description.plain`), checkout `status` uses UCP values, and order line `quantity` is an object.
5. **Embedded checkout.** Set `EMBEDDED_CHECKOUT_URL` to your hosted checkout page if you use the embedded transport. Without it, the transport is no longer advertised.

### Changed

- **BREAKING — UCP message signatures now follow RFC 9421.** The previous `Signature: kid=…,alg=…,sig=…` + `Timestamp` scheme was never what the UCP signatures specification defines (in `2026-04-08` or since), so no conformant platform could verify it. Requests and responses now use `Signature-Input` / `Signature` (label `sig1`) over the required components with an RFC 9530 `Content-Digest`. Any one valid signature authenticates. Error codes are UCP's (`signature_missing`, `signature_invalid`, `key_not_found`, `digest_mismatch`, `algorithm_unsupported`) with UCP's HTTP statuses. Existing Ed25519 keys keep working unchanged.
- **BREAKING — `/.well-known/ucp` is a UCP `2026-08-25` business profile**, validated in tests against the official UCP JSON Schema. Signing keys move from `ucp.signing_keys` to the top-level `keys[]` JWK Set. `ucp.payment_handlers` is a reverse-DNS keyed registry (`{}` unless `UCP_PAYMENT_HANDLERS` is set) instead of a built-in list. The non-existent `dev.ucp.shopping.payment_handlers` capability is gone. The `mcp` and `acp` bindings leave `dev.ucp.shopping`, because neither is a UCP binding the orchestrator implements; their endpoints, the neighbouring protocol versions, and `capability_flags` move to a top-level `orchestrator` member. The previous shape stays available at `?ucp_version=2026-04-08`, linked from `supported_versions`. The profile is served with `Cache-Control: public, max-age=300`, and response envelopes report `ucp.version: 2026-08-25`.
- **BREAKING — UCP cart, checkout, and order bodies follow the `2026-08-25` schemas** (validated in tests). `totals[].amount` is a plain integer in minor units (orders sent `{ "amount": n }` with a per-entry `currency`). Totals always hold one `subtotal` and one `total`, and list `discount` only when non-zero. Lines gain `item: { id, title, price }` and `totals[]`. Checkout sessions report UCP status (`incomplete`, `ready_for_complete`, `canceled`) instead of `draft`/`checkout_ready`, and carry `links[]` and `ucp.payment_handlers`. Orders gain `checkout_id` and `fulfillment`, and their line `quantity` becomes `{ original, total, fulfilled }` with a line `status`. The orchestrator's `*_minor` fields remain on carts and checkouts.
- **BREAKING — UCP fulfillment objects follow the `2026-08-25` schema** (validated in tests). Methods carry typed `destinations[]` (`shipping_address` / `business_location`), and options carry a `description` object and `totals[]`. `amount_minor` stays on options as an alias. Clients that read `description` as a string must read `description.plain`.
- Agent JWK Sets skip keys of types the orchestrator does not recognise instead of refusing the whole set, as UCP requires.
- The workspace declares `rust-version = "1.89"`, and the Docker builder uses `rust:1.98`. A manifest test fails when the Dockerfile falls below the declared minimum.
- `serde_yaml` (archived; pulls in the unmaintained `unsafe-libyaml`, RUSTSEC-2024-0449) is replaced by the maintained `serde_norway` fork, and the lockfile is refreshed.

### Added

- **A2A 1.0 Agent Card and `SendMessage`.** `GET /.well-known/agent-card.json` describes the orchestrator to any A2A 1.0 client: an HTTP+JSON interface at `/api/v1/a2a`, skills gated on what is configured, and Bearer auth when required. `POST /api/v1/a2a/message:send` runs the existing capability envelopes from a DataPart and answers with an agent Message. Task operations answer `TASK_NOT_FOUND`, since no tasks are created. Errors use A2A's `google.rpc.Status` shape. `/.well-known/ucp` links the card as `orchestrator.a2a_agent_card`.
- **UCP REST binding paths**: `/api/v1/ucp/checkout-sessions` and `/api/v1/ucp/carts`, as UCP's REST binding defines them. `/ucp/checkout` and `/ucp/cart` remain as aliases.
- **ES256 signing and verification** alongside Ed25519. ES256 is the one algorithm every UCP verifier must support. Set `UCP_SIGNING_KEY_ALG=ES256` (P-256 private scalar in `UCP_SIGNING_KEY`); previous keys may be given as `kid:ES256:secret`.
- **`UCP_AGENT_JWKS`**: configure agent public keys as an RFC 7517 JWK Set (Ed25519 or P-256), the shape agents publish in their UCP profile. `UCP_AGENT_KEYS` (`kid:x` Ed25519 pairs) still works, and the two can be combined.
- **`UCP_PAYMENT_HANDLERS`**: publish your payment providers' UCP handlers in discovery. Names must be reverse-DNS, and entries need an `id` and a dated `version`; both are checked at startup.
- **`EMBEDDED_CHECKOUT_URL`**: the merchant-hosted page that embedded checkout handoff links point to.
- **Conformance tests against the official schemas**: `ucp_profile_schema_test`, `ucp_response_schema_test`, `ucp_fulfillment_schema_test`, `ucp_rest_binding_test`, `ucp_signature_test`, and `a2a_binding_test` run in CI's conformance step. The UCP schemas they use are vendored, unmodified, under `crates/orchestrator-http/tests/fixtures/ucp/2026-08-25`.
- Metrics: `ucp_signature_verify` and `a2a_send_message` operation latency and counts; `ucp_signature_rejected_{coverage,digest,stale,…}_total`; A2A per-skill and error counters; `a2a_agent_card_total`; `a2a_version_unsupported_total`; and `a2a_task_not_found_total`.

### Fixed

- **The UCP REST binding was unreachable for checkout and cart.** Discovery advertised `/api/v1/ucp` as the `dev.ucp.shopping` REST endpoint, and UCP's binding puts checkout at `/checkout-sessions` and carts at `/carts`, but only `/checkout` and `/cart` were served, so a conformant platform got `404`.
- **Checkout session responses named the wrong capability**: their `ucp.capabilities` listed `dev.ucp.shopping.cart` instead of `dev.ucp.shopping.checkout`.
- **`orchestrator-runtime` did not build on its own**: it used `tokio::select!` without enabling tokio's `macros` feature, and compiled only inside the workspace.

### Security

- **Embedded checkout handoff links are no longer forgeable.** The token was an HMAC keyed by an undocumented `UCP_SIGNING_SECRET` that defaulted to an empty string, so anyone could mint a valid one, and the link pointed at `/api/v1/ucp/checkout/:id/embedded`, a route that never existed. Links now target the merchant's hosted page (`EMBEDDED_CHECKOUT_URL`), and the token is an Ed25519 signature by the active discovery key over `ucp-embedded-checkout:{session}:{expires}`. Without a hosted page or signing keys, the `embedded` transport is not advertised and `embedded-link` returns `501 NOT_CONFIGURED`.

### Known limitations

Recorded in the [conformance matrix](https://github.com/AncientiCe/commerce-orchestrator-api/blob/v0.10.0/docs/standards/conformance-matrix.md) as `not_supported_yet`: UCP's MCP and A2A bindings, `UCP-Agent` platform profile negotiation, `actions[]`/3DS2, `$requestConstraints`, split payments and payment terms, location, consent, loyalty, RFC 9421-signed webhooks, and Web Bot Auth. A2A streaming, push notifications, and tasks are not offered either.

## [0.9.0] - 2026-08-20

"Trustworthy Integration": closes the gap between what the orchestrator advertised and what it actually did. Outbound auth to your providers, safe retries, working webhook delivery, correct money, real signatures, and honest discovery. No protocol version changes — UCP `2026-04-08` and ACP `2026-04-17` remain current.

### Added

- **Per-provider outbound authentication**: `none`, `bearer`, `api_key` (custom header), `oauth2_client_credentials` (with token cache and refresh), and `mtls` (client certificate), configured per provider via `<PROVIDER>_AUTH_MODE` / `<PROVIDER>_AUTH_SECRET` and validated at startup. Previously there was no way to authenticate to a downstream provider at all.
- **Circuit breaker** per provider with half-open probing, exposed as `orchestrator_provider_circuit_state` and circuit trip counters.
- **Fulfillment rate provider**: `FULFILLMENT_BASE_URL` adapter replaces the built-in rate table, which is now an explicit development fallback.
- **Postgres webhook store** (migration `0011_webhooks.sql`): webhook registrations survive restarts instead of living only in memory.
- **Background outbox processor**: spawned at startup with the webhook deliverer wired in, draining on shutdown within `OUTBOX_DRAIN_TIMEOUT_SECS`. Delivery previously never happened in production because the deliverer was never spawned.
- **Delivery observability**: webhook delivery counters, outbox and dead-letter depth gauges, and a delivery-attempt histogram.
- **UCP message signing**: real Ed25519 request verification and response signing over canonical bases, with `Signature` and `Timestamp` headers, `kid`-based rotation, and clock-skew rejection. Configured with `UCP_SIGNING_KEY_ID`, `UCP_SIGNING_KEY`, `UCP_SIGNING_PREVIOUS_KEYS`, and `UCP_AGENT_KEYS`.
- **Payment delegation and identity linking providers**: `PAYMENT_DELEGATION_BASE_URL` and `IDENTITY_LINK_BASE_URL` wire real adapters. Unconfigured, the endpoints return `501 NOT_CONFIGURED` and the capability is not advertised.
- **Migration Job**: `deploy/kubernetes/job-migrate.yaml` runs the server image with `--migrate` (or `MIGRATE_ONLY=true`) to apply migrations and exit.
- **Monitoring artifacts**: `deploy/kubernetes/servicemonitor.yaml` and a starter dashboard at `deploy/grafana/orchestrator-dashboard.json`.
- **`set_fulfillment_selection` MCP tool**, closing the one gap the conformance matrix acknowledged.
- **`docs/mcp-binding.md`**: transport, version negotiation, tool catalogue, resources, and error codes — referenced by the conformance matrix since v0.6.0 but never written.
- **Postgres backend tests against a live database** (`postgres_backend_test`) plus a CI job with a Postgres service: migrations, the outbox lease, the tenant-scoped webhook lookup, a full checkout and the `--migrate` path are now executed rather than asserted as SQL strings. They skip themselves when `DATABASE_URL` is unset.

### Changed

- **Retries are no longer blanket**: only `408`, `429`, and `5xx` plus transport errors are retried, `Retry-After` is honoured, backoff is jittered, and payment operations forward a stable `Idempotency-Key` downstream. Previously any non-2xx on payment authorize/capture was retried unconditionally.
- **Discounts are real**: adjustment codes are priced through the pricing provider (`POST {PRICING_BASE_URL}/discounts/resolve`, implemented by the HTTP adapter, not only by the mocks), `discount_minor` is populated, and applied discounts surface in UCP and ACP responses. It was hardcoded to `0` while the discount capability was advertised.
- **Checkout integrity gate**: `execute_checkout` re-prices and re-taxes, and rejects a `payment_intent` whose amount does not match the cart total with an `AMOUNT_MISMATCH` error.
- **Discovery tells the truth**: `dev.ucp.security.signatures` is advertised only with a configured keyring, and `dev.ucp.common.identity_linking` and the ACP `delegate_payment` service only when their providers are configured.
- **Migrations are multi-replica safe**: applied in one transaction behind a PostgreSQL advisory lock, so concurrently starting replicas cannot race.
- **Outbox delivery is claim-then-acknowledge** (migration `0012_outbox_lease.sql`): the Postgres queue leases a message and only deletes it once delivery is acknowledged, instead of deleting it as it is handed out. A replica that dies mid-delivery now costs a retry rather than the event; delivery is at-least-once, so webhook handlers should be idempotent on `X-Webhook-Id`.
- **Failed deliveries back off**: the processor pauses `OUTBOX_RETRY_BACKOFF_MS`, doubled per attempt and capped by `OUTBOX_MAX_RETRY_BACKOFF_SECS`, instead of retrying in a tight loop that spent the whole attempt budget in milliseconds and dead-lettered messages a later retry would have delivered.
- **A blocked destination blocks the checkout**: `execute_checkout` re-takes the geo verdict and rejects with `GEO_BLOCKED`. The verdict was stored on the cart while the checkout advanced past `GeoValidated` regardless.
- **Kubernetes manifests match the Postgres contract**: `pvc.yaml` and `PERSISTENCE_PATH` removed, `DATABASE_URL` moved into the Secret, two replicas with matching HPA `minReplicas` and PDB `minAvailable`, read-only root filesystem, and egress to 5432.
- **OpenAPI version** now derives from the crate version instead of a hand-maintained literal.

### Fixed

- **Geo re-check on repricing** passed an empty tenant and location, silently defeating blocked-country policy.
- **Embedded link tokens** were signed with a homegrown pseudo-HMAC; they now use HMAC-SHA256.
- **Counter metric names** were double-suffixed in the Prometheus exposition (`orchestrator_events_total_total`) because the encoder appends `_total` to counter families. Counters are now registered without the suffix, so `/metrics` exposes `orchestrator_events_total`, `orchestrator_operation_calls_total`, and `orchestrator_provider_http_calls_total`.
- **The PostgreSQL backend could not open a connection at all**: `sqlx-core` was pulled in with `default-features = false`, so no async runtime was enabled and every pool connect panicked with "either the `runtime-async-std` or `runtime-tokio` feature must be enabled". In practice that meant production startup (`DATABASE_URL` is required there), `--migrate`, and the migration Job all panicked. Nothing caught it because no test ever opened a pool.
- **Migrations could not be applied**: each file was sent through the prepared-statement protocol, which rejects the multi-statement files (`CREATE TABLE` plus its indexes) with "cannot insert multiple commands into a prepared statement". They now go through `raw_sql`.
- **A half-open circuit breaker could wedge**: a probe that never reported an outcome — an outbound call whose OAuth token fetch failed before the request was sent — left the breaker half-open and rejected every later call. Auth failures are now reported to the breaker, and a probe that does not settle within `PROVIDER_CIRCUIT_PROBE_TIMEOUT_SECS` is superseded.
- **`h2`** bumped to `0.4.18` for RUSTSEC-2026-0258 (unbounded empty DATA frames).

### Security

- Production **fails closed without signing keys**: the RFC 8037 test-vector default is deleted. Earlier releases published a well-known public test key in `/.well-known/ucp`, so anyone verifying against it failed and anyone trusting it was trusting a public test key.
- `POST /api/v1/acp/delegate_payment` **no longer echoes the caller's own token back as a delegated token**; it calls the configured PSP or returns `501`.
- **Cart access is tenant-scoped**: a cart is stamped with the caller's authenticated tenant at creation (including carts created through the MCP `create_cart` tool, which recorded no tenant at all), and every later read, mutation, cancel, start-checkout and checkout is refused for another tenant with `403`. A cart id was previously accepted from any authenticated caller who held it.
- **Webhook delivery is scoped to the owning tenant**: outbox messages carry their tenant and the topic lookup is filtered by it. The lookup was global, so one tenant's `order.created` was posted to every tenant's registered endpoint.
- **Payment delegation and identity linking take the tenant from the auth context**, not the request body; a body naming a different tenant is refused with `403`.

## [0.8.0] - 2026-08-07

### Added

- **UCP Fulfillment extension**: `dev.ucp.shopping.fulfillment` (extends both `dev.ucp.shopping.checkout` and `dev.ucp.shopping.cart`) covering shipping/pickup methods, destinations, groups, and quoted options. New `SetFulfillmentSelection` cart command and `fulfillment_minor` totals field; `POST /api/v1/ucp/cart/:id/fulfillment` and `POST /api/v1/ucp/checkout/:id/fulfillment` quote and select shipping/pickup options end-to-end.
- **ACP Cart Capability**: `POST/GET/PUT /api/v1/acp/carts` (+ `POST .../cancel`) manage pre-checkout basket state decoupled from the checkout session, backed by the same `CartProjection` as `checkout_sessions`.
- **ACP discovery document**: `GET /.well-known/acp.json` returns `protocol` (name/version/supported_versions), `api_base_url`, `transports`, and `capabilities.services`.
- **ACP mandatory Idempotency-Key**: Every mutating ACP POST route now requires a non-empty `Idempotency-Key` header, returning `400` with `code: idempotency_key_required` when missing or blank.

### Changed

- **Conformance matrix**: Added a Fulfillment (UCP) section; ACP section gains required rows for Idempotency-Key, Cart Capability, and Discovery, plus explicit `not_supported_yet` rows for Native Orders enrichment, Delegate Authentication, and the ACP MCP transport binding.
- **Release baseline**: Version and conformance documentation now target `v0.8.0`.

## [0.7.0] - 2026-08-03

### Added

- **UCP embedded transport**: Shopping services advertise a `transport: embedded` binding and `dev.ucp.shopping.checkout.embedded` capability flag; `POST /api/v1/ucp/checkout/:id/embedded-link` returns a short-lived, signed handoff URL for merchant-hosted embedded checkout (UCP `2026-04-08` link-delegation extension).
- **Community health files**: `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md` (Contributor Covenant), issue templates, and a pull request template.

### Fixed

- **Dependency audit remediation**: Bumped `wiremock` (0.5→0.6), `utoipa-axum` (0.1→0.2), `axum-test` (14→16), and patched `anyhow`, `rand`, and `event-listener` to resolve RustSec advisories reported since the `v0.6.0` release; `cargo audit` is clean (one documented, justified ignore remains for the unmaintained, upstream-unfixable `paste` proc-macro pulled in transitively by `utoipa-axum`; see `audit.toml`).
- **Repository metadata**: Corrected `Cargo.toml` repository URL, `CHANGELOG.md` release links, and the README CI badge to point at the actual `AncientiCe/commerce-orchestrator-api` GitHub repository.

### Changed

- **Conformance matrix**: UCP embedded transport moved from `not_supported_yet` to `required` with acceptance criteria and test evidence.
- **Release baseline**: Version and conformance documentation now target `v0.7.0`.

## [0.6.0] - 2026-07-30

### Added

- **ACP 2026-04-17 shim**: Merchant-hosted Agentic Commerce Protocol routes under `/api/v1/acp` for checkout sessions (create/get/update/complete/cancel) and `POST /delegate_payment`, with required `API-Version` negotiation and discovery `transport: acp` binding.
- **MCP dual-era**: Support modern MCP `2026-07-28` (`server/discover`, per-request `MCP-Protocol-Version` / `_meta`) while retaining legacy `initialize` for `2024-11-05` / `2025-11-25`.
- **AP2 0.2 HNP mandates**: Strict verification accepts closed payment/checkout mandates plus optional open mandates with amount/currency constraints (`vct` matching).
- **UCP checkout lifecycle + payment handlers**: `/api/v1/ucp/checkout` create/get/update/complete/cancel and `/api/v1/ucp/payment-handlers`; discovery advertises `signing_keys`, payment handlers, and MPP flag.
- **UCP signed totals**: Order totals use signed amount objects; discount amounts are negative.

### Changed

- **A2A profile**: Primary profile is `1.0` (documented patch `1.0.1`) with `A2A-Version` header negotiation; `0.3` remains supported.
- **Conformance matrix**: Targets updated for AP2 0.2, A2A 1.0, MCP dual-era, and ACP 2026-04-17.
- **Release baseline**: Version and conformance documentation now target `v0.6.0`.

## [0.5.0] - 2026-05-01

### Added

- **UCP 2026-04-08 discovery profile**: `/.well-known/ucp` now defaults to the `2026-04-08` business profile shape with reverse-domain `services` and `capabilities` maps, while `?ucp_version=2026-01-23` and `?ucp_version=2026-01-11` retain the legacy manifest shape.
- **UCP-native REST shim**: Added `/api/v1/ucp` cart, catalog, and order endpoints with UCP metadata envelopes, catalog miss messages, and backed cart cancellation.
- **Catalog search and batch lookup**: Catalog provider contracts, mocks, HTTP adapters, facade, REST, and MCP now support catalog search and multi-item lookup.
- **UCP order response fields**: Orders now persist and expose `currency`, `permalink_url`, line items, and totals for current UCP order responses.

### Changed

- **Canonical capability names**: Latest discovery advertises `dev.ucp.common.identity_linking`; legacy identity-linking capability names remain accepted for A2A compatibility.
- **Release baseline**: Version and conformance documentation now target `v0.5.0` and UCP `2026-04-08`, with deferred latest-UCP features marked as `not_supported_yet` instead of being advertised.

## [0.4.0] - 2026-04-11

### Added

- **Order Query API**: `GET /api/v1/orders/:id` and `GET /api/v1/orders` for tenant-scoped order retrieval. `OrderRecord` now includes `tenant_id` and `created_at`. `OrderStore` trait gains `list_by_tenant` (implemented across InMemory, FileBacked, and Postgres stores). A2A envelope support via `POST /api/v1/a2a/orders`.
- **Webhook Event Delivery**: New `WebhookStore` trait and `InMemoryWebhookStore` for webhook registration. `WebhookDeliverer` implements `OutboxDeliverer` with HMAC-SHA256 payload signing (`X-Webhook-Signature`). REST endpoints: `POST /api/v1/webhooks`, `GET /api/v1/webhooks`, `DELETE /api/v1/webhooks/:id`.
- **MCP Tool Server**: New `orchestrator-mcp` crate providing a Model Context Protocol server. `POST /api/v1/mcp/message` accepts JSON-RPC 2.0 requests. 14 tool definitions covering all commerce operations (cart, checkout, orders, payments, catalog). Resource definitions for `order://{id}` and `cart://{id}`. Discovery manifest now advertises `mcp_endpoint`.
- **Catalog Lookup Passthrough**: `GET /api/v1/catalog/items/:id` delegates to the catalog provider. Discovery flag `dev.ucp.shopping.catalog.lookup` flipped to `true`.
- **Full Commerce Flow Metrics**: All core operations instrumented with `observe_operation` counters and histograms: cart commands (per variant), checkout (by outcome status), payment lifecycle (capture/void/refund), outbox processing, reconciliation. Dead-letter moves tracked via `outbox_dead_letter_total`.

### Changed

- **Conformance matrix**: MCP elevated from "optional" to "required". Added Order Query, Webhook, and Catalog Lookup conformance sections.
- **Discovery**: UCP manifest now includes `mcp_endpoint` field for MCP tool server discovery.

## [0.3.1] - 2026-03-30

### Added

- **UCP compatibility metadata**: Discovery now advertises `supported_versions` and `capability_flags` to enable standards negotiation and staged capability rollout.
- **Identity linking capability path**: Added `dev.ucp.identity.linking` to discovery plus `POST /api/v1/a2a/identity/link` with A2A envelope normalization and response envelope.
- **Operation latency metrics**: Added operation-level call/latency metrics (`orchestrator_operation_calls_total`, `orchestrator_operation_latency_seconds`) and instrumented identity-linking flow.

### Changed

- **Protocol baseline refresh**: UCP discovery baseline moved to `2026-01-23` while retaining backward compatibility for `2026-01-11`.
- **A2A profile metadata**: Adapter profile constants now align to `0.3.0` with compatibility mapping for legacy `1.0` handoff metadata.
- **Conformance coverage**: Discovery and adapter tests now assert compatibility metadata and identity-linking capability behavior.

## [0.3.0] - 2026-03-25

### Added

- **PostgreSQL durability backend**: Added a PostgreSQL-backed runtime store implementation with migration scripts for event, idempotency, commit, reservation, outbox, inbox, dead-letter, order, payment-state, and AP2 mandate-dedupe data.
- **Local database bootstrap**: Added root-level `docker-compose.yml` and `.env.example` to run a standalone local Postgres container for development and smoke tests.
- **AP2 replay protection**: Added mandate replay deduplication through `MandateDedupeStore`; strict AP2 mode now rejects repeated use of the same mandate ID until expiry.
- **JWT auth mode**: Added `AUTH_MODE=jwt` with HS256 verification (`AUTH_JWT_HS256_SECRET`) and optional issuer allow-list checks.
- **OpenAPI endpoint**: Added `GET /api/v1/openapi.json` and schema generation for primary API DTOs.
- **Prometheus metrics export**: `/metrics` now returns Prometheus text format and includes provider call count/latency metrics.

### Changed

- **Production persistence contract**: Production startup now requires `DATABASE_URL` instead of file-backed `PERSISTENCE_PATH`.
- **Auth configuration**: Production auth now supports both static token and JWT mode via `AUTH_MODE`, while preserving static-token behavior as default.
- **Cart adjustment flow**: `apply_adjustment` now re-runs pricing/tax/geo recalculation and validates item-scoped adjustment codes against catalog availability.
- **Correlation propagation**: Request correlation IDs are now propagated through task-local context into downstream HTTP adapter headers.

### Fixed

- **Payment state persistence warning**: File-backed payment state store no longer silently swallows persistence failures.
- **Operational docs drift**: Consumption and deployment docs now align with Postgres persistence, metrics format, and auth mode behavior.

## [0.2.0] - 2026-03-06

### Added

- **Durable payment state verification**: Persistent facade tests now verify that checkout and payment lifecycle state survive restart, and the facade exposes stored payment state for reconciliation and operational diagnostics.
- **Production config hardening**: Production startup now requires `PUBLIC_BASE_URL`, preventing discovery from advertising a localhost fallback in released deployments.
- **AP2 strict validation**: Strict mode now validates a structured JSON consent proof with issuer, subject, mandate ID, payment handler match, signature presence, and expiry checks. Optional `AP2_TRUSTED_ISSUERS` support lets operators restrict accepted issuers.

### Changed

- **Deployment defaults**: Kubernetes manifests now default to a single replica to match the documented `ReadWriteOnce` persistence topology; scale-out requires compatible shared storage or a different persistence strategy.
- **Payment state tracking**: Failed and policy-rejected checkout outcomes are now recorded in the payment-state store in addition to successful lifecycle transitions.
- **Release and operator docs**: Deployment, reconciliation, AP2 conformance, and release checklist docs now reflect the stricter production requirements and `v0.2.0` acceptance gates.

### Fixed

- **Discovery safety**: Production mode no longer silently falls back to `http://127.0.0.1:<port>` for the discovery manifest.
- **Release documentation drift**: The changelog and deployment guidance no longer claim that payment state is in-memory only.

### Known limitations

- File-backed persistence remains directory-based JSON and is still not suitable for high concurrency without external locking or shared-write storage support.
- AP2 replay protection remains deferred; strict mode validates proof structure, issuer, handler binding, and expiry but does not yet deduplicate mandate reuse.

## [0.1.0] - 2025-03-04

### Added

- **Durable runtime**: Pluggable store traits and file-backed persistent stores for event store, idempotency, commit, reservations, outbox, inbox, dead-letter, and orders. Restart-recovery tests validate idempotent outcome after process restart.
- **Security**: Tenant-scoped idempotency keys; `AuthContext` and `authorize_checkout` for scope and tenant checks; `AuthnResolver` trait for bearer-token integration; PII redaction helpers (`redact_checkout_request`) for logs and audit; `SECURITY.md`.
- **Payments**: Payment state store and `run_reconciliation(transaction_ids)` for mismatch reporting; optional `get_payment_state` on payment provider for drift detection; capture/void/refund update stored state; idempotency tests for capture.
- **Effects**: Configurable retry via `process_outbox_once(max_attempts)`; dead-letter `list` and `take`; `replay_from_dead_letter(message_id)`; `accept_incoming_event_once` for webhook dedupe; integration tests for duplicate delivery and dead-letter replay.
- **API**: `OrchestratorFacade::new_persistent` for file-backed production use; `run_reconciliation`, `list_dead_letter`, `replay_from_dead_letter`, `accept_incoming_event_once` on the facade.

### Changed

- **IdempotencyKey** now includes `tenant_id` (breaking for custom stores that key only by merchant_id + key).
- **Runner** uses trait objects for stores and supports `Runner::new_persistent(path)`.

### Known limitations

- File-backed persistence is directory-based JSON; not suitable for high concurrency without external locking.

[0.14.1]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.14.1
[0.14.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.14.0
[0.13.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.13.0
[0.12.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.12.0
[0.11.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.11.0
[0.10.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.10.0
[0.9.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.9.0
[0.8.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.8.0
[0.7.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.7.0
[0.6.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.6.0
[0.5.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.5.0
[0.4.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.4.0
[0.3.1]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.3.1
[0.3.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.3.0
[0.2.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.2.0
[0.1.0]: https://github.com/AncientiCe/commerce-orchestrator-api/releases/tag/v0.1.0
