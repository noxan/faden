// The sidebar's shape: project → its workspaces' top-level chats, plus loose chats (outside
// any repo). Chats are what a human works on: workspaces and branches never show. The chat tree is built over the whole view first, so a sub-agent
// always shows under its parent chat, whatever workspace it works in; only a chat whose parent
// is outside the current view is top-level.
export type Tree = { repos?: any[]; projects: any[]; workspaces: any[] };

export const CHAT_STATUSES = {
  backlog: "Backlog",
  in_progress: "In progress",
  in_review: "In review",
  done: "Done",
  canceled: "Canceled",
} as const;
export type ChatStatus = keyof typeof CHAT_STATUSES;
export const effectiveStatus = (chat?: { status?: ChatStatus; status_override?: ChatStatus }) =>
  chat?.status_override ?? chat?.status;

// A mirror Conductor no longer lists (closed, archived or done there) leaves the sidebar too.
export const away = (c: any) => c.archived || (c.conductor && !c.running && !c.handoff);

// The neutral avatar of a project without an icon file.
export const letter = (name: string) => ([...name.trim()][0] ?? "?").toUpperCase();

// A project's avatar: its own icon, else its GitHub org's avatar, else its first letter.
export function avatar(own: string | null, github: string | undefined, name: string): { src: string } | { letter: string } {
  if (own) return { src: own };
  if (github) return { src: `${github.split("/").slice(0, 4).join("/")}.png?size=32` };
  return { letter: letter(name) };
}

// A workspace's "try on main" menu: a worktree tries; the tried one undoes, and so does main
// while it shows one (the daemon refreshes a try by itself when a turn ends).
// Each id is what `try` is sent with (main's id undoes).
export function tryActions(tree: Tree, w: any): { label: string; id: string }[] {
  const main = tree.workspaces.find((x) => x.project === w.project && !x.branch && x.name === "main");
  if (!main) return [];
  const tried = main.trial && (tree.workspaces.find((x) => x.id === main.trial.workspace)?.name ?? main.trial.workspace);
  const undo = { label: `Undo try of ${tried}`, id: main.id };
  if (w.id === main.id) return main.trial ? [undo] : [];
  if (!w.branch) return [];
  return [main.trial?.workspace === w.id ? undo : { label: "Try on main", id: w.id }];
}

// Whether workspace `id` is what its project's main checkout shows.
export const onMain = (tree: Tree, id: string) => tree.workspaces.some((m) => m.trial?.workspace === id);

export function sidebar(list: any[], tree: Tree, archive: boolean, status: ChatStatus | "all" = "all") {
  const view = list.filter((c) => !!away(c) === archive && (status === "all" || effectiveStatus(c) === status));
  const ids = new Set(view.map((c) => c.id));
  const roots = view.filter((c) => !c.parent || !ids.has(c.parent));
  const kids = (p: any) => view.filter((k) => k.parent === p.id);
  const projects = tree.projects
    .map((p) => ({
      p,
      workspaces: tree.workspaces
        .filter((w) => w.project === p.id)
        .map((w) => ({ w, roots: roots.filter((c) => c.workspace === w.id) }))
        .filter((x) => x.roots.length),
    }))
    // Keep empty projects in the unfiltered live view so chats can be started there.
    .filter((x) => x.workspaces.length || (!archive && status === "all"));
  const shown = new Set(projects.flatMap((x) => x.workspaces.flatMap((w) => w.roots)));
  // Disabled projects leave the list for their own folded group; their chats stay.
  const off = projects.filter((x) => x.p.disabled);
  return { projects: projects.filter((x) => !x.p.disabled), disabled: off, loose: roots.filter((c) => !shown.has(c)), kids };
}

// Next steps for an idle worktree chat, each sent to its agent as a message: merge or open a PR,
// or merge the PR it already has. `pr` is only looked up for chats in review.
// Merge and Open PR need work to ship: `diff` (lines changed vs the default branch) isn't empty.
// ponytail: an unknown diff still offers them; commits that net to zero lines count as nothing.
export function nextSteps(
  pr?: { result: string; number?: number; status?: string },
  diff?: { added: number; removed: number },
): { label: string; text: string }[] {
  if (pr?.result === "found") {
    if (pr.status === "merged" || pr.status === "closed") return [];
    return [{ label: `Merge PR #${pr.number}`, text: `Merge PR #${pr.number} once its checks pass, then delete its branch.` }];
  }
  if (diff && !diff.added && !diff.removed) return [];
  return [
    { label: "Merge", text: "Merge this branch: commit any remaining work atomically, rebase on the default branch, fast-forward it to your work and push (no PR)." },
    { label: "Open PR", text: "Open a PR: commit any remaining work atomically, push this branch and open a pull request against the default branch." },
  ];
}
