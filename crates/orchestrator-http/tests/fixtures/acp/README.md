# ACP specification files (test fixtures)

Unmodified copies of the Agentic Commerce Protocol `2026-04-17` files the ACP MCP binding is built and tested against, so the tests run offline.

- `2026-04-17/openrpc/openrpc.agentic_checkout.json`: the official MCP binding description. The orchestrator compiles it in (`src/routes/acp_mcp.rs`) and derives its ACP MCP tool definitions from it.
- `2026-04-17/json-schema/schema.agentic_checkout.json`: the JSON Schema bundle the OpenRPC file references. The orchestrator compiles it in to bundle tool schemas and to validate tool payloads.
- `2026-04-17/json-schema/schema.cart.json`: the cart capability schemas (`Cart`, `CartCreateRequest`, `CartUpdateRequest`), which reference the checkout bundle. The orchestrator compiles it in to validate and shape ACP cart bodies.
- `2026-04-17/examples.mcp.agentic_checkout.json`: the official MCP request and response examples.

Do not edit them.

- Source: `https://github.com/agentic-commerce-protocol/agentic-commerce-protocol`, `spec/2026-04-17/` and `examples/2026-04-17/` on `main`
- License: Apache-2.0, © the Agentic Commerce Protocol authors

When the orchestrator adopts a new ACP version, add that version's files beside these rather than editing them.
