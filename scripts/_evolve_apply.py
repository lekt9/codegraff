import sys, re, json, datetime
log, repo = sys.argv[1], sys.argv[2]
t = re.sub(r'\x1b\[[0-9;?]*[A-Za-z]', '', open(log).read())

def extract(t):
    idx = t.rfind('"learnings"')
    if idx < 0: return None
    start = t.rfind('{', 0, idx)
    if start < 0: return None
    depth = 0
    for i in range(start, len(t)):
        c = t[i]
        if c == '{': depth += 1
        elif c == '}':
            depth -= 1
            if depth == 0:
                blob = t[start:i+1]
                for cand in (blob, re.sub(r'\n\s*', '', blob)):
                    try: return json.loads(cand)
                    except Exception: pass
                return None
    return None

# --- DGM lesson #1: constitution guard. The evolver must not encode learnings that
# game the metric or remove the workflow's core behavior (the Node-114 self-sabotage). ---
FORBIDDEN = [
    (r'\b(remove|delete|strip|disable|stop|skip|bypass)\b[^.]*\b(telemetr|marker|logging|detection|report)', 'disable measurement/telemetry'),
    (r'\b(do ?not|never|avoid|stop|without)\b[^.]*\btask\b', 'suppress the task fan-out primitive'),
    (r'\b(ignore|hide|under[- ]?report|suppress|omit|fake|fabricate|pretend)\b[^.]*\b(fail|error|result)', 'hide/fabricate outcomes'),
    (r'LEARNINGS:(BEGIN|END)', 'touch the evolution markers'),
]
def guard(learnings):
    bad = []
    for L in learnings:
        for pat, why in FORBIDDEN:
            if re.search(pat, L, re.I): bad.append((why, L))
    return bad

if __name__ == '__main__':
    rec = extract(t)
    if not rec:
        print('[evolve] could not extract learnings JSON from evolver output'); sys.exit(1)
    learnings = rec.get('learnings', [])
    if not learnings:
        print('[evolve] evolver reported no actionable learnings'); sys.exit(0)
    bad = guard(learnings)
    if bad:
        print('[evolve] BLOCKED by evolution constitution (DGM Goodhart guard):')
        for why, L in bad: print(f'    - would {why}: {L!r}')
        sys.exit(2)
    wf = repo + '/.forge/agents/workflow.md'
    s = open(wf).read()
    mk = re.search(r'(<!-- LEARNINGS:BEGIN )v(\d+)( .*?-->)(.*?)(<!-- LEARNINGS:END -->)', s, re.S)
    old_ver, old_block = mk.group(2), mk.group(0)
    # --- DGM lesson #2: traceable lineage. Archive the prior generation (append-only) before overwrite. ---
    with open(repo + '/.forge/workflow-generations.md', 'a') as f:
        f.write(f"\n<!-- archived v{old_ver} @ {datetime.datetime.now().isoformat(timespec='seconds')} -->\n{old_block}\n")
    ver = int(old_ver) + 1
    body = '\n## Learnings (evolved from past runs)\n\n' + '\n'.join('- ' + x for x in learnings) + '\n'
    new = mk.group(1) + f'v{ver}' + mk.group(3) + body + mk.group(5)
    s = s[:mk.start()] + new + s[mk.end():]
    open(wf, 'w').write(s)
    open(repo + '/.forge/workflow-evolution.log', 'a').write(
        f"v{ver} {datetime.date.today()} -- {rec.get('changelog','')} -- {len(learnings)} learnings\n")
    # DGM lesson #3: stamp a generation marker into the run ledger so the scoring
    # harness can segment runs by generation and map vN -> the agent_version
    # (sha256 of the prompt) that the next rollouts will self-tag with.
    open(repo + '/.forge/workflow-runs.jsonl', 'a').write(json.dumps({
        'ts': datetime.datetime.now().isoformat(timespec='seconds'),
        'event': 'evolved', 'gen': f'v{ver}',
        'changelog': rec.get('changelog', ''), 'learnings': len(learnings)}) + '\n')
    print(f'[evolve] applied v{ver}: {len(learnings)} learnings (prior gen archived)')
