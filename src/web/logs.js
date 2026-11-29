// Installation and update logs (administrator): list, read, download one or all.
// `/logs#machine=<id>` shows only the logs of that computer.
const token = localStorage.getItem('farlink_token') || '';
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
let logs = [];
let shown = null;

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

function when(secs) {
  const d = new Date(secs * 1000);
  return d.toLocaleString(undefined, { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}

function isUpdate(l) { return String(l.id).startsWith('update-') && (l.sources || []).every((s) => s === 'update'); }

function result(l) {
  if (isUpdate(l)) {
    if (l.outcome === 'ok') return '<span class="tag ctrl" title="An update failed before; a later one worked">Update · fixed</span>';
    return '<span class="tag bad">Update failed</span>';
  }
  if (l.outcome === 'ok') return '<span class="tag ctrl">Installed</span>';
  if (l.outcome === 'failed') return '<span class="tag bad">Failed</span>';
  if (l.outcome === 'started') return '<span class="tag view" title="The installer started but never said how it ended (closed early?)">No result</span>';
  return '<span class="tag">Unknown</span>';
}

function record(l) {
  if (!l.machine_id) return '<span class="muted" title="The helper never connected to this server">none</span>';
  if (!l.machine_name) return '<span class="muted">removed</span>';
  return esc(l.machine_name);
}

function machineFilter() {
  const m = /machine=([^&]+)/.exec(location.hash);
  return m ? decodeURIComponent(m[1]) : '';
}

function render() {
  const machine = machineFilter();
  const q = $('lfilter').value.trim().toLowerCase();
  const rows = logs.filter((l) => (!machine || l.machine_id === machine)
    && (!q || [l.hostname, l.os, l.person, l.machine_name, l.outcome].some((f) => String(f || '').toLowerCase().includes(q))));
  const forTag = $('lfor');
  if (machine) {
    const name = (logs.find((l) => l.machine_id === machine) || {}).machine_name || 'one computer';
    forTag.innerHTML = 'Only ' + esc(name) + ' <a href="#" onclick="location.hash=\'\';return false">show all</a>';
    forTag.classList.remove('hidden');
  } else forTag.classList.add('hidden');
  $('lcount').textContent = rows.length === logs.length ? String(logs.length) : rows.length + ' of ' + logs.length;
  $('logs').innerHTML = rows.length ? rows.map((l) => `<tr>
      <td>${esc(when(l.started))}</td>
      <td>${esc(l.hostname || '—')}</td>
      <td class="muted">${esc(l.os || '—')}</td>
      <td>${l.person ? esc(l.person) : '<span class="muted">general</span>'}</td>
      <td>${result(l)}${l.truncated ? ' <span class="tag" title="Longer than the relay keeps: the end is missing">cut</span>' : ''}</td>
      <td>${record(l)}</td>
      <td style="white-space:nowrap"><button class="small" onclick="openLog('${esc(l.id)}')">View</button>
        <button class="small" onclick="downloadOne('${esc(l.id)}')">Download</button></td></tr>`).join('')
    : `<tr><td colspan="7" class="muted">${logs.length ? 'No log matches.' : 'No installations yet. Logs appear here as soon as someone runs an install link.'}</td></tr>`;
  $('lzip').disabled = !logs.length;
}

async function load() {
  try {
    const r = await get('/api/install-logs');
    logs = (await r.json()).logs || [];
    $('list').classList.remove('hidden');
    render();
  } catch (e) { if (e.message !== 'signed out') toast(e.message); }
}

async function openLog(id) {
  try {
    const r = await get('/api/install-logs/' + encodeURIComponent(id));
    const l = logs.find((x) => x.id === id) || {};
    shown = id;
    $('vtitle').textContent = (l.hostname || 'Installation') + ' · ' + when(l.started || 0);
    $('vtext').textContent = await r.text();
    $('viewer').classList.remove('hidden');
    $('viewer').scrollIntoView({ behavior: 'smooth' });
  } catch (e) { toast(e.message); }
}
function closeLog() { shown = null; $('viewer').classList.add('hidden'); }

function fileName(r, fallback) {
  const m = /filename="([^"]+)"/.exec(r.headers.get('content-disposition') || '');
  return m ? m[1] : fallback;
}
async function save(path, fallback) {
  try {
    const r = await get(path);
    const url = URL.createObjectURL(await r.blob());
    const a = document.createElement('a');
    a.href = url; a.download = fileName(r, fallback);
    document.body.append(a); a.click(); a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 10000);
  } catch (e) { toast(e.message); }
}
function downloadOne(id) { if (id) save('/api/install-logs/' + encodeURIComponent(id), 'install-log.txt'); }
function downloadAll() { save('/api/install-logs.zip', 'farlink-install-logs.zip'); }

window.addEventListener('hashchange', render);
if (token) load(); else $('signin').classList.remove('hidden');
setInterval(() => { if (token && !$('list').classList.contains('hidden')) load(); }, 10000);
