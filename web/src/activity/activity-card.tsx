import { memo, useId } from "react";
import type { CatalogOption, GiftMedia } from "../market";
import { amount, compactAmount, listingAmount } from "../amount";
import { modelName, serial } from "../orderbook";
import { giftAppearance } from "../previews/gift-appearance";
import { GiftArtwork } from "../previews/gift-artwork";
import { Quote } from "../ui/market-controls";
import { RelativeAge } from "../ui/relative-age";
import { VenueIcon } from "../ui/icons";
import {
  activityLabel,
  activityTime,
  discount,
  priceChangePercent,
  activityPriceReference,
  priceDirection,
} from "./model";
import type { ActivityEvent, ActivityKind, ActivityRow } from "./model";

const groupLabels: Record<ActivityKind, string> = {
  listed: "new listings",
  repriced: "price changes",
  updated: "listing updates",
  removed: "delistings",
  sold: "sales",
  bid_placed: "new bids",
  bid_changed: "bid changes",
  bid_removed: "bid removals",
};
const largePrice = /^\d{7}/;
const largeReprice = /^\d{4}/;

export const ActivityCard = memo(function ActivityCard({
  row,
  list,
  options,
  collection,
  preview,
  venue,
  select,
  toggle,
}: {
  row: ActivityRow;
  list: boolean;
  options: ReadonlyMap<string, CatalogOption>;
  collection: string;
  preview?: GiftMedia;
  venue: string;
  select: (event: ActivityEvent) => void;
  toggle: (key: string) => void;
}) {
  const id = useId();
  const { event } = row;
  const order = event.order;
  const currency = order.book.currency_id;
  const grouped = "count" in row;
  const artwork = grouped ? undefined : giftAppearance(order, options);
  const number = grouped ? undefined : serial(order);
  const model =
    !grouped && order.target.kind !== "unsupported"
      ? modelName(order, options, "")
      : undefined;
  const title = model || collection;
  const removed = event.kind === "removed" || event.kind === "bid_removed";
  const mark = !grouped && !removed ? discount(event) : undefined;
  const previous = grouped ? undefined : (event.previous_price ?? undefined);
  const previousQuote = previous && `${amount(previous)} ${currency}`;
  const compactPrice = (previous ? largeReprice : largePrice).test(order.price);
  const direction = priceDirection(event);
  const change =
    !grouped && event.kind === "repriced" && direction
      ? priceChangePercent(event)
      : undefined;
  const groupLabel =
    grouped && event.kind === "repriced" && direction
      ? direction === "down"
        ? "prices cut"
        : "prices raised"
      : groupLabels[event.kind];
  const label = grouped ? `${row.count} ${groupLabel}` : activityLabel(event);
  const details = (
    <>
      <span className="card-head" id={`${id}-head`}>
        <span className="card-identity">
          {number && <span className="serial">#{number}</span>}
          <RelativeAge at={activityTime(event)} label="" />
        </span>
        <span className="venue-icon" title={venue}>
          <VenueIcon name={venue} />
          <span className="sr activity-venue-name">{venue}</span>
        </span>
      </span>
      <span className="card-copy" id={`${id}-copy`}>
        <span className="activity-meta">
          <span className="activity-kind" title={label}>
            {change ? (
              <>
                <span className="sr">{label} </span>
                <span aria-hidden="true">
                  {direction === "down" ? "↓" : "↑"}{" "}
                </span>
                {change}
              </>
            ) : (
              label
            )}
          </span>
          {mark?.favorable && (
            <span className="activity-discount" title={mark.description}>
              <span aria-hidden="true">
                {mark.text}
                {activityPriceReference(event) === "estimate"
                  ? " est."
                  : " floor"}
              </span>
              <span className="sr">{mark.description}</span>
            </span>
          )}
        </span>
        <span className="activity-name">
          <strong className="activity-title" title={title}>
            {title}
          </strong>
          {title !== collection && (
            <span className="activity-collection" title={collection}>
              {collection}
            </span>
          )}
        </span>
        {grouped ? (
          <span className="activity-show">
            {row.expanded ? "Hide events" : "Show events"}
            <svg
              viewBox="0 0 12 12"
              className="picker-chevron"
              aria-hidden="true"
            >
              <path d="M2 4l4 4 4-4" />
            </svg>
          </span>
        ) : (
          <span className="quote price activity-price">
            {previous && (
              <>
                <span className="sr">Previous price {previousQuote}</span>
                <span
                  className="activity-previous"
                  title={previousQuote}
                  aria-hidden="true"
                >
                  {largeReprice.test(previous)
                    ? compactAmount(previous)
                    : listingAmount(previous)}
                </span>
                <span className="activity-price-arrow" aria-hidden="true">
                  →
                </span>
              </>
            )}
            {removed && <span className="sr">Last price </span>}
            <span className="activity-current">
              <Quote
                price={order.price}
                currency={currency}
                format={compactPrice ? "compact" : "listing"}
              />
            </span>
          </span>
        )}
      </span>
    </>
  );
  return (
    <li
      className={`gift-card activity-card${!grouped && row.nested ? " activity-nested" : ""}`}
    >
      <button
        type="button"
        className="activity-card-trigger"
        data-kind={event.kind}
        data-direction={direction}
        aria-labelledby={`${id}-copy ${id}-head`}
        data-order-id={!grouped ? order.id : undefined}
        data-activity-id={row.key}
        aria-expanded={grouped ? row.expanded : undefined}
        aria-haspopup={grouped ? undefined : "dialog"}
        onClick={() => (grouped ? toggle(row.key) : select(event))}
      >
        <GiftArtwork
          {...artwork}
          media={artwork?.media ?? preview}
          className={list ? "activity-thumbnail" : "card-preview"}
          fallback={collection.slice(0, 1)}
          surface="item"
          playback="static"
          preload
          patternLayout="card"
        >
          {!list && details}
        </GiftArtwork>
        {list && details}
      </button>
    </li>
  );
});
