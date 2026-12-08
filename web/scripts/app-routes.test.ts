import assert from "node:assert/strict";
import { test } from "node:test";
import {
  initialLocation,
  lastViewHref,
  pathRoute,
  portfolioUser,
  pagePath,
} from "../src/app/routes.ts";
import { lastViewKey } from "../src/app/last-view.ts";
import {
  portfolioLaunch,
  decodedPortfolio,
} from "./navigation-helpers.ts";
import { telegramLink } from "../src/telegram.ts";
import type { TelegramContext } from "../src/telegram.ts";
import { giftSlugFromInput } from "../src/valuation/slug.ts";
const context = (start: string): TelegramContext => ({
  initData: "",
  app: { initDataUnsafe: { start_param: start } } as TelegramContext["app"],
});
test("market return controls restore from local history, never link query parameters", () => {
  const url = new URL(
    "https://market.test/?page=market&currency=GRAM&returnTo=portfolio",
  );
  assert.equal(
    initialLocation(context(""), url, null).route.returnTo,
    undefined,
  );
  assert.equal(
    initialLocation(context(""), url, {
      giftsMarket: { page: "market", index: 1, returnTo: "portfolio" },
    }).route.returnTo,
    "portfolio",
  );
  assert.equal(
    initialLocation(context(""), url, {
      giftsMarket: {
        page: "market",
        index: 1,
        returnTo: "https://external.test",
      },
    }).route.returnTo,
    undefined,
  );
});
test("profile routes use the current session and discard market and launch parameters", () => {
  const result = initialLocation(
    context("portfolio-123"),
    new URL(
      "https://market.test/profile/?currency=XTR&user=456&gift=Gift-7&tgWebAppData=private&f=c=gift",
    ),
    null,
  );
  assert.deepEqual(result.route, { page: "profile", index: 0 });
  assert.equal(result.href, "/profile?currency=XTR");
  assert.equal(result.currency, "XTR");
  assert.equal(pagePath("profile"), "/profile");
  assert.equal(pagePath("portfolio", 123), "/portfolio/123");
});
test("portfolio launch targets apply once and explicit routes override persistent Mini App start parameters", () => {
  const ctx = context("portfolio-123");
  assert.deepEqual(
    initialLocation(ctx, new URL("https://market.test/"), null).route,
    { page: "portfolio", user: 123, index: 0 },
  );
  const returned = initialLocation(
    ctx,
    new URL("https://market.test/?currency=XTR"),
    { giftsMarket: { page: "market", index: 2 } },
  );
  assert.equal(returned.route.page, "market");
  assert.equal(returned.currency, "XTR");
  assert.equal(
    initialLocation(ctx, new URL("https://market.test/portfolio/456"), null)
      .route.user,
    456,
  );
  assert.equal(
    initialLocation(ctx, new URL("https://market.test/?page=market"), null)
      .route.page,
    "market",
  );
  assert.equal(
    initialLocation(ctx, new URL("https://market.test/?collection=gift"), null)
      .route.page,
    "market",
  );
});
test("gift launches canonicalize public selection once without keeping launch credentials in URLs", () => {
  const ctx = context("market-bids__ci-unrelated__currency-XTR__gift-Gift-123");
  const first = initialLocation(
    ctx,
    new URL(
      "https://market.test/?tgWebAppData=private&tgWebAppStartParam=ignored",
    ),
    null,
  );
  assert.equal(first.route.page, "gift");
  assert.equal(first.href, "/gift/Gift-123?currency=XTR");
  assert(!first.href.includes("private"));
  assert(!first.href.includes("tgWebApp"));
  const returned = initialLocation(
    ctx,
    new URL("https://market.test/?collection=gift&currency=GRAM"),
    { giftsMarket: { page: "market", index: 1 } },
  );
  assert.equal(returned.route.page, "market", "returning must not replay the launch");
});
test("standalone gift links resolve independently of the last market and Telegram launch state", () => {
  const root = "https://market.test";
  const last = { href: "/?collection=Other", scrollTop: 500 };
  const direct = initialLocation(
    context("portfolio-123"),
    new URL("/gift/MythMask-52692/?currency=XTR&tgWebAppData=private", root),
    null,
    last,
  );
  assert.deepEqual(direct.route, { page: "gift", slug: "MythMask-52692", index: 0 });
  assert.equal(direct.href, "/gift/MythMask-52692?currency=XTR");
  assert.equal(direct.scrollTop, 0);
  assert.equal(lastViewHref(new URL(direct.href, root)), undefined);

  const launch = initialLocation(
    context("gift-MythMask-52692__currency-XTR"),
    new URL("/", root),
    null,
    last,
  );
  assert.equal(launch.href, direct.href);
  const old = initialLocation(
    context(""),
    new URL("/#gift=MythMask-52692&f=&currency=XTR", root),
    null,
  );
  assert.equal(old.href, direct.href);
  for (const href of [
    "/?gift=MythMask-52692&collection=unrelated&currency=XTR",
    "/?gift=MythMask-52692&f=c%3Dunrelated&currency=XTR&mode=bid",
    "/?gift=MythMask-52692&collection=unrelated&currency=STARS",
    "/#gift=MythMask-52692&f=c%3Dunrelated&currency=XTR",
  ])
    assert.equal(initialLocation(context(""), new URL(href, root), null).href, direct.href);
  const invalid = initialLocation(
    context(""),
    new URL("/?gift=Gift-1&gift=Gift-2&collection=unrelated", root),
    null,
  );
  assert.equal(invalid.route.invalidGift, true);
  assert.equal(invalid.route.page, "gift");
  assert.equal(pathRoute("/gift/MythMask-0").invalidGift, true);
});
test("gift lookup accepts Telegram gift URLs and rejects unrelated or malformed inputs", () => {
  for (const value of [
    " MythMask-052692 ",
    "t.me/nft/MythMask-52692",
    "https://telegram.me/nft/MythMask-52692?x=1#source",
  ]) assert.equal(giftSlugFromInput(value), "MythMask-52692");
  for (const value of [
    "https://t.me.evil.test/nft/MythMask-52692",
    "https://t.me@evil.test/nft/MythMask-52692",
    "https://t.me:444/nft/MythMask-52692",
    "https://t.me/not-a-gift",
    "https://t.me/nft/MythMask-52692/extra",
    "MythMask-0",
    "MythMask-4294967296",
  ]) assert.equal(giftSlugFromInput(value), undefined, value);
});
test("portfolio routes and identities reject invalid or lossy identifiers", () => {
  for (const value of [
    "0",
    "-1",
    "foo",
    "9007199254740992",
    "1e3",
    " 123 ",
    true,
    null,
    {},
    [],
  ])
    assert.equal(portfolioUser(value), undefined);
  assert.equal(portfolioUser("123"), 123);
  assert.deepEqual(pathRoute("/portfolio/123"), {
    page: "portfolio",
    user: 123,
  });
  assert.equal(
    initialLocation(
      context("portfolio-0"),
      new URL("https://market.test/"),
      null,
    ).route.page,
    "market",
  );
  assert.equal(
    initialLocation(context(""), new URL("https://market.test/"), {
      giftsMarket: { page: "market", index: -1 },
    }).route.index,
    0,
  );
  const signed = { initData: "start_param=portfolio-123" };
  assert.equal(
    initialLocation(signed, new URL("https://market.test/"), null).route.user,
    123,
  );
});

