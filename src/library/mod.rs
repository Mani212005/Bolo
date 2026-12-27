//! The prompt library: every Bolo dictation, classified by project.
//!
//! It runs as its own process (`bolo library serve`) so a library fault cannot
//! reach dictation; the dashboard's Library tab reaches it through the daemon's
//! byte-forwarding proxy (`client`). Nothing here can reach a hosted API: the only
//! network call is to an `ollama` on this machine (`LoopbackUrl`), and only if the
//! owner turns it on.
//!
//! * facts, stored: the library's own copy of each prompt, the owner's append-only
//!   action log and chapter seals (`store`);
//! * everything else (sentences, labels, segments, clusters, the review queue) is
//!   derived in memory on every open (`engine`), so a sync and the dashboard
//!   cannot disagree about a label.

mod activity;
mod api;
pub mod cli;
pub mod client;
mod corpus;
mod decisions;
mod embed;
mod engine;
mod eval;
mod firstmate;
mod fixture;
mod insights;
mod label;
mod owner;
mod prd;
mod registry;
mod schedule;
mod search;
mod server;
mod store;
mod story;
mod text;
mod topics;
mod types;

pub use embed::LoopbackUrl;

/// For other modules' tests: a synthetic library served on its socket in a scratch dir.
#[cfg(test)]
pub(crate) mod testkit {
    use super::*;

    /// Returns the config that points at it and the scratch root (the caller removes it).
    pub(crate) fn serve_synthetic(tag: &str, n: usize) -> (LibraryConfig, PathBuf) {
        let (lib, root) = api::tests::synthetic_library(tag, n);
        lib.sync(SyncOptions::default()).unwrap();
        let cfg = lib.cfg.clone();
        let listener = server::bind(&lib.paths.socket()).unwrap();
        std::thread::spawn(move || server::run(lib, listener, None));
        (cfg, root)
    }
}

use crate::config::LibraryConfig;
use anyhow::{bail, Context};
use embed::{EmbedKind, HashEmbedder, OllamaEmbedder};
use engine::{Corpus, Engine};
use label::Weights;
use owner::{ActionRequest, Origin, OwnerAction, OwnerState};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use store::Store;
use types::{Label, PromptId, Span};

pub const SOURCE: &str = "mac";

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Resolved places on disk.
#[derive(Clone, Debug)]
pub struct Paths {
    pub dir: PathBuf,
    pub history: PathBuf,
    pub registry: Option<PathBuf>,
    pub firstmate_home: Option<PathBuf>,
    pub projects_root: Option<PathBuf>,
    pub daemon_socket: PathBuf,
}

impl Paths {
    pub fn from_config(cfg: &LibraryConfig) -> Paths {
        let opt = |s: &str| (!s.trim().is_empty()).then(|| PathBuf::from(s.trim()));
        Paths {
            dir: opt(&cfg.dir).unwrap_or_else(|| crate::userdata::data_dir().join("library")),
            history: opt(&cfg.history).unwrap_or_else(crate::userdata::history_path),
            registry: opt(&cfg.registry),
            firstmate_home: opt(&cfg.firstmate_home),
            projects_root: opt(&cfg.projects_root),
            daemon_socket: crate::userdata::config_dir().join("bolo.sock"),
        }
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("library.sock")
    }

