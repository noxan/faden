import { expect, test } from "bun:test";
import { PROTOCOL, parseSpec, parseSpecs, protocolProblem } from "./machine";

test("local spec", () => {
  expect(parseSpec("box:7777:tok")).toEqual({ name: "box", port: "7777", token: "tok", iroh: null });
});

test("iroh spec, relay already decoded by the hash parser", () => {
  const s = parseSpec("box:iroh:abc123:tok:https://relay.example.com:8443");
  expect(s).toEqual({ name: "box", port: "", token: "tok", iroh: { id: "abc123", relay: "https://relay.example.com:8443" } });
});

test("iroh spec, relay still encoded", () => {
  const s = parseSpec("box:iroh:abc:tok:https%3A%2F%2Frelay.example.com");
  expect(s.iroh?.relay).toBe("https://relay.example.com");
});

test("link survives URLSearchParams", () => {
  const relay = encodeURIComponent("https://relay.example.com:8443/");
  const d = new URLSearchParams(`d=a:7777:t1,b:iroh:id:t2:${relay}`).get("d")!;
  const [a, b] = parseSpecs(d);
  expect(a.iroh).toBeNull();
  expect(b.iroh).toEqual({ id: "id", relay: "https://relay.example.com:8443/" });
});

test("protocol gate", () => {
  expect(protocolProblem("m", PROTOCOL)).toBeNull();
  expect(protocolProblem("m", 0)).toBeNull();
  expect(protocolProblem("m", undefined)).toContain("predates");
  expect(protocolProblem("m", undefined, false)).toBeNull(); // a local daemon from before versions
  expect(protocolProblem("m", PROTOCOL + 1)).toContain("protocol");
});
