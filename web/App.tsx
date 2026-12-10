import { FormEvent, Fragment, memo, useEffect, useLayoutEffect, useReducer, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { marked } from "marked";
import DOMPurify from "dompurify";

type Ev = { type: string; [k: string]: any };
type Chat = { first: number | null; evs: Ev[] };
type Machine = {
  name: string; port: string; token: string;
  ws: WebSocket | null; up: boolean; list: any[];
  // chat id → { first: seq of evs[0], evs }; older pages load on demand
  chats: Record<string, Chat>;
};

// One connection per machine's daemon; each daemon only knows its own chats.
const params = new URLSearchParams(location.hash.slice(1));
const spec = params.get("d") ?? `local:${params.get("port") ?? 7777}:${params.get("token")}`;
const machines: Machine[] = spec.split(",").map((entry) => {
  const [name, port, token] = entry.split(":");
  return { name, port, token, ws: null, up: false, list: [], chats: {} };
});
const PAGE = 100;

// Connection state is mutable and lives outside React; `bump` rerenders after each change.
let bump = () => {};
let current: { m: Machine; id: string } | null = null;
let notes: { cls: string; text: string }[] = []; // error lines, dropped when the log is redrawn
let keepFromBottom: number | null = null; // set when older events are prepended
const isOpen = (m: Machine, id: string) => current?.m === m && current.id === id;

function line(cls: string, text: string) {
  notes.push({ cls, text });
  bump();
}

function send(m: Machine, msg: object) {
  if (m.ws?.readyState !== WebSocket.OPEN) return line("error", `${m.name} is offline`);
  m.ws.send(JSON.stringify(msg));
}

function open(m: Machine, id: string) {
  current = { m, id };
  notes = [];
  if (!m.chats[id]) {
    m.chats[id] = { first: null, evs: [] };
    send(m, { type: "subscribe", chat: id, after_seq: null, tail: PAGE }); // latest page, then live
  }
  bump();
}

// Reconnect forever: a restarted daemon brings its chats back under the same ids.
function connect(m: Machine, alive: () => boolean) {
  m.ws = new WebSocket(`ws://127.0.0.1:${m.port}/?token=${m.token}`);
  m.ws.onopen = () => {
    m.up = true;
    m.chats = {}; // a new daemon numbers events anew
    send(m, { type: "list" });
    if (current?.m === m) open(m, current.id);
    bump();
  };
  m.ws.onclose = () => {
    m.up = false;
    bump();
    if (alive()) setTimeout(() => alive() && connect(m, alive), 1000);
  };
  m.ws.onmessage = ({ data }) => onMessage(m, JSON.parse(data));
}

function onMessage(m: Machine, msg: any) {
  if (msg.type === "chats") m.list = msg.chats;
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
      keepFromBottom = log.scrollHeight - log.scrollTop;
      notes = [];
    }
  }
  bump();
}

// Sidebar: each machine, then its chats as a tree (each chat under the chat that spawned it).
function Nav() {
  return (
    <div id="chats">
      {machines.map((m) => {
        const ids = new Set(m.list.map((c) => c.id));
        const row = (c: any, depth: number): React.ReactNode => (
          <Fragment key={c.id}>
            <div
              className={isOpen(m, c.id) ? "on" : undefined}
              style={{ paddingLeft: `${16 + depth * 16}px` }}
              onClick={() => open(m, c.id)}
            >
              {`${depth ? "└ " : ""}${c.harness} · ${c.cwd.split("/").pop()} · ${c.id}${c.running ? "" : " (stopped)"}`}
            </div>
            {m.list.filter((k) => k.parent === c.id).map((k) => row(k, depth + 1))}
          </Fragment>
        );
        return (
          <Fragment key={m.name}>
            <div className="machine">{m.up ? m.name : `${m.name} (offline)`}</div>
            {m.list.filter((c) => !c.parent || !ids.has(c.parent)).map((c) => row(c, 0))}
          </Fragment>
        );
      })}
    </div>
  );
}

