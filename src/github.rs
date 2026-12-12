//! Read pull request status for a worktree using the daemon user's GitHub CLI login.

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum PullRequestLookup {
    Found {
        number: u64,
        url: String,
        status: PullRequestStatus,
    },
    Missing,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestStatus {
    Open,
    Draft,
    ReviewRequired,
    ChangesRequested,
    Approved,
    Merged,
    Closed,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GitHubPullRequest {
    number: u64,
    url: String,
    state: String,
    is_draft: bool,
    review_decision: Option<String>,
}

/// The PR of `dir`'s branch, or of `url` when given.
pub async fn pull_request(dir: &Path, url: Option<&str>) -> PullRequestLookup {
    let output = Command::new("gh")
        .args(["pr", "view"])
        .args(url)
        .args(["--json", "number,url,state,isDraft,reviewDecision"])
        .current_dir(dir)
        .env_remove("GH_REPO")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(8), output).await else {
        return PullRequestLookup::Unavailable;
    };
    if output.status.success() {
        parse_pull_request(&output.stdout)
    } else if String::from_utf8_lossy(&output.stderr).starts_with("no pull requests found") {
        PullRequestLookup::Missing
    } else {
        PullRequestLookup::Unavailable
    }
}

/// PR URLs of `repo` (`https://github.com/o/r`) in `text`, in order.
// ponytail: a heuristic; any URL a tool prints counts, even one only mentioned.
pub fn pr_urls(text: &str, repo: &str) -> Vec<String> {
    let prefix = format!("{repo}/pull/");
    text.match_indices(&prefix)
        .filter(|(i, _)| !text[..*i].ends_with(|c: char| c.is_alphanumeric() || c == '.'))
        .filter_map(|(i, _)| {
            let digits: String = text[i + prefix.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            (!digits.is_empty()).then(|| format!("{prefix}{digits}"))
        })
        .collect()
}

fn parse_pull_request(json: &[u8]) -> PullRequestLookup {
    use PullRequestStatus::*;
    let Ok(pr) = serde_json::from_slice::<GitHubPullRequest>(json) else {
        return PullRequestLookup::Unavailable;
    };
    if !pr.url.starts_with("https://") {
        return PullRequestLookup::Unavailable;
    }
    let status = match pr.state.as_str() {
        "MERGED" => Merged,
        "CLOSED" => Closed,
        "OPEN" if pr.is_draft => Draft,
        "OPEN" => match pr.review_decision.as_deref() {
            Some("REVIEW_REQUIRED") => ReviewRequired,
            Some("CHANGES_REQUESTED") => ChangesRequested,
            Some("APPROVED") => Approved,
            _ => Open,
        },
        _ => return PullRequestLookup::Unavailable,
    };
    PullRequestLookup::Found {
        number: pr.number,
        url: pr.url,
        status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_urls_keep_only_this_repo() {
        let repo = "https://github.com/a/vera";
        let out = "see https://github.com/a/vera-x/pull/1 https://github.com/b/vera/pull/2\n\
                   https://github.com/a/vera/pull/1933\nhttps://github.com/a/vera/pull/x";
        assert_eq!(pr_urls(out, repo), ["https://github.com/a/vera/pull/1933"]);
        assert!(pr_urls("nothing", repo).is_empty());
    }

    #[test]
    fn pull_request_status_follows_github_state_and_review_decision() {
        use PullRequestStatus::*;
        let url = "https://github.com/example/project/pull/42";
        for (state, draft, decision, status) in [
            ("OPEN", false, "", Open),
            ("OPEN", true, "REVIEW_REQUIRED", Draft),
            ("OPEN", false, "REVIEW_REQUIRED", ReviewRequired),
            ("OPEN", false, "CHANGES_REQUESTED", ChangesRequested),
            ("OPEN", false, "APPROVED", Approved),
            ("MERGED", false, "APPROVED", Merged),
            ("CLOSED", true, "CHANGES_REQUESTED", Closed),
        ] {
            let json = serde_json::json!({
                "number": 42, "url": url, "state": state, "isDraft": draft, "reviewDecision": decision,
            });
            assert_eq!(
                parse_pull_request(json.to_string().as_bytes()),
                PullRequestLookup::Found {
                    number: 42,
                    url: url.into(),
                    status
                }
            );
        }
        assert_eq!(parse_pull_request(b"{}"), PullRequestLookup::Unavailable);
    }
}
