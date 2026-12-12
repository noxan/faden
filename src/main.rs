mod claude;
mod client;
mod codex;
mod conductor;
mod daemon;
mod diff;
mod event;
mod github;
mod handoff;
mod install;
mod invite;
mod mcp;
mod members;
mod proto;
#[cfg(feature = "iroh")]
mod remote;
mod tree;
mod trial;
mod version;

use clap::{Parser, Subcommand};
use members::{Role, Scope};
use proto::{ChatStatus, Harness};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Faden: run coding agents on your machines, together", version = version::VERSION)]
struct Cli {
    /// Daemon port.
    #[arg(long, global = true, default_value_t = daemon::PORT)]
    port: u16,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon: owns agent processes; clients connect over a local WebSocket.
    Serve {
        /// Take over from a running daemon now, detached; its chats, interrupted turns included, resume here.
        #[arg(long)]
        replace: bool,
        /// Set by --replace on the copy it starts; an env var would leak into harnesses.
        #[arg(long, hide = true)]
        detached: bool,
    },
    /// Start a chat (one harness process) and print its id.
    New {
        harness: Harness,
        /// What humans call the chat, e.g. fix-login; the daemon picks one if left out.
        name: Option<String>,
        /// Resume this harness session instead of starting a new one.
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Claude's --permission-mode (ignored for Codex).
        #[arg(long, default_value = "auto")]
        permission_mode: String,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        /// Start as a sub-agent of this chat.
        #[arg(long)]
        parent: Option<String>,
        /// Mirror --session read-only (it runs elsewhere, e.g. a terminal). The daemon already
        /// mirrors every Claude Code session open in a terminal here.
        #[arg(long, requires = "session")]
        watch: bool,
    },
    /// Run the daemon as a launchd agent: at login, restarted on exit, in your GUI session
    /// (where harnesses can read their keychain logins). `serve --replace` then restarts it.
    Install,
    /// Stop the launchd agent and remove it.
    Uninstall,
    /// Open the web UI (dev server on :3000) in the browser, signed in as you.
    Open,
    /// List chats.
    Ls,
    /// Print the latest Claude and Codex rate-limit usage, one JSON line per harness.
    Usage,
    /// Manage repos: `faden repo add <path>`.
    Repo {
        #[command(subcommand)]
        cmd: RepoCmd,
    },
    /// Archive an idle chat; also drops a clean sub-agent worktree and merged branch.
    Rm {
        chat: String,
        /// Archive even if its worktree has uncommitted or unmerged work.
        #[arg(long)]
        force: bool,
    },
    /// Make a sub-agent top-level: it stops reporting to its parent.
    Detach { chat: String },
    /// Retitle a chat; a branch named after it follows.
    Rename { chat: String, name: String },
    /// Override a chat's work status.
    Status {
        chat: String,
        #[arg(required_unless_present = "automatic")]
        status: Option<ChatStatus>,
        /// Clear the override and follow the agent's status.
        #[arg(long, conflicts_with = "status")]
        automatic: bool,
    },
    /// Show a chat's workspace (HEAD, edits, untracked files) on its repo's main checkout, to
    /// build it there; run again to refresh. `--undo` puts main back as it was.
    Try {
        chat: String,
        #[arg(long)]
        undo: bool,
    },
    /// Send a message to a chat and print its turn.
    Send { chat: String, message: String },
    /// Edit a chat's todo list as a human; the agent is told with its next message.
    /// OP is JSON, e.g. '{"kind":"add","title":"x"}' (also rename, status, delete, assign).
    Todo { chat: String, op: String },
    /// Print this daemon's Iroh address, for `faden connect` on another machine.
    #[cfg(feature = "iroh")]
    Ticket,
    /// Forward a local port to a remote daemon over Iroh; point the web UI or CLI at it.
    #[cfg(feature = "iroh")]
    Connect {
        /// The remote daemon's id, from `faden ticket` there.
        id: String,
        /// The remote daemon's relay, if it uses its own.
        #[arg(long)]
        relay: Option<String>,
        /// Local port to listen on.
        #[arg(long, default_value_t = 7791)]
        local: u16,
    },
    /// Share a project or workspace with another person on this machine.
    Member {
        #[command(subcommand)]
        cmd: MemberCmd,
    },
    /// Print a chat's events, then follow live.
    Watch {
        chat: String,
        /// Only events after this seq (0 = whole history).
        #[arg(long, default_value_t = 0)]
        after: u64,
    },
}

