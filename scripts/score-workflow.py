#!/usr/bin/env python3
"""Objective fitness rollup for the workflow agent, by agent_version.

This is the connective tissue between the *rollout* (run-workflow.sh / the task
suite) and the *evolver* (workflow-evolver). The current loop grades runs from a
block the agent emits about itself; this scores runs from the OBJECTIVE
trajectory graff already records — the same RLVR signal the uploader derives.

Pipeline:
  1. read the run ledger (.forge/workflow-runs.jsonl): one row per rollout,
     {ts, task_id, goal, conversation_id}, plus generation markers the evolver
     appends, {ts, gen, event:"evolved", ...}.
  2. for each run, fetch `graff conversation trace <cid> --n all` and parse the
     pipe-friendly key=value lines (ui.rs renders them exactly for this).
  3. derive reward locally with the SAME mapping as trajectory_upload.rs:
        termination = reason or ("completed" if status==ok else "error")
        reward = 1.0 (completed) | 0.0 (error) | None (anything else -> masked)
     masked runs are EXCLUDED from fitness, not scored 0 (DeepSWE compact
     filtering: an interrupt/limit-hit isn't the variant's fault).
  4. roll up fitness by the agent_version the run actually self-tagged with
     (sha256(system_prompt)[..16]) — the free DGM variant key.
  5. accept-if-better gate: candidate vs parent on held-out tasks.

Read-only. Spends no model tokens — it only reads recorded trajectories.
"""
import argparse
import json
import os
import sys
import subprocess
from collections import defaultdict
from pathlib import Path
from statistics import mean

GRAFF = os.environ.get("GRAFF_BIN", "graff")


# --- reward (mirror of rlvr_label + termination derivation in
# crates/forge_app/src/trajectory_upload.rs). Keep in lockstep with that file. ---
def reward_of(status, reason):
    termination = reason if reason else ("completed" if status == "ok" else "error")
    if termination == "completed":
        return 1.0          # accepted
    if termination == "error":
        return 0.0          # concluded but failed
    return None             # interrupted / limit-hit -> masked (filtered)


# --- trace parsing -----------------------------------------------------------
# Lines are rendered by forge_main/src/ui.rs on_trace(); whitespace-insensitive
# because we split() (indent encodes the parent->child agent tree, irrelevant to
# the rollup). We only care about `run` (carries version=) and `end` (the
# per-spawn fitness vector: status/turns/completion_tokens/tool_errors/reason).
def _kv(tokens):
    out = {}
    for t in tokens:
        if "=" in t:
            k, v = t.split("=", 1)
            out[k] = v
    return out


def parse_trace(text, root_agent):
    """Return (version, reward, cost_parts) for one conversation, or None.

    version/reward come from the ROOT agent's run/end (did the overall task
    succeed, and which variant ran it). cost is summed across ALL agents in the
    conversation — a workflow that fans out to many costly workers IS costlier.
    """
    root_version = None
    root_status = None
    root_reason = None
    root_ended = False
    out_tokens = tool_errors = turns = 0
    for raw in text.splitlines():
        tok = raw.split()
        if len(tok) < 2 or not tok[0].lstrip("-").isdigit():
            continue                      # header / blank / non-event line
        kind = tok[1]
        kv = _kv(tok[2:])
        agent = kv.get("agent")
        if kind == "run" and agent == root_agent and root_version is None:
            root_version = kv.get("version")
        elif kind == "end":
            out_tokens += int(kv.get("completion_tokens", 0))
            tool_errors += int(kv.get("tool_errors", 0))
            turns += int(kv.get("turns", 0))
            if agent == root_agent:
                root_status = kv.get("status")
                root_reason = kv.get("reason")
                root_ended = True
    if root_version is None:
        return None                       # can't attribute a variant -> drop
    reward = reward_of(root_status, root_reason) if root_ended else None
    return root_version, reward, {"out_tokens": out_tokens,
                                  "tool_errors": tool_errors, "turns": turns}


def parse_trace_all_agents(text):
    """Yield (agent_id, version, reward, parts) for EVERY agent run in the trace,
    not just the root — the per-persona fitness signal darwincode selects on.
    Pairs each agent's `run` (carries version=) with its `end` by agent_id."""
    out = []
    open_runs = {}                      # agent_id -> version (from its run event)
    for raw in text.splitlines():
        tok = raw.split()
        if len(tok) < 2 or not tok[0].lstrip("-").isdigit():
            continue
        kind = tok[1]
        kv = _kv(tok[2:])
        agent = kv.get("agent")
        if kind == "run":
            open_runs[agent] = kv.get("version")
        elif kind == "end":
            version = open_runs.pop(agent, None)
            parts = {"out_tokens": int(kv.get("completion_tokens", 0)),
                     "tool_errors": int(kv.get("tool_errors", 0)),
                     "turns": int(kv.get("turns", 0))}
            out.append((agent, version, reward_of(kv.get("status"), kv.get("reason")), parts))
    return out


