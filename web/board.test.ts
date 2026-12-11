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
    { title: "a", status: "running" as const, agents: ["fix"] },
    { title: "b", status: "done" as const, agents: ["3"] },
    { title: "c", status: "open" as const, agents: ["nobody"] },
    { title: "d", status: "done" as const, agents: ["spike"] },
    { title: "e", status: "open" as const },
  ];
  const { items, others } = todoRows(todos, board([], list, "p"), list);
  expect(items.map((t) => t.who.map((a) => a.sub?.id))).toEqual([["2"], ["3"], [undefined], ["5"], []]);
  expect(items[2].who[0].name).toBe("nobody");
  expect(others.map((r) => r.id)).toEqual(["4", "1"]);
});

test("a todo with several agents links each, and needs you if any does", () => {
  const list = [
    { id: "t", name: "transport-choice", parent: "p" },
    { id: "i", name: "iroh-browser-spike", parent: "p" },
    { id: "x", name: "other", parent: "p" },
  ];
  const evs = [{ type: "agent_note", from: "i", text: "pick one", attention: true }];
  const todos = [{ title: "WP5 transport", status: "running" as const, agents: ["transport-choice", "iroh-browser-spike"] }];
  const { items, others } = todoRows(todos, board(evs, list, "p"), list);
  expect(items[0].who.map((a) => a.sub?.id)).toEqual(["t", "i"]);
  expect(items[0].needs?.id).toBe("i");
  expect(others.map((r) => r.id)).toEqual(["x"]);
  expect(todoOf(list[1], [{ id: "p", todos }, ...list])?.title).toBe("WP5 transport");
});

test("a task's active agent shows first", () => {
  const list = [
    { id: "t", name: "transport-choice", parent: "p", archived: true },
    { id: "i", name: "iroh-browser-spike", parent: "p", running: true },
  ];
  const todos = [{ title: "WP5 transport", status: "running" as const, agents: ["transport-choice", "iroh-browser-spike"] }];
  const { items } = todoRows(todos, board([], list, "p"), list);
  expect(items[0].who.map((a) => a.name)).toEqual(["iroh-browser-spike", "transport-choice"]);
});

test("a status click cycles through all four", () => {
  expect([nextStatus("open"), nextStatus("running"), nextStatus("waiting"), nextStatus("done")]).toEqual(["running", "waiting", "done", "open"]);
});

test("a sub-agent finds its parent's todo", () => {
  const list = [
    { id: "p", todos: [{ title: "a", status: "running", agents: ["fix"] }] },
    { id: "2", name: "fix", parent: "p" },
    { id: "3", name: "docs", parent: "p" },
  ];
  expect(todoOf(list[1], list)?.title).toBe("a");
  expect(todoOf(list[2], list)).toBeUndefined();
  expect(todoOf(list[0], list)).toBeUndefined();
});
