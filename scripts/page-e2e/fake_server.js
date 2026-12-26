// Stands in for Bolo's web server (src/web.rs) inside the page, so a test can
// stop it, make it refuse, or change its files as another window would.
const fake = {
  up: true,
  refuse: null,
  files: { scratchpad: "", vocab: "Groq\nClaude", "enhance-prompt": "" },
  config: {
    provider: "faster-whisper", model: "small.en", max_len: 1800000, sounds: true, notifications: true,
    smart_code: true, jev_enabled: true, jev_model: "jev-latest", jev_timeout_ms: 2500, paragraphs: true,
    list_cues: true, enhance_model: "llama-3.3-70b-versatile", pill_style: "small",
    pill_show_when_idle: true, pill_live_words: true, pill_supported: true, parakeet_supported: true,
  },
  configSaves: [],
};
const versionOf = (text) => {
  let sum = 7;
  for (const c of text) sum = (sum * 31 + c.codePointAt(0)) >>> 0;
  return "v" + sum;
};
window.fetch = async (url, opts = {}) => {
  await new Promise((done) => setTimeout(done, 5));
  if (!fake.up) throw new TypeError("Failed to fetch");
  const { pathname, searchParams } = new URL(url, "http://bolo");
  const path = pathname.replace("/api/", ""), method = opts.method || "GET";
  const answer = (value, status = 200) => new Response(
    typeof value === "string" ? value : JSON.stringify(value),
    { status, headers: { "content-type": typeof value === "string" ? "text/plain" : "application/json" } });
  if (method !== "GET" && fake.refuse) return answer(fake.refuse, 500);
  if (path === "poll") {
    return answer({ status: "idle", history_rev: "1", scratchpad_version: versionOf(fake.files.scratchpad), ...fake.config });
  }
  if (path === "state") {
    return answer({
      status: "idle", history: [], history_rev: "1", hotkeys: {}, models: [], ...fake.config,
      vocab: fake.files.vocab.split("\n"), scratchpad: fake.files.scratchpad, enhance_prompt: fake.files["enhance-prompt"],
      versions: Object.fromEntries(Object.entries(fake.files).map(([name, text]) => [name, versionOf(text)])),
    });
  }
  if (path === "config") {
    const change = JSON.parse(opts.body);
    fake.configSaves.push(change);
    Object.assign(fake.config, change);
    return answer({ ok: true, needs_restart: !("sounds" in change) });
  }
  if (method === "PUT" && path in fake.files) {
    // The server also refuses a save that names no version. Here it overwrites,
    // to show what a page does that never says what it read.
    const read = searchParams.get("version"), now = fake.files[path];
    if (read !== null && read !== versionOf(now) && now !== opts.body) {
      return answer({ error: "changed in another window", text: now, version: versionOf(now) }, 409);
    }
    fake.files[path] = opts.body;
    return answer({ ok: true, version: versionOf(opts.body) });
  }
  return answer("not found", 404);
};
