//! The HTTP sink: one request per batch (or per span, for chat messages), its body the batch
//! encoded as `Format` says. OTLP (protobuf or JSON), webhooks (signed, mTLS), ClickHouse,
//! Elasticsearch and OpenSearch, PostHog, Slack, Discord and PagerDuty differ only in `Format`.
use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use otlp::{Log, Span};
use serde_json::{Value as Json, json};
use sha2::Sha256;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use super::view::{self, Gen, canonical, hex, latency_seconds, timestamp};
use super::{Batch, DestinationConfig, Encoding, Kind, SendFuture, SendOutcome, Sink};
use crate::config::Secret;
use crate::net;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Format {
    OtlpProtobuf,
    OtlpJson,
    /// `{"spans": [canonical…]}`.
    Canonical,
    /// `{"traces": [{"trace_id", "spans": [canonical…]}]}`: the batch grouped by trace.
    Untrace,
    Slack,
    Discord,
    PagerDuty {
        routing_key: String,
    },
    /// Rows of the OpenTelemetry collector's `otel_traces` table, as JSONEachRow.
    ClickHouse,
    /// `_bulk` NDJSON into `index` (`{date}` is the span's day).
    Bulk {
        index: String,
    },
    PostHog {
        api_key: String,
    },
}

impl Format {
    /// A message of its own per span (so a piece is a span).
    fn per_span(&self) -> bool {
        matches!(
            self,
            Format::Slack | Format::Discord | Format::PagerDuty { .. }
        )
    }

    fn content_type(&self) -> &'static str {
        match self {
            Format::OtlpProtobuf => "application/x-protobuf",
            Format::ClickHouse | Format::Bulk { .. } => "application/x-ndjson",
            _ => "application/json",
        }
    }

    pub fn encode(&self, spans: &[Span]) -> Vec<u8> {
        let json = |j: Json| serde_json::to_vec(&j).expect("a JSON value");
        match self {
            Format::OtlpProtobuf => otlp::encode_spans(spans),
            Format::OtlpJson => otlp::encode_spans_json(spans),
            Format::Canonical => {
                json(json!({ "spans": spans.iter().map(canonical).collect::<Vec<_>>() }))
            }
            Format::Untrace => {
                let mut traces: Vec<(String, Vec<Json>)> = vec![];
                for s in spans {
                    let id = hex(&s.trace_id);
                    match traces.iter_mut().find(|t| t.0 == id) {
                        Some(t) => t.1.push(canonical(s)),
                        None => traces.push((id, vec![canonical(s)])),
                    }
                }
                let traces: Vec<Json> = (traces.into_iter())
                    .map(|(id, spans)| json!({ "trace_id": id, "spans": spans }))
                    .collect();
                json(json!({ "source": "openspans", "traces": traces }))
            }
            Format::Slack => {
                json(json!({ "text": spans.iter().map(view::line).collect::<Vec<_>>().join("\n") }))
            }
            Format::Discord => {
                let text: String = (spans.iter().map(view::line).collect::<Vec<_>>().join("\n"))
                    .chars()
                    .take(2000)
                    .collect();
                json(json!({ "content": text }))
            }
            Format::PagerDuty { routing_key } => {
                let events: Vec<Json> = spans.iter().map(|s| pagerduty(routing_key, s)).collect();
                match events.len() {
                    1 => json(events.into_iter().next().expect("one")),
                    _ => json(Json::Array(events)),
                }
            }
            Format::ClickHouse => lines(spans.iter().map(clickhouse_row)),
            Format::Bulk { index } => {
                let mut out = vec![];
                for s in spans {
                    let name = index.replace(
                        "{date}",
                        &timestamp(s.start_ns, ' ', false)[..10].replace('-', "."),
                    );
                    out.extend(json(json!({ "index": { "_index": name } })));
                    out.push(b'\n');
                    let mut doc = canonical(s);
                    doc["@timestamp"] = timestamp(s.start_ns, 'T', false).into();
                    out.extend(json(doc));
                    out.push(b'\n');
                }
                out
            }
            Format::PostHog { api_key } => {
                let batch: Vec<Json> = spans.iter().map(posthog_event).collect();
                json(json!({ "api_key": api_key, "batch": batch }))
            }
        }
    }
}

