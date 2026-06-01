import { useCallback, useState } from "react";

import { useSettingsNavigation } from "@/app/settingsNavigationContext";
import { sessionStore } from "@/app/sessionStore";
import * as desktopClient from "@/services/desktop/client";
import type {
  ChatBinding,
  CommandDescriptor,
  CommandRunResult,
} from "@/services/desktop/types/contracts";

import { usePrompt } from "./usePrompt";
import { useSessionActions } from "./useSession";

/** Commands executed in the backend via `run_slash_command`. */
const BACKEND_COMMANDS = new Set([
  "help",
  "usage",
  "tools",
  "skill",
  "info",
  "workspace-status",
  "sync-status",
  "workspace-info",
  "sync-info",
  "workspace-init",
  "sync-init",
  "trace",
  "dump",
  "rename",
]);

/** Commands that need free-form arguments before they can run. */
const ARG_COMMANDS = new Set(["rename"]);

interface ParsedCommand {
  name: string;
  args: string[];
}

function parseSlashCommand(draft: string): ParsedCommand | null {
  const match = /^\/([\w-]+)(?:\s+([\s\S]*))?$/.exec(draft.trim());
  if (match == null) {
    return null;
  }
  const rest = match[2]?.trim() ?? "";
  return {
    name: match[1],
    args: rest.length > 0 ? rest.split(/\s+/) : [],
  };
}

/**
 * Routes accepted slash-commands to GUI actions, backend execution, or, when a
 * command needs arguments, completes it into the draft so the user can finish
 * and submit. Surfaces informational results through a dialog.
 */
export function useCommandRouter(binding?: ChatBinding | null): {
  workspacePath: string | null;
  handleCommandSelect: (command: CommandDescriptor) => void;
  /** Returns true if the draft was dispatched as a command (skip send). */
  trySubmitAsCommand: (draft: string) => boolean;
  commandResult: CommandRunResult | null;
  dismissCommandResult: () => void;
} {
  const { setPlanningMode, setPromptDraft } = usePrompt(binding);
  const { startNewChat, archiveConversation } = useSessionActions();
  const { openProviderSettings } = useSettingsNavigation();
  const workspacePath = binding?.workspacePath ?? null;
  const conversationId = binding?.conversationId ?? null;
  const [commandResult, setCommandResult] = useState<CommandRunResult | null>(
    null,
  );

  const runBackend = useCallback(
    (name: string, args: string[]) => {
      void desktopClient
        .runSlashCommand({ name, args, workspacePath, conversationId })
        .then((result) => {
          if (result.snapshot != null) {
            sessionStore.getState().applySessionSnapshot(result.snapshot);
          }
          if (result.body != null || result.savedPath != null) {
            setCommandResult(result);
          }
        })
        .catch((error: unknown) => {
          setCommandResult({
            title: "Command failed",
            body: error instanceof Error ? error.message : String(error),
            snapshot: null,
            savedPath: null,
          });
        });
    },
    [conversationId, workspacePath],
  );

  // Runs a command with already-parsed arguments. Returns true when handled.
  const dispatch = useCallback(
    (name: string, args: string[]): boolean => {
      switch (name) {
        case "plan":
        case "muse":
          setPlanningMode(true);
          return true;
        case "act":
        case "forge":
          setPlanningMode(false);
          return true;
        case "new":
          void startNewChat(workspacePath ?? undefined);
          return true;
        case "login":
        case "provider":
        case "logout":
          openProviderSettings();
          return true;
        case "delete":
          if (workspacePath != null && conversationId != null) {
            void archiveConversation(workspacePath, conversationId);
          }
          return true;
        case "compact":
          if (binding != null) {
            void desktopClient
              .compactConversation(binding)
              .then((snapshot) => {
                sessionStore.getState().applySessionSnapshot(snapshot);
              })
              .catch(() => null);
          }
          return true;
        default:
          if (BACKEND_COMMANDS.has(name)) {
            runBackend(name, args);
            return true;
          }
          return false;
      }
    },
    [
      archiveConversation,
      binding,
      conversationId,
      openProviderSettings,
      runBackend,
      setPlanningMode,
      startNewChat,
      workspacePath,
    ],
  );

  const handleCommandSelect = useCallback(
    (command: CommandDescriptor) => {
      // Commands that need arguments are completed into the draft so the user
      // can type the arguments, then submit.
      if (ARG_COMMANDS.has(command.name)) {
        setPromptDraft(`/${command.name} `);
        return;
      }
      if (dispatch(command.name, [])) {
        setPromptDraft("");
        return;
      }
      // Not wired yet: complete into the draft as a typing aid.
      setPromptDraft(`/${command.name} `);
    },
    [dispatch, setPromptDraft],
  );

  const trySubmitAsCommand = useCallback(
    (draft: string): boolean => {
      const parsed = parseSlashCommand(draft);
      if (parsed == null) {
        return false;
      }
      const handled = dispatch(parsed.name, parsed.args);
      if (handled) {
        setPromptDraft("");
      }
      return handled;
    },
    [dispatch, setPromptDraft],
  );

  return {
    workspacePath,
    handleCommandSelect,
    trySubmitAsCommand,
    commandResult,
    dismissCommandResult: () => setCommandResult(null),
  };
}
