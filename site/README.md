# openspans.com docs

The documentation site at [openspans.com/docs](https://openspans.com/docs): [Astro](https://astro.build)
and [Starlight](https://starlight.astro.build), static HTML in `dist/`, no server. `/` redirects to
`/docs/`.

## Where the pages come from

- **The repository's `docs/*.md` stay the source of truth.** `scripts/sync-docs.mjs` splits
  `sources.md`, `destinations.md`, `routing.md`, `operations.md`, `performance.md`,
  `integrations.md` and `release.md` by their `##` sections into the pages under
  `src/content/docs/docs/{sources,destinations,reference,operations}/`, and rewrites their links to
  the site (or to GitHub for files without a page). Those folders are generated and gitignored:
  edit `docs/`, not them. A new `##` section in one of those files needs a line in the script's
  `PAGES`, or the build fails naming it.
- **The newcomer pages are written here**, in `src/content/docs/docs/`: the introduction, quick
  start, install, concepts, guides, the configuration reference, troubleshooting and the FAQ.
  Their facts must match the code (`crates/`), as `docs/` does.
- The brand's own files (`docs/brand`: the routing figure, the logo, the social card) are used as
  they are.

Every page also has a Markdown twin at its address plus `.md`, and `/llms.txt`, `/llms-full.txt`
and `/llms-small.txt` are built for agents (`starlight-llms-txt`).

## Commands

Node 22 (`.nvmrc`).

```bash
npm install
npm run dev      # http://localhost:4321/docs/
npm run build    # dist/; fails on a broken internal link or anchor
npm run verify   # what CI runs: lint, format, astro check, build, check-links
```

## Deploy

`wrangler.jsonc` serves `dist/` with Cloudflare Workers Builds, configured in Cloudflare's dashboard
(root directory `site`). CI only verifies the site; it deploys nothing.
