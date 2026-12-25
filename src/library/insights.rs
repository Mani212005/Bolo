//! Project topics, the extractive intent trail and evidence-backed insights.

use super::activity::Insight;
use super::decisions::{Decision, Kind, Quote, Reason};
use super::embed::{dot, normalize, HashEmbedder};
use super::engine::{local_day, month_key, Engine, DAY};
use super::firstmate::Link;
use super::story::ProjectStory;
use super::text::split_units;
use super::topics::{phrases, projects_using, topics, Topic};
use super::types::{PromptId, Span};
use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

#[derive(Serialize, Default, Clone)]
pub struct Intent {
    pub purpose: Option<Quote>,
    pub users: Option<Quote>,
    pub value: Option<Quote>,
    pub in_scope: Vec<Quote>,
    pub out_of_scope: Vec<Quote>,
}

#[derive(Serialize)]
pub struct Change {
    pub chapter: u32,
    pub kind: &'static str,
    pub field: &'static str,
    pub evidence: Quote,
    pub decision: Option<PromptId>,
}

#[derive(Serialize)]
pub struct DriftPoint {
    pub chapter: u32,
    pub end_ts: u64,
    pub distance: f32,
    pub jump: bool,
}

#[derive(Serialize)]
pub struct Analysis {
    pub description: String,
    pub original: Intent,
    pub current: Intent,
    pub changes: Vec<Change>,
    pub drift: Vec<DriftPoint>,
    pub topics: Vec<Topic>,
    pub decisions: Vec<Decision>,
    pub insights: Vec<Insight>,
}

pub struct Segment<'a> {
    pub quote: Quote,
    vector: Vec<f32>,
    links: Vec<&'a Link>,
}

struct Cluster {
    members: Vec<usize>,
    sum: Vec<f32>,
    centroid: Vec<f32>,
}

fn cluster(segments: &[Segment], threshold: f32) -> Vec<Cluster> {
    let mut clusters: Vec<Cluster> = Vec::new();
    for (i, s) in segments.iter().enumerate() {
        let best = clusters
            .iter_mut()
            .filter_map(|c| {
                let sim = dot(&c.centroid, &s.vector);
                (sim >= threshold).then_some((sim, c))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, c)) = best {
            c.members.push(i);
            for (sum, v) in c.sum.iter_mut().zip(&s.vector) {
                *sum += v;
            }
            c.centroid.clone_from(&c.sum);
            normalize(&mut c.centroid);
        } else {
            clusters.push(Cluster {
                members: vec![i],
                sum: s.vector.clone(),
                centroid: s.vector.clone(),
            });
        }
    }
    clusters
}

fn includes(text: &str, phrases: &[&str]) -> bool {
    let lower = text.to_lowercase();
    phrases.iter().any(|p| lower.contains(p))
}

static TROUBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:broken|breaks|again|still|fix(?:ed)?|bug|wrong|twice|crash(?:es|ed)?|fail(?:s|ed)?|missing|(?:doesn|isn|didn|won|can)['’]t|not working)\b").unwrap()
});
static VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:so (?:that )?(?:(?:the|all|any|our|every|new|old) )?(?:users?|people|members?|customers?|clients?|visitors?|readers?|everyone|anyone)\b|helps? (?:users|people|members|customers|clients)\b|user value\b)").unwrap()
});
static AUDIENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:it|this|that)(?:['’]s| is) (?:an? [^,.]{3,60} )?for (?:[a-z-]+ ){0,3}(?:people|[a-z]{3,}s)\b")
        .unwrap()
});

/// Says who gains and how.
pub fn states_value(text: &str) -> bool {
    VALUE.is_match(text)
}

/// The intent fields a unit states, and whether it says so outright. A hint only fills
/// a field that is still empty.
fn intent_fields(text: &str) -> Vec<(&'static str, bool)> {
    let outright: [(&str, &[&str]); 4] = [
        (
            "Out of scope",
            &[
                "out of scope",
                "won't support",
                "will not support",
                "no longer support",
            ],
        ),
        (
            "In scope",
            &["in scope", "we will support", "we need to support"],
        ),
        (
            "Purpose",
            &[
                "goal is",
                "purpose is",
                "we're building",
                "we’re building",
                "we are building",
                "our objective",
            ],
        ),
        (
            "Users",
            &[
                "target users",
                "for people who",
                "end users are",
                "built for",
                "users are",
            ],
        ),
    ];
    let mut fields: Vec<_> = outright
        .iter()
        .find(|(_, phrases)| includes(text, phrases))
        .map(|(field, _)| (*field, true))
        .into_iter()
        .collect();
    if states_value(text) {
        fields.push(("User value", false));
    }
    if AUDIENCE.is_match(text) {
        fields.push(("Users", false));
    }
    fields
}

