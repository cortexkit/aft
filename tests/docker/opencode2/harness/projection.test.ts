import { expect, test } from "bun:test";
import { TRUNCATION_TRAILER_PATTERN } from "./projection.js";

test.each(["results", "ranked results"])("search truncation trailers accept %s", (unit) => {
  const match = new RegExp(TRUNCATION_TRAILER_PATTERN).exec(
    `shown 1 of 2 ${unit} (cap) · narrow: topK`,
  );
  expect(match?.groups).toMatchObject({ unit, reason: "cap" });
});
