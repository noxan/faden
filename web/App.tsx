import { FormEvent, Fragment, memo, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import DOMPurify from "dompurify";
import { board, nextStatus, ORDER, stateOf, type Todo, todoOf, todoRows } from "./board";
import { chatMarkdown, fileContent } from "./file-preview";
import { group } from "./group";
import { harnessName, switchActions, switchTargets } from "./handoff";
import { slash, suggest, type Suggestion } from "./slash";
import { away, CHAT_STATUSES, type ChatStatus, avatar, effectiveStatus, nextSteps, onMain, sidebar, tryActions } from "./sidebar";
import { lineClass, statText } from "./diff";
import { type Ev, type Machine, type Usage, PAGE, closeDiff, closePreview, editOutbox, getVersion, isOpen, machines, open, outbox, post, previewFile, projectIcon, restore, s, send, showDiff, showSettings, subscribe, typing } from "./store";
import { githubUri, inviteTitle, mayTouch, presence, scopeLabel, shareScopes } from "./people";
import { isInvite } from "./machine";
import { versionStatus } from "./version";

// Only components here, so Fast Refresh swaps edits in place and keeps their state.

// Sidebar: each machine, its projects, then chats as a tree (each chat under the chat that
// spawned it). Worktrees and branches stay out of sight; a chat's right-click menu acts on its own. Archived chats live only in a second view, opened from the
// bottom: read them there, or restore one and go back.
function Nav() {
  const [archive, setArchive] = useState(false);
  const [status, setStatus] = useState<ChatStatus | "all">("all");
  const [folded, setFolded] = useState<string[]>(() => JSON.parse(localStorage.getItem("faden.folded") ?? "[]"));
  const fold = (id: string) => setFolded((f) => {
    const next = f.includes(id) ? f.filter((x) => x !== id) : [...f, id];
    localStorage.setItem("faden.folded", JSON.stringify(next));
    return next;
  });
  // Right-click menu: where, and its items.
  const [menu, setMenu] = useState<{
    x: number; y: number;
    title?: string;
    items: [string, () => void, string?][];
    rename: () => void;
    refreshName: () => void;
    m: Machine; id: string;
  } | null>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const [sharing, setSharing] = useState<{ m: Machine; id: string } | null>(null);
  const menuChat = menu?.m.list.find((c) => c.id === menu.id);
  const canSetStatus = !!menuChat?.status && !menuChat.archived && !menuChat.watch;
  useLayoutEffect(() => {
    if (!menu || !menuRef.current) return;
    const el = menuRef.current;
    el.style.left = `${Math.max(4, Math.min(menu.x, innerWidth - el.offsetWidth - 4))}px`;
    el.style.top = `${Math.max(4, Math.min(menu.y, innerHeight - el.offsetHeight - 4))}px`;
  }, [menu, canSetStatus]);
  useEffect(() => {
    if (!menu) return;
    const close = () => setMenu(null);
    const esc = (e: KeyboardEvent) => e.key === "Escape" && close();
    addEventListener("click", close);
    addEventListener("keydown", esc);
    return () => (removeEventListener("click", close), removeEventListener("keydown", esc));
  }, [menu]);
  const archived = machines.reduce((n, m) => n + m.list.filter(away).length, 0);
  const harness = () => localStorage.getItem("faden.harness") ?? "claude";
  return (
    <>
      <select className="status-filter" aria-label="Filter sessions by status" value={status} onChange={(e) => setStatus(e.currentTarget.value as ChatStatus | "all")}>
        <option value="all">All statuses</option>
        <StatusOptions />
      </select>
      <div id="chats">
        {archive && (
          <button className="view" onClick={() => setArchive(false)}>
            ← Archived
          </button>
        )}
        {machines.map((m) => {
          const { projects, loose, kids } = sidebar(m.list, m.tree, archive, status);
          const row = (c: any, depth: number): React.ReactNode => {
            const pr = m.pullRequests[c.id];
            const currentStatus = effectiveStatus(c);
            const review = currentStatus === "in_review" && pr?.result === "found" ? pr : null;
            const children = kids(c);
            const isFolded = folded.includes(c.id);
            return <Fragment key={c.id}>
              <div
                className={`chat${isOpen(m, c.id) ? " on" : ""}${c.archived ? " archived" : ""}${c.waiting ? " waiting" : ""}`}
                // One 18px step per level: a child's └ sits under its parent's ring, its ring under the name.
                style={{ paddingLeft: `${28 + Math.max(0, depth - 1) * 18}px` }}
                title={c.cwd}
                onClick={() => open(m, c.id)}
                onContextMenu={(e) => {
                  const w = m.tree.workspaces.find((x: any) => x.id === c.workspace);
                  const items: [string, () => void, string?][] = (w ? tryActions(m.tree, w) : []).map((t, i) => [t.label, () => send(m, { type: "try", workspace: t.id }), i || !w.branch ? undefined : "⌘B"]);
                  for (const { to, label } of switchActions(m.harnessSwitches, c)) {
                    items.push([label, () => {
                      if (!isOpen(m, c.id)) open(m, c.id);
                      send(m, { type: "switch_harness", chat: c.id, harness: to });
                    }]);
                  }
                  // Status of the parent's todo naming this sub-agent: a human override, kept over the agent's next write.
                  const t = todoOf(c, m.list);
                  const p = m.list.find((x) => x.id === c.parent);
                  if (t && p?.running && !p.archived && !p.watch) {
                    for (const to of ORDER) if (to !== t.status) items.push([`Mark ${to}`, () => send(m, { type: "edit_todo", chat: p.id, op: { kind: "status", title: t.title, to } })]);
                  }
                  if (!m.me && !c.watch && !c.archived) items.push(["Share…", () => setSharing({ m, id: c.id })]);
                  if (c.parent && !c.watch) items.push(["Make top-level", () => send(m, { type: "detach", chat: c.id })]);
                  if (w?.branch) items.push(["Delete worktree", () => {
                    const q = `Delete ${w.name}'s worktree and branch? Its chats are archived; unmerged commits are lost. Uncommitted changes block this.`;
                    if (confirm(q)) send(m, { type: "delete_workspace", workspace: w.id });
                  }]);
                  if (!archive && m.up) {
                    e.preventDefault();
                    setMenu({
                      x: e.clientX, y: e.clientY, title: w?.branch, items, m, id: c.id,
                      rename: () => {
                        const name = prompt("New name", c.name)?.trim();
                        if (name) send(m, { type: "rename", chat: c.id, name });
                      },
                      refreshName: () => send(m, { type: "refresh_name", chat: c.id }),
                    });
                  }
                }}
              >
                {children.length > 0 && (
                  // Sits in the └ slot (or the indent at top level); shown on hover.
                  <button
                    className="fold"
                    style={{ left: `${10 + depth * 18}px` }}
                    aria-expanded={!isFolded}
                    aria-label={`${isFolded ? "Expand" : "Collapse"} ${c.name || c.id}`}
                    title={isFolded ? `Show ${children.length} sub-agent${children.length > 1 ? "s" : ""}` : "Collapse"}
                    onClick={(e) => (e.stopPropagation(), fold(c.id))}
                  >
                    <Chevron open={!isFolded} />
                  </button>
                )}
                {depth > 0 && <span className="branch">└</span>}
                <Dot state={c.archived || !c.running ? "stopped" : c.waiting ? "waiting" : c.busy || c.switching ? "working" : "idle"} external={c.watch} status={currentStatus} />
                <AgentEmoji id={c.id} />
                <span className="chat-label">
                  <span className="label" title={`${c.name}\n${c.harness} · ${c.id}${c.archived ? " (archived)" : c.running ? "" : " (stopped)"}${c.watch ? " (read-only)" : ""}\n${c.cwd}`}>
                    {c.name || c.cwd.split("/").pop()}
                  </span>
                  {review && <a className="chat-pr" href={review.url} target="_blank" rel="noreferrer" onClick={(e) => e.stopPropagation()}>{`PR #${review.number} · ${PR_STATUS[review.status]}`}</a>}
                </span>
                {showDiffStats() && statText(m.diffs[c.id]) && (
                  <button className="diffstat" title="Show the diff" onClick={(e) => (e.stopPropagation(), showDiff(m, c.id))}>{statText(m.diffs[c.id])}</button>
                )}
                {!c.archived && m.tree.workspaces.some((x: any) => x.id === c.workspace && !x.branch) && <span className="tried" title="Runs in the main checkout, not its own worktree: edits land directly in your repo">no worktree</span>}
                {c.workspace && onMain(m.tree, c.workspace) && <span className="tried" title="Tried on main: the main checkout shows this chat's worktree">on main</span>}
                {!c.archived && !c.running && !c.watch && (
                  <button className="rm" disabled={!m.up} title="Start" aria-label={`start ${c.name || c.id}`} onClick={(ev) => { ev.stopPropagation(); restore(m, c.id); }}>▶</button>
                )}
                <button
                  className="rm"
                  // Busy rows keep the (hidden) button so tags line up across rows.
                  style={c.busy || (c.running && c.switching) ? { visibility: "hidden" } : undefined}
                  disabled={!m.up}
                  aria-label={`${c.archived ? "restore" : "archive"} ${c.name || c.id}`}
                  title={c.archived ? "Restore" : "Archive"}
                  onClick={(ev) => {
                    ev.stopPropagation();
                    if (c.archived) return restore(m, c.id), setArchive(false);
                    const q = `Archive "${c.name || c.id}"? It takes no more messages; a clean sub-agent worktree and its merged branch are removed.`;
                    if (confirm(q)) send(m, { type: "archive", chat: c.id });
                  }}
                >
                  {c.archived ? "↺" : (
                    <svg viewBox="0 0 16 16" width="12" height="12" style={{ verticalAlign: "middle" }} fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                      <rect x="1.5" y="2.5" width="13" height="3.5" rx="0.8" />
                      <path d="M2.8 6v6.7a.8.8 0 0 0 .8.8h8.8a.8.8 0 0 0 .8-.8V6M6.5 9h3" />
                    </svg>
                  )}
                </button>
              </div>
              {!isFolded && children.map((k) => row(k, depth + 1))}
            </Fragment>;
          };
          // A group header with an optional ＋ (hidden in the archived view).
          const head = (cls: string, label: string, title: string, key: string, add?: [string, () => void], project?: any) => (
            <div className={cls} title={title}>
              <button className="label with-org" aria-expanded={!folded.includes(key)} onClick={() => fold(key)}>
                <Chevron open={!folded.includes(key)} />{project && <ProjectAvatar m={m} p={project} />}{label}
              </button>
              {add && !archive && (
                <button className="rm" disabled={!m.up} title={add[0]} aria-label={add[0]} onClick={add[1]}>
                  +
                </button>
              )}
            </div>
          );
          const group = ({ p, workspaces }: (typeof projects)[number]) => (
            <Fragment key={p.id}>
              {head("project", p.name, p.id, `project:${m.name}:${p.id}`, [`New chat in ${p.name}`, () => send(m, { type: "new_workspace", project: p.id, name: "", harness: harness() })], p)}
              {!folded.includes(`project:${m.name}:${p.id}`) && workspaces.map(({ w, roots }) => (
                <Fragment key={w.id}>
                  {roots.map((c) => row(c, 0))}
                </Fragment>
              ))}
            </Fragment>
          );
          return (
            <Fragment key={m.name}>
              <div className="machine">
                <button aria-expanded={!folded.includes(`machine:${m.name}`)} onClick={() => fold(`machine:${m.name}`)}>
                  <Chevron open={!folded.includes(`machine:${m.name}`)} />{m.up ? m.name : `${m.name} (offline)`}
                </button>
              </div>
              {!folded.includes(`machine:${m.name}`) && <>
              {m.up && status !== "all" && !projects.length && !loose.length && <div className="empty-status">No matching sessions</div>}
              {projects.map((x) => group(x))}
              {loose.length > 0 && head("project", "Other folders", "Chats outside any added project", `loose:${m.name}`)}
              {!folded.includes(`loose:${m.name}`) && loose.map((c) => row(c, 0))}
              </>}
            </Fragment>
          );
        })}
      </div>
      {sharing && <Share {...sharing} close={() => setSharing(null)} />}
      {menu && (
        <div className="menu" role="menu" ref={menuRef}>
          {menu.title && <div className="title">{menu.title}</div>}
          {menu.items.map(([label, run, keys], i) => (
            <button key={label} role="menuitem" autoFocus={i === 0} onClick={() => (setMenu(null), run())}>
              {label}
              {keys && <kbd>{keys}</kbd>}
            </button>
          ))}
          <div className="menu-row" role="presentation">
            <button role="menuitem" autoFocus={!menu.items.length} onClick={() => (setMenu(null), menu.rename())}>Rename</button>
            <button className="refresh-name" role="menuitem" aria-label="Refresh session name" title="Refresh session name" onClick={() => (setMenu(null), menu.refreshName())}>↻</button>
          </div>
          {canSetStatus && (
            <div className="submenu">
              <button role="menuitem" aria-haspopup="menu">
                {`Status: ${CHAT_STATUSES[effectiveStatus(menuChat)!]}`}
                <kbd aria-hidden="true">▸</kbd>
              </button>
              <div className="menu" role="menu" aria-label="Session status">
                {[[null, `Automatic (${CHAT_STATUSES[menuChat.status as ChatStatus]})`], ...Object.entries(CHAT_STATUSES)].map(([value, label]) => {
                  const checked = (menuChat.status_override ?? null) === value;
                  return (
                    <button
                      key={value ?? "auto"}
                      role="menuitemradio"
                      aria-checked={checked}
                      disabled={!menu.m.up}
                      onClick={() => {
                        send(menu.m, { type: "set_status", chat: menu.id, status: value });
                        setMenu(null);
                      }}
                    >
                      {label}
                      {checked && <span className="menu-check" aria-hidden="true">✓</span>}
                    </button>
                  );
                })}
              </div>
            </div>
          )}
        </div>
      )}
      {!archive && archived > 0 && (
        <button className="view" onClick={() => setArchive(true)}>
          {`Archived (${archived})`}
        </button>
      )}
    </>
  );
}

function StatusOptions() {
  return Object.entries(CHAT_STATUSES).map(([value, label]) => <option key={value} value={value}>{label}</option>);
}

const PR_STATUS = {
  open: "Open",
  draft: "Draft",
  review_required: "Review required",
  changes_requested: "Changes requested",
  approved: "Approved",
  merged: "Merged",
  closed: "Closed",
};

// A todo's status or a sub-agent's state, drawn with the sidebar's Dot.
const ICONS: Record<string, [string, ChatStatus?]> = {
  open: ["idle"], running: ["working"], working: ["working"], waiting: ["waiting"], idle: ["idle"],
  done: ["idle", "done"], archived: ["stopped", "done"], stopped: ["stopped"],
};
const Icon = ({ s }: { s: string }) => <Dot state={(ICONS[s] ?? ["idle"])[0]} status={ICONS[s]?.[1]} />;

const AGENT_EMOJIS = [
  "🦊", "🐙", "🦉", "🐝", "🦦", "🐢", "🦋", "🐳",
  "🐸", "🦜", "🦀", "🐧", "🐿️", "🦔", "🦩", "🐬",
  "🐼", "🐨", "🦝", "🐌", "🦎", "🐞", "🦚", "🐘",
  "🍄", "🌻", "🌵", "🍀", "🌺", "🍁", "🪴", "🌴",
  "🍋", "🍓", "🥝", "🍒", "🍉", "🥑", "🥨", "🥐",
  "🚀", "🪐", "☄️", "🌙", "⭐", "⚡", "🌈", "☀️",
  "🎈", "🎨", "🎸", "🎲", "🧩", "🎯", "🪁", "🛶",
  "💡", "🔮", "🧭", "🧪", "🧲", "🧵", "🪄", "💎",
];

function AgentEmoji({ id }: { id: string }) {
  // The chat ID seeds the pick so it survives renames, reloads, and restarts.
  let hash = 2166136261;
  for (let i = 0; i < id.length; i++) hash = Math.imul(hash ^ id.charCodeAt(i), 16777619);
  return <span className="agent-emoji" aria-hidden="true">{AGENT_EMOJIS[(hash >>> 0) % AGENT_EMOJIS.length]}</span>;
}

// The status ring breathes during a turn and glows while it waits on a human. A dashed ring marks a read-only external session.
// Run state is the ring's motion; work status is its colour and fill.
// Points right when folded, turns down when open. Centred on cap height (~0.36em), not x-height, so it lines up with uppercase machine names too.
function Chevron({ open }: { open: boolean }) {
  return (
    <svg className="chevron" viewBox="0 0 16 16" width="0.8em" height="0.8em" style={{ verticalAlign: "-0.05em", transform: open ? "rotate(90deg)" : "none" }} fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M6 3.5 10.5 8 6 12.5" />
    </svg>
  );
}

function Dot({ state, external, status }: { state: string; external?: boolean; status?: ChatStatus }) {
  const label = [state, status && CHAT_STATUSES[status], external && "external"].filter(Boolean).join(", ");
  return (
    <svg className={`dot ${state}${external ? " external" : ""}`} data-status={status} viewBox="0 0 16 16" role="img" aria-label={label}>
      <title>{label}</title>
      {state === "waiting" && <circle className="ripple" cx="8" cy="8" r="6.5" />}
      <circle className="ring" cx="8" cy="8" r="6.5" />
      {status === "in_progress" && <path className="fill" d="M8 8V3.5A4.5 4.5 0 0 1 8 12.5Z" />}
      {status === "in_review" && <path className="fill" d="M8 8V3.5A4.5 4.5 0 1 1 3.5 8Z" />}
      {status === "done" && <><circle className="fill" cx="8" cy="8" r="7.5" /><path className="mark" d="M5 8.2l2 2 4-4.4" /></>}
      {status === "canceled" && <path className="cross" d="M5.6 5.6l4.8 4.8M10.4 5.6l-4.8 4.8" />}
    </svg>
  );
}

// The whole input, never cut off: the human must see what they allow.
function Approval({ e, allowed, offline }: { e: Ev; allowed?: boolean; offline?: boolean }) {
  const answer = (allow: boolean, answers?: object) =>
    send(s.current!.m, { type: "approve", chat: s.current!.id, id: e.id, allow, answers });
  if (e.tool === "AskUserQuestion" && Array.isArray(e.input?.questions))
    return <Ask e={e} allowed={allowed} offline={offline} answer={answer} />;
  return (
    <div className="approval">
      {`Agent wants to: ${e.tool} ${JSON.stringify(e.input, null, 2)}`}
      <div>
        {allowed === undefined ? (
          <>
            <button disabled={offline} onClick={() => answer(true)}>Allow</button>
            <button disabled={offline} onClick={() => answer(false)}>Deny</button>
          </>
        ) : allowed ? "✓ Allowed" : "✗ Denied"}
      </div>
    </div>
  );
}

type Question = { question: string; header?: string; multiSelect?: boolean; options: { label: string; description?: string }[] };

// The agent's questions as option buttons; the picks go back as the tool's answers.
function Ask({ e, allowed, offline, answer }: {
  e: Ev; allowed?: boolean; offline?: boolean; answer: (allow: boolean, answers?: object) => void;
}) {
  const qs: Question[] = e.input.questions;
  const [picks, setPicks] = useState<Record<string, string[]>>({});
  const pick = (q: Question, label: string) => {
    const cur = picks[q.question] ?? [];
    const next = !q.multiSelect ? [label] : cur.includes(label) ? cur.filter((l) => l !== label) : [...cur, label];
    setPicks({ ...picks, [q.question]: next });
  };
  const done = qs.every((q) => picks[q.question]?.length);
  const open = allowed === undefined;
  return (
    <div className="approval ask">
      {qs.map((q) => (
        <div key={q.question} className="q">
          {q.header && <span className="chip">{q.header}</span>}
          <div>{q.question}</div>
          {q.options.map((o) => (
            <button
              key={o.label}
              className={picks[q.question]?.includes(o.label) ? "on" : ""}
              aria-pressed={!!picks[q.question]?.includes(o.label)}
              disabled={offline || !open}
              title={o.description}
              onClick={() => pick(q, o.label)}
            >
              {o.label}
            </button>
          ))}
          {q.options.map((o) => o.description && <div key={o.label} className="opt"><b>{o.label}</b>{`: ${o.description}`}</div>)}
        </div>
      ))}
      <div>
        {open ? (
          <>
            <button
              disabled={offline || !done}
              onClick={() => answer(true, Object.fromEntries(qs.map((q) => [q.question, picks[q.question].join(", ")])))}
            >
              Answer
            </button>
            <button disabled={offline} onClick={() => answer(false)}>Skip</button>
          </>
        ) : allowed ? "✓ Answered" : "✗ Skipped"}
      </div>
    </div>
  );
}

// Rate-limit usage of one harness's account: warn color from 80%.
function UsageLine({ u, machine }: { u: Usage; machine: string }) {
  const cell = (label: string, w: Usage["five_hour"]) =>
    <span className={w && w.pct >= 80 ? "hot" : ""}>
      {label} {w ? `${Math.round(w.pct)}%` : "–"}
    </span>;
  const reset = (label: string, w: Usage["five_hour"]) =>
    w?.resets_at ? `${label} resets ${new Date(w.resets_at * 1000).toLocaleString()}` : "";
  return (
    <div className="usage" title={[reset("5h", u.five_hour), reset("week", u.weekly)].filter(Boolean).join("\n")}>
      {machine && `${machine}: `}{u.harness} {cell("5h", u.five_hour)}
      {" · "}
      {cell("wk", u.weekly)}
    </div>
  );
}

// A link to another chat on the open machine, with its live state. It subscribes itself because
// the memo'd Event around it doesn't rerender when the chat list changes.
function ChatLink({ id, name, status }: { id: string; name?: string; status?: boolean }) {
  useSyncExternalStore(subscribe, getVersion);
  const m = s.current!.m;
  const c = m.list.find((c) => c.id === id);
  const label = name ?? (c?.name || c?.cwd.split("/").pop() || id);
  const state = c ? stateOf(c) : "removed";
  return (
    <>
      {status && <Dot state={c?.running ? state : "stopped"} />}
      <AgentEmoji id={id} />
      {c ? <button className="link" onClick={() => open(m, id)}>{label}</button> : label}
      {status && ` · ${state}`}
    </>
  );
}

// A sub-agent's report: one line until clicked, so the human's own conversation stays in front.
// One that needs the human starts open and marked.
function Report({ e, pending }: { e: Ev; pending?: boolean }) {
  return (
    <details
      className={`report${e.attention ? " attention" : ""}${pending ? " pending" : ""}`}
      data-from={e.from}
      open={!!e.attention}
    >
      <summary>
        ↳ <ChatLink id={e.from} />
        {e.attention && <b> · needs you</b>}
        <span className="first">{`: ${e.text.trim().split("\n")[0]}`}</span>
      </summary>
      {e.text}
    </details>
  );
}

// memo: events never change, so markdown is parsed and sanitized once per event, not per rerender.
const Event = memo(function Event({ e, allowed, offline }: { e: Ev; allowed?: boolean; offline?: boolean }) {
  switch (e.type) {
    case "approval_requested": return <Approval e={e} allowed={allowed} offline={offline} />;
    case "user": return e.from ? <Report e={e} /> : <div className="user">{e.by && <b className="by">{e.by}</b>}{e.text}</div>;
    // Agent output is untrusted: markdown only through DOMPurify, everything else as plain text.
    case "text":
      return <div className="md" dangerouslySetInnerHTML={{ __html: DOMPurify.sanitize(chatMarkdown.parse(e.text, { async: false })) }} />;
    case "tool_started": return <div className="tool">{`▸ ${e.name} ${JSON.stringify(e.input).slice(0, 200)}`}</div>;
    case "tool_finished": return <div className={e.is_error ? "tool error" : "tool"}>{e.output.slice(0, 500)}</div>;
    case "subagent_started":
      return (
        <div className="subagent">
          <ChatLink id={e.chat} name={e.name} status />{" · sub-agent started"}
          <div className="task">{e.task.trim().split("\n")[0]}</div>
        </div>
      );
    case "agent_note": return <Report e={e} />;
    case "harness_changed": return <div className="report">{`Switched from ${harnessName(e.from)} to ${harnessName(e.to)}`}</div>;
    case "error": return <div className="error">{e.message}</div>;
    case "turn_completed": return <div className="end" />;
    case "stopped": return <div className="error">{`stopped${e.error ? ": " + e.error : ""}`}</div>;
    default: return null;
  }
});

// A message waiting for its turn: edit it (it won't start meanwhile) or delete it.
function Queued(p: { text: string; label: string; by?: string; fixed?: boolean; hold: () => void; save: (t: string | null) => void; remove: () => void }) {
  const [draft, setDraft] = useState<string | null>(null);
  if (draft === null)
    return (
      <div className="user pending">
        {p.by && <b className="by">{p.by}</b>}
        {p.text}
        <span className="tag">{` (${p.label})`}</span>
        {!p.fixed && <button className="act" onClick={() => (p.hold(), setDraft(p.text))}>edit</button>}
        {!p.fixed && <button className="act" onClick={p.remove}>delete</button>}
      </div>
    );
  const done = (t: string | null) => (p.save(t), setDraft(null));
  return (
    <form className="editing" onSubmit={(e) => (e.preventDefault(), done(draft))}>
      <textarea autoFocus rows={Math.min(8, draft.split("\n").length)} value={draft} onChange={(e) => setDraft(e.target.value)} />
      <button>Save</button>
      <button type="button" onClick={() => done(null)}>Cancel</button>
    </form>
  );
}

// Who else is connected, and who is typing in this chat.
function People() {
  const c = s.current;
  const line = c && presence(c.m.online, c.m.typing[c.id] ?? {}, c.m.me?.name ?? c.m.owner, Date.now());
  return line ? <div id="people">{line}</div> : null;
}

// Owner: a share link for a chat, for a watcher or a driver; guests sign in with GitHub.
function Share({ m, id, close }: { m: Machine; id: string; close: () => void }) {
  const [role, setRole] = useState("watch");
  const [copied, setCopied] = useState(false);
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => ref.current!.showModal(), []);
  const link = m.links[id];
  const name = m.list.find((c) => c.id === id)?.name ?? id;
  return (
    <dialog id="share" ref={ref} onClose={close} onClick={(e) => e.target === ref.current && ref.current.close()}>
      <h3>{`Share ${name}`}</h3>
      <p>Anyone with the link signs in with GitHub and joins this chat. Links expire after 7 days.</p>
      <div>
        <select value={role} onChange={(e) => setRole(e.target.value)} title="watch reads; drive also sends and answers cards">
          <option value="watch">watch</option>
          <option value="drive">drive</option>
        </select>
        <button disabled={!m.up} onClick={() => (setCopied(false), send(m, { type: "create_invite", chat: id, role }))}>New link</button>
      </div>
      {link && (
        <div>
          <input readOnly value={link} onFocus={(e) => e.target.select()} />
          <button onClick={() => navigator.clipboard.writeText(link).then(() => setCopied(true))}>{copied ? "Copied" : "Copy"}</button>
          <button disabled={!m.up} onClick={() => (delete m.links[id], send(m, { type: "revoke_invite", chat: id }))}>Revoke</button>
        </div>
      )}
      <form method="dialog"><button>Close</button></form>
    </dialog>
  );
}

