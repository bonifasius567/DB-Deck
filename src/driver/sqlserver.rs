use anyhow::{Context, Result};
use async_trait::async_trait;
use tiberius::{AuthMethod, Client, ColumnData, Config, FromSql, Row};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use super::{Driver, pick_db, with_timeout};
use crate::config::Connection;
use crate::model::{ActionSpec, Node, Preview, QueryResult};

type Conn = Client<Compat<TcpStream>>;

pub struct SqlServer {
    host: String,
    port: u16,
    user: String,
    password: String,
    default_db: String,
    limit: usize,
    client: Mutex<Option<Conn>>,
}

impl SqlServer {
    pub fn new(c: &Connection, limit: usize) -> Self {
        Self {
            host: c.host.clone(),
            port: if c.port == 0 { 1433 } else { c.port },
            user: c.user.clone().unwrap_or_else(|| "sa".into()),
            password: c.password.clone().unwrap_or_default(),
            default_db: c
                .database
                .clone()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "master".into()),
            limit,
            client: Mutex::new(None),
        }
    }

    async fn connect(&self) -> Result<Conn> {
        let mut cfg = Config::new();
        cfg.host(&self.host);
        cfg.port(self.port);
        cfg.database(&self.default_db);
        cfg.application_name("dbdeck");
        cfg.authentication(AuthMethod::sql_server(&self.user, &self.password));
        // Local dev container uses a self-signed certificate.
        cfg.trust_cert();
        with_timeout("SQL Server", async {
            let tcp = TcpStream::connect(cfg.get_addr())
                .await
                .context("koneksi TCP")?;
            tcp.set_nodelay(true)?;
            Ok(Client::connect(cfg, tcp.compat_write()).await?)
        })
        .await
    }

    /// Run a batch and return every result set. Reconnects once if the
    /// cached connection turned out to be dead.
    async fn batch(&self, sql: &str) -> Result<Vec<Vec<Row>>> {
        let mut guard = self.client.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect().await?);
            }
            let client = guard.as_mut().expect("connected");
            let result = match client.simple_query(sql).await {
                Ok(stream) => stream.into_results().await,
                Err(e) => Err(e),
            };
            match result {
                Ok(sets) => return Ok(sets),
                Err(e @ (tiberius::error::Error::Io { .. } | tiberius::error::Error::Tls(_)))
                    if attempt == 0 =>
                {
                    eprintln!("dbdeck: sqlserver reconnecting after: {e}");
                    *guard = None;
                }
                Err(e) => {
                    // The connection may be in an undefined state after an error mid-stream.
                    if matches!(e, tiberius::error::Error::Io { .. }) {
                        *guard = None;
                    }
                    return Err(e.into());
                }
            }
        }
        unreachable!()
    }

    async fn strings(&self, sql: &str) -> Result<Vec<Vec<String>>> {
        let sets = self.batch(sql).await?;
        Ok(sets
            .into_iter()
            .flatten()
            .map(|r| row_strings(&r))
            .collect())
    }
}

fn bracket(s: &str) -> String {
    format!("[{}]", s.replace(']', "]]"))
}

fn lit(s: &str) -> String {
    format!("N'{}'", s.replace('\'', "''"))
}

fn row_strings(row: &Row) -> Vec<String> {
    row.cells().map(|(_, d)| cell(d)).collect()
}

fn cell(d: &ColumnData<'static>) -> String {
    fn opt<T: ToString>(v: &Option<T>) -> String {
        v.as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "NULL".into())
    }
    fn via<'a, T: FromSql<'a> + ToString>(d: &'a ColumnData<'static>) -> String {
        match T::from_sql(d) {
            Ok(Some(v)) => v.to_string(),
            Ok(None) => "NULL".into(),
            Err(e) => format!("<{e}>"),
        }
    }
    match d {
        ColumnData::U8(v) => opt(v),
        ColumnData::I16(v) => opt(v),
        ColumnData::I32(v) => opt(v),
        ColumnData::I64(v) => opt(v),
        ColumnData::F32(v) => opt(v),
        ColumnData::F64(v) => opt(v),
        ColumnData::Bit(v) => opt(v),
        ColumnData::String(v) => opt(v),
        ColumnData::Guid(v) => opt(v),
        ColumnData::Numeric(v) => opt(v),
        ColumnData::Binary(v) => v
            .as_ref()
            .map(|b| {
                format!(
                    "0x{}",
                    b.iter()
                        .take(64)
                        .map(|x| format!("{x:02X}"))
                        .collect::<String>()
                )
            })
            .unwrap_or_else(|| "NULL".into()),
        ColumnData::Xml(v) => v
            .as_ref()
            .map(|x| x.to_string())
            .unwrap_or_else(|| "NULL".into()),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            via::<chrono::NaiveDateTime>(d)
        }
        ColumnData::Date(_) => via::<chrono::NaiveDate>(d),
        ColumnData::Time(_) => via::<chrono::NaiveTime>(d),
        ColumnData::DateTimeOffset(_) => via::<chrono::DateTime<chrono::FixedOffset>>(d),
    }
}

