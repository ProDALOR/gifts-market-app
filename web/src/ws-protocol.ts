import type { components } from "./gen/api.ts";
export type LiveFrame = components["schemas"]["ServerFrame"];
export type RequestCall = components["schemas"]["ApiRequest"];
export type RequestResult = components["schemas"]["ApiResult"];
export type SubscriptionCommand = Extract<
  components["schemas"]["Command"],
  {
    type:
      | "orders.watch"
      | "catalog.watch"
      | "valuation.watch"
      | "portfolio.watch"
      | "feed.watch";
  }
>;
const record = (value: unknown): value is Record<string, unknown> =>
  !!value && typeof value === "object" && !Array.isArray(value);
const text = (value: unknown): value is string => typeof value === "string";
const oneOf = (value: unknown, choices: readonly string[]) =>
  text(value) && choices.includes(value);
const nullableText = (value: unknown) => value == null || text(value);
const strings = (value: unknown) => Array.isArray(value) && value.every(text);
const legacyFields = [
  "sync",
  "revision",
  "cursor",
  "page_token",
  "next_page_token",
  "next",
  "base_sequence",
  "reset",
  "position",
  "sort_key",
] as const;
const hasNoLegacyFields = (value: Record<string, unknown>) =>
  legacyFields.every((field) => !Object.hasOwn(value, field));
const id = (value: unknown) =>
  text(value) && /^[A-Za-z0-9_.-]{1,64}$/.test(value);
const integer = (value: unknown) =>
  typeof value === "number" && Number.isSafeInteger(value) && value > 0;
const retryHint = (value: unknown) =>
  value === undefined ||
  (typeof value === "number" && integer(value) && value <= 0xffff_ffff);
const failure = (value: unknown) =>
  record(value) &&
  text(value.code) &&
  text(value.message) &&
  retryHint(value.retry_after_ms);
const marketStatus = (value: unknown) =>
  oneOf(value, ["available", "delayed", "unavailable"]);
const archiveProgress = (value: unknown) =>
  record(value) &&
  typeof value.downloaded_rows === "number" &&
  typeof value.total_rows === "number" &&
  Number.isSafeInteger(value.downloaded_rows) &&
  Number.isSafeInteger(value.total_rows) &&
  value.downloaded_rows >= 0 &&
  value.downloaded_rows <= value.total_rows &&
  (value.earliest_available_at === undefined ||
    (text(value.earliest_available_at) &&
      Number.isFinite(Date.parse(value.earliest_available_at))));
const traits = (value: unknown) =>
  record(value) &&
  [value.model, value.backdrop, value.pattern].every(nullableText);
const giftFacts = (value: unknown) =>
  record(value) &&
  text(value.id) &&
  (value.number == null || integer(value.number)) &&
  traits(value.traits);
const gift = (value: unknown) =>
  giftFacts(value) && record(value) && text(value.collection_id);
const valuationTarget = (value: unknown) => {
  if (
    !record(value) ||
    (value.kind !== "gift" &&
      value.kind !== "catalog" &&
      !text(value.collection_id))
  )
    return false;
  if (value.kind !== "selection" && value.criteria != null) return false;
  switch (value.kind) {
    case "catalog":
      return (
        strings(value.collection_ids) &&
        value.collection_ids.length > 0 &&
        value.collection_ids.length <= 8 &&
        new Set(value.collection_ids).size === value.collection_ids.length &&
        (value.details == null ||
          (record(value.details) &&
            text(value.details.collection_id) &&
            value.collection_ids.includes(value.details.collection_id) &&
            (value.details.pair == null ||
              (record(value.details.pair) &&
                text(value.details.pair.model_id) &&
                text(value.details.pair.backdrop_id)))))
      );
    case "gift":
      return (
        gift(value.gift) &&
        nullableText(value.slug) &&
        value.collection_id === undefined &&
        value.model_id == null &&
        value.backdrop_id == null
      );
    case "gift_attributes":
      return (
        traits(value.traits) &&
        (value.number == null || integer(value.number)) &&
        value.gift == null &&
        value.id == null &&
        value.slug == null
      );
    case "selection":
      return (
        value.model_id == null &&
        value.backdrop_id == null &&
        value.gift == null &&
        criteria(value.criteria)
      );
    default:
      return false;
  }
};
const range = (value: unknown) =>
  value == null ||
  (record(value) &&
    [value.min, value.max].every((n) => n == null || integer(n)));