fn update_intent(
    intent: &mut Intent,
    field: &str,
    evidence: &Quote,
    outright: bool,
    replaced: Option<&Quote>,
) -> bool {
    let single = match field {
        "Purpose" => Some(&mut intent.purpose),
        "Users" => Some(&mut intent.users),
        "User value" => Some(&mut intent.value),
        _ => None,
    };
    if let Some(slot) = single {
        if slot
            .as_ref()
            .is_some_and(|q| !outright || q.text == evidence.text)
        {
            return false;
        }
        *slot = Some(evidence.clone());
        return true;
    }
    if let Some(replaced) = replaced {
        let differs = |q: &Quote| q.prompt != replaced.prompt || q.span != replaced.span;
        intent.in_scope.retain(differs);
        intent.out_of_scope.retain(differs);
    }
    let values = if field == "Out of scope" {
        &mut intent.out_of_scope
    } else {
        &mut intent.in_scope
    };
    if values.iter().any(|q| q.text == evidence.text) {
        return false;
    }
    values.push(evidence.clone());
    true
}

fn change_kind(d: Option<&Decision>, field: &str) -> &'static str {
    match d {
        Some(d) if d.kind == Kind::Reverse || d.restores() => "Reversal",
        Some(d) if d.kind == Kind::Remove || field == "Out of scope" => "Narrowing",
        Some(d) if d.kind == Kind::Change && field == "Purpose" => "Pivot",
        Some(d) if d.kind == Kind::Add && field == "In scope" => "Expansion",
        Some(_) => "Refinement",
        None => "Unexplained",
    }
}

impl Engine {
    pub fn analyze_project(&self, story: &ProjectStory, now: u64) -> Analysis {
        let hash = HashEmbedder::default();
        let decisions = self.decisions(&story.project);
        let mut original = Intent::default();
        let mut current = Intent::default();
        let mut changes = Vec::new();
        let mut vectors = Vec::new();
        let mut segments = Vec::new();
        let decision_quotes: BTreeMap<_, _> = decisions
            .iter()
            .filter_map(|d| d.evidence.as_ref().map(|q| ((q.prompt, q.span.end), d)))
            .collect();
        let decision_ids: BTreeMap<_, _> = decisions.iter().map(|d| (d.id, d)).collect();

        let mut links = BTreeMap::<(usize, usize), Vec<&Link>>::new();
        for l in &self.corpus.firstmate_links {
            if self.registry().projects[l.project].id == story.project {
                links.entry((l.prompt, l.unit)).or_default().push(l);
            }
        }

        for (ci, chapter) in story.chapters.iter().enumerate() {
            let mut centroid = vec![0.0; hash.dim];
            for entry in &chapter.entries {
                let Some(pi) = self.prompt_index(&entry.prompt) else {
                    continue;
                };
                let p = &self.corpus.prompts[pi];
                for s in &entry.segments {
                    let segment_span = Span {
                        start: s.start,
                        end: s.end,
                    };
                    let Some(quote) = Quote::new(p, segment_span) else {
                        continue;
                    };
                    let vector = hash.vector(&quote.text);
                    let mut linked = Vec::new();
                    for (ui, unit) in p
                        .spans
                        .iter()
                        .enumerate()
                        .filter(|(_, u)| segment_span.overlap(u) == u.len())
                    {
                        if let Some(found) = links.get(&(pi, ui)) {
                            linked.extend(found);
                        }
                        let Some(evidence) = Quote::new(p, *unit) else {
                            continue;
                        };
                        let decision = decision_quotes
                            .get(&(evidence.prompt, evidence.span.end))
                            .copied();
                        let mut fields = intent_fields(&evidence.text);
                        match decision.map(|d| d.kind) {
                            Some(Kind::Remove) => fields.push(("Out of scope", true)),
                            Some(Kind::Add | Kind::Change | Kind::Keep | Kind::Reverse) => {
                                fields.push(("In scope", true));
                            }
                            _ => {}
                        }
                        let replaced = decision
                            .and_then(|d| d.supersedes)
                            .and_then(|id| decision_ids.get(&id))
                            .and_then(|d| d.evidence.as_ref());
                        let quote = decision
                            .and_then(|d| d.evidence.as_ref())
                            .unwrap_or(&evidence);
                        for (field, outright) in fields {
                            if update_intent(&mut current, field, quote, outright, replaced)
                                && ci > 0
                            {
                                changes.push(Change {
                                    chapter: chapter.seq,
                                    kind: change_kind(decision, field),
                                    field,
                                    evidence: quote.clone(),
                                    decision: decision.map(|d| d.id),
                                });
                            }
                        }
                    }
                    for (sum, x) in centroid.iter_mut().zip(&vector) {
                        *sum += x;
                    }
                    segments.push(Segment {
                        quote,
                        vector,
                        links: linked,
                    });
                }
            }
            if ci == 0 {
                if current.purpose.is_none() {
                    current.purpose = chapter.summary.first().and_then(|q| {
                        let p = &self.corpus.prompts[self.prompt_index(&q.prompt)?];
                        Quote::new(
                            p,
                            Span {
                                start: q.start,
                                end: q.end,
                            },
                        )
                    });
                }
                original = current.clone();
            }
            normalize(&mut centroid);
            vectors.push(centroid);
        }

        let mut baseline = vec![0.0; hash.dim];
        for chapter in vectors.iter().take(2) {
            for (sum, x) in baseline.iter_mut().zip(chapter) {
                *sum += x;
            }
        }
        normalize(&mut baseline);
        let mut last = None;
        let drift = story
            .chapters
            .iter()
            .zip(&vectors)
            .filter_map(|(chapter, v)| {
                if v.iter().all(|x| *x == 0.0) || baseline.iter().all(|x| *x == 0.0) {
                    return None;
                }
                let distance = (1.0 - dot(&baseline, v)).clamp(0.0, 2.0);
                let jump = last.is_some_and(|d| distance - d >= 0.20);
                last = Some(distance);
                Some(DriftPoint {
                    chapter: chapter.seq,
                    end_ts: chapter.end_ts,
                    distance,
                    jump,
                })
            })
            .collect();
        let project_words = self.project_words(&story.project);
        let topics = self.project_topics(story, &project_words, &segments, &decisions, now);
        let insights =
            self.project_insights(&project_words, &segments, &topics, &decisions, now, &hash);
        Analysis {
            description: story.description.clone(),
            original,
            current,
            changes,
            drift,
            topics,
            decisions,
            insights,
        }
    }

