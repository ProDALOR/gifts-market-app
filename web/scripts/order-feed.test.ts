import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { createOrderFeed, type FeedState } from "../src/order-feed.ts";
import { liveSocket } from "../src/live-socket.ts";
import { LiveRanges, checkedRange } from "../src/feed/range-source.ts";
import { LoadedOrders } from "../src/feed/loaded-orders.ts";
import { ApiFailure } from "../src/market.ts";
import type { FeedQuery, OrderQuery, OrderQueryResult } from "../src/market.ts";
const tick = () => new Promise<void>((r) => setImmediate(r));
async function until(check: () => boolean) {
  for (let i = 0; i < 100; i++) {
    if (check()) return;
    await tick();
  }
  assert.fail("Feed did not settle");
}
const key = (n: number) => `K${String(n).padStart(7, "0")}`;
const row = (n: number) => ({
  id: String(n),
  key: key(1000 + n * 2),
  book: { venue_id: "v", collection_id: "gift", currency_id: "GRAM" },
  kind: "ask" as const,
  price: String(n + 1),
  quantity: 1,
  observed_at: "2026-11-18T12:00:00Z",
  target: {
    kind: "criteria" as const,
    models: [],
    backdrops: [],
    patterns: [],
  },
});
const query = {
  filters: { collection_id: "gift", currency_id: "GRAM" },
  source: "asks" as const,
  sort: "price_asc" as const,
};
function page(q: OrderQuery, rows: ReturnType<typeof row>[]): OrderQueryResult {
  const range = q.range ?? { start: null, end: null };
  const all = rows.filter(
    (r) =>
      (range.start == null || r.key >= range.start) &&
      (range.end == null || r.key < range.end),
  );
  const data = all.slice(0, q.limit ?? 100),
    more = all.length > data.length;
  return {
    data,
    range: {
      start: range.start,
      end: more ? all[data.length].key : range.end,
    },
  };
}
const historyRow = (n: number) => ({
  ...row(n),
  kind: "executed" as const,
  executed_at: "2026-11-18T12:00:00Z",
  target: { kind: "gift" as const, id: `gift-${n}`, number: n + 1, traits: {} },
});
function fixture(t: TestContext, frozen = false, selection: FeedQuery = query) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let rows = Array.from({ length: 250 }, (_, i) =>
      selection.source === "history" ? historyRow(i) : row(i),
    ),
    state: FeedState;
  const states: FeedState[] = [];
  const queries: OrderQuery[] = [],
    commands: any[] = [],
    signals: AbortSignal[] = [],
    releases: string[] = [];
  let remembered: any;
  let active: any,
    receive: (frame: any) => void = () => {},
    previous: any,
    sequence = 0,
    status: (value: string) => void = () => {};
  let failure: Error | undefined, held: Promise<void> | undefined;
  let emptySeed = false;
  const snapshot = () => {
    if (!active) return;
    const next = page(active.params, rows);
    if (!previous && emptySeed) {
      emptySeed = false;
      next.data = [];
    }
    const { data, range } = next;
    if (!previous || previous.range.end !== range.end)
      receive({
        type: "orders.snapshot",
        id: "offers",
        sequence: previous ? ++sequence : 0,
        ...next,
      });
    else
      receive({
        type: "orders.changed",
        id: "offers",
        sequence: ++sequence,
        upserts: data.filter(
          (r) =>
            JSON.stringify(
              previous.data.find((old: any) => old.id === r.id),
            ) !== JSON.stringify(r),
        ),
        removed: previous.data
          .filter((old: any) => !data.some((r) => r.id === old.id))
          .map((r: any) => ({ venue_id: "v", id: r.id })),
      });
    previous = next;
  };
  const read = async (q: OrderQuery, signal: AbortSignal) => {
    queries.push(q);
    signals.push(signal);
    await held;
    if (failure) {
      const e = failure;
      failure = undefined;
      throw e;
    }
    return page(q, rows);
  };
  t.mock.method(liveSocket, "watchStatus", (callback) => {
    callback("available");
    return () => {};
  });
  t.mock.method(liveSocket, "request", (call: any, signal: AbortSignal) =>
    read(call.params, signal),
  );
  t.mock.method(
    liveSocket,
    "subscribe",
    (command: any, callback: any, changed: any) => {
      active = command;
      commands.push(command);
      receive = (frame) => callback(frame, active);
      status = changed;
      previous = undefined;
      sequence = 0;
      queueMicrotask(snapshot);
      return () => {
        active = undefined;
      };
    },
  );
  t.mock.method(liveSocket, "update", (command: any) => {
    if (JSON.stringify(active) === JSON.stringify(command)) return false;
    active = command;
    commands.push(command);
    previous = undefined;
    sequence = 0;
    queueMicrotask(snapshot);
    return true;
  });
  t.mock.method(liveSocket, "remember", (command: any) => {
    remembered = command;
  });
  t.mock.method(liveSocket, "retry", () => {
    if (remembered) {
      active = remembered;
      remembered = undefined;
    }
    status("Connecting");
    previous = undefined;
    sequence = 0;
    queueMicrotask(snapshot);
  });
  t.mock.method(globalThis, "fetch", async (_path: any, init: RequestInit) => {
    if (!frozen) assert.fail("Live orders use WebSocket queries");
    if (init.method === "DELETE") {
      releases.push(decodeURIComponent(String(_path).split("/").at(-1)!));
      return new Response(null, { status: 204 });
    }
    const q = JSON.parse(String(init.body));
    const result = await read(q, init.signal as AbortSignal);
    return new Response(JSON.stringify({ ...result, snapshot: "lease" }));
  });
  const feed = createOrderFeed(selection, frozen, (next) => {
    state = next;
    states.push(next);
  });
  t.after(() => feed.close());
  return {
    feed,
    queries,
    states,
    commands,
    signals,
    releases,
    start: async () => {
      feed.start();
      await until(() => feed.ready);
      await tick();
    },
    get state() {
      return state!;
    },
    get rows() {
      return rows;
    },
    setRows: (value: typeof rows) => {
      rows = value;
    },
    deliver: snapshot,
    failWatch: () =>
      receive({
        type: "error",
        id: "offers",
        error: {
          code: "capacity_exceeded",
          message: "Live query capacity exhausted",
        },
      }),
    get remembered() {
      return remembered;
    },
    skipSeed: () => {
      emptySeed = true;
    },
    reconnect: () => {
      previous = undefined;
      sequence = 0;
      status("Reconnecting");
      if (remembered) {
        active = remembered;
        remembered = undefined;
      }
      queueMicrotask(snapshot);
    },
    fail: (error: Error) => {
      failure = error;
    },
    hold: (value?: Promise<void>) => {
      held = value;
    },
  };
}
test("live initialization sends one watch without a preliminary query", async (t) => {
  const f = fixture(t);
  await f.start();
  assert.equal(f.queries.length, 0);
  assert.equal(f.commands.length, 1);
  assert.equal(f.commands[0].params.limit, 80);
  assert.deepEqual(f.commands[0].params.range, { start: null, end: null });
  assert.equal(f.state.orders.length, 80);
  assert.equal(f.commands[0].params.query, undefined);
  assert.equal(f.commands[0].params.navigation, undefined);
  assert.equal(f.state.hasMore, true);
  await tick();
  assert.equal(
    f.queries.length,
    0,
    "The initial snapshot must not drain the market",
  );
  assert.equal(
    f.commands.length,
    1,
    "Do not replace the initial coverage immediately",
  );
});
test("empty filtered seed coverage continues without declaring the market empty", async (t) => {
  const f = fixture(t);
  f.skipSeed();
  await f.start();
  assert.equal(f.queries.length, 0);
  assert.equal(f.state.orders.length, 0);
  assert.equal(f.state.hasMore, true);
  t.mock.timers.tick(80);
  await until(() => f.state.orders.length === 100 && !f.state.loadingMore);
  assert.equal(f.queries[0].range!.start, key(1160));
});
test("pagination preserves every loaded row and uses the exclusive continuation", async (t) => {
  const f = fixture(t);
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180);
  assert.equal(f.queries[0].range!.start, key(1160));
  assert.equal(
    f.commands.length,
    1,
    "Paging must not restart valid live coverage",
  );
  f.feed.loadMore();
  await until(() => f.state.orders.length === 250);
  assert.equal(f.state.hasMore, false);
  assert.equal(new Set(f.state.orders.map((r) => r.id)).size, 250);
  f.feed.loadMore();
  await tick();
  assert.equal(f.queries.length, 2);
});
test("scrolling cached rows changes watch bounds without querying or dropping pages", async (t) => {
  const f = fixture(t);
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180);
  f.feed.setVisibleRange(120, 140, 120);
  t.mock.timers.tick(80);
  await tick();
  assert.equal(f.queries.length, 1);
  assert.equal(f.commands.at(-1).params.range.start, row(100).key);
  assert.equal(f.state.orders.length, 180);
  f.feed.setVisibleRange(0, 20, 0);
  t.mock.timers.tick(80);
  await tick();
  assert.equal(f.commands.at(-1).params.range.start, null);
  assert.equal(f.state.orders.length, 180);
});
test("a moving tail watch loads forward and advances the global continuation", async (t) => {
  const f = fixture(t);
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180);
  f.feed.setVisibleRange(170, 179, 170);
  t.mock.timers.tick(80);
  await tick();
  assert.equal(f.commands.at(-1).params.range.end, null);
  assert.equal(f.state.orders.length, 230);
  f.feed.loadMore();
  await until(() => f.state.orders.length === 250);
  assert.equal(f.queries[1].range!.start, key(1460));
});
test("busy head replacements stay live and bounded while retaining paged rows", async (t) => {
  const f = fixture(t);
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180);
  for (let i = 0; i < 3; i++) {
    const fresh = Array.from({ length: 110 }, (_, j) => ({
      ...row(1000 + 110 * i + j),
      key: key(700 - 200 * i + j),
    }));
    f.setRows([...fresh, ...f.rows]);
    f.deliver();
    await tick();
    assert.equal(f.state.status, "Live");
    assert.equal(f.state.orders[0].id, fresh[0].id);
    assert.equal(f.state.orders.length, 180 + 80 * (i + 1));
    assert.ok(f.state.orders.some((row) => row.id === "0"));
    assert.equal(f.state.orders.at(-1)?.id, "179");
    assert.equal(f.commands.length, 1);
  }
  f.feed.loadMore();
  await until(() => f.queries.length === 2 && !f.state.loadingMore);
  assert.equal(f.queries[1].range?.start, key(380));
  assert.equal(f.queries[1].range?.end, key(500));
});
test("a shrinking head lets an outstanding tail page finish and reopens the gap", async (t) => {
  const f = fixture(t);
  await f.start();
  let release!: () => void;
  f.hold(new Promise<void>((resolve) => (release = resolve)));
  f.feed.loadMore();
  const fresh = Array.from({ length: 120 }, (_, i) => ({
    ...row(1000 + i),
    key: key(i + 1),
  }));
  f.setRows([...fresh, ...f.rows]);
  f.deliver();
  assert.equal(f.signals[0].aborted, false);
  release();
  await until(() => !f.state.loadingMore);
  assert.equal(f.state.orders.at(-1)?.id, "179");
  assert.equal(f.queries.length, 1);
  assert.equal(f.feed.bookmark.cache?.unread?.start, key(81));
});
for (const source of ["asks", "bids", "history"] as const) {
  test(`${source} moves the anchored page without losing rows or creating false gaps`, async (t) => {
    const f = fixture(t, false, { ...query, source });
    await f.start();
    f.feed.loadMore();
    await until(() => f.state.orders.length === 180);
    f.feed.loadMore();
    await until(() => f.state.orders.length === 250);
    f.feed.setVisibleRange(105, 140, 120);
    t.mock.timers.tick(80);
    await tick();
    assert.deepEqual(f.commands.at(-1).params.range, {
      start: row(100).key,
      end: null,
    });
    const before = f.rows;
    const fresh = Array.from({ length: 120 }, (_, i) => ({
      ...before[100],
      id: "new-" + i,
      key: before[100].key + key(i),
    }));
    f.setRows([...before.slice(0, 101), ...fresh, ...before.slice(101)]);
    f.deliver();
    assert.equal(f.state.error, "");
    assert.equal(f.state.orders.length, 329);
    assert.equal(f.feed.bookmark.anchor, row(120).key);
    assert.ok(f.state.orders.some((o) => o.id === "179"));
    assert.ok(!f.state.activity.has(JSON.stringify(["v", "179"])));
    assert.equal(f.commands.length, 2);
    assert.deepEqual(f.feed.bookmark.cache?.unread, {
      start: fresh[79].key,
      end: before[101].key,
    });
    f.feed.setVisibleRange(184, 219, 199);
    t.mock.timers.tick(80);
    await tick();
    assert.equal(f.commands.at(-1).params.range.start, before[101].key);
    assert.equal(f.queries.length, 2);
    f.feed.loadMore();
    await until(() => !f.state.loadingMore);
    assert.deepEqual(
      f.state.orders.map((o) => o.id),
      f.rows.map((o) => o.id),
    );
    assert.equal(f.state.hasMore, false);
    assert.equal(f.queries.length, 3);
  });
}
test("single arrivals keep the displaced tail contiguous across moving snapshots", async (t) => {
  const f = fixture(t);
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180);
  for (let n = 1; n <= 25; n++) {
    f.setRows([{ ...row(1000 + n), key: key(1000 - n) }, ...f.rows]);
    f.deliver();
  }
  assert.equal(f.state.orders.length, 205);
  assert.equal(f.commands.length, 1);
  f.feed.loadMore();
  await until(() => !f.state.loadingMore);
  assert.equal(f.queries[1].range?.start, row(180).key);
  assert.equal(f.state.orders.length, 275);
  assert.equal(f.state.hasMore, false);
});
test("a refill supersedes only the overlapping page and retries from its new end", async (t) => {
  const f = fixture(t);
  await f.start();
  let release!: () => void;
  f.hold(new Promise<void>((resolve) => (release = resolve)));
  f.feed.loadMore();
  const old = f.rows;
  f.setRows(old.slice(1));
  f.deliver();
  assert.ok(f.signals[0].aborted);
  assert.equal(f.state.orders.length, 80);
  assert.equal(f.state.orders.at(-1)?.id, "80");
  release();
  await until(() => !f.state.loadingMore);
  t.mock.timers.tick(80);
  await until(() => f.state.orders.length === 180);
  assert.equal(f.queries.length, 2);
  assert.equal(f.queries[1].range?.start, old[81].key);
  assert.deepEqual(
    f.state.orders.map((o) => o.id),
    f.rows.slice(0, 180).map((o) => o.id),
  );
  assert.equal(f.commands.length, 1);
});
test("live additions and removals reconcile only the covered range", async (t) => {
  const f = fixture(t);
  await f.start();
  const added = { ...row(999), id: "new", key: key(1) };
  f.setRows([added, ...f.rows.filter((r) => r.id !== "5" && r.id !== "120")]);
  f.deliver();
  await tick();
  assert.equal(
    f.state.orders.some((r) => r.id === "new"),
    true,
  );
  assert.equal(
    f.state.orders.some((r) => r.id === "5"),
    false,
  );
  assert.equal(
    f.state.displayOrders.some((r) => r.id === "5"),
    true,
    "Removed cards retain their disappearance state",
  );
  assert.equal(
    f.state.activity.get(JSON.stringify(["v", "new"]))?.state,
    "new",
  );
});
test("reconnect replaces watched state and retains all previously loaded pages", async (t) => {
  const f = fixture(t);
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180);
  f.reconnect();
  await tick();
  assert.equal(f.queries.length, 1);
  assert.equal(f.state.orders.length, 180);
  assert.equal(f.state.activity.size, 0);
});
test("transient pagination failure retries the current range with bounded backoff", async (t) => {
  const f = fixture(t);
  await f.start();
  f.fail(new ApiFailure("unavailable", "offline"));
  f.feed.loadMore();
  await until(() => !!f.state.error);
  assert.equal(f.queries.length, 1);
  t.mock.timers.tick(2000);
  await until(() => f.state.orders.length === 180 && !f.state.error);
  assert.equal(f.queries.length, 2);
});
test("closing cancels pending pagination and ignores its late result", async (t) => {
  const f = fixture(t);
  await f.start();
  let finish!: () => void;
  f.hold(new Promise<void>((r) => (finish = r)));
  f.feed.loadMore();
  await until(() => f.signals.length === 1);
  const old = f.state;
  f.feed.close();
  assert.equal(f.signals[0].aborted, true);
  finish();
  await tick();
  assert.equal(f.state, old);
  assert.equal(f.commands.length, 1);
});
test("paused range queries reuse and release their snapshot without starting watches", async (t) => {
  const f = fixture(t, true);
  await f.start();
  assert.equal(f.commands.length, 0);
  f.feed.loadMore();
  await until(() => f.state.orders.length === 200);
  assert.equal(f.queries[1].view?.kind, "snapshot");
  assert.equal((f.queries[1].view as any).id, "lease");
  f.feed.close();
  await tick();
  assert.deepEqual(f.releases, ["lease"]);
});
test("unchanged watch bounds preserve sequence continuity", (t) => {
  let receive: (frame: any) => void = () => {};
  t.mock.method(liveSocket, "subscribe", (_q, callback) => {
    receive = (frame) => callback(frame, _q);
    return () => {};
  });
  t.mock.method(liveSocket, "update", () => false);
  const results: any[] = [];
  const source = new LiveRanges({
    result: (r) => results.push(r),
    status: () => {},
    error: (e) => assert.fail(String(e)),
  });
  t.after(() => source.close());
  const q = {
    ...query,
    source: "asks",
    range: { start: null, end: null },
    limit: 100,
  } as OrderQuery;
  source.watch(q);
  receive({
    type: "orders.snapshot",
    id: "offers",
    sequence: 0,
    data: [row(0)],
    range: q.range,
  });
  source.watch(q);
  receive({
    type: "orders.changed",
    id: "offers",
    sequence: 1,
    upserts: [row(1)],
    removed: [],
  });
  assert.equal(results.at(-1).data.length, 2);
});

