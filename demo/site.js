const root = document.documentElement;
try {
  root.dataset.theme = localStorage.getItem('bolo-theme') || 'dark';
} catch {
  root.dataset.theme = 'dark';
}

document.addEventListener('DOMContentLoaded', () => {
  const theme = document.querySelector('.theme');
  function labelTheme() {
    const next = root.dataset.theme === 'dark' ? 'light' : 'dark';
    theme.setAttribute('aria-label', 'Switch to ' + next + ' mode');
  }
  labelTheme();
  theme.onclick = () => {
    root.dataset.theme = root.dataset.theme === 'dark' ? 'light' : 'dark';
    labelTheme();
    try {
      localStorage.setItem('bolo-theme', root.dataset.theme);
    } catch {
      // Storage can be disabled in private browsing.
    }
  };

  const menu = document.querySelector('.menu');
  const nav = document.querySelector('nav');
  function showMenu(open) {
    menu.setAttribute('aria-expanded', String(open));
    nav.classList.toggle('open', open);
  }
  menu.onclick = () => {
    const opening = !nav.classList.contains('open');
    showMenu(opening);
    if (opening) nav.querySelector('a').focus();
  };
  document.addEventListener('focusin', event => {
    if (!nav.contains(event.target) && event.target !== menu) showMenu(false);
  });
  document.addEventListener('click', event => {
    if (!menu.contains(event.target)) showMenu(false);
  });
  document.addEventListener('keydown', event => {
    if (event.key === 'Escape' && nav.classList.contains('open')) {
      showMenu(false);
      menu.focus();
    }
  });

  for (const wave of document.querySelectorAll('.wave')) {
    const count = wave.closest('.badge') ? 5 : 31;
    for (let i = 0; i < count; i++) {
      const bar = document.createElement('i');
      const size = count === 5 ? [5, 11, 17, 10, 6][i] : 4 + 21 * Math.abs(Math.sin(i * .37) * Math.cos(i * 1.37));
      bar.style.height = size + 'px';
      bar.style.animationDelay = -i * .17 + 's';
      wave.append(bar);
    }
  }

  for (const button of document.querySelectorAll('[data-copy]')) {
    let reset;
    button.onclick = async () => {
      const target = document.getElementById(button.dataset.copy);
      try {
        await navigator.clipboard.writeText(target.textContent);
        button.textContent = 'Copied';
      } catch {
        window.getSelection()?.selectAllChildren(target);
        button.textContent = 'Copy manually';
      }
      clearTimeout(reset);
      reset = setTimeout(() => { button.textContent = 'Copy'; }, 2000);
    };
  }
});
