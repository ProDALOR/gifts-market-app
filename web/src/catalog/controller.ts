import { allCollections, preferredSelector } from "./aliases.ts";
import { catalog, collectionCatalog } from "../market.ts";
import type {
  Catalog,
  CatalogOption,
  CatalogVersions,
  Collection,
} from "../market.ts";
import { liveSocket } from "../live-socket.ts";
import type { LiveSocket } from "../live-socket.ts";
import { CatalogResource } from "./resource.ts";
const emptyOptions: ReadonlyMap<string, CatalogOption> = new Map();
const emptyCatalog: Catalog = {
  backdrops: [],
  patterns: [],
  collections: [],
  venues: [],
  currencies: [],
  books: [],
};
export type CatalogState = {
  selectedId: string;
  types: Collection[];
  venues: Catalog["venues"];
  directory: Catalog["books"];
  item?: Collection;
  options: ReadonlyMap<string, CatalogOption>;
  previewOptions: ReadonlyMap<string, CatalogOption>;
  names: Map<string, string>;
  catalogLoading: boolean;
  startupError: string;
  optionsError: string;
  optionsLoading: boolean;
};
type Options = ReadonlyMap<string, CatalogOption>;
type CollectionDetails = { collection: Collection; options: Options };
type Entry = { resource: CatalogResource<CollectionDetails>; used: number };
export type CatalogMode = "directory" | "collection";
const COLLECTION_REFRESH_MS = 60_000;
const MAX_PREVIEWS = 32;

/** Prioritize the visible row over overscan when a grid spans many collections. */
export function previewCollections(
  start: number,
  end: number,
  anchor: number,
  collectionAt: (index: number) => string | undefined,
) {
  const ids = new Set<string>();
  const split = Math.max(start, Math.min(anchor, end));
  for (let i = 0; i < end - start && ids.size < MAX_PREVIEWS; i++) {
    const index = split + i;
    const id = collectionAt(index < end ? index : start + index - end);
    if (id) ids.add(id);
  }
  const next = [...ids];
  return (previous: string[]) =>
    previous.length === next.length && previous.every((id, i) => id === next[i])
      ? previous
      : next;
}
export type CatalogDependencies = {
  catalog: typeof catalog;
  collection: typeof collectionCatalog;
  socket: Pick<LiveSocket, "subscribe" | "update" | "retry">;
  random: () => number;
};
/** Owns catalog requests, revision reconciliation and bounded retention; independent of React. */
export class CatalogController {
  private directory: CatalogResource<Catalog>;
  private collections = new Map<string, Entry>();
  private listeners = new Set<() => void>();
  private selectedId = "";
  private previewIds: string[] = [];
  private previewMaps: Options[] = [];
  private watches = new Map<
    string,
    { ids: string[]; stop: () => void; error: string }
  >();
  private sequence = 0;
  private manifest?: CatalogVersions;
  private fallback = false;
  private fallbackTimer?: ReturnType<typeof setTimeout>;

  private mode?: CatalogMode;
  private closed = false;
  private liveError = "";

