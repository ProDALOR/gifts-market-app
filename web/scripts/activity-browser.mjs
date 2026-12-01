// Full shell + real Feed page; only transport/media data is synthetic.
import assert from "node:assert/strict";
import { mkdtemp, mkdir, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright";
import {
  floorReport,
  fixtureDisplay,
  giftReport,
  bestBidResult,
} from "./valuation-fixture.mjs";
const root = fileURLToPath(new URL("..", import.meta.url));
const cacheDir = await mkdtemp(join(tmpdir(), "activity-browser-"));
const output = fileURLToPath(new URL("../../.market/run", import.meta.url));
const svg = await readFile(
  new URL("../src/brand/liberty-figure.svg", import.meta.url),
);
const tgs = await readFile(
  new URL("../src/brand/liberty-figure.tgs", import.meta.url),
);
const html = `<!doctype html><html><head><meta name="viewport" content="width=device-width,initial-scale=1"></head><body><div id="root"></div><script type="module">
import React from'react';import{createRoot}from'react-dom/client';import{AppShell}from'/src/app/shell.tsx';import{AppNavigation}from'/src/app/navigation.tsx';import'/src/style.css';
window.instance=Math.random();const context={initData:''};
createRoot(document.getElementById('root')).render(React.createElement(AppShell,{context,market:React.createElement(AppNavigation,{page:'market'})}));
</script></body></html>`;
const server = await createServer({
  root,
  cacheDir,
  configFile: false,
  server: { host: "127.0.0.1", port: 0 },
  plugins: [
    {
      name: "activity-fixture",
      configureServer(server) {
        server.middlewares.use(async (req, res, next) => {
          if (["/", "/feed", "/profile"].includes(req.url.split("?")[0])) {
            res.setHeader("content-type", "text/html");
            res.end(await server.transformIndexHtml(req.url, html));
          } else next();
        });
      },
    },
  ],
});
const cursor = (n) => String(n).padStart(32, "a");
const collection = {
  id: "gift",
  name: "Resistance Dog",
  slug: "ResistanceDog",
  preview: {
    thumbnail_url: "/media/models/model/thumbnail",
    preview_url: "/media/models/model/preview",
    animation_url: "/media/models/model/animation",
  },
};
const models = [
  { kind: "model", id: "model", name: "Dogfather", media: collection.preview },
  {
    kind: "model",
    id: "long-model",
    name: "Extraordinarily Bright Midnight Constellation",
    media: collection.preview,
  },
];
const backdrops = [
  {
    kind: "backdrop",
    id: "back",
    name: "Carmine",
    palette: { center: "#ce8271", edge: "#b35c63", pattern: "#9d3940" },
  },
];
const patterns = [
  {
    kind: "pattern",
    id: "symbol",
    name: "Sun",
    media: { preview_url: "/media/patterns/symbol/preview" },
  },
];
const event = (n, kind = "listed") => ({
  id: cursor(n),
  kind,
  observed_at: new Date(Date.now() - n * 31_000).toISOString(),
  order: {
    id: `order-${n % 10}`,
    kind:
      kind === "sold" ? "executed" : kind.startsWith("bid_") ? "bid" : "ask",
    price: "8",
    quantity: 1,
    observed_at: new Date().toISOString(),
    ...(kind === "sold"
      ? { executed_at: new Date(Date.now() - n * 31_000).toISOString() }
      : {}),
    book: { collection_id: "gift", currency_id: "GRAM", venue_id: "venue" },
    target: kind.startsWith("bid_")
      ? {
          kind: "criteria",
          models: ["model"],
          backdrops: ["back"],
          patterns: [],
        }
      : {
          kind: "gift",
          id: `gift-${n}`,
          number: n,
          traits: {
            model: n % 2 ? "long-model" : "model",
            backdrop: "back",
            pattern: "symbol",
          },
        },
  },
  ...(kind === "repriced" ? { previous_price: "10" } : {}),
  valuation: {
    status: "value",
    estimate: "10",
    discount_percent: "20",
    observed_at: new Date(Date.now() - 60000).toISOString(),
  },
});
const deal = (n, price, percent, minutes) => {
  const row = event(n, "repriced");
  row.order.price = price;
  row.observed_at = new Date(Date.now() - minutes * 60_000).toISOString();
  row.valuation.discount_percent = percent;
  return row;
};
const pageData = (events, checkpoint, more = false) => ({
  events,
  cursor: cursor(checkpoint),
  more,
});
let browser;
try {
  await server.listen();
  await mkdir(output, { recursive: true });
  browser = await chromium.launch({ headless: true });
  for (const viewport of [
    { width: 320, height: 700 },
    { width: 390, height: 844 },
    { width: 1440, height: 900 },
  ]) {
    const page = await browser.newPage({
      viewport,
      reducedMotion: "reduce",
      colorScheme: viewport.width < 960 ? "dark" : "light",
    });
    const errors = [];
    page.on("pageerror", (e) => {
      errors.push(e.message);
      console.error(e.message);
    });
    page.on("console", (m) => {
      if (m.type() === "error") console.error(m.text());
    });
    page.setDefaultTimeout(10000);
    const watches = [],
      requests = [],
      cancelled = [];
    const sockets = [];
    let live,
      holdOlder = false,
      held;
    await page.route(
      (url) => url.pathname === "/telegram",
      (r) =>
        r.fulfill({
          json: {
            auth_enabled: false,
            public_url: "https://example.test",
            bot_username: "testbot",
          },
        }),
    );
    await page.route(
      (url) => url.pathname === "/catalog",
      (r) =>
        r.fulfill({
          headers: { etag: '"directory"' },
          json: {
            collections: [collection],
            currencies: [{ id: "GRAM", name: "GRAM", decimals: 9 }],
            venues: [{ id: "venue", name: "MRKT" }],
            books: [
              { collection_id: "gift", venue_id: "venue", currency_id: "GRAM" },
            ],
          },
        }),
    );
    await page.route(
      (url) => url.pathname.startsWith("/collections/"),
      (r) =>
        r.fulfill({
          headers: { etag: '"details"' },
          json: { collection, models, backdrops, patterns },
        }),
    );
    await page.route(
      (url) => url.pathname.startsWith("/media/"),
      (r) =>
        r.fulfill(
          r.request().url().includes("/animation")
            ? { contentType: "application/x-tgsticker", body: tgs }
            : { contentType: "image/svg+xml", body: svg },
        ),
    );
    await page.route("**/valuations/strategies", (r) =>
      r.fulfill({
        json: [
          {
            id: "gift_floor",
            revision: "r1",
            purpose: "estimate",
            name: "Gift floor",
            description: "Estimate",
            input: {
              targets: ["gift", "gift_attributes"],
              period: "unsupported",
            },
            display: fixtureDisplay("gift_floor"),
            documentation_url: "/guide",
            documentation_revision: "r1",
          },
          {
            id: "best_bid",
            revision: "r1",
            purpose: "quote",
            name: "Best bid",
            description: "Bid",
            input: {
              targets: ["gift", "gift_attributes", "selection"],
              period: "unsupported",
            },
            display: fixtureDisplay("best_bid"),
            documentation_url: "/guide",
            documentation_revision: "r1",
          },
        ],
      }),
    );
    const send = (socket, value) => socket.send(JSON.stringify(value));
    await page.routeWebSocket("**/ws", (socket) => {
      sockets.push(socket);
      send(socket, { type: "market.status", status: "available" });
      socket.onMessage((raw) => {
        const frame = JSON.parse(String(raw));
        if (frame.type === "cancel") {
          cancelled.push(frame.id);
          return;
        }
        if (frame.type === "catalog.watch")
          send(socket, {
            type: "catalog.versions",
            id: frame.id,
            versions: {
              directory: "directory",
              collections: Object.fromEntries(
                frame.collection_ids.map((id) => [id, "details"]),
              ),
            },
          });
        if (frame.type === "feed.watch") {
          watches.push(frame);
          live = { socket, id: frame.id };
          send(socket, {
            type: "feed.snapshot",
            id: frame.id,
            data: frame.params.filters.below_estimate
              ? pageData(
                  [deal(201, "7", "30", 25), deal(202, "8", "20", 2)],
                  202,
                )
              : frame.params.after
                ? pageData([], 150)
                : pageData(
                    Array.from({ length: 60 }, (_, i) =>
                      event(
                        i + 41,
                        frame.params.filters.kinds.length === 1
                          ? frame.params.filters.kinds[0]
                          : i % 5 === 0
                            ? "repriced"
                            : "listed",
                      ),
                    ),
                    100,
                    true,
                  ),
          });
        }
        if (frame.type === "request" && frame.method === "feed.query") {
          requests.push(frame);
          const deliver = () =>
            send(socket, {
              type: "result",
              id: frame.id,
              method: frame.method,
              data: pageData(
                Array.from({ length: 40 }, (_, i) => event(i + 1)),
                100,
                false,
              ),
            });
          if (holdOlder) held = deliver;
          else deliver();
        }
        if (
          frame.type === "valuation.watch" ||
          (frame.type === "request" && frame.method === "valuation.query")
        ) {
          const params = frame.params;
          const data =
            params.target.kind === "catalog"
              ? floorReport(params, ["model"], ["back"], ["symbol"])
              : params.target.kind === "selection"
                ? {
                    target: params.target,
                    currency_id: params.currency_id,
                    evaluated_at: new Date().toISOString(),
                    stale: false,
                    results: [bestBidResult()],
                  }
                : giftReport(params, {
                    strategy: "gift_floor",
                    currency_id: params.currency_id,
                    evaluated_at: new Date().toISOString(),
                    stale: false,
                    gift: {
                      id: "gift-1",
                      number: params.target.number || 1,
                      collection_id: params.target.collection_id,
                      traits: params.target.traits,
                    },
                    final_mark: { value: "10" },
                    collection_floor: { value: "8", count: 6 },
                    model_floor: { value: "10", count: 3 },
                    backdrop_floor: { value: "9", count: 4 },
                    model_backdrop_floor: { value: "10", count: 2 },
                    additive_estimate: { value: "10" },
                    model_multiplier: { value: "1.25" },
                    backdrop_multiplier: { value: "1.125" },
                    basis: "pair_capped",
                  });
          if (
            params.target.kind !== "catalog" &&
            params.target.kind !== "selection"
          )
            data.results.push(bestBidResult());
          send(
            socket,
            frame.type === "valuation.watch"
              ? { type: "valuation.snapshot", id: frame.id, data }
              : { type: "result", method: frame.method, id: frame.id, data },
          );
        }
      });
    });
    await page.goto(server.resolvedUrls.local[0] + "feed");
    await page.waitForFunction(
      () =>
        document
          .querySelector('[aria-label="Feed events"]')
          ?.getAttribute("data-order-count") === "60",
    );
    assert.equal(
      await page
        .locator(".activity-timeline")
        .evaluate(
          (element) =>
            getComputedStyle(element).gridTemplateColumns.split(" ").length,
        ),
      1,
      "Feed uses a single timeline column even on desktop",
    );
    assert.ok(
      await page
        .locator(".activity-row-title")
        .first()
        .evaluate((title) => {
          const text = title.querySelector(".activity-title-text");
          const original = text.textContent;
          text.textContent =
            "Resistance Dog with an Extraordinarily Long Collection Name";
          const number = title.querySelector(".activity-number");
          const fits =
            number &&
            number.getBoundingClientRect().right <=
              title.getBoundingClientRect().right + 1;
          text.textContent = original;
          return fits;
        }),
      "A long collection heading leaves room for its gift number",
    );
    if (viewport.width >= 960) {
      const width = await page
        .locator(".activity-timeline")
        .evaluate((list) => list.getBoundingClientRect().width);
      assert.ok(width <= 760, "Desktop prices stay close to their gifts");
    }
    assert.equal(watches.at(-1).params.filters.significant_only, true);
    assert.equal(requests.length, 0, "Watch directly initializes the feed");
    assert.equal(
      watches.length,
      1,
      "Catalog previews do not restart feed queries",
    );
    assert.ok((await page.locator(".activity-discount").count()) > 0);
    assert.equal(
      await page.locator(".trait-controls").count(),
      0,
      "Unqueryable shared attribute aliases are not offered for All collections",
    );
    assert.equal(
      await page.locator('.app-navigation [aria-current="page"]').textContent(),
      "Feed",
    );
    await page
      .locator(".activity-row-trigger[aria-haspopup=dialog]")
      .first()
      .click();
    await page.getByRole("dialog").waitFor();
    await page
      .getByRole("link", { name: "View model asks", exact: true })
      .waitFor();
    await page
      .getByRole("link", { name: "View symbol asks", exact: true })
      .waitFor();
    await page
      .getByRole("link", { name: "View model bids", exact: true })
      .waitFor();
    assert.equal(
      await page
        .locator(".detail-pricing")
        .getByText("Gift details changed.", { exact: false })
        .count(),
      0,
    );
    await page.emulateMedia({ reducedMotion: "no-preference" });
    await page.locator("dialog .model-animation.ready").waitFor();
    await page.screenshot({
      path: join(output, `feed-details-${viewport.width}.png`),
      fullPage: false,
    });
    assert.match(
      await page.locator(".activity-detail-event").textContent(),
      /Event estimate/,
    );
    await page.keyboard.press("Escape");
    await page.getByRole("dialog").waitFor({ state: "hidden" });
    await page.emulateMedia({ reducedMotion: "reduce" });
    await page.screenshot({
      path: join(output, `feed-${viewport.width}.png`),
      fullPage: false,
    });
    // Programmatic/anchor scrolls and scrolling inside an open preview must not load older rows.
    await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
    await page.evaluate(
      () =>
        new Promise((resolve) =>
          requestAnimationFrame(() => requestAnimationFrame(resolve)),
        ),
    );
    assert.equal(
      requests.length,
      0,
      "Programmatic scrolling is not a paging gesture",
    );
    await page
      .locator(".activity-row-trigger[aria-haspopup=dialog]")
      .last()
      .click();
    await page.getByRole("dialog").waitFor();
    await page
      .getByRole("dialog")
      .evaluate((dialog) =>
        dialog.dispatchEvent(
          new WheelEvent("wheel", { bubbles: true, deltaY: 600 }),
        ),
      );
    await page.evaluate(
      () =>
        new Promise((resolve) =>
          requestAnimationFrame(() => requestAnimationFrame(resolve)),
        ),
    );
    assert.equal(
      requests.length,
      0,
      "Preview scrolling cannot page the background feed",
    );
    await page.keyboard.press("Escape");
    await page.getByRole("dialog").waitFor({ state: "hidden" });
    // One downward scroll starts one older read; staying at the bottom must not drain history.
    holdOlder = true;
    await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
    await page.mouse.wheel(0, 1000);
    await page.waitForFunction(() =>
      document.querySelector(".scroll-loader")?.textContent.includes("Loading"),
    );
    assert.equal(requests.length, 1);
    const anchor = await page.evaluate(() => {
      const card = [...document.querySelectorAll(".activity-row")].find(
        (card) => {
          const r = card.getBoundingClientRect();
          return r.top >= 0 && r.bottom < innerHeight - 80;
        },
      );
      return {
        id: card.querySelector("button.activity-row-trigger").dataset
          .activityId,
        top: card.getBoundingClientRect().top,
      };
    });
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData([event(101, "sold")], 101),
    });
    await page
      .getByRole("button", { name: "1 new update", exact: true })
      .waitFor();
    assert.equal(
      await page.locator(".activity-timeline").getAttribute("data-order-count"),
      "60",
    );
    const shifted = await page
      .locator(`[data-activity-id="${anchor.id}"]`)
      .evaluate((button) => button.closest("li").getBoundingClientRect().top);
    assert.ok(
      Math.abs(shifted - anchor.top) <= 1,
      "Live arrivals preserve the visible scroll anchor",
    );
    held();
    holdOlder = false;
    await page.waitForFunction(
      () =>
        document
          .querySelector('[aria-label="Feed events"]')
          ?.getAttribute("data-order-count") === "100",
    );
    assert.equal(requests[0].params.before, cursor(41));
    // Empty progress checkpoints, then transport loss: resume from checkpoint, retaining older pages.
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData([], 150),
    });
    await page.waitForTimeout(100);
    live.socket.close();
    await page.waitForFunction(
      () =>
        document
          .querySelector('[aria-label="Feed events"]')
          ?.getAttribute("data-order-count") === "100",
    );
    for (let i = 0; i < 100 && watches.length < 2; i++)
      await page.waitForTimeout(100);
    assert.ok(watches.length >= 2, "Reconnected watch starts");
    assert.equal(watches.at(-1).params.after, cursor(150));
    assert.equal(requests.length, 1);
    await page
      .getByRole("button", { name: "1 new update", exact: true })
      .click();
    await page.waitForFunction(
      () =>
        document
          .querySelector(".activity-timeline")
          ?.getAttribute("data-order-count") === "101" && scrollY === 0,
    );
    await page.getByRole("button", { name: "Sales", exact: true }).click();
    await page.getByRole("link", { name: "Market history" }).waitFor();
    await page.waitForFunction(
      () =>
        document
          .querySelector('[aria-label="Feed events"]')
          ?.getAttribute("data-order-count") === "60",
    );
    assert.deepEqual(watches.at(-1).params.filters.kinds, ["sold"]);
    assert.equal(watches.at(-1).params.after, null);
    const active = live;
    send(active.socket, {
      type: "error",
      id: active.id,
      error: { code: "restart_read", message: "Expired" },
    });
    for (let i = 0; i < 100 && watches.length < 4; i++)
      await page.waitForTimeout(100);
    assert.ok(watches.length >= 4, "Expired watch starts fresh");
    assert.equal(watches.at(-1).params.after, null);
    assert.match(
      await page.locator(".activity-notice").textContent(),
      /history changed/,
    );
    const draftStart = watches.length;
    const appliedUrl = page.url();
    await page.getByRole("button", { name: "Filters", exact: true }).click();
    await page
      .getByRole("button", { name: collection.name, exact: true })
      .click();
    await page.getByRole("button", { name: "Model", exact: true }).click();
    await page.getByRole("button", { name: "Dogfather", exact: true }).click();
    await page
      .getByRole("button", {
        name: "Extraordinarily Bright Midnight Constellation",
        exact: true,
      })
      .click();
    await page.getByRole("button", { name: "MRKT", exact: true }).click();
    assert.equal(watches.length, draftStart);
    assert.equal(page.url(), appliedUrl);
    await page.getByRole("button", { name: "Apply", exact: true }).click();
    await page.waitForFunction(() => location.search.includes("c%3Dgift"));
    await page.getByText("2 models", { exact: true }).waitFor();
    assert.equal(watches.length, draftStart + 1, "Apply starts one watch");
    assert.deepEqual(watches.at(-1).params.filters.collections, ["gift"]);
    assert.deepEqual(watches.at(-1).params.filters.models, [
      "long-model",
      "model",
    ]);
    assert.deepEqual(watches.at(-1).params.filters.venues, ["venue"]);
    const applied = page.url();
    await page.getByRole("button", { name: /^Filters/ }).click();
    await page
      .getByRole("button", { name: "All collections", exact: true })
      .click();
    await page.getByRole("button", { name: "Cancel", exact: true }).click();
    await page.getByText("2 models", { exact: true }).waitFor();
    assert.equal(watches.length, draftStart + 1);
    assert.equal(page.url(), applied);
    await page.getByRole("button", { name: /^Filters/ }).click();
    await page
      .getByRole("button", { name: "All collections", exact: true })
      .click();
    await page.getByRole("button", { name: "Apply", exact: true }).click();
    await page.waitForFunction(() => !location.search.includes("c%3Dgift"));
    assert.deepEqual(watches.at(-1).params.filters.models, []);
    const cellsFit = await page
      .locator(".activity-meta")
      .evaluateAll((nodes) =>
        nodes.every((node) => node.scrollWidth <= node.clientWidth + 1),
      );
    assert.ok(cellsFit, "Event labels and discounts fit compact rows");
    const dealsTab = page.getByRole("button", { name: "Deals", exact: true });
    const best = page.getByRole("button", { name: "Best deals", exact: true });
    const newest = page.getByRole("button", { name: "Newest", exact: true });
    assert.equal(await best.count(), 0);
    await dealsTab.click();
    await page.waitForURL(/deals=best/);
    await page.getByText("30% below estimate", { exact: true }).waitFor();
    const firstDeal = page.locator(".activity-row-trigger").first();
    assert.match(await firstDeal.textContent(), /#201/);
    assert.ok(
      await page.evaluate(
        () => document.documentElement.scrollWidth <= innerWidth,
      ),
    );
    assert.ok(
      await page.locator(".activity-tab-bar .segments").evaluateAll((groups) =>
        groups.every((group) => {
          const bounds = group.getBoundingClientRect();
          return [...group.querySelectorAll("button")].every((button) => {
            const rect = button.getBoundingClientRect();
            return (
              rect.left >= bounds.left - 1 &&
              rect.right <= bounds.right + 1 &&
              button.scrollWidth <= button.clientWidth + 1
            );
          });
        }),
      ),
      "All Feed tabs and deal sort buttons remain visible",
    );
    await page.screenshot({
      path: join(output, `feed-deals-${viewport.width}.png`),
    });
    const dealsWatchCount = watches.length;
    assert.equal(watches.at(-1).params.filters.below_estimate, true);
    assert.deepEqual(watches.at(-1).params.filters.venues, ["venue"]);
    assert.equal(await dealsTab.getAttribute("aria-pressed"), "true");
    assert.equal(await best.getAttribute("aria-pressed"), "true");
    await newest.click();
    await page.waitForURL(/deals=newest/);
    assert.match(await firstDeal.textContent(), /#202/);
    assert.equal(await newest.getAttribute("aria-pressed"), "true");
    assert.equal(
      watches.length,
      dealsWatchCount,
      "Sorts reuse the same Feed watch",
    );
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData([deal(201, "7", "30", 25)], 203),
    });
    await page
      .getByText("20% below estimate", { exact: true })
      .waitFor({ state: "hidden" });
    assert.match(await firstDeal.textContent(), /#201/);
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData([], 204),
    });
    await page.getByText("No recent active asks below estimate").waitFor();
    await page.getByRole("button", { name: "Listings", exact: true }).click();
    await page.locator(".activity-row").first().waitFor();
    const instance = await page.evaluate(() => window.instance);
    const last = live.id;
    await page.getByRole("link", { name: "Market", exact: true }).click();
    assert.equal(await page.evaluate(() => window.instance), instance);
    assert.ok(
      cancelled.includes(last),
      "Leaving feed releases its subscription",
    );
    await page.getByRole("link", { name: "Feed", exact: true }).click();
    await page.locator(".activity-row").first().waitFor();
    assert.equal(
      watches.at(-1).params.after,
      cursor(100),
      "Returning resumes cached navigation",
    );
    assert.deepEqual(errors, []);
    assert.ok(
      await page.evaluate(
        () => document.documentElement.scrollWidth <= innerWidth,
      ),
      "No horizontal overflow",
    );
    if (viewport.width === 320) {
      const params = new URLSearchParams({
        f: "c=gift|m=@name:Dogfather",
        currency: "GRAM",
      });
      await page.goto(server.resolvedUrls.local[0] + "feed?" + params);
      await page.locator(".activity-row").first().waitFor();
      assert.deepEqual(watches.at(-1).params.filters.models, ["model"]);
      const beforeDraft = watches.length;
      await page.getByRole("button", { name: /^Filters/ }).click();
      await page
        .getByRole("button", { name: "All collections", exact: true })
        .click();
      await page.getByRole("button", { name: "Cancel", exact: true }).click();
      assert.equal(
        watches.length,
        beforeDraft,
        "Editing the collection keeps an applied alias resolved",
      );
      assert.deepEqual(watches.at(-1).params.filters.models, ["model"]);
    }
    await page.goto(server.resolvedUrls.local[0] + "feed?events=listed,sold");
    await page.getByText("Events · Listed, Sold", { exact: true }).waitFor();
    await page.locator(".activity-row").first().waitFor();
    const beforeInvalidLink = watches.length;
    await page.goto(server.resolvedUrls.local[0] + "feed?events=unknown");
    await page
      .getByRole("alert")
      .filter({ hasText: "Unknown event type" })
      .waitFor();
    assert.equal(
      watches.length,
      beforeInvalidLink,
      "Invalid links do not silently watch the entire market",
    );
    assert.ok(page.url().includes("events=unknown"));
    await page
      .getByRole("button", { name: "Clear filters", exact: true })
      .click();
    await page.locator(".activity-row").first().waitFor();
    assert.equal(watches.length, beforeInvalidLink + 1);
    const observed = new Date().toISOString();
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData(
        [501, 502, 503].map((id) => ({
          ...event(id, "repriced"),
          observed_at: observed,
        })),
        503,
      ),
    });
    const burst = page.getByRole("button", { name: /3 prices cut/ });
    await burst.waitFor();
    assert.equal(await burst.getAttribute("aria-expanded"), "false");
    await burst.click();
    assert.equal(await burst.getAttribute("aria-expanded"), "true");
    assert.equal(await page.locator(".activity-nested").count(), 3);
    await burst.click();
    assert.equal(await page.locator(".activity-nested").count(), 0);
    assert.deepEqual(errors, []);
    await page.close();
  }
  console.log(
    "Feed mobile/desktop: timeline, details, filters, queued updates, live paging, reconnect, reset and navigation passed.",
  );
} finally {
  await browser?.close();
  await server.close();
  await rm(cacheDir, { recursive: true, force: true });
}
