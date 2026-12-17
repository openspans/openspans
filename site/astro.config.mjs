// The OpenSpans docs: Starlight, at /docs. The reference pages are generated from the repository's
// docs/*.md (scripts/sync-docs.mjs); the rest are in src/content/docs/docs.
import starlight from '@astrojs/starlight';
import { defineConfig } from 'astro/config';
import links from 'starlight-links-validator';
import starlightLlmsTxt from 'starlight-llms-txt';

const SITE = 'https://openspans.com';
const REPO = 'https://github.com/openspans/openspans';

/** What a coding agent should know before it configures OpenSpans: llms.txt's own section. */
const AGENT_GUIDANCE = [
  '## Agent guidance',
  '',
  '- OpenSpans is self-hosted: the image is `ghcr.io/openspans/openspans:1.0.0`; static Linux binaries (x86_64, arm64) are on the GitHub releases. There is no hosted API to call.',
  '- Ports: 4318 OTLP/HTTP (`/v1/traces`, `/v1/logs`, `/ingest/{format}`), 4317 OTLP/gRPC, 8888 admin and health, 9464 Prometheus metrics.',
  '- Without a config file, `OPENSPANS_DESTINATIONS=name=url,...` sends everything to those OTLP/HTTP endpoints, and the router refuses to start unless `OPENSPANS_KEY` (16+ characters) is set. Senders then pass `authorization: Bearer <key>`.',
  '- A config file has the top-level keys `server`, `limits`, `ingest`, `shutdown`, `destinations`, `transforms`, `routing`; an unknown key is refused. Validate with `openspans check --config FILE` and preview routing with `openspans test --config FILE span.json`.',
  '- Secrets in a config are references only: `${env:NAME}`, `${file:/path}` or `${secret:name}` (with `server.secrets_dir`). Never write a literal key.',
  '- Destinations on private addresses or plain http need `allow_private: true`.',
  '- A span goes to every route it matches (`routing.mode: all`); spans no route matches go to `routing.default`, else they are dropped and counted.',
  '- Spans live only in memory: a restart loses what is queued. Route to `kafka` or `s3` as well when you need replay.',
].join('\n');

export default defineConfig({
  site: SITE,
  output: 'static',
  redirects: { '/': '/docs/' },
  integrations: [
    starlight({
      title: 'OpenSpans',
      description:
        'Docs for OpenSpans, the open-source, stateless router for LLM and agent traces.',
      logo: {
        light: '../docs/brand/openspans-lockup-light.svg',
        dark: '../docs/brand/openspans-lockup.svg',
        alt: 'OpenSpans',
        replacesTitle: true,
      },
      favicon: '/favicon.svg',
      social: [{ icon: 'github', label: 'GitHub', href: REPO }],
      editLink: { baseUrl: `${REPO}/edit/main/site/` },
      customCss: ['./src/styles/docs.css'],
      // (no grammar ships for these: PromQL reads fine as plain text, Alloy is HCL-like)
      expressiveCode: { shiki: { langAlias: { promql: 'txt', alloy: 'hcl' } } },
      head: [
        ...[
          {
            property: 'og:image',
            content: `${SITE}/brand/openspans-social.png`,
          },
          { property: 'og:image:width', content: '1280' },
          { property: 'og:image:height', content: '640' },
          { property: 'og:image:alt', content: 'OpenSpans' },
          {
            name: 'twitter:image',
            content: `${SITE}/brand/openspans-social.png`,
          },
        ].map((attrs) => ({ tag: 'meta', attrs })),
        {
          tag: 'link',
          attrs: { rel: 'preconnect', href: 'https://fonts.googleapis.com' },
        },
        {
          tag: 'link',
          attrs: {
            rel: 'stylesheet',
            href: 'https://fonts.googleapis.com/css2?family=Geist:wght@400;500;600&family=JetBrains+Mono:wght@400;500&display=swap',
          },
        },
      ],
      components: {
        PageTitle: './src/docs/PageTitle.astro',
        Footer: './src/docs/Footer.astro',
      },
      plugins: [
        // (the quick start links the demo's own localhost pages on purpose)
        links({ errorOnLocalLinks: false }),
        starlightLlmsTxt({
          projectName: 'OpenSpans',
          description:
            'OpenSpans is an open-source (Apache-2.0), stateless router for LLM and agent traces, written in Rust. It takes OpenTelemetry (OTLP/HTTP, OTLP/gRPC) and gateway JSON logs once, and delivers each span to every destination its routes name (Langfuse, Braintrust, Datadog, LangSmith, Phoenix and 40+ others), redacted, sampled and mapped per destination. One binary, no database, no disk.',
          details: AGENT_GUIDANCE,
          promote: ['docs', 'docs/quickstart', 'docs/concepts/**'],
          demote: ['docs/operations/**'],
        }),
      ],
      sidebar: [
        {
          label: 'Start here',
          items: [
            { label: 'What is OpenSpans?', link: '/docs/' },
            'docs/quickstart',
            'docs/install',
          ],
        },
        {
          label: 'Concepts',
          items: [
            'docs/concepts/pipeline',
            'docs/concepts/guarantees',
            'docs/concepts/delivery',
          ],
        },
        {
          label: 'Guides',
          items: [
            'docs/guides/send-traces',
            'docs/guides/route-to-destinations',
            'docs/guides/redact-pii',
            'docs/guides/sampling',
            'docs/guides/auth',
            'docs/guides/reload',
            'docs/guides/production',
          ],
        },
        {
          label: 'Sources',
          collapsed: true,
          items: [
            { label: 'Overview', link: '/docs/sources/' },
            'docs/sources/sdks',
            'docs/sources/coding-agents',
            'docs/sources/gateways',
            'docs/sources/personal-agents',
            'docs/sources/workflow-platforms',
            'docs/sources/pipelines',
          ],
        },
        {
          label: 'Destinations',
          collapsed: true,
          items: [
            { label: 'Overview', link: '/docs/destinations/' },
            'docs/destinations/otlp-presets',
            'docs/destinations/webhooks',
            'docs/destinations/kafka-and-nats',
            'docs/destinations/databases',
            'docs/destinations/s3',
            'docs/destinations/stdout-and-file',
          ],
        },
        {
          label: 'Reference',
          items: [
            'docs/configuration',
            'docs/reference/routing',
            'docs/reference/sampling',
            'docs/reference/transforms',
            'docs/reference/mappings',
            'docs/reference/receivers',
            'docs/reference/auth',
            'docs/reference/ack-modes',
            'docs/reference/health-and-metrics',
            'docs/reference/reload-and-shutdown',
            'docs/reference/limits',
            'docs/reference/admin-api',
            'docs/reference/cli',
            'docs/reference/one-click-deploys',
            {
              label: 'Coming from untrace',
              link: '/docs/reference/routing/#coming-from-untrace',
            },
          ],
        },
        {
          label: 'Operations',
          items: [
            'docs/troubleshooting',
            'docs/faq',
            'docs/operations/performance',
            'docs/operations/integration-tests',
            'docs/operations/releases',
            { label: 'Changelog', link: `${REPO}/blob/main/CHANGELOG.md` },
          ],
        },
      ],
    }),
  ],
});
