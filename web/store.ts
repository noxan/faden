// Connection state lives outside React. Editing this file re-runs it: the old copy closes its
// sockets (dispose below), the new one reconnects and reopens the chat named in the URL.

import type { Tree } from "./sidebar";
import type { HarnessSwitch } from "./handoff";
import type { DaemonVersion } from "./version";
import type { DiffStat, DiffView } from "./diff";
import { TYPING_MS, type Me, type Present } from "./people";
import { isInvite, parseSpecs, protocolProblem, swapToken } from "./machine";
import { IrohWS } from "./iroh-ws";

export type Ev = { type: string; [k: string]: any };
type Chat = { first: number | null; evs: Ev[] };
type Win = { pct: number; resets_at: number | null } | null;
export type Usage = { harness: string; five_hour: Win; weekly: Win };
type PullRequestStatus = "open" | "draft" | "review_required" | "changes_requested" | "approved" | "merged" | "closed";
export type PullRequestLookup =
  | { result: "found"; number: number; url: string; status: PullRequestStatus }
  | { result: "missing" | "unavailable" };
export type Machine = {
  name: string; port: string; token: string;
  iroh: { id: string; relay: string } | null; // a remote daemon, reached over Iroh instead of localhost
  refused: string | null; // why this page will not talk to the daemon (protocol mismatch)
  ws: WebSocket | IrohWS | null; up: boolean; list: any[];
  usage: Usage[]; // latest rate-limit windows per harness
  version: DaemonVersion | null;
  outdated: boolean; // the daemon rejected a message type newer than its build
  harnessSwitches: HarnessSwitch[];
  pullRequests: Record<string, PullRequestLookup>;
  diffs: Record<string, DiffStat>; // chat id → lines changed
  icons: Record<string, { mime: string; data: string } | null>; // project id → icon; asked once
  tree: Tree; // repos' projects and workspaces, to group `list` by
  me: Me; // who this connection is; null = the owner
  owner: string; // the owner's name
  members: { name: string; role: string; scope: Record<string, string> }[]; // owner only
  online: Present[];
  invite: { chat_name: string; role: string } | null; // a guest's link: what it offers, until they sign in
  join: { user_code: string; verification_uri: string } | null; // the GitHub code to enter
  links: Record<string, string>; // chat id → share link just made (owner)
  typing: Record<string, Record<string, number>>; // chat → name → when last seen typing
  // chat id → { first: seq of evs[0], evs }; older pages load on demand
  chats: Record<string, Chat>;
};

type Preview = {
  machine: Machine;
  id: string;
  path: string;
  result?: { Ok: { name: string; data: string } } | { Err: string };
};

type DiffPanel = { machine: Machine; chat: string; id: string; file?: string; result?: { Ok: DiffView } | { Err: string } };

// One connection per machine's daemon; each daemon only knows its own chats.
const params = new URLSearchParams(location.hash.slice(1));
const spec = params.get("d") ?? `local:${params.get("port") ?? 7777}:${params.get("token")}`;
export const machines: Machine[] = parseSpecs(spec).map(({ name, port, token, iroh }) => {
  return { name, port, token, iroh, refused: null, ws: null, up: false, list: [], usage: [], pullRequests: {}, diffs: {}, icons: {}, version: null, outdated: false, harnessSwitches: [], tree: { projects: [], workspaces: [] }, chats: {}, me: null, owner: "", members: [], online: [], invite: null, join: null, links: {}, typing: {} };
});
export const PAGE = 100;

export const s = {
  current: null as { m: Machine; id: string } | null,
  notes: [] as { cls: string; text: string }[], // error lines, dropped when another chat opens
  settings: false, // the settings page shows in place of the chat; opening a chat leaves it
  preview: null as Preview | null,
  diff: null as DiffPanel | null, // the diff panel of one chat
};
export function showSettings() {
  closePreview();
  s.settings = true;
  bump();
}
export const isOpen = (m: Machine, id: string) => s.current?.m === m && s.current.id === id;

// Tiny external store for useSyncExternalStore: every change bumps the version.
let version = 0;
const listeners = new Set<() => void>();
export const subscribe = (f: () => void) => (listeners.add(f), () => listeners.delete(f));
export const getVersion = () => version;
function bump() {
  version++;
  listeners.forEach((f) => f());
}

function line(cls: string, text: string) {
  s.notes.push({ cls, text });
  bump();
}

export function send(m: Machine, msg: object) {
  if (m.ws?.readyState !== WebSocket.OPEN) return line("error", `${m.name} is offline`);
  m.ws.send(JSON.stringify(msg));
}

let previewTimer: ReturnType<typeof setTimeout> | undefined;
export function closePreview() {
  clearTimeout(previewTimer);
  if (s.preview) {
    s.preview = null;
    bump();
  }
}

