import type { TraitFilters } from "../market.ts";
import { selectionFromParams, selectionParams } from "../market-selection.ts";
import {
  activityKinds,
  emptyFilters,
  normalizeActivityFilters,
} from "./model.ts";
import type { ActivityFilters, ActivityKind } from "./model.ts";
export const ACTIVITY_TRAIT_LIMIT = 32;
export const ACTIVITY_TRAIT_LIMIT_MESSAGE = `Choose up to ${ACTIVITY_TRAIT_LIMIT} values per attribute`;
export const activitySelectionKeys = new Set([
  "currency",
  "f",
  "collection",
  "filters",
  "venue",
  "events",
  "activity",
]);
export type ActivityChoice = {
  collection: string;
  venue: string;
  traits: TraitFilters;
  kinds: ActivityKind[];
  interesting: boolean;
  error?: string;
};
export function readActivityChoice(params: URLSearchParams): ActivityChoice {
  const empty: ActivityChoice = {
    collection: "",
    venue: "",
    traits: {},
    kinds: [],
    interesting: true,
  };
  try {
    const { filters, period } = selectionFromParams(params);
    if (params.getAll("events").length > 1)
      throw Error("Repeated event filter");
    if (params.getAll("activity").length > 1)
      throw Error("Repeated activity filter");
    const activity = params.get("activity");
    if (activity !== null && activity !== "interesting" && activity !== "all")
      throw Error("Unknown activity filter");
    const kinds = params.get("events")?.split(",") ?? [];
    if (kinds.some((kind) => !Object.hasOwn(activityKinds, kind)))
      throw Error("Unknown event type");
    if (filters.number || filters.price || params.has("gift") || period)
      throw Error("This filter is not available in Feed");
    return {
      collection: filters.collection_id || "",
      venue: filters.venue_id || "",
      traits: {
        models: filters.models,
        backdrops: filters.backdrops,
        patterns: filters.patterns,
      },
      kinds: [...new Set(kinds)] as ActivityKind[],
      interesting:
        activity === "interesting" || (activity === null && !kinds.length),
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
  params.set("activity", choice.interesting ? "interesting" : "all");
  if (choice.kinds.length)
    params.set("events", [...new Set(choice.kinds)].sort().join(","));
  return params;
}
/** Shared traits may use aliases. Collection and model selections resolve to native IDs. */
export function activityFilters(
  choice: ActivityChoice,
  collection: string,
  currency: string,
  traits: TraitFilters = choice.traits,
): ActivityFilters {
  if (choice.error) throw Error(choice.error);
  if (!collection && traits.models?.length)
    throw Error("Choose a collection for model filters");
  if ([collection, ...(traits.models ?? [])].some((id) => id.startsWith("@")))
    throw Error("Choose available collection attributes");
  if (
    Object.values(traits).some(
      (ids) => new Set(ids).size > ACTIVITY_TRAIT_LIMIT,
    )
  )
    throw Error(ACTIVITY_TRAIT_LIMIT_MESSAGE);
  return normalizeActivityFilters({
    ...emptyFilters(),
    collections: collection ? [collection] : [],
    currencies: [currency],
    venues: choice.venue ? [choice.venue] : [],
    kinds: choice.kinds,
    interesting_only: choice.interesting,
    models: traits.models || [],
    backdrops: traits.backdrops || [],
    patterns: traits.patterns || [],
  });
}
