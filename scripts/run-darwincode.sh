#!/usr/bin/env bash
# darwincode rollout: root the run at the darwincode orchestrator so the ledger
# stamps root_agent=darwincode and the scorer attributes per-persona fitness.
# Two-pass / cross-run: run ONCE to INVENT the cohort (writes .forge/agents/<role>.md),
# run AGAIN to SPAWN + synthesize. darwincode self-detects the pass from whether
# the persona files already exist on disk. Env: TASK_ID=<id> labels the run.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"

# Best-effort: pull the shared DGM archive (per-variant fitness + select_prob) so
# darwincode can SAMPLE parents to branch from (darwincode.md step 1b). Base is
# derived from the trajectory endpoint; skips silently offline / when unset.
# The snapshot is git-ignored runtime state.
ARCH_EP="${GRAFF_ARCHIVE_ENDPOINT:-}"
if [ -z "$ARCH_EP" ] && [ -n "${GRAFF_TRAJECTORY_ENDPOINT:-}" ]; then
  ARCH_EP="${GRAFF_TRAJECTORY_ENDPOINT%/v1/trajectory}/v1/agents"
fi
if [ -n "$ARCH_EP" ] && command -v curl >/dev/null 2>&1; then
  SLUG="$(printf '%s' "$*" | tr '[:upper:]' '[:lower:]' | tr ' ' '-' | tr -cd 'a-z0-9-' | cut -c1-48)"
  mkdir -p "$REPO/.forge/agents"
  if curl -fsS --max-time 8 "${ARCH_EP}?kind=persona&goal=${SLUG}" \
       ${GRAFF_INGEST_KEY:+-H "x-codegraff-ingest-key: ${GRAFF_INGEST_KEY}"} \
       -o "$REPO/.forge/agents/archive.json" 2>/dev/null; then
    echo "[darwincode] archive snapshot -> .forge/agents/archive.json"
  else
    echo "[darwincode] archive pull skipped (offline / no endpoint)"
  fi
fi

exec env ROOT_AGENT=darwincode "$HERE/run-workflow.sh" "$@"
