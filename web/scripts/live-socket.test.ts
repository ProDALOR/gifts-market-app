import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { LiveSocket } from "../src/live-socket.ts";
import { ApiFailure } from "../src/api-error.ts";
function setup(t: TestContext) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  class Socket {
    static all: Socket[] = [];
    static OPEN = 1;
    readyState = 0;
    sent: any[] = [];
    closed = false;
    onopen?: () => void;
    onclose?: () => void;
    onerror?: () => void;
    onmessage?: (event: { data: string }) => void;
    constructor() {
      Socket.all.push(this);
    }
    send(value: string) {
      this.sent.push(JSON.parse(value));
    }
    open() {
      this.readyState = 1;
      this.onopen?.();
    }
    close() {
      this.readyState = 3;
      this.closed = true;
      this.onclose?.();
    }
    receive(value: unknown) {
      this.onmessage?.({ data: JSON.stringify(value) });
    }
    commands(type: string) {
      return this.sent.filter((value) => value.type === type);
    }
  }
  for (const [name, value] of Object.entries({
    WebSocket: Socket,
    location: { protocol: "https:", host: "test" },
  })) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, { configurable: true, value });
    t.after(() =>
      previous
        ? Object.defineProperty(globalThis, name, previous)
        : Reflect.deleteProperty(globalThis, name),
    );
  }
  return { Socket, live: new LiveSocket(() => 0.5) };
}
const catalog = (id = "catalog") => ({
  type: "catalog.watch" as const,
  id,
  collection_ids: ["gift"],
});
const versions = { directory: "d", collections: { gift: "v" } };
const call = {
  method: "valuation.query" as const,
  params: {
    target: { kind: "gift" as const, gift: "Gift-1" },
    currency_id: "GRAM",
    strategies: ["gift_floor"],
  },
};
const report = {
  target: {
    kind: "gift",
    gift: {
      id: "1",
      collection_id: "gift",
      number: 1,
      traits: { model: null, backdrop: null, pattern: null },
    },
  },
  currency_id: "GRAM",
  evaluated_at: "2026-11-18T12:00:00Z",
  stale: false,
  results: [
    {
      strategy: "gift_floor",
      data: {},
      revision: "r1",
    },
  ],
};
const result = (id: string) => ({
  type: "result",
  id,
  method: call.method,
  data: report,
});

test("replacement, updates and reconnects use fresh identities and ignore delayed frames", (t) => {
  const { Socket, live } = setup(t);
  let updates = 0;
  const old = live.subscribe(catalog(), () =>
    assert.fail("Replaced subscriber"),
  );
  const first = Socket.all[0];
  first.open();
  const initial = first.commands("catalog.watch")[0].id;
  const stop = live.subscribe(catalog(), (frame) => {
    assert.equal(frame.id, "catalog");
    updates++;
  });
  old();
  const replaced = first.commands("catalog.watch").at(-1).id;
  assert.notEqual(initial, replaced);
  first.receive({ type: "catalog.versions", id: initial, versions });
  assert.equal(updates, 0);
  first.receive({ type: "catalog.versions", id: replaced, versions });
  assert.equal(updates, 1);
  const stopOrders = live.subscribe(catalog("orders"), () => {});
  live.update({ ...catalog(), collection_ids: ["other"] });
  const updated = first.commands("catalog.watch").at(-1).id;
  assert.notEqual(updated, replaced);
  const count = first.sent.length;
  live.update({ ...catalog(), collection_ids: ["other"] });
  assert.equal(first.sent.length, count);
  stopOrders();
  assert.equal(first.closed, false);
  first.close();
  t.mock.timers.tick(1000);
  const second = Socket.all[1];
  second.open();
  const reconnected = second.commands("catalog.watch")[0].id;
  assert.notEqual(updated, reconnected);
  second.receive({ type: "catalog.versions", id: updated, versions });
  assert.equal(updates, 1);
  first.receive({ type: "catalog.versions", id: reconnected, versions });
  assert.equal(updates, 1);
  second.receive({ type: "catalog.versions", id: reconnected, versions });
  assert.equal(updates, 2);
  stop();
  assert.equal(second.closed, true);
  t.mock.timers.tick(10000);
  assert.equal(Socket.all.length, 2);
});

