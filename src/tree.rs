//! Repos, projects and workspaces: where each chat works. Pure, so placement is easy to test;
//! git is asked in `git_of` and the answers are passed in.

use crate::proto::ChatInfo;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A git folder the user added (its main checkout).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Repo {
    pub id: String,
    pub path: PathBuf,
    /// `https://github.com/owner/repo` when origin is on GitHub; filled when listing (cached), never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<String>,
}

/// 1..n repos; members and sharing will attach here or to a workspace, never to a chat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub repos: Vec<String>,
    /// Hidden from the sidebar's live list and left out of auto-mirroring; its chats carry on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

/// One folder on one branch; `main` is the repo's own checkout (branch `None`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub project: String,
    pub name: String,
    pub branch: Option<String>,
    pub path: PathBuf,
    /// The chat that spawned it; it shows under that chat.
    #[serde(default)]
    pub parent_chat: Option<String>,
    /// Main only: the worktree whose state the checkout currently shows (see `trial`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<Trial>,
    /// A PR the agent opened from elsewhere (see `note_pr`); the branch's own PR wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
}

/// A worktree tried on main: what to put back on undo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trial {
    /// The tried workspace's id.
    pub workspace: String,
    /// The branch main was on, or its sha if it was detached.
    pub back: String,
    /// Sha of the stash holding main's own uncommitted work, if it had any.
    pub stash: Option<String>,
    /// Sha main was at when first tried; a branch with nothing beyond it is not "merged".
    #[serde(default)]
    pub base: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tree {
    pub repos: Vec<Repo>,
    pub projects: Vec<Project>,
    pub workspaces: Vec<Workspace>,
}

/// What git says about a folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Git {
    /// The main checkout the folder's repo belongs to (parent of the common git dir).
    pub repo: PathBuf,
    /// The checkout (main or worktree) the folder is in.
    pub top: PathBuf,
    pub branch: Option<String>,
}

impl Tree {
    /// Add `git.repo` as a repo with its one-repo project and main workspace, if new.
    /// Returns the project id.
    pub fn add_repo(&mut self, repo: &Path, new_id: &mut impl FnMut() -> String) -> String {
        let repo_id = match self.repos.iter().find(|r| r.path == repo) {
            Some(r) => match self.projects.iter().find(|p| p.repos.contains(&r.id)) {
                Some(p) => return p.id.clone(),
                None => r.id.clone(),
            },
            None => {
                let id = new_id();
                self.repos.push(Repo {
                    id: id.clone(),
                    path: repo.into(),
                    github: None,
                });
                id
            }
        };
        let project = new_id();
        self.projects.push(Project {
            id: project.clone(),
            name: folder_name(repo),
            repos: vec![repo_id],
            disabled: false,
        });
        self.workspaces.push(Workspace {
            id: new_id(),
            project: project.clone(),
            name: "main".into(),
            branch: None,
            path: repo.into(),
            parent_chat: None,
            trial: None,
            pr: None,
        });
        project
    }

    /// The workspace for a chat in `cwd`. Git decides when it knows the folder; a gone or
    /// non-git folder takes the deepest known workspace containing it, else `parent_ws` (a
    /// sub-agent whose worktree was removed shares its parent's). `None` = loose.
    /// Only ever adds or corrects records; a chat is never dropped.
    pub fn place(
        &mut self,
        cwd: &Path,
        git: Option<Git>,
        parent_ws: Option<&str>,
        new_id: &mut impl FnMut() -> String,
    ) -> Option<String> {
        let Some(g) = git else {
            let known = self
                .workspaces
                .iter()
                .filter(|w| cwd.starts_with(&w.path))
                .max_by_key(|w| w.path.components().count())
                .map(|w| w.id.clone());
            let parent = parent_ws.filter(|p| self.workspace(p).is_some());
            return known.or(parent.map(String::from));
        };
        let project = self.add_repo(&g.repo, new_id);
        if g.top == g.repo {
            return self.main_of(&project).map(|w| w.id.clone());
        }
        // A reused folder (same spawn name, other repo or branch): git's answer wins.
        if let Some(w) = self.workspaces.iter_mut().find(|w| w.path == g.top) {
            w.project = project;
            w.branch = g.branch;
            return Some(w.id.clone());
        }
        let id = new_id();
        self.workspaces.push(Workspace {
            id: id.clone(),
            project,
            name: folder_name(&g.top),
            branch: g.branch,
            path: g.top,
            parent_chat: None,
            trial: None,
            pr: None,
        });
        Some(id)
    }

