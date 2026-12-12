//! config.toml loading, `${VAR}` interpolation and paths.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::model::ActionSpec;

pub const DEFAULT_CONFIG: &str = include_str!("../config/default.toml");
pub const DEFAULT_CSS: &str = include_str!("../data/style.css");

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// dotenv file whose variables can be used as `${VAR}`.
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(rename = "connection", default)]
    pub connections: Vec<Connection>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub poll_seconds: u32,
    pub row_limit: usize,
    pub log_lines: usize,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            poll_seconds: 5,
            row_limit: 500,
            log_lines: 300,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// Default database / context (Postgres db, Mongo db, Redis db index, ...).
    #[serde(default)]
    pub database: Option<String>,
    /// Podman pod controlled by the start/stop switch.
    #[serde(default)]
    pub pod: Option<String>,
    /// Container used for logs and `exec` actions.
    #[serde(default)]
    pub container: Option<String>,
    /// Symbolic icon name for the sidebar (defaults per kind).
    #[serde(default)]
    pub icon: Option<String>,
    /// Show the driver's built-in maintenance actions.
    #[serde(default = "yes")]
    pub builtin_actions: bool,
    /// Free-form driver options (e.g. `auth_source` for MongoDB).
    #[serde(default)]
    pub options: toml::Table,
    #[serde(rename = "snippet", default)]
    pub snippets: Vec<Snippet>,
    #[serde(rename = "action", default)]
    pub actions: Vec<ActionSpec>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Snippet {
    pub label: String,
    pub text: String,
}

fn default_host() -> String {
    "127.0.0.1".into()
}

fn yes() -> bool {
    true
}

impl Connection {
    pub fn option_str(&self, key: &str) -> Option<String> {
        self.options
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    }

    pub fn icon_name(&self) -> String {
        if let Some(i) = &self.icon {
            return i.clone();
        }
        match self.kind.as_str() {
            "mongodb" | "mongo" => "x-office-document-symbolic",
            "redis" | "valkey" => "media-flash-symbolic",
            "kafka" => "mail-send-receive-symbolic",
            "postgres" | "postgresql" | "sqlserver" | "mssql" => "drive-harddisk-symbolic",
            _ => "network-server-symbolic",
        }
        .into()
    }

    pub fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// `~/.config/dbdeck` (or `$DBDECK_CONFIG_DIR`).
pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DBDECK_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("dbdeck")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn user_css_path() -> PathBuf {
    config_dir().join("style.css")
}

/// Load the user's config, writing the default one first if none exists.
/// Returns the config plus warnings (e.g. undefined variables).
pub fn load() -> Result<(Config, Vec<String>)> {
    let path = config_path();
    if !path.exists() {
        std::fs::create_dir_all(config_dir()).context("membuat folder konfigurasi")?;
        std::fs::write(&path, DEFAULT_CONFIG).context("menulis config.toml default")?;
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("membaca {}", path.display()))?;
    parse(&text).with_context(|| format!("di {}", path.display()))
}

pub fn parse(text: &str) -> Result<(Config, Vec<String>)> {
    let mut cfg: Config = toml::from_str(text)?;
    let mut vars = HashMap::new();
    let mut warnings = Vec::new();
    if let Some(file) = &cfg.env_file {
        let path = expand_home(file);
        match dotenvy::from_path_iter(&path) {
            Ok(iter) => {
                for item in iter {
                    match item {
                        Ok((k, v)) => {
                            vars.insert(k, v);
                        }
                        Err(e) => warnings.push(format!("{}: {e}", path.display())),
                    }
                }
            }
            Err(e) => warnings.push(format!("env_file {}: {e}", path.display())),
        }
    }
    let mut env = Interp {
        vars,
        missing: Vec::new(),
    };
    for c in &mut cfg.connections {
        c.host = env.apply(&c.host);
        for v in [&mut c.user, &mut c.password, &mut c.database]
            .into_iter()
            .flatten()
        {
            *v = env.apply(v);
        }
        for s in &mut c.snippets {
            s.text = env.apply(&s.text);
        }
        for a in &mut c.actions {
            a.command = env.apply(&a.command);
        }
        for (_, v) in c.options.iter_mut() {
            if let toml::Value::String(s) = v {
                *s = env.apply(s.as_str());
            }
        }
    }
    env.missing.sort();
    env.missing.dedup();
    for m in env.missing {
        warnings.push(format!("variabel ${{{m}}} tidak ditemukan"));
    }
    let mut seen = std::collections::HashSet::new();
    for c in &cfg.connections {
        if !seen.insert(c.id.clone()) {
            warnings.push(format!("id koneksi '{}' dipakai lebih dari sekali", c.id));
        }
    }
    Ok((cfg, warnings))
}

struct Interp {
    vars: HashMap<String, String>,
    missing: Vec<String>,
}

impl Interp {
    /// Replace every `${NAME}` with its value from the env file, then the process environment.
    fn apply(&mut self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                out.push_str(&rest[start..]);
                return out;
            };
            let name = &after[..end];
            match self
                .vars
                .get(name)
                .cloned()
                .or_else(|| std::env::var(name).ok())
            {
                Some(v) => out.push_str(&v),
                None => self.missing.push(name.to_string()),
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        out
    }
}

pub fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    Path::new(p).to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_parses() {
        let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let ids: Vec<_> = cfg.connections.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["postgres", "sqlserver", "mongodb", "redis", "kafka"]);
        let mongo = &cfg.connections[2];
        assert_eq!(mongo.option_str("auth_source").as_deref(), Some("admin"));
        assert!(
            cfg.connections
                .iter()
                .all(|c| c.pod.is_some() && c.container.is_some())
        );
    }

    #[test]
    fn interpolates_from_env_file() {
        let dir = std::env::temp_dir().join(format!("dbdeck-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let env = dir.join(".env");
        std::fs::write(&env, "DBDECK_T_USER=alice\nDBDECK_T_PASS=s3cret\n").unwrap();
        let text = format!(
            r#"
            env_file = "{}"
            [[connection]]
            id = "pg"
            name = "PG"
            kind = "postgres"
            port = 5432
            user = "${{DBDECK_T_USER}}"
            password = "pre-${{DBDECK_T_PASS}}-post"
            database = "${{DBDECK_T_MISSING}}"
            [[connection.action]]
            label = "dump"
            type = "exec"
            command = "pg_dump -U ${{DBDECK_T_USER}} {{{{db}}}}"
            "#,
            env.display()
        );
        let (cfg, warnings) = parse(&text).unwrap();
        let c = &cfg.connections[0];
        assert_eq!(c.user.as_deref(), Some("alice"));
        assert_eq!(c.password.as_deref(), Some("pre-s3cret-post"));
        assert_eq!(c.database.as_deref(), Some(""));
        assert_eq!(c.actions[0].command, "pg_dump -U alice {{db}}");
        assert_eq!(c.host, "127.0.0.1");
        assert!(warnings.iter().any(|w| w.contains("DBDECK_T_MISSING")));
        std::fs::remove_dir_all(dir).ok();
    }
}