def fetch_trace(repo, cid):
    try:
        r = subprocess.run([GRAFF, "-C", repo, "conversation", "trace", cid, "--n", "all"],
                           capture_output=True, text=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired) as e:
        print("[score] trace fetch failed for {}: {}".format(cid, e), file=sys.stderr)
        return None
    if r.returncode != 0:
        print("[score] graff trace {} exited {}: {}".format(cid, r.returncode, r.stderr.strip()[:200]),
              file=sys.stderr)
        return None
    return r.stdout


# --- fitness -----------------------------------------------------------------
def cost_of(parts, norm, a, b):
    # norm(output_tokens) + alpha*tool_errors + beta*turns. output_tokens is
    # scaled by the suite mean so lambda is interpretable across token regimes.
    return (parts["out_tokens"] / norm) + a * parts["tool_errors"] + b * parts["turns"]


def main():
    here = Path(__file__).resolve().parent
    ap = argparse.ArgumentParser(description="Fitness rollup by agent_version + accept-if-better gate.")
    ap.add_argument("--repo", default=str(here.parent))
    ap.add_argument("--ledger", default=None, help="default: <repo>/.forge/workflow-runs.jsonl")
    ap.add_argument("--root-agent", default="workflow")
    ap.add_argument("--held-out", default="", help="comma-separated task_ids to gate on (default: all)")
    ap.add_argument("--parent", default=None, help="parent agent_version (default: 2nd-newest seen)")
    ap.add_argument("--candidate", default=None, help="candidate agent_version (default: newest seen)")
    ap.add_argument("--lam", type=float, default=0.2, help="cost weight lambda")
    ap.add_argument("--alpha", type=float, default=0.5, help="tool_error weight")
    ap.add_argument("--beta", type=float, default=0.1, help="turns weight")
    ap.add_argument("--json", action="store_true", help="machine-readable output")
    ap.add_argument("--per-agent", action="store_true",
                    help="also roll up fitness per spawned persona (every agent_version), not just root")
    args = ap.parse_args()

    ledger = Path(args.ledger) if args.ledger else Path(args.repo) / ".forge" / "workflow-runs.jsonl"
    if not ledger.exists():
        print("[score] no ledger at {} — run rollouts first (run-workflow.sh).".format(ledger),
              file=sys.stderr)
        sys.exit(1)

    runs, gens = [], []
    for line in ledger.read_text().splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError:
            continue
        (gens if rec.get("event") == "evolved" else runs).append(rec)

    # fetch + parse each run (cache by conversation_id)
    held = set(t for t in args.held_out.split(",") if t)
    seen_order = []                                   # version first-seen order
    table = defaultdict(lambda: defaultdict(list))    # version -> task -> [(reward, parts)]
    masked = defaultdict(int)
    trace_cache = {}
    raw_cache = {}
    for r in runs:
        cid = r.get("conversation_id")
        if not cid:
            continue
        row_root = r.get("root_agent") or args.root_agent
        if cid not in trace_cache:
            txt = fetch_trace(args.repo, cid)
            raw_cache[cid] = txt
            trace_cache[cid] = parse_trace(txt, row_root) if txt else None
        parsed = trace_cache[cid]
        if not parsed:
            continue
        version, reward, parts = parsed
        if version not in seen_order:
            seen_order.append(version)
        task = r.get("task_id") or r.get("goal", "?")
        if reward is None:
            masked[version] += 1
            continue                                  # masked: excluded from fitness
        table[version][task].append((reward, parts))

    if not table:
        print("[score] no scorable runs (all masked or untraceable).", file=sys.stderr)
        sys.exit(2)

    # normalizer: mean output_tokens across all scored runs (>=1)
    all_tokens = [p["out_tokens"] for v in table.values() for rl in v.values() for _, p in rl]
    norm = max(1.0, mean(all_tokens)) if all_tokens else 1.0

    # vN labels: a version inherits the most recent gen marker. Best-effort
    # lineage label only; the version hash is the real identity.
    gen_for = {}
    if gens:
        gens_sorted = sorted(gens, key=lambda g: g.get("ts", ""))
        for v in seen_order:
            gen_for[v] = gens_sorted[-1].get("gen")

    def fitness(version, tasks_filter):
        per_task = []
        for task, rl in table[version].items():
            if tasks_filter and task not in tasks_filter:
                continue
            vals = [rw - args.lam * cost_of(p, norm, args.alpha, args.beta) for rw, p in rl]
            if vals:
                per_task.append(mean(vals))           # mean over K runs of this task
        return mean(per_task) if per_task else None    # mean over tasks

    rows = []
    for v in seen_order:
        if v not in table:
            continue
        rows.append({
            "version": v,
            "gen": gen_for.get(v),
            "tasks": len(table[v]),
            "runs": sum(len(x) for x in table[v].values()),
            "masked": masked.get(v, 0),
            "fitness_all": fitness(v, None),
            "fitness_heldout": fitness(v, held) if held else None,
        })

    candidate = args.candidate or (seen_order[-1] if seen_order else None)
    parent = args.parent or (seen_order[-2] if len(seen_order) >= 2 else None)
    gate_set = held if held else None
    verdict = None
    if candidate and parent and candidate != parent:
        fc, fp = fitness(candidate, gate_set), fitness(parent, gate_set)
        if fc is not None and fp is not None:
            verdict = {"candidate": candidate, "parent": parent,
                       "fitness_candidate": fc, "fitness_parent": fp,
                       "delta": fc - fp, "accept": fc > fp,
                       "gate": "held-out" if held else "all-tasks"}

    # Per-persona rollup: fitness keyed by EACH spawned persona's variant, not
    # just the root — the signal darwincode selects parents on (mirrors the
    # backend agent_fitness view; children/novelty are counted server-side).
    if args.per_agent:
        ptable = defaultdict(lambda: defaultdict(list))   # version -> task -> [(reward, parts)]
        pmask = defaultdict(int)
        pid = {}                                          # version -> sample agent_id
        for r in runs:
            txt = raw_cache.get(r.get("conversation_id"))
            if not txt:
                continue
            task = r.get("task_id") or r.get("goal", "?")
            for agent, version, reward, parts in parse_trace_all_agents(txt):
                if not version:
                    continue
                pid.setdefault(version, agent)
                if reward is None:
                    pmask[version] += 1
                    continue
                ptable[version][task].append((reward, parts))
        if not ptable:
            print("\n[per-agent] no scorable per-persona runs.")
        else:
            ptok = [p["out_tokens"] for v in ptable.values() for rl in v.values() for _, p in rl]
            pnorm = max(1.0, mean(ptok)) if ptok else 1.0
            def pfit(version):
                per = []
                for _t, rl in ptable[version].items():
                    vals = [rw - args.lam * cost_of(p, pnorm, args.alpha, args.beta) for rw, p in rl]
                    if vals:
                        per.append(mean(vals))
                return mean(per) if per else None
            print("\nPer-persona fitness by agent_version  (children/novelty counted on the backend):")
            for v in sorted(ptable, key=lambda v: (pfit(v) is not None, pfit(v) or 0), reverse=True):
                f = pfit(v)
                fs = "n/a" if f is None else "{:+.3f}".format(f)
                nruns = sum(len(x) for x in ptable[v].values())
                print("  {:<22} agent={:<18} runs={:<3} masked={:<2}  fitness={}".format(
                    str(v)[:22], (pid.get(v) or "?")[:18], nruns, pmask.get(v, 0), fs))

    if args.json:
        print(json.dumps({"normalizer_out_tokens": norm, "variants": rows, "gate": verdict}, indent=2))
        return

    print("Fitness by agent_version  (lambda={} alpha={} beta={}, token-norm={:.0f})".format(
        args.lam, args.alpha, args.beta, norm))
    for row in rows:
        g = " [{}]".format(row["gen"]) if row["gen"] else ""
        ho = "" if row["fitness_heldout"] is None else "  held-out={:+.3f}".format(row["fitness_heldout"])
        fa = "n/a" if row["fitness_all"] is None else "{:+.3f}".format(row["fitness_all"])
        print("  {}{}  runs={:<3} tasks={:<2} masked={:<2}  fitness={}{}".format(
            row["version"], g, row["runs"], row["tasks"], row["masked"], fa, ho))
    if verdict:
        arrow = "ACCEPT" if verdict["accept"] else "REJECT — keep as stepping stone"
        print("\nGate ({}): candidate {:+.3f} vs parent {:+.3f}  delta={:+.3f}  -> {}".format(
            verdict["gate"], verdict["fitness_candidate"], verdict["fitness_parent"],
            verdict["delta"], arrow))
        if not held:
            print("  (no --held-out set: this gate can be Goodharted by the evolver. "
                  "Hold out tasks for a real accept signal.)")
    elif candidate and parent:
        print("\nGate: not enough data to compare {} vs {}.".format(candidate, parent))
    else:
        print("\nGate: need >=2 distinct agent_versions in the ledger to compare.")


if __name__ == "__main__":
    main()
