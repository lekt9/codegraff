use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::session::SessionSnapshotDto;

/// Where a slash-command originates, mirroring how the REPL groups its
/// completion entries.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "CommandKind")]
pub enum CommandKindDto {
    /// A built-in command from the `AppCommand` enum.
    Builtin,
    /// A per-agent switch command (`agent-<id>`).
    Agent,
    /// A user-defined workflow command (`⚙`).
    Workflow,
}

/// A single autocompletable graff command, surfaced to the GUI prompt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "CommandDescriptor")]
pub struct CommandDescriptorDto {
    /// Canonical command name (without the leading slash).
    pub name: String,
    /// Short, human-readable usage description.
    pub usage: String,
    /// Alternate names that also resolve to this command.
    pub aliases: Vec<String>,
    /// Origin of the command.
    pub kind: CommandKindDto,
    /// Optional payload: agent id for `Agent`, prompt text for `Workflow`.
    pub value: Option<String>,
    /// True for the agent-switch shorthands (`act`/`plan`/`sage`).
    pub is_agent_switch: bool,
}

/// The outcome of executing a command via `run_command`. Exactly one of the
/// payload fields is populated, telling the GUI how to surface the result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "CommandRunResult")]
pub struct CommandRunResultDto {
    /// Heading for the result dialog.
    pub title: String,
    /// Informational text to display in a dialog (monospace). `None` when the
    /// command mutated state instead of producing output.
    pub body: Option<String>,
    /// A refreshed session snapshot to apply when the command changed state
    /// (e.g. compaction, rename).
    pub snapshot: Option<SessionSnapshotDto>,
    /// A filesystem path the command wrote to (e.g. `/dump`), surfaced to the
    /// user so they can locate the output.
    pub saved_path: Option<String>,
}
