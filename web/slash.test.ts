import { expect, test } from "bun:test";
import { slash, suggest } from "./slash";

const labels = (text: string, cmds: Parameters<typeof suggest>[1] = []) => suggest(text, cmds).map((s) => s.label);
const cmd = (name: string, extra = {}) => ({ name, description: `${name} d`, ...extra });

test("faden's commands become their message, the rest stay text", () => {
  expect(slash(" /stop\n", "c")).toEqual({ type: "interrupt", chat: "c" });
  expect(slash("/archive", "c")).toEqual({ type: "archive", chat: "c" });
  expect(slash("/compact", "c")).toBeNull();
  expect(slash("/stop now", "c")).toBeNull();
  expect(slash("/toString", "c")).toBeNull();
});

test("command names: prefix matches first, then ones containing it, with hint and description", () => {
  expect(labels("/ar")).toEqual(["/archive"]);
  expect(labels("/", [cmd("compact"), cmd("stop")])).toEqual(["/stop", "/archive", "/compact"]);
  expect(labels("/c", [cmd("compact"), cmd("context")])).toEqual(["/compact", "/context", "/archive"]);
  expect(labels("/o", [cmd("model"), cmd("compact"), cmd("opus")])).toEqual(["/opus", "/stop", "/model", "/compact"]);
  expect(labels("/review-", [cmd("review-loop"), cmd("ponytail:ponytail")])).toEqual(["/review-loop"]);
  expect(suggest("/mo", [cmd("model", { hint: "<model>" })])).toEqual([
    { label: "/model", hint: "<model>", description: "model d", draft: "/model " },
  ]);
  expect(labels("/stop")).toEqual([]);
  expect(labels("hi /c", [cmd("compact")])).toEqual([]);
  expect(suggest("/", Array.from({ length: 20 }, (_, i) => cmd(`c${i}`)))).toHaveLength(8);
});

test("arguments: from args, or from a plain alternatives hint", () => {
  const model = cmd("model", { hint: "<model>", args: [{ value: "sonnet", description: "Sonnet 5.5" }, { value: "opus", description: "Opus" }] });
  const effort = cmd("effort", { hint: "<low|medium|high [on|off]>" });
  expect(suggest("/model ", [model])).toEqual([
    { label: "sonnet", description: "Sonnet 5.5", draft: "/model sonnet" },
    { label: "opus", description: "Opus", draft: "/model opus" },
  ]);
  expect(labels("/model op", [model])).toEqual(["opus"]);
  expect(labels("/model opus", [model])).toEqual([]);
  expect(labels("/effort h", [effort])).toEqual(["high"]);
  expect(labels("/effort ", [effort])).toEqual(["low", "medium", "high"]);
  expect(labels("/effort x y", [effort])).toEqual([]);
  expect(labels("/review ", [cmd("review", { hint: "[PR number, URL or branch]" })])).toEqual([]);
  expect(labels("/nope ", [model])).toEqual([]);
});
