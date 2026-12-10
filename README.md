# Faden

Run coding agents (Claude Code, Codex) on your machines, together.

    cargo run -- serve                      # daemon, ws://127.0.0.1:7777
    cargo build && target/debug/faden serve --replace &  # restart on a new build; chats resume, pages reconnect
    cargo run -- new claude --cwd ~/code/x  # prints a chat id
    cargo run -- send <chat> "hello"
    cargo run -- watch <chat>

Web: `bun web/index.html`, then open `http://localhost:3000/#token=$(cat ~/.faden/token)`.
