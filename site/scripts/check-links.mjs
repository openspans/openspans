// Fails when a page in dist/ links to a path on this site that the build did not produce.
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { join, relative } from 'node:path';

const root = new URL('../dist/', import.meta.url).pathname;

if (!existsSync(root)) {
  console.error('No dist/ folder: run `npm run build` first.');
  process.exit(1);
}

const pages = readdirSync(root, { recursive: true })
  .map(String)
  .filter((file) => file.endsWith('.html'));

const served = (path) =>
  [path, `${path}.html`, join(path, 'index.html')].some((candidate) =>
    existsSync(join(root, candidate)),
  );

const broken = pages.flatMap((page) => {
  const html = readFileSync(join(root, page), 'utf8');
  return [...html.matchAll(/\s(?:href|src)="(\/(?!\/)[^"#?]*)/g)]
    .map(([, path]) => decodeURI(path))
    .filter((path) => !served(path))
    .map((path) => `${relative(root, join(root, page))}: ${path}`);
});

if (broken.length > 0) {
  console.error(`Broken internal links:\n${[...new Set(broken)].join('\n')}`);
  process.exit(1);
}

console.log(`Checked ${pages.length} pages: every internal link resolves.`);
