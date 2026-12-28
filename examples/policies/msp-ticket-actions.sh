#!/bin/sh
# MSP ticket actions with destination allowlist — policy SHAPE only.
# No compliance claim. The point: an agent that can work tickets cannot
# reach arbitrary hosts, run shell, or close tickets without approval,
# even if a connected PSA/RMM tool is compromised upstream.
#
# Prerequisite: the lease already exists (operator setup), e.g.
#   deadbolt ensure --agent "$AGENT"
# Replace tool names and destination with your PSA's real ones.
set -eu
AGENT="${AGENT:-msp-tickets-001}"
DEST="${DEST:-psa.example.com}"
DEADBOLT="${DEADBOLT:-deadbolt}"

"$DEADBOLT" policy --agent "$AGENT" \
  --tools list_tickets,get_ticket,create_ticket,update_ticket,close_ticket \
  --dest "$DEST" \
  --offline-tools '' \
  --spend-cap 0 \
  --irreversible close_ticket

echo "MSP ticket policy applied to $AGENT (dest $DEST)"
echo "Pair with: deadbolt mcp-proxy --agent $AGENT --env-allow PATH -- <your-mcp-server>"
echo "so the downstream server does not inherit unrelated integration keys."
