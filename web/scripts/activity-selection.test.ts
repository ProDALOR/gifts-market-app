import assert from "node:assert/strict";
import { test } from "node:test";
import {
  activityFilters,
  activityParams,
  readActivityChoice,
} from "../src/activity/selection.ts";
const choice = () => ({ collection: "gift", venue: "", traits: {}, kinds: [] });
test("feed links round trip selected filters without redundant market mode", () => {
  const selected = {
    ...choice(),
    venue: "tonnel",
    traits: { models: ["model"], backdrops: ["back"] },
    kinds: ["sold" as const, "listed" as const],
  };
  const params = activityParams(selected, "XTR");
  assert.equal(params.has("mode"), false);
  assert.deepEqual(readActivityChoice(params), {
    ...selected,
    traits: { ...selected.traits, patterns: [] },
    kinds: ["listed", "sold"],
  });
});
test("invalid or unsupported links stay blocked instead of silently showing all events", () => {
  for (const params of [
    new URLSearchParams("events=unknown"),
    new URLSearchParams("events=listed&events=sold"),
    new URLSearchParams("filters=bad"),
    new URLSearchParams("f=n%3D10"),
    new URLSearchParams("min=10"),
  ]) {
    const selected = readActivityChoice(params);
    assert.ok(selected.error);
    assert.throws(() => activityFilters(selected, "", "GRAM"));
  }
});
test("scoped native IDs and resolved aliases work; unresolved aliases and oversized filters never query", () => {
  const selected = { ...choice(), traits: { models: ["@name:Dogfather"] } };
  assert.throws(() => activityFilters(selected, "gift", "GRAM"), /available/);
  assert.deepEqual(
    activityFilters(selected, "gift", "GRAM", { models: ["model"] }).models,
    ["model"],
  );
  assert.throws(
    () =>
      activityFilters(
        { ...choice(), traits: { backdrops: ["@name:Green"] } },
        "",
        "GRAM",
      ),
    /Choose a collection/,
  );
  assert.throws(
    () =>
      activityFilters(
        {
          ...choice(),
          traits: { models: Array.from({ length: 33 }, (_, i) => `m${i}`) },
        },
        "gift",
        "GRAM",
      ),
    /32/,
  );
  assert.equal(
    activityFilters(
      { ...choice(), traits: { models: Array(40).fill("model") } },
      "gift",
      "GRAM",
    ).models.length,
    1,
  );
});

test("links preserve the below-estimate filter and constrain it to ask events", () => {
  const selected = { ...choice(), belowEstimate: true };
  const decoded = readActivityChoice(activityParams(selected, "GRAM"));
  assert.equal(decoded.belowEstimate, true);
  const filters = activityFilters(decoded, "gift", "GRAM");
  assert.equal(filters.below_estimate, true);
  assert.deepEqual(filters.kinds, ["listed", "repriced"]);
});
