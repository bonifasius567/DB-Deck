use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rskafka::BackoffConfig;
use rskafka::client::partition::{Compression, OffsetAt, PartitionClient, UnknownTopicHandling};
use rskafka::client::{Client, ClientBuilder};
use rskafka::record::Record;
use tokio::sync::Mutex;

use super::{Driver, with_timeout};
use crate::config::Connection;
use crate::model::{ActionSpec, Node, NodeKind, Preview, PropSection, QueryResult, ScriptKind};

pub struct Kafka {
    brokers: Vec<String>,
    limit: usize,
    client: Mutex<Option<std::sync::Arc<Client>>>,
}

impl Kafka {
    pub fn new(c: &Connection, limit: usize) -> Self {
        // `options.brokers = ["a:9092", "b:9092"]` overrides host/port.
        let brokers = c
            .options
            .get("brokers")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|b| b.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| {
                vec![format!(
                    "{}:{}",
                    c.host,
                    if c.port == 0 { 9092 } else { c.port }
                )]
            });
        Self {
            brokers,
            limit,
            client: Mutex::new(None),
        }
    }

    async fn client(&self) -> Result<std::sync::Arc<Client>> {
        let mut guard = self.client.lock().await;
        if let Some(c) = guard.as_ref() {
            return Ok(c.clone());
        }
        // rskafka retries forever by default; give up after a few seconds instead.
        let backoff = BackoffConfig {
            deadline: Some(Duration::from_secs(6)),
            ..Default::default()
        };
        let client = with_timeout("Kafka", async {
            Ok(ClientBuilder::new(self.brokers.clone())
                .client_id("dbdeck")
                .backoff_config(backoff)
                .build()
                .await?)
        })
        .await?;
        let client = std::sync::Arc::new(client);
        *guard = Some(client.clone());
        Ok(client)
    }

    async fn partition(&self, topic: &str, partition: i32) -> Result<PartitionClient> {
        let client = self.client().await?;
        with_timeout("Kafka", async {
            client
                .partition_client(topic.to_string(), partition, UnknownTopicHandling::Error)
                .await
                .with_context(|| format!("topic '{topic}' partisi {partition}"))
        })
        .await
    }

    async fn offsets(&self, topic: &str, partition: i32) -> Result<(i64, i64)> {
        let pc = self.partition(topic, partition).await?;
        let lo = pc.get_offset(OffsetAt::Earliest).await?;
        let hi = pc.get_offset(OffsetAt::Latest).await?;
        Ok((lo, hi))
    }

    async fn topics(&self) -> Result<Vec<(String, Vec<i32>)>> {
        let client = self.client().await?;
        let mut topics: Vec<(String, Vec<i32>)> =
            with_timeout("Kafka", async { Ok(client.list_topics().await?) })
                .await?
                .into_iter()
                .map(|t| (t.name, t.partitions.into_iter().collect()))
                .collect();
        topics.sort();
        Ok(topics)
    }

    async fn consume(&self, topic: &str, count: usize, partition: i32) -> Result<QueryResult> {
        let pc = self.partition(topic, partition).await?;
        let lo = pc.get_offset(OffsetAt::Earliest).await?;
        let hi = pc.get_offset(OffsetAt::Latest).await?;
        let mut offset = (hi - count as i64).max(lo);
        let mut rows = Vec::new();
        while offset < hi && rows.len() < count {
            let (records, _high) = pc.fetch_records(offset, 1..4_000_000, 500).await?;
            if records.is_empty() {
                break;
            }
            for r in records {
                offset = r.offset + 1;
                rows.push(vec![
                    r.offset.to_string(),
                    r.record
                        .timestamp
                        .format("%Y-%m-%d %H:%M:%S%.3f")
                        .to_string(),
                    r.record
                        .key
                        .as_deref()
                        .map(|k| String::from_utf8_lossy(k).into_owned())
                        .unwrap_or_default(),
                    r.record
                        .value
                        .as_deref()
                        .map(|v| String::from_utf8_lossy(v).into_owned())
                        .unwrap_or_default(),
                ]);
            }
        }
        let mut r = QueryResult::table(
            vec![
                "offset".into(),
                "timestamp".into(),
                "key".into(),
                "value".into(),
            ],
            rows,
            self.limit,
        );
        r.message = format!("{} — partisi {partition}, offset {lo}..{hi}", r.message);
        Ok(r)
    }
}

const HELP: &str = "perintah Kafka: topics | describe <topic> | consume <topic> [jumlah] [partisi] | \
                    produce <topic> <value> [key] [partisi] | create-topic <nama> [partisi] [replikasi] | \
                    delete-topic <nama>";

fn num<T: std::str::FromStr>(args: &[String], i: usize, default: T) -> Result<T> {
    match args.get(i) {
        Some(s) => s.parse().map_err(|_| anyhow::anyhow!("'{s}' bukan angka")),
        None => Ok(default),
    }
}

