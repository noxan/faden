//! Conductor (conductor.build): the Claude sessions of its open workspaces, from its database.

use crate::claude::{Terminal, check_session_id};
use serde_json::Value;
use std::path::PathBuf;

/// What Conductor's sidebar shows: Claude sessions not closed or hidden, in workspaces not archived.
const QUERY: &str =
    "select s.claude_session_id as session, w.workspace_path as cwd, s.title as name
    from sessions s join workspaces w on s.workspace_id = w.id
    where w.state = 'ready' and s.agent_type = 'claude' and s.claude_session_id is not null
    and s.closed_at is null and coalesce(s.is_hidden, 0) = 0";

/// Conductor's open Claude sessions; none if it isn't installed.
pub fn sessions() -> Vec<Terminal> {
    let Some(db) = std::env::home_dir()
        .map(|h| h.join("Library/Application Support/com.conductor.app/conductor.db"))
        .filter(|db| db.is_file())
    else {
        return vec![];
    };
    // The sqlite3 CLI (part of macOS), read-only: no new dependency, and Conductor keeps writing.
    let out = std::process::Command::new("sqlite3")
        .arg("-readonly")
        .arg("-json")
        .arg(&db)
        .arg(QUERY)
        .output();
    match out {
        Ok(o) if o.status.success() => parse(&String::from_utf8_lossy(&o.stdout)),
        Ok(o) => {
            eprintln!(
                "faden: cannot read {}: {}",
                db.display(),
                String::from_utf8_lossy(&o.stderr).trim()
            );
            vec![]
        }
        Err(e) => {
            eprintln!("faden: cannot run sqlite3: {e}");
            vec![]
        }
    }
}

/// `sqlite3 -json` rows; it prints nothing at all for no rows.
fn parse(json: &str) -> Vec<Terminal> {
    let rows: Vec<Value> = serde_json::from_str(json).unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            let session = r["session"].as_str()?;
            // Ids end up in file names; the database is another app's to write.
            check_session_id(session).ok()?;
            Some(Terminal {
                session: session.into(),
                cwd: PathBuf::from(r["cwd"].as_str()?),
                name: r["name"].as_str().unwrap_or_default().into(),
                pid: 0,
                conductor: true,
            })
        })
        .collect()
}

/// Bring Conductor to the front.
// shortcut: doesn't open the session itself; use a Conductor deep link if one appears.
pub fn reveal() -> anyhow::Result<()> {
    let ok = std::process::Command::new("open")
        .args(["-a", "Conductor"])
        .status()?
        .success();
    anyhow::ensure!(ok, "cannot open Conductor");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_to_sessions() {
        assert!(parse("").is_empty());
        let rows = r#"[{"session":"a-1","cwd":"/w/x","name":"Fix it"},
            {"session":"../evil","cwd":"/w/y","name":"bad"},
            {"session":null,"cwd":"/w/z","name":"none"}]"#;
        let s = parse(rows);
        assert_eq!(s.len(), 1);
        assert_eq!(
            (s[0].session.as_str(), s[0].name.as_str()),
            ("a-1", "Fix it")
        );
        assert!(s[0].conductor);
    }
}
