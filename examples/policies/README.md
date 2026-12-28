# Policy templates

Copy-paste starting shapes for three common agent jobs. **These are policy
shapes, not compliance certification** — they do not make a deployment
HIPAA- or PCI-compliant, and they are not legal advice. Tool names and
destinations are placeholders: replace them with your server's real tool
names and hosts, then test denials before connecting a model.

| Template | Shape |
| --- | --- |
| [`healthcare-read-only.sh`](healthcare-read-only.sh) | Lookup tools only, one EHR destination, no offline exceptions, spend cap 0 |
| [`finance-spend-cap.sh`](finance-spend-cap.sh) | Payment tools only, one payments destination, reported-spend cap, irreversible + exact-action approval for money movement |
| [`msp-ticket-actions.sh`](msp-ticket-actions.sh) | Ticket tools only, one PSA destination, closing a ticket needs approval |

## Use

The lease must already exist (operator setup). Then:

```sh
deadbolt ensure --agent clinical-lookup-001
AGENT=clinical-lookup-001 DEST=ehr.your-domain.example \
  sh examples/policies/healthcare-read-only.sh
deadbolt incident --agent clinical-lookup-001   # inspect the stored policy
```

`DEADBOLT=/path/to/deadbolt` selects a specific binary. The finance
template also accepts `SPEND_CAP`.

## What these do not do

- Destination policy checks *declared* destinations in tool arguments; it
  is not OS egress enforcement. Pair with network controls where required
  ([destination policy](../../docs/DESTINATION-POLICY.md)).
- Reported spend follows the `amount`/`usd`/`cost` argument convention; it
  is not a billing ledger. Reconcile with your provider.
- A template does not sandbox the downstream server. For MCP, also strip
  its environment: `deadbolt mcp-proxy --agent <id> --env-allow PATH -- …`
  (see [integration](../../docs/INTEGRATION.md)).
- Credentials stay short-lived: issue admission credentials at the 1-hour
  default, rotate, and revoke on suspicion
  ([credentials](../../docs/CREDENTIALS.md)). `deadbolt drill` includes a
  steal-and-replay-after-revocation check.
