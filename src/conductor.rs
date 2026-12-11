//! Conductor (conductor.build): the Claude and Codex sessions of its open workspaces, from its database.

use crate::claude::{Terminal, check_session_id};
use crate::proto::{ChatStatus, Harness};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;

/// What Conductor's sidebar shows: Claude and Codex sessions not closed or hidden, in workspaces not
/// archived. State and parent are read as Conductor's own sidebar and the agent tree read them:
/// a session's parent is the one that started it, or else the one that started its workspace.
const QUERY: &str = "select s.claude_session_id as session, s.agent_type as agent, w.workspace_path as cwd, s.title as name,
    (select p.claude_session_id from sessions p
        where p.id = coalesce(s.created_by_session_id, w.created_by_session_id)) as parent,
    -- waiting: a turn ended with background tasks still running
    s.status in ('working', 'waiting')
        or coalesce(json_array_length(json_extract(st.live_state, '$.backgroundTasks')), 0) > 0 as busy,
    s.status in ('needs_user_permission', 'needs_user_input', 'needs_plan_response')
        or coalesce(json_array_length(json_extract(st.live_state, '$.activeQuestions')), 0) > 0
        or json_extract(st.live_state, '$.activeUserInteraction') is not null
        or json_extract(st.live_state, '$.proposedPlan') is not null as waiting,
    coalesce(w.manual_status, w.derived_status) as status
    from sessions s join workspaces w on s.workspace_id = w.id
    left join session_state st on st.session_id = s.id
    where w.state = 'ready' and s.agent_type in ('claude', 'codex') and s.claude_session_id is not null
    and s.closed_at is null and coalesce(s.is_hidden, 0) = 0";

fn database() -> Option<PathBuf> {
    std::env::home_dir()
        .map(|h| h.join("Library/Application Support/com.conductor.app/conductor.db"))
}

