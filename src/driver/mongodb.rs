use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mongodb::Client;
use mongodb::bson::{Bson, Document};
use mongodb::options::{ClientOptions, Credential, ServerAddress, Tls, TlsOptions};
use tokio::sync::Mutex;

use super::{Driver, pick_db, with_timeout};
use crate::completion::{Candidate, Kind, Syntax};
use crate::config::{Connection, TlsMode};
use crate::model::{ActionSpec, Node, NodeKind, Preview, PropSection, QueryResult, ScriptKind};

pub struct Mongo {
    host: String,
    port: u16,
    user: Option<String>,
    password: Option<String>,
    auth_source: String,
    default_db: String,
    tls: TlsMode,
    limit: usize,
    client: Mutex<Option<Client>>,
}

impl Mongo {
    pub fn new(c: &Connection, limit: usize) -> Self {
        Self {
            host: c.host.clone(),
            port: if c.port == 0 { 27017 } else { c.port },
            user: c.user.clone().filter(|u| !u.is_empty()),
            password: c.password.clone(),
            auth_source: c
                .option_str("auth_source")
                .unwrap_or_else(|| "admin".into()),
            default_db: c
                .database
                .clone()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "admin".into()),
            tls: c.tls_mode(),
            limit,
            client: Mutex::new(None),
        }
    }

    async fn client(&self) -> Result<Client> {
        let mut guard = self.client.lock().await;
        if let Some(c) = guard.as_ref() {
            return Ok(c.clone());
        }
        let mut opts = ClientOptions::default();
        opts.hosts = vec![ServerAddress::Tcp {
            host: self.host.clone(),
            port: Some(self.port),
        }];
        opts.app_name = Some("dbdeck".into());
        opts.direct_connection = Some(true);
        opts.server_selection_timeout = Some(Duration::from_secs(5));
        opts.connect_timeout = Some(Duration::from_secs(5));
        opts.tls = Some(match self.tls {
            TlsMode::Off | TlsMode::Auto => Tls::Disabled,
            m => Tls::Enabled(
                TlsOptions::builder()
                    .allow_invalid_certificates(m == TlsMode::Insecure)
                    .build(),
            ),
        });
        if let Some(user) = &self.user {
            let mut cred = Credential::default();
            cred.username = Some(user.clone());
            cred.password = self.password.clone();
            cred.source = Some(self.auth_source.clone());
            opts.credential = Some(cred);
        }
        let client = Client::with_options(opts)?;
        *guard = Some(client.clone());
        Ok(client)
    }

    async fn indexes(&self, db: &str, coll: &str) -> Result<Vec<Document>> {
        let reply = self
            .command(db, mongodb::bson::doc! { "listIndexes": coll })
            .await?;
        Ok(reply
            .get_document("cursor")
            .ok()
            .and_then(|c| c.get_array("firstBatch").ok())
            .map(|b| b.iter().filter_map(|d| d.as_document().cloned()).collect())
            .unwrap_or_default())
    }

    async fn command(&self, db: &str, cmd: Document) -> Result<Document> {
        let client = self.client().await?;
        let db = client.database(db);
        with_timeout("MongoDB", async { Ok(db.run_command(cmd).await?) }).await
    }
}

/// Human-friendly text for a BSON value (strings unquoted, the rest as relaxed extended JSON).
fn show(v: &Bson) -> String {
    match v {
        Bson::String(s) => s.clone(),
        Bson::ObjectId(o) => o.to_hex(),
        Bson::Null => "null".into(),
        other => other.clone().into_relaxed_extjson().to_string(),
    }
}

/// Documents → table whose columns are the union of top-level keys.
fn docs_table(docs: &[Document], limit: usize) -> QueryResult {
    let mut columns: Vec<String> = Vec::new();
    for d in docs.iter().take(limit) {
        for k in d.keys() {
            if !columns.iter().any(|c| c == k) && columns.len() < 40 {
                columns.push(k.clone());
            }
        }
    }
    let rows = docs
        .iter()
        .map(|d| {
            columns
                .iter()
                .map(|c| d.get(c).map(show).unwrap_or_default())
                .collect()
        })
        .collect();
    QueryResult::table(columns, rows, limit)
}