function finishPreview(preview: Preview, result: NonNullable<Preview["result"]>) {
  clearTimeout(previewTimer);
  preview.result = result;
  bump();
}

export function previewFile(path: string) {
  if (!s.current) return;
  const { m, id: chat } = s.current;
  clearTimeout(previewTimer);
  const preview: Preview = { machine: m, id: crypto.randomUUID(), path };
  s.preview = preview;
  if (m.ws?.readyState !== WebSocket.OPEN) return finishPreview(preview, { Err: `${m.name} is offline` });
  previewTimer = setTimeout(() => finishPreview(preview, { Err: "The daemon did not return a file" }), 30_000);
  send(m, { type: "read_file", chat, id: preview.id, path });
  bump();
}

// Ask for a chat's changed files, and `file`'s diff. The daemon also refreshes the sidebar's counts.
export function showDiff(m: Machine, chat: string, file?: string) {
  s.diff = { machine: m, chat, id: crypto.randomUUID(), file };
  send(m, { type: "diff", chat, id: s.diff.id, file });
  bump();
}
// A project's icon as a data URL; null = none (or not answered yet). Asks the daemon once.
export function projectIcon(m: Machine, project: string): string | null {
  const icon = m.icons[project];
  if (icon === undefined && m.up) {
    m.icons[project] = null;
    send(m, { type: "project_icon", project });
  }
  return icon ? `data:${icon.mime};base64,${icon.data}` : null;
}

export function closeDiff() {
  s.diff = null;
  bump();
}

// Messages sent while their machine is offline; they go out when it reconnects.
// Kept in localStorage so a reload doesn't lose them.
// `held`: being edited, so it stays even if the machine comes back meanwhile.
export const outbox: { machine: string; msg: any; held?: boolean }[] = JSON.parse(localStorage.getItem("faden.outbox") ?? "[]");
function saveOutbox() {
  try {
    localStorage.setItem("faden.outbox", JSON.stringify(outbox));
  } catch {} // over quota (big files): they still wait in memory
  bump();
}

export function post(m: Machine, msg: any) {
  if (m.ws?.readyState === WebSocket.OPEN) return send(m, msg);
  outbox.push({ machine: m.name, msg });
  saveOutbox();
}

function flush(m: Machine) {
  if (m.ws?.readyState !== WebSocket.OPEN) return;
  const go = (o: (typeof outbox)[number]) => o.machine === m.name && !o.held;
  outbox.filter(go).forEach((o) => send(m, o.msg));
  outbox.splice(0, outbox.length, ...outbox.filter((o) => !go(o)));
  saveOutbox();
}

// Edit or delete a message still in the outbox; `text` undefined = delete.
export function editOutbox(id: string, change: { held: boolean; text?: string } | null) {
  const o = outbox.find((o) => o.msg.id === id);
  if (!o) return;
  if (!change) outbox.splice(outbox.indexOf(o), 1);
  else Object.assign(o, { held: change.held, msg: { ...o.msg, text: change.text ?? o.msg.text } });
  saveOutbox();
  const m = machines.find((m) => m.name === o.machine);
  if (m && !o.held) flush(m); // released while online: send it now
}

// Start an archived or stopped chat again; its entry is new on the daemon, so subscribe afresh.
export function restore(m: Machine, id: string) {
  send(m, { type: "unarchive", chat: id });
  delete m.chats[id];
  open(m, id);
}

export function open(m: Machine, id: string) {
  closePreview();
  s.current = { m, id };
  s.notes = [];
  s.settings = false;
  // The open chat goes in the URL so a reload comes back to it.
  params.set("chat", `${m.name}/${id}`);
  history.replaceState(null, "", `#${params}`);
  if (!m.chats[id]) {
    m.chats[id] = { first: null, evs: [] };
    send(m, { type: "subscribe", chat: id, after_seq: null, tail: PAGE }); // latest page, then live
  }
  bump();
}

let alive = true;
// Reconnect forever: a restarted daemon brings its chats back under the same ids.
function connect(m: Machine) {
  // The token rides as a subprotocol, not in the URL, which proxies and history keep.
  // Remote machines go over Iroh, whose wasm loads only now; local ones stay on plain WebSocket.
  m.ws = m.iroh
    ? new IrohWS(m.iroh.id, m.iroh.relay, ["faden", m.token])
    : new WebSocket(`ws://127.0.0.1:${m.port}/`, ["faden", m.token]);
  m.ws.onopen = () => {
    m.up = true;
    m.outdated = false; // maybe a new build
    m.chats = {}; // a new daemon numbers events anew
    if (isInvite(m.token)) return bump(); // a guest may only sign in
    send(m, { type: "list" });
    flush(m);
    const [name, id] = (params.get("chat") ?? "").split("/");
    if (s.current?.m === m) open(m, s.current.id);
    else if (!s.current && name === m.name && id) open(m, id);
    bump();
  };
  m.ws.onclose = () => {
    m.up = false;
    if (s.preview?.machine === m && !s.preview.result) finishPreview(s.preview, { Err: `${m.name} went offline` });
    bump();
    if (alive && !m.refused) setTimeout(() => alive && connect(m), 1000);
  };
  m.ws.onmessage = ({ data }: { data: any }) => onMessage(m, JSON.parse(data));
}
machines.forEach(connect);
import.meta.hot.dispose(() => {
  alive = false;
  clearTimeout(previewTimer);
  machines.forEach((m) => m.ws?.close());
});

