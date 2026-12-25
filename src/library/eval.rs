//! `eval`: how well does the labeller do on sentences the owner has labelled?
//!
//! The gold set is a prompt sample the owner labels completely in Gold mode (every
//! segment gets a label, confirmed or corrected). It is evaluated by 5-fold
//! cross-validation: for each fold the labeller sees every other gold label as an
//! example and none of the held-out prompt's, so it never scores its own memory.
//! Corrections made in the inbox are not used as the test set: they are mostly the
//! hard, low-confidence segments, so measuring on them alone would be biased.

use super::engine::{label_corpus, Corpus, AUTO_ACCEPT};
use super::label::Weights;
use super::owner::{Origin, OwnerState, Pin};
use super::types::{Label, PromptId, Span};
use serde::Serialize;

pub const TARGET_CHAR_ACCURACY: f64 = 0.85;
pub const TARGET_AUTO_PRECISION: f64 = 0.90;
pub const TARGET_AUTO_COVERAGE: f64 = 0.75;
pub const TARGET_BOUNDARY_F1: f64 = 0.70;
/// A predicted boundary matches a true one within this many bytes (about a short
/// sentence: the labeller joins fragments under 4 words to a neighbour).
const BOUNDARY_TOLERANCE: i64 = 40;
const FOLDS: usize = 5;

