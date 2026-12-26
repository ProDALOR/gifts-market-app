import { formatGiftNumber } from "../amount.ts";
import { queryOrders } from "../feed/range-source.ts";
import type { Order, OrderQuery } from "../market.ts";
import { giftPresentation, type ValuationSubject } from "../order-target.ts";
import { ResourceCache } from "../resources/cache.ts";

export type PreviewSale = Order & { kind: "executed"; executed_at: string };

export type SaleScope = {
  id: "gift" | "traits";
  label: string;
  periodLabel: string;
  filters: OrderQuery["filters"];
};
const DAY = 86_400_000;
const MATCH_DAYS = 30;

export function previewSaleScopes(subject: ValuationSubject): SaleScope[] {
  const gift = giftPresentation(subject);
  if (!gift) return [];
  const { model, backdrop, pattern } = gift.traits;
  const filters = {
    collection_id: subject.book.collection_id,
    currency_id: subject.book.currency_id,
  };
  const scopes: SaleScope[] = [];
  const number = gift.number;
  if (number != null)
    scopes.push({
      id: "gift",
      periodLabel: "All time",
      label: `Gift #${formatGiftNumber(number)}`,
      filters: { ...filters, number: { min: number, max: number } },
    });
  if (model || backdrop || pattern)
    scopes.push({
      id: "traits",
      periodLabel: `Last ${MATCH_DAYS} days`,
      label:
        model && backdrop
          ? "Same model & backdrop"
          : model
            ? "Same model"
            : backdrop
              ? "Same backdrop"
              : "Same symbol",
      filters: {
        ...filters,
        ...(model && { models: [model] }),
        ...(backdrop && { backdrops: [backdrop] }),
        ...(!model && !backdrop && pattern && { patterns: [pattern] }),
      },
    });
  return scopes;
}

// Positions retain only opaque boundaries. The cached first page supplies the
// start of the 30-day window for every subsequent read in the same walk.
export type SalePosition = {
  page: number;
  start: string | null;
  from: string | null;
  newer?: SalePosition;
};
export const firstSalePage: SalePosition = { page: 1, start: null, from: null };

export function salePageKey(
  filters: SaleScope["filters"],
  { start, from }: SalePosition,
) {
  return JSON.stringify({ filters, start, from });
}

function salesQuery({
  filters,
  start,
  from,
}: { filters: SaleScope["filters"] } & Pick<
  SalePosition,
  "start" | "from"
>): OrderQuery {
  return {
    filters,
    source: "history",
    sort: "time_desc",
    limit: 8,
    range: { start, end: null },
    period: filters.number
      ? null
      : {
          from: from ?? new Date(Date.now() - MATCH_DAYS * DAY).toISOString(),
          until: null,
        },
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
export const previewSales = new ResourceCache<{
  rows: PreviewSale[];
  end: string | null;
  from: string | null;
}>(
  async (key, signal) => {
    const query = salesQuery(JSON.parse(key));
    const response = await queryOrders(
      query,
      AbortSignal.any([signal, AbortSignal.timeout(10_000)]),
    );
    const rows = response.data
      .filter((order) => matchesPreviewSale(order, query))
      .slice(0, query.limit);
    const value = {
      rows,
      end: response.range.end,
      from: query.period?.from ?? null,
    };
    return { value, bytes: 128 + JSON.stringify(value).length * 2 };
  },
  128 * 1024,
  2,
  60_000,
);