test("terminal errors retire old identities and retry only their subscription", (t) => {
  const { Socket, live } = setup(t),
    errors: string[] = [];
  const stop = live.subscribe(catalog(), (f) => {
    if (f.type === "error") errors.push(f.error.code);
  });
  const other = live.subscribe(catalog("other"), () => {});
  t.after(() => {
    stop();
    other();
  });
  const socket = Socket.all[0];
  socket.open();
  const current = () =>
    socket
      .commands("catalog.watch")
      .filter((c) => c.collection_ids[0] === "gift")[0];
  const fail = (code: string) =>
    socket.receive({
      type: "error",
      id: socket.commands("catalog.watch").at(-1).id,
      error: { code, message: "Failed" },
    });
  // Catalog is the first operation, other remains healthy.
  socket.receive({
    type: "error",
    id: current().id,
    error: { code: "capacity_exceeded", message: "Busy" },
  });
  t.mock.timers.tick(1000);
  assert.equal(socket.commands("catalog.watch").length, 3);
  fail("unavailable");
  t.mock.timers.tick(1999);
  assert.equal(socket.commands("catalog.watch").length, 3);
  t.mock.timers.tick(1);
  assert.equal(socket.commands("catalog.watch").length, 4);
  fail("invalid_query");
  t.mock.timers.tick(15000);
  assert.equal(socket.commands("catalog.watch").length, 4);
  live.retry("catalog");
  assert.equal(socket.commands("catalog.watch").length, 5);
  fail("unavailable");
  socket.receive({
    type: "catalog.versions",
    id: socket.commands("catalog.watch").at(-1).id,
    versions,
  });
  t.mock.timers.tick(1000);
  assert.equal(
    socket.commands("catalog.watch").length,
    6,
    "late terminal frames cannot cancel retries",
  );
  socket.receive({
    type: "catalog.versions",
    id: socket.commands("catalog.watch").at(-1).id,
    versions,
  });
  t.mock.timers.tick(15000);
  assert.equal(socket.commands("catalog.watch").length, 6);
  assert.equal(
    socket.commands("cancel").length,
    0,
    "terminal operations need no cancellation",
  );
  assert.equal(errors.includes("invalid_query"), true);
  assert.equal(socket.closed, false);
});

test("requests resolve out of order and cancellation ignores late results without interrupting subscriptions", async (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () => {});
  t.after(stop);
  const abort = new AbortController();
  const one = live.request(call, abort.signal),
    two = live.request(call);
  const rejected = assert.rejects(one, { name: "AbortError" });
  const socket = Socket.all[0];
  socket.open();
  const [a, b] = socket.commands("request");
  socket.receive(result(b.id));
  assert.deepEqual(await two, report);
  abort.abort();
  await rejected;
  assert.equal(socket.commands("cancel").at(-1).id, a.id);
  socket.receive(result(a.id));
  assert.equal(socket.closed, false);
  const three = live.request(call);
  const c = socket.commands("request").at(-1);
  socket.receive({
    type: "error",
    id: c.id,
    error: {
      code: "not_found",
      message: "Missing",
    },
  });
  await assert.rejects(three, (e: unknown) => {
    assert.ok(e instanceof ApiFailure);
    assert.equal(e.code, "not_found");
    assert.equal(Object.hasOwn(e, "details"), false);
    return true;
  });
  assert.equal(Socket.all.length, 1);
});

test("queued cancellation sends no request and an idle socket closes", async (t) => {
  const { Socket, live } = setup(t),
    abort = new AbortController();
  const promise = live.request(call, abort.signal);
  const rejected = assert.rejects(promise, { name: "AbortError" });
  abort.abort();
  await rejected;
  assert.equal(Socket.all[0].closed, true);
  assert.equal(Socket.all[0].sent.length, 0);
  Socket.all[0].open();
  assert.equal(Socket.all[0].sent.length, 0);
});