test("explicitly paused history rebuilds frozen pages after lease expiry", async (t) => {
  let state: FeedState,
    expired = false;
  const bodies: any[] = [],
    released: string[] = [];
  const rows = Array.from({ length: 220 }, (_, i) => row(i));
  t.mock.method(globalThis, "fetch", async (_path: any, init: RequestInit) => {
    if (init.method === "DELETE") {
      released.push(decodeURIComponent(String(_path).split("/").at(-1)!));
      return new Response(null, { status: 204 });
    }
    const body = JSON.parse(String(init.body));
    bodies.push(body);
    if (!expired && body.view.id === "lease1" && body.range.start) {
      expired = true;
      return new Response(
        JSON.stringify({ error: { code: "restart_read", message: "expired" } }),
        { status: 409 },
      );
    }
    const result = page(body, rows);
    return new Response(
      JSON.stringify({
        ...result,
        data: result.data.map((r) => ({
          ...r,
          kind: "executed",
          executed_at: r.observed_at,
          price: String(Number(r.price) + (expired ? 10000 : 0)),
        })),
        snapshot: expired ? "lease2" : "lease1",
      }),
    );
  });
  const feed = createOrderFeed(
    {
      source: "history",
      filters: query.filters,
      sort: "time_desc",
    },
    true,
    (next) => {
      state = next;
    },
  );
  t.after(() => feed.close());
  feed.start();
  await until(() => feed.ready);
  assert.equal(state!.orders.length, 100);
  feed.loadMore();
  await until(() => state!.orders.length === 200 && !state!.loadingMore);
  assert.equal(bodies[1].range.start, key(1200));
  assert.equal(
    state!.orders.every((r) => Number(r.price) >= 10001),
    true,
    "Expired and fresh snapshots must not be mixed",
  );
  assert.equal(new Set(state!.orders.map((r) => r.id)).size, 200);
  feed.loadMore();
  await until(() => state!.orders.length === 220);
  assert.equal(state!.hasMore, false);
  feed.close();
  await tick();
  assert.deepEqual(released, ["lease1", "lease2"]);
  assert.equal(
    bodies.every((q) => q.limit === 100 && q.navigation === undefined),
    true,
  );
});

