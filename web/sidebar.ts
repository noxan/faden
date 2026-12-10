// The sidebar's shape: project → workspace → top-level chats, plus loose chats (outside any repo).
// The chat tree is built over the whole view first, so a sub-agent always shows under its
// parent chat, whatever workspace it works in; only a chat whose parent is in the other view
// (live vs archived) or gone is top-level.
export type Tree = { projects: any[]; workspaces: any[] };

// A mirror Conductor no longer lists (closed, archived or done there) leaves the sidebar too.
export const away = (c: any) => c.archived || (c.conductor && !c.running);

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
        // Live view: every workspace a human made, empty or not, to start chats in.
        .filter((x) => x.roots.length || (!archive && !x.w.parent_chat)),
    }))
    .filter((x) => x.workspaces.length);
  const shown = new Set(projects.flatMap((x) => x.workspaces.flatMap((w) => w.roots)));
  return { projects, loose: roots.filter((c) => !shown.has(c)), kids };
}
