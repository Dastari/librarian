import { SettingRow } from "glass-ux/setting-row";
import { toast } from "glass-ux/toast";
import { useState } from "react";

import { Button } from "@/components/ui";
import { SHOW_MODES } from "@/features/acquisition/mode";
import { ShowMonitoringDialog, monitoringSummary } from "@/features/acquisition/ShowMonitoringDialog";
import type { AutoDownloadMode } from "@/graphql/generated/graphql";
import { formatDate } from "@/lib/format";

/** What a show's monitoring choice is, and a way to change it (saved straight away, not with the form). */
export function ShowMonitoringRow({ showId, showName, mode, monitorFrom }: { showId: string; showName: string; mode: AutoDownloadMode; monitorFrom?: string | null }) {
  const [open, setOpen] = useState(false);
  const choice = SHOW_MODES.find((item) => item.key === mode) ?? SHOW_MODES[0]!;
  const since = mode === "FUTURE" && monitorFrom ? ` Episodes airing from ${formatDate(monitorFrom)}.` : "";
  return (
    <>
      <SettingRow
        label={`Automatic downloads: ${choice.label}`}
        description={`${choice.help}${since}`}
        control={<Button size="sm" variant="secondary" onPress={() => setOpen(true)}>Change…</Button>}
      />
      <ShowMonitoringDialog
        open={open}
        onOpenChange={setOpen}
        showId={showId}
        showName={showName}
        mode={mode}
        onSaved={(result) => { toast.success(monitoringSummary(result.show?.autoDownloadMode ?? "NONE", result)); }}
      />
    </>
  );
}
