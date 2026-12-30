const API_BASE = window.location.protocol === 'file:' ? 'https://clashgram.org' : window.location.origin;
const SITE_URL = window.location.protocol === 'file:' ? API_BASE : window.location.origin;

const $ = (id) => document.getElementById(id);
const el = (tag, className, text) => {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text != null) node.textContent = text;
  return node;
};

const state = {
  lang: localStorage.getItem('lastwave_docs_lang') === 'js' ? 'js' : 'curl',
  view: 'home',
  track: null,
  format: 'line',
  query: '',
  offset: 0,
  limit: 20,
};
let toastTimer = 0;
function toast(message, ok = true) {
  const node = $('toast');
  node.textContent = message;
  node.toggleAttribute('data-fail', !ok);
  node.classList.add('show');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => node.classList.remove('show'), 1800);
}
const VIEWS = {
  home: { node: 'view-home', nav: 'nav-home', path: '/', title: 'Lastwave Lyrics' },
  api: { node: 'view-docs', nav: 'nav-api', path: '/docs', title: 'API · Lastwave Lyrics' },
  logs: { node: 'view-logs', nav: 'nav-logs', path: '/logs', title: 'Logs · Lastwave Lyrics' },
  about: { node: 'view-about', nav: 'nav-about', path: '/about', title: 'About · Lastwave Lyrics' },
  song: { node: 'view-song', nav: null, path: '/song', title: 'Lyrics · Lastwave Lyrics' },
  terms: { node: 'view-terms', nav: null, path: '/terms', title: 'Terms of use · Lastwave Lyrics' },
  privacy: { node: 'view-privacy', nav: null, path: '/privacy', title: 'Privacy policy · Lastwave Lyrics' },
  apiterms: { node: 'view-api-terms', nav: null, path: '/api-terms', title: 'API terms · Lastwave Lyrics' },
};

function viewFromPath(path) {
  if (path.startsWith('/docs')) return 'api';
  if (path.startsWith('/logs')) return 'logs';
  if (path.startsWith('/about')) return 'about';
  if (path.startsWith('/song')) return 'song';
  if (path.startsWith('/terms')) return 'terms';
  if (path.startsWith('/privacy')) return 'privacy';
  if (path.startsWith('/api-terms')) return 'apiterms';
  return 'home';
}
function moveInk() {
  const ink = $('nav-ink');
  const link = VIEWS[state.view].nav && $(VIEWS[state.view].nav);
  if (!link) { ink.style.opacity = '0'; return; }
  const box = link.getBoundingClientRect();
  const base = ink.parentElement.getBoundingClientRect();
  const inset = 11;
  ink.style.transform = `translateX(${box.left - base.left + inset}px) scaleX(${(box.width - inset * 2) / 100})`;
  ink.style.opacity = '1';
}
window.addEventListener('resize', moveInk);

function setActiveView(view, updateUrl = true) {
  const prev = state.view;
  state.view = view in VIEWS ? view : 'home';
  for (const [name, v] of Object.entries(VIEWS)) {
    const active = name === state.view;
    const node = $(v.node);
    node.hidden = !active;
    if (active && prev !== name) {
      node.classList.remove('view-enter');
      void node.offsetWidth;
      node.classList.add('view-enter');
    }
    if (v.nav) $(v.nav).setAttribute('aria-current', active ? 'page' : 'false');
  }
  document.title = VIEWS[state.view].title;
  if (updateUrl && state.view !== 'song' && window.location.protocol !== 'file:' && window.location.pathname !== VIEWS[state.view].path) {
    history.pushState(null, '', VIEWS[state.view].path);
  }
  if (state.view === 'logs') startLogs();
  else stopLogs();
  moveInk();
}

document.querySelectorAll('[data-view-link]').forEach((link) => {
  link.addEventListener('click', (e) => {
    if (e.metaKey || e.ctrlKey || e.shiftKey || e.button !== 0) return;
    e.preventDefault();
    window.scrollTo({ top: 0, behavior: 'instant' });
    setActiveView(link.dataset.viewLink, true);
  });
});

window.addEventListener('popstate', () => setActiveView(viewFromPath(window.location.pathname), false));

document.addEventListener('keydown', (e) => {
  if (e.key !== '/' || e.metaKey || e.ctrlKey || e.altKey || e.target.matches('input, textarea, select, [contenteditable]')) return;
  e.preventDefault();
  if (state.view === 'api') { $('docs-filter').focus(); return; }
  if (state.view !== 'home') {
    if (state.view === 'song') { window.open('/', '_self'); return; }
    window.scrollTo({ top: 0, behavior: 'instant' });
    setActiveView('home', true);
  }
  $('search-q').focus();
});
const pad = (n, w = 2) => String(n).padStart(w, '0');

function formatClock(ms) {
  const safe = Math.max(0, Math.round(ms || 0));
  const sec = Math.floor(safe / 1000);
  return `${pad(Math.floor(sec / 60))}:${pad(sec % 60)}.${pad(Math.floor((safe % 1000) / 10))}`;
}

function formatTtmlTs(ms) {
  const safe = Math.max(0, Math.round(ms || 0));
  const sec = Math.floor(safe / 1000);
  return `${pad(Math.floor(sec / 60))}:${pad(sec % 60)}.${pad(safe % 1000, 3)}`;
}

function formatDuration(ms) {
  const sec = Math.max(0, Math.round((ms || 0) / 1000));
  return `${Math.floor(sec / 60)}:${pad(sec % 60)}`;
}

function formatUptime(secs) {
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const m = Math.floor((secs % 3600) / 60);
  if (d) return `${d}d ${h}h`;
  if (h) return `${h}h ${pad(m)}m`;
  return `${m}m ${pad(secs % 60)}s`;
}

const escapeXml = (s) => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
const splitSpace = (text) => String(text).match(/^(.*?)(\s*)$/s).slice(1);

