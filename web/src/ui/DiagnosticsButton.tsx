import { useState } from "react";
import type { DoctorReport, Slot, SlotTombstone } from "../api";
import { buildDiagnosticsBundle, diagnosticsFilename } from "../lib/diagnostics";
import { downloadText } from "../views/ChatView";
import { Button } from "./Button";

/// "Download diagnostics" button + pre-download caution note
/// (S-56): assembles doctor + slots + log lines into one JSON
/// file. `getLines` may fetch (Dashboard) or read already-visible
/// lines (Logs, filtered set included).
export function DiagnosticsButton({
  doctor,
  slots,
  tombstones,
  getLines,
  disabled,
}: {
  doctor: DoctorReport | null;
  slots: Slot[];
  tombstones?: SlotTombstone[];
  getLines: () => Promise<{ slotId: string; lines: string[] }>;
  disabled?: boolean;
}) {
  const [pending, setPending] = useState(false);
  const [failed, setFailed] = useState(false);
  return (
    <span className="flex flex-wrap items-center gap-2">
      <Button
        variant="ghost"
        pending={pending}
        disabled={disabled}
        onClick={() => {
          setPending(true);
          setFailed(false);
          getLines()
            .then((logs) => {
              const bundle = buildDiagnosticsBundle({
                doctor,
                slots,
                tombstones,
                logsSlotId: logs.slotId,
                logsLines: logs.lines,
              });
              downloadText(
                diagnosticsFilename(),
                JSON.stringify(bundle, null, 2),
                "application/json",
              );
            })
            .catch(() => setFailed(true))
            .finally(() => setPending(false));
        }}
      >
        Download diagnostics
      </Button>
      <span className="text-xs text-faint">
        May contain paths — review before sharing.
        {failed ? " Diagnostics fetch failed; try again." : ""}
      </span>
    </span>
  );
}
