import { useCallback } from "react";

import { useConversationSession } from "../hooks/useSession";
import { usePrompt } from "../hooks/usePrompt";
import { useCommandRouter } from "../hooks/useCommandRouter";
import { CommandResultDialog } from "./CommandResultDialog";
import { FollowupComposer } from "./FollowupComposer";
import { PromptActionAlert } from "./PromptActionAlert";
import { PromptInputCard } from "./PromptInputCard";
import { SessionTodoDock } from "./conversation-panel/SessionTodoDock";
import { useSettingsNavigation } from "@/app/settingsNavigationContext";
import type { PromptComposerProps } from "./types/prompt";

export function PromptComposer({ binding }: PromptComposerProps) {
  const {
    canCompose,
    followupRequest,
    isPlanningMode,
    isRequestActive,
    isSendingPrompt,
    promptSettings,
    promptDraft,
    setPlanningMode,
    setPromptDraft,
    stopPrompt,
    submitPrompt,
    updatePromptSettings,
  } = usePrompt(binding);
  const { todos } = useConversationSession(binding);
  const { openProviderSettings } = useSettingsNavigation();
  const {
    workspacePath,
    handleCommandSelect,
    trySubmitAsCommand,
    commandResult,
    dismissCommandResult,
  } = useCommandRouter(binding);
  const requiresProviderSetup =
    promptSettings != null && promptSettings.availableModels.length === 0;

  const handleSubmit = useCallback(async () => {
    if (trySubmitAsCommand(promptDraft)) {
      return;
    }
    await submitPrompt();
  }, [promptDraft, submitPrompt, trySubmitAsCommand]);

  return (
    <div className="px-6 pb-6">
      <SessionTodoDock isRequestActive={isRequestActive} todos={todos} />
      {followupRequest != null ? (
        <FollowupComposer
          key={followupRequest.followupId}
          followupRequest={followupRequest}
        />
      ) : (
        <>
          {requiresProviderSetup ? (
            <PromptActionAlert
              title="No provider is configured"
              description="Configure at least one provider to start chatting."
              actionLabel="Configure"
              onAction={openProviderSettings}
            />
          ) : null}
          <PromptInputCard
            canCompose={canCompose}
            isRequestActive={isRequestActive}
            isSendingPrompt={isSendingPrompt}
            isPlanningMode={isPlanningMode}
            promptSettings={promptSettings}
            promptDraft={promptDraft}
            isInputDisabled={requiresProviderSetup}
            workspacePath={workspacePath}
            onCommandSelect={handleCommandSelect}
            setPlanningMode={setPlanningMode}
            setPromptDraft={setPromptDraft}
            stopPrompt={stopPrompt}
            submitPrompt={handleSubmit}
            updatePromptSettings={updatePromptSettings}
          />
        </>
      )}
      <CommandResultDialog
        result={commandResult}
        onClose={dismissCommandResult}
      />
    </div>
  );
}