function buildTtml(track) {
  const timing = track.syncType === 'word' ? 'Word' : 'Line';
  const body = (track.lines || [])
    .map((line) => {
      const end = line.end != null ? ` end="${formatTtmlTs(line.end)}"` : '';
      const inner = line.words?.length
        ? line.words
            .map((w) => `<span begin="${formatTtmlTs(w.start)}"${w.end != null ? ` end="${formatTtmlTs(w.end)}"` : ''}>${escapeXml(w.text)}</span>`)
            .join('')
        : escapeXml(line.text);
      return `      <p begin="${formatTtmlTs(line.start)}"${end}>${inner}</p>`;
    })
    .join('\n');
  return `<?xml version="1.0" encoding="utf-8"?>\n<tt xmlns="http://www.w3.org/ns/ttml" xmlns:itunes="http://music.apple.com/lyric-ttml-internal" itunes:timing="${timing}">\n  <body>\n    <div dur="${formatTtmlTs(track.durationMs)}">\n${body}\n    </div>\n  </body>\n</tt>\n`;
}

function buildLrc(track, withWords) {
  return (track.lines || [])
    .map((line) => {
      const head = `[${formatClock(line.start)}]`;
      if (withWords && line.words?.length) return head + line.words.map((w) => `<${formatClock(w.start)}>${w.text}`).join('');
      return head + line.text;
    })
    .join('\n') + '\n';
}

const buildPlain = (track) => (track.lines || []).map((l) => l.text).join('\n');

function download(filename, content, mime) {
  const url = URL.createObjectURL(new Blob([content], { type: mime }));
  const a = Object.assign(document.createElement('a'), { href: url, download: filename });
  document.body.append(a);
  a.click();
  a.remove();
  URL.revokeObjectURL(url);
}
function legacyCopy(text) {
  const prev = document.activeElement;
  const field = Object.assign(document.createElement('textarea'), { value: text });
  field.setAttribute('readonly', '');
  field.style.cssText = 'position:fixed;inset-block-start:0;opacity:0';
  document.body.append(field);
  field.select();
  try {
    return document.execCommand('copy');
  } finally {
    field.remove();
    prev?.focus({ preventScroll: true });
  }
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return legacyCopy(text);
  }
}

const copyTimers = new WeakMap();

async function runCopy(button, target) {
  const text = target.innerText.trim();
  if (!text) return;
  const ok = await copyText(text);
  clearTimeout(copyTimers.get(button));
  button.dataset.state = ok ? 'copied' : 'failed';
  button.textContent = ok ? 'Copied' : 'Failed';
  copyTimers.set(button, setTimeout(() => {
    delete button.dataset.state;
    button.textContent = 'Copy';
  }, 1600));
}

document.addEventListener('command', (e) => {
  if (e.command === '--copy' && e.target) runCopy(e.source, e.target);
}, true);

if (!('CommandEvent' in window)) {
  document.addEventListener('click', (e) => {
    if (e.defaultPrevented) return;
    const btn = e.target.closest('button[command="--copy"]');
    const target = btn && document.getElementById(btn.getAttribute('commandfor'));
    if (target) runCopy(btn, target);
  });
}
function buildSnippets(base) {
  const lyrics = `${base}/v1/lyrics?title=Wildest+Dreams&artist=Taylor+Swift&duration=220`;
  return {
    quickstart: {
      curl: `curl -s --compressed \\\n  "${lyrics}"`,
      js: `const res = await fetch(\n  "${lyrics}"\n);\nconst track = await res.json();`,
    },
    'get-lyrics': {
      curl: `curl -s --compressed \\\n  "${base}/v1/lyrics?isrc=USUG11904206"`,
      js: `const params = new URLSearchParams({\n  title: "Blinding Lights",\n  artist: "The Weeknd",\n});\nconst track = await (await fetch(\`${base}/v1/lyrics?\${params}\`)).json();`,
    },
    isrc: {
      curl: `curl -s --compressed \\\n  "${base}/v1/isrc/USUG11904206"`,
      js: `const track = await (await fetch("${base}/v1/isrc/USUG11904206")).json();`,
    },
    search: {
      curl: `curl -s "${base}/v1/search?q=blinding+lights&limit=10"`,
      js: `const res = await fetch("${base}/v1/search?q=blinding+lights&limit=10");\nconst { results } = await res.json();`,
    },
    track: {
      curl: `curl -s "${base}/v1/track/2720639"`,
      js: `const info = await (await fetch("${base}/v1/track/2720639")).json();`,
    },
    batch: {
      curl: `curl -s -X POST "${base}/v1/batch" \\\n  -H "Content-Type: application/json" \\\n  -d '[{"key":"a","title":"Wildest Dreams","artist":"Taylor Swift"}]'`,
      js: `const res = await fetch("${base}/v1/batch", {\n  method: "POST",\n  headers: { "Content-Type": "application/json" },\n  body: JSON.stringify([\n    { key: "a", title: "Wildest Dreams", artist: "Taylor Swift" },\n  ]),\n});\nconst { results } = await res.json();`,
    },
    upload: {
      curl: `curl -s -X POST "${base}/v1/lyrics" \\\n  -H "Content-Type: application/json" \\\n  -H "X-Publish-Token: PREFIX:NONCE" \\\n  -d '{"title":"Song","artist":"Artist","duration":180,"ttml":"<tt>…</tt>"}'`,
      js: `const res = await fetch("${base}/v1/lyrics", {\n  method: "POST",\n  headers: { "Content-Type": "application/json", "X-Publish-Token": "PREFIX:NONCE" },\n  body: JSON.stringify({\n    title: "Song",\n    artist: "Artist",\n    duration: 180,\n    ttml: "<tt>…</tt>",\n  }),\n});`,
    },
    collect: {
      curl: `curl -s -X POST "${base}/v1/collect" \\\n  -H "Content-Type: application/json" \\\n  -d '{"title":"Song","artist":"Artist","duration":180,"isrc":"USUG11904206","lrc":"[00:05.00]Line one\\n[00:09.00]Line two"}'`,
      js: `const res = await fetch("${base}/v1/collect", {\n  method: "POST",\n  headers: { "Content-Type": "application/json" },\n  body: JSON.stringify({\n    title: "Song",\n    artist: "Artist",\n    duration: 180,\n    isrc: "USUG11904206",\n    lrc: "[00:05.00]Line one\\n[00:09.00]Line two",\n  }),\n});`,
    },
    challenge: {
      curl: `curl -s -X POST "${base}/api/request-challenge"`,
      js: `const { prefix, target } = await (\n  await fetch("${base}/api/request-challenge", { method: "POST" })\n).json();`,
    },
    publish: {
      curl: `curl -s -X POST "${base}/api/publish" \\\n  -H "Content-Type: application/json" \\\n  -H "X-Publish-Token: PREFIX:NONCE" \\\n  -d '{"trackName":"Song","artistName":"Artist","duration":180,"syncedLyrics":"[00:05.00]Line one\\n[00:09.00]Line two"}'`,
      js: `const res = await fetch("${base}/api/publish", {\n  method: "POST",\n  headers: { "Content-Type": "application/json", "X-Publish-Token": "PREFIX:NONCE" },\n  body: JSON.stringify({\n    trackName: "Song",\n    artistName: "Artist",\n    duration: 180,\n    syncedLyrics: "[00:05.00]Line one\\n[00:09.00]Line two",\n  }),\n});`,
    },
    lrclib: {
      curl: `curl -s "${base}/api/get?track_name=Blinding+Lights&artist_name=The+Weeknd&duration=200"`,
      js: `const res = await fetch(\n  "${base}/api/get?track_name=Blinding+Lights&artist_name=The+Weeknd&duration=200"\n);\nconst { syncedLyrics } = await res.json();`,
    },
    'lrclib-id': {
      curl: `curl -s --compressed "${base}/api/get/2"`,
      js: `const track = await (await fetch("${base}/api/get/2")).json();`,
    },
    'lrclib-search': {
      curl: `curl -s "${base}/api/search?q=blinding+lights"`,
      js: `const items = await (await fetch("${base}/api/search?q=blinding+lights")).json();`,
    },
    'lrclib-v2-search': {
      curl: `curl -s "${base}/api/v2/search?q=blinding+lights"`,
      js: `const items = await (await fetch("${base}/api/v2/search?q=blinding+lights")).json();`,
    },
  };
}

