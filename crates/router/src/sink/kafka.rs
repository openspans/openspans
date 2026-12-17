//! `kafka` (feature `kafka`, the pure-Rust `rskafka`): the spans of a batch as records of a topic,
//! the key a trace's id (so a trace stays in one partition, in order), the value OTLP protobuf or
//! JSON, a record per span or per batch.
use anyhow::{Context, Result, bail};
use otlp::Span;
use rskafka::client::partition::{Compression, PartitionClient, UnknownTopicHandling};
use rskafka::client::{Client, ClientBuilder};
use rskafka::record::Record;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex;

use super::{Batch, DestinationConfig, SendFuture, SendOutcome, Sink};

pub struct KafkaSink {
    brokers: Vec<String>,
    topic: String,
    json: bool,
    per_span: bool,
    timeout: std::time::Duration,
    max_message_bytes: usize,
    partitions: Mutex<Option<Arc<Vec<PartitionClient>>>>,
    /// The partition count of the cached clients (0 when unknown), readable without awaiting.
    partition_count: AtomicUsize,
}

/// The (key, value) of each record of `spans`.
pub fn records(spans: &[Span], json: bool, per_span: bool) -> Vec<(Vec<u8>, Vec<u8>)> {
    let enc = |s: &[Span]| match json {
        true => otlp::encode_spans_json(s),
        false => otlp::encode_spans(s),
    };
    match per_span {
        true => spans
            .iter()
            .map(|s| (s.trace_id.to_vec(), enc(std::slice::from_ref(s))))
            .collect(),
        false => (spans.first())
            .map(|f| vec![(f.trace_id.to_vec(), enc(spans))])
            .unwrap_or_default(),
    }
}

/// `items` in order, in groups of at most `max` bytes by `size` (one over it is a group alone).
pub fn chunk_by_size<T>(items: Vec<T>, size: impl Fn(&T) -> usize, max: usize) -> Vec<Vec<T>> {
    let mut out: Vec<Vec<T>> = vec![];
    let mut bytes = 0;
    for item in items {
        let n = size(&item);
        match out.last_mut() {
            Some(last) if bytes + n <= max => {
                last.push(item);
                bytes += n;
            }
            _ => {
                out.push(vec![item]);
                bytes = n;
            }
        }
    }
    out
}

/// The partition of a key among `n`.
pub fn partition_of(key: &[u8], n: usize) -> usize {
    let head: [u8; 4] = key
        .get(..4)
        .and_then(|k| k.try_into().ok())
        .unwrap_or_default();
    u32::from_be_bytes(head) as usize % n.max(1)
}

impl KafkaSink {
    pub fn new(cfg: &DestinationConfig) -> Result<KafkaSink> {
        let brokers: Vec<String> = (cfg
            .need("brokers")?
            .split(',')
            .map(|b| b.trim().to_string()))
        .filter(|b| !b.is_empty())
        .collect();
        if brokers.is_empty() {
            bail!("brokers: host:port, comma separated");
        }
        crate::net::servers_allowed(&brokers.join(","), 9092, cfg.allow_private)
            .context("brokers")?;
        let json = match cfg.format.as_deref() {
            None | Some("otlp_proto") => false,
            Some("otlp_json") => true,
            Some(f) => bail!("format {f:?} is none of otlp_proto, otlp_json"),
        };
        let per_span = match cfg.param("per") {
            None | Some("span") => true,
            Some("batch") => false,
            Some(p) => bail!("per {p:?} is none of span, batch"),
        };
        Ok(KafkaSink {
            brokers,
            topic: cfg.need("topic")?.to_string(),
            json,
            per_span,
            timeout: cfg.retry.timeout.0,
            max_message_bytes: match cfg.param("max_message_bytes") {
                None => 900_000,
                Some(m) => m.parse().context("max_message_bytes: a number")?,
            },
            partitions: Mutex::new(None),
            partition_count: AtomicUsize::new(0),
        })
    }

    /// Pretend the topic has `n` partitions, as after the first metadata lookup (for tests that
    /// have no broker).
    #[doc(hidden)]
    pub fn assume_partitions(&self, n: usize) {
        self.partition_count.store(n, Ordering::Relaxed);
    }

    /// The partitions' clients, built from the cluster's metadata on first use (and again after
    /// a produce failed: a leader moved, or partitions were added).
    async fn clients(&self) -> Result<Arc<Vec<PartitionClient>>> {
        let mut held = self.partitions.lock().await;
        if let Some(c) = &*held {
            return Ok(c.clone());
        }
        let client: Client = ClientBuilder::new(self.brokers.clone()).build().await?;
        let topics = client.list_topics().await?;
        let topic = topics
            .iter()
            .find(|t| t.name == self.topic)
            .with_context(|| format!("topic {:?} does not exist", self.topic))?;
        let mut out = vec![];
        for p in &topic.partitions {
            out.push(
                client
                    .partition_client(self.topic.clone(), *p, UnknownTopicHandling::Error)
                    .await?,
            );
        }
        self.partition_count.store(out.len(), Ordering::Relaxed);
        let out = Arc::new(out);
        *held = Some(out.clone());
        Ok(out)
    }

