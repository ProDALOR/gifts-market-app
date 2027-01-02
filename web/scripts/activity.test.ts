import assert from "node:assert/strict";
import { test } from "node:test";
import {
  ActivityController,
  MAX_ACTIVITY_EVENTS,
} from "../src/activity/controller.ts";
import {
  emptyFilters,
  discount,
  activityTime,
  activityRows,
  interestingRows,
  activitySnapshotKey,
  activityLabel,
  priceChangePercent,
  priceDirection,
  normalizeActivityFilters,
} from "../src/activity/model.ts";
import type { ActivityEvent, ActivityPage } from "../src/activity/model.ts";
import type { LiveSocket, LiveFrame } from "../src/live-socket.ts";
import type { SubscriptionCommand } from "../src/ws-protocol.ts";
import { ApiFailure } from "../src/api-error.ts";
import { parseFrame } from "../src/ws-protocol.ts";
const cursor = (n: number) => n.toString().padStart(32, "a");
function event(n: number): ActivityEvent {
  return {
    id: cursor(n),
    kind: "listed",
    observed_at: "2026-11-29T00:00:00Z",
    order: {
      id: "same-order",
      kind: "ask",
      price: "8",
      quantity: 1,
      observed_at: "2026-11-29T00:00:00Z",
      book: { collection_id: "gift", currency_id: "GRAM", venue_id: "test" },
      target: { kind: "gift", id: "gift-1", number: 1, traits: {} },
    },
    valuation: {
      status: "value",
      estimate: "10",
      discount_percent: "20",
      observed_at: "2026-11-28T23:59:00Z",
    },
  };
}
const page = (
  ids: number[],
  checkpoint = ids.at(-1) || 0,
  more = false,
): ActivityPage => ({
  events: ids.map(event),
  cursor: cursor(checkpoint),
  more,
});
function setup() {
  let receive: (frame: LiveFrame, command: SubscriptionCommand) => void;
  let status: ((value: string) => void) | undefined;
  let command: SubscriptionCommand;
  let remembered: SubscriptionCommand | undefined;
  let releases = 0,
    retries = 0;
  const requests: {
    params: any;
    signal?: AbortSignal;
    resolve: (p: ActivityPage) => void;
    reject: (e: unknown) => void;
  }[] = [];
  const transport = {
    subscribe(c, f, s) {
      command = c;
      receive = f;
      status = s;
      return () => {
        releases++;
      };
    },
    remember(c) {
      remembered = c;
    },
    retry() {
      retries++;
    },
    request(call, signal) {
      return new Promise((resolve, reject) =>
        requests.push({ params: call.params, signal, resolve, reject }),
      );
    },
  } as Pick<LiveSocket, "subscribe" | "remember" | "request" | "retry">;
  const controller = new ActivityController(transport);
  controller.start(emptyFilters());
  return {
    controller,
    requests,
    send(type: "feed.snapshot" | "feed.events", data: ActivityPage) {
      receive({ type, id: "activity.watch", data }, command);
    },
    error(code: string) {
      receive(
        {
          type: "error",
          id: "activity.watch",
          error: { code, message: code },
        } as LiveFrame,
        command,
      );
    },
    reconnect() {
      command = remembered || command;
      status?.("Reconnecting");
    },
    get remembered() {
      return remembered?.type === "feed.watch"
        ? remembered.params.after
        : undefined;
    },
    get command() {
      return command;
    },
    late() {
      const stale = receive;
      const old = command;
      return () =>
        stale(
          { type: "feed.events", id: "activity.watch", data: page([4], 4) },
          old,
        );
    },
    get releases() {
      return releases;
    },
    get retries() {
      return retries;
    },
  };
}
test("watch baseline, older pages and live events retain distinct events for one order", async () => {
  const s = setup();
  assert.equal(s.requests.length, 0);
  s.send("feed.snapshot", page([4, 5], 9, true));
  const older = s.controller.loadMore();
  assert.equal(s.requests[0].params.before, cursor(4));
  assert.equal(s.requests[0].params.after, null);
  s.send("feed.events", page([5, 10], 12));
  s.requests[0].resolve(page([2, 3], 99, false));
  await older;
  assert.deepEqual(
    s.controller.getSnapshot().events.map((e) => e.id),
    [10, 5, 4, 3, 2].map(cursor),
  );
  assert.equal(
    s.remembered,
    cursor(12),
    "Older paging never replaces the live checkpoint",
  );
  assert.equal(s.controller.getSnapshot().hasMore, false);
  s.send("feed.events", page([], 100));
  assert.equal(
    s.remembered,
    cursor(100),
    "Empty checkpoints advance reconnect coverage",
  );
  s.reconnect();
  assert.equal(
    s.command.type === "feed.watch" && s.command.params.after,
    cursor(100),
  );
  s.send("feed.snapshot", page([101], 101));
  assert.equal(s.controller.getSnapshot().events.length, 6);
  s.controller.stop();
});
test("filter switches abort older reads and ignore stale watch/page responses", async () => {
  const s = setup();
  s.send("feed.snapshot", page([3], 3, true));
  const pending = s.controller.loadMore();
  const late = s.late();
  s.controller.start({ ...emptyFilters(), collections: ["other"] });
  assert.ok(s.requests[0].signal?.aborted);
  late(); // callback is from released subscription
  s.requests[0].resolve(page([1, 2]));
  await pending;
  assert.equal(s.controller.getSnapshot().events.length, 0);
  s.controller.stop();
});
test("expired watch cursors establish a fresh baseline and discard pending old pages", async () => {
  const s = setup();
  s.send("feed.snapshot", page([3, 4], 4, true));
  const pending = s.controller.loadMore();
  s.error("restart_read");
  assert.equal(s.remembered, null);
  assert.ok(s.requests[0].signal?.aborted);
  s.reconnect();
  s.send("feed.snapshot", page([10, 11], 11));
  s.requests[0].resolve(page([1, 2]));
  await pending;
  assert.deepEqual(
    s.controller.getSnapshot().events.map((e) => e.id),
    [11, 10].map(cursor),
  );
  assert.match(s.controller.getSnapshot().notice, /history changed/);
  s.controller.stop();
});
test("expired older page resets watch; duplicate loads and stop do no extra work", async () => {
  const s = setup();
  s.send("feed.snapshot", page([3], 3, true));
  const pending = s.controller.loadMore();
  await s.controller.loadMore();
  assert.equal(s.requests.length, 1);
  s.requests[0].reject(new ApiFailure("restart_read", "expired"));
  await pending;
  assert.equal(s.retries, 1);
  assert.equal(s.remembered, null);
  s.controller.stop();
  await s.controller.loadMore();
  assert.equal(s.requests.length, 1);
});
test("cached navigation resumes from its last checkpoint, with bounded memory", () => {
  const s = setup();
  s.send("feed.snapshot", page([1], 1, true));
  for (let n = 2; n < MAX_ACTIVITY_EVENTS + 20; n += 100)
    s.send(
      "feed.events",
      page(
        Array.from({ length: 100 }, (_, i) => n + i),
        n + 99,
      ),
    );
  assert.equal(s.controller.getSnapshot().events.length, MAX_ACTIVITY_EVENTS);
  assert.equal(s.controller.getSnapshot().hasMore, false);
  const saved = s.remembered;
  s.controller.stop();
  s.controller.start(emptyFilters());
  assert.equal(
    s.command.type === "feed.watch" && s.command.params.after,
    saved,
  );
  s.controller.stop();
});
test("discount uses only immutable event marks, preserves missing values and handles bid direction", () => {
  assert.equal(discount(event(1))?.text, "−20%");
  const bid = event(1);
  bid.order.kind = "bid";
  assert.equal(discount(bid)?.favorable, false);
  assert.equal(discount({ ...event(1), valuation: undefined }), undefined);
  assert.equal(
    discount({
      ...event(1),
      valuation: { status: "unavailable", code: "not_enough_data" },
    }),
    undefined,
  );
});
test("feed envelopes validate bounded events, checkpoint IDs and valuations", () => {
  for (const type of ["feed.snapshot", "feed.events", "result"]) {
    const frame = {
      type,
      id: "op.1",
      ...(type === "result" ? { method: "feed.query" } : {}),
      data: page([1]),
    };
    assert.deepEqual(parseFrame(JSON.stringify(frame)), frame);
    for (const data of [
      { ...page([1]), cursor: "bad" },
      page([1, 1]),
      page(Array.from({ length: 101 }, (_, i) => i)),
      { ...page([1]), events: [{ ...event(1), kind: "oops" }] },
      {
        ...page([1]),
        events: [
          {
            ...event(1),
            valuation: {
              status: "value",
              estimate: "NaN",
              discount_percent: "20",
            },
          },
        ],
      },
    ])
      assert.throws(() => parseFrame(JSON.stringify({ ...frame, data })));
  }
});

