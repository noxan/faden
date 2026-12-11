// Faden's own slash commands, as the message each sends; any other `/…` goes to the harness as text
// (Claude runs its own, like /compact).
export const COMMANDS: Record<string, string> = { stop: "interrupt", archive: "archive" };

export type Command = { name: string; description: string; hint?: string; args?: { value: string; description: string }[] };
// One row of the list: `draft` is what picking it leaves in the box.
export type Suggestion = { label: string; hint?: string; description: string; draft: string };

const OWN: Command[] = [
  { name: "stop", description: "Interrupt the running turn" },
  { name: "archive", description: "Archive this chat" },
];

export function slash(text: string, chat: string) {
  const name = text.trim().match(/^\/(\w+)$/)?.[1];
  return name && Object.hasOwn(COMMANDS, name) ? { type: COMMANDS[name], chat } : null;
}

// Prefix matches first, then the rest that contain it.
const match = <T>(items: T[], key: (t: T) => string, q: string) => [
  ...items.filter((i) => key(i).startsWith(q)),
  ...items.filter((i) => !key(i).startsWith(q) && key(i).includes(q)),
];

// A hint of plain alternatives, `<a|b|c>` or `<a|b|c [...]>`, names the values.
const alternatives = (hint = "") =>
  hint.match(/^<([\w.:-]+(?:\|[\w.:-]+)+)(?: \[[^\]]*\])?>$/)?.[1].split("|").map((value) => ({ value, description: "" })) ?? [];

// Rows to suggest while the draft is `/prefix` (commands) or `/name prefix` (the command's arguments);
// none once the draft equals the only row, so Enter sends.
export function suggest(text: string, harness: Command[] = [], max = 8): Suggestion[] {
  const cmds = [...OWN, ...harness.filter((c) => !Object.hasOwn(COMMANDS, c.name))];
  const name = text.match(/^\/([\w:-]*)$/)?.[1];
  let rows: Suggestion[];
  if (name !== undefined) {
    rows = match(cmds, (c) => c.name, name).map((c) => ({ label: `/${c.name}`, hint: c.hint, description: c.description, draft: `/${c.name}${c.args?.length || c.hint ? " " : ""}` })); // a space opens its arguments
  } else {
    const [, cmd, q] = text.match(/^\/([\w:-]+) (\S*)$/) ?? [];
    const c = cmds.find((c) => c.name === cmd);
    if (!c) return [];
    const args = c.args?.length ? c.args : alternatives(c.hint);
    rows = match(args, (a) => a.value, q).map((a) => ({ label: a.value, description: a.description, draft: `/${cmd} ${a.value}` }));
  }
  return rows.length === 1 && rows[0].draft === text ? [] : rows.slice(0, max);
}
