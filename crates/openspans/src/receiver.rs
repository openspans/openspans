//! The HTTP receivers: `POST /v1/traces` and `/v1/logs` (OTLP, protobuf or JSON, content-encoded,
//! answered as the OTLP specification says) and `POST /ingest/{format}` (gateway JSON logs).
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::{HeaderMap, Method, Request, StatusCode};
use otlp::{Log, Span};
use router::pipeline::{Origin, RawInput};
use router::sink::Encoding;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::auth::Denied;
use crate::server::{Answer, Budget, Ctx, Refused, plain};

fn answer(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> Answer {
    let mut r = hyper::Response::new(Full::new(Bytes::from(body)).boxed());
    *r.status_mut() = status;
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    r
}

/// An OTLP answer in the request's encoding: a `google.rpc.Status` for a refusal.
fn otlp_answer(status: StatusCode, protobuf: bool, body: Vec<u8>) -> Answer {
    let ct = match protobuf {
        true => "application/x-protobuf",
        false => "application/json",
    };
    answer(status, ct, body)
}

fn refusal(status: StatusCode, protobuf: bool, why: &str) -> Answer {
    let body = match protobuf {
        true => otlp::status_body(status.as_u16(), why),
        false => serde_json::json!({"code": otlp::status_code(status.as_u16()), "message": why})
            .to_string()
            .into_bytes(),
    };
    otlp_answer(status, protobuf, body)
}

fn retry_later(status: StatusCode, protobuf: bool, why: &str) -> Answer {
    let mut r = refusal(status, protobuf, why);
    r.headers_mut()
        .insert("retry-after", HeaderValue::from_static("1"));
    r
}

/// The door's refusal of a sender that may not.
pub fn denied(d: Denied, protobuf: bool) -> Answer {
    match d {
        Denied::Unauthenticated => {
            let mut r = refusal(
                StatusCode::UNAUTHORIZED,
                protobuf,
                "a missing or unknown key",
            );
            r.headers_mut()
                .insert("www-authenticate", HeaderValue::from_static("Bearer"));
            r
        }
        Denied::Forbidden => refusal(
            StatusCode::FORBIDDEN,
            protobuf,
            "this key is not good from this address",
        ),
        Denied::RateLimited => retry_later(
            StatusCode::TOO_MANY_REQUESTS,
            protobuf,
            "over this key's rate limit",
        ),
    }
}

/// The tenant label of a metric: the key's, or `default` when there is no auth.
pub fn tenant(o: &Origin) -> &str {
    match o.tenant.as_str() {
        "" => "default",
        t => t,
    }
}

/// The refusal of a request whose body `why` could not be taken.
fn body_refused(why: Refused, protobuf: bool) -> Answer {
    match why {
        Refused::TooLarge => refusal(StatusCode::PAYLOAD_TOO_LARGE, protobuf, otlp::TOO_LARGE),
        Refused::Busy => retry_later(
            StatusCode::TOO_MANY_REQUESTS,
            protobuf,
            "the router holds as many request bytes as it may: retry",
        ),
        Refused::Timeout => refusal(
            StatusCode::REQUEST_TIMEOUT,
            protobuf,
            "a body that took too long to arrive",
        ),
        Refused::Unreadable => refusal(
            StatusCode::BAD_REQUEST,
            protobuf,
            "a body that could not be read",
        ),
    }
}

/// The body of a request, within the bound and decoded from its content coding; `budget` grows
/// with what arrives, and again with what it inflates to.
async fn read(
    ctx: &Ctx,
    budget: &mut Budget,
    headers: &HeaderMap,
    body: Incoming,
    protobuf: bool,
) -> Result<Bytes, Answer> {
    let max = ctx.max_request;
    let body = (ctx.read_body(budget, body, max).await).map_err(|e| body_refused(e, protobuf))?;
    match otlp::encoding::decoded(headers, body, max) {
        Ok((b, coding)) if coding == "-" => match budget.grow_to(b.len()) {
            true => Ok(b),
            false => Err(body_refused(Refused::Busy, protobuf)),
        },
        Ok(_) => Err(refusal(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            protobuf,
            "a Content-Encoding of gzip, deflate, br, zstd or snappy",
        )),
        Err(status) => Err(refusal(
            status,
            protobuf,
            "a body that does not decode, or is too large",
        )),
    }
}

/// The answer to an exporter that sends every signal here.
pub const NO_METRICS: &str = "OTLP metrics are not routed: set OTEL_METRICS_EXPORTER=none, or OTEL_EXPORTER_OTLP_METRICS_ENDPOINT to your metrics backend\n";

pub async fn handle(ctx: Arc<Ctx>, peer: SocketAddr, req: Request<Incoming>) -> Answer {
    let path = req.uri().path().to_string();
    let json_format = path.strip_prefix("/ingest/").map(str::to_string);
    if !matches!(path.as_str(), "/v1/traces" | "/v1/logs") && json_format.is_none() {
        return plain(
            StatusCode::NOT_FOUND,
            match path.as_str() {
                "/v1/metrics" => NO_METRICS,
                _ => "POST /v1/traces, /v1/logs or /ingest/{format}\n",
            },
        );
    }
    if req.method() != Method::POST {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "POST only\n");
    }
    let ct = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let protobuf = match (ct.split(';').next().unwrap_or("").trim(), &json_format) {
        ("application/x-protobuf", None) => true,
        ("application/json", _) => false,
        // (a gateway's webhook may not say what it sends)
        (_, Some(_)) => false,
        _ => {
            return plain(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "application/x-protobuf or application/json\n",
            );
        }
    };
    let live = ctx.live();
    let origin = match live.auth.check(req.headers(), peer.ip()) {
        Ok(o) => o,
        Err(d) => return denied(d, protobuf),
    };
    // (before the body is read: a request the in-flight budget cannot hold is not buffered)
    let mut budget = match ctx.reserve(req.headers(), 0) {
        Ok(b) => b,
        Err(why) => return body_refused(why, protobuf),
    };
    let (parts, body) = req.into_parts();
    let body = match read(&ctx, &mut budget, &parts.headers, body, protobuf).await {
        Ok(b) => b,
        Err(a) => return a,
    };
    let full = || {
        retry_later(
            StatusCode::TOO_MANY_REQUESTS,
            protobuf,
            "the router's queues are full: retry",
        )
    };
    // (bigger than a whole empty `block` queue: no retry can ever fit it)
    let refused_export = |why: router::Refused| match why {
        router::Refused::Full => full(),
        router::Refused::TooLarge => refusal(
            StatusCode::PAYLOAD_TOO_LARGE,
            protobuf,
            "bigger than a whole queue it is routed to: it can never be taken, do not retry",
        ),
    };
    let bad_request = |why: &str| {
        let status = match why == otlp::TOO_LARGE
            || why == otlp::TOO_MANY
            || why == otlp::RESOURCE_TOO_LARGE
        {
            true => StatusCode::PAYLOAD_TOO_LARGE,
            false => StatusCode::BAD_REQUEST,
        };
        refusal(status, protobuf, why)
    };
    let charge_json = |budget: &mut Budget, body: &Bytes| -> Result<(), Answer> {
        match otlp::json_estimate(body) {
            // (the body is held while the tree is built: both are charged)
            Ok(size) => match budget.grow_to(body.len().saturating_add(size)) {
                true => Ok(()),
                false => Err(body_refused(Refused::Busy, protobuf)),
            },
            Err(why) => Err(bad_request(why)),
        }
    };
    if let Some(format) = json_format {
        if let Err(a) = charge_json(&mut budget, &body) {
            return a;
        }
        let (spans, rejected) =
            match router::json_logs::convert_partial(&format, &body, &live.generic) {
                Ok(s) => s,
                Err(why) => return refusal(StatusCode::BAD_REQUEST, false, &why),
            };
        let n = spans.len() as u64;
        let ingested = match ctx.router.ingest(spans, &origin) {
            Ok(i) => i,
            Err(why) => return refused_export(why),
        };
        ctx.metrics.received("json_logs", tenant(&origin), n);
        return match ingested.delivered().await {
            true => otlp_answer(
                StatusCode::OK,
                false,
                otlp::answer_body(false, rejected, otlp::BAD_ID, "rejectedSpans"),
            ),
            false => not_delivered(false),
        };
    }
    if path == "/v1/logs" {
        if !protobuf && let Err(a) = charge_json(&mut budget, &body) {
            return a;
        }
        let decoded = match protobuf {
            true => otlp::decode_protobuf::<Log>(&body),
            false => otlp::decode_json::<Log>(&body),
        };
        let decoded = match decoded {
            Ok(d) => d,
            Err(why) => return bad_request(why),
        };
        let weight: usize = decoded.records.iter().map(otlp::log_weight).sum();
        if !budget.grow_to(weight) {
            return body_refused(Refused::Busy, protobuf);
        }
        let n = decoded.records.len() as u64;
        if ctx.router.ingest_logs(decoded.records, &origin).is_err() {
            return full();
        }
        ctx.metrics.received_logs("otlp_http", tenant(&origin), n);
        return otlp_answer(
            StatusCode::OK,
            protobuf,
            otlp::answer_body(
                protobuf,
                decoded.bad_ids,
                otlp::BAD_ID,
                "rejectedLogRecords",
            ),
        );
    }
    if !protobuf && let Err(a) = charge_json(&mut budget, &body) {
        return a;
    }
    let decoded = match protobuf {
        true => otlp::decode_protobuf::<Span>(&body),
        false => otlp::decode_json::<Span>(&body),
    };
    let decoded = match decoded {
        Ok(d) => d,
        Err(why) => return bad_request(why),
    };
    let weight: usize = decoded.records.iter().map(otlp::span_weight).sum();
    if !budget.grow_to(weight) {
        return body_refused(Refused::Busy, protobuf);
    }
    let n = decoded.records.len() as u64;
    let raw = (decoded.bad_ids == 0).then(|| RawInput {
        bytes: body.clone(),
        encoding: match protobuf {
            true => Encoding::Protobuf,
            false => Encoding::Json,
        },
    });
    let ingested = match ctx.router.ingest_with_raw(decoded.records, &origin, raw) {
        Ok(i) => i,
        Err(why) => return refused_export(why),
    };
    ctx.metrics.received("otlp_http", tenant(&origin), n);
    if !ingested.delivered().await {
        return not_delivered(protobuf);
    }
    otlp_answer(
        StatusCode::OK,
        protobuf,
        otlp::answer_body(protobuf, decoded.bad_ids, otlp::BAD_ID, "rejectedSpans"),
    )
}

/// `ack: delivered`, and a required destination did not take the spans in time: retry.
fn not_delivered(protobuf: bool) -> Answer {
    retry_later(
        StatusCode::SERVICE_UNAVAILABLE,
        protobuf,
        "a required destination did not take the spans in time: retry",
    )
}
