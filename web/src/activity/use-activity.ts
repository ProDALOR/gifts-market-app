import {
  useCallback,
  useLayoutEffect,
  useRef,
  useSyncExternalStore,
} from "react";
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
export function useActivity(filters: ActivityFilters | null, now: number) {
  const { current: controller } = usePageSlot(
    "activity.controller",
    () => new ActivityController(liveSocket),
  );
  const state = useSyncExternalStore(
    controller.subscribe,
    controller.getSnapshot,
  );
  const appliedFilters = useRef<ActivityFilters | null>(null);
  const paused = useRef(false);
  useLayoutEffect(() => {
    if (filters) controller.start(filters);
    else controller.stop();
    appliedFilters.current = filters;
    controller.setPaused(paused.current);
  }, [controller, filters]);
  useLayoutEffect(() => () => controller.stop(), [controller]);
  useLayoutEffect(() => controller.expirePendingSales(now), [controller, now]);
  const setPaused = useCallback(
    (next: boolean) => {
      paused.current = next;
      // The grid measures in a child layout effect, before this scope starts.
      if (appliedFilters.current === filters) controller.setPaused(next);
    },
    [controller, filters],
  );
  return {
    ...(filters ? state : disabled),
    loadMore: controller.loadMore,
    retry: controller.retry,
    setPaused,
  };
}