test("disconnect rejects requests once and reconnects only subscriptions", async (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () => {});
  t.after(stop);
  const promise = live.request(call);
  const rejected = assert.rejects(promise, { code: "unavailable" });
  const first = Socket.all[0];
  first.open();
  first.close();
  await rejected;
  t.mock.timers.tick(1000);
  const second = Socket.all[1];
  second.open();
  assert.equal(second.commands("request").length, 0);
  assert.equal(second.commands("catalog.watch").length, 1);
});

test("stalled handshakes expire, and releasing the last observer cancels reconnects", async (t) => {
  const { Socket, live } = setup(t);
  const stop = live.watchStatus(() => {});
  const pending = live.request(call);
  const rejected = assert.rejects(pending, { code: "unavailable" });
  const first = Socket.all[0];
  t.mock.timers.tick(9999);
  assert.equal(first.closed, false);
  t.mock.timers.tick(1);
  await rejected;
  assert.equal(first.closed, true);
  first.open();
  assert.equal(first.sent.length, 0, "retired socket callbacks are detached");
  t.mock.timers.tick(1000);
  const second = Socket.all[1];
  second.open();
  assert.equal(
    second.commands("request").length,
    0,
    "requests are not replayed",
  );
  t.mock.timers.tick(10000);
  assert.equal(second.closed, false, "opening clears the handshake deadline");
  stop();
  assert.equal(second.closed, true);
  t.mock.timers.tick(60000);
  assert.equal(Socket.all.length, 2);
});

test("cancelling requests queued during reconnect sends no stale cancellation", async (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () => {});
  const first = Socket.all[0];
  first.open();
  first.close();
  const abort = new AbortController();
  const pending = live.request(call, abort.signal);
  const rejected = assert.rejects(pending, { name: "AbortError" });
  abort.abort();
  await rejected;
  t.mock.timers.tick(1000);
  const second = Socket.all[1];
  second.open();
  assert.equal(second.commands("request").length, 0);
  assert.equal(second.commands("cancel").length, 0);
  assert.equal(second.commands("catalog.watch").length, 1);
  stop();
});

test("pending request budget and timeout release all work", async (t) => {
  const { Socket, live } = setup(t);
  const promises = Array.from({ length: 8 }, () => live.request(call));
  const rejected = promises.map((p) =>
    assert.rejects(p, { code: "timed_out" }),
  );
  await assert.rejects(live.request(call), { code: "capacity_exceeded" });
  const socket = Socket.all[0];
  socket.open();
  t.mock.timers.tick(35000);
  await Promise.all(rejected);
  assert.equal(socket.commands("cancel").length, 8);
  assert.equal(socket.closed, true);
});

test("malformed frames fail pending requests and recover subscriptions without throwing", async (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () => {});
  t.after(stop);
  const promise = live.request(call);
  const rejected = assert.rejects(promise, { code: "unavailable" });
  const socket = Socket.all[0];
  socket.open();
  socket.receive({ type: "page", id: "op.1", page: { data: null } });
  await rejected;
  assert.equal(socket.closed, true);
  t.mock.timers.tick(1000);
  assert.equal(Socket.all.length, 2);
});

test("a valid frame for the wrong operation kind is rejected", (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () => assert.fail("Wrong channel"));
  t.after(stop);
  const socket = Socket.all[0];
  socket.open();
  socket.receive(result(socket.sent[0].id));
  assert.equal(socket.closed, true);
});

test("unsubscribing inside an error callback leaves no delayed retry", (t) => {
  const { Socket, live } = setup(t);
  let stop = () => {};
  stop = live.subscribe(catalog(), () => stop());
  const socket = Socket.all[0];
  socket.open();
  socket.receive({
    type: "error",
    id: socket.sent[0].id,
    error: { code: "unavailable", message: "Stopped" },
  });
  t.mock.timers.tick(60000);
  assert.equal(socket.closed, true);
  assert.equal(Socket.all.length, 1);
  assert.equal(socket.commands("catalog.watch").length, 1);
});

