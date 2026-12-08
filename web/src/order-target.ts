import type { Order, ValuationResponse } from "./market.ts";

type Gift = Extract<Order["target"], { kind: "gift" }>;
export type PreviewOrder = Pick<Order, "target"> & Partial<Pick<Order, "kind">>;
export type ValuationSubject = PreviewOrder & {
  book: Pick<Order["book"], "collection_id" | "currency_id">;
};
export function resolvedGiftSubject(
  target: ValuationResponse["target"] | undefined,
  currency: string,
): ValuationSubject | undefined {
  if (target?.kind !== "gift") return;
  const { collection_id, id, number, traits } = target.gift;
  return {
    book: { collection_id, currency_id: currency },
    target: { kind: "gift", id, number, traits },
  };
}
const single = (ids: readonly string[]) =>
  ids.length === 1 ? ids[0] : undefined;

/** An execution uses gift visuals, but criteria never supply a fabricated identity. */
export function giftPresentation(
  order: PreviewOrder,
): Pick<Gift, "traits" | "number"> | undefined {
  if (order.target.kind === "gift") return order.target;
  if (order.kind !== "executed" || order.target.kind !== "criteria") return;
  const { models, backdrops, patterns, number } = order.target;
  return {
    traits: {
      model: single(models),
      backdrop: single(backdrops),
      pattern: single(patterns),
    },
    number:
      number?.min != null && number.min === number.max ? number.min : undefined,
  };
}

export function criteriaPresentation(order: PreviewOrder) {
  return order.kind !== "executed" && order.target.kind === "criteria"
    ? order.target
    : undefined;
}
