//! Database drivers.
//!
//! To add a database type:
//!   1. create `src/driver/<name>.rs` with a struct implementing [`Driver`],
//!   2. add a `mod` line and a match arm in [`create`],
//!   3. add a `[[connection]]` with `kind = "<name>"` to config.toml.

use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;

use crate::completion::{Candidate, Syntax};
use crate::config::{Connection, UiConfig};
use crate::model::{ActionSpec, Node, Preview, PropSection, QueryResult, ScriptKind};

mod kafka;
mod mongodb;
mod mysql;
mod postgres;
mod redis;
mod sqlite;
mod sqlserver;

/// Everything the UI needs from a database. Implementations connect lazily
/// and keep their connections internally, so they can be shared as `Arc<dyn Driver>`.
#[async_trait]
pub trait Driver: Send + Sync {
    /// Ready-made queries offered in the Query tab's Snippets menu: (label, text).
    fn snippets(&self) -> Vec<(&'static str, &'static str)> {
        Vec::new()
    }

    /// Whether [`Driver::explain`] is available.
    fn can_explain(&self) -> bool {
        false
    }

    /// The query plan of `text`, without running it.
    async fn explain(&self, _database: Option<&str>, _text: &str) -> Result<QueryResult> {
        bail!("query plans are not available for this database")
    }

    /// Label for the "database" field of the Query tab (`None` hides it).
    fn context_label(&self) -> Option<&'static str> {
        Some("Database")
    }

    /// Built-in maintenance actions shown in the Maintenance tab.
    fn builtin_actions(&self) -> Vec<ActionSpec> {
        Vec::new()
    }

    /// Connect if needed and return a short server description (version).
    async fn ping(&self) -> Result<String>;

    /// Children of `path` in the object browser; `[]` is the root.
    async fn browse(&self, path: &[String]) -> Result<Vec<Node>>;

    /// What to run when a browser node is activated.
    fn preview(&self, _path: &[String]) -> Option<Preview> {
        None
    }

    /// Value for the Query tab's context field when a query is started from a node.
    fn context_of(&self, path: &[String]) -> Option<String> {
        self.context_label()?;
        path.first().cloned()
    }

    /// "Script as …" entries offered for a browser node.
    fn scripts(&self, _path: &[String]) -> Vec<ScriptKind> {
        Vec::new()
    }

    /// Generate a script for a node. It is opened in a new Query tab, never run directly.
    async fn script(&self, _path: &[String], kind: ScriptKind) -> Result<Preview> {
        bail!("script {} is not available for this object", kind.label())
    }

    /// Sections for the Properties tab of a node; `[]` is the server itself.
    async fn properties(&self, path: &[String]) -> Result<Vec<PropSection>> {
        match path {
            [] => Ok(vec![PropSection::rows(
                "Server",
                vec![("Version".into(), self.ping().await?)],
            )]),
            _ => bail!("this object has no properties"),
        }
    }

    /// Language of the Query tab, for highlighting and suggestions.
    fn syntax(&self) -> Syntax {
        Syntax::Plain
    }

    /// Schema objects the Query tab suggests while typing, for the context
    /// `database`: tables and columns, collections, keys, topics, ...
    async fn completions(&self, _database: Option<&str>) -> Result<Vec<Candidate>> {
        Ok(Vec::new())
    }

    /// A script that recreates `database` (schema and data) in an empty
    /// database, for Export as SQL when the server has no dump tool.
    async fn script_database(&self, _database: &str) -> Result<String> {
        bail!("exporting as a SQL script is not supported for this database")
    }

    /// Run text typed in the Query tab. `database` is the context field (may be empty).
    async fn execute(&self, database: Option<&str>, text: &str) -> Result<QueryResult>;

    /// Drop cached connections (next call reconnects).
    async fn disconnect(&self) {}
}

pub fn create(conn: &Connection, ui: &UiConfig) -> Arc<dyn Driver> {
    let limit = ui.row_limit.max(1);
    match conn.kind.as_str() {
        "postgres" | "postgresql" => Arc::new(postgres::Postgres::new(conn, limit)),
        "sqlserver" | "mssql" => Arc::new(sqlserver::SqlServer::new(conn, limit)),
        "mysql" | "mariadb" => Arc::new(mysql::MySql::new(conn, limit)),
        "sqlite" | "sqlite3" => Arc::new(sqlite::Sqlite::new(conn, limit)),
        "mongodb" | "mongo" => Arc::new(mongodb::Mongo::new(conn, limit)),
        "redis" | "valkey" => Arc::new(redis::Redis::new(conn, limit)),
        "kafka" => Arc::new(kafka::Kafka::new(conn, limit)),
        other => Arc::new(NoDriver(other.to_string())),
    }
}

/// Used for `kind = "none"` (pod control only) and unknown kinds.
struct NoDriver(String);

#[async_trait]
impl Driver for NoDriver {
    fn context_label(&self) -> Option<&'static str> {
        None
    }

    async fn ping(&self) -> Result<String> {
        self.fail()
    }

    async fn browse(&self, _path: &[String]) -> Result<Vec<Node>> {
        self.fail()
    }

    async fn execute(&self, _database: Option<&str>, _text: &str) -> Result<QueryResult> {
        self.fail()
    }
}

