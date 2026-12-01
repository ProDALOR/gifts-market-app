import type { components } from "../gen/api.ts";
export type ActivityEvent = components["schemas"]["ActivityResponse"];
export type ActivityKind = ActivityEvent["kind"];
export type ActivityFilters = components["schemas"]["FeedFilters"];
export type ActivityPage = components["schemas"]["FeedResponse"];
export type ActivityQuery = components["schemas"]["FeedQuery"];
export type DealSort = "best" | "newest";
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
  significant_only: false,
  below_estimate: false,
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
    compact: percent > 0 ? `${magnitude}% below estimate` : undefined,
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
    significant_only: filters.significant_only === true,
    below_estimate: filters.below_estimate === true,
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

export const activityTabs = {
  Latest: ["listed", "repriced", "sold", "bid_placed", "bid_changed"],
  Listings: ["listed", "repriced", "removed", "updated"],
  Sales: ["sold"],
  Bids: ["bid_placed", "bid_changed", "bid_removed"],
} satisfies Record<string, ActivityKind[]>;

export function activityTab(
  kinds: readonly ActivityKind[],
): keyof typeof activityTabs | "Custom" {
  if (kinds.length === 0) return "Latest";
  const tabs = Object.entries(activityTabs) as [
    keyof typeof activityTabs,
    ActivityKind[],
  ][];
  return (
    tabs.find(
      ([, values]) =>
        values.length === kinds.length &&
        values.every((value) => kinds.includes(value)),
    )?.[0] || "Custom"
  );
}

export function priceDirection(event: ActivityEvent) {
  if (!event.previous_price) return undefined;
  const compare = (a: string, b: string) => {
    const [wholeA, decimalA = ""] = a.split(".");
    const [wholeB, decimalB = ""] = b.split(".");
    return (
      wholeA.length - wholeB.length ||
      (wholeA === wholeB ? 0 : wholeA < wholeB ? -1 : 1) ||
      (decimalA === decimalB ? 0 : decimalA < decimalB ? -1 : 1)
    );
  };
  return compare(event.order.price, event.previous_price) < 0 ? "down" : "up";
}

export function activityLabel(event: ActivityEvent): string {
  const direction = priceDirection(event);
  if (event.kind === "repriced")
    return direction === "down" ? "Price cut" : "Price raised";
  if (event.kind === "bid_changed" && direction)
    return direction === "down" ? "Bid lowered" : "Bid raised";
  return activityKinds[event.kind];
}

export type ActivityRow =
  | { key: string; event: ActivityEvent; nested?: boolean }
  | { key: string; event: ActivityEvent; count: number; expanded: boolean };

/** Keep a gift's place when a different eligible marketplace supplies its best ask. */
export function dealRowKey(event: ActivityEvent) {
  const { target, book } = event.order;
  return target.kind === "gift"
    ? "deal:" +
        JSON.stringify([book.collection_id, book.currency_id, target.id])
    : event.id;
}

export function dealRows(
  events: readonly ActivityEvent[],
  sort: DealSort,
  now: number,
): ActivityRow[] {
  const ranked = events.map((event) => {
    const observed = Date.parse(event.observed_at);
    const seen = Number.isFinite(observed) ? observed : 0;
    const minutes = Math.max(0, now - seen) / 60_000;
    const percent =
      event.valuation?.status === "value"
        ? Number(event.valuation.discount_percent)
        : 0;
    const score = Number.isFinite(percent)
      ? percent * (0.5 + 0.5 * 2 ** (-minutes / 15))
      : 0;
    return { event, seen, score };
  });
  ranked.sort(
    (a, b) => (sort === "best" ? b.score - a.score : 0) || b.seen - a.seen,
  );
  return ranked.map(({ event }) => ({ key: dealRowKey(event), event }));
}

function canGroup(event: ActivityEvent) {
  return event.kind !== "updated";
}

/** Only combine adjacent events within a short burst, preserving stream order. */
export function activityRows(
  events: readonly ActivityEvent[],
  expanded: ReadonlySet<string>,
): ActivityRow[] {
  const rows: ActivityRow[] = [];
  for (let first = 0; first < events.length;) {
    const event = events[first];
    const book = event.order.book;
    const time = Date.parse(activityTime(event));
    const direction = priceDirection(event);
    let end = first + 1;
    while (canGroup(event) && end < events.length) {
      const next = events[end];
      const scope = next.order.book;
      if (
        next.kind !== event.kind ||
        scope.collection_id !== book.collection_id ||
        scope.venue_id !== book.venue_id ||
        scope.currency_id !== book.currency_id ||
        Math.abs(time - Date.parse(activityTime(next))) > 30_000 ||
        priceDirection(next) !== direction
      )
        break;
      end++;
    }
    const count = end - first;
    if (count >= 3) {
      let key = "group:" + event.id;
      let open = expanded.has(key);
      // The newest event anchors older paging. An open burst keeps its anchor
      // if a new event extends it from the front.
      if (!open && expanded.size) {
        for (let i = first + 1; i < end; i++) {
          const member = "group:" + events[i].id;
          if (!expanded.has(member)) continue;
          key = member;
          open = true;
          break;
        }
      }
      rows.push({ key, event, count, expanded: open });
      if (open) {
        for (let i = first; i < end; i++)
          rows.push({ key: events[i].id, event: events[i], nested: true });
      }
    } else {
      for (let i = first; i < end; i++)
        rows.push({ key: events[i].id, event: events[i] });
    }
    first = end;
  }
  return rows;
}