const escapeHtml = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

const HIGHLIGHTERS = {
  json: [
    /("(?:\\.|[^"\\])*")(\s*:)?|\b(true|false|null)\b|(-?\b\d+(?:\.\d+)?\b)/g,
    (m, str, colon, kw, num) => (str ? (colon ? `<span class="tk-key">${str}</span>${colon}` : `<span class="tk-str">${str}</span>`) : kw ? `<span class="tk-kw">${kw}</span>` : `<span class="tk-num">${num}</span>`),
  ],
  code: [
    /('(?:\\.|[^'\\])*'|"(?:\\.|[^"\\])*"|`(?:\\.|[^`\\])*`)|\b(const|await|async|new|return|true|false|null|curl)\b|(\s)(--?[a-zA-Z][\w-]*)|\b(\d+)\b/g,
    (m, str, kw, sp, flag, num) => (str ? `<span class="tk-str">${str}</span>` : kw ? `<span class="tk-kw">${kw}</span>` : flag ? `${sp}<span class="tk-flag">${flag}</span>` : `<span class="tk-num">${num}</span>`),
  ],
};

function highlight(node, kind) {
  const [re, fn] = HIGHLIGHTERS[kind];
  node.innerHTML = escapeHtml(node.textContent).replace(re, fn);
}

function renderDocsCode() {
  const snippets = buildSnippets(SITE_URL);
  $('docs-base-url-code').textContent = SITE_URL;
  document.querySelectorAll('code[data-template]').forEach((node) => {
    node.textContent = snippets[node.dataset.template][state.lang];
    highlight(node, 'code');
  });
}

function setDocsLanguage(lang) {
  state.lang = lang;
  localStorage.setItem('lastwave_docs_lang', lang);
  document.querySelectorAll('.code-tab').forEach((tab) => {
    const active = tab.dataset.lang === lang;
    tab.classList.toggle('active', active);
    tab.setAttribute('aria-selected', String(active));
  });
  renderDocsCode();
}

document.querySelectorAll('.code-tab').forEach((tab) => tab.addEventListener('click', () => setDocsLanguage(tab.dataset.lang)));
document.querySelectorAll('code[data-hl]').forEach((node) => highlight(node, node.dataset.hl));

const TRY = {
  lyrics: { path: '/v1/lyrics', fields: [['title', 'Wildest Dreams'], ['artist', 'Taylor Swift'], ['album', ''], ['duration', ''], ['isrc', '']] },
  isrc: { path: '/v1/isrc/{isrc}', fields: [['isrc', 'JPR502303307']] },
  search: { path: '/v1/search', fields: [['q', 'blinding lights'], ['isrc', ''], ['limit', '5'], ['offset', '']] },
  track: { path: '/v1/track/{id}', fields: [['id', '2']] },
  lrclib: { path: '/api/get', fields: [['track_name', 'Blinding Lights'], ['artist_name', 'The Weeknd'], ['duration', '']] },
  'lrclib-id': { path: '/api/get/{id}', fields: [['id', '2']] },
  'lrclib-search': { path: '/api/search', fields: [['q', 'blinding lights']] },
  'lrclib-v2-search': { path: '/api/v2/search', fields: [['q', 'blinding lights']] },
  health: { path: '/health', fields: [] },
};

