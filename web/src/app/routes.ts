import {
  MAX_SELECTION_BYTES,
  selectionAt,
  selectionFromParams,
  selectionHref,
} from "../market-selection.ts";
import { mergeTargetParams, normalizeLinkCurrency } from "../targets.ts";
import { cleanSelection, launchTarget } from "../telegram.ts";
import type { TelegramContext } from "../telegram.ts";
import {
  activitySelectionKeys,
  readActivityChoice,
} from "../activity/selection.ts";
import { portfolioFiltersFromParams } from "../portfolio/links.ts";
import type { LastView } from "./last-view.ts";
import { giftPagePath, giftSlugFromInput } from "../valuation/slug.ts";
export type Page = "market" | "feed" | "portfolio" | "profile" | "gift";
export type Route = {
  page: Page;
  user?: number;
  slug?: string;
  invalidGift?: boolean;
  index: number;
  returnTo?: Page;
};
export const returnPage = (value: unknown): Page | undefined =>
  value === "market" ||
  value === "feed" ||
  value === "portfolio" ||
  value === "profile" ||
  value === "gift"
    ? value
    : undefined;
export function pagePath(page: Page, user?: number, slug?: string) {
  if (page === "gift") return giftPagePath(slug);
  if (page === "feed") return "/feed";
  if (page === "portfolio") return `/portfolio${user ? `/${user}` : ""}`;
  return page === "profile" ? "/profile" : "/";
}
export const portfolioUser = (value: unknown) => {
  if (typeof value !== "number" && typeof value !== "string") return undefined;
  if (typeof value === "string" && !/^[0-9]+$/.test(value)) return undefined;
  const id = Number(value);
  return Number.isSafeInteger(id) && id > 0 ? id : undefined;
};
export function pathRoute(path: string): Omit<Route, "index"> {
  const gift = /^\/gift(?:\/([^/]+))?\/?$/.exec(path);
  if (gift) {
    const slug = gift[1] && giftSlugFromInput(gift[1]);
    return {
      page: "gift",
      ...(slug ? { slug } : gift[1] ? { invalidGift: true } : {}),
    };
  }
  if (/^\/feed\/?$/.test(path)) return { page: "feed" };
  if (/^\/profile\/?$/.test(path)) return { page: "profile" };
  const match = /^\/portfolio(?:\/(\d+))?\/?$/.exec(path);
  return match
    ? { page: "portfolio", user: portfolioUser(match[1]) }
    : { page: "market" };
}

const pageKeys = {
  feed: activitySelectionKeys,
  portfolio: new Set(["currency", "f", "collection", "filters", "sort"]),
  profile: new Set(["currency"]),
  gift: new Set(["currency"]),
};
function pageParams(page: Page, params: URLSearchParams) {
  return page === "market"
    ? cleanSelection(params)
    : new URLSearchParams(
        [...params].filter(([key]) => pageKeys[page].has(key)),
      );
}

/** Persist a public page and its filters, independently of launch data and history state. */
export function lastViewHref(url: URL): string | undefined {
  const route = pathRoute(url.pathname);
  if (route.page === "gift") return;
  const path = pagePath(route.page, route.user);
  if (url.pathname !== path) return;
  try {
    const params = pageParams(route.page, selectionAt(url));
    if (route.page === "feed") {
      if (readActivityChoice(params).error) return;
    } else if (route.page === "portfolio") {
      portfolioFiltersFromParams(params);
    } else {
      selectionFromParams(params);
    }
    return selectionHref(path, params);
  } catch {
    // Invalid filters should not replace the last usable view.
  }
}

function savedView(url: URL, last?: LastView) {
  if (!last?.href.startsWith("/") || last.href.length > MAX_SELECTION_BYTES * 3)
    return;
  try {
    const target = new URL(last.href, url);
    if (target.origin !== url.origin) return;
    const href = lastViewHref(target);
    if (href) return { href, scrollTop: last.scrollTop };
  } catch {
    // Ignore a saved URL that is no longer usable.
  }
}

export function initialLocation(
  context: TelegramContext,
  url: URL,
  state: unknown,
  last?: LastView,
) {
  const remembered =
    state && typeof state === "object" && "giftsMarket" in state
      ? (state as { giftsMarket?: Route }).giftsMarket
      : undefined;
  let route = pathRoute(url.pathname);
  let direct = selectionAt(url);
  const explicitMarket =
    direct.get("page") === "market" ||
    direct.has("f") ||
    direct.has("filters") ||
    direct.has("collection") ||
    direct.has("gift");
  const launch =
    !remembered && !explicitMarket && route.page === "market"
      ? launchTarget(context, direct)
      : null;
  if (launch?.type === "portfolio")
    route = { page: "portfolio", user: launch.target.user_id };
  if (launch?.type === "feed") route = { page: "feed" };
  if (launch?.type === "gift") route = { page: "gift", slug: launch.slug };
  if (route.page === "market" && direct.has("gift")) {
    const gifts = direct.getAll("gift");
    const slug = gifts.length === 1 && giftSlugFromInput(gifts[0]);
    route = slug ? { page: "gift", slug } : { page: "gift", invalidGift: true };
  }
  const saved = savedView(url, last);
  const resume =
    saved &&
    !remembered &&
    !launch &&
    url.pathname === "/" &&
    !explicitMarket &&
    !direct.has("page") &&
    !direct.has("events") &&
    !direct.has("activity") &&
    !direct.get("tgWebAppStartParam") &&
    !cleanSelection(direct).size;
  if (resume) {
    const target = new URL(saved.href, url);
    route = pathRoute(target.pathname);
    direct = selectionAt(target);
  }
  const restored = launch ? mergeTargetParams(direct, launch) : direct;
  const params = pageParams(route.page, restored);
  const selectedCurrency =
    direct.get("currency") || params.get("currency") || "GRAM";
  const currency =
    route.page === "gift"
      ? normalizeLinkCurrency(selectedCurrency)
      : selectedCurrency;
  if (route.page !== "market") params.set("currency", currency);
  const href = selectionHref(
    pagePath(route.page, route.user, route.slug),
    params,
  );
  return {
    route: {
      ...route,
      index:
        Number.isSafeInteger(remembered?.index) && remembered!.index >= 0
          ? remembered!.index
          : 0,
      ...(returnPage(remembered?.returnTo)
        ? { returnTo: returnPage(remembered?.returnTo) }
        : {}),
    },
    href,
    currency,
    scrollTop:
      saved && (resume || (remembered && saved.href === href))
        ? saved.scrollTop
        : 0,
  };
}
