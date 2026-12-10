import type { Ev } from "./store";

export const stateOf = (c: any) => (c.archived ? "archived" : !c.running ? "stopped" : c.waiting ? "waiting" : c.busy ? "working" : "idle");

// A chat's name as the sidebar shows it: spawned sub-agents are named by their worktree folder.
const label = (c: any) => c?.name || c?.cwd?.split("/").pop();

const firstLine = (t: string) => t.trim().split("\n")[0];

export type Todo = { title: string; status: "open" | "running" | "waiting" | "done"; agent?: string; note?: string };

// A click on a todo's status moves it on: open → running → waiting → done → open.
const ORDER: Todo["status"][] = ["open", "running", "waiting", "done"];
export const nextStatus = (s: Todo["status"]) => ORDER[(ORDER.indexOf(s) + 1) % ORDER.length];

// The chat's todo list, each item linked to its sub-agent row when `agent` names one (by id, or
// by name, preferring a live one: rows list archived last). `others` are the rows no item names.
export function todoRows(todos: Todo[], rows: ReturnType<typeof board>, list: any[]) {
  const items = todos.map((t) => ({
    ...t,
    sub: rows.find((r) => r.id === t.agent) ?? rows.find((r) => label(list.find((c) => c.id === r.id)) === t.agent),
  }));
  return { items, others: rows.filter((r) => !items.some((t) => t.sub === r)) };
}

// One row per direct sub-agent of `parent`, from the chat list and the parent's events.
// ponytail: only the loaded events; an older task or report is left unset rather than paged in.
export function board(evs: Ev[], list: any[], parent: string) {
  const tasks = new Map<string, string>();
  const reports = new Map<string, Ev>();
  for (const e of evs) {
    if (e.type === "subagent_started") tasks.set(e.chat, firstLine(e.task));
    if ((e.type === "user" || e.type === "agent_note") && e.from) reports.set(e.from, e);
  }
  return list
    .filter((c) => c.parent === parent)
    .sort((a, b) => Number(!!a.archived) - Number(!!b.archived))
    .map((c) => {
      const r = reports.get(c.id);
      return {
        id: c.id as string,
        state: stateOf(c),
        task: tasks.get(c.id),
        report: r && firstLine(r.text),
        attention: !!r?.attention,
      };
    });
}
