import type { Order } from "../market";

const dollars = new Intl.NumberFormat(undefined, {
  style: "currency",
  currency: "USD",
});

export function UsdAtSale({
  quote,
  className,
  compact = false,
}: {
  quote: NonNullable<Order["usd_at_sale"]>;
  className?: string;
  compact?: boolean;
}) {
  return (
    <small
      className={className}
      title={`Approximate USD at sale · ${quote.resolution} GRAM/USD rate`}
    >
      ≈{dollars.format(Number(quote.value))}
      {!compact && " at sale"}
    </small>
  );
}
