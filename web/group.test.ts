import { expect, test } from "bun:test";
import { group } from "./group";

test("runs of tool calls group, hidden events don't split them, others do", () => {
  const t = (type: string) => ({ type });
  const items = group(
    ["user", "tool_started", "tool_finished", "queued", "tool_started", "approval_requested", "tool_finished", "text"].map(t),
    5,
  );
  expect(items.map((i) => [i.key, i.tools, i.evs.length])).toEqual([
    [5, false, 1],
    [6, true, 4], // the result after the card joins its run
    [10, false, 1],
    [12, false, 1],
  ]);
});
