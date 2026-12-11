export type DaemonVersion = { version: string; behind: number | null };

export function versionStatus(up: boolean, version: DaemonVersion | null, outdated = false): string {
  if (!up) return "offline";
  if (outdated) return "outdated: rebuild and restart";
  if (version?.behind == null) return "unknown";
  if (version.behind === 0) return "latest";
  const commits = version.behind === 1 ? "commit" : "commits";
  return `${version.behind} ${commits} behind: rebuild and restart`;
}
