use crate::proto::DaemonVersion;
use crate::tree::git;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const COMMIT: &str = env!("FADEN_COMMIT");
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("FADEN_COMMIT"));

pub fn current() -> DaemonVersion {
    static CACHE: Mutex<Option<(Instant, Option<u32>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap();
    if cache.is_none_or(|(checked, _)| checked.elapsed() >= Duration::from_secs(60)) {
        let count = behind(Path::new(env!("CARGO_MANIFEST_DIR")), COMMIT);
        *cache = Some((Instant::now(), count));
    }
    DaemonVersion {
        version: VERSION.into(),
        behind: cache.and_then(|(_, count)| count),
    }
}

fn behind(source: &Path, build: &str) -> Option<u32> {
    let commit = build.strip_suffix("-dirty").unwrap_or(build);
    if commit == "unknown" {
        return None;
    }
    checkout(source)?;
    branches(source).into_iter().find_map(|branch| {
            let range = format!("{commit}..refs/heads/{branch}");
        git(source, &["rev-list", "--count", &range, "--"])
            .ok()?
            .parse()
            .ok()
    })
}

/// The build's own checkout; a daemon installed elsewhere may have none at its build path.
fn checkout(source: &Path) -> Option<()> {
    let top = git(source, &["rev-parse", "--show-toplevel"]).ok()?;
    (Path::new(&top) == source.canonicalize().ok()?).then_some(())
}

/// Default branch candidates: origin's HEAD first, then main and master.
fn branches(source: &Path) -> Vec<String> {
    let origin = git(source, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]);
    let head = origin
        .ok()
        .and_then(|r| r.strip_prefix("refs/remotes/origin/").map(str::to_owned));
    head.into_iter()
        .chain(["main".into(), "master".into()])
        .collect()
}

/// Pull the build's checkout and rebuild this binary. `Ok(true)`: a newer binary is in place.
/// Only a clean checkout on its default branch: a dev worktree is left alone.
pub fn update() -> Result<bool, String> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    checkout(source).ok_or("no source checkout")?;
    let branch = git(source, &["symbolic-ref", "-q", "--short", "HEAD"])?;
    if !branches(source).contains(&branch) {
        return Ok(false);
    }
    if !git(source, &["status", "--porcelain"])?.is_empty() {
        return Ok(false);
    }
    git(source, &["pull", "--ff-only", "--quiet"])?;
    if git(source, &["rev-parse", "--short=7", "HEAD"])? == COMMIT {
        return Ok(false);
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let release = exe.parent().is_some_and(|dir| dir.ends_with("release"));
    let status = std::process::Command::new("cargo")
        .arg("build")
        .args(release.then_some("--release"))
        .current_dir(source)
        .stdout(std::process::Stdio::null()) // the daemon log gets cargo's stderr
        .status()
        .map_err(|e| format!("cargo: {e}"))?;
    if !status.success() {
        return Err(format!("cargo build: {status}"));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::ServerMsg;

    #[test]
    fn version_and_legacy_chat_list() {
        assert_eq!(
            VERSION.split_once('+'),
            Some((env!("CARGO_PKG_VERSION"), COMMIT))
        );
        let message = serde_json::from_str::<ServerMsg>(r#"{"type":"chats","chats":[]}"#).unwrap();
        assert!(matches!(message, ServerMsg::Chats { version: None, .. }));
    }

    #[test]
    fn behind_counts_the_local_default_branch_with_head_detached() {
        let source = std::env::temp_dir().join(format!("faden-version-{}", std::process::id()));
        std::fs::create_dir(&source).unwrap();
        let source = source.canonicalize().unwrap();
        let run = |args: &[&str]| git(&source, args).unwrap();
        run(&["init", "-b", "trunk"]);
        run(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ]);
        let commit = |message| {
            run(&[
                "-c",
                "user.name=Faden",
                "-c",
                "user.email=faden@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ]);
            run(&["rev-parse", "--short=7", "HEAD"])
        };
        let first = commit("build");
        let latest = commit("main moves ahead");
        run(&["checkout", "--detach", &first]);
        assert_eq!(behind(&source, &format!("{first}-dirty")), Some(1));
        assert_eq!(behind(&source, &latest), Some(0));
        assert_eq!(behind(&source, "unknown"), None);
        assert_eq!(behind(&source, "no-such-commit"), None);
        std::fs::remove_dir_all(&source).unwrap();
        assert_eq!(behind(&source, &first), None);
    }
}
