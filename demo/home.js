const dialog = document.querySelector('dialog');
const video = dialog.querySelector('video');

document.querySelector('#watch').onclick = () => {
  dialog.showModal();
  video.play().catch(() => {
    // A browser may require another tap on the native player.
    if (video.error) {
      video.hidden = true;
      dialog.querySelector('p').hidden = false;
    }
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
