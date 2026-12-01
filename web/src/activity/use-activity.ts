import { useLayoutEffect, useSyncExternalStore } from "react";
import { liveSocket } from "../live-socket";
import { usePageSlot } from "../app/navigation";
import { ActivityController } from "./controller";
import { normalizeActivityFilters } from "./model";
import type { ActivityFilters } from "./model";
const disabled = {
  events: [],
  pendingCount: 0,
  pendingOverflow: false,
  status: "Choose filters",
  ready: false,
  hasMore: false,
  loadingMore: false,
  error: "",
  pageError: "",
  notice: "",
};
export function useActivity(filters: ActivityFilters | null) {
  const { current: controller } = usePageSlot(
    "activity.controller",
    () => new ActivityController(liveSocket),
  );
  const state = useSyncExternalStore(
    controller.subscribe,
    controller.getSnapshot,
  );
  const key = JSON.stringify(filters && normalizeActivityFilters(filters));
  useLayoutEffect(() => {
    if (filters) controller.start(filters);
    return () => controller.stop();
  }, [controller, key]);
  return {
    ...(filters ? state : disabled),
    loadMore: controller.loadMore,
    retry: controller.retry,
    setPaused: controller.setPaused,
    reveal: controller.reveal,
  };
}