fn lines(rows: impl Iterator<Item = Json>) -> Vec<u8> {
    let mut out = vec![];
    for r in rows {
        out.extend(serde_json::to_vec(&r).expect("a JSON value"));
        out.push(b'\n');
    }
    out
}

fn string_map(kv: &[(String, otlp::Value)]) -> Json {
    let m = kv.iter().map(|(k, v)| {
        let text = match v {
            otlp::Value::Str(s) => s.clone(),
            v => view::plain(v).to_string(),
        };
        (k.clone(), Json::String(text))
    });
    Json::Object(m.collect())
}

fn service(s: &Span) -> &str {
    (s.resource.iter())
        .find_map(|(k, v)| match v {
            otlp::Value::Str(t) if k == "service.name" => Some(t.as_str()),
            _ => None,
        })
        .unwrap_or("unknown")
}

/// A row of `otel_traces` (the OpenTelemetry collector's ClickHouse exporter): the columns by
/// name, nested ones as `Events.Name`. The enums are text, as the exporter writes them.
fn clickhouse_row(s: &Span) -> Json {
    let kind = [
        "Unspecified",
        "Internal",
        "Server",
        "Client",
        "Producer",
        "Consumer",
    ];
    let status = ["Unset", "Ok", "Error"];
    json!({
        "Timestamp": timestamp(s.start_ns, ' ', true),
        "TraceId": hex(&s.trace_id),
        "SpanId": hex(&s.span_id),
        "ParentSpanId": s.parent_span_id.map(|p| hex(&p)).unwrap_or_default(),
        "TraceState": "",
        "SpanName": s.name,
        "SpanKind": kind.get(s.kind as usize).copied().unwrap_or("Unspecified"),
        "ServiceName": service(s),
        "ResourceAttributes": string_map(&s.resource),
        "ScopeName": s.scope.name,
        "ScopeVersion": s.scope.version,
        "SpanAttributes": string_map(&s.attributes),
        "Duration": s.end_ns.saturating_sub(s.start_ns),
        "StatusCode": status.get(s.status_code as usize).copied().unwrap_or("Unset"),
        "StatusMessage": s.status_message,
        "Events.Timestamp": s.events.iter().map(|e| timestamp(e.time_ns, ' ', true)).collect::<Vec<_>>(),
        "Events.Name": s.events.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
        "Events.Attributes": s.events.iter().map(|e| string_map(&e.attributes)).collect::<Vec<_>>(),
        "Links.TraceId": s.links.iter().map(|l| hex(&l.trace_id)).collect::<Vec<_>>(),
        "Links.SpanId": s.links.iter().map(|l| hex(&l.span_id)).collect::<Vec<_>>(),
        "Links.TraceState": s.links.iter().map(|_| "").collect::<Vec<_>>(),
        "Links.Attributes": s.links.iter().map(|l| string_map(&l.attributes)).collect::<Vec<_>>(),
    })
}

/// PostHog's LLM analytics `$ai_generation` event of a span.
fn posthog_event(s: &Span) -> Json {
    let g = Gen::of(s);
    let trace = hex(&s.trace_id);
    let mut p = json!({
        "$ai_trace_id": trace,
        "$ai_span_id": hex(&s.span_id),
        "$ai_span_name": s.name,
        "$ai_latency": latency_seconds(s),
        "$ai_is_error": view::is_error(s),
    });
    let mut set = |k: &str, v: Option<Json>| {
        if let Some(v) = v {
            p[k] = v;
        }
    };
    set("$ai_model", g.model.map(Json::from));
    set("$ai_provider", g.provider.map(Json::from));
    set("$ai_input_tokens", g.input_tokens.map(Json::from));
    set("$ai_output_tokens", g.output_tokens.map(Json::from));
    set("$ai_total_cost_usd", g.cost.map(Json::from));
    set(
        "$ai_input",
        g.input.map(|t| json!([{ "role": "user", "content": t }])),
    );
    set(
        "$ai_output_choices",
        g.output
            .map(|t| json!([{ "role": "assistant", "content": t }])),
    );
    json!({
        "event": "$ai_generation",
        "distinct_id": g.user.unwrap_or(&trace),
        "timestamp": timestamp(s.start_ns, 'T', false),
        "properties": p,
    })
}

