// Tests of the documentation pages: node --test scripts/build-docs.test.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { LANGS, PAGES, anchors, build, inline, linker, outdated, parse, slug, sourceName } from './build-docs.mjs';

const pages = build();
const ids = (html) => [...html.matchAll(/ id="([^"]+)"/g)].map((m) => m[1]);
const read = (name) => readFileSync(new URL(`../docs/${name}`, import.meta.url), 'utf8');

test('the committed pages match the markdown', () => {
  assert.deepEqual(outdated(pages), [], 'run: node scripts/build-docs.mjs');
});

test('anchors are made as GitHub makes them', () => {
  assert.equal(slug('Does Kova allow http:// subscriptions?'), 'does-kova-allow-http-subscriptions');
  assert.equal(slug("A profile's settings"), 'a-profiles-settings');
  assert.equal(slug('Torrent clients (new in 0.3.0, desktop only)'), 'torrent-clients-new-in-030-desktop-only');
  assert.equal(slug('The **Kill** `switch`'), 'the-kill-switch');
  assert.deepEqual(anchors(parse('# A\n\n## B\n\n## B')), ['a', 'b', 'b-1']);
});

test('text is escaped and unsupported markdown is refused', () => {
  assert.equal(inline('a < b & "c" `<local>` **`*.local`**'), 'a &lt; b &amp; &quot;c&quot; <code>&lt;local&gt;</code> <strong><code>*.local</code></strong>');
  assert.equal(inline('[x](https://a.example/?a=1&b=2)'), '<a href="https://a.example/?a=1&amp;b=2">x</a>');
  assert.throws(() => inline('**not closed'));
  assert.throws(() => inline('`not closed'));
  for (const md of ['1. one', '```\ncode\n```', '> quote', '- a\n      - too deep', '#### deep', '<div>', '| a |\n| b |']) {
    assert.throws(() => parse(md), undefined, md);
  }
});

test('emphasis is refused, names with underscores and asterisks are not', () => {
  for (const md of ['*x*', '_x_', 'a *two words* b', '__x__', '***x***', '**bold _and_ more**', '*around `code`*', '(_x_).', '_see https://a.example/x_', '[*x*](https://a.example/)']) {
    assert.throws(() => inline(md), /emphasis/, md);
  }
  for (const md of ['proxy_groups and rule_providers', 'MAX_SIZE_ and _headers', '*.local', '*.lan and *.local', '2 * 3 * 4', '`_x_` `*x*`', '**bold**', 'https://a.example/_x_/y.', '[a](https://a.example/_x_)', '[a_b_c](https://a.example/)']) {
    assert.doesNotThrow(() => inline(md), md);
  }
});

test('only http, https, mailto and relative links', () => {
  const link = linker({}, 'faq', 'en');
  for (const href of ['http://a.example/', 'https://a.example/', 'HTTPS://a.example/', 'mailto:a@a.example']) {
    assert.deepEqual(link(href, 'x'), { href, label: 'x' });
  }
  for (const href of ['javascript:alert`1`', 'JavaScript:void', 'data:text/html,x', 'vbscript:x', 'file:///etc/passwd', 'ftp://a.example/', 'kova://import']) {
    assert.throws(() => link(href, 'x'), /not allowed/, href);
  }
});

test('a link into the repository needs the file, decoded and in the same case', () => {
  const link = linker({}, 'faq', 'en');
  const repo = 'https://github.com/scarletjess77/kova/blob/main/';
  assert.equal(link('../SECURITY.md', 'x').href, `${repo}SECURITY.md`);
  assert.equal(link('../%53ECURITY.md', 'x').href, `${repo}%53ECURITY.md`);
  assert.equal(link('../scripts/build-docs.mjs', 'x').href, `${repo}scripts/build-docs.mjs`);
  for (const href of ['../security.md', '../Scripts/build-docs.mjs', '../scripts/Build-Docs.mjs', '../no%20such.md', '../%zz', '..%2F..%2FSECURITY.md', '../SECURITY.md/x', '//a.example/x', '../../x']) {
    assert.throws(() => link(href, 'x'), /broken link/, href);
  }
});

test('lists, tables and either line ending', () => {
  const md = '# T\n\n- a\n  - b\n    - c\n- d\n\n| x | y |\n|---|---|\n| 1 | 2 |\n';
  const blocks = parse(md);
  assert.deepEqual(blocks[1].items.map((i) => [i.depth, i.text]), [[0, 'a'], [1, 'b'], [2, 'c'], [0, 'd']]);
  assert.deepEqual(blocks[2], { type: 'table', head: ['x', 'y'], rows: [['1', '2']] });
  assert.deepEqual(parse(md.replace(/\n/g, '\r\n')), blocks);
});

test('every translation has the headings and table rows of the English', () => {
  for (const page of PAGES) {
    const shape = (lang) => parse(read(sourceName(page, lang))).map((b) => {
      if (b.type === 'heading') return `h${b.level}`;
      if (b.type === 'list') return `list ${b.items.map((i) => i.depth).join('')}`;
      return b.type === 'table' ? `table ${b.head.length}x${b.rows.length}` : 'p';
    });
    for (const lang of LANGS) assert.deepEqual(shape(lang), shape('en'), sourceName(page, lang));
  }
});

test('ids are unique, the same sections exist in every language and every link resolves', () => {
  for (const page of PAGES) {
    const html = pages[`docs/${page}.html`];
    const all = ids(html);
    assert.equal(new Set(all).size, all.length, `${page}: repeated id`);
    const english = anchors(parse(read(`${page}.md`)));
    for (const name of english) for (const lang of LANGS) assert.ok(all.includes(lang === 'en' ? name : `${lang}-${name}`), `${page} ${lang} #${name}`);
    for (const [, href] of html.matchAll(/ href="([^"]+)"/g)) {
      if (/^(https?|mailto):/.test(href)) continue;
      const [path, anchor] = href.split('#');
      const [file, query] = path.split('?');
      if (query) assert.match(query, /^lang=(en|ru|fa|zh)$/);
      if (file && file !== './') assert.ok(pages[`docs/${file}`] !== undefined || read(file), `${page}: ${href}`);
      // "#download" is a section of the main page.
      if (anchor && file === './') assert.ok(read('index.html').includes(`id="${anchor}"`), href);
      else if (anchor) assert.ok(ids(file ? pages[`docs/${file}`] : html).includes(anchor), `${page}: ${href}`);
    }
  }
});

test('the script of each page parses', () => {
  for (const html of Object.values(pages)) {
    const script = /<script>([\s\S]*)<\/script>/.exec(html)[1];
    assert.doesNotThrow(() => new Function(script));
  }
});
