//! Where spans are delivered. A sink sends one batch and says how it went; retrying, batching,
//! queueing and the breaker are `delivery`'s, so a sink is only the protocol. One generic HTTP
//! sink (`http`) speaks OTLP (protobuf or JSON), webhooks, ClickHouse, Elasticsearch and PostHog;
//! `s3`, `stdio`, `kafka` and `nats` are the others. Presets (`preset`) fill a vendor's url and
//! headers from the few fields it needs. Each destination is documented in docs/destinations.md.
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use otlp::{Log, Span};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{ByteSize, Dur, Secret};
use crate::net;

pub mod http;
#[cfg(feature = "kafka")]
pub mod kafka;
#[cfg(feature = "nats")]
pub mod nats;
pub mod preset;
pub mod s3;
pub mod stdio;
pub mod view;

pub use preset::{PresetInfo, presets};

/// The spans of one send. A retry sends the same batch with the same `key` (a destination that
/// honours `Idempotency-Key` takes it once).
#[derive(Clone, Debug)]
pub struct Batch {
    pub spans: Arc<Vec<Span>>,
    pub key: String,
    /// For an identity OTLP destination: the original request bytes, forwarded as sent.
    pub raw: Option<Bytes>,
    /// Headers of the request (`ingest.passthrough_headers`) sent with this batch.
    pub headers: Arc<Vec<(String, String)>>,
}

/// How a send went: the destination's status, or none (no connection, no answer in time), and
/// the wait it asked for (`Retry-After`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendOutcome {
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
    pub rejected: u64,
}

impl SendOutcome {
    pub fn status(status: u16) -> SendOutcome {
        SendOutcome {
            status: Some(status),
            retry_after: None,
            rejected: 0,
        }
    }
    pub fn none() -> SendOutcome {
        SendOutcome::default()
    }
}

pub type SendFuture<'a> = Pin<Box<dyn Future<Output = SendOutcome> + Send + 'a>>;

pub trait Sink: Send + Sync {
    fn send(&self, batch: Batch) -> SendFuture<'_>;

    /// Whether this sink can forward a request's original bytes of `encoding` unchanged (it is an
    /// OTLP sink of that encoding and the body fits its body limit).
    fn raw_ok(&self, _encoding: Encoding, _len: usize) -> bool {
        false
    }

    /// Whether this sink sends `Batch::headers` with each request (so requests with different
    /// passthrough headers must be separate batches with their own outcome and key).
    fn uses_headers(&self) -> bool {
        false
    }

    /// The pieces a batch is sent in, each one request that fits the destination (its
    /// `max_body`, or one message per span). A piece is retried and counted on its own. By
    /// default the batch is one piece.
    fn pieces(&self, spans: Vec<Span>) -> Vec<Vec<Span>> {
        vec![spans]
    }

    /// Sends log records (a destination with `logs: true`), with the request's passthrough
    /// headers. A sink with no logs endpoint answers 501.
    fn send_logs(
        &self,
        _logs: Arc<Vec<Log>>,
        _key: String,
        _headers: Arc<Vec<(String, String)>>,
    ) -> SendFuture<'_> {
        Box::pin(async { SendOutcome::status(501) })
    }

    /// The pieces a log batch is sent in, each one request that fits the destination (its
    /// `max_body`). Each piece is retried and counted on its own. By default one piece.
    fn log_pieces(&self, logs: Arc<Vec<Log>>) -> Vec<Arc<Vec<Log>>> {
        vec![logs]
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Otlp,
    Webhook,
    Stdout,
    File,
    Kafka,
    Nats,
    Clickhouse,
    Elasticsearch,
    Opensearch,
    Posthog,
    S3,
}