test("resume anchors do not suppress navigation and reconnect uses the latest visible position", (t) => {
  const { Socket, live } = setup(t);
  const command = {
    type: "orders.watch" as const,
    id: "offers",
    params: {
      filters: { collection_id: "gift", currency_id: "GRAM" },
      range: { start: null as string | null, end: null },
      limit: 80,
    },
  };
  const stop = live.subscribe(command, () => {});
  t.after(stop);
  const first = Socket.all[0];
  first.open();
  const next = {
    ...command,
    params: { ...command.params, range: { start: "visible", end: null } },
  };
  live.remember(next);
  assert.equal(first.commands("orders.watch").length, 1);
  live.update(next);
  assert.equal(first.commands("orders.watch").length, 2);
  live.remember({
    ...next,
    params: { ...next.params, range: { start: "latest", end: null } },
  });
  first.close();
  t.mock.timers.tick(1000);
  const second = Socket.all[1];
  second.open();
  assert.equal(second.commands("orders.watch")[0].params.range.start, "latest");
});

test("command rejections do not complete or cancel the original request", async (t) => {
  const { Socket, live } = setup(t);
  let rejected = 0;
  live.onCommandError = () => rejected++;
  const promise = live.request(call);
  const socket = Socket.all[0];
  socket.open();
  const id = socket.commands("request")[0].id;
  socket.receive({
    type: "command_error",
    id,
    error: { code: "invalid_query", message: "duplicate operation ID" },
  });
  assert.equal(rejected, 1);
  assert.equal(socket.commands("cancel").length, 0);
  assert.equal(socket.closed, false);
  socket.receive(result(id));
  assert.deepEqual(await promise, report);
});

test("correlated validation errors fail requests immediately without reconnecting", async (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () => {});
  t.after(stop);
  const pending = live.request(call);
  const rejected = assert.rejects(pending, { code: "invalid_query" });
  const socket = Socket.all[0];
  socket.open();
  socket.receive({
    type: "error",
    id: socket.commands("request")[0].id,
    error: { code: "invalid_query", message: "Invalid parameters" },
  });
  await rejected;
  t.mock.timers.tick(60000);
  assert.equal(socket.closed, false);
  assert.equal(Socket.all.length, 1);
  assert.equal(socket.commands("cancel").length, 0);
});

test("malformed command rejections leave pending requests and subscriptions running", async (t) => {
  const { Socket, live } = setup(t);
  let updates = 0,
    rejections = 0;
  const stop = live.subscribe(catalog(), () => updates++);
  live.onCommandError = (frame) => {
    assert.equal(frame.id, "");
    rejections++;
  };
  const pending = live.request(call);
  const socket = Socket.all[0];
  socket.open();
  socket.receive({
    type: "command_error",
    id: "",
    error: { code: "invalid_query", message: "Invalid command" },
  });
  assert.equal(socket.closed, false);
  assert.equal(rejections, 1);
  assert.equal(updates, 0);
  socket.receive({
    type: "catalog.versions",
    id: socket.commands("catalog.watch")[0].id,
    versions,
  });
  socket.receive(result(socket.commands("request")[0].id));
  assert.equal(updates, 1);
  assert.deepEqual(await pending, report);
  assert.equal(socket.commands("cancel").length, 0);
  stop();
});

test("retrying inside a terminal error callback starts one fresh operation", (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), (frame) => {
    if (frame.type === "error") live.retry("catalog");
  });
  const socket = Socket.all[0];
  socket.open();
  const old = socket.commands("catalog.watch")[0].id;
  socket.receive({
    type: "error",
    id: old,
    error: { code: "unavailable", message: "Retry" },
  });
  const current = socket.commands("catalog.watch").at(-1).id;
  assert.notEqual(current, old);
  assert.equal(socket.commands("cancel").length, 0);
  t.mock.timers.tick(60000);
  assert.equal(socket.commands("catalog.watch").length, 2);
  stop();
});

