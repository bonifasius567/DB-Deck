//! SQLite: a database file on this computer, opened with the bundled SQLite.
//!
//! The file is `database` in config.toml (`~` is expanded). rusqlite is
//! synchronous, so every call runs on a blocking thread with the one shared
//! connection. The tree starts at the schemas of that connection (`main` and
//! any `ATTACH`ed database).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::types::ValueRef;
use rusqlite::{Batch, Connection, OpenFlags};

use super::{Dialect, DmlColumn, Driver, dml};
use crate::completion::{Candidate, Kind, Syntax};
use crate::config::{self, Connection as ConnConfig};
use crate::model::{
    ActionSpec, Node, NodeKind, Preview, PropSection, QueryResult, ScriptKind, pairs,
};

pub struct Sqlite {
    /// The configured value, for messages.
    file: String,
    path: PathBuf,
    limit: usize,
    conn: Arc<Mutex<Option<Connection>>>,
}

impl Sqlite {
    pub fn new(c: &ConnConfig, limit: usize) -> Self {
        let file = c.database.clone().unwrap_or_default().trim().to_string();
        Self {
            path: config::expand_home(&file),
            file,
            limit,
            conn: Arc::new(Mutex::new(None)),
        }
    }

    /// Run `f` with the connection on a blocking thread, opening the file first if needed.
    async fn with<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        if self.file.is_empty() {
            bail!("set `database` to the path of the SQLite file in config.toml");
        }
        let (slot, path) = (self.conn.clone(), self.path.clone());
        tokio::task::spawn_blocking(move || {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                if let Some(dir) = path.parent()
                    && !dir.as_os_str().is_empty()
                    && !dir.is_dir()
                {
                    bail!("folder {} does not exist", dir.display());
                }
                let c = Connection::open_with_flags(
                    &path,
                    OpenFlags::SQLITE_OPEN_READ_WRITE
                        | OpenFlags::SQLITE_OPEN_CREATE
                        | OpenFlags::SQLITE_OPEN_URI
                        | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .with_context(|| format!("opening {}", path.display()))?;
                c.busy_timeout(Duration::from_secs(5))?;
                *guard = Some(c);
            }
            f(guard.as_ref().expect("opened above"))
        })
        .await
        .context("SQLite worker stopped")?
    }

    /// Rows of a catalog query as text (NULL becomes "").
    async fn strings(&self, sql: String, params: Vec<String>) -> Result<Vec<Vec<String>>> {
        self.with(move |c| rows(c, &sql, &params)).await
    }

    async fn table(&self, sql: String, params: Vec<String>) -> Result<QueryResult> {
        let limit = self.limit;
        self.with(move |c| {
            let stmt = c.prepare(&sql)?;
            let columns = stmt.column_names().iter().map(|s| s.to_string()).collect();
            drop(stmt);
            Ok(QueryResult::table(columns, rows(c, &sql, &params)?, limit))
        })
        .await
    }

    async fn columns(&self, schema: &str, rel: &str) -> Result<Vec<Column>> {
        let rows = self
            .strings(
                "SELECT name, type, \"notnull\", pk, hidden \
                 FROM pragma_table_xinfo(?1, ?2) WHERE hidden <> 1 ORDER BY cid"
                    .into(),
                vec![rel.into(), schema.into()],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| Column {
                name: r[0].clone(),
                ty: r[1].clone(),
                not_null: r[2] == "1",
                pk: r[3] != "0",
                generated: r[4] == "2" || r[4] == "3",
            })
            .collect())
    }

    async fn column_nodes(&self, schema: &str, rel: &str, parent: &[String]) -> Result<Vec<Node>> {
        Ok(self
            .columns(schema, rel)
            .await?
            .into_iter()
            .map(|c| {
                let kind = if c.pk {
                    NodeKind::KeyColumn
                } else {
                    NodeKind::Column
                };
                let mut detail = if c.ty.is_empty() {
                    "any".to_string()
                } else {
                    c.ty.to_lowercase()
                };
                if c.not_null {
                    detail.push_str(" not null");
                }
                if c.generated {
                    detail.push_str(" generated");
                }
                Node::new(parent, &c.name, kind, false).detail(detail)
            })
            .collect())
    }

    /// `sql` of an object in `schema.sqlite_schema`.
    async fn object_sql(&self, schema: &str, ty: &str, name: &str) -> Result<Option<String>> {
        let r = self
            .strings(
                format!(
                    "SELECT coalesce(sql, '') FROM {}.sqlite_schema WHERE type = ?1 AND name = ?2",
                    ident(schema)
                ),
                vec![ty.into(), name.into()],
            )
            .await?;
        let Some(sql) = r.into_iter().next().and_then(|r| r.into_iter().next()) else {
            bail!("{ty} {name} not found (was it dropped?)")
        };
        Ok((!sql.is_empty()).then_some(sql))
    }

    /// CREATE TABLE as stored, followed by its indexes and triggers.
    async fn table_ddl(&self, schema: &str, table: &str) -> Result<String> {
        let sql = self
            .object_sql(schema, "table", table)
            .await?
            .context("table has no stored SQL")?;
        let mut out = format!("{};\n", stored(&sql));
        for r in self
            .strings(
                format!(
                    "SELECT sql FROM {}.sqlite_schema WHERE type IN ('index', 'trigger') \
                     AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY type, name",
                    ident(schema)
                ),
                vec![table.into()],
            )
            .await?
        {
            out.push_str(&format!("\n{};", stored(&r[0])));
        }
        Ok(out)
    }

    async fn schemas(&self) -> Result<Vec<(String, String)>> {
        Ok(self
            .strings(
                "SELECT name, file FROM pragma_database_list WHERE name <> 'temp' ORDER BY seq".into(),
                Vec::new(),
            )
            .await?
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect())
    }
}

