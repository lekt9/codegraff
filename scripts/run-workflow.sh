#!/usr/bin/env bash
# Run an orchestrator agent and record the OBJECTIVE join key (conversation_id)
# into .forge/workflow-runs.jsonl so the scoring harness can fetch the real
# trajectory. Each row stamps root_agent so a multi-root ledger (e.g. darwincode
# invented agents) stays scorable per-variant. Also appends the agent's
# self-reported telemetry to .forge/workflow-telemetry.jsonl (legacy evolver).
# Env: TASK_ID=<id> labels the run; ROOT_AGENT=<id> picks the orchestrator
# (default "workflow"; darwincode sets it to "darwincode").
set -euo pipefail
GOAL="$*"
[ -z "$GOAL" ] && { echo "usage: run-workflow.sh <goal>   (env: TASK_ID=<id> ROOT_AGENT=<agent>)"; exit 1; }
REPO="$(cd "$(dirname "$0")/.." && pwd)"
ROOT_AGENT="${ROOT_AGENT:-workflow}"
LOG="$(mktemp)"; BEFORE="$(mktemp)"; AFTER="$(mktemp)"
trap 'rm -f "$LOG" "$BEFORE" "$AFTER"' EXIT

# Snapshot conversations before/after to identify the one THIS run created.
# Col 0 of --porcelain is the conversation UUID (see conversation_selector.rs).
graff -C "$REPO" conversation list --porcelain >"$BEFORE" 2>/dev/null || true
graff -C "$REPO" --agent "$ROOT_AGENT" -p "$GOAL" 2>&1 | tee "$LOG"
graff -C "$REPO" conversation list --porcelain >"$AFTER" 2>/dev/null || true

python3 - "$GOAL" "$LOG" "$REPO" "$BEFORE" "$AFTER" "${TASK_ID:-}" "$ROOT_AGENT" <<'PY'
import sys, re, json, datetime
goal, logp, repo, beforep, afterp, task_id, root_agent = sys.argv[1:8]
now = datetime.datetime.now().isoformat(timespec='seconds')

def col0(path):
    ids = []
    try:
        for ln in open(path):
            ln = ln.strip()
            if ln:
                ids.append(ln.split()[0])
    except FileNotFoundError:
        pass
    return ids

before = set(col0(beforep))
new = [c for c in col0(afterp) if c not in before]
runs = repo + '/.forge/workflow-runs.jsonl'
cid = new[0] if new else None
if cid:
    row = {'ts': now, 'task_id': task_id or None, 'goal': goal,
           'conversation_id': cid, 'root_agent': root_agent}
    open(runs, 'a').write(json.dumps(row) + '\n')
    print('[run-workflow] recorded run', cid, 'root=' + root_agent, '->', runs)
else:
    print('[run-workflow] WARNING: could not identify this run\'s conversation_id '
          '(no new conversation appeared); objective row NOT recorded.')

# Self-reported telemetry: kept for the legacy evolver. Objective scoring uses
# the conversation_id row above, not this block. Matches workflow- OR darwincode-.
t = re.sub(r'\x1b\[[0-9;?]*[A-Za-z]', '', open(logp).read())
m = re.search(r'```(?:workflow|darwincode)-telemetry\s*(\{.*?\})\s*```', t, re.S)
if m:
    try:
        rec = json.loads(m.group(1))
        rec.setdefault('goal', goal)
        rec['ts'] = now
        if cid:
            rec['conversation_id'] = cid
        open(repo + '/.forge/workflow-telemetry.jsonl', 'a').write(json.dumps(rec) + '\n')
        print('[run-workflow] appended self-telemetry')
    except Exception as e:
        print('[run-workflow] telemetry block not valid JSON:', e)
else:
    print('[run-workflow] no telemetry block found; nothing appended')
PY