    fn project_topics(
        &self,
        story: &ProjectStory,
        project_words: &BTreeSet<String>,
        segments: &[Segment],
        decisions: &[Decision],
        now: u64,
    ) -> Vec<Topic> {
        let elsewhere = projects_using(
            self.all_segments()
                .filter_map(|(pi, s)| {
                    let text = s.span.slice(&self.corpus.prompts[pi].row.text);
                    s.label.project().map(|p| (p, text))
                })
                .filter(|(p, _)| *p != story.project),
        );
        let finished = |s: &Segment| {
            let tasks = &self.corpus.firstmate.tasks;
            s.links.iter().filter_map(|l| tasks[&l.task].finished).max()
        };
        topics(
            segments,
            decisions,
            project_words,
            &story.description,
            &elsewhere,
            &finished,
            now,
        )
    }

    fn project_insights(
        &self,
        project_words: &BTreeSet<String>,
        segments: &[Segment],
        topics: &[Topic],
        decisions: &[Decision],
        now: u64,
        hash: &HashEmbedder,
    ) -> Vec<Insight> {
        let mut insights = Vec::new();
        for topic in topics {
            let in_trouble = |text: &str| {
                split_units(text, &|_| false).iter().any(|unit| {
                    let unit = unit.slice(text);
                    TROUBLE.is_match(unit)
                        && phrases(unit, project_words).contains_key(&topic.phrase)
                })
            };
            let days: BTreeSet<_> = topic
                .members
                .iter()
                .map(|&i| &segments[i].quote)
                .filter(|q| in_trouble(&q.text))
                .map(|q| local_day(q.ts))
                .collect();
            if days.len() >= 3 {
                insights.push(Insight {
                    title: "Problem that keeps coming back",
                    detail: format!(
                        "You reported trouble with “{}” on {} days.",
                        topic.name,
                        days.len()
                    ),
                    suggestion: "Ask for the root cause and a test that fails first.",
                    evidence: topic.evidence.clone(),
                });
            }
        }
        if let Some(last) = segments
            .last()
            .filter(|s| now.saturating_sub(s.quote.ts) >= 30 * DAY)
        {
            insights.push(Insight {
                title: "Dormant project",
                detail: format!(
                    "{} days since the last prompt.",
                    now.saturating_sub(last.quote.ts) / DAY
                ),
                suggestion: "Archive it or restate what you want from it.",
                evidence: vec![last.quote.clone()],
            });
        }
        let rules: Vec<_> = self
            .corpus
            .firstmate
            .rules
            .iter()
            .map(|r| hash.vector(r))
            .collect();
        for group in cluster(segments, 0.86)
            .into_iter()
            .filter(|group| group.members.len() >= 3)
            .take(12)
        {
            let first = &segments[group.members[0]];
            let last = &segments[*group.members.last().unwrap()];
            if local_day(first.quote.ts) == local_day(last.quote.ts) {
                continue;
            }
            let repeated_rule = rules.iter().any(|r| dot(r, &group.centroid) >= 0.76);
            let reasked_after_delivery = group.members.iter().any(|&i| {
                segments[i].links.iter().any(|l| {
                    self.corpus.firstmate.tasks[&l.task]
                        .finished
                        .is_some_and(|t| t >= first.quote.ts && t < last.quote.ts)
                })
            });
            let (title, suggestion) = if repeated_rule {
                (
                    "Standing rule re-asked",
                    "Check where Firstmate loads the matching captain.md rule.",
                )
            } else if reasked_after_delivery {
                (
                    "Re-asked after delivery",
                    "Check the linked outcome against the repeated request.",
                )
            } else {
                (
                    "Repeated ask",
                    "Consider turning the recurring request into a standing instruction.",
                )
            };
            insights.push(Insight {
                title,
                detail: format!(
                    "{} similar requests across multiple days.",
                    group.members.len()
                ),
                suggestion,
                evidence: vec![first.quote.clone(), last.quote.clone()],
            });
        }
        let quiet: Vec<_> = topics
            .iter()
            .filter(|t| t.status == "Quiet")
            .take(5)
            .collect();
        if !quiet.is_empty() {
            let names: Vec<_> = quiet.iter().map(|t| format!("“{}”", t.name)).collect();
            insights.push(Insight {
                title: "Topics that went quiet",
                detail: format!(
                    "Not mentioned for three weeks or more: {}.",
                    names.join(", ")
                ),
                suggestion:
                    "Done or forgotten? Ask for the status of the ones you are not sure of.",
                evidence: quiet
                    .iter()
                    .filter_map(|t| t.evidence.last().cloned())
                    .collect(),
            });
        }
        if let Some(topic) = topics.iter().find(|t| {
            t.segments >= 3 && matches!(t.status, "Active" | "Delivered") && t.value.is_none()
        }) {
            insights.push(Insight {
                title: "Missing user value",
                detail: format!(
                    "“{}” came up {} times, but not who it helps.",
                    topic.name, topic.segments
                ),
                suggestion: "State who benefits from this work and how.",
                evidence: topic.evidence.clone(),
            });
        }
        let mut months = BTreeMap::<String, (usize, Vec<Quote>)>::new();
        for d in decisions {
            if let Some(q) = &d.evidence {
                let (total, missing) = months.entry(month_key(q.ts)).or_default();
                *total += 1;
                if matches!(d.reason, Reason::Unstated) {
                    missing.push(q.clone());
                }
            }
        }
        for (month, (total, missing)) in months
            .into_iter()
            .rev()
            .filter(|(_, (total, missing))| *total >= 2 && missing.len() * 2 > *total)
            .take(3)
        {
            insights.push(Insight {
                title: "Unstated reasons",
                detail: format!(
                    "{month}: {} of {total} decisions have no stated or noted reason.",
                    missing.len()
                ),
                suggestion: "Add your reasons in Decisions.",
                evidence: missing.into_iter().take(2).collect(),
            });
        }
        let words = |text: &str| -> BTreeSet<String> {
            let single = phrases(text, project_words).into_keys();
            single.filter(|p| p.len() == 1).flatten().collect()
        };
        for segment in segments {
            for link in &segment.links {
                let task = &self.corpus.firstmate.tasks[&link.task];
                let p = &self.corpus.prompts[link.prompt];
                let Some(q) = Quote::new(p, p.spans[link.unit]) else {
                    continue;
                };
                let brief = words(&task.intent);
                let said = words(&segment.quote.text);
                let missing: Vec<_> = said.difference(&brief).map(String::as_str).collect();
                if said.len() >= 4 && missing.len() * 3 > said.len() * 2 {
                    insights.push(Insight {
                        title: "Possible interpretation gap",
                        detail: format!(
                            "The brief for {} does not mention: {}.",
                            link.task,
                            missing[..missing.len().min(6)].join(", ")
                        ),
                        suggestion: "Compare the brief’s wording with your prompt.",
                        evidence: vec![segment.quote.clone()],
                    });
                }
                if task.held {
                    insights.push(Insight {
                        title: "Linked task was held",
                        detail: "Firstmate marked the linked task as held or blocked.".into(),
                        suggestion: "Revisit the prompt and clarify the next decision.",
                        evidence: vec![q],
                    });
                }
            }
        }
        insights
    }
}