test("uncorrelated operation errors are invalid and cannot reach live subscriptions", async (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () =>
    assert.fail("Invalid frames must not reach subscribers"),
  );
  t.after(stop);
  const pending = live.request(call);
  const rejected = assert.rejects(pending, { code: "unavailable" });
  const socket = Socket.all[0];
  socket.open();
  socket.receive({
    type: "error",
    id: "",
    error: { code: "timed_out", message: "Invalid uncorrelated error" },
  });
  await rejected;
  assert.equal(socket.closed, true);
  assert.equal(socket.commands("cancel").length, 0);
});

test("one connection status stream is shared, replayed and released independently", (t) => {
  const { Socket, live } = setup(t);
  const states: string[] = [];
  const a = live.watchStatus((status) => states.push(status));
  const socket = Socket.all[0];
  socket.open();
  socket.receive({
    type: "market.status",
    status: "available",
  });
  const b = live.watchStatus((status) => states.push(`b:${status}`));
  assert.equal(Socket.all.length, 1);
  assert.deepEqual(states, ["unavailable", "available", "b:available"]);
  a();
  assert.equal(socket.closed, false);
  socket.onerror?.();
  assert.equal(states.at(-1), "b:unavailable");
  t.mock.timers.tick(1000);
  assert.equal(Socket.all.length, 2);
  b();
  assert.equal(Socket.all[1].closed, true);
  t.mock.timers.tick(60000);
  assert.equal(Socket.all.length, 2);
});

test("disconnect callbacks can queue requests and replace subscriptions without losing new work", async (t) => {
  const { Socket, live } = setup(t);
  let recovered: Promise<unknown> | undefined;
  let stopReplacement = () => {};
  let updates = 0;
  const stopOld = live.subscribe(catalog(), () => assert.fail("Old listener"));
  let interrupted = false;
  const stopStatus = live.watchStatus((status) => {
    if (status !== "unavailable" || !interrupted) return;
    interrupted = false;
    recovered = live.request(call);
    stopReplacement = live.subscribe(catalog(), () => updates++);
  });
  const oldRequest = live.request(call);
  const rejected = assert.rejects(oldRequest, { code: "unavailable" });
  const first = Socket.all[0];
  first.open();
  first.receive({ type: "market.status", status: "available" });
  interrupted = true;
  first.close();
  await rejected;
  assert.ok(recovered);
  assert.equal(
    Socket.all.length,
    1,
    "callbacks must respect reconnect backoff",
  );
  t.mock.timers.tick(1000);
  assert.equal(Socket.all.length, 2);
  const second = Socket.all[1];
  second.open();
  second.receive({ type: "market.status", status: "available" });
  const request = second.commands("request")[0];
  assert.ok(request, "new request must survive old-connection cleanup");
  assert.equal(second.commands("request").length, 1);
  assert.equal(second.commands("catalog.watch").length, 1);
  first.receive({ type: "market.status", status: "delayed" });
  first.receive(result(request.id));
  assert.equal(live.statusSnapshot().status, "available");
  second.receive(result(request.id));
  assert.deepEqual(await recovered, report);
  second.receive({
    type: "catalog.versions",
    id: second.commands("catalog.watch")[0].id,
    versions,
  });
  assert.equal(updates, 1);
  stopOld();
  stopReplacement();
  stopStatus();
  t.mock.timers.tick(60000);
  assert.equal(Socket.all.length, 2);
  assert.equal(second.closed, true);
});

test("a successful status-only connection resets reconnect backoff", (t) => {
  const { Socket, live } = setup(t);
  const stop = live.watchStatus(() => {});
  Socket.all[0].close();
  t.mock.timers.tick(1000);
  Socket.all[1].close();
  t.mock.timers.tick(2000);
  const connected = Socket.all[2];
  connected.open();
  connected.receive({ type: "market.status", status: "delayed" });
  connected.close();
  t.mock.timers.tick(999);
  assert.equal(Socket.all.length, 3);
  t.mock.timers.tick(1);
  assert.equal(Socket.all.length, 4);
  stop();
});

