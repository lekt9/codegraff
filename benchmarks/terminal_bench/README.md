# codegraff on Terminal-Bench 2.0

A [Harbor](https://tbench.ai) agent adapter that runs the `graff` CLI against
[Terminal-Bench 2.0](https://tbench.ai/leaderboard) tasks.

`codegraff_agent.py` is a `BaseInstalledAgent` that, inside each task container:

1. installs system deps and the released `graff` binary (`install.sh`, linux
   x86_64 / aarch64);
2. injects the host's `~/.forge` provider credentials so `graff` is
   authenticated;
3. runs `graff --prompt "<task instruction>"` headlessly and tees output to the
   trial's agent log.

## Prerequisites

- A container runtime exposing a Docker-compatible socket (Docker Desktop,
  Podman machine, OrbStack, or Colima — running).
- `harbor` installed (`uv tool install harbor` or `pipx install harbor`).
- `graff` authenticated **on the host**: `graff provider login`. The adapter
  copies `~/.forge/.credentials.json` + `~/.forge/.forge.toml` into the
  container; the active model is whatever `[session]` in the toml selects.

## Run

```bash
# from the codegraff repo root
./benchmarks/terminal_bench/run.sh                 # 1 task, smoke test
./benchmarks/terminal_bench/run.sh -l 32 -n 8      # 32 tasks, 8 concurrent
./benchmarks/terminal_bench/run.sh -t hello-world  # a single named task
```

Or invoke Harbor directly:

```bash
PYTHONPATH="$(pwd)/benchmarks/terminal_bench" \
harbor run \
  -d terminal-bench/terminal-bench-2 \
  --agent-import-path codegraff_agent:CodeGraff \
  -l 1 -n 1
```

Results land in `./jobs/<timestamp>/`. Per-trial `graff` output is at
`.../agent/codegraff.txt`; the verifier reward is at `.../verifier/reward.json`.

## Notes / known gaps

- Token accounting is not yet parsed from `graff`, so `populate_context_post_run`
  leaves the counters at their defaults rather than reporting fabricated numbers.
  The reward is unaffected (it comes from the verifier's filesystem checks).
- The container must reach the provider endpoint configured on the host. Tasks
  marked network-isolated will not be able to call the model.
