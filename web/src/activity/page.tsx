import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { TelegramContext } from "../telegram";
import type { TraitKey } from "../market";
import {
  AppNavigation,
  useHistoryState,
  useNavigation,
  useNavigationBack,
  useSharedCurrency,
} from "../app/navigation";
import { AppHeader } from "../app/header";
import { LoadingScreen } from "../app/loading-screen";
import { selectionAt, selectionHref } from "../market-selection";
import { aliasFilters, resolveFilterSelectors } from "../catalog/aliases";
import { useCatalog } from "../catalog/use-catalog";
import { previewCollections } from "../catalog/controller";
import {
  AllCollectionsButton,
  CollectionRail,
} from "../collections/collection-picker";
import { TraitPickers } from "../collections/trait-pickers";
import { TraitPreview } from "../previews/trait-preview";
import { FloorsProvider } from "../valuation/floors";
import { VirtualGiftGrid } from "../orderbook/virtual-gift-grid";
import { ActivityToolbar, EmptyActivity } from "./activity-toolbar";
import { useActivityMotion } from "./use-activity-motion";
import { ActivityCard } from "./activity-card";
import { OrderDetails } from "../orderbook/order-details";
import { ScrollLoader } from "../orderbook/scroll-loader";
import { RelativeAge, useRelativeClock } from "../ui/relative-age";
import { Quote, VenuePicker } from "../ui/market-controls";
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
  activityPriceReference,
  priceChangePercent,
  interestingRows,
  isRecentActivity,
} from "./model";
import type { ActivityEvent, ActivityRow } from "./model";
import "./activity.css";
import {
  activityFilters,
  activityParams,
  readActivityChoice,
  ACTIVITY_TRAIT_LIMIT,
  ACTIVITY_TRAIT_LIMIT_MESSAGE,
} from "./selection";
import type { ActivityChoice } from "./selection";

const keyOf = (row: ActivityRow) => row.key;