function criteria(value: unknown) {
  return (
    record(value) &&
    strings(value.models) &&
    strings(value.backdrops) &&
    strings(value.patterns) &&
    range(value.number)
  );
}
function valuationReport(d: unknown) {
  return (
    record(d) &&
    hasNoLegacyFields(d) &&
    valuationTarget(d.target) &&
    text(d.currency_id) &&
    text(d.evaluated_at) &&
    typeof d.stale === "boolean" &&
    Array.isArray(d.results) &&
    d.results.length > 0 &&
    d.results.length <= 8 &&
    d.results.every(
      (row) =>
        record(row) &&
        text(row.strategy) &&
        text(row.revision) &&
        row.revision.length > 0 &&
        row.revision.length <= 64 &&
        !Object.hasOwn(row, "display") &&
        ((record(row.data) && !Object.hasOwn(row, "error")) ||
          (failure(row.error) && !Object.hasOwn(row, "data"))),
    ) &&
    new Set(d.results.map((row) => record(row) && row.strategy)).size ===
      d.results.length
  );
}

function order(value: unknown) {
  if (
    !record(value) ||
    !hasNoLegacyFields(value) ||
    !text(value.id) ||
    !record(value.book) ||
    ![
      value.book.collection_id,
      value.book.currency_id,
      value.book.venue_id,
    ].every(text) ||
    !text(value.price) ||
    !text(value.observed_at) ||
    ![value.executed_at, value.expires_at, value.market_url].every(
      nullableText,
    ) ||
    !integer(value.quantity) ||
    !oneOf(value.kind, ["ask", "bid", "executed"]) ||
    !record(value.target)
  )
    return false;
  if (value.usd_at_sale !== undefined) {
    const quote = value.usd_at_sale;
    if (
      value.kind !== "executed" ||
      value.book.currency_id !== "GRAM" ||
      !record(quote) ||
      !text(quote.rate_at) ||
      !text(quote.value) ||
      !/^\d+(?:\.\d{1,2})?$/.test(quote.value) ||
      !oneOf(quote.resolution, ["hourly", "daily"])
    )
      return false;
  }
  const target = value.target;
  if (
    ["gift", "criteria", "reason", "collection_id"].some((field) =>
      Object.hasOwn(target, field),
    )
  )
    return false;
  switch (target.kind) {
    case "gift":
      return giftFacts(target);
    case "criteria": {
      return criteria(target);
    }
    case "unsupported":
      return text(target.code) && text(target.message);
    default:
      return false;
  }
}
const sequence = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const orderingKey = (value: unknown): value is string =>
  text(value) &&
  value.length >= 2 &&
  value.length <= 8192 &&
  value.length % 4 !== 1 &&
  /^[0-9A-Za-z_~]+$/.test(value);
const boundary = (value: unknown) => value === null || orderingKey(value);
function orderedRows(value: unknown): value is Record<string, unknown>[] {
  if (
    !Array.isArray(value) ||
    !value.every((row) => order(row) && record(row) && orderingKey(row.key))
  )
    return false;
  const rows = value as Record<string, unknown>[];
  return (
    new Set(
      rows.map((row) =>
        JSON.stringify([
          (row.book as Record<string, unknown>).venue_id,
          row.id,
        ]),
      ),
    ).size === rows.length &&
    new Set(rows.map((row) => row.key)).size === rows.length &&
    rows.every(
      (row, i) => i === 0 || (rows[i - 1].key as string) < (row.key as string),
    )
  );
}
function snapshot(value: unknown) {
  if (
    !record(value) ||
    !hasNoLegacyFields(value) ||
    !orderedRows(value.data) ||
    !record(value.range)
  )
    return false;
  const { start, end } = value.range;
  return (
    boundary(start) &&
    boundary(end) &&
    !(text(start) && text(end) && start > end) &&
    value.data.every(
      (row) =>
        (start === null || (row.key as string) >= (start as string)) &&
        (end === null || (row.key as string) < (end as string)),
    )
  );
}
function readResult(value: unknown) {
  return snapshot(value) && record(value) && nullableText(value.snapshot);
}
/** Validate envelopes and the data the GUI consumes; calculations remain server-owned typed results. */
const portfolioProgress = (p: unknown) =>
  record(p) &&
  oneOf(p.stage, [
    "idle",
    "queued",
    "loading_inventory",
    "valuing",
    "ready",
    "failed",
  ]) &&
  [p.checked, p.valued, p.collectibles].every(sequence) &&
  (p.total == null || sequence(p.total));