test("closed paused history releases a late snapshot without publishing stale rows", async (t) => {
  let finish!: () => void, state: FeedState;
  const pending = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const released: string[] = [];
  t.mock.method(globalThis, "fetch", async (_path: any, init: RequestInit) => {
    if (init.method === "DELETE") {
      released.push(decodeURIComponent(String(_path).split("/").at(-1)!));
      return new Response(null, { status: 204 });
    }
    await pending;
    return new Response(
      JSON.stringify({
        ...page(
          { range: { start: null, end: null }, limit: 100 } as OrderQuery,
          [row(0)],
        ),
        snapshot: "late",
      }),
    );
  });
  const feed = createOrderFeed(
    { source: "history", filters: query.filters },
    true,
    (next) => {
      state = next;
    },
  );
  feed.start();
  const before = state!;
  feed.close();
  finish();
  await tick();
  await tick();
  assert.equal(state!, before);
  assert.deepEqual(released, ["late"]);
});

test("capacity recovery waits for socket backoff and remembers the visible anchor", async (t) => {
  const f = fixture(t);
  await f.start();
  const retry = t.mock.method(liveSocket, "retry", () =>
    assert.fail("Controller bypassed socket backoff"),
  );
  f.failWatch();
  f.feed.setVisibleRange(50, 70, 50);
  assert.equal(f.commands.length, 1);
  assert.equal(f.queries.length, 0);
  assert.equal(retry.mock.callCount(), 0);
  assert.equal(f.remembered.params.range.start, row(30).key);
  assert.ok(f.state.error);
  f.reconnect();
  await tick();
  assert.equal(f.state.error, "");
});

