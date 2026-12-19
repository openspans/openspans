//! Presets: a vendor's url and headers from the few fields it needs, so an operator writes
//! `preset: langfuse` and keys, not endpoints. A preset is a row of data (`PRESETS`): its url is
//! an origin template plus a path, its headers are templates, and `{name}` is the field `name`
//! (`{region}` is looked up in the row's `regions`; `{basic:a:b}` is the Base64 of `a:b`). Add a
//! preset by adding a row, and a line in docs/destinations.md.
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;

use super::{DestinationConfig, Kind, Target};
use crate::config::Secret;
use crate::map::Mapping;

#[derive(Debug)]
pub struct PresetInfo {
    pub name: &'static str,
    /// `otlp` or `webhook`: the sink it is spoken by.
    pub kind: &'static str,
    /// Fields the operator must set (`url` among them where the preset has no endpoint of its own).
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
    pub docs: &'static str,
    /// What was checked, and what was not.
    pub verified: &'static str,
    /// The endpoint is `origin` then `path`; the operator's `url` replaces `origin`.
    pub origin: &'static str,
    pub path: &'static str,
    /// `{region}` by region name; the first is the default.
    pub regions: &'static [(&'static str, &'static str)],
    pub defaults: &'static [(&'static str, &'static str)],
    /// Name (a leading `?`: left out where a field it needs is not set) and value template.
    pub headers: &'static [(&'static str, &'static str)],
    pub protobuf_only: bool,
    /// The most bytes of a request (0: none known).
    pub max_body: u64,
    /// A webhook's message format.
    pub format: &'static str,
    /// The dialect its reader wants, unless the destination sets `map`.
    pub map: Mapping,
}

impl PresetInfo {
    pub fn kind(&self) -> Kind {
        match self.kind {
            "webhook" => Kind::Webhook,
            _ => Kind::Otlp,
        }
    }
}

const NONE: PresetInfo = PresetInfo {
    name: "",
    kind: "otlp",
    required: &[],
    optional: &[],
    docs: "",
    verified: V_DOCS,
    origin: "",
    path: "/v1/traces",
    regions: &[],
    defaults: &[],
    headers: &[],
    protobuf_only: false,
    max_body: 0,
    format: "",
    map: Mapping::None,
};

const V_DOCS: &str = "unverified as of 2026-12-17: from the vendor's docs and deltapack's table; not checked against a live account; tier 2 smoke when its secrets are set";
const V_SMOKE: &str =
    "verified 2026-12-17: a container of it runs in the smoke test (deploy/integrations)";
const V_CI: &str =
    "verified 2026-12-17: a container of it runs in e2e (deploy/compose/e2e) and the smoke test";
const V_CODE: &str = "unverified as of 2026-12-19: read from the project's own ingest code and docs; not run against it";
const V_DD: &str = "unverified as of 2026-12-17: Datadog's docs read 16 Dec 2026; their intake host is per site and not listed, so `otlp.{site}` is not checked live; tier 2 smoke when `DD_API_KEY` is set";

macro_rules! row {
    ($($k:ident: $v:expr),* $(,)?) => { PresetInfo { $($k: $v,)* ..NONE } };
}

