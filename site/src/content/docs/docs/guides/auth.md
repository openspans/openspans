---
title: Authenticate senders
description: Require an ingest key, give each team its own key, tenant, environment and rate limit, restrict by CIDR, and protect the admin API.
---

A router that accepts anyone's spans relays them to your destinations, on your vendor keys. Turn on
ingest auth for anything reachable beyond your own machine.

## One key: `OPENSPANS_KEY`

The simplest way: set `OPENSPANS_KEY` in the router's environment (one key, or a comma-separated
list, each at least 16 characters).

```bash
export OPENSPANS_KEY=$(openssl rand -hex 32)
openspans run --config config.yaml
```

- Each key is added to `ingest.auth.keys` as tenant `default`.
- If the file's `ingest.auth.mode` is `none` (the default), it becomes `bearer`: senders pass
  `Authorization: Bearer <key>`.
- Setting it never opens ingest: it only adds keys and turns auth on.
- The quick start without a file refuses to start without it.

Senders:

```bash
export OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20$OPENSPANS_KEY"
```

## A key per team

Keys in the config can carry a tenant, an environment, a rate limit and an address allow-list. This
is [`examples/multi-tenant.yaml`](https://github.com/openspans/openspans/blob/main/examples/multi-tenant.yaml):

```yaml
ingest:
  auth:
    mode: bearer # exporters send  Authorization: Bearer <key>
    keys:
      ${env:ACME_KEY}: {tenant: acme, environment: prod, rate_limit: {per_second: 200}}
      ${env:BETA_KEY}: {tenant: beta, rate_limit: {per_second: 50}, allowed_cidrs: [10.0.0.0/8]}

routing:
  default:
    to: [shared-audit] # spans of no known tenant
  routes:
    - name: acme
      when: { tenant: acme }
      to: [acme-collector, shared-audit]
    - name: beta
      when: { tenant: beta }
      to: [beta-collector, shared-audit]
```

- **`tenant`** is set on every span as `router.tenant`, can be routed on with `when: {tenant: …}`,
  and labels `router_received_spans_total`. Clients cannot forge it: client attributes starting
  with `router.` are removed.
- **`environment`** becomes the spans' `deployment.environment` and wins over what the payload
  says, so `when: {environment: prod}` cannot be spoofed by a sender.
- **`rate_limit.per_second`**: past it the sender gets 429 with `Retry-After: 1`.
- **`allowed_cidrs`**: the key only works from those addresses (the connection's peer address;
  behind a proxy, put the check on the proxy). Otherwise 403.

## Answers a sender can get

| Case                               | HTTP                  | gRPC                 |
| ---------------------------------- | --------------------- | -------------------- |
| No key, or an unknown key          | 401                   | `UNAUTHENTICATED`    |
| A known key from outside its CIDRs | 403                   | `PERMISSION_DENIED`  |
| Over the key's rate limit          | 429, `Retry-After: 1` | `RESOURCE_EXHAUSTED` |

## A custom header

`mode: header` reads the key from a header you name (`x-router-key` by default) instead of
`Authorization`. Use it when the exporter's own `Authorization` header must be passed on to the
destinations:

```yaml
ingest:
  auth:
    mode: header
    header: x-router-key
    keys:
      ${secret:team_key}: { tenant: team }
  passthrough_headers: [authorization] # the exporter's vendor key goes on to every destination
```

The header auth reads its key from can never be in `passthrough_headers`: it would send the
router's own key to every destination, so such a config is refused.

## Protect the admin API

The admin port (8888) serves `/healthz` and `/readyz` to anyone, and `/v1/admin/*` and
`/v1/debug/*` only on loopback, unless you set a token:

```yaml
server:
  admin_token: ${secret:admin_token}
```

With it, those endpoints need `Authorization: Bearer <token>`; without it, they refuse every
non-loopback request with 403. On Kubernetes, the shipped NetworkPolicy also keeps the admin port to
the release's own namespace by default.

## Secrets

Every key in this page is a reference. `${env:NAME}` reads the environment, `${file:/path}` a file,
and `${secret:name}` a file named `name` in `server.secrets_dir` (a mounted Kubernetes Secret, say).
Secrets read from files are re-read on reload, so a rotated key takes effect without a restart. Use
secrets of at least 4 characters: shorter ones are not scrubbed from config errors.

Full details: [Auth and tenancy](/docs/reference/auth/).
