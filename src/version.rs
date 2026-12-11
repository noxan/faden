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
    // A daemon installed elsewhere may have no source checkout at its build path.
    let top = git(source, &["rev-parse", "--show-toplevel"]).ok()?;
    if Path::new(&top) != source.canonicalize().ok()? {
        return None;
    }
    let origin = git(source, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]);
    let branch = origin
        .as_deref()
        .ok()
        .and_then(|r| r.strip_prefix("refs/remotes/origin/"));
    branch
        .into_iter()
        .chain(["main", "master"])
        .find_map(|branch| {
            let range = format!("{commit}..refs/heads/{branch}");
            git(source, &["rev-list", "--count", &range, "--"])
                .ok()?
                .parse()
                .ok()
        })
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
