// Uses the page as a person would and writes down what is wrong.
const el = (id) => document.getElementById(id);
const wait = (ms) => new Promise((done) => setTimeout(done, ms));
const type = (id, text) => {
  el(id).value = text;
  el(id).dispatchEvent(new Event("input", { bubbles: true }));
};
const flip = (id) => el(id).click();
const press = (label) => [...document.querySelectorAll("button")]
  .find((b) => b.textContent.trim() === label && b.offsetParent)?.click();
const padLabel = () => document.querySelector("#view-scratchpad .card").innerText;

const checks = {
  async typing_while_bolo_is_stopped_is_not_lost(expect) {
    document.querySelector('[data-tab="scratchpad"]').click();
    fake.up = false;
    type("scratchpadInput", "typed while stopped");
    await wait(4000);
    expect(!/^saved/im.test(padLabel()), "the label says saved: " + padLabel());
    expect(/not saved/i.test(padLabel()), "nothing says that the notes are not saved");
    expect(el("statusText").textContent !== "Ready", "the status still says Ready");
    fake.up = true;
    await wait(4000);
    expect(fake.files.scratchpad === "typed while stopped", "Bolo is back, but the notes never arrived");
    expect(/^saved/im.test(padLabel()), "the label does not say saved again");
    expect(el("statusText").textContent === "Ready", "the status does not say Ready again");
  },
  async an_older_page_does_not_erase_newer_notes(expect) {
    document.querySelector('[data-tab="scratchpad"]').click();
    fake.files.scratchpad = "a long note from another window";
    type("scratchpadInput", ".");
    await wait(2000);
    expect(fake.files.scratchpad.includes("a long note"), "the newer notes are gone");
    expect(el("scratchpadInput").value === ".", "what was typed here is gone");
    press("Keep both");
    await wait(2000);
    expect(/a long note from another window\s+\.$/.test(fake.files.scratchpad), "both texts are not kept: " + fake.files.scratchpad);
  },
  async an_older_page_shows_newer_notes(expect) {
    fake.files.scratchpad = "written elsewhere";
    await wait(3000);
    expect(el("scratchpadInput").value === "written elsewhere", "the page still shows the old notes");
  },
  async typing_survives_a_reload_of_the_page_state(expect) {
    type("scratchpadInput", "just typed");
    type("enhancePromptInput", "half a template");
    await loadState();
    await wait(2000);
    expect(el("scratchpadInput").value === "just typed", "the notes were replaced");
    expect(el("enhancePromptInput").value === "half a template", "the template was replaced");
  },
  async one_switch_saves_only_itself(expect) {
    fake.config.smart_code = false; // switched in another window
    flip("settingNotifications");
    await wait(500);
    expect(fake.config.notifications === false, "the switch was not saved");
    expect(fake.config.smart_code === false, "another window's setting was turned back");
    expect(fake.config.provider === "faster-whisper", "the engine became " + JSON.stringify(fake.config.provider));
  },
  async the_settings_in_use_are_shown(expect) {
    expect(el("settingProvider").value === "faster-whisper", "the engine shows as " + JSON.stringify(el("settingProvider").value));
    fake.config.model = "large-v3-turbo"; // set by hand, not in the page's list
    await loadState();
    expect(el("settingModel").value === "large-v3-turbo", "the model shows as " + JSON.stringify(el("settingModel").value));
  },
  async parakeet_says_what_comes_next_and_how_far_it_is(expect) {
    const offered = () => [...el("settingProvider").options].some((option) => option.value === "parakeet");
    expect(offered(), "it is not offered");
    expect(el("engineNote").hidden, "there is a note about an engine that is not in use");
    el("settingProvider").value = "parakeet";
    el("settingProvider").dispatchEvent(new Event("change"));
    await wait(500);
    expect(fake.config.provider === "parakeet", "it was not saved");
    expect(/install\.sh/.test(el("engineNote").innerText), "it says: " + el("engineNote").innerText);
    fake.config.engine_note = "Parakeet is being downloaded: 40 %.";
    await wait(2000);
    expect(/40 %/.test(el("engineNote").innerText), "it says: " + el("engineNote").innerText);
    fake.config.provider = "whisper";
    fake.config.parakeet_supported = false;
    await loadState();
    expect(!offered(), "it is offered where it cannot run");
    expect(el("engineNote").hidden, "the note stays");
  },
  async the_page_says_when_a_setting_applies(expect) {
    flip("settingNotifications");
    await wait(200);
    expect(/next start/.test(el("toast").textContent), "it says: " + el("toast").textContent);
    flip("settingSounds");
    await wait(200);
    expect(!/next start/.test(el("toast").textContent), "sounds apply at once, but it says: " + el("toast").textContent);
  },
  async a_refused_save_is_said_and_undone(expect) {
    fake.refuse = "no space left";
    flip("settingNotifications");
    await wait(200);
    expect(/^not saved.*no space left/i.test(el("toast").textContent), "a switch says: " + el("toast").textContent);
    expect(el("settingNotifications").checked, "the switch does not show what is saved");
    el("groqApiKeyInput").value = "gsk_test";
    el("saveGroqApiKeyBtn").click();
    await wait(200);
    expect(/^not saved/i.test(el("toast").textContent), "a key says: " + el("toast").textContent);
    expect(el("groqApiKeyInput").value === "gsk_test", "the key has to be typed again");
    el("newVocabInput").value = "Priya";
    el("addVocabBtn").click();
    await wait(200);
    expect(/^not saved/i.test(el("toast").textContent), "a word says: " + el("toast").textContent);
    expect(!el("vocabChips").textContent.includes("Priya"), "a word that is not saved is shown");
    expect(el("newVocabInput").value === "Priya", "the word has to be typed again");
  },
  async spelling_edits_preserve_other_words_and_new_input(expect) {
    fake.files.vocab += "\nPriya";
    el("vocabChips").querySelector(".chip-edit").click();
    expect(el("newVocabInput").value === "Groq", "the chip did not open for editing");
    el("newVocabInput").value = "Groq = grok";
    el("addVocabBtn").click();
    el("newVocabInput").value = "Next";
    await wait(500);
    expect(fake.files.vocab === "Groq = grok\nClaude\nPriya", "lost a spelling or another word");
    expect(el("newVocabInput").value === "Next", "the next word was erased");
  },
  async concurrent_spellings_are_not_overwritten(expect) {
    fake.files.vocab = "Groq = rock\nClaude";
    el("newVocabInput").value = "Groq = grok";
    for (let attempt = 0; attempt < 2; attempt++) {
      el("addVocabBtn").click();
      await wait(500);
      expect(fake.files.vocab === "Groq = rock\nClaude", "overwrote the other spelling");
      expect(el("newVocabInput").value === "Groq = grok", "lost the local spelling");
      expect(/^not saved/i.test(el("toast").textContent), "the conflict was hidden");
    }
  },
  async an_older_page_keeps_words_added_elsewhere(expect) {
    fake.files.vocab = "Groq\nClaude\nVercel";
    el("newVocabInput").value = "Priya";
    el("addVocabBtn").click();
    await wait(500);
    expect(fake.files.vocab === "Groq\nClaude\nVercel\nPriya", "the words are now " + JSON.stringify(fake.files.vocab));
    el("vocabChips").querySelector(".chip-remove").click(); // Groq
    await wait(500);
    expect(fake.files.vocab === "Claude\nVercel\nPriya", "after a removal: " + JSON.stringify(fake.files.vocab));
  },
};

window.addEventListener("load", async () => {
  const wrong = [];
  const say = (e) => wrong.push("error: " + (e.reason?.message || e.message));
  window.addEventListener("error", say);
  window.addEventListener("unhandledrejection", say);
  await wait(1500);
  try {
    await checks[CHECK]((right, why) => right || wrong.push(why));
  } catch (e) {
    wrong.push("error: " + e.message);
  }
  document.body.dataset.wrong = JSON.stringify(wrong);
});
