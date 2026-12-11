//! Run the daemon as a launchd agent: started at login, restarted when it exits, and inside the
//! user's GUI session, where harnesses can read their logins from the keychain.
use anyhow::{Context, bail};
use std::path::PathBuf;
use std::process::Command;

fn label(port: u16) -> String {
    if port == crate::daemon::PORT {
        "faden.serve".into()
    } else {
        format!("faden.serve.{port}")
    }
}

fn plist(port: u16) -> anyhow::Result<PathBuf> {
    let home = std::env::home_dir().context("no home dir")?;
    Ok(home.join(format!("Library/LaunchAgents/{}.plist", label(port))))
}

fn target(port: u16) -> String {
    format!("gui/{}/{}", uid(), label(port))
}

fn uid() -> String {
    // `id -u` rather than a libc dependency for one number.
    Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn installed(port: u16) -> bool {
    plist(port).is_ok_and(|p| p.exists())
}

fn launchctl(args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new("launchctl").args(args).output()?;
    if !out.status.success() {
        bail!(
            "launchctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Write the agent for this binary and start it; it takes over from a running daemon.
pub fn install(port: u16) -> anyhow::Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("faden install supports macOS only so far; run `faden serve` under your init system");
    }
    let exe = std::env::current_exe()?.canonicalize()?;
    let dir = crate::daemon::state_dir(port);
    std::fs::create_dir_all(&dir)?;
    let log = dir.join("daemon.log");
    let path = std::env::var("PATH").unwrap_or_default(); // harnesses (claude, codex, git) resolve from it
    let cwd = std::env::home_dir().context("no home dir")?;
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key><array>
    <string>{exe}</string><string>--port</string><string>{port}</string>
    <string>serve</string><string>--replace</string><string>--detached</string>
  </array>
  <key>WorkingDirectory</key><string>{cwd}</string>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>{path}</string></dict>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>1</integer>
</dict></plist>
"#,
        label = label(port),
        exe = esc(&exe.to_string_lossy()),
        cwd = esc(&cwd.to_string_lossy()),
        path = esc(&path),
        log = esc(&log.to_string_lossy()),
    );
    let file = plist(port)?;
    std::fs::create_dir_all(file.parent().expect("has parent"))?;
    let _ = launchctl(&["bootout", &target(port)]); // not loaded yet is fine
    // bootout returns before the job is gone; bootstrapping then fails with "Input/output error".
    for _ in 0..50 {
        if launchctl(&["print", &target(port)]).is_err() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::fs::write(&file, xml)?;
    launchctl(&[
        "bootstrap",
        &format!("gui/{}", uid()),
        &file.to_string_lossy(),
    ])?;
    eprintln!(
        "faden: installed {} (starts at login, restarts on exit), log: {}",
        file.display(),
        log.display()
    );
    Ok(())
}

pub fn uninstall(port: u16) -> anyhow::Result<()> {
    let file = plist(port)?;
    if !file.exists() {
        bail!("not installed: {}", file.display());
    }
    launchctl(&["bootout", &target(port)])?; // stops the daemon too
    std::fs::remove_file(&file)?;
    eprintln!("faden: uninstalled; the daemon is stopped");
    Ok(())
}

/// `serve --replace` on an installed daemon: ask it to exit cleanly; launchd starts the
/// binary again, so a rebuilt one takes over. Nothing new runs under the caller.
pub async fn restart(port: u16) -> anyhow::Result<()> {
    if crate::client::shutdown(port).await.is_err() {
        launchctl(&["kickstart", &target(port)])?; // not running: start it
    }
    eprintln!("faden: restarting {} under launchd", label(port));
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn label_per_port() {
        assert_eq!(super::label(crate::daemon::PORT), "faden.serve");
        assert_eq!(super::label(7799), "faden.serve.7799");
    }
}