function onMessage(m: Machine, msg: any) {
  if (msg.type === "file_preview") {
    if (s.preview?.machine === m && s.preview.id === msg.id && !s.preview.result) finishPreview(s.preview, msg.result);
    return;
  }
  if (msg.type === "diff") {
    if (s.diff && s.diff.id === msg.id) s.diff.result = msg.result;
    bump();
    return;
  }
  if (msg.type === "project_icon") {
    m.icons[msg.project] = msg.icon;
    bump();
    return;
  }
  if (msg.type === "invite") {
    const problem = protocolProblem(m.name, msg.protocol, !!m.iroh);
    if (problem) (m.refused = problem), line("error", problem), m.ws?.close();
    else m.invite = { chat_name: msg.chat_name, role: msg.role };
  }
  if (msg.type === "join_code") m.join = { user_code: msg.user_code, verification_uri: msg.verification_uri };
  if (msg.type === "joined") {
    // Trade the invite secret in the URL for the member token, and reconnect as the member.
    const secret = m.token;
    m.token = msg.token;
    m.invite = m.join = null;
    params.set("d", swapToken(params.get("d") ?? "", secret, msg.token));
    history.replaceState(null, "", `#${params}`);
    m.ws?.close(); // reconnects with the new token
  }
  if (msg.type === "invite_created") m.links[msg.chat] = msg.link;
  if (msg.type === "error" && m.invite) {
    m.join = null; // sign in again
    if (/expired or was revoked/.test(msg.message)) m.refused = msg.message;
  }
  if (msg.type === "chats") {
    const problem = protocolProblem(m.name, msg.protocol, !!m.iroh);
    if (problem) {
      m.refused = problem;
      line("error", problem);
      m.ws?.close();
      return;
    }
    m.list = msg.chats;
    m.usage = msg.usage ?? [];
    m.version = msg.version ?? null;
    m.harnessSwitches = msg.harness_switches ?? [];
    m.pullRequests = msg.pull_requests ?? {};
    m.diffs = msg.diffs ?? {};
    m.tree = { repos: msg.repos ?? [], projects: msg.projects ?? [], workspaces: msg.workspaces ?? [] };
    m.me = msg.me ?? null;
    m.owner = msg.owner ?? "";
    m.members = msg.members ?? [];
    m.online = msg.online ?? [];
  }
  if (msg.type === "typing") {
    (m.typing[msg.chat] ??= {})[msg.name] = Date.now();
    setTimeout(bump, TYPING_MS + 100); // let the line expire
  }
  if (msg.type === "member_added") prompt(`Link for ${msg.name} (shown once):`, msg.link ?? `${location.origin}/#d=${msg.name.replace(/ /g, "-")}:${m.port}:${msg.token}`);
  if (msg.type === "created") {
    send(m, { type: "list" });
    open(m, msg.chat.id);
    document.querySelector<HTMLTextAreaElement>("#message")?.focus(); // autoFocus only fires on mount
  }
  // The daemon refuses to archive a chat whose worktree holds work; the user may force it.
  const left = msg.type === "error" && /^archive (\S+): leaves (.*)$/.exec(msg.message);
  if (left && confirm(`Archive ${left[1]} anyway? Its worktree leaves ${left[2]}.`)) {
    send(m, { type: "archive", chat: left[1], force: true });
  } else if (msg.type === "error" && /unknown variant/.test(msg.message)) {
    if (!m.outdated) line("error", `${m.name}: daemon is outdated (${msg.message.split(", expected")[0]}): rebuild and restart`);
    m.outdated = true;
  } else if (msg.type === "error") line("error", `${m.name}: ${msg.message}`);
  const c = m.chats[msg.chat];
  if (msg.type === "event" && c) {
    c.first ??= msg.seq;
    if (msg.seq !== c.first! + c.evs.length) return; // duplicate
    c.evs.push(msg.event);
  }
  if (msg.type === "history" && c) {
    c.evs = msg.events.concat(c.evs);
    c.first = msg.first_seq;
  }
  bump();
}

// Tell the others we're typing, at most every 2 s.
let typedAt = 0;
export function typing(m: Machine, chat: string) {
  if (m.me?.role === "watch" || Date.now() - typedAt < 2000) return;
  typedAt = Date.now();
  send(m, { type: "typing", chat });
}