const money = (value: unknown) =>
  text(value) && value.length <= 80 && /^(?:0|[1-9]\d*)(?:\.\d+)?$/.test(value);
const portfolioVersion = (value: unknown) =>
  text(value) && /^[0-9a-f]{32}$/.test(value);
const portfolioSelection = (s: unknown) =>
  record(s) &&
  [s.count, s.priced, s.unpriced, s.unverified].every(sequence) &&
  s.count === (s.priced as number) + (s.unpriced as number) &&
  (s.unverified as number) <= (s.count as number) &&
  Array.isArray(s.collections) &&
  s.collections.every(text) &&
  (s.total == null || money(s.total));
function portfolioItem(item: unknown): item is { id: string } {
  return (
    record(item) &&
    !Object.hasOwn(item, "gift") &&
    !Object.hasOwn(item, "resolved") &&
    oneOf(item.relation, ["owned", "hosted", "unverified"]) &&
    text(item.id) &&
    text(item.slug) &&
    typeof item.number === "number" &&
    integer(item.number) &&
    item.number <= 0xffff_ffff &&
    (item.attributes == null ||
      (record(item.attributes) &&
        text(item.attributes.collection_id) &&
        traits(item.attributes.traits))) &&
    (item.estimate == null || money(item.estimate))
  );
}
function portfolioPage(p: unknown) {
  return (
    record(p) &&
    portfolioVersion(p.version) &&
    sequence(p.offset) &&
    portfolioSelection(p.selection) &&
    typeof p.has_more === "boolean" &&
    Array.isArray(p.items) &&
    p.items.length <= 100 &&
    p.items.every(portfolioItem) &&
    new Set(p.items.map((item) => item.id)).size === p.items.length
  );
}
function portfolio(d: unknown) {
  return (
    record(d) &&
    integer(d.user_id) &&
    sequence(d.refresh_id) &&
    portfolioProgress(d.progress) &&
    (d.inventory == null ||
      (record(d.inventory) &&
        text(d.inventory.checked_at) &&
        [
          d.inventory.count,
          d.inventory.scanned,
          d.inventory.regular,
          d.inventory.skipped,
        ].every(sequence) &&
        typeof d.inventory.complete === "boolean")) &&
    (d.valuation == null ||
      (record(d.valuation) &&
        portfolioSelection(d.valuation.selection) &&
        portfolioVersion(d.valuation.version) &&
        text(d.valuation.currency_id) &&
        text(d.valuation.evaluated_at) &&
        typeof d.valuation.stale === "boolean" &&
        d.valuation.items === undefined))
  );
}

const feedCursor = (value: unknown) =>
  text(value) && /^[A-Za-z0-9_-]{32}$/.test(value);