    /// Give every chat without a known workspace one. Parents go first: a sub-agent whose
    /// worktree is gone takes its parent's. A chat with no workspace and no git stays loose.
    pub fn migrate(
        &mut self,
        chats: &mut [ChatInfo],
        git: impl Fn(&Path) -> Option<Git>,
        new_id: &mut impl FnMut() -> String,
    ) {
        let mut todo: Vec<usize> = (0..chats.len())
            .filter(|&i| {
                let c = &chats[i];
                c.workspace
                    .as_ref()
                    .is_none_or(|w| match self.workspace(w) {
                        None => true,
                        // Filed under a main while its own worktree was gone, and it's back.
                        Some(ws) => {
                            ws.branch.is_none()
                                && ws.path != c.cwd
                                && git(&c.cwd).is_some_and(|g| g.top == c.cwd)
                        }
                    })
            })
            .collect();
        for i in &todo {
            chats[*i].workspace = None;
        }
        // Each round places the chats whose parent is placed (or absent); the rest wait.
        while !todo.is_empty() {
            let ready: Vec<usize> = todo
                .iter()
                .copied()
                .filter(|&i| {
                    let p = chats[i].parent.as_ref();
                    p.is_none_or(|p| !todo.iter().any(|&j| chats[j].id == *p))
                })
                .collect();
            // A parent cycle: place the rest without parents.
            let ready = if ready.is_empty() {
                todo.clone()
            } else {
                ready
            };
            for &i in &ready {
                let parent_ws = chats[i]
                    .parent
                    .as_ref()
                    .and_then(|p| chats.iter().find(|c| c.id == *p))
                    .and_then(|c| c.workspace.clone());
                let cwd = chats[i].cwd.clone();
                let ws = self.place(&cwd, git(&cwd), parent_ws.as_deref(), new_id);
                // A sub-agent's own worktree was spawned by its parent: it shows under it.
                if let (Some(p), Some(w)) = (&chats[i].parent, &ws)
                    && Some(w) != parent_ws.as_ref()
                    && let Some(w) = self.workspaces.iter_mut().find(|x| x.id == *w)
                    && w.branch.is_some()
                    && w.parent_chat.is_none()
                {
                    w.parent_chat = Some(p.clone());
                }
                chats[i].workspace = ws;
            }
            todo.retain(|i| !ready.contains(i));
        }
    }

    /// Drop worktree workspaces whose folder is gone; their chats move to the project's main.
    /// Mains stay, and so does any `trial`, so undo still works.
    pub fn prune(&mut self, chats: &mut [ChatInfo], exists: impl Fn(&Path) -> bool) {
        let gone: Vec<String> = self
            .workspaces
            .iter()
            .filter(|w| w.branch.is_some() && !exists(&w.path))
            .map(|w| w.id.clone())
            .collect();
        for c in chats.iter_mut() {
            if let Some(w) = c.workspace.as_ref().filter(|w| gone.contains(w)) {
                let project = self.workspace(w).map(|w| w.project.clone());
                c.workspace = project.and_then(|p| self.main_of(&p).map(|m| m.id.clone()));
            }
        }
        self.workspaces.retain(|w| !gone.contains(&w.id));
    }