function checkSelection(
  choice: ActivityChoice,
  collection: string,
  currency: string,
  models?: string[],
) {
  try {
    return {
      filters: activityFilters(choice, collection, currency, {
        ...choice.traits,
        models,
      }),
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
  const [listView, setListView] = useHistoryState("activity.list", () => false);
  const [desktop, setDesktop] = useState(
    () => matchMedia("(min-width: 960px)").matches,
  );
  useEffect(() => {
    const media = matchMedia("(min-width: 960px)");
    const update = () => setDesktop(media.matches);
    update();
    media.addEventListener("change", update);
    return () => media.removeEventListener("change", update);
  }, []);
  const list = desktop && listView;
  const [open, setOpen] = useState<TraitKey>();
  const [traitLimitReached, setTraitLimitReached] = useState(false);
  const setPicker = useCallback((next?: TraitKey) => {
    setOpen(next);
    setTraitLimitReached(false);
  }, []);
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const now = useRelativeClock();
  const feedHead = useRef<HTMLElement>(null);
  const [selected, setSelected] = useHistoryState<ActivityEvent | undefined>(
    "activity.preview",
    () => undefined,
  );
  const sharing = useSharing(
    context,
    JSON.stringify([choice, currency, selected?.id]),
  );
  const shareTarget = useMemo(
    () => ({ type: "feed" as const, choice, currency_id: currency }),
    [choice, currency],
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
  const catalog = useCatalog(choice.collection, demanded);
  const pickerCollection = catalog.item;
  const collection = pickerCollection?.id || choice.collection;
  const traits = useMemo(
    () => resolveFilterSelectors(choice.traits, catalog.options),
    [choice.traits, catalog.options],
  );
  const selection = useMemo(
    () => checkSelection(choice, collection, currency, traits.models),
    [choice, collection, currency, traits.models],
  );
  const filters = selection.filters;
  const feed = useActivity(filters, now);
  const tab = activityTab(choice.kinds);
  const rows = useMemo(() => {
    const recent = feed.events.filter((event) => isRecentActivity(event, now));
    return choice.interesting
      ? interestingRows(recent)
      : activityRows(recent, expanded);
  }, [feed.events, expanded, now, choice.interesting]);
  useActivityMotion(feedHead, rows, feed.ready);
  const followHead = useCallback(
    (atHead: boolean) => feed.setPaused(!atHead || !!selected || !!open),
    [feed.setPaused, selected, open],
  );
  const hasPending = feed.pendingCount > 0 || feed.pendingOverflow;
  const { status: orderAvailability } = useMarketStatus();
  const status =
    choice.interesting && feed.status === "Connecting"
      ? "Loading highlights"
      : feed.status === "Live" && orderAvailability !== "available"
        ? "Waiting for updates"
        : feed.status;
  const compactStatus = status === "Live" && tab !== "Custom";
  const filtered = !!(
    choice.collection ||
    choice.venue ||
    choice.kinds.length ||
    choice.interesting ||
    Object.values(choice.traits).some((ids) => ids?.length)
  );
  useNavigationBack(!!open, () => setPicker());
  useEffect(() => {
    if (choice.error) return;
    const params = activityParams(choice, currency);
    history.replaceState(history.state, "", selectionHref("/feed", params));
    navigation?.rememberLocation();
  }, [choice, currency]);
  const change = (next: ActivityChoice, scrollToTop = true) => {
    if (next.collection !== choice.collection) setOpen(undefined);
    setTraitLimitReached(false);
    setExpanded(new Set());
    setChoice({ ...next, error: undefined });
    setSelected(undefined);
    if (scrollToTop) window.scrollTo({ top: 0, behavior: "instant" });
  };
  function resetFilters() {
    setPicker();
    change({
      collection: "",
      venue: "",
      traits: {},
      kinds: [],
      interesting: false,
    });
  }
  const changeTrait = (key: TraitKey, ids?: string[]) => {
    if (
      ids &&
      ids.length > ACTIVITY_TRAIT_LIMIT &&
      new Set(ids).size > ACTIVITY_TRAIT_LIMIT
    ) {
      setTraitLimitReached(true);
      return;
    }
    setTraitLimitReached(false);
    if (!ids?.length && !traits[key]?.length) return;
    change({ ...choice, traits: { ...choice.traits, [key]: ids } }, false);
  };
  const chooseCollection = (id: string) => {
    if (id === collection) return;
    const shared = aliasFilters(
      { backdrops: traits.backdrops, patterns: traits.patterns },
      catalog.options,
    );
    const sharedSelectors = (ids?: string[]) =>
      ids?.filter((id) => catalog.sharedOptions.has(id));
    const keepVenue =
      !id ||
      catalog.directory.some(
        (book) =>
          book.collection_id === id &&
          book.currency_id === currency &&
          book.venue_id === choice.venue,
      );
    change({
      ...choice,
      collection: id,
      traits: {
        backdrops: sharedSelectors(shared.backdrops),
        patterns: sharedSelectors(shared.patterns),
      },
      venue: keepVenue ? choice.venue : "",
    });
  };
  const visible = useCallback(
    (start: number, end: number, anchor = start) => {
      setVisibleCollections(
        previewCollections(
          start,
          end,
          anchor,
          (i) => rows[i].event.order.book.collection_id,
        ),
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
              (!collection || book.collection_id === collection) &&
              book.currency_id === currency,
          )
          .map((book) => book.venue_id),
      ),
    ],
    [catalog.directory, collection, currency],
  );
  const selectedChange =
    selected?.kind === "repriced" ? priceChangePercent(selected) : undefined;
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
  if (catalog.catalogLoading && !catalog.types.length && !catalog.startupError)
    return <LoadingScreen />;
  return (
    <FloorsProvider
      currency={currency}
      collection={selected?.order.book.collection_id || collection}
      collections={collections}
      order={selected?.order}
    >
      <div className="workspace">
        <main
          className="orderbook market-shell activity-shell"
          aria-label="Feed"
        >
          <aside
            ref={controls}
            id="activity-filters"
            tabIndex={-1}
            className="market-sidebar"
            aria-label="Feed controls"
            data-scroll-container
          >
            <AppHeader
              context={context}
              currencies={currencies}
              currency={currency}
              share={
                !choice.error
                  ? {
                      controller: sharing,
                      target: shareTarget,
                      label: "Share Feed filters",
                    }
                  : undefined
              }
              changeCurrency={(next) => {
                if (next !== currency) {
                  setSelected(undefined);
                  setCurrency(next);
                }
              }}
            />
            <AppNavigation page="feed" />
            <div className="activity-collections">
              <AllCollectionsButton
                label="All collections"
                active={!collection}
                select={() => chooseCollection("")}
              />
              <CollectionRail
                collections={catalog.types}
                selected={collection}
                select={chooseCollection}
              />
            </div>
            <TraitPickers
              key={collection}
              collection={pickerCollection}
              options={catalog.options}
              filters={traits}
              change={changeTrait}
              loading={catalog.optionsLoading}
              loadError={catalog.optionsError}
              open={open}
              setOpen={setPicker}
            />
            <TraitPreview
              collection={pickerCollection}
              options={catalog.options}
              filters={traits}
              reset={() => {
                setOpen(undefined);
                change({ ...choice, traits: {} }, false);
              }}
            />
            <div className="activity-filter-toolbar">
              <VenuePicker
                venues={venues}
                names={catalog.names}
                selected={choice.venue}
                select={(venue) => {
                  if (venue !== choice.venue) change({ ...choice, venue });
                }}
              />
              <span
                role="status"
                className={
                  compactStatus
                    ? "sr"
                    : status === "Live"
                      ? "status live"
                      : "status"
                }
              >
                {!compactStatus && <i />}
                <span>{status}</span>
              </span>
              {filtered && !selection.error && (
                <button
                  className="activity-reset"
                  type="button"
                  aria-label="Reset feed filters"
                  title="Reset feed filters"
                  onClick={resetFilters}
                >
                  <svg
                    viewBox="0 0 20 20"
                    width="17"
                    height="17"
                    fill="none"
                    stroke="currentColor"
                    strokeWidth="1.8"
                    strokeLinecap="round"
                    strokeLinejoin="round"
                    aria-hidden="true"
                  >
                    <path d="M3 3v5h5M3 8a7 7 0 1 1 .8 6" />
                  </svg>
                  <span>Reset</span>
                </button>
              )}
            </div>
            {traitLimitReached && (
              <div className="notice" role="alert">
                {ACTIVITY_TRAIT_LIMIT_MESSAGE}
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
                  <button onClick={resetFilters}>Clear filters</button>
                </div>
              )}
          </aside>
          <div className="market-results">
            <ActivityToolbar
              tab={tab}
              highlights={choice.interesting}
              status={status}
              list={list}
              onTab={(name) => change({ ...choice, kinds: activityTabs[name] })}
              onHighlights={() =>
                change({ ...choice, interesting: !choice.interesting })
              }
              onList={setListView}
            />
            {tab === "Custom" && (
              <p className="activity-custom-events">
                Events ·{" "}
                {choice.kinds.map((kind) => activityKinds[kind]).join(", ")}
              </p>
            )}
            {hasPending && !selected && !open && (
              <div className="activity-new">
                <button
                  type="button"
                  aria-controls="feed-activity"
                  onClick={() => {
                    feedHead.current?.scrollIntoView({ behavior: "instant" });
                    feedHead.current?.focus({ preventScroll: true });
                  }}
                >
                  {feed.pendingOverflow
                    ? "Show latest"
                    : `${feed.pendingCount} new ${feed.pendingCount === 1 ? "update" : "updates"}`}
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
            <section
              id="feed-activity"
              ref={feedHead}
              className="orders"
              aria-label="Market activity"
              tabIndex={-1}
            >
              <VirtualGiftGrid
                orders={rows}
                keyOf={keyOf}
                className={
                  list ? "activity-grid activity-list" : "activity-grid"
                }
                label="Feed events"
                busy={!!filters && !feed.ready && !feed.error && !rows.length}
                visible={visible}
                followHead={followHead}
                render={(row) => {
                  const book = row.event.order.book;
                  return (
                    <ActivityCard
                      list={list}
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
                <EmptyActivity
                  highlights={choice.interesting}
                  filtered={filtered}
                  pending={hasPending}
                  reset={resetFilters}
                />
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
                  !!open
                }
                loadMore={feed.loadMore}
              />
            </section>
          </div>
        </main>
        <ShareStatus sharing={sharing} />
        <BackToTop target={controls} blocked={!!selected || !!open} />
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
              selected.kind === "removed" || selected.kind === "bid_removed"
            }
            close={() => setSelected(undefined)}
            notice={
              <div className="activity-detail-event">
                <span>
                  {activityLabel(selected)}
                  {selectedChange && " " + selectedChange}{" "}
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
                    {activityPriceReference(selected) === "ask floor"
                      ? "Event ask floor"
                      : "Event estimate"}{" "}
                    <Quote
                      price={selected.valuation.estimate}
                      currency={selected.order.book.currency_id}
                    />
                    {selectedDiscount && (
                      <span
                        className={
                          selectedDiscount.favorable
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