// A guest's page: what the link offers, then GitHub's device code to enter.
function Join({ m }: { m: Machine }) {
  const [copied, setCopied] = useState(false);
  const { invite, join } = m;
  return (
    <div id="join">
      {m.refused ? (
        <h2>{m.refused}</h2>
      ) : !invite ? (
        <h2>{m.up ? "Opening invite…" : `Connecting to ${m.name}…`}</h2>
      ) : (
        <>
          <h2>{inviteTitle(invite.chat_name, m.name, invite.role)}</h2>
          {join ? (
            <>
              <p>Enter this code on GitHub:</p>
              <div className="code">{join.user_code}</div>
              <p>
                <a href={githubUri(join.verification_uri)} target="_blank" rel="noopener noreferrer">Open GitHub</a>{" "}
                <button onClick={() => navigator.clipboard.writeText(join.user_code).then(() => setCopied(true))}>{copied ? "Copied" : "Copy code"}</button>
              </p>
              <p>Waiting for you to authorize…</p>
            </>
          ) : (
            <button disabled={!m.up} onClick={() => send(m, { type: "join" })}>Sign in with GitHub</button>
          )}
        </>
      )}
      {s.notes.map((n, i) => <div key={i} className={n.cls}>{n.text}</div>)}
    </div>
  );
}