function tryUrl(spec, inputs) {
  let path = spec.path;
  const params = new URLSearchParams();
  inputs.forEach((input) => {
    const v = input.value.trim();
    if (path.includes(`{${input.name}}`)) path = path.replace(`{${input.name}}`, encodeURIComponent(v));
    else if (v) params.set(input.name, v);
  });
  const qs = params.toString();
  return `${API_BASE}${path}${qs ? `?${qs}` : ''}`;
}

function mountTry(box) {
  const spec = TRY[box.dataset.try];
  const head = el('div', 'try-head');
  head.append(el('span', 'try-title', 'Try it'));
  const send = el('button', 'try-send', 'Send request');
  send.type = 'button';
  head.append(send);
  const url = el('code', 'try-url');
  const form = el('form', 'try-fields');
  const inputs = spec.fields.map(([name, value]) => {
    const label = el('label', 'try-field');
    label.append(el('span', null, name));
    const input = el('input');
    Object.assign(input, { name, value, placeholder: 'optional', autocomplete: 'off', spellcheck: false });
    label.append(input);
    form.append(label);
    return input;
  });
  const out = el('div', 'try-out');
  out.hidden = true;
  const sync = () => { url.textContent = `GET ${tryUrl(spec, inputs).replace(API_BASE, '')}`; };
  sync();
  form.addEventListener('input', sync);
  let ctrl = null;
  const run = async () => {
    ctrl?.abort();
    ctrl = new AbortController();
    send.disabled = true;
    send.textContent = 'Sending…';
    const t0 = performance.now();
    try {
      const res = await fetch(tryUrl(spec, inputs), { signal: ctrl.signal, cache: 'no-store' });
      const text = await res.text();
      const ms = Math.round(performance.now() - t0);
      let pretty = text;
      try { pretty = JSON.stringify(JSON.parse(text), null, 2); } catch { }
      const meta = el('div', 'try-meta');
      meta.append(el('span', `status-pill s${String(res.status)[0]}xx`, String(res.status)), el('span', null, `${ms} ms`), el('span', null, `${(new Blob([text]).size / 1024).toFixed(1)} KB`));
      const pre = el('pre');
      pre.tabIndex = 0;
      const code = el('code', null, pretty);
      if (pretty.length < 300000) highlight(code, 'json');
      pre.append(code);
      out.replaceChildren(meta, pre);
      out.hidden = false;
    } catch (err) {
      if (isAbort(err)) return;
      out.replaceChildren(el('div', 'try-meta', `Request failed: ${err.message}`));
      out.hidden = false;
    } finally {
      send.disabled = false;
      send.textContent = 'Send request';
    }
  };
  send.addEventListener('click', run);
  form.addEventListener('submit', (e) => { e.preventDefault(); run(); });
  if (inputs.length) form.append(Object.assign(el('button'), { type: 'submit', hidden: true }));
  box.append(head, url, ...(inputs.length ? [form] : []), out);
}
document.querySelectorAll('[data-try]').forEach(mountTry);

const docsFilter = $('docs-filter');
docsFilter.addEventListener('input', () => {
  const q = docsFilter.value.trim().toLowerCase();
  document.querySelectorAll('#docs-sidebar-nav .nav-group').forEach((group) => {
    let visible = 0;
    group.querySelectorAll('li').forEach((li) => {
      li.hidden = !!q && !li.textContent.toLowerCase().includes(q);
      if (!li.hidden) visible += 1;
    });
    group.hidden = visible === 0;
  });
});

function setupScrollspy() {
  const links = document.querySelectorAll('#docs-toc-nav a, #docs-sidebar-nav a[data-doc-link]');
  const mark = (id) => links.forEach((a) => a.setAttribute('aria-current', a.getAttribute('href') === `#${id}` ? 'true' : 'false'));
  const obs = new IntersectionObserver((entries) => {
    const hit = entries.filter((e) => e.isIntersecting).sort((a, b) => a.boundingClientRect.top - b.boundingClientRect.top)[0];
    if (hit) mark(hit.target.id);
  }, { rootMargin: '-18% 0px -68% 0px' });
  document.querySelectorAll('#docs-main .doc-section[id]').forEach((s) => obs.observe(s));
}
const COVER_PREFIX = 'lw_cover2:';
const coverCache = new Map();
const coverQueue = [];
let coverActive = 0;

function pumpCovers() {
  while (coverActive < 4 && coverQueue.length) {
    const job = coverQueue.shift();
    coverActive += 1;
    job().finally(() => { coverActive -= 1; pumpCovers(); });
  }
}

const norm = (s) => (s || '').toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim();

async function itunesCover(title, artist) {
  const term = encodeURIComponent(`${title} ${artist}`);
  const res = await fetch(`https://itunes.apple.com/search?term=${term}&media=music&entity=song&limit=5`);
  if (!res.ok) return null;
  const items = (await res.json()).results || [];
  const want = norm(artist);
  const hit = items.find((x) => {
    const got = norm(x.artistName);
    return !want || got === want || got.includes(want) || want.includes(got);
  }) || items[0];
  return hit?.artworkUrl100?.replace('100x100bb', '600x600bb') || null;
}
const lookupCover = async (title, artist) => (await itunesCover(title, artist).catch(() => null)) || '';
function findCover(title, artist, urgent = false) {
  const key = `${title}|${artist}`.toLowerCase();
  if (!coverCache.has(key)) {
    const stored = localStorage.getItem(COVER_PREFIX + key);
    coverCache.set(key, stored != null ? Promise.resolve(stored || null) : new Promise((resolve) => {
      const job = async () => {
        const url = await lookupCover(title, artist);
        try { localStorage.setItem(COVER_PREFIX + key, url); } catch { }
        resolve(url || null);
      };
      if (urgent) coverQueue.unshift(job);
      else coverQueue.push(job);
      pumpCovers();
    }));
  }
  return coverCache.get(key);
}
const thumbSize = (url) => url.replace('600x600bb', '200x200bb');
function fillCover(slot, url) {
  if (!url) { slot.classList.add('cover-none'); return; }
  const img = Object.assign(new Image(), { alt: '', decoding: 'async', src: url });
  img.onload = () => { slot.replaceChildren(img); requestAnimationFrame(() => img.classList.add('loaded')); };
  img.onerror = () => slot.classList.add('cover-none');
}

