//! `stdout` (pretty or NDJSON) and `file` (NDJSON appended to a path). The file sink is the one
//! thing in the router that writes to disk, and only where the operator asks for it. Both are
//! for debugging and dead letters.
use anyhow::{Context, Result, bail};
use otlp::Span;
use std::io::Write;
use std::sync::{Arc, Mutex};

use super::view::{self, canonical, hex, timestamp};
use super::{Batch, DestinationConfig, Kind, SendFuture, SendOutcome, Sink};

enum Out {
    Stdout,
    File(Arc<Mutex<std::fs::File>>),
}

pub struct StdioSink {
    out: Out,
    pretty: bool,
}

/// A span as one line a person reads: time, trace, the GenAI summary.
fn pretty(s: &Span) -> String {
    format!(
        "{} trace={} span={} {} | {}",
        timestamp(s.start_ns, 'T', false),
        hex(&s.trace_id),
        hex(&s.span_id),
        s.name,
        view::line(s)
    )
}

fn ndjson(s: &Span) -> String {
    canonical(s).to_string()
}

impl StdioSink {
    pub fn new(cfg: &DestinationConfig) -> Result<StdioSink> {
        let format = cfg.format.as_deref();
        match cfg.kind()? {
            Kind::Stdout => match format {
                None | Some("pretty") => Ok(StdioSink {
                    out: Out::Stdout,
                    pretty: true,
                }),
                Some("ndjson") => Ok(StdioSink {
                    out: Out::Stdout,
                    pretty: false,
                }),
                Some(f) => bail!("format {f:?} is none of pretty, ndjson"),
            },
            _ => {
                if !matches!(format, None | Some("ndjson")) {
                    bail!("a file takes ndjson only");
                }
                let path = cfg.need("path")?;
                use std::os::unix::fs::OpenOptionsExt;
                // (0600: spans are not for other users; O_NOFOLLOW: a symlink planted at the path is no way to write elsewhere)
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(path)
                    .with_context(|| format!("path: cannot open {path}"))?;
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .with_context(|| format!("path: cannot make {path} private"))?;
                Ok(StdioSink {
                    out: Out::File(Arc::new(Mutex::new(file))),
                    pretty: false,
                })
            }
        }
    }

    pub fn render(&self, spans: &[Span]) -> String {
        let mut text = String::new();
        for s in spans {
            text.push_str(&if self.pretty { pretty(s) } else { ndjson(s) });
            text.push('\n');
        }
        text
    }
}

/// `text` (complete lines) in one write, on a thread that may block.
fn write(out: &Out, text: &str) -> std::io::Result<()> {
    match out {
        Out::Stdout => {
            let mut out = std::io::stdout().lock();
            out.write_all(text.as_bytes())?;
            out.flush()
        }
        Out::File(f) => {
            let mut f = f.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            f.write_all(text.as_bytes())?;
            f.flush()
        }
    }
}

impl Sink for StdioSink {
    fn send(&self, batch: Batch) -> SendFuture<'_> {
        let text = self.render(&batch.spans);
        let out = match &self.out {
            Out::Stdout => Out::Stdout,
            Out::File(f) => Out::File(f.clone()),
        };
        // (a full pipe or a slow disk blocks a thread of its own, never the runtime)
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || write(&out, &text)).await {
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
    use std::sync::Arc;

    fn dest(j: serde_json::Value) -> DestinationConfig {
        serde_json::from_value(j).unwrap()
    }

    fn span(n: u8) -> Span {
        Span {
            trace_id: [n; 16],
            span_id: [n; 8],
            name: format!("s{n}"),
            attributes: vec![("k".into(), Value::Str("v".into()))],
            ..Span::default()
        }
    }

    /// Why: pretty is for a person, one line a span; NDJSON is for a program, the canonical span.
    #[test]
    fn pretty_and_ndjson_lines() {
        let p = StdioSink::new(&dest(serde_json::json!({"kind": "stdout"}))).unwrap();
        let text = p.render(&[span(1), span(2)]);
        assert_eq!(text.lines().count(), 2);
        assert!(
            text.starts_with("1970-01-01T00:00:00.000Z trace=0101"),
            "{text}"
        );
        let n = StdioSink::new(&dest(
            serde_json::json!({"kind": "stdout", "format": "ndjson"}),
        ))
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(n.render(&[span(1)]).trim()).unwrap();
        assert_eq!(v["attributes"]["k"], "v");
        assert!(
            StdioSink::new(&dest(
                serde_json::json!({"kind": "stdout", "format": "xml"})
            ))
            .is_err()
        );
    }

    /// Why: spans in a file are for the operator only: mode 0600, and a symlink at the path is refused
    /// (it could point anywhere the router may write).
    #[test]
    fn a_file_is_private_and_not_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spans.ndjson");
        StdioSink::new(&dest(serde_json::json!({"kind": "file", "path": path}))).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // (an existing file opened by someone else is made private too)
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        StdioSink::new(&dest(serde_json::json!({"kind": "file", "path": path}))).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "an existing file is made private");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(StdioSink::new(&dest(serde_json::json!({"kind": "file", "path": link}))).is_err());
    }

    /// Why: a blocked disk or pipe must not stall the runtime: nothing is written until the send
    /// future runs, and then it is one write of whole lines.
    #[tokio::test]
    async fn the_write_happens_in_the_future_not_in_send() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spans.ndjson");
        let sink =
            StdioSink::new(&dest(serde_json::json!({"kind": "file", "path": path}))).unwrap();
        let fut = sink.send(Batch {
            spans: Arc::new(vec![span(1), span(2)]),
            key: "k".into(),
            raw: None,
            headers: Default::default(),
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        assert_eq!(fut.await.status, Some(200));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n') && text.lines().count() == 2);
    }

    /// Why: the file sink appends a line a span, and keeps what an earlier run wrote.
    #[tokio::test]
    async fn a_file_appends_ndjson() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dead.ndjson");
        let cfg = dest(serde_json::json!({"kind": "file", "path": path}));
        for n in [1, 2] {
            let sink = StdioSink::new(&cfg).unwrap();
            let out = sink
                .send(Batch {
                    spans: Arc::new(vec![span(n), span(n)]),
                    key: "k".into(),
                    raw: None,
                    headers: Default::default(),
                })
                .await;
            assert_eq!(out.status, Some(200));
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 4);
        assert!(
            text.lines()
                .all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok())
        );
        assert!(
            StdioSink::new(&dest(serde_json::json!({"kind": "file"}))).is_err(),
            "a path is needed"
        );
        assert!(
            StdioSink::new(&dest(
                serde_json::json!({"kind": "file", "path": "/nonexistent-dir/x"})
            ))
            .is_err()
        );
    }
}
