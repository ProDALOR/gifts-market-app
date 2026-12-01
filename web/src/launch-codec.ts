import { activityTabs } from "./activity/model.ts";

const marketTabs = { asks: "ask", bids: "bid", sales: "executed" } as const;
const feedTabs = Object.fromEntries(
  Object.entries(activityTabs).map(([tab, kinds]) => [
    tab.toLowerCase(),
    [...kinds].sort().join(","),
  ]),
);
const filterKeys = new Set(["c", "m", "b", "s", "n"]);
const fields = new Set([
  "currency",
  "venue",
  "match",
  "sort",
  "min",
  "max",
  "from",
  "until",
  "gift",
  "activity",
  "events",
]);
const aliasPrefix = (key: string) => (key === "c" ? "@slug:" : "@name:");

// Telegram accepts ASCII letters, digits, hyphens and underscores. Escape UTF-8
// bytes as _HH so __ can separate fields without colliding with their values.
const escape = (value: string) =>
  encodeURIComponent(value)
    .replace(
      /[_.!~*'()]/g,
      (char) => `%${char.charCodeAt(0).toString(16).toUpperCase()}`,
    )
    .replaceAll("%", "_");
const unescape = (value: string) =>
  decodeURIComponent(value.replaceAll("_", "%"));

export function readableLaunch(
  params: URLSearchParams,
  limit: number,
): string | null {
  const type = params.get("t");
  const feedTab =
    type === "feed"
      ? (Object.keys(feedTabs).find(
          (tab) => feedTabs[tab] === (params.get("events") ?? ""),
        ) ?? "custom")
      : undefined;
  let payload =
    type === "gift"
      ? `gift-${params.get("gift")}`
      : type === "portfolio"
        ? `portfolio-${params.get("user")}`
        : type === "feed"
          ? `feed-${feedTab}`
          : `market-${Object.keys(marketTabs).find((tab) => marketTabs[tab as keyof typeof marketTabs] === params.get("mode"))}`;
  if (payload.length > limit) return null;
  for (const [key, value] of params) {
    if (key === "f") {
      if (!value) continue;
      for (const group of value.split("|")) {
        const [tag, refs] = group.split("=", 2);
        for (const ref of refs.split(",")) {
          const prefix = aliasPrefix(tag);
          const alias = tag !== "n" && ref.startsWith(prefix);
          const field = alias || tag === "n" ? tag : `${tag}i`;
          payload += `__${field}-${escape(decodeURIComponent(alias ? ref.slice(prefix.length) : ref))}`;
          if (payload.length > limit) return null;
        }
      }
    } else if (
      key !== "t" &&
      key !== "mode" &&
      key !== "user" &&
      !(key === "gift" && type === "gift") &&
      !(key === "currency" && value === "GRAM") &&
      !(key === "bid_match" && value === "all") &&
      !(key === "activity" && value === "interesting") &&
      !(key === "events" && feedTab !== "custom")
    ) {
      payload += `__${key === "bid_match" ? "match" : key}-${key === "sort" ? value.replaceAll("_", "-") : escape(value)}`;
      if (payload.length > limit) return null;
    }
  }
  return payload;
}

export function readableLaunchParams(payload: string): URLSearchParams | null {
  if (!payload || /[^A-Za-z0-9_-]/.test(payload)) return null;
  const [header, ...tokens] = payload.split("__");
  const dash = header.indexOf("-");
  if (dash < 1) return null;
  const type = header.slice(0, dash),
    subject = header.slice(dash + 1);
  const params = new URLSearchParams({ t: type });
  if (type === "market" && Object.hasOwn(marketTabs, subject)) {
    params.set("mode", marketTabs[subject as keyof typeof marketTabs]);
  } else if (
    type === "feed" &&
    (Object.hasOwn(feedTabs, subject) || subject === "custom")
  ) {
    params.set("activity", "interesting");
    if (feedTabs[subject]) params.set("events", feedTabs[subject]);
  } else if (type === "gift" && subject) {
    params.set("gift", subject);
  } else if (type === "portfolio" && subject) {
    params.set("user", subject);
  } else return null;

  const groups = new Map<string, string[]>();
  const seen = new Set<string>();
  for (const token of tokens) {
    const separator = token.indexOf("-");
    if (separator < 1 || separator === token.length - 1) return null;
    const tag = token.slice(0, separator);
    const value = unescape(token.slice(tag.length + 1));
    const group = tag.endsWith("i") ? tag.slice(0, -1) : tag;
    if (filterKeys.has(group)) {
      if (
        type === "gift" ||
        ((group === "c" || group === "n") && groups.has(group))
      )
        return null;
      if (group === "n" && (tag !== "n" || /[^0-9.]/.test(value))) return null;
      const ref =
        group !== "n" && group === tag ? aliasPrefix(group) + value : value;
      const refs = groups.get(group) ?? [];
      refs.push(group === "n" ? ref : encodeURIComponent(ref));
      groups.set(group, refs);
      continue;
    }
    if (!fields.has(tag) || seen.has(tag)) return null;
    if (type === "gift" && tag !== "currency") return null;
    if (tag === "events" && (type !== "feed" || subject !== "custom"))
      return null;
    if (tag === "activity" && type !== "feed") return null;
    seen.add(tag);
    params.set(
      tag === "match" ? "bid_match" : tag,
      tag === "sort" ? value.replaceAll("-", "_") : value,
    );
  }
  if (type === "feed" && subject === "custom" && !params.has("events"))
    return null;
  if (type !== "gift")
    params.set(
      "f",
      [...groups].map(([key, refs]) => `${key}=${refs.join(",")}`).join("|"),
    );
  return params;
}
