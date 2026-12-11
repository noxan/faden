import { expect, test } from "bun:test";
import { sidebar, tryAction } from "./sidebar";

const tree = {
  projects: [{ id: "p", name: "faden" }, { id: "e", name: "empty" }],
  workspaces: [
    { id: "main", project: "p", name: "main" },
    { id: "spawned", project: "p", name: "x", parent_chat: "top" },
    { id: "feat", project: "p", name: "feat" },
    { id: "emain", project: "e", name: "main" },
  ],
};
const c = (id: string, workspace?: string, parent?: string, archived = false) => ({ id, workspace, parent, archived });
const list = [
  c("top", "main"),
  c("sub", "spawned", "top"),
  c("grand", "spawned", "sub"),
  c("done", "spawned", "top", true), // archived, parent live: top-level in the archived view
  c("human", "spawned"), // a human's chat in a spawned workspace
  c("loose"),
  c("dangling", "lost"),
];
const flat = (s: ReturnType<typeof sidebar>) => {
  const all: string[] = [];
  const walk = (x: any) => (all.push(x.id), s.kids(x).forEach(walk));
  s.projects.forEach((p) => p.workspaces.forEach((w) => w.roots.forEach(walk)));
  s.loose.forEach(walk);
  return all.sort();
};

test("every chat shows once, sub-agents under their parent", () => {
  const live = sidebar(list, tree, false);
  const archived = sidebar(list, tree, true);
  expect([...flat(live), ...flat(archived)].sort()).toEqual(list.map((c) => c.id).sort());
  const ws = live.projects[0].workspaces;
  expect(ws.map((x) => [x.w.id, x.roots.map((c) => c.id)])).toEqual([
    ["main", ["top"]],
    ["spawned", ["human"]],
    ["feat", []], // empty, but a human's: listed to start chats in
  ]);
  expect(live.kids({ id: "top" }).map((c) => c.id)).toEqual(["sub"]);
  expect(live.projects[1].workspaces.map((x) => x.w.id)).toEqual(["emain"]);
  expect(live.loose.map((c) => c.id)).toEqual(["loose", "dangling"]);
  expect(archived.projects.map((x) => [x.p.id, x.workspaces.map((w) => w.w.id)])).toEqual([["p", ["spawned"]]]);
});

test("try on main: worktrees try or refresh, the tried main undoes", () => {
  const t = (trial?: object) => ({
    projects: [{ id: "p", name: "faden" }],
    workspaces: [
      { id: "m", project: "p", name: "main", branch: null, trial },
      { id: "a", project: "p", name: "a", branch: "a" },
      { id: "b", project: "p", name: "b", branch: "b" },
    ],
  });
  const [m, a, b] = t().workspaces;
  expect(tryAction(t(), m)).toBeNull();
  expect(tryAction(t(), a)).toEqual({ label: "Try on main", id: "a" });
  const tried = t({ workspace: "a", back: "main", stash: null });
  expect(tryAction(tried, a)).toEqual({ label: "Refresh", id: "a" });
  expect(tryAction(tried, b)).toEqual({ label: "Try on main", id: "b" });
  expect(tryAction(tried, m)).toEqual({ label: "Undo", id: "m", tried: "a" });
});
