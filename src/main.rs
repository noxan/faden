mod claude;
mod codex;
mod event;

use clap::{Parser, Subcommand, ValueEnum};
use event::Event;
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Faden: run coding agents on your machines, together")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Send one message to a harness and print its events as JSONL.
    Run {
        harness: Harness,
        message: String,
        /// Resume this session instead of starting a new one.
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
}

#[derive(Clone, ValueEnum)]
enum Harness {
    Claude,
    Codex,
}

fn print(ev: Event) {
    println!("{}", serde_json::to_string(&ev).expect("serialize event"));
}

#[tokio::main]
async fn main() {
    let Cmd::Run {
        harness,
        message,
        session,
        model,
        cwd,
    } = Cli::parse().cmd;
    let mut failed = false;
    let emit = |ev: Event| {
        failed |= matches!(ev, Event::Error { .. });
        print(ev);
    };
    let res = match harness {
        Harness::Claude => {
            claude::run_turn(session.as_deref(), model.as_deref(), &cwd, &message, emit).await
        }
        Harness::Codex => {
            codex::run_turn(session.as_deref(), model.as_deref(), &cwd, &message, emit).await
        }
    };
    if let Err(e) = res {
        print(Event::Error {
            message: format!("{e:#}"),
        });
        failed = true;
    }
    if failed {
        std::process::exit(1);
    }
}