fn pagerduty(routing_key: &str, s: &Span) -> Json {
    let g = Gen::of(s);
    json!({
        "routing_key": routing_key,
        "event_action": "trigger",
        "dedup_key": format!("{}-{}", hex(&s.trace_id), hex(&s.span_id)),
        "payload": {
            "summary": view::line(s),
            "source": service(s),
            "severity": if view::is_error(s) { "error" } else { "info" },
            "timestamp": timestamp(s.start_ns, 'T', false),
            "custom_details": { "trace_id": hex(&s.trace_id), "model": g.model, "cost_usd": g.cost },
        },
    })
}

pub struct HttpSink {
    otlp: bool,
    client: reqwest::Client,
    method: reqwest::Method,
    url: String,
    logs_url: Option<String>,
    headers: reqwest::header::HeaderMap,
    format: Format,
    gzip: bool,
    timeout: Duration,
    max_body: Option<usize>,
    signing_secret: Option<Secret>,
}

impl HttpSink {
    pub fn new(cfg: &DestinationConfig) -> Result<HttpSink> {
        let kind = cfg.kind()?;
        let target = cfg.target()?;
        let format = match (kind, target.format, cfg.format.as_deref()) {
            (Kind::Otlp, _, _) => {
                let json = cfg.encoding == Some(Encoding::Json);
                if json && target.protobuf_only {
                    bail!("this preset takes protobuf only: no `encoding: json`");
                }
                if json {
                    Format::OtlpJson
                } else {
                    Format::OtlpProtobuf
                }
            }
            (Kind::Webhook, Some("slack"), _) => Format::Slack,
            (Kind::Webhook, Some("discord"), _) => Format::Discord,
            (Kind::Webhook, Some("pagerduty"), _) => Format::PagerDuty {
                routing_key: cfg.need("routing_key")?.to_string(),
            },
            (Kind::Webhook, _, None | Some("otlp_json")) => Format::OtlpJson,
            (Kind::Webhook, _, Some("canonical")) => Format::Canonical,
            (Kind::Webhook, _, Some("untrace")) => Format::Untrace,
            (Kind::Webhook, _, Some(f)) => {
                bail!("format {f:?} is none of otlp_json, canonical, untrace")
            }
            (Kind::Clickhouse, ..) => Format::ClickHouse,
            (Kind::Elasticsearch | Kind::Opensearch, ..) => Format::Bulk {
                index: cfg.param("index").unwrap_or("openspans-{date}").to_string(),
            },
            (Kind::Posthog, ..) => Format::PostHog {
                api_key: cfg.need("api_key")?.to_string(),
            },
            (k, ..) => bail!("{k:?} is not an HTTP sink"),
        };
        let mut url = reqwest::Url::parse(&target.url).context("url")?;
        let mut headers = target.headers;
        match kind {
            Kind::Clickhouse => {
                let table = cfg.param("table").unwrap_or("otel_traces");
                let table = match cfg.param("database") {
                    Some(d) => format!("{d}.{table}"),
                    None => table.to_string(),
                };
                anyhow::ensure!(
                    table
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.')),
                    "table and database: letters, digits, _ and . only"
                );
                url.query_pairs_mut()
                    .append_pair("query", &format!("INSERT INTO {table} FORMAT JSONEachRow"));
                for (h, f) in [
                    ("x-clickhouse-user", "user"),
                    ("x-clickhouse-key", "password"),
                ] {
                    if let Some(v) = cfg.param(f) {
                        headers.push((h.into(), Secret::new(v)));
                    }
                }
            }
            Kind::Elasticsearch | Kind::Opensearch => {
                url.set_path(&format!("{}/_bulk", url.path().trim_end_matches('/')));
                if let Some(k) = cfg.param("api_key") {
                    headers.push(("authorization".into(), Secret::new(format!("ApiKey {k}"))));
                } else if let (Some(u), Some(p)) = (cfg.param("user"), cfg.param("password")) {
                    use base64::Engine;
                    let b = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
                    headers.push(("authorization".into(), Secret::new(format!("Basic {b}"))));
                }
            }
            _ => {}
        }
        let mut map = reqwest::header::HeaderMap::new();
        for (k, v) in headers {
            let mut value = reqwest::header::HeaderValue::from_str(v.expose())
                .map_err(|_| anyhow::anyhow!("headers.{k}: not a header's value"))?;
            value.set_sensitive(true);
            map.insert(reqwest::header::HeaderName::try_from(k.as_str())?, value);
        }
        let method = match cfg.method.as_deref() {
            Some("PUT") => reqwest::Method::PUT,
            _ => reqwest::Method::POST,
        };
        Ok(HttpSink {
            otlp: kind == Kind::Otlp,
            client: net::client_with(cfg.allow_private, cfg.tls.as_ref())?,
            method,
            url: url.to_string(),
            logs_url: cfg.logs.then(|| cfg.logs_target()).transpose()?,
            headers: map,
            format,
            gzip: cfg.gzip(),
            timeout: cfg.retry.timeout.0,
            max_body: cfg
                .max_body
                .map(|b| b.0)
                .or(target.max_body)
                .map(|b| b as usize),
            signing_secret: cfg.param("signing_secret").map(Secret::new),
        })
    }