/// Turn a command reply into a table: cursor batches and arrays of documents become
/// rows, anything else is shown as key/value pairs.
fn reply_table(reply: &Document, limit: usize) -> QueryResult {
    if let Ok(cursor) = reply.get_document("cursor")
        && let Ok(batch) = cursor.get_array("firstBatch")
    {
        let docs: Vec<Document> = batch
            .iter()
            .filter_map(|b| b.as_document().cloned())
            .collect();
        let mut r = docs_table(&docs, limit);
        if cursor.get_i64("id").unwrap_or(0) != 0 {
            r.message
                .push_str(" (first batch; add \"batchSize\" for more)");
        }
        return r;
    }
    for (_, v) in reply {
        if let Bson::Array(items) = v
            && !items.is_empty()
            && items.iter().all(|i| matches!(i, Bson::Document(_)))
        {
            let docs: Vec<Document> = items
                .iter()
                .filter_map(|b| b.as_document().cloned())
                .collect();
            return docs_table(&docs, limit);
        }
    }
    let pairs = reply.iter().map(|(k, v)| (k.clone(), show(v))).collect();
    QueryResult::key_values(pairs, limit)
}

fn parse_command(text: &str) -> Result<Document> {
    let json: serde_json::Value = serde_json::from_str(text.trim())
        .context("a MongoDB command must be JSON, e.g. {\"find\": \"users\", \"filter\": {}}")?;
    match Bson::try_from(json)? {
        Bson::Document(d) => Ok(d),
        _ => bail!("the command must be a JSON object {{ ... }}"),
    }
}