    pub fn imports(&self) -> PathBuf {
        self.dir.join("imports")
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct SyncOptions {
    pub scheduled: bool,
}

impl SyncOptions {
    fn defer_reason(self, paths: &Paths) -> Option<&'static str> {
        self.scheduled
            .then(|| schedule::skip_reason(&paths.daemon_socket))
            .flatten()
    }
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct SyncReport {
    pub dry_run: bool,
    pub at: u64,
    pub ingest: corpus::IngestReport,
    pub prompts: usize,
    /// `off`, `done (N sentences)` or `skipped: <why>`.
    pub model_work: String,
    pub sealed_chapters: usize,
    pub summary: Option<engine::DryRun>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred: Option<&'static str>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ActionEffect {
    pub ids: Vec<i64>,
    /// How many other segments changed label because of it.
    pub moved: usize,
    pub note: Option<String>,
}

#[derive(Default)]
pub struct SyncState {
    pub running: bool,
    pub started: u64,
    pub last: Option<SyncReport>,
    pub error: Option<String>,
}

pub struct Library {
    pub cfg: LibraryConfig,
    pub paths: Paths,
    store: Mutex<Store>,
    engine: RwLock<Arc<Engine>>,
    weights: Mutex<Weights>,
    /// The search-box focus window being held open: (start, end).
    focus: Mutex<Option<(u64, u64)>>,
    pub sync_state: Mutex<SyncState>,
}

fn unit_key(text: &str) -> [u8; 16] {
    types::first_16_bytes(Sha256::new_with_prefix(text.as_bytes()))
}

fn weights_from_meta(store: &Store) -> Weights {
    let base = Weights::default();
    let Ok(Some(raw)) = store.meta("weights") else {
        return base;
    };
    match serde_json::from_str::<Vec<f64>>(&raw) {
        Ok(v) if v.len() == 6 && v.iter().all(|x| x.is_finite() && *x > 0.0) => {
            base.with_tunable([v[0], v[1], v[2], v[3], v[4], v[5]])
        }
        _ => base,
    }
}

impl Library {
    pub fn open(cfg: &LibraryConfig) -> anyhow::Result<Library> {
        let paths = Paths::from_config(cfg);
        let store = Store::open(&paths.dir)?;
        let weights = weights_from_meta(&store);
        let lib = Library {
            cfg: cfg.clone(),
            paths,
            engine: RwLock::new(Arc::new(Self::empty_engine(&weights))),
            store: Mutex::new(store),
            weights: Mutex::new(weights),
            focus: Mutex::new(None),
            sync_state: Mutex::new(SyncState::default()),
        };
        lib.reload(true)?;
        Ok(lib)
    }

    fn empty_engine(w: &Weights) -> Engine {
        let reg = registry::Registry::build(Vec::new(), &registry::OwnerRegistry::default());
        let corpus = engine::prepare(&[], reg, &|_| Vec::new());
        Engine::new(
            Arc::new(corpus),
            OwnerState::default(),
            w.clone(),
            "none".into(),
        )
    }

    pub fn engine(&self) -> Arc<Engine> {
        Arc::clone(&self.engine.read().unwrap())
    }

    fn embedder_mode(&self) -> &str {
        embedder_mode(&self.cfg)
    }

    fn ollama(&self) -> anyhow::Result<OllamaEmbedder> {
        ollama_for(&self.cfg)
    }

    /// Builds the corpus for `rows` under the stored owner actions.
    fn prepare_corpus(
        &self,
        store: &Store,
        rows: &[store::PromptRow],
        owner: &OwnerState,
    ) -> anyhow::Result<(Corpus, String)> {
        prepare_corpus_for(&self.cfg, &self.paths, Some(store), rows, owner)
    }

    /// Re-reads the store and rebuilds the engine. `full` re-splits and re-scores
    /// every sentence; otherwise only the labelling is redone.
    fn reload(&self, full: bool) -> anyhow::Result<()> {
        let store = self.store.lock().unwrap();
        self.reload_locked(&store, full)
    }

    fn reload_locked(&self, store: &Store, full: bool) -> anyhow::Result<()> {
        let owner = owner::fold(&store.actions()?);
        let weights = self.weights.lock().unwrap().clone();
        let old = self.engine();
        let (corpus, vectors) = if full || old.corpus.prompts.is_empty() {
            let rows = store.live_prompts()?;
            let (c, v) = self.prepare_corpus(store, &rows, &owner)?;
            (Arc::new(c), v)
        } else {
            (Arc::clone(&old.corpus), old.vectors.clone())
        };
        let engine = Engine::new(corpus, owner, weights, vectors);
        *self.engine.write().unwrap() = Arc::new(engine);
        Ok(())
    }

    // ---- sync ----

    pub fn sync(&self, opts: SyncOptions) -> anyhow::Result<SyncReport> {
        let mut defer = || opts.defer_reason(&self.paths);
        self.sync_with(opts, &mut defer)
    }

    fn sync_with(
        &self,
        opts: SyncOptions,
        defer: &mut dyn FnMut() -> Option<&'static str>,
    ) -> anyhow::Result<SyncReport> {
        let now = now_secs();
        let mut report = SyncReport {
            at: now,
            model_work: "off".into(),
            ..Default::default()
        };
        let Some(_lock) = Store::sync_lock(&self.paths.dir, opts.scheduled)? else {
            report.deferred = Some("another library sync is running");
            return Ok(report);
        };
        if let Some(reason) = defer() {
            report.deferred = Some(reason);
            return Ok(report);
        }
        {
            let mut store = self.store.lock().unwrap();
            let sources = corpus::sources(&self.paths, Some(&store))?;
            store.prune_ignore_windows(now.saturating_sub(7 * engine::DAY))?;
            let windows = store.ignore_windows()?;
            for source in sources {
                let ingest = corpus::ingest(
                    &mut store,
                    &source.label,
                    source.path.as_deref(),
                    now,
                    source.ignore_windows(&windows),
                )?;
                report.ingest.add_scan(&source.label, ingest);
                if let Some(reason) = defer() {
                    report.deferred = Some(reason);
                    break;
                }
            }
        }
        if report.deferred.is_none() || report.ingest.purged > 0 {
            self.reload(true)?;
        }
        report.deferred = report.deferred.or_else(&mut *defer);
        if let Some(reason) = report.deferred {
            report.model_work = format!("skipped: {reason}");
        } else {
            report.model_work = self.model_work(opts, defer, &mut report.deferred);
        }
        report.deferred = report.deferred.or_else(&mut *defer);
        if report.deferred.is_none() && report.model_work.starts_with("done") {
            self.reload(true)?;
        }
        let engine = self.engine();
        report.prompts = engine.corpus.prompts.len();
        report.deferred = report.deferred.or_else(&mut *defer);
        {
            let store = self.store.lock().unwrap();
            if report.deferred.is_none() {
                report.sealed_chapters =
                    engine.seal_closed_chapters(&store, self.chapter_rule(), now)?;
                store.set_meta("last_sync", &now.to_string())?;
            }
            store.tighten_permissions()?;
        }
        Ok(report)
    }

    pub fn chapter_rule(&self) -> story::ChapterRule {
        chapter_rule(&self.cfg)
    }

    /// Embeds sentences with the local model when it is on, there is room on disk and
    /// Bolo is not dictating. Always returns a one-line outcome, never an error: the
    /// library works without it.
    fn model_work(
        &self,
        opts: SyncOptions,
        defer: &mut dyn FnMut() -> Option<&'static str>,
        deferred: &mut Option<&'static str>,
    ) -> String {
        if self.embedder_mode() != "ollama" {
            return "off".to_string();
        }
        let free = embed::free_bytes(&self.paths.dir);
        if let Err(why) = embed::model_work_allowed(free) {
            return format!("skipped: {why}");
        }
        let ollama = match self.ollama() {
            Ok(o) => o,
            Err(e) => return format!("skipped: {e}"),
        };
        if !ollama.available() {
            return format!(
                "skipped: no {} on {}",
                embed::MODEL_NAME,
                self.cfg.ollama_url
            );
        }
        let fp = ollama.fingerprint();
        let engine = self.engine();
        let have = match self.store.lock().unwrap().cached_embeddings(&fp) {
            Ok(h) => h,
            Err(e) => return format!("skipped: {e}"),
        };
        let mut todo: Vec<(&str, [u8; 16])> = Vec::new();
        let mut seen = HashSet::new();
        for p in &engine.corpus.prompts {
            for sp in &p.spans {
                let t = sp.slice(&p.row.text);
                let k = unit_key(t);
                if !have.contains_key(&k) && seen.insert(k) {
                    todo.push((t, k));
                }
            }
        }
        let mut done = 0;
        for batch in todo.chunks(32) {
            if opts.scheduled {
                if let Some(reason) = defer() {
                    *deferred = Some(reason);
                    return format!("skipped: {reason}");
                }
            } else {
                let mut waited = 0;
                while embed::dictation_busy(&self.paths.daemon_socket) && waited < 600 {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    waited += 1;
                }
                if embed::dictation_busy(&self.paths.daemon_socket) {
                    return "skipped: dictating".to_string();
                }
            }
            if let Err(why) = embed::model_work_allowed(embed::free_bytes(&self.paths.dir)) {
                return format!("skipped: {why}");
            }
            let texts: Vec<String> = batch.iter().map(|(t, _)| t.to_string()).collect();
            let vecs = match ollama.embed(&texts, EmbedKind::Document) {
                Ok(v) => v,
                Err(e) => return format!("skipped: {e:#}"),
            };
            let dim = vecs.first().map_or(0, Vec::len);
            let items: Vec<([u8; 16], Vec<u8>)> = batch
                .iter()
                .zip(&vecs)
                .map(|((_, k), v)| (*k, embed::pack_f16(v)))
                .collect();
            if let Err(e) = self.store.lock().unwrap().put_embeddings(&fp, dim, &items) {
                return format!("skipped: {e}");
            }
            done += batch.len();
        }
        format!("done ({done} sentences)")
    }

    /// Runs a sync on its own thread; returns false if one is already running.
    pub fn start_sync(self: &Arc<Self>, opts: SyncOptions) -> bool {
        {
            let mut st = self.sync_state.lock().unwrap();
            if st.running {
                return false;
            }
            st.running = true;
            st.started = now_secs();
            st.error = None;
        }
        let lib = Arc::clone(self);
        std::thread::spawn(move || {
            let result = if opts.scheduled {
                schedule::lower_thread_priority().and_then(|()| lib.sync(opts))
            } else {
                lib.sync(opts)
            };
            let mut st = lib.sync_state.lock().unwrap();
            st.running = false;
            match result {
                Ok(r) => st.last = Some(r),
                Err(e) => st.error = Some(format!("{e:#}")),
            }
        });
        true
    }

    // ---- the one write path ----

    fn validate_span(
        engine: &Engine,
        prompt: &PromptId,
        start: u32,
        end: u32,
    ) -> anyhow::Result<Span> {
        let pi = engine.prompt_index(prompt).context("no such prompt")?;
        let text = &engine.corpus.prompts[pi].row.text;
        Span::within(text, start as usize, end as usize)
            .context("offsets are not a valid range of the prompt text")
    }

    fn validate_label(engine: &Engine, label: &Label) -> anyhow::Result<()> {
        match label {
            Label::Project(id) => {
                if engine.registry().find(id).is_none() {
                    bail!("unknown project {id:?}");
                }
            }
            Label::Unfiled => {
                bail!("Unfiled is not something you can assign; pick a project, General or Noise")
            }
            Label::General | Label::Noise => {}
        }
        Ok(())
    }

    /// Validates and records an owner action, then relabels. Everything the owner can
    /// do goes through here.
    pub fn apply(&self, req: ActionRequest, origin: Origin) -> anyhow::Result<ActionEffect> {
        let mut store = self.store.lock().unwrap();
        let engine = self.engine();
        let mut actions: Vec<OwnerAction> = Vec::new();
        let mut touched: HashSet<PromptId> = HashSet::new();
        let mut note = None;
        match req {
            ActionRequest::Assign {
                prompt,
                start,
                end,
                label,
            } => {
                Self::validate_label(&engine, &label)?;
                Self::validate_span(&engine, &prompt, start, end)?;
                touched.insert(prompt);
                actions.push(OwnerAction::Assign {
                    prompt,
                    start,
                    end,
                    label,
                });
            }
            ActionRequest::AssignCluster { members, label } => {
                Self::validate_label(&engine, &label)?;
                if members.is_empty() || members.len() > 500 {
                    bail!("a cluster assignment needs between 1 and 500 members");
                }
                for m in members {
                    Self::validate_span(&engine, &m.prompt, m.start, m.end)?;
                    touched.insert(m.prompt);
                    actions.push(OwnerAction::Assign {
                        prompt: m.prompt,
                        start: m.start,
                        end: m.end,
                        label: label.clone(),
                    });
                }
            }
            ActionRequest::CreateProject { name, description } => {
                let name = name.trim().to_string();
                let id = types::slugify(&name);
                if id.is_empty() || name.chars().count() > 60 {
                    bail!("a project needs a name of 1-60 characters");
                }
                if engine.registry().find(&id).is_some() {
                    bail!("a project called {name:?} already exists");
                }
                actions.push(OwnerAction::CreateProject {
                    name,
                    description: description.trim().chars().take(400).collect(),
                });
            }
            ActionRequest::AddAlias { project, text } => {
                if engine.registry().find(&project).is_none() {
                    bail!("unknown project {project:?}");
                }
                let text = text.trim().to_string();
                if text.chars().count() > 60 || text::AliasForm::new(&text).is_none() {
                    bail!("an alias needs 2-60 characters");
                }
                actions.push(OwnerAction::AddAlias { project, text });
            }
            ActionRequest::MergeProject { from, into } => {
                if from == into || engine.registry().find(&into).is_none() {
                    bail!("merge needs two different projects, the target of which exists");
                }
                actions.push(OwnerAction::MergeProject { from, into });
            }
            ActionRequest::NoteDecision { decision, text } => {
                let text = text.trim().to_string();
                if text.is_empty() || text.chars().count() > 2000 {
                    bail!("a decision note needs 1-2000 characters");
                }
                if !engine.has_decision(decision)
                    || engine.owner.dismissed_decisions.contains(&decision)
                {
                    bail!("no such visible decision");
                }
                actions.push(OwnerAction::NoteDecision { decision, text });
            }
            ActionRequest::DismissDecision { decision } => {
                if !engine.has_decision(decision)
                    || engine.owner.dismissed_decisions.contains(&decision)
                {
                    bail!("no such visible decision");
                }
                actions.push(OwnerAction::DismissDecision { decision });
            }
            ActionRequest::Forget { prompt } => {
                engine.prompt_index(&prompt).context("no such prompt")?;
                touched.insert(prompt);
                actions.push(OwnerAction::Forget { prompt });
            }
            ActionRequest::Retract { action } => {
                actions.push(Self::retract_target(&engine, action)?);
            }
            ActionRequest::Undo => {
                let target = engine
                    .owner
                    .live_actions
                    .iter()
                    .rev()
                    .find(|(_, kind)| *kind != "forget")
                    .map(|(id, _)| *id)
                    .context("nothing to undo")?;
                actions.push(Self::retract_target(&engine, target)?);
            }
        }
        let before = engine.unit_label_map();
        let items: Vec<(String, serde_json::Value)> = actions
            .iter()
            .map(|a| Ok((a.kind().to_string(), serde_json::to_value(a)?)))
            .collect::<anyhow::Result<_>>()?;
        let ids = store.append_actions(now_secs(), origin.as_str(), &items)?;
        let mut full = false;
        for a in &actions {
            match a {
                OwnerAction::Assign {
                    prompt,
                    start,
                    end,
                    label: Label::Noise,
                } => {
                    // D13: once a segment is marked Noise its text is dropped.
                    if store.redact_span(prompt, Span::new(*start as usize, *end as usize))? {
                        full = true;
                        note = Some("The text of what you marked as Noise was dropped; only its time and duration are kept.".to_string());
                    }
                }
                OwnerAction::Forget { prompt } => {
                    store.erase_prompt(prompt, store::STATE_FORGOTTEN)?;
                    full = true;
                }
                OwnerAction::CreateProject { .. }
                | OwnerAction::AddAlias { .. }
                | OwnerAction::MergeProject { .. } => full = true,
                // a retracted registry action changes what names match
                OwnerAction::Retract { action }
                    if engine.owner.live_actions.iter().any(|(id, k)| {
                        id == action
                            && matches!(*k, "create_project" | "add_alias" | "merge_project")
                    }) =>
                {
                    full = true;
                }
                _ => {}
            }
        }
        self.reload_locked(&store, full)?;
        let after = self.engine();
        let moved = after.moved_since(&before, &touched);
        Ok(ActionEffect { ids, moved, note })
    }

    fn retract_target(engine: &Engine, action: i64) -> anyhow::Result<OwnerAction> {
        match engine
            .owner
            .live_actions
            .iter()
            .find(|(id, _)| *id == action)
        {
            None => bail!("that action does not exist or was already undone"),
            Some((_, "forget")) => bail!("Forget cannot be undone: the text is gone"),
            Some(_) => Ok(OwnerAction::Retract { action }),
        }
    }

    // ---- dictation isolation ----

    /// The Library tab tells us when its search box is focused. A dictation that
    /// finishes in that window is the owner talking to the library, not a prompt, so
    /// sync ignores it.
    pub fn focus(&self, on: bool) -> anyhow::Result<()> {
        let now = now_secs();
        let mut f = self.focus.lock().unwrap();
        let store = self.store.lock().unwrap();
        let window = match (*f, on) {
            (Some((start, end)), true) if now <= end => (start, now + 20),
            (_, true) => (now.saturating_sub(1), now + 20),
            // a dictation may finish just after the box loses focus
            (Some((start, _)), false) => (start, now + 6),
            (None, false) => return Ok(()),
        };
        store.touch_ignore_window(window.0, window.1)?;
        *f = if on { Some(window) } else { None };
        Ok(())
    }

    // ---- gold sample, eval ----

    pub fn gold_sample(&self) -> anyhow::Result<Vec<(PromptId, String)>> {
        let mut store = self.store.lock().unwrap();
        let existing = store.gold_sample()?;
        if !existing.is_empty() {
            return Ok(existing);
        }
        let engine = self.engine();
        let rows: Vec<&store::PromptRow> = engine.corpus.prompts.iter().map(|p| &p.row).collect();
        let picked = engine::pick_gold_sample(&rows, 150);
        if picked.len() >= 20 {
            store.set_gold_sample(now_secs(), &picked)?;
        }
        Ok(picked)
    }

    pub fn eval(&self, tune: bool) -> anyhow::Result<(eval::Report, Option<eval::Report>)> {
        let engine = self.engine();
        let (gold, rest) = eval::gold_from_owner(&engine.corpus, &engine.owner);
        let weights = self.weights.lock().unwrap().clone();
        let current = eval::report(eval::cross_validate(&engine.corpus, &rest, &gold, &weights));
        if !tune || gold.len() < eval::MIN_GOLD {
            return Ok((current, None));
        }
        let (best, _, after) = eval::tune(&engine.corpus, &rest, &gold, &weights, 2);
        if best != weights {
            {
                let store = self.store.lock().unwrap();
                store.set_meta("weights", &serde_json::to_string(&best.tunable())?)?;
                let mut h = Sha256::new();
                for g in &gold {
                    h.update(g.id.as_bytes());
                }
                store.set_meta("weights_gold_hash", &format!("{:x}", h.finalize())[..16])?;
            }
            *self.weights.lock().unwrap() = best;
            self.reload(false)?;
        }
        Ok((current, Some(eval::report(after))))
    }

    /// Searches with the same vectors the corpus was embedded with: a question is
    /// embedded by the local model when the sentences were, by the built-in hash
    /// otherwise. If the model cannot answer, the search is lexical only.
    pub fn search(
        &self,
        q: &search::SearchQuery,
        limit: usize,
    ) -> anyhow::Result<Vec<search::SearchHit>> {
        let engine = self.engine();
        let ollama = if engine.vectors.starts_with("ollama") {
            self.ollama().ok()
        } else {
            None
        };
        let hash = HashEmbedder::default();
        let query_vector = |t: &str| match &ollama {
            Some(o) => o
                .embed(&[t.to_string()], EmbedKind::Query)
                .ok()
                .and_then(|mut v| v.pop())
                .unwrap_or_default(),
            None => hash.vector(t),
        };
        self.read_store(|s| engine.search(s, q, &query_vector, limit))
    }

    /// Runs a read-only helper (status, search, chapter seals) on its own read-only
    /// connection, never behind the `store` lock: a sync holds that lock for seconds
    /// while it ingests and rebuilds, and a status poll waiting on it would outlast
    /// the dashboard's timeout. SQLite's WAL lets this read the last committed state
    /// meanwhile.
    pub(crate) fn read_store<T>(
        &self,
        f: impl FnOnce(&Store) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let store =
            Store::open_readonly(&self.paths.dir)?.context("the library store is missing")?;
        f(&store)
    }
}

fn chapter_rule(cfg: &LibraryConfig) -> story::ChapterRule {
    story::ChapterRule {
        min: cfg.chapter_min.max(1),
        cap: cfg.chapter_cap.max(cfg.chapter_min).max(1),
        gap_secs: cfg.session_gap_minutes.saturating_mul(60),
    }
}

fn embedder_mode(cfg: &LibraryConfig) -> &'static str {
    if cfg.embedder.eq_ignore_ascii_case("ollama") {
        "ollama"
    } else {
        "hash"
    }
}

/// An ollama client, only if the configured host is this machine.
fn ollama_for(cfg: &LibraryConfig) -> anyhow::Result<OllamaEmbedder> {
    Ok(OllamaEmbedder::new(LoopbackUrl::parse(&cfg.ollama_url)?))
}

fn read_registry_text(paths: &Paths, records: &firstmate::Records) -> String {
    paths
        .registry
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_else(|| records.registry.clone())
}

fn prepare_corpus_for(
    cfg: &LibraryConfig,
    paths: &Paths,
    store: Option<&Store>,
    rows: &[store::PromptRow],
    owner: &OwnerState,
) -> anyhow::Result<(Corpus, String)> {
    let records = firstmate::load(paths.firstmate_home.as_deref(), &cfg.firstmate_exclude);
    let base = engine::base_projects(
        &read_registry_text(paths, &records),
        &cfg.routers,
        paths.projects_root.as_deref(),
    );
    let reg = registry::Registry::build(base, &owner.registry);
    let hash = HashEmbedder::default();
    let mut corpus = engine::prepare(rows, reg, &|t| hash.vector(t));
    corpus.apply_firstmate(records, &hash);
    let mut vectors = hash.fingerprint();
    if let (Some(store), "ollama") = (store, embedder_mode(cfg)) {
        if let Ok(o) = ollama_for(cfg) {
            let fp = o.fingerprint();
            let cache = store.cached_embeddings(&fp)?;
            let any = corpus.prompts.iter().any(|p| !p.spans.is_empty());
            let complete = corpus.prompts.iter().all(|p| {
                p.spans
                    .iter()
                    .all(|sp| cache.contains_key(&unit_key(sp.slice(&p.row.text))))
            });
            if complete && any {
                for p in corpus.prompts.iter_mut() {
                    for (i, sp) in p.spans.iter().enumerate() {
                        p.emb[i] = embed::unpack_f16(&cache[&unit_key(sp.slice(&p.row.text))]);
                    }
                }
                vectors = fp;
            }
        }
    }
    Ok((corpus, vectors))
}

/// `bolo library sync --dry-run`: what a sync would do and how the labeller does on
/// the last 30 days, without writing anything (it does not even create the store).
pub fn dry_run(cfg: &LibraryConfig) -> anyhow::Result<SyncReport> {
    let paths = Paths::from_config(cfg);
    let now = now_secs();
    let existing = Store::open_readonly(&paths.dir)?;
    let windows = match &existing {
        Some(s) => s.ignore_windows()?,
        None => Vec::new(),
    };
    let sources = corpus::sources(&paths, existing.as_ref())?;
    let (rows, ingest) = corpus::preview(existing.as_ref(), &sources, &windows)?;
    let owner = match &existing {
        Some(s) => owner::fold(&s.actions()?),
        None => OwnerState::default(),
    };
    let (corpus, vectors) = prepare_corpus_for(cfg, &paths, existing.as_ref(), &rows, &owner)?;
    let weights = existing.as_ref().map(weights_from_meta).unwrap_or_default();
    let engine = Engine::new(Arc::new(corpus), owner, weights, vectors);
    Ok(SyncReport {
        dry_run: true,
        at: now,
        ingest,
        prompts: engine.corpus.prompts.len(),
        model_work: "off (dry run)".into(),
        sealed_chapters: 0,
        summary: Some(engine.dry_run_summary(now, 30)),
        deferred: None,
    })
}

/// Writes an invented history (`history.jsonl`) and project list (`projects.md`) into
/// `dir`, with the newest prompt a few minutes old. For trying the Library tab without
/// your own data, and for the tests. Returns the routers the list uses.
pub fn write_demo(dir: &std::path::Path, seed: u64, n: usize) -> anyhow::Result<Vec<String>> {
    let s = fixture::generate(seed, n);
    for name in ["history.jsonl", "projects.md"] {
        let target = dir.join(name);
        if target.symlink_metadata().is_ok() {
            bail!(
                "{} already exists; demo data is only written to a new or empty folder",
                target.display()
            );
        }
    }
    let newest = s.rows.iter().map(|r| r.ts).max().unwrap_or(0);
    let shift = now_secs().saturating_sub(newest + 600);
    let mut body = String::new();
    for r in &s.rows {
        let line = serde_json::json!({
            "id": format!("rec_{}", r.ts),
            "ts": r.ts + shift,
            "kind": "dictation",
            "text": r.text,
            "duration_s": 12.0,
        });
        body.push_str(&line.to_string());
        body.push('\n');
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("history.jsonl"), body)?;
    std::fs::write(dir.join("projects.md"), &s.projects_md)?;
    Ok(s.routers)
}

/// `bolo library eval --synthetic`: the labeller against a generated corpus with
/// known labels. Needs no store and reads nothing of the owner's.
pub fn eval_synthetic(seed: u64) -> eval::Report {
    let s = fixture::generate(seed, 600);
    let reg = registry::Registry::build(
        registry::parse_projects_md(&s.projects_md, &s.routers),
        &registry::OwnerRegistry::default(),
    );
    let hash = HashEmbedder::default();
    let corpus = engine::prepare(&s.rows, reg, &|t| hash.vector(t));
    let mut ids: Vec<PromptId> = s.rows.iter().map(|r| r.id).collect();
    ids.sort_by_key(|id| *id.as_bytes());
    let gold: Vec<eval::GoldPrompt> = ids
        .into_iter()
        .take(150)
        .map(|id| eval::GoldPrompt {
            id,
            truth: s.truth[&id].clone(),
        })
        .collect();
    eval::report(eval::cross_validate(
        &corpus,
        &OwnerState::default(),
        &gold,
        &Weights::default(),
    ))
}

#[cfg(test)]
mod unit_key_tests {
    /// Embedding cache keys are stored; the value comes from Python's hashlib.
    #[test]
    fn unit_key_is_the_first_16_bytes_of_sha256() {
        let hex: String = super::unit_key("hello")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, "2cf24dba5fb0a30e26e83b2ac5b9e29e");
    }
}

