//! Who may send, from where, how fast, and what their spans are stamped with: `ingest.auth`.
use hyper::HeaderMap;
use otlp::Value;
use router::config::{AuthMode, Config};
use router::net::{cidr_contains, parse_cidr};
use router::pipeline::Origin;

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Why a request is refused at the door.
#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    /// No key, or one nobody holds: 401 (gRPC UNAUTHENTICATED).
    Unauthenticated,
    /// A key good from other addresses only: 403 (PERMISSION_DENIED).
    Forbidden,
    /// Over its `rate_limit`: 429 (RESOURCE_EXHAUSTED).
    RateLimited,
}

struct Key {
    tenant: String,
    environment: Option<String>,
    cidrs: Vec<(IpAddr, u8)>,
    limit: Option<Mutex<Bucket>>,
}

/// A token bucket of `per_second` tokens, refilled continuously.
struct Bucket {
    per_second: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn take(&mut self, now: Instant) -> bool {
        let gained = now.duration_since(self.at).as_secs_f64() * self.per_second;
        self.tokens = (self.tokens + gained).min(self.per_second);
        self.at = now;
        match self.tokens >= 1.0 {
            true => {
                self.tokens -= 1.0;
                true
            }
            false => false,
        }
    }
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

pub struct Auth {
    mode: AuthMode,
    header: String,
    /// Keys are compared in constant time across every configured entry (no hash-bucket timing).
    keys: Vec<(String, Key)>,
    passthrough: Vec<String>,
}

/// The most `x-router-attr-*` headers and the longest value taken from a request.
const MAX_ATTRS: usize = 16;
const MAX_ATTR_BYTES: usize = 256;

impl Auth {
    pub fn new(cfg: &Config) -> Auth {
        let a = &cfg.ingest.auth;
        let keys = (a.keys.iter())
            .map(|(k, c)| {
                let key = Key {
                    tenant: c.tenant.clone(),
                    environment: c.environment.clone(),
                    // (checked at load)
                    cidrs: c
                        .allowed_cidrs
                        .iter()
                        .filter_map(|n| parse_cidr(n).ok())
                        .collect(),
                    limit: c.rate_limit.map(|r| {
                        Mutex::new(Bucket {
                            per_second: f64::from(r.per_second),
                            tokens: f64::from(r.per_second),
                            at: Instant::now(),
                        })
                    }),
                };
                (k.clone(), key)
            })
            .collect();
        Auth {
            mode: a.mode,
            header: a.header.to_ascii_lowercase(),
            keys,
            passthrough: cfg
                .ingest
                .passthrough_headers
                .iter()
                .map(|h| h.to_ascii_lowercase())
                .collect(),
        }
    }