    async fn produce(&self, batch: Batch) -> Result<()> {
        let clients = self.clients().await?;
        let mut by_partition: BTreeMap<usize, Vec<Record>> = BTreeMap::new();
        for (key, value) in records(&batch.spans, self.json, self.per_span) {
            let p = partition_of(&key, clients.len());
            by_partition.entry(p).or_default().push(Record {
                key: Some(key),
                value: Some(value),
                headers: BTreeMap::new(),
                timestamp: chrono::DateTime::from_timestamp_millis(
                    super::view::now_ns() as i64 / 1_000_000,
                )
                .unwrap_or_default(),
            });
        }
        for (p, recs) in by_partition {
            let size = |r: &Record| {
                r.key.as_ref().map_or(0, Vec::len) + r.value.as_ref().map_or(0, Vec::len) + 32
            };
            for chunk in chunk_by_size(recs, size, self.max_message_bytes) {
                if let Err(e) = clients[p].produce(chunk, Compression::NoCompression).await {
                    // (the next attempt asks the cluster again)
                    *self.partitions.lock().await = None;
                    self.partition_count.store(0, Ordering::Relaxed);
                    return Err(e.into());
                }
            }
        }
        Ok(())
    }
}

impl Sink for KafkaSink {
    fn pieces(&self, spans: Vec<Span>) -> Vec<Vec<Span>> {
        if !self.per_span || spans.len() < 2 {
            return vec![spans];
        }
        // One piece per produce call: spans group by partition, the unit `produce` uses, in
        // arrival order, then split by size. Without cached metadata the batch stays whole.
        let n = self.partition_count.load(Ordering::Relaxed);
        if n == 0 {
            return vec![spans];
        }
        let mut by_partition: BTreeMap<usize, Vec<(Span, usize)>> = BTreeMap::new();
        for span in spans {
            let one = std::slice::from_ref(&span);
            let size = 48
                + if self.json {
                    otlp::encode_spans_json(one).len()
                } else {
                    otlp::encode_spans(one).len()
                };
            by_partition
                .entry(partition_of(&span.trace_id[..], n))
                .or_default()
                .push((span, size));
        }
        by_partition
            .into_values()
            .flat_map(|group| chunk_by_size(group, |(_, size)| *size, self.max_message_bytes))
            .map(|chunk| chunk.into_iter().map(|(span, _)| span).collect())
            .collect()
    }