// memo: events never change, so markdown is parsed and sanitized once per event, not per rerender.
const Event = memo(function Event({ e }: { e: Ev }) {
  switch (e.type) {
    case "user": return <div className="user">{e.text}</div>;
    // Agent output is untrusted: markdown only through DOMPurify, everything else as plain text.
    case "text":
      return <div className="md" dangerouslySetInnerHTML={{ __html: DOMPurify.sanitize(marked.parse(e.text) as string) }} />;
    case "tool_started": return <div className="tool">{`▸ ${e.name} ${JSON.stringify(e.input).slice(0, 200)}`}</div>;
    case "tool_finished": return <div className={e.is_error ? "tool error" : "tool"}>{e.output.slice(0, 500)}</div>;
    case "agent_note": return <div className="tool">{`↳ sub-agent ${e.from}: ${e.text}`}</div>;
    case "error": return <div className="error">{e.message}</div>;
    case "turn_completed": return <div className="end" />;
    case "stopped": return <div className="error">{`stopped${e.error ? ": " + e.error : ""}`}</div>;
    default: return null;
  }
});

function Log() {
  const ref = useRef<HTMLDivElement>(null);
  const c = current && current.m.chats[current.id];
  // Stay in place when older events were prepended, otherwise follow the newest line.
  useLayoutEffect(() => {
    const log = ref.current!;
    log.scrollTop = keepFromBottom !== null ? log.scrollHeight - keepFromBottom : log.scrollHeight;
    keepFromBottom = null;
  });
  return (
    <div id="log" ref={ref}>
      {c && c.first !== null && c.first > 1 && (
        <div
          id="more"
          onClick={() => send(current!.m, { type: "history", chat: current!.id, before_seq: c.first, limit: PAGE })}
        >
          {`Load earlier (${c.first - 1} more)`}
        </div>
      )}
      {c?.evs.map((e, i) => <Event key={c.first! + i} e={e} />)}
      {notes.map((n, i) => <div key={`n${i}`} className={n.cls}>{n.text}</div>)}
    </div>
  );
}

// New chat: harness + absolute folder (the daemon checks it); the folder is remembered.
// ponytail: one remembered folder for all machines; per machine when their paths differ.
function NewChat() {
  const [cwd, setCwd] = useState(localStorage.getItem("faden.cwd") ?? "");
  const [machine, setMachine] = useState(0);
  const [harness, setHarness] = useState("claude");
  const submit = (ev: FormEvent) => {
    ev.preventDefault();
    const dir = cwd.trim();
    localStorage.setItem("faden.cwd", dir);
    send(machines[machine], { type: "create", harness, session: null, model: null, permission_mode: "auto", cwd: dir });
  };
  return (
    <form id="new" onSubmit={submit}>
      <select id="machine" value={machine} onChange={(e) => setMachine(+e.target.value)}>
        {machines.map((m, i) => <option key={m.name} value={i}>{m.name}</option>)}
      </select>
      <select id="harness" value={harness} onChange={(e) => setHarness(e.target.value)}>
        <option>claude</option>
        <option>codex</option>
      </select>
      <input placeholder="/absolute/folder" required value={cwd} onChange={(e) => setCwd(e.target.value)} />
      <button>New chat</button>
    </form>
  );
}

function Compose() {
  const [text, setText] = useState("");
  const submit = (ev: FormEvent) => {
    ev.preventDefault();
    if (!current || !text) return;
    send(current.m, { type: "send", chat: current.id, id: crypto.randomUUID(), text });
    setText("");
  };
  return (
    <form onSubmit={submit}>
      <input placeholder="Message" autoFocus value={text} onChange={(e) => setText(e.target.value)} />
    </form>
  );
}

function App() {
  const [, rerender] = useReducer((n: number) => n + 1, 0);
  bump = rerender;
  useEffect(() => {
    let live = true;
    machines.forEach((m) => connect(m, () => live));
    return () => {
      live = false;
      machines.forEach((m) => m.ws?.close());
    };
  }, []);
  const down = machines.filter((m) => !m.up).map((m) => m.name);
  document.title = down.length ? `Faden (reconnecting ${down.join(", ")}…)` : "Faden";
  return (
    <>
      <nav>
        <NewChat />
        <Nav />
      </nav>
      <main>
        <Log />
        <Compose />
      </main>
    </>
  );
}

createRoot(document.getElementById("root")!).render(<App />);