#[derive(Subcommand)]
enum MemberCmd {
    /// Add a member and print their web UI link (it holds their token: send it privately).
    Add {
        /// Shown to others and to the agent as `[name]: `.
        name: String,
        #[arg(long)]
        role: Role,
        #[arg(
            long,
            conflicts_with = "workspace",
            required_unless_present = "workspace"
        )]
        project: Option<String>,
        #[arg(long)]
        workspace: Option<String>,
    },
    /// List members, then the project and workspace ids to share.
    Ls,
    /// Change a member's role; it applies at once.
    Role { name: String, role: Role },
    /// Remove a member: their link stops working and their queued messages are dropped.
    Kick { name: String },
}

#[derive(Subcommand)]
enum RepoCmd {
    /// Add a git repo; it becomes a project with a "main" workspace.
    Add {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let port = cli.port;
    let res = match cli.cmd {
        Cmd::Serve { replace, detached } => daemon::serve(port, replace, detached).await,
        Cmd::New {
            harness,
            name,
            session,
            model,
            permission_mode,
            cwd,
            parent,
            watch,
        } => {
            client::new(
                port,
                harness,
                name.unwrap_or_default(),
                session,
                model,
                permission_mode,
                cwd,
                parent,
                watch,
            )
            .await
        }
        Cmd::Install => install::install(port),
        Cmd::Uninstall => install::uninstall(port),
        Cmd::Open => client::open(port),
        Cmd::Ls => client::ls(port).await,
        Cmd::Usage => client::usage(port).await,
        Cmd::Repo {
            cmd: RepoCmd::Add { path },
        } => client::repo_add(port, path).await,
        Cmd::Rm { chat, force } => client::rm(port, chat, force).await,
        Cmd::Detach { chat } => client::detach(port, chat).await,
        Cmd::Rename { chat, name } => client::rename(port, chat, name).await,
        Cmd::Status { chat, status, .. } => client::set_status(port, chat, status).await,
        Cmd::Try { chat, undo } => client::try_on_main(port, chat, undo).await,
        Cmd::Send { chat, message } => match client::send(port, chat, message).await {
            Ok(true) => std::process::exit(1), // the turn failed; its error was printed
            other => other.map(|_| ()),
        },
        Cmd::Todo { chat, op } => match serde_json::from_str(&op) {
            Ok(op) => client::todo(port, chat, op).await,
            Err(e) => Err(anyhow::anyhow!("bad op: {e}")),
        },
        Cmd::Member { cmd } => match cmd {
            MemberCmd::Add {
                name,
                role,
                project,
                workspace,
            } => {
                let scope = match (project, workspace) {
                    (Some(p), _) => Scope::Project(p),
                    (None, w) => Scope::Workspace(w.unwrap_or_default()),
                };
                client::member_add(port, name, role, scope).await
            }
            MemberCmd::Ls => client::member_ls(port).await,
            MemberCmd::Role { name, role } => client::member_set(port, name, Some(role)).await,
            MemberCmd::Kick { name } => client::member_set(port, name, None).await,
        },
        Cmd::Watch { chat, after } => client::watch(port, chat, after).await,
        #[cfg(feature = "iroh")]
        Cmd::Ticket => {
            daemon::load_settings().and_then(|s| remote::ticket(port, s.relay.as_deref()))
        }
        #[cfg(feature = "iroh")]
        Cmd::Connect { id, relay, local } => remote::connect(id, relay, local).await,
    };
    if let Err(e) = res {
        eprintln!("faden: {e:#}");
        std::process::exit(1);
    }
}
