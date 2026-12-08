/** Stateless navigation subjects shared by website, Mini App and bot entry points. */
import {
  selectionFromParams,
  selectionParams,
  MAX_SELECTION_BYTES,
} from "./market-selection.ts";
import type { MarketSelection } from "./market-selection.ts";
import type { PortfolioSort } from "./portfolio/model.ts";
import {
  activityParams,
  activitySelectionKeys,
  readActivityChoice,
} from "./activity/selection.ts";
import type { ActivityChoice } from "./activity/selection.ts";
import { readableLaunch, readableLaunchParams } from "./launch-codec.ts";
import { giftPagePath, giftSlugFromInput } from "./valuation/slug.ts";
export type PortfolioLink = {
  user_id: number;
  currency_id: string;
  sort?: PortfolioSort;
  filters?: {
    collection_id?: string;
    models?: string[];
    backdrops?: string[];
    patterns?: string[];
    number?: number;
  };
};
export type Target =
  | { type: "gift"; slug: string; currency_id: string }
  | { type: "market"; selection: MarketSelection }
  | { type: "feed"; choice: ActivityChoice; currency_id: string }
  | { type: "portfolio"; target: PortfolioLink };
export function normalizeLinkCurrency(value: string) {
  const id = value.toUpperCase();
  if (
    !id ||
    id.trim() !== id ||
    /[\u0000-\u001f\u007f-\u009f]/.test(id) ||
    new TextEncoder().encode(id).length > 256
  )
    throw Error("Invalid currency");
  return ({ TON: "GRAM", STARS: "XTR" })[id] ?? id;
}
function user(value: unknown): number {
  if (
    !/^[1-9][0-9]*$/.test(String(value)) ||
    !Number.isSafeInteger(Number(value))
  )
    throw Error("Invalid portfolio user");
  return Number(value);
}
function portfolioSelection(p: PortfolioLink): MarketSelection {
  const f = p.filters;
  return {
    filters: {
      collection_id: f?.collection_id,
      currency_id: normalizeLinkCurrency(p.currency_id),
      venue_id: null,
      models: f?.models ?? [],
      backdrops: f?.backdrops ?? [],
      patterns: f?.patterns ?? [],
      number: f?.number == null ? null : { min: f.number, max: f.number },
      price: null,
    },
  };
}
export function targetParams(target: Target): URLSearchParams {
  let p: URLSearchParams;
  if (target.type === "market") {
    p = new URLSearchParams({ t: "market" });
    for (const [k, v] of selectionParams(
      selectionFromParams(selectionParams(target.selection)),
    ))
      p.append(k, v);
  } else if (target.type === "feed") {
    const selectedCurrency = normalizeLinkCurrency(target.currency_id);
    const params = activityParams(target.choice, selectedCurrency);
    const checked = readActivityChoice(params);
    if (target.choice.error || checked.error)
      throw Error(target.choice.error || checked.error);
    p = new URLSearchParams({ t: "feed" });
    for (const [key, value] of params) p.append(key, value);
  } else if (target.type === "gift") {
    const slug = giftSlugFromInput(target.slug);
    if (!slug) throw Error("Invalid gift slug");
    p = new URLSearchParams({
      t: "gift",
      gift: slug,
      currency: normalizeLinkCurrency(target.currency_id),
    });
  } else {
    const selected = selectionFromParams(
        selectionParams(portfolioSelection(target.target)),
      ),
      sort = target.target.sort ?? "value_desc";
    if (!/^(position|number|value)_(asc|desc)$/.test(sort))
      throw Error("Invalid portfolio sort");
    p = new URLSearchParams({
      t: "portfolio",
      user: String(user(target.target.user_id)),
      currency: selected.filters.currency_id,
      f: selectionParams(selected).get("f")!,
      sort,
    });
  }
  if (new TextEncoder().encode(p.toString()).length > MAX_SELECTION_BYTES)
    throw Error("Selection is too large");
  return p;
}
export function targetFromParams(input: URLSearchParams): Target {
  for (const key of input.keys())
    if (input.getAll(key).length > 1) throw Error("Repeated target parameter");
  const p = new URLSearchParams(input),
    type =
      p.get("t") ??
      (p.has("user")
        ? "portfolio"
        : p.has("gift")
          ? "gift"
          : "market");
  p.delete("t");
  p.set("currency", normalizeLinkCurrency(p.get("currency") || "GRAM"));
  if (type === "feed") {
    if ([...p.keys()].some((key) => !activitySelectionKeys.has(key)))
      throw Error("Invalid feed target");
    const choice = readActivityChoice(p);
    if (choice.error) throw Error(choice.error);
    return { type, choice, currency_id: p.get("currency")! };
  }
  if (
    (type === "gift" || type === "market") &&
    [...p.keys()].some(
      (k) =>
        ![
          "gift",
          "currency",
          "f",
          "collection",
          "mode",
          "bid_match",
          "sort",
          "venue",
          "filters",
          "min",
          "max",
          "from",
          "until",
        ].includes(k),
    )
  )
    throw Error("Invalid target");
  // Legacy Market launches may carry an explicit gift and unrelated filters.
  if (type === "gift" || (type === "market" && p.has("gift"))) {
    const slug = giftSlugFromInput(p.get("gift") ?? "");
    if (!slug) throw Error("Invalid gift slug");
    return { type: "gift", slug, currency_id: p.get("currency")! };
  }
  if (type === "market") return { type, selection: selectionFromParams(p) };
  if (
    type !== "portfolio" ||
    [...p.keys()].some(
      (k) =>
        !["user", "currency", "f", "sort", "collection", "filters"].includes(k),
    )
  )
    throw Error("Invalid target");
  const id = user(p.get("user")),
    sort = (p.get("sort") || "position_asc").replace(
      /^price_/,
      "value_",
    ) as PortfolioSort;
  p.delete("sort");
  p.delete("user");
  if (!/^(position|number|value)_(asc|desc)$/.test(sort))
    throw Error("Invalid portfolio sort");
  const f = selectionFromParams(p).filters,
    n = f.number;
  if (n && (n.min == null || n.min !== n.max))
    throw Error("Portfolio number must be exact");
  return {
    type,
    target: {
      user_id: id,
      currency_id: f.currency_id,
      sort,
      filters: {
        collection_id: f.collection_id ?? undefined,
        models: f.models,
        backdrops: f.backdrops,
        patterns: f.patterns,
        ...(n?.min == null ? {} : { number: n.min }),
      },
    },
  };
}
const LAUNCH_LIMIT = 512;