#[cfg(test)]
mod demo_tests {
    use super::write_demo;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("bl-demo-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn demo_writes_into_a_new_or_empty_folder() {
        let dir = scratch("fresh").join("nested");
        write_demo(&dir, 3, 40).unwrap();
        assert!(dir.join("history.jsonl").metadata().unwrap().len() > 0);
        assert!(dir.join("projects.md").metadata().unwrap().len() > 0);
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn demo_refuses_to_overwrite_either_existing_file_and_writes_nothing() {
        for existing in ["history.jsonl", "projects.md"] {
            let dir = scratch(existing);
            std::fs::write(dir.join(existing), "mine").unwrap();
            let err = write_demo(&dir, 3, 40).unwrap_err();
            assert!(err.to_string().contains("already exists"), "{err}");
            assert_eq!(std::fs::read_to_string(dir.join(existing)).unwrap(), "mine");
            let others = std::fs::read_dir(&dir).unwrap().count();
            assert_eq!(others, 1, "nothing else was written");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

#[cfg(test)]
mod sync_defer_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn scheduled_sync_defers_mid_scan_without_rebuilding_engine_when_nothing_purged() {
        let (lib, root) = api::tests::synthetic_library("defer-skip", 30);
        let first = lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(first.prompts, 30);
        let before_engine = lib.engine();

        let ts = now_secs();
        let extra_local = serde_json::json!({
            "id": "local-new-1",
            "ts": ts,
            "kind": "dictation",
            "text": "Fresh local prompt before defer.",
        });
        let mut history = std::fs::read_to_string(&lib.paths.history).unwrap();
        history.push_str(&format!("{extra_local}\n"));
        std::fs::write(&lib.paths.history, history).unwrap();

        let imports = lib.paths.imports();
        std::fs::create_dir_all(&imports).unwrap();
        let extra_import: String = (0..2)
            .map(|i| {
                format!(
                    "{}\n",
                    serde_json::json!({
                        "id": format!("imp-{i}"),
                        "ts": ts - 10 - i,
                        "kind": "dictation",
                        "text": format!("Imported prompt {i}."),
                    })
                )
            })
            .collect();
        std::fs::write(imports.join("extra.jsonl"), extra_import).unwrap();

        let socket = root.join("bolo.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let daemon = std::thread::spawn(move || {
            for phase in ["idle", "recording"] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut req = String::new();
                BufReader::new(&conn).read_line(&mut req).unwrap();
                assert_eq!(req, "status\n");
                writeln!(conn, "{phase}").unwrap();
            }
        });

        let mut defer = || schedule::background_skip(true, &socket);
        let report = lib
            .sync_with(SyncOptions { scheduled: true }, &mut defer)
            .unwrap();
        daemon.join().unwrap();

        assert_eq!(report.deferred, Some("Bolo is dictating"));
        assert_eq!(report.ingest.new, 1);
        assert_eq!(report.ingest.purged, 0);
        assert_eq!(report.model_work, "skipped: Bolo is dictating");
        assert_eq!(report.prompts, 30);
        assert!(Arc::ptr_eq(&before_engine, &lib.engine()));

        let fg = lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(fg.deferred, None);
        assert_eq!(fg.ingest.new, 2);
        assert_eq!(fg.prompts, 33);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scheduled_sync_refreshes_engine_when_deferred_after_committed_purge() {
        let (lib, root) = api::tests::synthetic_library("defer-purge", 30);
        let ts = now_secs();
        let imports = lib.paths.imports();
        std::fs::create_dir_all(&imports).unwrap();
        let import_path = imports.join("extra.jsonl");
        let import_row = |i: u64| {
            format!(
                "{}\n",
                serde_json::json!({
                    "id": format!("imp-{i}"),
                    "ts": ts - 10 - i,
                    "kind": "dictation",
                    "text": format!("Imported prompt {i}."),
                })
            )
        };
        std::fs::write(&import_path, format!("{}{}", import_row(0), import_row(1))).unwrap();

        let initial = lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(initial.prompts, 32);

        let lines: Vec<String> = std::fs::read_to_string(&lib.paths.history)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        let removed: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let purged_id = PromptId::derive_with_row_id(
            SOURCE,
            removed["id"].as_str(),
            removed["ts"].as_u64().unwrap(),
            removed["text"].as_str().unwrap(),
        );
        let url = format!("/prompt/{purged_id}");
        assert_eq!(api::handle(&lib, "GET", &url, b"").status, 200);

        std::fs::write(&lib.paths.history, format!("{}\n", lines[1..].join("\n"))).unwrap();
        let mark = lib.sync(SyncOptions::default()).unwrap();
        assert_eq!(mark.ingest.newly_absent, 1);
        assert_eq!(mark.ingest.purged, 0);
        assert_eq!(api::handle(&lib, "GET", &url, b"").status, 200);

        std::fs::write(
            &import_path,
            format!("{}{}{}", import_row(0), import_row(1), import_row(2)),
        )
        .unwrap();

        let missing_socket = root.join("no-daemon.sock");
        let mut calls = 0usize;
        let mut defer = || {
            let on_ac = calls == 0;
            calls += 1;
            schedule::background_skip(on_ac, &missing_socket)
        };
        let report = lib
            .sync_with(SyncOptions { scheduled: true }, &mut defer)
            .unwrap();

        assert_eq!(report.deferred, Some("AC power is unavailable"));
        assert_eq!(report.ingest.purged, 1);
        assert_eq!(report.ingest.new, 0);
        assert_eq!(report.model_work, "skipped: AC power is unavailable");
        assert_eq!(report.prompts, 31);
        assert_eq!(api::handle(&lib, "GET", &url, b"").status, 404);

        std::fs::remove_dir_all(root).unwrap();
    }
}
