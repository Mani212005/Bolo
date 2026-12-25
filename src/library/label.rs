//! The labeller: one sticky-label pass per prompt decides which project each
//! sentence belongs to. "Sticky" means the most likely label sequence prefers to
//! stay on one project unless the evidence says to switch, so a prompt that hops
//! between projects comes out as a few segments, and the split and the labels are
//! decided together.
//!
//! Evidence for a sentence: a project name (tolerating speech-to-text errors),
//! the project's vocabulary, similarity to sentences the owner has labelled,
//! cues for fleet-wide rules and for personal notes, and the previous prompt's
//! last label (decaying with the gap). The owner's pins are hard: every other
//! label scores minus infinity there, and the labeller never trains on its own
//! guesses (only on pins).

use super::embed::dot;
use super::owner::OwnerState;
use super::registry::{Registry, Role, Vocab};
use super::store::PromptRow;
use super::text::{self, AliasForm};
use super::types::{Label, PromptId, Span};
use std::collections::HashSet;

const PIN_NEG: f64 = -1.0e6;

/// The labeller's knobs. The first six are what `eval --tune` refits.
#[derive(Clone, Debug, PartialEq)]
pub struct Weights {
    pub alias: f64,
    pub vocab: f64,
    pub sim: f64,
    pub carry: f64,
    pub switch: f64,
    pub floor: f64,
    /// Weight of the General and Noise cues (fixed).
    pub cue: f64,
    /// Softmax temperature for confidences (fixed).
    pub temp: f64,
    /// Seconds over which the carried-over label fades (fixed).
    pub tau: f64,
}

/// The defaults were fitted on one synthetic corpus (seed 111) by sweeping the
/// similarity weight and the temperature for the best calibration (lowest ECE with
/// auto-accept coverage near the target); the success-measure test then scores them
/// on a different corpus. `bolo library eval --tune` refits them on the owner's own
/// gold labels.
impl Default for Weights {
    fn default() -> Self {
        Weights {
            alias: 4.0,
            vocab: 2.5,
            sim: 3.0,
            carry: 1.6,
            switch: 2.5,
            floor: 0.8,
            cue: 2.5,
            temp: 0.5,
            tau: 1200.0,
        }
    }
}

impl Weights {
    pub fn tunable(&self) -> [f64; 6] {
        [
            self.alias,
            self.vocab,
            self.sim,
            self.carry,
            self.switch,
            self.floor,
        ]
    }

    pub fn with_tunable(&self, v: [f64; 6]) -> Weights {
        Weights {
            alias: v[0],
            vocab: v[1],
            sim: v[2],
            carry: v[3],
            switch: v[4],
            floor: v[5],
            ..self.clone()
        }
    }
}

// ---- the lattice ----

/// A chain of `n` sentences over `s` labels.
pub struct Lattice {
    pub n: usize,
    pub s: usize,
    /// `emit[i * s + y]`: how well label `y` explains sentence `i` (log scale).
    pub emit: Vec<f64>,
    /// Prior over the first sentence's label.
    pub init: Vec<f64>,
    /// `pen[i]`: cost of changing label between sentence `i-1` and `i` (`pen[0]` unused).
    pub pen: Vec<f64>,
}

impl Lattice {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn path_score(&self, path: &[usize]) -> f64 {
        let mut total = self.init[path[0]];
        for (i, &y) in path.iter().enumerate() {
            total += self.emit[i * self.s + y];
            if i > 0 && path[i - 1] != y {
                total -= self.pen[i];
            }
        }
        total
    }

    /// The best label sequence.
    pub fn viterbi(&self) -> Vec<usize> {
        let (n, s) = (self.n, self.s);
        if n == 0 {
            return Vec::new();
        }
        let mut score = vec![0f64; n * s];
        let mut back = vec![0usize; n * s];
        for (y, sc) in score.iter_mut().take(s).enumerate() {
            *sc = self.init[y] + self.emit[y];
        }
        for i in 1..n {
            // best and second-best previous states, so "any other label" is O(1)
            let prev: Vec<f64> = score[(i - 1) * s..i * s].to_vec();
            let mut best = (f64::NEG_INFINITY, 0usize);
            let mut second = (f64::NEG_INFINITY, 0usize);
            for (y, &v) in prev.iter().enumerate() {
                if v > best.0 {
                    second = best;
                    best = (v, y);
                } else if v > second.0 {
                    second = (v, y);
                }
            }
            for y in 0..s {
                let stay = prev[y];
                let other = if best.1 == y { second } else { best };
                let switch = other.0 - self.pen[i];
                let (v, from) = if stay >= switch {
                    (stay, y)
                } else {
                    (switch, other.1)
                };
                score[i * s + y] = v + self.emit[i * s + y];
                back[i * s + y] = from;
            }
        }
        let last = &score[(n - 1) * s..];
        let mut y = (0..s)
            .max_by(|a, b| last[*a].total_cmp(&last[*b]).then(b.cmp(a)))
            .unwrap_or(0);
        let mut path = vec![0usize; n];
        for i in (0..n).rev() {
            path[i] = y;
            if i > 0 {
                y = back[i * s + y];
            }
        }
        path
    }

