//! The engine: a labelled view of the whole corpus, computed in memory.
//!
//! Segments, labels, clusters and the review queue are never stored. They are
//! derived from the prompts plus the owner's actions every time, so a background
//! sync and the dashboard cannot race on labels, and a correction takes effect by
//! relabelling the corpus (the previous prompt's label feeds the next prompt, so a
//! correction can move later prompts too).

use super::embed::HashEmbedder;
use super::firstmate::{Link, Records};
use super::label::{
    alias_forms_only, label_prompt, segments, unit_features, Carry, Examples, FeatCtx, PromptData,
    Segment, StateSet, UnitLabel, Weights,
};
use super::owner::OwnerState;
use super::registry::{Origin as ProjOrigin, Project, Registry};
use super::store::PromptRow;
use super::text;
use super::types::{Label, PromptId};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// A segment at or above this is accepted without asking.
pub const AUTO_ACCEPT: f32 = 0.80;
/// Below this (or Unfiled) a segment goes to the top of the inbox.
pub const REVIEW_FLOOR: f32 = 0.50;
pub const DAY: u64 = 86_400;

/// Everything about the prompts that does not depend on the owner's labels.
pub struct Corpus {
    pub registry: Registry,
    pub states: StateSet,
    pub prompts: Vec<PromptData>,
    pub index: HashMap<PromptId, usize>,
    pub firstmate: Records,
    pub firstmate_links: Vec<Link>,
}

/// Cuts every prompt into sentences and gathers per-sentence evidence.
pub fn prepare(
    rows: &[PromptRow],
    registry: Registry,
    unit_vector: &dyn Fn(&str) -> Vec<f32>,
) -> Corpus {
    let states = StateSet::new(&registry);
    let forms = registry.alias_forms();
    let alias_forms = alias_forms_only(&forms);
    let vocab = registry.vocab();
    let ctx = FeatCtx::new(&forms, &alias_forms, &vocab, registry.projects.len());
    let names_project =
        |s: &str| text::best_alias_match(&text::tokenize(s), &alias_forms).is_some();
    let mut prompts = Vec::with_capacity(rows.len());
    for row in rows {
        let spans = text::split_units(&row.text, &names_project);
        let feats: Vec<_> = spans
            .iter()
            .map(|sp| unit_features(&row.text, *sp, &ctx))
            .collect();
        let emb = spans
            .iter()
            .map(|sp| unit_vector(sp.slice(&row.text)))
            .collect();
        prompts.push(PromptData {
            row: row.clone(),
            spans,
            feats,
            emb,
        });
    }
    prompts.sort_by_key(|p| (p.row.ts, p.row.rowid));
    let index = prompts
        .iter()
        .enumerate()
        .map(|(i, p)| (p.row.id, i))
        .collect();
    Corpus {
        registry,
        states,
        prompts,
        index,
        firstmate: Records::default(),
        firstmate_links: Vec::new(),
    }
}

impl Corpus {
    pub fn apply_firstmate(&mut self, records: Records, hash: &HashEmbedder) {
        let links = records.links(self, hash);
        super::firstmate::apply_examples(&links, &mut self.prompts);
        self.firstmate = records;
        self.firstmate_links = links;
    }
}

pub struct Labelled {
    pub labels: Vec<Vec<UnitLabel>>,
    pub segs: Vec<Vec<Segment>>,
}

