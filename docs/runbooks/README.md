# Runbooks

Operational procedures for a running orchestrator. Each one says when it applies, how to diagnose the problem, and what to do about it.

| Runbook | Use it when |
|---------|-------------|
| [Retries and outbox](retries-and-outbox.md) | Webhooks are late or missing, the outbox is growing, or you need to tune delivery retries and backoff |
| [Dead-letter handling](dead-letter-handling.md) | Messages exhausted their delivery attempts and need to be inspected and replayed |
| [Reconciliation](reconciliation.md) | The orchestrator's payment state and your payment provider's state may have drifted apart |

The operations endpoints these runbooks use (`/api/v1/ops/outbox/process`, `/api/v1/ops/dead-letter`, `/api/v1/ops/dead-letter/replay`, `/api/v1/ops/reconciliation`) are described in the [consumption guide](../consumption-guide.md). How the outbox, dead-letter and inbox fit together is shown in the [architecture](../architecture.md#outbox-dead-letter-and-inbox) page.