impl Kind {
    /// The fields (besides the common ones) this kind takes.
    fn params(self) -> &'static [&'static str] {
        match self {
            Kind::Otlp | Kind::Stdout => &[],
            Kind::Webhook => &["signing_secret"],
            Kind::File => &["path"],
            Kind::Kafka => &["brokers", "topic", "per", "max_message_bytes"],
            Kind::Nats => &["servers", "subject", "token"],
            Kind::Clickhouse => &["table", "database", "user", "password"],
            Kind::Elasticsearch | Kind::Opensearch => &["index", "user", "password", "api_key"],
            Kind::Posthog => &["api_key", "host"],
            Kind::S3 => &[
                "bucket",
                "region",
                "endpoint",
                "prefix",
                "access_key",
                "secret_key",
                "session_token",
                "path_style",
                "key",
                "identity",
                "role_arn",
                "token_file",
                "sts_endpoint",
                "metadata_url",
                "object_max_bytes",
                "object_max_age",
            ],
        }
    }

    /// Whether this kind sends to a `url`.
    fn has_url(self) -> bool {
        !matches!(
            self,
            Kind::Stdout | Kind::File | Kind::Kafka | Kind::Nats | Kind::S3
        )
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
    #[default]
    Protobuf,
    Json,
}

/// What a full queue does with the next span.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Overflow {
    /// Drops the oldest queued spans to make room: the newest data is kept.
    #[default]
    DropOldest,
    DropNewest,
    /// Ingest answers 429 (`RESOURCE_EXHAUSTED`) while the queue is nearly full: nothing is lost,
    /// and a slow destination slows its exporters.
    Block,
}

/// A destination's setting that is text, a number or a switch, kept as text, and never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Param(pub Secret);

impl std::fmt::Debug for Param {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<param>")
    }
}

impl<'de> Deserialize<'de> for Param {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Param, D::Error> {
        use serde::de::Error;
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::String(s) => Ok(Param(Secret::new(s))),
            serde_json::Value::Number(n) => Ok(Param(Secret::new(n.to_string()))),
            serde_json::Value::Bool(b) => Ok(Param(Secret::new(b.to_string()))),
            _ => Err(D::Error::custom("a text, a number or true/false")),
        }
    }
}

/// `tls:` of a webhook: a client certificate (mTLS) and the CA that signed the server's.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// PEM files: the client's certificate and its key (both or neither).
    #[serde(default)]
    pub client_cert: Option<String>,
    #[serde(default)]
    pub client_key: Option<String>,
    /// A PEM file of root certificates to trust besides the system's.
    #[serde(default)]
    pub ca: Option<String>,
}

impl DestinationConfig {
    /// Whether this destination names a TLS file: its sink reads the file when built, so a reload
    /// rebuilds it (a rotated file at the same path is not an unchanged destination).
    pub fn names_tls_file(&self) -> bool {
        self.tls
            .as_ref()
            .is_some_and(|t| t.ca.is_some() || t.client_cert.is_some() || t.client_key.is_some())
    }
}

/// One destination. Either a `kind` (with its fields) or a `preset` that fills the url and headers
/// from the few fields it needs (see `preset` and docs/destinations.md).
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DestinationConfig {
    /// Defaults to the preset's kind, else `otlp`.
    #[serde(default)]
    pub kind: Option<Kind>,
    #[serde(default)]
    pub preset: Option<String>,
    /// The endpoint (a preset's takes the url as its base).
    #[serde(default)]
    pub url: Option<String>,
    /// Sent with each request; they win over a preset's.
    #[serde(default)]
    pub headers: BTreeMap<String, Secret>,
    /// Reach private addresses and plain `http` (a collector in the cluster).
    #[serde(default)]
    pub allow_private: bool,
    /// Compress bodies (default: for `otlp`).
    #[serde(default)]
    pub gzip: Option<bool>,
    /// `ack: delivered` waits for this destination's 2xx before it answers 200.
    #[serde(default)]
    pub required: bool,
    /// Also receives the OTLP log records (`/v1/logs`), at `logs_url` or the traces url with
    /// `/v1/traces` replaced by `/v1/logs`.
    #[serde(default)]
    pub logs: bool,
    #[serde(default)]
    pub logs_url: Option<String>,
    /// `otlp`: protobuf or json (default: the preset's, else protobuf).
    #[serde(default)]
    pub encoding: Option<Encoding>,
    /// The most bytes a request holds: past it a batch is split in requests that fit.
    #[serde(default)]
    pub max_body: Option<ByteSize>,
    /// `webhook`: POST (default) or PUT.
    #[serde(default)]
    pub method: Option<String>,
    /// `webhook`: otlp_json | canonical | untrace. `stdout`: pretty | ndjson. `kafka`: otlp_proto | otlp_json.
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub tls: Option<TlsConfig>,
    /// Sends of this destination at once.
    #[serde(default = "in_flight")]
    pub max_in_flight: usize,
    /// The dialect spans are rewritten into for this destination (docs/routing.md); unset: the
    /// preset's, else none.
    #[serde(default)]
    pub map: Option<crate::map::Mapping>,
    #[serde(default)]
    pub batch: BatchConfig,
    #[serde(default)]
    pub retry: RetryConfig,
    #[serde(default)]
    pub queue: QueueConfig,
    #[serde(default)]
    pub breaker: BreakerConfig,
    /// Destinations that take this one's batches while its breaker is open.
    #[serde(default)]
    pub failover: Vec<String>,
    /// A destination that takes this one's batches when they are dropped (4xx, retries spent).
    #[serde(default)]
    pub dead_letter: Option<String>,
    /// Everything else: the fields of a preset or a kind (`region`, `api_key`, `bucket`, ...).
    #[serde(flatten)]
    pub params: BTreeMap<String, Param>,
}

