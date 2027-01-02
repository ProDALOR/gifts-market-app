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
  {
    kind: "backdrop",
    id: "pale",
    name: "Ivory",
    palette: { center: "#fff9ea", edge: "#eee1c7", pattern: "#8a714b" },
  },
  {
    kind: "backdrop",
    id: "night",
    name: "Midnight",
    palette: { center: "#495363", edge: "#222932", pattern: "#9caab8" },
  },
];
const patterns = [
  {
    kind: "pattern",
    id: "symbol",
    name: "Sun",
    media: { thumbnail_url: "/media/patterns/symbol/thumbnail" },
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
            backdrop: n === 99 ? "pale" : n === 98 ? "night" : "back",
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
const compared = (n, kind, price, percent, minutes) => {
  const row = event(n, kind);
  row.order.price = price;
  row.observed_at = new Date(Date.now() - minutes * 60_000).toISOString();
  if (kind === "sold") row.order.executed_at = row.observed_at;
  row.valuation.discount_percent = percent;
  return row;
};
const interestingEvents = () => [
  {
    ...compared(201, "repriced", "12345678.1234", "30", 25),
    previous_price: "17500000.5",
  },
  compared(202, "bid_placed", "10.8", "-8", 8),
  compared(203, "sold", "10.5", "-5", 2),
];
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
      colorScheme: viewport.width === 320 ? "dark" : "light",
    });
    const patternPng = Buffer.from(
      await page.evaluate(() => {
        const canvas = document.createElement("canvas");
        canvas.width = canvas.height = 16;
        const context = canvas.getContext("2d");
        context.fillRect(2, 2, 12, 12);
        return canvas.toDataURL("image/png").split(",")[1];
      }),
      "base64",
    );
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
      cancelled = [],
      collectionReads = [];
    const sockets = [];
    let live,
      holdOlder = false,
      held,
      holdWatch = false,
      heldWatch,
      holdHighlights;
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
            collections: [
              {
                ...collection,
                id: "brick",
                name: "Artisan Brick",
                slug: "ArtisanBrick",
              },
              collection,
            ],
            backdrops: backdrops.map((row) => ({
              ...row,
              aliases: [{ namespace: "name", id: row.name }],
            })),
            patterns: patterns.map((row) => ({
              ...row,
              aliases: [{ namespace: "name", id: row.name }],
            })),
            currencies: [{ id: "GRAM", name: "GRAM", decimals: 9 }],
            venues: [{ id: "venue", name: "MRKT" }],
            books: [
              {
                collection_id: "brick",
                venue_id: "venue",
                currency_id: "GRAM",
              },
              { collection_id: "gift", venue_id: "venue", currency_id: "GRAM" },
            ],
          },
        }),
    );
    await page.route(
      (url) => url.pathname.startsWith("/collections/"),
      (r) => {
        collectionReads.push(r.request().url());
        return r.fulfill({
          headers: { etag: '"details"' },
          json: { collection, models, backdrops, patterns },
        });
      },
    );
    await page.route(
      (url) => url.pathname.startsWith("/media/"),
      (route) => {
        const { pathname } = new URL(route.request().url());
        if (pathname === "/media/patterns/symbol/thumbnail")
          return route.fulfill({ contentType: "image/png", body: patternPng });
        return route.fulfill(
          pathname.includes("/animation")
            ? { contentType: "application/x-tgsticker", body: tgs }
            : { contentType: "image/svg+xml", body: svg },
        );
      },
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
            documentation: { url: "/guide", revision: "r1" },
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
            documentation: { url: "/guide", revision: "r1" },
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
          const snapshot = {
            type: "feed.snapshot",
            id: frame.id,
            data: frame.params.filters.interesting_only
              ? pageData(
                  interestingEvents().filter(
                    (event) =>
                      !frame.params.filters.kinds.length ||
                      frame.params.filters.kinds.includes(event.kind),
                  ),
                  203,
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
          };
          if (holdWatch) {
            holdWatch = false;
            heldWatch = () =>
              send(socket, { ...snapshot, data: pageData([event(500)], 500) });
          } else if (holdHighlights && frame.params.filters.interesting_only) {
            holdHighlights(() => send(socket, snapshot));
            holdHighlights = undefined;
          } else send(socket, snapshot);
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
    const grid = page.locator(".activity-grid");
    await page
      .locator('.activity-filter-toolbar [role="status"]')
      .getByText("Live", { exact: true })
      .waitFor({ state: "attached" });
    const checkColumns = (count) =>
      page.waitForFunction(
        (expected) =>
          getComputedStyle(
            document.querySelector(".activity-grid"),
          ).gridTemplateColumns.split(" ").length === expected,
        count,
      );
    const expectedColumns = viewport.width >= 960 ? 5 : 2;
    await checkColumns(expectedColumns);
    if (viewport.width >= 960) {
      await page.setViewportSize({ ...viewport, width: 600 });
      await checkColumns(3);
      await page.setViewportSize({ ...viewport, width: 768 });
      await checkColumns(4);
      await page.setViewportSize({ ...viewport, width: 980 });
      await checkColumns(3);
      await page.setViewportSize({ ...viewport, width: 1200 });
      await checkColumns(4);
      await page.setViewportSize(viewport);
      await checkColumns(5);
    }
    const firstCard = grid.locator(".activity-card").first();
    const listView = page.getByRole("button", {
      name: "List view",
      exact: true,
    });
    const gridView = page.getByRole("button", {
      name: "Grid view",
      exact: true,
    });
    const resetFilters = page.getByRole("button", {
      name: "Reset feed filters",
    });
    assert.equal(await resetFilters.count(), 0);
    await page.locator(".activity-tabs .active .live i").waitFor();
    assert.equal(await page.locator(".activity-tabs .live").count(), 1);
    if (viewport.width >= 960) {
      const countBeforeLayout = watches.length;
      await listView.click();
      await checkColumns(1);
      assert.equal(await listView.getAttribute("aria-pressed"), "true");
      for (const width of [960, 1200, viewport.width]) {
        await page.setViewportSize({ ...viewport, width });
        await checkColumns(1);
        assert.ok(
          await firstCard.evaluate((card) => {
            const parts = [
              ".activity-thumbnail",
              ".activity-name",
              ".activity-meta",
              ".activity-price",
              ".venue-icon",
              ".card-identity",
            ].map((selector) =>
              card.querySelector(selector).getBoundingClientRect(),
            );
            return (
              card.scrollWidth <= card.clientWidth + 1 &&
              parts.every(
                (rect, i) =>
                  rect.width > 0 && (!i || rect.left >= parts[i - 1].right - 1),
              )
            );
          }),
          "List columns fit at " + width,
        );
      }
      await page.screenshot({
        path: join(output, "feed-list-" + viewport.width + ".png"),
      });
      await page.setViewportSize({ width: 390, height: 844 });
      await checkColumns(2);
      assert.equal(await listView.isVisible(), false);
      await page.setViewportSize(viewport);
      await checkColumns(1);
      await gridView.click();
      await checkColumns(expectedColumns);
      assert.equal(
        watches.length,
        countBeforeLayout,
        "Layout preserves the live subscription",
      );
    } else assert.equal(await listView.isVisible(), false);
    assert.ok(
      await firstCard.evaluate((card) => {
        const title = card.querySelector(".activity-title");
        const original = title.textContent;
        title.textContent =
          "Resistance Dog with an Extraordinarily Long Collection Name";
        const titleBounds = title.getBoundingClientRect();
        const number = card.querySelector(".serial").getBoundingClientRect();
        const preview = card
          .querySelector(".card-preview")
          .getBoundingClientRect();
        const fits =
          title.scrollWidth > title.clientWidth &&
          titleBounds.top >= number.bottom &&
          titleBounds.left >= preview.left &&
          titleBounds.right <= preview.right &&
          number.top >= preview.top &&
          number.right <= preview.right;
        title.textContent = original;
        return fits;
      }),
      "A long title stays within the Market preview without widening the card",
    );
    for (const field of [
      ".activity-kind",
      ".venue-icon .venue-logo",
      "time",
      ".activity-current .quote-amount",
    ]) {
      assert.ok(
        await firstCard.locator(field).isVisible(),
        field + " stays visible on the card",
      );
    }
    assert.equal(
      await firstCard.locator(".venue-icon").getAttribute("title"),
      "MRKT",
    );
    await firstCard.locator(".gift-backdrop").waitFor();
    await firstCard.locator(".gift-model-image").waitFor();
    assert.equal(
      await firstCard.locator(".activity-title").textContent(),
      "Dogfather",
    );
    assert.equal(
      await firstCard.locator(".activity-collection").textContent(),
      "Resistance Dog",
    );
    assert.ok(
      await firstCard.evaluate((card) => {
        const canvas = getComputedStyle(card.querySelector(".gift-backdrop"));
        const title = card
          .querySelector(".activity-title")
          .getBoundingClientRect();
        const model = card
          .querySelector(".gift-model-image")
          .getBoundingClientRect();
        return (
          canvas.opacity === "1" &&
          canvas.maskImage === "none" &&
          title.top >= model.bottom
        );
      }),
      "The decorated preview keeps the artwork clear of the title",
    );
    for (const backdrop of ["Ivory", "Midnight"]) {
      const card = grid.locator(".activity-card").filter({
        has: page.locator(`.gift-preview[aria-label*="${backdrop} backdrop"]`),
      });
      await card.locator(".gift-model-image").waitFor();
      if (backdrop === "Ivory") {
        const model = card.locator(".activity-title");
        assert.equal(
          await model.getAttribute("title"),
          "Extraordinarily Bright Midnight Constellation",
        );
        assert.ok(
          await model.evaluate(
            (label) => label.scrollWidth > label.clientWidth,
          ),
          "Long model names stay on one line without widening the card",
        );
      }
      assert.ok(
        await card.evaluate((card) => {
          const bounds = (selector) =>
            card.querySelector(selector).getBoundingClientRect();
          const preview = bounds(".card-preview");
          const copy = bounds(".card-copy");
          const badge = bounds(".activity-discount");
          const time = bounds(".card-identity time");
          const number = bounds(".serial");
          const price = bounds(".activity-current");
          return (
            time.top >= number.bottom &&
            time.left === number.left &&
            time.bottom <= copy.top &&
            copy.top >= bounds(".gift-model-image").bottom &&
            copy.bottom <= preview.bottom &&
            badge.left >= bounds(".activity-kind").right &&
            badge.bottom <= bounds(".activity-title").top &&
            badge.right <= preview.right &&
            Math.abs(price.left + price.right - preview.left - preview.right) <
              2
          );
        }),
        "Market-style timestamps and centered prices keep event labels clear of the gift",
      );
    }
    await page.waitForFunction(() => {
      const frame = document.querySelector(
        '.activity-grid .gift-preview[aria-label*="Midnight backdrop"] canvas',
      );
      if (!frame || frame.width <= 1) return false;
      const { data } = frame
        .getContext("2d")
        .getImageData(0, 0, frame.width, frame.height);
      // The backdrop peaks at blue 99. The lighter symbol pushes painted pixels above it.
      for (let blue = 2; blue < data.length; blue += 4)
        if (data[blue] > 100) return true;
      return false;
    });
    assert.equal(watches.at(-1).params.filters.interesting_only, false);
    assert.equal(
      await firstCard.evaluate((card) =>
        Math.round(card.getBoundingClientRect().height),
      ),
      viewport.width < 960 ? 170 : 184,
      "Cards keep a fixed row height for virtual scrolling",
    );
    assert.equal(requests.length, 0, "Watch directly initializes the feed");
    assert.equal(
      watches.length,
      1,
      "Catalog previews do not restart feed queries",
    );
    assert.ok((await page.locator(".activity-discount").count()) > 0);
    const allCollections = page.getByRole("button", {
      name: "All collections",
      exact: true,
    });
    const modelPicker = page.getByRole("button", {
      name: "Model",
      exact: true,
    });
    const apply = page.getByRole("button", { name: "Apply", exact: true });
    const cancel = page.getByRole("button", { name: "Cancel", exact: true });
    assert.equal(await allCollections.getAttribute("aria-pressed"), "true");
    if (viewport.width < 960) {
      assert.ok(
        await page.evaluate(() => {
          const bounds = (selector) =>
            document.querySelector(selector).getBoundingClientRect();
          const all = bounds(".collection-all");
          const rail = bounds(".collection-rail");
          const grid = bounds(".activity-grid");
          return (
            all.top === rail.top &&
            all.right < rail.left &&
            grid.top - bounds(".sidebar-heading").bottom <= 220
          );
        }),
        "The collection reset shares the rail and Feed uses only four filter rows",
      );
      const search = page.getByRole("button", { name: "Search collections" });
      await search.click();
      const query = page.getByRole("searchbox", { name: "Filter collections" });
      await query.fill("Resistance");
      assert.ok(await allCollections.isHidden());
      assert.ok(
        await page
          .getByRole("button", { name: collection.name, exact: true })
          .isVisible(),
      );
      await query.press("Escape");
      assert.ok(await allCollections.isVisible());
    }
    assert.ok(await modelPicker.isDisabled());
    for (const name of ["Backdrop", "Symbol"])
      assert.ok(
        await page.getByRole("button", { name, exact: true }).isEnabled(),
      );
    assert.equal(
      await page.getByRole("heading", { name: "Feed", exact: true }).count(),
      0,
    );
    assert.equal(await apply.count(), 0);
    assert.equal(await cancel.count(), 0);
    assert.equal(
      await page.locator('.app-navigation [aria-current="page"]').textContent(),
      "Feed",
    );
    await page
      .locator(".activity-card-trigger[aria-haspopup=dialog]")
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
      .locator(".activity-card-trigger[aria-haspopup=dialog]")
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
      const card = [...document.querySelectorAll(".activity-card")].find(
        (card) => {
          const r = card.getBoundingClientRect();
          return r.top >= 0 && r.bottom < innerHeight - 80;
        },
      );
      return {
        id: card.querySelector("button.activity-card-trigger").dataset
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
      await page.locator(".activity-grid").getAttribute("data-order-count"),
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
    assert.ok(
      (await grid.locator(".activity-card").count()) <= 55,
      "Loading another page keeps the mounted Feed cards bounded",
    );
    assert.equal(
      await grid.locator(".model-animation").count(),
      0,
      "Scrolling uses still artwork in the Feed grid",
    );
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
    await page.waitForFunction(() => {
      const grid = document.querySelector(".activity-grid");
      const top = grid?.getBoundingClientRect().top;
      return grid?.dataset.orderCount === "101" && top >= 0 && top <= 24;
    });
    assert.equal(
      await page.getByRole("button", { name: "1 new update" }).count(),
      0,
    );
    assert.equal(
      await grid
        .locator(".activity-card-trigger")
        .first()
        .getAttribute("data-activity-id"),
      cursor(101),
    );
    const head = page.locator("#feed-activity");
    const headTop = (await head.boundingBox()).y;
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData([event(102)], 151),
    });
    await grid.locator(`[data-activity-id="${cursor(102)}"]`).waitFor();
    assert.ok(
      Math.abs((await head.boundingBox()).y - headTop) <= 1,
      "New events appear in place at the first Feed row",
    );
    await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
    await page.waitForFunction(() => new Promise(requestAnimationFrame));
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData([event(103)], 152),
    });
    await page
      .getByRole("button", { name: "1 new update", exact: true })
      .waitFor();
    await head.evaluate((node) => node.scrollIntoView({ behavior: "instant" }));
    await grid.locator(`[data-activity-id="${cursor(103)}"]`).waitFor();
    assert.equal(
      await page.getByRole("button", { name: "1 new update" }).count(),
      0,
    );
    await page.getByRole("button", { name: "Sales", exact: true }).click();
    await page.waitForFunction(
      () =>
        document
          .querySelector('[aria-label="Feed events"]')
          ?.getAttribute("data-order-count") === "60",
    );
    assert.equal(
      await page.getByRole("link", { name: "Market history" }).count(),
      0,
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
    const filterWatchStart = watches.length;
    const filterPageStart = requests.length;
    const collectionTile = page.getByRole("button", {
      name: collection.name,
      exact: true,
    });
    const previousWatch = live.id;
    holdWatch = true;
    await collectionTile.click();
    await page.waitForFunction(() => location.search.includes("c%3Dgift"));
    await page.locator('.activity-grid[aria-busy="true"]').waitFor();
    assert.equal(await page.locator(".activity-card").count(), 0);
    assert.equal(watches.length, filterWatchStart + 1);
    assert.ok(cancelled.includes(previousWatch));
    assert.deepEqual(watches.at(-1).params.filters.collections, ["gift"]);
    assert.equal(await allCollections.getAttribute("aria-pressed"), "false");
    if (viewport.width < 960) {
      await page.waitForFunction(() => {
        const tile = document.querySelector(
          '.collection-tile[aria-pressed="true"]',
        );
        const list = tile.closest(".collection-list").getBoundingClientRect();
        const selected = tile.getBoundingClientRect();
        return (
          selected.left >= list.left - 1 && selected.right <= list.right + 1
        );
      });
    }
    const collectionWatch = live.id;
    await collectionTile.click();
    await modelPicker.click();
    const dogfather = page.getByRole("button", {
      name: "Dogfather",
      exact: true,
    });
    await dogfather.waitFor();
    assert.equal(
      watches.length,
      filterWatchStart + 1,
      "Opening a picker and reselecting a collection reuse the watch",
    );
    const traitCatalogReads = collectionReads.length;
    await dogfather.click();
    await page.waitForFunction(() => location.search.includes("m%3Dmodel"));
    assert.equal(await dogfather.getAttribute("aria-pressed"), "true");
    assert.equal(watches.length, filterWatchStart + 2);
    assert.ok(cancelled.includes(collectionWatch));
    assert.deepEqual(watches.at(-1).params.filters.models, ["model"]);
    heldWatch();
    await page.locator('.activity-grid[data-order-count="60"]').waitFor();
    assert.equal(
      await page.locator(`[data-activity-id="${cursor(500)}"]`).count(),
      0,
      "An old snapshot cannot replace the current selection",
    );
    await page
      .getByRole("button", {
        name: "Extraordinarily Bright Midnight Constellation",
        exact: true,
      })
      .click();
    await page.waitForFunction(() => location.search.includes("long-model"));
    assert.equal(await modelPicker.textContent(), "Model2");
    assert.equal(watches.length, filterWatchStart + 3);
    assert.deepEqual(watches.at(-1).params.filters.models, [
      "long-model",
      "model",
    ]);
    await page.getByRole("button", { name: "Backdrop", exact: true }).click();
    await page.getByRole("button", { name: "Carmine", exact: true }).click();
    await page.waitForFunction(() => location.search.includes("b%3Dback"));
    assert.equal(watches.length, filterWatchStart + 4);
    assert.deepEqual(watches.at(-1).params.filters.backdrops, ["back"]);
    await page.getByRole("button", { name: "Symbol", exact: true }).click();
    await page.getByRole("button", { name: "Sun", exact: true }).click();
    await page.waitForFunction(() => location.search.includes("s%3Dsymbol"));
    assert.equal(watches.length, filterWatchStart + 5);
    assert.deepEqual(watches.at(-1).params.filters.patterns, ["symbol"]);
    const venue = page.getByRole("button", { name: "MRKT", exact: true });
    await venue.click();
    assert.equal(await venue.getAttribute("aria-pressed"), "true");
    assert.equal(watches.length, filterWatchStart + 6);
    assert.deepEqual(watches.at(-1).params.filters.venues, ["venue"]);
    await venue.click();
    assert.equal(
      watches.length,
      filterWatchStart + 6,
      "Reselecting a venue reuses the watch",
    );
    assert.equal(
      collectionReads.length,
      traitCatalogReads,
      "Traits and venues reuse the selected collection catalog",
    );
    await allCollections.click();
    await page.waitForFunction(() => !location.search.includes("c%3Dgift"));
    assert.ok(await modelPicker.isDisabled());
    assert.equal(watches.length, filterWatchStart + 7);
    assert.deepEqual(watches.at(-1).params.filters.models, []);
    assert.deepEqual(watches.at(-1).params.filters.collections, []);
    assert.deepEqual(watches.at(-1).params.filters.backdrops, [
      "@name:Carmine",
    ]);
    assert.deepEqual(watches.at(-1).params.filters.patterns, ["@name:Sun"]);
    assert.equal(
      requests.length,
      filterPageStart,
      "New watches seed the results without a separate page read",
    );
    assert.equal(await apply.count(), 0);
    assert.equal(await cancel.count(), 0);
    await page
      .getByRole("button", { name: "Reset traits", exact: true })
      .click();
    await page.getByRole("button", { name: "Backdrop", exact: true }).click();
    await page.getByRole("button", { name: "Carmine", exact: true }).click();
    await page.waitForURL(/Carmine/);
    assert.deepEqual(watches.at(-1).params.filters.backdrops, [
      "@name:Carmine",
    ]);
    assert.deepEqual(watches.at(-1).params.filters.collections, []);
    await page.getByRole("button", { name: "Symbol", exact: true }).click();
    await page.getByRole("button", { name: "Sun", exact: true }).click();
    await page.waitForURL(/Sun/);
    assert.deepEqual(watches.at(-1).params.filters.patterns, ["@name:Sun"]);
    const beforeScope = watches.length;
    await collectionTile.click();
    await page.waitForURL(/c%3Dgift/);
    assert.equal(watches.length, beforeScope + 1);
    assert.deepEqual(watches.at(-1).params.filters.collections, ["gift"]);
    assert.deepEqual(watches.at(-1).params.filters.backdrops, [
      "@name:Carmine",
    ]);
    assert.deepEqual(watches.at(-1).params.filters.patterns, ["@name:Sun"]);
    await page
      .getByRole("button", { name: "Reset traits", exact: true })
      .click();
    await allCollections.click();
    const cellsFit = await page
      .locator(".activity-meta")
      .evaluateAll((nodes) =>
        nodes.every((node) => node.scrollWidth <= node.clientWidth + 1),
      );
    assert.ok(cellsFit, "Event labels and discounts fit compact rows");
    const interesting = page.getByRole("button", {
      name: "Highlights",
      exact: true,
    });

    const activityTypes = page.getByRole("group", { name: "Activity type" });
    const tab = (name) =>
      activityTypes.getByRole("button", { name, exact: true });
    assert.deepEqual(
      await activityTypes.getByRole("button").allTextContents(),
      ["All", "Asks", "Bids", "Sales"],
    );
    const beforeInteresting = watches.length;
    const beforePages = requests.length;
    const highlights = new Promise((resolve) => {
      holdHighlights = resolve;
    });
    await interesting.click();
    await page.getByText("Loading highlights", { exact: true }).waitFor();
    assert.equal(await interesting.getAttribute("aria-pressed"), "true");
    await grid.locator(".gift-card-loading").first().waitFor();
    const deliverHighlights = await highlights;
    deliverHighlights();
    const mark = (description) =>
      page.getByTitle(description + " at this event", { exact: true });
    await mark("5% above the estimate").waitFor();
    assert.equal(watches.length, beforeInteresting + 1);
    assert.deepEqual(watches.at(-1).params.filters.kinds, ["sold"]);
    assert.equal(watches.at(-1).params.filters.interesting_only, true);
    assert.deepEqual(watches.at(-1).params.filters.venues, ["venue"]);
    await tab("Bids").click();
    const bidMark = mark("8% above the ask floor");
    await bidMark.waitFor();
    const bidCard = grid.locator(".activity-card").filter({ has: bidMark });
    assert.equal(
      await bidCard.locator(".activity-title").textContent(),
      "Dogfather",
    );
    assert.equal(
      await bidCard.locator(".gift-backdrop").count(),
      0,
      "Bids without a resolved gift keep the neutral background",
    );
    assert.equal(watches.length, beforeInteresting + 2);
    assert.ok(watches.at(-1).params.filters.kinds.includes("bid_placed"));
    await tab("Asks").click();
    const listingMark = mark("30% below the estimate");
    await listingMark.waitFor();
    const listing = grid.locator(".activity-card").filter({ has: listingMark });
    assert.match(
      await listing.locator(".activity-kind").textContent(),
      /Price cut.*↓ 29.5%/,
    );
    assert.ok(
      await listing.evaluate((card) => {
        const bounds = (part) =>
          card.querySelector(part).getBoundingClientRect();
        return (
          bounds(".activity-title").top >= bounds(".serial").bottom &&
          bounds(".activity-discount").bottom <= bounds(".activity-title").top
        );
      }),
      "The discount stays above the title on repriced listings",
    );
    assert.equal(
      await listingMark.locator('[aria-hidden="true"]').textContent(),
      "−30% est.",
    );
    assert.match(
      await listing.locator(".activity-previous").textContent(),
      /17\.5M/,
    );
    assert.match(
      await listing.locator(".quote-amount").textContent(),
      /12\.35M/,
    );
    assert.equal(
      await listing.locator(".quote-amount").getAttribute("title"),
      "12\u00a0345\u00a0678.1234 GRAM",
    );
    assert.deepEqual(
      await listing.evaluate((value) =>
        [
          ...value.querySelectorAll(
            ".activity-previous, .quote-amount, .activity-discount",
          ),
        ]
          .filter((node) => node.scrollWidth > node.clientWidth + 1)
          .map((node) => [
            node.className,
            node.textContent,
            node.clientWidth,
            node.scrollWidth,
          ]),
      ),
      [],
      "Large old and new prices fit with their percentage",
    );
    assert.equal(watches.length, beforeInteresting + 3);
    await tab("All").click();
    await mark("8% above the ask floor").waitFor();
    await checkColumns(expectedColumns);
    assert.equal(watches.length, beforeInteresting + 4);
    assert.deepEqual(watches.at(-1).params.filters.kinds, []);
    assert.match(
      await page.locator(".activity-card-trigger").first().textContent(),
      /Sold/,
    );
    assert.equal(await interesting.getAttribute("aria-pressed"), "true");
    assert.equal(watches.length, beforeInteresting + 4);
    assert.equal(
      requests.length,
      beforePages,
      "Each Highlights view uses one watch without page requests",
    );
    assert.ok(
      await page
        .locator(".activity-tab-bar .segments:visible")
        .evaluateAll((groups) =>
          groups.every((group) => {
            const bounds = group.getBoundingClientRect();
            const buttons = [...group.querySelectorAll("button")];
            const firstWidth = buttons[0].getBoundingClientRect().width;
            return buttons.every((button) => {
              const rect = button.getBoundingClientRect();
              return (
                rect.left >= bounds.left - 1 &&
                rect.right <= bounds.right + 1 &&
                rect.height <= 36 &&
                Math.abs(rect.width - firstWidth) <= 1 &&
                button.scrollWidth <= button.clientWidth + 1
              );
            });
          }),
        ),
      "Feed tabs divide each row evenly without overflowing",
    );
    assert.ok(
      await page.locator(".activity-tab-bar").evaluate((bar) => {
        const results = bar.closest(".market-results").getBoundingClientRect();
        const [types, mode] = [...bar.children].map((child) =>
          child.getBoundingClientRect(),
        );
        return (
          Math.abs(types.left - results.left) <= 1 &&
          Math.abs(mode.right - results.right) <= 1 &&
          types.right < mode.left &&
          types.top === mode.top
        );
      }),
      "Activity types and mode share a row on mobile and desktop",
    );
    await page.screenshot({
      path: join(output, "feed-interesting-" + viewport.width + ".png"),
    });
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData([interestingEvents()[0]], 204),
    });
    await mark("8% above the ask floor").waitFor({ state: "hidden" });
    send(live.socket, {
      type: "feed.events",
      id: live.id,
      data: pageData([], 205),
    });
    await page.getByText("No highlights yet").waitFor();
    await page.getByRole("button", { name: "Show all activity" }).waitFor();
    await interesting.click();
    await page.locator(".activity-card").first().waitFor();
    assert.equal(await interesting.getAttribute("aria-pressed"), "false");
    await resetFilters.click();
    await resetFilters.waitFor({ state: "hidden" });
    await page.locator(".activity-card").first().waitFor();
    assert.deepEqual(watches.at(-1).params.filters.venues, []);
    assert.deepEqual(watches.at(-1).params.filters.kinds, []);
    assert.equal(watches.at(-1).params.filters.interesting_only, false);
    await tab("Asks").click();
    await page.locator(".activity-card").first().waitFor();
    const instance = await page.evaluate(() => window.instance);
    const last = live.id;
    await page.getByRole("link", { name: "Market", exact: true }).click();
    assert.equal(await page.evaluate(() => window.instance), instance);
    assert.ok(
      cancelled.includes(last),
      "Leaving feed releases its subscription",
    );
    await page.getByRole("link", { name: "Feed", exact: true }).click();
    await page.locator(".activity-card").first().waitFor();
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
      await page.locator(".activity-card").first().waitFor();
      assert.deepEqual(watches.at(-1).params.filters.models, ["model"]);
      const beforeSwitch = watches.length;
      const previousAliasWatch = live.id;
      await allCollections.click();
      await page.waitForFunction(() => !location.search.includes("c%3Dgift"));
      assert.equal(
        watches.length,
        beforeSwitch + 1,
        "Switching away from a bookmarked alias starts just one watch",
      );
      assert.ok(cancelled.includes(previousAliasWatch));
      assert.deepEqual(watches.at(-1).params.filters.models, []);
      await page.goto(
        server.resolvedUrls.local[0] +
          "feed?currency=GRAM&activity=interesting&events=sold",
      );
      await mark("5% above the estimate").waitFor();
      await page.reload();
      assert.equal(await interesting.getAttribute("aria-pressed"), "true");
      assert.equal(await tab("Sales").getAttribute("aria-pressed"), "true");
      assert.equal(watches.at(-1).params.after, null);
      await page.goto(
        server.resolvedUrls.local[0] +
          "feed?f=c%3Dgift%7Cm%3D%40name%3ADogfather&venue=venue&activity=interesting&events=sold",
      );
      await mark("5% above the estimate").waitFor();
      const telegram = page.getByRole("link", {
        name: "Open in Telegram",
        exact: true,
      });
      await telegram.waitFor();
      const link = new URL(await telegram.getAttribute("href"));
      assert.equal(link.origin, "https://t.me");
      const launch = link.searchParams.get("startapp");
      assert.equal(launch, "feed-sales__ci-gift__m-Dogfather__venue-venue");
      const root = new URL(server.resolvedUrls.local[0]);
      root.searchParams.set("tgWebAppStartParam", launch);
      await page.goto(root.href);
      await mark("5% above the estimate").waitFor();
      assert.equal(new URL(page.url()).pathname, "/feed");
      assert.equal(await tab("Sales").getAttribute("aria-pressed"), "true");
      assert.equal(await interesting.getAttribute("aria-pressed"), "true");
      assert.deepEqual(watches.at(-1).params.filters.models, ["model"]);
      assert.deepEqual(watches.at(-1).params.filters.venues, ["venue"]);
      assert.deepEqual(watches.at(-1).params.filters.kinds, ["sold"]);
      await page.goto(
        server.resolvedUrls.local[0] +
          "feed?events=listed,repriced,removed,updated",
      );
      assert.equal(await tab("Asks").getAttribute("aria-pressed"), "true");
      await page.locator(".activity-card").first().waitFor();
      assert.deepEqual(watches.at(-1).params.filters.kinds, [
        "listed",
        "removed",
        "repriced",
        "updated",
      ]);
    }
    await page.goto(server.resolvedUrls.local[0] + "feed?events=listed,sold");
    await page.getByText("Events · Listed, Sold", { exact: true }).waitFor();
    await page.locator(".activity-card").first().waitFor();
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
    await page.locator(".activity-card").first().waitFor();
    assert.equal(watches.length, beforeInvalidLink + 1);
    assert.equal(await interesting.getAttribute("aria-pressed"), "false");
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
    assert.equal(await burst.locator(".serial").count(), 0);
    assert.ok(await burst.locator(".card-identity time").isVisible());
    assert.equal(await burst.getAttribute("aria-expanded"), "false");
    assert.equal(
      await burst.locator(".activity-show").textContent(),
      "Show events",
    );
    await burst.click();
    assert.equal(await burst.getAttribute("aria-expanded"), "true");
    assert.equal(
      await burst.locator(".activity-show").textContent(),
      "Hide events",
    );
    assert.equal(await page.locator(".activity-nested").count(), 3);
    await burst.click();
    assert.equal(await page.locator(".activity-nested").count(), 0);
    assert.deepEqual(errors, []);
    await page.close();
  }
  console.log(
    "Feed mobile/desktop: card grid, details, filters, queued updates, live paging, reconnect, reset and navigation passed.",
  );
} finally {
  await browser?.close();
  await server.close();
  await rm(cacheDir, { recursive: true, force: true });
}
