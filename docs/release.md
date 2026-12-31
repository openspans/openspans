# Releasing

A release is a tag `vX.Y.Z`. `.github/workflows/release.yml` (on `ubuntu-latest`) then builds the
binaries (Linux x86_64 and aarch64, static; macOS x86_64 and arm64, without NATS), pushes the image to
`ghcr.io/openspans/openspans`, pushes the Helm chart to `oci://ghcr.io/openspans/charts`,
and publishes a GitHub release with `SHA256SUMS`. Each tarball holds the binary, `README.md`,
`LICENSE`, `CHANGELOG.md` and `examples/`.

## Cutting a release

Releases are cut by hand from **Actions → cut-release → Run workflow** on `main`
(`.github/workflows/cut-release.yml`, ported from leader0). It:

1. refuses any ref but `main`, and a `main` whose head has no green `ci` run;
2. bumps the version: `bump` is `patch`, `minor` or `major`, or `none` to release the version
   `main` is at; `version` releases an exact `X.Y.Z` instead. `scripts/release.sh set-version`
   sets `Cargo.toml`, both lockfiles, the chart's `version` and `appVersion`, and the image the
   one-click deploys, the README's quick start, the Kubernetes manifest and the docs site pin
   (`render.yaml`, `deploy/cloudrun/app.json`, `README.md`, `deploy/k8s/deployment.yaml`,
   `install.md` and `quickstart.md` in `site/`), and turns
   `CHANGELOG.md`'s `[Unreleased]` section into the version's, dated, under a new empty one. It
   commits `build(release): cut vX.Y.Z` to `main`;
3. tags that commit `vX.Y.Z`, and calls `release.yml` with the tag.

If branch protection refuses the bot's push to `main`, cut-release opens a pull request with the
bump instead and stops. Its checks never run (GitHub starts no workflow for a pull request
`GITHUB_TOKEN` opens), so an admin merges it past `main`'s required checks. Once `ci` on `main`
is green, run cut-release again with bump `none`.

`release.yml` also runs on a tag pushed by hand, and by hand with `tag` set: that re-runs the
release of a tag that exists (one whose run failed before publishing). A version is released
once: cut-release refuses a version that is tagged already.

### Before you run it

1. `CHANGELOG.md`'s `[Unreleased]` says what the release changes: set-version refuses an empty
   one, and that section becomes the GitHub release's notes.
2. Run the manual live-account checks below; record the result in a pull request or issue.

### After

Watch the release run; pull the image and run `openspans version` and `presets`.

To check the published image, ask the registry for the tag's multi-arch index digest and for the
provenance attached to it:

```sh
docker buildx imagetools inspect ghcr.io/openspans/openspans:X.Y.Z
docker buildx imagetools inspect ghcr.io/openspans/openspans:X.Y.Z --format '{{ json .Provenance }}'
```

The first prints the index `Digest:` and one manifest per platform (`linux/amd64`, `linux/arm64`).
The second prints the build's provenance attestation, which `docker/build-push-action` attaches by
default (`release.yml` does not set `provenance:`): it names the source revision and the workflow
run that built the image. Compare the revision with the tag's commit
(`git rev-parse vX.Y.Z^{commit}`, also the image's `org.opencontainers.image.revision` label), and
pin deployments to the index digest (`image.digest` in the chart) rather than to the tag.

The Dockerfile's two base images (`rust` and `gcr.io/distroless/static-debian12`) are pinned by
multi-arch index digest, with the tag kept for readers. Dependabot (`.github/dependabot.yml`)
opens a weekly pull request for a new digest; the release dry run builds it before it merges.

### npm and PyPI

Once the release is checked, run **Actions → packages → Run workflow** with its tag
(`.github/workflows/packages.yml`). It checks the release's tarballs against `SHA256SUMS`, packages
them (`scripts/packages.py`: one npm package with every binary, a wheel per platform) and publishes
both, so `npx openspans` and `uvx openspans` run that version. A published version cannot be replaced.

There is no token: each registry trusts the workflow. Set that up once, on the day of the first
publish (npm drops a trusted publisher that has not published within two days):

- PyPI: at [pypi.org/manage/account/publishing](https://pypi.org/manage/account/publishing/) add a
  pending publisher: project `openspans`, owner `openspans`, repository `openspans`, workflow
  `packages.yml`. It does not hold the name; the first publish does.
- npm: the package has to exist first, so publish an empty `openspans` 0.0.0 by hand. Then, in its
  **Settings → Trusted publisher → GitHub Actions**: the same owner, repository and workflow, with
  `npm publish` allowed.

The macOS binaries are cross-compiled on Linux and CI cannot run them: try `npx openspans version`
on a Mac after the first release that has them.

### By hand

Each step is a `scripts/release.sh` command: `versions X.Y.Z` (every version source agrees, and
the CHANGELOG has a section), `next X.Y.Z patch`, `set-version X.Y.Z`, `notes X.Y.Z`, and `test`
(its own check, which the release dry run runs on every pull request that touches the release).

## Manual live-account checks

Never in CI. Use a throwaway project in each, send one trace with `telemetrygen` or a real SDK
(`docs/sources.md`) and look for it in the product. Also run `openspans check --probe`.

- Phase 1 exit list: Langfuse, Braintrust, LangSmith, Datadog (LLM Observability) and Honeycomb.
- Presets marked *unverified* in `docs/destinations.md` (endpoint, header names, body limits):
  fix the table and the preset when a vendor disagrees. Tier 2 smoke jobs
  (`.github/workflows/integrations.yml`) cover them when their secrets are set; record the
  verification date in the preset's `verified` field and the table when a live check runs.
- Sinks the smoke tests (`docs/integrations.md`) do not reach: `posthog` (field names), `s3`
  (SigV4 against AWS and R2; MinIO is in the smoke test), `webhook` mTLS (a real handshake), and the
  vendors' read-back for each tier 2 integration but Langfuse.
- Raindrop: one OpenInference or Vercel AI SDK call through `preset: raindrop` shows as an AI Event
  with its model, tokens and messages. It checks `gen_ai.system`, the `parts` message shape (its
  docs show `content`) and whether it needs `gen_ai.response.model` where a source states only the
  request model.
- Slack, Discord and PagerDuty presets: one error span each.
- `docs/routing.md`'s price table: compare with the vendors' pages (`cost::TABLE_AS_OF`).
