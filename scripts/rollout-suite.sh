#!/usr/bin/env bash
# Roll out the whole task suite K times each (K=3 default), recording an
# objective run row per rollout. LLM rollouts are stochastic, so we average K
# runs per task — one lucky run shouldn't promote a bad variant. Runs serially
# (one graff at a time) on purpose.
set -euo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
exec python3 - "$REPO" "${1:-$REPO/scripts/workflow-tasks.jsonl}" "${K:-3}" <<'PY'
import sys, json, os, subprocess
repo, suite, K = sys.argv[1], sys.argv[2], int(sys.argv[3])
try:
    tasks = [json.loads(l) for l in open(suite) if l.strip()]
except FileNotFoundError:
    sys.exit("no suite at " + suite)
for t in tasks:
    for k in range(1, K + 1):
        print("=== task={} run={}/{} ===".format(t['id'], k, K), flush=True)
        env = dict(os.environ, TASK_ID=t['id'])
        subprocess.run([repo + '/scripts/run-workflow.sh', t['goal']], env=env, check=False)
print("rollout complete. score with: scripts/score-workflow.py --held-out <ids>")
PY