    /// Posterior probability of each label at each sentence (forward-backward).
    pub fn marginals(&self) -> Vec<f64> {
        let (n, s) = (self.n, self.s);
        if n == 0 {
            return Vec::new();
        }
        let lse = |xs: &mut dyn Iterator<Item = f64>| -> f64 {
            let v: Vec<f64> = xs.collect();
            let m = v.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            if m == f64::NEG_INFINITY {
                return m;
            }
            m + v.iter().map(|x| (x - m).exp()).sum::<f64>().ln()
        };
        let mut alpha = vec![0f64; n * s];
        for (y, a) in alpha.iter_mut().take(s).enumerate() {
            *a = self.init[y] + self.emit[y];
        }
        for i in 1..n {
            for y in 0..s {
                // stay: alpha[y]; switch: every other label, minus the penalty
                let stay = alpha[(i - 1) * s + y];
                let others = lse(&mut (0..s).filter(|&z| z != y).map(|z| alpha[(i - 1) * s + z]));
                let into = lse(&mut [stay, others - self.pen[i]].into_iter());
                alpha[i * s + y] = into + self.emit[i * s + y];
            }
        }
        let mut beta = vec![0f64; n * s]; // beta[n-1] = 0
        for i in (0..n - 1).rev() {
            for y in 0..s {
                let stay = self.emit[(i + 1) * s + y] + beta[(i + 1) * s + y];
                let others = lse(&mut (0..s)
                    .filter(|&z| z != y)
                    .map(|z| self.emit[(i + 1) * s + z] + beta[(i + 1) * s + z]));
                beta[i * s + y] = lse(&mut [stay, others - self.pen[i + 1]].into_iter());
            }
        }
        let mut out = vec![0f64; n * s];
        for i in 0..n {
            let row: Vec<f64> = (0..s).map(|y| alpha[i * s + y] + beta[i * s + y]).collect();
            let m = row.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            let z: f64 = row.iter().map(|x| (x - m).exp()).sum();
            for y in 0..s {
                out[i * s + y] = (row[y] - m).exp() / z;
            }
        }
        out
    }
}

// ---- states and features ----

/// The labels a unit can take: every work project, then General, Noise, Unfiled.
#[derive(Clone, Debug)]
pub struct StateSet {
    pub labels: Vec<Label>,
    /// Registry index of each project state (`None` for the three fixed states).
    pub project_idx: Vec<Option<usize>>,
}

impl StateSet {
    pub fn new(reg: &Registry) -> StateSet {
        let mut labels = Vec::new();
        let mut project_idx = Vec::new();
        for (i, p) in reg.projects.iter().enumerate() {
            if p.role == Role::Work {
                labels.push(Label::Project(p.id.clone()));
                project_idx.push(Some(i));
            }
        }
        for l in [Label::General, Label::Noise, Label::Unfiled] {
            labels.push(l);
            project_idx.push(None);
        }
        StateSet {
            labels,
            project_idx,
        }
    }

    pub fn len(&self) -> usize {
        self.labels.len()
    }

    pub fn index(&self, l: &Label, reg: &Registry) -> Option<usize> {
        let resolved = match l {
            Label::Project(id) => Label::Project(reg.resolve(id).to_string()),
            other => other.clone(),
        };
        self.labels.iter().position(|x| *x == resolved)
    }

    pub fn general(&self) -> usize {
        self.len() - 3
    }
    pub fn noise(&self) -> usize {
        self.len() - 2
    }
    pub fn unfiled(&self) -> usize {
        self.len() - 1
    }
}

