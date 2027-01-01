//! The one config file (YAML or JSON): parsed strictly (`deny_unknown_fields`), every string
//! interpolated (`${env:NAME}`, `${file:/path}`, `${secret:name}`) and the whole checked at load,
//! so what would not hold stops the router at its start (or a reload), not at a send.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::rules::RoutingConfig;
use crate::sink::DestinationConfig;
use crate::transform::{self, TransformConfig};

/// A value that is never printed: a key, a token, a header's value.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<secret>")
    }
}

/// A duration in a config: `200ms`, `20s`, `5m`, `1h`; a bare number is seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dur(pub Duration);

pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: f64 = n
        .parse()
        .with_context(|| format!("{s:?}: not a duration"))?;
    let secs = match unit.trim() {
        "ms" => n / 1000.0,
        "" | "s" => n,
        "m" => n * 60.0,
        "h" => n * 3600.0,
        u => bail!("{s:?}: unit {u:?} is none of ms, s, m, h"),
    };
    Duration::try_from_secs_f64(secs).with_context(|| format!("{s:?}: not a duration"))
}

impl<'de> Deserialize<'de> for Dur {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Dur, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        let s = match &v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => return Err(serde::de::Error::custom("a duration, such as 200ms or 20s")),
        };
        parse_duration(&s)
            .map(Dur)
            .map_err(serde::de::Error::custom)
    }
}

/// A size in bytes in a config: `512MiB`, `64KiB`, `1000000`, or `2GB` (decimal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteSize(pub u64);

pub fn parse_bytes(s: &str) -> Result<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: u64 = n.parse().with_context(|| format!("{s:?}: not a size"))?;
    let mul: u64 = match unit.trim() {
        "" | "B" => 1,
        "KB" => 1000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        u => bail!("{s:?}: unit {u:?} is none of B, KB, MB, GB, KiB, MiB, GiB"),
    };
    n.checked_mul(mul)
        .with_context(|| format!("{s:?}: too large"))
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<ByteSize, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        let s = match &v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => return Err(serde::de::Error::custom("a size, such as 16MiB")),
        };
        parse_bytes(&s)
            .map(ByteSize)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub ingest: IngestConfig,
    #[serde(default)]
    pub shutdown: ShutdownConfig,
    #[serde(default)]
    pub destinations: BTreeMap<String, DestinationConfig>,
    #[serde(default)]
    pub transforms: BTreeMap<String, TransformConfig>,
    #[serde(default)]
    pub routing: RoutingConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "otlp_http")]
    pub otlp_http: SocketAddr,
    #[serde(default = "otlp_grpc")]
    pub otlp_grpc: SocketAddr,
    /// When set, `/v1/admin/*` and `/v1/debug/*` need `Authorization: Bearer <token>`.
    #[serde(default)]
    pub admin_token: Option<Secret>,
    #[serde(default = "admin")]
    pub admin: SocketAddr,
    #[serde(default = "metrics")]
    pub metrics: SocketAddr,
    /// A directory with one file per secret, for `${secret:name}` (a mounted Kubernetes Secret).
    #[serde(default)]
    pub secrets_dir: Option<PathBuf>,
}

fn otlp_http() -> SocketAddr {
    ([0, 0, 0, 0], 4318).into()
}
fn otlp_grpc() -> SocketAddr {
    ([0, 0, 0, 0], 4317).into()
}
fn admin() -> SocketAddr {
    ([0, 0, 0, 0], 8888).into()
}
fn metrics() -> SocketAddr {
    ([0, 0, 0, 0], 9464).into()
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            otlp_http: otlp_http(),
            otlp_grpc: otlp_grpc(),
            admin_token: None,
            admin: admin(),
            metrics: metrics(),
            secrets_dir: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// The most bytes queued over all destinations: past it, ingest answers 429 and `/readyz` is false.
    #[serde(default = "memory_bytes")]
    pub memory_bytes: ByteSize,
    /// The most bytes of a request, as sent and inflated.
    #[serde(default = "max_request_bytes")]
    pub max_request_bytes: ByteSize,
    /// The most open connections over every listener; past it a new one is closed (read at start).
    #[serde(default = "max_connections")]
    pub max_connections: usize,
}

fn max_connections() -> usize {
    4096
}