export function encodeTarget(
  target: Target,
  limit = LAUNCH_LIMIT,
): string | null {
  try {
    return readableLaunch(targetParams(target), Math.min(limit, LAUNCH_LIMIT));
  } catch {
    return null;
  }
}
export function decodeTarget(value: string): Target | null {
  if (value.length > LAUNCH_LIMIT) return null;
  try {
    const params = readableLaunchParams(value);
    return params ? targetFromParams(params) : null;
  } catch {
    return null;
  }
}
export function targetInlineQuery(
  target: Exclude<Target, { type: "feed" }>,
): string {
  const p = targetParams(target);
  if (target.type === "gift") return `${p.get("gift")} ${p.get("currency")}`;
  p.delete("t");
  return `${target.type} ${[...p].map(([k, v]) => `${k}=${k === "f" ? v : new URLSearchParams({ v }).toString().slice(2)}`).join(" ")}`;
}
export function targetWebsiteUrl(target: Target, origin: string): string {
  const url = new URL(origin);
  if (
    !["http:", "https:"].includes(url.protocol) ||
    url.username ||
    url.password
  )
    throw Error("Invalid app URL");
  const p = targetParams(target);
  p.delete("t");
  if (target.type === "gift") {
    url.pathname =
      url.pathname.replace(/\/$/, "") + giftPagePath(p.get("gift")!);
    const selectedCurrency = p.get("currency")!;
    url.search = selectedCurrency === "GRAM"
      ? ""
      : new URLSearchParams({ currency: selectedCurrency }).toString();
    url.hash = "";
    return url.href;
  }
  if (target.type === "portfolio") {
    url.pathname = `${url.pathname.replace(/\/$/, "")}/portfolio/${target.target.user_id}`;
    p.delete("user");
  } else if (target.type === "feed") {
    url.pathname = `${url.pathname.replace(/\/$/, "")}/feed`;
  }
  url.search = "";
  url.hash = p.toString();
  return url.href;
}
function botBase(username: string): URL {
  if (!/^[A-Za-z0-9_]+$/.test(username)) throw Error("Invalid bot username");
  return new URL(`https://t.me/${username}`);
}
export function targetBotUrl(
  target: Exclude<Target, { type: "feed" }>,
  username: string,
  origin?: string,
): string {
  const url = botBase(username),
    payload = encodeTarget(target, 64);
  if (payload) url.searchParams.set("start", payload);
  else {
    const text = targetInlineQuery(target);
    if ([...text].length <= 4096) url.searchParams.set("text", text);
    else {
      if (!origin) throw Error("Selection is too large");
      return targetWebsiteUrl(target, origin);
    }
  }
  return url.href;
}
export function targetAppUrl(
  target: Target,
  username: string,
  origin?: string,
): string | null {
  const url = botBase(username),
    payload = encodeTarget(target);
  if (payload) {
    url.searchParams.set("startapp", payload);
    return url.href;
  }
  return origin ? targetWebsiteUrl(target, origin) : null;
}

/** Direct URL state overrides launch defaults; attribute groups replace each other atomically. */
export function mergeTargetParams(
  input: URLSearchParams,
  target: Target,
): URLSearchParams {
  const direct = new URLSearchParams(input),
    attributes = ["f", "collection", "filters"].some((k) => direct.has(k));
  for (const [key, value] of targetParams(target))
    if (
      !direct.has(key) &&
      !(attributes && ["f", "collection", "filters"].includes(key))
    )
      direct.set(key, value);
  return direct;
}