#[async_trait]
impl Driver for SqlServer {
    fn query_hint(&self) -> &'static str {
        "SELECT name, state_desc FROM sys.databases;   — Ctrl+Enter untuk menjalankan"
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "Ukuran database",
                "Total ukuran file data + log per database (MB)",
                "SELECT DB_NAME(database_id) AS [database], \
                 CAST(SUM(CAST(size AS bigint)) * 8.0 / 1024 AS DECIMAL(12,2)) AS size_mb \
                 FROM sys.master_files GROUP BY database_id ORDER BY size_mb DESC",
            ),
            ActionSpec::query(
                "Sesi aktif",
                "sys.dm_exec_sessions (proses user)",
                "SELECT session_id, login_name, DB_NAME(database_id) AS [database], status, host_name, \
                 program_name, cpu_time, last_request_start_time FROM sys.dm_exec_sessions \
                 WHERE is_user_process = 1 AND session_id <> @@SPID",
            ),
            ActionSpec::query(
                "Riwayat backup",
                "msdb.dbo.backupset, 50 terakhir",
                "SELECT TOP 50 database_name, type, backup_start_date, backup_finish_date, \
                 CAST(backup_size / 1048576.0 AS DECIMAL(12,2)) AS size_mb, physical_device_name \
                 FROM msdb.dbo.backupset b JOIN msdb.dbo.backupmediafamily m ON b.media_set_id = m.media_set_id \
                 ORDER BY backup_start_date DESC",
            ),
            ActionSpec::query(
                "Backup database",
                "BACKUP DATABASE ke /var/opt/mssql/data/<nama>.bak di dalam container",
                "BACKUP DATABASE [{{database}}] TO DISK = N'/var/opt/mssql/data/{{database}}.bak' WITH INIT, COMPRESSION",
            )
            .toast(),
            ActionSpec::query(
                "Cek integritas (DBCC CHECKDB)",
                "Kosong berarti tidak ada error",
                "DBCC CHECKDB ([{{database}}]) WITH NO_INFOMSGS, ALL_ERRORMSGS",
            )
            .toast(),
            ActionSpec::query("Buat database", "CREATE DATABASE", "CREATE DATABASE [{{nama}}]").toast(),
            ActionSpec::query(
                "Hapus database",
                "Putuskan semua sesi lalu DROP DATABASE",
                "ALTER DATABASE [{{nama}}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{{nama}}]",
            )
            .danger()
            .toast(),
        ]
    }

    async fn ping(&self) -> Result<String> {
        let rows = self.strings("SELECT @@VERSION").await?;
        let v = rows
            .first()
            .and_then(|r| r.first())
            .cloned()
            .unwrap_or_default();
        Ok(v.lines().next().unwrap_or_default().to_string())
    }

    async fn browse(&self, path: &[String]) -> Result<Vec<Node>> {
        Ok(match path {
            [] => self
                .strings("SELECT name, state_desc FROM sys.databases ORDER BY name")
                .await?
                .into_iter()
                .map(|r| Node::new(path, &r[0], "drive-harddisk-symbolic", true).detail(r[1].to_lowercase()))
                .collect(),
            [db] => self
                .strings(&format!(
                    "SELECT DISTINCT TABLE_SCHEMA FROM {}.INFORMATION_SCHEMA.TABLES ORDER BY 1",
                    bracket(db)
                ))
                .await?
                .into_iter()
                .map(|r| Node::new(path, &r[0], "folder-symbolic", true))
                .collect(),
            [db, schema] => self
                .strings(&format!(
                    "SELECT TABLE_NAME, LOWER(TABLE_TYPE) FROM {}.INFORMATION_SCHEMA.TABLES \
                     WHERE TABLE_SCHEMA = {} ORDER BY 1",
                    bracket(db),
                    lit(schema)
                ))
                .await?
                .into_iter()
                .map(|r| Node::new(path, &r[0], "x-office-spreadsheet-symbolic", true).detail(&r[1]))
                .collect(),
            [db, schema, table] => self
                .strings(&format!(
                    "SELECT COLUMN_NAME, DATA_TYPE + CASE WHEN IS_NULLABLE = 'NO' THEN ' not null' ELSE '' END \
                     FROM {}.INFORMATION_SCHEMA.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} \
                     ORDER BY ORDINAL_POSITION",
                    bracket(db),
                    lit(schema),
                    lit(table)
                ))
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
                text: format!(
                    "SELECT TOP 100 * FROM {}.{}",
                    bracket(schema),
                    bracket(table)
                ),
            }),
            _ => None,
        }
    }

    async fn execute(&self, database: Option<&str>, text: &str) -> Result<QueryResult> {
        let db = pick_db(database, &self.default_db);
        let sql = format!("USE {};\n{text}", bracket(db));
        let sets = self.batch(&sql).await?;
        let Some(rows) = sets.into_iter().rev().find(|s| !s.is_empty()) else {
            return Ok(QueryResult::message("OK — tidak ada baris hasil"));
        };
        let columns = rows[0]
            .columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect();
        let data = rows.iter().map(row_strings).collect();
        Ok(QueryResult::table(columns, data, self.limit))
    }

    async fn disconnect(&self) {
        *self.client.lock().await = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "butuh pod sqlserver berjalan"]
    async fn live_roundtrip() {
        let (cfg, _) = crate::config::load().unwrap();
        let c = cfg
            .connections
            .iter()
            .find(|c| c.kind == "sqlserver")
            .unwrap();
        let d = SqlServer::new(c, 100);
        assert!(d.ping().await.unwrap().contains("SQL Server"));
        assert!(!d.browse(&[]).await.unwrap().is_empty());
        let r = d
            .execute(None, "SELECT 1 AS one, GETDATE() AS now")
            .await
            .unwrap();
        assert_eq!(r.columns, ["one", "now"]);
        assert_eq!(r.rows[0][0], "1");
    }
}
