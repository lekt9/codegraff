#!/usr/bin/env bash
# Run the read-only evolver (wide COLUMNS = no wrap), then deterministically splice its learnings.
set -euo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
LOG="$(mktemp)"
COLUMNS=100000 graff -C "$REPO" --agent workflow-evolver -p "Read .forge/workflow-telemetry.jsonl and the current Learnings in .forge/agents/workflow.md, then output the evolved-learnings JSON object as your final answer." 2>&1 | tee "$LOG"
python3 "$REPO/scripts/_evolve_apply.py" "$LOG" "$REPO"