test("duplicate market status frames do not restart consumers", (t) => {
  const { Socket, live } = setup(t);
  const states: string[] = [];
  const stop = live.watchStatus((status) => states.push(status));
  const socket = Socket.all[0];
  socket.open();
  for (const status of ["delayed", "delayed", "available", "available"]) {
    socket.receive({ type: "market.status", status });
  }
  socket.close();
  assert.deepEqual(states, ["unavailable", "delayed", "available", "unavailable"]);
  assert.equal(live.statusSnapshot().generation, 1);
  stop();
});

test("a market interruption invalidates old estimates through recovery without extra requests", async (t) => {
  const { estimateIsStale } = await import("../src/valuation/freshness.ts");
  const { Socket, live } = setup(t);
  const unsubscribe = live.watchStatus(() => {});
  const socket = Socket.all[0];
  socket.open();
  const publish = (status: string) =>
    socket.receive({ type: "market.status", status });
  publish("available");
  const evaluated = live.statusSnapshot();
  assert.equal(
    estimateIsStale({ stale: false }, evaluated.generation, evaluated),
    false,
  );
  publish("available");
  assert.equal(
    live.statusSnapshot(),
    evaluated,
    "duplicate availability must not rerender subscribers",
  );
  publish("delayed");
  assert.equal(
    estimateIsStale(
      { stale: false },
      evaluated.generation,
      live.statusSnapshot(),
    ),
    true,
  );
  publish("available");
  assert.equal(
    estimateIsStale(
      { stale: false },
      evaluated.generation,
      live.statusSnapshot(),
    ),
    true,
    "recovery cannot make an old estimate current",
  );
  const refreshed = live.statusSnapshot().generation;
  assert.equal(
    estimateIsStale({ stale: false }, refreshed, live.statusSnapshot()),
    false,
  );
  assert.equal(
    estimateIsStale({ stale: true }, refreshed, live.statusSnapshot()),
    true,
  );
  socket.onerror?.();
  assert.equal(
    estimateIsStale({ stale: false }, refreshed, live.statusSnapshot()),
    true,
  );
  assert.equal(socket.commands("request").length, 0);
  unsubscribe();
});

test("order capacity failures retry with increasing socket-owned backoff", (t) => {
  const { Socket, live } = setup(t);
  let errors = 0;
  const stop = live.subscribe(
    {
      type: "orders.watch",
      id: "orders",
      params: {
        filters: { collection_id: "gift", currency_id: "GRAM" },
        limit: 80,
      },
    },
    (frame) => {
      if (frame.type === "error") {
        errors++;
        live.remember({
          type: "orders.watch",
          id: "orders",
          params: {
            filters: { collection_id: "gift", currency_id: "GRAM" },
            limit: 80,
            range: { start: "visible", end: null },
          },
        });
      }
    },
  );
  t.after(stop);
  const socket = Socket.all[0];
  socket.open();
  const fail = () =>
    socket.receive({
      type: "error",
      id: socket.commands("orders.watch").at(-1).id,
      error: { code: "capacity_exceeded", message: "Busy" },
    });
  fail();
  assert.equal(errors, 1);
  assert.equal(socket.commands("orders.watch").length, 1);
  t.mock.timers.tick(999);
  assert.equal(socket.commands("orders.watch").length, 1);
  t.mock.timers.tick(1);
  assert.equal(socket.commands("orders.watch").length, 2);
  assert.equal(
    socket.commands("orders.watch")[1].params.range.start,
    "visible",
  );
  fail();
  t.mock.timers.tick(1999);
  assert.equal(socket.commands("orders.watch").length, 2);
  t.mock.timers.tick(1);
  assert.equal(socket.commands("orders.watch").length, 3);
});

