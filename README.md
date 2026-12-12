# Faden

Run coding agents (Claude Code, Codex) on your machines, together.

    cargo run -- serve                      # daemon, ws://127.0.0.1:7777
    cargo build && target/debug/faden install   # macOS: run it under launchd (at login, restarted on exit, keychain works)
    cargo build && target/debug/faden serve --replace   # restart on a new build, even mid-turn; installed: launchd restarts it, else it detaches
    cargo run -- new claude --cwd ~/code/x  # prints a chat id; name it with a second argument
    cargo run -- send <chat> "hello"
    cargo run -- watch <chat>

Claude Code and Codex sessions open in a terminal on the daemon's machine or in Conductor show up
automatically as read-only chats. On an open Conductor chat, **Take over** resumes it here once you
close it in Conductor. **Fork into Faden** starts a separate conversation with the same history and
workspace files.

For an idle or stopped chat managed by Faden, choose a harness from the composer's **Agent** dropdown
or use the switch action in the chat's sidebar menu. The new session starts in the same worktree with the
recorded conversation and tool results from the Faden log. Queued messages stay queued and the next
turn runs in the selected harness.

Sub-agents: an agent's `spawn` tool starts a chat in its own worktree, shown under it, which merges its
own work and reports back. With `peer` the new chat is top-level instead, reports to no one and waits
for you. `faden detach <chat>` ("Make top-level" in the sidebar's right-click menu) makes an existing
sub-agent top-level; it keeps its worktree and history.

Names: a chat is titled from its first message; retitle it with `faden rename <chat> <name>`, by
right-clicking it in the web sidebar, or let its agent do it. A chat alone in its worktree takes its
branch along if the branch was named after it, and the other way round: `git branch -m` there is
picked up when a turn ends.

Session status: Backlog, In progress, In review, Done, or Canceled. Set an override from the
sidebar's right-click Status submenu or `faden status <chat> in-review`.
Choose Automatic or run `faden status <chat> --automatic` to follow the latest agent status again.
The sidebar filter and PR lookup use the displayed status. In Automatic mode, Backlog moves to
In progress when a turn starts. Claude and Codex can report their own status with the Faden MCP tool
`set_status` (for example, `{"status":"in_review"}`). Status and overrides survive daemon restarts.
Done and Canceled are workflow labels. Use Stop to interrupt a turn and Archive to retire a chat.

GitHub pull requests: an In review session shows its branch's PR number and GitHub's review
status in the sidebar, linked to the PR. Install `gh` on the daemon machine and run `gh auth login`
as the daemon user. Faden checks GitHub when the session enters review and refreshes the result
about every 30 seconds.

Try on main: `faden try <chat>` makes the repo's main checkout show that chat's worktree exactly (its
HEAD, uncommitted and untracked changes) so you can build it there; run it again to refresh, and
`faden try <chat> --undo` puts main back (branch, edits and all). Main's own edits are stashed meanwhile;
edits made on main while trying block the undo until committed or discarded. The web sidebar has the same
as "Try on main" / "Undo" (⌘B on the open chat toggles); a try refreshes by itself when a turn in its worktree ends.

Web: `bun install` once, then `bun dev`, then open `http://localhost:3000/#token=$(cat ~/.faden/token)`.
Click a local Markdown link or image in an agent reply to preview it. Relative paths start in
the chat's working directory. Faden reads the file on the chat's machine and previews images
and UTF-8 text up to 10 MiB. Other files within that limit can be downloaded. Only files in project
folders and files dropped into the chat are readable unless `{"preview_any_file": true}` is in `~/.faden/settings.json`.

Versions follow semver and are bumped by hand in `Cargo.toml` in the commit that lands the change.
Breaking protocol or CLI changes bump the major version, or the minor version while at 0.x. Features
bump the minor version and fixes bump the patch version. `faden --version` includes the build commit
and a `-dirty` suffix if the checkout had changes. Settings shows each daemon's version and how many
commits it lacks from the local default branch in its build checkout. This uses local Git data, so a
stale checkout can show `latest` and an unavailable checkout produces `unknown`.

Other machines (Iroh, end-to-end encrypted, direct where the network allows, else via a relay).
Off by default; turn it on with `{"iroh": true}` in `~/.faden/settings.json`. Then on the daemon's machine `faden ticket`; on yours `faden connect <id> [--relay <url>] --local 7791`, then
open the web UI with `#d=box:7791:<that machine's token>`. The ticket is an address, not a secret;
the token is. `/mcp` is not reachable this way. The default relay is n0's public EU one,
`https://euc1-1.relay.n0.iroh.link` ("for development and testing"; no trailing dot, which WebKit
rejects); set your own with `{"relay": "https://relay.example.com"}` in `~/.faden/settings.json`. Build without it: `cargo build --no-default-features`.

Members (several people, one machine): `faden member add Bob --role drive --project <id>` (or
`--workspace <id>`; `faden member ls` lists ids) prints Bob's link, `#d=Bob:<port>:<token>`; open it
in another browser profile. With Iroh on it prints a link for the hosted page instead,
`https://www.noxan.net/faden/#d=Bob:iroh:<endpoint id>:<token>:<relay, URI-encoded>`. Members see only the chats in that project or workspace. **watch**
reads; **drive** also sends, stops turns and answers cards. Members never create, archive or
rename chats, edit settings or reach `/mcp`. `faden member role Bob watch` and
`faden member kick Bob` act at once; a kick drops Bob's queued messages. Messages show their
author, and in a shared chat the agent reads each one as `[Name]: `, everyone's (the owner's
included; the owner's name is `"name"` in settings.json, else `$USER`). Only the token's hash is
kept. Members may connect over Iroh. **A drive member can steer an unsandboxed agent
into anything the agent can do, minting members or reading the owner's token included**: share
drive only with people you'd hand your shell, until drive shares get a sandbox.

Per-chat links: the owner's **Share** button on an open chat makes a watch or drive link for that chat
and its sub-agents (this deviates from the spec's "no per-chat sharing"). A guest opens it, signs in
with GitHub (device flow, run by the daemon; only their login is kept, as their member name), and
gets a member token in their address bar. Links work until they expire (7 days) or the owner
revokes them; a guest who already joined stays until `faden member kick <login>` or Settings →
Members removes them (every chat share of that name at once). Invite state is `invites.json`
beside `members.json`; the link's secret is only stored as a hash.

Approvals: when a harness asks for permission, the web UI shows an Allow / Deny card (denied after 10
minutes). Claude in `auto` mode rarely asks (its classifier decides itself); `manual` asks for
anything not already allowed. Faden-managed Codex chats use the daemon user's filesystem and
network permissions, with Codex shell approval prompts disabled.

Security: `~/.faden/token` is the human's key to everything (CLI, web UI, approvals); keep it out
of shared links. Each harness gets its own token instead, good only for its chat's `spawn`,
`notify_parent`, `rename`, `set_status` and `todos`, passed in a 0600 file rather than on the command line. A Codex chat
can only start Codex sub-agents. Claude chats are told not to read `~/.faden/token`, but that is
a speed bump: **an unsandboxed agent running as your user can read the token and do anything you
can, including answering its own approvals**, as can one that edits Faden's own code. Approvals
guard against a mistaken agent, not a hostile one; for that, sandbox it or run it as another user.
Also accepted: another local user who grabs the port while the daemon restarts sees the token.
Clients send the token as a WebSocket subprotocol, not in the URL, so this web UI and CLI need a
daemon from the same build: after pulling, run `faden serve --replace` (it still stops an older
daemon); open pages reconnect by themselves. The old token keeps working. A web UI served from
elsewhere (e.g. `tailscale serve`) needs its origin in `~/.faden/settings.json`:
`{"allowed_origins": ["https://box.tailnet.ts.net"]}`. On a multi-user Linux machine, older
daemons showed the token to other users in `ps`: stop the daemon, delete `~/.faden/token`,
start it, and reopen the web UI with the new token.
