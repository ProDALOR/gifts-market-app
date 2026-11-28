// Shared pager: only user intent can start a read, never a live anchor adjustment or dialog.
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright";
const root = fileURLToPath(new URL("..", import.meta.url));
const cacheDir = await mkdtemp(join(tmpdir(), "scroll-loader-"));
const html = `<!doctype html><html><head><meta name="viewport" content="width=device-width,initial-scale=1"></head><body><div id="root"></div><script type="module">
import React,{useState}from'react';import{createRoot}from'react-dom/client';import{ScrollLoader}from'/src/orderbook/scroll-loader.tsx';
window.loads=0;function App(){const[loading,setLoading]=useState(false);return React.createElement('main',null,
React.createElement('div',{style:{height:3000}}),React.createElement('dialog',{id:'preview'},'Gift preview'),React.createElement(ScrollLoader,{loading,hasMore:true,disabled:false,loadMore(){window.loads++;setLoading(true);setTimeout(()=>setLoading(false),20)}}));}
createRoot(document.getElementById('root')).render(React.createElement(App));</script></body></html>`;
const server = await createServer({
  root,
  cacheDir,
  configFile: false,
  server: { host: "127.0.0.1", port: 0 },
  plugins: [
    {
      name: "scroll-loader-fixture",
      configureServer(server) {
        server.middlewares.use(async (req, res, next) => {
          if (req.url === "/__pager") {
            res.setHeader("content-type", "text/html");
            res.end(await server.transformIndexHtml(req.url, html));
          } else next();
        });
      },
    },
  ],
});
let browser;
try {
  await server.listen();
  browser = await chromium.launch({ headless: true });
  const page = await browser.newPage({
    viewport: { width: 390, height: 700 },
    reducedMotion: "reduce",
  });
  await page.goto(server.resolvedUrls.local[0] + "__pager");
  await page.locator(".scroll-loader").waitFor();
  const settled = async () => {
    await page.waitForFunction(
      () =>
        document.querySelector(".scroll-loader")?.textContent ===
        "Scroll for more",
    );
    await page.waitForTimeout(100);
  };
  await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
  await settled();
  assert.equal(await page.evaluate(() => window.loads), 0);
  await page.mouse.wheel(0, 500);
  await page.waitForFunction(() => window.loads === 1);
  await settled();
  assert.equal(
    await page.evaluate(() => window.loads),
    1,
    "One gesture does not drain subsequent pages",
  );
  await page.evaluate(() => window.scrollTo(0, 0));
  await page.keyboard.press("End");
  await page.waitForFunction(() => window.loads === 2);
  await settled();
  await page.evaluate(() => {
    document.querySelector("dialog").showModal();
    document
      .querySelector("dialog")
      .dispatchEvent(new WheelEvent("wheel", { bubbles: true, deltaY: 500 }));
  });
  await settled();
  assert.equal(await page.evaluate(() => window.loads), 2);
  await page.evaluate(() => {
    document.querySelector("dialog").close();
    const target = document.body;
    const start = new Touch({ identifier: 1, target, clientY: 600 });
    const end = new Touch({ identifier: 1, target, clientY: 200 });
    target.dispatchEvent(
      new TouchEvent("touchstart", { bubbles: true, touches: [start] }),
    );
    target.dispatchEvent(
      new TouchEvent("touchmove", { bubbles: true, touches: [end] }),
    );
  });
  await page.waitForFunction(() => window.loads === 3);
  await settled();
  await page.evaluate(() => window.scrollTo(0, 0));
  await page.evaluate(
    () =>
      new Promise((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(resolve)),
      ),
  );
  await page.evaluate(() => {
    window.dispatchEvent(
      new PointerEvent("pointerdown", {
        pointerType: "mouse",
        clientX: document.documentElement.clientWidth - 1,
      }),
    );
    window.scrollTo(0, document.body.scrollHeight);
  });
  await page.waitForFunction(() => window.loads === 4);
  await settled();
  await page.evaluate(() =>
    window.dispatchEvent(
      new PointerEvent("pointerup", { pointerType: "mouse" }),
    ),
  );
  await page.close();
  console.log(
    "Scroll loader passed: wheel, touch, keyboard, scrollbar, modal isolation and no programmatic paging.",
  );
} finally {
  await browser?.close();
  await server.close();
  await rm(cacheDir, { recursive: true, force: true });
}