const thumbObserver = new IntersectionObserver((entries) => {
  for (const entry of entries) {
    if (!entry.isIntersecting) continue;
    thumbObserver.unobserve(entry.target);
    const { title, artist } = entry.target.dataset;
    findCover(title, artist).then((url) => fillCover(entry.target, url && thumbSize(url)));
  }
}, { rootMargin: '160px' });
const placeholder = (text) => el('p', 'placeholder', text);
let searchSeq = 0;
let searchTimer = 0;
const searchCache = new Map();
const SEARCH_CACHE_MAX = 80;
let searchAbort = null;
async function fetchSearch(q, offset = 0) {
  const key = `${q.toLowerCase()}|${offset}|${state.limit}`;
  if (searchCache.has(key)) {
    const hit = searchCache.get(key);
    searchCache.delete(key);
    searchCache.set(key, hit);
    return hit;
  }
  searchAbort?.abort();
  const ctrl = new AbortController();
  searchAbort = ctrl;
  const params = new URLSearchParams({ q, limit: String(state.limit), offset: String(offset) });
  const res = await fetch(`${API_BASE}/v1/search?${params}`, { signal: ctrl.signal });
  const body = await res.json();
  if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
  const items = body.results || [];
  searchCache.set(key, items);
  if (searchCache.size > SEARCH_CACHE_MAX) searchCache.delete(searchCache.keys().next().value);
  return items;
}

const isAbort = (err) => err?.name === 'AbortError';

function showSkeletons() {
  const frag = document.createDocumentFragment();
  for (let i = 0; i < 8; i += 1) {
    const row = el('div', 'result skeleton');
    row.setAttribute('aria-hidden', 'true');
    row.append(el('span', 'thumb'), el('span', 'sk-lines'), el('span', 'sk-meta'));
    frag.append(row);
  }
  $('search-results').replaceChildren(frag);
}
function songUrl(item) {
  const p = new URLSearchParams({ title: item.title, artist: item.artist });
  if (item.album) p.set('album', item.album);
  if (item.durationMs) p.set('duration_ms', String(item.durationMs));
  if (item.isrc) p.set('isrc', item.isrc);
  return `/song?${p}`;
}

function observeThumb(thumb, item) {
  thumb.dataset.title = item.title;
  thumb.dataset.artist = item.artist;
  thumbObserver.observe(thumb);
  return thumb;
}

const syncTag = (item) => (item.syncType === 'word' ? el('span', 'sync sync-word', 'Word') : el('span', 'sync', 'Line'));

function resultCard(item, i) {
  const btn = el('a', 'result');
  btn.href = songUrl(item);
  btn.target = '_blank';
  btn.rel = 'noopener noreferrer';
  btn.style.setProperty('--i', String(Math.min(i, 12)));

  const main = el('span', 'result-main');
  main.append(el('span', 'result-title', item.title), el('span', 'result-sub', [item.artist, item.album, item.isrc].filter(Boolean).join(' \u00b7 ')));

  const side = el('span', 'result-side');
  side.append(syncTag(item), el('span', 'result-time', formatDuration(item.durationMs)));

  btn.append(observeThumb(el('span', 'thumb'), item), main, side);
  return btn;
}
function collapseHero(collapse) {
  const hero = $('home-hero');
  if (hero.classList.contains('collapsed') === collapse) return;
  const bar = document.querySelector('.search-wrap');
  const before = bar.getBoundingClientRect().top;
  hero.classList.toggle('collapsed', collapse);
  const delta = before - bar.getBoundingClientRect().top;
  if (delta) bar.animate([{ transform: `translateY(${delta}px)` }, { transform: 'none' }], { duration: 220, easing: 'cubic-bezier(0.16, 1, 0.3, 1)' });
}

async function runSearch() {
  const q = $('search-q').value.trim();
  if (!q) return;
  const seq = ++searchSeq;
  state.query = q;
  $('search-meta').textContent = '';
  collapseHero(true);
  const key = `${q.toLowerCase()}|${state.offset}|${state.limit}`;
  if (!searchCache.has(key)) {
    $('search-results').setAttribute('aria-busy', 'true');
    showSkeletons();
  }
  try {
    const items = await fetchSearch(q, state.offset);
    if (seq !== searchSeq) return;
    const list = $('search-results');
    list.replaceChildren(...(items.length ? items.map(resultCard) : [placeholder('No results. Try fewer words.')]));
    $('search-pager').hidden = state.offset === 0 && items.length < state.limit;
    $('btn-prev-page').disabled = state.offset === 0;
    $('btn-next-page').disabled = items.length < state.limit;
  } catch (err) {
    if (seq !== searchSeq) return;
    if (isAbort(err)) { $('search-results').replaceChildren(); return; }
    $('search-results').replaceChildren(placeholder('Search failed.'));
    $('search-meta').textContent = err.message;
  } finally {
    if (seq === searchSeq) $('search-results').removeAttribute('aria-busy');
  }
}

function resetSearch() {
  searchSeq += 1;
  state.offset = 0;
  $('search-meta').textContent = '';
  $('search-pager').hidden = true;
  $('search-results').replaceChildren();
  $('search-results').removeAttribute('aria-busy');
  closeSuggest();
  collapseHero(false);
}
const sug = { items: [], active: -1, seq: 0 };
const SUGGEST_MAX = 6;
function highlighted(text, q) {
  const words = q.toLowerCase().split(/\s+/).filter(Boolean).map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  const span = el('span', 'sug-title');
  if (!words.length) { span.textContent = text; return span; }
  const re = new RegExp(`(${words.join('|')})`, 'gi');
  let last = 0;
  for (const m of text.matchAll(re)) {
    if (m.index > last) span.append(text.slice(last, m.index));
    span.append(el('mark', '', m[0]));
    last = m.index + m[0].length;
  }
  span.append(text.slice(last));
  return span;
}

