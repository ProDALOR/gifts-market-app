import type { components } from "../gen/api.ts";
import { OrderCoverage, type OrderRange } from "./coverage.ts";
import { orderKey } from "../orderbook/order-activity.ts";
type Result = components["schemas"]["OrderSliceResponse"];
type Entry = Result["data"][number];
export function lowerBound(rows: readonly Entry[], key: string) {
  let lo = 0,
    hi = rows.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (rows[mid].key < key) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}
/** A persistent identity index and sorted visited rows. Only covered rows are reconciled. */
export class LoadedOrders {
  rows: Entry[] = [];
  private identities = new Map<string, Entry>();
  private coverage = new OrderCoverage();
  keyFor(identity: string) {
    return this.identities.get(identity)?.key;
  }
  get hasBefore() {
    return this.coverage.hasBefore;
  }
  get unread() {
    return this.coverage.gap();
  }
  unreadWithin(range: OrderRange) {
    return this.coverage.gap(range);
  }
  coveredRange(key: string) {
    return this.coverage.containing(key);
  }
  merge(view: Result, requested?: OrderRange, live?: OrderRange) {
    const { start, end } = view.range;
    // A limited baseline certifies only its returned coverage. Retain rows
    // beyond it, but reopen the interval before the next cached row.
    if (requested && end !== null && end !== requested.end) {
      let join = this.rows[lowerBound(this.rows, end)]?.key ?? requested.end;
      if (requested.end !== null && (join === null || join > requested.end))
        join = requested.end;
      if (join === null || end < join)
        this.coverage.remove({ start: end, end: join });
    }
    const first = start === null ? 0 : lowerBound(this.rows, start);
    const last = end === null ? this.rows.length : lowerBound(this.rows, end);
    const moved: Entry[] = [];
    const added: Entry[] = [];
    const removed: { order: Entry; index: number }[] = [];
    const incoming: Entry[] = [];
    for (const row of view.data) {
      const old = this.identities.get(orderKey(row));
      // A page can still contain the former rank of a listing now in the
      // live window. Keep that newer row in place without merging the watch twice.
      if (
        live &&
        old &&
        (live.start === null || old.key >= live.start) &&
        (live.end === null || old.key < live.end)
      )
        continue;
      if (!old) added.push(row);
      else if (old.key < (start ?? "") || (end !== null && old.key >= end))
        moved.push(old);
      incoming.push(old && sameValue(old, row) ? old : row);
    }
    if (
      last - first !== incoming.length ||
      incoming.some((row, i) => row !== this.rows[first + i])
    ) {
      for (let i = first; i < last; i++)
        this.identities.delete(orderKey(this.rows[i]));
      for (const row of incoming) this.identities.set(orderKey(row), row);
      for (let i = first; i < last; i++) {
        const order = this.rows[i];
        if (!this.identities.has(orderKey(order)))
          removed.push({ order, index: i });
      }
      // One immutable copy for React. Repricing can also move a row in from a cached page.
      const rows = this.rows.slice();
      if (last - first === incoming.length)
        incoming.forEach((row, i) => {
          rows[first + i] = row;
        });
      else rows.splice(first, last - first, ...incoming);
      for (const row of moved) rows.splice(lowerBound(rows, row.key), 1);
      this.rows = rows;
    }
    this.coverage.add(view.range);
    return { added, removed };
  }
}

// Delta frames retain untouched entries by reference. Baselines can repeat the same JSON.
function sameValue(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (
    !a ||
    !b ||
    typeof a !== "object" ||
    typeof b !== "object" ||
    Array.isArray(a) !== Array.isArray(b)
  )
    return false;
  const keys = Object.keys(a);
  return (
    keys.length === Object.keys(b).length &&
    keys.every((key) =>
      sameValue(
        (a as Record<string, unknown>)[key],
        (b as Record<string, unknown>)[key],
      ),
    )
  );
}
