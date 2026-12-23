// The repository's docs/*.md stay the source of truth: this splits them, by their `##` sections,
// into the site's pages (gitignored) and points their links at the site, or at GitHub for files
// the site has no page for. Every section of a split file must land on a page, so a section added
// to docs/ without a page here fails the build instead of going missing.
import {
  cpSync,
  existsSync,
  mkdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { dirname, join, normalize } from 'node:path';

const repo = new URL('../../', import.meta.url).pathname;
const out = new URL('../src/content/docs/docs/', import.meta.url).pathname;
const BLOB = 'https://github.com/openspans/openspans/blob/main/';
const TREE = 'https://github.com/openspans/openspans/tree/main/';

/** Each page: where it goes, its title and description, and the source file's sections it holds. */
const PAGES = [
  // sources.md
  [
    'sources/index',
    'Sources overview',
    'Point any OpenTelemetry exporter, SDK, agent or gateway at OpenSpans: the settings every source shares.',
    'sources.md',
    ['', 'Rules that apply everywhere', 'Not received (yet)'],
  ],
  [
    'sources/gateways',
    'LLM gateways',
    'Send traces or payload logs from LiteLLM, Kong, APISIX, Bifrost, agentgateway, Envoy AI Gateway, OpenRouter and any JSON gateway.',
    'sources.md',
    ['LLM gateways'],
  ],
  [
    'sources/coding-agents',
    'Coding agents',
    'Export telemetry from Claude Code, Codex CLI, Gemini CLI, Copilot, Goose, OpenHands, OpenCode, Pi and Qwen Code to OpenSpans.',
    'sources.md',
    ['Coding agents'],
  ],
  [
    'sources/personal-agents',
    'Personal agents and runtimes',
    'Send traces from OpenClaw, Hermes Agent through NeMo Relay, and NVIDIA OpenShell.',
    'sources.md',
    ['Personal agents and runtimes'],
  ],
  [
    'sources/workflow-platforms',
    'Agent workflow platforms',
    'Send traces from n8n, Dify, Langflow and Flowise.',
    'sources.md',
    ['Agent workflow platforms'],
  ],
  [
    'sources/sdks',
    'SDKs and agent frameworks',
    'Export from OpenTelemetry GenAI, OpenLLMetry, OpenInference, Langfuse, LangChain, Logfire, LlamaIndex, OpenAI Agents, Vercel AI SDK and more.',
    'sources.md',
    ['SDKs and agent frameworks'],
  ],
  [
    'sources/pipelines',
    'Telemetry pipelines',
    'Put OpenSpans behind an OpenTelemetry Collector, Grafana Alloy, Fluent Bit, Vector or Logstash.',
    'sources.md',
    ['Telemetry pipelines'],
  ],
  // destinations.md
  [
    'destinations/index',
    'Destinations overview',
    'Every destination is a kind or a preset; the fields each one takes for queueing, batching, retries, breakers, failover and dead letters.',
    'destinations.md',
    ['', 'Fields every destination takes'],
  ],
  [
    'destinations/otlp-presets',
    'OTLP presets',
    'The 28 OTLP presets: Langfuse, Braintrust, LangSmith, Phoenix, Datadog, Honeycomb, Grafana Cloud and more, with their fields and endpoints.',
    'destinations.md',
    ['OTLP presets (`kind: otlp`)'],
  ],
  [
    'destinations/webhooks',
    'Webhooks, Slack, Discord and PagerDuty',
    'Signed JSON webhooks, and one short alert message per span to Slack, Discord or PagerDuty.',
    'destinations.md',
    ['`webhook`'],
  ],
  [
    'destinations/stdout-and-file',
    'stdout and file',
    'Write canonical spans as NDJSON to standard output or a file, for debugging and dead letters.',
    'destinations.md',
    ['`stdout` and `file`'],
  ],
  [
    'destinations/kafka-and-nats',
    'Kafka and NATS',
    'Publish spans to a Kafka topic keyed by trace id, or to NATS subjects.',
    'destinations.md',
    ['`kafka`', '`nats`'],
  ],
  [
    'destinations/databases',
    'ClickHouse, Elasticsearch, OpenSearch and PostHog',
    'Insert spans into ClickHouse, index them in Elasticsearch or OpenSearch, or send PostHog LLM analytics events.',
    'destinations.md',
    ['`clickhouse`', '`elasticsearch` and `opensearch`', '`posthog`'],
  ],
  [
    'destinations/s3',
    'S3, R2, MinIO and GCS',
    'Archive spans as NDJSON objects in S3 or any S3-compatible store, with static keys, IRSA or GKE workload identity.',
    'destinations.md',
    ['`s3`'],
  ],
  // routing.md
  [
    'reference/routing',
    'Routes and conditions',
    'How routes match spans: the four steps, `when` fields and operators, and the normalized `genai.*` view of every convention.',
    'routing.md',
    ['', 'Conditions (`when`)'],
  ],
  [
    'reference/sampling',
    'Sampling and budgets',
    'Per-route sampling by rate, session, reservoir or adaptive target, and daily cost budgets.',
    'routing.md',
    ['Sampling'],
  ],
  [
    'reference/transforms',
    'Transforms and redaction',
    'Every transform key: content drop, attribute and pattern redaction, include_only, truncate, set, rename, encrypt and enrichment; PII patterns and the price table.',
    'routing.md',
    ['Transforms'],
  ],
  [
    'reference/mappings',
    'Mappings',
    'Rewrite spans into the dialect each destination reads: genai_1_37, genai_legacy, openinference, langfuse, genai_only.',
    'routing.md',
    ['Mappings (`destinations.<name>.map`)'],
  ],
  // operations.md
  [
    'reference/receivers',
    'Ports and receivers',
    'The four listeners, OTLP/HTTP and gRPC ingest answers, gateway JSON logs, the passthrough fast path and logs.',
    'operations.md',
    ['', 'Ports', 'Receivers'],
  ],
  [
    'reference/auth',
    'Auth and tenancy',
    'Ingest keys, tenants, rate limits, CIDR allow-lists, passed-through headers, OPENSPANS_KEY, the NetworkPolicy and the Helm image.',
    'operations.md',
    ['Auth and tenancy'],
  ],
  [
    'reference/ack-modes',
    'Ack modes',
    'When OpenSpans answers 200: once received, or once every required destination has the spans.',
    'operations.md',
    ['Ack modes'],
  ],
  [
    'reference/health-and-metrics',
    'Health and metrics',
    'The /healthz and /readyz probes, and every Prometheus metric OpenSpans exports.',
    'operations.md',
    ['Health', 'Metrics'],
  ],
  [
    'reference/reload-and-shutdown',
    'Reload and shutdown',
    'How a config reload is checked and applied, and how SIGTERM drains the queues.',
    'operations.md',
    ['Reload', 'Shutdown'],
  ],
  [
    'reference/limits',
    'Limits',
    'Memory, request size and connection limits, and what a JSON body costs.',
    'operations.md',
    ['Limits'],
  ],
  [
    'reference/admin-api',
    'Admin API',
    'Inspect destinations and the config, preview a route, and probe a destination over the admin port.',
    'operations.md',
    ['Admin API'],
  ],
  [
    'reference/cli',
    'CLI',
    'The openspans subcommands: run, check, test, doctor, presets and version, and the quick start without a file.',
    'operations.md',
    ['CLI'],
  ],
  [
    'reference/one-click-deploys',
    'One-click deploys',
    'What the Render and Cloud Run buttons set up: the key, OTLP/HTTP only, and memory.',
    'operations.md',
    ['One-click deploys'],
  ],
  // the rest
  [
    'operations/performance',
    'Performance',
    'Run the stress scenarios and compare builds and configurations.',
    'performance.md',
    ['Run the stress scenarios', 'Compare builds and configurations'],
  ],
  [
    'operations/integration-tests',
    'Integration tests',
    'Which destinations run for real in CI, what each smoke test asserts, and the vendor-cloud tier.',
    'integrations.md',
    [
      '',
      'Tier 1: self-hosted, no account (always run)',
      "Tier 2: a vendor's cloud (needs an account)",
    ],
  ],
  [
    'operations/releases',
    'Releases',
    'How a release is cut, what it publishes, and how to check the published image.',
    'release.md',
    ['', 'Cutting a release', 'Manual live-account checks'],
  ],
];

/** GitHub's heading ids, as Astro writes them (github-slugger, without its duplicate suffixes). */
const slug = (text) =>
  text
    .toLowerCase()
    .replace(/[^\p{L}\p{M}\p{N}\p{Pc} -]/gu, '')
    .replace(/ /g, '-');

/** A file as its intro (key '') and `##` sections, each a list of lines; code fences respected. */
function sections(file) {
  const parts = new Map([['', []]]);
  let current = parts.get('');
  let fence = false;
  for (const line of readFileSync(join(repo, 'docs', file), 'utf8').split(
    '\n',
  )) {
    if (/^\s*(```|~~~)/.test(line)) fence = !fence;
    if (!fence && /^# /.test(line)) continue;
    if (!fence && /^## /.test(line)) {
      current = [line];
      parts.set(line.slice(3).trim(), current);
      continue;
    }
    current.push(line);
  }
  return parts;
}

const headings = (lines) => {
  let fence = false;
  return lines.flatMap((line) => {
    if (/^\s*(```|~~~)/.test(line)) fence = !fence;
    const m = !fence && /^(#{2,6}) (.*)$/.exec(line);
    return m ? [{ level: m[1].length, text: m[2] }] : [];
  });
};

// Which page holds each heading of each file, and which pages drop their only heading.
const anchors = new Map(); // `file#slug` -> `page#slug` or `page`
const first = new Map(); // file -> its first page
const files = new Map(); // file -> sections
const used = new Map(); // file -> section names placed on a page

for (const [page, , , file, names] of PAGES) {
  if (!files.has(file)) files.set(file, sections(file));
  if (!first.has(file)) first.set(file, page);
  const parts = files.get(file);
  const lone = names.length === 1 && names[0] !== '';
  for (const name of names) {
    if (!parts.has(name))
      throw new Error(`docs/${file} has no section "## ${name}"`);
    used.set(file, [...(used.get(file) ?? []), name]);
    for (const h of headings(parts.get(name))) {
      const id = slug(h.text);
      anchors.set(
        `${file}#${id}`,
        lone && h.level === 2 ? page : `${page}#${id}`,
      );
    }
  }
}

for (const [file, parts] of files) {
  const missing = [...parts.keys()].filter(
    (name) => !used.get(file).includes(name),
  );
  const blank = missing.filter(
    (name) => name === '' && parts.get('').join('').trim() === '',
  );
  const left = missing.filter((name) => !blank.includes(name));
  if (left.length > 0)
    throw new Error(
      `docs/${file}: no page for ${left.map((n) => `"## ${n}"`).join(', ')}`,
    );
}

const pageUrl = (target) => {
  const [page, hash] = target.split('#');
  const path = page.replace(/(^|\/)index$/, '');
  return `/docs/${path}${path ? '/' : ''}${hash ? `#${hash}` : ''}`;
};

/** A link from docs/`file` as the site serves it. */
function link(file, href) {
  if (/^[a-z]+:/.test(href)) return href;
  const [path, hash] = href.split('#');
  const target = path === '' ? file : normalize(path);
  if (files.has(target)) {
    if (!hash) return pageUrl(first.get(target));
    const at = anchors.get(`${target}#${hash}`);
    if (!at) throw new Error(`docs/${file}: ${href} names no heading`);
    return pageUrl(at);
  }
  const repoPath = normalize(join('docs', target));
  const full = join(repo, repoPath);
  if (!existsSync(full)) throw new Error(`docs/${file}: ${href} is no file`);
  return (
    (statSync(full).isDirectory() ? TREE : BLOB) +
    repoPath +
    (hash ? `#${hash}` : '')
  );
}

/** Rewrites links outside code blocks: `[text](href)`. */
function rewrite(file, lines) {
  let fence = false;
  return lines.map((line) => {
    if (/^\s*(```|~~~)/.test(line)) fence = !fence;
    if (fence) return line;
    return line.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (_, text, href) => {
      const to = link(file, href);
      // (`[routing.md](routing.md)` reads as the page it now is)
      const page =
        /^[\w-]+\.md$/.test(text) &&
        PAGES.find((p) => pageUrl(p[0]) === to.split('#')[0]);
      return `[${page ? page[1] : text}](${to})`;
    });
  });
}

rmSync(join(out, 'sources'), { recursive: true, force: true });
rmSync(join(out, 'destinations'), { recursive: true, force: true });
rmSync(join(out, 'reference'), { recursive: true, force: true });
rmSync(join(out, 'operations'), { recursive: true, force: true });

for (const [page, title, description, file, names] of PAGES) {
  const parts = files.get(file);
  const lone = names.length === 1 && names[0] !== '';
  const lines = names.flatMap((name) => {
    const body = parts.get(name);
    // (a page that is one section: the page title replaces its heading, and the rest move up)
    if (!lone) return body;
    let fence = false;
    return body.slice(1).map((line) => {
      if (/^\s*(```|~~~)/.test(line)) fence = !fence;
      return !fence && /^#{3,6} /.test(line) ? line.slice(1) : line;
    });
  });
  const source = `${BLOB}docs/${file}`;
  const text = [
    '---',
    `title: ${JSON.stringify(title)}`,
    `description: ${JSON.stringify(description)}`,
    `editUrl: ${JSON.stringify(source.replace('/blob/', '/edit/'))}`,
    '---',
    '',
    `<!-- Generated from docs/${file} by site/scripts/sync-docs.mjs: edit that file, not this one. -->`,
    '',
    ...rewrite(file, lines),
  ]
    .join('\n')
    .replace(/\n{3,}/g, '\n\n')
    .trimEnd();
  const dest = join(out, `${page}.md`);
  mkdirSync(dirname(dest), { recursive: true });
  writeFileSync(dest, `${text}\n`);
}

// (the brand's own files: the routing figure and the social card)
mkdirSync(new URL('../public/brand/', import.meta.url), { recursive: true });
for (const name of ['routing.svg', 'routing-light.svg', 'openspans-social.png'])
  cpSync(
    join(repo, 'docs/brand', name),
    new URL(`../public/brand/${name}`, import.meta.url).pathname,
  );

console.log(`Synced ${PAGES.length} pages from docs/.`);
