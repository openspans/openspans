//! The OTLP/gRPC receiver: unary `TraceService/Export` and `LogsService/Export` over h2c, framed
//! and mapped to gRPC status codes by `otlp::grpc`.
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use otlp::grpc::{self as wire, Code};
use otlp::{Log, Span};
use router::pipeline::RawInput;
use router::sink::Encoding;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::auth::Denied;
use crate::receiver::{NO_METRICS, tenant};
use crate::server::{Answer, Ctx, Refused, plain};

/// A call that ends with `code` and no message: a trailers-only response.
fn status(code: Code, why: &str) -> Answer {
    let mut r = Response::new(Full::new(Bytes::new()).boxed());
    let h = r.headers_mut();
    h.insert(
        "content-type",
        "application/grpc".parse().expect("a header value"),
    );
    h.insert(
        "grpc-status",
        (code as u8).to_string().parse().expect("a header value"),
    );
    if let Ok(m) = why.parse() {
        h.insert("grpc-message", m);
    }
    r
}

/// A call that took its message: the response message, then `grpc-status: 0` as a trailer.
fn ok(message: &[u8]) -> Answer {
    let mut trailers = HeaderMap::new();
    trailers.insert("grpc-status", "0".parse().expect("a header value"));
    let body = Full::new(Bytes::from(wire::frame(message)))
        .with_trailers(async move { Some(Ok(trailers)) })
        .boxed();
    let mut r = Response::new(body);
    r.headers_mut().insert(
        "content-type",
        "application/grpc".parse().expect("a header value"),
    );
    r
}

pub async fn handle(ctx: Arc<Ctx>, peer: SocketAddr, req: Request<Incoming>) -> Answer {
    if req.method() != Method::POST || !wire::is_grpc(req.headers()) {
        return plain(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "gRPC only: application/grpc\n",
        );
    }
    let signal = match wire::otlp_http_path(req.uri().path()) {
        Some(p @ ("/v1/traces" | "/v1/logs")) => p,
        Some("/v1/metrics") => return status(Code::Unimplemented, NO_METRICS.trim_end()),
        _ => {
            return status(
                Code::Unimplemented,
                "only TraceService and LogsService Export",
            );
        }
    };
    let live = ctx.live();
    let origin = match live.auth.check(req.headers(), peer.ip()) {
        Ok(o) => o,
        Err(Denied::Unauthenticated) => {
            return status(Code::Unauthenticated, "a missing or unknown key");
        }
        Err(Denied::Forbidden) => {
            return status(
                Code::PermissionDenied,
                "this key is not good from this address",
            );
        }
        Err(Denied::RateLimited) => {
            return status(Code::ResourceExhausted, "over this key's rate limit");
        }
    };
    let refused = |why: Refused| match why {
        Refused::TooLarge => status(Code::ResourceExhausted, otlp::TOO_LARGE),
        Refused::Busy => status(
            Code::ResourceExhausted,
            "the router holds as many request bytes as it may: retry",
        ),
        Refused::Timeout => status(Code::Unavailable, "a body that took too long to arrive"),
        Refused::Unreadable => status(Code::InvalidArgument, "a body that could not be read"),
    };
    // (the 5 bytes of framing come on top of the message)
    let mut budget = match ctx.reserve(req.headers(), 5) {
        Ok(b) => b,
        Err(why) => return refused(why),
    };
    let (parts, body) = req.into_parts();
    let body = match ctx.read_body(&mut budget, body, ctx.max_request + 5).await {
        Ok(b) => b,
        Err(why) => return refused(why),
    };
    let message = match wire::message(&body) {
        Ok((m, false)) => Bytes::copy_from_slice(m),
        Ok((m, true)) => match otlp::encoding::grpc_decoded(&parts.headers, m, ctx.max_request) {
            // (what it inflates to counts too)
            Ok(m) if budget.grow_to(m.len()) => m,
            Ok(_) => return refused(Refused::Busy),
            Err((code, why)) => return status(code, why),
        },
        Err(code) => return status(code, "not one length-prefixed message"),
    };
    let full = || {
        status(
            Code::ResourceExhausted,
            "the router's queues are full: retry",
        )
    };
    if signal == "/v1/logs" {
        let d = match otlp::decode_protobuf::<Log>(&message) {
            Ok(d) => d,
            Err(why) => return status(Code::InvalidArgument, why),
        };
        let weight: usize = d.records.iter().map(otlp::log_weight).sum();
        if !budget.grow_to(weight) {
            return refused(Refused::Busy);
        }
        let n = d.records.len() as u64;
        if ctx.router.ingest_logs(d.records, &origin).is_err() {
            return full();
        }
        ctx.metrics.received_logs("otlp_grpc", tenant(&origin), n);
        return ok(&otlp::answer_body(
            true,
            d.bad_ids,
            otlp::BAD_ID,
            "rejectedLogRecords",
        ));
    }
    let d = match otlp::decode_protobuf::<Span>(&message) {
        Ok(d) => d,
        Err(why) => return status(Code::InvalidArgument, why),
    };
    let weight: usize = d.records.iter().map(otlp::span_weight).sum();
    if !budget.grow_to(weight) {
        return refused(Refused::Busy);
    }
    let n = d.records.len() as u64;
    let raw = (d.bad_ids == 0).then(|| RawInput {
        bytes: message.clone(),
        encoding: Encoding::Protobuf,
    });
    let ingested = match ctx.router.ingest_with_raw(d.records, &origin, raw) {
        Ok(i) => i,
        Err(router::Refused::Full) => return full(),
        // (bigger than a whole empty `block` queue: no retry can ever fit it)
        Err(router::Refused::TooLarge) => {
            return status(
                Code::InvalidArgument,
                "bigger than a whole queue it is routed to: it can never be taken, do not retry",
            );
        }
    };
    ctx.metrics.received("otlp_grpc", tenant(&origin), n);
    match ingested.delivered().await {
        true => ok(&otlp::answer_body(
            true,
            d.bad_ids,
            otlp::BAD_ID,
            "rejectedSpans",
        )),
        false => status(
            Code::Unavailable,
            "a required destination did not take the spans in time: retry",
        ),
    }
}