#[async_trait]
impl Driver for Mongo {
    fn snippets(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "Find",
                "{\"find\": \"collection\", \"filter\": {}, \"sort\": {\"_id\": -1}, \"limit\": 50}",
            ),
            ("Count", "{\"count\": \"collection\", \"query\": {}}"),
            (
                "Group and count",
                "{\"aggregate\": \"collection\", \"pipeline\": [\n  {\"$group\": {\"_id\": \"$field\", \"n\": {\"$sum\": 1}}},\n  {\"$sort\": {\"n\": -1}}\n], \"cursor\": {}}",
            ),
            ("Distinct values", "{\"distinct\": \"collection\", \"key\": \"field\"}"),
            (
                "Insert",
                "{\"insert\": \"collection\", \"documents\": [{\"name\": \"example\"}]}",
            ),
            (
                "Update",
                "{\"update\": \"collection\", \"updates\": [\n  {\"q\": {\"name\": \"example\"}, \"u\": {\"$set\": {\"field\": \"value\"}}}\n]}",
            ),
            (
                "Create index",
                "{\"createIndexes\": \"collection\", \"indexes\": [{\"key\": {\"field\": 1}, \"name\": \"field_1\"}]}",
            ),
            ("Database stats", "{\"dbStats\": 1, \"scale\": 1048576}"),
            ("Current operations (admin)", "{\"currentOp\": 1, \"active\": true}"),
            ("Server status", "{\"serverStatus\": 1}"),
        ]
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "Database statistics",
                "dbStats on the selected database",
                r#"{"dbStats": 1, "scale": 1024}"#,
            ),
            ActionSpec::query(
                "List databases",
                "listDatabases with sizes",
                r#"{"listDatabases": 1}"#,
            )
            .in_database("admin"),
            ActionSpec::query(
                "Running operations",
                "currentOp",
                r#"{"currentOp": 1, "active": true}"#,
            )
            .in_database("admin"),
            ActionSpec::query(
                "Collection statistics",
                "collStats via $collStats",
                r#"{"aggregate": "{{collection}}", "pipeline": [{"$collStats": {"storageStats": {"scale": 1024}}}], "cursor": {}}"#,
            ),
            ActionSpec::query(
                "Create collection",
                "create",
                r#"{"create": "{{collection}}"}"#,
            )
            .toast(),
            ActionSpec::query(
                "Compact collection",
                "compact (briefly blocks the collection)",
                r#"{"compact": "{{collection}}"}"#,
            )
            .toast(),
            ActionSpec::query("Drop collection", "drop", r#"{"drop": "{{collection}}"}"#)
                .danger()
                .toast(),
            ActionSpec::query(
                "Drop database",
                "dropDatabase on the database selected above",
                r#"{"dropDatabase": 1}"#,
            )
            .danger()
            .toast(),
        ]
    }

    async fn ping(&self) -> Result<String> {
        let info = self
            .command("admin", mongodb::bson::doc! { "buildInfo": 1 })
            .await?;
        Ok(format!(
            "MongoDB {}",
            info.get_str("version").unwrap_or("?")
        ))
    }

    async fn browse(&self, path: &[String]) -> Result<Vec<Node>> {
        let client = self.client().await?;
        Ok(match path {
            [] => {
                let reply = self
                    .command("admin", mongodb::bson::doc! { "listDatabases": 1 })
                    .await?;
                let mut out = Vec::new();
                for d in reply
                    .get_array("databases")
                    .map(|a| a.as_slice())
                    .unwrap_or(&[])
                {
                    let Some(d) = d.as_document() else { continue };
                    let name = d.get_str("name").unwrap_or_default();
                    let size = d
                        .get("sizeOnDisk")
                        .and_then(|s| s.as_f64().or_else(|| s.as_i64().map(|i| i as f64)))
                        .map(|b| format!("{:.1} MB", b / 1_048_576.0))
                        .unwrap_or_default();
                    out.push(Node::new(path, name, NodeKind::Database, true).detail(size));
                }
                out
            }
            [db] => {
                let mut names = with_timeout("MongoDB", async {
                    Ok(client.database(db).list_collection_names().await?)
                })
                .await?;
                names.sort();
                names
                    .into_iter()
                    .map(|n| Node::new(path, n, NodeKind::Collection, true))
                    .collect()
            }
            [db, coll] => self
                .indexes(db, coll)
                .await?
                .into_iter()
                .map(|ix| {
                    let name = ix.get_str("name").unwrap_or_default().to_string();
                    let mut detail = ix.get("key").map(show).unwrap_or_default();
                    if ix.get_bool("unique").unwrap_or(false) {
                        detail.push_str(" · unique");
                    }
                    Node::new(path, name, NodeKind::Index, false).detail(detail)
                })
                .collect(),
            _ => Vec::new(),
        })
    }

    fn preview(&self, path: &[String]) -> Option<Preview> {
        match path {
            [db, coll] => Some(Preview {
                database: Some(db.clone()),
                text: serde_json::json!({ "find": coll, "filter": {}, "limit": self.limit })
                    .to_string(),
            }),
            [db] => Some(Preview {
                database: Some(db.clone()),
                text: r#"{"dbStats": 1, "scale": 1024}"#.into(),
            }),
            _ => None,
        }
    }

    fn scripts(&self, path: &[String]) -> Vec<ScriptKind> {
        use ScriptKind::*;
        match path {
            [_] => vec![Drop],
            [_, _] => vec![Create, Select, Insert, Update, Delete, Drop],
            [_, _, _] => vec![Create, Drop],
            _ => Vec::new(),
        }
    }

    async fn script(&self, path: &[String], kind: ScriptKind) -> Result<Preview> {
        use ScriptKind::*;
        use serde_json::json;
        let text = match (path, kind) {
            ([_], Drop) => json!({ "dropDatabase": 1 }),
            ([_, c], Create) => json!({ "create": c }),
            ([_, c], Select) => {
                json!({ "find": c, "filter": {}, "sort": { "_id": -1 }, "limit": self.limit })
            }
            ([_, c], Insert) => json!({ "insert": c, "documents": [{}] }),
            // Filters that match nothing until edited.
            ([_, c], Update) => json!({
                "update": c,
                "updates": [{ "q": { "_id": "<replace>" }, "u": { "$set": {} }, "multi": false }]
            }),
            ([_, c], Delete) => {
                json!({ "delete": c, "deletes": [{ "q": { "_id": "<replace>" }, "limit": 1 }] })
            }
            ([_, c], Drop) => json!({ "drop": c }),
            ([db, c, name], Create) => {
                let mut ix = self
                    .indexes(db, c)
                    .await?
                    .into_iter()
                    .find(|i| i.get_str("name").is_ok_and(|n| n == name))
                    .context("index not found")?;
                ix.remove("v");
                ix.remove("ns");
                let ix: serde_json::Value = Bson::Document(ix).into_relaxed_extjson();
                json!({ "createIndexes": c, "indexes": [ix] })
            }
            ([_, c, name], Drop) => json!({ "dropIndexes": c, "index": name }),
            _ => bail!("script {} is not available for this object", kind.label()),
        };
        Ok(Preview {
            database: path.first().cloned(),
            text: serde_json::to_string_pretty(&text)?,
        })
    }

    async fn properties(&self, path: &[String]) -> Result<Vec<PropSection>> {
        let kv = |d: &Document| {
            d.iter()
                .map(|(k, v)| (k.clone(), show(v)))
                .collect::<Vec<_>>()
        };
        Ok(match path {
            [] => {
                let info = self
                    .command("admin", mongodb::bson::doc! { "buildInfo": 1 })
                    .await?;
                let mut rows = vec![(
                    "Version".to_string(),
                    info.get_str("version").unwrap_or("?").to_string(),
                )];
                if let Ok(status) = self
                    .command("admin", mongodb::bson::doc! { "serverStatus": 1 })
                    .await
                {
                    for key in ["host", "uptime", "process"] {
                        if let Some(v) = status.get(key) {
                            rows.push((key.to_string(), show(v)));
                        }
                    }
                    if let Ok(c) = status.get_document("connections") {
                        rows.push(("connections".into(), show(&Bson::Document(c.clone()))));
                    }
                }
                let dbs = self
                    .command("admin", mongodb::bson::doc! { "listDatabases": 1 })
                    .await?;
                vec![
                    PropSection::rows("Server", rows),
                    PropSection::table("Database", reply_table(&dbs, self.limit)),
                ]
            }
            [db] => {
                let stats = self
                    .command(db, mongodb::bson::doc! { "dbStats": 1, "scale": 1024 })
                    .await?;
                vec![PropSection::rows("dbStats (KB)", kv(&stats))]
            }
            [db, coll] => {
                let reply = self
                    .command(
                        db,
                        mongodb::bson::doc! {
                            "aggregate": coll.as_str(),
                            "pipeline": [{ "$collStats": { "storageStats": { "scale": 1024 } } }],
                            "cursor": {},
                        },
                    )
                    .await?;
                let stats = reply
                    .get_document("cursor")
                    .ok()
                    .and_then(|c| c.get_array("firstBatch").ok())
                    .and_then(|b| b.first())
                    .and_then(|d| d.as_document())
                    .and_then(|d| d.get_document("storageStats").ok())
                    .cloned()
                    .unwrap_or_default();
                let rows = [
                    "count",
                    "size",
                    "avgObjSize",
                    "storageSize",
                    "nindexes",
                    "totalIndexSize",
                    "capped",
                ]
                .iter()
                .filter_map(|k| stats.get(*k).map(|v| (k.to_string(), show(v))))
                .collect();
                let indexes = self.indexes(db, coll).await?;
                vec![
                    PropSection::rows("Statistics (KB)", rows),
                    PropSection::table("Index", docs_table(&indexes, self.limit)),
                ]
            }
            _ => bail!("no properties for this object"),
        })
    }

    fn syntax(&self) -> Syntax {
        Syntax::Mongo
    }

    async fn completions(&self, database: Option<&str>) -> Result<Vec<Candidate>> {
        let db = pick_db(database, &self.default_db).to_string();
        let client = self.client().await?;
        let names = with_timeout("MongoDB", async {
            Ok(client.database(&db).list_collection_names().await?)
        })
        .await?;
        Ok(names
            .into_iter()
            .map(|n| Candidate::new(n, Kind::Collection))
            .collect())
    }

    async fn execute(&self, database: Option<&str>, text: &str) -> Result<QueryResult> {
        let db = pick_db(database, &self.default_db).to_string();
        let cmd = parse_command(text)?;
        let reply = self.command(&db, cmd).await?;
        Ok(reply_table(&reply, self.limit))
    }

    async fn disconnect(&self) {
        if let Some(c) = self.client.lock().await.take() {
            c.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::doc;

    #[test]
    fn cursor_reply_becomes_rows() {
        let reply = doc! { "cursor": { "id": 0_i64, "firstBatch": [ {"a": 1, "b": "x"}, {"a": 2, "c": true} ] }, "ok": 1 };
        let r = reply_table(&reply, 10);
        assert_eq!(r.columns, ["a", "b", "c"]);
        assert_eq!(r.rows[1], ["2", "", "true"]);
    }

    #[test]
    fn plain_reply_becomes_key_values() {
        let r = reply_table(&doc! { "ok": 1.0, "version": "8.0" }, 10);
        assert_eq!(r.columns, ["key", "value"]);
        assert_eq!(r.rows[1], ["version", "8.0"]);
    }

    #[test]
    fn rejects_non_json() {
        assert!(parse_command("db.users.find()").is_err());
        assert!(parse_command(r#"{"ping": 1}"#).is_ok());
    }

    #[tokio::test]
    #[ignore = "needs the mongodb pod running"]
    async fn live_roundtrip() {
        let (cfg, _) = crate::config::load().unwrap();
        let c = cfg
            .connections
            .iter()
            .find(|c| c.kind == "mongodb")
            .unwrap();
        let d = Mongo::new(c, 100);
        assert!(d.ping().await.unwrap().starts_with("MongoDB"));
        assert!(!d.browse(&[]).await.unwrap().is_empty());
        let r = d.execute(Some("admin"), r#"{"ping": 1}"#).await.unwrap();
        assert_eq!(r.rows[0][0], "ok");
        // Collection tree, scripts and properties on a throwaway database.
        let db = format!("dbdeck_test_{}", std::process::id());
        d.execute(
            Some(&db),
            r#"{"insert": "books", "documents": [{"title": "a"}, {"title": "b"}]}"#,
        )
        .await
        .unwrap();
        d.execute(Some(&db), r#"{"createIndexes": "books", "indexes": [{"key": {"title": 1}, "name": "title_1", "unique": true}]}"#)
            .await
            .unwrap();
        let colls = d.browse(std::slice::from_ref(&db)).await.unwrap();
        assert_eq!(colls[0].kind, NodeKind::Collection);
        let words = d.completions(Some(&db)).await.unwrap();
        assert!(
            words
                .iter()
                .any(|c| c.word == "books" && c.kind == Kind::Collection)
        );
        let idx = d.browse(&colls[0].path).await.unwrap();
        assert!(
            idx.iter()
                .any(|i| i.label == "title_1" && i.detail.contains("unique")),
            "{idx:?}"
        );
        let props = d.properties(&colls[0].path).await.unwrap();
        assert!(
            props[0].rows.iter().any(|(k, v)| k == "count" && v == "2"),
            "{props:?}"
        );
        let title = idx.iter().find(|i| i.label == "title_1").unwrap();
        let create = d.script(&title.path, ScriptKind::Create).await.unwrap();
        d.execute(
            Some(&db),
            &d.script(&title.path, ScriptKind::Drop).await.unwrap().text,
        )
        .await
        .unwrap();
        d.execute(Some(&db), &create.text).await.unwrap();
        for k in d.scripts(&colls[0].path) {
            d.script(&colls[0].path, k).await.unwrap();
        }
        let drop = d
            .script(std::slice::from_ref(&db), ScriptKind::Drop)
            .await
            .unwrap();
        d.execute(drop.database.as_deref(), &drop.text)
            .await
            .unwrap();
    }
}