test("transport reconnect cancels older paging without leaving a stale page error", async () => {
  const s = setup();
  s.send("feed.snapshot", page([3], 3, true));
  const pending = s.controller.loadMore();
  s.reconnect();
  assert.ok(s.requests[0].signal?.aborted);
  s.send("feed.snapshot", page([4], 4));
  s.requests[0].reject(new ApiFailure("unavailable", "Disconnected"));
  await pending;
  assert.equal(s.controller.getSnapshot().pageError, "");
  assert.equal(s.controller.getSnapshot().loadingMore, false);
  assert.deepEqual(
    s.controller.getSnapshot().events.map((e) => e.id),
    [4, 3].map(cursor),
  );
  const retry = s.controller.loadMore();
  assert.equal(s.requests[1].params.before, cursor(3));
  s.requests[1].resolve(page([1, 2], 4, false));
  await retry;
  assert.equal(s.controller.getSnapshot().events.length, 4);
  s.controller.stop();
});

test("empty and replayed checkpoints preserve event identity and do not notify the GUI", () => {
  const s = setup();
  s.send("feed.snapshot", page([1, 2], 2));
  const snapshot = s.controller.getSnapshot();
  let notified = 0;
  const stop = s.controller.subscribe(() => notified++);
  s.send("feed.events", page([], 3));
  s.send("feed.events", page([2], 3));
  assert.strictEqual(s.controller.getSnapshot(), snapshot);
  assert.equal(notified, 0);
  assert.equal(s.remembered, cursor(3));
  stop();
  s.controller.stop();
});
test("equivalent filter sets share a watch and preserve resume coverage", () => {
  const s = setup();
  s.controller.start({
    ...emptyFilters(),
    models: ["b", "a"],
    kinds: ["sold", "listed"],
  });
  s.send("feed.snapshot", page([1], 1));
  const releases = s.releases;
  s.controller.start({
    ...emptyFilters(),
    models: ["a", "b", "a"],
    kinds: ["listed", "sold"],
  });
  assert.equal(s.releases, releases);
  assert.equal(s.remembered, cursor(1));
  assert.deepEqual(
    normalizeActivityFilters({
      ...emptyFilters(),
      kinds: Object.keys({
        listed: 1,
        repriced: 1,
        updated: 1,
        removed: 1,
        sold: 1,
        bid_placed: 1,
        bid_changed: 1,
        bid_removed: 1,
      }) as any,
    }).kinds,
    [],
  );
  s.controller.stop();
});
test("terminal watch errors cancel pending older reads and ignore late completions", async () => {
  const s = setup();
  s.send("feed.snapshot", page([3], 3, true));
  const pending = s.controller.loadMore();
  s.error("unavailable");
  assert.ok(s.requests[0].signal?.aborted);
  s.requests[0].resolve(page([1, 2]));
  await pending;
  assert.deepEqual(
    s.controller.getSnapshot().events.map((e) => e.id),
    [cursor(3)],
  );
  assert.equal(s.controller.getSnapshot().loadingMore, false);
  s.error("invalid_query");
  assert.equal(s.controller.getSnapshot().status, "Unavailable");
  s.controller.stop();
});
test("reaching the client retention limit cancels an unnecessary older read", async () => {
  const s = setup();
  s.send("feed.snapshot", page([1], 1, true));
  for (let i = 2; i < MAX_ACTIVITY_EVENTS; i += 100)
    s.send(
      "feed.events",
      page(
        Array.from(
          { length: Math.min(100, MAX_ACTIVITY_EVENTS - i) },
          (_, j) => i + j,
        ),
        i,
      ),
    );
  assert.equal(
    s.controller.getSnapshot().events.length,
    MAX_ACTIVITY_EVENTS - 1,
  );
  const pending = s.controller.loadMore();
  s.send("feed.events", page([MAX_ACTIVITY_EVENTS], MAX_ACTIVITY_EVENTS));
  assert.ok(s.requests[0].signal?.aborted);
  assert.equal(s.controller.getSnapshot().loadingMore, false);
  assert.equal(s.controller.getSnapshot().hasMore, false);
  s.requests[0].resolve(page([0]));
  await pending;
  assert.equal(s.controller.getSnapshot().events.length, MAX_ACTIVITY_EVENTS);
  s.controller.stop();
});
test("late sales show execution age and zero discount stays compact and neutral", () => {
  const sale = {
    ...event(1),
    kind: "sold" as const,
    order: {
      ...event(1).order,
      kind: "executed" as const,
      executed_at: "2026-11-01T00:00:00Z",
    },
  };
  assert.equal(activityTime(sale), sale.order.executed_at);
  assert.equal(activityTime(event(1)), event(1).observed_at);
  const mark = discount({
    ...event(1),
    valuation: {
      ...event(1).valuation!,
      status: "value",
      estimate: "8",
      discount_percent: "0",
      observed_at: "2026-11-01T00:00:00Z",
    },
  });
  assert.equal(mark?.text, "0%");
  assert.match(mark!.description, /^At the estimate/);
});

