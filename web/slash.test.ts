import { expect, test } from "bun:test";
import { slash, suggest } from "./slash";

test("faden's commands become their message, the rest stay text", () => {
  expect(slash(" /stop\n", "c")).toEqual({ type: "interrupt", chat: "c" });
  expect(slash("/archive", "c")).toEqual({ type: "archive", chat: "c" });
  expect(slash("/compact", "c")).toBeNull();
  expect(slash("/stop now", "c")).toBeNull();
  expect(slash("/toString", "c")).toBeNull();
});

test("suggestions complete a lone /prefix from faden's and the harness's commands", () => {
  expect(suggest("/ar")).toEqual(["archive"]);
  expect(suggest("/", ["compact", "stop"])).toEqual(["stop", "archive", "compact"]);
  expect(suggest("/c", ["compact", "context"])).toEqual(["compact", "context"]);
  expect(suggest("/review-", ["review-loop", "ponytail:ponytail"])).toEqual(["review-loop"]);
  expect(suggest("/stop")).toEqual([]);
  expect(suggest("/stop ")).toEqual([]);
  expect(suggest("hi /c", ["compact"])).toEqual([]);
  expect(suggest("/", Array.from({ length: 20 }, (_, i) => `c${i}`))).toHaveLength(8);
});