#[async_trait]
impl Driver for Kafka {
    fn query_hint(&self) -> &'static str {
        "topics | describe <topic> | consume <topic> [n] | produce <topic> <value> [key] — Ctrl+Enter"
    }

    fn context_label(&self) -> Option<&'static str> {
        None
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "Daftar topic",
                "Semua topic beserta jumlah partisi",
                "topics",
            ),
            ActionSpec::query("Detail topic", "Offset tiap partisi", "describe {{topic}}"),
            ActionSpec::query(
                "Baca pesan terakhir",
                "consume 50 pesan terakhir dari partisi 0",
                "consume {{topic}} 50",
            ),
            ActionSpec::query(
                "Kirim pesan",
                "produce ke partisi 0",
                "produce {{topic}} {{value}}",
            )
            .toast(),
            ActionSpec::query(
                "Buat topic",
                "create-topic dengan jumlah partisi tertentu (replikasi 1)",
                "create-topic {{topic}} {{partisi}}",
            )
            .toast(),
            ActionSpec::query("Hapus topic", "delete-topic", "delete-topic {{topic}}")
                .danger()
                .toast(),
        ]
    }

    async fn ping(&self) -> Result<String> {
        let topics = self.topics().await?;
        Ok(format!(
            "Kafka {} — {} topic",
            self.brokers.join(","),
            topics.len()
        ))
    }

    async fn browse(&self, path: &[String]) -> Result<Vec<Node>> {
        Ok(match path {
            [] => self
                .topics()
                .await?
                .into_iter()
                .map(|(name, parts)| {
                    Node::new(path, name, NodeKind::Topic, true)
                        .detail(format!("{} partisi", parts.len()))
                })
                .collect(),
            [topic] => {
                let parts = self
                    .topics()
                    .await?
                    .into_iter()
                    .find(|(n, _)| n == topic)
                    .map(|t| t.1)
                    .unwrap_or_default();
                let mut out = Vec::new();
                for p in parts {
                    let detail = match self.offsets(topic, p).await {
                        Ok((lo, hi)) => format!("offset {lo}..{hi} ({} pesan)", hi - lo),
                        Err(e) => format!("error: {e}"),
                    };
                    out.push(
                        Node::new(path, p.to_string(), NodeKind::Partition, false).detail(detail),
                    );
                }
                out
            }
            _ => Vec::new(),
        })
    }

    fn preview(&self, path: &[String]) -> Option<Preview> {
        let q = |s: &str| shell_words::quote(s).into_owned();
        match path {
            [topic] => Some(Preview {
                database: None,
                text: format!("describe {}", q(topic)),
            }),
            [topic, partition] => Some(Preview {
                database: None,
                text: format!("consume {} 50 {partition}", q(topic)),
            }),
            _ => None,
        }
    }

    fn scripts(&self, path: &[String]) -> Vec<ScriptKind> {
        match path {
            [_] => vec![ScriptKind::Select, ScriptKind::Insert, ScriptKind::Drop],
            _ => Vec::new(),
        }
    }

    async fn script(&self, path: &[String], kind: ScriptKind) -> Result<Preview> {
        let [topic] = path else {
            bail!("script tidak tersedia untuk objek ini")
        };
        let t = shell_words::quote(topic);
        let text = match kind {
            ScriptKind::Select => format!("consume {t} 50"),
            ScriptKind::Insert => format!("produce {t} '<value>' '<key>'"),
            ScriptKind::Drop => format!("delete-topic {t}"),
            _ => bail!("script {} tidak tersedia untuk topic", kind.label()),
        };
        Ok(Preview {
            database: None,
            text,
        })
    }

    async fn properties(&self, path: &[String]) -> Result<Vec<PropSection>> {
        Ok(match path {
            [] => {
                let topics = self.topics().await?;
                vec![
                    PropSection::rows(
                        "Cluster",
                        vec![
                            ("Broker".into(), self.brokers.join(", ")),
                            ("Jumlah topic".into(), topics.len().to_string()),
                        ],
                    ),
                    PropSection::table(
                        "Topic",
                        QueryResult::table(
                            vec!["topic".into(), "partisi".into()],
                            topics
                                .into_iter()
                                .map(|(n, p)| vec![n, p.len().to_string()])
                                .collect(),
                            self.limit,
                        ),
                    ),
                ]
            }
            [topic] => {
                let parts = self
                    .topics()
                    .await?
                    .into_iter()
                    .find(|(n, _)| n == topic)
                    .map(|t| t.1)
                    .context("topic tidak ditemukan")?;
                let mut rows = Vec::new();
                let mut total = 0;
                for p in &parts {
                    let (lo, hi) = self.offsets(topic, *p).await?;
                    total += hi - lo;
                    rows.push(vec![
                        p.to_string(),
                        lo.to_string(),
                        hi.to_string(),
                        (hi - lo).to_string(),
                    ]);
                }
                vec![
                    PropSection::rows(
                        "Topic",
                        vec![
                            ("Nama".into(), topic.clone()),
                            ("Partisi".into(), parts.len().to_string()),
                            ("Pesan tersimpan".into(), total.to_string()),
                        ],
                    ),
                    PropSection::table(
                        "Partisi",
                        QueryResult::table(
                            ["partisi", "offset_awal", "offset_akhir", "pesan"]
                                .map(String::from)
                                .to_vec(),
                            rows,
                            self.limit,
                        ),
                    ),
                ]
            }
            _ => bail!("tidak ada properti untuk objek ini"),
        })
    }

    async fn execute(&self, _database: Option<&str>, text: &str) -> Result<QueryResult> {
        let args = shell_words::split(text.trim()).context("tanda kutip tidak seimbang")?;
        let Some((cmd, args)) = args.split_first() else {
            bail!(HELP)
        };
        let need = |i: usize, what: &str| -> Result<String> {
            args.get(i)
                .cloned()
                .with_context(|| format!("{what} belum diisi — {HELP}"))
        };
        match cmd.as_str() {
            "topics" | "list" => {
                let rows = self
                    .topics()
                    .await?
                    .into_iter()
                    .map(|(n, p)| vec![n, p.len().to_string()])
                    .collect();
                Ok(QueryResult::table(
                    vec!["topic".into(), "partisi".into()],
                    rows,
                    self.limit,
                ))
            }
            "describe" => {
                let topic = need(0, "topic")?;
                let parts = self
                    .topics()
                    .await?
                    .into_iter()
                    .find(|(n, _)| *n == topic)
                    .map(|t| t.1)
                    .with_context(|| format!("topic '{topic}' tidak ada"))?;
                let mut rows = Vec::new();
                for p in parts {
                    let (lo, hi) = self.offsets(&topic, p).await?;
                    rows.push(vec![
                        p.to_string(),
                        lo.to_string(),
                        hi.to_string(),
                        (hi - lo).to_string(),
                    ]);
                }
                Ok(QueryResult::table(
                    vec![
                        "partisi".into(),
                        "earliest".into(),
                        "latest".into(),
                        "pesan".into(),
                    ],
                    rows,
                    self.limit,
                ))
            }
            "consume" => {
                let topic = need(0, "topic")?;
                self.consume(&topic, num(args, 1, 20usize)?, num(args, 2, 0i32)?)
                    .await
            }
            "produce" => {
                let topic = need(0, "topic")?;
                let value = need(1, "value")?;
                let key = args
                    .get(2)
                    .filter(|k| !k.is_empty())
                    .map(|k| k.as_bytes().to_vec());
                let partition = num(args, 3, 0i32)?;
                let pc = self.partition(&topic, partition).await?;
                let record = Record {
                    key,
                    value: Some(value.into_bytes()),
                    headers: Default::default(),
                    timestamp: chrono::Utc::now(),
                };
                let offsets = pc.produce(vec![record], Compression::NoCompression).await?;
                Ok(QueryResult::message(format!(
                    "Terkirim ke {topic}/{partition} di offset {}",
                    offsets.first().copied().unwrap_or_default()
                )))
            }
            "create-topic" => {
                let topic = need(0, "nama topic")?;
                let partitions = num(args, 1, 1i32)?;
                let replication = num(args, 2, 1i16)?;
                let ctl = self.client().await?.controller_client()?;
                ctl.create_topic(topic.clone(), partitions, replication, 5_000)
                    .await?;
                Ok(QueryResult::message(format!(
                    "Topic '{topic}' dibuat ({partitions} partisi)"
                )))
            }
            "delete-topic" => {
                let topic = need(0, "nama topic")?;
                let ctl = self.client().await?.controller_client()?;
                ctl.delete_topic(topic.clone(), 5_000).await?;
                Ok(QueryResult::message(format!("Topic '{topic}' dihapus")))
            }
            _ => bail!("perintah '{cmd}' tidak dikenal — {HELP}"),
        }
    }

    async fn disconnect(&self) {
        *self.client.lock().await = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "butuh pod kafka berjalan"]
    async fn live_roundtrip() {
        let (cfg, _) = crate::config::load().unwrap();
        let c = cfg.connections.iter().find(|c| c.kind == "kafka").unwrap();
        let d = Kafka::new(c, 100);
        d.ping().await.unwrap();
        let topic = format!("dbdeck-test-{}", std::process::id());
        d.execute(None, &format!("create-topic {topic} 1"))
            .await
            .unwrap();
        d.execute(None, &format!("produce {topic} 'hello world' k1"))
            .await
            .unwrap();
        let r = d
            .execute(None, &format!("consume {topic} 5"))
            .await
            .unwrap();
        assert_eq!(r.rows.last().unwrap()[3], "hello world");
        let props = d.properties(std::slice::from_ref(&topic)).await.unwrap();
        assert!(
            props[0]
                .rows
                .iter()
                .any(|(k, v)| k == "Pesan tersimpan" && v == "1")
        );
        d.properties(&[]).await.unwrap();
        let drop = d
            .script(std::slice::from_ref(&topic), ScriptKind::Drop)
            .await
            .unwrap();
        assert_eq!(drop.text, format!("delete-topic {topic}"));
        d.execute(None, &format!("delete-topic {topic}"))
            .await
            .unwrap();
    }
}