test("viewing older rows queues arrivals across paging and reconnect", async () => {
  const s = setup();
  s.send("feed.snapshot", page([5, 6], 6, true));
  s.controller.setPaused(true);
  const older = s.controller.loadMore();
  s.send("feed.events", page([7, 8], 8));
  const state = () => s.controller.getSnapshot();
  assert.deepEqual(
    state().events.map((item) => item.id),
    [6, 5].map(cursor),
  );
  assert.equal(state().pendingCount, 2);
  s.requests[0].resolve(page([3, 4], 999));
  await older;
  s.reconnect();
  s.send("feed.snapshot", page([8, 9], 9));
  assert.equal(state().pendingCount, 3);
  assert.deepEqual(
    state().events.map((item) => item.id),
    [6, 5, 4, 3].map(cursor),
  );
  s.controller.setPaused(false);
  assert.deepEqual(
    state().events.map((item) => item.id),
    [9, 8, 7, 6, 5, 4, 3].map(cursor),
  );
  assert.equal(state().pendingCount, 0);
});

test("the pending counter ignores late sales and expires queued sales", () => {
  const s = setup();
  s.send("feed.snapshot", page([], 10));
  s.controller.setPaused(true);
  const now = Date.now();
  const sale = (id: number, ageMinutes: number): ActivityEvent => ({
    ...event(id),
    kind: "sold",
    order: {
      ...event(id).order,
      kind: "executed",
      executed_at: new Date(now - ageMinutes * 60_000).toISOString(),
    },
  });
  const recent = sale(12, 59);
  s.send("feed.events", {
    ...page([], 13),
    events: [sale(11, 61), recent, event(13)],
  });
  const state = s.controller.getSnapshot;
  assert.equal(state().pendingCount, 2);
  assert.equal(state().events.length, 0);
  s.send("feed.events", { ...page([], 14), events: [recent] });
  assert.equal(state().pendingCount, 2);
  s.controller.expirePendingSales(now + 120_000);
  assert.equal(state().pendingCount, 1);
  s.controller.setPaused(false);
  assert.deepEqual(
    state().events.map((item) => item.id),
    [cursor(13)],
  );
  assert.equal(state().pendingCount, 0);
});

