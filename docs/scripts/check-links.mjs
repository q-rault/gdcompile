#!/usr/bin/env node
// Checks the links of a built docs site: every link to a page of this site
// must reach a page, and its #anchor a heading of that page. With
// --external, links to the other gd tools' sites (q-rault.github.io) are
// fetched and checked the same way.
//
//   node scripts/check-links.mjs [out] [--external]
//
// The site root (`/gdsuite`, `/gdtest`...) and the version path (`next`,
// `v1`) are read from DOCS_SITE_ROOT and DOCS_VERSION_PATH, as in
// next.config.mjs. Exits 1 and lists the broken links when there are any.

import fs from 'node:fs';
import path from 'node:path';

const args = process.argv.slice(2);
const external = args.includes('--external');
const outDir = path.resolve(args.find((arg) => !arg.startsWith('--')) ?? 'out');
const repo = path.basename(path.resolve(outDir, '..', '..'));
const root = process.env.DOCS_SITE_ROOT ?? `/${repo}`;
const versionPath = process.env.DOCS_VERSION_PATH;
const siteRoot = versionPath ? `${root}/${versionPath}` : root;
const SITES = 'https://q-rault.github.io';

function htmlFiles(dir) {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) return entry.name === '_next' ? [] : htmlFiles(full);
    return entry.name.endsWith('.html') ? [full] : [];
  });
}

const ids = (html) => new Set([...html.matchAll(/\sid="([^"]+)"/g)].map((m) => m[1]));
const links = (html) =>
  [...html.matchAll(/<a\s[^>]*href="([^"]+)"/g)].map((m) => m[1].replace(/&amp;/g, '&'));

// The page a site path is served from, or null.
function localPage(sitePath) {
  const rel = decodeURIComponent(sitePath).replace(/^\/+|\/+$/g, '');
  const candidates = rel === '' ? ['index.html'] : [`${rel}.html`, `${rel}/index.html`];
  return candidates.map((c) => path.join(outDir, c)).find((c) => fs.existsSync(c)) ?? null;
}

const pageIds = new Map();
function idsOf(file) {
  if (!pageIds.has(file)) pageIds.set(file, ids(fs.readFileSync(file, 'utf8')));
  return pageIds.get(file);
}

const remote = new Map();
async function remoteIds(url) {
  if (!remote.has(url)) {
    remote.set(
      url,
      fetch(url).then(async (res) => (res.ok ? ids(await res.text()) : null), () => null),
    );
  }
  return remote.get(url);
}

const broken = [];
const pending = [];
for (const file of htmlFiles(outDir)) {
  const from = path.relative(outDir, file).replace(/\\/g, '/');
  for (const href of new Set(links(fs.readFileSync(file, 'utf8')))) {
    let [target, hash] = href.split('#');
    // A full URL of this site is checked against this build, which may add
    // the page it links to.
    if (target.startsWith(`${SITES}${siteRoot}/`) || target === `${SITES}${siteRoot}`) {
      target = target.slice(SITES.length);
    }
    if (target === '' && hash) {
      if (!idsOf(file).has(decodeURIComponent(hash))) broken.push([from, href, 'no such heading']);
      continue;
    }
    if (target.startsWith(`${siteRoot}/`) || target === siteRoot) {
      const sitePath = target.slice(siteRoot.length);
      // Files that are not pages, such as llms.txt, only need to exist.
      if (/\.(json|txt|png|svg|jpg|webp|gif|ico|xml)$/.test(sitePath)) {
        if (!fs.existsSync(path.join(outDir, decodeURIComponent(sitePath))))
          broken.push([from, href, 'no such file']);
        continue;
      }
      const page = localPage(sitePath);
      if (!page) broken.push([from, href, 'no such page']);
      else if (hash && !idsOf(page).has(decodeURIComponent(hash)))
        broken.push([from, href, 'no such heading']);
      continue;
    }
    if (external && target.startsWith(`${SITES}/`)) {
      pending.push(
        remoteIds(target).then((found) => {
          if (!found) broken.push([from, href, 'no such page']);
          else if (hash && !found.has(decodeURIComponent(hash)))
            broken.push([from, href, 'no such heading']);
        }),
      );
    }
  }
}
await Promise.all(pending);

if (broken.length) {
  for (const [from, href, why] of broken) console.error(`${from}: ${href} (${why})`);
  console.error(`\n${broken.length} broken link(s)`);
  process.exit(1);
}
console.log('links ok');