// Tool calls stay collapsed; <details> keeps its open state while the run grows.
function Tools({ evs }: { evs: Ev[] }) {
  const names = evs.filter((e) => e.type === "tool_started").map((e) => e.name);
  const failed = evs.some((e) => e.type === "tool_finished" && e.is_error);
  return (
    <details className={failed ? "tool error" : "tool"}>
      <summary>{`${names.length} tool call${names.length === 1 ? "" : "s"}: ${[...new Set(names)].join(", ")}`}</summary>
      {evs.map((e, i) => <Event key={i} e={e} />)}
    </details>
  );
}

// Expand and scroll to a sub-agent's latest report: the last one of theirs in the log.
function showReport(from: string) {
  const el = [...document.querySelectorAll<HTMLDetailsElement>("#log .report:not(.pending)")].findLast((el) => el.dataset.from === from);
  if (!el) return;
  el.open = true;
  el.scrollIntoView({ block: "nearest" });
}

// The open chat's todo list and sub-agents, pinned above the log.
// One-line text input: Enter or leaving it saves, Escape cancels.
function TextInput(p: { value: string; placeholder?: string; save: (t: string) => void; close?: () => void }) {
  const { value, save, close } = p;
  const done = (el: HTMLInputElement, keep: boolean) => {
    const t = el.value.trim();
    if (keep && t && t !== value) save(t);
    el.value = value;
    el.blur();
    close?.();
  };
  return (
    <input
      defaultValue={value}
      placeholder={p.placeholder}
      autoFocus={!!value}
      onBlur={(e) => done(e.currentTarget, true)}
      onKeyDown={(e) => {
        if (e.key === "Enter") done(e.currentTarget, true);
        if (e.key === "Escape") done(e.currentTarget, false);
      }}
    />
  );
}

