import { Fragment, useEffect, useRef } from "react";
import { amount, compactAmount, listingAmount, roundedAmount } from "../amount";
import { CurrencySymbol, VenueIcon } from "./icons";
import { usePreviewEnvironment } from "../previews/preview-environment";

export function VenuePicker({
  venues,
  names,
  selected,
  select,
}: {
  venues: readonly string[];
  names: ReadonlyMap<string, string>;
  selected: string;
  select: (id: string) => void;
}) {
  return (
    <div className="venues" role="group" aria-label="Markets">
      {["", ...venues].map((id) => {
        const name = id ? names.get(id) || id : "All venues";
        return (
          <button
            type="button"
            className="venue"
            data-venue={name}
            key={id}
            title={name}
            aria-label={name}
            aria-pressed={selected === id}
            onClick={() => select(id)}
          >
            <VenueIcon name={name} />
          </button>
        );
      })}
    </div>
  );
}

export function Quote({
  price,
  currency,
  format = "exact",
  wrap = false,
}: {
  price: string;
  currency: string;
  format?: "exact" | "listing" | "compact" | "rounded";
  wrap?: boolean;
}) {
  const value = useRef<HTMLSpanElement>(null);
  const previous = useRef({ price, currency });
  const { pageVisible, reducedMotion } = usePreviewEnvironment();
  useEffect(() => {
    const old = previous.current;
    previous.current = { price, currency };
    const element = value.current;
    if (
      !element ||
      old.price === price ||
      old.currency !== currency ||
      !pageVisible ||
      reducedMotion ||
      !element.animate
    )
      return;
    const box = element.getBoundingClientRect();
    if (!box.width || box.bottom <= 0 || box.top >= innerHeight) return;
    const flash = element.animate(
      [
        {
          backgroundColor:
            getComputedStyle(element)
              .getPropertyValue("--quote-flash")
              .trim() || "transparent",
        },
        { backgroundColor: "transparent" },
      ],
      { duration: 350, easing: "ease-out" },
    );
    flash.id = "price-highlight";
    return () => flash.cancel();
  }, [price, currency, pageVisible, reducedMotion]);
  const display =
    format === "compact"
      ? compactAmount(price)
      : format === "listing"
        ? listingAmount(price)
        : format === "rounded"
          ? amount(roundedAmount(price))
          : amount(price);
  return (
    <>
      <CurrencySymbol currency={currency} />
      <span
        ref={value}
        className={`quote-amount${display.length > 9 ? " precise" : ""}`}
        title={format !== "exact" ? `${amount(price)} ${currency}` : undefined}
        aria-label={
          format !== "exact" ? `${amount(price)} ${currency}` : undefined
        }
      >
        {wrap
          ? display.split("\u00a0").map((group, index) => (
              <Fragment key={index}>
                {index > 0 && (
                  <>
                    {"\u00a0"}
                    <wbr />
                  </>
                )}
                {group}
              </Fragment>
            ))
          : display}
      </span>
    </>
  );
}
