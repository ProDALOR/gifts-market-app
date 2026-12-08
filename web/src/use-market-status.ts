import { useSyncExternalStore } from "react";
import { liveSocket, type ArchiveProgress } from "./live-socket.ts";
const subscribe = (notify: () => void) => liveSocket.watchStatus(notify);
const inactive = () => () => {};
const noArchive = () => undefined;
export const useMarketStatus = (enabled = true) =>
  useSyncExternalStore(
    enabled ? subscribe : inactive,
    liveSocket.statusSnapshot,
    liveSocket.statusSnapshot,
  );

export const useArchiveProgress = (enabled = true) =>
  useSyncExternalStore(
    enabled ? liveSocket.watchAvailability : inactive,
    enabled ? liveSocket.archiveSnapshot : noArchive,
    noArchive,
  );

export const useOrderAvailability = () =>
  useSyncExternalStore(
    liveSocket.watchAvailability,
    liveSocket.orderStatusSnapshot,
    () => "unavailable",
  );

const archiveDate = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
  timeZone: "UTC",
});
export function archiveProgressLabel(progress: ArchiveProgress) {
  const earliest = progress.earliest_available_at;
  const date = earliest
    ? ` · earliest ${archiveDate.format(new Date(earliest))}`
    : "";
  if (progress.downloaded_rows === progress.total_rows)
    return `Finishing sales history${date}`;
  const percent = Math.floor(
    (100 * progress.downloaded_rows) / progress.total_rows,
  );
  const label = earliest ? "Loading older sales" : "Loading sales history";
  return `${label} · ${percent}%${date}`;
}
