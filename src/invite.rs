//! Share links for one chat, and the GitHub sign-in a guest does to become a member. The daemon
//! runs GitHub's device flow itself (so the guest's browser needs no OAuth callback) with
//! `curl`, and keeps only the guest's GitHub login: the GitHub token is dropped at once.

use crate::members::Role;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

/// The GitHub OAuth app's client id (public; the device flow has no secret).
pub const CLIENT_ID: &str = "Ov23liNGPiILpfEWndCk";

/// Invite secrets start with this, so the gate tells them from member tokens.
pub const PREFIX: &str = "inv_";

/// How long a link works, in seconds.
pub const TTL: u64 = 7 * 24 * 3600;

/// One link as `invites.json` keeps it: the secret itself is never stored.
// ponytail: multi-use until it expires or is revoked; a leaked link lets anyone with a GitHub
// account in, so the ceiling is a per-link use limit or an owner approval step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Invite {
    pub id: String,
    pub chat: String,
    pub role: Role,
    pub secret_sha256: String,
    /// Unix seconds.
    pub expires: u64,
}

impl Invite {
    pub fn live(&self, now: u64) -> bool {
        now < self.expires
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// GitHub's answer to the first device-flow request.
#[derive(Debug, PartialEq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub expires_in: u64,
}

/// GitHub's answer to one poll.
#[derive(PartialEq)]
pub enum Poll {
    /// The user's GitHub token. Never logged or kept.
    Token(String),
    Pending,
    /// Poll slower, by the interval GitHub names if it does.
    SlowDown(Option<u64>),
    Expired,
    Failed(String),
}

fn field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}

fn problem(v: &Value) -> String {
    let e = field(v, "error_description").or(field(v, "error"));
    format!("GitHub: {}", e.unwrap_or("unexpected answer"))
}

pub fn parse_device_code(body: &str) -> Result<DeviceCode, String> {
    let v: Value = serde_json::from_str(body).map_err(|_| "GitHub: bad answer".to_string())?;
    let (Some(device_code), Some(user_code), Some(uri)) = (
        field(&v, "device_code"),
        field(&v, "user_code"),
        field(&v, "verification_uri"),
    ) else {
        return Err(problem(&v));
    };
    Ok(DeviceCode {
        device_code: device_code.into(),
        user_code: user_code.into(),
        verification_uri: uri.into(),
        interval: v["interval"].as_u64().unwrap_or(5),
        expires_in: v["expires_in"].as_u64().unwrap_or(900),
    })
}

pub fn parse_poll(body: &str) -> Poll {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return Poll::Failed("GitHub: bad answer".into());
    };
    if let Some(t) = field(&v, "access_token") {
        return Poll::Token(t.into());
    }
    match field(&v, "error") {
        Some("authorization_pending") => Poll::Pending,
        Some("slow_down") => Poll::SlowDown(v["interval"].as_u64()),
        Some("expired_token") => Poll::Expired,
        Some("access_denied") => Poll::Failed("sign-in was denied".into()),
        _ => Poll::Failed(problem(&v)),
    }
}

/// The GitHub login from `/user`.
pub fn parse_user(body: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(body).map_err(|_| "GitHub: bad answer".to_string())?;
    field(&v, "login")
        .map(Into::into)
        .ok_or_else(|| problem(&v))
}

/// One request through `curl`; `stdin` is what it reads as `@-` (a form body or a config), so
/// nothing secret shows in the process list.
async fn curl(args: &[&str], stdin: &str) -> Result<String, String> {
    let mut child = tokio::process::Command::new("curl")
        .args(["-sS", "-m", "15", "-H", "Accept: application/json"])
        .args(["-H", "User-Agent: faden"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    let mut pipe = child.stdin.take().expect("piped");
    let _ = pipe.write_all(stdin.as_bytes()).await;
    drop(pipe);
    match child.wait_with_output().await {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        _ => Err("cannot reach GitHub".into()),
    }
}

/// Ask GitHub for a code the guest enters at `verification_uri`.
pub async fn device_code() -> Result<DeviceCode, String> {
    let form = format!("client_id={CLIENT_ID}&scope=");
    let url = "https://github.com/login/device/code";
    parse_device_code(&curl(&["-d", "@-", url], &form).await?)
}

/// Poll until the guest authorizes, then fetch their login once and drop the GitHub token.
pub async fn sign_in(code: &DeviceCode) -> Result<String, String> {
    let url = "https://github.com/login/oauth/access_token";
    let grant = "urn:ietf:params:oauth:grant-type:device_code";
    let form = format!(
        "client_id={CLIENT_ID}&device_code={}&grant_type={grant}",
        code.device_code
    );
    let mut interval = code.interval.max(1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(code.expires_in);
    let token = loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if tokio::time::Instant::now() > deadline {
            return Err("the sign-in code expired".into());
        }
        match parse_poll(&curl(&["-d", "@-", url], &form).await?) {
            Poll::Token(t) => break t,
            Poll::Pending => {}
            Poll::SlowDown(i) => interval = i.unwrap_or(interval + 5).max(interval + 1),
            Poll::Expired => return Err("the sign-in code expired".into()),
            Poll::Failed(e) => return Err(e),
        }
    };
    // Token characters only, so it can't break out of the config line.
    if !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("GitHub: bad token".into());
    }
    let config = format!("header = \"Authorization: Bearer {token}\"\n");
    parse_user(&curl(&["-K", "-", "https://api.github.com/user"], &config).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invites_expire() {
        let i = Invite {
            id: "i-1".into(),
            chat: "c".into(),
            role: Role::Watch,
            secret_sha256: String::new(),
            expires: 1000 + TTL,
        };
        assert!(i.live(1000));
        assert!(i.live(1000 + TTL - 1));
        assert!(!i.live(1000 + TTL));
        assert_eq!(TTL, 604_800);
    }

    #[test]
    fn device_code_response() {
        let ok = r#"{"device_code":"dc","user_code":"WDJB-MJHT","verification_uri":"https://github.com/login/device","expires_in":900,"interval":5}"#;
        assert_eq!(
            parse_device_code(ok),
            Ok(DeviceCode {
                device_code: "dc".into(),
                user_code: "WDJB-MJHT".into(),
                verification_uri: "https://github.com/login/device".into(),
                interval: 5,
                expires_in: 900,
            })
        );
        let bad = r#"{"error":"incorrect_client_credentials","error_description":"The client_id is not valid."}"#;
        assert_eq!(
            parse_device_code(bad),
            Err("GitHub: The client_id is not valid.".into())
        );
        assert!(parse_device_code("<html>").is_err());
    }

    #[test]
    fn poll_responses() {
        let p = parse_poll;
        assert!(
            p(r#"{"access_token":"gho_x","token_type":"bearer","scope":""}"#)
                == Poll::Token("gho_x".into())
        );
        assert!(p(r#"{"error":"authorization_pending"}"#) == Poll::Pending);
        assert!(p(r#"{"error":"slow_down","interval":10}"#) == Poll::SlowDown(Some(10)));
        assert!(p(r#"{"error":"slow_down"}"#) == Poll::SlowDown(None));
        assert!(p(r#"{"error":"expired_token"}"#) == Poll::Expired);
        assert!(matches!(p(r#"{"error":"access_denied"}"#), Poll::Failed(_)));
        assert!(matches!(p("nope"), Poll::Failed(_)));
    }

    #[test]
    fn user_response() {
        assert_eq!(
            parse_user(r#"{"login":"octocat","id":1}"#),
            Ok("octocat".into())
        );
        assert!(parse_user(r#"{"message":"Bad credentials"}"#).is_err());
    }
}