struct Column {
    name: String,
    ty: String,
    not_null: bool,
    pk: bool,
    generated: bool,
}

const TABLE_FOLDERS: [(&str, &str); 4] = [
    ("@columns", "Columns"),
    ("@constraints", "Keys & Constraints"),
    ("@indexes", "Indexes"),
    ("@triggers", "Triggers"),
];

const DIALECT: Dialect = Dialect {
    quote: ident,
    top: false,
    never: "false",
};

/// Tables that SQLite manages itself.
const USER_TABLE: &str = "name NOT LIKE 'sqlite\\_%' ESCAPE '\\'";

fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `"schema"."name"`.
fn qname(schema: &str, name: &str) -> String {
    format!("{}.{}", ident(schema), ident(name))
}

/// Stored SQL without a trailing `;`.
fn stored(sql: &str) -> String {
    sql.trim_end().trim_end_matches(';').to_string()
}

/// A value as shown in the grid.
fn show(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => "NULL".into(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(b) => {
            let hex: String = b.iter().take(64).map(|x| format!("{x:02x}")).collect();
            let more = if b.len() > 64 { "…" } else { "" };
            format!("x'{hex}{more}' ({} bytes)", b.len())
        }
    }
}

fn rows(c: &Connection, sql: &str, params: &[String]) -> Result<Vec<Vec<String>>> {
    let mut stmt = c.prepare(sql)?;
    let n = stmt.column_count();
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push(
            (0..n)
                .map(|i| match r.get_ref(i) {
                    Ok(ValueRef::Null) | Err(_) => String::new(),
                    Ok(v) => show(v),
                })
                .collect(),
        );
    }
    Ok(out)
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

/// Run `text` (one or more statements). Returns the last result with rows.
fn run(c: &Connection, text: &str, limit: usize) -> Result<QueryResult> {
    let mut batch = Batch::new(c, text);
    let mut statements = 0;
    let mut result: Option<QueryResult> = None;
    let mut changed = 0;
    while let Some(mut stmt) = batch.next()? {
        statements += 1;
        let n = stmt.column_count();
        if n == 0 {
            stmt.raw_execute()?;
            changed = c.changes();
            continue;
        }
        let columns: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        let mut rows = stmt.raw_query();
        let mut kept = Vec::new();
        let mut total = 0usize;
        while let Some(r) = rows.next()? {
            total += 1;
            if kept.len() < limit {
                kept.push((0..n).map(|i| r.get_ref(i).map(show).unwrap_or_default()).collect());
            }
        }
        let truncated = total > kept.len();
        result = Some(QueryResult {
            columns,
            message: if truncated {
                format!("showing {} of {total} rows", kept.len())
            } else {
                format!("{total} rows")
            },
            rows: kept,
            truncated,
        });
    }
    Ok(match result {
        Some(mut r) => {
            if statements > 1 {
                r.message = format!("{} ({statements} statements)", r.message);
            }
            r
        }
        None if statements > 1 => QueryResult::message(format!("{statements} statements executed")),
        None if statements == 0 => QueryResult::message("nothing to run"),
        None => QueryResult::message(format!("OK — {changed} rows affected")),
    })
}

