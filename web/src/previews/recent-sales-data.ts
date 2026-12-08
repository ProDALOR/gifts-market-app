import { liveSocket } from "../live-socket.ts";
import type { Order, OrderQuery } from "../market.ts";
import { giftPresentation, type ValuationSubject } from "../order-target.ts";
import { ResourceCache } from "../resources/cache.ts";

export type PreviewSale = Order & { kind: "executed"; executed_at: string };

type Scope = {
  id: "gift" | "similar";
  label: string;
  filters: OrderQuery["filters"];
};
const DAY = 86_400_000;

export function previewSaleScopes(subject: ValuationSubject): Scope[] {
  const gift = giftPresentation(subject);
  if (!gift) return [];
  const { model, backdrop, pattern } = gift.traits;
  const filters = {
    collection_id: subject.book.collection_id,
    currency_id: subject.book.currency_id,
  };
  const scopes: Scope[] = [];
  const number = gift.number;
  if (number != null)
    scopes.push({
      id: "gift",
      label: "This gift",
      filters: { ...filters, number: { min: number, max: number } },
    });
  if (model || backdrop || pattern)
    scopes.push({
      id: "similar",
      label: "Similar gifts",
      filters: {
        ...filters,
        ...(model && { models: [model] }),
        ...(backdrop && { backdrops: [backdrop] }),
        ...(!model && !backdrop && pattern && { patterns: [pattern] }),
      },
    });
  return scopes;
}

export function recentSalesQuery(
  filters: OrderQuery["filters"],
  now = Date.now(),
): OrderQuery {
  return {
    filters,
    source: "history",
    sort: "time_desc",
    limit: 8,
    period: { from: new Date(now - 30 * DAY).toISOString(), until: null },
  };
}

function matchesPreviewSale(
  order: Order,
  query: OrderQuery,
): order is PreviewSale {
  const { filters, period } = query;
  const executed = Date.parse(order.executed_at ?? "");
  if (
    order.kind !== "executed" ||
    order.book.collection_id !== filters.collection_id ||
    order.book.currency_id !== filters.currency_id ||
    !Number.isFinite(executed) ||
    (period?.from != null && executed < Date.parse(period.from))
  )
    return false;
  const gift = giftPresentation(order);
  if (!gift) return false;
  return (
    (!filters.number || gift.number === filters.number.min) &&
    (!filters.models || gift.traits.model === filters.models[0]) &&
    (!filters.backdrops || gift.traits.backdrop === filters.backdrops[0]) &&
    (!filters.patterns || gift.traits.pattern === filters.patterns[0])
  );
}

/** Fetch one bounded page on intent. Reopened previews share the same short cache. */
export const previewSales = new ResourceCache<PreviewSale[]>(
  async (key, signal) => {
    const query = recentSalesQuery(JSON.parse(key));
    const response = await liveSocket.request(
      { method: "orders.query", params: query },
      AbortSignal.any([signal, AbortSignal.timeout(10_000)]),
    );
    const value = response.data
      .filter((order) => matchesPreviewSale(order, query))
      .slice(0, query.limit);
    return { value, bytes: 128 + JSON.stringify(value).length * 2 };
  },
  128 * 1024,
  2,
  60_000,
);
