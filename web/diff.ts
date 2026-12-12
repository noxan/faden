export type DiffStat = { added: number; removed: number };
export type DiffFile = { path: string; added: number; removed: number };
export type DiffView = { files: DiffFile[]; patch: string | null; truncated: boolean };

// "+12 −3"; an empty diff shows nothing.
export const statText = (d?: DiffStat) => (d && (d.added || d.removed) ? `+${d.added} −${d.removed}` : "");

// Colour class of one unified-diff line; the file headers aren't changes.
export function lineClass(line: string) {
  if (line.startsWith("+++") || line.startsWith("---")) return "";
  if (line.startsWith("+")) return "add";
  if (line.startsWith("-")) return "del";
  return line.startsWith("@@") ? "hunk" : "";
}
