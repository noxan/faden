use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output.status.success().then_some(())?;
    String::from_utf8(output.stdout).ok()
}

fn main() {
    // Let Git resolve both worktree-specific paths and paths in the shared repository.
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    for path in ["HEAD", "index", "packed-refs"]
        .into_iter()
        .chain(branch.as_deref().map(str::trim))
    {
        if let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", path])
            && std::fs::exists(path.trim()).unwrap_or(false)
        {
            println!("cargo:rerun-if-changed={}", path.trim());
        }
    }

    // A Git-derived version includes unstaged and untracked changes anywhere in the
    // checkout. Recheck on each Cargo invocation so a newly added file is picked up too.
    let out = std::env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR");
    let check = std::path::Path::new(&out).join("check-git-status");
    println!("cargo:rerun-if-changed={}", check.display());

    let commit = git(&["rev-parse", "--short=7", "HEAD"])
        .zip(git(&["--no-optional-locks", "status", "--porcelain"]))
        .map_or_else(
            || "unknown".to_owned(),
            |(commit, status)| {
                let suffix = if status.is_empty() { "" } else { "-dirty" };
                format!("{}{suffix}", commit.trim())
            },
        );
    println!("cargo:rustc-env=FADEN_COMMIT={commit}");
}
