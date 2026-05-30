"""Terminal-Bench 2.0 (Harbor) agent adapter for codegraff's ``graff`` CLI.

Harbor drives an agent inside a fresh task container. This adapter:

1. ``install`` — installs system deps, then the released ``graff`` binary via the
   official installer into ``~/.local/bin`` (supports linux x86_64 + aarch64).
2. ``run`` — injects the host's provider credentials so ``graff`` is
   authenticated, then runs ``graff --prompt <instruction>`` headlessly and tees
   the output to the trial's agent log.

Run it from the repo root:

    PYTHONPATH="$(pwd)/benchmarks/terminal_bench" \
    harbor run -d terminal-bench/terminal-bench-2 \
      --agent-import-path codegraff_agent:CodeGraff \
      -t <task> -n 1

The model is whatever the host ``~/.forge/.forge.toml`` ``[session]`` selects;
authenticate once on the host with ``graff provider login`` before running.
"""

import os
import re
import shlex
from pathlib import Path

from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from harbor.models.trial.paths import EnvironmentPaths

CODEGRAFF_INSTALL_URL = (
    "https://github.com/justrach/codegraff/releases/latest/download/install.sh"
)
_HOST_FORGE_DIR = Path(os.path.expanduser("~/.forge"))


class CodeGraff(BaseInstalledAgent):
    """Runs the ``graff`` CLI as a Terminal-Bench agent."""

    # graff does not yet emit Harbor's ATIF trajectory format.
    SUPPORTS_ATIF: bool = False

    @staticmethod
    def name() -> str:
        return "codegraff"

    def get_version_command(self) -> str | None:
        return 'export PATH="$HOME/.local/bin:$PATH"; graff --version'

    def parse_version(self, stdout: str) -> str:
        match = re.search(r"(\d+\.\d+\.\d+)", stdout)
        return match.group(1) if match else stdout.strip()

    async def install(self, environment: BaseEnvironment) -> None:
        # System dependencies (root): the installer needs curl + certs; git is
        # commonly required by the tasks themselves.
        await self.exec_as_root(
            environment,
            command=(
                "if command -v apt-get >/dev/null 2>&1; then"
                "  apt-get update && apt-get install -y curl ca-certificates bash git;"
                " elif command -v apk >/dev/null 2>&1; then"
                "  apk add --no-cache curl ca-certificates bash git libgcc;"
                " elif command -v dnf >/dev/null 2>&1; then"
                "  dnf install -y curl ca-certificates bash git;"
                " elif command -v yum >/dev/null 2>&1; then"
                "  yum install -y curl ca-certificates bash git;"
                " else echo 'no known package manager; assuming curl present' >&2; fi"
            ),
            env={"DEBIAN_FRONTEND": "noninteractive"},
            timeout_sec=600,
        )
        # Install graff (agent user) into ~/.local/bin via the official installer.
        await self.exec_as_agent(
            environment,
            command=(
                "set -eu; "
                f"curl -fsSL {shlex.quote(CODEGRAFF_INSTALL_URL)} | sh && "
                "echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.bashrc && "
                'export PATH="$HOME/.local/bin:$PATH" && graff --version'
            ),
            timeout_sec=600,
        )

    async def _inject_credentials(self, environment: BaseEnvironment) -> None:
        """Copy the host's graff provider credentials into the container.

        graff reads providers from ``~/.forge/.credentials.json`` and its active
        model from ``~/.forge/.forge.toml``. There is no env-var key path, so we
        upload the host files. Auto-update is disabled so graff does not try to
        self-update on first run inside the container.
        """
        creds = _HOST_FORGE_DIR / ".credentials.json"
        toml = _HOST_FORGE_DIR / ".forge.toml"
        if not creds.exists():
            raise RuntimeError(
                f"No graff credentials at {creds}. "
                "Authenticate on the host first: `graff provider login`."
            )

        await self.exec_as_agent(environment, command="mkdir -p $HOME/.forge")

        await environment.upload_file(creds, "/tmp/cg_credentials.json")
        await self.exec_as_agent(
            environment,
            command=(
                "cp /tmp/cg_credentials.json $HOME/.forge/.credentials.json && "
                "chmod 600 $HOME/.forge/.credentials.json"
            ),
        )

        if toml.exists():
            await environment.upload_file(toml, "/tmp/cg_forge.toml")
            await self.exec_as_agent(
                environment,
                command=(
                    "cp /tmp/cg_forge.toml $HOME/.forge/.forge.toml && "
                    "sed -i 's/^auto_update = true/auto_update = false/' "
                    "$HOME/.forge/.forge.toml 2>/dev/null || true"
                ),
            )

    @with_prompt_template
    async def run(
        self, instruction: str, environment: BaseEnvironment, context: AgentContext
    ) -> None:
        await self._inject_credentials(environment)

        escaped_instruction = shlex.quote(instruction)
        log_path = (EnvironmentPaths.agent_dir / "codegraff.txt").as_posix()

        await self.exec_as_agent(
            environment,
            command=(
                'export PATH="$HOME/.local/bin:$PATH"; '
                f"graff --prompt {escaped_instruction} "
                f"2>&1 </dev/null | tee {shlex.quote(log_path)}"
            ),
            env={"CODEGRAFF_DISABLE_UPDATE": "1"},
        )

    def populate_context_post_run(self, context: AgentContext) -> None:
        # graff does not yet expose per-run token accounting in a parseable form;
        # leave the counters at their defaults rather than reporting fabricated
        # numbers. The reward still comes from the verifier's filesystem checks.
        return
