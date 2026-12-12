//! MySQL and MariaDB.
//!
//! Catalog lookups (tree, scripts, properties, suggestions) use a small pool
//! without a default database and always name the database explicitly. Each
//! database picked in a Query tab gets its own session connection, so `SET`,
//! variables and temporary tables survive between runs, as in Postgres.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder, Pool, Row, SslOpts, Value};
use tokio::sync::Mutex;

use super::{Dialect, DmlColumn, Driver, dml, pick_db, with_timeout};
use crate::completion::{Candidate, Kind, Syntax};
use crate::config::{Connection, TlsMode};
use crate::model::{
    ActionSpec, Node, NodeKind, Preview, PropSection, QueryResult, ScriptKind, pairs,
};

pub struct MySql {
    opts: Opts,
    default_db: String,
    limit: usize,
    pool: Mutex<Option<Pool>>,
    /// Query-tab sessions, one per database ("" = none picked).
    sessions: Mutex<HashMap<String, Conn>>,
}

impl MySql {
    pub fn new(c: &Connection, limit: usize) -> Self {
        let opts = OptsBuilder::default()
            .ip_or_hostname(c.host.clone())
            .tcp_port(if c.port == 0 { 3306 } else { c.port })
            .user(Some(c.user.clone().unwrap_or_else(|| "root".into())))
            .pass(c.password.clone().filter(|p| !p.is_empty()))
            .prefer_socket(false)
            .conn_ttl(Some(Duration::from_secs(300)))
            .ssl_opts(match c.tls_mode() {
                TlsMode::Off | TlsMode::Auto => None,
                TlsMode::Verify => Some(SslOpts::default()),
                TlsMode::Insecure => Some(
                    SslOpts::default()
                        .with_danger_accept_invalid_certs(true)
                        .with_danger_skip_domain_validation(true),
                ),
            });
        Self {
            opts: opts.into(),
            default_db: c.database.clone().unwrap_or_default().trim().to_string(),
            limit,
            pool: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    async fn catalog_conn(&self) -> Result<Conn> {
        let pool = {
            let mut slot = self.pool.lock().await;
            slot.get_or_insert_with(|| Pool::new(self.opts.clone()))
                .clone()
        };
        with_timeout("MySQL", async {
            pool.get_conn().await.context("connecting to the server")
        })
        .await
    }

    /// Column names and rows (text; NULL as `null`) of a catalog query.
    async fn query(
        &self,
        sql: &str,
        params: &[&str],
        null: &str,
    ) -> Result<(Vec<String>, Vec<Vec<String>>)> {
        let mut conn = self.catalog_conn().await?;
        let (columns, rows) = if params.is_empty() {
            let mut r = conn.query_iter(sql).await?;
            let cols = names(r.columns_ref());
            (cols, r.collect::<Row>().await?)
        } else {
            let params: Vec<String> = params.iter().map(|p| p.to_string()).collect();
            let mut r = conn.exec_iter(sql, params).await?;
            let cols = names(r.columns_ref());
            (cols, r.collect::<Row>().await?)
        };
        Ok((columns, rows.iter().map(|r| row_text(r, null)).collect()))
    }

    async fn strings(&self, sql: &str, params: &[&str]) -> Result<Vec<Vec<String>>> {
        Ok(self.query(sql, params, "").await?.1)
    }

    async fn one(&self, sql: &str, params: &[&str], column: usize) -> Result<String> {
        self.strings(sql, params)
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().nth(column))
            .context("object not found (was it dropped?)")
    }

    async fn table(&self, sql: &str, params: &[&str]) -> Result<QueryResult> {
        let (columns, rows) = self.query(sql, params, "").await?;
        Ok(QueryResult::table(columns, rows, self.limit))
    }

    async fn columns(&self, db: &str, rel: &str) -> Result<Vec<Column>> {
        let rows = self
            .strings(
                "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, EXTRA, COLUMN_KEY \
                 FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 ORDER BY ORDINAL_POSITION",
                &[db, rel],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let extra = r[3].to_lowercase();
                Column {
                    name: r[0].clone(),
                    ty: r[1].clone(),
                    not_null: r[2] == "NO",
                    generated: extra.contains("auto_increment") || extra.contains("generated"),
                    pk: r[4] == "PRI",
                    extra,
                }
            })
            .collect())
    }

    async fn column_nodes(&self, db: &str, rel: &str, parent: &[String]) -> Result<Vec<Node>> {
        Ok(self
            .columns(db, rel)
            .await?
            .into_iter()
            .map(|c| {
                let kind = if c.pk {
                    NodeKind::KeyColumn
                } else {
                    NodeKind::Column
                };
                let mut detail = c.ty.clone();
                if c.not_null {
                    detail.push_str(" not null");
                }
                if !c.extra.is_empty() {
                    detail.push_str(&format!(" · {}", c.extra));
                }
                Node::new(parent, &c.name, kind, false).detail(detail)
            })
            .collect())
    }

    /// `SHOW CREATE <what> <name>`, column `col` of the result.
    async fn show_create(&self, what: &str, q: &str, col: usize) -> Result<String> {
        let s = self
            .one(&format!("SHOW CREATE {what} {q}"), &[], col)
            .await?;
        if s.is_empty() {
            bail!("the server did not return the definition (missing privileges?)");
        }
        Ok(s)
    }

    /// Session connection for the Query tab, switched to `db`.
    async fn session(&self, db: &str) -> Result<Conn> {
        let existing = self.sessions.lock().await.remove(db);
        let mut conn = match existing {
            Some(c) => c,
            None => {
                let opts = OptsBuilder::from_opts(self.opts.clone());
                with_timeout("MySQL", async {
                    Conn::new(opts).await.context("connecting to the server")
                })
                .await?
            }
        };
        if !db.is_empty() {
            conn.query_drop(format!("USE {}", ident(db))).await?;
        }
        Ok(conn)
    }

    /// Run `text` and return the last result that had rows.
    async fn run(&self, conn: &mut Conn, text: &str) -> mysql_async::Result<QueryResult> {
        let mut result = conn.query_iter(text).await?;
        let mut statements = 0;
        let mut last: Option<QueryResult> = None;
        let mut affected = 0;
        loop {
            let columns = names(result.columns_ref());
            affected = if columns.is_empty() {
                result.affected_rows()
            } else {
                affected
            };
            let rows: Vec<Row> = result.collect().await?;
            statements += 1;
            if !columns.is_empty() {
                let rows = rows.iter().map(|r| row_text(r, "NULL")).collect();
                last = Some(QueryResult::table(columns, rows, self.limit));
            }
            if result.is_empty() {
                break;
            }
        }
        drop(result);
        Ok(match last {
            Some(mut r) => {
                if statements > 1 {
                    r.message = format!("{} ({statements} statements)", r.message);
                }
                r
            }
            None if statements > 1 => {
                QueryResult::message(format!("{statements} statements executed"))
            }
            None => QueryResult::message(format!("OK — {affected} rows affected")),
        })
    }

    async fn table_ddl(&self, db: &str, table: &str) -> Result<String> {
        let mut out = format!(
            "{};\n",
            self.show_create("TABLE", &qname(db, table), 1).await?
        );
        for r in self
            .strings(
                "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS \
                 WHERE EVENT_OBJECT_SCHEMA = ? AND EVENT_OBJECT_TABLE = ? ORDER BY ACTION_ORDER, 1",
                &[db, table],
            )
            .await?
        {
            let def = self.show_create("TRIGGER", &qname(db, &r[0]), 2).await?;
            out.push_str(&format!("\n{def};\n"));
        }
        Ok(out)
    }

    /// `(name type, ...)` of a procedure or function, for EXECUTE scripts.
    async fn routine_args(&self, db: &str, name: &str) -> Result<String> {
        Ok(self
            .strings(
                "SELECT concat_ws(' ', IF(ROUTINE_TYPE = 'PROCEDURE', PARAMETER_MODE, NULL), \
                   PARAMETER_NAME, DTD_IDENTIFIER) \
                 FROM information_schema.PARAMETERS \
                 WHERE SPECIFIC_SCHEMA = ? AND SPECIFIC_NAME = ? AND ORDINAL_POSITION > 0 \
                 ORDER BY ORDINAL_POSITION",
                &[db, name],
            )
            .await?
            .into_iter()
            .map(|r| r[0].clone())
            .collect::<Vec<_>>()
            .join(", "))
    }

    /// ALTER TABLE … ADD for a primary key, unique, foreign key, or check constraint.
    async fn constraint_ddl(&self, db: &str, table: &str, name: &str) -> Result<String> {
        let ty = self
            .one(
                "SELECT CONSTRAINT_TYPE FROM information_schema.TABLE_CONSTRAINTS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND CONSTRAINT_NAME = ?",
                &[db, table, name],
                0,
            )
            .await?;
        let cols = |list: &[Vec<String>], i: usize| {
            list.iter()
                .map(|r| ident(&r[i]))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let q = qname(db, table);
        Ok(match ty.as_str() {
            "PRIMARY KEY" | "UNIQUE" => {
                let k = self
                    .strings(
                        "SELECT COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
                         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND CONSTRAINT_NAME = ? \
                         ORDER BY ORDINAL_POSITION",
                        &[db, table, name],
                    )
                    .await?;
                if ty == "PRIMARY KEY" {
                    format!("ALTER TABLE {q}\n    ADD PRIMARY KEY ({});", cols(&k, 0))
                } else {
                    format!(
                        "ALTER TABLE {q}\n    ADD CONSTRAINT {} UNIQUE ({});",
                        ident(name),
                        cols(&k, 0)
                    )
                }
            }
            "FOREIGN KEY" => {
                let k = self
                    .strings(
                        "SELECT k.COLUMN_NAME, k.REFERENCED_COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, \
                           k.REFERENCED_TABLE_NAME, r.UPDATE_RULE, r.DELETE_RULE \
                         FROM information_schema.KEY_COLUMN_USAGE k \
                         JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
                           ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
                          AND r.TABLE_NAME = k.TABLE_NAME \
                         WHERE k.TABLE_SCHEMA = ? AND k.TABLE_NAME = ? AND k.CONSTRAINT_NAME = ? \
                         ORDER BY k.ORDINAL_POSITION",
                        &[db, table, name],
                    )
                    .await?;
                let Some(first) = k.first() else {
                    bail!("foreign key {name} not found")
                };
                format!(
                    "ALTER TABLE {q}\n    ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})\n    ON UPDATE {} ON DELETE {};",
                    ident(name),
                    cols(&k, 0),
                    qname(&first[2], &first[3]),
                    cols(&k, 1),
                    first[4],
                    first[5]
                )
            }
            "CHECK" => {
                let clause = self
                    .one(
                        "SELECT CHECK_CLAUSE FROM information_schema.CHECK_CONSTRAINTS \
                         WHERE CONSTRAINT_SCHEMA = ? AND CONSTRAINT_NAME = ?",
                        &[db, name],
                        0,
                    )
                    .await?;
                format!(
                    "ALTER TABLE {q}\n    ADD CONSTRAINT {} CHECK ({clause});",
                    ident(name)
                )
            }
            other => bail!("no script for a {other} constraint"),
        })
    }

    async fn constraint_drop(&self, db: &str, table: &str, name: &str) -> Result<String> {
        let ty = self
            .one(
                "SELECT CONSTRAINT_TYPE FROM information_schema.TABLE_CONSTRAINTS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND CONSTRAINT_NAME = ?",
                &[db, table, name],
                0,
            )
            .await?;
        let q = qname(db, table);
        Ok(match ty.as_str() {
            "PRIMARY KEY" => format!("ALTER TABLE {q} DROP PRIMARY KEY;"),
            "FOREIGN KEY" => format!("ALTER TABLE {q} DROP FOREIGN KEY {};", ident(name)),
            "UNIQUE" => format!("ALTER TABLE {q} DROP INDEX {};", ident(name)),
            _ => format!("ALTER TABLE {q} DROP CONSTRAINT {};", ident(name)),
        })
    }

    async fn index_ddl(&self, db: &str, table: &str, name: &str) -> Result<String> {
        let rows = self
            .strings(
                "SELECT NON_UNIQUE, INDEX_TYPE, COLUMN_NAME, SUB_PART, COLLATION \
                 FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND INDEX_NAME = ? ORDER BY SEQ_IN_INDEX",
                &[db, table, name],
            )
            .await?;
        let Some(first) = rows.first() else {
            bail!("index {name} not found (was it dropped?)")
        };
        if rows.iter().any(|r| r[2].is_empty()) {
            // Functional key part: only SHOW CREATE TABLE has the expression.
            bail!("{name} has an expression; use Script As ▸ CREATE on the table");
        }
        let cols = rows
            .iter()
            .map(|r| {
                let mut c = ident(&r[2]);
                if !r[3].is_empty() {
                    c.push_str(&format!("({})", r[3]));
                }
                if r[4] == "D" {
                    c.push_str(" DESC");
                }
                c
            })
            .collect::<Vec<_>>()
            .join(", ");
        let q = qname(db, table);
        Ok(match (name, first[0].as_str(), first[1].as_str()) {
            ("PRIMARY", _, _) => format!("ALTER TABLE {q} ADD PRIMARY KEY ({cols});"),
            (_, _, "FULLTEXT") => format!("CREATE FULLTEXT INDEX {} ON {q} ({cols});", ident(name)),
            (_, _, "SPATIAL") => format!("CREATE SPATIAL INDEX {} ON {q} ({cols});", ident(name)),
            (_, "0", _) => format!("CREATE UNIQUE INDEX {} ON {q} ({cols});", ident(name)),
            _ => format!("CREATE INDEX {} ON {q} ({cols});", ident(name)),
        })
    }
}

