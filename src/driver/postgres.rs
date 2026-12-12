use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio_postgres::config::SslMode;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

use super::{Dialect, DmlColumn, Driver, dml, pick_db, with_timeout};
use crate::completion::{Candidate, Kind, Syntax};
use crate::config::{Connection, TlsMode};
use crate::model::{
    ActionSpec, Node, NodeKind, Preview, PropSection, QueryResult, ScriptKind, pairs,
};

pub struct Postgres {
    host: String,
    port: u16,
    user: String,
    password: String,
    default_db: String,
    tls: TlsMode,
    limit: usize,
    /// One client per database (Postgres connections are bound to a database).
    clients: Mutex<HashMap<String, Arc<Client>>>,
}

/// Drive a connection until it closes.
async fn watch<S, T>(connection: tokio_postgres::Connection<S, T>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    T: tokio_postgres::tls::TlsStream + Unpin,
{
    if let Err(e) = connection.await {
        eprintln!("dbdeck: postgres connection closed: {e}");
    }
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
            tls: c.tls_mode(),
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
        let tls = self.tls;
        let client = with_timeout("PostgreSQL", async {
            let context = || format!("connecting to database '{db}'");
            if tls == TlsMode::Off {
                let (client, connection) = cfg.connect(NoTls).await.with_context(context)?;
                tokio::spawn(watch(connection));
                return Ok(client);
            }
            // Require TLS: the password never crosses the network in clear.
            cfg.ssl_mode(SslMode::Require);
            let make = tokio_postgres_rustls::MakeRustlsConnect::new(
                (*crate::tls::client_config(tls)?).clone(),
            );
            let (client, connection) = cfg.connect(make).await.with_context(context)?;
            tokio::spawn(watch(connection));
            Ok(client)
        })
        .await?;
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
                    .map(|i| match r.try_get::<_, Option<String>>(i) {
                        Ok(v) => v.unwrap_or_default(),
                        Err(_) => "<?>".into(),
                    })
                    .collect()
            })
            .collect())
    }
    /// First column of the first row.
    async fn one(&self, db: &str, sql: &str, params: &[&str]) -> Result<String> {
        self.strings(db, sql, params)
            .await?
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next())
            .context("object not found (was it dropped?)")
    }

    /// A query as a result table (every column must be text).
    async fn table(&self, db: &str, sql: &str, params: &[&str]) -> Result<QueryResult> {
        let client = self.client(db).await?;
        let stmt = client.prepare(sql).await?;
        let columns = stmt
            .columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect();
        let rows = self.strings(db, sql, params).await?;
        Ok(QueryResult::table(columns, rows, self.limit))
    }

    /// Columns of a relation: (name, type, not null, default, identity, generated, in primary key).
    async fn columns(&self, db: &str, schema: &str, rel: &str) -> Result<Vec<Column>> {
        let rows = self
            .strings(
                db,
                &format!(
                    "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull::text, \
                       coalesce(pg_get_expr(d.adbin, d.adrelid), ''), a.attidentity::text, a.attgenerated::text, \
                       EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = a.attrelid AND i.indisprimary \
                               AND a.attnum = ANY(i.indkey))::text \
                     FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                     WHERE a.attrelid = {REL} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
                ),
                &[schema, rel],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| Column {
                name: r[0].clone(),
                ty: r[1].clone(),
                not_null: r[2] == "true",
                default: r[3].clone(),
                identity: r[4].clone(),
                generated: r[5].clone(),
                pk: r[6] == "true",
            })
            .collect())
    }

    async fn column_nodes(
        &self,
        db: &str,
        schema: &str,
        rel: &str,
        parent: &[String],
    ) -> Result<Vec<Node>> {
        Ok(self
            .columns(db, schema, rel)
            .await?
            .into_iter()
            .map(|c| {
                let kind = if c.pk {
                    NodeKind::KeyColumn
                } else {
                    NodeKind::Column
                };
                let detail = if c.not_null {
                    format!("{} not null", c.ty)
                } else {
                    c.ty.clone()
                };
                Node::new(parent, &c.name, kind, false).detail(detail)
            })
            .collect())
    }

    /// CREATE TABLE rebuilt from the catalog, followed by extra indexes and triggers.
    async fn table_ddl(&self, db: &str, schema: &str, table: &str) -> Result<String> {
        let q = format!("{}.{}", ident(schema), ident(table));
        let cols = self.columns(db, schema, table).await?;
        if cols.is_empty() {
            bail!("table {q} not found or has no columns");
        }
        let mut lines: Vec<String> = cols
            .iter()
            .map(|c| {
                let mut l = format!("    {} {}", ident(&c.name), c.ty);
                match (c.identity.as_str(), c.generated.as_str()) {
                    ("a", _) => l.push_str(" GENERATED ALWAYS AS IDENTITY"),
                    ("d", _) => l.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
                    (_, "s") => l.push_str(&format!(" GENERATED ALWAYS AS ({}) STORED", c.default)),
                    _ if !c.default.is_empty() => l.push_str(&format!(" DEFAULT {}", c.default)),
                    _ => {}
                }
                if c.not_null {
                    l.push_str(" NOT NULL");
                }
                l
            })
            .collect();
        let params = [schema, table];
        for r in self
            .strings(
                db,
                &format!(
                    "SELECT conname::text, pg_get_constraintdef(oid, true) FROM pg_constraint \
                     WHERE conrelid = {REL} AND contype IN ('p','u','f','c','x') \
                     ORDER BY array_position(ARRAY['p','u','f','c','x']::\"char\"[], contype), 1"
                ),
                &params,
            )
            .await?
        {
            lines.push(format!("    CONSTRAINT {} {}", ident(&r[0]), r[1]));
        }
        let mut out = format!(
            "-- {q}: generated by DB Deck from the catalog (partitions, storage and grants are not included)\n\
             CREATE TABLE {q} (\n{}\n);\n",
            lines.join(",\n")
        );
        for r in self
            .strings(
                db,
                &format!(
                    "SELECT pg_get_indexdef(x.indexrelid) FROM pg_index x \
                     WHERE x.indrelid = {REL} \
                       AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = x.indexrelid) \
                     ORDER BY 1"
                ),
                &params,
            )
            .await?
        {
            out.push_str(&format!("\n{};", r[0]));
        }
        for r in self
            .strings(
                db,
                &format!(
                    "SELECT pg_get_triggerdef(oid) FROM pg_trigger \
                     WHERE tgrelid = {REL} AND NOT tgisinternal ORDER BY tgname"
                ),
                &params,
            )
            .await?
        {
            out.push_str(&format!("\n{};", r[0]));
        }
        let comment = self
            .one(
                db,
                &format!("SELECT coalesce(obj_description({REL}, 'pg_class'), '')"),
                &params,
            )
            .await?;
        if !comment.is_empty() {
            out.push_str(&format!(
                "\nCOMMENT ON TABLE {q} IS '{}';",
                comment.replace('\'', "''")
            ));
        }
        Ok(out)
    }
}

