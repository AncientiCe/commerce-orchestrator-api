# Getting started

This page takes you from a fresh clone to a running orchestrator that answers agent requests, in about ten minutes. Most of that is the first compile. Nothing here needs a database, Docker or any backend of your own: development mode runs against built-in mock providers.

## What you need

- [Rust](https://rustup.rs) 1.94 or newer (`rustc --version` to check).
- `git` and `curl`.

## 1. Clone the repository

```bash
git clone https://github.com/AncientiCe/commerce-orchestrator-api.git
cd commerce-orchestrator-api
```

## 2. Watch a full checkout run

The `happy_path` example drives one complete purchase through the orchestrator: create a cart, add an item, reprice, compute tax, check geography, authorize and capture payment, and generate a receipt. Every backend is a mock, so there is nothing to configure.

```bash
cargo run -p happy_path
```

The first build compiles the whole workspace and takes a few minutes. The run itself ends with a line like this:

```text
INFO happy_path: Checkout completed cart_id=… transaction_id=txn_… status=Completed
```

`status=Completed` means every step of the [checkout flow](architecture.md#checkout) passed.

## 3. Start the server

```bash
cargo run -p orchestrator-http --bin orchestrator-server
```

With no configuration file and no `ENV=production`, the server starts in development mode on `0.0.0.0:8080`, with mock providers and in-memory storage. Leave it running and open a second terminal.

Check that it is up:

```bash
curl -s localhost:8080/health/live
```

## 4. Call it the way an agent would

**Discover the merchant.** An agent's first request is the UCP business profile. It lists the supported UCP versions, the services and their endpoints, the signing keys and the payment handlers:

```bash
curl -s localhost:8080/.well-known/ucp
```

A2A agents read the Agent Card instead:

```bash
curl -s localhost:8080/.well-known/agent-card.json
```

**Create a cart.** Cart operations go through one command endpoint:

```bash
curl -s -X POST localhost:8080/api/v1/cart/commands \
  -H 'content-type: application/json' \
  -d '{"command":{"kind":"create_cart","merchant_id":"demo","currency":"USD"},"cart_id":null}'
```

The response is the cart projection:

```json
{"cart_id":"604f9eb5-…","version":1,"currency":"USD","lines":[],"subtotal_minor":0,"tax_minor":0,"total_minor":0,"geo_ok":true,"status":"draft"}
```

Read it back with `get_cart`, using the `cart_id` you got:

```bash
curl -s -X POST localhost:8080/api/v1/cart/commands \
  -H 'content-type: application/json' \
  -d '{"command":{"kind":"get_cart","cart_id":"<cart_id>"},"cart_id":"<cart_id>"}'
```

The local mock catalog starts empty, so the server has no items to add. To see a cart with items go all the way through checkout, use step 2, or connect your own catalog as described in [plug and deploy](plug-and-deploy.md).

**List the MCP tools.** The same operations are available to MCP clients as tools:

```bash
curl -s -X POST localhost:8080/api/v1/mcp/message \
  -H 'content-type: application/json' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

**Get the REST contract.** The full REST API is published as OpenAPI 3.1:

```bash
curl -s localhost:8080/api/v1/openapi.json
```

## 5. Run the tests

```bash
cargo test --workspace
```

This runs the unit, integration and protocol conformance suites, all against mocks. Tests that need PostgreSQL skip themselves unless `DATABASE_URL` is set.

## Where to go next

| You want to… | Read |
|--------------|------|
| Understand how it works inside | [Architecture](architecture.md) |
| Connect your catalog, pricing, tax, geo, payment and receipt services | [Plug and deploy](plug-and-deploy.md) and the [provider API](providers/README.md) |
| Call every endpoint, with request and response shapes | [Consumption guide](consumption-guide.md) |
| Connect an MCP client | [MCP binding](mcp-binding.md) |
| Check what each protocol covers | [Conformance matrix](standards/conformance-matrix.md) |
| Decide whether it fits your case | [FAQ](faq.md) |