    /// The signature header's value for `body` sent at unix time `t`: `t=<t>,v1=<hex HMAC-SHA256 of "t.body">`.
    pub fn signature(secret: &str, t: u64, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
        mac.update(format!("{t}.").as_bytes());
        mac.update(body);
        format!("t={t},v1={}", hex(&mac.finalize().into_bytes()))
    }

    /// `body` to `url` with the destination's headers, the request's `extra` ones (passthrough),
    /// and a signature if the destination has a secret.
    async fn post<B: Into<bytes::Bytes>>(
        &self,
        url: &str,
        body: B,
        content_type: &str,
        key: &str,
        extra: &[(String, String)],
    ) -> SendOutcome {
        let body = body.into();
        let mut headers = self.headers.clone();
        for (k, v) in extra {
            if let (Ok(k), Ok(mut v)) = (
                reqwest::header::HeaderName::try_from(k.as_str()),
                reqwest::header::HeaderValue::from_str(v),
            ) {
                v.set_sensitive(true);
                headers.insert(k, v);
            }
        }
        let mut req = (self.client.request(self.method.clone(), url))
            .headers(headers)
            .header("content-type", content_type)
            .header("idempotency-key", key)
            .timeout(self.timeout);
        let body: bytes::Bytes = match self.gzip {
            true => {
                let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                let packed = z.write_all(&body).and_then(|()| z.finish());
                req = req.header("content-encoding", "gzip");
                packed.expect("writing to a Vec").into()
            }
            false => body,
        };
        // (the signature covers the bytes on the wire, after any content coding)
        if let Some(secret) = &self.signing_secret {
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            req = req.header(
                "x-router-signature",
                Self::signature(secret.expose(), t, &body),
            );
        }
        match req.body(body).send().await {
            Ok(r) => {
                let status = r.status().as_u16();
                let retry_after = net::retry_after(r.headers());
                // (drain at most 64 KiB of the body so the connection can return to the pool)
                let mut r = r;
                let parse = self.otlp && r.status().is_success();
                let mut reply = Vec::new();
                let mut left = 64 * 1024;
                while let Ok(Some(c)) = r.chunk().await {
                    if c.len() > left {
                        tracing::debug!("an OTLP reply over 64 KiB: no rejections read");
                        reply.clear();
                        break;
                    }
                    left -= c.len();
                    if parse {
                        reply.extend_from_slice(&c);
                    }
                }
                // A non-OTLP or empty 2xx reply retains the previous status-only behavior.
                let rejected =
                    otlp::rejected_records(&reply, matches!(self.format, Format::OtlpProtobuf))
                        .unwrap_or_else(|why| {
                            // (no metric: a 2xx the destination sent is still a delivery)
                            tracing::debug!(
                                why,
                                "an OTLP reply that does not parse: no rejections read"
                            );
                            0
                        });
                SendOutcome {
                    rejected,
                    status: Some(status),
                    retry_after,
                }
            }
            Err(_) => SendOutcome::none(),
        }
    }

