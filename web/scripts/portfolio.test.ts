import assert from "node:assert/strict";
import { test } from "node:test";
import {
  progressText,
  portfolioRelation,
  portfolioSort,
  portfolioQuery,
  portfolioGiftNumber,
} from "../src/portfolio/model.ts";
import { portfolioParams } from "../src/portfolio/links.ts";
import { parseFrame } from "../src/ws-protocol.ts";
import { PortfolioPager } from "../src/portfolio/pager.ts";
import {
  portfolioPage,
  portfolioSnapshot,
  portfolioVersion,
} from "./portfolio-fixture.mjs";
const item = (number: number, estimate?: string) => ({
  id: String(number),
  slug: `Gift-${number}`,
  number,
  relation: "owned",
  attributes: {
    collection_id: "gift",
    traits: { model: "m", backdrop: "b" },
  },
  estimate,
});
const report = (count = 6000, refresh = 1) => ({
  user_id: 7,
  refresh_id: refresh,
  progress: {
    stage: "ready",
    checked: count,
    total: count,
    valued: count,
    collectibles: count,
  },
  inventory: {
    checked_at: "2026-11-24T00:00:00Z",
    count,
    scanned: count,
    regular: 0,
    skipped: 0,
    complete: true,
  },
  valuation: {
    currency_id: "GRAM",
    evaluated_at: "2026-11-24T00:00:00Z",
    stale: false,
    total: String(count * 2),
    priced: count,
    unpriced: 0,
    items: Array.from({ length: count }, (_, i) => item(i + 1, "2")),
  },
});
const query = {
  user_id: 7,
  currency_id: "GRAM",
  sort: "position_asc" as const,
  filters: {
    collection_id: undefined,
    models: [],
    backdrops: [],
    patterns: [],
    number: undefined,
  },
};
const eventually = async (predicate: () => boolean) => {
  const end = Date.now() + 2000;
  while (!predicate() && Date.now() < end)
    await new Promise((resolve) => setTimeout(resolve, 1));
  assert(predicate());
};
const settled = async (pager: PortfolioPager) =>
  eventually(() => !pager.current().loading);

