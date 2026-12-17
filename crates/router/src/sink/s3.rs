//! `s3`: one object per batch or coalesced roll-up, NDJSON of canonical spans (gzip if asked), at
//! `{prefix}/{date}/{hour}/{batch_id}.ndjson`. Signed with SigV4 with static/config/environment/
//! IRSA (web identity) credentials, or an OAuth Bearer token from the GKE metadata server. With an
//! `endpoint` it speaks to MinIO, Cloudflare R2, GCS's interoperability API or any other
//! S3-compatible store (path-style).
use anyhow::{Context, Result, bail, ensure};
use hmac::{Hmac, Mac};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

use super::view::{canonical, civil, hex, now_ns};
use super::{Batch, DestinationConfig, Kind, SendFuture, SendOutcome, Sink};
use crate::config::{Secret, parse_bytes, parse_duration};
use crate::net;

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A path as SigV4 has it: everything but unreserved characters and `/` percent-encoded.
fn uri_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The `Authorization` header of a SigV4 request to S3.
#[allow(clippy::too_many_arguments)]
pub fn authorization(
    method: &str,
    uri: &str,
    query: &str,
    headers: &[(&str, &str)],
    payload_hash: &str,
    region: &str,
    (access, secret): (&str, &str),
    amz_date: &str,
) -> String {
    let mut h: Vec<(String, String)> = (headers.iter())
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    h.sort();
    let canonical_headers: String = h.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed = h.iter().map(|h| h.0.as_str()).collect::<Vec<_>>().join(";");
    let request =
        format!("{method}\n{uri}\n{query}\n{canonical_headers}\n{signed}\n{payload_hash}");
    let scope = format!("{}/{region}/s3/aws4_request", &amz_date[..8]);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(request.as_bytes())
    );
    let mut key = hmac(
        format!("AWS4{secret}").as_bytes(),
        &amz_date.as_bytes()[..8],
    );
    for part in [region, "s3", "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={access}/{scope}, SignedHeaders={signed}, Signature={signature}"
    )
}

