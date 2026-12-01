import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { TelegramContext } from "../telegram";
import type { CatalogOption, TraitFilters, TraitKey } from "../market";
import {
  AppNavigation,
  MarketLink,
  useHistoryState,
  useNavigation,
  useNavigationBack,
  useSharedCurrency,
} from "../app/navigation";
import { AppHeader } from "../app/header";
import { LoadingScreen } from "../app/loading-screen";
import { selectionAt, selectionHref } from "../market-selection";
import { resolveFilterSelectors, resolveSelector } from "../catalog/aliases";
import { useCatalog } from "../catalog/use-catalog";
import { CollectionRail } from "../collections/collection-picker";
import { TraitPickers } from "../collections/trait-pickers";
import { TraitPreview } from "../previews/trait-preview";
import { FloorsProvider } from "../valuation/floors";
import { VirtualGiftGrid } from "../orderbook/virtual-gift-grid";
import { TimelineRow } from "./timeline";
import { OrderDetails } from "../orderbook/order-details";
import { ScrollLoader } from "../orderbook/scroll-loader";
import { RelativeAge, useRelativeClock } from "../ui/relative-age";
import { Quote } from "../ui/market-controls";
import { VenueIcon } from "../ui/icons";
import { BackToTop } from "../ui/back-to-top";
import { ShareStatus, useSharing } from "../use-sharing";
import { useMarketStatus } from "../use-market-status";
import { MAX_ACTIVITY_EVENTS } from "./controller";
import { useActivity } from "./use-activity";
import {
  activityLabel,
  activityKinds,
  activityRows,
  activityTab,
  activityTabs,
  activityTime,
  discount,
  dealRows,
} from "./model";
import type { ActivityEvent, ActivityRow, DealSort } from "./model";
import "./activity.css";
import {
  activityFilters,
  activityParams,
  readActivityChoice,
} from "./selection";
import type { ActivityChoice } from "./selection";
const feedTabs = [
  ...(Object.keys(activityTabs) as (keyof typeof activityTabs)[]),
  "Deals",
] as const;
const dealSorts = { best: "Best deals", newest: "Newest" } satisfies Record<
  DealSort,
  string
>;
const keyOf = (row: ActivityRow) => row.key;
const SALE_MAX_AGE = 60 * 60 * 1000;
const emptyOptions: ReadonlyMap<string, CatalogOption> = new Map();
type FilterDraft = Pick<ActivityChoice, "collection" | "venue" | "traits">;
const traitLabels = {
  models: "models",
  backdrops: "backdrops",
  patterns: "symbols",
} satisfies Record<TraitKey, string>;