test("returning to the head after an overflow requests one fresh snapshot", () => {
  const s = setup();
  s.send("feed.snapshot", page([1], 1));
  s.controller.setPaused(true);
  for (let n = 2; n < 600; n += 100)
    s.send("feed.events", page(Array.from({ length: 100 }, (_, i) => n + i)));
  const state = s.controller.getSnapshot;
  assert.ok(state().pendingOverflow);
  assert.equal(state().events.length, 1);
  s.controller.setPaused(false);
  s.controller.setPaused(false);
  assert.equal(s.retries, 1);
  assert.equal(s.remembered, null);
  assert.equal(state().events.length, 1);
  assert.equal(state().pendingCount, 0);
  assert.equal(state().pendingOverflow, false);
  s.reconnect();
  s.send("feed.snapshot", page([699, 700], 700));
  assert.deepEqual(
    state().events.map((item) => item.id),
    [700, 699].map(cursor),
  );
});

function giftEvent(n: number, giftNumber = n): ActivityEvent {
  const row = event(n);
  assert.ok(row.order.target.kind === "gift");
  row.order.target = {
    ...row.order.target,
    id: `gift-${giftNumber}`,
    number: giftNumber,
  };
  return row;
}

test("interesting snapshots replace quotes for visible gifts and queue newly eligible gifts", () => {
  const s = setup();
  s.controller.start({ ...emptyFilters(), interesting_only: true });
  const first = giftEvent(1);
  const second = giftEvent(2);
  const secondNewQuote = giftEvent(3, 2);
  secondNewQuote.order.book = {
    ...secondNewQuote.order.book,
    venue_id: "another",
  };
  const newGift = giftEvent(4);
  assert.equal(
    activitySnapshotKey(second),
    activitySnapshotKey(secondNewQuote),
  );
  s.send("feed.snapshot", { ...page([], 2), events: [first, second] });
  s.controller.setPaused(true);
  s.send("feed.events", { ...page([], 4), events: [secondNewQuote, newGift] });
  const state = () => s.controller.getSnapshot();
  assert.deepEqual(
    state().events.map((item) => item.id),
    [cursor(3)],
  );
  assert.equal(state().pendingCount, 1);
  s.reconnect();
  assert.equal(s.remembered, null);
  const newSibling = giftEvent(5);
  s.send("feed.snapshot", { ...page([], 5), events: [newGift, newSibling] });
  assert.deepEqual(state().events, []);
  assert.equal(state().pendingCount, 2);
  s.controller.setPaused(false);
  assert.deepEqual(
    state().events.map((item) => item.id),
    [5, 4].map(cursor),
  );
  assert.equal(state().hasMore, false);
});