pub static PRESETS: [PresetInfo; 40] = [
    row! { name: "otel_collector", required: &["url"], docs: "https://opentelemetry.io/docs/collector/", verified: V_CI },
    row! { name: "jaeger", required: &["url"], docs: "https://www.jaegertracing.io/docs/latest/apis/#opentelemetry-protocol-stable", verified: V_CI },
    row! { name: "tempo", required: &["url"], docs: "https://grafana.com/docs/tempo/latest/api_docs/", verified: V_SMOKE },
    row! { name: "lotel", required: &["url", "api_key"],
    docs: "https://lotel.io/docs/sending-telemetry/", verified: "unverified as of 2026-12-19: lotel's docs, read 19 Dec 2026; not checked against a running lotel",
    headers: &[("authorization", "Bearer {api_key}")] },
    row! { name: "ai_observer", required: &["url"], optional: &["api_key"], max_body: 10 << 20,
    docs: "https://github.com/tobilg/ai-observer#readme", verified: V_CODE,
    headers: &[("?authorization", "Bearer {api_key}")] },
    row! { name: "clawmetry", required: &["url"], optional: &["api_key"], max_body: 8 << 20,
    docs: "https://github.com/vivekchand/clawmetry/blob/main/docs/OPENTELEMETRY.md", verified: "verified 2026-12-20: by hand, end to end against clawmetry 0.12.972 from PyPI (OTLP/JSON traces stored; protobuf refused without its [otel] extra); not in CI",
    headers: &[("?x-clawmetry-key", "{api_key}")] },
    row! { name: "magpie", required: &["url"], optional: &["api_key"], max_body: 64 << 20,
    docs: "https://github.com/magpiedb/magpie/blob/main/crates/server/docs/reference.md", verified: "verified 2026-12-20: by hand, end to end against magpie-server 0.2.1 built from source (traces stored with and without --auth keys; a wrong key and its host check refuse); not in CI",
    headers: &[("?authorization", "Bearer {api_key}")] },
    row! { name: "otelop", required: &["url"], max_body: 20 << 20,
    docs: "https://github.com/mashiro/otelop#readme", verified: V_CODE },
    row! { name: "spoor", required: &["url"], max_body: 8 << 20,
    docs: "https://github.com/jhisse/spoor#readme", verified: V_CODE },
    row! { name: "langfuse", required: &["public_key", "secret_key"], optional: &["region", "url"],
    docs: "https://langfuse.com/docs/opentelemetry/get-started", verified: "verified 2026-12-17: end to end by deltapack, tier 2 smoke when secrets are set",
    origin: "https://{region}", regions: &[("eu", "cloud.langfuse.com"), ("us", "us.cloud.langfuse.com")],
    path: "/api/public/otel/v1/traces",
    headers: &[("authorization", "Basic {basic:public_key:secret_key}"), ("x-langfuse-ingestion-version", "4")] },
    row! { name: "phoenix", required: &["url"], optional: &["api_key"],
    docs: "https://arize.com/docs/phoenix/tracing/llm-traces-1/trace-via-otlp", verified: V_CI,
    headers: &[("?authorization", "Bearer {api_key}")] },
    row! { name: "arize_ax", required: &["space_id", "api_key"],
    docs: "https://arize.com/docs/ax/concepts/otel-openinference/exporter", verified: "unverified as of 2026-12-17: Arize's exporter docs, read 16 Dec 2026; not checked against a live account; tier 2 smoke when secrets are set",
    origin: "https://otlp.arize.com", headers: &[("arize-space-id", "{space_id}"), ("authorization", "{api_key}")] },
    row! { name: "langsmith", required: &["api_key"], optional: &["region", "project", "url"],
    docs: "https://docs.smith.langchain.com/observability/how_to_guides/trace_with_opentelemetry", verified: V_DOCS,
    origin: "https://{region}", regions: &[("us", "api.smith.langchain.com"), ("eu", "eu.api.smith.langchain.com")],
    path: "/otel/v1/traces", headers: &[("x-api-key", "{api_key}"), ("?Langsmith-Project", "{project}")] },
    row! { name: "braintrust", required: &["api_key", "project_id"], optional: &["url"],
    docs: "https://www.braintrust.dev/docs/integrations/sdk-integrations/opentelemetry", verified: V_DOCS,
    origin: "https://api.braintrust.dev", path: "/otel/v1/traces",
    headers: &[("authorization", "Bearer {api_key}"), ("x-bt-parent", "project_id:{project_id}")] },
    row! { name: "opik", required: &["api_key"], optional: &["project", "workspace", "url"],
    docs: "https://www.comet.com/docs/opik/tracing/opentelemetry/overview", verified: V_DOCS,
    origin: "https://www.comet.com/opik", path: "/api/v1/private/otel/v1/traces",
    headers: &[("authorization", "{api_key}"), ("?projectName", "{project}"), ("?Comet-Workspace", "{workspace}")] },
    row! { name: "weave", required: &["api_key"], optional: &["url"],
    docs: "https://weave-docs.wandb.ai/guides/tracking/otel", verified: V_DOCS,
    origin: "https://trace.wandb.ai", path: "/otel/v1/traces", protobuf_only: true,
    headers: &[("wandb-api-key", "{api_key}")] },
    row! { name: "mlflow", required: &["url", "experiment_id"],
    docs: "https://mlflow.org/docs/latest/genai/tracing/opentelemetry/", verified: V_DOCS,
    headers: &[("x-mlflow-experiment-id", "{experiment_id}")] },
    row! { name: "logfire", required: &["api_key"], optional: &["region", "url"],
    docs: "https://logfire.pydantic.dev/docs/how-to-guides/alternative-clients/", verified: V_DOCS,
    origin: "https://logfire-{region}.pydantic.dev", regions: &[("us", "us"), ("eu", "eu")],
    headers: &[("authorization", "{api_key}")] },
    row! { name: "traceloop", required: &["api_key"], optional: &["url"],
    docs: "https://www.traceloop.com/docs/openllmetry/integrations/traceloop", verified: V_DOCS,
    origin: "https://api.traceloop.com", headers: &[("authorization", "Bearer {api_key}")] },
    row! { name: "laminar", required: &["api_key"], optional: &["url"],
    docs: "https://docs.lmnr.ai/tracing/otel", verified: V_DOCS,
    origin: "https://api.lmnr.ai", headers: &[("authorization", "Bearer {api_key}")] },
    row! { name: "datadog", required: &["api_key"], optional: &["site", "url"],
    docs: "https://docs.datadoghq.com/opentelemetry/setup/agentless/traces/", verified: V_DD,
    origin: "https://otlp.{site}", defaults: &[("site", "datadoghq.com")], max_body: 15 << 20,
    headers: &[("dd-api-key", "{api_key}"), ("compute_stats", "true")] },
    row! { name: "datadog_llmobs", required: &["api_key"], optional: &["site", "url"],
    docs: "https://docs.datadoghq.com/llm_observability/instrumentation/otel_instrumentation/", verified: V_DD,
    origin: "https://otlp.{site}", defaults: &[("site", "datadoghq.com")], max_body: 15 << 20,
    headers: &[("dd-api-key", "{api_key}"), ("dd-otlp-source", "llmobs"), ("dd-llmobs-enabled", "true")] },
    row! { name: "honeycomb", required: &["api_key"], optional: &["region", "dataset", "url"],
    docs: "https://docs.honeycomb.io/send-data/opentelemetry/", verified: V_DOCS,
    origin: "https://{region}", regions: &[("us", "api.honeycomb.io"), ("eu", "api.eu1.honeycomb.io")],
    headers: &[("x-honeycomb-team", "{api_key}"), ("?x-honeycomb-dataset", "{dataset}")] },
    row! { name: "grafana_cloud", required: &["zone", "instance_id", "api_key"],
    docs: "https://grafana.com/docs/grafana-cloud/send-data/otlp/send-data-otlp/", verified: V_DOCS,
    origin: "https://otlp-gateway-{zone}.grafana.net", path: "/otlp/v1/traces",
    headers: &[("authorization", "Basic {basic:instance_id:api_key}")] },
    row! { name: "new_relic", required: &["api_key"], optional: &["region", "url"],
    docs: "https://docs.newrelic.com/docs/opentelemetry/best-practices/opentelemetry-otlp/", verified: "unverified as of 2026-12-17: docs; the 1 MB body cap is from deltapack's table; tier 2 smoke when secrets are set",
    origin: "https://{region}", regions: &[("us", "otlp.nr-data.net"), ("eu", "otlp.eu01.nr-data.net")],
    max_body: 1_000_000, headers: &[("api-key", "{api_key}")] },
    row! { name: "dynatrace", required: &["env_id", "api_key"], optional: &["url"],
    docs: "https://docs.dynatrace.com/docs/ingest-from/opentelemetry/getting-started/otlp-export", verified: V_DOCS,
    origin: "https://{env_id}.live.dynatrace.com", path: "/api/v2/otlp/v1/traces", protobuf_only: true,
    headers: &[("authorization", "Bearer {api_key}")] },
    row! { name: "signoz", required: &["api_key"], optional: &["region", "url"],
    docs: "https://signoz.io/docs/opentelemetry-collection-agents/", verified: V_DOCS,
    origin: "https://ingest.{region}.signoz.cloud:443", regions: &[("us", "us"), ("eu", "eu"), ("in", "in")],
    headers: &[("signoz-ingestion-key", "{api_key}")] },
    row! { name: "clickstack", required: &["url", "api_key"],
    docs: "https://clickhouse.com/docs/use-cases/observability/clickstack", verified: V_DOCS,
    headers: &[("authorization", "{api_key}")] },
    row! { name: "elastic", required: &["url", "api_key"],
    docs: "https://www.elastic.co/docs/solutions/observability/get-started/opentelemetry", verified: V_DOCS,
    headers: &[("authorization", "ApiKey {api_key}")] },
    row! { name: "splunk", required: &["realm", "api_key"],
    docs: "https://help.splunk.com/en/splunk-observability-cloud/manage-data/splunk-distribution-of-the-opentelemetry-collector/get-started-with-the-splunk-distribution-of-the-opentelemetry-collector/collector-components/exporters/otlphttp-exporter",
    verified: "unverified as of 2026-12-17: Splunk's OTLP/HTTP exporter docs, read 16 Dec 2026; not checked against a live account; tier 2 smoke when secrets are set",
    origin: "https://ingest.{realm}.observability.splunkcloud.com", path: "/v2/trace/otlp",
    headers: &[("x-sf-token", "{api_key}")] },
    row! { name: "axiom", required: &["api_key", "dataset"], optional: &["region", "url"],
    docs: "https://axiom.co/docs/send-data/opentelemetry", verified: "unverified as of 2026-12-17: Axiom's OpenTelemetry and edge deployment docs, read 16 Dec 2026; not checked against a live account; tier 2 smoke when secrets are set",
    origin: "https://{region}", regions: &[("us-east-1", "us-east-1.aws.edge.axiom.co"), ("eu-central-1", "eu-central-1.aws.edge.axiom.co")],
    headers: &[("authorization", "Bearer {api_key}"), ("x-axiom-dataset", "{dataset}")] },
    row! { name: "langwatch", required: &["api_key"], optional: &["url"],
    docs: "https://docs.langwatch.ai/integration/opentelemetry/guide", verified: "unverified as of 2026-12-17: to verify; tier 2 smoke when secrets are set",
    origin: "https://app.langwatch.ai", path: "/api/otel/v1/traces", headers: &[("authorization", "Bearer {api_key}")] },
    row! { name: "raindrop", required: &["api_key"], optional: &["project", "url"],
    docs: "https://raindrop.ai/docs/sdk/opentelemetry", verified: "unverified as of 2026-12-17: Raindrop's docs, read 16 Dec 2026; not checked against a live account; tier 2 smoke when secrets are set",
    origin: "https://api.raindrop.ai", map: Mapping::Genai137, max_body: 32 << 20, protobuf_only: true,
    headers: &[("authorization", "Bearer {api_key}"), ("?x-raindrop-project-id", "{project}")] },
    row! { name: "tracely", required: &["api_key"], optional: &["url"], max_body: 16 << 20,
    docs: "https://github.com/Jwuthri/Tracely-ai#readme", verified: V_CODE,
    origin: "https://api.tracely-ai.com", headers: &[("authorization", "Bearer {api_key}")] },
    row! { name: "cetra", required: &["api_key"], optional: &["region", "url"], max_body: 10 << 20,
    docs: "https://cetra.sh/docs/reference/otlp/", verified: "unverified as of 2026-12-20: its cloud hosts are not checked; self-hosted cetra 0.1.0 (af0c890) was run by hand end to end (traces stored at its main port, a wrong key refused)",
    origin: "https://{region}", regions: &[("eu", "eu1.cetra.sh"), ("us", "us1.cetra.sh")],
    headers: &[("authorization", "Bearer {api_key}")] },
    row! { name: "uncoil", required: &["api_key"], optional: &["url"], max_body: 4 << 20,
    docs: "https://github.com/Uncoil-dev/Uncoil#readme", verified: V_CODE,
    origin: "https://eu.cloud.uncoil.dev", path: "/api/otel/v1/traces",
    headers: &[("authorization", "Bearer {api_key}")] },
    row! { name: "sentry", required: &["org_id", "project_id", "public_key"],
    docs: "https://docs.sentry.io/concepts/otlp/", verified: "unverified as of 2026-12-17: Sentry's OTLP traces endpoint is from memory of its docs; tier 2 smoke when secrets are set",
    origin: "https://o{org_id}.ingest.sentry.io", path: "/api/{project_id}/integration/otlp/v1/traces",
    headers: &[("x-sentry-auth", "sentry sentry_key={public_key}")] },
    row! { name: "slack", kind: "webhook", format: "slack", required: &["url"], path: "",
    docs: "https://api.slack.com/messaging/webhooks", verified: "unverified as of 2026-12-17: a message per span, tested against a fake receiver only" },
    row! { name: "discord", kind: "webhook", format: "discord", required: &["url"], path: "",
    docs: "https://discord.com/developers/docs/resources/webhook#execute-webhook", verified: "unverified as of 2026-12-17: a message per span, tested against a fake receiver only" },
    row! { name: "pagerduty", kind: "webhook", format: "pagerduty", required: &["routing_key"], optional: &["url"],
    docs: "https://developer.pagerduty.com/docs/events-api-v2-overview", verified: "unverified as of 2026-12-17: Events API v2 trigger, tested against a fake receiver only",
    origin: "https://events.pagerduty.com", path: "/v2/enqueue" },
];

