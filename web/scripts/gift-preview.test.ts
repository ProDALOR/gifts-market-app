import { test } from "node:test";
import assert from "node:assert/strict";
import { giftSlugForLookup } from "../src/valuation/slug.ts";
import {
  updateGifts,
  favoriteLimit,
  type GiftLibrary,
} from "../src/previews/gift-library.ts";
import {
  appendSales,
  type PreviewSale,
} from "../src/previews/sales-history-data.ts";

test("lookup recognizes copied gift links, slugs and Telegram links only", () => {
  const parse = (text: string) =>
    giftSlugForLookup(text, "https://igifts-app.com");
  for (const text of [
    "MythMask-42",
    "https://t.me/nft/MythMask-0042",
    "https://igifts-app.com/gift/MythMask-42?currency=XTR",
  ])
    assert.equal(parse(text), "MythMask-42");
  for (const text of [
    "https://other.test/gift/MythMask-42",
    "https://user@igifts-app.com/gift/MythMask-42",
    "https://igifts-app.com/gift/MythMask-42/extra",
    "MythMask-0",
    "/gift/not-valid",
  ])
    assert.equal(parse(text), undefined);
});

test("recents are bounded, deduplicated and independent of saved gifts", () => {
  let state: GiftLibrary = { recent: [], favorites: [] };
  for (let i = 1; i < 32; i++) state = updateGifts(state, "view", "Mask-" + i);
  assert.equal(state.recent.length, 24);
  state = updateGifts(state, "view", "mask-0030");
  assert.deepEqual(state.recent.slice(0, 3), ["mask-30", "Mask-31", "Mask-29"]);
  assert.equal(updateGifts(state, "view", "mask-30"), state);
  state = updateGifts(state, "favorite", "Mask-30");
  state = updateGifts(state, "clear");
  assert.deepEqual(state, { recent: [], favorites: ["Mask-30"] });
  assert.deepEqual(updateGifts(state, "favorite", "mask-30").favorites, []);
  assert.equal(updateGifts(state, "view", "not-a-gift"), state);
  state.favorites = Array.from(
    { length: favoriteLimit },
    (_, i) => "Mask-" + (i + 1),
  );
  assert.equal(updateGifts(state, "favorite", "Other-1"), state);
});
test("sale history appends without duplicating overlaps and stops repeated boundaries", () => {
  const sale = (venue_id: string, id: string) =>
    ({ book: { venue_id }, id }) as PreviewSale;
  const a = sale("MRKT", "1"),
    b = sale("Portals", "1"),
    c = sale("Portals", "2");
  const page = appendSales(undefined, {
    rows: [a, b],
    end: "first",
    from: "start",
  });
  const next = appendSales(page, {
    rows: [b, c],
    end: "second",
    from: "start",
  });
  assert.deepEqual(next.rows, [a, b, c]);
  assert.equal(next.from, "start");
  assert.equal(next.end, "second");
  assert.equal(appendSales(next, next).end, null);
});
