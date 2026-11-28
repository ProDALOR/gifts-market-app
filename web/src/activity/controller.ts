import type { LiveSocket, LiveFrame } from "../live-socket.ts";
import { ApiFailure } from "../api-error.ts";
import { activityQuery, normalizeActivityFilters } from "./model.ts";
import type {
  ActivityEvent,
  ActivityFilters,
  ActivityPage,
  ActivityQuery,
} from "./model.ts";
export const MAX_ACTIVITY_EVENTS = 4096;
type Transport = Pick<
  LiveSocket,
  "subscribe" | "remember" | "request" | "retry"
>;
export type ActivityState = {
  events: ActivityEvent[];
  status:
    | "Connecting"
    | "Reconnecting"
    | "Catching up"
    | "Live"
    | "Retrying"
    | "Unavailable";
  ready: boolean;
  loadingMore: boolean;
  hasMore: boolean;
  error: string;
  pageError: string;
  notice: string;
};
const initial = (): ActivityState => ({
  events: [],
  status: "Connecting",
  ready: false,
  loadingMore: false,
  hasMore: false,
  error: "",
  pageError: "",
  notice: "",
});
/** One watch owns forward coverage; older queries never move its resume checkpoint. */
export class ActivityController {
  private state = initial();
  private listeners = new Set<() => void>();
  private key = "";
  private query?: ActivityQuery;
  private cursor: string | null = null;
  private release?: () => void;
  private page?: AbortController;
  private generation = 0;
  private active = false;
  private readonly id = "activity.watch";
  constructor(private socket: Transport) {}
  readonly getSnapshot = () => this.state;
  readonly subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };
  private cancelPage() {
    const page = this.page;
    this.page = undefined;
    page?.abort();
  }
  private publish(patch: Partial<ActivityState>) {
    if (
      Object.entries(patch).every(
        ([key, value]) => this.state[key as keyof ActivityState] === value,
      )
    )
      return;
    this.state = { ...this.state, ...patch };
    this.listeners.forEach((listener) => listener());
  }
  start(filters: ActivityFilters) {
    filters = normalizeActivityFilters(filters);
    const key = JSON.stringify(filters);
    if (this.active && key === this.key) return;
    this.stop();
    if (key !== this.key) {
      this.key = key;
      this.cursor = null;
      this.state = initial();
    }
    this.query = activityQuery(filters);
    this.active = true;
    const generation = this.generation;
    this.publish({ status: "Connecting", ready: false, error: "" });
    this.release = this.socket.subscribe(
      {
        type: "feed.watch",
        id: this.id,
        params: { ...this.query, after: this.cursor },
      },
      (frame, command) => {
        if (
          !this.active ||
          generation !== this.generation ||
          command.type !== "feed.watch"
        )
          return;
        this.receive(frame, command.params.after);
      },
      (status) => {
        if (this.active && generation === this.generation) {
          this.cancelPage();
          this.publish({
            status: status === "Reconnecting" ? "Reconnecting" : "Connecting",
            ready: false,
            loadingMore: false,
            pageError: "",
          });
        }
      },
    );
  }
  stop() {
    this.active = false;
    this.generation++;
    this.release?.();
    this.release = undefined;
    this.cancelPage();
    if (this.state.loadingMore) this.publish({ loadingMore: false });
  }
  private reset() {
    this.cancelPage();
    this.cursor = null;
    this.socket.remember({
      type: "feed.watch",
      id: this.id,
      params: this.query!,
    });
    this.publish({
      ready: false,
      loadingMore: false,
      hasMore: false,
      pageError: "",
      notice: "Feed history changed. Showing the latest activity.",
      status: "Reconnecting",
    });
  }
  private receive(frame: LiveFrame, after: string | null) {
    if (frame.type === "error") {
      this.cancelPage();
      if (frame.error.code === "restart_read") this.reset();
      else
        this.publish({
          ready: false,
          loadingMore: false,
          pageError: "",
          status: ["unavailable", "capacity_exceeded", "timed_out"].includes(
            frame.error.code,
          )
            ? "Retrying"
            : "Unavailable",
          error: frame.error.message,
        });
      return;
    }
    if (frame.type !== "feed.snapshot" && frame.type !== "feed.events") return;
    const baseline = frame.type === "feed.snapshot" && !after;
    if (baseline) {
      this.cancelPage();
    }
    this.cursor = frame.data.cursor;
    this.socket.remember({
      type: "feed.watch",
      id: this.id,
      params: { ...this.query!, after: this.cursor },
    });
    const events = this.merge(
      baseline ? [] : this.state.events,
      frame.data,
      true,
    );
    const capped = events.length >= MAX_ACTIVITY_EVENTS;
    if (capped) this.cancelPage();
    this.publish({
      events,
      ready: true,
      error: "",
      status: !baseline && frame.data.more ? "Catching up" : "Live",
      ...(baseline
        ? { hasMore: frame.data.more, loadingMore: false, pageError: "" }
        : {}),
      ...(capped ? { hasMore: false, loadingMore: false, pageError: "" } : {}),
    });
  }
  /** Incoming pages are chronological; visible rows are newest first. Never compare opaque IDs. */
  private merge(old: ActivityEvent[], page: ActivityPage, newer: boolean) {
    if (!page.events.length) return old;
    const ids = new Set(old.map((event) => event.id));
    const incoming = page.events
      .filter((event) => !ids.has(event.id))
      .reverse();
    if (!incoming.length) return old;
    return (newer ? [...incoming, ...old] : [...old, ...incoming]).slice(
      0,
      MAX_ACTIVITY_EVENTS,
    );
  }
  readonly loadMore = async () => {
    if (
      !this.active ||
      !this.state.ready ||
      this.page ||
      !this.state.hasMore ||
      !this.query
    )
      return;
    const before = this.state.events.at(-1)?.id;
    if (!before) return;
    const abort = new AbortController();
    this.page = abort;
    const generation = this.generation;
    this.publish({ loadingMore: true, pageError: "" });
    try {
      const page = await this.socket.request(
        { method: "feed.query", params: { ...this.query, before } },
        abort.signal,
      );
      if (!this.active || generation !== this.generation || this.page !== abort)
        return;
      const events = this.merge(this.state.events, page, false);
      this.publish({
        events,
        hasMore: page.more && events.length < MAX_ACTIVITY_EVENTS,
      });
    } catch (error) {
      if (!this.active || generation !== this.generation || this.page !== abort)
        return;
      if (error instanceof ApiFailure && error.code === "restart_read") {
        this.reset();
        this.socket.retry(this.id);
      } else
        this.publish({
          pageError:
            error instanceof Error
              ? error.message
              : "Could not load older activity",
        });
    } finally {
      if (this.page === abort) {
        this.page = undefined;
        this.publish({ loadingMore: false });
      }
    }
  };
  readonly retry = () => this.socket.retry(this.id);
}
