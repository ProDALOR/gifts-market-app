import { liveSocket } from "../live-socket";
import { resolveSelector } from "./aliases.ts";
import { useLayoutEffect, useMemo, useSyncExternalStore } from "react";
import { CatalogController } from "./controller";
import type { CatalogMode } from "./controller";
import { useSharedCatalog } from "./provider";
import type { CatalogOption } from "../market";
const empty: ReadonlyMap<string, CatalogOption> = new Map();
/** React renders controller state; requests and live-update recovery live in the controller. */
const noPreviews: readonly string[] = [];
export function useCatalog(
  selectedId: string,
  previews: readonly string[] = noPreviews,
  mode: CatalogMode = "directory",
) {
  const shared = useSharedCatalog();
  const controller = useMemo(() => shared ?? new CatalogController(), [shared]);
  const state = useSyncExternalStore(
    controller.subscribe,
    controller.getSnapshot,
  );
  const resolvedId =
    mode === "directory"
      ? (resolveSelector(state.types, selectedId)?.id ?? selectedId)
      : selectedId;
  useLayoutEffect(
    () => controller.scope(resolvedId, previews),
    [controller, resolvedId, previews],
  );
  useLayoutEffect(() => {
    const unsubscribe = liveSocket.watchSuspension((suspended) => {
      if (suspended) controller.suspend();
      else controller.start(mode);
    });
    return () => {
      unsubscribe();
      if (shared) controller.suspend();
      else controller.close();
    };
  }, [controller, shared, mode]);
  const cached = controller.peekOptions(resolvedId);
  const view =
    state.selectedId === resolvedId
      ? state
      : {
          ...state,
          item:
            mode === "collection"
              ? controller.peekCollection(resolvedId)
              : state.types.find((row) => row.id === resolvedId),
          options: cached ?? empty,
          optionsLoading: !!selectedId && cached === undefined,
          optionsError: "",
        };
  return {
    ...view,
    sharedOptions: controller.peekOptions("") ?? empty,
    retryOptions: controller.retryOptions,
    retryCatalog: controller.retryCatalog,
  };
}

/** An exact collection ID can use the shared cache without opening Market's directory. */
export const useCollectionCatalog = (id: string) =>
  useCatalog(id, noPreviews, "collection");
