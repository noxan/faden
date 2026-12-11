import { expect, test } from "bun:test";
import { mayTouch, presence } from "./people";

test("presence names others and fresh typers only", () => {
  const online = [
    { name: "rick", role: null },
    { name: "Bob", role: "drive" as const },
  ];
  expect(presence(online, {}, "rick", 0)).toBe("Here: Bob (drive)");
  expect(presence(online, { Bob: 1000 }, "Bob", 2000)).toBe("Here: rick (owner)");
  expect(presence(online, { Bob: 1000, Cy: 1500 }, "rick", 2000)).toBe("Here: Bob (drive) · Bob, Cy are typing…");
  expect(presence(online, { Bob: 1000 }, "rick", 5000)).toBe("Here: Bob (drive)");
  expect(presence([], {}, "rick", 0)).toBe("");
});

test("only the owner or the author touches a queued message", () => {
  expect(mayTouch(null, "Bob")).toBe(true);
  expect(mayTouch({ name: "Bob", role: "drive" }, "Bob")).toBe(true);
  expect(mayTouch({ name: "Bob", role: "drive" }, undefined)).toBe(false);
  expect(mayTouch({ name: "Bob", role: "drive" }, "Cy")).toBe(false);
});