/// `$1.$2` (schema, relation) as a regclass expression.
const REL: &str = "(quote_ident($1) || '.' || quote_ident($2))::regclass";

/// Folders under a schema, in the order of the count columns in `browse`.
const PG_FOLDERS: [(&str, &str); 5] = [
    ("@tables", "Tables"),
    ("@views", "Views"),
    ("@matviews", "Materialized Views"),
    ("@functions", "Functions"),
    ("@sequences", "Sequences"),
];

const TABLE_FOLDERS: [(&str, &str); 4] = [
    ("@columns", "Columns"),
    ("@constraints", "Keys & Constraints"),
    ("@indexes", "Indexes"),
    ("@triggers", "Triggers"),
];

struct Column {
    name: String,
    ty: String,
    not_null: bool,
    default: String,
    identity: String,
    generated: String,
    pk: bool,
}

const DIALECT: Dialect = Dialect {
    quote: ident,
    top: false,
    never: "false",
};

fn dml_columns(cols: Vec<Column>) -> Vec<DmlColumn> {
    cols.into_iter()
        .map(|c| DmlColumn {
            generated: c.identity == "a" || c.generated == "s",
            name: c.name,
            ty: c.ty,
            pk: c.pk,
        })
        .collect()
}

fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

#[async_trait]
impl Driver for Postgres {
    fn snippets(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "Running queries",
                "SELECT pid, usename, datname, state, now() - query_start AS duration,\n       wait_event_type, wait_event, left(query, 200) AS query\nFROM pg_stat_activity\nWHERE state <> 'idle' AND pid <> pg_backend_pid()\nORDER BY duration DESC NULLS LAST;",
            ),
            (
                "Blocked queries",
                "SELECT blocked.pid, blocked.usename, blocking.pid AS blocking_pid,\n       left(blocked.query, 120) AS blocked_query, left(blocking.query, 120) AS blocking_query\nFROM pg_stat_activity blocked\nJOIN pg_stat_activity blocking ON blocking.pid = ANY (pg_blocking_pids(blocked.pid));",
            ),
            (
                "Table sizes",
                "SELECT schemaname, relname, n_live_tup AS rows,\n       pg_size_pretty(pg_total_relation_size(relid)) AS total_size\nFROM pg_stat_user_tables\nORDER BY pg_total_relation_size(relid) DESC\nLIMIT 25;",
            ),
            (
                "Unused indexes",
                "SELECT schemaname, relname, indexrelname, idx_scan,\n       pg_size_pretty(pg_relation_size(indexrelid)) AS size\nFROM pg_stat_user_indexes\nWHERE idx_scan = 0\nORDER BY pg_relation_size(indexrelid) DESC;",
            ),
            (
                "Cache hit ratio",
                "SELECT datname,\n       round(blks_hit * 100.0 / nullif(blks_hit + blks_read, 0), 2) AS cache_hit_pct\nFROM pg_stat_database\nWHERE datname IS NOT NULL;",
            ),
            ("Cancel a query", "SELECT pg_cancel_backend(12345); -- the pid from Running queries"),
            (
                "Create table",
                "CREATE TABLE public.example (\n    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,\n    name text NOT NULL,\n    created_at timestamptz NOT NULL DEFAULT now()\n);",
            ),
            (
                "Upsert",
                "INSERT INTO public.example (id, name)\nVALUES (1, 'a')\nON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name;",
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
                "Size of every database on the server",
                "SELECT datname AS database, pg_size_pretty(pg_database_size(datname)) AS size \
                 FROM pg_database WHERE NOT datistemplate ORDER BY pg_database_size(datname) DESC",
            ),
            ActionSpec::query(
                "Active connections",
                "pg_stat_activity without this DB Deck session",
                "SELECT pid, usename, datname, client_addr, state, query_start, left(query, 120) AS query \
                 FROM pg_stat_activity WHERE pid <> pg_backend_pid() AND datname IS NOT NULL ORDER BY query_start",
            ),
            ActionSpec::query(
                "VACUUM ANALYZE",
                "Clean up and refresh statistics of the selected database",
                "VACUUM ANALYZE",
            )
            .toast(),
            ActionSpec::query(
                "Tables needing VACUUM",
                "Tables with the most dead tuples",
                "SELECT schemaname, relname, n_live_tup, n_dead_tup, last_autovacuum \
                 FROM pg_stat_user_tables ORDER BY n_dead_tup DESC LIMIT 50",
            ),
            ActionSpec::query(
                "Create database",
                "CREATE DATABASE",
                "CREATE DATABASE \"{{name}}\"",
            )
            .toast(),
            ActionSpec::query(
                "Terminate idle connections",
                "pg_terminate_backend for every idle session",
                "SELECT pid, pg_terminate_backend(pid) AS terminated FROM pg_stat_activity \
                 WHERE state = 'idle' AND pid <> pg_backend_pid()",
            )
            .danger(),
            ActionSpec::query(
                "Drop database",
                "DROP DATABASE (cannot be undone)",
                "DROP DATABASE \"{{name}}\"",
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
        use NodeKind as K;
        let p = path;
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
                .map(|r| Node::new(p, &r[0], K::Database, true).detail(&r[1]))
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
                .map(|r| Node::new(p, &r[0], K::Schema, true))
                .collect(),
            [db, schema] => {
                let counts = self
                    .strings(
                        db,
                        "SELECT \
                           count(*) FILTER (WHERE c.relkind IN ('r','p','f'))::text, \
                           count(*) FILTER (WHERE c.relkind = 'v')::text, \
                           count(*) FILTER (WHERE c.relkind = 'm')::text, \
                           (SELECT count(*) FROM pg_proc f JOIN pg_namespace fn ON fn.oid = f.pronamespace \
                              WHERE fn.nspname = $1 AND f.prokind IN ('f','p'))::text, \
                           count(*) FILTER (WHERE c.relkind = 'S')::text \
                         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND NOT c.relispartition",
                        &[schema],
                    )
                    .await?;
                let counts = counts.into_iter().next().unwrap_or_default();
                PG_FOLDERS
                    .iter()
                    .enumerate()
                    .map(|(i, (key, label))| {
                        Node::folder(p, key, label).detail(counts.get(i).cloned().unwrap_or_default())
                    })
                    .collect()
            }
            [db, schema, folder] => {
                let (sql, kind, expandable) = match folder.as_str() {
                    "@tables" => (
                        "SELECT c.relname::text, c.relname::text, \
                           concat_ws(' · ', CASE c.relkind WHEN 'p' THEN 'partition' WHEN 'f' THEN 'foreign' END, \
                             CASE WHEN c.reltuples >= 0 THEN '~' || c.reltuples::bigint || ' rows' END) \
                         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND c.relkind IN ('r','p','f') AND NOT c.relispartition ORDER BY 1",
                        K::Table,
                        true,
                    ),
                    "@views" => (
                        "SELECT c.relname::text, c.relname::text, '' FROM pg_class c \
                         JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND c.relkind = 'v' ORDER BY 1",
                        K::View,
                        true,
                    ),
                    "@matviews" => (
                        "SELECT c.relname::text, c.relname::text, \
                           CASE WHEN c.reltuples >= 0 THEN '~' || c.reltuples::bigint || ' rows' ELSE '' END \
                         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND c.relkind = 'm' ORDER BY 1",
                        K::MatView,
                        true,
                    ),
                    "@functions" => (
                        "SELECT f.oid::text, f.proname || '(' || pg_get_function_identity_arguments(f.oid) || ')', \
                           CASE f.prokind WHEN 'p' THEN 'procedure' ELSE pg_get_function_result(f.oid) END \
                         FROM pg_proc f JOIN pg_namespace n ON n.oid = f.pronamespace \
                         WHERE n.nspname = $1 AND f.prokind IN ('f','p') ORDER BY 2",
                        K::Function,
                        false,
                    ),
                    "@sequences" => (
                        "SELECT sequencename::text, sequencename::text, \
                           data_type::text || coalesce(' · last ' || last_value, '') \
                         FROM pg_sequences WHERE schemaname = $1 ORDER BY 1",
                        K::Sequence,
                        false,
                    ),
                    _ => return Ok(Vec::new()),
                };
                // Views expand straight into their columns, tables into folders.
                self.strings(db, sql, &[schema])
                    .await?
                    .into_iter()
                    .map(|r| Node::keyed(p, &r[0], &r[1], kind, expandable).detail(&r[2]))
                    .collect()
            }
            [_, _, f, _] if f == "@tables" => TABLE_FOLDERS
                .iter()
                .map(|(key, label)| Node::folder(p, key, label))
                .collect(),
            [db, schema, f, rel] if f == "@views" || f == "@matviews" => {
                self.column_nodes(db, schema, rel, p).await?
            }
            [db, schema, _, table, sub] => {
                let rel = [schema.as_str(), table.as_str()];
                match sub.as_str() {
                    "@columns" => self.column_nodes(db, schema, table, p).await?,
                    "@constraints" => self
                        .strings(
                            db,
                            &format!(
                                "SELECT conname::text, CASE contype WHEN 'p' THEN 'primary key' \
                                   WHEN 'f' THEN 'foreign key' WHEN 'u' THEN 'unique' WHEN 'c' THEN 'check' \
                                   WHEN 'x' THEN 'exclude' ELSE contype::text END \
                                 FROM pg_constraint WHERE conrelid = {REL} AND contype <> 'n' \
                                 ORDER BY contype <> 'p', 1"
                            ),
                            &rel,
                        )
                        .await?
                        .into_iter()
                        .map(|r| Node::new(p, &r[0], K::Constraint, false).detail(&r[1]))
                        .collect(),
                    "@indexes" => self
                        .strings(
                            db,
                            &format!(
                                "SELECT i.relname::text, concat_ws(' · ', \
                                   CASE WHEN x.indisprimary THEN 'primary' WHEN x.indisunique THEN 'unique' END, \
                                   substring(pg_get_indexdef(i.oid) from 'USING (.*)$')) \
                                 FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
                                 WHERE x.indrelid = {REL} ORDER BY NOT x.indisprimary, 1"
                            ),
                            &rel,
                        )
                        .await?
                        .into_iter()
                        .map(|r| Node::new(p, &r[0], K::Index, false).detail(&r[1]))
                        .collect(),
                    "@triggers" => self
                        .strings(
                            db,
                            &format!(
                                "SELECT tgname::text, CASE WHEN tgenabled = 'D' THEN 'disabled' ELSE '' END \
                                 FROM pg_trigger WHERE tgrelid = {REL} AND NOT tgisinternal ORDER BY 1"
                            ),
                            &rel,
                        )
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
            [db, schema, f, rel, ..]
                if matches!(f.as_str(), "@tables" | "@views" | "@matviews") =>
            {
                Some(Preview {
                    database: Some(db.clone()),
                    text: format!(
                        "SELECT * FROM {}.{} LIMIT {}",
                        ident(schema),
                        ident(rel),
                        self.limit
                    ),
                })
            }
            _ => None,
        }
    }

    fn scripts(&self, path: &[String]) -> Vec<ScriptKind> {
        use ScriptKind::*;
        match path {
            [_] | [_, _] => vec![Create, Drop],
            [_, _, f, _] => match f.as_str() {
                "@tables" => vec![Create, Select, Insert, Update, Delete, Drop],
                "@views" | "@matviews" => vec![Create, Select, Drop],
                "@functions" => vec![Create, Execute, Drop],
                "@sequences" => vec![Create, Drop],
                _ => Vec::new(),
            },
            [_, _, _, _, sub, _] if sub != "@columns" => vec![Create, Drop],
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
            ([name], Create) => format!("CREATE DATABASE {};", ident(name)),
            ([name], Drop) => format!("DROP DATABASE {};", ident(name)),
            ([_, s], Create) => format!("CREATE SCHEMA {};", ident(s)),
            ([_, s], Drop) => format!("DROP SCHEMA {} RESTRICT;", ident(s)),
            ([_, s, f, t], _) if f == "@tables" => {
                let q = format!("{}.{}", ident(s), ident(t));
                match kind {
                    Create => self.table_ddl(&db, s, t).await?,
                    Drop => format!("DROP TABLE {q};"),
                    _ => {
                        let cols = dml_columns(self.columns(&db, s, t).await?);
                        dml(kind, &q, &cols, self.limit, &DIALECT)
                    }
                }
            }
            ([_, s, f, v], _) if f == "@views" || f == "@matviews" => {
                let q = format!("{}.{}", ident(s), ident(v));
                let mat = f == "@matviews";
                match kind {
                    Create => {
                        let def = self
                            .one(&db, &format!("SELECT pg_get_viewdef({REL}, true)"), &[s, v])
                            .await?;
                        if mat {
                            format!("CREATE MATERIALIZED VIEW {q} AS\n{def}")
                        } else {
                            format!("CREATE OR REPLACE VIEW {q} AS\n{def}")
                        }
                    }
                    Drop if mat => format!("DROP MATERIALIZED VIEW {q};"),
                    Drop => format!("DROP VIEW {q};"),
                    _ => {
                        let cols = dml_columns(self.columns(&db, s, v).await?);
                        dml(Select, &q, &cols, self.limit, &DIALECT)
                    }
                }
            }
            ([_, _, f, oid], _) if f == "@functions" => {
                let r = self
                    .strings(
                        &db,
                        "SELECT pg_get_functiondef(oid), oid::regprocedure::text, prokind::text, \
                           pg_get_function_arguments(oid), \
                           quote_ident(pronamespace::regnamespace::text) || '.' || quote_ident(proname) \
                         FROM pg_proc WHERE oid = $1::text::oid",
                        &[oid],
                    )
                    .await?;
                let Some(r) = r.into_iter().next() else {
                    bail!("function not found (was it dropped?)")
                };
                let proc = r[2] == "p";
                match kind {
                    Create => format!("{};", r[0].trim_end()),
                    Drop if proc => format!("DROP PROCEDURE {};", r[1]),
                    Drop => format!("DROP FUNCTION {};", r[1]),
                    _ if proc => format!("CALL {}(/* {} */);", r[4], r[3]),
                    _ => format!("SELECT * FROM {}(/* {} */);", r[4], r[3]),
                }
            }
            ([_, s, f, name], _) if f == "@sequences" => {
                let q = format!("{}.{}", ident(s), ident(name));
                match kind {
                    Create => {
                        let r = self
                            .strings(
                                &db,
                                "SELECT data_type::text, start_value::text, min_value::text, max_value::text, \
                                   increment_by::text, cache_size::text, cycle::text \
                                 FROM pg_sequences WHERE schemaname = $1 AND sequencename = $2",
                                &[s, name],
                            )
                            .await?;
                        let Some(r) = r.into_iter().next() else {
                            bail!("sequence not found")
                        };
                        format!(
                            "CREATE SEQUENCE {q}\n    AS {}\n    INCREMENT BY {}\n    MINVALUE {}\n    MAXVALUE {}\n    START WITH {}\n    CACHE {}{};",
                            r[0],
                            r[4],
                            r[2],
                            r[3],
                            r[1],
                            r[5],
                            if r[6] == "true" { "\n    CYCLE" } else { "" }
                        )
                    }
                    _ => format!("DROP SEQUENCE {q};"),
                }
            }
            ([_, s, _, t, sub, name], _) => {
                let table = format!("{}.{}", ident(s), ident(t));
                let rel = [s.as_str(), t.as_str(), name.as_str()];
                match (sub.as_str(), kind) {
                    ("@constraints", Create) => {
                        let def = self
                            .one(
                                &db,
                                &format!(
                                    "SELECT pg_get_constraintdef(oid, true) FROM pg_constraint \
                                     WHERE conrelid = {REL} AND conname = $3"
                                ),
                                &rel,
                            )
                            .await?;
                        format!(
                            "ALTER TABLE {table}\n    ADD CONSTRAINT {} {def};",
                            ident(name)
                        )
                    }
                    ("@constraints", _) => {
                        format!("ALTER TABLE {table} DROP CONSTRAINT {};", ident(name))
                    }
                    ("@indexes", Create) => {
                        let def = self
                            .one(
                                &db,
                                &format!(
                                    "SELECT pg_get_indexdef(x.indexrelid) FROM pg_index x \
                                     JOIN pg_class i ON i.oid = x.indexrelid \
                                     WHERE x.indrelid = {REL} AND i.relname = $3"
                                ),
                                &rel,
                            )
                            .await?;
                        format!("{def};")
                    }
                    ("@indexes", _) => format!("DROP INDEX {}.{};", ident(s), ident(name)),
                    ("@triggers", Create) => {
                        let def = self
                            .one(
                                &db,
                                &format!(
                                    "SELECT pg_get_triggerdef(oid) FROM pg_trigger \
                                     WHERE tgrelid = {REL} AND tgname = $3"
                                ),
                                &rel,
                            )
                            .await?;
                        format!("{def};")
                    }
                    ("@triggers", _) => format!("DROP TRIGGER {} ON {table};", ident(name)),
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
                        &self.default_db,
                        "SELECT version(), current_setting('server_version'), \
                           date_trunc('second', now() - pg_postmaster_start_time())::text, \
                           current_setting('max_connections'), \
                           (SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend')::text, \
                           current_setting('shared_buffers'), current_setting('TimeZone'), \
                           (SELECT count(*) FROM pg_database WHERE NOT datistemplate)::text",
                        &[],
                    )
                    .await?;
                let r = r.into_iter().next().unwrap_or_default();
                let sizes = self
                    .table(
                        &self.default_db,
                        "SELECT datname::text AS database, pg_get_userbyid(datdba)::text AS owner, \
                           pg_size_pretty(pg_database_size(datname)) AS size, \
                           pg_encoding_to_char(encoding)::text AS encoding \
                         FROM pg_database WHERE NOT datistemplate ORDER BY pg_database_size(datname) DESC",
                        &[],
                    )
                    .await?;
                vec![
                    PropSection::rows(
                        "Server",
                        pairs(
                            &[
                                "Version",
                                "server_version",
                                "Uptime",
                                "max_connections",
                                "Client connections",
                                "shared_buffers",
                                "TimeZone",
                                "Databases",
                            ],
                            &r,
                        ),
                    ),
                    PropSection::table("Database", sizes),
                ]
            }
            [db] => {
                let r = self
                    .strings(
                        db,
                        "SELECT datname::text, pg_get_userbyid(datdba)::text, pg_encoding_to_char(encoding)::text, \
                           datcollate::text, datctype::text, pg_size_pretty(pg_database_size(datname)), \
                           (SELECT count(*) FROM pg_stat_activity a WHERE a.datname = d.datname)::text, \
                           datconnlimit::text \
                         FROM pg_database d WHERE datname = current_database()",
                        &[],
                    )
                    .await?;
                let r = r.into_iter().next().unwrap_or_default();
                let largest = self
                    .table(
                        db,
                        "SELECT n.nspname::text AS schema, c.relname::text AS \"table\", \
                           pg_size_pretty(pg_total_relation_size(c.oid)) AS total, \
                           c.reltuples::bigint::text AS estimated_rows \
                         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE c.relkind IN ('r','m','p') AND n.nspname NOT IN ('pg_catalog','information_schema') \
                         ORDER BY pg_total_relation_size(c.oid) DESC LIMIT 25",
                        &[],
                    )
                    .await?;
                vec![
                    PropSection::rows(
                        "General",
                        pairs(
                            &[
                                "Name",
                                "Owner",
                                "Encoding",
                                "Collation",
                                "Ctype",
                                "Size",
                                "Active connections",
                                "Connection limit",
                            ],
                            &r,
                        ),
                    ),
                    PropSection::table("Largest tables", largest),
                ]
            }
            [db, schema] => {
                let r = self
                    .strings(
                        db,
                        "SELECT nspname::text, pg_get_userbyid(nspowner)::text, \
                           coalesce(obj_description(oid, 'pg_namespace'), ''), \
                           (SELECT pg_size_pretty(coalesce(sum(pg_total_relation_size(c.oid)), 0)) FROM pg_class c \
                              WHERE c.relnamespace = n.oid AND c.relkind IN ('r','m','p')) \
                         FROM pg_namespace n WHERE nspname = $1",
                        &[schema],
                    )
                    .await?;
                let r = r.into_iter().next().unwrap_or_default();
                vec![PropSection::rows(
                    "General",
                    pairs(&["Name", "Owner", "Comment", "Table size"], &r),
                )]
            }
            [db, schema, f, rel] if matches!(f.as_str(), "@tables" | "@views" | "@matviews") => {
                let params = [schema.as_str(), rel.as_str()];
                let r = self
                    .strings(
                        db,
                        &format!(
                            "SELECT c.relname::text, \
                               CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' WHEN 'f' THEN 'foreign table' \
                                 WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' ELSE c.relkind::text END, \
                               pg_get_userbyid(c.relowner)::text, \
                               CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint::text ELSE 'not analyzed yet' END, \
                               pg_size_pretty(pg_total_relation_size(c.oid)), pg_size_pretty(pg_relation_size(c.oid)), \
                               pg_size_pretty(pg_indexes_size(c.oid)), coalesce(obj_description(c.oid, 'pg_class'), ''), \
                               coalesce(s.n_live_tup::text, ''), coalesce(s.n_dead_tup::text, ''), \
                               coalesce(greatest(s.last_vacuum, s.last_autovacuum)::text, '-'), \
                               coalesce(greatest(s.last_analyze, s.last_autoanalyze)::text, '-'), \
                               coalesce(s.seq_scan::text, ''), coalesce(s.idx_scan::text, '') \
                             FROM pg_class c LEFT JOIN pg_stat_all_tables s ON s.relid = c.oid \
                             WHERE c.oid = {REL}"
                        ),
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
                            "Owner",
                            "Estimated rows",
                            "Total size",
                            "Table size",
                            "Index size",
                            "Komentar",
                            "Live tuple",
                            "Dead tuple",
                            "Last VACUUM",
                            "Last ANALYZE",
                            "Seq scan",
                            "Index scan",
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
                        db,
                        &format!(
                            "SELECT a.attnum::text AS \"#\", a.attname::text AS \"column\", \
                               format_type(a.atttypid, a.atttypmod) AS type, \
                               CASE WHEN a.attnotnull THEN 'NOT NULL' ELSE '' END AS \"null\", \
                               coalesce(pg_get_expr(d.adbin, d.adrelid), '') AS \"default\", \
                               coalesce(col_description(a.attrelid, a.attnum), '') AS comment \
                             FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                             WHERE a.attrelid = {REL} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
                        ),
                        &params,
                    )
                    .await?,
                ));
                if f != "@views" {
                    out.push(PropSection::table(
                        "Index",
                        self.table(
                            db,
                            &format!(
                                "SELECT i.relname::text AS name, pg_get_indexdef(i.oid) AS definition, \
                                   pg_size_pretty(pg_relation_size(i.oid)) AS size \
                                 FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
                                 WHERE x.indrelid = {REL} ORDER BY 1"
                            ),
                            &params,
                        )
                        .await?,
                    ));
                }
                if f == "@tables" {
                    out.push(PropSection::table(
                        "Constraint",
                        self.table(
                            db,
                            &format!(
                                "SELECT conname::text AS name, contype::text AS type, \
                                   pg_get_constraintdef(oid, true) AS definition \
                                 FROM pg_constraint WHERE conrelid = {REL} AND contype <> 'n' \
                                 ORDER BY contype <> 'p', 1"
                            ),
                            &params,
                        )
                        .await?,
                    ));
                    out.push(PropSection::table(
                        "Referenced by",
                        self.table(
                            db,
                            &format!(
                                "SELECT conrelid::regclass::text AS \"table\", conname::text AS foreign_key, \
                                   pg_get_constraintdef(oid, true) AS definition \
                                 FROM pg_constraint WHERE confrelid = {REL} AND contype = 'f' ORDER BY 1"
                            ),
                            &params,
                        )
                        .await?,
                    ));
                }
                if f != "@tables" {
                    let def = self
                        .one(db, &format!("SELECT pg_get_viewdef({REL}, true)"), &params)
                        .await?;
                    out.push(PropSection::rows("Definition", vec![("SQL".into(), def)]));
                }
                out
            }
            _ => bail!("no properties for this object"),
        })
    }

    fn syntax(&self) -> Syntax {
        Syntax::Postgres
    }

    async fn completions(&self, database: Option<&str>) -> Result<Vec<Candidate>> {
        let db = pick_db(database, &self.default_db).to_string();
        let user_schema = "n.nspname NOT IN ('pg_catalog', 'information_schema') \
                           AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp%'";
        let rels = self
            .strings(
                &db,
                &format!(
                    "SELECT n.nspname::text, c.relname::text, c.relkind::text, \
                       coalesce(a.attname::text, ''), coalesce(format_type(a.atttypid, a.atttypmod), '') \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                     WHERE c.relkind IN ('r','p','v','m','f') AND {user_schema} \
                     ORDER BY 1, 2, a.attnum LIMIT 50000"
                ),
                &[],
            )
            .await?;
        let funcs = self
            .strings(
                &db,
                &format!(
                    "SELECT DISTINCT n.nspname::text, p.proname::text FROM pg_proc p \
                     JOIN pg_namespace n ON n.oid = p.pronamespace WHERE {user_schema} LIMIT 5000"
                ),
                &[],
            )
            .await?;
        let mut out = Vec::new();
        let mut schemas = std::collections::BTreeSet::new();
        let mut last: Option<(String, String)> = None;
        for r in rels {
            let [schema, rel, kind, col, ty] = <[String; 5]>::try_from(r).unwrap_or_default();
            if last.as_ref() != Some(&(schema.clone(), rel.clone())) {
                let k = if matches!(kind.as_str(), "v" | "m") {
                    Kind::View
                } else {
                    Kind::Table
                };
                out.push(Candidate::new(&rel, k).parent(&schema).detail(&schema));
                schemas.insert(schema.clone());
                last = Some((schema, rel.clone()));
            }
            if !col.is_empty() {
                out.push(Candidate::new(col, Kind::Column).parent(&rel).detail(ty));
            }
        }
        for r in funcs {
            let [schema, name] = <[String; 2]>::try_from(r).unwrap_or_default();
            out.push(
                Candidate::new(name, Kind::Function)
                    .parent(&schema)
                    .detail(&schema),
            );
            schemas.insert(schema);
        }
        out.extend(schemas.into_iter().map(|s| Candidate::new(s, Kind::Schema)));
        Ok(out)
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
                format!("OK — {last_count} rows affected")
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
    #[ignore = "needs the postgres pod running"]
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

    /// Builds a throwaway database `dbdeck_test`, checks tree / scripts / properties
    /// against it, and drops it again.
    #[tokio::test]
    #[ignore = "needs the postgres pod running"]
    async fn live_tree_scripts_properties() {
        let c = conn().unwrap();
        let admin = Postgres::new(&c, 100);
        let db = "dbdeck_test";
        admin
            .execute(None, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"))
            .await
            .unwrap();
        admin
            .execute(None, &format!("CREATE DATABASE {db}"))
            .await
            .unwrap();
        let d = Postgres::new(&c, 100);
        let result = check_tree(&d, db).await;
        d.disconnect().await;
        admin
            .execute(None, &format!("DROP DATABASE {db} WITH (FORCE)"))
            .await
            .unwrap();
        result.unwrap();
    }

    async fn check_tree(d: &Postgres, db: &str) -> Result<()> {
        let db_s = db.to_string();
        d.execute(
            Some(db),
            "CREATE TABLE author (id serial PRIMARY KEY, name text NOT NULL UNIQUE, \
               created_at timestamptz DEFAULT now()); \
             CREATE TABLE book (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
               author_id int REFERENCES author(id) ON DELETE CASCADE, title varchar(200) NOT NULL, \
               price numeric(10,2) CHECK (price >= 0), pages int); \
             CREATE INDEX book_title_idx ON book (lower(title)); \
             CREATE VIEW book_v AS SELECT b.title, a.name FROM book b JOIN author a ON a.id = b.author_id; \
             CREATE MATERIALIZED VIEW book_mv AS SELECT count(*) AS n FROM book; \
             CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END$$; \
             CREATE FUNCTION add(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'; \
             CREATE TRIGGER book_touch BEFORE UPDATE ON book FOR EACH ROW EXECUTE FUNCTION touch(); \
             CREATE SEQUENCE seq1; COMMENT ON TABLE book IS 'buku';",
        )
        .await?;
        anyhow::ensure!(!d.properties(&[]).await?.is_empty());
        anyhow::ensure!(!d.properties(std::slice::from_ref(&db_s)).await?.is_empty());
        let words = d.completions(Some(db)).await?;
        let has = |w: &str, k: Kind, p: &str| {
            words
                .iter()
                .any(|c| c.word == w && c.kind == k && c.parent.as_deref() == Some(p))
        };
        anyhow::ensure!(has("book", Kind::Table, "public") && has("book_mv", Kind::View, "public"));
        anyhow::ensure!(has("title", Kind::Column, "book") && has("add", Kind::Function, "public"));
        let public = Node::new(
            std::slice::from_ref(&db_s),
            "public",
            NodeKind::Schema,
            true,
        );
        let folders = d.browse(&public.path).await?;
        let counts: Vec<&str> = folders.iter().map(|f| f.detail.as_str()).collect();
        anyhow::ensure!(counts == ["2", "1", "1", "2", "3"], "{folders:?}"); // serial + identity sequences
        let tables = d.browse(&folders[0].path).await?;
        let book = tables.iter().find(|t| t.label == "book").expect("book");
        let sub = d.browse(&book.path).await?;
        let cols = d.browse(&sub[0].path).await?;
        anyhow::ensure!(cols[0].kind == NodeKind::KeyColumn);
        anyhow::ensure!(cols.len() == 5);
        anyhow::ensure!(d.browse(&sub[1].path).await?.len() == 3); // pk, fk, check
        anyhow::ensure!(d.browse(&sub[2].path).await?.len() == 2);
        anyhow::ensure!(d.browse(&sub[3].path).await?.len() == 1);

        // Every script of every node is generated; the DDL recreates the table elsewhere.
        for folder in &folders {
            for n in d.browse(&folder.path).await? {
                for k in d.scripts(&n.path) {
                    let text = d.script(&n.path, k).await?.text;
                    anyhow::ensure!(!text.trim().is_empty(), "{k:?} {:?}", n.path);
                    if k == ScriptKind::Select {
                        d.execute(Some(db), &text).await?;
                    }
                }
                if n.expandable {
                    for child in d.browse(&n.path).await? {
                        for k in d.scripts(&child.path) {
                            d.script(&child.path, k).await?;
                        }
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
        }
        let ddl = d.script(&book.path, ScriptKind::Create).await?.text;
        anyhow::ensure!(ddl.contains("GENERATED ALWAYS AS IDENTITY"), "{ddl}");
        anyhow::ensure!(ddl.contains("ON DELETE CASCADE"), "{ddl}");
        anyhow::ensure!(ddl.contains("book_title_idx"), "{ddl}");
        anyhow::ensure!(ddl.contains("COMMENT ON TABLE"), "{ddl}");
        let copy = ddl
            .replace("\"public\".\"book\"", "copy.book")
            .replace("public.book", "copy.book");
        d.execute(Some(db), &format!("CREATE SCHEMA copy; {copy}"))
            .await?;
        let insert = d.script(&book.path, ScriptKind::Insert).await?.text;
        anyhow::ensure!(!insert.contains("\"id\""), "identity skipped: {insert}");
        for k in [ScriptKind::Update, ScriptKind::Delete] {
            let r = d
                .execute(Some(db), &d.script(&book.path, k).await?.text)
                .await?;
            anyhow::ensure!(r.message.contains("0 rows"), "{}", r.message);
        }
        let props = d.properties(&book.path).await?;
        anyhow::ensure!(props.iter().any(|s| s.title == "Referenced by"));
        let view = Node::keyed(&folders[1].path, "book_v", "book_v", NodeKind::View, true);
        anyhow::ensure!(d.browse(&view.path).await?.len() == 2);
        anyhow::ensure!(
            d.properties(&view.path)
                .await?
                .iter()
                .any(|s| s.title == "Definition")
        );
        Ok(())
    }
}
