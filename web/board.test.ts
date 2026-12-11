import { expect, test } from "bun:test";
import { board, nextStatus, todoOf, todoRows } from "./board";

test("rows: direct sub-agents, archived last, latest report wins, unknowns unset", () => {
  const list = [
    { id: "old", parent: "p", archived: true },
    { id: "a", parent: "p", running: true, busy: true },
    { id: "b", parent: "p", running: false },
    { id: "grandchild", parent: "a" },
  ];
  const evs = [
    { type: "subagent_started", chat: "a", task: "\nfix it\nmore" },
    { type: "agent_note", from: "a", text: "stuck", attention: true },
    { type: "user", from: "a", text: "done\ndetails" },
    { type: "queued", from: "b", text: "not started yet" },
    { type: "user", text: "from the human" },
  ];
  expect(board(evs, list, "p")).toEqual([
    { id: "a", state: "working", task: "fix it", report: "done", attention: false },
    { id: "b", state: "stopped", task: undefined, report: undefined, attention: false },
    { id: "old", state: "archived", task: undefined, report: undefined, attention: false },
  ]);
  expect(board(evs.slice(0, 2), list, "p")[0]).toMatchObject({ report: "stuck", attention: true });
});

test("todos link sub-agents by id or name; the rest stay listed", () => {
  const list = [
    { id: "1", name: "fix", parent: "p", archived: true },
    { id: "2", name: "fix", parent: "p" },
    { id: "3", name: "docs", parent: "p" },
    { id: "4", name: "idle", parent: "p" },
    { id: "5", name: "", cwd: "/w/spike", parent: "p" },
  ];
  const todos = [
    { title: "a", status: "running" as const, agent: "fix" },
    { title: "b", status: "done" as const, agent: "3" },
    { title: "c", status: "open" as const, agent: "nobody" },
    { title: "d", status: "done" as const, agent: "spike" },
  ];
  const { items, others } = todoRows(todos, board([], list, "p"), list);
  expect(items.map((t) => t.sub?.id)).toEqual(["2", "3", undefined, "5"]);
  expect(others.map((r) => r.id)).toEqual(["4", "1"]);
});

test("a status click cycles through all four", () => {
  expect([nextStatus("open"), nextStatus("running"), nextStatus("waiting"), nextStatus("done")]).toEqual(["running", "waiting", "done", "open"]);
});

test("a sub-agent finds its parent's todo", () => {
  const list = [
    { id: "p", todos: [{ title: "a", status: "running", agent: "fix" }] },
    { id: "2", name: "fix", parent: "p" },
    { id: "3", name: "docs", parent: "p" },
  ];
  expect(todoOf(list[1], list)?.title).toBe("a");
  expect(todoOf(list[2], list)).toBeUndefined();
  expect(todoOf(list[0], list)).toBeUndefined();
});
