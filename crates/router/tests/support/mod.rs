//! A fake OTLP/HTTP receiver on a real port: records what it is sent and answers as told.
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Received {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: hyper::HeaderMap,
    pub body: Vec<u8>,
}

impl Received {
    /// The body, gunzipped if it says so.
    pub fn plain(&self) -> Vec<u8> {
        match self.headers.get("content-encoding").map(|v| v.as_bytes()) {
            Some(b"gzip") => otlp::gunzip(&self.body, otlp::MAX_REQUEST).unwrap(),
            _ => self.body.clone(),
        }
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.plain()).unwrap()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.plain()).unwrap()
    }

    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }

    /// The spans of the request, gunzipped if it says so.
    pub fn spans(&self) -> Vec<otlp::Span> {
        let body = match self.headers.get("content-encoding").map(|v| v.as_bytes()) {
            Some(b"gzip") => otlp::gunzip(&self.body, otlp::MAX_REQUEST).unwrap(),
            _ => self.body.clone(),
        };
        let decode = match self.header("content-type") {
            "application/json" => otlp::decode_json,
            _ => otlp::decode_protobuf,
        };
        decode(&body).unwrap().records
    }
}

/// Answers in order; then 200. A `(status, retry-after)`.
pub type Answers = Arc<Mutex<VecDeque<(u16, Option<u64>)>>>;

#[derive(Clone, Default)]
pub struct Fake {
    pub requests: Arc<Mutex<Vec<Received>>>,
    pub answers: Answers,
    pub reply: Arc<Mutex<Vec<u8>>>,
}

impl Fake {
    pub async fn start() -> (Fake, SocketAddr) {
        let fake = Fake::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = fake.clone();
        tokio::spawn(async move {
            loop {
                let Ok((s, _)) = listener.accept().await else {
                    return;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let state = state.clone();
                        async move {
                            let (parts, body) = req.into_parts();
                            let body = body.collect().await.unwrap().to_bytes().to_vec();
                            state.requests.lock().unwrap().push(Received {
                                method: parts.method.to_string(),
                                path: parts.uri.path().into(),
                                query: parts.uri.query().unwrap_or_default().into(),
                                headers: parts.headers,
                                body,
                            });
                            let (status, after) = state
                                .answers
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or((200, None));
                            let mut r = Response::builder().status(status);
                            if let Some(a) = after {
                                r = r.header("retry-after", a.to_string());
                            }
                            Ok::<_, std::convert::Infallible>(
                                r.body(Full::new(Bytes::from(state.reply.lock().unwrap().clone())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(s), svc)
                        .await;
                });
            }
        });
        (fake, addr)
    }

    pub fn all(&self) -> Vec<Received> {
        self.requests.lock().unwrap().clone()
    }

    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

pub async fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("gave up waiting for {what}");
}
