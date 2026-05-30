#!/usr/bin/env bash
# Run codegraff's `graff` CLI on Terminal-Bench 2.0 via Harbor.
# Extra args are passed through to `harbor run` (e.g. -l, -n, -t, -k).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ADAPTER_DIR="$REPO_ROOT/benchmarks/terminal_bench"

# Default: one task, one trial (smoke test). Override by passing -l/-n/-t.
DEFAULT_ARGS=(-l 1 -n 1)
if [ "$#" -gt 0 ]; then
  DEFAULT_ARGS=()
fi

PYTHONPATH="$ADAPTER_DIR${PYTHONPATH:+:$PYTHONPATH}" \
harbor run \
  -d terminal-bench/terminal-bench-2 \
  --agent-import-path codegraff_agent:CodeGraff \
  -o "$REPO_ROOT/jobs" \
  "${DEFAULT_ARGS[@]}" \
  "$@"