function checkSelection(
  choice: ActivityChoice,
  collection: string,
  currency: string,
  traits: TraitFilters,
) {
  try {
    return {
      filters: activityFilters(choice, collection, currency, traits),
      error: "",
    };
  } catch (error) {
    return { filters: null, error: (error as Error).message };
  }
}
export function FeedPage({ context }: { context: TelegramContext }) {
  const navigation = useNavigation();
  const [choice, setChoice] = useHistoryState<ActivityChoice>(
    "activity.filters",
    () => readActivityChoice(selectionAt(location)),
  );
  const [currency, setCurrency] = useSharedCurrency();
  const [open, setOpen] = useState<TraitKey>();
  const [draft, setDraft] = useState<FilterDraft | null>(null);
  const filtersOpen = draft !== null;
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const now = useRelativeClock();
  const tabs = useRef<HTMLDivElement>(null);
  const shouldScrollToTop = useRef(false);
  const [selected, setSelected] = useHistoryState<ActivityEvent | undefined>(
    "activity.preview",
    () => undefined,
  );
  const sharing = useSharing(
    context,
    JSON.stringify([choice, currency, selected?.id]),
  );
  const share = sharing.available
    ? (slug: string, currency_id: string) => {
        void sharing.share({ type: "gift", slug, currency_id });
      }
    : undefined;
  const [visibleCollections, setVisibleCollections] = useState<string[]>([]);
  const controls = useRef<HTMLElement>(null);
  const demanded = useMemo(
    () =>
      selected
        ? [
            ...new Set([
              selected.order.book.collection_id,
              ...visibleCollections,
            ]),
          ]
        : visibleCollections,
    [selected, visibleCollections],
  );
  const editing = draft || choice;
  const catalog = useCatalog(
    editing.collection,
    demanded,
    draft ? choice.collection : "",
  );
  const editingCollection = catalog.item?.id || editing.collection;
  const collection =
    choice.collection === editing.collection
      ? editingCollection
      : resolveSelector(catalog.types, choice.collection)?.id ||
        choice.collection;
  const appliedOptions =
    collection === editingCollection
      ? catalog.options
      : (catalog.optionsFor(collection) ?? emptyOptions);
  const traits = useMemo(
    () => resolveFilterSelectors(choice.traits, appliedOptions),
    [choice.traits, appliedOptions],
  );
  const selection = useMemo(
    () => checkSelection(choice, collection, currency, traits),
    [choice, collection, currency, traits],
  );
  const editingTraits = useMemo(
    () =>
      editing.traits === choice.traits && appliedOptions === catalog.options
        ? traits
        : resolveFilterSelectors(editing.traits, catalog.options),
    [editing.traits, choice.traits, appliedOptions, catalog.options, traits],
  );
  const draftSelection = useMemo(
    () =>
      draft &&
      checkSelection(
        { ...choice, ...draft, error: undefined },
        editingCollection,
        currency,
        editingTraits,
      ),
    [draft, choice, editingCollection, currency, editingTraits],
  );
  const filters = selection.filters;
  const feed = useActivity(filters);
  const tab = choice.deals ? "Deals" : activityTab(choice.kinds);
  const rows = useMemo(
    () =>
      choice.deals
        ? dealRows(feed.events, choice.deals, now)
        : activityRows(
            feed.events.filter(
              (event) =>
                event.kind !== "sold" ||
                Date.parse(activityTime(event)) >= now - SALE_MAX_AGE,
            ),
            expanded,
          ),
    [feed.events, expanded, now, choice.deals],
  );
  useLayoutEffect(() => {
    const refresh = () =>
      feed.setPaused(!!selected || filtersOpen || window.scrollY > 48);
    refresh();
    window.addEventListener("scroll", refresh, { passive: true });
    return () => window.removeEventListener("scroll", refresh);
  }, [feed.setPaused, selected, filtersOpen]);
  useLayoutEffect(() => {
    if (!shouldScrollToTop.current || feed.pendingCount) return;
    shouldScrollToTop.current = false;
    window.scrollTo({ top: 0, behavior: "instant" });
    tabs.current
      ?.querySelector<HTMLButtonElement>('[aria-pressed="true"]')
      ?.focus({ preventScroll: true });
  }, [rows, feed.pendingCount]);
  const availability = useMarketStatus();
  const status =
    feed.status === "Live" && availability.status !== "available"
      ? "Waiting for updates"
      : feed.status;
  const liveStatus = (
    <span role="status" className={`status${status === "Live" ? " live" : ""}`}>
      <i />
      {status}
    </span>
  );
  const closeFilters = () => {
    setOpen(undefined);
    setDraft(null);
  };
  useNavigationBack(filtersOpen, () =>
    open ? setOpen(undefined) : closeFilters(),
  );
  useEffect(() => {
    if (choice.error) return;
    const params = activityParams(choice, currency);
    history.replaceState(history.state, "", selectionHref("/feed", params));
    navigation?.rememberLocation();
  }, [choice, currency]);
  const change = (next: ActivityChoice) => {
    if (next.collection !== choice.collection) setOpen(undefined);
    setExpanded(new Set());
    setChoice({ ...next, error: undefined });
    setSelected(undefined);
    window.scrollTo({ top: 0, behavior: "instant" });
  };
  const changeTrait = (key: TraitKey, ids?: string[]) =>
    setDraft(
      (current) =>
        current && { ...current, traits: { ...current.traits, [key]: ids } },
    );
  const chooseCollection = (id: string) => {
    if (id === editingCollection) return;
    setOpen(undefined);
    setDraft(
      (current) => current && { ...current, collection: id, traits: {} },
    );
  };
  const applyFilters = () => {
    if (!draft || !draftSelection?.filters) return;
    if (JSON.stringify(draftSelection.filters) !== JSON.stringify(filters))
      change({ ...choice, ...draft });
    closeFilters();
  };
  const visible = useCallback(
    (start: number, end: number) => {
      const ids = [
        ...new Set(
          rows
            .slice(start, end)
            .map((row) => row.event.order.book.collection_id),
        ),
      ];
      setVisibleCollections((old) =>
        JSON.stringify(old) === JSON.stringify(ids) ? old : ids,
      );
    },
    [rows],
  );
  const collections = useMemo(
    () => catalog.types.map((row) => row.id),
    [catalog.types],
  );
  const currencies = useMemo(
    () => [
      ...new Set([
        currency,
        ...catalog.directory.map((book) => book.currency_id),
      ]),
    ],
    [currency, catalog.directory],
  );
  const venues = useMemo(
    () => [
      ...new Set(
        catalog.directory
          .filter(
            (book) =>
              (!editingCollection ||
                book.collection_id === editingCollection) &&
              book.currency_id === currency,
          )
          .map((book) => book.venue_id),
      ),
    ],
    [catalog.directory, editingCollection, currency],
  );
  const selectedDiscount = selected ? discount(selected) : undefined;
  const collectionTypes = useMemo(
    () => new Map(catalog.types.map((row) => [row.id, row])),
    [catalog.types],
  );
  const selectedCollection =
    selected && collectionTypes.get(selected.order.book.collection_id);
  const toggleGroup = useCallback((key: string) => {
    setExpanded((previous) => {
      const next = new Set(previous);
      if (!next.delete(key)) {
        if (next.size >= 64) {
          const oldest = next.values().next().value;
          if (oldest) next.delete(oldest);
        }
        next.add(key);
      }
      return next;
    });
  }, []);
  const filterLabels = [
    collection ? catalog.names.get(collection) || collection : "",
    choice.venue ? catalog.names.get(choice.venue) || choice.venue : "",
    ...Object.entries(traits).flatMap(([key, values]) => {
      const ids = [...new Set(values)];
      if (ids.length === 0) return [];
      if (ids.length === 1) return [catalog.names.get(ids[0]) || ids[0]];
      return [`${ids.length} ${traitLabels[key as TraitKey]}`];
    }),
  ].filter(Boolean);
  if (catalog.catalogLoading && !catalog.types.length && !catalog.startupError)
    return <LoadingScreen />;
  return (
    <FloorsProvider
      currency={currency}
      collection={
        selected?.order.book.collection_id || (draft ? editingCollection : "")
      }
      collections={filtersOpen ? collections : undefined}
      order={selected?.order}
    >
      <div className="workspace">
        <main className="orderbook market-shell activity-shell">
          <aside
            ref={controls}
            tabIndex={-1}
            className="market-sidebar"
            aria-label="Feed controls"
            data-scroll-container
          >
            <AppHeader
              context={context}
              currencies={currencies}
              currency={currency}
              changeCurrency={(next) => {
                if (next !== currency) {
                  setSelected(undefined);
                  setCurrency(next);
                }
              }}
            />
            <AppNavigation page="feed" />
            <div className="activity-filter-bar">
              <header className="activity-mobile-heading">
                <h1>Feed</h1>
                {liveStatus}
              </header>
              <button
                className="activity-filter-toggle"
                aria-expanded={filtersOpen}
                aria-controls="activity-filters"
                onClick={() =>
                  draft
                    ? closeFilters()
                    : setDraft({
                        collection: choice.collection,
                        traits: choice.traits,
                        venue: choice.venue,
                      })
                }
              >
                Filters{" "}
                {filterLabels.length ? (
                  <span>{filterLabels.length}</span>
                ) : null}
              </button>
            </div>
            {!filtersOpen && filterLabels.length > 0 && (
              <ul
                className="activity-filter-summary"
                aria-label="Active filters"
              >
                {filterLabels.map((label, index) => (
                  <li key={index}>{label}</li>
                ))}
              </ul>
            )}
            {draft && (
              <div className="activity-filters" id="activity-filters">
                <button
                  className="activity-all"
                  aria-pressed={!draft.collection}
                  onClick={() => chooseCollection("")}
                >
                  All collections
                </button>
                <CollectionRail
                  collections={catalog.types}
                  selected={editingCollection}
                  select={chooseCollection}
                />
                {editingCollection && (
                  <>
                    <TraitPickers
                      collection={catalog.item}
                      options={catalog.options}
                      filters={editingTraits}
                      change={changeTrait}
                      loading={catalog.optionsLoading}
                      loadError={catalog.optionsError}
                      open={open}
                      setOpen={setOpen}
                    />
                    <TraitPreview
                      collection={catalog.item}
                      options={catalog.options}
                      filters={editingTraits}
                      reset={() => setDraft({ ...draft, traits: {} })}
                    />
                  </>
                )}
                <div className="venues" role="group" aria-label="Markets">
                  {["", ...venues].map((id) => {
                    const name = catalog.names.get(id) || id || "All venues";
                    return (
                      <button
                        className="venue"
                        key={id}
                        aria-label={name}
                        title={name}
                        aria-pressed={draft.venue === id}
                        onClick={() => setDraft({ ...draft, venue: id })}
                      >
                        <VenueIcon name={name} />
                      </button>
                    );
                  })}
                </div>
                {draftSelection?.error && !catalog.optionsLoading && (
                  <div className="notice" role="alert">
                    {draftSelection.error}
                  </div>
                )}
                <div className="activity-filter-actions">
                  <button type="button" onClick={closeFilters}>
                    Cancel
                  </button>
                  <button
                    type="button"
                    disabled={!draftSelection?.filters}
                    onClick={applyFilters}
                  >
                    Apply
                  </button>
                </div>
              </div>
            )}
            {(catalog.startupError || catalog.optionsError) && (
              <div className="notice" role="alert">
                {catalog.startupError || catalog.optionsError}
                <button
                  onClick={
                    catalog.startupError
                      ? catalog.retryCatalog
                      : catalog.retryOptions
                  }
                >
                  Retry
                </button>
              </div>
            )}
            {selection.error &&
              !catalog.optionsLoading &&
              !catalog.catalogLoading && (
                <div className="notice" role="alert">
                  {selection.error}
                  <button onClick={() => change({ ...choice, traits: {} })}>
                    Clear filters
                  </button>
                </div>
              )}
          </aside>
          <div className="market-results">
            <header className="market-heading">
              <h1>Feed</h1>
              {liveStatus}
            </header>
            <div className="activity-tab-bar">
              <div
                className="segments activity-tabs"
                ref={tabs}
                role="group"
                aria-label="Activity type"
              >
                {feedTabs.map((name) => (
                  <button
                    key={name}
                    className={name === tab ? "active" : ""}
                    aria-pressed={name === tab}
                    onClick={() => {
                      if (name === tab) return;
                      change({
                        ...choice,
                        deals: name === "Deals" ? "best" : undefined,
                        kinds:
                          name === "Latest" || name === "Deals"
                            ? []
                            : activityTabs[name],
                      });
                    }}
                  >
                    {name}
                  </button>
                ))}
              </div>
              {choice.deals && (
                <div
                  className="segments activity-deals-sort"
                  role="group"
                  aria-label="Deal sort"
                >
                  {(Object.keys(dealSorts) as DealSort[]).map((sort) => (
                    <button
                      key={sort}
                      type="button"
                      className={choice.deals === sort ? "active" : ""}
                      aria-pressed={choice.deals === sort}
                      onClick={() => {
                        if (choice.deals !== sort)
                          change({ ...choice, deals: sort });
                      }}
                    >
                      {dealSorts[sort]}
                    </button>
                  ))}
                </div>
              )}
            </div>
            {tab === "Custom" && (
              <p className="activity-custom-events">
                Events ·{" "}
                {choice.kinds.map((kind) => activityKinds[kind]).join(", ")}
              </p>
            )}
            {tab === "Sales" && (
              <MarketLink
                className="activity-history-link"
                selection={{
                  source: "history",
                  filters: {
                    collection_id: collection || undefined,
                    currency_id: currency,
                    venue_id: choice.venue || null,
                    models: traits.models ?? [],
                    backdrops: traits.backdrops ?? [],
                    patterns: traits.patterns ?? [],
                  },
                }}
              >
                Market history
              </MarketLink>
            )}
            {feed.pendingCount > 0 && (
              <div className="activity-new">
                <button
                  onClick={() => {
                    shouldScrollToTop.current = true;
                    feed.reveal();
                  }}
                >
                  {feed.pendingCount}
                  {feed.pendingOverflow ? "+" : ""} new{" "}
                  {feed.pendingCount === 1 ? "update" : "updates"}
                </button>
              </div>
            )}
            {feed.notice && (
              <p className="activity-notice" role="status">
                {feed.notice}
              </p>
            )}
            {feed.error && (
              <div className="notice" role="alert">
                {feed.error}
                <button onClick={feed.retry}>Retry</button>
              </div>
            )}
            <section className="orders" aria-label="Market activity">
              <VirtualGiftGrid
                orders={rows}
                keyOf={keyOf}
                className="activity-timeline"
                label="Feed events"
                busy={!!filters && !feed.ready && !feed.error && !rows.length}
                placeholder={
                  <>
                    {[0, 1, 2, 3].map((index) => (
                      <li
                        className="activity-skeleton"
                        aria-hidden="true"
                        key={index}
                      >
                        <i />
                        <span />
                      </li>
                    ))}
                  </>
                }
                visible={visible}
                render={(row) => {
                  const book = row.event.order.book;
                  return (
                    <TimelineRow
                      row={row}
                      options={catalog.previewOptions}
                      collection={
                        catalog.names.get(book.collection_id) ||
                        book.collection_id
                      }
                      preview={
                        collectionTypes.get(book.collection_id)?.preview ||
                        undefined
                      }
                      venue={catalog.names.get(book.venue_id) || book.venue_id}
                      select={setSelected}
                      toggle={toggleGroup}
                    />
                  );
                }}
              />
              {feed.ready && !rows.length && (
                <div className="empty" role="status">
                  <strong>
                    {choice.deals
                      ? "No recent active asks below estimate"
                      : "No matching activity yet"}
                  </strong>
                  {feed.pendingCount === 0 && (
                    <p>New events will appear here.</p>
                  )}
                </div>
              )}
              {feed.pageError && (
                <div className="notice" role="alert">
                  {feed.pageError}
                  <button onClick={() => void feed.loadMore()}>
                    Retry older events
                  </button>
                </div>
              )}
              {feed.events.length >= MAX_ACTIVITY_EVENTS && (
                <p className="activity-notice">
                  Showing the latest {MAX_ACTIVITY_EVENTS.toLocaleString()}{" "}
                  events. Use filters to narrow the feed.
                </p>
              )}
              <ScrollLoader
                loading={feed.loadingMore}
                hasMore={feed.hasMore}
                disabled={
                  !feed.ready ||
                  !!feed.error ||
                  !!feed.pageError ||
                  !!selected ||
                  filtersOpen
                }
                loadMore={feed.loadMore}
              />
            </section>
          </div>
        </main>
        <ShareStatus sharing={sharing} />
        <BackToTop target={controls} blocked={!!selected || filtersOpen} />
        {selected && (
          <OrderDetails
            selected={selected.order}
            share={share}
            options={catalog.previewOptions}
            names={catalog.names}
            collectionName={
              selectedCollection?.name || selected.order.book.collection_id
            }
            collectionSlug={selectedCollection?.slug}
            collectionPreview={selectedCollection?.preview || undefined}
            removed={
              selected.kind === "removed" ||
              selected.kind === "bid_removed" ||
              (choice.deals &&
                !feed.events.some((event) => event.id === selected.id))
            }
            close={() => setSelected(undefined)}
            notice={
              <div className="activity-detail-event">
                <span>
                  {activityLabel(selected)}{" "}
                  <RelativeAge
                    at={activityTime(selected)}
                    label={activityLabel(selected)}
                    ago
                  />
                </span>
                {selected.previous_price && (
                  <span>
                    Previous{" "}
                    <Quote
                      price={selected.previous_price}
                      currency={selected.order.book.currency_id}
                    />
                  </span>
                )}
                {selected.valuation?.status === "value" && (
                  <span>
                    Event estimate{" "}
                    <Quote
                      price={selected.valuation.estimate}
                      currency={selected.order.book.currency_id}
                    />
                    {selectedDiscount && (
                      <span
                        className={
                          selectedDiscount.below
                            ? "activity-discount"
                            : "activity-premium"
                        }
                      >
                        {selectedDiscount.text}
                      </span>
                    )}
                  </span>
                )}
              </div>
            }
          />
        )}
      </div>
    </FloorsProvider>
  );
}