struct Column {
    name: String,
    ty: String,
    not_null: bool,
    extra: String,
    generated: bool,
    pk: bool,
}

const FOLDERS: [(&str, &str); 4] = [
    ("@tables", "Tables"),
    ("@views", "Views"),
    ("@procedures", "Stored Procedures"),
    ("@functions", "Functions"),
];

const TABLE_FOLDERS: [(&str, &str); 4] = [
    ("@columns", "Columns"),
    ("@constraints", "Keys & Constraints"),
    ("@indexes", "Indexes"),
    ("@triggers", "Triggers"),
];

/// `TABLE_TYPE`s shown under Tables (MariaDB adds system-versioned tables).
const BASE_TABLE: &str = "TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED')";

const DIALECT: Dialect = Dialect {
    quote: ident,
    top: false,
    never: "false",
};

fn ident(s: &str) -> String {
    format!("`{}`", s.replace('`', "``"))
}

fn qname(db: &str, name: &str) -> String {
    format!("{}.{}", ident(db), ident(name))
}

fn names(cols: &[mysql_async::Column]) -> Vec<String> {
    cols.iter().map(|c| c.name_str().into_owned()).collect()
}

fn row_text(r: &Row, null: &str) -> Vec<String> {
    (0..r.len())
        .map(|i| match r.as_ref(i) {
            None | Some(Value::NULL) => null.to_string(),
            Some(v) => show(v),
        })
        .collect()
}

