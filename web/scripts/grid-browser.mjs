import assert from "node:assert/strict";
import { orderResult, orderSnapshot } from "./range-fixture.mjs";
import { createServer } from "vite";
import { chromium } from "playwright";
const root = new URL("..", import.meta.url).pathname;
const html = `<!doctype html><html><body style="margin:0"><div id="fixture"></div><script type="module">
import React from 'react';
import {createRoot} from 'react-dom/client';
import {GiftGrid} from '/src/orderbook/gift-grid.tsx';
import {ScrollLoader} from '/src/orderbook/scroll-loader.tsx';
import '/src/style.css';
const root=createRoot(document.getElementById('fixture'));
const make=(id)=>({id:String(id),book:{venue_id:'v',collection_id:'gift',currency_id:'GRAM'},kind:'ask',price:'1',quantity:1,target:{kind:'criteria',models:[],backdrops:[],patterns:[]}});
let rows=Array.from({length:10000},(_,i)=>make(i));
const options=new Map();const open=()=>{};const visible=(start,end)=>{window.range=[start,end]};
const card=()=>({options,collectionName:'Gift',venueName:'Venue',selected:false,open});
const render=()=>root.render(React.createElement('div',{className:'workspace'},React.createElement('main',{className:'orderbook market-shell'},React.createElement('aside',{className:'market-sidebar','data-scroll-container':true},'Controls'),React.createElement('div',{className:'market-results'},React.createElement('div',{style:{height:72}},'Header'),React.createElement(GiftGrid,{orders:rows,card,busy:false,visible})))));
window.loaderFixture=()=>{window.intentLoads=0;root.render(React.createElement('div',null,React.createElement('aside',{'data-scroll-container':true,style:{height:160,width:180,overflow:'auto',overscrollBehavior:'contain'}},React.createElement('div',{style:{height:1400}},'Scrollable controls')),React.createElement(ScrollLoader,{loading:false,hasMore:true,loadMore:()=>window.intentLoads++})));};
window.prepend=()=>{rows=[...Array.from({length:300},(_,i)=>make(i-300)),...rows];render()};
window.unmount=()=>root.unmount();
render();
</script></body></html>`;
const feedHtml = `<!doctype html><html><body style="margin:0"><div id="fixture"></div><script type="module">
import React from 'react';
import {createRoot} from 'react-dom/client';
import {useOrderFeed} from '/src/use-order-feed.ts';
import {GiftGrid} from '/src/orderbook/gift-grid.tsx';
import {ScrollLoader} from '/src/orderbook/scroll-loader.tsx';
import '/src/style.css';
const query={filters:{collection_id:'gift',currency_id:'GRAM',venue_id:null,models:[],backdrops:[],patterns:[],number:null,price:null},source:'asks',sort:'price_asc'};
const options=new Map(),open=()=>{};
const card=()=>({options,collectionName:'Gift',venueName:'Venue',selected:false,open});
function App(){const [paused,setPaused]=React.useState(false);const [selection,setSelection]=React.useState(query);window.setPaused=setPaused;window.selectCollection=id=>setSelection(id?{...query,filters:{...query.filters,collection_id:id}}:null);const feed=useOrderFeed(selection,paused,0);window.feedView=()=>feed;
React.useLayoutEffect(()=>{const selected=selection?.filters.collection_id??null;window.scopeFrames??=[];window.scopeFrames.push({selected,collections:[...new Set(feed.orders.map(o=>o.book.collection_id))]});if(selected==='other'){feed.loadMore();feed.setVisibleRange(0,5);}},[selection,feed.orders]);
return React.createElement('main',{className:'workspace'},React.createElement('div',{className:'orderbook'},
React.createElement('header',{style:{height:72}},'Market'),
React.createElement('section',{className:'orders'},
React.createElement(GiftGrid,{orders:feed.displayOrders,card,busy:feed.loadingMore,visible:feed.setVisibleRange}),
React.createElement(ScrollLoader,{loading:feed.loadingMore,hasMore:feed.hasMore,disabled:!!feed.error,loadMore:feed.loadMore}))));}
const root=createRoot(document.getElementById('fixture'));root.render(React.createElement(App));window.unmount=()=>root.unmount();
</script></body></html>`;
const server = await createServer({
  root,
  server: { host: "127.0.0.1", port: 0 },
  plugins: [
    {
      name: "grid-fixture",
      configureServer(server) {
        server.middlewares.use("/__grid_test", async (_req, res, next) => {
          try {
            res.setHeader("Content-Type", "text/html");
            res.end(await server.transformIndexHtml("/__grid_test", html));
          } catch (error) {
            next(error);
          }
        });
        server.middlewares.use("/__scroll_test", async (_req, res, next) => {
          try {
            res.setHeader("Content-Type", "text/html");
            res.end(
              await server.transformIndexHtml("/__scroll_test", feedHtml),
            );
          } catch (error) {
            next(error);
          }
        });
      },
    },
  ],
});
let browser;
try {
  await server.listen();
  browser = await chromium.launch({ headless: true });
  const page = await browser.newPage({ viewport: { width: 480, height: 700 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.route("**/media/**", (route) => route.fulfill({ status: 404 }));
  await page.addInitScript(() => {
    const add = window.addEventListener.bind(window),
      remove = window.removeEventListener.bind(window);
    window.scrollListeners = new Set();
    window.addEventListener = (type, listener, options) => {
      if (type === "scroll") window.scrollListeners.add(listener);
      add(type, listener, options);
    };
    window.removeEventListener = (type, listener, options) => {
      if (type === "scroll") window.scrollListeners.delete(listener);
      remove(type, listener, options);
    };
  });
  await page.goto(
    `http://127.0.0.1:${server.httpServer.address().port}/__grid_test`,
  );
  await page.waitForFunction(
    () => document.querySelector(".gift-grid")?.dataset.orderCount === "10000",
  );
  assert.ok((await page.locator(".gift-card").count()) < 60);
  assert.ok((await page.evaluate(() => document.body.scrollHeight)) > 390000);
  await page.evaluate(() => window.scrollTo(0, 50000));
  await page.waitForFunction(() => window.range?.[0] > 1000);
  const before = await page.locator(".card-open").evaluateAll((nodes) => {
    const node = nodes.find((node) => node.getBoundingClientRect().bottom > 0);
    window.beforeNode = node;
    return { id: node.dataset.orderId, top: node.getBoundingClientRect().top };
  });
  await page.evaluate(() => window.prepend());
  await page.waitForFunction(
    () => document.querySelector(".gift-grid")?.dataset.orderCount === "10300",
  );
  const after = await page
    .locator(`[data-order-id="${before.id}"]`)
    .evaluate((node) => node.getBoundingClientRect().top);
  assert.ok(
    Math.abs(after - before.top) < 2,
    `Scroll anchor moved by ${after - before.top}px`,
  );
  assert.equal(
    await page
      .locator(`[data-order-id="${before.id}"]`)
      .evaluate((node) => node === window.beforeNode),
    true,
    "Large prepends must retain visible card DOM and artwork",
  );
  await page.setViewportSize({ width: 1440, height: 850 });
  await page.waitForFunction(
    () =>
      getComputedStyle(
        document.querySelector(".gift-grid"),
      ).gridTemplateColumns.split(" ").length >= 4,
  );
  await page.evaluate(() => new Promise(requestAnimationFrame));
  const desktopTop = await page
    .locator(`[data-order-id="${before.id}"]`)
    .evaluate((node) => node.getBoundingClientRect().top);
  assert.ok(
    Math.abs(desktopTop - before.top) < 2,
    `Desktop reflow moved the visible anchor by ${desktopTop - before.top}px`,
  );
  assert.ok((await page.locator(".gift-card").count()) < 120);
  await page.setViewportSize({ width: 360, height: 500 });
  await page.evaluate(() => new Promise(requestAnimationFrame));
  const mobileTop = await page
    .locator(`[data-order-id="${before.id}"]`)
    .evaluate((node) => node.getBoundingClientRect().top);
  assert.ok(
    Math.abs(mobileTop - before.top) < 2,
    "Returning to mobile preserves the visible gift",
  );
  await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
  await page.waitForFunction(
    () => !!document.querySelector('[data-order-id="9999"]'),
  );
  assert.ok((await page.locator(".gift-card").count()) < 60);
  assert.equal(await page.evaluate(() => window.scrollListeners.size), 1);
  await page.evaluate(() => {
    window.loaderFixture();
    window.scrollTo(0, 0);
  });
  await page.locator("[data-scroll-container]").hover();
  await page.mouse.wheel(0, 200);
  await page.evaluate(() => new Promise(requestAnimationFrame));
  assert.equal(
    await page.evaluate(() => window.intentLoads),
    0,
    "Sidebar wheel gestures must not request another listings page",
  );
  await page.mouse.move(300, 250);
  await page.mouse.wheel(0, 200);
  await page.waitForFunction(() => window.intentLoads === 1);
  await page.evaluate(() => window.unmount());
  assert.equal(await page.locator(".gift-card").count(), 0);
  assert.equal(await page.evaluate(() => window.scrollListeners.size), 0);
  // A live window slides atomically in both directions without any HTTP pages.
  let requests = 0,
    subscriptions = 0;
  let lastAnchor;
  const sync = { ready: true, state: "live", updated_at: null };
  const rows = Array.from({ length: 1000 }, (_, i) => ({
    id: String(i),
    book: { venue_id: "v", collection_id: "gift", currency_id: "GRAM" },
    kind: "ask",
    price: String(i + 1),
    quantity: 1,
    observed_at: "2026-11-18T12:00:00Z",
    target: {
      kind: "criteria",
      models: [],
      backdrops: [],
      patterns: [],
      number: null,
    },
  }));
  const anchorErrors = [],
    checks = [];
  let anchorChecks = 0,
    nearTopChecks = 0;
  let liveQueries = 0,
    releaseOther;
  const otherPending = new Promise((resolve) => {
    releaseOther = resolve;
  });
  await page.routeWebSocket("**/ws", (socket) => {
    socket.send(JSON.stringify({ type: "market.status", status: "available" }));
    let current;
    socket.onMessage((message) => {
      const incoming = JSON.parse(String(message));
      if (incoming.type === "cancel") {
        if (current === incoming.id) current = undefined;
        return;
      }
      if (incoming.type === "request" && incoming.method === "orders.query") {
        liveQueries++;
        socket.send(
          JSON.stringify({
            type: "result",
            id: incoming.id,
            method: incoming.method,
            ...orderResult(incoming.params, rows),
          }),
        );
        return;
      }
      if (incoming.type === "orders.watch") current = incoming.id;
      const work = (async () => {
        const command = incoming;
        if (command.type !== "orders.watch") return;
        subscriptions++;
        if (command.params.filters.collection_id !== "gift") {
          if (command.params.filters.collection_id === "other")
            await otherPending;
          socket.send(
            JSON.stringify({
              type: "orders.snapshot",
              id: command.id,
              sequence: 0,
              ...orderSnapshot(
                command.params,
                rows.map((row) => ({
                  ...row,
                  book: {
                    ...row.book,
                    collection_id: command.params.filters.collection_id,
                  },
                })),
              ),
            }),
          );
          return;
        }
        lastAnchor = command.params.range?.start;
        const marker = await page
          .locator(".card-open")
          .evaluateAll((cards, operation) => {
            const row = cards.find((el) => {
              const r = el.getBoundingClientRect();
              return r.bottom > 0 && r.top < innerHeight;
            });
            window.anchorNodes ??= new Map();
            window.anchorNodes.set(operation, row);
            return row
              ? {
                  id: row.dataset.orderId,
                  top: row.getBoundingClientRect().top,
                }
              : null;
          }, command.id);
        if (current !== command.id) return;
        const window = orderSnapshot(command.params, rows);
        socket.send(
          JSON.stringify({
            type: "orders.snapshot",
            sequence: 0,
            id: command.id,
            data: window.data,
            range: window.range,
          }),
        );
        if (marker && window.data.some((row) => row.id === marker.id)) {
          await page.waitForFunction(
            (first) =>
              window.feedView?.().orders.some((row) => row.id === first) &&
              !window.feedView().loadingMore,
            window.data[0].id,
          );
          await page.evaluate(() => new Promise(requestAnimationFrame));
          if (current !== command.id) return;
          const actual = await page.evaluate(
            ({ id, operation }) => {
              const row = document.querySelector(`[data-order-id="${id}"]`);
              return {
                top: row?.getBoundingClientRect().top,
                preserved: row === window.anchorNodes.get(operation),
                first: window.feedView().orders[0]?.id,
                loading: window.feedView().loadingMore,
                scroll: scrollY,
                rendered: [...document.querySelectorAll(".card-open")]
                  .slice(0, 4)
                  .map((el) => el.dataset.orderId),
              };
            },
            { id: marker.id, operation: command.id },
          );
          assert.ok(
            actual.preserved,
            `Window replacement remounted visible card ${marker.id}`,
          );
          assert.notEqual(
            actual.top,
            undefined,
            `Missing active anchor: ${JSON.stringify({ marker, actual, query: command.params })}`,
          );
          const top = actual.top;
          anchorChecks++;
          if (marker.top >= 0) nearTopChecks++;
          assert.ok(
            Math.abs(top - marker.top) < 2,
            `Window replacement moved anchor ${marker.id} by ${top - marker.top}px`,
          );
        }
      })().catch((error) => anchorErrors.push(error.message));
      checks.push(work);
    });
  });
  await page.route("**/orders/query", () => {
    requests++;
    assert.fail("Live windows must not fetch HTTP pages");
  });
  const frozen = new Map();
  let nextSnapshot = 0;
  const released = [];
  const frozenRequests = [];
  await page.route("**/orders/snapshots/*", (route) => {
    assert.equal(route.request().method(), "DELETE");
    assert.equal(route.request().postData(), null);
    const id = decodeURIComponent(
      new URL(route.request().url()).pathname.split("/").at(-1),
    );
    released.push(id);
    frozen.delete(id);
    return route.fulfill({ status: 204 });
  });
  await page.route("**/orders/query", (route) => {
    const body = route.request().postDataJSON();
    frozenRequests.push(body);
    const snapshot = body.view?.id ?? `snapshot.${++nextSnapshot}`;
    if (!frozen.has(snapshot)) frozen.set(snapshot, rows.slice());
    return route.fulfill({
      json: {
        ...orderResult(body, frozen.get(snapshot)),
        snapshot,
      },
    });
  });
  await page.goto(
    `http://127.0.0.1:${server.httpServer.address().port}/__scroll_test`,
  );
  await page.waitForFunction(() => window.feedView?.().orders.length === 80);
  assert.equal(requests, 0);
  assert.equal(subscriptions, 1);
  const anchor = async () =>
    page.locator(".card-open").evaluateAll((cards) => {
      const row = cards.find((el) => {
        const r = el.getBoundingClientRect();
        return r.top >= 0 && r.bottom < innerHeight;
      });
      return row
        ? { id: row.dataset.orderId, top: row.getBoundingClientRect().top }
        : null;
    });
  const requestNextPage = () =>
    page.evaluate(() => {
      window.scrollTo(0, document.body.scrollHeight);
      // Supply intent without moving the viewport again during anchor assertions.
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "End" }));
    });
  await requestNextPage();
  await page.waitForFunction(() => window.feedView?.().orders.length > 100);
  await page.waitForTimeout(200);
  const count = subscriptions;
  await page.waitForTimeout(500);
  assert.equal(
    subscriptions,
    count,
    "One scroll must settle without draining the book",
  );
  await Promise.all(checks);
  for (let i = 0; i < 3; i++) {
    const loaded = await page.evaluate(() => window.feedView().orders.length);
    await requestNextPage();
    await page.waitForFunction(
      (count) => window.feedView().orders.length > count,
      loaded,
    );
    await page.waitForTimeout(200);
    await Promise.all(checks);
    assert.equal(
      await page.evaluate(() => window.feedView().orders[0].id),
      "0",
      "Every visited prefix stays loaded",
    );
    assert.ok((await page.locator(".gift-card").count()) < 60);
  }
  const liveAnchor = await anchor();
  assert.ok(liveAnchor);
  assert.ok(await page.evaluate(() => window.feedView().orders.length > 100));
  assert.ok((await page.locator(".gift-card").count()) < 60);
  assert.equal(requests, 0);
  const loadedBeforePause = await page.evaluate(
    () => window.feedView().orders.length,
  );
  const anchorBeforePause = await anchor();
  const liveSubscriptions = subscriptions;
  await page.evaluate(() => window.setPaused(true));
  await page.waitForFunction(() => window.feedView().status === "Paused");
  await page.evaluate(() => new Promise(requestAnimationFrame));
  const pausedTop = await page
    .locator(`[data-order-id="${anchorBeforePause.id}"]`)
    .evaluate((el) => el.getBoundingClientRect().top);
  assert.ok(
    Math.abs(pausedTop - anchorBeforePause.top) < 2,
    "Pausing preserves the visible anchor instead of restarting at the head",
  );
  assert.ok(await page.evaluate(() => window.feedView().orders[0].id === "0"));
  assert.equal(
    subscriptions,
    liveSubscriptions,
    "Paused navigation uses a frozen HTTP view",
  );
  assert.equal(frozenRequests.length, Math.ceil(loadedBeforePause / 100));
  assert.ok(
    frozenRequests
      .slice(1)
      .every((q) => q.view.id === frozenRequests[1].view.id),
    "All paused rows share one immutable view",
  );
  await page.evaluate(() => window.setPaused(false));
  await page.waitForFunction(() => window.feedView().status === "Live");
  await page.waitForTimeout(100);
  assert.equal(
    released.length,
    1,
    "Resuming releases the frozen snapshot lease",
  );
  // Scrolling back toward the first buffered row asks for preceding orders.
  const previousSubscriptions = subscriptions;
  const loadedCount = await page.evaluate(
    () => window.feedView().orders.length,
  );
  await page.evaluate(() => window.scrollTo(0, 80));
  await page.waitForTimeout(400);
  assert.ok(
    subscriptions > previousSubscriptions,
    "Returning to cached rows refreshes their live window",
  );
  assert.equal(lastAnchor, null, "Head coverage keeps its lower bound open");
  assert.equal(
    await page.evaluate(() => window.feedView().orders.length),
    loadedCount,
    "Scrolling backward must retain the loaded tail",
  );
  assert.equal(requests, 0);
  await Promise.all(checks);
  assert.deepEqual(anchorErrors, []);
  assert.ok(
    anchorChecks > 0,
    "At least one real anchor must be checked across window replacements",
  );
  assert.ok(
    nearTopChecks > 0,
    "Preserve a visible anchor below the header when loading preceding rows",
  );
  await page.evaluate(() => window.scrollTo(0, 0));
  const beforeSwitch = liveQueries;
  await page.evaluate(() => window.selectCollection("other"));
  await page.waitForFunction(() =>
    window.scopeFrames.some((frame) => frame.selected === "other"),
  );
  assert.equal(await page.evaluate(() => window.feedView().orders.length), 0);
  assert.equal(
    liveQueries,
    beforeSwitch,
    "Layout callbacks must not page the retired collection",
  );
  await page.evaluate(() => window.selectCollection("new"));
  await page.waitForFunction(
    () =>
      window.feedView().orders.length > 0 &&
      window.feedView().orders.every((row) => row.book.collection_id === "new"),
  );
  releaseOther();
  await Promise.all(checks);
  await page.waitForTimeout(100);
  assert.ok(
    await page.evaluate(() =>
      window.scopeFrames.every((frame) =>
        frame.collections.every((id) => id === frame.selected),
      ),
    ),
    "Every render must match its selected collection, including before effect cleanup",
  );
  assert.ok(
    await page.evaluate(() =>
      window.feedView().orders.every((row) => row.book.collection_id === "new"),
    ),
    "A late canceled snapshot cannot replace the current collection",
  );
  await page.evaluate(() => window.selectCollection(null));
  await page.waitForFunction(
    () => window.feedView().status === "Choose a collection",
  );
  assert.equal(await page.evaluate(() => window.feedView().orders.length), 0);
  await page.evaluate(() => window.unmount());
  assert.deepEqual(errors, []);
  console.log(
    "Grid browser passed: 10,000 rows, bounded DOM, scroll anchors, resize, final row, incremental loading and cleanup.",
  );
} finally {
  await browser?.close();
  await server.close();
}