test("portfolio message links restore owner currency filters and sorting while explicit routes still win", async () => {
  const { portfolioFiltersFromParams } =
    await import("../src/portfolio/links.ts");
  const params = new URLSearchParams({
    user: "123",
    currency: "XTR",
    f: "c=gift|m=model|b=black|s=sun|n=42",
    sort: "position_desc",
  });
  const payload = portfolioLaunch(params)!;
  assert.ok(payload.startsWith("portfolio-123__"));
  assert.ok(payload.length <= 512);
  const first = initialLocation(
    context(payload),
    new URL("https://market.test/"),
    null,
  );
  assert.deepEqual(first.route, { page: "portfolio", user: 123, index: 0 });
  assert.equal(first.currency, "XTR");
  const decoded = new URL(first.href, "https://market.test").searchParams;
  const filters = portfolioFiltersFromParams(decoded);
  assert.equal(filters.collection, "gift");
  assert.deepEqual(filters.traits.models, ["model"]);
  assert.deepEqual(filters.traits.backdrops, ["black"]);
  assert.deepEqual(filters.traits.patterns, ["sun"]);
  assert.equal(filters.number, "42");
  assert.equal(filters.sort, "position_desc");
  const website = initialLocation(
    context(""),
    new URL("https://market.test/portfolio/123#" + params),
    null,
  );
  assert.equal(
    portfolioFiltersFromParams(
      new URL(website.href, "https://market.test").searchParams,
    ).sort,
    "position_desc",
  );
  assert.equal(
    initialLocation(
      context(payload),
      new URL("https://market.test/?gift=Gift-7"),
      null,
    ).route.page,
    "gift",
  );
  assert.equal(
    initialLocation(
      context(payload),
      new URL("https://market.test/portfolio/456?currency=GRAM"),
      null,
    ).route.user,
    456,
  );
  assert.equal(decodedPortfolio("p_" + "a".repeat(511)), null);
  assert.equal(decodedPortfolio("p_!!!!"), null);
});