    pub fn main_of(&self, project: &str) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|w| w.project == project && w.branch.is_none() && w.name == "main")
    }

    pub fn workspace(&self, id: &str) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    /// Is `repo` (a main checkout) in a disabled project?
    pub fn is_disabled(&self, repo: &Path) -> bool {
        self.repos
            .iter()
            .filter(|r| r.path == repo)
            .any(|r| (self.projects.iter()).any(|p| p.disabled && p.repos.contains(&r.id)))
    }

    pub fn repo_paths(&self, project: &str) -> Vec<PathBuf> {
        let Some(p) = self.projects.iter().find(|p| p.id == project) else {
            return vec![];
        };
        p.repos
            .iter()
            .filter_map(|r| self.repos.iter().find(|x| x.id == *r))
            .map(|r| r.path.clone())
            .collect()
    }
}

/// Biggest icon file sent to clients.
const MAX_ICON: u64 = 256 * 1024;

/// A project's icon in `repo`: the first favicon or app icon in the usual places, with its
/// mime type. Files over 256 KB are skipped.
// ponytail: file names and folders only; web manifests and <link rel=icon> are not read.
pub fn find_icon(repo: &Path) -> Option<(PathBuf, &'static str)> {
    const NAMES: [&str; 8] = [
        "favicon.ico",
        "favicon.png",
        "favicon.svg",
        "apple-touch-icon.png",
        "icon.png",
        "icon.svg",
        "logo.png",
        "logo.svg",
    ];
    const DIRS: [&str; 7] = ["", "public", "static", "web", "app", "assets", ".github"];
    NAMES.iter().find_map(|n| {
        DIRS.iter().find_map(|d| {
            let p = repo.join(d).join(n);
            let ok = p
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_ICON);
            let mime = match p.extension()?.to_str()? {
                "ico" => "image/x-icon",
                "png" => "image/png",
                _ => "image/svg+xml",
            };
            ok.then_some((p, mime))
        })
    })
}

fn folder_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Run git in `dir`; stdout on success.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_env(dir, args, &[])
}

/// `git` with extra environment variables.
pub fn git_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(env.iter().copied())
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).trim().to_string()),
        Ok(o) => Err(format!(
            "git {}: {}",
            args[0],
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Err(format!("cannot run git: {e}")),
    }
}

/// Ask git where `dir` is; `None` for a folder outside any repo (or gone).
/// The GitHub page of `repo`'s origin, if it is on GitHub. Cached per daemon run.
pub fn github_of(repo: &Path) -> Option<String> {
    static CACHE: Mutex<BTreeMap<PathBuf, Option<String>>> = Mutex::new(BTreeMap::new());
    let mut cache = CACHE.lock().unwrap();
    cache
        .entry(repo.into())
        .or_insert_with(|| github_url(&git(repo, &["remote", "get-url", "origin"]).ok()?))
        .clone()
}

/// `git@github.com:o/r.git`, `https://github.com/o/r`, `ssh://git@github.com/o/r.git` → `https://github.com/o/r`.
fn github_url(remote: &str) -> Option<String> {
    let (_, path) = remote.split_once("github.com")?;
    let path = path.trim_start_matches([':', '/']).trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (path.split('/').count() == 2).then(|| format!("https://github.com/{path}"))
}

