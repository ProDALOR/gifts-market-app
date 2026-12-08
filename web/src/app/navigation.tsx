import {
  selectionAt,
  selectionHref,
  selectionParams,
} from "../market-selection";
import type { MarketSelection } from "../market-selection";
import { SharedIcon } from "../ui/icons";
import "./navigation.css";
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { ReactNode, Dispatch, SetStateAction } from "react";
import type { TelegramContext } from "../telegram";
import { useTelegramBack } from "../telegram-ui";
import {
  initialLocation,
  lastViewHref,
  pagePath,
  pathRoute,
  returnPage,
} from "./routes";
import type { Page, Route } from "./routes";
import { lastViewKey, readLastView, writeLastView } from "./last-view";
import type { LastView } from "./last-view";
import { giftPagePath } from "../valuation/slug";
export type { Page } from "./routes";
type Memory = Map<string, unknown>;
type Navigation = {
  route: Route;
  currency: string;
  setCurrency: (value: string) => void;
  go: (page: Page, user?: number, replace?: boolean) => void;
  openMarket: (selection: MarketSelection) => void;
  openGift: (slug: string) => void;
  href: (page: Page, user?: number) => string;
  memory: Memory;
  rememberLocation: () => void;
  registerBack: (close: () => void, priority: number) => () => void;
};
const Context = createContext<Navigation | null>(null);
export const useNavigation = () => useContext(Context);
export function NavigationProvider({
  context,
  children,
  startAt,
}: {
  context: TelegramContext;
  children: (route: Route) => ReactNode;
  startAt?: ReturnType<typeof initialLocation>;
}) {
  const storageKey = useMemo(() => lastViewKey(context), [context]);
  const initial = useRef<ReturnType<typeof initialLocation> | undefined>(
    undefined,
  );
  if (!initial.current) {
    initial.current =
      startAt ??
      initialLocation(
        context,
        new URL(location.href),
        history.state,
        readLastView(storageKey),
      );
    history.replaceState(
      { ...history.state, giftsMarket: initial.current.route },
      "",
      initial.current.href,
    );
  }
  const [route, setRoute] = useState(initial.current.route),
    [currency, setCurrency] = useState(initial.current.currency);
  const memory = useRef<Memory>(new Map()).current;
  const urls = useRef<Record<Page, string>>({
    market: "/",
    feed: "/feed",
    portfolio: "/portfolio",
    profile: "/profile",
    gift: "/gift",
    [initial.current.route.page]: initial.current.href,
  });
  const scrolls = useRef(
    new Map([[initial.current.route.index, initial.current.scrollTop]]),
  );
  const restoring = useRef<number | undefined>(initial.current.scrollTop);
  const persisted = useRef<LastView | undefined>(undefined);
  const pageScrolls = useRef(new Map<string, number>());
  const pageKey = (value: Route) =>
    `${value.page}:${value.user ?? value.slug ?? ""}`;
  const current = useRef(route);
  current.current = route;
  const backs = useRef<{ close: () => void; priority: number }[]>([]);
  const [, setBackVersion] = useState(0);
  const registerBack = useCallback((close: () => void, priority: number) => {
    const entry = { close, priority };
    backs.current.push(entry);
    setBackVersion((v) => v + 1);
    return () => {
      backs.current = backs.current.filter((v) => v !== entry);
      setBackVersion((v) => v + 1);
    };
  }, []);
  useTelegramBack(context, backs.current.length > 0 || route.index > 0, () => {
    const top = backs.current.reduce<
      (typeof backs.current)[number] | undefined
    >(
      (best, v) => (!best || v.priority >= best.priority ? v : best),
      undefined,
    );
    if (top) top.close();
    else if (route.index > 0) history.back();
  });
  const [locationVersion, setLocationVersion] = useState(0);
  const saveView = useCallback(() => {
    const href = lastViewHref(new URL(location.href));
    if (!href) return;
    const scrollTop = Math.max(0, Math.round(restoring.current ?? scrollY));
    if (
      persisted.current?.href === href &&
      persisted.current.scrollTop === scrollTop
    )
      return;
    const view = { href, scrollTop };
    persisted.current = view;
    writeLastView(storageKey, view);
  }, [storageKey]);
  const rememberLocation = useCallback(() => {
    const next = location.pathname + location.search + location.hash;
    if (urls.current[current.current.page] !== next) {
      urls.current[current.current.page] = next;
      setLocationVersion((v) => v + 1);
    }
    saveView();
  }, [saveView]);
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const flush = () => {
      clearTimeout(timer);
      timer = undefined;
      saveView();
    };
    const scroll = () => {
      timer ??= setTimeout(flush, 500);
    };
    const visibility = () => {
      if (document.hidden) flush();
    };
    window.addEventListener("scroll", scroll, { passive: true });
    window.addEventListener("pagehide", flush);
    document.addEventListener("visibilitychange", visibility);
    return () => {
      clearTimeout(timer);
      window.removeEventListener("scroll", scroll);
      window.removeEventListener("pagehide", flush);
      document.removeEventListener("visibilitychange", visibility);
    };
  }, [saveView]);
  const rememberScroll = useCallback(() => {
    scrolls.current.set(current.current.index, scrollY);
    pageScrolls.current.delete(pageKey(current.current));
    pageScrolls.current.set(pageKey(current.current), scrollY);
    while (scrolls.current.size > 128)
      scrolls.current.delete(scrolls.current.keys().next().value!);
    while (pageScrolls.current.size > 4)
      pageScrolls.current.delete(pageScrolls.current.keys().next().value!);
  }, []);
  const navigate = useCallback(
    (url: URL, replace = false, returnTo?: Page) => {
      urls.current[current.current.page] =
        location.pathname + location.search + location.hash;
      rememberScroll();
      const next = {
        ...pathRoute(url.pathname),
        index: replace ? current.current.index : current.current.index + 1,
        ...(returnTo ? { returnTo } : {}),
      };
      if (
        next.page === current.current.page &&
        next.user === current.current.user &&
        next.slug === current.current.slug &&
        !replace &&
        !returnTo
      )
        return;
      if (!replace) {
        const entries = memory.get("navigation.entries") as
          { current: Map<number, Memory> } | undefined;
        for (const index of entries?.current.keys() ?? [])
          if (index >= next.index) entries?.current.delete(index);
      }
      if (!replace)
        scrolls.current.set(
          next.index,
          returnTo ? 0 : (pageScrolls.current.get(pageKey(next)) ?? 0),
        );
      (replace ? history.replaceState : history.pushState).call(
        history,
        { ...history.state, giftsMarket: next },
        "",
        selectionHref(url.pathname, selectionAt(url)),
      );
      current.current = next;
      const selectedCurrency = selectionAt(url).get("currency");
      if (selectedCurrency) setCurrency(selectedCurrency);
      setRoute(next);
    },
    [rememberScroll, memory],
  );
  const go = useCallback(
    (page: Page, user?: number, replace = false) => {
      const url = new URL(
        page === "portfolio" && user != null
          ? pagePath(page, user)
          : page === "gift"
            ? giftPagePath()
            : urls.current[page],
        location.origin,
      );
      url.searchParams.set("currency", currency);
      navigate(url, replace);
    },
    [currency, navigate],
  );
  const openMarket = useCallback(
    (selection: MarketSelection) => {
      navigate(
        new URL(
          selectionHref("/", selectionParams(selection)),
          location.origin,
        ),
        false,
        current.current.page,
      );
    },
    [navigate],
  );
  const openGift = useCallback(
    (slug: string) => {
      const url = new URL(giftPagePath(slug), location.origin);
      url.searchParams.set("currency", currency);
      navigate(url);
    },
    [currency, navigate],
  );
  useEffect(() => {
    const previous = history.scrollRestoration;
    history.scrollRestoration = "manual";
    const pop = () => {
      rememberScroll();
      const saved = history.state?.giftsMarket;
      const next = {
        ...pathRoute(location.pathname),
        index:
          Number.isSafeInteger(saved?.index) && saved.index >= 0
            ? saved.index
            : 0,
        ...(returnPage(saved?.returnTo)
          ? { returnTo: returnPage(saved?.returnTo) }
          : {}),
      };
      const nextCurrency = selectionAt(location).get("currency");
      if (nextCurrency) setCurrency(nextCurrency);
      current.current = next;
      setRoute(next);
    };
    window.addEventListener("popstate", pop);
    return () => {
      history.scrollRestoration = previous;
      window.removeEventListener("popstate", pop);
    };
  }, []);
  useLayoutEffect(() => {
    const target = scrolls.current.get(route.index) ?? 0;
    restoring.current = target;
    saveView();
    let done = false;
    const stop = () => {
      done = true;
      restoring.current = undefined;
      observer.disconnect();
      clearTimeout(deadline);
      window.removeEventListener("wheel", finish);
      window.removeEventListener("touchstart", finish);
      window.removeEventListener("keydown", key);
    };
    const finish = () => {
      stop();
      saveView();
    };
    const key = (event: KeyboardEvent) => {
      if (
        [
          "ArrowDown",
          "ArrowUp",
          "PageDown",
          "PageUp",
          "Home",
          "End",
          " ",
        ].includes(event.key)
      )
        finish();
    };
    const restore = () => {
      if (done) return;
      window.scrollTo(0, target);
      if (Math.abs(scrollY - target) < 2) finish();
    };
    const observer = new ResizeObserver(restore);
    observer.observe(document.body);
    const deadline = setTimeout(finish, 5000);
    window.addEventListener("wheel", finish, { passive: true });
    window.addEventListener("touchstart", finish, { passive: true });
    window.addEventListener("keydown", key);
    const frame = requestAnimationFrame(restore);
    return () => {
      cancelAnimationFrame(frame);
      stop();
    };
  }, [route.index, route.page, route.user, route.slug, saveView]);
  const href = useCallback(
    (page: Page, user?: number) => {
      const url = new URL(
        page === "portfolio" && user != null
          ? pagePath(page, user)
          : page === "gift"
            ? giftPagePath()
            : urls.current[page],
        location.origin,
      );
      url.searchParams.set("currency", currency);
      // Modified clicks/new tabs need an explicit destination without history state.
      if (page === "market") url.searchParams.set("page", "market");
      return selectionHref(url.pathname, selectionAt(url));
    },
    [currency, route, locationVersion],
  );
  const value = useMemo(
    () => ({
      route,
      currency,
      setCurrency,
      go,
      openMarket,
      openGift,
      href,
      memory,
      rememberLocation,
      registerBack,
    }),
    [
      route,
      currency,
      go,
      openMarket,
      openGift,
      href,
      memory,
      rememberLocation,
      registerBack,
    ],
  );
  return <Context.Provider value={value}>{children(route)}</Context.Provider>;
}
/** Bounded per-shell view state. Leaving a page releases its effects, not its filters/cache. */
export function usePageSlot<T>(key: string, create: () => T): { current: T } {
  const nav = useNavigation();
  const local = useRef<{ current: T } | undefined>(undefined);
  if (nav) {
    const existing = nav.memory.get(key) as { current: T } | undefined;
    if (existing) {
      nav.memory.delete(key);
      nav.memory.set(key, existing);
      return existing;
    }
    const value = { current: create() };
    if (nav.memory.size >= 16)
      nav.memory.delete(nav.memory.keys().next().value!);
    nav.memory.set(key, value);
    return value;
  }
  if (!local.current) local.current = { current: create() };
  return local.current;
}
export function usePageState<T>(
  key: string,
  create: () => T,
): [T, Dispatch<SetStateAction<T>>] {
  const slot = usePageSlot(key, create);
  const [state, setState] = useState(slot.current);
  useLayoutEffect(() => {
    slot.current = state;
  }, [slot, state]);
  return [state, setState];
}
/** A few recent history entries retain previews and loaded rows without keeping services alive. */
export function useHistorySlot<T>(
  key: string,
  create: () => T,
): { current: T } {
  const nav = useNavigation();
  const entries = usePageSlot<Map<number, Memory>>(
    "navigation.entries",
    () => new Map(),
  );
  const index = nav?.route.index ?? 0;
  let entry = entries.current.get(index);
  if (!entry) entry = new Map();
  entries.current.delete(index);
  entries.current.set(index, entry);
  while (entries.current.size > 4)
    entries.current.delete(entries.current.keys().next().value!);
  let slot = entry.get(key) as { current: T } | undefined;
  if (!slot) {
    slot = { current: create() };
    entry.set(key, slot);
  }
  return slot;
}
export function useHistoryState<T>(
  key: string,
  create: () => T,
): [T, Dispatch<SetStateAction<T>>] {
  const slot = useHistorySlot(key, create);
  const [state, setState] = useState(slot.current);
  useLayoutEffect(() => {
    slot.current = state;
  }, [slot, state]);
  return [state, setState];
}
/** Real URLs keep modified clicks and standalone views working. */
export function MarketLink({
  selection,
  children,
  ...props
}: Omit<import("react").AnchorHTMLAttributes<HTMLAnchorElement>, "href"> & {
  selection: MarketSelection;
}) {
  const nav = useNavigation();
  return (
    <a
      {...props}
      href={selectionHref("/", selectionParams(selection))}
      onClick={(event) => {
        props.onClick?.(event);
        if (
          !nav ||
          event.defaultPrevented ||
          event.button !== 0 ||
          event.metaKey ||
          event.ctrlKey ||
          event.shiftKey ||
          event.altKey ||
          (props.target && props.target !== "_self") ||
          props.download != null
        )
          return;
        event.preventDefault();
        nav.openMarket(selection);
      }}
    >
      {children}
    </a>
  );
}
export function useSharedCurrency(initial = "GRAM") {
  const nav = useNavigation();
  const [local, setLocal] = useState(initial);
  return [nav?.currency ?? local, nav?.setCurrency ?? setLocal] as const;
}
export function useNavigationBack(
  enabled: boolean,
  close: () => void,
  priority = 10,
) {
  const nav = useNavigation();
  const latest = useRef(close);
  latest.current = close;
  useLayoutEffect(
    () =>
      enabled ? nav?.registerBack(() => latest.current(), priority) : undefined,
    [enabled, nav?.registerBack, priority],
  );
}
export function AppLink({
  page,
  user,
  children,
  onClick,
  ...props
}: Omit<import("react").AnchorHTMLAttributes<HTMLAnchorElement>, "href"> & {
  page: Page;
  user?: number;
}) {
  const nav = useNavigation();
  return (
    <a
      {...props}
      href={
        nav?.href(page, user) ??
        (page === "market" ? "/?page=market" : pagePath(page, user))
      }
      onClick={(event) => {
        onClick?.(event);
        if (
          event.defaultPrevented ||
          !nav ||
          event.button !== 0 ||
          event.metaKey ||
          event.ctrlKey ||
          event.shiftKey ||
          event.altKey ||
          (props.target && props.target !== "_self") ||
          props.download != null
        )
          return;
        event.preventDefault();
        nav.go(page, user);
      }}
    >
      {children}
    </a>
  );
}
export function AppNavigation({ page }: { page: Page }) {
  const [keyboard, setKeyboard] = useState(false);
  useEffect(() => {
    let baseline = innerHeight,
      width = innerWidth;
    const update = () => {
      if (width !== innerWidth) {
        width = innerWidth;
        baseline = innerHeight;
      }
      baseline = Math.max(baseline, innerHeight);
      const active = document.activeElement;
      const focused =
        (active instanceof HTMLTextAreaElement ||
          (active instanceof HTMLInputElement &&
            [
              "text",
              "search",
              "email",
              "url",
              "tel",
              "password",
              "number",
            ].includes(active.type))) &&
        !active.readOnly &&
        !active.disabled;
      setKeyboard(
        focused &&
          baseline - (window.visualViewport?.height ?? innerHeight) > 120,
      );
    };
    document.addEventListener("focusin", update);
    document.addEventListener("focusout", update);
    window.addEventListener("resize", update);
    window.visualViewport?.addEventListener("resize", update);
    return () => {
      document.removeEventListener("focusin", update);
      document.removeEventListener("focusout", update);
      window.removeEventListener("resize", update);
      window.visualViewport?.removeEventListener("resize", update);
    };
  }, []);
  return (
    <nav
      className={`app-navigation${keyboard ? " keyboard-open" : ""}`}
      aria-label="App navigation"
    >
      {(["market", "feed", "portfolio"] as const).map((item) => (
        <AppLink
          page={item}
          key={item}
          aria-current={page === item ? "page" : undefined}
        >
          <SharedIcon name={item === "feed" ? "history" : item} />
          <span>
            {item === "market"
              ? "Market"
              : item === "feed"
                ? "Feed"
                : "Portfolio"}
          </span>
        </AppLink>
      ))}
    </nav>
  );
}
