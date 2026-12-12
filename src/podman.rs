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
            PodState::Running => "Berjalan",
            PodState::Degraded => "Sebagian berjalan",
            PodState::Stopped => "Berhenti",
            PodState::Missing => "Pod tidak ada",
            PodState::Unknown => "Tidak diketahui",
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

/// `podman exec <container> sh -c <script>`.
pub async fn exec(container: String, script: String) -> Result<CommandOutput> {
    run(Command::new("podman").args(["exec", &container, "sh", "-c", &script])).await
}

/// `sh -c <script>` on the host.
pub async fn host(script: String) -> Result<CommandOutput> {
    run(Command::new("sh").args(["-c", &script])).await
}

async fn run(cmd: &mut Command) -> Result<CommandOutput> {
    let out = cmd.stdin(Stdio::null()).output().await?;
    Ok(CommandOutput {
        success: out.status.success(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}
