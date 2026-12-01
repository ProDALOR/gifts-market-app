import { useLayoutEffect, useSyncExternalStore } from "react";
import { liveSocket } from "../live-socket";
import { usePageSlot } from "../app/navigation";
import { ActivityController } from "./controller";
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
  useLayoutEffect(() => {
    if (filters) controller.start(filters);
    else controller.stop();
  }, [controller, filters]);
  useLayoutEffect(() => () => controller.stop(), [controller]);
  return {
    ...(filters ? state : disabled),
    loadMore: controller.loadMore,
    retry: controller.retry,
    setPaused: controller.setPaused,
    reveal: controller.reveal,
  };
}
