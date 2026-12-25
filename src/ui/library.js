// Bolo Library page. Talks only to /api/library/* on the dashboard (which forwards
// to the library process). All prompt text is put in the page with textContent,
// never as HTML.
(() => {
  "use strict";
  const enc = new TextEncoder();
  const dec = new TextDecoder();
  const $ = (id) => document.getElementById(id);
  const main = $("main");

  const S = {
    view: "projects", // projects | project | inbox | search
    status: null,
    overview: null,
    names: {},
    hues: {},
    project: null,
    projectTab: "Timeline",
    direction: null,
    analysis: null,
    prd: null,
    inboxMode: "low",
    days: 30,
    queue: [], qi: 0, total: 0,
    clusters: [], missing: [],
    gold: { items: [], total: 0, done: 0 },
    q: "",
    expanded: new Set(),
    armedNoise: false,
    decided: 0,
    retry: null, poll: null, startedOnce: false,
  };

  // ---------- helpers ----------
  function h(tag, attrs, ...kids) {
    const el = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v === false || v == null) continue;
      if (k === "class") el.className = v;
      else if (k === "style") el.style.cssText = v;
      else if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
      else if (k === "dataset") Object.assign(el.dataset, v);
      else el.setAttribute(k, v === true ? "" : v);
    }
    for (const kid of kids.flat(Infinity)) {
      if (kid == null || kid === false) continue;
      el.append(kid.nodeType ? kid : document.createTextNode(String(kid)));
    }
    return el;
  }

  async function api(method, path, body) {
    try {
      const res = await fetch("/api/library/" + path, {
        method,
        headers: body ? { "Content-Type": "application/json" } : {},
        body: body ? JSON.stringify(body) : undefined,
        cache: "no-store",
      });
      let data = null;
      try { data = await res.json(); } catch (_) { /* empty body */ }
      return { status: res.status, data: data || {} };
    } catch (e) {
      return { status: 0, data: { state: "unavailable" } };
    }
  }

  // Hues come from a project's place in the sorted list (golden angle), so neighbours
  // never share a colour the way hashed names do, and a colour never changes when
  // activity reorders the cards.
  function hue(label) {
    if (label === "general") return 215;
    if (label === "noise" || label === "unfiled") return -1;
    const i = S.hues[label];
    if (i !== undefined) return (i * 137.508 + 20) % 360;
    let x = 7;
    for (const c of label) x = (x * 31 + c.charCodeAt(0)) >>> 0;
    return x % 360;
  }
  function color(label, a = 1) {
    const hh = hue(label);
    return hh < 0 ? `hsl(220 8% 52% / ${a})` : `hsl(${hh} 62% 58% / ${a})`;
  }
  function labelName(label) {
    if (label === "general") return "General";
    if (label === "noise") return "Noise";
    if (label === "unfiled") return "Unfiled";
    const id = label.replace(/^project:/, "");
    return S.names[label] || id;
  }
  function swatch(label) { return h("span", { class: "dot", style: `background:${color(label)}` }); }
  function pct(x) { return Math.round(x * 100) + "%"; }

  const dayFmt = new Intl.DateTimeFormat(undefined, { weekday: "short", month: "short", day: "numeric" });
  const clockFmt = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
  const fullFmt = new Intl.DateTimeFormat(undefined, { weekday: "short", month: "short", day: "numeric", year: "numeric", hour: "numeric", minute: "2-digit" });
  const D = (ts) => new Date(ts * 1000);
  function ago(ts) {
    if (!ts) return "never";
    const s = Math.max(0, Date.now() / 1000 - ts);
    if (s < 90) return "just now";
    if (s < 5400) return Math.round(s / 60) + " min ago";
    if (s < 86400 * 1.5) return Math.round(s / 3600) + " h ago";
    return Math.round(s / 86400) + " days ago";
  }
  function chapterWhen(a, b) {
    const da = dayFmt.format(D(a)), db = dayFmt.format(D(b));
    if (a === b) return `${da}, ${clockFmt.format(D(a))}`;
    return da === db ? `${da}, ${clockFmt.format(D(a))} to ${clockFmt.format(D(b))}` : `${da} to ${db}`;
  }

  let toastTimer = null;
  function toast(msg, opts = {}) {
    document.querySelector(".toast")?.remove();
    const el = h("div", { class: "toast" + (opts.error ? " err" : ""), role: "status" }, h("span", {}, msg),
      opts.undo ? h("button", { class: "btn", onclick: () => { el.remove(); undo(); } }, "Undo ", h("kbd", {}, "Z")) : null);
    document.body.append(el);
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.remove(), opts.error ? 6000 : 7000);
  }

  function setMain(...kids) { main.replaceChildren(...kids); main.scrollTop = 0; }

  // ---------- status, start-up and the unavailable / disabled states ----------
  function showBar(on) { $("bar").hidden = !on; }

  function showDisabled() {
    showBar(false);
    setMain(h("div", { class: "center" },
      h("h1", {}, "Prompt library"),
      h("p", { class: "sub" }, "Every dictation, sorted by project, kept on this Mac. It is off until you turn it on."),
      h("div", { class: "card" },
        h("b", {}, "To turn it on"),
        h("ol", {},
          h("li", {}, "In a terminal: ", h("code", {}, "bolo library enable")),
          h("li", {}, "Optional: under ", h("code", {}, "[library]"), " in config.toml set ", h("code", {}, 'registry = "/path/to/projects.md"')),
          h("li", {}, "Check it first: ", h("code", {}, "bolo library sync --dry-run")),
          h("li", {}, "Come back here and press Retry.")),
        h("div", { class: "row", style: "margin-top:14px" }, h("button", { class: "btn primary", onclick: boot }, "Retry")))));
  }

  function showStarting(state) {
    showBar(false);
    const slow = state === "unavailable";
    setMain(h("div", { class: "center" },
      slow ? null : h("div", { class: "spin" }),
      h("h1", {}, slow ? "Library unavailable" : "Starting the library…"),
      h("p", { class: "sub" }, slow
        ? "The library process did not answer in time. Dictation is not affected."
        : "The library runs as its own process, apart from dictation. It starts the first time you open this tab."),
      slow ? h("div", { class: "row", style: "justify-content:center;margin-top:14px" },
        h("button", { class: "btn primary", onclick: () => { S.startedOnce = false; boot(); } }, "Start it")) : null));
  }

  async function boot() {
    clearTimeout(S.retry);
    const r = await api("GET", "status");
    if (r.status === 200) { S.status = r.data; showBar(true); onReady(); return; }
    const state = r.data.state || "unavailable";
    if (state === "disabled") return showDisabled();
    showStarting(state);
    if (!S.startedOnce) { S.startedOnce = true; api("POST", "start"); }
    S.retry = setTimeout(boot, 1500);
  }

  function chipText() {
    const s = S.status;
    if (!s) return "";
    if (s.sync && s.sync.running) return "Syncing…";
    return `${s.prompts.toLocaleString()} prompts · synced ${ago(s.last_sync)}`;
  }

  async function refreshStatus() {
    const r = await api("GET", "status");
    if (r.status !== 200) { boot(); return false; }
    S.status = r.data;
    $("statusChip").textContent = chipText();
    $("syncBtn").disabled = !!(r.data.sync && r.data.sync.running);
    return true;
  }

  function pollWhileSyncing() {
    clearTimeout(S.poll);
    if (!S.status || !S.status.sync || !S.status.sync.running) return;
    S.poll = setTimeout(async () => {
      if (!(await refreshStatus())) return;
      if (S.status.sync.running) return pollWhileSyncing();
      if (S.status.sync.error) toast("Sync failed: " + S.status.sync.error, { error: true });
      else toast("Sync finished");
      await loadOverview();
      await refreshStory();
      render();
    }, 1500);
  }

  async function onReady() {
    $("statusChip").textContent = chipText();
    $("syncBtn").disabled = !!(S.status.sync && S.status.sync.running);
    await loadOverview();
    render();
    pollWhileSyncing();
  }

  async function loadOverview() {
    const r = await api("GET", "overview");
    if (r.status !== 200) return;
    S.overview = r.data;
    S.names = {};
    for (const p of r.data.projects) S.names["project:" + p.id] = p.name;
    S.hues = {};
    r.data.projects.map((p) => "project:" + p.id).sort().forEach((l, i) => { S.hues[l] = i; });
    const badge = $("inboxBadge");
    badge.textContent = r.data.review_recent > 99 ? "99+" : String(r.data.review_recent);
    badge.hidden = !r.data.review_recent;
  }

  $("syncBtn").onclick = async () => {
    $("syncBtn").disabled = true;
    const r = await api("POST", "sync", {});
    if (r.status !== 200) { toast("Could not start a sync", { error: true }); $("syncBtn").disabled = false; return; }
    await refreshStatus();
    pollWhileSyncing();
  };

  // ---------- rendering dispatcher ----------
  function render() {
    for (const t of document.querySelectorAll(".tab")) {
      t.classList.toggle("active", t.dataset.view === (S.view === "project" || S.view === "search" ? "projects" : S.view));
      t.setAttribute("aria-selected", String(t.classList.contains("active")));
    }
    if (S.view === "projects") renderProjects();
    else if (S.view === "project") renderProject();
    else if (S.view === "direction") renderDirection();
    else if (S.view === "inbox") renderInbox();
    else if (S.view === "search") renderSearch();
  }
  for (const t of document.querySelectorAll(".tab")) {
    t.onclick = () => {
      S.view = t.dataset.view;
      if (S.view === "inbox") loadInbox();
      else if (S.view === "direction") loadDirection();
      render();
    };
  }

  // ---------- projects ----------
  function sparkline(values) {
    const max = Math.max(1, ...values);
    const w = 5, gap = 2, hgt = 26;
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("class", "spark");
    svg.setAttribute("width", String(values.length * (w + gap) - gap));
    svg.setAttribute("height", String(hgt));
    svg.setAttribute("role", "img");
    svg.setAttribute("aria-label", "Prompts per week, last 12 weeks");
    values.forEach((v, i) => {
      const bh = v === 0 ? 2 : Math.max(3, Math.round((v / max) * hgt));
      const r = document.createElementNS("http://www.w3.org/2000/svg", "rect");
      r.setAttribute("x", String(i * (w + gap)));
      r.setAttribute("y", String(hgt - bh));
      r.setAttribute("width", String(w));
      r.setAttribute("height", String(bh));
      r.setAttribute("rx", "1.5");
      r.setAttribute("fill", v === 0 ? "rgba(255,255,255,0.12)" : "#38bdf8");
      svg.append(r);
    });
    return svg;
  }

  function renderProjects() {
    const o = S.overview;
    if (!o) return setMain(h("div", { class: "center" }, h("div", { class: "spin" })));
    if (o.prompts === 0 && o.projects.length === 0) {
      const running = S.status.sync && S.status.sync.running;
      return setMain(h("div", { class: "center" },
        h("h1", {}, running ? "Reading your dictations…" : "Nothing in the library yet"),
        h("p", { class: "sub" }, running ? "This takes a moment the first time." : "Press Sync now to read your Bolo history into the library."),
        running ? null : h("div", { class: "row", style: "justify-content:center;margin-top:14px" },
          h("button", { class: "btn primary", onclick: () => $("syncBtn").click() }, "Sync now"))));
    }
    const auto = o.segments ? pct(o.auto_accepted / o.segments) : "0%";
    const cards = o.projects.filter((p) => p.prompts > 0 || p.owner_created).map((p) =>
      h("button", { class: "pcard", onclick: () => openProject(p.id), "aria-label": `Open ${p.name}` },
        h("div", { class: "top" }, swatch("project:" + p.id), h("span", { class: "name" }, p.name),
          p.review ? h("span", { class: "badge", title: `${p.review} segments to check` }, p.review) : null),
        h("div", { class: "desc" }, p.description || " "),
        h("div", { class: "meta" },
          h("span", {}, `${p.prompts.toLocaleString()} prompts · ${p.words.toLocaleString()} words`, h("br"),
            p.last_ts ? "last " + ago(p.last_ts) : "no prompts yet"),
          sparkline(p.spark))));
    const quiet = o.projects.filter((p) => p.prompts === 0 && !p.owner_created);
    setMain(h("div", { class: "wrap" },
      h("h1", {}, "Projects"),
      h("p", { class: "sub" }, "Your dictations, sorted by project. Everything stays on this Mac."),
      h("div", { class: "stats" },
        stat(o.prompts.toLocaleString(), "prompts"),
        stat(o.segments.toLocaleString(), "segments"),
        stat(auto, "sorted with confidence"),
        stat(o.review_recent.toLocaleString(), "to check (30 days)"),
        stat(o.owner_labelled.toLocaleString(), "decided by you")),
      !S.status.registry_configured ? h("div", { class: "card", style: "margin-top:14px" },
        h("b", {}, "No project list is set up. "),
        h("span", { class: "sub" }, "Only projects you create here exist. To use a list, set "), h("code", {}, "registry"),
        h("span", { class: "sub" }, " under [library] in config.toml, then Sync now.")) : null,
      h("h2", {}, "Active"),
      h("div", { class: "grid" }, cards.length ? cards : h("p", { class: "muted" }, "No prompts have been sorted into a project yet. Try the Inbox.")),
      quiet.length ? h("h2", {}, "Quiet") : null,
      quiet.length ? h("div", { class: "row" }, quiet.map((p) =>
        h("button", { class: "opt", onclick: () => openProject(p.id) }, swatch("project:" + p.id), p.name))) : null,
      o.other.length ? h("h2", {}, "Not in a project") : null,
      o.other.length ? h("div", { class: "stats", style: "margin-top:0" }, o.other.map((p) => stat(p.prompts.toLocaleString(), p.name.toLowerCase()))) : null));
  }
  function stat(n, label) { return h("div", { class: "stat" }, h("b", {}, n), label); }

  // ---------- one project: chapters ----------
  async function loadDirection() {
    const r = await api("GET", "direction");
    S.direction = r.status === 200 ? r.data : { error: "Could not load activity." };
    if (S.view === "direction") renderDirection();
  }

  async function loadAnalysis() {
    const p = S.project;
    const r = await api("GET", "analysis/" + encodeURIComponent(p.project));
    if (S.project !== p) return;
    S.analysis = r.status === 200 ? r.data : { error: "Could not load the project story." };
    if (S.view === "project" && !["Timeline", "PRD"].includes(S.projectTab)) renderProject();
  }

  async function loadPrd() {
    const p = S.project;
    const r = await api("GET", "prd/" + encodeURIComponent(p.project));
    if (S.project !== p) return;
    S.prd = r.status === 200 ? r.data : { error: "Could not load the PRD." };
    if (S.view === "project" && S.projectTab === "PRD") renderProject();
  }

  async function refreshStory() {
    if (S.view === "direction") return loadDirection();
    if (S.view !== "project") return;
    const p = S.project;
    const r = await api("GET", "project/" + encodeURIComponent(p.project));
    if (r.status !== 200 || S.project !== p || S.view !== "project") return;
    S.project = r.data;
    S.analysis = null;
    S.prd = null;
    if (S.projectTab === "PRD") await loadPrd();
    else if (S.projectTab !== "Timeline") await loadAnalysis();
  }

  async function openProject(id) {
    const r = await api("GET", "project/" + encodeURIComponent(id));
    if (r.status !== 200) return toast("Could not open that project", { error: true });
    S.project = r.data;
    S.projectTab = "Timeline";
    S.analysis = null;
    S.prd = null;
    S.view = "project";
    render();
  }

  function renderProject() {
    const p = S.project;
    const chapters = [...p.chapters].reverse();
    setMain(h("div", { class: "wrap" },
      h("button", { class: "back", onclick: () => { S.view = "projects"; render(); } }, "← All projects"),
      h("div", { class: "row" }, swatch("project:" + p.project), h("h1", {}, p.name)),
      p.description ? h("p", { class: "sub" }, p.description) : null,
      h("p", { class: "muted", style: "margin-top:6px" }, `${p.prompts.toLocaleString()} prompts in ${p.chapters.length} chapters`),
      h("nav", { class: "modes story-nav", "aria-label": "Project views" },
        ["Timeline", "Topics", "Intent & drift", "Decisions", "Insights", "PRD"].map((tab) =>
          h("button", { class: "mode" + (S.projectTab === tab ? " active" : ""), "aria-pressed": String(S.projectTab === tab),
            onclick: () => {
              S.projectTab = tab;
              if (tab === "PRD") loadPrd();
              else if (tab !== "Timeline" && !S.analysis) loadAnalysis();
              renderProject();
            } }, tab))),
      projectBody(p, chapters)));
  }

  function chapterCard(c, p) {
    const key = p.project + ":" + c.seq;
    const open = S.expanded.has(key);
    return h("section", { class: "card chapter" },
      h("header", {},
        h("span", { class: "when" }, chapterWhen(c.start_ts, c.end_ts)),
        h("span", { class: "count" }, `${c.prompts} prompts · ${c.words.toLocaleString()} words`),
        c.closed ? null : h("span", { class: "tag open", title: "Still growing" }, "in progress")),
      c.summary.length
        ? h("div", { class: "picks" }, c.summary.map((s) => h("div", { class: "pick", onclick: () => openPrompt(s.prompt), title: "Open the full prompt" }, s.text)))
        : null,
      h("button", { class: "btn", onclick: () => { open ? S.expanded.delete(key) : S.expanded.add(key); renderProject(); } },
        open ? "Hide prompts" : `Show ${c.prompts} prompts`),
      open ? h("div", { class: "entries" }, c.entries.map((e) =>
        h("div", { class: "entry", onclick: () => openPrompt(e.prompt) },
          h("div", { class: "ts" }, clockFmt.format(D(e.ts)), h("br"), dayFmt.format(D(e.ts))),
          h("div", {}, h("div", { class: "tx" }, e.segments.map((s) => s.text).join(" ")),
            e.also.length ? h("div", { class: "also" }, "also touched: " + e.also.map((l) => labelName(l)).join(", ")) : null)))) : null);
  }

  function projectBody(p, chapters) {
    if (S.projectTab === "Timeline") {
      return chapters.length ? chapters.map((chapter) => chapterCard(chapter, p)) : empty("No prompts in this project.");
    }
    const a = S.analysis;
    if (S.projectTab === "PRD") return renderPrd(p);
    if (!a) return loading();
    if (a.error) return retryCard(a.error, loadAnalysis);
    if (S.projectTab === "Topics") {
      return a.topics.length ? h("div", { class: "story-grid" }, a.topics.map((topic) =>
        h("article", { class: "card story-card" },
          h("div", { class: "row" }, h("h3", {}, topic.name), h("span", { class: "tag" }, topic.status)),
          h("p", { class: "sub" }, `${topic.segments} prompts · ${chapterWhen(topic.first_ts, topic.last_ts)}`),
          topic.evidence.map(sourceQuote)))) : empty("No topics yet.");
    }
    if (S.projectTab === "Intent & drift") return renderIntent(a);
    if (S.projectTab === "Decisions") {
      return a.decisions.length ? h("div", { class: "story-stack" }, [...a.decisions].reverse().map((d) =>
        decisionCard(d, a.decisions))) : empty("No decisions found.");
    }
    return a.insights.length ? h("div", { class: "story-grid" }, a.insights.map(insightCard)) : empty("No insights for this project yet.");
  }

  function empty(text) { return h("p", { class: "sub story-gap" }, text); }
  function loading() { return h("div", { class: "story-gap", role: "status" }, h("div", { class: "spin" }), h("span", { class: "sr-only" }, "Loading")); }
  function retryCard(message, retry) {
    return h("div", { class: "card story-gap row" },
      h("span", {}, message), h("button", { class: "btn", onclick: retry }, "Retry"));
  }

  function sourceQuote(q) {
    return h("blockquote", { class: "source-quote" },
      h("div", {}, q.text),
      h("button", { class: "source-link", onclick: () => openPrompt(q.prompt), title: fullFmt.format(D(q.ts)) },
        `Open prompt · ${dayFmt.format(D(q.ts))}`));
  }

  function insightCard(i) {
    return h("article", { class: "card story-card" },
      h("h3", {}, i.title), h("p", { class: "sub" }, i.detail), h("p", { class: "story-suggestion" }, i.suggestion),
      i.evidence.length ? h("details", {}, h("summary", {}, "Evidence"), i.evidence.map(sourceQuote)) : null);
  }

  function renderIntent(a) {
    const snapshot = (title, data) => h("article", { class: "card story-card" },
      h("h3", {}, title),
      [["Purpose", data.purpose], ["Users", data.users], ["User value", data.value]].map(([label, quote]) =>
        h("div", { class: "intent-field" }, h("b", {}, label), quote ? sourceQuote(quote) : h("p", { class: "sub" }, "Not stated"))),
      [["In scope", data.in_scope], ["Out of scope", data.out_of_scope]].map(([label, quotes]) =>
        quotes.length ? h("details", {}, h("summary", {}, `${label} · ${quotes.length}`), quotes.map(sourceQuote)) : null));
    return h("div", { class: "story-stack" },
      h("div", { class: "story-grid" }, snapshot("Original intent", a.original), snapshot("Current intent", a.current)),
      a.drift.length ? driftChart(a.drift) : empty("No chapter text to compare."),
      a.changes.length ? h("section", {}, h("h2", {}, "Changes"), a.changes.map((change) =>
        h("article", { class: "card story-card story-gap" },
          h("h3", {}, `${change.field} · ${change.kind}`),
          h("p", { class: "sub" }, `Chapter ${change.chapter}`),
          sourceQuote(change.evidence),
          change.decision ? h("button", { class: "source-link", onclick: () => showDecision(change.decision) }, "View decision") : null))) : null);
  }

  function driftChart(points) {
    const canvas = h("canvas", { class: "drift-chart", width: 1280, height: 230,
      role: "img", "aria-label": "Chapter drift from the first two chapters. Exact values are in the chapter distances table." });
    const ctx = canvas.getContext("2d");
    const max = Math.max(1, ...points.map((p) => p.distance));
    const x = (i) => points.length === 1 ? 640 : 16 + i * 1248 / (points.length - 1);
    const y = (d) => 210 - d * 192 / max;
    ctx.strokeStyle = "#62697b";
    ctx.lineWidth = 1;
    for (const f of [0, 0.5, 1]) {
      ctx.beginPath(); ctx.moveTo(16, y(max * f)); ctx.lineTo(1264, y(max * f)); ctx.stroke();
    }
    ctx.beginPath();
    points.forEach((p, i) => i ? ctx.lineTo(x(i), y(p.distance)) : ctx.moveTo(x(i), y(p.distance)));
    ctx.strokeStyle = "#38bdf8"; ctx.lineWidth = 4; ctx.stroke();
    points.forEach((p, i) => {
      ctx.beginPath(); ctx.arc(x(i), y(p.distance), p.jump ? 8 : 5, 0, Math.PI * 2);
      ctx.fillStyle = p.jump ? "#f59e0b" : "#38bdf8"; ctx.fill();
    });
    return h("section", { class: "card story-card" },
      h("h3", {}, "Drift by chapter"),
      h("p", { class: "sub" }, "Distance from the first two chapters. Amber marks an increase of 0.20 or more."),
      canvas,
      h("details", {}, h("summary", {}, "Chapter distances"),
        table(["Chapter", "Date", "Distance", "Jump"], points.map((p) =>
          [p.chapter, dayFmt.format(D(p.end_ts)), p.distance.toFixed(2), p.jump ? "Yes" : ""]))));
  }

  function showDecision(id) {
    S.projectTab = "Decisions";
    renderProject();
    $(`decision-${id}`)?.scrollIntoView({ block: "center" });
  }

  function decisionCard(d, decisions) {
    const prior = decisions.find((entry) => entry.id === d.supersedes);
    const label = d.kind === "answer" ? "Firstmate · Recorded Captain’s Call answer" :
      ({add: "Added", change: "Changed", keep: "Kept", remove: "Removed", constraint: "Constraint", reverse: "Reversed"})[d.kind];
    return h("article", { class: "card story-card", id: `decision-${d.id}` },
      h("div", { class: "row" }, h("span", { class: "tag" }, label),
        d.ts == null ? null : h("span", { class: "sub" }, fullFmt.format(D(d.ts)))),
      d.evidence ? sourceQuote(d.evidence) : h("blockquote", { class: "source-quote" }, d.text),
      d.over ? h("div", { class: "intent-field" }, h("b", {}, "Instead of"), sourceQuote(d.over)) : null,
      d.reason.kind === "stated" ? h("div", { class: "intent-field" }, h("b", {}, "Stated reason"), sourceQuote(d.reason.value)) :
        d.reason.kind === "owner" ? h("div", { class: "intent-field" }, h("b", {}, "Reason added by you"), h("p", { class: "source-quote" }, d.reason.value)) :
          h("div", { class: "story-stack" }, h("p", { class: "unstated" }, "No reason stated."),
            d.followed_by ? h("div", { class: "intent-field" }, h("b", {}, "The next sentence"), sourceQuote(d.followed_by)) : null),
      d.note && d.reason.kind === "stated" ? h("div", { class: "intent-field" }, h("b", {}, "Your note"), h("p", { class: "source-quote" }, d.note)) : null,
      prior ? h("button", { class: "source-link", onclick: () => showDecision(prior.id) }, "View superseded decision") : null,
      h("div", { class: "row" },
        h("button", { class: "btn", onclick: () => noteDecision(d) }, d.note ? "Edit note" : "Note"),
        h("button", { class: "btn", onclick: async (event) => {
          event.currentTarget.disabled = true;
          if (await act({ type: "dismiss_decision", decision: d.id, origin: "browse" }, { said: "Decision dismissed" })) await loadAnalysis();
          else renderProject();
        } }, "Dismiss")));
  }

  function noteDecision(d) {
    const input = h("textarea", { id: "decision-note", rows: 4, required: true, maxlength: 2000 });
    input.value = d.note || "";
    const save = h("button", { class: "btn primary", type: "submit" }, "Save note");
    const form = h("form", { class: "body story-card", onsubmit: async (event) => {
      event.preventDefault();
      if (!input.value.trim()) return input.focus();
      save.disabled = true;
      if (await act({ type: "note_decision", decision: d.id, text: input.value, origin: "browse" })) {
        closeModal();
        await loadAnalysis();
      } else save.disabled = false;
    } },
      h("label", { for: input.id }, "Your note"),
      input, h("div", { class: "row" }, save, h("button", { class: "btn", type: "button", onclick: closeModal }, "Cancel")));
    openModal("Decision note", h("div", {}, h("header", {}, h("b", {}, "Decision note")), form));
    input.focus();
  }

  function renderPrd(p) {
    if (!S.prd) return loading();
    if (S.prd.error) return retryCard(S.prd.error, loadPrd);
    const markdown = S.prd.markdown;
    async function copy() {
      try {
        await navigator.clipboard.writeText(markdown);
        toast("PRD Markdown copied");
      } catch (_) {
        const input = h("textarea", { readonly: true, "aria-label": "PRD Markdown", rows: 10 });
        input.value = markdown;
        openModal("Copy PRD Markdown", h("div", {},
          h("header", {}, h("b", {}, "Copy PRD Markdown"), h("button", { class: "btn", onclick: closeModal }, "Close")),
          h("div", { class: "body" }, input)));
        input.select();
        if (document.execCommand("copy")) { closeModal(); toast("PRD Markdown copied"); }
      }
    }
    function download() {
      const url = URL.createObjectURL(new Blob([markdown], { type: "text/markdown;charset=utf-8" }));
      const link = h("a", { href: url, download: `${p.project}-prd.md` });
      document.body.append(link); link.click(); link.remove();
      setTimeout(() => URL.revokeObjectURL(url), 30_000);
    }
    return h("section", { class: "card story-card story-gap" },
      h("div", { class: "row" }, h("h3", {}, "PRD skeleton"),
        h("button", { class: "btn primary", onclick: copy }, "Copy Markdown"),
        h("button", { class: "btn", onclick: download }, "Download .md")),
      h("pre", { class: "prd-preview", tabindex: "0", "aria-label": "PRD Markdown preview" }, markdown));
  }

  function table(headers, rows) {
    return h("div", { class: "table-scroll", tabindex: "0" },
      h("table", {}, h("thead", {}, h("tr", {}, headers.map((name) => h("th", { scope: "col" }, name)))),
        h("tbody", {}, rows.map((row) => h("tr", {}, row.map((value, i) =>
          i === 0 ? h("th", { scope: "row" }, value) : h("td", {}, value)))))));
  }

  function directionShares(weeks) {
    const groups = {};
    for (const week of weeks) {
      for (const [label, time] of Object.entries(week.activity)) {
        const row = groups[label] ||= { attention: 0, speech: 0 };
        row.attention += time.attention_minutes;
        row.speech += time.speech_seconds;
      }
    }
    const total = Object.values(groups).reduce((sum, group) => sum + group.attention, 0);
    for (const group of Object.values(groups)) group.share = total ? group.attention / total : null;
    return groups;
  }

  function renderDirection() {
    const d = S.direction;
    if (!d) return setMain(loading());
    if (d.error) return setMain(h("div", { class: "wrap" }, retryCard(d.error, loadDirection)));
    const now = directionShares(d.weeks.slice(-1));
    const previous = directionShares(d.weeks.slice(-5, -1));
    const priority = new Map(d.priorities.map((p) => [`project:${p.project}`, p.source]));
    const labels = [...new Set([...Object.keys(now), ...Object.keys(previous), ...priority.keys()])]
      .sort((a, b) => (now[b]?.attention || 0) - (now[a]?.attention || 0) || labelName(a).localeCompare(labelName(b)));
    const share = (v, total) => v?.share != null ? pct(v.share) : total ? "0%" : "–";
    const thisWeek = Object.values(now).some((v) => v.share != null);
    const priorWeeks = Object.values(previous).some((v) => v.share != null);
    const mins = (n) => Math.round(n || 0) + " min";
    const speech = (seconds = 0) => seconds < 60 ? `${Math.round(seconds)} sec` : mins(seconds / 60);
    const rate = (n, total) => total ? pct(n / total) : "–";
    const rows = labels.map((label) => {
      const project = label.startsWith("project:");
      const name = h("div", { class: "row" }, swatch(label),
        project ? h("button", { class: "source-link", onclick: () => openProject(label.slice(8)) }, labelName(label)) : labelName(label));
      return [name, h("div", { class: "attention-cell" },
        h("span", { class: "attention-bar", "aria-hidden": "true" },
          h("i", { style: `width:${(now[label]?.share || 0) * 100}%;background:${color(label)}` })),
        share(now[label], thisWeek)),
      share(previous[label], priorWeeks), mins(now[label]?.attention), speech(now[label]?.speech), priority.get(label) || "–"];
    });
    const weekly = h("div", {});
    const weeklyLabels = [...new Set(d.weeks.flatMap((week) => Object.keys(week.activity)))];
    weeklyLabels.sort((a, b) => (now[b]?.attention || 0) - (now[a]?.attention || 0) || labelName(a).localeCompare(labelName(b)));
    function showWeekly(label) {
      weekly.replaceChildren(table(["Week of", "Attention", "Attention share", "Speech"],
        [...d.weeks].reverse().map((w) => {
          const groups = directionShares([w]);
          return [w.start, mins(groups[label]?.attention),
            share(groups[label], Object.values(groups).some((group) => group.share != null)),
            speech(groups[label]?.speech)];
        })));
    }
    if (weeklyLabels.length) showWeekly(weeklyLabels[0]);
    setMain(h("div", { class: "wrap" },
      h("h1", {}, "Direction"),
      h("h2", {}, "Attention by project"),
      h("section", { class: "card story-card" }, rows.length ? table(
        ["Project", "This week", "Prior 4 weeks", "Attention", "Speech", "Priority source"], rows) : empty("No activity yet."),
        h("p", { class: "sub" }, "Attention uses gaps between prompts in the same session, capped at 30 minutes. Speech uses recorded duration."),
        weeklyLabels.length ? h("details", {}, h("summary", {}, "Weekly attention"),
          h("div", { class: "row week-picker" }, h("label", { for: "activity-project" }, "Project"),
            h("select", { id: "activity-project", onchange: (e) => showWeekly(e.currentTarget.value) },
              weeklyLabels.map((label) => h("option", { value: label }, labelName(label))))), weekly) : null),
      d.insights.length ? h("section", {}, h("h2", {}, "Insights"), h("div", { class: "story-grid" }, d.insights.map(insightCard))) : null,
      h("h2", {}, "Prompting trends"),
      h("section", { class: "card" }, table(["Week of", "Prompts", "Median words", "Multiple projects", "Named project", "Stated reasons", "Corrections"],
        [...d.weeks].reverse().map((w) => [w.start, w.prompts, w.prompts ? w.median_words : "–",
          rate(w.multi_project, w.prompts), rate(w.named_project, w.prompts), rate(w.stated_reasons, w.decisions), rate(w.corrections, w.prompts)]))),
      h("h2", {}, "Recent sessions"),
      h("div", { class: "story-stack" }, d.sessions.length ? d.sessions.map((s) =>
        h("details", { class: "card session" }, h("summary", {}, chapterWhen(s.start_ts, s.end_ts),
          h("span", { class: "sub" }, ` · ${s.prompts} ${s.prompts === 1 ? "prompt" : "prompts"}`)),
        table(["Project", "Attention", "Speech"], Object.entries(s.activity).map(([label, time]) =>
          [labelName(label), mins(time.attention_minutes), speech(time.speech_seconds)])),
        s.first_prompt ? sourceQuote(s.first_prompt) : null)) : empty("No recent sessions."))));
  }

  // ---------- the prompt view (modal) ----------
  let modalStack = [];
  function closeModal() {
    const m = modalStack.pop();
    if (m) { m.el.remove(); m.onclose && m.onclose(); }
  }
  function openModal(title, body, onclose) {
    const el = h("div", { class: "scrim", onmousedown: (e) => { if (e.target === el) closeModal(); } },
      h("div", { class: "sheet", role: "dialog", "aria-modal": "true", "aria-label": title }, body));
    document.body.append(el);
    modalStack.push({ el, onclose });
    return el;
  }

  async function openPrompt(id, after) {
    const r = await api("GET", "prompt/" + id);
    if (r.status !== 200) return toast("That prompt is not in the library any more", { error: true });
    drawPrompt(r.data, after);
  }

  function pieces(v) {
    const bytes = enc.encode(v.text);
    const out = [];
    let at = 0;
    const segs = [...v.segments].sort((a, b) => a.start - b.start);
    for (const s of segs) {
      if (s.start > at) out.push({ b0: at, text: dec.decode(bytes.subarray(at, s.start)) });
      out.push({ b0: s.start, text: dec.decode(bytes.subarray(s.start, s.end)), seg: s });
      at = s.end;
    }
    if (at < bytes.length) out.push({ b0: at, text: dec.decode(bytes.subarray(at)) });
    return out;
  }

  function drawPrompt(v, after) {
    document.querySelectorAll(".scrim[data-prompt]").forEach((e) => e.remove());
    modalStack = modalStack.filter((m) => !m.el.dataset.prompt);
    const used = [...new Set(v.segments.map((s) => s.label))];
    const importedFrom = v.source?.startsWith("import:") ? ` · ${v.source.slice("import:".length)}` : "";
    const text = h("div", { class: "ptext", id: "ptext" }, pieces(v).map((p) => {
      if (!p.seg) return h("span", { dataset: { b0: p.b0 } }, p.text);
      const s = p.seg;
      return h("span", {
        class: "seg" + (s.needs_review ? " review" : ""),
        dataset: { b0: p.b0 },
        style: `background:${color(s.label, 0.16)};border-bottom-color:${s.needs_review ? "" : color(s.label, 0.7)}`,
        title: `${labelName(s.label)} · ${s.owner_action ? "you labelled this" : pct(s.confidence)}${s.why.length ? "\n" + s.why.join("\n") : ""}`,
        onclick: () => { if (!String(getSelection())) relabel(v, s.start, s.end, after); },
      }, p.text);
    }));
    const forget = h("button", { class: "btn danger", onclick: () => confirmForget(v, forget, after) }, "Forget this prompt");
    const hint = h("p", { class: "muted", style: "margin-top:14px;font-size:12.5px;line-height:1.6" },
      "Click a coloured part to give it a label. Select any words to label just those. Dotted underline means the library is unsure.",
      v.redacted ? " Some text was dropped because you marked it Noise." : "");
    const el = openModal("Prompt", [
      h("header", {},
        h("div", {}, h("b", {}, fullFmt.format(D(v.ts))), h("span", { class: "muted" }, `  · ${v.kind}${v.duration_s ? ` · ${Math.round(v.duration_s)} s` : ""}${importedFrom}`)),
        h("button", { class: "btn", onclick: closeModal, "aria-label": "Close" }, "Close ", h("kbd", {}, "Esc"))),
      h("div", { class: "body" },
        h("div", { class: "legend" }, used.map((l) => h("span", { class: "opt" }, swatch(l), labelName(l)))),
        text, hint, h("div", { class: "row", style: "margin-top:16px" }, forget)),
    ], after && after.onclose);
    el.dataset.prompt = v.id;
    $("ptext").addEventListener("mouseup", () => selectionLabel(v, after));
  }

  function confirmForget(v, btn, after) {
    if (btn.dataset.armed) {
      api("POST", "action", { type: "forget", prompt: v.id, origin: "browse" }).then(async (r) => {
        if (r.status !== 200) return toast(r.data.error || "Could not forget it", { error: true });
        closeModal();
        toast("Forgotten. Its text is gone from the library.");
        await afterChange(after);
      });
    } else {
      btn.dataset.armed = "1";
      btn.textContent = "Click again to erase it for good";
    }
  }

  // Maps a point in the rendered prompt back to a byte offset in the stored text.
  function byteAt(node, off) {
    let el = node.nodeType === 3 ? node.parentElement : node;
    if (!el || !el.closest) return null;
    const holder = el.closest("[data-b0]");
    if (!holder) return null;
    const base = Number(holder.dataset.b0);
    if (node.nodeType !== 3) return base + (off > 0 ? enc.encode(holder.textContent).length : 0);
    return base + enc.encode(node.data.slice(0, off)).length;
  }

  function selectionLabel(v, after) {
    const sel = getSelection();
    if (!sel || sel.isCollapsed || !sel.rangeCount) return;
    const r = sel.getRangeAt(0);
    const root = $("ptext");
    if (!root.contains(r.startContainer) || !root.contains(r.endContainer)) return;
    let a = byteAt(r.startContainer, r.startOffset), b = byteAt(r.endContainer, r.endOffset);
    if (a == null || b == null || a === b) return;
    if (a > b) [a, b] = [b, a];
    const bytes = enc.encode(v.text);
    // trim whitespace at the edges so the span is the words themselves
    while (a < b && bytes[a] <= 32) a++;
    while (b > a && bytes[b - 1] <= 32) b--;
    if (a >= b) return;
    sel.removeAllRanges();
    relabel(v, a, b, after);
  }

  function relabel(v, start, end, after) {
    openPicker({
      title: `Label: “${dec.decode(enc.encode(v.text).subarray(start, end)).slice(0, 80)}”`,
      onPick: async (label) => {
        const res = await act({ type: "assign", prompt: v.id, start, end, label, origin: "browse" });
        if (!res) return;
        const r = await api("GET", "prompt/" + v.id);
        if (r.status === 200) drawPrompt(r.data, after);
        await afterChange(after);
      },
    });
  }

  async function afterChange(after) {
    await loadOverview();
    if (after && after.refresh) await after.refresh();
    if (S.view === "project" || S.view === "direction") await refreshStory();
    if (["projects", "project", "direction"].includes(S.view)) render();
  }

  // ---------- label picker ----------
  function openPicker({ title, onPick }) {
    let q = "", sel = 0, armed = false;
    const o = S.overview || { projects: [] };
    const base = [...o.projects].sort((a, b) => (b.last_ts || 0) - (a.last_ts || 0));
    const input = h("input", { type: "text", placeholder: "Type a project, or a new name", autocomplete: "off", spellcheck: "false", "aria-label": "Label" });
    const list = h("ul", { role: "listbox" });
    const choose = async (opt) => {
      if (opt.kind === "noise" && !armed) { armed = true; draw(); return; }
      closeModal();
      let label = opt.label;
      if (opt.kind === "create") {
        const name = opt.name;
        const r = await api("POST", "action", { type: "create_project", name, description: "", origin: "browse" });
        if (r.status !== 200) return toast(r.data.error || "Could not create it", { error: true });
        await loadOverview();
        const made = S.overview.projects.find((p) => p.name === name);
        if (!made) return toast("Created, but could not find it", { error: true });
        label = "project:" + made.id;
      }
      await onPick(label);
    };
    function options() {
      const needle = q.trim().toLowerCase();
      const out = [];
      const fixed = [{ kind: "general", label: "general", name: "General", hint: "not about one project" },
                     { kind: "noise", label: "noise", name: "Noise", hint: "drops this text for good" }];
      for (const f of fixed) if (!needle || f.name.toLowerCase().includes(needle)) out.push(f);
      for (const p of base) if (!needle || p.name.toLowerCase().includes(needle) || p.id.includes(needle)) out.push({ kind: "project", label: "project:" + p.id, name: p.name, hint: p.description });
      if (needle && !base.some((p) => p.name.toLowerCase() === needle)) out.push({ kind: "create", name: q.trim(), hint: "new project" });
      return out;
    }
    function draw() {
      const opts = options();
      sel = Math.min(sel, Math.max(0, opts.length - 1));
      list.replaceChildren(...opts.map((opt, i) => {
        const text = opt.kind === "create" ? `Create “${opt.name}”` : opt.name;
        const hint = opt.kind === "noise" && armed ? "press Enter again to drop the text" : opt.hint;
        return h("li", { class: i === sel ? "sel" : "", role: "option", "aria-selected": String(i === sel), onclick: () => choose(opt) },
          opt.kind === "create" ? h("span", { class: "dot", style: "background:var(--accent)" }) : swatch(opt.label || "general"),
          h("span", {}, text), hint ? h("span", { class: "muted", style: "margin-left:auto;font-size:12px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;max-width:50%" }, hint) : null);
      }));
      list._opts = opts;
    }
    input.addEventListener("input", () => { q = input.value; sel = 0; armed = false; draw(); });
    input.addEventListener("keydown", (e) => {
      const n = (list._opts || []).length;
      if (e.key === "ArrowDown") { sel = (sel + 1) % n; armed = false; draw(); e.preventDefault(); }
      else if (e.key === "ArrowUp") { sel = (sel - 1 + n) % n; armed = false; draw(); e.preventDefault(); }
      else if (e.key === "Enter") { const opt = (list._opts || [])[sel]; if (opt) choose(opt); e.preventDefault(); }
      e.stopPropagation();
      if (e.key === "Escape") closeModal();
    });
    const el = openModal(title, h("div", { class: "body palette" }, h("div", { class: "muted", style: "font-size:12.5px;margin-bottom:8px" }, title), input, list));
    el.querySelector(".sheet").style.maxWidth = "520px";
    draw();
    input.focus();
  }

  // ---------- actions ----------
  async function act(body, opts = {}) {
    const r = await api("POST", "action", body);
    if (r.status !== 200) { toast(r.data.error || "That did not work", { error: true }); return null; }
    const d = r.data;
    const bits = [opts.said || "Saved"];
    if (d.moved) bits.push(`${d.moved} other ${d.moved === 1 ? "segment" : "segments"} changed`);
    if (d.note) bits.push(d.note.replace(/\.$/, ""));
    // text that was dropped does not come back, so there is nothing honest to undo
    toast(bits.join(". ") + ".", { undo: !opts.noUndo && !d.note });
    return d;
  }

  async function undo() {
    const r = await api("POST", "action", { type: "undo", origin: "browse" });
    if (r.status !== 200) return toast(r.data.error || "Nothing to undo", { error: true });
    toast("Undone");
    await loadOverview();
    if (S.view === "inbox") await loadInbox();
    else { await refreshStory(); render(); }
  }

  // ---------- inbox ----------
  async function loadInbox() {
    const m = S.inboxMode;
    S.armedNoise = false;
    if (m === "low") {
      const r = await api("GET", `inbox?mode=low&days=${S.days}&limit=100`);
      if (r.status === 200) { S.queue = r.data.items; S.total = r.data.total; S.qi = 0; }
    } else if (m === "candidates") {
      const r = await api("GET", "inbox?mode=candidates&limit=40");
      if (r.status === 200) { S.clusters = r.data.clusters; S.missing = r.data.missing || []; }
    } else {
      const r = await api("GET", "inbox?mode=gold&limit=200");
      if (r.status === 200) { S.gold = { items: r.data.items, total: r.data.total, done: r.data.done }; S.goldView = null; }
    }
    render();
  }

  function renderInbox() {
    const modes = [["low", "Check"], ["candidates", "New projects"], ["gold", "Gold"]];
    const head = h("div", { class: "wrap" },
      h("h1", {}, "Inbox"),
      h("p", { class: "sub" }, "Where the library is unsure. Each answer teaches it and is kept as your decision."),
      h("div", { class: "modes", style: "margin-top:14px" },
        modes.map(([k, name]) => h("button", { class: "mode" + (S.inboxMode === k ? " active" : ""), onclick: () => { S.inboxMode = k; loadInbox(); } }, name)),
        S.inboxMode === "low" ? h("span", { class: "muted", style: "margin-left:8px" }, "show:") : null,
        S.inboxMode === "low" ? [["30", "30 days"], ["90", "90 days"], ["36500", "everything"]].map(([d, name]) =>
          h("button", { class: "mode" + (String(S.days) === d ? " active" : ""), onclick: () => { S.days = Number(d); loadInbox(); } }, name)) : null),
      S.inboxMode === "low" ? inboxLow() : S.inboxMode === "candidates" ? inboxCandidates() : inboxGold());
    setMain(head);
  }

  function projectShortcuts() {
    const o = S.overview ? S.overview.projects : [];
    return [...o].filter((p) => p.prompts > 0).sort((a, b) => (b.last_ts || 0) - (a.last_ts || 0)).slice(0, 8);
  }

  function inboxLow() {
    const item = S.queue[S.qi];
    if (!item) {
      return h("div", { class: "card", style: "text-align:center;padding:40px 18px" },
        h("h1", {}, "All clear"),
        h("p", { class: "sub" }, S.total ? "That was the batch. Reload for more." : "Nothing here needs a look in this time range."),
        S.total ? h("div", { class: "row", style: "justify-content:center;margin-top:14px" }, h("button", { class: "btn primary", onclick: loadInbox }, "Load more")) : null);
    }
    const shortcuts = projectShortcuts();
    const sugg = item.label;
    const suggName = labelName(sugg);
    const ru = item.runner_up;
    return h("div", {},
      h("div", { class: "progress" }, h("i", { style: `width:${S.decided + S.total ? Math.round((S.decided / (S.decided + S.total)) * 100) : 0}%` })),
      h("div", { class: "card" },
        h("div", { class: "row muted", style: "font-size:12px" }, h("span", {}, `${S.qi + 1} of ${S.queue.length}${S.total > S.queue.length ? ` (${S.total} in all)` : ""}`), h("span", {}, "·"), h("span", {}, fullFmt.format(D(item.ts)))),
        h("div", { class: "quote" }, item.text),
        h("div", { class: "suggest" },
          sugg === "unfiled" ? h("span", { class: "why" }, "No guess for this one.") : [
            h("span", { class: "muted" }, "Looks like"), h("span", { class: "opt sel" }, swatch(sugg), suggName),
            h("span", { class: "conf" }, pct(item.confidence)),
            ru ? [h("span", { class: "muted" }, "or"), h("span", { class: "opt" }, swatch(ru[0]), labelName(ru[0]), h("kbd", {}, "R"))] : null],
          item.why.length ? h("span", { class: "why" }, item.why.join(" · ")) : null),
        h("div", { class: "picker-row" },
          sugg !== "unfiled" ? h("button", { class: "opt sel", onclick: () => decide(sugg) }, h("kbd", {}, "↵"), "Yes, " + suggName) : null,
          shortcuts.map((p, i) => h("button", { class: "opt", onclick: () => decide("project:" + p.id) }, h("kbd", {}, String(i + 1)), swatch("project:" + p.id), p.name)),
          h("button", { class: "opt", onclick: () => decide("general") }, h("kbd", {}, "G"), "General"),
          h("button", { class: "opt", onclick: () => decide("noise") }, h("kbd", {}, "N"), S.armedNoise ? "Press N again to drop the text" : "Noise"),
          h("button", { class: "opt", onclick: pickOther }, h("kbd", {}, "L"), "Other…")),
        h("div", { class: "keys" },
          h("span", {}, h("kbd", {}, "S"), "skip"), h("span", {}, h("kbd", {}, "P"), "whole prompt"),
          h("span", {}, h("kbd", {}, "Z"), "undo"), h("span", {}, h("kbd", {}, "⌘K"), "search"))));
  }

  async function decide(label) {
    const item = S.queue[S.qi];
    if (!item) return;
    if (label === "noise" && !S.armedNoise) { S.armedNoise = true; renderInbox(); return; }
    S.armedNoise = false;
    const d = await act({ type: "assign", prompt: item.prompt, start: item.start, end: item.end, label, origin: "inbox" },
      { said: `Labelled ${labelName(label)}` });
    if (!d) return;
    S.queue.splice(S.qi, 1);
    S.total = Math.max(0, S.total - 1);
    S.decided += 1;
    if (S.qi >= S.queue.length) S.qi = Math.max(0, S.queue.length - 1);
    loadOverview();
    renderInbox();
  }
  function pickOther() {
    const item = S.queue[S.qi];
    if (!item) return;
    openPicker({ title: "Label this as", onPick: (label) => decide(label) });
  }
  function skip() { if (S.qi < S.queue.length - 1) { S.qi++; S.armedNoise = false; renderInbox(); } }

  function inboxCandidates() {
    const missing = S.missing.length ? h("div", { class: "card", style: "margin-bottom:12px" },
      h("b", {}, "Projects you used that are not in the list now"),
      h("p", { class: "sub" }, S.missing.map((m) => `${m.project} (${m.pins})`).join(", "))) : null;
    if (!S.clusters.length) {
      return h("div", {}, missing, h("div", { class: "card", style: "text-align:center;padding:36px 18px" },
        h("h1", {}, "Nothing new to name"),
        h("p", { class: "sub" }, "When many unsorted prompts are about the same thing, they show up here as a group you can name.")));
    }
    return h("div", {}, missing, S.clusters.map((c) => clusterCard(c)));
  }

  function clusterCard(c) {
    const members = c.items.map((i) => ({ prompt: i.prompt, start: i.start, end: i.end }));
    const nameInput = h("input", { type: "text", value: c.name_hint, "aria-label": "Project name", style: "background:rgba(255,255,255,0.05);border:1px solid var(--card-border);border-radius:8px;padding:6px 10px;min-width:200px" });
    return h("div", { class: "card cluster" },
      h("div", { class: "row" }, h("b", {}, `${c.size} prompts about “${c.name_hint}”`), h("span", { class: "muted" }, `over ${c.days} ${c.days === 1 ? "day" : "days"}`)),
      h("div", { class: "items" }, c.items.slice(0, 4).map((i) => h("div", { class: "item" }, i.text.length > 220 ? i.text.slice(0, 220) + "…" : i.text))),
      h("div", { class: "row" },
        nameInput,
        h("button", { class: "btn primary", onclick: async () => {
          const name = nameInput.value.trim();
          if (!name) return;
          const made = await act({ type: "create_project", name, description: "", origin: "inbox" }, { said: "Created " + name, noUndo: true });
          if (!made) return;
          await loadOverview();
          const p = S.overview.projects.find((x) => x.name === name);
          if (!p) return;
          await act({ type: "assign_cluster", members, label: "project:" + p.id, origin: "inbox" }, { said: `Moved ${members.length} to ${name}` });
          await loadOverview(); loadInbox();
        } }, "New project"),
        h("button", { class: "btn", onclick: () => openPicker({ title: "Add these to", onPick: async (label) => {
          const d = await act({ type: "assign_cluster", members, label, origin: "inbox" }, { said: `Moved ${members.length} to ${labelName(label)}` });
          if (d) { await loadOverview(); loadInbox(); }
        } }) }, "Add to existing…"),
        h("button", { class: "btn", title: "Everyday talk, not about one project", onclick: async () => {
          const d = await act({ type: "assign_cluster", members, label: "general", origin: "inbox" }, { said: `Marked ${members.length} as General` });
          if (d) { await loadOverview(); loadInbox(); }
        } }, "It is General"),
        h("button", { class: "btn", onclick: () => { S.clusters = S.clusters.filter((x) => x !== c); renderInbox(); } }, "Not now")));
  }

  // Gold mode: whole prompts, to build the set the labeller is measured against.
  function inboxGold() {
    const g = S.gold;
    const pctDone = g.total ? Math.round((g.done / g.total) * 100) : 0;
    const bar = h("div", {}, h("div", { class: "row" }, h("b", {}, `${g.done} of ${g.total} prompts labelled`),
      h("span", { class: "muted" }, "Label a few whole prompts so the library can be measured. Aim for 150.")),
      h("div", { class: "progress" }, h("i", { style: `width:${pctDone}%` })));
    if (!g.items.length) return h("div", {}, bar, h("div", { class: "card", style: "text-align:center;padding:30px" }, h("h1", {}, g.total ? "Gold set complete" : "Not enough prompts yet"),
      h("p", { class: "sub" }, g.total ? "Run bolo library eval to see how it scores." : "A sample is drawn once there are at least 20 prompts.")));
    const cur = g.items[0];
    const holder = h("div", { class: "card", id: "goldCard" }, h("div", { class: "spin" }));
    api("GET", "prompt/" + cur.prompt).then((r) => { if (r.status === 200) drawGold(holder, r.data); else { g.items.shift(); renderInbox(); } });
    return h("div", {}, bar, holder);
  }

  function drawGold(holder, v) {
    const rows = [...v.segments].sort((a, b) => a.start - b.start).map((s) => {
      const label = h("span", { class: "opt", style: "cursor:pointer", title: "Change", onclick: () => openPicker({ title: "Label this as", onPick: async (l) => {
        const d = await act({ type: "assign", prompt: v.id, start: s.start, end: s.end, label: l, origin: "gold" }, { said: `Labelled ${labelName(l)}` });
        if (d) { const r = await api("GET", "prompt/" + v.id); if (r.status === 200) drawGold(holder, r.data); }
      } }) }, swatch(s.label), labelName(s.label), s.owner_action ? " ✓" : "");
      return h("div", { style: "padding:10px 0;border-top:1px solid var(--card-border);display:grid;grid-template-columns:1fr auto;gap:14px;align-items:start" },
        h("div", { style: "line-height:1.55" }, s.text), h("div", { class: "row" }, label, h("span", { class: "conf" }, s.owner_action ? "yours" : pct(s.confidence))));
    });
    const unsure = v.segments.some((s) => !s.owner_action && s.label === "unfiled");
    holder.replaceChildren(
      h("div", { class: "muted", style: "font-size:12px;margin-bottom:6px" }, fullFmt.format(D(v.ts))),
      ...rows,
      h("div", { class: "row", style: "margin-top:14px" },
        h("button", { class: "btn primary", disabled: unsure, onclick: async () => {
          for (const s of v.segments) {
            if (s.owner_action || s.label === "unfiled") continue;
            const d = await act({ type: "assign", prompt: v.id, start: s.start, end: s.end, label: s.label, origin: "gold" }, { said: "Confirmed", noUndo: true });
            if (!d) return;
          }
          S.gold.items.shift(); S.gold.done += 1;
          loadOverview(); renderInbox();
        } }, "Confirm the rest and next ", h("kbd", {}, "↵")),
        h("button", { class: "btn", onclick: () => { S.gold.items.push(S.gold.items.shift()); renderInbox(); } }, "Skip"),
        unsure ? h("span", { class: "why" }, "Label the unfiled part first.") : null));
  }

  // ---------- search ----------
  let searchTimer = null, focusTimer = null;
  const qEl = $("q");
  function focusBeat(on) {
    clearInterval(focusTimer);
    api("POST", "focus", { on });
    if (on) focusTimer = setInterval(() => api("POST", "focus", { on: true }), 8000);
  }
  qEl.addEventListener("focus", () => focusBeat(true));
  qEl.addEventListener("blur", () => focusBeat(false));
  window.addEventListener("pagehide", () => { if (document.activeElement === qEl) navigator.sendBeacon && api("POST", "focus", { on: false }); });
  qEl.addEventListener("input", () => {
    clearTimeout(searchTimer);
    const v = qEl.value.trim();
    S.q = v;
    if (!v) { if (S.view === "search") { S.view = S.prevView || "projects"; render(); } return; }
    searchTimer = setTimeout(runSearch, 280);
  });
  qEl.addEventListener("keydown", (e) => {
    if (e.key === "Enter") { clearTimeout(searchTimer); runSearch(); }
    if (e.key === "Escape") { qEl.value = ""; S.q = ""; qEl.blur(); if (S.view === "search") { S.view = S.prevView || "projects"; render(); } }
  });
  async function runSearch() {
    if (!S.q) return;
    if (S.view !== "search") S.prevView = S.view === "project" ? "projects" : S.view;
    const r = await api("GET", "search?q=" + encodeURIComponent(S.q));
    if (r.status !== 200) return toast("Search is not available right now", { error: true });
    S.hits = r.data.hits;
    S.view = "search";
    render();
  }
  function renderSearch() {
    setMain(h("div", { class: "wrap" },
      h("h1", {}, S.hits.length ? `${S.hits.length} ${S.hits.length === 1 ? "match" : "matches"}` : "No matches"),
      h("p", { class: "sub" }, "Filters: ", h("code", {}, "project:name"), " ", h("code", {}, "before:2026-03-01"), " ", h("code", {}, "after:2026-01-01"), " ", h("code", {}, "is:decision"), " ", h("code", {}, "is:question")),
      h("div", { style: "margin-top:12px" }, S.hits.map((x) =>
        h("div", { class: "hit", onclick: () => openPrompt(x.prompt) },
          h("div", { class: "meta" }, swatch(x.label), h("span", {}, x.label_name), h("span", {}, fullFmt.format(D(x.ts)))),
          h("div", { class: "tx" }, x.text.length > 360 ? x.text.slice(0, 360) + "…" : x.text))))));
  }

  // ---------- keyboard ----------
  document.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") { e.preventDefault(); qEl.focus(); qEl.select(); return; }
    if (e.key === "Escape" && modalStack.length) { closeModal(); return; }
    const t = e.target;
    if (t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA") || modalStack.length || e.metaKey || e.ctrlKey || e.altKey) return;
    if (S.view !== "inbox") return;
    const k = e.key.toLowerCase();
    if (S.inboxMode === "low" && S.queue[S.qi]) {
      const item = S.queue[S.qi];
      if (k === "enter" || k === "y") { if (item.label === "unfiled") { document.querySelector(".quote")?.classList.add("shake"); } else decide(item.label); }
      else if (k >= "1" && k <= "9") { const p = projectShortcuts()[Number(k) - 1]; if (p) decide("project:" + p.id); }
      else if (k === "g") decide("general");
      else if (k === "n") decide("noise");
      else if (k === "r" && item.runner_up) decide(item.runner_up[0]);
      else if (k === "l" || k === "/") { e.preventDefault(); pickOther(); }
      else if (k === "s" || k === "arrowright") skip();
      else if (k === "p") openPrompt(item.prompt);
      else if (k === "z") undo();
      else return;
      e.preventDefault();
    } else if (S.inboxMode === "gold" && k === "enter") {
      document.querySelector("#goldCard .btn.primary:not([disabled])")?.click();
      e.preventDefault();
    } else if (k === "z") { undo(); e.preventDefault(); }
  });

  window.addEventListener("message", (e) => {
    if (e.origin === location.origin && e.data && e.data.type === "library-shown") {
      refreshStatus().then(async (ok) => {
        if (ok) { await loadOverview(); await refreshStory(); render(); }
      });
    }
  });

  boot();
})();
