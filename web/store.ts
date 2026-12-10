// Connection state lives outside React. Editing this file re-runs it: the old copy closes its
// sockets (dispose below), the new one reconnects and reopens the chat named in the URL.

export type Ev = { type: string; [k: string]: any };
type Chat = { first: number | null; evs: Ev[] };
export type Machine = {
  name: string; port: string; token: string;
  ws: WebSocket | null; up: boolean; list: any[];
  // chat id → { first: seq of evs[0], evs }; older pages load on demand
  chats: Record<string, Chat>;
};

// One connection per machine's daemon; each daemon only knows its own chats.
const params = new URLSearchParams(location.hash.slice(1));
const spec = params.get("d") ?? `local:${params.get("port") ?? 7777}:${params.get("token")}`;
export const machines: Machine[] = spec.split(",").map((entry) => {
  const [name, port, token] = entry.split(":");
  return { name, port, token, ws: null, up: false, list: [], chats: {} };
});
export const PAGE = 100;

export const s = {
  current: null as { m: Machine; id: string } | null,
  notes: [] as { cls: string; text: string }[], // error lines, dropped when another chat opens
  keepFromBottom: null as number | null, // set when older events are prepended
};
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

export function open(m: Machine, id: string) {
  s.current = { m, id };
  s.notes = [];
  // The open chat goes in the URL so a reload comes back to it.
  params.set("chat", `${m.name}/${id}`);
  history.replaceState(null, "", `#${params}`);
  if (!m.chats[id]) {
    m.chats[id] = { first: null, evs: [] };
    send(m, { type: "subscribe", chat: id, after_seq: null, tail: PAGE }); // latest page, then live
  }
  bump();
}

// The open chat was removed (from here, the CLI or another page).
function close() {
  delete s.current!.m.chats[s.current!.id];
  s.current = null;
  s.notes = [];
  params.delete("chat");
  history.replaceState(null, "", `#${params}`);
}

let alive = true;
// Reconnect forever: a restarted daemon brings its chats back under the same ids.
function connect(m: Machine) {
  m.ws = new WebSocket(`ws://127.0.0.1:${m.port}/?token=${m.token}`);
  m.ws.onopen = () => {
    m.up = true;
    m.chats = {}; // a new daemon numbers events anew
    send(m, { type: "list" });
    const [name, id] = (params.get("chat") ?? "").split("/");
    if (s.current?.m === m) open(m, s.current.id);
    else if (!s.current && name === m.name && id) open(m, id);
    bump();
  };
  m.ws.onclose = () => {
    m.up = false;
    bump();
    if (alive) setTimeout(() => alive && connect(m), 1000);
  };
  m.ws.onmessage = ({ data }) => onMessage(m, JSON.parse(data));
}
machines.forEach(connect);
import.meta.hot.dispose(() => {
  alive = false;
  machines.forEach((m) => m.ws?.close());
});

function onMessage(m: Machine, msg: any) {
  if (msg.type === "chats") {
    // Only a chat that was listed before: a just-created one may not be listed yet.
    const has = (list: any[]) => s.current?.m === m && list.some((c) => c.id === s.current!.id);
    if (has(m.list) && !has(msg.chats)) close();
    m.list = msg.chats;
  }
  if (msg.type === "created") {
    send(m, { type: "list" });
    open(m, msg.chat.id);
  }
  if (msg.type === "error") line("error", `${m.name}: ${msg.message}`);
  const c = m.chats[msg.chat];
  if (msg.type === "event" && c) {
    c.first ??= msg.seq;
    if (msg.seq !== c.first! + c.evs.length) return; // duplicate
    c.evs.push(msg.event);
  }
  if (msg.type === "history" && c) {
    c.evs = msg.events.concat(c.evs);
    c.first = msg.first_seq;
    if (isOpen(m, msg.chat)) {
      const log = document.getElementById("log")!;
      s.keepFromBottom = log.scrollHeight - log.scrollTop;
    }
  }
  bump();
}