test("interesting rows use execution time for sales and label premiums by their reference", () => {
  const sale = giftEvent(1);
  sale.kind = "sold";
  sale.order.kind = "executed";
  sale.order.executed_at = "2026-12-01T11:00:00Z";
  sale.observed_at = "2026-12-01T12:01:00Z";
  sale.valuation = {
    status: "value",
    estimate: "10",
    discount_percent: "-5",
    observed_at: "2026-12-01T10:59:00Z",
  };
  const ask = giftEvent(2);
  ask.observed_at = "2026-12-01T12:00:00Z";
  assert.deepEqual(
    interestingRows([sale, ask]).map((row) => row.event.id),
    [2, 1].map(cursor),
  );
  assert.equal(discount(sale)?.text, "+5%");
  assert.equal(
    discount(sale)?.description,
    "5% above the estimate at this event",
  );
  const bid = {
    ...sale,
    kind: "bid_placed" as const,
    order: {
      ...sale.order,
      kind: "bid" as const,
      target: {
        kind: "criteria" as const,
        models: [],
        backdrops: [],
        patterns: [],
      },
    },
  };
  assert.equal(discount(bid)?.text, "+5%");
  assert.equal(
    discount(bid)?.description,
    "5% above the ask floor at this event",
  );
});

test("burst headers only combine adjacent events in the same scope and direction", () => {
  const drops = [5, 4, 3].map((n) => ({
    ...event(n),
    kind: "repriced" as const,
    previous_price: "10",
  }));
  const increase = { ...drops[0], id: cursor(6), previous_price: "7" };
  const older = {
    ...drops[0],
    id: cursor(2),
    observed_at: "2026-11-28T23:59:00Z",
  };
  const otherBook = {
    ...drops[0],
    id: cursor(1),
    order: {
      ...drops[0].order,
      book: { ...drops[0].order.book, currency_id: "XTR" },
    },
  };
  const events = [increase, ...drops, older, otherBook];
  const groupKey = "group:" + cursor(5);
  assert.deepEqual(
    activityRows(events, new Set()).map((row) => row.key),
    [cursor(6), groupKey, cursor(2), cursor(1)],
  );
  assert.deepEqual(
    activityRows(events, new Set([groupKey])).map((row) => row.key),
    [
      cursor(6),
      groupKey,
      cursor(5),
      cursor(4),
      cursor(3),
      cursor(2),
      cursor(1),
    ],
  );
  const olderPage = { ...drops[0], id: cursor(2) };
  const newerUpdate = { ...drops[0], id: cursor(7) };
  const grown = activityRows(
    [newerUpdate, ...drops, olderPage],
    new Set([groupKey]),
  );
  assert.deepEqual(
    grown.map((row) => row.key),
    [groupKey, ...[7, 5, 4, 3, 2].map(cursor)],
  );
  assert.equal("expanded" in grown[0] && grown[0].expanded, true);
  assert.equal(activityLabel(drops[0]), "Price cut");
  assert.equal(activityLabel(increase), "Price raised");
});

