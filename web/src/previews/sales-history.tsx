import { useEffect, useState } from "react";
import { orderKey } from "../orderbook/order-activity";
import { serial } from "../orderbook";
import { modelMedia, type CatalogOption } from "../market";
import { GiftPreview } from "./gift-preview";
import type { ValuationSubject } from "../order-target";
import { SharedIcon, VenueIcon } from "../ui/icons";
import { Quote } from "../ui/market-controls";
import { fullTimestamp } from "../ui/time";
import {
  firstSalePage,
  salePageKey,
  type SalePosition,
  previewSales,
  previewSaleScopes,
  type PreviewSale,
  type SaleScope,
} from "./sales-history-data";
import { UsdAtSale } from "./usd-at-sale";

const saleDate = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
  hour: "2-digit",
  hourCycle: "h23",
  minute: "2-digit",
});

const olderSaleDate = new Intl.DateTimeFormat(undefined, {
  year: "numeric",
  month: "short",
  day: "numeric",
});

type SaleListProps = {
  names: ReadonlyMap<string, string>;
  options: ReadonlyMap<string, CatalogOption>;
  onSale: (order: PreviewSale) => void;
};

export function SalesHistory({
  subject,
  ...list
}: SaleListProps & { subject: ValuationSubject }) {
  const scopes = previewSaleScopes(subject);
  const [open, setOpen] = useState(false);
  const [selected, setSelected] = useState<SaleScope["id"]>("gift");
  const scope = scopes.find((item) => item.id === selected) ?? scopes[0];
  if (!scope) return null;
  return (
    <details
      className="detail-sales"
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary>
        <SharedIcon name="history" />
        <span>Sales</span>
      </summary>
      <div className="detail-sales-content">
        {scopes.length > 1 ? (
          <div
            className="segments detail-sales-scopes"
            role="group"
            aria-label="Sales matching"
          >
            {scopes.map((item) => (
              <button
                key={item.id}
                type="button"
                className={item.id === scope.id ? "active" : ""}
                aria-pressed={item.id === scope.id}
                onClick={() => setSelected(item.id)}
              >
                {item.label}
                <small>{item.periodLabel}</small>
              </button>
            ))}
          </div>
        ) : (
          <div className="detail-sales-note">
            <strong>{scope.label}</strong>
            <span>{scope.periodLabel}</span>
          </div>
        )}
        {scopes.map((item) => (
          <SalesPages
            key={JSON.stringify(item.filters)}
            active={open && item === scope}
            scope={item}
            {...list}
          />
        ))}
      </div>
    </details>
  );
}

// Keep just the current boundary and its predecessors for each filter. Only
// the visible filter subscribes to page reads or mounts artwork.
function SalesPages({
  active,
  ...props
}: SaleListProps & { active: boolean; scope: SaleScope }) {
  const [position, setPosition] = useState(firstSalePage);
  return active ? (
    <SalesResults {...props} position={position} setPosition={setPosition} />
  ) : null;
}

function SalesResults({
  scope: { id, filters },
  position,
  setPosition,
  ...list
}: SaleListProps & {
  scope: SaleScope;
  position: SalePosition;
  setPosition: (position: SalePosition) => void;
}) {
  const [data, setData] = useState(() =>
    previewSales.peek(salePageKey(filters, position)),
  );
  // Only commit navigation after the next page succeeds. A cancelled request
  // must not change the position restored when this filter is opened again.
  const [request, setRequest] = useState<SalePosition | null>(() =>
    data ? null : position,
  );
  const [failed, setFailed] = useState(false);
  const key = request && salePageKey(filters, request);
  const loading = !!request && !failed;
  useEffect(() => {
    if (!key || !request || failed) return;
    const stop = new AbortController();
    previewSales.get(key, stop.signal).then(
      (data) => {
        if (stop.signal.aborted) return;
        setData(data);
        setPosition(request);
        setRequest(null);
      },
      () => {
        if (!stop.signal.aborted) setFailed(true);
      },
    );
    return () => stop.abort();
  }, [key, request, failed, setPosition]);
  const newer = position.newer;
  const older: SalePosition | undefined = data?.end
    ? {
        start: data.end,
        from: data.from,
        page: position.page + 1,
        newer: position,
      }
    : undefined;
  function goTo(next: SalePosition | undefined) {
    if (!next) return;
    setFailed(false);
    setRequest(next);
  }
  return (
    <>
      {data?.rows.length ? (
        <ul className="detail-sales-list" aria-label="Sales history">
          {data.rows.map((order) => (
            <SaleRow
              key={orderKey(order)}
              order={order}
              exact={id === "gift"}
              {...list}
            />
          ))}
        </ul>
      ) : data ? (
        <p className="detail-sales-note" role="status">
          {newer || older
            ? "No matching sales on this page"
            : id === "gift"
              ? "No sales recorded for this gift"
              : "No matching sales"}
        </p>
      ) : null}
      {failed && (
        <div className="detail-sales-note" role="status">
          <span>Sales unavailable</span>
          <button type="button" onClick={() => setFailed(false)}>
            Retry
          </button>
        </div>
      )}
      {loading && !data && (
        <p className="detail-sales-note" role="status">
          Loading sales…
        </p>
      )}
      {(newer || older) && (
        <div className="detail-sales-note">
          <button
            type="button"
            disabled={loading || !newer}
            onClick={() => goTo(newer)}
          >
            Newer
          </button>
          <span aria-live="polite">
            {loading ? "Loading…" : `Page ${position.page}`}
          </span>
          <button
            type="button"
            disabled={loading || !older}
            onClick={() => goTo(older)}
          >
            Older
          </button>
        </div>
      )}
    </>
  );
}

function SaleRow({
  order,
  exact,
  names,
  options,
  onSale,
}: SaleListProps & { order: PreviewSale; exact: boolean }) {
  const id = order.book.venue_id;
  const venue =
    names.get(id) ||
    (id === "mrkt" ? "MRKT" : id.charAt(0).toUpperCase() + id.slice(1));
  const at = order.executed_at;
  const number = serial(order);
  const showModel = !exact && modelMedia(order, options);
  const timestamp = new Date(at);
  const date = (
    timestamp.getFullYear() === new Date().getFullYear()
      ? saleDate
      : olderSaleDate
  ).format(timestamp);
  return (
    <li>
      <button
        type="button"
        className="detail-sale"
        aria-haspopup="dialog"
        aria-label={`View sold gift${number ? " #" + number : ""} on ${venue}, ${date}, ${order.price} ${order.book.currency_id}`}
        onClick={() => onSale(order)}
      >
        <span className="detail-sale-icon" title={venue}>
          {showModel && (
            <GiftPreview
              order={order}
              options={options}
              surface="item"
              playback="static"
              fallback=""
            />
          )}
          <span className="detail-sale-venue">
            <VenueIcon name={venue} />
          </span>
        </span>
        <span className="detail-sale-facts">
          <strong>{!exact && number ? `#${number}` : venue}</strong>
          <time dateTime={at} title={fullTimestamp(at)}>
            {date}
          </time>
        </span>
        <span className="detail-sale-price">
          <span className="detail-sale-quote">
            <Quote currency={order.book.currency_id} price={order.price} wrap />
          </span>
          {order.usd_at_sale && <UsdAtSale quote={order.usd_at_sale} compact />}
        </span>
      </button>
    </li>
  );
}
