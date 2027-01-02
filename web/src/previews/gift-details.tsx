import {
  useState,
  useLayoutEffect,
  useRef,
  type CSSProperties,
  type ReactNode,
} from "react";
import type { PreviewSale } from "./sales-history-data";
import type { Order, GiftMedia } from "../market";
import type { CatalogOption } from "../orderbook";
import { listingLink, modelName, serial } from "../orderbook";
import { GiftPreview } from "../previews/gift-preview";
import { GiftArtwork } from "../previews/gift-artwork";
import type { ValuationSubject } from "../order-target";
import "./gift-page.css";
import { Modal } from "../ui/modal";
import { GiftPricing } from "./gift-pricing";
import { useHistorySlot, useNavigation } from "../app/navigation";
import { GiftShortcuts, useCopyFeedback } from "./gift-shortcuts";
import { orderKey } from "../orderbook/order-activity";
import { SalesHistory, newSalesView, type SalesView } from "./sales-history";
import { ShareIcon, VenueIcon } from "../ui/icons";
import { OrderAttributes } from "../orderbook/order-attributes";
import { BidPreview } from "../orderbook/bid-preview";
import { sameGiftAttributes } from "../valuation/targets";
import { useOrderValuation } from "../valuation/use-order-valuation";
import { useBackgroundPlaybackSuspension } from "../previews/use-playback";
import { criteriaPresentation, giftPresentation } from "../order-target";
import { backdropPalette, giftAppearance } from "./gift-appearance";
type DetailsProps = {
  subject?: ValuationSubject;
  order?: Order;
  valuation: ReturnType<typeof useOrderValuation>;
  options: ReadonlyMap<string, CatalogOption>;
  names: ReadonlyMap<string, string>;
  collectionName: string;
  collectionId: string;
  currency: string;
  collectionSlug?: string | null;
  slug?: string;
  collectionPreview?: GiftMedia;
  /** Exact gift artwork can load before the trait catalog without changing the collection icon. */
  giftPreview?: GiftMedia;
  removed?: boolean;
  notice?: ReactNode;
  tools?: ReactNode;
  marketAction?: ReactNode;
  share?: (slug: string, currency: string) => void;
  label?: string;
};

export function GiftDetailsView(props: DetailsProps & { close: () => void }) {
  const { key } = props.valuation;
  const nav = useNavigation();
  const slot = useHistorySlot("gift.details", () => ({
    key,
    view: newSalesView(),
    sale: undefined as PreviewSale | undefined,
  }));
  if (slot.current.key !== key)
    slot.current = { key, view: newSalesView(), sale: undefined };
  const saved = slot.current;
  const [open, setOpen] = useState(
    () =>
      !!nav && !!saved.sale && history.state?.giftSale === orderKey(saved.sale),
  );
  const showing = !!(open && saved.sale);
  useBackgroundPlaybackSuspension(true);
  useLayoutEffect(() => {
    if (!nav) return;
    const sync = () =>
      setOpen(!!saved.sale && history.state?.giftSale === orderKey(saved.sale));
    sync();
    window.addEventListener("popstate", sync);
    return () => window.removeEventListener("popstate", sync);
  }, [nav?.route.index, saved]);
  function onSale(sale: PreviewSale) {
    saved.sale = sale;
    // A sale is one Back step within this preview. Keep the route and its filters intact.
    if (nav)
      history.pushState({ ...history.state, giftSale: orderKey(sale) }, "");
    setOpen(true);
  }
  function back() {
    if (nav && history.state?.giftSale) history.back();
    else setOpen(false);
  }
  return (
    <Modal
      className="detail"
      viewportClose
      swipeToClose
      close={props.close}
      back={showing ? back : undefined}
      label={showing ? "Sold gift" : (props.label ?? "Gift details")}
      closeLabel="Close details"
      describedBy={showing ? "sold-gift-title" : "detail-title"}
      scrollKey={props.subject ? key : undefined}
    >
      {!showing && (
        <Details key={key} {...props} view={saved.view} onSale={onSale} />
      )}
      {saved.sale && (
        <SoldGift parent={props} sale={saved.sale} open={showing} />
      )}
    </Modal>
  );
}

