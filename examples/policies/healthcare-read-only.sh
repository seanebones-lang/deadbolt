#!/bin/sh
# Healthcare read-only lookup — policy SHAPE only.
# This is not HIPAA compliance, certification, or legal advice. It shows a
# least-authority shape: lookup tools only, one declared destination, no
# write tools, no spend. Your compliance obligations remain yours.
#
# Prerequisite: the lease already exists (operator setup), e.g.
#   deadbolt ensure --agent "$AGENT"
# Replace the tool names and destination with your server's real ones.
set -eu
AGENT="${AGENT:-clinical-lookup-001}"
DEST="${DEST:-ehr.example.com}"
DEADBOLT="${DEADBOLT:-deadbolt}"

# Read-only tools only. Anything not listed (writes, exports, shell) denies.
# Destination allowlist: every call must declare the EHR host; no offline
# exceptions are granted. Spend cap 0: reported spend pauses the lease.
"$DEADBOLT" policy --agent "$AGENT" \
  --tools lookup_patient,search_records,get_appointment \
  --dest "$DEST" \
  --offline-tools '' \
  --spend-cap 0

echo "healthcare read-only policy applied to $AGENT (dest $DEST)"
echo "Next: issue a 1h admission credential, rotate before expiry:"
echo "  deadbolt credential issue --agent $AGENT --id run-001 --ttl-secs 3600 --out <private-file>"
