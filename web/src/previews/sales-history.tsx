import { useEffect, useState, type ReactNode } from "react";
import { orderKey } from "../orderbook/order-activity";
import { serial } from "../orderbook";
import { modelMedia, type CatalogOption } from "../market";
import { GiftPreview } from "./gift-preview";
import type { ValuationSubject } from "../order-target";
import { VenueIcon } from "../ui/icons";
import { Quote } from "../ui/market-controls";
import { fullTimestamp } from "../ui/time";
import {
  appendSales,
  firstSalePage,
  salePageKey,
  type SalePosition,
  type SalePage,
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
  hour: "2-digit",
  hourCycle: "h23",
  minute: "2-digit",
});

type SaleListProps = {
  names: ReadonlyMap<string, string>;
  options: ReadonlyMap<string, CatalogOption>;
  onSale: (order: PreviewSale) => void;
};

export type SalesView = {
  restore?: { sheet: number; pane: number; focus: string };
  history: boolean;
  scope: SaleScope["id"];
  pages: Map<string, SalePage>;
};
export const newSalesView = (): SalesView => ({
  history: false,
  scope: "gift",
  pages: new Map(),
});

export function SalesHistory({
  subject,
  view,
  children,
  ...list
}: SaleListProps & {
  subject: ValuationSubject;
  view: SalesView;
  children: ReactNode;
}) {
  const scopes = previewSaleScopes(subject);
  const [history, setHistory] = useState(view.history);
  const [selected, setSelected] = useState(view.scope);
  const scope = scopes.find((item) => item.id === selected) ?? scopes[0];
  if (!scope) return <>{children}</>;
  function choose(id: SaleScope["id"]) {
    view.scope = id;
    setSelected(id);
  }
  return (
    <>
      <div
        className="segments detail-tabs"
        role="group"
        aria-label="Gift information"
      >
        {["Details", "Sales history"].map((name, i) => (
          <button
            key={name}
            type="button"
            className={history === !!i ? "active" : ""}
            aria-pressed={history === !!i}
            onClick={() => {
              view.history = !!i;
              setHistory(!!i);
            }}
          >
            {name}
          </button>
        ))}
      </div>
      {!history ? (
        children
      ) : (
        <section className="detail-sales" aria-label="Sales history">
          {scopes.length > 1 && (
            <div
              className="detail-sales-scopes"
              role="group"
              aria-label="Sales matching"
            >
              {scopes.map((item) => (
                <button
                  key={item.id}
                  type="button"
                  aria-pressed={item === scope}
                  onClick={() => choose(item.id)}
                >
                  {item.id === "gift" ? "This gift" : "Similar gifts"}
                </button>
              ))}
            </div>
          )}
          <p className="detail-sales-caption">
            {scope.label} · {scope.periodLabel}
          </p>
          <SalesResults
            key={JSON.stringify(scope.filters)}
            scope={scope}
            pages={view.pages}
            similar={
              scope.id === "gift" && scopes.length > 1
                ? () => choose("traits")
                : undefined
            }
            {...list}
          />
        </section>
      )}
    </>
  );
}

function SalesResults({
  scope: { id, filters },
  pages,
  similar,
  ...list
}: SaleListProps & {
  scope: SaleScope;
  pages: SalesView["pages"];
  similar?: () => void;
}) {
  const firstKey = salePageKey(filters, firstSalePage);
  const [data, setData] = useState(
    () => pages.get(firstKey) ?? previewSales.peek(firstKey),
  );
  useEffect(() => {
    if (data) pages.set(firstKey, data);
  }, [pages, firstKey, data]);
  const [request, setRequest] = useState<SalePosition | null>(() =>
    data ? null : firstSalePage,
  );
  const [failed, setFailed] = useState(false);
  const key = request && salePageKey(filters, request);
  useEffect(() => {
    if (!key || !request || failed) return;
    const stop = new AbortController();
    previewSales.get(key, stop.signal).then(
      (page) => {
        if (stop.signal.aborted) return;
        const next = appendSales(data, page);
        setData(next);
        setRequest(null);
      },
      () => {
        if (!stop.signal.aborted) setFailed(true);
      },
    );
    return () => stop.abort();
  }, [key, request, failed, data]);
  return (
    <>
      {!!data?.rows.length && (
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
      )}
      {data && !data.rows.length && !data.end && (
        <div className="detail-sales-empty">
          <p role="status">
            {id === "gift"
              ? "No sales recorded for this gift"
              : "No matching sales in the last 30 days"}
          </p>
          {similar && (
            <button type="button" onClick={similar}>
              View similar sales
            </button>
          )}
        </div>
      )}
      {failed ? (
        <div className="detail-sales-note" role="status">
          Sales unavailable
          <button type="button" onClick={() => setFailed(false)}>
            Retry
          </button>
        </div>
      ) : request && !data ? (
        <div role="status" className="sale-skeleton">
          <span className="sr">Loading sales…</span>
          <i />
          <i />
          <i />
        </div>
      ) : (
        data?.end && (
          <button
            type="button"
            className="sales-more"
            disabled={!!request}
            onClick={() => setRequest({ start: data.end, from: data.from })}
          >
            {request ? "Loading…" : "Load more"}
          </button>
        )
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
        data-sale-key={orderKey(order)}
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
          {!exact && number && <span className="sale-market">{venue}</span>}
          <time dateTime={at} title={fullTimestamp(at)}>
            {date}
          </time>
        </span>
        <span className="detail-sale-price">
          <span className="detail-sale-quote">
            <Quote
              currency={order.book.currency_id}
              price={order.price}
              format={/^0\.00/.test(order.price) ? "exact" : "rounded"}
              wrap
            />
          </span>
          {order.usd_at_sale && <UsdAtSale quote={order.usd_at_sale} compact />}
        </span>
      </button>
    </li>
  );
}