function Board() {
  const [shown, setShown] = useState(localStorage.getItem("faden.board") === "open");
  const [editing, setEditing] = useState<string | null>(null); // the title being renamed
  const [assigning, setAssigning] = useState<string | null>(null); // the title whose agents are being edited
  if (!s.current) return null;
  const { m, id } = s.current;
  const rows = board(m.chats[id]?.evs ?? [], m.list, id);
  const chat = m.list.find((c) => c.id === id);
  const todos: Todo[] = chat?.todos ?? [];
  // Items are named by title, so an edit lands right even if the agent rewrote the list meanwhile.
  const edit = (op: object) => send(m, { type: "edit_todo", chat: id, op });
  const editable = stateOf(chat ?? {}) !== "archived" && chat?.running && !chat.watch;
  if (!rows.length && !todos.length) return null;
  const { items, others } = todoRows(todos, rows, m.list);
  const open = todos.filter((t) => t.status !== "done").length;
  const name = (id: string) => (
    <>
      <Dot state={rows.find((r) => r.id === id)!.state.replace("archived", "stopped")} />
      <ChatLink id={id} />
    </>
  );
  return (
    <details
      id="board"
      open={shown}
      onToggle={(e) => {
        localStorage.setItem("faden.board", e.currentTarget.open ? "open" : "closed");
        setShown(e.currentTarget.open);
      }}
    >
      <summary>
        {[todos.length && `Todos (${open}/${todos.length})`, rows.length && `Sub-agents (${rows.length})`].filter(Boolean).join(" · ")}
      </summary>
      {/* One table: the todos, then sub-agents no todo names, so finished agents stay in it. */}
      <table className="todos">
        <thead>
          <tr><th>#</th><th>Todo</th><th>Agent</th><th>Status</th></tr>
        </thead>
        <tbody>
          {items.map((t, i) => (
            <tr key={i} className={t.status === "done" ? "done" : undefined}>
              <td>{i + 1}</td>
              <td title={t.note ? `${t.title}\n${t.note}` : t.title}>
                {editing === t.title ? (
                  <TextInput value={t.title} close={() => setEditing(null)} save={(to) => edit({ kind: "rename", title: t.title, to })} />
                ) : (
                  <button className="text" disabled={!editable} onClick={() => setEditing(t.title)}>{t.title}</button>
                )}
                {t.note && <span className="note">{` · ${t.note}`}</span>}
              </td>
              <td>
                {assigning === t.title ? (
                  <TextInput
                    value={(t.agents ?? []).join(", ")}
                    close={() => setAssigning(null)}
                    save={(v) => edit({ kind: "assign", title: t.title, agents: v.split(",").map((a) => a.trim()).filter(Boolean) })}
                  />
                ) : (
                  <>
                    {t.who.length ? t.who.map((a, j) => <Fragment key={j}>{j > 0 && ", "}{a.sub ? name(a.sub.id) : a.name}</Fragment>) : "—"}
                    {editable && <button className="text del" title="Assign agents (names or chat ids, comma-separated)" onClick={() => setAssigning(t.title)}> ✎</button>}
                  </>
                )}
              </td>
              <td>
                <button className="text" disabled={!editable} title="Click for the next status" onClick={() => edit({ kind: "status", title: t.title, to: nextStatus(t.status) })}>
                  <Icon s={t.status} />
                  {t.status}
                </button>
                {editable && <button className="text del" title="Delete" onClick={() => edit({ kind: "delete", title: t.title })}> ×</button>}
                {t.needs && <button className="text" onClick={() => showReport(t.needs!.id)}><b> · needs you</b></button>}
              </td>
            </tr>
          ))}
          {editable && (
            <tr className="add">
              <td />
              <td><TextInput value="" placeholder="+ add a todo" save={(title) => edit({ kind: "add", title })} /></td>
              <td /><td />
            </tr>
          )}
          {others.map((r) => (
            <tr key={r.id} className={r.state === "archived" ? "archived" : undefined}>
              <td />
              <td title={r.report ? `${r.task ?? ""}\n${r.report}` : r.task}>
                {r.task ?? "—"}
                {r.report !== undefined && (
                  <button className="text note" onClick={() => showReport(r.id)}>{` · ${r.report}`}</button>
                )}
              </td>
              <td>{name(r.id)}</td>
              <td>
                <Icon s={r.state} />
                {r.state}
                {r.attention && <b> · needs you</b>}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </details>
  );
}

// shortcut: the clock starts when this tab first sees the turn busy (events carry no time); add busy_since to ChatInfo if reloads mid-turn matter.
const busySince = new Map<string, number>();
const GLYPHS = "·✢✳✶✻✽";

// "✢ Working… (21s · ↓ 54 tokens)" while the open chat's turn runs.
// Tokens are estimated at 4 chars each from the turn's text and tool inputs; exact usage only arrives at turn end.
function Working({ evs }: { evs: Ev[] }) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 250);
    return () => clearInterval(t);
  }, []);
  const start = evs.findLastIndex((e) => e.type === "user");
  const turn = evs[start]?.id ?? "";
  if (!busySince.has(turn)) busySince.set(turn, now);
  const secs = Math.floor((now - busySince.get(turn)!) / 1000);
  const chars = evs.slice(start + 1).reduce((n, e) =>
    n + (e.type === "text" ? e.text.length : e.type === "tool_started" ? JSON.stringify(e.input).length : 0), 0);
  return (
    <div className="working" aria-live="off">
      {`${GLYPHS[Math.floor(now / 250) % GLYPHS.length]} Working… (${secs}s · ↓ ${Math.round(chars / 4)} tokens)`}
    </div>
  );
}

