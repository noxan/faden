import type { Ev } from "./store";

export const stateOf = (c: any) => (c.archived ? "archived" : !c.running ? "stopped" : c.busy ? "working" : "idle");

const firstLine = (t: string) => t.trim().split("\n")[0];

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