test("delayed pages never publish an older version of a watched listing", async (t) => {
  const f = fixture(t);
  await f.start();
  const stale = page(
    {
      ...query,
      source: "asks",
      limit: 100,
      range: { start: key(1160), end: null },
    } as OrderQuery,
    f.rows,
  );
  let resolve!: (result: any) => void;
  t.mock.method(
    liveSocket,
    "request",
    () =>
      new Promise((r) => {
        resolve = r;
      }),
  );
  f.feed.loadMore();
  const updated = { ...row(100), key: key(1), price: "0.5" };
  f.setRows([updated, ...f.rows.filter((r) => r.id !== "100")]);
  f.deliver();
  resolve(stale);
  await until(() => !f.state.loadingMore);
  assert.equal(f.state.orders.find((r) => r.id === "100")?.price, "0.5");
  assert.ok(
    f.states.every(
      (s) => !s.orders.some((r) => r.id === "100" && r.price !== "0.5"),
    ),
  );
  assert.equal(f.commands.length, 1);
});

test("expired paused snapshots rebuild every visited row atomically", async (t) => {
  const f = fixture(t, true);
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 200);
  f.setRows(
    f.rows.map((r) => ({ ...r, price: String(Number(r.price) + 10000) })),
  );
  f.fail(new ApiFailure("restart_read", "expired"));
  f.feed.loadMore();
  await until(() => f.state.orders.length === 250 && !f.state.loadingMore);
  assert.ok(f.state.orders.every((r) => Number(r.price) >= 10001));
  assert.ok(
    f.states.every(
      (s) =>
        s.orders.every((r) => Number(r.price) < 10000) ||
        s.orders.every((r) => Number(r.price) >= 10001),
    ),
  );
  assert.equal(f.commands.length, 0);
});