function openSuggest() {
  $('suggest').hidden = false;
  $('search-q').setAttribute('aria-expanded', 'true');
}

function closeSuggest() {
  sug.seq += 1;
  sug.active = -1;
  $('suggest').hidden = true;
  $('search-q').setAttribute('aria-expanded', 'false');
  $('search-q').removeAttribute('aria-activedescendant');
}

function suggestSkeleton() {
  $('suggest').replaceChildren(...Array.from({ length: 4 }, () => {
    const row = el('div', 'sug-row skeleton');
    row.setAttribute('aria-hidden', 'true');
    row.append(el('span', 'thumb'), el('span', 'sk-lines'));
    return row;
  }));
  openSuggest();
}

function renderSuggest(items, q) {
  sug.items = items.slice(0, SUGGEST_MAX);
  sug.active = -1;
  $('search-q').removeAttribute('aria-activedescendant');
  if (!sug.items.length) {
    $('suggest').replaceChildren(el('p', 'sug-empty', 'No matches yet. Press Enter to search.'));
    openSuggest();
    return;
  }
  const rows = sug.items.map((item, i) => {
    const a = el('a', 'sug-row');
    a.id = `sug-${i}`;
    a.href = songUrl(item);
    a.target = '_blank';
    a.rel = 'noopener noreferrer';
    a.setAttribute('role', 'option');
    a.setAttribute('aria-selected', 'false');
    a.style.setProperty('--i', String(i));
    const main = el('span', 'sug-main');
    main.append(highlighted(item.title, q), el('span', 'sug-artist', [item.artist, item.isrc].filter(Boolean).join(' \u00b7 ')));
    a.append(observeThumb(el('span', 'thumb'), item), main, syncTag(item));
    a.addEventListener('pointerenter', () => setActive(i));
    return a;
  });
  const hint = el('p', 'sug-hint');
  hint.append(el('kbd', '', '\u2191'), el('kbd', '', '\u2193'), ' to move ', el('kbd', '', '\u21b5'), ' to open ', el('kbd', '', 'esc'), ' to close');
  $('suggest').replaceChildren(...rows, hint);
  openSuggest();
}

function setActive(i) {
  sug.active = i;
  $('suggest').querySelectorAll('.sug-row[role="option"]').forEach((row, n) => row.setAttribute('aria-selected', String(n === i)));
  if (i >= 0) $('search-q').setAttribute('aria-activedescendant', `sug-${i}`);
  else $('search-q').removeAttribute('aria-activedescendant');
}

async function liveSuggest(q) {
  const seq = ++sug.seq;
  const key = `${q.toLowerCase()}|0|${state.limit}`;
  if (!searchCache.has(key)) suggestSkeleton();
  try {
    const items = await fetchSearch(q, 0);
    if (seq === sug.seq && document.activeElement === $('search-q')) renderSuggest(items, q);
  } catch (err) {
    if (seq === sug.seq && !isAbort(err)) closeSuggest();
  }
}

$('search-form').addEventListener('submit', (e) => {
  e.preventDefault();
  clearTimeout(searchTimer);
  closeSuggest();
  state.offset = 0;
  runSearch();
});

$('search-q').addEventListener('input', () => {
  clearTimeout(searchTimer);
  const q = $('search-q').value.trim();
  if (q.length < 2) {
    closeSuggest();
    if (!q) resetSearch();
    return;
  }
  const key = `${q.toLowerCase()}|0|${state.limit}`;
  if (searchCache.has(key)) liveSuggest(q);
  else searchTimer = setTimeout(() => liveSuggest(q), 140);
});

$('search-q').addEventListener('keydown', (e) => {
  const open = !$('suggest').hidden && sug.items.length > 0;
  if (e.key === 'ArrowDown' && open) {
    e.preventDefault();
    setActive((sug.active + 1) % sug.items.length);
  } else if (e.key === 'ArrowUp' && open) {
    e.preventDefault();
    setActive(sug.active <= 0 ? sug.items.length - 1 : sug.active - 1);
  } else if (e.key === 'Enter' && open && sug.active >= 0) {
    e.preventDefault();
    window.open(songUrl(sug.items[sug.active]), '_blank', 'noopener,noreferrer');
  } else if (e.key === 'Escape') {
    if (!$('suggest').hidden) { closeSuggest(); return; }
    $('search-q').value = '';
    resetSearch();
  }
});

$('suggest').addEventListener('pointerdown', (e) => e.preventDefault());
$('search-q').addEventListener('blur', closeSuggest);
$('search-q').addEventListener('focus', () => {
  const q = $('search-q').value.trim();
  if (q.length >= 2) liveSuggest(q);
});

$('btn-prev-page').addEventListener('click', () => {
  state.offset = Math.max(0, state.offset - state.limit);
  runSearch();
});

$('btn-next-page').addEventListener('click', () => {
  state.offset += state.limit;
  runSearch();
});
let loadSeq = 0;