/// Labels the whole corpus in time order. `exclude_examples_of` removes one prompt's
/// pins from the similarity examples (evaluation only).
pub fn label_corpus(c: &Corpus, owner: &OwnerState, w: &Weights) -> Labelled {
    let examples = Examples::build(&c.prompts, owner, &c.states, &c.registry);
    let mut labels: Vec<Vec<UnitLabel>> = Vec::with_capacity(c.prompts.len());
    let mut segs = Vec::with_capacity(c.prompts.len());
    let mut prev: Option<(usize, u64)> = None; // (last state, ts)
    for p in &c.prompts {
        let carry = prev.map(|(state, ts)| Carry {
            state,
            gap_secs: p.row.ts.saturating_sub(ts) as f64,
        });
        let l = label_prompt(p, &c.states, &c.registry, w, owner, &examples, carry, None);
        segs.push(segments(
            p,
            &l,
            &c.states,
            &c.registry,
            carry.map(|c| c.state),
        ));
        if let Some(last) = l.last() {
            prev = Some((
                if last.weak {
                    c.states.unfiled()
                } else {
                    last.state
                },
                p.row.ts,
            ));
        }
        labels.push(l);
    }
    Labelled { labels, segs }
}

pub struct Engine {
    pub corpus: Arc<Corpus>,
    pub owner: OwnerState,
    pub labelled: Labelled,
    pub vectors: String,
}

impl Engine {
    pub fn new(
        corpus: Arc<Corpus>,
        owner: OwnerState,
        weights: Weights,
        vectors: String,
    ) -> Engine {
        let labelled = label_corpus(&corpus, &owner, &weights);
        Engine {
            corpus,
            owner,
            labelled,
            vectors,
        }
    }

    pub fn prompt_index(&self, id: &PromptId) -> Option<usize> {
        self.corpus.index.get(id).copied()
    }

    pub fn registry(&self) -> &Registry {
        &self.corpus.registry
    }

    /// Every (prompt index, segment) pair.
    pub fn all_segments(&self) -> impl Iterator<Item = (usize, &Segment)> {
        self.labelled
            .segs
            .iter()
            .enumerate()
            .flat_map(|(i, s)| s.iter().map(move |g| (i, g)))
    }

    /// A segment is waiting for the owner when nobody has pinned it and the labeller is
    /// not sure (or has no project at all).
    pub fn needs_review(seg: &Segment) -> bool {
        seg.owner_action.is_none() && (seg.confidence < AUTO_ACCEPT || seg.label == Label::Unfiled)
    }

    pub fn segment_text(&self, pi: usize, seg: &Segment) -> String {
        seg.span
            .slice(&self.corpus.prompts[pi].row.text)
            .trim()
            .to_string()
    }

    /// The label of every sentence, to diff before and after a correction.
    pub fn unit_label_map(&self) -> HashMap<(PromptId, u32), Label> {
        let mut m = HashMap::new();
        for (p, labels) in self.corpus.prompts.iter().zip(&self.labelled.labels) {
            for (sp, l) in p.spans.iter().zip(labels) {
                m.insert(
                    (p.row.id, sp.start),
                    self.corpus.states.labels[l.state].clone(),
                );
            }
        }
        m
    }

    /// How many segments, in prompts other than `except`, hold a sentence whose label
    /// differs from `before`: what a correction moved.
    pub fn moved_since(
        &self,
        before: &HashMap<(PromptId, u32), Label>,
        except: &HashSet<PromptId>,
    ) -> usize {
        let mut moved = 0;
        for (pi, p) in self.corpus.prompts.iter().enumerate() {
            if except.contains(&p.row.id) {
                continue;
            }
            for seg in &self.labelled.segs[pi] {
                let (a, b) = seg.unit_range;
                let changed = (a..=b).any(|k| {
                    before
                        .get(&(p.row.id, p.spans[k].start))
                        .is_some_and(|old| {
                            *old != self.corpus.states.labels[self.labelled.labels[pi][k].state]
                        })
                });
                if changed {
                    moved += 1;
                }
            }
        }
        moved
    }
}

// ---- local time ----

/// Day number in the machine's local time zone.
pub fn local_day(ts: u64) -> u64 {
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    unsafe { libc::localtime_r(&t, &mut tm) };
    (ts as i64 + tm.tm_gmtoff).div_euclid(DAY as i64).max(0) as u64
}

