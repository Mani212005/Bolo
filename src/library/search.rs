//! Search: FTS5 trigram search (so a misspelling still matches) fused with
//! similarity search over sentence embeddings.
//!
//! Filters, typed in the box: `project:<name>`, `before:YYYY-MM-DD`,
//! `after:YYYY-MM-DD`, `is:decision`, `is:question`.

use super::embed::dot;
use super::engine::{parse_date, Engine};
use super::store::Store;
use super::text;
use super::types::{Label, PromptId};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchQuery {
    pub text: String,
    pub project: Option<String>,
    pub before: Option<u64>,
    pub after: Option<u64>,
    pub decisions: bool,
    pub questions: bool,
}

pub fn parse_query(raw: &str) -> SearchQuery {
    let mut q = SearchQuery::default();
    let mut words = Vec::new();
    for tok in raw.split_whitespace() {
        let lower = tok.to_lowercase();
        if let Some(v) = lower.strip_prefix("project:").filter(|v| !v.is_empty()) {
            q.project = Some(v.to_string());
        } else if let Some(v) = lower.strip_prefix("before:").and_then(parse_date) {
            q.before = Some(v);
        } else if let Some(v) = lower.strip_prefix("after:").and_then(parse_date) {
            q.after = Some(v);
        } else if lower == "is:decision" {
            q.decisions = true;
        } else if lower == "is:question" {
            q.questions = true;
        } else {
            words.push(tok);
        }
    }
    q.text = words.join(" ");
    q
}

#[derive(Serialize, Clone, Debug)]
pub struct SearchHit {
    pub prompt: PromptId,
    pub ts: u64,
    pub start: u32,
    pub end: u32,
    pub text: String,
    pub label: Label,
    pub label_name: String,
    pub confidence: f32,
    pub via: &'static str,
}

