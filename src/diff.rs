//! Lines changed in a chat's folder: counts for the sidebar, one file's patch for the panel.
//! A worktree counts its whole branch (vs the merge-base with the default branch) plus
//! uncommitted and untracked work; a main checkout only the uncommitted part.

use crate::proto::{DiffFile, DiffStat, DiffView};
use crate::tree::git;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

/// Lines of one file's patch sent to clients.
const MAX_LINES: usize = 2000;

/// Latest stats per chat, filled by `refresh`, read by the chat list.
// ponytail: process-wide, keyed by chat id; stale entries of removed chats are tiny.
static STATS: Mutex<Option<HashMap<String, DiffStat>>> = Mutex::new(None);

pub fn stat_of(chat: &str) -> Option<DiffStat> {
    STATS.lock().unwrap().as_ref()?.get(chat).copied()
}

/// Recompute and store `chat`'s stats; true when they changed.
pub fn refresh(chat: &str, dir: &Path, branched: bool) -> bool {
    let new = files(dir, branched).ok().map(|f| DiffStat {
        added: f.iter().map(|f| f.added).sum(),
        removed: f.iter().map(|f| f.removed).sum(),
    });
    let mut all = STATS.lock().unwrap();
    let all = all.get_or_insert_default();
    let old = match new {
        Some(s) => all.insert(chat.into(), s),
        None => all.remove(chat),
    };
    old != new
}

/// What to diff the working tree against.
fn base(dir: &Path, branched: bool) -> String {
    if branched {
        for b in crate::version::branches(dir) {
            if let Ok(m) = git(dir, &["merge-base", "HEAD", &format!("refs/heads/{b}")]) {
                return m;
            }
        }
    }
    "HEAD".into()
}

/// Changed files with counts; binary files are left out. Errors when `dir` isn't a git repo.
pub fn files(dir: &Path, branched: bool) -> Result<Vec<DiffFile>, String> {
    let base = base(dir, branched);
    let out = git(dir, &["diff", "--numstat", "-z", "-M", &base, "--"])?;
    let mut files = parse_numstat(&out);
    for path in untracked(dir)? {
        // ponytail: reads whole files; a huge untracked file costs a read per refresh.
        if let Ok(bytes) = std::fs::read(dir.join(&path))
            && !bytes.contains(&0)
        {
            let added = bytes.iter().filter(|b| **b == b'\n').count() as u64
                + u64::from(!bytes.is_empty() && !bytes.ends_with(b"\n"));
            files.push(DiffFile {
                path,
                added,
                removed: 0,
            });
        }
    }
    Ok(files)
}

fn untracked(dir: &Path) -> Result<Vec<String>, String> {
    let out = git(dir, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    Ok(out
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect())
}

/// `git diff --numstat -z`: `added\tremoved\tpath\0`, or `added\tremoved\t\0old\0new\0` for a
/// rename (the new path counts). Binary files show `-` and are skipped.
pub fn parse_numstat(out: &str) -> Vec<DiffFile> {
    let mut parts = out.split('\0').filter(|p| !p.is_empty());
    let mut files = vec![];
    while let Some(entry) = parts.next() {
        let mut f = entry.splitn(3, '\t');
        let (Some(a), Some(r), path) = (f.next(), f.next(), f.next().unwrap_or("")) else {
            continue;
        };
        let path = if path.is_empty() {
            parts.next(); // old name
            parts.next().unwrap_or("")
        } else {
            path
        };
        if let (Ok(added), Ok(removed)) = (a.parse(), r.parse()) {
            files.push(DiffFile {
                path: path.into(),
                added,
                removed,
            });
        }
    }
    files
}

/// The panel's data: the file list, and `file`'s unified diff when asked for.
pub fn view(dir: &Path, branched: bool, file: Option<&str>) -> Result<DiffView, String> {
    let files = files(dir, branched)?;
    let mut patch = None;
    let mut truncated = false;
    if let Some(file) = file.filter(|f| files.iter().any(|x| x.path == *f)) {
        let text = if untracked(dir)?.iter().any(|p| p == file) {
            let body = std::fs::read_to_string(dir.join(file)).map_err(|e| e.to_string())?;
            let n = body.lines().count();
            let plus: Vec<String> = body.lines().map(|l| format!("+{l}")).collect();
            format!("new file {file}\n@@ -0,0 +1,{n} @@\n{}", plus.join("\n"))
        } else {
            git(dir, &["diff", "-M", &base(dir, branched), "--", file])?
        };
        let mut lines = text.lines();
        let kept: Vec<&str> = lines.by_ref().take(MAX_LINES).collect();
        truncated = lines.next().is_some();
        patch = Some(kept.join("\n"));
    }
    Ok(DiffView {
        files,
        patch,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_skips_binaries_and_follows_renames() {
        let out =
            "3\t1\tsrc/a.rs\0-\t-\timg.png\x000\t0\t\x00old.txt\x00new.txt\x0012\t0\tb c.rs\0";
        let got: Vec<_> = parse_numstat(out)
            .into_iter()
            .map(|f| (f.path, f.added, f.removed))
            .collect();
        assert_eq!(
            got,
            [
                ("src/a.rs".into(), 3, 1),
                ("new.txt".into(), 0, 0),
                ("b c.rs".into(), 12, 0)
            ]
        );
        assert!(parse_numstat("").is_empty());
    }

    #[test]
    fn a_worktree_counts_its_branch_and_untracked_files() {
        let tmp = std::env::temp_dir().join(format!("faden-diff-{}", std::process::id()));
        let (repo, wt) = (tmp.join("repo"), tmp.join("wt"));
        std::fs::create_dir_all(&repo).unwrap();
        let g = |d: &Path, a: &[&str]| {
            git(
                d,
                &[&["-c", "user.name=t", "-c", "user.email=t@t"], a].concat(),
            )
            .unwrap()
        };
        g(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f.txt"), "a\nb\n").unwrap();
        g(&repo, &["add", "."]);
        g(&repo, &["commit", "-qm", "init"]);
        g(
            &repo,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("g.txt"), "committed\n").unwrap();
        g(&wt, &["add", "."]);
        g(&wt, &["commit", "-qm", "g"]);
        std::fs::write(wt.join("f.txt"), "a\nb\nx\n").unwrap();
        std::fs::write(wt.join("new.txt"), "1\n2\n3\n").unwrap();
        std::fs::write(wt.join("bin"), [0u8, 1]).unwrap();

        assert!(refresh("c", &wt, true));
        assert_eq!(
            stat_of("c"),
            Some(DiffStat {
                added: 5,
                removed: 0
            })
        );
        assert!(!refresh("c", &wt, true), "unchanged");
        // Main only counts what isn't committed: here nothing on the branch counts.
        assert!(refresh("m", &wt, false));
        assert_eq!(
            stat_of("m"),
            Some(DiffStat {
                added: 4,
                removed: 0
            })
        );

        let v = view(&wt, true, Some("new.txt")).unwrap();
        assert_eq!(v.files.len(), 3);
        assert!(v.patch.unwrap().ends_with("+1\n+2\n+3"));
        let v = view(&wt, true, Some("f.txt")).unwrap();
        assert!(v.patch.unwrap().contains("+x") && !v.truncated);
        assert!(
            view(&wt, true, Some("../etc/passwd"))
                .unwrap()
                .patch
                .is_none()
        );
        assert!(view(&tmp, true, None).is_err(), "not a repo");
        std::fs::remove_dir_all(tmp).unwrap();
    }
}
