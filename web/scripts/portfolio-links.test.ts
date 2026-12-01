import { portfolioLaunch, decodedPortfolio } from "./navigation-helpers.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  portfolioFiltersFromParams,
  portfolioParams,
} from "../src/portfolio/links.ts";
import { telegramLink } from "../src/telegram.ts";
import { encodeTarget, targetFromParams } from "../src/targets.ts";
test("portfolio links use the shared readable filter codec and fall back to a stateless website URL", () => {
  const filters = {
    collection: "gift",
    traits: { models: ["model"], backdrops: ["black"], patterns: ["sun"] },
    number: "42",
    sort: "number_desc" as const,
  };
  const params = portfolioParams(filters, "XTR");
  params.set("user", "123");
  params.set("page", "portfolio");
  const config = {
    auth_enabled: true,
    bot_username: "gift_bot",
    public_url: "https://app.example",
  };
  const link = telegramLink(config, params)!;
  assert.equal(new URL(link).hostname, "t.me");
  const decoded = decodedPortfolio(
    new URL(link).searchParams.get("startapp")!,
  )!;
  assert.deepEqual(portfolioFiltersFromParams(decoded), filters);
  const large = portfolioParams(
    {
      ...filters,
      traits: { models: Array.from({ length: 100 }, (_, n) => `model-${n}`) },
    },
    "GRAM",
  );
  large.set("user", "123");
  large.set("page", "portfolio");
  assert.equal(portfolioLaunch(large), null);
  const website = new URL(telegramLink(config, large)!);
  assert.equal(website.hostname, "app.example");
  assert.equal(website.pathname, "/portfolio/123");
  const selection = portfolioFiltersFromParams(
    new URLSearchParams(website.hash.slice(1)),
  );
  assert.equal(selection.traits.models?.length, 100);
  assert.equal(selection.sort, "number_desc");
  assert(!website.toString().includes("version="));
});
test("malformed and ambiguous portfolio links cannot create valid launch payloads", () => {
  for (const user of ["0", "-1", "9007199254740992", "1e3"]) {
    assert.equal(portfolioLaunch(new URLSearchParams({ user })), null);
  }
  for (const payload of [
    "portfolio-123__sort-unknown",
    "portfolio-123__c-MythMask__ci-gift",
    "portfolio-123__user-456",
    "portfolio-123__sort-value-desc__sort-number-desc",
  ]) {
    assert.equal(decodedPortfolio(payload), null);
  }
});

test("Main Mini App return links do not need a separate public origin", () => {
  const params = new URLSearchParams({
    page: "portfolio",
    user: "123",
    currency: "XTR",
    f: "",
    sort: "value_desc",
  });
  const url = telegramLink(
    { bot_username: "gift_bot", auth_enabled: true },
    params,
  )!;
  assert.equal(new URL(url).hostname, "t.me");
  assert.ok(decodedPortfolio(new URL(url).searchParams.get("startapp")!));
});

test("readable portfolio launches respect the exact 512-character boundary", () => {
  const header = "portfolio-123__ci-gift__mi-" + "a".repeat(240) + "__mi-";
  const suffix = "__sort-position-asc";
  for (const length of [512, 513]) {
    const model = "b".repeat(length - header.length - suffix.length);
    const params = portfolioParams(
      {
        collection: "gift",
        traits: { models: ["a".repeat(240), model] },
        number: "",
        sort: "position_asc",
      },
      "GRAM",
    );
    params.set("user", "123");
    const payload = portfolioLaunch(params);
    if (length === 512) {
      assert.equal(payload, header + model + suffix);
      assert.ok(decodedPortfolio(payload!));
    } else {
      assert.equal(payload, null);
      assert.equal(decodedPortfolio(header + model + suffix), null);
      params.set("t", "portfolio");
      assert.equal(encodeTarget(targetFromParams(params), 1024), null);
    }
  }
});
