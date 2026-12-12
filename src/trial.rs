//! Try a worktree on main: the main checkout takes the worktree's exact state (HEAD, edits and
//! untracked files) so a human can build it there; undo puts main back. Plain functions on
//! paths, so they work without the daemon.

use crate::tree::{Trial, git, git_env};
use std::path::Path;

const DIRTY: &str = "main has edits made while trying; commit or discard them first";

fn dirty(dir: &Path) -> Result<bool, String> {
    Ok(!git(dir, &["status", "--porcelain"])?.is_empty())
}

/// A commit of `wt`'s working tree (untracked files included, ignored ones not) on its HEAD,
/// made through a temp index so `wt`'s own index and files stay untouched.
fn snapshot(wt: &Path, name: &str) -> Result<String, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let idx = std::env::temp_dir().join(format!("faden-try-{}-{nanos}", std::process::id()));
    let idx_s = idx.to_str().ok_or("non-utf8 temp path")?;
    let env = [
        ("GIT_INDEX_FILE", idx_s),
        ("GIT_AUTHOR_NAME", "faden"),
        ("GIT_AUTHOR_EMAIL", "faden@localhost"),
        ("GIT_COMMITTER_NAME", "faden"),
        ("GIT_COMMITTER_EMAIL", "faden@localhost"),
    ];
    let res = (|| {
        git_env(wt, &["read-tree", "HEAD"], &env)?;
        git_env(wt, &["add", "-A"], &env)?;
        let tree = git_env(wt, &["write-tree"], &env)?;
        let msg = format!("faden try {name}");
        git_env(wt, &["commit-tree", &tree, "-p", "HEAD", "-m", &msg], &env)
    })();
    let _ = std::fs::remove_file(&idx);
    res
}

/// Show `wt`'s state in `main`. `cur` is main's trial so far; returns the one now in effect.
pub fn try_on(
    main: &Path,
    wt: &Path,
    id: &str,
    name: &str,
    cur: Option<Trial>,
) -> Result<Trial, String> {
    let sha = snapshot(wt, name)?;
    let first = cur.is_none();
    let trial = match cur {
        Some(t) => {
            if dirty(main)? {
                return Err(DIRTY.into());
            }
            Trial {
                workspace: id.into(),
                ..t
            }
        }
        None => {
            let back = git(main, &["symbolic-ref", "--short", "-q", "HEAD"])
                .or_else(|_| git(main, &["rev-parse", "HEAD"]))?;
            let stash = if dirty(main)? {
                git(main, &["stash", "push", "-u", "-m", "faden try"])?;
                Some(git(main, &["rev-parse", "stash@{0}"])?)
            } else {
                None
            };
            Trial {
                workspace: id.into(),
                base: git(main, &["rev-parse", "HEAD"])?,
                back,
                stash,
            }
        }
    };
    if let Err(e) = git(main, &["checkout", "--detach", &sha]) {
        // A first try is rolled back (main is clean at `back`); a re-try leaves main as it was.
        if first {
            let _ = restore(main, &trial);
        }
        return Err(e);
    }
    Ok(trial)
}

/// Put main back as `t` found it. Returns a note if the stash entry was kept.
pub fn undo(main: &Path, t: &Trial) -> Result<Option<String>, String> {
    if dirty(main)? {
        return Err(DIRTY.into());
    }
    restore(main, t)
}

/// Whether all `main` shows for `t` is in `t.back` now: the try holds no uncommitted edits and
/// its commit, and `branch` while it exists, are ancestors of `t.back`, and its commit was not
/// already in main when first tried (a branch without commits of its own stays tried).
pub fn merged(main: &Path, t: &Trial, branch: &str) -> bool {
    let is_anc = |c: &str, of: &str| git(main, &["merge-base", "--is-ancestor", c, of]).is_ok();
    let anc = |c: &str| is_anc(c, &t.back);
    let tree = |c: &str| git(main, &["rev-parse", &format!("{c}^{{tree}}")]).ok();
    let head = format!("refs/heads/{branch}");
    tree("HEAD").is_some_and(|h| tree("HEAD~1") == Some(h))
        && anc("HEAD~1")
        && !is_anc("HEAD~1", &t.base)
        && (git(main, &["rev-parse", "--verify", "-q", &head]).is_err() || anc(&head))
}