test("frames carry the actual resumed command, including updates while connecting", (t) => {
  const { Socket, live } = setup(t);
  const command = {
    type: "orders.watch" as const,
    id: "orders",
    params: {
      filters: { collection_id: "gift", currency_id: "GRAM" },
      limit: 80,
      range: { start: null as string | null, end: "K9999999" as string | null },
    },
  };
  const received: any[] = [];
  const stop = live.subscribe(command, (_frame, actual) =>
    received.push(actual),
  );
  t.after(stop);
  const first = Socket.all[0];
  first.open();
  live.remember({
    ...command,
    params: { ...command.params, range: { start: "K1000000", end: null } },
  });
  first.close();
  t.mock.timers.tick(1000);
  live.remember({
    ...command,
    params: { ...command.params, range: { start: "K2000000", end: null } },
  });
  const second = Socket.all[1];
  second.open();
  const sent = second.commands("orders.watch")[0];
  second.receive({
    type: "orders.snapshot",
    id: sent.id,
    sequence: 0,
    data: [],
    range: sent.params.range,
  });
  assert.equal(received.length, 1);
  assert.deepEqual(received[0].params.range, { start: "K2000000", end: null });
});

test("generic valuation watches reuse query params, ignore old generations and reconnect with a baseline", (t) => {
  const { Socket, live } = setup(t);
  let updates = 0;
  const command = {
    type: "valuation.watch" as const,
    id: "valuation",
    params: call.params,
  };
  const stop = live.subscribe(command, (frame) => {
    assert.equal(frame.type, "valuation.snapshot");
    updates++;
  });
  t.after(stop);
  const first = Socket.all[0];
  first.open();
  const old = first.commands("valuation.watch")[0];
  assert.deepEqual(old.params, call.params);
  first.receive({ type: "valuation.snapshot", id: old.id, data: report });
  assert.equal(updates, 1);
  live.update({ ...command, params: { ...call.params, currency_id: "XTR" } });
  const updated = first.commands("valuation.watch").at(-1);
  first.receive({ type: "valuation.snapshot", id: old.id, data: report });
  assert.equal(updates, 1);
  first.close();
  t.mock.timers.tick(1000);
  const second = Socket.all[1];
  second.open();
  const baseline = second.commands("valuation.watch")[0];
  assert.notEqual(baseline.id, updated.id);
  assert.equal(baseline.params.currency_id, "XTR");
  first.receive({ type: "valuation.snapshot", id: baseline.id, data: report });
  assert.equal(updates, 1);
  second.receive({
    type: "valuation.snapshot",
    id: baseline.id,
    data: { ...report, currency_id: "XTR" },
  });
  assert.equal(updates, 2);
  stop();
  assert.equal(second.closed, true);
});

for (const type of ["portfolio.snapshot", "portfolio.progress"] as const) {
  test(`${type} cannot be delivered to an unrelated catalog subscription`, (t) => {
    const { Socket, live } = setup(t);
    const stop = live.subscribe(catalog(), () => assert.fail("Wrong channel"));
    t.after(stop);
    const socket = Socket.all[0];
    socket.open();
    const progress = {
      stage: "queued",
      checked: 0,

      valued: 0,
      collectibles: 0,
    };
    socket.receive({
      type,
      id: socket.sent[0].id,
      ...(type === "portfolio.snapshot"
        ? { data: { user_id: 7, refresh_id: 1, progress } }
        : { refresh_id: 1, progress }),
    });
    assert.equal(socket.closed, true);
  });
}