async function loadTrack(query) {
  const seq = ++loadSeq;
  const params = new URLSearchParams();
  for (const [k, v] of Object.entries(query)) if (v != null && String(v).trim() !== '') params.set(k, String(v).trim());
  const stage = $('lyrics-stage');
  stage.setAttribute('aria-busy', 'true');
  stage.replaceChildren(...Array.from({ length: 14 }, (_, i) => {
    const bar = el('span', 'sk-bar');
    bar.style.width = `${38 + ((i * 37) % 45)}%`;
    return bar;
  }));
  try {
    const res = await fetch(`${API_BASE}/v1/lyrics?${params}`);
    const body = await res.json();
    if (seq !== loadSeq) return;
    if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
    state.track = body;
    state.format = body.syncType === 'word' ? 'word' : 'line';
    showTrackHead(body);
    renderLyrics();
    renderMeta(body, body.isrc ? { isrc: body.isrc } : {});
    const info = body.id ? fetch(`${API_BASE}/v1/track/${body.id}`).then((r) => (r.ok ? r.json() : null)).catch(() => null) : Promise.resolve(null);
    info.then((i) => { if (seq === loadSeq && i) renderMeta(body, { ...(body.isrc ? { isrc: body.isrc } : {}), ...(i.externalIds || {}) }); });
    showHeaderCover(body, seq, info);
  } catch (err) {
    if (seq !== loadSeq) return;
    $('view-title').textContent = query.title || 'Not found';
    $('view-artist').textContent = query.artist || '';
    $('track-meta').hidden = true;
    const msg = el('div', 'empty');
    msg.append(el('p', 'empty-title', 'Couldn’t load lyrics'), el('p', '', err.message));
    stage.replaceChildren(msg);
  } finally {
    if (seq === loadSeq) stage.removeAttribute('aria-busy');
  }
}

function showTrackHead(track) {
  document.title = `${track.title} · ${track.artist} · Lastwave Lyrics`;
  $('view-title').textContent = track.title;
  $('view-artist').textContent = [track.artist, track.album].filter(Boolean).join(' · ');
  $('cover-img').hidden = true;
  $('cover-img').classList.remove('loaded');
  $('cover-empty').hidden = false;
  $('cover-empty').classList.remove('cover-none');
  $('fmt-word').disabled = track.syncType !== 'word';
  syncFormatButtons();
}

function renderMeta(track, ids) {
  const rows = [
    ['Track ID', track.id],
    ['ISRC', ids.isrc],
    ['Video ID', ids.youtube, ids.youtube && `https://music.youtube.com/watch?v=${ids.youtube}`],
    ['Spotify ID', ids.spotify],
    ['Apple ID', ids.apple],
    ['Duration', track.durationMs ? formatDuration(track.durationMs) : ''],
    ['Timing', track.syncType],
    ['Album', track.album],
  ];
  const frag = document.createDocumentFragment();
  for (const [label, value, href] of rows) {
    const cell = el('div', 'meta-item');
    const dd = el('dd', value ? '' : 'meta-none');
    if (value && href) {
      const a = el('a', '', String(value));
      a.href = href;
      a.target = '_blank';
      a.rel = 'noopener';
      dd.append(a);
    } else {
      dd.textContent = value ? String(value) : '\u2014';
    }
    cell.append(el('dt', '', label), dd);
    frag.append(cell);
  }
  $('track-meta').replaceChildren(frag);
  $('track-meta').hidden = false;
}
async function showHeaderCover(track, seq, info) {
  const id = (await info)?.externalIds?.youtube;
  const url = id ? `https://i.ytimg.com/vi/${id}/hqdefault.jpg` : await findCover(track.title, track.artist, true);
  if (seq !== loadSeq) return;
  const img = $('cover-img');
  if (!url) { $('cover-empty').classList.add('cover-none'); return; }
  img.classList.toggle('cover-yt', !!id);
  img.onload = () => {
    if (seq !== loadSeq) return;
    img.hidden = false;
    $('cover-empty').hidden = true;
    requestAnimationFrame(() => img.classList.add('loaded'));
  };
  img.onerror = () => $('cover-empty').classList.add('cover-none');
  img.alt = `Cover of ${track.title}`;
  img.src = url;
}

function syncFormatButtons() {
  document.querySelectorAll('#track-head [data-format]').forEach((b) => b.setAttribute('aria-checked', String(b.dataset.format === state.format)));
}

function renderLyrics() {
  const track = state.track;
  const stage = $('lyrics-stage');
  const lines = track.lines || [];
  if (!lines.length) {
    const msg = el('div', 'empty');
    msg.append(el('p', 'empty-title', 'No lyrics'), el('p', '', 'This track may be instrumental.'));
    stage.replaceChildren(msg);
    return;
  }

  const timed = state.format !== 'plain';
  const frag = document.createDocumentFragment();
  for (const line of lines) {
    const row = el('p', 'line');
    if (line.isBg) row.classList.add('is-bg');
    if (timed) row.append(el('time', 'ts', formatClock(line.start)));

    const text = el('span', 'text');
    if (state.format === 'word' && line.words?.length) {
      text.classList.add('words');
      for (const w of line.words) {
        const [core, gap] = splitSpace(w.text);
        const word = el('span', gap ? 'w gap' : 'w');
        word.append(el('span', 'wt-text', core), el('time', 'wt', (w.start / 1000).toFixed(2)));
        text.append(word);
      }
    } else {
      text.textContent = line.text || '\u266a';
    }
    if (line.romanized) text.append(el('span', 'roman', line.romanized));
    row.append(text);
    frag.append(row);
  }
  stage.replaceChildren(frag);
  stage.classList.remove('fade-in');
  void stage.offsetWidth;
  stage.classList.add('fade-in');
}

document.querySelectorAll('#track-head [data-format]').forEach((btn) => {
  btn.addEventListener('click', () => {
    if (!state.track || btn.disabled) return;
    state.format = btn.dataset.format;
    syncFormatButtons();
    renderLyrics();
  });
});

