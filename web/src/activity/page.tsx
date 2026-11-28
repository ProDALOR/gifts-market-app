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
import { resolveFilterSelectors } from "../catalog/aliases";
import { useCatalog } from "../catalog/use-catalog";
import { CollectionRail } from "../collections/collection-picker";
import { TraitPickers } from "../collections/trait-pickers";
import { TraitPreview } from "../previews/trait-preview";
import { FloorsProvider } from "../valuation/floors";
import { VirtualGiftGrid } from "../orderbook/virtual-gift-grid";
import { GiftCard } from "../orderbook/gift-card";
import { OrderDetails } from "../orderbook/order-details";
import { ScrollLoader } from "../orderbook/scroll-loader";
import { RelativeAge } from "../ui/relative-age";
import { Quote } from "../ui/market-controls";
import { VenueIcon } from "../ui/icons";
import { BackToTop } from "../ui/back-to-top";
import { ShareStatus, useSharing } from "../use-sharing";
import { useMarketStatus } from "../use-market-status";
import { MAX_ACTIVITY_EVENTS } from "./controller";
import { useActivity } from "./use-activity";
import { activityKinds, activityTime, discount } from "./model";
import type { ActivityEvent, ActivityKind } from "./model";
import "./activity.css";
import {
  activityFilters,
  activityParams,
  readActivityChoice,
} from "./selection";
import type { ActivityChoice } from "./selection";
const keyOf = (event: ActivityEvent) => event.id;
export function FeedPage({ context }: { context: TelegramContext }) {
  const navigation = useNavigation();
  const [choice, setChoice] = useHistoryState<ActivityChoice>(
    "activity.filters",
    () => readActivityChoice(selectionAt(location)),
  );
  const [currency, setCurrency] = useSharedCurrency();
  const [open, setOpen] = useState<TraitKey>();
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
  const catalog = useCatalog(choice.collection, demanded);
  const traits = useMemo(
    () => resolveFilterSelectors(choice.traits, catalog.options),
    [choice.traits, catalog.options],
  );
  const collection = choice.collection
    ? catalog.item?.id || choice.collection
    : "";
  const selection = useMemo(() => {
    try {
      return {
        filters: activityFilters(choice, collection, currency, traits),
        error: "",
      };
    } catch (error) {
      return { filters: null, error: (error as Error).message };
    }
  }, [choice, collection, currency, traits]);
  const filters = selection.filters;
  const feed = useActivity(filters);
  const availability = useMarketStatus();
  const status =
    feed.status === "Live" && availability.status !== "available"
      ? "Waiting for updates"
      : feed.status;
  useNavigationBack(!!open, () => setOpen(undefined));
  useEffect(() => {
    if (choice.error) return;
    const params = activityParams(choice, currency);
    history.replaceState(history.state, "", selectionHref("/feed", params));
    navigation?.rememberLocation();
  }, [choice, currency]);
  const change = (next: ActivityChoice) => {
    if (next.collection !== choice.collection) setOpen(undefined);
    setChoice({ ...next, error: undefined });
    setSelected(undefined);
    window.scrollTo({ top: 0, behavior: "instant" });
  };
  const changeTrait = (key: TraitKey, ids?: string[]) =>
    change({ ...choice, traits: { ...choice.traits, [key]: ids } });
  const visible = useCallback(
    (start: number, end: number) => {
      const ids = [
        ...new Set(
          feed.events
            .slice(start, end)
            .map((event) => event.order.book.collection_id),
        ),
      ];
      setVisibleCollections((old) =>
        JSON.stringify(old) === JSON.stringify(ids) ? old : ids,
      );
    },
    [feed.events],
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
  const selectedDiscount = selected ? discount(selected) : undefined;
  const selectedCollection = catalog.types.find(
    (row) => row.id === selected?.order.book.collection_id,
  );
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
            <button
              className="activity-all"
              aria-pressed={!choice.collection}
              onClick={() => change({ ...choice, collection: "", traits: {} })}
            >
              All collections
            </button>
            <CollectionRail
              collections={catalog.types}
              selected={collection}
              select={(id) => change({ ...choice, collection: id, traits: {} })}
            />
            {collection && (
              <>
                <TraitPickers
                  collection={catalog.item}
                  options={catalog.options}
                  filters={traits}
                  change={changeTrait}
                  loading={catalog.optionsLoading}
                  loadError={catalog.optionsError}
                  open={open}
                  setOpen={setOpen}
                />
                <TraitPreview
                  collection={catalog.item}
                  options={catalog.options}
                  filters={traits}
                  reset={() => change({ ...choice, traits: {} })}
                />
              </>
            )}
            <div
              className="activity-types"
              role="group"
              aria-label="Event types"
            >
              <button
                aria-pressed={!choice.kinds.length}
                onClick={() => change({ ...choice, kinds: [] })}
              >
                All events
              </button>
              {(Object.entries(activityKinds) as [ActivityKind, string][]).map(
                ([kind, label]) => (
                  <button
                    key={kind}
                    aria-pressed={choice.kinds.includes(kind)}
                    onClick={() =>
                      change({
                        ...choice,
                        kinds: choice.kinds.includes(kind)
                          ? choice.kinds.filter((item) => item !== kind)
                          : [...choice.kinds, kind],
                      })
                    }
                  >
                    {label}
                  </button>
                ),
              )}
            </div>
            <div className="venues" role="group" aria-label="Markets">
              {["", ...venues].map((id) => {
                const name = catalog.names.get(id) || id || "All venues";
                return (
                  <button
                    className="venue"
                    key={id}
                    aria-label={name}
                    title={name}
                    aria-pressed={choice.venue === id}
                    onClick={() => change({ ...choice, venue: id })}
                  >
                    <VenueIcon name={name} />
                  </button>
                );
              })}
            </div>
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
              <div className="feed-status">
                <span
                  role="status"
                  className={`status${status === "Live" ? " live" : ""}`}
                >
                  <i />
                  {status}
                </span>
                <span aria-hidden="true">·</span>
                <span>{feed.events.length.toLocaleString()} events</span>
              </div>
            </header>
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
                orders={feed.events}
                keyOf={keyOf}
                label="Feed events"
                busy={
                  !!filters && !feed.ready && !feed.error && !feed.events.length
                }
                visible={visible}
                render={(event, index) => {
                  const order = event.order,
                    mark = discount(event);
                  return (
                    <GiftCard
                      order={order}
                      options={catalog.previewOptions}
                      collectionName={
                        catalog.names.get(order.book.collection_id) ||
                        order.book.collection_id
                      }
                      collectionPreview={
                        catalog.types.find(
                          (row) => row.id === order.book.collection_id,
                        )?.preview || undefined
                      }
                      venueName={
                        catalog.names.get(order.book.venue_id) ||
                        order.book.venue_id
                      }
                      selected={selected?.id === event.id}
                      open={() => setSelected(event)}
                      position={index + 1}
                      total={feed.events.length}
                      className={`activity-card event-${event.kind}`}
                      description={[
                        activityKinds[event.kind],
                        mark?.description,
                      ]
                        .filter(Boolean)
                        .join(" · ")}
                      identityDetail={
                        <RelativeAge
                          at={activityTime(event)}
                          label={activityKinds[event.kind]}
                        />
                      }
                      caption={
                        <div className="activity-card-meta">
                          <span>{activityKinds[event.kind]}</span>
                          {mark && (
                            <span
                              className={
                                mark.below
                                  ? "activity-discount"
                                  : "activity-premium"
                              }
                              title={mark.description}
                            >
                              {mark.text}
                            </span>
                          )}
                        </div>
                      }
                    />
                  );
                }}
              />
              {feed.ready && !feed.events.length && (
                <div className="empty" role="status">
                  <strong>No matching activity yet</strong>
                  <p>New events will appear here.</p>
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
                  {activityKinds[selected.kind]}{" "}
                  <RelativeAge
                    at={activityTime(selected)}
                    label={activityKinds[selected.kind]}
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