#[async_trait]
impl Driver for Sqlite {
    fn snippets(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "Tables and views",
                "SELECT type, name, tbl_name\nFROM sqlite_schema\nWHERE name NOT LIKE 'sqlite_%'\nORDER BY type, name;",
            ),
            ("Columns of a table", "SELECT * FROM pragma_table_xinfo('table_name');"),
            ("Indexes of a table", "SELECT * FROM pragma_index_list('table_name');"),
            ("Foreign keys of a table", "SELECT * FROM pragma_foreign_key_list('table_name');"),
            ("Integrity check", "PRAGMA integrity_check;"),
            ("Journal mode", "PRAGMA journal_mode;"),
            ("Turn on foreign keys", "PRAGMA foreign_keys = ON;"),
            (
                "Create table",
                "CREATE TABLE example (\n    id INTEGER PRIMARY KEY,\n    name TEXT NOT NULL,\n    created_at TEXT NOT NULL DEFAULT (datetime('now'))\n) STRICT;",
            ),
            (
                "Upsert",
                "INSERT INTO example (id, name)\nVALUES (1, 'a')\nON CONFLICT (id) DO UPDATE SET name = excluded.name;",
            ),
        ]
    }

    fn can_explain(&self) -> bool {
        true
    }

    async fn explain(&self, database: Option<&str>, text: &str) -> Result<QueryResult> {
        self.execute(database, &format!("EXPLAIN QUERY PLAN {}", text.trim()))
            .await
    }

    /// One connection with its attached schemas: there is no database to pick.
    fn context_label(&self) -> Option<&'static str> {
        None
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "Integrity check",
                "PRAGMA integrity_check",
                "PRAGMA integrity_check",
            ),
            ActionSpec::query(
                "Foreign key check",
                "Rows whose foreign key points at nothing",
                "PRAGMA foreign_key_check",
            ),
            ActionSpec::query(
                "Optimize",
                "PRAGMA optimize: refresh statistics where needed",
                "PRAGMA optimize",
            )
            .toast(),
            ActionSpec::query("ANALYZE", "Refresh query planner statistics", "ANALYZE").toast(),
            ActionSpec::query(
                "WAL checkpoint",
                "Write the WAL file into the database and truncate it",
                "PRAGMA wal_checkpoint(TRUNCATE)",
            ),
            ActionSpec::query(
                "VACUUM",
                "Rebuild the file to reclaim free pages (locks the database)",
                "VACUUM",
            )
            .toast(),
            ActionSpec::query(
                "Attach database",
                "ATTACH another SQLite file to this connection",
                "ATTACH DATABASE '{{file}}' AS \"{{name}}\"",
            )
            .toast(),
        ]
    }

    async fn ping(&self) -> Result<String> {
        let v = self
            .strings("SELECT sqlite_version()".into(), Vec::new())
            .await?;
        let v = v.first().and_then(|r| r.first()).cloned().unwrap_or_default();
        Ok(format!("SQLite {v} — {}", self.path.display()))
    }

    async fn browse(&self, path: &[String]) -> Result<Vec<Node>> {
        use NodeKind as K;
        let p = path;
        Ok(match path {
            [] => self
                .schemas()
                .await?
                .into_iter()
                .map(|(name, file)| {
                    let file = if file.is_empty() {
                        "in memory".to_string()
                    } else {
                        std::path::Path::new(&file)
                            .file_name()
                            .map(|f| f.to_string_lossy().into_owned())
                            .unwrap_or(file)
                    };
                    Node::new(p, name, K::Database, true).detail(file)
                })
                .collect(),
            [db] => {
                let r = self
                    .strings(
                        format!(
                            "SELECT count(*) FILTER (WHERE type = 'table' AND {USER_TABLE}), \
                               count(*) FILTER (WHERE type = 'view') FROM {}.sqlite_schema",
                            ident(db)
                        ),
                        Vec::new(),
                    )
                    .await?;
                let r = r.into_iter().next().unwrap_or_default();
                [("@tables", "Tables"), ("@views", "Views")]
                    .iter()
                    .enumerate()
                    .map(|(i, (key, label))| {
                        Node::folder(p, key, label).detail(r.get(i).cloned().unwrap_or_default())
                    })
                    .collect()
            }
            [db, folder] => {
                let (ty, kind) = match folder.as_str() {
                    "@tables" => ("table", K::Table),
                    "@views" => ("view", K::View),
                    _ => return Ok(Vec::new()),
                };
                self.strings(
                    format!(
                        "SELECT name, CASE WHEN sql LIKE '%WITHOUT ROWID%' THEN 'without rowid' ELSE '' END \
                         FROM {}.sqlite_schema WHERE type = ?1 AND {USER_TABLE} ORDER BY name",
                        ident(db)
                    ),
                    vec![ty.into()],
                )
                .await?
                .into_iter()
                .map(|r| Node::new(p, &r[0], kind, true).detail(&r[1]))
                .collect()
            }
            [_, f, _] if f == "@tables" => TABLE_FOLDERS
                .iter()
                .map(|(key, label)| Node::folder(p, key, label))
                .collect(),
            [db, f, view] if f == "@views" => self.column_nodes(db, view, p).await?,
            [db, _, table, sub] => match sub.as_str() {
                "@columns" => self.column_nodes(db, table, p).await?,
                "@constraints" => {
                    let mut out = Vec::new();
                    let pk: Vec<String> = self
                        .strings(
                            "SELECT name FROM pragma_table_info(?1, ?2) WHERE pk > 0 ORDER BY pk"
                                .into(),
                            vec![table.clone(), db.clone()],
                        )
                        .await?
                        .into_iter()
                        .map(|r| r[0].clone())
                        .collect();
                    if !pk.is_empty() {
                        out.push(
                            Node::keyed(p, "@pk", "PRIMARY KEY", K::Constraint, false)
                                .detail(pk.join(", ")),
                        );
                    }
                    for r in self
                        .strings(
                            "SELECT id, \"table\", group_concat(\"from\", ', '), group_concat(\"to\", ', ') \
                             FROM pragma_foreign_key_list(?1, ?2) GROUP BY id ORDER BY id"
                                .into(),
                            vec![table.clone(), db.clone()],
                        )
                        .await?
                    {
                        out.push(
                            Node::keyed(
                                p,
                                format!("@fk{}", r[0]),
                                format!("FOREIGN KEY ({})", r[2]),
                                K::Constraint,
                                false,
                            )
                            .detail(format!("→ {}({})", r[1], r[3])),
                        );
                    }
                    out
                }
                "@indexes" => self
                    .strings(
                        "SELECT name, concat_ws(' · ', CASE WHEN \"unique\" THEN 'unique' END, \
                           CASE origin WHEN 'pk' THEN 'primary key' WHEN 'u' THEN 'constraint' END, \
                           CASE WHEN partial THEN 'partial' END) \
                         FROM pragma_index_list(?1, ?2) ORDER BY origin <> 'pk', name"
                            .into(),
                        vec![table.clone(), db.clone()],
                    )
                    .await?
                    .into_iter()
                    .map(|r| Node::new(p, &r[0], K::Index, false).detail(&r[1]))
                    .collect(),
                "@triggers" => self
                    .strings(
                        format!(
                            "SELECT name FROM {}.sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1 \
                             ORDER BY name",
                            ident(db)
                        ),
                        vec![table.clone()],
                    )
                    .await?
                    .into_iter()
                    .map(|r| Node::new(p, &r[0], K::Trigger, false))
                    .collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        })
    }

    fn preview(&self, path: &[String]) -> Option<Preview> {
        match path {
            [db, f, rel, ..] if f == "@tables" || f == "@views" => Some(Preview {
                database: None,
                text: format!("SELECT * FROM {} LIMIT {}", qname(db, rel), self.limit),
            }),
            _ => None,
        }
    }

    fn scripts(&self, path: &[String]) -> Vec<ScriptKind> {
        use ScriptKind::*;
        match path {
            [_, f, _] if f == "@tables" => vec![Create, Select, Insert, Update, Delete, Drop],
            [_, f, _] if f == "@views" => vec![Create, Select, Drop],
            // Indexes made for PRIMARY KEY / UNIQUE have no SQL and cannot be dropped.
            [_, _, _, sub, name] if sub == "@indexes" && name.starts_with("sqlite_autoindex_") => {
                Vec::new()
            }
            [_, _, _, sub, _] if sub == "@indexes" || sub == "@triggers" => vec![Create, Drop],
            _ => Vec::new(),
        }
    }

    async fn script(&self, path: &[String], kind: ScriptKind) -> Result<Preview> {
        use ScriptKind::*;
        let text = match path {
            [db, f, t] if f == "@tables" => {
                let q = qname(db, t);
                match kind {
                    Create => self.table_ddl(db, t).await?,
                    Drop => format!("DROP TABLE {q};"),
                    _ => {
                        let cols = dml_columns(self.columns(db, t).await?);
                        dml(kind, &q, &cols, self.limit, &DIALECT)
                    }
                }
            }
            [db, f, v] if f == "@views" => match kind {
                Create => format!(
                    "{};",
                    stored(&self.object_sql(db, "view", v).await?.unwrap_or_default())
                ),
                Drop => format!("DROP VIEW {};", qname(db, v)),
                _ => {
                    let cols = dml_columns(self.columns(db, v).await?);
                    dml(Select, &qname(db, v), &cols, self.limit, &DIALECT)
                }
            },
            [db, _, _, sub, name] => {
                let ty = if sub == "@indexes" { "index" } else { "trigger" };
                match kind {
                    Create => match self.object_sql(db, ty, name).await? {
                        Some(sql) => format!("{};", stored(&sql)),
                        None => bail!(
                            "{name} is created automatically by a PRIMARY KEY or UNIQUE constraint"
                        ),
                    },
                    _ => format!("DROP {} {};", ty.to_uppercase(), qname(db, name)),
                }
            }
            _ => bail!("script {} is not available for this object", kind.label()),
        };
        Ok(Preview {
            database: None,
            text,
        })
    }

    async fn properties(&self, path: &[String]) -> Result<Vec<PropSection>> {
        Ok(match path {
            [] | [_] => {
                let schema = path.first().cloned().unwrap_or_else(|| "main".into());
                let s = ident(&schema);
                let sch = schema.clone();
                let mut r = self
                    .with(move |c| {
                        let s = ident(&sch);
                        let one = |sql: String| -> Result<String> {
                            Ok(rows(c, &sql, &[])?
                                .into_iter()
                                .next()
                                .and_then(|r| r.into_iter().next())
                                .unwrap_or_default())
                        };
                        Ok(vec![
                            one("SELECT sqlite_version()".into())?,
                            one(format!(
                                "SELECT file FROM pragma_database_list WHERE name = {}",
                                lit(&sch)
                            ))?,
                            one(format!("PRAGMA {s}.page_size"))?,
                            one(format!("PRAGMA {s}.page_count"))?,
                            one(format!("PRAGMA {s}.freelist_count"))?,
                            one(format!("PRAGMA {s}.journal_mode"))?,
                            one("PRAGMA encoding".into())?,
                            one(format!("PRAGMA {s}.user_version"))?,
                            one("PRAGMA foreign_keys".into())?,
                            one(format!(
                                "SELECT count(*) FROM {s}.sqlite_schema WHERE type = 'table' AND {USER_TABLE}"
                            ))?,
                        ])
                    })
                    .await?;
                if let (Some(size), Some(count)) = (
                    r.get(2).and_then(|v| v.parse::<u64>().ok()),
                    r.get(3).and_then(|v| v.parse::<u64>().ok()),
                ) {
                    r.insert(4, format_size(size * count));
                }
                let mut out = vec![PropSection::rows(
                    if path.is_empty() { "Server" } else { "General" },
                    pairs(
                        &[
                            "SQLite version",
                            "File",
                            "Page size",
                            "Pages",
                            "Size",
                            "Free pages",
                            "Journal mode",
                            "Encoding",
                            "user_version",
                            "Foreign keys enforced",
                            "Tables",
                        ],
                        &r,
                    ),
                )];
                if path.is_empty() {
                    out.push(PropSection::table(
                        "Databases",
                        self.table(
                            "SELECT name AS database, file FROM pragma_database_list ORDER BY seq"
                                .into(),
                            Vec::new(),
                        )
                        .await?,
                    ));
                } else {
                    // Row counts are exact (SQLite keeps no estimate), so list at most 200 tables.
                    let tables = self
                        .strings(
                            format!(
                                "SELECT name FROM {s}.sqlite_schema WHERE type = 'table' AND {USER_TABLE} \
                                 ORDER BY name LIMIT 200"
                            ),
                            Vec::new(),
                        )
                        .await?;
                    if !tables.is_empty() {
                        let sql = tables
                            .iter()
                            .map(|t| {
                                format!(
                                    "SELECT {} AS \"table\", count(*) AS \"rows\" FROM {}",
                                    lit(&t[0]),
                                    qname(&schema, &t[0])
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(" UNION ALL ");
                        out.push(PropSection::table(
                            "Tables",
                            self.table(sql, Vec::new()).await?,
                        ));
                    }
                }
                out
            }
            [db, f, rel] if f == "@tables" || f == "@views" => {
                let table = f == "@tables";
                let params = vec![rel.clone(), db.clone()];
                let info = self
                    .strings(
                        "SELECT type, ncol, CASE WHEN wr THEN 'yes' ELSE 'no' END, \
                           CASE WHEN strict THEN 'yes' ELSE 'no' END \
                         FROM pragma_table_list WHERE name = ?1 AND schema = ?2"
                            .into(),
                        params.clone(),
                    )
                    .await?;
                let info = info.into_iter().next().unwrap_or_default();
                let count = self
                    .strings(format!("SELECT count(*) FROM {}", qname(db, rel)), Vec::new())
                    .await?;
                let count = count.first().and_then(|r| r.first()).cloned().unwrap_or_default();
                let mut rows = vec![
                    ("Name".to_string(), rel.clone()),
                    ("Type".into(), info.first().cloned().unwrap_or_default()),
                    ("Columns".into(), info.get(1).cloned().unwrap_or_default()),
                    ("Rows".into(), count),
                ];
                if table {
                    rows.push(("WITHOUT ROWID".into(), info.get(2).cloned().unwrap_or_default()));
                    rows.push(("STRICT".into(), info.get(3).cloned().unwrap_or_default()));
                }
                let mut out = vec![PropSection::rows("General", rows)];
                out.push(PropSection::table(
                    "Columns",
                    self.table(
                        "SELECT cid AS \"#\", name AS \"column\", type, \
                           CASE WHEN \"notnull\" THEN 'NOT NULL' ELSE '' END AS \"null\", \
                           coalesce(dflt_value, '') AS \"default\", \
                           CASE WHEN pk > 0 THEN pk ELSE '' END AS pk \
                         FROM pragma_table_xinfo(?1, ?2) WHERE hidden <> 1 ORDER BY cid"
                            .into(),
                        params.clone(),
                    )
                    .await?,
                ));
                if table {
                    out.push(PropSection::table(
                        "Index",
                        self.table(
                            format!(
                                "SELECT l.name, CASE WHEN l.\"unique\" THEN 'unique' ELSE '' END AS \"unique\", \
                                   l.origin, coalesce(m.sql, '') AS definition \
                                 FROM pragma_index_list(?1, ?2) l \
                                 LEFT JOIN {}.sqlite_schema m ON m.type = 'index' AND m.name = l.name \
                                 ORDER BY 1",
                                ident(db)
                            ),
                            params.clone(),
                        )
                        .await?,
                    ));
                    out.push(PropSection::table(
                        "Foreign keys",
                        self.table(
                            "SELECT id, \"from\", \"table\" AS \"references\", \"to\", on_update, on_delete \
                             FROM pragma_foreign_key_list(?1, ?2) ORDER BY id, seq"
                                .into(),
                            params.clone(),
                        )
                        .await?,
                    ));
                    out.push(PropSection::table(
                        "Referenced by",
                        self.table(
                            format!(
                                "SELECT m.name AS \"table\", f.\"from\", f.\"to\", f.on_delete \
                                 FROM {}.sqlite_schema m, pragma_foreign_key_list(m.name, ?2) f \
                                 WHERE m.type = 'table' AND f.\"table\" = ?1 ORDER BY 1",
                                ident(db)
                            ),
                            params.clone(),
                        )
                        .await?,
                    ));
                }
                let ty = if table { "table" } else { "view" };
                if let Some(sql) = self.object_sql(db, ty, rel).await? {
                    out.push(PropSection::rows("Definition", vec![("SQL".into(), sql)]));
                }
                out
            }
            _ => bail!("no properties for this object"),
        })
    }

    fn syntax(&self) -> Syntax {
        Syntax::Sqlite
    }

    async fn completions(&self, _database: Option<&str>) -> Result<Vec<Candidate>> {
        let mut out = Vec::new();
        for (schema, _) in self.schemas().await? {
            let rows = self
                .strings(
                    format!(
                        "SELECT m.name, m.type, coalesce(c.name, ''), coalesce(c.type, '') \
                         FROM {}.sqlite_schema m LEFT JOIN pragma_table_info(m.name, ?1) c \
                         WHERE m.type IN ('table', 'view') AND m.{USER_TABLE} \
                         ORDER BY m.name, c.cid LIMIT 50000",
                        ident(&schema)
                    ),
                    vec![schema.clone()],
                )
                .await?;
            let mut last = String::new();
            for r in rows {
                let [rel, ty, col, col_ty] = <[String; 4]>::try_from(r).unwrap_or_default();
                if rel != last {
                    let k = if ty == "view" { Kind::View } else { Kind::Table };
                    out.push(Candidate::new(&rel, k).parent(&schema).detail(&schema));
                    last = rel.clone();
                }
                if !col.is_empty() {
                    out.push(Candidate::new(col, Kind::Column).parent(&rel).detail(col_ty));
                }
            }
            out.push(Candidate::new(schema, Kind::Schema));
        }
        Ok(out)
    }

    async fn script_database(&self, database: &str) -> Result<String> {
        let schema = database.to_string();
        self.with(move |c| dump(c, &schema)).await
    }

    async fn execute(&self, _database: Option<&str>, text: &str) -> Result<QueryResult> {
        let (text, limit) = (text.to_string(), self.limit);
        self.with(move |c| run(c, &text, limit)).await
    }

    async fn disconnect(&self) {
        let slot = self.conn.clone();
        let _ = tokio::task::spawn_blocking(move || {
            slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        })
        .await;
    }
}

/// A value as an SQL literal that reads back exactly.
fn literal(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => "NULL".into(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) if f.is_infinite() => {
            if f > 0.0 { "9e999".into() } else { "-9e999".into() }
        }
        // `{:?}` is the shortest text that parses back to the same f64.
        ValueRef::Real(f) => format!("{f:?}"),
        ValueRef::Text(t) => lit(&String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => {
            let hex: String = b.iter().map(|x| format!("{x:02X}")).collect();
            format!("X'{hex}'")
        }
    }
}

/// Schema and data of `schema` as a script, in the shape of `sqlite3 .dump`:
/// tables with their rows, AUTOINCREMENT counters, then views, indexes and triggers.
fn dump(c: &Connection, schema: &str) -> Result<String> {
    let s = ident(schema);
    let mut out = String::from(
        "-- SQLite database dumped by DB Deck\nPRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n",
    );
    let tables = rows(
        c,
        &format!(
            "SELECT m.name, m.sql, coalesce(l.type, 'table') FROM {s}.sqlite_schema m \
             LEFT JOIN pragma_table_list l ON l.schema = ?1 AND l.name = m.name \
             WHERE m.type = 'table' AND m.sql IS NOT NULL ORDER BY m.rowid"
        ),
        &[schema.to_string()],
    )?;
    let mut skipped = std::collections::HashSet::new();
    let mut has_sequence = false;
    for t in &tables {
        let (name, sql, ty) = (&t[0], &t[1], &t[2]);
        if name == "sqlite_sequence" {
            has_sequence = true;
        }
        // Internal tables, and shadow tables that their virtual table recreates.
        if name.starts_with("sqlite_") || ty == "shadow" {
            skipped.insert(name.clone());
            continue;
        }
        out.push_str(&format!("{};\n", stored(sql)));
        let cols: Vec<String> = rows(
            c,
            "SELECT name FROM pragma_table_xinfo(?1, ?2) WHERE hidden = 0 ORDER BY cid",
            &[name.clone(), schema.to_string()],
        )?
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
        if cols.is_empty() {
            continue;
        }
        let list = cols.iter().map(|c| ident(c)).collect::<Vec<_>>().join(",");
        let prefix = format!("INSERT INTO {}({list}) VALUES(", ident(name));
        let mut stmt = c.prepare(&format!("SELECT {list} FROM {s}.{}", ident(name)))?;
        let mut data = stmt.query([])?;
        while let Some(r) = data.next()? {
            out.push_str(&prefix);
            for i in 0..cols.len() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&literal(r.get_ref(i)?));
            }
            out.push_str(");\n");
        }
    }
    if has_sequence {
        out.push_str("DELETE FROM sqlite_sequence;\n");
        for r in rows(c, &format!("SELECT name, seq FROM {s}.sqlite_sequence"), &[])? {
            out.push_str(&format!(
                "INSERT INTO sqlite_sequence(name,seq) VALUES({},{});\n",
                lit(&r[0]),
                r[1]
            ));
        }
    }
    for r in rows(
        c,
        &format!(
            "SELECT tbl_name, sql FROM {s}.sqlite_schema \
             WHERE type IN ('view', 'index', 'trigger') AND sql IS NOT NULL \
             ORDER BY CASE type WHEN 'view' THEN 0 WHEN 'index' THEN 1 ELSE 2 END, rowid"
        ),
        &[],
    )? {
        if !skipped.contains(&r[0]) {
            out.push_str(&format!("{};\n", stored(&r[1])));
        }
    }
    out.push_str("COMMIT;\n");
    Ok(out)
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "kB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn driver(file: &std::path::Path) -> Sqlite {
        let c: ConnConfig = toml::from_str(&format!(
            "id = \"lite\"\nname = \"lite\"\nkind = \"sqlite\"\ndatabase = {:?}",
            file.display().to_string()
        ))
        .unwrap();
        Sqlite::new(&c, 100)
    }

    #[tokio::test]
    async fn tree_scripts_properties() {
        let dir = std::env::temp_dir().join(format!("dbdeck-sqlite-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("test.db");
        let _ = std::fs::remove_file(&file);
        let d = driver(&file);
        let result = check(&d).await;
        d.disconnect().await;
        let _ = std::fs::remove_dir_all(&dir);
        result.unwrap();
    }

    async fn check(d: &Sqlite) -> Result<()> {
        anyhow::ensure!(d.ping().await?.starts_with("SQLite 3."));
        let r = d
            .execute(
                None,
                "PRAGMA foreign_keys = ON; \
                 CREATE TABLE author (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE); \
                 CREATE TABLE book (id INTEGER PRIMARY KEY AUTOINCREMENT, \
                   author_id INTEGER REFERENCES author(id) ON DELETE CASCADE, title TEXT NOT NULL, \
                   price REAL CHECK (price >= 0), slug TEXT GENERATED ALWAYS AS (lower(title)) VIRTUAL); \
                 CREATE INDEX book_title_idx ON book (title); \
                 CREATE VIEW book_v AS SELECT b.title, a.name FROM book b JOIN author a ON a.id = b.author_id; \
                 CREATE TRIGGER book_touch AFTER UPDATE ON book BEGIN SELECT 1; END; \
                 INSERT INTO author (name) VALUES ('a'), ('b'); \
                 INSERT INTO book (author_id, title, price) VALUES (1, 'X', 2.5), (2, 'Y', NULL); \
                 SELECT * FROM book ORDER BY id",
            )
            .await?;
        anyhow::ensure!(r.columns == ["id", "author_id", "title", "price", "slug"], "{r:?}");
        anyhow::ensure!(r.rows[1] == ["2", "2", "Y", "NULL", "y"], "{r:?}");
        anyhow::ensure!(r.message.contains("statements"), "{}", r.message);

        let roots = d.browse(&[]).await?;
        anyhow::ensure!(roots.len() == 1 && roots[0].label == "main", "{roots:?}");
        let folders = d.browse(&roots[0].path).await?;
        let counts: Vec<&str> = folders.iter().map(|f| f.detail.as_str()).collect();
        anyhow::ensure!(counts == ["2", "1"], "{folders:?}"); // sqlite_sequence hidden
        let tables = d.browse(&folders[0].path).await?;
        let book = tables.iter().find(|t| t.label == "book").expect("book");
        let sub = d.browse(&book.path).await?;
        let cols = d.browse(&sub[0].path).await?;
        anyhow::ensure!(cols.len() == 5 && cols[0].kind == NodeKind::KeyColumn, "{cols:?}");
        anyhow::ensure!(d.browse(&sub[1].path).await?.len() == 2); // pk + fk
        anyhow::ensure!(d.browse(&sub[2].path).await?.len() == 1);
        anyhow::ensure!(d.browse(&sub[3].path).await?.len() == 1);

        for folder in &folders {
            for n in d.browse(&folder.path).await? {
                for k in d.scripts(&n.path) {
                    let text = d.script(&n.path, k).await?.text;
                    anyhow::ensure!(!text.trim().is_empty(), "{k:?} {:?}", n.path);
                    if matches!(k, ScriptKind::Select | ScriptKind::Update | ScriptKind::Delete) {
                        d.execute(None, &text).await?;
                    }
                }
                anyhow::ensure!(!d.properties(&n.path).await?.is_empty());
                for child in d.browse(&n.path).await? {
                    if child.kind == NodeKind::Folder {
                        for leaf in d.browse(&child.path).await? {
                            for k in d.scripts(&leaf.path) {
                                d.script(&leaf.path, k).await?;
                            }
                        }
                    }
                }
            }
        }
        let ddl = d.script(&book.path, ScriptKind::Create).await?.text;
        anyhow::ensure!(ddl.contains("ON DELETE CASCADE") && ddl.contains("book_title_idx"), "{ddl}");
        let insert = d.script(&book.path, ScriptKind::Insert).await?.text;
        anyhow::ensure!(!insert.contains("\"slug\""), "generated column skipped: {insert}");
        anyhow::ensure!(!d.properties(&[]).await?.is_empty());
        anyhow::ensure!(!d.properties(&roots[0].path).await?.is_empty());
        let plan = d.explain(None, "SELECT * FROM book WHERE title = 'X'").await?;
        anyhow::ensure!(
            plan.rows.iter().flatten().any(|v| v.contains("book_title_idx")),
            "{plan:?}"
        );
        let words = d.completions(None).await?;
        anyhow::ensure!(
            words
                .iter()
                .any(|c| c.word == "title" && c.kind == Kind::Column && c.parent.as_deref() == Some("book"))
        );
        Ok(())
    }
}
