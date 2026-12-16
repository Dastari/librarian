import { Outlet } from "@tanstack/react-router";
import { IconCloudDownload, IconDownload } from "glass-ux/icons";

import { SegmentTabs, type TabItem } from "@/components/ui";

export const DOWNLOADS_TABS: TabItem[] = [
  { key: "torrents", label: "Torrents", href: "/downloads", icon: IconDownload },
  { key: "usenet", label: "Usenet", href: "/downloads/usenet", icon: IconCloudDownload },
];

/**
 * Downloads shell: routed tabs for Torrents and Usenet stay pinned above each bounded table.
 */
export function DownloadsLayout() {
  return (
    <div data-print-flow className="page-gutter flex min-h-0 min-w-0 flex-1 flex-col gap-3 overflow-clip py-4 md:py-6 [@media(max-height:35rem)]:gap-2 [@media(max-height:35rem)]:py-2">
      <div className="shrink-0" data-nav-section>
        <SegmentTabs ariaLabel="Download sources" items={DOWNLOADS_TABS} />
      </div>
      <div data-print-flow className="flex min-h-0 min-w-0 flex-1 flex-col overflow-clip">
        <Outlet />
      </div>
    </div>
  );
}
