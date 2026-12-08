import { useEffect, useState } from "react";
import { listingLink, serial } from "../orderbook";
import type { ValuationSubject } from "../order-target";
import { SharedIcon, VenueIcon } from "../ui/icons";
import { Quote } from "../ui/market-controls";
import { fullTimestamp } from "../ui/time";
import {
  previewSales,
  previewSaleScopes,
  type PreviewSale,
} from "./recent-sales-data";
import { UsdAtSale } from "./usd-at-sale";

const saleDate = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
  hour: "numeric",
  minute: "2-digit",
});

export function RecentSales({
  subject,
  names,
}: {
  subject: ValuationSubject;
  names: ReadonlyMap<string, string>;
}) {
  const scopes = previewSaleScopes(subject);
  const [open, setOpen] = useState(false);
  const [selected, setSelected] = useState<"gift" | "similar">("gift");
  const scope = scopes.find((item) => item.id === selected) ?? scopes[0];
  if (!scope) return null;
  const queryKey = JSON.stringify(scope.filters);
  return (
    <details
      className="detail-sales"
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary>
        <SharedIcon name="history" />
        <span>Recent sales</span>
      </summary>
      {open && (
        <div className="detail-sales-content">
          <div className="detail-sales-toolbar">
            {scopes.length > 1 ? (
              <div
                className="detail-sales-scopes"
                role="group"
                aria-label="Sale scope"
              >
                {scopes.map((item) => (
                  <button
                    key={item.id}
                    type="button"
                    aria-pressed={item.id === scope.id}
                    onClick={() => setSelected(item.id)}
                  >
                    {item.label}
                  </button>
                ))}
              </div>
            ) : (
              <span className="detail-sales-period">{scope.label}</span>
            )}
            <span className="detail-sales-period">Last 30 days</span>
          </div>
          <SalesResults key={queryKey} queryKey={queryKey} names={names} />
        </div>
      )}
    </details>
  );
}

function SalesResults({
  queryKey,
  names,
}: {
  queryKey: string;
  names: ReadonlyMap<string, string>;
}) {
  const [rows, setRows] = useState(() => previewSales.peek(queryKey));
  const [error, setError] = useState(false);
  const [attempt, retry] = useState(0);
  useEffect(() => {
    const stop = new AbortController();
    previewSales.get(queryKey, stop.signal).then(
      (data) => {
        if (!stop.signal.aborted) setRows(data);
      },
      () => {
        if (!stop.signal.aborted) setError(true);
      },
    );
    return () => stop.abort();
  }, [queryKey, attempt]);
  if (error)
    return (
      <div className="detail-sales-note" role="status">
        <span>Sales unavailable</span>
        <button
          type="button"
          onClick={() => {
            setError(false);
            retry((count) => count + 1);
          }}
        >
          Retry
        </button>
      </div>
    );
  if (!rows?.length)
    return (
      <p className="detail-sales-note" role="status">
        {rows ? "No observed sales in this period" : "Loading sales…"}
      </p>
    );
  return (
    <ul className="detail-sales-list" aria-label="Recent executions">
      {rows.map((order) => (
        <SaleRow
          key={JSON.stringify([order.book.venue_id, order.id])}
          order={order}
          venue={names.get(order.book.venue_id) || order.book.venue_id}
        />
      ))}
    </ul>
  );
}
function SaleRow({ order, venue }: { order: PreviewSale; venue: string }) {
  const at = order.executed_at;
  const number = serial(order);
  const url = listingLink(order);
  const icon = <VenueIcon name={venue} />;
  return (
    <li className="detail-sale">
      <div className="detail-sale-venue">
        {url ? (
          <a
            href={url}
            target="_blank"
            rel="noreferrer"
            aria-label={`View sale on ${venue}`}
            title={venue}
          >
            {icon}
          </a>
        ) : (
          <span role="img" aria-label={venue} title={venue}>
            {icon}
          </span>
        )}
      </div>
      <div className="detail-sale-facts">
        {number && <strong>#{number}</strong>}
        <time dateTime={at} title={fullTimestamp(at)}>
          {saleDate.format(new Date(at))}
        </time>
      </div>
      <div className="detail-sale-price">
        <span className="detail-sale-quote">
          <Quote currency={order.book.currency_id} price={order.price} wrap />
        </span>
        {order.usd_at_sale && <UsdAtSale quote={order.usd_at_sale} compact />}
      </div>
    </li>
  );
}
