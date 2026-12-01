import type { TelegramContext } from "../telegram";

export type LastView = { href: string; scrollTop: number };

export function lastViewKey(context: TelegramContext) {
  if (!context.app && !context.initData) return "market.last-view.web";
  try {
    const user = JSON.parse(
      new URLSearchParams(context.initData).get("user") ?? "null",
    );
    if (Number.isSafeInteger(user?.id) && user.id > 0)
      return `market.last-view.telegram.${user.id}`;
  } catch {
    // The local preference also works when launch data has no user.
  }
  return "market.last-view.telegram";
}

export function readLastView(key: string): LastView | undefined {
  try {
    const value = JSON.parse(localStorage.getItem(key) ?? "null");
    if (
      typeof value?.href === "string" &&
      Number.isSafeInteger(value.scrollTop) &&
      value.scrollTop >= 0
    )
      return { href: value.href, scrollTop: value.scrollTop };
  } catch {
    // Storage is optional in embedded browsers.
  }
}

export function writeLastView(key: string, value: LastView) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // Storage is optional in embedded browsers.
  }
}
