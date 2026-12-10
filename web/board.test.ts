import { expect, test } from "bun:test";
import { board } from "./board";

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
