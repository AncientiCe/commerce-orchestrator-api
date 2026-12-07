# Commerce Orchestrator

**Let AI shopping agents check out against the commerce APIs you already run.**

One open-source Rust service that speaks the agentic commerce protocols (UCP, ACP, A2A, MCP, AP2, MPP) to agents, and plain HTTP to your catalog, pricing, tax, geo, payment and receipt backends. You don't need to rewrite your stack for every new agent protocol.

[![Rust](https://img.shields.io/badge/Rust-stable-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Kubernetes-ready](https://img.shields.io/badge/Kubernetes-ready-326CE5?logo=kubernetes&logoColor=white)](deploy/README.md)
[![Protocol Conformance](https://img.shields.io/badge/Protocols-UCP%20%7C%20A2A%20%7C%20AP2%20%7C%20ACP%20%7C%20MCP-blueviolet)](docs/standards/conformance-matrix.md)
[![v0.14.0](https://img.shields.io/badge/version-0.14.0-blue)](CHANGELOG.md)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-green)](LICENSE-MIT)
[![CI](https://img.shields.io/github/actions/workflow/status/AncientiCe/commerce-orchestrator-api/ci.yml?branch=main&label=CI)](https://github.com/AncientiCe/commerce-orchestrator-api/actions)

```mermaid
flowchart LR
    subgraph Agents["AI agents and clients"]
        G["Shopping agents<br/>(UCP / ACP)"]
        A["Agent platforms<br/>(A2A / MCP)"]
        R["Your apps<br/>(REST)"]
    end
    subgraph O["Commerce Orchestrator"]
        D["Discovery<br/>/.well-known/ucp, agent card"]
        F["Cart and checkout<br/>state machine"]
        S["Signatures, idempotency,<br/>outbox, metrics"]
    end
    subgraph B["Your existing backends"]
        C[Catalog]
        P[Pricing]
        T[Tax]
        Ge[Geo]
        Pa[Payment]
        Re[Receipt]
    end
    G --> O
    A --> O
    R --> O
    O --> C & P & T & Ge & Pa & Re
```

## Why

Every AI platform is shipping its own commerce protocol: Google's UCP, OpenAI and Stripe's ACP, A2A and MCP for agent tooling, AP2 and MPP for agent payments. Each has its own discovery document, message shapes, signatures and versioning, and each revises every few months.

A merchant has one catalog and one payment provider. Instead of building every protocol into your platform, deploy the orchestrator next to it:

- **Protocols in one place.** Agents discover you through standard endpoints. The orchestrator maps every protocol onto one cart and checkout model and keeps up with spec revisions.
- **Your backends stay as they are.** Point six base URLs at the HTTP APIs you already have. No fork, no SDK in your codebase.
- **Built for real money.** Idempotent checkout, amount and geo integrity checks, RFC 9421 signed requests and responses, retries with circuit breakers, an outbox for webhooks, and dead-letter replay with reconciliation.
- **Ready to run.** PostgreSQL persistence, Prometheus metrics, a Grafana dashboard, and Kubernetes manifests with HPA, PDB and NetworkPolicy.

## Protocol support

| Protocol | Version | What the orchestrator serves |
|----------|---------|------------------------------|
| [UCP](https://ucp.dev) | `2026-08-25` (older profiles via `supported_versions`) | `/.well-known/ucp` business profile validated against the official schema, REST cart, checkout, catalog, order and fulfillment bindings, MCP binding for checkout, cart, catalog and order, A2A binding for checkout, embedded checkout handoff |
| [ACP](https://github.com/agentic-commerce-protocol/agentic-commerce-protocol) | `2026-04-17` | Checkout sessions, carts and delegate payment under `/api/v1/acp/*`, the MCP binding for checkout sessions at `/api/v1/acp/mcp`, plus `/.well-known/acp.json` |
| [A2A](https://a2a-protocol.org) | `1.0` (`0.3` envelopes and `message/send` accepted) | Agent Card at `/.well-known/agent-card.json`, `SendMessage` and `SendStreamingMessage` (SSE) over the HTTP+JSON and JSON-RPC bindings |
| [MCP](https://modelcontextprotocol.io) | `2026-07-28` (plus `2025-11-25`, `2024-11-05`) | JSON-RPC tool server for cart, checkout, catalog and orders ([binding](docs/mcp-binding.md)) |
| [AP2](https://ap2-protocol.org) | `0.2` | Mandate verification on checkout (`AP2_STRICT=1`) |
| [MPP](https://mpp.dev) | `draft-httpauth-payment-01` | `402` `Payment` challenge, credential and receipt flow on REST checkout; the MPP MCP transport (`-32042`, `_meta` credential and receipt) on the native MCP `execute_checkout` tool |
| HTTP Message Signatures | RFC 9421 + RFC 9530 | Ed25519 or ES256 request verification, signed responses and signed webhooks, key rotation by `kid` |
| Web Bot Auth | `draft-ietf-webbotauth-httpsig-protocol-01` | Optional agent operator identity on `/api/v1` |

What is required, optional and not yet supported for each protocol is tracked in the [conformance matrix](docs/standards/conformance-matrix.md), and CI runs the conformance tests on every change.

## Quick start

You need [Rust](https://rustup.rs) 1.94 or newer.

**1. See a full checkout run.** Cart, pricing, tax, geo check, payment and receipt all run against mock providers, with nothing to set up:

```bash
cargo run -p happy_path
# INFO happy_path: Checkout completed cart_id=… transaction_id=txn_… status=Completed
```

**2. Run the server locally.** It starts in development mode on `0.0.0.0:8080`, with mock providers and a demo catalog (`demo-tee`, `demo-mug`, `demo-cap`):

```bash
cargo run -p orchestrator-http --bin orchestrator-server
```

Or skip the build and run the published image (`linux/amd64` and `linux/arm64`):

```bash
docker run --rm -p 8080:8080 -e ENV=development -e PERSISTENCE_PATH=/tmp/data \
  ghcr.io/ancientice/commerce-orchestrator-api:0.14.0
```

**3. Shop the way an agent would.** Discover the merchant, find a product, then go from cart to order:

```bash
API=localhost:8080/api/v1; JSON='content-type: application/json'

# What this merchant supports: UCP profile, signing keys, payment handlers (A2A: /.well-known/agent-card.json)
curl -s localhost:8080/.well-known/ucp

# Find a product
curl -s -X POST $API/ucp/catalog/search -H "$JSON" -d '{"query":"tee"}'

# Create a cart, then add two T-shirts (use the cart_id from the first response)
curl -s -X POST $API/cart/commands -H "$JSON" \
  -d '{"command":{"kind":"create_cart","merchant_id":"demo","currency":"USD"},"cart_id":null}'
curl -s -X POST $API/cart/commands -H "$JSON" \
  -d '{"command":{"kind":"add_item","item_id":"demo-tee","quantity":2},"cart_id":"<cart_id>"}'
# -> subtotal_minor 5000, tax_minor 500, total_minor 5500, version 2

# Lock the cart for checkout, then pay the exact total
curl -s -X POST $API/cart/commands -H "$JSON" \
  -d '{"command":{"kind":"start_checkout","cart_id":"<cart_id>","cart_version":2},"cart_id":"<cart_id>"}'
curl -s -X POST $API/checkout/execute -H "$JSON" \
  -d '{"tenant_id":"dev","merchant_id":"demo","cart_id":"<cart_id>","cart_version":3,"currency":"USD",
       "payment_intent":{"amount_minor":5500,"token_or_reference":"tok_demo"},"idempotency_key":"demo-1"}'
# -> "status":"completed", "payment_state":"captured", plus an order_id and a receipt
```

Pay a different amount and checkout is refused with `AMOUNT_MISMATCH`. Send the same `idempotency_key` again and you get the original result back instead of a second charge. The full REST contract is served as OpenAPI 3.1 at `/api/v1/openapi.json`, and request shapes for every endpoint are in the [consumption guide](docs/consumption-guide.md).

## Connect your backends

1. Expose HTTP endpoints that match the [downstream API contracts](docs/plug-and-deploy.md#1-downstream-api-contracts) for catalog, pricing, tax, geo, payment and receipt.
2. Set `CATALOG_BASE_URL`, `PRICING_BASE_URL`, `TAX_BASE_URL`, `GEO_BASE_URL`, `PAYMENT_BASE_URL` and `RECEIPT_BASE_URL`. Each provider can use bearer, API key, OAuth2 client credentials or mTLS.
3. For production, set `ENV=production`, `PUBLIC_BASE_URL`, `DATABASE_URL`, `AUTH_BEARER_TOKEN` (or JWT auth) and a signing key (`UCP_SIGNING_KEY_ID`, `UCP_SIGNING_KEY`). The server refuses to start in production without them.
4. Deploy with the [published image](deploy/README.md#image) or the [Kubernetes manifests](deploy/README.md), run the migration Job, and import the [Grafana dashboard](deploy/grafana/orchestrator-dashboard.json).

Optional capabilities such as delegated payment, identity linking, embedded checkout and MPP challenges are advertised in discovery only when you configure them. Until then their endpoints return `501 NOT_CONFIGURED`.

The [plug-and-deploy guide](docs/plug-and-deploy.md) walks through this end to end, including a staging validation checklist.

## Documentation

The guides are published as a searchable site at **<https://ancientice.github.io/commerce-orchestrator-api/>**. The same pages are in [`docs/`](docs/README.md).

| Guide | Read it when you want to… |
|-------|---------------------------|
| [Getting started](docs/getting-started.md) | Go from a fresh clone to a server answering agent requests in about ten minutes |
| [Architecture](docs/architecture.md) | Understand the crates, request flow, state machines, idempotency, outbox and signing |
| [FAQ](docs/faq.md) | Decide whether it fits: scope, protocol versions, production readiness, licensing |
| [Plug and deploy](docs/plug-and-deploy.md) | Connect your backends and deploy to staging and production |
| [Provider API](docs/providers/README.md) | Implement the endpoints the orchestrator calls, from the OpenAPI 3.1 spec |
| [Consumption guide](docs/consumption-guide.md) | Call the API: every endpoint, request and response shapes, auth, signing, errors, config |
| [Consumer integration](docs/consumer-integration.md) | Understand the integration model (HTTP only, no library dependency) |
| [MCP binding](docs/mcp-binding.md) | Connect an MCP client: transport, version negotiation, tools, resources |
| [Conformance matrix](docs/standards/conformance-matrix.md) | Check exactly which parts of each protocol are covered and tested |
| [Deployment](deploy/README.md) | Kubernetes manifests, migrations, secrets, scaling, rollback |
| Runbooks | Operate it: [retries and outbox](docs/runbooks/retries-and-outbox.md), [dead-letter handling](docs/runbooks/dead-letter-handling.md), [reconciliation](docs/runbooks/reconciliation.md) |
| [Security](SECURITY.md) | Auth, PII handling and how to report a vulnerability |
| [Changelog](CHANGELOG.md) | See what changed in each release and how to upgrade |

## Contributing

Issues and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) covers the workflow (tests first), the quality gates CI enforces and the repository layout. Report security issues privately as described in [SECURITY.md](SECURITY.md).

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
