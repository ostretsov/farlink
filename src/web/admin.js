// Farlink web page: the administrator sees everything; a person sees only
// their own computers.
let token = localStorage.getItem('farlink_token') || '';
let data = null;
let grantMachine = null;
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
// Hover text of the "Wake up" buttons.
const WAKE_HINT = 'Sends a Wake-on-LAN signal through another Farlink computer that is on in the same network. '
  + 'Works when Wake-on-LAN is switched on in the BIOS and the network card settings, over a cable (rarely over Wi-Fi)';

// Tag colours: the same list as `TAG_COLORS` in grants.rs (keep them in step).
const TAG_COLORS = { grey: '#8b8d98', red: '#e5484d', orange: '#f76b15', amber: '#ffc53d', green: '#30a46c', teal: '#12a594',
  blue: '#0090ff', indigo: '#3e63dd', purple: '#8e4ec6', pink: '#d6409f' };
// Tags picked above the list (this page only): id → 'with' (click: only computers
// with it) or 'without' (right-click: computers with it are hidden).
const tagFilter = new Map();
// The chips before the tags (administrators): computers someone is connected
// to, computers that need a look (the app's `has_warning`: host out of date or
// its update failed, a disk or UPS to watch or replace) and computers with a
// UPS (shown while any has one). Picked like tags: key → 'with' / 'without'.
const stateFilter = new Map();
const STATES = [
  { key: 'inuse', label: 'In use', color: '#30a46c', test: (m) => m.sessions > 0,
    with: 'someone is connected to (controls or watches, MCP included)', without: 'nobody is connected to' },
  { key: 'warn', label: 'Warnings', color: '#f2b84b', test: (m) => hasWarning(m),
    with: 'that need a look: Farlink host out of date or its update failed, a disk or UPS battery to watch or replace', without: 'with nothing to look at' },
  { key: 'ups', label: 'UPS', color: '#8b8d98', test: (m) => hasUps(m), onlyIfAny: true,
    with: 'with a UPS', without: 'without a UPS' },
];
function matchesStates(m) {
  return STATES.every((st) => !stateFilter.has(st.key) || st.test(m) === (stateFilter.get(st.key) === 'with'));
}
function hasWarning(m) {
  const disk = m.disk_health && (m.disk_health.level === 'watch' || m.disk_health.level === 'replace');
  return !m.up_to_date || !!m.update_error || !!disk || upsNeedsLook(m);
}
function hasUps(m) { return !!(m.ups && m.ups.units.length); }
function upsNeedsLook(m) { return hasUps(m) && m.ups.units.some((u) => UPS_ORDER.indexOf(upsShown(u)) >= 2); }
// A click on a chip: with → without → off; right-click: without, or off again.
function nextPick(pick) { return pick === 'with' ? 'without' : pick === 'without' ? null : 'with'; }
function clickChip(filter, id) {
  const next = nextPick(filter.get(id));
  if (next) filter.set(id, next); else filter.delete(id);
  render();
}
function rightClickChip(filter, id) { pickTag(filter, id, 'without'); render(); return false; }
// One filter chip: ✓ = only computers with it, ⊘ = computers with it hidden.
function chipHtml(filter, id, name, color, n, what, whatNot) {
  const pick = filter.get(id);
  const fname = filter === stateFilter ? 'stateFilter' : 'tagFilter';
  const state = pick === 'with' ? `showing only computers ${what}` : pick === 'without' ? `hiding computers ${what}` : 'not used as a filter';
  const next = pick === 'with' ? 'click: hide them instead' : pick === 'without' ? 'click: stop' : `click: only computers ${what}`;
  const mark = pick === 'with' ? '<span class="tagmark" aria-hidden="true">✓</span>'
    : pick === 'without' ? '<span class="tagmark" aria-hidden="true">⊘</span>' : '';
  return `<button class="pctag ${pick === 'with' ? 'on' : pick === 'without' ? 'off' : ''}" style="--c:${color}"
    onclick="clickChip(${fname}, '${id}')" oncontextmenu="return rightClickChip(${fname}, '${id}')"
    aria-pressed="${pick ? 'true' : 'false'}" aria-label="${esc(name)}, ${n}: ${esc(state)}"
    title="${n} computer${n === 1 ? '' : 's'} · ${esc(state)} · ${esc(next)} · right-click: ${esc(whatNot)}">${mark}${esc(name)} <span class="n">${n}</span></button>`;
}
// Who is connected to a computer right now (administrators get the list).
function sessionsOn(m) { return (data.sessions || []).filter((s) => s.machine_id === m.id); }
// "Anna controls it through MCP (AI assistant) · 12 min ago".
function sessionLine(s) {
  return `${s.who || 'Someone'} ${s.view_only ? 'watches' : 'controls'} it${s.mcp ? ' through MCP (AI assistant)' : ''} · connected ${ago(data.now - s.started)}`;
}
// The tag beside a computer's name while someone is connected (same line, so
// the row keeps its height): "controlled" or "watched", "MCP · " for an AI
// assistant; pointing at it says who.
function inUseTag(m) {
  if (!m.sessions) return '';
  const ss = sessionsOn(m);
  if (!ss.length) return '<span class="tag ctrl">in use</span>';
  const what = ss.some((s) => !s.view_only) ? 'controlled' : 'watched';
  const mcp = ss.some((s) => s.mcp);
  return `<span class="tag ${mcp ? 'ai' : 'ctrl'}" title="${esc(ss.map(sessionLine).join('\n'))}">${mcp ? 'MCP · ' : ''}${what}</span>`;
}
// Whether a computer has every tag picked 'with' and none picked 'without'.
function matchesTags(m, filter) {
  return [...filter].every(([id, pick]) => (m.tags || []).includes(id) === (pick === 'with'));
}
// A click on a tag in the filter: the same pick again takes it off, the other one switches it.
function pickTag(filter, id, pick) {
  if (filter.get(id) === pick) filter.delete(id); else filter.set(id, pick);
}
// Which part of the page is open: Computers (/), Users or Version. People
// (not administrators) only ever see their computers.
const PAGES = { '/': 'Farlink', '/users': 'Users · Farlink', '/version': 'Version · Farlink' };
const PAGE = PAGES[location.pathname] ? location.pathname : '/';
let sortActivity = localStorage.getItem('farlink_sort_activity') === '1';

// Mouse and keyboard use of the last 5 minutes (src/activity.rs: same numbers and colours).
const MOUSE_WEIGHT = 5, FULL_SCORE = 1000;
function activityScore(a) { return a.keys + MOUSE_WEIGHT * Math.max(0, a.mouse); }
function activityColor(a) {
  const s = activityScore(a);
  return levelColor(s <= 0 ? 0 : Math.min(1, Math.log(1 + s) / Math.log(1 + FULL_SCORE)));
}
// Black (0) to red (1), red = hot: src/activity.rs activity_rgb.
function levelColor(l) {
  const lerp = (x, y) => Math.round(x + (y - x) * l);
  return `rgb(${lerp(14, 240)}, ${lerp(14, 40)}, ${lerp(16, 36)})`;
}
function activityText(a) {
  if (activityScore(a) <= 0) return 'No mouse or keyboard use in the last 5 min';
  return `Mouse moved ${a.mouse.toFixed(1)} screens · ${a.keys} key${a.keys === 1 ? '' : 's'} in the last 5 min`;
}
function activityIcon(m) {
  if (!m.online || !m.activity) return '';
  const text = activityText(m.activity);
  return `<button class="act" style="background:${activityColor(m.activity)}" title="${text} · click for when it is used"
    aria-label="${esc(text)}. When it is used" onclick="openHistory('${m.id}')"></button>`;
}
function setSortActivity(on) {
  sortActivity = on;
  localStorage.setItem('farlink_sort_activity', on ? '1' : '0');
  render();
}
// Busiest first, then the other online computers, then the rest (each kept in the relay's order).
function byActivity(ms) {
  const score = (m) => (m.online ? (m.activity ? activityScore(m.activity) : -0.5) : -1);
  return ms.map((m, i) => [m, i]).sort((x, y) => score(y[0]) - score(x[0]) || x[1] - y[1]).map((x) => x[0]);
}

async function api(method, path, body) {
  const r = await fetch(path, {
    method,
    headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ' + token },
    body: body ? JSON.stringify(body) : undefined,
  });
  if (r.status === 401) { showLogin(); throw new Error('signed out'); }
  const j = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(j.error || r.statusText);
  return j;
}

// A short message at the bottom. Errors stay longer, look different and are
// read out by screen readers at once; a click closes it.
function toast(text, kind) {
  let box = $('toasts');
  if (!box) {
    box = document.createElement('div');
    box.id = 'toasts'; box.className = 'toasts';
    document.body.appendChild(box);
  }
  const t = document.createElement('div');
  const error = kind === 'error';
  t.className = 'toast' + (error ? ' error' : '');
  t.setAttribute('role', error ? 'alert' : 'status');
  t.textContent = text;
  t.title = 'Click to close';
  t.onclick = () => t.remove();
  box.appendChild(t);
  setTimeout(() => t.remove(), Math.max(error ? 6000 : 3000, 60 * String(text).length));
}
function copyText(s) {
  if (!navigator.clipboard) { toast('Copying needs HTTPS here: select the text and press Ctrl+C', 'error'); return; }
  navigator.clipboard.writeText(s).then(() => toast('Copied'), () => toast('Could not copy: select the text and press Ctrl+C', 'error'));
}

