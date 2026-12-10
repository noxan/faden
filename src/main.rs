mod claude;
mod event;

use std::io::{BufRead, Write};

/// Step 2: replay a captured Claude stream from stdin as Faden events (JSONL).
/// `faden < claude-raw.jsonl`. Spawning the harness comes next.
fn main() {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        for ev in claude::parse_line(&line.expect("read stdin")) {
            writeln!(
                out,
                "{}",
                serde_json::to_string(&ev).expect("serialize event")
            )
            .expect("write stdout");
        }
    }
}
