// The sidebar's shape: project → its workspaces' top-level chats, plus loose chats (outside
// any repo). Chats are what a human works on: a workspace shows as a header only when several
// top-level chats share it. The chat tree is built over the whole view first, so a sub-agent
// always shows under its parent chat, whatever workspace it works in; only a chat whose parent
// is in the other view (live vs archived) or gone is top-level.
export type Tree = { projects: any[]; workspaces: any[] };

// A mirror Conductor no longer lists (closed, archived or done there) leaves the sidebar too.
export const away = (c: any) => c.archived || (c.conductor && !c.running);

// A workspace's "try on main" action: a worktree tries (or, if tried already, refreshes); a main
// being tried undoes. Its id is what `try` is sent with; `tried` names what main shows.
export function tryAction(tree: Tree, w: any): { label: string; id: string; tried?: string } | null {
  const main = tree.workspaces.find((x) => x.project === w.project && !x.branch && x.name === "main");
  if (!main) return null;
  if (w.id === main.id) {
    const t = main.trial && tree.workspaces.find((x) => x.id === main.trial.workspace);
    return main.trial ? { label: "Undo", id: w.id, tried: t?.name ?? main.trial.workspace } : null;
  }
  return w.branch ? { label: main.trial?.workspace === w.id ? "Refresh" : "Try on main", id: w.id } : null;
}

export function sidebar(list: any[], tree: Tree, archive: boolean) {
  const view = list.filter((c) => !!away(c) === archive);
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
    // Live view: every project, empty or not, to start chats in.
    .filter((x) => x.workspaces.length || !archive);
  const shown = new Set(projects.flatMap((x) => x.workspaces.flatMap((w) => w.roots)));
  return { projects, loose: roots.filter((c) => !shown.has(c)), kids };
}