function Log() {
  const ref = useRef<HTMLDivElement>(null);
  const c = s.current && s.current.m.chats[s.current.id];
  const busy = c && s.current!.m.list.find((x) => x.id === s.current!.id)?.busy;
  // Queued messages wait at the bottom until their turn starts (their User event arrives).
  // The latest text of each queued message that hasn't started and wasn't deleted.
  const queued = new Map<string, Ev>();
  c?.evs.forEach((e) => {
    if (e.type === "queued") queued.set(e.id, e);
    if (e.type === "unqueued" || e.type === "user") queued.delete(e.id);
  });
  // #log is column-reverse, so the browser keeps it pinned to the bottom as events load or grow;
  // only a newly opened chat needs sending there.
  useLayoutEffect(() => void (ref.current!.scrollTop = 0), [s.current?.m, s.current?.id]);
  // Outcomes show inside their request's card.
  const outcomes = new Map<string, boolean>(
    c?.evs.filter((e) => e.type === "approval_resolved").map((e) => [e.id, e.allow]),
  );
  return (
    <div id="log" ref={ref} onClick={(e) => {
      if (!(e.target instanceof Element)) return;
      const encoded = e.target.closest<HTMLButtonElement>("button[data-file-preview]")?.dataset.filePreview;
      if (!encoded) return;
      let path: string;
      try { path = decodeURIComponent(encoded); } catch { return; }
      e.preventDefault();
      previewFile(path);
    }}><div>
      {c && c.first !== null && c.first > 1 && s.current!.m.up && (
        <div
          id="more"
          onClick={() => send(s.current!.m, { type: "history", chat: s.current!.id, before_seq: c.first, limit: PAGE })}
        >
          {`Load earlier (${c.first - 1} more)`}
        </div>
      )}
      {c &&
        group(c.evs, c.first!).map((it) =>
          it.tools ? <Tools key={it.key} evs={it.evs} /> : <Event key={it.key} e={it.evs[0]} allowed={outcomes.get(it.evs[0].id)} offline={!s.current!.m.up || s.current!.m.me?.role === "watch"} />,
        )}
      {busy && !c!.evs.some((e) => e.type === "approval_requested" && e.tool === "AskUserQuestion" && !outcomes.has(e.id)) && (
        <Working evs={c!.evs} />
      )}
      {[...queued.values()].map((e) => {
        if (e.from) return <Report key={e.id} e={e} pending />;
        const { m, id: chat } = s.current!;
        return (
          <Queued
            key={e.id}
            text={e.text}
            label="queued"
            by={e.by}
            fixed={!mayTouch(m.me, e.by)}
            hold={() => send(m, { type: "hold", chat, id: e.id })}
            save={(t) => send(m, { type: "edit", chat, id: e.id, text: t })}
            remove={() => send(m, { type: "unqueue", chat, id: e.id })}
          />
        );
      })}
      {outbox
        .filter((o) => s.current && o.machine === s.current.m.name && o.msg.chat === s.current.id)
        .map((o) => (
          <Queued
            key={o.msg.id}
            text={o.msg.text}
            label="offline"
            hold={() => editOutbox(o.msg.id, { held: true })}
            save={(t) => editOutbox(o.msg.id, { held: false, text: t ?? undefined })}
            remove={() => editOutbox(o.msg.id, null)}
          />
        ))}
      {s.notes.map((n, i) => <div key={`n${i}`} className={n.cls}>{n.text}</div>)}
    </div></div>
  );
}

const MAX_INLINE_TEXT = 200_000;

function FilePreview({ preview }: { preview: NonNullable<typeof s.preview> }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [content, setContent] = useState<{ url: string; image: boolean; text: string | null } | null>(null);
  const [brokenImage, setBrokenImage] = useState(false);
  const file = preview.result && "Ok" in preview.result ? preview.result.Ok : null;
  const error = preview.result && "Err" in preview.result ? preview.result.Err : null;
  useEffect(() => { dialog.current?.showModal(); }, []);
  useEffect(() => {
    if (!file) return;
    const { blob, image, text } = fileContent(file.name, file.data);
    const url = URL.createObjectURL(blob);
    setContent({ url, image, text });
    return () => URL.revokeObjectURL(url);
  }, [file]);
  return (
    <dialog className="file-preview" ref={dialog} onClose={closePreview} aria-labelledby="preview-title">
      <header>
        <h2 id="preview-title">{file?.name ?? "File preview"}</h2>
        {content && file && <a href={content.url} download={file.name}>Download</a>}
        <button type="button" onClick={() => dialog.current?.close()} autoFocus>Close</button>
      </header>
      <p className="preview-path">{preview.machine.name} · {preview.path}</p>
      {error && <p className="error" role="alert">{error}</p>}
      {!error && !content && <p role="status">Loading file…</p>}
      {content?.image && !brokenImage && <img src={content.url} alt={file?.name} onError={() => setBrokenImage(true)} />}
      {content && !content.image && content.text !== null && <pre>{content.text.slice(0, MAX_INLINE_TEXT)}</pre>}
      {content && content.text !== null && content.text.length > MAX_INLINE_TEXT && <p>Showing the first {MAX_INLINE_TEXT.toLocaleString()} characters.</p>}
      {(brokenImage || (content && !content.image && content.text === null)) && <p>Preview unavailable. Download to open this file.</p>}
    </dialog>
  );
}