test("half-open bounds exclude the end and allow empty equal-bound ranges", () => {
  const rows = [row(0), row(1), row(2)];
  const q = {
    ...query,
    source: "asks",
    limit: 100,
    range: { start: row(0).key, end: row(1).key },
  } as OrderQuery;
  assert.deepEqual(
    page(q, rows).data.map((r) => r.id),
    ["0"],
  );
  assert.deepEqual(
    page({ ...q, range: { start: row(1).key, end: row(1).key } }, rows).data,
    [],
  );
});

test("freezing cached islands fills gaps without truncating the visited tail", async (t) => {
  const old = Array.from({ length: 250 }, (_, i) => row(i));
  const fresh = Array.from({ length: 200 }, (_, i) => ({
    ...row(10000 + i),
    key: key(i + 1),
  }));
  const cache = new LoadedOrders();
  cache.merge({ data: old, range: { start: null, end: null } });
  cache.merge(page({ ...query, limit: 80 }, [...fresh, ...old]), {
    start: null,
    end: null,
  });
  assert.equal(cache.rows.length, 330);
  const queries: OrderQuery[] = [];
  t.mock.method(globalThis, "fetch", async (_url, init) => {
    if (init?.method === "DELETE") return new Response();
    const q = JSON.parse(String(init?.body));
    queries.push(q);
    return new Response(
      JSON.stringify({ ...page(q, [...fresh, ...old]), snapshot: "lease" }),
    );
  });
  let state: FeedState | undefined;
  const feed = createOrderFeed(query, true, (next) => (state = next), {
    cache,
  });
  t.after(() => feed.close());
  feed.start();
  await until(() => state?.status === "Paused");
  assert.equal(state?.orders.length, 450);
  assert.equal(state?.orders.at(-1)?.id, old.at(-1)?.id);
  assert.equal(state?.hasMore, false);
  assert.equal(queries.length, 5);
});

