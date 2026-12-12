import { expect, test } from "bun:test";
import { lineClass, statText } from "./diff";

test("stats read +n −n, nothing when empty", () => {
  expect(statText({ added: 12, removed: 3 })).toBe("+12 −3");
  expect(statText({ added: 0, removed: 0 })).toBe("");
  expect(statText(undefined)).toBe("");
});

test("diff lines colour by prefix, headers excluded", () => {
  expect(["+a", "-b", "@@ -1 +1 @@", " c", "+++ b/x", "--- a/x"].map(lineClass)).toEqual(["add", "del", "hunk", "", "", ""]);
});