/// Every preset: for `openspans presets` and the docs.
pub fn presets() -> &'static [PresetInfo] {
    &PRESETS
}

pub fn find(name: &str) -> Result<&'static PresetInfo> {
    PRESETS.iter().find(|p| p.name == name).with_context(|| {
        format!(
            "preset {name:?}: none of {}",
            PRESETS
                .iter()
                .map(|p| p.name)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// `tpl` with each `{field}` put in; the name of the first field that has no value, if one has none.
fn render(
    tpl: &str,
    p: &PresetInfo,
    c: &DestinationConfig,
    region: &str,
) -> std::result::Result<String, String> {
    let value = |n: &str| -> Option<String> {
        match n {
            "region" => Some(region.to_string()),
            n => c.param(n).map(str::to_string).or_else(|| {
                p.defaults
                    .iter()
                    .find(|d| d.0 == n)
                    .map(|d| d.1.to_string())
            }),
        }
    };
    let mut out = String::new();
    let mut rest = tpl;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('}') else {
            out.push_str(&rest[i..]);
            rest = "";
            break;
        };
        let name = &rest[i + 1..i + j];
        match name.strip_prefix("basic:").map(|n| n.split_once(':')) {
            Some(Some((a, b))) => {
                let (x, y) = (value(a).ok_or(a)?, value(b).ok_or(b)?);
                let basic = base64::engine::general_purpose::STANDARD.encode(format!("{x}:{y}"));
                out.push_str(&basic);
            }
            _ => out.push_str(&value(name).ok_or(name)?),
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// `^[a-z0-9]([a-z0-9.-]{0,62})$`, and no `..`.
pub(crate) fn label(v: &str) -> bool {
    let b = v.as_bytes();
    (1..=63).contains(&b.len())
        && b[0].is_ascii_lowercase() | b[0].is_ascii_digit()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'-'))
        && !v.contains("..")
}

pub fn resolve(name: &str, c: &DestinationConfig) -> Result<Target> {
    let p = find(name)?;
    let region = match (p.regions.is_empty(), c.param("region")) {
        (true, _) => String::new(),
        (false, None) => p.regions[0].1.to_string(),
        (false, Some(r)) => match p.regions.iter().find(|(k, _)| *k == r) {
            Some((_, host)) => host.to_string(),
            None => bail!(
                "preset {name}: region {r:?} is none of {}",
                p.regions.iter().map(|r| r.0).collect::<Vec<_>>().join(", ")
            ),
        },
    };
    let needs = |field: String| anyhow::anyhow!("preset {name}: needs `{field}`");
    for f in p.required.iter().filter(|f| **f != "url") {
        if c.param(f).is_none() && !p.defaults.iter().any(|d| d.0 == *f) {
            return Err(needs(f.to_string()));
        }
    }
    // (a field that is put into the host or the path is one label: no `/`, `@`, `?`, `#`, `..`)
    for field in ["site", "zone", "env_id", "realm", "org_id", "project_id"] {
        let spliced = [p.origin, p.path]
            .iter()
            .any(|t| t.contains(&format!("{{{field}}}")));
        if let Some(v) = c.param(field).filter(|_| spliced) {
            ensure!(
                label(v),
                "preset {name}: `{field}` is lowercase letters, digits, `.` and `-` only"
            );
        }
    }
    let origin = match (&c.url, p.origin) {
        (Some(u), _) => u.trim_end_matches('/').to_string(),
        (None, "") => return Err(needs("url".into())),
        (None, o) => render(o, p, c, &region).map_err(needs)?,
    };
    ensure!(
        !origin.contains(['?', '#']),
        "preset {name}: `url` has no query string or fragment (the path is joined onto it)"
    );
    let path = render(p.path, p, c, &region).map_err(needs)?;
    // (a url that already names its traces path is taken as it is)
    let has_path = origin
        .split_once("://")
        .is_some_and(|(_, rest)| rest.contains('/'));
    let url = match has_path && origin.ends_with("/traces") {
        true => origin,
        false => format!("{origin}{path}"),
    };
    let mut headers = vec![];
    for (h, tpl) in p.headers {
        let (h, optional) = h.strip_prefix('?').map_or((*h, false), |h| (h, true));
        match render(tpl, p, c, &region) {
            Ok(v) => headers.push((h.to_string(), Secret::new(v))),
            Err(_) if optional => {}
            Err(f) => return Err(needs(f)),
        }
    }
    Ok(Target {
        url,
        headers,
        format: (!p.format.is_empty()).then_some(p.format),
        protobuf_only: p.protobuf_only,
        max_body: (p.max_body > 0).then_some(p.max_body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn dest(j: serde_json::Value) -> DestinationConfig {
        serde_json::from_value(j).unwrap()
    }

    fn h(t: &Target, n: &str) -> Option<String> {
        (t.headers.iter())
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.expose().to_string())
    }

    /// Why: `otel_collector` takes the collector's base and sends where it listens for traces.
    #[test]
    fn otel_collector_appends_the_traces_path_to_a_base_only() {
        for (url, want) in [
            ("http://c:4318", "http://c:4318/v1/traces"),
            ("http://c:4318/", "http://c:4318/v1/traces"),
            ("http://c:4318/custom/traces", "http://c:4318/custom/traces"),
        ] {
            let t = dest(
                serde_json::json!({"preset": "otel_collector", "url": url, "allow_private": true}),
            )
            .target()
            .unwrap();
            assert_eq!(t.url, want);
        }
        assert!(
            dest(serde_json::json!({"preset": "otel_collector"}))
                .target()
                .is_err()
        );
    }

    /// Why: a preset joins its path onto the url, which a query string would swallow.
    #[test]
    fn a_preset_url_with_a_query_is_refused() {
        let t = |u: &str| {
            dest(serde_json::json!({"preset": "otel_collector", "url": u, "allow_private": true}))
                .target()
        };
        assert!(t("http://c:4318/base").is_ok());
        assert!(t("http://c:4318?token=1").is_err());
        assert!(t("http://c:4318/v1/traces#x").is_err());
    }

    /// Why: a field put into the host or path of a vendor's URL must not be able to change the host
    /// (`evil.com/x#`, `a@evil.com`) or climb the path.
    #[test]
    fn fields_spliced_into_the_url_are_a_label() {
        for (preset, field, extra) in [
            ("datadog", "site", serde_json::json!({"api_key": "k"})),
            (
                "grafana_cloud",
                "zone",
                serde_json::json!({"instance_id": "1", "api_key": "k"}),
            ),
            ("dynatrace", "env_id", serde_json::json!({"api_key": "k"})),
            ("splunk", "realm", serde_json::json!({"api_key": "k"})),
            (
                "sentry",
                "org_id",
                serde_json::json!({"project_id": "2", "public_key": "k"}),
            ),
            (
                "sentry",
                "project_id",
                serde_json::json!({"org_id": "2", "public_key": "k"}),
            ),
        ] {
            for bad in ["evil.com/x#", "a@evil.com", "..", "A.com", "x/y", "x?y", ""] {
                let mut j = extra.clone();
                j["preset"] = preset.into();
                j[field] = bad.into();
                assert!(dest(j).target().is_err(), "{preset}.{field} = {bad:?}");
            }
            let mut j = extra.clone();
            j["preset"] = preset.into();
            j[field] = "us5.dd-1".into();
            assert!(dest(j).target().is_ok(), "{preset}.{field}");
        }
    }

    /// Why: Langfuse reads Basic auth of the key pair and a version header; its region picks the host,
    /// a self-hosted `url` replaces it, and an operator's own header wins over the preset's.
    #[test]
    fn langfuse_fills_its_url_and_headers() {
        let keys =
            serde_json::json!({"preset": "langfuse", "public_key": "pk", "secret_key": "sk"});
        let t = dest(keys.clone()).target().unwrap();
        assert_eq!(
            t.url,
            "https://cloud.langfuse.com/api/public/otel/v1/traces"
        );
        assert_eq!(h(&t, "authorization").as_deref(), Some("Basic cGs6c2s="));
        assert_eq!(h(&t, "x-langfuse-ingestion-version").as_deref(), Some("4"));
        let us = dest(serde_json::json!({"preset": "langfuse", "public_key": "a", "secret_key": "b", "region": "us"})).target().unwrap();
        assert!(us.url.starts_with("https://us.cloud.langfuse.com/"));
        let own = dest(serde_json::json!({"preset": "langfuse", "public_key": "a", "secret_key": "b", "url": "https://lf.internal/", "headers": {"Authorization": "x"}})).target().unwrap();
        assert_eq!(own.url, "https://lf.internal/api/public/otel/v1/traces");
        assert_eq!(h(&own, "Authorization").as_deref(), Some("x"));
        assert_eq!(
            own.headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .count(),
            1
        );
        for bad in [
            serde_json::json!({"preset": "langfuse", "public_key": "a"}),
            serde_json::json!({"preset": "langfuse", "public_key": "a", "secret_key": "b", "region": "mars"}),
            serde_json::json!({"preset": "nope"}),
        ] {
            assert!(dest(bad.clone()).target().is_err(), "{bad}");
        }
    }

    fn sample(p: &PresetInfo) -> DestinationConfig {
        let mut j = serde_json::json!({"preset": p.name});
        for f in p.required {
            j[*f] = match *f {
                "url" => "https://example.com".into(),
                f => format!("{}-value", f.replace('_', "-")).into(),
            };
        }
        dest(j)
    }

    /// Why: every row of the table must work as an operator would use it: the fields it names
    /// are enough, the url is https (the webhooks' own `url` aside) and nothing is left unfilled.
    #[test]
    fn every_preset_resolves_from_its_required_fields() {
        let names: BTreeSet<_> = presets().iter().map(|p| p.name).collect();
        assert_eq!(names.len(), presets().len(), "names are unique");
        for p in presets() {
            let c = sample(p);
            c.check().unwrap_or_else(|e| panic!("{}: {e:#}", p.name));
            let t = c.target().unwrap();
            assert!(
                !t.url.contains('{') && !t.url.contains('}'),
                "{}: {}",
                p.name,
                t.url
            );
            if p.name != "slack" && p.name != "discord" {
                assert!(
                    t.url.starts_with("https://") || p.required.contains(&"url"),
                    "{}",
                    p.name
                );
            }
            for (k, v) in &t.headers {
                assert!(!v.expose().contains('{'), "{}: {k}", p.name);
            }
            // (a field the row's templates use is one it names)
            let known: BTreeSet<_> = p.required.iter().chain(p.optional).copied().collect();
            for tpl in std::iter::once(p.origin)
                .chain([p.path])
                .chain(p.headers.iter().map(|h| h.1))
            {
                for f in tpl.split('{').skip(1).filter_map(|s| s.split('}').next()) {
                    let f = f.strip_prefix("basic:").unwrap_or(f);
                    for f in f.split(':') {
                        assert!(
                            known.contains(f)
                                || f == "region"
                                || p.defaults.iter().any(|d| d.0 == f),
                            "{}: {{{f}}} is no field of the row",
                            p.name
                        );
                    }
                }
            }
            assert!(!p.docs.is_empty() && !p.verified.is_empty(), "{}", p.name);
        }
        assert!(presets().len() >= 25);
    }

    /// Why: Raindrop reads its write key as a Bearer token at one OTLP/HTTP endpoint, a project
    /// slug picks the project (none: the default one), it refuses bodies over 32 MiB, and it takes
    /// gzip with protobuf only.
    #[test]
    fn raindrop_takes_a_bearer_write_key_and_an_optional_project() {
        let t = |j: serde_json::Value| dest(j).target();
        let r = t(serde_json::json!({"preset": "raindrop", "api_key": "rk"})).unwrap();
        assert_eq!(r.url, "https://api.raindrop.ai/v1/traces");
        assert_eq!(h(&r, "authorization").as_deref(), Some("Bearer rk"));
        assert!(h(&r, "x-raindrop-project-id").is_none());
        assert_eq!((r.max_body, r.protobuf_only), (Some(32 << 20), true));
        let p = t(
            serde_json::json!({"preset": "raindrop", "api_key": "rk", "project": "support-prod"}),
        )
        .unwrap();
        assert_eq!(
            h(&p, "x-raindrop-project-id").as_deref(),
            Some("support-prod")
        );
        let e = t(serde_json::json!({"preset": "raindrop"})).unwrap_err();
        assert!(format!("{e}").contains("api_key"), "{e}");
    }

    /// Why: lotel serves OTLP/HTTP at its own address (127.0.0.1:4318 unless moved), reads its
    /// ingest token as a Bearer token, and stores logs too, so Claude Code's events reach it.
    #[test]
    fn lotel_takes_its_ingest_token_as_a_bearer_at_its_own_address() {
        let base = serde_json::json!({"preset": "lotel", "url": "http://127.0.0.1:4318", "allow_private": true});
        let mut j = base.clone();
        j["api_key"] = "tok".into();
        j["logs"] = true.into();
        let c = dest(j);
        c.check().unwrap();
        let t = c.target().unwrap();
        assert_eq!(t.url, "http://127.0.0.1:4318/v1/traces");
        assert_eq!(h(&t, "authorization").as_deref(), Some("Bearer tok"));
        assert_eq!(c.logs_target().unwrap(), "http://127.0.0.1:4318/v1/logs");
        let e = dest(base).target().unwrap_err();
        assert!(format!("{e}").contains("api_key"), "{e}");
    }

    /// Why: small agent trace stores, as their own code reads them (19 Dec 2026): a local one takes
    /// the operator's `url` and its key only where one is set; a hosted one has its origin, path and
    /// body cap, and needs its key.
    #[test]
    fn agent_trace_stores_get_their_paths_keys_and_caps() {
        let local = "http://127.0.0.1:4318";
        for (j, url, header, max) in [
            (
                serde_json::json!({"preset": "ai_observer", "url": local, "api_key": "k"}),
                "http://127.0.0.1:4318/v1/traces",
                Some(("authorization", "Bearer k")),
                10 << 20,
            ),
            (
                serde_json::json!({"preset": "clawmetry", "url": "http://127.0.0.1:8900", "api_key": "cmk_a_b"}),
                "http://127.0.0.1:8900/v1/traces",
                Some(("x-clawmetry-key", "cmk_a_b")),
                8 << 20,
            ),
            (
                serde_json::json!({"preset": "magpie", "url": local, "api_key": "mgp_k"}),
                "http://127.0.0.1:4318/v1/traces",
                Some(("authorization", "Bearer mgp_k")),
                64 << 20,
            ),
            (
                serde_json::json!({"preset": "otelop", "url": local}),
                "http://127.0.0.1:4318/v1/traces",
                None,
                20 << 20,
            ),
            (
                serde_json::json!({"preset": "spoor", "url": local}),
                "http://127.0.0.1:4318/v1/traces",
                None,
                8 << 20,
            ),
            (
                serde_json::json!({"preset": "tracely", "api_key": "tk_k"}),
                "https://api.tracely-ai.com/v1/traces",
                Some(("authorization", "Bearer tk_k")),
                16 << 20,
            ),
            (
                serde_json::json!({"preset": "cetra", "api_key": "sk-cetra-k"}),
                "https://eu1.cetra.sh/v1/traces",
                Some(("authorization", "Bearer sk-cetra-k")),
                10 << 20,
            ),
            (
                serde_json::json!({"preset": "cetra", "api_key": "k", "region": "us"}),
                "https://us1.cetra.sh/v1/traces",
                Some(("authorization", "Bearer k")),
                10 << 20,
            ),
            (
                serde_json::json!({"preset": "uncoil", "api_key": "uncoil_sk_live_eu_k"}),
                "https://eu.cloud.uncoil.dev/api/otel/v1/traces",
                Some(("authorization", "Bearer uncoil_sk_live_eu_k")),
                4 << 20,
            ),
        ] {
            let t = dest(j.clone())
                .target()
                .unwrap_or_else(|e| panic!("{j}: {e:#}"));
            assert_eq!((t.url.as_str(), t.max_body), (url, Some(max)), "{j}");
            let want: Vec<_> = header.into_iter().collect();
            let got: Vec<_> = t
                .headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.expose()))
                .collect();
            assert_eq!(got, want, "{j}");
        }
        for p in ["ai_observer", "clawmetry", "magpie"] {
            let t = dest(serde_json::json!({"preset": p, "url": local}))
                .target()
                .unwrap();
            assert!(t.headers.is_empty(), "{p}");
        }
        for p in ["tracely", "cetra", "uncoil"] {
            let e = dest(serde_json::json!({"preset": p})).target().unwrap_err();
            assert!(format!("{e}").contains("api_key"), "{p}: {e}");
        }
    }

    /// Why: a field a preset misses is named, and one it does not know is a typo.
    #[test]
    fn a_missing_field_is_named_and_an_unknown_one_refused() {
        let e = dest(serde_json::json!({"preset": "braintrust", "api_key": "k"}))
            .target()
            .unwrap_err();
        assert!(format!("{e}").contains("project_id"), "{e}");
        let e = dest(serde_json::json!({"preset": "honeycomb", "api_key": "k", "regoin": "eu"}))
            .check()
            .unwrap_err();
        assert!(format!("{e}").contains("regoin"), "{e}");
    }

    /// Why: each vendor's own endpoint, headers and limits, as its docs give them.
    #[test]
    fn vendors_get_their_urls_headers_and_limits() {
        let t = |j: serde_json::Value| dest(j).target().unwrap();
        let dd = t(
            serde_json::json!({"preset": "datadog_llmobs", "api_key": "k", "site": "datadoghq.eu"}),
        );
        assert_eq!(dd.url, "https://otlp.datadoghq.eu/v1/traces");
        assert_eq!(h(&dd, "dd-otlp-source").as_deref(), Some("llmobs"));
        // (the source header alone converts nothing to LLM Observability)
        assert_eq!(h(&dd, "dd-llmobs-enabled").as_deref(), Some("true"));
        assert_eq!(
            (dd.max_body, h(&dd, "dd-api-key").as_deref()),
            (Some(15 << 20), Some("k"))
        );
        // (APM computes no trace metrics for the OTLP intake unless asked)
        let apm = t(serde_json::json!({"preset": "datadog", "api_key": "k"}));
        assert_eq!(apm.url, "https://otlp.datadoghq.com/v1/traces");
        assert_eq!(h(&apm, "compute_stats").as_deref(), Some("true"));
        assert!(h(&apm, "dd-llmobs-enabled").is_none());
        let off = t(
            serde_json::json!({"preset": "datadog", "api_key": "k", "headers": {"compute_stats": "false"}}),
        );
        assert_eq!(h(&off, "compute_stats").as_deref(), Some("false"));
        let ax = t(serde_json::json!({"preset": "axiom", "api_key": "k", "dataset": "d"}));
        assert_eq!(ax.url, "https://us-east-1.aws.edge.axiom.co/v1/traces");
        assert_eq!(
            (
                h(&ax, "authorization").as_deref(),
                h(&ax, "x-axiom-dataset").as_deref()
            ),
            (Some("Bearer k"), Some("d"))
        );
        let ax = t(
            serde_json::json!({"preset": "axiom", "api_key": "k", "dataset": "d", "region": "eu-central-1"}),
        );
        assert_eq!(ax.url, "https://eu-central-1.aws.edge.axiom.co/v1/traces");
        let az = t(serde_json::json!({"preset": "arize_ax", "space_id": "s", "api_key": "k"}));
        assert_eq!(az.url, "https://otlp.arize.com/v1/traces");
        let names: Vec<_> = az.headers.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["arize-space-id", "authorization"]);
        assert_eq!(
            (
                h(&az, "arize-space-id").as_deref(),
                h(&az, "authorization").as_deref()
            ),
            (Some("s"), Some("k"))
        );
        let nr = t(serde_json::json!({"preset": "new_relic", "api_key": "k", "region": "eu"}));
        assert_eq!(
            (nr.url.as_str(), nr.max_body),
            ("https://otlp.eu01.nr-data.net/v1/traces", Some(1_000_000))
        );
        let sp = t(serde_json::json!({"preset": "splunk", "realm": "us1", "api_key": "k"}));
        assert_eq!(
            sp.url,
            "https://ingest.us1.observability.splunkcloud.com/v2/trace/otlp"
        );
        assert_eq!(h(&sp, "x-sf-token").as_deref(), Some("k"));
        let g = t(
            serde_json::json!({"preset": "grafana_cloud", "zone": "prod-eu-west-0", "instance_id": "12", "api_key": "tok"}),
        );
        assert_eq!(
            g.url,
            "https://otlp-gateway-prod-eu-west-0.grafana.net/otlp/v1/traces"
        );
        assert_eq!(h(&g, "authorization").as_deref(), Some("Basic MTI6dG9r"));
        let b = t(serde_json::json!({"preset": "braintrust", "api_key": "k", "project_id": "p1"}));
        assert_eq!(h(&b, "x-bt-parent").as_deref(), Some("project_id:p1"));
        assert_eq!(h(&b, "authorization").as_deref(), Some("Bearer k"));
        let ls = t(serde_json::json!({"preset": "langsmith", "api_key": "k"}));
        assert_eq!(ls.url, "https://api.smith.langchain.com/otel/v1/traces");
        assert!(
            h(&ls, "Langsmith-Project").is_none(),
            "optional header is left out"
        );
        let ls = t(
            serde_json::json!({"preset": "langsmith", "api_key": "k", "project": "p", "region": "eu"}),
        );
        assert_eq!(h(&ls, "Langsmith-Project").as_deref(), Some("p"));
        assert!(ls.url.starts_with("https://eu.api."));
        let op =
            t(serde_json::json!({"preset": "opik", "api_key": "k", "url": "http://opik:5173"}));
        assert_eq!(op.url, "http://opik:5173/api/v1/private/otel/v1/traces");
        let ph = t(serde_json::json!({"preset": "phoenix", "url": "http://px:6006"}));
        assert!(ph.headers.is_empty());
        assert!(t(serde_json::json!({"preset": "weave", "api_key": "k"})).protobuf_only);
        assert!(
            t(serde_json::json!({"preset": "dynatrace", "env_id": "abc", "api_key": "k"}))
                .protobuf_only
        );
        let se = t(
            serde_json::json!({"preset": "sentry", "org_id": "1", "project_id": "2", "public_key": "pk"}),
        );
        assert_eq!(
            se.url,
            "https://o1.ingest.sentry.io/api/2/integration/otlp/v1/traces"
        );
        let pd = t(serde_json::json!({"preset": "pagerduty", "routing_key": "rk"}));
        assert_eq!(
            (pd.url.as_str(), pd.format),
            ("https://events.pagerduty.com/v2/enqueue", Some("pagerduty"))
        );
    }

    /// Why: every preset records the date it was verified or reviewed, and whether it is verified.
    #[test]
    fn every_preset_records_a_verified_date() {
        let iso_date = |w: &[u8]| {
            w.iter().enumerate().all(|(i, c)| {
                [4, 7].contains(&i) == (*c == b'-') && (c.is_ascii_digit() || *c == b'-')
            })
        };
        for p in presets() {
            assert!(
                p.verified.as_bytes().windows(10).any(iso_date),
                "{}: {}",
                p.name,
                p.verified
            );
            assert!(
                p.verified.starts_with("verified ") || p.verified.starts_with("unverified "),
                "{}: {}",
                p.name,
                p.verified
            );
        }
    }
}
