use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rskafka::BackoffConfig;
use rskafka::client::partition::{Compression, OffsetAt, PartitionClient, UnknownTopicHandling};
use rskafka::client::{Client, ClientBuilder};
use rskafka::record::Record;
use tokio::sync::Mutex;

use super::{Driver, with_timeout};
use crate::completion::{Candidate, Kind, Syntax};
use crate::config::{Connection, TlsMode};
use crate::model::{ActionSpec, Node, NodeKind, Preview, PropSection, QueryResult, ScriptKind};

pub struct Kafka {
    brokers: Vec<String>,
    tls: TlsMode,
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
        // With several brokers `auto` follows the first one.
        let tls = match c.tls {
            TlsMode::Auto => {
                let host = brokers
                    .first()
                    .and_then(|b| b.rsplit_once(':').map(|(h, _)| h.to_string()))
                    .unwrap_or_else(|| c.host.clone());
                if crate::config::is_local_host(&host) {
                    TlsMode::Off
                } else {
                    TlsMode::Verify
                }
            }
            m => m,
        };
        Self {
            brokers,
            tls,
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
        let mut builder = ClientBuilder::new(self.brokers.clone())
            .client_id("dbdeck")
            .backoff_config(backoff);
        if self.tls != TlsMode::Off {
            builder = builder.tls_config(crate::tls::client_config(self.tls)?);
        }
        let client = with_timeout("Kafka", async { Ok(builder.build().await?) }).await?;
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
                .with_context(|| format!("topic '{topic}' partition {partition}"))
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
        r.message = format!("{} — partition {partition}, offset {lo}..{hi}", r.message);
        Ok(r)
    }
}

const HELP: &str = "Kafka commands: topics | describe <topic> | consume <topic> [count] [partition] | \
                    produce <topic> <value> [key] [partition] | create-topic <name> [partitions] [replication] | \
                    delete-topic <name>";

fn num<T: std::str::FromStr>(args: &[String], i: usize, default: T) -> Result<T> {
    match args.get(i) {
        Some(s) => s
            .parse()
            .map_err(|_| anyhow::anyhow!("'{s}' is not a number")),
        None => Ok(default),
    }
}

#[async_trait]
impl Driver for Kafka {
    fn snippets(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("List topics", "topics"),
            ("Describe a topic", "describe my-topic"),
            ("Read 20 messages", "consume my-topic 20"),
            ("Send a message", "produce my-topic \"hello\" key-1"),
            ("Create a topic", "create-topic my-topic 3 1"),
        ]
    }

    fn context_label(&self) -> Option<&'static str> {
        None
    }

    fn builtin_actions(&self) -> Vec<ActionSpec> {
        vec![
            ActionSpec::query(
                "List topics",
                "Every topic with its partition count",
                "topics",
            ),
            ActionSpec::query(
                "Topic details",
                "Offsets of every partition",
                "describe {{topic}}",
            ),
            ActionSpec::query(
                "Read latest messages",
                "consume the last 50 messages from partition 0",
                "consume {{topic}} 50",
            ),
            ActionSpec::query(
                "Send message",
                "produce to partition 0",
                "produce {{topic}} {{value}}",
            )
            .toast(),
            ActionSpec::query(
                "Create topic",
                "create-topic with a given partition count (replication 1)",
                "create-topic {{topic}} {{partitions}}",
            )
            .toast(),
            ActionSpec::query("Delete topic", "delete-topic", "delete-topic {{topic}}")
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
                        .detail(format!("{} partitions", parts.len()))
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
                        Ok((lo, hi)) => format!("offset {lo}..{hi} ({} messages)", hi - lo),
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
            bail!("no script available for this object")
        };
        let t = shell_words::quote(topic);
        let text = match kind {
            ScriptKind::Select => format!("consume {t} 50"),
            ScriptKind::Insert => format!("produce {t} '<value>' '<key>'"),
            ScriptKind::Drop => format!("delete-topic {t}"),
            _ => bail!("script {} is not available for a topic", kind.label()),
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
                            ("Topics".into(), topics.len().to_string()),
                        ],
                    ),
                    PropSection::table(
                        "Topic",
                        QueryResult::table(
                            vec!["topic".into(), "partitions".into()],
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
                    .context("topic not found")?;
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
                            ("Name".into(), topic.clone()),
                            ("Partitions".into(), parts.len().to_string()),
                            ("Stored messages".into(), total.to_string()),
                        ],
                    ),
                    PropSection::table(
                        "Partitions",
                        QueryResult::table(
                            ["partition", "first_offset", "end_offset", "messages"]
                                .map(String::from)
                                .to_vec(),
                            rows,
                            self.limit,
                        ),
                    ),
                ]
            }
            _ => bail!("no properties for this object"),
        })
    }

    fn syntax(&self) -> Syntax {
        Syntax::Kafka
    }

    async fn completions(&self, _database: Option<&str>) -> Result<Vec<Candidate>> {
        Ok(self
            .topics()
            .await?
            .into_iter()
            .map(|(t, parts)| {
                Candidate::new(t, Kind::Topic).detail(format!("{} partitions", parts.len()))
            })
            .collect())
    }

    async fn execute(&self, _database: Option<&str>, text: &str) -> Result<QueryResult> {
        let args = shell_words::split(text.trim()).context("unbalanced quotes")?;
        let Some((cmd, args)) = args.split_first() else {
            bail!(HELP)
        };
        let need = |i: usize, what: &str| -> Result<String> {
            args.get(i)
                .cloned()
                .with_context(|| format!("{what} is missing — {HELP}"))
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
                    vec!["topic".into(), "partitions".into()],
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
                    .with_context(|| format!("topic '{topic}' does not exist"))?;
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
                        "partition".into(),
                        "earliest".into(),
                        "latest".into(),
                        "messages".into(),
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
                    "Sent to {topic}/{partition} at offset {}",
                    offsets.first().copied().unwrap_or_default()
                )))
            }
            "create-topic" => {
                let topic = need(0, "topic name")?;
                let partitions = num(args, 1, 1i32)?;
                let replication = num(args, 2, 1i16)?;
                let ctl = self.client().await?.controller_client()?;
                ctl.create_topic(topic.clone(), partitions, replication, 5_000)
                    .await?;
                Ok(QueryResult::message(format!(
                    "Topic '{topic}' created ({partitions} partitions)"
                )))
            }
            "delete-topic" => {
                let topic = need(0, "topic name")?;
                let ctl = self.client().await?.controller_client()?;
                ctl.delete_topic(topic.clone(), 5_000).await?;
                Ok(QueryResult::message(format!("Topic '{topic}' deleted")))
            }
            _ => bail!("unknown command '{cmd}' — {HELP}"),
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
    #[ignore = "needs the kafka pod running"]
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
        let words = d.completions(None).await.unwrap();
        assert!(
            words
                .iter()
                .any(|c| c.word == topic && c.kind == Kind::Topic)
        );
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
                .any(|(k, v)| k == "Stored messages" && v == "1")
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
