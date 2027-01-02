import { retryableCode } from "../retry.ts";
import type { LiveSocket, LiveFrame } from "../live-socket.ts";
import { ApiFailure } from "../api-error.ts";
import {
  activityQuery,
  activitySnapshotKey,
  isRecentActivity,
  normalizeActivityFilters,
} from "./model.ts";
import type { ActivityEvent, ActivityFilters, ActivityQuery } from "./model.ts";
export const MAX_ACTIVITY_EVENTS = 4096;
const MAX_PENDING_EVENTS = 512;
type Transport = Pick<
  LiveSocket,
  "subscribe" | "remember" | "request" | "retry"
>;
export type ActivityState = {
  events: ActivityEvent[];
  pendingCount: number;
  pendingOverflow: boolean;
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
  pendingCount: 0,
  pendingOverflow: false,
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
  private pending: ActivityEvent[] = [];
  private visible = new Set<string>();
  private snapshot: ActivityEvent[] = [];
  private replacing = false;
  private paused = false;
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
    const changed = key !== this.key;
    if (changed) {
      this.key = key;
      this.visible.clear();
      this.cursor = null;
      this.pending = [];
      this.snapshot = [];
    }
    this.query = activityQuery(filters);
    this.replacing = filters.interesting_only === true;
    this.active = true;
    const generation = this.generation;
    this.publish(
      changed ? initial() : { status: "Connecting", ready: false, error: "" },
    );
    this.release = this.socket.subscribe(
      {
        type: "feed.watch",
        id: this.id,
        params: { ...this.query, after: this.replacing ? null : this.cursor },
      },
      (frame, command) => {
        if (
          !this.active ||
          generation !== this.generation ||
          command.type !== "feed.watch"
        )
          return;
        this.receive(frame, command.params.after ?? null);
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
  private reset(notice = "Feed history changed. Showing the latest activity.") {
    this.cancelPage();
    this.cursor = null;
    this.pending = [];
    this.snapshot = [];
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
      notice,
      pendingCount: 0,
      pendingOverflow: false,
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
          status: retryableCode(frame.error.code) ? "Retrying" : "Unavailable",
          error: frame.error.message,
        });
      return;
    }
    if (frame.type !== "feed.snapshot" && frame.type !== "feed.events") return;
    const baseline =
      frame.type === "feed.snapshot" &&
      (this.replacing ? !this.cursor : !after);
    if (baseline) {
      this.cancelPage();
    }
    this.cursor = frame.data.cursor;
    this.socket.remember({
      type: "feed.watch",
      id: this.id,
      params: { ...this.query!, after: this.replacing ? null : this.cursor },
    });
    let events = this.state.events;
    let pendingOverflow = this.state.pendingOverflow;
    if (this.replacing) {
      const now = Date.now();
      this.snapshot = frame.data.events
        .filter((event) => isRecentActivity(event, now))
        .reverse();
      if (baseline || !this.paused) {
        events = this.snapshot;
        this.pending = [];
      } else {
        const current = new Map(
          this.snapshot.map((event) => [activitySnapshotKey(event), event]),
        );
        // New quotes for visible gifts replace their rows in place. Only newly
        // eligible gifts wait behind the updates button.
        events = events.flatMap((event) => {
          const key = activitySnapshotKey(event);
          const replacement = current.get(key);
          current.delete(key);
          return replacement ? [replacement] : [];
        });
        this.pending = [...current.values()];
      }
    } else if (baseline) {
      this.pending = [];
      pendingOverflow = false;
      this.visible.clear();
      events = this.merge([], frame.data.events, true);
    } else if (this.paused) {
      if (frame.data.events.length) {
        const now = Date.now();
        const queued = new Set(this.pending.map((event) => event.id));
        const incoming: ActivityEvent[] = [];
        for (const event of frame.data.events) {
          if (
            this.visible.has(event.id) ||
            queued.has(event.id) ||
            !isRecentActivity(event, now)
          )
            continue;
          queued.add(event.id);
          incoming.push(event);
        }
        if (incoming.length) {
          this.pending = incoming.reverse().concat(this.pending);
          if (this.pending.length > MAX_PENDING_EVENTS) {
            pendingOverflow = true;
            this.pending.length = MAX_PENDING_EVENTS;
          }
        }
      }
    } else {
      events = this.merge(events, frame.data.events, true);
    }
    const capped = events.length >= MAX_ACTIVITY_EVENTS;
    if (capped) this.cancelPage();
    this.publish({
      events,
      pendingCount: this.pending.length,
      pendingOverflow,
      ready: true,
      error: "",
      status: !baseline && frame.data.more ? "Catching up" : "Live",
      ...(baseline || this.replacing
        ? {
            hasMore: !this.replacing && frame.data.more,
            loadingMore: false,
            pageError: "",
          }
        : {}),
      ...(capped ? { hasMore: false, loadingMore: false, pageError: "" } : {}),
    });
  }
  /** Incoming pages are chronological; visible rows are newest first. Never compare opaque IDs. */
  private merge(old: ActivityEvent[], rows: ActivityEvent[], newer: boolean) {
    if (!rows.length) return old;
    const incoming: ActivityEvent[] = [];
    for (let i = rows.length - 1; i >= 0; i--) {
      const event = rows[i];
      if (this.visible.has(event.id)) continue;
      this.visible.add(event.id);
      incoming.push(event);
    }
    if (!incoming.length) return old;
    const events = newer ? incoming.concat(old) : old.concat(incoming);
    while (events.length > MAX_ACTIVITY_EVENTS)
      this.visible.delete(events.pop()!.id);
    return events;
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
      const events = this.merge(this.state.events, page.events, false);
      this.publish({
        events,
        hasMore:
          page.more &&
          events.length < MAX_ACTIVITY_EVENTS &&
          events.at(-1)?.id !== before,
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
  readonly expirePendingSales = (now: number) => {
    if (this.pending.every((event) => isRecentActivity(event, now))) return;
    this.pending = this.pending.filter((event) => isRecentActivity(event, now));
    this.publish({ pendingCount: this.pending.length });
  };
  readonly setPaused = (paused: boolean) => {
    this.paused = paused;
    if (!paused && this.active) this.reveal();
  };
  private reveal() {
    if (this.state.pendingOverflow) {
      this.reset("");
      this.retry();
      return;
    }
    if (!this.pending.length) return;
    const now = Date.now();
    const events = this.replacing
      ? this.snapshot.filter((event) => isRecentActivity(event, now))
      : this.merge(
          this.state.events,
          this.pending
            .filter((event) => isRecentActivity(event, now))
            .reverse(),
          true,
        );
    if (events.length >= MAX_ACTIVITY_EVENTS) this.cancelPage();
    this.pending = [];
    this.publish({
      events,
      pendingCount: 0,
      pendingOverflow: false,
      ...(events.length >= MAX_ACTIVITY_EVENTS
        ? { hasMore: false, loadingMore: false }
        : {}),
    });
  }
  readonly retry = () => this.socket.retry(this.id);
}