// Keep the original filter and scroll position while inspecting an execution.
// The same serial can have different traits at the time of sale.
function SoldGift({
  parent,
  sale,
  open,
}: {
  parent: DetailsProps;
  sale: PreviewSale;
  open: boolean;
}) {
  const current = parent.subject && giftPresentation(parent.subject);
  const sold = giftPresentation(sale);
  const reuse =
    current?.number != null &&
    sold &&
    parent.order?.kind !== "bid" &&
    parent.currency === sale.book.currency_id &&
    sameGiftAttributes(
      { collection_id: parent.collectionId, ...current },
      { collection_id: sale.book.collection_id, ...sold },
    );
  const valuation = useOrderValuation(sale, open && !reuse);
  if (!open) return null;
  return (
    <Details
      subject={sale}
      order={sale}
      valuation={reuse ? parent.valuation : valuation}
      collectionId={sale.book.collection_id}
      currency={sale.book.currency_id}
      collectionName={parent.collectionName}
      collectionSlug={parent.collectionSlug ?? parent.slug?.split("-")[0]}
      collectionPreview={parent.collectionPreview}
      giftPreview={reuse ? parent.giftPreview : undefined}
      options={parent.options}
      names={parent.names}
      share={parent.share}
    />
  );
}

function Details({
  subject,
  order,
  valuation,
  options,
  names,
  collectionName,
  collectionId,
  currency,
  collectionSlug,
  slug,
  collectionPreview,
  giftPreview,
  removed = false,
  notice,
  tools,
  marketAction,
  share,
  onSale,
  view,
}: DetailsProps & { view?: SalesView; onSale?: (sale: PreviewSale) => void }) {
  const titleId = onSale ? "detail-title" : "sold-gift-title";
  const feedback = useCopyFeedback();
  const pane = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const content = pane.current;
    const dialog = content?.closest("dialog");
    if (!content || !dialog) return;
    if (!view) {
      dialog.scrollTop = 0;
      content.scrollTop = 0;
      dialog
        .querySelector<HTMLButtonElement>(".modal-close")
        ?.focus({ preventScroll: true });
      return;
    }
    if (view.restore) {
      dialog.scrollTop = view.restore.sheet;
      content.scrollTop = view.restore.pane;
      const focus = view.restore.focus;
      Array.from(content.querySelectorAll<HTMLButtonElement>("[data-sale-key]"))
        .find((el) => el.dataset.saleKey === focus)
        ?.focus({ preventScroll: true });
      view.restore = undefined;
    }
  }, [view]);
  const state = valuation;
  const selected = subject;
  const criteria = selected && criteriaPresentation(selected);
  const palette =
    selected && !criteria
      ? giftAppearance(selected, options).palette
      : criteria?.backdrops.length === 1
        ? backdropPalette(options.get(criteria.backdrops[0]))
        : undefined;
  const backdropStyle = palette
    ? ({ "--gift-backdrop-edge": palette.edge } as CSSProperties)
    : undefined;
  const selectedSerial = selected ? serial(selected) : undefined,
    model =
      selected && giftPresentation(selected)
        ? modelName(selected, options, "")
        : "",
    marketLink = order ? listingLink(order) : undefined,
    venue = order ? names.get(order.book.venue_id) || order.book.venue_id : "";
  const telegramSlug =
    slug ||
    (selectedSerial &&
    collectionSlug &&
    /^[A-Za-z0-9]{1,128}$/.test(collectionSlug)
      ? `${collectionSlug}-${giftPresentation(selected!)?.number}`
      : undefined);
  const telegramLink = telegramSlug
    ? `https://t.me/nft/${encodeURIComponent(telegramSlug)}`
    : undefined;
  const actions = [
    ...(marketLink && !removed && marketLink !== telegramLink
      ? [
          {
            kind: "market" as const,
            url: marketLink,
            name: venue,
            label: `Open on ${venue}`,
          },
        ]
      : []),
    ...(share && telegramSlug
      ? [{ kind: "share" as const, run: () => share(telegramSlug, currency) }]
      : []),
    ...(telegramLink
      ? [
          {
            kind: "telegram" as const,
            url: telegramLink,
            name: "Telegram",
            label: "Open in Telegram",
          },
        ]
      : []),
  ];

  const caption = (
    <div className="detail-caption">
      <h2 id={titleId}>
        {names.get(collectionId) || collectionName}
        {selectedSerial && (
          <>
            {" "}
            <button
              type="button"
              className="gift-serial"
              title="Copy gift number"
              onClick={() =>
                void feedback.copy(
                  selectedSerial.replace(/\s/g, ""),
                  "Gift number copied",
                )
              }
            >
              #{selectedSerial}
            </button>
          </>
        )}
      </h2>
      {model && <p>{model}</p>}
    </div>
  );
  const attributes = selected && (
    <OrderAttributes
      key={state.key}
      order={selected}
      options={options}
      names={names}
      collectionPreview={collectionPreview}
      valuation={state}
    />
  );
  return (
    <>
      <div
        className={`detail-art${criteria ? " detail-bid-art" : ""}${palette && !criteria ? " with-backdrop" : ""}`}
        style={backdropStyle}
      >
        {telegramSlug && selected && (
          <GiftShortcuts
            key={telegramSlug}
            slug={telegramSlug}
            currency={currency}
            feedback={feedback}
          />
        )}
        {tools}
        <span className="gift-feedback" role="status">
          {feedback.message}
        </span>
        {order && (
          <div className="detail-art-meta">
            {(order.kind === "bid" || order.quantity !== 1) && (
              <span
                className="detail-quantity"
                aria-label={`Quantity: ${order.quantity.toLocaleString()}`}
                title={`${order.quantity.toLocaleString()} gift${order.quantity === 1 ? "" : "s"}`}
              >
                ×{order.quantity.toLocaleString()}
              </span>
            )}
            <span
              className="detail-venue"
              role="img"
              aria-label={`Venue: ${venue}`}
              title={venue}
            >
              <VenueIcon name={venue} />
            </span>
          </div>
        )}
        {criteria ? (
          <div className="bid-detail-preview">
            <BidPreview
              criteria={criteria}
              options={options}
              names={names}
              compact={false}
              caption={caption}
            />
          </div>
        ) : selected ? (
          <GiftPreview
            order={selected}
            options={options}
            fallback={collectionName[0] || "◇"}
            fallbackMedia={giftPreview ?? collectionPreview}
            size="large"
            playback="detail"
          />
        ) : (
          <GiftArtwork
            media={collectionPreview}
            fallback="◇"
            size="large"
            playback="detail"
          />
        )}
        {!criteria && caption}
      </div>
      <div className="detail-content" ref={pane}>
        <div className="detail-body">
          <div
            className={`detail-valuation${palette ? " with-backdrop" : ""}`}
            style={backdropStyle}
          >
            {notice}
            <GiftPricing
              order={order}
              state={state}
              currency={currency}
              criteria={!!criteria}
              removed={removed}
            />
          </div>
          {selected && onSale && view ? (
            <SalesHistory
              view={view}
              options={options}
              names={names}
              subject={selected}
              onSale={(sale) => {
                const content = pane.current!;
                view.restore = {
                  sheet: content.closest("dialog")?.scrollTop ?? 0,
                  pane: content.scrollTop,
                  focus: orderKey(sale),
                };
                onSale(sale);
              }}
            >
              {attributes}
            </SalesHistory>
          ) : (
            attributes
          )}
          {removed && (
            <p className="listing-gone" role="status">
              No longer in these results.
            </p>
          )}
        </div>
        {(actions.length > 0 || marketAction) && (
          <div className="detail-actions">
            {marketAction}
            {actions.map((action) =>
              action.kind === "share" ? (
                <button
                  key={action.kind}
                  className="detail-link detail-share"
                  onClick={action.run}
                >
                  <ShareIcon />
                  <span className="detail-link-label">Share</span>
                </button>
              ) : (
                <a
                  key={action.kind}
                  className={`detail-link detail-${action.kind}`}
                  href={action.url}
                  target="_blank"
                  rel="noreferrer"
                  aria-label={action.label}
                  title={action.label}
                >
                  <VenueIcon name={action.name} />
                  <span className="detail-link-label">{action.name}</span>
                  <span aria-hidden="true">↗</span>
                </a>
              ),
            )}
          </div>
        )}
      </div>
    </>
  );
}