test("feed frames use shared transport, enforce operation kinds and resume empty checkpoints", (t) => {
  const { Socket, live } = setup(t);
  const query = {
    after: null,
    before: null,
    limit: 100,
    include_valuation: true,
    filters: {
      collections: [],
      venues: [],
      currencies: [],
      kinds: [],
      models: [],
      backdrops: [],
      patterns: [],
    },
  };
  const command = { type: "feed.watch" as const, id: "feed", params: query };
  let frames = 0;
  const stop = live.subscribe(command, () => {
    frames++;
    live.remember({ ...command, params: { ...query, after: "b".repeat(32) } });
  });
  const first = Socket.all[0];
  first.open();
  const wire = first.commands("feed.watch")[0].id;
  first.receive({
    type: "feed.snapshot",
    id: wire,
    data: { cursor: "a".repeat(32), events: [], more: false },
  });
  assert.equal(frames, 1);
  first.close();
  t.mock.timers.tick(1000);
  const second = Socket.all.at(-1)!;
  second.open();
  assert.equal(second.commands("feed.watch")[0].params.after, "b".repeat(32));
  stop();
  const end = live.subscribe(catalog(), () =>
    assert.fail("Wrong subscription kind"),
  );
  const socket = Socket.all.at(-1)!;
  socket.open();
  socket.receive({
    type: "feed.events",
    id: socket.commands("catalog.watch")[0].id,
    data: { cursor: "a".repeat(32), events: [], more: false },
  });
  assert.ok(socket.closed);
  end();
});

test("a hidden tab releases the socket after grace and restores only current subscriptions", async (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () => {});
  const first = Socket.all[0];
  first.open();
  live.setHidden(true);
  t.mock.timers.tick(4999);
  live.setHidden(false);
  t.mock.timers.tick(10);
  assert(!first.closed);
  const pending = assert.rejects(live.request(call), ApiFailure);
  live.setHidden(true);
  t.mock.timers.tick(5000);
  await pending;
  assert(first.closed);
  live.remember({ ...catalog(), collection_ids: ["latest"] });
  t.mock.timers.tick(60000);
  assert.equal(Socket.all.length, 1);
  live.setHidden(false);
  live.setHidden(false);
  assert.equal(Socket.all.length, 2);
  Socket.all[1].open();
  assert.deepEqual(
    Socket.all[1].sent.map((c) => c.collection_ids),
    [["latest"]],
  );
  stop();
});
test("retry hints survive transport reconnects and broken sequences respect cancellation", (t) => {
  const { Socket, live } = setup(t);
  const stop = live.subscribe(catalog(), () => {});
  const first = Socket.all[0];
  first.open();
  first.receive({
    type: "error",
    id: first.sent[0].id,
    error: { code: "capacity_exceeded", message: "Busy", retry_after_ms: 4000 },
  });
  first.close();
  t.mock.timers.tick(1000);
  const second = Socket.all[1];
  second.open();
  t.mock.timers.tick(2999);
  assert.equal(second.sent.length, 0);
  t.mock.timers.tick(1);
  assert.equal(second.sent.length, 1);
  live.recover("catalog");
  stop();
  t.mock.timers.tick(5000);
  assert.equal(second.commands("catalog.watch").length, 1);
});

test("listeners created by an open callback receive one wire ID and release it once", (t) => {
  const { live, Socket } = setup(t);
  let nested: (() => void) | undefined;
  const stop = live.subscribe(
    catalog(),
    () => {},
    () => {
      if (Socket.all[0]?.readyState === Socket.OPEN && !nested)
        nested = live.subscribe(catalog("nested"), () => {});
    },
  );
  const socket = Socket.all[0];
  socket.open();
  assert.equal(socket.commands("catalog.watch").length, 2);
  nested!();
  stop();
  assert.equal(socket.commands("cancel").length, 2);
});

test("unrelated reconnects never replay rejected filters until the user changes them", (t) => {
  const { live, Socket } = setup(t);
  const stop = live.subscribe(catalog(), () => {});
  const other = live.subscribe(catalog("healthy"), () => {});
  const first = Socket.all[0];
  first.open();
  first.receive({
    type: "error",
    id: first.sent[0].id,
    error: { code: "invalid_query", message: "Invalid filter" },
  });
  first.close();
  t.mock.timers.tick(1000);
  const second = Socket.all[1];
  second.open();
  assert.equal(second.sent.length, 1);
  live.update({ ...catalog(), collection_ids: ["valid"] });
  assert.equal(second.sent.length, 2);
  assert.deepEqual(second.sent[1].collection_ids, ["valid"]);
  stop();
  other();
});