    fn send(&self, batch: Batch) -> SendFuture<'_> {
        Box::pin(async move {
            match tokio::time::timeout(self.timeout, self.produce(batch)).await {
                Ok(Ok(())) => SendOutcome::status(200),
                _ => SendOutcome::none(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(n: u8) -> Span {
        Span {
            trace_id: [n; 16],
            span_id: [n; 8],
            name: "s".into(),
            ..Span::default()
        }
    }

    /// Why: a trace's spans share a key, so they share a partition and keep their order; the value
    /// is what an OTLP consumer decodes.
    #[test]
    fn records_are_keyed_by_trace_id_and_hold_otlp() {
        let spans = vec![span(1), span(1), span(2)];
        let r = records(&spans, false, true);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].0, [1; 16]);
        assert_eq!(partition_of(&r[0].0, 7), partition_of(&r[1].0, 7));
        assert_eq!(
            otlp::decode_protobuf::<Span>(&r[2].1).unwrap().records,
            [span(2)]
        );
        let j = records(&spans, true, true);
        assert_eq!(
            otlp::decode_json::<Span>(&j[0].1).unwrap().records,
            [span(1)]
        );
        let b = records(&spans, false, false);
        assert_eq!(b.len(), 1);
        assert_eq!(
            otlp::decode_protobuf::<Span>(&b[0].1).unwrap().records,
            spans
        );
        assert!(records(&[], false, false).is_empty());
        assert_eq!(partition_of(&[255; 16], 3), (u32::MAX as usize) % 3);
        assert_eq!(partition_of(&[], 0), 0);
    }

    /// Why: a broker refuses a produce request over its `message.max.bytes`: records go in calls of
    /// at most `max` bytes, in order, none lost, and a record over it travels alone.
    #[test]
    fn records_are_chunked_by_size() {
        let sizes = [400usize, 400, 400, 1500, 10, 10];
        let c = chunk_by_size(sizes.to_vec(), |s| *s, 1000);
        assert_eq!(c, vec![vec![400, 400], vec![400], vec![1500], vec![10, 10]]);
        assert_eq!(c.concat(), sizes);
        assert!(chunk_by_size(Vec::<usize>::new(), |s| *s, 10).is_empty());
        assert_eq!(chunk_by_size(vec![5, 5], |s| *s, 0), vec![vec![5], vec![5]]);
    }

    #[test]
    fn max_message_bytes_is_a_number() {
        let ok = |m: &str| {
            KafkaSink::new(&serde_json::from_value(serde_json::json!({"kind": "kafka", "brokers": "1.1.1.1:9092", "topic": "t", "max_message_bytes": m})).unwrap())
        };
        assert_eq!(ok("5000").unwrap().max_message_bytes, 5000);
        assert!(ok("lots").is_err());
    }

    /// Why: a broker list is a list of places the router connects to: a private or loopback one is
    /// refused (SSRF) unless `allow_private`.
    #[test]
    fn private_brokers_are_refused_unless_allowed() {
        let ok = |j: serde_json::Value| KafkaSink::new(&serde_json::from_value(j).unwrap());
        for b in [
            "127.0.0.1:9092",
            "1.1.1.1:9092,10.0.0.5:9092",
            "localhost:9092",
            "169.254.169.254:80",
        ] {
            assert!(
                ok(serde_json::json!({"kind": "kafka", "brokers": b, "topic": "t"})).is_err(),
                "{b}"
            );
        }
        assert!(ok(serde_json::json!({"kind": "kafka", "brokers": "127.0.0.1:9092", "topic": "t", "allow_private": true})).is_ok());
    }

    /// Why: a piece is one produce call with its own retry: a size split stays a separate piece,
    /// and spans of other partitions are never in it, so an acknowledged piece is not resent.
    #[test]
    fn kafka_chunks_have_independent_retry_boundaries() {
        let cfg = serde_json::from_value(serde_json::json!({
            "kind":"kafka","brokers":"1.1.1.1:9092","topic":"t","max_message_bytes":"100"
        }))
        .unwrap();
        let mut sink = KafkaSink::new(&cfg).unwrap();
        sink.partition_count.store(2, Ordering::Relaxed);
        assert_eq!(sink.pieces(vec![span(1), span(1)]).len(), 2);
        sink.max_message_bytes = 900_000;
        // span(1) and span(2) hash to partitions 1 and 0 of 2: pieces come in partition order
        assert_eq!(
            sink.pieces(vec![span(1), span(2), span(1)]),
            vec![vec![span(2)], vec![span(1), span(1)]]
        );
        sink.per_span = false;
        assert_eq!(sink.pieces(vec![span(1), span(2)]).len(), 1);
    }

    /// Why: interleaved traces must not become one produce call per span. Pieces are the unit of a
    /// produce call, so they group by partition (as `produce` does): 512 spans of 100 interleaved
    /// traces over 3 known partitions make at most 3 pieces, each partition's spans in arrival order.
    #[test]
    fn interleaved_traces_group_into_one_piece_per_partition() {
        let cfg = serde_json::from_value(serde_json::json!({
            "kind":"kafka","brokers":"1.1.1.1:9092","topic":"t"
        }))
        .unwrap();
        let sink = KafkaSink::new(&cfg).unwrap();
        let spans: Vec<Span> = (0..512u32)
            .map(|i| {
                let mut s = span(0);
                s.trace_id[..4].copy_from_slice(&(i % 100).to_be_bytes());
                s.span_id = (i as u64).to_be_bytes();
                s
            })
            .collect();
        // partitions unknown: the whole batch is one piece
        assert_eq!(sink.pieces(spans.clone()).len(), 1);
        sink.partition_count.store(3, Ordering::Relaxed);
        let pieces = sink.pieces(spans.clone());
        assert!(pieces.len() <= 3, "{} pieces", pieces.len());
        assert_eq!(pieces.iter().map(Vec::len).sum::<usize>(), 512);
        for piece in &pieces {
            let p = partition_of(&piece[0].trace_id, 3);
            assert!(piece.iter().all(|s| partition_of(&s.trace_id, 3) == p));
            assert!(piece.windows(2).all(|w| w[0].span_id < w[1].span_id));
        }
    }

    #[test]
    fn config_needs_brokers_and_a_topic() {
        let ok = |j: serde_json::Value| KafkaSink::new(&serde_json::from_value(j).unwrap());
        assert!(
            ok(serde_json::json!({"kind": "kafka", "brokers": "1.1.1.1:9092, 1.0.0.1:9092", "topic": "t"}))
                .is_ok()
        );
        for bad in [
            serde_json::json!({"kind": "kafka", "topic": "t"}),
            serde_json::json!({"kind": "kafka", "brokers": "1.1.1.1:9092"}),
            serde_json::json!({"kind": "kafka", "brokers": " , ", "topic": "t"}),
            serde_json::json!({"kind": "kafka", "brokers": "1.1.1.1:9092", "topic": "t", "format": "avro"}),
            serde_json::json!({"kind": "kafka", "brokers": "1.1.1.1:9092", "topic": "t", "per": "day"}),
        ] {
            assert!(ok(bad.clone()).is_err(), "{bad}");
        }
    }
}
