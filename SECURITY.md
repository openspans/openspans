# Security

## Reporting a vulnerability

Please report it privately: use GitHub's "Report a vulnerability" under the repository's Security
tab (<https://github.com/openspans/openspans/security/advisories/new>). Do not open a public
issue. We aim to acknowledge within 3 working days and to ship a fix or a mitigation before
disclosing. Only the latest release is supported.

## What the router promises

These are tested promises (see `AGENTS.md`); a break of one is a vulnerability:

- **Nothing touches disk.** No span, header or secret is written anywhere. The one exception is the
  `file` destination, which appends where the operator says. Logs hold no span content or header
  values.
- **No requests to private addresses** unless a destination sets `allow_private: true`. The check
  runs at connect time, so a name that later resolves to an internal address is refused too
  (including NAT64, 6to4 and IPv4-compatible forms).
- **Redaction is total.** A redacted pattern or attribute appears in no field a destination
  receives (span, events, links, resource, or the encoded body). Patterns are heuristics, though,
  and `redact.content: drop` removes the content fields of the conventions it knows (a denylist:
  a field it does not know gets through). To keep content out entirely, list what may leave with
  `include_only`.
- **Secrets stay secret.** They are referenced only (`${env:}`, `${file:}`, `${secret:}`), never
  logged, and never in metric labels or admin answers (`/v1/admin/config` shows `<redacted>`).
- **Memory is bounded**, so a flood cannot exhaust it: past the caps ingest answers 429.
- **A bad config never replaces a good one.**

## Running it safely

- Put ingest behind `ingest.auth` (keys by reference) or a network boundary; `admin` and `metrics`
  are for operators: set `server.admin_token` and do not expose them publicly.
- Use TLS to destinations (plain `http` needs `allow_private: true`). Terminate TLS for ingest at
  your ingress or mesh; the router listens in plain text.
- The container runs as a non-root user on a read-only root filesystem with all capabilities dropped.