  private materialized = emptyCatalog;
  private types: Collection[] = [];
  private sharedOptions: Options = emptyOptions;
  private state: CatalogState = {
    selectedId: "",
    types: [],
    venues: [],
    directory: [],
    options: emptyOptions,
    previewOptions: emptyOptions,
    names: new Map(),
    catalogLoading: true,
    startupError: "",
    optionsError: "",
    optionsLoading: false,
  };
  private deps: CatalogDependencies;
  constructor(deps: Partial<CatalogDependencies> = {}) {
    this.deps = {
      catalog,
      collection: collectionCatalog,
      socket: liveSocket,
      random: Math.random,
      ...deps,
    };
    this.directory = new CatalogResource(
      this.deps.catalog,
      () => this.reconcile(),
      () => {},
      this.deps.random,
    );
  }
  getSnapshot = () => this.state;
  peekOptions = (id: string) =>
    id ? this.collections.get(id)?.resource.value?.options : this.sharedOptions;
  peekCollection = (id: string) =>
    this.collections.get(id)?.resource.value?.collection;
  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };
  start(mode: CatalogMode = "directory") {
    if (this.mode || this.closed) return;
    this.mode = mode;
    if (mode === "directory") {
      // HTTP remains usable when the catalog watch cannot connect.
      this.fallbackTimer = setTimeout(() => this.useFallback(), 1000);
      this.updateWatch();
    } else {
      this.revalidateFocusedCollection();
    }
    this.reconcile();
  }
  select(id: string) {
    this.scope(id, this.previewIds);
  }
  previews(ids: readonly string[]) {
    this.scope(this.selectedId, ids);
  }
  /** Reconcile selected and retained collections together before evicting unused options. */
  scope(id: string, previews: readonly string[]) {
    if (this.closed) return;
    const next = [...new Set(previews.filter(Boolean))].slice(0, MAX_PREVIEWS);
    const selectedChanged = this.selectedId !== id;
    const previewsChanged =
      next.length !== this.previewIds.length ||
      next.some((value, index) => value !== this.previewIds[index]);
    if (!selectedChanged && !previewsChanged) return;

    if (selectedChanged) {
      this.selectedId = id;
      const entry = this.collections.get(id);
      if (entry) entry.used = ++this.sequence;
      if (this.mode === "collection") this.revalidateFocusedCollection();
    }
    if (previewsChanged) {
      this.previewIds = next;
      for (const id of next) {
        const entry = this.collections.get(id);
        if (entry) entry.used = ++this.sequence;
      }
    }
    this.reconcile();
  }
  private retryWatches() {
    for (const [id, watch] of this.watches)
      if (watch.error) this.deps.socket.retry(id);
  }
  retryCatalog = () => {
    this.retryWatches();
    if (this.directory.error || this.directory.value === undefined)
      this.directory.reload();
  };
  retryOptions = () => {
    this.retryWatches();
    this.collections.get(this.selectedId)?.resource.reload();
    if (this.mode === "directory" && this.directory.error)
      this.directory.reload();
  };
  suspend() {
    if (!this.mode || this.closed) return;
    this.mode = undefined;
    clearTimeout(this.fallbackTimer);
    const watches = [...this.watches.values()];
    this.watches.clear();
    for (const watch of watches) watch.stop();
    this.manifest = undefined;
    this.fallback = false;
    this.liveError = "";
    this.directory.activate(false);
    for (const entry of this.collections.values())
      entry.resource.activate(false);
    this.publish();
  }
  close() {
    if (this.closed) return;
    this.suspend();
    this.closed = true;
    this.directory.dispose();
    for (const entry of this.collections.values()) entry.resource.dispose();
    this.listeners.clear();
  }
  private wanted() {
    if (this.mode === "collection")
      return this.selectedId ? [this.selectedId] : [];
    return [
      ...new Set([this.selectedId, ...this.previewIds].filter(Boolean)),
    ].slice(0, MAX_PREVIEWS);
  }
  private watchError() {
    return [...this.watches.values()].find((watch) => watch.error)?.error || "";
  }
  private useFallback() {
    if (this.mode !== "directory" || this.closed || this.fallback) return;
    this.fallback = true;
    // A resumed cache must also validate over HTTP when no live revision arrives.
    if (!this.manifest) {
      if (this.directory.value !== undefined) this.directory.reload();
      for (const id of this.wanted()) {
        const resource = this.collections.get(id)?.resource;
        if (resource?.value !== undefined) resource.reload();
      }
    }
    this.reconcile();
  }
  private updateWatch() {
    if (this.mode !== "directory" || this.closed) return;
    const retained = [...this.collections]
      .filter(([, entry]) => entry.resource.value !== undefined)
      .sort((a, b) => b[1].used - a[1].used)
      .map(([id]) => id);
    const wanted = this.wanted();
    const remaining = new Set(wanted);
    for (const id of retained) {
      if (remaining.size >= 8) break;
      remaining.add(id);
    }
    const count = Math.max(1, Math.ceil(remaining.size / 8));
    for (const [id, watch] of this.watches) {
      const index = id === "catalog" ? 0 : Number(id.slice(8));
      if (index >= count) {
        watch.stop();
        this.watches.delete(id);
      }
    }
    this.liveError = this.watchError();
    // Keep retained collections on their existing wire. One viewport change
    // should fill a single vacancy, not shift every sorted batch.
    const groups = Array.from({ length: count }, (_, i) => {
      const id = i ? `catalog.${i}` : "catalog";
      const ids =
        this.watches.get(id)?.ids.filter((key) => remaining.delete(key)) ?? [];
      return { id, ids };
    });
    const additions = remaining.values();
    for (const { id, ids: collection_ids } of groups) {
      while (collection_ids.length < 8) {
        const next = additions.next();
        if (next.done) break;
        collection_ids.push(next.value);
      }
      collection_ids.sort();
      const command = { type: "catalog.watch" as const, id, collection_ids };
      const watch = this.watches.get(id);
      if (watch) {
        if (
          watch.ids.length !== collection_ids.length ||
          watch.ids.some((key, i) => key !== collection_ids[i])
        ) {
          watch.ids = collection_ids;
          this.deps.socket.update(command);
        }
        continue;
      }
      const entry = { ids: collection_ids, stop: () => {}, error: "" };
      this.watches.set(id, entry);
      entry.stop = this.deps.socket.subscribe(
        command,
        (frame) => {
          if (this.closed || this.watches.get(id) !== entry) return;
          if (frame.type === "catalog.versions") {
            entry.error = "";
            this.liveError = this.watchError();
            this.fallback = !!this.liveError;
            this.manifest = {
              directory: frame.versions.directory,
              collections: {
                ...this.manifest?.collections,
                ...frame.versions.collections,
              },
            };
            clearTimeout(this.fallbackTimer);
            this.directory.setTarget(frame.versions.directory);
            for (const [key, resource] of this.collections)
              if (Object.hasOwn(frame.versions.collections, key))
                resource.resource.setTarget(frame.versions.collections[key]);
            this.reconcile();
          } else if (frame.type === "error") {
            entry.error = `Catalog live updates: ${frame.error.message}`;
            this.liveError = this.watchError();
            this.useFallback();
            this.publish();
          }
        },
        (status) => {
          if (this.closed || this.watches.get(id) !== entry) return;
          if (status === "Reconnecting") {
            entry.error = "Catalog live updates are reconnecting";
            this.liveError = this.watchError();
          }
          this.publish();
        },
      );
    }
  }
  private revalidateFocusedCollection() {
    const resource = this.collections.get(this.selectedId)?.resource;
    if (!resource) return;
    if (resource.target === null) {
      resource.reload();
      resource.setTarget(undefined);
    } else if (
      resource.loadedAt !== undefined &&
      Date.now() - resource.loadedAt >= COLLECTION_REFRESH_MS
    ) {
      resource.reload();
    }
  }
  private entry(id: string) {
    let entry = this.collections.get(id);
    if (entry) return entry;
    const resource = new CatalogResource<CollectionDetails>(
      async (signal, received) => {
        const page = await this.deps.collection(id, signal, received);
        const options = new Map<string, CatalogOption>();
        for (const model of page.models)
          options.set(model.id, { ...model, kind: "model" });
        for (const backdrop of page.backdrops)
          options.set(backdrop.id, { ...backdrop, kind: "backdrop" });
        for (const pattern of page.patterns)
          options.set(pattern.id, { ...pattern, kind: "pattern" });
        return { collection: page.collection, options };
      },
      () => this.reconcile(),
      () => this.admit(id),
      this.deps.random,
    );
    entry = { resource, used: ++this.sequence };
    this.collections.set(id, entry);
    return entry;
  }
  private admit(id: string) {
    const others = [...this.collections]
      .filter(([key, e]) => key !== id && e.resource.loading)
      .sort((a, b) => a[1].used - b[1].used);
    if (id !== this.selectedId && others.length >= 2) return false;
    while (others.length >= 2) {
      const [key, entry] = others.shift()!;
      entry.resource.dispose();
      this.collections.delete(key);
    }
  }
  private prune() {
    const wanted = new Set(this.wanted());
    const capacity = Math.max(8, wanted.size);
    for (const [id, entry] of this.collections)
      if (
        !wanted.has(id) &&
        !entry.resource.loading &&
        entry.resource.value === undefined
      ) {
        entry.resource.dispose();
        this.collections.delete(id);
      }
    const retained = [...this.collections]
      .filter(([, e]) => e.resource.value !== undefined)
      .sort((a, b) => a[1].used - b[1].used);
    for (const [id, entry] of retained)
      if (!wanted.has(id) && entry.resource.value!.options.size > 10000) {
        entry.resource.dispose();
        this.collections.delete(id);
      }
    const bounded = retained.filter(
      ([id, e]) =>
        this.collections.has(id) && e.resource.value!.options.size <= 10000,
    );
    let size = bounded.reduce(
      (total, [, e]) => total + e.resource.value!.options.size,
      0,
    );
    while (bounded.length > capacity || size > (capacity > 8 ? 16000 : 10000)) {
      const index = bounded.findIndex(([id]) => !wanted.has(id));
      if (index < 0) break;
      const [id, entry] = bounded.splice(index, 1)[0];
      size -= entry.resource.value!.options.size;
      entry.resource.dispose();
      this.collections.delete(id);
    }
  }
  private reconciling = false;
  private reconcile() {
    if (this.closed || this.reconciling) return;
    this.reconciling = true;
    try {
      const directory = this.directory.value;
      if (directory && directory !== this.materialized) {
        const old = new Map(this.types.map((row) => [row.id, row]));
        this.types = directory.collections
          .map((row) => {
            const previous = old.get(row.id);
            return previous && JSON.stringify(previous) === JSON.stringify(row)
              ? previous
              : row;
          })
          .sort((a, b) => a.name.localeCompare(b.name));
        this.sharedOptions = new Map(
          [
            ...(directory.backdrops ?? []).map((row) => ({
              ...row,
              kind: "backdrop" as const,
            })),
            ...(directory.patterns ?? []).map((row) => ({
              ...row,
              kind: "pattern" as const,
            })),
          ].map((row) => {
            const id = preferredSelector(row)!;
            return [id, { ...row, id }];
          }),
        );
        this.materialized = directory;
      }
      const focused = this.mode === "collection";
      const allowed =
        this.mode === "directory" && (!!this.manifest || this.fallback);
      this.directory.activate(allowed);
      const wanted = this.wanted();
      for (const [id, entry] of this.collections)
        if (
          !wanted.includes(id) ||
          (!focused && (!allowed || !this.types.some((row) => row.id === id)))
        )
          entry.resource.activate(false);
      for (const id of wanted) {
        if (!focused && (!allowed || !this.types.some((row) => row.id === id)))
          continue;
        const entry = this.entry(id);
        const known = this.manifest?.collections;
        if (known && Object.hasOwn(known, id))
          entry.resource.setTarget(known[id]);
        const running = [...this.collections.values()].filter(
          (e) => e.resource.loading,
        ).length;
        // The selected picker may replace abandoned work; previews wait their turn.
        entry.resource.activate(
          focused ||
            (allowed &&
              (id === this.selectedId ||
                entry.resource.loading ||
                running < 2) &&
              ((!!known && Object.hasOwn(known, id)) || this.fallback)),
        );
      }
      this.prune();
      this.updateWatch();
      this.publish();
    } finally {
      this.reconciling = false;
    }
  }
  private publish() {
    if (this.closed) return;
    const directory = this.directory.value ?? emptyCatalog;
    const focused = this.mode === "collection";
    const resource = this.collections.get(this.selectedId)?.resource;
    const item = focused
      ? resource?.value?.collection
      : this.selectedId
        ? this.types.find((row) => row.id === this.selectedId)
        : allCollections;
    const options = this.selectedId
      ? (resource?.value?.options ?? emptyOptions)
      : this.sharedOptions;
    const previous = this.state;
    const maps = focused
      ? this.previewMaps
      : [...this.collections.values()].flatMap((e) =>
          e.resource.value ? [e.resource.value.options] : [],
        );
    const sameMaps =
      maps.length === this.previewMaps.length &&
      maps.every((map, i) => map === this.previewMaps[i]);
    const previewOptions = sameMaps
      ? previous.previewOptions
      : new Map(maps.flatMap((map) => [...map]));
    this.previewMaps = maps;
    const names =
      previous.types === this.types &&
      previous.venues === directory.venues &&
      previous.previewOptions === previewOptions
        ? previous.names
        : new Map(
            [
              ...this.types,
              ...directory.venues,
              ...previewOptions.values(),
            ].map((row) => [row.id, row.name]),
          );
    const next: CatalogState = {
      selectedId: this.selectedId,
      types: this.types,
      venues: directory.venues,
      directory: directory.books,
      item,
      options,
      previewOptions,
      names,
      catalogLoading:
        this.directory.value === undefined && !this.directory.error,
      startupError: this.directory.error || this.liveError,
      optionsError: resource?.error ?? "",
      optionsLoading:
        !!(focused ? this.selectedId : item?.id) &&
        (!!resource?.loading ||
          (resource?.value === undefined && !resource?.error)),
    };
    if (
      Object.keys(next).some(
        (key) =>
          next[key as keyof CatalogState] !==
          previous[key as keyof CatalogState],
      )
    ) {
      this.state = next;
      for (const listener of this.listeners) listener();
    }
  }
}
