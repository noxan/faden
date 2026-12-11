import { expect, test } from "bun:test";
import { versionStatus } from "./version";

test("displays the daemon's version status", () => {
  const current = { version: "0.1.0+abc1234", behind: 0 };
  expect(versionStatus(true, current)).toBe("latest");
  expect(versionStatus(true, { ...current, behind: 1 })).toBe("1 commit behind: rebuild and restart");
  expect(versionStatus(true, { ...current, behind: 2 })).toBe("2 commits behind: rebuild and restart");
  expect(versionStatus(true, { ...current, behind: null })).toBe("unknown");
  expect(versionStatus(true, null)).toBe("unknown");
  expect(versionStatus(false, current)).toBe("offline");
  expect(versionStatus(true, current, true)).toBe("outdated: rebuild and restart");
});