function DiffPanel({ panel }: { panel: NonNullable<typeof s.diff> }) {
  const dialog = useRef<HTMLDialogElement>(null);
  useEffect(() => { dialog.current?.showModal(); }, []);
  const view = panel.result && "Ok" in panel.result ? panel.result.Ok : null;
  const error = panel.result && "Err" in panel.result ? panel.result.Err : null;
  return (
    <dialog className="file-preview diff" ref={dialog} onClose={closeDiff} aria-labelledby="diff-title">
      <header>
        <h2 id="diff-title">Changes</h2>
        <button type="button" onClick={() => dialog.current?.close()} autoFocus>Close</button>
      </header>
      {error && <p className="error" role="alert">{error}</p>}
      {!panel.result && <p role="status">Loading diff…</p>}
      {view?.files.length === 0 && <p>No changes.</p>}
      {view?.files.map((f) => (
        <button key={f.path} className={`diff-file${f.path === panel.file ? " on" : ""}`} onClick={() => showDiff(panel.machine, panel.chat, f.path)}>
          <span>{f.path}</span> <span className="add">+{f.added}</span> <span className="del">−{f.removed}</span>
        </button>
      ))}
      {view?.patch != null && <pre>{view.patch.split("\n").map((l, i) => <div key={i} className={lineClass(l)}>{l || " "}</div>)}</pre>}
      {view?.truncated && <p>Truncated at 2000 lines.</p>}
    </dialog>
  );
}

// Machines have different projects, so each remembers its own pick.
const projKey = (i: number) => `faden.project.${machines[i].name}`;

