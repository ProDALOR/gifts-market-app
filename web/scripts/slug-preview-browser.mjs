import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright";
import { floorReport } from "./valuation-fixture.mjs";
const cacheDir = await mkdtemp(join(tmpdir(), "slug-preview-"));
const server = await createServer({
  root: fileURLToPath(new URL("..", import.meta.url)),
  cacheDir,
  server: { host: "127.0.0.1", port: 0 },
});
let browser;
try {
  await server.listen();
  browser = await chromium.launch({ headless: true });
  const page = await browser.newPage({
    viewport: { width: 390, height: 844 },
    reducedMotion: "reduce",
  });
  page.setDefaultTimeout(10000);
  const errors = [],
    queries = [],
    salesQueries = [],
    cancelled = [],
    watched = [],
    collectionReads = [];
  let held, pendingSales;
  let failSimilar = true;
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("console", (message) => {
    if (message.type() === "error" && message.text().includes("the same key"))
      errors.push(message.text());
  });
  await page.route("**/media/icons/**", (route) =>
    route.fulfill({
      contentType: "image/svg+xml",
      body: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/></svg>',
    }),
  );
  await page.route("**/valuations/strategies", (route) =>
    route.fulfill({
      json: [
        {
          id: "gift_floor",
          name: "Gift floor",
          description: "Estimate",
          purpose: "estimate",
          revision: "r1",
          documentation_revision: "d1",
          documentation_url: "/guide",
          input: {
            targets: ["gift", "gift_attributes"],
            period: "unsupported",
          },
          display: {
            fields: [
              {
                id: "final_mark",
                label: "Estimate",
                primary: true,
                format: { kind: "currency", decimals: 2 },
              },
            ],
            evidence: [],
            note: "",
          },
        },
      ],
    }),
  );
  await page.route("**/guide", (route) =>
    route.fulfill({
      body: "# Calculation\n\nThe shared calculation guide.",
      contentType: "text/markdown",
    }),
  );
  await page.route("**/telegram", (route) => route.fulfill({ json: {} }));
  const collection = {
    id: "c",
    name: "Catalog gift",
    slug: "Gift",
    preview: null,
  };
  let directoryReads = 0;
  await page.route("**/catalog", (route) => {
    directoryReads++;
    return route.fulfill({
      headers: { etag: '"d1"' },
      json: {
        collections: [collection],
        venues: [{ id: "getgems", name: "Getgems" }],
        currencies: [{ id: "GRAM", name: "GRAM" }],
        books: [
          { collection_id: "c", currency_id: "GRAM", venue_id: "getgems" },
        ],
      },
    });
  });
  await page.route(
    (url) => url.pathname.startsWith("/collections/"),
    (route) => {
      collectionReads.push(new URL(route.request().url()).pathname);
      return route.fulfill({
        headers: { etag: '"c1"' },
        json: {
          collection,
          models: [
            {
              id: "m",
              name: "ExtraordinarilyLongModelNameWithoutBreaks",
              media: null,
              rarity: { kind: "percentage", permille: 5 },
            },
          ],
          backdrops: [
            {
              id: "b",
              name: "Backdrop",
              rarity: { kind: "percentage", permille: 20 },
              palette: {
                center: "#70a0bb",
                edge: "#527e9c",
                pattern: "#345678",
              },
            },
          ],
          patterns: [],
        },
      });
    },
  );
  await page.routeWebSocket("**/ws", (socket) => {
    socket.send(
      JSON.stringify({ type: "market.status", status: "available" }),
    );
    socket.onMessage((message) => {
      const command = JSON.parse(String(message));
      if (command.type.endsWith(".watch")) watched.push(command.type);
      if (command.type === "cancel") {
        cancelled.push(command.id);
        return;
      }
      if (command.type === "catalog.watch") {
        socket.send(
          JSON.stringify({
            type: "catalog.versions",
            id: command.id,
            versions: {
              directory: "d1",
              collections: Object.fromEntries(
                command.collection_ids.map((id) => [id, "c1"]),
              ),
            },
          }),
        );
        return;
      }
      if (command.type === "valuation.watch") {
        socket.send(
          JSON.stringify({
            type: "valuation.snapshot",
            id: command.id,
            data: floorReport(command.params, ["m"], ["b"]),
          }),
        );
        return;
      }
      if (command.type === "request" && command.method === "orders.query") {
        salesQueries.push(command);
        const { filters } = command.params;
        assert.equal(command.params.source, "history");
        assert.equal(command.params.sort, "time_desc");
        assert.equal(command.params.limit, 8);
        assert.equal(filters.collection_id, "c");
        assert.equal(filters.currency_id, "GRAM");
        const number = filters.number?.min ?? 71;
        if (filters.number) assert.equal(filters.number.max, number);
        else {
          assert.deepEqual(filters.models, ["m"]);
          assert.deepEqual(filters.backdrops, ["b"]);
        }
        if (!filters.number && failSimilar) {
          failSimilar = false;
          socket.send(
            JSON.stringify({
              type: "error",
              id: command.id,
              error: { code: "unavailable", message: "History unavailable" },
            }),
          );
          return;
        }
        const at = new Date(Date.now() - 3600000).toISOString();
        const send = () =>
          socket.send(
            JSON.stringify({
              type: "result",
              id: command.id,
              method: command.method,
              data: [
                {
                  id: "sale-" + number,
                  book: {
                    venue_id: "getgems",
                    collection_id: "c",
                    currency_id: "GRAM",
                  },
                  kind: "executed",
                  price: "12.345",
                  quantity: 1,
                  target: {
                    kind: "gift",
                    id: "g" + number,
                    number,
                    traits: { model: "m", backdrop: "b" },
                  },
                  observed_at: at,
                  executed_at: at,
                  usd_at_sale: {
                    value: "9.87",
                    rate_at: at,
                    resolution: "hourly",
                  },
                  market_url: "https://getgems.io/history",
                  key: "aa",
                },
              ],
              range: { start: null, end: null },
            }),
          );
        if (number === 3) pendingSales = { id: command.id, send };
        else send();
        return;
      }
      if (command.type !== "request" || command.method !== "valuation.query")
        return;
      if (command.params.target.kind === "catalog") {
        socket.send(
          JSON.stringify({
            type: "result",
            id: command.id,
            method: command.method,
            data: floorReport(command.params, ["m"], ["b"]),
          }),
        );
        return;
      }
      queries.push(command);
      const slug = command.params.target.gift;
      const number = Number(slug.split("-")[1]);
      const send = () =>
        socket.send(
          JSON.stringify({
            type: "result",
            id: command.id,
            method: command.method,
            data: {
              target: {
                kind: "gift",
                slug,
                gift: {
                  id: "g" + number,
                  collection_id: "c",
                  number,
                  traits: { model: "m", backdrop: "b" },
                },
              },
              currency_id: command.params.currency_id,
              evaluated_at: new Date().toISOString(),
              stale: false,
              results: [
                {
                  strategy: "gift_floor",
                  revision: "r1",
                  data: {
                    final_mark: { value: String(number * 10) },
                    collection_floor: { value: "8", count: 7 },
                    model_floor: { value: "10.000000001", count: 2 },
                    backdrop_floor: { value: "9", count: 1 },
                    model_backdrop_floor: { value: "12.5", count: 1 },
                  },
                },
              ],
            },
          }),
        );
      if (number === 1) held = { send, id: command.id };
      else send();
    });
  });
  const origin = `http://127.0.0.1:${server.httpServer.address().port}`;
  const input = page.getByRole("textbox", { name: "Telegram gift link" });
  const openGift = page.getByRole("button", {
    name: "Open gift",
    exact: true,
  });
  const anotherGift = page.getByRole("link", {
    name: "Another gift",
    exact: true,
  });
  const choose = async (slug) => {
    await anotherGift.click();
    await input.fill(slug);
    await openGift.click();
  };
  await page.goto(`${origin}/gift/Gift-1`);
  await anotherGift.waitFor();
  for (let n = 0; n < 100 && !held; n++) await page.waitForTimeout(10);
  assert.ok(held);
  await choose("Gift-2");
  await page.getByRole("heading", { name: "Catalog gift #2" }).waitFor();
  assert.ok(
    cancelled.includes(held.id),
    "switching gift cancels the old request",
  );
  held.send();
  await page.waitForTimeout(100);
  assert.equal(await page.getByText("#1", { exact: true }).count(), 0);
  assert.equal(queries.length, 2, "one valuation request per selected slug");
  for (const viewport of [
    { width: 320, height: 844 },
    { width: 390, height: 844 },
    { width: 1440, height: 900 },
  ]) {
    await page.setViewportSize(viewport);
    await page.waitForTimeout(200);
    const details = page.locator(".gift-page-details");
    assert.ok(await details.isVisible());
    assert.equal(
      await page.getByText("Ask price", { exact: true }).count(),
      0,
      "unlisted gifts never fabricate an asking price",
    );
    assert.equal(await page.locator(".valuation-primary-result").count(), 1);
    assert.equal(
      await details.evaluate((el) => el.scrollWidth <= el.clientWidth),
      true,
      "Details fit the viewport",
    );
    assert.equal(
      await page
        .locator(".attribute-name")
        .evaluateAll((nodes) =>
          nodes.every((el) => el.scrollWidth <= el.clientWidth + 1),
        ),
      true,
      "Long attribute names stay out of price columns",
    );
    assert.equal(
      await page
        .locator('[data-attribute="model"] .attribute-rarity')
        .textContent(),
      "Rarity: 0.5%",
    );
    assert.equal(
      await page
        .locator('[data-attribute="backdrop"] .attribute-rarity')
        .textContent(),
      "Rarity: 2%",
    );
    assert.equal(
      await page
        .locator('[data-attribute="collection"] .attribute-rarity')
        .count(),
      0,
    );
    await page.screenshot({
      path: `/tmp/slug-preview-${viewport.width}.png`,
    });
  }
  assert.equal(
    queries.length,
    2,
    "Resizing previews does not requery valuations",
  );
  await page
    .getByRole("button", { name: "How is this calculated?", exact: true })
    .click();
  await page.getByText("The shared calculation guide.").waitFor();
  await page
    .getByRole("button", { name: "Close calculation guide", exact: true })
    .click();
  assert.equal(salesQueries.length, 0, "closed sales cost no query");
  const sales = page.locator(".detail-sales");
  const summary = sales.locator("summary");
  await page.setViewportSize({ width: 320, height: 844 });
  await summary.click();
  await sales.getByText("#2", { exact: true }).waitFor();
  assert.equal(await sales.locator(".quote-amount").textContent(), "12.345");
  assert.match(
    await sales.locator(".detail-sale-price small").textContent(),
    /9[.,]87/,
  );
  assert.equal(
    await sales
      .getByRole("link", { name: /View sale on/i })
      .getAttribute("href"),
    "https://getgems.io/history",
  );
  await sales.getByRole("button", { name: "Similar gifts" }).click();
  await sales.getByText("Sales unavailable").waitFor();
  await sales.getByRole("button", { name: "Retry", exact: true }).click();
  await sales.getByText("#71", { exact: true }).waitFor();
  await sales.getByRole("button", { name: "This gift" }).click();
  await sales.getByText("#2", { exact: true }).waitFor();
  await summary.click();
  await summary.click();
  await sales.getByText("#2", { exact: true }).waitFor();
  assert.equal(
    salesQueries.length,
    3,
    "reopening and switching back use cached rows",
  );
  for (const width of [320, 1440]) {
    await page.setViewportSize({ width, height: 844 });
    assert.ok(
      await sales.evaluate(
        (element) => element.scrollWidth <= element.clientWidth + 1,
      ),
    );
  }
  await choose("Gift-3");
  await page.getByText("#3", { exact: true }).waitFor();
  await summary.click();
  for (let n = 0; n < 100 && !pendingSales; n++)
    await page.waitForTimeout(10);
  assert.ok(pendingSales);
  await choose("Gift-4");
  await page.getByText("#4", { exact: true }).waitFor();
  assert.ok(
    cancelled.includes(pendingSales.id),
    "switching gifts cancels pending sales",
  );
  pendingSales.send();
  await summary.click();
  await sales.getByText("#4", { exact: true }).waitFor();
  assert.equal(await sales.getByText("#3", { exact: true }).count(), 0);
  const mark = queries.length;
  const startSales = salesQueries.length;
  await anotherGift.click();
  await input.fill("https://not-telegram.test/nft/Gift-42");
  await openGift.click();
  await page
    .getByRole("alert")
    .filter({ hasText: "Enter a Telegram gift link" })
    .waitFor();
  assert.equal(queries.length, mark, "invalid input sends no request");
  await input.fill("https://t.me/nft/Gift-00042?source=chat");
  await openGift.click();
  await page.getByRole("heading", { name: "Catalog gift #42" }).waitFor();
  assert.equal(new URL(page.url()).pathname, "/gift/Gift-42");
  assert.equal(queries[mark].params.target.gift, "Gift-42");
  assert.deepEqual(collectionReads, ["/collections/c"]);
  assert.equal(directoryReads, 0, "a gift does not load the market catalog");
  assert.equal(
    await page.locator("dialog, .market-shell, .app-navigation").count(),
    0,
  );
  assert.ok(
    !watched.some((type) => ["orders.watch", "catalog.watch"].includes(type)),
  );
  assert.equal(salesQueries.length, startSales, "history waits until opened");
  for (const width of [320, 1440]) {
    await page.setViewportSize({ width, height: 844 });
    assert.ok(
      await page
        .locator(".gift-page")
        .evaluate((el) => el.scrollWidth <= el.clientWidth),
    );
  }
  await page.locator(".detail-sales summary").click();
  await page
    .locator(".detail-sales")
    .getByText("#42", { exact: true })
    .waitFor();
  assert.equal(salesQueries.length, startSales + 1);
  const market = page.getByRole("link", { name: "Open Market", exact: true });
  assert.equal(
    new URL(await market.getAttribute("href"), origin).searchParams.get("f"),
    "c=c",
  );
  await market.click();
  await page.locator(".market-results").waitFor();
  assert.deepEqual(
    collectionReads,
    ["/collections/c"],
    "Market reuses the existing catalog",
  );
  await page.goBack();
  await page.getByRole("heading", { name: "Catalog gift #42" }).waitFor();
  assert.deepEqual(
    collectionReads,
    ["/collections/c"],
    "Back reuses the same entry",
  );
  const directories = directoryReads;
  await page.goto(
    `${origin}/?tgWebAppStartParam=market-bids__ci-wrong__gift-Gift-43__currency-XTR`,
  );
  await page.getByRole("heading", { name: "Catalog gift #43" }).waitFor();
  assert.equal(new URL(page.url()).pathname, "/gift/Gift-43");
  assert.equal(new URL(page.url()).search, "?currency=XTR");
  assert.equal(queries.at(-1).params.currency_id, "XTR");
  await page.goto(`${origin}/?gift=Gift-44&collection=wrong`);
  await page.getByRole("heading", { name: "Catalog gift #44" }).waitFor();
  assert.equal(new URL(page.url()).pathname, "/gift/Gift-44");
  assert.equal(directoryReads, directories, "old links never mount Market");
  await page.evaluate(() => {
    history.replaceState(history.state, "", "/?gift=Gift-45&f=c%3Dwrong");
    history.pushState(history.state, "", "/gift/Gift-44");
    history.back();
  });
  await page.getByRole("heading", { name: "Catalog gift #45" }).waitFor();
  assert.equal(new URL(page.url()).pathname, "/gift/Gift-45");
  assert.equal(directoryReads, directories, "Back also normalizes old links");
  assert.deepEqual(errors, []);
  console.log(
    "Slug previews: link migration, one catalog across views, sales, USD and cancellation passed",
  );
} finally {
  await browser?.close();
  await server.close();
  await rm(cacheDir, { recursive: true, force: true });
}
