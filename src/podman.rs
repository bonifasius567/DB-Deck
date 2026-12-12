//! Thin async wrapper around the `podman` CLI.

use std::collections::HashMap;
use std::process::Stdio;

use anyhow::{Result, bail};
use serde::Deserialize;
use tokio::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PodState {
    Running,
    /// Some containers are running, others are not.
    Degraded,
    Stopped,
    Missing,
    /// podman itself failed (not installed, socket error, ...).
    Unknown,
}

impl PodState {
    pub fn label(self) -> &'static str {
        match self {
            PodState::Running => "Running",
            PodState::Degraded => "Partly running",
            PodState::Stopped => "Stopped",
            PodState::Missing => "Pod missing",
            PodState::Unknown => "Unknown",
        }
    }

    pub fn css_class(self) -> &'static str {
        match self {
            PodState::Running => "running",
            PodState::Degraded => "degraded",
            PodState::Stopped => "stopped",
            PodState::Missing | PodState::Unknown => "missing",
        }
    }

    pub fn is_up(self) -> bool {
        matches!(self, PodState::Running | PodState::Degraded)
    }
}

#[derive(Deserialize)]
struct PodPs {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Status")]
    status: String,
}

/// State of every pod, by name. Pods that are not listed are `Missing`.
pub async fn pod_states() -> Result<HashMap<String, PodState>> {
    let out = Command::new("podman")
        .args(["pod", "ps", "--format", "json"])
        .stdin(Stdio::null())
        .output()
        .await?;
    if !out.status.success() {
        bail!(
            "podman pod ps: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let pods: Vec<PodPs> = serde_json::from_slice(&out.stdout).unwrap_or_default();
    Ok(pods
        .into_iter()
        .map(|p| {
            let state = match p.status.as_str() {
                "Running" => PodState::Running,
                "Degraded" => PodState::Degraded,
                _ => PodState::Stopped,
            };
            (p.name, state)
        })
        .collect())
}

/// `podman pod start|stop|restart <name>`.
pub async fn pod_action(name: String, action: &'static str) -> Result<()> {
    let out = Command::new("podman")
        .args(["pod", action, &name])
        .stdin(Stdio::null())
        .output()
        .await?;
    if !out.status.success() {
        bail!(
            "podman pod {action} {name}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Last `lines` log lines of a container (stdout and stderr interleaved by podman).
pub async fn logs(container: String, lines: usize) -> Result<String> {
    let out = Command::new("podman")
        .args(["logs", "--tail", &lines.to_string(), &container])
        .stdin(Stdio::null())
        .output()
        .await?;
    if !out.status.success() {
        bail!(
            "podman logs {container}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    // podman writes the container's stderr to our stderr: show both.
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&err);
    }
    Ok(text)
}

pub struct CommandOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl CommandOutput {
    /// stdout followed by stderr, as text.
    pub fn combined(&self) -> String {
        let mut s = String::from_utf8_lossy(&self.stdout).into_owned();
        if !self.stderr.trim().is_empty() {
            if !s.is_empty() && !s.ends_with('\n') {
                s.push('\n');
            }
            s.push_str(&self.stderr);
        }
        s
    }
}

/// `podman exec -e NAME... <container> sh -c <script>`. `env` values reach the
/// container through podman's environment, never its command line.
pub async fn exec(
    container: String,
    script: String,
    env: Vec<(&'static str, String)>,
) -> Result<CommandOutput> {
    let mut cmd = Command::new("podman");
    cmd.arg("exec");
    for (name, value) in &env {
        cmd.args(["-e", name]);
        cmd.env(name, value);
    }
    run(cmd.args([&container, "sh", "-c", &script])).await
}

/// `sh -c <script>` on the host, with `env` added to its environment.
pub async fn host(script: String, env: Vec<(&'static str, String)>) -> Result<CommandOutput> {
    run(Command::new("sh").args(["-c", &script]).envs(env)).await
}

async fn run(cmd: &mut Command) -> Result<CommandOutput> {
    let out = cmd.stdin(Stdio::null()).output().await?;
    Ok(CommandOutput {
        success: out.status.success(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// `podman exec [-i] [-u user] -e NAME... <container> argv...`.
///
/// Values in `env` reach the container through podman's own environment
/// (`-e NAME` without a value), so secrets never appear on a command line.
/// stdin comes from `input` (or nothing); stdout goes to `output`, written to
/// a temporary file first and renamed on success (or is returned as text).
/// A non-zero exit becomes an error carrying stderr.
pub async fn exec_io(
    container: &str,
    user: Option<&str>,
    argv: &[&str],
    env: &[(&str, &str)],
    input: Option<&std::path::Path>,
    output: Option<&std::path::Path>,
) -> Result<String> {
    let mut cmd = Command::new("podman");
    cmd.arg("exec");
    if input.is_some() {
        cmd.arg("-i");
    }
    if let Some(u) = user {
        cmd.args(["-u", u]);
    }
    for (name, value) in env {
        cmd.args(["-e", name]);
        cmd.env(name, value);
    }
    cmd.arg(container).args(argv);
    cmd.stdin(match input {
        Some(p) => Stdio::from(
            std::fs::File::open(p).map_err(|e| anyhow::anyhow!("opening {}: {e}", p.display()))?,
        ),
        None => Stdio::null(),
    });
    let tmp = output.map(|p| {
        let mut name = p.file_name().unwrap_or_default().to_os_string();
        name.push(".part");
        p.with_file_name(name)
    });
    cmd.stdout(match &tmp {
        Some(t) => Stdio::from(
            crate::fsutil::create_private(t)
                .map_err(|e| anyhow::anyhow!("creating {}: {e}", t.display()))?,
        ),
        None => Stdio::piped(),
    });
    cmd.stderr(Stdio::piped());
    // Not `output()`: it would replace the file redirections with pipes.
    let out = cmd.spawn()?.wait_with_output().await?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        if let Some(t) = &tmp {
            let _ = std::fs::remove_file(t);
        }
        bail!(
            "{} failed ({}): {}",
            argv.first().copied().unwrap_or("command"),
            out.status,
            if stderr.is_empty() {
                "no error output"
            } else {
                &stderr
            }
        );
    }
    if let (Some(t), Some(p)) = (&tmp, output) {
        std::fs::rename(t, p).map_err(|e| anyhow::anyhow!("saving {}: {e}", p.display()))?;
    }
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !stderr.is_empty() {
        text.push_str(&stderr);
    }
    Ok(text)
}

/// `podman cp <container>:<path> <dest>`.
pub async fn copy_out(container: &str, path: &str, dest: &std::path::Path) -> Result<()> {
    let out = Command::new("podman")
        .arg("cp")
        .arg(format!("{container}:{path}"))
        .arg(dest)
        .stdin(Stdio::null())
        .output()
        .await?;
    if !out.status.success() {
        bail!("podman cp: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    crate::fsutil::restrict(dest)?;
    Ok(())
}

/// `podman cp <src> <container>:<path>`.
pub async fn copy_in(src: &std::path::Path, container: &str, path: &str) -> Result<()> {
    let out = Command::new("podman")
        .arg("cp")
        .arg(src)
        .arg(format!("{container}:{path}"))
        .stdin(Stdio::null())
        .output()
        .await?;
    if !out.status.success() {
        bail!("podman cp: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}
