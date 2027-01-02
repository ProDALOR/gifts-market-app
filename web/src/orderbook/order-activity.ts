import type { Order } from "../market.ts";
export const FRESHNESS_MS = 60_000;
const MAX_REMOVED = 50;
/** Local identity, independent of the public ordering key. IDs may contain separators. */
export const orderIdentity = (venue: string, id: string) =>
  venue.length + ":" + venue + id;
export const orderKey = (order: Order) =>
  orderIdentity(order.book.venue_id, order.id);
export type OrderActivity = { state: "new" | "removed"; since: number };
type Removed = { order: Order; index: number };
/** Local view transitions; leaving a window's edges is not evidence of removal. */
export class OrderActivityTracker {
  private transitions = new Map<string, OrderActivity>();
  private removed = new Map<string, Removed>();
  private removedPositions: number[] = [];
  private baseline = true;
  rebase() {
    this.baseline = true;
  }
  update(
    orders: Order[],
    changes: { added: Order[]; removed: Removed[] },
    now = Date.now(),
  ) {
    this.expire(now);
    if (this.baseline) {
      this.transitions.clear();
      this.removed.clear();
    } else {
      for (const order of changes.added) {
        const key = orderKey(order);
        this.removed.delete(key);
        this.transitions.set(key, { state: "new", since: now });
      }
      for (const entry of changes.removed) {
        const key = orderKey(entry.order);
        this.removed.set(key, entry);
        this.transitions.set(key, { state: "removed", since: now });
      }
    }
    while (this.removed.size > MAX_REMOVED) {
      const key = this.removed.keys().next().value!;
      this.removed.delete(key);
      this.transitions.delete(key);
    }
    this.baseline = false;
    return this.view(orders);
  }
  expire(now = Date.now()) {
    for (const [key, value] of this.transitions) {
      if (now - value.since >= FRESHNESS_MS) {
        this.transitions.delete(key);
        this.removed.delete(key);
      }
    }
  }
  get nextExpiry() {
    let at = Infinity;
    for (const value of this.transitions.values())
      at = Math.min(at, value.since + FRESHNESS_MS);
    return at;
  }
  view(orders: Order[]) {
    const displayOrders = this.removed.size ? orders.slice() : orders;
    this.removedPositions = [];
    for (const { order, index } of [...this.removed.values()].sort(
      (a, b) => a.index - b.index,
    )) {
      const position = Math.min(index, displayOrders.length);
      for (let i = 0; i < this.removedPositions.length; i++)
        if (this.removedPositions[i] >= position) this.removedPositions[i]++;
      this.removedPositions.push(position);
      displayOrders.splice(position, 0, order);
    }
    return { displayOrders, activity: new Map(this.transitions) };
  }
  /** Retained grey cards occupy display rows, but not live window offsets. */
  liveRange(start: number, end: number) {
    let liveStart = start,
      liveEnd = end;
    for (const position of this.removedPositions) {
      if (position < start) liveStart--;
      if (position < end) liveEnd--;
    }
    return { start: liveStart, end: liveEnd };
  }
}
