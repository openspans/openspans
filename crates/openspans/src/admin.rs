//! The admin port: `/healthz`, `/readyz`, and (with the optional `server.admin_token`)
//! `/v1/admin/destinations`, `/v1/admin/config`, `/v1/debug/route`,
//! `/v1/admin/destinations/{name}/probe`.
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use otlp::Span;
use serde_json::Value as Json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::server::{Answer, Ctx, plain};

fn json(status: StatusCode, v: &Json) -> Answer {
    let mut r = Response::new(Full::new(Bytes::from(v.to_string())).boxed());
    *r.status_mut() = status;
    r.headers_mut().insert(
        "content-type",
        "application/json".parse().expect("a header value"),
    );
    r
}

fn error(status: StatusCode, why: &str) -> Answer {
    json(status, &serde_json::json!({ "error": why }))
}

/// `a == b` in time that depends on the length only.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

fn matching_token(req: &Request<Incoming>, token: Option<&str>) -> Result<(), Answer> {
    let Some(token) = token else {
        return Ok(());
    };
    let given = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if same(given.as_bytes(), token.as_bytes()) {
        Ok(())
    } else {
        Err(error(StatusCode::UNAUTHORIZED, "a bearer token is needed"))
    }
}

pub async fn handle(ctx: Arc<Ctx>, _: SocketAddr, req: Request<Incoming>) -> Answer {
    let path = req.uri().path().to_string();
    match path.as_str() {
        "/healthz" => return plain(StatusCode::OK, "ok\n"),
        "/readyz" => {
            return match ctx.accepting.load(Ordering::Acquire) && ctx.router.ready() {
                true => plain(StatusCode::OK, "ready\n"),
                false => plain(StatusCode::SERVICE_UNAVAILABLE, "not ready\n"),
            };
        }
        _ => {}
    }
    if !path.starts_with("/v1/admin/") && !path.starts_with("/v1/debug/") {
        return plain(
            StatusCode::NOT_FOUND,
            "/healthz, /readyz, /v1/admin/*, /v1/debug/route\n",
        );
    }
    let live = ctx.live();
    if let Err(a) = matching_token(&req, live.admin_token.as_deref()) {
        return a;
    }
    // (off loopback, admin and debug answer only with server.admin_token)
    if live.admin_token.is_none() && !ctx.admin_loopback {
        return error(
            StatusCode::FORBIDDEN,
            "set server.admin_token, or bind server.admin to a loopback address",
        );
    }
    let (method, parts) = (req.method().clone(), path.trim_end_matches('/'));
    match (method, parts) {
        (Method::GET, "/v1/admin/destinations") => json(StatusCode::OK, &ctx.router.destinations()),
        (Method::GET, "/v1/admin/config") => json(StatusCode::OK, &live.shown),
        (Method::POST, "/v1/debug/route") => {
            let mut budget = match ctx.reserve(req.headers(), 0) {
                Ok(b) => b,
                Err(crate::server::Refused::TooLarge) => {
                    return error(StatusCode::PAYLOAD_TOO_LARGE, "the body is too large");
                }
                Err(crate::server::Refused::Busy) => {
                    return error(StatusCode::TOO_MANY_REQUESTS, "the router is busy: retry");
                }
                Err(_) => return error(StatusCode::BAD_REQUEST, "a body that could not be read"),
            };
            let (parts, body) = req.into_parts();
            let body = match ctx.read_body(&mut budget, body, ctx.max_request).await {
                Ok(b) => b,
                Err(crate::server::Refused::TooLarge) => {
                    return error(StatusCode::PAYLOAD_TOO_LARGE, "the body is too large");
                }
                Err(crate::server::Refused::Busy) => {
                    return error(StatusCode::TOO_MANY_REQUESTS, "the router is busy: retry");
                }
                Err(crate::server::Refused::Timeout) => {
                    return error(StatusCode::REQUEST_TIMEOUT, "a body that took too long");
                }
                Err(crate::server::Refused::Unreadable) => {
                    return error(StatusCode::BAD_REQUEST, "a body that could not be read");
                }
            };
            let _ = parts;
            let size = match otlp::json_estimate(&body) {
                Ok(n) => n,
                Err(why) => return error(StatusCode::BAD_REQUEST, why),
            };
            if !budget.grow_to(size) {
                return error(StatusCode::TOO_MANY_REQUESTS, "the router is busy: retry");
            }
            match otlp::decode_json::<Span>(&body) {
                Ok(d) => json(StatusCode::OK, &ctx.router.explain(&d.records)),
                Err(why) => error(StatusCode::BAD_REQUEST, why),
            }
        }
        (Method::POST, p) if p.starts_with("/v1/admin/destinations/") && p.ends_with("/probe") => {
            let name = &p["/v1/admin/destinations/".len()..p.len() - "/probe".len()];
            match ctx.router.probe(name).await {
                Some(v) => json(StatusCode::OK, &v),
                None => error(StatusCode::NOT_FOUND, "no such destination"),
            }
        }
        _ => error(StatusCode::NOT_FOUND, "no such admin endpoint"),
    }
}