test("portfolio launches merge direct sort and currency overrides once without changing the owner", async () => {
  const { encodeTarget } = await import("../src/targets.ts");
  const payload = encodeTarget({
    type: "portfolio",
    target: { user_id: 123, currency_id: "GRAM", sort: "number_desc" },
  })!;
  const result = initialLocation(
    context(payload),
    new URL("https://market.test/?sort=value_asc&currency=XTR"),
    null,
  );
  const query = new URL(result.href, "https://market.test").searchParams;
  assert.equal(result.route.user, 123);
  assert.equal(query.get("sort"), "value_asc");
  assert.equal(query.get("currency"), "XTR");
  assert(!result.href.includes("tgWebApp"));
});
test("feed routes preserve filters without consuming Mini App portfolio launches", () => {
  assert.deepEqual(pathRoute("/feed/"), { page: "feed" });
  assert.equal(pagePath("feed"), "/feed");
  const result = initialLocation(
    context("portfolio-123"),
    new URL(
      "https://market.test/feed?f=c%3Dgift&currency=XTR&events=listed,sold&venue=tonnel&tgWebAppData=secret",
    ),
    null,
  );
  assert.equal(result.route.page, "feed");
  const params = new URL(result.href, "https://market.test").searchParams;
  assert.equal(params.get("f"), "c=gift");
  assert.equal(params.get("events"), "listed,sold");
  assert.equal(params.get("venue"), "tonnel");
  assert.equal(params.has("tgWebAppData"), false);
  assert.equal(
    initialLocation(context(""), new URL("https://market.test/"), {
      giftsMarket: { page: "market", index: 1, returnTo: "feed" },
    }).route.returnTo,
    "feed",
  );
});

test("Telegram Feed links restore the selected tab and filters ahead of a saved view", () => {
  const filters = new URLSearchParams({
    page: "feed",
    f: "c=@slug:MythMask|m=@name:Dogfather|b=@name:Black|s=@name:Sun",
    currency: "XTR",
    venue: "tonnel",
    events: "sold",
    activity: "interesting",
    tgWebAppData: "private",
  });
  const link = new URL(
    telegramLink({ auth_enabled: true, bot_username: "fixture_bot" }, filters)!,
  );
  assert.equal(link.origin, "https://t.me");
  const launch = link.searchParams.get("startapp")!;
  const result = initialLocation(
    context(launch),
    new URL("https://market.test/"),
    null,
    { href: "/?f=c%3Dgift", scrollTop: 400 },
  );
  assert.deepEqual(result.route, { page: "feed", index: 0 });
  assert.equal(result.scrollTop, 0);
  const reopened = new URL(result.href, "https://market.test");
  assert.equal(reopened.pathname, "/feed");
  filters.delete("page");
  filters.delete("tgWebAppData");
  assert.deepEqual(
    Object.fromEntries(reopened.searchParams),
    Object.fromEntries(filters),
  );
  assert.equal(
    initialLocation(
      context(launch),
      new URL("https://market.test/?f=c=gift"),
      null,
    ).route.page,
    "market",
  );
});

test("ordinary launches resume the saved route and filters with a fresh history entry", () => {
  for (const href of [
    "/?f=c%3D%40slug%3AMythMask&currency=XTR&mode=bid&sort=price_desc",
    "/feed?f=b%3D%40name%3ABlack&currency=XTR&activity=interesting&events=sold",
    "/portfolio/123?currency=XTR&f=c%3Dgift&sort=position_desc",
    "/profile?currency=XTR",
  ]) {
    const origin = new URL("https://market.test/");
    const saved = { href, scrollTop: 520 };
    const result = initialLocation(context(""), origin, null, saved);
    assert.equal(result.href, lastViewHref(new URL(href, origin)));
    assert.equal(result.currency, "XTR");
    assert.equal(result.route.index, 0);
    assert.equal(result.scrollTop, 520);
    assert.equal(result.route.returnTo, undefined);
  }
});

test("explicit page, selection, and Telegram launch links take precedence over resume", () => {
  const saved = { href: "/feed?currency=XTR&activity=all", scrollTop: 250 };
  for (const href of [
    "/?page=market",
    "/?currency=GRAM",
    "/?gift=Gift-7",
    "/profile",
    "/portfolio/456",
    "/feed?activity=interesting",
  ]) {
    const target = new URL(href, "https://market.test");
    assert.deepEqual(
      initialLocation(context(""), target, null, saved),
      initialLocation(context(""), target, null),
    );
  }
  const launched = initialLocation(
    context("portfolio-123"),
    new URL("https://market.test/"),
    null,
    saved,
  );
  assert.equal(launched.route.user, 123);
  assert.equal(launched.scrollTop, 0);
  const same = new URL(saved.href, "https://market.test/");
  const history = { giftsMarket: { page: "feed", index: 3 } };
  assert.equal(
    initialLocation(context(""), same, history, saved).scrollTop,
    250,
  );
  same.searchParams.set("activity", "interesting");
  assert.equal(initialLocation(context(""), same, history, saved).scrollTop, 0);
});

test("resume stores only public view settings and ignores invalid or external saved targets", () => {
  const root = new URL("https://market.test/");
  assert.equal(
    lastViewHref(
      new URL("/?currency=XTR&gift=Gift-7&tgWebAppData=secret", root),
    ),
    "/?currency=XTR",
  );
  for (const href of [
    "//elsewhere.test/feed",
    "/docs",
    "/portfolio/0",
    "/feed?activity=unknown",
    "/?f=invalid",
  ]) {
    assert.equal(
      initialLocation(context(""), root, null, { href, scrollTop: 520 }).href,
      "/",
    );
  }
  const forUser = (id: number) =>
    lastViewKey({
      initData: new URLSearchParams({
        user: JSON.stringify({ id }),
      }).toString(),
    });
  assert.notEqual(forUser(123), forUser(456));
  assert.notEqual(forUser(123), lastViewKey({ initData: "" }));
});
