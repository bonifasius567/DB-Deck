use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

use super::{Driver, pick_db, with_timeout};
use crate::config::Connection;
use crate::model::{ActionSpec, Node, Preview, QueryResult};

pub struct Postgres {
    host: String,
    port: u16,
    user: String,
    password: String,
    default_db: String,
    limit: usize,
    /// One client per database (Postgres connections are bound to a database).
    clients: Mutex<HashMap<String, Arc<Client>>>,
}

impl Postgres {
    pub fn new(c: &Connection, limit: usize) -> Self {
        Self {
            host: c.host.clone(),
            port: if c.port == 0 { 5432 } else { c.port },
            user: c.user.clone().unwrap_or_else(|| "postgres".into()),
            password: c.password.clone().unwrap_or_default(),
            default_db: c
                .database
                .clone()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "postgres".into()),
            limit,
            clients: Mutex::new(HashMap::new()),
        }
    }

    async fn client(&self, db: &str) -> Result<Arc<Client>> {
        let mut clients = self.clients.lock().await;
        if let Some(c) = clients.get(db)
            && !c.is_closed()
        {
            return Ok(c.clone());
        }
        let mut cfg = tokio_postgres::Config::new();
        cfg.host(&self.host)
            .port(self.port)
            .user(&self.user)
            .password(&self.password)
            .dbname(db)
            .application_name("dbdeck")
            .connect_timeout(Duration::from_secs(5));
        let (client, connection) = with_timeout("PostgreSQL", async {
            cfg.connect(NoTls)
                .await
                .with_context(|| format!("koneksi ke database '{db}'"))
        })
        .await?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                eprintln!("dbdeck: postgres connection closed: {e}");
            }
        });
        let client = Arc::new(client);
        clients.insert(db.to_string(), client.clone());
        Ok(client)
    }

    async fn strings(&self, db: &str, sql: &str, params: &[&str]) -> Result<Vec<Vec<String>>> {
        let client = self.client(db).await?;
        let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = client.query(sql, &params).await?;
        Ok(rows
            .iter()
            .map(|r| {
                (0..r.len())
                    .map(|i| r.get::<_, Option<String>>(i).unwrap_or_default())
                    .collect()
            })
            .collect())
    }
}

fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