fn restore(main: &Path, t: &Trial) -> Result<Option<String>, String> {
    git(main, &["checkout", &t.back])?;
    let Some(sha) = &t.stash else { return Ok(None) };
    if git(main, &["rev-parse", "stash@{0}"]).as_deref() == Ok(sha) {
        git(main, &["stash", "pop", "--index"])?;
        Ok(None)
    } else {
        git(main, &["stash", "apply", "--index", sha])?;
        Ok(Some(format!(
            "main's own edits are back; stash {sha} was kept"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn w(dir: &Path, f: &str, s: &str) {
        fs::write(dir.join(f), s).unwrap();
    }
    fn r(dir: &Path, f: &str) -> Option<String> {
        fs::read_to_string(dir.join(f)).ok()
    }

    #[test]
    fn try_then_undo_restores_main() {
        let base = std::env::temp_dir().join(format!("faden-trial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (m, wt) = (base.join("m"), base.join("wt"));
        fs::create_dir_all(&m).unwrap();
        let g = |d: &Path, a: &[&str]| {
            git_env(
                d,
                &[
                    &[
                        "-c",
                        "user.name=t",
                        "-c",
                        "user.email=t@t",
                        "-c",
                        "commit.gpgsign=false",
                    ],
                    a,
                ]
                .concat(),
                &[],
            )
            .unwrap()
        };
        g(&m, &["init", "-q", "-b", "trunk"]);
        w(&m, "a", "1");
        w(&m, "b", "1");
        g(&m, &["add", "."]);
        g(&m, &["commit", "-qm", "init"]);
        g(
            &m,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        );
        // Worktree: a commit, a tracked edit, an untracked file.
        w(&wt, "c", "committed");
        g(&wt, &["add", "c"]);
        g(&wt, &["commit", "-qm", "c"]);
        w(&wt, "a", "wt edit");
        w(&wt, "new", "wt untracked");
        // Main: a tracked edit, an untracked file.
        w(&m, "b", "main edit");
        w(&m, "mine", "main untracked");

        let t = try_on(&m, &wt, "w1", "feat", None).unwrap();
        assert_eq!(t.back, "trunk");
        for f in ["a", "b", "c", "new"] {
            assert_eq!(r(&m, f), r(&wt, f), "{f}");
        }
        assert_eq!(r(&m, "mine"), None);
        assert_eq!(g(&wt, &["status", "--porcelain"]), "M a\n?? new");

        // Fresh changes in the worktree, then refresh.
        w(&wt, "a", "wt edit 2");
        let t = try_on(&m, &wt, "w1", "feat", Some(t)).unwrap();
        assert_eq!(r(&m, "a").as_deref(), Some("wt edit 2"));
        // Edits made on main while trying are refused, not lost.
        w(&m, "a", "oops");
        assert_eq!(undo(&m, &t), Err(DIRTY.into()));
        g(&m, &["checkout", "a"]);

        // Not merged: the try holds uncommitted edits, and trunk lacks feat.
        assert!(!merged(&m, &t, "feat"));
        assert_eq!(undo(&m, &t), Ok(None));
        assert_eq!(g(&m, &["symbolic-ref", "--short", "HEAD"]), "trunk");
        assert_eq!(r(&m, "a").as_deref(), Some("1"));
        assert_eq!(r(&m, "b").as_deref(), Some("main edit"));
        assert_eq!(r(&m, "mine").as_deref(), Some("main untracked"));
        assert_eq!(r(&m, "c"), None);
        assert_eq!(r(&m, "new"), None);

        // A branch without commits of its own, nothing uncommitted: not merged.
        g(&m, &["branch", "empty", "trunk"]);
        let ewt = base.join("ewt");
        g(
            &m,
            &["worktree", "add", "-q", ewt.to_str().unwrap(), "empty"],
        );
        let t = try_on(&m, &ewt, "w2", "empty", None).unwrap();
        assert!(!merged(&m, &t, "empty"));
        assert_eq!(undo(&m, &t), Ok(None));

        // feat, all committed, is merged into trunk from elsewhere: the try is merged.
        g(&wt, &["add", "-A"]);
        g(&wt, &["commit", "-qm", "rest"]);
        let t = try_on(&m, &wt, "w1", "feat", None).unwrap();
        assert!(!merged(&m, &t, "feat"));
        g(&m, &["branch", "-f", "trunk", "feat"]);
        assert!(merged(&m, &t, "feat"));
        assert_eq!(undo(&m, &t), Ok(None));
        assert_eq!(r(&m, "new").as_deref(), Some("wt untracked"));
        let _ = fs::remove_dir_all(&base);
    }
}