function activityPage(value: unknown) {
  return (
    record(value) &&
    feedCursor(value.cursor) &&
    typeof value.more === "boolean" &&
    Array.isArray(value.events) &&
    value.events.length <= 100 &&
    value.events.every(
      (event) =>
        record(event) &&
        feedCursor(event.id) &&
        oneOf(event.kind, [
          "listed",
          "repriced",
          "updated",
          "removed",
          "sold",
          "bid_placed",
          "bid_changed",
          "bid_removed",
        ]) &&
        text(event.observed_at) &&
        Number.isFinite(Date.parse(event.observed_at)) &&
        order(event.order) &&
        (event.previous_price == null || money(event.previous_price)) &&
        (event.valuation == null ||
          (record(event.valuation) &&
            (event.valuation.status === "value"
              ? money(event.valuation.estimate) &&
                text(event.valuation.observed_at) &&
                text(event.valuation.discount_percent) &&
                /^-?\d+(?:\.\d+)?$/.test(event.valuation.discount_percent)
              : event.valuation.status === "unavailable" &&
                text(event.valuation.code)))),
    ) &&
    new Set(value.events.map((event) => event.id)).size === value.events.length
  );
}

export function parseFrame(raw: unknown): LiveFrame {
  if (!text(raw) || raw.length > 8 * 1024 * 1024)
    throw new Error("Invalid WebSocket message");
  const value: unknown = JSON.parse(raw);
  if (
    !record(value) ||
    !hasNoLegacyFields(value) ||
    !(
      id(value.id) ||
      (value.type === "command_error" && value.id === "") ||
      (value.type === "market.status" && value.id === undefined)
    )
  )
    throw new Error("Invalid operation envelope");
  let valid = false;
  switch (value.type) {
    case "command_error":
    case "error":
      valid =
        failure(value.error) &&
        record(value.error) &&
        !Object.hasOwn(value.error, "details");
      break;
    case "market.status":
      valid =
        value.id === undefined &&
        marketStatus(value.status) &&
        (value.orders === undefined || marketStatus(value.orders)) &&
        (value.archive === undefined || archiveProgress(value.archive));
      break;
    case "orders.snapshot":
      valid =
        sequence(value.sequence) &&
        snapshot(value) &&
        value.snapshot === undefined;
      break;
    case "orders.changed": {
      const removed = value.removed;
      const upserts = value.upserts;
      valid =
        sequence(value.sequence) &&
        value.range === undefined &&
        value.snapshot === undefined &&
        orderedRows(upserts) &&
        Array.isArray(removed) &&
        removed.every(
          (row) => record(row) && text(row.venue_id) && text(row.id),
        ) &&
        new Set(removed.map((row) => JSON.stringify([row.venue_id, row.id])))
          .size === removed.length &&
        !removed.some((row) =>
          (upserts as Record<string, unknown>[]).some(
            (upsert) =>
              row.id === upsert.id &&
              row.venue_id ===
                (upsert.book as Record<string, unknown>).venue_id,
          ),
        );
      break;
    }
    case "catalog.versions":
      valid =
        record(value.versions) &&
        text(value.versions.directory) &&
        record(value.versions.collections) &&
        Object.values(value.versions.collections).every(nullableText);
      break;
    case "feed.snapshot":
    case "feed.events":
      valid = activityPage(value.data);
      break;
    case "portfolio.snapshot":
      valid = portfolio(value.data);
      break;
    case "portfolio.progress":
      valid =
        sequence(value.refresh_id) &&
        portfolioProgress(value.progress) &&
        nullableText(value.error) &&
        nullableText(value.refresh_after);
      break;
    case "valuation.snapshot":
      valid = valuationReport(value.data);
      break;
    case "result": {
      const d = value.data;
      valid =
        value.method === "feed.query"
          ? activityPage(d)
          : value.method === "portfolio.query"
            ? portfolioPage(d)
            : value.method === "portfolio.refresh"
              ? portfolio(d)
              : value.method === "orders.query"
                ? readResult(value)
                : value.method === "valuation.batch"
                  ? record(d) &&
                    Array.isArray(d.results) &&
                    d.results.length > 0 &&
                    d.results.length <= 100 &&
                    d.results.every(
                      (item) =>
                        record(item) &&
                        (item.data != null
                          ? valuationReport(item.data) && item.error == null
                          : failure(item.error)),
                    )
                  : value.method === "valuation.query"
                    ? valuationReport(d)
                    : false;
      break;
    }
  }
  if (!valid) throw new Error("Invalid WebSocket frame");
  return value as LiveFrame;
}