#[async_trait]
impl Driver for Postgres {
    fn query_hint(&self) -> &'static str {
        "SELECT * FROM pg_stat_activity;   — Ctrl+Enter untuk menjalankan"
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "Ukuran database",
                "Ukuran tiap database di server",
                "SELECT datname AS database, pg_size_pretty(pg_database_size(datname)) AS size \
                 FROM pg_database WHERE NOT datistemplate ORDER BY pg_database_size(datname) DESC",
            ),
            ActionSpec::query(
                "Koneksi aktif",
                "pg_stat_activity tanpa sesi DB Deck ini",
                "SELECT pid, usename, datname, client_addr, state, query_start, left(query, 120) AS query \
                 FROM pg_stat_activity WHERE pid <> pg_backend_pid() AND datname IS NOT NULL ORDER BY query_start",
            ),
            ActionSpec::query(
                "VACUUM ANALYZE",
                "Bersihkan dan perbarui statistik database aktif",
                "VACUUM ANALYZE",
            )
            .toast(),
            ActionSpec::query(
                "Tabel butuh VACUUM",
                "Tabel dengan dead tuple terbanyak",
                "SELECT schemaname, relname, n_live_tup, n_dead_tup, last_autovacuum \
                 FROM pg_stat_user_tables ORDER BY n_dead_tup DESC LIMIT 50",
            ),
            ActionSpec::query(
                "Buat database",
                "CREATE DATABASE",
                "CREATE DATABASE \"{{nama}}\"",
            )
            .toast(),
            ActionSpec::query(
                "Putuskan koneksi idle",
                "pg_terminate_backend untuk semua sesi idle",
                "SELECT pid, pg_terminate_backend(pid) AS terminated FROM pg_stat_activity \
                 WHERE state = 'idle' AND pid <> pg_backend_pid()",
            )
            .danger(),
            ActionSpec::query(
                "Hapus database",
                "DROP DATABASE (tidak bisa dibatalkan)",
                "DROP DATABASE \"{{nama}}\"",
            )
            .danger()
            .toast(),
        ]
    }

    async fn ping(&self) -> Result<String> {
        let rows = self
            .strings(&self.default_db, "SELECT version()", &[])
            .await?;
        Ok(rows
            .first()
            .and_then(|r| r.first())
            .cloned()
            .unwrap_or_default())
    }

    async fn browse(&self, path: &[String]) -> Result<Vec<Node>> {
        Ok(match path {
            [] => self
                .strings(
                    &self.default_db,
                    "SELECT datname::text, pg_size_pretty(pg_database_size(datname)) \
                     FROM pg_database WHERE NOT datistemplate ORDER BY 1",
                    &[],
                )
                .await?
                .into_iter()
                .map(|r| Node::new(path, &r[0], "drive-harddisk-symbolic", true).detail(&r[1]))
                .collect(),
            [db] => self
                .strings(
                    db,
                    "SELECT nspname::text FROM pg_namespace \
                     WHERE nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema' ORDER BY 1",
                    &[],
                )
                .await?
                .into_iter()
                .map(|r| Node::new(path, &r[0], "folder-symbolic", true))
                .collect(),
            [db, schema] => self
                .strings(
                    db,
                    "SELECT c.relname::text, CASE c.relkind WHEN 'r' THEN 'tabel' WHEN 'v' THEN 'view' \
                     WHEN 'm' THEN 'materialized view' WHEN 'p' THEN 'tabel partisi' WHEN 'f' THEN 'foreign' END \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = $1 AND c.relkind IN ('r','v','m','p','f') ORDER BY 1",
                    &[schema],
                )
                .await?
                .into_iter()
                .map(|r| Node::new(path, &r[0], "x-office-spreadsheet-symbolic", true).detail(&r[1]))
                .collect(),
            [db, schema, table] => self
                .strings(
                    db,
                    "SELECT column_name::text, data_type::text || CASE WHEN is_nullable = 'NO' THEN ' not null' ELSE '' END \
                     FROM information_schema.columns WHERE table_schema = $1 AND table_name = $2 \
                     ORDER BY ordinal_position",
                    &[schema, table],
                )
                .await?
                .into_iter()
                .map(|r| Node::new(path, &r[0], "text-x-generic-symbolic", false).detail(&r[1]))
                .collect(),
            _ => Vec::new(),
        })
    }

    fn preview(&self, path: &[String]) -> Option<Preview> {
        match path {
            [db, schema, table] | [db, schema, table, _] => Some(Preview {
                database: Some(db.clone()),
                text: format!("SELECT * FROM {}.{} LIMIT 100", ident(schema), ident(table)),
            }),
            [db, schema] => Some(Preview {
                database: Some(db.clone()),
                text: format!(
                    "SELECT table_name, table_type FROM information_schema.tables WHERE table_schema = '{}'",
                    schema.replace('\'', "''")
                ),
            }),
            _ => None,
        }
    }

    async fn execute(&self, database: Option<&str>, text: &str) -> Result<QueryResult> {
        let db = pick_db(database, &self.default_db).to_string();
        let client = self.client(&db).await?;
        let messages = client.simple_query(text).await?;

        // Show the last statement that returned rows; count the others.
        let mut columns: Vec<String> = Vec::new();
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut current_cols: Vec<String> = Vec::new();
        let mut current_rows: Vec<Vec<String>> = Vec::new();
        let mut statements = 0;
        let mut last_count = 0;
        for m in messages {
            match m {
                SimpleQueryMessage::RowDescription(desc) => {
                    current_cols = desc.iter().map(|c| c.name().to_string()).collect();
                    current_rows.clear();
                }
                SimpleQueryMessage::Row(row) => {
                    if current_cols.is_empty() {
                        current_cols = row.columns().iter().map(|c| c.name().to_string()).collect();
                    }
                    current_rows.push(
                        (0..row.len())
                            .map(|i| row.get(i).unwrap_or("NULL").to_string())
                            .collect(),
                    );
                }
                SimpleQueryMessage::CommandComplete(n) => {
                    statements += 1;
                    last_count = n;
                    if !current_cols.is_empty() {
                        columns = std::mem::take(&mut current_cols);
                        rows = std::mem::take(&mut current_rows);
                    }
                }
                _ => {}
            }
        }
        if columns.is_empty() {
            return Ok(QueryResult::message(if statements > 1 {
                format!("{statements} statement selesai")
            } else {
                format!("OK — {last_count} baris terpengaruh")
            }));
        }
        let mut r = QueryResult::table(columns, rows, self.limit);
        if statements > 1 {
            r.message = format!("{} ({statements} statement)", r.message);
        }
        Ok(r)
    }

    async fn disconnect(&self) {
        self.clients.lock().await.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Option<Connection> {
        let (cfg, _) = crate::config::load().ok()?;
        cfg.connections.into_iter().find(|c| c.kind == "postgres")
    }

    #[tokio::test]
    #[ignore = "butuh pod postgres berjalan"]
    async fn live_roundtrip() {
        let d = Postgres::new(&conn().unwrap(), 100);
        assert!(d.ping().await.unwrap().contains("PostgreSQL"));
        assert!(!d.browse(&[]).await.unwrap().is_empty());
        let r = d
            .execute(None, "SELECT 1 AS one, 'x' AS two")
            .await
            .unwrap();
        assert_eq!(r.columns, ["one", "two"]);
        assert_eq!(r.rows, [["1", "x"]]);
    }
}
