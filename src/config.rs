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
        std::fs::create_dir_all(config_dir()).context("creating the configuration folder")?;
        std::fs::write(&path, DEFAULT_CONFIG).context("writing the default config.toml")?;
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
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
        warnings.push(format!("variable ${{{m}}} not found"));
    }
    let mut seen = std::collections::HashSet::new();
    for c in &cfg.connections {
        if !seen.insert(c.id.clone()) {
            warnings.push(format!("connection id '{}' is used more than once", c.id));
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

/// Fields of a connection created from the connection dialog.
/// Empty strings are left out of config.toml.
#[derive(Clone, Debug, Default)]
pub struct NewConnection {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
    pub pod: String,
    pub container: String,
}

/// Default port of a connection kind (0 = none).
pub fn default_port(kind: &str) -> u16 {
    match kind {
        "postgres" | "postgresql" => 5432,
        "sqlserver" | "mssql" => 1433,
        "mongodb" | "mongo" => 27017,
        "redis" | "valkey" => 6379,
        "kafka" => 9092,
        _ => 0,
    }
}

/// Connection ids must be short slugs: letters, digits, `-` and `_`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Append a `[[connection]]` to config.toml text, keeping comments and layout.
pub fn add_connection_to(text: &str, c: &NewConnection) -> Result<String> {
    use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};
    check_fields(c)?;
    let mut doc: DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    if !doc.contains_key("connection") {
        doc.insert("connection", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    let list = doc["connection"]
        .as_array_of_tables_mut()
        .context("`connection` in config.toml is not a [[connection]] list")?;
    if list
        .iter()
        .any(|t| t.get("id").and_then(|v| v.as_str()) == Some(c.id.as_str()))
    {
        anyhow::bail!("id '{}' is already used by another connection", c.id);
    }
    let mut t = Table::new();
    t.decor_mut()
        .set_prefix(format!("\n# ── {} ──\n", c.name.replace('\n', " ")));
    for (k, v) in [
        ("id", &c.id),
        ("name", &c.name),
        ("kind", &c.kind),
        ("host", &c.host),
    ] {
        t.insert(k, value(v.trim()));
    }
    if c.port != 0 {
        t.insert("port", value(i64::from(c.port)));
    }
    for (k, v) in [
        ("user", &c.user),
        ("password", &c.password),
        ("database", &c.database),
        ("pod", &c.pod),
        ("container", &c.container),
    ] {
        // Passwords are kept verbatim (spaces may matter); the rest is trimmed.
        let v = if k == "password" {
            v.as_str()
        } else {
            v.trim()
        };
        if !v.is_empty() {
            t.insert(k, value(v));
        }
    }
    list.push(t);
    let out = doc.to_string();
    parse(&out).context("the resulting config.toml is not valid")?;
    Ok(out)
}

/// Remove the `[[connection]]` with this id (with its snippets and actions).
pub fn remove_connection_from(text: &str, id: &str) -> Result<String> {
    use toml_edit::DocumentMut;
    let mut doc: DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    let list = doc
        .get_mut("connection")
        .and_then(|i| i.as_array_of_tables_mut())
        .context("there is no [[connection]] in config.toml")?;
    let idx = list
        .iter()
        .position(|t| t.get("id").and_then(|v| v.as_str()) == Some(id))
        .with_context(|| format!("connection '{id}' is not in config.toml"))?;
    list.remove(idx);
    Ok(doc.to_string())
}

/// Keys of a `[[connection]]` that the connection dialog edits, in file order.
const FORM_KEYS: [&str; 10] = [
    "id",
    "name",
    "kind",
    "host",
    "port",
    "user",
    "password",
    "database",
    "pod",
    "container",
];

/// Raw (not interpolated) form fields of a connection in config.toml text.
pub fn connection_fields_in(text: &str, id: &str) -> Result<NewConnection> {
    let doc: toml_edit::DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    let t = doc
        .get("connection")
        .and_then(|i| i.as_array_of_tables())
        .and_then(|l| {
            l.iter()
                .find(|t| t.get("id").and_then(|v| v.as_str()) == Some(id))
        })
        .with_context(|| format!("connection '{id}' is not in config.toml"))?;
    let s = |k: &str| {
        t.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    Ok(NewConnection {
        id: s("id"),
        name: s("name"),
        kind: s("kind"),
        host: t
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or("127.0.0.1")
            .to_string(),
        port: t
            .get("port")
            .and_then(|v| v.as_integer())
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(0),
        user: s("user"),
        password: s("password"),
        database: s("database"),
        pod: s("pod"),
        container: s("container"),
    })
}

pub fn connection_fields(id: &str) -> Result<NewConnection> {
    let path = config_path();
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    connection_fields_in(&text, id)
}

/// Change the form fields of the connection `old_id`. Everything else in its table
/// (snippets, actions, options, icon, comments) is kept; emptied fields are removed.
pub fn update_connection_in(text: &str, old_id: &str, c: &NewConnection) -> Result<String> {
    use toml_edit::{DocumentMut, Value, value};
    check_fields(c)?;
    let mut doc: DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    let list = doc
        .get_mut("connection")
        .and_then(|i| i.as_array_of_tables_mut())
        .context("there is no [[connection]] in config.toml")?;
    let id_of = |t: &toml_edit::Table| t.get("id").and_then(|v| v.as_str()).map(str::to_owned);
    if c.id != old_id
        && list
            .iter()
            .any(|t| id_of(t).as_deref() == Some(c.id.as_str()))
    {
        anyhow::bail!("id '{}' is already used by another connection", c.id);
    }
    let t = list
        .iter_mut()
        .find(|t| id_of(t).as_deref() == Some(old_id))
        .with_context(|| format!("connection '{old_id}' is not in config.toml"))?;
    let port = (c.port != 0).then(|| i64::from(c.port));
    for k in FORM_KEYS {
        let new: Option<Value> = match k {
            "port" => port.map(Value::from),
            "password" => Some(c.password.clone())
                .filter(|v| !v.is_empty())
                .map(Value::from),
            _ => {
                let v = match k {
                    "id" => &c.id,
                    "name" => &c.name,
                    "kind" => &c.kind,
                    "host" => &c.host,
                    "user" => &c.user,
                    "database" => &c.database,
                    "pod" => &c.pod,
                    _ => &c.container,
                };
                Some(v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .map(Value::from)
            }
        };
        match (new, t.get_mut(k).and_then(|i| i.as_value_mut())) {
            // Same value: leave the line exactly as written.
            (Some(n), Some(old)) if old.to_string().trim() == n.to_string().trim() => {}
            // Changed: keep the key's spacing and trailing comment.
            (Some(n), Some(old)) => {
                let decor = old.decor().clone();
                *old = n;
                *old.decor_mut() = decor;
            }
            (Some(n), None) => {
                t.insert(k, value(n));
            }
            (None, _) => {
                t.remove(k);
            }
        }
    }
    let out = doc.to_string();
    parse(&out).context("the resulting config.toml is not valid")?;
    Ok(out)
}

pub fn update_connection(old_id: &str, c: &NewConnection) -> Result<()> {
    edit_config(|text| update_connection_in(text, old_id, c))
}

fn check_fields(c: &NewConnection) -> Result<()> {
    if !valid_id(&c.id) {
        anyhow::bail!("id '{}' is not valid: use letters, digits, - or _", c.id);
    }
    if c.name.trim().is_empty() {
        anyhow::bail!("the connection name is empty");
    }
    Ok(())
}

/// Connection as it would be loaded (with `${VAR}` filled in), for "Test connection".
/// `editing`: id of the connection being edited (it is replaced instead of added).
pub fn preview_connection(
    c: &NewConnection,
    editing: Option<&str>,
) -> Result<(Connection, UiConfig)> {
    let text = std::fs::read_to_string(config_path()).unwrap_or_default();
    let text = match editing {
        Some(old) => update_connection_in(&text, old, c)?,
        None => add_connection_to(&text, c)?,
    };
    let (cfg, _) = parse(&text)?;
    let conn = cfg
        .connections
        .into_iter()
        .rfind(|x| x.id == c.id)
        .context("the new connection could not be read back")?;
    Ok((conn, cfg.ui))
}

pub fn add_connection(c: &NewConnection) -> Result<()> {
    edit_config(|text| add_connection_to(text, c))
}

pub fn remove_connection(id: &str) -> Result<()> {
    edit_config(|text| remove_connection_from(text, id))
}

/// Rewrite config.toml through `f`, keeping the previous version as config.toml.bak.
fn edit_config(f: impl FnOnce(&str) -> Result<String>) -> Result<()> {
    edit_config_at(&config_path(), f)
}

fn edit_config_at(path: &Path, f: impl FnOnce(&str) -> Result<String>) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let out = f(&text)?;
    std::fs::write(path.with_extension("toml.bak"), &text).context("writing config.toml.bak")?;
    // Write a temp file and rename, so a crash never leaves a half-written config.
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, out).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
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

    fn new_conn() -> NewConnection {
        NewConnection {
            id: "pg2".into(),
            name: "PG \"two\"".into(),
            kind: "postgres".into(),
            host: "10.0.0.5".into(),
            port: 5433,
            user: "${POSTGRES_USER}".into(),
            password: "p@ss \\ 'x'".into(),
            ..Default::default()
        }
    }

    #[test]
    fn add_keeps_comments_and_quotes_values() {
        let out = add_connection_to(DEFAULT_CONFIG, &new_conn()).unwrap();
        assert!(
            out.starts_with(&DEFAULT_CONFIG[..200]),
            "header comments kept"
        );
        assert!(
            out.contains("# ─── PostgreSQL") || out.contains("PostgreSQL ─"),
            "section banners kept"
        );
        let cfg: Config = toml::from_str(&out).unwrap();
        let c = cfg.connections.last().unwrap();
        assert_eq!(
            (c.id.as_str(), c.name.as_str(), c.port),
            ("pg2", "PG \"two\"", 5433)
        );
        assert_eq!(c.password.as_deref(), Some("p@ss \\ 'x'"));
        assert_eq!(c.database, None, "empty fields are left out");
        assert_eq!(cfg.connections.len(), 6);
        // The other connections keep their snippets and actions.
        let orig: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        for (a, b) in orig.connections.iter().zip(&cfg.connections) {
            assert_eq!(
                (a.snippets.len(), a.actions.len()),
                (b.snippets.len(), b.actions.len())
            );
        }
    }

    #[test]
    fn add_rejects_duplicate_and_bad_ids() {
        let mut c = new_conn();
        c.id = "postgres".into();
        assert!(add_connection_to(DEFAULT_CONFIG, &c).is_err());
        c.id = "bad id".into();
        assert!(add_connection_to(DEFAULT_CONFIG, &c).is_err());
        let mut c = new_conn();
        c.name = " ".into();
        assert!(add_connection_to(DEFAULT_CONFIG, &c).is_err());
    }

    #[test]
    fn edits_on_disk_keep_a_backup() {
        let dir = std::env::temp_dir().join(format!("dbdeck-edit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, DEFAULT_CONFIG).unwrap();
        edit_config_at(&path, |t| add_connection_to(t, &new_conn())).unwrap();
        let added = std::fs::read_to_string(&path).unwrap();
        assert!(added.contains("id = \"pg2\""));
        assert_eq!(
            std::fs::read_to_string(dir.join("config.toml.bak")).unwrap(),
            DEFAULT_CONFIG
        );
        // A failing edit leaves the file untouched.
        assert!(edit_config_at(&path, |t| remove_connection_from(t, "nope")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), added);
        edit_config_at(&path, |t| remove_connection_from(t, "pg2")).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("pg2"));
        assert!(!dir.join("config.toml.tmp").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn edit_changes_only_form_fields() {
        let text = DEFAULT_CONFIG.replace("port = 5432", "port = 5432   # default port");
        let mut c = connection_fields_in(&text, "postgres").unwrap();
        assert_eq!(
            c.password, "${POSTGRES_PASSWORD}",
            "raw value, not interpolated"
        );
        assert_eq!(c.port, 5432);
        c.id = "pg-main".into();
        c.name = "Postgres main".into();
        c.port = 6543;
        c.container.clear();
        let out = update_connection_in(&text, "postgres", &c).unwrap();
        assert!(
            out.contains("port = 6543   # default port"),
            "trailing comment kept"
        );
        let cfg: Config = toml::from_str(&out).unwrap();
        let orig: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let (a, b) = (&orig.connections[0], &cfg.connections[0]);
        assert_eq!(
            (b.id.as_str(), b.name.as_str(), b.port),
            ("pg-main", "Postgres main", 6543)
        );
        assert_eq!(b.container, None, "emptied field removed");
        assert_eq!(b.user, a.user);
        assert_eq!(
            (b.snippets.len(), b.actions.len()),
            (a.snippets.len(), a.actions.len())
        );
        // Unchanged fields leave the text identical.
        let same = connection_fields_in(DEFAULT_CONFIG, "redis").unwrap();
        assert_eq!(
            update_connection_in(DEFAULT_CONFIG, "redis", &same).unwrap(),
            DEFAULT_CONFIG
        );
    }

    #[test]
    fn edit_rejects_taken_id() {
        let mut c = connection_fields_in(DEFAULT_CONFIG, "redis").unwrap();
        c.id = "kafka".into();
        assert!(update_connection_in(DEFAULT_CONFIG, "redis", &c).is_err());
        assert!(update_connection_in(DEFAULT_CONFIG, "nope", &c).is_err());
    }

    #[test]
    fn add_to_empty_config() {
        let out = add_connection_to("", &new_conn()).unwrap();
        let cfg: Config = toml::from_str(&out).unwrap();
        assert_eq!(cfg.connections.len(), 1);
    }

    #[test]
    fn remove_drops_connection_with_its_children() {
        let out = remove_connection_from(DEFAULT_CONFIG, "postgres").unwrap();
        let cfg: Config = toml::from_str(&out).unwrap();
        let ids: Vec<_> = cfg.connections.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["sqlserver", "mongodb", "redis", "kafka"]);
        assert!(!out.contains("pg_dumpall"), "postgres actions removed");
        assert!(out.contains("env_file"), "top-level settings kept");
        let orig: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(
            cfg.connections[0].actions.len(),
            orig.connections[1].actions.len()
        );
        assert!(remove_connection_from(DEFAULT_CONFIG, "nope").is_err());
        // Add then remove gives the connections back unchanged.
        let added = add_connection_to(DEFAULT_CONFIG, &new_conn()).unwrap();
        let back: Config = toml::from_str(&remove_connection_from(&added, "pg2").unwrap()).unwrap();
        assert_eq!(back.connections.len(), orig.connections.len());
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
