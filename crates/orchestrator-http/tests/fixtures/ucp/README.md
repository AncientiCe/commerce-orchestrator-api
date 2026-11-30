# UCP JSON Schemas (test fixtures)

Unmodified copies of the Universal Commerce Protocol schemas that the UCP tests validate against (`/.well-known/ucp`, cart, checkout and order bodies, MCP tool results), so the tests run offline.

`2026-08-25/services/shopping/mcp.openrpc.json` is the official MCP binding description. The orchestrator also compiles it in (`src/routes/ucp_mcp.rs`) and derives its UCP MCP tool definitions from it, so do not edit it.

- Source: `https://ucp.dev/2026-08-25/schemas/` and `https://ucp.dev/2026-08-25/services/` (release [`v2026-08-25`](https://github.com/Universal-Commerce-Protocol/ucp/releases/tag/v2026-08-25))
- License: Apache-2.0, © the Universal Commerce Protocol authors

When the orchestrator adopts a new UCP version, add that version's schemas beside this one rather than editing these files.
