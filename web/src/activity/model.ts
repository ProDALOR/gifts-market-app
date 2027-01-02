import type { components } from "../gen/api.ts";
export type ActivityEvent = components["schemas"]["ActivityResponse"];
export type ActivityKind = ActivityEvent["kind"];
export type ActivityPage = components["schemas"]["FeedResponse"];
export type ActivityQuery = components["schemas"]["FeedQuery"];
export type ActivityFilters = NonNullable<ActivityQuery["filters"]>;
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
  interesting_only: false,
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
const discountNumber = new Intl.NumberFormat(undefined, {
  maximumFractionDigits: 1,
});

/** Positive means the event price was below its reference. */
export function discount(event: ActivityEvent) {
  const value = event.valuation;
  if (value?.status !== "value") return undefined;
  const percent = Number(value.discount_percent);
  if (!Number.isFinite(percent)) return undefined;
  const magnitude = discountNumber.format(Math.abs(percent));
  const reference = activityPriceReference(event);
  const favorable = event.order.kind === "ask" ? percent > 0 : percent < 0;
  const comparison = percent > 0 ? "below" : "above";
  return {
    favorable,
    text: percent === 0 ? "0%" : `${percent > 0 ? "−" : "+"}${magnitude}%`,
    description:
      percent === 0
        ? `At the ${reference} at this event`
        : `${magnitude}% ${comparison} the ${reference} at this event`,
  };
}

/** Selection order has no meaning to the feed. Equivalent filters share one watch. */
export function normalizeActivityFilters(
  filters: ActivityFilters,
): ActivityFilters {
  const sorted = <T extends string>(values: T[] = []) =>
    [...new Set(values)].sort();
  const kinds = sorted(filters.kinds);
  return {
    significant_only: filters.significant_only === true,
    interesting_only: filters.interesting_only === true,
    collections: sorted(filters.collections),
    currencies: sorted(filters.currencies),
    venues: sorted(filters.venues),
    models: sorted(filters.models),
    backdrops: sorted(filters.backdrops),
    patterns: sorted(filters.patterns),
    kinds: Object.keys(activityKinds).every((kind) =>
      kinds.includes(kind as ActivityKind),
    )
      ? []
      : kinds,
  };
}
/** Late sales backfills retain their execution time rather than appearing newly sold. */
export function activityTime(event: ActivityEvent) {
  return event.kind === "sold"
    ? event.order.executed_at || event.observed_at
    : event.observed_at;
}

const SALE_MAX_AGE = 60 * 60 * 1000;
export function isRecentActivity(event: ActivityEvent, now: number) {
  return (
    event.kind !== "sold" ||
    Date.parse(activityTime(event)) >= now - SALE_MAX_AGE
  );
}

export function activityPriceReference(event: ActivityEvent) {
  return event.order.kind === "bid" && event.order.target.kind === "criteria"
    ? "ask floor"
    : "estimate";
}

export const activityTabs = {
  All: [],
  Asks: ["listed", "repriced", "removed", "updated"],
  Bids: ["bid_placed", "bid_changed", "bid_removed"],
  Sales: ["sold"],
} satisfies Record<string, ActivityKind[]>;
export type ActivityTab = keyof typeof activityTabs;

export function activityTab(
  kinds: readonly ActivityKind[],
): ActivityTab | "Custom" {
  return (
    (Object.keys(activityTabs) as ActivityTab[]).find((tab) => {
      const values: readonly ActivityKind[] = activityTabs[tab];
      return (
        values.length === kinds.length &&
        values.every((value) => kinds.includes(value))
      );
    }) ?? "Custom"
  );
}

/** Compare decimal quotes exactly, even when a change is below display precision. */
export function priceDirection(event: ActivityEvent) {
  if (!event.previous_price) return undefined;
  const [a, fractionA = ""] = event.order.price.split(".");
  const [b, fractionB = ""] = event.previous_price.split(".");
  if (a.length !== b.length) return a.length < b.length ? "down" : "up";
  if (a !== b) return a < b ? "down" : "up";
  const digits = Math.max(fractionA.length, fractionB.length);
  const left = fractionA.padEnd(digits, "0");
  const right = fractionB.padEnd(digits, "0");
  if (left !== right) return left < right ? "down" : "up";
}

/** Change from the previous quote, independent of the valuation comparison. */
export function priceChangePercent(event: ActivityEvent) {
  const valid = (value: string) =>
    value.length <= 80 && /^(?:0|[1-9]\d*)(?:\.\d+)?$/.test(value);
  if (
    !event.previous_price ||
    !valid(event.previous_price) ||
    !valid(event.order.price)
  )
    return undefined;
  const [a, fractionA = ""] = event.order.price.split(".");
  const [b, fractionB = ""] = event.previous_price.split(".");
  const digits = Math.max(fractionA.length, fractionB.length);
  const current = BigInt(a + fractionA.padEnd(digits, "0"));
  const previous = BigInt(b + fractionB.padEnd(digits, "0"));
  if (!previous || current === previous) return undefined;
  const delta = current > previous ? current - previous : previous - current;
  const tenths = (delta * 1000n + previous / 2n) / previous;
  if (tenths === 0n) return "<0.1%";
  if (tenths > 99999n) return ">9999%";
  return discountNumber.format(Number(tenths) / 10) + "%";
}

export function activityLabel(event: ActivityEvent): string {
  const direction = priceDirection(event);
  if (event.kind === "repriced" && direction)
    return direction === "down" ? "Price cut" : "Price raised";
  if (event.kind === "bid_changed" && direction)
    return direction === "down" ? "Bid lowered" : "Bid raised";
  return activityKinds[event.kind];
}

export type ActivityRow =
  | { key: string; event: ActivityEvent; nested?: boolean }
  | { key: string; event: ActivityEvent; count: number; expanded: boolean };

/** Keep the same row when an active quote is updated or a cheaper marketplace wins. */
export function activitySnapshotKey(event: ActivityEvent) {
  const { target, book, kind, id } = event.order;
  if (kind === "ask" && target.kind === "gift")
    return JSON.stringify([
      kind,
      book.collection_id,
      book.currency_id,
      target.id,
    ]);
  if (kind === "bid") return JSON.stringify([kind, book.venue_id, id]);
  return event.id;
}

export function interestingRows(events: ActivityEvent[]): ActivityRow[] {
  return [...events]
    .sort((a, b) => Date.parse(activityTime(b)) - Date.parse(activityTime(a)))
    .map((event) => ({ key: activitySnapshotKey(event), event }));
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
