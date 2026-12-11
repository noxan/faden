// Faden's own slash commands, as the message each sends; any other `/…` goes to the harness as text
// (Claude runs its own, like /compact).
export const COMMANDS: Record<string, string> = { stop: "interrupt", archive: "archive" };

export function slash(text: string, chat: string) {
  const name = text.trim().match(/^\/(\w+)$/)?.[1];
  return name && Object.hasOwn(COMMANDS, name) ? { type: COMMANDS[name], chat } : null;
}
