import type { components } from "../gen/api.ts";
export type ActivityEvent = components["schemas"]["ActivityResponse"];
export type ActivityKind = ActivityEvent["kind"];
export type ActivityFilters = components["schemas"]["FeedFilters"];
export type ActivityPage = components["schemas"]["FeedResponse"];
export type ActivityQuery = components["schemas"]["FeedQuery"];
export const activityKinds: Record<ActivityKind, string> = {
  listed: "Listed",
  repriced: "Repriced",
  updated: "Updated",
  removed: "Delisted",
  sold: "Sold",
  bid_placed: "New bid",
  bid_changed: "Bid changed",
  bid_removed: "Bid removed",
};
export const emptyFilters = (): ActivityFilters => ({
  collections: [],
  venues: [],
  currencies: [],
  kinds: [],
  models: [],
  backdrops: [],
  patterns: [],
});
export function activityQuery(filters: ActivityFilters): ActivityQuery {
  return {
    filters,
    after: null,
    before: null,
    limit: 100,
    include_valuation: true,
  };
}
/** Positive means below the event-time estimate; bids are offers, not discounts. */
export function discount(event: ActivityEvent) {
  const value = event.valuation;
  if (value?.status !== "value" || event.order.kind === "bid") return undefined;
  const percent = Number(value.discount_percent);
  if (!Number.isFinite(percent)) return undefined;
  const magnitude = Math.abs(percent).toLocaleString(undefined, {
    maximumFractionDigits: 1,
  });
  return {
    text: percent === 0 ? "0%" : `${percent > 0 ? "−" : "+"}${magnitude}%`,
    below: percent > 0,
    description:
      percent === 0
        ? "At the estimate at this event"
        : `${magnitude}% ${percent > 0 ? "below" : "above"} the estimate at this event`,
  };
}

/** Selection order has no meaning to the feed. Equivalent filters share one watch. */
export function normalizeActivityFilters(
  filters: ActivityFilters,
): ActivityFilters {
  const sorted = <T extends string>(values: T[]) => [...new Set(values)].sort();
  return {
    collections: sorted(filters.collections),
    currencies: sorted(filters.currencies),
    venues: sorted(filters.venues),
    models: sorted(filters.models),
    backdrops: sorted(filters.backdrops),
    patterns: sorted(filters.patterns),
    kinds: Object.keys(activityKinds).every((kind) =>
      filters.kinds.includes(kind as ActivityKind),
    )
      ? []
      : sorted(filters.kinds),
  };
}
/** Late sales backfills retain their execution time rather than appearing newly sold. */
export function activityTime(event: ActivityEvent) {
  return event.kind === "sold"
    ? event.order.executed_at || event.observed_at
    : event.observed_at;
}