/// `YYYY-MM` of a timestamp (UTC; only used to stratify the gold sample).
pub fn month_key(ts: u64) -> String {
    let (y, m, _) = civil_from_days((ts / DAY) as i64);
    format!("{y:04}-{m:02}")
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD` to the epoch second at UTC midnight.
pub fn parse_date(s: &str) -> Option<u64> {
    let mut it = s.trim().split('-');
    let y: i64 = it.next()?.parse().ok()?;
    if !(1970..=9999).contains(&y) {
        return None;
    }
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    let leap = y.rem_euclid(4) == 0 && (y.rem_euclid(100) != 0 || y.rem_euclid(400) == 0);
    let days_in_month = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if it.next().is_some() || !(1..=days_in_month).contains(&d) {
        return None;
    }
    u64::try_from(days_from_civil(y, m, d) * DAY as i64).ok()
}

// ---- views ----

#[derive(Serialize, Clone, Debug)]
pub struct SegmentView {
    pub start: u32,
    pub end: u32,
    pub text: String,
    pub label: Label,
    pub label_name: String,
    pub confidence: f32,
    pub runner_up: Option<(Label, f32)>,
    pub owner_action: Option<i64>,
    pub why: Vec<String>,
    pub needs_review: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct UnitView {
    pub start: u32,
    pub end: u32,
    pub label: Label,
    pub confidence: f32,
}

#[derive(Serialize, Clone, Debug)]
pub struct PromptView {
    pub id: PromptId,
    pub source: String,
    pub ts: u64,
    pub kind: String,
    pub duration_s: Option<f64>,
    pub text: String,
    pub redacted: bool,
    pub segments: Vec<SegmentView>,
    pub units: Vec<UnitView>,
}

impl Engine {
    pub fn label_name(&self, l: &Label) -> String {
        match l {
            Label::Project(id) => self
                .registry()
                .find(id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| id.clone()),
            Label::Unfiled => "Unfiled".to_string(),
            Label::General => "General".to_string(),
            Label::Noise => "Noise".to_string(),
        }
    }

    pub fn segment_view(&self, pi: usize, seg: &Segment) -> SegmentView {
        SegmentView {
            start: seg.span.start,
            end: seg.span.end,
            text: seg
                .span
                .slice(&self.corpus.prompts[pi].row.text)
                .to_string(),
            label: seg.label.clone(),
            label_name: self.label_name(&seg.label),
            confidence: seg.confidence,
            runner_up: seg.runner_up.clone(),
            owner_action: seg.owner_action,
            why: seg.why.clone(),
            needs_review: Self::needs_review(seg),
        }
    }

    pub fn prompt_view(&self, id: &PromptId) -> Option<PromptView> {
        let pi = self.prompt_index(id)?;
        let p = &self.corpus.prompts[pi];
        let units = p
            .spans
            .iter()
            .zip(&self.labelled.labels[pi])
            .map(|(sp, l)| UnitView {
                start: sp.start,
                end: sp.end,
                label: self.corpus.states.labels[l.state].clone(),
                confidence: l.pin.map_or(l.post[l.state], |_| 1.0),
            })
            .collect();
        Some(PromptView {
            id: *id,
            source: p.row.source.clone(),
            ts: p.row.ts,
            kind: p.row.kind.clone(),
            duration_s: p.row.duration_s,
            text: p.row.text.clone(),
            redacted: p.row.redacted,
            segments: self.labelled.segs[pi]
                .iter()
                .map(|s| self.segment_view(pi, s))
                .collect(),
            units,
        })
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct ProjectCard {
    pub id: String,
    pub name: String,
    pub description: String,
    pub mode: String,
    pub owner_created: bool,
    pub prompts: usize,
    pub segments: usize,
    pub words: u32,
    pub last_ts: Option<u64>,
    pub review: usize,
    /// Prompts per week for the last 12 weeks, oldest first.
    pub spark: Vec<u32>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Overview {
    pub prompts: usize,
    pub segments: usize,
    pub auto_accepted: usize,
    pub review_total: usize,
    pub review_recent: usize,
    pub owner_labelled: usize,
    pub projects: Vec<ProjectCard>,
    /// General, Noise and Unfiled, as cards without a project page.
    pub other: Vec<ProjectCard>,
}

impl Engine {
    pub fn overview(&self, now: u64, recent_days: u64) -> Overview {
        let reg = self.registry();
        let mut cards: BTreeMap<String, ProjectCard> = BTreeMap::new();
        let mk =
            |id: String, name: String, description: String, mode: String, owner_created: bool| {
                ProjectCard {
                    id,
                    name,
                    description,
                    mode,
                    owner_created,
                    prompts: 0,
                    segments: 0,
                    words: 0,
                    last_ts: None,
                    review: 0,
                    spark: vec![0; 12],
                }
            };
        for p in &reg.projects {
            if p.role == super::registry::Role::Router {
                continue;
            }
            cards.insert(
                format!("project:{}", p.id),
                mk(
                    p.id.clone(),
                    p.name.clone(),
                    p.description.clone(),
                    p.mode.clone(),
                    p.origin == ProjOrigin::Owner,
                ),
            );
        }
        for (id, name) in [
            ("general", "General"),
            ("noise", "Noise"),
            ("unfiled", "Unfiled"),
        ] {
            cards.insert(
                id.to_string(),
                mk(
                    id.to_string(),
                    name.to_string(),
                    String::new(),
                    String::new(),
                    false,
                ),
            );
        }
        let cutoff = now.saturating_sub(recent_days * DAY);
        let mut total_segments = 0;
        let mut auto = 0;
        let mut review_total = 0;
        let mut review_recent = 0;
        let mut owner_labelled = 0;
        for (pi, seg) in self.all_segments() {
            let ts = self.corpus.prompts[pi].row.ts;
            total_segments += 1;
            let needs = Self::needs_review(seg);
            if seg.owner_action.is_some() {
                owner_labelled += 1;
            } else if !needs {
                auto += 1;
            }
            if needs {
                review_total += 1;
                if ts >= cutoff {
                    review_recent += 1;
                }
            }
            let Some(card) = cards.get_mut(&seg.label.to_wire()) else {
                continue;
            };
            card.segments += 1;
            card.words += seg.words;
            card.last_ts = Some(card.last_ts.map_or(ts, |t| t.max(ts)));
            if needs && ts >= cutoff {
                card.review += 1;
            }
        }
        // prompts per project (a prompt with two segments of one project counts once)
        for (pi, segs) in self.labelled.segs.iter().enumerate() {
            let ts = self.corpus.prompts[pi].row.ts;
            let mut seen: HashSet<String> = HashSet::new();
            for s in segs {
                let key = s.label.to_wire();
                if seen.insert(key.clone()) {
                    if let Some(card) = cards.get_mut(&key) {
                        card.prompts += 1;
                        let weeks_ago = now.saturating_sub(ts) / (7 * DAY);
                        if weeks_ago < 12 {
                            card.spark[(11 - weeks_ago) as usize] += 1;
                        }
                    }
                }
            }
        }
        let mut projects: Vec<ProjectCard> = Vec::new();
        let mut other = Vec::new();
        for (key, card) in cards {
            if key.starts_with("project:") {
                projects.push(card);
            } else {
                other.push(card);
            }
        }
        projects.sort_by(|a, b| {
            b.last_ts
                .cmp(&a.last_ts)
                .then(b.prompts.cmp(&a.prompts))
                .then(a.name.cmp(&b.name))
        });
        Overview {
            prompts: self.corpus.prompts.len(),
            segments: total_segments,
            auto_accepted: auto,
            review_total,
            review_recent,
            owner_labelled,
            projects,
            other,
        }
    }
}

// ---- review queue ----

#[derive(Serialize, Clone, Debug)]
pub struct ReviewItem {
    pub prompt: PromptId,
    pub ts: u64,
    pub start: u32,
    pub end: u32,
    pub text: String,
    pub label: Label,
    pub label_name: String,
    pub confidence: f32,
    pub runner_up: Option<(Label, f32)>,
    pub runner_up_name: Option<String>,
    pub why: Vec<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Cluster {
    pub id: String,
    pub name_hint: String,
    pub size: usize,
    pub days: usize,
    pub items: Vec<ReviewItem>,
}

#[derive(Serialize, Clone, Debug)]
pub struct MissingProject {
    pub project: String,
    pub pins: usize,
}

#[derive(Serialize, Clone, Debug)]
pub struct GoldItem {
    pub prompt: PromptId,
    pub ts: u64,
    pub done: bool,
}

const SNIPPET_CHARS: usize = 600;

fn snippet(s: &str) -> String {
    if s.chars().count() <= SNIPPET_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(SNIPPET_CHARS).collect();
    out.push('…');
    out
}

impl Engine {
    fn review_item(&self, pi: usize, seg: &Segment) -> ReviewItem {
        let p = &self.corpus.prompts[pi];
        ReviewItem {
            prompt: p.row.id,
            ts: p.row.ts,
            start: seg.span.start,
            end: seg.span.end,
            text: snippet(&self.segment_text(pi, seg)),
            label: seg.label.clone(),
            label_name: self.label_name(&seg.label),
            confidence: seg.confidence,
            runner_up: seg.runner_up.clone(),
            runner_up_name: seg.runner_up.as_ref().map(|(l, _)| self.label_name(l)),
            why: seg.why.clone(),
        }
    }

    /// Segments waiting for the owner, most urgent first: no project or under
    /// the floor, then the unsure ones, newest first inside each band.
    pub fn low_confidence(&self, now: u64, days: u64, limit: usize) -> Vec<ReviewItem> {
        let cutoff = now.saturating_sub(days * DAY);
        let mut items: Vec<(u8, usize, &Segment)> = self
            .all_segments()
            .filter(|(pi, s)| Self::needs_review(s) && self.corpus.prompts[*pi].row.ts >= cutoff)
            .map(|(pi, s)| {
                let band = if s.label == Label::Unfiled || s.confidence < REVIEW_FLOOR {
                    0
                } else {
                    1
                };
                (band, pi, s)
            })
            .collect();
        items.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(
                    self.corpus.prompts[b.1]
                        .row
                        .ts
                        .cmp(&self.corpus.prompts[a.1].row.ts),
                )
                .then(a.2.span.start.cmp(&b.2.span.start))
        });
        items
            .into_iter()
            .take(limit)
            .map(|(_, pi, s)| self.review_item(pi, s))
            .collect()
    }

    /// Groups of unfiled segments that read alike: a candidate new project each
    /// (at least 3 members, on at least 2 days).
    pub fn candidate_clusters(&self, threshold: f32, limit: usize) -> Vec<Cluster> {
        struct Group {
            centroid: Vec<f32>,
            members: Vec<(usize, usize)>, // (prompt idx, segment idx)
        }
        let mut groups: Vec<Group> = Vec::new();
        for (pi, segs) in self.labelled.segs.iter().enumerate() {
            for (si, seg) in segs.iter().enumerate() {
                if seg.label != Label::Unfiled || seg.owner_action.is_some() {
                    continue;
                }
                let v = self.segment_embedding(pi, seg);
                if v.iter().all(|x| *x == 0.0) {
                    continue;
                }
                let best = groups
                    .iter()
                    .enumerate()
                    .map(|(gi, g)| (gi, super::embed::dot(&g.centroid, &v)))
                    .max_by(|a, b| a.1.total_cmp(&b.1));
                match best {
                    Some((gi, c)) if c >= threshold => {
                        let g = &mut groups[gi];
                        let n = g.members.len() as f32;
                        for (x, y) in g.centroid.iter_mut().zip(&v) {
                            *x = (*x * n + y) / (n + 1.0);
                        }
                        super::embed::normalize(&mut g.centroid);
                        g.members.push((pi, si));
                    }
                    _ => groups.push(Group {
                        centroid: v,
                        members: vec![(pi, si)],
                    }),
                }
            }
        }
        let mut out: Vec<Cluster> = groups
            .into_iter()
            .filter_map(|g| {
                let days: HashSet<u64> = g
                    .members
                    .iter()
                    .map(|(pi, _)| local_day(self.corpus.prompts[*pi].row.ts))
                    .collect();
                if g.members.len() < 3 || days.len() < 2 {
                    return None;
                }
                let items: Vec<ReviewItem> = g
                    .members
                    .iter()
                    .map(|(pi, si)| self.review_item(*pi, &self.labelled.segs[*pi][*si]))
                    .collect();
                let mut key = String::new();
                let mut anchors: Vec<(PromptId, u32)> =
                    items.iter().map(|i| (i.prompt, i.start)).collect();
                anchors.sort();
                for (id, s) in anchors.iter().take(3) {
                    key.push_str(&id.hex()[..6]);
                    key.push_str(&s.to_string());
                }
                Some(Cluster {
                    id: key,
                    name_hint: self.name_hint(&items),
                    size: items.len(),
                    days: days.len(),
                    items: items.into_iter().take(40).collect(),
                })
            })
            .collect();
        out.sort_by(|a, b| b.size.cmp(&a.size).then(a.id.cmp(&b.id)));
        out.truncate(limit);
        out
    }

    fn segment_embedding(&self, pi: usize, seg: &Segment) -> Vec<f32> {
        let p = &self.corpus.prompts[pi];
        let (a, b) = seg.unit_range;
        let dim = p.emb[a].len();
        let mut v = vec![0f32; dim];
        for unit in &p.emb[a..=b] {
            for (x, y) in v.iter_mut().zip(unit) {
                *x += y;
            }
        }
        super::embed::normalize(&mut v);
        v
    }

    fn name_hint(&self, items: &[ReviewItem]) -> String {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for it in items {
            let mut seen = HashSet::new();
            for t in text::content_terms(&it.text) {
                if seen.insert(t.clone()) {
                    *counts.entry(t).or_default() += 1;
                }
            }
        }
        let mut terms: Vec<(String, usize)> = counts.into_iter().collect();
        terms.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        terms
            .into_iter()
            .take(2)
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Projects the owner has labelled that are no longer in the registry (renamed
    /// or removed in `projects.md`): the inbox proposes a merge instead of orphaning.
    pub fn missing_projects(&self) -> Vec<MissingProject> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for pins in self.owner.pins.values() {
            for pin in pins {
                if let Label::Project(id) = &pin.label {
                    if self.registry().find(id).is_none() {
                        *counts.entry(id.clone()).or_default() += 1;
                    }
                }
            }
        }
        counts
            .into_iter()
            .map(|(project, pins)| MissingProject { project, pins })
            .collect()
    }
}

/// A stratified, deterministic sample of prompts for Gold mode: spread across all
/// months in proportion, at least one per month, in a fixed pseudo-random order.
pub fn pick_gold_sample(prompts: &[&PromptRow], n: usize) -> Vec<(PromptId, String)> {
    let mut by_month: BTreeMap<String, Vec<&PromptRow>> = BTreeMap::new();
    for p in prompts.iter().filter(|p| text::word_count(&p.text) >= 5) {
        by_month.entry(month_key(p.ts)).or_default().push(p);
    }
    let total: usize = by_month.values().map(Vec::len).sum();
    if total == 0 || n == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (month, mut ps) in by_month {
        ps.sort_by_key(|p| *p.id.as_bytes());
        let share = ((ps.len() as f64 / total as f64) * n as f64).round() as usize;
        let take = share.max(1).min(ps.len());
        for p in ps.into_iter().take(take) {
            out.push((p.id, month.clone()));
        }
    }
    // fixed interleaving so the review order is not by month
    out.sort_by_key(|(id, _)| *id.as_bytes());
    out.truncate(n.max(1) + 12);
    out
}

impl Engine {
    /// Gold sample prompts and whether the owner has already labelled all of each.
    pub fn gold_items(&self, sample: &[(PromptId, String)]) -> Vec<GoldItem> {
        sample
            .iter()
            .filter_map(|(id, _)| {
                let pi = self.prompt_index(id)?;
                let p = &self.corpus.prompts[pi];
                let done = !p.spans.is_empty()
                    && p.spans.iter().all(|sp| {
                        self.owner
                            .pin_for(id, *sp)
                            .is_some_and(|pin| pin.origin == super::owner::Origin::Gold)
                    });
                Some(GoldItem {
                    prompt: *id,
                    ts: p.row.ts,
                    done,
                })
            })
            .collect()
    }

    /// One-line-per-project summary used by `sync --dry-run`.
    pub fn dry_run_summary(&self, now: u64, recent_days: u64) -> DryRun {
        let cutoff = now.saturating_sub(recent_days * DAY);
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut recent_segments = 0;
        let mut recent_review = 0;
        for (pi, seg) in self.all_segments() {
            if self.corpus.prompts[pi].row.ts < cutoff {
                continue;
            }
            recent_segments += 1;
            *counts.entry(self.label_name(&seg.label)).or_default() += 1;
            if Self::needs_review(seg) {
                recent_review += 1;
            }
        }
        let mut per_label: Vec<(String, usize)> = counts.into_iter().collect();
        per_label.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        DryRun {
            prompts: self.corpus.prompts.len(),
            recent_days,
            recent_prompts: self
                .corpus
                .prompts
                .iter()
                .filter(|p| p.row.ts >= cutoff)
                .count(),
            recent_segments,
            recent_review,
            per_label,
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct DryRun {
    pub prompts: usize,
    pub recent_days: u64,
    pub recent_prompts: usize,
    pub recent_segments: usize,
    pub recent_review: usize,
    pub per_label: Vec<(String, usize)>,
}

impl DryRun {
    pub fn review_share(&self) -> f64 {
        if self.recent_segments == 0 {
            0.0
        } else {
            self.recent_review as f64 / self.recent_segments as f64
        }
    }
}

/// Builds the base project list: `projects.md` plus repo terms.
pub fn base_projects(
    md: &str,
    routers: &[String],
    repo_root: Option<&std::path::Path>,
) -> Vec<Project> {
    let mut projects = super::registry::parse_projects_md(md, routers);
    if let Some(root) = repo_root {
        for p in projects.iter_mut() {
            p.repo_terms = super::registry::read_repo_terms(root, p);
        }
    }
    projects
}

#[cfg(test)]
mod date_tests {
    use super::parse_date;

    #[test]
    fn parses_only_real_calendar_dates() {
        assert!(parse_date("2026-02-28").is_some());
        assert!(parse_date("2024-02-29").is_some());
        assert!(parse_date("2026-02-29").is_none());
        assert!(parse_date("2026-02-31").is_none());
        assert!(parse_date("2026-04-31").is_none());
    }

    #[test]
    fn years_outside_the_supported_range_are_rejected_without_overflow() {
        assert!(parse_date("300000000000-01-01").is_none());
        assert!(parse_date("9223372036854775807-12-31").is_none());
        assert!(parse_date("1969-12-31").is_none());
        assert!(parse_date("10000-01-01").is_none());
        assert!(parse_date("1970-01-01").is_some());
        assert!(parse_date("9999-12-31").is_some());
    }
}