/// Per-sentence evidence that does not depend on the owner's labels.
#[derive(Clone, Debug, Default)]
pub struct UnitFeat {
    /// `(registry project index, score, matched text)`: best per project.
    pub alias: Vec<(usize, f32, String)>,
    /// `(registry project index, score, matched terms)`.
    pub vocab: Vec<(usize, f32, Vec<String>)>,
    pub general: f32,
    pub noise: f32,
    pub switch: f32,
    pub words: u32,
    pub weak_project: Option<(usize, f32)>,
}

pub struct FeatCtx<'a> {
    pub forms: &'a [(usize, AliasForm)],
    pub alias_forms: &'a [AliasForm],
    pub vocab: &'a Vocab,
    pub n_registry: usize,
}

impl<'a> FeatCtx<'a> {
    pub fn new(
        forms: &'a [(usize, AliasForm)],
        alias_forms: &'a [AliasForm],
        vocab: &'a Vocab,
        n_registry: usize,
    ) -> Self {
        FeatCtx {
            forms,
            alias_forms,
            vocab,
            n_registry,
        }
    }
}

pub fn alias_forms_only(forms: &[(usize, AliasForm)]) -> Vec<AliasForm> {
    forms.iter().map(|(_, f)| f.clone()).collect()
}

pub fn unit_features(prompt_text: &str, span: Span, ctx: &FeatCtx) -> UnitFeat {
    let unit = span.slice(prompt_text);
    let toks = text::tokenize(unit);
    let mut feat = UnitFeat {
        words: text::word_count(unit) as u32,
        general: text::general_cue(unit),
        noise: text::noise_cue(unit),
        switch: text::switch_cue(unit),
        ..Default::default()
    };
    let mut best: Vec<Option<(f32, String)>> = vec![None; ctx.n_registry];
    for (score, sp, ai) in text::alias_matches(&toks, ctx.alias_forms) {
        let project = ctx.forms[ai].0;
        if best[project].as_ref().is_none_or(|b| score > b.0) {
            best[project] = Some((score, sp.slice(unit).to_string()));
        }
    }
    for (p, b) in best.into_iter().enumerate() {
        if let Some((s, t)) = b {
            feat.alias.push((p, s, t));
        }
    }
    let terms: Vec<String> = text::content_terms(unit);
    let set: HashSet<&str> = terms.iter().map(String::as_str).collect();
    for p in 0..ctx.n_registry {
        let (s, hit) = ctx.vocab.score(p, &set);
        if s > 0.05 {
            feat.vocab.push((p, s, hit));
        }
    }
    feat
}

/// One prompt with its sentences and their evidence.
pub struct PromptData {
    pub row: PromptRow,
    pub spans: Vec<Span>,
    pub feats: Vec<UnitFeat>,
    pub emb: Vec<Vec<f32>>,
}

/// The owner's labelled sentences, by label: what similarity is measured against.
#[derive(Default)]
pub struct Examples {
    /// `(state, embedding, prompt)`.
    pub items: Vec<(usize, Vec<f32>, PromptId)>,
    pub states: usize,
}

impl Examples {
    pub fn build(
        prompts: &[PromptData],
        owner: &OwnerState,
        states: &StateSet,
        reg: &Registry,
    ) -> Examples {
        let mut items = Vec::new();
        for p in prompts {
            if !owner.pins.contains_key(&p.row.id) {
                continue;
            }
            for (i, span) in p.spans.iter().enumerate() {
                if let Some(pin) = owner.pin_for(&p.row.id, *span) {
                    if p.emb[i].iter().all(|x| *x == 0.0) {
                        continue;
                    }
                    if let Some(state) = states.index(&pin.label, reg) {
                        items.push((state, p.emb[i].clone(), p.row.id));
                    }
                }
            }
        }
        Examples {
            items,
            states: states.len(),
        }
    }

    /// Per state: the mean of the two nearest examples' cosines, then centred across
    /// the states that have examples. States without examples get 0 (no opinion).
    pub fn evidence(&self, emb: &[f32], exclude: Option<&PromptId>) -> Vec<f32> {
        let mut top: Vec<[f32; 2]> = vec![[f32::NEG_INFINITY; 2]; self.states];
        let mut any = vec![false; self.states];
        if emb.iter().all(|x| *x == 0.0) {
            return vec![0.0; self.states];
        }
        for (state, v, pid) in &self.items {
            if exclude == Some(pid) {
                continue;
            }
            let c = dot(emb, v);
            any[*state] = true;
            let t = &mut top[*state];
            if c > t[0] {
                t[1] = t[0];
                t[0] = c;
            } else if c > t[1] {
                t[1] = c;
            }
        }
        let scores: Vec<Option<f32>> = (0..self.states)
            .map(|s| {
                if !any[s] {
                    None
                } else if top[s][1] == f32::NEG_INFINITY {
                    Some(top[s][0])
                } else {
                    Some((top[s][0] + top[s][1]) / 2.0)
                }
            })
            .collect();
        let have: Vec<f32> = scores.iter().flatten().copied().collect();
        if have.len() < 2 {
            return vec![0.0; self.states];
        }
        let mean = have.iter().sum::<f32>() / have.len() as f32;
        scores.iter().map(|s| s.map_or(0.0, |v| v - mean)).collect()
    }
}

