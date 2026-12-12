const dialog = document.querySelector('dialog');
const video = dialog.querySelector('video');
const fallback = dialog.querySelector('.fallback');

function showFallback() {
  video.hidden = true;
  fallback.hidden = false;
}

video.onerror = showFallback;

document.querySelector('#watch').onclick = () => {
  if (video.error) {
    video.hidden = false;
    fallback.hidden = true;
    video.load();
  }
  dialog.showModal();
  video.play().catch(() => {
    if (video.error) showFallback();
  });
};
dialog.onclose = () => video.pause();
dialog.onclick = event => {
  if (event.target === dialog) dialog.close();
};

for (const button of document.querySelectorAll('[data-cue]')) {
  const sound = new Audio('media/' + button.dataset.cue + '.wav');
  button.onclick = () => {
    sound.currentTime = 0;
    sound.play().catch(() => { button.textContent = 'Sound unavailable'; });
  };
}