fn frac(us: u32) -> String {
    if us == 0 {
        String::new()
    } else {
        format!(".{us:06}")
    }
}

/// A value as shown in the grid.
fn show(v: &Value) -> String {
    match v {
        Value::NULL => "NULL".into(),
        Value::Bytes(b) => match std::str::from_utf8(b) {
            Ok(s) => s.to_string(),
            Err(_) => {
                let hex: String = b.iter().take(64).map(|x| format!("{x:02X}")).collect();
                let more = if b.len() > 64 { "…" } else { "" };
                format!("0x{hex}{more} ({} bytes)", b.len())
            }
        },
        Value::Int(i) => i.to_string(),
        Value::UInt(u) => u.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Double(f) => f.to_string(),
        Value::Date(y, m, d, 0, 0, 0, 0) => format!("{y:04}-{m:02}-{d:02}"),
        Value::Date(y, m, d, h, mi, s, us) => {
            format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}{}", frac(*us))
        }
        Value::Time(neg, d, h, m, s, us) => format!(
            "{}{:02}:{m:02}:{s:02}{}",
            if *neg { "-" } else { "" },
            d * 24 + u32::from(*h),
            frac(*us)
        ),
    }
}

fn dml_columns(cols: Vec<Column>) -> Vec<DmlColumn> {
    cols.into_iter()
        .map(|c| DmlColumn {
            generated: c.generated,
            name: c.name,
            ty: c.ty,
            pk: c.pk,
        })
        .collect()
}

