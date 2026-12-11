import type { Ev } from "./store";

const TOOL = new Set(["tool_started", "tool_finished"]);
// Draw nothing on their own, so they must not split a run of tool calls.
const HIDDEN = new Set(["queued", "unqueued", "session_started", "commands", "approval_resolved", "todos"]);

// Runs of tool events become one item; `key` is the seq of the item's first event.
export function group(evs: Ev[], first: number) {
  const items: { key: number; evs: Ev[]; tools: boolean }[] = [];
  evs.forEach((e, i) => {
    // A result joins its run even if a card landed in between (a spawn records one mid-call).
    const last = e.type === "tool_finished" ? items.findLast((it) => it.tools) : items.at(-1);
    if (TOOL.has(e.type) && last?.tools) last.evs.push(e);
    else if (!HIDDEN.has(e.type)) items.push({ key: first + i, evs: [e], tools: TOOL.has(e.type) });
  });
  return items;
}
