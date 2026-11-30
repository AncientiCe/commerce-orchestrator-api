# Commerce Orchestrator

**Let AI shopping agents check out against the commerce APIs you already run.**

The Commerce Orchestrator is an open-source Rust service. It speaks the agentic commerce protocols to agents (UCP, ACP, A2A, MCP, AP2 and MPP) and plain HTTP to your catalog, pricing, tax, geo, payment and receipt backends. You deploy it next to your platform instead of building every new agent protocol into it.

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

## Start here

- **[Getting started](getting-started.md)**: run a full checkout and call the server the way an agent would, in about ten minutes.
- **[FAQ](faq.md)**: what it is and is not, which protocol versions it supports, and whether it is ready for your production.
- **[Architecture](architecture.md)**: the crates, the request flow, the cart and checkout state machines, idempotency, the outbox and message signing.

## Integrate

- **[Consumer integration](consumer-integration.md)**: the integration model. Your clients call HTTP; there is no library to embed.
- **[Consumption guide](consumption-guide.md)**: every endpoint with request and response shapes, authentication, signing, errors and configuration.
- **[MCP binding](mcp-binding.md)**: connect an MCP client, with version negotiation, tools and resources.
- **[Plug and deploy](plug-and-deploy.md)**: connect your backends and deploy to staging and production.
- **[Provider API](providers/README.md)**: the HTTP API your backends expose to the orchestrator, as an OpenAPI 3.1 spec.

## Reference and operations

- **[Conformance matrix](standards/conformance-matrix.md)**: what each protocol requires, what is covered, and the test that proves it.
- **[Runbooks](runbooks/README.md)**: outbox retries, dead-letter replay and payment reconciliation.
- **[Release checklist](release-checklist.md)**: how a version is cut.

## Project

The source, issues and discussions are on [GitHub](https://github.com/AncientiCe/commerce-orchestrator-api). The project is dual-licensed under MIT or Apache-2.0. Changes in each release are in the [changelog](https://github.com/AncientiCe/commerce-orchestrator-api/blob/main/CHANGELOG.md).
