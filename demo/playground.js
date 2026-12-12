const samples = [
  'Let’s move the design review to Friday. I’ll send the updated mockups this afternoon.',
  'Please review the changes at https://github.com/Mani212005/Bolo and send me your feedback.',
  'Here’s the greeting function.\n\n```rust\nfn greet() {\n    println!("Hello!");\n}\n```',
];

const recognitionAPI = window.SpeechRecognition || window.webkitSpeechRecognition;
const sim = document.querySelector('#sim');
const live = document.querySelector('#live');
const choices = document.querySelectorAll('.choices button');
const desk = document.querySelector('.desk');
const transcript = document.querySelector('#transcript');
const start = document.querySelector('#start');
const action = document.querySelector('#action');
const message = document.querySelector('#status');
const clear = document.querySelector('#clear');
const copy = document.querySelector('[data-copy]');

let sample = 0;
let simulated = true;
let timer;
let mic;
let finishing = false;

function display(text) {
  transcript.textContent = text;
  transcript.scrollTop = transcript.scrollHeight;
  clear.disabled = copy.disabled = !text;
}

function update(status) {
  const active = Boolean(timer || mic);
  desk.classList.toggle('active', active);
  action.textContent = active ? 'Stop' : simulated ? 'Play example' : 'Start mic';
  start.disabled = finishing || (!simulated && !recognitionAPI);
  message.textContent = status;
}

function reset() {
  clearInterval(timer);
  timer = null;
  const previous = mic;
  mic = null;
  previous?.abort();
  finishing = false;
  display('');
  transcript.classList.toggle('code', simulated && sample === 2);
  update(simulated ? 'Ready to simulate' : recognitionAPI
    ? 'Start to request microphone access.'
    : 'This browser lacks speech recognition. Try Simulated mode.');
}

function selectMode(useSample) {
  if (simulated === useSample) return;
  simulated = useSample;
  sim.setAttribute('aria-pressed', String(simulated));
  live.setAttribute('aria-pressed', String(!simulated));
  document.querySelector('#examples').hidden = !simulated;
  document.querySelector('#privacy').hidden = simulated;
  reset();
}

sim.onclick = () => selectMode(true);
live.onclick = () => selectMode(false);
choices.forEach((choice, index) => {
  choice.onclick = () => {
    sample = index;
    choices.forEach(button => button.setAttribute('aria-pressed', String(button === choice)));
    reset();
  };
});

function simulate() {
  const words = samples[sample].match(/\S+\s*/g);
  let index = 0;
  timer = setInterval(() => {
    display(transcript.textContent + words[index++]);
    if (index === words.length) {
      clearInterval(timer);
      timer = null;
      update(['Example complete', 'Sample link inserted with Option + V', 'Simulated Markdown formatting'][sample]);
    }
  }, 185);
  update('Simulating dictation…');
}

const errors = {
  'not-allowed': 'Microphone access denied. Allow it in site settings or try Simulated mode.',
  'service-not-allowed': 'Speech recognition is blocked. Try Simulated mode.',
  'audio-capture': 'No microphone available. Check your input device or try Simulated mode.',
  'no-speech': 'No speech detected. Try again.',
  network: 'Speech service unavailable. Check your connection or try Simulated mode.',
};

function listen() {
  try {
    const session = new recognitionAPI();
    mic = session;
    session.lang = 'en-US';
    session.continuous = true;
    session.interimResults = true;
    session.onstart = () => {
      if (mic === session && !finishing) update('Listening…');
    };
    session.onresult = event => {
      if (mic !== session) return;
      const parts = Array.from(event.results, result => result[0].transcript.trim());
      display(parts.join(' '));
    };
    function finish(status) {
      if (mic !== session) return;
      mic = null;
      finishing = false;
      update(status);
    }
    session.onerror = event => finish(errors[event.error] || 'Speech recognition stopped. Try again or switch to Simulated.');
    session.onend = () => finish(transcript.textContent ? 'Dictation complete' : 'No speech detected. Try again.');
    update('Connecting to microphone…');
    session.start();
  } catch {
    mic = null;
    update('Could not start speech recognition. Try Simulated mode.');
  }
}

start.onclick = () => {
  if (timer) {
    clearInterval(timer);
    timer = null;
    update('Example stopped');
  } else if (mic) {
    finishing = true;
    update('Finishing dictation…');
    mic.stop();
  } else {
    display('');
    if (simulated) simulate();
    else listen();
  }
};
clear.onclick = reset;
window.addEventListener('pagehide', reset);
window.addEventListener('keydown', event => {
  if (event.ctrlKey && event.code === 'Space') {
    event.preventDefault();
    if (!event.repeat) start.click();
  }
});