// New chat in a fresh worktree of a project (the daemon names its branch, then renames it after the
// first message), or, with the worktree disabled, in the project's own checkout.
// The project is remembered; projects' own ＋ buttons use the harness picked here.
function NewChat() {
  useSyncExternalStore(subscribe, getVersion);
  const [machine, setMachine] = useState(Math.min(+(localStorage.getItem("faden.machine") ?? 0), machines.length - 1));
  const [picked, setPicked] = useState(() => localStorage.getItem(projKey(machine)) ?? "");
  const [harness, setHarness] = useState(localStorage.getItem("faden.harness") ?? "claude");
  const [more, setMore] = useState(false);
  const [noTree, setNoTree] = useState(false);
  const projects = machines[machine].tree.projects.filter((p) => !p.disabled);
  const project = projects.find((p) => p.id === picked)?.id ?? projects[0]?.id ?? "";
  const main = machines[machine].tree.workspaces.find((w) => w.project === project && !w.branch && w.name === "main");
  const submit = (ev: FormEvent) => {
    ev.preventDefault();
    localStorage.setItem(projKey(machine), project);
    localStorage.setItem("faden.machine", String(machine));
    localStorage.setItem("faden.harness", harness);
    if (!noTree) return send(machines[machine], { type: "new_workspace", project, name: "", harness });
    send(machines[machine], { type: "create", harness, session: null, model: null, permission_mode: "auto", workspace: main!.id });
  };
  return (
    <form id="new" onSubmit={submit}>
      <select id="machine" value={machine} onChange={(e) => {
        setMachine(+e.target.value);
        setPicked(localStorage.getItem(projKey(+e.target.value)) ?? "");
      }}>
        {machines.map((m, i) => <option key={m.name} value={i}>{m.name}</option>)}
      </select>
      <select id="project" value={project} onChange={(e) => setPicked(e.target.value)}>
        {projects.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
      </select>
      <select id="harness" value={harness} onChange={(e) => (setHarness(e.target.value), localStorage.setItem("faden.harness", e.target.value))}>
        <option>claude</option>
        <option>codex</option>
      </select>
      <button disabled={!machines[machine].up || !project || (noTree && !main)}>New chat</button>
      <button type="button" aria-label="More options" aria-expanded={more} title="More options" onClick={() => setMore(!more)}>{more ? "▴" : "▾"}</button>
      {more && <label id="branch"><input type="checkbox" checked={noTree} onChange={(e) => setNoTree(e.target.checked)} /> disable worktree</label>}
    </form>
  );
}

// Settings, folded at the very bottom of the sidebar: add a project on a machine.
// The page font, any installed one by name; empty or missing falls back to the system font in index.html. Code stays monospace.
const FONTS = ["system-ui", "Helvetica Neue", "Inter", "Avenir Next", "Menlo", "ui-monospace"];
// Generic families like system-ui must stay unquoted to work.
const setPageFont = (name: string, n = name.trim()) => (document.body.style.fontFamily = n ? `${/^(system-ui|ui-\w+)$/.test(n) ? n : `"${n}"`}, system-ui, sans-serif` : "");
setPageFont(localStorage.getItem("faden.font") ?? "");
const setEmojis = (on: boolean) => document.body.classList.toggle("no-emoji", !on);
setEmojis(localStorage.getItem("faden.emoji") === "on");

// A project's icon: own, else its GitHub org's, else its first letter. One box either way, so nothing shifts.
function ProjectAvatar({ m, p }: { m: Machine; p: any }) {
  const a = avatar(projectIcon(m, p.id), githubOf(m, p), p.name);
  return "src" in a ? <img className="org" src={a.src} alt="" /> : <span className="org letter" aria-hidden="true">{a.letter}</span>;
}

// The project's GitHub page, from its repo's origin remote.
const githubOf = (m: Machine, p: any): string | undefined => m.tree.repos?.find((r: any) => p.repos.includes(r.id))?.github;

// ponytail: read on each render; the Settings toggle bumps the store so rows redraw.
const showDiffStats = () => localStorage.getItem("faden.diff") !== "off";

function Settings() {
  const [machine, setMachine] = useState(0);
  const [font, setFont] = useState(localStorage.getItem("faden.font") ?? "");
  const [emojis, setEmojisShown] = useState(localStorage.getItem("faden.emoji") === "on");
  const [diffStats, setDiffStats] = useState(showDiffStats());
  const [path, setPath] = useState("~/workspace/");
  useEffect(() => {
    machines.filter((m) => m.up).forEach((m) => send(m, { type: "list" }));
  }, []);
  const submit = (ev: FormEvent) => (ev.preventDefault(), send(machines[machine], { type: "add_repo", path: path.trim() }));
  return (
    <div id="settings">
      <h2>Settings</h2>
      <label>
        Font{" "}
        <input
          list="fonts"
          placeholder="system-ui"
          value={font}
          onChange={(e) => {
            setPageFont(e.target.value);
            localStorage.setItem("faden.font", e.target.value);
            setFont(e.target.value);
          }}
        />
        <datalist id="fonts">{FONTS.map((f) => <option key={f} value={f} />)}</datalist>
      </label>
      <label>
        <input
          type="checkbox"
          checked={emojis}
          onChange={(e) => {
            setEmojis(e.target.checked);
            localStorage.setItem("faden.emoji", e.target.checked ? "on" : "off");
            setEmojisShown(e.target.checked);
          }}
        />{" "}
        Show agent emojis
      </label>
      <label>
        <input
          type="checkbox"
          checked={diffStats}
          onChange={(e) => {
            localStorage.setItem("faden.diff", e.target.checked ? "on" : "off");
            setDiffStats(e.target.checked);
          }}
        />{" "}
        Show lines changed
      </label>
      <form onSubmit={submit}>
        {machines.length > 1 && (
          <select value={machine} onChange={(e) => setMachine(+e.target.value)}>
            {machines.map((m, i) => <option key={m.name} value={i}>{m.name}</option>)}
          </select>
        )}
        <input placeholder="~/workspace/project" required value={path} onChange={(e) => setPath(e.target.value)} />
        <button disabled={!machines[machine].up}>Add project</button>
      </form>
      <h3>Projects</h3>
      {machines.map((m) =>
        m.tree.projects.map((p) => (
          <div className="usage" key={m.name + p.id}>
            <span className="with-org"><ProjectAvatar m={m} p={p} />{machines.length > 1 && `${m.name}: `}{p.name}</span>{" · "}{githubOf(m, p) ?? "no GitHub remote"}
            {!m.me && (
              <label>
                {" · "}<input type="checkbox" checked={!p.disabled} disabled={!m.up} onChange={(e) => send(m, { type: "set_project_disabled", project: p.id, disabled: !e.target.checked })} /> Enabled
              </label>
            )}
          </div>
        )),
      )}
      <h3>Machines</h3>
      {machines.map((m) => (
        <div className="usage" key={m.name}>
          {m.name}{m.version && ` · ${m.version.version}`}{" · "}{versionStatus(m.up, m.version, m.outdated)}
        </div>
      ))}
      {machines.some((m) => !m.me) && <h3>Members</h3>}
      {machines.filter((m) => !m.me).map((m) => <Members key={m.name} m={m} />)}
      <h3>Usage</h3>
      {machines.map((m) =>
        ["claude", "codex"].map((harness) => (
          <UsageLine key={m.name + harness} u={m.usage.find((u) => u.harness === harness) ?? { harness, five_hour: null, weekly: null }} machine={m.name} />
        )),
      )}
    </div>
  );
}

// People sharing this machine's projects: add (the link shows once), change role, remove.
function Members({ m }: { m: Machine }) {
  const scopes = shareScopes(m.tree);
  const [name, setName] = useState("");
  const [role, setRole] = useState("watch");
  const [scope, setScope] = useState(0);
  const add = (ev: FormEvent) => {
    ev.preventDefault();
    const { kind, id } = scopes[scope];
    send(m, { type: "add_member", name: name.trim(), role, scope: { [kind]: id } });
    setName("");
  };
  return (
    <>
      {m.members.map((x) => (
        <div className="usage" key={x.name + JSON.stringify(x.scope)}>
          {`${machines.length > 1 ? `${m.name} · ` : ""}${x.name} · ${scopeLabel(m.tree, x.scope, m.list)} · `}
          <select value={x.role} disabled={!m.up} onChange={(e) => send(m, { type: "set_member", name: x.name, role: e.target.value })}>
            <option value="watch">watch</option>
            <option value="drive">drive</option>
          </select>{" "}
          <button disabled={!m.up} onClick={() => confirm(`Remove ${x.name}? Their link stops working${m.members.filter((y) => y.name === x.name).length > 1 ? ", in every chat they joined" : ""}.`) && send(m, { type: "set_member", name: x.name, role: null })}>
            Remove
          </button>
        </div>
      ))}
      {scopes.length > 0 && (
        <form onSubmit={add}>
          <input placeholder="Name" required maxLength={32} value={name} onChange={(e) => setName(e.target.value)} />
          <select value={role} onChange={(e) => setRole(e.target.value)} title="watch reads; drive also sends and answers cards">
            <option value="watch">watch</option>
            <option value="drive">drive</option>
          </select>
          <select value={scope} onChange={(e) => setScope(+e.target.value)}>
            {scopes.map((x, i) => <option key={x.id} value={i}>{x.label}</option>)}
          </select>
          <button disabled={!m.up}>{`Share${machines.length > 1 ? ` on ${m.name}` : ""}`}</button>
        </form>
      )}
    </>
  );
}

// The file's bytes as base64, for the JSON message.
const base64 = (f: File) =>
  new Promise<string>((done) => {
    const r = new FileReader();
    r.onload = () => done((r.result as string).split(",")[1]);
    r.readAsDataURL(f);
  });
const MAX_UPLOAD = 10 << 20; // the daemon refuses more per message

function Compose() {
  const [text, setText] = useState(sessionStorage.getItem("faden.draft") ?? "");
  sessionStorage.setItem("faden.draft", text); // a reload keeps the unsent message
  const [files, setFiles] = useState<File[]>([]);
  const [pick, setPick] = useState({ i: 0, closed: false }); // reset by every keystroke
  const picker = useRef<HTMLInputElement>(null);
  const add = (list: FileList | null | undefined) => list?.length && setFiles((fs) => [...fs, ...list]);
  // Files dropped anywhere on the page go with the next message.
  useEffect(() => {
    const over = (e: DragEvent) => e.preventDefault();
    const drop = (e: DragEvent) => {
      e.preventDefault();
      add(e.dataTransfer?.files);
    };
    addEventListener("dragover", over);
    addEventListener("drop", drop);
    return () => {
      removeEventListener("dragover", over);
      removeEventListener("drop", drop);
    };
  }, []);
  const submit = async (ev: FormEvent) => {
    ev.preventDefault();
    if (!s.current || (!text && !files.length)) return;
    if (files.reduce((n, f) => n + f.size, 0) > MAX_UPLOAD) return alert("Files over 10 MB in one message can't be sent.");
    const { m, id } = s.current;
    const cmd = !files.length && slash(text, id);
    if (cmd) return send(m, cmd), setText("");
    const data = await Promise.all(files.map(async (f) => ({ name: f.name, data: await base64(f) })));
    post(m, { type: "send", chat: id, id: crypto.randomUUID(), text, files: data }); // offline: waits in the outbox
    setText("");
    setFiles([]);
  };
  // An archived chat takes no messages: say so, and offer the way back instead of a dead box.
  const current = s.current;
  const info = current?.m.list.find((c) => c.id === current.id);
  const targets = current && info ? switchTargets(current.m.harnessSwitches, info.harness) : [];
  const switchAgent = (harness: string) => {
    if (current) send(current.m, { type: "switch_harness", chat: current.id, harness });
  };
  const agentSelect = info && !info.switching && targets.length > 0 && (
    <label className="agent-select">
      Agent
      <select value={info.harness} disabled={!current?.m.up || info.busy || info.waiting} onChange={(e) => switchAgent(e.currentTarget.value)}>
        {[info.harness, ...targets].map((harness) => <option key={harness} value={harness}>{harnessName(harness)}</option>)}
      </select>
    </label>
  );
  const rows = pick.closed ? [] : suggest(text, info?.commands);
  const at = Math.min(pick.i, rows.length - 1);
  const complete = (r: Suggestion) => setText(r.draft + " ");
  if (info?.archived) {
    const { m, id } = s.current!;
    return (
      <div className="banner">
        This chat is archived.
        <button disabled={!m.up} onClick={() => restore(m, id)}>Restore</button>
      </div>
    );
  }
  if (info && !info.running && !info.watch) {
    const { m, id } = s.current!;
    return (
      <div className="banner">
        This chat is stopped.
        <button disabled={!m.up} onClick={() => restore(m, id)}>Start</button>
      </div>
    );
  }
  // A mirror of a terminal session takes no messages either: they belong in that terminal.
  if (info?.watch) {
    const { m, id } = s.current!;
    return (
      <div className="banner">
        {info.handoff
          ? "Close this chat in Conductor. Faden will resume it here."
          : info.conductor
          ? info.running ? `Runs in Conductor on ${m.name}; read-only here.` : `Closed in Conductor on ${m.name}.`
          : info.running ? `Runs in a terminal on ${m.name}; read-only here.` : `Its terminal on ${m.name} has closed.`}
        {/* Reveal acts on the daemon's screen; only the first machine is this one. */}
        {m === machines[0] && (info.running || !info.conductor) && (
          <button disabled={!m.up} onClick={() => send(m, { type: "reveal", chat: id })}>
            {info.conductor ? "Show Conductor" : info.running ? "Show terminal" : "Open in terminal"}
          </button>
        )}
        {info.handoff && (
          <button className="secondary" disabled={!m.up} onClick={() => send(m, { type: "conductor_handoff", chat: id, cancel: true })}>
            Cancel takeover
          </button>
        )}
        {info.conductor && info.running && !info.handoff && (
          <>
            <button className="secondary" disabled={!m.up} onClick={() => send(m, { type: "conductor_handoff", chat: id, reveal: m === machines[0] })}>
              Take over
            </button>
            <button
              className="secondary"
              disabled={!m.up}
              onClick={() => confirm("Fork this conversation in the same workspace? Both chats will share the files.") && send(m, { type: "fork_conductor", chat: id })}
            >
              Fork into Faden
            </button>
          </>
        )}
        {!info.running && !info.handoff && (
          <button className="secondary" disabled={!m.up} onClick={() => send(m, { type: "take_over", chat: id })}>
            Continue here
          </button>
        )}
        {info.running && !info.conductor && (
          <button
            className="secondary"
            disabled={!m.up}
            onClick={() => confirm(`End ${info.harness} in its terminal and continue this session here?`) && send(m, { type: "take_over", chat: id, force: true })}
          >
            Take over now
          </button>
        )}
      </div>
    );
  }
  if (current?.m.me?.role === "watch") return <div className="banner">You are watching this chat: read-only.</div>;
  if (info?.switching || (info && !info.running)) {
    const status = info.running
      ? `Continuing in ${harnessName(info.switching)}…`
      : info.switching
        ? `Couldn’t continue in ${harnessName(info.switching)}.`
        : `${harnessName(info.harness)} has stopped.`;
    return (
      <div className="banner">
        <span role="status">{status}</span>
        {agentSelect}
        {info.switching && !info.running && (
          <button type="button" disabled={!current?.m.up} onClick={() => switchAgent(info.switching)}>
            {`Retry ${harnessName(info.switching)}`}
          </button>
        )}
      </div>
    );
  }
  // Next steps show once the agent is idle in its own worktree; the agent does the git work.
  const branch = current && info && !info.busy && !info.waiting && current.m.tree.workspaces.find((w: any) => w.id === info.workspace)?.branch;
  const steps = branch ? nextSteps(current.m.pullRequests[current.id], current.m.diffs[current.id]) : [];
  return (
    <>
      {steps.length > 0 && (
        <div className="banner next">
          <span>{branch}</span>
          {steps.map((st) => (
            <button key={st.label} type="button" className="secondary" disabled={!current!.m.up} title={st.text} onClick={() => post(current!.m, { type: "send", chat: current!.id, id: crypto.randomUUID(), text: st.text, files: [] })}>
              {st.label}
            </button>
          ))}
        </div>
      )}
      {files.length > 0 && (
        <div id="files">
          {files.map((f, i) => (
            <span key={i} className="file">
              {f.name}
              <button type="button" aria-label={`remove ${f.name}`} onClick={() => setFiles((fs) => fs.filter((_, j) => j !== i))}>
                ×
              </button>
            </span>
          ))}
        </div>
      )}
      {rows.length > 0 && (
        <div id="suggest" role="listbox" aria-label="commands">
          {rows.map((r, i) => (
            <div key={r.draft} id={`sug-${i}`} role="option" aria-selected={i === at} title={r.description} onMouseDown={(e) => (e.preventDefault(), complete(r))}>
              <b>{r.label}</b>
              {r.hint && <i>{r.hint}</i>}
              <span>{r.description}</span>
            </div>
          ))}
        </div>
      )}
      <form onSubmit={submit}>
        <button type="button" id="attach" aria-label="attach files" title="attach files" onClick={() => picker.current!.click()}>
          +
        </button>
        <input
          ref={picker}
          type="file"
          multiple
          hidden
          onChange={(e) => {
            add(e.target.files);
            e.target.value = ""; // picking the same file again still fires
          }}
        />
        <textarea
          id="message"
          placeholder={s.current && !s.current.m.up ? `${s.current.m.name} is offline; messages wait` : "Message, or /stop, /archive"}
          autoFocus
          rows={Math.min(8, text.split("\n").length)}
          value={text}
          onChange={(e) => (setText(e.target.value), setPick({ i: 0, closed: false }), current && typing(current.m, current.id))}
          aria-controls={rows.length ? "suggest" : undefined}
          aria-activedescendant={rows.length ? `sug-${at}` : undefined}
          onPaste={(e) => add(e.clipboardData.files)}
          // Enter sends, Shift+Enter breaks the line (and Enter that picks an IME candidate does nothing).
          onKeyDown={(e) => {
            if (rows.length) {
              const step = { ArrowDown: 1, ArrowUp: -1 }[e.key];
              if (step) return e.preventDefault(), setPick({ i: (at + step + rows.length) % rows.length, closed: false });
              if (e.key === "Escape") return setPick({ i: 0, closed: true });
              if ((e.key === "Tab" && !e.shiftKey) || (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing)) return e.preventDefault(), complete(rows[at]);
            }
            if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
              e.preventDefault();
              e.currentTarget.form!.requestSubmit();
            }
          }}
        />
        {info?.busy && (
          <button type="button" id="stop" aria-label="stop" title="stop the running turn" disabled={!s.current!.m.up} onClick={() => send(s.current!.m, { type: "interrupt", chat: s.current!.id })}>
            ■
          </button>
        )}
        {agentSelect}
      </form>
    </>
  );
}