test("compact progress keeps counts without exposing inventory pages", () => {
  const state = portfolioSnapshot(report(2));
  assert.equal(
    progressText({
      ...state,
      progress: {
        ...state.progress,
        stage: "loading_inventory",
        total: undefined,
        checked: 100,
      },
    }),
    "100 gifts checked",
  );
  assert.equal(
    progressText({
      ...state,
      inventory: { ...state.inventory, complete: false },
    }),
    "Partial inventory",
  );
  assert.equal(
    progressText({
      ...state,
      progress: { ...state.progress, stage: "failed" },
      error: "Previous inventory retained",
    }),
    "Previous inventory retained",
  );
  assert.equal(portfolioSort("position", true), "position_asc");
});
test("summary frames reject malformed identities, counts and legacy full inventories", () => {
  const frame = {
    type: "portfolio.snapshot",
    id: "p",
    data: portfolioSnapshot(report(2)),
  };
  assert.equal(parseFrame(JSON.stringify(frame)).type, "portfolio.snapshot");
  for (const change of [
    (s) => {
      s.user_id = 0;
    },
    (s) => {
      s.progress.checked = -1;
    },
    (s) => {
      s.valuation.version = "bad";
    },
    (s) => {
      s.valuation.selection.count = 10;
    },
    (s) => {
      s.valuation.items = [item(1, "2")];
    },
  ]) {
    const bad = structuredClone(frame);
    change(bad.data);
    assert.throws(() => parseFrame(JSON.stringify(bad)));
  }
  assert.equal(
    parseFrame(
      JSON.stringify({
        type: "portfolio.progress",
        id: "p",
        refresh_id: 2,
        progress: frame.data.progress,
      }),
    ).type,
    "portfolio.progress",
  );
});
test("page frames validate bounded items and keep unpriced/unverified gifts", () => {
  const source = report(2);
  source.valuation.items[1].estimate = undefined;
  source.valuation.items[1].relation = "unverified";
  delete source.valuation.items[1].attributes;
  const page = portfolioPage(source, { ...query, limit: 100 });
  const frame = {
    type: "result",
    method: "portfolio.query",
    id: "p",
    data: page,
  };
  assert.equal(parseFrame(JSON.stringify(frame)).type, "result");
  assert.equal(page.selection.unpriced, 1);
  assert.equal(page.selection.unverified, 1);
  for (const change of [
    (p) => {
      p.items[0].estimate = "bad";
    },
    (p) => {
      p.items[0].number = 0;
    },
    (p) => {
      p.items = Array.from({ length: 101 }, (_, i) => item(i + 1));
    },
  ]) {
    const bad = structuredClone(frame);
    change(bad.data);
    assert.throws(() => parseFrame(JSON.stringify(bad)));
  }
  assert.equal(portfolioRelation("owned"), undefined);
  assert.equal(portfolioRelation("hosted")?.label, "Hosted");
  assert.equal(portfolioRelation("unverified")?.description, "On-chain");
});
test("first load is 100 rows, scroll demand appends without changing full totals", async () => {
  const source = report();
  const calls = [];
  const pager = new PortfolioPager({
    query,
    request: async (q) => {
      calls.push(q);
      return portfolioPage(source, q);
    },
    changed: () => {},
    refreshSummary: () => assert.fail(),
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  assert.equal(calls.length, 1);
  assert.equal(pager.current().items.length, 100);
  assert.equal(pager.current().selection!.count, 6000);
  assert.equal(pager.current().selection!.total, "12000");
  pager.loadMore();
  pager.loadMore();
  await settled(pager);
  assert.equal(calls.length, 2);
  assert.equal(calls[1].offset, 100);
  assert.deepEqual(
    pager.current().items.map((i) => i.number),
    Array.from({ length: 200 }, (_, i) => i + 1),
  );
  const initial = pager.current();
  pager.dispose();
  const restored = new PortfolioPager({
    query,
    initial,
    request: async () =>
      assert.fail("unchanged reconnect must reuse visited pages"),
    changed: () => {},
    refreshSummary: () => {},
  });
  restored.update(portfolioVersion(source));
  assert.equal(restored.current().items.length, 200);
  restored.dispose();
});
test("server filtering finds gifts beyond the first page", async () => {
  const source = report();
  const pager = new PortfolioPager({
    query: { ...query, filters: { ...query.filters, number: 5999 } },
    request: async (q) => portfolioPage(source, q),
    changed: () => {},
    refreshSummary: () => {},
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  assert.equal(pager.current().items[0].number, 5999);
  assert.equal(pager.current().selection!.count, 1);
  assert.equal(pager.current().hasMore, false);
  pager.dispose();
});
test("changed versions refresh visible coverage and fill revisited pages on demand", async () => {
  let source = report();
  let active = 0,
    maximum = 0;
  const calls = [],
    committed = [];
  const pager = new PortfolioPager({
    query,
    request: async (q) => {
      calls.push(q);
      active++;
      maximum = Math.max(maximum, active);
      await new Promise((resolve) => setTimeout(resolve, 2));
      active--;
      return portfolioPage(source, q);
    },
    changed: (rows) => {
      if (!rows.loading) committed.push(rows);
    },
    refreshSummary: () => {},
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  for (let i = 0; i < 3; i++) {
    pager.loadMore();
    await settled(pager);
  }
  pager.setVisibleRange(220, 279, 250);
  const previous = pager.current().items;
  source = report(6000, 2);
  source.valuation.items.reverse();
  const before = calls.length,
    commits = committed.length;
  pager.update(portfolioVersion(source));
  assert.equal(pager.current().items, previous);
  await settled(pager);
  assert.deepEqual(
    calls.slice(before).map((q) => q.offset),
    [200],
  );
  assert.equal(committed.length - commits, 1);
  assert.equal(pager.current().items.length, 400);
  assert.equal(pager.current().items[0], undefined);
  assert.equal(pager.current().items[200]?.number, 5800);
  pager.setVisibleRange(0, 40);
  await settled(pager);
  assert.deepEqual(
    calls.slice(before).map((q) => q.offset),
    [200, 0],
  );
  assert.equal(pager.current().items[0]?.number, 6000);
  pager.setVisibleRange(220, 279, 250);
  assert.equal(calls.length - before, 2);
  source = report(30, 3);
  pager.update(portfolioVersion(source));
  await settled(pager);
  assert.equal(pager.current().items.length, 30);
  assert.equal(pager.current().items[0]?.number, 1);
  assert(maximum <= 2);
  pager.dispose();
});
test("cancellation discards a late page and releases scroll intent on resume", async () => {
  const source = report();
  let finish;
  let signal;
  let calls = 0;
  const pager = new PortfolioPager({
    query,
    request: (q, stop) => {
      calls++;
      signal = stop;
      return calls === 1
        ? new Promise((resolve) => {
            finish = () => resolve(portfolioPage(source, q));
          })
        : Promise.resolve(portfolioPage(source, q));
    },
    changed: () => {},
    refreshSummary: () => {},
  });
  pager.update(portfolioVersion(source));
  pager.pause();
  assert(signal.aborted);
  finish();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(pager.current().items.length, 0);
  pager.update(portfolioVersion(source));
  await settled(pager);
  assert.equal(pager.current().items.length, 100);
  pager.dispose();
});
test("expired page versions wait for a fresh summary without mixing rows", async () => {
  let source = report();
  let refreshes = 0;
  const pager = new PortfolioPager({
    query,
    request: async (q) => portfolioPage(source, q),
    changed: () => {},
    refreshSummary: () => {
      refreshes++;
    },
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  const previous = pager.current().items;
  source = report(6000, 2);
  pager.loadMore();
  await eventually(() => refreshes === 1);
  assert.equal(pager.current().items, previous);
  pager.update(portfolioVersion(report()));
  assert.equal(refreshes, 1);
  pager.update(portfolioVersion(source));
  await settled(pager);
  assert.equal(pager.current().version, portfolioVersion(source));
  assert.equal(
    pager.current().items.length,
    200,
    "expired scroll demand survives the version restart",
  );
  pager.dispose();
});
test("failed next pages retain data and retry the same offset", async () => {
  const source = report();
  let fail = false;
  const offsets = [];
  const pager = new PortfolioPager({
    query,
    request: async (q) => {
      offsets.push(q.offset);
      if (fail) throw new Error("temporary");
      return portfolioPage(source, q);
    },
    changed: () => {},
    refreshSummary: () => {},
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  fail = true;
  pager.loadMore();
  await settled(pager);
  assert.equal(pager.current().items.length, 100);
  assert.equal(pager.current().error, "temporary");
  fail = false;
  pager.update(portfolioVersion(source));
  pager.loadMore();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.deepEqual(
    offsets,
    [0, 100],
    "unchanged summaries and scroll events do not retry failed pages",
  );
  pager.retry();
  await settled(pager);
  assert.deepEqual(offsets, [0, 100, 100]);
  assert.equal(pager.current().items.length, 200);
  pager.dispose();
});

test("canonical selections share identity without changing picker order", () => {
  const filters = {
    collection: "gift",
    traits: { models: ["b", "a", "b"] },
    number: "0002",
    sort: "position_asc" as const,
  };
  assert.deepEqual(
    portfolioQuery(7, "GRAM", filters),
    portfolioQuery(7, "GRAM", {
      ...filters,
      traits: { models: ["a", "b"] },
      number: "2",
    }),
  );
  assert.deepEqual(filters.traits.models, ["b", "a", "b"]);
  assert.equal(portfolioQuery(undefined, "GRAM", filters), undefined);
});

test("portfolio gift numbers reject invalid edits at query and link boundaries", () => {
  const filters = {
    collection: "",
    traits: {},
    number: "",
    sort: "value_desc" as const,
  };
  assert.equal(portfolioGiftNumber(""), undefined);
  assert.equal(portfolioGiftNumber("0002"), 2);
  assert.equal(portfolioGiftNumber("4294967295"), 4294967295);
  for (const number of [
    "0",
    "-1",
    "1.5",
    "1e2",
    "1e",
    "abc",
    " ",
    "4294967296",
    "9007199254740993",
  ]) {
    assert.throws(() => portfolioGiftNumber(number), /gift number/);
    assert.equal(portfolioQuery(7, "GRAM", { ...filters, number }), undefined);
    assert.throws(
      () => portfolioParams({ ...filters, number }, "GRAM"),
      /gift number/,
    );
  }
});

test("refresh during a pending append preserves coverage and ignores late rows", async () => {
  let source = report(),
    finish,
    signal;
  const calls = [];
  const pager = new PortfolioPager({
    query,
    request: (q, stop) => {
      calls.push(q);
      const page = portfolioPage(source, q);
      if (calls.length === 2) {
        signal = stop;
        return new Promise((resolve) => {
          finish = () => resolve(page);
        });
      }
      return Promise.resolve(page);
    },
    changed: () => {},
    refreshSummary: () => assert.fail(),
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  pager.loadMore();
  source = report(6000, 2);
  source.valuation.items.reverse();
  pager.update(portfolioVersion(source));
  assert(signal.aborted);
  await settled(pager);
  assert.deepEqual(
    calls.map((q) => q.offset),
    [0, 100, 0, 100],
  );
  assert.equal(pager.current().items.length, 200);
  assert.equal(pager.current().items[0].number, 6000);
  const rows = pager.current();
  finish();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(pager.current(), rows);
  pager.dispose();
});

test("pause resumes scroll demand and disposal discards late responses", async () => {
  const source = report();
  let calls = 0,
    finish;
  const pager = new PortfolioPager({
    query,
    request: async (q) => {
      if (++calls === 2)
        return new Promise((resolve) => {
          finish = () => resolve(portfolioPage(source, q));
        });
      return portfolioPage(source, q);
    },
    changed: () => {},
    refreshSummary: () => {},
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  pager.loadMore();
  pager.pause();
  assert.equal(calls, 2);
  pager.update(portfolioVersion(source));
  await settled(pager);
  assert.equal(pager.current().items.length, 200);
  const rows = pager.current();
  pager.dispose();
  finish();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(pager.current(), rows);
  assert.equal(calls, 3);
});

test("returning to cached coverage clears loading without another read", async () => {
  const source = report();
  let calls = 0,
    signal;
  const pager = new PortfolioPager({
    query,
    request: async (q, stop) => {
      if (++calls === 1) return portfolioPage(source, q);
      signal = stop;
      return new Promise(() => {});
    },
    changed: () => {},
    refreshSummary: () => {},
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  pager.update(portfolioVersion(report(6000, 2)));
  assert(pager.current().loading);
  pager.pause();
  assert(signal.aborted);
  pager.update(portfolioVersion(source));
  assert.equal(pager.current().loading, false);
  assert.equal(pager.current().error, "");
  assert.equal(calls, 2);
  pager.dispose();
});

test("duplicate page failures do not poison subsequent append validation", async () => {
  const source = report();
  let duplicate = false;
  const pager = new PortfolioPager({
    query,
    request: async (q) => {
      const page = portfolioPage(source, q);
      if (duplicate) page.items[1] = page.items[0];
      return page;
    },
    changed: () => {},
    refreshSummary: () => {},
  });
  pager.update(portfolioVersion(source));
  await settled(pager);
  const rows = pager.current();
  duplicate = true;
  pager.loadMore();
  await settled(pager);
  assert.match(pager.current().error, /duplicate/);
  assert.equal(pager.current().items, rows.items);
  duplicate = false;
  pager.retry();
  await settled(pager);
  assert.equal(pager.current().items.length, 200);
  assert.equal(pager.current().selection, rows.selection);
  pager.dispose();
});

test("alias pages retain their continuation version and atomically restart after retargeting", async () => {
  const source = report(300),
    base = portfolioVersion(source),
    calls = [];
  let revision = "1".repeat(32);
  const pager = new PortfolioPager({
    query: { ...query, filters: { backdrops: ["@tg:42"] } },
    request: async (q) => {
      calls.push({ ...q });
      if (q.offset > 0 && q.version !== revision)
        throw { code: "restart_read" };
      return {
        ...portfolioPage(source, { ...q, filters: {}, version: base }),
        version: revision,
      };
    },
    changed: () => {},
    refreshSummary: () =>
      assert.fail("Alias retargets do not require an inventory recheck"),
  });
  pager.update(base);
  await settled(pager);
  assert.equal(pager.current().pageVersion, revision);
  revision = "2".repeat(32);
  pager.loadMore();
  await settled(pager);
  assert.equal(pager.current().items.length, 200);
  assert.equal(pager.current().version, base);
  assert.equal(pager.current().pageVersion, revision);
  assert.deepEqual(
    calls.map((q) => q.offset),
    [0, 100, 0, 100],
  );
  assert.equal(calls.at(-1).version, revision);
  pager.dispose();
});

test("large portfolios resume at the visible page and never fetch skipped pages", async () => {
  const source = report(6000, 2);
  const offsets: number[] = [];
  const pager = new PortfolioPager({
    query,
    initial: {
      items: report(6000, 1).valuation.items,
      version: "old",
      loading: false,
      error: "",
      hasMore: false,
    },
    changed: () => {},
    request: async (q) => {
      offsets.push(q.offset!);
      return portfolioPage(source, q);
    },
    refreshSummary: () => assert.fail(),
  });
  pager.setVisibleRange(5280, 5330, 5310);
  pager.update(portfolioVersion(source));
  await settled(pager);
  assert.deepEqual(offsets, [5300, 5200]);
  assert.equal(pager.current().items.length, 6000);
  assert.equal(pager.current().items[5], undefined);
  assert.equal(pager.current().items[5310]?.number, 5311);
  pager.setVisibleRange(300, 330, 310);
  await settled(pager);
  assert.deepEqual(offsets, [5300, 5200, 300]);
  assert.equal(pager.current().items[310]?.number, 311);
  pager.dispose();
});

test("an empty summary cancels old page demand and loads no rows until inventory returns", async () => {
  let source = report(150);
  const reads: number[] = [];
  const pager = new PortfolioPager({
    query,
    request: async (q) => {
      reads.push(q.offset!);
      return portfolioPage(source, q);
    },
    changed: () => {},
    refreshSummary: () => assert.fail(),
  });
  const update = () => {
    const { version, selection } = portfolioSnapshot(source).valuation;
    pager.update(version, selection);
  };
  update();
  await settled(pager);
  assert.ok(pager.contains("1"));
  pager.loadMore();
  source = report(0, 2);
  update();
  pager.pause();
  update();
  await settled(pager);
  assert.equal(pager.current().items.length, 0);
  assert.equal(pager.current().selection?.count, 0);
  assert(!pager.contains("1"));
  assert.deepEqual(reads, [0, 100]);
  source = report(2, 3);
  update();
  await settled(pager);
  assert.equal(pager.current().items.length, 2);
  assert.deepEqual(reads, [0, 100, 0]);
  pager.dispose();
});
