use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel, FromSql, Row};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use super::{Dialect, DmlColumn, Driver, dml, pick_db, with_timeout};
use crate::completion::{Candidate, Kind, Syntax};
use crate::config::{Connection, TlsMode};
use crate::model::{
    ActionSpec, Node, NodeKind, Preview, PropSection, QueryResult, ScriptKind, join_key, pairs,
    split_key,
};

type Conn = Client<Compat<TcpStream>>;

pub struct SqlServer {
    host: String,
    port: u16,
    user: String,
    password: String,
    default_db: String,
    tls: TlsMode,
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
            // On this computer `auto` keeps encrypting with the container's
            // self-signed certificate; elsewhere it verifies the certificate.
            tls: match c.tls {
                TlsMode::Auto if crate::config::is_local_host(&c.host) => TlsMode::Insecure,
                _ => c.tls_mode(),
            },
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
        match self.tls {
            TlsMode::Off => cfg.encryption(EncryptionLevel::NotSupported),
            TlsMode::Insecure => {
                cfg.encryption(EncryptionLevel::Required);
                cfg.trust_cert();
            }
            TlsMode::Verify | TlsMode::Auto => cfg.encryption(EncryptionLevel::Required),
        }
        with_timeout("SQL Server", async {
            let tcp = TcpStream::connect(cfg.get_addr())
                .await
                .context("TCP connection")?;
            tcp.set_nodelay(true)?;
            Ok(Client::connect(cfg, tcp.compat_write()).await?)
        })
        .await
    }

    /// Run a batch and return every result set. Reconnects once if the
    /// cached connection turned out to be dead.
    async fn batch(&self, sql: &str) -> Result<Vec<Vec<Row>>> {
        self.batches(&[sql]).await
    }

    /// Run several batches in order on the same connection (no other query can
    /// slip in between, so a leading `USE` applies to the rest) and return all
    /// result sets. Reconnects once if the first batch hits a dead connection.
    async fn batches(&self, sqls: &[&str]) -> Result<Vec<Vec<Row>>> {
        let mut guard = self.client.lock().await;
        let mut out = Vec::new();
        for (i, sql) in sqls.iter().enumerate() {
            for attempt in 0..2 {
                if guard.is_none() {
                    *guard = Some(self.connect().await?);
                }
                let client = guard.as_mut().expect("connected");
                let result = match client.simple_query(*sql).await {
                    Ok(stream) => stream.into_results().await,
                    Err(e) => Err(e),
                };
                match result {
                    Ok(sets) => {
                        out.extend(sets);
                        break;
                    }
                    Err(
                        e @ (tiberius::error::Error::Io { .. } | tiberius::error::Error::Tls(_)),
                    ) if attempt == 0 && i == 0 => {
                        eprintln!("dbdeck: sqlserver reconnecting after: {e}");
                        *guard = None;
                    }
                    Err(e) => {
                        // The connection may be in an undefined state after an error mid-stream.
                        if matches!(e, tiberius::error::Error::Io { .. }) {
                            *guard = None;
                        }
                        return Err(if sqls.len() > 1 {
                            anyhow::Error::from(e).context(format!(
                                "batch {} of {}",
                                i,
                                sqls.len() - 1
                            ))
                        } else {
                            e.into()
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    async fn strings(&self, sql: &str) -> Result<Vec<Vec<String>>> {
        let sets = self.batch(sql).await?;
        Ok(sets
            .into_iter()
            .flatten()
            .map(|r| row_strings(&r))
            .collect())
    }
    /// A query as a result table with the given column names (kept when there are no rows).
    async fn table(&self, sql: &str, columns: &[&str]) -> Result<QueryResult> {
        let rows = self.strings(sql).await?;
        Ok(QueryResult::table(
            columns.iter().map(|c| c.to_string()).collect(),
            rows,
            self.limit,
        ))
    }

    async fn column_info(&self, db: &str, key: &str) -> Result<Vec<ColumnInfo>> {
        let sql = format!(
            "SELECT c.name, {TYPE_EXPR}, CAST(c.is_nullable AS int), ISNULL(dc.definition, ''), ISNULL(dc.name, ''), \
               CAST(c.is_identity AS int), ISNULL(CAST(ic.seed_value AS varchar(40)), ''), \
               ISNULL(CAST(ic.increment_value AS varchar(40)), ''), ISNULL(cc.definition, ''), \
               CAST(CASE WHEN pk.column_id IS NULL THEN 0 ELSE 1 END AS int) \
             FROM sys.columns c JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
             LEFT JOIN sys.default_constraints dc ON dc.object_id = c.default_object_id \
             LEFT JOIN sys.identity_columns ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id \
             LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
             LEFT JOIN (SELECT x.object_id, x.column_id FROM sys.indexes i JOIN sys.index_columns x \
                          ON x.object_id = i.object_id AND x.index_id = i.index_id WHERE i.is_primary_key = 1) pk \
               ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
             WHERE c.object_id = {} ORDER BY c.column_id",
            obj_id(key)
        );
        Ok(self
            .strings(&in_db(db, &sql))
            .await?
            .into_iter()
            .map(|r| ColumnInfo {
                name: r[0].clone(),
                ty: r[1].clone(),
                nullable: r[2] == "1",
                default: r[3].clone(),
                default_name: r[4].clone(),
                identity: (r[5] == "1").then(|| format!("IDENTITY({},{})", r[6], r[7])),
                computed: (!r[8].is_empty()).then(|| r[8].clone()),
                pk: r[9] == "1",
            })
            .collect())
    }

    async fn column_nodes(&self, db: &str, key: &str, parent: &[String]) -> Result<Vec<Node>> {
        Ok(self
            .column_info(db, key)
            .await?
            .into_iter()
            .map(|c| {
                let kind = if c.pk {
                    NodeKind::KeyColumn
                } else {
                    NodeKind::Column
                };
                let detail = if c.nullable {
                    c.ty.clone()
                } else {
                    format!("{} not null", c.ty)
                };
                Node::new(parent, &c.name, kind, false).detail(detail)
            })
            .collect())
    }

    async fn dml_columns(&self, db: &str, key: &str) -> Result<Vec<DmlColumn>> {
        Ok(self
            .column_info(db, key)
            .await?
            .into_iter()
            .map(|c| DmlColumn {
                generated: c.identity.is_some()
                    || c.computed.is_some()
                    || c.ty == "timestamp"
                    || c.ty == "rowversion",
                name: c.name,
                ty: c.ty,
                pk: c.pk,
            })
            .collect())
    }

    /// Indexes, foreign keys, checks and defaults of a table.
    async fn table_parts(&self, db: &str, key: &str) -> Result<TableParts> {
        let id = obj_id(key);
        let indexes = self
            .strings(&in_db(
                db,
                &format!(
                    "SELECT i.name, CAST(i.is_unique AS int), i.type_desc, CAST(i.is_primary_key AS int), \
                       CAST(i.is_unique_constraint AS int), \
                       ISNULL(STRING_AGG(CASE WHEN ic.is_included_column = 0 THEN QUOTENAME(c.name) \
                         + CASE WHEN ic.is_descending_key = 1 THEN ' DESC' ELSE '' END END, ', ') \
                         WITHIN GROUP (ORDER BY ic.key_ordinal), ''), \
                       ISNULL(STRING_AGG(CASE WHEN ic.is_included_column = 1 THEN QUOTENAME(c.name) END, ', ') \
                         WITHIN GROUP (ORDER BY ic.key_ordinal), ''), \
                       ISNULL(i.filter_definition, '') \
                     FROM sys.indexes i \
                     LEFT JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                     LEFT JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                     WHERE i.object_id = {id} AND i.type > 0 \
                     GROUP BY i.index_id, i.name, i.is_unique, i.type_desc, i.is_primary_key, \
                       i.is_unique_constraint, i.filter_definition \
                     ORDER BY i.index_id"
                ),
            ))
            .await?
            .into_iter()
            .map(|r| Index {
                name: r[0].clone(),
                unique: r[1] == "1",
                type_desc: r[2].clone(),
                primary: r[3] == "1",
                constraint: r[3] == "1" || r[4] == "1",
                columns: r[5].clone(),
                include: r[6].clone(),
                filter: r[7].clone(),
            })
            .collect();
        let fks = self
            .strings(&in_db(
                db,
                &format!(
                    "SELECT fk.name, \
                       STRING_AGG(QUOTENAME(pc.name), ', ') WITHIN GROUP (ORDER BY fkc.constraint_column_id), \
                       QUOTENAME(OBJECT_SCHEMA_NAME(fk.referenced_object_id)) + '.' + QUOTENAME(OBJECT_NAME(fk.referenced_object_id)), \
                       STRING_AGG(QUOTENAME(rc.name), ', ') WITHIN GROUP (ORDER BY fkc.constraint_column_id), \
                       REPLACE(fk.delete_referential_action_desc, '_', ' '), REPLACE(fk.update_referential_action_desc, '_', ' ') \
                     FROM sys.foreign_keys fk \
                     JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
                     JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
                     JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id \
                     WHERE fk.parent_object_id = {id} \
                     GROUP BY fk.name, fk.referenced_object_id, fk.delete_referential_action_desc, fk.update_referential_action_desc \
                     ORDER BY fk.name"
                ),
            ))
            .await?
            .into_iter()
            .map(|r| {
                let mut sql = format!(
                    "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
                    bracket(&r[0]),
                    r[1],
                    r[2],
                    r[3]
                );
                if r[4] != "NO ACTION" {
                    sql.push_str(&format!(" ON DELETE {}", r[4]));
                }
                if r[5] != "NO ACTION" {
                    sql.push_str(&format!(" ON UPDATE {}", r[5]));
                }
                (r[0].clone(), sql)
            })
            .collect();
        let checks = self
            .strings(&in_db(
                db,
                &format!("SELECT name, definition FROM sys.check_constraints WHERE parent_object_id = {id} ORDER BY name"),
            ))
            .await?
            .into_iter()
            .map(|r| (r[0].clone(), format!("CONSTRAINT {} CHECK {}", bracket(&r[0]), r[1])))
            .collect();
        let defaults = self
            .strings(&in_db(
                db,
                &format!(
                    "SELECT d.name, d.definition, c.name FROM sys.default_constraints d \
                     JOIN sys.columns c ON c.object_id = d.parent_object_id AND c.column_id = d.parent_column_id \
                     WHERE d.parent_object_id = {id} ORDER BY d.name"
                ),
            ))
            .await?
            .into_iter()
            .map(|r| {
                (
                    r[0].clone(),
                    format!("CONSTRAINT {} DEFAULT {} FOR {}", bracket(&r[0]), r[1], bracket(&r[2])),
                )
            })
            .collect();
        Ok(TableParts {
            indexes,
            fks,
            checks,
            defaults,
        })
    }

    /// CREATE TABLE rebuilt from the catalog, followed by the other indexes.
    async fn table_ddl(&self, db: &str, key: &str) -> Result<String> {
        Ok(self.table_ddl_split(db, key, true).await?.0)
    }

    /// CREATE TABLE (+ indexes); with `with_fks` false the foreign keys are
    /// left out of it and returned as `ALTER TABLE ... ADD` statements.
    async fn table_ddl_split(
        &self,
        db: &str,
        key: &str,
        with_fks: bool,
    ) -> Result<(String, Vec<String>)> {
        let table = qname(key);
        let cols = self.column_info(db, key).await?;
        if cols.is_empty() {
            bail!("table {table} not found or has no columns");
        }
        let parts = self.table_parts(db, key).await?;
        let mut lines: Vec<String> = cols
            .iter()
            .map(|c| {
                if let Some(expr) = &c.computed {
                    return format!("    {} AS {expr}", bracket(&c.name));
                }
                let mut l = format!("    {} {}", bracket(&c.name), c.ty);
                if let Some(id) = &c.identity {
                    l.push_str(&format!(" {id}"));
                }
                l.push_str(if c.nullable { " NULL" } else { " NOT NULL" });
                if !c.default.is_empty() {
                    l.push_str(&format!(
                        " CONSTRAINT {} DEFAULT {}",
                        bracket(&c.default_name),
                        c.default
                    ));
                }
                l
            })
            .collect();
        lines.extend(
            parts
                .indexes
                .iter()
                .filter(|i| i.constraint)
                .map(|i| format!("    {}", i.constraint_sql())),
        );
        let fks: &[(String, String)] = if with_fks { &parts.fks } else { &[] };
        lines.extend(
            fks.iter()
                .chain(&parts.checks)
                .map(|(_, sql)| format!("    {sql}")),
        );
        let alters: Vec<String> = if with_fks {
            Vec::new()
        } else {
            parts
                .fks
                .iter()
                .map(|(_, sql)| format!("ALTER TABLE {table} ADD {sql};"))
                .collect()
        };
        let mut out = format!(
            "-- {table}: generated by DB Deck from the catalog (filegroups, partitions and permissions are not included)\n\
             CREATE TABLE {table} (\n{}\n);",
            lines.join(",\n")
        );
        for i in parts.indexes.iter().filter(|i| !i.constraint) {
            out.push_str(&format!("\n{};", i.create_sql(&table)));
        }
        Ok((out, alters))
    }

    /// INSERT statements for every row of a table. Values are formatted as
    /// T-SQL literals by the server itself, so every type round-trips.
    async fn table_inserts(&self, db: &str, key: &str) -> Result<String> {
        let table = qname(key);
        let cols: Vec<ColumnInfo> = self
            .column_info(db, key)
            .await?
            .into_iter()
            .filter(|c| {
                c.computed.is_none() && !matches!(base_type(&c.ty), "timestamp" | "rowversion")
            })
            .collect();
        if cols.is_empty() {
            return Ok(String::new());
        }
        let row_expr = cols
            .iter()
            .map(|c| literal_expr(&c.name, &c.ty))
            .collect::<Vec<_>>()
            .join(" + N', ' + ");
        let rows = self
            .strings(&in_db(db, &format!("SELECT {row_expr} FROM {table}")))
            .await?;
        if rows.is_empty() {
            return Ok(String::new());
        }
        let names = cols
            .iter()
            .map(|c| bracket(&c.name))
            .collect::<Vec<_>>()
            .join(", ");
        let identity = cols.iter().any(|c| c.identity.is_some());
        let mut out = String::new();
        if identity {
            out.push_str(&format!("SET IDENTITY_INSERT {table} ON;\n"));
        }
        // At most 1000 rows per VALUES list.
        for chunk in rows.chunks(500) {
            out.push_str(&format!("INSERT INTO {table} ({names}) VALUES\n"));
            let values: Vec<String> = chunk
                .iter()
                .map(|r| format!("({})", r.first().map(String::as_str).unwrap_or_default()))
                .collect();
            out.push_str(&values.join(",\n"));
            out.push_str(";\n");
        }
        if identity {
            out.push_str(&format!("SET IDENTITY_INSERT {table} OFF;\n"));
        }
        Ok(out)
    }

    /// EXEC / SELECT template for a procedure or function, one line per parameter.
    async fn exec_template(&self, db: &str, folder: &str, key: &str) -> Result<String> {
        let id = obj_id(key);
        let params = self
            .strings(&in_db(
                db,
                &format!(
                    "SELECT p.name, TYPE_NAME(p.user_type_id), CAST(p.is_output AS int) FROM sys.parameters p \
                     WHERE p.object_id = {id} AND p.parameter_id > 0 ORDER BY p.parameter_id"
                ),
            ))
            .await?;
        let q = qname(key);
        if folder == "@procs" {
            let args = params
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    format!(
                        "    {} = NULL{}{} -- {}",
                        r[0],
                        if r[2] == "1" { " OUTPUT" } else { "" },
                        if i + 1 < params.len() { "," } else { "" },
                        r[1]
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(format!("EXEC {q}\n{args};"));
        }
        let ty = self
            .strings(&in_db(
                db,
                &format!("SELECT type FROM sys.objects WHERE object_id = {id}"),
            ))
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next())
            .unwrap_or_default();
        let nulls = vec!["NULL"; params.len()].join(", ");
        let doc = params
            .iter()
            .map(|r| format!("{} {}", r[0], r[1]))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(match ty.trim() {
            "FN" | "FS" => format!("SELECT {q}({nulls}); -- {doc}"),
            _ => format!("SELECT * FROM {q}({nulls}); -- {doc}"),
        })
    }
}

/// Folders under a database, in the order of the counts in `browse`.
const MS_FOLDERS: [(&str, &str); 4] = [
    ("@tables", "Tables"),
    ("@views", "Views"),
    ("@procs", "Stored Procedures"),
    ("@functions", "Functions"),
];

const TABLE_FOLDERS: [(&str, &str); 4] = [
    ("@columns", "Columns"),
    ("@keys", "Keys & Constraints"),
    ("@indexes", "Indexes"),
    ("@triggers", "Triggers"),
];

/// Column type as written in DDL (`nvarchar(50)`, `decimal(10,2)`, ...). Needs aliases `c`, `ty`.
const TYPE_EXPR: &str = "CASE \
    WHEN ty.name IN ('varchar','char','varbinary','binary') THEN ty.name + '(' + CASE WHEN c.max_length = -1 THEN 'max' ELSE CAST(c.max_length AS varchar(10)) END + ')' \
    WHEN ty.name IN ('nvarchar','nchar') THEN ty.name + '(' + CASE WHEN c.max_length = -1 THEN 'max' ELSE CAST(c.max_length / 2 AS varchar(10)) END + ')' \
    WHEN ty.name IN ('decimal','numeric') THEN ty.name + '(' + CAST(c.precision AS varchar(5)) + ',' + CAST(c.scale AS varchar(5)) + ')' \
    WHEN ty.name IN ('datetime2','time','datetimeoffset') THEN ty.name + '(' + CAST(c.scale AS varchar(5)) + ')' \
    ELSE ty.name END";

const DIALECT: Dialect = Dialect {
    quote: bracket,
    top: true,
    never: "1 = 0",
};

struct ColumnInfo {
    name: String,
    ty: String,
    nullable: bool,
    default: String,
    default_name: String,
    identity: Option<String>,
    computed: Option<String>,
    pk: bool,
}

struct Index {
    name: String,
    unique: bool,
    type_desc: String,
    primary: bool,
    /// Backs a PRIMARY KEY / UNIQUE constraint.
    constraint: bool,
    columns: String,
    include: String,
    filter: String,
}

impl Index {
    fn constraint_sql(&self) -> String {
        format!(
            "CONSTRAINT {} {} {} ({})",
            bracket(&self.name),
            if self.primary {
                "PRIMARY KEY"
            } else {
                "UNIQUE"
            },
            self.type_desc,
            self.columns
        )
    }

    fn create_sql(&self, table: &str) -> String {
        let mut s = format!(
            "CREATE {}{} INDEX {} ON {table}",
            if self.unique { "UNIQUE " } else { "" },
            self.type_desc,
            bracket(&self.name)
        );
        if !self.columns.is_empty() {
            s.push_str(&format!(" ({})", self.columns));
        }
        if !self.include.is_empty() {
            s.push_str(&format!(" INCLUDE ({})", self.include));
        }
        if !self.filter.is_empty() {
            s.push_str(&format!(" WHERE {}", self.filter));
        }
        s
    }
}

struct TableParts {
    indexes: Vec<Index>,
    /// (name, `CONSTRAINT ... FOREIGN KEY ...`)
    fks: Vec<(String, String)>,
    checks: Vec<(String, String)>,
    defaults: Vec<(String, String)>,
}

impl TableParts {
    /// `CONSTRAINT ...` clause of a named PK / unique / FK / check / default constraint.
    fn constraint(&self, name: &str) -> Option<String> {
        self.indexes
            .iter()
            .find(|i| i.constraint && i.name == name)
            .map(Index::constraint_sql)
            .or_else(|| {
                self.fks
                    .iter()
                    .chain(&self.checks)
                    .chain(&self.defaults)
                    .find(|(n, _)| n == name)
                    .map(|(_, sql)| sql.clone())
            })
    }
}

/// Split a script into batches at `GO` lines, like SSMS / sqlcmd.
fn split_go(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        if line.trim().eq_ignore_ascii_case("go") {
            out.push(&text[start..pos]);
            start = pos + line.len();
        }
        pos += line.len();
    }
    out.push(&text[start..]);
    out.retain(|b| !b.trim().is_empty());
    out
}

/// Prefix a batch with `USE [db]`.
/// `nvarchar(100)` → `nvarchar`.
fn base_type(ty: &str) -> &str {
    ty.split('(').next().unwrap_or(ty).trim()
}

/// A T-SQL expression that renders column `name` of type `ty` as a literal
/// (or `NULL`), for INSERT scripts.
fn literal_expr(name: &str, ty: &str) -> String {
    let col = bracket(name);
    let quoted = |inner: String| format!("N'''' + {inner} + N''''");
    let text = format!("N'N''' + REPLACE(CONVERT(nvarchar(max), {col}), N'''', N'''''') + N''''");
    let lit = match base_type(&ty.to_ascii_lowercase()) {
        "bit" | "tinyint" | "smallint" | "int" | "bigint" | "decimal" | "numeric" | "money"
        | "smallmoney" => format!("CONVERT(nvarchar(100), {col})"),
        "float" | "real" => format!("CONVERT(nvarchar(100), {col}, 3)"),
        "date" | "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" => {
            quoted(format!("CONVERT(nvarchar(50), {col}, 126)"))
        }
        "time" => quoted(format!("CONVERT(nvarchar(50), {col})")),
        "uniqueidentifier" => quoted(format!("CONVERT(nvarchar(36), {col})")),
        "binary" | "varbinary" | "image" => {
            format!("CONVERT(nvarchar(max), CAST({col} AS varbinary(max)), 1)")
        }
        t @ ("geography" | "geometry") => format!(
            "N'{t}::STGeomFromText(N''' + {col}.STAsText() + N''', ' + CONVERT(nvarchar(20), {col}.STSrid) + N')'"
        ),
        "hierarchyid" => format!("N'hierarchyid::Parse(N''' + {col}.ToString() + N''')'"),
        _ => text,
    };
    format!("CASE WHEN {col} IS NULL THEN N'NULL' ELSE {lit} END")
}

fn in_db(db: &str, sql: &str) -> String {
    format!("USE {};\n{sql}", bracket(db))
}

/// `[schema].[name]` from a `schema␟name` key.
fn qname(key: &str) -> String {
    let (schema, name) = split_key(key);
    if schema.is_empty() {
        bracket(name)
    } else {
        format!("{}.{}", bracket(schema), bracket(name))
    }
}

/// `OBJECT_ID(N'[schema].[name]')` for a `schema␟name` key.
fn obj_id(key: &str) -> String {
    format!("OBJECT_ID({})", lit(&qname(key)))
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
    fn snippets(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "Running requests",
                "SELECT r.session_id, s.login_name, DB_NAME(r.database_id) AS [database], r.status,\n       r.wait_type, r.total_elapsed_time / 1000 AS seconds, LEFT(t.text, 200) AS query\nFROM sys.dm_exec_requests r\nJOIN sys.dm_exec_sessions s ON s.session_id = r.session_id\nCROSS APPLY sys.dm_exec_sql_text(r.sql_handle) t\nWHERE r.session_id <> @@SPID\nORDER BY r.total_elapsed_time DESC;",
            ),
            (
                "Blocking",
                "SELECT session_id, blocking_session_id, wait_type, wait_time, DB_NAME(database_id) AS [database]\nFROM sys.dm_exec_requests\nWHERE blocking_session_id <> 0;",
            ),
            (
                "Table sizes",
                "SELECT OBJECT_SCHEMA_NAME(object_id) AS [schema], OBJECT_NAME(object_id) AS [table],\n       SUM(CASE WHEN index_id IN (0, 1) THEN row_count END) AS [rows],\n       SUM(reserved_page_count) * 8 / 1024.0 AS reserved_mb\nFROM sys.dm_db_partition_stats\nWHERE OBJECTPROPERTY(object_id, 'IsUserTable') = 1\nGROUP BY object_id\nORDER BY reserved_mb DESC;",
            ),
            (
                "Missing indexes",
                "SELECT TOP (20) d.statement AS [table], d.equality_columns, d.inequality_columns,\n       d.included_columns, s.user_seeks, s.avg_user_impact\nFROM sys.dm_db_missing_index_details d\nJOIN sys.dm_db_missing_index_groups g ON g.index_handle = d.index_handle\nJOIN sys.dm_db_missing_index_group_stats s ON s.group_handle = g.index_group_handle\nORDER BY s.user_seeks * s.avg_user_impact DESC;",
            ),
            (
                "Index fragmentation",
                "SELECT OBJECT_NAME(ips.object_id) AS [table], i.name AS [index],\n       ips.avg_fragmentation_in_percent, ips.page_count\nFROM sys.dm_db_index_physical_stats(DB_ID(), NULL, NULL, NULL, 'LIMITED') ips\nJOIN sys.indexes i ON i.object_id = ips.object_id AND i.index_id = ips.index_id\nWHERE ips.page_count > 100\nORDER BY ips.avg_fragmentation_in_percent DESC;",
            ),
            (
                "Top queries by CPU",
                "SELECT TOP (20) qs.total_worker_time / qs.execution_count AS avg_cpu_us,\n       qs.execution_count, LEFT(t.text, 200) AS query\nFROM sys.dm_exec_query_stats qs\nCROSS APPLY sys.dm_exec_sql_text(qs.sql_handle) t\nORDER BY avg_cpu_us DESC;",
            ),
            ("Kill a session", "KILL 55; -- the session_id from Running requests"),
            (
                "Create table",
                "CREATE TABLE dbo.Example (\n    Id int IDENTITY(1, 1) PRIMARY KEY,\n    Name nvarchar(100) NOT NULL,\n    CreatedAt datetime2 NOT NULL DEFAULT SYSUTCDATETIME()\n);",
            ),
        ]
    }

    fn can_explain(&self) -> bool {
        true
    }

    /// `SET SHOWPLAN_TEXT ON` on a connection of its own, closed afterwards,
    /// so the setting can never stick to the shared one.
    async fn explain(&self, database: Option<&str>, text: &str) -> Result<QueryResult> {
        let db = pick_db(database, &self.default_db);
        let mut client = self.connect().await?;
        let mut rows = Vec::new();
        let mut batches = vec![format!("USE {}", bracket(db)), "SET SHOWPLAN_TEXT ON".into()];
        batches.extend(split_go(text).into_iter().map(str::to_string));
        for sql in &batches {
            let sets = client.simple_query(sql.as_str()).await?.into_results().await?;
            rows.extend(sets.into_iter().flatten().map(|r| row_strings(&r)));
        }
        Ok(QueryResult::table(vec!["StmtText".into()], rows, usize::MAX))
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "Database sizes",
                "Total size of data + log files per database (MB)",
                "SELECT DB_NAME(database_id) AS [database], \
                 CAST(SUM(CAST(size AS bigint)) * 8.0 / 1024 AS DECIMAL(12,2)) AS size_mb \
                 FROM sys.master_files GROUP BY database_id ORDER BY size_mb DESC",
            ),
            ActionSpec::query(
                "Active sessions",
                "sys.dm_exec_sessions (user processes)",
                "SELECT session_id, login_name, DB_NAME(database_id) AS [database], status, host_name, \
                 program_name, cpu_time, last_request_start_time FROM sys.dm_exec_sessions \
                 WHERE is_user_process = 1 AND session_id <> @@SPID",
            ),
            ActionSpec::query(
                "Backup history",
                "msdb.dbo.backupset, last 50",
                "SELECT TOP 50 database_name, type, backup_start_date, backup_finish_date, \
                 CAST(backup_size / 1048576.0 AS DECIMAL(12,2)) AS size_mb, physical_device_name \
                 FROM msdb.dbo.backupset b JOIN msdb.dbo.backupmediafamily m ON b.media_set_id = m.media_set_id \
                 ORDER BY backup_start_date DESC",
            ),
            ActionSpec::query(
                "Backup database",
                "BACKUP DATABASE to /var/opt/mssql/data/<name>.bak inside the container",
                "BACKUP DATABASE [{{database}}] TO DISK = N'/var/opt/mssql/data/{{database}}.bak' WITH INIT, COMPRESSION",
            )
            .toast(),
            ActionSpec::query(
                "Check integrity (DBCC CHECKDB)",
                "Empty output means no errors",
                "DBCC CHECKDB ([{{database}}]) WITH NO_INFOMSGS, ALL_ERRORMSGS",
            )
            .toast(),
            ActionSpec::query("Create database", "CREATE DATABASE", "CREATE DATABASE [{{name}}]").toast(),
            ActionSpec::query(
                "Drop database",
                "Disconnect every session, then DROP DATABASE",
                "ALTER DATABASE [{{name}}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{{name}}]",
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
        use NodeKind as K;
        let p = path;
        Ok(match path {
            [] => self
                .strings("SELECT name, LOWER(state_desc) FROM sys.databases ORDER BY name")
                .await?
                .into_iter()
                .map(|r| Node::new(p, &r[0], K::Database, true).detail(&r[1]))
                .collect(),
            [db] => {
                let counts = self
                    .strings(&in_db(
                        db,
                        "SELECT (SELECT COUNT(*) FROM sys.tables WHERE is_ms_shipped = 0), \
                           (SELECT COUNT(*) FROM sys.views WHERE is_ms_shipped = 0), \
                           (SELECT COUNT(*) FROM sys.procedures WHERE is_ms_shipped = 0), \
                           (SELECT COUNT(*) FROM sys.objects WHERE type IN ('FN','IF','TF','FS','FT') AND is_ms_shipped = 0)",
                    ))
                    .await?
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                MS_FOLDERS
                    .iter()
                    .enumerate()
                    .map(|(i, (key, label))| {
                        Node::folder(p, key, label)
                            .detail(counts.get(i).cloned().unwrap_or_default())
                    })
                    .collect()
            }
            [db, folder] => {
                let (sql, kind, expandable) = match folder.as_str() {
                    "@tables" => (
                        "SELECT s.name, t.name, ISNULL(CAST((SELECT SUM(p.rows) FROM sys.partitions p \
                           WHERE p.object_id = t.object_id AND p.index_id IN (0,1)) AS varchar(20)), '0') + ' rows' \
                         FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
                         WHERE t.is_ms_shipped = 0 ORDER BY s.name, t.name",
                        K::Table,
                        true,
                    ),
                    "@views" => (
                        "SELECT s.name, v.name, '' FROM sys.views v JOIN sys.schemas s ON s.schema_id = v.schema_id \
                         WHERE v.is_ms_shipped = 0 ORDER BY s.name, v.name",
                        K::View,
                        true,
                    ),
                    "@procs" => (
                        "SELECT s.name, o.name, CONVERT(varchar(10), o.modify_date, 120) FROM sys.procedures o \
                         JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.is_ms_shipped = 0 ORDER BY s.name, o.name",
                        K::Procedure,
                        false,
                    ),
                    "@functions" => (
                        "SELECT s.name, o.name, LOWER(REPLACE(o.type_desc, '_', ' ')) FROM sys.objects o \
                         JOIN sys.schemas s ON s.schema_id = o.schema_id \
                         WHERE o.type IN ('FN','IF','TF','FS','FT') AND o.is_ms_shipped = 0 ORDER BY s.name, o.name",
                        K::Function,
                        false,
                    ),
                    _ => return Ok(Vec::new()),
                };
                self.strings(&in_db(db, sql))
                    .await?
                    .into_iter()
                    .map(|r| {
                        Node::keyed(
                            p,
                            join_key(&r[0], &r[1]),
                            format!("{}.{}", r[0], r[1]),
                            kind,
                            expandable,
                        )
                        .detail(&r[2])
                    })
                    .collect()
            }
            [_, f, _] if f == "@tables" => TABLE_FOLDERS
                .iter()
                .map(|(key, label)| Node::folder(p, key, label))
                .collect(),
            [db, f, key] if f == "@views" => self.column_nodes(db, key, p).await?,
            [db, _, key, sub] => {
                let id = obj_id(key);
                match sub.as_str() {
                    "@columns" => self.column_nodes(db, key, p).await?,
                    "@keys" => self
                        .strings(&in_db(
                            db,
                            &format!(
                                "SELECT name, LOWER(REPLACE(type_desc, '_', ' ')) FROM sys.objects \
                                 WHERE parent_object_id = {id} AND type IN ('PK','UQ','F','C','D') \
                                 ORDER BY CASE type WHEN 'PK' THEN 0 WHEN 'UQ' THEN 1 WHEN 'F' THEN 2 ELSE 3 END, name"
                            ),
                        ))
                        .await?
                        .into_iter()
                        .map(|r| Node::new(p, &r[0], K::Constraint, false).detail(&r[1]))
                        .collect(),
                    "@indexes" => self
                        .strings(&in_db(
                            db,
                            &format!(
                                "SELECT name, LOWER(type_desc) + CASE WHEN is_primary_key = 1 THEN ' · primary' \
                                   WHEN is_unique = 1 THEN ' · unique' ELSE '' END \
                                 FROM sys.indexes WHERE object_id = {id} AND type > 0 ORDER BY is_primary_key DESC, name"
                            ),
                        ))
                        .await?
                        .into_iter()
                        .map(|r| Node::new(p, &r[0], K::Index, false).detail(&r[1]))
                        .collect(),
                    "@triggers" => self
                        .strings(&in_db(
                            db,
                            &format!(
                                "SELECT name, CASE WHEN is_disabled = 1 THEN 'disabled' ELSE '' END \
                                 FROM sys.triggers WHERE parent_id = {id} ORDER BY name"
                            ),
                        ))
                        .await?
                        .into_iter()
                        .map(|r| Node::new(p, &r[0], K::Trigger, false).detail(&r[1]))
                        .collect(),
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        })
    }

    fn preview(&self, path: &[String]) -> Option<Preview> {
        match path {
            [db, f, key, ..] if f == "@tables" || f == "@views" => Some(Preview {
                database: Some(db.clone()),
                text: format!("SELECT TOP ({}) * FROM {}", self.limit, qname(key)),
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
                "@procs" | "@functions" => vec![Create, Execute, Drop],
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
            ([name], Create) => format!("CREATE DATABASE {};", bracket(name)),
            ([name], Drop) => format!(
                "ALTER DATABASE {0} SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\nDROP DATABASE {0};",
                bracket(name)
            ),
            ([_, f, key], _) if f == "@tables" => match kind {
                Create => self.table_ddl(&db, key).await?,
                Drop => format!("DROP TABLE {};", qname(key)),
                _ => {
                    let cols = self.dml_columns(&db, key).await?;
                    dml(kind, &qname(key), &cols, self.limit, &DIALECT)
                }
            },
            ([_, f, key], _) => {
                let what = match f.as_str() {
                    "@views" => "VIEW",
                    "@procs" => "PROCEDURE",
                    _ => "FUNCTION",
                };
                match kind {
                    Create => {
                        let def = self
                            .strings(&in_db(
                                &db,
                                &format!("SELECT OBJECT_DEFINITION({})", obj_id(key)),
                            ))
                            .await?
                            .into_iter()
                            .next()
                            .and_then(|r| r.into_iter().next())
                            .filter(|d| d != "NULL")
                            .context(
                                "definition not found (is the object encrypted or dropped?)",
                            )?;
                        format!("{}\nGO", def.trim_end())
                    }
                    Drop => format!("DROP {what} {};", qname(key)),
                    Select => {
                        let cols = self.dml_columns(&db, key).await?;
                        dml(Select, &qname(key), &cols, self.limit, &DIALECT)
                    }
                    _ => self.exec_template(&db, f, key).await?,
                }
            }
            ([_, _, key, sub, name], _) => {
                let table = qname(key);
                match (sub.as_str(), kind) {
                    ("@keys", Create) => {
                        let parts = self.table_parts(&db, key).await?;
                        parts
                            .constraint(name)
                            .map(|c| format!("ALTER TABLE {table}\n    ADD {c};"))
                            .context("constraint not found")?
                    }
                    ("@keys", _) => {
                        format!("ALTER TABLE {table} DROP CONSTRAINT {};", bracket(name))
                    }
                    ("@indexes", Create) => {
                        let parts = self.table_parts(&db, key).await?;
                        let idx = parts
                            .indexes
                            .iter()
                            .find(|i| &i.name == name)
                            .context("index not found")?;
                        if idx.constraint {
                            format!("ALTER TABLE {table}\n    ADD {};", idx.constraint_sql())
                        } else {
                            format!("{};", idx.create_sql(&table))
                        }
                    }
                    ("@indexes", _) => {
                        let parts = self.table_parts(&db, key).await?;
                        match parts.indexes.iter().find(|i| &i.name == name) {
                            Some(i) if i.constraint => {
                                format!("ALTER TABLE {table} DROP CONSTRAINT {};", bracket(name))
                            }
                            _ => format!("DROP INDEX {} ON {table};", bracket(name)),
                        }
                    }
                    ("@triggers", Create) => {
                        let def = self
                            .strings(&in_db(
                                &db,
                                &format!(
                                    "SELECT OBJECT_DEFINITION(object_id) FROM sys.triggers \
                                     WHERE parent_id = {} AND name = {}",
                                    obj_id(key),
                                    lit(name)
                                ),
                            ))
                            .await?
                            .into_iter()
                            .next()
                            .and_then(|r| r.into_iter().next())
                            .context("trigger not found")?;
                        format!("{}\nGO", def.trim_end())
                    }
                    ("@triggers", _) => {
                        let (schema, _) = split_key(key);
                        format!("DROP TRIGGER {}.{};", bracket(schema), bracket(name))
                    }
                    _ => bail!("no script available for this object"),
                }
            }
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
                        "SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(64)), \
                           CAST(SERVERPROPERTY('Edition') AS nvarchar(128)), \
                           CAST(SERVERPROPERTY('ProductLevel') AS nvarchar(64)), \
                           CAST(SERVERPROPERTY('Collation') AS nvarchar(128)), \
                           CONVERT(varchar(19), i.sqlserver_start_time, 120), i.cpu_count, \
                           CAST(i.physical_memory_kb / 1024 AS bigint), \
                           (SELECT COUNT(*) FROM sys.dm_exec_sessions WHERE is_user_process = 1) \
                         FROM sys.dm_os_sys_info i",
                    )
                    .await?
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let dbs = self
                    .table(
                        "SELECT d.name, LOWER(d.state_desc), LOWER(d.recovery_model_desc), d.compatibility_level, \
                           CAST(SUM(CAST(f.size AS bigint)) * 8 / 1024 AS bigint) \
                         FROM sys.databases d LEFT JOIN sys.master_files f ON f.database_id = d.database_id \
                         GROUP BY d.name, d.state_desc, d.recovery_model_desc, d.compatibility_level ORDER BY d.name",
                        &["database", "state", "recovery", "compat", "size_mb"],
                    )
                    .await?;
                vec![
                    PropSection::rows(
                        "Server",
                        pairs(
                            &[
                                "Version",
                                "Edition",
                                "Level",
                                "Collation",
                                "Started",
                                "CPU",
                                "Memory (MB)",
                                "User sessions",
                            ],
                            &r,
                        ),
                    ),
                    PropSection::table("Database", dbs),
                ]
            }
            [db] => {
                let r = self
                    .strings(&format!(
                        "SELECT d.name, LOWER(d.state_desc), LOWER(d.recovery_model_desc), d.compatibility_level, \
                           d.collation_name, CONVERT(varchar(19), d.create_date, 120), SUSER_SNAME(d.owner_sid), \
                           (SELECT CAST(SUM(CAST(size AS bigint)) * 8 / 1024 AS bigint) FROM sys.master_files f \
                              WHERE f.database_id = d.database_id), \
                           (SELECT COUNT(*) FROM sys.dm_exec_sessions s WHERE s.database_id = d.database_id) \
                         FROM sys.databases d WHERE d.name = {}",
                        lit(db)
                    ))
                    .await?
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let largest = self
                    .table(
                        &in_db(
                            db,
                            "SELECT TOP 25 s.name, t.name, SUM(CASE WHEN p.index_id IN (0,1) THEN p.rows ELSE 0 END), \
                               CAST(SUM(a.total_pages) * 8 AS bigint) \
                             FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
                             JOIN sys.partitions p ON p.object_id = t.object_id \
                             JOIN sys.allocation_units a ON a.container_id = p.partition_id \
                             GROUP BY s.name, t.name ORDER BY SUM(a.total_pages) DESC",
                        ),
                        &["schema", "table", "rows", "total_kb"],
                    )
                    .await?;
                vec![
                    PropSection::rows(
                        "General",
                        pairs(
                            &[
                                "Name",
                                "State",
                                "Recovery model",
                                "Compatibility level",
                                "Collation",
                                "Created",
                                "Owner",
                                "Size (MB)",
                                "Sessions",
                            ],
                            &r,
                        ),
                    ),
                    PropSection::table("Largest tables", largest),
                ]
            }
            [db, f, key] if f == "@tables" || f == "@views" => {
                let id = obj_id(key);
                let r = self
                    .strings(&in_db(
                        db,
                        &format!(
                            "SELECT o.name, SCHEMA_NAME(o.schema_id), LOWER(REPLACE(o.type_desc, '_', ' ')), \
                               CONVERT(varchar(19), o.create_date, 120), CONVERT(varchar(19), o.modify_date, 120), \
                               ISNULL((SELECT SUM(p.rows) FROM sys.partitions p WHERE p.object_id = o.object_id \
                                 AND p.index_id IN (0,1)), 0), \
                               ISNULL((SELECT CAST(SUM(a.total_pages) * 8 AS bigint) FROM sys.partitions p \
                                 JOIN sys.allocation_units a ON a.container_id = p.partition_id \
                                 WHERE p.object_id = o.object_id), 0), \
                               ISNULL((SELECT CAST(SUM(a.used_pages) * 8 AS bigint) FROM sys.partitions p \
                                 JOIN sys.allocation_units a ON a.container_id = p.partition_id \
                                 WHERE p.object_id = o.object_id AND p.index_id IN (0,1)), 0) \
                             FROM sys.objects o WHERE o.object_id = {id}"
                        ),
                    ))
                    .await?
                    .into_iter()
                    .next()
                    .context("object not found (was it dropped?)")?;
                let mut out = vec![PropSection::rows(
                    "General",
                    pairs(
                        &[
                            "Name",
                            "Schema",
                            "Type",
                            "Created",
                            "Modified",
                            "Rows",
                            "Total (KB)",
                            "Data (KB)",
                        ],
                        &r,
                    ),
                )];
                let cols = self.column_info(db, key).await?;
                out.push(PropSection::table(
                    "Columns",
                    QueryResult::table(
                        [
                            "#",
                            "column",
                            "type",
                            "null",
                            "default",
                            "identity / computed",
                        ]
                        .map(String::from)
                        .to_vec(),
                        cols.iter()
                            .enumerate()
                            .map(|(i, c)| {
                                vec![
                                    (i + 1).to_string(),
                                    c.name.clone(),
                                    c.ty.clone(),
                                    if c.nullable { "" } else { "NOT NULL" }.into(),
                                    c.default.clone(),
                                    c.identity
                                        .clone()
                                        .or_else(|| c.computed.clone())
                                        .unwrap_or_default(),
                                ]
                            })
                            .collect(),
                        self.limit,
                    ),
                ));
                if f == "@tables" {
                    let parts = self.table_parts(db, key).await?;
                    let table = qname(key);
                    out.push(PropSection::table(
                        "Index",
                        QueryResult::table(
                            vec!["name".into(), "definition".into()],
                            parts
                                .indexes
                                .iter()
                                .map(|i| {
                                    let def = if i.constraint {
                                        i.constraint_sql()
                                    } else {
                                        i.create_sql(&table)
                                    };
                                    vec![i.name.clone(), def]
                                })
                                .collect(),
                            self.limit,
                        ),
                    ));
                    out.push(PropSection::table(
                        "Foreign key & check",
                        QueryResult::table(
                            vec!["name".into(), "definition".into()],
                            parts
                                .fks
                                .iter()
                                .chain(&parts.checks)
                                .cloned()
                                .map(|(n, d)| vec![n, d])
                                .collect(),
                            self.limit,
                        ),
                    ));
                    out.push(PropSection::table(
                        "Referenced by",
                        self.table(
                            &in_db(
                                db,
                                &format!(
                                    "SELECT OBJECT_SCHEMA_NAME(parent_object_id) + '.' + OBJECT_NAME(parent_object_id), name \
                                     FROM sys.foreign_keys WHERE referenced_object_id = {id} ORDER BY 1"
                                ),
                            ),
                            &["table", "foreign_key"],
                        )
                        .await?,
                    ));
                }
                out
            }
            _ => bail!("no properties for this object"),
        })
    }

    fn syntax(&self) -> Syntax {
        Syntax::TSql
    }

    async fn completions(&self, database: Option<&str>) -> Result<Vec<Candidate>> {
        let db = pick_db(database, &self.default_db);
        let rels = self
            .strings(&in_db(
                db,
                "SELECT s.name, o.name, RTRIM(o.type), ISNULL(c.name, ''), \
                   ISNULL(TYPE_NAME(c.user_type_id), '') \
                 FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 LEFT JOIN sys.columns c ON c.object_id = o.object_id \
                 WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
                 ORDER BY s.name, o.name, c.column_id",
            ))
            .await?;
        let routines = self
            .strings(&in_db(
                db,
                "SELECT s.name, o.name FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE o.type IN ('P', 'FN', 'IF', 'TF') AND o.is_ms_shipped = 0",
            ))
            .await?;
        let dbs = self.strings("SELECT name FROM sys.databases").await?;
        let mut out = Vec::new();
        let mut schemas = std::collections::BTreeSet::new();
        let mut last: Option<(String, String)> = None;
        for r in rels {
            let [schema, name, kind, col, ty] = <[String; 5]>::try_from(r).unwrap_or_default();
            if last.as_ref() != Some(&(schema.clone(), name.clone())) {
                let k = if kind == "V" { Kind::View } else { Kind::Table };
                out.push(Candidate::new(&name, k).parent(&schema).detail(&schema));
                schemas.insert(schema.clone());
                last = Some((schema, name.clone()));
            }
            if !col.is_empty() {
                out.push(Candidate::new(col, Kind::Column).parent(&name).detail(ty));
            }
        }
        for r in routines {
            let [schema, name] = <[String; 2]>::try_from(r).unwrap_or_default();
            out.push(
                Candidate::new(name, Kind::Function)
                    .parent(&schema)
                    .detail(&schema),
            );
            schemas.insert(schema);
        }
        out.extend(schemas.into_iter().map(|s| Candidate::new(s, Kind::Schema)));
        out.extend(
            dbs.into_iter()
                .filter_map(|r| r.into_iter().next())
                .map(|d| Candidate::new(d, Kind::Database)),
        );
        Ok(out)
    }

    async fn script_database(&self, db: &str) -> Result<String> {
        let tables = self
            .strings(&in_db(
                db,
                "SELECT s.name, t.name FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 WHERE t.is_ms_shipped = 0 ORDER BY s.name, t.name",
            ))
            .await?;
        let schemas = self
            .strings(&in_db(
                db,
                "SELECT name FROM sys.schemas WHERE schema_id BETWEEN 5 AND 16383 ORDER BY name",
            ))
            .await?;
        let modules = self
            .strings(&in_db(
                db,
                "SELECT s.name + '.' + o.name, ISNULL(m.definition, '') FROM sys.objects o \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 JOIN sys.sql_modules m ON m.object_id = o.object_id \
                 WHERE o.is_ms_shipped = 0 AND o.type IN ('V', 'P', 'FN', 'IF', 'TF', 'TR') \
                 ORDER BY CASE o.type WHEN 'TR' THEN 1 ELSE 0 END, o.object_id",
            ))
            .await?;
        let mut out = format!(
            "-- Database [{db}]: schema and data, generated by DB Deck on {}.\n\
             -- Run it in an empty database (batches are separated by GO).\n\
             SET NOCOUNT ON;\nGO\n\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M")
        );
        for r in &schemas {
            let s = r.first().map(String::as_str).unwrap_or_default();
            out.push_str(&format!("CREATE SCHEMA {};\nGO\n", bracket(s)));
        }
        let keys: Vec<String> = tables
            .iter()
            .filter_map(|r| Some(join_key(r.first()?, r.get(1)?)))
            .collect();
        let mut fks = Vec::new();
        for key in &keys {
            let (ddl, alters) = self.table_ddl_split(db, key, false).await?;
            out.push_str(&format!("\n{ddl}\nGO\n"));
            fks.extend(alters);
        }
        for key in &keys {
            let inserts = self.table_inserts(db, key).await?;
            if !inserts.is_empty() {
                out.push_str(&format!("\n{inserts}GO\n"));
            }
        }
        if !fks.is_empty() {
            out.push_str(&format!("\n{}\nGO\n", fks.join("\n")));
        }
        for r in &modules {
            let (name, def) = (&r[0], r.get(1).map(String::as_str).unwrap_or_default());
            if def.is_empty() {
                out.push_str(&format!(
                    "\n-- {name}: definition not available (encrypted?)\n"
                ));
            } else {
                out.push_str(&format!("\n{}\nGO\n", def.trim()));
            }
        }
        Ok(out)
    }

    async fn execute(&self, database: Option<&str>, text: &str) -> Result<QueryResult> {
        let db = pick_db(database, &self.default_db);
        // `USE` in its own batch: CREATE VIEW/PROCEDURE/... must start a batch.
        let use_db = format!("USE {}", bracket(db));
        let mut list = vec![use_db.as_str()];
        list.extend(split_go(text));
        let sets = self.batches(&list).await?;
        let Some(rows) = sets.into_iter().rev().find(|s| !s.is_empty()) else {
            return Ok(QueryResult::message("OK — no rows returned"));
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

    #[test]
    fn go_splits_batches() {
        let s = "CREATE VIEW v AS SELECT 1\nGO\n  go  \nSELECT 2\nGOTO x\ngo";
        assert_eq!(
            split_go(s),
            ["CREATE VIEW v AS SELECT 1\n", "SELECT 2\nGOTO x\n"]
        );
        assert_eq!(split_go("SELECT 1"), ["SELECT 1"]);
    }

    #[tokio::test]
    #[ignore = "needs the sqlserver pod running"]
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

    /// Builds a throwaway database `dbdeck_test`, checks tree / scripts / properties
    /// against it, and drops it again.
    #[tokio::test]
    #[ignore = "needs the sqlserver pod running"]
    async fn live_tree_scripts_properties() {
        let (cfg, _) = crate::config::load().unwrap();
        let c = cfg
            .connections
            .iter()
            .find(|c| c.kind == "sqlserver")
            .unwrap();
        let d = SqlServer::new(c, 100);
        let drop = "USE master; IF DB_ID('dbdeck_test') IS NOT NULL BEGIN \
                    ALTER DATABASE dbdeck_test SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
                    DROP DATABASE dbdeck_test; END";
        d.batch(drop).await.unwrap();
        d.batch("CREATE DATABASE dbdeck_test").await.unwrap();
        let result = check_tree(&d).await;
        d.batch(drop).await.unwrap();
        result.unwrap();
    }

    async fn check_tree(d: &SqlServer) -> Result<()> {
        use anyhow::ensure;
        let db = "dbdeck_test".to_string();
        for sql in [
            "CREATE TABLE dbo.author (id int IDENTITY(1,1) CONSTRAINT pk_author PRIMARY KEY, \
               name nvarchar(100) NOT NULL CONSTRAINT uq_author_name UNIQUE, \
               created_at datetime2(3) NOT NULL CONSTRAINT df_author_created DEFAULT SYSUTCDATETIME())",
            "CREATE TABLE dbo.book (id bigint IDENTITY(1,1) NOT NULL, author_id int NULL, \
               title nvarchar(200) NOT NULL, price decimal(10,2) NULL, \
               title_len AS LEN(title), \
               CONSTRAINT pk_book PRIMARY KEY CLUSTERED (id), \
               CONSTRAINT fk_book_author FOREIGN KEY (author_id) REFERENCES dbo.author (id) ON DELETE CASCADE, \
               CONSTRAINT ck_book_price CHECK (price >= 0))",
            "CREATE NONCLUSTERED INDEX ix_book_title ON dbo.book (title DESC) INCLUDE (price) WHERE price IS NOT NULL",
            "CREATE VIEW dbo.book_v AS SELECT b.title, a.name FROM dbo.book b JOIN dbo.author a ON a.id = b.author_id",
            "CREATE PROCEDURE dbo.add_book @title nvarchar(200), @id bigint OUTPUT AS \
               BEGIN INSERT dbo.book (title) VALUES (@title); SET @id = SCOPE_IDENTITY(); END",
            "CREATE FUNCTION dbo.plus(@a int, @b int) RETURNS int AS BEGIN RETURN @a + @b; END",
            "CREATE TRIGGER dbo.book_touch ON dbo.book AFTER UPDATE AS BEGIN SET NOCOUNT ON; END",
        ] {
            d.execute(Some(&db), sql).await?;
        }
        ensure!(!d.properties(&[]).await?.is_empty());
        ensure!(!d.properties(std::slice::from_ref(&db)).await?.is_empty());
        let words = d.completions(Some(&db)).await?;
        let has = |w: &str, k: Kind, p: Option<&str>| {
            words
                .iter()
                .any(|c| c.word == w && c.kind == k && c.parent.as_deref() == p)
        };
        ensure!(has("book", Kind::Table, Some("dbo")) && has("book_v", Kind::View, Some("dbo")));
        ensure!(has("title_len", Kind::Column, Some("book")));
        ensure!(has("add_book", Kind::Function, Some("dbo")) && has(&db, Kind::Database, None));
        let folders = d.browse(std::slice::from_ref(&db)).await?;
        let counts: Vec<&str> = folders.iter().map(|f| f.detail.as_str()).collect();
        ensure!(counts == ["2", "1", "1", "1"], "{folders:?}");
        let tables = d.browse(&folders[0].path).await?;
        let book = tables
            .iter()
            .find(|t| t.label == "dbo.book")
            .context("dbo.book")?;
        let sub = d.browse(&book.path).await?;
        let cols = d.browse(&sub[0].path).await?;
        ensure!(
            cols.len() == 5 && cols[0].kind == NodeKind::KeyColumn,
            "{cols:?}"
        );
        ensure!(d.browse(&sub[1].path).await?.len() == 3); // pk, fk, check
        ensure!(d.browse(&sub[2].path).await?.len() == 2);
        ensure!(d.browse(&sub[3].path).await?.len() == 1);

        for folder in &folders {
            for n in d.browse(&folder.path).await? {
                for k in d.scripts(&n.path) {
                    let text = d.script(&n.path, k).await?.text;
                    ensure!(!text.trim().is_empty(), "{k:?} {:?}", n.path);
                    if k == ScriptKind::Select {
                        d.execute(Some(&db), &text).await?;
                    }
                }
                if folder.path[1] == "@tables" {
                    for f in d.browse(&n.path).await? {
                        for leaf in d.browse(&f.path).await? {
                            for k in d.scripts(&leaf.path) {
                                d.script(&leaf.path, k).await?;
                            }
                        }
                    }
                }
            }
        }
        let ddl = d.script(&book.path, ScriptKind::Create).await?.text;
        for part in [
            "IDENTITY(1,1)",
            "AS (len([title]))",
            "ON DELETE CASCADE",
            "INCLUDE ([price])",
            "decimal(10,2)",
        ] {
            ensure!(ddl.contains(part), "{part} missing in:\n{ddl}");
        }
        // The DDL recreates the table in another schema.
        d.execute(Some(&db), "CREATE SCHEMA copy").await?;
        let copy = ddl.replace("[dbo].[book]", "[copy].[book]");
        d.execute(Some(&db), &copy)
            .await
            .with_context(|| copy.clone())?;
        // Scripted views / procedures (ending in GO) run as they are, after a DROP.
        for f in [&folders[1], &folders[2], &folders[3]] {
            let o = d.browse(&f.path).await?.remove(0);
            let create = d.script(&o.path, ScriptKind::Create).await?.text;
            let drop = d.script(&o.path, ScriptKind::Drop).await?.text;
            d.execute(Some(&db), &format!("{drop}\nGO\n{create}"))
                .await?;
        }
        let insert = d.script(&book.path, ScriptKind::Insert).await?.text;
        ensure!(
            !insert.contains("[id]") && !insert.contains("[title_len]"),
            "{insert}"
        );
        for k in [ScriptKind::Update, ScriptKind::Delete] {
            d.execute(Some(&db), &d.script(&book.path, k).await?.text)
                .await?;
        }
        let proc = d.browse(&folders[2].path).await?;
        let exec = d.script(&proc[0].path, ScriptKind::Execute).await?.text;
        ensure!(exec.contains("@id = NULL OUTPUT"), "{exec}");
        let func = d.browse(&folders[3].path).await?;
        let call = d.script(&func[0].path, ScriptKind::Execute).await?.text;
        ensure!(
            call.starts_with("SELECT [dbo].[plus](NULL, NULL)"),
            "{call}"
        );
        let props = d.properties(&book.path).await?;
        ensure!(props.iter().any(|s| s.title == "Columns"));
        let view = d.browse(&folders[1].path).await?;
        ensure!(d.browse(&view[0].path).await?.len() == 2);
        Ok(())
    }
}
