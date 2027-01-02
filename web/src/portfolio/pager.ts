import type { components } from "../gen/api";
export type PortfolioPage = components["schemas"]["PortfolioPageResponse"];
export type PortfolioReadQuery = components["schemas"]["PortfolioReadQuery"];
export type PortfolioRows = {
  // Keep scroll space for visited pages without displaying prices from a different version.
  items: (PortfolioPage["items"][number] | undefined)[];
  anchor?: number;
  selection?: PortfolioPage["selection"];
  version?: string;
  /** Continuation identity may include resolved catalog aliases in addition to inventory data. */
  pageVersion?: string;
  hasMore: boolean;
  loading: boolean;
  error: string;
};
export const emptyRows = (): PortfolioRows => ({
  items: [],
  hasMore: false,
  loading: false,
  error: "",
});
type Query = Omit<PortfolioReadQuery, "offset" | "limit" | "version">;
type Options = {
  query: Query;
  request: (
    query: PortfolioReadQuery,
    signal: AbortSignal,
  ) => Promise<PortfolioPage>;
  changed: (rows: PortfolioRows) => void;
  refreshSummary: () => void;
  initial?: PortfolioRows;
};
const PAGE_SIZE = 100;
const pageStart = (index: number) =>
  Math.floor(Math.max(0, index) / PAGE_SIZE) * PAGE_SIZE;
const pageSpan = (count: number) =>
  Math.max(1, Math.ceil(count / PAGE_SIZE)) * PAGE_SIZE;