pub fn git_of(dir: &Path) -> Option<Git> {
    if !dir.is_dir() {
        return None;
    }
    let top = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"]).ok()?);
    let common = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()?;
    // A submodule's or --separate-git-dir repo's git dir is elsewhere: then the checkout is the repo.
    // ponytail: such a repo's worktrees each count as their own repo.
    let common = Path::new(&common);
    let repo = match common.file_name() {
        Some(n) if n == ".git" => common.parent()?.to_path_buf(),
        _ => top.clone(),
    };
    let branch = git(dir, &["branch", "--show-current"])
        .ok()
        .filter(|b| !b.is_empty());
    Some(Git { repo, top, branch })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_discovery_order() {
        let dir = std::env::temp_dir().join(format!("faden-icon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("public")).unwrap();
        std::fs::create_dir_all(dir.join(".github")).unwrap();
        assert_eq!(find_icon(&dir), None);
        std::fs::write(dir.join(".github/logo.png"), "x").unwrap();
        assert_eq!(find_icon(&dir).unwrap().1, "image/png");
        std::fs::write(dir.join("icon.svg"), "x").unwrap();
        assert_eq!(find_icon(&dir).unwrap().0, dir.join("icon.svg")); // icon before logo
        std::fs::write(dir.join("public/favicon.ico"), "x").unwrap();
        assert_eq!(find_icon(&dir).unwrap().0, dir.join("public/favicon.ico")); // favicon first
        std::fs::write(dir.join("favicon.ico"), vec![0; 300_000]).unwrap();
        assert_eq!(find_icon(&dir).unwrap().0, dir.join("public/favicon.ico")); // too big: skipped
        std::fs::write(dir.join("favicon.png"), "x").unwrap();
        assert_eq!(find_icon(&dir).unwrap().1, "image/x-icon"); // .ico before .png
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_defaults_to_false_and_is_not_stored_then() {
        let p: Project = serde_json::from_str(r#"{"id":"p","name":"n","repos":["r"]}"#).unwrap();
        assert!(!p.disabled);
        assert!(!serde_json::to_string(&p).unwrap().contains("disabled"));
        let p = Project {
            disabled: true,
            ..p
        };
        let back: Project = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert!(back.disabled);
    }

    #[test]
    fn github_url_from_remotes() {
        for r in [
            "git@github.com:o/r.git",
            "https://github.com/o/r",
            "ssh://git@github.com/o/r.git",
            "https://github.com/o/r/",
        ] {
            assert_eq!(
                github_url(r).as_deref(),
                Some("https://github.com/o/r"),
                "{r}"
            );
        }
        assert_eq!(github_url("git@gitlab.com:o/r.git"), None);
        assert_eq!(github_url("https://github.com/o"), None);
    }

    fn ids() -> impl FnMut() -> String {
        let mut n = 0;
        move || {
            n += 1;
            format!("i{n}")
        }
    }

    fn g(repo: &str, top: &str, branch: Option<&str>) -> Option<Git> {
        Some(Git {
            repo: repo.into(),
            top: top.into(),
            branch: branch.map(Into::into),
        })
    }

    fn chat(id: &str, cwd: &str, parent: Option<&str>) -> ChatInfo {
        let mut c: ChatInfo = serde_json::from_value(serde_json::json!({
            "id": id, "harness": "claude", "session": null, "model": null,
            "permission_mode": "auto", "cwd": cwd, "parent": parent, "running": false,
        }))
        .unwrap();
        c.archived = parent.is_some();
        c
    }

    /// The fake machine: one repo with a live worktree; everything else is gone or not git.
    fn fake_git(p: &Path) -> Option<Git> {
        let s = p.to_str().unwrap();
        if s.starts_with("/w/faden") {
            g("/w/faden", "/w/faden", Some("main"))
        } else if s.starts_with("/f/ws/live") {
            g("/w/faden", "/f/ws/live", Some("faden/live"))
        } else {
            None
        }
    }

    #[test]
    fn prune_drops_gone_worktrees() {
        let mut t = Tree::default();
        let mut chats = vec![
            chat("a", "/w/faden/src", None),
            chat("b", "/f/ws/live", None),
            chat("c", "/f/ws/gone", None),
        ];
        let git = |p: &Path| match p.to_str().unwrap() {
            "/w/faden/src" => g("/w/faden", "/w/faden", Some("main")),
            s => g("/w/faden", s, Some("x")),
        };
        t.migrate(&mut chats, git, &mut ids());
        let main = t.main_of(&t.projects[0].id).unwrap().id.clone();
        let live = chats[1].workspace.clone();
        t.prune(&mut chats, |p| p != Path::new("/f/ws/gone"));
        assert_eq!(t.workspaces.len(), 2);
        assert_eq!(chats[0].workspace.as_deref(), Some(main.as_str()));
        assert_eq!(chats[1].workspace, live);
        assert_eq!(chats[2].workspace.as_deref(), Some(main.as_str()));
    }

    #[test]
    fn migration_places_every_chat() {
        let mut t = Tree::default();
        // Children listed before their parents, as in a real chats.json.
        let mut chats = vec![
            chat("gone", "/f/ws/gone", Some("top")),
            chat("grand", "/f/ws/gone2", Some("gone")),
            chat("live", "/f/ws/live", Some("top")),
            chat("loose", "/tmp/notes", None),
            chat("orphan", "/f/ws/x", Some("missing")),
            chat("top", "/w/faden/src", None),
        ];
        t.migrate(&mut chats, fake_git, &mut ids());
        let ws = |id: &str| chats.iter().find(|c| c.id == id).unwrap().workspace.clone();
        let main = t.main_of(&t.projects[0].id).unwrap().id.clone();
        assert_eq!(ws("top").as_deref(), Some(main.as_str()));
        assert_eq!(ws("gone"), ws("top"));
        assert_eq!(ws("grand"), ws("top"));
        let live = t.workspace(&ws("live").unwrap()).unwrap();
        assert_eq!(
            (live.name.as_str(), live.project.as_str()),
            ("live", t.projects[0].id.as_str())
        );
        assert_eq!(ws("loose"), None);
        assert_eq!(ws("orphan"), None);
        assert_eq!(chats.len(), 6);
        assert_eq!(
            (t.repos.len(), t.projects.len(), t.workspaces.len()),
            (1, 1, 2)
        );
        // Run again: nothing changes. A dangling id is placed afresh.
        let before = (t.clone(), serde_json::to_value(&chats).unwrap());
        t.migrate(&mut chats, fake_git, &mut ids());
        assert_eq!((t.clone(), serde_json::to_value(&chats).unwrap()), before);
        chats[5].workspace = Some("lost".into());
        t.migrate(&mut chats, fake_git, &mut ids());
        assert_eq!(chats[5].workspace.as_deref(), Some(main.as_str()));
    }

    #[test]
    fn a_revived_worktree_leaves_the_main_workspace() {
        let mut t = Tree::default();
        let mut chats = vec![
            chat("top", "/w/faden", None),
            chat("sub", "/f/ws/live", Some("top")),
        ];
        t.migrate(&mut chats, fake_git, &mut ids());
        let main = chats[0].workspace.clone();
        chats[1].workspace = main.clone(); // filed under main while its folder was gone
        t.migrate(&mut chats, fake_git, &mut ids());
        assert_eq!(chats[0].workspace, main);
        assert_ne!(chats[1].workspace, main);
        assert_eq!(
            t.workspace(chats[1].workspace.as_ref().unwrap())
                .unwrap()
                .name,
            "live"
        );
    }

    #[test]
    fn placement() {
        let mut t = Tree::default();
        let mut id = ids();
        // A subfolder of the main checkout: the main workspace.
        let main = t
            .place(
                Path::new("/w/faden/web"),
                g("/w/faden", "/w/faden", Some("main")),
                None,
                &mut id,
            )
            .unwrap();
        let w = t.workspace(&main).unwrap().clone();
        assert_eq!((w.name.as_str(), w.branch.clone()), ("main", None));
        // A worktree; then its folder reused for another repo: git wins, same record.
        let wt = t
            .place(
                Path::new("/f/ws/x"),
                g("/w/faden", "/f/ws/x", Some("faden/x")),
                None,
                &mut id,
            )
            .unwrap();
        let again = t
            .place(
                Path::new("/f/ws/x"),
                g("/w/other", "/f/ws/x", Some("y")),
                None,
                &mut id,
            )
            .unwrap();
        assert_eq!(wt, again);
        assert_ne!(t.workspace(&wt).unwrap().project, w.project);
        // Gone, inside a known workspace: that one; else the parent's; else loose.
        assert_eq!(
            t.place(Path::new("/f/ws/x/sub"), None, None, &mut id),
            Some(wt.clone())
        );
        assert_eq!(
            t.place(Path::new("/gone"), None, Some(&main), &mut id),
            Some(main.clone())
        );
        assert_eq!(
            t.place(Path::new("/gone"), None, Some("nope"), &mut id),
            None
        );
        // Adding the same repo again changes nothing.
        let before = t.clone();
        assert_eq!(t.add_repo(Path::new("/w/faden"), &mut id), w.project);
        assert_eq!(t, before);
    }
}