impl NoDriver {
    fn fail<T>(&self) -> Result<T> {
        if self.0 == "none" {
            bail!("this connection only controls a pod (kind = \"none\")")
        }
        bail!(
            "database kind '{}' is not supported yet — add a driver in src/driver/",
            self.0
        )
    }
}

/// Bound a connect attempt so a stopped server fails fast instead of hanging.
pub(crate) async fn with_timeout<T>(
    what: &str,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(std::time::Duration::from_secs(8), fut).await {
        Ok(r) => r,
        Err(_) => bail!("{what}: timeout (server not ready yet, or the pod is stopped?)"),
    }
}

/// `context` field value, or the given default when empty.
pub(crate) fn pick_db<'a>(database: Option<&'a str>, default: &'a str) -> &'a str {
    match database.map(str::trim) {
        Some(d) if !d.is_empty() => d,
        _ => default,
    }
}

/// One column for the SELECT / INSERT / UPDATE / DELETE script templates.
pub(crate) struct DmlColumn {
    pub name: String,
    pub ty: String,
    pub pk: bool,
    /// Identity / computed columns are left out of INSERT and UPDATE.
    pub generated: bool,
}

/// SQL dialect details for [`dml`].
pub(crate) struct Dialect {
    pub quote: fn(&str) -> String,
    /// `true`: `SELECT TOP n`, `false`: `LIMIT n`.
    pub top: bool,
    /// Always-false condition so an unedited UPDATE/DELETE template changes nothing.
    pub never: &'static str,
}

/// SELECT / INSERT / UPDATE / DELETE templates for "Script as".
pub(crate) fn dml(
    kind: ScriptKind,
    q: &str,
    cols: &[DmlColumn],
    limit: usize,
    d: &Dialect,
) -> String {
    let quote = d.quote;
    let list = |cols: &[&DmlColumn]| {
        cols.iter()
            .map(|c| quote(&c.name))
            .collect::<Vec<_>>()
            .join(",\n    ")
    };
    let all: Vec<&DmlColumn> = cols.iter().collect();
    let writable: Vec<&DmlColumn> = cols.iter().filter(|c| !c.generated).collect();
    let keys = {
        let k: Vec<String> = cols
            .iter()
            .filter(|c| c.pk)
            .map(|c| format!("{} = ...", quote(&c.name)))
            .collect();
        if k.is_empty() {
            "<column> = ...".to_string()
        } else {
            k.join(" AND ")
        }
    };
    // `    NULL, -- name type` lines, the last one without comma.
    let values = |cols: &[&DmlColumn], assign: bool| {
        cols.iter()
            .enumerate()
            .map(|(i, c)| {
                let comma = if i + 1 < cols.len() { "," } else { "" };
                if assign {
                    format!("    {} = NULL{comma} -- {}", quote(&c.name), c.ty)
                } else {
                    format!("    NULL{comma} -- {} {}", c.name, c.ty)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    match kind {
        ScriptKind::Select if d.top => {
            format!("SELECT TOP ({limit})\n    {}\nFROM {q};", list(&all))
        }
        ScriptKind::Select => format!("SELECT\n    {}\nFROM {q}\nLIMIT {limit};", list(&all)),
        ScriptKind::Insert => format!(
            "INSERT INTO {q} (\n    {}\n) VALUES (\n{}\n);",
            list(&writable),
            values(&writable, false)
        ),
        ScriptKind::Update => {
            let set: Vec<&DmlColumn> = writable.iter().copied().filter(|c| !c.pk).collect();
            format!(
                "UPDATE {q} SET\n{}\nWHERE {} -- replace with a condition, e.g. {keys}\n;",
                values(&set, true),
                d.never
            )
        }
        ScriptKind::Delete => format!(
            "DELETE FROM {q}\nWHERE {} -- replace with a condition, e.g. {keys}\n;",
            d.never
        ),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols() -> Vec<DmlColumn> {
        vec![
            DmlColumn {
                name: "id".into(),
                ty: "int".into(),
                pk: true,
                generated: true,
            },
            DmlColumn {
                name: "name".into(),
                ty: "text".into(),
                pk: false,
                generated: false,
            },
        ]
    }

    const PG: Dialect = Dialect {
        quote: |s| format!("\"{s}\""),
        top: false,
        never: "false",
    };

    #[test]
    fn insert_skips_generated_columns() {
        let s = dml(ScriptKind::Insert, "t", &cols(), 10, &PG);
        assert!(s.contains("\"name\""));
        assert!(!s.contains("\"id\""));
    }

    #[test]
    fn update_and_delete_never_match_unedited() {
        for k in [ScriptKind::Update, ScriptKind::Delete] {
            let s = dml(k, "t", &cols(), 10, &PG);
            assert!(s.contains("WHERE false"), "{s}");
            assert!(s.contains("\"id\" = ..."), "{s}");
        }
    }

    #[test]
    fn select_uses_dialect_limit() {
        let top = Dialect {
            quote: |s| format!("[{s}]"),
            top: true,
            never: "1 = 0",
        };
        assert!(dml(ScriptKind::Select, "t", &cols(), 7, &top).starts_with("SELECT TOP (7)"));
        assert!(dml(ScriptKind::Select, "t", &cols(), 7, &PG).ends_with("LIMIT 7;"));
    }
}