#[async_trait]
impl Driver for MySql {
    fn snippets(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "Running queries",
                "SELECT ID, USER, HOST, DB, COMMAND, TIME, STATE, LEFT(INFO, 200) AS query\nFROM information_schema.PROCESSLIST\nWHERE COMMAND <> 'Sleep'\nORDER BY TIME DESC;",
            ),
            (
                "Open transactions",
                "SELECT trx_id, trx_state, trx_started, trx_mysql_thread_id, LEFT(trx_query, 200) AS query\nFROM information_schema.INNODB_TRX\nORDER BY trx_started;",
            ),
            (
                "Table sizes",
                "SELECT TABLE_NAME, ENGINE, TABLE_ROWS,\n       ROUND((DATA_LENGTH + INDEX_LENGTH) / 1024 / 1024, 2) AS size_mb\nFROM information_schema.TABLES\nWHERE TABLE_SCHEMA = DATABASE()\nORDER BY size_mb DESC;",
            ),
            ("Server variables", "SHOW VARIABLES LIKE '%buffer%';"),
            ("Status counters", "SHOW GLOBAL STATUS LIKE 'Threads%';"),
            ("InnoDB status", "SHOW ENGINE INNODB STATUS;"),
            ("Kill a query", "KILL QUERY 12345; -- the ID from Running queries"),
            (
                "Create table",
                "CREATE TABLE example (\n    id BIGINT AUTO_INCREMENT PRIMARY KEY,\n    name VARCHAR(100) NOT NULL,\n    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP\n) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;",
            ),
            (
                "Upsert",
                "INSERT INTO example (id, name)\nVALUES (1, 'a')\nON DUPLICATE KEY UPDATE name = VALUES(name);",
            ),
        ]
    }

    fn can_explain(&self) -> bool {
        true
    }

    async fn explain(&self, database: Option<&str>, text: &str) -> Result<QueryResult> {
        self.execute(database, &format!("EXPLAIN {}", text.trim())).await
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "Database sizes",
                "Data and index size of every database",
                "SELECT TABLE_SCHEMA AS `database`, \
                   round(sum(DATA_LENGTH + INDEX_LENGTH) / 1024 / 1024, 1) AS size_mb, \
                   count(*) AS `tables` \
                 FROM information_schema.TABLES GROUP BY TABLE_SCHEMA ORDER BY size_mb DESC",
            ),
            ActionSpec::query(
                "Active connections",
                "SHOW FULL PROCESSLIST",
                "SHOW FULL PROCESSLIST",
            ),
            ActionSpec::query(
                "Table status",
                "SHOW TABLE STATUS of the selected database",
                "SHOW TABLE STATUS",
            ),
            ActionSpec::query(
                "ANALYZE TABLE",
                "Refresh index statistics of a table in the selected database",
                "ANALYZE TABLE `{{table}}`",
            ),
            ActionSpec::query(
                "OPTIMIZE TABLE",
                "Rebuild a table in the selected database to reclaim space",
                "OPTIMIZE TABLE `{{table}}`",
            ),
            ActionSpec::query(
                "Create database",
                "CREATE DATABASE (utf8mb4)",
                "CREATE DATABASE `{{name}}` CHARACTER SET utf8mb4",
            )
            .toast(),
            ActionSpec::query("Kill connection", "KILL a session by its Id", "KILL {{id}}")
                .danger()
                .toast(),
            ActionSpec::query(
                "Drop database",
                "DROP DATABASE (cannot be undone)",
                "DROP DATABASE `{{name}}`",
            )
            .danger()
            .toast(),
        ]
    }

    async fn ping(&self) -> Result<String> {
        let r = self
            .strings("SELECT VERSION(), @@version_comment", &[])
            .await?;
        let r = r.into_iter().next().unwrap_or_default();
        Ok(r.into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" — "))
    }

    async fn browse(&self, path: &[String]) -> Result<Vec<Node>> {
        use NodeKind as K;
        let p = path;
        Ok(match path {
            [] => self
                .strings(
                    "SELECT s.SCHEMA_NAME, \
                       concat(round(coalesce(sum(t.DATA_LENGTH + t.INDEX_LENGTH), 0) / 1024 / 1024, 1), ' MB') \
                     FROM information_schema.SCHEMATA s \
                     LEFT JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = s.SCHEMA_NAME \
                     WHERE s.SCHEMA_NAME NOT IN ('information_schema', 'performance_schema') \
                     GROUP BY s.SCHEMA_NAME ORDER BY 1",
                    &[],
                )
                .await?
                .into_iter()
                .map(|r| Node::new(p, &r[0], K::Database, true).detail(&r[1]))
                .collect(),
            [db] => {
                let d = db.as_str();
                let counts = self
                    .strings(
                        &format!(
                            "SELECT \
                               (SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND {BASE_TABLE}), \
                               (SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'VIEW'), \
                               (SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? AND ROUTINE_TYPE = 'PROCEDURE'), \
                               (SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? AND ROUTINE_TYPE = 'FUNCTION')"
                        ),
                        &[d, d, d, d],
                    )
                    .await?;
                let counts = counts.into_iter().next().unwrap_or_default();
                FOLDERS
                    .iter()
                    .enumerate()
                    .map(|(i, (key, label))| {
                        Node::folder(p, key, label).detail(counts.get(i).cloned().unwrap_or_default())
                    })
                    .collect()
            }
            [db, folder] => {
                let (sql, kind, expandable) = match folder.as_str() {
                    "@tables" => (
                        format!(
                            "SELECT TABLE_NAME, concat_ws(' · ', concat('~', TABLE_ROWS, ' rows'), ENGINE) \
                             FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND {BASE_TABLE} ORDER BY 1"
                        ),
                        K::Table,
                        true,
                    ),
                    "@views" => (
                        "SELECT TABLE_NAME, '' FROM information_schema.TABLES \
                         WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'VIEW' ORDER BY 1"
                            .to_string(),
                        K::View,
                        true,
                    ),
                    "@procedures" => (
                        "SELECT ROUTINE_NAME, '' FROM information_schema.ROUTINES \
                         WHERE ROUTINE_SCHEMA = ? AND ROUTINE_TYPE = 'PROCEDURE' ORDER BY 1"
                            .to_string(),
                        K::Procedure,
                        false,
                    ),
                    "@functions" => (
                        "SELECT ROUTINE_NAME, DTD_IDENTIFIER FROM information_schema.ROUTINES \
                         WHERE ROUTINE_SCHEMA = ? AND ROUTINE_TYPE = 'FUNCTION' ORDER BY 1"
                            .to_string(),
                        K::Function,
                        false,
                    ),
                    _ => return Ok(Vec::new()),
                };
                self.strings(&sql, &[db])
                    .await?
                    .into_iter()
                    .map(|r| Node::new(p, &r[0], kind, expandable).detail(&r[1]))
                    .collect()
            }
            [_, f, _] if f == "@tables" => TABLE_FOLDERS
                .iter()
                .map(|(key, label)| Node::folder(p, key, label))
                .collect(),
            [db, f, view] if f == "@views" => self.column_nodes(db, view, p).await?,
            [db, _, table, sub] => {
                let rel = [db.as_str(), table.as_str()];
                let (sql, kind) = match sub.as_str() {
                    "@columns" => return self.column_nodes(db, table, p).await,
                    "@constraints" => (
                        "SELECT CONSTRAINT_NAME, lower(CONSTRAINT_TYPE) FROM information_schema.TABLE_CONSTRAINTS \
                         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                         ORDER BY CONSTRAINT_TYPE <> 'PRIMARY KEY', 1",
                        K::Constraint,
                    ),
                    "@indexes" => (
                        "SELECT INDEX_NAME, concat_ws(' · ', \
                           CASE WHEN INDEX_NAME = 'PRIMARY' THEN 'primary' WHEN max(NON_UNIQUE) = 0 THEN 'unique' END, \
                           max(INDEX_TYPE), group_concat(COLUMN_NAME ORDER BY SEQ_IN_INDEX SEPARATOR ', ')) \
                         FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                         GROUP BY INDEX_NAME ORDER BY INDEX_NAME <> 'PRIMARY', 1",
                        K::Index,
                    ),
                    "@triggers" => (
                        "SELECT TRIGGER_NAME, lower(concat(ACTION_TIMING, ' ', EVENT_MANIPULATION)) \
                         FROM information_schema.TRIGGERS \
                         WHERE EVENT_OBJECT_SCHEMA = ? AND EVENT_OBJECT_TABLE = ? ORDER BY 1",
                        K::Trigger,
                    ),
                    _ => return Ok(Vec::new()),
                };
                self.strings(sql, &rel)
                    .await?
                    .into_iter()
                    .map(|r| Node::new(p, &r[0], kind, false).detail(&r[1]))
                    .collect()
            }
            _ => Vec::new(),
        })
    }

    fn preview(&self, path: &[String]) -> Option<Preview> {
        match path {
            [db, f, rel, ..] if f == "@tables" || f == "@views" => Some(Preview {
                database: Some(db.clone()),
                text: format!("SELECT * FROM {} LIMIT {}", ident(rel), self.limit),
            }),
            _ => None,
        }
    }

    fn scripts(&self, path: &[String]) -> Vec<ScriptKind> {
        use ScriptKind::*;
        match path {
            [_] => vec![Create, Drop],
            [_, f, _] => match f.as_str() {
                "@tables" => vec![Create, Select, Insert, Update, Delete, Drop],
                "@views" => vec![Create, Select, Drop],
                "@procedures" | "@functions" => vec![Create, Execute, Drop],
                _ => Vec::new(),
            },
            [_, _, _, sub, _] if sub != "@columns" => vec![Create, Drop],
            _ => Vec::new(),
        }
    }

    async fn script(&self, path: &[String], kind: ScriptKind) -> Result<Preview> {
        use ScriptKind::*;
        let db = path
            .first()
            .cloned()
            .unwrap_or_else(|| self.default_db.clone());
        let text = match (path, kind) {
            ([name], Create) => format!("{};", self.show_create("DATABASE", &ident(name), 1).await?),
            ([name], Drop) => format!("DROP DATABASE {};", ident(name)),
            ([_, f, t], _) if f == "@tables" => match kind {
                Create => self.table_ddl(&db, t).await?,
                Drop => format!("DROP TABLE {};", ident(t)),
                _ => {
                    let cols = dml_columns(self.columns(&db, t).await?);
                    dml(kind, &ident(t), &cols, self.limit, &DIALECT)
                }
            },
            ([_, f, v], _) if f == "@views" => match kind {
                Create => format!("{};", self.show_create("VIEW", &qname(&db, v), 1).await?),
                Drop => format!("DROP VIEW {};", ident(v)),
                _ => {
                    let cols = dml_columns(self.columns(&db, v).await?);
                    dml(Select, &ident(v), &cols, self.limit, &DIALECT)
                }
            },
            ([_, f, name], _) if f == "@procedures" || f == "@functions" => {
                let what = if f == "@procedures" {
                    "PROCEDURE"
                } else {
                    "FUNCTION"
                };
                match kind {
                    Create => format!("{};", self.show_create(what, &qname(&db, name), 2).await?),
                    Drop => format!("DROP {what} {};", ident(name)),
                    _ => {
                        let args = self.routine_args(&db, name).await?;
                        if what == "PROCEDURE" {
                            format!("CALL {}(/* {args} */);", ident(name))
                        } else {
                            format!("SELECT {}(/* {args} */);", ident(name))
                        }
                    }
                }
            }
            ([_, _, t, sub, name], _) => match (sub.as_str(), kind) {
                ("@constraints", Create) => self.constraint_ddl(&db, t, name).await?,
                ("@constraints", _) => self.constraint_drop(&db, t, name).await?,
                ("@indexes", Create) => self.index_ddl(&db, t, name).await?,
                ("@indexes", _) if name == "PRIMARY" => {
                    format!("ALTER TABLE {} DROP PRIMARY KEY;", ident(t))
                }
                ("@indexes", _) => format!("DROP INDEX {} ON {};", ident(name), ident(t)),
                ("@triggers", Create) => {
                    format!("{};", self.show_create("TRIGGER", &qname(&db, name), 2).await?)
                }
                ("@triggers", _) => format!("DROP TRIGGER {};", ident(name)),
                _ => bail!("no script available for this object"),
            },
            _ => bail!("script {} is not available for this object", kind.label()),
        };
        Ok(Preview {
            database: Some(db),
            text,
        })
    }

    async fn properties(&self, path: &[String]) -> Result<Vec<PropSection>> {
        Ok(match path {
            [] => {
                let r = self
                    .strings(
                        "SELECT VERSION(), @@version_comment, @@hostname, @@port, @@max_connections, \
                           @@character_set_server, @@collation_server, @@time_zone, \
                           concat(round(@@innodb_buffer_pool_size / 1024 / 1024), ' MB'), @@datadir",
                        &[],
                    )
                    .await?;
                let r = r.into_iter().next().unwrap_or_default();
                let mut rows = pairs(
                    &[
                        "Version",
                        "Distribution",
                        "Host name",
                        "Port",
                        "max_connections",
                        "Character set",
                        "Collation",
                        "time_zone",
                        "InnoDB buffer pool",
                        "Data directory",
                    ],
                    &r,
                );
                for s in self
                    .strings(
                        "SHOW GLOBAL STATUS WHERE Variable_name IN ('Uptime', 'Threads_connected', 'Questions')",
                        &[],
                    )
                    .await?
                {
                    let value = if s[0] == "Uptime" {
                        let secs: u64 = s[1].parse().unwrap_or_default();
                        format!(
                            "{}d {:02}:{:02}:{:02}",
                            secs / 86400,
                            secs / 3600 % 24,
                            secs / 60 % 60,
                            secs % 60
                        )
                    } else {
                        s[1].clone()
                    };
                    rows.push((s[0].clone(), value));
                }
                let sizes = self
                    .table(
                        "SELECT s.SCHEMA_NAME AS `database`, s.DEFAULT_CHARACTER_SET_NAME AS charset, \
                           s.DEFAULT_COLLATION_NAME AS collation, count(t.TABLE_NAME) AS `tables`, \
                           concat(round(coalesce(sum(t.DATA_LENGTH + t.INDEX_LENGTH), 0) / 1024 / 1024, 1), ' MB') AS size \
                         FROM information_schema.SCHEMATA s \
                         LEFT JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = s.SCHEMA_NAME \
                         GROUP BY s.SCHEMA_NAME, s.DEFAULT_CHARACTER_SET_NAME, s.DEFAULT_COLLATION_NAME \
                         ORDER BY coalesce(sum(t.DATA_LENGTH + t.INDEX_LENGTH), 0) DESC",
                        &[],
                    )
                    .await?;
                vec![
                    PropSection::rows("Server", rows),
                    PropSection::table("Database", sizes),
                ]
            }
            [db] => {
                let d = db.as_str();
                let r = self
                    .strings(
                        "SELECT s.SCHEMA_NAME, s.DEFAULT_CHARACTER_SET_NAME, s.DEFAULT_COLLATION_NAME, \
                           (SELECT concat(round(coalesce(sum(DATA_LENGTH + INDEX_LENGTH), 0) / 1024 / 1024, 1), ' MB') \
                              FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?), \
                           (SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?), \
                           (SELECT count(*) FROM information_schema.PROCESSLIST WHERE DB = ?) \
                         FROM information_schema.SCHEMATA s WHERE s.SCHEMA_NAME = ?",
                        &[d, d, d, d],
                    )
                    .await?;
                let r = r.into_iter().next().unwrap_or_default();
                let largest = self
                    .table(
                        "SELECT TABLE_NAME AS `table`, ENGINE AS engine, TABLE_ROWS AS estimated_rows, \
                           concat(round((DATA_LENGTH + INDEX_LENGTH) / 1024 / 1024, 2), ' MB') AS total \
                         FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_TYPE <> 'VIEW' \
                         ORDER BY DATA_LENGTH + INDEX_LENGTH DESC LIMIT 25",
                        &[d],
                    )
                    .await?;
                vec![
                    PropSection::rows(
                        "General",
                        pairs(
                            &[
                                "Name",
                                "Character set",
                                "Collation",
                                "Size",
                                "Tables and views",
                                "Active connections",
                            ],
                            &r,
                        ),
                    ),
                    PropSection::table("Largest tables", largest),
                ]
            }
            [db, f, rel] if f == "@tables" || f == "@views" => {
                let params = [db.as_str(), rel.as_str()];
                let r = self
                    .strings(
                        "SELECT TABLE_NAME, lower(TABLE_TYPE), ENGINE, TABLE_ROWS, \
                           concat(round((DATA_LENGTH + INDEX_LENGTH) / 1024 / 1024, 2), ' MB'), \
                           concat(round(DATA_LENGTH / 1024 / 1024, 2), ' MB'), \
                           concat(round(INDEX_LENGTH / 1024 / 1024, 2), ' MB'), \
                           AUTO_INCREMENT, ROW_FORMAT, TABLE_COLLATION, CREATE_TIME, UPDATE_TIME, TABLE_COMMENT \
                         FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                        &params,
                    )
                    .await?;
                let r = r.into_iter().next().unwrap_or_default();
                let mut out = vec![PropSection::rows(
                    "General",
                    pairs(
                        &[
                            "Name",
                            "Type",
                            "Engine",
                            "Estimated rows",
                            "Total size",
                            "Data size",
                            "Index size",
                            "Next AUTO_INCREMENT",
                            "Row format",
                            "Collation",
                            "Created",
                            "Updated",
                            "Comment",
                        ],
                        &r,
                    )
                    .into_iter()
                    .filter(|(_, v)| !v.is_empty())
                    .collect(),
                )];
                out.push(PropSection::table(
                    "Columns",
                    self.table(
                        "SELECT ORDINAL_POSITION AS `#`, COLUMN_NAME AS `column`, COLUMN_TYPE AS type, \
                           IF(IS_NULLABLE = 'NO', 'NOT NULL', '') AS `null`, \
                           coalesce(COLUMN_DEFAULT, '') AS `default`, EXTRA AS extra, COLUMN_COMMENT AS comment \
                         FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                         ORDER BY ORDINAL_POSITION",
                        &params,
                    )
                    .await?,
                ));
                if f == "@tables" {
                    out.push(PropSection::table(
                        "Index",
                        self.table(
                            "SELECT INDEX_NAME AS name, IF(max(NON_UNIQUE) = 0, 'unique', '') AS `unique`, \
                               max(INDEX_TYPE) AS type, \
                               group_concat(COLUMN_NAME ORDER BY SEQ_IN_INDEX SEPARATOR ', ') AS `columns`, \
                               max(CARDINALITY) AS cardinality \
                             FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                             GROUP BY INDEX_NAME ORDER BY INDEX_NAME <> 'PRIMARY', 1",
                            &params,
                        )
                        .await?,
                    ));
                    out.push(PropSection::table(
                        "Foreign keys",
                        self.table(
                            "SELECT CONSTRAINT_NAME AS name, \
                               group_concat(COLUMN_NAME ORDER BY ORDINAL_POSITION SEPARATOR ', ') AS `columns`, \
                               concat(max(REFERENCED_TABLE_SCHEMA), '.', max(REFERENCED_TABLE_NAME)) AS `references`, \
                               group_concat(REFERENCED_COLUMN_NAME ORDER BY ORDINAL_POSITION SEPARATOR ', ') AS referenced_columns \
                             FROM information_schema.KEY_COLUMN_USAGE \
                             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND REFERENCED_TABLE_NAME IS NOT NULL \
                             GROUP BY CONSTRAINT_NAME ORDER BY 1",
                            &params,
                        )
                        .await?,
                    ));
                    out.push(PropSection::table(
                        "Referenced by",
                        self.table(
                            "SELECT concat(TABLE_SCHEMA, '.', TABLE_NAME) AS `table`, CONSTRAINT_NAME AS foreign_key, \
                               group_concat(COLUMN_NAME ORDER BY ORDINAL_POSITION SEPARATOR ', ') AS `columns` \
                             FROM information_schema.KEY_COLUMN_USAGE \
                             WHERE REFERENCED_TABLE_SCHEMA = ? AND REFERENCED_TABLE_NAME = ? \
                             GROUP BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME ORDER BY 1",
                            &params,
                        )
                        .await?,
                    ));
                } else {
                    let def = self
                        .one(
                            "SELECT VIEW_DEFINITION FROM information_schema.VIEWS \
                             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                            &params,
                            0,
                        )
                        .await?;
                    out.push(PropSection::rows("Definition", vec![("SQL".into(), def)]));
                }
                out
            }
            _ => bail!("no properties for this object"),
        })
    }

    fn syntax(&self) -> Syntax {
        Syntax::MySql
    }

    async fn completions(&self, database: Option<&str>) -> Result<Vec<Candidate>> {
        let db = pick_db(database, &self.default_db).to_string();
        let mut out = Vec::new();
        if !db.is_empty() {
            let rels = self
                .strings(
                    "SELECT c.TABLE_NAME, t.TABLE_TYPE, c.COLUMN_NAME, c.COLUMN_TYPE \
                     FROM information_schema.COLUMNS c JOIN information_schema.TABLES t \
                       ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
                     WHERE c.TABLE_SCHEMA = ? ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION LIMIT 50000",
                    &[&db],
                )
                .await?;
            let mut last = String::new();
            for r in rels {
                let [rel, ty, col, col_ty] = <[String; 4]>::try_from(r).unwrap_or_default();
                if rel != last {
                    let k = if ty == "VIEW" { Kind::View } else { Kind::Table };
                    out.push(Candidate::new(&rel, k).parent(&db).detail(&db));
                    last = rel.clone();
                }
                out.push(Candidate::new(col, Kind::Column).parent(&rel).detail(col_ty));
            }
            for r in self
                .strings(
                    "SELECT ROUTINE_NAME, lower(ROUTINE_TYPE) FROM information_schema.ROUTINES \
                     WHERE ROUTINE_SCHEMA = ? LIMIT 5000",
                    &[&db],
                )
                .await?
            {
                out.push(
                    Candidate::new(&r[0], Kind::Function)
                        .parent(&db)
                        .detail(&r[1]),
                );
            }
            out.push(Candidate::new(&db, Kind::Schema));
        }
        for r in self
            .strings("SELECT SCHEMA_NAME FROM information_schema.SCHEMATA", &[])
            .await?
        {
            if r[0] != db {
                out.push(Candidate::new(&r[0], Kind::Database));
            }
        }
        Ok(out)
    }

    async fn execute(&self, database: Option<&str>, text: &str) -> Result<QueryResult> {
        let db = pick_db(database, &self.default_db).to_string();
        let mut conn = self.session(&db).await?;
        let result = self.run(&mut conn, text).await;
        match &result {
            Err(e) if e.is_fatal() => {} // drop the broken connection
            _ => {
                self.sessions.lock().await.insert(db, conn);
            }
        }
        Ok(result?)
    }

    async fn disconnect(&self) {
        let sessions: Vec<Conn> = self.sessions.lock().await.drain().map(|(_, c)| c).collect();
        for c in sessions {
            let _ = c.disconnect().await;
        }
        if let Some(pool) = self.pool.lock().await.take() {
            let _ = pool.disconnect().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_shown_like_the_mysql_client() {
        assert_eq!(show(&Value::Date(2026, 1, 2, 0, 0, 0, 0)), "2026-01-02");
        assert_eq!(
            show(&Value::Date(2026, 1, 2, 3, 4, 5, 60)),
            "2026-01-02 03:04:05.000060"
        );
        assert_eq!(show(&Value::Time(true, 1, 2, 3, 4, 0)), "-26:03:04");
        assert_eq!(show(&Value::Bytes(vec![0xff, 0x00])), "0xFF00 (2 bytes)");
        assert_eq!(ident("a`b"), "`a``b`");
    }

    fn conn() -> Option<Connection> {
        let (cfg, _) = crate::config::load().ok()?;
        cfg.connections
            .into_iter()
            .find(|c| c.kind == "mysql" || c.kind == "mariadb")
    }

    /// Builds a throwaway database `dbdeck_test`, checks tree / scripts / properties
    /// against it, and drops it again.
    #[tokio::test]
    #[ignore = "needs a MySQL or MariaDB connection in config.toml"]
    async fn live_tree_scripts_properties() {
        let d = MySql::new(&conn().unwrap(), 100);
        let db = "dbdeck_test";
        d.execute(None, &format!("DROP DATABASE IF EXISTS {db}; CREATE DATABASE {db}"))
            .await
            .unwrap();
        let result = check_tree(&d, db).await;
        d.execute(None, &format!("DROP DATABASE {db}")).await.unwrap();
        d.disconnect().await;
        result.unwrap();
    }

    async fn check_tree(d: &MySql, db: &str) -> Result<()> {
        anyhow::ensure!(!d.ping().await?.is_empty());
        d.execute(
            Some(db),
            "CREATE TABLE author (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(100) NOT NULL UNIQUE); \
             CREATE TABLE book (id BIGINT AUTO_INCREMENT PRIMARY KEY, \
               author_id INT, title VARCHAR(200) NOT NULL, price DECIMAL(10,2), \
               CONSTRAINT book_author FOREIGN KEY (author_id) REFERENCES author(id) ON DELETE CASCADE); \
             CREATE INDEX book_title_idx ON book (title); \
             CREATE VIEW book_v AS SELECT b.title, a.name FROM book b JOIN author a ON a.id = b.author_id; \
             CREATE FUNCTION add2(a INT, b INT) RETURNS INT DETERMINISTIC RETURN a + b; \
             CREATE PROCEDURE noop(IN x INT) BEGIN SELECT x; END; \
             CREATE TRIGGER book_touch BEFORE UPDATE ON book FOR EACH ROW SET NEW.title = NEW.title; \
             INSERT INTO author (name) VALUES ('a'); \
             INSERT INTO book (author_id, title, price) VALUES (1, 'X', 2.5)",
        )
        .await?;
        let r = d.execute(Some(db), "SELECT id, title, price, NULL AS n FROM book").await?;
        anyhow::ensure!(r.rows == [["1", "X", "2.50", "NULL"]], "{r:?}");

        let db_s = db.to_string();
        let folders = d.browse(std::slice::from_ref(&db_s)).await?;
        let counts: Vec<&str> = folders.iter().map(|f| f.detail.as_str()).collect();
        anyhow::ensure!(counts == ["2", "1", "1", "1"], "{folders:?}");
        let tables = d.browse(&folders[0].path).await?;
        let book = tables.iter().find(|t| t.label == "book").expect("book");
        let sub = d.browse(&book.path).await?;
        anyhow::ensure!(d.browse(&sub[0].path).await?.len() == 4);
        anyhow::ensure!(d.browse(&sub[1].path).await?.len() == 2); // pk, fk
        anyhow::ensure!(d.browse(&sub[2].path).await?.len() == 3); // PRIMARY, fk index, title
        anyhow::ensure!(d.browse(&sub[3].path).await?.len() == 1);

        for folder in &folders {
            for n in d.browse(&folder.path).await? {
                for k in d.scripts(&n.path) {
                    let text = d.script(&n.path, k).await?.text;
                    anyhow::ensure!(!text.trim().is_empty(), "{k:?} {:?}", n.path);
                    if matches!(k, ScriptKind::Select | ScriptKind::Update | ScriptKind::Delete) {
                        let r = d.execute(Some(db), &text).await?;
                        if k != ScriptKind::Select {
                            anyhow::ensure!(r.message.contains("0 rows"), "{}", r.message);
                        }
                    }
                }
                if n.expandable {
                    for child in d.browse(&n.path).await? {
                        if child.kind == NodeKind::Folder {
                            for leaf in d.browse(&child.path).await? {
                                for k in d.scripts(&leaf.path) {
                                    d.script(&leaf.path, k).await?;
                                }
                            }
                        }
                    }
                    anyhow::ensure!(!d.properties(&n.path).await?.is_empty());
                }
            }
        }
        let ddl = d.script(&book.path, ScriptKind::Create).await?.text;
        anyhow::ensure!(ddl.contains("ON DELETE CASCADE") && ddl.contains("book_touch"), "{ddl}");
        let insert = d.script(&book.path, ScriptKind::Insert).await?.text;
        anyhow::ensure!(!insert.contains("`id`"), "auto_increment skipped: {insert}");
        anyhow::ensure!(!d.properties(&[]).await?.is_empty());
        anyhow::ensure!(!d.properties(std::slice::from_ref(&db_s)).await?.is_empty());
        let words = d.completions(Some(db)).await?;
        anyhow::ensure!(words.iter().any(|c| c.word == "title" && c.kind == Kind::Column));
        Ok(())
    }
}
