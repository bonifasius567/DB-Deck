use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use redis::Value;
use redis::aio::MultiplexedConnection;
use tokio::sync::Mutex;

use super::{Driver, pick_db, with_timeout};
use crate::completion::{Candidate, Kind, Syntax};
use crate::config::{Connection, TlsMode};
use crate::model::{ActionSpec, Node, NodeKind, Preview, PropSection, QueryResult, ScriptKind};

/// Keys listed per database in the browser.
const SCAN_MAX: usize = 1000;

pub struct Redis {
    host: String,
    port: u16,
    user: Option<String>,
    password: Option<String>,
    default_db: String,
    tls: TlsMode,
    limit: usize,
    /// One multiplexed connection per logical database index.
    conns: Mutex<HashMap<u32, MultiplexedConnection>>,
}

impl Redis {
    pub fn new(c: &Connection, limit: usize) -> Self {
        Self {
            host: c.host.clone(),
            port: if c.port == 0 { 6379 } else { c.port },
            user: c.user.clone().filter(|s| !s.is_empty()),
            password: c.password.clone().filter(|s| !s.is_empty()),
            default_db: c
                .database
                .clone()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "0".into()),
            tls: c.tls_mode(),
            limit,
            conns: Mutex::new(HashMap::new()),
        }
    }

    fn url(&self, db: u32) -> String {
        let auth = match (&self.user, &self.password) {
            (Some(u), Some(p)) => format!("{}:{}@", pct(u), pct(p)),
            (None, Some(p)) => format!(":{}@", pct(p)),
            _ => String::new(),
        };
        // `rediss` = TLS (AUTH would otherwise cross the network in clear).
        let (scheme, insecure) = match self.tls {
            TlsMode::Off | TlsMode::Auto => ("redis", ""),
            TlsMode::Verify => ("rediss", ""),
            TlsMode::Insecure => ("rediss", "#insecure"),
        };
        format!(
            "{scheme}://{auth}{}:{}/{db}{insecure}",
            self.host, self.port
        )
    }

    async fn conn(&self, db: u32) -> Result<MultiplexedConnection> {
        let mut conns = self.conns.lock().await;
        if let Some(c) = conns.get(&db) {
            return Ok(c.clone());
        }
        let client = redis::Client::open(self.url(db))?;
        let conn = with_timeout("Redis", async {
            Ok(client.get_multiplexed_async_connection().await?)
        })
        .await?;
        conns.insert(db, conn.clone());
        Ok(conn)
    }

    fn db_index(&self, database: Option<&str>) -> Result<u32> {
        let s = pick_db(database, &self.default_db);
        let s = s.strip_prefix("db").unwrap_or(s);
        s.parse()
            .with_context(|| format!("a Redis database must be a number (0, 1, ...), not '{s}'"))
    }

    /// Up to [`SCAN_MAX`] key names of a database, unsorted.
    async fn scan_keys(&self, idx: u32) -> Result<Vec<String>> {
        let mut keys: Vec<String> = Vec::new();
        let mut cursor = "0".to_string();
        loop {
            let reply = self
                .cmd(
                    idx,
                    &["SCAN".into(), cursor.clone(), "COUNT".into(), "500".into()],
                )
                .await?;
            let Value::Array(parts) = reply else { break };
            let [next, Value::Array(batch)] = parts.as_slice() else {
                break;
            };
            keys.extend(batch.iter().map(text));
            cursor = text(next);
            if cursor == "0" || keys.len() >= SCAN_MAX {
                break;
            }
        }
        Ok(keys)
    }

    async fn cmd(&self, db: u32, args: &[String]) -> Result<Value> {
        let Some((name, rest)) = args.split_first() else {
            bail!("empty command")
        };
        let mut c = redis::cmd(name);
        for a in rest {
            c.arg(a);
        }
        let mut conn = self.conn(db).await?;
        let v = with_timeout("Redis", async {
            Ok(c.query_async::<Value>(&mut conn).await?)
        })
        .await;
        if v.is_err() {
            // Drop a possibly broken connection; the next call reconnects.
            self.conns.lock().await.remove(&db);
        }
        v
    }
}

fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn text(v: &Value) -> String {
    match v {
        Value::Nil => "(nil)".into(),
        Value::Int(i) => i.to_string(),
        Value::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
        Value::SimpleString(s) => s.clone(),
        Value::Okay => "OK".into(),
        Value::Double(d) => d.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::VerbatimString { text, .. } => text.clone(),
        Value::BigNumber(n) => format!("{n:?}"),
        Value::ServerError(e) => format!("ERR {e:?}"),
        Value::Array(items) | Value::Set(items) => {
            format!(
                "[{}]",
                items.iter().map(text).collect::<Vec<_>>().join(", ")
            )
        }
        Value::Map(pairs) => format!(
            "{{{}}}",
            pairs
                .iter()
                .map(|(k, v)| format!("{}: {}", text(k), text(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Attribute { data, .. } => text(data),
        Value::Push { data, .. } => {
            format!("[{}]", data.iter().map(text).collect::<Vec<_>>().join(", "))
        }
        _ => format!("{v:?}"),
    }
}

/// Commands whose flat array reply is a list of field/value pairs.
fn is_pair_reply(command: &str, args: &[String]) -> bool {
    match command {
        "HGETALL" | "CONFIG" => true,
        "ZRANGE" | "ZREVRANGE" | "ZRANGEBYSCORE" | "ZREVRANGEBYSCORE" => {
            args.iter().any(|a| a.eq_ignore_ascii_case("WITHSCORES"))
        }
        _ => false,
    }
}

fn to_table(command: &str, args: &[String], v: Value, limit: usize) -> QueryResult {
    match v {
        Value::Map(pairs) => QueryResult::key_values(
            pairs.iter().map(|(k, v)| (text(k), text(v))).collect(),
            limit,
        ),
        Value::Array(items) | Value::Set(items) => {
            if is_pair_reply(command, args) && items.len() % 2 == 0 {
                let pairs = items
                    .chunks(2)
                    .map(|p| (text(&p[0]), text(&p[1])))
                    .collect();
                return QueryResult::key_values(pairs, limit);
            }
            // SCAN returns [cursor, [keys...]].
            if command.ends_with("SCAN")
                && let [cursor, Value::Array(keys)] = items.as_slice()
            {
                let mut r = QueryResult::table(
                    vec!["#".into(), "value".into()],
                    keys.iter()
                        .enumerate()
                        .map(|(i, k)| vec![(i + 1).to_string(), text(k)])
                        .collect(),
                    limit,
                );
                r.message = format!("{} — next cursor: {}", r.message, text(cursor));
                return r;
            }
            let rows = items
                .iter()
                .enumerate()
                .map(|(i, v)| vec![(i + 1).to_string(), text(v)])
                .collect();
            QueryResult::table(vec!["#".into(), "value".into()], rows, limit)
        }
        Value::BulkString(_) | Value::VerbatimString { .. } => {
            let s = text(&v);
            if command == "INFO" {
                let pairs = s
                    .lines()
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .filter_map(|l| {
                        l.split_once(':')
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                    })
                    .collect();
                QueryResult::key_values(pairs, limit)
            } else if s.contains('\n') {
                let rows = s.lines().map(|l| vec![l.to_string()]).collect();
                QueryResult::table(vec!["value".into()], rows, limit)
            } else {
                QueryResult::table(vec!["value".into()], vec![vec![s]], limit)
            }
        }
        other => QueryResult::table(vec!["value".into()], vec![vec![text(&other)]], limit),
    }
}

/// The read command that shows a key of the given type.
fn read_command(kind: &str, key: &str) -> String {
    let k = shell_words::quote(key);
    match kind {
        "hash" => format!("HGETALL {k}"),
        "list" => format!("LRANGE {k} 0 199"),
        "set" => format!("SMEMBERS {k}"),
        "zset" => format!("ZRANGE {k} 0 199 WITHSCORES"),
        "stream" => format!("XRANGE {k} - + COUNT 100"),
        "ReJSON-RL" => format!("JSON.GET {k}"),
        _ => format!("GET {k}"),
    }
}

#[async_trait]
impl Driver for Redis {
    fn snippets(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("Server info", "INFO server"),
            ("Memory", "INFO memory"),
            ("Number of keys", "DBSIZE"),
            ("Scan keys", "SCAN 0 MATCH user:* COUNT 100"),
            ("Inspect a key", "TYPE user:1\nTTL user:1\nMEMORY USAGE user:1"),
            ("Read a hash", "HGETALL user:1"),
            ("Set with expiry", "SET session:abc value EX 3600"),
            ("Slow log", "SLOWLOG GET 10"),
            ("Clients", "CLIENT LIST"),
        ]
    }

    fn context_label(&self) -> Option<&'static str> {
        Some("DB")
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query("Info server", "INFO (all sections)", "INFO"),
            ActionSpec::query("Memory usage", "INFO memory", "INFO memory"),
            ActionSpec::query("Key count", "DBSIZE on the selected DB", "DBSIZE").toast(),
            ActionSpec::query("Connected clients", "CLIENT LIST", "CLIENT LIST"),
            ActionSpec::query("Slow log", "SLOWLOG GET 50", "SLOWLOG GET 50"),
            ActionSpec::query(
                "Save snapshot (BGSAVE)",
                "Write an RDB file in the background",
                "BGSAVE",
            )
            .toast(),
            ActionSpec::query("Delete key", "DEL key", "DEL {{key}}")
                .danger()
                .toast(),
            ActionSpec::query("Flush current DB", "FLUSHDB", "FLUSHDB")
                .danger()
                .toast(),
            ActionSpec::query("Flush all DBs", "FLUSHALL", "FLUSHALL")
                .danger()
                .toast(),
        ]
    }

    async fn ping(&self) -> Result<String> {
        let info = text(&self.cmd(0, &["INFO".into(), "server".into()]).await?);
        let version = info
            .lines()
            .find_map(|l| l.strip_prefix("redis_version:"))
            .or_else(|| info.lines().find_map(|l| l.strip_prefix("valkey_version:")))
            .unwrap_or("?");
        Ok(format!("Redis {}", version.trim()))
    }

    async fn browse(&self, path: &[String]) -> Result<Vec<Node>> {
        Ok(match path {
            [] => {
                let dbs = match self
                    .cmd(0, &["CONFIG".into(), "GET".into(), "databases".into()])
                    .await?
                {
                    Value::Array(v) if v.len() == 2 => text(&v[1]).parse().unwrap_or(16),
                    Value::Map(v) if !v.is_empty() => text(&v[0].1).parse().unwrap_or(16),
                    _ => 16,
                };
                let keyspace = text(&self.cmd(0, &["INFO".into(), "keyspace".into()]).await?);
                let counts: HashMap<String, String> = keyspace
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .map(|(db, rest)| {
                        let keys = rest
                            .split(',')
                            .find_map(|p| p.strip_prefix("keys="))
                            .unwrap_or("0");
                        (db.to_string(), keys.to_string())
                    })
                    .collect();
                (0..dbs)
                    .map(|i: u32| {
                        let name = format!("db{i}");
                        let keys = counts.get(&name).cloned().unwrap_or_else(|| "0".into());
                        Node::new(path, name, NodeKind::Database, true)
                            .detail(format!("{keys} key"))
                    })
                    .collect()
            }
            [db] => {
                let idx = self.db_index(Some(db))?;
                let mut keys = self.scan_keys(idx).await?;
                keys.sort();
                keys.truncate(SCAN_MAX);
                // Key types in one pipeline round-trip.
                let mut pipe = redis::pipe();
                for k in &keys {
                    pipe.cmd("TYPE").arg(k);
                }
                let mut conn = self.conn(idx).await?;
                let types: Vec<String> = if keys.is_empty() {
                    Vec::new()
                } else {
                    pipe.query_async::<Vec<Value>>(&mut conn)
                        .await?
                        .iter()
                        .map(text)
                        .collect()
                };
                keys.into_iter()
                    .zip(types.into_iter().chain(std::iter::repeat(String::new())))
                    .map(|(k, t)| Node::new(path, k, NodeKind::Key, false).detail(t))
                    .collect()
            }
            _ => Vec::new(),
        })
    }

    fn preview(&self, path: &[String]) -> Option<Preview> {
        match path {
            [db, key] => {
                let k = shell_words::quote(key);
                // `#read` picks GET/HGETALL/LRANGE/... from the key's type in `execute`.
                Some(Preview {
                    database: Some(db.trim_start_matches("db").to_string()),
                    text: format!("TYPE {k}\nTTL {k}\n#read {k}"),
                })
            }
            [db] => Some(Preview {
                database: Some(db.trim_start_matches("db").to_string()),
                text: "SCAN 0 COUNT 200".into(),
            }),
            _ => None,
        }
    }

    fn context_of(&self, path: &[String]) -> Option<String> {
        path.first()
            .map(|db| db.trim_start_matches("db").to_string())
    }

    fn scripts(&self, path: &[String]) -> Vec<ScriptKind> {
        match path {
            [_, _] => vec![ScriptKind::Select, ScriptKind::Drop],
            _ => Vec::new(),
        }
    }

    async fn script(&self, path: &[String], kind: ScriptKind) -> Result<Preview> {
        let ([db, key], ScriptKind::Select | ScriptKind::Drop) = (path, kind) else {
            bail!("script {} is not available for this object", kind.label())
        };
        let k = shell_words::quote(key);
        Ok(Preview {
            database: Some(db.trim_start_matches("db").to_string()),
            text: if kind == ScriptKind::Drop {
                format!("DEL {k}")
            } else {
                format!("TYPE {k}\nTTL {k}\n#read {k}")
            },
        })
    }

    async fn properties(&self, path: &[String]) -> Result<Vec<PropSection>> {
        let s = |v: &str| v.to_string();
        Ok(match path {
            [] => {
                // One section per "# Name" block of INFO.
                let info = text(&self.cmd(0, &[s("INFO")]).await?);
                let mut out: Vec<PropSection> = Vec::new();
                for line in info.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if let Some(title) = line.strip_prefix("# ") {
                        out.push(PropSection::rows(title, Vec::new()));
                    } else if let (Some((k, v)), Some(sec)) = (line.split_once(':'), out.last_mut())
                    {
                        sec.rows.push((k.to_string(), v.to_string()));
                    }
                }
                out.retain(|s| !s.rows.is_empty());
                out
            }
            [db] => {
                let idx = self.db_index(Some(db))?;
                let size = text(&self.cmd(idx, &[s("DBSIZE")]).await?);
                vec![PropSection::rows(
                    "General",
                    vec![("Database".into(), db.clone()), ("Key count".into(), size)],
                )]
            }
            [db, key] => {
                let idx = self.db_index(Some(db))?;
                let ty = text(&self.cmd(idx, &[s("TYPE"), key.clone()]).await?);
                let len_cmd = match ty.as_str() {
                    "string" => Some("STRLEN"),
                    "hash" => Some("HLEN"),
                    "list" => Some("LLEN"),
                    "set" => Some("SCARD"),
                    "zset" => Some("ZCARD"),
                    "stream" => Some("XLEN"),
                    _ => None,
                };
                let mut rows = vec![
                    ("Key".to_string(), key.clone()),
                    ("Type".into(), ty.clone()),
                ];
                let probes: Vec<(&str, Vec<String>)> = [
                    ("TTL (seconds)", vec![s("TTL"), key.clone()]),
                    ("Encoding", vec![s("OBJECT"), s("ENCODING"), key.clone()]),
                    (
                        "Idle (seconds)",
                        vec![s("OBJECT"), s("IDLETIME"), key.clone()],
                    ),
                    ("Memory (bytes)", vec![s("MEMORY"), s("USAGE"), key.clone()]),
                ]
                .into_iter()
                .chain(len_cmd.map(|c| ("Length", vec![s(c), key.clone()])))
                .collect();
                for (label, args) in probes {
                    // Some commands may be disabled (e.g. MEMORY on managed servers).
                    let v = match self.cmd(idx, &args).await {
                        Ok(v) => text(&v),
                        Err(e) => format!("({e})"),
                    };
                    rows.push((label.to_string(), v));
                }
                vec![PropSection::rows("Key", rows)]
            }
            _ => bail!("no properties for this object"),
        })
    }

    fn syntax(&self) -> Syntax {
        Syntax::Redis
    }

    async fn completions(&self, database: Option<&str>) -> Result<Vec<Candidate>> {
        let idx = self.db_index(database)?;
        Ok(self
            .scan_keys(idx)
            .await?
            .into_iter()
            .map(|k| Candidate::new(k, Kind::Key))
            .collect())
    }

    async fn execute(&self, database: Option<&str>, input: &str) -> Result<QueryResult> {
        let db = self.db_index(database)?;
        let lines: Vec<&str> = input
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("//"))
            .collect();
        if lines.is_empty() {
            bail!("no command");
        }
        let mut notes = Vec::new();
        let mut last = None;
        for line in &lines {
            let mut args = shell_words::split(line).context("unbalanced quotes")?;
            // `#read <key>`: run the right read command for the key's type.
            if args.first().map(String::as_str) == Some("#read") && args.len() == 2 {
                let kind = text(&self.cmd(db, &["TYPE".into(), args[1].clone()]).await?);
                args = shell_words::split(&read_command(&kind, &args[1]))?;
            }
            let command = args[0].to_uppercase();
            let reply = self.cmd(db, &args).await?;
            if lines.len() > 1 {
                notes.push(format!("{} → {}", line, ellipsize(&text(&reply), 40)));
            }
            last = Some((command, args, reply));
        }
        let (command, args, reply) = last.expect("at least one line");
        let mut r = to_table(&command, &args[1..], reply, self.limit);
        if notes.len() > 1 {
            notes.pop();
            r.message = format!("{} | {}", notes.join(" | "), r.message);
        }
        Ok(r)
    }

    async fn disconnect(&self) {
        self.conns.lock().await.clear();
    }
}