function showLogin() {
  $('login').classList.remove('hidden'); $('dash').classList.add('hidden'); $('logout').classList.add('hidden');
  $('nav').classList.add('hidden');
  $('me').textContent = '';
}
async function login(e) {
  e.preventDefault();
  try {
    const body = JSON.stringify({ username: $('user').value, password: $('pw').value });
    const r = await fetch('/api/login', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body });
    const j = await r.json();
    if (!r.ok) { $('loginErr').textContent = j.error || 'Could not sign in'; return; }
    token = j.token; localStorage.setItem('farlink_token', token);
    $('pw').value = '';
    $('login').classList.add('hidden'); refresh();
  } catch (err) { $('loginErr').textContent = "Can't reach the Farlink relay. Check the address and your connection, then try again."; }
}
async function logout() {
  await api('POST', '/api/logout').catch(() => {});
  token = ''; localStorage.removeItem('farlink_token'); showLogin();
}

function ago(secs) {
  if (secs < 60) return 'just now';
  if (secs < 3600) return Math.floor(secs / 60) + ' min ago';
  if (secs < 86400) return Math.floor(secs / 3600) + ' h ago';
  return Math.floor(secs / 86400) + ' d ago';
}
function left(secs) {
  if (secs <= 0) return 'ended';
  if (secs < 3600) return 'in ' + Math.ceil(secs / 60) + ' min';
  if (secs < 86400) return 'in ' + Math.round(secs / 3600) + ' h';
  return 'in ' + Math.round(secs / 86400) + ' d';
}

// Who besides administrators may use a computer ("Who may use it…" in the
// row menu changes it).
function usersCell(m) {
  const names = (m.user_names || []).map(esc).join(', ');
  return names || '<span class="muted" title="Only administrators can use it · change it with “Who may use it…” in its ⋯ menu">—</span>';
}