#[derive(Clone, Debug)]
pub struct GoldPrompt {
    pub id: PromptId,
    pub truth: Vec<(Span, Label)>,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Metrics {
    pub gold_prompts: usize,
    pub multi_project_prompts: usize,
    pub chars: usize,
    /// Share of text characters given the right label.
    pub char_accuracy: f64,
    /// Share of segments accepted without asking (confidence at least 0.80, not Unfiled).
    pub auto_coverage: f64,
    /// Share of the auto-accepted text that is right.
    pub auto_precision: f64,
    /// F1 of segment boundaries on prompts that really span several projects.
    pub boundary_f1: f64,
    pub boundary_precision: f64,
    pub boundary_recall: f64,
    /// Expected calibration error of segment confidences (lower is better).
    pub ece: f64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Check {
    pub name: &'static str,
    pub value: f64,
    pub target: f64,
    pub pass: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct Report {
    pub metrics: Metrics,
    pub checks: Vec<Check>,
    pub passed: bool,
    pub enough_gold: bool,
}

/// Fewer gold prompts than this and the numbers are too noisy to trust.
pub const MIN_GOLD: usize = 20;

pub fn report(m: Metrics) -> Report {
    let checks = vec![
        Check {
            name: "characters labelled correctly",
            value: m.char_accuracy,
            target: TARGET_CHAR_ACCURACY,
            pass: m.char_accuracy >= TARGET_CHAR_ACCURACY,
        },
        Check {
            name: "precision on auto-accepted text",
            value: m.auto_precision,
            target: TARGET_AUTO_PRECISION,
            pass: m.auto_precision >= TARGET_AUTO_PRECISION,
        },
        Check {
            name: "segments auto-accepted",
            value: m.auto_coverage,
            target: TARGET_AUTO_COVERAGE,
            pass: m.auto_coverage >= TARGET_AUTO_COVERAGE,
        },
        Check {
            name: "boundary F1 on multi-project prompts",
            value: m.boundary_f1,
            target: TARGET_BOUNDARY_F1,
            pass: m.boundary_f1 >= TARGET_BOUNDARY_F1,
        },
    ];
    let passed = checks.iter().all(|c| c.pass);
    Report {
        enough_gold: m.gold_prompts >= MIN_GOLD,
        metrics: m,
        checks,
        passed,
    }
}

fn truth_at(truth: &[(Span, Label)], byte: u32) -> Option<&Label> {
    truth
        .iter()
        .find(|(s, _)| s.start <= byte && byte < s.end)
        .map(|(_, l)| l)
}

/// Splits gold prompts into folds by a stable order.
fn fold_of(gold: &[GoldPrompt]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..gold.len()).collect();
    order.sort_by_key(|i| *gold[*i].id.as_bytes());
    let mut fold = vec![0; gold.len()];
    for (rank, i) in order.into_iter().enumerate() {
        fold[i] = rank % FOLDS;
    }
    fold
}

pub fn cross_validate(
    corpus: &Corpus,
    base_owner: &OwnerState,
    gold: &[GoldPrompt],
    w: &Weights,
) -> Metrics {
    let folds = fold_of(gold);
    let mut chars = 0usize;
    let mut right = 0usize;
    let mut auto_segments = 0usize;
    let mut segments = 0usize;
    let mut auto_chars = 0usize;
    let mut auto_right = 0usize;
    let (mut b_tp, mut b_pred, mut b_true) = (0usize, 0usize, 0usize);
    let mut multi = 0usize;
    let mut bins = [(0f64, 0f64, 0usize); 10]; // (sum confidence, sum correct, n)
    for f in 0..FOLDS.min(gold.len().max(1)) {
        let mut owner = base_owner.clone();
        for (gi, g) in gold.iter().enumerate() {
            if folds[gi] == f {
                continue;
            }
            owner
                .pins
                .entry(g.id)
                .or_default()
                .extend(g.truth.iter().enumerate().map(|(k, (sp, l))| Pin {
                    action_id: -1 - k as i64,
                    span: *sp,
                    label: l.clone(),
                    origin: Origin::Gold,
                }));
        }
        let labelled = label_corpus(corpus, &owner, w);
        for (gi, g) in gold.iter().enumerate() {
            if folds[gi] != f {
                continue;
            }
            let Some(&pi) = corpus.index.get(&g.id) else {
                continue;
            };
            let text = &corpus.prompts[pi].row.text;
            let segs = &labelled.segs[pi];
            let predicted_at = |byte: u32| {
                segs.iter()
                    .find(|s| s.span.start <= byte && byte < s.span.end)
                    .map(|s| &s.label)
            };
            let mut seg_right = vec![0usize; segs.len()];
            let mut seg_chars = vec![0usize; segs.len()];
            for (byte, c) in text.char_indices() {
                if c.is_whitespace() {
                    continue;
                }
                chars += 1;
                let truth = truth_at(&g.truth, byte as u32);
                let pred = predicted_at(byte as u32);
                let ok = truth.is_some() && truth == pred;
                if ok {
                    right += 1;
                }
                if let Some(si) = segs
                    .iter()
                    .position(|s| s.span.start <= byte as u32 && (byte as u32) < s.span.end)
                {
                    seg_chars[si] += 1;
                    if ok {
                        seg_right[si] += 1;
                    }
                }
            }
            for (si, s) in segs.iter().enumerate() {
                segments += 1;
                let accepted = s.confidence >= AUTO_ACCEPT && s.label != Label::Unfiled;
                if accepted {
                    auto_segments += 1;
                    auto_chars += seg_chars[si];
                    auto_right += seg_right[si];
                }
                if seg_chars[si] > 0 {
                    let correct = if seg_right[si] * 2 >= seg_chars[si] {
                        1.0
                    } else {
                        0.0
                    };
                    let bin = ((s.confidence * 10.0) as usize).min(9);
                    bins[bin].0 += s.confidence as f64;
                    bins[bin].1 += correct;
                    bins[bin].2 += 1;
                }
            }
            if g.truth.len() >= 2 {
                multi += 1;
                let true_b: Vec<i64> = g
                    .truth
                    .iter()
                    .skip(1)
                    .map(|(s, _)| s.start as i64)
                    .collect();
                let pred_b: Vec<i64> = segs.iter().skip(1).map(|s| s.span.start as i64).collect();
                let mut used = vec![false; true_b.len()];
                for pb in &pred_b {
                    if let Some(k) = (0..true_b.len())
                        .filter(|k| !used[*k] && (true_b[*k] - pb).abs() <= BOUNDARY_TOLERANCE)
                        .min_by_key(|k| (true_b[*k] - pb).abs())
                    {
                        used[k] = true;
                        b_tp += 1;
                    }
                }
                b_pred += pred_b.len();
                b_true += true_b.len();
            }
        }
    }
    let ratio = |a: usize, b: usize| if b == 0 { 0.0 } else { a as f64 / b as f64 };
    let bp = ratio(b_tp, b_pred);
    let br = ratio(b_tp, b_true);
    let n_total: usize = bins.iter().map(|b| b.2).sum();
    let ece = if n_total == 0 {
        0.0
    } else {
        bins.iter()
            .filter(|b| b.2 > 0)
            .map(|b| ((b.0 / b.2 as f64) - (b.1 / b.2 as f64)).abs() * b.2 as f64)
            .sum::<f64>()
            / n_total as f64
    };
    Metrics {
        gold_prompts: gold.len(),
        multi_project_prompts: multi,
        chars,
        char_accuracy: ratio(right, chars),
        auto_coverage: ratio(auto_segments, segments),
        auto_precision: ratio(auto_right, auto_chars),
        boundary_precision: bp,
        boundary_recall: br,
        boundary_f1: if bp + br == 0.0 {
            0.0
        } else {
            2.0 * bp * br / (bp + br)
        },
        ece,
    }
}

/// Refits the six tunable weights on the gold set by coordinate search. The new
/// weights are adopted only if character accuracy rises; the old ones come back
/// otherwise.
pub fn tune(
    corpus: &Corpus,
    base_owner: &OwnerState,
    gold: &[GoldPrompt],
    start: &Weights,
    rounds: usize,
) -> (Weights, Metrics, Metrics) {
    let before = cross_validate(corpus, base_owner, gold, start);
    let score = |m: &Metrics| m.char_accuracy + 0.25 * m.auto_precision;
    let mut best = start.clone();
    let mut best_m = before.clone();
    for _round in 0..rounds {
        for k in 0..6 {
            for factor in [0.6, 0.8, 1.25, 1.6] {
                let mut v = best.tunable();
                v[k] *= factor;
                let cand = best.with_tunable(v);
                let m = cross_validate(corpus, base_owner, gold, &cand);
                if score(&m) > score(&best_m) + 1e-4 {
                    best = cand;
                    best_m = m;
                }
            }
        }
    }
    if best_m.char_accuracy > before.char_accuracy + 0.002 {
        (best, before, best_m)
    } else {
        (start.clone(), before.clone(), before)
    }
}

/// Gold prompts from the owner's Gold-mode labels: those whose every sentence was
/// labelled in Gold mode. Returns them with the owner state minus those pins (the
/// held-out labels must not leak into the examples).
pub fn gold_from_owner(corpus: &Corpus, owner: &OwnerState) -> (Vec<GoldPrompt>, OwnerState) {
    let mut gold = Vec::new();
    let mut rest = owner.clone();
    for (id, pins) in &owner.pins {
        let Some(&pi) = corpus.index.get(id) else {
            continue;
        };
        let p = &corpus.prompts[pi];
        let covered = !p.spans.is_empty()
            && p.spans.iter().all(|sp| {
                owner
                    .pin_for(id, *sp)
                    .is_some_and(|pin| pin.origin == Origin::Gold)
            });
        if !covered {
            continue;
        }
        let mut truth: Vec<(Span, Label)> = Vec::new();
        for sp in &p.spans {
            let Some(pin) = owner.pin_for(id, *sp) else {
                continue;
            };
            let label = match &pin.label {
                Label::Project(pid) => Label::Project(corpus.registry.resolve(pid).to_string()),
                l => l.clone(),
            };
            match truth.last_mut() {
                Some((s, l)) if *l == label => *s = Span::new(s.start as usize, sp.end as usize),
                _ => truth.push((*sp, label)),
            }
        }
        if let Some(first) = truth.first_mut() {
            first.0.start = 0;
        }
        if let Some(last) = truth.last_mut() {
            last.0.end = p.row.text.len() as u32;
        }
        gold.push(GoldPrompt { id: *id, truth });
        let _ = pins;
        rest.pins.remove(id);
    }
    gold.sort_by_key(|g| *g.id.as_bytes());
    (gold, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::embed::HashEmbedder;
    use crate::library::engine::prepare;
    use crate::library::fixture::generate;
    use crate::library::registry::{parse_projects_md, OwnerRegistry, Registry};

    pub(crate) fn synthetic(seed: u64, n: usize, gold_n: usize) -> (Corpus, Vec<GoldPrompt>) {
        let s = generate(seed, n);
        let reg = Registry::build(
            parse_projects_md(&s.projects_md, &s.routers),
            &OwnerRegistry::default(),
        );
        let e = HashEmbedder::default();
        let corpus = prepare(&s.rows, reg, &|t| e.vector(t));
        // a deterministic spread of prompts, not the first ones
        let mut ids: Vec<PromptId> = s.rows.iter().map(|r| r.id).collect();
        ids.sort_by_key(|id| *id.as_bytes());
        let gold = ids
            .into_iter()
            .take(gold_n)
            .map(|id| GoldPrompt {
                id,
                truth: s.truth[&id].clone(),
            })
            .collect();
        (corpus, gold)
    }

    /// The slice 1 success measures, on a synthetic gold set. The labeller must reach
    /// them honestly: the thresholds are the plan's, not tuned to the fixture.
    #[test]
    fn the_labeller_meets_the_slice_one_success_measures_on_the_synthetic_gold_set() {
        let (corpus, gold) = synthetic(20260101, 600, 150);
        let m = cross_validate(&corpus, &OwnerState::default(), &gold, &Weights::default());
        eprintln!("{m:#?}");
        assert_eq!(m.gold_prompts, 150);
        assert!(m.multi_project_prompts >= 25, "{}", m.multi_project_prompts);
        assert!(
            m.char_accuracy >= TARGET_CHAR_ACCURACY,
            "char accuracy {:.3}",
            m.char_accuracy
        );
        assert!(
            m.auto_precision >= TARGET_AUTO_PRECISION,
            "auto precision {:.3}",
            m.auto_precision
        );
        assert!(
            m.auto_coverage >= TARGET_AUTO_COVERAGE,
            "auto coverage {:.3}",
            m.auto_coverage
        );
        assert!(
            m.boundary_f1 >= TARGET_BOUNDARY_F1,
            "boundary F1 {:.3}",
            m.boundary_f1
        );
    }

    #[test]
    fn weak_firstmate_examples_preserve_the_synthetic_gold_scores() {
        use crate::library::firstmate::{Records, Task};
        use std::collections::{BTreeMap, HashSet};

        let (mut corpus, gold) = synthetic(20260101, 600, 150);
        let owner = OwnerState::default();
        let weights = Weights::default();
        let baseline = cross_validate(&corpus, &owner, &gold, &weights);
        let held_out: HashSet<_> = gold.iter().map(|g| g.id).collect();
        let labels = generate(20260101, 600).truth;
        let mut records = Records::default();
        let mut counts = BTreeMap::<&str, usize>::new();
        for p in &corpus.prompts {
            if held_out.contains(&p.row.id) {
                continue;
            }
            for (span, label) in &labels[&p.row.id] {
                let Some(project) = label.project() else {
                    continue;
                };
                let count = counts.entry(project).or_default();
                if *count >= 3 {
                    continue;
                }
                let Some(unit) = p
                    .spans
                    .iter()
                    .find(|unit| span.overlap(unit) == unit.len() && unit.len() >= 30)
                else {
                    continue;
                };
                *count += 1;
                records.tasks.insert(
                    format!("{project}-fixture-{count}"),
                    Task {
                        ts: Some(p.row.ts + 1),
                        intent: unit.slice(&p.row.text).to_owned(),
                        ..Task::default()
                    },
                );
            }
        }
        corpus.apply_firstmate(records, &HashEmbedder::default());
        assert!(
            corpus
                .firstmate_links
                .iter()
                .filter(|l| l.is_example())
                .count()
                >= 12
        );
        assert!(gold.iter().any(|g| corpus.prompts[corpus.index[&g.id]]
            .feats
            .iter()
            .any(|f| f.weak_project.is_some())));
        let weak = cross_validate(&corpus, &owner, &gold, &weights);
        eprintln!("baseline {baseline:?}\nwith weak labels {weak:?}");
        assert!(weak.char_accuracy >= baseline.char_accuracy);
        assert!(weak.auto_precision >= baseline.auto_precision);
        assert!(weak.auto_coverage >= baseline.auto_coverage);
        assert!(weak.boundary_f1 >= baseline.boundary_f1);
        assert!(weak.ece <= baseline.ece);
    }

    /// If a held-out prompt's own label leaked into the examples, a truth that has
    /// nothing to do with the text would still score high. Random truth must score
    /// like chance, because the labeller only sees the *other* folds' (equally
    /// random) labels.
    #[test]
    fn a_held_out_prompts_own_label_never_reaches_the_labeller() {
        let (corpus, gold) = synthetic(99, 300, 100);
        let random: Vec<GoldPrompt> = gold
            .iter()
            .map(|g| {
                let text_len = corpus.prompts[corpus.index[&g.id]].row.text.len();
                let pick = g.id.as_bytes()[0] as usize % corpus.states.len();
                GoldPrompt {
                    id: g.id,
                    truth: vec![(Span::new(0, text_len), corpus.states.labels[pick].clone())],
                }
            })
            .collect();
        let m = cross_validate(
            &corpus,
            &OwnerState::default(),
            &random,
            &Weights::default(),
        );
        assert!(
            m.char_accuracy < 0.25,
            "random labels scored {:.3}: they leaked",
            m.char_accuracy
        );
        // and the real truth scores far higher than random on the same prompts
        let real = cross_validate(&corpus, &OwnerState::default(), &gold, &Weights::default());
        assert!(real.char_accuracy > m.char_accuracy + 0.5);
    }

    #[test]
    fn report_flags_each_failed_target_and_a_small_gold_set() {
        let good = Metrics {
            gold_prompts: 150,
            char_accuracy: 0.9,
            auto_precision: 0.95,
            auto_coverage: 0.8,
            boundary_f1: 0.8,
            ..Default::default()
        };
        let r = report(good.clone());
        assert!(r.passed && r.enough_gold);
        let bad = Metrics {
            auto_precision: 0.89,
            gold_prompts: 10,
            ..good
        };
        let r = report(bad);
        assert!(!r.passed && !r.enough_gold);
        assert_eq!(r.checks.iter().filter(|c| !c.pass).count(), 1);
        assert_eq!(
            r.checks.iter().find(|c| !c.pass).unwrap().name,
            "precision on auto-accepted text"
        );
    }

    #[test]
    fn tuning_never_makes_the_score_worse() {
        let (corpus, gold) = synthetic(5, 160, 40);
        let start = Weights {
            sim: 1.0,
            alias: 1.5,
            ..Weights::default()
        };
        let (w, before, after) = tune(&corpus, &OwnerState::default(), &gold, &start, 1);
        assert!(after.char_accuracy >= before.char_accuracy);
        if w != start {
            assert!(after.char_accuracy > before.char_accuracy + 0.002);
        }
    }

    #[test]
    fn gold_labels_come_back_from_the_owner_log_and_leave_the_rest_behind() {
        let (corpus, _) = synthetic(3, 60, 0);
        let p = &corpus.prompts[10];
        let mut owner = OwnerState::default();
        // gold-label every sentence of one prompt, and inbox-label one sentence of another
        owner.pins.insert(
            p.row.id,
            p.spans
                .iter()
                .enumerate()
                .map(|(i, sp)| Pin {
                    action_id: i as i64 + 1,
                    span: *sp,
                    label: Label::General,
                    origin: Origin::Gold,
                })
                .collect(),
        );
        let q = &corpus.prompts[20];
        owner.pins.insert(
            q.row.id,
            vec![Pin {
                action_id: 99,
                span: q.spans[0],
                label: Label::Noise,
                origin: Origin::Inbox,
            }],
        );
        let (gold, rest) = gold_from_owner(&corpus, &owner);
        assert_eq!(gold.len(), 1);
        assert_eq!(gold[0].id, p.row.id);
        assert_eq!(
            gold[0].truth,
            vec![(Span::new(0, p.row.text.len()), Label::General)]
        );
        assert!(
            !rest.pins.contains_key(&p.row.id),
            "held-out labels must not be examples"
        );
        assert!(
            rest.pins.contains_key(&q.row.id),
            "inbox labels stay as examples"
        );
    }
}