test("retired collection sources ignore late frames and cannot restart a replacement", (t) => {
  let receive: (frame: any) => void = () => {};
  let results = 0;
  const subscribe = t.mock.method(
    liveSocket,
    "subscribe",
    (_command, callback) => {
      receive = (frame) => callback(frame, _command);
      return () => {};
    },
  );
  const source = new LiveRanges({
    result: () => results++,
    status: () => {},
    error: () => assert.fail("Late error"),
  });
  const q = { ...query, source: "asks", limit: 80 } as OrderQuery;
  source.watch(q);
  source.close();
  receive({
    type: "orders.snapshot",
    id: "offers",
    sequence: 0,
    data: [row(0)],
    range: { start: null, end: null },
  });
  source.watch({ ...q, filters: { ...q.filters, collection_id: "other" } });
  assert.equal(results, 0);
  assert.equal(subscribe.mock.callCount(), 1);
});

test("a pending page cannot clear a terminal watch error or bypass its retry backoff", async (t) => {
  const f = fixture(t);
  await f.start();
  const result = page(
    {
      ...query,
      source: "asks",
      limit: 100,
      range: { start: key(1160), end: null },
    } as OrderQuery,
    f.rows,
  );
  let resolve!: (value: any) => void;
  t.mock.method(
    liveSocket,
    "request",
    () =>
      new Promise((r) => {
        resolve = r;
      }),
  );
  f.feed.loadMore();
  f.failWatch();
  resolve(result);
  await until(() => !f.state.loadingMore);
  assert.ok(f.state.error);
  f.feed.setVisibleRange(120, 140, 120);
  t.mock.timers.tick(80);
  assert.equal(f.commands.length, 1);
  f.reconnect();
  await tick();
  assert.equal(f.state.error, "");
});

test("an exclusive viewport end does not restart a covering watch", async (t) => {
  const f = fixture(t);
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180);
  f.feed.setVisibleRange(0, 80, 0);
  t.mock.timers.tick(80);
  await tick();
  assert.equal(
    f.commands.length,
    1,
    "Row 80 is outside [0, 80) and must not expand the watch",
  );
});

test("empty filtered pages continue past cached rows despite viewport measurements", async (t) => {
  const f = fixture(t);
  await f.start();
  const reads: OrderQuery[] = [];
  t.mock.method(liveSocket, "request", async (call: any) => {
    const q = call.params;
    reads.push(q);
    return reads.length === 1
      ? { data: [], range: { start: q.range.start, end: key(1300) } }
      : page(q, f.rows);
  });
  f.feed.loadMore();
  await until(() => !f.state.loadingMore);
  f.feed.setVisibleRange(0, 20, 0);
  t.mock.timers.tick(80);
  await until(() => f.state.orders.length === 180 && !f.state.loadingMore);
  assert.equal(reads.length, 2);
  assert.equal(reads[1].range!.start, key(1300));
  assert.equal(f.state.hasMore, false);
});

test("a manual page supersedes an already scheduled empty scan", async (t) => {
  const f = fixture(t);
  await f.start();
  let reads = 0;
  t.mock.method(liveSocket, "request", async (call: any) => {
    reads++;
    return reads === 1
      ? { data: [], range: { start: call.params.range.start, end: key(1300) } }
      : page(call.params, f.rows);
  });
  f.feed.loadMore();
  await until(() => !f.state.loadingMore);
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180 && !f.state.loadingMore);
  t.mock.timers.tick(80);
  await tick();
  assert.equal(reads, 2, "The retired continuation must not run again");
});

test("reconnect rechecks a formerly empty region instead of skipping backfilled rows", async (t) => {
  const f = fixture(t);
  await f.start();
  let calls = 0;
  t.mock.method(liveSocket, "request", async (call: any) =>
    ++calls === 1
      ? { data: [], range: { start: call.params.range.start, end: key(2000) } }
      : page(call.params, f.rows),
  );
  f.feed.loadMore();
  await until(() => !f.state.loadingMore);
  assert.equal(f.feed.bookmark.cache?.unread?.start, key(2000));
  f.reconnect();
  await tick();
  assert.equal(f.feed.bookmark.cache?.unread?.start, key(1160));
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180 && !f.state.loadingMore);
  assert.equal(
    f.state.orders.some((row) => row.id === "150"),
    true,
  );
});

test("a reconnect reaching the tail cancels the need for a pending page retry", async (t) => {
  const f = fixture(t);
  await f.start();
  f.fail(new ApiFailure("unavailable", "Connection lost"));
  f.feed.loadMore();
  await until(() => !!f.state.error);
  f.setRows(f.rows.slice(0, 50));
  f.reconnect();
  await tick();
  assert.equal(f.state.hasMore, false);
  t.mock.timers.tick(2000);
  await tick();
  assert.equal(
    f.queries.length,
    1,
    "Do not replay a page after the new baseline reached the tail",
  );
});

