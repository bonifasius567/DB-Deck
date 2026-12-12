//! Database drivers.
//!
//! To add a database type:
//!   1. create `src/driver/<name>.rs` with a struct implementing [`Driver`],
//!   2. add a `mod` line and a match arm in [`create`],
//!   3. add a `[[connection]]` with `kind = "<name>"` to config.toml.

use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;

use crate::config::{Connection, UiConfig};
use crate::model::{ActionSpec, Node, Preview, QueryResult};

mod kafka;
mod mongodb;
mod postgres;
mod redis;
mod sqlserver;

/// Everything the UI needs from a database. Implementations connect lazily
/// and keep their connections internally, so they can be shared as `Arc<dyn Driver>`.
#[async_trait]
pub trait Driver: Send + Sync {
    /// Placeholder text for the query editor.
    fn query_hint(&self) -> &'static str;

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
    fn query_hint(&self) -> &'static str {
        "Koneksi ini tidak punya driver database."
    }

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
            bail!("koneksi ini hanya untuk kontrol pod (kind = \"none\")")
        }
        bail!(
            "jenis database '{}' belum didukung — tambahkan driver di src/driver/",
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
        Err(_) => bail!("{what}: timeout (server belum siap atau pod berhenti?)"),
    }
}

/// `context` field value, or the given default when empty.
pub(crate) fn pick_db<'a>(database: Option<&'a str>, default: &'a str) -> &'a str {
    match database.map(str::trim) {
        Some(d) if !d.is_empty() => d,
        _ => default,
    }
}
