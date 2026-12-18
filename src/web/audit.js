// Audit log (administrator): who connected where and what they did there.
// `/audit#machine=<id>` starts with one computer, `#session=<id>` with one connection.
const token = localStorage.getItem('farlink_token') || '';
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const PAGE = 500;
const MAX = 5000; // the server's AUDIT_MAX_LINES
let lines = [];
let more = false;
let limit = PAGE;
let session = '';
let names = {}; // computer id -> name now

async function get(path) {
  const r = await fetch(path, { headers: { Authorization: 'Bearer ' + token } });
  if (r.status === 401) { $('signin').classList.remove('hidden'); $('list').classList.add('hidden'); throw new Error('signed out'); }
  if (!r.ok) throw new Error((await r.json().catch(() => ({}))).error || r.statusText);
  return r;
}

function toast(text) {
  const t = document.createElement('div');
  t.className = 'toast'; t.textContent = text;
  document.body.appendChild(t); setTimeout(() => t.remove(), 2200);
}

function when(ts) {
  const d = new Date(ts);
  if (isNaN(d)) return ts;
  const today = new Date().toDateString() === d.toDateString();
  return d.toLocaleString(undefined, today
    ? { hour: '2-digit', minute: '2-digit', second: '2-digit' }
    : { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit' });
}

function size(n) {
  if (n == null) return '';
  if (n < 1024) return n + ' B';
  if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KB';
  if (n < 1024 * 1024 * 1024) return (n / 1024 / 1024).toFixed(1) + ' MB';
  return (n / 1024 / 1024 / 1024).toFixed(2) + ' GB';
}

function duration(s) {
  if (s == null) return '';
  if (s < 60) return s + ' s';
  if (s < 3600) return Math.floor(s / 60) + ' min ' + (s % 60) + ' s';
  return Math.floor(s / 3600) + ' h ' + Math.floor((s % 3600) / 60) + ' min';
}

const plural = (n, word, many) => n + ' ' + (n === 1 ? word : many || word + 's');
const code = (s) => `<code class="mono">${esc(s)}</code>`;
const failed = (e) => (e.error ? ` <span class="tag bad">failed</span> <span class="muted">${esc(e.error)}</span>` : '');

// [label, tag class, details html] for one line.
const roleWord = (r) => r === 'admin' ? 'administrator' : 'user';
const account = (e) => `${esc(e.account)} <span class="muted mono">${esc(e.login)}</span>`;

function describe(e) {
  switch (e.event) {
    case 'connect': return ['Connected', 'ctrl', e.mode === 'view' ? 'watching only' : 'control'];
    case 'connect_failed': return ['Could not connect', 'bad', esc(e.reason)];
    case 'disconnect': return ['Disconnected', '', [duration(e.secs) && 'after ' + duration(e.secs), esc(e.reason)].filter(Boolean).join(' · ')];
    case 'mode': return ['Mode', 'view', e.mode === 'view' ? 'now watching only' : 'now in control'];
    case 'path': return ['Path', '', e.path === 'direct' ? 'directly between viewer and computer (peer-to-peer)' : 'back through the server'];
    case 'command': return ['Command', 'view', `${code(e.command)} <span class="muted">in ${esc(e.cwd)} · ${esc(e.shell)}</span>`];
    case 'command_done': {
      const how = e.code == null ? '<span class="tag bad">stopped</span>' : (e.code === 0 ? 'exit code 0' : `<span class="tag bad">exit code ${esc(e.code)}</span>`);
      return ['Command ended', '', `${how} · ${duration(e.secs)}${e.error ? ' <span class="muted">' + esc(e.error) + '</span>' : ''}`];
    }
    case 'upload': return ['Upload', 'view', `${code(e.path)} ${size(e.size)}${failed(e)}`];
    case 'download': return ['Download', 'view', `${code(e.path)} ${size(e.size)}${failed(e)}`];
    case 'mkdir': return ['New folder', 'view', code(e.path) + failed(e)];
    case 'clipboard_in': return ['Paste', '', `${plural(e.chars, 'character')} put on the computer's clipboard`];
    case 'clipboard_out': return ['Copy', '', `${plural(e.chars, 'character')} copied from the computer`];
    case 'ctrl_alt_del': return ['Ctrl+Alt+Del', 'view', ''];
    case 'input': return ['Mouse & keyboard', '', [e.keys && plural(e.keys, 'key press', 'key presses'), e.clicks && plural(e.clicks, 'click'),
      e.chars && plural(e.chars, 'typed character'), e.scrolls && plural(e.scrolls, 'wheel step')].filter(Boolean).join(', ')];
    case 'stream': return ['Picture', '', [
      `${e.secs} s`, `${e.pictures} pictures`, `${e.kb} KB`, `${e.direct_pct}% direct${e.direct_pct ? (e.lan ? ' (LAN)' : ' (internet)') : ''}`,
      e.relay_why && `relay: ${esc(e.relay_why)}`,
      `video ${e.video_kb} KB · JPEG ${e.jpeg_kb} KB · PNG ${e.png_kb} KB`,
      e.rtt_ms != null && `round trip ${e.rtt_ms} ms (worst ${e.rtt_p95_ms} ms)`,
      e.capture_ms != null && `read ${e.capture_ms} ms + compress ${e.encode_ms} ms per picture`,
      e.pace_fps != null && `pace ${e.pace_fps}/s`, esc(e.settings || '')].filter(Boolean).join(', ')];
    case 'sign_in': return ['Signed in', 'ctrl', ''];
    case 'sign_in_failed': return ['Wrong password', 'bad', `as ${esc(e.name)}`];
    case 'screenshot': return ['Screenshot', '', 'screen ' + ((e.screen ?? 0) + 1)];
    case 'wake': return ['Wake up', '', e.via && e.via.length ? 'sent by ' + esc(e.via.join(', ')) : ''];
    case 'restart': return ['Restart', 'bad', e.error ? 'not done: ' + esc(e.error) : ''];
    case 'shutdown': return ['Shut down', 'bad', e.error ? 'not done: ' + esc(e.error) : ''];
    case 'ups_test': return ['UPS self-test', '', e.error ? 'not started: ' + esc(e.error) : 'started'];
    case 'update': return ['Update', '', 'to ' + esc(e.version)];
    case 'update_all': return ['Update all', '', plural(e.computers || 0, 'computer') + ' told to update'];
    case 'rename': return ['Renamed', '', `now ${esc(e.to)}`];
    case 'notes': return ['Notes changed', '', plural(e.chars, 'character')];
    case 'tags': return ['Tags', '', (e.tags || []).length ? esc(e.tags.join(', ')) : 'none'];
    case 'link_created': return ['Temporary link', '', [e.label ? '“' + esc(e.label) + '”' : '', e.view_only ? 'watching only' : 'control', duration((e.minutes || 0) * 60)].filter(Boolean).join(' · ')];
    case 'link_withdrawn': return ['Link withdrawn', '', e.label ? '“' + esc(e.label) + '”' : ''];
    case 'end_session': return ['Ended a connection', 'bad', ''];
    case 'remove_computer': return ['Removed computer', 'bad', ''];
    case 'uninstall': return ['Uninstalled Farlink host', 'bad', e.error ? 'not done: ' + esc(e.error) : 'host removed, computer removed from the list'];
    case 'locate': return ['Locate', '', e.on ? 'switched on' : 'switched off'];
    case 'announce': return ['Message for everyone', 'view', `“${esc(e.title)}” · OK after ${plural(e.read_secs ?? 0, 'second')}`];
    case 'announce_off': return ['Message taken away', '', `“${esc(e.title)}” · confirmed by ${plural(e.confirmed ?? 0, 'person', 'people')}`];
    case 'announce_confirmed': return ['Message read', '', `${esc(e.person)} pressed OK on “${esc(e.title)}”`];
    case 'account_add': return ['Added user', 'ctrl', `${account(e)} as ${roleWord(e.account_role)}`];
    case 'account_remove': return ['Removed user', 'bad', account(e)];
    case 'account_role': return ['Changed role', 'view', `${account(e)} is now ${roleWord(e.account_role)}`];
    case 'account_password': return ['Changed password', 'view', `of ${account(e)}`];
    case 'admin_password': return ['Changed password', 'view', 'of the built-in admin'];
    case 'admin_off': return [e.on ? 'Built-in admin on' : 'Built-in admin off', e.on ? 'view' : 'bad', e.on ? 'with a new password' : 'nobody can sign in as admin'];
    case 'account_computers': return ['Gave computers', '', `${account(e)}: ${e.computers ? esc(e.computers) : 'none'}`];
    case 'access_asked': return ['Asked for access', 'view', 'to their computers'];
    case 'access_given': return ['Gave access', 'ctrl', `${account(e)} for ${plural(e.hours || 0, 'hour')}${e.until ? ', until ' + esc(new Date(e.until * 1000).toLocaleString()) : ''}`];
    case 'access_taken': return [e.declined ? 'Turned access down' : 'Took access away', 'bad', account(e)];
    case 'computer_users': return ['Who may use it', '', e.users ? esc(e.users) : 'administrators only'];
    default: {
      const known = ['ts', 'event', 'machine', 'computer', 'session', 'role', 'user', 'client', 'ip'];
      const rest = Object.fromEntries(Object.entries(e).filter(([k]) => !known.includes(k)));
      return [e.event, '', Object.keys(rest).length ? code(JSON.stringify(rest)) : ''];
    }
  }
}

function who(e) {
  const ip = e.ip;
  const client = e.client === 'mcp' ? '<span class="tag ai" title="An AI assistant through farlink mcp">AI</span>'
    : e.client ? `<span class="tag">${esc(e.client)}</span>` : '';
  let name = '';
  if (e.role === 'link') name = 'Link' + (e.user ? ': ' + esc(e.user) : '');
  else if (e.role === 'admin') name = e.user === 'admin' || !e.user ? 'Administrator' : esc(e.user);
  else if (e.user) name = esc(e.user);
  return `${name} ${client}${ip ? ` <span class="muted mono" title="Address">${esc(ip)}</span>` : ''}`;
}

function computer(e) {
  if (!e.machine) return '<span class="muted">—</span>';
  const now = names[e.machine];
  const shown = e.computer || now || e.machine;
  const renamed = now && e.computer && now !== e.computer ? ` <span class="muted" title="Its name now">(${esc(now)})</span>` : '';
  const removed = !now ? ' <span class="muted">(removed)</span>' : '';
  return `<a href="#" onclick="pickMachine('${esc(e.machine)}');return false" title="Only this computer">${esc(shown)}</a>${renamed}${removed}`;
}

function render() {
  const showInput = $('finput').checked;
  const rows = lines.filter((e) => showInput || e.event !== 'input').reverse();
  $('acount').textContent = rows.length === lines.length ? String(lines.length) : rows.length + ' of ' + lines.length;
  $('fsession').innerHTML = session
    ? `Only connection <code class="mono">${esc(session)}</code> <a href="#" onclick="pickSession('');return false">show all</a>` : '';
  $('fsession').classList.toggle('hidden', !session);
  $('lines').innerHTML = rows.length ? rows.map((e) => {
    const [label, cls, details] = describe(e);
    const sess = e.session && !session
      ? ` <a href="#" class="muted" title="Everything in this connection" onclick="pickSession('${esc(e.session)}');return false">connection</a>` : '';
    return `<tr class="${cls === 'bad' ? 'auditbad' : ''}">
      <td class="nowrap" title="${esc(e.ts)} (UTC)">${esc(when(e.ts))}</td>
      <td>${computer(e)}</td>
      <td>${who(e)}</td>
      <td><span class="tag ${cls}">${esc(label)}</span> ${details}${sess}</td></tr>`;
  }).join('')
    : `<tr><td colspan="4" class="muted">${filtering() ? 'Nothing matches.' : 'Nothing recorded yet.'}</td></tr>`;
  $('more').classList.toggle('hidden', !more || limit >= MAX);
}

function filtering() {
  return $('fmachine').value || $('ffrom').value || $('fto').value || $('fsearch').value.trim() || session;
}

function query() {
  const p = new URLSearchParams({ limit: String(limit) });
  if ($('fmachine').value) p.set('machine', $('fmachine').value);
  if ($('ffrom').value) p.set('from', $('ffrom').value);
  if ($('fto').value) p.set('to', $('fto').value);
  const q = session || $('fsearch').value.trim();
  if (q) p.set('q', q);
  return p.toString();
}

let loading = 0;
async function load() {
  const mine = ++loading;
  try {
    const r = await get('/api/audit?' + query());
    const a = await r.json();
    if (mine !== loading) return; // a newer search went out meanwhile
    lines = (a.lines || []).map((l) => { try { return JSON.parse(l); } catch { return { event: '?', ts: '', raw: l }; } });
    more = !!a.more;
    $('list').classList.remove('hidden');
    render();
  } catch (e) { if (e.message !== 'signed out') toast(e.message); }
}

function loadMore() { limit = Math.min(MAX, limit + PAGE * 2); load(); }

// Filters are kept in the address (#machine=…&session=…) so a link shows the same.
function saveHash() {
  const p = new URLSearchParams();
  if ($('fmachine').value) p.set('machine', $('fmachine').value);
  if (session) p.set('session', session);
  const h = p.toString();
  history.replaceState(null, '', h ? '#' + h : location.pathname);
}

function changed() { limit = PAGE; saveHash(); load(); }
let soon = null;
function changedSoon() { clearTimeout(soon); soon = setTimeout(changed, 300); }

function ensureOption(id) {
  const sel = $('fmachine');
  if (id && ![...sel.options].some((o) => o.value === id)) {
    const o = document.createElement('option');
    o.value = id; o.textContent = 'Removed computer (' + id + ')';
    sel.append(o);
  }
}

function pickMachine(id) { ensureOption(id); $('fmachine').value = id; changed(); }
function pickSession(id) { session = id; changed(); window.scrollTo({ top: 0, behavior: 'smooth' }); }
function clearFilters() {
  $('fmachine').value = ''; $('ffrom').value = ''; $('fto').value = ''; $('fsearch').value = ''; session = '';
  changed();
}

function saveInputChoice() { localStorage.setItem('farlink_audit_input', $('finput').checked ? '1' : '0'); }

async function loadComputers() {
  try {
    const ov = await (await get('/api/overview')).json();
    const ms = (ov.machines || []).slice().sort((a, b) => String(a.name).localeCompare(String(b.name)));
    names = Object.fromEntries(ms.map((m) => [m.id, m.name]));
    const sel = $('fmachine');
    const keep = sel.value;
    sel.innerHTML = '<option value="">All computers</option>' + ms.map((m) => `<option value="${esc(m.id)}">${esc(m.name)}</option>`).join('');
    ensureOption(keep);
    sel.value = keep;
  } catch (e) { if (e.message !== 'signed out') toast(e.message); }
}

// ---- files

async function toggleFiles() {
  const card = $('files');
  if (!card.classList.contains('hidden')) { card.classList.add('hidden'); return; }
  try {
    const files = ((await (await get('/api/audit/files')).json()).files || []).slice().reverse();
    const total = files.reduce((n, f) => n + f.size, 0);
    $('fcount').textContent = files.length ? `${files.length} · ${size(total)}` : '';
    $('filelist').innerHTML = files.length ? files.map((f) => `<tr>
        <td>${esc(f.day)}</td><td class="mono">${esc(f.name)}</td><td>${size(f.size)}</td>
        <td><button class="small" onclick="saveFile('${esc(f.name)}')">Download</button></td></tr>`).join('')
      : '<tr><td colspan="4" class="muted">No files yet.</td></tr>';
    card.classList.remove('hidden');
    card.scrollIntoView({ behavior: 'smooth' });
  } catch (e) { if (e.message !== 'signed out') toast(e.message); }
}

async function saveFile(name) {
  try {
    const r = await get('/api/audit/files/' + encodeURIComponent(name));
    const url = URL.createObjectURL(await r.blob());
    const a = document.createElement('a');
    a.href = url; a.download = name;
    document.body.append(a); a.click(); a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 10000);
  } catch (e) { toast(e.message); }
}

// ---- start

function fromHash() {
  const p = new URLSearchParams(location.hash.slice(1));
  session = p.get('session') || '';
  const m = p.get('machine') || '';
  ensureOption(m);
  $('fmachine').value = m;
}

$('finput').checked = localStorage.getItem('farlink_audit_input') !== '0';
window.addEventListener('hashchange', () => { fromHash(); limit = PAGE; load(); });
if (token) {
  fromHash();
  loadComputers().then(() => { fromHash(); render(); });
  load();
} else $('signin').classList.remove('hidden');
// New lines while looking at the latest ones (not while reading older pages or a past day).
setInterval(() => {
  if (token && !document.hidden && !$('list').classList.contains('hidden') && limit === PAGE && !$('fto').value) load();
}, 15000);