// A user's view: their computers, online or not, and how to reach them. No
// technical details (users are not technical people).
function renderSimple(ms) {
  setHTML($('mhead'), '');
  $('mtable').classList.add('simple');
  setRows($('machines'), ms.map((m) => {
    const state = m.online ? (m.sessions ? 'In use right now' : 'Ready')
      : m.waking ? 'Waking up…' : m.asleep ? 'Asleep' : 'Switched off';
    const help = !m.online && !m.can_wake && !m.waking ? ' · ask your administrator to switch it on' : '';
    return [m.id, `<tr id="pc-${m.id}" data-key="${m.id}"><td>${dotHtml(m)}<b>${esc(m.name)}</b>
      <div class="muted">${state}${help}</div></td>
      <td><div class="actions">
        ${!m.online && m.can_wake ? `<button class="small primary" onclick="wake('${m.id}')" title="Switch it on from here">${m.waking ? 'Wake again' : 'Wake up'}</button>` : ''}
        ${m.online ? `<a class="btn small primary" href="/view/${m.id}" target="_blank" title="See its screen and use its mouse and keyboard">Control</a>
        <a class="btn small" href="/view/${m.id}?view_only=1" target="_blank" title="See its screen without touching anything">Only watch</a>` : ''}</div></td></tr>`];
  }), `<tr><td colspan="2" class="muted">${data.machines.length ? 'No computer matches the search.' : 'No computers for you yet. Ask your administrator.'}</td></tr>`);
}
// A user not let in by an administrator right now: no computers, and a way
// to ask (`grants::ACCESS_HOURS`: 1, 3, 6 or 12 hours at a time).
const ACCESS_HOURS = [1, 3, 6, 12];
const ACCESS_DEFAULT = 12;
const needsAccess = () => data.role === 'user' && data.now >= (data.access_until || 0);
const clock = (t) => new Date(t * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
function renderNoAccess() {
  setHTML($('mhead'), '');
  $('mtable').classList.add('simple');
  const asked = data.access_asked || 0;
  setHTML($('machines'), `<tr><td colspan="2"><div id="noAccess"><b>No access right now</b>
    <p class="muted">Your computers are listed only while an administrator lets you use them, for up to ${ACCESS_DEFAULT} hours at a time.
    Ask any administrator for access for the next hours.</p>
    ${asked ? `<p id="askedAt">You asked at ${clock(asked)}. Your computers appear here as soon as an administrator lets you in.</p>`
    : '<button class="primary" id="askBtn" onclick="askAccess()">Ask for access</button>'}</div></td></tr>`);
}
async function askAccess() {
  try { await api('POST', '/api/access/ask'); toast('Asked. Your computers appear as soon as an administrator lets you in'); } catch (e) { toast(e.message, 'error'); }
  refresh();
}
// A user's access in words (administrators' pages).
function accessText(u) {
  if (data.now < u.access_until) return `<span class="tag ctrl" title="Until ${new Date(u.access_until * 1000).toLocaleString()}">until ${clock(u.access_until)}</span> <span class="muted">ends ${left(u.access_until - data.now)}</span>`;
  if (u.access_asked) return `<span class="tag view">asking since ${clock(u.access_asked)}</span>`;
  return '<span class="muted">no access</span>';
}
function hourButtons(u) {
  return ACCESS_HOURS.map((h) => `<button class="small${h === ACCESS_DEFAULT ? ' primary' : ''}" onclick="setAccess('${u.id}', ${h})"
    title="Until ${clock(data.now + h * 3600)}">${h} h</button>`).join(' ');
}
async function setAccess(id, hours) {
  const u = data.users.find((x) => x.id === id);
  if (!hours && data.now < u.access_until && !confirm('Take access away from ' + u.name + '? Their open connections end now.')) return;
  try {
    const r = await api('POST', '/api/users/' + id + '/access', { hours });
    toast(hours ? u.name + ' can use their computers until ' + clock(r.access_until) : u.name + ' has no access now');
  } catch (e) { toast(e.message, 'error'); }
  refresh();
}
function renderAsking() {
  const asking = (data.users || []).filter((u) => u.role === 'user' && u.access_asked && data.now >= u.access_until)
    .sort((a, b) => a.access_asked - b.access_asked);
  $('askCard').classList.toggle('hidden', !asking.length);
  setHTML($('asking'), asking.map((u) => `<tr data-key="${u.id}"><td><b>${esc(u.name)}</b> <span class="muted mono">${esc(u.login)}</span></td>
    <td class="muted">asked ${ago(data.now - u.access_asked)}</td>
    <td style="text-align:right;white-space:nowrap">Let in for ${hourButtons(u)}
    <button class="small danger" onclick="setAccess('${u.id}', 0)" title="They keep having no access; they can ask again">Turn down</button></td></tr>`).join(''));
}

function dotHtml(m) {
  return `<span class="dot ${m.online ? 'on' : ''}" role="img" aria-label="${m.online ? 'online' : 'offline'}" title="${m.online ? 'Online' : 'Offline'}"></span>`;
}

// New HTML in a part of the page without losing what the person is doing
// there: unchanged parts are left alone (hover and focus stay), and focus
// comes back to the same control of a changed part. The list is refreshed
// every 5 seconds, which used to throw keyboard focus back to the top.
const FOCUSABLE = 'button, a[href], input, select, textarea, [tabindex]';
function focusSpot(root) {
  const el = document.activeElement;
  if (!el || el === document.body || !root.contains(el)) return null;
  const holder = el.closest('[data-key]');
  const scope = holder && root.contains(holder) ? holder : root;
  return { key: scope === root ? null : scope.dataset.key, i: [...scope.querySelectorAll(FOCUSABLE)].indexOf(el) };
}
function restoreFocus(root, spot) {
  if (!spot) return;
  const scope = spot.key == null ? root : root.querySelector(`[data-key="${CSS.escape(spot.key)}"]`);
  const all = scope ? [...scope.querySelectorAll(FOCUSABLE)] : [];
  const el = all[spot.i] || all[0];
  if (el) el.focus({ preventScroll: true });
}
function setHTML(el, html) {
  if (el._html === html) return;
  const spot = focusSpot(el);
  el.innerHTML = html; el._html = html; el._keys = null;
  restoreFocus(el, spot);
}
// Table rows as [key, html]: when the same rows are shown, only changed ones are replaced.
function setRows(tbody, rows, empty) {
  if (!rows.length) { setHTML(tbody, empty); return; }
  const keys = rows.map((r) => r[0]).join('\n');
  const old = [...tbody.children];
  if (tbody._keys === keys && old.length === rows.length) {
    rows.forEach(([key, html], i) => {
      if (old[i]._html === html) return;
      const spot = focusSpot(old[i]);
      const t = document.createElement('tbody');
      t.innerHTML = html;
      const row = t.firstElementChild;
      row._html = html;
      old[i].replaceWith(row);
      restoreFocus(tbody, spot && { key, i: spot.i });
    });
    return;
  }
  const spot = focusSpot(tbody);
  tbody.innerHTML = rows.map((r) => r[1]).join('');
  [...tbody.children].forEach((row, i) => { row._html = rows[i][1]; });
  tbody._keys = keys; tbody._html = null;
  restoreFocus(tbody, spot);
}

function render() {
  if (!data) return;
  const admin = data.role === 'admin';
  document.querySelectorAll('.admin-only').forEach((el) => el.classList.toggle('hidden', !admin));
  $('nav').classList.toggle('hidden', !admin);
  const page = admin ? PAGE : '/';
  document.querySelectorAll('[data-page]').forEach((el) => el.classList.toggle('offpage', el.dataset.page !== page));
  document.title = PAGES[page];
  $('me').textContent = data.user_name;
  $('filter').classList.toggle('hidden', !admin && data.machines.length < 8);
  $('mtitle').textContent = admin ? 'Computers' : 'My computers';
  renderServer(admin);
  renderAnnouncement(admin);
  $('installUrl').textContent = data.install_url;
  const made = data.install_created;
  $('installAge').textContent = made ? 'made ' + ago(data.now - made) : '';
  $('installAge').title = made ? new Date(made * 1000).toLocaleString() : '';
  const q = $('filter').value.toLowerCase();
  const tags = data.tags || [];
  for (const id of [...tagFilter.keys()]) if (!tags.some((t) => t.id === id)) tagFilter.delete(id);
  const tagNames = (m) => tagsOf(m).map((t) => t.name).join(' ');
  let ms = data.machines.filter((m) => (!q || (m.name + m.hostname + m.os + (m.user_names || []).join(' ') + (m.notes || '') + tagNames(m) + whoLines(m).join(' ')).toLowerCase().includes(q))
    && matchesTags(m, tagFilter) && (!admin || matchesStates(m)));
  if (admin && sortActivity) ms = byActivity(ms);
  $('sortAct').checked = sortActivity;
  $('sortActBox').classList.toggle('on', sortActivity);
  $('tagbar').classList.toggle('hidden', !admin);
  const all = data.machines;
  const online = all.filter((m) => m.online).length;
  const showing = ms.length < all.length ? ms.length + ' shown · ' : '';
  const offline = all.length - online;
  const warnings = all.filter(hasWarning).length;
  $('mcount').textContent = admin ? showing + online + ' online of ' + all.length
    + (offline ? ' · ' + offline + ' offline' : '') + (warnings ? ' · ' + warnings + (warnings === 1 ? ' needs' : ' need') + ' a look' : '') : '';
  if (!admin) {
    if (needsAccess()) { $('filter').classList.add('hidden'); renderNoAccess(); return; }
    $('mcount').textContent = data.access_until ? 'access until ' + clock(data.access_until) + ' · ends ' + left(data.access_until - data.now) : '';
    renderSimple(ms); return;
  }
  renderAsking();
  $('mtable').classList.remove('simple');
  const states = STATES.filter((st) => !st.onlyIfAny || all.some(st.test) || stateFilter.has(st.key));
  setHTML($('tagbar'), states.map((st) => chipHtml(stateFilter, st.key, st.label,
      st.key === 'warn' && !warnings ? '#8b8d98' : st.color, all.filter(st.test).length, st.with, `only computers ${st.without}`)).join('')
    + (tags.length ? '<span class="chipsep" aria-hidden="true"></span>' : '')
    + tags.map((t) => chipHtml(tagFilter, t.id, t.name, tagColor(t), all.filter((m) => (m.tags || []).includes(t.id)).length,
      'with this tag', 'hide computers with it')).join('')
    + (tagFilter.size || stateFilter.size ? '<button class="linkish" onclick="tagFilter.clear(); stateFilter.clear(); render()">Clear</button>' : '')
    + `<button class="linkish" onclick="openTags(null)" title="Make tags with your own names and colours, then put them on computers from their ⋯ menu">${tags.length ? 'Edit tags' : '+ Tags'}</button>`);
  const outdated = all.filter((m) => m.online && !m.up_to_date && !m.updating).length;
  $('updAll').classList.toggle('hidden', !outdated);
  $('updAll').textContent = 'Update ' + outdated + ' out of date';
  $('updAll').title = 'Install ' + (data.release_version || '') + ' on every connected computer with an older Farlink host';
  setHTML($('mhead'), '<tr><th>Name</th><th class="c-sys">System</th><th class="c-load">Load and disks</th><th class="c-users">Users</th><th class="c-ver">Version</th><th class="c-act"><span class="sr">Actions</span></th></tr>');
  if (document.activeElement !== $('locate')) $('locate').checked = !!data.locate;
  $('locateBox').classList.toggle('on', !!data.locate);
  setRows($('machines'), ms.map((m) => [m.id, machineRow(m)]),
    `<tr><td colspan="6" class="muted">${all.length ? 'No computer matches the search and the picked filters.' : 'No computers yet. Open the install link above on a computer to add it.'}</td></tr>`);
  const byId = (id) => data.machines.find((m) => m.id === id);
  const otherAdmins = data.users.some((u) => u.role === 'admin');
  const builtIn = data.admin_off
    ? `<tr class="muted"><td><b>Administrator</b> <span class="tag view">built-in · turned off</span></td><td class="mono"><s>admin</s></td>
    <td>Administrator</td><td>Can't sign in</td><td>—</td><td>—</td>
    <td style="text-align:right"><button class="small" onclick="adminOn()" title="Let the built-in admin sign in again, with a new password">Turn on…</button></td></tr>`
    : `<tr><td><b>Administrator</b> <span class="muted">built-in${data.user_id ? '' : ' · you'}</span></td><td class="mono">admin</td>
    <td>Administrator</td><td class="muted">All computers</td><td class="muted">Always</td><td class="muted">—</td>
    <td style="text-align:right;white-space:nowrap"><button class="small" onclick="adminPw()">New password</button>
    <button class="small danger" onclick="adminOff()" ${otherAdmins ? '' : 'disabled'} title="${otherAdmins ? 'Nobody can sign in as admin until it is turned on again' : 'Add another administrator first'}">Turn off</button></td></tr>`;
  $('users').innerHTML = builtIn + data.users.map((u) => {
    const me = u.id === data.user_id;
    const isAdmin = u.role === 'admin';
    const pcs = u.machines.map(byId).filter(Boolean);
    const computers = isAdmin ? '<span class="muted">All computers</span>'
      : (pcs.length ? pcs.map((m) => `<span class="dot ${m.online ? 'on' : ''}"></span>${esc(m.name)}`).join('<br>') : '<span class="tag view">none yet</span>')
        + ` <button class="small" onclick="openAccess('user', '${u.id}')" title="Choose the computers this user may use">Choose…</button>`;
    const role = `<select ${me ? 'disabled title="You can\'t change your own role"' : ''} onchange="setRole('${u.id}', this.value)">
      <option value="user" ${isAdmin ? '' : 'selected'}>User</option><option value="admin" ${isAdmin ? 'selected' : ''}>Administrator</option></select>`;
    const open = data.now < u.access_until;
    const access = isAdmin ? '<span class="muted">Always</span>'
      : `${accessText(u)}<div class="row" style="margin-top:6px;gap:4px;flex-wrap:nowrap">${hourButtons(u)}
        ${open || u.access_asked ? `<button class="small danger" onclick="setAccess('${u.id}', 0)">${open ? 'Take away' : 'Turn down'}</button>` : ''}</div>`;
    return `<tr><td><b>${esc(u.name)}</b>${me ? ' <span class="muted">you</span>' : ''}</td><td class="mono">${esc(u.login)}</td><td>${role}</td><td>${computers}</td><td>${access}</td>
      <td>${isAdmin ? '<span class="muted">—</span>' : `<button class="small" onclick="copyText('${u.install_url}')" title="A computer installed with it is given to ${esc(u.name)}">Copy link</button>`}</td>
      <td style="text-align:right;white-space:nowrap"><button class="small" onclick="resetPw('${u.id}')">New password</button>
      ${me ? '' : `<button class="small danger" onclick="removeUser('${u.id}')">Remove</button>`}</td></tr>`;
  }).join('');

  const shown = data.grants.filter((g) => g.status !== 'withdrawn');
  const gs = shown.filter((g) => g.status === 'active').concat(shown.filter((g) => g.status !== 'active').slice(0, 5));
  $('grants').innerHTML = gs.map((g) => `<tr>
    <td>${esc(g.label || '—')}</td><td>${esc(g.machine_name)}</td>
    <td>${g.view_only ? '<span class="tag view">watch only</span>' : '<span class="tag ctrl">control</span>'}</td>
    <td>${g.status === 'active' ? left(g.expires - data.now) : '<span class="tag bad">' + g.status + '</span>'}</td>
    <td style="text-align:right;white-space:nowrap">${g.status === 'active'
      ? `<button class="small" onclick="copyText('${g.url}')">Copy</button> <button class="small danger" onclick="revoke('${g.token}')">Withdraw</button>` : ''}</td></tr>`).join('')
    || '<tr><td colspan="5" class="muted">No links. Use “Temporary link” next to a computer.</td></tr>';

  const name = (id) => (byId(id) || {}).name || id;
  $('sessions').innerHTML = data.sessions.map((s) => `<tr><td>${esc(s.who)}</td><td>${esc(name(s.machine_id))}</td>
    <td>${s.view_only ? '<span class="tag view">watch</span>' : '<span class="tag ctrl">control</span>'}${s.mcp
      ? ' <span class="tag ai" title="An AI assistant connected through farlink mcp">MCP</span>' : ''}</td>
    <td class="muted" title="${s.direct ? 'Straight between the computers (peer-to-peer); this server only watches over the session' : 'All traffic goes through this server'}">${s.direct ? 'direct' : 'relay'}</td>
    <td class="muted" title="Round trip between the computer and the viewer: a picture sent until the viewer's answer arrives">${s.rtt_ms == null ? '—' : Math.round(s.rtt_ms) + ' ms'}</td>
    <td style="text-align:right"><button class="small danger" onclick="endSession('${s.id}')">End</button></td></tr>`).join('')
    || '<tr><td colspan="6" class="muted">Nobody is connected.</td></tr>';
}

// One computer's row in the administrator's list.
function machineRow(m) {
  const name = esc(m.name);
  const offline = !m.online;
  const actions = offline
    ? `${m.can_wake ? `<button class="small primary" onclick="wake('${m.id}')" title="${WAKE_HINT}">${m.waking ? 'Wake again' : 'Wake up'}</button>` : ''}
      <button class="small" disabled title="Offline: it can be reached again once it is on">Control</button>`
    : `<a class="btn small primary" href="/view/${m.id}" target="_blank" title="Use its screen, mouse and keyboard">Control</a>
      <a class="btn small" href="/view/${m.id}?view_only=1" target="_blank" title="See its screen without touching it">Watch</a>`;
  return `<tr id="pc-${m.id}" data-key="${m.id}" class="${isLocated(m.id) ? 'located' : ''} ${m.added != null ? 'newpc' : ''}" oncontextmenu="rowMenu(event, '${m.id}')">
    <td class="c-name">${dotHtml(m)}<b class="pcname">${name}</b>
      ${inUseTag(m)}
      ${m.added != null ? `<span class="tag newpc" title="Added ${esc(new Date((data.now - m.added) * 1000).toLocaleString())}">new · ${ago(m.added)}</span>` : ''}
      ${isLocated(m.id) ? '<span class="tag locate" title="The person at this computer just clicked its Locate icon">located</span>' : ''}
      ${offline && m.waking ? '<span class="tag ctrl" title="The wake signal was sent; waiting for it to come online">waking up…</span>' : ''}
      <div class="muted">${offline ? (m.asleep ? 'asleep · seen ' : 'seen ') + ago(data.now - m.last_seen) + ' · ' : ''}${esc(m.hostname)}</div>
      ${tagsOf(m).length ? `<div class="pctags">${tagsOf(m).map((t) => `<span class="pctag" style="--c:${tagColor(t)}">${esc(t.name)}</span>`).join('')}</div>` : ''}
      ${whoLines(m).map((l) => `<div class="muted">${esc(l)}</div>`).join('')}
      ${m.notes ? `<div class="notes">${esc(m.notes)}</div>` : ''}</td>
    <td class="c-sys">${activityIcon(m)}${esc(m.os)}</td><td class="c-load">${loadCell(m)}</td>
    <td class="c-users">${usersCell(m)}</td>
    <td class="c-ver">${versionCell(m, true)}</td>
    <td class="c-act"><div class="actions">${actions}
      <button class="small more" aria-haspopup="menu" aria-expanded="${menuFor === m.id}" aria-label="More for ${name}" title="More" onclick="rowMenu(event, '${m.id}')">⋯</button></div></td></tr>`;
}

// CPU, memory and disks of an online computer (helpers that report them).
function bytes(n) {
  const u = ['B', 'KB', 'MB', 'GB', 'TB'];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return (n >= 100 || i === 0 ? n.toFixed(0) : n.toFixed(1)) + ' ' + u[i];
}
function level(pct) { return pct >= 90 ? 'bad' : pct >= 75 ? 'warn' : ''; }
function loadCell(m) {
  const s = m.online && m.stats;
  const health = diskHealth(m);
  if (!s) return health ? `<div class="load">${health}</div>` : '<span class="muted">—</span>';
  const mem = s.mem_total ? s.mem_used * 100 / s.mem_total : 0;
  const disks = s.disks.map((d) => {
    const used = 100 - d.free * 100 / (d.total || 1);
    return `<span class="${level(used)}" title="${bytes(d.free)} free of ${bytes(d.total)}">${esc(d.name)} ${bytes(d.free)} free</span>`;
  });
  return `<div class="load">${upsIcon(m)}<span class="${level(s.cpu)}">CPU ${Math.round(s.cpu)}%</span><br>
    <span class="${level(mem)}">RAM ${bytes(s.mem_used)} / ${bytes(s.mem_total)}</span>${disks.map((d) => '<br>' + d).join('')}${health ? '<br>' + health : ''}</div>`;
}

// Health of the physical disks (last check, also while offline); the
// details of every disk on hover.
const DISK_LEVEL = { ok: ['', 'disks healthy'], watch: ['warn', 'disk: watch'], replace: ['bad', 'disk: replace soon'], unknown: ['muted', 'disk health not known'] };
function diskHealth(m) {
  const r = m.disk_health;
  if (!r) return '';
  const [cls, text] = DISK_LEVEL[r.level] || DISK_LEVEL.unknown;
  const lines = r.disks.map((d) => {
    const facts = [d.bus, d.media].filter(Boolean).join(' ') || 'disk';
    const nums = [d.volumes && d.volumes.join(' '), d.wear != null && d.wear + '% worn', d.temp != null && d.temp + ' °C',
      d.hours != null && d.hours + ' h', (d.read_errors != null || d.write_errors != null) && ((d.read_errors || 0) + (d.write_errors || 0)) + ' uncorrected errors']
      .filter(Boolean).join(', ');
    const label = (DISK_LEVEL[d.level] || DISK_LEVEL.unknown)[1].replace(/^disks? (health )?/, '');
    return `${d.model} (${facts}) — ${label}${nums ? '\n  ' + nums : ''}${(d.reasons || []).map((w) => '\n  ' + w).join('')}`;
  });
  const title = `Checked ${ago(data.now - r.checked)}\n\n` + lines.join('\n\n');
  return detailButton(cls, text, 'Disk health of ' + m.name, title, text);
}

// A mark whose details used to show only on hover (disk health, UPS): a
// button, so a click, a tap or the keyboard opens them too.
function detailButton(cls, inner, heading, details, label, html) {
  return `<button class="detail ${cls}" title="${esc(details)}" aria-label="${esc(label)}: details"
    onclick="showDetails(this)" data-heading="${esc(heading)}">${html ? inner : esc(inner)}</button>`;
}
function showDetails(btn) {
  $('dTitle').textContent = btn.dataset.heading;
  $('dBody').textContent = btn.title;
  $('detailDlg').showModal();
}

// The UPS battery in front of the CPU: colour = its health, filled = its
// charge, blinking while the computer runs on it; everything else on hover.
const UPS_LEVEL = { ok: 'battery healthy', watch: 'battery: watch', replace: 'replace battery', unknown: 'battery health not known' };
function mins(s) { return s < 60 ? s + ' s' : s < 3600 ? Math.round(s / 60) + ' min' : Math.floor(s / 3600) + ' h ' + Math.round(s % 3600 / 60) + ' min'; }
function upsLines(u) {
  const name = u.maker && !u.model.toLowerCase().includes(u.maker.toLowerCase()) ? u.maker + ' ' + u.model : u.model;
  const facts = [u.no_answer ? 'not answering' : UPS_LEVEL[u.level] || UPS_LEVEL.unknown];
  if (u.on_battery) facts.push('ON BATTERY');
  if (u.charge != null) facts.push(u.charge + '% charged');
  if (u.runtime != null) facts.push('lasts about ' + mins(u.runtime));
  if (u.load != null) facts.push('load ' + u.load + '%');
  facts.push('self-test: ' + (u.test ? u.test.replace('_', ' ') : 'not reported'));
  const cuts = (u.outages || []).length;
  if (cuts) facts.push(cuts + (cuts === 1 ? ' power cut' : ' power cuts') + ' in 30 days');
  const why = (u.reasons || []).concat(u.warning ? ['WARNING: ' + u.warning] : []);
  return [name + (u.watts ? ' (' + u.watts + ' W)' : ''), '  ' + facts.join(', ')].concat(why.map((w) => '  ' + w)).join('\n');
}
// The level a UPS's marks show: at least "watch" while a setting needs
// changing (ups.rs `UpsView::shown_level`).
const UPS_ORDER = ['unknown', 'ok', 'watch', 'replace'];
function upsShown(u) {
  return u.warning && UPS_ORDER.indexOf(u.level) < 2 ? 'watch' : u.level;
}
function upsIcon(m) {
  const r = m.ups;
  if (!r || !r.units.length) return '';
  const u = r.units.reduce((a, b) => (UPS_ORDER.indexOf(upsShown(b)) > UPS_ORDER.indexOf(upsShown(a)) ? b : a));
  // Not answering (ups.rs `Ups.no_answer`): outline only, nothing is known.
  const fill = u.no_answer ? 0 : Math.max(12, u.charge == null ? 100 : u.charge);
  const title = 'UPS\n' + r.units.map(upsLines).join('\n\n');
  const warn = r.units.find((x) => x.warning);
  const mark = warn ? '<span class="battwarn" aria-hidden="true">⚠</span>' : '';
  const label = 'UPS: ' + (u.no_answer ? 'not answering' : UPS_LEVEL[upsShown(u)] || UPS_LEVEL.unknown)
    + (u.on_battery ? ', on battery' : '') + (u.charge != null && !u.no_answer ? ', ' + u.charge + '% charged' : '');
  return detailButton('battbtn', `<span class="batt ${upsShown(u)}${u.on_battery ? ' onbatt' : ''}" aria-hidden="true"><i style="width:${fill}%"></i></span>${mark}`,
    'UPS of ' + m.name, title, label, true);
}

// ["Signed in: olga", "Domain corp.example.com"]: who is signed in, and the Windows
// workgroup or AD domain (online computers whose helper tells), one per line.
function whoLines(m) {
  const s = m.online && m.stats;
  if (!s || (!s.user && !s.joined)) return [];
  const j = s.joined ? (s.joined.kind === 'domain' ? 'Domain ' : 'Workgroup ') + s.joined.name : '';
  return [s.user ? 'Signed in: ' + s.user : j ? 'Nobody signed in' : '', j].filter(Boolean);
}

// Helper version on a computer, how its update goes, and "Update" (administrator).
function versionCell(m, admin) {
  const rel = data.release_version;
  let html = esc(m.version);
  if (m.updating) html += ' <span class="tag ctrl">updating…</span>';
  else if (m.update_error) html += ` <span class="tag bad" title="${esc(m.update_error)}">update failed</span>`;
  else if (!m.up_to_date) html += ' <span class="tag view">out of date</span>';
  if (admin && m.online && rel && m.version !== rel && !m.updating) {
    html += ` <button class="small" onclick="updateMachine('${m.id}')" title="Install ${esc(rel)} now; the host restarts">${m.update_error ? 'Try again' : 'Update'}</button>`;
  }
  if (m.update_error && !m.updating) {
    html += `<div class="muted">${esc(m.update_error)}</div>`;
    if (admin) html += `<a class="small" href="/logs#machine=${encodeURIComponent(m.id)}">Update log</a>`;
  }
  return html;
}
async function updateMachine(id) {
  try {
    const r = await api('POST', '/api/machines/' + id + '/update');
    toast('Updating to ' + r.version + '…');
  } catch (e) { toast(e.message, 'error'); }
  refresh();
}
// Wake-on-LAN through another computer that is on in the same network.
async function wake(id) {
  try {
    const r = await api('POST', '/api/machines/' + id + '/wake');
    toast('Wake signal sent via ' + r.via.join(', ') + ': it should come online within a minute');
  } catch (e) { toast(e.message, 'error'); }
  refresh();
}
async function updateAll() {
  try {
    const r = await api('POST', '/api/machines/update-all');
    toast(r.updating ? 'Updating ' + r.updating + (r.updating === 1 ? ' computer…' : ' computers…') : 'Everything is up to date');
  } catch (e) { toast(e.message, 'error'); }
  refresh();
}

// "Locate": computers whose tray icon was clicked stay highlighted until then
// (ms, this browser's clock; the server says how many seconds ago).
const LOCATE_SECS = 30;

const locatedUntil = {};
let locateTimer = null;
function isLocated(id) { return (locatedUntil[id] || 0) > Date.now(); }
function noteLocated() {
  const now = Date.now();
  const fresh = [];
  for (const m of data.machines) {
    if (m.located == null || m.located >= LOCATE_SECS) continue;
    if (!isLocated(m.id)) fresh.push(m);
    locatedUntil[m.id] = now + (LOCATE_SECS - m.located) * 1000;
  }
  for (const id of Object.keys(locatedUntil)) if (locatedUntil[id] <= now) delete locatedUntil[id];
  // Take the highlight away the moment its time is up, not at the next refresh.
  clearTimeout(locateTimer);
  const next = Math.min(...Object.values(locatedUntil));
  if (isFinite(next)) locateTimer = setTimeout(() => { noteLocated(); render(); }, next - now + 50);
  return fresh;
}
async function setLocate(on) {
  try {
    await api('POST', '/api/locate', { on });
    const n = data.machines.filter((pc) => /windows/i.test(pc.os || '')).length;
    toast(on ? `Locate is on: ${n} Windows computer${n === 1 ? '' : 's'} show the icon in the tray` : 'Locate is off: the icon is gone from every computer');
  } catch (e) { toast(e.message, 'error'); }
  refresh();
}

// The administrator's "Relay server" card (Version page): version, update
// details and the "Update now" button.
function renderServer(admin) {
  const u = data.server_update || {};
  const when = (t) => t ? ago(data.now - t) : 'never';
  if (!admin) return;
  $('srvSource').innerHTML = u.source
    ? 'updates itself from <a href="https://github.com/' + esc(u.source) + '/releases" target="_blank">github.com/' + esc(u.source) + '</a>, hourly'
    : 'automatic updates are off';
  const btn = $('srvCheck');
  btn.disabled = !u.source || !!u.checking || !!pendingCheck;
  btn.textContent = u.checking || pendingCheck ? 'Checking…' : 'Update now';
  btn.title = u.source ? 'Look for a new release now and install it' : 'Set "update_from_github" in /etc/farlink-server/config.json';
  const rows = [
    ['Version', esc(data.server_version)],
    ['Last check', u.last_check
      ? when(u.last_check) + ' — ' + (u.last_check_ok ? esc(u.last_check_result) : '<span class="tag bad">failed</span> ' + esc(u.last_check_result))
      : '<span class="muted">' + (u.source ? 'not yet' : '—') + '</span>'],
    ['Last update', u.last_update
      ? when(u.last_update) + (u.last_update_from ? ' (' + esc(u.last_update_from) + ' → ' + esc(u.version) + ')' : '')
      : '<span class="muted">not updated since it was installed</span>'],
    ['Published for computers', data.release_version ? esc(data.release_version) : '<span class="muted">nothing yet</span>'],
  ];
  if (data.slow_after_pause_fix) {
    rows.push(['Speed', '<span class="tag bad">can be faster</span> This server slows connections down after every pause, so the picture after a click arrives later. Run once on the server:'
      + `<div class="copybox" style="margin-top:6px"><code class="mono">${esc(data.slow_after_pause_fix)}</code><button type="button" class="small" onclick="copyText(data.slow_after_pause_fix)">Copy</button></div>`]);
  }
  $('srvInfo').innerHTML = rows.map(([k, v]) => `<tr><td class="muted" style="width:275px">${k}</td><td>${v}</td></tr>`).join('');
}
let pendingCheck = false;
async function checkServerUpdate() {
  pendingCheck = true; render();
  try {
    await api('POST', '/api/server/check-update');
    toast('Checking for a new release…');
  } catch (e) { toast(e.message, 'error'); }
  // The server restarts if it updates itself; the page picks it up again.
  setTimeout(() => { pendingCheck = false; refresh(); }, 3000);
}

async function refresh() {
  if (!token) { showLogin(); return; }
  if (document.activeElement && document.activeElement.tagName === 'SELECT') return; // don't close an open menu
  // Don't take away text being selected (to copy a host name, say).
  const sel = getSelection();
  if (data && sel && !sel.isCollapsed && $('dash').contains(sel.anchorNode)) return;
  try {
    data = await api('GET', '/api/overview');
    $('dash').classList.remove('hidden'); $('logout').classList.remove('hidden'); $('login').classList.add('hidden');
    const fresh = noteLocated();
    render();
    if (fresh.length) {
      const m = fresh[0];
      toast('Located: ' + m.name + (m.stats && m.stats.user ? ' (' + m.stats.user + ')' : ''));
      const row = $('pc-' + m.id);
      if (row) row.scrollIntoView({ block: 'center', behavior: 'smooth' });
    }
  } catch (e) { /* shown by api() */ }
}

function openGrant(id) {
  grantMachine = id;
  $('gName').textContent = data.machines.find((m) => m.id === id).name;
  $('gResult').classList.add('hidden'); $('gLabel').value = '';
  $('grantDlg').showModal();
}
async function createGrant(e) {
  e.preventDefault();
  try {
    const g = await api('POST', '/api/grants', { machine_id: grantMachine, minutes: +$('gMinutes').value, view_only: $('gMode').value === 'view', label: $('gLabel').value });
    $('gUrl').textContent = g.url; $('gResult').classList.remove('hidden'); refresh();
  } catch (err) { toast(err.message, 'error'); }
}
function openUser() {
  ['uName', 'uLogin', 'uPw'].forEach((id) => { $(id).value = ''; });
  $('uRole').value = 'user';
  $('uResult').classList.add('hidden');
  $('userDlg').showModal();
}
async function createUser(e) {
  e.preventDefault();
  try {
    const u = await api('POST', '/api/users', { name: $('uName').value, login: $('uLogin').value, password: $('uPw').value, role: $('uRole').value });
    const admin = u.role === 'admin';
    $('uUrl').textContent = u.install_url;
    ['uUserHint', 'uUrlBox'].forEach((id) => $(id).classList.toggle('hidden', admin));
    $('uAdminHint').classList.toggle('hidden', !admin);
    $('uResult').classList.remove('hidden'); refresh();
  } catch (err) { toast(err.message, 'error'); }
}
// The built-in "admin" sign-in: new password, off (another administrator
// does its work), on again with a new password. On the server,
// `farlink-server set-password` always turns it on again.
async function adminPw() {
  const pw = prompt('New password for the built-in admin (at least 8 characters)');
  if (pw) { try { await api('POST', '/api/admin/password', { password: pw }); toast('Password changed'); } catch (e) { toast(e.message, 'error'); } }
}
async function adminOff() {
  const me = data.user_id ? '' : '\n\nYou are signed in as admin: you will be signed out. Sign in with your own account then.';
  if (!confirm('Turn off the built-in admin? Nobody can sign in as "admin" until an administrator turns it on again (or "farlink-server set-password" is run on the server).' + me)) return;
  try { await api('POST', '/api/admin/off', { off: true }); toast('The built-in admin is turned off'); } catch (e) { toast(e.message, 'error'); return; }
  if (!data.user_id) location.reload(); else refresh();
}
async function adminOn() {
  const pw = prompt('Turn the built-in admin on again. Its new password (at least 8 characters):');
  if (pw) { try { await api('POST', '/api/admin/off', { off: false, password: pw }); toast('The built-in admin is on again'); refresh(); } catch (e) { toast(e.message, 'error'); } }
}
async function resetPw(id) {
  const u = data.users.find((x) => x.id === id);
  const pw = prompt('New password for ' + u.name + ' (at least 8 characters)');
  if (pw) { try { await api('POST', '/api/users/' + id + '/password', { password: pw }); toast('Password changed'); } catch (e) { toast(e.message, 'error'); } }
}
async function removeUser(id) {
  const u = data.users.find((x) => x.id === id);
  if (confirm('Remove ' + u.name + '? They can no longer sign in. Computers stay.')) {
    try { await api('DELETE', '/api/users/' + id); toast(u.name + ' removed'); } catch (e) { toast(e.message, 'error'); }
    refresh();
  }
}
async function setRole(id, role) {
  const u = data.users.find((x) => x.id === id);
  const what = role === 'admin' ? 'an administrator: every computer, settings and users' : 'a user: only the computers given to them';
  if (confirm('Make ' + u.name + ' ' + what + '?')) {
    try { await api('POST', '/api/users/' + id + '/role', { role }); toast('Saved'); } catch (e) { toast(e.message, 'error'); }
  }
  document.activeElement.blur(); refresh();
}

// The checklist dialog: a user's computers, or a computer's users.
let access = null;
function openAccess(kind, id) {
  access = { kind, id };
  let items, picked;
  if (kind === 'user') {
    const u = data.users.find((x) => x.id === id);
    $('aTitle').textContent = 'Computers for ' + u.name;
    $('aHint').textContent = 'They see and use only the ticked computers.';
    items = data.machines.map((m) => [m.id, m.name]);
    picked = u.machines;
  } else {
    const m = data.machines.find((x) => x.id === id);
    $('aTitle').textContent = 'Who may use ' + m.name;
    $('aHint').textContent = 'Administrators always can. Tick the users who may use it too.';
    items = data.users.filter((u) => u.role !== 'admin').map((u) => [u.id, u.name]);
    picked = m.users || [];
  }
  items.sort((a, b) => a[1].toLowerCase().localeCompare(b[1].toLowerCase()));
  $('aList').innerHTML = items.map(([v, n]) => `<label><input type="checkbox" value="${esc(v)}" ${picked.includes(v) ? 'checked' : ''}> ${esc(n)}</label>`).join('')
    || `<p class="muted">${kind === 'user' ? 'No computers yet.' : 'No users yet: add them under Users.'}</p>`;
  $('accessDlg').showModal();
}
async function saveAccess(e) {
  e.preventDefault();
  const ids = [...$('aList').querySelectorAll('input:checked')].map((c) => c.value);
  try {
    if (access.kind === 'user') await api('POST', '/api/users/' + access.id + '/machines', { machines: ids });
    else await api('POST', '/api/machines/' + access.id + '/users', { users: ids });
    $('accessDlg').close(); toast('Saved'); refresh();
  } catch (err) { toast(err.message, 'error'); }
}
async function revoke(t) {
  try { await api('DELETE', '/api/grants/' + t); toast('Access withdrawn'); } catch (e) { toast(e.message, 'error'); }
  refresh();
}
async function endSession(id) {
  try { await api('POST', '/api/sessions/' + id + '/end'); toast('Connection ended'); } catch (e) { toast(e.message, 'error'); }
  refresh();
}
async function rename(id) {
  closeMenu();
  const m = data.machines.find((x) => x.id === id);
  const n = prompt('New name for this computer', m.name);
  if (n && n.trim() && n.trim() !== m.name) {
    try { await api('POST', '/api/machines/' + id + '/rename', { name: n.trim() }); toast('Renamed'); refresh(); } catch (e) { toast(e.message, 'error'); }
  }
}
let notesMachine = null;
function openNotes(id) {
  const m = data.machines.find((x) => x.id === id);
  notesMachine = id;
  $('nName').textContent = m.name;
  $('nText').value = m.notes || '';
  $('notesDlg').showModal();
}
async function saveNotes(e) {
  e.preventDefault();
  try {
    await api('POST', '/api/machines/' + notesMachine + '/notes', { notes: $('nText').value });
    $('notesDlg').close(); toast('Notes saved'); refresh();
  } catch (err) { toast(err.message, 'error'); }
}
// Tags (administrator only): `data.tags` sorted by name, `m.tags` = ids.
function tagColor(t) { return TAG_COLORS[t.color] || TAG_COLORS.grey; }
function tagsOf(m) { return (data.tags || []).filter((t) => (m.tags || []).includes(t.id)); }
// The Tags dialog: for one computer (`tagsMachine`, ticks put tags on it) or
// just to manage them; the form below makes a new tag or changes `tagEditing`.
let tagsMachine = null, tagEditing = null, tagColorPick = 'blue', tagConfirm = null;
function openTags(machine) {
  closeMenu();
  tagsMachine = machine; tagEditing = null; tagConfirm = null;
  $('tName').value = '';
  renderTags();
  if (!$('tagsDlg').open) $('tagsDlg').showModal();
  $('tName').focus();
}
function renderTags() {
  const m = tagsMachine && data.machines.find((x) => x.id === tagsMachine);
  $('tTitle').textContent = m ? 'Tags of ' + m.name : 'Tags';
  const tags = data.tags || [];
  $('tList').innerHTML = tags.map((t) => {
    const n = data.machines.filter((x) => (x.tags || []).includes(t.id)).length;
    return `<div class="tagrow">
      ${m ? `<input type="checkbox" ${(m.tags || []).includes(t.id) ? 'checked' : ''} onchange="toggleMachineTag('${t.id}', this.checked)">` : ''}
      <span class="pctag on" style="--c:${tagColor(t)}">${esc(t.name)}</span><span class="muted">${n} computer${n === 1 ? '' : 's'}</span>
      <span class="spacer"></span>
      <button type="button" class="small" onclick="editTag('${t.id}')">Edit</button>
      <button type="button" class="small danger" title="Takes the tag off every computer" onclick="deleteTag('${t.id}')">${tagConfirm === t.id ? 'Really delete' : 'Delete'}</button></div>`;
  }).join('') || '<p class="muted">No tags yet.</p>';
  const editing = tags.find((t) => t.id === tagEditing);
  $('tFormTitle').textContent = editing ? 'Change “' + editing.name + '”' : m ? 'New tag for ' + m.name : 'New tag';
  $('tSave').textContent = editing ? 'Save' : 'Add tag';
  $('tCancel').classList.toggle('hidden', !editing);
  $('tColors').innerHTML = Object.entries(TAG_COLORS).map(([name, c]) =>
    `<button type="button" class="swatch ${tagColorPick === name ? 'on' : ''}" style="background:${c}" title="${name}" onclick="tagColorPick='${name}'; renderTags()"></button>`).join('');
}
function editTag(id) {
  const t = data.tags.find((x) => x.id === id);
  tagEditing = id; tagConfirm = null; tagColorPick = TAG_COLORS[t.color] ? t.color : 'grey';
  $('tName').value = t.name; renderTags(); $('tName').focus();
}
function cancelTagEdit() { tagEditing = null; $('tName').value = ''; renderTags(); }
async function saveTag(e) {
  e.preventDefault();
  const name = $('tName').value.trim();
  if (!name) return;
  try {
    if (tagEditing) {
      await api('POST', '/api/tags/' + tagEditing, { name, color: tagColorPick });
      toast('Tag saved');
    } else {
      const tag = await api('POST', '/api/tags', { name, color: tagColorPick });
      const m = tagsMachine && data.machines.find((x) => x.id === tagsMachine);
      if (m) await api('POST', '/api/machines/' + m.id + '/tags', { tags: (m.tags || []).concat(tag.id) });
      toast('Tag “' + tag.name + '” made');
    }
    tagEditing = null; $('tName').value = '';
    await refresh(); renderTags();
  } catch (err) { toast(err.message, 'error'); }
}
async function deleteTag(id) {
  if (tagConfirm !== id) { tagConfirm = id; renderTags(); return; }
  try {
    await api('DELETE', '/api/tags/' + id);
    if (tagEditing === id) cancelTagEdit();
    tagConfirm = null; toast('Tag removed');
    await refresh(); renderTags();
  } catch (err) { toast(err.message, 'error'); }
}
async function toggleMachineTag(id, on) {
  const m = data.machines.find((x) => x.id === tagsMachine);
  if (!m) return;
  const tags = (m.tags || []).filter((t) => t !== id).concat(on ? [id] : []);
  try {
    await api('POST', '/api/machines/' + m.id + '/tags', { tags });
    m.tags = tags; render(); renderTags();
  } catch (err) { toast(err.message, 'error'); refresh(); }
}
// "⋯" / right-click menu on a computer row (administrator only).
// ---- Activity history (src/activity_history.rs): when a computer is used,
// days from 06:00 to 06:00 on its own clock, 10-minute slots.
const HIST_MONTH = 31;
let hist = null; // { id, view, error, open, all }
function histLevel(score, max) { return score <= 0 || max <= 0 ? 0 : Math.min(1, Math.sqrt(score / max)); }
function slotTime(v, i) {
  const m = (v.day_starts_at * 60 + i * v.slot_minutes) % 1440;
  return String(Math.floor(m / 60)).padStart(2, '0') + ':' + String(m % 60).padStart(2, '0');
}
function histZone(o) {
  const a = Math.abs(o), h = Math.floor(a / 60), m = a % 60;
  return o === 0 ? 'UTC' : 'UTC' + (o < 0 ? '-' : '+') + h + (m ? ':' + String(m).padStart(2, '0') : '');
}
function useText(s) { return s <= 0 ? 'no use' : 'activity ' + Math.round(s); }
// A day as one bar: hard colour stops, equal neighbours merged.
function histStrip(vals, max, cls, row) {
  const n = 144, stops = [];
  for (let i = 0; i < n;) {
    const c = levelColor(histLevel(vals[i] || 0, max));
    let j = i + 1;
    while (j < n && levelColor(histLevel(vals[j] || 0, max)) === c) j++;
    stops.push(`${c} ${(i / n * 100).toFixed(3)}% ${(j / n * 100).toFixed(3)}%`);
    i = j;
  }
  return `<div class="hstrip ${cls}" style="background:linear-gradient(to right, ${stops.join(', ')})" onmousemove="histHover(event, ${row})"
    ${cls ? '' : 'onclick="hist.open = !hist.open; renderHistory()"'}></div>`;
}
function histHover(ev, row) {
  const v = hist && hist.view;
  if (!v) return;
  const r = ev.currentTarget.getBoundingClientRect();
  const i = Math.max(0, Math.min(143, Math.floor((ev.clientX - r.left) / r.width * 144)));
  const span = slotTime(v, i) + '–' + slotTime(v, (i + 1) % 144);
  ev.currentTarget.title = row < 0
    ? `${span} · on average ${useText(v.profile[i] || 0)}\nClick to see every day`
    : `${v.days[row].weekday} ${v.days[row].date} ${span} · ${useText(v.days[row].slots[i] || 0)}`;
}
async function openHistory(id) {
  const m = data.machines.find((x) => x.id === id);
  hist = { id, view: null, error: '', open: false, all: false };
  $('hName').textContent = m.name;
  renderHistory();
  $('histDlg').showModal();
  try {
    const view = await api('GET', '/api/machines/' + id + '/activity');
    if (hist && hist.id === id) hist.view = view;
  } catch (e) { if (hist && hist.id === id) hist.error = e.message; }
  if (hist && hist.id === id) renderHistory();
}
function closeHistory() { hist = null; $('histDlg').close(); }
function renderHistory() {
  if (!hist) return;
  const v = hist.view;
  if (!v) { $('histBody').innerHTML = `<p class="muted">${esc(hist.error || 'Loading…')}</p>`; return; }
  if (!v.days.length) {
    $('histBody').innerHTML = '<p class="muted">Nothing recorded yet. Its Farlink host reports mouse and keyboard use every 10 minutes (administrators\' own sessions don\'t count, people\'s do).</p>';
    return;
  }
  const pmax = Math.max(0, ...v.profile);
  const dmax = Math.max(0, ...v.days.flatMap((d) => d.slots));
  const hours = Array.from({ length: 9 }, (_, k) => `<span>${String((v.day_starts_at + 3 * k) % 24).padStart(2, '0')}</span>`).join('');
  const q = v.quietest == null ? '<span class="muted">No mouse or keyboard use recorded.</span>'
    : `<span class="hquiet">Quietest 2 hours: ${slotTime(v, v.quietest)}–${slotTime(v, (v.quietest + 12) % 144)}</span> <span class="muted">a good time for maintenance</span>`;
  const shown = hist.all ? v.days : v.days.slice(0, HIST_MONTH);
  const days = hist.open ? `<div class="hdays">${shown.map((d, i) => `<div class="hday">
      <span class="d ${d.weekday === 'Sat' || d.weekday === 'Sun' ? 'we' : ''}">${esc(d.weekday)} ${esc(d.date)}</span>${histStrip(d.slots, dmax, 'day', i)}</div>`).join('')}</div>
    ${v.days.length > HIST_MONTH ? `<button class="small" style="margin-top:10px" onclick="hist.all = !hist.all; renderHistory()">${hist.all ? 'Only the last month' : 'Show all ' + v.days.length + ' days'}</button>` : ''}` : '';
  $('histBody').innerHTML = `<p class="muted" style="margin-top:0">Average of ${v.days.length} day${v.days.length === 1 ? '' : 's'} · its clock (${histZone(v.offset)}) ·
      ${String(v.day_starts_at).padStart(2, '0')}:00 to ${String(v.day_starts_at).padStart(2, '0')}:00 · the redder, the busier</p>
    ${histStrip(v.profile, pmax, '', -1)}<div class="hhours">${hours}</div>
    <div class="row">${q}<span class="spacer"></span><button class="small" onclick="hist.open = !hist.open; renderHistory()">${hist.open ? 'Hide days' : 'Day by day'}</button></div>${days}`;
}
$('histDlg').addEventListener('close', () => { hist = null; });

// ---- Programs used (src/app_usage.rs): the share of time each program's
// window was in the foreground while the person worked.
let appsFor = null;
function hoursText(secs) {
  const m = Math.round(secs / 60);
  return m < 60 ? m + ' min' : Math.floor(m / 60) + ' h' + (m % 60 ? ' ' + (m % 60) + ' min' : '');
}
function openApps(id) {
  const m = data.machines.find((x) => x.id === id);
  appsFor = id;
  $('aName').textContent = m ? m.name : id;
  $('appsDlg').showModal();
  loadApps();
}
async function loadApps() {
  const id = appsFor, days = $('aDays').value;
  if (!id) return;
  $('appsBody').innerHTML = '<p class="muted">Loading…</p>';
  let v;
  try { v = await api('GET', '/api/machines/' + encodeURIComponent(id) + '/apps?days=' + days); }
  catch (e) { if (appsFor === id) $('appsBody').innerHTML = `<p class="muted">${esc(e.message)}</p>`; return; }
  if (appsFor !== id || $('aDays').value !== days) return;
  if (!v.apps.length) {
    $('appsBody').innerHTML = '<p class="muted">Nothing recorded in this period. Its Farlink host counts the program in the foreground while someone uses the mouse or keyboard there (administrators\' own sessions don\'t count) and reports every minute.</p>';
    return;
  }
  const top = v.apps[0].secs;
  const rows = v.apps.map((a) => `<span class="exe">${esc(a.exe)}</span>
    <div class="bar" title="${esc(a.exe)}: ${a.pct}%"><span style="width:${(a.secs / top * 100).toFixed(1)}%"></span></div>
    <span class="num"><b>${a.pct < 0.1 ? '&lt;0.1' : a.pct}%</b></span><span class="num muted">${hoursText(a.secs)}</span>
    <span class="num muted" title="Days it was used on">${a.days} day${a.days === 1 ? '' : 's'}</span>`).join('');
  $('appsBody').innerHTML = `<p class="muted" style="margin-top:0">${esc(v.from)} – ${esc(v.to)} · ${hoursText(v.total_secs)} of use on ${v.days_used} day${v.days_used === 1 ? '' : 's'} ·
    share of the time each program's window was in front</p><div class="apps">${rows}</div>`;
}
$('appsDlg').addEventListener('close', () => { appsFor = null; });

// "⋯" / right-click menu on a computer row (administrator only): grouped,
// works with the keyboard (arrows, Home/End, Esc back to the ⋯ button).
let menuFor = null; // the computer whose menu is open
// The row's "⋯" button now: the row may have been redrawn since the menu opened.
function moreButton(id) { const row = id && $('pc-' + id); return row && row.querySelector('button.more'); }
function closeMenu(back) {
  const had = document.querySelector('.ctxmenu');
  document.querySelectorAll('.ctxmenu').forEach((el) => el.remove());
  const btn = moreButton(menuFor);
  if (btn) {
    btn.setAttribute('aria-expanded', 'false');
    if (back && had) btn.focus();
  }
  menuFor = null;
}
function rowMenu(ev, id) {
  ev.preventDefault();
  ev.stopPropagation();
  closeMenu();
  const pc = data.machines.find((x) => x.id === id);
  if (!pc) return;
  const menu = document.createElement('div');
  menu.className = 'ctxmenu';
  menu.setAttribute('role', 'menu');
  menu.setAttribute('aria-label', pc.name);
  const groups = [
    [['Temporary link…', () => openGrant(id)], ['Who may use it…', () => openAccess('machine', id)]],
    [['Rename…', () => rename(id)], ['Notes…', () => openNotes(id)], ['Tags…', () => openTags(id)]],
    [['When it is used…', () => openHistory(id)], ['Programs used…', () => openApps(id)]],
    [['Audit log', () => { location.href = '/audit#machine=' + encodeURIComponent(id); }],
      ['Installation and update logs', () => { location.href = '/logs#machine=' + encodeURIComponent(id); }]],
  ];
  if (pc.online) groups.push([['Restart…', () => openPower(id, 'restart')], ['Shut down…', () => openPower(id, 'shutdown')]]);
  const danger = [['Remove from list…', () => removeMachine(id), 'danger']];
  // Removing the host itself: online Windows computers only for now.
  if (pc.online && /windows/i.test(pc.os || '')) danger.push(['Uninstall host…', () => openUninstall(id), 'danger']);
  groups.push(danger);
  groups.forEach((items, g) => {
    if (g) { const sep = document.createElement('div'); sep.className = 'sep'; sep.setAttribute('role', 'separator'); menu.append(sep); }
    for (const [label, fn, cls] of items) {
      const item = document.createElement('button');
      item.textContent = label;
      item.setAttribute('role', 'menuitem');
      item.tabIndex = -1;
      if (cls) item.className = cls;
      item.onclick = () => { closeMenu(); fn(); };
      menu.append(item);
    }
  });
  menu.addEventListener('keydown', (e) => {
    const items = [...menu.querySelectorAll('[role=menuitem]')];
    const i = items.indexOf(document.activeElement);
    const go = (n) => { e.preventDefault(); items[(n + items.length) % items.length].focus(); };
    if (e.key === 'ArrowDown') go(i + 1);
    else if (e.key === 'ArrowUp') go(i - 1);
    else if (e.key === 'Home') go(0);
    else if (e.key === 'End') go(items.length - 1);
    else if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); closeMenu(true); }
    else if (e.key === 'Tab') closeMenu(true);
  });
  document.body.append(menu);
  // From the "⋯" button: below it, right edges aligned; from right-click: at the pointer.
  // Opens upwards when it doesn't fit below; scrolls when it fits neither way.
  const fromButton = ev.currentTarget && ev.currentTarget.tagName === 'BUTTON';
  const btn = fromButton ? ev.currentTarget : moreButton(id);
  menuFor = id;
  if (btn) btn.setAttribute('aria-expanded', 'true');
  const r = fromButton ? btn.getBoundingClientRect() : null;
  const below = r ? r.bottom + 4 : ev.clientY;
  const above = r ? r.top - 4 : ev.clientY;
  const roomBelow = innerHeight - below - 4, roomAbove = above - 4;
  const up = menu.offsetHeight > roomBelow && roomAbove > roomBelow;
  menu.style.maxHeight = Math.max(80, up ? roomAbove : roomBelow) + 'px';
  menu.style.top = (up ? Math.max(4, above - menu.offsetHeight) : below) + 'px';
  menu.style.left = (r ? Math.max(4, r.right - menu.offsetWidth)
    : Math.min(ev.clientX, innerWidth - menu.offsetWidth - 4)) + 'px';
  menu.querySelector('[role=menuitem]').focus({ preventScroll: true });
}
document.addEventListener('click', (e) => { if (!e.target.closest('.ctxmenu')) closeMenu(); });
window.addEventListener('scroll', (e) => { if (!(e.target instanceof Element && e.target.closest('.ctxmenu'))) closeMenu(); }, true);
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') closeMenu(true);
  // "/" jumps to the search, as on many sites (not while typing or in a dialog).
  if (e.key === '/' && !e.ctrlKey && !e.metaKey && !e.altKey && !document.querySelector('dialog[open]')
    && !/^(INPUT|TEXTAREA|SELECT)$/.test((document.activeElement || {}).tagName || '') && !$('filter').classList.contains('hidden')
    && !$('dash').classList.contains('hidden')) {
    e.preventDefault(); $('filter').focus(); $('filter').select();
  }
});
// Restart / shut down (`crate::power`), after asking: as in the app.
let powerAsk = null;
function openPower(id, action) {
  const m = data.machines.find((x) => x.id === id);
  powerAsk = { id, action, name: m.name };
  const restart = action === 'restart';
  $('pTitle').textContent = (restart ? 'Restart ' : 'Shut down ') + m.name + '?';
  $('pText').textContent = restart ? 'It restarts at once and comes back online by itself in a few minutes.'
    : 'It stays off until someone switches it on (or “Wake up” works for it).';
  const user = m.stats && m.stats.user;
  $('pUser').textContent = user ? 'Signed in there: ' + user : '';
  $('pGo').textContent = restart ? 'Restart now' : 'Shut down now';
  $('pGo').disabled = false;
  $('powerDlg').showModal();
}
async function doPower(e) {
  e.preventDefault();
  const ask = powerAsk;
  if (!ask) return;
  $('pGo').disabled = true;
  try {
    await api('POST', '/api/machines/' + ask.id + '/' + ask.action);
    $('powerDlg').close();
    toast(ask.action === 'restart' ? ask.name + ' is restarting' : ask.name + ' is shutting down');
  } catch (err) { toast(err.message, 'error'); $('pGo').disabled = false; }
  refresh();
}
async function removeMachine(id) {
  const m = data.machines.find((x) => x.id === id);
  if (!confirm('Remove ' + m.name + ' from the list? Its temporary links stop working, and it must be installed again to come back.'
    + '\n\nIts Farlink host stays on that computer. To take Farlink off the computer itself, use “Uninstall host…” instead.')) return;
  try { await api('DELETE', '/api/machines/' + id); toast(m.name + ' removed from the list'); } catch (e) { toast(e.message, 'error'); }
  refresh();
}
// Uninstall the Farlink host (`crate::uninstall`): the computer's name must
// be typed (same rule as `uninstall::confirmed`; the relay checks it again).
let uninstallMachine = null;
function sameName(typed, name) { return name.trim() !== '' && typed.trim().toLowerCase() === name.trim().toLowerCase(); }
function openUninstall(id) {
  const m = data.machines.find((x) => x.id === id);
  uninstallMachine = m;
  $('xName').textContent = m.name; $('xName2').textContent = m.name;
  const user = m.stats && m.stats.user;
  $('xUser').textContent = user ? 'Signed in there: ' + user : '';
  $('xConfirm').value = ''; $('xGo').disabled = true; $('xGo').textContent = 'Uninstall';
  $('uninstallDlg').showModal();
  $('xConfirm').focus();
}
function uninstallTyped() { $('xGo').disabled = !sameName($('xConfirm').value, uninstallMachine.name); }
async function uninstallHost(e) {
  e.preventDefault();
  const m = uninstallMachine, typed = $('xConfirm').value;
  if (!m || !sameName(typed, m.name)) return;
  $('xGo').disabled = true; $('xGo').textContent = 'Uninstalling…';
  try {
    await api('POST', '/api/machines/' + m.id + '/uninstall', { confirm: typed });
    $('uninstallDlg').close();
    toast('The Farlink host is being removed from ' + m.name);
    refresh();
  } catch (err) {
    toast(err.message, 'error'); $('xGo').textContent = 'Uninstall'; uninstallTyped();
  }
}
async function rotate() {
  if (confirm('Create a new general install link? The old one will stop working (installed computers are not affected).')) {
    try { await api('POST', '/api/enroll/rotate'); toast('New install link made: the old one no longer works'); } catch (e) { toast(e.message, 'error'); }
    refresh();
  }
}

