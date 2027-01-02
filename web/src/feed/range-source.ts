import { WatchedOrders } from "./watched-orders.ts";
import { liveSocket } from "../live-socket.ts";
import { ApiFailure, type OrderQuery } from "../market.ts";
import type { components } from "../gen/api.ts";
export type OrderData = components["schemas"]["OrderSliceResponse"];

export type Callbacks = {
  result: (result: OrderData, requested?: OrderData["range"]) => void;
  status: (status: "connecting" | "reconnecting") => void;
  error: (error: unknown) => void;
};
/** A page may be empty, but partial coverage must advance within the requested bounds. */
export function checkedRange<T extends OrderData>(
  read: T,
  requested: OrderData["range"],
): T {
  const { start, end } = read.range;
  if (
    start !== requested.start ||
    (end !== requested.end &&
      (end === null ||
        (start !== null && end <= start) ||
        (requested.end !== null && end > requested.end)))
  )
    throw new Error("Market returned invalid range coverage");
  return read;
}
export async function queryOrders(query: OrderQuery, signal: AbortSignal) {
  const read = await liveSocket.request(
    { method: "orders.query", params: query },
    signal,
  );
  return checkedRange(read, query.range ?? { start: null, end: null });
}

const command = (query: OrderQuery) => ({
  type: "orders.watch" as const,
  id: "offers",
  params: query,
});
/** Finite reads and persistent watches share the existing WebSocket connection. */
export class LiveRanges {
  private unsubscribe?: () => void;
  private closed = false;
  private state = new WatchedOrders();
  constructor(private callbacks: Callbacks) {}
  query = queryOrders;
  watch(query: OrderQuery) {
    if (this.closed) return;
    if (this.unsubscribe) {
      if (liveSocket.update(command(query))) {
        this.state.clear();
      }
      return;
    }
    this.unsubscribe = liveSocket.subscribe(
      command(query),
      (frame, subscription) => {
        if (this.closed) return;
        if (
          frame.type === "orders.snapshot" ||
          frame.type === "orders.changed"
        ) {
          let result: OrderData;
          const requested =
            subscription.type === "orders.watch"
              ? (subscription.params.range ?? { start: null, end: null })
              : undefined;
          try {
            result = this.state.apply(frame);
            if (frame.type === "orders.snapshot" && requested)
              checkedRange(result, requested);
          } catch {
            this.state.clear();
            liveSocket.recover("offers");
            return;
          }
          this.callbacks.result(
            result,
            frame.type === "orders.snapshot" ? requested : undefined,
          );
        } else if (frame.type === "error") {
          this.state.clear();
          this.callbacks.error(
            new ApiFailure(
              frame.error.code,
              frame.error.message,
              frame.error.retry_after_ms ?? undefined,
            ),
          );
        }
      },
      (status) => {
        if (this.closed) return;
        this.state.clear();
        this.callbacks.status(
          status === "Reconnecting" ? "reconnecting" : "connecting",
        );
      },
    );
  }
  remember(query: OrderQuery) {
    if (this.closed) return;
    liveSocket.remember(command(query));
  }
  close() {
    this.closed = true;
    this.unsubscribe?.();
    this.state.clear();
  }
}
