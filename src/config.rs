//! config.toml loading, `${VAR}` interpolation and paths.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

use crate::fsutil;
use crate::model::ActionSpec;
use crate::secret::{self, Cipher};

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
    /// Encryption of the connection to the server.
    #[serde(default)]
    pub tls: TlsMode,
    #[serde(rename = "action", default)]
    pub actions: Vec<ActionSpec>,
}

/// How the connection to the server is encrypted (`tls = "..."`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    /// `off` for this computer (localhost), `verify` for any other host.
    #[default]
    Auto,
    /// Encrypt and check the server certificate against the system's CAs.
    Verify,
    /// Encrypt, but accept any certificate (self-signed servers).
    Insecure,
    /// No encryption.
    Off,
}

impl TlsMode {
    pub const ALL: [TlsMode; 4] = [Self::Auto, Self::Verify, Self::Insecure, Self::Off];

    /// The value written in config.toml.
    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Verify => "verify",
            Self::Insecure => "insecure",
            Self::Off => "off",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.key() == key.trim())
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automatic (off on this computer, verified elsewhere)",
            Self::Verify => "Encrypted, certificate verified",
            Self::Insecure => "Encrypted, any certificate (self-signed)",
            Self::Off => "Off (not encrypted)",
        }
    }
}

/// `localhost`, a loopback address, or a Unix socket path.
pub fn is_local_host(host: &str) -> bool {
    let h = host.trim();
    let h = h
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(h);
    h.is_empty()
        || h.starts_with('/')
        || h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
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
            "postgres" | "postgresql" | "sqlserver" | "mssql" | "mysql" | "mariadb" => {
                "drive-harddisk-symbolic"
            }
            "sqlite" | "sqlite3" => "text-x-generic-symbolic",
            _ => "network-server-symbolic",
        }
        .into()
    }

    /// `tls` with `auto` resolved: `off` on this computer, `verify` elsewhere.
    pub fn tls_mode(&self) -> TlsMode {
        match self.tls {
            TlsMode::Auto if is_local_host(&self.host) => TlsMode::Off,
            TlsMode::Auto => TlsMode::Verify,
            m => m,
        }
    }

    pub fn address(&self) -> String {
        if matches!(self.kind.as_str(), "sqlite" | "sqlite3") {
            return self.database.clone().unwrap_or_default();
        }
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
/// Connection settings still in plain text are encrypted in the file first.
/// Returns the config plus warnings (e.g. undefined variables).
pub fn load() -> Result<(Config, Vec<String>)> {
    let path = config_path();
    fsutil::private_dir(&config_dir())?;
    if !path.exists() {
        fsutil::write_private(&path, DEFAULT_CONFIG).context("writing the default config.toml")?;
    }
    // Files from older versions were readable by everyone.
    for p in [path.clone(), path.with_extension("toml.bak")] {
        if p.exists() {
            fsutil::restrict(&p).with_context(|| format!("restricting {}", p.display()))?;
        }
    }
    let mut text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut warnings = Vec::new();
    match seal_plain_fields(&text) {
        // Never write the real file with the unit tests' fixed key.
        Ok(Some(sealed)) if !secret::using_test_key() => {
            // The backup gets the sealed text too: the previous one is in clear.
            replace_config(&path, &sealed, &sealed)?;
            text = sealed;
        }
        Ok(Some(_)) => {}
        Ok(None) => {}
        Err(e) => warnings.push(format!(
            "connection settings in config.toml are not encrypted: {e:#}"
        )),
    }
    let (cfg, more) = parse(&text).with_context(|| format!("in {}", path.display()))?;
    warnings.extend(more);
    warnings.extend(secret::warning());
    Ok((cfg, warnings))
}

pub fn parse(text: &str) -> Result<(Config, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut root: toml::Table = toml::from_str(text)?;
    unseal_connections(&mut root, &mut warnings);
    let mut cfg: Config = toml::Value::Table(root).try_into()?;
    let mut vars = HashMap::new();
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
        for a in &mut c.actions {
            a.written_command = a.command.clone();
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
    /// A [`TlsMode::key`]; empty or `auto` is left out.
    pub tls: String,
}

pub fn default_port(kind: &str) -> u16 {
    match kind {
        "postgres" | "postgresql" => 5432,
        "sqlserver" | "mssql" => 1433,
        "mysql" | "mariadb" => 3306,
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

// ── Encrypted connection settings ──
//
// Every value of a `[[connection]]` table except its actions is stored sealed
// (see `secret`): the plain value is written as a TOML value (`"text"`, `5432`,
// `{ a = 1 }`) and encrypted as a whole, so any type survives the round trip.
// Plain values typed by hand still load, and are sealed the next time the
// file is loaded or changed.

/// Keys of a `[[connection]]` that are stored encrypted: all but its actions.
fn is_sealed_key(key: &str) -> bool {
    key != "action"
}

fn item_is_sealed(item: &toml_edit::Item) -> bool {
    item.as_str().is_some_and(secret::is_sealed)
}

fn has_plain_fields(t: &toml_edit::Table) -> bool {
    t.iter()
        .any(|(k, item)| is_sealed_key(k) && !item_is_sealed(item))
}

/// The cipher for writing into `text`. A new key may only be created while the
/// file holds no sealed value yet.
fn write_cipher(text: &str) -> Result<Arc<Cipher>> {
    secret::cipher(!text.contains(secret::PREFIX))
}

fn seal_value(c: &Cipher, v: &toml::Value) -> toml_edit::Value {
    toml_edit::Value::from(c.seal(&v.to_string()))
}

fn unseal_value(c: &Cipher, sealed: &str) -> Result<toml::Value> {
    let plain = c.open(sealed)?;
    let mut t: toml::Table = toml::from_str(&format!("v = {plain}"))
        .context("the decrypted value is not a TOML value")?;
    t.remove("v").context("the decrypted value is empty")
}

/// Seal every plain value of a connection table, keeping spacing and comments.
fn seal_table(t: &mut toml_edit::Table, c: &Cipher) -> Result<()> {
    let keys: Vec<String> = t
        .iter()
        .filter(|(k, item)| is_sealed_key(k) && !item_is_sealed(item))
        .map(|(k, _)| k.to_string())
        .collect();
    for k in keys {
        let Some(item) = t.get(&k).cloned() else {
            continue;
        };
        let decor = item.as_value().map(|v| v.decor().clone());
        let Ok(mut v) = item.into_value() else {
            continue;
        };
        v.decor_mut().clear();
        let plain: toml::Value = unseal_plain(&v.to_string())
            .with_context(|| format!("reading `{k}` of a connection"))?;
        let mut sealed = seal_value(c, &plain);
        if let Some(d) = decor {
            *sealed.decor_mut() = d;
        }
        t.insert(&k, toml_edit::Item::Value(sealed));
    }
    Ok(())
}

fn unseal_plain(repr: &str) -> Result<toml::Value> {
    let mut t: toml::Table = toml::from_str(&format!("v = {repr}"))?;
    t.remove("v").context("empty value")
}

/// Encrypt the plain values of every connection in config.toml text.
/// `None` when there is nothing to encrypt (the keyring is then not touched).
pub fn seal_plain_fields(text: &str) -> Result<Option<String>> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    let Some(list) = doc
        .get_mut("connection")
        .and_then(|i| i.as_array_of_tables_mut())
    else {
        return Ok(None);
    };
    if !list.iter().any(has_plain_fields) {
        return Ok(None);
    }
    let c = write_cipher(text)?;
    for t in list.iter_mut() {
        seal_table(t, &c)?;
    }
    Ok(Some(doc.to_string()))
}

/// Decrypt the sealed values of every connection before deserializing.
/// A connection that cannot be decrypted is left out, with a warning.
fn unseal_connections(root: &mut toml::Table, warnings: &mut Vec<String>) {
    let Some(toml::Value::Array(list)) = root.get_mut("connection") else {
        return;
    };
    let mut cipher: Option<std::result::Result<Arc<Cipher>, String>> = None;
    let mut n = 0;
    list.retain_mut(|item| {
        n += 1;
        let Some(t) = item.as_table_mut() else {
            return true;
        };
        match unseal_table(t, &mut cipher) {
            Ok(()) => true,
            Err(e) => {
                warnings.push(format!("connection #{n} in config.toml was skipped: {e:#}"));
                false
            }
        }
    });
}

fn unseal_table(
    t: &mut toml::Table,
    cipher: &mut Option<std::result::Result<Arc<Cipher>, String>>,
) -> Result<()> {
    for (k, v) in t.iter_mut() {
        let Some(sealed) = v
            .as_str()
            .filter(|s| secret::is_sealed(s))
            .map(str::to_owned)
        else {
            continue;
        };
        let c = cipher
            .get_or_insert_with(|| secret::cipher(false).map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow!("{e}"))?;
        *v = unseal_value(c, &sealed).with_context(|| format!("decrypting `{k}`"))?;
    }
    Ok(())
}

/// The plain value of `key` in a connection table, decrypted if sealed.
fn field_value(t: &toml_edit::Table, key: &str) -> Result<Option<toml::Value>> {
    let Some(item) = t.get(key) else {
        return Ok(None);
    };
    if let Some(s) = item.as_str().filter(|s| secret::is_sealed(s)) {
        let c = secret::cipher(false)?;
        return unseal_value(&c, s)
            .with_context(|| format!("decrypting `{key}`"))
            .map(Some);
    }
    let Ok(mut v) = item.clone().into_value() else {
        return Ok(None);
    };
    v.decor_mut().clear();
    unseal_plain(&v.to_string()).map(Some)
}

fn field_text(t: &toml_edit::Table, key: &str) -> Result<String> {
    Ok(field_value(t, key)?
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default())
}

/// Index of the connection with this id. Connections that cannot be
/// decrypted never match.
fn find_connection(list: &toml_edit::ArrayOfTables, id: &str) -> Option<usize> {
    list.iter()
        .position(|t| field_text(t, "id").is_ok_and(|v| v == id))
}

/// The dialog's fields as plain TOML values, in file order; empty ones are `None`.
fn form_values(c: &NewConnection) -> Vec<(&'static str, Option<toml::Value>)> {
    let text = |v: &str| {
        let v = v.trim();
        (!v.is_empty()).then(|| toml::Value::String(v.to_string()))
    };
    let tls = TlsMode::from_key(&c.tls).filter(|m| *m != TlsMode::Auto);
    vec![
        ("id", text(&c.id)),
        ("name", text(&c.name)),
        ("kind", text(&c.kind)),
        ("host", text(&c.host)),
        (
            "port",
            (c.port != 0).then(|| toml::Value::Integer(i64::from(c.port))),
        ),
        ("user", text(&c.user)),
        // Passwords are kept verbatim (spaces may matter); the rest is trimmed.
        (
            "password",
            (!c.password.is_empty()).then(|| toml::Value::String(c.password.clone())),
        ),
        ("database", text(&c.database)),
        ("pod", text(&c.pod)),
        ("container", text(&c.container)),
        ("tls", tls.map(|m| toml::Value::String(m.key().into()))),
    ]
}

/// Append a `[[connection]]` to config.toml text, keeping comments and layout.
/// Its values are written encrypted.
pub fn add_connection_to(text: &str, c: &NewConnection) -> Result<String> {
    use toml_edit::{ArrayOfTables, DocumentMut, Item, Table};
    check_fields(c)?;
    let mut doc: DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    if !doc.contains_key("connection") {
        doc.insert("connection", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    let list = doc["connection"]
        .as_array_of_tables_mut()
        .context("`connection` in config.toml is not a [[connection]] list")?;
    if find_connection(list, &c.id).is_some() {
        anyhow::bail!("id '{}' is already used by another connection", c.id);
    }
    let cipher = write_cipher(text)?;
    let mut t = Table::new();
    // No name in the comment: it would be in clear.
    t.decor_mut().set_prefix("\n");
    for (k, v) in form_values(c) {
        if let Some(v) = v {
            t.insert(k, Item::Value(seal_value(&cipher, &v)));
        }
    }
    list.push(t);
    for t in list.iter_mut() {
        seal_table(t, &cipher)?;
    }
    let out = doc.to_string();
    parse(&out).context("the resulting config.toml is not valid")?;
    Ok(out)
}

/// Remove the `[[connection]]` with this id (with its actions and other sub-tables).
pub fn remove_connection_from(text: &str, id: &str) -> Result<String> {
    use toml_edit::DocumentMut;
    let mut doc: DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    let list = doc
        .get_mut("connection")
        .and_then(|i| i.as_array_of_tables_mut())
        .context("there is no [[connection]] in config.toml")?;
    let idx = find_connection(list, id)
        .with_context(|| format!("connection '{id}' is not in config.toml"))?;
    list.remove(idx);
    Ok(doc.to_string())
}

/// Raw (decrypted, not interpolated) form fields of a connection in config.toml text.
pub fn connection_fields_in(text: &str, id: &str) -> Result<NewConnection> {
    let doc: toml_edit::DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    let list = doc
        .get("connection")
        .and_then(|i| i.as_array_of_tables())
        .with_context(|| format!("connection '{id}' is not in config.toml"))?;
    let t = find_connection(list, id)
        .and_then(|i| list.get(i))
        .with_context(|| format!("connection '{id}' is not in config.toml"))?;
    let s = |k: &str| field_text(t, k);
    let host = s("host")?;
    Ok(NewConnection {
        id: s("id")?,
        name: s("name")?,
        kind: s("kind")?,
        host: if host.is_empty() {
            default_host()
        } else {
            host
        },
        port: field_value(t, "port")?
            .and_then(|v| v.as_integer())
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(0),
        user: s("user")?,
        password: s("password")?,
        database: s("database")?,
        pod: s("pod")?,
        container: s("container")?,
        tls: s("tls")?,
    })
}

pub fn connection_fields(id: &str) -> Result<NewConnection> {
    let path = config_path();
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    connection_fields_in(&text, id)
}

/// Change the form fields of the connection `old_id`. Everything else in its table
/// (actions, options, icon, comments) is kept; emptied fields are removed.
/// Changed values are written encrypted; unchanged ones are left as they are.
pub fn update_connection_in(text: &str, old_id: &str, c: &NewConnection) -> Result<String> {
    use toml_edit::{DocumentMut, Item};
    check_fields(c)?;
    let mut doc: DocumentMut = text.parse().context("config.toml is not valid TOML")?;
    let list = doc
        .get_mut("connection")
        .and_then(|i| i.as_array_of_tables_mut())
        .context("there is no [[connection]] in config.toml")?;
    if c.id != old_id && find_connection(list, &c.id).is_some() {
        anyhow::bail!("id '{}' is already used by another connection", c.id);
    }
    let idx = find_connection(list, old_id)
        .with_context(|| format!("connection '{old_id}' is not in config.toml"))?;
    let cipher = write_cipher(text)?;
    let t = list.get_mut(idx).expect("index from find_connection");
    for (k, new) in form_values(c) {
        let old = field_value(t, k)?;
        match (new, t.get_mut(k).and_then(|i| i.as_value_mut())) {
            // Same value: leave the line exactly as written.
            (Some(n), Some(_)) if old.as_ref() == Some(&n) => {}
            // Changed: keep the key's spacing and trailing comment.
            (Some(n), Some(slot)) => {
                let decor = slot.decor().clone();
                *slot = seal_value(&cipher, &n);
                *slot.decor_mut() = decor;
            }
            (Some(n), None) => {
                t.insert(k, Item::Value(seal_value(&cipher, &n)));
            }
            (None, _) => {
                t.remove(k);
            }
        }
    }
    for t in list.iter_mut() {
        seal_table(t, &cipher)?;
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
    replace_config(path, &out, &text)
}

/// Write `text` to config.toml and `backup` to config.toml.bak, both owner-only.
/// A temporary file and a rename keep a crash from leaving a half-written config.
fn replace_config(path: &Path, text: &str, backup: &str) -> Result<()> {
    fsutil::write_private(&path.with_extension("toml.bak"), backup)
        .context("writing config.toml.bak")?;
    let tmp = path.with_extension("toml.tmp");
    fsutil::write_private(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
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
        assert!(
            !out.contains("10.0.0.5") && !out.contains("\"two\""),
            "values are encrypted"
        );
        assert!(
            !out.contains("id = \"postgres\""),
            "existing connections are encrypted too"
        );
        let (cfg, warnings) = parse(&out).unwrap();
        assert!(
            warnings.iter().all(|w| !w.contains("skipped")),
            "{warnings:?}"
        );
        let c = cfg.connections.last().unwrap();
        assert_eq!(
            (c.id.as_str(), c.name.as_str(), c.port),
            ("pg2", "PG \"two\"", 5433)
        );
        assert_eq!(c.password.as_deref(), Some("p@ss \\ 'x'"));
        assert_eq!(c.database, None, "empty fields are left out");
        assert_eq!(cfg.connections.len(), 6);
        // The other connections keep their actions.
        let orig: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        for (a, b) in orig.connections.iter().zip(&cfg.connections) {
            assert_eq!(a.actions.len(), b.actions.len());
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
        assert!(
            parse(&added)
                .unwrap()
                .0
                .connections
                .iter()
                .any(|c| c.id == "pg2")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("config.toml.bak")).unwrap(),
            DEFAULT_CONFIG
        );
        use std::os::unix::fs::PermissionsExt;
        for f in ["config.toml", "config.toml.bak"] {
            let mode = std::fs::metadata(dir.join(f)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{f} is owner-only");
        }
        // A failing edit leaves the file untouched.
        assert!(edit_config_at(&path, |t| remove_connection_from(t, "nope")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), added);
        edit_config_at(&path, |t| remove_connection_from(t, "pg2")).unwrap();
        let left = parse(&std::fs::read_to_string(&path).unwrap()).unwrap().0;
        assert!(left.connections.iter().all(|c| c.id != "pg2"));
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
            out.lines()
                .any(|l| l.starts_with("port = \"enc:v1:") && l.ends_with("   # default port")),
            "trailing comment kept"
        );
        let cfg = parse(&out).unwrap().0;
        let orig = parse(DEFAULT_CONFIG).unwrap().0;
        let (a, b) = (&orig.connections[0], &cfg.connections[0]);
        assert_eq!(
            (b.id.as_str(), b.name.as_str(), b.port),
            ("pg-main", "Postgres main", 6543)
        );
        assert_eq!(b.container, None, "emptied field removed");
        assert_eq!(b.user, a.user);
        assert_eq!(b.actions.len(), a.actions.len());
        // Unchanged fields leave the (encrypted) text identical.
        let sealed = seal_plain_fields(DEFAULT_CONFIG).unwrap().unwrap();
        let same = connection_fields_in(&sealed, "redis").unwrap();
        assert_eq!(
            update_connection_in(&sealed, "redis", &same).unwrap(),
            sealed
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
        let cfg = parse(&out).unwrap().0;
        assert_eq!(cfg.connections.len(), 1);
    }

    #[test]
    fn remove_drops_connection_with_its_children() {
        let out = remove_connection_from(DEFAULT_CONFIG, "postgres").unwrap();
        let cfg = parse(&out).unwrap().0;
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
        let back = parse(&remove_connection_from(&added, "pg2").unwrap())
            .unwrap()
            .0;
        assert_eq!(back.connections.len(), orig.connections.len());
    }

    #[test]
    fn sealing_keeps_every_value_and_hides_it() {
        let sealed = seal_plain_fields(DEFAULT_CONFIG).unwrap().unwrap();
        assert_eq!(
            seal_plain_fields(&sealed).unwrap(),
            None,
            "nothing left to seal"
        );
        for secret in [
            "\"${POSTGRES_PASSWORD}\"",
            "postgres-server",
            "auth_source =",
            "27017",
        ] {
            assert!(!sealed.contains(secret), "{secret} is in clear");
        }
        assert!(sealed.contains("pg_dumpall"), "actions stay readable");
        assert!(
            sealed.contains("# ───────────────────────────── Redis"),
            "comments kept"
        );
        let (plain, _) = parse(DEFAULT_CONFIG).unwrap();
        let (back, warnings) = parse(&sealed).unwrap();
        assert!(
            warnings.iter().all(|w| !w.contains("skipped")),
            "{warnings:?}"
        );
        assert_eq!(plain.connections.len(), back.connections.len());
        for (a, b) in plain.connections.iter().zip(&back.connections) {
            assert_eq!(
                (
                    &a.id,
                    &a.name,
                    &a.kind,
                    &a.host,
                    a.port,
                    &a.user,
                    &a.password
                ),
                (
                    &b.id,
                    &b.name,
                    &b.kind,
                    &b.host,
                    b.port,
                    &b.user,
                    &b.password
                )
            );
            assert_eq!(
                (&a.database, &a.pod, &a.container),
                (&b.database, &b.pod, &b.container)
            );
            assert_eq!(a.options, b.options);
            assert_eq!(a.actions.len(), b.actions.len());
        }
    }

    #[test]
    fn plain_values_typed_by_hand_are_sealed() {
        let sealed = seal_plain_fields(DEFAULT_CONFIG).unwrap().unwrap();
        // The user replaces the encrypted host of redis with a plain one.
        let mut lines: Vec<String> = sealed.lines().map(str::to_owned).collect();
        let redis = lines.iter().position(|l| l.contains("── Redis")).unwrap();
        let host = redis
            + lines[redis..]
                .iter()
                .position(|l| l.starts_with("host = "))
                .unwrap();
        lines[host] = "host = \"10.1.2.3\"  # moved".into();
        let edited = lines.join("\n");
        let (cfg, _) = parse(&edited).unwrap();
        assert_eq!(cfg.connections[3].host, "10.1.2.3");
        let resealed = seal_plain_fields(&edited).unwrap().unwrap();
        assert!(!resealed.contains("10.1.2.3"));
        assert!(resealed.contains("  # moved"));
        assert_eq!(parse(&resealed).unwrap().0.connections[3].host, "10.1.2.3");
    }

    #[test]
    fn undecryptable_connection_is_skipped_with_a_warning() {
        let other = crate::secret::Cipher::new(&[9; 32]);
        let text = format!(
            "[[connection]]\nid = \"{}\"\nname = \"x\"\nkind = \"redis\"\n\
             [[connection]]\nid = \"ok\"\nname = \"ok\"\nkind = \"redis\"\n",
            other.seal("\"lost\"")
        );
        let (cfg, warnings) = parse(&text).unwrap();
        assert_eq!(cfg.connections.len(), 1);
        assert_eq!(cfg.connections[0].id, "ok");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("connection #1") && w.contains("skipped"))
        );
        // It cannot be found (or edited) either, and the rest still can.
        assert!(connection_fields_in(&text, "lost").is_err());
        assert!(remove_connection_from(&text, "ok").is_ok());
    }

    #[test]
    fn tls_mode_resolves_by_host() {
        let mut c = parse(DEFAULT_CONFIG).unwrap().0.connections.remove(0);
        assert_eq!(c.tls, TlsMode::Auto);
        assert_eq!(c.tls_mode(), TlsMode::Off, "localhost");
        c.host = "db.example.com".into();
        assert_eq!(c.tls_mode(), TlsMode::Verify);
        c.tls = TlsMode::Insecure;
        assert_eq!(c.tls_mode(), TlsMode::Insecure);
        for h in [
            "localhost",
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "[::1]",
            "/run/postgresql",
            "",
        ] {
            assert!(is_local_host(h), "{h}");
        }
        for h in ["10.0.0.5", "192.168.1.2", "db.example.com", "::2"] {
            assert!(!is_local_host(h), "{h}");
        }
        // The dialog's choice is stored (encrypted) and read back.
        let mut n = new_conn();
        n.tls = "insecure".into();
        let out = add_connection_to("", &n).unwrap();
        assert!(!out.contains("insecure"));
        assert_eq!(parse(&out).unwrap().0.connections[0].tls, TlsMode::Insecure);
        assert_eq!(connection_fields_in(&out, "pg2").unwrap().tls, "insecure");
        n.tls = "auto".into();
        let out = update_connection_in(&out, "pg2", &n).unwrap();
        assert_eq!(parse(&out).unwrap().0.connections[0].tls, TlsMode::Auto);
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
        assert_eq!(
            c.actions[0].written_command, "pg_dump -U ${DBDECK_T_USER} {{db}}",
            "confirmations show the command as written"
        );
        assert_eq!(c.host, "127.0.0.1");
        assert!(warnings.iter().any(|w| w.contains("DBDECK_T_MISSING")));
        std::fs::remove_dir_all(dir).ok();
    }
}
