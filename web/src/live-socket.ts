import type { components } from "./gen/api.ts";
import { retryDelay } from "./retry.ts";
import { ApiFailure } from "./api-error.ts";
import { parseFrame } from "./ws-protocol.ts";
import type {
  LiveFrame,
  RequestCall,
  RequestResult,
  SubscriptionCommand,
} from "./ws-protocol.ts";
export type { LiveFrame } from "./ws-protocol.ts";
type Call = RequestCall extends infer R
  ? R extends { id: string }
    ? Omit<R, "id">
    : never
  : never;
type ResultData<R> = R extends { method: "orders.query" }
  ? Omit<R, "type" | "method" | "id">
  : R extends { data: infer D }
    ? D
    : never;
type Results = { [R in RequestResult as R["method"]]: ResultData<R> };
type Result<M extends keyof Results> = Results[M];
type Subscription = {
  kind: "subscription";
  command: SubscriptionCommand;
  resume?: SubscriptionCommand;
  wire?: string;
  frame: (value: LiveFrame, command: SubscriptionCommand) => void;
  status?: (value: string) => void;
  failures: number;
  retry?: ReturnType<typeof setTimeout>;
};
type Pending = {
  kind: "request";
  wire: string;
  call: Call;
  sent: boolean;
  finish: (error?: unknown, result?: Results[keyof Results]) => void;
};
type Operation = Subscription | Pending;
type MarketStatus = components["schemas"]["MarketStatus"];
export type ArchiveProgress = components["schemas"]["ArchiveProgress"];
/** One bounded connection: persistent subscriptions reconnect; one-shot requests fail once. */
export class LiveSocket {
  private statusListeners = new Set<() => void>();
  private orderStatus: MarketStatus = "unavailable";
  private archive?: ArchiveProgress;
  private availability: Readonly<{
    status: MarketStatus;
    generation: number;
  }> = { status: "unavailable", generation: 0 };
  readonly statusSnapshot = () => this.availability;
  readonly orderStatusSnapshot = () => this.orderStatus;
  readonly archiveSnapshot = () => this.archive;
  private publishStatus(
    status: MarketStatus,
    orders = status,
    archive?: ArchiveProgress,
  ) {
    const archiveChanged =
      this.archive?.downloaded_rows !== archive?.downloaded_rows ||
      this.archive?.total_rows !== archive?.total_rows ||
      this.archive?.earliest_available_at !== archive?.earliest_available_at;
    if (
      status === this.availability.status &&
      orders === this.orderStatus &&
      !archiveChanged
    )
      return;
    if (status !== this.availability.status) {
      const generation =
        this.availability.generation +
        Number(
          this.availability.status === "available" && status !== "available",
        );
      this.availability = { status, generation };
    }
    this.orderStatus = orders;
    if (archiveChanged) this.archive = archive;
    for (const callback of this.statusListeners) callback();
  }
  watchStatus(callback: (status: MarketStatus) => void, scope?: "orders") {
    let previous: MarketStatus | undefined;
    const notify = () => {
      const status =
        scope === "orders" ? this.orderStatus : this.availability.status;
      if (status === previous) return;
      previous = status;
      callback(status);
    };
    const unsubscribe = this.watchAvailability(notify);
    notify();
    return unsubscribe;
  }
  readonly watchAvailability = (notify: () => void) => {
    this.statusListeners.add(notify);
    this.ensureConnected();
    return () => {
      this.statusListeners.delete(notify);
      this.closeIdle();
    };
  };
  private listeners = new Map<string, Subscription>();
  private operations = new Map<string, Operation>();
  private pending = new Set<Pending>();
  private socket?: WebSocket;
  private get opened() {
    return this.socket?.readyState === WebSocket.OPEN;
  }
  private timer?: ReturnType<typeof setTimeout>;
  private handshake?: ReturnType<typeof setTimeout>;
  private failures = 0;
  private sequence = 0;
  onCommandError?: (
    frame: Extract<LiveFrame, { type: "command_error" }>,
  ) => void;
  constructor(private random: () => number = Math.random) {}
  private id() {
    return `op.${++this.sequence}`;
  }
  subscribe(
    command: SubscriptionCommand,
    frame: Subscription["frame"],
    status?: Subscription["status"],
  ) {
    const previous = this.listeners.get(command.id);
    const listener: Subscription = {
      kind: "subscription",
      command,
      frame,
      status,
      failures: 0,
    };
    this.listeners.set(command.id, listener);
    if (previous) this.release(previous);
    if (this.listeners.get(command.id) === listener) {
      if (this.opened) this.start(listener);
      else {
        status?.("Connecting");
        this.ensureConnected();
      }
    }
    return () => {
      if (this.listeners.get(command.id) !== listener) return;
      this.listeners.delete(command.id);
      this.release(listener);
      this.closeIdle();
    };
  }
  update(command: SubscriptionCommand) {
    const listener = this.listeners.get(command.id);
    if (
      !listener ||
      JSON.stringify(listener.command) === JSON.stringify(command)
    )
      return false;
    listener.command = command;
    listener.resume = undefined;
    listener.failures = 0;
    this.restart(listener);
    return true;
  }
  /** Update the query to resume after transport loss without restarting live work. */
  remember(command: SubscriptionCommand) {
    const listener = this.listeners.get(command.id);
    if (listener) listener.resume = command;
  }
  retry(id: string) {
    const listener = this.listeners.get(id);
    if (listener) {
      listener.failures = 0;
      this.restart(listener);
    }
  }
  request<M extends Call["method"]>(
    call: Extract<Call, { method: M }>,
    signal?: AbortSignal,
  ): Promise<Result<M>> {
    if (signal?.aborted) return Promise.reject(signal.reason);
    if (this.pending.size >= 8)
      return Promise.reject(
        new ApiFailure(
          "capacity_exceeded",
          "Too many pending WebSocket requests",
        ),
      );
    return new Promise((resolve, reject) => {
      const wire = this.id();
      let done = false;
      let operation: Pending;
      let timeout: ReturnType<typeof setTimeout>;
      const finish = (
        error?: unknown,
        result?: Results[keyof Results],
        cancel = false,
      ) => {
        if (done) return;
        done = true;
        clearTimeout(timeout);
        signal?.removeEventListener("abort", abort);
        this.operations.delete(wire);
        this.pending.delete(operation);
        if (cancel && operation.sent) this.send({ type: "cancel", id: wire });
        if (error !== undefined) reject(error);
        else resolve(result as Result<M>);
        this.closeIdle();
      };
      const abort = () =>
        finish(
          signal?.reason ?? new DOMException("Aborted", "AbortError"),
          undefined,
          true,
        );
      operation = { kind: "request", wire, call, sent: false, finish };
      timeout = setTimeout(
        () =>
          finish(
            new ApiFailure("timed_out", "WebSocket request timed out"),
            undefined,
            true,
          ),
        35000,
      );
      this.pending.add(operation);
      this.operations.set(wire, operation);
      signal?.addEventListener("abort", abort, { once: true });
      if (this.opened) this.sendRequest(operation);
      else this.ensureConnected();
    });
  }
  private send(value: components["schemas"]["Command"]) {
    if (!this.opened || !this.socket) return false;
    try {
      this.socket.send(JSON.stringify(value));
      return true;
    } catch {
      this.disconnected(this.socket);
      return false;
    }
  }
  private release(listener: Subscription, cancel = true) {
    clearTimeout(listener.retry);
    listener.retry = undefined;
    if (listener.wire) {
      const wire = listener.wire;
      listener.wire = undefined;
      this.operations.delete(wire);
      if (cancel) this.send({ type: "cancel", id: wire });
    }
  }
  private start(listener: Subscription) {
    if (listener.resume) {
      listener.command = listener.resume;
      listener.resume = undefined;
    }
    listener.status?.("Connecting");
    if (this.listeners.get(listener.command.id) !== listener || !this.opened)
      return;
    const wire = this.id();
    listener.wire = wire;
    this.operations.set(wire, listener);
    this.send({ ...listener.command, id: wire });
  }
  private restart(listener: Subscription) {
    this.release(listener);
    if (this.listeners.get(listener.command.id) === listener && this.opened)
      this.start(listener);
  }
  private ensureConnected() {
    if (!this.socket && !this.timer) this.connect();
  }
  private closeIdle() {
    if (this.listeners.size || this.pending.size || this.statusListeners.size)
      return;
    clearTimeout(this.timer);
    this.timer = undefined;
    this.failures = 0;
    this.publishStatus("unavailable");
    this.detach();
  }
  private detach() {
    clearTimeout(this.handshake);
    this.handshake = undefined;
    const socket = this.socket;
    this.socket = undefined;
    if (!socket) return;
    socket.onopen = socket.onmessage = socket.onerror = socket.onclose = null;
    socket.close();
  }
  private disconnected(socket: WebSocket) {
    if (this.socket !== socket) return;
    this.detach();
    // Detach old work before notifying callers: callbacks may enqueue new work.
    const pending = [...this.pending];
    const listeners = [...this.listeners.values()];
    this.operations.clear();
    for (const listener of listeners) {
      clearTimeout(listener.retry);
      listener.retry = undefined;
      listener.wire = undefined;
    }
    if (this.listeners.size || this.statusListeners.size)
      this.timer = setTimeout(
        () => this.connect(),
        retryDelay(this.failures++, this.random),
      );
    this.publishStatus("unavailable");
    const error = new ApiFailure(
      "unavailable",
      "WebSocket disconnected; retry the request",
    );
    for (const operation of pending) operation.finish(error);
    for (const listener of listeners)
      if (this.listeners.get(listener.command.id) === listener)
        listener.status?.("Reconnecting");
  }
  private connect() {
    this.timer = undefined;
    if (
      this.socket ||
      (!this.listeners.size && !this.pending.size && !this.statusListeners.size)
    )
      return;
    let socket: WebSocket;
    try {
      socket = new WebSocket(
        `${location.protocol === "https:" ? "wss:" : "ws:"}//${location.host}/ws`,
      );
    } catch {
      for (const operation of [...this.pending])
        operation.finish(
          new ApiFailure("unavailable", "WebSocket is unavailable"),
        );
      if (this.listeners.size || this.statusListeners.size)
        this.timer = setTimeout(
          () => this.connect(),
          retryDelay(this.failures++, this.random),
        );
      return;
    }
    this.socket = socket;
    this.handshake = setTimeout(() => this.disconnected(socket), 10000);
    for (const listener of this.listeners.values())
      listener.status?.("Connecting");
    socket.onopen = () => {
      if (this.socket !== socket) return;
      clearTimeout(this.handshake);
      this.handshake = undefined;
      for (const listener of this.listeners.values()) {
        if (this.socket !== socket) return;
        this.start(listener);
      }
      for (const operation of this.pending) {
        if (this.socket !== socket) return;
        this.sendRequest(operation);
      }
    };
    socket.onmessage = (event) => {
      if (this.socket !== socket) return;
      let value: LiveFrame;
      try {
        value = parseFrame(event.data);
      } catch {
        this.disconnected(socket);
        return;
      }
      if (value.type === "market.status") {
        this.failures = 0;
        this.publishStatus(
          value.status,
          value.orders ?? value.status,
          value.archive,
        );
        return;
      }
      if (value.type === "command_error") {
        this.onCommandError?.(value);
        return;
      }
      const operation = this.operations.get(value.id);
      if (!operation) return;
      if (operation.kind === "request") {
        if (value.type === "error")
          operation.finish(
            new ApiFailure(
              value.error.code,
              value.error.message,
              value.error.retry_after_ms ?? undefined,
            ),
          );
        else if (
          value.type === "result" &&
          value.method === operation.call.method
        ) {
          if (value.method === "orders.query") {
            const { type: _, method: __, id: ___, ...read } = value;
            operation.finish(undefined, read);
          } else operation.finish(undefined, value.data);
        } else this.disconnected(socket);
        return;
      }
      if (
        value.type === "result" ||
        ((value.type === "portfolio.snapshot" ||
          value.type === "portfolio.progress") &&
          operation.command.type !== "portfolio.watch") ||
        ((value.type === "feed.snapshot" || value.type === "feed.events") &&
          operation.command.type !== "feed.watch") ||
        (value.type === "valuation.snapshot" &&
          operation.command.type !== "valuation.watch") ||
        (value.type === "catalog.versions" &&
          operation.command.type !== "catalog.watch") ||
        ((value.type === "orders.snapshot" ||
          value.type === "orders.changed") &&
          operation.command.type !== "orders.watch")
      ) {
        this.disconnected(socket);
        return;
      }
      if (value.type === "error") {
        this.release(operation, false);
        operation.frame(
          { ...value, id: operation.command.id },
          operation.command,
        );
        if (
          this.listeners.get(operation.command.id) !== operation ||
          operation.wire !== undefined ||
          this.socket !== socket
        )
          return;
        if (
          [
            "unavailable",
            "capacity_exceeded",
            "restart_read",
            "timed_out",
          ].includes(value.error.code)
        ) {
          clearTimeout(operation.retry);
          operation.retry = setTimeout(
            () => {
              operation.retry = undefined;
              if (
                this.listeners.get(operation.command.id) === operation &&
                this.opened
              )
                this.restart(operation);
            },
            retryDelay(operation.failures++, this.random),
          );
        }
      } else {
        operation.frame(
          { ...value, id: operation.command.id },
          operation.command,
        );
        if (this.operations.get(value.id) !== operation) return;
        clearTimeout(operation.retry);
        operation.retry = undefined;
        operation.failures = 0;
        this.failures = 0;
      }
    };
    socket.onerror = () => this.disconnected(socket);
    socket.onclose = () => this.disconnected(socket);
  }
  private sendRequest(operation: Pending) {
    if (operation.sent) return;
    operation.sent = true;
    this.send({ type: "request", id: operation.wire, ...operation.call });
  }
}
export const liveSocket = new LiveSocket();