/// A UTC timestamp as STS writes it: `YYYY-MM-DDTHH:MM:SSZ`.
fn parse_utc(s: &str) -> Option<u64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return None;
    }
    let n = |a: usize, z: usize| s[a..z].parse::<i64>().ok();
    let (y, mo, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (h, mi, sec) = (n(11, 13)?, n(14, 16)?, n(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    // (Howard Hinnant's days-from-civil)
    let y = y - i64::from(mo <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = mo + if mo > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    if days < 0 {
        return None;
    }
    Some((days * 86_400 + h * 3600 + mi * 60 + sec) as u64)
}

fn xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(&xml[start..end])
}

fn check_session_token(token: &str, label: &str) -> Result<()> {
    ensure!(
        reqwest::header::HeaderValue::from_str(token).is_ok(),
        "{label}: not a valid header value"
    );
    Ok(())
}

/// A deterministic object id for a roll-up: the same member batch keys always name the same
/// object, so a retry of the same roll-up overwrites it.
fn rollup_id<'a>(keys: impl IntoIterator<Item = &'a str>) -> String {
    let mut keys: Vec<&str> = keys.into_iter().collect();
    keys.sort_unstable();
    let mut h = Sha256::new();
    for k in keys {
        h.update(k.as_bytes());
        h.update([0]);
    }
    hex(&h.finalize()[..16])
}

/// A URL of an internal service call (STS or the GCE metadata server), checked by the SSRF guard
/// and without credentials, a query or a fragment.
fn service_url(url: &str, name: &str, allow_private: bool) -> Result<String> {
    net::url_allowed(url, allow_private)?;
    let u = reqwest::Url::parse(url).with_context(|| name.to_string())?;
    ensure!(
        u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none(),
        "{name}: no credentials, query or fragment"
    );
    Ok(url.to_string())
}

#[derive(Clone)]
struct StaticCreds {
    access: String,
    secret: Secret,
    session_token: Option<String>,
}

impl StaticCreds {
    fn check_token(&self, label: &str) -> Result<()> {
        match &self.session_token {
            Some(t) => check_session_token(t, label),
            None => Ok(()),
        }
    }
}

enum Signing {
    SigV4(StaticCreds),
    Bearer(String),
}

struct CachedSigv4 {
    creds: StaticCreds,
    expires_unix: u64,
}

struct WebIdentity {
    client: reqwest::Client,
    token_file: PathBuf,
    role_arn: String,
    sts_url: String,
    cache: Mutex<Option<CachedSigv4>>,
    refresh: tokio::sync::Mutex<()>,
}

struct CachedBearer {
    token: String,
    expires_unix: u64,
}

struct GkeMetadata {
    client: reqwest::Client,
    url: String,
    cache: Mutex<Option<CachedBearer>>,
    refresh: tokio::sync::Mutex<()>,
}

enum AuthSource {
    Static(StaticCreds),
    WebIdentity(WebIdentity),
    GkeMetadata(GkeMetadata),
}

struct Pending {
    id: u64,
    key: String,
    lines: Vec<Vec<u8>>,
    bytes: usize,
    since: Instant,
    first_ns: u64,
    tx: watch::Sender<Option<SendOutcome>>,
}

#[derive(Default)]
struct CState {
    next_id: u64,
    pending: Vec<Pending>,
}

/// Bounded in-memory roll-up: spans from concurrent batches accumulate until the object reaches
/// `max_bytes` or the oldest pending span has waited `max_age`; then one PUT carries all of them
/// and its outcome answers every waiting batch. A dropped waiter is removed before the flush.
struct Coalescer {
    max_bytes: usize,
    max_age: Duration,
    state: Mutex<CState>,
}

impl Coalescer {
    fn new(max_bytes: usize, max_age: Duration) -> Coalescer {
        Coalescer {
            max_bytes,
            max_age,
            state: Mutex::new(CState::default()),
        }
    }
}

pub struct S3Sink {
    client: reqwest::Client,
    /// `https://host[:port]` the requests go to (no path).
    base: String,
    /// The endpoint's own path (a gateway's prefix), without a trailing slash: `""` or `"/minio"`.
    base_path: String,
    host: String,
    bucket: String,
    path_style: bool,
    region: String,
    key: String,
    prefix: String,
    gzip: bool,
    timeout: Duration,
    auth: AuthSource,
    coalesce: Coalescer,
}

impl S3Sink {
    pub fn new(cfg: &DestinationConfig) -> Result<S3Sink> {
        S3Sink::with_env(cfg, &|k| std::env::var(k).ok())
    }

    /// `new`, reading AWS/GCE's standard variables through `env`.
    fn with_env(cfg: &DestinationConfig, env: &dyn Fn(&str) -> Option<String>) -> Result<S3Sink> {
        ensure!(cfg.kind()? == Kind::S3, "not an s3 destination");
        let bucket = cfg.need("bucket")?.to_string();
        let region = cfg.param("region").unwrap_or("us-east-1").to_string();
        if cfg.param("endpoint").is_none() {
            // (the region and the bucket are put into the host)
            ensure!(
                super::preset::label(&region),
                "region: lowercase letters, digits, `.` and `-` only"
            );
            ensure!(
                super::preset::label(&bucket),
                "bucket: lowercase letters, digits, `.` and `-` only"
            );
        }
        let path_style = cfg
            .param("path_style")
            .map_or(cfg.param("endpoint").is_some(), |v| v == "true");
        let base = match cfg.param("endpoint") {
            Some(e) => e.trim_end_matches('/').to_string(),
            None => match path_style {
                true => format!("https://s3.{region}.amazonaws.com"),
                false => format!("https://{bucket}.s3.{region}.amazonaws.com"),
            },
        };
        net::url_allowed(&base, cfg.allow_private)?;
        let url = reqwest::Url::parse(&base).context("endpoint")?;
        ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "endpoint: no query or fragment"
        );
        let base_path = url.path().trim_end_matches('/').to_string();
        let base = base.strip_suffix(&base_path).unwrap_or(&base).to_string();
        let host = match url.port() {
            Some(p) => format!("{}:{p}", url.host_str().context("endpoint: a host")?),
            None => url.host_str().context("endpoint: a host")?.to_string(),
        };
        let set = |v: Option<String>| v.filter(|v| !v.is_empty());
        let conf = |k: &str| set(cfg.param(k).map(str::to_string));
        let client = net::client(cfg.allow_private)?;
        let static_from_config = || -> Result<Option<StaticCreds>> {
            match conf("access_key") {
                Some(access) => {
                    let c = StaticCreds {
                        access,
                        secret: Secret::new(
                            conf("secret_key").context("secret_key is needed with access_key")?,
                        ),
                        session_token: conf("session_token"),
                    };
                    c.check_token("session_token")?;
                    Ok(Some(c))
                }
                None => {
                    ensure!(
                        conf("secret_key").is_none() && conf("session_token").is_none(),
                        "access_key is needed with secret_key and session_token"
                    );
                    Ok(None)
                }
            }
        };
        let static_from_env = || -> Result<StaticCreds> {
            let c = StaticCreds {
                access: set(env("AWS_ACCESS_KEY_ID"))
                    .context("access_key (or AWS_ACCESS_KEY_ID) is needed")?,
                secret: Secret::new(
                    set(env("AWS_SECRET_ACCESS_KEY"))
                        .context("AWS_SECRET_ACCESS_KEY is needed with AWS_ACCESS_KEY_ID")?,
                ),
                session_token: set(env("AWS_SESSION_TOKEN")),
            };
            c.check_token("AWS_SESSION_TOKEN")?;
            Ok(c)
        };
        let web_identity = || -> Result<WebIdentity> {
            let token_file = conf("token_file")
                .or_else(|| set(env("AWS_WEB_IDENTITY_TOKEN_FILE")))
                .context(
                    "token_file (or AWS_WEB_IDENTITY_TOKEN_FILE) is needed for web identity",
                )?;
            let role_arn = conf("role_arn")
                .or_else(|| set(env("AWS_ROLE_ARN")))
                .context("role_arn (or AWS_ROLE_ARN) is needed with AWS_WEB_IDENTITY_TOKEN_FILE")?;
            let sts_url = match conf("sts_endpoint").or_else(|| set(env("AWS_STS_ENDPOINT"))) {
                Some(u) => u,
                None => {
                    ensure!(
                        super::preset::label(&region),
                        "region: lowercase letters, digits, `.` and `-` only"
                    );
                    format!("https://sts.{region}.amazonaws.com")
                }
            };
            let sts_url = service_url(&sts_url, "sts_endpoint", cfg.allow_private)?;
            Ok(WebIdentity {
                client: client.clone(),
                token_file: PathBuf::from(token_file),
                role_arn,
                sts_url,
                cache: Mutex::new(None),
                refresh: tokio::sync::Mutex::new(()),
            })
        };
        let gke_metadata = || -> Result<GkeMetadata> {
            let url = match conf("metadata_url") {
                Some(u) => u,
                None => match set(env("GCE_METADATA_HOST")).or_else(|| set(env("GCE_METADATA_IP"))) {
                    Some(h) => format!(
                        "http://{h}/computeMetadata/v1/instance/service-accounts/default/token"
                    ),
                    None => "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token".to_string(),
                },
            };
            let url = service_url(&url, "metadata_url", cfg.allow_private)?;
            Ok(GkeMetadata {
                client: client.clone(),
                url,
                cache: Mutex::new(None),
                refresh: tokio::sync::Mutex::new(()),
            })
        };
        let identity = conf("identity").unwrap_or_else(|| "auto".into());
        let auth = match identity.as_str() {
            "static" => AuthSource::Static(
                static_from_config()?.context("access_key is needed with identity: static")?,
            ),
            "env" => AuthSource::Static(static_from_env()?),
            "web_identity" => AuthSource::WebIdentity(web_identity()?),
            "gke_metadata" => AuthSource::GkeMetadata(gke_metadata()?),
            "auto" => {
                if let Some(c) = static_from_config()? {
                    AuthSource::Static(c)
                } else if set(env("AWS_ACCESS_KEY_ID")).is_some()
                    || set(env("AWS_SECRET_ACCESS_KEY")).is_some()
                    || set(env("AWS_SESSION_TOKEN")).is_some()
                {
                    AuthSource::Static(static_from_env()?)
                } else if set(env("AWS_WEB_IDENTITY_TOKEN_FILE")).is_some()
                    || conf("token_file").is_some()
                    || conf("role_arn").is_some()
                {
                    AuthSource::WebIdentity(web_identity()?)
                } else if set(env("GCE_METADATA_HOST")).is_some()
                    || set(env("GCE_METADATA_IP")).is_some()
                    || set(env("GOOGLE_CLOUD_PROJECT")).is_some()
                    || conf("metadata_url").is_some()
                {
                    AuthSource::GkeMetadata(gke_metadata()?)
                } else {
                    bail!(
                        "access_key (or AWS_ACCESS_KEY_ID, AWS_WEB_IDENTITY_TOKEN_FILE or identity: gke_metadata) is needed"
                    )
                }
            }
            other => bail!(
                "identity: {other:?} is none of auto, static, env, web_identity, gke_metadata"
            ),
        };
        let max_bytes = match conf("object_max_bytes") {
            Some(v) => parse_bytes(&v).context("object_max_bytes")? as usize,
            None => 8 << 20,
        };
        ensure!(max_bytes >= 1, "object_max_bytes: at least 1");
        let max_age = match conf("object_max_age") {
            Some(v) => parse_duration(&v).context("object_max_age")?,
            None => Duration::from_millis(500),
        };
        Ok(S3Sink {
            client,
            base,
            base_path,
            host,
            bucket,
            path_style,
            region,
            key: cfg
                .param("key")
                .unwrap_or("{prefix}/{date}/{hour}/{batch_id}.ndjson")
                .to_string(),
            prefix: cfg
                .param("prefix")
                .unwrap_or_default()
                .trim_matches('/')
                .to_string(),
            gzip: cfg.gzip.unwrap_or(false),
            timeout: cfg.retry.timeout.0,
            auth,
            coalesce: Coalescer::new(max_bytes, max_age),
        })
    }

    /// The object's key for a batch `id` at unix time `secs`.
    pub fn object_key(&self, id: &str, secs: i64) -> String {
        let (y, mo, d, h, ..) = civil(secs);
        let key = (self.key.replace("{prefix}", &self.prefix))
            .replace("{date}", &format!("{y:04}-{mo:02}-{d:02}"))
            .replace("{hour}", &format!("{h:02}"))
            .replace("{batch_id}", id);
        // (no empty, `.` or `..` segment: the key stays under its prefix whatever a store normalises)
        let key = (key.split('/'))
            .filter(|p| !matches!(*p, "" | "." | ".."))
            .collect::<Vec<_>>()
            .join("/");
        if self.gzip { format!("{key}.gz") } else { key }
    }

    /// The unix time a batch's object is named by: its first span's start (the clock's, for a
    /// span without one), so every attempt at a batch puts the same key.
    pub fn batch_secs(&self, batch: &Batch) -> i64 {
        match batch.spans.first().map_or(0, |s| s.start_ns) {
            0 => (now_ns() / 1_000_000_000) as i64,
            ns => (ns / 1_000_000_000) as i64,
        }
    }

    fn put_path(&self, key: &str) -> String {
        let path = match self.path_style {
            true => format!("{}/{}/{key}", self.base_path, self.bucket),
            false => format!("{}/{key}", self.base_path),
        };
        uri_encode(&path)
    }

    fn sigv4_put_headers(
        &self,
        path: &str,
        body: &[u8],
        secs: i64,
        creds: &StaticCreds,
    ) -> Vec<(&'static str, String)> {
        let (y, mo, d, h, mi, s) = civil(secs);
        let amz_date = format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z");
        let hash = sha256_hex(body);
        let mut headers = vec![
            ("host".to_string(), self.host.clone()),
            ("x-amz-content-sha256".to_string(), hash.clone()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(token) = &creds.session_token {
            headers.push(("x-amz-security-token".into(), token.clone()));
        }
        let refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let auth = authorization(
            "PUT",
            path,
            "",
            &refs,
            &hash,
            &self.region,
            (&creds.access, creds.secret.expose()),
            &amz_date,
        );
        let mut signed: Vec<(&'static str, String)> = vec![
            ("authorization", auth),
            ("x-amz-date", amz_date),
            ("x-amz-content-sha256", hash),
        ];
        if let Some(token) = &creds.session_token {
            signed.push(("x-amz-security-token", token.clone()));
        }
        signed
    }

    /// The path of `key` and the `Authorization`, `x-amz-date` and `x-amz-content-sha256` of its PUT.
    /// (For static credentials; a workload-identity sink resolves asynchronously at send time and
    /// returns an error here.)
    pub fn sign_put(
        &self,
        key: &str,
        body: &[u8],
        secs: i64,
    ) -> Result<(String, Vec<(&'static str, String)>)> {
        let path = self.put_path(key);
        let creds = match &self.auth {
            AuthSource::Static(c) => c,
            _ => bail!("sign_put is for static credentials; send uses the configured provider"),
        };
        let headers = self.sigv4_put_headers(&path, body, secs, creds);
        Ok((path, headers))
    }

    async fn web_identity_creds(w: &WebIdentity, timeout: Duration) -> Result<CachedSigv4> {
        let token = std::fs::read_to_string(&w.token_file)
            .with_context(|| format!("token_file: cannot read {}", w.token_file.display()))?;
        let token = token.trim();
        ensure!(!token.is_empty(), "token_file: empty");
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("Action", "AssumeRoleWithWebIdentity")
            .append_pair("Version", "2011-06-15")
            .append_pair("RoleArn", &w.role_arn)
            .append_pair("RoleSessionName", "openspans")
            .append_pair("WebIdentityToken", token)
            .finish();
        let r = w
            .client
            .post(&w.sts_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .timeout(timeout)
            .body(body)
            .send()
            .await
            .context("STS AssumeRoleWithWebIdentity")?;
        let status = r.status();
        let xml = r.text().await.context("STS answer")?;
        ensure!(
            status.is_success(),
            "STS AssumeRoleWithWebIdentity: HTTP {}",
            status.as_u16()
        );
        let field = |tag: &str| -> Result<String> {
            xml_tag(&xml, tag)
                .map(str::to_string)
                .with_context(|| format!("STS answer has no <{tag}>"))
        };
        let access = field("AccessKeyId")?;
        let secret = field("SecretAccessKey")?;
        let session = field("SessionToken")?;
        let expires =
            parse_utc(&field("Expiration")?).context("STS Expiration: not a UTC timestamp")?;
        check_session_token(&session, "STS SessionToken")?;
        Ok(CachedSigv4 {
            creds: StaticCreds {
                access,
                secret: Secret::new(secret),
                session_token: Some(session),
            },
            expires_unix: expires,
        })
    }

    async fn gke_token(g: &GkeMetadata, timeout: Duration) -> Result<CachedBearer> {
        let r = g
            .client
            .get(&g.url)
            .header("metadata-flavor", "Google")
            .timeout(timeout)
            .send()
            .await
            .context("GCE metadata token")?;
        let status = r.status();
        ensure!(
            status.is_success(),
            "GCE metadata token: HTTP {}",
            status.as_u16()
        );
        let body = r.bytes().await.context("GCE metadata token")?;
        let j: Json = serde_json::from_slice(&body).context("GCE metadata token: not JSON")?;
        let token = j["access_token"]
            .as_str()
            .context("GCE metadata token: no access_token")?
            .to_string();
        ensure!(!token.is_empty(), "GCE metadata token: empty access_token");
        ensure!(
            reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).is_ok(),
            "GCE metadata token: access_token is not a header value"
        );
        let expires_in = j["expires_in"]
            .as_u64()
            .context("GCE metadata token: no expires_in")?;
        Ok(CachedBearer {
            token,
            expires_unix: now_unix().saturating_add(expires_in),
        })
    }

    async fn signing(&self) -> Result<Signing> {
        match &self.auth {
            AuthSource::Static(c) => Ok(Signing::SigV4(c.clone())),
            AuthSource::WebIdentity(w) => {
                let valid = |now: u64| {
                    lock(&w.cache)
                        .as_ref()
                        .filter(|c| c.expires_unix > now.saturating_add(60))
                        .map(|c| c.creds.clone())
                };
                if let Some(c) = valid(now_unix()) {
                    return Ok(Signing::SigV4(c));
                }
                let _refresh = w.refresh.lock().await;
                if let Some(c) = valid(now_unix()) {
                    return Ok(Signing::SigV4(c));
                }
                let fresh = Self::web_identity_creds(w, self.timeout).await?;
                let creds = fresh.creds.clone();
                *lock(&w.cache) = Some(fresh);
                Ok(Signing::SigV4(creds))
            }
            AuthSource::GkeMetadata(g) => {
                let valid = |now: u64| {
                    lock(&g.cache)
                        .as_ref()
                        .filter(|t| t.expires_unix > now.saturating_add(60))
                        .map(|t| t.token.clone())
                };
                if let Some(t) = valid(now_unix()) {
                    return Ok(Signing::Bearer(t));
                }
                let _refresh = g.refresh.lock().await;
                if let Some(t) = valid(now_unix()) {
                    return Ok(Signing::Bearer(t));
                }
                let fresh = Self::gke_token(g, self.timeout).await?;
                let token = fresh.token.clone();
                *lock(&g.cache) = Some(fresh);
                Ok(Signing::Bearer(token))
            }
        }
    }

    async fn put_body(&self, mut body: Vec<u8>, first_ns: u64, batch_id: &str) -> SendOutcome {
        if self.gzip {
            let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            body = z
                .write_all(&body)
                .and_then(|()| z.finish())
                .expect("writing to a Vec");
        }
        let secs = match first_ns {
            0 => now_unix() as i64,
            ns => (ns / 1_000_000_000) as i64,
        };
        let key = self.object_key(batch_id, secs);
        let path = self.put_path(&key);
        let now = now_unix() as i64;
        let signed = match self.signing().await {
            Ok(Signing::SigV4(c)) => self.sigv4_put_headers(&path, &body, now, &c),
            Ok(Signing::Bearer(token)) => vec![("authorization", format!("Bearer {token}"))],
            Err(e) => {
                tracing::warn!(error = %e, "s3 credentials: could not sign request");
                return SendOutcome::none();
            }
        };
        let mut req = self
            .client
            .put(format!("{}{path}", self.base))
            .header("content-type", "application/x-ndjson")
            .timeout(self.timeout);
        for (k, v) in signed {
            req = req.header(k, v);
        }
        if self.gzip {
            req = req.header("content-encoding", "gzip");
        }
        match req.body(body).send().await {
            Ok(r) => SendOutcome {
                status: Some(r.status().as_u16()),
                retry_after: net::retry_after(r.headers()),
                rejected: 0,
            },
            Err(_) => SendOutcome::none(),
        }
    }

    async fn flush_pending(&self, taken: Vec<Pending>) -> SendOutcome {
        // (a waiter dropped before the flush starts is not sent)
        let taken: Vec<Pending> = taken.into_iter().filter(|p| !p.tx.is_closed()).collect();
        if taken.is_empty() {
            return SendOutcome::status(200);
        }
        let first_ns = taken.first().map_or(0, |p| p.first_ns);
        let mut body = Vec::new();
        for p in &taken {
            for line in &p.lines {
                body.extend_from_slice(line);
            }
        }
        let id = match taken.as_slice() {
            [one] => one.key.clone(),
            _ => rollup_id(taken.iter().map(|p| p.key.as_str())),
        };
        let out = self.put_body(body, first_ns, &id).await;
        for p in taken {
            let _ = p.tx.send(Some(out));
        }
        out
    }

    async fn send_coalesced(&self, batch: Batch) -> SendOutcome {
        if batch.spans.is_empty() {
            // (a probe: an empty object, straight away)
            return self.put_body(Vec::new(), 0, &batch.key).await;
        }
        let mut lines = vec![];
        let mut bytes = 0usize;
        for s in batch.spans.iter() {
            let mut line = canonical(s).to_string().into_bytes();
            line.push(b'\n');
            bytes += line.len();
            lines.push(line);
        }
        let first_ns = batch.spans.first().map_or(0, |s| s.start_ns);
        if bytes >= self.coalesce.max_bytes {
            // (one batch already reaches the object limit: it goes alone, keeping its id)
            let mut body = Vec::with_capacity(bytes);
            for line in &lines {
                body.extend_from_slice(line);
            }
            return self.put_body(body, first_ns, &batch.key).await;
        }
        let (tx, mut rx) = watch::channel(None);
        let mut sender = Some(tx);
        let mut lines = Some(lines);
        let id = loop {
            let mut mine = None;
            let taken = {
                let mut st = lock(&self.coalesce.state);
                let total: usize = st.pending.iter().map(|p| p.bytes).sum();
                if !st.pending.is_empty() && total.saturating_add(bytes) > self.coalesce.max_bytes {
                    Some(std::mem::take(&mut st.pending))
                } else {
                    let id = st.next_id;
                    st.next_id += 1;
                    st.pending.push(Pending {
                        id,
                        key: batch.key.clone(),
                        lines: lines.take().expect("lines moved once"),
                        bytes,
                        since: Instant::now(),
                        first_ns,
                        tx: sender.take().expect("sender moved once"),
                    });
                    mine = Some(id);
                    None
                }
            };
            if let Some(taken) = taken {
                self.flush_pending(taken).await;
                continue;
            }
            break mine.expect("queued or flushed");
        };
        struct Guard<'a> {
            c: &'a Coalescer,
            id: u64,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                lock(&self.c.state).pending.retain(|p| p.id != self.id);
            }
        }
        let _guard = Guard {
            c: &self.coalesce,
            id,
        };
        async fn wait_result(rx: &mut watch::Receiver<Option<SendOutcome>>) -> SendOutcome {
            match rx.wait_for(|v| v.is_some()).await {
                Ok(v) => v.unwrap_or_default(),
                Err(_) => SendOutcome::none(),
            }
        }
        loop {
            enum Act {
                Flush(Vec<Pending>),
                Wait,
                WaitUntil(Instant),
            }
            let act = {
                let mut st = lock(&self.coalesce.state);
                if !st.pending.iter().any(|p| p.id == id) {
                    Act::Wait
                } else {
                    let total: usize = st.pending.iter().map(|p| p.bytes).sum();
                    if total >= self.coalesce.max_bytes {
                        Act::Flush(std::mem::take(&mut st.pending))
                    } else {
                        let oldest = st
                            .pending
                            .iter()
                            .map(|p| p.since)
                            .min()
                            .unwrap_or_else(Instant::now);
                        Act::WaitUntil(oldest + self.coalesce.max_age)
                    }
                }
            };
            match act {
                Act::Flush(taken) => return self.flush_pending(taken).await,
                Act::Wait => return wait_result(&mut rx).await,
                Act::WaitUntil(deadline) => {
                    let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
                    tokio::select! {
                        r = rx.changed() => match r {
                            Ok(()) => {
                                if let Some(v) = *rx.borrow() {
                                    return v;
                                }
                            }
                            Err(_) => return SendOutcome::none(),
                        },
                        _ = sleep => {
                            let taken = {
                                let mut st = lock(&self.coalesce.state);
                                if st.pending.iter().any(|p| p.id == id) {
                                    Some(std::mem::take(&mut st.pending))
                                } else {
                                    None
                                }
                            };
                            if let Some(taken) = taken {
                                return self.flush_pending(taken).await;
                            }
                            return wait_result(&mut rx).await;
                        }
                    }
                }
            }
        }
    }
}

impl Sink for S3Sink {
    fn send(&self, batch: Batch) -> SendFuture<'_> {
        Box::pin(self.send_coalesced(batch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(j: serde_json::Value) -> S3Sink {
        let mut base = serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "AK", "secret_key": "SK"});
        base.as_object_mut()
            .unwrap()
            .extend(j.as_object().unwrap().clone());
        S3Sink::new(&serde_json::from_value(base).unwrap()).unwrap()
    }

    /// Why: the signature is what S3 checks; this is AWS's own worked example ("GET Object" with a
    /// Range header, in the SigV4 docs for S3), so a wrong canonical form or key chain fails here.
    #[test]
    fn sigv4_matches_the_aws_documented_example() {
        let empty = sha256_hex(b"");
        assert_eq!(
            empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let auth = authorization(
            "GET",
            "/test.txt",
            "",
            &[
                ("Host", "examplebucket.s3.amazonaws.com"),
                ("Range", "bytes=0-9"),
                ("x-amz-content-sha256", &empty),
                ("x-amz-date", "20130524T000000Z"),
            ],
            &empty,
            "us-east-1",
            (
                "AKIAIOSFODNN7EXAMPLE",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            ),
            "20130524T000000Z",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    /// Why: objects land by day and hour under the prefix, a retry of a batch overwrites its object,
    /// and a store with an endpoint takes the bucket in the path.
    #[test]
    fn keys_paths_and_hosts() {
        let s = sink(serde_json::json!({"prefix": "/traces/"}));
        assert_eq!(
            s.object_key("abc", 1_700_000_000),
            "traces/2023-11-14/22/abc.ndjson"
        );
        assert_eq!(s.host, "b.s3.us-east-1.amazonaws.com");
        let (path, _) = s.sign_put("a b/c.ndjson", b"x", 0).unwrap();
        assert_eq!(path, "/a%20b/c.ndjson");
        let z = sink(
            serde_json::json!({"endpoint": "http://127.0.0.1:9000", "allow_private": true, "gzip": true, "key": "{date}-{batch_id}"}),
        );
        assert_eq!(z.object_key("id", 0), "1970-01-01-id.gz");
        assert_eq!(z.host, "127.0.0.1:9000");
        let (path, h) = z.sign_put("k", b"x", 0).unwrap();
        assert_eq!(path, "/b/k");
        assert!(
            h[0].1
                .contains("Credential=AK/19700101/us-east-1/s3/aws4_request")
        );
        assert_eq!(h[1].1, "19700101T000000Z");
        assert_eq!(
            sink(serde_json::json!({})).object_key("i", 0),
            "1970-01-01/00/i.ndjson",
            "no prefix, no leading slash"
        );
    }

    /// Why: a key template or a prefix with `.` or `..` segments must not walk out of the prefix
    /// (a store may normalise them), and the same batch is the same key whenever it is sent.
    #[test]
    fn keys_have_no_dot_segments_and_do_not_depend_on_the_clock() {
        let s = sink(
            serde_json::json!({"prefix": "../a/./b", "key": "{prefix}/../{date}//{batch_id}"}),
        );
        assert_eq!(s.object_key("id", 0), "a/b/1970-01-01/id");
        let batch = Batch {
            spans: std::sync::Arc::new(vec![otlp::Span {
                start_ns: 1_700_000_000_000_000_000,
                ..otlp::Span::default()
            }]),
            key: "k".into(),
            raw: None,
            headers: Default::default(),
        };
        assert_eq!(s.batch_secs(&batch), 1_700_000_000);
        assert_eq!(s.batch_secs(&batch), s.batch_secs(&batch));
    }

    /// Why: the endpoint's own path (a gateway prefix) is part of what is signed and requested.
    #[test]
    fn an_endpoint_path_prefixes_the_signed_path() {
        let z = sink(
            serde_json::json!({"endpoint": "http://127.0.0.1:9000/minio/", "allow_private": true}),
        );
        let (path, _) = z.sign_put("k", b"x", 0).unwrap();
        assert_eq!(path, "/minio/b/k");
        assert_eq!(z.base, "http://127.0.0.1:9000");
    }

    /// Why: region and bucket are spliced into the AWS host; `evil.com/x#` must not move it.
    #[test]
    fn region_and_bucket_are_labels_in_the_aws_host() {
        let bad = |j: serde_json::Value| {
            let mut base = serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "AK", "secret_key": "SK"});
            base.as_object_mut()
                .unwrap()
                .extend(j.as_object().unwrap().clone());
            S3Sink::new(&serde_json::from_value(base).unwrap()).is_err()
        };
        assert!(bad(serde_json::json!({"region": "evil.com/x#"})));
        assert!(bad(serde_json::json!({"region": "a@evil.com"})));
        assert!(bad(serde_json::json!({"bucket": "b/../x"})));
        assert!(!bad(serde_json::json!({"region": "eu-west-1"})));
    }

    fn sink_with(j: serde_json::Value, env: &[(&str, &str)]) -> Result<S3Sink> {
        let env = |k: &str| {
            env.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        };
        S3Sink::with_env(&serde_json::from_value(j).unwrap(), &env)
    }

    /// Why: a credential set is whole. A config key never pairs with the environment's secret
    /// or session token, which would sign with keys of two identities.
    #[test]
    fn the_config_set_or_the_environment_set_never_a_mix() {
        let env = [
            ("AWS_ACCESS_KEY_ID", "EA"),
            ("AWS_SECRET_ACCESS_KEY", "ES"),
            ("AWS_SESSION_TOKEN", "ET"),
        ];
        let sign = |s: &S3Sink| s.sign_put("k", b"", 0).unwrap().1;
        let get =
            |h: &[(&str, String)], n: &str| h.iter().find(|(k, _)| *k == n).map(|(_, v)| v.clone());
        let cfg = sink_with(
            serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "CA", "secret_key": "CS"}),
            &env,
        )
        .unwrap();
        let h = sign(&cfg);
        assert!(get(&h, "authorization").unwrap().contains("Credential=CA/"));
        assert!(
            get(&h, "x-amz-security-token").is_none(),
            "the env token is not used"
        );
        let envd = sink_with(serde_json::json!({"kind": "s3", "bucket": "b"}), &env).unwrap();
        let h = sign(&envd);
        let auth = get(&h, "authorization").unwrap();
        assert!(auth.contains("Credential=EA/"));
        assert_eq!(get(&h, "x-amz-security-token").unwrap(), "ET");
        let signed = auth
            .split("SignedHeaders=")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap();
        assert!(
            signed.split(';').any(|n| n == "x-amz-security-token"),
            "{signed}"
        );
        // (a token in the config goes with the config's keys)
        let tok = sink_with(
            serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "CA", "secret_key": "CS", "session_token": "CT"}),
            &env,
        )
        .unwrap();
        assert_eq!(get(&sign(&tok), "x-amz-security-token").unwrap(), "CT");
    }

    /// Why: a half-set credential is refused at load, not met as a 403 at the first batch.
    #[test]
    fn missing_or_partial_credentials_are_refused() {
        let env = [("AWS_ACCESS_KEY_ID", "EA"), ("AWS_SECRET_ACCESS_KEY", "ES")];
        let bad = |j: serde_json::Value, env: &[(&str, &str)]| sink_with(j, env).is_err();
        let b = |extra: serde_json::Value| {
            let mut base = serde_json::json!({"kind": "s3", "bucket": "b"});
            base.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            base
        };
        assert!(bad(b(serde_json::json!({})), &[]));
        assert!(bad(
            b(serde_json::json!({})),
            &[("AWS_ACCESS_KEY_ID", "EA")]
        ));
        assert!(bad(b(serde_json::json!({"access_key": "CA"})), &env));
        assert!(bad(b(serde_json::json!({"secret_key": "CS"})), &env));
        assert!(bad(b(serde_json::json!({"session_token": "CT"})), &env));
        assert!(!bad(b(serde_json::json!({})), &env));
    }

    /// Why: a token that is not a header value would fail every request; say so at load, and
    /// never print it.
    #[test]
    fn a_session_token_that_is_not_a_header_value_is_refused_without_printing_it() {
        let j = serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "a", "secret_key": "s", "session_token": "tok\nsecret"});
        let err = format!("{:#}", sink_with(j, &[]).err().unwrap());
        assert!(
            err.contains("session_token") && !err.contains("secret"),
            "{err}"
        );
        let env = [
            ("AWS_ACCESS_KEY_ID", "a"),
            ("AWS_SECRET_ACCESS_KEY", "s"),
            ("AWS_SESSION_TOKEN", "tok\nsecret"),
        ];
        let err = format!(
            "{:#}",
            sink_with(serde_json::json!({"kind": "s3", "bucket": "b"}), &env)
                .err()
                .unwrap()
        );
        assert!(
            err.contains("AWS_SESSION_TOKEN") && !err.contains("secret"),
            "{err}"
        );
    }

    #[test]
    fn keys_and_a_bucket_are_needed_and_the_endpoint_is_checked() {
        let bad = |j: serde_json::Value| sink_with(j, &[]).is_err();
        assert!(bad(
            serde_json::json!({"kind": "s3", "access_key": "a", "secret_key": "b"})
        ));
        assert!(bad(
            serde_json::json!({"kind": "s3", "bucket": "b", "secret_key": "b"})
        ));
        assert!(bad(
            serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "a", "secret_key": "b", "endpoint": "http://127.0.0.1:9000"})
        ));
    }

    // ---- workload identity and object coalescing ----

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use std::collections::VecDeque;
    use std::sync::Arc;

    #[derive(Clone)]
    struct SeenReq {
        method: String,
        path: String,
        headers: hyper::HeaderMap,
        body: Vec<u8>,
    }

    impl SeenReq {
        fn header(&self, name: &str) -> String {
            self.headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        }
    }

    #[derive(Clone)]
    struct FakeHttp {
        addr: std::net::SocketAddr,
        seen: Arc<Mutex<Vec<SeenReq>>>,
        answers: Arc<Mutex<VecDeque<(u16, String)>>>,
    }

    impl FakeHttp {
        async fn start() -> FakeHttp {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let fake = FakeHttp {
                addr: listener.local_addr().unwrap(),
                seen: Default::default(),
                answers: Default::default(),
            };
            let state = fake.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let state = state.clone();
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let state = state.clone();
                            async move {
                                let (parts, body) = req.into_parts();
                                let body = body.collect().await.unwrap().to_bytes().to_vec();
                                state.seen.lock().unwrap().push(SeenReq {
                                    method: parts.method.to_string(),
                                    path: parts.uri.path().to_string(),
                                    headers: parts.headers,
                                    body,
                                });
                                let (status, answer) = state
                                    .answers
                                    .lock()
                                    .unwrap()
                                    .pop_front()
                                    .unwrap_or((200, String::new()));
                                Ok::<_, std::convert::Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .body(Full::new(Bytes::from(answer)))
                                        .unwrap(),
                                )
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });
            fake
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}/{}", self.addr, path.trim_start_matches('/'))
        }

        fn push(&self, status: u16, body: impl Into<String>) {
            self.answers
                .lock()
                .unwrap()
                .push_back((status, body.into()));
        }

        fn all(&self) -> Vec<SeenReq> {
            self.seen.lock().unwrap().clone()
        }
    }

    fn test_span(n: u8, note: &str) -> otlp::Span {
        otlp::Span {
            trace_id: [n; 16],
            span_id: [n; 8],
            name: format!("s{n}"),
            start_ns: 1_700_000_000_000_000_000,
            attributes: vec![("note".into(), otlp::Value::Str(note.into()))],
            ..otlp::Span::default()
        }
    }

    fn test_batch(spans: Vec<otlp::Span>, key: &str) -> Batch {
        Batch {
            spans: Arc::new(spans),
            key: key.into(),
            raw: None,
            headers: Default::default(),
        }
    }

    fn line_len(s: &otlp::Span) -> usize {
        canonical(s).to_string().len() + 1
    }

    fn sts_answer(access: &str, secret: &str, token: &str, expiration: &str) -> String {
        format!(
            "<AssumeRoleWithWebIdentityResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>{access}</AccessKeyId><SecretAccessKey>{secret}</SecretAccessKey><SessionToken>{token}</SessionToken><Expiration>{expiration}</Expiration></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>"
        )
    }

    /// Why: IRSA's web identity token file is exchanged at STS once and cached until it nears expiry;
    /// the temporary credentials sign S3 with the session token, and never log the token.
    #[tokio::test]
    async fn web_identity_assumes_the_role_at_sts_and_caches() {
        let (sts, s3) = (FakeHttp::start().await, FakeHttp::start().await);
        sts.push(200, sts_answer("AS", "SS", "ST", "2099-01-01T00:00:00Z"));
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "jwt-token\n").unwrap();
        let s = sink_with(
            serde_json::json!({
                "kind": "s3", "bucket": "b", "endpoint": s3.url(""),
                "allow_private": true, "region": "us-east-1",
                "sts_endpoint": sts.url(""), "object_max_bytes": 1,
            }),
            &[
                ("AWS_WEB_IDENTITY_TOKEN_FILE", token_file.to_str().unwrap()),
                ("AWS_ROLE_ARN", "arn:aws:iam::123456789012:role/app"),
            ],
        )
        .unwrap();
        assert_eq!(
            s.send(test_batch(vec![test_span(1, "a")], "k1"))
                .await
                .status,
            Some(200)
        );
        assert_eq!(
            s.send(test_batch(vec![test_span(2, "b")], "k2"))
                .await
                .status,
            Some(200)
        );
        let sts_reqs = sts.all();
        assert_eq!(sts_reqs.len(), 1, "the STS answer is cached");
        assert_eq!(sts_reqs[0].method, "POST");
        let pairs: std::collections::BTreeMap<String, String> =
            url::form_urlencoded::parse(&sts_reqs[0].body)
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
        assert_eq!(pairs["Action"], "AssumeRoleWithWebIdentity");
        assert_eq!(pairs["RoleArn"], "arn:aws:iam::123456789012:role/app");
        assert_eq!(pairs["WebIdentityToken"], "jwt-token");
        let puts = s3.all();
        assert_eq!(puts.len(), 2);
        assert!(puts[0].header("authorization").contains("Credential=AS/"));
        assert_eq!(puts[0].header("x-amz-security-token"), "ST");
        assert!(puts[1].header("authorization").contains("Credential=AS/"));

        // an expired answer is fetched again on the next send
        let (sts2, s32) = (FakeHttp::start().await, FakeHttp::start().await);
        sts2.push(200, sts_answer("OLD", "S1", "T1", "2000-01-01T00:00:00Z"));
        sts2.push(200, sts_answer("NEW", "S2", "T2", "2099-01-01T00:00:00Z"));
        let s = sink_with(
            serde_json::json!({
                "kind": "s3", "bucket": "b", "endpoint": s32.url(""),
                "allow_private": true, "region": "us-east-1", "sts_endpoint": sts2.url(""),
                "object_max_bytes": 1,
            }),
            &[
                ("AWS_WEB_IDENTITY_TOKEN_FILE", token_file.to_str().unwrap()),
                ("AWS_ROLE_ARN", "arn:aws:iam::123456789012:role/app"),
            ],
        )
        .unwrap();
        assert_eq!(
            s.send(test_batch(vec![test_span(1, "a")], "k"))
                .await
                .status,
            Some(200)
        );
        assert_eq!(
            s.send(test_batch(vec![test_span(2, "b")], "k"))
                .await
                .status,
            Some(200)
        );
        assert_eq!(sts2.all().len(), 2);
        let puts = s32.all();
        assert!(puts[0].header("authorization").contains("Credential=OLD/"));
        assert!(puts[1].header("authorization").contains("Credential=NEW/"));
    }

    /// Why: a web-identity setup missing its role or a bad identity mode is refused at load.
    #[test]
    fn workload_identity_settings_are_checked_at_load() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "jwt").unwrap();
        let base = |extra: serde_json::Value| {
            let mut j = serde_json::json!({
                "kind": "s3", "bucket": "b", "allow_private": true,
                "sts_endpoint": "https://sts.us-east-1.amazonaws.com",
            });
            j.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            j
        };
        let err = |j: serde_json::Value, env: &[(&str, &str)]| {
            format!("{:#}", sink_with(j, env).err().expect("an error"))
        };
        let e = err(
            base(serde_json::json!({"identity": "web_identity", "token_file": token_file})),
            &[],
        );
        assert!(e.contains("role_arn"), "{e}");
        let e = err(
            base(serde_json::json!({"identity": "web_identity", "role_arn": "arn:x"})),
            &[],
        );
        assert!(e.contains("token_file"), "{e}");
        let e = err(base(serde_json::json!({"identity": "nope"})), &[]);
        assert!(e.contains("identity"), "{e}");
        let e = err(
            base(serde_json::json!({
                "identity": "gke_metadata",
                "metadata_url": "http://127.0.0.1:1/token",
                "allow_private": false,
            })),
            &[],
        );
        assert!(e.contains("private") || e.contains("http"), "{e}");
        let e = err(base(serde_json::json!({"identity": "static"})), &[]);
        assert!(e.contains("access_key"), "{e}");
    }

    /// Why: on GKE the metadata server's bearer token authenticates the PUT, is cached until expiry,
    /// and is fetched again when stale.
    #[tokio::test]
    async fn gke_metadata_bearer_token_signs_requests_and_refreshes() {
        let (meta, s3) = (FakeHttp::start().await, FakeHttp::start().await);
        meta.push(200, r#"{"access_token":"g1","expires_in":0}"#);
        meta.push(200, r#"{"access_token":"g2","expires_in":3600}"#);
        let s = sink_with(
            serde_json::json!({
                "kind": "s3", "bucket": "b", "endpoint": s3.url(""),
                "allow_private": true, "metadata_url": meta.url("token"),
                "object_max_bytes": 1,
            }),
            &[],
        )
        .unwrap();
        for n in [1u8, 2, 3] {
            assert_eq!(
                s.send(test_batch(vec![test_span(n, "x")], "k"))
                    .await
                    .status,
                Some(200)
            );
        }
        let meta_reqs = meta.all();
        assert_eq!(meta_reqs.len(), 2, "the second token is cached");
        assert_eq!(meta_reqs[0].method, "GET");
        assert_eq!(meta_reqs[0].header("metadata-flavor"), "Google");
        let puts = s3.all();
        assert_eq!(puts.len(), 3);
        assert_eq!(puts[0].header("authorization"), "Bearer g1");
        assert_eq!(puts[1].header("authorization"), "Bearer g2");
        assert_eq!(puts[2].header("authorization"), "Bearer g2");
        assert_eq!(puts[0].header("x-amz-date"), "");
    }

    /// Why: batches arriving together roll up into one object once their bytes reach the limit; one
    /// PUT answers every waiting batch, and a failed PUT answers them all with its status.
    #[tokio::test]
    async fn coalescing_rolls_up_by_size_and_answers_every_waiter() {
        let s3 = FakeHttp::start().await;
        let (a, b) = (test_span(1, "alpha"), test_span(2, "beta"));
        let limit = line_len(&a) * 2 - 1;
        let s = sink(serde_json::json!({
            "endpoint": s3.url(""), "allow_private": true,
            "object_max_bytes": limit, "object_max_age": "30s",
        }));
        let (r1, r2) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                s.send(test_batch(vec![a.clone()], "k1")),
                s.send(test_batch(vec![b.clone()], "k2"))
            )
        })
        .await
        .expect("the size limit flushed");
        assert_eq!((r1.status, r2.status), (Some(200), Some(200)));
        let puts = s3.all();
        assert_eq!(puts.len(), 1);
        let body = String::from_utf8(puts[0].body.clone()).unwrap();
        assert_eq!(body.lines().count(), 2);
        assert!(body.contains("alpha") && body.contains("beta"));

        // a failure reaches every waiter of the rolled-up object
        let s3 = FakeHttp::start().await;
        s3.push(400, "");
        let s = sink(serde_json::json!({
            "endpoint": s3.url(""), "allow_private": true,
            "object_max_bytes": limit, "object_max_age": "30s",
        }));
        let (r1, r2) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                s.send(test_batch(vec![a], "k1")),
                s.send(test_batch(vec![b], "k2"))
            )
        })
        .await
        .expect("the size limit flushed");
        assert_eq!((r1.status, r2.status), (Some(400), Some(400)));
        assert_eq!(s3.all().len(), 1);
    }

    /// Why: a lone batch closes into an object after `object_max_age`, and the whole object is
    /// gzipped when asked.
    #[tokio::test]
    async fn coalescing_flushes_by_age_and_gzips_the_obj_whole() {
        let s3 = FakeHttp::start().await;
        let s = sink(serde_json::json!({
            "endpoint": s3.url(""), "allow_private": true, "gzip": true,
            "object_max_bytes": "1MiB", "object_max_age": "60ms",
        }));
        let start = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(2),
            s.send(test_batch(vec![test_span(1, "aged")], "k")),
        )
        .await
        .expect("the age limit flushed");
        assert_eq!(out.status, Some(200));
        assert!(
            start.elapsed() >= Duration::from_millis(40),
            "{:?}",
            start.elapsed()
        );
        let puts = s3.all();
        assert_eq!(puts.len(), 1);
        assert!(puts[0].path.ends_with(".gz"));
        assert_eq!(puts[0].header("content-encoding"), "gzip");
        let body = otlp::gunzip(&puts[0].body, otlp::MAX_REQUEST).unwrap();
        assert_eq!(String::from_utf8(body).unwrap().lines().count(), 1);
    }

    /// Why: a canceled waiter is removed before a flush (its spans are not sent after the delivery
    /// counted them dropped) and does not hold memory in the coalescer.
    #[tokio::test]
    async fn coalescing_drops_a_canceled_waiter() {
        let s3 = FakeHttp::start().await;
        let (a, b, c) = (
            test_span(1, "alpha"),
            test_span(2, "beta"),
            test_span(3, "gamma"),
        );
        let limit = line_len(&b) + line_len(&c);
        let s = sink(serde_json::json!({
            "endpoint": s3.url(""), "allow_private": true,
            "object_max_bytes": limit, "object_max_age": "30s",
        }));
        let canceled = s.send(test_batch(vec![a.clone()], "ka"));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), canceled)
                .await
                .is_err()
        );
        let (r1, r2) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                s.send(test_batch(vec![b], "kb")),
                s.send(test_batch(vec![c], "kc"))
            )
        })
        .await
        .expect("the remaining pair flushed");
        assert_eq!((r1.status, r2.status), (Some(200), Some(200)));
        let puts = s3.all();
        assert_eq!(puts.len(), 1);
        let body = String::from_utf8(puts[0].body.clone()).unwrap();
        assert!(!body.contains("alpha"), "{body}");
        assert!(body.contains("beta") && body.contains("gamma"), "{body}");
    }

    /// Why: roll-ups are bounded: two full batches fill an object, and a third rolls into the next
    /// object instead of growing the first past `object_max_bytes`.
    #[tokio::test]
    async fn coalescing_keeps_each_object_within_the_size_bound() {
        let s3 = FakeHttp::start().await;
        let (a, b, c) = (
            test_span(1, "aaa"),
            test_span(2, "bbb"),
            test_span(3, "ccc"),
        );
        let line = line_len(&a);
        let s = sink(serde_json::json!({
            "endpoint": s3.url(""), "allow_private": true,
            "object_max_bytes": line * 2, "object_max_age": "60ms",
        }));
        let (r1, r2, r3) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                s.send(test_batch(vec![a.clone()], "k1")),
                s.send(test_batch(vec![b.clone()], "k2")),
                s.send(test_batch(vec![c.clone()], "k3"))
            )
        })
        .await
        .expect("all flushed within the bound");
        assert_eq!(
            (r1.status, r2.status, r3.status),
            (Some(200), Some(200), Some(200))
        );
        let puts = s3.all();
        assert_eq!(puts.len(), 2, "a full pair and the third object");
        let mut lines: Vec<usize> = puts.iter().map(|p| p.body.len()).collect();
        lines.sort_unstable();
        assert_eq!(lines, [line, line * 2]);
        assert!(puts.iter().all(|p| p.body.len() <= line * 2));
    }

    /// Why: a roll-up id is derived from its member keys, so retrying the same roll-up names the
    /// same object; a single batch keeps its own key.
    #[test]
    fn rollup_ids_are_deterministic_from_member_keys() {
        assert_eq!(rollup_id(["b", "a", "c"]), rollup_id(["a", "b", "c"]));
        assert_ne!(rollup_id(["a", "b"]), rollup_id(["a", "c"]));
        assert_eq!(rollup_id(["a", "b"]).len(), 32);
    }

    /// Why: empty environment variables do not select a credential source; IRSA still works when
    /// `AWS_ACCESS_KEY_ID` is present but empty.
    #[test]
    fn empty_environment_variables_do_not_select_the_wrong_source() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "jwt").unwrap();
        let env = [
            ("AWS_ACCESS_KEY_ID", ""),
            ("AWS_SECRET_ACCESS_KEY", ""),
            ("AWS_SESSION_TOKEN", ""),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", token_file.to_str().unwrap()),
            ("AWS_ROLE_ARN", "arn:aws:iam::123456789012:role/app"),
        ];
        let s = sink_with(
            serde_json::json!({
                "kind": "s3", "bucket": "b", "allow_private": true,
                "identity": "auto", "sts_endpoint": "https://sts.us-east-1.amazonaws.com",
            }),
            &env,
        )
        .unwrap();
        assert!(matches!(s.auth, AuthSource::WebIdentity(_)));
        // (explicit identity modes pick their own source)
        let static_sink = sink_with(
            serde_json::json!({"kind": "s3", "bucket": "b", "identity": "env"}),
            &[
                ("AWS_ACCESS_KEY_ID", "EA"),
                ("AWS_SECRET_ACCESS_KEY", "ES"),
                ("AWS_WEB_IDENTITY_TOKEN_FILE", token_file.to_str().unwrap()),
                ("AWS_ROLE_ARN", "arn:x"),
            ],
        )
        .unwrap();
        assert!(matches!(static_sink.auth, AuthSource::Static(_)));
        let gke = sink_with(
            serde_json::json!({
                "kind": "s3", "bucket": "b", "allow_private": true,
                "identity": "auto", "metadata_url": "http://127.0.0.1:1/token",
            }),
            &[],
        )
        .unwrap();
        assert!(matches!(gke.auth, AuthSource::GkeMetadata(_)));
    }

    /// Why: credential failures are explicit errors that never include the token, and partial
    /// environment sets, private/HTTP STS endpoints and invalid coalescer limits are refused.
    #[tokio::test]
    async fn credential_failures_are_safe_and_private_service_urls_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "secret-token-xyz").unwrap();
        let sts = FakeHttp::start().await;
        sts.push(403, "denied");
        let w = WebIdentity {
            client: net::client(true).unwrap(),
            token_file: token_file.clone(),
            role_arn: "arn:aws:iam::123:role/app".into(),
            sts_url: sts.url(""),
            cache: Mutex::new(None),
            refresh: tokio::sync::Mutex::new(()),
        };
        let e = format!(
            "{:#}",
            S3Sink::web_identity_creds(&w, Duration::from_secs(1))
                .await
                .err()
                .unwrap()
        );
        assert!(
            e.contains("HTTP 403") && !e.contains("secret-token-xyz"),
            "{e}"
        );
        std::fs::write(&token_file, "").unwrap();
        let e = format!(
            "{:#}",
            S3Sink::web_identity_creds(&w, Duration::from_secs(1))
                .await
                .err()
                .unwrap()
        );
        assert!(
            e.contains("empty") && !e.contains("secret-token-xyz"),
            "{e}"
        );
        std::fs::remove_file(&token_file).unwrap();
        let e = format!(
            "{:#}",
            S3Sink::web_identity_creds(&w, Duration::from_secs(1))
                .await
                .err()
                .unwrap()
        );
        assert!(
            e.contains("token_file") && !e.contains("secret-token-xyz"),
            "{e}"
        );

        let bad = |j: serde_json::Value, env: &[(&str, &str)]| {
            sink_with(j, env)
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default()
        };
        let base = |extra: serde_json::Value| {
            let mut j = serde_json::json!({
                "kind": "s3", "bucket": "b", "identity": "web_identity",
                "role_arn": "arn:aws:iam::123:role/app",
                "token_file": token_file,
            });
            j.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            j
        };
        let e = bad(
            base(serde_json::json!({"sts_endpoint": "http://127.0.0.1:1"})),
            &[],
        );
        assert!(e.contains("private") || e.contains("http"), "{e}");
        let e = bad(
            serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "a", "secret_key": "b", "object_max_bytes": 0}),
            &[],
        );
        assert!(e.contains("object_max_bytes"), "{e}");
        let e = bad(
            serde_json::json!({"kind": "s3", "bucket": "b", "access_key": "a", "secret_key": "b", "object_max_age": "nope"}),
            &[],
        );
        assert!(e.contains("object_max_age"), "{e}");
        let e = bad(
            serde_json::json!({"kind": "s3", "bucket": "b", "identity": "env"}),
            &[("AWS_ACCESS_KEY_ID", "only")],
        );
        assert!(e.contains("AWS_SECRET_ACCESS_KEY"), "{e}");
    }

    /// Why: concurrent sends refreshing an expired token share one STS call.
    #[tokio::test]
    async fn concurrent_refreshes_share_one_sts_call() {
        let (sts, s3) = (FakeHttp::start().await, FakeHttp::start().await);
        sts.push(200, sts_answer("OLD", "S", "T", "2000-01-01T00:00:00Z"));
        sts.push(200, sts_answer("NEW", "S", "T", "2099-01-01T00:00:00Z"));
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "jwt").unwrap();
        let s = sink_with(
            serde_json::json!({
                "kind": "s3", "bucket": "b", "endpoint": s3.url(""),
                "allow_private": true, "region": "us-east-1", "sts_endpoint": sts.url(""),
                "object_max_bytes": 1,
            }),
            &[
                ("AWS_WEB_IDENTITY_TOKEN_FILE", token_file.to_str().unwrap()),
                ("AWS_ROLE_ARN", "arn:aws:iam::123:role/app"),
            ],
        )
        .unwrap();
        // warm an expired cache entry
        assert_eq!(
            s.send(test_batch(vec![test_span(1, "a")], "k"))
                .await
                .status,
            Some(200)
        );
        assert_eq!(sts.all().len(), 1);
        let (r1, r2) = tokio::join!(
            s.send(test_batch(vec![test_span(2, "b")], "k2")),
            s.send(test_batch(vec![test_span(3, "c")], "k3"))
        );
        assert_eq!((r1.status, r2.status), (Some(200), Some(200)));
        assert_eq!(sts.all().len(), 2, "one refresh for both concurrent sends");
    }

    /// Why: object keys use the batch id when one batch is in the object, and random ids for roll-ups.
    #[test]
    fn utc_timestamps_parse_as_sts_writes_them() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc("2023-11-14T22:13:20Z"), Some(1_700_000_000));
        assert_eq!(parse_utc("not a time"), None);
        assert_eq!(parse_utc("2023-13-01T00:00:00Z"), None);
    }
}
