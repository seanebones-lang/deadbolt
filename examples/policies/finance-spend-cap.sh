#!/bin/sh
# Finance payments with spend cap + exact-action approval — policy SHAPE only.
# This is not PCI DSS compliance, certification, or legal advice.
#
# Prerequisite: the lease already exists (operator setup), e.g.
#   deadbolt ensure --agent "$AGENT"
# Replace tool names, destination and cap with your real ones. Reported
# spend is a convention (amount/usd/cost arguments), not a billing ledger:
# reconcile against your payment provider.
set -eu
AGENT="${AGENT:-payments-001}"
DEST="${DEST:-payments.example.com}"
SPEND_CAP="${SPEND_CAP:-500}"
DEADBOLT="${DEADBOLT:-deadbolt}"

# Only payment tools, only to the payments host, capped reported spend.
# create_payment/refund_payment are irreversible: each call needs a fresh
# operator approval (or an exact-action grant, below) before it can run.
"$DEADBOLT" policy --agent "$AGENT" \
  --tools create_payment,refund_payment,get_payment_status \
  --dest "$DEST" \
  --offline-tools '' \
  --spend-cap "$SPEND_CAP" \
  --irreversible create_payment,refund_payment

# Require content-bound exact-action approval for money movement, so an
# approval binds the actual arguments (amount, destination), not just the
# tool name. See docs/ACTION-APPROVALS.md.
"$DEADBOLT" action require --agent "$AGENT" --tool create_payment
"$DEADBOLT" action require --agent "$AGENT" --tool refund_payment

echo "finance spend-cap policy applied to $AGENT (cap \$$SPEND_CAP, dest $DEST)"
