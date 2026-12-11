// Faden's own slash commands, as the message each sends; any other `/…` goes to the harness as text
// (Claude runs its own, like /compact).
export const COMMANDS: Record<string, string> = { stop: "interrupt", archive: "archive" };

export function slash(text: string, chat: string) {
  const name = text.trim().match(/^\/(\w+)$/)?.[1];
  return name && Object.hasOwn(COMMANDS, name) ? { type: COMMANDS[name], chat } : null;
}

// Names to suggest while the draft is just `/prefix`: faden's and the harness's, none once it is complete.
export function suggest(text: string, harness: string[] = [], max = 8) {
  const prefix = text.match(/^\/([\w:-]*)$/)?.[1];
  if (prefix === undefined) return [];
  const names = [...new Set([...Object.keys(COMMANDS), ...harness])].filter((n) => n.startsWith(prefix));
  return names.length === 1 && names[0] === prefix ? [] : names.slice(0, max);
}