test("page coverage advances strictly and stays inside the requested range", () => {
  const requested = { start: key(1000), end: key(2000) };
  const read = (start: string | null, end: string | null) => ({
    data: [],
    range: { start, end },
  });
  assert.equal(
    checkedRange(read(key(1000), key(2000)), requested).range.end,
    key(2000),
  );
  for (const range of [
    read(key(900), key(1500)),
    read(key(1000), key(1000)),
    read(key(1000), key(999)),
    read(key(1000), key(2100)),
    read(key(1000), null),
  ])
    assert.throws(() => checkedRange(range, requested));
  assert.deepEqual(
    checkedRange(read(key(1000), key(1000)), {
      start: key(1000),
      end: key(1000),
    }).data,
    [],
  );
});

test("replacement baselines cancel pending pages before stale tail coverage can commit", async (t) => {
  const f = fixture(t);
  await f.start();
  let resolve!: (value: any) => void;
  let signal!: AbortSignal;
  const reads: OrderQuery[] = [];
  t.mock.method(liveSocket, "request", (call: any, stop: AbortSignal) => {
    reads.push(call.params);
    if (reads.length === 1) {
      signal = stop;
      return new Promise((r) => {
        resolve = r;
      });
    }
    return Promise.resolve(page(call.params, f.rows));
  });
  f.feed.loadMore();
  f.feed.setVisibleRange(60, 80, 60);
  f.reconnect();
  await tick();
  assert.equal(signal.aborted, true);
  const freshEnd = f.feed.bookmark.cache?.unread?.start;
  assert.ok(freshEnd > key(1160));
  resolve({ data: [], range: { start: reads[0].range!.start, end: null } });
  await until(() => !f.state.loadingMore);
  assert.equal(f.feed.bookmark.cache?.unread?.start, freshEnd);
  t.mock.timers.tick(80);
  await until(() => reads.length === 2 && !f.state.loadingMore);
  assert.equal(reads[1].range!.start, freshEnd);
});

test("live updates do not clear an outstanding pagination failure", async (t) => {
  const f = fixture(t);
  await f.start();
  f.fail(new ApiFailure("unavailable", "Page unavailable"));
  f.feed.loadMore();
  await until(() => !!f.state.error);
  f.setRows(f.rows.map((r) => (r.id === "0" ? { ...r, price: "0.5" } : r)));
  f.deliver();
  await tick();
  assert.equal(f.state.error, "Page unavailable");
  t.mock.timers.tick(2000);
  await until(() => f.state.orders.length === 180 && !f.state.loadingMore);
  assert.equal(f.state.error, "");
});

test("history initializes with one live watch and keeps its execution period through pagination and reconnect", async (t) => {
  const period = {
    from: "2026-11-18T00:00:00Z",
    until: "2026-11-19T00:00:00Z",
  };
  const f = fixture(t, false, {
    source: "history",
    filters: query.filters,
    sort: "time_desc",
    period,
  });
  await f.start();
  assert.equal(f.commands.length, 1);
  assert.equal(
    f.queries.length,
    0,
    "History must not read a snapshot before watching",
  );
  assert.equal(f.commands[0].params.source, "history");
  assert.deepEqual(f.commands[0].params.period, period);
  assert.equal(f.state.status, "Live");
  assert.ok(f.state.orders.every((row) => row.kind === "executed"));
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180 && !f.state.loadingMore);
  assert.equal(f.queries[0].source, "history");
  assert.deepEqual(f.queries[0].period, period);
  assert.equal(f.queries[0].view, undefined);
  const fresh = { ...historyRow(999), id: "new-execution", key: key(999) };
  const late = { ...historyRow(1000), id: "late-backfill", key: key(1021) };
  f.setRows([fresh, ...f.rows, late].sort((a, b) => (a.key < b.key ? -1 : 1)));
  f.deliver();
  assert.equal(f.state.orders[0].id, "new-execution");
  assert.ok(f.state.orders.some((row) => row.id === "late-backfill"));
  assert.ok(
    f.state.orders.some((row) => row.id === "179"),
    "Previously loaded history stays available",
  );
  assert.equal(
    new Set(f.state.orders.map((row) => row.id)).size,
    f.state.orders.length,
  );
  f.feed.setVisibleRange(120, 135, 128);
  t.mock.timers.tick(80);
  await until(() => f.commands.length > 1);
  f.reconnect();
  await tick();
  await tick();
  assert.equal(f.state.status, "Live");
  assert.equal(f.commands.at(-1).params.source, "history");
  assert.deepEqual(f.commands.at(-1).params.period, period);
  assert.ok(f.state.orders.some((row) => row.id === "new-execution"));
  assert.equal(
    new Set(f.state.orders.map((row) => row.id)).size,
    f.state.orders.length,
  );
  assert.equal(
    f.state.activity.size,
    0,
    "A reconnect baseline must not replay freshness ribbons",
  );
});

test("closing live history cancels its page and ignores late results without creating a snapshot lease", async (t) => {
  const f = fixture(t, false, {
    source: "history",
    filters: query.filters,
    sort: "time_desc",
  });
  await f.start();
  let finish!: () => void;
  f.hold(
    new Promise<void>((resolve) => {
      finish = resolve;
    }),
  );
  f.feed.loadMore();
  await until(() => f.queries.length === 1);
  f.feed.close();
  const last = f.states.at(-1);
  assert.ok(f.signals[0].aborted);
  finish();
  await tick();
  await tick();
  assert.equal(f.states.at(-1), last);
  assert.equal(f.releases.length, 0);
});