test("overlapping feed pages cannot keep requesting the same boundary or duplicate queued rows", async () => {
  const s = setup();
  s.send("feed.snapshot", page([5, 6], 6, true));
  s.controller.setPaused(true);
  s.send("feed.events", page([6, 7, 7, 8], 8));
  assert.equal(s.controller.getSnapshot().pendingCount, 2);
  const read = s.controller.loadMore();
  s.requests[0].resolve(page([5], 8, true));
  await read;
  await s.controller.loadMore();
  assert.equal(s.requests.length, 1);
  assert.equal(s.controller.getSnapshot().hasMore, false);
  s.controller.setPaused(false);
  assert.deepEqual(
    s.controller.getSnapshot().events.map((e) => e.id),
    [8, 7, 6, 5].map(cursor),
  );
  s.controller.stop();
});

test("Feed separates a reprice from the estimate, using exact decimal quotes", () => {
  const reprice = (previous: string, current: string): ActivityEvent => ({
    ...event(1),
    kind: "repriced",
    previous_price: previous,
    order: { ...event(1).order, price: current },
  });
  const cut = reprice("12.50", "8");
  assert.equal(priceDirection(cut), "down");
  assert.equal(priceChangePercent(cut), "36%");
  assert.equal(discount(cut)?.text, "−20%");
  assert.equal(
    priceChangePercent(reprice("17500000.5", "12345678.1234")),
    "29.5%",
  );
  const increase = reprice("9007199254740992.01", "9007199254740992.02");
  assert.equal(priceDirection(increase), "up");
  assert.equal(priceChangePercent(increase), "<0.1%");
  assert.equal(priceChangePercent(reprice("1", "2000")), ">9999%");
  assert.equal(priceDirection(reprice("8.0", "8.00")), undefined);
  assert.equal(activityLabel(reprice("8.0", "8.00")), "Repriced");
  assert.equal(priceChangePercent(reprice("0", "8")), undefined);
  assert.equal(priceChangePercent(reprice("2", "?")), undefined);
  assert.equal(priceChangePercent(event(1)), undefined);
});
