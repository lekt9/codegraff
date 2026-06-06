#!/usr/bin/env bash
# darwincode rollout: root the run at the darwincode orchestrator so the ledger
# stamps root_agent=darwincode and the scorer attributes per-persona fitness.
# Two-pass / cross-run: run ONCE to INVENT the cohort (writes .forge/agents/<role>.md),
# run AGAIN to SPAWN + synthesize. darwincode self-detects the pass from whether
# the persona files already exist on disk. Env: TASK_ID=<id> labels the run.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
exec env ROOT_AGENT=darwincode "$HERE/run-workflow.sh" "$@"
