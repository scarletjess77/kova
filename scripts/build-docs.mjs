// Builds the site pages docs/faq.html and docs/reference.html from the markdown of the same
// name, each holding all four languages (docs/<page>.md is English, docs/<page>.<lang>.md
// the others). The markdown is the source; never edit the HTML by hand.
//   node scripts/build-docs.mjs          write the pages
//   node scripts/build-docs.mjs --check  fail if a page is out of date
//
// The converter covers what these files use: # ## ### headings, paragraphs, nested "- "
// lists, tables, **bold**, `code` and [links](url). Anything else, *emphasis* and _emphasis_
// included, is an error rather than being rendered wrong. Links are http(s), mailto or
// relative. Section ids come from the English headings (as GitHub makes them), so one link
// leads to the same section in every language.

import { existsSync, readFileSync, readdirSync, realpathSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const SITE = 'https://scarletjess77.github.io/kova/';
const REPO = 'https://github.com/scarletjess77/kova/blob/main/';

export const PAGES = ['faq', 'reference'];
export const LANGS = ['en', 'ru', 'fa', 'zh'];

// The page's own words, around the text that comes from the markdown.
const UI = {
  en: { contents: 'Contents', download: 'Download', guide: 'Guide', faq: 'FAQ', reference: 'Options reference' },
  ru: { contents: 'Содержание', download: 'Скачать', guide: 'Руководство', faq: 'Вопросы и ответы', reference: 'Справочник параметров' },
  fa: { contents: 'فهرست', download: 'دانلود', guide: 'راهنما', faq: 'پرسش‌های متداول', reference: 'مرجع گزینه‌ها' },
  zh: { contents: '目录', download: '下载', guide: '指南', faq: '常见问题', reference: '选项参考' },
};

export const sourceName = (page, lang) => (lang === 'en' ? `${page}.md` : `${page}.${lang}.md`);
const readText = (path) => readFileSync(join(root, path), 'utf8').replace(/^﻿/, '').replace(/\r\n?/g, '\n');

export const escapeHtml = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');

/** Markdown blocks: headings, paragraphs, lists (with the depth of each item) and tables. */
export function parse(markdown) {
  const lines = markdown.replace(/\r\n?/g, '\n').split('\n');
  const heading = /^(#{1,3}) +(.+?) *$/;
  const item = /^((?: {2})*)- +(.*)$/;
  const blocks = [];
  const fail = (i, why) => { throw new Error(`line ${i + 1}: ${why}: ${lines[i]}`); };
  const checkSupported = (i) => {
    if (item.test(lines[i])) return;
    if (/^(\s|```|~~~|>|\d+[.)] |#{4,}|[*+] |(-{3,}|={3,}|\*{3,})\s*$|<[a-zA-Z!/])/.test(lines[i])) fail(i, 'unsupported markdown');
  };
  let i = 0;
  while (i < lines.length) {
    if (!lines[i].trim()) { i++; continue; }
    checkSupported(i);
    const h = heading.exec(lines[i]);
    if (h) {
      blocks.push({ type: 'heading', level: h[1].length, text: h[2] });
      i++;
    } else if (item.test(lines[i])) {
      const items = [];
      for (let m; i < lines.length && (m = item.exec(lines[i])); i++) {
        const depth = m[1].length / 2;
        if (depth > (items.length ? items.at(-1).depth + 1 : 0)) fail(i, 'list indented too far');
        items.push({ depth, text: m[2] });
      }
      blocks.push({ type: 'list', items });
    } else if (lines[i].startsWith('|')) {
      const rows = [];
      for (; i < lines.length && lines[i].startsWith('|'); i++) {
        const row = lines[i].trimEnd();
        if (!row.endsWith('|')) fail(i, 'a table row must end with |');
        rows.push(row.slice(1, -1).split('|').map((c) => c.trim()));
      }
      if (rows.length < 2 || !rows[1].every((c) => /^:?-+:?$/.test(c))) fail(i - 1, 'a table needs a header and a --- row');
      if (rows.some((r) => r.length !== rows[0].length)) fail(i - 1, 'table rows differ in length');
      blocks.push({ type: 'table', head: rows[0], rows: rows.slice(2) });
    } else {
      const text = [lines[i++]];
      while (i < lines.length && lines[i].trim() && !heading.test(lines[i]) && !item.test(lines[i]) && !lines[i].startsWith('|')) {
        checkSupported(i);
        text.push(lines[i++]);
      }
      blocks.push({ type: 'paragraph', text: text.join(' ') });
    }
  }
  return blocks;
}

const INLINE = /`([^`]+)`|\[((?:`[^`]*`|[^\]`])+)\]\(([^()\s]+)\)|\*\*(.+?)\*\*/g;

// *x*, _x_ and __x__ as GitHub reads them: underscores inside a word (proxy_groups) and a
// marker with no partner (*.local) are ordinary text.
const EMPHASIS = /\*(?![\s*])[^*]*?(?<![\s*])\*|(?<![\p{L}\p{N}_])(__?)(?![\s_]).*?(?<![\s_])\1(?![\p{L}\p{N}_])/u;

/** The text where emphasis could be: without code, link targets, bare addresses and bold. */
const prose = (text) => text
  .replace(/`[^`]*`/g, 'x')
  .replace(/\]\([^()\s]*\)/g, ']')
  .replace(/\b(?:https?:\/\/|mailto:)[^\s)\]]*?(?=[*_.,;:!?]*(?:[\s)\]]|$))/gi, 'x')
  .replace(/\*\*/g, '');

/** Inline markdown as HTML. `link(href, label)` says where a link leads and what it reads. */
export function inline(text, link = (href, label) => ({ href, label })) {
  if (EMPHASIS.test(prose(text))) throw new Error(`unsupported markdown (emphasis) in: ${text}`);
  const plain = (s) => {
    if (s.includes('**') || s.includes('`') || s.includes('](')) throw new Error(`unclosed or unsupported markdown in: ${text}`);
    return escapeHtml(s);
  };
  let out = '';
  let end = 0;
  for (const m of text.matchAll(INLINE)) {
    out += plain(text.slice(end, m.index));
    end = m.index + m[0].length;
    if (m[1] !== undefined) {
      out += `<code>${escapeHtml(m[1])}</code>`;
    } else if (m[2] !== undefined) {
      const to = link(m[3], m[2]);
      out += `<a href="${escapeHtml(to.href)}">${inline(to.label, link)}</a>`;
    } else {
      out += `<strong>${inline(m[4], link)}</strong>`;
    }
  }
  return out + plain(text.slice(end));
}

/** A heading or paragraph without its markdown. */
const strip = (text) => text.replace(INLINE, (_, code, label, __, bold) => code ?? strip(label ?? bold));

/** The anchor GitHub gives a heading. */
export const slug = (text) => strip(text).toLowerCase().replace(/[^\p{L}\p{M}\p{N}_ -]/gu, '').replace(/ /g, '-');

/** The anchors of a file's headings in order; a repeated one gets -1, -2, ... */
export function anchors(blocks) {
  const seen = new Map();
  return blocks.filter((b) => b.type === 'heading').map((b) => {
    const base = slug(b.text);
    const n = seen.get(base) ?? 0;
    seen.set(base, n + 1);
    return n ? `${base}-${n}` : base;
  });
}

/** Reads every source and checks that each translation has the headings of the English. */
function load() {
  const docs = {};
  for (const page of PAGES) {
    docs[page] = {};
    for (const lang of LANGS) {
      const name = sourceName(page, lang);
      let blocks;
      try {
        blocks = parse(readText(`docs/${name}`));
      } catch (e) {
        throw new Error(`docs/${name}: ${e.message}`);
      }
      const levels = blocks.filter((b) => b.type === 'heading').map((b) => b.level).join('');
      if (!levels.startsWith('1') || levels.slice(1).includes('1')) throw new Error(`docs/${name}: needs one # title, first`);
      docs[page][lang] = { name, blocks, levels, title: strip(blocks.find((b) => b.type === 'heading').text) };
    }
    const { en } = docs[page];
    en.anchors = anchors(en.blocks);
    for (const lang of LANGS) {
      if (docs[page][lang].levels !== en.levels) throw new Error(`docs/${docs[page][lang].name}: its headings do not match docs/${en.name}`);
    }
  }
  return docs;
}

/**
 * Whether the repository has this file or folder, spelled exactly so: Windows takes any
 * case, GitHub does not.
 */
function inRepository(path) {
  let dir = root;
  for (const name of path.split('/').filter(Boolean)) {
    try {
      if (!readdirSync(dir).includes(name)) return false;
    } catch {
      return false; // a part of the path is a file
    }
    dir = join(dir, name);
  }
  return true;
}

/** A path from a URL as the name on disk; empty if it is not valid percent-encoding. */
const decoded = (path) => {
  try {
    return decodeURIComponent(path);
  } catch {
    return '';
  }
};

/** Where a link in the markdown leads on the site. Throws if it leads nowhere. */
export function linker(docs, page, lang) {
  return (href, label) => {
    const scheme = /^([a-z][a-z0-9+.-]*):/i.exec(href)?.[1].toLowerCase();
    if (scheme) {
      if (!['http', 'https', 'mailto'].includes(scheme)) throw new Error(`docs/${sourceName(page, lang)}: ${scheme}: links are not allowed: ${href}`);
      return { href, label };
    }
    const [path, anchor] = href.split('#');
    const own = path ? /^(faq|reference)(?:\.(?:ru|fa|zh))?\.md$/.exec(path)?.[1] : page;
    if (own) {
      if (anchor && !docs[own].en.anchors.includes(anchor)) throw new Error(`docs/${sourceName(page, lang)}: no section #${anchor} for ${href}`);
      const to = (path ? `${own}.html?lang=${lang}` : '') + (anchor ? `#${anchor}` : '');
      // "[reference.md](reference.md)" reads as the page's title on the site.
      return { href: to, label: label === path ? docs[own][lang].title : label };
    }
    // Anything else in the repository has no page on the site: link it on GitHub.
    const url = new URL(href, `${REPO}docs/`);
    const file = url.href.startsWith(REPO) ? decoded(url.pathname.slice(new URL(REPO).pathname.length)) : '';
    if (!file || !inRepository(file)) throw new Error(`docs/${sourceName(page, lang)}: broken link ${href}`);
    if (anchor && file.endsWith('.md') && !anchors(parse(headingsOnly(readText(file)))).includes(anchor)) {
      throw new Error(`docs/${sourceName(page, lang)}: no section #${anchor} in ${file}`);
    }
    return { href: url.href, label };
  };
}

// Other files may use markdown the converter does not; only their headings matter here.
const headingsOnly = (md) => md.replace(/^```[\s\S]*?^```/gm, '').split('\n').filter((l) => /^#{1,3} /.test(l)).join('\n');

function listHtml(items, text) {
  let out = '';
  let depth = -1;
  for (const it of items) {
    if (it.depth > depth) {
      out += '\n<ul>';
      depth = it.depth;
    } else {
      for (; depth > it.depth; depth--) out += '</li>\n</ul>';
      out += '</li>';
    }
    out += `\n<li>${text(it.text)}`;
  }
  for (; depth >= 0; depth--) out += '</li>\n</ul>';
  return out.slice(1);
}

function body(docs, page, lang) {
  const link = linker(docs, page, lang);
  const text = (s) => inline(s, link);
  const ids = docs[page].en.anchors;
  const id = (slugName) => (lang === 'en' ? slugName : `${lang}-${slugName}`);
  const toc = [];
  const html = [];
  let n = 0;
  for (const b of docs[page][lang].blocks) {
    if (b.type === 'heading') {
      const anchor = ids[n++];
      html.push(`<h${b.level} id="${id(anchor)}">${text(b.text)}</h${b.level}>`);
      // The links carry no language: the script finds the section in the one shown.
      if (b.level > 1) toc.push(`<a class="l${b.level}" href="#${anchor}">${escapeHtml(strip(b.text))}</a>`);
    } else if (b.type === 'paragraph') {
      html.push(`<p>${text(b.text)}</p>`);
    } else if (b.type === 'list') {
      html.push(listHtml(b.items, text));
    } else {
      const row = (cells, tag) => `<tr>${cells.map((c) => `<${tag}>${text(c)}</${tag}>`).join('')}</tr>`;
      html.push([
        `<div class="table-scroll"><table${b.head.length > 2 ? ' class="wide"' : ''}>`,
        `<thead>${row(b.head, 'th')}</thead>`,
        '<tbody>',
        ...b.rows.map((r) => row(r, 'td')),
        '</tbody>',
        '</table></div>',
      ].join('\n'));
    }
  }
  const rtl = lang === 'fa' ? ' dir="rtl"' : ' dir="ltr"';
  return `<div class="wrap layout" data-l="${lang}" lang="${lang}"${rtl}${lang === 'en' ? '' : ' hidden'}>
<nav class="toc" aria-label="${escapeHtml(UI[lang].contents)}">
${toc.join('\n')}
</nav>
<main>
${html.join('\n')}
</main>
</div>`;
}

/** The first paragraph of the English page, for the description. */
function summary(doc) {
  const text = strip(doc.blocks.find((b) => b.type === 'paragraph').text);
  const first = /^.*?\.(?= |$)/.exec(text)?.[0] ?? text;
  return `${doc.title}. ${first}`;
}

// A value inside <script>: nothing in it may end the element.
const json = (value) => JSON.stringify(value).replace(/</g, '\\u003c');

function pageHtml(docs, page) {
  const { en } = docs[page];
  const titles = Object.fromEntries(LANGS.map((l) => [l, docs[page][l].title]));
  const words = (key) => `data-en="${UI.en[key]}" data-ru="${UI.ru[key]}" data-fa="${UI.fa[key]}" data-zh="${UI.zh[key]}">${UI.en[key]}`;
  const description = escapeHtml(summary(en));
  return `<!doctype html>
<!-- Made by scripts/build-docs.mjs from docs/${page}*.md. Do not edit by hand. -->
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${escapeHtml(en.title)}</title>
<meta name="description" content="${description}">
<link rel="icon" href="icon.png">
<meta property="og:type" content="article">
<meta property="og:site_name" content="Kova">
<meta property="og:title" content="${escapeHtml(en.title)}">
<meta property="og:description" content="${description}">
<meta property="og:url" content="${SITE}${page}.html">
<meta property="og:image" content="${SITE}og.png">
<meta name="twitter:card" content="summary_large_image">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500&family=Onest:wght@400;500;600&family=Unbounded:wght@500&family=Vazirmatn:wght@400;500;600;700&display=swap">
<style>
${CSS}
</style>
</head>
<body>
<header class="top">
  <div class="wrap top-in">
    <a class="brand" href="./"><img src="icon.png" alt="">Kova</a>
    <span class="spacer"></span>
    <div class="seg" role="group" aria-label="Language">
      <button type="button" data-lang="en" aria-pressed="true">EN</button>
      <button type="button" data-lang="ru" aria-pressed="false">RU</button>
      <button type="button" data-lang="fa" aria-pressed="false" lang="fa">FA</button>
      <button type="button" data-lang="zh" aria-pressed="false" lang="zh">ZH</button>
    </div>
    <a class="btn primary" href="./#download" ${words('download')}</a>
  </div>
</header>

${LANGS.map((lang) => body(docs, page, lang)).join('\n\n')}

<footer>
  <div class="wrap"><a href="./">Kova</a> · <a href="guide.html" ${words('guide')}</a> · <a href="faq.html" data-page="faq.html" ${words('faq')}</a> · <a href="reference.html" data-page="reference.html" ${words('reference')}</a> · <a href="https://github.com/scarletjess77/kova">GitHub</a></div>
</footer>

<script>
  const TITLES = ${json(titles)};
  ${SCRIPT}
</script>
</body>
</html>
`;
}

// Same tokens, header and language switch as docs/guide.html.
const CSS = `:root {
  --bg: #09090a; --panel: #17171a; --sunk: #0c0c0e; --line: #242428; --line-2: #323238;
  --fg: #ededef; --muted: #9b9ba3; --faint: #6c6c75;
  --accent: #f2f2f4; --accent-fg: #111113; --accent-soft: #232327;
  --head-bg: rgb(9 9 10 / .82);
  --f-display: 'Unbounded', 'Vazirmatn', 'Segoe UI', system-ui, sans-serif;
  --f-ui: 'Onest', 'Vazirmatn', 'Segoe UI', system-ui, sans-serif;
  --f-mono: 'JetBrains Mono', ui-monospace, Consolas, monospace;
  color-scheme: dark;
}
@media (prefers-color-scheme: light) {
  :root {
    --bg: #f4f4f6; --panel: #ffffff; --sunk: #f0f0f2; --line: #e1e1e5; --line-2: #c8c8ce;
    --fg: #141416; --muted: #5d5d65; --faint: #85858d;
    --accent: #17171a; --accent-fg: #ffffff; --accent-soft: #e9e9ec;
    --head-bg: rgb(244 244 246 / .84);
    color-scheme: light;
  }
}
* { box-sizing: border-box; }
html { scroll-behavior: smooth; }
body { margin: 0; background: var(--bg); color: var(--fg); font: 16px/1.65 var(--f-ui); -webkit-font-smoothing: antialiased; }
a { color: inherit; }
[hidden] { display: none !important; }
:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; border-radius: 6px; }
.wrap { max-width: 1060px; margin: 0 auto; padding: 0 16px; }

.top { position: sticky; top: 0; z-index: 5; background: var(--head-bg); backdrop-filter: blur(12px); border-bottom: 1px solid var(--line); }
.top-in { display: flex; align-items: center; gap: 12px; height: 60px; }
.brand { display: flex; align-items: center; gap: 8px; font: 500 17px var(--f-display); text-decoration: none; }
.brand img { width: 26px; height: 26px; border-radius: 7px; }
.spacer { flex: 1; }
.seg { display: inline-flex; background: var(--sunk); border: 1px solid var(--line); border-radius: 9px; padding: 4px; gap: 2px; }
.seg button { border: 0; background: none; color: var(--muted); font: 500 13px var(--f-ui); padding: 4px 10px; border-radius: 6px; cursor: pointer; }
.seg button[aria-pressed="true"] { background: var(--panel); color: var(--fg); }
.btn { display: inline-flex; align-items: center; gap: 6px; padding: 8px 12px; border-radius: 9px; border: 1px solid var(--line-2); text-decoration: none; font-size: 14px; font-weight: 500; }
.btn.primary { background: var(--accent); color: var(--accent-fg); border-color: var(--accent); }
@media (max-width: 420px) { .top-in { gap: 8px; } .seg button { padding: 4px 7px; } .btn { padding: 8px; } }

.layout { display: grid; grid-template-columns: 250px minmax(0, 1fr); gap: 40px; padding: 40px 16px 80px; }
.toc { position: sticky; top: 84px; align-self: start; max-height: calc(100vh - 100px); overflow-y: auto; display: flex; flex-direction: column; gap: 2px; font-size: 14px; line-height: 1.45; }
.toc a { color: var(--muted); text-decoration: none; padding: 4px 10px; border-radius: 8px; }
.toc a:hover { color: var(--fg); background: var(--accent-soft); }
.toc a.l2 { color: var(--fg); font-weight: 500; margin-top: 6px; }
.toc a.l3 { padding-inline-start: 22px; font-size: 13px; }
/* On a phone the contents list the main sections only, so the text starts soon. */
@media (max-width: 820px) { .layout { grid-template-columns: minmax(0, 1fr); gap: 24px; padding-top: 24px; } .toc { position: static; max-height: none; } .toc a.l3 { display: none; } .toc a.l2 { margin-top: 0; } }

main { min-width: 0; overflow-wrap: break-word; }
h1 { font: 500 clamp(26px, 5vw, 40px)/1.2 var(--f-display); margin: 0 0 16px; letter-spacing: -.5px; }
h2 { font: 500 21px/1.35 var(--f-display); margin: 40px 0 12px; scroll-margin-top: 76px; }
h3 { font-size: 17px; line-height: 1.45; margin: 24px 0 6px; scroll-margin-top: 76px; }
p, ul { max-width: 720px; }
ul { padding-inline-start: 24px; }
li { margin: 4px 0; }
strong { font-weight: 600; }
code { font: .9em var(--f-mono); background: var(--sunk); border: 1px solid var(--line); border-radius: 5px; padding: 1px 4px; direction: ltr; unicode-bidi: isolate; }
.table-scroll { overflow-x: auto; max-width: 760px; margin: 12px 0; }
table { border-collapse: collapse; width: 100%; font-size: 15px; }
table.wide { min-width: 520px; }
th, td { text-align: start; padding: 8px 10px; border-bottom: 1px solid var(--line); vertical-align: top; }
th { color: var(--muted); font-weight: 500; font-size: 14px; }
footer { border-top: 1px solid var(--line); color: var(--faint); font-size: 14px; padding: 24px 0 40px; }`;

// The language: ?lang= (the app sends it), else the choice made on the site, else the
// browser's. A #section is shown in whichever language that is.
const SCRIPT = `const LANGS = ['en', 'ru', 'fa', 'zh'];
  let lang = 'en';
  function jump() {
    let hash = location.hash.slice(1);
    try { hash = decodeURIComponent(hash); } catch (e) { /* not encoded */ }
    if (!hash) return;
    const name = hash.replace(/^(ru|fa|zh)-/, '');
    const el = document.getElementById(lang === 'en' ? name : lang + '-' + name) || document.getElementById(hash);
    if (el) el.scrollIntoView();
  }
  function setLang(next, remember) {
    lang = next;
    document.documentElement.lang = next;
    document.documentElement.dir = next === 'fa' ? 'rtl' : 'ltr';
    for (const el of document.querySelectorAll('[data-l]')) el.hidden = el.dataset.l !== next;
    for (const b of document.querySelectorAll('[data-lang]')) b.setAttribute('aria-pressed', String(b.dataset.lang === next));
    for (const el of document.querySelectorAll('[data-en]')) el.textContent = el.dataset[next];
    for (const a of document.querySelectorAll('[data-page]')) a.setAttribute('href', a.dataset.page + '?lang=' + next);
    document.title = TITLES[next];
    // Same key as the main page and the guide.
    if (remember) { try { localStorage.setItem('kova-lang', next); } catch (e) { /* private window */ } }
  }
  for (const b of document.querySelectorAll('[data-lang]')) {
    b.addEventListener('click', () => {
      setLang(b.dataset.lang, true);
      const url = new URL(location.href);
      if (url.searchParams.has('lang')) {
        url.searchParams.set('lang', b.dataset.lang);
        history.replaceState(null, '', url);
      }
      jump();
    });
  }
  for (const a of document.querySelectorAll('a[href^="#"]')) {
    a.addEventListener('click', (e) => {
      if (e.button || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
      e.preventDefault();
      history.pushState(null, '', a.getAttribute('href'));
      jump();
    });
  }
  addEventListener('hashchange', jump);
  addEventListener('popstate', jump);
  let saved = null;
  try { saved = localStorage.getItem('kova-lang'); } catch (e) { /* storage blocked */ }
  const asked = (new URLSearchParams(location.search).get('lang') || '').toLowerCase();
  const browser = (navigator.language || '').toLowerCase();
  setLang([asked, saved].find((l) => LANGS.includes(l)) || LANGS.find((l) => browser.startsWith(l)) || 'en', false);
  jump();
  addEventListener('load', jump);`;

/** Every page as it should be, by its path in the repository. */
export function build() {
  const docs = load();
  return Object.fromEntries(PAGES.map((page) => [`docs/${page}.html`, pageHtml(docs, page)]));
}

const sameText = (a, b) => a.replace(/\r\n/g, '\n') === b.replace(/\r\n/g, '\n');

/** The pages that are missing or differ from the markdown (line endings aside). */
export function outdated(pages = build()) {
  return Object.keys(pages).filter((path) => !existsSync(join(root, path)) || !sameText(readFileSync(join(root, path), 'utf8'), pages[path]));
}

function main(args) {
  if (args.some((a) => a !== '--check')) throw new Error('usage: node scripts/build-docs.mjs [--check]');
  const pages = build();
  if (args.includes('--check')) {
    const old = outdated(pages);
    if (old.length) throw new Error(`out of date: ${old.join(', ')}. Run: node scripts/build-docs.mjs`);
    console.log('The documentation pages are up to date.');
    return;
  }
  // The line endings of the checkout, so that Git sees no change where there is none.
  const crlf = readFileSync(join(root, 'docs/faq.md'), 'utf8').includes('\r\n');
  for (const [path, html] of Object.entries(pages)) {
    writeFileSync(join(root, path), crlf ? html.replace(/\n/g, '\r\n') : html);
    console.log(`wrote ${path}`);
  }
}

const isMain = () => {
  try {
    return realpathSync(fileURLToPath(import.meta.url)) === realpathSync(resolve(process.argv[1]));
  } catch {
    return false;
  }
};

if (isMain()) {
  try {
    main(process.argv.slice(2));
  } catch (e) {
    console.error(e.message);
    process.exitCode = 1;
  }
}
