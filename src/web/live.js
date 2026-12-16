// Live numbers in the top bar of every admin page: how many sessions are open
// right now ("2 connected"), beside "Users" (Server-Sent Events from /api/events). Runs while
// the menu is shown, i.e. an administrator is signed in; the page's own script
// shows or hides the menu as people sign in and out.
(() => {
  const nav = document.getElementById('nav');
  const badge = document.getElementById('navConnected');
  if (!nav || !badge || !window.EventSource) return;
  let source = null;
  const stop = () => {
    if (source) source.close();
    source = null;
    badge.classList.add('hidden');
  };
  const start = () => {
    const token = localStorage.getItem('farlink_token') || '';
    if (source || !token) return;
    source = new EventSource('/api/events?token=' + encodeURIComponent(token));
    source.addEventListener('connected', (e) => {
      const n = parseInt(e.data, 10) || 0;
      badge.textContent = n + ' connected';
      badge.classList.toggle('on', n > 0);
      badge.title = n === 1 ? '1 connection open now (see Connected now)' : n + ' connections open now (see Connected now)';
      badge.classList.remove('hidden');
    });
    // A refused stream (signed out, no longer an administrator) is closed for
    // good by the browser; a dropped one it reopens by itself.
    source.onerror = () => { if (source && source.readyState === EventSource.CLOSED) stop(); };
  };
  const follow = () => (nav.classList.contains('hidden') ? stop() : start());
  new MutationObserver(follow).observe(nav, { attributes: true, attributeFilter: ['class'] });
  follow();
})();
