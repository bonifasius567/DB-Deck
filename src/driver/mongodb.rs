use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mongodb::Client;
use mongodb::bson::{Bson, Document};
use mongodb::options::{ClientOptions, Credential, ServerAddress};
use tokio::sync::Mutex;

use super::{Driver, pick_db, with_timeout};
use crate::config::Connection;
use crate::model::{ActionSpec, Node, Preview, QueryResult};

pub struct Mongo {
    host: String,
    port: u16,
    user: Option<String>,
    password: Option<String>,
    auth_source: String,
    default_db: String,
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
                .push_str(" (batch pertama; tambahkan \"batchSize\" untuk lebih banyak)");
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
    let json: serde_json::Value = serde_json::from_str(text.trim()).context(
        "perintah MongoDB harus berupa JSON, mis. {\"find\": \"users\", \"filter\": {}}",
    )?;
    match Bson::try_from(json)? {
        Bson::Document(d) => Ok(d),
        _ => bail!("perintah harus berupa objek JSON {{ ... }}"),
    }
}

#[async_trait]
impl Driver for Mongo {
    fn query_hint(&self) -> &'static str {
        r#"{"find": "koleksi", "filter": {}, "limit": 50}   — perintah runCommand dalam JSON, Ctrl+Enter"#
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "Statistik database",
                "dbStats pada database aktif",
                r#"{"dbStats": 1, "scale": 1024}"#,
            ),
            ActionSpec::query(
                "Daftar database",
                "listDatabases dengan ukuran",
                r#"{"listDatabases": 1}"#,
            )
            .in_database("admin"),
            ActionSpec::query(
                "Operasi berjalan",
                "currentOp",
                r#"{"currentOp": 1, "active": true}"#,
            )
            .in_database("admin"),
            ActionSpec::query(
                "Statistik koleksi",
                "collStats lewat $collStats",
                r#"{"aggregate": "{{koleksi}}", "pipeline": [{"$collStats": {"storageStats": {"scale": 1024}}}], "cursor": {}}"#,
            ),
            ActionSpec::query("Buat koleksi", "create", r#"{"create": "{{koleksi}}"}"#).toast(),
            ActionSpec::query(
                "Compact koleksi",
                "compact (memblokir koleksi sebentar)",
                r#"{"compact": "{{koleksi}}"}"#,
            )
            .toast(),
            ActionSpec::query("Hapus koleksi", "drop", r#"{"drop": "{{koleksi}}"}"#)
                .danger()
                .toast(),
            ActionSpec::query(
                "Hapus database",
                "dropDatabase pada database aktif di tab Query",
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
                    out.push(Node::new(path, name, "drive-harddisk-symbolic", true).detail(size));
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
                    .map(|n| Node::new(path, n, "x-office-spreadsheet-symbolic", false))
                    .collect()
            }
            _ => Vec::new(),
        })
    }

    fn preview(&self, path: &[String]) -> Option<Preview> {
        match path {
            [db, coll] => Some(Preview {
                database: Some(db.clone()),
                text: serde_json::json!({ "find": coll, "filter": {}, "limit": 50 }).to_string(),
            }),
            [db] => Some(Preview {
                database: Some(db.clone()),
                text: r#"{"dbStats": 1, "scale": 1024}"#.into(),
            }),
            _ => None,
        }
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
    #[ignore = "butuh pod mongodb berjalan"]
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
    }
}