fn trigrams(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text::tokenize(s) {
        let chars: Vec<char> = word.lower.chars().collect();
        if chars.len() >= 3 {
            for w in chars.windows(3) {
                let t: String = w.iter().collect();
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        }
    }
    out
}

/// The query's words of three letters or more.
fn query_words(q: &str) -> Vec<String> {
    text::tokenize(q)
        .into_iter()
        .map(|t| t.lower)
        .filter(|w| w.chars().count() >= 3)
        .collect()
}

/// Levenshtein distance (unit cost to insert, delete or change) between two
/// sequences: the characters of two words, or the words of two texts.
pub(crate) fn edit_distance<T: PartialEq, B>(a: impl IntoIterator<Item = T>, b: B) -> usize
where
    B: IntoIterator<Item = T> + Clone,
{
    let mut row: Vec<usize> = (0..=b.clone().into_iter().count()).collect();
    for (i, ac) in a.into_iter().enumerate() {
        let mut next = vec![i + 1; row.len()];
        for (j, bc) in b.clone().into_iter().enumerate() {
            next[j + 1] = (row[j + 1] + 1)
                .min(next[j] + 1)
                .min(row[j] + usize::from(ac != bc));
        }
        row = next;
    }
    *row.last().unwrap_or(&0)
}

/// A word counts as present if it appears in the sentence, or if at least 60% of its
/// trigrams do (so a misheard "chekout" still finds "checkout", but "stockout" does not).
/// The score is the share of query words present, weighted by how well.
fn lexical_score(words: &[String], unit: &str) -> f32 {
    if words.is_empty() {
        return 0.0;
    }
    let mut total = 0.0;
    let tokens: Vec<String> = text::tokenize(unit).into_iter().map(|t| t.lower).collect();
    for w in words {
        if tokens.iter().any(|token| token == w) {
            total += 1.0;
            continue;
        }
        let chars: Vec<char> = w.chars().collect();
        let tris: Vec<String> = chars.windows(3).map(|t| t.iter().collect()).collect();
        let cover = tokens
            .iter()
            .filter(|token| edit_distance(w.chars(), token.chars()) <= 1)
            .map(|token| {
                let token_tris: HashSet<String> = token
                    .chars()
                    .collect::<Vec<_>>()
                    .windows(3)
                    .map(|t| t.iter().collect())
                    .collect();
                tris.iter().filter(|tri| token_tris.contains(*tri)).count() as f32
                    / tris.len().max(1) as f32
            })
            .fold(0.0f32, f32::max);
        if cover >= 0.6 {
            total += cover;
        }
    }
    total / words.len() as f32
}

/// An FTS5 `MATCH` expression: every trigram of the query as its own quoted term,
/// OR-ed, so a prompt matches by how many of them it shares.
fn match_expr(q: &str) -> Option<String> {
    let tris: Vec<String> = trigrams(q)
        .into_iter()
        .filter(|t| !t.contains('"'))
        .take(60)
        .map(|t| format!("\"{t}\""))
        .collect();
    if tris.is_empty() {
        None
    } else {
        Some(tris.join(" OR "))
    }
}

/// A sentence matches by meaning only at or above this cosine. The built-in hash
/// vectors score unrelated sentences near 0.2 (shared function words), a real model
/// near 0.5, so each has its own floor.
const SEMANTIC_FLOOR_HASH: f32 = 0.42;
const SEMANTIC_FLOOR_MODEL: f32 = 0.62;

impl Engine {
    pub fn search(
        &self,
        store: &Store,
        q: &SearchQuery,
        query_vector: &dyn Fn(&str) -> Vec<f32>,
        limit: usize,
    ) -> anyhow::Result<Vec<SearchHit>> {
        // (prompt idx, unit idx) -> (lexical score, semantic score)
        let mut scores: HashMap<(usize, usize), (f32, f32)> = HashMap::new();
        let words = query_words(&q.text);
        if let Some(expr) = match_expr(&q.text) {
            for id in store.fts_search(&expr)? {
                let Some(pi) = self.prompt_index(&id) else {
                    continue;
                };
                let p = &self.corpus.prompts[pi];
                for (ui, sp) in p.spans.iter().enumerate() {
                    let unit = sp.slice(&p.row.text).to_lowercase();
                    let score = lexical_score(&words, &unit);
                    if score > 0.0 {
                        scores.entry((pi, ui)).or_default().0 = score;
                    }
                }
            }
        }
        let qv = if q.text.trim().is_empty() {
            Vec::new()
        } else {
            query_vector(&q.text)
        };
        let floor = if self.vectors.starts_with("ollama") {
            SEMANTIC_FLOOR_MODEL
        } else {
            SEMANTIC_FLOOR_HASH
        };
        if qv.iter().any(|x| *x != 0.0) {
            for (pi, p) in self.corpus.prompts.iter().enumerate() {
                for (ui, e) in p.emb.iter().enumerate() {
                    let c = dot(&qv, e);
                    if c >= floor {
                        scores.entry((pi, ui)).or_default().1 = c;
                    }
                }
            }
        }
        // With no text at all, the filters alone select units (newest first).
        let filters_only = q.text.trim().is_empty();
        if filters_only {
            for (pi, p) in self.corpus.prompts.iter().enumerate() {
                for ui in 0..p.spans.len() {
                    scores.insert((pi, ui), (0.0, 0.0));
                }
            }
        }
        // reciprocal-rank fusion of the two orders
        let rank = |f: &dyn Fn(&(f32, f32)) -> f32| -> HashMap<(usize, usize), usize> {
            let mut v: Vec<(&(usize, usize), f32)> = scores
                .iter()
                .map(|(k, s)| (k, f(s)))
                .filter(|(_, s)| *s > 0.0)
                .collect();
            v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
            v.into_iter()
                .enumerate()
                .map(|(r, (k, _))| (*k, r))
                .collect()
        };
        let lex = rank(&|s| s.0);
        let sem = rank(&|s| s.1);
        let project_filter = q.project.as_ref().map(|p| p.to_lowercase());
        let mut hits: Vec<(f32, SearchHit)> = Vec::new();
        let mut seen: HashSet<(usize, u32)> = HashSet::new();
        for &(pi, ui) in scores.keys() {
            let p = &self.corpus.prompts[pi];
            let sp = p.spans[ui];
            let unit_text = sp.slice(&p.row.text).trim();
            if q.before.is_some_and(|b| p.row.ts >= b) || q.after.is_some_and(|a| p.row.ts < a) {
                continue;
            }
            if q.questions && !text::is_question(unit_text) {
                continue;
            }
            if q.decisions && !text::decision_cue(unit_text) {
                continue;
            }
            let Some(seg) = self.labelled.segs[pi]
                .iter()
                .find(|s| s.unit_range.0 <= ui && ui <= s.unit_range.1)
            else {
                continue;
            };
            if let Some(pf) = &project_filter {
                let name = self.label_name(&seg.label).to_lowercase();
                let slug = seg
                    .label
                    .project()
                    .map(str::to_lowercase)
                    .unwrap_or_default();
                if !(slug == *pf
                    || name == *pf
                    || name.starts_with(pf.as_str())
                    || slug.starts_with(pf.as_str()))
                {
                    continue;
                }
            }
            if !seen.insert((pi, sp.start)) {
                continue;
            }
            let key = (pi, ui);
            let score = if filters_only {
                p.row.ts as f32 / 1e10
            } else {
                lex.get(&key).map_or(0.0, |r| 1.0 / (60.0 + *r as f32))
                    + sem.get(&key).map_or(0.0, |r| 1.0 / (60.0 + *r as f32))
            };
            let via = match (lex.contains_key(&key), sem.contains_key(&key)) {
                (true, true) => "both",
                (true, false) => "text",
                (false, true) => "meaning",
                _ => "filter",
            };
            let mut snippet: String = unit_text.chars().take(320).collect();
            if unit_text.chars().count() > 320 {
                snippet.push('…');
            }
            hits.push((
                score,
                SearchHit {
                    prompt: p.row.id,
                    ts: p.row.ts,
                    start: sp.start,
                    end: sp.end,
                    text: snippet,
                    label: seg.label.clone(),
                    label_name: self.label_name(&seg.label),
                    confidence: seg.confidence,
                    via,
                },
            ));
        }
        hits.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(b.1.ts.cmp(&a.1.ts))
                .then(a.1.start.cmp(&b.1.start))
        });
        Ok(hits.into_iter().take(limit).map(|(_, h)| h).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::api::tests::scratch;
    use crate::library::embed::HashEmbedder;
    use crate::library::engine::{prepare, Engine};
    use crate::library::label::Weights;
    use crate::library::owner::OwnerState;
    use crate::library::registry::{parse_projects_md, OwnerRegistry, Registry};
    use crate::library::store::{NewPrompt, PromptRow, STATE_LIVE};

    fn setup(tag: &str, texts: &[(u64, &str)]) -> (Engine, Store, std::path::PathBuf) {
        let dir = scratch(tag);
        let mut store = Store::open(&dir).unwrap();
        for (ts, t) in texts {
            store
                .insert_prompt(&NewPrompt {
                    id: PromptId::derive("mac", *ts, t),
                    source: "mac",
                    ts: *ts,
                    kind: "dictation",
                    text: t,
                    duration_s: None,
                    bolo_id: None,
                    image_count: 0,
                    state: STATE_LIVE,
                })
                .unwrap();
        }
        let rows: Vec<PromptRow> = store.live_prompts().unwrap();
        let reg = Registry::build(
            parse_projects_md(
                "- Tidepool - tide tables and harbor charts\n- Orchard - grocery delivery app\n",
                &[],
            ),
            &OwnerRegistry::default(),
        );
        let e = HashEmbedder::default();
        let corpus = prepare(&rows, reg, &|t| e.vector(t));
        let engine = Engine::new(
            std::sync::Arc::new(corpus),
            OwnerState::default(),
            Weights::default(),
            "hash".into(),
        );
        (engine, store, dir)
    }

    fn qv(t: &str) -> Vec<f32> {
        HashEmbedder::default().vector(t)
    }

    const TEXTS: &[(u64, &str)] = &[
        (86_400 * 10, "In Tidepool the notification scheduler keeps failing at midnight. Restart it for now."),
        (86_400 * 20, "In Orchard the checkout totals are wrong when a coupon is applied. Why is the rounding different?"),
        (86_400 * 30, "In Tidepool let's drop the legacy chart exporter instead of fixing it."),
        (86_400 * 40, "Tell him dinner is at eight tonight."),
    ];

    #[test]
    fn lexical_score_accepts_a_misheard_word_but_not_a_lookalike() {
        let words = query_words("checkout totals");
        assert_eq!(words, vec!["checkout", "totals"]);
        assert_eq!(lexical_score(&words, "the checkout totals are wrong"), 1.0);
        let typo = lexical_score(&query_words("chekout"), "fix the checkout flow");
        assert!((0.6..1.0).contains(&typo), "{typo}");
        assert_eq!(
            lexical_score(&words, "write tests for the stockout catalog flow"),
            0.0
        );
        assert_eq!(lexical_score(&[], "anything"), 0.0);
        assert_eq!(
            lexical_score(&query_words("art"), "cartography and party"),
            0.0
        );
        // one of two words present scores half
        assert_eq!(lexical_score(&words, "only the totals matter"), 0.5);
    }

    #[test]
    fn queries_parse_their_filters_and_keep_the_rest_as_text() {
        let q = parse_query("notification project:Tidepool after:2026-08-01 before:2026-09-15 is:decision scheduler");
        assert_eq!(q.text, "notification scheduler");
        assert_eq!(q.project.as_deref(), Some("tidepool"));
        assert_eq!(q.after, Some(parse_date("2026-08-01").unwrap()));
        assert_eq!(q.before, Some(parse_date("2026-09-15").unwrap()));
        assert!(q.decisions && !q.questions);
        let q = parse_query("is:question why");
        assert!(q.questions);
        // a bad date is just text, not a crash
        assert_eq!(
            parse_query("after:nonsense hello").text,
            "after:nonsense hello"
        );
    }

    #[test]
    fn a_misspelt_query_still_finds_the_sentence() {
        let (engine, store, dir) = setup("typo", TEXTS);
        let hits = engine
            .search(&store, &parse_query("notifcation schedular"), &qv, 5)
            .unwrap();
        assert!(!hits.is_empty());
        assert!(
            hits[0].text.contains("notification scheduler"),
            "{:?}",
            hits[0]
        );
        assert!(matches!(hits[0].via, "both" | "text"), "{}", hits[0].via);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn meaning_search_finds_a_sentence_sharing_no_exact_words() {
        let (engine, store, dir) = setup("meaning", TEXTS);
        // The query shares no word with the coupon sentence, so only a vector
        // can find it; the closure stands for a model that knows what it means.
        let query = "discount voucher mistake";
        let words: Vec<String> = query.split(' ').map(String::from).collect();
        let coupon = TEXTS.iter().find(|(_, t)| t.contains("coupon")).unwrap().1;
        assert_eq!(lexical_score(&words, coupon), 0.0);
        let meant = |_: &str| qv("checkout totals are wrong when a coupon is applied");
        let hits = engine
            .search(&store, &parse_query(query), &meant, 5)
            .unwrap();
        assert!(!hits.is_empty());
        assert!(hits[0].text.contains("coupon"), "{hits:?}");
        assert_eq!(hits[0].via, "meaning");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn filters_narrow_by_project_date_and_kind() {
        let (engine, store, dir) = setup("filters", TEXTS);
        let all = engine
            .search(&store, &parse_query("tidepool"), &qv, 10)
            .unwrap();
        assert!(all.iter().any(|h| h.text.contains("legacy chart")));
        let only_orchard = engine
            .search(&store, &parse_query("checkout project:orchard"), &qv, 10)
            .unwrap();
        assert!(!only_orchard.is_empty());
        assert!(
            only_orchard.iter().all(|h| h.label_name == "Orchard"),
            "{only_orchard:?}"
        );
        let none = engine
            .search(&store, &parse_query("checkout project:tidepool"), &qv, 10)
            .unwrap();
        assert!(none.iter().all(|h| !h.text.contains("checkout")));
        let early = engine
            .search(&store, &parse_query("tidepool before:1970-01-15"), &qv, 10)
            .unwrap();
        assert!(early.iter().all(|h| h.ts < 86_400 * 14), "{early:?}");
        let decisions = engine
            .search(&store, &parse_query("tidepool is:decision"), &qv, 10)
            .unwrap();
        assert!(!decisions.is_empty());
        assert!(
            decisions.iter().all(|h| text::decision_cue(&h.text)),
            "{decisions:?}"
        );
        let questions = engine
            .search(&store, &parse_query("rounding is:question"), &qv, 10)
            .unwrap();
        assert!(
            questions.iter().all(|h| h.text.ends_with('?')),
            "{questions:?}"
        );
        assert!(!questions.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn filters_alone_list_matching_sentences_newest_first() {
        let (engine, store, dir) = setup("only-filters", TEXTS);
        let hits = engine
            .search(&store, &parse_query("is:question"), &qv, 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.starts_with("Why is the rounding"), "{hits:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nothing_matches_gibberish_and_short_queries_do_not_crash() {
        let (engine, store, dir) = setup("none", TEXTS);
        assert!(engine
            .search(&store, &parse_query("zzqxjv"), &qv, 10)
            .unwrap()
            .is_empty());
        assert!(engine.search(&store, &parse_query("ab"), &qv, 10).is_ok());
        assert!(engine
            .search(&store, &parse_query("\"; DROP TABLE prompt; --"), &qv, 10)
            .is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
