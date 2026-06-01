import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/Dialog";
import type { CommandRunResult } from "@/services/desktop/types/contracts";

interface CommandResultDialogProps {
  result: CommandRunResult | null;
  onClose: () => void;
}

export function CommandResultDialog({
  result,
  onClose,
}: CommandResultDialogProps) {
  return (
    <Dialog
      open={result != null}
      onOpenChange={(next) => {
        if (!next) {
          onClose();
        }
      }}
    >
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <DialogTitle>{result?.title ?? "Command"}</DialogTitle>
        </DialogHeader>
        {result?.savedPath != null ? (
          <p className="text-muted-foreground">
            Saved to{" "}
            <code className="text-foreground">{result.savedPath}</code>
          </p>
        ) : null}
        {result?.body != null ? (
          <pre className="max-h-[60vh] overflow-auto rounded-md bg-foreground/5 p-3 font-mono text-xs whitespace-pre-wrap text-foreground">
            {result.body}
          </pre>
        ) : null}
        <DialogFooter showCloseButton />
      </DialogContent>
    </Dialog>
  );
}
