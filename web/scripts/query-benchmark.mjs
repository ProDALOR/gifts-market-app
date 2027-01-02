import { performance } from "node:perf_hooks";
import { RangeController } from "../src/feed/range-controller.ts";
const row = (id) => ({
  id: String(id),
  book: { venue_id: "v", collection_id: "g", currency_id: "GRAM" },
  kind: "ask",
  price: "1",
  quantity: 1,
  observed_at: "2026-11-18T12:00:00Z",
  target: {
    kind: "criteria",
    models: [],
    backdrops: [],
    patterns: [],
    number: null,
  },
  key: String(id).padStart(16, "0"),
});
const bound = (row) => row.key;
for (const count of [1_000, 10_000, 50_000]) {
  const rows = Array.from({ length: count }, (_, i) => row(i));
  const cache = new RangeController(
    {
      filters: { collection_id: "g", currency_id: "GRAM" },
      source: "asks",
      sort: "number_asc",
    },
    () => {},
  );
  cache.accept({ data: rows, range: { start: null, end: null } });
  const start = Math.floor(count / 2) - 40;
  const data = rows.slice(start, start + 80);
  const samples = [];
  for (let i = 0; i < 72; i++) {
    const next = data.map((row, j) =>
      j === 40 ? { ...row, price: String(i + 2) } : row,
    );
    const view = {
      data: next,
      range: { start: bound(data[0]), end: bound(rows[start + 80]) },
    };
    cache.watch = { kind: "live", range: view.range };
    const before = performance.now();
    cache.accept(view);
    if (i >= 8) samples.push(performance.now() - before);
  }
  samples.sort((a, b) => a - b);
  console.log(
    JSON.stringify({
      case: "cached_number_sorted_price_update",
      cached: count,
      active: 80,
      median_ms: samples[samples.length / 2],
    }),
  );
}
