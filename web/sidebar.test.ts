import { expect, test } from "bun:test";
import { avatar, letter, nextSteps, onMain, sidebar, tryActions } from "./sidebar";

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
  expect(live.projects.map((x) => [x.p.id, x.workspaces.map((w) => [w.w.id, w.roots.map((c) => c.id)])])).toEqual([
    ["p", [["main", ["top"]], ["spawned", ["human"]]]], // feat: no chats, not shown
    ["e", []], // empty: listed to start chats in
  ]);
  expect(live.kids({ id: "top" }).map((c) => c.id)).toEqual(["sub"]);
  expect(live.loose.map((c) => c.id)).toEqual(["loose", "dangling"]);
  expect(archived.projects.map((x) => [x.p.id, x.workspaces.map((w) => w.w.id)])).toEqual([["p", ["spawned"]]]);
});

test("status filters sessions independently of archiving and keeps matching descendants", () => {
  const chats = [
    { ...c("top", "main"), status: "in_progress" },
    { ...c("sub", "spawned", "top"), status: "done", status_override: "in_review" },
    { ...c("closed", "spawned", "sub", true), status: "in_review" },
    { ...c("finished"), status: "done" },
  ];
  expect(flat(sidebar(chats, tree, false, "in_review"))).toEqual(["sub"]);
  expect(flat(sidebar(chats, tree, true, "in_review"))).toEqual(["closed"]);
  expect(flat(sidebar(chats, tree, false, "done"))).toEqual(["finished"]);
  expect(sidebar(chats, tree, false, "canceled").projects).toEqual([]);
});

test("try on main: worktrees try; the tried one and main undo", () => {
  const t = (trial?: object) => ({
    projects: [{ id: "p", name: "faden" }],
    workspaces: [
      { id: "m", project: "p", name: "main", branch: null, trial },
      { id: "a", project: "p", name: "a", branch: "a" },
      { id: "b", project: "p", name: "b", branch: "b" },
    ],
  });
  const [m, a, b] = t().workspaces;
  expect(tryActions(t(), m)).toEqual([]);
  expect(tryActions(t(), a)).toEqual([{ label: "Try on main", id: "a" }]);
  expect(onMain(t(), "a")).toBe(false);
  const tried = t({ workspace: "a", back: "main", stash: null });
  const undo = { label: "Undo try of a", id: "m" };
  expect(tryActions(tried, a)).toEqual([undo]);
  expect(tryActions(tried, b)).toEqual([{ label: "Try on main", id: "b" }]);
  expect(tryActions(tried, m)).toEqual([undo]);
  expect([onMain(tried, "a"), onMain(tried, "b")]).toEqual([true, false]);
});

test("next steps: merge or open a PR, merge an open PR, nothing once it's merged", () => {
  expect(nextSteps().map((s) => s.label)).toEqual(["Merge", "Open PR"]);
  expect(nextSteps({ result: "missing" }).map((s) => s.label)).toEqual(["Merge", "Open PR"]);
  expect(nextSteps({ result: "found", number: 7, status: "approved" }).map((s) => s.label)).toEqual(["Merge PR #7"]);
  expect(nextSteps({ result: "found", number: 7, status: "merged" })).toEqual([]);
  // Nothing on the branch: nothing to merge or open; an open PR still shows.
  expect(nextSteps({ result: "missing" }, { added: 0, removed: 0 })).toEqual([]);
  expect(nextSteps({ result: "missing" }, { added: 3, removed: 0 }).map((s) => s.label)).toEqual(["Merge", "Open PR"]);
  expect(nextSteps({ result: "found", number: 7, status: "open" }, { added: 0, removed: 0 }).map((s) => s.label)).toEqual(["Merge PR #7"]);
});

test("disabled projects leave the live list but keep their chats", () => {
  const t = { ...tree, projects: [{ ...tree.projects[0], disabled: true }, tree.projects[1]] };
  const s = sidebar(list, t, false);
  expect(s.projects.map((x) => x.p.id)).toEqual(["e"]);
  expect(s.disabled.map((x) => x.p.id)).toEqual(["p"]);
  expect(s.disabled[0].workspaces.flatMap((w) => w.roots).map((c) => c.id)).toContain("top");
});

test("letter avatar", () => {
  expect(letter(" faden")).toBe("F");
  expect(letter("")).toBe("?");
});

test("avatar: own icon, then org avatar, then letter", () => {
  expect(avatar("data:x", "https://github.com/o/r", "app")).toEqual({ src: "data:x" });
  expect(avatar(null, "https://github.com/o/r", "app")).toEqual({ src: "https://github.com/o.png?size=32" });
  expect(avatar(null, undefined, "app")).toEqual({ letter: "A" });
});