/// Conductor's open sessions (a Codex thread id sits in `claude_session_id` too); none if it isn't installed.
pub fn sessions() -> Vec<Terminal> {
    let Some(db) = database().filter(|db| db.is_file()) else {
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

/// Positive confirmation of closure. A chat can disappear from the sidebar without closing.
pub fn closed_sessions(ids: &[String]) -> anyhow::Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let ids = ids
        .iter()
        .map(|id| {
            check_session_id(id)?;
            Ok(format!("'{id}'"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?
        .join(",");
    let db = database().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    let out = std::process::Command::new("sqlite3")
        .arg("-readonly")
        .arg(&db)
        .arg(format!(
            "select claude_session_id from sessions where claude_session_id in ({ids})
             group by claude_session_id having count(*) = count(closed_at)"
        ))
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "cannot check for closed Conductor chats: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8(out.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// `sqlite3 -json` rows; it prints nothing at all for no rows. Like the agent tree, a session in a
/// done or canceled workspace is left out unless it, or a session below it, is active.
fn parse(json: &str) -> Vec<Terminal> {
    let rows: Vec<Value> = serde_json::from_str(json).unwrap_or_default();
    let all: Vec<(Terminal, bool)> = rows
        .iter()
        .filter_map(|r| {
            let session = r["session"].as_str()?;
            // Ids end up in file names; the database is another app's to write.
            check_session_id(session).ok()?;
            Some(Terminal {
                harness: match r["agent"].as_str() {
                    Some("codex") => Harness::Codex,
                    _ => Harness::Claude,
                },
                session: session.into(),
                cwd: PathBuf::from(r["cwd"].as_str()?),
                name: r["name"].as_str().unwrap_or_default().into(),
                pid: 0,
                conductor: true,
                parent: r["parent"]
                    .as_str()
                    .filter(|p| *p != session)
                    .map(Into::into),
                busy: r["busy"] == 1,
                waiting: r["waiting"] == 1,
                status: r["status"].as_str().and_then(status),
            })
            .map(|t| {
                let done = matches!(t.status, Some(ChatStatus::Done | ChatStatus::Canceled));
                (t, done)
            })
        })
        .collect();
    let mut keep: HashSet<String> = all
        .iter()
        .filter(|(t, done)| !done || t.busy || t.waiting)
        .map(|(t, _)| t.session.clone())
        .collect();
    // Each pass keeps the parents of what is kept, until no ancestor is left to add.
    loop {
        let before = keep.len();
        for (t, _) in &all {
            if keep.contains(&t.session)
                && let Some(p) = &t.parent
            {
                keep.insert(p.clone());
            }
        }
        if keep.len() == before {
            break;
        }
    }
    all.into_iter()
        .map(|(t, _)| t)
        .filter(|t| keep.contains(&t.session))
        .collect()
}

/// Conductor's workspace status as faden's; none for one faden doesn't know.
fn status(s: &str) -> Option<ChatStatus> {
    Some(match s {
        "backlog" | "todo" => ChatStatus::Backlog,
        "in-progress" => ChatStatus::InProgress,
        "in-review" => ChatStatus::InReview,
        "done" => ChatStatus::Done,
        "canceled" | "cancelled" => ChatStatus::Canceled,
        _ => return None,
    })
}

/// Open the chat of Claude session `session` in Conductor, through its deep link.
pub fn reveal(session: &str) -> anyhow::Result<()> {
    // Also keeps the id safe to put in the query below.
    check_session_id(session)?;
    let db = database().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    let out = std::process::Command::new("sqlite3")
        .arg("-readonly")
        .arg("-separator")
        .arg("&session=")
        .arg(&db)
        .arg(format!(
            "select workspace_id, id from sessions where claude_session_id = '{session}' limit 1"
        ))
        .output()?;
    let ids = String::from_utf8_lossy(&out.stdout);
    let ids = ids.trim();
    anyhow::ensure!(
        out.status.success() && !ids.is_empty(),
        "chat not found in Conductor"
    );
    let ok = std::process::Command::new("open")
        .arg(format!("conductor://workspace?id={ids}"))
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
        let rows = r#"[{"session":"a-1","agent":"codex","cwd":"/w/x","name":"Fix it","parent":"p-1","busy":1,"waiting":0},
            {"session":"../evil","cwd":"/w/y","name":"bad"},
            {"session":null,"cwd":"/w/z","name":"none"}]"#;
        let s = parse(rows);
        assert_eq!(s.len(), 1);
        assert_eq!(
            (s[0].session.as_str(), s[0].name.as_str()),
            ("a-1", "Fix it")
        );
        assert!(s[0].conductor && s[0].busy && !s[0].waiting);
        assert!(matches!(s[0].harness, Harness::Codex));
        assert_eq!(s[0].parent.as_deref(), Some("p-1"));
        assert_eq!(s[0].status, None);
    }

    #[test]
    fn statuses() {
        assert_eq!(status("backlog"), Some(ChatStatus::Backlog));
        assert_eq!(status("in-progress"), Some(ChatStatus::InProgress));
        assert_eq!(status("in-review"), Some(ChatStatus::InReview));
        assert_eq!(status("done"), Some(ChatStatus::Done));
        assert_eq!(status("canceled"), Some(ChatStatus::Canceled));
        assert_eq!(status("archived"), None);
        let rows = r#"[{"session":"a","cwd":"/a","status":"in-review"}]"#;
        assert_eq!(parse(rows)[0].status, Some(ChatStatus::InReview));
    }

    #[test]
    fn done_shows_only_while_it_or_one_below_is_active() {
        let rows = r#"[{"session":"top","cwd":"/a","status":"done"},
            {"session":"mid","cwd":"/b","parent":"top","status":"done"},
            {"session":"live","cwd":"/c","parent":"mid","status":"done","busy":1},
            {"session":"idle","cwd":"/d","status":"done"},
            {"session":"open","cwd":"/e","status":"in-progress"}]"#;
        let kept: Vec<String> = parse(rows).into_iter().map(|t| t.session).collect();
        assert_eq!(kept, ["top", "mid", "live", "open"]);
    }
}
