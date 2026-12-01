import type { TraitFilters } from "../market.ts";
import { selectionFromParams, selectionParams } from "../market-selection.ts";
import {
  activityKinds,
  activityTabs,
  activityTab,
  emptyFilters,
  normalizeActivityFilters,
} from "./model.ts";
import type { ActivityFilters, ActivityKind, DealSort } from "./model.ts";
export type ActivityChoice = {
  collection: string;
  venue: string;
  traits: TraitFilters;
  kinds: ActivityKind[];
  deals?: DealSort;
  error?: string;
};
export function readActivityChoice(params: URLSearchParams): ActivityChoice {
  const empty: ActivityChoice = {
    collection: "",
    venue: "",
    traits: {},
    kinds: [],
  };
  try {
    const { filters, gift, period } = selectionFromParams(params);
    if (params.getAll("events").length > 1)
      throw Error("Repeated event filter");
    if (params.getAll("deals").length > 1) throw Error("Repeated deal sort");
    const sort = params.get("deals");
    if (sort !== null && sort !== "best" && sort !== "newest")
      throw Error("Unknown deal sort");
    const deals = sort ?? (params.get("below") === "1" ? "best" : undefined);
    const kinds = params.get("events")?.split(",") ?? [];
    if (kinds.some((kind) => !Object.hasOwn(activityKinds, kind)))
      throw Error("Unknown event type");
    if (filters.number || filters.price || gift || period)
      throw Error("This filter is not available in Feed");
    return {
      collection: filters.collection_id || "",
      venue: filters.venue_id || "",
      traits: {
        models: filters.models,
        backdrops: filters.backdrops,
        patterns: filters.patterns,
      },
      kinds: deals ? [] : ([...new Set(kinds)] as ActivityKind[]),
      ...(deals ? { deals } : {}),
    };
  } catch (error) {
    return {
      ...empty,
      error: error instanceof Error ? error.message : "Invalid feed filters",
    };
  }
}
export function activityParams(choice: ActivityChoice, currency: string) {
  const params = selectionParams({
    filters: {
      collection_id: choice.collection || undefined,
      currency_id: currency,
      venue_id: choice.venue || null,
      models: choice.traits.models || [],
      backdrops: choice.traits.backdrops || [],
      patterns: choice.traits.patterns || [],
      number: null,
      price: null,
    },
  });
  params.delete("mode");
  if (choice.deals) params.set("deals", choice.deals);
  else if (choice.kinds.length)
    params.set("events", [...new Set(choice.kinds)].sort().join(","));
  return params;
}
/** The feed accepts native IDs. Scoped catalog data resolves aliases without fetching every collection. */
export function activityFilters(
  choice: ActivityChoice,
  collection: string,
  currency: string,
  traits: TraitFilters = choice.traits,
): ActivityFilters {
  if (choice.error) throw Error(choice.error);
  if (!collection && Object.values(traits).some((ids) => ids?.length))
    throw Error("Choose a collection for attribute filters");
  if (
    [collection, ...Object.values(traits).flatMap((ids) => ids || [])].some(
      (id) => id.startsWith("@"),
    )
  )
    throw Error("Choose available collection attributes");
  if (Object.values(traits).some((ids) => new Set(ids).size > 32))
    throw Error("Choose up to 32 values per attribute");
  return normalizeActivityFilters({
    ...emptyFilters(),
    collections: collection ? [collection] : [],
    currencies: [currency],
    venues: choice.venue ? [choice.venue] : [],
    kinds: choice.deals
      ? ["listed", "repriced"]
      : choice.kinds.length
        ? choice.kinds
        : activityTabs.Latest,
    significant_only: !choice.deals && activityTab(choice.kinds) === "Latest",
    below_estimate: Boolean(choice.deals),
    models: traits.models || [],
    backdrops: traits.backdrops || [],
    patterns: traits.patterns || [],
  });
}