fn ellipsize(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hgetall_becomes_pairs() {
        let v = Value::Array(vec![
            Value::BulkString(b"name".to_vec()),
            Value::BulkString(b"ana".to_vec()),
            Value::BulkString(b"age".to_vec()),
            Value::Int(30),
        ]);
        let r = to_table("HGETALL", &["user:1".into()], v, 10);
        assert_eq!(r.rows, [["name", "ana"], ["age", "30"]]);
    }

    #[test]
    fn info_becomes_key_values() {
        let v = Value::BulkString(b"# Server\r\nredis_version:8.0.0\r\nos:Linux\r\n".to_vec());
        let r = to_table("INFO", &[], v, 10);
        assert_eq!(r.rows[0], ["redis_version", "8.0.0"]);
    }

    #[test]
    fn url_escapes_password() {
        let mut d = Redis::new(
            &toml::from_str::<crate::config::Config>(crate::config::DEFAULT_CONFIG)
                .unwrap()
                .connections[3],
            10,
        );
        d.password = Some("p@ss word".into());
        assert_eq!(d.url(2), "redis://:p%40ss%20word@127.0.0.1:6379/2");
    }

    #[tokio::test]
    #[ignore = "needs the redis pod running"]
    async fn live_roundtrip() {
        let (cfg, _) = crate::config::load().unwrap();
        let c = cfg.connections.iter().find(|c| c.kind == "redis").unwrap();
        let d = Redis::new(c, 100);
        assert!(d.ping().await.unwrap().starts_with("Redis"));
        assert!(!d.browse(&[]).await.unwrap().is_empty());
        let r = d
            .execute(Some("15"), "SET dbdeck:test hello\nGET dbdeck:test\n")
            .await
            .unwrap();
        assert_eq!(r.rows[0][0], "hello");
        let words = d.completions(Some("15")).await.unwrap();
        assert!(
            words
                .iter()
                .any(|c| c.word == "dbdeck:test" && c.kind == Kind::Key)
        );
        let key = ["db15".to_string(), "dbdeck:test".to_string()];
        let props = d.properties(&key).await.unwrap();
        assert!(
            props[0]
                .rows
                .iter()
                .any(|(k, v)| k == "Type" && v == "string")
        );
        assert!(props[0].rows.iter().any(|(k, v)| k == "Length" && v == "5"));
        assert!(
            d.properties(&[])
                .await
                .unwrap()
                .iter()
                .any(|s| s.title == "Server")
        );
        let del = d.script(&key, ScriptKind::Drop).await.unwrap();
        assert_eq!(del.database.as_deref(), Some("15"));
        d.execute(del.database.as_deref(), &del.text).await.unwrap();
        let r = d.execute(Some("15"), "EXISTS dbdeck:test").await.unwrap();
        assert_eq!(r.rows[0][0], "0");
    }
}