// The favicon gets a dot, so a background tab shows the state: red needs you (an approval
// waits), amber working, grey reconnecting; none when all is idle.
const icon = document.querySelector<HTMLLinkElement>("link[rel=icon]")!;
const plain = icon.getAttribute("href")!;
function badge(chats: any[], down: boolean) {
  const color = chats.some((c) => c.waiting) ? "e5484d" : down ? "999" : chats.some((c) => c.busy) ? "f5a524" : "";
  const dot = color && `<circle cx='25' cy='25' r='6.5' fill='%23${color}' stroke='%23fff' stroke-width='2'/>`;
  const href = plain.replace("</svg>", `${dot}</svg>`);
  if (icon.getAttribute("href") !== href) icon.setAttribute("href", href);
}

export function App() {
  useSyncExternalStore(subscribe, getVersion);
  const down = machines.filter((m) => !m.up).map((m) => m.name);
  document.title = down.length ? `Faden (reconnecting ${down.join(", ")}…)` : "Faden";
  badge(machines.flatMap((m) => m.list), down.length > 0);
  // The sidebar is resizable (CSS resize); remember the width the user dragged it to.
  const nav = useRef<HTMLElement>(null);
  // A guest's join screen has no sidebar; it appears once they joined.
  const joining = machines.some((m) => isInvite(m.token));
  useEffect(() => {
    const el = nav.current;
    if (!el) return;
    el.style.width = localStorage.getItem("faden.nav") ?? "";
    const ro = new ResizeObserver(() => localStorage.setItem("faden.nav", el.style.width));
    ro.observe(el);
    return () => ro.disconnect();
  }, [joining]);
  // ⌘B tries the open chat's worktree on main, and undoes that when pressed again. ⌘B, as no Ardia menu item uses B (⌘R is reload, ⌘E Use Selection for Find).
  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      // Held keys auto-repeat: each repeat would toggle try/undo again, reloading main's UI each time.
      if (!e.metaKey || e.shiftKey || e.repeat || e.key !== "b") return;
      const m = s.current?.m;
      const chat = m?.list.find((c: any) => c.id === s.current!.id);
      const w = m?.tree.workspaces.find((x: any) => x.id === chat?.workspace);
      const t = m?.up && w?.branch && tryActions(m.tree, w)[0];
      if (t) e.preventDefault(), send(m, { type: "try", workspace: t.id });
    };
    addEventListener("keydown", key);
    return () => removeEventListener("keydown", key);
  }, []);
  const guest = machines.find((m) => isInvite(m.token));
  if (guest) return <Join m={guest} />;
  return (
    <>
      <nav ref={nav}>
        {machines.some((m) => !m.me) && <NewChat />}
        <Nav />
        <button className={`view${s.settings ? " on" : ""}`} onClick={showSettings}>Settings</button>
      </nav>
      <main>
        {s.settings ? (
          <Settings />
        ) : (
          <>
            <Board />
            <Log />
            <People />
            <Compose />
          </>
        )}
      </main>
      {s.diff && <DiffPanel key={s.diff.chat} panel={s.diff} />}
      {s.preview && <FilePreview key={s.preview.id} preview={s.preview} />}
    </>
  );
}