function currentExport() {
  const t = state.track;
  const name = `${t.artist} - ${t.title}`.replace(/[\\/:*?"<>|]/g, '_');
  if (state.format === 'word') return { text: buildLrc(t, true), file: `${name}.ttml`, body: buildTtml(t), mime: 'application/ttml+xml' };
  if (state.format === 'line') return { text: buildLrc(t, false), file: `${name}.lrc`, body: buildLrc(t, false), mime: 'text/plain;charset=utf-8' };
  return { text: buildPlain(t), file: `${name}.txt`, body: buildPlain(t), mime: 'text/plain;charset=utf-8' };
}

$('btn-copy-lyrics').addEventListener('click', async () => {
  if (!state.track) return;
  const ok = await copyText(currentExport().text);
  toast(ok ? 'Lyrics copied' : 'Copy failed', ok);
});

$('btn-download').addEventListener('click', () => {
  if (!state.track) return;
  const { file, body, mime } = currentExport();
  download(file, body, mime);
});
const logs = {
  data: null,
  fetchedAt: 0,
  filter: 'all',
  timer: 0,
  tick: 0,
  seq: 0,
};

const statusClass = (s) => `s${Math.floor(s / 100)}xx`;

function renderMetrics() {
  const d = logs.data;
  $('m-total').textContent = d ? d.totalRequests.toLocaleString() : '–';
  $('m-failed').textContent = d ? d.failedRequests.toLocaleString() : '–';
  $('m-latency').textContent = d && d.avgLatencyMs != null ? `${d.avgLatencyMs < 10 ? d.avgLatencyMs.toFixed(1) : Math.round(d.avgLatencyMs)} ms` : '–';
  $('m-rate').textContent = d && d.totalRequests ? `${((d.successRequests / d.totalRequests) * 100).toFixed(1)}%` : '–';
  $('m-ok-sub').textContent = d ? `${d.successRequests.toLocaleString()} successful` : 'successful requests';
  renderUptime();
}

function renderUptime() {
  const d = logs.data;
  $('m-uptime').textContent = d ? formatUptime(d.uptimeSecs + Math.floor((Date.now() - logs.fetchedAt) / 1000)) : '–';
}

let seenLogs = new Set();

function renderLogRows() {
  const nextSeen = new Set();
  let fresh = 0;
  const body = $('log-body');
  const rows = (logs.data?.recent || []).filter((r) => (logs.filter === 'ok' ? r.status < 400 : logs.filter === 'err' ? r.status >= 400 : true));
  if (!rows.length) {
    body.replaceChildren(placeholder(logs.data ? 'No requests match.' : 'Loading…'));
    return;
  }
  const frag = document.createDocumentFragment();
  for (const r of rows) {
    const row = el('div', 'log-row');
    const key = `${r.ts}|${r.path}|${r.ms}`;
    if (!seenLogs.has(key)) { row.classList.add('fresh'); row.style.setProperty('--i', String(fresh++)); }
    nextSeen.add(key);
    row.setAttribute('role', 'row');
    row.append(
      el('time', 'cell-time', new Date(r.ts).toLocaleTimeString([], { hour12: false })),
      el('span', `method-badge method-${r.method === 'GET' ? 'get' : r.method === 'POST' ? 'post' : 'other'}`, r.method),
      el('span', 'cell-path', r.path),
      el('span', `status-pill ${statusClass(r.status)}`, String(r.status)),
      el('span', 'cell-latency num', `${r.ms} ms`),
      Object.assign(el('span', 'cell-ua', r.ua || '\u2014'), { title: r.ua || '' }),
    );
    frag.append(row);
  }
  body.replaceChildren(frag);
  seenLogs = nextSeen;
}

async function fetchLogs() {
  const seq = ++logs.seq;
  try {
    const res = await fetch(`${API_BASE}/v1/stats`, { cache: 'no-store' });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const data = await res.json();
    if (seq !== logs.seq) return;
    logs.data = data;
    logs.fetchedAt = Date.now();
    renderMetrics();
    renderLogRows();
  } catch (err) {
    if (seq !== logs.seq) return;
    if (!logs.data) $('log-body').replaceChildren(placeholder('Couldn’t load logs.'));
  }
}

function startLogs() {
  stopLogs();
  fetchLogs();
  $('live-dot').classList.toggle('on', $('auto-refresh').checked);
  logs.tick = setInterval(renderUptime, 1000);
  if ($('auto-refresh').checked) logs.timer = setInterval(() => { if (!document.hidden) fetchLogs(); }, 5000);
}

function stopLogs() {
  clearInterval(logs.timer);
  clearInterval(logs.tick);
  logs.timer = logs.tick = 0;
}

$('auto-refresh').addEventListener('change', () => { if (state.view === 'logs') startLogs(); });
$('btn-refresh-logs').addEventListener('click', (e) => {
  const btn = e.currentTarget;
  btn.classList.remove('spin');
  void btn.offsetWidth;
  btn.classList.add('spin');
  fetchLogs();
});

document.querySelectorAll('#view-logs [data-filter]').forEach((btn) => {
  btn.addEventListener('click', () => {
    logs.filter = btn.dataset.filter;
    document.querySelectorAll('#view-logs [data-filter]').forEach((b) => b.setAttribute('aria-checked', String(b === btn)));
    renderLogRows();
  });
});
const startView = viewFromPath(window.location.pathname);
if (startView === 'song') {
  const q = Object.fromEntries(new URLSearchParams(window.location.search));
  if (q.title || q.isrc) loadTrack(q);
  else location.replace('/');
}
setDocsLanguage(state.lang);
setupScrollspy();

document.addEventListener('pointermove', (e) => {
  const row = e.target.closest?.('.result');
  if (!row) return;
  const b = row.getBoundingClientRect();
  row.style.setProperty('--mx', `${e.clientX - b.left}px`);
  row.style.setProperty('--my', `${e.clientY - b.top}px`);
}, { passive: true });

const revealer = new IntersectionObserver((entries) => {
  for (const e of entries) if (e.isIntersecting) { e.target.classList.add('in'); revealer.unobserve(e.target); }
}, { rootMargin: '0px 0px -8% 0px' });
document.querySelectorAll('.doc-section, .about section, .about .lead').forEach((n) => { n.classList.add('reveal'); revealer.observe(n); });
setActiveView(window.location.hash.startsWith('#doc-') ? 'api' : viewFromPath(window.location.pathname), false);
document.fonts.ready.then(() => { moveInk(); requestAnimationFrame(() => $('nav-ink').classList.add('ready')); });

console.log('%cLastwave Lyrics','font:700 14px monospace','psst, curious? lyrics are free, compute is not 🥺 hello@clashprojects.in');