fn in_flight() -> usize {
    4
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BatchConfig {
    /// Spans a send holds at most.
    #[serde(default = "max_spans")]
    pub max_spans: usize,
    /// Bytes of spans (as the queue counts them) a send holds at most; a span over it is sent alone.
    #[serde(default = "max_bytes")]
    pub max_bytes: ByteSize,
    /// How long a batch waits for more spans.
    #[serde(default = "linger")]
    pub linger: Dur,
}

fn max_spans() -> usize {
    512
}
fn max_bytes() -> ByteSize {
    ByteSize(1 << 20)
}
fn linger() -> Dur {
    Dur(Duration::from_millis(20))
}

impl Default for BatchConfig {
    fn default() -> Self {
        BatchConfig {
            max_spans: max_spans(),
            max_bytes: max_bytes(),
            linger: linger(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RetryConfig {
    /// Sends of a batch before its spans are dropped (counted `dropped_retries`).
    #[serde(default = "max_attempts")]
    pub max_attempts: u32,
    /// The longest a batch is retried, from its first send (none: only `max_attempts` counts).
    #[serde(default)]
    pub max_elapsed: Option<Dur>,
    /// The longest wait between two sends of a batch (a `Retry-After` is held to it too).
    #[serde(default = "max_backoff")]
    pub max_backoff: Dur,
    /// How long a send waits for its answer.
    #[serde(default = "timeout")]
    pub timeout: Dur,
}

fn max_attempts() -> u32 {
    5
}
fn max_backoff() -> Dur {
    Dur(Duration::from_secs(30))
}
fn timeout() -> Dur {
    Dur(Duration::from_secs(10))
}

impl Default for RetryConfig {
    fn default() -> Self {
        RetryConfig {
            max_attempts: max_attempts(),
            max_elapsed: None,
            max_backoff: max_backoff(),
            timeout: timeout(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct QueueConfig {
    /// Bytes queued for this destination: past it, `overflow` decides (counted `dropped_overflow`).
    #[serde(default = "queue_bytes")]
    pub max_bytes: ByteSize,
    #[serde(default)]
    pub overflow: Overflow,
}

fn queue_bytes() -> ByteSize {
    ByteSize(64 << 20)
}

impl Default for QueueConfig {
    fn default() -> Self {
        QueueConfig {
            max_bytes: queue_bytes(),
            overflow: Overflow::default(),
        }
    }
}

/// The circuit breaker of a destination.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BreakerConfig {
    /// Sends in a row that failed (no answer, 408, 5xx) before it opens.
    #[serde(default = "failures")]
    pub failures: u32,
    /// How long it stays open before one probe send.
    #[serde(default = "cooldown")]
    pub cooldown: Dur,
}

fn failures() -> u32 {
    5
}
fn cooldown() -> Dur {
    Dur(Duration::from_secs(30))
}

impl Default for BreakerConfig {
    fn default() -> Self {
        BreakerConfig {
            failures: failures(),
            cooldown: cooldown(),
        }
    }
}

/// What a destination sends to: its url and headers, presets put in.
#[derive(Debug)]
pub struct Target {
    pub url: String,
    pub headers: Vec<(String, Secret)>,
    /// The preset's message format (`slack`, `discord`, `pagerduty`), if it has one.
    pub format: Option<&'static str>,
    /// The preset takes protobuf only.
    pub protobuf_only: bool,
    pub max_body: Option<u64>,
}

impl DestinationConfig {
    pub fn kind(&self) -> Result<Kind> {
        if let Some(k) = self.kind {
            return Ok(k);
        }
        Ok(match &self.preset {
            Some(p) => preset::find(p)?.kind(),
            None => Kind::Otlp,
        })
    }

    /// The dialect spans are rewritten into.
    pub fn mapping(&self) -> crate::map::Mapping {
        let preset = || preset::find(self.preset.as_deref()?).ok().map(|p| p.map);
        self.map.or_else(preset).unwrap_or_default()
    }

    /// What an OTLP destination is sent.
    pub fn encoding(&self) -> Encoding {
        let preset = || Some(preset::find(self.preset.as_deref()?).ok()?.encoding);
        self.encoding.or_else(preset).unwrap_or_default()
    }

    /// A field of the preset or kind, if set.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.get(name).map(|p| p.0.expose())
    }

    pub fn need(&self, name: &str) -> Result<&str> {
        self.param(name)
            .with_context(|| format!("`{name}` is needed"))
    }

    pub fn gzip(&self) -> bool {
        self.gzip.unwrap_or(matches!(self.kind(), Ok(Kind::Otlp)))
    }

    /// The url and headers this destination sends with.
    pub fn target(&self) -> Result<Target> {
        let mut t = match &self.preset {
            Some(p) => preset::resolve(p, self)?,
            None if self.kind()? == Kind::Posthog && self.url.is_none() => Target {
                url: format!(
                    "{}/batch/",
                    self.param("host")
                        .unwrap_or("https://us.i.posthog.com")
                        .trim_end_matches('/')
                ),
                headers: vec![],
                format: None,
                protobuf_only: false,
                max_body: None,
            },
            None => Target {
                url: self.url.clone().context("`url` or `preset`")?,
                headers: vec![],
                format: None,
                protobuf_only: false,
                max_body: None,
            },
        };
        // (the operator's headers win over a preset's)
        for (k, v) in &self.headers {
            t.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(k));
            t.headers.push((k.clone(), v.clone()));
        }
        Ok(t)
    }

    /// Where this destination's log records go (when `logs` is set).
    pub fn logs_target(&self) -> Result<String> {
        if let Some(u) = &self.logs_url {
            return Ok(u.clone());
        }
        let t = self.target()?.url;
        match t.strip_suffix("/v1/traces") {
            Some(base) => Ok(format!("{base}/v1/logs")),
            None => bail!("`logs: true` needs `logs_url` (the url does not end in /v1/traces)"),
        }
    }

    /// What does not hold for this destination.
    pub fn check(&self) -> Result<()> {
        if self.logs {
            if let Ok(k) = self.kind() {
                ensure!(k.has_url(), "logs: only OTLP destinations take logs");
            }
            net::url_allowed(&self.logs_target()?, self.allow_private)?;
        }
        ensure!(
            self.retry.max_attempts >= 1,
            "retry.max_attempts: at least 1"
        );
        ensure!(self.batch.max_spans >= 1, "batch.max_spans: at least 1");
        ensure!(self.batch.max_bytes.0 >= 1, "batch.max_bytes: at least 1");
        ensure!(self.queue.max_bytes.0 >= 1, "queue.max_bytes: at least 1");
        ensure!(self.max_in_flight >= 1, "max_in_flight: at least 1");
        ensure!(self.breaker.failures >= 1, "breaker.failures: at least 1");
        ensure!(
            self.max_body.is_none_or(|b| b.0 >= 1),
            "max_body: at least 1"
        );
        let kind = self.kind()?;
        self.check_params(kind)?;
        if let Some(m) = &self.method {
            ensure!(
                kind == Kind::Webhook && matches!(m.as_str(), "POST" | "PUT"),
                "method: POST or PUT, on a webhook"
            );
        }
        if self.tls.is_some() {
            ensure!(kind == Kind::Webhook, "tls: on a webhook");
        }
        if let Some(t) = &self.tls {
            ensure!(
                t.client_cert.is_some() == t.client_key.is_some(),
                "tls: client_cert and client_key go together"
            );
        }
        match kind {
            k if k.has_url() => {
                let t = self.target()?;
                net::url_allowed(&t.url, self.allow_private)?;
                for (h, _) in &t.headers {
                    if reqwest::header::HeaderName::try_from(h.as_str()).is_err() {
                        bail!("headers: {h:?} is no header's name");
                    }
                }
                let sink = http::HttpSink::new(self)?;
                ensure!(
                    !self.logs || sink.takes_logs(),
                    "logs: only OTLP destinations take logs"
                );
            }
            _ => {
                ensure!(!self.logs, "logs: only OTLP destinations take logs");
                build(self).map(drop)?;
            }
        }
        Ok(())
    }

    /// Fields no preset or kind takes are a typo, refused.
    fn check_params(&self, kind: Kind) -> Result<()> {
        let mut known: BTreeSet<&str> = kind.params().iter().copied().collect();
        if let Some(p) = &self.preset {
            let p = preset::find(p)?;
            known.extend(p.required.iter().chain(p.optional));
        }
        for k in self.params.keys() {
            ensure!(
                known.contains(k.as_str()),
                "unknown field `{k}` for {}",
                match &self.preset {
                    Some(p) => format!("preset {p}"),
                    None => format!("kind {kind:?}").to_lowercase(),
                }
            );
        }
        Ok(())
    }
}

/// The destinations `failover` and `dead_letter` lead to from `name`, one after another.
pub fn behind(all: &BTreeMap<String, DestinationConfig>, name: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut todo = vec![name];
    while let Some(d) = todo.pop().and_then(|n| all.get(n)) {
        let next = d.failover.iter().chain(&d.dead_letter);
        todo.extend(
            next.filter(|n| seen.insert((*n).clone()))
                .map(String::as_str),
        );
    }
    seen
}

/// What does not hold across destinations: `failover` and `dead_letter` name other destinations,
/// and following them never comes back to where it began.
pub fn check_links(all: &BTreeMap<String, DestinationConfig>) -> Result<()> {
    for (name, d) in all {
        for to in d.failover.iter().chain(&d.dead_letter) {
            ensure!(
                to != name,
                "destinations.{name}: failover or dead_letter names itself"
            );
            ensure!(
                all.contains_key(to),
                "destinations.{name}: failover or dead_letter names {to:?}, which is no destination"
            );
        }
        ensure!(
            !behind(all, name).contains(name),
            "destinations.{name}: failover or dead_letter lead back to it"
        );
    }
    Ok(())
}

/// The sink a destination's config describes.
pub fn build(cfg: &DestinationConfig) -> Result<Arc<dyn Sink>> {
    match cfg.kind()? {
        Kind::Otlp
        | Kind::Webhook
        | Kind::Clickhouse
        | Kind::Elasticsearch
        | Kind::Opensearch
        | Kind::Posthog => Ok(Arc::new(http::HttpSink::new(cfg)?)),
        Kind::Stdout | Kind::File => Ok(Arc::new(stdio::StdioSink::new(cfg)?)),
        Kind::S3 => Ok(Arc::new(s3::S3Sink::new(cfg)?)),
        #[cfg(feature = "kafka")]
        Kind::Kafka => Ok(Arc::new(kafka::KafkaSink::new(cfg)?)),
        #[cfg(feature = "nats")]
        Kind::Nats => Ok(Arc::new(nats::NatsSink::new(cfg)?)),
        #[cfg(not(feature = "kafka"))]
        Kind::Kafka => bail!("kind kafka: this build has no Kafka (build with --features kafka)"),
        #[cfg(not(feature = "nats"))]
        Kind::Nats => bail!("kind nats: this build has no NATS (build with --features nats)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(j: serde_json::Value) -> BTreeMap<String, DestinationConfig> {
        serde_json::from_value(j).unwrap()
    }

    /// Why: `logs: true` on a destination that cannot take log records answered 501 for every
    /// batch, forever; it is refused when the config loads.
    #[test]
    fn logs_need_an_otlp_destination() {
        let d = |j: serde_json::Value| -> DestinationConfig { serde_json::from_value(j).unwrap() };
        let url = "http://x.example.com/v1/traces";
        let ok = d(serde_json::json!({"url": url, "allow_private": true, "logs": true}));
        assert!(ok.check().is_ok());
        for bad in [
            serde_json::json!({"url": url, "allow_private": true, "logs": true, "kind": "webhook", "format": "canonical", "logs_url": url}),
            serde_json::json!({"kind": "stdout", "logs": true, "url": "http://x"}),
        ] {
            let e = d(bad.clone()).check().unwrap_err().to_string();
            assert!(e.contains("only OTLP destinations take logs"), "{bad}: {e}");
        }
    }

    /// Why: spans sent round a loop of failovers would never end; a name that is none would lose them.
    #[test]
    fn failover_and_dead_letter_name_other_destinations_and_never_loop() {
        let d = |extra: serde_json::Value| {
            let mut j = serde_json::json!({"url": "https://x.example.com"});
            j.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            j
        };
        let ok = all(
            serde_json::json!({"a": d(serde_json::json!({"failover": ["b"], "dead_letter": "c"})), "b": d(serde_json::json!({"dead_letter": "c"})), "c": d(serde_json::json!({}))}),
        );
        assert!(check_links(&ok).is_ok());
        for bad in [
            serde_json::json!({"a": d(serde_json::json!({"failover": ["a"]}))}),
            serde_json::json!({"a": d(serde_json::json!({"failover": ["zzz"]}))}),
            serde_json::json!({"a": d(serde_json::json!({"failover": ["b"]})), "b": d(serde_json::json!({"dead_letter": "a"}))}),
            serde_json::json!({"a": d(serde_json::json!({"dead_letter": "b"})), "b": d(serde_json::json!({"failover": ["c"]})), "c": d(serde_json::json!({"failover": ["a"]}))}),
        ] {
            assert!(check_links(&all(bad.clone())).is_err(), "{bad}");
        }
    }

    /// Why: a preset whose reader wants a dialect maps spans into it unless the operator says
    /// otherwise (`map: none` included); a destination without one sends spans as received.
    #[test]
    fn a_presets_map_is_the_default_and_the_operators_wins() {
        use crate::map::Mapping;
        let map = |j: serde_json::Value| {
            serde_json::from_value::<DestinationConfig>(j)
                .unwrap()
                .mapping()
        };
        let rd = serde_json::json!({"preset": "raindrop", "api_key": "k"});
        assert_eq!(map(rd.clone()), Mapping::Genai137);
        for (own, want) in [("none", Mapping::None), ("genai_only", Mapping::GenaiOnly)] {
            let mut j = rd.clone();
            j["map"] = own.into();
            assert_eq!(map(j), want, "{own}");
        }
        assert_eq!(
            map(serde_json::json!({"preset": "langfuse", "public_key": "a", "secret_key": "b"})),
            Mapping::None
        );
        assert_eq!(
            map(serde_json::json!({"url": "https://x.example.com", "map": "langfuse"})),
            Mapping::Langfuse
        );
    }

    /// Why: a typo in a destination's field must stop the router at its config, not send nothing.
    #[test]
    fn a_kind_takes_its_own_fields_only() {
        let check = |j: serde_json::Value| {
            serde_json::from_value::<DestinationConfig>(j)
                .unwrap()
                .check()
        };
        assert!(check(serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "a", "secret_key": "s", "prefix": "p"})).is_ok());
        assert!(check(serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "a", "secret_key": "s", "bukcet": "x"})).is_err());
        assert!(check(serde_json::json!({"kind": "stdout", "path": "/x"})).is_err());
        assert!(check(serde_json::json!({"kind": "posthog", "api_key": "k"})).is_ok());
        assert!(
            check(serde_json::json!({"url": "https://x.example.com", "method": "PUT"})).is_err(),
            "method is a webhook's"
        );
        assert!(check(serde_json::json!({"kind": "webhook", "url": "https://x.example.com", "method": "DELETE"})).is_err());
        assert!(check(serde_json::json!({"kind": "webhook", "url": "https://x.example.com", "tls": {"client_cert": "/c.pem"}})).is_err());
        assert!(check(serde_json::json!({"kind": "clickhouse", "url": "https://x.example.com", "table": "a; DROP TABLE x"})).is_err());
        assert!(
            serde_json::from_value::<DestinationConfig>(
                serde_json::json!({"url": "u", "queue": {"overflow": "sideways"}})
            )
            .is_err()
        );
    }
}
