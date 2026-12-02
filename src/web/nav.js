// The top bar of the installation logs and audit log pages (the admin page's
// own script, admin.js, does the same there): who is signed in, the menu for
// administrators, and signing out.
(async () => {
  const token = localStorage.getItem('farlink_token') || '';
  if (!token) return;
  try {
    const r = await fetch('/api/overview', { headers: { Authorization: 'Bearer ' + token } });
    if (!r.ok) return;
    const ov = await r.json();
    document.getElementById('me').textContent = ov.user_name || '';
    document.getElementById('logout').classList.remove('hidden');
    document.getElementById('nav').classList.toggle('hidden', ov.role !== 'admin');
  } catch (e) { /* the page itself says what is wrong */ }
})();

async function logout() {
  const token = localStorage.getItem('farlink_token') || '';
  await fetch('/api/logout', { method: 'POST', headers: { Authorization: 'Bearer ' + token } }).catch(() => {});
  localStorage.removeItem('farlink_token');
  location.href = '/';
}