fn memory_bytes() -> ByteSize {
    ByteSize(512 << 20)
}
fn max_request_bytes() -> ByteSize {
    ByteSize(otlp::MAX_REQUEST as u64)
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            memory_bytes: memory_bytes(),
            max_request_bytes: max_request_bytes(),
            max_connections: max_connections(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestConfig {
    #[serde(default)]
    pub ack: AckConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    /// Request headers (such as `authorization`) sent on to every destination with that request's spans.
    #[serde(default)]
    pub passthrough_headers: Vec<String>,
    #[serde(default)]
    pub json_logs: JsonLogsConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonLogsConfig {
    #[serde(default)]
    pub generic: GenericConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericConfig {
    /// `POST /ingest/generic`: a target (`id`, `timestamp`, `request_model`, … or any attribute's
    /// name) to a dotted path in the record (see `json_logs`).
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AckConfig {
    /// `received` (200 once queued) or `delivered` (200 once every `required` destination took the spans).
    #[serde(default)]
    pub mode: AckMode,
    /// With `delivered`: how long a request waits before it is answered 503.
    #[serde(default = "ack_timeout")]
    pub timeout: Dur,
}

fn ack_timeout() -> Dur {
    Dur(Duration::from_secs(5))
}

impl Default for AckConfig {
    fn default() -> Self {
        AckConfig {
            mode: AckMode::Received,
            timeout: ack_timeout(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AckMode {
    #[default]
    Received,
    Delivered,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    #[default]
    None,
    /// `Authorization: Bearer <key>` (gRPC: the `authorization` metadata).
    Bearer,
    /// The key in the header named by `header`.
    Header,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: AuthMode,
    #[serde(default = "auth_header")]
    pub header: String,
    /// By the key itself (write it as `${secret:name}`).
    #[serde(default)]
    pub keys: BTreeMap<String, KeyConfig>,
}

fn auth_header() -> String {
    "x-router-key".into()
}

impl Default for AuthConfig {
    fn default() -> Self {
        AuthConfig {
            mode: AuthMode::None,
            header: auth_header(),
            keys: BTreeMap::new(),
        }
    }
}

/// Ingest keys from the environment (one, or a comma-separated list): see [`AuthConfig::add_keys`].
pub const KEY_ENV: &str = "OPENSPANS_KEY";

impl AuthConfig {
    /// `list`'s keys as tenant `default` (a key the file names keeps its own), and bearer auth
    /// where there is none: setting [`KEY_ENV`] never leaves ingest open.
    fn add_keys(&mut self, list: &str) -> Result<()> {
        let keys: Vec<&str> = (list.split(',').map(str::trim))
            .filter(|k| !k.is_empty())
            .collect();
        ensure!(!keys.is_empty(), "{KEY_ENV}: set, but holds no key");
        for k in keys {
            ensure!(k.len() >= 16, "{KEY_ENV}: a key of at least 16 characters");
            self.keys.entry(k.to_string()).or_insert(KeyConfig {
                tenant: "default".into(),
                environment: None,
                rate_limit: None,
                allowed_cidrs: vec![],
            });
        }
        if self.mode == AuthMode::None {
            self.mode = AuthMode::Bearer;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyConfig {
    /// Stamped on the key's spans as the resource attribute `router.tenant`; the payload's own
    /// `router.*` attributes are removed.
    pub tenant: String,
    /// Stamped as `deployment.environment`; it wins over the payload's `deployment.environment`
    /// and `deployment.environment.name`. Without it the payload's stay. Not empty when set.
    #[serde(default)]
    pub environment: Option<String>,
    #[serde(default)]
    pub rate_limit: Option<RateLimit>,
    /// The client addresses the key is good from (`10.0.0.0/8`, `2001:db8::/32`); empty: any.
    #[serde(default)]
    pub allowed_cidrs: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    /// Requests a second (a burst of as many).
    pub per_second: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShutdownConfig {
    /// How long queues are flushed after SIGTERM; what is left is counted as `dropped_shutdown`.
    #[serde(default = "drain")]
    pub drain: Dur,
    /// How long after SIGTERM the listeners keep accepting with `/readyz` false, so a balancer
    /// stops sending before the router stops listening. 0 is none.
    #[serde(default = "grace")]
    pub grace: Dur,
}

fn grace() -> Dur {
    Dur(Duration::from_secs(5))
}

fn drain() -> Dur {
    Dur(Duration::from_secs(20))
}

impl Default for ShutdownConfig {
    fn default() -> Self {
        ShutdownConfig {
            drain: drain(),
            grace: grace(),
        }
    }
}

type Json = serde_json::Value;

impl Config {
    /// The config in the file at `path`, interpolated and checked.
    pub fn load(path: &Path) -> Result<Config> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Config::parse(&text, &|name| std::env::var(name).ok())
    }

    /// `text` as a config, `env` answering `${env:NAME}`.
    pub fn parse(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config> {
        SUBSTITUTED.with(|s| s.borrow_mut().clear());
        Config::parse_inner(text, env).map_err(|e| {
            // (a mistyped field's error quotes its value, which may be a secret: hide them all)
            let mut msg = format!("{e:#}");
            SUBSTITUTED.with(|s| {
                for v in s.borrow().iter() {
                    msg = msg.replace(v.as_str(), "***");
                }
            });
            anyhow::anyhow!(msg)
        })
    }

    fn parse_inner(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config> {
        let mut v: Json = serde_yaml_ng::from_str(text).context("not valid YAML or JSON")?;
        if v.is_null() {
            v = Json::Object(Default::default());
        }
        // (the secrets directory may itself name an env var, but no secret)
        let dir = v
            .pointer("/server/secrets_dir")
            .and_then(Json::as_str)
            .map(|d| interpolate_str(d, env, None))
            .transpose()?;
        let dir = dir.map(PathBuf::from);
        interpolate(&mut v, env, dir.as_deref(), "$")?;
        let mut cfg: Config = serde_json::from_value(v).context("config")?;
        if let Some(list) = env(KEY_ENV) {
            cfg.ingest.auth.add_keys(&list)?;
        }
        cfg.check()?;
        Ok(cfg)
    }

    /// What does not hold across the sections: names that are none, values out of range, a
    /// destination that cannot be built.
    pub fn check(&self) -> Result<()> {
        self.ingest.check(&self.destinations)?;
        ensure!(
            self.server
                .admin_token
                .as_ref()
                .is_none_or(|t| !t.expose().trim().is_empty()),
            "server.admin_token: not empty (an empty token lets every request in as the admin)"
        );
        ensure!(
            self.ingest.ack.mode == AckMode::Received || !self.ingest.ack.timeout.0.is_zero(),
            "ingest.ack.timeout: above 0 (`delivered` would answer every request 503)"
        );
        ensure!(
            self.limits.memory_bytes.0 >= 1,
            "limits.memory_bytes: at least 1 (a router with none answers 429 to everything)"
        );
        ensure!(
            self.limits.max_connections >= 1,
            "limits.max_connections: at least 1 (a router with none closes every connection)"
        );
        ensure!(
            self.limits.max_request_bytes.0 >= 1,
            "limits.max_request_bytes: at least 1"
        );
        for (name, t) in &self.transforms {
            transform::check(name, t)?;
        }
        for (name, d) in &self.destinations {
            ensure!(
                valid_name(name),
                "destinations.{name}: a name of 1 to 64 of a-z, 0-9, _ and -"
            );
            d.check().with_context(|| format!("destinations.{name}"))?;
        }
        crate::sink::check_links(&self.destinations)?;
        self.routing.check(
            &self.destinations.keys().cloned().collect(),
            &self.transforms,
        )?;
        Ok(())
    }
}

impl IngestConfig {
    fn check(&self, destinations: &BTreeMap<String, DestinationConfig>) -> Result<()> {
        ensure!(
            self.ack.mode == AckMode::Received || destinations.values().any(|d| d.required),
            "ingest.ack.mode: `delivered` waits for the destinations with `required: true`, and none is"
        );
        for h in self.passthrough_headers.iter().chain([&self.auth.header]) {
            ensure!(hyper_header_name(h), "{h:?} is no header's name");
        }
        let a = &self.auth;
        let key_header = match a.mode {
            AuthMode::None => None,
            AuthMode::Bearer => Some("authorization"),
            AuthMode::Header => Some(a.header.as_str()),
        };
        for h in &self.passthrough_headers {
            ensure!(
                !FRAMING.iter().any(|f| f.eq_ignore_ascii_case(h)),
                "ingest.passthrough_headers: {h:?} frames or signs the request to a destination, and cannot be passed on"
            );
            ensure!(
                key_header.is_none_or(|k| !k.eq_ignore_ascii_case(h)),
                "ingest.passthrough_headers: {h:?} carries the router's own key (ingest.auth) and would be sent to every destination"
            );
        }
        ensure!(
            a.mode == AuthMode::None || !a.keys.is_empty(),
            "ingest.auth.keys: `{}` auth needs at least one key",
            if a.mode == AuthMode::Bearer {
                "bearer"
            } else {
                "header"
            }
        );
        for (key, k) in &a.keys {
            ensure!(!key.is_empty(), "ingest.auth.keys: an empty key");
            ensure!(
                !k.tenant.is_empty(),
                "ingest.auth.keys.<key>.tenant: not empty"
            );
            ensure!(
                k.environment.as_deref() != Some(""),
                "ingest.auth.keys.<key>.environment: not empty"
            );
            ensure!(
                k.rate_limit.is_none_or(|r| r.per_second >= 1),
                "ingest.auth.keys.<key>.rate_limit.per_second: at least 1"
            );
            for c in &k.allowed_cidrs {
                crate::net::parse_cidr(c).context("ingest.auth.keys.<key>.allowed_cidrs")?;
            }
        }
        Ok(())
    }
}

/// Headers the router sets on its own sends: a passed-through copy would contradict them.
const FRAMING: [&str; 11] = [
    "host",
    "content-length",
    "content-type",
    "content-encoding",
    "transfer-encoding",
    "connection",
    "te",
    "upgrade",
    "keep-alive",
    "idempotency-key",
    "x-router-signature",
];

fn hyper_header_name(h: &str) -> bool {
    !h.is_empty()
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// `url` as an operator may see it: no login, query or fragment, and a path segment that looks
/// like a token (over 20 bytes, or 16 or more mixing letters and digits) as `***`. Empty if it
/// does not parse.
pub fn public_url(url: &str) -> String {
    let Ok(u) = url::Url::parse(url) else {
        return String::new();
    };
    let Some(host) = u.host_str() else {
        return String::new();
    };
    let mut out = format!("{}://{host}", u.scheme());
    if let Some(p) = u.port() {
        out += &format!(":{p}");
    }
    for seg in u.path().split('/').skip(1) {
        let mixed = seg.len() >= 16
            && seg.bytes().any(|b| b.is_ascii_digit())
            && seg.bytes().any(|b| b.is_ascii_alphabetic());
        out.push('/');
        out.push_str(if seg.len() > 20 || mixed { "***" } else { seg });
    }
    out
}

/// The config text as JSON for an operator to read: references (`${secret:x}`) as written, and
/// anything that looks like a credential written in place (a key, secret, token, password or
/// authorization, a `headers` value, an `ingest.auth.keys` name) as `<redacted>`.
pub fn redacted(text: &str) -> Result<Json> {
    /// `scheme://user:pw@host` as `scheme://***@host`, wherever it is in `s` (also in a list).
    fn hide_userinfo(s: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(i) = rest.find("://") {
            let (head, tail) = rest.split_at(i + 3);
            out.push_str(head);
            let end = tail
                .find(|c: char| c == '/' || c == ',' || c.is_whitespace())
                .unwrap_or(tail.len());
            match tail[..end].rfind('@') {
                Some(at) => {
                    out.push_str("***");
                    out.push_str(&tail[at..end]);
                }
                None => out.push_str(&tail[..end]),
            }
            rest = &tail[end..];
        }
        out.push_str(rest);
        out
    }
    fn walk(v: &mut Json, name: &str) {
        let sensitive = ["key", "secret", "token", "password", "authorization"]
            .iter()
            .any(|w| name.to_ascii_lowercase().contains(w));
        match v {
            Json::String(s) if (sensitive || name == "headers") && !s.contains("${") => {
                *s = "<redacted>".into()
            }
            Json::String(s) if name.ends_with("url") && !s.contains("${") => *s = public_url(s),
            Json::String(s) if s.contains("://") && !s.contains("${") => *s = hide_userinfo(s),
            Json::Object(m) => {
                for (i, (k, mut x)) in std::mem::take(m).into_iter().enumerate() {
                    // (a value under `headers` is a header's value; a name under `keys` is a key)
                    walk(&mut x, if name == "headers" { "headers" } else { &k });
                    let k = match name == "keys" && !k.contains("${") {
                        true => format!("<redacted {}>", i + 1),
                        false => k,
                    };
                    m.insert(k, x);
                }
            }
            Json::Array(a) => a.iter_mut().for_each(|x| walk(x, name)),
            _ => {}
        }
    }
    let mut v: Json = serde_yaml_ng::from_str(text).context("not valid YAML or JSON")?;
    walk(&mut v, "");
    Ok(v)
}

fn valid_name(n: &str) -> bool {
    (1..=64).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

thread_local! {
    /// The values `interpolate_str` put in during the `Config::parse` on this thread.
    static SUBSTITUTED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn interpolate(
    v: &mut Json,
    env: &dyn Fn(&str) -> Option<String>,
    secrets: Option<&Path>,
    at: &str,
) -> Result<()> {
    match v {
        Json::String(s) => *s = interpolate_str(s, env, secrets).with_context(|| at.to_string())?,
        Json::Array(a) => {
            for (i, x) in a.iter_mut().enumerate() {
                interpolate(x, env, secrets, &format!("{at}[{i}]"))?;
            }
        }
        Json::Object(m) => {
            // (a key may be a secret too: `ingest.auth.keys`)
            for (k, mut x) in std::mem::take(m) {
                interpolate(&mut x, env, secrets, &format!("{at}.{k}"))?;
                let key = match k.contains("${") {
                    true => {
                        interpolate_str(&k, env, secrets).with_context(|| format!("{at}.{k}"))?
                    }
                    false => k,
                };
                m.insert(key, x);
            }
        }
        _ => {}
    }
    Ok(())
}

/// `s` with each `${env:NAME}`, `${file:/path}` and `${secret:name}` put in. An error, and the
/// warning for an empty one, names the reference, never a value.
pub fn interpolate_str(
    s: &str,
    env: &dyn Fn(&str) -> Option<String>,
    secrets: Option<&Path>,
) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let end = after.find('}').context("a ${ with no }")?;
        let (kind, arg) = after[..end]
            .split_once(':')
            .context("a ${…} that is none of env:, file:, secret:")?;
        let value = match kind {
            "env" => env(arg).with_context(|| format!("${{env:{arg}}}: not set"))?,
            "file" => read_value(Path::new(arg)).with_context(|| format!("${{file:{arg}}}"))?,
            "secret" => {
                ensure!(
                    !arg.is_empty()
                        && arg
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                    "${{secret:{arg}}}: a name of letters, digits, . _ and -"
                );
                let dir = secrets.context("${secret:…} needs server.secrets_dir")?;
                read_value(&dir.join(arg)).with_context(|| format!("${{secret:{arg}}}"))?
            }
            k => bail!("${{{k}:…}}: none of env:, file:, secret:"),
        };
        // (a warning: refused, an unused destination's empty key would stop a router that ran)
        if value.trim().is_empty() {
            tracing::warn!("${{{kind}:{arg}}}: its value is empty");
        }
        // ponytail: a value under 4 bytes is not scrubbed from errors (it would eat the message)
        if value.len() >= 4 {
            SUBSTITUTED.with(|s| s.borrow_mut().push(value.clone()));
        }
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A file's text, without its trailing newline (an editor's, or `echo`'s).
fn read_value(p: &Path) -> Result<String> {
    let t = std::fs::read_to_string(p).context("unreadable")?;
    Ok(t.strip_suffix('\n')
        .map(|t| t.strip_suffix('\r').unwrap_or(t))
        .unwrap_or(&t)
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    /// Why: an empty file is a valid config of defaults, so a first run needs no ceremony.
    /// Why: a mistyped field whose value is a secret must not echo the secret in its error.
    #[test]
    fn an_error_never_quotes_an_interpolated_secret() {
        let env = |n: &str| (n == "X").then(|| "supersecret".to_string());
        for field in [
            "shutdown: {drain: '${env:X}'}",
            "limits: {memory_bytes: '${env:X}'}",
            "server: {admin: '${env:X}'}",
        ] {
            let e = format!("{:#}", Config::parse(field, &env).unwrap_err());
            assert!(!e.contains("supersecret"), "{field}: {e}");
        }
    }

    #[test]
    fn an_empty_config_is_the_defaults() {
        let c = Config::parse("", &no_env).unwrap();
        assert_eq!(c.server.otlp_http.port(), 4318);
        assert_eq!(
            (c.server.admin.port(), c.server.metrics.port()),
            (8888, 9464)
        );
        assert_eq!(c.shutdown.drain.0, Duration::from_secs(20));
        assert!(c.destinations.is_empty());
    }

    /// Why: a limit of zero is a router that answers 429 to everything or closes every connection;
    /// the config that says so is refused at load, not found out at the first request.
    #[test]
    fn a_limit_that_leaves_the_router_unable_to_serve_is_refused() {
        for bad in ["limits: {memory_bytes: 0}", "limits: {max_connections: 0}"] {
            assert!(Config::parse(bad, &no_env).is_err(), "{bad}");
        }
    }

    /// Why: an empty `admin_token` (a `${env:X}` that is set but empty, say) would let a request
    /// with no `Authorization` header in as the admin, and an `ack.timeout` of zero would answer
    /// every request 503: both are refused at load.
    #[test]
    fn an_empty_admin_token_and_a_zero_ack_timeout_are_refused() {
        let env = |n: &str| (n == "EMPTY").then(String::new);
        for bad in [
            "server: {admin_token: ''}",
            "server: {admin_token: '${env:EMPTY}'}",
            "destinations: {a: {url: 'https://x.example.com', required: true}}\ningest: {ack: {mode: delivered, timeout: 0s}}",
        ] {
            assert!(Config::parse(bad, &env).is_err(), "{bad}");
        }
        assert!(Config::parse("server: {admin_token: 's3cret'}", &env).is_ok());
    }

    /// Why: a passthrough of a header that frames or signs the outbound request (its length, its
    /// encoding, the router's own) would corrupt every send to a destination, so it is refused at load.
    #[test]
    fn framing_headers_cannot_be_passed_through() {
        for h in [
            "Content-Length",
            "content-encoding",
            "Content-Type",
            "host",
            "transfer-encoding",
            "connection",
            "idempotency-key",
            "x-router-signature",
        ] {
            let text = format!("ingest: {{passthrough_headers: ['{h}']}}");
            assert!(Config::parse(&text, &no_env).is_err(), "{h}");
        }
        let ok = "ingest: {passthrough_headers: [Authorization, x-api-key]}";
        assert!(Config::parse(ok, &no_env).is_ok());
    }

    /// Why: a passthrough of the header auth reads its key from would send each request's ingest
    /// key, the router's own secret, to every destination with its spans.
    #[test]
    fn the_header_auth_reads_cannot_be_passed_through() {
        let t = |auth: &str, h: &str| {
            format!(
                "ingest: {{auth: {{{auth}, keys: {{k: {{tenant: t}}}}}}, passthrough_headers: [{h}]}}"
            )
        };
        for (auth, h) in [
            ("mode: bearer", "authorization"),
            ("mode: bearer", "Authorization"),
            ("mode: header, header: x-k", "X-K"),
        ] {
            let e = format!("{:#}", Config::parse(&t(auth, h), &no_env).unwrap_err());
            assert!(
                e.contains("carries the router's own key"),
                "{auth} {h}: {e}"
            );
        }
        for (auth, h) in [
            ("mode: none", "authorization"),
            ("mode: header", "authorization"),
        ] {
            assert!(Config::parse(&t(auth, h), &no_env).is_ok(), "{auth} {h}");
        }
        // `OPENSPANS_KEY` turns `mode: none` into bearer, so the same passthrough is refused then.
        let key = |n: &str| (n == "OPENSPANS_KEY").then(|| "k1-0123456789abcdef".to_string());
        let e = Config::parse("ingest: {passthrough_headers: [authorization]}", &key).unwrap_err();
        assert!(
            format!("{e:#}").contains("carries the router's own key"),
            "{e:#}"
        );
    }

    /// Why: a typo in a key is an error at start, not a setting silently ignored.
    #[test]
    fn unknown_fields_are_refused_everywhere() {
        for bad in [
            "bogus: 1",
            "server: {otlp_htp: '0.0.0.0:1'}",
            "limits: {memory: 1}",
            "destinations: {a: {url: 'https://x.example.com', retries: 3}}",
            "transforms: {t: {redact: {pattern: [a]}}}",
            "routing: {routes: [{name: r, to: [a], tp: 1}]}",
        ] {
            let e = Config::parse(bad, &no_env).unwrap_err();
            assert!(
                format!("{e:#}").contains("unknown field") || format!("{e:#}").contains("config"),
                "{bad}: {e:#}"
            );
        }
    }

    /// Why: a secret is referenced, never written in the config; each form puts in what it names
    /// and a missing one is an error naming the reference, not its value.
    #[test]
    fn env_file_and_secret_references_are_put_in() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("key"), "s3cret\n").unwrap();
        std::fs::write(dir.path().join("plain.txt"), "from-file").unwrap();
        let env = |n: &str| (n == "HOST").then(|| "api.example.com".to_string());
        let text = format!(
            "server: {{secrets_dir: {d}}}\ndestinations:\n  a:\n    url: https://${{env:HOST}}/v1/traces\n    headers:\n      x-key: ${{secret:key}}\n      x-file: ${{file:{d}/plain.txt}}\n",
            d = dir.path().display()
        );
        let c = Config::parse(&text, &env).unwrap();
        let a = &c.destinations["a"];
        assert_eq!(a.url.as_deref(), Some("https://api.example.com/v1/traces"));
        assert_eq!(a.headers["x-key"].expose(), "s3cret");
        assert_eq!(a.headers["x-file"].expose(), "from-file");
        assert!(
            !format!("{c:?}").contains("s3cret"),
            "a secret is never printed"
        );
        let missing = text.replace("${env:HOST}", "${env:NOPE}");
        let e = format!("{:#}", Config::parse(&missing, &env).unwrap_err());
        assert!(e.contains("${env:NOPE}") && e.contains("not set"), "{e}");
        let e = format!(
            "{:#}",
            Config::parse(&text.replace("secret:key", "secret:../key"), &env).unwrap_err()
        );
        assert!(e.contains("a name of letters"), "{e}");
        let no_dir =
            "destinations: {a: {url: 'https://x.example.com', headers: {k: '${secret:key}'}}}";
        assert!(format!("{:#}", Config::parse(no_dir, &env).unwrap_err()).contains("secrets_dir"));
    }

    /// Why: `ack: delivered` is built: it needs a required destination, and the ingest sections parse.
    #[test]
    fn the_ingest_section_is_read_whole() {
        let key_env = |n: &str| (n == "K").then(|| "s3".to_string());
        let c = Config::parse(
            "ingest:\n  ack: {mode: delivered, timeout: 2s}\n  passthrough_headers: [x-vendor-key]\n  auth:\n    mode: bearer\n    keys:\n      '${env:K}': {tenant: acme, environment: prod, rate_limit: {per_second: 5}, allowed_cidrs: ['10.0.0.0/8']}\n  json_logs: {generic: {fields: {id: a.b}}}\nserver: {otlp_grpc: '127.0.0.1:1', admin_token: tok}\ndestinations: {a: {url: 'https://x.example.com', required: true}}",
            &key_env,
        )
        .unwrap();
        assert_eq!(
            (c.ingest.ack.mode, c.ingest.ack.timeout.0),
            (AckMode::Delivered, Duration::from_secs(2))
        );
        assert_eq!(
            c.ingest.auth.keys["s3"].tenant, "acme",
            "a key written as a reference is put in"
        );
        assert_eq!(c.ingest.auth.header, "x-router-key");
        assert_eq!(c.ingest.json_logs.generic.fields["id"], "a.b");
        assert_eq!(c.server.otlp_grpc.port(), 1);
        assert_eq!(
            Config::parse("", &no_env).unwrap().server.otlp_grpc.port(),
            4317
        );
        assert_eq!(
            Config::parse("", &no_env).unwrap().ingest.ack.timeout.0,
            Duration::from_secs(5)
        );
    }

    /// Why: a credential in the userinfo of any address (`servers`, `brokers`, `endpoint`, `url`,
    /// anything) must not reach `/v1/admin/config`.
    #[test]
    fn userinfo_is_redacted_in_every_address() {
        let v = redacted(
            "destinations:\n  n: {kind: nats, servers: 'nats://bob:pw1@h1:4222,tls://tok2@h2:4222'}\n  k: {kind: kafka, brokers: 'k1:9092'}\n  s: {kind: s3, endpoint: 'https://AK:SK3@minio:9000/x'}\n  w: {url: 'https://u:pw4@x.example.com/p'}\n  note: {description: 'see postgres://adm:pw5@db/x here'}\n",
        )
        .unwrap()
        .to_string();
        for leaked in ["pw1", "tok2", "SK3", "pw4", "pw5", "bob", "adm"] {
            assert!(!v.contains(leaked), "{leaked} in {v}");
        }
        assert!(v.contains("nats://***@h1:4222,tls://***@h2:4222"), "{v}");
        assert!(v.contains("https://***@minio:9000/x"), "{v}");
        assert!(v.contains("k1:9092"), "{v}");
    }

    /// Why: the admin API shows the config an operator wrote, and no credential written in place.
    #[test]
    fn the_config_shown_holds_no_credential() {
        let v = redacted(
            "server: {admin_token: hunter2}\ningest:\n  auth: {mode: bearer, keys: {sk-live-1: {tenant: acme}, '${secret:k2}': {tenant: b}}}\ndestinations:\n  a:\n    url: https://x.example.com\n    api_key: abc123\n    secret_key: ${secret:sk}\n    headers: {authorization: Bearer zzz, x-ref: '${env:H}'}\n",
        )
        .unwrap();
        let t = v.to_string();
        let v2 = redacted("destinations:\n  a:\n    url: https://user:pw@x.example.com:4318/v1/abcdef0123456789abcdef/traces?token=t0k\n    logs_url: https://y.example.com/hook/0123456789abcdef\n").unwrap().to_string();
        assert!(
            v2.contains("https://x.example.com:4318/v1/***/traces\""),
            "{v2}"
        );
        assert!(v2.contains("https://y.example.com/hook/***\""), "{v2}");
        assert!(!v2.contains("t0k") && !v2.contains("pw@"), "{v2}");
        for leaked in ["hunter2", "sk-live-1", "abc123", "zzz"] {
            assert!(!t.contains(leaked), "{leaked} in {t}");
        }
        for kept in [
            "${secret:sk}",
            "${secret:k2}",
            "${env:H}",
            "acme",
            "https://x.example.com",
        ] {
            assert!(t.contains(kept), "{kept} not in {t}");
        }
    }

    /// Why: `ack: delivered` with no `required` destination would answer 200 for nothing.
    #[test]
    fn ack_delivered_needs_a_required_destination() {
        let t = |req: &str| {
            format!(
                "ingest: {{ack: {{mode: delivered}}}}\ndestinations:\n  a: {{url: 'https://x.example.com', {req}}}\n"
            )
        };
        let e = Config::parse(&t(""), &no_env).unwrap_err().to_string();
        assert!(e.contains("required"), "{e}");
        assert!(Config::parse(&t("required: true"), &no_env).is_ok());
    }

    /// Why: durations and sizes are written as an operator says them.
    #[test]
    fn durations_and_sizes_are_parsed() {
        assert_eq!(parse_duration("200ms").unwrap(), Duration::from_millis(200));
        assert_eq!(parse_duration("20s").unwrap(), Duration::from_secs(20));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("5").unwrap(), Duration::from_secs(5));
        assert!(parse_duration("5 days").is_err() && parse_duration("x").is_err());
        assert_eq!(parse_bytes("16MiB").unwrap(), 16 << 20);
        assert_eq!(parse_bytes("2GB").unwrap(), 2_000_000_000);
        assert_eq!(parse_bytes("100").unwrap(), 100);
        assert!(parse_bytes("1TB").is_err() && parse_bytes("MiB").is_err());
        let c = Config::parse(
            "limits: {memory_bytes: 1GiB}\nshutdown: {drain: 3s}",
            &no_env,
        )
        .unwrap();
        assert_eq!(
            (c.limits.memory_bytes.0, c.shutdown.drain.0),
            (1 << 30, Duration::from_secs(3))
        );
    }

    /// Why: `OPENSPANS_KEY` is how a one-click deploy closes ingest. Set, it only ever adds keys
    /// and turns auth on; a key the file names keeps its tenant; an empty or short one refuses to load.
    #[test]
    fn openspans_key_adds_keys_and_never_leaves_ingest_open() {
        let (k1, k2) = ("k1-0123456789abcdef", "k2-0123456789abcdef");
        let key = |v: &'static str| move |n: &str| (n == "OPENSPANS_KEY").then(|| v.to_string());
        let c = Config::parse("", &key("k1-0123456789abcdef, k2-0123456789abcdef,")).unwrap();
        assert_eq!(c.ingest.auth.mode, AuthMode::Bearer);
        assert_eq!(c.ingest.auth.keys.keys().collect::<Vec<_>>(), [k1, k2]);
        assert_eq!(c.ingest.auth.keys[k1].tenant, "default");

        let file = "ingest: {auth: {mode: header, keys: {k2-0123456789abcdef: {tenant: acme}}}}";
        let c = Config::parse(file, &key("k1-0123456789abcdef,k2-0123456789abcdef")).unwrap();
        assert_eq!(c.ingest.auth.mode, AuthMode::Header);
        assert_eq!(
            (
                &*c.ingest.auth.keys[k1].tenant,
                &*c.ingest.auth.keys[k2].tenant
            ),
            ("default", "acme")
        );

        for bad in ["", " , ", "short-key", "k1-0123456789abcdef,short-key"] {
            let e = format!("{:#}", Config::parse("", &key(bad)).unwrap_err());
            assert!(e.contains("OPENSPANS_KEY"), "{bad:?}: {e}");
            assert!(!e.contains("short-key") && !e.contains(k1), "{bad:?}: {e}");
        }
    }

    /// Why: a config that would fail at a send is refused when it loads.
    #[test]
    fn a_config_that_would_not_hold_is_refused() {
        for bad in [
            "ingest: {ack: {mode: delivered}}\ndestinations: {a: {url: 'https://x.example.com'}}",
            "ingest: {auth: {mode: bearer}}",
            "ingest: {auth: {mode: header, header: 'x y', keys: {k: {tenant: t}}}}",
            "ingest: {auth: {mode: bearer, keys: {k: {tenant: t, allowed_cidrs: [nope]}}}}",
            "ingest: {auth: {mode: bearer, keys: {k: {tenant: t, rate_limit: {per_second: 0}}}}}",
            "ingest: {auth: {mode: bearer, keys: {k: {tenant: t, environment: ''}}}}",
            "ingest: {passthrough_headers: ['a b']}",
            "destinations: {A: {url: 'https://x.example.com'}}",
            "destinations: {a: {}}",
            "destinations: {a: {url: 'http://x.example.com'}}",
            "destinations: {a: {preset: nope}}",
            "routing: {routes: [{name: r, to: [missing]}]}",
            "destinations: {a: {url: 'https://x.example.com'}}\nrouting: {routes: [{name: r, to: [a], transforms: [missing]}]}",
        ] {
            assert!(Config::parse(bad, &no_env).is_err(), "{bad}");
        }
    }
}