test("empty history stays subscribed and displays its first execution without polling", async (t) => {
  const f = fixture(t, false, {
    source: "history",
    filters: query.filters,
    sort: "time_desc",
  });
  f.setRows([]);
  await f.start();
  assert.equal(f.state.orders.length, 0);
  assert.equal(f.state.hasMore, false);
  f.setRows([historyRow(0)]);
  f.deliver();
  assert.equal(f.state.orders.length, 1);
  assert.equal(f.state.orders[0].kind, "executed");
  assert.equal(f.state.activity.size, 1);
  assert.equal(f.queries.length, 0);
  assert.equal(f.commands.length, 1);
});

for (const interruption of ["reconnect", "live"] as const)
  test(`${interruption} recovers a large execution burst without losing cached history or skipping unread rows`, async (t) => {
    const f = fixture(t, false, {
      ...query,
      source: "history",
      sort: "time_desc",
    });
    await f.start();
    f.feed.loadMore();
    await until(() => f.state.orders.length === 180);
    f.feed.loadMore();
    await until(() => f.state.orders.length === 250 && !f.state.loadingMore);
    const previous = f.rows;
    const fresh = Array.from({ length: 200 }, (_, i) => ({
      ...historyRow(10000 + i),
      id: `fresh-${i}`,
      key: key(i + 1),
    }));
    f.setRows([...fresh, ...previous]);
    if (interruption === "live") f.deliver();
    else f.reconnect();
    assert.equal(f.state.error, "");
    await tick();
    assert.equal(f.state.orders.length, 330);
    assert.equal(
      f.state.hasMore,
      true,
      "A known tail cannot hide a gap before cached rows",
    );
    assert.ok(f.state.orders.some((row) => row.id === "249"));
    const before = f.queries.length;
    f.feed.loadMore();
    await until(() => f.state.orders.length === 430 && !f.state.loadingMore);
    assert.deepEqual(f.queries[before].range, {
      start: key(81),
      end: previous[0].key,
    });
    f.feed.loadMore();
    await until(() => f.state.orders.length === 450 && !f.state.loadingMore);
    assert.equal(f.state.hasMore, false);
    assert.equal(new Set(f.state.orders.map((row) => row.id)).size, 450);
    assert.equal(
      f.queries.length - before,
      2,
      "Read only the missing 120 rows, not the cached 250",
    );
  });

test("load-more during reconnect waits for its baseline and issues one current page", async (t) => {
  const f = fixture(t, false, {
    ...query,
    source: "history",
    sort: "time_desc",
  });
  await f.start();
  f.reconnect();
  f.feed.loadMore();
  assert.equal(
    f.queries.length,
    0,
    "Do not enqueue a page before watch initialization",
  );
  await until(() => f.state.orders.length === 180 && !f.state.loadingMore);
  assert.equal(f.queries.length, 1);
  assert.equal(f.signals[0].aborted, false);
});

test("market availability cannot label a failed or reconnecting history subscription live", async (t) => {
  const f = fixture(t, false, {
    ...query,
    source: "history",
    sort: "time_desc",
  });
  await f.start();
  const market = (liveSocket.watchStatus as any).mock.calls[0].arguments[0];
  f.failWatch();
  const error = f.state.error;
  market("delayed");
  market("available");
  assert.equal(f.state.status, "Unavailable");
  assert.equal(f.state.error, error);
  f.reconnect();
  market("available");
  assert.equal(f.state.status, "Reconnecting");
  await tick();
  assert.equal(f.state.status, "Live");
});

test("retiring a history feed discards reconnect pagination intent", async (t) => {
  const f = fixture(t, false, {
    ...query,
    source: "history",
    sort: "time_desc",
  });
  await f.start();
  f.reconnect();
  f.feed.loadMore();
  f.feed.close();
  const before = f.states.at(-1);
  await tick();
  t.mock.timers.tick(2000);
  await tick();
  assert.equal(f.queries.length, 0);
  assert.equal(f.states.at(-1), before);
});

test("scrolling across an unread history gap fills it without watching across unknown density", async (t) => {
  const f = fixture(t, false, {
    ...query,
    source: "history",
    sort: "time_desc",
  });
  await f.start();
  f.feed.loadMore();
  await until(() => f.state.orders.length === 180);
  f.feed.loadMore();
  await until(() => f.state.orders.length === 250);
  const old = f.rows;
  f.setRows([
    ...Array.from({ length: 200 }, (_, i) => ({
      ...historyRow(i + 10000),
      id: `fresh-${i}`,
      key: key(i + 1),
    })),
    ...old,
  ]);
  f.reconnect();
  await tick();
  f.feed.setVisibleRange(70, 100, 80);
  t.mock.timers.tick(80);
  await until(() => f.state.orders.length === 430 && !f.state.loadingMore);
  assert.equal(f.queries.at(-1)?.range?.end, old[0].key);
  assert.equal(f.state.error, "");
  assert.equal(
    f.commands.length,
    1,
    "A gap needs a finite read, not a broad watch which exceeds capacity",
  );
});
