//! `nats` (feature `nats`, `async-nats`): a message per span on a subject made from a template
//! (`{service}`, `{operation}`, `{trace_id}`), its payload OTLP protobuf or JSON.
use anyhow::{Context, Result, bail};
use otlp::Span;
use std::time::Duration;
use tokio::sync::OnceCell;

use super::view::hex;
use super::{Batch, DestinationConfig, SendFuture, SendOutcome, Sink};

pub struct NatsSink {
    servers: String,
    allow_private: bool,
    subject: String,
    token: Option<String>,
    json: bool,
    timeout: Duration,
    client: OnceCell<async_nats::Client>,
}

/// One subject token: letters, digits, `_` and `-` only (a dot, space or wildcard would change the subject).
fn token(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if t.is_empty() { "unknown".into() } else { t }
}

/// The subject of `span` under `template`.
pub fn subject(template: &str, span: &Span) -> String {
    let service = span.resource.iter().find_map(|(k, v)| match v {
        otlp::Value::Str(s) if k == "service.name" => Some(s.as_str()),
        _ => None,
    });
    let op = span.attributes.iter().find_map(|(k, v)| match v {
        otlp::Value::Str(s) if k == "gen_ai.operation.name" => Some(s.as_str()),
        _ => None,
    });
    template
        .replace("{service}", &token(service.unwrap_or("")))
        .replace("{operation}", &token(op.unwrap_or("")))
        .replace("{trace_id}", &hex(&span.trace_id))
}

impl NatsSink {
    pub fn new(cfg: &DestinationConfig) -> Result<NatsSink> {
        let json = match cfg.format.as_deref() {
            None | Some("otlp_proto") => false,
            Some("otlp_json") => true,
            Some(f) => bail!("format {f:?} is none of otlp_proto, otlp_json"),
        };
        let subject = cfg
            .param("subject")
            .unwrap_or("traces.{service}")
            .to_string();
        if subject.is_empty()
            || subject.contains(char::is_whitespace)
            || subject.contains(['*', '>'])
        {
            bail!("subject: no spaces or wildcards");
        }
        let servers = cfg.need("servers")?.to_string();
        crate::net::servers_allowed(&servers, 4222, cfg.allow_private).context("servers")?;
        if cfg.param("token").is_some() && !cfg.allow_private {
            let plain = |s: &str| !s.trim().starts_with("tls://");
            if servers.split(',').any(plain) {
                bail!("servers: a token needs `tls://` servers, unless allow_private");
            }
        }
        Ok(NatsSink {
            servers,
            allow_private: cfg.allow_private,
            subject,
            token: cfg.param("token").map(str::to_string),
            json,
            timeout: cfg.retry.timeout.0,
            client: OnceCell::new(),
        })
    }

    async fn publish(&self, batch: Batch) -> Result<()> {
        let client = self
            .client
            .get_or_try_init(|| async {
                let mut o = async_nats::ConnectOptions::new();
                if let Some(t) = &self.token {
                    o = o.token(t.clone());
                }
                if !self.allow_private {
                    // (a server's `connect_urls` would send the client where nothing checked)
                    o = o.ignore_discovered_servers();
                }
                anyhow::Ok(o.connect(self.servers.as_str()).await?)
            })
            .await?;
        for s in batch.spans.iter() {
            let one = std::slice::from_ref(s);
            let payload = match self.json {
                true => otlp::encode_spans_json(one),
                false => otlp::encode_spans(one),
            };
            client
                .publish(subject(&self.subject, s), bytes::Bytes::from(payload))
                .await?;
        }
        client.flush().await?;
        Ok(())
    }
}

impl Sink for NatsSink {
    fn send(&self, batch: Batch) -> SendFuture<'_> {
        Box::pin(async move {
            match tokio::time::timeout(self.timeout, self.publish(batch)).await {
                Ok(Ok(())) => SendOutcome::status(200),
                _ => SendOutcome::none(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otlp::Value;

    /// Why: a span's service name must not be able to add a token, a wildcard or a space to the subject.
    #[test]
    fn the_subject_is_a_template_with_safe_tokens() {
        let s = Span {
            trace_id: [0xab; 16],
            resource: vec![("service.name".to_string(), Value::Str("my.svc *>".into()))].into(),
            attributes: vec![("gen_ai.operation.name".into(), Value::Str("chat".into()))],
            ..Span::default()
        };
        assert_eq!(
            subject("traces.{service}.{operation}", &s),
            "traces.my_svc___.chat"
        );
        assert_eq!(
            subject("t.{trace_id}", &s),
            format!("t.{}", "ab".repeat(16))
        );
        assert_eq!(
            subject("traces.{service}", &Span::default()),
            "traces.unknown"
        );
    }

    /// Why: the servers are places the router connects to (SSRF), and a token over plain text on a
    /// public network is a leak: `tls://` is needed with one, unless `allow_private`.
    #[test]
    fn private_servers_are_refused_and_a_token_needs_tls() {
        let ok = |j: serde_json::Value| NatsSink::new(&serde_json::from_value(j).unwrap());
        for s in [
            "nats://127.0.0.1:4222",
            "nats://1.1.1.1:4222,nats://10.0.0.1:4222",
            "localhost",
        ] {
            assert!(
                ok(serde_json::json!({"kind": "nats", "servers": s})).is_err(),
                "{s}"
            );
        }
        assert!(ok(serde_json::json!({"kind": "nats", "servers": "nats://127.0.0.1:4222", "allow_private": true})).is_ok());
        assert!(
            ok(serde_json::json!({"kind": "nats", "servers": "tls://1.1.1.1:4222", "token": "t"}))
                .is_ok()
        );
        for s in ["nats://1.1.1.1:4222", "1.1.1.1:4222"] {
            assert!(
                ok(serde_json::json!({"kind": "nats", "servers": s, "token": "t"})).is_err(),
                "{s}"
            );
        }
        assert!(ok(serde_json::json!({"kind": "nats", "servers": "nats://127.0.0.1:4222", "token": "t", "allow_private": true})).is_ok());
    }

    #[test]
    fn config_needs_servers_and_a_plain_subject() {
        let ok = |j: serde_json::Value| NatsSink::new(&serde_json::from_value(j).unwrap());
        assert!(ok(serde_json::json!({"kind": "nats", "servers": "nats://1.1.1.1:4222"})).is_ok());
        assert!(ok(serde_json::json!({"kind": "nats"})).is_err());
        assert!(
            ok(serde_json::json!({"kind": "nats", "servers": "1.1.1.1", "subject": "a.>"}))
                .is_err()
        );
    }
}