/** Desired coverage survives cancellation and version changes. Rows commit atomically. */
export class PortfolioPager {
  private rows: PortfolioRows;
  private version?: string;
  private request?: AbortController;
  private waiting?: string;
  private paused = false;
  private disposed = false;
  private restart = false;
  private aliasRestarts = 0;
  private desired: number;
  private ids = new Set<string>();
  private readonly aliases: boolean;
  private viewport: { start: number; end: number; anchor: number };
  setVisibleRange(start: number, end: number, anchor = start) {
    const previous = this.viewport;
    this.viewport = { start, end, anchor };
    if (this.rows.error || this.version !== this.rows.version || this.request)
      return;
    // Skipping work inside a page still lets a tall viewport span several missing pages.
    if (
      pageStart(start) !== pageStart(previous.start) ||
      pageStart(end - 1) !== pageStart(previous.end - 1) ||
      !this.rows.items[anchor]
    )
      void this.run();
  }
  private missing(limit: number, reset: boolean) {
    if (!limit) return [];
    const page = (index: number) => pageStart(Math.min(index, limit - 1));
    const { start, end, anchor } = this.viewport;
    const offsets = new Set([page(anchor)]);
    for (let offset = page(start); offset <= page(end - 1); offset += PAGE_SIZE)
      offsets.add(offset);
    if (limit > this.rows.items.length) offsets.add(page(limit - 1));
    return [...offsets].filter((offset) => reset || !this.rows.items[offset]);
  }
  constructor(private options: Options) {
    this.rows = options.initial ?? emptyRows();
    this.desired = pageSpan(this.rows.items.length);
    for (const item of this.rows.items) if (item) this.ids.add(item.id);
    const filters = options.query.filters;
    this.aliases =
      !!filters?.collection_id?.startsWith("@") ||
      [filters?.models, filters?.backdrops, filters?.patterns].some((group) =>
        group?.some((id) => id.startsWith("@")),
      );
    const anchor = this.rows.anchor ?? 0;
    this.viewport = { start: anchor, end: anchor + 1, anchor };
  }
  contains(id: string) {
    return this.ids.has(id);
  }
  current() {
    return this.rows;
  }
  private publish(patch: Partial<PortfolioRows>) {
    this.rows = { ...this.rows, ...patch };
    this.options.changed(this.rows);
  }
  update(version: string, inventory?: PortfolioRows["selection"]) {
    if (this.disposed) return;
    const resuming = this.paused;
    this.paused = false;
    if (this.waiting === version) return;
    this.waiting = undefined;
    const changed = version !== this.version;
    if (changed) {
      this.request?.abort();
      this.request = undefined;
      this.version = version;
      this.aliasRestarts = 0;
      // An empty inventory also proves every filtered selection is empty.
      if (inventory?.count === 0) {
        this.ids.clear();
        this.restart = false;
        this.desired = PAGE_SIZE;
        this.rows = { ...emptyRows(), version, selection: inventory };
        this.options.changed(this.rows);
        return;
      }
    }
    if (changed || resuming) void this.run();
  }
  loadMore = () => {
    if (
      this.disposed ||
      this.request ||
      this.waiting ||
      this.paused ||
      !this.version ||
      !this.rows.hasMore ||
      this.rows.error
    )
      return;
    this.desired = Math.max(this.desired, this.rows.items.length + PAGE_SIZE);
    void this.run();
  };
  retry = () => {
    if (this.disposed || this.paused || this.request) return;
    this.aliasRestarts = 0;
    if (this.waiting) this.options.refreshSummary();
    else void this.run();
  };
  pause() {
    this.paused = true;
    this.request?.abort();
    this.request = undefined;
  }
  dispose() {
    this.disposed = true;
    this.request?.abort();
    this.request = undefined;
  }
  private async run() {
    if (
      this.disposed ||
      this.paused ||
      this.waiting ||
      this.request ||
      !this.version
    )
      return;
    const version = this.version;
    const reset =
      this.restart || this.rows.version !== version || !this.rows.selection;
    let pageVersion = reset ? version : (this.rows.pageVersion ?? version);
    let restartAfter = false;
    const { aliases } = this;
    const missing = this.missing(
      reset ? this.desired : Math.min(this.desired, this.rows.selection!.count),
      reset,
    );
    if (!missing.length) {
      if (this.rows.loading || this.rows.error)
        this.publish({ loading: false, error: "" });
      return;
    }
    const stop = new AbortController();
    this.request = stop;
    const current = () =>
      !this.disposed &&
      !stop.signal.aborted &&
      this.request === stop &&
      this.version === version;
    const read = async (offset: number) => {
      const page = await this.options.request(
        {
          ...this.options.query,
          offset,
          limit: PAGE_SIZE,
          version: pageVersion,
        },
        stop.signal,
      );
      stop.signal.throwIfAborted();
      if (
        reset &&
        offset === 0 &&
        aliases &&
        /^[0-9a-f]{32}$/.test(page.version)
      )
        pageVersion = page.version;
      if (
        page.version !== pageVersion ||
        page.offset !== offset ||
        page.items.length !==
          Math.max(0, Math.min(PAGE_SIZE, page.selection.count - offset)) ||
        page.has_more !== offset + page.items.length < page.selection.count
      )
        throw new Error("Portfolio page did not match the requested coverage");
      return page;
    };
    this.publish({ loading: true, error: "" });
    try {
      // Alias resolution issues a selection-specific version on page zero.
      const first = await read(reset && aliases ? 0 : missing[0]);
      const count = first.selection.count;
      if (!reset && this.rows.selection?.count !== count)
        throw new Error("Portfolio count changed within one version");
      const target = Math.min(this.desired, count);
      const pages = [first];
      const second = this.missing(target, reset).find(
        (offset) => offset !== first.offset,
      );
      if (second !== undefined) pages.push(await read(second));
      if (!current()) return;
      const addedIds = new Set<string>();
      const items = reset
        ? Array<PortfolioRows["items"][number]>(target).fill(undefined)
        : this.rows.items.slice();
      for (const page of pages) {
        if (page.selection.count !== count)
          throw new Error("Portfolio count changed within one version");
        for (const [index, item] of page.items.entries()) {
          if (addedIds.has(item.id) || (!reset && this.ids.has(item.id)))
            throw new Error("Portfolio pages contained duplicate gifts");
          addedIds.add(item.id);
          items[page.offset + index] = item;
        }
      }
      if (reset) this.ids = addedIds;
      else for (const id of addedIds) this.ids.add(id);
      this.restart = false;
      this.aliasRestarts = 0;
      this.desired = pageSpan(target);
      this.publish({
        pageVersion,
        items,
        anchor: this.viewport.anchor,
        selection: reset ? first.selection : this.rows.selection,
        version,
        hasMore: items.length < count,
        loading: false,
        error: "",
      });
      // Recheck demand after an in-flight scroll, without fetching intervening pages.
      restartAfter = !!this.missing(target, false).length;
    } catch (error) {
      if (!current()) return;
      stop.abort();
      if (
        error &&
        typeof error === "object" &&
        (error as { code?: string }).code === "restart_read"
      ) {
        if (aliases && pageVersion !== version) {
          this.restart = true;
          if (this.aliasRestarts++ === 0) {
            restartAfter = true;
            this.publish({ loading: true, error: "" });
          } else
            this.publish({
              loading: false,
              error: "Gift filters changed while loading. Retry.",
            });
        } else {
          this.waiting = version;
          this.publish({ loading: true, error: "" });
          this.options.refreshSummary();
        }
      } else
        this.publish({
          loading: false,
          error:
            error instanceof Error
              ? error.message
              : "Could not load portfolio gifts",
        });
    } finally {
      if (this.request === stop) this.request = undefined;
      if (restartAfter) queueMicrotask(() => void this.run());
    }
  }
}
