import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  targetFromParams,
  targetParams,
  decodeTarget,
  encodeTarget,
  targetInlineQuery,
  targetWebsiteUrl,
  targetBotUrl,
} from "../src/targets.ts";
const fixtures = JSON.parse(
  readFileSync(
    new URL("../../crates/market-links/tests/targets.json", import.meta.url),
    "utf8",
  ),
);
test("Rust and GUI use identical target queries, launches and inline text", () => {
  for (const f of fixtures) {
    const target = targetFromParams(new URLSearchParams(f.query));
    assert.equal(targetParams(target).toString(), f.query);
    assert.equal(targetInlineQuery(target), f.inline);
    assert.equal(encodeTarget(target), f.launch);
    assert.equal(targetParams(decodeTarget(f.launch)!).toString(), f.query);
    const website = new URL(targetWebsiteUrl(target, "https://app.example/"));
    if (target.type === "gift") {
      assert.equal(website.pathname, `/gift/${target.slug}`);
      assert.equal(website.searchParams.get("currency") ?? "GRAM", target.currency_id);
      assert.equal(website.hash, "");
      continue;
    }
    assert.equal(website.search, "");
    // Portfolio URLs carry their owner in the route, rather than the fragment.
    if (target.type !== "portfolio")
      assert.equal(
        targetParams(
          targetFromParams(new URLSearchParams(website.hash.slice(1))),
        ).toString(),
        f.query,
      );
    assert(!/version=|offset=|token=/.test(website.hash));
  }
});
test("gift website links preserve an installation path and omit the default currency", () => {
  assert.equal(
    targetWebsiteUrl(
      { type: "gift", slug: "MythMask-52692", currency_id: "GRAM" },
      "https://app.example/base/?old=1#stale",
    ),
    "https://app.example/base/gift/MythMask-52692",
  );
});
test("old Market gift links decode to a gift and only emit its standalone links", () => {
  const target = { type: "gift", slug: "Gift-123", currency_id: "XTR" } as const;
  assert.deepEqual(
    decodeTarget("market-bids__ci-unrelated__currency-XTR__gift-Gift-123"),
    target,
  );
  assert.deepEqual(
    targetFromParams(
      new URLSearchParams("t=market&gift=Gift-123&f=c%3Dunrelated&currency=XTR"),
    ),
    target,
  );
  assert.equal(encodeTarget(target), "gift-Gift-123__currency-XTR");
  assert.equal(decodeTarget("market-asks__gift-Gift-1__gift-Gift-2"), null);
});
test("retired launch formats are rejected", () => {
  for (const launch of [
    "t_dD1naWZ0JmdpZnQ9R2lmdC0x",
    "v_Y3VycmVuY3k9R1JBTQ",
    "p_dXNlcj03",
    "portfolio_7",
  ])
    assert.equal(decodeTarget(launch), null);
});

test("readable Market and Feed launches preserve tabs, currency and filters", () => {
  for (const [query, readable] of [
    [
      "t=market&mode=executed&f=c%3D%40slug%3AMythMask",
      "market-sales__c-MythMask",
    ],
    [
      "t=feed&f=b%3D%40name%3ABlack&events=listed,repriced,removed,updated&activity=interesting",
      "feed-asks__b-Black",
    ],
    [
      "t=feed&events=sold&activity=all&currency=XTR&venue=my_venue",
      "feed-sales__currency-XTR__venue-my_5Fvenue__activity-all",
    ],
    [
      "t=feed&events=listed,sold&activity=interesting",
      "feed-custom__events-listed_2Csold",
    ],
    [
      "t=market&f=c%3D%40slug%3AMythMask%7Cm%3D%40name%3AA__B%2Ctg.gift.model.1",
      "market-asks__c-MythMask__m-A_5F_5FB__mi-tg_2Egift_2Emodel_2E1",
    ],
  ]) {
    const target = targetFromParams(new URLSearchParams(query));
    assert.equal(encodeTarget(target), readable);
    assert.equal(
      targetParams(decodeTarget(readable)!).toString(),
      targetParams(target).toString(),
    );
  }
  assert.equal(decodeTarget("feed-custom"), null);
  assert.equal(decodeTarget("feed-asks__events-sold"), null);
  assert.equal(decodeTarget("market-sales__ci-gift__c-MythMask"), null);
  assert.equal(decodeTarget("market-bids__currency-GRAM__currency-XTR"), null);
  assert.equal(decodeTarget("market-asks__b-Black_FF"), null);
  assert.equal(decodeTarget("gift-Gift-1__c-MythMask"), null);
  assert.equal(decodeTarget("portfolio-7__n-1_7Cb-Black"), null);
  assert.equal(decodeTarget("market-sales__sort-identity"), null);
  assert.equal(decodeTarget("feed-custom__events-unknown"), null);
  assert.equal(decodeTarget("feed-all__activity-unsupported"), null);
  assert.equal(decodeTarget("feed-all__gift-Gift-123"), null);
});
test("bot deep links dispatch short launches and preserve large drafts", () => {
  const gift = targetFromParams(new URLSearchParams({ gift: "Gift-1" })),
    url = new URL(targetBotUrl(gift, "gift_bot"));
  assert(url.searchParams.get("start"));
  assert.deepEqual(decodeTarget(url.searchParams.get("start")!), gift);
  const market = targetFromParams(
    new URLSearchParams({
      t: "market",
      f:
        "c=gift|m=" +
        Array.from({ length: 100 }, (_, i) => `model-${i}`).join(","),
    }),
  );
  const draft = new URL(targetBotUrl(market, "gift_bot"));
  assert(draft.searchParams.get("text")?.includes("model-99"));
  assert(!draft.searchParams.has("startapp"));
  assert.throws(() => targetBotUrl(gift, "bad/name"));
});
