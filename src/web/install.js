// Install pages (`/install/{token}`, `/app`): this computer's system first
// in each section, a word for phones (nothing can be installed from there), and Copy
// buttons that say what happened.
(() => {
  const ua = navigator.userAgent || '';
  const phone = /Android|iPhone|iPad|iPod|Mobile/i.test(ua);
  const os = phone ? '' : /Windows/i.test(ua) ? 'windows' : /Linux|X11/i.test(ua) && !/Android/i.test(ua) ? 'linux' : '';
  const note = document.getElementById('phoneNote');
  if (note && phone) note.hidden = false;
  if (os) {
    document.querySelectorAll('[data-os]').forEach((card) => {
      const mine = card.dataset.os === os;
      card.classList.toggle('mine', mine);
      card.classList.toggle('other', !mine);
      // Before the first system of its section, below the section's heading.
      const first = card.parentElement.querySelector(':scope > [data-os]');
      if (mine && first !== card) card.parentElement.insertBefore(card, first);
    });
  }
  document.querySelectorAll('button[data-copy]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const code = document.getElementById(btn.dataset.copy);
      const say = (text) => {
        btn.textContent = text;
        clearTimeout(btn._t);
        btn._t = setTimeout(() => { btn.textContent = 'Copy'; }, 2000);
      };
      // Without HTTPS browsers have no clipboard for pages: select the text instead.
      const select = () => {
        const range = document.createRange();
        range.selectNodeContents(code);
        const sel = getSelection();
        sel.removeAllRanges();
        sel.addRange(range);
        say('Press Ctrl+C');
      };
      if (!navigator.clipboard) { select(); return; }
      navigator.clipboard.writeText(code.textContent).then(() => say('Copied'), select);
    });
  });
})();
