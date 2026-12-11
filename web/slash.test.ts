import { expect, test } from "bun:test";
import { slash } from "./slash";

test("faden's commands become their message, the rest stay text", () => {
  expect(slash(" /stop\n", "c")).toEqual({ type: "interrupt", chat: "c" });
  expect(slash("/archive", "c")).toEqual({ type: "archive", chat: "c" });
  expect(slash("/compact", "c")).toBeNull();
  expect(slash("/stop now", "c")).toBeNull();
  expect(slash("/toString", "c")).toBeNull();
});