// ---- labelling a prompt ----

#[derive(Clone, Debug)]
pub struct UnitLabel {
    pub state: usize,
    /// Posterior over states.
    pub post: Vec<f32>,
    /// The action that pinned this sentence, if the owner did.
    pub pin: Option<i64>,
    pub weak: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Carry {
    pub state: usize,
    pub gap_secs: f64,
}

/// Labels every sentence of `p`. `carry` is the previous prompt's last label.
#[allow(clippy::too_many_arguments)]
pub fn label_prompt(
    p: &PromptData,
    states: &StateSet,
    reg: &Registry,
    w: &Weights,
    owner: &OwnerState,
    examples: &Examples,
    carry: Option<Carry>,
    exclude_examples_of: Option<&PromptId>,
) -> Vec<UnitLabel> {
    let n = p.spans.len();
    let s = states.len();
    if n == 0 {
        return Vec::new();
    }
    let mut emit = vec![0f64; n * s];
    let mut pen = vec![0f64; n];
    let mut pins: Vec<Option<(usize, i64)>> = vec![None; n];
    for i in 0..n {
        let f = &p.feats[i];
        let sim = if examples.items.is_empty() {
            vec![0f32; s]
        } else {
            examples.evidence(&p.emb[i], exclude_examples_of)
        };
        for y in 0..s {
            let mut e = 0.0;
            if let Some(ri) = states.project_idx[y] {
                if let Some((_, a, _)) = f.alias.iter().find(|(pi, _, _)| *pi == ri) {
                    e += w.alias * *a as f64;
                }
                if let Some((_, v, _)) = f.vocab.iter().find(|(pi, _, _)| *pi == ri) {
                    e += w.vocab * *v as f64;
                }
                e += w.sim * sim[y] as f64;
            } else if y == states.general() {
                e += w.cue * f.general as f64 + w.sim * sim[y] as f64;
            } else if y == states.noise() {
                e += w.cue * f.noise as f64 + w.sim * sim[y] as f64;
            } else {
                e += w.floor;
            }
            emit[i * s + y] = e / w.temp;
        }
        pen[i] = if i == 0 {
            0.0
        } else {
            w.switch * (1.0 - 0.8 * f.switch as f64) / w.temp
        };
        if let Some(pin) = owner.pin_for(&p.row.id, p.spans[i]) {
            if let Some(y) = states.index(&pin.label, reg) {
                pins[i] = Some((y, pin.action_id));
                for z in 0..s {
                    if z != y {
                        emit[i * s + z] = PIN_NEG;
                    }
                }
            }
        }
    }
    let mut init = vec![0f64; s];
    if let Some(c) = carry {
        if c.state != states.unfiled() && c.state != states.noise() && c.state != states.general() {
            init[c.state] = w.carry * (-c.gap_secs.max(0.0) / w.tau).exp() / w.temp;
        }
    }
    let mut lat = Lattice {
        n,
        s,
        emit,
        init,
        pen,
    };
    let baseline = lat.viterbi();
    let marg = lat.marginals();
    // Firstmate examples can suggest a project for otherwise Unfiled units. Keep
    // the baseline confidence so weak evidence remains a suggestion to review.
    let path = if p.feats.iter().any(|f| f.weak_project.is_some()) {
        let mut use_weak = false;
        for (i, &state) in baseline.iter().enumerate() {
            let emissions = &mut lat.emit[i * s..(i + 1) * s];
            let target = p.feats[i]
                .weak_project
                .filter(|_| state == states.unfiled() && pins[i].is_none())
                .and_then(|(project, similarity)| {
                    let y = states
                        .project_idx
                        .iter()
                        .position(|idx| *idx == Some(project))?;
                    emissions[y] += 0.5 * w.sim * f64::from(similarity) / w.temp;
                    use_weak = true;
                    Some(y)
                });
            for (y, emission) in emissions.iter_mut().enumerate() {
                if y != state && Some(y) != target {
                    *emission = PIN_NEG;
                }
            }
        }
        if use_weak {
            lat.viterbi()
        } else {
            baseline.clone()
        }
    } else {
        baseline.clone()
    };
    (0..n)
        .map(|i| UnitLabel {
            state: path[i],
            weak: path[i] != baseline[i],
            post: (0..s).map(|y| marg[i * s + y] as f32).collect(),
            pin: pins[i].filter(|(y, _)| *y == path[i]).map(|(_, id)| id),
        })
        .collect()
}

// ---- segments ----

#[derive(Clone, Debug)]
pub struct Segment {
    pub span: Span,
    pub label: Label,
    pub confidence: f32,
    pub runner_up: Option<(Label, f32)>,
    /// The action that pinned the whole segment, if the owner did.
    pub owner_action: Option<i64>,
    pub why: Vec<String>,
    pub unit_range: (usize, usize),
    pub words: u32,
}

/// Maximal runs of one label, with a word-weighted confidence.
pub fn segments(
    p: &PromptData,
    labels: &[UnitLabel],
    states: &StateSet,
    reg: &Registry,
    carried: Option<usize>,
) -> Vec<Segment> {
    let mut out = Vec::new();
    let n = labels.len();
    let mut i = 0;
    while i < n {
        let mut j = i;
        while j + 1 < n && labels[j + 1].state == labels[i].state {
            j += 1;
        }
        let state = labels[i].state;
        let mut wsum = 0f32;
        let mut conf = 0f32;
        let mut alt = vec![0f32; states.len()];
        let mut words = 0u32;
        let mut named = false;
        let mut why: Vec<String> = Vec::new();
        #[allow(clippy::needless_range_loop)]
        for k in i..=j {
            let wt = p.feats[k].words.max(1) as f32;
            wsum += wt;
            words += p.feats[k].words;
            conf += wt * labels[k].post[state];
            for (y, a) in alt.iter_mut().enumerate() {
                *a += wt * labels[k].post[y];
            }
            if let Some(ri) = states.project_idx[state] {
                if let Some((_, _, t)) = p.feats[k].alias.iter().find(|(pi, _, _)| *pi == ri) {
                    named = true;
                    let note = format!("names \"{t}\"");
                    if !why.contains(&note) {
                        why.push(note);
                    }
                }
                if let Some((_, _, terms)) = p.feats[k].vocab.iter().find(|(pi, _, _)| *pi == ri) {
                    named = true;
                    let note = format!(
                        "vocabulary: {}",
                        terms.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
                    );
                    if !why.contains(&note) {
                        why.push(note);
                    }
                }
            }
        }
        let confidence = if (i..=j).all(|k| labels[k].pin.is_some()) {
            1.0
        } else {
            conf / wsum
        };
        let owner_action = labels[i]
            .pin
            .filter(|_| (i..=j).all(|k| labels[k].pin.is_some()));
        let runner_up = (0..states.len())
            .filter(|y| *y != state)
            .max_by(|a, b| alt[*a].total_cmp(&alt[*b]))
            .filter(|y| alt[*y] / wsum > 0.02)
            .map(|y| (states.labels[y].clone(), alt[y] / wsum));
        if owner_action.is_some() {
            why.insert(0, "you labelled this".to_string());
        } else {
            if labels[i..=j].iter().any(|label| label.weak) {
                why.push("similar to a prompt linked to a local Firstmate brief".to_string());
            }
            if carried == Some(state) && i == 0 && !named {
                why.push("carried over from the previous prompt".to_string());
            }
            if why.is_empty() && state != states.unfiled() {
                why.push(
                    "similar to sentences you labelled, or staying with the previous label"
                        .to_string(),
                );
            }
        }
        let _ = reg;
        out.push(Segment {
            span: Span::new(p.spans[i].start as usize, p.spans[j].end as usize),
            label: states.labels[state].clone(),
            confidence,
            runner_up,
            owner_action,
            why,
            unit_range: (i, j),
            words,
        });
        i = j + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tiny deterministic generator for the differential tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn f(&mut self) -> f64 {
            (self.next() % 20000) as f64 / 1000.0 - 10.0
        }
    }

    fn random_lattice(r: &mut Rng, n: usize, s: usize) -> Lattice {
        Lattice {
            n,
            s,
            emit: (0..n * s).map(|_| r.f()).collect(),
            init: (0..s).map(|_| r.f() / 3.0).collect(),
            pen: (0..n).map(|_| (r.f() + 10.0) / 3.0).collect(),
        }
    }

    fn all_paths(n: usize, s: usize) -> Vec<Vec<usize>> {
        let mut out = vec![Vec::new()];
        for _ in 0..n {
            out = out
                .into_iter()
                .flat_map(|p| {
                    (0..s).map(move |y| {
                        let mut q = p.clone();
                        q.push(y);
                        q
                    })
                })
                .collect();
        }
        out
    }

    /// Differential test: the dynamic programme against enumerating every path.
    #[test]
    fn viterbi_finds_the_best_path_among_all_paths() {
        let mut r = Rng(0x9e3779b97f4a7c15);
        for case in 0..300 {
            let n = 1 + (r.next() % 6) as usize;
            let s = 1 + (r.next() % 4) as usize;
            let lat = random_lattice(&mut r, n, s);
            let best_score = all_paths(n, s)
                .iter()
                .map(|p| lat.path_score(p))
                .fold(f64::NEG_INFINITY, f64::max);
            let got = lat.viterbi();
            assert!(
                (lat.path_score(&got) - best_score).abs() < 1e-9,
                "case {case} n={n} s={s}: viterbi {} vs best {best_score}",
                lat.path_score(&got)
            );
        }
    }

    /// Differential test: forward-backward marginals against summing over every path.
    #[test]
    fn marginals_match_a_sum_over_all_paths() {
        let mut r = Rng(0xdeadbeefcafef00d);
        for case in 0..200 {
            let n = 1 + (r.next() % 5) as usize;
            let s = 2 + (r.next() % 3) as usize;
            let lat = random_lattice(&mut r, n, s);
            let paths = all_paths(n, s);
            let m = paths
                .iter()
                .map(|p| lat.path_score(p))
                .fold(f64::NEG_INFINITY, f64::max);
            let z: f64 = paths.iter().map(|p| (lat.path_score(p) - m).exp()).sum();
            let mut expect = vec![0f64; n * s];
            for p in &paths {
                let w = (lat.path_score(p) - m).exp() / z;
                for (i, &y) in p.iter().enumerate() {
                    expect[i * s + y] += w;
                }
            }
            let got = lat.marginals();
            for k in 0..n * s {
                assert!(
                    (got[k] - expect[k]).abs() < 1e-9,
                    "case {case} n={n} s={s} cell {k}: {} vs {}",
                    got[k],
                    expect[k]
                );
            }
            for i in 0..n {
                let row: f64 = (0..s).map(|y| got[i * s + y]).sum();
                assert!((row - 1.0).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn a_pin_overrides_any_amount_of_evidence() {
        let s = 3;
        let n = 4;
        let mut emit = vec![0f64; n * s];
        for i in 0..n {
            emit[i * s] = 50.0; // strong evidence for label 0 everywhere
        }
        // pin sentence 2 to label 1
        emit[2 * s] = PIN_NEG;
        emit[2 * s + 2] = PIN_NEG;
        let lat = Lattice {
            n,
            s,
            emit,
            init: vec![0.0; s],
            pen: vec![2.5; n],
        };
        let path = lat.viterbi();
        assert_eq!(path[2], 1);
        assert_eq!(path[0], 0);
        let m = lat.marginals();
        assert!(m[2 * s + 1] > 0.999999);
    }

    #[test]
    fn stickiness_keeps_one_label_unless_evidence_pays_for_the_switch() {
        let s = 2;
        let n = 3;
        // sentence 1 mildly prefers label 1; staying is cheaper than two switches
        let mut emit = vec![0f64; n * s];
        emit[0] = 4.0;
        emit[s + 1] = 1.0;
        emit[2 * s] = 4.0;
        let lat = Lattice {
            n,
            s,
            emit: emit.clone(),
            init: vec![0.0; s],
            pen: vec![2.5; n],
        };
        assert_eq!(lat.viterbi(), vec![0, 0, 0]);
        // strong evidence pays for the switch (and the switch back)
        emit[s + 1] = 8.0;
        let lat = Lattice {
            n,
            s,
            emit,
            init: vec![0.0; s],
            pen: vec![2.5; n],
        };
        assert_eq!(lat.viterbi(), vec![0, 1, 0]);
    }

    // ---- the prompt-level labeller ----

    use crate::library::registry::{parse_projects_md, OwnerRegistry};

    struct World {
        reg: Registry,
        states: StateSet,
        feats_ctx_forms: Vec<(usize, AliasForm)>,
        alias_forms: Vec<AliasForm>,
        vocab: Vocab,
    }

    fn world() -> World {
        let md = "- Tidepool - analytics dashboard for tide tables and harbor depth charts\n\
                  - Orchard - grocery delivery app with produce baskets and checkout\n\
                  - Lumen - photo editing studio with filters and exports\n";
        let reg = Registry::build(parse_projects_md(md, &[]), &OwnerRegistry::default());
        let states = StateSet::new(&reg);
        let forms = reg.alias_forms();
        let alias_forms = alias_forms_only(&forms);
        let vocab = reg.vocab();
        World {
            reg,
            states,
            feats_ctx_forms: forms,
            alias_forms,
            vocab,
        }
    }

    fn prompt(w: &World, ts: u64, text: &str) -> PromptData {
        let ctx = FeatCtx::new(
            &w.feats_ctx_forms,
            &w.alias_forms,
            &w.vocab,
            w.reg.projects.len(),
        );
        let spans = text::split_units(text, &|_| false);
        let feats = spans
            .iter()
            .map(|s| unit_features(text, *s, &ctx))
            .collect();
        let emb = spans.iter().map(|_| vec![0f32; 4]).collect();
        PromptData {
            row: PromptRow {
                rowid: 0,
                id: PromptId::derive("t", ts, text),
                source: "t".into(),
                ts,
                kind: "dictation".into(),
                text: text.into(),
                duration_s: None,
                image_count: 0,
                redacted: false,
            },
            spans,
            feats,
            emb,
        }
    }

    fn labels_of(w: &World, p: &PromptData, carry: Option<Carry>) -> Vec<Label> {
        let out = label_prompt(
            p,
            &w.states,
            &w.reg,
            &Weights::default(),
            &OwnerState::default(),
            &Examples::default(),
            carry,
            None,
        );
        out.iter()
            .map(|u| w.states.labels[u.state].clone())
            .collect()
    }

    #[test]
    fn a_spoken_name_labels_its_sentence_and_the_rest_stays_with_it() {
        let w = world();
        let p = prompt(&w, 1, "Fix the checkout totals in Orchard before the weekend release. Then rerun the tests for it and look at the logs.");
        let l = labels_of(&w, &p, None);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0], Label::Project("orchard".into()));
        assert_eq!(
            l[1],
            Label::Project("orchard".into()),
            "no new evidence: stay"
        );
    }

    #[test]
    fn a_prompt_that_hops_between_projects_splits_into_segments() {
        let w = world();
        let p = prompt(
            &w,
            1,
            "In Tidepool, add a depth chart legend for the harbor view today. Separately, the Lumen export dialog should remember the last filter.",
        );
        let l = labels_of(&w, &p, None);
        assert_eq!(
            l,
            vec![
                Label::Project("tidepool".into()),
                Label::Project("lumen".into())
            ]
        );
        let out = label_prompt(
            &p,
            &w.states,
            &w.reg,
            &Weights::default(),
            &OwnerState::default(),
            &Examples::default(),
            None,
            None,
        );
        let segs = segments(&p, &out, &w.states, &w.reg, None);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].span.start, 0);
        assert!(segs[1].span.start > segs[0].span.end - 1);
        assert_eq!(segs[1].span.end as usize, p.row.text.len());
        assert!(
            segs[0]
                .why
                .iter()
                .any(|w| w.contains("Tidepool") || w.contains("tidepool")),
            "{:?}",
            segs[0].why
        );
    }

    #[test]
    fn with_no_evidence_a_sentence_is_unfiled_but_a_recent_project_carries_over() {
        let w = world();
        let p = prompt(
            &w,
            1,
            "Make it a little faster than it is right now please.",
        );
        assert_eq!(labels_of(&w, &p, None), vec![Label::Unfiled]);
        let orchard = w
            .states
            .index(&Label::Project("orchard".into()), &w.reg)
            .unwrap();
        let soon = Carry {
            state: orchard,
            gap_secs: 120.0,
        };
        assert_eq!(
            labels_of(&w, &p, Some(soon)),
            vec![Label::Project("orchard".into())]
        );
        let stale = Carry {
            state: orchard,
            gap_secs: 6.0 * 3600.0,
        };
        assert_eq!(
            labels_of(&w, &p, Some(stale)),
            vec![Label::Unfiled],
            "a long gap forgets the previous project"
        );
    }

    #[test]
    fn carry_over_never_continues_noise_general_or_unfiled() {
        let w = world();
        let p = prompt(
            &w,
            1,
            "Make it a little faster than it is right now please.",
        );
        for state in [w.states.noise(), w.states.general(), w.states.unfiled()] {
            let l = labels_of(
                &w,
                &p,
                Some(Carry {
                    state,
                    gap_secs: 10.0,
                }),
            );
            assert_eq!(l, vec![Label::Unfiled]);
        }
    }

    #[test]
    fn fleet_wide_rules_and_personal_notes_get_their_own_labels() {
        let w = world();
        let p = prompt(
            &w,
            1,
            "From now on always run the tests across the fleet before you push anything.",
        );
        assert_eq!(labels_of(&w, &p, None), vec![Label::General]);
        let p = prompt(
            &w,
            2,
            "Tell him dinner is at eight tonight and bring the groceries.",
        );
        assert_eq!(labels_of(&w, &p, None), vec![Label::Noise]);
    }

    #[test]
    fn an_owner_pin_beats_a_spoken_name_and_reports_full_confidence() {
        let w = world();
        let p = prompt(
            &w,
            1,
            "Fix the checkout totals in Orchard before the weekend release.",
        );
        let mut owner = OwnerState::default();
        owner.pins.insert(
            p.row.id,
            vec![crate::library::owner::Pin {
                action_id: 7,
                span: Span::new(0, p.row.text.len()),
                label: Label::Project("lumen".into()),
                origin: crate::library::owner::Origin::Inbox,
            }],
        );
        let out = label_prompt(
            &p,
            &w.states,
            &w.reg,
            &Weights::default(),
            &owner,
            &Examples::default(),
            None,
            None,
        );
        assert_eq!(
            w.states.labels[out[0].state],
            Label::Project("lumen".into())
        );
        assert_eq!(out[0].pin, Some(7));
        let segs = segments(&p, &out, &w.states, &w.reg, None);
        assert_eq!(segs[0].confidence, 1.0);
        assert_eq!(segs[0].owner_action, Some(7));
    }

    #[test]
    fn a_router_is_never_a_label() {
        let md = "- Firstmate - router\n- Orchard - grocery app\n";
        let reg = Registry::build(
            parse_projects_md(md, &["firstmate".into()]),
            &OwnerRegistry::default(),
        );
        let states = StateSet::new(&reg);
        assert!(!states.labels.contains(&Label::Project("firstmate".into())));
        assert_eq!(states.len(), 4);
    }

    #[test]
    fn segment_confidence_is_word_weighted_and_names_a_runner_up() {
        let w = world();
        let p = prompt(
            &w,
            1,
            "Fix the checkout totals in Orchard before the weekend release. Then rerun the tests.",
        );
        let out = label_prompt(
            &p,
            &w.states,
            &w.reg,
            &Weights::default(),
            &OwnerState::default(),
            &Examples::default(),
            None,
            None,
        );
        let segs = segments(&p, &out, &w.states, &w.reg, None);
        assert_eq!(segs.len(), 1);
        assert!(segs[0].confidence > 0.5 && segs[0].confidence <= 1.0);
        // a clearly named project has no meaningful runner-up (under 2%), so none is shown
        if let Some((l, share)) = &segs[0].runner_up {
            assert_ne!(*l, segs[0].label);
            assert!(*share > 0.02);
        }
        // one sentence naming two projects is a real toss-up: both are named
        let q = prompt(
            &w,
            2,
            "Compare how Orchard and Lumen handle the checkout totals.",
        );
        let out2 = label_prompt(
            &q,
            &w.states,
            &w.reg,
            &Weights::default(),
            &OwnerState::default(),
            &Examples::default(),
            None,
            None,
        );
        let segs2 = segments(&q, &out2, &w.states, &w.reg, None);
        assert_eq!(segs2.len(), 1);
        let (alt, share) = segs2[0]
            .runner_up
            .clone()
            .expect("two names in one sentence leave a runner-up");
        assert_ne!(alt, segs2[0].label);
        assert!(
            share > 0.02 && segs2[0].confidence < 0.95,
            "{share} {}",
            segs2[0].confidence
        );
        // posteriors are proper distributions
        for u in &out {
            let sum: f32 = u.post.iter().sum();
            assert!((sum - 1.0).abs() < 1e-4);
        }
    }
}