refresh();
setInterval(refresh, 5000);

// The message for everyone (src/announce.rs): who confirmed it, who is still
// to see it (people signed in at online computers who haven't), change or stop.
function renderAnnouncement(admin) {
  const a = admin ? data.announcement : null;
  $('annCard').classList.toggle('hidden', !a);
  $('annBtn').classList.toggle('hidden', !admin || !!a);
  if (!a) return;
  const m = a.message;
  $('annAge').textContent = 'shown since ' + ago(data.now - m.created) + ' · OK after ' + m.read_secs + ' s';
  $('annAge').title = new Date(m.created * 1000).toLocaleString();
  $('annTitle').textContent = m.title;
  $('annText').textContent = m.text;
  const done = new Set(a.confirmed.map((c) => c.user.trim().toLowerCase()));
  const waiting = [];
  for (const pc of data.machines) {
    const u = pc.online && pc.stats && pc.stats.user;
    if (u && !done.has(u.trim().toLowerCase())) waiting.push(`${esc(u)} <span class="muted">(${esc(pc.name)})</span>`);
  }
  const read = a.confirmed.map((c) => `<span title="${esc(new Date(c.at * 1000).toLocaleString())}">${esc(c.user)} <span class="muted">(${esc(c.computer || 'removed computer')})</span></span>`);
  $('annWho').innerHTML = `<b>Confirmed by ${read.length}</b>${read.length ? ': ' + read.join(', ') : ''}`
    + `<br><b>Not yet ${waiting.length}</b>${waiting.length ? ': ' + waiting.join(', ') : ''}`
    + '<br><small>Shown on Windows computers only.</small>';
}
function openAnnounce(change) {
  const m = change && data.announcement ? data.announcement.message : null;
  $('annT').value = m ? m.title : '';
  $('annX').value = m ? m.text : '';
  $('annS').value = m ? m.read_secs : 5;
  $('annAgain').classList.toggle('hidden', !m);
  const win = data.machines.filter((pc) => /windows/i.test(pc.os || ''));
  const people = new Set(win.filter((pc) => pc.online && pc.stats && pc.stats.user).map((pc) => pc.stats.user.trim().toLowerCase())).size;
  $('annGo').textContent = win.length ? `Show on ${win.length} Windows computer${win.length === 1 ? '' : 's'}` : 'Show on every Windows computer';
  $('annReach').textContent = win.length
    ? `${people ? people + (people === 1 ? ' person is' : ' people are') + ' signed in at them now' : 'Nobody is signed in at them now'}; others see it when they sign in. Computers with other systems don't show it.`
    : 'There are no Windows computers yet: nobody will see it until one is added.';
  annDlg.showModal();
}
async function sendAnnounce(e) {
  e.preventDefault();
  try {
    await api('POST', '/api/announcement', { title: $('annT').value, text: $('annX').value, read_secs: Number($('annS').value) });
    annDlg.close();
    toast('The message is on every computer');
    refresh();
  } catch (err) { toast(String(err.message || err), 'error'); }
}
async function stopAnnounce() {
  if (!confirm('Take the message away from every computer?')) return;
  try {
    await api('DELETE', '/api/announcement');
    toast('The message is gone from every computer');
    refresh();
  } catch (err) { toast(String(err.message || err), 'error'); }
}