    /// The batch as one request, with the request's passthrough headers.
    async fn send_spans(&self, batch: Batch) -> SendOutcome {
        let ct = self.format.content_type();
        let body = self.format.encode(&batch.spans);
        self.post(&self.url, body, ct, &batch.key, &batch.headers)
            .await
    }
    /// Whether this destination can be sent log records: its format is OTLP.
    pub fn takes_logs(&self) -> bool {
        matches!(self.format, Format::OtlpProtobuf | Format::OtlpJson)
    }
    fn split(&self, spans: Vec<Span>, max: usize, out: &mut Vec<Vec<Span>>) {
        if spans.len() <= 1 || self.format.encode(&spans).len() <= max {
            return out.push(spans);
        }
        let mut left = spans;
        let right = left.split_off(left.len() / 2);
        self.split(left, max, out);
        self.split(right, max, out);
    }
}

impl Sink for HttpSink {
    fn send(&self, batch: Batch) -> SendFuture<'_> {
        Box::pin(async move {
            if batch.spans.is_empty() {
                // (a probe: an empty export)
                let ct = self.format.content_type();
                return self.post(&self.url, vec![], ct, &batch.key, &[]).await;
            }
            if let Some(raw) = batch.raw {
                let ct = self.format.content_type();
                return self
                    .post(&self.url, raw, ct, &batch.key, &batch.headers)
                    .await;
            }
            self.send_spans(batch).await
        })
    }

    fn uses_headers(&self) -> bool {
        true
    }

    fn raw_ok(&self, encoding: Encoding, len: usize) -> bool {
        let same = matches!(
            (&self.format, encoding),
            (Format::OtlpProtobuf, Encoding::Protobuf) | (Format::OtlpJson, Encoding::Json)
        );
        same && self.max_body.is_none_or(|max| len <= max)
    }

    fn send_logs(
        &self,
        logs: Arc<Vec<Log>>,
        key: String,
        headers: Arc<Vec<(String, String)>>,
    ) -> SendFuture<'_> {
        let Some(url) = &self.logs_url else {
            return Box::pin(async { SendOutcome::status(501) });
        };
        let (ct, json) = match self.format {
            Format::OtlpProtobuf => ("application/x-protobuf", false),
            Format::OtlpJson => ("application/json", true),
            _ => return Box::pin(async { SendOutcome::status(501) }),
        };
        let body = if json {
            otlp::encode_logs_json(&logs)
        } else {
            otlp::encode_logs(&logs)
        };
        Box::pin(async move { self.post(url, body, ct, &key, &headers).await })
    }

    fn log_pieces(&self, logs: Arc<Vec<Log>>) -> Vec<Arc<Vec<Log>>> {
        let Some(max) = self.max_body else {
            return vec![logs];
        };
        if !matches!(self.format, Format::OtlpProtobuf | Format::OtlpJson) {
            return vec![logs];
        }
        let json = matches!(self.format, Format::OtlpJson);
        let mut out = vec![];
        fn split(logs: Arc<Vec<Log>>, max: usize, json: bool, out: &mut Vec<Arc<Vec<Log>>>) {
            let size = if json {
                otlp::encode_logs_json(&logs).len()
            } else {
                otlp::encode_logs(&logs).len()
            };
            if logs.len() <= 1 || size <= max {
                return out.push(logs);
            }
            let mid = logs.len() / 2;
            split(Arc::new(logs[..mid].to_vec()), max, json, out);
            split(Arc::new(logs[mid..].to_vec()), max, json, out);
        }
        split(logs, max, json, &mut out);
        out
    }

    fn pieces(&self, spans: Vec<Span>) -> Vec<Vec<Span>> {
        if self.format.per_span() {
            return spans.into_iter().map(|s| vec![s]).collect();
        }
        let mut out = vec![];
        match self.max_body {
            Some(max) => self.split(spans, max, &mut out),
            None => out.push(spans),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otlp::Value;

    fn llm(n: u8) -> Span {
        Span {
            trace_id: [n; 16],
            span_id: [n; 8],
            name: "chat".into(),
            start_ns: 1_700_000_000_000_000_000,
            end_ns: 1_700_000_001_500_000_000,
            attributes: vec![
                ("gen_ai.request.model".into(), Value::Str("gpt-4o".into())),
                ("gen_ai.system".into(), Value::Str("openai".into())),
                ("gen_ai.usage.input_tokens".into(), Value::Int(10)),
                ("gen_ai.usage.output_tokens".into(), Value::Int(5)),
                ("gen_ai.prompt".into(), Value::Str("hi".into())),
                ("gen_ai.completion".into(), Value::Str("hello".into())),
                ("enduser.id".into(), Value::Str("u1".into())),
            ],
            resource: vec![("service.name".to_string(), Value::Str("svc".into()))].into(),
            ..Span::default()
        }
    }

    fn dest(j: serde_json::Value) -> DestinationConfig {
        serde_json::from_value(j).unwrap()
    }

    fn json_of(f: &Format, spans: &[Span]) -> Json {
        serde_json::from_slice(&f.encode(spans)).unwrap()
    }

    /// Why: a receiver verifies a webhook by recomputing the HMAC of "t.body" with the shared secret.
    #[test]
    fn the_signature_is_hmac_sha256_of_time_dot_body() {
        // (RFC 4231 case 2's key and data, "Jefe" and "what do ya want for nothing?", as "t.body")
        let s = HttpSink::signature("Jefe", 1, b" ya want");
        let mut mac = Hmac::<Sha256>::new_from_slice(b"Jefe").unwrap();
        mac.update(b"1. ya want");
        assert_eq!(s, format!("t=1,v1={}", hex(&mac.finalize().into_bytes())));
        assert_ne!(s, HttpSink::signature("Jefe", 2, b" ya want"));
        assert_ne!(s, HttpSink::signature("Jefa", 1, b" ya want"));
        assert!(s.starts_with("t=1,v1=") && s.len() == 7 + 64);
    }

    /// Why: protobuf and JSON are the same spans; a body is what its receiver parses.
    #[test]
    fn otlp_formats_decode_to_the_spans() {
        let spans = vec![llm(1), llm(2)];
        let pb = otlp::decode_protobuf::<Span>(&Format::OtlpProtobuf.encode(&spans)).unwrap();
        let js = otlp::decode_json::<Span>(&Format::OtlpJson.encode(&spans)).unwrap();
        assert_eq!((pb.records, js.records), (spans.clone(), spans));
    }

    #[test]
    fn webhook_canonical_and_untrace_bodies() {
        let spans = vec![llm(1), llm(1), llm(2)];
        let c = json_of(&Format::Canonical, &spans);
        assert_eq!(c["spans"].as_array().unwrap().len(), 3);
        let u = json_of(&Format::Untrace, &spans);
        let traces = u["traces"].as_array().unwrap();
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[0]["spans"].as_array().unwrap().len(), 2);
    }

    /// Why: a chat message is a short line of what matters, one per span.
    #[test]
    fn slack_discord_and_pagerduty_messages() {
        let s = llm(1);
        assert_eq!(
            json_of(&Format::Slack, std::slice::from_ref(&s))["text"],
            "ok | chat | gpt-4o | 1.50s"
        );
        assert_eq!(
            json_of(&Format::Discord, std::slice::from_ref(&s))["content"],
            "ok | chat | gpt-4o | 1.50s"
        );
        let mut bad = s.clone();
        bad.status_code = 2;
        bad.status_message = "boom".into();
        let f = Format::PagerDuty {
            routing_key: "rk".into(),
        };
        let j = json_of(&f, &[bad]);
        assert_eq!(
            (j["routing_key"].as_str(), j["event_action"].as_str()),
            (Some("rk"), Some("trigger"))
        );
        assert_eq!(j["payload"]["severity"], "error");
        assert_eq!(j["payload"]["source"], "svc");
        assert!(
            j["payload"]["summary"]
                .as_str()
                .unwrap()
                .starts_with("ERROR")
        );
        let long = Span {
            status_code: 2,
            status_message: "x".repeat(5000),
            ..s
        };
        let d = json_of(&Format::Discord, &vec![long; 30]);
        assert!(d["content"].as_str().unwrap().chars().count() <= 2000);
    }

    /// Why: the ClickHouse rows must load into the collector's `otel_traces` table as written.
    #[test]
    fn clickhouse_rows_have_the_otel_traces_columns() {
        let mut s = llm(1);
        s.parent_span_id = Some([9; 8]);
        s.kind = 3;
        s.status_code = 2;
        s.events = vec![otlp::Event {
            time_ns: 1_700_000_000_000_000_001,
            name: "e".into(),
            attributes: vec![("k".into(), Value::Int(1))],
        }];
        let body = Format::ClickHouse.encode(&[s.clone(), s]);
        let rows: Vec<Json> = body
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        let r = &rows[0];
        assert_eq!(r["Timestamp"], "2023-11-14 22:13:20.000000000");
        assert_eq!(
            (
                r["ServiceName"].as_str(),
                r["SpanKind"].as_str(),
                r["StatusCode"].as_str()
            ),
            (Some("svc"), Some("Client"), Some("Error"))
        );
        assert_eq!(r["Duration"], 1_500_000_000u64);
        assert_eq!(r["SpanAttributes"]["gen_ai.usage.input_tokens"], "10");
        assert_eq!(r["ResourceAttributes"]["service.name"], "svc");
        assert_eq!(r["Events.Name"][0], "e");
        assert_eq!(r["Events.Attributes"][0]["k"], "1");
        for col in [
            "TraceId",
            "SpanId",
            "ParentSpanId",
            "SpanName",
            "TraceState",
            "ScopeName",
            "StatusMessage",
            "Links.TraceId",
            "Links.Attributes",
        ] {
            assert!(r.get(col).is_some(), "{col}");
        }
    }

    #[test]
    fn bulk_alternates_action_and_document_and_names_the_index_by_day() {
        let f = Format::Bulk {
            index: "llm-{date}".into(),
        };
        let body = String::from_utf8(f.encode(&[llm(1), llm(2)])).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(body.ends_with('\n'));
        let a: Json = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(a["index"]["_index"], "llm-2023.11.14");
        let d: Json = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(d["@timestamp"], "2023-11-14T22:13:20.000Z");
        assert_eq!(d["name"], "chat");
    }

    /// Why: the PostHog event carries the fields its LLM analytics reads, and the person is the end user else the trace.
    #[test]
    fn posthog_generation_events() {
        let j = json_of(
            &Format::PostHog {
                api_key: "phc".into(),
            },
            &[llm(1)],
        );
        assert_eq!(j["api_key"], "phc");
        let e = &j["batch"][0];
        assert_eq!(
            (e["event"].as_str(), e["distinct_id"].as_str()),
            (Some("$ai_generation"), Some("u1"))
        );
        let p = &e["properties"];
        assert_eq!(
            (p["$ai_model"].as_str(), p["$ai_provider"].as_str()),
            (Some("gpt-4o"), Some("openai"))
        );
        assert_eq!(
            (
                p["$ai_input_tokens"].as_f64(),
                p["$ai_output_tokens"].as_f64(),
                p["$ai_latency"].as_f64()
            ),
            (Some(10.0), Some(5.0), Some(1.5))
        );
        assert_eq!(p["$ai_trace_id"], "01".repeat(16));
        assert_eq!(p["$ai_input"][0]["content"], "hi");
        assert_eq!(p["$ai_output_choices"][0]["content"], "hello");
        let bare = Span {
            attributes: vec![],
            ..llm(3)
        };
        let e = &json_of(
            &Format::PostHog {
                api_key: "k".into(),
            },
            &[bare],
        )["batch"][0];
        assert_eq!(e["distinct_id"], "03".repeat(16));
        assert!(
            e["properties"].get("$ai_input").is_none()
                && e["properties"].get("$ai_model").is_none()
        );
    }

    /// Why: a request over the destination's body limit is split into requests that each fit, and a
    /// span over it alone is sent alone (the destination refuses it, and it is counted).
    #[test]
    fn a_batch_over_max_body_is_split_into_pieces_that_fit() {
        let one = Format::OtlpProtobuf.encode(&[llm(1)]).len();
        let sink = |max: usize| {
            HttpSink::new(&dest(
                serde_json::json!({"url": "http://x", "allow_private": true, "max_body": max}),
            ))
            .unwrap()
        };
        let spans: Vec<Span> = (0..10).map(llm).collect();
        let pieces = sink(one * 3 + 5).pieces(spans.clone());
        assert!(pieces.len() >= 4, "{}", pieces.len());
        assert_eq!(pieces.iter().map(Vec::len).sum::<usize>(), 10);
        for p in &pieces {
            assert!(Format::OtlpProtobuf.encode(p).len() <= one * 3 + 5);
        }
        let flat: Vec<Span> = pieces.into_iter().flatten().collect();
        assert_eq!(flat, spans, "order is kept");
        assert_eq!(
            sink(one - 1).pieces(spans.clone()).len(),
            10,
            "each span alone"
        );
        assert_eq!(sink(one * 100).pieces(spans.clone()).len(), 1);
        let chat = HttpSink::new(&dest(
            serde_json::json!({"preset": "slack", "url": "https://hooks.example.com/x"}),
        ))
        .unwrap();
        assert_eq!(chat.pieces(spans).len(), 10, "a message per span");
    }

    /// Why: a log record over `max_body` alone is sent alone, as a span is: the destination refuses
    /// it and it is counted `dropped_4xx` (no silent drop and no oversize special case).
    #[test]
    fn a_log_record_over_max_body_is_sent_alone() {
        let sink = HttpSink::new(&dest(
            serde_json::json!({"url": "http://x/v1/traces", "allow_private": true, "logs": true, "max_body": 1}),
        ))
        .unwrap();
        let logs = Arc::new(vec![Log::default(), Log::default()]);
        let pieces = sink.log_pieces(logs);
        assert_eq!(pieces.iter().map(|p| p.len()).collect::<Vec<_>>(), [1, 1]);
    }

    #[test]
    fn config_picks_the_format_and_refuses_what_does_not_fit() {
        let f = |j: serde_json::Value| HttpSink::new(&dest(j)).map(|s| s.format);
        let base = |extra: serde_json::Value| {
            let mut j = serde_json::json!({"url": "https://x.example.com", "allow_private": true});
            j.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            j
        };
        assert_eq!(
            f(base(serde_json::json!({}))).unwrap(),
            Format::OtlpProtobuf
        );
        assert_eq!(
            f(base(serde_json::json!({"encoding": "json"}))).unwrap(),
            Format::OtlpJson
        );
        assert_eq!(
            f(base(
                serde_json::json!({"kind": "webhook", "format": "canonical"})
            ))
            .unwrap(),
            Format::Canonical
        );
        assert_eq!(
            f(base(serde_json::json!({"kind": "webhook"}))).unwrap(),
            Format::OtlpJson
        );
        assert!(
            f(base(
                serde_json::json!({"kind": "webhook", "format": "xml"})
            ))
            .is_err()
        );
        assert!(
            f(base(
                serde_json::json!({"preset": "weave", "api_key": "k", "encoding": "json"})
            ))
            .is_err()
        );
        assert!(f(base(serde_json::json!({"kind": "posthog"}))).is_err());
        assert!(f(base(serde_json::json!({"preset": "pagerduty"}))).is_err());
    }
}
