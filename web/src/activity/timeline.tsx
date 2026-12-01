import { memo } from "react";
import type { CatalogOption, GiftMedia } from "../market";
import { amount } from "../amount";
import { serial } from "../orderbook";
import { giftAppearance } from "../previews/gift-appearance";
import { GiftArtwork } from "../previews/gift-artwork";
import { Quote } from "../ui/market-controls";
import { RelativeAge } from "../ui/relative-age";
import { VenueIcon } from "../ui/icons";
import { activityLabel, activityTime, discount, priceDirection } from "./model";
import type { ActivityEvent, ActivityRow } from "./model";

export const TimelineRow = memo(function TimelineRow({
  row,
  options,
  collection,
  preview,
  venue,
  select,
  toggle,
}: {
  row: ActivityRow;
  options: ReadonlyMap<string, CatalogOption>;
  collection: string;
  preview?: GiftMedia;
  venue: string;
  select: (event: ActivityEvent) => void;
  toggle: (key: string) => void;
}) {
  const { event } = row;
  const order = event.order;
  const label = activityLabel(event);
  const currency = order.book.currency_id;
  const media = giftAppearance(order, options);
  const grouped = "count" in row;
  const number = grouped ? undefined : serial(order);
  const removed = event.kind === "removed" || event.kind === "bid_removed";
  const mark = !grouped && order.kind === "ask" && !removed && discount(event);
  const direction = priceDirection(event);
  const groupLabel =
    grouped &&
    {
      listed: "new listings",
      repriced: direction === "down" ? "prices cut" : "prices raised",
      updated: "listing updates",
      removed: "delistings",
      sold: "sales",
      bid_placed: "new bids",
      bid_changed: "bid changes",
      bid_removed: "bid removals",
    }[event.kind];
  return (
    <li
      className={`activity-row${!grouped && row.nested ? " activity-nested" : ""}`}
    >
      <button
        className="activity-row-trigger"
        data-order-id={!grouped ? order.id : undefined}
        data-activity-id={row.key}
        aria-expanded={grouped ? row.expanded : undefined}
        aria-haspopup={grouped ? undefined : "dialog"}
        onClick={() => (grouped ? toggle(row.key) : select(event))}
      >
        <span className="activity-art" aria-hidden="true">
          <GiftArtwork
            {...(grouped || order.target.kind !== "gift"
              ? { media: preview }
              : media)}
            fallback={collection.slice(0, 1)}
            surface="item"
            playback="static"
            patternLayout="card"
          />
        </span>
        <span className="activity-row-copy">
          <span className="activity-row-title">
            <span className="activity-title-text" title={collection}>
              {grouped && (
                <>
                  {row.count} {groupLabel} ·{" "}
                </>
              )}
              {collection}
            </span>
            {number && <span className="activity-number"> #{number}</span>}
          </span>
          <span className="activity-meta">
            {!grouped && <span className="activity-kind">{label}</span>}
            <span className="activity-market" title={venue}>
              <VenueIcon name={venue} />
              <span>{venue}</span>
              <RelativeAge
                at={activityTime(event)}
                label={label}
                className="activity-age"
              />
            </span>
          </span>
        </span>
        {grouped ? (
          <span className="activity-show">
            {row.expanded ? "Hide" : "Show"}
          </span>
        ) : (
          <span
            className="activity-value"
            title={`${amount(order.price)} ${currency}`}
          >
            <span className="activity-price">
              {event.previous_price && (
                <span className="activity-previous">
                  {amount(event.previous_price)}{" "}
                  <span aria-hidden="true">→</span>
                </span>
              )}
              {removed && <span className="activity-previous">Was</span>}
              <span className="activity-current">
                <Quote
                  price={order.price}
                  currency={currency}
                  format="listing"
                />
              </span>
            </span>
            {mark && mark.below && (
              <span className="activity-discount">{mark.compact}</span>
            )}
          </span>
        )}
      </button>
    </li>
  );
});