    /// Who `headers` from `peer` are, or why not.
    pub fn check(&self, headers: &HeaderMap, peer: IpAddr) -> Result<Origin, Denied> {
        let mut origin = Origin::default();
        if self.mode != AuthMode::None {
            let presented = match self.mode {
                AuthMode::Bearer => headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| {
                        let (scheme, key) = v.split_once(' ')?;
                        scheme.eq_ignore_ascii_case("bearer").then_some(key.trim())
                    }),
                _ => headers
                    .get(self.header.as_str())
                    .and_then(|v| v.to_str().ok()),
            };
            let key = presented.ok_or(Denied::Unauthenticated)?;
            let mut found = None;
            for (known, cfg) in &self.keys {
                if same(known.as_bytes(), key.as_bytes()) {
                    found = Some(cfg);
                }
            }
            let key = found.ok_or(Denied::Unauthenticated)?;
            if !key.cidrs.is_empty() && !key.cidrs.iter().any(|c| cidr_contains(*c, peer)) {
                return Err(Denied::Forbidden);
            }
            if let Some(l) = &key.limit {
                let mut l = l.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if !l.take(Instant::now()) {
                    return Err(Denied::RateLimited);
                }
            }
            origin.tenant = key.tenant.clone();
            origin.environment = key.environment.clone();
        }
        for (name, value) in headers {
            let Some(attr) = name.as_str().strip_prefix("x-router-attr-") else {
                continue;
            };
            let Ok(v) = value.to_str() else { continue };
            if origin.attrs.len() < MAX_ATTRS
                && !attr.is_empty()
                && v.len() <= MAX_ATTR_BYTES
                && !attr.starts_with("router.")
                && attr != "deployment.environment"
                && attr != "deployment.environment.name"
            {
                origin
                    .attrs
                    .push((attr.to_string(), Value::Str(v.to_string())));
            }
        }
        let passed: Vec<(String, String)> = (self.passthrough.iter())
            .filter_map(|h| {
                Some((
                    h.clone(),
                    headers.get(h.as_str())?.to_str().ok()?.to_string(),
                ))
            })
            .collect();
        origin.passthrough = Arc::new(passed);
        Ok(origin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(yaml: &str) -> Auth {
        Auth::new(&Config::parse(yaml, &|_| None).unwrap())
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                hyper::header::HeaderName::try_from(*k).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    const LOCAL: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    /// Why: with no auth every request is let in, but its attributes and passthrough headers still count.
    #[test]
    fn without_auth_everyone_is_let_in_and_headers_are_read() {
        let a = auth("ingest: {passthrough_headers: [Authorization, x-vendor]}");
        let o = a
            .check(
                &headers(&[
                    ("authorization", "Bearer v"),
                    ("x-router-attr-team", "ml"),
                    ("x-other", "1"),
                ]),
                LOCAL,
            )
            .unwrap();
        assert_eq!(o.tenant, "");
        assert_eq!(o.attrs, [("team".to_string(), Value::Str("ml".into()))]);
        assert_eq!(
            *o.passthrough,
            [("authorization".to_string(), "Bearer v".to_string())]
        );
    }

    /// Why: a bearer key picks the tenant; no key, a wrong key and a malformed scheme are all 401.
    #[test]
    fn bearer_keys_pick_the_tenant() {
        let a =
            auth("ingest: {auth: {mode: bearer, keys: {k1: {tenant: acme, environment: prod}}}}");
        let o = a
            .check(&headers(&[("authorization", "bearer k1")]), LOCAL)
            .unwrap();
        assert_eq!(
            (o.tenant.as_str(), o.environment.as_deref()),
            ("acme", Some("prod"))
        );
        for bad in [
            &[][..],
            &[("authorization", "Bearer nope")],
            &[("authorization", "k1")],
            &[("x-router-key", "k1")],
        ] {
            assert_eq!(
                a.check(&headers(bad), LOCAL).unwrap_err(),
                Denied::Unauthenticated,
                "{bad:?}"
            );
        }
    }

    /// Why: `header` mode reads the configured header and not `authorization`.
    #[test]
    fn header_mode_reads_its_header() {
        let a = auth("ingest: {auth: {mode: header, header: X-Key, keys: {k1: {tenant: acme}}}}");
        assert!(a.check(&headers(&[("x-key", "k1")]), LOCAL).is_ok());
        assert_eq!(
            a.check(&headers(&[("authorization", "Bearer k1")]), LOCAL)
                .unwrap_err(),
            Denied::Unauthenticated
        );
    }

    /// Why: a key used from outside its networks is 403, not 401: it is known, and not from there.
    #[test]
    fn a_key_is_good_from_its_networks_only() {
        let a = auth(
            "ingest: {auth: {mode: bearer, keys: {k1: {tenant: a, allowed_cidrs: ['10.0.0.0/8', '::1/128']}}}}",
        );
        let h = headers(&[("authorization", "Bearer k1")]);
        assert!(a.check(&h, "10.1.2.3".parse().unwrap()).is_ok());
        assert!(a.check(&h, "::1".parse().unwrap()).is_ok());
        assert_eq!(
            a.check(&h, "192.168.0.1".parse().unwrap()).unwrap_err(),
            Denied::Forbidden
        );
    }

    /// Why: a key's rate limit is its own: it refuses past its burst and gives tokens back with time.
    #[test]
    fn a_rate_limit_refuses_past_its_burst_and_refills() {
        let a = auth(
            "ingest: {auth: {mode: bearer, keys: {k1: {tenant: a, rate_limit: {per_second: 2}}, k2: {tenant: b}}}}",
        );
        let h = headers(&[("authorization", "Bearer k1")]);
        assert!(a.check(&h, LOCAL).is_ok() && a.check(&h, LOCAL).is_ok());
        assert_eq!(a.check(&h, LOCAL).unwrap_err(), Denied::RateLimited);
        assert!(
            a.check(&headers(&[("authorization", "Bearer k2")]), LOCAL)
                .is_ok()
        );
        let mut b = Bucket {
            per_second: 2.0,
            tokens: 0.0,
            at: Instant::now(),
        };
        assert!(!b.take(b.at));
        assert!(b.take(b.at + std::time::Duration::from_millis(600)));
    }

    /// Why: attributes from headers are bounded, so a client cannot grow a span without limit.
    #[test]
    fn request_attributes_are_bounded() {
        let a = auth("");
        let mut h = HeaderMap::new();
        for i in 0..40 {
            h.insert(
                hyper::header::HeaderName::try_from(format!("x-router-attr-a{i}")).unwrap(),
                "v".parse().unwrap(),
            );
        }
        h.insert("x-router-attr-big", "x".repeat(300).parse().unwrap());
        assert_eq!(a.check(&h, LOCAL).unwrap().attrs.len(), MAX_ATTRS);
    }
}
