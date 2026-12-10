# Faden

Run coding agents (Claude Code, Codex) on your machines, together.

    cargo run -- serve                      # daemon, ws://127.0.0.1:7777
    cargo build && target/debug/faden serve --replace &  # restart on a new build, even mid-turn; chats resume, pages reconnect
    cargo run -- new claude --cwd ~/code/x  # prints a chat id; name it with a second argument
    cargo run -- send <chat> "hello"
    cargo run -- watch <chat>

Web: `bun install` once, then `bun dev`, then open `http://localhost:3000/#token=$(cat ~/.faden/token)`.

Approvals: when a harness asks for permission, the web UI shows an Allow / Deny card (denied after 10
minutes). Claude in `auto` mode rarely asks (its classifier decides itself); `manual` asks for
anything not already allowed.
