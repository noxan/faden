// Who else is here: pure, so it is easy to test.

export type Role = "watch" | "drive";
export type Present = { name: string; role: Role | null }; // role null = the owner
export type Me = { name: string; role: Role } | null; // null = the owner

export const TYPING_MS = 3000;

// "Bob (drive), rick (owner) · Bob is typing…", leaving out `me`; "" when alone.
export function presence(online: Present[], typing: Record<string, number>, me: string, now: number): string {
  const others = online.filter((p) => p.name !== me);
  const typers = Object.entries(typing)
    .filter(([name, at]) => name !== me && now - at < TYPING_MS)
    .map(([name]) => name);
  const here = others.map((p) => `${p.name} (${p.role ?? "owner"})`).join(", ");
  const typed = typers.length ? `${typers.join(", ")} ${typers.length > 1 ? "are" : "is"} typing…` : "";
  return [here && `Here: ${here}`, typed].filter(Boolean).join(" · ");
}

// May this connection edit or drop a queued message? The daemon checks again.
export const mayTouch = (me: Me, by: string | undefined) => me === null || me.name === by;

type Tree = { projects: { id: string; name: string }[]; workspaces: { id: string; project: string; name: string; branch: string | null }[] };
export type ShareScope = { kind: "project" | "workspace"; id: string; label: string };

// What a member can be shared on: each project, then its worktrees (main is the project itself).
export function shareScopes(tree: Tree): ShareScope[] {
  return tree.projects.flatMap((p) => [
    { kind: "project" as const, id: p.id, label: p.name },
    ...tree.workspaces
      .filter((w) => w.project === p.id && w.branch)
      .map((w) => ({ kind: "workspace" as const, id: w.id, label: `${p.name} / ${w.name}` })),
  ]);
}

// "Join Fix login on rick as watch" on a guest's page.
export const inviteTitle = (chat: string, machine: string, role: string) => `Join ${chat} on ${machine} as ${role}`;

// The verification page to open: GitHub's, whatever the daemon sent.
export const githubUri = (uri: string) => (uri.startsWith("https://github.com/") ? uri : "https://github.com/login/device");

// "vera" or "vera / riga" for a member's scope, "chat Fix login" for a chat share; the bare id if it's gone.
export function scopeLabel(tree: Tree, scope: Record<string, string>, chats: { id: string; name?: string }[] = []): string {
  const [kind, id] = Object.entries(scope)[0] ?? ["", ""];
  if (kind === "chat") return `chat ${chats.find((c) => c.id === id)?.name || id}`;
  return shareScopes(tree).find((x) => x.kind === kind && x.id === id)?.label ?? `${kind} ${id}`;
}
